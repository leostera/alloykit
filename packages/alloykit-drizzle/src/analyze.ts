/**
 * Static AST analyzer for @alloykit/drizzle.
 * Extracts static table schemas (sqliteTable / pgTable), drizzle() client bindings,
 * and statically compilable query chains with conservative escape analysis & fallback.
 */

import ts from "typescript";
import {
  collectImportBindings,
  extendShadowedScope,
  isExportedStatement,
  isValueIdentifierReference,
} from "@alloykit/core";
import {
  AlloyDrizzleUnsupportedError,
  buildFullTableProjection,
  type ColumnCodec,
  type ColumnRefIR,
  type ColumnSchemaIR,
  type DrizzleDialect,
  type DrizzleDriver,
  type DrizzleQueryIR,
  type InsertRowIR,
  type InsertValueIR,
  type JoinIR,
  type OrderByItemIR,
  type ParamExprIR,
  type ProjectionIR,
  type ProjectionNodeIR,
  type TableSchemaIR,
  type TerminalKind,
  type UpdateAssignIR,
  type WhereExprIR,
} from "./ir.js";

const DRIVER_SPECIFIER_MAP: Readonly<Record<string, { readonly driver: DrizzleDriver; readonly dialect: DrizzleDialect }>> = {
  "drizzle-orm/d1": { driver: "d1", dialect: "sqlite" },
  "drizzle-orm/bun-sqlite": { driver: "bun-sqlite", dialect: "sqlite" },
  "drizzle-orm/better-sqlite3": { driver: "better-sqlite3", dialect: "sqlite" },
  "drizzle-orm/postgres-js": { driver: "postgres-js", dialect: "pg" },
  "drizzle-orm/node-postgres": { driver: "node-postgres", dialect: "pg" },
  "drizzle-orm/neon-http": { driver: "neon-http", dialect: "pg" },
  "drizzle-orm/pglite": { driver: "pglite", dialect: "pg" },
};

const SQLITE_COL_BUILDERS = new Set(["integer", "int", "text", "real", "blob", "numeric"]);
const PG_COL_BUILDERS = new Set([
  "serial",
  "smallserial",
  "bigserial",
  "integer",
  "smallint",
  "bigint",
  "real",
  "doublePrecision",
  "text",
  "varchar",
  "char",
  "boolean",
  "uuid",
  "json",
  "jsonb",
  "timestamp",
  "date",
  "numeric",
  "decimal",
  "bytea",
]);

const BINARY_OP_MAP: Readonly<
  Record<string, "=" | "<>" | ">" | ">=" | "<" | "<=" | "like" | "not like" | "ilike" | "not ilike">
> = {
  eq: "=",
  ne: "<>",
  gt: ">",
  gte: ">=",
  lt: "<",
  lte: "<=",
  like: "like",
  notLike: "not like",
  ilike: "ilike",
  notIlike: "not ilike",
};

const FILTER_OPERATORS = new Set([
  ...Object.keys(BINARY_OP_MAP),
  "and",
  "or",
  "not",
  "isNull",
  "isNotNull",
  "inArray",
  "notInArray",
  "between",
  "notBetween",
]);

const ORDER_OPERATORS = new Set(["asc", "desc"]);

export function isDrizzleModuleSpecifier(specifier: string): boolean {
  return specifier === "drizzle-orm" || specifier.startsWith("drizzle-orm/");
}

export interface DrizzleImports {
  readonly drizzleFns: ReadonlyMap<string, { readonly driver: DrizzleDriver; readonly dialect: DrizzleDialect }>;
  readonly tableFns: ReadonlyMap<string, DrizzleDialect>;
  readonly colFns: ReadonlyMap<string, { readonly dialect: DrizzleDialect; readonly canonical: string }>;
  readonly filterOps: ReadonlyMap<string, string>;
  readonly orderOps: ReadonlyMap<string, "asc" | "desc">;
  readonly sqlTagNames: ReadonlySet<string>;
}

export function collectDrizzleImports(
  sf: ts.SourceFile,
  matchSpec: (specifier: string) => boolean,
): DrizzleImports {
  const bindings = collectImportBindings(sf);
  const drizzleFns = new Map<string, { readonly driver: DrizzleDriver; readonly dialect: DrizzleDialect }>();
  const tableFns = new Map<string, DrizzleDialect>();
  const colFns = new Map<string, { readonly dialect: DrizzleDialect; readonly canonical: string }>();
  const filterOps = new Map<string, string>();
  const orderOps = new Map<string, "asc" | "desc">();
  const sqlTagNames = new Set<string>();

  for (const [localName, b] of bindings) {
    if (!matchSpec(b.moduleSpecifier)) continue;
    if (b.importedName === "*" || b.importedName === "default") continue;

    // Normalize custom test specifiers ending with a known drizzle-orm subpath
    const normSpec = normalizeDrizzleSubpath(b.moduleSpecifier);

    const driverInfo = Object.hasOwn(DRIVER_SPECIFIER_MAP, normSpec)
      ? DRIVER_SPECIFIER_MAP[normSpec]
      : undefined;
    if (driverInfo && b.importedName === "drizzle") {
      drizzleFns.set(localName, driverInfo);
      continue;
    }

    if (normSpec === "drizzle-orm/sqlite-core") {
      if (b.importedName === "sqliteTable") {
        tableFns.set(localName, "sqlite");
      } else if (SQLITE_COL_BUILDERS.has(b.importedName)) {
        colFns.set(localName, { dialect: "sqlite", canonical: b.importedName });
      }
    }

    if (normSpec === "drizzle-orm/pg-core") {
      if (b.importedName === "pgTable") {
        tableFns.set(localName, "pg");
      } else if (PG_COL_BUILDERS.has(b.importedName)) {
        colFns.set(localName, { dialect: "pg", canonical: b.importedName });
      }
    }

    if (FILTER_OPERATORS.has(b.importedName)) {
      filterOps.set(localName, b.importedName);
    } else if (ORDER_OPERATORS.has(b.importedName)) {
      orderOps.set(localName, b.importedName as "asc" | "desc");
    } else if (b.importedName === "sql") {
      sqlTagNames.add(localName);
    }
  }

  return { drizzleFns, tableFns, colFns, filterOps, orderOps, sqlTagNames };
}

function normalizeDrizzleSubpath(spec: string): string {
  if (spec.startsWith("drizzle-orm")) return spec;
  const idx = spec.indexOf("drizzle-orm/");
  if (idx !== -1) {
    const sub = spec.slice(idx).replace(/\/index(\.[cm]?[jt]s)?$/, "").replace(/\.[cm]?[jt]s$/, "");
    return sub;
  }
  if (spec.endsWith("drizzle-orm") || spec.endsWith("drizzle-orm/index.js")) {
    return "drizzle-orm";
  }
  return spec;
}

