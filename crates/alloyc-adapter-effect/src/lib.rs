//! Post-bundle EffectTS (v4 & v3) AOT compiler adapter (`EffectAdapter`).
//!
//! Keeps ALL Effect IR (`ir`), CPS generator erasure (`cps`), Effect Schema v4 (`schema_v4`),
//! post-bundle AST analysis (`analyze`), and JS lowering (`codegen`) strictly inside this crate.

pub mod analyze;
pub mod codegen;
pub mod cps;
pub mod ir;
pub mod schema_v4;

use crate::analyze::{
    analyze_effect_expr, analyze_gen_body, analyze_layer_expr, collect_free_refs_stmt,
    extend_shadowed_params, extend_shadowed_stmts, extract_arrow_body_expr, extract_fn_body_expr,
    match_service_class, match_tagged_error_class, try_analyze_match_call, unwrap_parens,
    AnalysisEnv, AnalyzeExtra, CompiledHelper, EffectBundleMap, EffectNamespace,
    ManagedRuntimeInfo,
};
use crate::codegen::{
    emit_effect_body, emit_effect_thunk, emit_inline_runtime_decls, emit_managed_runtime_init,
    emit_match_expr, CodegenContext, RuntimeNames,
};
use crate::cps::try_emit_cps_gen_body;
use crate::ir::{EffectIr, RuntimeKey, UnsupportedEffect};
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter, Diagnostic};
use alloyc_mir::{apply_text_edits, pick_safe_prefix, TextEdit};
use oxc_ast::ast::{
    ArrowFunctionBody, BindingPattern, CallExpression, Declaration, Expression, FunctionBody,
    Statement, VariableDeclarator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use rustc_hash::{FxHashMap, FxHashSet};

/// Post-bundle Effect v4/v3 adapter implementing `alloyc_adapter::BundleAdapter`.
pub struct EffectAdapter;

/// Library declaration markers for `alloyc-opt` dead-library erasure.
const EFFECT_DECL_MARKERS: &[&str] = &[
    "~effect/Effect",
    "~effect/Exit",
    "~effect/Fiber",
    "~effect/Context",
    "~effect/Layer",
    "~effect/ManagedRuntime",
    "~effect/Schema",
    "~effect/Data",
    "~effect/Match",
    "~effect/Cause",
    "~effect/Pipeable",
    "~effect/Equal",
    "~effect/Hash",
    "effect/Fiber/currentFiber",
    "effect/ManagedRuntime/",
    "effect/schema/",
];

/// Library init markers for `alloyc-opt` dead-library erasure.
const EFFECT_INIT_MARKERS: &[&str] = &[
    "~effect/",
    "effect/Fiber/",
    "effect/ManagedRuntime/",
    "effect/schema/",
    "\"partsUtc\"",
];

impl BundleAdapter for EffectAdapter {
    fn name(&self) -> &'static str {
        "effect"
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let bundle_map = EffectBundleMap::detect(ctx.program, ctx.source, ctx.provenance);
        if !bundle_map.has_effect {
            return AdapterResult::default();
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_ef");
        let rt = RuntimeNames::with_prefix(&prefix);
        let mut cg = CodegenContext::new(rt, format!("{prefix}env"));
        let mut top_env = AnalysisEnv::new(ctx.source, &bundle_map);

        let user_uses_equal_hash = check_user_uses_equal_hash(ctx.program, &bundle_map);
        let user_may_construct_die = check_user_may_construct_die(ctx.program, ctx.source, &bundle_map);

        // Pass 1: Register top-level & function-scoped user declarations
        let mut decl_state = DeclRegistrationState::default();
        register_top_level_decls(
            ctx.program,
            &mut top_env,
            &mut cg,
            &prefix,
            user_uses_equal_hash,
            &mut decl_state,
        );

        let mut fn_envs: FxHashMap<(u32, u32), AnalysisEnv<'_>> = FxHashMap::default();
        let mut fn_local_names: FxHashMap<(u32, u32), FxHashSet<String>> = FxHashMap::default();
        register_nested_fn_decls(
            ctx.program,
            &top_env,
            &mut cg,
            &prefix,
            &mut fn_envs,
            &mut fn_local_names,
            &mut decl_state,
        );

        // Pass 2 & 3: Walk user statements and lower every boundary call site directly
        let native_effect_ns = bundle_map
            .first_ns_name(EffectNamespace::Effect)
            .map(str::to_string);
        let mut edits: Vec<TextEdit> = Vec::new();
        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        let mut compiled_sites = 0usize;
        let mut fallback_count = 0usize;

        {
            let mut lowerer = BoundaryCallLowerer {
                top_env: &mut top_env,
                fn_envs: &mut fn_envs,
                fn_local_names: &fn_local_names,
                prunable_top_names: &decl_state.prunable_top_names,
                cg: &mut cg,
                prefix: &prefix,
                native_effect_ns: native_effect_ns.as_deref(),
                user_may_construct_die,
                shadowed_stack: vec![FxHashSet::default()],
                owner_fn_stack: Vec::new(),
                covered_spans: Vec::new(),
                edits: &mut edits,
                diagnostics: &mut diagnostics,
                compiled_sites: &mut compiled_sites,
                fallback_count: &mut fallback_count,
            };
            for (idx, stmt) in ctx.program.body.iter().enumerate() {
                if bundle_map.lib_stmts.contains(&idx) {
                    continue;
                }
                lowerer.visit_statement(stmt);
            }
        }

        if compiled_sites == 0 {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        // Pass 4: Compute which local compiled helpers are referenced, prune any TaggedError
        // classes referenced in uncompiled user code (e.g. `export function make() { return new Local({}); }`
        // where external `Effect.gen` expects native `YieldableError` `[Symbol.iterator]`),
        // then check full-erasure safety.
        let needed_local_cnames = compute_needed_local_cnames(&decl_state.local_decls, &edits);
        prune_escaping_tagged_errors(ctx.program, &bundle_map, &edits, &mut decl_state);

        let all_effect_user_refs_eliminated = fallback_count == 0
            && !has_surviving_effect_ns_refs(
                ctx.program,
                &bundle_map,
                &edits,
                &decl_state,
                &needed_local_cnames,
            );

        apply_local_decl_edits(
            &decl_state.local_decls,
            all_effect_user_refs_eliminated,
            &needed_local_cnames,
            &mut edits,
        );

        if all_effect_user_refs_eliminated {
            for te in &decl_state.candidate_tagged_errors {
                if !overlaps_any(&edits, te.start, te.end) {
                    let fn_name = cg.use_rt(RuntimeKey::TaggedError);
                    let tag_lit = serde_json::to_string(&te.tag).unwrap_or_else(|_| "\"\"".to_string());
                    edits.push(TextEdit::new(te.start, te.end, format!("{fn_name}({tag_lit})")));
                    compiled_sites += 1;
                    diagnostics.push(Diagnostic::compiled(
                        "effect",
                        "effect.tagged_error.compiled",
                        format!("Lowered Data.TaggedError(\"{}\") to zero-dep Error subclass", te.tag),
                        Some((te.start, te.end)),
                    ));
                }
            }
            for pe in &decl_state.prunable_top_edits {
                if !overlaps_any(&edits, pe.start, pe.end) {
                    edits.push(TextEdit::new(pe.start, pe.end, pe.replacement.clone()));
                }
            }
        }

        // Pass 5: Build preamble (only referenced helpers + ManagedRuntimes + minimal inline runtime)
        let preview = apply_text_edits(ctx.source, &edits);
        let preamble = build_preamble(&preview, &top_env, &mut cg);
        if !preamble.is_empty() {
            edits.push(TextEdit::insert(0, format!("{preamble}\n")));
        }

        // Pass 6: Mark `effect` for full dead-library erasure only when 100% of user refs are gone
        let mut erased_packages = FxHashSet::default();
        let mut erasure_init_markers = Vec::new();
        let mut erasure_decl_markers = Vec::new();

        let preamble_uses_effect_import = if all_effect_user_refs_eliminated && !preamble.is_empty()
        {
            let mut preamble_idents = FxHashSet::default();
            collect_js_free_ident_tokens(&preamble, &mut preamble_idents);
            preamble_idents.iter().any(|id| {
                bundle_map.bindings.contains_key(id)
                    || bundle_map.fiber_ambient.contains(id)
                    || bundle_map.equal_hash.contains(id)
                    || bundle_map.all_effect_imports.contains(id)
            })
        } else {
            false
        };

        if all_effect_user_refs_eliminated
            && !preamble_uses_effect_import
            && !bundle_map.has_side_effect_import
        {
            // Delete every unreachable `effect` library statement (including minified IIFE/dual
            // bindings and init mutations) while preserving any shared bundler helper still
            // referenced by surviving user code or exports.
            let dead_lib = compute_unreachable_effect_lib_stmts(
                ctx.program,
                &bundle_map,
                &edits,
                &preamble,
            );
            for idx in dead_lib {
                let sp = ctx.program.body[idx].span();
                let (s, e) = (sp.start as usize, sp.end as usize);
                if !overlaps_any(&edits, s, e) {
                    edits.push(TextEdit::delete(s, e));
                }
            }
            strip_effect_banner_comments(ctx.source, &mut edits);
            for stmt in &ctx.program.body {
                if let Statement::ImportDeclaration(imp) = stmt {
                    if let Some(spec) = imp.source.value.as_str() {
                        if spec == "effect"
                            || spec == "effect/testing"
                            || spec.starts_with("effect/")
                        {
                            let sp = stmt.span();
                            edits.push(TextEdit::delete(sp.start as usize, sp.end as usize));
                        }
                    }
                }
            }
            erased_packages.insert("effect".to_string());
            erasure_init_markers.extend_from_slice(EFFECT_INIT_MARKERS);
            erasure_decl_markers.extend_from_slice(EFFECT_DECL_MARKERS);
            diagnostics.push(Diagnostic::compiled(
                "effect",
                "effect.runtime.erased",
                format!("Compiled {compiled_sites} Effect site(s); marked `effect` runtime for erasure"),
                None,
            ));
        } else if fallback_count > 0 {
            diagnostics.push(Diagnostic::warning(
                "effect",
                "effect.hybrid.partial",
                format!(
                    "Compiled {compiled_sites} Effect site(s) with {fallback_count} fallback(s); keeping `effect` runtime for hybrid execution"
                ),
                None,
            ));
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

// ──────────────────────────────────────────────────────────────────────────────
// Pass 1: Declaration Registration (Top-Level + Function-Local)
// ──────────────────────────────────────────────────────────────────────────────

struct CandidateTaggedError {
    class_name: String,
    decl_start: usize,
    decl_end: usize,
    start: usize,
    end: usize,
    tag: String,
}

struct PrunableEdit {
    start: usize,
    end: usize,
    replacement: String,
}

struct LocalDeclEdit {
    declarator_start: usize,
    declarator_end: usize,
    init_start: usize,
    init_end: usize,
    stmt_start: usize,
    stmt_end: usize,
    is_single_decl: bool,
    compiled_name: Option<String>,
    compiled_init_expr: Option<String>,
}

#[derive(Default)]
struct DeclRegistrationState {
    candidate_tagged_errors: Vec<CandidateTaggedError>,
    prunable_top_names: FxHashSet<String>,
    prunable_top_edits: Vec<PrunableEdit>,
    local_decls: Vec<LocalDeclEdit>,
}

fn check_user_uses_equal_hash(program: &oxc_ast::ast::Program<'_>, map: &EffectBundleMap) -> bool {
    if map.equal_hash.is_empty() {
        return false;
    }
    for (idx, stmt) in program.body.iter().enumerate() {
        if map.lib_stmts.contains(&idx) || matches!(stmt, Statement::ImportDeclaration(_)) {
            continue;
        }
        let refs = collect_free_refs_stmt(stmt);
        if refs.iter().any(|r| map.equal_hash.contains(r)) {
            return true;
        }
    }
    false
}

fn check_user_may_construct_die(
    program: &oxc_ast::ast::Program<'_>,
    source: &str,
    map: &EffectBundleMap,
) -> bool {
    for (idx, stmt) in program.body.iter().enumerate() {
        if map.lib_stmts.contains(&idx) {
            continue;
        }
        let sp = stmt.span();
        let txt = &source[sp.start as usize..sp.end as usize];
        if txt.contains("die")
            || txt.contains("dieSync")
            || txt.contains("orDie")
            || txt.contains("orDieWith")
        {
            return true;
        }
    }
    false
}

fn register_top_level_decls<'a>(
    program: &'a oxc_ast::ast::Program<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    user_uses_equal_hash: bool,
    state: &mut DeclRegistrationState,
) {
    let empty_sh = FxHashSet::default();
    for (idx, stmt) in program.body.iter().enumerate() {
        if env.bundle_map.lib_stmts.contains(&idx) {
            continue;
        }
        match stmt {
            Statement::ClassDeclaration(cls) => {
                register_class_decl(cls, false, stmt.span(), env, user_uses_equal_hash, state);
            }
            Statement::VariableDeclaration(vd) => {
                register_top_var_decl(vd, false, env, cg, prefix, &empty_sh, user_uses_equal_hash, state);
            }
            Statement::FunctionDeclaration(f) => {
                register_top_fn_decl(f, false, stmt.span(), env, cg, prefix, &empty_sh, state);
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::ClassDeclaration(cls) => {
                    register_class_decl(cls, true, stmt.span(), env, user_uses_equal_hash, state);
                }
                Declaration::VariableDeclaration(vd) => {
                    register_top_var_decl(
                        vd,
                        true,
                        env,
                        cg,
                        prefix,
                        &empty_sh,
                        user_uses_equal_hash,
                        state,
                    );
                }
                Declaration::FunctionDeclaration(f) => {
                    register_top_fn_decl(f, true, stmt.span(), env, cg, prefix, &empty_sh, state);
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn register_class_decl<'a>(
    cls: &'a oxc_ast::ast::Class<'a>,
    exported_stmt: bool,
    stmt_span: Span,
    env: &mut AnalysisEnv<'a>,
    user_uses_equal_hash: bool,
    state: &mut DeclRegistrationState,
) {
    let Some(id) = &cls.id else {
        return;
    };
    let name = id.name.as_str();
    let is_exported = exported_stmt || env.bundle_map.exported_names.contains(name);
    if let Some(tag) = match_service_class(cls, name, env) {
        env.services.insert(name.to_string(), tag);
        if !is_exported {
            state.prunable_top_names.insert(name.to_string());
            state.prunable_top_edits.push(PrunableEdit {
                start: stmt_span.start as usize,
                end: stmt_span.end as usize,
                replacement: String::new(),
            });
        }
        return;
    }
    if !is_exported && !user_uses_equal_hash {
        if let Some((tag, super_span)) = match_tagged_error_class(cls, env) {
            state.candidate_tagged_errors.push(CandidateTaggedError {
                class_name: name.to_string(),
                decl_start: stmt_span.start as usize,
                decl_end: stmt_span.end as usize,
                start: super_span.start as usize,
                end: super_span.end as usize,
                tag,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn register_top_var_decl<'a>(
    vd: &'a oxc_ast::ast::VariableDeclaration<'a>,
    exported_stmt: bool,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    shadowed: &FxHashSet<String>,
    user_uses_equal_hash: bool,
    state: &mut DeclRegistrationState,
) {
    let single = vd.declarations.len() == 1;
    for decl in &vd.declarations {
        let BindingPattern::BindingIdentifier(id) = &decl.id else {
            continue;
        };
        let Some(init) = &decl.init else {
            continue;
        };
        let name = id.name.as_str();
        let is_exported = exported_stmt || env.bundle_map.exported_names.contains(name);
        let init_u = unwrap_parens(init);
        let prune_edit = |state: &mut DeclRegistrationState| {
            if !is_exported {
                state.prunable_top_names.insert(name.to_string());
                if single {
                    state.prunable_top_edits.push(PrunableEdit {
                        start: vd.span.start as usize,
                        end: vd.span.end as usize,
                        replacement: String::new(),
                    });
                } else {
                    state.prunable_top_edits.push(PrunableEdit {
                        start: init.span().start as usize,
                        end: init.span().end as usize,
                        replacement: "0".to_string(),
                    });
                }
            }
        };

        // 1. Class expression: `var Ul = class extends Be.Service()("Config") {}`
        if let Expression::ClassExpression(cls) = init_u {
            if let Some(tag) = match_service_class(cls, name, env) {
                env.services.insert(name.to_string(), tag);
                prune_edit(state);
                continue;
            }
            if !is_exported && !user_uses_equal_hash {
                if let Some((tag, super_span)) = match_tagged_error_class(cls, env) {
                    state.candidate_tagged_errors.push(CandidateTaggedError {
                        class_name: name.to_string(),
                        decl_start: decl.span.start as usize,
                        decl_end: decl.span.end as usize,
                        start: super_span.start as usize,
                        end: super_span.end as usize,
                        tag,
                    });
                    continue;
                }
            }
        }

        // 2. Schema binding
        if env.looks_like_schema_expr(init_u) {
            env.schema_exprs.insert(name.to_string(), init_u);
            prune_edit(state);
            continue;
        }

        // 3. ManagedRuntime.make(layer)
        if let Expression::CallExpression(call) = init_u {
            if env.is_ns_member(&call.callee, EffectNamespace::ManagedRuntime, "make", shadowed)
                && call.arguments.len() == 1
            {
                if let Some(layer_arg) = call.arguments[0].as_expression() {
                    if let Ok(layer_ir) = analyze_layer_expr(
                        layer_arg,
                        env,
                        cg,
                        shadowed,
                        &FxHashMap::default(),
                        None,
                    ) {
                        let provided = layer_ir.provided_tags();
                        let is_async_layer = layer_ir.caps().is_async;
                        let compiled_var = format!("{prefix}mrt_{name}");
                        env.managed_runtimes.insert(
                            name.to_string(),
                            ManagedRuntimeInfo {
                                layer: layer_ir,
                                provided,
                                is_async_layer,
                                compiled_var,
                            },
                        );
                        prune_edit(state);
                        continue;
                    }
                }
            }
        }

        // 4. Layer binding
        if let Ok(layer_ir) = analyze_layer_expr(
            init_u,
            env,
            cg,
            shadowed,
            &FxHashMap::default(),
            Some(name),
        ) {
            env.layers.insert(name.to_string(), layer_ir);
            prune_edit(state);
            continue;
        }

        // 5. Effect.fn / Effect.fnUntraced / Effect-returning helper / Effect thunk
        if let Some(helper) =
            try_analyze_helper_init(name, init_u, env, cg, shadowed, &format!("{prefix}fn_{name}"), &format!("{prefix}eff_{name}"))
        {
            env.helpers.insert(name.to_string(), helper);
            prune_edit(state);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn register_top_fn_decl<'a>(
    f: &'a oxc_ast::ast::Function<'a>,
    exported_stmt: bool,
    stmt_span: Span,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    shadowed: &FxHashSet<String>,
    state: &mut DeclRegistrationState,
) {
    if f.generator || f.r#async {
        return;
    }
    let Some(id) = &f.id else {
        return;
    };
    let Some(body) = &f.body else {
        return;
    };
    if body.statements.len() != 1 {
        return;
    }
    let Statement::ReturnStatement(ret) = &body.statements[0] else {
        return;
    };
    let Some(ret_expr) = &ret.argument else {
        return;
    };
    let name = id.name.as_str();
    let mut fn_sh = extend_shadowed_params(&f.params, shadowed);
    fn_sh.insert(name.to_string());
    let extra = AnalyzeExtra {
        disallow_self_name: Some(name.to_string()),
        ..AnalyzeExtra::default()
    };
    if let Ok(body_ir) =
        analyze_effect_expr(ret_expr, env, cg, &fn_sh, &FxHashMap::default(), &extra)
    {
        let params = f
            .params
            .items
            .iter()
            .map(|p| env.slice(p.pattern.span()).to_string())
            .collect();
        env.helpers.insert(
            name.to_string(),
            CompiledHelper {
                name: name.to_string(),
                compiled_name: format!("{prefix}fn_{name}"),
                params,
                body_ir,
                is_thunk: false,
            },
        );
        let is_exported = exported_stmt || env.bundle_map.exported_names.contains(name);
        if !is_exported {
            state.prunable_top_names.insert(name.to_string());
            state.prunable_top_edits.push(PrunableEdit {
                start: stmt_span.start as usize,
                end: stmt_span.end as usize,
                replacement: String::new(),
            });
        }
    }
}

fn try_analyze_helper_init<'a>(
    name: &str,
    init_u: &'a Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    fn_compiled_name: &str,
    thunk_compiled_name: &str,
) -> Option<CompiledHelper> {
    // 5a. Effect.fn("name")(function*(args){...}) / Effect.fnUntraced(function*(args){...})
    if let Some(gen_fn) = extract_effect_fn_gen(init_u, env, shadowed) {
        if let Some(body) = &gen_fn.body {
            let mut fn_sh = extend_shadowed_params(&gen_fn.params, shadowed);
            if let Some(id) = &gen_fn.id {
                fn_sh.insert(id.name.as_str().to_string());
            }
            let extra = AnalyzeExtra {
                disallow_self_name: Some(name.to_string()),
                ..AnalyzeExtra::default()
            };
            if let Ok(body_ir) = analyze_gen_body(
                &body.statements,
                env,
                cg,
                &fn_sh,
                &FxHashMap::default(),
                &extra,
            ) {
                let params = gen_fn
                    .params
                    .items
                    .iter()
                    .map(|p| env.slice(p.pattern.span()).to_string())
                    .collect();
                return Some(CompiledHelper {
                    name: name.to_string(),
                    compiled_name: fn_compiled_name.to_string(),
                    params,
                    body_ir,
                    is_thunk: false,
                });
            }
        }
    }

    // 5b. Effect-returning arrow / function expression
    let fn_parts: Option<(Vec<String>, &Expression<'a>, FxHashSet<String>)> = match init_u {
        Expression::ArrowFunctionExpression(arrow) if !arrow.r#async => {
            extract_arrow_body_expr(&arrow.body).map(|b| {
                let ps = arrow
                    .params
                    .items
                    .iter()
                    .map(|p| env.slice(p.pattern.span()).to_string())
                    .collect();
                (ps, b, extend_shadowed_params(&arrow.params, shadowed))
            })
        }
        Expression::FunctionExpression(f) if !f.r#async && !f.generator => {
            f.body.as_ref().and_then(|b| extract_fn_body_expr(b)).map(|b| {
                let ps = f
                    .params
                    .items
                    .iter()
                    .map(|p| env.slice(p.pattern.span()).to_string())
                    .collect();
                let mut sh = extend_shadowed_params(&f.params, shadowed);
                if let Some(id) = &f.id {
                    sh.insert(id.name.as_str().to_string());
                }
                (ps, b, sh)
            })
        }
        _ => None,
    };

    if let Some((params, body_expr, fn_sh)) = fn_parts {
        let extra = AnalyzeExtra {
            disallow_self_name: Some(name.to_string()),
            ..AnalyzeExtra::default()
        };
        if let Ok(body_ir) =
            analyze_effect_expr(body_expr, env, cg, &fn_sh, &FxHashMap::default(), &extra)
        {
            return Some(CompiledHelper {
                name: name.to_string(),
                compiled_name: fn_compiled_name.to_string(),
                params,
                body_ir,
                is_thunk: false,
            });
        }
    }

    // 5c. Lazy Effect thunk (`const inc = Effect.sync(...)`)
    // Audit #17 P0.9 (`e8`): `const a = Effect.succeed(++n)` evaluates `++n` EAGERLY ONCE at
    // declaration time in native Effect! Never lower a top-level value into a lazy re-evaluated
    // thunk if its IR contains non-literal eager `Succeed`/`Fail`/`Die` expressions.
    let extra = AnalyzeExtra {
        disallow_self_name: Some(name.to_string()),
        ..AnalyzeExtra::default()
    };
    if let Ok(body_ir) =
        analyze_effect_expr(init_u, env, cg, shadowed, &FxHashMap::default(), &extra)
        && !ir_has_non_literal_eager_value(&body_ir)
    {
        return Some(CompiledHelper {
            name: name.to_string(),
            compiled_name: thunk_compiled_name.to_string(),
            params: Vec::new(),
            body_ir,
            is_thunk: true,
        });
    }

    None
}

fn is_pure_literal_js(s: &str) -> bool {
    let t = s.trim();
    if matches!(t, "undefined" | "null" | "true" | "false" | "void 0") {
        return true;
    }
    if t.parse::<f64>().is_ok() {
        return true;
    }
    t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
        && !t[1..t.len() - 1].contains('\n')
}

fn ir_has_non_literal_eager_value(ir: &EffectIr) -> bool {
    use crate::ir::EffectKind;
    match &ir.kind {
        EffectKind::Succeed { expr }
        | EffectKind::Fail { expr }
        | EffectKind::Die { expr } => !is_pure_literal_js(expr),
        EffectKind::Map { inner, .. }
        | EffectKind::FlatMap { inner, .. }
        | EffectKind::Tap { inner, .. }
        | EffectKind::MapError { inner, .. }
        | EffectKind::MapBoth { inner, .. }
        | EffectKind::Match { inner, .. }
        | EffectKind::MatchEffect { inner, .. }
        | EffectKind::As { inner, .. }
        | EffectKind::Ignore { inner }
        | EffectKind::Flip { inner }
        | EffectKind::OrDie { inner, .. }
        | EffectKind::CatchAll { inner, .. }
        | EffectKind::CatchTag { inner, .. }
        | EffectKind::CatchTags { inner, .. }
        | EffectKind::CatchDefect { inner, .. }
        | EffectKind::CatchIf { inner, .. }
        | EffectKind::TapError { inner, .. }
        | EffectKind::Ensuring { inner, .. }
        | EffectKind::ExitWrap { inner }
        | EffectKind::Scoped { body: inner }
        | EffectKind::ProvideService { inner, .. }
        | EffectKind::ProvideLayer { inner, .. } => ir_has_non_literal_eager_value(inner),
        EffectKind::Zip { left, right, .. } => {
            ir_has_non_literal_eager_value(left) || ir_has_non_literal_eager_value(right)
        }
        EffectKind::All { items, .. } => items.iter().any(ir_has_non_literal_eager_value),
        EffectKind::AllRecord { entries, .. } => {
            entries.iter().any(|e| ir_has_non_literal_eager_value(&e.effect))
        }
        _ => false,
    }
}

fn extract_effect_fn_gen<'a>(
    expr: &'a Expression<'a>,
    env: &AnalysisEnv<'a>,
    shadowed: &FxHashSet<String>,
) -> Option<&'a oxc_ast::ast::Function<'a>> {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return None;
    };
    if call.arguments.len() != 1 {
        return None;
    }
    let is_fn_untraced = env.is_ns_member(&call.callee, EffectNamespace::Effect, "fnUntraced", shadowed)
        || env.is_ns_member(
            &call.callee,
            EffectNamespace::Effect,
            "fnUntracedEager",
            shadowed,
        );
    let is_named_fn = if let Expression::CallExpression(outer) = unwrap_parens(&call.callee) {
        env.is_ns_member(&outer.callee, EffectNamespace::Effect, "fn", shadowed)
    } else {
        false
    };
    if !is_fn_untraced && !is_named_fn {
        return None;
    }
    let Expression::FunctionExpression(f) =
        call.arguments[0].as_expression().map(unwrap_parens)?
    else {
        return None;
    };
    if f.generator {
        Some(f)
    } else {
        None
    }
}

fn register_nested_fn_decls<'a>(
    program: &'a oxc_ast::ast::Program<'a>,
    top_env: &AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    fn_envs: &mut FxHashMap<(u32, u32), AnalysisEnv<'a>>,
    fn_local_names: &mut FxHashMap<(u32, u32), FxHashSet<String>>,
    state: &mut DeclRegistrationState,
) {
    for (idx, stmt) in program.body.iter().enumerate() {
        if top_env.bundle_map.lib_stmts.contains(&idx) {
            continue;
        }
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(body) = &f.body {
                    let sh = extend_shadowed_params(&f.params, &FxHashSet::default());
                    register_fn_body_locals(body, top_env, cg, prefix, &sh, fn_envs, fn_local_names, state);
                }
            }
            Statement::ExportDeclaration(exp) => {
                if let Declaration::FunctionDeclaration(f) = &exp.declaration {
                    if let Some(body) = &f.body {
                        let sh = extend_shadowed_params(&f.params, &FxHashSet::default());
                        register_fn_body_locals(
                            body,
                            top_env,
                            cg,
                            prefix,
                            &sh,
                            fn_envs,
                            fn_local_names,
                            state,
                        );
                    }
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let Some(init) = &d.init {
                        register_expr_fn_locals(init, top_env, cg, prefix, fn_envs, fn_local_names, state);
                    }
                }
            }
            _ => {}
        }
    }
}

fn register_expr_fn_locals<'a>(
    expr: &'a Expression<'a>,
    top_env: &AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    fn_envs: &mut FxHashMap<(u32, u32), AnalysisEnv<'a>>,
    fn_local_names: &mut FxHashMap<(u32, u32), FxHashSet<String>>,
    state: &mut DeclRegistrationState,
) {
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(arrow) => {
            if let ArrowFunctionBody::FunctionBody(body) = &arrow.body {
                let sh = extend_shadowed_params(&arrow.params, &FxHashSet::default());
                register_fn_body_locals(
                    body,
                    top_env,
                    cg,
                    prefix,
                    &sh,
                    fn_envs,
                    fn_local_names,
                    state,
                );
            }
        }
        Expression::FunctionExpression(f) if !f.generator => {
            if let Some(body) = &f.body {
                let sh = extend_shadowed_params(&f.params, &FxHashSet::default());
                register_fn_body_locals(body, top_env, cg, prefix, &sh, fn_envs, fn_local_names, state);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn register_fn_body_locals<'a>(
    body: &'a FunctionBody<'a>,
    parent_env: &AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    shadowed: &FxHashSet<String>,
    fn_envs: &mut FxHashMap<(u32, u32), AnalysisEnv<'a>>,
    fn_local_names: &mut FxHashMap<(u32, u32), FxHashSet<String>>,
    state: &mut DeclRegistrationState,
) {
    let mut fn_env = parent_env.clone_for_fn();
    let mut local_names = FxHashSet::default();

    for stmt in &body.statements {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        let single = vd.declarations.len() == 1;
        for decl in &vd.declarations {
            register_local_var_declarator(
                decl,
                vd.span,
                single,
                &mut fn_env,
                cg,
                prefix,
                shadowed,
                &mut local_names,
                state,
            );
        }
    }

    let key = (body.span.start, body.span.end);
    fn_envs.insert(key, fn_env);
    fn_local_names.insert(key, local_names);
}

#[allow(clippy::too_many_arguments)]
fn register_local_var_declarator<'a>(
    decl: &'a VariableDeclarator<'a>,
    stmt_span: Span,
    is_single_decl: bool,
    fn_env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    shadowed: &FxHashSet<String>,
    local_names: &mut FxHashSet<String>,
    state: &mut DeclRegistrationState,
) {
    let BindingPattern::BindingIdentifier(id) = &decl.id else {
        return;
    };
    let Some(init) = &decl.init else {
        return;
    };
    let name = id.name.as_str();
    let init_u = unwrap_parens(init);
    let offset = decl.span.start;

    if fn_env.looks_like_schema_expr(init_u) {
        fn_env.schema_exprs.insert(name.to_string(), init_u);
        local_names.insert(name.to_string());
        state.local_decls.push(LocalDeclEdit {
            declarator_start: decl.span.start as usize,
            declarator_end: decl.span.end as usize,
            init_start: init.span().start as usize,
            init_end: init.span().end as usize,
            stmt_start: stmt_span.start as usize,
            stmt_end: stmt_span.end as usize,
            is_single_decl,
            compiled_name: None,
            compiled_init_expr: None,
        });
        return;
    }

    if let Ok(layer_ir) = analyze_layer_expr(
        init_u,
        fn_env,
        cg,
        shadowed,
        &FxHashMap::default(),
        Some(name),
    ) {
        fn_env.layers.insert(name.to_string(), layer_ir);
        local_names.insert(name.to_string());
        state.local_decls.push(LocalDeclEdit {
            declarator_start: decl.span.start as usize,
            declarator_end: decl.span.end as usize,
            init_start: init.span().start as usize,
            init_end: init.span().end as usize,
            stmt_start: stmt_span.start as usize,
            stmt_end: stmt_span.end as usize,
            is_single_decl,
            compiled_name: None,
            compiled_init_expr: None,
        });
        return;
    }

    let fn_cname = format!("{prefix}lfn_{name}_{offset}");
    let th_cname = format!("{prefix}leff_{name}_{offset}");
    if let Some(helper) =
        try_analyze_helper_init(name, init_u, fn_env, cg, shadowed, &fn_cname, &th_cname)
    {
        let compiled_name = helper.compiled_name.clone();
        let needs_env = !helper.body_ir.caps.services.is_empty();
        let async_kw = if helper.body_ir.caps.is_async {
            "async "
        } else {
            ""
        };
        let mut full_params = helper.params.clone();
        if needs_env {
            full_params.push(cg.env_var.clone());
        }
        let env_v = cg.env_var.clone();
        let body_js = emit_effect_body(&helper.body_ir, cg, &env_v);
        let init_expr = format!("{async_kw}({}) => {{\n{body_js}\n}}", full_params.join(", "));
        fn_env.helpers.insert(name.to_string(), helper);
        local_names.insert(name.to_string());
        state.local_decls.push(LocalDeclEdit {
            declarator_start: decl.span.start as usize,
            declarator_end: decl.span.end as usize,
            init_start: init.span().start as usize,
            init_end: init.span().end as usize,
            stmt_start: stmt_span.start as usize,
            stmt_end: stmt_span.end as usize,
            is_single_decl,
            compiled_name: Some(compiled_name),
            compiled_init_expr: Some(init_expr),
        });
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Pass 2: Boundary Call Site Collector
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundaryKind {
    RunSync,
    RunSyncExit,
    RunPromise,
    RunPromiseExit,
    MrtRunSync,
    MrtRunSyncExit,
    MrtRunPromise,
    MrtRunPromiseExit,
    ExitIsSuccess,
    ExitIsFailure,
    MatchExpr,
    SchemaDecodeSync,
    SchemaIs,
    SchemaStandardV1,
    FusedGen,
    FusedFnUntraced,
}

impl BoundaryKind {
    fn fallback_code(self) -> &'static str {
        match self {
            Self::RunSync | Self::RunSyncExit | Self::RunPromise | Self::RunPromiseExit => {
                "effect.runner.fallback"
            }
            Self::MrtRunSync
            | Self::MrtRunSyncExit
            | Self::MrtRunPromise
            | Self::MrtRunPromiseExit => "effect.managed_runtime.fallback",
            Self::ExitIsSuccess | Self::ExitIsFailure => "effect.exit.fallback",
            Self::MatchExpr => "effect.match.fallback",
            Self::SchemaDecodeSync | Self::SchemaIs | Self::SchemaStandardV1 => {
                "effect.schema.fallback"
            }
            Self::FusedGen | Self::FusedFnUntraced => "effect.gen.fallback",
        }
    }
}

struct BoundaryCallLowerer<'a, 'b> {
    top_env: &'b mut AnalysisEnv<'a>,
    fn_envs: &'b mut FxHashMap<(u32, u32), AnalysisEnv<'a>>,
    fn_local_names: &'b FxHashMap<(u32, u32), FxHashSet<String>>,
    prunable_top_names: &'b FxHashSet<String>,
    cg: &'b mut CodegenContext,
    prefix: &'b str,
    native_effect_ns: Option<&'b str>,
    user_may_construct_die: bool,
    shadowed_stack: Vec<FxHashSet<String>>,
    owner_fn_stack: Vec<(u32, u32)>,
    covered_spans: Vec<(u32, u32)>,
    edits: &'b mut Vec<TextEdit>,
    diagnostics: &'b mut Vec<Diagnostic>,
    compiled_sites: &'b mut usize,
    fallback_count: &'b mut usize,
}

impl<'a, 'b> BoundaryCallLowerer<'a, 'b> {
    fn cur_shadowed(&self) -> &FxHashSet<String> {
        self.shadowed_stack.last().expect("shadowed stack non-empty")
    }

    fn cur_env(&self) -> &AnalysisEnv<'a> {
        self.owner_fn_stack
            .last()
            .and_then(|k| self.fn_envs.get(k))
            .unwrap_or(self.top_env)
    }

    fn is_covered(&self, span: Span) -> bool {
        self.covered_spans
            .iter()
            .any(|&(s, e)| span.start >= s && span.end <= e)
    }

    fn is_prunable_var(&self, name: &str) -> bool {
        if self.prunable_top_names.contains(name) {
            return true;
        }
        self.owner_fn_stack
            .last()
            .and_then(|k| self.fn_local_names.get(k))
            .is_some_and(|set| set.contains(name))
    }

    fn record_lower(&mut self, kind: BoundaryKind, span: Span, res: Result<LoweredCall, UnsupportedEffect>) {
        match res {
            Ok(lowered) => {
                self.edits.push(lowered.edit);
                *self.compiled_sites += 1;
                self.diagnostics.push(Diagnostic::compiled(
                    "effect",
                    lowered.diag_code,
                    lowered.diag_msg,
                    Some((span.start as usize, span.end as usize)),
                ));
            }
            Err(err) => {
                let opportunistic = matches!(
                    kind,
                    BoundaryKind::FusedGen | BoundaryKind::FusedFnUntraced
                );
                if !opportunistic {
                    *self.fallback_count += 1;
                }
                self.diagnostics.push(Diagnostic::fallback(
                    "effect",
                    kind.fallback_code(),
                    err.reason,
                    Some((span.start as usize, span.end as usize)),
                ));
            }
        }
    }

    fn classify_call(&self, call: &CallExpression<'a>) -> Option<(BoundaryKind, Span, Option<String>)> {
        let env = self.cur_env();
        let sh = self.cur_shadowed();

        // 1. Effect.runSync / runSyncExit / runPromise / runPromiseExit
        if call.arguments.len() == 1 {
            if let Some(m) = env.get_ns_member(&call.callee, EffectNamespace::Effect, sh) {
                let kind = match m {
                    "runSync" => Some(BoundaryKind::RunSync),
                    "runSyncExit" => Some(BoundaryKind::RunSyncExit),
                    "runPromise" => Some(BoundaryKind::RunPromise),
                    "runPromiseExit" => Some(BoundaryKind::RunPromiseExit),
                    _ => None,
                };
                if let Some(k) = kind {
                    return Some((k, call.span, None));
                }
            }
        }

        // 2. ManagedRuntime runners: rt.runSync(eff), rt.runPromise(eff), ...
        if call.arguments.len() == 1 {
            if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
                if let Expression::Identifier(recv) = unwrap_parens(&me.object) {
                    let rname = recv.name.as_str();
                    if !sh.contains(rname) && env.managed_runtimes.contains_key(rname) {
                        let kind = match me.property.name.as_str() {
                            "runSync" => Some(BoundaryKind::MrtRunSync),
                            "runSyncExit" => Some(BoundaryKind::MrtRunSyncExit),
                            "runPromise" => Some(BoundaryKind::MrtRunPromise),
                            "runPromiseExit" => Some(BoundaryKind::MrtRunPromiseExit),
                            _ => None,
                        };
                        if let Some(k) = kind {
                            return Some((k, call.span, Some(rname.to_string())));
                        }
                    }
                }
            }
        }

        // 3. Exit.isSuccess / Exit.isFailure (D7-10: only cover callee span!)
        if call.arguments.len() == 1 {
            if let Some(m) = env.get_ns_member(&call.callee, EffectNamespace::Exit, sh) {
                let kind = match m {
                    "isSuccess" => Some(BoundaryKind::ExitIsSuccess),
                    "isFailure" => Some(BoundaryKind::ExitIsFailure),
                    _ => None,
                };
                if let Some(k) = kind {
                    return Some((k, call.callee.span(), None));
                }
            }
        }

        // 4. Schema.toStandardSchemaV1(S)
        if call.arguments.len() == 1
            && env.is_ns_member(&call.callee, EffectNamespace::Schema, "toStandardSchemaV1", sh)
        {
            return Some((BoundaryKind::SchemaStandardV1, call.span, None));
        }

        // 5. Schema.decodeUnknownSync(S)(raw) / Schema.is(S)(raw)
        if call.arguments.len() == 1 {
            if let Expression::CallExpression(outer) = unwrap_parens(&call.callee) {
                if outer.arguments.len() == 1 {
                    if let Some(m) = env.get_ns_member(&outer.callee, EffectNamespace::Schema, sh) {
                        let kind = match m {
                            "decodeUnknownSync" => Some(BoundaryKind::SchemaDecodeSync),
                            "is" => Some(BoundaryKind::SchemaIs),
                            _ => None,
                        };
                        if let Some(k) = kind {
                            return Some((k, call.span, None));
                        }
                    }
                }
            }
        }

        // 6. Match.value(x).pipe(...) / pipe(Match.value(x), ...)
        if is_match_call_candidate(call, env, sh) {
            return Some((BoundaryKind::MatchExpr, call.span, None));
        }

        // 7. Standalone Effect.gen(function*(){...}) & Effect.fnUntraced(function*(...){...})
        if self.native_effect_ns.is_some() && call.arguments.len() == 1 {
            if let Some(m) = env.get_ns_member(&call.callee, EffectNamespace::Effect, sh) {
                let is_gen = m == "gen";
                let is_fn_untraced = matches!(m, "fnUntraced" | "fnUntracedEager");
                if is_gen || is_fn_untraced {
                    if let Some(Expression::FunctionExpression(f)) =
                        call.arguments[0].as_expression().map(unwrap_parens)
                    {
                        if f.generator {
                            return Some((
                                if is_gen {
                                    BoundaryKind::FusedGen
                                } else {
                                    BoundaryKind::FusedFnUntraced
                                },
                                call.span,
                                None,
                            ));
                        }
                    }
                }
            }
        }
        None
    }
}

impl<'a, 'b> Visit<'a> for BoundaryCallLowerer<'a, 'b> {
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mut next = extend_shadowed_params(&func.params, self.cur_shadowed());
        if let Some(id) = &func.id {
            next.insert(id.name.as_str().to_string());
        }
        self.shadowed_stack.push(next);
        walk::walk_function(self, func, flags);
        self.shadowed_stack.pop();
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let next = extend_shadowed_params(&arrow.params, self.cur_shadowed());
        self.shadowed_stack.push(next);
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed_stack.pop();
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        let key = (body.span.start, body.span.end);
        let pushed_owner = self.fn_envs.contains_key(&key);
        if pushed_owner {
            self.owner_fn_stack.push(key);
        }
        let mut next = extend_shadowed_stmts(&body.statements, self.cur_shadowed());
        if let Some(locals) = self.fn_local_names.get(&key) {
            for name in locals {
                next.remove(name);
            }
        }
        self.shadowed_stack.push(next);
        walk::walk_function_body(self, body);
        self.shadowed_stack.pop();
        if pushed_owner {
            self.owner_fn_stack.pop();
        }
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let next = extend_shadowed_stmts(&block.body, self.cur_shadowed());
        self.shadowed_stack.push(next);
        walk::walk_block_statement(self, block);
        self.shadowed_stack.pop();
    }

    fn visit_variable_declarator(&mut self, decl: &VariableDeclarator<'a>) {
        if let BindingPattern::BindingIdentifier(id) = &decl.id {
            if self.is_prunable_var(id.name.as_str()) {
                return;
            }
        }
        walk::walk_variable_declarator(self, decl);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.is_covered(call.span) {
            return;
        }
        if let Some((kind, span, mrt_name)) = self.classify_call(call) {
            self.covered_spans.push((span.start, span.end));
            let sh = self.cur_shadowed().clone();
            let prefix = self.prefix;
            let native_effect_ns = self.native_effect_ns;
            let user_may_construct_die = self.user_may_construct_die;
            let owner_key = self.owner_fn_stack.last().copied();
            let env = match owner_key {
                Some(k) if self.fn_envs.contains_key(&k) => self.fn_envs.get_mut(&k).expect("key"),
                _ => self.top_env,
            };
            let res = lower_boundary_call(
                kind,
                span,
                call,
                &sh,
                mrt_name.as_deref(),
                env,
                self.cg,
                prefix,
                native_effect_ns,
                user_may_construct_die,
            );
            self.record_lower(kind, span, res);
            if matches!(kind, BoundaryKind::ExitIsSuccess | BoundaryKind::ExitIsFailure) {
                self.visit_argument(&call.arguments[0]);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

fn is_match_call_candidate(
    call: &CallExpression<'_>,
    env: &AnalysisEnv<'_>,
    sh: &FxHashSet<String>,
) -> bool {
    if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
        if me.property.name.as_str() == "pipe" {
            if let Expression::CallExpression(base) = unwrap_parens(&me.object) {
                return env.is_ns_member(&base.callee, EffectNamespace::Match, "value", sh);
            }
        }
    }
    if env.is_pipe_ident(&call.callee, sh) && call.arguments.len() >= 2 {
        if let Some(Expression::CallExpression(base)) =
            call.arguments[0].as_expression().map(unwrap_parens)
        {
            return env.is_ns_member(&base.callee, EffectNamespace::Match, "value", sh);
        }
    }
    false
}

// ──────────────────────────────────────────────────────────────────────────────
// Pass 3: Lowering Boundary Calls
// ──────────────────────────────────────────────────────────────────────────────

struct LoweredCall {
    edit: TextEdit,
    diag_code: &'static str,
    diag_msg: String,
}

#[allow(clippy::too_many_arguments)]
fn lower_boundary_call<'c, 'a>(
    kind: BoundaryKind,
    span: Span,
    call: &'c CallExpression<'a>,
    shadowed: &FxHashSet<String>,
    mrt_name: Option<&str>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    native_effect_ns: Option<&str>,
    user_may_construct_die: bool,
) -> Result<LoweredCall, UnsupportedEffect> {
    match kind {
        BoundaryKind::ExitIsSuccess => {
            let fn_name = cg.use_rt(RuntimeKey::ExitIsSuccess);
            Ok(LoweredCall {
                edit: TextEdit::new(span.start as usize, span.end as usize, fn_name),
                diag_code: "effect.exit.compiled",
                diag_msg: "Compiled Exit.isSuccess".to_string(),
            })
        }
        BoundaryKind::ExitIsFailure => {
            let fn_name = cg.use_rt(RuntimeKey::ExitIsFailure);
            Ok(LoweredCall {
                edit: TextEdit::new(span.start as usize, span.end as usize, fn_name),
                diag_code: "effect.exit.compiled",
                diag_msg: "Compiled Exit.isFailure".to_string(),
            })
        }
        BoundaryKind::MatchExpr => lower_match_call(span, call, shadowed, env, cg),
        BoundaryKind::SchemaDecodeSync => lower_schema_decode_sync(span, call, env, cg),
        BoundaryKind::SchemaIs => lower_schema_is(span, call, env, cg),
        BoundaryKind::SchemaStandardV1 => lower_schema_standard_v1(span, call, env, cg),
        BoundaryKind::FusedGen => lower_fused_gen(span, call, shadowed, env, cg, native_effect_ns),
        BoundaryKind::FusedFnUntraced => {
            lower_fused_fn_untraced(span, call, shadowed, env, cg, native_effect_ns)
        }
        BoundaryKind::MrtRunSync
        | BoundaryKind::MrtRunSyncExit
        | BoundaryKind::MrtRunPromise
        | BoundaryKind::MrtRunPromiseExit => lower_mrt_runner(
            kind,
            span,
            call,
            shadowed,
            mrt_name,
            env,
            cg,
            prefix,
            user_may_construct_die,
        ),
        BoundaryKind::RunSync
        | BoundaryKind::RunSyncExit
        | BoundaryKind::RunPromise
        | BoundaryKind::RunPromiseExit => {
            lower_effect_runner(kind, span, call, shadowed, env, cg, user_may_construct_die)
        }
    }
}

fn lower_match_call<'c, 'a>(
    span: Span,
    call: &'c CallExpression<'a>,
    shadowed: &FxHashSet<String>,
    env: &AnalysisEnv<'a>,
    cg: &mut CodegenContext,
) -> Result<LoweredCall, UnsupportedEffect> {
    let m_ir = try_analyze_match_call(call, env, shadowed)
        .ok_or_else(|| UnsupportedEffect::new("Unsupported Match expression"))?;
    let replacement = emit_match_expr(&m_ir, cg);
    Ok(LoweredCall {
        edit: TextEdit::new(span.start as usize, span.end as usize, replacement),
        diag_code: "effect.match.compiled",
        diag_msg: "Compiled Match.value switch".to_string(),
    })
}

fn lower_schema_decode_sync<'c, 'a>(
    span: Span,
    call: &'c CallExpression<'a>,
    env: &AnalysisEnv<'a>,
    cg: &mut CodegenContext,
) -> Result<LoweredCall, UnsupportedEffect> {
    let Expression::CallExpression(outer) = unwrap_parens(&call.callee) else {
        return Err(UnsupportedEffect::new("Invalid Schema.decodeUnknownSync call"));
    };
    let schema_arg = outer
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .ok_or_else(|| UnsupportedEffect::new("Missing schema argument"))?;
    let input_arg = call
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .ok_or_else(|| UnsupportedEffect::new("Missing input argument"))?;
    let validator = env.compile_schema_expr(schema_arg, cg, true, false)?;
    let input_txt = env.slice(input_arg.span());
    Ok(LoweredCall {
        edit: TextEdit::new(
            span.start as usize,
            span.end as usize,
            format!("({validator})({input_txt})"),
        ),
        diag_code: "effect.schema.compiled",
        diag_msg: "Compiled Schema.decodeUnknownSync".to_string(),
    })
}

fn lower_schema_is<'c, 'a>(
    span: Span,
    call: &'c CallExpression<'a>,
    env: &AnalysisEnv<'a>,
    cg: &mut CodegenContext,
) -> Result<LoweredCall, UnsupportedEffect> {
    let Expression::CallExpression(outer) = unwrap_parens(&call.callee) else {
        return Err(UnsupportedEffect::new("Invalid Schema.is call"));
    };
    let schema_arg = outer
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .ok_or_else(|| UnsupportedEffect::new("Missing schema argument"))?;
    let input_arg = call
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .ok_or_else(|| UnsupportedEffect::new("Missing input argument"))?;
    let validator = env.compile_schema_expr(schema_arg, cg, false, true)?;
    let is_fail = cg.use_rt(RuntimeKey::IsFail);
    let input_txt = env.slice(input_arg.span());
    Ok(LoweredCall {
        edit: TextEdit::new(
            span.start as usize,
            span.end as usize,
            format!("(!{is_fail}(({validator})({input_txt})))"),
        ),
        diag_code: "effect.schema.compiled",
        diag_msg: "Compiled Schema.is predicate".to_string(),
    })
}

fn lower_schema_standard_v1<'c, 'a>(
    span: Span,
    call: &'c CallExpression<'a>,
    env: &AnalysisEnv<'a>,
    cg: &mut CodegenContext,
) -> Result<LoweredCall, UnsupportedEffect> {
    let schema_arg = call
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .ok_or_else(|| UnsupportedEffect::new("Missing schema argument"))?;
    let validator = env.compile_schema_expr(schema_arg, cg, false, false)?;
    let mk_std = cg.use_rt(RuntimeKey::MakeStandardSchema);
    Ok(LoweredCall {
        edit: TextEdit::new(
            span.start as usize,
            span.end as usize,
            format!("{mk_std}({validator})"),
        ),
        diag_code: "effect.schema.compiled",
        diag_msg: "Compiled Schema.toStandardSchemaV1".to_string(),
    })
}

fn lower_fused_gen<'c, 'a>(
    span: Span,
    call: &'c CallExpression<'a>,
    shadowed: &FxHashSet<String>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    native_effect_ns: Option<&str>,
) -> Result<LoweredCall, UnsupportedEffect> {
    let ns = native_effect_ns.ok_or_else(|| UnsupportedEffect::new("No Effect namespace"))?;
    let Some(Expression::FunctionExpression(gen_fn)) =
        call.arguments[0].as_expression().map(unwrap_parens)
    else {
        return Err(UnsupportedEffect::new("Expected generator function*"));
    };
    let body = gen_fn
        .body
        .as_ref()
        .ok_or_else(|| UnsupportedEffect::new("Generator missing body"))?;
    let (expr, diag_code) = fuse_or_cps_generator(gen_fn, body, env, cg, shadowed, ns)?;
    Ok(LoweredCall {
        edit: TextEdit::new(span.start as usize, span.end as usize, expr),
        diag_code,
        diag_msg: "Erased standalone Effect.gen generator".to_string(),
    })
}

fn lower_fused_fn_untraced<'c, 'a>(
    span: Span,
    call: &'c CallExpression<'a>,
    shadowed: &FxHashSet<String>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    native_effect_ns: Option<&str>,
) -> Result<LoweredCall, UnsupportedEffect> {
    let ns = native_effect_ns.ok_or_else(|| UnsupportedEffect::new("No Effect namespace"))?;
    let Some(Expression::FunctionExpression(gen_fn)) =
        call.arguments[0].as_expression().map(unwrap_parens)
    else {
        return Err(UnsupportedEffect::new("Expected generator function*"));
    };
    let body = gen_fn
        .body
        .as_ref()
        .ok_or_else(|| UnsupportedEffect::new("Generator missing body"))?;
    let (eff_expr, diag_code) = fuse_or_cps_generator(gen_fn, body, env, cg, shadowed, ns)?;
    let params_text = env.slice(gen_fn.params.span);
    Ok(LoweredCall {
        edit: TextEdit::new(
            span.start as usize,
            span.end as usize,
            format!("({params_text} => {eff_expr})"),
        ),
        diag_code,
        diag_msg: "Erased standalone Effect.fnUntraced generator".to_string(),
    })
}

fn fuse_or_cps_generator<'c, 'a>(
    gen_fn: &'c oxc_ast::ast::Function<'a>,
    body: &'c FunctionBody<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    ns: &str,
) -> Result<(String, &'static str), UnsupportedEffect> {
    let body_text = env.slice(body.span);
    if !body_text.contains("this") {
        let mut fn_sh = extend_shadowed_params(&gen_fn.params, shadowed);
        if let Some(id) = &gen_fn.id {
            fn_sh.insert(id.name.as_str().to_string());
        }
        if let Ok(eff_ir) = analyze_gen_body(
            &body.statements,
            env,
            cg,
            &fn_sh,
            &FxHashMap::default(),
            &AnalyzeExtra::default(),
        ) {
            let native_exit = env
                .bundle_map
                .first_ns_name(EffectNamespace::Exit)
                .filter(|exit_ns| !fn_sh.contains(*exit_ns))
                .map(str::to_string);
            let needs_native_exit = eff_ir.needs_native_exit();
            if !eff_ir.caps.is_async
                && eff_ir.caps.services.is_empty()
                && !eff_ir.caps.needs_scope
                && (!needs_native_exit || native_exit.is_some())
            {
                let prev_exit = std::mem::replace(&mut cg.native_exit_ns, native_exit);
                let env_v = cg.env_var.clone();
                let body_js = emit_effect_body(&eff_ir, cg, &env_v);
                cg.native_exit_ns = prev_exit;
                let expr = if !eff_ir.caps.can_fail && !eff_ir.caps.can_die {
                    format!("{ns}.sync(() => {{\n{body_js}\n}})")
                } else if !eff_ir.caps.can_fail {
                    let ud = cg.use_rt(RuntimeKey::UnwrapDie);
                    format!(
                        "{ns}.suspend(() => {{ try {{ return {ns}.succeed((() => {{\n{body_js}\n}})()); }} catch (__ak_d) {{ return {ns}.die({ud}(__ak_d)); }} }})"
                    )
                } else {
                    let is_fail = cg.use_rt(RuntimeKey::IsFail);
                    let ud = cg.use_rt(RuntimeKey::UnwrapDie);
                    format!(
                        "{ns}.suspend(() => {{ let __ak_r; try {{ __ak_r = (() => {{\n{body_js}\n}})(); }} catch (__ak_d) {{ return {ns}.die({ud}(__ak_d)); }} return {is_fail}(__ak_r) ? {ns}.fail(__ak_r.e) : {ns}.succeed(__ak_r); }})"
                    )
                };
                return Ok((expr, "effect.gen.fused"));
            }
        }
    }

    // Tier 2: CPS generator erasure
    if let Some(cps_expr) = try_emit_cps_gen_body(&body.statements, env.source, ns) {
        return Ok((cps_expr, "effect.gen.cps"));
    }

    Err(UnsupportedEffect::new(
        "Effect.gen requires native generator",
    ))
}

#[allow(clippy::too_many_arguments)]
fn lower_mrt_runner<'c, 'a>(
    kind: BoundaryKind,
    span: Span,
    call: &'c CallExpression<'a>,
    shadowed: &FxHashSet<String>,
    mrt_name: Option<&str>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    prefix: &str,
    user_may_construct_die: bool,
) -> Result<LoweredCall, UnsupportedEffect> {
    let mrt_name =
        mrt_name.ok_or_else(|| UnsupportedEffect::new("Missing ManagedRuntime name"))?;
    let mrt = env
        .managed_runtimes
        .get(mrt_name)
        .cloned()
        .ok_or_else(|| UnsupportedEffect::new("Unknown ManagedRuntime"))?;
    let eff_arg = call
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .ok_or_else(|| UnsupportedEffect::new("Missing ManagedRuntime effect arg"))?;
    let eff_ir = analyze_effect_expr(
        eff_arg,
        env,
        cg,
        shadowed,
        &FxHashMap::default(),
        &AnalyzeExtra::default(),
    )?;
    if eff_ir.caps.needs_scope {
        return Err(UnsupportedEffect::new(format!(
            "Unprovided Scope in ManagedRuntime {mrt_name}"
        )));
    }
    for req in &eff_ir.caps.services {
        if !mrt.provided.contains(req) {
            return Err(UnsupportedEffect::new(format!(
                "Unprovided service {req} in ManagedRuntime {mrt_name}"
            )));
        }
    }
    let is_sync = matches!(kind, BoundaryKind::MrtRunSync | BoundaryKind::MrtRunSyncExit);
    if is_sync && (eff_ir.caps.is_async || mrt.is_async_layer) {
        return Err(UnsupportedEffect::new(
            "Cannot lower async Effect/Layer inside sync ManagedRuntime runner",
        ));
    }
    let runner_key = match kind {
        BoundaryKind::MrtRunSync => RuntimeKey::RunSync,
        BoundaryKind::MrtRunSyncExit => RuntimeKey::RunSyncExit,
        BoundaryKind::MrtRunPromise => RuntimeKey::RunPromise,
        BoundaryKind::MrtRunPromiseExit => RuntimeKey::RunPromiseExit,
        _ => unreachable!(),
    };
    let env_expr = if mrt.is_async_layer {
        format!("await {}.get()", mrt.compiled_var)
    } else {
        format!("({0}.e ?? {0}.g())", mrt.compiled_var)
    };
    let async_kw = if eff_ir.caps.is_async || mrt.is_async_layer {
        "async "
    } else {
        ""
    };
    let menv = format!("{prefix}menv");
    let body_js = emit_effect_body(&eff_ir, cg, &menv);
    let direct_safe = matches!(kind, BoundaryKind::MrtRunSync | BoundaryKind::MrtRunPromise)
        && !eff_ir.caps.can_fail
        && !user_may_construct_die;
    let replacement = if direct_safe {
        format!("({async_kw}() => {{ const {menv} = {env_expr};\n{body_js}\n}})()")
    } else {
        let runner = cg.use_rt(runner_key);
        format!("{runner}({async_kw}() => {{ const {menv} = {env_expr};\n{body_js}\n}})")
    };
    Ok(LoweredCall {
        edit: TextEdit::new(span.start as usize, span.end as usize, replacement),
        diag_code: "effect.managed_runtime.compiled",
        diag_msg: format!("Compiled ManagedRuntime {mrt_name} runner"),
    })
}

fn lower_effect_runner<'c, 'a>(
    kind: BoundaryKind,
    span: Span,
    call: &'c CallExpression<'a>,
    shadowed: &FxHashSet<String>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    user_may_construct_die: bool,
) -> Result<LoweredCall, UnsupportedEffect> {
    let eff_arg = call
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .ok_or_else(|| UnsupportedEffect::new("Missing Effect runner argument"))?;
    let eff_ir: EffectIr = analyze_effect_expr(
        eff_arg,
        env,
        cg,
        shadowed,
        &FxHashMap::default(),
        &AnalyzeExtra::default(),
    )?;
    if eff_ir.caps.needs_scope {
        return Err(UnsupportedEffect::new("Unprovided Scope at run boundary"));
    }
    if !eff_ir.caps.services.is_empty() {
        let svcs: Vec<&str> = eff_ir.caps.services.iter().map(String::as_str).collect();
        return Err(UnsupportedEffect::new(format!(
            "Unprovided Effect service(s) at run boundary: {}",
            svcs.join(", ")
        )));
    }
    let is_sync = matches!(kind, BoundaryKind::RunSync | BoundaryKind::RunSyncExit);
    if is_sync && eff_ir.caps.is_async {
        return Err(UnsupportedEffect::new(
            "Cannot lower async Effect inside sync runner",
        ));
    }
    let runner_key = match kind {
        BoundaryKind::RunSync => RuntimeKey::RunSync,
        BoundaryKind::RunSyncExit => RuntimeKey::RunSyncExit,
        BoundaryKind::RunPromise => RuntimeKey::RunPromise,
        BoundaryKind::RunPromiseExit => RuntimeKey::RunPromiseExit,
        _ => unreachable!(),
    };
    let thunk_js = emit_effect_thunk(&eff_ir, cg, false);
    // Audit #17 P0.9 (`e7`, `e5`): `Effect.runPromise(eff)` MUST ALWAYS return a `Promise`!
    // Only invoke `thunk_js()` directly for `RunPromise` when `eff_ir.caps.is_async` is true
    // (so `thunk_js` is an `async () => ...` returning a Promise); sync effects inside `runPromise`
    // must go through the `RunPromise` runner helper!
    let direct_safe = match kind {
        BoundaryKind::RunSync => !eff_ir.caps.can_fail && !user_may_construct_die,
        BoundaryKind::RunPromise => {
            eff_ir.caps.is_async && !eff_ir.caps.can_fail && !user_may_construct_die
        }
        _ => false,
    };
    let replacement = if direct_safe {
        format!("{thunk_js}()")
    } else {
        let runner = cg.use_rt(runner_key);
        format!("{runner}({thunk_js})")
    };
    Ok(LoweredCall {
        edit: TextEdit::new(span.start as usize, span.end as usize, replacement),
        diag_code: "effect.runner.compiled",
        diag_msg: "Compiled Effect runner boundary".to_string(),
    })
}

// ──────────────────────────────────────────────────────────────────────────────
// Pass 4 & 5: Pruning, Reference Checking, and Preamble Construction
// ──────────────────────────────────────────────────────────────────────────────

fn overlaps_any(edits: &[TextEdit], start: usize, end: usize) -> bool {
    edits.iter().any(|ed| !(end <= ed.start || start >= ed.end))
}

fn compute_needed_local_cnames(
    local_decls: &[LocalDeclEdit],
    edits: &[TextEdit],
) -> FxHashSet<String> {
    let mut needed: FxHashSet<String> = FxHashSet::default();
    for ld in local_decls {
        if let Some(cname) = &ld.compiled_name {
            if edits.iter().any(|ed| ed.replacement.contains(cname.as_str())) {
                needed.insert(cname.clone());
            }
        }
    }
    loop {
        let mut progress = false;
        for ld in local_decls {
            let (Some(cname), Some(cexpr)) = (&ld.compiled_name, &ld.compiled_init_expr) else {
                continue;
            };
            if !needed.contains(cname) {
                continue;
            }
            for other in local_decls {
                if let Some(other_cname) = &other.compiled_name {
                    if !needed.contains(other_cname) && cexpr.contains(other_cname.as_str()) {
                        needed.insert(other_cname.clone());
                        progress = true;
                    }
                }
            }
        }
        if !progress {
            break;
        }
    }
    needed
}

fn apply_local_decl_edits(
    local_decls: &[LocalDeclEdit],
    can_prune: bool,
    needed_local_cnames: &FxHashSet<String>,
    edits: &mut Vec<TextEdit>,
) {
    for ld in local_decls {
        if overlaps_any(edits, ld.declarator_start, ld.declarator_end) {
            continue;
        }
        let needed_compiled = match (&ld.compiled_name, &ld.compiled_init_expr) {
            (Some(cname), Some(cexpr)) if needed_local_cnames.contains(cname) => {
                Some((cname, cexpr))
            }
            _ => None,
        };
        if can_prune {
            if let Some((cname, cexpr)) = needed_compiled {
                if ld.is_single_decl {
                    edits.push(TextEdit::new(
                        ld.stmt_start,
                        ld.stmt_end,
                        format!("const {cname} = {cexpr};"),
                    ));
                } else {
                    // Replace declarator in-place inside multi-declarator `let/var` to prevent TDZ!
                    edits.push(TextEdit::new(
                        ld.declarator_start,
                        ld.declarator_end,
                        format!("{cname} = {cexpr}"),
                    ));
                }
            } else if ld.is_single_decl {
                edits.push(TextEdit::delete(ld.stmt_start, ld.stmt_end));
            } else {
                // Neutralize initializer to pure literal `0` inside multi-declarator `let/var`
                edits.push(TextEdit::new(ld.init_start, ld.init_end, "0".to_string()));
            }
        } else if let Some((cname, cexpr)) = needed_compiled {
            if ld.is_single_decl {
                edits.push(TextEdit::insert(
                    ld.stmt_end,
                    format!("\nconst {cname} = {cexpr};"),
                ));
            } else {
                // Append compiled binding right after the original declarator in the same `let/var`
                edits.push(TextEdit::insert(
                    ld.declarator_end,
                    format!(", {cname} = {cexpr}"),
                ));
            }
        }
    }
}

struct SurvivingRefChecker<'a> {
    ns_names: &'a FxHashSet<String>,
    ignored_spans: &'a [(usize, usize)],
    scope: alloyc_mir::ScopeStack<'a>,
    found: bool,
}

impl<'a> SurvivingRefChecker<'a> {
    fn is_ignored(&self, span: Span) -> bool {
        let (s, e) = (span.start as usize, span.end as usize);
        self.ignored_spans
            .iter()
            .any(|&(is, ie)| s >= is && e <= ie)
    }
}

impl<'a> Visit<'a> for SurvivingRefChecker<'a> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if self.found || self.is_ignored(stmt.span()) {
            return;
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if self.found || self.is_ignored(expr.span()) {
            return;
        }
        walk::walk_expression(self, expr);
    }

    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if self.found {
            return;
        }
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_pat_scope(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_pat_scope(&r.rest.argument, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        if self.found {
            return;
        }
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_pat_scope(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_pat_scope(&r.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.found || self.is_ignored(it.span) {
            return;
        }
        let name = it.name.as_str();
        if self.ns_names.contains(name) && !self.scope.is_shadowed(name) {
            self.found = true;
        }
    }
}

fn push_pat_scope<'a>(pat: &BindingPattern<'a>, scope: &mut alloyc_mir::ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_pat_scope(&p.value, scope);
            }
            if let Some(r) = &obj.rest {
                push_pat_scope(&r.argument, scope);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_pat_scope(bp, scope);
                }
            }
            if let Some(r) = &arr.rest {
                push_pat_scope(&r.argument, scope);
            }
        }
        BindingPattern::AssignmentPattern(a) => push_pat_scope(&a.left, scope),
    }
}

