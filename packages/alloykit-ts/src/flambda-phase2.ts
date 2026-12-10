/**
 * Phase 2 OCaml Flambda-inspired compiler passes for @alloykit/ts:
 *   1. Flow-sensitive identity & type narrowing (`Simple_value_approx`):
 *      tracks proven `Array.isArray(x)`, `typeof x === "..."`, and `x != null`
 *      facts across `if` branches (strictly for unmutated, unshadowed bindings;
 *      no object-property narrowing so getters & aliased field mutations are 100% safe!).
 *   2. Worker-wrapper option-bag unboxing (`unbox_closures`):
 *      specializes private local `function f({ a, b, c = 1 }: Opts)` called strictly
 *      with non-nested inline object literals into flat positional params `function f(a, b, c = 1)`,
 *      eliminating ephemeral option-bag allocations (preserving property eval order &
 *      Object.prototype keys, atomic all-or-nothing per candidate!).
 *   3. Benefit-vs-size cost model wired to `OptimizePreset` (`"size" | "balanced" | "speed"`).
 */

import ts from "typescript";
import { extendShadowedScope, isValueIdentifierReference, type OptimizePreset, type TextEdit } from "@alloykit/core";
import { evalStaticExpr, isAssignmentOp, type StaticConstValue } from "./const-eval.js";

export interface PresetBudgets {
  readonly maxSingleInlineChars: number;
  readonly maxMultiInlineChars: number;
  readonly maxMultiTotalChars: number;
  readonly maxConstStringFoldChars: number;
  readonly maxUnrollMembership: number;
}

export function getPresetBudgets(preset: OptimizePreset = "balanced"): PresetBudgets {
  if (preset === "size") {
    return {
      maxSingleInlineChars: 96,
      maxMultiInlineChars: 36,
      maxMultiTotalChars: 140,
      maxConstStringFoldChars: 64,
      maxUnrollMembership: 4,
    };
  }
  if (preset === "speed") {
    return {
      maxSingleInlineChars: 320,
      maxMultiInlineChars: 120,
      maxMultiTotalChars: 640,
      maxConstStringFoldChars: 256,
      maxUnrollMembership: 12,
    };
  }
  return {
    maxSingleInlineChars: 180,
    maxMultiInlineChars: 64,
    maxMultiTotalChars: 280,
    maxConstStringFoldChars: 128,
    maxUnrollMembership: 8,
  };
}

/**
 * Identity-level flow facts that CANNOT be invalidated by property getters or aliased
 * field mutations as long as the binding itself is not reassigned:
 *   - `isArray`: `Array.isArray(x)` is immutable for the lifetime of an object ref
 *   - `typeofTag`: `typeof x` is immutable for any JS value
 *   - `nonNull` / `nullish`: `x == null` is immutable for any JS value
 */
export interface FlowFact {
  readonly isArray?: boolean;
  readonly typeofTag?: string;
  readonly nonNull?: boolean;
  readonly nullish?: boolean;
}

export type FlowEnv = ReadonlyMap<string, FlowFact>;

