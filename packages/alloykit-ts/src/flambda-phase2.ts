/**
 * Phase 2 OCaml Flambda-inspired compiler passes for @alloykit/ts:
 *   1. Flow-sensitive shape & tag narrowing (`Simple_value_approx`):
 *      tracks proven `Array.isArray(x)`, `typeof x === "..."`, `x != null`,
 *      and `x._tag === "..."` facts across `if`/`?:` branches (only for
 *      non-mutated bindings!) to elide redundant guards & checks.
 *   2. Worker-wrapper option-bag unboxing (`unbox_closures`):
 *      specializes private local `function f({ a, b, c = 1 })` called strictly
 *      with inline object literals into flat positional params `function f(a, b, c = 1)`,
 *      eliminating ephemeral option-bag allocations (preserving property eval order!).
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

export interface FlowFact {
  readonly isArray?: boolean;
  readonly typeofTag?: string;
  readonly nonNull?: boolean;
  readonly nullish?: boolean;
  /** Known static string property value, e.g. `x._tag === "Ok"` -> `propTag: { prop: "_tag", value: "Ok" }`. */
  readonly propTag?: { readonly prop: string; readonly value: string };
}

export type FlowEnv = ReadonlyMap<string, FlowFact>;

function unwrapParens(e: ts.Expression): ts.Expression {
  let cur = e;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

/** Collect all identifier names mutated anywhere inside `subtree` (so we never unsoundly narrow mutated `let`s!). */
export function collectMutatedIdentifiers(subtree: ts.Node): Set<string> {
  const mutated = new Set<string>();
  const walk = (n: ts.Node): void => {
    if (ts.isBinaryExpression(n) && isAssignmentOp(n.operatorToken.kind)) {
      if (ts.isIdentifier(n.left)) mutated.add(n.left.text);
      else if (ts.isPropertyAccessExpression(n.left) && ts.isIdentifier(n.left.expression)) {
        mutated.add(n.left.expression.text);
      }
    } else if (
      ts.isPrefixUnaryExpression(n) &&
      (n.operator === ts.SyntaxKind.PlusPlusToken || n.operator === ts.SyntaxKind.MinusMinusToken) &&
      ts.isIdentifier(n.operand)
    ) {
      mutated.add(n.operand.text);
    } else if (ts.isPostfixUnaryExpression(n) && ts.isIdentifier(n.operand)) {
      mutated.add(n.operand.text);
    } else if (ts.isDeleteExpression(n) && ts.isPropertyAccessExpression(n.expression) && ts.isIdentifier(n.expression.expression)) {
      mutated.add(n.expression.expression.text);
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
 * Extract flow-sensitive facts proven true in the `then` branch (and `else` branch)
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

  const analyze = (raw: ts.Expression, intoThen: Map<string, FlowFact>, intoElse: Map<string, FlowFact>, mutThen: ReadonlySet<string>, mutElse: ReadonlySet<string>): void => {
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

      // `x != null` / `x == null` / `x !== null` / `x === null` / `x === undefined`
      const matchNullishCmp = (a: ts.Expression, b: ts.Expression): { name: string; loose: boolean; isNull: boolean } | null => {
        if (!ts.isIdentifier(a)) return null;
        if (b.kind === ts.SyntaxKind.NullKeyword) {
          return { name: a.text, loose: op === ts.SyntaxKind.EqualsEqualsToken || op === ts.SyntaxKind.ExclamationEqualsToken, isNull: true };
        }
        if (ts.isIdentifier(b) && b.text === "undefined" && !shadowed.has("undefined")) {
          return { name: a.text, loose: op === ts.SyntaxKind.EqualsEqualsToken || op === ts.SyntaxKind.ExclamationEqualsToken, isNull: false };
        }
        return null;
      };
      const nc = matchNullishCmp(l, r) ?? matchNullishCmp(r, l);
      if (nc) {
        if (nc.loose) {
          // `x != null` -> then: nonNull, else: nullish
          if (isNeq) {
            if (!mutThen.has(nc.name)) mergeFact(intoThen, nc.name, { nonNull: true });
            if (!mutElse.has(nc.name)) mergeFact(intoElse, nc.name, { nullish: true });
          } else {
            if (!mutThen.has(nc.name)) mergeFact(intoThen, nc.name, { nullish: true });
            if (!mutElse.has(nc.name)) mergeFact(intoElse, nc.name, { nonNull: true });
          }
        } else if (isEq) {
          // Strict `x === null` or `x === undefined`: then is definitely nullish!
          if (!mutThen.has(nc.name)) mergeFact(intoThen, nc.name, { nullish: true });
        }
        return;
      }

      // Discriminated tag check: `x._tag === "Ok"` or `x.kind === "User"`
      if (op === ts.SyntaxKind.EqualsEqualsEqualsToken || op === ts.SyntaxKind.ExclamationEqualsEqualsToken) {
        const matchTag = (a: ts.Expression, b: ts.Expression): { name: string; prop: string; value: string } | null => {
          if (ts.isPropertyAccessExpression(a) && !a.questionDotToken && ts.isIdentifier(unwrapParens(a.expression)) && ts.isStringLiteral(b)) {
            return { name: (unwrapParens(a.expression) as ts.Identifier).text, prop: a.name.text, value: b.text };
          }
          return null;
        };
        const tg = matchTag(l, r) ?? matchTag(r, l);
        if (tg) {
          if (op === ts.SyntaxKind.EqualsEqualsEqualsToken) {
            if (!mutThen.has(tg.name)) mergeFact(intoThen, tg.name, { nonNull: true, propTag: { prop: tg.prop, value: tg.value } });
          } else {
            if (!mutElse.has(tg.name)) mergeFact(intoElse, tg.name, { nonNull: true, propTag: { prop: tg.prop, value: tg.value } });
          }
        }
      }
    }
  };

  analyze(cond, thenFacts, elseFacts, mutatedInThen, mutatedInElse);
  return { thenFacts, elseFacts };
}

/**
 * Narrow an expression using flow-sensitive `FlowEnv`:
 *   - `Array.isArray(x)` -> `true` (when `x` proven `isArray`)
 *   - `typeof x === "string"` -> `true` / `false` (when `x` proven `typeofTag`)
 *   - `x?.prop` -> `x.prop` (when `x` proven `nonNull`), or `undefined` (when `nullish`)
 *   - `x ?? fallback` -> `x` (when `x` proven `nonNull`), or `fallback` (when `nullish`)
 *   - `x._tag === "Ok"` -> `true` / `false` (when `x` proven `propTag`)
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

  // 4. `typeof x === "t"` / `typeof x !== "t"` / `x._tag === "Ok"`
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

    const checkTag = (a: ts.Expression, b: ts.Expression): string | null => {
      if (ts.isPropertyAccessExpression(a) && !a.questionDotToken && ts.isIdentifier(unwrapParens(a.expression)) && ts.isStringLiteral(b)) {
        const name = (unwrapParens(a.expression) as ts.Identifier).text;
        const pt = flowEnv.get(name)?.propTag;
        if (pt && pt.prop === a.name.text) {
          return String(isEq ? pt.value === b.text : pt.value !== b.text);
        }
      }
      return null;
    };
    const tagRes = checkTag(l, r) ?? checkTag(r, l);
    if (tagRes !== null) return tagRes;
  }

  return null;
}

/**
 * Pass 2 (Flambda Worker-Wrapper `unbox_closures`):
 * Unbox non-exported top-level functions taking a single object-destructuring
 * options bag (`function f({ a, b, c = 1 }: Opts) { ... }`) when EVERY call site
 * passes an inline object literal with safe evaluation order — eliminating
 * ephemeral `{ a, b }` allocations per call!
 */
export function collectOptionBagUnboxEdits(
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
): TextEdit[] {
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

    // Ensure every element is a simple prop -> identifier binding (no rest, no nested destructuring)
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
      if (!propKey || propKey === "__proto__" || keySet.has(propKey)) {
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
  if (cands.size === 0) return [];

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
    if (ts.isIdentifier(u)) return true; // reading a local variable has no side effect (except TDZ, safe for non-mutated order)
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
            const propMap = new Map<string, { readonly src: string; readonly expr: ts.Expression; readonly idx: number }>();
            const fieldIdx = new Map(cand.fields.map((f, i) => [f.propKey, i]));
            let validCall = true;
            let lastFieldOrder = -1;
            let outOfOrder = false;

            for (let pi = 0; pi < arg0.properties.length; pi++) {
              const prop = arg0.properties[pi]!;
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
                // Unknown extra key — reject if impure (could have side effect!)
                if (!isPurePropExpr(valExpr, nextSh)) {
                  validCall = false;
                  break;
                }
                continue;
              }
              if (fi < lastFieldOrder) outOfOrder = true;
              lastFieldOrder = fi;
              propMap.set(k, { src: source.slice(valExpr.getStart(sf), valExpr.getEnd()), expr: valExpr, idx: pi });
            }

            // If keys were out of parameter declaration order, require all expressions pure so eval order is preserved!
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

  const edits: TextEdit[] = [];
  for (const cand of cands.values()) {
    if (cand.disqualified || cand.calls.length === 0) continue;
    const newParams = cand.fields
      .map((f) => (f.defaultSrc !== null ? `${f.localName} = ${f.defaultSrc}` : f.localName))
      .join(", ");
    edits.push({
      start: cand.paramObj.getStart(sf),
      end: cand.paramObj.getEnd(),
      replacement: newParams,
    });
    for (const c of cand.calls) {
      edits.push({
        start: c.call.arguments[0]!.getStart(sf),
        end: c.call.arguments[0]!.getEnd(),
        replacement: c.orderedArgs.join(", "),
      });
    }
  }
  return edits;
}
