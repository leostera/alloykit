//! Post-bundle tRPC v11 AOT compiler adapter (`TrpcAdapter`) for `alloyc`.
//!
//! All tRPC IR (`ir`), Oxc AST analysis (`analyze`), and JS lowering + inline runtime (`codegen`)
//! live strictly inside this crate.

pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{
    analyze_trpc_module, compute_pre_normalize_edits, detect_trpc_bindings, CompiledTrpcConsumer,
};
use crate::codegen::{
    emit_trpc_caller_factory, emit_trpc_dispatch, emit_trpc_fetch_call, emit_trpc_runtime,
    TrpcRuntimeFeature,
};
use crate::ir::{ByteSpan, TrpcRuntimeRefs};
use alloyc_adapter::{
    AdapterContext, AdapterResult, BundleAdapter, Diagnostic, DiscoveredSymbol, ExportOrigin,
};
use alloyc_mir::{pick_safe_prefix, TextEdit};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeMap, BTreeSet};

/// Post-bundle tRPC v11 AOT adapter implementing `alloyc_adapter::BundleAdapter`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TrpcAdapter;

const TRPC_ERASURE_INIT_MARKERS: &[&str] = &[
    "@@asyncIterator",
    "Symbol.toStringTag",
    "=Symbol).dispose",
    "= Symbol).dispose",
    "=Symbol).asyncDispose",
    "= Symbol).asyncDispose",
];

const TRPC_ERASURE_DECL_MARKERS: &[&str] = &[
    "@trpc/server",
    "TRPCError",
    "trpc_formattedErrorShape",
    "middlewareMarker",
    "lazyMarker",
    "isBatchCall",
    "Unpromise",
    "\"Deno\"in window",
    "\"Deno\" in window",
    "typeof Symbol==\"function\"&&!!Symbol.asyncIterator",
    "typeof Symbol === \"function\" && !!Symbol.asyncIterator",
    "StandardSchemaV1Error",
    "createRouterFactory",
];

