/**
 * Post-bundle AOT Hono compiler pass.
 *
 * Unfolds minified multi-declarator `var` and comma-chained route registrations
 * (`kc.get(...), kc.post(...)`), feeds synthetic `HonoImportInfo` into `@alloykit/hono`'s
 * `analyzeHonoModule` + `emitHonoFetch`, and emits column-exact `TextEdit[]`.
 */

import ts from "typescript";
import { GENERIC_ES_ANY, pickSafePrefix, type TargetProfile, type TextEdit } from "@alloykit/core";
import {
  analyzeHonoModule,
  emitHonoFetch,
  type HonoRuntimeRefs,
} from "@alloykit/hono";
import { VIRTUAL_RUNTIME_SPECIFIERS } from "./runtimes.js";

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
};

function makeRuntimeRefMap(prefix: string): HonoRuntimeRefs {
  return {
    path: `${prefix}_path`,
    dec: `${prefix}_dec`,
    query: `${prefix}_query`,
    text: `${prefix}_text`,
    json: `${prefix}_json`,
    html: `${prefix}_html`,
    body: `${prefix}_body`,
    redirect: `${prefix}_redirect`,
    notFound: `${prefix}_notFound`,
    onError: `${prefix}_onError`,
    toError: `${prefix}_toError`,
    head: `${prefix}_head`,
    HonoCtx: `${prefix}_Ctx`,
    EMPTY_PARAMS: `${prefix}_ep`,
    makeApp: `${prefix}_makeApp`,
    validate: `${prefix}_validate`,
  };
}

/**
 * Unfold minified multi-declarator `var ..., app = new Hono, ...` and comma-separated
 * registration statements `app.get(...), app.post(...);` into separate statements so
 * `@alloykit/hono`'s `analyzeHonoModule` sees each registration cleanly.
 */
export function computeUnfoldHonoEdits(
  sf: ts.SourceFile,
  source: string,
  honoClasses: ReadonlySet<string>,
): TextEdit[] {
  if (honoClasses.size === 0) return [];
  const edits: TextEdit[] = [];
  const appNames = new Set<string>();

  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    const decls = stmt.declarationList.declarations;
    let hasHono = false;
    for (const d of decls) {
      if (
        ts.isIdentifier(d.name) &&
        d.initializer &&
        ts.isNewExpression(d.initializer) &&
        ts.isIdentifier(d.initializer.expression) &&
        honoClasses.has(d.initializer.expression.text)
      ) {
        appNames.add(d.name.text);
        hasHono = true;
      }
    }
    if (hasHono && decls.length > 1) {
      const flags = stmt.declarationList.flags;
      const kw = (flags & ts.NodeFlags.Const)
        ? "const"
        : (flags & ts.NodeFlags.Let)
          ? "let"
          : "var";
      const split = decls.map((d) => `${kw} ${source.slice(d.getStart(sf), d.getEnd())};`).join("\n");
      edits.push({ start: stmt.getStart(sf), end: stmt.getEnd(), replacement: split });
    }
  }

  if (appNames.size === 0) return edits;

  const flattenComma = (e: ts.Expression, out: ts.Expression[]): void => {
    if (ts.isBinaryExpression(e) && e.operatorToken.kind === ts.SyntaxKind.CommaToken) {
      flattenComma(e.left, out);
      flattenComma(e.right, out);
    } else {
      out.push(e);
    }
  };

  for (const stmt of sf.statements) {
    if (!ts.isExpressionStatement(stmt)) continue;
    if (
      !ts.isBinaryExpression(stmt.expression) ||
      stmt.expression.operatorToken.kind !== ts.SyntaxKind.CommaToken
    ) {
      continue;
    }
    const parts: ts.Expression[] = [];
    flattenComma(stmt.expression, parts);
    const touchesApp = parts.some((p) => {
      let cur: ts.Expression = p;
      while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
        cur = cur.expression.expression;
      }
      return ts.isIdentifier(cur) && appNames.has(cur.text);
    });
    if (touchesApp) {
      const split = parts.map((p) => `${source.slice(p.getStart(sf), p.getEnd())};`).join("\n");
      edits.push({ start: stmt.getStart(sf), end: stmt.getEnd(), replacement: split });
    }
  }

  return edits;
}

export interface PostBundleHonoResult {
  readonly edits: TextEdit[];
  readonly compiledApps: number;
}

/**
 * Compile all statically-lowerable bundled Hono apps in `sf` using detected `honoClasses`.
 */
export function compileBundledHono(
  sf: ts.SourceFile,
  source: string,
  honoClasses: ReadonlySet<string>,
  target: TargetProfile = GENERIC_ES_ANY,
): PostBundleHonoResult {
  if (honoClasses.size === 0) return { edits: [], compiledApps: 0 };

  const prefix = pickSafePrefix(source, "__ak_ph");
  const rtMap = makeRuntimeRefMap(prefix);
  const analyzed = analyzeHonoModule(
    sf,
    source,
    { honoClassNames: new Set(honoClasses), validatorHelpers: new Map() },
    rtMap,
  );
  if (analyzed.length === 0) return { edits: [], compiledApps: 0 };

  // Deduplicate nested apps inside outer apps
  const sorted = [...analyzed].sort((a, b) => a.declStmt.getStart(sf) - b.declStmt.getStart(sf));
  const accepted: typeof sorted = [];
  for (const app of sorted) {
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
  let compiledApps = 0;

  for (const app of accepted) {
    const fnName = `${prefix}_fetch_${app.id}`;
    const emitted = emitHonoFetch(app.ir, fnName, rtMap, target);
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
        replacement: `(() => {\n${initPrefix}${emitted.fetchFnDecl}\nreturn ${rtMap.makeApp}(${fnName});\n})()`,
      });
    } else if (app.isTopLevel) {
      // Emit the compiled fetch function right inside `app.declInit` (as an IIFE or inline fn)
      // so its source map provenance points directly to the user's `const app = new Hono()` site!
      edits.push({
        start: app.declInit.getStart(sf),
        end: app.declInit.getEnd(),
        replacement: `(() => {\n${emitted.fetchFnDecl}\nreturn ${rtMap.makeApp}(${fnName});\n})()`,
      });
    } else {
      edits.push({
        start: app.declInit.getStart(sf),
        end: app.declInit.getEnd(),
        replacement: `${rtMap.makeApp}((${emitted.fetchFnDecl}))`,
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
    compiledApps++;
  }

  if (compiledApps === 0) return { edits: [], compiledApps: 0 };

  const specifiers = [...allUsedRuntime]
    .sort()
    .map((k) => `${RUNTIME_EXPORT_NAME[k]} as ${rtMap[k]}`)
    .join(", ");
  const importLine = `import { ${specifiers} } from ${JSON.stringify(VIRTUAL_RUNTIME_SPECIFIERS.hono)};\n`;

  const allEdits: TextEdit[] = [
    { start: 0, end: 0, replacement: importLine },
    ...edits,
  ];
  if (helperDecls.length > 0) {
    allEdits.push({
      start: source.length,
      end: source.length,
      replacement: `\n\n${helperDecls.join("\n\n")}\n`,
    });
  }

  return { edits: allEdits, compiledApps };
}
