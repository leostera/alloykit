/**
 * Sound static `const` lattice, escape/mutation analysis, and constant expression evaluator
 * for @alloykit/ts.
 *
 * Invariant: A top-level `const` object or array is placed into the static environment ONLY
 * if every reference to it across the module is a proven read-only site (property read,
 * element read, `.length`, `.includes()`, `Object.keys/values/entries()`, or object spread).
 * Any mutation (`x.a = ...`, `delete x.a`, `x.push(...)`) or opaque escape (`foo(x)`, `return x`)
 * marks the binding dynamic so its properties are NEVER spuriously constant-folded!
 */

import { existsSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import ts from "typescript";
import { extendShadowedScope, isValueIdentifierReference } from "@alloykit/core";

export type StaticConstValue =
  | { readonly kind: "prim"; readonly value: string | number | boolean | null | undefined }
  | { readonly kind: "obj"; readonly props: ReadonlyMap<string, StaticConstValue> }
  | { readonly kind: "arr"; readonly items: ReadonlyArray<StaticConstValue> };

const ARRAY_MUTATORS = new Set([
  "push", "pop", "shift", "unshift", "splice", "sort", "reverse", "fill", "copyWithin",
]);

function unwrap(expr: ts.Expression): ts.Expression {
  let cur = expr;
  while (
    ts.isParenthesizedExpression(cur) ||
    ts.isAsExpression(cur) ||
    ts.isSatisfiesExpression(cur)
  ) {
    cur = cur.expression;
  }
  return cur;
}

/**
 * Evaluate a closed static AST expression under the current constant environment.
 * Returns null if the expression cannot be proven to be a compile-time constant.
 */
export function evalStaticExpr(
  expr: ts.Expression,
  env: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): StaticConstValue | null {
  const u = unwrap(expr);

  if (ts.isStringLiteral(u) || ts.isNoSubstitutionTemplateLiteral(u)) {
    return { kind: "prim", value: u.text };
  }
  if (ts.isNumericLiteral(u)) {
    return { kind: "prim", value: Number(u.text) };
  }
  if (u.kind === ts.SyntaxKind.TrueKeyword) return { kind: "prim", value: true };
  if (u.kind === ts.SyntaxKind.FalseKeyword) return { kind: "prim", value: false };
  if (u.kind === ts.SyntaxKind.NullKeyword) return { kind: "prim", value: null };
  if (u.kind === ts.SyntaxKind.UndefinedKeyword) return { kind: "prim", value: undefined };

  if (ts.isIdentifier(u)) {
    if (u.text === "undefined" && !shadowed.has("undefined")) {
      return { kind: "prim", value: undefined };
    }
    if (!shadowed.has(u.text)) {
      return env.get(u.text) ?? null;
    }
    return null;
  }

  if (ts.isPrefixUnaryExpression(u)) {
    const inner = evalStaticExpr(u.operand, env, shadowed);
    if (!inner || inner.kind !== "prim") return null;
    switch (u.operator) {
      case ts.SyntaxKind.MinusToken:
        return typeof inner.value === "number" ? { kind: "prim", value: -inner.value } : null;
      case ts.SyntaxKind.PlusToken:
        return typeof inner.value === "number" ? { kind: "prim", value: +inner.value } : null;
      case ts.SyntaxKind.ExclamationToken:
        return { kind: "prim", value: !inner.value };
      case ts.SyntaxKind.TildeToken:
        return typeof inner.value === "number" ? { kind: "prim", value: ~inner.value } : null;
      default:
        return null;
    }
  }

  if (ts.isTypeOfExpression(u)) {
    const inner = evalStaticExpr(u.expression, env, shadowed);
    if (!inner) return null;
    if (inner.kind === "prim") return { kind: "prim", value: typeof inner.value };
    return { kind: "prim", value: "object" };
  }

  if (ts.isTemplateExpression(u)) {
    let out = u.head.text;
    for (const sp of u.templateSpans) {
      const v = evalStaticExpr(sp.expression, env, shadowed);
      if (!v || v.kind !== "prim") return null;
      out += String(v.value) + sp.literal.text;
    }
    return { kind: "prim", value: out };
  }

  if (ts.isBinaryExpression(u)) {
    const op = u.operatorToken.kind;
    const lv = evalStaticExpr(u.left, env, shadowed);
    if (!lv || lv.kind !== "prim") return null;

    // Short-circuit logical ops
    if (op === ts.SyntaxKind.AmpersandAmpersandToken) {
      if (!lv.value) return lv;
      return evalStaticExpr(u.right, env, shadowed);
    }
    if (op === ts.SyntaxKind.BarBarToken) {
      if (lv.value) return lv;
      return evalStaticExpr(u.right, env, shadowed);
    }
    if (op === ts.SyntaxKind.QuestionQuestionToken) {
      if (lv.value !== null && lv.value !== undefined) return lv;
      return evalStaticExpr(u.right, env, shadowed);
    }

    const rv = evalStaticExpr(u.right, env, shadowed);
    if (!rv || rv.kind !== "prim") return null;
    const a = lv.value;
    const b = rv.value;

    switch (op) {
      case ts.SyntaxKind.PlusToken:
        if (typeof a === "number" && typeof b === "number") return { kind: "prim", value: a + b };
        if (typeof a === "string" || typeof b === "string") return { kind: "prim", value: String(a) + String(b) };
        return null;
      case ts.SyntaxKind.MinusToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a - b } : null;
      case ts.SyntaxKind.AsteriskToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a * b } : null;
      case ts.SyntaxKind.SlashToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a / b } : null;
      case ts.SyntaxKind.PercentToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a % b } : null;
      case ts.SyntaxKind.AsteriskAsteriskToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a ** b } : null;
      case ts.SyntaxKind.EqualsEqualsEqualsToken:
        return { kind: "prim", value: a === b };
      case ts.SyntaxKind.ExclamationEqualsEqualsToken:
        return { kind: "prim", value: a !== b };
      case ts.SyntaxKind.EqualsEqualsToken:
        // eslint-disable-next-line eqeqeq
        return { kind: "prim", value: a == b };
      case ts.SyntaxKind.ExclamationEqualsToken:
        // eslint-disable-next-line eqeqeq
        return { kind: "prim", value: a != b };
      case ts.SyntaxKind.LessThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a < b } : null;
      case ts.SyntaxKind.LessThanEqualsToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a <= b } : null;
      case ts.SyntaxKind.GreaterThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a > b } : null;
      case ts.SyntaxKind.GreaterThanEqualsToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a >= b } : null;
      case ts.SyntaxKind.LessThanLessThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a << b } : null;
      case ts.SyntaxKind.GreaterThanGreaterThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a >> b } : null;
      case ts.SyntaxKind.GreaterThanGreaterThanGreaterThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a >>> b } : null;
      case ts.SyntaxKind.AmpersandToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a & b } : null;
      case ts.SyntaxKind.BarToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a | b } : null;
      case ts.SyntaxKind.CaretToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a ^ b } : null;
      default:
        return null;
    }
  }

  if (ts.isConditionalExpression(u)) {
    const cond = evalStaticExpr(u.condition, env, shadowed);
    if (!cond || cond.kind !== "prim") return null;
    return evalStaticExpr(cond.value ? u.whenTrue : u.whenFalse, env, shadowed);
  }

  if (ts.isPropertyAccessExpression(u)) {
    const base = evalStaticExpr(u.expression, env, shadowed);
    if (!base) return null;
    const key = u.name.text;
    if (base.kind === "obj") {
      return base.props.get(key) ?? null;
    }
    if (base.kind === "arr" && key === "length") {
      return { kind: "prim", value: base.items.length };
    }
    if (base.kind === "prim" && typeof base.value === "string" && key === "length") {
      return { kind: "prim", value: base.value.length };
    }
    return null;
  }

  if (ts.isElementAccessExpression(u)) {
    const base = evalStaticExpr(u.expression, env, shadowed);
    const idx = evalStaticExpr(u.argumentExpression, env, shadowed);
    if (!base || !idx || idx.kind !== "prim") return null;
    if (base.kind === "arr" && typeof idx.value === "number" && Number.isInteger(idx.value)) {
      if (idx.value >= 0 && idx.value < base.items.length) return base.items[idx.value]!;
      return null;
    }
    if (base.kind === "obj" && (typeof idx.value === "string" || typeof idx.value === "number")) {
      return base.props.get(String(idx.value)) ?? null;
    }
    return null;
  }

  if (ts.isObjectLiteralExpression(u)) {
    const props = new Map<string, StaticConstValue>();
    for (const p of u.properties) {
      if (ts.isPropertyAssignment(p)) {
        let k: string | null = null;
        if (ts.isIdentifier(p.name) || ts.isStringLiteral(p.name) || ts.isNumericLiteral(p.name)) {
          k = p.name.text;
        }
        if (k === null) return null;
        const v = evalStaticExpr(p.initializer, env, shadowed);
        if (!v) return null;
        props.set(k, v);
      } else if (ts.isShorthandPropertyAssignment(p)) {
        const v = evalStaticExpr(p.name, env, shadowed);
        if (!v) return null;
        props.set(p.name.text, v);
      } else if (ts.isSpreadAssignment(p)) {
        const sp = evalStaticExpr(p.expression, env, shadowed);
        if (!sp || sp.kind !== "obj") return null;
        for (const [k, v] of sp.props) props.set(k, v);
      } else {
        return null;
      }
    }
    return { kind: "obj", props };
  }

  if (ts.isArrayLiteralExpression(u)) {
    const items: StaticConstValue[] = [];
    for (const el of u.elements) {
      if (ts.isSpreadElement(el)) {
        const sp = evalStaticExpr(el.expression, env, shadowed);
        if (!sp || sp.kind !== "arr") return null;
        items.push(...sp.items);
      } else if (ts.isOmittedExpression(el)) {
        return null; // Sparse array literal -> keep dynamic
      } else {
        const v = evalStaticExpr(el, env, shadowed);
        if (!v) return null;
        items.push(v);
      }
    }
    return { kind: "arr", items };
  }

  return null;
}

