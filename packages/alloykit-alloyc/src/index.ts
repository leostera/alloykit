/**
 * `@alloykit/alloyc` — Standalone post-bundle optimizing compiler for AlloyKit.
 */

export {
  compileBundle,
  type CompileBundleOptions,
  type CompileBundleResult,
  type CompileBundleStats,
  type CompileBundleTimings,
} from "./pipeline.js";

export {
  BundleProvenanceIndex,
  classifySourcePath,
  shiftSourceMapByEdits,
  type OffsetProvenance,
  type SourceClassification,
} from "./provenance.js";

export {
  fingerprintBundle,
  type BundleFingerprint,
  type DetectedTrpcBinding,
  type DetectedValibotBinding,
  type DetectedXStateBinding,
  type TopLevelDeclInfo,
} from "./fingerprint.js";

export {
  evaluateInBundleTargets,
  sliceInBundleTargets,
  type InBundleEvalOutcome,
} from "./slice.js";

export {
  computeDeadLibraryEraseEdits,
  type EraseLibraryResult,
} from "./erase.js";
