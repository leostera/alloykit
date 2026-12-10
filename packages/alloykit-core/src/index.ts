export { applyTextEdits, pickSafePrefix, type TextEdit } from "./edits.js";
export {
  collectBindingNames,
  collectImportBindings,
  extendShadowedScope,
  isExportedStatement,
  isValueIdentifierReference,
  type ImportBinding,
} from "./scope.js";
export { evaluateExpressionSlice, sliceExpressionSource } from "./eval-slice.js";
export { pruneDeadCode, type PruneOptions } from "./pruning.js";

export type UnsupportedBehavior = "fallback" | "warn" | "error";
export type OptimizePreset = "balanced" | "size" | "speed";