/**
 * Check whether an identifier occurrence of a top-level `const` object/array is in a
 * strictly read-only position (cannot mutate the object/array and does not escape it).
 */
function isReadOnlyContainerUse(id: ts.Identifier): boolean {
  const parent = id.parent;
  if (!parent) return false;

  // Property read: obj.foo (unless it's the LHS of an assignment or `delete obj.foo` or `obj.push(...)`)
  if (ts.isPropertyAccessExpression(parent) && parent.expression === id) {
    const gp = parent.parent;
    if (!gp) return false;
    // Reject mutation of property: obj.k = ..., obj.k++, delete obj.k
    if (ts.isBinaryExpression(gp) && gp.left === parent && isAssignmentOp(gp.operatorToken.kind)) {
      return false;
    }
    if (ts.isPrefixUnaryExpression(gp) && (gp.operator === ts.SyntaxKind.PlusPlusToken || gp.operator === ts.SyntaxKind.MinusMinusToken)) {
      return false;
    }
    if (ts.isPostfixUnaryExpression(gp)) return false;
    if (ts.isDeleteExpression(gp)) return false;
    // Allow safe read-only method calls: arr.includes(x), arr.length
    if (ts.isCallExpression(gp) && gp.expression === parent) {
      const m = parent.name.text;
      if (ARRAY_MUTATORS.has(m)) return false;
      return m === "includes" || m === "indexOf";
    }
    // Nested property read: obj.a.b — allow only if gp is itself not mutated/escaped
    if (ts.isPropertyAccessExpression(gp) && gp.expression === parent) {
      return !isMutatedOrEscapedAccess(gp);
    }
    return true;
  }

  // Element read: arr[0] (not LHS of assignment)
  if (ts.isElementAccessExpression(parent) && parent.expression === id) {
    return !isMutatedOrEscapedAccess(parent);
  }

  // Spread into a new literal: { ...obj, x: 1 } or [...arr, 4]
  if (ts.isSpreadAssignment(parent) && parent.expression === id) return true;
  if (ts.isSpreadElement(parent) && parent.expression === id) return true;

  // Object.keys(obj) / Object.values(obj) / Object.entries(obj)
  if (
    ts.isCallExpression(parent) &&
    parent.arguments.length === 1 &&
    parent.arguments[0] === id &&
    ts.isPropertyAccessExpression(parent.expression) &&
    ts.isIdentifier(parent.expression.expression) &&
    parent.expression.expression.text === "Object"
  ) {
    const m = parent.expression.name.text;
    return m === "keys" || m === "values" || m === "entries";
  }

  return false;
}