/// Drops any `CandidateTaggedError` whose class identifier is referenced in uncompiled user
/// code (outside all compiled Effect/Layer/Schema/Match edit spans). Such instances can escape
/// to external `Effect.gen` callers that require Effect's native `YieldableError` `Symbol.iterator`.
fn prune_escaping_tagged_errors(
    program: &oxc_ast::ast::Program<'_>,
    bundle_map: &EffectBundleMap,
    edits: &[TextEdit],
    decl_state: &mut DeclRegistrationState,
) {
    if decl_state.candidate_tagged_errors.is_empty() {
        return;
    }
    let mut base_ignored: Vec<(usize, usize)> = edits
        .iter()
        .filter(|e| e.start < e.end)
        .map(|e| (e.start, e.end))
        .collect();
    for pe in &decl_state.prunable_top_edits {
        base_ignored.push((pe.start, pe.end));
    }
    for ld in &decl_state.local_decls {
        if ld.is_single_decl {
            base_ignored.push((ld.stmt_start, ld.stmt_end));
        } else {
            base_ignored.push((ld.declarator_start, ld.declarator_end));
        }
    }

    decl_state.candidate_tagged_errors.retain(|te| {
        let mut ignored = base_ignored.clone();
        ignored.push((te.decl_start, te.decl_end));
        let mut names = FxHashSet::default();
        names.insert(te.class_name.clone());
        let mut checker = SurvivingRefChecker {
            ns_names: &names,
            ignored_spans: &ignored,
            scope: alloyc_mir::ScopeStack::new(),
            found: false,
        };
        for (idx, stmt) in program.body.iter().enumerate() {
            if bundle_map.lib_stmts.contains(&idx)
                || matches!(stmt, Statement::ImportDeclaration(_))
            {
                continue;
            }
            checker.visit_statement(stmt);
            if checker.found {
                return false;
            }
        }
        true
    });
}

