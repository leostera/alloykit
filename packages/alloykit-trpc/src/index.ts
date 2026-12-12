export {
  transformTrpcSource,
  trpcAdapter,
  type TrpcTransformOptions,
  type TrpcTransformResult,
} from "./transform.js";
export {
  analyzeTrpcModule,
  type AnalyzedTrpcModule,
  type CompiledCallerConsumer,
  type CompiledFetchConsumer,
  type CompiledTrpcConsumer,
  type HoistedTrpcDecl,
  type TrpcImports,
} from "./analyze.js";
export {
  AlloyTrpcUnsupportedError,
  composeProcedureStages,
  flattenRouterTree,
  joinTrpcPath,
  type ProcedureIR,
  type ProcedureKind,
  type ProcedureStageIR,
  type RouterTreeNode,
  type TrpcRouterIR,
} from "./ir.js";
export {
  emitTrpcCallerFactory,
  emitTrpcDispatch,
  emitTrpcFetchCall,
  type EmittedTrpcDispatch,
  type TrpcRuntimeRefs,
} from "./codegen.js";
