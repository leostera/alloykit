/**
 * TypeScript AST analyzer for @alloykit/trpc.
 *
 * Statically analyzes:
 *   - `initTRPC.context<...>().create(opts?)`
 *   - `t.middleware(fn)`
 *   - `t.procedure` chains (`.use()`, `.input()`, `.output()`, `.query()`, `.mutation()`)
 *     including reusable derived procedure builders (`const authed = t.procedure.use(...)`)
 *   - `t.router({ ... })` (including nested routers & inline router records)
 *   - `t.mergeRouters(r1, r2, ...)`
 *   - `fetchRequestHandler({ endpoint, req, router, createContext, onError, batching })`
 *   - `t.createCallerFactory(router)` / `createCallerFactory(router)`
 */

import ts from "typescript";
import {
  collectImportBindings,
  extendShadowedScope,
  isExportedStatement,
  isValueIdentifierReference,
  type ImportBinding,
} from "@alloykit/core";
import {
  AlloyTrpcUnsupportedError,
  composeProcedureStages,
  flattenRouterTree,
  type ProcedureStageIR,
  type RouterTreeNode,
  type TrpcRouterIR,
} from "./ir.js";

export interface TrpcImports {
  readonly initTRPCNames: ReadonlySet<string>;
  readonly trpcErrorNames: ReadonlySet<string>;
  readonly fetchHandlerNames: ReadonlySet<string>;
  readonly trpcNamespaces: ReadonlySet<string>;
  readonly bindings: ReadonlyMap<string, ImportBinding>;
}

export function isTrpcModuleSpecifier(specifier: string): boolean {
  return (
    specifier === "@trpc/server" ||
    specifier === "@trpc/server/adapters/fetch" ||
    specifier.startsWith("@trpc/server/")
  );
}

export function collectTrpcImports(
  sf: ts.SourceFile,
  matchSpec: (specifier: string) => boolean,
): TrpcImports {
  const bindings = collectImportBindings(sf);
  const initTRPCNames = new Set<string>();
  const trpcErrorNames = new Set<string>();
  const fetchHandlerNames = new Set<string>();
  const trpcNamespaces = new Set<string>();

  for (const b of bindings.values()) {
    if (!matchSpec(b.moduleSpecifier)) continue;
    if (b.importedName === "*") {
      trpcNamespaces.add(b.localName);
    } else if (b.importedName === "initTRPC") {
      initTRPCNames.add(b.localName);
    } else if (b.importedName === "TRPCError") {
      trpcErrorNames.add(b.localName);
    } else if (b.importedName === "fetchRequestHandler") {
      fetchHandlerNames.add(b.localName);
    }
  }

  return {
    initTRPCNames,
    trpcErrorNames,
    fetchHandlerNames,
    trpcNamespaces,
    bindings,
  };
}

interface TrpcInstanceInfo {
  readonly varName: string;
  readonly isDev: boolean | "env";
  readonly stmt: ts.Statement;
}

interface ProcedureBuilderInfo {
  readonly tInstance: string;
  readonly stages: ReadonlyArray<ProcedureStageIR>;
}

interface RouterBindingInfo {
  readonly varName: string;
  readonly tInstance: string;
  readonly isDev: boolean | "env";
  readonly tree: RouterTreeNode;
  readonly ir: TrpcRouterIR;
  readonly declStmt: ts.Statement;
  readonly isTopLevel: boolean;
  readonly isExported: boolean;
}

export interface CompiledFetchConsumer {
  readonly kind: "fetch";
  readonly callNode: ts.CallExpression;
  readonly routerVarName: string;
  readonly routerIr: TrpcRouterIR;
  readonly optsWithoutRouterSrc: string;
}

export interface CompiledCallerConsumer {
  readonly kind: "caller";
  readonly callNode: ts.CallExpression;
  readonly routerVarName: string;
  readonly routerIr: TrpcRouterIR;
}

export type CompiledTrpcConsumer = CompiledFetchConsumer | CompiledCallerConsumer;

export interface AnalyzedTrpcModule {
  readonly routers: ReadonlyMap<string, TrpcRouterIR>;
  readonly consumers: ReadonlyArray<CompiledTrpcConsumer>;
  readonly prunableBindings: ReadonlySet<string>;
  readonly trpcErrorRefRanges: ReadonlyArray<readonly [number, number]>;
  readonly canStripTrpc: boolean;
  readonly unsupportedReasons: ReadonlyArray<string>;
}