fn has_surviving_effect_ns_refs(
    program: &oxc_ast::ast::Program<'_>,
    bundle_map: &EffectBundleMap,
    edits: &[TextEdit],
    decl_state: &DeclRegistrationState,
    needed_local_cnames: &FxHashSet<String>,
) -> bool {
    let mut ns_names: FxHashSet<String> = bundle_map.bindings.keys().cloned().collect();
    ns_names.extend(bundle_map.fiber_ambient.iter().cloned());
    ns_names.extend(bundle_map.equal_hash.iter().cloned());
    ns_names.extend(bundle_map.all_effect_imports.iter().cloned());
    ns_names.extend(decl_state.prunable_top_names.iter().cloned());

    // Any replacement text (e.g. Tier-1 fused `Effect.sync(...)`, Tier-2 CPS `Effect.suspend(...)`,
    // `Exit.fail(...)`, or embedded user subexpressions like `Effect.provide(...)`) that still
    // references an Effect namespace/import/prunable top-level binding keeps the runtime alive.
    let mut repl_idents: FxHashSet<String> = FxHashSet::default();
    for ed in edits {
        collect_js_free_ident_tokens(&ed.replacement, &mut repl_idents);
    }
    for pe in &decl_state.prunable_top_edits {
        collect_js_free_ident_tokens(&pe.replacement, &mut repl_idents);
    }
    for ld in &decl_state.local_decls {
        if let (Some(cname), Some(cexpr)) = (&ld.compiled_name, &ld.compiled_init_expr) {
            if needed_local_cnames.contains(cname) {
                collect_js_free_ident_tokens(cexpr, &mut repl_idents);
            }
        }
    }
    if repl_idents.iter().any(|id| ns_names.contains(id)) {
        return true;
    }

    let mut ignored_spans: Vec<(usize, usize)> = edits
        .iter()
        .filter(|e| e.start < e.end)
        .map(|e| (e.start, e.end))
        .collect();
    for pe in &decl_state.prunable_top_edits {
        ignored_spans.push((pe.start, pe.end));
    }
    for te in &decl_state.candidate_tagged_errors {
        ignored_spans.push((te.start, te.end));
    }
    for ld in &decl_state.local_decls {
        if ld.is_single_decl {
            ignored_spans.push((ld.stmt_start, ld.stmt_end));
        } else {
            ignored_spans.push((ld.declarator_start, ld.declarator_end));
        }
    }

    let mut checker = SurvivingRefChecker {
        ns_names: &ns_names,
        ignored_spans: &ignored_spans,
        scope: alloyc_mir::ScopeStack::new(),
        found: false,
    };
    for (idx, stmt) in program.body.iter().enumerate() {
        if bundle_map.lib_stmts.contains(&idx) || matches!(stmt, Statement::ImportDeclaration(_)) {
            continue;
        }
        checker.visit_statement(stmt);
        if checker.found {
            return true;
        }
    }
    false
}

