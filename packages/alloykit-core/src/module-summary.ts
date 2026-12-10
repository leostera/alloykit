/**
 * Cross-module summary cache (`.akx`, inspired by OCaml `.cmx` & ReScript `.cmj`)
 * and shared TypeScript AST parse cache for @alloykit/core.
 *
 * Eliminates redundant `readFileSync` + `ts.createSourceFile` calls across
 * adapters and exposes lightweight per-module summaries: exported constants,
 * function arities (including curried arities), purity, and return-value shapes.
 */

import { readFileSync, statSync } from "node:fs";
import { dirname, resolve } from "node:path";
import ts from "typescript";

export type ReturnValueShape =
  | "array"
  | "object"
  | "string"
  | "number"
  | "boolean"
  | "nonNull"
  | "unknown";

export interface ExportedFnSummary {
  readonly name: string;
  readonly arity: number;
  /** Non-empty when declared as a curried arrow chain e.g. `(a) => (b) => ...` -> `[1, 1]`. */
  readonly curriedArities: ReadonlyArray<number>;
  readonly isPure: boolean;
  readonly returnShape: ReturnValueShape;
}

export interface ModuleSummary {
  readonly filePath: string;
  readonly mtimeMs: number;
  readonly size: number;
  readonly exportedPrimitives: ReadonlyMap<string, string | number | boolean | null | undefined>;
  readonly exportedFunctions: ReadonlyMap<string, ExportedFnSummary>;
  readonly sideEffectFree: boolean;
}

interface CachedAstEntry {
  readonly mtimeMs: number;
  readonly size: number;
  readonly source: string;
  readonly sf: ts.SourceFile;
}

interface CachedMemoryAst {
  readonly source: string;
  readonly sf: ts.SourceFile;
}

const diskAstCache = new Map<string, CachedAstEntry>();
const memAstCache = new Map<string, CachedMemoryAst>();
const summaryCache = new Map<string, ModuleSummary>();

/**
 * Return a cached `ts.SourceFile` for in-memory `source`, avoiding redundant
 * reparsing when multiple AlloyKit adapters inspect the same file text.
 */
export function getSharedSourceFile(filePath: string, source: string): ts.SourceFile {
  const cached = memAstCache.get(filePath);
  if (cached && cached.source === source) return cached.sf;
  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.Latest, true);
  if (memAstCache.size > 512) memAstCache.clear();
  memAstCache.set(filePath, { source, sf });
  return sf;
}

/**
 * Read and parse a TypeScript file from disk using `(mtimeMs, size)` caching.
 */
export function readCachedSourceFile(filePath: string): { readonly source: string; readonly sf: ts.SourceFile; readonly mtimeMs: number; readonly size: number } | null {
  try {
    const st = statSync(filePath);
    const cached = diskAstCache.get(filePath);
    if (cached && cached.mtimeMs === st.mtimeMs && cached.size === st.size) {
      return cached;
    }
    const source = readFileSync(filePath, "utf8");
    const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.Latest, true);
    const entry: CachedAstEntry = { mtimeMs: st.mtimeMs, size: st.size, source, sf };
    if (diskAstCache.size > 512) diskAstCache.clear();
    diskAstCache.set(filePath, entry);
    return entry;
  } catch {
    return null;
  }
}

/** Resolve a relative TypeScript/JavaScript module specifier from `fromFile`. */
export function resolveRelativeModulePath(fromFile: string, specifier: string): string | null {
  if (!specifier.startsWith(".")) return null;
  const base = resolve(dirname(fromFile), specifier);
  const candidates: string[] = [];
  if (base.endsWith(".js") || base.endsWith(".mjs") || base.endsWith(".cjs")) {
    const stem = base.replace(/\.[mc]?js$/, "");
    candidates.push(`${stem}.ts`, `${stem}.tsx`, `${stem}.mts`, base);
  } else {
    candidates.push(base, `${base}.ts`, `${base}.tsx`, `${base}.mts`, `${base}.js`, `${base}/index.ts`, `${base}/index.js`);
  }
  for (const c of candidates) {
    try {
      if (statSync(c).isFile()) return c;
    } catch {
      // try next candidate
    }
  }
  return null;
}

function unwrapExpr(e: ts.Expression): ts.Expression {
  let cur = e;
  while (
    ts.isParenthesizedExpression(cur) ||
    ts.isAsExpression(cur) ||
    ts.isSatisfiesExpression(cur) ||
    ts.isNonNullExpression(cur)
  ) {
    cur = cur.expression;
  }
  return cur;
}

function inferExprShape(raw: ts.Expression): ReturnValueShape {
  const e = unwrapExpr(raw);
  if (ts.isArrayLiteralExpression(e)) return "array";
  if (ts.isObjectLiteralExpression(e)) return "object";
  if (ts.isStringLiteral(e) || ts.isNoSubstitutionTemplateLiteral(e) || ts.isTemplateExpression(e)) return "string";
  if (ts.isNumericLiteral(e)) return "number";
  if (e.kind === ts.SyntaxKind.TrueKeyword || e.kind === ts.SyntaxKind.FalseKeyword) return "boolean";
  if (ts.isNewExpression(e)) return "nonNull";
  if (ts.isCallExpression(e) && ts.isPropertyAccessExpression(e.expression)) {
    const m = e.expression.name.text;
    if (m === "map" || m === "filter" || m === "slice" || m === "concat" || m === "split") return "array";
    if (m === "join" || m === "trim" || m === "toLowerCase" || m === "toUpperCase") return "string";
  }
  return "unknown";
}

