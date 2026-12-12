//! Pure JavaScript code generator & inline minimal runtime emitter for `alloyc-adapter-drizzle`.
//! Zero dependency on Oxc, Drizzle, or any bundler. Zero `eval` / `new Function`.

use crate::ir::{
    compile_query_to_sql, ColumnCodec, CompiledSql, DrizzleDriver, DrizzleError, DrizzleQueryIr,
    ParamExprIr, ProjectionIr, ProjectionNodeIr, TerminalKind,
};
use rustc_hash::FxHashSet;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeOp {
    BunAll,
    BunGet,
    BunRun,
    BunValues,
    D1All,
    D1Get,
    D1Run,
    D1Values,
    PgAll,
    PgRun,
    MysqlAll,
    MysqlRun,
    EncBool,
    DecBool,
    EncTs,
    DecTs,
    EncTsMs,
    DecTsMs,
    EncPgTs,
    DecPgTs,
    EncMysqlTs,
    DecMysqlTs,
    DecMysqlBool,
    EncJson,
    DecJson,
    Def,
}

#[derive(Debug, Clone)]
pub struct DrizzleRuntimeRefs {
    pub stmt_cache: String,
    pub prep_bun: String,
    pub bun_all: String,
    pub bun_get: String,
    pub bun_run: String,
    pub bun_values: String,
    pub bind_d1: String,
    pub d1_all: String,
    pub d1_get: String,
    pub d1_run: String,
    pub d1_values: String,
    pub exec_pg_rows: String,
    pub pg_all: String,
    pub pg_run: String,
    pub exec_mysql_rows: String,
    pub mysql_all: String,
    pub mysql_run: String,
    pub enc_bool: String,
    pub dec_bool: String,
    pub enc_ts: String,
    pub dec_ts: String,
    pub enc_ts_ms: String,
    pub dec_ts_ms: String,
    pub enc_pg_ts: String,
    pub dec_pg_ts: String,
    pub enc_mysql_ts: String,
    pub dec_mysql_ts: String,
    pub dec_mysql_bool: String,
    pub enc_json: String,
    pub dec_json: String,
    pub def: String,
}

