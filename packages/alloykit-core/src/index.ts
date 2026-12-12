export { applyTextEdits, pickSafePrefix, type TextEdit } from "./edits.js";
export {
  collectBindingNames,
  collectImportBindings,
  extendShadowedScope,
  isExportedStatement,
  isValueIdentifierReference,
  type ImportBinding,
} from "./scope.js";
export { evaluateExpressionSlice, evaluateExpressionSlices, sliceExpressionSource, type BatchedSliceOutcome } from "./eval-slice.js";
export { pruneDeadCode, type PruneOptions } from "./pruning.js";
export {
  SourceMapPipeline,
  composeSourceMaps,
  decodeSourceMapMappings,
  encodeMappings,
  encodeVlq,
  generateSourceMapFromEdits,
  generateSourceMapFromStrings,
  lookupOriginalPosition,
  recoverOriginalSource,
  toInlineSourceMapComment,
  type DecodedSegment,
  type OriginalPosition,
  type SourceMapV3,
} from "./sourcemap.js";
export {
  getModuleSummary,
  getSharedSourceFile,
  readCachedSourceFile,
  resolveRelativeModulePath,
  type ExportedFnSummary,
  type ModuleSummary,
  type ReturnValueShape,
} from "./module-summary.js";
export {
  runAlloyKitAdapters,
  type AlloyKitAdapter,
  type AlloyKitAdapterContext,
  type AlloyKitDiagnostic,
} from "./adapter.js";

export {
  APPLE_SAFARI_JSC,
  CLOUDFLARE_WORKERD_V8,
  FASTLY_COMPUTE_SPIDERMONKEY,
  GENERIC_ES_ANY,
  GOOGLE_CHROMIUM_V8,
  MOZILLA_FIREFOX_SPIDERMONKEY,
  NODEJS_NODE_V8,
  ORACLE_GRAALVM_GRAALJS,
  OVEN_BUN_JSC,
  resolveTargetProfile,
  type AlloyKitTarget,
  type AlloyKitTargetAlias,
  type AlloyKitTargetInput,
  type TargetEngine,
  type TargetProfile,
} from "./target.js";

export type UnsupportedBehavior = "fallback" | "warn" | "error";
export type OptimizePreset = "balanced" | "size" | "speed";
