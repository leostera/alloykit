/**
 * Pure Intermediate Representation & static SQL partial evaluator for @alloykit/drizzle.
 * Zero dependency on TypeScript, Drizzle, or any bundler.
 */

export class AlloyDrizzleUnsupportedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AlloyDrizzleUnsupportedError";
  }
}

export type DrizzleDialect = "sqlite" | "pg";

export type DrizzleDriver =
  | "d1"
  | "bun-sqlite"
  | "better-sqlite3"
  | "postgres-js"
  | "node-postgres"
  | "neon-http"
  | "pglite";

export type ColumnCodec =
  | "identity"
  | "sqlite_boolean"
  | "sqlite_timestamp"
  | "sqlite_timestamp_ms"
  | "pg_timestamp"
  | "json";

export interface ColumnSchemaIR {
  readonly jsName: string;
  readonly sqlName: string;
  readonly codec: ColumnCodec;
  readonly notNull: boolean;
  readonly primaryKey: boolean;
  readonly hasStaticDefault: boolean;
  readonly staticDefaultJs?: string;
  readonly hasDynamicDefault: boolean;
  readonly hasOnUpdate: boolean;
}

export interface TableSchemaIR {
  readonly varName: string;
  readonly sqlName: string;
  readonly dialect: DrizzleDialect;
  readonly columns: ReadonlyArray<ColumnSchemaIR>;
  readonly columnByJsName: ReadonlyMap<string, ColumnSchemaIR>;
}

export interface ColumnRefIR {
  readonly tableSqlName: string;
  readonly tableVarName: string;
  readonly col: ColumnSchemaIR;
}

export interface ParamExprIR {
  readonly exprJs: string;
  readonly codec: ColumnCodec;
  /** Optional runtime fallback expression when `exprJs` evaluates to `undefined` (for INSERT values). */
  readonly undefFallbackJs?: string;
}

export type WhereExprIR =
  | {
      readonly kind: "binary";
      readonly op: "=" | "<>" | ">" | ">=" | "<" | "<=" | "like" | "not like" | "ilike" | "not ilike";
      readonly left: ColumnRefIR;
      readonly right: { readonly kind: "col"; readonly ref: ColumnRefIR } | { readonly kind: "param"; readonly param: ParamExprIR };
    }
  | {
      readonly kind: "nullCheck";
      readonly op: "is null" | "is not null";
      readonly col: ColumnRefIR;
    }
  | {
      readonly kind: "between";
      readonly negated: boolean;
      readonly col: ColumnRefIR;
      readonly low: ParamExprIR;
      readonly high: ParamExprIR;
    }
  | {
      readonly kind: "inArray";
      readonly negated: boolean;
      readonly col: ColumnRefIR;
      readonly items: ReadonlyArray<ParamExprIR>;
    }
  | {
      readonly kind: "logic";
      readonly op: "and" | "or";
      readonly items: ReadonlyArray<WhereExprIR>;
    }
  | {
      readonly kind: "not";
      readonly inner: WhereExprIR;
    };

export interface OrderByItemIR {
  readonly col: ColumnRefIR;
  readonly direction: "asc" | "desc" | "bare";
}

export interface JoinIR {
  readonly kind: "inner" | "left" | "right" | "full";
  readonly table: TableSchemaIR;
  readonly on: WhereExprIR;
}

export type ProjectionNodeIR =
  | {
      readonly kind: "column";
      readonly outKey: string;
      readonly colRef: ColumnRefIR;
      readonly flatIndex: number;
    }
  | {
      readonly kind: "nested";
      readonly outKey: string;
      readonly fields: ReadonlyArray<ProjectionNodeIR>;
      /** True when all leaf columns come from outer-joined (nullable) tables: collapses to `null` if every leaf is `null`. */
      readonly nullableGroup?: boolean;
    };

export interface ProjectionIR {
  readonly flatColumns: ReadonlyArray<{ readonly colRef: ColumnRefIR; readonly sqlAlias?: string }>;
  readonly tree: ReadonlyArray<ProjectionNodeIR>;
  readonly isTableQualified: boolean;
}

export type TerminalKind = "all" | "get" | "run" | "values" | "execute" | "toSQL" | "await";

export interface SelectQueryIR {
  readonly kind: "select";
  readonly dialect: DrizzleDialect;
  readonly driver: DrizzleDriver;
  readonly distinct: boolean;
  readonly from: TableSchemaIR;
  readonly joins: ReadonlyArray<JoinIR>;
  readonly projection: ProjectionIR;
  readonly where?: WhereExprIR;
  readonly orderBy: ReadonlyArray<OrderByItemIR>;
  readonly limit?: ParamExprIR;
  readonly offset?: ParamExprIR;
  readonly terminal: TerminalKind;
}

export interface InsertValueIR {
  readonly exprJs: string;
  readonly isLiteral: boolean;
}

export interface InsertRowIR {
  readonly valuesByJsName: ReadonlyMap<string, InsertValueIR>;
}

