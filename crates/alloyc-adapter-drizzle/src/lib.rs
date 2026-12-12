//! Post-bundle **Drizzle ORM** AOT compiler adapter (`DrizzleAdapter`) for `alloyc`.
//!
//! Compiles static Drizzle ORM query chains (SQLite/D1, Postgres, MySQL) directly into
//! constant parameterized SQL, positional/object row hydrators, and minimal inline runtime
//! helpers, allowing 100% dead-library erasure of `drizzle-orm` when all queries compile.

pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{analyze_drizzle_program, AnalyzedQuerySite};
use crate::codegen::{
    emit_drizzle_query, emit_runtime_prelude, DrizzleRuntimeRefs, RuntimeOp,
};
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter, Diagnostic};
use alloyc_mir::{pick_safe_prefix, TextEdit};
use oxc_ast::ast::Statement;
use oxc_span::GetSpan;
use rustc_hash::FxHashSet;
use std::collections::BTreeSet;

/// Erasure init markers for top-level `drizzle-orm` side-effecting setup expressions
/// (prototype patches, `applyMixins`, namespace IIFEs). Emitted ONLY when 100% of Drizzle
/// usages in the bundle have been statically compiled and eliminated!
const DRIZZLE_ERASURE_INIT_MARKERS: &[&str] = &[
    ".prototype.getSQL",
    "SQL.Aliased",
    "applyMixins(",
    ".empty = empty",
    ".empty=",
    ".fromList = fromList",
    ".fromList=",
    ".mock = mock",
    ".mock=",
];

/// Erasure declaration markers identifying bundled `drizzle-orm` classes/symbols/tables
/// when SourceMap V3 provenance is unavailable after adapter edits.
const DRIZZLE_ERASURE_DECL_MARKERS: &[&str] = &[
    "drizzle:",
    "entityKind",
    "SQLiteSelectBase",
    "SQLiteDialect",
    "SQLiteTable",
    "SQLiteBunSession",
    "SQLiteD1Session",
    "BetterSQLiteSession",
    "BunSQLiteDatabase",
    "DrizzleD1Database",
    "BetterSQLite3Database",
    "BaseSQLiteDatabase",
    "PgSelectBase",
    "PgDialect",
    "PgTable",
    "PgDatabase",
    "PostgresJsDatabase",
    "PostgresJsSession",
    "NodePgDatabase",
    "NodePgSession",
    "NeonHttpDatabase",
    "NeonHttpSession",
    "PgliteDatabase",
    "PgliteSession",
    "MySqlSelectBase",
    "MySqlDialect",
    "MySqlTable",
    "MySqlDatabase",
    "MySql2Database",
    "MySql2Session",
    "PlanetScaleDatabase",
    "PlanetscaleSession",
    "mapResultRow",
    "QueryPromise",
    "DrizzleError",
    "createSetOperator",
    "new TextDecoder()",
    "noopDecoder",
    "noopEncoder",
    "sqliteTable(",
    "pgTable(",
    "mysqlTable(",
];

#[derive(Debug, Default, Clone, Copy)]
pub struct DrizzleAdapter;

fn find_prelude_insert_offset(ctx: &AdapterContext<'_>) -> usize {
    let mut offset = 0usize;
    for stmt in &ctx.program.body {
        if matches!(stmt, Statement::ImportDeclaration(_)) {
            offset = stmt.span().end as usize;
        }
    }
    offset
}

