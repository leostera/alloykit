/**
 * Pure JavaScript code generator for @alloykit/trpc.
 * Zero dependency on TypeScript, @trpc/server, or any bundler.
 * Emits an O(1) switch (procedurePath) dispatch function + optional nested caller factory.
 */

import { GENERIC_ES_ANY, type TargetProfile } from "@alloykit/core";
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
  prefix: string,
  used: Set<keyof TrpcRuntimeRefs>,
  hoistedStageDecls: string[],
  procIdx: number,
  caseLabel: string,
): string {
  const pathLit = JSON.stringify(proc.path);
  const kindLit = JSON.stringify(proc.kind);
  const expectedMethod = proc.kind === "query" ? "GET" : "POST";

  const vCtx = `${prefix}_ctx`;
  const vGetRaw = `${prefix}_getRaw`;
  const vMethod = `${prefix}_method`;
  const vRaw = `${prefix}_raw`;
  const vIn = `${prefix}_in`;
  const vOut = `${prefix}_out`;

  used.add("methodError");
  const lines: string[] = [
    `    case ${caseLabel}: {`,
    `      if (${vMethod} !== null && ${vMethod} !== "${expectedMethod}") throw ${refs.methodError}(${vMethod}, ${kindLit}, ${pathLit});`,
  ];

  if (!proc.hasMiddleware) {
    // Fast path: inline input/output validation and invoke resolver directly with zero stage array allocation.
    const inputStages = proc.stages.filter((s) => s.kind === "input");
    const outputStages = proc.stages.filter((s) => s.kind === "output");

    if (inputStages.length === 0) {
      if (outputStages.length === 0) {
        lines.push(
          `      return await (${proc.resolverExprSrc})({ ctx: ${vCtx}, input: undefined, path: ${pathLit}, type: ${kindLit} });`,
        );
      } else {
        used.add("parseOutput");
        lines.push(
          `      let ${vOut} = await (${proc.resolverExprSrc})({ ctx: ${vCtx}, input: undefined, path: ${pathLit}, type: ${kindLit} });`,
        );
        for (const os of outputStages) {
          lines.push(`      ${vOut} = await ${refs.parseOutput}((${os.schemaExprSrc}), ${vOut});`);
        }
        lines.push(`      return ${vOut};`);
      }
    } else {
      used.add("parseInput");
      const vR0 = `${prefix}_r0`;
      const vI0 = `${prefix}_i0`;
      lines.push(`      const ${vR0} = ${vGetRaw}();`);
      lines.push(`      const ${vRaw} = ${vR0} && typeof ${vR0}.then === "function" ? await ${vR0} : ${vR0};`);
      lines.push(`      const ${vI0} = ${refs.parseInput}((${inputStages[0]!.schemaExprSrc}), ${vRaw});`);
      lines.push(`      let ${vIn} = ${vI0} && typeof ${vI0}.then === "function" ? await ${vI0} : ${vI0};`);
      for (let i = 1; i < inputStages.length; i++) {
        const vIk = `${prefix}_i${i}`;
        lines.push(`      const ${vIk} = ${refs.parseInput}((${inputStages[i]!.schemaExprSrc}), ${vRaw}, ${vIn});`);
        lines.push(`      ${vIn} = ${vIk} && typeof ${vIk}.then === "function" ? await ${vIk} : ${vIk};`);
      }
      if (outputStages.length === 0) {
        lines.push(
          `      return (${proc.resolverExprSrc})({ ctx: ${vCtx}, input: ${vIn}, path: ${pathLit}, type: ${kindLit} });`,
        );
      } else {
        used.add("parseOutput");
        const vO0 = `${prefix}_o0`;
        lines.push(
          `      const ${vO0} = (${proc.resolverExprSrc})({ ctx: ${vCtx}, input: ${vIn}, path: ${pathLit}, type: ${kindLit} });`,
        );
        lines.push(`      let ${vOut} = ${vO0} && typeof ${vO0}.then === "function" ? await ${vO0} : ${vO0};`);
        for (let oi = 0; oi < outputStages.length; oi++) {
          const os = outputStages[oi]!;
          const vOk = `${prefix}_os${oi}`;
          lines.push(`      const ${vOk} = ${refs.parseOutput}((${os.schemaExprSrc}), ${vOut});`);
          lines.push(`      ${vOut} = ${vOk} && typeof ${vOk}.then === "function" ? await ${vOk} : ${vOk};`);
        }
        lines.push(`      return ${vOut};`);
      }
    }
  } else {
    used.add("runStages");
    const stageExprs = proc.stages.map((stage) => {
      if (stage.kind === "middleware") return `["m", (${stage.fnExprSrc})]`;
      if (stage.kind === "input") return `["i", (${stage.schemaExprSrc})]`;
      return `["o", (${stage.schemaExprSrc})]`;
    });
    // Cache stage array once per procedure (lazy-init avoids TDZ while eliminating per-request nested array allocs!)
    const stVar = `${prefix}_st${procIdx}`;
    hoistedStageDecls.push(`let ${stVar};`);
    lines.push(
      `      return await ${refs.runStages}(${stVar} ?? (${stVar} = [${stageExprs.join(", ")}]), (${proc.resolverExprSrc}), ${vCtx}, ${vGetRaw}, ${pathLit}, ${kindLit});`,
    );
  }

  lines.push(`    }`);
  return lines.join("\n");
}

/** Emit a target-specialized O(1) procedure dispatcher for a statically analyzed tRPC router. */
export function emitTrpcDispatch(
  ir: TrpcRouterIR,
  fnName: string,
  refs: TrpcRuntimeRefs,
  safePrefix = "__ak_trpc",
  target: TargetProfile = GENERIC_ES_ANY,
): EmittedTrpcDispatch {
  const used = new Set<keyof TrpcRuntimeRefs>();
  used.add("notFoundError");

  const vPath = `${safePrefix}_path`;
  const vCtx = `${safePrefix}_ctx`;
  const vGetRaw = `${safePrefix}_getRaw`;
  const vMethod = `${safePrefix}_method`;

  const hoistedStageDecls: string[] = [];
  const useIntTable = ir.procedures.length >= target.stringDispatchThreshold;
  let switchExpr = vPath;
  if (useIntTable) {
    const tblVar = `${fnName}_pt`;
    if (target.stringDispatchMode === "map-int-switch") {
      const pairs = ir.procedures.map((p, idx) => `[${JSON.stringify(p.path)}, ${idx}]`).join(", ");
      hoistedStageDecls.push(`var ${tblVar};`);
      switchExpr = `(${tblVar} ?? (${tblVar} = new Map([${pairs}]))).get(${vPath})`;
    } else {
      const props = ir.procedures
        .map((p, idx) => `${p.path === "__proto__" ? '["__proto__"]' : JSON.stringify(p.path)}: ${idx}`)
        .join(", ");
      hoistedStageDecls.push(`var ${tblVar};`);
      switchExpr = `(${tblVar} ?? (${tblVar} = Object.assign(Object.create(null), { ${props} })))[${vPath}]`;
    }
  }
  const cases = ir.procedures.map((proc, idx) =>
    emitProcedureCase(proc, refs, safePrefix, used, hoistedStageDecls, idx, useIntTable ? String(idx) : JSON.stringify(proc.path)),
  );
  const dispatchFnDecl = [
    ...hoistedStageDecls,
    `async function ${fnName}(${vPath}, ${vCtx}, ${vGetRaw}, ${vMethod}) {`,
    `  switch (${switchExpr}) {`,
    ...cases,
    `    default:`,
    `      throw ${refs.notFoundError}(${vPath});`,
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