function unwrapParens(expr: ts.Expression): ts.Expression {
  let cur = expr;
  while (ts.isParenthesizedExpression(cur) || ts.isAsExpression(cur) || ts.isSatisfiesExpression(cur)) {
    cur = cur.expression;
  }
  return cur;
}

function getPropertyKeyName(name: ts.PropertyName): string | null {
  if (ts.isIdentifier(name)) return name.text;
  if (ts.isStringLiteral(name) || ts.isNoSubstitutionTemplateLiteral(name)) return name.text;
  if (ts.isComputedPropertyName(name)) {
    const inner = unwrapParens(name.expression);
    if (ts.isStringLiteral(inner) || ts.isNoSubstitutionTemplateLiteral(inner)) return inner.text;
  }
  return null;
}

function isStaticScalarLiteral(node: ts.Expression): boolean {
  const n = unwrapParens(node);
  if (
    ts.isStringLiteral(n) ||
    ts.isNoSubstitutionTemplateLiteral(n) ||
    ts.isNumericLiteral(n) ||
    n.kind === ts.SyntaxKind.TrueKeyword ||
    n.kind === ts.SyntaxKind.FalseKeyword ||
    n.kind === ts.SyntaxKind.NullKeyword
  ) {
    return true;
  }
  if (
    ts.isPrefixUnaryExpression(n) &&
    (n.operator === ts.SyntaxKind.MinusToken || n.operator === ts.SyntaxKind.PlusToken) &&
    ts.isNumericLiteral(n.operand)
  ) {
    return true;
  }
  return false;
}

function extractStringOption(obj: ts.Expression, key: string): string | null {
  const n = unwrapParens(obj);
  if (!ts.isObjectLiteralExpression(n)) return null;
  for (const prop of n.properties) {
    if (!ts.isPropertyAssignment(prop)) continue;
    if (getPropertyKeyName(prop.name) !== key) continue;
    const val = unwrapParens(prop.initializer);
    if (ts.isStringLiteral(val) || ts.isNoSubstitutionTemplateLiteral(val)) {
      return val.text;
    }
  }
  return null;
}

function analyzeColumnBuilder(
  jsName: string,
  expr: ts.Expression,
  expectedDialect: DrizzleDialect,
  imports: DrizzleImports,
  sf: ts.SourceFile,
  source: string,
): ColumnSchemaIR | null {
  let cur = unwrapParens(expr);
  let notNull = false;
  let primaryKey = false;
  let hasStaticDefault = false;
  let staticDefaultJs: string | undefined;
  let hasDynamicDefault = false;
  let hasOnUpdate = false;

  // Unwrap chained modifiers like .primaryKey().notNull().default("x").$type<...>()
  while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
    const method = cur.expression.name.text;
    if (method === "notNull") {
      notNull = true;
    } else if (method === "primaryKey") {
      primaryKey = true;
      notNull = true;
    } else if (method === "default") {
      if (cur.arguments.length === 1 && isStaticScalarLiteral(cur.arguments[0]!)) {
        hasStaticDefault = true;
        const arg = cur.arguments[0]!;
        staticDefaultJs = source.slice(arg.getStart(sf), arg.getEnd());
      } else {
        hasDynamicDefault = true;
      }
    } else if (
      method === "$default" ||
      method === "$defaultFn" ||
      method === "defaultNow" ||
      method === "defaultRandom"
    ) {
      hasDynamicDefault = true;
    } else if (method === "$onUpdate" || method === "$onUpdateFn") {
      hasDynamicDefault = true;
      hasOnUpdate = true;
    } else if (method === "unique" || method === "references" || method === "$type") {
      // DDL / type-only modifiers; do not alter runtime SQL query semantics
    } else {
      return null;
    }
    cur = unwrapParens(cur.expression.expression);
  }

  if (!ts.isCallExpression(cur) || !ts.isIdentifier(cur.expression)) return null;
  const colInfo = imports.colFns.get(cur.expression.text);
  if (!colInfo || colInfo.dialect !== expectedDialect) return null;

  let sqlName = jsName;
  let optsArg: ts.Expression | undefined;

  if (cur.arguments.length >= 1) {
    const first = unwrapParens(cur.arguments[0]!);
    if (ts.isStringLiteral(first) || ts.isNoSubstitutionTemplateLiteral(first)) {
      sqlName = first.text;
      optsArg = cur.arguments[1];
    } else if (ts.isObjectLiteralExpression(first)) {
      optsArg = first;
    } else {
      return null;
    }
  }

  let codec: ColumnCodec = "identity";
  if (expectedDialect === "sqlite") {
    const mode = optsArg ? extractStringOption(optsArg, "mode") : null;
    if (colInfo.canonical === "integer" || colInfo.canonical === "int") {
      if (mode === "boolean") codec = "sqlite_boolean";
      else if (mode === "timestamp") codec = "sqlite_timestamp";
      else if (mode === "timestamp_ms") codec = "sqlite_timestamp_ms";
      else if (mode !== null && mode !== "number") return null;
    } else if (colInfo.canonical === "text") {
      if (mode === "json") codec = "json";
      else if (mode !== null && mode !== "text") return null;
    } else if (colInfo.canonical === "blob") {
      if (mode !== null && mode !== "buffer") return null;
    }
  } else {
    const mode = optsArg ? extractStringOption(optsArg, "mode") : null;
    if (colInfo.canonical === "json" || colInfo.canonical === "jsonb") {
      codec = "json";
    } else if (colInfo.canonical === "timestamp") {
      if (mode === null || mode === "date") codec = "pg_timestamp";
      else if (mode === "string") codec = "identity";
      else return null;
    } else if (colInfo.canonical === "bigint") {
      if (mode === "bigint") return null;
    }
  }

  return {
    jsName,
    sqlName,
    codec,
    notNull,
    primaryKey,
    hasStaticDefault,
    ...(staticDefaultJs !== undefined ? { staticDefaultJs } : {}),
    hasDynamicDefault,
    hasOnUpdate,
  };
}

