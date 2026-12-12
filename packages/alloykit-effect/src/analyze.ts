/**
 * TypeScript AST analyzer for EffectTS (v4 & v3).
 *
 * Extracts EffectIR, LayerIR DAGs, Service definitions, compiled service methods,
 * reusable Effect functions/thunks, Match expressions, and build-time Schema v4 ASTs.
 *
 * Soundness invariant: ANY construct that requires Fiber semantics (fork, interrupt,
 * Schedule, Queue, Ref, Scope, dynamic provide, unknown service method, dynamic
 * Effect value) throws `AlloyEffectUnsupportedError`, so auto-mode cleanly falls back
 * to the native `effect` library without ever miscompiling.
 */

import ts from "typescript";
import {
  collectBindingNames,
  collectImportBindings,
  evaluateExpressionSlice,
  extendShadowedScope,
  type ImportBinding,
} from "@alloykit/core";
import {
  AlloyEffectUnsupportedError,
  PURE_CAPS,
  layerProvidedTags,
  mergeCaps,
  removeServices,
  type EffectCaps,
  type EffectIR,
  type GenStep,
  type LayerIR,
  type MatchCaseIR,
  type MatchIR,
} from "./ir.js";
import { compileEffectV4Schema, type CompiledSchemaHelpers } from "./schema-v4.js";

export type EffectNamespace =
  | "Effect"
  | "Layer"
  | "Context"
  | "Data"
  | "Match"
  | "Schema"
  | "Exit"
  | "Cause"
  | "ManagedRuntime"
  | "pipe";

export interface EffectImportMap {
  /** local identifier -> canonical Effect namespace or `pipe` */
  readonly bindings: Map<string, EffectNamespace>;
  /** Local identifiers bound to ambient fiber/runtime namespaces (Fiber, Clock, Scheduler, etc.) */
  readonly fiberAmbientBindings: Set<string>;
  /** True if the module imports Equal or Hash (structural equality on TaggedError/Exit). */
  readonly usesStructuralEqual: boolean;
  readonly hasEffectImports: boolean;
}

const FIBER_AMBIENT_EXPORTS = new Set<string>([
  "Fiber",
  "Scheduler",
  "Supervisor",
  "Clock",
  "Random",
  "Tracer",
  "Logger",
  "References",
  "TestClock",
]);

const SUBPATH_TO_NS: Record<string, EffectNamespace> = {
  "effect/Effect": "Effect",
  "effect/Layer": "Layer",
  "effect/Context": "Context",
  "effect/ServiceMap": "Context",
  "effect/Data": "Data",
  "effect/Match": "Match",
  "effect/Schema": "Schema",
  "effect/Exit": "Exit",
  "effect/Cause": "Cause",
  "effect/ManagedRuntime": "ManagedRuntime",
};

const NAMED_TO_NS: Record<string, EffectNamespace> = {
  Effect: "Effect",
  Layer: "Layer",
  Context: "Context",
  ServiceMap: "Context",
  Data: "Data",
  Match: "Match",
  Schema: "Schema",
  Exit: "Exit",
  Cause: "Cause",
  ManagedRuntime: "ManagedRuntime",
  pipe: "pipe",
};

export function collectEffectImports(sf: ts.SourceFile): EffectImportMap {
  const raw = collectImportBindings(sf);
  const bindings = new Map<string, EffectNamespace>();
  const fiberAmbientBindings = new Set<string>();
  let usesStructuralEqual = false;
  let hasEffectImports = false;

  for (const [localName, b] of raw.entries()) {
    if (b.moduleSpecifier === "effect" || b.moduleSpecifier === "effect/testing") {
      hasEffectImports = true;
      const mapped = NAMED_TO_NS[b.importedName];
      if (mapped) bindings.set(localName, mapped);
      if (FIBER_AMBIENT_EXPORTS.has(b.importedName)) fiberAmbientBindings.add(localName);
      if (b.importedName === "Equal" || b.importedName === "Hash") usesStructuralEqual = true;
    } else if (b.moduleSpecifier === "effect/Function") {
      hasEffectImports = true;
      if (b.importedName === "pipe") bindings.set(localName, "pipe");
    } else if (b.moduleSpecifier in SUBPATH_TO_NS) {
      hasEffectImports = true;
      if (b.importedName === "*" || b.importedName === "default") {
        bindings.set(localName, SUBPATH_TO_NS[b.moduleSpecifier]!);
      }
    } else if (b.moduleSpecifier.startsWith("effect/")) {
      hasEffectImports = true;
      const sub = b.moduleSpecifier.slice("effect/".length);
      if (FIBER_AMBIENT_EXPORTS.has(sub)) fiberAmbientBindings.add(localName);
      if (sub === "Equal" || sub === "Hash") usesStructuralEqual = true;
    }
  }

  return { bindings, fiberAmbientBindings, usesStructuralEqual, hasEffectImports };
}

export interface CompiledServiceMethodInfo {
  readonly params: ReadonlyArray<string>;
  readonly bodyIr: EffectIR;
  readonly caps: EffectCaps;
}

export interface CompiledHelperDecl {
  readonly name: string;
  readonly compiledName: string;
  readonly params: ReadonlyArray<string>;
  readonly bodyIr: EffectIR;
  readonly isThunk: boolean; // true for `const p = Effect.gen(...)`, false for `const f = (x) => Effect.gen(...)`
  readonly stmt: ts.Statement;
}

export interface ModuleAnalysisContext {
  readonly sf: ts.SourceFile;
  readonly source: string;
  readonly filePath: string;
  readonly imports: EffectImportMap;
  readonly schemaHelpers: CompiledSchemaHelpers;
  readonly nodePaths?: ReadonlyArray<string>;
  /** Service class ident -> canonical service tag string */
  readonly services: Map<string, string>;
  /** Service tag -> method name -> compiled method info (from Layer.succeed/sync/effect) */
  readonly serviceMethods: Map<string, Map<string, CompiledServiceMethodInfo>>;
  /** Module-level Layer const ident -> LayerIR */
  readonly layers: Map<string, LayerIR>;
  /** Module-level compiled Effect helpers / thunks */
  readonly helpers: Map<string, CompiledHelperDecl>;
  /** Module-level pure bindings safe to prune if unreferenced after compilation */
  readonly prunableBindings: Set<string>;
  /** Counters for unique layer IDs */
  layerIdCounter: number;
}

function exprText(ctx: ModuleAnalysisContext, node: ts.Node): string {
  return ctx.source.slice(node.getStart(ctx.sf), node.getEnd());
}

function unwrapParens(node: ts.Expression): ts.Expression {
  let cur = node;
  while (ts.isParenthesizedExpression(cur) || ts.isAsExpression(cur) || ts.isSatisfiesExpression(cur)) {
    cur = cur.expression;
  }
  return cur;
}

/** Check if `node` is `<Ns>.<member>` where `Ns` resolves to `expectedNs` and is not shadowed. */
export function isNsMember(
  node: ts.Expression,
  expectedNs: EffectNamespace,
  expectedMember: string,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
): boolean {
  const u = unwrapParens(node);
  if (!ts.isPropertyAccessExpression(u)) return false;
  if (u.name.text !== expectedMember) return false;
  const obj = unwrapParens(u.expression);
  if (!ts.isIdentifier(obj)) return false;
  if (shadowed.has(obj.text)) return false;
  return ctx.imports.bindings.get(obj.text) === expectedNs;
}

/** If `node` is `<Ns>.<member>`, return `member`, else null. */
function getNsMember(
  node: ts.Expression,
  expectedNs: EffectNamespace,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
): string | null {
  const u = unwrapParens(node);
  if (!ts.isPropertyAccessExpression(u)) return null;
  const obj = unwrapParens(u.expression);
  if (!ts.isIdentifier(obj) || shadowed.has(obj.text)) return null;
  if (ctx.imports.bindings.get(obj.text) !== expectedNs) return null;
  return u.name.text;
}

function isPipeIdent(node: ts.Expression, ctx: ModuleAnalysisContext, shadowed: ReadonlySet<string>): boolean {
  const u = unwrapParens(node);
  return ts.isIdentifier(u) && !shadowed.has(u.text) && ctx.imports.bindings.get(u.text) === "pipe";
}

function getStringLit(node: ts.Expression | undefined): string | null {
  if (!node) return null;
  const u = unwrapParens(node);
  if (ts.isStringLiteral(u) || ts.isNoSubstitutionTemplateLiteral(u)) return u.text;
  return null;
}

/** Detect `class MySvc extends Context.Service<...>()("MySvc") {}` or `Context.Tag("MySvc")<...>()`. */
export function matchServiceClass(
  stmt: ts.ClassDeclaration,
  ctx: ModuleAnalysisContext,
): { readonly className: string; readonly tag: string } | null {
  if (!stmt.name || !stmt.heritageClauses) return null;
  for (const clause of stmt.heritageClauses) {
    if (clause.token !== ts.SyntaxKind.ExtendsKeyword) continue;
    for (const t of clause.types) {
      const expr = unwrapParens(t.expression);
      // v4: Context.Service<Self, Shape>()("TagName")
      if (ts.isCallExpression(expr) && ts.isCallExpression(expr.expression)) {
        const inner = expr.expression;
        if (isNsMember(inner.expression, "Context", "Service", ctx, new Set())) {
          const tag = getStringLit(expr.arguments[0]) ?? stmt.name.text;
          return { className: stmt.name.text, tag };
        }
        // v3: Context.Tag("TagName")<Self, Shape>()
        if (isNsMember(inner.expression, "Context", "Tag", ctx, new Set())) {
          const tag = getStringLit(inner.arguments[0]) ?? stmt.name.text;
          return { className: stmt.name.text, tag };
        }
      }
      // Also handle Context.Service("TagName") direct form
      if (ts.isCallExpression(expr) && isNsMember(expr.expression, "Context", "Service", ctx, new Set())) {
        const tag = getStringLit(expr.arguments[0]) ?? stmt.name.text;
        return { className: stmt.name.text, tag };
      }
    }
  }
  return null;
}

/** Detect `class MyErr extends Data.TaggedError("MyErr")<...> {}` and return the heritage span + tag. */
export function matchTaggedErrorClass(
  stmt: ts.ClassDeclaration,
  ctx: ModuleAnalysisContext,
): { readonly className: string; readonly tag: string; readonly heritageNode: ts.ExpressionWithTypeArguments } | null {
  if (!stmt.name || !stmt.heritageClauses) return null;
  for (const clause of stmt.heritageClauses) {
    if (clause.token !== ts.SyntaxKind.ExtendsKeyword) continue;
    for (const t of clause.types) {
      const expr = unwrapParens(t.expression);
      if (ts.isCallExpression(expr) && isNsMember(expr.expression, "Data", "TaggedError", ctx, new Set())) {
        const tag = getStringLit(expr.arguments[0]);
        if (tag !== null) {
          return { className: stmt.name.text, tag, heritageNode: t };
        }
      }
    }
  }
  return null;
}

