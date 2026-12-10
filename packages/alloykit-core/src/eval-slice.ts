/**
 * Minimal transitive AST dependency slicer + isolated build-time evaluator.
 *
 * Given an expression inside a TypeScript source file (e.g. a Schema or Layer),
 * computes only the local statements and imports transitively referenced by that
 * expression, bundles the slice with esbuild into a temporary .mjs module, and
 * dynamically imports it in Node/Bun to obtain the live build-time value.
 */

import { createHash } from "node:crypto";
import { rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import ts from "typescript";
import { collectBindingNames, isValueIdentifierReference } from "./scope.js";

function collectFreeIdentifiers(node: ts.Node, out: Set<string>): void {
  const visit = (n: ts.Node) => {
    if (ts.isExpressionWithTypeArguments(n)) {
      visit(n.expression);
      return;
    }
    if (ts.isTypeNode(n)) return;
    if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
      out.add(n.text);
      return;
    }
    ts.forEachChild(n, visit);
  };
  visit(node);
}

interface TopLevelDef {
  readonly stmt: ts.Statement;
  readonly index: number;
  readonly names: ReadonlySet<string>;
}

function indexTopLevelDefs(sf: ts.SourceFile): Map<string, TopLevelDef> {
  const map = new Map<string, TopLevelDef>();
  sf.statements.forEach((stmt, index) => {
    const names = new Set<string>();
    if (ts.isImportDeclaration(stmt) && stmt.importClause && !stmt.importClause.isTypeOnly) {
      if (stmt.importClause.name) names.add(stmt.importClause.name.text);
      const nb = stmt.importClause.namedBindings;
      if (nb && ts.isNamespaceImport(nb)) names.add(nb.name.text);
      if (nb && ts.isNamedImports(nb)) {
        for (const el of nb.elements) {
          if (!el.isTypeOnly) names.add(el.name.text);
        }
      }
    } else if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        collectBindingNames(d.name, names);
      }
    } else if ((ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) && stmt.name) {
      names.add(stmt.name.text);
    } else if (ts.isEnumDeclaration(stmt)) {
      names.add(stmt.name.text);
    }

    if (names.size > 0) {
      const def: TopLevelDef = { stmt, index, names };
      for (const n of names) {
        map.set(n, def);
      }
    }
  });
  return map;
}

/**
 * Build the minimal self-contained TypeScript module exporting `__alloy_value`
 * for `targetExpr` from `sf`.
 */
export function sliceExpressionSource(
  sf: ts.SourceFile,
  source: string,
  targetExpr: ts.Expression,
): string {
  const defs = indexTopLevelDefs(sf);
  const includedIndices = new Set<number>();
  const queue: Array<ts.Node> = [targetExpr];
  const visitedNames = new Set<string>();

  while (queue.length > 0) {
    const cur = queue.pop()!;
    const refs = new Set<string>();
    collectFreeIdentifiers(cur, refs);
    for (const ref of refs) {
      if (visitedNames.has(ref)) continue;
      visitedNames.add(ref);
      const def = defs.get(ref);
      if (def && !includedIndices.has(def.index)) {
        includedIndices.add(def.index);
        queue.push(def.stmt);
      }
    }
  }

  const ordered = [...includedIndices].sort((a, b) => a - b);
  const parts: string[] = [];
  for (const idx of ordered) {
    const stmt = sf.statements[idx]!;
    // Strip leading `export ` keyword so the slice stays cleanly scoped
    let text = source.slice(stmt.getStart(sf), stmt.getEnd());
    text = text.replace(/^export\s+(?:default\s+)?/, "");
    parts.push(text);
  }
  const exprText = source.slice(targetExpr.getStart(sf), targetExpr.getEnd());
  parts.push(`export const __alloy_value = (${exprText});`);
  return parts.join("\n");
}

const evalCache = new Map<string, unknown>();

/**
 * Evaluate a minimal TypeScript expression slice at build time using esbuild
 * and dynamic `import()`. Results are memoized by slice content hash.
 */
export async function evaluateExpressionSlice(
  sf: ts.SourceFile,
  source: string,
  filePath: string,
  targetExpr: ts.Expression,
  nodePaths?: ReadonlyArray<string>,
): Promise<unknown> {
  const sliceCode = sliceExpressionSource(sf, source, targetExpr);
  const resolveDir = dirname(filePath);
  const hash = createHash("sha256").update(resolveDir).update("\0").update(sliceCode).digest("hex").slice(0, 16);

  if (evalCache.has(hash)) {
    return evalCache.get(hash);
  }

  const mod = await buildAndImportSlice(sliceCode, resolveDir, hash, nodePaths);
  const val = mod.__alloy_value;
  evalCache.set(hash, val);
  return val;
}

export type BatchedSliceOutcome =
  | { readonly ok: true; readonly value: unknown }
  | { readonly ok: false; readonly error: unknown };

/**
 * Evaluate multiple expressions from the SAME SourceFile in ONE batched esbuild + import() pass!
 * Preserves per-expression error isolation: if the batched bundle fails to compile (e.g. one
 * expression references an unresolvable import), falls back cleanly to per-expression evaluation.
 */