impl DrizzleRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            stmt_cache: format!("{prefix}_sc"),
            prep_bun: format!("{prefix}_pb"),
            bun_all: format!("{prefix}_ba"),
            bun_get: format!("{prefix}_bg"),
            bun_run: format!("{prefix}_br"),
            bun_values: format!("{prefix}_bv"),
            bind_d1: format!("{prefix}_bd"),
            d1_all: format!("{prefix}_da"),
            d1_get: format!("{prefix}_dg"),
            d1_run: format!("{prefix}_dr"),
            d1_values: format!("{prefix}_dv"),
            exec_pg_rows: format!("{prefix}_ep"),
            pg_all: format!("{prefix}_pa"),
            pg_run: format!("{prefix}_pr"),
            exec_mysql_rows: format!("{prefix}_em"),
            mysql_all: format!("{prefix}_ma"),
            mysql_run: format!("{prefix}_mr"),
            enc_bool: format!("{prefix}_eb"),
            dec_bool: format!("{prefix}_db"),
            enc_ts: format!("{prefix}_et"),
            dec_ts: format!("{prefix}_dt"),
            enc_ts_ms: format!("{prefix}_etm"),
            dec_ts_ms: format!("{prefix}_dtm"),
            enc_pg_ts: format!("{prefix}_ept"),
            dec_pg_ts: format!("{prefix}_dpt"),
            enc_mysql_ts: format!("{prefix}_emt"),
            dec_mysql_ts: format!("{prefix}_dmt"),
            dec_mysql_bool: format!("{prefix}_dmb"),
            enc_json: format!("{prefix}_ej"),
            dec_json: format!("{prefix}_dj"),
            def: format!("{prefix}_def"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmittedQuery {
    pub code: String,
    pub compiled: CompiledSql,
    pub used_runtime: BTreeSet<RuntimeOp>,
}

fn is_valid_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let first_ok = first.is_ascii_alphabetic() || first == '_' || first == '$';
    first_ok && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn js_string_lit(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn prop_key(name: &str) -> String {
    if name == "__proto__" {
        return "[\"__proto__\"]".to_string();
    }
    if is_valid_js_ident(name) {
        name.to_string()
    } else {
        js_string_lit(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HydrationMode {
    Pos,
    Obj,
}

fn encode_param_expr(
    param: &ParamExprIr,
    refs: &DrizzleRuntimeRefs,
    used: &mut BTreeSet<RuntimeOp>,
) -> String {
    let mut raw_expr = param.expr_js.trim().to_string();
    if let Some(fallback) = &param.undef_fallback_js {
        used.insert(RuntimeOp::Def);
        raw_expr = format!("{}({raw_expr}, {fallback})", refs.def);
    }
    match param.codec {
        ColumnCodec::Identity | ColumnCodec::MysqlBoolean => raw_expr,
        ColumnCodec::SqliteBoolean => match raw_expr.as_str() {
            "true" | "!0" => "1".to_string(),
            "false" | "!1" => "0".to_string(),
            "null" => "null".to_string(),
            _ => {
                used.insert(RuntimeOp::EncBool);
                format!("{}({raw_expr})", refs.enc_bool)
            }
        },
        ColumnCodec::SqliteTimestamp => {
            if raw_expr == "null" {
                "null".to_string()
            } else {
                used.insert(RuntimeOp::EncTs);
                format!("{}({raw_expr})", refs.enc_ts)
            }
        }
        ColumnCodec::SqliteTimestampMs => {
            if raw_expr == "null" {
                "null".to_string()
            } else {
                used.insert(RuntimeOp::EncTsMs);
                format!("{}({raw_expr})", refs.enc_ts_ms)
            }
        }
        ColumnCodec::PgTimestamp => {
            if raw_expr == "null" {
                "null".to_string()
            } else {
                used.insert(RuntimeOp::EncPgTs);
                format!("{}({raw_expr})", refs.enc_pg_ts)
            }
        }
        ColumnCodec::MysqlTimestamp => {
            if raw_expr == "null" {
                "null".to_string()
            } else {
                used.insert(RuntimeOp::EncMysqlTs);
                format!("{}({raw_expr})", refs.enc_mysql_ts)
            }
        }
        ColumnCodec::Json => {
            if raw_expr == "null" {
                "null".to_string()
            } else {
                used.insert(RuntimeOp::EncJson);
                format!("{}({raw_expr})", refs.enc_json)
            }
        }
    }
}

fn decode_col_expr(
    access_js: &str,
    codec: ColumnCodec,
    refs: &DrizzleRuntimeRefs,
    used: &mut BTreeSet<RuntimeOp>,
) -> String {
    match codec {
        ColumnCodec::Identity => access_js.to_string(),
        ColumnCodec::SqliteBoolean => {
            used.insert(RuntimeOp::DecBool);
            format!("{}({access_js})", refs.dec_bool)
        }
        ColumnCodec::SqliteTimestamp => {
            used.insert(RuntimeOp::DecTs);
            format!("{}({access_js})", refs.dec_ts)
        }
        ColumnCodec::SqliteTimestampMs => {
            used.insert(RuntimeOp::DecTsMs);
            format!("{}({access_js})", refs.dec_ts_ms)
        }
        ColumnCodec::PgTimestamp => {
            used.insert(RuntimeOp::DecPgTs);
            format!("{}({access_js})", refs.dec_pg_ts)
        }
        ColumnCodec::MysqlBoolean => {
            used.insert(RuntimeOp::DecMysqlBool);
            format!("{}({access_js})", refs.dec_mysql_bool)
        }
        ColumnCodec::MysqlTimestamp => {
            used.insert(RuntimeOp::DecMysqlTs);
            format!("{}({access_js})", refs.dec_mysql_ts)
        }
        ColumnCodec::Json => {
            used.insert(RuntimeOp::DecJson);
            format!("{}({access_js})", refs.dec_json)
        }
    }
}

fn collect_leaf_accesses(
    nodes: &[ProjectionNodeIr],
    mode: HydrationMode,
    row_var: &str,
    out: &mut Vec<String>,
) {
    for node in nodes {
        match node {
            ProjectionNodeIr::Column {
                col_ref,
                flat_index,
                ..
            } => {
                let acc = match mode {
                    HydrationMode::Pos => format!("{row_var}[{flat_index}]"),
                    HydrationMode::Obj => {
                        format!("{row_var}[{}]", js_string_lit(&col_ref.col.sql_name))
                    }
                };
                out.push(acc);
            }
            ProjectionNodeIr::Nested { fields, .. } => {
                collect_leaf_accesses(fields, mode, row_var, out);
            }
        }
    }
}

fn has_duplicate_sql_names(proj: &ProjectionIr) -> bool {
    let mut seen: FxHashSet<&str> = FxHashSet::default();
    for col_ref in &proj.flat_columns {
        if !seen.insert(col_ref.col.sql_name.as_str()) {
            return true;
        }
    }
    false
}

fn emit_projection_object(
    nodes: &[ProjectionNodeIr],
    mode: HydrationMode,
    row_var: &str,
    refs: &DrizzleRuntimeRefs,
    used: &mut BTreeSet<RuntimeOp>,
) -> String {
    let mut entries = Vec::with_capacity(nodes.len());
    for node in nodes {
        match node {
            ProjectionNodeIr::Column {
                out_key,
                col_ref,
                flat_index,
            } => {
                let access = match mode {
                    HydrationMode::Pos => format!("{row_var}[{flat_index}]"),
                    HydrationMode::Obj => {
                        format!("{row_var}[{}]", js_string_lit(&col_ref.col.sql_name))
                    }
                };
                let decoded = decode_col_expr(&access, col_ref.col.codec, refs, used);
                entries.push(format!("{}: {decoded}", prop_key(out_key)));
            }
            ProjectionNodeIr::Nested {
                out_key,
                fields,
                nullable_group,
            } => {
                let inner = emit_projection_object(fields, mode, row_var, refs, used);
                if *nullable_group {
                    let mut leaves = Vec::new();
                    collect_leaf_accesses(fields, mode, row_var, &mut leaves);
                    let all_null = leaves
                        .iter()
                        .map(|a| format!("{a} === null"))
                        .collect::<Vec<_>>()
                        .join(" && ");
                    entries.push(format!(
                        "{}: ({all_null} ? null : {inner})",
                        prop_key(out_key)
                    ));
                } else {
                    entries.push(format!("{}: {inner}", prop_key(out_key)));
                }
            }
        }
    }
    format!("{{ {} }}", entries.join(", "))
}

fn emit_hydrator(
    proj: &ProjectionIr,
    mode: HydrationMode,
    refs: &DrizzleRuntimeRefs,
    used: &mut BTreeSet<RuntimeOp>,
) -> String {
    let body = emit_projection_object(&proj.tree, mode, "r", refs, used);
    format!("(r) => ({body})")
}

/// Emit a zero-overhead, zero-eval JS expression for a statically compiled Drizzle query.
pub fn emit_drizzle_query(
    query: &DrizzleQueryIr,
    client_expr_js: &str,
    refs: &DrizzleRuntimeRefs,
) -> Result<EmittedQuery, DrizzleError> {
    let compiled = compile_query_to_sql(query)?;
    let mut used = BTreeSet::new();

    let sql_lit = js_string_lit(&compiled.sql);
    let encoded_params: Vec<String> = compiled
        .params
        .iter()
        .map(|p| encode_param_expr(p, refs, &mut used))
        .collect();
    let params_arr = format!("[{}]", encoded_params.join(", "));

    if query.terminal() == TerminalKind::ToSql {
        return Ok(EmittedQuery {
            code: format!("({{ sql: {sql_lit}, params: {params_arr} }})"),
            compiled,
            used_runtime: used,
        });
    }

    let proj = query.projection();
    let returns_rows = proj.is_some();

    let effective_terminal = match query.terminal() {
        TerminalKind::Await | TerminalKind::Execute => {
            if returns_rows {
                TerminalKind::All
            } else {
                TerminalKind::Run
            }
        }
        other => other,
    };

    match query.driver() {
        DrizzleDriver::BunSqlite | DrizzleDriver::BetterSqlite3 => {
            if effective_terminal == TerminalKind::Values {
                used.insert(RuntimeOp::BunValues);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.bun_values),
                    compiled,
                    used_runtime: used,
                });
            }
            if effective_terminal == TerminalKind::Run || proj.is_none() {
                used.insert(RuntimeOp::BunRun);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.bun_run),
                    compiled,
                    used_runtime: used,
                });
            }
            let Some(proj) = proj else {
                used.insert(RuntimeOp::BunRun);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.bun_run),
                    compiled,
                    used_runtime: used,
                });
            };
            let hydrate_pos = emit_hydrator(proj, HydrationMode::Pos, refs, &mut used);
            if effective_terminal == TerminalKind::Get {
                used.insert(RuntimeOp::BunGet);
                Ok(EmittedQuery {
                    code: format!(
                        "{}({client_expr_js}, {sql_lit}, {params_arr}, {hydrate_pos})",
                        refs.bun_get
                    ),
                    compiled,
                    used_runtime: used,
                })
            } else {
                used.insert(RuntimeOp::BunAll);
                Ok(EmittedQuery {
                    code: format!(
                        "{}({client_expr_js}, {sql_lit}, {params_arr}, {hydrate_pos})",
                        refs.bun_all
                    ),
                    compiled,
                    used_runtime: used,
                })
            }
        }

        DrizzleDriver::D1 => {
            if effective_terminal == TerminalKind::Values {
                used.insert(RuntimeOp::D1Values);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.d1_values),
                    compiled,
                    used_runtime: used,
                });
            }
            if effective_terminal == TerminalKind::Run || proj.is_none() {
                used.insert(RuntimeOp::D1Run);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.d1_run),
                    compiled,
                    used_runtime: used,
                });
            }
            let Some(proj) = proj else {
                used.insert(RuntimeOp::D1Run);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.d1_run),
                    compiled,
                    used_runtime: used,
                });
            };
            let hydrate_pos = emit_hydrator(proj, HydrationMode::Pos, refs, &mut used);
            let hydrate_obj = emit_hydrator(proj, HydrationMode::Obj, refs, &mut used);
            if effective_terminal == TerminalKind::Get {
                used.insert(RuntimeOp::D1Get);
                Ok(EmittedQuery {
                    code: format!(
                        "{}({client_expr_js}, {sql_lit}, {params_arr}, {hydrate_pos}, {hydrate_obj})",
                        refs.d1_get
                    ),
                    compiled,
                    used_runtime: used,
                })
            } else {
                used.insert(RuntimeOp::D1All);
                Ok(EmittedQuery {
                    code: format!(
                        "{}({client_expr_js}, {sql_lit}, {params_arr}, {hydrate_pos}, {hydrate_obj})",
                        refs.d1_all
                    ),
                    compiled,
                    used_runtime: used,
                })
            }
        }

        DrizzleDriver::PostgresJs
        | DrizzleDriver::NodePostgres
        | DrizzleDriver::NeonHttp
        | DrizzleDriver::Pglite => {
            if effective_terminal == TerminalKind::Run || proj.is_none() {
                used.insert(RuntimeOp::PgRun);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.pg_run),
                    compiled,
                    used_runtime: used,
                });
            }
            let Some(proj) = proj else {
                used.insert(RuntimeOp::PgRun);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.pg_run),
                    compiled,
                    used_runtime: used,
                });
            };
            if has_duplicate_sql_names(proj) {
                return Err(DrizzleError::unsupported(
                    "Postgres projection has duplicate SQL column names (object hydration would collide); falling back",
                ));
            }
            let hydrate_obj = emit_hydrator(proj, HydrationMode::Obj, refs, &mut used);
            used.insert(RuntimeOp::PgAll);
            Ok(EmittedQuery {
                code: format!(
                    "{}({client_expr_js}, {sql_lit}, {params_arr}, {hydrate_obj})",
                    refs.pg_all
                ),
                compiled,
                used_runtime: used,
            })
        }

        DrizzleDriver::Mysql2 | DrizzleDriver::PlanetscaleServerless => {
            if effective_terminal == TerminalKind::Run || proj.is_none() {
                used.insert(RuntimeOp::MysqlRun);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.mysql_run),
                    compiled,
                    used_runtime: used,
                });
            }
            let Some(proj) = proj else {
                used.insert(RuntimeOp::MysqlRun);
                return Ok(EmittedQuery {
                    code: format!("{}({client_expr_js}, {sql_lit}, {params_arr})", refs.mysql_run),
                    compiled,
                    used_runtime: used,
                });
            };
            if has_duplicate_sql_names(proj) {
                return Err(DrizzleError::unsupported(
                    "MySQL projection has duplicate SQL column names (object hydration would collide); falling back",
                ));
            }
            let hydrate_obj = emit_hydrator(proj, HydrationMode::Obj, refs, &mut used);
            used.insert(RuntimeOp::MysqlAll);
            Ok(EmittedQuery {
                code: format!(
                    "{}({client_expr_js}, {sql_lit}, {params_arr}, {hydrate_obj})",
                    refs.mysql_all
                ),
                compiled,
                used_runtime: used,
            })
        }
    }
}