function collectTables(
  sf: ts.SourceFile,
  source: string,
  imports: DrizzleImports,
): Map<string, TableSchemaIR> {
  const tables = new Map<string, TableSchemaIR>();

  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    if ((stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;

    for (const decl of stmt.declarationList.declarations) {
      if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
      const init = unwrapParens(decl.initializer);
      if (!ts.isCallExpression(init) || !ts.isIdentifier(init.expression)) continue;

      const dialect = imports.tableFns.get(init.expression.text);
      if (!dialect) continue;
      if (init.arguments.length < 2) continue;

      const nameArg = unwrapParens(init.arguments[0]!);
      const colsArg = unwrapParens(init.arguments[1]!);
      if (
        (!ts.isStringLiteral(nameArg) && !ts.isNoSubstitutionTemplateLiteral(nameArg)) ||
        !ts.isObjectLiteralExpression(colsArg)
      ) {
        continue;
      }

      const columns: ColumnSchemaIR[] = [];
      const columnByJsName = new Map<string, ColumnSchemaIR>();
      let ok = true;

      for (const prop of colsArg.properties) {
        if (!ts.isPropertyAssignment(prop)) {
          ok = false;
          break;
        }
        const jsName = getPropertyKeyName(prop.name);
        if (!jsName) {
          ok = false;
          break;
        }
        const col = analyzeColumnBuilder(jsName, prop.initializer, dialect, imports, sf, source);
        if (!col) {
          ok = false;
          break;
        }
        columns.push(col);
        columnByJsName.set(jsName, col);
      }

      if (ok && columns.length > 0) {
        tables.set(decl.name.text, {
          varName: decl.name.text,
          sqlName: nameArg.text,
          dialect,
          columns,
          columnByJsName,
        });
      }
    }
  }

  return tables;
}

export interface AnalyzedDbBinding {
  readonly id: number;
  readonly varName: string;
  readonly clientVarName: string;
  readonly driver: DrizzleDriver;
  readonly dialect: DrizzleDialect;
  readonly declStmt: ts.VariableStatement;
  readonly decl: ts.VariableDeclaration;
  readonly drizzleCall: ts.CallExpression;
  readonly clientExpr: ts.Expression;
  readonly scopeNode: ts.Node;
  readonly initialShadowed: ReadonlySet<string>;
  readonly isTopLevel: boolean;
  readonly isExported: boolean;
  readonly canEliminateDrizzleCall: boolean;
}

export interface AnalyzedQuerySite {
  readonly db: AnalyzedDbBinding;
  readonly replaceNode: ts.CallExpression;
  readonly ir: DrizzleQueryIR;
  readonly siteLabel: string;
}

export interface DrizzleFallbackDiagnostic {
  readonly site: string;
  readonly reason: string;
}

export interface DrizzleAnalysisResult {
  readonly tables: ReadonlyMap<string, TableSchemaIR>;
  readonly dbBindings: ReadonlyArray<AnalyzedDbBinding>;
  readonly queries: ReadonlyArray<AnalyzedQuerySite>;
  readonly fallbacks: ReadonlyArray<DrizzleFallbackDiagnostic>;
}

function isSimpleDrizzleOptions(arg: ts.Expression): boolean {
  const n = unwrapParens(arg);
  if (!ts.isObjectLiteralExpression(n)) return false;
  for (const prop of n.properties) {
    if (ts.isSpreadAssignment(prop)) return false;
    const key = ts.isPropertyAssignment(prop)
      ? getPropertyKeyName(prop.name)
      : ts.isShorthandPropertyAssignment(prop)
        ? prop.name.text
        : null;
    if (key !== "schema") return false;
  }
  return true;
}

/**
 * Extract the raw driver client expression from `drizzle(...)`:
 *   - `drizzle(client)` or `drizzle(client, { schema })` -> `client`
 *   - `drizzle({ client })` or `drizzle({ client, schema })` -> `client`
 *   - Rejects string URLs/paths (`drizzle(":memory:")`), `{ connection: ... }`,
 *     or config objects with `logger`, `cache`, `casing`, or spreads.
 */
function extractDrizzleClientExpr(init: ts.CallExpression): ts.Expression | null {
  if (init.arguments.length < 1 || init.arguments.length > 2) return null;
  const first = unwrapParens(init.arguments[0]!);

  if (
    ts.isStringLiteral(first) ||
    ts.isNoSubstitutionTemplateLiteral(first) ||
    ts.isTemplateExpression(first)
  ) {
    return null;
  }

  if (ts.isObjectLiteralExpression(first)) {
    if (init.arguments.length !== 1) return null;
    let clientExpr: ts.Expression | null = null;
    for (const prop of first.properties) {
      if (!ts.isPropertyAssignment(prop) && !ts.isShorthandPropertyAssignment(prop)) return null;
      const key = ts.isPropertyAssignment(prop) ? getPropertyKeyName(prop.name) : prop.name.text;
      if (key === "client") {
        clientExpr = ts.isPropertyAssignment(prop) ? prop.initializer : prop.name;
      } else if (key === "schema") {
        // schema-only option does not alter SQL builder output
      } else {
        return null;
      }
    }
    return clientExpr;
  }

  if (init.arguments.length === 2 && !isSimpleDrizzleOptions(init.arguments[1]!)) {
    return null;
  }
  return init.arguments[0]!;
}

function findEnclosingScope(node: ts.Node): ts.Node {
  let cur: ts.Node | undefined = node.parent;
  while (cur) {
    if (ts.isBlock(cur) || ts.isSourceFile(cur) || ts.isModuleBlock(cur)) {
      return cur;
    }
    cur = cur.parent;
  }
  return node.getSourceFile();
}

function containsUnsafeSqlOrColumn(
  node: ts.Node,
  imports: DrizzleImports,
  tables: ReadonlyMap<string, TableSchemaIR>,
  shadowed: ReadonlySet<string>,
): string | null {
  let found: string | null = null;
  const visit = (n: ts.Node) => {
    if (found) return;
    if (ts.isTaggedTemplateExpression(n) && ts.isIdentifier(n.tag)) {
      if (imports.sqlTagNames.has(n.tag.text) && !shadowed.has(n.tag.text)) {
        found = "sql tagged template fragment";
        return;
      }
    }
    if (ts.isCallExpression(n) && ts.isPropertyAccessExpression(n.expression) && ts.isIdentifier(n.expression.expression)) {
      if (imports.sqlTagNames.has(n.expression.expression.text) && !shadowed.has(n.expression.expression.text)) {
        found = `sql.${n.expression.name.text}() fragment`;
        return;
      }
    }
    if (ts.isPropertyAccessExpression(n) && ts.isIdentifier(n.expression)) {
      const t = tables.get(n.expression.text);
      if (t && !shadowed.has(n.expression.text) && t.columnByJsName.has(n.name.text)) {
        found = `column expression ${n.expression.text}.${n.name.text} in value position`;
        return;
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(node);
  return found;
}

function resolveColumnRef(
  expr: ts.Expression,
  tables: ReadonlyMap<string, TableSchemaIR>,
  expectedDialect: DrizzleDialect,
  shadowed: ReadonlySet<string>,
): ColumnRefIR | null {
  const n = unwrapParens(expr);
  if (!ts.isPropertyAccessExpression(n) || !ts.isIdentifier(n.expression)) return null;
  const tableName = n.expression.text;
  if (shadowed.has(tableName)) return null;
  const table = tables.get(tableName);
  if (!table || table.dialect !== expectedDialect) return null;
  const col = table.columnByJsName.get(n.name.text);
  if (!col) return null;
  return { tableSqlName: table.sqlName, tableVarName: table.varName, col };
}

function safeExprSlice(expr: ts.Expression, sf: ts.SourceFile, source: string): string {
  const raw = source.slice(expr.getStart(sf), expr.getEnd());
  if (ts.isBinaryExpression(expr) && expr.operatorToken.kind === ts.SyntaxKind.CommaToken) {
    return `(${raw})`;
  }
  return raw;
}

function parseParamExpr(
  expr: ts.Expression,
  codec: ColumnCodec,
  imports: DrizzleImports,
  tables: ReadonlyMap<string, TableSchemaIR>,
  shadowed: ReadonlySet<string>,
  sf: ts.SourceFile,
  source: string,
): ParamExprIR {
  const unsafe = containsUnsafeSqlOrColumn(expr, imports, tables, shadowed);
  if (unsafe) {
    throw new AlloyDrizzleUnsupportedError(`Dynamic or unsafe expression in parameter: ${unsafe}`);
  }
  return { exprJs: safeExprSlice(expr, sf, source), codec };
}

function parseWhereExpr(
  expr: ts.Expression,
  expectedDialect: DrizzleDialect,
  imports: DrizzleImports,
  tables: ReadonlyMap<string, TableSchemaIR>,
  shadowed: ReadonlySet<string>,
  sf: ts.SourceFile,
  source: string,
): WhereExprIR {
  const n = unwrapParens(expr);
  if (!ts.isCallExpression(n) || !ts.isIdentifier(n.expression)) {
    throw new AlloyDrizzleUnsupportedError("Dynamic or non-static WHERE condition");
  }
  const fnName = n.expression.text;
  if (shadowed.has(fnName)) {
    throw new AlloyDrizzleUnsupportedError(`Shadowed filter operator ${fnName}`);
  }
  const canonical = imports.filterOps.get(fnName);
  if (!canonical) {
    throw new AlloyDrizzleUnsupportedError(`Unsupported WHERE operator: ${fnName}`);
  }

  const binOp = Object.hasOwn(BINARY_OP_MAP, canonical) ? BINARY_OP_MAP[canonical] : undefined;
  if (binOp) {
    if (n.arguments.length !== 2) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() requires 2 arguments`);
    }
    const left = resolveColumnRef(n.arguments[0]!, tables, expectedDialect, shadowed);
    if (!left) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() LHS must be a static table.column`);
    }
    const rightCol = resolveColumnRef(n.arguments[1]!, tables, expectedDialect, shadowed);
    if (rightCol) {
      return { kind: "binary", op: binOp, left, right: { kind: "col", ref: rightCol } };
    }
    const param = parseParamExpr(
      n.arguments[1]!,
      left.col.codec,
      imports,
      tables,
      shadowed,
      sf,
      source,
    );
    return { kind: "binary", op: binOp, left, right: { kind: "param", param } };
  }

  if (canonical === "isNull" || canonical === "isNotNull") {
    if (n.arguments.length !== 1) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() requires 1 argument`);
    }
    const col = resolveColumnRef(n.arguments[0]!, tables, expectedDialect, shadowed);
    if (!col) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() argument must be a static table.column`);
    }
    return { kind: "nullCheck", op: canonical === "isNull" ? "is null" : "is not null", col };
  }

  if (canonical === "between" || canonical === "notBetween") {
    if (n.arguments.length !== 3) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() requires 3 arguments`);
    }
    const col = resolveColumnRef(n.arguments[0]!, tables, expectedDialect, shadowed);
    if (!col) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() LHS must be a static table.column`);
    }
    const low = parseParamExpr(n.arguments[1]!, col.col.codec, imports, tables, shadowed, sf, source);
    const high = parseParamExpr(n.arguments[2]!, col.col.codec, imports, tables, shadowed, sf, source);
    return { kind: "between", negated: canonical === "notBetween", col, low, high };
  }

  if (canonical === "inArray" || canonical === "notInArray") {
    if (n.arguments.length !== 2) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() requires 2 arguments`);
    }
    const col = resolveColumnRef(n.arguments[0]!, tables, expectedDialect, shadowed);
    if (!col) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() LHS must be a static table.column`);
    }
    const listArg = unwrapParens(n.arguments[1]!);
    if (!ts.isArrayLiteralExpression(listArg)) {
      throw new AlloyDrizzleUnsupportedError(`${canonical}() requires a static array literal`);
    }
    const items: ParamExprIR[] = [];
    for (const el of listArg.elements) {
      if (ts.isSpreadElement(el) || ts.isOmittedExpression(el)) {
        throw new AlloyDrizzleUnsupportedError(`${canonical}() does not support spread elements`);
      }
      items.push(parseParamExpr(el, col.col.codec, imports, tables, shadowed, sf, source));
    }
    return { kind: "inArray", negated: canonical === "notInArray", col, items };
  }

  if (canonical === "and" || canonical === "or") {
    if (n.arguments.length === 0) {
      throw new AlloyDrizzleUnsupportedError(`Empty ${canonical}()`);
    }
    const items: WhereExprIR[] = [];
    for (const arg of n.arguments) {
      items.push(parseWhereExpr(arg, expectedDialect, imports, tables, shadowed, sf, source));
    }
    return { kind: "logic", op: canonical, items };
  }

  if (canonical === "not") {
    if (n.arguments.length !== 1) {
      throw new AlloyDrizzleUnsupportedError("not() requires 1 argument");
    }
    const inner = parseWhereExpr(n.arguments[0]!, expectedDialect, imports, tables, shadowed, sf, source);
    return { kind: "not", inner };
  }

  throw new AlloyDrizzleUnsupportedError(`Unsupported WHERE operator: ${canonical}`);
}

