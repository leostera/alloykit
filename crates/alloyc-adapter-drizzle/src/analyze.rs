//! Oxc AST analyzer for `alloyc-adapter-drizzle`.
//!
//! Supports both:
//! 1. **Post-bundle JS** (esbuild/rollup/vite/bun/webpack output, with or without SourceMap V3,
//!    including renamed/suffixed/minified identifiers like `drizzle2`, `sqliteTable2`, `eq2`).
//! 2. **Unbundled ESM** (`import { drizzle } from "drizzle-orm/..."`).
//!
//! Extracts static table schemas, `drizzle()` client bindings, and statically compilable query
//! chains with conservative lexical-scope, shadowing, and escape analysis.

use crate::ir::{
    build_full_table_projection, BinaryOp, ColumnCodec, ColumnRefIr, ColumnSchemaIr,
    DrizzleDialect, DrizzleDriver, DrizzleError, DrizzleQueryIr, InsertRowIr, InsertValueIr,
    JoinIr, JoinKind, LogicOp, OrderByItemIr, OrderDirection, ParamExprIr, ProjectionIr,
    ProjectionNodeIr, TableSchemaIr, TerminalKind, UpdateAssignIr, WhereExprIr, WhereRightIr,
};
use alloyc_adapter::{AdapterContext, Diagnostic};
use alloyc_mir::{unwrap_parens_and_ts as unwrap_parens, ScopeStack};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, BindingPattern, CallExpression, Class, ClassElement, Declaration,
    ExportDefaultDeclarationKind, Expression, Function, FunctionBody, ModuleExportName,
    ObjectExpression, ObjectPropertyKind, Program, PropertyKey, Statement, UnaryOperator,
    VariableDeclaration, VariableDeclarationKind, VariableDeclarator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::ScopeFlags;
use rustc_hash::{FxHashMap, FxHashSet};

/// Discovered Drizzle ORM symbols (from ESM imports and/or bundled AST fingerprints).
#[derive(Debug, Default)]
pub struct DrizzleSymbols {
    pub drizzle_fns: FxHashMap<String, (DrizzleDriver, DrizzleDialect)>,
    pub table_fns: FxHashMap<String, DrizzleDialect>,
    pub col_fns: FxHashMap<String, (DrizzleDialect, &'static str)>,
    pub filter_ops: FxHashMap<String, &'static str>,
    pub order_ops: FxHashMap<String, OrderDirection>,
    pub sql_tag_names: FxHashSet<String>,
    /// Top-level statement indices belonging to bundled `drizzle-orm` internals.
    pub drizzle_stmt_indices: FxHashSet<usize>,
}

impl DrizzleSymbols {
    pub fn is_empty(&self) -> bool {
        self.drizzle_fns.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct AnalyzedDbBinding {
    pub id: usize,
    pub var_name: String,
    pub client_var_name: String,
    pub driver: DrizzleDriver,
    pub dialect: DrizzleDialect,
    pub decl_stmt_start: usize,
    pub decl_stmt_end: usize,
    pub decl_start: usize,
    pub decl_end: usize,
    pub is_single_decl: bool,
    pub client_expr_start: usize,
    pub client_expr_end: usize,
    pub is_shorthand_client: bool,
    pub is_exported: bool,
    pub compiled_count: usize,
    pub escaped_or_fallback: bool,
}

impl AnalyzedDbBinding {
    pub fn can_eliminate_drizzle_call(&self) -> bool {
        self.compiled_count > 0 && !self.escaped_or_fallback
    }
}

#[derive(Debug, Clone)]
pub struct AnalyzedQuerySite {
    pub db_id: usize,
    pub replace_start: usize,
    pub replace_end: usize,
    pub ir: DrizzleQueryIr,
    pub site_label: String,
}

#[derive(Debug)]
pub struct DrizzleAnalysisResult {
    pub symbols: DrizzleSymbols,
    pub tables: FxHashMap<String, TableSchemaIr>,
    pub db_bindings: Vec<AnalyzedDbBinding>,
    pub queries: Vec<AnalyzedQuerySite>,
    pub diagnostics: Vec<Diagnostic>,
    /// True if any uncompiled `drizzle()`, `sqliteTable()`/`pgTable()`/`mysqlTable()`,
    /// `sql` tag, exported table, or non-compiled table reference remains in user code.
    pub has_uneliminated_drizzle_usage: bool,
}

// AST Utility Helpers



fn get_property_key_name(key: &PropertyKey<'_>) -> Option<String> {
    if !key.is_expression() {
        return match key {
            PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
            PropertyKey::StringLiteral(s) => Some(s.value.as_str()?.to_string()),
            PropertyKey::NumericLiteral(n) => Some(
                n.raw
                    .as_ref()
                    .map_or_else(|| n.value.to_string(), |r| r.as_str().to_string()),
            ),
            _ => None,
        };
    }
    if let Some(expr) = key.as_expression() {
        return extract_static_string(expr);
    }
    None
}

fn extract_static_string(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => Some(s.value.as_str()?.to_string()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            t.quasis[0]
                .value
                .cooked
                .as_ref()
                .and_then(|c| c.as_str())
                .map(str::to_string)
                .or_else(|| Some(t.quasis[0].value.raw.as_str().to_string()))
        }
        _ => None,
    }
}

fn is_static_scalar_literal(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::TemplateLiteral(t) => t.expressions.is_empty() && t.quasis.len() == 1,
        Expression::UnaryExpression(u)
            if matches!(
                u.operator,
                UnaryOperator::UnaryNegation
                    | UnaryOperator::UnaryPlus
                    | UnaryOperator::LogicalNot
            ) =>
        {
            matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(_))
        }
        _ => false,
    }
}

fn extract_string_option(obj_expr: &Expression<'_>, key: &str) -> Option<String> {
    let Expression::ObjectExpression(obj) = unwrap_parens(obj_expr) else {
        return None;
    };
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            continue;
        };
        if get_property_key_name(&p.key).as_deref() == Some(key) {
            return extract_static_string(&p.value);
        }
    }
    None
}

fn safe_expr_slice(expr: &Expression<'_>, source: &str) -> String {
    let span = expr.span();
    let raw = &source[span.start as usize..span.end as usize];
    if matches!(expr, Expression::SequenceExpression(_)) {
        format!("({raw})")
    } else {
        raw.to_string()
    }
}

fn collect_binding_names<'a>(pat: &BindingPattern<'a>, out: &mut Vec<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    collect_binding_names(bp, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => collect_binding_names(&assign.left, out),
    }
}

// Static Mapping Tables

fn driver_from_specifier(spec: &str) -> Option<(DrizzleDriver, DrizzleDialect)> {
    match spec {
        "drizzle-orm/d1" => Some((DrizzleDriver::D1, DrizzleDialect::Sqlite)),
        "drizzle-orm/bun-sqlite" => Some((DrizzleDriver::BunSqlite, DrizzleDialect::Sqlite)),
        "drizzle-orm/better-sqlite3" => Some((DrizzleDriver::BetterSqlite3, DrizzleDialect::Sqlite)),
        "drizzle-orm/postgres-js" => Some((DrizzleDriver::PostgresJs, DrizzleDialect::Pg)),
        "drizzle-orm/node-postgres" => Some((DrizzleDriver::NodePostgres, DrizzleDialect::Pg)),
        "drizzle-orm/neon-http" => Some((DrizzleDriver::NeonHttp, DrizzleDialect::Pg)),
        "drizzle-orm/pglite" => Some((DrizzleDriver::Pglite, DrizzleDialect::Pg)),
        "drizzle-orm/mysql2" => Some((DrizzleDriver::Mysql2, DrizzleDialect::Mysql)),
        "drizzle-orm/planetscale-serverless" => {
            Some((DrizzleDriver::PlanetscaleServerless, DrizzleDialect::Mysql))
        }
        _ => None,
    }
}

fn driver_from_entity_kind(kind: &str) -> Option<(DrizzleDriver, DrizzleDialect)> {
    match kind {
        "BunSQLiteDatabase" | "SQLiteBunSession" => {
            Some((DrizzleDriver::BunSqlite, DrizzleDialect::Sqlite))
        }
        "D1Database" | "SQLiteD1Session" => Some((DrizzleDriver::D1, DrizzleDialect::Sqlite)),
        "BetterSQLite3Database" | "BetterSQLiteSession" => {
            Some((DrizzleDriver::BetterSqlite3, DrizzleDialect::Sqlite))
        }
        "PostgresJsDatabase" | "PostgresJsSession" => {
            Some((DrizzleDriver::PostgresJs, DrizzleDialect::Pg))
        }
        "NodePgDatabase" | "NodePgSession" => {
            Some((DrizzleDriver::NodePostgres, DrizzleDialect::Pg))
        }
        "NeonHttpDatabase" | "NeonHttpSession" => {
            Some((DrizzleDriver::NeonHttp, DrizzleDialect::Pg))
        }
        "PgliteDatabase" | "PgliteSession" => Some((DrizzleDriver::Pglite, DrizzleDialect::Pg)),
        "MySql2Database" | "MySql2Session" => {
            Some((DrizzleDriver::Mysql2, DrizzleDialect::Mysql))
        }
        "PlanetScaleDatabase" | "PlanetscaleSession" => {
            Some((DrizzleDriver::PlanetscaleServerless, DrizzleDialect::Mysql))
        }
        _ => None,
    }
}

fn col_builder_from_entity_kind(kind: &str) -> Option<(DrizzleDialect, &'static str)> {
    match kind {
        // SQLite
        "SQLiteIntegerBuilder" | "SQLiteBooleanBuilder" | "SQLiteTimestampBuilder" => {
            Some((DrizzleDialect::Sqlite, "integer"))
        }
        "SQLiteTextBuilder" | "SQLiteTextJsonBuilder" => Some((DrizzleDialect::Sqlite, "text")),
        "SQLiteRealBuilder" => Some((DrizzleDialect::Sqlite, "real")),
        "SQLiteBlobBufferBuilder" | "SQLiteBlobJsonBuilder" | "SQLiteBigIntBuilder" => {
            Some((DrizzleDialect::Sqlite, "blob"))
        }
        "SQLiteNumericBuilder"
        | "SQLiteNumericNumberBuilder"
        | "SQLiteNumericBigIntBuilder" => Some((DrizzleDialect::Sqlite, "numeric")),

        // Postgres
        "PgSerialBuilder" => Some((DrizzleDialect::Pg, "serial")),
        "PgSmallSerialBuilder" => Some((DrizzleDialect::Pg, "smallserial")),
        "PgBigSerial53Builder" | "PgBigSerial64Builder" => Some((DrizzleDialect::Pg, "bigserial")),
        "PgIntegerBuilder" => Some((DrizzleDialect::Pg, "integer")),
        "PgSmallIntBuilder" => Some((DrizzleDialect::Pg, "smallint")),
        "PgBigInt53Builder" | "PgBigInt64Builder" => Some((DrizzleDialect::Pg, "bigint")),
        "PgRealBuilder" => Some((DrizzleDialect::Pg, "real")),
        "PgDoublePrecisionBuilder" => Some((DrizzleDialect::Pg, "doublePrecision")),
        "PgTextBuilder" => Some((DrizzleDialect::Pg, "text")),
        "PgVarcharBuilder" => Some((DrizzleDialect::Pg, "varchar")),
        "PgCharBuilder" => Some((DrizzleDialect::Pg, "char")),
        "PgBooleanBuilder" => Some((DrizzleDialect::Pg, "boolean")),
        "PgUUIDBuilder" => Some((DrizzleDialect::Pg, "uuid")),
        "PgJsonBuilder" => Some((DrizzleDialect::Pg, "json")),
        "PgJsonbBuilder" => Some((DrizzleDialect::Pg, "jsonb")),
        "PgTimestampBuilder" | "PgTimestampStringBuilder" => {
            Some((DrizzleDialect::Pg, "timestamp"))
        }
        "PgDateBuilder" | "PgDateStringBuilder" => Some((DrizzleDialect::Pg, "date")),
        "PgNumericBuilder" | "PgNumericNumberBuilder" | "PgNumericBigIntBuilder" => {
            Some((DrizzleDialect::Pg, "numeric"))
        }

        // MySQL
        "MySqlSerialBuilder" => Some((DrizzleDialect::Mysql, "serial")),
        "MySqlIntBuilder" => Some((DrizzleDialect::Mysql, "int")),
        "MySqlTinyIntBuilder" => Some((DrizzleDialect::Mysql, "tinyint")),
        "MySqlSmallIntBuilder" => Some((DrizzleDialect::Mysql, "smallint")),
        "MySqlMediumIntBuilder" => Some((DrizzleDialect::Mysql, "mediumint")),
        "MySqlBigInt53Builder" | "MySqlBigInt64Builder" => Some((DrizzleDialect::Mysql, "bigint")),
        "MySqlRealBuilder" => Some((DrizzleDialect::Mysql, "real")),
        "MySqlFloatBuilder" => Some((DrizzleDialect::Mysql, "float")),
        "MySqlDoubleBuilder" => Some((DrizzleDialect::Mysql, "double")),
        "MySqlDecimalBuilder"
        | "MySqlDecimalNumberBuilder"
        | "MySqlDecimalBigIntBuilder" => Some((DrizzleDialect::Mysql, "decimal")),
        "MySqlTextBuilder" => Some((DrizzleDialect::Mysql, "text")),
        "MySqlVarCharBuilder" => Some((DrizzleDialect::Mysql, "varchar")),
        "MySqlCharBuilder" => Some((DrizzleDialect::Mysql, "char")),
        "MySqlBooleanBuilder" => Some((DrizzleDialect::Mysql, "boolean")),
        "MySqlJsonBuilder" => Some((DrizzleDialect::Mysql, "json")),
        "MySqlTimestampBuilder" | "MySqlTimestampStringBuilder" => {
            Some((DrizzleDialect::Mysql, "timestamp"))
        }
        "MySqlDateTimeBuilder" | "MySqlDateTimeStringBuilder" => {
            Some((DrizzleDialect::Mysql, "datetime"))
        }
        "MySqlDateBuilder" | "MySqlDateStringBuilder" => Some((DrizzleDialect::Mysql, "date")),
        "MySqlTimeBuilder" => Some((DrizzleDialect::Mysql, "time")),
        "MySqlYearBuilder" => Some((DrizzleDialect::Mysql, "year")),
        "MySqlBinaryBuilder" => Some((DrizzleDialect::Mysql, "binary")),
        "MySqlVarBinaryBuilder" => Some((DrizzleDialect::Mysql, "varbinary")),

        _ => None,
    }
}

fn canonical_sqlite_col(name: &str) -> Option<&'static str> {
    match name {
        "integer" => Some("integer"),
        "int" => Some("int"),
        "text" => Some("text"),
        "real" => Some("real"),
        "blob" => Some("blob"),
        "numeric" => Some("numeric"),
        _ => None,
    }
}

fn canonical_pg_col(name: &str) -> Option<&'static str> {
    match name {
        "serial" => Some("serial"),
        "smallserial" => Some("smallserial"),
        "bigserial" => Some("bigserial"),
        "integer" => Some("integer"),
        "smallint" => Some("smallint"),
        "bigint" => Some("bigint"),
        "real" => Some("real"),
        "doublePrecision" => Some("doublePrecision"),
        "text" => Some("text"),
        "varchar" => Some("varchar"),
        "char" => Some("char"),
        "boolean" => Some("boolean"),
        "uuid" => Some("uuid"),
        "json" => Some("json"),
        "jsonb" => Some("jsonb"),
        "timestamp" => Some("timestamp"),
        "date" => Some("date"),
        "numeric" => Some("numeric"),
        "decimal" => Some("decimal"),
        "bytea" => Some("bytea"),
        _ => None,
    }
}

