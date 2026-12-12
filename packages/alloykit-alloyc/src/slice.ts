/**
 * Zero-`node_modules` in-bundle transitive expression slicer & isolated evaluator.
 *
 * Unlike pre-bundle slicing (which invokes esbuild to resolve `node_modules`),
 * an already-bundled JS file ALREADY contains every library definition inline.
 * This slicer extracts only the minimal top-level statements needed to evaluate
 * target expressions (such as Zod/Valibot/ArkType/Yup schemas), tracks hidden
 * `globalThis` initialization statements (e.g. Zod v4's `globalThis.__zod_globalConfig`),
 * and executes the slice directly in isolation.
 */

import { createHash } from "node:crypto";
import { rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import ts from "typescript";
import { collectBindingNames, isValueIdentifierReference } from "@alloykit/core";

const ROUTE_REG_METHODS = new Set([
  "get",
  "post",
  "put",
  "delete",
  "patch",
  "options",
  "all",
  "use",
  "route",
  "onError",
  "notFound",
]);

function collectRefsInNode(node: ts.Node, out: Set<string>): void {
  if (ts.isIdentifier(node) && isValueIdentifierReference(node)) {
    out.add(node.text);
    return;
  }
  if (ts.isShorthandPropertyAssignment(node)) {
    out.add(node.name.text);
    return;
  }
  ts.forEachChild(node, (c) => collectRefsInNode(c, out));
}

function looksLikeRouteRegistration(expr: ts.Expression): boolean {
  let cur = expr;
  while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
    if (ROUTE_REG_METHODS.has(cur.expression.name.text)) return true;
    cur = cur.expression.expression;
  }
  return false;
}

/**
 * Build a self-contained ESM slice directly from `source` evaluating all `targets`
 * (each `{ key, expr }`) with ZERO external imports.
 */
export function sliceInBundleTargets(
  sf: ts.SourceFile,
  source: string,
  targets: ReadonlyArray<{ readonly key: string; readonly expr: ts.Expression }>,
): string {
  const defs = new Map<string, number>();
  const stmtNames: Array<Set<string>> = [];
  const bareExprStmts: Array<{ readonly idx: number; readonly refs: Set<string> }> = [];

  sf.statements.forEach((stmt, idx) => {
    const names = new Set<string>();
    if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        collectBindingNames(d.name, names);
      }
    } else if ((ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) && stmt.name) {
      names.add(stmt.name.text);
    } else if (ts.isExpressionStatement(stmt)) {
      if (!looksLikeRouteRegistration(stmt.expression)) {
        const refs = new Set<string>();
        collectRefsInNode(stmt, refs);
        bareExprStmts.push({ idx, refs });
      }
    }
    stmtNames.push(names);
    for (const n of names) defs.set(n, idx);
  });

  // Map declared identifier (and `globalThis`) -> bare init/export statements that populate it
  const mutatorsByName = new Map<string, number[]>();
  for (const bc of bareExprStmts) {
    for (const r of bc.refs) {
      let arr = mutatorsByName.get(r);
      if (!arr) {
        arr = [];
        mutatorsByName.set(r, arr);
      }
      arr.push(bc.idx);
    }
  }

  const included = new Set<number>();
  const visitedNames = new Set<string>();
  const queue: number[] = [];

  const enqueueRefs = (refs: ReadonlySet<string>): void => {
    if (refs.has("globalThis")) {
      const gMuts = mutatorsByName.get("globalThis");
      if (gMuts) {
        for (const mi of gMuts) {
          if (!included.has(mi)) {
            included.add(mi);
            queue.push(mi);
          }
        }
      }
    }
    for (const r of refs) {
      if (visitedNames.has(r)) continue;
      visitedNames.add(r);
      const dIdx = defs.get(r);
      if (dIdx !== undefined && !included.has(dIdx)) {
        included.add(dIdx);
        queue.push(dIdx);
      }
    }
  };

  for (const t of targets) {
    const refs = new Set<string>();
    collectRefsInNode(t.expr, refs);
    enqueueRefs(refs);
  }

  while (queue.length > 0) {
    const curIdx = queue.pop()!;
    const stmt = sf.statements[curIdx]!;
    for (const dn of stmtNames[curIdx]!) {
      const muts = mutatorsByName.get(dn);
      if (muts) {
        for (const mi of muts) {
          if (!included.has(mi)) {
            included.add(mi);
            queue.push(mi);
          }
        }
      }
    }
    const refs = new Set<string>();
    collectRefsInNode(stmt, refs);
    enqueueRefs(refs);
  }

  const ordered = [...included].sort((a, b) => a - b);
  const parts: string[] = [];
  for (const idx of ordered) {
    const stmt = sf.statements[idx]!;
    const text = source
      .slice(stmt.getStart(sf), stmt.getEnd())
      .replace(/^export\s+(?:default\s+)?/, "");
    parts.push(text);
  }

  const targetEntries = targets.map((t) => {
    const exprText = source.slice(t.expr.getStart(sf), t.expr.getEnd());
    return `${JSON.stringify(t.key)}: (() => { try { return { ok: true, value: (${exprText}) }; } catch (error) { return { ok: false, error }; } })()`;
  });
  parts.push(`export const __alloyc_values = { ${targetEntries.join(",\n")} };`);
  return parts.join("\n");
}

export type InBundleEvalOutcome =
  | { readonly ok: true; readonly value: unknown }
  | { readonly ok: false; readonly error: unknown };

const inBundleEvalCache = new Map<string, Record<string, InBundleEvalOutcome>>();

/**
 * Evaluate a batch of target expressions directly from a bundled JS file
 * in an isolated temporary `.mjs` module (zero `node_modules` needed).
 */
export async function evaluateInBundleTargets(
  sf: ts.SourceFile,
  source: string,
  targets: ReadonlyArray<{ readonly key: string; readonly expr: ts.Expression }>,
): Promise<Record<string, InBundleEvalOutcome>> {
  if (targets.length === 0) return {};

  const sliceCode = sliceInBundleTargets(sf, source, targets);
  const hash = createHash("sha256").update(sliceCode).digest("hex").slice(0, 16);
  const cached = inBundleEvalCache.get(hash);
  if (cached) return cached;

  const tmpFile = join(tmpdir(), `alloyc-slice-${hash}-${process.pid}.mjs`);
  await writeFile(tmpFile, sliceCode, "utf8");
  try {
    const mod = (await import(pathToFileURL(tmpFile).href)) as {
      readonly __alloyc_values: Record<string, InBundleEvalOutcome>;
    };
    const vals = mod.__alloyc_values;
    inBundleEvalCache.set(hash, vals);
    return vals;
  } finally {
    await rm(tmpFile, { force: true }).catch(() => {});
  }
}