function allLeavesNullable(
  nodes: ReadonlyArray<ProjectionNodeIR>,
  nullableTables: ReadonlySet<string>,
): boolean {
  if (nodes.length === 0) return false;
  for (const n of nodes) {
    if (n.kind === "column") {
      if (!nullableTables.has(n.colRef.tableVarName)) return false;
    } else if (!allLeavesNullable(n.fields, nullableTables)) {
      return false;
    }
  }
  return true;
}

function parseProjectionObject(
  obj: ts.ObjectLiteralExpression,
  expectedDialect: DrizzleDialect,
  tables: ReadonlyMap<string, TableSchemaIR>,
  shadowed: ReadonlySet<string>,
  tableQualified: boolean,
  nullableTables: ReadonlySet<string>,
): ProjectionIR {
  const flatColumns: Array<{ readonly colRef: ColumnRefIR }> = [];

  const parseNodes = (lit: ts.ObjectLiteralExpression): ProjectionNodeIR[] => {
    const nodes: ProjectionNodeIR[] = [];
    for (const prop of lit.properties) {
      if (!ts.isPropertyAssignment(prop) && !ts.isShorthandPropertyAssignment(prop)) {
        throw new AlloyDrizzleUnsupportedError("Spread or method in projection object");
      }
      const outKey = ts.isPropertyAssignment(prop) ? getPropertyKeyName(prop.name) : prop.name.text;
      if (!outKey) {
        throw new AlloyDrizzleUnsupportedError("Computed property key in projection");
      }
      const valExpr = ts.isPropertyAssignment(prop) ? unwrapParens(prop.initializer) : prop.name;

      // 1. Direct column ref: `users.id`
      const colRef = resolveColumnRef(valExpr, tables, expectedDialect, shadowed);
      if (colRef) {
        const flatIndex = flatColumns.length;
        flatColumns.push({ colRef });
        nodes.push({ kind: "column", outKey, colRef, flatIndex });
        continue;
      }

      // 2. Whole table reference: `{ user: users }`
      if (ts.isIdentifier(valExpr) && !shadowed.has(valExpr.text)) {
        const tbl = tables.get(valExpr.text);
        if (tbl && tbl.dialect === expectedDialect) {
          const fields: ProjectionNodeIR[] = [];
          for (const col of tbl.columns) {
            const cRef: ColumnRefIR = {
              tableSqlName: tbl.sqlName,
              tableVarName: tbl.varName,
              col,
            };
            const flatIndex = flatColumns.length;
            flatColumns.push({ colRef: cRef });
            fields.push({ kind: "column", outKey: col.jsName, colRef: cRef, flatIndex });
          }
          const nullableGroup = nullableTables.has(tbl.varName);
          nodes.push({ kind: "nested", outKey, fields, ...(nullableGroup ? { nullableGroup: true } : {}) });
          continue;
        }
      }

      // 3. Nested object literal: `{ profile: { id: users.id, email: users.email } }`
      if (ts.isObjectLiteralExpression(valExpr)) {
        const fields = parseNodes(valExpr);
        const nullableGroup = allLeavesNullable(fields, nullableTables);
        nodes.push({ kind: "nested", outKey, fields, ...(nullableGroup ? { nullableGroup: true } : {}) });
        continue;
      }

      throw new AlloyDrizzleUnsupportedError(`Unsupported projection expression for key "${outKey}"`);
    }
    return nodes;
  };

  const tree = parseNodes(obj);
  if (flatColumns.length === 0) {
    throw new AlloyDrizzleUnsupportedError("Empty projection object");
  }
  return { flatColumns, tree, isTableQualified: tableQualified };
}