/** Extract single-parameter callback `(p) => body` into param name + body expression/block. */
function extractCallback(
  node: ts.Expression,
  ctx: ModuleAnalysisContext,
): { readonly param: string | null; readonly body: ts.ConciseBody; readonly fnNode: ts.ArrowFunction | ts.FunctionExpression } | null {
  const u = unwrapParens(node);
  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) return null;
  if (u.asteriskToken || u.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return null;
  if (u.parameters.length > 1) return null;
  const p = u.parameters[0];
  const param = p ? exprText(ctx, p.name) : null;
  return { param, body: u.body, fnNode: u };
}

function extractMultiCallback(
  node: ts.Expression,
  ctx: ModuleAnalysisContext,
  maxParams: number,
): { readonly params: ReadonlyArray<string | null>; readonly body: ts.ConciseBody; readonly fnNode: ts.ArrowFunction | ts.FunctionExpression } | null {
  const u = unwrapParens(node);
  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) return null;
  if (u.asteriskToken || u.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return null;
  if (u.parameters.length > maxParams) return null;
  const params = u.parameters.map((p) => exprText(ctx, p.name));
  return { params, body: u.body, fnNode: u };
}

function extractCallbackExprBody(
  cb: { readonly body: ts.ConciseBody },
): ts.Expression | null {
  if (!ts.isBlock(cb.body)) return cb.body;
  if (cb.body.statements.length === 1 && ts.isReturnStatement(cb.body.statements[0]!) && cb.body.statements[0]!.expression) {
    return cb.body.statements[0]!.expression;
  }
  return null;
}

/** Parse a Match chain: `Match.value(x).pipe(Match.tag(...), Match.tags(...), Match.orElse(...), Match.exhaustive)`. */
export function tryAnalyzeMatchExpr(
  node: ts.Expression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
): MatchIR | null {
  const u = unwrapParens(node);
  if (!ts.isCallExpression(u)) return null;

  let valueNode: ts.Expression | null = null;
  let pipeArgs: ReadonlyArray<ts.Expression> = [];

  // Form 1: Match.value(x).pipe(...)
  if (
    ts.isPropertyAccessExpression(u.expression) &&
    u.expression.name.text === "pipe" &&
    ts.isCallExpression(unwrapParens(u.expression.expression))
  ) {
    const baseCall = unwrapParens(u.expression.expression) as ts.CallExpression;
    if (isNsMember(baseCall.expression, "Match", "value", ctx, shadowed) && baseCall.arguments.length === 1) {
      valueNode = baseCall.arguments[0]!;
      pipeArgs = u.arguments;
    }
  }
  // Form 2: pipe(Match.value(x), ...)
  else if (isPipeIdent(u.expression, ctx, shadowed) && u.arguments.length >= 2) {
    const first = unwrapParens(u.arguments[0]!);
    if (
      ts.isCallExpression(first) &&
      isNsMember(first.expression, "Match", "value", ctx, shadowed) &&
      first.arguments.length === 1
    ) {
      valueNode = first.arguments[0]!;
      pipeArgs = u.arguments.slice(1);
    }
  }

  if (!valueNode) return null;

  const cases: MatchCaseIR[] = [];
  let defaultCase: { readonly param: string | null; readonly bodyExpr: string } | null = null;
  let closed = false;

  for (const arg of pipeArgs) {
    const a = unwrapParens(arg);
    if (isNsMember(a, "Match", "exhaustive", ctx, shadowed)) {
      closed = true;
      continue;
    }
    if (!ts.isCallExpression(a)) return null;
    const member = getNsMember(a.expression, "Match", ctx, shadowed);
    if (member === "tag" && a.arguments.length === 2) {
      const tag = getStringLit(a.arguments[0]);
      const cb = extractCallback(a.arguments[1]!, ctx);
      if (tag === null || !cb) return null;
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) return null;
      cases.push({ tag, param: cb.param, bodyExpr: exprText(ctx, bodyExpr) });
    } else if (member === "tags" && a.arguments.length === 1) {
      const obj = unwrapParens(a.arguments[0]!);
      if (!ts.isObjectLiteralExpression(obj)) return null;
      for (const prop of obj.properties) {
        if (!ts.isPropertyAssignment(prop)) return null;
        const tag = ts.isIdentifier(prop.name)
          ? prop.name.text
          : ts.isStringLiteral(prop.name)
            ? prop.name.text
            : null;
        if (tag === null) return null;
        const cb = extractCallback(prop.initializer, ctx);
        if (!cb) return null;
        const bodyExpr = extractCallbackExprBody(cb);
        if (!bodyExpr) return null;
        cases.push({ tag, param: cb.param, bodyExpr: exprText(ctx, bodyExpr) });
      }
    } else if (member === "orElse" && a.arguments.length === 1) {
      const cb = extractCallback(a.arguments[0]!, ctx);
      if (!cb) return null;
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) return null;
      defaultCase = { param: cb.param, bodyExpr: exprText(ctx, bodyExpr) };
      closed = true;
    } else {
      return null;
    }
  }

  if (!closed || cases.length === 0) return null;
  return {
    valueExpr: exprText(ctx, valueNode),
    cases,
    defaultCase,
  };
}

/**
 * Analyze a `Layer.*` expression into a LayerIR DAG.
 * Also extracts Effect-returning service methods on `Layer.succeed` / `Layer.sync` / `Layer.effect`.
 */