fn build_preamble(preview: &str, top_env: &AnalysisEnv<'_>, cg: &mut CodegenContext) -> String {
    let mut needed_helpers: FxHashSet<String> = FxHashSet::default();
    let mut emitted_names: FxHashSet<String> = FxHashSet::default();
    let mut emitted_helper_decls: Vec<String> = Vec::new();

    for (name, h) in &top_env.helpers {
        if preview.contains(&h.compiled_name) {
            needed_helpers.insert(name.clone());
        }
    }

    loop {
        let mut progress = false;
        let to_emit: Vec<String> = needed_helpers
            .iter()
            .filter(|n| !emitted_names.contains(*n))
            .cloned()
            .collect();
        for name in to_emit {
            let Some(h) = top_env.helpers.get(&name) else {
                continue;
            };
            let needs_env = !h.body_ir.caps.services.is_empty();
            let async_kw = if h.body_ir.caps.is_async {
                "async "
            } else {
                ""
            };
            let mut params = h.params.clone();
            if needs_env {
                params.push(cg.env_var.clone());
            }
            let env_v = cg.env_var.clone();
            let body_js = emit_effect_body(&h.body_ir, cg, &env_v);
            let decl = format!(
                "const {} = {async_kw}({}) => {{\n{body_js}\n}};",
                h.compiled_name,
                params.join(", ")
            );
            for (other_name, other_h) in &top_env.helpers {
                if !needed_helpers.contains(other_name) && decl.contains(&other_h.compiled_name) {
                    needed_helpers.insert(other_name.clone());
                    progress = true;
                }
            }
            emitted_names.insert(name);
            emitted_helper_decls.push(decl);
        }
        if !progress {
            break;
        }
    }

    let mut emitted_mrt_decls: Vec<String> = Vec::new();
    let mut mrt_keys: Vec<&String> = top_env.managed_runtimes.keys().collect();
    mrt_keys.sort();
    for k in mrt_keys {
        if let Some(mrt) = top_env.managed_runtimes.get(k) {
            if preview.contains(&mrt.compiled_var) {
                let init_js = emit_managed_runtime_init(&mrt.layer, cg);
                emitted_mrt_decls.push(format!("const {} = {init_js};", mrt.compiled_var));
            }
        }
    }

    let rt_decls = emit_inline_runtime_decls(&cg.rt, &cg.used_runtime);
    let mut parts = Vec::new();
    if !rt_decls.is_empty() {
        parts.push(rt_decls);
    }
    if !emitted_helper_decls.is_empty() {
        parts.push(emitted_helper_decls.join("\n"));
    }
    if !emitted_mrt_decls.is_empty() {
        parts.push(emitted_mrt_decls.join("\n"));
    }
    parts.join("\n")
}

