//! Comprehensive unit & integration tests for `alloyc-adapter-drizzle`.

use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind};
use alloyc_adapter_drizzle::codegen::{
    emit_drizzle_query, emit_runtime_prelude, DrizzleRuntimeRefs, RuntimeOp,
};
use alloyc_adapter_drizzle::ir::{
    build_full_table_projection, compile_query_to_sql, quote_ident, BinaryOp, ColumnCodec,
    ColumnRefIr, ColumnSchemaIr, DrizzleDialect, DrizzleDriver, DrizzleQueryIr, InsertRowIr,
    InsertValueIr, JoinIr, JoinKind, LogicOp, OrderByItemIr, OrderDirection, ParamExprIr,
    ProjectionIr, ProjectionNodeIr, TableSchemaIr, TerminalKind, UpdateAssignIr, WhereExprIr,
    WhereRightIr,
};
use alloyc_adapter_drizzle::DrizzleAdapter;
use alloyc_air::target::GENERIC_ES_ANY;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustc_hash::FxHashMap;

fn make_col(js_name: &str, sql_name: &str, codec: ColumnCodec) -> ColumnSchemaIr {
    ColumnSchemaIr {
        js_name: js_name.to_string(),
        sql_name: sql_name.to_string(),
        codec,
        not_null: false,
        primary_key: false,
        has_static_default: false,
        static_default_js: None,
        has_dynamic_default: false,
        has_on_update: false,
    }
}

fn make_table(var_name: &str, sql_name: &str, dialect: DrizzleDialect, columns: Vec<ColumnSchemaIr>) -> TableSchemaIr {
    let mut column_by_js_name = FxHashMap::default();
    for (i, c) in columns.iter().enumerate() {
        column_by_js_name.insert(c.js_name.clone(), i);
    }
    TableSchemaIr {
        var_name: var_name.to_string(),
        sql_name: sql_name.to_string(),
        dialect,
        columns,
        column_by_js_name,
        is_exported: false,
    }
}

fn run_adapter_only(source: &str) -> alloyc_adapter::AdapterResult {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse errors: {:?}", parsed.diagnostics);
    let ctx = AdapterContext {
        source,
        program: &parsed.program,
        provenance: None,
        target: &GENERIC_ES_ANY,
    };
    DrizzleAdapter.transform(&ctx)
}