function parseInsertRowObject(
  obj: ts.ObjectLiteralExpression,
  table: TableSchemaIR,
  imports: DrizzleImports,
  tables: ReadonlyMap<string, TableSchemaIR>,
  shadowed: ReadonlySet<string>,
  sf: ts.SourceFile,
  source: string,
): InsertRowIR {
  const valuesByJsName = new Map<string, InsertValueIR>();
  for (const prop of obj.properties) {
    if (!ts.isPropertyAssignment(prop) && !ts.isShorthandPropertyAssignment(prop)) {
      throw new AlloyDrizzleUnsupportedError("Dynamic spread in insert().values()");
    }
    const key = ts.isPropertyAssignment(prop) ? getPropertyKeyName(prop.name) : prop.name.text;
    if (!key) {
      throw new AlloyDrizzleUnsupportedError("Computed key in insert().values()");
    }
    const col = table.columnByJsName.get(key);
    if (!col) {
      throw new AlloyDrizzleUnsupportedError(`Unknown column "${key}" on table "${table.sqlName}"`);
    }
    const valExpr = ts.isPropertyAssignment(prop) ? prop.initializer : prop.name;
    const unwrapped = unwrapParens(valExpr);
    if (ts.isIdentifier(unwrapped) && unwrapped.text === "undefined") {
      continue;
    }
    const unsafe = containsUnsafeSqlOrColumn(valExpr, imports, tables, shadowed);
    if (unsafe) {
      throw new AlloyDrizzleUnsupportedError(`Dynamic SQL in insert().values() for "${key}": ${unsafe}`);
    }
    valuesByJsName.set(key, {
      exprJs: safeExprSlice(valExpr, sf, source),
      isLiteral: isStaticScalarLiteral(valExpr),
    });
  }
  return { valuesByJsName };
}

interface ChainStep {
  readonly method: string;
  readonly call: ts.CallExpression;
}

const TERMINAL_METHODS = new Set<TerminalKind>(["all", "get", "run", "values", "execute", "toSQL"]);

function extractChainFromRoot(dbIdent: ts.Identifier): {
  readonly steps: ReadonlyArray<ChainStep>;
  readonly outermost: ts.CallExpression;
} | null {
  const steps: ChainStep[] = [];
  let cur: ts.Node = dbIdent;

  while (cur.parent && ts.isPropertyAccessExpression(cur.parent) && cur.parent.expression === cur) {
    const propAccess = cur.parent;
    if (!propAccess.parent || !ts.isCallExpression(propAccess.parent) || propAccess.parent.expression !== propAccess) {
      return null;
    }
    const call = propAccess.parent;
    steps.push({ method: propAccess.name.text, call });
    cur = call;
  }

  if (steps.length === 0) return null;
  return { steps, outermost: steps[steps.length - 1]!.call };
}

function isDirectAsyncReturn(node: ts.Node, parent: ts.Node): boolean {
  if (ts.isReturnStatement(parent) && parent.expression === node) {
    let cur: ts.Node | undefined = parent.parent;
    while (cur) {
      if (ts.isFunctionLike(cur)) {
        return Boolean(
          ts.canHaveModifiers(cur) &&
            ts.getModifiers(cur)?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword),
        );
      }
      cur = cur.parent;
    }
  }
  if (ts.isArrowFunction(parent) && parent.body === node) {
    return Boolean(
      ts.canHaveModifiers(parent) &&
        ts.getModifiers(parent)?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword),
    );
  }
  return false;
}

function determineTerminal(
  steps: ReadonlyArray<ChainStep>,
  outermost: ts.CallExpression,
): { readonly bodySteps: ReadonlyArray<ChainStep>; readonly terminal: TerminalKind } {
  const last = steps[steps.length - 1]!;
  if (TERMINAL_METHODS.has(last.method as TerminalKind)) {
    if (last.call.arguments.length !== 0) {
      throw new AlloyDrizzleUnsupportedError(`Terminal .${last.method}() with arguments is unsupported`);
    }
    return { bodySteps: steps.slice(0, -1), terminal: last.method as TerminalKind };
  }

  // If there is no explicit terminal method, only compile when directly awaited (`await db.select()...`)
  // or directly returned from an `async` function (which immediately awaits the thenable).
  let cur: ts.Node = outermost;
  let parent: ts.Node | undefined = outermost.parent;
  while (parent && ts.isParenthesizedExpression(parent)) {
    cur = parent;
    parent = parent.parent;
  }
  if (parent && (ts.isAwaitExpression(parent) || isDirectAsyncReturn(cur, parent))) {
    return { bodySteps: steps, terminal: "await" };
  }

  throw new AlloyDrizzleUnsupportedError(
    "Non-terminal query builder (may escape or be conditionally extended at runtime)",
  );
}

