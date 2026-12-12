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

export type UnsupportedBehavior = "fallback" | "warn" | "error";
export type OptimizePreset = "balanced" | "size" | "speed";