function unwrapParens(e: ts.Expression): ts.Expression {
  let cur = e;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

/**
 * Collect ALL identifier names mutated anywhere inside `subtree`, including:
 *   - Direct assignment `x = ...`, compound `x += ...`
 *   - Destructuring assignment `[x] = ...`, `({ x } = ...)`, `[...x] = ...`, defaults `[x = 1] = ...`
 *   - Prefix/postfix `++x`, `x--`
 *   - Non-declaring `for (x of ...)` / `for (x in ...)` (and destructuring `for ([x] of ...)`)
 */
export function collectMutatedIdentifiers(subtree: ts.Node): Set<string> {
  const mutated = new Set<string>();

  const collectLhs = (expr: ts.Expression): void => {
    const u = unwrapParens(expr);
    if (ts.isIdentifier(u)) {
      mutated.add(u.text);
      return;
    }
    if (ts.isArrayLiteralExpression(u)) {
      for (const el of u.elements) collectLhs(el);
      return;
    }
    if (ts.isObjectLiteralExpression(u)) {
      for (const prop of u.properties) {
        if (ts.isShorthandPropertyAssignment(prop)) mutated.add(prop.name.text);
        else if (ts.isPropertyAssignment(prop)) collectLhs(prop.initializer);
        else if (ts.isSpreadAssignment(prop)) collectLhs(prop.expression);
      }
      return;
    }
    if (ts.isSpreadElement(u)) {
      collectLhs(u.expression);
      return;
    }
    if (ts.isBinaryExpression(u) && u.operatorToken.kind === ts.SyntaxKind.EqualsToken) {
      collectLhs(u.left);
      return;
    }
  };

  const walk = (n: ts.Node): void => {
    if (ts.isBinaryExpression(n) && isAssignmentOp(n.operatorToken.kind)) {
      collectLhs(n.left);
    } else if (
      ts.isPrefixUnaryExpression(n) &&
      (n.operator === ts.SyntaxKind.PlusPlusToken || n.operator === ts.SyntaxKind.MinusMinusToken)
    ) {
      collectLhs(n.operand);
    } else if (ts.isPostfixUnaryExpression(n)) {
      collectLhs(n.operand);
    } else if ((ts.isForOfStatement(n) || ts.isForInStatement(n)) && !ts.isVariableDeclarationList(n.initializer)) {
      collectLhs(n.initializer);
    }
    ts.forEachChild(n, walk);
  };
  walk(subtree);
  return mutated;
}

function mergeFact(env: Map<string, FlowFact>, name: string, patch: FlowFact): void {
  const prev = env.get(name);
  env.set(name, prev ? { ...prev, ...patch } : patch);
}

/**
 * Extract identity-sound flow facts proven true in the `then` (and `else`) branch
 * of a condition expression `cond`, ignoring any identifier in `mutatedInBranch`.
 */
export function extractConditionFacts(
  cond: ts.Expression,
  shadowed: ReadonlySet<string>,
  mutatedInThen: ReadonlySet<string>,
  mutatedInElse: ReadonlySet<string>,
): { readonly thenFacts: Map<string, FlowFact>; readonly elseFacts: Map<string, FlowFact> } {
  const thenFacts = new Map<string, FlowFact>();
  const elseFacts = new Map<string, FlowFact>();

  const analyze = (
    raw: ts.Expression,
    intoThen: Map<string, FlowFact>,
    intoElse: Map<string, FlowFact>,
    mutThen: ReadonlySet<string>,
    mutElse: ReadonlySet<string>,
  ): void => {
    const e = unwrapParens(raw);

    // Negation `!inner`: swap then/else!
    if (ts.isPrefixUnaryExpression(e) && e.operator === ts.SyntaxKind.ExclamationToken) {
      analyze(e.operand, intoElse, intoThen, mutElse, mutThen);
      return;
    }

    // Conjunction `A && B`: both hold in `then` branch!
    if (ts.isBinaryExpression(e) && e.operatorToken.kind === ts.SyntaxKind.AmpersandAmpersandToken) {
      const dummy = new Map<string, FlowFact>();
      analyze(e.left, intoThen, dummy, mutThen, mutElse);
      analyze(e.right, intoThen, dummy, mutThen, mutElse);
      return;
    }

    // `Array.isArray(x)`
    if (
      !shadowed.has("Array") &&
      ts.isCallExpression(e) &&
      ts.isPropertyAccessExpression(e.expression) &&
      ts.isIdentifier(e.expression.expression) &&
      e.expression.expression.text === "Array" &&
      e.expression.name.text === "isArray" &&
      e.arguments.length === 1 &&
      ts.isIdentifier(unwrapParens(e.arguments[0]!))
    ) {
      const name = (unwrapParens(e.arguments[0]!) as ts.Identifier).text;
      if (!mutThen.has(name)) mergeFact(intoThen, name, { isArray: true, nonNull: true });
      return;
    }

    // Binary comparisons
    if (ts.isBinaryExpression(e)) {
      const op = e.operatorToken.kind;
      const isEq = op === ts.SyntaxKind.EqualsEqualsEqualsToken || op === ts.SyntaxKind.EqualsEqualsToken;
      const isNeq = op === ts.SyntaxKind.ExclamationEqualsEqualsToken || op === ts.SyntaxKind.ExclamationEqualsToken;
      if (!isEq && !isNeq) return;

      const l = unwrapParens(e.left);
      const r = unwrapParens(e.right);

      // `typeof x === "string"` / `typeof x !== "string"`
      const matchTypeof = (a: ts.Expression, b: ts.Expression): { name: string; tag: string } | null => {
        if (ts.isTypeOfExpression(a) && ts.isIdentifier(unwrapParens(a.expression)) && ts.isStringLiteral(b)) {
          return { name: (unwrapParens(a.expression) as ts.Identifier).text, tag: b.text };
        }
        return null;
      };
      const tof = matchTypeof(l, r) ?? matchTypeof(r, l);
      if (tof) {
        const nonNullTag = tof.tag !== "undefined" && tof.tag !== "object";
        if (isEq) {
          if (!mutThen.has(tof.name)) {
            mergeFact(intoThen, tof.name, nonNullTag ? { typeofTag: tof.tag, nonNull: true } : { typeofTag: tof.tag });
          }
        } else {
          if (!mutElse.has(tof.name)) {
            mergeFact(intoElse, tof.name, nonNullTag ? { typeofTag: tof.tag, nonNull: true } : { typeofTag: tof.tag });
          }
        }
        return;
      }

      // `x != null` / `x == null` / `x === null` / `x === undefined`
      const matchNullishCmp = (a: ts.Expression, b: ts.Expression): { name: string; loose: boolean } | null => {
        if (!ts.isIdentifier(a)) return null;
        if (b.kind === ts.SyntaxKind.NullKeyword) {
          return { name: a.text, loose: op === ts.SyntaxKind.EqualsEqualsToken || op === ts.SyntaxKind.ExclamationEqualsToken };
        }
        if (ts.isIdentifier(b) && b.text === "undefined" && !shadowed.has("undefined")) {
          return { name: a.text, loose: op === ts.SyntaxKind.EqualsEqualsToken || op === ts.SyntaxKind.ExclamationEqualsToken };
        }
        return null;
      };
      const nc = matchNullishCmp(l, r) ?? matchNullishCmp(r, l);
      if (nc) {
        if (nc.loose) {
          if (isNeq) {
            if (!mutThen.has(nc.name)) mergeFact(intoThen, nc.name, { nonNull: true });
            if (!mutElse.has(nc.name)) mergeFact(intoElse, nc.name, { nullish: true });
          } else {
            if (!mutThen.has(nc.name)) mergeFact(intoThen, nc.name, { nullish: true });
            if (!mutElse.has(nc.name)) mergeFact(intoElse, nc.name, { nonNull: true });
          }
        } else if (isEq) {
          if (!mutThen.has(nc.name)) mergeFact(intoThen, nc.name, { nullish: true });
        }
        return;
      }
    }
  };

  analyze(cond, thenFacts, elseFacts, mutatedInThen, mutatedInElse);
  return { thenFacts, elseFacts };
}

/**
 * Narrow an expression using identity-sound `FlowEnv`:
 *   - `Array.isArray(x)` -> `true` (when `x` proven `isArray`)
 *   - `typeof x === "string"` -> `true` / `false` (when `x` proven `typeofTag`)
 *   - `x?.prop` -> `x.prop` (when `x` proven `nonNull`), or `undefined` (when `nullish`)
 *   - `x ?? fallback` -> `x` (when `x` proven `nonNull`), or `fallback` (when `nullish`)
 */
export function tryFlowNarrowExpr(
  node: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  flowEnv: FlowEnv,
  shadowed: ReadonlySet<string>,
): string | null {
  if (flowEnv.size === 0) return null;

  // 1. `Array.isArray(x)` -> `true`
  if (
    !shadowed.has("Array") &&
    ts.isCallExpression(node) &&
    ts.isPropertyAccessExpression(node.expression) &&
    ts.isIdentifier(node.expression.expression) &&
    node.expression.expression.text === "Array" &&
    node.expression.name.text === "isArray" &&
    node.arguments.length === 1 &&
    ts.isIdentifier(unwrapParens(node.arguments[0]!))
  ) {
    const id = unwrapParens(node.arguments[0]!) as ts.Identifier;
    if (flowEnv.get(id.text)?.isArray) return "true";
  }

  // 2. Optional chain `x?.prop` / `x?.[k]` when `x` proven `nonNull` or `nullish`
  if (
    (ts.isPropertyAccessExpression(node) || ts.isElementAccessExpression(node)) &&
    node.questionDotToken &&
    !ts.isDeleteExpression(node.parent) &&
    ts.isIdentifier(unwrapParens(node.expression))
  ) {
    const id = unwrapParens(node.expression) as ts.Identifier;
    const fact = flowEnv.get(id.text);
    if (fact?.nonNull) {
      if (ts.isPropertyAccessExpression(node)) return `${id.text}.${node.name.text}`;
      const argSrc = source.slice(node.argumentExpression.getStart(sf), node.argumentExpression.getEnd());
      return `${id.text}[${argSrc}]`;
    }
    if (fact?.nullish) {
      const p = node.parent;
      const isInner =
        (ts.isPropertyAccessExpression(p) && p.expression === node) ||
        (ts.isElementAccessExpression(p) && p.expression === node) ||
        (ts.isCallExpression(p) && p.expression === node);
      if (!isInner) return "undefined";
    }
  }

  // 3. `x ?? fallback` when `x` proven `nonNull` or `nullish`
  if (
    ts.isBinaryExpression(node) &&
    node.operatorToken.kind === ts.SyntaxKind.QuestionQuestionToken &&
    ts.isIdentifier(unwrapParens(node.left))
  ) {
    const id = unwrapParens(node.left) as ts.Identifier;
    const fact = flowEnv.get(id.text);
    if (fact?.nonNull) return id.text;
    if (fact?.nullish) return `(${source.slice(node.right.getStart(sf), node.right.getEnd())})`;
  }

  // 4. `typeof x === "t"` / `typeof x !== "t"`
  if (
    ts.isBinaryExpression(node) &&
    (node.operatorToken.kind === ts.SyntaxKind.EqualsEqualsEqualsToken ||
      node.operatorToken.kind === ts.SyntaxKind.ExclamationEqualsEqualsToken)
  ) {
    const isEq = node.operatorToken.kind === ts.SyntaxKind.EqualsEqualsEqualsToken;
    const l = unwrapParens(node.left);
    const r = unwrapParens(node.right);

    const checkTof = (a: ts.Expression, b: ts.Expression): string | null => {
      if (ts.isTypeOfExpression(a) && ts.isIdentifier(unwrapParens(a.expression)) && ts.isStringLiteral(b)) {
        const name = (unwrapParens(a.expression) as ts.Identifier).text;
        const tag = flowEnv.get(name)?.typeofTag;
        if (tag !== undefined) {
          return String(isEq ? tag === b.text : tag !== b.text);
        }
      }
      return null;
    };
    const tofRes = checkTof(l, r) ?? checkTof(r, l);
    if (tofRes !== null) return tofRes;
  }

  return null;
}

export interface OptionBagUnboxPlan {
  readonly edits: ReadonlyArray<TextEdit>;
  /** Full spans (decl param + full CallExpression) that MUST NOT be overlapped by later visitor passes! */
  readonly coveredSpans: ReadonlyArray<{ readonly start: number; readonly end: number }>;
}

/**
 * Pass 2 (Flambda Worker-Wrapper `unbox_closures`):
 * Unbox non-exported top-level functions taking a single object-destructuring
 * options bag (`function f({ a, b, c = 1 }: Opts) { ... }`) when EVERY call site
 * passes a non-nested inline object literal with safe evaluation order — eliminating
 * ephemeral `{ a, b }` allocations per call!
 *
 * Soundness guards (Audit #5):
 *   - F9a: Disqualifies inherited `Object.prototype` property names (e.g. `toString`, `valueOf`)
 *   - F9b: Disqualifies nested calls (e.g. `f({ a: f({ a: 1, b: 2 }), b: 3 })`)
 *   - F9-CRASH: Marks FULL `CallExpression` spans as covered & emits all-or-nothing per candidate!
 */
export function collectOptionBagUnboxPlan(
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  existingCoveredSpans: ReadonlyArray<{ readonly start: number; readonly end: number }>,
): OptionBagUnboxPlan {
  interface UnboxParam {
    readonly propKey: string;
    readonly localName: string;
    readonly defaultSrc: string | null;
  }
  interface UnboxCandidate {
    readonly fn: ts.FunctionDeclaration;
    readonly name: string;
    readonly paramObj: ts.ParameterDeclaration;
    readonly fields: ReadonlyArray<UnboxParam>;
    readonly calls: Array<{ readonly call: ts.CallExpression; readonly orderedArgs: string[] }>;
    disqualified: boolean;
  }

  const cands = new Map<string, UnboxCandidate>();
  const exportedNames = new Set<string>();
  const declCounts = new Map<string, number>();

  for (const stmt of sf.statements) {
    if (ts.isExportDeclaration(stmt) && stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
      for (const el of stmt.exportClause.elements) exportedNames.add((el.propertyName ?? el.name).text);
      continue;
    }
    if (ts.isExportAssignment(stmt) && ts.isIdentifier(stmt.expression)) {
      exportedNames.add(stmt.expression.text);
      continue;
    }
    if (!ts.isFunctionDeclaration(stmt) || !stmt.name || !stmt.body) continue;
    const name = stmt.name.text;
    declCounts.set(name, (declCounts.get(name) ?? 0) + 1);
    const isExp =
      ts.canHaveModifiers(stmt) &&
      Boolean(ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
    if (isExp) continue;
    if (stmt.parameters.length !== 1) continue;
    const p = stmt.parameters[0]!;
    if (p.dotDotDotToken || p.initializer || !ts.isObjectBindingPattern(p.name) || p.name.elements.length === 0) continue;

    // Ensure every element is a simple prop -> identifier binding (no rest, no nested destructuring, no Object.prototype keys!)
    const fields: UnboxParam[] = [];
    const keySet = new Set<string>();
    let ok = true;
    for (const el of p.name.elements) {
      if (el.dotDotDotToken || !ts.isIdentifier(el.name)) {
        ok = false;
        break;
      }
      let propKey: string | null = null;
      if (!el.propertyName) propKey = el.name.text;
      else if (ts.isIdentifier(el.propertyName) || ts.isStringLiteral(el.propertyName)) propKey = el.propertyName.text;
      // Audit #5 F9a: Reject inherited Object.prototype keys like `toString`, `valueOf`, `constructor`!
      if (!propKey || propKey === "__proto__" || propKey in Object.prototype || keySet.has(propKey)) {
        ok = false;
        break;
      }
      keySet.add(propKey);
      fields.push({
        propKey,
        localName: el.name.text,
        defaultSrc: el.initializer ? source.slice(el.initializer.getStart(sf), el.initializer.getEnd()) : null,
      });
    }
    if (!ok) continue;

    // Reject if body uses `arguments` or `eval`
    let badBody = false;
    const scanBody = (n: ts.Node): void => {
      if (badBody) return;
      if (ts.isIdentifier(n) && (n.text === "arguments" || n.text === "eval")) {
        badBody = true;
        return;
      }
      ts.forEachChild(n, scanBody);
    };
    scanBody(stmt.body);
    if (badBody) continue;

    cands.set(name, { fn: stmt, name, paramObj: p, fields, calls: [], disqualified: false });
  }

  for (const name of exportedNames) cands.delete(name);
  for (const [name, cnt] of declCounts) if (cnt > 1) cands.delete(name);
  if (cands.size === 0) return { edits: [], coveredSpans: [] };

  const isPurePropExpr = (expr: ts.Expression, sh: ReadonlySet<string>): boolean => {
    const u = unwrapParens(expr);
    if (
      ts.isStringLiteral(u) ||
      ts.isNoSubstitutionTemplateLiteral(u) ||
      ts.isNumericLiteral(u) ||
      u.kind === ts.SyntaxKind.TrueKeyword ||
      u.kind === ts.SyntaxKind.FalseKeyword ||
      u.kind === ts.SyntaxKind.NullKeyword
    ) {
      return true;
    }
    if (ts.isIdentifier(u)) return true;
    const ev = evalStaticExpr(u, constEnv, sh);
    return ev !== null && ev.kind === "prim";
  };

  // Scan ALL value references across the file to verify every use is a safe inline-literal call!
  const scan = (n: ts.Node, sh: ReadonlySet<string>): void => {
    if (ts.isTypeNode(n)) return;
    const nextSh = ts.isFunctionLike(n) || ts.isBlock(n) ? extendShadowedScope(n, sh) : sh;

    if (ts.isIdentifier(n) && !sh.has(n.text) && isValueIdentifierReference(n)) {
      const cand = cands.get(n.text);
      if (cand && !cand.disqualified) {
        const parent = n.parent;
        if (!ts.isCallExpression(parent) || parent.expression !== n || parent.questionDotToken || parent.arguments.length !== 1) {
          cand.disqualified = true;
        } else {
          const arg0 = unwrapParens(parent.arguments[0]!);
          if (!ts.isObjectLiteralExpression(arg0)) {
            cand.disqualified = true;
          } else {
            const propMap = new Map<string, { readonly src: string; readonly expr: ts.Expression }>();
            const fieldIdx = new Map(cand.fields.map((f, i) => [f.propKey, i]));
            let validCall = true;
            let lastFieldOrder = -1;
            let outOfOrder = false;

            for (const prop of arg0.properties) {
              let k: string | null = null;
              let valExpr: ts.Expression | null = null;
              if (ts.isPropertyAssignment(prop)) {
                if (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name)) k = prop.name.text;
                valExpr = prop.initializer;
              } else if (ts.isShorthandPropertyAssignment(prop)) {
                k = prop.name.text;
                valExpr = prop.name;
              }
              if (!k || !valExpr || propMap.has(k)) {
                validCall = false;
                break;
              }
              const fi = fieldIdx.get(k);
              if (fi === undefined) {
                if (!isPurePropExpr(valExpr, nextSh)) {
                  validCall = false;
                  break;
                }
                continue;
              }
              if (fi < lastFieldOrder) outOfOrder = true;
              lastFieldOrder = fi;
              propMap.set(k, { src: source.slice(valExpr.getStart(sf), valExpr.getEnd()), expr: valExpr });
            }

            if (validCall && outOfOrder) {
              for (const entry of propMap.values()) {
                if (!isPurePropExpr(entry.expr, nextSh)) {
                  validCall = false;
                  break;
                }
              }
            }

            if (!validCall) {
              cand.disqualified = true;
            } else {
              const orderedArgs = cand.fields.map((f) => propMap.get(f.propKey)?.src ?? "undefined");
              cand.calls.push({ call: parent, orderedArgs });
            }
          }
        }
      }
    }

    ts.forEachChild(n, (c) => scan(c, nextSh));
  };
  scan(sf, new Set());

  // Audit #5 F9b & F9-CRASH:
  //   1) Disqualify any candidate whose call overlaps another candidate's call (nested calls!)
  //   2) Disqualify any candidate whose spans overlap `existingCoveredSpans` (all-or-nothing atomicity!)
  const allSpans: Array<{ readonly cand: UnboxCandidate; readonly start: number; readonly end: number }> = [];
  for (const cand of cands.values()) {
    if (cand.disqualified || cand.calls.length === 0) continue;
    allSpans.push({ cand, start: cand.paramObj.getStart(sf), end: cand.paramObj.getEnd() });
    for (const c of cand.calls) {
      allSpans.push({ cand, start: c.call.getStart(sf), end: c.call.getEnd() });
    }
  }
  const overlaps = (a: { start: number; end: number }, b: { start: number; end: number }): boolean =>
    !(a.end <= b.start || a.start >= b.end);

  for (let i = 0; i < allSpans.length; i++) {
    const a = allSpans[i]!;
    if (existingCoveredSpans.some((ex) => overlaps(a, ex))) {
      a.cand.disqualified = true;
      continue;
    }
    for (let j = i + 1; j < allSpans.length; j++) {
      const b = allSpans[j]!;
      if (overlaps(a, b)) {
        a.cand.disqualified = true;
        b.cand.disqualified = true;
      }
    }
  }

  const edits: TextEdit[] = [];
  const coveredSpans: Array<{ readonly start: number; readonly end: number }> = [];
  for (const cand of cands.values()) {
    if (cand.disqualified || cand.calls.length === 0) continue;
    const newParams = cand.fields
      .map((f) => (f.defaultSrc !== null ? `${f.localName} = ${f.defaultSrc}` : f.localName))
      .join(", ");
    const pStart = cand.paramObj.getStart(sf);
    const pEnd = cand.paramObj.getEnd();
    edits.push({ start: pStart, end: pEnd, replacement: newParams });
    coveredSpans.push({ start: pStart, end: pEnd });
    for (const c of cand.calls) {
      edits.push({
        start: c.call.arguments[0]!.getStart(sf),
        end: c.call.arguments[0]!.getEnd(),
        replacement: c.orderedArgs.join(", "),
      });
      // Cover the FULL CallExpression span so visit() (fuel-eval/ts:inline) never emits an overlapping edit!
      coveredSpans.push({ start: c.call.getStart(sf), end: c.call.getEnd() });
    }
  }
  return { edits, coveredSpans };
}