fn canonical_mysql_col(name: &str) -> Option<&'static str> {
    match name {
        "serial" => Some("serial"),
        "int" => Some("int"),
        "tinyint" => Some("tinyint"),
        "smallint" => Some("smallint"),
        "mediumint" => Some("mediumint"),
        "bigint" => Some("bigint"),
        "real" => Some("real"),
        "float" => Some("float"),
        "double" => Some("double"),
        "decimal" => Some("decimal"),
        "text" => Some("text"),
        "tinytext" => Some("tinytext"),
        "mediumtext" => Some("mediumtext"),
        "longtext" => Some("longtext"),
        "varchar" => Some("varchar"),
        "char" => Some("char"),
        "boolean" => Some("boolean"),
        "json" => Some("json"),
        "timestamp" => Some("timestamp"),
        "datetime" => Some("datetime"),
        "date" => Some("date"),
        "time" => Some("time"),
        "year" => Some("year"),
        "binary" => Some("binary"),
        "varbinary" => Some("varbinary"),
        _ => None,
    }
}

fn canonical_filter_op(name: &str) -> Option<&'static str> {
    match name {
        "eq" => Some("eq"),
        "ne" => Some("ne"),
        "gt" => Some("gt"),
        "gte" => Some("gte"),
        "lt" => Some("lt"),
        "lte" => Some("lte"),
        "like" => Some("like"),
        "notLike" => Some("notLike"),
        "ilike" => Some("ilike"),
        "notIlike" => Some("notIlike"),
        "and" => Some("and"),
        "or" => Some("or"),
        "not" => Some("not"),
        "isNull" => Some("isNull"),
        "isNotNull" => Some("isNotNull"),
        "inArray" => Some("inArray"),
        "notInArray" => Some("notInArray"),
        "between" => Some("between"),
        "notBetween" => Some("notBetween"),
        _ => None,
    }
}

fn binary_op_from_canonical(name: &str) -> Option<BinaryOp> {
    match name {
        "eq" => Some(BinaryOp::Eq),
        "ne" => Some(BinaryOp::Ne),
        "gt" => Some(BinaryOp::Gt),
        "gte" => Some(BinaryOp::Gte),
        "lt" => Some(BinaryOp::Lt),
        "lte" => Some(BinaryOp::Lte),
        "like" => Some(BinaryOp::Like),
        "notLike" => Some(BinaryOp::NotLike),
        "ilike" => Some(BinaryOp::Ilike),
        "notIlike" => Some(BinaryOp::NotIlike),
        _ => None,
    }
}

fn normalize_drizzle_subpath(spec: &str) -> String {
    if spec.starts_with("drizzle-orm") {
        return spec.to_string();
    }
    if let Some(idx) = spec.find("drizzle-orm/") {
        let mut sub = spec[idx..].to_string();
        for suffix in ["/index.js", "/index.mjs", "/index.cjs", "/index.ts", "/index"] {
            if let Some(stripped) = sub.strip_suffix(suffix) {
                sub = stripped.to_string();
                break;
            }
        }
        for ext in [".js", ".mjs", ".cjs", ".ts"] {
            if let Some(stripped) = sub.strip_suffix(ext) {
                sub = stripped.to_string();
                break;
            }
        }
        return sub;
    }
    if spec.ends_with("drizzle-orm") || spec.ends_with("drizzle-orm/index.js") {
        return "drizzle-orm".to_string();
    }
    spec.to_string()
}

fn is_drizzle_specifier(spec: &str) -> bool {
    spec == "drizzle-orm" || spec.starts_with("drizzle-orm/")
}

// Pass 1: Symbol Discovery (ESM Imports + Bundled AST Fingerprinting)

fn extract_class_entity_kind(class: &Class<'_>) -> Option<String> {
    for el in &class.body.body {
        if let ClassElement::PropertyDefinition(p) = el
            && p.r#static && p.key.is_expression()
                && let Some(val) = &p.value
                    && let Some(s) = extract_static_string(val) {
                        return Some(s);
                    }
    }
    None
}

struct FnBodySummary {
    new_callees: Vec<String>,
    call_callees: Vec<String>,
    sql_templates: Vec<(String, Vec<String>)>,
    string_chunks: Vec<String>,
    returns_closure: bool,
    direct_return_call: Option<String>,
}

struct FnSummaryVisitor {
    summary: FnBodySummary,
    fn_depth: usize,
}

impl<'a> Visit<'a> for FnSummaryVisitor {
    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&it.callee) {
            self.summary.new_callees.push(id.name.as_str().to_string());
            if it.arguments.len() == 1
                && let Some(arg_expr) = it.arguments[0].as_expression()
                    && let Some(s) = extract_static_string(arg_expr) {
                        self.summary.string_chunks.push(s);
                    }
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&it.callee) {
            self.summary.call_callees.push(id.name.as_str().to_string());
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        if let Expression::Identifier(id) = unwrap_parens(&it.tag) {
            let quasis: Vec<String> = it
                .quasi
                .quasis
                .iter()
                .map(|q| {
                    q.value
                        .cooked
                        .as_ref()
                        .and_then(|c| c.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| q.value.raw.as_str().to_string())
                })
                .collect();
            self.summary
                .sql_templates
                .push((id.name.as_str().to_string(), quasis));
        }
        walk::walk_tagged_template_expression(self, it);
    }

    fn visit_return_statement(&mut self, it: &oxc_ast::ast::ReturnStatement<'a>) {
        if self.fn_depth == 0
            && let Some(arg) = &it.argument {
                match unwrap_parens(arg) {
                    Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => {
                        self.summary.returns_closure = true;
                    }
                    Expression::CallExpression(c) => {
                        if let Expression::Identifier(id) = unwrap_parens(&c.callee) {
                            self.summary.direct_return_call = Some(id.name.as_str().to_string());
                        }
                    }
                    _ => {}
                }
            }
        walk::walk_return_statement(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        self.fn_depth += 1;
        walk::walk_function(self, it, flags);
        self.fn_depth -= 1;
    }

    fn visit_arrow_function_expression(
        &mut self,
        it: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.fn_depth += 1;
        walk::walk_arrow_function_expression(self, it);
        self.fn_depth -= 1;
    }
}

fn summarize_fn_body(body: &FunctionBody<'_>) -> FnBodySummary {
    let mut v = FnSummaryVisitor {
        summary: FnBodySummary {
            new_callees: Vec::new(),
            call_callees: Vec::new(),
            sql_templates: Vec::new(),
            string_chunks: Vec::new(),
            returns_closure: false,
            direct_return_call: None,
        },
        fn_depth: 0,
    };
    v.visit_function_body(body);
    v.summary
}

fn summarize_arrow_body(body: &ArrowFunctionBody<'_>) -> FnBodySummary {
    match body {
        ArrowFunctionBody::FunctionBody(fb) => summarize_fn_body(fb),
        other => {
            let mut v = FnSummaryVisitor {
                summary: FnBodySummary {
                    new_callees: Vec::new(),
                    call_callees: Vec::new(),
                    sql_templates: Vec::new(),
                    string_chunks: Vec::new(),
                    returns_closure: false,
                    direct_return_call: None,
                },
                fn_depth: 0,
            };
            if let Some(expr) = other.as_expression() {
                match unwrap_parens(expr) {
                    Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => {
                        v.summary.returns_closure = true;
                    }
                    Expression::CallExpression(c) => {
                        if let Expression::Identifier(id) = unwrap_parens(&c.callee) {
                            v.summary.direct_return_call = Some(id.name.as_str().to_string());
                        }
                    }
                    _ => {}
                }
                v.visit_expression(expr);
            }
            v.summary
        }
    }
}

struct TopLevelFnInfo {
    name: String,
    stmt_idx: usize,
    param_count: usize,
    is_async: bool,
    is_exported: bool,
    summary: FnBodySummary,
}

fn match_filter_or_order_op(
    summary: &FnBodySummary,
    sql_tags: &FxHashSet<String>,
    string_chunk_classes: &FxHashSet<String>,
) -> Option<(&'static str, bool)> {
    let templates: Vec<&[String]> = summary
        .sql_templates
        .iter()
        .filter(|(tag, _)| sql_tags.contains(tag))
        .map(|(_, q)| q.as_slice())
        .collect();

    // Check `inArray` / `notInArray` (2 templates: `false`/`true` + ` in ` / ` not in `)
    if templates.len() >= 2 {
        let has_false = templates.iter().any(|q| *q == ["false"]);
        let has_true = templates.iter().any(|q| *q == ["true"]);
        let has_in = templates.iter().any(|q| *q == ["", " in ", ""]);
        let has_not_in = templates.iter().any(|q| *q == ["", " not in ", ""]);
        if has_false && has_in {
            return Some(("inArray", false));
        }
        if has_true && has_not_in {
            return Some(("notInArray", false));
        }
    }

    // Check single-template operators
    if templates.len() == 1 {
        let q = templates[0];
        let strs: Vec<&str> = q.iter().map(String::as_str).collect();
        match strs.as_slice() {
            ["", " = ", ""] => return Some(("eq", false)),
            ["", " <> ", ""] => return Some(("ne", false)),
            ["", " > ", ""] => return Some(("gt", false)),
            ["", " >= ", ""] => return Some(("gte", false)),
            ["", " < ", ""] => return Some(("lt", false)),
            ["", " <= ", ""] => return Some(("lte", false)),
            ["", " like ", ""] => return Some(("like", false)),
            ["", " not like ", ""] => return Some(("notLike", false)),
            ["", " ilike ", ""] => return Some(("ilike", false)),
            ["", " not ilike ", ""] => return Some(("notIlike", false)),
            ["not ", ""] => return Some(("not", false)),
            ["", " is null"] => return Some(("isNull", false)),
            ["", " is not null"] => return Some(("isNotNull", false)),
            ["", " between ", " and ", ""] => return Some(("between", false)),
            ["", " not between ", " and ", ""] => return Some(("notBetween", false)),
            ["", " asc"] => return Some(("asc", true)),
            ["", " desc"] => return Some(("desc", true)),
            _ => {}
        }
    }

    // Check `and` / `or`: uses `new StringChunk(" and ")` / `new StringChunk(" or ")`
    let uses_string_chunk = summary
        .new_callees
        .iter()
        .any(|c| string_chunk_classes.contains(c));
    if uses_string_chunk {
        if summary.string_chunks.iter().any(|s| s == " and ") {
            return Some(("and", false));
        }
        if summary.string_chunks.iter().any(|s| s == " or ") {
            return Some(("or", false));
        }
    }

    None
}