export interface InsertQueryIR {
  readonly kind: "insert";
  readonly dialect: DrizzleDialect;
  readonly driver: DrizzleDriver;
  readonly table: TableSchemaIR;
  readonly rows: ReadonlyArray<InsertRowIR>;
  readonly onConflictDoNothing: boolean;
  readonly returning?: ProjectionIR;
  readonly terminal: TerminalKind;
}

export interface UpdateAssignIR {
  readonly col: ColumnSchemaIR;
  readonly valueJs: string;
}

export interface UpdateQueryIR {
  readonly kind: "update";
  readonly dialect: DrizzleDialect;
  readonly driver: DrizzleDriver;
  readonly table: TableSchemaIR;
  readonly assignments: ReadonlyArray<UpdateAssignIR>;
  readonly where?: WhereExprIR;
  readonly returning?: ProjectionIR;
  readonly terminal: TerminalKind;
}

export interface DeleteQueryIR {
  readonly kind: "delete";
  readonly dialect: DrizzleDialect;
  readonly driver: DrizzleDriver;
  readonly table: TableSchemaIR;
  readonly where?: WhereExprIR;
  readonly returning?: ProjectionIR;
  readonly terminal: TerminalKind;
}

export type DrizzleQueryIR = SelectQueryIR | InsertQueryIR | UpdateQueryIR | DeleteQueryIR;

export interface CompiledSql {
  readonly sql: string;
  readonly params: ReadonlyArray<ParamExprIR>;
}

/** Quote an SQL identifier following Drizzle's SQLite & Postgres double-quote convention. */
export function quoteIdent(name: string): string {
  return `"${name.replace(/"/g, '""')}"`;
}

function qualCol(ref: ColumnRefIR): string {
  return `${quoteIdent(ref.tableSqlName)}.${quoteIdent(ref.col.sqlName)}`;
}

class SqlBuilder {
  readonly params: ParamExprIR[] = [];
  constructor(private readonly dialect: DrizzleDialect) {}

  placeholder(param: ParamExprIR): string {
    this.params.push(param);
    return this.dialect === "pg" ? `$${this.params.length}` : "?";
  }
}

function compileWhere(expr: WhereExprIR, b: SqlBuilder): string {
  switch (expr.kind) {
    case "binary": {
      const lhs = qualCol(expr.left);
      const rhs =
        expr.right.kind === "col" ? qualCol(expr.right.ref) : b.placeholder(expr.right.param);
      return `${lhs} ${expr.op} ${rhs}`;
    }
    case "nullCheck":
      return `${qualCol(expr.col)} ${expr.op}`;
    case "between": {
      const lhs = qualCol(expr.col);
      const lo = b.placeholder(expr.low);
      const hi = b.placeholder(expr.high);
      return `${lhs} ${expr.negated ? "not between" : "between"} ${lo} and ${hi}`;
    }
    case "inArray": {
      if (expr.items.length === 0) {
        return expr.negated ? "true" : "false";
      }
      const lhs = qualCol(expr.col);
      const placeholders = expr.items.map((p) => b.placeholder(p)).join(", ");
      return `${lhs} ${expr.negated ? "not in" : "in"} (${placeholders})`;
    }
    case "logic": {
      if (expr.items.length === 0) {
        throw new AlloyDrizzleUnsupportedError(`Empty ${expr.op}() expression`);
      }
      if (expr.items.length === 1) {
        return compileWhere(expr.items[0]!, b);
      }
      const parts = expr.items.map((item) => compileWhere(item, b));
      return `(${parts.join(` ${expr.op} `)})`;
    }
    case "not":
      return `not ${compileWhere(expr.inner, b)}`;
  }
}

function compileProjectionCols(proj: ProjectionIR): string {
  return proj.flatColumns
    .map(({ colRef }) =>
      proj.isTableQualified ? qualCol(colRef) : quoteIdent(colRef.col.sqlName),
    )
    .join(", ");
}

/**
 * Partially evaluate a static DrizzleQueryIR into a constant parameterized SQL string
 * plus an ordered list of parameter binding expressions.
 *
 * Guarantees:
 *  - Zero runtime value interpolation into SQL (SQL string is 100% static).
 *  - Parameter list order matches placeholder order 1-to-1.
 */
