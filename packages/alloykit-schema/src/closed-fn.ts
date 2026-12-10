/**
 * Pure closed-function verifier for AOT inlining of zero-capture predicates and
 * transforms (`v.custom`, `v.check`, `v.transform`).
 *
 * Soundness invariant:
 *   Returns the function's JS source ONLY when the function is synchronous,
 *   non-generator, non-native, non-bound, contains no `this`/`super`/`eval`/
 *   `new Function`/`import()`/`with`, parses with zero syntax errors, and every
 *   free value identifier belongs to the strict built-in pure JS global allowlist.
 *   Any closure capturing a local/module variable returns `null` (clean fallback).
 */

import ts from "typescript";
import { collectBindingNames, extendShadowedScope, isValueIdentifierReference } from "@alloykit/core";

const PURE_GLOBAL_ALLOWLIST = new Set<string>([
  "undefined",
  "NaN",
  "Infinity",
  "Object",
  "Array",
  "Number",
  "String",
  "Boolean",
  "BigInt",
  "Math",
  "Date",
  "RegExp",
  "JSON",
  "Map",
  "Set",
  "URL",
  "URLSearchParams",
  "Symbol",
  "Error",
  "TypeError",
  "RangeError",
  "isNaN",
  "isFinite",
  "parseInt",
  "parseFloat",
  "encodeURI",
  "decodeURI",
  "encodeURIComponent",
  "decodeURIComponent",
  "atob",
  "btoa",
  "Uint8Array",
  "Int8Array",
  "Uint16Array",
  "Int16Array",
  "Uint32Array",
  "Int32Array",
  "Float32Array",
  "Float64Array",
  "ArrayBuffer",
  "DataView",
]);

function collectFunctionScopeVars(node: ts.Node, out: Set<string>, isRoot: boolean): void {
  if (!isRoot && ts.isFunctionLike(node)) return;
  if (
    ts.isVariableDeclarationList(node) &&
    (node.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0
  ) {
    for (const d of node.declarations) collectBindingNames(d.name, out);
  } else if (!isRoot && ts.isFunctionDeclaration(node) && node.name) {
    out.add(node.name.text);
  }
  ts.forEachChild(node, (c) => collectFunctionScopeVars(c, out, false));
}

/**
 * Verify that a live JS function is completely closed (zero free non-builtin
 * variables, no `this`/`super`/`eval`/`Function`, sync non-generator) and
 * return its parenthesizable JS source text, or `null` if unsafe to inline AOT.
 */
export function extractClosedPureFn(fn: unknown): string | null {
  if (typeof fn !== "function") return null;
  if (fn.name && fn.name.startsWith("bound ")) return null;

  let rawSrc: string;
  try {
    rawSrc = Function.prototype.toString.call(fn).trim();
  } catch {
    return null;
  }
  if (!rawSrc || rawSrc.includes("[native code]")) return null;

  const wrapped = `(${rawSrc});`;
  const sf = ts.createSourceFile("closed_fn.js", wrapped, ts.ScriptTarget.ESNext, true, ts.ScriptKind.JS);

  // Reject any syntax errors (use internal parseDiagnostics via ts.getPreEmitDiagnostics-free check)
  const parseDiags = (sf as unknown as { parseDiagnostics?: ReadonlyArray<unknown> }).parseDiagnostics;
  if (parseDiags && parseDiags.length > 0) return null;
  if (sf.statements.length !== 1) return null;

  const stmt = sf.statements[0]!;
  if (!ts.isExpressionStatement(stmt)) return null;
  let expr = stmt.expression;
  while (ts.isParenthesizedExpression(expr)) expr = expr.expression;
  if (!ts.isArrowFunction(expr) && !ts.isFunctionExpression(expr)) return null;

  // Reject async functions and generators
  const mods = ts.canHaveModifiers(expr) ? ts.getModifiers(expr) : undefined;
  if (mods?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return null;
  if (ts.isFunctionExpression(expr) && expr.asteriskToken) return null;

  let safe = true;

  const initialScope = new Set<string>();
  if (ts.isFunctionExpression(expr)) {
    if (expr.name) initialScope.add(expr.name.text);
    initialScope.add("arguments");
  }
  for (const p of expr.parameters) collectBindingNames(p.name, initialScope);
  collectFunctionScopeVars(expr.body, initialScope, true);

  const visit = (n: ts.Node, scope: ReadonlySet<string>): void => {
    if (!safe) return;

    // Disallow `this`, `super`, `with`, dynamic `import()`, `eval`, `Function`
    if (
      n.kind === ts.SyntaxKind.ThisKeyword ||
      n.kind === ts.SyntaxKind.SuperKeyword ||
      ts.isWithStatement(n) ||
      (ts.isCallExpression(n) && n.expression.kind === ts.SyntaxKind.ImportKeyword) ||
      ts.isMetaProperty(n)
    ) {
      safe = false;
      return;
    }

    // Disallow `eval` or `Function` even as property-free references
    if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
      const name = n.text;
      if (name === "eval" || name === "Function") {
        safe = false;
        return;
      }
      if (!scope.has(name) && !PURE_GLOBAL_ALLOWLIST.has(name)) {
        safe = false;
        return;
      }
      return;
    }

    // For nested functions, include their hoisted `var` declarations + `arguments` (if non-arrow)
    let nextScope = n !== expr ? extendShadowedScope(n, scope) : scope;
    if (n !== expr && ts.isFunctionLike(n)) {
      const extra = new Set<string>(nextScope);
      if (!ts.isArrowFunction(n)) extra.add("arguments");
      collectFunctionScopeVars(n, extra, true);
      nextScope = extra;
    }

    ts.forEachChild(n, (c) => visit(c, nextScope));
  };

  for (const p of expr.parameters) {
    // Visit binding patterns too so destructuring defaults / computed keys like `({ [K]: a = FREE }) => a` are checked!
    visit(p.name, initialScope);
    if (p.initializer) visit(p.initializer, initialScope);
  }
  visit(expr.body, initialScope);

  return safe ? rawSrc : null;
}