pub fn discover_drizzle_symbols(ctx: &AdapterContext<'_>) -> DrizzleSymbols {
    let mut symbols = DrizzleSymbols::default();
    let program = ctx.program;

    // 0. Cross-chunk ESM imports resolved in Pass 2
    if let Some(prov) = ctx.provenance {
        for (local, origin) in &prov.cross_chunk_imports().symbols {
            if origin.package != "drizzle-orm" {
                continue;
            }
            let Some(imported) = origin.original_name.as_deref() else {
                continue;
            };
            let raw_spec = origin.source_path.as_deref().unwrap_or("drizzle-orm");
            let norm = normalize_drizzle_subpath(raw_spec);
            if let Some(driver_info) = driver_from_specifier(&norm)
                && imported == "drizzle"
            {
                symbols.drizzle_fns.insert(local.clone(), driver_info);
                continue;
            }
            if norm == "drizzle-orm/sqlite-core" || raw_spec.contains("sqlite-core") {
                if imported == "sqliteTable" {
                    symbols.table_fns.insert(local.clone(), DrizzleDialect::Sqlite);
                    continue;
                }
                if let Some(c) = canonical_sqlite_col(imported) {
                    symbols.col_fns.insert(local.clone(), (DrizzleDialect::Sqlite, c));
                    continue;
                }
            }
            if norm == "drizzle-orm/pg-core" || raw_spec.contains("pg-core") {
                if imported == "pgTable" {
                    symbols.table_fns.insert(local.clone(), DrizzleDialect::Pg);
                    continue;
                }
                if let Some(c) = canonical_pg_col(imported) {
                    symbols.col_fns.insert(local.clone(), (DrizzleDialect::Pg, c));
                    continue;
                }
            }
        }
    }

    // 1. Collect ESM `import` declarations from `drizzle-orm*`
    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        let Some(raw_spec) = imp.source.value.as_str() else {
            continue;
        };
        let norm = normalize_drizzle_subpath(raw_spec);
        if !is_drizzle_specifier(&norm) {
            continue;
        }
        symbols.drizzle_stmt_indices.insert(stmt_idx);

        let Some(specifiers) = &imp.specifiers else {
            continue;
        };
        for spec in specifiers {
            let oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(s) = spec else {
                continue;
            };
            let Some(imported) = (match &s.imported {
                ModuleExportName::IdentifierName(id) => Some(id.name.as_str()),
                ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
                ModuleExportName::StringLiteral(sl) => sl.value.as_str(),
            }) else {
                continue;
            };
            let local = s.local.name.as_str().to_string();

            if let Some(driver_info) = driver_from_specifier(&norm)
                && imported == "drizzle" {
                    symbols.drizzle_fns.insert(local, driver_info);
                    continue;
                }
            if norm == "drizzle-orm/sqlite-core" {
                if imported == "sqliteTable" {
                    symbols.table_fns.insert(local, DrizzleDialect::Sqlite);
                    continue;
                }
                if let Some(c) = canonical_sqlite_col(imported) {
                    symbols
                        .col_fns
                        .insert(local, (DrizzleDialect::Sqlite, c));
                    continue;
                }
            }
            if norm == "drizzle-orm/pg-core" {
                if imported == "pgTable" {
                    symbols.table_fns.insert(local, DrizzleDialect::Pg);
                    continue;
                }
                if let Some(c) = canonical_pg_col(imported) {
                    symbols.col_fns.insert(local, (DrizzleDialect::Pg, c));
                    continue;
                }
            }
            if norm == "drizzle-orm/mysql-core" {
                if imported == "mysqlTable" {
                    symbols.table_fns.insert(local, DrizzleDialect::Mysql);
                    continue;
                }
                if let Some(c) = canonical_mysql_col(imported) {
                    symbols.col_fns.insert(local, (DrizzleDialect::Mysql, c));
                    continue;
                }
            }
            if let Some(op) = canonical_filter_op(imported) {
                symbols.filter_ops.insert(local, op);
            } else if imported == "asc" {
                symbols.order_ops.insert(local, OrderDirection::Asc);
            } else if imported == "desc" {
                symbols.order_ops.insert(local, OrderDirection::Desc);
            } else if imported == "sql" {
                symbols.sql_tag_names.insert(local);
            }
        }
    }

    // 2. Bundled AST fingerprinting (works WITH or WITHOUT SourceMap V3!).
    //    Pass 2a: ONLY inspect class/entityKind declarations first; if no Drizzle entityKind
    //    classes exist AND no ESM Drizzle imports were found, bail immediately without walking
    //    every function body in multi-megabyte non-Drizzle bundles!
    let mut class_entity_kinds: FxHashMap<String, String> = FxHashMap::default();
    let has_drizzle_sym = ctx.source.contains("drizzle:");
    let has_drizzle_init_hint = ctx.source.contains(".prototype.getSQL")
        || ctx.source.contains("SQL.Aliased")
        || ctx.source.contains("applyMixins(")
        || ctx.source.contains(".empty")
        || ctx.source.contains(".fromList=")
        || ctx.source.contains(".mock");

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        match stmt {
            Statement::ClassDeclaration(c) => {
                if let (Some(id), Some(kind)) = (&c.id, extract_class_entity_kind(c)) {
                    class_entity_kinds.insert(id.name.as_str().to_string(), kind);
                    symbols.drizzle_stmt_indices.insert(stmt_idx);
                }
            }
            Statement::VariableDeclaration(vd) => {
                for decl in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &decl.id else {
                        continue;
                    };
                    let Some(init) = &decl.init else {
                        continue;
                    };
                    match unwrap_parens(init) {
                        Expression::ClassExpression(c) => {
                            if let Some(kind) = extract_class_entity_kind(c) {
                                class_entity_kinds.insert(id.name.as_str().to_string(), kind);
                                symbols.drizzle_stmt_indices.insert(stmt_idx);
                            }
                        }
                        _ if has_drizzle_sym => {
                            let sp = init.span();
                            let text = &ctx.source[sp.start as usize..sp.end as usize];
                            if text.contains("Symbol.for(\"drizzle:")
                                || text.contains("Symbol.for('drizzle:")
                            {
                                symbols.drizzle_stmt_indices.insert(stmt_idx);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Statement::ExpressionStatement(es) => {
                // Also detect downleveled class static fields: `__publicField(Cls, entityKind, "SQLiteTable")`
                if let Expression::CallExpression(call) = unwrap_parens(&es.expression)
                    && call.arguments.len() == 3
                    && let (Some(a0), Some(a2)) = (
                        call.arguments[0].as_expression(),
                        call.arguments[2].as_expression(),
                    )
                    && let (Expression::Identifier(cls_id), Some(kind)) =
                        (unwrap_parens(a0), extract_static_string(a2))
                    && (driver_from_entity_kind(&kind).is_some()
                        || col_builder_from_entity_kind(&kind).is_some()
                        || matches!(
                            kind.as_str(),
                            "SQL" | "StringChunk" | "SQLiteTable" | "PgTable" | "MySqlTable"
                        ))
                {
                    class_entity_kinds.insert(cls_id.name.as_str().to_string(), kind);
                    symbols.drizzle_stmt_indices.insert(stmt_idx);
                }
                if has_drizzle_init_hint {
                    let sp = es.span();
                    let text = &ctx.source[sp.start as usize..sp.end as usize];
                    if text.contains(".prototype.getSQL")
                        || text.contains("SQL.Aliased")
                        || text.contains("applyMixins(")
                        || text.contains(".empty = empty")
                        || text.contains(".empty=")
                        || text.contains(".fromList=")
                        || text.contains(".mock = mock")
                        || text.contains(".mock=")
                    {
                        symbols.drizzle_stmt_indices.insert(stmt_idx);
                    }
                }
            }
            _ => {}
        }
    }

    if class_entity_kinds.is_empty() && symbols.is_empty() {
        return symbols;
    }

    // Pass 2b: Only summarize top-level functions & collect aliases / provenance when Drizzle
    // is actually present in the bundle!
    let mut top_fns: Vec<TopLevelFnInfo> = Vec::new();
    let mut simple_aliases: Vec<(String, String, usize)> = Vec::new();
    let need_top_fns = !class_entity_kinds.is_empty();

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        if let Some(prov) = ctx.provenance {
            let sp = stmt.span();
            if prov.pkg_at(sp.start as usize) == "drizzle-orm" {
                symbols.drizzle_stmt_indices.insert(stmt_idx);
            }
        }
        match stmt {
            Statement::FunctionDeclaration(f) if need_top_fns => {
                if let (Some(id), Some(body)) = (&f.id, &f.body) {
                    top_fns.push(TopLevelFnInfo {
                        name: id.name.as_str().to_string(),
                        stmt_idx,
                        param_count: f.params.items.len(),
                        is_async: f.r#async,
                        is_exported: false,
                        summary: summarize_fn_body(body),
                    });
                }
            }
            Statement::ExportDeclaration(exp) if need_top_fns => {
                if let Declaration::FunctionDeclaration(f) = &exp.declaration
                    && let (Some(id), Some(body)) = (&f.id, &f.body)
                {
                    top_fns.push(TopLevelFnInfo {
                        name: id.name.as_str().to_string(),
                        stmt_idx,
                        param_count: f.params.items.len(),
                        is_async: f.r#async,
                        is_exported: true,
                        summary: summarize_fn_body(body),
                    });
                }
            }
            Statement::VariableDeclaration(vd) => {
                for decl in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &decl.id else {
                        continue;
                    };
                    let Some(init) = &decl.init else {
                        continue;
                    };
                    match unwrap_parens(init) {
                        Expression::FunctionExpression(f) if need_top_fns => {
                            if let Some(body) = &f.body {
                                top_fns.push(TopLevelFnInfo {
                                    name: id.name.as_str().to_string(),
                                    stmt_idx,
                                    param_count: f.params.items.len(),
                                    is_async: f.r#async,
                                    is_exported: false,
                                    summary: summarize_fn_body(body),
                                });
                            }
                        }
                        Expression::ArrowFunctionExpression(a) if need_top_fns => {
                            top_fns.push(TopLevelFnInfo {
                                name: id.name.as_str().to_string(),
                                stmt_idx,
                                param_count: a.params.items.len(),
                                is_async: a.r#async,
                                is_exported: false,
                                summary: summarize_arrow_body(&a.body),
                            });
                        }
                        Expression::Identifier(rhs) => {
                            simple_aliases.push((
                                id.name.as_str().to_string(),
                                rhs.name.as_str().to_string(),
                                stmt_idx,
                            ));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if !class_entity_kinds.is_empty() {
        // Classify entityKind classes
        let mut sql_classes: FxHashSet<String> = FxHashSet::default();
        let mut string_chunk_classes: FxHashSet<String> = FxHashSet::default();
        let mut table_classes: FxHashMap<String, DrizzleDialect> = FxHashMap::default();
        let mut db_classes: FxHashMap<String, (DrizzleDriver, DrizzleDialect)> =
            FxHashMap::default();
        let mut col_builder_classes: FxHashMap<String, (DrizzleDialect, &'static str)> =
            FxHashMap::default();

        for (cls_name, kind) in &class_entity_kinds {
            match kind.as_str() {
                "SQL" => {
                    sql_classes.insert(cls_name.clone());
                }
                "StringChunk" => {
                    string_chunk_classes.insert(cls_name.clone());
                }
                "SQLiteTable" => {
                    table_classes.insert(cls_name.clone(), DrizzleDialect::Sqlite);
                }
                "PgTable" => {
                    table_classes.insert(cls_name.clone(), DrizzleDialect::Pg);
                }
                "MySqlTable" => {
                    table_classes.insert(cls_name.clone(), DrizzleDialect::Mysql);
                }
                other => {
                    if let Some(drv) = driver_from_entity_kind(other) {
                        db_classes.insert(cls_name.clone(), drv);
                    } else if let Some(col) = col_builder_from_entity_kind(other) {
                        col_builder_classes.insert(cls_name.clone(), col);
                    }
                }
            }
        }

        // 2a. Discover `sql` tag functions (instantiates both `SQL` and `StringChunk`)
        for f in &top_fns {
            let makes_sql = f.summary.new_callees.iter().any(|c| sql_classes.contains(c));
            let makes_chunk = f
                .summary
                .new_callees
                .iter()
                .any(|c| string_chunk_classes.contains(c));
            if makes_sql && makes_chunk && f.param_count <= 2 {
                // Distinguish `sql(strings, ...params)` from `and`/`or` (which have `" and "` / `" or "` literals)
                let is_logic = f
                    .summary
                    .string_chunks
                    .iter()
                    .any(|s| s == " and " || s == " or ");
                if !is_logic {
                    symbols.sql_tag_names.insert(f.name.clone());
                    symbols.drizzle_stmt_indices.insert(f.stmt_idx);
                }
            }
        }

        // 2b. Discover `drizzle()` driver functions (1-hop `d1` and 2-hop `construct -> drizzle`)
        let mut construct_fns: FxHashMap<String, (DrizzleDriver, DrizzleDialect)> =
            FxHashMap::default();
        for f in &top_fns {
            for callee in &f.summary.new_callees {
                if let Some(&drv) = db_classes.get(callee) {
                    construct_fns.insert(f.name.clone(), drv);
                    symbols.drizzle_stmt_indices.insert(f.stmt_idx);
                    break;
                }
            }
        }

        let mut wrapped_constructs: FxHashSet<String> = FxHashSet::default();
        for f in &top_fns {
            if construct_fns.contains_key(&f.name)
                || f.summary.returns_closure
                || f.is_async
                || f.is_exported
            {
                continue;
            }
            // Drizzle's `drizzle(...params)` wrapper directly returns `construct(...)` across
            // multiple branches (string URL / config object / direct client), unlike user
            // functions that invoke `drizzle(client)` once.
            if let Some(ret_callee) = &f.summary.direct_return_call
                && let Some(&drv) = construct_fns.get(ret_callee)
            {
                let call_count = f
                    .summary
                    .call_callees
                    .iter()
                    .filter(|c| c.as_str() == ret_callee.as_str())
                    .count();
                if call_count >= 2 {
                    symbols.drizzle_fns.insert(f.name.clone(), drv);
                    symbols.drizzle_stmt_indices.insert(f.stmt_idx);
                    wrapped_constructs.insert(ret_callee.clone());
                }
            }
        }
        // Any `construct` fn that has NO top-level wrapper (e.g. `d1/driver.js` `function drizzle`) IS itself the `drizzle` fn!
        for (cname, drv) in &construct_fns {
            if !wrapped_constructs.contains(cname) {
                symbols.drizzle_fns.insert(cname.clone(), *drv);
            }
        }

        // 2c. Discover table factories (`sqliteTable`, `pgTable`, `mysqlTable`)
        let mut table_base_fns: FxHashMap<String, DrizzleDialect> = FxHashMap::default();
        for f in &top_fns {
            for callee in &f.summary.new_callees {
                if let Some(&dialect) = table_classes.get(callee) {
                    table_base_fns.insert(f.name.clone(), dialect);
                    symbols.drizzle_stmt_indices.insert(f.stmt_idx);
                    break;
                }
            }
        }
        for f in &top_fns {
            if f.summary.returns_closure {
                continue;
            }
            if let Some(ret_callee) = &f.summary.direct_return_call
                && let Some(&dialect) = table_base_fns.get(ret_callee)
            {
                symbols.table_fns.insert(f.name.clone(), dialect);
                symbols.drizzle_stmt_indices.insert(f.stmt_idx);
            }
        }
        for (bname, &dialect) in &table_base_fns {
            symbols.table_fns.entry(bname.clone()).or_insert(dialect);
        }

        // 2d. Discover column builder functions
        for f in &top_fns {
            if f.summary.returns_closure {
                continue;
            }
            for callee in &f.summary.new_callees {
                if let Some(&col_info) = col_builder_classes.get(callee) {
                    symbols.col_fns.insert(f.name.clone(), col_info);
                    symbols.drizzle_stmt_indices.insert(f.stmt_idx);
                    break;
                }
            }
        }

        // 2e. Discover filter and order operators
        for f in &top_fns {
            if symbols.sql_tag_names.contains(&f.name) {
                continue;
            }
            if let Some((op_name, is_order)) =
                match_filter_or_order_op(&f.summary, &symbols.sql_tag_names, &string_chunk_classes)
            {
                if is_order {
                    let dir = if op_name == "asc" {
                        OrderDirection::Asc
                    } else {
                        OrderDirection::Desc
                    };
                    symbols.order_ops.insert(f.name.clone(), dir);
                } else {
                    symbols.filter_ops.insert(f.name.clone(), op_name);
                }
                symbols.drizzle_stmt_indices.insert(f.stmt_idx);
            }
        }
    }

    // 3. Propagate simple top-level aliases (`const int = integer;`, `const decimal = numeric;`, etc.)
    for _ in 0..3 {
        let mut changed = false;
        for (alias, target, stmt_idx) in &simple_aliases {
            if !symbols.drizzle_fns.contains_key(alias)
                && let Some(&drv) = symbols.drizzle_fns.get(target) {
                    symbols.drizzle_fns.insert(alias.clone(), drv);
                    symbols.drizzle_stmt_indices.insert(*stmt_idx);
                    changed = true;
                }
            if !symbols.table_fns.contains_key(alias)
                && let Some(&d) = symbols.table_fns.get(target) {
                    symbols.table_fns.insert(alias.clone(), d);
                    symbols.drizzle_stmt_indices.insert(*stmt_idx);
                    changed = true;
                }
            if !symbols.col_fns.contains_key(alias)
                && let Some(&c) = symbols.col_fns.get(target) {
                    symbols.col_fns.insert(alias.clone(), c);
                    symbols.drizzle_stmt_indices.insert(*stmt_idx);
                    changed = true;
                }
            if !symbols.filter_ops.contains_key(alias)
                && let Some(&op) = symbols.filter_ops.get(target) {
                    symbols.filter_ops.insert(alias.clone(), op);
                    symbols.drizzle_stmt_indices.insert(*stmt_idx);
                    changed = true;
                }
            if !symbols.order_ops.contains_key(alias)
                && let Some(&dir) = symbols.order_ops.get(target) {
                    symbols.order_ops.insert(alias.clone(), dir);
                    symbols.drizzle_stmt_indices.insert(*stmt_idx);
                    changed = true;
                }
            if !symbols.sql_tag_names.contains(alias) && symbols.sql_tag_names.contains(target) {
                symbols.sql_tag_names.insert(alias.clone());
                symbols.drizzle_stmt_indices.insert(*stmt_idx);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // 4. Backward reachability closure over bundled `drizzle-orm` internal statements:
    //    Any non-exported top-level declaration referenced by a known Drizzle internal statement
    //    (e.g. `BaseSQLiteDatabase`, `getSQLiteColumnBuilders`, `bindIfParam`, `isConfig`,
    //    `extractTablesRelationalConfig`, `SQLiteInsertBase`, `Column`, `textDecoder`) is also
    //    internal `drizzle-orm` code and must not be treated as user Drizzle usage.
    if !class_entity_kinds.is_empty() {
        expand_internal_drizzle_stmts(program, &mut symbols);
    }

    symbols
}

struct IdentRefCollector {
    refs: FxHashSet<String>,
}

impl<'a> Visit<'a> for IdentRefCollector {
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        self.refs.insert(it.name.as_str().to_string());
    }
}

fn collect_stmt_decls(stmt: &Statement<'_>) -> Vec<String> {
    let mut out = Vec::new();
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                let mut names = Vec::new();
                collect_binding_names(&d.id, &mut names);
                out.extend(names.into_iter().map(str::to_string));
            }
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.push(id.name.as_str().to_string());
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.push(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
    out
}

fn expand_internal_drizzle_stmts(program: &Program<'_>, symbols: &mut DrizzleSymbols) {
    let mut defs_by_name: FxHashMap<String, usize> = FxHashMap::default();
    let mut exported_names: FxHashSet<String> = FxHashSet::default();
    let mut stmt_refs: Vec<FxHashSet<String>> = Vec::with_capacity(program.body.len());

    for (idx, stmt) in program.body.iter().enumerate() {
        for name in collect_stmt_decls(stmt) {
            defs_by_name.insert(name, idx);
        }
        if let Statement::ExportNamedDeclaration(exp) = stmt {
            for spec in &exp.specifiers {
                let local = match &spec.local {
                    ModuleExportName::IdentifierName(id) => Some(id.name.as_str()),
                    ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
                    ModuleExportName::StringLiteral(sl) => sl.value.as_str(),
                };
                if let Some(l) = local {
                    exported_names.insert(l.to_string());
                }
            }
        } else if let Statement::ExportDefaultDeclaration(exp) = stmt
            && let Some(expr) = exp.declaration.as_expression()
                && let Expression::Identifier(id) = unwrap_parens(expr) {
                    exported_names.insert(id.name.as_str().to_string());
                }
        let mut rc = IdentRefCollector {
            refs: FxHashSet::default(),
        };
        rc.visit_statement(stmt);
        stmt_refs.push(rc.refs);
    }

    // Backward BFS from seeded `drizzle_stmt_indices` (internal library statements never reference user code).
    let mut queue: Vec<usize> = symbols.drizzle_stmt_indices.iter().copied().collect();
    while let Some(idx) = queue.pop() {
        for r in &stmt_refs[idx] {
            if let Some(&def_idx) = defs_by_name.get(r)
                && !exported_names.contains(r) && symbols.drizzle_stmt_indices.insert(def_idx) {
                    queue.push(def_idx);
                }
        }
    }

    // Also include non-exported top-level decls that reference strictly private Drizzle symbols
    // (i.e. internal Drizzle decls NOT in public API: drizzle_fns / table_fns / col_fns / filter_ops / order_ops / sql_tag_names),
    // catching unused bundled helpers like `var union = createSetOperator("union", false)`.
    let mut private_names: FxHashSet<String> = FxHashSet::default();
    for &idx in &symbols.drizzle_stmt_indices {
        for name in collect_stmt_decls(&program.body[idx]) {
            let is_public = symbols.drizzle_fns.contains_key(&name)
                || symbols.table_fns.contains_key(&name)
                || symbols.col_fns.contains_key(&name)
                || symbols.filter_ops.contains_key(&name)
                || symbols.order_ops.contains_key(&name)
                || symbols.sql_tag_names.contains(&name);
            if !is_public {
                private_names.insert(name);
            }
        }
    }
    for _ in 0..4 {
        let mut added = false;
        for (idx, stmt) in program.body.iter().enumerate() {
            if symbols.drizzle_stmt_indices.contains(&idx) {
                continue;
            }
            let decls = collect_stmt_decls(stmt);
            if decls.is_empty() || decls.iter().any(|d| exported_names.contains(d)) {
                continue;
            }
            if stmt_refs[idx].iter().any(|r| private_names.contains(r)) {
                symbols.drizzle_stmt_indices.insert(idx);
                for d in decls {
                    private_names.insert(d);
                }
                added = true;
            }
        }
        if !added {
            break;
        }
    }
}

// Pass 2: Table Schema Collection

fn analyze_column_builder(
    js_name: &str,
    expr: &Expression<'_>,
    expected_dialect: DrizzleDialect,
    symbols: &DrizzleSymbols,
    source: &str,
) -> Option<ColumnSchemaIr> {
    let mut cur = unwrap_parens(expr);
    let mut not_null = false;
    let mut primary_key = false;
    let mut has_static_default = false;
    let mut static_default_js: Option<String> = None;
    let mut has_dynamic_default = false;
    let mut has_on_update = false;

    // Unwrap chained modifiers like `.primaryKey().notNull().default("x").$type<...>()`
    while let Expression::CallExpression(call) = cur {
        let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
            break;
        };
        let method = me.property.name.as_str();
        match method {
            "notNull" => not_null = true,
            "primaryKey" => {
                primary_key = true;
                not_null = true;
            }
            "default" => {
                if call.arguments.len() == 1 {
                    if let Some(arg) = call.arguments[0].as_expression() {
                        if is_static_scalar_literal(arg) {
                            has_static_default = true;
                            let sp = arg.span();
                            static_default_js =
                                Some(source[sp.start as usize..sp.end as usize].to_string());
                        } else {
                            has_dynamic_default = true;
                        }
                    } else {
                        has_dynamic_default = true;
                    }
                } else {
                    has_dynamic_default = true;
                }
            }
            "$default" | "$defaultFn" | "defaultNow" | "defaultRandom" => {
                has_dynamic_default = true;
            }
            "$onUpdate" | "$onUpdateFn" => {
                has_dynamic_default = true;
                has_on_update = true;
            }
            "unique" | "references" | "$type" | "autoincrement" | "unsigned" => {
                // DDL / type-only modifiers; do not alter runtime SQL query semantics
            }
            _ => return None,
        }
        cur = unwrap_parens(&me.object);
    }

    let Expression::CallExpression(base_call) = cur else {
        return None;
    };
    let Expression::Identifier(callee_id) = unwrap_parens(&base_call.callee) else {
        return None;
    };
    let &(col_dialect, canonical) = symbols.col_fns.get(callee_id.name.as_str())?;
    if col_dialect != expected_dialect {
        return None;
    }

    let mut sql_name = js_name.to_string();
    let mut opts_arg: Option<&Expression<'_>> = None;

    if !base_call.arguments.is_empty() {
        let first = base_call.arguments[0].as_expression()?;
        if let Some(s) = extract_static_string(first) {
            sql_name = s;
            opts_arg = base_call.arguments.get(1).and_then(Argument::as_expression);
        } else if matches!(unwrap_parens(first), Expression::ObjectExpression(_)) {
            opts_arg = Some(first);
        } else {
            return None;
        }
    }

    let mode = opts_arg.and_then(|o| extract_string_option(o, "mode"));
    let codec = match expected_dialect {
        DrizzleDialect::Sqlite => match canonical {
            "integer" | "int" => match mode.as_deref() {
                Some("boolean") => ColumnCodec::SqliteBoolean,
                Some("timestamp") => ColumnCodec::SqliteTimestamp,
                Some("timestamp_ms") => ColumnCodec::SqliteTimestampMs,
                None | Some("number") => ColumnCodec::Identity,
                _ => return None,
            },
            "text" => match mode.as_deref() {
                Some("json") => ColumnCodec::Json,
                None | Some("text") => ColumnCodec::Identity,
                _ => return None,
            },
            "blob" => match mode.as_deref() {
                None | Some("buffer") => ColumnCodec::Identity,
                // `blob({ mode: "json" })` and `blob({ mode: "bigint" })` use Buffer encoding -> fall back!
                _ => return None,
            },
            "numeric" => match mode.as_deref() {
                Some("bigint") => return None,
                _ => ColumnCodec::Identity,
            },
            _ => ColumnCodec::Identity,
        },
        DrizzleDialect::Pg => match canonical {
            "json" | "jsonb" => ColumnCodec::Json,
            "timestamp" => match mode.as_deref() {
                None | Some("date") => ColumnCodec::PgTimestamp,
                Some("string") => ColumnCodec::Identity,
                _ => return None,
            },
            "bigint" => {
                if mode.as_deref() == Some("bigint") {
                    return None;
                }
                ColumnCodec::Identity
            }
            _ => ColumnCodec::Identity,
        },
        DrizzleDialect::Mysql => match canonical {
            "json" => ColumnCodec::Json,
            "boolean" => ColumnCodec::MysqlBoolean,
            "timestamp" | "datetime" => match mode.as_deref() {
                None | Some("date") => ColumnCodec::MysqlTimestamp,
                Some("string") => ColumnCodec::Identity,
                _ => return None,
            },
            "bigint" => {
                if mode.as_deref() == Some("bigint") {
                    return None;
                }
                ColumnCodec::Identity
            }
            _ => ColumnCodec::Identity,
        },
    };

    Some(ColumnSchemaIr {
        js_name: js_name.to_string(),
        sql_name,
        codec,
        not_null,
        primary_key,
        has_static_default,
        static_default_js,
        has_dynamic_default,
        has_on_update,
    })
}

struct ScopedReassignedCollector<'a> {
    reassigned: FxHashSet<String>,
    scope: ScopeStack<'a>,
}

impl<'a> Visit<'a> for ScopedReassignedCollector<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
        let mark = self.scope.mark();
        let mut names = Vec::new();
        if let Some(id) = &func.id {
            names.push(id.name.as_str());
        }
        for p in &func.params.items {
            collect_binding_names(&p.pattern, &mut names);
        }
        if let Some(rest) = &func.params.rest {
            collect_binding_names(&rest.rest.argument, &mut names);
        }
        for n in names {
            self.scope.push(n);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        let mut names = Vec::new();
        for p in &arrow.params.items {
            collect_binding_names(&p.pattern, &mut names);
        }
        if let Some(rest) = &arrow.params.rest {
            collect_binding_names(&rest.rest.argument, &mut names);
        }
        for n in names {
            self.scope.push(n);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        for s in &block.body {
            match s {
                Statement::VariableDeclaration(vd) => {
                    let mut names = Vec::new();
                    for d in &vd.declarations {
                        collect_binding_names(&d.id, &mut names);
                    }
                    for n in names {
                        self.scope.push(n);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.scope.push(id.name.as_str());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.scope.push(id.name.as_str());
                    }
                }
                _ => {}
            }
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        let mut names = FxHashSet::default();
        collect_assign_target_names(&it.left, &mut names);
        for n in names {
            if !self.scope.is_shadowed(&n) {
                self.reassigned.insert(n);
            }
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &it.argument {
            let n = id.name.as_str();
            if !self.scope.is_shadowed(n) {
                self.reassigned.insert(n.to_string());
            }
        }
        walk::walk_update_expression(self, it);
    }
}

fn collect_reassigned_in_stmts<'a>(stmts: &'a [Statement<'a>]) -> FxHashSet<String> {
    let mut c = ScopedReassignedCollector {
        reassigned: FxHashSet::default(),
        scope: ScopeStack::new(),
    };
    for s in stmts {
        c.visit_statement(s);
    }
    c.reassigned
}

fn collect_assign_target_names(
    target: &oxc_ast::ast::AssignmentTarget<'_>,
    out: &mut FxHashSet<String>,
) {
    match target {
        oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
        oxc_ast::ast::AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(
                        p,
                    ) => {
                        out.insert(p.binding.name.as_str().to_string());
                    }
                    oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        collect_assign_target_maybe_default(&p.binding, out);
                    }
                }
            }
            if let Some(rest) = &obj.rest {
                collect_assign_target_names(&rest.target, out);
            }
        }
        oxc_ast::ast::AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for el in &arr.elements {
                if let Some(m) = el.as_assignment_target_maybe_default() {
                    collect_assign_target_maybe_default(m, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_assign_target_names(&rest.target, out);
            }
        }
        _ => {}
    }
}

fn collect_assign_target_maybe_default(
    t: &oxc_ast::ast::AssignmentTargetMaybeDefault<'_>,
    out: &mut FxHashSet<String>,
) {
    match t {
        oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
            collect_assign_target_names(&d.binding, out);
        }
        other => {
            if let Some(at) = other.as_assignment_target() {
                collect_assign_target_names(at, out);
            }
        }
    }
}

fn collect_reassigned_names<'a>(program: &'a Program<'a>) -> FxHashSet<String> {
    collect_reassigned_in_stmts(&program.body)
}

fn collect_tables(
    program: &Program<'_>,
    source: &str,
    symbols: &DrizzleSymbols,
    reassigned: &FxHashSet<String>,
) -> (FxHashMap<String, TableSchemaIr>, FxHashSet<Span>) {
    let mut tables = FxHashMap::default();
    let mut table_decl_spans = FxHashSet::default();

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        if symbols.drizzle_stmt_indices.contains(&stmt_idx) {
            continue;
        }
        let (vd, is_exported) = match stmt {
            Statement::VariableDeclaration(vd) => (vd.as_ref(), false),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::VariableDeclaration(vd) => (vd.as_ref(), true),
                _ => continue,
            },
            _ => continue,
        };
        if !matches!(
            vd.kind,
            VariableDeclarationKind::Const
                | VariableDeclarationKind::Var
                | VariableDeclarationKind::Let
        ) {
            continue;
        }
        for decl in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &decl.id else {
                continue;
            };
            if vd.kind != VariableDeclarationKind::Const && reassigned.contains(id.name.as_str()) {
                continue;
            }
            let Some(init) = &decl.init else {
                continue;
            };
            let Expression::CallExpression(call) = unwrap_parens(init) else {
                continue;
            };
            let Expression::Identifier(fn_id) = unwrap_parens(&call.callee) else {
                continue;
            };
            let Some(&dialect) = symbols.table_fns.get(fn_id.name.as_str()) else {
                continue;
            };
            if call.arguments.len() < 2 {
                continue;
            }
            let Some(name_arg) = call.arguments[0].as_expression() else {
                continue;
            };
            let Some(cols_arg) = call.arguments[1].as_expression() else {
                continue;
            };
            let Some(sql_name) = extract_static_string(name_arg) else {
                continue;
            };
            let Expression::ObjectExpression(cols_obj) = unwrap_parens(cols_arg) else {
                continue;
            };

            let mut columns = Vec::new();
            let mut column_by_js_name = FxHashMap::default();
            let mut ok = true;

            for prop in &cols_obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    ok = false;
                    break;
                };
                let Some(js_name) = get_property_key_name(&p.key) else {
                    ok = false;
                    break;
                };
                let Some(col) =
                    analyze_column_builder(&js_name, &p.value, dialect, symbols, source)
                else {
                    ok = false;
                    break;
                };
                column_by_js_name.insert(js_name, columns.len());
                columns.push(col);
            }

            if ok && !columns.is_empty() {
                let var_name = id.name.as_str().to_string();
                table_decl_spans.insert(decl.span());
                tables.insert(
                    var_name.clone(),
                    TableSchemaIr {
                        var_name,
                        sql_name,
                        dialect,
                        columns,
                        column_by_js_name,
                        is_exported,
                    },
                );
            }
        }
    }

    (tables, table_decl_spans)
}

