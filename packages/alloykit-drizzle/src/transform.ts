/**
 * Top-level module transformer & AlloyKitAdapter for @alloykit/drizzle.
 */

import ts from "typescript";
import {
  applyTextEdits,
  pruneDeadCode,
  type AlloyKitAdapter,
  type TextEdit,
} from "@alloykit/core";
import {
  analyzeDrizzleModule,
  collectDrizzleImports,
  isDrizzleModuleSpecifier,
} from "./analyze.js";
import { emitDrizzleQuery, type DrizzleRuntimeRefs } from "./codegen.js";
import { AlloyDrizzleUnsupportedError } from "./ir.js";

export interface DrizzleTransformOptions {
  readonly runtimeModule?: string;
  readonly isDrizzleModule?: (specifier: string) => boolean;
  readonly onUnsupported?: "fallback" | "warn" | "error";
  readonly onDiagnostic?: (diag: {
    readonly filePath: string;
    readonly kind: "compiled" | "fallback";
    readonly site: string;
    readonly reason?: string;
  }) => void;
}

export interface DrizzleTransformResult {
  readonly code: string;
  readonly compiledQueries: number;
  readonly fallbackQueries: number;
}

const RUNTIME_REF_MAP: DrizzleRuntimeRefs = {
  bunAll: "__ak_dr_bunAll",
  bunGet: "__ak_dr_bunGet",
  bunRun: "__ak_dr_bunRun",
  bunValues: "__ak_dr_bunValues",
  d1All: "__ak_dr_d1All",
  d1Get: "__ak_dr_d1Get",
  d1Run: "__ak_dr_d1Run",
  d1Values: "__ak_dr_d1Values",
  pgAll: "__ak_dr_pgAll",
  pgRun: "__ak_dr_pgRun",
  encBool: "__ak_dr_encBool",
  decBool: "__ak_dr_decBool",
  encTs: "__ak_dr_encTs",
  decTs: "__ak_dr_decTs",
  encTsMs: "__ak_dr_encTsMs",
  decTsMs: "__ak_dr_decTsMs",
  encPgTs: "__ak_dr_encPgTs",
  decPgTs: "__ak_dr_decPgTs",
  encJson: "__ak_dr_encJson",
  decJson: "__ak_dr_decJson",
  def: "__ak_dr_def",
};

const RUNTIME_EXPORT_NAME: Record<keyof DrizzleRuntimeRefs, string> = {
  bunAll: "_bunAll",
  bunGet: "_bunGet",
  bunRun: "_bunRun",
  bunValues: "_bunValues",
  d1All: "_d1All",
  d1Get: "_d1Get",
  d1Run: "_d1Run",
  d1Values: "_d1Values",
  pgAll: "_pgAll",
  pgRun: "_pgRun",
  encBool: "_encBool",
  decBool: "_decBool",
  encTs: "_encTs",
  decTs: "_decTs",
  encTsMs: "_encTsMs",
  decTsMs: "_decTsMs",
  encPgTs: "_encPgTs",
  decPgTs: "_decPgTs",
  encJson: "_encJson",
  decJson: "_decJson",
  def: "_def",
};

