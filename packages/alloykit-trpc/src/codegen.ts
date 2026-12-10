/**
 * Pure JavaScript code generator for @alloykit/trpc.
 * Zero dependency on TypeScript, @trpc/server, or any bundler.
 * Emits an O(1) switch (procedurePath) dispatch function + optional nested caller factory.
 */

import type { ProcedureIR, TrpcRouterIR } from "./ir.js";

export interface TrpcRuntimeRefs {
  readonly TRPCError: string;
  readonly methodError: string;
  readonly notFoundError: string;
  readonly parseInput: string;
  readonly parseOutput: string;
  readonly runStages: string;
  readonly handleFetch: string;
  readonly makeCallerFactory: string;
}

export interface EmittedTrpcDispatch {
  readonly dispatchFnDecl: string;
  readonly usedRuntime: ReadonlySet<keyof TrpcRuntimeRefs>;
}

function emitProcedureCase(
  proc: ProcedureIR,
  refs: TrpcRuntimeRefs,
  used: Set<keyof TrpcRuntimeRefs>,
): string {
  const pathLit = JSON.stringify(proc.path);
  const kindLit = JSON.stringify(proc.kind);
  const expectedMethod = proc.kind === "query" ? "GET" : "POST";

  used.add("methodError");
  const lines: string[] = [
    `    case ${pathLit}: {`,
    `      if (__ak_method !== null && __ak_method !== "${expectedMethod}") throw ${refs.methodError}(__ak_method, ${kindLit}, ${pathLit});`,
  ];

  if (!proc.hasMiddleware) {
    // Fast path: inline input/output validation and invoke resolver directly with zero stage array allocation.
    const inputStages = proc.stages.filter((s) => s.kind === "input");
    const outputStages = proc.stages.filter((s) => s.kind === "output");

    if (inputStages.length === 0) {
      if (outputStages.length === 0) {
        lines.push(
          `      return await (${proc.resolverExprSrc})({ ctx: __ak_ctx, input: undefined, path: ${pathLit}, type: ${kindLit} });`,
        );
      } else {
        used.add("parseOutput");
        lines.push(
          `      let __ak_out = await (${proc.resolverExprSrc})({ ctx: __ak_ctx, input: undefined, path: ${pathLit}, type: ${kindLit} });`,
        );
        for (const os of outputStages) {
          lines.push(`      __ak_out = await ${refs.parseOutput}((${os.schemaExprSrc}), __ak_out);`);
        }
        lines.push(`      return __ak_out;`);
      }
    } else {
      used.add("parseInput");
      lines.push(`      const __ak_raw = await __ak_getRawInput();`);
      lines.push(`      let __ak_in = await ${refs.parseInput}((${inputStages[0]!.schemaExprSrc}), __ak_raw);`);
      for (let i = 1; i < inputStages.length; i++) {
        lines.push(
          `      __ak_in = await ${refs.parseInput}((${inputStages[i]!.schemaExprSrc}), __ak_raw, __ak_in);`,
        );
      }
      if (outputStages.length === 0) {
        lines.push(
          `      return await (${proc.resolverExprSrc})({ ctx: __ak_ctx, input: __ak_in, path: ${pathLit}, type: ${kindLit} });`,
        );
      } else {
        used.add("parseOutput");
        lines.push(
          `      let __ak_out = await (${proc.resolverExprSrc})({ ctx: __ak_ctx, input: __ak_in, path: ${pathLit}, type: ${kindLit} });`,
        );
        for (const os of outputStages) {
          lines.push(`      __ak_out = await ${refs.parseOutput}((${os.schemaExprSrc}), __ak_out);`);
        }
        lines.push(`      return __ak_out;`);
      }
    }
  } else {
    used.add("runStages");
    const stageExprs = proc.stages.map((stage) => {
      if (stage.kind === "middleware") return `["m", (${stage.fnExprSrc})]`;
      if (stage.kind === "input") return `["i", (${stage.schemaExprSrc})]`;
      return `["o", (${stage.schemaExprSrc})]`;
    });
    lines.push(
      `      return await ${refs.runStages}([${stageExprs.join(", ")}], (${proc.resolverExprSrc}), __ak_ctx, __ak_getRawInput, ${pathLit}, ${kindLit});`,
    );
  }

  lines.push(`    }`);
  return lines.join("\n");
}

/** Emit an O(1) switch-based procedure dispatcher for a statically analyzed tRPC router. */
export function emitTrpcDispatch(
  ir: TrpcRouterIR,
  fnName: string,
  refs: TrpcRuntimeRefs,
): EmittedTrpcDispatch {
  const used = new Set<keyof TrpcRuntimeRefs>();
  used.add("notFoundError");

  const cases = ir.procedures.map((proc) => emitProcedureCase(proc, refs, used));
  const dispatchFnDecl = [
    `async function ${fnName}(__ak_path, __ak_ctx, __ak_getRawInput, __ak_method) {`,
    `  switch (__ak_path) {`,
    ...cases,
    `    default:`,
    `      throw ${refs.notFoundError}(__ak_path);`,
    `  }`,
    `}`,
  ].join("\n");

  return { dispatchFnDecl, usedRuntime: used };
}

/** Emit a compiled `fetchRequestHandler(...)` call expression targeting the compiled dispatcher. */
export function emitTrpcFetchCall(
  optsExprSrc: string,
  dispatchFnName: string,
  isDev: boolean | "env",
  refs: TrpcRuntimeRefs,
): string {
  const isDevLit = isDev === "env" ? `"env"` : String(isDev);
  return `${refs.handleFetch}(${optsExprSrc}, ${dispatchFnName}, ${isDevLit})`;
}

/** Emit a compiled `createCallerFactory(router)` expression targeting the compiled dispatcher. */
export function emitTrpcCallerFactory(
  ir: TrpcRouterIR,
  dispatchFnName: string,
  refs: TrpcRuntimeRefs,
): string {
  const pathListLit = JSON.stringify(ir.procedures.map((p) => p.pathSegments));
  return `${refs.makeCallerFactory}(${dispatchFnName}, ${pathListLit})`;
}