// Pass 3: Drizzle Client Extraction & Query Chain Parsing

fn is_simple_drizzle_options(expr: &Expression<'_>) -> bool {
    let Expression::ObjectExpression(obj) = unwrap_parens(expr) else {
        return false;
    };
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return false;
        };
        if get_property_key_name(&p.key).as_deref() != Some("schema") {
            return false;
        }
    }
    true
}

/// Extract the raw driver client expression from `drizzle(...)`:
/// - `drizzle(client)` or `drizzle(client, { schema })` -> `(client, false)`
/// - `drizzle({ client })` or `drizzle({ client, schema })` -> `(client, is_shorthand)`
/// - Rejects string URLs (`drizzle(":memory:")`), template literals, `{ connection }`,
///   or config objects with `logger`, `cache`, `casing`, or spreads.
fn extract_drizzle_client_expr<'a>(
    call: &'a CallExpression<'a>,
) -> Option<(&'a Expression<'a>, bool)> {
    if call.arguments.is_empty() || call.arguments.len() > 2 {
        return None;
    }
    let raw_first = call.arguments[0].as_expression()?;
    let first = unwrap_parens(raw_first);

    if matches!(
        first,
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_)
    ) {
        return None;
    }

    if let Expression::ObjectExpression(obj) = first {
        if call.arguments.len() != 1 {
            return None;
        }
        let mut client: Option<(&'a Expression<'a>, bool)> = None;
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return None;
            };
            let key = get_property_key_name(&p.key)?;
            if key == "client" {
                client = Some((&p.value, p.shorthand));
            } else if key == "schema" {
                // schema-only option does not alter SQL builder output
            } else {
                return None;
            }
        }
        return client;
    }

    if call.arguments.len() == 2 {
        let second = call.arguments[1].as_expression()?;
        if !is_simple_drizzle_options(second) {
            return None;
        }
    }

    Some((raw_first, false))
}

struct UnsafeSqlFinder<'a, 's> {
    symbols: &'s DrizzleSymbols,
    tables: &'s FxHashMap<String, TableSchemaIr>,
    shadowed: &'s ScopeStack<'a>,
    found: Option<String>,
}

impl<'a, 's> Visit<'a> for UnsafeSqlFinder<'a, 's> {
    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        if self.found.is_some() {
            return;
        }
        if let Expression::Identifier(id) = unwrap_parens(&it.tag) {
            let name = id.name.as_str();
            if self.symbols.sql_tag_names.contains(name) && !self.shadowed.is_shadowed(name) {
                self.found = Some("sql tagged template fragment".to_string());
                return;
            }
        }
        walk::walk_tagged_template_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if self.found.is_some() {
            return;
        }
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&it.callee)
            && let Expression::Identifier(id) = unwrap_parens(&me.object) {
                let name = id.name.as_str();
                if self.symbols.sql_tag_names.contains(name) && !self.shadowed.is_shadowed(name) {
                    self.found = Some(format!("sql.{}() fragment", me.property.name.as_str()));
                    return;
                }
            }
        walk::walk_call_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if self.found.is_some() {
            return;
        }
        if let Expression::Identifier(id) = unwrap_parens(&it.object) {
            let tname = id.name.as_str();
            let col_name = it.property.name.as_str();
            if !self.shadowed.is_shadowed(tname)
                && let Some(t) = self.tables.get(tname)
                    && t.column(col_name).is_some() {
                        self.found = Some(format!(
                            "column expression {tname}.{col_name} in value position"
                        ));
                        return;
                    }
        }
        walk::walk_static_member_expression(self, it);
    }
}