impl BundleAdapter for DrizzleAdapter {
    fn name(&self) -> &'static str {
        "drizzle"
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        // Fast bail-out if bundle clearly contains no Drizzle ORM symbols/entities.
        if !ctx.source.contains("drizzle")
            && !ctx.source.contains("SQLiteTable")
            && !ctx.source.contains("PgTable")
            && !ctx.source.contains("MySqlTable")
        {
            return AdapterResult::default();
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_dr");
        let rt_refs = DrizzleRuntimeRefs::with_prefix(&prefix);
        let analysis = analyze_drizzle_program(ctx, &prefix);

        let mut diagnostics = analysis.diagnostics;
        if analysis.queries.is_empty() {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        // Sort and filter out any nested query sites to guarantee non-overlapping edits.
        let mut sorted_queries = analysis.queries;
        sorted_queries.sort_by_key(|q| (q.replace_start, q.replace_end));

        let mut accepted: Vec<AnalyzedQuerySite> = Vec::with_capacity(sorted_queries.len());
        let mut failed_db_ids: FxHashSet<usize> = FxHashSet::default();
        for q in sorted_queries {
            let nested = accepted
                .iter()
                .any(|p| q.replace_start >= p.replace_start && q.replace_end <= p.replace_end);
            if nested {
                failed_db_ids.insert(q.db_id);
                diagnostics.push(Diagnostic::fallback(
                    "drizzle",
                    "drizzle.query.nested_fallback",
                    format!("{}: nested query site falls back", q.site_label),
                    Some((q.replace_start, q.replace_end)),
                ));
            } else {
                accepted.push(q);
            }
        }

        let mut edits: Vec<TextEdit> = Vec::new();
        let mut all_used_runtime: BTreeSet<RuntimeOp> = BTreeSet::new();
        let mut compiled_db_ids: FxHashSet<usize> = FxHashSet::default();
        let mut compiled_sites = 0usize;

        for q in &accepted {
            let Some(db) = analysis.db_bindings.get(q.db_id) else {
                continue;
            };
            match emit_drizzle_query(&q.ir, &db.client_var_name, &rt_refs) {
                Ok(emitted) => {
                    all_used_runtime.extend(emitted.used_runtime);
                    edits.push(TextEdit::new(q.replace_start, q.replace_end, emitted.code));
                    compiled_db_ids.insert(q.db_id);
                    compiled_sites += 1;
                }
                Err(err) => {
                    failed_db_ids.insert(q.db_id);
                    diagnostics.push(Diagnostic::fallback(
                        "drizzle",
                        "drizzle.codegen.fallback",
                        format!("{}: {err}", q.site_label),
                        Some((q.replace_start, q.replace_end)),
                    ));
                }
            }
        }

        if compiled_sites == 0 {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        // Rewrite each compiled `const db = drizzle(clientExpr)` binding cleanly:
        //  - Fully eliminated: `const __ak_dr_c0 = clientExpr;`
        //  - Partial fallback / escaped `db`:
        //      `const __ak_dr_c0 = clientExpr; const db = drizzle(__ak_dr_c0, ...);`
        //      (preserving `client: __ak_dr_c0` for shorthand `drizzle({ client })`!)
        for db in &analysis.db_bindings {
            if !compiled_db_ids.contains(&db.id) {
                continue;
            }
            let client_src = &ctx.source[db.client_expr_start..db.client_expr_end];
            let can_elim = db.can_eliminate_drizzle_call() && !failed_db_ids.contains(&db.id);

            if can_elim && !db.is_exported {
                if db.is_single_decl {
                    edits.push(TextEdit::new(
                        db.decl_stmt_start,
                        db.decl_stmt_end,
                        format!("const {} = {client_src};", db.client_var_name),
                    ));
                } else {
                    edits.push(TextEdit::new(
                        db.decl_start,
                        db.decl_end,
                        format!("{} = {client_src}", db.client_var_name),
                    ));
                }
            } else {
                if db.is_single_decl || db.is_exported {
                    edits.push(TextEdit::insert(
                        db.decl_stmt_start,
                        format!("const {} = {client_src};\n", db.client_var_name),
                    ));
                } else {
                    edits.push(TextEdit::insert(
                        db.decl_start,
                        format!("{} = {client_src}, ", db.client_var_name),
                    ));
                }
                let client_repl = if db.is_shorthand_client {
                    format!("client: {}", db.client_var_name)
                } else {
                    db.client_var_name.clone()
                };
                edits.push(TextEdit::new(
                    db.client_expr_start,
                    db.client_expr_end,
                    client_repl,
                ));
            }
        }

        // Emit minimal inline runtime helpers once (after top-level imports, or at offset 0).
        let prelude = emit_runtime_prelude(&rt_refs, &all_used_runtime);
        if !prelude.is_empty() {
            let offset = find_prelude_insert_offset(ctx);
            let formatted = if offset > 0 {
                format!("\n{prelude}\n")
            } else {
                format!("{prelude}\n")
            };
            edits.push(TextEdit::insert(offset, formatted));
        }

        // Only declare `drizzle-orm` erasable when EVERY Drizzle binding in the bundle was
        // eliminated and zero uncompiled Drizzle uses remain. This guarantees mixed static +
        // fallback bundles keep Drizzle's prototype patches (`Column.prototype.getSQL`,
        // `applyMixins`) intact for fallback queries.
        let all_dbs_eliminated = !analysis.db_bindings.is_empty()
            && analysis.db_bindings.iter().all(|db| {
                compiled_db_ids.contains(&db.id)
                    && db.can_eliminate_drizzle_call()
                    && !failed_db_ids.contains(&db.id)
            });
        let can_erase_drizzle = all_dbs_eliminated
            && !analysis.has_uneliminated_drizzle_usage
            && failed_db_ids.is_empty();

        let mut erased_packages = FxHashSet::default();
        let (erasure_init_markers, erasure_decl_markers) = if can_erase_drizzle {
            erased_packages.insert("drizzle-orm".to_string());
            (
                DRIZZLE_ERASURE_INIT_MARKERS.to_vec(),
                DRIZZLE_ERASURE_DECL_MARKERS.to_vec(),
            )
        } else {
            (Vec::new(), Vec::new())
        };

        AdapterResult {
            edits,
            compiled_sites,
            erased_packages,
            erasure_init_markers,
            erasure_decl_markers,
            diagnostics,
        }
    }
}
