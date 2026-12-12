/**
 * Wave 6 bundler-inspired optimization helpers for @alloykit/ts:
 *   - Optional-chain folding (from Oxc `fold_constants/chain.rs`)
 *   - IIFE parameter specialization & unwrapping (from Oxc `inline.rs`)
 *   - Large static pure literal -> JSON.parse (from SWC `json_parse.rs` / Bun AOT)
 *   - Dead #private class member removal (from Oxc `remove_unused_private_members.rs`)
 *   - Unused ...rest parameter stripping (from SWC `rest_params.rs`)
 *   - Partial array .join() & .concat() folding (from Oxc `replace_known_methods.rs`)
 *   - Identical switch case merging (from Oxc `minimize_switch_statements.rs`)
 */

import ts from "typescript";
import { extendShadowedScope, isValueIdentifierReference, type TextEdit } from "@alloykit/core";
import { evalStaticExpr, isAssignmentOp, staticConstToLiteral, type StaticConstValue } from "./const-eval.js";

const JSON_PARSE_MIN_BYTES = 1024;
const PARTIAL_JOIN_MAX_LITERAL = 128;

function unwrapParens(e: ts.Expression): ts.Expression {
  let cur = e;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

function containsDirectEval(node: ts.Node): boolean {
  let found = false;
  const walk = (n: ts.Node): void => {
    if (found) return;
    if (ts.isIdentifier(n) && n.text === "eval") {
      found = true;
      return;
    }
    ts.forEachChild(n, walk);
  };
  walk(node);
  return found;
}

function isKnownNonNullishExpr(
  raw: ts.Expression,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): boolean {
  const e = unwrapParens(raw);
  if (
    ts.isObjectLiteralExpression(e) ||
    ts.isArrayLiteralExpression(e) ||
    ts.isStringLiteral(e) ||
    ts.isNoSubstitutionTemplateLiteral(e) ||
    ts.isTemplateExpression(e) ||
    ts.isNumericLiteral(e) ||
    e.kind === ts.SyntaxKind.TrueKeyword ||
    e.kind === ts.SyntaxKind.FalseKeyword ||
    ts.isRegularExpressionLiteral(e) ||
    ts.isArrowFunction(e) ||
    ts.isFunctionExpression(e) ||
    ts.isClassExpression(e) ||
    ts.isNewExpression(e)
  ) {
    return true;
  }
  const ev = evalStaticExpr(e, constEnv, shadowed);
  if (!ev) return false;
  if (ev.kind === "obj" || ev.kind === "arr") return true;
  return ev.value !== null && ev.value !== undefined;
}

function isPureStaticNullishExpr(
  raw: ts.Expression,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): boolean {
  const e = unwrapParens(raw);
  if (e.kind === ts.SyntaxKind.NullKeyword) return true;
  if (ts.isIdentifier(e) && e.text === "undefined" && !shadowed.has("undefined")) return true;
  if (ts.isIdentifier(e) && !shadowed.has(e.text)) {
    const v = constEnv.get(e.text);
    if (v && v.kind === "prim" && (v.value === null || v.value === undefined)) return true;
  }
  return false;
}

/**
 * Pass 1 (Oxc `chain.rs`): Optional-chain folding.
 *   - `null?.a?.b` / `STATIC_NULL?.x()` -> `undefined`
 *   - `KNOWN_OBJ?.a` / `({ a: 1 })?.a` -> `KNOWN_OBJ.a`
 */
function hasNullishOptionalChainRoot(
  node: ts.Expression,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): boolean {
  let cur: ts.Expression = node;
  while (
    ts.isPropertyAccessExpression(cur) ||
    ts.isElementAccessExpression(cur) ||
    ts.isCallExpression(cur)
  ) {
    if (cur.questionDotToken && isPureStaticNullishExpr(cur.expression, constEnv, shadowed)) {
      return true;
    }
    cur = cur.expression;
  }
  return false;
}

export function tryFoldOptionalChain(
  node: ts.PropertyAccessExpression | ts.ElementAccessExpression | ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): string | null {
  if (ts.isDeleteExpression(node.parent)) return null;

  const p = node.parent;
  const isInnerChain =
    (ts.isPropertyAccessExpression(p) && p.expression === node) ||
    (ts.isElementAccessExpression(p) && p.expression === node) ||
    (ts.isCallExpression(p) && p.expression === node);
  if (!isInnerChain && hasNullishOptionalChainRoot(node, constEnv, shadowed)) {
    return "undefined";
  }

  if (!node.questionDotToken) return null;
  const base = node.expression;
  if (isPureStaticNullishExpr(base, constEnv, shadowed)) {
    return null;
  }

  if (isKnownNonNullishExpr(base, constEnv, shadowed)) {
    const rawBaseSrc = source.slice(base.getStart(sf), base.getEnd());
    const uBase = unwrapParens(base);
    const needsParensForDot = ts.isNumericLiteral(uBase) && !rawBaseSrc.startsWith("(");
    if (ts.isPropertyAccessExpression(node)) {
      return `${needsParensForDot ? `(${rawBaseSrc})` : rawBaseSrc}.${node.name.text}`;
    }
    if (ts.isElementAccessExpression(node)) {
      const argSrc = source.slice(node.argumentExpression.getStart(sf), node.argumentExpression.getEnd());
      return `${rawBaseSrc}[${argSrc}]`;
    }
    if (ts.isCallExpression(node)) {
      const argsSrc = node.arguments.map((a) => source.slice(a.getStart(sf), a.getEnd())).join(", ");
      return `${rawBaseSrc}(${argsSrc})`;
    }
  }

  return null;
}

/**
 * Pass 2 (Oxc `inline.rs`): IIFE parameter specialization & unwrapping.
 *   - `(() => expr)()` -> `(expr)`
 *   - `((a, b) => a + b)(1, 2)` -> `((1) + (2))` (strict CBV single-eval!)
 */
export function tryInlineIife(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): string | null {
  if (call.questionDotToken) return null;
  if (call.arguments.some((a) => ts.isSpreadElement(a))) return null;
  // Preserve bundler tree-shaking purity shields (/*#__PURE__*/ (() => expr)() / /*@__PURE__*/ ...):
  // unwrapping exposes inner sub-calls (e.g. z.object({ a: z.string() })) and defeats dead-schema DCE!
  const leadingTrivia = source.slice(call.pos, call.getStart(sf));
  if (leadingTrivia.includes("#__PURE__") || leadingTrivia.includes("@__PURE__")) return null;

  const callee = unwrapParens(call.expression);
  if (!ts.isArrowFunction(callee) && !ts.isFunctionExpression(callee)) return null;
  if (ts.canHaveModifiers(callee) && ts.getModifiers(callee)?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return null;
  if (ts.isFunctionExpression(callee) && (callee.asteriskToken || callee.name)) return null;

  let bodyExpr: ts.Expression | null = null;
  if (ts.isBlock(callee.body)) {
    if (callee.body.statements.length !== 1) return null;
    const only = callee.body.statements[0]!;
    if (!ts.isReturnStatement(only) || !only.expression) return null;
    bodyExpr = only.expression;
  } else {
    bodyExpr = callee.body;
  }

  const params: Array<{ readonly name: string; readonly defaultExpr: ts.Expression | null }> = [];
  const paramNames = new Set<string>();
  for (const p of callee.parameters) {
    if (p.dotDotDotToken || !ts.isIdentifier(p.name)) return null;
    if (paramNames.has(p.name.text)) return null;
    paramNames.add(p.name.text);
    params.push({ name: p.name.text, defaultExpr: p.initializer ?? null });
  }
  if (call.arguments.length > params.length) return null;

  let unsafe = false;
  const refCounts = new Map<string, number>();
  const bodyEdits: Array<{ start: number; end: number; name: string }> = [];
  const bodyStart = bodyExpr.getStart(sf);

  const scanBody = (n: ts.Node, innerShadow: ReadonlySet<string>): void => {
    if (unsafe) return;
    if (
      n.kind === ts.SyntaxKind.ThisKeyword ||
      n.kind === ts.SyntaxKind.SuperKeyword ||
      ts.isAwaitExpression(n) ||
      ts.isYieldExpression(n) ||
      ts.isMetaProperty(n)
    ) {
      unsafe = true;
      return;
    }
    if (ts.isShorthandPropertyAssignment(n) && paramNames.has(n.name.text) && !innerShadow.has(n.name.text)) {
      unsafe = true;
      return;
    }
    const nextSh = ts.isFunctionLike(n) || ts.isBlock(n) ? extendShadowedScope(n, innerShadow) : innerShadow;
    if (ts.isIdentifier(n)) {
      const t = n.text;
      if (t === "arguments" || t === "eval") {
        unsafe = true;
        return;
      }
      if (paramNames.has(t) && !innerShadow.has(t) && isValueIdentifierReference(n)) {
        const p = n.parent;
        if (
          (ts.isBinaryExpression(p) && p.left === n && isAssignmentOp(p.operatorToken.kind)) ||
          (ts.isPrefixUnaryExpression(p) && (p.operator === ts.SyntaxKind.PlusPlusToken || p.operator === ts.SyntaxKind.MinusMinusToken)) ||
          ts.isPostfixUnaryExpression(p)
        ) {
          unsafe = true;
          return;
        }
        refCounts.set(t, (refCounts.get(t) ?? 0) + 1);
        bodyEdits.push({ start: n.getStart(sf) - bodyStart, end: n.getEnd() - bodyStart, name: t });
      }
    }
    ts.forEachChild(n, (c) => scanBody(c, nextSh));
  };
  scanBody(bodyExpr, new Set());
  if (unsafe) return null;

  const argMap = new Map<string, string>();
  const preEffects: string[] = [];

  // Bug #3 guard: shadow ALL IIFE param names when evaluating default expressions
  const defaultShadow = new Set<string>(shadowed);
  for (const p of params) defaultShadow.add(p.name);

  for (let i = 0; i < params.length; i++) {
    const param = params[i]!;
    const argNode = call.arguments[i];
    const refs = refCounts.get(param.name) ?? 0;

    const evalDefault = (): string | null => {
      if (!param.defaultExpr) return "(undefined)";
      const dv = evalStaticExpr(param.defaultExpr, constEnv, defaultShadow);
      if (!dv || dv.kind !== "prim") return null;
      return `(${staticConstToLiteral(dv)})`;
    };

    if (!argNode) {
      const defLit = evalDefault();
      if (defLit === null) return null;
      argMap.set(param.name, defLit);
      continue;
    }

    const argSrc = source.slice(argNode.getStart(sf), argNode.getEnd());
    const ev = evalStaticExpr(argNode, constEnv, shadowed);
    const uArg = unwrapParens(argNode);
    const isPureArg =
      (ev !== null && ev.kind === "prim") ||
      (ts.isIdentifier(uArg) && !shadowed.has(uArg.text) && constEnv.has(uArg.text));

    // Bug #2 guard: when a default initializer exists, explicit `undefined` triggers the default!
    if (param.defaultExpr) {
      if (!isPureArg) return null;
      const isStaticUndefined =
        (ev !== null && ev.kind === "prim" && ev.value === undefined) ||
        (ts.isIdentifier(uArg) && uArg.text === "undefined" && !shadowed.has("undefined"));
      if (isStaticUndefined) {
        const defLit = evalDefault();
        if (defLit === null) return null;
        argMap.set(param.name, defLit);
        continue;
      }
      // Must be provably non-undefined to skip default initializer safely
      if (!(ev !== null && ev.kind === "prim" && ev.value !== undefined)) {
        return null;
      }
    }

    if (refs === 0) {
      if (!isPureArg) preEffects.push(`(${argSrc})`);
    } else {
      if (!isPureArg) return null;
      // Bug #4 fix: always parenthesize substituted literals so `((a) => a.toString())(1)` -> `((1).toString())`!
      argMap.set(param.name, ev && ev.kind === "prim" ? `(${staticConstToLiteral(ev)})` : `(${argSrc})`);
    }
  }

  let out = source.slice(bodyStart, bodyExpr.getEnd());
  const sorted = [...bodyEdits].sort((a, b) => b.start - a.start);
  for (const e of sorted) {
    const repl = argMap.get(e.name);
    if (repl === undefined) return null;
    out = `${out.slice(0, e.start)}${repl}${out.slice(e.end)}`;
  }

  return preEffects.length > 0 ? `(${preEffects.join(", ")}, (${out}))` : `(${out})`;
}

/**
 * Pass 3 (SWC `json_parse.rs` / Bun AOT): Convert large pure static object/array
 * literals (>= 1024 bytes, valid JSON, no `__proto__`) to `JSON.parse('...')`
 * for ~1.7x-2x faster V8 isolate cold-start parsing.
 */
export function tryLowerLargeJsonLiteral(
  node: ts.ObjectLiteralExpression | ts.ArrayLiteralExpression,
  shadowed: ReadonlySet<string>,
): string | null {
  if (shadowed.has("JSON")) return null;
  const p = node.parent;
  if (
    ts.isPropertyAccessExpression(p) ||
    ts.isElementAccessExpression(p) ||
    (ts.isVariableDeclaration(p) && p.initializer === node && !ts.isIdentifier(p.name))
  ) {
    return null;
  }

  const val = extractPureJsonValue(node, 0);
  if (val === JSON_ABORT) return null;

  const json = JSON.stringify(val);
  if (json.length < JSON_PARSE_MIN_BYTES) return null;

  const escaped = JSON.stringify(json).replace(/\u2028/g, "\\u2028").replace(/\u2029/g, "\\u2029");
  return `JSON.parse(${escaped})`;
}

const JSON_ABORT = Symbol("json-abort");

function extractPureJsonValue(raw: ts.Expression, depth: number): unknown {
  if (depth > 24) return JSON_ABORT;
  const e = unwrapParens(raw);

  if (ts.isStringLiteral(e) || ts.isNoSubstitutionTemplateLiteral(e)) return e.text;
  if (ts.isNumericLiteral(e)) {
    const n = Number(e.text);
    return Number.isFinite(n) ? n : JSON_ABORT;
  }
  if (ts.isPrefixUnaryExpression(e) && e.operator === ts.SyntaxKind.MinusToken && ts.isNumericLiteral(e.operand)) {
    const n = -Number(e.operand.text);
    return Number.isFinite(n) && !Object.is(n, -0) ? n : JSON_ABORT;
  }
  if (e.kind === ts.SyntaxKind.TrueKeyword) return true;
  if (e.kind === ts.SyntaxKind.FalseKeyword) return false;
  if (e.kind === ts.SyntaxKind.NullKeyword) return null;

  if (ts.isArrayLiteralExpression(e)) {
    const arr: unknown[] = [];
    for (const el of e.elements) {
      if (ts.isOmittedExpression(el) || ts.isSpreadElement(el)) return JSON_ABORT;
      const v = extractPureJsonValue(el, depth + 1);
      if (v === JSON_ABORT) return JSON_ABORT;
      arr.push(v);
    }
    return arr;
  }

  if (ts.isObjectLiteralExpression(e)) {
    const obj: Record<string, unknown> = Object.create(null) as Record<string, unknown>;
    const seen = new Set<string>();
    for (const prop of e.properties) {
      if (!ts.isPropertyAssignment(prop)) return JSON_ABORT;
      let k: string;
      if (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name) || ts.isNumericLiteral(prop.name)) {
        k = prop.name.text;
      } else {
        return JSON_ABORT;
      }
      if (k === "__proto__" || seen.has(k)) return JSON_ABORT;
      seen.add(k);
      const v = extractPureJsonValue(prop.initializer, depth + 1);
      if (v === JSON_ABORT) return JSON_ABORT;
      obj[k] = v;
    }
    const plain: Record<string, unknown> = {};
    for (const k of Object.keys(obj)) plain[k] = obj[k];
    return plain;
  }

  return JSON_ABORT;
}

/**
 * Pass 4a (Oxc `remove_unused_private_members.rs`): Collect edits removing
 * unreferenced `#private` fields (pure/absent init) and `#private` methods.
 */
export function collectDeadPrivateMemberEdits(
  cls: ts.ClassLikeDeclaration,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): TextEdit[] {
  if (containsDirectEval(cls)) return [];

  const declNodes = new Set<ts.Node>();
  const candidates: ts.ClassElement[] = [];

  for (const m of cls.members) {
    if (
      (ts.isPropertyDeclaration(m) || ts.isMethodDeclaration(m) || ts.isGetAccessorDeclaration(m) || ts.isSetAccessorDeclaration(m)) &&
      m.name &&
      ts.isPrivateIdentifier(m.name)
    ) {
      declNodes.add(m.name);
      if (ts.canHaveDecorators(m) && ts.getDecorators(m)?.length) continue;
      if (ts.isPropertyDeclaration(m) && m.initializer) {
        const ev = evalStaticExpr(m.initializer, constEnv, shadowed);
        if (!ev) continue;
      }
      candidates.push(m);
    }
  }

  if (candidates.length === 0) return [];

  const used = new Set<string>();
  const scan = (n: ts.Node): void => {
    if (ts.isPrivateIdentifier(n) && !declNodes.has(n)) {
      used.add(n.text);
      return;
    }
    ts.forEachChild(n, scan);
  };
  for (const m of cls.members) scan(m);

  const edits: TextEdit[] = [];
  for (const m of candidates) {
    const name = (m.name as ts.PrivateIdentifier).text;
    if (!used.has(name)) {
      edits.push({ start: m.getFullStart(), end: m.getEnd(), replacement: "" });
    }
  }
  return edits;
}

/**
 * Pass 4b (SWC `rest_params.rs`): Strip unused trailing `...rest` parameter.
 * Preserves `fn.length` 100% per ECMAScript spec and avoids rest-array allocation!
 */
export function tryStripUnusedRestParam(
  fn: ts.FunctionLikeDeclarationBase,
  sf: ts.SourceFile,
  source: string,
): TextEdit | null {
  if (!fn.body || fn.parameters.length === 0) return null;
  const last = fn.parameters[fn.parameters.length - 1]!;
  if (!last.dotDotDotToken || !ts.isIdentifier(last.name)) return null;
  if (ts.canHaveDecorators(last) && ts.getDecorators(last)?.length) return null;

  const restName = last.name.text;
  let usedOrUnsafe = false;
  const scan = (n: ts.Node): void => {
    if (usedOrUnsafe) return;
    if (ts.isIdentifier(n)) {
      if (n.text === "eval" || n.text === "arguments") {
        usedOrUnsafe = true;
        return;
      }
      if (n.text === restName && isValueIdentifierReference(n)) {
        usedOrUnsafe = true;
        return;
      }
    }
    ts.forEachChild(n, scan);
  };
  scan(fn.body);
  for (let i = 0; i < fn.parameters.length - 1; i++) {
    const init = fn.parameters[i]!.initializer;
    if (init) scan(init);
  }
  if (usedOrUnsafe) return null;

  if (fn.parameters.length === 1) {
    const after = source.slice(last.getEnd());
    const trailingCommaMatch = after.match(/^\s*,/);
    const end = trailingCommaMatch ? last.getEnd() + trailingCommaMatch[0].length : last.getEnd();
    return { start: last.getStart(sf), end, replacement: "" };
  }
  const prev = fn.parameters[fn.parameters.length - 2]!;
  const slice = source.slice(prev.getEnd(), last.getEnd());
  if (!slice.includes(",")) return null;
  return { start: prev.getEnd(), end: last.getEnd(), replacement: "" };
}

/**
 * Pass 5a (Oxc `replace_known_methods.rs`):
 *   - Partial array `.join(sep)`: `["a", "b", x, "c", "d"].join("-")` -> `["a-b", x, "c-d"].join("-")`
 *   - Full static `.join(sep)` -> single string literal
 */
export function tryFoldPartialArrayJoin(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): string | null {
  if (!ts.isPropertyAccessExpression(call.expression) || call.expression.name.text !== "join") return null;
  if (call.arguments.length > 1) return null;
  const recv = unwrapParens(call.expression.expression);
  if (!ts.isArrayLiteralExpression(recv) || recv.elements.length < 2) return null;
  if (recv.elements.some((el) => ts.isOmittedExpression(el) || ts.isSpreadElement(el))) return null;

  let sep = ",";
  let sepSrc = "";
  if (call.arguments.length === 1) {
    const sv = evalStaticExpr(call.arguments[0]!, constEnv, shadowed);
    if (!sv || sv.kind !== "prim") return null;
    sep = sv.value === undefined ? "," : String(sv.value);
    sepSrc = source.slice(call.arguments[0]!.getStart(sf), call.arguments[0]!.getEnd());
  }

  type Part = { readonly kind: "static"; readonly text: string } | { readonly kind: "dyn"; readonly src: string };
  const merged: Part[] = [];
  let didMerge = false;

  for (const el of recv.elements) {
    const ev = evalStaticExpr(el, constEnv, shadowed);
    if (ev && ev.kind === "prim") {
      const piece = ev.value === null || ev.value === undefined ? "" : String(ev.value);
      const prev = merged[merged.length - 1];
      if (prev && prev.kind === "static") {
        const joined = `${prev.text}${sep}${piece}`;
        if (joined.length > PARTIAL_JOIN_MAX_LITERAL) return null;
        merged[merged.length - 1] = { kind: "static", text: joined };
        didMerge = true;
      } else {
        merged.push({ kind: "static", text: piece });
      }
    } else {
      merged.push({ kind: "dyn", src: source.slice(el.getStart(sf), el.getEnd()) });
    }
  }

  if (!didMerge) return null;
  if (merged.length === 1 && merged[0]!.kind === "static") {
    return JSON.stringify(merged[0]!.text);
  }
  const elems = merged.map((p) => (p.kind === "static" ? JSON.stringify(p.text) : p.src)).join(", ");
  return `[${elems}].join(${sepSrc})`;
}

/**
 * Pass 5b (Oxc `replace_known_methods.rs`):
 *   - Static `[a, b].concat([c, d], 5)` -> `[a, b, c, d, 5]`
 */
export function tryFoldArrayConcat(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): string | null {
  if (!ts.isPropertyAccessExpression(call.expression) || call.expression.name.text !== "concat") return null;
  if (call.arguments.length === 0) return null;
  const recv = unwrapParens(call.expression.expression);
  if (!ts.isArrayLiteralExpression(recv)) return null;
  if (recv.elements.some((el) => ts.isOmittedExpression(el) || ts.isSpreadElement(el))) return null;

  const out: string[] = recv.elements.map((el) => source.slice(el.getStart(sf), el.getEnd()));

  for (const rawArg of call.arguments) {
    if (ts.isSpreadElement(rawArg)) return null;
    const arg = unwrapParens(rawArg);
    if (ts.isArrayLiteralExpression(arg)) {
      if (arg.elements.some((el) => ts.isOmittedExpression(el) || ts.isSpreadElement(el))) return null;
      for (const el of arg.elements) {
        out.push(source.slice(el.getStart(sf), el.getEnd()));
      }
    } else {
      const ev = evalStaticExpr(arg, constEnv, shadowed);
      if (!ev || ev.kind !== "prim") return null;
      out.push(staticConstToLiteral(ev));
    }
  }

  return `[${out.join(", ")}]`;
}

/**
 * Pass 5c (Oxc `minimize_switch_statements.rs`):
 *   Merge consecutive identical terminated `switch` case bodies:
 *   `case 1: return "ok"; case 2: return "ok";` -> `case 1: case 2: return "ok";`
 */
export function collectSwitchMergeEdits(sw: ts.SwitchStatement, sf: ts.SourceFile, source: string): TextEdit[] {
  const clauses = sw.caseBlock.clauses;
  if (clauses.length < 2) return [];

  const normBody = (stmts: ts.NodeArray<ts.Statement>, isLast: boolean): string | null => {
    if (stmts.length === 0) return null;
    for (const st of stmts) {
      if (ts.isVariableStatement(st) || ts.isFunctionDeclaration(st) || ts.isClassDeclaration(st)) return null;
    }
    const last = stmts[stmts.length - 1]!;
    const terminated =
      ts.isReturnStatement(last) ||
      ts.isThrowStatement(last) ||
      (ts.isBreakStatement(last) && !last.label) ||
      (ts.isContinueStatement(last) && !last.label);
    if (!terminated && !isLast) return null;

    const effective =
      ts.isBreakStatement(last) && !last.label ? stmts.slice(0, stmts.length - 1) : Array.from(stmts);
    if (effective.length === 0) return null;
    return effective
      .map((st) => tokenizeNormalized(source.slice(st.getStart(sf), st.getEnd())))
      .join("|;|");
  };

  const edits: TextEdit[] = [];
  let nextNonEmptyIdx = -1;
  let nextNorm: string | null = null;

  for (let i = clauses.length - 1; i >= 0; i--) {
    const clause = clauses[i]!;
    if (clause.statements.length === 0) continue;
    const isLast = nextNonEmptyIdx === -1;
    const curNorm = normBody(clause.statements, isLast);
    if (curNorm !== null && nextNorm !== null && curNorm === nextNorm) {
      const start = clause.statements[0]!.getFullStart();
      const end = clause.statements[clause.statements.length - 1]!.getEnd();
      edits.push({ start, end, replacement: "" });
    } else {
      nextNonEmptyIdx = i;
      nextNorm = curNorm;
    }
  }

  return edits;
}

/**
 * Wave 7 Pass A (Oxc replace_known_methods.rs): Array.of(a, b) -> [a, b].
 */
export function tryFoldArrayOf(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
  shadowed: ReadonlySet<string>,
): string | null {
  if (shadowed.has("Array")) return null;
  if (!ts.isPropertyAccessExpression(call.expression)) return null;
  if (!ts.isIdentifier(call.expression.expression) || call.expression.expression.text !== "Array") return null;
  if (call.expression.name.text !== "of") return null;
  const args = call.arguments.map((a) => source.slice(a.getStart(sf), a.getEnd())).join(", ");
  return `[${args}]`;
}

/**
 * Wave 7 Pass B (Oxc minimize_expression_in_boolean_context.rs):
 *   - In boolean conditions (if/while/ternary): Boolean(x) -> x, !!x -> x
 *   - Anywhere: !Boolean(x) -> !(x)
 */
export function trySimplifyBooleanContext(
  node: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  shadowed: ReadonlySet<string>,
): string | null {
  const u = unwrapParens(node);
  if (
    ts.isPrefixUnaryExpression(u) &&
    u.operator === ts.SyntaxKind.ExclamationToken &&
    !shadowed.has("Boolean")
  ) {
    const inner = unwrapParens(u.operand);
    if (
      ts.isCallExpression(inner) &&
      ts.isIdentifier(inner.expression) &&
      inner.expression.text === "Boolean" &&
      inner.arguments.length === 1 &&
      !ts.isSpreadElement(inner.arguments[0]!)
    ) {
      return `!(${source.slice(inner.arguments[0]!.getStart(sf), inner.arguments[0]!.getEnd())})`;
    }
  }

  const p = node.parent;
  const isBoolCond =
    (ts.isIfStatement(p) && p.expression === node) ||
    (ts.isWhileStatement(p) && p.expression === node) ||
    (ts.isConditionalExpression(p) && p.condition === node);
  if (!isBoolCond) return null;

  if (
    ts.isPrefixUnaryExpression(u) &&
    u.operator === ts.SyntaxKind.ExclamationToken &&
    ts.isPrefixUnaryExpression(unwrapParens(u.operand)) &&
    (unwrapParens(u.operand) as ts.PrefixUnaryExpression).operator === ts.SyntaxKind.ExclamationToken
  ) {
    const inner = (unwrapParens(u.operand) as ts.PrefixUnaryExpression).operand;
    return `(${source.slice(inner.getStart(sf), inner.getEnd())})`;
  }

  if (
    !shadowed.has("Boolean") &&
    ts.isCallExpression(u) &&
    ts.isIdentifier(u.expression) &&
    u.expression.text === "Boolean" &&
    u.arguments.length === 1 &&
    !ts.isSpreadElement(u.arguments[0]!)
  ) {
    return `(${source.slice(u.arguments[0]!.getStart(sf), u.arguments[0]!.getEnd())})`;
  }

  return null;
}

/**
 * Wave 7 Pass C (Oxc remove_dead_code.rs + keep_var.rs):
 *   Remove unreachable trailing statements after return/throw/break/continue,
 *   ONLY when none contain hoisted var or function declarations.
 */
export function collectUnreachableAfterTermEdits(block: ts.Block): TextEdit[] {
  const stmts = block.statements;
  if (stmts.length < 2) return [];
  let termIdx = -1;
  for (let i = 0; i < stmts.length - 1; i++) {
    const st = stmts[i]!;
    if (
      ts.isReturnStatement(st) ||
      ts.isThrowStatement(st) ||
      ts.isBreakStatement(st) ||
      ts.isContinueStatement(st)
    ) {
      termIdx = i;
      break;
    }
  }
  if (termIdx === -1) return [];

  let hasHoisted = false;
  const checkHoist = (n: ts.Node): void => {
    if (hasHoisted) return;
    if (ts.isFunctionLike(n)) {
      if (ts.isFunctionDeclaration(n)) hasHoisted = true;
      return;
    }
    if (
      ts.isVariableDeclarationList(n) &&
      (n.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0
    ) {
      hasHoisted = true;
      return;
    }
    ts.forEachChild(n, checkHoist);
  };
  for (let i = termIdx + 1; i < stmts.length; i++) {
    checkHoist(stmts[i]!);
  }
  if (hasHoisted) return [];

  return [{
    start: stmts[termIdx + 1]!.getFullStart(),
    end: stmts[stmts.length - 1]!.getEnd(),
    replacement: "",
  }];
}

function tokenizeNormalized(code: string): string {
  const scanner = ts.createScanner(ts.ScriptTarget.Latest, true, ts.LanguageVariant.Standard, code);
  const tokens: string[] = [];
  let tok = scanner.scan();
  while (tok !== ts.SyntaxKind.EndOfFileToken) {
    tokens.push(`${tok}:${scanner.getTokenText()}`);
    tok = scanner.scan();
  }
  return tokens.join(" ");
}
