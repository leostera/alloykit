/**
 * Top-level module transformer for @alloykit/hono.
 */

import ts from "typescript";
import { applyTextEdits, isValueIdentifierReference, pruneDeadCode, resolveTargetProfile, type AlloyKitTargetInput, type TextEdit } from "@alloykit/core";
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

  // Detect mounted-only sub-routers with zero external uses so we don't emit duplicate dead `_makeApp(...)`
  // or keep dead factory sub-router calls alive!
  const parentRegSpans: Array<{ readonly start: number; readonly end: number }> = [];
  for (const app of accepted) {
    for (const rs of app.registrationStmts) {
      parentRegSpans.push({ start: rs.getStart(sf), end: rs.getEnd() });
    }
  }
  const subAppCandidates = new Map<string, Array<typeof accepted[number]>>();
  for (const app of accepted) {
    if (app.isSubAppOnly) {
      let arr = subAppCandidates.get(app.ir.varName);
      if (!arr) {
        arr = [];
        subAppCandidates.set(app.ir.varName, arr);
      }
      arr.push(app);
    }
  }
  const externalRefSubApps = new Set<string>();
  if (subAppCandidates.size > 0) {
    const scanRefs = (n: ts.Node): void => {
      if (ts.isTypeNode(n)) return;
      if (ts.isIdentifier(n) && subAppCandidates.has(n.text) && isValueIdentifierReference(n)) {
        const pos = n.getStart(sf);
        for (const app of subAppCandidates.get(n.text)!) {
          const scopeNode = app.isTopLevel ? sf : (app.declStmt.parent ?? sf);
          if (pos < scopeNode.getStart(sf) || pos > scopeNode.getEnd()) continue;
          const insideOwnDecl = pos >= app.declStmt.getStart(sf) && pos <= app.declStmt.getEnd();
          const insideCompiledReg = parentRegSpans.some((r) => pos >= r.start && pos <= r.end);
          if (!insideOwnDecl && !insideCompiledReg) {
            externalRefSubApps.add(app.id);
          }
        }
        return;
      }
      if (ts.isExportDeclaration(n) && n.exportClause && ts.isNamedExports(n.exportClause)) {
        for (const el of n.exportClause.elements) {
          const orig = (el.propertyName ?? el.name).text;
          const appsForName = subAppCandidates.get(orig);
          if (appsForName) {
            for (const a of appsForName) {
              if (a.isTopLevel) externalRefSubApps.add(a.id);
            }
          }
        }
        return;
      }
      ts.forEachChild(n, scanRefs);
    };
    scanRefs(sf);
  }

  const trackRouteMeta =
    source.includes("hono/route") ||
    source.includes("routePath") ||
    source.includes("matchedRoutes") ||
    source.includes("baseRoutePath");

  // Rewrite `import { routePath, matchedRoutes, baseRoutePath } from "hono/route"` to `@alloykit/hono/runtime`
  const runtimeMod = options.runtimeModule ?? "@alloykit/hono/runtime";
  const HONO_ROUTE_MAP: Record<string, string> = {
    routePath: "_routePath",
    matchedRoutes: "_matchedRoutes",
    baseRoutePath: "_baseRoutePath",
  };
  for (const stmt of sf.statements) {
    if (
      ts.isImportDeclaration(stmt) &&
      ts.isStringLiteral(stmt.moduleSpecifier) &&
      stmt.moduleSpecifier.text === "hono/route" &&
      stmt.importClause?.namedBindings &&
      ts.isNamedImports(stmt.importClause.namedBindings)
    ) {
      const elements = stmt.importClause.namedBindings.elements;
      if (elements.every((el) => !el.isTypeOnly && (el.propertyName ?? el.name).text in HONO_ROUTE_MAP)) {
        const mapped = elements
          .map((el) => `${HONO_ROUTE_MAP[(el.propertyName ?? el.name).text]!} as ${el.name.text}`)
          .join(", ");
        edits.push({
          start: stmt.getStart(sf),
          end: stmt.getEnd(),
          replacement: `import { ${mapped} } from ${JSON.stringify(runtimeMod)};`,
        });
      }
    }
  }

  for (const app of accepted) {
    if (app.isSubAppOnly && !externalRefSubApps.has(app.id)) {
      edits.push({
        start: app.declInit.getStart(sf),
        end: app.declInit.getEnd(),
        replacement: "void 0",
      });
      for (const regStmt of app.registrationStmts) {
        edits.push({ start: regStmt.getFullStart(), end: regStmt.getEnd(), replacement: "" });
      }
      if (app.isTopLevel) prunableBindings.add(app.ir.varName);
      continue;
    }
    const fnName = `__ak_hono_fetch_${app.id}`;
    const emitted = emitHonoFetch(app.ir, fnName, RUNTIME_REF_MAP, resolveTargetProfile(options.target), trackRouteMeta);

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
