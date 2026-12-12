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

interface FactorySubAppInfo {
  readonly entries: ReadonlyArray<RouteEntryIR>;
  readonly usedRuntime: ReadonlySet<keyof HonoRuntimeRefs>;
  readonly onErrorHandler?: { readonly rawFnSource: string; readonly stmtIdx?: number };
}

interface HonoModuleIndex {
  readonly blocksWithHono: Set<ts.Block>;
  readonly fnDeclsByName: Map<string, ts.FunctionLikeDeclaration>;
  readonly defaultExportedNames: Set<string>;
  readonly namedExportedNames: Set<string>;
  readonly getIdentRefs: (name: string) => ReadonlyArray<ts.Identifier>;
  readonly factorySubApps: Map<string, FactorySubAppInfo>;
}

function buildHonoModuleIndex(
  sf: ts.SourceFile,
  honoClassNames: ReadonlySet<string>,
): HonoModuleIndex {
  const blocksWithHono = new Set<ts.Block>();
  const fnDeclsByName = new Map<string, ts.FunctionLikeDeclaration>();
  const defaultExportedNames = new Set<string>();
  const namedExportedNames = new Set<string>();

  for (const stmt of sf.statements) {
    if (ts.isFunctionDeclaration(stmt) && stmt.name && stmt.body) {
      fnDeclsByName.set(stmt.name.text, stmt);
    } else if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        if (ts.isIdentifier(d.name) && d.initializer) {
          const u = unwrapParens(d.initializer);
          if (ts.isArrowFunction(u) || ts.isFunctionExpression(u)) {
            fnDeclsByName.set(d.name.text, u);
          }
        }
      }
    } else if (ts.isExportDeclaration(stmt) && !stmt.moduleSpecifier && stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
      for (const el of stmt.exportClause.elements) {
        const orig = (el.propertyName ?? el.name).text;
        if (el.name.text === "default") defaultExportedNames.add(orig);
        else namedExportedNames.add(orig);
      }
    }
  }

  const blockStack: ts.Block[] = [];
  const walkBlocks = (n: ts.Node): void => {
    if (ts.isTypeNode(n)) return;
    if (ts.isBlock(n)) {
      blockStack.push(n);
      ts.forEachChild(n, walkBlocks);
      blockStack.pop();
      return;
    }
    if (
      ts.isNewExpression(n) &&
      ts.isIdentifier(n.expression) &&
      honoClassNames.has(n.expression.text)
    ) {
      for (const blk of blockStack) blocksWithHono.add(blk);
    }
    ts.forEachChild(n, walkBlocks);
  };
  walkBlocks(sf);

  // Build identifier-reference index lazily ONCE only if `canSafelyReturnHonoApp` is ever invoked
  let cachedRefs: Map<string, ts.Identifier[]> | null = null;
  const getIdentRefs = (name: string): ReadonlyArray<ts.Identifier> => {
    if (!cachedRefs) {
      cachedRefs = new Map();
      const scanRefs = (n: ts.Node): void => {
        if (ts.isTypeNode(n)) return;
        if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
          let arr = cachedRefs!.get(n.text);
          if (!arr) {
            arr = [];
            cachedRefs!.set(n.text, arr);
          }
          arr.push(n);
        }
        ts.forEachChild(n, scanRefs);
      };
      scanRefs(sf);
    }
    return cachedRefs.get(name) ?? [];
  };

  return {
    blocksWithHono,
    fnDeclsByName,
    defaultExportedNames,
    namedExportedNames,
    getIdentRefs,
    factorySubApps: new Map(),
  };
}

const SAFE_WORKER_HANDLER_IN_PROPS = new Set(["fetch", "request", "scheduled", "queue", "tail", "email", "trace"]);

/**
 * Verify that parameter `argIdx` of an in-file wrapper function `fn` ONLY accesses
 * Worker ExportedHandler `{ fetch }` properties (never Hono-internal `.routes`/`.route`/`.get`).
 */