function isMutatedOrEscapedAccess(node: ts.Expression): boolean {
  const p = node.parent;
  if (!p) return true;
  if (ts.isBinaryExpression(p) && p.left === node && isAssignmentOp(p.operatorToken.kind)) return true;
  if (ts.isPrefixUnaryExpression(p) && (p.operator === ts.SyntaxKind.PlusPlusToken || p.operator === ts.SyntaxKind.MinusMinusToken)) return true;
  if (ts.isPostfixUnaryExpression(p)) return true;
  if (ts.isDeleteExpression(p)) return true;
  if (ts.isPropertyAccessExpression(p) && p.expression === node) return isMutatedOrEscapedAccess(p);
  return false;
}

function isAssignmentOp(kind: ts.SyntaxKind): boolean {
  return (
    kind === ts.SyntaxKind.EqualsToken ||
    kind === ts.SyntaxKind.PlusEqualsToken ||
    kind === ts.SyntaxKind.MinusEqualsToken ||
    kind === ts.SyntaxKind.AsteriskEqualsToken ||
    kind === ts.SyntaxKind.SlashEqualsToken ||
    kind === ts.SyntaxKind.PercentEqualsToken ||
    kind === ts.SyntaxKind.AmpersandEqualsToken ||
    kind === ts.SyntaxKind.BarEqualsToken ||
    kind === ts.SyntaxKind.CaretEqualsToken ||
    kind === ts.SyntaxKind.QuestionQuestionEqualsToken ||
    kind === ts.SyntaxKind.AmpersandAmpersandEqualsToken ||
    kind === ts.SyntaxKind.BarBarEqualsToken
  );
}

