/**
 * Source-to-source EffectTS bundle-time compiler.
 *
 * Orchestrates:
 *  1. Top-level declaration analysis (Services, TaggedErrors, Schemas, Layers, Effect helpers/thunks)
 *  2. Call-site lowering (Effect.runSync/runPromise/Exit, Match.value, Schema.decodeUnknownSync/is)
 *  3. Emission of minimal used runtime imports + compiled helper functions
 *  4. Iterative dead declaration and dead `effect` import pruning
 */

import ts from "typescript";
import {
  applyTextEdits,
  evaluateExpressionSlice,
  extendShadowedScope,
  isExportedStatement,
  pickSafePrefix,
  pruneDeadCode,
  type OptimizePreset,
  type TextEdit,
  type UnsupportedBehavior,
} from "@alloykit/core";
import {
  analyzeEffectExpr,
  analyzeGenBody,
  analyzeLayerExpr,
  collectEffectImports,
  isNsMember,
  matchServiceClass,
  matchTaggedErrorClass,
  tryAnalyzeMatchExpr,
  type CompiledHelperDecl,
  type ModuleAnalysisContext,
} from "./analyze.js";
import {
  emitEffectBody,
  emitEffectThunk,
  emitManagedRuntimeInit,
  emitMatchExpr,
  type CodegenContext,
  type RuntimeNames,
} from "./codegen.js";
import { tryEmitCpsGenBody } from "./cps.js";
import { populateCrossFileBindings } from "./module-graph.js";
import { AlloyEffectUnsupportedError, layerProvidedTags, type EffectIR, type LayerIR } from "./ir.js";
import { compileEffectV4Schema } from "./schema-v4.js";

export interface EffectDiagnostic {
  readonly filePath: string;
  readonly kind: "compiled" | "fallback";
  readonly site: string;
  readonly reason?: string;
}

export interface EffectTransformOptions {
  /** Optimization preset (default: "balanced"). */
  readonly optimize?: OptimizePreset;
  /** Extra module resolution paths forwarded to build-time Effect Schema evaluation. */
  readonly nodePaths?: ReadonlyArray<string>;
  /**
   * How to handle Effect sites that require fiber runtime or unsupported ops:
   * - "fallback" (default): keep that call site on native `effect`
   * - "warn": log warning and keep on native `effect`
   * - "error": throw AlloyEffectUnsupportedError
   */
  readonly onUnsupported?: UnsupportedBehavior;
  /** Runtime specifier emitted in compiled output (default: "@alloykit/effect/runtime"). */
  readonly runtimeSpecifier?: string;
  /** Optional telemetry callback invoked for every compiled or fallback site. */
  readonly onDiagnostic?: (diag: EffectDiagnostic) => void;
  /**
   * When true, also compile fiber-free Effect expressions returned from `it.effect(...)` /
   * `it.live(...)` callbacks and bridge the compiled result back into `Effect.suspend` so
   * upstream Effect test suites exercise the AOT compiler directly.
   */
  readonly bridgeTestEffects?: boolean;
}

export interface TransformResult {
  readonly code: string;
  readonly compiledCount: number;
  readonly fallbackCount: number;
}

function unwrapParens(node: ts.Expression): ts.Expression {
  let cur = node;
  while (ts.isParenthesizedExpression(cur) || ts.isAsExpression(cur) || ts.isSatisfiesExpression(cur)) {
    cur = cur.expression;
  }
  return cur;
}

function isEffectModuleSpecifier(spec: string): boolean {
  return spec === "effect" || spec.startsWith("effect/");
}