function unwrapParens(node: ts.Expression): ts.Expression {
  let cur = node;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

function unwrapAsOrSatisfies(node: ts.Expression): ts.Expression {
  let cur = unwrapParens(node);
  while (
    ts.isAsExpression(cur) ||
    ts.isSatisfiesExpression(cur) ||
    ts.isNonNullExpression(cur)
  ) {
    cur = unwrapParens(cur.expression);
  }
  return cur;
}

function getPropertyKeyName(name: ts.PropertyName): string | null {
  if (ts.isIdentifier(name)) return name.text;
  if (ts.isStringLiteral(name) || ts.isNoSubstitutionTemplateLiteral(name)) return name.text;
  if (ts.isNumericLiteral(name)) return name.text;
  return null;
}

/**
 * Slice an expression from `source`, optionally rewriting non-shadowed `TRPCError`
 * identifier references to `trpcErrorRefName`.
 */
function sliceExprWithRewrites(
  node: ts.Node,
  source: string,
  sf: ts.SourceFile,
  trpcErrorNames: ReadonlySet<string>,
  trpcErrorRefName: string | null,
): string {
  const baseStart = node.getStart(sf);
  const baseEnd = node.getEnd();
  const raw = source.slice(baseStart, baseEnd);
  if (!trpcErrorRefName || trpcErrorNames.size === 0) return raw;

  const replacements: Array<{ start: number; end: number; text: string }> = [];
  const visit = (n: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (ts.isTypeNode(n)) return;
    if (
      ts.isIdentifier(n) &&
      trpcErrorNames.has(n.text) &&
      !shadowed.has(n.text) &&
      isValueIdentifierReference(n)
    ) {
      replacements.push({
        start: n.getStart(sf) - baseStart,
        end: n.getEnd() - baseStart,
        text: trpcErrorRefName,
      });
      return;
    }
    const nextShadowed = extendShadowedScope(n, shadowed);
    ts.forEachChild(n, (child) => visit(child, nextShadowed));
  };
  visit(node, new Set());
  if (replacements.length === 0) return raw;

  replacements.sort((a, b) => b.start - a.start);
  let out = raw;
  for (const r of replacements) {
    out = out.slice(0, r.start) + r.text + out.slice(r.end);
  }
  return out;
}

/** Check whether `expr` refers to `initTRPC` (direct import or namespace property). */
function isInitTrpcRef(expr: ts.Expression, imports: TrpcImports): boolean {
  const u = unwrapAsOrSatisfies(expr);
  if (ts.isIdentifier(u) && imports.initTRPCNames.has(u.text)) return true;
  if (
    ts.isPropertyAccessExpression(u) &&
    ts.isIdentifier(u.expression) &&
    imports.trpcNamespaces.has(u.expression.text) &&
    u.name.text === "initTRPC"
  ) {
    return true;
  }
  return false;
}

/** Parse `initTRPC.context<...>().meta<...>().create(opts?)`, returning `{ isDev }` or `null`. */
function parseInitTrpcCreate(
  expr: ts.Expression,
  imports: TrpcImports,
): { readonly isDev: boolean | "env" } | null {
  const u = unwrapAsOrSatisfies(expr);
  if (!ts.isCallExpression(u)) return null;
  if (!ts.isPropertyAccessExpression(u.expression) || u.expression.name.text !== "create") {
    return null;
  }

  // Walk receiver chain: must terminate at `initTRPC` with only `.context()` / `.meta()` calls.
  let cur: ts.Expression = unwrapAsOrSatisfies(u.expression.expression);
  while (!isInitTrpcRef(cur, imports)) {
    if (
      ts.isCallExpression(cur) &&
      ts.isPropertyAccessExpression(cur.expression) &&
      (cur.expression.name.text === "context" || cur.expression.name.text === "meta")
    ) {
      cur = unwrapAsOrSatisfies(cur.expression.expression);
      continue;
    }
    return null;
  }

  // Validate `.create(opts?)` options
  if (u.arguments.length === 0) {
    return { isDev: "env" };
  }
  if (u.arguments.length > 1) {
    throw new AlloyTrpcUnsupportedError("initTRPC.create() with multiple arguments is not supported");
  }
  const arg = unwrapAsOrSatisfies(u.arguments[0]!);
  if (!ts.isObjectLiteralExpression(arg)) {
    throw new AlloyTrpcUnsupportedError("Dynamic initTRPC.create(opts) options object is not statically supported");
  }

  let isDev: boolean | "env" = "env";
  for (const prop of arg.properties) {
    if (!ts.isPropertyAssignment(prop)) {
      throw new AlloyTrpcUnsupportedError("Unsupported shorthand/spread property in initTRPC.create() options");
    }
    const key = getPropertyKeyName(prop.name);
    if (key === "transformer") {
      throw new AlloyTrpcUnsupportedError("Custom tRPC transformer (e.g. superjson) is not statically supported");
    }
    if (key === "errorFormatter") {
      throw new AlloyTrpcUnsupportedError("Custom tRPC errorFormatter is not statically supported");
    }
    if (key === "isDev") {
      const v = unwrapAsOrSatisfies(prop.initializer);
      if (v.kind === ts.SyntaxKind.TrueKeyword) {
        isDev = true;
      } else if (v.kind === ts.SyntaxKind.FalseKeyword) {
        isDev = false;
      } else {
        throw new AlloyTrpcUnsupportedError("Non-literal isDev option in initTRPC.create() is not supported");
      }
      continue;
    }
    if (key === "allowOutsideOfServer" || key === "isServer") {
      continue;
    }
    throw new AlloyTrpcUnsupportedError(
      `Unsupported initTRPC.create() option "${key ?? "<computed>"}"`,
    );
  }

  return { isDev };
}

function isFetchRequestHandlerCall(expr: ts.CallExpression, imports: TrpcImports): boolean {
  const callee = unwrapAsOrSatisfies(expr.expression);
  if (ts.isIdentifier(callee) && imports.fetchHandlerNames.has(callee.text)) return true;
  if (
    ts.isPropertyAccessExpression(callee) &&
    ts.isIdentifier(callee.expression) &&
    imports.trpcNamespaces.has(callee.expression.text) &&
    callee.name.text === "fetchRequestHandler"
  ) {
    return true;
  }
  return false;
}

export function analyzeTrpcModule(
  sf: ts.SourceFile,
  source: string,
  imports: TrpcImports,
  trpcErrorRefName: string,
): AnalyzedTrpcModule {
  const tInstances = new Map<string, TrpcInstanceInfo>();
  // Destructured helpers mapped back to their `t` instance name
  const routerFnToT = new Map<string, string>();
  const mergeFnToT = new Map<string, string>();
  const middlewareFnToT = new Map<string, string>();
  const callerFactoryFnToT = new Map<string, string>();
  const procedureBuilders = new Map<string, ProcedureBuilderInfo>();
  // `const mw = t.middleware(fn)` -> extracted unwrapped `fn` source
  const middlewareBindings = new Map<string, { readonly tInstance: string; readonly fnExprSrc: string }>();
  // Standalone bound completed procedures (`const getUser = t.procedure.query(...)`)
  const boundProcedures = new Map<string, { readonly tInstance: string; readonly node: RouterTreeNode }>();
  // Named routers (`const userRouter = t.router(...)`, `const appRouter = ...`)
  const routerBindings = new Map<string, RouterBindingInfo>();

  const prunableBindings = new Set<string>();
  const unsupportedReasons: string[] = [];
  let inlineRouterCounter = 0;

  function isMethodOfT(expr: ts.Expression, method: "router" | "mergeRouters" | "middleware" | "createCallerFactory"): string | null {
    const u = unwrapAsOrSatisfies(expr);
    if (ts.isPropertyAccessExpression(u) && ts.isIdentifier(u.expression) && u.name.text === method) {
      if (tInstances.has(u.expression.text)) return u.expression.text;
    }
    if (ts.isIdentifier(u)) {
      if (method === "router") return routerFnToT.get(u.text) ?? null;
      if (method === "mergeRouters") return mergeFnToT.get(u.text) ?? null;
      if (method === "middleware") return middlewareFnToT.get(u.text) ?? null;
      if (method === "createCallerFactory") return callerFactoryFnToT.get(u.text) ?? null;
    }
    return null;
  }

  function isBaseProcedure(expr: ts.Expression): ProcedureBuilderInfo | null {
    const u = unwrapAsOrSatisfies(expr);
    if (ts.isPropertyAccessExpression(u) && ts.isIdentifier(u.expression) && u.name.text === "procedure") {
      if (tInstances.has(u.expression.text)) {
        return { tInstance: u.expression.text, stages: [] };
      }
    }
    if (ts.isIdentifier(u)) {
      return procedureBuilders.get(u.text) ?? null;
    }
    return null;
  }

  function extractMiddlewareFnSrc(arg: ts.Expression, rewriteTrpcError: boolean): string {
    const u = unwrapAsOrSatisfies(arg);
    if (ts.isIdentifier(u)) {
      const bound = middlewareBindings.get(u.text);
      if (bound) return bound.fnExprSrc;
    }
    if (ts.isCallExpression(u)) {
      const tName = isMethodOfT(u.expression, "middleware");
      if (tName) {
        if (u.arguments.length !== 1) {
          throw new AlloyTrpcUnsupportedError("t.middleware() expects exactly 1 argument");
        }
        return sliceExprWithRewrites(
          u.arguments[0]!,
          source,
          sf,
          imports.trpcErrorNames,
          rewriteTrpcError ? trpcErrorRefName : null,
        );
      }
      // Check for unsupported middleware chaining like `mw.unstable_pipe(...)`
      if (ts.isPropertyAccessExpression(u.expression)) {
        const innerName = u.expression.name.text;
        if (innerName === "unstable_pipe" || innerName === "pipe") {
          throw new AlloyTrpcUnsupportedError(`Middleware .${innerName}() is not statically supported`);
        }
      }
    }
    return sliceExprWithRewrites(
      u,
      source,
      sf,
      imports.trpcErrorNames,
      rewriteTrpcError ? trpcErrorRefName : null,
    );
  }

  /**
   * Parse a procedure builder chain (`t.procedure.use(...).input(...).output(...)`)
   * without a terminal `.query()`/`.mutation()`.
   */
  function parseProcedureBuilder(expr: ts.Expression, rewriteTrpcError: boolean): ProcedureBuilderInfo | null {
    const base = isBaseProcedure(expr);
    if (base) return base;

    const u = unwrapAsOrSatisfies(expr);
    if (!ts.isCallExpression(u) || !ts.isPropertyAccessExpression(u.expression)) return null;

    const method = u.expression.name.text;
    const recv = parseProcedureBuilder(u.expression.expression, rewriteTrpcError);
    if (!recv) return null;

    if (method === "use") {
      if (u.arguments.length !== 1) {
        throw new AlloyTrpcUnsupportedError("Procedure .use() expects exactly 1 argument");
      }
      const fnExprSrc = extractMiddlewareFnSrc(u.arguments[0]!, rewriteTrpcError);
      return {
        tInstance: recv.tInstance,
        stages: composeProcedureStages(recv.stages, [{ kind: "middleware", fnExprSrc }]),
      };
    }

    if (method === "input") {
      if (u.arguments.length !== 1) {
        throw new AlloyTrpcUnsupportedError("Procedure .input() expects exactly 1 argument");
      }
      const schemaExprSrc = sliceExprWithRewrites(
        u.arguments[0]!,
        source,
        sf,
        imports.trpcErrorNames,
        rewriteTrpcError ? trpcErrorRefName : null,
      );
      return {
        tInstance: recv.tInstance,
        stages: composeProcedureStages(recv.stages, [{ kind: "input", schemaExprSrc }]),
      };
    }

    if (method === "output") {
      if (u.arguments.length !== 1) {
        throw new AlloyTrpcUnsupportedError("Procedure .output() expects exactly 1 argument");
      }
      const schemaExprSrc = sliceExprWithRewrites(
        u.arguments[0]!,
        source,
        sf,
        imports.trpcErrorNames,
        rewriteTrpcError ? trpcErrorRefName : null,
      );
      return {
        tInstance: recv.tInstance,
        stages: composeProcedureStages(recv.stages, [{ kind: "output", schemaExprSrc }]),
      };
    }

    if (method === "query" || method === "mutation") {
      return null;
    }

    if (method === "subscription") {
      throw new AlloyTrpcUnsupportedError("tRPC subscriptions/SSE are not statically supported");
    }

    throw new AlloyTrpcUnsupportedError(`Unsupported tRPC procedure builder method ".${method}()"`);
  }

  /** Parse a completed procedure (`.query(fn)` or `.mutation(fn)`). */
  function parseCompletedProcedure(
    expr: ts.Expression,
    rewriteTrpcError: boolean,
  ): { readonly tInstance: string; readonly node: RouterTreeNode } | null {
    const u = unwrapAsOrSatisfies(expr);
    if (ts.isIdentifier(u)) {
      return boundProcedures.get(u.text) ?? null;
    }
    if (!ts.isCallExpression(u) || !ts.isPropertyAccessExpression(u.expression)) return null;
    const method = u.expression.name.text;
    if (method === "subscription") {
      const recv = parseProcedureBuilder(u.expression.expression, rewriteTrpcError);
      if (recv) {
        throw new AlloyTrpcUnsupportedError("tRPC subscriptions/SSE are not statically supported");
      }
      return null;
    }
    if (method !== "query" && method !== "mutation") return null;

    const builder = parseProcedureBuilder(u.expression.expression, rewriteTrpcError);
    if (!builder) return null;
    if (u.arguments.length !== 1) {
      throw new AlloyTrpcUnsupportedError(`Procedure .${method}() expects exactly 1 resolver argument`);
    }
    const resolverExprSrc = sliceExprWithRewrites(
      u.arguments[0]!,
      source,
      sf,
      imports.trpcErrorNames,
      rewriteTrpcError ? trpcErrorRefName : null,
    );
    return {
      tInstance: builder.tInstance,
      node: {
        kind: "procedure",
        procKind: method,
        stages: builder.stages,
        resolverExprSrc,
      },
    };
  }

  /** Recursively parse a router expression, nested object literal, or mergeRouters call. */
  function parseRouterExpr(
    expr: ts.Expression,
    rewriteTrpcError: boolean,
  ): { readonly tInstance: string; readonly tree: RouterTreeNode } | null {
    const u = unwrapAsOrSatisfies(expr);

    if (ts.isIdentifier(u)) {
      const existing = routerBindings.get(u.text);
      if (existing) {
        return { tInstance: existing.tInstance, tree: existing.tree };
      }
      return null;
    }

    if (ts.isCallExpression(u)) {
      const tRouter = isMethodOfT(u.expression, "router");
      if (tRouter) {
        if (u.arguments.length !== 1) {
          throw new AlloyTrpcUnsupportedError("t.router() expects exactly 1 object argument");
        }
        const arg = unwrapAsOrSatisfies(u.arguments[0]!);
        if (!ts.isObjectLiteralExpression(arg)) {
          throw new AlloyTrpcUnsupportedError("Dynamic t.router(expr) is not statically supported");
        }
        return {
          tInstance: tRouter,
          tree: parseRouterRecord(arg, tRouter, rewriteTrpcError),
        };
      }

      const tMerge = isMethodOfT(u.expression, "mergeRouters");
      if (tMerge) {
        if (u.arguments.length === 0) {
          throw new AlloyTrpcUnsupportedError("t.mergeRouters() with zero arguments is not supported");
        }
        const children: RouterTreeNode[] = [];
        for (const arg of u.arguments) {
          if (ts.isSpreadElement(arg)) {
            throw new AlloyTrpcUnsupportedError("Spread arguments in t.mergeRouters() are not statically supported");
          }
          const parsed = parseRouterExpr(arg, rewriteTrpcError);
          if (!parsed) {
            throw new AlloyTrpcUnsupportedError("Dynamic router argument in t.mergeRouters() is not statically supported");
          }
          children.push(parsed.tree);
        }
        return {
          tInstance: tMerge,
          tree: { kind: "merge", routers: children },
        };
      }
    }

    return null;
  }

  function parseRouterRecord(
    obj: ts.ObjectLiteralExpression,
    tInstance: string,
    rewriteTrpcError: boolean,
  ): RouterTreeNode {
    const entries: Array<readonly [string, RouterTreeNode]> = [];
    for (const prop of obj.properties) {
      if (ts.isSpreadAssignment(prop)) {
        throw new AlloyTrpcUnsupportedError("Spread properties in tRPC router are not statically supported");
      }
      if (!ts.isPropertyAssignment(prop) && !ts.isShorthandPropertyAssignment(prop)) {
        throw new AlloyTrpcUnsupportedError("Unsupported method/accessor property in tRPC router");
      }
      const key = getPropertyKeyName(prop.name);
      if (key === null) {
        throw new AlloyTrpcUnsupportedError("Computed property key in tRPC router is not statically supported");
      }
      const valExpr = ts.isShorthandPropertyAssignment(prop) ? prop.name : prop.initializer;
      const uVal = unwrapAsOrSatisfies(valExpr);

      const proc = parseCompletedProcedure(uVal, rewriteTrpcError);
      if (proc) {
        entries.push([key, proc.node]);
        continue;
      }

      const subRouter = parseRouterExpr(uVal, rewriteTrpcError);
      if (subRouter) {
        entries.push([key, subRouter.tree]);
        continue;
      }

      if (ts.isObjectLiteralExpression(uVal)) {
        entries.push([key, parseRouterRecord(uVal, tInstance, rewriteTrpcError)]);
        continue;
      }

      throw new AlloyTrpcUnsupportedError(
        `Dynamic or unsupported procedure/sub-router entry "${key}" in tRPC router`,
      );
    }
    return { kind: "router", entries };
  }

  // Pass 1: Discover top-level tRPC declarations (t, destructured helpers, middlewares,
  // derived procedures, routers, merged routers).
  // We first run with `rewriteTrpcError = true`; if we later determine `canStripTrpc` is false,
  // we re-run cleanly without rewriting `TRPCError`.
  function analyzePass(rewriteTrpcError: boolean): {
    consumers: CompiledTrpcConsumer[];
    routers: Map<string, TrpcRouterIR>;
    tStatements: Set<ts.Statement>;
    consumerCalls: Set<ts.CallExpression>;
    exportedRouterNames: Set<string>;
  } {
    tInstances.clear();
    routerFnToT.clear();
    mergeFnToT.clear();
    middlewareFnToT.clear();
    callerFactoryFnToT.clear();
    procedureBuilders.clear();
    middlewareBindings.clear();
    boundProcedures.clear();
    routerBindings.clear();
    prunableBindings.clear();
    inlineRouterCounter = 0;

    const tStatements = new Set<ts.Statement>();
    const consumerCalls = new Set<ts.CallExpression>();
    const exportedRouterNames = new Set<string>();

    for (const stmt of sf.statements) {
      if (!ts.isVariableStatement(stmt)) continue;
      const exported = isExportedStatement(stmt);

      for (const decl of stmt.declarationList.declarations) {
        if (!decl.initializer) continue;
        const init = unwrapAsOrSatisfies(decl.initializer);

        // 1. `const t = initTRPC...create(...)`
        if (ts.isIdentifier(decl.name)) {
          const created = parseInitTrpcCreate(init, imports);
          if (created) {
            tInstances.set(decl.name.text, {
              varName: decl.name.text,
              isDev: created.isDev,
              stmt,
            });
            tStatements.add(stmt);
            if (!exported) prunableBindings.add(decl.name.text);
            continue;
          }
        }

        // 2. Destructuring `const { router, procedure, middleware, mergeRouters, createCallerFactory } = t;`
        if (ts.isObjectBindingPattern(decl.name) && ts.isIdentifier(init) && tInstances.has(init.text)) {
          const tName = init.text;
          let allKnown = true;
          for (const el of decl.name.elements) {
            if (!ts.isIdentifier(el.name)) {
              allKnown = false;
              continue;
            }
            const propName = el.propertyName && ts.isIdentifier(el.propertyName)
              ? el.propertyName.text
              : el.name.text;
            const localName = el.name.text;
            if (propName === "router") routerFnToT.set(localName, tName);
            else if (propName === "mergeRouters") mergeFnToT.set(localName, tName);
            else if (propName === "middleware") middlewareFnToT.set(localName, tName);
            else if (propName === "createCallerFactory") callerFactoryFnToT.set(localName, tName);
            else if (propName === "procedure") procedureBuilders.set(localName, { tInstance: tName, stages: [] });
            else allKnown = false;

            if (!exported && allKnown) prunableBindings.add(localName);
          }
          if (allKnown) tStatements.add(stmt);
          continue;
        }

        if (!ts.isIdentifier(decl.name)) continue;
        const name = decl.name.text;

        // 3. Aliased `t.router`, `t.mergeRouters`, `t.middleware`, `t.createCallerFactory`
        if (ts.isPropertyAccessExpression(init) && ts.isIdentifier(init.expression) && tInstances.has(init.expression.text)) {
          const tName = init.expression.text;
          const prop = init.name.text;
          if (prop === "router") {
            routerFnToT.set(name, tName);
            tStatements.add(stmt);
            if (!exported) prunableBindings.add(name);
            continue;
          }
          if (prop === "mergeRouters") {
            mergeFnToT.set(name, tName);
            tStatements.add(stmt);
            if (!exported) prunableBindings.add(name);
            continue;
          }
          if (prop === "middleware") {
            middlewareFnToT.set(name, tName);
            tStatements.add(stmt);
            if (!exported) prunableBindings.add(name);
            continue;
          }
          if (prop === "createCallerFactory") {
            callerFactoryFnToT.set(name, tName);
            tStatements.add(stmt);
            if (!exported) prunableBindings.add(name);
            continue;
          }
        }

        // 4. `const mw = t.middleware(fn)`
        if (ts.isCallExpression(init)) {
          const tMw = isMethodOfT(init.expression, "middleware");
          if (tMw) {
            if (init.arguments.length !== 1) {
              throw new AlloyTrpcUnsupportedError("t.middleware() expects exactly 1 argument");
            }
            const fnExprSrc = sliceExprWithRewrites(
              init.arguments[0]!,
              source,
              sf,
              imports.trpcErrorNames,
              rewriteTrpcError ? trpcErrorRefName : null,
            );
            middlewareBindings.set(name, { tInstance: tMw, fnExprSrc });
            tStatements.add(stmt);
            if (!exported) prunableBindings.add(name);
            continue;
          }
        }

        // 5. `const procBuilder = t.procedure.use(...).input(...)`
        const builder = parseProcedureBuilder(init, rewriteTrpcError);
        if (builder) {
          procedureBuilders.set(name, builder);
          tStatements.add(stmt);
          if (!exported) prunableBindings.add(name);
          continue;
        }

        // 6. `const myProc = t.procedure.query(...)`
        const completed = parseCompletedProcedure(init, rewriteTrpcError);
        if (completed) {
          boundProcedures.set(name, completed);
          tStatements.add(stmt);
          if (!exported) prunableBindings.add(name);
          continue;
        }

        // 7. `const r = t.router(...)` or `t.mergeRouters(...)`
        const parsedRouter = parseRouterExpr(init, rewriteTrpcError);
        if (parsedRouter) {
          const tInfo = tInstances.get(parsedRouter.tInstance)!;
          const procedures = flattenRouterTree(parsedRouter.tree);
          const ir: TrpcRouterIR = {
            varName: name,
            isDev: tInfo.isDev,
            procedures,
          };
          routerBindings.set(name, {
            varName: name,
            tInstance: parsedRouter.tInstance,
            isDev: tInfo.isDev,
            tree: parsedRouter.tree,
            ir,
            declStmt: stmt,
            isTopLevel: true,
            isExported: exported,
          });
          tStatements.add(stmt);
          if (exported) {
            exportedRouterNames.add(name);
          } else {
            prunableBindings.add(name);
          }
          continue;
        }
      }
    }

    // Pass 2: Find all `fetchRequestHandler(...)` and `createCallerFactory(...)` consumers
    const consumers: CompiledTrpcConsumer[] = [];
    const compiledRouters = new Map<string, TrpcRouterIR>();

    const visitConsumers = (node: ts.Node): void => {
      if (ts.isCallExpression(node)) {
        // A. `fetchRequestHandler({ endpoint, req, router, createContext, ... })`
        if (isFetchRequestHandlerCall(node, imports)) {
          if (node.arguments.length !== 1) {
            throw new AlloyTrpcUnsupportedError("fetchRequestHandler() expects 1 options argument");
          }
          const arg = unwrapAsOrSatisfies(node.arguments[0]!);
          if (!ts.isObjectLiteralExpression(arg)) {
            throw new AlloyTrpcUnsupportedError("Dynamic fetchRequestHandler(opts) is not statically supported");
          }

          let routerExpr: ts.Expression | null = null;
          const keptProps: string[] = [];
          const supportedKeys = new Set([
            "endpoint",
            "req",
            "router",
            "createContext",
            "onError",
            "batching",
          ]);

          for (const prop of arg.properties) {
            if (ts.isSpreadAssignment(prop)) {
              throw new AlloyTrpcUnsupportedError("Spread options in fetchRequestHandler() are not statically supported");
            }
            if (!ts.isPropertyAssignment(prop) && !ts.isShorthandPropertyAssignment(prop)) {
              throw new AlloyTrpcUnsupportedError("Unsupported property in fetchRequestHandler() options");
            }
            const key = getPropertyKeyName(prop.name);
            if (!key || !supportedKeys.has(key)) {
              throw new AlloyTrpcUnsupportedError(
                `Unsupported fetchRequestHandler() option "${key ?? "<computed>"}"`,
              );
            }
            if (key === "router") {
              routerExpr = ts.isShorthandPropertyAssignment(prop) ? prop.name : prop.initializer;
            } else {
              keptProps.push(
                sliceExprWithRewrites(
                  prop,
                  source,
                  sf,
                  imports.trpcErrorNames,
                  rewriteTrpcError ? trpcErrorRefName : null,
                ),
              );
            }
          }

          if (!routerExpr) {
            throw new AlloyTrpcUnsupportedError("fetchRequestHandler() is missing router option");
          }
          const uRouter = unwrapAsOrSatisfies(routerExpr);
          let routerVarName: string;
          let routerIr: TrpcRouterIR;
          if (ts.isIdentifier(uRouter) && routerBindings.has(uRouter.text)) {
            const info = routerBindings.get(uRouter.text)!;
            routerVarName = info.varName;
            routerIr = info.ir;
          } else {
            const inlineParsed = parseRouterExpr(uRouter, rewriteTrpcError);
            if (!inlineParsed) {
              throw new AlloyTrpcUnsupportedError("Dynamic router in fetchRequestHandler() is not statically supported");
            }
            const tInfo = tInstances.get(inlineParsed.tInstance)!;
            routerVarName = `inline_${inlineRouterCounter++}`;
            routerIr = {
              varName: routerVarName,
              isDev: tInfo.isDev,
              procedures: flattenRouterTree(inlineParsed.tree),
            };
          }

          compiledRouters.set(routerVarName, routerIr);
          consumerCalls.add(node);
          consumers.push({
            kind: "fetch",
            callNode: node,
            routerVarName,
            routerIr,
            optsWithoutRouterSrc: `{ ${keptProps.join(", ")} }`,
          });
          return;
        }

        // B. `t.createCallerFactory(router)` or `createCallerFactory(router)`
        const tCaller = isMethodOfT(node.expression, "createCallerFactory");
        if (tCaller) {
          if (node.arguments.length !== 1) {
            throw new AlloyTrpcUnsupportedError("createCallerFactory() expects 1 router argument");
          }
          const uRouter = unwrapAsOrSatisfies(node.arguments[0]!);
          let routerVarName: string;
          let routerIr: TrpcRouterIR;
          if (ts.isIdentifier(uRouter) && routerBindings.has(uRouter.text)) {
            const info = routerBindings.get(uRouter.text)!;
            routerVarName = info.varName;
            routerIr = info.ir;
          } else {
            const inlineParsed = parseRouterExpr(uRouter, rewriteTrpcError);
            if (!inlineParsed) {
              throw new AlloyTrpcUnsupportedError("Dynamic router in createCallerFactory() is not statically supported");
            }
            const tInfo = tInstances.get(inlineParsed.tInstance)!;
            routerVarName = `inline_${inlineRouterCounter++}`;
            routerIr = {
              varName: routerVarName,
              isDev: tInfo.isDev,
              procedures: flattenRouterTree(inlineParsed.tree),
            };
          }

          compiledRouters.set(routerVarName, routerIr);
          consumerCalls.add(node);
          consumers.push({
            kind: "caller",
            callNode: node,
            routerVarName,
            routerIr,
          });
          return;
        }
      }
      ts.forEachChild(node, visitConsumers);
    };

    visitConsumers(sf);

    return {
      consumers,
      routers: compiledRouters,
      tStatements,
      consumerCalls,
      exportedRouterNames,
    };
  }

  let passRes: ReturnType<typeof analyzePass>;
  try {
    passRes = analyzePass(true);
  } catch (err) {
    if (err instanceof AlloyTrpcUnsupportedError) {
      unsupportedReasons.push(err.message);
      return {
        routers: new Map(),
        consumers: [],
        prunableBindings: new Set(),
        trpcErrorRefRanges: [],
        canStripTrpc: false,
        unsupportedReasons,
      };
    }
    throw err;
  }

  if (passRes.consumers.length === 0) {
    return {
      routers: new Map(),
      consumers: [],
      prunableBindings: new Set(),
      trpcErrorRefRanges: [],
      canStripTrpc: false,
      unsupportedReasons,
    };
  }

  // Pass 3: Escape analysis — verify no tracked tRPC binding (`t`, routers, procedures,
  // middlewares, `initTRPC`, `fetchRequestHandler`) escapes to an uncompiled runtime site.
  const trackedNames = new Set<string>([
    ...tInstances.keys(),
    ...routerFnToT.keys(),
    ...mergeFnToT.keys(),
    ...middlewareFnToT.keys(),
    ...callerFactoryFnToT.keys(),
    ...procedureBuilders.keys(),
    ...middlewareBindings.keys(),
    ...boundProcedures.keys(),
    ...routerBindings.keys(),
    ...imports.initTRPCNames,
    ...imports.fetchHandlerNames,
  ]);

  let hasEscape = passRes.exportedRouterNames.size > 0;
  for (const stmt of sf.statements) {
    if (passRes.tStatements.has(stmt) && isExportedStatement(stmt)) {
      hasEscape = true;
    }
  }

  if (!hasEscape) {
    const checkEscapes = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
      if (hasEscape) return;
      if (ts.isTypeNode(node)) return;
      if (ts.isImportDeclaration(node)) return;
      if (ts.isStatement(node) && passRes.tStatements.has(node)) return;
      if (ts.isCallExpression(node) && passRes.consumerCalls.has(node)) return;
      if (ts.isExportDeclaration(node) && node.exportClause && ts.isNamedExports(node.exportClause)) {
        for (const el of node.exportClause.elements) {
          if (!el.isTypeOnly) {
            const exportedLocal = (el.propertyName ?? el.name).text;
            if (trackedNames.has(exportedLocal)) {
              hasEscape = true;
              return;
            }
          }
        }
        return;
      }
      if (
        ts.isIdentifier(node) &&
        trackedNames.has(node.text) &&
        !shadowed.has(node.text) &&
        isValueIdentifierReference(node)
      ) {
        hasEscape = true;
        return;
      }
      const nextShadowed = extendShadowedScope(node, shadowed);
      ts.forEachChild(node, (child) => checkEscapes(child, nextShadowed));
    };
    checkEscapes(sf, new Set());
  }

  const canStripTrpc = !hasEscape;
  if (!canStripTrpc) {
    // Re-analyze without rewriting TRPCError so external/escaped native tRPC code
    // shares the native TRPCError class cleanly.
    passRes = analyzePass(false);
  }

  // Collect remaining non-shadowed TRPCError value references outside tStatements & consumerCalls
  // so helper functions throwing TRPCError also get rewritten when `canStripTrpc` is true.
  const trpcErrorRefRanges: Array<readonly [number, number]> = [];
  if (canStripTrpc && imports.trpcErrorNames.size > 0) {
    const collectErrRefs = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
      if (ts.isTypeNode(node)) return;
      if (ts.isImportDeclaration(node)) return;
      if (ts.isStatement(node) && passRes.tStatements.has(node)) return;
      if (ts.isCallExpression(node) && passRes.consumerCalls.has(node)) return;
      if (
        ts.isIdentifier(node) &&
        imports.trpcErrorNames.has(node.text) &&
        !shadowed.has(node.text) &&
        isValueIdentifierReference(node)
      ) {
        trpcErrorRefRanges.push([node.getStart(sf), node.getEnd()]);
        return;
      }
      const nextShadowed = extendShadowedScope(node, shadowed);
      ts.forEachChild(node, (child) => collectErrRefs(child, nextShadowed));
    };
    collectErrRefs(sf, new Set());
  }

  return {
    routers: passRes.routers,
    consumers: passRes.consumers,
    prunableBindings: canStripTrpc ? new Set(prunableBindings) : new Set(),
    trpcErrorRefRanges,
    canStripTrpc,
    unsupportedReasons,
  };
}