export async function analyzeLayerExpr(
  node: ts.Expression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  emitEffectBodyFn: (ir: EffectIR, envVar: string) => string,
  localServiceVars: ReadonlyMap<string, string> = new Map(),
  namedId?: string,
): Promise<LayerIR> {
  const u = unwrapParens(node);

  // Layer.empty static constant
  if (isNsMember(u, "Layer", "empty", ctx, shadowed)) {
    return { kind: "LayerEmpty", id: namedId ?? `L${ctx.layerIdCounter++}`, caps: PURE_CAPS };
  }

  // Reference to a previously analyzed module-level Layer const (preserves DAG identity for diamond memoization!)
  if (ts.isIdentifier(u) && !shadowed.has(u.text)) {
    const existing = ctx.layers.get(u.text);
    if (existing) return existing;
    throw new AlloyEffectUnsupportedError(`Unknown Layer identifier: ${u.text}`);
  }

  // Pipe form: layer.pipe(Layer.provide(dep)) or pipe(layer, Layer.provide(dep))
  if (ts.isCallExpression(u)) {
    if (ts.isPropertyAccessExpression(u.expression) && u.expression.name.text === "pipe") {
      let cur = await analyzeLayerExpr(u.expression.expression, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      for (const step of u.arguments) {
        cur = await applyLayerPipeStep(cur, step, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      }
      return namedId ? { ...cur, id: namedId } : cur;
    }
    if (isPipeIdent(u.expression, ctx, shadowed) && u.arguments.length >= 2) {
      let cur = await analyzeLayerExpr(u.arguments[0]!, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      for (let i = 1; i < u.arguments.length; i++) {
        cur = await applyLayerPipeStep(cur, u.arguments[i]!, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      }
      return namedId ? { ...cur, id: namedId } : cur;
    }

    const member = getNsMember(u.expression, "Layer", ctx, shadowed);
    const id = namedId ?? `L${ctx.layerIdCounter++}`;

    if (member === "succeed" && u.arguments.length === 2) {
      const tag = resolveServiceTag(u.arguments[0]!, ctx, shadowed);
      const implExpr = await emitCompiledServiceObjectExpr(tag, u.arguments[1]!, ctx, shadowed, localServiceVars, emitEffectBodyFn);
      return { kind: "LayerSucceed", id, tag, implExpr, caps: PURE_CAPS };
    }

    if (member === "sync" && u.arguments.length === 2) {
      const tag = resolveServiceTag(u.arguments[0]!, ctx, shadowed);
      const thunk = unwrapParens(u.arguments[1]!);
      let thunkExpr = exprText(ctx, thunk);
      if ((ts.isArrowFunction(thunk) || ts.isFunctionExpression(thunk)) && !ts.isBlock(thunk.body)) {
        const compiledObj = await emitCompiledServiceObjectExpr(tag, thunk.body, ctx, extendShadowedScope(thunk, shadowed), localServiceVars, emitEffectBodyFn);
        thunkExpr = `() => (${compiledObj})`;
      }
      return {
        kind: "LayerSync",
        id,
        tag,
        thunkExpr,
        caps: { isAsync: false, canFail: false, canDie: true, services: new Set() },
      };
    }

    if (member === "effect" && u.arguments.length === 2) {
      const tag = resolveServiceTag(u.arguments[0]!, ctx, shadowed);
      const effIr = await analyzeEffectExpr(u.arguments[1]!, ctx, shadowed, localServiceVars, { serviceImplTag: tag, emitEffectBodyFn });
      return { kind: "LayerEffect", id, tag, effect: effIr, caps: effIr.caps };
    }

    if ((member === "merge" || member === "mergeAll") && u.arguments.length >= 1) {
      const layers: LayerIR[] = [];
      let caps = PURE_CAPS;
      for (const arg of u.arguments) {
        const l = await analyzeLayerExpr(arg, ctx, shadowed, emitEffectBodyFn, localServiceVars);
        layers.push(l);
        caps = mergeCaps(caps, l.caps);
      }
      return { kind: "LayerMerge", id, layers, caps };
    }

    if ((member === "provide" || member === "provideMerge") && u.arguments.length === 2) {
      const target = await analyzeLayerExpr(u.arguments[0]!, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      const dep = await analyzeLayerExpr(u.arguments[1]!, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      const provided = layerProvidedTags(dep);
      const caps = mergeCaps(dep.caps, removeServices(target.caps, provided));
      return { kind: member === "provideMerge" ? "LayerProvideMerge" : "LayerProvide", id, target, dependency: dep, caps };
    }
  }

  throw new AlloyEffectUnsupportedError(`Unsupported Layer expression: ${exprText(ctx, u).slice(0, 80)}`);
}

async function applyLayerPipeStep(
  target: LayerIR,
  step: ts.Expression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  emitEffectBodyFn: (ir: EffectIR, envVar: string) => string,
  localServiceVars: ReadonlyMap<string, string>,
): Promise<LayerIR> {
  const s = unwrapParens(step);
  if (ts.isCallExpression(s)) {
    const member = getNsMember(s.expression, "Layer", ctx, shadowed);
    if ((member === "provide" || member === "provideMerge") && s.arguments.length === 1) {
      const dep = await analyzeLayerExpr(s.arguments[0]!, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      const provided = layerProvidedTags(dep);
      const caps = mergeCaps(dep.caps, removeServices(target.caps, provided));
      return { kind: member === "provideMerge" ? "LayerProvideMerge" : "LayerProvide", id: `L${ctx.layerIdCounter++}`, target, dependency: dep, caps };
    }
  }
  throw new AlloyEffectUnsupportedError(`Unsupported Layer pipe step: ${exprText(ctx, s).slice(0, 80)}`);
}

/**
 * Compile an object literal service implementation: any method whose body is an Effect
 * expression is compiled directly to a zero-alloc function and registered in `ctx.serviceMethods`.
 */
async function emitCompiledServiceObjectExpr(
  tag: string,
  implNode: ts.Expression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: ReadonlyMap<string, string>,
  emitEffectBodyFn: (ir: EffectIR, envVar: string) => string,
): Promise<string> {
  const u = unwrapParens(implNode);
  if (!ts.isObjectLiteralExpression(u)) {
    return exprText(ctx, implNode);
  }

  let methodMap = ctx.serviceMethods.get(tag);
  if (!methodMap) {
    methodMap = new Map();
    ctx.serviceMethods.set(tag, methodMap);
  }

  const parts: string[] = [];
  for (const prop of u.properties) {
    if (ts.isPropertyAssignment(prop) && (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name))) {
      const mName = prop.name.text;
      const init = unwrapParens(prop.initializer);
      if ((ts.isArrowFunction(init) || ts.isFunctionExpression(init)) && !init.asteriskToken) {
        const bodyExpr = extractCallbackExprBody({ body: init.body });
        if (bodyExpr) {
          const nextShadowed = extendShadowedScope(init, shadowed);
          try {
            const bodyIr = await analyzeEffectExpr(bodyExpr, ctx, nextShadowed, localServiceVars);
            const params = init.parameters.map((p) => exprText(ctx, p.name));
            methodMap.set(mName, { params, bodyIr, caps: bodyIr.caps });
            const asyncKw = bodyIr.caps.isAsync ? "async " : "";
            const bodyJs = emitEffectBodyFn(bodyIr, "_env");
            const keyText = exprText(ctx, prop.name);
            parts.push(`${keyText}: ${asyncKw}(${params.join(", ")}) => {\n${bodyJs}\n}`);
            continue;
          } catch {
            // Plain non-Effect property
          }
        }
      }
    }
    parts.push(exprText(ctx, prop));
  }
  return `{ ${parts.join(", ")} }`;
}

function resolveServiceTag(node: ts.Expression, ctx: ModuleAnalysisContext, shadowed: ReadonlySet<string>): string {
  const u = unwrapParens(node);
  if (ts.isIdentifier(u) && !shadowed.has(u.text)) {
    const tag = ctx.services.get(u.text);
    if (tag) return tag;
  }
  throw new AlloyEffectUnsupportedError(`Unknown Service tag: ${exprText(ctx, u)}`);
}

export interface LocalCompiledBinding {
  readonly varName: string;
  readonly isThunk: boolean;
  readonly caps: EffectCaps;
}

export interface AnalyzeEffectExtra {
  readonly serviceImplTag?: string;
  readonly emitEffectBodyFn?: (ir: EffectIR, envVar: string) => string;
  readonly localCompiled?: ReadonlyMap<string, LocalCompiledBinding>;
  readonly disallowSelfName?: string;
}

/**
 * Analyze an Effect expression into EffectIR + static EffectCaps.
 * Throws `AlloyEffectUnsupportedError` on any unsupported/fiber construct.
 */
function assertNoFiberAmbientRefs(node: ts.Node, ctx: ModuleAnalysisContext, shadowed: ReadonlySet<string>): void {
  if (ctx.imports.fiberAmbientBindings.size === 0) return;
  const visit = (n: ts.Node, curShadowed: ReadonlySet<string>) => {
    if (ts.isTypeNode(n) && !ts.isExpressionWithTypeArguments(n)) return;
    if (ts.isIdentifier(n) && !curShadowed.has(n.text) && ctx.imports.fiberAmbientBindings.has(n.text)) {
      const parent = n.parent;
      if (!(parent && ts.isPropertyAccessExpression(parent) && parent.name === n)) {
        throw new AlloyEffectUnsupportedError(`References ambient fiber/runtime namespace: ${n.text}`);
      }
    }
    const nextShadowed = extendShadowedScope(n, curShadowed);
    ts.forEachChild(n, (c) => visit(c, nextShadowed));
  };
  visit(node, shadowed);
}

export async function analyzeEffectExpr(
  node: ts.Expression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: ReadonlyMap<string, string>,
  extra?: AnalyzeEffectExtra,
): Promise<EffectIR> {
  assertNoFiberAmbientRefs(node, ctx, shadowed);
  const u = unwrapParens(node);
  if (containsYield(u)) {
    throw new AlloyEffectUnsupportedError("Nested yield* inside Effect expression not yet supported");
  }

  // 0. Static Effect value constants: `Effect.void`
  if (isNsMember(u, "Effect", "void", ctx, shadowed)) {
    return { kind: "Succeed", expr: "undefined", caps: PURE_CAPS };
  }

  // 1. Direct service tag yield / local compiled thunk / module-level compiled thunk
  if (ts.isIdentifier(u)) {
    const localThunk = extra?.localCompiled?.get(u.text);
    if (localThunk && localThunk.isThunk) {
      return {
        kind: "CallCompiled",
        calleeExpr: localThunk.varName,
        args: [],
        passEnv: false,
        caps: localThunk.caps,
      };
    }
  }
  if (ts.isIdentifier(u) && !shadowed.has(u.text)) {
    if (extra?.disallowSelfName && u.text === extra.disallowSelfName) {
      throw new AlloyEffectUnsupportedError(`Direct self-recursion in ${u.text} requires trampolined runtime`);
    }
    const svcTag = ctx.services.get(u.text);
    if (svcTag) {
      return {
        kind: "Service",
        tag: svcTag,
        caps: { isAsync: false, canFail: false, canDie: false, services: new Set([svcTag]) },
      };
    }
    // Reference to a compiled module-level Effect thunk: `yield* myEffect`
    const helper = ctx.helpers.get(u.text);
    if (helper && helper.isThunk) {
      return {
        kind: "CallCompiled",
        calleeExpr: helper.compiledName,
        args: [],
        passEnv: helper.bodyIr.caps.services.size > 0,
        caps: helper.bodyIr.caps,
      };
    }
  }

  // 2. Conditional expression where both branches are Effects: `cond ? Effect.succeed(a) : Effect.fail(b)`
  if (ts.isConditionalExpression(u)) {
    const thenIr = await analyzeEffectExpr(u.whenTrue, ctx, shadowed, localServiceVars, extra);
    const elseIr = await analyzeEffectExpr(u.whenFalse, ctx, shadowed, localServiceVars, extra);
    return {
      kind: "Gen",
      steps: [
        {
          kind: "If",
          cond: exprText(ctx, u.condition),
          thenSteps: [{ kind: "YieldReturn", effect: thenIr }],
          elseSteps: [{ kind: "YieldReturn", effect: elseIr }],
        },
      ],
      caps: mergeCaps(thenIr.caps, elseIr.caps),
    };
  }

  if (!ts.isCallExpression(u)) {
    throw new AlloyEffectUnsupportedError(`Unsupported Effect expression: ${exprText(ctx, u).slice(0, 80)}`);
  }

  // 3. Method pipe: `eff.pipe(op1, op2, ...)`
  if (ts.isPropertyAccessExpression(u.expression) && u.expression.name.text === "pipe") {
    let cur = await analyzeEffectExpr(u.expression.expression, ctx, shadowed, localServiceVars, extra);
    for (const step of u.arguments) {
      cur = await applyEffectPipeStep(cur, step, ctx, shadowed, localServiceVars, extra);
    }
    return cur;
  }

  // 4. Function pipe: `pipe(eff, op1, op2, ...)`
  if (isPipeIdent(u.expression, ctx, shadowed) && u.arguments.length >= 2) {
    let cur = await analyzeEffectExpr(u.arguments[0]!, ctx, shadowed, localServiceVars, extra);
    for (let i = 1; i < u.arguments.length; i++) {
      cur = await applyEffectPipeStep(cur, u.arguments[i]!, ctx, shadowed, localServiceVars, extra);
    }
    return cur;
  }

  // 5. Schema.decodeUnknownEffect(MySchema)(raw) / Schema.decodeUnknown(MySchema)(raw)
  if (ts.isCallExpression(unwrapParens(u.expression)) && u.arguments.length === 1) {
    const outer = unwrapParens(u.expression) as ts.CallExpression;
    const schemaMember = getNsMember(outer.expression, "Schema", ctx, shadowed);
    if (
      (schemaMember === "decodeUnknownEffect" || schemaMember === "decodeUnknown") &&
      outer.arguments.length === 1
    ) {
      let validatorCode: string;
      try {
        const liveSchema = await evaluateExpressionSlice(ctx.sf, ctx.source, ctx.filePath, outer.arguments[0]!, ctx.nodePaths);
        validatorCode = compileEffectV4Schema(liveSchema, ctx.schemaHelpers);
      } catch (err) {
        throw new AlloyEffectUnsupportedError(`Schema decode fallback: ${err instanceof Error ? err.message : String(err)}`);
      }
      return {
        kind: "SchemaDecode",
        validatorCode,
        inputExpr: exprText(ctx, u.arguments[0]!),
        caps: { isAsync: false, canFail: true, canDie: false, services: new Set() },
      };
    }
  }

  // 6. Calling a compiled local or module-level Effect helper function: `getUser(id)`
  const callee = unwrapParens(u.expression);
  if (ts.isIdentifier(callee)) {
    if (extra?.disallowSelfName && callee.text === extra.disallowSelfName) {
      throw new AlloyEffectUnsupportedError(`Direct self-recursion in ${callee.text}() requires trampolined runtime`);
    }
    const localFn = extra?.localCompiled?.get(callee.text);
    if (localFn && !localFn.isThunk) {
      return {
        kind: "CallCompiled",
        calleeExpr: localFn.varName,
        args: u.arguments.map((a) => exprText(ctx, a)),
        passEnv: false,
        caps: localFn.caps,
      };
    }
  }
  if (ts.isIdentifier(callee) && !shadowed.has(callee.text)) {
    const helper = ctx.helpers.get(callee.text);
    if (helper && !helper.isThunk) {
      return {
        kind: "CallCompiled",
        calleeExpr: helper.compiledName,
        args: u.arguments.map((a) => exprText(ctx, a)),
        passEnv: helper.bodyIr.caps.services.size > 0,
        caps: helper.bodyIr.caps,
      };
    }
  }

  // 7. Calling a method on a yielded Service variable: `db.get(id)`
  if (ts.isPropertyAccessExpression(callee)) {
    const recv = unwrapParens(callee.expression);
    if (ts.isIdentifier(recv)) {
      const svcTag = localServiceVars.get(recv.text);
      if (svcTag) {
        const mInfo = ctx.serviceMethods.get(svcTag)?.get(callee.name.text);
        if (mInfo) {
          return {
            kind: "CallServiceMethod",
            recvExpr: recv.text,
            method: callee.name.text,
            args: u.arguments.map((a) => exprText(ctx, a)),
            caps: mInfo.caps,
          };
        }
      }
    }
  }

  // 8. Direct `Effect.<op>(...)` constructors & data-first combinators
  const member = getNsMember(u.expression, "Effect", ctx, shadowed);
  if (!member) {
    throw new AlloyEffectUnsupportedError(`Unsupported Effect call: ${exprText(ctx, u).slice(0, 80)}`);
  }

  switch (member) {
    case "succeed":
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.succeed expects 1 arg");
      return { kind: "Succeed", expr: exprText(ctx, u.arguments[0]!), caps: PURE_CAPS };

    case "fail":
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.fail expects 1 arg");
      return {
        kind: "Fail",
        expr: exprText(ctx, u.arguments[0]!),
        caps: { isAsync: false, canFail: true, canDie: false, services: new Set() },
      };

    case "failSync":
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.failSync expects 1 arg");
      return {
        kind: "Fail",
        expr: `(${exprText(ctx, u.arguments[0]!)})()`,
        caps: { isAsync: false, canFail: true, canDie: true, services: new Set() },
      };

    case "die":
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.die expects 1 arg");
      return {
        kind: "Die",
        expr: exprText(ctx, u.arguments[0]!),
        caps: { isAsync: false, canFail: false, canDie: true, services: new Set() },
      };

    case "dieSync":
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.dieSync expects 1 arg");
      return {
        kind: "Die",
        expr: `(${exprText(ctx, u.arguments[0]!)})()`,
        caps: { isAsync: false, canFail: false, canDie: true, services: new Set() },
      };

    case "sync":
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.sync expects 1 arg");
      return {
        kind: "Sync",
        thunkExpr: exprText(ctx, u.arguments[0]!),
        caps: { isAsync: false, canFail: false, canDie: true, services: new Set() },
      };

    case "promise":
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.promise expects 1 arg");
      return {
        kind: "Promise",
        thunkExpr: exprText(ctx, u.arguments[0]!),
        caps: { isAsync: true, canFail: false, canDie: true, services: new Set() },
      };

    case "try":
      return analyzeTryCall(u, false, ctx);

    case "tryPromise":
      return analyzeTryCall(u, true, ctx);

    case "suspend": {
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.suspend expects 1 arg");
      const cb = extractCallback(u.arguments[0]!, ctx);
      if (!cb) throw new AlloyEffectUnsupportedError("Effect.suspend expects thunk");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.suspend expects expression body");
      const body = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return { kind: "Suspend", body, caps: body.caps };
    }

    case "gen":
      return analyzeGenCall(u, ctx, shadowed, localServiceVars, extra);

    case "all": {
      if (u.arguments.length < 1 || u.arguments.length > 2) {
        throw new AlloyEffectUnsupportedError("Effect.all expects 1-2 args");
      }
      let concurrent = false;
      if (u.arguments.length === 2) {
        const opts = unwrapParens(u.arguments[1]!);
        if (!ts.isObjectLiteralExpression(opts)) {
          throw new AlloyEffectUnsupportedError("Effect.all options must be object literal");
        }
        for (const p of opts.properties) {
          if (ts.isPropertyAssignment(p) && ts.isIdentifier(p.name) && p.name.text === "concurrency") {
            const val = unwrapParens(p.initializer);
            if (ts.isStringLiteral(val) && val.text === "unbounded") {
              concurrent = true;
            } else if (ts.isNumericLiteral(val) && Number(val.text) > 1) {
              concurrent = true;
            } else if (ts.isNumericLiteral(val) && Number(val.text) === 1) {
              concurrent = false;
            } else {
              throw new AlloyEffectUnsupportedError(`Unsupported Effect.all concurrency option: ${exprText(ctx, val)}`);
            }
          } else {
            throw new AlloyEffectUnsupportedError(`Unsupported Effect.all option: ${exprText(ctx, p)}`);
          }
        }
      }
      const firstArg = unwrapParens(u.arguments[0]!);
      if (ts.isArrayLiteralExpression(firstArg)) {
        const items: EffectIR[] = [];
        let caps = PURE_CAPS;
        for (const el of firstArg.elements) {
          if (ts.isSpreadElement(el) || ts.isOmittedExpression(el)) {
            throw new AlloyEffectUnsupportedError("Effect.all spread elements unsupported");
          }
          const itemIr = await analyzeEffectExpr(el, ctx, shadowed, localServiceVars, extra);
          items.push(itemIr);
          caps = mergeCaps(caps, itemIr.caps);
        }
        return { kind: "All", items, concurrent, caps };
      }
      if (ts.isObjectLiteralExpression(firstArg)) {
        const entries: Array<{ readonly key: string; readonly effect: EffectIR }> = [];
        let caps = PURE_CAPS;
        for (const prop of firstArg.properties) {
          if (ts.isPropertyAssignment(prop)) {
            const key = ts.isIdentifier(prop.name) ? prop.name.text : ts.isStringLiteral(prop.name) ? prop.name.text : null;
            if (key === null) throw new AlloyEffectUnsupportedError("Effect.all record requires static keys");
            const effIr = await analyzeEffectExpr(prop.initializer, ctx, shadowed, localServiceVars, extra);
            entries.push({ key, effect: effIr });
            caps = mergeCaps(caps, effIr.caps);
          } else if (ts.isShorthandPropertyAssignment(prop)) {
            const effIr = await analyzeEffectExpr(prop.name, ctx, shadowed, localServiceVars, extra);
            entries.push({ key: prop.name.text, effect: effIr });
            caps = mergeCaps(caps, effIr.caps);
          } else {
            throw new AlloyEffectUnsupportedError("Effect.all record spread unsupported");
          }
        }
        return { kind: "AllRecord", entries, concurrent, caps };
      }
      throw new AlloyEffectUnsupportedError("Effect.all currently requires array or object literal");
    }

    case "filter": {
      if (u.arguments.length !== 2) throw new AlloyEffectUnsupportedError("Effect.filter expects 2 args");
      const itemsExpr = exprText(ctx, u.arguments[0]!);
      const cb = extractMultiCallback(u.arguments[1]!, ctx, 2);
      if (!cb) throw new AlloyEffectUnsupportedError("Effect.filter expects callback");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.filter callback expects expression body");
      const pred = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "Filter",
        itemsExpr,
        itemParam: cb.params[0] ?? null,
        indexParam: cb.params[1] ?? null,
        pred,
        caps: pred.caps,
      };
    }

    case "partition": {
      if (u.arguments.length !== 2) throw new AlloyEffectUnsupportedError("Effect.partition expects 2 args");
      const itemsExpr = exprText(ctx, u.arguments[0]!);
      const cb = extractMultiCallback(u.arguments[1]!, ctx, 2);
      if (!cb) throw new AlloyEffectUnsupportedError("Effect.partition expects callback");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.partition callback expects expression body");
      const body = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "Partition",
        itemsExpr,
        itemParam: cb.params[0] ?? null,
        indexParam: cb.params[1] ?? null,
        body,
        caps: { ...body.caps, canFail: false },
      };
    }

    case "acquireRelease": {
      if (u.arguments.length !== 2) throw new AlloyEffectUnsupportedError("Effect.acquireRelease expects 2 args");
      const acquire = await analyzeEffectExpr(u.arguments[0]!, ctx, shadowed, localServiceVars, extra);
      const relCb = extractMultiCallback(u.arguments[1]!, ctx, 2);
      if (!relCb) throw new AlloyEffectUnsupportedError("Effect.acquireRelease expects release callback");
      const relExpr = extractCallbackExprBody(relCb);
      if (!relExpr) throw new AlloyEffectUnsupportedError("Effect.acquireRelease release expects expression body");
      const release = await analyzeEffectExpr(relExpr, ctx, extendShadowedScope(relCb.fnNode, shadowed), localServiceVars, extra);
      if (release.caps.canFail || release.kind === "Die") {
        throw new AlloyEffectUnsupportedError("Effect.acquireRelease with failable/die release falls back to native Effect");
      }
      return {
        kind: "AcquireRelease",
        acquire,
        releaseParam: relCb.params[0] ?? null,
        releaseExitParam: relCb.params[1] ?? null,
        release,
        caps: { ...mergeCaps(acquire.caps, release.caps), canFail: acquire.caps.canFail, needsScope: true },
      };
    }

    case "addFinalizer": {
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.addFinalizer expects 1 arg");
      const finCb = extractCallback(u.arguments[0]!, ctx);
      if (!finCb) throw new AlloyEffectUnsupportedError("Effect.addFinalizer expects callback");
      const finExpr = extractCallbackExprBody(finCb);
      if (!finExpr) throw new AlloyEffectUnsupportedError("Effect.addFinalizer expects expression body");
      const finalizer = await analyzeEffectExpr(finExpr, ctx, extendShadowedScope(finCb.fnNode, shadowed), localServiceVars, extra);
      if (finalizer.caps.canFail || finalizer.kind === "Die") {
        throw new AlloyEffectUnsupportedError("Effect.addFinalizer with failable/die finalizer falls back to native Effect");
      }
      return {
        kind: "AddFinalizer",
        exitParam: finCb.param,
        finalizer,
        caps: { ...finalizer.caps, canFail: false, needsScope: true },
      };
    }

    // Unary data-first combinators: Effect.scoped(e), Effect.exit(e), Effect.flip(e), Effect.asVoid(e), Effect.orDie(e), Effect.ignore(e)
    case "scoped":
    case "exit":
    case "flip":
    case "asVoid":
    case "orDie":
    case "ignore": {
      if (u.arguments.length !== 1) {
        throw new AlloyEffectUnsupportedError(`Effect.${member} expects 1 arg`);
      }
      const target = await analyzeEffectExpr(u.arguments[0]!, ctx, shadowed, localServiceVars, extra);
      return applyEffectOp(target, member, [], ctx, shadowed, localServiceVars, extra);
    }

    case "forEach":
      return analyzeForEachCall(u, ctx, shadowed, localServiceVars, extra);

    case "acquireUseRelease": {
      if (u.arguments.length !== 3) {
        throw new AlloyEffectUnsupportedError("Effect.acquireUseRelease expects 3 args");
      }
      const acquire = await analyzeEffectExpr(u.arguments[0]!, ctx, shadowed, localServiceVars, extra);
      const useCb = extractCallback(u.arguments[1]!, ctx);
      if (!useCb) throw new AlloyEffectUnsupportedError("Effect.acquireUseRelease use must be callback");
      const useBodyExpr = extractCallbackExprBody(useCb);
      if (!useBodyExpr) throw new AlloyEffectUnsupportedError("Effect.acquireUseRelease use expects expression body");
      const useBody = await analyzeEffectExpr(useBodyExpr, ctx, extendShadowedScope(useCb.fnNode, shadowed), localServiceVars, extra);

      const relCb = extractMultiCallback(u.arguments[2]!, ctx, 2);
      if (!relCb) throw new AlloyEffectUnsupportedError("Effect.acquireUseRelease release must be callback");
      const relBodyExpr = extractCallbackExprBody(relCb);
      if (!relBodyExpr) throw new AlloyEffectUnsupportedError("Effect.acquireUseRelease release expects expression body");
      const releaseBody = await analyzeEffectExpr(relBodyExpr, ctx, extendShadowedScope(relCb.fnNode, shadowed), localServiceVars, extra);
      if (releaseBody.caps.canFail && (useBody.caps.canFail || useBody.caps.canDie)) {
        throw new AlloyEffectUnsupportedError("acquireUseRelease with failable release and failable use requires Cause.combine");
      }

      return {
        kind: "AcquireUseRelease",
        acquire,
        useParam: useCb.param,
        useBody,
        releaseResParam: relCb.params[0] ?? null,
        releaseExitParam: relCb.params[1] ?? null,
        releaseBody,
        caps: mergeCaps(mergeCaps(acquire.caps, useBody.caps), releaseBody.caps),
      };
    }

    // Data-first combinators: Effect.map(eff, f), Effect.flatMap(eff, f), etc.
    case "map":
    case "mapEager":
    case "flatMap":
    case "flatMapEager":
    case "andThen":
    case "tap":
    case "tapError":
    case "tapErrorTag":
    case "mapError":
    case "mapErrorEager":
    case "mapBoth":
    case "mapBothEager":
    case "match":
    case "matchEffect":
    case "as":
    case "catch":
    case "catchEager":
    case "catchAll":
    case "catchTag":
    case "catchTags":
    case "catchDefect":
    case "catchIf":
    case "orElse":
    case "orElseSucceed":
    case "orElseFail":
    case "orDieWith":
    case "zip":
    case "zipLeft":
    case "zipRight":
    case "ensuring":
    case "provide":
    case "provideService": {
      if (u.arguments.length < 2) {
        throw new AlloyEffectUnsupportedError(`Effect.${member} data-first requires >= 2 args`);
      }
      const target = await analyzeEffectExpr(u.arguments[0]!, ctx, shadowed, localServiceVars, extra);
      return applyEffectOp(target, member, u.arguments.slice(1), ctx, shadowed, localServiceVars, extra);
    }

    default:
      throw new AlloyEffectUnsupportedError(`Unsupported Effect operation (requires fiber/runtime): Effect.${member}`);
  }
}

function analyzeTryCall(u: ts.CallExpression, isAsync: boolean, ctx: ModuleAnalysisContext): EffectIR {
  const kind = isAsync ? "TryPromise" : "Try";
  const caps: EffectCaps = { isAsync, canFail: true, canDie: false, services: new Set() };
  if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError(`Effect.${isAsync ? "tryPromise" : "try"} expects 1 arg`);
  const arg = unwrapParens(u.arguments[0]!);
  if (ts.isObjectLiteralExpression(arg)) {
    let tryExpr: string | null = null;
    let catchExpr: string | null = null;
    for (const p of arg.properties) {
      if (ts.isPropertyAssignment(p) && ts.isIdentifier(p.name)) {
        if (p.name.text === "try") tryExpr = exprText(ctx, p.initializer);
        else if (p.name.text === "catch") catchExpr = exprText(ctx, p.initializer);
        else throw new AlloyEffectUnsupportedError(`Unsupported Effect.try option: ${p.name.text}`);
      } else {
        throw new AlloyEffectUnsupportedError("Unsupported Effect.try property");
      }
    }
    if (!tryExpr) throw new AlloyEffectUnsupportedError("Effect.try missing try thunk");
    return { kind, tryExpr, catchExpr, caps };
  }
  return { kind, tryExpr: exprText(ctx, arg), catchExpr: null, caps };
}

async function analyzeForEachCall(
  u: ts.CallExpression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: ReadonlyMap<string, string>,
  extra?: AnalyzeEffectExtra,
): Promise<EffectIR> {
  if (u.arguments.length < 2 || u.arguments.length > 3) {
    throw new AlloyEffectUnsupportedError("Effect.forEach expects 2-3 args");
  }
  const itemsExpr = exprText(ctx, u.arguments[0]!);
  const cb = extractMultiCallback(u.arguments[1]!, ctx, 2);
  if (!cb) throw new AlloyEffectUnsupportedError("Effect.forEach expects callback");
  const bodyExpr = extractCallbackExprBody(cb);
  if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.forEach callback expects expression body");
  const body = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);

  let concurrent = false;
  let discard = false;
  if (u.arguments.length === 3) {
    const opts = unwrapParens(u.arguments[2]!);
    if (!ts.isObjectLiteralExpression(opts)) {
      throw new AlloyEffectUnsupportedError("Effect.forEach options must be object literal");
    }
    for (const p of opts.properties) {
      if (ts.isPropertyAssignment(p) && ts.isIdentifier(p.name)) {
        const val = unwrapParens(p.initializer);
        if (p.name.text === "concurrency") {
          if (ts.isStringLiteral(val) && val.text === "unbounded") concurrent = true;
          else if (ts.isNumericLiteral(val) && Number(val.text) > 1) concurrent = true;
          else if (ts.isNumericLiteral(val) && Number(val.text) === 1) concurrent = false;
          else throw new AlloyEffectUnsupportedError(`Unsupported Effect.forEach concurrency: ${exprText(ctx, val)}`);
        } else if (p.name.text === "discard") {
          if (val.kind === ts.SyntaxKind.TrueKeyword) discard = true;
          else if (val.kind === ts.SyntaxKind.FalseKeyword) discard = false;
          else throw new AlloyEffectUnsupportedError("Effect.forEach discard must be boolean literal");
        } else {
          throw new AlloyEffectUnsupportedError(`Unsupported Effect.forEach option: ${p.name.text}`);
        }
      } else {
        throw new AlloyEffectUnsupportedError("Unsupported Effect.forEach option");
      }
    }
  }

  return {
    kind: "ForEach",
    itemsExpr,
    itemParam: cb.params[0] ?? null,
    indexParam: cb.params[1] ?? null,
    body,
    concurrent,
    discard,
    caps: body.caps,
  };
}

const UNARY_PIPE_OPS = new Set(["scoped", "exit", "flip", "asVoid", "orDie", "ignore"]);

async function applyEffectPipeStep(
  target: EffectIR,
  step: ts.Expression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: ReadonlyMap<string, string>,
  extra?: AnalyzeEffectExtra,
): Promise<EffectIR> {
  const s = unwrapParens(step);
  // Unary point-free pipe steps: `.pipe(Effect.exit)`, `.pipe(Effect.flip)`, `.pipe(Effect.asVoid)`, etc.
  const bareMember = getNsMember(s, "Effect", ctx, shadowed);
  if (bareMember && UNARY_PIPE_OPS.has(bareMember)) {
    return applyEffectOp(target, bareMember, [], ctx, shadowed, localServiceVars, extra);
  }
  if (!ts.isCallExpression(s)) {
    throw new AlloyEffectUnsupportedError(`Unsupported pipe step: ${exprText(ctx, s).slice(0, 60)}`);
  }
  const member = getNsMember(s.expression, "Effect", ctx, shadowed);
  if (!member) {
    throw new AlloyEffectUnsupportedError(`Unsupported non-Effect pipe step: ${exprText(ctx, s).slice(0, 60)}`);
  }
  return applyEffectOp(target, member, s.arguments, ctx, shadowed, localServiceVars, extra);
}

async function applyEffectOp(
  target: EffectIR,
  op: string,
  args: ReadonlyArray<ts.Expression>,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: ReadonlyMap<string, string>,
  extra?: AnalyzeEffectExtra,
): Promise<EffectIR> {
  switch (op) {
    case "map":
    case "mapEager": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError(`Effect.${op} expects 1 arg`);
      return {
        kind: "Map",
        inner: target,
        fnExpr: exprText(ctx, args[0]!),
        caps: { ...target.caps, canDie: true },
      };
    }

    case "mapError":
    case "mapErrorEager": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError(`Effect.${op} expects 1 arg`);
      return {
        kind: "MapError",
        inner: target,
        fnExpr: exprText(ctx, args[0]!),
        caps: { ...target.caps, canDie: target.caps.canDie || target.caps.canFail },
      };
    }

    case "mapBoth":
    case "mapBothEager": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError(`Effect.${op} expects 1 object arg`);
      const obj = unwrapParens(args[0]!);
      if (!ts.isObjectLiteralExpression(obj)) throw new AlloyEffectUnsupportedError(`Effect.${op} expects object literal`);
      let onSuccessExpr: string | null = null;
      let onFailureExpr: string | null = null;
      for (const p of obj.properties) {
        if (ts.isPropertyAssignment(p) && ts.isIdentifier(p.name)) {
          if (p.name.text === "onSuccess") onSuccessExpr = exprText(ctx, p.initializer);
          else if (p.name.text === "onFailure") onFailureExpr = exprText(ctx, p.initializer);
        }
      }
      if (!onSuccessExpr || !onFailureExpr) throw new AlloyEffectUnsupportedError(`Effect.${op} requires onSuccess & onFailure`);
      return { kind: "MapBoth", inner: target, onSuccessExpr, onFailureExpr, caps: { ...target.caps, canDie: true } };
    }

    case "match": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.match expects 1 object arg");
      const obj = unwrapParens(args[0]!);
      if (!ts.isObjectLiteralExpression(obj)) throw new AlloyEffectUnsupportedError("Effect.match expects object literal");
      let onSuccessExpr: string | null = null;
      let onFailureExpr: string | null = null;
      for (const p of obj.properties) {
        if (ts.isPropertyAssignment(p) && ts.isIdentifier(p.name)) {
          if (p.name.text === "onSuccess") onSuccessExpr = exprText(ctx, p.initializer);
          else if (p.name.text === "onFailure") onFailureExpr = exprText(ctx, p.initializer);
        }
      }
      if (!onSuccessExpr || !onFailureExpr) throw new AlloyEffectUnsupportedError("Effect.match requires onSuccess & onFailure");
      return {
        kind: "Match",
        inner: target,
        onSuccessExpr,
        onFailureExpr,
        caps: { ...target.caps, canFail: false, canDie: true },
      };
    }

    case "matchEffect": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.matchEffect expects 1 object arg");
      const obj = unwrapParens(args[0]!);
      if (!ts.isObjectLiteralExpression(obj)) throw new AlloyEffectUnsupportedError("Effect.matchEffect expects object literal");
      let okNode: ts.Expression | null = null;
      let errNode: ts.Expression | null = null;
      for (const p of obj.properties) {
        if (ts.isPropertyAssignment(p) && ts.isIdentifier(p.name)) {
          if (p.name.text === "onSuccess") okNode = p.initializer;
          else if (p.name.text === "onFailure") errNode = p.initializer;
        }
      }
      if (!okNode || !errNode) throw new AlloyEffectUnsupportedError("Effect.matchEffect requires onSuccess & onFailure");
      const okCb = extractCallback(okNode, ctx);
      const errCb = extractCallback(errNode, ctx);
      if (!okCb || !errCb) throw new AlloyEffectUnsupportedError("Effect.matchEffect expects callbacks");
      const okExpr = extractCallbackExprBody(okCb);
      const errExpr = extractCallbackExprBody(errCb);
      if (!okExpr || !errExpr) throw new AlloyEffectUnsupportedError("Effect.matchEffect expects expression bodies");
      const okBody = await analyzeEffectExpr(okExpr, ctx, extendShadowedScope(okCb.fnNode, shadowed), localServiceVars, extra);
      const errBody = await analyzeEffectExpr(errExpr, ctx, extendShadowedScope(errCb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "MatchEffect",
        inner: target,
        okParam: okCb.param,
        okBody,
        errParam: errCb.param,
        errBody,
        caps: mergeCaps({ ...target.caps, canFail: false }, mergeCaps(okBody.caps, errBody.caps)),
      };
    }

    case "as":
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.as expects 1 arg");
      return { kind: "As", inner: target, valueExpr: exprText(ctx, args[0]!), caps: target.caps };

    case "asVoid":
      return { kind: "As", inner: target, valueExpr: "undefined", caps: target.caps };

    case "scoped":
      return { kind: "Scoped", body: target, caps: { ...target.caps, needsScope: false } };

    case "exit":
      return {
        kind: "ExitWrap",
        inner: target,
        caps: { ...target.caps, canFail: false, canDie: false },
      };

    case "flip":
      return {
        kind: "Flip",
        inner: target,
        caps: { ...target.caps, canFail: true },
      };

    case "orDie":
      return {
        kind: "OrDie",
        inner: target,
        mapFnExpr: null,
        caps: { ...target.caps, canFail: false, canDie: target.caps.canDie || target.caps.canFail },
      };

    case "orDieWith":
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.orDieWith expects 1 arg");
      return {
        kind: "OrDie",
        inner: target,
        mapFnExpr: exprText(ctx, args[0]!),
        caps: { ...target.caps, canFail: false, canDie: target.caps.canDie || target.caps.canFail },
      };

    case "ignore":
      return {
        kind: "Ignore",
        inner: target,
        caps: { ...target.caps, canFail: false },
      };

    case "orElse": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.orElse expects 1 thunk arg");
      const cb = extractCallback(args[0]!, ctx);
      if (!cb) throw new AlloyEffectUnsupportedError("Effect.orElse expects thunk");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.orElse thunk expects expression body");
      const handlerIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "CatchAll",
        inner: target,
        param: null,
        handler: handlerIr,
        caps: mergeCaps({ ...target.caps, canFail: false }, handlerIr.caps),
      };
    }

    case "orElseSucceed": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.orElseSucceed expects 1 thunk arg");
      const handlerIr: EffectIR = {
        kind: "Sync",
        thunkExpr: exprText(ctx, args[0]!),
        caps: { isAsync: false, canFail: false, canDie: true, services: new Set() },
      };
      return {
        kind: "CatchAll",
        inner: target,
        param: null,
        handler: handlerIr,
        caps: mergeCaps({ ...target.caps, canFail: false }, handlerIr.caps),
      };
    }

    case "orElseFail": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.orElseFail expects 1 thunk arg");
      const handlerIr: EffectIR = {
        kind: "Fail",
        expr: `(${exprText(ctx, args[0]!)})()`,
        caps: { isAsync: false, canFail: true, canDie: true, services: new Set() },
      };
      return {
        kind: "CatchAll",
        inner: target,
        param: null,
        handler: handlerIr,
        caps: mergeCaps({ ...target.caps, canFail: false }, handlerIr.caps),
      };
    }

    case "zip":
    case "zipLeft":
    case "zipRight": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError(`Effect.${op} expects 1 arg`);
      const right = await analyzeEffectExpr(args[0]!, ctx, shadowed, localServiceVars, extra);
      const mode = op === "zip" ? "both" : op === "zipLeft" ? "left" : "right";
      return { kind: "Zip", left: target, right, mode, caps: mergeCaps(target.caps, right.caps) };
    }

    case "tapError": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.tapError expects 1 arg");
      const cb = extractCallback(args[0]!, ctx);
      if (!cb) throw new AlloyEffectUnsupportedError("Effect.tapError expects callback");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.tapError callback expects expression body");
      const bodyIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "TapError",
        inner: target,
        tag: null,
        param: cb.param,
        body: bodyIr,
        caps: mergeCaps(target.caps, bodyIr.caps),
      };
    }

    case "tapErrorTag": {
      if (args.length !== 2) throw new AlloyEffectUnsupportedError("Effect.tapErrorTag expects 2 args");
      const tag = getStringLit(args[0]);
      const cb = extractCallback(args[1]!, ctx);
      if (tag === null || !cb) throw new AlloyEffectUnsupportedError("Effect.tapErrorTag expects tag + callback");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.tapErrorTag callback expects expression body");
      const bodyIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "TapError",
        inner: target,
        tag,
        param: cb.param,
        body: bodyIr,
        caps: mergeCaps(target.caps, bodyIr.caps),
      };
    }

    case "catchIf": {
      if (args.length !== 2) throw new AlloyEffectUnsupportedError("Effect.catchIf expects 2 args");
      const cb = extractCallback(args[1]!, ctx);
      if (!cb) throw new AlloyEffectUnsupportedError("Effect.catchIf expects handler callback");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.catchIf handler expects expression body");
      const handlerIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "CatchIf",
        inner: target,
        predExpr: exprText(ctx, args[0]!),
        param: cb.param,
        handler: handlerIr,
        caps: mergeCaps(target.caps, handlerIr.caps),
      };
    }

    case "flatMap":
    case "flatMapEager":
    case "andThen": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError(`Effect.${op} expects 1 arg`);
      const cb = extractCallback(args[0]!, ctx);
      if (cb) {
        const bodyExpr = extractCallbackExprBody(cb);
        if (bodyExpr) {
          const nextShadowed = extendShadowedScope(cb.fnNode, shadowed);
          const bodyIr = await analyzeEffectExpr(bodyExpr, ctx, nextShadowed, localServiceVars, extra);
          return {
            kind: "FlatMap",
            inner: target,
            param: cb.param,
            body: bodyIr,
            caps: mergeCaps(target.caps, bodyIr.caps),
          };
        }
      }
      // Static Effect value passed to andThen(otherEffect)
      if (op === "andThen") {
        const bodyIr = await analyzeEffectExpr(args[0]!, ctx, shadowed, localServiceVars, extra);
        return {
          kind: "FlatMap",
          inner: target,
          param: null,
          body: bodyIr,
          caps: mergeCaps(target.caps, bodyIr.caps),
        };
      }
      throw new AlloyEffectUnsupportedError(`Effect.${op} callback must return an analyzable Effect expression`);
    }

    case "tap": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.tap expects 1 arg");
      const cb = extractCallback(args[0]!, ctx);
      if (!cb) throw new AlloyEffectUnsupportedError("Effect.tap expects callback");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.tap callback expects expression body");
      const bodyIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "Tap",
        inner: target,
        param: cb.param,
        body: bodyIr,
        caps: mergeCaps(target.caps, bodyIr.caps),
      };
    }

    case "catch":
    case "catchEager":
    case "catchAll": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError(`Effect.${op} expects 1 arg`);
      const cb = extractCallback(args[0]!, ctx);
      if (!cb) throw new AlloyEffectUnsupportedError(`Effect.${op} expects callback`);
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError(`Effect.${op} callback expects expression body`);
      const handlerIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      const merged = mergeCaps({ ...target.caps, canFail: false }, handlerIr.caps);
      return { kind: "CatchAll", inner: target, param: cb.param, handler: handlerIr, caps: merged };
    }

    case "catchTag": {
      if (args.length !== 2) throw new AlloyEffectUnsupportedError("Effect.catchTag expects 2 args");
      const tag = getStringLit(args[0]);
      const cb = extractCallback(args[1]!, ctx);
      if (tag === null || !cb) throw new AlloyEffectUnsupportedError("Effect.catchTag expects string tag + callback");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.catchTag callback expects expression body");
      const handlerIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "CatchTag",
        inner: target,
        tag,
        param: cb.param,
        handler: handlerIr,
        caps: mergeCaps(target.caps, handlerIr.caps),
      };
    }

    case "catchTags": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.catchTags expects 1 object arg");
      const obj = unwrapParens(args[0]!);
      if (!ts.isObjectLiteralExpression(obj)) throw new AlloyEffectUnsupportedError("Effect.catchTags expects object literal");
      const cases: Array<{ readonly tag: string; readonly param: string | null; readonly handler: EffectIR }> = [];
      let caps = target.caps;
      for (const p of obj.properties) {
        if (!ts.isPropertyAssignment(p)) throw new AlloyEffectUnsupportedError("Unsupported catchTags property");
        const tag = ts.isIdentifier(p.name) ? p.name.text : ts.isStringLiteral(p.name) ? p.name.text : null;
        if (tag === null) throw new AlloyEffectUnsupportedError("catchTags keys must be static strings");
        const cb = extractCallback(p.initializer, ctx);
        if (!cb) throw new AlloyEffectUnsupportedError("catchTags value must be callback");
        const bodyExpr = extractCallbackExprBody(cb);
        if (!bodyExpr) throw new AlloyEffectUnsupportedError("catchTags callback must have expression body");
        const handlerIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
        cases.push({ tag, param: cb.param, handler: handlerIr });
        caps = mergeCaps(caps, handlerIr.caps);
      }
      return { kind: "CatchTags", inner: target, cases, caps };
    }

    case "catchDefect": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.catchDefect expects 1 arg");
      const cb = extractCallback(args[0]!, ctx);
      if (!cb) throw new AlloyEffectUnsupportedError("Effect.catchDefect expects callback");
      const bodyExpr = extractCallbackExprBody(cb);
      if (!bodyExpr) throw new AlloyEffectUnsupportedError("Effect.catchDefect callback expects expression body");
      const handlerIr = await analyzeEffectExpr(bodyExpr, ctx, extendShadowedScope(cb.fnNode, shadowed), localServiceVars, extra);
      return {
        kind: "CatchDefect",
        inner: target,
        param: cb.param,
        handler: handlerIr,
        caps: mergeCaps(target.caps, handlerIr.caps),
      };
    }

    case "ensuring": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.ensuring expects 1 arg");
      const finIr = await analyzeEffectExpr(args[0]!, ctx, shadowed, localServiceVars, extra);
      return {
        kind: "Ensuring",
        inner: target,
        finalizer: finIr,
        caps: mergeCaps(target.caps, finIr.caps),
      };
    }

    case "provideService": {
      if (args.length !== 2) throw new AlloyEffectUnsupportedError("Effect.provideService expects 2 args");
      const tag = resolveServiceTag(args[0]!, ctx, shadowed);
      const emitFn = extra?.emitEffectBodyFn;
      const implExpr = emitFn
        ? await emitCompiledServiceObjectExpr(tag, args[1]!, ctx, shadowed, localServiceVars, emitFn)
        : exprText(ctx, args[1]!);
      return {
        kind: "ProvideService",
        inner: target,
        tag,
        implExpr,
        caps: removeServices(target.caps, new Set([tag])),
      };
    }

    case "provide": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.provide expects 1 Layer arg");
      if (!extra?.emitEffectBodyFn) {
        throw new AlloyEffectUnsupportedError("Layer emitter unavailable");
      }
      const layer = await analyzeLayerExpr(args[0]!, ctx, shadowed, extra.emitEffectBodyFn, localServiceVars);
      const provided = layerProvidedTags(layer);
      const caps = mergeCaps(layer.caps, removeServices(target.caps, provided));
      return { kind: "ProvideLayer", inner: target, layer, caps };
    }

    default:
      throw new AlloyEffectUnsupportedError(`Unsupported Effect pipe op: Effect.${op}`);
  }
}

