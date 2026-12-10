/**
 * @alloykit/schema — Zero-eval AOT schema compiler adapter for AlloyKit.
 *
 * Supports Zod (v3/v4), Valibot, ArkType, and Yup through one unified AlloyKitAdapter.
 */

export {
  createSchemaAdapter,
  extractAnySchemaIR,
  isSchemaLibrarySpecifier,
  schemaAdapter,
  transformSchemaSource,
  type SchemaFrontendId,
  type SchemaTransformOptions,
  type SchemaTransformResult,
} from "./transform.js";

export {
  compileIRToModule,
  createSharedEmitRegistry,
  emitInlineParser,
  emitInlineStringifier,
  SharedEmitRegistry,
  type CompileTarget,
  type InlineEmitResult,
  type ObjectEmitHints,
  type ParserResultStyle,
} from "./codegen.js";

export {
  AlloySchemaCompileError,
  canRejectKeys,
  computeMutates,
  computeOptionality,
  finalizeIR,
  mayAcceptUndefined,
  rejectsUndefined,
  type CompiledIR,
  type IRNode,
  type NodeId,
} from "./ir.js";

export { extractZodIR, isZodSchema } from "./zod.js";
export { extractValibotIR, isValibotSchema } from "./valibot.js";
export { extractArkTypeAllowsIR, extractArkTypeIR, isArkTypeSchema } from "./arktype.js";
export { extractYupCastIR, extractYupIR, isYupSchema } from "./yup.js";

export {
  AlloySchemaError,
  ArkTypeErrors,
  compile,
  compileJson,
  compileStringify,
  createJsonParser,
  type AlloySchemaIssue,
  type ArkTypeErrorItem,
  type CompiledJsonParser,
  type CompiledParser,
  type ParseErr,
  type ParseOk,
  type ParseResult,
  type StandardSchemaV1,
  type StandardSchemaV1Issue,
  type StandardSchemaV1Props,
  type StandardSchemaV1Result,
} from "./runtime.js";
