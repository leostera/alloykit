/**
 * @alloykit/ts/compiler — Build-time optimizer pass for plain TypeScript modules.
 */

export {
  runPreStagingConstFold,
  transformTsSource,
  tsAdapter,
  type TsTransformOptions,
  type TsTransformResult,
} from "./transform.js";
export {
  AlloyTsUnsupportedError,
  emitFusedPipeline,
  serializeComptimeValue,
  type ArrayPipelineIR,
} from "./ir.js";
