/**
 * TypeScript AST analyzer and Context scalarizer for @alloykit/hono.
 */

import ts from "typescript";
import { applyTextEdits, extendShadowedScope, isExportedStatement, isValueIdentifierReference, type TextEdit } from "@alloykit/core";
import {
  AlloyHonoUnsupportedError,
  joinHonoPaths,
  parseHonoPath,
  type CompiledHandlerIR,
  type HonoAppIR,
  type HttpMethod,
  type RouteEntryIR,
} from "./ir.js";
import type { HonoRuntimeRefs } from "./codegen.js";

const HONO_MODULES = new Set(["hono", "hono/tiny", "hono/quick", "hono/hono-base"]);

export function isHonoModuleSpecifier(spec: string): boolean {
  return HONO_MODULES.has(spec);
}

const HTTP_METHOD_MAP = new Map<string, HttpMethod>([
  ["get", "GET"],
  ["post", "POST"],
  ["put", "PUT"],
  ["delete", "DELETE"],
  ["patch", "PATCH"],
  ["options", "OPTIONS"],
  ["all", "ALL"],
]);

function unwrapParens(node: ts.Expression): ts.Expression {
  let cur = node;
  while (ts.isParenthesizedExpression(cur) || ts.isAsExpression(cur) || ts.isSatisfiesExpression(cur) || ts.isNonNullExpression(cur)) {
    cur = cur.expression;
  }
  return cur;
}

function getStringLiteral(node: ts.Expression | undefined): string | null {
  if (!node) return null;
  const u = unwrapParens(node);
  if (ts.isStringLiteral(u) || ts.isNoSubstitutionTemplateLiteral(u)) return u.text;
  return null;
}

export const HONO_VALIDATOR_MODULES = new Map<string, { readonly fnName: string; readonly style: "standard" | "zod" | "valibot" }>([
  ["@hono/standard-validator", { fnName: "sValidator", style: "standard" }],
  ["@hono/zod-validator", { fnName: "zValidator", style: "zod" }],
  ["@hono/valibot-validator", { fnName: "vValidator", style: "valibot" }],
]);

const VALIDATOR_TARGETS = new Set(["json", "query", "param", "header", "form"]);

export interface HonoImportInfo {
  /** Local identifier names bound to Hono class constructor. */
  readonly honoClassNames: Set<string>;
  /** Local identifier names bound to @hono/*-validator helpers -> style. */
  readonly validatorHelpers: Map<string, "standard" | "zod" | "valibot">;
}

export function collectHonoImports(
  sf: ts.SourceFile,
  isHonoSpec: (spec: string) => boolean = isHonoModuleSpecifier,
): HonoImportInfo {
  const honoClassNames = new Set<string>();
  const validatorHelpers = new Map<string, "standard" | "zod" | "valibot">();
  for (const stmt of sf.statements) {
    if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
    const spec = stmt.moduleSpecifier.text;
    const clause = stmt.importClause;
    if (!clause || clause.isTypeOnly) continue;
    if (isHonoSpec(spec)) {
      if (clause.namedBindings && ts.isNamedImports(clause.namedBindings)) {
        for (const el of clause.namedBindings.elements) {
          if (el.isTypeOnly) continue;
          const orig = el.propertyName ? el.propertyName.text : el.name.text;
          if (orig === "Hono" || orig === "HonoBase") {
            honoClassNames.add(el.name.text);
          }
        }
      }
      continue;
    }
    const vSpec = HONO_VALIDATOR_MODULES.get(spec);
    if (vSpec && clause.namedBindings && ts.isNamedImports(clause.namedBindings)) {
      for (const el of clause.namedBindings.elements) {
        if (el.isTypeOnly) continue;
        const orig = el.propertyName ? el.propertyName.text : el.name.text;
        if (orig === vSpec.fnName) {
          validatorHelpers.set(el.name.text, vSpec.style);
        }
      }
    }
  }
  return { honoClassNames, validatorHelpers };
}

function tryLowerValidatorHandler(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  imports: HonoImportInfo,
  rt: HonoRuntimeRefs,
  extraUsedRuntime: Set<keyof HonoRuntimeRefs>,
): CompiledHandlerIR | null {
  if (imports.validatorHelpers.size === 0) return null;
  const u = unwrapParens(expr);
  if (!ts.isCallExpression(u) || !ts.isIdentifier(u.expression)) return null;
  const style = imports.validatorHelpers.get(u.expression.text);
  if (!style) return null;
  if (u.arguments.length < 2 || u.arguments.length > 3) return null;
  const target = getStringLiteral(u.arguments[0]);
  if (!target || !VALIDATOR_TARGETS.has(target)) return null;
  const schemaSrc = source.slice(u.arguments[1]!.getStart(sf), u.arguments[1]!.getEnd());
  const hookSrc = u.arguments[2] ? source.slice(u.arguments[2].getStart(sf), u.arguments[2].getEnd()) : null;
  extraUsedRuntime.add("validate");
  const callSrc = hookSrc
    ? `${rt.validate}(${JSON.stringify(target)}, ${schemaSrc}, ${JSON.stringify(style)}, ${hookSrc})`
    : `${rt.validate}(${JSON.stringify(target)}, ${schemaSrc}, ${JSON.stringify(style)})`;
  return {
    rawFnSource: callSrc,
    scalarIsAsync: false,
    scalarUsesQuery: false,
    scalarUsesEnv: false,
    scalarUsesExecCtx: false,
    needsFullCtx: true,
    usesNext: true,
  };
}