function hasLexicalThisOrArguments(body: ts.Block): boolean {
  let found = false;
  const visit = (n: ts.Node): void => {
    if (found) return;
    if (n.kind === ts.SyntaxKind.ThisKeyword) {
      found = true;
      return;
    }
    if (ts.isIdentifier(n) && n.text === "arguments") {
      found = true;
      return;
    }
    // Arrow functions inherit lexical `this` and `arguments` from the enclosing generator!
    if (ts.isFunctionLike(n) && !ts.isArrowFunction(n)) return;
    ts.forEachChild(n, visit);
  };
  visit(body);
  return found;
}

/** Analyze `Effect.gen(function* () { ... })` into GenStep[] + exact EffectCaps. */
async function analyzeGenCall(
  u: ts.CallExpression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: ReadonlyMap<string, string>,
  extra?: AnalyzeEffectExtra,
): Promise<EffectIR> {
  if (u.arguments.length !== 1) {
    throw new AlloyEffectUnsupportedError("Effect.gen with self/this arg not yet supported");
  }
  const genFn = unwrapParens(u.arguments[0]!);
  if (!ts.isFunctionExpression(genFn) || !genFn.asteriskToken) {
    throw new AlloyEffectUnsupportedError("Effect.gen expects a generator function* () { ... }");
  }
  if (hasLexicalThisOrArguments(genFn.body)) {
    throw new AlloyEffectUnsupportedError("Effect.gen body references lexical `this` or `arguments`");
  }
  return analyzeGenBody(genFn.body, ctx, extendShadowedScope(genFn, shadowed), localServiceVars, extra);
}