fn contains_unsafe_sql_or_column<'a>(
    expr: &Expression<'a>,
    symbols: &DrizzleSymbols,
    tables: &FxHashMap<String, TableSchemaIr>,
    shadowed: &ScopeStack<'a>,
) -> Option<String> {
    let mut finder = UnsafeSqlFinder {
        symbols,
        tables,
        shadowed,
        found: None,
    };
    finder.visit_expression(expr);
    finder.found
}

fn resolve_column_ref(
    expr: &Expression<'_>,
    tables: &FxHashMap<String, TableSchemaIr>,
    expected_dialect: DrizzleDialect,
    shadowed: &ScopeStack<'_>,
) -> Option<ColumnRefIr> {
    let Expression::StaticMemberExpression(me) = unwrap_parens(expr) else {
        return None;
    };
    let Expression::Identifier(id) = unwrap_parens(&me.object) else {
        return None;
    };
    let table_name = id.name.as_str();
    if shadowed.is_shadowed(table_name) {
        return None;
    }
    let table = tables.get(table_name)?;
    if table.dialect != expected_dialect {
        return None;
    }
    let col = table.column(me.property.name.as_str())?.clone();
    Some(ColumnRefIr {
        table_sql_name: table.sql_name.clone(),
        table_var_name: table.var_name.clone(),
        col,
    })
}

fn resolve_table_ident(
    expr: &Expression<'_>,
    tables: &FxHashMap<String, TableSchemaIr>,
    expected_dialect: DrizzleDialect,
    shadowed: &ScopeStack<'_>,
) -> Result<TableSchemaIr, DrizzleError> {
    let Expression::Identifier(id) = unwrap_parens(expr) else {
        return Err(DrizzleError::unsupported(
            "Expected static table identifier",
        ));
    };
    let name = id.name.as_str();
    if shadowed.is_shadowed(name) {
        return Err(DrizzleError::unsupported(format!(
            "Shadowed table identifier \"{name}\""
        )));
    }
    let Some(t) = tables.get(name) else {
        return Err(DrizzleError::unsupported(format!(
            "Unknown Drizzle table \"{name}\""
        )));
    };
    if t.dialect != expected_dialect {
        return Err(DrizzleError::unsupported(format!(
            "Table \"{}\" dialect ({:?}) does not match db dialect ({:?})",
            t.sql_name, t.dialect, expected_dialect
        )));
    }
    Ok(t.clone())
}

fn parse_param_expr<'a>(
    expr: &Expression<'a>,
    codec: ColumnCodec,
    symbols: &DrizzleSymbols,
    tables: &FxHashMap<String, TableSchemaIr>,
    shadowed: &ScopeStack<'a>,
    source: &str,
) -> Result<ParamExprIr, DrizzleError> {
    if let Some(unsafe_reason) = contains_unsafe_sql_or_column(expr, symbols, tables, shadowed) {
        return Err(DrizzleError::unsupported(format!(
            "Dynamic or unsafe expression in parameter: {unsafe_reason}"
        )));
    }
    Ok(ParamExprIr {
        expr_js: safe_expr_slice(expr, source),
        codec,
        undef_fallback_js: None,
    })
}

fn parse_where_expr<'a>(
    expr: &Expression<'a>,
    expected_dialect: DrizzleDialect,
    symbols: &DrizzleSymbols,
    tables: &FxHashMap<String, TableSchemaIr>,
    shadowed: &ScopeStack<'a>,
    source: &str,
) -> Result<WhereExprIr, DrizzleError> {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return Err(DrizzleError::unsupported(
            "Dynamic or non-static WHERE condition",
        ));
    };
    let Expression::Identifier(fn_id) = unwrap_parens(&call.callee) else {
        return Err(DrizzleError::unsupported(
            "Dynamic or non-static WHERE condition",
        ));
    };
    let fn_name = fn_id.name.as_str();
    if shadowed.is_shadowed(fn_name) {
        return Err(DrizzleError::unsupported(format!(
            "Shadowed filter operator {fn_name}"
        )));
    }
    let Some(&canonical) = symbols.filter_ops.get(fn_name) else {
        return Err(DrizzleError::unsupported(format!(
            "Unsupported WHERE operator: {fn_name}"
        )));
    };

    if let Some(bin_op) = binary_op_from_canonical(canonical) {
        if call.arguments.len() != 2 {
            return Err(DrizzleError::unsupported(format!(
                "{canonical}() requires 2 arguments"
            )));
        }
        let arg0 = call.arguments[0]
            .as_expression()
            .ok_or_else(|| DrizzleError::unsupported("Spread argument in WHERE operator"))?;
        let arg1 = call.arguments[1]
            .as_expression()
            .ok_or_else(|| DrizzleError::unsupported("Spread argument in WHERE operator"))?;
        let left = resolve_column_ref(arg0, tables, expected_dialect, shadowed).ok_or_else(
            || DrizzleError::unsupported(format!("{canonical}() LHS must be a static table.column")),
        )?;
        if let Some(right_col) = resolve_column_ref(arg1, tables, expected_dialect, shadowed) {
            return Ok(WhereExprIr::Binary {
                op: bin_op,
                left,
                right: WhereRightIr::Col(right_col),
            });
        }
        let param = parse_param_expr(arg1, left.col.codec, symbols, tables, shadowed, source)?;
        return Ok(WhereExprIr::Binary {
            op: bin_op,
            left,
            right: WhereRightIr::Param(param),
        });
    }

    match canonical {
        "isNull" | "isNotNull" => {
            if call.arguments.len() != 1 {
                return Err(DrizzleError::unsupported(format!(
                    "{canonical}() requires 1 argument"
                )));
            }
            let arg0 = call.arguments[0]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread argument in null check"))?;
            let col = resolve_column_ref(arg0, tables, expected_dialect, shadowed).ok_or_else(
                || {
                    DrizzleError::unsupported(format!(
                        "{canonical}() argument must be a static table.column"
                    ))
                },
            )?;
            Ok(WhereExprIr::NullCheck {
                is_not_null: canonical == "isNotNull",
                col,
            })
        }
        "between" | "notBetween" => {
            if call.arguments.len() != 3 {
                return Err(DrizzleError::unsupported(format!(
                    "{canonical}() requires 3 arguments"
                )));
            }
            let arg0 = call.arguments[0]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread argument in between"))?;
            let arg1 = call.arguments[1]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread argument in between"))?;
            let arg2 = call.arguments[2]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread argument in between"))?;
            let col = resolve_column_ref(arg0, tables, expected_dialect, shadowed).ok_or_else(
                || {
                    DrizzleError::unsupported(format!(
                        "{canonical}() LHS must be a static table.column"
                    ))
                },
            )?;
            let low = parse_param_expr(arg1, col.col.codec, symbols, tables, shadowed, source)?;
            let high = parse_param_expr(arg2, col.col.codec, symbols, tables, shadowed, source)?;
            Ok(WhereExprIr::Between {
                negated: canonical == "notBetween",
                col,
                low,
                high,
            })
        }
        "inArray" | "notInArray" => {
            if call.arguments.len() != 2 {
                return Err(DrizzleError::unsupported(format!(
                    "{canonical}() requires 2 arguments"
                )));
            }
            let arg0 = call.arguments[0]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread argument in inArray"))?;
            let arg1 = call.arguments[1]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread argument in inArray"))?;
            let col = resolve_column_ref(arg0, tables, expected_dialect, shadowed).ok_or_else(
                || {
                    DrizzleError::unsupported(format!(
                        "{canonical}() LHS must be a static table.column"
                    ))
                },
            )?;
            let Expression::ArrayExpression(arr) = unwrap_parens(arg1) else {
                return Err(DrizzleError::unsupported(format!(
                    "{canonical}() requires a static array literal"
                )));
            };
            let mut items = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                let Some(el_expr) = el.as_expression() else {
                    return Err(DrizzleError::unsupported(format!(
                        "{canonical}() does not support spread or elision elements"
                    )));
                };
                items.push(parse_param_expr(
                    el_expr,
                    col.col.codec,
                    symbols,
                    tables,
                    shadowed,
                    source,
                )?);
            }
            Ok(WhereExprIr::InArray {
                negated: canonical == "notInArray",
                col,
                items,
            })
        }
        "and" | "or" => {
            if call.arguments.is_empty() {
                return Err(DrizzleError::unsupported(format!("Empty {canonical}()")));
            }
            let mut items = Vec::with_capacity(call.arguments.len());
            for arg in &call.arguments {
                let arg_expr = arg
                    .as_expression()
                    .ok_or_else(|| DrizzleError::unsupported("Spread in and()/or()"))?;
                items.push(parse_where_expr(
                    arg_expr,
                    expected_dialect,
                    symbols,
                    tables,
                    shadowed,
                    source,
                )?);
            }
            Ok(WhereExprIr::Logic {
                op: if canonical == "and" {
                    LogicOp::And
                } else {
                    LogicOp::Or
                },
                items,
            })
        }
        "not" => {
            if call.arguments.len() != 1 {
                return Err(DrizzleError::unsupported("not() requires 1 argument"));
            }
            let arg0 = call.arguments[0]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread in not()"))?;
            let inner = parse_where_expr(
                arg0,
                expected_dialect,
                symbols,
                tables,
                shadowed,
                source,
            )?;
            Ok(WhereExprIr::Not {
                inner: Box::new(inner),
            })
        }
        _ => Err(DrizzleError::unsupported(format!(
            "Unsupported WHERE operator: {canonical}"
        ))),
    }
}

fn all_leaves_nullable(
    nodes: &[ProjectionNodeIr],
    nullable_tables: &FxHashSet<String>,
) -> bool {
    if nodes.is_empty() {
        return false;
    }
    for n in nodes {
        match n {
            ProjectionNodeIr::Column { col_ref, .. } => {
                if !nullable_tables.contains(&col_ref.table_var_name) {
                    return false;
                }
            }
            ProjectionNodeIr::Nested { fields, .. } => {
                if !all_leaves_nullable(fields, nullable_tables) {
                    return false;
                }
            }
        }
    }
    true
}

fn parse_projection_nodes(
    obj: &ObjectExpression<'_>,
    expected_dialect: DrizzleDialect,
    tables: &FxHashMap<String, TableSchemaIr>,
    shadowed: &ScopeStack<'_>,
    nullable_tables: &FxHashSet<String>,
    flat_columns: &mut Vec<ColumnRefIr>,
) -> Result<Vec<ProjectionNodeIr>, DrizzleError> {
    let mut nodes = Vec::with_capacity(obj.properties.len());
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return Err(DrizzleError::unsupported(
                "Spread or method in projection object",
            ));
        };
        let Some(out_key) = get_property_key_name(&p.key) else {
            return Err(DrizzleError::unsupported(
                "Computed property key in projection",
            ));
        };
        let val_expr = unwrap_parens(&p.value);

        // 1. Direct column ref: `users.id`
        if let Some(col_ref) = resolve_column_ref(val_expr, tables, expected_dialect, shadowed) {
            let flat_index = flat_columns.len();
            flat_columns.push(col_ref.clone());
            nodes.push(ProjectionNodeIr::Column {
                out_key,
                col_ref,
                flat_index,
            });
            continue;
        }

        // 2. Whole table reference: `{ user: users }`
        if let Expression::Identifier(id) = val_expr {
            let tname = id.name.as_str();
            if !shadowed.is_shadowed(tname)
                && let Some(tbl) = tables.get(tname)
                    && tbl.dialect == expected_dialect {
                        let mut fields = Vec::with_capacity(tbl.columns.len());
                        for col in &tbl.columns {
                            let c_ref = ColumnRefIr {
                                table_sql_name: tbl.sql_name.clone(),
                                table_var_name: tbl.var_name.clone(),
                                col: col.clone(),
                            };
                            let flat_index = flat_columns.len();
                            flat_columns.push(c_ref.clone());
                            fields.push(ProjectionNodeIr::Column {
                                out_key: col.js_name.clone(),
                                col_ref: c_ref,
                                flat_index,
                            });
                        }
                        let nullable_group = nullable_tables.contains(&tbl.var_name);
                        nodes.push(ProjectionNodeIr::Nested {
                            out_key,
                            fields,
                            nullable_group,
                        });
                        continue;
                    }
        }

        // 3. Nested object literal: `{ author: { id: users.id, email: users.email } }`
        if let Expression::ObjectExpression(nested_obj) = val_expr {
            let fields = parse_projection_nodes(
                nested_obj,
                expected_dialect,
                tables,
                shadowed,
                nullable_tables,
                flat_columns,
            )?;
            let nullable_group = all_leaves_nullable(&fields, nullable_tables);
            nodes.push(ProjectionNodeIr::Nested {
                out_key,
                fields,
                nullable_group,
            });
            continue;
        }

        return Err(DrizzleError::unsupported(format!(
            "Unsupported projection expression for key \"{out_key}\""
        )));
    }
    Ok(nodes)
}

fn parse_projection_object(
    obj: &ObjectExpression<'_>,
    expected_dialect: DrizzleDialect,
    tables: &FxHashMap<String, TableSchemaIr>,
    shadowed: &ScopeStack<'_>,
    table_qualified: bool,
    nullable_tables: &FxHashSet<String>,
) -> Result<ProjectionIr, DrizzleError> {
    let mut flat_columns = Vec::new();
    let tree = parse_projection_nodes(
        obj,
        expected_dialect,
        tables,
        shadowed,
        nullable_tables,
        &mut flat_columns,
    )?;
    if flat_columns.is_empty() {
        return Err(DrizzleError::unsupported("Empty projection object"));
    }
    Ok(ProjectionIr {
        flat_columns,
        tree,
        is_table_qualified: table_qualified,
    })
}

fn parse_insert_row_object<'a>(
    obj: &ObjectExpression<'a>,
    table: &TableSchemaIr,
    symbols: &DrizzleSymbols,
    tables: &FxHashMap<String, TableSchemaIr>,
    shadowed: &ScopeStack<'a>,
    source: &str,
) -> Result<InsertRowIr, DrizzleError> {
    let mut values_by_js_name = FxHashMap::default();
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return Err(DrizzleError::unsupported(
                "Dynamic spread in insert().values()",
            ));
        };
        let Some(key) = get_property_key_name(&p.key) else {
            return Err(DrizzleError::unsupported(
                "Computed key in insert().values()",
            ));
        };
        if table.column(&key).is_none() {
            return Err(DrizzleError::unsupported(format!(
                "Unknown column \"{key}\" on table \"{}\"",
                table.sql_name
            )));
        }
        let unwrapped = unwrap_parens(&p.value);
        if let Expression::Identifier(id) = unwrapped
            && id.name.as_str() == "undefined" {
                continue;
            }
        if matches!(unwrapped, Expression::UnaryExpression(u) if u.operator == UnaryOperator::Void && is_static_scalar_literal(&u.argument))
        {
            continue;
        }
        if let Some(unsafe_reason) =
            contains_unsafe_sql_or_column(&p.value, symbols, tables, shadowed)
        {
            return Err(DrizzleError::unsupported(format!(
                "Dynamic SQL in insert().values() for \"{key}\": {unsafe_reason}"
            )));
        }
        values_by_js_name.insert(
            key,
            InsertValueIr {
                expr_js: safe_expr_slice(&p.value, source),
                is_literal: is_static_scalar_literal(&p.value),
            },
        );
    }
    Ok(InsertRowIr { values_by_js_name })
}

