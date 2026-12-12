/**
 * Post-bundle AOT tRPC v11 compiler pass.
 *
 * Feeds synthetic `TrpcImports` (recovered from Source Map V3 provenance or AST
 * fingerprinting) directly into `@alloykit/trpc`'s `analyzeTrpcModule` + codegen,
 * emitting column-exact `TextEdit[]` and referencing `virtual:alloykit-trpc-runtime`.
 */

import ts from "typescript";
import { GENERIC_ES_ANY, pickSafePrefix, type TargetProfile, type TextEdit } from "@alloykit/core";
import {
  analyzeTrpcModule,
  emitTrpcCallerFactory,
  emitTrpcDispatch,
  emitTrpcFetchCall,
  type TrpcImports,
  type TrpcRuntimeRefs,
} from "@alloykit/trpc";
import type { DetectedTrpcBinding } from "./fingerprint.js";
import { VIRTUAL_RUNTIME_SPECIFIERS } from "./runtimes.js";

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

function makeRuntimeRefMap(prefix: string): TrpcRuntimeRefs {
  return {
    TRPCError: `${prefix}_Err`,
    methodError: `${prefix}_methodErr`,
    notFoundError: `${prefix}_notFound`,
    parseInput: `${prefix}_parseInput`,
    parseOutput: `${prefix}_parseOutput`,
    runStages: `${prefix}_runStages`,
    handleFetch: `${prefix}_handleFetch`,
    makeCallerFactory: `${prefix}_makeCaller`,
  };
}

export interface PostBundleTrpcResult {
  readonly edits: TextEdit[];
  readonly compiledRouters: number;
  readonly compiledConsumers: number;
  readonly canEraseLibrary: boolean;
}

/**
 * Compile bundled `@trpc/server` routers & `fetchRequestHandler` / caller consumers
 * into flat O(1) switch dispatchers with zero `@trpc/server` runtime dependency.
 */
export function compileBundledTrpc(
  sf: ts.SourceFile,
  source: string,
  detected: DetectedTrpcBinding,
  target: TargetProfile = GENERIC_ES_ANY,
): PostBundleTrpcResult {
  if (
    detected.initTRPCNames.size === 0 &&
    detected.fetchHandlerNames.size === 0 &&
    detected.trpcNamespaces.size === 0
  ) {
    return { edits: [], compiledRouters: 0, compiledConsumers: 0, canEraseLibrary: false };
  }

  const imports: TrpcImports = {
    initTRPCNames: detected.initTRPCNames,
    trpcErrorNames: detected.trpcErrorNames,
    fetchHandlerNames: detected.fetchHandlerNames,
    trpcNamespaces: detected.trpcNamespaces,
    bindings: new Map(),
  };

  const safePrefix = pickSafePrefix(source, "__ak_pt");
  const runtimeRefs = makeRuntimeRefMap(safePrefix);
  const analyzed = analyzeTrpcModule(sf, source, imports, runtimeRefs.TRPCError, safePrefix);

  if (analyzed.unsupportedReasons.length > 0 || analyzed.consumers.length === 0) {
    return { edits: [], compiledRouters: 0, compiledConsumers: 0, canEraseLibrary: false };
  }

  const edits: TextEdit[] = [];
  const allUsedRuntime = new Set<keyof TrpcRuntimeRefs>();
  const dispatchFnNames = new Map<string, string>();
  const helperDecls: string[] = [];
  let dispatchIdx = 0;

  for (const [routerVarName, routerIr] of analyzed.routers.entries()) {
    const fnName = `${safePrefix}_dispatch_${dispatchIdx++}`;
    dispatchFnNames.set(routerVarName, fnName);
    const emitted = emitTrpcDispatch(routerIr, fnName, runtimeRefs, safePrefix, target);
    helperDecls.push(emitted.dispatchFnDecl);
    for (const r of emitted.usedRuntime) allUsedRuntime.add(r);
  }

  const allHelpersText = helperDecls.join("\n\n");
  const hoistedByOffset = new Map<number, string[]>();
  for (const hd of analyzed.hoistedDecls) {
    if (!allHelpersText.includes(hd.varName)) continue;
    let bucket = hoistedByOffset.get(hd.insertAt);
    if (!bucket) {
      bucket = [];
      hoistedByOffset.set(hd.insertAt, bucket);
    }
    bucket.push(`const ${hd.varName} = (${hd.exprSrc});`);
  }
  for (const [offset, decls] of hoistedByOffset.entries()) {
    edits.push({ start: offset, end: offset, replacement: `${decls.join("\n")}\n` });
  }

  for (const consumer of analyzed.consumers) {
    const fnName = dispatchFnNames.get(consumer.routerVarName);
    if (!fnName) continue;
    if (consumer.kind === "fetch") {
      allUsedRuntime.add("handleFetch");
      edits.push({
        start: consumer.callNode.getStart(sf),
        end: consumer.callNode.getEnd(),
        replacement: emitTrpcFetchCall(
          consumer.optsWithoutRouterSrc,
          fnName,
          consumer.routerIr.isDev,
          runtimeRefs,
        ),
      });
    } else {
      allUsedRuntime.add("makeCallerFactory");
      edits.push({
        start: consumer.callNode.getStart(sf),
        end: consumer.callNode.getEnd(),
        replacement: emitTrpcCallerFactory(consumer.routerIr, fnName, runtimeRefs),
      });
    }
  }

  let usesTrpcErr = allHelpersText.includes(runtimeRefs.TRPCError);
  for (const [start, end] of analyzed.trpcErrorRefRanges) {
    edits.push({ start, end, replacement: runtimeRefs.TRPCError });
    usesTrpcErr = true;
  }
  if (analyzed.canStripTrpc && usesTrpcErr) {
    allUsedRuntime.add("TRPCError");
  }

  const specifiers = [...allUsedRuntime]
    .sort((a, b) => a.localeCompare(b))
    .map((k) => `${RUNTIME_EXPORT_NAME[k]} as ${runtimeRefs[k]}`)
    .join(", ");

  const allEdits: TextEdit[] = [];
  if (specifiers.length > 0) {
    allEdits.push({
      start: 0,
      end: 0,
      replacement: `import { ${specifiers} } from ${JSON.stringify(VIRTUAL_RUNTIME_SPECIFIERS.trpc)};\n`,
    });
  }
  allEdits.push(...edits);
  if (helperDecls.length > 0) {
    allEdits.push({
      start: source.length,
      end: source.length,
      replacement: `\n\n${allHelpersText}\n`,
    });
  }

  return {
    edits: allEdits,
    compiledRouters: analyzed.routers.size,
    compiledConsumers: analyzed.consumers.length,
    canEraseLibrary: analyzed.canStripTrpc,
  };
}