fn run_full_pipeline(source: &str, minify: bool) -> alloyc_opt::CompileResult {
    let adapter = DrizzleAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&adapter];
    compile_bundle(
        source,
        &adapters,
        &CompileOptions {
            file_path: "bundle.mjs",
            source_map_json: None,
            target: GENERIC_ES_ANY,
            enable_adapters: true,
            enable_const_fold: true,
            minify,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed")
}

#[test]
fn quote_ident_escapes_by_dialect() {
    assert_eq!(quote_ident("users", DrizzleDialect::Sqlite), "\"users\"");
    assert_eq!(quote_ident("a\"b", DrizzleDialect::Pg), "\"a\"\"b\"");
    assert_eq!(quote_ident("items", DrizzleDialect::Mysql), "`items`");
    assert_eq!(quote_ident("a`b", DrizzleDialect::Mysql), "`a``b`");
}

#[test]
fn ir_select_all_operators_and_dialects() {
    let users = make_table(
        "users",
        "users",
        DrizzleDialect::Pg,
        vec![
            make_col("id", "id", ColumnCodec::Identity),
            make_col("email", "email", ColumnCodec::Identity),
            make_col("age", "age", ColumnCodec::Identity),
            make_col("active", "active", ColumnCodec::Identity),
        ],
    );
    let col_ref = |name: &str| ColumnRefIr {
        table_sql_name: users.sql_name.clone(),
        table_var_name: users.var_name.clone(),
        col: users.column(name).unwrap().clone(),
    };

    let q = DrizzleQueryIr::Select {
        dialect: DrizzleDialect::Pg,
        driver: DrizzleDriver::PostgresJs,
        distinct: true,
        from: users.clone(),
        joins: vec![],
        projection: build_full_table_projection(&users, false),
        where_clause: Some(WhereExprIr::Logic {
            op: LogicOp::And,
            items: vec![
                WhereExprIr::Binary {
                    op: BinaryOp::Ilike,
                    left: col_ref("email"),
                    right: WhereRightIr::Param(ParamExprIr {
                        expr_js: "\"%@cf.dev\"".to_string(),
                        codec: ColumnCodec::Identity,
                        undef_fallback_js: None,
                    }),
                },
                WhereExprIr::InArray {
                    negated: false,
                    col: col_ref("id"),
                    items: vec![
                        ParamExprIr {
                            expr_js: "1".to_string(),
                            codec: ColumnCodec::Identity,
                            undef_fallback_js: None,
                        },
                        ParamExprIr {
                            expr_js: "2".to_string(),
                            codec: ColumnCodec::Identity,
                            undef_fallback_js: None,
                        },
                    ],
                },
                WhereExprIr::Between {
                    negated: false,
                    col: col_ref("age"),
                    low: ParamExprIr {
                        expr_js: "18".to_string(),
                        codec: ColumnCodec::Identity,
                        undef_fallback_js: None,
                    },
                    high: ParamExprIr {
                        expr_js: "65".to_string(),
                        codec: ColumnCodec::Identity,
                        undef_fallback_js: None,
                    },
                },
                WhereExprIr::NullCheck {
                    is_not_null: true,
                    col: col_ref("active"),
                },
                WhereExprIr::InArray {
                    negated: true,
                    col: col_ref("id"),
                    items: vec![],
                },
            ],
        }),
        order_by: vec![
            OrderByItemIr {
                col: col_ref("age"),
                direction: OrderDirection::Desc,
            },
            OrderByItemIr {
                col: col_ref("id"),
                direction: OrderDirection::Asc,
            },
        ],
        limit: Some(ParamExprIr {
            expr_js: "10".to_string(),
            codec: ColumnCodec::Identity,
            undef_fallback_js: None,
        }),
        offset: Some(ParamExprIr {
            expr_js: "0".to_string(),
            codec: ColumnCodec::Identity,
            undef_fallback_js: None,
        }),
        terminal: TerminalKind::ToSql,
    };

    let compiled = compile_query_to_sql(&q).unwrap();
    assert_eq!(
        compiled.sql,
        "select distinct \"id\", \"email\", \"age\", \"active\" from \"users\" where (\"users\".\"email\" ilike $1 and \"users\".\"id\" in ($2, $3) and \"users\".\"age\" between $4 and $5 and \"users\".\"active\" is not null and true) order by \"users\".\"age\" desc, \"users\".\"id\" asc limit $6"
    );
    assert_eq!(compiled.params.len(), 6);
}

#[test]
fn ir_insert_defaults_sqlite_vs_pg_vs_mysql_and_dynamic_fallback() {
    let mut role_col = make_col("role", "role", ColumnCodec::Identity);
    role_col.has_static_default = true;
    role_col.static_default_js = Some("\"member\"".to_string());

    let sqlite_tbl = make_table(
        "users",
        "users",
        DrizzleDialect::Sqlite,
        vec![
            make_col("id", "id", ColumnCodec::Identity),
            make_col("email", "email", ColumnCodec::Identity),
            role_col.clone(),
        ],
    );

    let mut row_vals = FxHashMap::default();
    row_vals.insert(
        "email".to_string(),
        InsertValueIr {
            expr_js: "userEmail".to_string(),
            is_literal: false,
        },
    );

    let sqlite_ins = DrizzleQueryIr::Insert {
        dialect: DrizzleDialect::Sqlite,
        driver: DrizzleDriver::D1,
        table: sqlite_tbl,
        rows: vec![InsertRowIr {
            values_by_js_name: row_vals.clone(),
        }],
        on_conflict_do_nothing: true,
        ignore: false,
        returning: None,
        terminal: TerminalKind::Run,
    };
    let c_sq = compile_query_to_sql(&sqlite_ins).unwrap();
    assert_eq!(
        c_sq.sql,
        "insert into \"users\" (\"id\", \"email\", \"role\") values (null, ?, ?) on conflict do nothing"
    );
    assert_eq!(c_sq.params.len(), 2);
    assert_eq!(c_sq.params[0].undef_fallback_js.as_deref(), Some("null"));
    assert_eq!(c_sq.params[1].expr_js, "\"member\"");

    // Postgres emits `default` for omitted columns
    let pg_tbl = make_table(
        "users",
        "users",
        DrizzleDialect::Pg,
        vec![
            make_col("id", "id", ColumnCodec::Identity),
            make_col("email", "email", ColumnCodec::Identity),
            role_col.clone(),
        ],
    );
    let pg_ins = DrizzleQueryIr::Insert {
        dialect: DrizzleDialect::Pg,
        driver: DrizzleDriver::PostgresJs,
        table: pg_tbl,
        rows: vec![InsertRowIr {
            values_by_js_name: row_vals.clone(),
        }],
        on_conflict_do_nothing: false,
        ignore: false,
        returning: None,
        terminal: TerminalKind::Await,
    };
    let c_pg = compile_query_to_sql(&pg_ins).unwrap();
    assert_eq!(
        c_pg.sql,
        "insert into \"users\" (\"id\", \"email\", \"role\") values (default, $1, default)"
    );

    // MySQL uses backticks, `?`, `insert ignore into`, and `default`
    let mysql_tbl = make_table(
        "users",
        "users",
        DrizzleDialect::Mysql,
        vec![
            make_col("id", "id", ColumnCodec::Identity),
            make_col("email", "email", ColumnCodec::Identity),
            role_col,
        ],
    );
    let mysql_ins = DrizzleQueryIr::Insert {
        dialect: DrizzleDialect::Mysql,
        driver: DrizzleDriver::Mysql2,
        table: mysql_tbl,
        rows: vec![InsertRowIr {
            values_by_js_name: row_vals.clone(),
        }],
        on_conflict_do_nothing: false,
        ignore: true,
        returning: None,
        terminal: TerminalKind::Await,
    };
    let c_my = compile_query_to_sql(&mysql_ins).unwrap();
    assert_eq!(
        c_my.sql,
        "insert ignore into `users` (`id`, `email`, `role`) values (default, ?, default)"
    );

    // Dynamic default on omitted column MUST fall back (Err)
    let mut dyn_col = make_col("createdAt", "created_at", ColumnCodec::Identity);
    dyn_col.has_dynamic_default = true;
    let dyn_tbl = make_table(
        "items",
        "items",
        DrizzleDialect::Sqlite,
        vec![
            make_col("email", "email", ColumnCodec::Identity),
            dyn_col,
        ],
    );
    let dyn_ins = DrizzleQueryIr::Insert {
        dialect: DrizzleDialect::Sqlite,
        driver: DrizzleDriver::BunSqlite,
        table: dyn_tbl,
        rows: vec![InsertRowIr {
            values_by_js_name: row_vals,
        }],
        on_conflict_do_nothing: false,
        ignore: false,
        returning: None,
        terminal: TerminalKind::Run,
    };
    assert!(compile_query_to_sql(&dyn_ins).is_err());
}

#[test]
fn ir_update_on_update_hook_falls_back_when_omitted() {
    let mut upd_col = make_col("updatedAt", "updated_at", ColumnCodec::Identity);
    upd_col.has_on_update = true;
    let tbl = make_table(
        "items",
        "items",
        DrizzleDialect::Sqlite,
        vec![
            make_col("id", "id", ColumnCodec::Identity),
            make_col("name", "name", ColumnCodec::Identity),
            upd_col,
        ],
    );
    let q = DrizzleQueryIr::Update {
        dialect: DrizzleDialect::Sqlite,
        driver: DrizzleDriver::BunSqlite,
        table: tbl.clone(),
        assignments: vec![UpdateAssignIr {
            col: tbl.column("name").unwrap().clone(),
            value_js: "\"v2\"".to_string(),
        }],
        where_clause: None,
        returning: None,
        terminal: TerminalKind::Run,
    };
    let err = compile_query_to_sql(&q).unwrap_err();
    assert!(err.to_string().contains("$onUpdate"));
}

#[test]
fn codegen_outer_join_null_collapse_and_proto_safety() {
    let users = make_table(
        "users",
        "users",
        DrizzleDialect::Sqlite,
        vec![make_col("id", "id", ColumnCodec::Identity)],
    );
    let posts = make_table(
        "posts",
        "posts",
        DrizzleDialect::Sqlite,
        vec![
            make_col("id", "id", ColumnCodec::Identity),
            make_col("title", "title", ColumnCodec::Identity),
        ],
    );
    let u_id = ColumnRefIr {
        table_sql_name: "users".to_string(),
        table_var_name: "users".to_string(),
        col: users.columns[0].clone(),
    };
    let p_id = ColumnRefIr {
        table_sql_name: "posts".to_string(),
        table_var_name: "posts".to_string(),
        col: posts.columns[0].clone(),
    };
    let p_title = ColumnRefIr {
        table_sql_name: "posts".to_string(),
        table_var_name: "posts".to_string(),
        col: posts.columns[1].clone(),
    };

    let proj = ProjectionIr {
        flat_columns: vec![u_id.clone(), p_id.clone(), p_title.clone()],
        tree: vec![
            ProjectionNodeIr::Column {
                out_key: "__proto__".to_string(),
                col_ref: u_id.clone(),
                flat_index: 0,
            },
            ProjectionNodeIr::Nested {
                out_key: "post".to_string(),
                fields: vec![
                    ProjectionNodeIr::Column {
                        out_key: "id".to_string(),
                        col_ref: p_id.clone(),
                        flat_index: 1,
                    },
                    ProjectionNodeIr::Column {
                        out_key: "title".to_string(),
                        col_ref: p_title,
                        flat_index: 2,
                    },
                ],
                nullable_group: true,
            },
        ],
        is_table_qualified: true,
    };

    let q = DrizzleQueryIr::Select {
        dialect: DrizzleDialect::Sqlite,
        driver: DrizzleDriver::BunSqlite,
        distinct: false,
        from: users,
        joins: vec![JoinIr {
            kind: JoinKind::Left,
            table: posts,
            on: WhereExprIr::Binary {
                op: BinaryOp::Eq,
                left: u_id,
                right: WhereRightIr::Col(p_id),
            },
        }],
        projection: proj,
        where_clause: None,
        order_by: vec![],
        limit: None,
        offset: None,
        terminal: TerminalKind::All,
    };

    let refs = DrizzleRuntimeRefs::with_prefix("__ak_dr");
    let emitted = emit_drizzle_query(&q, "__ak_dr_c0", &refs).unwrap();
    assert!(emitted.code.contains("[\"__proto__\"]: r[0]"));
    assert!(emitted
        .code
        .contains("post: (r[1] === null && r[2] === null ? null : { id: r[1], title: r[2] })"));
    assert!(emitted.used_runtime.contains(&RuntimeOp::BunAll));
    let prelude = emit_runtime_prelude(&refs, &emitted.used_runtime);
    assert!(prelude.contains("new WeakMap()"));
    assert!(prelude.contains("__ak_dr_ba"));
    assert!(!prelude.contains("__ak_dr_da"));
}

#[test]
fn codegen_pg_and_mysql_duplicate_sql_col_fallback() {
    let users = make_table(
        "users",
        "users",
        DrizzleDialect::Pg,
        vec![make_col("id", "id", ColumnCodec::Identity)],
    );
    let posts = make_table(
        "posts",
        "posts",
        DrizzleDialect::Pg,
        vec![make_col("id", "id", ColumnCodec::Identity)],
    );
    let u_id = ColumnRefIr {
        table_sql_name: "users".to_string(),
        table_var_name: "users".to_string(),
        col: users.columns[0].clone(),
    };
    let p_id = ColumnRefIr {
        table_sql_name: "posts".to_string(),
        table_var_name: "posts".to_string(),
        col: posts.columns[0].clone(),
    };
    let proj = ProjectionIr {
        flat_columns: vec![u_id.clone(), p_id.clone()],
        tree: vec![
            ProjectionNodeIr::Column {
                out_key: "userId".to_string(),
                col_ref: u_id.clone(),
                flat_index: 0,
            },
            ProjectionNodeIr::Column {
                out_key: "postId".to_string(),
                col_ref: p_id.clone(),
                flat_index: 1,
            },
        ],
        is_table_qualified: true,
    };
    let q = DrizzleQueryIr::Select {
        dialect: DrizzleDialect::Pg,
        driver: DrizzleDriver::PostgresJs,
        distinct: false,
        from: users,
        joins: vec![JoinIr {
            kind: JoinKind::Inner,
            table: posts,
            on: WhereExprIr::Binary {
                op: BinaryOp::Eq,
                left: u_id,
                right: WhereRightIr::Col(p_id),
            },
        }],
        projection: proj,
        where_clause: None,
        order_by: vec![],
        limit: None,
        offset: None,
        terminal: TerminalKind::Await,
    };
    let refs = DrizzleRuntimeRefs::with_prefix("__ak_dr");
    let err = emit_drizzle_query(&q, "__ak_dr_c0", &refs).unwrap_err();
    assert!(err.to_string().contains("duplicate SQL column names"));
}

#[test]
fn integration_unbundled_esm_compiles_all_dialects() {
    let src = r#"
import { drizzle } from "drizzle-orm/d1";
import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
import { eq, and, desc } from "drizzle-orm";

const users = sqliteTable("users", {
  id: integer("id").primaryKey({ autoIncrement: true }),
  email: text("email").notNull(),
  role: text("role").notNull().default("member"),
  isActive: integer("is_active", { mode: "boolean" }).notNull().default(true),
});

export async function run(d1, maybeRole) {
  const db = drizzle(d1);
  await db.insert(users).values({ email: "a@cf.dev", role: maybeRole }).run();
  return await db.select({ id: users.id, email: users.email, active: users.isActive })
    .from(users)
    .where(and(eq(users.isActive, true)))
    .orderBy(desc(users.id))
    .get();
}
"#;
    let res = run_full_pipeline(src, false);
    assert_eq!(res.stats.adapter_sites, 2);
    assert!(res.stats.erased_packages.contains(&"drizzle-orm".to_string()));
    assert!(res.code.contains(r#"insert into \"users\""#));
    assert!(res.code.contains(r#"select \"id\", \"email\", \"is_active\" from \"users\""#));
    assert!(res.code.contains("__ak_dr_def(maybeRole, \"member\")"));
    assert!(res.code.contains("__ak_dr_dg("));
    assert!(res.code.contains("__ak_dr_dr("));
    assert!(res.code.contains("__ak_dr_db("));
    let drizzle_diags: Vec<_> = res
        .diagnostics
        .iter()
        .filter(|d| d.source == "drizzle")
        .collect();
    assert!(!drizzle_diags.is_empty());
    assert!(drizzle_diags
        .iter()
        .all(|d| d.kind == DiagnosticKind::Compiled));
}

#[test]
fn integration_bundled_js_with_renamed_symbols_erases_drizzle() {
    let bundled = r#"
var entityKind = /* @__PURE__ */ Symbol.for("drizzle:entityKind");
var StringChunk = class { static [entityKind] = "StringChunk"; constructor(v) { this.value = v; } };
var SQL = class { static [entityKind] = "SQL"; constructor(c) { this.queryChunks = c; } };
function sql2(strings, ...params) {
  const chunks = [new StringChunk(strings[0])];
  return new SQL(chunks);
}
((sql3) => { function empty() { return new SQL([]); } sql3.empty = empty; })(sql2 || (sql2 = {}));
var SQLiteTable = class { static [entityKind] = "SQLiteTable"; };
var SQLiteIntegerBuilder = class { static [entityKind] = "SQLiteIntegerBuilder"; };
var SQLiteTextBuilder = class { static [entityKind] = "SQLiteTextBuilder"; };
function integer2(name) { return new SQLiteIntegerBuilder(name); }
function text2(name) { return new SQLiteTextBuilder(name); }
function sqliteTableBase(name, cols) { return new SQLiteTable(name, cols); }
var sqliteTable2 = (name, cols) => sqliteTableBase(name, cols);
var eq2 = (l, r) => sql2`${l} = ${r}`;
var BunSQLiteDatabase = class { static [entityKind] = "BunSQLiteDatabase"; };
function construct2(client) { return new BunSQLiteDatabase(client); }
function drizzle2(...params) {
  if (typeof params[0] === "string") return construct2(params[0]);
  return construct2(params[0]);
}
((d) => { function mock() { return construct2({}); } d.mock = mock; })(drizzle2 || (drizzle2 = {}));
var Column = class {};
Column.prototype.getSQL = function() { return this; };
var SQLiteSelectBase = class { static [entityKind] = "SQLiteSelectBase"; };
function applyMixins(a, b) {}
applyMixins(SQLiteSelectBase, []);

var users = sqliteTable2("users", {
  id: integer2("id").primaryKey(),
  email: text2("email").notNull(),
});

export function getUser(sqlite, id) {
  const db = drizzle2(sqlite);
  return db.select({ id: users.id, email: users.email }).from(users).where(eq2(users.id, id)).get();
}
"#;
    let res = run_full_pipeline(bundled, true);
    assert_eq!(res.stats.adapter_sites, 1);
    assert!(res.stats.erased_packages.contains(&"drizzle-orm".to_string()));
    assert!(!res.code.contains("SQLiteSelectBase"));
    assert!(!res.code.contains("BunSQLiteDatabase"));
    assert!(!res.code.contains("entityKind"));
    assert!(res.code.contains("select \"id\", \"email\" from \"users\" where \"users\".\"id\" = ?"));
}

#[test]
fn integration_shadowing_and_partial_fallback_soundness() {
    let src = r#"
import { drizzle } from "drizzle-orm/bun-sqlite";
import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
import { eq, sql } from "drizzle-orm";

const items = sqliteTable("items", {
  id: integer("id").primaryKey(),
  name: text("name").notNull(),
});

// Enclosing param `items` shadows top-level table `items` -> MUST fall back!
export function shadowed(sqlite, items) {
  const db = drizzle(sqlite);
  return db.select({ id: items.id }).from(items).all();
}

// Shorthand `drizzle({ client })` with partial fallback must keep `client:` key AND keep drizzle alive!
export function partial(client) {
  const db = drizzle({ client });
  const a = db.select().from(items).where(eq(items.id, 1)).get();
  const b = db.select().from(items).where(sql`${items.id} > 0`).all();
  return { a, b };
}

// URL constructor must fall back
export function urlCtor() {
  const db = drizzle(":memory:");
  return db;
}
"#;
    let res = run_full_pipeline(src, false);
    assert_eq!(res.stats.adapter_sites, 1);
    // Partial fallback present -> MUST NOT erase `drizzle-orm`!
    assert!(res.stats.erased_packages.is_empty());
    // Shorthand `{ client }` rewritten safely to `{ client: __ak_dr_c1 }`
    assert!(res.code.contains("drizzle({ client: __ak_dr_c1 })"));
    // Shadowed query preserved untouched
    assert!(res.code.contains("db.select({ id: items.id }).from(items).all()"));
    // Diagnostics include both compiled and fallback entries
    assert!(res.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Compiled));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "drizzle.ctor.fallback"));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "drizzle.query.fallback"));
}

