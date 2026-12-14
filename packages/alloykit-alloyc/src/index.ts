/**
 * `@alloykit/alloyc` — Native Rust post-bundle optimizing compiler for AlloyKit.
 */

export {
  resolveTargetTriple,
  type AlloyKitDiagnostic,
  type AlloyKitTargetAlias,
  type AlloyKitTargetInput,
  type AlloyKitTargetTriple,
  type SourceMapV3,
} from "./types.js";

export { decodeInlineSourceMap, inlineSourceMapUrl, splitSourceMapComment } from "./source-map-url.js";
export { compileBundlerChunk } from "./bundler-map.js";

export {
  compileBundle,
  compileBundleAuto,
  compileBundleNapi,
  compileBundleNative,
  compileBundleSync,
  compileFileNative,
  forwardNativeDiagnostics,
  resolveNativeAlloycBinary,
  resolveNativeNapiAddon,
  type CompileBundleAutoOptions,
  type CompileBundleAutoResult,
  type CompileBundleOptions,
  type CompileBundleResult,
  type NativeAlloycStats,
  type NativeCompileOptions,
  type NativeCompileResult,
  type NativeDiagnostic,
} from "./native.js";