/// Strip standalone esbuild module-banner comments for erased `effect` files
/// (e.g. `// node_modules/.bun/effect@4.2.1/node_modules/effect/dist/Schema.js`).
fn strip_effect_banner_comments(source: &str, edits: &mut Vec<TextEdit>) {
    let mut offset = 0usize;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//")
            && (trimmed.contains("node_modules/effect/")
                || trimmed.contains("node_modules/@effect/"))
        {
            let start = offset;
            let end = offset + line.len();
            if !overlaps_any(edits, start, end) {
                edits.push(TextEdit::delete(start, end));
            }
        }
        offset += line.len();
    }
}

/// Compute which top-level statements in `bundle_map.lib_stmts` are provably unreachable
/// from surviving user code, exports, and generated preamble/replacements.
fn compute_unreachable_effect_lib_stmts(
    program: &oxc_ast::ast::Program<'_>,
    bundle_map: &EffectBundleMap,
    edits: &[TextEdit],
    preamble: &str,
) -> Vec<usize> {
    if bundle_map.lib_stmts.is_empty() {
        return Vec::new();
    }

    // 1. Map every top-level declaration inside `lib_stmts` to its defining statement index.
    let mut lib_def_by_name: FxHashMap<String, usize> = FxHashMap::default();
    for &idx in &bundle_map.lib_stmts {
        let mut names = FxHashSet::default();
        collect_stmt_top_decls(&program.body[idx], &mut names);
        for n in names {
            lib_def_by_name.insert(n, idx);
        }
    }

    // 2. Seed live identifiers from surviving user statements, exports, preamble, and edit replacements.
    let ignored_spans: Vec<(usize, usize)> = edits
        .iter()
        .filter(|e| e.start < e.end)
        .map(|e| (e.start, e.end))
        .collect();

    let mut live_refs: FxHashSet<String> = FxHashSet::default();
    live_refs.extend(bundle_map.exported_names.iter().cloned());
    collect_ident_tokens(preamble, &mut live_refs);
    for ed in edits {
        collect_ident_tokens(&ed.replacement, &mut live_refs);
    }

    let mut user_collector = FilteredRefCollector {
        ignored_spans: &ignored_spans,
        scope: alloyc_mir::ScopeStack::new(),
        refs: &mut live_refs,
    };
    for (idx, stmt) in program.body.iter().enumerate() {
        if bundle_map.lib_stmts.contains(&idx) || matches!(stmt, Statement::ImportDeclaration(_)) {
            continue;
        }
        user_collector.visit_statement(stmt);
    }

    // 3. Forward-BFS across `lib_stmts` so any shared helper (e.g. `__defProp`, `__export` used
    //    by another non-Effect library in the same bundle) stays alive with all its dependencies.
    let mut live_lib_stmts: FxHashSet<usize> = FxHashSet::default();
    let mut queue: Vec<usize> = Vec::new();
    for r in &live_refs {
        if let Some(&def_idx) = lib_def_by_name.get(r) {
            if live_lib_stmts.insert(def_idx) {
                queue.push(def_idx);
            }
        }
    }
    while let Some(idx) = queue.pop() {
        let refs = collect_free_refs_stmt(&program.body[idx]);
        for r in refs {
            if let Some(&def_idx) = lib_def_by_name.get(&r) {
                if live_lib_stmts.insert(def_idx) {
                    queue.push(def_idx);
                }
            }
        }
    }

    let mut dead: Vec<usize> = bundle_map
        .lib_stmts
        .iter()
        .copied()
        .filter(|idx| !live_lib_stmts.contains(idx))
        .collect();
    dead.sort_unstable();
    dead
}