function isFunctionParamFetchOnly(
  fn: ts.FunctionLikeDeclaration,
  argIdx: number,
  allowProxyInDefaultExport: boolean,
): boolean {
  if (argIdx < 0 || argIdx >= fn.parameters.length) return false;
  const param = fn.parameters[argIdx]!;
  if (param.dotDotDotToken || !ts.isIdentifier(param.name) || !fn.body) return false;
  const pName = param.name.text;
  let safe = true;
  let sawRef = false;

  const scan = (n: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (!safe || ts.isTypeNode(n)) return;
    if (ts.isIdentifier(n) && n.text === pName && !shadowed.has(pName) && isValueIdentifierReference(n)) {
      sawRef = true;
      const p = n.parent;
      if (
        ts.isPropertyAccessExpression(p) &&
        p.expression === n &&
        (p.name.text === "fetch" || p.name.text === "request")
      ) {
        return;
      }
      if (ts.isTypeOfExpression(p) || (ts.isPrefixUnaryExpression(p) && p.operator === ts.SyntaxKind.ExclamationToken)) {
        return;
      }
      if (ts.isBinaryExpression(p)) {
        const op = p.operatorToken.kind;
        if (
          op === ts.SyntaxKind.InKeyword &&
          p.right === n &&
          ts.isStringLiteral(p.left) &&
          SAFE_WORKER_HANDLER_IN_PROPS.has(p.left.text)
        ) {
          return;
        }
        if (
          op === ts.SyntaxKind.EqualsEqualsEqualsToken ||
          op === ts.SyntaxKind.ExclamationEqualsEqualsToken ||
          op === ts.SyntaxKind.EqualsEqualsToken ||
          op === ts.SyntaxKind.ExclamationEqualsToken ||
          (op === ts.SyntaxKind.AmpersandAmpersandToken && p.left === n)
        ) {
          return;
        }
      }
      if ((ts.isIfStatement(p) && p.expression === n) || (ts.isConditionalExpression(p) && p.condition === n)) {
        return;
      }
      if (ts.isSpreadAssignment(p) && p.expression === n) {
        return;
      }
      // Proxy-based Cloudflare Worker entrypoint wrappers (e.g. `@sentry/cloudflare`'s `withSentry`,
      // even after minification!) when the call itself is directly the module's default export:
      if (
        allowProxyInDefaultExport &&
        ts.isNewExpression(p) &&
        ts.isIdentifier(p.expression) &&
        p.expression.text === "Proxy" &&
        p.arguments?.[0] === n
      ) {
        return;
      }
      safe = false;
      return;
    }
    const nextShadow = extendShadowedScope(n, shadowed);
    ts.forEachChild(n, (c) => scan(c, nextShadow));
  };
  scan(fn.body, new Set());
  return safe && sawRef;
}

/**
 * Recognize `{ fetch }`-only Cloudflare Worker entrypoint wrappers around `app`, e.g.:
 *   - `export default withSentry(opts, app)` / `var entry_default = withSentry(opts, app); export { entry_default as default }`
 *   - `export default instrument(app, opts)`
 *   - Any in-file / bundled wrapper function whose parameter at `argIdx` is verified `{ fetch }`-only!
 */
