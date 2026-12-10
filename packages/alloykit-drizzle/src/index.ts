export {
  transformDrizzleSource,
  drizzleAdapter,
  type DrizzleTransformOptions,
  type DrizzleTransformResult,
} from "./transform.js";
export {
  AlloyDrizzleUnsupportedError,
  compileQueryToSql,
  buildFullTableProjection,
  quoteIdent,
  type DrizzleDialect,
  type DrizzleDriver,
  type ColumnCodec,
  type ColumnSchemaIR,
  type TableSchemaIR,
  type ColumnRefIR,
  type ParamExprIR,
  type WhereExprIR,
  type OrderByItemIR,
  type JoinIR,
  type ProjectionNodeIR,
  type ProjectionIR,
  type TerminalKind,
  type DrizzleQueryIR,
  type CompiledSql,
} from "./ir.js";
export { emitDrizzleQuery, type DrizzleRuntimeRefs, type EmittedQuery } from "./codegen.js";