export async function analyzeGenBody(
  block: ts.Block,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  outerServiceVars: ReadonlyMap<string, string>,
  extra?: AnalyzeEffectExtra,
): Promise<EffectIR> {
  const localServiceVars = new Map(outerServiceVars);
  const { steps, caps } = await analyzeGenStatements(block.statements, ctx, shadowed, localServiceVars, extra);
  return { kind: "Gen", steps, caps };
}

function containsYield(node: ts.Node): boolean {
  let found = false;
  const visit = (n: ts.Node) => {
    if (found) return;
    if (ts.isYieldExpression(n)) {
      found = true;
      return;
    }
    // Don't cross nested function boundaries
    if (ts.isFunctionExpression(n) || ts.isFunctionDeclaration(n) || ts.isArrowFunction(n)) {
      return;
    }
    ts.forEachChild(n, visit);
  };
  visit(node);
  return found;
}

const ASSIGN_OPS = new Set<ts.SyntaxKind>([
  ts.SyntaxKind.EqualsToken,
  ts.SyntaxKind.PlusEqualsToken,
  ts.SyntaxKind.MinusEqualsToken,
  ts.SyntaxKind.AsteriskEqualsToken,
  ts.SyntaxKind.SlashEqualsToken,
  ts.SyntaxKind.PercentEqualsToken,
]);