/** Check if an expression looks like a pure Schema constructor (`Schema.*`). */
function looksLikeSchemaExpr(expr: ts.Expression, ctx: ModuleAnalysisContext): boolean {
  let found = false;
  const visit = (n: ts.Node) => {
    if (found) return;
    if (ts.isPropertyAccessExpression(n) && ts.isIdentifier(n.expression)) {
      if (ctx.imports.bindings.get(n.expression.text) === "Schema") {
        found = true;
        return;
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(expr);
  return found;
}

/**
 * Transform a TypeScript/JavaScript source file, compiling fiber-free EffectTS
 * programs to zero-overhead, zero-`eval` JS and pruning unused `effect` imports.
 * Returns `null` if the file contains no Effect imports or nothing was transformed.
 */
export async function transformEffectSource(
  source: string,
  filePath: string,
  options: EffectTransformOptions = {},
): Promise<TransformResult | null> {
  if (
    !source.includes("effect") &&
    !source.includes("@effect/") &&
    !source.includes("@alloykit/effect")
  ) {
    return null;
  }

  const onUnsupported: UnsupportedBehavior = options.onUnsupported ?? "fallback";
  const runtimeSpecifier = options.runtimeSpecifier ?? "@alloykit/effect/runtime";

  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.ESNext, true);
  const imports = collectEffectImports(sf);
  if (!imports.hasEffectImports) return null;

  const prefix = pickSafePrefix(source, "__ak_");
  const rt: RuntimeNames = {
    fail: `${prefix}fail`,
    die: `${prefix}die`,
    isFail: `${prefix}isFail`,
    unwrapDie: `${prefix}unwrapDie`,
    runSync: `${prefix}runSync`,
    runSyncExit: `${prefix}runSyncExit`,
    runPromise: `${prefix}runPromise`,
    runPromiseExit: `${prefix}runPromiseExit`,
    taggedError: `${prefix}taggedError`,
    schemaFail: `${prefix}schemaFail`,
    schemaThrow: `${prefix}schemaThrow`,
    unknownError: `${prefix}unknownError`,
    makeStandardSchema: `${prefix}makeStandardSchema`,
  };
  const exitIsSuccessName = `${prefix}exitIsSuccess`;
  const exitIsFailureName = `${prefix}exitIsFailure`;

  const usedRuntime = new Set<keyof RuntimeNames>();
  let usedExitIsSuccess = false;
  let usedExitIsFailure = false;

  let nativeExitNs: string | null = null;
  let nativeEffectNs: string | null = null;
  for (const [loc, ns] of imports.bindings) {
    if (ns === "Effect" && nativeEffectNs === null) nativeEffectNs = loc;
    if (options.bridgeTestEffects && ns === "Exit" && nativeExitNs === null) nativeExitNs = loc;
  }

  const cgCtx: CodegenContext = {
    rt,
    envVar: `${prefix}env`,
    usedRuntime,
    nativeExitNs,
    varCounter: 0,
  };

  const schemaHelpers = {
    failExpr: (pathExpr: string, msgLit: string) => {
      usedRuntime.add("schemaFail");
      return `${rt.schemaFail}(${pathExpr}, ${msgLit})`;
    },
    isFailExpr: (v: string) => {
      usedRuntime.add("isFail");
      return `${rt.isFail}(${v})`;
    },
  };

  const ctx: ModuleAnalysisContext = {
    sf,
    source,
    filePath,
    imports,
    schemaHelpers,
    ...(options.nodePaths ? { nodePaths: options.nodePaths } : {}),
    services: new Map(),
    serviceMethods: new Map(),
    layers: new Map(),
    helpers: new Map(),
    prunableBindings: new Set(),
    layerIdCounter: 0,
  };

  const emitBodyFn = (ir: EffectIR, envVar: string) => emitEffectBody(ir, cgCtx, envVar);

  const edits: TextEdit[] = [];
  let compiledCount = 0;
  let fallbackCount = 0;

  // ── Pass 0.5: Cross-file specialization for relative imports (Context.Service & self-contained Layers) ──
  const crossFileSpecifiers = await populateCrossFileBindings(sf, filePath, ctx, emitBodyFn);

  // ── Pass 1: Collect declarations (top-level AND function-block-local Layers / Effect helpers) ──

  const localPrunableStmts: Array<{ readonly stmt: ts.Statement; readonly name: string; readonly compiledDecl?: string }> = [];
  const managedRuntimes = new Map<string, { readonly layer: LayerIR; readonly provided: ReadonlySet<string>; readonly isAsyncLayer: boolean; readonly compiledVar: string; readonly stmt: ts.Statement }>();
  const candidateTaggedErrors: Array<{ readonly start: number; readonly end: number; readonly tag: string }> = [];

  async function registerBindingStatement(
    stmt: ts.Statement,
    isTopLevel: boolean,
    shadowed: ReadonlySet<string>,
    targetCtx: ModuleAnalysisContext = ctx,
    fnLocalNames?: Set<string>,
  ): Promise<void> {
    if (isTopLevel && ts.isClassDeclaration(stmt)) {
      const svc = matchServiceClass(stmt, ctx);
      if (svc) {
        ctx.services.set(svc.className, svc.tag);
        if (!isExportedStatement(stmt)) ctx.prunableBindings.add(svc.className);
        return;
      }
      const errCls = matchTaggedErrorClass(stmt, ctx);
      if (errCls && !imports.usesStructuralEqual && !isExportedStatement(stmt)) {
        candidateTaggedErrors.push({
          start: errCls.heritageNode.getStart(sf),
          end: errCls.heritageNode.getEnd(),
          tag: errCls.tag,
        });
        return;
      }
    }

    if (ts.isVariableStatement(stmt) && stmt.declarationList.declarations.length === 1) {
      const decl = stmt.declarationList.declarations[0]!;
      if (!ts.isIdentifier(decl.name) || !decl.initializer) return;
      const name = decl.name.text;
      const init = unwrapParens(decl.initializer);

      if (isTopLevel && !isExportedStatement(stmt) && looksLikeSchemaExpr(init, ctx)) {
        ctx.prunableBindings.add(name);
      }

      // ManagedRuntime.make(AppLive) declaration
      if (
        isTopLevel &&
        ts.isCallExpression(init) &&
        isNsMember(init.expression, "ManagedRuntime", "make", ctx, shadowed) &&
        init.arguments.length === 1
      ) {
        try {
          const layerIr = await analyzeLayerExpr(init.arguments[0]!, ctx, shadowed, emitBodyFn, new Map());
          const compiledVar = `${prefix}mrt_${name}`;
          managedRuntimes.set(name, {
            layer: layerIr,
            provided: layerProvidedTags(layerIr),
            isAsyncLayer: layerIr.caps.isAsync,
            compiledVar,
            stmt,
          });
          if (!isExportedStatement(stmt)) ctx.prunableBindings.add(name);
          return;
        } catch {
          // Unsupported Layer inside ManagedRuntime -> leave on native ManagedRuntime
        }
      }

      // Layer declaration
      try {
        const layerIr = await analyzeLayerExpr(init, targetCtx, shadowed, emitBodyFn, new Map(), name);
        targetCtx.layers.set(name, layerIr);
        if (isTopLevel && !isExportedStatement(stmt)) ctx.prunableBindings.add(name);
        else if (!isTopLevel) {
          fnLocalNames?.add(name);
          localPrunableStmts.push({ stmt, name });
        }
        return;
      } catch {
        // Not a Layer expression
      }

      // Effect.fn("name")(function* (args) { ... }) / Effect.fnUntraced(function* (args) { ... })
      const directFnGen =
        ts.isCallExpression(init) &&
        (isNsMember(init.expression, "Effect", "fnUntraced", ctx, shadowed) ||
          isNsMember(init.expression, "Effect", "fnUntracedEager", ctx, shadowed)) &&
        init.arguments.length === 1
          ? unwrapParens(init.arguments[0]!)
          : null;
      const namedFnGen =
        ts.isCallExpression(init) &&
        ts.isCallExpression(unwrapParens(init.expression)) &&
        isNsMember((unwrapParens(init.expression) as ts.CallExpression).expression, "Effect", "fn", ctx, shadowed) &&
        init.arguments.length === 1
          ? unwrapParens(init.arguments[0]!)
          : null;
      const fnGenCandidate = directFnGen ?? namedFnGen;
      if (fnGenCandidate && ts.isFunctionExpression(fnGenCandidate) && fnGenCandidate.asteriskToken) {
        const genArg = fnGenCandidate;
        {
          if (true) {
            try {
              const params = genArg.parameters.map((p) => source.slice(p.name.getStart(sf), p.name.getEnd()));
              const bodyIr = await analyzeGenBody(genArg.body, targetCtx, extendShadowedScope(genArg, shadowed), new Map(), {
                emitEffectBodyFn: emitBodyFn,
                disallowSelfName: name,
              });
              const compiledName = isTopLevel ? `${prefix}fn_${name}` : `${prefix}lfn_${name}_${stmt.getStart(sf)}`;
              targetCtx.helpers.set(name, { name, compiledName, params, bodyIr, isThunk: false, stmt });
              if (isTopLevel && !isExportedStatement(stmt)) ctx.prunableBindings.add(name);
              else if (!isTopLevel) {
                fnLocalNames?.add(name);
                const needsEnv = bodyIr.caps.services.size > 0;
                const asyncKw = bodyIr.caps.isAsync ? "async " : "";
                const fullParams = needsEnv ? [...params, cgCtx.envVar] : params;
                const bodyJs = emitEffectBody(bodyIr, cgCtx);
                localPrunableStmts.push({
                  stmt,
                  name,
                  compiledDecl: `const ${compiledName} = ${asyncKw}(${fullParams.join(", ")}) => {\n${bodyJs}\n};`,
                });
              }
              return;
            } catch {
              // Unsupported Effect.fn body
            }
          }
        }
      }

      // Effect-returning arrow/function helper
      if ((ts.isArrowFunction(init) || ts.isFunctionExpression(init)) && !init.asteriskToken) {
        let bodyExpr: ts.Expression | null = null;
        if (!ts.isBlock(init.body)) bodyExpr = init.body;
        else if (
          init.body.statements.length === 1 &&
          ts.isReturnStatement(init.body.statements[0]!) &&
          init.body.statements[0]!.expression
        ) {
          bodyExpr = init.body.statements[0]!.expression;
        }
        if (bodyExpr) {
          try {
            const bodyIr = await analyzeEffectExpr(
              bodyExpr,
              targetCtx,
              extendShadowedScope(init, shadowed),
              new Map(),
              { emitEffectBodyFn: emitBodyFn, disallowSelfName: name },
            );
            const params = init.parameters.map((p) => source.slice(p.name.getStart(sf), p.name.getEnd()));
            const compiledName = isTopLevel ? `${prefix}fn_${name}` : `${prefix}lfn_${name}_${stmt.getStart(sf)}`;
            targetCtx.helpers.set(name, { name, compiledName, params, bodyIr, isThunk: false, stmt });
            if (isTopLevel && !isExportedStatement(stmt)) ctx.prunableBindings.add(name);
            else if (!isTopLevel) {
              fnLocalNames?.add(name);
              const needsEnv = bodyIr.caps.services.size > 0;
              const asyncKw = bodyIr.caps.isAsync ? "async " : "";
              const fullParams = needsEnv ? [...params, cgCtx.envVar] : params;
              const bodyJs = emitEffectBody(bodyIr, cgCtx);
              localPrunableStmts.push({
                stmt,
                name,
                compiledDecl: `const ${compiledName} = ${asyncKw}(${fullParams.join(", ")}) => {\n${bodyJs}\n};`,
              });
            }
            return;
          } catch {
            // Regular function
          }
        }
      }

      // Lazy Effect thunk: `const inc = Effect.sync(...)`
      try {
        const bodyIr = await analyzeEffectExpr(init, targetCtx, shadowed, new Map(), {
          emitEffectBodyFn: emitBodyFn,
        });
        const compiledName = isTopLevel ? `${prefix}eff_${name}` : `${prefix}leff_${name}_${stmt.getStart(sf)}`;
        targetCtx.helpers.set(name, { name, compiledName, params: [], bodyIr, isThunk: true, stmt });
        if (isTopLevel && !isExportedStatement(stmt)) ctx.prunableBindings.add(name);
        else if (!isTopLevel) {
          fnLocalNames?.add(name);
          const needsEnv = bodyIr.caps.services.size > 0;
          const asyncKw = bodyIr.caps.isAsync ? "async " : "";
          const fullParams = needsEnv ? [cgCtx.envVar] : [];
          const bodyJs = emitEffectBody(bodyIr, cgCtx);
          localPrunableStmts.push({
            stmt,
            name,
            compiledDecl: `const ${compiledName} = ${asyncKw}(${fullParams.join(", ")}) => {\n${bodyJs}\n};`,
          });
        }
        return;
      } catch {
        // Not an Effect expression
      }
    }

    if (isTopLevel && ts.isFunctionDeclaration(stmt) && stmt.name && stmt.body && !stmt.asteriskToken) {
      if (
        stmt.body.statements.length === 1 &&
        ts.isReturnStatement(stmt.body.statements[0]!) &&
        stmt.body.statements[0]!.expression
      ) {
        try {
          const name = stmt.name.text;
          const bodyIr = await analyzeEffectExpr(
            stmt.body.statements[0]!.expression,
            ctx,
            extendShadowedScope(stmt, shadowed),
            new Map(),
            { emitEffectBodyFn: emitBodyFn },
          );
          const params = stmt.parameters.map((p) => source.slice(p.name.getStart(sf), p.name.getEnd()));
          ctx.helpers.set(name, {
            name,
            compiledName: `${prefix}fn_${name}`,
            params,
            bodyIr,
            isThunk: false,
            stmt,
          });
          if (!isExportedStatement(stmt)) ctx.prunableBindings.add(name);
        } catch {
          // Regular function
        }
      }
    }
  }

  // Audit #9 A9-1: Register top-level declarations first, then isolate each top-level
  // function's local Layers/helpers into its own lexical ModuleAnalysisContext so sibling
  // functions declaring the same local name never overwrite each other!
  for (const stmt of sf.statements) {
    await registerBindingStatement(stmt, true, new Set(), ctx);
  }
  const fnScopedCtxs = new Map<
    ts.FunctionDeclaration,
    { readonly ctx: ModuleAnalysisContext; readonly localNames: Set<string> }
  >();
  for (const stmt of sf.statements) {
    if (ts.isFunctionDeclaration(stmt) && stmt.body) {
      const fnShadowed = extendShadowedScope(stmt, new Set());
      const fnCtx: ModuleAnalysisContext = {
        ...ctx,
        layers: new Map(ctx.layers),
        helpers: new Map(ctx.helpers),
      };
      const fnLocalNames = new Set<string>();
      for (const inner of stmt.body.statements) {
        await registerBindingStatement(inner, false, fnShadowed, fnCtx, fnLocalNames);
      }
      fnScopedCtxs.set(stmt, { ctx: fnCtx, localNames: fnLocalNames });
    }
  }

  // ── Pass 2: Walk AST to find & rewrite boundary call sites ──

  const pendingCalls: Array<{
    readonly kind: "runSync" | "runSyncExit" | "runPromise" | "runPromiseExit" | "mrtRunSync" | "mrtRunSyncExit" | "mrtRunPromise" | "mrtRunPromiseExit" | "exitIsSuccess" | "exitIsFailure" | "match" | "schemaDecodeSync" | "schemaIs" | "schemaStandardV1" | "bridgeTestEffect" | "fusedGen" | "fusedFnUntraced";
    readonly node: ts.CallExpression;
    readonly shadowed: ReadonlySet<string>;
    readonly ownerFn?: ts.FunctionDeclaration | undefined;
    readonly bridgeExpr?: ts.Expression;
    readonly mrtName?: string;
    readonly disallowSelfName?: string | undefined;
  }> = [];
  const coveredSpans: Array<{ start: number; end: number }> = [];
  // Check conservatively whether any source call could construct a _Die sentinel (Effect.die / dieSync / orDie / orDieWith)
  const moduleMayConstructDie = /\b(die|dieSync|orDie|orDieWith)\b/.test(source);
  const isInsideCovered = (node: ts.Node) => {
    const s = node.getStart(sf);
    const e = node.getEnd();
    return coveredSpans.some((r) => s >= r.start && e <= r.end);
  };

  const walk = (node: ts.Node, shadowed: ReadonlySet<string>, ownerFn?: ts.FunctionDeclaration) => {
    if (ts.isTypeNode(node)) return;
    if (isInsideCovered(node)) return;

    const nextOwnerFn =
      ts.isFunctionDeclaration(node) && fnScopedCtxs.has(node) ? node : ownerFn;
    const ownerInfo = nextOwnerFn ? fnScopedCtxs.get(nextOwnerFn) : undefined;
    const callCtx = ownerInfo?.ctx ?? ctx;

    if (ts.isCallExpression(node)) {
      // Boundary Effect runners
      if (isNsMember(node.expression, "Effect", "runSync", callCtx, shadowed) && node.arguments.length === 1) {
        pendingCalls.push({ kind: "runSync", node, shadowed, ownerFn: nextOwnerFn });
        coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
        return;
      }
      if (isNsMember(node.expression, "Effect", "runSyncExit", callCtx, shadowed) && node.arguments.length === 1) {
        pendingCalls.push({ kind: "runSyncExit", node, shadowed, ownerFn: nextOwnerFn });
        coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
        return;
      }
      if (isNsMember(node.expression, "Effect", "runPromise", callCtx, shadowed) && node.arguments.length === 1) {
        pendingCalls.push({ kind: "runPromise", node, shadowed, ownerFn: nextOwnerFn });
        coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
        return;
      }
      if (isNsMember(node.expression, "Effect", "runPromiseExit", callCtx, shadowed) && node.arguments.length === 1) {
        pendingCalls.push({ kind: "runPromiseExit", node, shadowed, ownerFn: nextOwnerFn });
        coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
        return;
      }

      // ManagedRuntime instance runners: runtime.runSync(eff), runtime.runPromise(eff), etc.
      if (
        ts.isPropertyAccessExpression(node.expression) &&
        ts.isIdentifier(node.expression.expression) &&
        !shadowed.has(node.expression.expression.text) &&
        managedRuntimes.has(node.expression.expression.text) &&
        node.arguments.length === 1
      ) {
        const m = node.expression.name.text;
        if (m === "runSync" || m === "runSyncExit" || m === "runPromise" || m === "runPromiseExit") {
          const mrtKind = m === "runSync" ? "mrtRunSync" : m === "runSyncExit" ? "mrtRunSyncExit" : m === "runPromise" ? "mrtRunPromise" : "mrtRunPromiseExit";
          pendingCalls.push({ kind: mrtKind, node, shadowed, ownerFn: nextOwnerFn, mrtName: node.expression.expression.text });
          coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
          return;
        }
      }
      if (isNsMember(node.expression, "Exit", "isSuccess", callCtx, shadowed) && node.arguments.length === 1) {
        pendingCalls.push({ kind: "exitIsSuccess", node, shadowed, ownerFn: nextOwnerFn });
        coveredSpans.push({ start: node.expression.getStart(sf), end: node.expression.getEnd() });
        // Audit #7 D7-10: Still walk the argument so nested Effect.runSyncExit(prog) compiles cleanly!
        walk(node.arguments[0]!, shadowed, nextOwnerFn);
        return;
      }
      if (isNsMember(node.expression, "Exit", "isFailure", callCtx, shadowed) && node.arguments.length === 1) {
        pendingCalls.push({ kind: "exitIsFailure", node, shadowed, ownerFn: nextOwnerFn });
        coveredSpans.push({ start: node.expression.getStart(sf), end: node.expression.getEnd() });
        walk(node.arguments[0]!, shadowed, nextOwnerFn);
        return;
      }

      // Standalone Schema.toStandardSchemaV1(S) -> zero-dep Standard Schema v1 (~standard)!
      if (isNsMember(node.expression, "Schema", "toStandardSchemaV1", callCtx, shadowed) && node.arguments.length === 1) {
        pendingCalls.push({ kind: "schemaStandardV1", node, shadowed, ownerFn: nextOwnerFn });
        coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
        return;
      }

      // Standalone Schema.decodeUnknownSync(S)(raw) / Schema.is(S)(raw)
      if (ts.isCallExpression(unwrapParens(node.expression)) && node.arguments.length === 1) {
        const outer = unwrapParens(node.expression) as ts.CallExpression;
        if (isNsMember(outer.expression, "Schema", "decodeUnknownSync", callCtx, shadowed) && outer.arguments.length === 1) {
          pendingCalls.push({ kind: "schemaDecodeSync", node, shadowed, ownerFn: nextOwnerFn });
          coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
          return;
        }
        if (isNsMember(outer.expression, "Schema", "is", callCtx, shadowed) && outer.arguments.length === 1) {
          pendingCalls.push({ kind: "schemaIs", node, shadowed, ownerFn: nextOwnerFn });
          coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
          return;
        }
      }

      // Standalone library Effect.gen(function*() { ... }) & Effect.fnUntraced(function*(...args) { ... })
      // Fuses pure/failable sync generators into zero-generator Effect.sync / Effect.suspend leaves!
      if (nativeEffectNs !== null) {
        let selfName: string | undefined;
        let isInsidePrunable = false;
        if (ts.isVariableDeclaration(node.parent) && ts.isIdentifier(node.parent.name)) {
          selfName = node.parent.name.text;
        }
        for (let anc: ts.Node | undefined = node.parent; anc && !ts.isSourceFile(anc); anc = anc.parent) {
          if (
            ts.isVariableDeclaration(anc) &&
            ts.isIdentifier(anc.name) &&
            (ctx.prunableBindings.has(anc.name.text) || Boolean(ownerInfo?.localNames.has(anc.name.text)))
          ) {
            isInsidePrunable = true;
            break;
          }
          if (ts.isFunctionDeclaration(anc) && anc.name && ctx.prunableBindings.has(anc.name.text)) {
            isInsidePrunable = true;
            break;
          }
        }
        const isPrunableHelperInit = isInsidePrunable;

        if (
          !isPrunableHelperInit &&
          isNsMember(node.expression, "Effect", "gen", callCtx, shadowed) &&
          node.arguments.length === 1
        ) {
          const genArg = unwrapParens(node.arguments[0]!);
          if (ts.isFunctionExpression(genArg) && genArg.asteriskToken && genArg.parameters.length === 0) {
            pendingCalls.push({ kind: "fusedGen", node, shadowed, ownerFn: nextOwnerFn, disallowSelfName: selfName });
            coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
            return;
          }
        }

        if (
          !isPrunableHelperInit &&
          isNsMember(node.expression, "Effect", "fnUntraced", callCtx, shadowed) &&
          node.arguments.length === 1
        ) {
          const genArg = unwrapParens(node.arguments[0]!);
          if (ts.isFunctionExpression(genArg) && genArg.asteriskToken) {
            pendingCalls.push({ kind: "fusedFnUntraced", node, shadowed, ownerFn: nextOwnerFn, disallowSelfName: selfName });
            coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
            return;
          }
        }
      }

      // Match.value(x).pipe(...)
      const matchIr = tryAnalyzeMatchExpr(node, callCtx, shadowed);
      if (matchIr) {
        pendingCalls.push({ kind: "match", node, shadowed, ownerFn: nextOwnerFn });
        coveredSpans.push({ start: node.getStart(sf), end: node.getEnd() });
        return;
      }

      // Optional upstream test oracle bridge: it.effect("...", () => <Effect>) / it.live("...", () => <Effect>)
      if (
        options.bridgeTestEffects &&
        ts.isPropertyAccessExpression(node.expression) &&
        ts.isIdentifier(node.expression.expression) &&
        node.expression.expression.text === "it" &&
        (node.expression.name.text === "effect" || node.expression.name.text === "live") &&
        node.arguments.length >= 2
      ) {
        const fnArg = unwrapParens(node.arguments[1]!);
        if ((ts.isArrowFunction(fnArg) || ts.isFunctionExpression(fnArg)) && !fnArg.asteriskToken) {
          let bodyExpr: ts.Expression | null = null;
          if (!ts.isBlock(fnArg.body)) {
            bodyExpr = fnArg.body;
          } else if (
            fnArg.body.statements.length === 1 &&
            ts.isReturnStatement(fnArg.body.statements[0]!) &&
            fnArg.body.statements[0]!.expression
          ) {
            bodyExpr = fnArg.body.statements[0]!.expression;
          }
          if (bodyExpr) {
            pendingCalls.push({
              kind: "bridgeTestEffect",
              node,
              shadowed: extendShadowedScope(fnArg, shadowed),
              ownerFn: nextOwnerFn,
              bridgeExpr: bodyExpr,
            });
            coveredSpans.push({ start: bodyExpr.getStart(sf), end: bodyExpr.getEnd() });
            return;
          }
        }
      }
    }

    let nextShadowed = extendShadowedScope(node, shadowed);
    // Do not self-shadow THIS function's own local Layers/helpers inside its declaring block
    if (ts.isBlock(node) && node.parent && ts.isFunctionDeclaration(node.parent)) {
      const ownLocals = fnScopedCtxs.get(node.parent)?.localNames;
      if (ownLocals && ownLocals.size > 0) {
        const filtered = new Set(nextShadowed);
        for (const name of ownLocals) filtered.delete(name);
        nextShadowed = filtered;
      }
    }
    ts.forEachChild(node, (c) => walk(c, nextShadowed, nextOwnerFn));
  };

  for (const stmt of sf.statements) {
    walk(stmt, new Set(), undefined);
  }

  for (const call of pendingCalls) {
    const callCtx = call.ownerFn ? (fnScopedCtxs.get(call.ownerFn)?.ctx ?? ctx) : ctx;
    try {
      if (call.kind === "bridgeTestEffect") {
        if (!call.bridgeExpr) continue;
        const effIr = await analyzeEffectExpr(call.bridgeExpr, callCtx, call.shadowed, new Map(), {
          emitEffectBodyFn: emitBodyFn,
        });
        if (effIr.caps.services.size > 0 || effIr.caps.needsScope) {
          throw new AlloyEffectUnsupportedError(
            effIr.caps.needsScope
              ? "Unprovided Scope in bridged test"
              : `Unprovided Effect service(s) in bridged test: ${[...effIr.caps.services].join(", ")}`,
          );
        }
        // Find local binding name for Effect namespace
        let effectNsName: string | null = null;
        for (const [loc, ns] of imports.bindings) {
          if (ns === "Effect") {
            effectNsName = loc;
            break;
          }
        }
        if (!effectNsName) {
          throw new AlloyEffectUnsupportedError("No Effect binding available for bridge");
        }
        usedRuntime.add("isFail");
        usedRuntime.add("unwrapDie");
        const thunkJs = emitEffectThunk(effIr, cgCtx, false);
        const bridged = effIr.caps.isAsync
          ? `${effectNsName}.suspend(() => ${effectNsName}.flatMap(${effectNsName}.promise(() => (${thunkJs})().then((_r) => (${rt.isFail}(_r) ? { _k: 1, v: _r.e } : { _k: 0, v: _r }), (_d) => ({ _k: 2, v: ${rt.unwrapDie}(_d) }))), (_x) => (_x._k === 0 ? ${effectNsName}.succeed(_x.v) : _x._k === 1 ? ${effectNsName}.fail(_x.v) : ${effectNsName}.die(_x.v))))`
          : `${effectNsName}.suspend(() => { try { const _r = (${thunkJs})(); return ${rt.isFail}(_r) ? ${effectNsName}.fail(_r.e) : ${effectNsName}.succeed(_r); } catch (_d) { return ${effectNsName}.die(${rt.unwrapDie}(_d)); } })`;
        edits.push({
          start: call.bridgeExpr.getStart(sf),
          end: call.bridgeExpr.getEnd(),
          replacement: bridged,
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "bridgeTestEffect" });
        continue;
      }

      if (call.kind === "exitIsSuccess") {
        usedExitIsSuccess = true;
        edits.push({
          start: call.node.expression.getStart(sf),
          end: call.node.expression.getEnd(),
          replacement: exitIsSuccessName,
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: call.kind });
        continue;
      }

      if (call.kind === "exitIsFailure") {
        usedExitIsFailure = true;
        edits.push({
          start: call.node.expression.getStart(sf),
          end: call.node.expression.getEnd(),
          replacement: exitIsFailureName,
        });
        compiledCount++;
        continue;
      }

      if (call.kind === "match") {
        const matchIr = tryAnalyzeMatchExpr(call.node, callCtx, call.shadowed)!;
        edits.push({
          start: call.node.getStart(sf),
          end: call.node.getEnd(),
          replacement: emitMatchExpr(matchIr, cgCtx),
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: call.kind });
        continue;
      }

      if (call.kind === "schemaDecodeSync") {
        const outer = unwrapParens(call.node.expression) as ts.CallExpression;
        let validator: string;
        try {
          const liveSchema = await evaluateExpressionSlice(sf, source, filePath, outer.arguments[0]!, options.nodePaths);
          validator = compileEffectV4Schema(liveSchema, {
            failExpr: (pathExpr, msgLit) => {
              usedRuntime.add("schemaThrow");
              return `${rt.schemaThrow}(${pathExpr}, ${msgLit})`;
            },
            isFailExpr: (v) => {
              usedRuntime.add("isFail");
              return `${rt.isFail}(${v})`;
            },
          });
        } catch (err) {
          throw new AlloyEffectUnsupportedError(`Schema compile fallback: ${err instanceof Error ? err.message : String(err)}`);
        }
        const inputText = source.slice(call.node.arguments[0]!.getStart(sf), call.node.arguments[0]!.getEnd());
        edits.push({
          start: call.node.getStart(sf),
          end: call.node.getEnd(),
          replacement: `(${validator})(${inputText})`,
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: call.kind });
        continue;
      }

      if (call.kind === "fusedGen") {
        if (nativeEffectNs === null) continue;
        const genArg = unwrapParens(call.node.arguments[0]!) as ts.FunctionExpression;
        let replacement: string | null = null;
        let diagSite = "fusedGen";
        try {
          const effIr = await analyzeGenBody(
            genArg.body,
            callCtx,
            extendShadowedScope(genArg, call.shadowed),
            new Map(),
            { emitEffectBodyFn: emitBodyFn, ...(call.disallowSelfName ? { disallowSelfName: call.disallowSelfName } : {}) },
          );
          if (
            !effIr.caps.isAsync &&
            effIr.caps.services.size === 0 &&
            !/\bthis\b/.test(source.slice(genArg.body.getStart(sf), genArg.body.getEnd()))
          ) {
            const bodyJs = emitEffectBody(effIr, cgCtx);
            if (!effIr.caps.canFail && !effIr.caps.canDie) {
              replacement = `${nativeEffectNs}.sync(() => {\n${bodyJs}\n})`;
            } else if (!effIr.caps.canFail) {
              usedRuntime.add("unwrapDie");
              replacement = `${nativeEffectNs}.suspend(() => { try { return ${nativeEffectNs}.succeed((() => {\n${bodyJs}\n})()); } catch (__ak_d) { return ${nativeEffectNs}.die(${rt.unwrapDie}(__ak_d)); } })`;
            } else {
              usedRuntime.add("isFail");
              usedRuntime.add("unwrapDie");
              replacement = `${nativeEffectNs}.suspend(() => { let __ak_r; try { __ak_r = (() => {\n${bodyJs}\n})(); } catch (__ak_d) { return ${nativeEffectNs}.die(${rt.unwrapDie}(__ak_d)); } return ${rt.isFail}(__ak_r) ? ${nativeEffectNs}.fail(__ak_r.e) : ${nativeEffectNs}.succeed(__ak_r); })`;
            }
          }
        } catch (err) {
          if (!(err instanceof AlloyEffectUnsupportedError)) throw err;
        }
        // Tier 2: CPS generator erasure for Effect.gen with external Effects/services/async!
        if (replacement === null) {
          replacement = tryEmitCpsGenBody(genArg.body, sf, source, nativeEffectNs);
          diagSite = "cpsGen";
        }
        if (replacement === null) {
          throw new AlloyEffectUnsupportedError("Effect.gen requires native generator");
        }
        edits.push({ start: call.node.getStart(sf), end: call.node.getEnd(), replacement });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: diagSite });
        continue;
      }

      if (call.kind === "fusedFnUntraced") {
        if (nativeEffectNs === null) continue;
        const genArg = unwrapParens(call.node.arguments[0]!) as ts.FunctionExpression;
        let effExpr: string | null = null;
        let diagSite = "fusedFnUntraced";
        try {
          const effIr = await analyzeGenBody(
            genArg.body,
            callCtx,
            extendShadowedScope(genArg, call.shadowed),
            new Map(),
            { emitEffectBodyFn: emitBodyFn, ...(call.disallowSelfName ? { disallowSelfName: call.disallowSelfName } : {}) },
          );
          if (
            !effIr.caps.isAsync &&
            effIr.caps.services.size === 0 &&
            !/\bthis\b/.test(source.slice(genArg.body.getStart(sf), genArg.body.getEnd()))
          ) {
            const bodyJs = emitEffectBody(effIr, cgCtx);
            if (!effIr.caps.canFail && !effIr.caps.canDie) {
              effExpr = `${nativeEffectNs}.sync(() => {\n${bodyJs}\n})`;
            } else if (!effIr.caps.canFail) {
              usedRuntime.add("unwrapDie");
              effExpr = `${nativeEffectNs}.suspend(() => { try { return ${nativeEffectNs}.succeed((() => {\n${bodyJs}\n})()); } catch (__ak_d) { return ${nativeEffectNs}.die(${rt.unwrapDie}(__ak_d)); } })`;
            } else {
              usedRuntime.add("isFail");
              usedRuntime.add("unwrapDie");
              effExpr = `${nativeEffectNs}.suspend(() => { let __ak_r; try { __ak_r = (() => {\n${bodyJs}\n})(); } catch (__ak_d) { return ${nativeEffectNs}.die(${rt.unwrapDie}(__ak_d)); } return ${rt.isFail}(__ak_r) ? ${nativeEffectNs}.fail(__ak_r.e) : ${nativeEffectNs}.succeed(__ak_r); })`;
            }
          }
        } catch (err) {
          if (!(err instanceof AlloyEffectUnsupportedError)) throw err;
        }
        // Tier 2: CPS generator erasure for Effect.fnUntraced with external Effects/services/async!
        if (effExpr === null) {
          effExpr = tryEmitCpsGenBody(genArg.body, sf, source, nativeEffectNs);
          diagSite = "cpsFnUntraced";
        }
        if (effExpr === null) {
          throw new AlloyEffectUnsupportedError("Effect.fnUntraced requires native generator");
        }
        const typeParamsText = genArg.typeParameters
          ? `<${genArg.typeParameters.map((tp) => source.slice(tp.getStart(sf), tp.getEnd())).join(", ")}>`
          : "";
        const paramsText = genArg.parameters.map((p) => source.slice(p.getStart(sf), p.getEnd())).join(", ");
        edits.push({
          start: call.node.getStart(sf),
          end: call.node.getEnd(),
          replacement: `(${typeParamsText}(${paramsText}) => ${effExpr})`,
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: diagSite });
        continue;
      }

      if (call.kind === "schemaStandardV1") {
        let validator: string;
        try {
          const liveSchema = await evaluateExpressionSlice(sf, source, filePath, call.node.arguments[0]!, options.nodePaths);
          validator = compileEffectV4Schema(liveSchema, schemaHelpers);
        } catch (err) {
          throw new AlloyEffectUnsupportedError(`Schema.toStandardSchemaV1 compile fallback: ${err instanceof Error ? err.message : String(err)}`);
        }
        usedRuntime.add("makeStandardSchema");
        edits.push({
          start: call.node.getStart(sf),
          end: call.node.getEnd(),
          replacement: `${rt.makeStandardSchema}(${validator})`,
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: call.kind });
        continue;
      }

      if (call.kind === "schemaIs") {
        const outer = unwrapParens(call.node.expression) as ts.CallExpression;
        let validator: string;
        try {
          const liveSchema = await evaluateExpressionSlice(sf, source, filePath, outer.arguments[0]!, options.nodePaths);
          validator = compileEffectV4Schema(liveSchema, { ...schemaHelpers, validateOnly: true });
        } catch (err) {
          throw new AlloyEffectUnsupportedError(`Schema.is compile fallback: ${err instanceof Error ? err.message : String(err)}`);
        }
        usedRuntime.add("isFail");
        const inputText = source.slice(call.node.arguments[0]!.getStart(sf), call.node.arguments[0]!.getEnd());
        edits.push({
          start: call.node.getStart(sf),
          end: call.node.getEnd(),
          replacement: `(!${rt.isFail}((${validator})(${inputText})))`,
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: call.kind });
        continue;
      }

      // ManagedRuntime instance runners: rt.runSync(eff) / rt.runPromise(eff)
      if (
        call.kind === "mrtRunSync" ||
        call.kind === "mrtRunSyncExit" ||
        call.kind === "mrtRunPromise" ||
        call.kind === "mrtRunPromiseExit"
      ) {
        if (!call.mrtName) continue;
        const mrt = managedRuntimes.get(call.mrtName)!;
        const effIr = await analyzeEffectExpr(call.node.arguments[0]!, callCtx, call.shadowed, new Map(), {
          emitEffectBodyFn: emitBodyFn,
        });
        if (effIr.caps.needsScope) {
          throw new AlloyEffectUnsupportedError(`Unprovided Scope in ManagedRuntime ${call.mrtName}`);
        }
        for (const reqSvc of effIr.caps.services) {
          if (!mrt.provided.has(reqSvc)) {
            throw new AlloyEffectUnsupportedError(`Unprovided service ${reqSvc} in ManagedRuntime ${call.mrtName}`);
          }
        }
        const isSyncRun = call.kind === "mrtRunSync" || call.kind === "mrtRunSyncExit";
        if (isSyncRun && (effIr.caps.isAsync || mrt.isAsyncLayer)) {
          throw new AlloyEffectUnsupportedError(`Cannot lower async Effect/Layer inside ${call.kind}`);
        }
        const runnerKey: keyof RuntimeNames =
          call.kind === "mrtRunSync" ? "runSync" : call.kind === "mrtRunSyncExit" ? "runSyncExit" : call.kind === "mrtRunPromise" ? "runPromise" : "runPromiseExit";
        const envExpr = mrt.isAsyncLayer
          ? `await ${mrt.compiledVar}.get()`
          : `(${mrt.compiledVar}.e ?? ${mrt.compiledVar}.g())`;
        const asyncKw = effIr.caps.isAsync || mrt.isAsyncLayer ? "async " : "";
        const bodyJs = emitEffectBody(effIr, cgCtx, `${prefix}menv`);
        const directSafe =
          (call.kind === "mrtRunSync" || call.kind === "mrtRunPromise") &&
          !effIr.caps.canFail &&
          !moduleMayConstructDie;
        let replacement: string;
        if (directSafe) {
          replacement = `(${asyncKw}() => { const ${prefix}menv = ${envExpr};\n${bodyJs}\n})()`;
        } else {
          usedRuntime.add(runnerKey);
          replacement = `${rt[runnerKey]}(${asyncKw}() => { const ${prefix}menv = ${envExpr};\n${bodyJs}\n})`;
        }
        edits.push({
          start: call.node.getStart(sf),
          end: call.node.getEnd(),
          replacement,
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: call.kind });
        continue;
      }

      // Effect.runSync / runSyncExit / runPromise / runPromiseExit
      const effIr = await analyzeEffectExpr(call.node.arguments[0]!, callCtx, call.shadowed, new Map(), {
        emitEffectBodyFn: emitBodyFn,
      });

      if (effIr.caps.services.size > 0 || effIr.caps.needsScope) {
        throw new AlloyEffectUnsupportedError(
          effIr.caps.needsScope
            ? "Unprovided Scope at run boundary"
            : `Unprovided Effect service(s) at run boundary: ${[...effIr.caps.services].join(", ")}`,
        );
      }

      if ((call.kind === "runSync" || call.kind === "runSyncExit") && effIr.caps.isAsync) {
        throw new AlloyEffectUnsupportedError(`Cannot lower async Effect inside ${call.kind}`);
      }

      const runnerKey: keyof RuntimeNames = call.kind;
      const thunkJs = emitEffectThunk(effIr, cgCtx, false);
      const directSafe =
        (call.kind === "runSync" || call.kind === "runPromise") &&
        !effIr.caps.canFail &&
        !moduleMayConstructDie;
      let replacement: string;
      if (directSafe) {
        replacement = `${thunkJs}()`;
      } else {
        usedRuntime.add(runnerKey);
        replacement = `${rt[runnerKey]}(${thunkJs})`;
      }
      edits.push({
        start: call.node.getStart(sf),
        end: call.node.getEnd(),
        replacement,
      });
      compiledCount++;
      options.onDiagnostic?.({ filePath, kind: "compiled", site: call.kind });
    } catch (err) {
      if (err instanceof AlloyEffectUnsupportedError) {
        // Standalone library Effect.gen / Effect.fnUntraced fusion is opportunistic: if a
        // library generator uses services, async, or external Effect calls, leave it native
        // without triggering onUnsupported:"error" or blocking private TaggedError stripping.
        if (call.kind === "fusedGen" || call.kind === "fusedFnUntraced") {
          options.onDiagnostic?.({ filePath, kind: "fallback", site: call.kind, reason: err.message });
          continue;
        }
        fallbackCount++;
        options.onDiagnostic?.({ filePath, kind: "fallback", site: call.kind, reason: err.message });
        if (onUnsupported === "error") throw err;
        if (onUnsupported === "warn") {
          console.warn(`[alloykit/effect] ${filePath}: fallback to native effect (${err.message})`);
        }
        continue;
      }
      throw err;
    }
  }

  // Only lower non-exported Data.TaggedError classes when:
  //   1. fallbackCount === 0 and at least one runner was compiled, AND
  //   2. after pruning dead Effect/Layer/Service declarations, NO uncompiled native Effect
  //      reference remains in the module (so native Effect.gen can never `yield* new MyError()`
  //      on a lightweight error without Effect's yieldable [Symbol.iterator]).
  if (fallbackCount === 0 && compiledCount > 0 && candidateTaggedErrors.length > 0) {
    const previewEdits = [...edits];
    for (const local of localPrunableStmts) {
      const s = local.stmt.getStart(sf);
      const e = local.stmt.getEnd();
      if (!previewEdits.some((ed) => !(e <= ed.start || s >= ed.end))) {
        previewEdits.push({ start: s, end: e, replacement: local.compiledDecl ?? "" });
      }
    }
    const previewPruned = pruneDeadCode(applyTextEdits(source, previewEdits), filePath, {
      prunableModules: isEffectModuleSpecifier,
      prunableBindings: ctx.prunableBindings,
    });
    // Parse previewPruned with TS to check if any `Effect` import remains after dead-code pruning!
    const previewImports = collectEffectImports(
      ts.createSourceFile(filePath, previewPruned, ts.ScriptTarget.Latest, true),
    );
    const hasRemainingEffect = [...previewImports.bindings.values()].includes("Effect");
    if (!hasRemainingEffect) {
      for (const te of candidateTaggedErrors) {
        usedRuntime.add("taggedError");
        edits.push({
          start: te.start,
          end: te.end,
          replacement: `${rt.taggedError}(${JSON.stringify(te.tag)})`,
        });
        compiledCount++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "taggedError" });
      }
    }
  }

  if (edits.length === 0) {
    return null;
  }

  // Replace local Layer / Effect helper declarations inside functions when no fallback occurred;
  // when a sibling function in the same file fell back (fallbackCount > 0), keep the original
  // declaration AND emit `local.compiledDecl` right alongside it so compiled sites calling
  // `__ak_leff_*` NEVER hit ReferenceError!
  for (const local of localPrunableStmts) {
    const s = local.stmt.getStart(sf);
    const e = local.stmt.getEnd();
    const overlaps = edits.some((ed) => !(e <= ed.start || s >= ed.end));
    if (overlaps) continue;
    if (fallbackCount === 0) {
      edits.push({ start: s, end: e, replacement: local.compiledDecl ?? "" });
    } else if (local.compiledDecl) {
      edits.push({ start: e, end: e, replacement: `\n${local.compiledDecl}` });
    }
  }

  // ── Pass 3: Apply edits, emit only referenced compiled helpers + runtime imports, prune dead code ──

  let transformed = applyTextEdits(source, edits);

  // Determine which top-level compiled helpers are actually referenced in the transformed code
  const localCompiledSet = new Set(localPrunableStmts.map((l) => l.name));
  const neededHelpers = new Set<string>();
  const findNeeded = (code: string) => {
    let added = false;
    for (const [name, helper] of ctx.helpers) {
      if (localCompiledSet.has(name)) continue;
      if (!neededHelpers.has(name) && code.includes(helper.compiledName)) {
        neededHelpers.add(name);
        added = true;
      }
    }
    return added;
  };
  findNeeded(transformed);

  // Transitive closure of helpers calling other helpers
  const emittedHelperDecls: string[] = [];
  const emittedHelperNames = new Set<string>();
  let progress = true;
  while (progress) {
    progress = false;
    for (const name of neededHelpers) {
      if (emittedHelperNames.has(name)) continue;
      const h = ctx.helpers.get(name)!;
      const needsEnv = h.bodyIr.caps.services.size > 0;
      const asyncKw = h.bodyIr.caps.isAsync ? "async " : "";
      const params = needsEnv ? [...h.params, cgCtx.envVar] : h.params;
      const bodyJs = emitEffectBody(h.bodyIr, cgCtx);
      const declCode = `const ${h.compiledName} = ${asyncKw}(${params.join(", ")}) => {\n${bodyJs}\n};`;
      emittedHelperDecls.push(declCode);
      emittedHelperNames.add(name);
      if (findNeeded(declCode)) progress = true;
    }
  }

  // Build minimal runtime import line
  const rtImports: string[] = [];
  const runtimeKeyToExport: Record<keyof RuntimeNames, string> = {
    fail: "_fail",
    die: "_die",
    isFail: "_isFail",
    unwrapDie: "_unwrapDie",
    runSync: "_runSync",
    runSyncExit: "_runSyncExit",
    runPromise: "_runPromise",
    runPromiseExit: "_runPromiseExit",
    taggedError: "_taggedError",
    schemaFail: "_schemaFail",
    schemaThrow: "_schemaThrow",
    unknownError: "_unknownError",
    makeStandardSchema: "_makeStandardSchema",
  };
  for (const key of usedRuntime) {
    rtImports.push(`${runtimeKeyToExport[key]} as ${rt[key]}`);
  }
  if (usedExitIsSuccess) rtImports.push(`_exitIsSuccess as ${exitIsSuccessName}`);
  if (usedExitIsFailure) rtImports.push(`_exitIsFailure as ${exitIsFailureName}`);

  const preambleParts: string[] = [];
  if (rtImports.length > 0) {
    preambleParts.push(`import { ${rtImports.join(", ")} } from ${JSON.stringify(runtimeSpecifier)};`);
  }
  if (emittedHelperDecls.length > 0) {
    preambleParts.push(emittedHelperDecls.join("\n"));
  }
  const emittedMrtDecls: string[] = [];
  for (const [, mrt] of managedRuntimes) {
    if (transformed.includes(mrt.compiledVar)) {
      emittedMrtDecls.push(`const ${mrt.compiledVar} = ${emitManagedRuntimeInit(mrt.layer, cgCtx)};`);
    }
  }
  if (emittedMrtDecls.length > 0) {
    preambleParts.push(emittedMrtDecls.join("\n"));
  }

  if (preambleParts.length > 0) {
    transformed = `${preambleParts.join("\n")}\n${transformed}`;
  }

  // ── Pass 4: Prune unreferenced pure Effect declarations & unused `effect` imports ──
  transformed = pruneDeadCode(transformed, filePath, {
    prunableModules: (spec) => isEffectModuleSpecifier(spec) || crossFileSpecifiers.has(spec),
    prunableBindings: ctx.prunableBindings,
  });

  return {
    code: transformed,
    compiledCount,
    fallbackCount,
  };
}
