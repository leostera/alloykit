/**
 * Top-level module transformer and AlloyKitAdapter for @alloykit/trpc.
 */

import ts from "typescript";
import { applyTextEdits, pruneDeadCode, type AlloyKitAdapter, type TextEdit } from "@alloykit/core";
import { analyzeTrpcModule, collectTrpcImports, isTrpcModuleSpecifier } from "./analyze.js";
import {
  emitTrpcCallerFactory,
  emitTrpcDispatch,
  emitTrpcFetchCall,
  type TrpcRuntimeRefs,
} from "./codegen.js";
import { AlloyTrpcUnsupportedError } from "./ir.js";

export interface TrpcTransformOptions {
  readonly runtimeModule?: string;
  readonly isTrpcModule?: (specifier: string) => boolean;
  readonly onUnsupported?: "fallback" | "warn" | "error";
  readonly onDiagnostic?: (diag: {
    readonly filePath: string;
    readonly kind: "compiled" | "fallback";
    readonly site: string;
    readonly reason?: string;
  }) => void;
}

export interface TrpcTransformResult {
  readonly code: string;
  readonly compiledRouters: number;
  readonly compiledConsumers: number;
}

const RUNTIME_REF_MAP: TrpcRuntimeRefs = {
  TRPCError: "__ak_trpc_Err",
  methodError: "__ak_trpc_methodErr",
  notFoundError: "__ak_trpc_notFound",
  parseInput: "__ak_trpc_parseInput",
  parseOutput: "__ak_trpc_parseOutput",
  runStages: "__ak_trpc_runStages",
  handleFetch: "__ak_trpc_handleFetch",
  makeCallerFactory: "__ak_trpc_makeCaller",
};

const RUNTIME_EXPORT_NAME: Record<keyof TrpcRuntimeRefs, string> = {
  TRPCError: "_TRPCError",
  methodError: "_methodError",
  notFoundError: "_notFoundError",
  parseInput: "_parseInput",
  parseOutput: "_parseOutput",
  runStages: "_runStages",
  handleFetch: "_handleFetch",
  makeCallerFactory: "_makeCallerFactory",
};

export function transformTrpcSource(
  source: string,
  filePath: string,
  options: TrpcTransformOptions = {},
): TrpcTransformResult | null {
  const matchSpec = options.isTrpcModule
    ? (s: string) => isTrpcModuleSpecifier(s) || options.isTrpcModule!(s)
    : isTrpcModuleSpecifier;

  if (!source.includes("@trpc/server") && !source.includes("initTRPC") && !source.includes("fetchRequestHandler")) {
    return null;
  }

  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.Latest, true);
  const imports = collectTrpcImports(sf, matchSpec);
  if (
    imports.initTRPCNames.size === 0 &&
    imports.fetchHandlerNames.size === 0 &&
    imports.trpcNamespaces.size === 0
  ) {
    return null;
  }

  const analyzed = analyzeTrpcModule(sf, source, imports, RUNTIME_REF_MAP.TRPCError);

  if (analyzed.unsupportedReasons.length > 0) {
    const reason = analyzed.unsupportedReasons.join("; ");
    if (options.onUnsupported === "error") {
      throw new AlloyTrpcUnsupportedError(`Cannot statically compile tRPC module ${filePath}: ${reason}`);
    }
    if (options.onUnsupported === "warn") {
      console.warn(`[@alloykit/trpc] Falling back on ${filePath}: ${reason}`);
    }
    options.onDiagnostic?.({
      filePath,
      kind: "fallback",
      site: "tRPC:module",
      reason,
    });
    return null;
  }

  if (analyzed.consumers.length === 0) {
    return null;
  }

  const edits: TextEdit[] = [];
  const allUsedRuntime = new Set<keyof TrpcRuntimeRefs>();
  const dispatchFnNames = new Map<string, string>();
  const helperDecls: string[] = [];
  let dispatchIdx = 0;

  for (const [routerVarName, routerIr] of analyzed.routers.entries()) {
    const fnName = `__ak_trpc_dispatch_${dispatchIdx++}`;
    dispatchFnNames.set(routerVarName, fnName);
    const emitted = emitTrpcDispatch(routerIr, fnName, RUNTIME_REF_MAP);
    helperDecls.push(emitted.dispatchFnDecl);
    for (const r of emitted.usedRuntime) allUsedRuntime.add(r);
    options.onDiagnostic?.({
      filePath,
      kind: "compiled",
      site: `tRPC:${routerVarName}(${routerIr.procedures.length} procs)`,
    });
  }

  for (const consumer of analyzed.consumers) {
    const fnName = dispatchFnNames.get(consumer.routerVarName)!;
    if (consumer.kind === "fetch") {
      allUsedRuntime.add("handleFetch");
      const replacement = emitTrpcFetchCall(
        consumer.optsWithoutRouterSrc,
        fnName,
        consumer.routerIr.isDev,
        RUNTIME_REF_MAP,
      );
      edits.push({
        start: consumer.callNode.getStart(sf),
        end: consumer.callNode.getEnd(),
        replacement,
      });
    } else {
      allUsedRuntime.add("makeCallerFactory");
      const replacement = emitTrpcCallerFactory(consumer.routerIr, fnName, RUNTIME_REF_MAP);
      edits.push({
        start: consumer.callNode.getStart(sf),
        end: consumer.callNode.getEnd(),
        replacement,
      });
    }
  }

  for (const [start, end] of analyzed.trpcErrorRefRanges) {
    edits.push({
      start,
      end,
      replacement: RUNTIME_REF_MAP.TRPCError,
    });
  }

  let transformed = applyTextEdits(source, edits);
  if (helperDecls.length > 0) {
    transformed = `${transformed}\n\n${helperDecls.join("\n\n")}\n`;
  }

  if (analyzed.canStripTrpc && transformed.includes(RUNTIME_REF_MAP.TRPCError)) {
    allUsedRuntime.add("TRPCError");
  }

  const runtimeMod = options.runtimeModule ?? "@alloykit/trpc/runtime";
  const specifiers = [...allUsedRuntime]
    .sort()
    .map((k) => `${RUNTIME_EXPORT_NAME[k]} as ${RUNTIME_REF_MAP[k]}`)
    .join(", ");

  if (specifiers.length > 0) {
    const importLine = `import { ${specifiers} } from ${JSON.stringify(runtimeMod)};\n`;
    transformed = `${importLine}${transformed}`;
  }

  if (analyzed.canStripTrpc) {
    transformed = pruneDeadCode(transformed, filePath, {
      prunableModules: matchSpec,
      prunableBindings: analyzed.prunableBindings,
    });
  }

  return {
    code: transformed,
    compiledRouters: analyzed.routers.size,
    compiledConsumers: analyzed.consumers.length,
  };
}

/** Built-in @trpc/server v11 staged compiler adapter for AlloyKit plugins. */
export function trpcAdapter(options: TrpcTransformOptions = {}): AlloyKitAdapter {
  return {
    name: "@alloykit/trpc",
    transform(source, filePath, ctx) {
      const res = transformTrpcSource(source, filePath, {
        ...options,
        ...(ctx.onUnsupported ? { onUnsupported: ctx.onUnsupported } : {}),
        ...(ctx.onDiagnostic
          ? {
              onDiagnostic: (d) => ctx.onDiagnostic!({ adapter: "@alloykit/trpc", ...d }),
            }
          : {}),
      });
      return res ? res.code : null;
    },
  };
}
