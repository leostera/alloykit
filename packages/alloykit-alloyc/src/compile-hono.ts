/**
 * Post-bundle AOT Hono compiler pass.
 *
 * Unfolds minified multi-declarator `var` and comma-chained route registrations
 * (`kc.get(...), kc.post(...)`), feeds synthetic `HonoImportInfo` into `@alloykit/hono`'s
 * `analyzeHonoModule` + `emitHonoFetch`, and emits column-exact `TextEdit[]`.
 */

import ts from "typescript";
import { GENERIC_ES_ANY, isValueIdentifierReference, pickSafePrefix, type TargetProfile, type TextEdit } from "@alloykit/core";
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
  runChain: "_runChain",
  wrapSubErr: "_wrapSubErr",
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
    runChain: `${prefix}_runChain`,
    wrapSubErr: `${prefix}_wrapSubErr`,
  };
}

/**
 * Unfold minified multi-declarator `var ..., app = new Hono, ...`, comma-separated
 * registration statements `app.get(...), app.post(...);`, and minified factory returns
 * `return s.get(...), s.post(...), s;` into separate statements so `@alloykit/hono`'s
 * `analyzeHonoModule` sees each registration cleanly.
 */
export function computeUnfoldHonoEdits(
  sf: ts.SourceFile,
  source: string,
  honoClasses: ReadonlySet<string>,
): TextEdit[] {
  if (honoClasses.size === 0) return [];
  const edits: TextEdit[] = [];

  const flattenComma = (e: ts.Expression, out: ts.Expression[]): void => {
    if (ts.isBinaryExpression(e) && e.operatorToken.kind === ts.SyntaxKind.CommaToken) {
      flattenComma(e.left, out);
      flattenComma(e.right, out);
    } else {
      out.push(e);
    }
  };

  const touchesAnyApp = (parts: ReadonlyArray<ts.Expression>, appNames: ReadonlySet<string>): boolean =>
    parts.some((p) => {
      let cur: ts.Expression = p;
      while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
        cur = cur.expression.expression;
      }
      return ts.isIdentifier(cur) && appNames.has(cur.text);
    });

  const unfoldBlockStmts = (stmts: ts.NodeArray<ts.Statement>): void => {
    const appNames = new Set<string>();

    for (const stmt of stmts) {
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

    if (appNames.size === 0) return;

    for (const stmt of stmts) {
      if (
        ts.isExpressionStatement(stmt) &&
        ts.isBinaryExpression(stmt.expression) &&
        stmt.expression.operatorToken.kind === ts.SyntaxKind.CommaToken
      ) {
        const parts: ts.Expression[] = [];
        flattenComma(stmt.expression, parts);
        if (touchesAnyApp(parts, appNames)) {
          const split = parts.map((p) => `${source.slice(p.getStart(sf), p.getEnd())};`).join("\n");
          edits.push({ start: stmt.getStart(sf), end: stmt.getEnd(), replacement: split });
        }
        continue;
      }
      if (
        ts.isReturnStatement(stmt) &&
        stmt.expression &&
        ts.isBinaryExpression(stmt.expression) &&
        stmt.expression.operatorToken.kind === ts.SyntaxKind.CommaToken
      ) {
        const parts: ts.Expression[] = [];
        flattenComma(stmt.expression, parts);
        if (parts.length >= 2 && touchesAnyApp(parts, appNames)) {
          const prefixStmts = parts.slice(0, -1).map((p) => `${source.slice(p.getStart(sf), p.getEnd())};`);
          const retPart = parts[parts.length - 1]!;
          const split = [...prefixStmts, `return ${source.slice(retPart.getStart(sf), retPart.getEnd())};`].join("\n");
          edits.push({ start: stmt.getStart(sf), end: stmt.getEnd(), replacement: split });
        }
      }
    }
  };

  unfoldBlockStmts(sf.statements);
  for (const stmt of sf.statements) {
    if (ts.isFunctionDeclaration(stmt) && stmt.body) {
      unfoldBlockStmts(stmt.body.statements);
    } else if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        if (!d.initializer) continue;
        let u: ts.Expression = d.initializer;
        while (ts.isParenthesizedExpression(u)) u = u.expression;
        if ((ts.isArrowFunction(u) || ts.isFunctionExpression(u)) && ts.isBlock(u.body)) {
          unfoldBlockStmts(u.body.statements);
        }
      }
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
  honoValidators: ReadonlyMap<string, "standard" | "zod" | "valibot"> = new Map(),
): PostBundleHonoResult {
  if (honoClasses.size === 0) return { edits: [], compiledApps: 0 };

  const prefix = pickSafePrefix(source, "__ak_ph");
  const rtMap = makeRuntimeRefMap(prefix);
  const analyzed = analyzeHonoModule(
    sf,
    source,
    { honoClassNames: new Set(honoClasses), validatorHelpers: new Map(honoValidators) },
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

  // Detect sub-routers that are ONLY mounted into a compiled parent app via `parent.route(...)`
  // with zero other value references anywhere in `sf`. Skipping standalone `_makeApp(...)`
  // emission avoids duplicate dead route tables & double-executing sub-router factories!
  const parentRegSpans: Array<{ readonly start: number; readonly end: number; readonly appId: string }> = [];
  for (const app of accepted) {
    for (const rs of app.registrationStmts) {
      parentRegSpans.push({ start: rs.getStart(sf), end: rs.getEnd(), appId: app.id });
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
        const name = n.text;
        const pos = n.getStart(sf);
        for (const app of subAppCandidates.get(name)!) {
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

/**
 * Detect bundled `hono/route`'s `matchedRoutes` helper:
 *   `const matchedRoutes = (c) => c.req[GET_MATCH_RESULT][0].map(([[, route]]) => route);`
 * Rewriting its body to `(c) => c?.req?._mr ?? []` makes `matchedRoutes`, `routePath`,
 * `baseRoutePath`, and `basePath` all work with zero Hono router while dropping `GET_MATCH_RESULT`!
 */
function findBundledMatchedRoutesEdits(sf: ts.SourceFile, source: string): TextEdit[] {
  const edits: TextEdit[] = [];
  const isMatchedRoutesText = (txt: string): boolean =>
    /\.req\[[A-Za-z_$][\w$]*\]\[0\]\.map\(\s*\(\s*\[\s*\[\s*,\s*[A-Za-z_$][\w$]*\s*\]\s*\]\s*\)\s*=>/.test(txt);

  for (const stmt of sf.statements) {
    if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        if (d.initializer) {
          const txt = source.slice(d.initializer.getStart(sf), d.initializer.getEnd());
          if (isMatchedRoutesText(txt)) {
            edits.push({
              start: d.initializer.getStart(sf),
              end: d.initializer.getEnd(),
              replacement: "(c) => c?.req?._mr ?? []",
            });
          }
        }
      }
    } else if (ts.isFunctionDeclaration(stmt) && stmt.body) {
      const txt = source.slice(stmt.body.getStart(sf), stmt.body.getEnd());
      if (isMatchedRoutesText(txt)) {
        const paramName = stmt.parameters[0] && ts.isIdentifier(stmt.parameters[0].name) ? stmt.parameters[0].name.text : "c";
        edits.push({
          start: stmt.body.getStart(sf),
          end: stmt.body.getEnd(),
          replacement: `{ return ${paramName}?.req?._mr ?? []; }`,
        });
      }
    }
  }
  return edits;
}

  const matchedRoutesEdits = findBundledMatchedRoutesEdits(sf, source);
  const trackRouteMeta =
    matchedRoutesEdits.length > 0 ||
    source.includes(".routePath") ||
    source.includes(".matchedRoutes");

  const edits: TextEdit[] = [...matchedRoutesEdits];
  const allUsedRuntime = new Set<keyof HonoRuntimeRefs>();
  const helperDecls: string[] = [];
  let compiledApps = 0;

  for (const app of accepted) {
    if (app.isSubAppOnly && !externalRefSubApps.has(app.id)) {
      // Sub-router was fully inlined into its compiled parent app and has zero other uses:
      // erase its initializer and registration statements directly (no dead duplicate `_makeApp`).
      edits.push({
        start: app.declInit.getStart(sf),
        end: app.declInit.getEnd(),
        replacement: "void 0",
      });
      for (const regStmt of app.registrationStmts) {
        edits.push({
          start: regStmt.getFullStart(),
          end: regStmt.getEnd(),
          replacement: "",
        });
      }
      continue;
    }

    const fnName = `${prefix}_fetch_${app.id}`;
    const emitted = emitHonoFetch(app.ir, fnName, rtMap, target, trackRouteMeta);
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
      // Emit the compiled fetch function right inside `app.declInit` (as a PURE IIFE)
      // so its source map provenance points directly to the user's `const app = new Hono()` site
      // and unused compiled apps tree-shake cleanly!
      edits.push({
        start: app.declInit.getStart(sf),
        end: app.declInit.getEnd(),
        replacement: `/*#__PURE__*/ (() => {\n${emitted.fetchFnDecl}\nreturn ${rtMap.makeApp}(${fnName});\n})()`,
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