function isSafeFetchWrapperArg(
  ident: ts.Identifier,
  idx: HonoModuleIndex,
): boolean {
  let cur: ts.Node = ident;
  while (cur.parent && ts.isParenthesizedExpression(cur.parent)) cur = cur.parent;
  const call = cur.parent;
  if (!call || !ts.isCallExpression(call)) return false;
  const argIdx = call.arguments.indexOf(cur as ts.Expression);
  if (argIdx < 0) return false;

  let callee = unwrapParens(call.expression);
  if (ts.isBinaryExpression(callee) && callee.operatorToken.kind === ts.SyntaxKind.CommaToken) {
    callee = unwrapParens(callee.right);
  }
  let calleeIdent: string | null = null;
  let calleeMethod: string | null = null;
  if (ts.isIdentifier(callee)) {
    calleeIdent = callee.text;
    calleeMethod = callee.text;
  } else if (ts.isPropertyAccessExpression(callee)) {
    calleeMethod = callee.name.text;
  }
  if (!calleeMethod) return false;

  let cp: ts.Node = call;
  while (cp.parent && ts.isParenthesizedExpression(cp.parent)) cp = cp.parent;
  const p = cp.parent;
  const inEntrypointPos = Boolean(
    (p && ts.isExportAssignment(p) && !p.isExportEquals && p.expression === cp) ||
    (p &&
      ts.isVariableDeclaration(p) &&
      p.initializer === cp &&
      ts.isIdentifier(p.name) &&
      idx.defaultExportedNames.has(p.name.text)) ||
    (p && ts.isReturnStatement(p) && p.expression === cp),
  );

  // 1. Interprocedural body verification (works even when minified, including Proxy-based wrappers!)
  if (calleeIdent) {
    const fnDecl = idx.fnDeclsByName.get(calleeIdent);
    if (fnDecl && isFunctionParamFetchOnly(fnDecl, argIdx, inEntrypointPos)) {
      return true;
    }
  }

  // 2. Known external Cloudflare Worker `{ fetch }` wrappers in entrypoint/factory-return position
  //    (supports both direct `withSentry(opts, app)` and namespace `Sentry.withSentry(opts, app)`!)
  const isKnownWrapper =
    (/^withSentry(?:_\d+)?$/.test(calleeMethod) && argIdx === 1) ||
    (/^instrument(?:_\d+)?$/.test(calleeMethod) && argIdx === 0);
  if (isKnownWrapper && inEntrypointPos) {
    return true;
  }
  return false;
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
  const modIdx = buildHonoModuleIndex(sf, imports.honoClassNames);

  // Pass 0: Collect zero-parameter, zero-extra-local-var factory sub-router functions in
  // bottom-up fixpoint:
  //   1. `function f() { return new Hono()...; }`
  //   2. `const f = () => new Hono()...;`
  //   3. `function f() { const s = new Hono(); ... return s; }`
  // Supports nested `.route("/", createChild())`, `.onError(errFn)`, and multi-mount `const sub = createSub();`.
  let factoryChanged = true;
  while (factoryChanged) {
    factoryChanged = false;
    for (const [fnName, fn] of modIdx.fnDeclsByName) {
      if (modIdx.factorySubApps.has(fnName)) continue;
      if (fn.parameters.length !== 0 || fn.asteriskToken || !fn.body) continue;

      // Case 1 & 2: Expression-body arrow `() => new Hono()...` OR single-statement `{ return new Hono()...; }`
      let directExpr: ts.Expression | null = null;
      if (!ts.isBlock(fn.body)) {
        directExpr = fn.body;
      } else if (
        modIdx.blocksWithHono.has(fn.body) &&
        fn.body.statements.length === 1 &&
        ts.isReturnStatement(fn.body.statements[0]!) &&
        fn.body.statements[0]!.expression
      ) {
        directExpr = fn.body.statements[0]!.expression;
      }

      if (directExpr) {
        const analyzed = analyzeScopeStatements(
          sf.statements,
          false,
          false,
          sf,
          source,
          imports,
          rt,
          () => appCounter++,
          modIdx,
          undefined,
          true,
          directExpr,
        );
        const retApp = analyzed[0];
        if (!retApp || retApp.ir.notFoundHandler) continue;
        modIdx.factorySubApps.set(fnName, {
          entries: retApp.ir.entries,
          usedRuntime: new Set(retApp.usedRuntime),
          ...(retApp.ir.onErrorHandler ? { onErrorHandler: retApp.ir.onErrorHandler } : {}),
        });
        factoryChanged = true;
        continue;
      }

      // Case 3: Multi-statement block `function f() { const s = new Hono(); ... return s; }`
      if (!ts.isBlock(fn.body) || !modIdx.blocksWithHono.has(fn.body)) continue;
      const bodyStmts = fn.body.statements;
      if (bodyStmts.length < 2) continue;
      const lastStmt = bodyStmts[bodyStmts.length - 1]!;
      if (!ts.isReturnStatement(lastStmt) || !lastStmt.expression) continue;
      const retId = unwrapParens(lastStmt.expression);
      if (!ts.isIdentifier(retId)) continue;

      const analyzed = analyzeScopeStatements(
        bodyStmts,
        false,
        false,
        sf,
        source,
        imports,
        rt,
        () => appCounter++,
        modIdx,
        fn.body,
        true,
      );
      const retApp = analyzed.find((a) => a.ir.varName === retId.text);
      if (!retApp || retApp.ir.notFoundHandler) continue;
      // Ensure ZERO extra statements (e.g. local state/closures) exist inside the factory body!
      const coveredStmts = new Set<ts.Statement>([lastStmt]);
      for (const a of analyzed) {
        coveredStmts.add(a.declStmt);
        for (const rs of a.registrationStmts) coveredStmts.add(rs);
      }
      if (!bodyStmts.every((s) => coveredStmts.has(s))) continue;

      modIdx.factorySubApps.set(fnName, {
        entries: retApp.ir.entries,
        usedRuntime: new Set(retApp.usedRuntime),
        ...(retApp.ir.onErrorHandler ? { onErrorHandler: retApp.ir.onErrorHandler } : {}),
      });
      factoryChanged = true;
    }
  }

  const analyzeStmtList = (
    stmts: ts.NodeArray<ts.Statement>,
    isTopLevel: boolean,
    inExportedFn: boolean,
    enclosingBlock?: ts.Block,
  ): void => {
    const localApps = analyzeScopeStatements(
      stmts,
      isTopLevel,
      inExportedFn,
      sf,
      source,
      imports,
      rt,
      () => appCounter++,
      modIdx,
      enclosingBlock,
      false,
    );
    for (const a of localApps) results.push(a);

    const visitBlocks = (n: ts.Node, expFn: boolean): void => {
      if (ts.isBlock(n)) {
        // Fast skip: ignore all blocks (99%+ of large bundles!) that contain zero `new Hono()` calls!
        if (!modIdx.blocksWithHono.has(n)) return;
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
 * is provably ONLY consumed via `.fetch` / `.request` across `sf` (O(uses) via `modIdx`!).
 */
function canSafelyReturnHonoApp(
  enclosingBlock: ts.Block | undefined,
  inExportedFn: boolean,
  modIdx: HonoModuleIndex,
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
  if (modIdx.namedExportedNames.has(fnName) || modIdx.defaultExportedNames.has(fnName)) return false;

  const isVarFetchOnly = (varId: ts.Identifier): boolean => {
    const varName = varId.text;
    if (modIdx.namedExportedNames.has(varName)) return false;
    const refs = modIdx.getIdentRefs(varName);
    for (const n of refs) {
      if (n === varId) continue;
      const p = n.parent;
      if (
        ts.isPropertyAccessExpression(p) &&
        p.expression === n &&
        (p.name.text === "fetch" || p.name.text === "request")
      ) {
        continue;
      }
      if (ts.isExportAssignment(p) && !p.isExportEquals && p.expression === n) {
        continue;
      }
      if (isSafeFetchWrapperArg(n, modIdx)) {
        continue;
      }
      return false;
    }
    return true;
  };

  const fnRefs = modIdx.getIdentRefs(fnName);
  for (const n of fnRefs) {
    if (n === fnDeclId) continue;
    const p = n.parent;
    if (!ts.isCallExpression(p) || p.expression !== n) return false;
    const cp = p.parent;
    if (
      ts.isPropertyAccessExpression(cp) &&
      cp.expression === p &&
      (cp.name.text === "fetch" || cp.name.text === "request")
    ) {
      continue;
    }
    if (ts.isVariableDeclaration(cp) && cp.initializer === p && ts.isIdentifier(cp.name)) {
      if (!isVarFetchOnly(cp.name)) return false;
      continue;
    }
    return false;
  }
  return true;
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
  modIdx: HonoModuleIndex,
  enclosingBlock?: ts.Block,
  factorySubAppProbe = false,
  directReturnExpr?: ts.Expression,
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
      isFactoryAlias: boolean;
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

    // app.route("/prefix", subApp) OR app.route("/prefix", createSubApp()) -> inline subApp entries with prefix!
    if (method === "route" && args.length === 2) {
      const pfx = getStringLiteral(args[0]);
      const subArg = unwrapParens(args[1]!);
      if (pfx === null) {
        app.unsupportedReason = "Hono .route() requires static prefix";
        return;
      }
      const fullPrefix = joinHonoPaths(app.basePath, pfx);
      const mountSubEntries = (
        entries: ReadonlyArray<RouteEntryIR>,
        usedRt: ReadonlySet<keyof HonoRuntimeRefs>,
        subOnError: { readonly rawFnSource: string } | undefined,
      ): void => {
        if (subOnError) app.usedRuntime.add("wrapSubErr");
        for (const e of entries) {
          const joined = parseHonoPath(joinHonoPaths(fullPrefix, e.path.raw));
          const wrappedHandlers: CompiledHandlerIR[] = subOnError
            ? e.handlers.map((h) => {
                const { scalarBodyJs: _sb, ...rest } = h;
                return {
                  ...rest,
                  rawFnSource: `${rt.wrapSubErr}(${subOnError.rawFnSource}, ${h.rawFnSource})`,
                  needsFullCtx: true,
                };
              })
            : [...e.handlers];
          app.entries.push({ ...e, path: joined, handlers: wrappedHandlers, stmtIdx });
        }
        for (const r of usedRt) app.usedRuntime.add(r);
      };

      // Case A: direct call to pure zero-arg factory sub-router `app.route("/v1", createSubApp())`
      if (ts.isCallExpression(subArg) && subArg.arguments.length === 0 && ts.isIdentifier(subArg.expression)) {
        const fac = modIdx.factorySubApps.get(subArg.expression.text);
        if (fac) {
          mountSubEntries(fac.entries, fac.usedRuntime, fac.onErrorHandler);
          return;
        }
      }

      // Case B: local subApp variable (`const sub = new Hono()` or `const sub = createSubApp()` — supports multi-mount!)
      if (!ts.isIdentifier(subArg)) {
        app.unsupportedReason = "Hono .route() requires static prefix and local subApp identifier or pure factory call";
        return;
      }
      const sub = apps.get(subArg.text);
      if (!sub || sub.unsupportedReason || sub.notFoundHandler) {
        app.unsupportedReason = `Sub-app ${subArg.text} requires native Hono routing`;
        return;
      }
      mountSubEntries(sub.entries, sub.usedRuntime, sub.onErrorHandler);
      sub.mountedIntoParent = true;
      return;
    }

    app.unsupportedReason = `Unsupported Hono method .${method}()`;
  };

  // Direct expression-body / single-return factory probe: `() => new Hono()...` / `{ return new Hono()...; }`
  if (directReturnExpr) {
    const chain = unwrapHonoChain(directReturnExpr, imports.honoClassNames);
    if (!chain) return [];
    const optsArgs = chain.newExpr.arguments;
    if (optsArgs && optsArgs.length > 0) return [];
    const appState: {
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
      isFactoryAlias: boolean;
      escaped: boolean;
      unsupportedReason?: string | undefined;
    } = {
      varName: "__ak_direct",
      basePath: "",
      declStmt: sf.statements[0] as ts.VariableStatement,
      declInit: directReturnExpr,
      entries: [],
      registrationStmts: [],
      usedRuntime: new Set<keyof HonoRuntimeRefs>(),
      mountedIntoParent: false,
      isFactoryAlias: false,
      escaped: false,
      unsupportedReason: undefined,
    };
    const chainedPathRef = { current: null as string | null };
    try {
      for (const c of chain.calls) {
        applyCall(appState, c, chainedPathRef, -1);
        if (appState.unsupportedReason) return [];
      }
    } catch {
      return [];
    }
    if (appState.unsupportedReason) return [];
    return [
      {
        id: `__ak_d${nextId()}`,
        isTopLevel: false,
        ir: {
          varName: appState.varName,
          entries: appState.entries,
          ...(appState.notFoundHandler ? { notFoundHandler: appState.notFoundHandler } : {}),
          ...(appState.onErrorHandler ? { onErrorHandler: appState.onErrorHandler } : {}),
        },
        declStmt: appState.declStmt,
        declInit: appState.declInit,
        registrationStmts: [],
        usedRuntime: appState.usedRuntime,
        isSubAppOnly: true,
      },
    ];
  }

  // Pass 1: collect `const app = new Hono()...`, `const sub = createSubApp()`, and `app.get(...)` statements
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
            isFactoryAlias: false,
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

        // Pure zero-arg factory sub-router binding: `const sub = createSubApp();` (enables multi-mount!)
        const uInit = unwrapParens(decl.initializer);
        if (ts.isCallExpression(uInit) && uInit.arguments.length === 0 && ts.isIdentifier(uInit.expression)) {
          const fac = modIdx.factorySubApps.get(uInit.expression.text);
          if (fac) {
            apps.set(decl.name.text, {
              varName: decl.name.text,
              basePath: "",
              declStmt: stmt,
              declInit: decl.initializer,
              entries: [...fac.entries],
              registrationStmts: [],
              usedRuntime: new Set(fac.usedRuntime),
              ...(fac.onErrorHandler ? { onErrorHandler: fac.onErrorHandler } : {}),
              mountedIntoParent: false,
              isFactoryAlias: true,
              escaped: false,
              unsupportedReason: undefined,
            });
            continue;
          }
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
      // Only allow `return app;` during Pass 0 factory-sub-app probing OR when every call site of
      // the enclosing factory exclusively uses `.fetch`/`.request`!
      if (
        !isTopLevel &&
        ts.isReturnStatement(stmt) &&
        stmt.expression &&
        ts.isIdentifier(unwrapParens(stmt.expression)) &&
        (factorySubAppProbe || canSafelyReturnHonoApp(enclosingBlock, inExportedFn, modIdx))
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
            if (isSafeFetchWrapperArg(n, modIdx)) {
              return;
            }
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
    // Never emit a factory alias (`const sub = createSubApp()`) standalone; only emit it
    // with `isSubAppOnly: true` once mounted into a compiled parent so `compile-hono` erases
    // the now-dead `createSubApp()` call cleanly!
    if (app.isFactoryAlias && !app.mountedIntoParent) continue;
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
