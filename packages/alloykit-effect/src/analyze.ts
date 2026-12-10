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
  | "pipe";

export interface EffectImportMap {
  /** local identifier -> canonical Effect namespace or `pipe` */
  readonly bindings: Map<string, EffectNamespace>;
  /** Local identifiers bound to ambient fiber/runtime namespaces (Fiber, Clock, Scheduler, etc.) */
  readonly fiberAmbientBindings: Set<string>;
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
  pipe: "pipe",
};

export function collectEffectImports(sf: ts.SourceFile): EffectImportMap {
  const raw = collectImportBindings(sf);
  const bindings = new Map<string, EffectNamespace>();
  const fiberAmbientBindings = new Set<string>();
  let hasEffectImports = false;

  for (const [localName, b] of raw.entries()) {
    if (b.moduleSpecifier === "effect" || b.moduleSpecifier === "effect/testing") {
      hasEffectImports = true;
      const mapped = NAMED_TO_NS[b.importedName];
      if (mapped) bindings.set(localName, mapped);
      if (FIBER_AMBIENT_EXPORTS.has(b.importedName)) fiberAmbientBindings.add(localName);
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
    }
  }

  return { bindings, fiberAmbientBindings, hasEffectImports };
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

    if (member === "provide" && u.arguments.length === 2) {
      const target = await analyzeLayerExpr(u.arguments[0]!, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      const dep = await analyzeLayerExpr(u.arguments[1]!, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      const provided = layerProvidedTags(dep);
      const caps = mergeCaps(dep.caps, removeServices(target.caps, provided));
      return { kind: "LayerProvide", id, target, dependency: dep, caps };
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
    if (member === "provide" && s.arguments.length === 1) {
      const dep = await analyzeLayerExpr(s.arguments[0]!, ctx, shadowed, emitEffectBodyFn, localServiceVars);
      const provided = layerProvidedTags(dep);
      const caps = mergeCaps(dep.caps, removeServices(target.caps, provided));
      return { kind: "LayerProvide", id: `L${ctx.layerIdCounter++}`, target, dependency: dep, caps };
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

export interface AnalyzeEffectExtra {
  readonly serviceImplTag?: string;
  readonly emitEffectBodyFn?: (ir: EffectIR, envVar: string) => string;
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

  // 1. Direct service tag yield: `yield* Db`
  if (ts.isIdentifier(u) && !shadowed.has(u.text)) {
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
      const liveSchema = await evaluateExpressionSlice(ctx.sf, ctx.source, ctx.filePath, outer.arguments[0]!);
      const validatorCode = compileEffectV4Schema(liveSchema, ctx.schemaHelpers);
      return {
        kind: "SchemaDecode",
        validatorCode,
        inputExpr: exprText(ctx, u.arguments[0]!),
        caps: { isAsync: false, canFail: true, canDie: false, services: new Set() },
      };
    }
  }

  // 6. Calling a compiled module-level Effect helper function: `getUser(id)`
  const callee = unwrapParens(u.expression);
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

    case "die":
      if (u.arguments.length !== 1) throw new AlloyEffectUnsupportedError("Effect.die expects 1 arg");
      return {
        kind: "Die",
        expr: exprText(ctx, u.arguments[0]!),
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
      const arr = unwrapParens(u.arguments[0]!);
      if (!ts.isArrayLiteralExpression(arr)) {
        throw new AlloyEffectUnsupportedError("Effect.all currently requires array literal");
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
      const items: EffectIR[] = [];
      let caps = PURE_CAPS;
      for (const el of arr.elements) {
        if (ts.isSpreadElement(el) || ts.isOmittedExpression(el)) {
          throw new AlloyEffectUnsupportedError("Effect.all spread elements unsupported");
        }
        const itemIr = await analyzeEffectExpr(el, ctx, shadowed, localServiceVars, extra);
        items.push(itemIr);
        caps = mergeCaps(caps, itemIr.caps);
      }
      return { kind: "All", items, concurrent, caps };
    }

    // Data-first combinators: Effect.map(eff, f), Effect.flatMap(eff, f), etc.
    case "map":
    case "flatMap":
    case "andThen":
    case "tap":
    case "mapError":
    case "catch":
    case "catchAll":
    case "catchTag":
    case "catchTags":
    case "catchDefect":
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

async function applyEffectPipeStep(
  target: EffectIR,
  step: ts.Expression,
  ctx: ModuleAnalysisContext,
  shadowed: ReadonlySet<string>,
  localServiceVars: ReadonlyMap<string, string>,
  extra?: AnalyzeEffectExtra,
): Promise<EffectIR> {
  const s = unwrapParens(step);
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
    case "map": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.map expects 1 arg");
      return {
        kind: "Map",
        inner: target,
        fnExpr: exprText(ctx, args[0]!),
        caps: { ...target.caps, canDie: true },
      };
    }

    case "mapError": {
      if (args.length !== 1) throw new AlloyEffectUnsupportedError("Effect.mapError expects 1 arg");
      return {
        kind: "MapError",
        inner: target,
        fnExpr: exprText(ctx, args[0]!),
        caps: { ...target.caps, canDie: target.caps.canDie || target.caps.canFail },
      };
    }

    case "flatMap":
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
          throw new AlloyEffectUnsupportedError(
            `Nested yield* inside complex expression not yet supported: ${exprText(ctx, decl).slice(0, 80)}`,
          );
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
      if (containsYield(stmt)) {
        throw new AlloyEffectUnsupportedError(`Unsupported nested yield* in statement: ${exprText(ctx, stmt).slice(0, 80)}`);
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
        throw new AlloyEffectUnsupportedError(`Unsupported nested yield* in return: ${exprText(ctx, stmt).slice(0, 80)}`);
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
      const bodyStart = stmt.statement.getStart(ctx.sf);
      const header = ctx.source.slice(stmt.getStart(ctx.sf), bodyStart).trim();
      const bodyStmts = ts.isBlock(stmt.statement) ? stmt.statement.statements : [stmt.statement];
      const loopShadowed = extendShadowedScope(stmt.statement, extendShadowedScope(stmt, shadowed));
      const bodyRes = await analyzeGenStatements(bodyStmts, ctx, loopShadowed, new Map(localServiceVars), extra);
      caps = mergeCaps(caps, bodyRes.caps);
      steps.push({ kind: "Loop", header, bodySteps: bodyRes.steps });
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