impl BundleAdapter for TrpcAdapter {
    fn name(&self) -> &'static str {
        "trpc"
    }

    fn discover_exports(&self, ctx: &AdapterContext<'_>) -> Vec<DiscoveredSymbol> {
        let detected = detect_trpc_bindings(ctx);
        let mut out = Vec::new();
        for n in detected.init_trpc_names {
            out.push(DiscoveredSymbol {
                local_name: n,
                origin: ExportOrigin {
                    package: "@trpc/server".to_string(),
                    original_name: Some("initTRPC".to_string()),
                    source_path: None,
                    is_namespace: false,
                },
            });
        }
        for n in detected.trpc_error_names {
            out.push(DiscoveredSymbol {
                local_name: n,
                origin: ExportOrigin {
                    package: "@trpc/server".to_string(),
                    original_name: Some("TRPCError".to_string()),
                    source_path: None,
                    is_namespace: false,
                },
            });
        }
        for n in detected.fetch_handler_names {
            out.push(DiscoveredSymbol {
                local_name: n,
                origin: ExportOrigin {
                    package: "@trpc/server".to_string(),
                    original_name: Some("fetchRequestHandler".to_string()),
                    source_path: None,
                    is_namespace: false,
                },
            });
        }
        for n in detected.trpc_namespaces {
            out.push(DiscoveredSymbol {
                local_name: n,
                origin: ExportOrigin {
                    package: "@trpc/server".to_string(),
                    original_name: None,
                    source_path: None,
                    is_namespace: true,
                },
            });
        }
        out
    }

    fn pre_normalize(&self, ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        compute_pre_normalize_edits(ctx)
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let imports = detect_trpc_bindings(ctx);
        if imports.is_empty() {
            return AdapterResult::default();
        }

        let safe_prefix = pick_safe_prefix(ctx.source, "__ak_trpc");
        let refs = TrpcRuntimeRefs::with_prefix(&safe_prefix);
        let analyzed = analyze_trpc_module(ctx, &imports, &refs.trpc_error, &safe_prefix);

        if let Some(err) = analyzed.unsupported {
            return AdapterResult {
                diagnostics: vec![Diagnostic::fallback(
                    "trpc",
                    err.code,
                    err.message,
                    err.span.map(ByteSpan::as_tuple),
                )],
                ..AdapterResult::default()
            };
        }

        if analyzed.consumers.is_empty() {
            return AdapterResult::default();
        }

        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        let mut all_used_runtime: BTreeSet<TrpcRuntimeFeature> = BTreeSet::new();
        let mut dispatch_fn_names: FxHashMap<String, String> = FxHashMap::default();
        let mut helper_decls: Vec<String> = Vec::new();

        for (idx, router) in analyzed.routers.iter().enumerate() {
            let fn_name = format!("{safe_prefix}_dispatch_{idx}");
            dispatch_fn_names.insert(router.var_name.clone(), fn_name.clone());
            let emitted =
                emit_trpc_dispatch(&router.ir, &fn_name, &refs, &safe_prefix, ctx.target);
            all_used_runtime.extend(emitted.used_runtime);
            helper_decls.push(emitted.dispatch_fn_decl);
            diagnostics.push(Diagnostic::compiled(
                "trpc",
                "trpc.router.compiled",
                format!(
                    "Compiled tRPC router `{}` ({} procedures)",
                    router.var_name,
                    router.ir.procedures.len()
                ),
                router.span.map(ByteSpan::as_tuple),
            ));
        }

        let all_helpers_text = helper_decls.join("\n\n");

        // Group referenced hoisted declarations by their original top-level statement offset
        let mut hoisted_by_offset: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for hd in &analyzed.hoisted_decls {
            if !all_helpers_text.contains(&hd.var_name) {
                continue;
            }
            hoisted_by_offset
                .entry(hd.insert_at)
                .or_default()
                .push(format!("const {} = ({});", hd.var_name, hd.expr_src));
        }

        let mut edits: Vec<TextEdit> = Vec::new();

        if analyzed.can_strip_trpc {
            for sp in &analyzed.import_stmt_spans {
                edits.push(TextEdit::delete(sp.start, sp.end));
            }
            for sp in &analyzed.t_stmt_spans {
                if let Some(decls) = hoisted_by_offset.remove(&sp.start) {
                    edits.push(TextEdit::new(sp.start, sp.end, decls.join("\n")));
                } else {
                    edits.push(TextEdit::delete(sp.start, sp.end));
                }
            }
            strip_erased_trpc_license_comments(ctx, &mut edits);
        }

        for (offset, decls) in hoisted_by_offset {
            edits.push(TextEdit::insert(offset, format!("{}\n", decls.join("\n"))));
        }

        let mut compiled_sites = 0usize;
        for consumer in &analyzed.consumers {
            let Some(fn_name) = dispatch_fn_names.get(consumer.router_var_name()) else {
                continue;
            };
            match consumer {
                CompiledTrpcConsumer::Fetch(f) => {
                    all_used_runtime.insert(TrpcRuntimeFeature::HandleFetch);
                    let replacement = emit_trpc_fetch_call(
                        &f.opts_without_router_src,
                        fn_name,
                        f.router_ir.is_dev,
                        &refs,
                    );
                    edits.push(TextEdit::new(
                        f.call_span.start,
                        f.call_span.end,
                        replacement,
                    ));
                    compiled_sites += 1;
                }
                CompiledTrpcConsumer::Caller(c) => {
                    all_used_runtime.insert(TrpcRuntimeFeature::MakeCallerFactory);
                    let replacement = emit_trpc_caller_factory(&c.router_ir, fn_name, &refs);
                    edits.push(TextEdit::new(
                        c.call_span.start,
                        c.call_span.end,
                        replacement,
                    ));
                    compiled_sites += 1;
                }
            }
        }

        let mut uses_trpc_err = all_helpers_text.contains(&refs.trpc_error);
        for sp in &analyzed.trpc_error_ref_ranges {
            edits.push(TextEdit::new(sp.start, sp.end, refs.trpc_error.clone()));
            uses_trpc_err = true;
        }
        if analyzed.can_strip_trpc && uses_trpc_err {
            all_used_runtime.insert(TrpcRuntimeFeature::TrpcError);
        }

        let runtime_decls = emit_trpc_runtime(&refs, &safe_prefix, &all_used_runtime);
        let mut prelude_parts: Vec<String> = Vec::new();
        if !runtime_decls.is_empty() {
            prelude_parts.push(runtime_decls);
        }
        if !all_helpers_text.is_empty() {
            prelude_parts.push(all_helpers_text);
        }
        if !prelude_parts.is_empty() {
            edits.push(TextEdit::insert(
                0,
                format!("{}\n", prelude_parts.join("\n")),
            ));
        }

        let mut erased_packages = FxHashSet::default();
        let mut erasure_init_markers = Vec::new();
        let mut erasure_decl_markers = Vec::new();
        if analyzed.can_strip_trpc {
            erased_packages.insert("@trpc/server".to_string());
            erasure_init_markers.extend_from_slice(TRPC_ERASURE_INIT_MARKERS);
            erasure_decl_markers.extend_from_slice(TRPC_ERASURE_DECL_MARKERS);
        }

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

/// Remove dead `@trpc/server` license blocks from esbuild/bundler legal comments (`/*! ... */`)
/// once `@trpc/server` has been 100% erased from the bundle, while preserving licenses of any
/// surviving third-party packages.
fn strip_erased_trpc_license_comments(ctx: &AdapterContext<'_>, edits: &mut Vec<TextEdit>) {
    for comment in &ctx.program.comments {
        let start = comment.span.start as usize;
        let end = comment.span.end as usize;
        if end > ctx.source.len() || start >= end {
            continue;
        }
        let text = &ctx.source[start..end];
        if !text.starts_with("/*!") || !text.contains("@trpc/server") {
            continue;
        }
        if !text.contains("Bundled license information:") {
            edits.push(TextEdit::delete(start, end));
            continue;
        }
        let inner = text
            .trim_start_matches("/*!")
            .trim_end_matches("*/")
            .trim();
        let mut kept_blocks: Vec<&str> = Vec::new();
        for block in inner.split("\n\n") {
            let trimmed = block.trim();
            if trimmed == "Bundled license information:" {
                continue;
            }
            if !trimmed.starts_with("@trpc/server") && !trimmed.contains("@trpc/server/") {
                kept_blocks.push(trimmed);
            }
        }
        if kept_blocks.is_empty() {
            edits.push(TextEdit::delete(start, end));
        } else {
            edits.push(TextEdit::new(
                start,
                end,
                format!(
                    "/*! Bundled license information:\n\n{}\n*/",
                    kept_blocks.join("\n\n")
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{
        compose_procedure_stages, flatten_router_tree, join_trpc_path, ProcedureKind,
        ProcedureStageIr, RouterEntry, RouterTreeNode,
    };
    use alloyc_adapter::DiagnosticKind;
    use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY, OVEN_BUN_JSC};
    use alloyc_mir::apply_text_edits;
    use alloyc_opt::{compile_bundle, CompileOptions};
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn run_adapter(source: &str, target: &alloyc_air::TargetProfile) -> (String, AdapterResult) {
        let adapter = TrpcAdapter;
        let alloc0 = Allocator::default();
        let parsed0 = Parser::new(&alloc0, source, SourceType::mjs()).parse();
        let ctx0 = AdapterContext {
            source,
            program: &parsed0.program,
            provenance: None,
            target,
        };
        let norm_edits = adapter.pre_normalize(&ctx0);
        let normalized = if norm_edits.is_empty() {
            source.to_string()
        } else {
            apply_text_edits(source, &norm_edits)
        };

        let alloc1 = Allocator::default();
        let parsed1 = Parser::new(&alloc1, &normalized, SourceType::mjs()).parse();
        let ctx1 = AdapterContext {
            source: &normalized,
            program: &parsed1.program,
            provenance: None,
            target,
        };
        let res = adapter.transform(&ctx1);
        let out = apply_text_edits(&normalized, &res.edits);
        (out, res)
    }

    #[test]
    fn ir_path_joining_and_flattening() {
        assert_eq!(join_trpc_path("", "ping"), "ping");
        assert_eq!(join_trpc_path("users", "byId"), "users.byId");

        let base = vec![ProcedureStageIr::Middleware {
            fn_expr_src: "mw1".to_string(),
        }];
        let extra = vec![ProcedureStageIr::Input {
            schema_expr_src: "s1".to_string(),
        }];
        let composed = compose_procedure_stages(&base, &extra);
        assert_eq!(composed.len(), 2);

        let tree = RouterTreeNode::Merge {
            routers: vec![
                RouterTreeNode::Router {
                    entries: vec![RouterEntry {
                        key: "ping".to_string(),
                        node: RouterTreeNode::Procedure {
                            proc_kind: ProcedureKind::Query,
                            stages: vec![],
                            resolver_expr_src: "() => 'pong'".to_string(),
                        },
                    }],
                },
                RouterTreeNode::Router {
                    entries: vec![RouterEntry {
                        key: "users".to_string(),
                        node: RouterTreeNode::Router {
                            entries: vec![RouterEntry {
                                key: "create".to_string(),
                                node: RouterTreeNode::Procedure {
                                    proc_kind: ProcedureKind::Mutation,
                                    stages: composed,
                                    resolver_expr_src: "({ input }) => input".to_string(),
                                },
                            }],
                        },
                    }],
                },
            ],
        };

        let procs = flatten_router_tree(&tree).expect("valid tree");
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0].path, "ping");
        assert_eq!(procs[0].kind, ProcedureKind::Query);
        assert_eq!(procs[1].path, "users.create");
        assert_eq!(procs[1].path_segments, vec!["users", "create"]);
        assert!(procs[1].has_middleware);
        assert!(procs[1].has_input);
        assert!(!procs[1].has_output);
    }

    #[test]
    fn compiles_esm_router_with_nested_merge_middleware_and_strips_trpc() {
        let src = r#"
import { initTRPC, TRPCError } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";

const t = initTRPC.context().create({ isDev: false });
const { router, procedure, middleware } = t;

const authMw = middleware(({ ctx, next }) => {
  if (!ctx.user) throw new TRPCError({ code: "UNAUTHORIZED", message: "no auth" });
  return next({ ctx: { role: "admin" } });
});

const authed = procedure.use(authMw);

const sub = router({
  me: authed.query(({ ctx }) => ({ user: ctx.user, role: ctx.role })),
});

const extra = router({
  add: procedure.input((v) => v).mutation(({ input }) => input.a + input.b),
});

const merged = t.mergeRouters(sub, extra);

const appRouter = router({
  ping: procedure.query(() => "pong"),
  api: merged,
});

export default {
  fetch(req) {
    return fetchRequestHandler({
      endpoint: "/trpc",
      req,
      router: appRouter,
      createContext: ({ req }) => ({ user: req.headers.get("x-user") }),
    });
  },
};
"#;
        let (out, res) = run_adapter(src, &CLOUDFLARE_WORKERD_V8);
        assert_eq!(res.compiled_sites, 1);
        assert!(res.erased_packages.contains("@trpc/server"));
        assert!(!out.contains("@trpc/server"));
        assert!(!out.contains("initTRPC"));
        assert!(!out.contains("fetchRequestHandler"));
        assert!(out.contains("__ak_trpc_handleFetch"));
        assert!(out.contains("__ak_trpc_runStages"));
        assert!(out.contains("__ak_trpc_parseInput"));
        assert!(out.contains("\"api.me\""));
        assert!(out.contains("\"api.add\""));
        assert!(out.contains("\"ping\""));
        assert!(res
            .diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::Compiled && d.code == "trpc.router.compiled"));

        // Verify output parses cleanly as valid ESM!
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &out, SourceType::mjs()).parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "generated JS has parse errors: {:?}\n{}",
            parsed.diagnostics,
            out
        );
    }

    #[test]
    fn compiles_caller_factory_and_target_int_switch_tables() {
        let mut entries = Vec::new();
        for i in 0..16 {
            entries.push(format!("p{i}: t.procedure.query(() => {i})"));
        }
        let src = format!(
            r#"
import {{ initTRPC }} from "@trpc/server";
const t = initTRPC.create({{ isDev: false }});
const appRouter = t.router({{ {} }});
export const createCaller = t.createCallerFactory(appRouter);
"#,
            entries.join(", ")
        );

        let (v8_out, v8_res) = run_adapter(&src, &CLOUDFLARE_WORKERD_V8);
        assert_eq!(v8_res.compiled_sites, 1);
        assert!(v8_out.contains("new Map(["));
        assert!(v8_out.contains("__ak_trpc_makeCaller"));

        let (bun_out, bun_res) = run_adapter(&src, &OVEN_BUN_JSC);
        assert_eq!(bun_res.compiled_sites, 1);
        assert!(bun_out.contains("switch (") && !bun_out.contains("new Map(["));
    }

    #[test]
    fn falls_back_with_diagnostic_on_unsupported_constructs() {
        let cases = [
            (
                "subscription",
                "trpc.unsupported_subscription",
                r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create({ isDev: false });
const r = t.router({ s: t.procedure.subscription(async function* () { yield 1; }) });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r }); } };
"#,
            ),
            (
                "transformer",
                "trpc.unsupported_transformer",
                r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create({ transformer: { serialize: (x) => x, deserialize: (x) => x } });
const r = t.router({ p: t.procedure.query(() => 1) });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r }); } };
"#,
            ),
            (
                "duplicate mergeRouters key",
                "trpc.duplicate_merge_key",
                r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create({ isDev: false });
const r1 = t.router({ shared: t.procedure.query(() => 1) });
const r2 = t.router({ shared: t.procedure.query(() => 2) });
const r = t.mergeRouters(r1, r2);
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r }); } };
"#,
            ),
            (
                "shadowed router param",
                "trpc.dynamic_consumer_router",
                r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create({ isDev: false });
const appRouter = t.router({ ping: t.procedure.query(() => "outer") });
function dispatch(req, appRouter) {
  return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter });
}
export default { fetch(req) { return dispatch(req, appRouter); } };
"#,
            ),
            (
                "mutable let router",
                "trpc.mutable_binding",
                r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create({ isDev: false });
let appRouter = t.router({ ping: t.procedure.query(() => "a") });
appRouter = t.router({ ping: t.procedure.query(() => "b") });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter }); } };
"#,
            ),
        ];

        for (name, expected_code, src) in cases {
            let (_out, res) = run_adapter(src, &GENERIC_ES_ANY);
            assert_eq!(res.compiled_sites, 0, "case {name} should fall back");
            assert!(res.edits.is_empty(), "case {name} should emit zero edits");
            assert!(
                res.diagnostics
                    .iter()
                    .any(|d| d.kind == DiagnosticKind::Fallback && d.code == expected_code),
                "case {name} expected diagnostic {expected_code}, got {:?}",
                res.diagnostics
            );
        }
    }

    #[test]
    fn compiles_minified_multi_var_bundle_through_full_opt_pipeline() {
        // Simulates esbuild --minify output for @trpc/server + user app
        let bundled = r#"
var S=class extends Error{constructor(e){super(e.message);this.name="TRPCError";this.code=e.code}};
var je=new class e{context(){return new e}meta(){return new e}create(r){if(!1)throw new Error("You're trying to use @trpc/server in a non-server environment.");return{procedure:{},middleware(){},router(){},mergeRouters(){},createCallerFactory(){}}}}();
async function Br(e){let r=new Headers;e.createContext;e.responseMeta;e.onError;return e.endpoint}
var Ke=je.context().create({isDev:!1}),rn=Ke.router({ping:Ke.procedure.query(()=>"pong"),fail:Ke.procedure.query(()=>{throw new S({code:"BAD_REQUEST",message:"bad"})})}),Bn={fetch(e){return Br({endpoint:"/trpc",req:e,router:rn})}};
export{Bn as default};
"#;
        let trpc = TrpcAdapter;
        let adapters: Vec<&dyn BundleAdapter> = vec![&trpc];
        let res = compile_bundle(
            bundled,
            &adapters,
            &CompileOptions {
                file_path: "worker.mjs",
                source_map_json: None,
                target: CLOUDFLARE_WORKERD_V8,
                enable_adapters: true,
                enable_const_fold: true,
                minify: true,
                compute_gzip_stats: false,
            },
        )
        .expect("compile_bundle should succeed");

        assert_eq!(res.stats.adapter_sites, 1);
        assert!(res
            .stats
            .erased_packages
            .contains(&"@trpc/server".to_string()));
        assert!(!res.code.contains("You're trying to use @trpc/server"));
        assert!(!res.code.contains("responseMeta"));
        assert!(
            res.code.contains("pong"),
            "missing pong in:\n{}",
            res.code
        );

        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &res.code, SourceType::mjs()).parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "minified output has parse errors: {:?}\n{}",
            parsed.diagnostics,
            res.code
        );
    }
}
