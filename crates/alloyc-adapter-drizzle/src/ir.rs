//! Pure Intermediate Representation & static SQL partial evaluator for `alloyc-adapter-drizzle`.
//! Zero dependency on Oxc, Drizzle, or any bundler.

use rustc_hash::{FxHashMap, FxHashSet};
use thiserror::Error;

/// Typed error for unsupported Drizzle constructs that must safely fall back to native runtime.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DrizzleError {
    #[error("{0}")]
    Unsupported(String),
}

impl DrizzleError {
    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self::Unsupported(msg.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DrizzleDialect {
    Sqlite,
    Pg,
    Mysql,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DrizzleDriver {
    D1,
    BunSqlite,
    BetterSqlite3,
    PostgresJs,
    NodePostgres,
    NeonHttp,
    Pglite,
    Mysql2,
    PlanetscaleServerless,
}

impl DrizzleDriver {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::D1 => "d1",
            Self::BunSqlite => "bun-sqlite",
            Self::BetterSqlite3 => "better-sqlite3",
            Self::PostgresJs => "postgres-js",
            Self::NodePostgres => "node-postgres",
            Self::NeonHttp => "neon-http",
            Self::Pglite => "pglite",
            Self::Mysql2 => "mysql2",
            Self::PlanetscaleServerless => "planetscale-serverless",
        }
    }

    pub fn dialect(self) -> DrizzleDialect {
        match self {
            Self::D1 | Self::BunSqlite | Self::BetterSqlite3 => DrizzleDialect::Sqlite,
            Self::PostgresJs | Self::NodePostgres | Self::NeonHttp | Self::Pglite => {
                DrizzleDialect::Pg
            }
            Self::Mysql2 | Self::PlanetscaleServerless => DrizzleDialect::Mysql,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColumnCodec {
    Identity,
    SqliteBoolean,
    SqliteTimestamp,
    SqliteTimestampMs,
    PgTimestamp,
    MysqlBoolean,
    MysqlTimestamp,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSchemaIr {
    pub js_name: String,
    pub sql_name: String,
    pub codec: ColumnCodec,
    pub not_null: bool,
    pub primary_key: bool,
    pub has_static_default: bool,
    pub static_default_js: Option<String>,
    pub has_dynamic_default: bool,
    pub has_on_update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSchemaIr {
    pub var_name: String,
    pub sql_name: String,
    pub dialect: DrizzleDialect,
    pub columns: Vec<ColumnSchemaIr>,
    pub column_by_js_name: FxHashMap<String, usize>,
    pub is_exported: bool,
}

impl TableSchemaIr {
    pub fn column(&self, js_name: &str) -> Option<&ColumnSchemaIr> {
        self.column_by_js_name
            .get(js_name)
            .and_then(|&idx| self.columns.get(idx))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRefIr {
    pub table_sql_name: String,
    pub table_var_name: String,
    pub col: ColumnSchemaIr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamExprIr {
    pub expr_js: String,
    pub codec: ColumnCodec,
    /// Optional runtime fallback expression when `expr_js` evaluates to `undefined` (SQLite/D1 INSERT values).
    pub undef_fallback_js: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    Like,
    NotLike,
    Ilike,
    NotIlike,
}

impl BinaryOp {
    pub fn as_sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Like => "like",
            Self::NotLike => "not like",
            Self::Ilike => "ilike",
            Self::NotIlike => "not ilike",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhereRightIr {
    Col(ColumnRefIr),
    Param(ParamExprIr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicOp {
    And,
    Or,
}

impl LogicOp {
    pub fn as_sql(self) -> &'static str {
        match self {
            Self::And => "and",
            Self::Or => "or",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhereExprIr {
    Binary {
        op: BinaryOp,
        left: ColumnRefIr,
        right: WhereRightIr,
    },
    NullCheck {
        is_not_null: bool,
        col: ColumnRefIr,
    },
    Between {
        negated: bool,
        col: ColumnRefIr,
        low: ParamExprIr,
        high: ParamExprIr,
    },
    InArray {
        negated: bool,
        col: ColumnRefIr,
        items: Vec<ParamExprIr>,
    },
    Logic {
        op: LogicOp,
        items: Vec<WhereExprIr>,
    },
    Not {
        inner: Box<WhereExprIr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderDirection {
    Asc,
    Desc,
    Bare,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderByItemIr {
    pub col: ColumnRefIr,
    pub direction: OrderDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    pub fn as_sql(self) -> &'static str {
        match self {
            Self::Inner => "inner join",
            Self::Left => "left join",
            Self::Right => "right join",
            Self::Full => "full join",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinIr {
    pub kind: JoinKind,
    pub table: TableSchemaIr,
    pub on: WhereExprIr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectionNodeIr {
    Column {
        out_key: String,
        col_ref: ColumnRefIr,
        flat_index: usize,
    },
    Nested {
        out_key: String,
        fields: Vec<ProjectionNodeIr>,
        /// True when all leaf columns come from outer-joined (nullable) tables:
        /// collapses to `null` if every leaf is `null`.
        nullable_group: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionIr {
    pub flat_columns: Vec<ColumnRefIr>,
    pub tree: Vec<ProjectionNodeIr>,
    pub is_table_qualified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    All,
    Get,
    Run,
    Values,
    Execute,
    ToSql,
    Await,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertValueIr {
    pub expr_js: String,
    pub is_literal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertRowIr {
    pub values_by_js_name: FxHashMap<String, InsertValueIr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateAssignIr {
    pub col: ColumnSchemaIr,
    pub value_js: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrizzleQueryIr {
    Select {
        dialect: DrizzleDialect,
        driver: DrizzleDriver,
        distinct: bool,
        from: TableSchemaIr,
        joins: Vec<JoinIr>,
        projection: ProjectionIr,
        where_clause: Option<WhereExprIr>,
        order_by: Vec<OrderByItemIr>,
        limit: Option<ParamExprIr>,
        offset: Option<ParamExprIr>,
        terminal: TerminalKind,
    },
    Insert {
        dialect: DrizzleDialect,
        driver: DrizzleDriver,
        table: TableSchemaIr,
        rows: Vec<InsertRowIr>,
        on_conflict_do_nothing: bool,
        ignore: bool,
        returning: Option<ProjectionIr>,
        terminal: TerminalKind,
    },
    Update {
        dialect: DrizzleDialect,
        driver: DrizzleDriver,
        table: TableSchemaIr,
        assignments: Vec<UpdateAssignIr>,
        where_clause: Option<WhereExprIr>,
        returning: Option<ProjectionIr>,
        terminal: TerminalKind,
    },
    Delete {
        dialect: DrizzleDialect,
        driver: DrizzleDriver,
        table: TableSchemaIr,
        where_clause: Option<WhereExprIr>,
        returning: Option<ProjectionIr>,
        terminal: TerminalKind,
    },
}

impl DrizzleQueryIr {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Select { .. } => "select",
            Self::Insert { .. } => "insert",
            Self::Update { .. } => "update",
            Self::Delete { .. } => "delete",
        }
    }

    pub fn driver(&self) -> DrizzleDriver {
        match self {
            Self::Select { driver, .. }
            | Self::Insert { driver, .. }
            | Self::Update { driver, .. }
            | Self::Delete { driver, .. } => *driver,
        }
    }

    pub fn dialect(&self) -> DrizzleDialect {
        match self {
            Self::Select { dialect, .. }
            | Self::Insert { dialect, .. }
            | Self::Update { dialect, .. }
            | Self::Delete { dialect, .. } => *dialect,
        }
    }

    pub fn terminal(&self) -> TerminalKind {
        match self {
            Self::Select { terminal, .. }
            | Self::Insert { terminal, .. }
            | Self::Update { terminal, .. }
            | Self::Delete { terminal, .. } => *terminal,
        }
    }

    pub fn primary_table_sql_name(&self) -> &str {
        match self {
            Self::Select { from, .. } => &from.sql_name,
            Self::Insert { table, .. }
            | Self::Update { table, .. }
            | Self::Delete { table, .. } => &table.sql_name,
        }
    }

    pub fn projection(&self) -> Option<&ProjectionIr> {
        match self {
            Self::Select { projection, .. } => Some(projection),
            Self::Insert { returning, .. }
            | Self::Update { returning, .. }
            | Self::Delete { returning, .. } => returning.as_ref(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledSql {
    pub sql: String,
    pub params: Vec<ParamExprIr>,
}

/// Quote an SQL identifier following Drizzle's dialect convention:
/// - SQLite & Postgres: double quotes (`"name"`, doubling inner `"`)
/// - MySQL: backticks (`\`name\``, doubling inner `\``)
pub fn quote_ident(name: &str, dialect: DrizzleDialect) -> String {
    match dialect {
        DrizzleDialect::Sqlite | DrizzleDialect::Pg => {
            format!("\"{}\"", name.replace('"', "\"\""))
        }
        DrizzleDialect::Mysql => {
            format!("`{}`", name.replace('`', "``"))
        }
    }
}

fn qual_col(col_ref: &ColumnRefIr, dialect: DrizzleDialect) -> String {
    format!(
        "{}.{}",
        quote_ident(&col_ref.table_sql_name, dialect),
        quote_ident(&col_ref.col.sql_name, dialect)
    )
}

struct SqlBuilder {
    dialect: DrizzleDialect,
    params: Vec<ParamExprIr>,
}

impl SqlBuilder {
    fn new(dialect: DrizzleDialect) -> Self {
        Self {
            dialect,
            params: Vec::new(),
        }
    }

    fn placeholder(&mut self, param: ParamExprIr) -> String {
        self.params.push(param);
        match self.dialect {
            DrizzleDialect::Pg => format!("${}", self.params.len()),
            DrizzleDialect::Sqlite | DrizzleDialect::Mysql => "?".to_string(),
        }
    }
}

fn compile_where(expr: &WhereExprIr, b: &mut SqlBuilder) -> Result<String, DrizzleError> {
    let dialect = b.dialect;
    match expr {
        WhereExprIr::Binary { op, left, right } => {
            let lhs = qual_col(left, dialect);
            let rhs = match right {
                WhereRightIr::Col(c) => qual_col(c, dialect),
                WhereRightIr::Param(p) => b.placeholder(p.clone()),
            };
            Ok(format!("{lhs} {} {rhs}", op.as_sql()))
        }
        WhereExprIr::NullCheck { is_not_null, col } => {
            let op = if *is_not_null {
                "is not null"
            } else {
                "is null"
            };
            Ok(format!("{} {op}", qual_col(col, dialect)))
        }
        WhereExprIr::Between {
            negated,
            col,
            low,
            high,
        } => {
            let lhs = qual_col(col, dialect);
            let lo = b.placeholder(low.clone());
            let hi = b.placeholder(high.clone());
            let op = if *negated { "not between" } else { "between" };
            Ok(format!("{lhs} {op} {lo} and {hi}"))
        }
        WhereExprIr::InArray {
            negated,
            col,
            items,
        } => {
            if items.is_empty() {
                return Ok(if *negated { "true" } else { "false" }.to_string());
            }
            let lhs = qual_col(col, dialect);
            let placeholders: Vec<String> =
                items.iter().map(|p| b.placeholder(p.clone())).collect();
            let op = if *negated { "not in" } else { "in" };
            Ok(format!("{lhs} {op} ({})", placeholders.join(", ")))
        }
        WhereExprIr::Logic { op, items } => {
            if items.is_empty() {
                return Err(DrizzleError::unsupported(format!(
                    "Empty {}() expression",
                    op.as_sql()
                )));
            }
            if items.len() == 1 {
                return compile_where(&items[0], b);
            }
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(compile_where(item, b)?);
            }
            Ok(format!("({})", parts.join(&format!(" {} ", op.as_sql()))))
        }
        WhereExprIr::Not { inner } => Ok(format!("not {}", compile_where(inner, b)?)),
    }
}

fn compile_projection_cols(proj: &ProjectionIr, dialect: DrizzleDialect) -> String {
    proj.flat_columns
        .iter()
        .map(|col_ref| {
            if proj.is_table_qualified {
                qual_col(col_ref, dialect)
            } else {
                quote_ident(&col_ref.col.sql_name, dialect)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Partially evaluate a static `DrizzleQueryIr` into a constant parameterized SQL string
/// plus an ordered list of parameter binding expressions.
///
/// Guarantees:
/// - Zero runtime value interpolation into SQL (SQL string is 100% static).
/// - Parameter list order matches placeholder order 1-to-1.
pub fn compile_query_to_sql(query: &DrizzleQueryIr) -> Result<CompiledSql, DrizzleError> {
    let dialect = query.dialect();
    let mut b = SqlBuilder::new(dialect);

    match query {
        DrizzleQueryIr::Select {
            distinct,
            from,
            joins,
            projection,
            where_clause,
            order_by,
            limit,
            offset,
            ..
        } => {
            let mut parts = Vec::new();
            let distinct_kw = if *distinct {
                "select distinct"
            } else {
                "select"
            };
            parts.push(format!(
                "{distinct_kw} {} from {}",
                compile_projection_cols(projection, dialect),
                quote_ident(&from.sql_name, dialect)
            ));

            for j in joins {
                let on_sql = compile_where(&j.on, &mut b)?;
                parts.push(format!(
                    "{} {} on {on_sql}",
                    j.kind.as_sql(),
                    quote_ident(&j.table.sql_name, dialect)
                ));
            }

            if let Some(w) = where_clause {
                parts.push(format!("where {}", compile_where(w, &mut b)?));
            }

            if !order_by.is_empty() {
                let order_parts: Vec<String> = order_by
                    .iter()
                    .map(|o| {
                        let c = qual_col(&o.col, dialect);
                        match o.direction {
                            OrderDirection::Bare => c,
                            OrderDirection::Asc => format!("{c} asc"),
                            OrderDirection::Desc => format!("{c} desc"),
                        }
                    })
                    .collect();
                parts.push(format!("order by {}", order_parts.join(", ")));
            }

            if let Some(lim) = limit {
                let ph = b.placeholder(lim.clone());
                parts.push(format!("limit {ph}"));
            }

            if let Some(off) = offset
                && off.expr_js.trim() != "0"
            {
                let ph = b.placeholder(off.clone());
                parts.push(format!("offset {ph}"));
            }

            Ok(CompiledSql {
                sql: parts.join(" "),
                params: b.params,
            })
        }

        DrizzleQueryIr::Insert {
            table,
            rows,
            on_conflict_do_nothing,
            ignore,
            returning,
            ..
        } => {
            if rows.is_empty() {
                return Err(DrizzleError::unsupported(
                    "Empty insert().values([]) is unsupported",
                ));
            }
            if dialect == DrizzleDialect::Mysql && returning.is_some() {
                return Err(DrizzleError::unsupported(
                    "MySQL insert().returning() is unsupported",
                ));
            }
            if dialect == DrizzleDialect::Mysql && *on_conflict_do_nothing {
                return Err(DrizzleError::unsupported(
                    "MySQL insert().onConflictDoNothing() is unsupported",
                ));
            }
            let col_list: String = table
                .columns
                .iter()
                .map(|c| quote_ident(&c.sql_name, dialect))
                .collect::<Vec<_>>()
                .join(", ");

            let mut value_tuples = Vec::with_capacity(rows.len());
            for row in rows {
                let mut row_parts = Vec::with_capacity(table.columns.len());
                for col in &table.columns {
                    if let Some(provided) = row.values_by_js_name.get(&col.js_name) {
                        if provided.is_literal {
                            row_parts.push(b.placeholder(ParamExprIr {
                                expr_js: provided.expr_js.clone(),
                                codec: col.codec,
                                undef_fallback_js: None,
                            }));
                        } else if col.has_dynamic_default {
                            // R11-8: A non-literal insert value may evaluate to `undefined` at
                            // runtime, which must invoke `$defaultFn` / dynamic default rather
                            // than inserting NULL.
                            return Err(DrizzleError::unsupported(format!(
                                "Column \"{}\" has dynamic default and non-literal insert value; falling back",
                                col.js_name
                            )));
                        } else if dialect == DrizzleDialect::Sqlite {
                            let fallback = if col.has_static_default {
                                col.static_default_js
                                    .clone()
                                    .unwrap_or_else(|| "null".to_string())
                            } else {
                                "null".to_string()
                            };
                            row_parts.push(b.placeholder(ParamExprIr {
                                expr_js: provided.expr_js.clone(),
                                codec: col.codec,
                                undef_fallback_js: Some(fallback),
                            }));
                        } else {
                            row_parts.push(b.placeholder(ParamExprIr {
                                expr_js: provided.expr_js.clone(),
                                codec: col.codec,
                                undef_fallback_js: None,
                            }));
                        }
                    } else if col.has_dynamic_default {
                        return Err(DrizzleError::unsupported(format!(
                            "Column \"{}\" has dynamic default; falling back",
                            col.js_name
                        )));
                    } else if matches!(dialect, DrizzleDialect::Pg | DrizzleDialect::Mysql) {
                        row_parts.push("default".to_string());
                    } else if col.has_static_default {
                        if let Some(def_js) = &col.static_default_js {
                            row_parts.push(b.placeholder(ParamExprIr {
                                expr_js: def_js.clone(),
                                codec: col.codec,
                                undef_fallback_js: None,
                            }));
                        } else {
                            row_parts.push("null".to_string());
                        }
                    } else {
                        row_parts.push("null".to_string());
                    }
                }
                value_tuples.push(format!("({})", row_parts.join(", ")));
            }

            let insert_kw = if *ignore && dialect == DrizzleDialect::Mysql {
                "insert ignore into"
            } else {
                "insert into"
            };
            let mut parts = vec![format!(
                "{insert_kw} {} ({col_list}) values {}",
                quote_ident(&table.sql_name, dialect),
                value_tuples.join(", ")
            )];

            if *on_conflict_do_nothing {
                parts.push("on conflict do nothing".to_string());
            }

            if let Some(ret) = returning {
                parts.push(format!("returning {}", compile_projection_cols(ret, dialect)));
            }

            Ok(CompiledSql {
                sql: parts.join(" "),
                params: b.params,
            })
        }

        DrizzleQueryIr::Update {
            table,
            assignments,
            where_clause,
            returning,
            ..
        } => {
            if assignments.is_empty() {
                return Err(DrizzleError::unsupported(
                    "Empty update().set({}) is unsupported",
                ));
            }
            if dialect == DrizzleDialect::Mysql && returning.is_some() {
                return Err(DrizzleError::unsupported(
                    "MySQL update().returning() is unsupported",
                ));
            }
            let assigned: FxHashSet<&str> = assignments
                .iter()
                .map(|a| a.col.js_name.as_str())
                .collect();
            for col in &table.columns {
                if col.has_on_update && !assigned.contains(col.js_name.as_str()) {
                    return Err(DrizzleError::unsupported(format!(
                        "Column \"{}\" has $onUpdate hook; falling back",
                        col.js_name
                    )));
                }
            }
            let set_clauses: Vec<String> = assignments
                .iter()
                .map(|a| {
                    let ph = b.placeholder(ParamExprIr {
                        expr_js: a.value_js.clone(),
                        codec: a.col.codec,
                        undef_fallback_js: None,
                    });
                    format!("{} = {ph}", quote_ident(&a.col.sql_name, dialect))
                })
                .collect();

            let mut parts = vec![format!(
                "update {} set {}",
                quote_ident(&table.sql_name, dialect),
                set_clauses.join(", ")
            )];
            if let Some(w) = where_clause {
                parts.push(format!("where {}", compile_where(w, &mut b)?));
            }
            if let Some(ret) = returning {
                parts.push(format!("returning {}", compile_projection_cols(ret, dialect)));
            }
            Ok(CompiledSql {
                sql: parts.join(" "),
                params: b.params,
            })
        }

        DrizzleQueryIr::Delete {
            table,
            where_clause,
            returning,
            ..
        } => {
            if dialect == DrizzleDialect::Mysql && returning.is_some() {
                return Err(DrizzleError::unsupported(
                    "MySQL delete().returning() is unsupported",
                ));
            }
            let mut parts = vec![format!(
                "delete from {}",
                quote_ident(&table.sql_name, dialect)
            )];
            if let Some(w) = where_clause {
                parts.push(format!("where {}", compile_where(w, &mut b)?));
            }
            if let Some(ret) = returning {
                parts.push(format!("returning {}", compile_projection_cols(ret, dialect)));
            }
            Ok(CompiledSql {
                sql: parts.join(" "),
                params: b.params,
            })
        }
    }
}

/// Build a default all-columns `ProjectionIr` for a table (e.g. `db.select().from(t)` or `.returning()`).
pub fn build_full_table_projection(table: &TableSchemaIr, table_qualified: bool) -> ProjectionIr {
    let mut flat_columns = Vec::with_capacity(table.columns.len());
    let mut tree = Vec::with_capacity(table.columns.len());
    for (i, col) in table.columns.iter().enumerate() {
        let col_ref = ColumnRefIr {
            table_sql_name: table.sql_name.clone(),
            table_var_name: table.var_name.clone(),
            col: col.clone(),
        };
        flat_columns.push(col_ref.clone());
        tree.push(ProjectionNodeIr::Column {
            out_key: col.js_name.clone(),
            col_ref,
            flat_index: i,
        });
    }
    ProjectionIr {
        flat_columns,
        tree,
        is_table_qualified: table_qualified,
    }
}