function asYieldStar(expr: ts.Expression | undefined): ts.Expression | null {
  if (!expr) return null;
  const u = unwrapParens(expr);
  if (ts.isYieldExpression(u) && u.asteriskToken && u.expression) {
    return u.expression;
  }
  return null;
}

let anfCounter = 0;

/**
 * ANF-hoist unconditional inline `yield* eff` subexpressions out of an arbitrary expression
 * (e.g. `assert.strictEqual(yield* e1, yield* e2)` or `const x = (yield* a) + 1`) in exact
 * left-to-right JS evaluation order. Rejects `yield*` inside short-circuiting RHS of
 * `&&`, `||`, `??`, or ternary branches to avoid evaluating skipped expressions.
 */
async function hoistInlineYields(
  rootExpr: ts.Expression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: Map<string, string>,
  extra: AnalyzeEffectExtra | undefined,
  outSteps: GenStep[],
): Promise<{ readonly rewrittenExpr: string; readonly caps: EffectCaps }> {
  const yieldNodes: Array<{ readonly node: ts.YieldExpression; readonly inner: ts.Expression }> = [];

  const collect = (n: ts.Node, conditional: boolean) => {
    if (ts.isFunctionExpression(n) || ts.isFunctionDeclaration(n) || ts.isArrowFunction(n)) return;
    if (ts.isYieldExpression(n)) {
      if (conditional || !n.asteriskToken || !n.expression) {
        throw new AlloyEffectUnsupportedError("Conditional or bare yield inside expression not supported");
      }
      // Also check nested yield* inside n.expression (not supported in single pass)
      if (containsYield(n.expression)) {
        throw new AlloyEffectUnsupportedError("Nested yield* inside yield* argument not supported");
      }
      yieldNodes.push({ node: n, inner: n.expression });
      return;
    }
    if (ts.isConditionalExpression(n)) {
      collect(n.condition, conditional);
      collect(n.whenTrue, true);
      collect(n.whenFalse, true);
      return;
    }
    if (
      ts.isBinaryExpression(n) &&
      (n.operatorToken.kind === ts.SyntaxKind.AmpersandAmpersandToken ||
        n.operatorToken.kind === ts.SyntaxKind.BarBarToken ||
        n.operatorToken.kind === ts.SyntaxKind.QuestionQuestionToken)
    ) {
      collect(n.left, conditional);
      collect(n.right, true);
      return;
    }
    ts.forEachChild(n, (c) => collect(c, conditional));
  };

  collect(rootExpr, false);
  if (yieldNodes.length === 0) {
    return { rewrittenExpr: exprText(ctx, rootExpr), caps: PURE_CAPS };
  }

  let caps = PURE_CAPS;
  const baseStart = rootExpr.getStart(ctx.sf);
  const fullText = exprText(ctx, rootExpr);
  const replacements: Array<{ start: number; end: number; name: string }> = [];

  for (const item of yieldNodes) {
    const effIr = await analyzeEffectExpr(item.inner, ctx, shadowed, localServiceVars, extra);
    caps = mergeCaps(caps, effIr.caps);
    const tmpName = `__ak_anf${anfCounter++}`;
    outSteps.push({ kind: "YieldBind", declKind: "const", pattern: tmpName, effect: effIr });
    replacements.push({
      start: item.node.getStart(ctx.sf) - baseStart,
      end: item.node.getEnd() - baseStart,
      name: tmpName,
    });
  }

  replacements.sort((a, b) => a.start - b.start);
  let rebuilt = "";
  let cursor = 0;
  for (const r of replacements) {
    rebuilt += fullText.slice(cursor, r.start) + r.name;
    cursor = r.end;
  }
  rebuilt += fullText.slice(cursor);
  return { rewrittenExpr: rebuilt, caps };
}