/// Emit ONLY the minimal inline runtime helper declarations actually referenced by compiled queries.
pub fn emit_runtime_prelude(
    refs: &DrizzleRuntimeRefs,
    used: &BTreeSet<RuntimeOp>,
) -> String {
    if used.is_empty() {
        return String::new();
    }

    let mut decls = Vec::new();

    let needs_bun = used.contains(&RuntimeOp::BunAll)
        || used.contains(&RuntimeOp::BunGet)
        || used.contains(&RuntimeOp::BunRun)
        || used.contains(&RuntimeOp::BunValues);
    if needs_bun {
        decls.push(format!("const {} = new WeakMap();", refs.stmt_cache));
        decls.push(format!(
            "function {}(db, sql) {{ let m = {}.get(db); if (!m) {{ m = new Map(); {}.set(db, m); }} let s = m.get(sql); if (!s) {{ s = db.prepare(sql); m.set(sql, s); }} return s; }}",
            refs.prep_bun, refs.stmt_cache, refs.stmt_cache
        ));
    }

    let needs_d1 = used.contains(&RuntimeOp::D1All)
        || used.contains(&RuntimeOp::D1Get)
        || used.contains(&RuntimeOp::D1Run)
        || used.contains(&RuntimeOp::D1Values);
    if needs_d1 {
        decls.push(format!(
            "function {}(d1, sql, params) {{ const s = d1.prepare(sql); return params.length > 0 ? s.bind(...params) : s; }}",
            refs.bind_d1
        ));
    }

    if used.contains(&RuntimeOp::PgAll) {
        decls.push(format!(
            "async function {}(c, sql, params) {{ if (typeof c.unsafe === \"function\") return c.unsafe(sql, params); if (typeof c.query === \"function\") return (await c.query(sql, params)).rows; return c(sql, params); }}",
            refs.exec_pg_rows
        ));
    }

    if used.contains(&RuntimeOp::MysqlAll) {
        decls.push(format!(
            "async function {}(c, sql, params) {{ const fn = typeof c.execute === \"function\" ? c.execute : c.query; const r = await fn.call(c, sql, params); return Array.isArray(r) ? r[0] : r.rows; }}",
            refs.exec_mysql_rows
        ));
    }

    for &helper in used {
        match helper {
            RuntimeOp::BunAll => decls.push(format!(
                "function {}(db, sql, params, hydrate) {{ const st = {}(db, sql), rows = typeof st.values === \"function\" ? st.values(...params) : st.raw(true).all(...params), len = rows.length, out = new Array(len); for (let i = 0; i < len; i++) out[i] = hydrate(rows[i]); return out; }}",
                refs.bun_all, refs.prep_bun
            )),
            RuntimeOp::BunGet => decls.push(format!(
                "function {}(db, sql, params, hydrate) {{ const st = {}(db, sql), rows = typeof st.values === \"function\" ? st.values(...params) : st.raw(true).all(...params), first = rows[0]; return first !== void 0 ? hydrate(first) : void 0; }}",
                refs.bun_get, refs.prep_bun
            )),
            RuntimeOp::BunRun => decls.push(format!(
                "function {}(db, sql, params) {{ return {}(db, sql).run(...params); }}",
                refs.bun_run, refs.prep_bun
            )),
            RuntimeOp::BunValues => decls.push(format!(
                "function {}(db, sql, params) {{ const st = {}(db, sql); return typeof st.values === \"function\" ? st.values(...params) : st.raw(true).all(...params); }}",
                refs.bun_values, refs.prep_bun
            )),
            RuntimeOp::D1All => decls.push(format!(
                "async function {}(d1, sql, params, hp, ho) {{ const b = {}(d1, sql, params); if (typeof b.raw === \"function\") {{ const rows = await b.raw(), len = rows.length, out = new Array(len); for (let i = 0; i < len; i++) out[i] = hp(rows[i]); return out; }} const rows = (await b.all()).results, len = rows.length, out = new Array(len); for (let i = 0; i < len; i++) out[i] = ho(rows[i]); return out; }}",
                refs.d1_all, refs.bind_d1
            )),
            RuntimeOp::D1Get => decls.push(format!(
                "async function {}(d1, sql, params, hp, ho) {{ const b = {}(d1, sql, params); if (typeof b.raw === \"function\") {{ const rows = await b.raw(), first = rows[0]; return first !== void 0 ? hp(first) : void 0; }} const row = await b.first(); return row != null ? ho(row) : void 0; }}",
                refs.d1_get, refs.bind_d1
            )),
            RuntimeOp::D1Run => decls.push(format!(
                "function {}(d1, sql, params) {{ return {}(d1, sql, params).run(); }}",
                refs.d1_run, refs.bind_d1
            )),
            RuntimeOp::D1Values => decls.push(format!(
                "async function {}(d1, sql, params) {{ const b = {}(d1, sql, params); if (typeof b.raw === \"function\") return b.raw(); return (await b.all()).results.map((r) => Object.values(r)); }}",
                refs.d1_values, refs.bind_d1
            )),
            RuntimeOp::PgAll => decls.push(format!(
                "async function {}(c, sql, params, ho) {{ const rows = await {}(c, sql, params), len = rows.length, out = new Array(len); for (let i = 0; i < len; i++) out[i] = ho(rows[i]); return out; }}",
                refs.pg_all, refs.exec_pg_rows
            )),
            RuntimeOp::PgRun => decls.push(format!(
                "async function {}(c, sql, params) {{ if (typeof c.unsafe === \"function\") return c.unsafe(sql, params); if (typeof c.query === \"function\") return c.query(sql, params); return c(sql, params); }}",
                refs.pg_run
            )),
            RuntimeOp::MysqlAll => decls.push(format!(
                "async function {}(c, sql, params, ho) {{ const rows = await {}(c, sql, params), len = rows.length, out = new Array(len); for (let i = 0; i < len; i++) out[i] = ho(rows[i]); return out; }}",
                refs.mysql_all, refs.exec_mysql_rows
            )),
            RuntimeOp::MysqlRun => decls.push(format!(
                "async function {}(c, sql, params) {{ const fn = typeof c.execute === \"function\" ? c.execute : c.query; return fn.call(c, sql, params); }}",
                refs.mysql_run
            )),
            RuntimeOp::EncBool => decls.push(format!(
                "function {}(v) {{ return v == null ? null : v ? 1 : 0; }}",
                refs.enc_bool
            )),
            RuntimeOp::DecBool => decls.push(format!(
                "function {}(v) {{ return v == null ? null : Boolean(v); }}",
                refs.dec_bool
            )),
            RuntimeOp::EncTs => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; if (v instanceof Date) return Math.floor(v.getTime() / 1000); throw new TypeError(\"Expected Date for sqlite timestamp column\"); }}",
                refs.enc_ts
            )),
            RuntimeOp::DecTs => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; return new Date((typeof v === \"number\" ? v : Number(v)) * 1000); }}",
                refs.dec_ts
            )),
            RuntimeOp::EncTsMs => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; if (v instanceof Date) return v.getTime(); throw new TypeError(\"Expected Date for sqlite timestamp_ms column\"); }}",
                refs.enc_ts_ms
            )),
            RuntimeOp::DecTsMs => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; return new Date(typeof v === \"number\" ? v : Number(v)); }}",
                refs.dec_ts_ms
            )),
            RuntimeOp::EncPgTs => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; if (v instanceof Date) return v.toISOString(); return String(v); }}",
                refs.enc_pg_ts
            )),
            RuntimeOp::DecPgTs => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; if (v instanceof Date) return v; return new Date(String(v)); }}",
                refs.dec_pg_ts
            )),
            RuntimeOp::EncMysqlTs => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; if (v instanceof Date) return v.toISOString().slice(0, -1).replace(\"T\", \" \"); return String(v); }}",
                refs.enc_mysql_ts
            )),
            RuntimeOp::DecMysqlTs => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; if (v instanceof Date) return v; return new Date(String(v) + \"+0000\"); }}",
                refs.dec_mysql_ts
            )),
            RuntimeOp::DecMysqlBool => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; return typeof v === \"boolean\" ? v : v === 1; }}",
                refs.dec_mysql_bool
            )),
            RuntimeOp::EncJson => decls.push(format!(
                "function {}(v) {{ return v == null ? null : JSON.stringify(v); }}",
                refs.enc_json
            )),
            RuntimeOp::DecJson => decls.push(format!(
                "function {}(v) {{ if (v == null) return null; return typeof v === \"string\" ? JSON.parse(v) : v; }}",
                refs.dec_json
            )),
            RuntimeOp::Def => decls.push(format!(
                "function {}(v, fb) {{ return v === void 0 ? fb : v; }}",
                refs.def
            )),
        }
    }

    decls.join("\n")
}