/**
 * Analyze a route handler AST node and attempt Context scalarization.
 * Returns `scalarBodyJs` + `usedRuntime` when all uses of `c` can be replaced with
 * direct local Request / param / Response expressions (zero _HonoCtx allocation!).
 */
export function analyzeHandler(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  rt: HonoRuntimeRefs,
  extraUsedRuntime: Set<keyof HonoRuntimeRefs>,
): CompiledHandlerIR {
  const u = unwrapParens(expr);
  const rawFnSource = source.slice(u.getStart(sf), u.getEnd());

  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) {
    return {
      rawFnSource,
      scalarIsAsync: false,
      scalarUsesQuery: false,
      scalarUsesEnv: false,
      scalarUsesExecCtx: false,
      needsFullCtx: true,
      usesNext: true,
    };
  }

  // Must take 0 or 1 simple identifier parameter (no destructuring, no `next` param)
  if (u.parameters.length > 1) {
    return {
      rawFnSource,
      scalarIsAsync: false,
      scalarUsesQuery: false,
      scalarUsesEnv: false,
      scalarUsesExecCtx: false,
      needsFullCtx: true,
      usesNext: true,
    };
  }

  const isAsync = !!u.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword);
  const bodyNode = u.body;
  const bodyStart = bodyNode.getStart(sf);
  const bodyEnd = bodyNode.getEnd();

  if (u.parameters.length === 0) {
    const rawBody = ts.isBlock(bodyNode)
      ? source.slice(bodyNode.getStart(sf) + 1, bodyNode.getEnd() - 1)
      : `return ${source.slice(bodyStart, bodyEnd)};`;
    return {
      rawFnSource,
      scalarBodyJs: rawBody,
      scalarIsAsync: isAsync,
      scalarUsesQuery: false,
      scalarUsesEnv: false,
      scalarUsesExecCtx: false,
      needsFullCtx: false,
    };
  }

  const p0 = u.parameters[0]!;
  if (!ts.isIdentifier(p0.name)) {
    return {
      rawFnSource,
      scalarIsAsync: false,
      scalarUsesQuery: false,
      scalarUsesEnv: false,
      scalarUsesExecCtx: false,
      needsFullCtx: true,
    };
  }

  const ctxParam = p0.name.text;
  const edits: TextEdit[] = [];
  let canScalarize = true;
  let usesQuery = false;
  let usesEnv = false;
  let usesExecCtx = false;
  const localUsed = new Set<keyof HonoRuntimeRefs>();

  const sliceNode = (n: ts.Node) => source.slice(n.getStart(sf), n.getEnd());

  const walk = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (!canScalarize) return;
    if (ts.isTypeNode(node)) return;

    // Check shadowed nested functions/blocks
    if (node !== u && (ts.isFunctionLike(node) || ts.isBlock(node))) {
      const next = extendShadowedScope(node, shadowed);
      if (next.has(ctxParam)) return; // ctxParam shadowed inside nested scope
    }

    // Intercept CallExpressions targeting c.* or c.req.*
    if (ts.isCallExpression(node) && ts.isPropertyAccessExpression(node.expression)) {
      const callee = node.expression;

      // c.text(...), c.json(...), c.html(...), c.body(...), c.redirect(...), c.notFound()
      if (ts.isIdentifier(callee.expression) && callee.expression.text === ctxParam && !shadowed.has(ctxParam)) {
        const method = callee.name.text;
        const args = node.arguments;
        // Walk arguments first so nested c.req.param("id") inside c.json(...) ALSO get scalarized!
        const argEditsStart = edits.length;
        for (const a of args) walk(a, shadowed);
        if (!canScalarize) return;

        // Reconstruct argument text with inner edits applied
        const renderArg = (a: ts.Expression): string => {
          const aStart = a.getStart(sf);
          const aEnd = a.getEnd();
          const inner = edits
            .slice(argEditsStart)
            .filter((e) => e.start >= aStart && e.end <= aEnd)
            .map((e) => ({ start: e.start - aStart, end: e.end - aStart, replacement: e.replacement }));
          return applyTextEdits(source.slice(aStart, aEnd), inner);
        };

        const renderedArgs = args.map(renderArg).join(", ");
        // Remove nested edits that we already folded into renderedArgs
        edits.length = argEditsStart;

        if (method === "text") {
          localUsed.add("text");
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${rt.text}(${renderedArgs})` });
          return;
        }
        if (method === "json") {
          localUsed.add("json");
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${rt.json}(${renderedArgs})` });
          return;
        }
        if (method === "html") {
          localUsed.add("html");
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${rt.html}(${renderedArgs})` });
          return;
        }
        if (method === "body" || method === "newResponse") {
          localUsed.add("body");
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${rt.body}(${renderedArgs})` });
          return;
        }
        if (method === "redirect") {
          localUsed.add("redirect");
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${rt.redirect}(${renderedArgs})` });
          return;
        }
        if (method === "notFound" && args.length === 0) {
          // May invoke app's custom app.notFound(...) handler -> use _HonoCtx!
          canScalarize = false;
          return;
        }

        // c.header(), c.status(), c.set(), c.get() -> needsFullCtx!
        canScalarize = false;
        return;
      }

      // c.req.<method>(...)
      if (
        ts.isPropertyAccessExpression(callee.expression) &&
        ts.isIdentifier(callee.expression.expression) &&
        callee.expression.expression.text === ctxParam &&
        callee.expression.name.text === "req" &&
        !shadowed.has(ctxParam)
      ) {
        const m = callee.name.text;
        const args = node.arguments;
        if (m === "param") {
          if (args.length === 0) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: "__AK_ALL_PARAMS__" });
            return;
          }
          const key = getStringLiteral(args[0]);
          if (key !== null && /^[A-Za-z0-9_$]+$/.test(key)) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `__AK_PARAM__${key}__` });
            return;
          }
          canScalarize = false;
          return;
        }
        if (m === "query") {
          usesQuery = true;
          localUsed.add("query");
          if (args.length === 0) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${rt.query}(__ak_url)` });
            return;
          }
          const keyExpr = sliceNode(args[0]!);
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${rt.query}(__ak_url, ${keyExpr})` });
          return;
        }
        if (m === "header") {
          if (args.length === 1) {
            const keyExpr = sliceNode(args[0]!);
            edits.push({
              start: node.getStart(sf),
              end: node.getEnd(),
              replacement: `(__ak_req.headers.get(${keyExpr}) ?? undefined)`,
            });
            return;
          }
          canScalarize = false;
          return;
        }
        if ((m === "json" || m === "text" || m === "arrayBuffer" || m === "blob" || m === "formData") && args.length === 0) {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `__ak_req.${m}()` });
          return;
        }
        canScalarize = false;
        return;
      }
    }

    // Intercept PropertyAccessExpression: c.req.{raw,url,method,path}, c.env, c.executionCtx
    if (ts.isPropertyAccessExpression(node)) {
      if (
        ts.isPropertyAccessExpression(node.expression) &&
        ts.isIdentifier(node.expression.expression) &&
        node.expression.expression.text === ctxParam &&
        node.expression.name.text === "req" &&
        !shadowed.has(ctxParam)
      ) {
        const prop = node.name.text;
        if (prop === "raw") {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: "__ak_req" });
          return;
        }
        if (prop === "url") {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: "__ak_url" });
          return;
        }
        if (prop === "method") {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: "__ak_method" });
          return;
        }
        if (prop === "path") {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: "__ak_path" });
          return;
        }
        canScalarize = false;
        return;
      }

      if (ts.isIdentifier(node.expression) && node.expression.text === ctxParam && !shadowed.has(ctxParam)) {
        const prop = node.name.text;
        if (prop === "env") {
          usesEnv = true;
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: "__ak_env" });
          return;
        }
        if (prop === "executionCtx") {
          usesExecCtx = true;
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: "__ak_ctx" });
          return;
        }
        // c.req (standalone), c.var, c.res -> needsFullCtx
        canScalarize = false;
        return;
      }
    }

    // Any bare escape of ctxParam (e.g. helper(c)) disables scalarization
    if (ts.isIdentifier(node) && node.text === ctxParam && !shadowed.has(ctxParam) && isValueIdentifierReference(node)) {
      canScalarize = false;
      return;
    }

    ts.forEachChild(node, (child) => walk(child, shadowed));
  };

  walk(bodyNode, new Set());

  if (!canScalarize) {
    return {
      rawFnSource,
      scalarIsAsync: false,
      scalarUsesQuery: false,
      scalarUsesEnv: false,
      scalarUsesExecCtx: false,
      needsFullCtx: true,
    };
  }

  for (const r of localUsed) extraUsedRuntime.add(r);

  if (ts.isBlock(bodyNode)) {
    const innerStart = bodyNode.getStart(sf) + 1;
    const innerEnd = bodyNode.getEnd() - 1;
    const relEdits = edits.map((e) => ({ start: e.start - innerStart, end: e.end - innerStart, replacement: e.replacement }));
    return {
      rawFnSource,
      scalarBodyJs: applyTextEdits(source.slice(innerStart, innerEnd), relEdits),
      scalarIsAsync: isAsync,
      scalarUsesQuery: usesQuery,
      scalarUsesEnv: usesEnv,
      scalarUsesExecCtx: usesExecCtx,
      needsFullCtx: false,
    };
  }

  const relEdits = edits.map((e) => ({ start: e.start - bodyStart, end: e.end - bodyStart, replacement: e.replacement }));
  const exprJs = applyTextEdits(source.slice(bodyStart, bodyEnd), relEdits);
  return {
    rawFnSource,
    scalarBodyJs: `return ${exprJs};`,
    scalarIsAsync: isAsync,
    scalarUsesQuery: usesQuery,
    scalarUsesEnv: usesEnv,
    scalarUsesExecCtx: usesExecCtx,
    needsFullCtx: false,
  };
}

export interface AnalyzedHonoApp {
  readonly id: string;
  readonly ir: HonoAppIR;
  readonly declStmt: ts.VariableStatement;
  readonly declInit: ts.Expression;
  readonly registrationStmts: ReadonlyArray<ts.Statement>;
  readonly usedRuntime: Set<keyof HonoRuntimeRefs>;
  readonly isSubAppOnly: boolean;
  readonly isTopLevel: boolean;
}

/**
 * Unwrap a fluent Hono chain like `new Hono().basePath("/api").get(...).post(...)`
 * into its root `new Hono(...)` and ordered method calls.
 */
function unwrapHonoChain(
  expr: ts.Expression,
  honoClassNames: ReadonlySet<string>,
): { readonly newExpr: ts.NewExpression; readonly calls: ts.CallExpression[] } | null {
  const calls: ts.CallExpression[] = [];
  let cur = unwrapParens(expr);
  while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
    calls.push(cur);
    cur = unwrapParens(cur.expression.expression);
  }
  if (
    ts.isNewExpression(cur) &&
    ts.isIdentifier(cur.expression) &&
    honoClassNames.has(cur.expression.text)
  ) {
    calls.reverse();
    return { newExpr: cur, calls };
  }
  return null;
}

/**
 * Analyze all top-level static `new Hono()` instances in a module.
 */
export function analyzeHonoModule(
  sf: ts.SourceFile,
  source: string,
  imports: HonoImportInfo,
  rt: HonoRuntimeRefs,
): AnalyzedHonoApp[] {
  const results: AnalyzedHonoApp[] = [];
  let appCounter = 0;

  const analyzeStmtList = (
    stmts: ts.NodeArray<ts.Statement>,
    isTopLevel: boolean,
    inExportedFn: boolean,
    enclosingBlock?: ts.Block,
  ): void => {
    const localApps = analyzeScopeStatements(stmts, isTopLevel, inExportedFn, sf, source, imports, rt, () => appCounter++, enclosingBlock);
    for (const a of localApps) results.push(a);

    const visitBlocks = (n: ts.Node, expFn: boolean): void => {
      if (ts.isBlock(n)) {
        analyzeStmtList(n.statements, false, expFn, n);
        return;
      }
      ts.forEachChild(n, (c) => visitBlocks(c, expFn));
    };
    for (const stmt of stmts) {
      const stmtIsExported = isTopLevel && isExportedStatement(stmt);
      ts.forEachChild(stmt, (c) => visitBlocks(c, stmtIsExported));
    }
  };

  analyzeStmtList(sf.statements, true, false, undefined);
  return results;
}

/**
 * Determine whether a non-exported factory function returning `app` (`return app;`)
 * is provably ONLY consumed via `.fetch` / `.request` across `sf`.
 *
 * In merged post-bundle JS (alloyc), module-exported sub-router factories like
 * `function createSubApp() { const app = new Hono(); ... return app; }` lose their
 * `export` keyword and get passed into `outer.route("/sub", createSubApp())`.
 * Compiling `createSubApp` to `_makeApp(...)` while `outer` remains a real `Hono`
 * crashes `outer.route()` reading `subApp.routes.map`. Only allow `return app;` when
 * every single call site of the factory exclusively reads `.fetch` or `.request`!
 */
function canSafelyReturnHonoApp(
  enclosingBlock: ts.Block | undefined,
  inExportedFn: boolean,
  sf: ts.SourceFile,
): boolean {
  if (inExportedFn || !enclosingBlock) return false;
  const fn = enclosingBlock.parent;
  if (!fn) return false;

  let fnName: string | null = null;
  let fnDeclId: ts.Identifier | null = null;
  if (ts.isFunctionDeclaration(fn) && fn.name) {
    fnName = fn.name.text;
    fnDeclId = fn.name;
  } else if (
    (ts.isArrowFunction(fn) || ts.isFunctionExpression(fn)) &&
    ts.isVariableDeclaration(fn.parent) &&
    ts.isIdentifier(fn.parent.name)
  ) {
    fnName = fn.parent.name.text;
    fnDeclId = fn.parent.name;
  }
  if (!fnName) return false;

  const isVarFetchOnly = (varId: ts.Identifier): boolean => {
    const varName = varId.text;
    let safe = true;
    const scanVar = (n: ts.Node): void => {
      if (!safe || ts.isTypeNode(n)) return;
      if (ts.isExportDeclaration(n) && n.exportClause && ts.isNamedExports(n.exportClause)) {
        for (const el of n.exportClause.elements) {
          if ((el.propertyName ?? el.name).text === varName && el.name.text !== "default") {
            safe = false;
            return;
          }
        }
        return;
      }
      if (ts.isIdentifier(n) && n.text === varName && n !== varId && isValueIdentifierReference(n)) {
        const p = n.parent;
        if (
          ts.isPropertyAccessExpression(p) &&
          p.expression === n &&
          (p.name.text === "fetch" || p.name.text === "request")
        ) {
          return;
        }
        if (ts.isExportAssignment(p) && !p.isExportEquals && p.expression === n) {
          return;
        }
        safe = false;
        return;
      }
      ts.forEachChild(n, scanVar);
    };
    scanVar(sf);
    return safe;
  };

  let safe = true;
  const scanFn = (n: ts.Node): void => {
    if (!safe || ts.isTypeNode(n)) return;
    if (ts.isExportDeclaration(n) && n.exportClause && ts.isNamedExports(n.exportClause)) {
      for (const el of n.exportClause.elements) {
        if ((el.propertyName ?? el.name).text === fnName) {
          safe = false;
          return;
        }
      }
      return;
    }
    if (ts.isIdentifier(n) && n.text === fnName && n !== fnDeclId && isValueIdentifierReference(n)) {
      const p = n.parent;
      if (!ts.isCallExpression(p) || p.expression !== n) {
        safe = false;
        return;
      }
      const cp = p.parent;
      if (
        ts.isPropertyAccessExpression(cp) &&
        cp.expression === p &&
        (cp.name.text === "fetch" || cp.name.text === "request")
      ) {
        return;
      }
      if (ts.isVariableDeclaration(cp) && cp.initializer === p && ts.isIdentifier(cp.name)) {
        if (!isVarFetchOnly(cp.name)) {
          safe = false;
        }
        return;
      }
      safe = false;
      return;
    }
    ts.forEachChild(n, scanFn);
  };
  scanFn(sf);
  return safe;
}

function analyzeScopeStatements(
  stmts: ts.NodeArray<ts.Statement>,
  isTopLevel: boolean,
  inExportedFn: boolean,
  sf: ts.SourceFile,
  source: string,
  imports: HonoImportInfo,
  rt: HonoRuntimeRefs,
  nextId: () => number,
  enclosingBlock?: ts.Block,
): AnalyzedHonoApp[] {
  const apps = new Map<
    string,
    {
      varName: string;
      basePath: string;
      declStmt: ts.VariableStatement;
      declInit: ts.Expression;
      entries: RouteEntryIR[];
      notFoundHandler?: CompiledHandlerIR & { stmtIdx?: number };
      onErrorHandler?: { rawFnSource: string; stmtIdx?: number };
      registrationStmts: ts.Statement[];
      usedRuntime: Set<keyof HonoRuntimeRefs>;
      mountedIntoParent: boolean;
      escaped: boolean;
      unsupportedReason?: string | undefined;
    }
  >();

  const applyCall = (
    app: NonNullable<ReturnType<typeof apps.get>>,
    call: ts.CallExpression,
    chainedPathRef: { current: string | null },
    stmtIdx: number,
  ): void => {
    if (!ts.isPropertyAccessExpression(call.expression)) {
      app.unsupportedReason = "Non-member Hono call";
      return;
    }
    const method = call.expression.name.text;
    const args = call.arguments;

    if (method === "basePath") {
      if (args.length !== 1) {
        app.unsupportedReason = "basePath expects 1 string arg";
        return;
      }
      const bp = getStringLiteral(args[0]);
      if (bp === null) {
        app.unsupportedReason = "Non-literal basePath";
        return;
      }
      app.basePath = joinHonoPaths(app.basePath, bp);
      return;
    }

    // app.get/post/put/delete/patch/options/all(path, ...handlers) or (handler)
    const mappedMethod = HTTP_METHOD_MAP.get(method);
    if (mappedMethod) {
      if (args.length === 0) {
        app.unsupportedReason = `Hono .${method}() missing args`;
        return;
      }
      const firstStr = getStringLiteral(args[0]);
      let rawPath: string;
      let handlerArgs: ts.Expression[];
      if (firstStr !== null) {
        rawPath = joinHonoPaths(app.basePath, firstStr);
        chainedPathRef.current = rawPath;
        handlerArgs = Array.from(args.slice(1));
      } else {
        rawPath = chainedPathRef.current ?? joinHonoPaths(app.basePath, "/");
        handlerArgs = Array.from(args);
      }
      if (handlerArgs.length === 0) {
        app.unsupportedReason = `Hono .${method}(${rawPath}) missing handler`;
        return;
      }
      const parsed = parseHonoPath(rawPath);
      let hasLoweredValidator = false;
      const loweredHandlers: CompiledHandlerIR[] = [];
      for (const h of handlerArgs) {
        const vLowered = tryLowerValidatorHandler(h, sf, source, imports, rt, app.usedRuntime);
        if (vLowered) {
          hasLoweredValidator = true;
          loweredHandlers.push(vLowered);
          continue;
        }
        const srcText = source.slice(h.getStart(sf), h.getEnd());
        if (/\.parseBody\s*\(|\.addValidatedData\s*\(/.test(srcText)) {
          throw new AlloyHonoUnsupportedError("Handler uses parseBody/addValidatedData (falls back to native Hono)");
        }
        if (!hasLoweredValidator && /\.valid\s*\(/.test(srcText)) {
          throw new AlloyHonoUnsupportedError("Handler uses c.req.valid() without lowered validator (falls back to native Hono)");
        }
        loweredHandlers.push(analyzeHandler(h, sf, source, rt, app.usedRuntime));
      }
      const handlers = loweredHandlers;
      app.entries.push({ kind: "route", methods: [mappedMethod], path: parsed, handlers, stmtIdx });
      return;
    }

    // app.on(method | methods[], path, ...handlers)
    if (method === "on") {
      if (args.length < 3) {
        app.unsupportedReason = "Hono .on() expects >= 3 args";
        return;
      }
      const mArg = unwrapParens(args[0]!);
      const methods: HttpMethod[] = [];
      const addM = (s: string): boolean => {
        const up = s.toUpperCase();
        if (up === "GET" || up === "POST" || up === "PUT" || up === "DELETE" || up === "PATCH" || up === "OPTIONS" || up === "ALL") {
          methods.push(up);
          return true;
        }
        return false;
      };
      const mStr = getStringLiteral(mArg);
      if (mStr !== null) {
        if (!addM(mStr)) {
          app.unsupportedReason = `Unsupported HTTP method in .on(): ${mStr}`;
          return;
        }
      } else if (ts.isArrayLiteralExpression(mArg)) {
        for (const el of mArg.elements) {
          const s = ts.isExpression(el) ? getStringLiteral(el) : null;
          if (!s || !addM(s)) {
            app.unsupportedReason = "Unsupported method array in .on()";
            return;
          }
        }
      } else {
        app.unsupportedReason = "Dynamic method in .on()";
        return;
      }
      const pStr = getStringLiteral(args[1]);
      if (pStr === null) {
        app.unsupportedReason = "Dynamic path in .on()";
        return;
      }
      const parsed = parseHonoPath(joinHonoPaths(app.basePath, pStr));
      const handlers = Array.from(args.slice(2)).map((h) => analyzeHandler(h, sf, source, rt, app.usedRuntime));
      app.entries.push({ kind: "route", methods, path: parsed, handlers, stmtIdx });
      return;
    }

    // app.use(mw) or app.use(path, ...mws)
    if (method === "use") {
      if (args.length === 0) {
        app.unsupportedReason = "Hono .use() missing args";
        return;
      }
      const firstStr = getStringLiteral(args[0]);
      let rawPath: string;
      let mwArgs: ts.Expression[];
      if (firstStr !== null) {
        rawPath = joinHonoPaths(app.basePath, firstStr);
        mwArgs = Array.from(args.slice(1));
      } else {
        rawPath = joinHonoPaths(app.basePath, "*");
        mwArgs = Array.from(args);
      }
      if (mwArgs.length === 0) {
        app.unsupportedReason = "Hono .use() missing middleware";
        return;
      }
      const parsed = parseHonoPath(rawPath);
      const handlers = mwArgs.map((h) => ({
        ...analyzeHandler(h, sf, source, rt, app.usedRuntime),
        needsFullCtx: true,
      }));
      app.entries.push({ kind: "middleware", methods: ["ALL"], path: parsed, handlers, stmtIdx });
      return;
    }

    // app.notFound(handler)
    if (method === "notFound" && args.length === 1) {
      app.notFoundHandler = { ...analyzeHandler(args[0]!, sf, source, rt, app.usedRuntime), stmtIdx };
      return;
    }

    // app.onError(handler)
    if (method === "onError" && args.length === 1) {
      const u = unwrapParens(args[0]!);
      app.onErrorHandler = { rawFnSource: source.slice(u.getStart(sf), u.getEnd()), stmtIdx };
      return;
    }

    // app.route("/prefix", subApp) -> inline subApp entries with prefix!
    if (method === "route" && args.length === 2) {
      const pfx = getStringLiteral(args[0]);
      const subId = unwrapParens(args[1]!);
      if (pfx === null || !ts.isIdentifier(subId)) {
        app.unsupportedReason = "Hono .route() requires static prefix and local subApp identifier";
        return;
      }
      const sub = apps.get(subId.text);
      if (!sub || sub.unsupportedReason || sub.onErrorHandler || sub.notFoundHandler) {
        app.unsupportedReason = `Sub-app ${subId.text} requires native Hono routing`;
        return;
      }
      const fullPrefix = joinHonoPaths(app.basePath, pfx);
      for (const e of sub.entries) {
        const joined = parseHonoPath(joinHonoPaths(fullPrefix, e.path.raw));
        app.entries.push({ ...e, path: joined, stmtIdx });
      }
      for (const r of sub.usedRuntime) app.usedRuntime.add(r);
      sub.mountedIntoParent = true;
      return;
    }

    app.unsupportedReason = `Unsupported Hono method .${method}()`;
  };

  // Pass 1: collect `const app = new Hono()...` and `app.get(...)` statements in this scope
  for (const stmt of stmts) {
    if (ts.isVariableStatement(stmt) && stmt.declarationList.declarations.length === 1) {
      const decl = stmt.declarationList.declarations[0]!;
      if (ts.isIdentifier(decl.name) && decl.initializer) {
        const chain = unwrapHonoChain(decl.initializer, imports.honoClassNames);
        if (chain) {
          // Reject non-empty options like `new Hono({ strict: false })` or custom router for safety
          const optsArgs = chain.newExpr.arguments;
          const appState = {
            varName: decl.name.text,
            basePath: "",
            declStmt: stmt,
            declInit: decl.initializer,
            entries: [] as RouteEntryIR[],
            registrationStmts: [] as ts.Statement[],
            usedRuntime: new Set<keyof HonoRuntimeRefs>(),
            mountedIntoParent: false,
            escaped: false,
            unsupportedReason:
              optsArgs && optsArgs.length > 0 ? "Custom new Hono(options) falls back to native Hono" : undefined,
          };
          if (!appState.unsupportedReason) {
            const chainedPathRef = { current: null as string | null };
            try {
              for (const c of chain.calls) {
                applyCall(appState, c, chainedPathRef, -1);
                if (appState.unsupportedReason) break;
              }
            } catch (err) {
              appState.unsupportedReason = err instanceof AlloyHonoUnsupportedError ? err.message : String(err);
            }
          }
          apps.set(appState.varName, appState);
          continue;
        }
      }
    }

    // Standalone registration statement: `app.get(...);` or chained `app.get(...).post(...);`
    if (ts.isExpressionStatement(stmt)) {
      const calls: ts.CallExpression[] = [];
      let cur = unwrapParens(stmt.expression);
      while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
        calls.push(cur);
        cur = unwrapParens(cur.expression.expression);
      }
      if (calls.length > 0 && ts.isIdentifier(cur)) {
        const appState = apps.get(cur.text);
        if (appState && !appState.unsupportedReason) {
          calls.reverse();
          const chainedPathRef = { current: null as string | null };
          const curStmtIdx = appState.registrationStmts.length;
          try {
            for (const c of calls) {
              applyCall(appState, c, chainedPathRef, curStmtIdx);
              if (appState.unsupportedReason) break;
            }
            if (!appState.unsupportedReason) {
              appState.registrationStmts.push(stmt);
            }
          } catch (err) {
            appState.unsupportedReason = err instanceof AlloyHonoUnsupportedError ? err.message : String(err);
          }
        }
      }
    }
  }

  // Pass 2: Fixpoint escape analysis — if an outer app falls back to native Hono,
  // any sub-app passed to its .route() MUST also fall back (native Hono reads subApp.routes!).
  let escapeChanged = true;
  while (escapeChanged) {
    escapeChanged = false;
    const regStmtSet = new Set<ts.Statement>();
    for (const app of apps.values()) {
      if (app.unsupportedReason) continue;
      regStmtSet.add(app.declStmt);
      for (const s of app.registrationStmts) regStmtSet.add(s);
    }

    // Recognize bundler default-export aliases (esbuild/Rolldown lower `export default app` to
    // `var entry_default = app; export { entry_default as default };`): if `alias` is ONLY ever
    // referenced in an `export { alias as default }` specifier, `app` does NOT escape dynamically!
    const defaultExportAliasStmts = new Set<ts.Statement>();
    if (isTopLevel) {
      const defaultExportedNames = new Set<string>();
      for (const s of stmts) {
        if (ts.isExportDeclaration(s) && !s.moduleSpecifier && s.exportClause && ts.isNamedExports(s.exportClause)) {
          for (const el of s.exportClause.elements) {
            if (el.name.text === "default") defaultExportedNames.add((el.propertyName ?? el.name).text);
          }
        }
      }
      for (const s of stmts) {
        if (!ts.isVariableStatement(s) || isExportedStatement(s)) continue;
        if (s.declarationList.declarations.length !== 1) continue;
        const d = s.declarationList.declarations[0]!;
        if (!ts.isIdentifier(d.name) || !d.initializer) continue;
        const initId = unwrapParens(d.initializer);
        if (!ts.isIdentifier(initId) || !apps.has(initId.text)) continue;
        const alias = d.name.text;
        if (!defaultExportedNames.has(alias)) continue;
        // Verify `alias` is NOT referenced as a value anywhere else in `stmts` (outside its own decl & export specifier)
        let usedElsewhere = false;
        const scanAlias = (n: ts.Node): void => {
          if (usedElsewhere || ts.isTypeNode(n)) return;
          if (ts.isIdentifier(n) && n.text === alias && n !== d.name && isValueIdentifierReference(n)) {
            usedElsewhere = true;
            return;
          }
          ts.forEachChild(n, scanAlias);
        };
        for (const other of stmts) {
          if (other === s || ts.isExportDeclaration(other)) continue;
          scanAlias(other);
        }
        if (!usedElsewhere) defaultExportAliasStmts.add(s);
      }
    }

    for (const stmt of stmts) {
      if (regStmtSet.has(stmt) || defaultExportAliasStmts.has(stmt)) continue;

      if (ts.isExportAssignment(stmt) && !stmt.isExportEquals && ts.isIdentifier(unwrapParens(stmt.expression))) {
        continue;
      }
      if (ts.isExportDeclaration(stmt)) continue;
      // Returning a Hono app from ANY factory function (exported OR bundled internal helper)
      // may feed real Hono's `outer.route(prefix, createSubApp())` (which reads `subApp.routes.map(...)`).
      // Only allow `return app;` when every call site of the enclosing factory exclusively uses `.fetch`/`.request`!
      if (
        !isTopLevel &&
        ts.isReturnStatement(stmt) &&
        stmt.expression &&
        ts.isIdentifier(unwrapParens(stmt.expression)) &&
        canSafelyReturnHonoApp(enclosingBlock, inExportedFn, sf)
      ) {
        continue;
      }

      const checkEscape = (n: ts.Node, shadowed: ReadonlySet<string>): void => {
        if (ts.isTypeNode(n)) return;
        const nextShadow = extendShadowedScope(n, shadowed);
        if (ts.isPropertyAccessExpression(n) && ts.isIdentifier(n.expression) && !shadowed.has(n.expression.text)) {
          const app = apps.get(n.expression.text);
          if (app && !app.unsupportedReason && (n.name.text === "fetch" || n.name.text === "request")) {
            return;
          }
        }
        if (ts.isIdentifier(n) && isValueIdentifierReference(n) && !shadowed.has(n.text)) {
          const app = apps.get(n.text);
          if (app && !app.unsupportedReason) {
            app.escaped = true;
            app.unsupportedReason = `Hono app ${n.text} escapes to dynamic expression`;
            escapeChanged = true;
          }
        }
        ts.forEachChild(n, (c) => checkEscape(c, nextShadow));
      };
      checkEscape(stmt, new Set());
    }
  }

  // Sub-router parent-context guard: if an exported app reads <ctxParam>.get(...) / <ctxParam>.var
  // without ANY local <ctxParam>.set(...) across its routes/middlewares, it is a mounted sub-router
  // expecting a parent Hono app's middleware context.
  for (const app of apps.values()) {
    if (app.unsupportedReason || app.mountedIntoParent) continue;
    let readsCtxVar = false;
    let writesCtxVar = false;
    for (const e of app.entries) {
      for (const h of e.handlers) {
        const mParam = /^(?:async\s+)?(?:function\s*\(\s*|\(\s*)([A-Za-z_$][A-Za-z0-9_$]*)|^(?:async\s+)?([A-Za-z_$][A-Za-z0-9_$]*)\s*=>/.exec(h.rawFnSource.trim());
        const pName = mParam?.[1] ?? mParam?.[2];
        if (!pName) continue;
        const esc = pName.replace(/\$/g, "\\$");
        if (new RegExp(`\\b${esc}\\s*\\.\\s*(?:get\\s*\\(|var\\b)`).test(h.rawFnSource)) readsCtxVar = true;
        if (new RegExp(`\\b${esc}\\s*\\.\\s*set\\s*\\(`).test(h.rawFnSource)) writesCtxVar = true;
      }
    }
    if (readsCtxVar && !writesCtxVar && app.entries.length > 0) {
      const isExportedDecl = isExportedStatement(app.declStmt);
      const isExportedElsewhere = stmts.some(
        (s) =>
          (ts.isExportAssignment(s) && !s.isExportEquals && ts.isIdentifier(unwrapParens(s.expression)) && unwrapParens(s.expression).getText(sf) === app.varName) ||
          (ts.isExportDeclaration(s) &&
            s.exportClause !== undefined &&
            ts.isNamedExports(s.exportClause) &&
            s.exportClause.elements.some((el) => (el.propertyName ?? el.name).text === app.varName)),
      );
      if (inExportedFn || isExportedDecl || isExportedElsewhere) {
        app.unsupportedReason = `Hono sub-router ${app.varName} reads parent context vars without local c.set()`;
      }
    }
  }

  // Named-exported Hono apps (`export const subApp = new Hono()` or `export { subApp }`) can be
  // imported by another module and passed to real Hono's `parent.route(prefix, subApp)`, which reads
  // `subApp.routes.map(...)`! Only `export default app` (or `export { app as default }`) is guaranteed
  // to act as a standalone `{ fetch, request }` entrypoint.
  for (const app of apps.values()) {
    if (app.unsupportedReason) continue;
    const isNamedExportDecl = isTopLevel && isExportedStatement(app.declStmt);
    const isNamedExportSpec =
      isTopLevel &&
      stmts.some(
        (s) =>
          ts.isExportDeclaration(s) &&
          !s.moduleSpecifier &&
          s.exportClause !== undefined &&
          ts.isNamedExports(s.exportClause) &&
          s.exportClause.elements.some(
            (el) => (el.propertyName ?? el.name).text === app.varName && el.name.text !== "default",
          ),
      );
    if (isNamedExportDecl || isNamedExportSpec) {
      app.escaped = true;
      app.unsupportedReason = `Hono app ${app.varName} is named-exported and may be mounted via parent.route()`;
    }
  }

  for (const app of apps.values()) {
    const flags = app.declStmt.declarationList.flags;
    const isConst = (flags & ts.NodeFlags.Const) !== 0;
    if (!isConst) {
      let reassigned = false;
      const checkAssign = (n: ts.Node): void => {
        if (
          ts.isBinaryExpression(n) &&
          n.operatorToken.kind === ts.SyntaxKind.EqualsToken &&
          ts.isIdentifier(n.left) &&
          n.left.text === app.varName
        ) {
          reassigned = true;
        }
        ts.forEachChild(n, checkAssign);
      };
      for (const s of stmts) {
        if (s !== app.declStmt) checkAssign(s);
      }
      if (reassigned) app.unsupportedReason = `Hono app ${app.varName} is reassigned`;
    }
  }

  const out: AnalyzedHonoApp[] = [];
  for (const [, app] of apps) {
    if (app.unsupportedReason) continue;
    out.push({
      id: `${app.varName}_${nextId()}`,
      ir: {
        varName: app.varName,
        entries: app.entries,
        ...(app.notFoundHandler ? { notFoundHandler: app.notFoundHandler } : {}),
        ...(app.onErrorHandler ? { onErrorHandler: app.onErrorHandler } : {}),
      },
      declStmt: app.declStmt,
      declInit: app.declInit,
      registrationStmts: app.registrationStmts,
      usedRuntime: app.usedRuntime,
      isSubAppOnly: app.mountedIntoParent,
      isTopLevel,
    });
  }
  return out;
}