struct ChainStep<'a> {
    method: &'a str,
    call: &'a CallExpression<'a>,
}

fn try_extract_chain<'a>(
    outermost: &'a CallExpression<'a>,
) -> Option<(&'a str, Vec<ChainStep<'a>>)> {
    let mut rev_steps = Vec::new();
    let mut cur_call = outermost;

    loop {
        let Expression::StaticMemberExpression(me) = unwrap_parens(&cur_call.callee) else {
            return None;
        };
        rev_steps.push(ChainStep {
            method: me.property.name.as_str(),
            call: cur_call,
        });
        match unwrap_parens(&me.object) {
            Expression::CallExpression(inner) => cur_call = inner,
            Expression::Identifier(root_id) => {
                rev_steps.reverse();
                return Some((root_id.name.as_str(), rev_steps));
            }
            _ => return None,
        }
    }
}

fn parse_terminal_method(name: &str) -> Option<TerminalKind> {
    match name {
        "all" => Some(TerminalKind::All),
        "get" => Some(TerminalKind::Get),
        "run" => Some(TerminalKind::Run),
        "values" => Some(TerminalKind::Values),
        "execute" => Some(TerminalKind::Execute),
        "toSQL" => Some(TerminalKind::ToSql),
        _ => None,
    }
}

fn determine_terminal<'a>(
    steps: &'a [ChainStep<'a>],
    is_awaited_or_async_return: bool,
) -> Result<(&'a [ChainStep<'a>], TerminalKind), DrizzleError> {
    let Some(last) = steps.last() else {
        return Err(DrizzleError::unsupported("Empty Drizzle query chain"));
    };
    let is_insert_values = last.method == "values"
        && steps.first().is_some_and(|s| s.method == "insert")
        && !last.call.arguments.is_empty();
    if !is_insert_values
        && let Some(term) = parse_terminal_method(last.method) {
            if !last.call.arguments.is_empty() {
                return Err(DrizzleError::unsupported(format!(
                    "Terminal .{}() with arguments is unsupported",
                    last.method
                )));
            }
            return Ok((&steps[..steps.len() - 1], term));
        }
    if is_awaited_or_async_return {
        return Ok((steps, TerminalKind::Await));
    }
    Err(DrizzleError::unsupported(
        "Non-terminal query builder (may escape or be conditionally extended at runtime)",
    ))
}

fn parse_returning_step(
    step: &ChainStep<'_>,
    table: &TableSchemaIr,
    dialect: DrizzleDialect,
    tables: &FxHashMap<String, TableSchemaIr>,
    shadowed: &ScopeStack<'_>,
) -> Result<ProjectionIr, DrizzleError> {
    if step.call.arguments.len() > 1 {
        return Err(DrizzleError::unsupported("Invalid .returning() call"));
    }
    if step.call.arguments.is_empty() {
        return Ok(build_full_table_projection(table, false));
    }
    let arg = step.call.arguments[0]
        .as_expression()
        .ok_or_else(|| DrizzleError::unsupported("Spread in .returning()"))?;
    let Expression::ObjectExpression(obj) = unwrap_parens(arg) else {
        return Err(DrizzleError::unsupported(
            ".returning() requires static object literal",
        ));
    };
    parse_projection_object(obj, dialect, tables, shadowed, false, &FxHashSet::default())
}

#[allow(clippy::too_many_arguments)]
fn parse_query_chain<'a>(
    driver: DrizzleDriver,
    dialect: DrizzleDialect,
    steps: &[ChainStep<'a>],
    is_awaited_or_async_return: bool,
    symbols: &DrizzleSymbols,
    tables: &FxHashMap<String, TableSchemaIr>,
    shadowed: &ScopeStack<'a>,
    source: &str,
) -> Result<DrizzleQueryIr, DrizzleError> {
    let (body_steps, terminal) = determine_terminal(steps, is_awaited_or_async_return)?;
    let Some((first, rest)) = body_steps.split_first() else {
        return Err(DrizzleError::unsupported("Empty Drizzle query chain"));
    };

    match first.method {
        "select" | "selectDistinct" => {
            let distinct = first.method == "selectDistinct";
            if first.call.arguments.len() > 1 {
                return Err(DrizzleError::unsupported(format!(
                    "{}() accepts at most 1 argument",
                    first.method
                )));
            }
            let proj_obj = if let Some(arg) = first.call.arguments.first() {
                let expr = arg
                    .as_expression()
                    .ok_or_else(|| DrizzleError::unsupported("Spread in select()"))?;
                let Expression::ObjectExpression(obj) = unwrap_parens(expr) else {
                    return Err(DrizzleError::unsupported(format!(
                        "{}() projection must be a static object literal",
                        first.method
                    )));
                };
                Some(obj)
            } else {
                None
            };

            let mut from_table: Option<TableSchemaIr> = None;
            let mut joins: Vec<JoinIr> = Vec::new();
            let mut where_clause: Option<WhereExprIr> = None;
            let mut order_by: Vec<OrderByItemIr> = Vec::new();
            let mut limit: Option<ParamExprIr> = None;
            let mut offset: Option<ParamExprIr> = None;

            for step in rest {
                match step.method {
                    "from" => {
                        if from_table.is_some() || step.call.arguments.len() != 1 {
                            return Err(DrizzleError::unsupported("Invalid .from() call"));
                        }
                        let arg0 = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in .from()"))?;
                        from_table =
                            Some(resolve_table_ident(arg0, tables, dialect, shadowed)?);
                    }
                    "innerJoin" | "leftJoin" | "rightJoin" | "fullJoin" => {
                        if from_table.is_none() || step.call.arguments.len() != 2 {
                            return Err(DrizzleError::unsupported(format!(
                                "Invalid .{}() call",
                                step.method
                            )));
                        }
                        let arg0 = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in join"))?;
                        let arg1 = step.call.arguments[1]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in join"))?;
                        let join_table = resolve_table_ident(arg0, tables, dialect, shadowed)?;
                        let on =
                            parse_where_expr(arg1, dialect, symbols, tables, shadowed, source)?;
                        let kind = match step.method {
                            "innerJoin" => JoinKind::Inner,
                            "leftJoin" => JoinKind::Left,
                            "rightJoin" => JoinKind::Right,
                            _ => JoinKind::Full,
                        };
                        joins.push(JoinIr {
                            kind,
                            table: join_table,
                            on,
                        });
                    }
                    "where" => {
                        if where_clause.is_some() || step.call.arguments.len() != 1 {
                            return Err(DrizzleError::unsupported(
                                "Invalid or duplicate .where() call",
                            ));
                        }
                        let arg0 = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in .where()"))?;
                        where_clause = Some(parse_where_expr(
                            arg0, dialect, symbols, tables, shadowed, source,
                        )?);
                    }
                    "orderBy" => {
                        if !order_by.is_empty() || step.call.arguments.is_empty() {
                            return Err(DrizzleError::unsupported(
                                "Invalid or duplicate .orderBy()",
                            ));
                        }
                        for arg in &step.call.arguments {
                            let arg_expr = arg
                                .as_expression()
                                .ok_or_else(|| DrizzleError::unsupported("Spread in .orderBy()"))?;
                            let u = unwrap_parens(arg_expr);
                            if let Expression::CallExpression(oc) = u
                                && let Expression::Identifier(oid) = unwrap_parens(&oc.callee) {
                                    let oname = oid.name.as_str();
                                    if !shadowed.is_shadowed(oname) {
                                        let Some(&dir) = symbols.order_ops.get(oname) else {
                                            return Err(DrizzleError::unsupported(format!(
                                                "Unsupported orderBy operator: {oname}"
                                            )));
                                        };
                                        if oc.arguments.len() != 1 {
                                            return Err(DrizzleError::unsupported(format!(
                                                "{oname}() requires 1 argument"
                                            )));
                                        }
                                        let inner = oc.arguments[0].as_expression().ok_or_else(
                                            || DrizzleError::unsupported("Spread in orderBy"),
                                        )?;
                                        let col =
                                            resolve_column_ref(inner, tables, dialect, shadowed)
                                                .ok_or_else(|| {
                                                    DrizzleError::unsupported(
                                                        "orderBy() requires static table.column",
                                                    )
                                                })?;
                                        order_by.push(OrderByItemIr { col, direction: dir });
                                        continue;
                                    }
                                }
                            let col = resolve_column_ref(u, tables, dialect, shadowed).ok_or_else(
                                || {
                                    DrizzleError::unsupported(
                                        "orderBy() requires static table.column or asc/desc",
                                    )
                                },
                            )?;
                            order_by.push(OrderByItemIr {
                                col,
                                direction: OrderDirection::Bare,
                            });
                        }
                    }
                    "limit" => {
                        if limit.is_some() || step.call.arguments.len() != 1 {
                            return Err(DrizzleError::unsupported("Invalid .limit() call"));
                        }
                        let arg0 = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in .limit()"))?;
                        limit = Some(parse_param_expr(
                            arg0,
                            ColumnCodec::Identity,
                            symbols,
                            tables,
                            shadowed,
                            source,
                        )?);
                    }
                    "offset" => {
                        if offset.is_some() || step.call.arguments.len() != 1 {
                            return Err(DrizzleError::unsupported("Invalid .offset() call"));
                        }
                        let arg0 = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in .offset()"))?;
                        offset = Some(parse_param_expr(
                            arg0,
                            ColumnCodec::Identity,
                            symbols,
                            tables,
                            shadowed,
                            source,
                        )?);
                    }
                    other => {
                        return Err(DrizzleError::unsupported(format!(
                            "Unsupported select chain method: .{other}()"
                        )));
                    }
                }
            }

            let Some(from) = from_table else {
                return Err(DrizzleError::unsupported("select() missing .from()"));
            };

            let mut nullable_tables = FxHashSet::default();
            let mut seen_tables = vec![from.var_name.clone()];
            for j in &joins {
                match j.kind {
                    JoinKind::Left => {
                        nullable_tables.insert(j.table.var_name.clone());
                    }
                    JoinKind::Right => {
                        for t in &seen_tables {
                            nullable_tables.insert(t.clone());
                        }
                    }
                    JoinKind::Full => {
                        for t in &seen_tables {
                            nullable_tables.insert(t.clone());
                        }
                        nullable_tables.insert(j.table.var_name.clone());
                    }
                    JoinKind::Inner => {}
                }
                seen_tables.push(j.table.var_name.clone());
            }

            let is_table_qualified = !joins.is_empty();
            let projection = if let Some(obj) = proj_obj {
                parse_projection_object(
                    obj,
                    dialect,
                    tables,
                    shadowed,
                    is_table_qualified,
                    &nullable_tables,
                )?
            } else if joins.is_empty() {
                build_full_table_projection(&from, false)
            } else {
                return Err(DrizzleError::unsupported(
                    "Unprojected select() with joins falls back to native Drizzle",
                ));
            };

            Ok(DrizzleQueryIr::Select {
                dialect,
                driver,
                distinct,
                from,
                joins,
                projection,
                where_clause,
                order_by,
                limit,
                offset,
                terminal,
            })
        }

        "insert" => {
            if first.call.arguments.len() != 1 {
                return Err(DrizzleError::unsupported(
                    "insert() requires 1 table argument",
                ));
            }
            let arg0 = first.call.arguments[0]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread in insert()"))?;
            let table = resolve_table_ident(arg0, tables, dialect, shadowed)?;

            let mut rows: Option<Vec<InsertRowIr>> = None;
            let mut on_conflict_do_nothing = false;
            let mut ignore = false;
            let mut returning: Option<ProjectionIr> = None;

            for step in rest {
                match step.method {
                    "values" => {
                        if rows.is_some() || step.call.arguments.len() != 1 {
                            return Err(DrizzleError::unsupported("Invalid .values() call"));
                        }
                        let arg = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in .values()"))?;
                        match unwrap_parens(arg) {
                            Expression::ObjectExpression(obj) => {
                                rows = Some(vec![parse_insert_row_object(
                                    obj, &table, symbols, tables, shadowed, source,
                                )?]);
                            }
                            Expression::ArrayExpression(arr) => {
                                if arr.elements.is_empty() {
                                    return Err(DrizzleError::unsupported("Empty .values([])"));
                                }
                                let mut parsed = Vec::with_capacity(arr.elements.len());
                                for el in &arr.elements {
                                    let Some(el_expr) = el.as_expression() else {
                                        return Err(DrizzleError::unsupported(
                                            "Spread in .values([...])",
                                        ));
                                    };
                                    let Expression::ObjectExpression(obj) = unwrap_parens(el_expr)
                                    else {
                                        return Err(DrizzleError::unsupported(
                                            "Dynamic element in .values([...])",
                                        ));
                                    };
                                    parsed.push(parse_insert_row_object(
                                        obj, &table, symbols, tables, shadowed, source,
                                    )?);
                                }
                                rows = Some(parsed);
                            }
                            _ => {
                                return Err(DrizzleError::unsupported(
                                    "Dynamic object in .values()",
                                ));
                            }
                        }
                    }
                    "onConflictDoNothing" => {
                        if !step.call.arguments.is_empty() {
                            return Err(DrizzleError::unsupported(
                                "onConflictDoNothing(config) falls back",
                            ));
                        }
                        on_conflict_do_nothing = true;
                    }
                    "ignore" => {
                        if !step.call.arguments.is_empty() {
                            return Err(DrizzleError::unsupported("ignore(args) falls back"));
                        }
                        ignore = true;
                    }
                    "returning" => {
                        if returning.is_some() {
                            return Err(DrizzleError::unsupported("Duplicate .returning() call"));
                        }
                        returning = Some(parse_returning_step(
                            step, &table, dialect, tables, shadowed,
                        )?);
                    }
                    other => {
                        return Err(DrizzleError::unsupported(format!(
                            "Unsupported insert chain method: .{other}()"
                        )));
                    }
                }
            }

            let Some(rows) = rows else {
                return Err(DrizzleError::unsupported("insert() missing .values()"));
            };
            Ok(DrizzleQueryIr::Insert {
                dialect,
                driver,
                table,
                rows,
                on_conflict_do_nothing,
                ignore,
                returning,
                terminal,
            })
        }

        "update" => {
            if first.call.arguments.len() != 1 {
                return Err(DrizzleError::unsupported(
                    "update() requires 1 table argument",
                ));
            }
            let arg0 = first.call.arguments[0]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread in update()"))?;
            let table = resolve_table_ident(arg0, tables, dialect, shadowed)?;

            let mut assignments: Option<Vec<UpdateAssignIr>> = None;
            let mut where_clause: Option<WhereExprIr> = None;
            let mut returning: Option<ProjectionIr> = None;

            for step in rest {
                match step.method {
                    "set" => {
                        if assignments.is_some() || step.call.arguments.len() != 1 {
                            return Err(DrizzleError::unsupported("Invalid .set() call"));
                        }
                        let arg = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in .set()"))?;
                        let Expression::ObjectExpression(obj) = unwrap_parens(arg) else {
                            return Err(DrizzleError::unsupported(
                                "Dynamic object in update().set()",
                            ));
                        };
                        let mut assigns = Vec::with_capacity(obj.properties.len());
                        for prop in &obj.properties {
                            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                                return Err(DrizzleError::unsupported(
                                    "Spread in update().set()",
                                ));
                            };
                            let Some(key) = get_property_key_name(&p.key) else {
                                return Err(DrizzleError::unsupported(
                                    "Computed key in update().set()",
                                ));
                            };
                            let Some(col) = table.column(&key).cloned() else {
                                return Err(DrizzleError::unsupported(format!(
                                    "Unknown column \"{key}\" on \"{}\"",
                                    table.sql_name
                                )));
                            };
                            let unwrapped = unwrap_parens(&p.value);
                            if let Expression::Identifier(id) = unwrapped
                                && id.name.as_str() == "undefined" {
                                    continue;
                                }
                            if matches!(unwrapped, Expression::UnaryExpression(u) if u.operator == UnaryOperator::Void && is_static_scalar_literal(&u.argument))
                            {
                                continue;
                            }
                            if let Some(unsafe_reason) =
                                contains_unsafe_sql_or_column(&p.value, symbols, tables, shadowed)
                            {
                                return Err(DrizzleError::unsupported(format!(
                                    "Dynamic SQL in update().set() for \"{key}\": {unsafe_reason}"
                                )));
                            }
                            // R11-10: In Drizzle, `update().set({ col: undefined })` omits the
                            // column from SET (preserving its existing DB value rather than wiping
                            // it to NULL). Fall back when a value expression might evaluate to
                            // `undefined` at runtime.
                            let guaranteed_defined = is_static_scalar_literal(unwrapped)
                                || matches!(
                                    unwrapped,
                                    Expression::ObjectExpression(_)
                                        | Expression::ArrayExpression(_)
                                        | Expression::TemplateLiteral(_)
                                        | Expression::NewExpression(_)
                                );
                            if !guaranteed_defined {
                                return Err(DrizzleError::unsupported(format!(
                                    "Possibly-undefined value in update().set() for \"{key}\""
                                )));
                            }
                            assigns.push(UpdateAssignIr {
                                col,
                                value_js: safe_expr_slice(&p.value, source),
                            });
                        }
                        if assigns.is_empty() {
                            return Err(DrizzleError::unsupported("Empty update().set({})"));
                        }
                        assignments = Some(assigns);
                    }
                    "where" => {
                        if where_clause.is_some() || step.call.arguments.len() != 1 {
                            return Err(DrizzleError::unsupported("Invalid .where() call"));
                        }
                        let arg0 = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in .where()"))?;
                        where_clause = Some(parse_where_expr(
                            arg0, dialect, symbols, tables, shadowed, source,
                        )?);
                    }
                    "returning" => {
                        if returning.is_some() {
                            return Err(DrizzleError::unsupported("Duplicate .returning() call"));
                        }
                        returning = Some(parse_returning_step(
                            step, &table, dialect, tables, shadowed,
                        )?);
                    }
                    other => {
                        return Err(DrizzleError::unsupported(format!(
                            "Unsupported update chain method: .{other}()"
                        )));
                    }
                }
            }

            let Some(assignments) = assignments else {
                return Err(DrizzleError::unsupported("update() missing .set()"));
            };
            Ok(DrizzleQueryIr::Update {
                dialect,
                driver,
                table,
                assignments,
                where_clause,
                returning,
                terminal,
            })
        }

        "delete" => {
            if first.call.arguments.len() != 1 {
                return Err(DrizzleError::unsupported(
                    "delete() requires 1 table argument",
                ));
            }
            let arg0 = first.call.arguments[0]
                .as_expression()
                .ok_or_else(|| DrizzleError::unsupported("Spread in delete()"))?;
            let table = resolve_table_ident(arg0, tables, dialect, shadowed)?;

            let mut where_clause: Option<WhereExprIr> = None;
            let mut returning: Option<ProjectionIr> = None;

            for step in rest {
                match step.method {
                    "where" => {
                        if where_clause.is_some() || step.call.arguments.len() != 1 {
                            return Err(DrizzleError::unsupported("Invalid .where() call"));
                        }
                        let arg0 = step.call.arguments[0]
                            .as_expression()
                            .ok_or_else(|| DrizzleError::unsupported("Spread in .where()"))?;
                        where_clause = Some(parse_where_expr(
                            arg0, dialect, symbols, tables, shadowed, source,
                        )?);
                    }
                    "returning" => {
                        if returning.is_some() {
                            return Err(DrizzleError::unsupported("Duplicate .returning() call"));
                        }
                        returning = Some(parse_returning_step(
                            step, &table, dialect, tables, shadowed,
                        )?);
                    }
                    other => {
                        return Err(DrizzleError::unsupported(format!(
                            "Unsupported delete chain method: .{other}()"
                        )));
                    }
                }
            }

            Ok(DrizzleQueryIr::Delete {
                dialect,
                driver,
                table,
                where_clause,
                returning,
                terminal,
            })
        }

        other => Err(DrizzleError::unsupported(format!(
            "Unsupported Drizzle root method: db.{other}()"
        ))),
    }
}