export async function evaluateExpressionSlices(
  sf: ts.SourceFile,
  source: string,
  filePath: string,
  targetExprs: ReadonlyArray<ts.Expression>,
  nodePaths?: ReadonlyArray<string>,
): Promise<ReadonlyArray<BatchedSliceOutcome>> {
  if (targetExprs.length === 0) return [];
  if (targetExprs.length === 1) {
    try {
      const value = await evaluateExpressionSlice(sf, source, filePath, targetExprs[0]!, nodePaths);
      return [{ ok: true, value }];
    } catch (error) {
      return [{ ok: false, error }];
    }
  }

  const resolveDir = dirname(filePath);
  const results: Array<BatchedSliceOutcome | undefined> = new Array(targetExprs.length);
  const missing: Array<{ readonly index: number; readonly expr: ts.Expression; readonly hash: string }> = [];

  for (let i = 0; i < targetExprs.length; i++) {
    const expr = targetExprs[i]!;
    const singleCode = sliceExpressionSource(sf, source, expr);
    const h = createHash("sha256").update(resolveDir).update("\0").update(singleCode).digest("hex").slice(0, 16);
    if (evalCache.has(h)) {
      results[i] = { ok: true, value: evalCache.get(h) };
    } else {
      missing.push({ index: i, expr, hash: h });
    }
  }

  if (missing.length === 0) {
    return results as BatchedSliceOutcome[];
  }

  // Build ONE union slice for all uncached expressions in this file!
  const defs = indexTopLevelDefs(sf);
  const includedIndices = new Set<number>();
  const queue: Array<ts.Node> = missing.map((m) => m.expr);
  const visitedNames = new Set<string>();

  while (queue.length > 0) {
    const cur = queue.pop()!;
    const refs = new Set<string>();
    collectFreeIdentifiers(cur, refs);
    for (const ref of refs) {
      if (visitedNames.has(ref)) continue;
      visitedNames.add(ref);
      const def = defs.get(ref);
      if (def && !includedIndices.has(def.index)) {
        includedIndices.add(def.index);
        queue.push(def.stmt);
      }
    }
  }

  const ordered = [...includedIndices].sort((a, b) => a - b);
  const parts: string[] = [];
  for (const idx of ordered) {
    const stmt = sf.statements[idx]!;
    let text = source.slice(stmt.getStart(sf), stmt.getEnd());
    text = text.replace(/^export\s+(?:default\s+)?/, "");
    parts.push(text);
  }
  const itemExprs = missing.map((m) => {
    const exprText = source.slice(m.expr.getStart(sf), m.expr.getEnd());
    return `(() => { try { return { ok: true, value: (${exprText}) }; } catch (error) { return { ok: false, error }; } })()`;
  });
  parts.push(`export const __alloy_values = [${itemExprs.join(",\n")}];`);
  const batchCode = parts.join("\n");
  const batchHash = createHash("sha256").update(resolveDir).update("\0batch\0").update(batchCode).digest("hex").slice(0, 16);

  try {
    const mod = await buildAndImportSlice(batchCode, resolveDir, batchHash, nodePaths);
    const vals = mod.__alloy_values as ReadonlyArray<BatchedSliceOutcome>;
    for (let j = 0; j < missing.length; j++) {
      const m = missing[j]!;
      const outcome = vals[j] ?? { ok: false, error: new Error("Missing batched slice outcome") };
      if (outcome.ok) evalCache.set(m.hash, outcome.value);
      results[m.index] = outcome;
    }
    return results as BatchedSliceOutcome[];
  } catch {
    // Isolate failing expression(s) by falling back to individual evaluation
    for (const m of missing) {
      try {
        const value = await evaluateExpressionSlice(sf, source, filePath, m.expr, nodePaths);
        results[m.index] = { ok: true, value };
      } catch (error) {
        results[m.index] = { ok: false, error };
      }
    }
    return results as BatchedSliceOutcome[];
  }
}

async function buildAndImportSlice(
  sliceCode: string,
  resolveDir: string,
  hash: string,
  nodePaths?: ReadonlyArray<string>,
): Promise<Record<string, unknown>> {
  const esbuild = await import("esbuild");
  const built = await esbuild.build({
    stdin: {
      contents: sliceCode,
      resolveDir,
      loader: "ts",
      sourcefile: `__alloy_slice_${hash}.ts`,
    },
    bundle: true,
    write: false,
    format: "esm",
    platform: "node",
    nodePaths: nodePaths ? [...nodePaths] : [join(process.cwd(), "node_modules")],
    plugins: [
      {
        name: "alloykit-cloudflare-virtual-stub",
        setup(build) {
          build.onResolve({ filter: /^cloudflare:/ }, (args) => ({
            path: args.path,
            namespace: "alloykit-cf-stub",
          }));
          build.onLoad({ filter: /.*/, namespace: "alloykit-cf-stub" }, (args) => {
            if (args.path === "cloudflare:workers") {
              return {
                contents: [
                  "export class DurableObject { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }",
                  "export class WorkerEntrypoint { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }",
                  "export class WorkflowEntrypoint { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }",
                  "export class RpcTarget {}",
                  "export class RpcStub {}",
                  "export const env = {};",
                  "export function waitUntil() {}",
                  "export default {};",
                ].join("\n"),
                loader: "js",
              };
            }
            return { contents: "export default {};", loader: "js" };
          });
        },
      },
    ],
    logLevel: "silent",
  });

  const output = built.outputFiles[0];
  if (!output) {
    throw new Error("[alloykit] esbuild produced no output for build-time slice");
  }

  const tmpFile = join(tmpdir(), `alloykit-slice-${hash}-${process.pid}.mjs`);
  await writeFile(tmpFile, output.text, "utf8");
  try {
    return (await import(pathToFileURL(tmpFile).href)) as Record<string, unknown>;
  } finally {
    await rm(tmpFile, { force: true }).catch(() => {});
  }
}