function inferFunctionShape(fn: ts.FunctionLikeDeclarationBase): ReturnValueShape {
  if (!fn.body) return "unknown";
  if (!ts.isBlock(fn.body)) return inferExprShape(fn.body);
  let shape: ReturnValueShape | null = null;
  let aborted = false;
  const walk = (n: ts.Node): void => {
    if (aborted) return;
    if (n !== fn && ts.isFunctionLike(n)) return;
    if (ts.isReturnStatement(n)) {
      if (!n.expression) {
        aborted = true;
        return;
      }
      const s = inferExprShape(n.expression);
      if (shape === null) shape = s;
      else if (shape !== s) shape = "unknown";
    }
    ts.forEachChild(n, walk);
  };
  walk(fn.body);
  return aborted || shape === null ? "unknown" : shape;
}

function checkSimplePurity(node: ts.Node): boolean {
  let pure = true;
  const walk = (n: ts.Node): void => {
    if (!pure) return;
    if (
      ts.isAwaitExpression(n) ||
      ts.isThrowStatement(n) ||
      ts.isDeleteExpression(n) ||
      n.kind === ts.SyntaxKind.ThisKeyword ||
      ts.isCallExpression(n) ||
      ts.isNewExpression(n)
    ) {
      pure = false;
      return;
    }
    if (
      ts.isBinaryExpression(n) &&
      n.operatorToken.kind >= ts.SyntaxKind.FirstAssignment &&
      n.operatorToken.kind <= ts.SyntaxKind.LastAssignment
    ) {
      pure = false;
      return;
    }
    ts.forEachChild(n, walk);
  };
  walk(node);
  return pure;
}

function extractCurriedArities(fn: ts.Expression): number[] {
  const arities: number[] = [];
  let cur: ts.Expression = unwrapExpr(fn);
  while (ts.isArrowFunction(cur) && !ts.isBlock(cur.body)) {
    arities.push(cur.parameters.length);
    const next = unwrapExpr(cur.body);
    if (!ts.isArrowFunction(next)) break;
    cur = next;
  }
  if (arities.length === 1 && ts.isArrowFunction(cur) && (ts.isBlock(cur.body) || !ts.isArrowFunction(unwrapExpr(cur.body)))) {
    return [];
  }
  return arities.length >= 2 ? arities : [];
}

function tryEvalSimplePrimitive(raw: ts.Expression): { readonly ok: true; readonly value: string | number | boolean | null | undefined } | null {
  const e = unwrapExpr(raw);
  if (ts.isStringLiteral(e) || ts.isNoSubstitutionTemplateLiteral(e)) return { ok: true, value: e.text };
  if (ts.isNumericLiteral(e)) return { ok: true, value: Number(e.text) };
  if (ts.isPrefixUnaryExpression(e) && e.operator === ts.SyntaxKind.MinusToken && ts.isNumericLiteral(e.operand)) {
    return { ok: true, value: -Number(e.operand.text) };
  }
  if (e.kind === ts.SyntaxKind.TrueKeyword) return { ok: true, value: true };
  if (e.kind === ts.SyntaxKind.FalseKeyword) return { ok: true, value: false };
  if (e.kind === ts.SyntaxKind.NullKeyword) return { ok: true, value: null };
  if (ts.isIdentifier(e) && e.text === "undefined") return { ok: true, value: undefined };
  return null;
}

/**
 * Compute or retrieve the cached `.akx` summary for a TypeScript module on disk.
 */
export function getModuleSummary(filePath: string): ModuleSummary | null {
  const cachedAst = readCachedSourceFile(filePath);
  if (!cachedAst) return null;
  const prev = summaryCache.get(filePath);
  if (prev && prev.mtimeMs === cachedAst.mtimeMs && prev.size === cachedAst.size) {
    return prev;
  }

  const { sf, mtimeMs, size } = cachedAst;
  const exportedPrimitives = new Map<string, string | number | boolean | null | undefined>();
  const exportedFunctions = new Map<string, ExportedFnSummary>();
  let sideEffectFree = true;

  for (const stmt of sf.statements) {
    const isExp =
      ts.canHaveModifiers(stmt) &&
      Boolean(ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));

    if (ts.isImportDeclaration(stmt) || ts.isTypeAliasDeclaration(stmt) || ts.isInterfaceDeclaration(stmt)) {
      continue;
    }

    if (ts.isFunctionDeclaration(stmt) && stmt.name && stmt.body) {
      if (isExp) {
        exportedFunctions.set(stmt.name.text, {
          name: stmt.name.text,
          arity: stmt.parameters.length,
          curriedArities: [],
          isPure: checkSimplePurity(stmt.body),
          returnShape: inferFunctionShape(stmt),
        });
      }
      continue;
    }

    if (ts.isVariableStatement(stmt)) {
      const isConst = (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0;
      for (const d of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(d.name) || !d.initializer) {
          sideEffectFree = false;
          continue;
        }
        const init = unwrapExpr(d.initializer);
        const prim = tryEvalSimplePrimitive(init);
        if (prim) {
          if (isExp && isConst) exportedPrimitives.set(d.name.text, prim.value);
          continue;
        }
        if (ts.isArrowFunction(init) || ts.isFunctionExpression(init)) {
          if (isExp && isConst) {
            exportedFunctions.set(d.name.text, {
              name: d.name.text,
              arity: init.parameters.length,
              curriedArities: extractCurriedArities(init),
              isPure: init.body ? checkSimplePurity(init.body) : false,
              returnShape: inferFunctionShape(init),
            });
          }
          continue;
        }
        if (!checkSimplePurity(init)) {
          sideEffectFree = false;
        }
      }
      continue;
    }

    sideEffectFree = false;
  }

  const summary: ModuleSummary = {
    filePath,
    mtimeMs,
    size,
    exportedPrimitives,
    exportedFunctions,
    sideEffectFree,
  };
  if (summaryCache.size > 512) summaryCache.clear();
  summaryCache.set(filePath, summary);
  return summary;
}