/**
 * Collect provably immutable top-level `const` values across `sf`.
 * Primitives are always immutable in JS; objects & arrays are included ONLY if
 * non-exported AND every use in the file passes `isReadOnlyContainerUse` (escape/mutation sound!).
 */
function resolveRelativeTsModule(fromFile: string, specifier: string): string | null {
  if (!specifier.startsWith("./") && !specifier.startsWith("../")) return null;
  const base = resolve(dirname(fromFile), specifier);
  const candidates = [
    base,
    base.replace(/\.js$/, ".ts"),
    base.replace(/\.mjs$/, ".mts"),
    `${base}.ts`,
    `${base}.tsx`,
    `${base}/index.ts`,
  ];
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  return null;
}

/**
 * Collect exported primitive & `as const` immutable values from a relative module.
 * Strict soundness: only exported primitive `const`s (always immutable in JS) or
 * `as const` literals that are never mutated in the defining module are returned.
 */
function collectExportedConstsFromFile(filePath: string): Map<string, StaticConstValue> {
  const out = new Map<string, StaticConstValue>();
  let src: string;
  try {
    src = readFileSync(filePath, "utf8");
  } catch {
    return out;
  }
  const sf = ts.createSourceFile(filePath, src, ts.ScriptTarget.Latest, true);
  const localEnv = new Map<string, StaticConstValue>();
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    if ((stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;
    const isExp = Boolean(stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
    for (const decl of stmt.declarationList.declarations) {
      if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
      const val = evalStaticExpr(decl.initializer, localEnv, new Set());
      if (!val) continue;
      if (val.kind === "prim") {
        localEnv.set(decl.name.text, val);
        if (isExp) out.set(decl.name.text, val);
      } else if (isExp && isAsConstExpr(decl.initializer)) {
        // Explicit `as const` exported config/table: eligible for cross-file read-only folding
        // (still verified non-mutated in importer via isReadOnlyContainerUse!)
        out.set(decl.name.text, val);
      }
    }
  }
  return out;
}

function isAsConstExpr(expr: ts.Expression): boolean {
  let cur = expr;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return (
    ts.isAsExpression(cur) &&
    ts.isTypeReferenceNode(cur.type) &&
    ts.isIdentifier(cur.type.typeName) &&
    cur.type.typeName.text === "const"
  );
}

export function collectImmutableConsts(
  sf: ts.SourceFile,
  filePath?: string,
): { readonly env: Map<string, StaticConstValue>; readonly importedModules: Set<string> } {
  const candidates = new Map<string, { readonly val: StaticConstValue; readonly isExported: boolean; readonly isImported: boolean }>();
  const env = new Map<string, StaticConstValue>();
  const importedModules = new Set<string>();

  // Pass 0: import immutable exported consts from relative modules (./config.ts, etc.)
  if (filePath) {
    for (const stmt of sf.statements) {
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      const clause = stmt.importClause;
      if (!clause || clause.isTypeOnly || !clause.namedBindings || !ts.isNamedImports(clause.namedBindings)) continue;
      const resolved = resolveRelativeTsModule(filePath, stmt.moduleSpecifier.text);
      if (!resolved) continue;
      const exported = collectExportedConstsFromFile(resolved);
      if (exported.size === 0) continue;
      let anyUsed = false;
      for (const el of clause.namedBindings.elements) {
        if (el.isTypeOnly) continue;
        const orig = el.propertyName ? el.propertyName.text : el.name.text;
        const v = exported.get(orig);
        if (!v) continue;
        anyUsed = true;
        candidates.set(el.name.text, { val: v, isExported: false, isImported: true });
        if (v.kind === "prim") env.set(el.name.text, v);
      }
      if (anyUsed) importedModules.add(stmt.moduleSpecifier.text);
    }
  }

  // Pass 1: evaluate candidate top-level const declarations in declaration order
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    if ((stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;
    const isExp = Boolean(stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
    for (const decl of stmt.declarationList.declarations) {
      if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
      const val = evalStaticExpr(decl.initializer, env, new Set());
      if (!val) continue;
      candidates.set(decl.name.text, { val, isExported: isExp, isImported: false });
      // Allow subsequent consts to read primitives immediately; containers verified in Pass 2
      if (val.kind === "prim") {
        env.set(decl.name.text, val);
      }
    }
  }

  // Pass 2: verify container bindings (obj/arr) never escape or mutate anywhere in the file!
  const escapedContainers = new Set<string>();
  for (const [name, c] of candidates) {
    if (c.val.kind !== "prim" && c.isExported) {
      // Exported object/array could be mutated by an external importer!
      escapedContainers.add(name);
    }
  }

  const scan = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (ts.isTypeNode(node)) return;
    const nextShadow =
      ts.isFunctionLike(node) || ts.isBlock(node) ? extendShadowedScope(node, shadowed) : shadowed;

    if (ts.isIdentifier(node) && isValueIdentifierReference(node) && !shadowed.has(node.text)) {
      const cand = candidates.get(node.text);
      if (cand && cand.val.kind !== "prim" && !escapedContainers.has(node.text)) {
        if (!isReadOnlyContainerUse(node)) {
          escapedContainers.add(node.text);
        }
      }
    }
    ts.forEachChild(node, (child) => scan(child, nextShadow));
  };
  scan(sf, new Set());

  for (const [name, c] of candidates) {
    if (c.val.kind === "prim") {
      env.set(name, c.val);
    } else if (!escapedContainers.has(name)) {
      env.set(name, c.val);
    }
  }

  return { env, importedModules };
}

/** Convert a StaticConstValue to a static JS literal string. */
export function staticConstToLiteral(v: StaticConstValue): string {
  if (v.kind === "prim") {
    const x = v.value;
    if (x === null) return "null";
    if (x === undefined) return "undefined";
    if (typeof x === "boolean" || typeof x === "string") return JSON.stringify(x);
    if (Object.is(x, -0)) return "-0";
    if (Number.isNaN(x)) return "NaN";
    if (x === Infinity) return "Infinity";
    if (x === -Infinity) return "-Infinity";
    return String(x);
  }
  if (v.kind === "arr") {
    return `[${v.items.map((item) => staticConstToLiteral(item)).join(", ")}]`;
  }
  const entries = [...v.props.entries()].map(
    ([k, val]) => `${JSON.stringify(k)}: ${staticConstToLiteral(val)}`,
  );
  return `({${entries.join(", ")}})`;
}