// Pass 4: Top-down Scope & Escape Analyzer

#[derive(Debug, Clone, Copy)]
enum ActiveDbEntry<'a> {
    Binding { name: &'a str, db_id: usize },
    Shadowed { name: &'a str },
}

struct ScopeAnalyzer<'a, 's> {
    source: &'a str,
    client_prefix: &'s str,
    symbols: &'s DrizzleSymbols,
    tables: &'s FxHashMap<String, TableSchemaIr>,
    table_decl_spans: &'s FxHashSet<Span>,
    shadowed: ScopeStack<'a>,
    active_dbs: Vec<ActiveDbEntry<'a>>,
    in_async_fn: bool,
    db_bindings: Vec<AnalyzedDbBinding>,
    recognized_db_decl_spans: FxHashMap<Span, usize>,
    queries: Vec<AnalyzedQuerySite>,
    diagnostics: Vec<Diagnostic>,
    has_uneliminated_drizzle_usage: bool,
}

impl<'a, 's> ScopeAnalyzer<'a, 's> {
    fn lookup_active_db(&self, name: &str) -> Option<usize> {
        for entry in self.active_dbs.iter().rev() {
            match *entry {
                ActiveDbEntry::Binding { name: n, db_id } if n == name => return Some(db_id),
                ActiveDbEntry::Shadowed { name: n } if n == name => return None,
                _ => {}
            }
        }
        None
    }

    fn push_shadow_names(&mut self, names: &[&'a str]) {
        for &n in names {
            self.shadowed.push(n);
            if self.lookup_active_db(n).is_some() {
                self.active_dbs.push(ActiveDbEntry::Shadowed { name: n });
            }
        }
    }

    fn try_register_db_decl(
        &mut self,
        vd: &VariableDeclaration<'a>,
        decl: &VariableDeclarator<'a>,
        stmt_span: Span,
        is_exported: bool,
        local_reassigned: &FxHashSet<String>,
    ) -> bool {
        if !matches!(
            vd.kind,
            VariableDeclarationKind::Const
                | VariableDeclarationKind::Var
                | VariableDeclarationKind::Let
        ) {
            return false;
        }
        let BindingPattern::BindingIdentifier(id) = &decl.id else {
            return false;
        };
        if vd.kind != VariableDeclarationKind::Const
            && local_reassigned.contains(id.name.as_str())
        {
            return false;
        }
        let Some(init) = &decl.init else {
            return false;
        };
        let Expression::CallExpression(call) = unwrap_parens(init) else {
            return false;
        };
        let Expression::Identifier(fn_id) = unwrap_parens(&call.callee) else {
            return false;
        };
        let fn_name = fn_id.name.as_str();
        if self.shadowed.is_shadowed(fn_name) {
            return false;
        }
        let Some(&(driver, dialect)) = self.symbols.drizzle_fns.get(fn_name) else {
            return false;
        };
        let Some((client_expr, is_shorthand_client)) = extract_drizzle_client_expr(call) else {
            self.has_uneliminated_drizzle_usage = true;
            let sp = call.span();
            self.diagnostics.push(Diagnostic::fallback(
                "drizzle",
                "drizzle.ctor.fallback",
                format!(
                    "Unsupported drizzle() constructor form for \"{}\"; falling back",
                    id.name.as_str()
                ),
                Some((sp.start as usize, sp.end as usize)),
            ));
            return false;
        };

        let db_id = self.db_bindings.len();
        let var_name = id.name.as_str();
        let client_span = client_expr.span();
        let decl_span = decl.span();
        self.db_bindings.push(AnalyzedDbBinding {
            id: db_id,
            var_name: var_name.to_string(),
            client_var_name: format!("{}_c{db_id}", self.client_prefix),
            driver,
            dialect,
            decl_stmt_start: stmt_span.start as usize,
            decl_stmt_end: stmt_span.end as usize,
            decl_start: decl_span.start as usize,
            decl_end: decl_span.end as usize,
            is_single_decl: vd.declarations.len() == 1,
            client_expr_start: client_span.start as usize,
            client_expr_end: client_span.end as usize,
            is_shorthand_client,
            is_exported,
            compiled_count: 0,
            escaped_or_fallback: is_exported,
        });
        self.active_dbs.push(ActiveDbEntry::Binding {
            name: var_name,
            db_id,
        });
        self.recognized_db_decl_spans.insert(decl_span, db_id);
        true
    }

    fn visit_statement_list(&mut self, stmts: &'a [Statement<'a>], is_top_level: bool) {
        let shadow_mark = self.shadowed.mark();
        let db_mark = self.active_dbs.len();
        let local_reassigned = collect_reassigned_in_stmts(stmts);

        // Pre-pass A: collect hoisted function/class names in non-top-level blocks so
        // `function drizzle() {}` shadows outer `drizzle` even before `const db = drizzle(x)`.
        if !is_top_level {
            for stmt in stmts {
                match stmt {
                    Statement::FunctionDeclaration(f) => {
                        if let Some(id) = &f.id {
                            self.push_shadow_names(&[id.name.as_str()]);
                        }
                    }
                    Statement::ClassDeclaration(c) => {
                        if let Some(id) = &c.id {
                            self.push_shadow_names(&[id.name.as_str()]);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Pre-pass B: register block-scoped `const db = drizzle(...)` bindings and non-db shadows.
        for (idx, stmt) in stmts.iter().enumerate() {
            if is_top_level && self.symbols.drizzle_stmt_indices.contains(&idx) {
                continue;
            }
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    for decl in &vd.declarations {
                        if is_top_level && self.table_decl_spans.contains(&decl.span()) {
                            continue;
                        }
                        if self.try_register_db_decl(vd, decl, stmt.span(), false, &local_reassigned) {
                            continue;
                        }
                        if !is_top_level {
                            let mut names = Vec::new();
                            collect_binding_names(&decl.id, &mut names);
                            self.push_shadow_names(&names);
                        }
                    }
                }
                Statement::ExportDeclaration(exp) => {
                    if let Declaration::VariableDeclaration(vd) = &exp.declaration {
                        for decl in &vd.declarations {
                            if is_top_level && self.table_decl_spans.contains(&decl.span()) {
                                continue;
                            }
                            if self.try_register_db_decl(vd, decl, stmt.span(), true, &local_reassigned) {
                                continue;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Main pass: analyze statements in order.
        for (idx, stmt) in stmts.iter().enumerate() {
            if is_top_level && self.symbols.drizzle_stmt_indices.contains(&idx) {
                continue;
            }
            self.visit_stmt(stmt);
        }

        self.active_dbs.truncate(db_mark);
        self.shadowed.pop_to(shadow_mark);
    }

    fn visit_stmt(&mut self, stmt: &'a Statement<'a>) {
        match stmt {
            Statement::BlockStatement(b) => self.visit_statement_list(&b.body, false),
            Statement::VariableDeclaration(vd) => {
                for decl in &vd.declarations {
                    self.visit_declarator(decl);
                }
            }
            Statement::ExpressionStatement(es) => {
                self.visit_expr(&es.expression, false);
            }
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument {
                    self.visit_expr(arg, self.in_async_fn);
                }
            }
            Statement::IfStatement(s) => {
                self.visit_expr(&s.test, false);
                self.visit_stmt(&s.consequent);
                if let Some(alt) = &s.alternate {
                    self.visit_stmt(alt);
                }
            }
            Statement::WhileStatement(s) => {
                self.visit_expr(&s.test, false);
                self.visit_stmt(&s.body);
            }
            Statement::DoWhileStatement(s) => {
                self.visit_stmt(&s.body);
                self.visit_expr(&s.test, false);
            }
            Statement::ForStatement(s) => {
                let sm = self.shadowed.mark();
                let dm = self.active_dbs.len();
                if let Some(init) = &s.init {
                    match init {
                        oxc_ast::ast::ForStatementInit::VariableDeclaration(vd) => {
                            let mut names = Vec::new();
                            for d in &vd.declarations {
                                collect_binding_names(&d.id, &mut names);
                            }
                            self.push_shadow_names(&names);
                            for d in &vd.declarations {
                                self.visit_declarator(d);
                            }
                        }
                        _ => {
                            if let Some(e) = init.as_expression() {
                                self.visit_expr(e, false);
                            }
                        }
                    }
                }
                if let Some(test) = &s.test {
                    self.visit_expr(test, false);
                }
                if let Some(update) = &s.update {
                    self.visit_expr(update, false);
                }
                self.visit_stmt(&s.body);
                self.active_dbs.truncate(dm);
                self.shadowed.pop_to(sm);
            }
            Statement::ForInStatement(s) => {
                let sm = self.shadowed.mark();
                let dm = self.active_dbs.len();
                if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &s.left {
                    let mut names = Vec::new();
                    for d in &vd.declarations {
                        collect_binding_names(&d.id, &mut names);
                    }
                    self.push_shadow_names(&names);
                }
                self.visit_expr(&s.right, false);
                self.visit_stmt(&s.body);
                self.active_dbs.truncate(dm);
                self.shadowed.pop_to(sm);
            }
            Statement::ForOfStatement(s) => {
                let sm = self.shadowed.mark();
                let dm = self.active_dbs.len();
                if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &s.left {
                    let mut names = Vec::new();
                    for d in &vd.declarations {
                        collect_binding_names(&d.id, &mut names);
                    }
                    self.push_shadow_names(&names);
                }
                self.visit_expr(&s.right, false);
                self.visit_stmt(&s.body);
                self.active_dbs.truncate(dm);
                self.shadowed.pop_to(sm);
            }
            Statement::SwitchStatement(s) => {
                self.visit_expr(&s.discriminant, false);
                for case in &s.cases {
                    if let Some(test) = &case.test {
                        self.visit_expr(test, false);
                    }
                    self.visit_statement_list(&case.consequent, false);
                }
            }
            Statement::TryStatement(s) => {
                self.visit_statement_list(&s.block.body, false);
                if let Some(handler) = &s.handler {
                    let sm = self.shadowed.mark();
                    let dm = self.active_dbs.len();
                    if let Some(param) = &handler.param {
                        let mut names = Vec::new();
                        collect_binding_names(&param.pattern, &mut names);
                        self.push_shadow_names(&names);
                    }
                    self.visit_statement_list(&handler.body.body, false);
                    self.active_dbs.truncate(dm);
                    self.shadowed.pop_to(sm);
                }
                if let Some(fin) = &s.finalizer {
                    self.visit_statement_list(&fin.body, false);
                }
            }
            Statement::ThrowStatement(s) => self.visit_expr(&s.argument, false),
            Statement::LabeledStatement(s) => self.visit_stmt(&s.body),
            Statement::WithStatement(s) => {
                self.visit_expr(&s.object, false);
                self.visit_stmt(&s.body);
            }
            Statement::FunctionDeclaration(f) => self.visit_fn(f),
            Statement::ClassDeclaration(c) => self.visit_class_exprs(c),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        self.visit_declarator(d);
                    }
                }
                Declaration::FunctionDeclaration(f) => self.visit_fn(f),
                Declaration::ClassDeclaration(c) => self.visit_class_exprs(c),
                _ => {}
            },
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    let Some(local) = (match &spec.local {
                        ModuleExportName::IdentifierName(id) => Some(id.name.as_str()),
                        ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
                        ModuleExportName::StringLiteral(sl) => sl.value.as_str(),
                    }) else {
                        continue;
                    };
                    if let Some(db_id) = self.lookup_active_db(local) {
                        self.db_bindings[db_id].escaped_or_fallback = true;
                        self.diagnostics.push(Diagnostic::fallback(
                            "drizzle",
                            "drizzle.db.escape",
                            format!("Exported db binding \"{local}\" cannot be eliminated"),
                            Some((exp.span.start as usize, exp.span.end as usize)),
                        ));
                    }
                    if self.tables.contains_key(local) {
                        self.has_uneliminated_drizzle_usage = true;
                    }
                }
            }
            Statement::ExportDefaultDeclaration(exp) => match &exp.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => self.visit_fn(f),
                ExportDefaultDeclarationKind::ClassDeclaration(c) => self.visit_class_exprs(c),
                other => {
                    if let Some(expr) = other.as_expression() {
                        self.visit_expr(expr, false);
                    }
                }
            },
            _ => {}
        }
    }

    fn visit_declarator(&mut self, decl: &'a VariableDeclarator<'a>) {
        if self.table_decl_spans.contains(&decl.span()) {
            return;
        }
        if let Some(&db_id) = self.recognized_db_decl_spans.get(&decl.span()) {
            // Only scan client_expr inside `drizzle(clientExpr)` for other escapes
            if let Some(init) = &decl.init
                && let Expression::CallExpression(call) = unwrap_parens(init)
                    && let Some((client_expr, _)) = extract_drizzle_client_expr(call) {
                        let _ = db_id;
                        self.visit_expr(client_expr, false);
                    }
            return;
        }
        if let Some(init) = &decl.init {
            self.visit_expr(init, false);
        }
    }

    fn visit_fn(&mut self, func: &'a Function<'a>) {
        let sm = self.shadowed.mark();
        let dm = self.active_dbs.len();
        let prev_async = self.in_async_fn;
        self.in_async_fn = func.r#async;

        let mut names = Vec::new();
        if let Some(id) = &func.id {
            names.push(id.name.as_str());
        }
        for p in &func.params.items {
            collect_binding_names(&p.pattern, &mut names);
        }
        if let Some(rest) = &func.params.rest {
            collect_binding_names(&rest.rest.argument, &mut names);
        }
        self.push_shadow_names(&names);

        // Visit default parameter initializers
        for p in &func.params.items {
            if let BindingPattern::AssignmentPattern(assign) = &p.pattern {
                self.visit_expr(&assign.right, false);
            }
        }
        if let Some(body) = &func.body {
            self.visit_statement_list(&body.statements, false);
        }

        self.in_async_fn = prev_async;
        self.active_dbs.truncate(dm);
        self.shadowed.pop_to(sm);
    }

    fn visit_arrow(&mut self, arrow: &'a oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let sm = self.shadowed.mark();
        let dm = self.active_dbs.len();
        let prev_async = self.in_async_fn;
        self.in_async_fn = arrow.r#async;

        let mut names = Vec::new();
        for p in &arrow.params.items {
            collect_binding_names(&p.pattern, &mut names);
        }
        if let Some(rest) = &arrow.params.rest {
            collect_binding_names(&rest.rest.argument, &mut names);
        }
        self.push_shadow_names(&names);

        for p in &arrow.params.items {
            if let BindingPattern::AssignmentPattern(assign) = &p.pattern {
                self.visit_expr(&assign.right, false);
            }
        }

        match &arrow.body {
            ArrowFunctionBody::FunctionBody(fb) => {
                self.visit_statement_list(&fb.statements, false);
            }
            other => {
                if let Some(expr) = other.as_expression() {
                    self.visit_expr(expr, arrow.r#async);
                }
            }
        }

        self.in_async_fn = prev_async;
        self.active_dbs.truncate(dm);
        self.shadowed.pop_to(sm);
    }

    fn visit_class_exprs(&mut self, class: &'a Class<'a>) {
        if let Some(h) = &class.heritage {
            self.visit_expr(&h.expression, false);
        }
        for el in &class.body.body {
            match el {
                ClassElement::MethodDefinition(m) => {
                    if m.key.is_expression()
                        && let Some(k) = m.key.as_expression() {
                            self.visit_expr(k, false);
                        }
                    self.visit_fn(&m.value);
                }
                ClassElement::PropertyDefinition(p) => {
                    if p.key.is_expression()
                        && let Some(k) = p.key.as_expression() {
                            self.visit_expr(k, false);
                        }
                    if let Some(v) = &p.value {
                        self.visit_expr(v, false);
                    }
                }
                ClassElement::StaticBlock(sb) => self.visit_statement_list(&sb.body, false),
                _ => {}
            }
        }
    }

    fn visit_expr(&mut self, expr: &'a Expression<'a>, is_awaited_or_async_return: bool) {
        match expr {
            Expression::ParenthesizedExpression(p) => {
                self.visit_expr(&p.expression, is_awaited_or_async_return);
            }
            Expression::TSAsExpression(a) => {
                self.visit_expr(&a.expression, is_awaited_or_async_return);
            }
            Expression::TSSatisfiesExpression(s) => {
                self.visit_expr(&s.expression, is_awaited_or_async_return);
            }
            Expression::TSNonNullExpression(n) => {
                self.visit_expr(&n.expression, is_awaited_or_async_return);
            }
            Expression::AwaitExpression(aw) => {
                self.visit_expr(&aw.argument, true);
            }
            Expression::CallExpression(call) => {
                // Check if this is the outermost CallExpression of a `db.<method>(...)...` chain!
                if let Some((root_name, steps)) = try_extract_chain(call)
                    && let Some(db_id) = self.lookup_active_db(root_name) {
                        let driver = self.db_bindings[db_id].driver;
                        let dialect = self.db_bindings[db_id].dialect;
                        let sp = call.span();
                        match parse_query_chain(
                            driver,
                            dialect,
                            &steps,
                            is_awaited_or_async_return,
                            self.symbols,
                            self.tables,
                            &self.shadowed,
                            self.source,
                        ) {
                            Ok(ir) => {
                                let site_label = format!(
                                    "drizzle:{}:{}:{}",
                                    driver.as_str(),
                                    ir.kind_str(),
                                    ir.primary_table_sql_name()
                                );
                                self.db_bindings[db_id].compiled_count += 1;
                                self.diagnostics.push(Diagnostic::compiled(
                                    "drizzle",
                                    "drizzle.query.compiled",
                                    format!("Compiled {site_label}"),
                                    Some((sp.start as usize, sp.end as usize)),
                                ));
                                self.queries.push(AnalyzedQuerySite {
                                    db_id,
                                    replace_start: sp.start as usize,
                                    replace_end: sp.end as usize,
                                    ir,
                                    site_label,
                                });
                                // Scan step parameter arguments for nested db escapes (skip table/column refs in query structure)
                                for step in &steps {
                                    if matches!(
                                        step.method,
                                        "where" | "limit" | "offset" | "values" | "set"
                                    ) {
                                        for arg in &step.call.arguments {
                                            if let Some(e) = arg.as_expression() {
                                                // Only check for active db escapes inside param args
                                                self.scan_db_escapes_only(e);
                                            }
                                        }
                                    }
                                }
                                return;
                            }
                            Err(err) => {
                                self.db_bindings[db_id].escaped_or_fallback = true;
                                let first_method = steps.first().map_or("?", |s| s.method);
                                self.diagnostics.push(Diagnostic::fallback(
                                    "drizzle",
                                    "drizzle.query.fallback",
                                    format!(
                                        "drizzle:{root_name}.{first_method}: {err}"
                                    ),
                                    Some((sp.start as usize, sp.end as usize)),
                                ));
                                // Visit arguments of the fallen-back chain in case another db is used inside them
                                for step in &steps {
                                    for arg in &step.call.arguments {
                                        if let Some(e) = arg.as_expression() {
                                            self.visit_expr(e, false);
                                        }
                                    }
                                }
                                return;
                            }
                        }
                    }

                // Check for uncompiled `drizzle(...)` or `sqliteTable(...)` calls
                if let Expression::Identifier(callee_id) = unwrap_parens(&call.callee) {
                    let cname = callee_id.name.as_str();
                    if !self.shadowed.is_shadowed(cname)
                        && (self.symbols.drizzle_fns.contains_key(cname)
                            || self.symbols.table_fns.contains_key(cname))
                    {
                        self.has_uneliminated_drizzle_usage = true;
                    }
                }

                self.visit_expr(&call.callee, false);
                for arg in &call.arguments {
                    match arg {
                        Argument::SpreadElement(sp) => self.visit_expr(&sp.argument, false),
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.visit_expr(e, false);
                            }
                        }
                    }
                }
            }
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                if let Some(db_id) = self.lookup_active_db(name) {
                    self.db_bindings[db_id].escaped_or_fallback = true;
                    self.diagnostics.push(Diagnostic::fallback(
                        "drizzle",
                        "drizzle.db.escape",
                        format!(
                            "drizzle:{name}: db instance escapes as a value or non-chain reference"
                        ),
                        Some((id.span.start as usize, id.span.end as usize)),
                    ));
                } else if !self.shadowed.is_shadowed(name)
                    && (self.tables.contains_key(name)
                        || self.symbols.drizzle_fns.contains_key(name)
                        || self.symbols.table_fns.contains_key(name)
                        || self.symbols.sql_tag_names.contains(name))
                    {
                        self.has_uneliminated_drizzle_usage = true;
                    }
            }
            Expression::FunctionExpression(f) => self.visit_fn(f),
            Expression::ArrowFunctionExpression(a) => self.visit_arrow(a),
            Expression::ClassExpression(c) => self.visit_class_exprs(c),
            Expression::StaticMemberExpression(me) => self.visit_expr(&me.object, false),
            Expression::ComputedMemberExpression(me) => {
                self.visit_expr(&me.object, false);
                self.visit_expr(&me.expression, false);
            }
            Expression::PrivateFieldExpression(pf) => self.visit_expr(&pf.object, false),
            Expression::ChainExpression(ch) => match &ch.expression {
                oxc_ast::ast::ChainElement::CallExpression(c) => {
                    self.visit_expr(&c.callee, false);
                    for arg in &c.arguments {
                        if let Some(e) = arg.as_expression() {
                            self.visit_expr(e, false);
                        }
                    }
                }
                oxc_ast::ast::ChainElement::StaticMemberExpression(me) => {
                    self.visit_expr(&me.object, false);
                }
                oxc_ast::ast::ChainElement::ComputedMemberExpression(me) => {
                    self.visit_expr(&me.object, false);
                    self.visit_expr(&me.expression, false);
                }
                oxc_ast::ast::ChainElement::PrivateFieldExpression(pf) => {
                    self.visit_expr(&pf.object, false);
                }
                oxc_ast::ast::ChainElement::TSNonNullExpression(n) => {
                    self.visit_expr(&n.expression, false);
                }
            },
            Expression::ObjectExpression(obj) => {
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            if p.key.is_expression()
                                && let Some(k) = p.key.as_expression() {
                                    self.visit_expr(k, false);
                                }
                            self.visit_expr(&p.value, false);
                        }
                        ObjectPropertyKind::MethodProperty(m) => {
                            if m.key.is_expression()
                                && let Some(k) = m.key.as_expression() {
                                    self.visit_expr(k, false);
                                }
                            self.visit_fn(&m.value);
                        }
                        ObjectPropertyKind::SpreadProperty(sp) => {
                            self.visit_expr(&sp.argument, false);
                        }
                    }
                }
            }
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    match el {
                        oxc_ast::ast::ArrayExpressionElement::SpreadElement(sp) => {
                            self.visit_expr(&sp.argument, false);
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.visit_expr(e, false);
                            }
                        }
                    }
                }
            }
            Expression::BinaryExpression(b) => {
                self.visit_expr(&b.left, false);
                self.visit_expr(&b.right, false);
            }
            Expression::LogicalExpression(l) => {
                self.visit_expr(&l.left, false);
                self.visit_expr(&l.right, false);
            }
            Expression::ConditionalExpression(c) => {
                self.visit_expr(&c.test, false);
                self.visit_expr(&c.consequent, false);
                self.visit_expr(&c.alternate, false);
            }
            Expression::AssignmentExpression(a) => {
                if let oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(me) = &a.left {
                    self.visit_expr(&me.object, false);
                    self.visit_expr(&me.expression, false);
                } else if let oxc_ast::ast::AssignmentTarget::StaticMemberExpression(me) = &a.left {
                    self.visit_expr(&me.object, false);
                }
                self.visit_expr(&a.right, false);
            }
            Expression::SequenceExpression(seq) => {
                for e in &seq.expressions {
                    self.visit_expr(e, false);
                }
            }
            Expression::UnaryExpression(u) => self.visit_expr(&u.argument, false),
            Expression::NewExpression(ne) => {
                self.visit_expr(&ne.callee, false);
                for arg in &ne.arguments {
                    match arg {
                        Argument::SpreadElement(sp) => self.visit_expr(&sp.argument, false),
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.visit_expr(e, false);
                            }
                        }
                    }
                }
            }
            Expression::TemplateLiteral(t) => {
                for e in &t.expressions {
                    self.visit_expr(e, false);
                }
            }
            Expression::TaggedTemplateExpression(tt) => {
                self.visit_expr(&tt.tag, false);
                for e in &tt.quasi.expressions {
                    self.visit_expr(e, false);
                }
            }
            Expression::YieldExpression(y) => {
                if let Some(arg) = &y.argument {
                    self.visit_expr(arg, false);
                }
            }
            _ => {}
        }
    }

    fn scan_db_escapes_only(&mut self, expr: &'a Expression<'a>) {
        struct DbEscapeFinder<'a, 's, 'm> {
            analyzer: &'m mut ScopeAnalyzer<'a, 's>,
        }
        impl<'a, 's, 'm> Visit<'a> for DbEscapeFinder<'a, 's, 'm> {
            fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
                let name = it.name.as_str();
                if let Some(db_id) = self.analyzer.lookup_active_db(name) {
                    self.analyzer.db_bindings[db_id].escaped_or_fallback = true;
                }
            }
            fn visit_function(&mut self, func: &Function<'a>, _flags: ScopeFlags) {
                walk::walk_function(self, func, _flags);
            }
            fn visit_arrow_function_expression(
                &mut self,
                arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
            ) {
                walk::walk_arrow_function_expression(self, arrow);
            }
        }
        let mut finder = DbEscapeFinder { analyzer: self };
        finder.visit_expression(expr);
    }
}