function resolveTableIdent(
  expr: ts.Expression,
  tables: ReadonlyMap<string, TableSchemaIR>,
  expectedDialect: DrizzleDialect,
  shadowed: ReadonlySet<string>,
): TableSchemaIR {
  const n = unwrapParens(expr);
  if (!ts.isIdentifier(n) || shadowed.has(n.text)) {
    throw new AlloyDrizzleUnsupportedError("Expected static table identifier");
  }
  const t = tables.get(n.text);
  if (!t) {
    throw new AlloyDrizzleUnsupportedError(`Unknown Drizzle table "${n.text}"`);
  }
  if (t.dialect !== expectedDialect) {
    throw new AlloyDrizzleUnsupportedError(
      `Table "${t.sqlName}" dialect (${t.dialect}) does not match db dialect (${expectedDialect})`,
    );
  }
  return t;
}

function parseQueryChain(
  db: Omit<AnalyzedDbBinding, "canEliminateDrizzleCall">,
  steps: ReadonlyArray<ChainStep>,
  outermost: ts.CallExpression,
  imports: DrizzleImports,
  tables: ReadonlyMap<string, TableSchemaIR>,
  shadowed: ReadonlySet<string>,
  sf: ts.SourceFile,
  source: string,
): DrizzleQueryIR {
  const { bodySteps, terminal } = determineTerminal(steps, outermost);
  if (bodySteps.length === 0) {
    throw new AlloyDrizzleUnsupportedError("Empty Drizzle query chain");
  }

  const first = bodySteps[0]!;
  const rest = bodySteps.slice(1);

  if (first.method === "select" || first.method === "selectDistinct") {
    const distinct = first.method === "selectDistinct";
    if (first.call.arguments.length > 1) {
      throw new AlloyDrizzleUnsupportedError(`${first.method}() accepts at most 1 argument`);
    }
    const projArg = first.call.arguments[0] ? unwrapParens(first.call.arguments[0]) : undefined;
    if (projArg && !ts.isObjectLiteralExpression(projArg)) {
      throw new AlloyDrizzleUnsupportedError(`${first.method}() projection must be a static object literal`);
    }

    let fromTable: TableSchemaIR | undefined;
    const joins: JoinIR[] = [];
    let where: WhereExprIR | undefined;
    const orderBy: OrderByItemIR[] = [];
    let limit: ParamExprIR | undefined;
    let offset: ParamExprIR | undefined;

    for (const step of rest) {
      switch (step.method) {
        case "from": {
          if (fromTable || step.call.arguments.length !== 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .from() call");
          }
          fromTable = resolveTableIdent(step.call.arguments[0]!, tables, db.dialect, shadowed);
          break;
        }
        case "innerJoin":
        case "leftJoin":
        case "rightJoin":
        case "fullJoin": {
          if (!fromTable || step.call.arguments.length !== 2) {
            throw new AlloyDrizzleUnsupportedError(`Invalid .${step.method}() call`);
          }
          const joinTable = resolveTableIdent(step.call.arguments[0]!, tables, db.dialect, shadowed);
          const on = parseWhereExpr(
            step.call.arguments[1]!,
            db.dialect,
            imports,
            tables,
            shadowed,
            sf,
            source,
          );
          const kind =
            step.method === "innerJoin"
              ? "inner"
              : step.method === "leftJoin"
                ? "left"
                : step.method === "rightJoin"
                  ? "right"
                  : "full";
          joins.push({ kind, table: joinTable, on });
          break;
        }
        case "where": {
          if (where || step.call.arguments.length !== 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid or duplicate .where() call");
          }
          where = parseWhereExpr(step.call.arguments[0]!, db.dialect, imports, tables, shadowed, sf, source);
          break;
        }
        case "orderBy": {
          if (orderBy.length > 0 || step.call.arguments.length === 0) {
            throw new AlloyDrizzleUnsupportedError("Invalid or duplicate .orderBy()");
          }
          for (const arg of step.call.arguments) {
            const u = unwrapParens(arg);
            if (ts.isCallExpression(u) && ts.isIdentifier(u.expression) && !shadowed.has(u.expression.text)) {
              const dir = imports.orderOps.get(u.expression.text);
              if (!dir || u.arguments.length !== 1) {
                throw new AlloyDrizzleUnsupportedError(`Unsupported orderBy operator: ${u.expression.text}`);
              }
              const col = resolveColumnRef(u.arguments[0]!, tables, db.dialect, shadowed);
              if (!col) {
                throw new AlloyDrizzleUnsupportedError("orderBy() requires static table.column");
              }
              orderBy.push({ col, direction: dir });
            } else {
              const col = resolveColumnRef(u, tables, db.dialect, shadowed);
              if (!col) {
                throw new AlloyDrizzleUnsupportedError("orderBy() requires static table.column or asc/desc");
              }
              orderBy.push({ col, direction: "bare" });
            }
          }
          break;
        }
        case "limit": {
          if (limit || step.call.arguments.length !== 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .limit() call");
          }
          limit = parseParamExpr(step.call.arguments[0]!, "identity", imports, tables, shadowed, sf, source);
          break;
        }
        case "offset": {
          if (offset || step.call.arguments.length !== 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .offset() call");
          }
          offset = parseParamExpr(step.call.arguments[0]!, "identity", imports, tables, shadowed, sf, source);
          break;
        }
        default:
          throw new AlloyDrizzleUnsupportedError(`Unsupported select chain method: .${step.method}()`);
      }
    }

    if (!fromTable) {
      throw new AlloyDrizzleUnsupportedError("select() missing .from()");
    }
    const nullableTables = new Set<string>();
    const seenTables = [fromTable.varName];
    for (const j of joins) {
      if (j.kind === "left") {
        nullableTables.add(j.table.varName);
      } else if (j.kind === "right") {
        for (const t of seenTables) nullableTables.add(t);
      } else if (j.kind === "full") {
        for (const t of seenTables) nullableTables.add(t);
        nullableTables.add(j.table.varName);
      }
      seenTables.push(j.table.varName);
    }
    const isTableQualified = joins.length > 0;
    const projection = projArg
      ? parseProjectionObject(projArg, db.dialect, tables, shadowed, isTableQualified, nullableTables)
      : joins.length === 0
        ? buildFullTableProjection(fromTable, false)
        : (() => {
            throw new AlloyDrizzleUnsupportedError(
              "Unprojected select() with joins falls back to native Drizzle",
            );
          })();

    return {
      kind: "select",
      dialect: db.dialect,
      driver: db.driver,
      distinct,
      from: fromTable,
      joins,
      projection,
      ...(where ? { where } : {}),
      orderBy,
      ...(limit ? { limit } : {}),
      ...(offset ? { offset } : {}),
      terminal,
    };
  }

  if (first.method === "insert") {
    if (first.call.arguments.length !== 1) {
      throw new AlloyDrizzleUnsupportedError("insert() requires 1 table argument");
    }
    const table = resolveTableIdent(first.call.arguments[0]!, tables, db.dialect, shadowed);
    let rows: InsertRowIR[] | undefined;
    let onConflictDoNothing = false;
    let returning: ProjectionIR | undefined;

    for (const step of rest) {
      switch (step.method) {
        case "values": {
          if (rows || step.call.arguments.length !== 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .values() call");
          }
          const arg = unwrapParens(step.call.arguments[0]!);
          if (ts.isObjectLiteralExpression(arg)) {
            rows = [parseInsertRowObject(arg, table, imports, tables, shadowed, sf, source)];
          } else if (ts.isArrayLiteralExpression(arg)) {
            if (arg.elements.length === 0) {
              throw new AlloyDrizzleUnsupportedError("Empty .values([])");
            }
            rows = [];
            for (const el of arg.elements) {
              if (ts.isSpreadElement(el) || ts.isOmittedExpression(el)) {
                throw new AlloyDrizzleUnsupportedError("Spread in .values([...])");
              }
              const u = unwrapParens(el);
              if (!ts.isObjectLiteralExpression(u)) {
                throw new AlloyDrizzleUnsupportedError("Dynamic element in .values([...])");
              }
              rows.push(parseInsertRowObject(u, table, imports, tables, shadowed, sf, source));
            }
          } else {
            throw new AlloyDrizzleUnsupportedError("Dynamic object in .values()");
          }
          break;
        }
        case "onConflictDoNothing": {
          if (step.call.arguments.length !== 0) {
            throw new AlloyDrizzleUnsupportedError("onConflictDoNothing(config) falls back");
          }
          onConflictDoNothing = true;
          break;
        }
        case "returning": {
          if (returning || step.call.arguments.length > 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .returning() call");
          }
          if (step.call.arguments.length === 0) {
            returning = buildFullTableProjection(table, false);
          } else {
            const pArg = unwrapParens(step.call.arguments[0]!);
            if (!ts.isObjectLiteralExpression(pArg)) {
              throw new AlloyDrizzleUnsupportedError(".returning() requires static object literal");
            }
            returning = parseProjectionObject(pArg, db.dialect, tables, shadowed, false, new Set());
          }
          break;
        }
        default:
          throw new AlloyDrizzleUnsupportedError(`Unsupported insert chain method: .${step.method}()`);
      }
    }

    if (!rows) {
      throw new AlloyDrizzleUnsupportedError("insert() missing .values()");
    }
    return {
      kind: "insert",
      dialect: db.dialect,
      driver: db.driver,
      table,
      rows,
      onConflictDoNothing,
      ...(returning ? { returning } : {}),
      terminal,
    };
  }

  if (first.method === "update") {
    if (first.call.arguments.length !== 1) {
      throw new AlloyDrizzleUnsupportedError("update() requires 1 table argument");
    }
    const table = resolveTableIdent(first.call.arguments[0]!, tables, db.dialect, shadowed);
    let assignments: UpdateAssignIR[] | undefined;
    let where: WhereExprIR | undefined;
    let returning: ProjectionIR | undefined;

    for (const step of rest) {
      switch (step.method) {
        case "set": {
          if (assignments || step.call.arguments.length !== 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .set() call");
          }
          const arg = unwrapParens(step.call.arguments[0]!);
          if (!ts.isObjectLiteralExpression(arg)) {
            throw new AlloyDrizzleUnsupportedError("Dynamic object in update().set()");
          }
          assignments = [];
          for (const prop of arg.properties) {
            if (!ts.isPropertyAssignment(prop) && !ts.isShorthandPropertyAssignment(prop)) {
              throw new AlloyDrizzleUnsupportedError("Spread in update().set()");
            }
            const key = ts.isPropertyAssignment(prop) ? getPropertyKeyName(prop.name) : prop.name.text;
            if (!key) throw new AlloyDrizzleUnsupportedError("Computed key in update().set()");
            const col = table.columnByJsName.get(key);
            if (!col) throw new AlloyDrizzleUnsupportedError(`Unknown column "${key}" on "${table.sqlName}"`);
            const valExpr = ts.isPropertyAssignment(prop) ? prop.initializer : prop.name;
            const unwrapped = unwrapParens(valExpr);
            if (ts.isIdentifier(unwrapped) && unwrapped.text === "undefined") continue;
            const unsafe = containsUnsafeSqlOrColumn(valExpr, imports, tables, shadowed);
            if (unsafe) {
              throw new AlloyDrizzleUnsupportedError(`Dynamic SQL in update().set() for "${key}": ${unsafe}`);
            }
            assignments.push({ col, valueJs: safeExprSlice(valExpr, sf, source) });
          }
          if (assignments.length === 0) {
            throw new AlloyDrizzleUnsupportedError("Empty update().set({})");
          }
          break;
        }
        case "where": {
          if (where || step.call.arguments.length !== 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .where() call");
          }
          where = parseWhereExpr(step.call.arguments[0]!, db.dialect, imports, tables, shadowed, sf, source);
          break;
        }
        case "returning": {
          if (returning || step.call.arguments.length > 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .returning() call");
          }
          if (step.call.arguments.length === 0) {
            returning = buildFullTableProjection(table, false);
          } else {
            const pArg = unwrapParens(step.call.arguments[0]!);
            if (!ts.isObjectLiteralExpression(pArg)) {
              throw new AlloyDrizzleUnsupportedError(".returning() requires static object literal");
            }
            returning = parseProjectionObject(pArg, db.dialect, tables, shadowed, false, new Set());
          }
          break;
        }
        default:
          throw new AlloyDrizzleUnsupportedError(`Unsupported update chain method: .${step.method}()`);
      }
    }

    if (!assignments) {
      throw new AlloyDrizzleUnsupportedError("update() missing .set()");
    }
    return {
      kind: "update",
      dialect: db.dialect,
      driver: db.driver,
      table,
      assignments,
      ...(where ? { where } : {}),
      ...(returning ? { returning } : {}),
      terminal,
    };
  }

  if (first.method === "delete") {
    if (first.call.arguments.length !== 1) {
      throw new AlloyDrizzleUnsupportedError("delete() requires 1 table argument");
    }
    const table = resolveTableIdent(first.call.arguments[0]!, tables, db.dialect, shadowed);
    let where: WhereExprIR | undefined;
    let returning: ProjectionIR | undefined;

    for (const step of rest) {
      switch (step.method) {
        case "where": {
          if (where || step.call.arguments.length !== 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .where() call");
          }
          where = parseWhereExpr(step.call.arguments[0]!, db.dialect, imports, tables, shadowed, sf, source);
          break;
        }
        case "returning": {
          if (returning || step.call.arguments.length > 1) {
            throw new AlloyDrizzleUnsupportedError("Invalid .returning() call");
          }
          if (step.call.arguments.length === 0) {
            returning = buildFullTableProjection(table, false);
          } else {
            const pArg = unwrapParens(step.call.arguments[0]!);
            if (!ts.isObjectLiteralExpression(pArg)) {
              throw new AlloyDrizzleUnsupportedError(".returning() requires static object literal");
            }
            returning = parseProjectionObject(pArg, db.dialect, tables, shadowed, false, new Set());
          }
          break;
        }
        default:
          throw new AlloyDrizzleUnsupportedError(`Unsupported delete chain method: .${step.method}()`);
      }
    }

    return {
      kind: "delete",
      dialect: db.dialect,
      driver: db.driver,
      table,
      ...(where ? { where } : {}),
      ...(returning ? { returning } : {}),
      terminal,
    };
  }

  throw new AlloyDrizzleUnsupportedError(`Unsupported Drizzle root method: db.${first.method}()`);
}