#[test]
fn integration_nested_block_db_shadowing_and_outer_join() {
    let src = r#"
import { drizzle } from "drizzle-orm/bun-sqlite";
import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
import { eq } from "drizzle-orm";

const users = sqliteTable("users", {
  id: integer("id").primaryKey(),
  email: text("email").notNull(),
});
const posts = sqliteTable("posts", {
  id: integer("id").primaryKey(),
  userId: integer("user_id").notNull(),
  title: text("title").notNull(),
});

export function run(s1, s2) {
  const db = drizzle(s1);
  let inner;
  {
    const db = drizzle(s2);
    inner = db.select({ email: users.email }).from(users).all();
  }
  const outer = db.select({ user: users, post: posts })
    .from(users)
    .leftJoin(posts, eq(users.id, posts.userId))
    .all();
  return { inner, outer };
}
"#;
    let res = run_full_pipeline(src, false);
    assert_eq!(res.stats.adapter_sites, 2);
    assert!(res.stats.erased_packages.contains(&"drizzle-orm".to_string()));
    assert!(res.code.contains("const __ak_dr_c0 = s1;"));
    assert!(res.code.contains("const __ak_dr_c1 = s2;"));
    // Outer join collapses nullable `post` group to `null` when all leaf cols are `null`
    assert!(res
        .code
        .contains("r[2] === null && r[3] === null && r[4] === null ? null"));
}

#[test]
fn integration_non_drizzle_bundle_is_untouched() {
    let src = "export function add(a, b) { return a + b; }\n";
    let res = run_adapter_only(src);
    assert_eq!(res.compiled_sites, 0);
    assert!(res.edits.is_empty());
    assert!(res.erased_packages.is_empty());
    assert!(res.diagnostics.is_empty());
}