/// Analyze a parsed Oxc `Program` for Drizzle ORM tables, db bindings, and statically compilable queries.
pub fn analyze_drizzle_program(
    ctx: &AdapterContext<'_>,
    client_prefix: &str,
) -> DrizzleAnalysisResult {
    let symbols = discover_drizzle_symbols(ctx);
    if symbols.is_empty() {
        return DrizzleAnalysisResult {
            symbols,
            tables: FxHashMap::default(),
            db_bindings: Vec::new(),
            queries: Vec::new(),
            diagnostics: Vec::new(),
            has_uneliminated_drizzle_usage: false,
        };
    }

    let reassigned = collect_reassigned_names(ctx.program);
    let (tables, table_decl_spans) =
        collect_tables(ctx.program, ctx.source, &symbols, &reassigned);
    let any_exported_table = tables.values().any(|t| t.is_exported);

    let (db_bindings, queries, diagnostics, has_uneliminated_drizzle_usage) = {
        let mut analyzer = ScopeAnalyzer {
            source: ctx.source,
            client_prefix,
            symbols: &symbols,
            tables: &tables,
            table_decl_spans: &table_decl_spans,
            shadowed: ScopeStack::new(),
            active_dbs: Vec::new(),
            in_async_fn: false,
            db_bindings: Vec::new(),
            recognized_db_decl_spans: FxHashMap::default(),
            queries: Vec::new(),
            diagnostics: Vec::new(),
            has_uneliminated_drizzle_usage: any_exported_table,
        };

        analyzer.visit_statement_list(&ctx.program.body, true);
        (
            analyzer.db_bindings,
            analyzer.queries,
            analyzer.diagnostics,
            analyzer.has_uneliminated_drizzle_usage,
        )
    };

    DrizzleAnalysisResult {
        symbols,
        tables,
        db_bindings,
        queries,
        diagnostics,
        has_uneliminated_drizzle_usage,
    }
}