export function transformDrizzleSource(
  source: string,
  filePath: string,
  options: DrizzleTransformOptions = {},
): DrizzleTransformResult | null {
  const matchSpec = options.isDrizzleModule
    ? (s: string) => isDrizzleModuleSpecifier(s) || options.isDrizzleModule!(s)
    : isDrizzleModuleSpecifier;

  if (!source.includes("drizzle")) return null;

  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.Latest, true);
  const imports = collectDrizzleImports(sf, matchSpec);
  if (imports.drizzleFns.size === 0) return null;

  const analysis = analyzeDrizzleModule(sf, source, imports);

  for (const fb of analysis.fallbacks) {
    options.onDiagnostic?.({
      filePath,
      kind: "fallback",
      site: fb.site,
      reason: fb.reason,
    });
    if (options.onUnsupported === "warn") {
      console.warn(`[@alloykit/drizzle] fallback at ${filePath} (${fb.site}): ${fb.reason}`);
    }
  }

  if (options.onUnsupported === "error" && analysis.fallbacks.length > 0) {
    const first = analysis.fallbacks[0]!;
    throw new AlloyDrizzleUnsupportedError(`${first.site}: ${first.reason}`);
  }

  if (analysis.queries.length === 0) {
    if (options.onUnsupported === "error") {
      throw new AlloyDrizzleUnsupportedError(`No statically compilable Drizzle queries found in ${filePath}`);
    }
    return null;
  }

  // Sort and filter out any nested query sites to guarantee non-overlapping text edits
  const sortedQueries = [...analysis.queries].sort(
    (a, b) => a.replaceNode.getStart(sf) - b.replaceNode.getStart(sf),
  );
  const acceptedQueries: typeof sortedQueries = [];
  const failedDbIds = new Set<number>();
  for (const q of sortedQueries) {
    const qStart = q.replaceNode.getStart(sf);
    const qEnd = q.replaceNode.getEnd();
    const nested = acceptedQueries.some(
      (p) => qStart >= p.replaceNode.getStart(sf) && qEnd <= p.replaceNode.getEnd(),
    );
    if (!nested) {
      acceptedQueries.push(q);
    } else {
      failedDbIds.add(q.db.id);
    }
  }

  const edits: TextEdit[] = [];
  const allUsedRuntime = new Set<keyof DrizzleRuntimeRefs>();
  const compiledDbIds = new Set<number>();
  let compiledQueries = 0;
  let fallbackQueries = analysis.fallbacks.length;

  for (const q of acceptedQueries) {
    try {
      const emitted = emitDrizzleQuery(q.ir, q.db.clientVarName, RUNTIME_REF_MAP);
      for (const r of emitted.usedRuntime) allUsedRuntime.add(r);
      edits.push({
        start: q.replaceNode.getStart(sf),
        end: q.replaceNode.getEnd(),
        replacement: emitted.code,
      });
      compiledDbIds.add(q.db.id);
      compiledQueries++;
      options.onDiagnostic?.({ filePath, kind: "compiled", site: q.siteLabel });
    } catch (err) {
      failedDbIds.add(q.db.id);
      fallbackQueries++;
      const reason = err instanceof Error ? err.message : String(err);
      options.onDiagnostic?.({ filePath, kind: "fallback", site: q.siteLabel, reason });
      if (options.onUnsupported === "error") {
        throw err instanceof AlloyDrizzleUnsupportedError
          ? err
          : new AlloyDrizzleUnsupportedError(reason);
      }
      if (options.onUnsupported === "warn") {
        console.warn(`[@alloykit/drizzle] fallback at ${filePath} (${q.siteLabel}): ${reason}`);
      }
    }
  }

  if (compiledQueries === 0) return null;

  // Rewrite each `const db = drizzle(clientExpr)` declaration cleanly:
  //  - If all uses were compiled & db doesn't escape -> `const __ak_dr_c0 = clientExpr;`
  //  - If some uses fell back or db escapes -> `const __ak_dr_c0 = clientExpr; const db = drizzle(__ak_dr_c0, ...);`
  const prunableBindings = new Set<string>();
  for (const t of analysis.tables.values()) {
    prunableBindings.add(t.varName);
  }

  for (const db of analysis.dbBindings) {
    if (!compiledDbIds.has(db.id)) continue;
    const clientSrc = source.slice(db.clientExpr.getStart(sf), db.clientExpr.getEnd());
    const isSingleDecl = db.declStmt.declarationList.declarations.length === 1;

    if (db.canEliminateDrizzleCall && !failedDbIds.has(db.id) && isSingleDecl) {
      edits.push({
        start: db.declStmt.getStart(sf),
        end: db.declStmt.getEnd(),
        replacement: `const ${db.clientVarName} = ${clientSrc};`,
      });
      prunableBindings.add(db.varName);
    } else {
      edits.push({
        start: db.declStmt.getStart(sf),
        end: db.declStmt.getStart(sf),
        replacement: `const ${db.clientVarName} = ${clientSrc};\n`,
      });
      const isShorthandClient =
        db.clientExpr.parent && ts.isShorthandPropertyAssignment(db.clientExpr.parent);
      edits.push({
        start: db.clientExpr.getStart(sf),
        end: db.clientExpr.getEnd(),
        replacement: isShorthandClient ? `client: ${db.clientVarName}` : db.clientVarName,
      });
    }
  }

  let transformed = applyTextEdits(source, edits);

  // Prepend minimal runtime imports only if at least one runtime helper is referenced
  if (allUsedRuntime.size > 0) {
    const runtimeMod = options.runtimeModule ?? "@alloykit/drizzle/runtime";
    const specifiers = [...allUsedRuntime]
      .sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))
      .map((k) => `${RUNTIME_EXPORT_NAME[k]} as ${RUNTIME_REF_MAP[k]}`)
      .join(", ");
    transformed = `import { ${specifiers} } from ${JSON.stringify(runtimeMod)};\n${transformed}`;
  }

  // Strip dead table declarations and dead `drizzle-orm*` imports!
  transformed = pruneDeadCode(transformed, filePath, {
    prunableModules: matchSpec,
    prunableBindings,
  });

  return {
    code: transformed,
    compiledQueries,
    fallbackQueries,
  };
}

/** Built-in AlloyKitAdapter implementation for @alloykit/drizzle. */
export function drizzleAdapter(options: DrizzleTransformOptions = {}): AlloyKitAdapter {
  return {
    name: "@alloykit/drizzle",
    transform(source, filePath, ctx) {
      const res = transformDrizzleSource(source, filePath, {
        ...options,
        ...(ctx.onUnsupported ? { onUnsupported: ctx.onUnsupported } : {}),
        ...(ctx.onDiagnostic
          ? {
              onDiagnostic: (d) => ctx.onDiagnostic!({ adapter: "@alloykit/drizzle", ...d }),
            }
          : {}),
      });
      return res ? res.code : null;
    },
  };
}