async function analyzeGenStatements(
  stmts: ts.NodeArray<ts.Statement> | ReadonlyArray<ts.Statement>,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: Map<string, string>,
  extra?: AnalyzeEffectExtra,
): Promise<{ readonly steps: GenStep[]; readonly caps: EffectCaps }> {
  const steps: GenStep[] = [];
  let caps: EffectCaps = PURE_CAPS;

  for (const stmt of stmts) {
    // 1. Variable declaration: `const x = yield* eff;` or plain `const x = 1;`
    if (ts.isVariableStatement(stmt)) {
      const flags = stmt.declarationList.flags;
      const declKind: "const" | "let" | "var" =
        flags & ts.NodeFlags.Const ? "const" : flags & ts.NodeFlags.Let ? "let" : "var";

      const hasAnyYield = stmt.declarationList.declarations.some((d) => d.initializer && containsYield(d.initializer));
      if (!hasAnyYield) {
        // Check if this is a gen-local Effect thunk (`const eff = Effect.succeed(1)...`) or
        // gen-local Effect-returning arrow (`const fn = (x) => Effect.succeed(x)`)
        if (declKind === "const" && stmt.declarationList.declarations.length === 1) {
          const single = stmt.declarationList.declarations[0]!;
          if (ts.isIdentifier(single.name) && single.initializer) {
            const localName = single.name.text;
            const initU = unwrapParens(single.initializer);
            // Case A: local Effect-returning arrow function
            if ((ts.isArrowFunction(initU) || ts.isFunctionExpression(initU)) && !initU.asteriskToken) {
              const bExpr = extractCallbackExprBody({ body: initU.body });
              if (bExpr) {
                try {
                  const fnIr = await analyzeEffectExpr(
                    bExpr,
                    ctx,
                    extendShadowedScope(initU, shadowed),
                    localServiceVars,
                    { ...extra, disallowSelfName: localName },
                  );
                  const varName = `__ak_lt_${localName}_${anfCounter++}`;
                  const params = initU.parameters.map((p) => exprText(ctx, p.name));
                  steps.push({ kind: "LocalThunk", varName, params, effect: fnIr });
                  const nextLocal = new Map(extra?.localCompiled ?? []);
                  nextLocal.set(localName, { varName, isThunk: false, caps: fnIr.caps });
                  extra = { ...extra, localCompiled: nextLocal };
                  continue;
                } catch {
                  // Regular non-Effect arrow function
                }
              }
            }
            // Case B: local lazy Effect thunk (`const program = Effect.succeed(1)...`)
            try {
              const effIr = await analyzeEffectExpr(initU, ctx, shadowed, localServiceVars, {
                ...extra,
                disallowSelfName: localName,
              });
              const varName = `__ak_lt_${localName}_${anfCounter++}`;
              steps.push({ kind: "LocalThunk", varName, params: [], effect: effIr });
              const nextLocal = new Map(extra?.localCompiled ?? []);
              nextLocal.set(localName, { varName, isThunk: true, caps: effIr.caps });
              extra = { ...extra, localCompiled: nextLocal };
              continue;
            } catch {
              // Regular non-Effect value
            }
          }
        }
        steps.push({ kind: "RawStmt", code: exprText(ctx, stmt) });
        continue;
      }

      for (const decl of stmt.declarationList.declarations) {
        const yExpr = asYieldStar(decl.initializer);
        if (yExpr) {
          const effIr = await analyzeEffectExpr(yExpr, ctx, shadowed, localServiceVars, extra);
          caps = mergeCaps(caps, effIr.caps);
          // Track service variable binding: `const db = yield* Db`
          if (effIr.kind === "Service" && ts.isIdentifier(decl.name)) {
            localServiceVars.set(decl.name.text, effIr.tag);
          }
          steps.push({
            kind: "YieldBind",
            declKind,
            pattern: exprText(ctx, decl.name),
            effect: effIr,
          });
        } else if (decl.initializer && containsYield(decl.initializer)) {
          const hoisted = await hoistInlineYields(decl.initializer, ctx, shadowed, localServiceVars, extra, steps);
          caps = mergeCaps(caps, hoisted.caps);
          steps.push({ kind: "RawStmt", code: `${declKind} ${exprText(ctx, decl.name)} = ${hoisted.rewrittenExpr};` });
        } else {
          const initPart = decl.initializer ? ` = ${exprText(ctx, decl.initializer)}` : "";
          steps.push({ kind: "RawStmt", code: `${declKind} ${exprText(ctx, decl.name)}${initPart};` });
        }
      }
      continue;
    }

    // 2. Expression statement: `yield* eff;` or `x = yield* eff;` or plain stmt
    if (ts.isExpressionStatement(stmt)) {
      const yDirect = asYieldStar(stmt.expression);
      if (yDirect) {
        const effIr = await analyzeEffectExpr(yDirect, ctx, shadowed, localServiceVars, extra);
        caps = mergeCaps(caps, effIr.caps);
        steps.push({ kind: "YieldExpr", effect: effIr });
        continue;
      }
      if (
        ts.isBinaryExpression(stmt.expression) &&
        ASSIGN_OPS.has(stmt.expression.operatorToken.kind)
      ) {
        const yRhs = asYieldStar(stmt.expression.right);
        if (yRhs) {
          const effIr = await analyzeEffectExpr(yRhs, ctx, shadowed, localServiceVars, extra);
          caps = mergeCaps(caps, effIr.caps);
          steps.push({
            kind: "YieldAssign",
            target: exprText(ctx, stmt.expression.left),
            op: exprText(ctx, stmt.expression.operatorToken),
            effect: effIr,
          });
          continue;
        }
      }
      if (containsYield(stmt.expression)) {
        const hoisted = await hoistInlineYields(stmt.expression, ctx, shadowed, localServiceVars, extra, steps);
        caps = mergeCaps(caps, hoisted.caps);
        steps.push({ kind: "RawStmt", code: `${hoisted.rewrittenExpr};` });
        continue;
      }
      steps.push({ kind: "RawStmt", code: exprText(ctx, stmt) });
      continue;
    }

    // 3. Return statement: `return yield* eff;` or `return expr;`
    if (ts.isReturnStatement(stmt)) {
      const yRet = asYieldStar(stmt.expression);
      if (yRet) {
        const effIr = await analyzeEffectExpr(yRet, ctx, shadowed, localServiceVars, extra);
        caps = mergeCaps(caps, effIr.caps);
        steps.push({ kind: "YieldReturn", effect: effIr });
        continue;
      }
      if (stmt.expression && containsYield(stmt.expression)) {
        const hoisted = await hoistInlineYields(stmt.expression, ctx, shadowed, localServiceVars, extra, steps);
        caps = mergeCaps(caps, hoisted.caps);
        steps.push({ kind: "ReturnExpr", expr: hoisted.rewrittenExpr });
        continue;
      }
      // If returning an object literal inside Layer.effect(Svc, Effect.gen(...)), compile service methods too!
      if (stmt.expression && extra?.serviceImplTag && extra.emitEffectBodyFn) {
        const compiledObj = await emitCompiledServiceObjectExpr(
          extra.serviceImplTag,
          stmt.expression,
          ctx,
          shadowed,
          localServiceVars,
          extra.emitEffectBodyFn,
        );
        steps.push({ kind: "ReturnExpr", expr: compiledObj });
        continue;
      }
      steps.push({
        kind: "ReturnExpr",
        expr: stmt.expression ? exprText(ctx, stmt.expression) : null,
      });
      continue;
    }

    // 4. If / Else statement (supports yield* inside branches!)
    if (ts.isIfStatement(stmt)) {
      if (containsYield(stmt.expression)) {
        throw new AlloyEffectUnsupportedError("yield* inside if condition not yet supported");
      }
      const thenStmts = ts.isBlock(stmt.thenStatement) ? stmt.thenStatement.statements : [stmt.thenStatement];
      const thenRes = await analyzeGenStatements(thenStmts, ctx, extendShadowedScope(stmt.thenStatement, shadowed), new Map(localServiceVars), extra);
      caps = mergeCaps(caps, thenRes.caps);

      let elseSteps: ReadonlyArray<GenStep> | null = null;
      if (stmt.elseStatement) {
        const elseStmts = ts.isBlock(stmt.elseStatement) ? stmt.elseStatement.statements : [stmt.elseStatement];
        const elseRes = await analyzeGenStatements(elseStmts, ctx, extendShadowedScope(stmt.elseStatement, shadowed), new Map(localServiceVars), extra);
        caps = mergeCaps(caps, elseRes.caps);
        elseSteps = elseRes.steps;
      }

      steps.push({
        kind: "If",
        cond: exprText(ctx, stmt.expression),
        thenSteps: thenRes.steps,
        elseSteps,
      });
      continue;
    }

    // 5. For / ForOf / ForIn / While loops (supports yield* inside loop body!)
    if (ts.isForStatement(stmt) || ts.isForOfStatement(stmt) || ts.isForInStatement(stmt) || ts.isWhileStatement(stmt)) {
      const headerHasYield = ts.isForStatement(stmt)
        ? (stmt.initializer !== undefined && containsYield(stmt.initializer)) ||
          (stmt.condition !== undefined && containsYield(stmt.condition)) ||
          (stmt.incrementor !== undefined && containsYield(stmt.incrementor))
        : containsYield(stmt.expression);
      if (headerHasYield) {
        throw new AlloyEffectUnsupportedError("yield* inside loop header not yet supported");
      }
      const bodyStart = stmt.statement.getStart(ctx.sf);
      const header = ctx.source.slice(stmt.getStart(ctx.sf), bodyStart).trim();
      const bodyStmts = ts.isBlock(stmt.statement) ? stmt.statement.statements : [stmt.statement];
      const loopShadowed = extendShadowedScope(stmt.statement, extendShadowedScope(stmt, shadowed));
      const bodyRes = await analyzeGenStatements(bodyStmts, ctx, loopShadowed, new Map(localServiceVars), extra);
      caps = mergeCaps(caps, bodyRes.caps);
      steps.push({ kind: "Loop", header, bodySteps: bodyRes.steps });
      continue;
    }

    // 5b. Try / Catch / Finally inside Effect.gen
    if (ts.isTryStatement(stmt)) {
      const tryRes = await analyzeGenStatements(stmt.tryBlock.statements, ctx, extendShadowedScope(stmt.tryBlock, shadowed), new Map(localServiceVars), extra);
      caps = mergeCaps(caps, tryRes.caps);
      let catchParam: string | null = null;
      let catchSteps: ReadonlyArray<GenStep> | null = null;
      if (stmt.catchClause) {
        catchParam = stmt.catchClause.variableDeclaration ? exprText(ctx, stmt.catchClause.variableDeclaration.name) : null;
        const cRes = await analyzeGenStatements(
          stmt.catchClause.block.statements,
          ctx,
          extendShadowedScope(stmt.catchClause.block, extendShadowedScope(stmt.catchClause, shadowed)),
          new Map(localServiceVars),
          extra,
        );
        caps = mergeCaps(caps, cRes.caps);
        catchSteps = cRes.steps;
      }
      let finallySteps: ReadonlyArray<GenStep> | null = null;
      if (stmt.finallyBlock) {
        // Audit #7 D7-9: In native Effect.gen, `yield* Effect.fail(...)` suspends the generator without
        // ever calling `.return()`, so a JS `finally` block does NOT run on typed Failure (only on normal exit / throw).
        if (caps.canFail) {
          throw new AlloyEffectUnsupportedError("try/finally containing fallible yield* requires native Effect.gen suspension");
        }
        const fRes = await analyzeGenStatements(
          stmt.finallyBlock.statements,
          ctx,
          extendShadowedScope(stmt.finallyBlock, shadowed),
          new Map(localServiceVars),
          extra,
        );
        caps = mergeCaps(caps, fRes.caps);
        finallySteps = fRes.steps;
      }
      steps.push({ kind: "TryBlock", trySteps: tryRes.steps, catchParam, catchSteps, finallySteps });
      continue;
    }

    // 6. Any other statement without yield* passes through raw
    if (containsYield(stmt)) {
      throw new AlloyEffectUnsupportedError(`Unsupported yield* inside ${ts.SyntaxKind[stmt.kind]}`);
    }
    steps.push({ kind: "RawStmt", code: exprText(ctx, stmt) });
  }

  return { steps, caps };
}
