/**
 * Top-level module transformer for @alloykit/hono.
 */

import ts from "typescript";
import { applyTextEdits, pruneDeadCode, type TextEdit } from "@alloykit/core";
import { analyzeHonoModule, collectHonoImports, isHonoModuleSpecifier } from "./analyze.js";
import { emitHonoFetch, type HonoRuntimeRefs } from "./codegen.js";
import { AlloyHonoUnsupportedError } from "./ir.js";

export interface HonoTransformOptions {
  readonly runtimeModule?: string;
  readonly onUnsupported?: "fallback" | "warn" | "error";
  readonly onDiagnostic?: (diag: {
    readonly filePath: string;
    readonly kind: "compiled" | "fallback";
    readonly site: string;
    readonly reason?: string;
  }) => void;
}

export interface HonoTransformResult {
  readonly code: string;
  readonly compiledApps: number;
}

const RUNTIME_REF_MAP: HonoRuntimeRefs = {
  path: "__ak_h_path",
  dec: "__ak_h_dec",
  query: "__ak_h_query",
  text: "__ak_h_text",
  json: "__ak_h_json",
  html: "__ak_h_html",
  body: "__ak_h_body",
  redirect: "__ak_h_redirect",
  notFound: "__ak_h_notFound",
  onError: "__ak_h_onError",
  head: "__ak_h_head",
  HonoCtx: "__ak_h_Ctx",
  makeApp: "__ak_h_makeApp",
};

const RUNTIME_EXPORT_NAME: Record<keyof HonoRuntimeRefs, string> = {
  path: "_path",
  dec: "_dec",
  query: "_query",
  text: "_text",
  json: "_json",
  html: "_html",
  body: "_body",
  redirect: "_redirect",
  notFound: "_notFound",
  onError: "_onError",
  head: "_head",
  HonoCtx: "_HonoCtx",
  makeApp: "_makeApp",
};

export function transformHonoSource(
  source: string,
  filePath: string,
  options: HonoTransformOptions = {},
): HonoTransformResult | null {
  if (!source.includes("hono")) return null;

  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.Latest, true);
  const imports = collectHonoImports(sf);
  if (imports.honoClassNames.size === 0) return null;

  const analyzed = analyzeHonoModule(sf, source, imports, RUNTIME_REF_MAP);
  if (analyzed.size === 0) {
    if (options.onUnsupported === "error") {
      throw new AlloyHonoUnsupportedError(`No statically compilable Hono app found in ${filePath}`);
    }
    return null;
  }

  const edits: TextEdit[] = [];
  const allUsedRuntime = new Set<keyof HonoRuntimeRefs>();
  const helperDecls: string[] = [];
  const prunableBindings = new Set<string>();
  let compiledApps = 0;

  for (const [name, app] of analyzed) {
    // Sub-apps mounted into a parent app are inlined; still emit a compiled app in case exported,
    // or prune cleanly if non-exported and unreferenced!
    const fnName = `__ak_hono_fetch_${name}`;
    const emitted = emitHonoFetch(app.ir, fnName, RUNTIME_REF_MAP);

    for (const r of app.usedRuntime) allUsedRuntime.add(r);
    for (const r of emitted.usedRuntime) allUsedRuntime.add(r);

    helperDecls.push(emitted.fetchFnDecl);
    edits.push({
      start: app.declInit.getStart(sf),
      end: app.declInit.getEnd(),
      replacement: `${RUNTIME_REF_MAP.makeApp}(${fnName})`,
    });
    for (const regStmt of app.registrationStmts) {
      edits.push({
        start: regStmt.getFullStart(),
        end: regStmt.getEnd(),
        replacement: "",
      });
    }
    if (app.isSubAppOnly) {
      prunableBindings.add(name);
    }
    compiledApps++;
    options.onDiagnostic?.({ filePath, kind: "compiled", site: `Hono:${name}` });
  }

  let transformed = applyTextEdits(source, edits);

  // Prepend minimal runtime imports & append compiled fetch functions
  const runtimeMod = options.runtimeModule ?? "@alloykit/hono/runtime";
  const specifiers = [...allUsedRuntime]
    .sort()
    .map((k) => `${RUNTIME_EXPORT_NAME[k]} as ${RUNTIME_REF_MAP[k]}`)
    .join(", ");

  const importLine = `import { ${specifiers} } from ${JSON.stringify(runtimeMod)};\n`;
  transformed = `${importLine}${transformed}\n\n${helperDecls.join("\n\n")}\n`;

  // Prune dead `import { Hono } from "hono"` and any inlined private sub-apps!
  transformed = pruneDeadCode(transformed, filePath, {
    prunableModules: isHonoModuleSpecifier,
    prunableBindings,
  });

  return { code: transformed, compiledApps };
}