export function compileQueryToSql(query: DrizzleQueryIR): CompiledSql {
  const b = new SqlBuilder(query.dialect);

  switch (query.kind) {
    case "select": {
      const parts: string[] = [];
      const distinctKw = query.distinct ? "select distinct" : "select";
      parts.push(`${distinctKw} ${compileProjectionCols(query.projection)} from ${quoteIdent(query.from.sqlName)}`);

      for (const j of query.joins) {
        const kw =
          j.kind === "inner"
            ? "inner join"
            : j.kind === "left"
              ? "left join"
              : j.kind === "right"
                ? "right join"
                : "full join";
        parts.push(`${kw} ${quoteIdent(j.table.sqlName)} on ${compileWhere(j.on, b)}`);
      }

      if (query.where) {
        parts.push(`where ${compileWhere(query.where, b)}`);
      }

      if (query.orderBy.length > 0) {
        const orderParts = query.orderBy.map((o) => {
          const c = qualCol(o.col);
          return o.direction === "bare" ? c : `${c} ${o.direction}`;
        });
        parts.push(`order by ${orderParts.join(", ")}`);
      }

      if (query.limit) {
        parts.push(`limit ${b.placeholder(query.limit)}`);
      }

      if (query.offset && query.offset.exprJs.trim() !== "0") {
        parts.push(`offset ${b.placeholder(query.offset)}`);
      }

      return { sql: parts.join(" "), params: b.params };
    }

    case "insert": {
      if (query.rows.length === 0) {
        throw new AlloyDrizzleUnsupportedError("Empty insert().values([]) is unsupported");
      }
      const cols = query.table.columns;
      const colList = cols.map((c) => quoteIdent(c.sqlName)).join(", ");
      const valueTuples: string[] = [];

      for (const row of query.rows) {
        const rowParts: string[] = [];
        for (const col of cols) {
          const provided = row.valuesByJsName.get(col.jsName);
          if (provided !== undefined) {
            if (provided.isLiteral) {
              rowParts.push(b.placeholder({ exprJs: provided.exprJs, codec: col.codec }));
            } else if (query.dialect === "sqlite") {
              const undefFallbackJs =
                col.hasStaticDefault && col.staticDefaultJs !== undefined
                  ? col.staticDefaultJs
                  : "null";
              rowParts.push(
                b.placeholder({
                  exprJs: provided.exprJs,
                  codec: col.codec,
                  undefFallbackJs,
                }),
              );
            } else {
              rowParts.push(b.placeholder({ exprJs: provided.exprJs, codec: col.codec }));
            }
          } else if (col.hasDynamicDefault) {
            throw new AlloyDrizzleUnsupportedError(
              `Column "${col.jsName}" has dynamic default; falling back`,
            );
          } else if (query.dialect === "pg") {
            rowParts.push("default");
          } else if (col.hasStaticDefault && col.staticDefaultJs !== undefined) {
            rowParts.push(b.placeholder({ exprJs: col.staticDefaultJs, codec: col.codec }));
          } else {
            rowParts.push("null");
          }
        }
        valueTuples.push(`(${rowParts.join(", ")})`);
      }

      const parts = [
        `insert into ${quoteIdent(query.table.sqlName)} (${colList}) values ${valueTuples.join(", ")}`,
      ];

      if (query.onConflictDoNothing) {
        parts.push("on conflict do nothing");
      }

      if (query.returning) {
        parts.push(`returning ${compileProjectionCols(query.returning)}`);
      }

      return { sql: parts.join(" "), params: b.params };
    }

    case "update": {
      if (query.assignments.length === 0) {
        throw new AlloyDrizzleUnsupportedError("Empty update().set({}) is unsupported");
      }
      const assignedNames = new Set(query.assignments.map((a) => a.col.jsName));
      for (const col of query.table.columns) {
        if (col.hasOnUpdate && !assignedNames.has(col.jsName)) {
          throw new AlloyDrizzleUnsupportedError(
            `Column "${col.jsName}" has $onUpdate hook; falling back`,
          );
        }
      }
      const setClauses = query.assignments.map((a) => {
        const ph = b.placeholder({ exprJs: a.valueJs, codec: a.col.codec });
        return `${quoteIdent(a.col.sqlName)} = ${ph}`;
      });
      const parts = [`update ${quoteIdent(query.table.sqlName)} set ${setClauses.join(", ")}`];
      if (query.where) {
        parts.push(`where ${compileWhere(query.where, b)}`);
      }
      if (query.returning) {
        parts.push(`returning ${compileProjectionCols(query.returning)}`);
      }
      return { sql: parts.join(" "), params: b.params };
    }

    case "delete": {
      const parts = [`delete from ${quoteIdent(query.table.sqlName)}`];
      if (query.where) {
        parts.push(`where ${compileWhere(query.where, b)}`);
      }
      if (query.returning) {
        parts.push(`returning ${compileProjectionCols(query.returning)}`);
      }
      return { sql: parts.join(" "), params: b.params };
    }
  }
}

/** Build a default all-columns ProjectionIR for a table (e.g. `db.select().from(t)` or `.returning()`). */
export function buildFullTableProjection(table: TableSchemaIR, tableQualified: boolean): ProjectionIR {
  const flatColumns: Array<{ readonly colRef: ColumnRefIR }> = [];
  const tree: ProjectionNodeIR[] = [];
  for (let i = 0; i < table.columns.length; i++) {
    const col = table.columns[i]!;
    const colRef: ColumnRefIR = {
      tableSqlName: table.sqlName,
      tableVarName: table.varName,
      col,
    };
    flatColumns.push({ colRef });
    tree.push({ kind: "column", outKey: col.jsName, colRef, flatIndex: i });
  }
  return { flatColumns, tree, isTableQualified: tableQualified };
}
