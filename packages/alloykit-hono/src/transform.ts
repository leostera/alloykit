/**
 * Top-level module transformer for @alloykit/hono.
 */

import ts from "typescript";
import { applyTextEdits, pruneDeadCode, resolveTargetProfile, type AlloyKitTargetInput, type TextEdit } from "@alloykit/core";
import { analyzeHonoModule, collectHonoImports, HONO_VALIDATOR_MODULES, isHonoModuleSpecifier } from "./analyze.js";
import { emitHonoFetch, type HonoRuntimeRefs } from "./codegen.js";
import { AlloyHonoUnsupportedError } from "./ir.js";

export interface HonoTransformOptions {
  readonly runtimeModule?: string;
  readonly isHonoModule?: (specifier: string) => boolean;
  readonly onUnsupported?: "fallback" | "warn" | "error";
  readonly target?: AlloyKitTargetInput;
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
  toError: "__ak_h_toError",
  head: "__ak_h_head",
  HonoCtx: "__ak_h_Ctx",
  EMPTY_PARAMS: "__ak_h_ep",
  makeApp: "__ak_h_makeApp",
  validate: "__ak_h_validate",
  runChain: "__ak_h_runChain",
  wrapSubErr: "__ak_h_wrapSubErr",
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
  toError: "_toError",
  head: "_head",
  HonoCtx: "_HonoCtx",
  EMPTY_PARAMS: "_EMPTY_PARAMS",
  makeApp: "_makeApp",
  validate: "_validate",
  runChain: "_runChain",
  wrapSubErr: "_wrapSubErr",
};

export function transformHonoSource(
  source: string,
  filePath: string,
  options: HonoTransformOptions = {},
): HonoTransformResult | null {
  const matchSpec = options.isHonoModule
    ? (s: string) => isHonoModuleSpecifier(s) || options.isHonoModule!(s)
    : isHonoModuleSpecifier;

  if (!source.includes("hono") && !source.includes("Hono")) return null;

  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.Latest, true);
  const imports = collectHonoImports(sf, matchSpec);
  if (imports.honoClassNames.size === 0) return null;

  const analyzed = analyzeHonoModule(sf, source, imports, RUNTIME_REF_MAP);
  if (analyzed.length === 0) {
    if (options.onUnsupported === "error") {
      throw new AlloyHonoUnsupportedError(`No statically compilable Hono app found in ${filePath}`);
    }
    return null;
  }

  const sortedApps = [...analyzed].sort((a, b) => a.declStmt.getStart(sf) - b.declStmt.getStart(sf));
  const accepted: typeof sortedApps = [];
  for (const app of sortedApps) {
    const start = app.declStmt.getStart(sf);
    const end = app.declStmt.getEnd();
    const insidePrior = accepted.some((p) => {
      if (start >= p.declInit.getStart(sf) && end <= p.declInit.getEnd()) return true;
      return p.registrationStmts.some((rs) => start >= rs.getStart(sf) && end <= rs.getEnd());
    });
    if (!insidePrior) accepted.push(app);
  }

  const edits: TextEdit[] = [];
  const allUsedRuntime = new Set<keyof HonoRuntimeRefs>();
  const helperDecls: string[] = [];
  const prunableBindings = new Set<string>();
  let compiledApps = 0;

  for (const app of accepted) {
    const fnName = `__ak_hono_fetch_${app.id}`;
    const emitted = emitHonoFetch(app.ir, fnName, RUNTIME_REF_MAP, resolveTargetProfile(options.target));

    for (const r of app.usedRuntime) allUsedRuntime.add(r);
    for (const r of emitted.usedRuntime) allUsedRuntime.add(r);

    const declInits: string[] = [];
    const byStmtIdx = new Map<number, string[]>();
    for (const fv of emitted.factoryVars) {
      if (fv.stmtIdx < 0) {
        declInits.push(`${fv.varName} = ${fv.exprSrc};`);
      } else {
        let list = byStmtIdx.get(fv.stmtIdx);
        if (!list) {
          list = [];
          byStmtIdx.set(fv.stmtIdx, list);
        }
        list.push(`${fv.varName} = ${fv.exprSrc};`);
      }
    }

    if (emitted.factoryVars.length > 0) {
      const letDecl = `let ${emitted.factoryVars.map((f) => f.varName).join(", ")};\n`;
      edits.push({
        start: app.declStmt.getStart(sf),
        end: app.declStmt.getStart(sf),
        replacement: letDecl,
      });
      const initPrefix = declInits.length > 0 ? `${declInits.join("\n")}\n` : "";
      edits.push({
        start: app.declInit.getStart(sf),
        end: app.declInit.getEnd(),
        replacement: `(() => {\n${initPrefix}${emitted.fetchFnDecl}\nreturn ${RUNTIME_REF_MAP.makeApp}(${fnName});\n})()`,
      });
    } else if (app.isTopLevel) {
      helperDecls.push(emitted.fetchFnDecl);
      edits.push({
        start: app.declInit.getStart(sf),
        end: app.declInit.getEnd(),
        replacement: `${RUNTIME_REF_MAP.makeApp}(${fnName})`,
      });
    } else {
      edits.push({
        start: app.declInit.getStart(sf),
        end: app.declInit.getEnd(),
        replacement: `${RUNTIME_REF_MAP.makeApp}((${emitted.fetchFnDecl}))`,
      });
    }

    for (let idx = 0; idx < app.registrationStmts.length; idx++) {
      const regStmt = app.registrationStmts[idx]!;
      const assigns = byStmtIdx.get(idx);
      edits.push({
        start: regStmt.getFullStart(),
        end: regStmt.getEnd(),
        replacement: assigns && assigns.length > 0 ? `\n${assigns.join("\n")}` : "",
      });
    }
    if (app.isSubAppOnly && app.isTopLevel) {
      prunableBindings.add(app.ir.varName);
    }
    compiledApps++;
    options.onDiagnostic?.({ filePath, kind: "compiled", site: `Hono:${app.ir.varName}` });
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

  // Prune dead `import { Hono } from "hono"`, lowered `@hono/*-validator` imports, and inlined private sub-apps!
  transformed = pruneDeadCode(transformed, filePath, {
    prunableModules: (spec) => matchSpec(spec) || HONO_VALIDATOR_MODULES.has(spec),
    prunableBindings,
  });

  return { code: transformed, compiledApps };
}