fn collect_stmt_top_decls(stmt: &Statement<'_>, out: &mut FxHashSet<String>) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                crate::analyze::collect_pattern_names(&d.id, out);
            }
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
}

fn collect_ident_tokens(text: &str, out: &mut FxHashSet<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            out.insert(text[start..i].to_string());
        } else {
            i += 1;
        }
    }
}

/// Collect JS identifier tokens that are NOT inside string literals or comments and NOT
/// immediately preceded by `.` (property access), so string tags like `__ak_efenv["Config"]`
/// or property names like `obj.errors` do not produce false positives.
fn collect_js_free_ident_tokens(text: &str, out: &mut FxHashSet<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut prev_non_ws: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            let q = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            prev_non_ws = q;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            // Skip object-literal property keys (`{ key: val }`), while keeping ternary `cond ? a : b`
            // (a property key is preceded by `{`, `,`, or whitespace after those, and followed by `:`).
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let is_obj_key = j < bytes.len()
                && bytes[j] == b':'
                && matches!(prev_non_ws, b'{' | b',' | 0);
            if prev_non_ws != b'.' && !is_obj_key {
                out.insert(text[start..i].to_string());
            }
            prev_non_ws = b'a';
        } else {
            if !b.is_ascii_whitespace() {
                prev_non_ws = b;
            }
            i += 1;
        }
    }
}

struct FilteredRefCollector<'a, 'b> {
    ignored_spans: &'b [(usize, usize)],
    scope: alloyc_mir::ScopeStack<'a>,
    refs: &'b mut FxHashSet<String>,
}

impl<'a, 'b> FilteredRefCollector<'a, 'b> {
    fn is_ignored(&self, span: Span) -> bool {
        let (s, e) = (span.start as usize, span.end as usize);
        self.ignored_spans.iter().any(|&(is, ie)| s >= is && e <= ie)
    }
}

impl<'a, 'b> Visit<'a> for FilteredRefCollector<'a, 'b> {
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_pat_scope(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_pat_scope(&r.rest.argument, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_pat_scope(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_pat_scope(&r.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.is_ignored(it.span) {
            return;
        }
        let name = it.name.as_str();
        if !self.scope.is_shadowed(name) {
            self.refs.insert(name.to_string());
        }
    }
}