/**
 * Analyze a TypeScript/JavaScript module for static Drizzle schemas, db bindings,
 * and statically compilable query chains.
 */
export function analyzeDrizzleModule(
  sf: ts.SourceFile,
  source: string,
  imports: DrizzleImports,
): DrizzleAnalysisResult {
  const tables = collectTables(sf, source, imports);
  const rawBindings: Array<Omit<AnalyzedDbBinding, "canEliminateDrizzleCall">> = [];
  let nextDbId = 0;

  // 1. Discover all `const db = drizzle(client[, opts])` bindings across the module
  const findDbBindings = (node: ts.Node, shadowed: ReadonlySet<string>) => {
    const nextShadow = extendShadowedScope(node, shadowed);
    if (ts.isVariableStatement(node) && (node.declarationList.flags & ts.NodeFlags.Const) !== 0) {
      for (const decl of node.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        const init = unwrapParens(decl.initializer);
        if (!ts.isCallExpression(init) || !ts.isIdentifier(init.expression)) continue;
        const fnName = init.expression.text;
        if (nextShadow.has(fnName)) continue;
        const driverInfo = imports.drizzleFns.get(fnName);
        if (!driverInfo) continue;
        const clientExpr = extractDrizzleClientExpr(init);
        if (!clientExpr) continue;

        const id = nextDbId++;
        const scopeNode = findEnclosingScope(node);
        const initialShadowed = new Set(nextShadow);
        initialShadowed.delete(decl.name.text);
        rawBindings.push({
          id,
          varName: decl.name.text,
          clientVarName: `__ak_dr_c${id}`,
          driver: driverInfo.driver,
          dialect: driverInfo.dialect,
          declStmt: node,
          decl,
          drizzleCall: init,
          clientExpr,
          scopeNode,
          initialShadowed,
          isTopLevel: scopeNode === sf,
          isExported: isExportedStatement(node),
        });
      }
    }
    ts.forEachChild(node, (child) => findDbBindings(child, nextShadow));
  };
  findDbBindings(sf, new Set());

  // 2. For each db binding, collect all value references in its lexical scope and analyze query chains
  const queries: AnalyzedQuerySite[] = [];
  const fallbacks: DrizzleFallbackDiagnostic[] = [];
  const dbBindings: AnalyzedDbBinding[] = [];

  for (const rawDb of rawBindings) {
    const refs: Array<{ readonly ident: ts.Identifier; readonly shadowed: ReadonlySet<string> }> = [];
    const visitScope = (node: ts.Node, shadowed: ReadonlySet<string>) => {
      // Skip the declaration initializer itself
      if (node === rawDb.decl) return;
      const nextShadow =
        node === rawDb.scopeNode ? shadowed : extendShadowedScope(node, shadowed);
      if (node !== rawDb.scopeNode && nextShadow.has(rawDb.varName)) {
        return;
      }
      if (ts.isIdentifier(node) && node.text === rawDb.varName && isValueIdentifierReference(node)) {
        refs.push({ ident: node, shadowed: nextShadow });
        return;
      }
      // Track shorthand `{ db }` as an escape!
      if (ts.isShorthandPropertyAssignment(node) && node.name.text === rawDb.varName) {
        refs.push({ ident: node.name, shadowed: nextShadow });
        return;
      }
      // Track `export { db }` as an escape!
      if (ts.isExportDeclaration(node) && node.exportClause && ts.isNamedExports(node.exportClause)) {
        for (const el of node.exportClause.elements) {
          const local = el.propertyName ?? el.name;
          if (!el.isTypeOnly && ts.isIdentifier(local) && local.text === rawDb.varName) {
            refs.push({ ident: local, shadowed: nextShadow });
          }
        }
        return;
      }
      ts.forEachChild(node, (child) => visitScope(child, nextShadow));
    };
    visitScope(rawDb.scopeNode, rawDb.initialShadowed);

    let compiledCount = 0;
    let escapedOrFallback = rawDb.isExported;

    for (const ref of refs) {
      const chain = extractChainFromRoot(ref.ident);
      if (!chain) {
        escapedOrFallback = true;
        fallbacks.push({
          site: `drizzle:${rawDb.varName}`,
          reason: "db instance escapes as a value or non-chain reference",
        });
        continue;
      }
      try {
        const ir = parseQueryChain(
          rawDb,
          chain.steps,
          chain.outermost,
          imports,
          tables,
          ref.shadowed,
          sf,
          source,
        );
        const siteLabel = `drizzle:${rawDb.driver}:${ir.kind}:${
          ir.kind === "select" ? ir.from.sqlName : ir.table.sqlName
        }`;
        queries.push({
          db: { ...rawDb, canEliminateDrizzleCall: false }, // updated after loop
          replaceNode: chain.outermost,
          ir,
          siteLabel,
        });
        compiledCount++;
      } catch (err) {
        escapedOrFallback = true;
        fallbacks.push({
          site: `drizzle:${rawDb.varName}.${chain.steps[0]?.method ?? "?"}`,
          reason: err instanceof Error ? err.message : String(err),
        });
      }
    }

    const canEliminateDrizzleCall = compiledCount > 0 && !escapedOrFallback;
    const finalDb: AnalyzedDbBinding = { ...rawDb, canEliminateDrizzleCall };
    if (compiledCount > 0) {
      dbBindings.push(finalDb);
    }
  }

  // Re-point each query's `db` reference to its finalized AnalyzedDbBinding
  const dbById = new Map<number, AnalyzedDbBinding>();
  for (const d of dbBindings) dbById.set(d.id, d);

  const finalizedQueries: AnalyzedQuerySite[] = queries.map((q) => ({
    ...q,
    db: dbById.get(q.db.id)!,
  }));

  return { tables, dbBindings, queries: finalizedQueries, fallbacks };
}
