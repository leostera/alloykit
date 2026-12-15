pub mod codegen;
pub mod ir;
mod jsx_ssr;
mod scalarize;
#[cfg(test)]
mod tests;

use crate::codegen::{emit_hono_fetch, emit_hono_fetch_with_hoist, HandlerHoistSink};
use crate::ir::{
    join_hono_paths, parse_hono_path, CompiledHandlerIr, HonoAppIr, HonoRuntimeRefs, HttpMethod,
    RouteEntryIr, ValidatorSpecIr,
};
use crate::jsx_ssr::HonoJsxEnv;
use crate::scalarize::{scalarize_handler, specialize_full_ctx_handler_js};
use alloyc_adapter::{
    AdapterContext, AdapterResult, BundleAdapter, Diagnostic, DiscoveredSymbol, ExportOrigin,
};
pub(crate) use alloyc_mir::{get_static_string, push_binding_names_filtered, push_one_stmt_decl_names_filtered as push_stmt_decl_names_filtered, unwrap_parens};
use alloyc_mir::{ScopeStack, TextEdit};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, AssignmentTarget, BindingPattern, CallExpression,
    ExportDefaultDeclarationKind, Expression, FunctionBody, MemberExpression, ObjectPropertyKind,
    PropertyKey, Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use thiserror::Error;

/// Typed error describing why a Hono app or route call falls back to the native runtime.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HonoFallbackError {
    #[error("non-static member call on Hono app")]
    NonStaticMemberCall,
    #[error("{method}() expects {expected}")]
    InvalidArity {
        method: &'static str,
        expected: &'static str,
    },
    #[error("dynamic {detail} in .{method}()")]
    DynamicArgument {
        method: String,
        detail: &'static str,
    },
    #[error("spread {detail} in {method}()")]
    SpreadArgument {
        method: &'static str,
        detail: &'static str,
    },
    #[error(".{method}() missing arguments")]
    MissingArguments { method: String },
    #[error(".{method}() missing handler")]
    MissingHandler { method: String },
    #[error("unsupported spread/handler in .{method}()")]
    UnsupportedHandler { method: String },
    #[error(".{method}() has no runnable handler")]
    NoRunnableHandler { method: String },
    #[error("unrecognized sub-app in route()")]
    UnrecognizedSubApp,
    #[error("unsupported HTTP method `{method}` in on()")]
    UnsupportedHttpMethod { method: String },
    #[error("unsupported Hono method `.{method}()`")]
    UnsupportedHonoMethod { method: String },
    #[error("unsupported embedded wildcard route path `{path}`")]
    UnsupportedWildcardPath { path: String },
    #[error("named-exported Hono app may be mounted via parent.route()")]
    NamedExportedApp,
    #[error("Hono app variable is reassigned")]
    ReassignedApp,
    #[error("Hono app escapes to dynamic expression or uncompiled parent.route()")]
    EscapedApp,
    #[error("mutated factory sub-app alias cannot be compiled standalone")]
    MutatedFactorySubAppAlias,
}

#[derive(Debug, Default)]
pub struct HonoAdapter;

impl BundleAdapter for HonoAdapter {
    fn name(&self) -> &'static str {
        "hono"
    }

    fn discover_exports(&self, ctx: &AdapterContext<'_>) -> Vec<DiscoveredSymbol> {
        let mut out = Vec::new();
        let detected = find_hono_classes(ctx);
        for cls in detected.classes {
            out.push(DiscoveredSymbol {
                local_name: cls,
                origin: ExportOrigin {
                    package: "hono".to_string(),
                    original_name: Some("Hono".to_string()),
                    source_path: None,
                    is_namespace: false,
                },
            });
        }
        let factory = detect_hono_factory(ctx);
        for f in factory.create_factory_fns {
            if f != "createFactory" {
                out.push(DiscoveredSymbol {
                    local_name: f,
                    origin: ExportOrigin {
                        package: "hono".to_string(),
                        original_name: Some("createFactory".to_string()),
                        source_path: None,
                        is_namespace: false,
                    },
                });
            }
        }
        for f in factory.create_middleware_fns {
            if f != "createMiddleware" && f != "defineMiddleware" {
                out.push(DiscoveredSymbol {
                    local_name: f,
                    origin: ExportOrigin {
                        package: "hono".to_string(),
                        original_name: Some("createMiddleware".to_string()),
                        source_path: None,
                        is_namespace: false,
                    },
                });
            }
        }
        out
    }

    fn pre_normalize(&self, _ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        // Multi-declarator `var a = 1, app = new Hono()` and minified comma-chained
        // `app.get(...), app.post(...);` / `return app.route(...), wrap(app);` are handled
        // directly in `transform` so we NEVER trigger a full-bundle re-parse or invalidate
        // SourceMap V3 provenance!
        Vec::new()
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let detected = find_hono_classes(ctx);
        if detected.classes.is_empty() {
            return AdapterResult::default();
        }

        let (hono_wrapper_fns, validator_pkgs) = detect_hono_validators(ctx);
        let factory_info = detect_hono_factory(ctx);
        let openapi_info = detect_hono_openapi(ctx);

        let analyzed = analyze_hono_apps(
            ctx,
            &detected,
            &hono_wrapper_fns,
            &factory_info,
            &openapi_info,
        );
        if analyzed.apps.is_empty() && analyzed.mounted_only_apps.is_empty() {
            return AdapterResult {
                diagnostics: analyzed.diagnostics,
                ..AdapterResult::default()
            };
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_rh");
        let rt = HonoRuntimeRefs::with_prefix(&prefix);

        let matched_routes_edits = if analyzed.uncompiled_apps == 0 {
            find_bundled_matched_routes_edits(ctx, &detected.classes)
        } else {
            Vec::new()
        };
        let track_route_meta = !matched_routes_edits.is_empty()
            || ctx.source.contains(".routePath")
            || ctx.source.contains(".matchedRoutes");

        let mut edits = matched_routes_edits;
        let mut all_used_runtime: BTreeSet<&'static str> = BTreeSet::new();
        let mut hoisted_decls = Vec::new();
        let mut fetch_decls = Vec::new();
        let mut compiled_sites = 0usize;
        let mut used_validator = false;
        let mut diagnostics = analyzed.diagnostics;

        // Shared top-level handler hoist registry: deduplicates handlers across sub-apps
        // mounted multiple times (or both standalone and mounted) so every factory runs ONCE!
        let mut top_next_id: usize = 0;
        let mut top_dedup: FxHashMap<(Option<(usize, usize)>, String), String> =
            FxHashMap::default();
        let mut top_slot_decls: Vec<String> = Vec::new();
        let mut top_assigns_by_span: FxHashMap<(usize, usize), Vec<(String, String)>> =
            FxHashMap::default();

        // Inline (function-scoped) apps keep per-instance handler arrays so repeated
        // factory calls never collide on shared module state.
        let mut inline_span_assigns: FxHashMap<(usize, usize), Vec<(String, String)>> =
            FxHashMap::default();
        let mut inline_used_sub_vars: FxHashSet<String> = FxHashSet::default();
        let mut sub_var_by_span: FxHashMap<(usize, usize), String> = FxHashMap::default();
        for sub in &analyzed.mounted_only_apps {
            sub_var_by_span.insert((sub.init_start, sub.init_end), sub.var_name.clone());
            for &(s, e, _) in &sub.reg_spans {
                sub_var_by_span.insert((s, e), sub.var_name.clone());
            }
        }

        // Track emitted app edits in two passes so every top-level / inline app populates
        // `top_assigns_by_span` / `inline_span_assigns` BEFORE we emit span replacements
        // for `mounted_only_apps` or shared sub-app registrations.
        struct PendingAppEmit {
            init_start: usize,
            init_end: usize,
            reg_spans: Vec<(usize, usize, bool)>,
            is_inline: bool,
            fn_name: String,
            fetch_fn_decl: String,
            fallback_init_assigns: Vec<(String, String)>,
            inline_uses_app_h: bool,
            inline_init_assigns: Vec<(String, String)>,
            var_name: String,
            route_count: usize,
        }
        let mut pending_apps: Vec<PendingAppEmit> = Vec::with_capacity(analyzed.apps.len());

        for (idx, app) in analyzed.apps.iter().enumerate() {
            let fn_name = format!("{prefix}_fetch_{idx}");
            if app
                .ir
                .routes
                .iter()
                .any(|r| r.handlers.iter().any(|h| h.validator.is_some()))
            {
                used_validator = true;
            }
            let mut app_ir = app.ir.clone();
            app_ir.track_route_meta = track_route_meta;

            if app.is_inline {
                let app_reg_set: FxHashSet<(usize, usize)> =
                    app.reg_spans.iter().map(|&(s, e, _)| (s, e)).collect();
                let mut next_app_slot: usize = 0;
                let mut next_sub_slot: FxHashMap<String, usize> = FxHashMap::default();
                let mut inline_dedup: FxHashMap<(Option<(usize, usize)>, String), String> =
                    FxHashMap::default();
                let mut inline_init_assigns: Vec<(String, String)> = Vec::new();
                let mut inline_uses_app_h = false;
                let mut sink = HandlerHoistSink::Inline {
                    app_var: &app.ir.var_name,
                    app_reg_spans: &app_reg_set,
                    sub_var_by_span: &sub_var_by_span,
                    next_app_slot: &mut next_app_slot,
                    next_sub_slot: &mut next_sub_slot,
                    dedup: &mut inline_dedup,
                    init_assigns: &mut inline_init_assigns,
                    span_assigns: &mut inline_span_assigns,
                    used_sub_vars: &mut inline_used_sub_vars,
                    uses_app_h: &mut inline_uses_app_h,
                };
                let emitted = emit_hono_fetch_with_hoist(
                    &app_ir,
                    &fn_name,
                    &rt,
                    &app.used_runtime,
                    ctx.target,
                    Some(&mut sink),
                );
                all_used_runtime.extend(emitted.used_runtime);
                if inline_uses_app_h && !app.reg_spans.is_empty() {
                    all_used_runtime.insert("make_app_h");
                }
                hoisted_decls.extend(emitted.hoisted_decls);
                pending_apps.push(PendingAppEmit {
                    init_start: app.init_start,
                    init_end: app.init_end,
                    reg_spans: app.reg_spans.clone(),
                    is_inline: true,
                    fn_name,
                    fetch_fn_decl: emitted.fetch_fn_decl,
                    fallback_init_assigns: Vec::new(),
                    inline_uses_app_h,
                    inline_init_assigns,
                    var_name: app.ir.var_name.clone(),
                    route_count: app.ir.routes.len(),
                });
            } else {
                let mut fallback_init_assigns: Vec<(String, String)> = Vec::new();
                let mut sink = HandlerHoistSink::TopLevel {
                    prefix: &prefix,
                    next_id: &mut top_next_id,
                    dedup: &mut top_dedup,
                    slot_decls: &mut top_slot_decls,
                    assigns_by_span: &mut top_assigns_by_span,
                    fallback_init_assigns: &mut fallback_init_assigns,
                };
                let emitted = emit_hono_fetch_with_hoist(
                    &app_ir,
                    &fn_name,
                    &rt,
                    &app.used_runtime,
                    ctx.target,
                    Some(&mut sink),
                );
                all_used_runtime.extend(emitted.used_runtime);
                hoisted_decls.extend(emitted.hoisted_decls);
                fetch_decls.push(emitted.fetch_fn_decl);
                pending_apps.push(PendingAppEmit {
                    init_start: app.init_start,
                    init_end: app.init_end,
                    reg_spans: app.reg_spans.clone(),
                    is_inline: false,
                    fn_name,
                    fetch_fn_decl: String::new(),
                    fallback_init_assigns,
                    inline_uses_app_h: false,
                    inline_init_assigns: Vec::new(),
                    var_name: app.ir.var_name.clone(),
                    route_count: app.ir.routes.len(),
                });
            }
        }

        let format_assigns = |assigns: &[(String, String)]| -> String {
            assigns
                .iter()
                .map(|(lhs, expr)| format!("{lhs}=({expr})"))
                .collect::<Vec<_>>()
                .join(",")
        };

        for app in pending_apps {
            if app.is_inline {
                let init_expr = if app.inline_uses_app_h {
                    let init_stmts = if app.inline_init_assigns.is_empty() {
                        String::new()
                    } else {
                        format!("{};", format_assigns(&app.inline_init_assigns))
                    };
                    if app.reg_spans.is_empty() {
                        format!(
                            "(()=>{{const __ak_h=[];{init_stmts}return {}({});}})()",
                            rt.make_app, app.fetch_fn_decl
                        )
                    } else {
                        format!(
                            "{}((__ak_h)=>{{{init_stmts}return {};}})",
                            rt.make_app_h, app.fetch_fn_decl
                        )
                    }
                } else {
                    format!("{}({})", rt.make_app, app.fetch_fn_decl)
                };
                edits.push(TextEdit::new(app.init_start, app.init_end, init_expr));

                for &(s, e, as_zero) in &app.reg_spans {
                    let rep = if let Some(assigns) = inline_span_assigns.remove(&(s, e)) {
                        let joined = format_assigns(&assigns);
                        if as_zero {
                            format!("({joined},0)")
                        } else {
                            format!("{joined};")
                        }
                    } else if as_zero {
                        "0".to_string()
                    } else {
                        String::new()
                    };
                    edits.push(TextEdit::new(s, e, rep));
                }
            } else {
                let mut init_assigns = top_assigns_by_span
                    .remove(&(app.init_start, app.init_end))
                    .unwrap_or_default();
                init_assigns.extend(app.fallback_init_assigns);
                let make_call = format!("{}({})", rt.make_app, app.fn_name);
                let init_expr = if init_assigns.is_empty() {
                    make_call
                } else {
                    format!("({},{make_call})", format_assigns(&init_assigns))
                };
                edits.push(TextEdit::new(app.init_start, app.init_end, init_expr));

                for &(s, e, as_zero) in &app.reg_spans {
                    let rep = if let Some(assigns) = top_assigns_by_span.remove(&(s, e)) {
                        let joined = format_assigns(&assigns);
                        if as_zero {
                            format!("({joined},0)")
                        } else {
                            format!("{joined};")
                        }
                    } else if as_zero {
                        "0".to_string()
                    } else {
                        String::new()
                    };
                    edits.push(TextEdit::new(s, e, rep));
                }
            }

            diagnostics.push(Diagnostic::compiled(
                "hono",
                "hono.app.compiled",
                format!(
                    "Compiled Hono app `{}` ({} route(s))",
                    app.var_name, app.route_count
                ),
                Some((app.init_start, app.init_end)),
            ));
            compiled_sites += 1;
        }

        // Erase mounted-only sub-apps (`const sub = new Hono() -> const sub = void 0` + eval any hoisted handler slots)
        for sub in &analyzed.mounted_only_apps {
            let is_inline_sub = inline_used_sub_vars.contains(&sub.var_name);
            let init_rep = if is_inline_sub {
                if let Some(assigns) = inline_span_assigns.remove(&(sub.init_start, sub.init_end)) {
                    let joined = assigns
                        .iter()
                        .map(|(lhs, expr)| {
                            let local_lhs = lhs
                                .strip_prefix(&sub.var_name)
                                .map_or_else(|| lhs.clone(), |rest| format!("__ak_s{rest}"));
                            format!("{local_lhs}=({expr})")
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    format!("((__ak_s)=>({joined},__ak_s))([])")
                } else {
                    "[]".to_string()
                }
            } else if let Some(assigns) = top_assigns_by_span.remove(&(sub.init_start, sub.init_end))
            {
                format!("({},void 0)", format_assigns(&assigns))
            } else {
                "void 0".to_string()
            };
            edits.push(TextEdit::new(sub.init_start, sub.init_end, init_rep));
            for &(s, e, as_zero) in &sub.reg_spans {
                let assigns_opt = if is_inline_sub {
                    inline_span_assigns.remove(&(s, e))
                } else {
                    top_assigns_by_span.remove(&(s, e))
                };
                let rep = if let Some(assigns) = assigns_opt {
                    let joined = format_assigns(&assigns);
                    if as_zero {
                        format!("({joined},0)")
                    } else {
                        format!("{joined};")
                    }
                } else if as_zero {
                    "0".to_string()
                } else {
                    String::new()
                };
                edits.push(TextEdit::new(s, e, rep));
            }
            diagnostics.push(Diagnostic::compiled(
                "hono",
                "hono.subapp.inlined",
                format!("Inlined and erased sub-router `{}`", sub.var_name),
                Some((sub.init_start, sub.init_end)),
            ));
        }

        if !top_slot_decls.is_empty() {
            hoisted_decls.push(format!("let {};", top_slot_decls.join(",")));
        }

        // Emit shared inline runtime + hoisted RegExp constants + hoisted handler slots + top-level fetch functions once at top of bundle
        if !all_used_runtime.is_empty() {
            let dummy = HonoAppIr {
                var_name: String::new(),
                routes: Vec::new(),
                on_error_handler: None,
                on_error_span: None,
                not_found_handler: None,
                not_found_span: None,
                strict_trailing_slash: true,
                track_route_meta: false,
            };
            let runtime_only =
                emit_hono_fetch(&dummy, "__unused", &rt, &all_used_runtime, ctx.target);
            let mut prelude_parts = vec![runtime_only.runtime_decls];
            if !hoisted_decls.is_empty() {
                prelude_parts.push(hoisted_decls.join("\n"));
            }
            if !fetch_decls.is_empty() {
                prelude_parts.push(fetch_decls.join("\n"));
            }
            edits.push(TextEdit::new(0, 0, format!("{}\n", prelude_parts.join("\n"))));
        }

        // Bench Bug #2: ONLY erase `hono` (and emit Hono erasure markers) when ZERO uncompiled
        // Hono instances remain live anywhere in the bundle!
        let mut erased_packages = FxHashSet::default();
        let (erasure_init_markers, erasure_decl_markers) =
            if analyzed.uncompiled_apps == 0 && compiled_sites > 0 {
                erased_packages.insert("hono".to_string());
                if used_validator {
                    for pkg in validator_pkgs {
                        erased_packages.insert(pkg);
                    }
                    erased_packages.insert("@hono/zod-validator".to_string());
                    erased_packages.insert("@hono/standard-validator".to_string());
                    erased_packages.insert("@hono/valibot-validator".to_string());
                }
                if analyzed.elided_openapi && openapi_info.has_openapi_pkg {
                    erased_packages.insert("hono-openapi".to_string());
                }
                (
                    vec!["SmartRouter"],
                    vec![
                        "SmartRouter",
                        "HonoBase",
                        "RegExpRouter",
                        "LinearRouter",
                        "TrieRouter",
                        "RENDERED_JSX",
                    ],
                )
            } else {
                if compiled_sites > 0 && analyzed.uncompiled_apps > 0 {
                    diagnostics.push(Diagnostic::warning(
                        "hono",
                        "hono.partial.no_erasure",
                        format!(
                            "Compiled {compiled_sites} Hono app(s), but {} uncompiled Hono instance(s) remain — keeping Hono runtime",
                            analyzed.uncompiled_apps
                        ),
                        None,
                    ));
                }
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

/// Detect bundled `hono/route`'s `matchedRoutes` helper:
/// `const matchedRoutes = (c) => c.req[GET_MATCH_RESULT][0].map(([[, route]]) => route);`
///
/// Only rewrites `matchedRoutes` (and returns non-empty edits triggering `track_route_meta`)
/// when `matchedRoutes` or one of its `hono/route` wrappers (`routePath`, `baseRoutePath`)
/// is actually referenced outside dead `HonoBase`/`Hono` class bodies (e.g. Hono 5.0 bundles
/// `matchedRoutes` + `routePath` inside `HonoBase.prototype.mount` even when user code never
/// imports `hono/route`).
fn find_bundled_matched_routes_edits(
    ctx: &AdapterContext<'_>,
    hono_classes: &FxHashSet<String>,
) -> Vec<TextEdit> {
    let mut edits = Vec::new();
    let mut m0_names: FxHashSet<&str> = FxHashSet::default();
    let mut excluded_spans: Vec<(u32, u32)> = Vec::new();

    let looks_like_matched_routes = |txt: &str| -> bool {
        txt.contains(".req[") && txt.contains("][0].map(") && txt.contains("[[,")
    };
    for stmt in &ctx.program.body {
        match stmt {
            Statement::ClassDeclaration(cd) => {
                if let Some(id) = &cd.id
                    && hono_classes.contains(id.name.as_str())
                {
                    excluded_spans.push((cd.span.start, cd.span.end));
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && hono_classes.contains(id.name.as_str())
                    {
                        excluded_spans.push((d.span.start, d.span.end));
                        continue;
                    }
                    if let Some(init) = &d.init {
                        let sp = init.span();
                        let txt = &ctx.source[sp.start as usize..sp.end as usize];
                        if looks_like_matched_routes(txt) {
                            if let BindingPattern::BindingIdentifier(id) = &d.id {
                                m0_names.insert(id.name.as_str());
                                excluded_spans.push((d.span.start, d.span.end));
                            }
                            edits.push(TextEdit::new(
                                sp.start as usize,
                                sp.end as usize,
                                "(c)=>c?.req?._mr??[]".to_string(),
                            ));
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(body) = &f.body {
                    let sp = body.span;
                    let txt = &ctx.source[sp.start as usize..sp.end as usize];
                    if looks_like_matched_routes(txt) {
                        if let Some(id) = &f.id {
                            m0_names.insert(id.name.as_str());
                            excluded_spans.push((f.span.start, f.span.end));
                        }
                        let pname = f
                            .params
                            .items
                            .first()
                            .and_then(|p| match &p.pattern {
                                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                                _ => None,
                            })
                            .unwrap_or("c");
                        edits.push(TextEdit::new(
                            sp.start as usize,
                            sp.end as usize,
                            format!("{{return {pname}?.req?._mr??[]}}"),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    if edits.is_empty() || m0_names.is_empty() {
        return edits;
    }

    // Collect `hono/route` sibling wrappers (`routePath`, `baseRoutePath`) that forward directly
    // to `matchedRoutes(c).at(index ?? c.req.routeIndex)?.path ?? ""`.
    let mut meta_helpers = m0_names.clone();
    for stmt in &ctx.program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    if meta_helpers.contains(id.name.as_str())
                        || hono_classes.contains(id.name.as_str())
                    {
                        continue;
                    }
                    if let Some(init) = &d.init {
                        let sp = init.span();
                        let txt = &ctx.source[sp.start as usize..sp.end as usize];
                        if txt.contains(".routeIndex")
                            && m0_names.iter().any(|m| txt.contains(m))
                        {
                            meta_helpers.insert(id.name.as_str());
                            excluded_spans.push((d.span.start, d.span.end));
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                let Some(id) = &f.id else { continue };
                if meta_helpers.contains(id.name.as_str())
                    || hono_classes.contains(id.name.as_str())
                {
                    continue;
                }
                if let Some(body) = &f.body {
                    let txt = &ctx.source[body.span.start as usize..body.span.end as usize];
                    if txt.contains(".routeIndex") && m0_names.iter().any(|m| txt.contains(m)) {
                        meta_helpers.insert(id.name.as_str());
                        excluded_spans.push((f.span.start, f.span.end));
                    }
                }
            }
            _ => {}
        }
    }

    if crate::jsx_ssr::has_unshadowed_ref_outside_spans(
        ctx.program,
        &meta_helpers,
        &excluded_spans,
    ) {
        edits
    } else {
        Vec::new()
    }
}

fn pick_safe_prefix(source: &str, base: &str) -> String {
    if !source.contains(base) {
        return base.to_string();
    }
    let mut n = 1;
    loop {
        let cand = format!("{base}{n}");
        if !source.contains(&cand) {
            return cand;
        }
        n += 1;
    }
}



fn is_undefined_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::Identifier(id) => id.name.as_str() == "undefined",
        Expression::UnaryExpression(u) => matches!(u.operator, UnaryOperator::Void),
        _ => false,
    }
}

struct HonoClassDetection {
    classes: FxHashSet<String>,
    class_spans: Vec<(usize, usize)>,
}

struct ClassInfo {
    name: String,
    text: String,
    super_name: Option<String>,
    span: (usize, usize),
}

/// Detect bundled `Hono` / `HonoBase` class identifiers via Source Map provenance + AST fingerprinting.
fn find_hono_classes(ctx: &AdapterContext<'_>) -> HonoClassDetection {
    let mut hono_classes = FxHashSet::default();
    let mut hono_base_names = FxHashSet::default();
    let mut router_names = FxHashSet::default();
    let mut class_infos: Vec<ClassInfo> = Vec::new();

    if let Some(prov) = ctx.provenance {
        for (local, origin) in &prov.cross_chunk_imports().symbols {
            if origin.package == "hono"
                && matches!(origin.original_name.as_deref(), Some("Hono" | "HonoBase"))
            {
                hono_classes.insert(local.clone());
                hono_base_names.insert(local.clone());
            }
        }
    }

    for stmt in &ctx.program.body {
        let s_span = stmt.span();
        let pkg = ctx.provenance.map(|p| p.pkg_at(s_span.start as usize));
        let mut inspect_class =
            |name: &str, text: &str, super_name: Option<String>, span: (usize, usize)| {
                if text.contains("\"SmartRouter\"")
                    || text.contains("`SmartRouter`")
                    || text.contains("'SmartRouter'")
                {
                    router_names.insert(name.to_string());
                }
                if (text.contains("notFoundHandler")
                    && text.contains("errorHandler")
                    && text.contains("dispatch"))
                    || (text.contains("this.router") && text.contains("basePath"))
                    || (pkg == Some("hono") && matches!(name, "HonoBase" | "Hono"))
                {
                    hono_base_names.insert(name.to_string());
                    hono_classes.insert(name.to_string());
                }
                class_infos.push(ClassInfo {
                    name: name.to_string(),
                    text: text.to_string(),
                    super_name,
                    span,
                });
            };

        match stmt {
            Statement::ClassDeclaration(cls) => {
                if let Some(id) = &cls.id {
                    let span = cls.span;
                    let text = &ctx.source[span.start as usize..span.end as usize];
                    let super_name = cls.heritage.as_ref().and_then(|h| {
                        if let Expression::Identifier(sid) = unwrap_parens(&h.expression) {
                            Some(sid.name.as_str().to_string())
                        } else {
                            None
                        }
                    });
                    inspect_class(
                        id.name.as_str(),
                        text,
                        super_name,
                        (span.start as usize, span.end as usize),
                    );
                }
            }
            Statement::VariableDeclaration(decl) => {
                for d in &decl.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                        && let Expression::ClassExpression(cls) = unwrap_parens(init) {
                            let span = cls.span;
                            let text = &ctx.source[span.start as usize..span.end as usize];
                            let super_name = cls.heritage.as_ref().and_then(|h| {
                                if let Expression::Identifier(sid) = unwrap_parens(&h.expression) {
                                    Some(sid.name.as_str().to_string())
                                } else {
                                    None
                                }
                            });
                            inspect_class(
                                id.name.as_str(),
                                text,
                                super_name,
                                (span.start as usize, span.end as usize),
                            );
                        }
                }
            }
            _ => {}
        }
    }

    for info in &class_infos {
        for rn in &router_names {
            let needle = format!("new {rn}");
            if info.text.contains(&needle) {
                hono_classes.insert(info.name.clone());
                hono_base_names.insert(info.name.clone());
            }
        }
    }
    for info in &class_infos {
        if let Some(sn) = &info.super_name
            && (hono_base_names.contains(sn) || hono_classes.contains(sn))
        {
            hono_classes.insert(info.name.clone());
        }
    }

    let class_spans = class_infos
        .into_iter()
        .filter(|info| hono_classes.contains(&info.name))
        .map(|info| info.span)
        .collect();

    HonoClassDetection {
        classes: hono_classes,
        class_spans,
    }
}

/// Detect bundled `hono/validator`, `@hono/*-validator`, and `hono-openapi`'s `validator`.
/// Returns a map from local wrapper function name -> `is_standard` (`true` for `@hono/standard-validator`).
fn detect_hono_validators(ctx: &AdapterContext<'_>) -> (FxHashMap<String, bool>, Vec<String>) {
    let mut hono_validator_fns = FxHashSet::default();
    let mut wrapper_fns = FxHashSet::default();
    let mut standard_fns = FxHashSet::default();
    let mut pkgs = FxHashSet::default();

    if let Some(prov) = ctx.provenance {
        for (local, origin) in &prov.cross_chunk_imports().symbols {
            if matches!(
                origin.package.as_str(),
                "@hono/zod-validator" | "@hono/standard-validator" | "@hono/valibot-validator"
            ) {
                pkgs.insert(origin.package.clone());
                wrapper_fns.insert(local.clone());
                if origin.package == "@hono/standard-validator" {
                    standard_fns.insert(local.clone());
                }
            }
        }
    }

    for stmt in &ctx.program.body {
        let s_span = stmt.span();
        let src = &ctx.source[s_span.start as usize..s_span.end as usize];
        let pkg = ctx.provenance.map(|p| p.pkg_at(s_span.start as usize));

        if src.contains(".addValidatedData(") && src.contains("instanceof Response") {
            collect_stmt_decl_names(stmt, &mut hono_validator_fns);
        }
        if let Some(p) = pkg
            && matches!(
                p,
                "@hono/zod-validator" | "@hono/standard-validator" | "@hono/valibot-validator"
            ) {
                pkgs.insert(p.to_string());
                collect_stmt_decl_names(stmt, &mut wrapper_fns);
                if p == "@hono/standard-validator" {
                    collect_stmt_decl_names(stmt, &mut standard_fns);
                }
            }
    }

    if !hono_validator_fns.is_empty() {
        for stmt in &ctx.program.body {
            let s_span = stmt.span();
            let src = &ctx.source[s_span.start as usize..s_span.end as usize];
            let mut rc = RefCollector::default();
            rc.visit_statement(stmt);
            if rc.refs.iter().any(|r| hono_validator_fns.contains(r)) {
                collect_stmt_decl_names(stmt, &mut wrapper_fns);
                if src.contains("~standard") {
                    collect_stmt_decl_names(stmt, &mut standard_fns);
                }
            }
        }
        propagate_top_level_aliases(ctx.program, &mut wrapper_fns);
        propagate_top_level_aliases(ctx.program, &mut standard_fns);
    }

    wrapper_fns.insert("zValidator".to_string());
    wrapper_fns.insert("sValidator".to_string());
    wrapper_fns.insert("vValidator".to_string());
    standard_fns.insert("sValidator".to_string());
    propagate_top_level_aliases(ctx.program, &mut standard_fns);

    let wrapper_map: FxHashMap<String, bool> = wrapper_fns
        .into_iter()
        .map(|name| {
            let is_std = standard_fns.contains(&name);
            (name, is_std)
        })
        .collect();

    (wrapper_map, pkgs.into_iter().collect())
}

#[derive(Default)]
struct HonoFactoryInfo {
    factory_classes: FxHashSet<String>,
    factory_class_spans: Vec<(usize, usize)>,
    create_factory_fns: FxHashSet<String>,
    create_middleware_fns: FxHashSet<String>,
}

/// Detect bundled `hono/factory` (`Factory`, `createFactory`, `createMiddleware`/`defineMiddleware`).
fn detect_hono_factory(ctx: &AdapterContext<'_>) -> HonoFactoryInfo {
    let mut info = HonoFactoryInfo::default();
    if let Some(prov) = ctx.provenance {
        for (local, origin) in &prov.cross_chunk_imports().symbols {
            if origin.package == "hono" {
                match origin.original_name.as_deref() {
                    Some("createFactory") => { info.create_factory_fns.insert(local.clone()); }
                    Some("createMiddleware" | "defineMiddleware") => {
                        info.create_middleware_fns.insert(local.clone());
                    }
                    _ => {}
                }
            }
        }
    }

    for stmt in &ctx.program.body {
        let sp = stmt.span();
        let src = &ctx.source[sp.start as usize..sp.end as usize];
        let pkg = ctx.provenance.map(|p| p.pkg_at(sp.start as usize));
        if src.contains("createHandlers") && src.contains("createMiddleware") && src.contains(".filter(")
        {
            collect_stmt_decl_names(stmt, &mut info.factory_classes);
            info.factory_class_spans
                .push((sp.start as usize, sp.end as usize));
        }
        if pkg == Some("hono") && src.contains("defineMiddleware") {
            collect_stmt_decl_names(stmt, &mut info.create_middleware_fns);
        }
    }

    if !info.factory_classes.is_empty() {
        for stmt in &ctx.program.body {
            let sp = stmt.span();
            let src = &ctx.source[sp.start as usize..sp.end as usize];
            if info
                .factory_classes
                .iter()
                .any(|fc| src.contains(&format!("new {fc}")))
            {
                collect_stmt_decl_names(stmt, &mut info.create_factory_fns);
            }
        }
        propagate_top_level_aliases(ctx.program, &mut info.create_factory_fns);
    }

    info.create_factory_fns.insert("createFactory".to_string());
    info.create_middleware_fns
        .insert("createMiddleware".to_string());
    info.create_middleware_fns
        .insert("defineMiddleware".to_string());
    info
}

#[derive(Default)]
struct OpenApiInfo {
    describe_route_fns: FxHashSet<String>,
    has_openapi_pkg: bool,
}

/// Detect `hono-openapi`'s `describeRoute` pure metadata middleware helper.
fn detect_hono_openapi(ctx: &AdapterContext<'_>) -> OpenApiInfo {
    let mut info = OpenApiInfo::default();
    if let Some(prov) = ctx.provenance {
        for (local, origin) in &prov.cross_chunk_imports().symbols {
            if origin.package == "hono-openapi" {
                info.has_openapi_pkg = true;
                if origin.original_name.as_deref() == Some("describeRoute") {
                    info.describe_route_fns.insert(local.clone());
                }
            }
        }
    }
    for stmt in &ctx.program.body {
        let sp = stmt.span();
        let src = &ctx.source[sp.start as usize..sp.end as usize];
        let pkg = ctx.provenance.map(|p| p.pkg_at(sp.start as usize));
        if pkg == Some("hono-openapi") {
            info.has_openapi_pkg = true;
            if src.contains("validateResponse") && src.contains("next(") {
                collect_stmt_decl_names(stmt, &mut info.describe_route_fns);
            }
        } else if src.contains("validateResponse")
            && src.contains("next(")
            && (src.contains("uniqueSymbol") || src.contains("describeRoute"))
        {
            collect_stmt_decl_names(stmt, &mut info.describe_route_fns);
        }
    }
    if !info.describe_route_fns.is_empty() {
        propagate_top_level_aliases(ctx.program, &mut info.describe_route_fns);
    }
    if info.has_openapi_pkg {
        info.describe_route_fns.insert("describeRoute".to_string());
    }
    info
}

/// Returns `true` when `expr` is `describeRoute(specs?)` with NO `validateResponse` option
/// (so at runtime it is a pure no-op pass-through middleware `async (_c, next) => await next()`).
fn is_pure_describe_route_call(expr: &Expression<'_>, openapi: &OpenApiInfo) -> bool {
    if openapi.describe_route_fns.is_empty() {
        return false;
    }
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return false;
    };
    let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
        return false;
    };
    if !openapi.describe_route_fns.contains(callee.name.as_str()) {
        return false;
    }
    if call.arguments.is_empty() {
        return true;
    }
    if call.arguments.len() != 1 {
        return false;
    }
    let Some(Expression::ObjectExpression(obj)) =
        call.arguments[0].as_expression().map(unwrap_parens)
    else {
        return false;
    };
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return false;
        };
        let key_name = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StringLiteral(s) => s.value.as_str().unwrap_or(""),
            _ => return false,
        };
        if key_name == "validateResponse" {
            match unwrap_parens(&p.value) {
                Expression::BooleanLiteral(b) if !b.value => {}
                _ => return false,
            }
        }
    }
    true
}

fn propagate_top_level_aliases(program: &oxc_ast::ast::Program<'_>, set: &mut FxHashSet<String>) {
    for _ in 0..3 {
        let prev = set.len();
        for stmt in &program.body {
            if let Statement::VariableDeclaration(vd) = stmt {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init)
                        && let Expression::Identifier(rhs) = unwrap_parens(init)
                            && set.contains(rhs.name.as_str()) {
                                set.insert(lhs.name.as_str().to_string());
                            }
                }
            }
        }
        if set.len() == prev {
            break;
        }
    }
}

fn collect_stmt_decl_names(stmt: &Statement<'_>, out: &mut FxHashSet<String>) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_binding_names(&d.id, out);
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

#[derive(Default)]
struct RefCollector {
    refs: FxHashSet<String>,
}

impl<'a> Visit<'a> for RefCollector {
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        self.refs.insert(it.name.as_str().to_string());
    }
}

fn is_zero_arg_create_factory(expr: &Expression<'_>, factory_info: &HonoFactoryInfo) -> bool {
    match unwrap_parens(expr) {
        Expression::CallExpression(c) if c.arguments.is_empty() => {
            matches!(unwrap_parens(&c.callee), Expression::Identifier(id) if factory_info.create_factory_fns.contains(id.name.as_str()))
        }
        Expression::NewExpression(ne) if ne.arguments.is_empty() => {
            matches!(unwrap_parens(&ne.callee), Expression::Identifier(id) if factory_info.factory_classes.contains(id.name.as_str()))
        }
        _ => false,
    }
}

fn is_new_hono_root<'a>(
    expr: &'a Expression<'a>,
    hono_classes: &FxHashSet<String>,
    factory_vars: &FxHashSet<String>,
) -> bool {
    let mut cur = unwrap_parens(expr);
    while let Expression::CallExpression(call) = cur {
        if let Some(me) = call.callee.as_member_expression() {
            if call.arguments.is_empty()
                && me.static_property_name().and_then(|s| s.as_str()) == Some("createApp")
                && matches!(unwrap_parens(me.object()), Expression::Identifier(id) if factory_vars.contains(id.name.as_str()))
            {
                return true;
            }
            cur = unwrap_parens(me.object());
        } else {
            break;
        }
    }
    if let Expression::NewExpression(ne) = cur
        && let Expression::Identifier(callee) = unwrap_parens(&ne.callee) {
            return hono_classes.contains(callee.name.as_str());
        }
    false
}

struct AnalyzedHonoApp {
    ir: HonoAppIr,
    init_start: usize,
    init_end: usize,
    /// `(start, end, replace_with_zero)`: `true` for sequence-expression elements, `false` for standalone statements.
    reg_spans: Vec<(usize, usize, bool)>,
    used_runtime: BTreeSet<&'static str>,
    /// True for function-scoped apps (emitted inline so lexical closures stay in scope).
    is_inline: bool,
}

struct MountedOnlyApp {
    var_name: String,
    init_start: usize,
    init_end: usize,
    reg_spans: Vec<(usize, usize, bool)>,
}

struct HonoAnalysisResult {
    apps: Vec<AnalyzedHonoApp>,
    mounted_only_apps: Vec<MountedOnlyApp>,
    uncompiled_apps: usize,
    elided_openapi: bool,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Clone)]
struct SubAppSnapshot {
    routes: Vec<RouteEntryIr>,
    on_error_handler: Option<String>,
    used_runtime: BTreeSet<&'static str>,
    /// Underlying aliased app names (e.g. `var posts_default = app;` -> `["app"]`) so
    /// compiling a parent that mounts `posts_default` also marks `app` as mounted.
    alias_targets: Vec<String>,
}

#[derive(Clone)]
struct FactorySubAppIr {
    routes: Vec<RouteEntryIr>,
    on_error_handler: Option<String>,
    used_runtime: BTreeSet<&'static str>,
    decl_span: (usize, usize),
}

/// Extract `strict: false` from `new Hono({ strict: false })`.
fn extract_strict_option(ne: &oxc_ast::ast::NewExpression<'_>) -> Option<bool> {
    if ne.arguments.is_empty() {
        return Some(true);
    }
    if ne.arguments.len() != 1 {
        return None;
    }
    let Some(Expression::ObjectExpression(obj)) = ne.arguments[0].as_expression().map(unwrap_parens)
    else {
        return None;
    };
    let mut strict = true;
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key_name = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StringLiteral(s) => s.value.as_str().unwrap_or(""),
            _ => return None,
        };
        if key_name == "strict" {
            if let Expression::BooleanLiteral(b) = unwrap_parens(&p.value) {
                strict = b.value;
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    Some(strict)
}

/// Try to parse a `zValidator("json", schema, hook?)` / `sValidator` / `vValidator` / `validator` call expression.
fn try_parse_validator(
    expr: &Expression<'_>,
    source: &str,
    hono_wrapper_fns: &FxHashMap<String, bool>,
) -> Option<ValidatorSpecIr> {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return None;
    };
    let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
        return None;
    };
    let &is_standard = hono_wrapper_fns.get(callee.name.as_str())?;
    if call.arguments.len() < 2 || call.arguments.len() > 3 {
        return None;
    }
    let target = get_static_string(call.arguments[0].as_expression()?)?;
    if !matches!(
        target.as_str(),
        "json" | "query" | "param" | "header" | "cookie" | "form"
    ) {
        return None;
    }
    let schema_span = call.arguments[1].as_expression()?.span();
    let schema_expr = source[schema_span.start as usize..schema_span.end as usize].to_string();
    let hook_expr = if call.arguments.len() == 3 {
        let hs = call.arguments[2].as_expression()?.span();
        Some(source[hs.start as usize..hs.end as usize].to_string())
    } else {
        None
    };
    Some(ValidatorSpecIr {
        target,
        schema_expr,
        hook_expr,
        is_standard,
    })
}

/// Unwrap `createMiddleware(fn)` / `factory.createMiddleware(fn)` to `fn`.
fn unwrap_create_middleware<'a>(
    expr: &'a Expression<'a>,
    factory_info: &HonoFactoryInfo,
    factory_vars: &FxHashSet<String>,
) -> &'a Expression<'a> {
    let u = unwrap_parens(expr);
    if let Expression::CallExpression(call) = u
        && call.arguments.len() == 1 {
            let is_cm = match unwrap_parens(&call.callee) {
                Expression::Identifier(id) => {
                    factory_info.create_middleware_fns.contains(id.name.as_str())
                }
                Expression::StaticMemberExpression(me) => {
                    matches!(
                        me.property.name.as_str(),
                        "createMiddleware" | "defineMiddleware"
                    ) && (matches!(unwrap_parens(&me.object), Expression::Identifier(id) if factory_vars.contains(id.name.as_str()))
                        || is_zero_arg_create_factory(&me.object, factory_info))
                }
                _ => false,
            };
            if is_cm
                && let Some(inner) = call.arguments[0].as_expression() {
                    return inner;
                }
        }
    u
}

/// Extract elements from `factory.createHandlers(h1, h2, ...)` or `createFactory().createHandlers(...)`.
fn try_extract_create_handlers<'a>(
    expr: &'a Expression<'a>,
    factory_info: &HonoFactoryInfo,
    factory_vars: &FxHashSet<String>,
) -> Option<Vec<&'a Expression<'a>>> {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return None;
    };
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if me.property.name.as_str() != "createHandlers" {
        return None;
    }
    let valid_recv = matches!(unwrap_parens(&me.object), Expression::Identifier(id) if factory_vars.contains(id.name.as_str()))
        || is_zero_arg_create_factory(&me.object, factory_info);
    if !valid_recv {
        return None;
    }
    let mut out = Vec::with_capacity(call.arguments.len());
    for arg in &call.arguments {
        let e = arg.as_expression()?;
        if !is_undefined_expr(e) {
            out.push(e);
        }
    }
    Some(out)
}

/// Expand handler argument list, resolving `...factory.createHandlers(...)`, `...handlersVar`,
/// unwrapping `createMiddleware(...)`, and eliding pure `describeRoute(...)`.
fn expand_handler_args<'a>(
    args: &'a [Argument<'a>],
    factory_info: &HonoFactoryInfo,
    factory_vars: &FxHashSet<String>,
    handler_arrays: &FxHashMap<String, Vec<&'a Expression<'a>>>,
    openapi: &OpenApiInfo,
    elided_openapi: &mut bool,
) -> Option<Vec<&'a Expression<'a>>> {
    let mut expanded = Vec::with_capacity(args.len());
    for arg in args {
        match arg {
            Argument::SpreadElement(sp) => {
                if let Some(elems) =
                    try_extract_create_handlers(&sp.argument, factory_info, factory_vars)
                {
                    expanded.extend(elems);
                } else if let Expression::Identifier(id) = unwrap_parens(&sp.argument) {
                    let bound = handler_arrays.get(id.name.as_str())?;
                    expanded.extend(bound.iter().copied());
                } else {
                    return None;
                }
            }
            _ => {
                let e = arg.as_expression()?;
                expanded.push(e);
            }
        }
    }

    let mut out = Vec::with_capacity(expanded.len());
    for e in expanded {
        let unwrapped = unwrap_create_middleware(e, factory_info, factory_vars);
        if is_pure_describe_route_call(unwrapped, openapi) {
            *elided_openapi = true;
            continue;
        }
        out.push(unwrapped);
    }
    Some(out)
}

#[expect(clippy::too_many_arguments)]
fn compile_handler_arg<'a>(
    expr: &'a Expression<'a>,
    source: &'a str,
    rt: &'a HonoRuntimeRefs,
    jsx_env: &'a HonoJsxEnv<'a>,
    hono_wrapper_fns: &FxHashMap<String, bool>,
    used_runtime: &mut BTreeSet<&'static str>,
    allow_scalarize: bool,
    param_names: &[String],
) -> CompiledHandlerIr {
    if let Some(val) = try_parse_validator(expr, source, hono_wrapper_fns) {
        // Custom validator hook `(result, c) => ...` may pass or destructure `c`.
        if val.hook_expr.is_some() {
            used_runtime.insert("ctx_bound");
        }
        let s = expr.span();
        return CompiledHandlerIr {
            raw_fn_source: source[s.start as usize..s.end as usize].to_string(),
            scalar_body_js: None,
            scalar_expr_js: None,
            scalar_is_async: false,
            scalar_uses_query: false,
            needs_full_ctx: true,
            validator: Some(val),
        };
    }
    if allow_scalarize
        && let Some(mut scalar) =
            scalarize_handler(expr, source, rt, jsx_env, used_runtime, param_names)
    {
        scalar.raw_fn_source =
            specialize_full_ctx_handler_js(expr, source, rt, jsx_env, used_runtime, 0);
        return scalar;
    }
    CompiledHandlerIr {
        raw_fn_source: specialize_full_ctx_handler_js(expr, source, rt, jsx_env, used_runtime, 0),
        scalar_body_js: None,
        scalar_expr_js: None,
        scalar_is_async: false,
        scalar_uses_query: false,
        needs_full_ctx: true,
        validator: None,
    }
}

struct CallApplyEnv<'a> {
    source: &'a str,
    rt: &'a HonoRuntimeRefs,
    jsx_env: &'a HonoJsxEnv<'a>,
    hono_classes: &'a FxHashSet<String>,
    hono_wrapper_fns: &'a FxHashMap<String, bool>,
    factory_info: &'a HonoFactoryInfo,
    factory_vars: &'a FxHashSet<String>,
    handler_arrays: &'a FxHashMap<String, Vec<&'a Expression<'a>>>,
    openapi: &'a OpenApiInfo,
    known_sub_apps: &'a FxHashMap<String, SubAppSnapshot>,
    factory_sub_apps: &'a FxHashMap<String, FactorySubAppIr>,
}

#[derive(Default)]
struct CallApplyTarget {
    routes: Vec<RouteEntryIr>,
    on_error: Option<String>,
    on_error_span: Option<(usize, usize)>,
    not_found: Option<String>,
    not_found_span: Option<(usize, usize)>,
    used_runtime: BTreeSet<&'static str>,
    mounted_subs: Vec<String>,
    mounted_arg_spans: Vec<(usize, usize)>,
    elided_openapi: bool,
    final_prefix: String,
}

fn mount_sub_routes(
    joined_prefix: &str,
    sub_routes: &[RouteEntryIr],
    sub_err: &Option<String>,
    sub_rt: &BTreeSet<&'static str>,
    mount_eval_span: Option<(usize, usize)>,
    target: &mut CallApplyTarget,
) -> Result<(), HonoFallbackError> {
    target.used_runtime.extend(sub_rt.iter().copied());
    for r in sub_routes {
        let mut cloned = r.clone();
        if cloned.eval_span.is_none() {
            cloned.eval_span = mount_eval_span;
        }
        let np = if cloned.path.raw == "*" || cloned.path.raw == "/*" {
            if joined_prefix == "/" {
                "*".to_string()
            } else {
                join_hono_paths(joined_prefix, "*")
            }
        } else {
            join_hono_paths(joined_prefix, &cloned.path.raw)
        };
        cloned.path = parse_hono_path(&np);
        if cloned.path.has_embedded_wildcard {
            return Err(HonoFallbackError::UnsupportedWildcardPath {
                path: cloned.path.raw,
            });
        }
        if cloned.path.param_names != r.path.param_names {
            for h in &mut cloned.handlers {
                h.scalar_body_js = None;
                h.scalar_expr_js = None;
                h.needs_full_ctx = true;
            }
        }
        if cloned.sub_on_error.is_none() {
            cloned.sub_on_error = sub_err.clone();
        }
        target.routes.push(cloned);
    }
    Ok(())
}

/// Apply a sequence of chained calls (`app.get(...).post(...).route(...)`) to an app's route list.
fn apply_hono_calls<'a>(
    calls: &[&'a CallExpression<'a>],
    env: &CallApplyEnv<'a>,
    base_prefix: &str,
    eval_span: Option<(usize, usize)>,
    target: &mut CallApplyTarget,
) -> Result<(), HonoFallbackError> {
    let mut cur_prefix = base_prefix.to_string();
    let mut chained_path: Option<String> = None;

    for call in calls {
        let Some(method_name) = call
            .callee
            .as_member_expression()
            .and_then(MemberExpression::static_property_name)
            .and_then(|s| s.as_str())
        else {
            return Err(HonoFallbackError::NonStaticMemberCall);
        };

        if method_name == "basePath" {
            if call.arguments.len() != 1 {
                return Err(HonoFallbackError::InvalidArity {
                    method: "basePath",
                    expected: "1 argument",
                });
            }
            let Some(p) = call.arguments[0]
                .as_expression()
                .and_then(get_static_string)
            else {
                return Err(HonoFallbackError::DynamicArgument {
                    method: "basePath".to_string(),
                    detail: "argument",
                });
            };
            cur_prefix = join_hono_paths(&cur_prefix, &p);
            continue;
        }

        if method_name == "onError" {
            if call.arguments.len() != 1 {
                return Err(HonoFallbackError::InvalidArity {
                    method: "onError",
                    expected: "1 argument",
                });
            }
            let Some(e) = call.arguments[0].as_expression() else {
                return Err(HonoFallbackError::SpreadArgument {
                    method: "onError",
                    detail: "argument",
                });
            };
            target.on_error = Some(specialize_full_ctx_handler_js(
                e,
                env.source,
                env.rt,
                env.jsx_env,
                &mut target.used_runtime,
                1,
            ));
            target.on_error_span = eval_span;
            continue;
        }

        if method_name == "notFound" {
            if call.arguments.len() != 1 {
                return Err(HonoFallbackError::InvalidArity {
                    method: "notFound",
                    expected: "1 argument",
                });
            }
            let Some(e) = call.arguments[0].as_expression() else {
                return Err(HonoFallbackError::SpreadArgument {
                    method: "notFound",
                    detail: "argument",
                });
            };
            target.not_found = Some(specialize_full_ctx_handler_js(
                e,
                env.source,
                env.rt,
                env.jsx_env,
                &mut target.used_runtime,
                0,
            ));
            target.not_found_span = eval_span;
            continue;
        }

        if method_name == "use" {
            if call.arguments.is_empty() {
                return Err(HonoFallbackError::MissingArguments {
                    method: "use".to_string(),
                });
            }
            let (raw_path, start_idx) = if let Some(p) = call.arguments[0]
                .as_expression()
                .and_then(get_static_string)
            {
                (p, 1)
            } else {
                ("*".to_string(), 0)
            };
            if start_idx >= call.arguments.len() {
                return Err(HonoFallbackError::MissingHandler {
                    method: "use".to_string(),
                });
            }
            let full_path = if raw_path == "*" || raw_path == "/*" {
                if cur_prefix.is_empty() || cur_prefix == "/" {
                    "*".to_string()
                } else {
                    join_hono_paths(&cur_prefix, "*")
                }
            } else {
                join_hono_paths(&cur_prefix, &raw_path)
            };
            let Some(exprs) = expand_handler_args(
                &call.arguments[start_idx..],
                env.factory_info,
                env.factory_vars,
                env.handler_arrays,
                env.openapi,
                &mut target.elided_openapi,
            ) else {
                return Err(HonoFallbackError::UnsupportedHandler {
                    method: "use".to_string(),
                });
            };
            if exprs.is_empty() {
                continue;
            }
            let handlers = exprs
                .into_iter()
                .map(|e| {
                    compile_handler_arg(
                        e,
                        env.source,
                        env.rt,
                        env.jsx_env,
                        env.hono_wrapper_fns,
                        &mut target.used_runtime,
                        false,
                        &[],
                    )
                })
                .collect();
            let parsed_path = parse_hono_path(&full_path);
            if parsed_path.has_embedded_wildcard {
                return Err(HonoFallbackError::UnsupportedWildcardPath {
                    path: parsed_path.raw,
                });
            }
            target.routes.push(RouteEntryIr {
                method: HttpMethod::All,
                path: parsed_path,
                handlers,
                is_middleware: true,
                sub_on_error: None,
                eval_span,
            });
            continue;
        }

        if method_name == "route" {
            if call.arguments.len() != 2 {
                return Err(HonoFallbackError::InvalidArity {
                    method: "route",
                    expected: "2 arguments",
                });
            }
            let Some(sub_prefix) = call.arguments[0]
                .as_expression()
                .and_then(get_static_string)
            else {
                return Err(HonoFallbackError::DynamicArgument {
                    method: "route".to_string(),
                    detail: "prefix",
                });
            };
            let Some(sub_arg) = call.arguments[1].as_expression() else {
                return Err(HonoFallbackError::SpreadArgument {
                    method: "route",
                    detail: "argument",
                });
            };
            let joined_prefix = join_hono_paths(&cur_prefix, &sub_prefix);

            // Case 1: `app.route("/prefix", subVar)` (including pure esbuild default-export aliases)
            if let Expression::Identifier(sub_id) = unwrap_parens(sub_arg) {
                let sname = sub_id.name.as_str();
                if let Some(sub) = env.known_sub_apps.get(sname) {
                    target.mounted_subs.push(sname.to_string());
                    target
                        .mounted_subs
                        .extend(sub.alias_targets.iter().cloned());
                    target
                        .mounted_arg_spans
                        .push((sub_id.span.start as usize, sub_id.span.end as usize));
                    mount_sub_routes(
                        &joined_prefix,
                        &sub.routes,
                        &sub.on_error_handler,
                        &sub.used_runtime,
                        eval_span,
                        target,
                    )?;
                    continue;
                }
            }

            // Case 2: `app.route("/prefix", createSub())` (zero-arg factory call!)
            if let Expression::CallExpression(fc) = unwrap_parens(sub_arg)
                && fc.arguments.is_empty()
                && let Expression::Identifier(fid) = unwrap_parens(&fc.callee)
                && let Some(fac) = env.factory_sub_apps.get(fid.name.as_str())
            {
                mount_sub_routes(
                    &joined_prefix,
                    &fac.routes,
                    &fac.on_error_handler,
                    &fac.used_runtime,
                    eval_span,
                    target,
                )?;
                continue;
            }

            // Case 3: `app.route("/prefix", new Hono().get(...))` (inline sub-app chain!)
            if let Some(unwound) =
                unwind_new_hono_chain(sub_arg, env.hono_classes, env.factory_vars)
            {
                let mut inline_target = CallApplyTarget::default();
                apply_hono_calls(&unwound.calls, env, "", eval_span, &mut inline_target)?;
                if inline_target.not_found.is_some() {
                    return Err(HonoFallbackError::UnrecognizedSubApp);
                }
                target.mounted_subs.extend(inline_target.mounted_subs);
                target
                    .mounted_arg_spans
                    .extend(inline_target.mounted_arg_spans);
                target.elided_openapi |= inline_target.elided_openapi;
                mount_sub_routes(
                    &joined_prefix,
                    &inline_target.routes,
                    &inline_target.on_error,
                    &inline_target.used_runtime,
                    eval_span,
                    target,
                )?;
                continue;
            }
            return Err(HonoFallbackError::UnrecognizedSubApp);
        }

        if method_name == "on" {
            if call.arguments.len() < 3 {
                return Err(HonoFallbackError::InvalidArity {
                    method: "on",
                    expected: "at least 3 arguments",
                });
            }
            let Some(m_arg) = call.arguments[0].as_expression() else {
                return Err(HonoFallbackError::SpreadArgument {
                    method: "on",
                    detail: "method",
                });
            };
            let mut methods = Vec::new();
            if let Some(ms) = get_static_string(m_arg) {
                let Some(hm) = HttpMethod::from_hono_method(&ms) else {
                    return Err(HonoFallbackError::UnsupportedHttpMethod { method: ms });
                };
                methods.push(hm);
            } else if let Expression::ArrayExpression(arr) = unwrap_parens(m_arg) {
                for el in &arr.elements {
                    let Some(ms) = el.as_expression().and_then(get_static_string) else {
                        return Err(HonoFallbackError::DynamicArgument {
                            method: "on".to_string(),
                            detail: "method array element",
                        });
                    };
                    let Some(hm) = HttpMethod::from_hono_method(&ms) else {
                        return Err(HonoFallbackError::UnsupportedHttpMethod { method: ms });
                    };
                    methods.push(hm);
                }
            } else {
                return Err(HonoFallbackError::DynamicArgument {
                    method: "on".to_string(),
                    detail: "method",
                });
            }
            let Some(raw_path) = call.arguments[1]
                .as_expression()
                .and_then(get_static_string)
            else {
                return Err(HonoFallbackError::DynamicArgument {
                    method: "on".to_string(),
                    detail: "path",
                });
            };
            let full_path = join_hono_paths(&cur_prefix, &raw_path);
            let Some(exprs) = expand_handler_args(
                &call.arguments[2..],
                env.factory_info,
                env.factory_vars,
                env.handler_arrays,
                env.openapi,
                &mut target.elided_openapi,
            ) else {
                return Err(HonoFallbackError::UnsupportedHandler {
                    method: "on".to_string(),
                });
            };
            if exprs.is_empty() {
                return Err(HonoFallbackError::MissingHandler {
                    method: "on".to_string(),
                });
            }
            let handlers: Vec<CompiledHandlerIr> = exprs
                .into_iter()
                .map(|e| {
                    compile_handler_arg(
                        e,
                        env.source,
                        env.rt,
                        env.jsx_env,
                        env.hono_wrapper_fns,
                        &mut target.used_runtime,
                        false,
                        &[],
                    )
                })
                .collect();
            let parsed_path = parse_hono_path(&full_path);
            if parsed_path.has_embedded_wildcard {
                return Err(HonoFallbackError::UnsupportedWildcardPath {
                    path: parsed_path.raw,
                });
            }
            for hm in methods {
                target.routes.push(RouteEntryIr {
                    method: hm,
                    path: parsed_path.clone(),
                    handlers: handlers.clone(),
                    is_middleware: false,
                    sub_on_error: None,
                    eval_span,
                });
            }
            continue;
        }

        // Standard HTTP methods: get/post/put/delete/patch/options/head/all
        let Some(http_method) = HttpMethod::from_hono_method(method_name) else {
            return Err(HonoFallbackError::UnsupportedHonoMethod {
                method: method_name.to_string(),
            });
        };
        if call.arguments.is_empty() {
            return Err(HonoFallbackError::MissingArguments {
                method: method_name.to_string(),
            });
        }
        let (full_path, handler_slice) = if let Some(raw_path) = call.arguments[0]
            .as_expression()
            .and_then(get_static_string)
        {
            let fp = join_hono_paths(&cur_prefix, &raw_path);
            chained_path = Some(fp.clone());
            (fp, &call.arguments[1..])
        } else {
            // Only treat arg[0] as a pathless handler when it is syntactically a function/arrow,
            // spread (`...handlers`), validator call, or `createMiddleware(...)` — NEVER a dynamic
            // path expression like `app.get(dynamicPath, handler)`!
            let arg0_is_handler = match &call.arguments[0] {
                Argument::SpreadElement(_) => true,
                other => other.as_expression().is_some_and(|e| {
                    let u = unwrap_parens(e);
                    matches!(
                        u,
                        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
                    ) || try_parse_validator(u, env.source, env.hono_wrapper_fns).is_some()
                        || is_pure_describe_route_call(u, env.openapi)
                        || !std::ptr::eq(
                            unwrap_create_middleware(u, env.factory_info, env.factory_vars),
                            u,
                        )
                }),
            };
            if !arg0_is_handler {
                return Err(HonoFallbackError::DynamicArgument {
                    method: method_name.to_string(),
                    detail: "path argument",
                });
            }
            if let Some(prev) = &chained_path {
                (prev.clone(), &call.arguments[..])
            } else if cur_prefix.is_empty() {
                ("/".to_string(), &call.arguments[..])
            } else {
                (cur_prefix.clone(), &call.arguments[..])
            }
        };
        if handler_slice.is_empty() {
            return Err(HonoFallbackError::MissingHandler {
                method: method_name.to_string(),
            });
        }
        let parsed_path = parse_hono_path(&full_path);
        if parsed_path.has_embedded_wildcard {
            return Err(HonoFallbackError::UnsupportedWildcardPath {
                path: parsed_path.raw,
            });
        }
        let Some(exprs) = expand_handler_args(
            handler_slice,
            env.factory_info,
            env.factory_vars,
            env.handler_arrays,
            env.openapi,
            &mut target.elided_openapi,
        ) else {
            return Err(HonoFallbackError::UnsupportedHandler {
                method: method_name.to_string(),
            });
        };
        if exprs.is_empty() {
            return Err(HonoFallbackError::NoRunnableHandler {
                method: method_name.to_string(),
            });
        }
        let single_handler = exprs.len() == 1;
        let handlers = exprs
            .into_iter()
            .map(|e| {
                compile_handler_arg(
                    e,
                    env.source,
                    env.rt,
                    env.jsx_env,
                    env.hono_wrapper_fns,
                    &mut target.used_runtime,
                    single_handler,
                    &parsed_path.param_names,
                )
            })
            .collect();
        target.routes.push(RouteEntryIr {
            method: http_method,
            path: parsed_path,
            handlers,
            is_middleware: false,
            sub_on_error: None,
            eval_span,
        });
    }
    target.final_prefix = cur_prefix;
    Ok(())
}

struct UnwoundHonoInit<'a> {
    strict: bool,
    calls: Vec<&'a CallExpression<'a>>,
}

/// Unwind a chained expression `new Hono(...).get(...).post(...)` or `factory.createApp().get(...)`.
fn unwind_new_hono_chain<'a>(
    expr: &'a Expression<'a>,
    hono_classes: &FxHashSet<String>,
    factory_vars: &FxHashSet<String>,
) -> Option<UnwoundHonoInit<'a>> {
    let mut calls: Vec<&'a CallExpression<'a>> = Vec::new();
    let mut cur = unwrap_parens(expr);
    while let Expression::CallExpression(call) = cur {
        {
            let me = call.callee.as_member_expression()?;
            if call.arguments.is_empty()
                && me.static_property_name().and_then(|s| s.as_str()) == Some("createApp")
                && matches!(unwrap_parens(me.object()), Expression::Identifier(id) if factory_vars.contains(id.name.as_str()))
            {
                calls.reverse();
                return Some(UnwoundHonoInit {
                    strict: true,
                    calls,
                });
            }
            calls.push(call.as_ref());
            cur = unwrap_parens(me.object());
        }
    }
    let Expression::NewExpression(ne) = cur else {
        return None;
    };
    let Expression::Identifier(callee) = unwrap_parens(&ne.callee) else {
        return None;
    };
    if !hono_classes.contains(callee.name.as_str()) {
        return None;
    }
    let strict = extract_strict_option(ne)?;
    calls.reverse();
    Some(UnwoundHonoInit { strict, calls })
}

/// Pass 0: Bottom-up fixpoint extraction of zero-arg factory sub-routers:
/// - `function createSub() { const s = new Hono(); s.get(...); return s; }`
/// - `function createSub() { return new Hono().get(...); }`
/// - `const createSub = () => new Hono().get(...);`
#[expect(clippy::too_many_arguments)]
fn extract_factory_sub_apps<'a>(
    ctx: &'a AdapterContext<'a>,
    hono_classes: &FxHashSet<String>,
    hono_wrapper_fns: &FxHashMap<String, bool>,
    factory_info: &HonoFactoryInfo,
    top_factory_vars: &FxHashSet<String>,
    top_handler_arrays: &FxHashMap<String, Vec<&'a Expression<'a>>>,
    openapi: &OpenApiInfo,
    rt: &HonoRuntimeRefs,
    jsx_env: &'a HonoJsxEnv<'a>,
) -> FxHashMap<String, FactorySubAppIr> {
    let mut factories: FxHashMap<String, FactorySubAppIr> = FxHashMap::default();
    let empty_subs = FxHashMap::default();

    struct FactoryCandidate<'a> {
        name: &'a str,
        params_empty: bool,
        body_opt: Option<&'a FunctionBody<'a>>,
        expr_opt: Option<&'a Expression<'a>>,
        decl_span: (usize, usize),
    }

    for _round in 0..4 {
        let prev_len = factories.len();
        for stmt in &ctx.program.body {
            let mut candidates: Vec<FactoryCandidate<'a>> = Vec::new();
            match stmt {
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        candidates.push(FactoryCandidate {
                            name: id.name.as_str(),
                            params_empty: f.params.items.is_empty() && f.params.rest.is_none(),
                            body_opt: f.body.as_deref(),
                            expr_opt: None,
                            decl_span: (stmt.span().start as usize, stmt.span().end as usize),
                        });
                    }
                }
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let (BindingPattern::BindingIdentifier(id), Some(init)) =
                            (&d.id, &d.init)
                        {
                            let decl_span = (d.span.start as usize, d.span.end as usize);
                            match unwrap_parens(init) {
                                Expression::FunctionExpression(f) => {
                                    candidates.push(FactoryCandidate {
                                        name: id.name.as_str(),
                                        params_empty: f.params.items.is_empty()
                                            && f.params.rest.is_none(),
                                        body_opt: f.body.as_deref(),
                                        expr_opt: None,
                                        decl_span,
                                    });
                                }
                                Expression::ArrowFunctionExpression(a) => match &a.body {
                                    ArrowFunctionBody::FunctionBody(fb) => {
                                        candidates.push(FactoryCandidate {
                                            name: id.name.as_str(),
                                            params_empty: a.params.items.is_empty()
                                                && a.params.rest.is_none(),
                                            body_opt: Some(fb.as_ref()),
                                            expr_opt: None,
                                            decl_span,
                                        });
                                    }
                                    other => {
                                        candidates.push(FactoryCandidate {
                                            name: id.name.as_str(),
                                            params_empty: a.params.items.is_empty()
                                                && a.params.rest.is_none(),
                                            body_opt: None,
                                            expr_opt: other.as_expression(),
                                            decl_span,
                                        });
                                    }
                                },
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }

            for FactoryCandidate {
                name,
                params_empty,
                body_opt,
                expr_opt,
                decl_span,
            } in candidates
            {
                if !params_empty || factories.contains_key(name) {
                    continue;
                }

                let apply_env = CallApplyEnv {
                    source: ctx.source,
                    rt,
                    jsx_env,
                    hono_classes,
                    hono_wrapper_fns,
                    factory_info,
                    factory_vars: top_factory_vars,
                    handler_arrays: top_handler_arrays,
                    openapi,
                    known_sub_apps: &empty_subs,
                    factory_sub_apps: &factories,
                };

                let mut target = CallApplyTarget {
                    routes: Vec::new(),
                    on_error: None,
                    on_error_span: None,
                    not_found: None,
                    not_found_span: None,
                    used_runtime: BTreeSet::new(),
                    mounted_subs: Vec::new(),
                    mounted_arg_spans: Vec::new(),
                    elided_openapi: false,
                    final_prefix: String::new(),
                };

                // Expression-body arrow: `() => new Hono().get(...)`
                if let Some(expr) = expr_opt {
                    if let Some(unwound) =
                        unwind_new_hono_chain(expr, hono_classes, top_factory_vars)
                        && apply_hono_calls(&unwound.calls, &apply_env, "", None, &mut target)
                            .is_ok()
                        && target.not_found.is_none()
                    {
                        factories.insert(
                            name.to_string(),
                            FactorySubAppIr {
                                routes: target.routes,
                                on_error_handler: target.on_error,
                                used_runtime: target.used_runtime,
                                decl_span,
                            },
                        );
                    }
                    continue;
                }

                let Some(fb) = body_opt else { continue };
                if fb.statements.is_empty() {
                    continue;
                }

                // Single-statement `return new Hono().get(...)`
                if fb.statements.len() == 1 {
                    if let Statement::ReturnStatement(ret) = &fb.statements[0]
                        && let Some(arg) = &ret.argument
                        && let Some(unwound) =
                            unwind_new_hono_chain(arg, hono_classes, top_factory_vars)
                        && apply_hono_calls(&unwound.calls, &apply_env, "", None, &mut target)
                            .is_ok()
                        && target.not_found.is_none()
                    {
                        factories.insert(
                            name.to_string(),
                            FactorySubAppIr {
                                routes: target.routes,
                                on_error_handler: target.on_error,
                                used_runtime: target.used_runtime,
                                decl_span,
                            },
                        );
                    }
                    continue;
                }

                // Multi-statement `const s = new Hono(); s.get(...), s.post(...); return s;`
                // or `const s = new Hono(); return s.get(...), s;`
                let Statement::VariableDeclaration(first_vd) = &fb.statements[0] else {
                    continue;
                };
                if first_vd.declarations.len() != 1 {
                    continue;
                }
                let fd = &first_vd.declarations[0];
                let (BindingPattern::BindingIdentifier(local_id), Some(init)) = (&fd.id, &fd.init)
                else {
                    continue;
                };
                let Some(unwound) = unwind_new_hono_chain(init, hono_classes, top_factory_vars)
                else {
                    continue;
                };
                let local_name = local_id.name.as_str();
                let Some(Statement::ReturnStatement(last_ret)) = fb.statements.last() else {
                    continue;
                };
                let Some(ret_arg) = &last_ret.argument else {
                    continue;
                };
                let mut reg_exprs: Vec<&Expression<'a>> = Vec::new();
                let mut ok = true;
                for mid in &fb.statements[1..fb.statements.len() - 1] {
                    let Statement::ExpressionStatement(es) = mid else {
                        ok = false;
                        break;
                    };
                    if let Expression::SequenceExpression(seq) = unwrap_parens(&es.expression) {
                        for e in &seq.expressions {
                            reg_exprs.push(e);
                        }
                    } else {
                        reg_exprs.push(&es.expression);
                    }
                }
                if !ok {
                    continue;
                }
                match unwrap_parens(ret_arg) {
                    Expression::Identifier(rid) if rid.name.as_str() == local_name => {}
                    Expression::SequenceExpression(seq) if seq.expressions.len() >= 2 => {
                        if !matches!(
                            seq.expressions.last().map(unwrap_parens),
                            Some(Expression::Identifier(rid)) if rid.name.as_str() == local_name
                        ) {
                            continue;
                        }
                        for e in &seq.expressions[..seq.expressions.len() - 1] {
                            reg_exprs.push(e);
                        }
                    }
                    _ => continue,
                }

                ok = apply_hono_calls(&unwound.calls, &apply_env, "", None, &mut target).is_ok();
                let base_prefix = target.final_prefix.clone();
                if ok {
                    for expr in reg_exprs {
                        let mut calls: Vec<&CallExpression<'_>> = Vec::new();
                        let mut cur = unwrap_parens(expr);
                        while let Expression::CallExpression(c) = cur {
                            if let Some(me) = c.callee.as_member_expression() {
                                calls.push(c.as_ref());
                                cur = unwrap_parens(me.object());
                            } else {
                                break;
                            }
                        }
                        if !matches!(cur, Expression::Identifier(id) if id.name.as_str() == local_name)
                            || calls.is_empty()
                        {
                            ok = false;
                            break;
                        }
                        calls.reverse();
                        if apply_hono_calls(&calls, &apply_env, &base_prefix, None, &mut target)
                            .is_err()
                        {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && target.not_found.is_none() {
                    factories.insert(
                        name.to_string(),
                        FactorySubAppIr {
                            routes: target.routes,
                            on_error_handler: target.on_error,
                            used_runtime: target.used_runtime,
                            decl_span,
                        },
                    );
                }
            }
        }
        if factories.len() == prev_len {
            break;
        }
    }

    factories
}

/// Detect top-level functions/const-fns whose parameter is only accessed via `.fetch`/`.request` or `new Proxy(param, ...)`.
fn collect_fetch_only_wrappers(program: &oxc_ast::ast::Program<'_>) -> FxHashSet<String> {
    let mut wrappers = FxHashSet::default();
    wrappers.insert("withSentry".to_string());
    wrappers.insert("instrument".to_string());

    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let (Some(id), Some(body)) = (&f.id, &f.body)
                    && f.params.items.len() <= 2 && params_use_fetch_only(&f.params, body) {
                        wrappers.insert(id.name.as_str().to_string());
                    }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        match unwrap_parens(init) {
                            Expression::FunctionExpression(f) => {
                                if let Some(body) = &f.body
                                    && f.params.items.len() <= 2
                                        && params_use_fetch_only(&f.params, body)
                                    {
                                        wrappers.insert(id.name.as_str().to_string());
                                    }
                            }
                            Expression::ArrowFunctionExpression(a)
                                if a.params.items.len() <= 2 => {
                                    match &a.body {
                                        ArrowFunctionBody::FunctionBody(body) => {
                                            if params_use_fetch_only(&a.params, body) {
                                                wrappers.insert(id.name.as_str().to_string());
                                            }
                                        }
                                        other => {
                                            if let Some(e) = other.as_expression()
                                                && expr_uses_param_fetch_only(&a.params, e) {
                                                    wrappers.insert(id.name.as_str().to_string());
                                                }
                                        }
                                    }
                                }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    wrappers
}

fn params_use_fetch_only(
    params: &oxc_ast::ast::FormalParameters<'_>,
    body: &FunctionBody<'_>,
) -> bool {
    for p in &params.items {
        if let BindingPattern::BindingIdentifier(pid) = &p.pattern {
            let mut v = ParamFetchOnlyVisitor {
                param: pid.name.as_str(),
                saw_fetch_or_proxy: false,
                escaped: false,
            };
            v.visit_function_body(body);
            if v.saw_fetch_or_proxy && !v.escaped {
                return true;
            }
        }
    }
    false
}

fn expr_uses_param_fetch_only(
    params: &oxc_ast::ast::FormalParameters<'_>,
    expr: &Expression<'_>,
) -> bool {
    for p in &params.items {
        if let BindingPattern::BindingIdentifier(pid) = &p.pattern {
            let mut v = ParamFetchOnlyVisitor {
                param: pid.name.as_str(),
                saw_fetch_or_proxy: false,
                escaped: false,
            };
            v.visit_expression(expr);
            if v.saw_fetch_or_proxy && !v.escaped {
                return true;
            }
        }
    }
    false
}

struct ParamFetchOnlyVisitor<'a> {
    param: &'a str,
    saw_fetch_or_proxy: bool,
    escaped: bool,
}

impl<'a> Visit<'a> for ParamFetchOnlyVisitor<'_> {
    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&me.object)
            && id.name.as_str() == self.param {
                if matches!(me.property.name.as_str(), "fetch" | "request") {
                    self.saw_fetch_or_proxy = true;
                    return;
                } else {
                    self.escaped = true;
                    return;
                }
            }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_new_expression(&mut self, ne: &oxc_ast::ast::NewExpression<'a>) {
        if let Expression::Identifier(cid) = unwrap_parens(&ne.callee)
            && cid.name.as_str() == "Proxy"
                && let Some(a0) = ne.arguments.first().and_then(|a| a.as_expression())
                    && matches!(unwrap_parens(a0), Expression::Identifier(id) if id.name.as_str() == self.param)
                    {
                        self.saw_fetch_or_proxy = true;
                        for arg in ne.arguments.iter().skip(1) {
                            self.visit_argument(arg);
                        }
                        return;
                    }
        walk::walk_new_expression(self, ne);
    }

    fn visit_unary_expression(&mut self, ue: &oxc_ast::ast::UnaryExpression<'a>) {
        if matches!(
            ue.operator,
            UnaryOperator::Typeof | UnaryOperator::LogicalNot
        )
            && matches!(unwrap_parens(&ue.argument), Expression::Identifier(id) if id.name.as_str() == self.param)
            {
                return;
            }
        walk::walk_unary_expression(self, ue);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.param {
            self.escaped = true;
        }
    }
}

struct AppState {
    var_name: String,
    is_const_decl: bool,
    init_start: usize,
    init_end: usize,
    strict_trailing_slash: bool,
    base_path: String,
    routes: Vec<RouteEntryIr>,
    on_error_handler: Option<String>,
    on_error_span: Option<(usize, usize)>,
    not_found_handler: Option<String>,
    not_found_span: Option<(usize, usize)>,
    /// `(start, end, replace_with_zero)` for each accepted route registration.
    reg_spans: Vec<(usize, usize, bool)>,
    /// Exact byte spans of the root `app` receiver identifiers in `app.get(...)` registration statements.
    reg_receiver_spans: FxHashSet<(usize, usize)>,
    /// Exact byte spans of `sub` identifier arguments mounted via `app.route(prefix, sub)`.
    /// Only allowed in `EscapeChecker` while THIS parent `app` remains compilable!
    mounted_arg_spans: Vec<(usize, usize)>,
    mounted_subs: Vec<String>,
    used_runtime: BTreeSet<&'static str>,
    fallback_reason: Option<HonoFallbackError>,
    is_factory_alias: bool,
    /// For pure sub-app aliases (`var posts_default = app;`), stores `(target_name, rhs_span)`.
    /// `rhs_span` is only permitted in `EscapeChecker` while THIS alias remains supported!
    alias_target: Option<(String, (usize, usize))>,
    elided_openapi: bool,
}

impl AppState {
    fn is_supported(&self) -> bool {
        self.fallback_reason.is_none()
    }
}

/// Build a snapshot of all currently supported sub-apps (resolving pure alias chains like
/// `var posts_default = app;`), including outer-scope snapshots.
fn build_sub_snapshot_from_apps(
    apps: &FxHashMap<String, AppState>,
    outer_sub_apps: &FxHashMap<String, SubAppSnapshot>,
    skip_name: Option<&str>,
) -> FxHashMap<String, SubAppSnapshot> {
    let mut snap = outer_sub_apps.clone();
    for (k, a) in apps {
        if skip_name == Some(k.as_str()) || !a.is_supported() {
            continue;
        }
        if a.alias_target.is_none() {
            snap.insert(
                k.clone(),
                SubAppSnapshot {
                    routes: a.routes.clone(),
                    on_error_handler: a.on_error_handler.clone(),
                    used_runtime: a.used_runtime.clone(),
                    alias_targets: Vec::new(),
                },
            );
            continue;
        }
        // Follow alias chain cycle-safely (max 16 hops), verifying every hop is supported.
        let mut targets = Vec::new();
        let mut cur_name = k.as_str();
        let mut resolved: Option<SubAppSnapshot> = None;
        for _ in 0..16 {
            let Some(cur_app) = apps.get(cur_name) else {
                if let Some(outer) = outer_sub_apps.get(cur_name) {
                    let mut out = outer.clone();
                    out.alias_targets.extend(targets);
                    resolved = Some(out);
                }
                break;
            };
            if !cur_app.is_supported() {
                break;
            }
            if let Some((next_name, _)) = &cur_app.alias_target {
                if skip_name == Some(next_name.as_str()) || targets.contains(next_name) {
                    break;
                }
                targets.push(next_name.clone());
                cur_name = next_name.as_str();
            } else {
                resolved = Some(SubAppSnapshot {
                    routes: cur_app.routes.clone(),
                    on_error_handler: cur_app.on_error_handler.clone(),
                    used_runtime: cur_app.used_runtime.clone(),
                    alias_targets: targets,
                });
                break;
            }
        }
        if let Some(s) = resolved {
            snap.insert(k.clone(), s);
        }
    }
    snap
}

struct ScopePass1<'a> {
    apps: FxHashMap<String, AppState>,
    order: Vec<String>,
    factory_vars: FxHashSet<String>,
    handler_arrays: FxHashMap<String, Vec<&'a Expression<'a>>>,
}

#[expect(clippy::too_many_arguments)]
fn pass1_collect_scope<'a>(
    stmts: &'a [Statement<'a>],
    source: &'a str,
    rt: &'a HonoRuntimeRefs,
    jsx_env: &'a HonoJsxEnv<'a>,
    hono_classes: &FxHashSet<String>,
    hono_wrapper_fns: &FxHashMap<String, bool>,
    factory_info: &HonoFactoryInfo,
    outer_factory_vars: &FxHashSet<String>,
    outer_handler_arrays: &FxHashMap<String, Vec<&'a Expression<'a>>>,
    openapi: &OpenApiInfo,
    outer_sub_apps: &FxHashMap<String, SubAppSnapshot>,
    factory_sub_apps: &FxHashMap<String, FactorySubAppIr>,
    export_default_aliases: &FxHashSet<String>,
) -> ScopePass1<'a> {
    let mut apps: FxHashMap<String, AppState> = FxHashMap::default();
    let mut order: Vec<String> = Vec::new();
    let mut factory_vars = outer_factory_vars.clone();
    let mut handler_arrays = outer_handler_arrays.clone();

    for stmt in stmts {
        let var_decl = match stmt {
            Statement::VariableDeclaration(decl) => Some(decl.as_ref()),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(decl) => Some(decl.as_ref()),
                _ => None,
            },
            _ => None,
        };
        if let Some(decl) = var_decl {
            let is_const = matches!(decl.kind, VariableDeclarationKind::Const);
            for d in &decl.declarations {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    let var_name = id.name.as_str();
                    if is_zero_arg_create_factory(init, factory_info) {
                        factory_vars.insert(var_name.to_string());
                        continue;
                    }
                    if let Some(elems) =
                        try_extract_create_handlers(init, factory_info, &factory_vars)
                    {
                        handler_arrays.insert(var_name.to_string(), elems);
                        continue;
                    }
                    let var_name = var_name.to_string();
                    // Check `const sub = createSub()` (factory alias for multi-mount!)
                    if let Expression::CallExpression(fc) = unwrap_parens(init)
                        && fc.arguments.is_empty()
                        && let Expression::Identifier(fid) = unwrap_parens(&fc.callee)
                        && let Some(fac) = factory_sub_apps.get(fid.name.as_str())
                    {
                        let span = init.span();
                        let init_span = (span.start as usize, span.end as usize);
                        let mut fac_routes = fac.routes.clone();
                        for r in &mut fac_routes {
                            if r.eval_span.is_none() {
                                r.eval_span = Some(init_span);
                            }
                        }
                        order.push(var_name.clone());
                        apps.insert(
                            var_name.clone(),
                            AppState {
                                var_name,
                                is_const_decl: is_const,
                                init_start: span.start as usize,
                                init_end: span.end as usize,
                                strict_trailing_slash: true,
                                base_path: String::new(),
                                routes: fac_routes,
                                on_error_handler: fac.on_error_handler.clone(),
                                on_error_span: Some(init_span),
                                not_found_handler: None,
                                not_found_span: None,
                                reg_spans: Vec::new(),
                                reg_receiver_spans: FxHashSet::default(),
                                mounted_arg_spans: Vec::new(),
                                mounted_subs: Vec::new(),
                                used_runtime: fac.used_runtime.clone(),
                                fallback_reason: None,
                                is_factory_alias: true,
                                alias_target: None,
                                elided_openapi: false,
                            },
                        );
                        continue;
                    }

                    // Check `const app = new Hono(...)` / chained / `factory.createApp()`
                    if let Some(unwound) =
                        unwind_new_hono_chain(init, hono_classes, &factory_vars)
                    {
                        let span = init.span();
                        let init_span = (span.start as usize, span.end as usize);
                        let sub_snapshot =
                            build_sub_snapshot_from_apps(&apps, outer_sub_apps, None);
                        let apply_env = CallApplyEnv {
                            source,
                            rt,
                            jsx_env,
                            hono_classes,
                            hono_wrapper_fns,
                            factory_info,
                            factory_vars: &factory_vars,
                            handler_arrays: &handler_arrays,
                            openapi,
                            known_sub_apps: &sub_snapshot,
                            factory_sub_apps,
                        };
                        let mut target = CallApplyTarget::default();
                        let fallback_reason = if unwound.calls.is_empty() {
                            None
                        } else {
                            apply_hono_calls(
                                &unwound.calls,
                                &apply_env,
                                "",
                                Some(init_span),
                                &mut target,
                            )
                            .err()
                        };
                        order.push(var_name.clone());
                        apps.insert(
                            var_name.clone(),
                            AppState {
                                var_name,
                                is_const_decl: is_const,
                                init_start: span.start as usize,
                                init_end: span.end as usize,
                                strict_trailing_slash: unwound.strict,
                                base_path: target.final_prefix,
                                routes: target.routes,
                                on_error_handler: target.on_error,
                                on_error_span: target.on_error_span,
                                not_found_handler: target.not_found,
                                not_found_span: target.not_found_span,
                                reg_spans: Vec::new(),
                                reg_receiver_spans: FxHashSet::default(),
                                mounted_arg_spans: target.mounted_arg_spans,
                                mounted_subs: target.mounted_subs,
                                used_runtime: target.used_runtime,
                                fallback_reason,
                                is_factory_alias: false,
                                alias_target: None,
                                elided_openapi: target.elided_openapi,
                            },
                        );
                        continue;
                    }

                    // Check pure sub-app alias (`var posts_default = app;` from esbuild/Rolldown
                    // multi-file default exports) when NOT an entry `export default` alias.
                    if let Expression::Identifier(rhs_id) = unwrap_parens(init)
                        && !export_default_aliases.contains(var_name.as_str())
                        && !apps.contains_key(var_name.as_str())
                        && (apps
                            .get(rhs_id.name.as_str())
                            .is_some_and(AppState::is_supported)
                            || outer_sub_apps.contains_key(rhs_id.name.as_str()))
                    {
                        let span = init.span();
                        let rhs_span = (rhs_id.span.start as usize, rhs_id.span.end as usize);
                        order.push(var_name.clone());
                        apps.insert(
                            var_name.clone(),
                            AppState {
                                var_name,
                                is_const_decl: is_const,
                                init_start: span.start as usize,
                                init_end: span.end as usize,
                                strict_trailing_slash: true,
                                base_path: String::new(),
                                routes: Vec::new(),
                                on_error_handler: None,
                                on_error_span: None,
                                not_found_handler: None,
                                not_found_span: None,
                                reg_spans: Vec::new(),
                                reg_receiver_spans: FxHashSet::default(),
                                mounted_arg_spans: Vec::new(),
                                mounted_subs: Vec::new(),
                                used_runtime: BTreeSet::new(),
                                fallback_reason: None,
                                is_factory_alias: true,
                                alias_target: Some((rhs_id.name.to_string(), rhs_span)),
                                elided_openapi: false,
                            },
                        );
                    }
                }
            }
            continue;
        }

        // Collect registration candidate expressions:
        // - Standalone `app.get(...);` -> replace whole statement span with `""`
        // - Minified comma-chained `app.get(...), app.post(...);` -> replace each reg expr span with `"0"`
        // - Minified factory comma-return `return app.route(...), Sentry.withSentry(opts, app);` ->
        //   process all non-final sequence items and replace each reg expr span with `"0"`.
        let mut reg_candidates: Vec<(&Expression<'a>, usize, usize, bool)> = Vec::new();
        match stmt {
            Statement::ExpressionStatement(es) => {
                if let Expression::SequenceExpression(seq) = unwrap_parens(&es.expression) {
                    for e in &seq.expressions {
                        let sp = e.span();
                        reg_candidates.push((e, sp.start as usize, sp.end as usize, true));
                    }
                } else {
                    reg_candidates.push((
                        &es.expression,
                        es.span.start as usize,
                        es.span.end as usize,
                        false,
                    ));
                }
            }
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument
                    && let Expression::SequenceExpression(seq) = unwrap_parens(arg)
                    && seq.expressions.len() >= 2
                {
                    for e in &seq.expressions[..seq.expressions.len() - 1] {
                        let sp = e.span();
                        reg_candidates.push((e, sp.start as usize, sp.end as usize, true));
                    }
                }
            }
            _ => {}
        }

        for (expr, span_start, span_end, as_zero) in reg_candidates {
            let mut calls: Vec<&CallExpression<'_>> = Vec::new();
            let mut cur = unwrap_parens(expr);
            while let Expression::CallExpression(call) = cur {
                if let Some(me) = call.callee.as_member_expression() {
                    calls.push(call);
                    cur = unwrap_parens(me.object());
                } else {
                    break;
                }
            }
            if !calls.is_empty()
                && let Expression::Identifier(root_id) = cur
            {
                let root_name = root_id.name.as_str();
                if apps.get(root_name).is_some_and(AppState::is_supported) {
                    if apps.get(root_name).is_some_and(|a| a.is_factory_alias) {
                        if let Some(app) = apps.get_mut(root_name) {
                            app.fallback_reason =
                                Some(HonoFallbackError::MutatedFactorySubAppAlias);
                        }
                        continue;
                    }
                    let sub_snapshot =
                        build_sub_snapshot_from_apps(&apps, outer_sub_apps, Some(root_name));
                    let apply_env = CallApplyEnv {
                        source,
                        rt,
                        jsx_env,
                        hono_classes,
                        hono_wrapper_fns,
                        factory_info,
                        factory_vars: &factory_vars,
                        handler_arrays: &handler_arrays,
                        openapi,
                        known_sub_apps: &sub_snapshot,
                        factory_sub_apps,
                    };
                    let app = apps
                        .get_mut(root_name)
                        .expect("checked apps.get(root_name).is_some()");
                    calls.reverse();
                    let base_prefix = app.base_path.clone();
                    let mut target = CallApplyTarget {
                        routes: std::mem::take(&mut app.routes),
                        on_error: app.on_error_handler.take(),
                        on_error_span: app.on_error_span.take(),
                        not_found: app.not_found_handler.take(),
                        not_found_span: app.not_found_span.take(),
                        used_runtime: std::mem::take(&mut app.used_runtime),
                        mounted_subs: std::mem::take(&mut app.mounted_subs),
                        mounted_arg_spans: std::mem::take(&mut app.mounted_arg_spans),
                        elided_openapi: app.elided_openapi,
                        final_prefix: base_prefix.clone(),
                    };
                    let res = apply_hono_calls(
                        &calls,
                        &apply_env,
                        &base_prefix,
                        Some((span_start, span_end)),
                        &mut target,
                    );
                    app.routes = target.routes;
                    app.on_error_handler = target.on_error;
                    app.on_error_span = target.on_error_span;
                    app.not_found_handler = target.not_found;
                    app.not_found_span = target.not_found_span;
                    app.used_runtime = target.used_runtime;
                    app.mounted_subs = target.mounted_subs;
                    app.mounted_arg_spans = target.mounted_arg_spans;
                    app.elided_openapi = target.elided_openapi;
                    match res {
                        Ok(()) => {
                            app.reg_spans.push((span_start, span_end, as_zero));
                            app.reg_receiver_spans.insert((
                                root_id.span.start as usize,
                                root_id.span.end as usize,
                            ));
                        }
                        Err(reason) => {
                            app.fallback_reason = Some(reason);
                        }
                    }
                }
            }
        }
    }

    ScopePass1 {
        apps,
        order,
        factory_vars,
        handler_arrays,
    }
}

/// Run fixpoint escape + reassignment + named-export checks on a scope's `apps`.
/// If any parent app fails, any sub-router mounted into that parent via `parent.route(..., sub)`
/// ALSO fails on the next fixpoint iteration (Bench Bug #2)!
#[expect(clippy::too_many_arguments)]
fn run_fixpoint_escape_check(
    stmts: &[Statement<'_>],
    apps: &mut FxHashMap<String, AppState>,
    is_top_level: bool,
    allow_direct_return: bool,
    fetch_wrappers: &FxHashSet<String>,
    export_default_aliases: &FxHashSet<String>,
    named_exported_names: &FxHashSet<String>,
    skip_compiled_spans: &[(usize, usize)],
) -> FxHashSet<String> {
    // Named-exported top-level Hono apps (`export const sub = new Hono()` or `export { sub }`)
    // may be mounted by an external module via `outer.route(prefix, sub)` -> bail soundly!
    if is_top_level {
        for (name, app) in apps.iter_mut() {
            if app.is_supported() && named_exported_names.contains(name) {
                app.fallback_reason = Some(HonoFallbackError::NamedExportedApp);
            }
        }
    }

    // Reassigned non-`const` Hono apps -> bail soundly!
    let non_const_names: FxHashSet<String> = apps
        .iter()
        .filter(|(_, a)| a.is_supported() && !a.is_const_decl)
        .map(|(k, _)| k.clone())
        .collect();
    if !non_const_names.is_empty() {
        let mut rc = ReassignChecker {
            targets: &non_const_names,
            scope: ScopeStack::new(),
            reassigned: FxHashSet::default(),
        };
        for stmt in stmts {
            rc.visit_statement(stmt);
        }
        for name in rc.reassigned {
            if let Some(app) = apps.get_mut(&name)
                && app.is_supported() {
                    app.fallback_reason = Some(HonoFallbackError::ReassignedApp);
                }
        }
    }

    let mut non_route_refs: FxHashSet<String> = FxHashSet::default();
    loop {
        let mut changed = false;
        let active_app_names: FxHashSet<String> = apps
            .iter()
            .filter(|(_, a)| a.is_supported())
            .map(|(k, _)| k.clone())
            .collect();
        if active_app_names.is_empty() {
            break;
        }
        let active_allowed_spans: FxHashSet<(usize, usize)> = apps
            .values()
            .filter(|a| a.is_supported())
            .flat_map(|a| {
                let mounts = if !a.is_factory_alias && !a.routes.is_empty() {
                    a.mounted_arg_spans.as_slice()
                } else {
                    &[]
                };
                let alias_rhs = a.alias_target.as_ref().map(|(_, sp)| *sp);
                a.reg_receiver_spans
                    .iter()
                    .copied()
                    .chain(mounts.iter().copied())
                    .chain(alias_rhs)
            })
            .collect();
        non_route_refs.clear();

        for stmt in stmts {
            let mut checker = EscapeChecker {
                active_app_names: &active_app_names,
                active_allowed_spans: &active_allowed_spans,
                fetch_wrappers,
                export_default_aliases,
                allow_direct_return,
                skip_compiled_spans,
                scope: ScopeStack::new(),
                escaped: FxHashSet::default(),
                safe_fetch_used: FxHashSet::default(),
            };
            checker.visit_statement(stmt);
            for esc_name in checker.escaped {
                if let Some(app) = apps.get_mut(&esc_name)
                    && app.is_supported()
                {
                    app.fallback_reason = Some(HonoFallbackError::EscapedApp);
                    changed = true;
                }
            }
            for used_name in checker.safe_fetch_used {
                if apps.get(&used_name).is_some_and(AppState::is_supported) {
                    non_route_refs.insert(used_name);
                }
            }
        }

        if !changed {
            break;
        }
    }
    non_route_refs
}

struct ReassignChecker<'a> {
    targets: &'a FxHashSet<String>,
    scope: ScopeStack<'a>,
    reassigned: FxHashSet<String>,
}

impl<'a> Visit<'a> for ReassignChecker<'a> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.targets.contains(n);
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.targets.contains(n);
        for p in &arrow.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &expr.left {
            let name = id.name.as_str();
            if self.targets.contains(name) && !self.scope.is_shadowed(name) {
                self.reassigned.insert(name.to_string());
            }
        }
        walk::walk_assignment_expression(self, expr);
    }
}

/// Check if a non-exported function `fn_name` returning a raw Hono app (`return app;`)
/// is ONLY ever called in `{ fetch }` / `.request` / `export default` / safe-wrapper positions.
fn can_safely_return_hono_app(
    fn_name: &str,
    program: &oxc_ast::ast::Program<'_>,
    named_exported_names: &FxHashSet<String>,
    export_default_aliases: &FxHashSet<String>,
    fetch_wrappers: &FxHashSet<String>,
) -> bool {
    if named_exported_names.contains(fn_name) || export_default_aliases.contains(fn_name) {
        return false;
    }
    let mut checker = ReturnFnUseChecker {
        fn_name,
        fetch_wrappers,
        export_default_aliases,
        saw_call: false,
        unsafe_use: false,
    };
    checker.visit_program(program);
    checker.saw_call && !checker.unsafe_use
}

struct ReturnFnUseChecker<'a> {
    fn_name: &'a str,
    fetch_wrappers: &'a FxHashSet<String>,
    export_default_aliases: &'a FxHashSet<String>,
    saw_call: bool,
    unsafe_use: bool,
}

impl<'a> ReturnFnUseChecker<'a> {
    fn is_target_call(&self, expr: &Expression<'_>) -> bool {
        if let Expression::CallExpression(c) = unwrap_parens(expr) {
            return matches!(unwrap_parens(&c.callee), Expression::Identifier(id) if id.name.as_str() == self.fn_name);
        }
        false
    }
}

impl<'a> Visit<'a> for ReturnFnUseChecker<'_> {
    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if self.is_target_call(&it.object)
            && matches!(it.property.name.as_str(), "fetch" | "request")
        {
            self.saw_call = true;
            if let Expression::CallExpression(c) = unwrap_parens(&it.object) {
                for a in &c.arguments {
                    self.visit_argument(a);
                }
            }
            return;
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_export_default_declaration(
        &mut self,
        it: &oxc_ast::ast::ExportDefaultDeclaration<'a>,
    ) {
        if let Some(expr) = it.declaration.as_expression()
            && self.is_target_call(expr) {
                self.saw_call = true;
                if let Expression::CallExpression(c) = unwrap_parens(expr) {
                    for a in &c.arguments {
                        self.visit_argument(a);
                    }
                }
                return;
            }
        walk::walk_export_default_declaration(self, it);
    }

    fn visit_variable_declarator(&mut self, it: &oxc_ast::ast::VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&it.id, &it.init)
            && self.export_default_aliases.contains(lhs.name.as_str()) && self.is_target_call(init)
            {
                self.saw_call = true;
                if let Expression::CallExpression(c) = unwrap_parens(init) {
                    for a in &c.arguments {
                        self.visit_argument(a);
                    }
                }
                return;
            }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if is_safe_wrapper_callee(&call.callee, self.fetch_wrappers) {
            for arg in &call.arguments {
                if let Some(e) = arg.as_expression()
                    && self.is_target_call(e) {
                        self.saw_call = true;
                        if let Expression::CallExpression(c) = unwrap_parens(e) {
                            for a in &c.arguments {
                                self.visit_argument(a);
                            }
                        }
                        continue;
                    }
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.fn_name {
            self.unsafe_use = true;
        }
    }
}

/// Fast check: does `body` contain any direct `new Hono` or `factory.createApp()` statement?
fn body_has_direct_hono_decl(
    body: &FunctionBody<'_>,
    hono_classes: &FxHashSet<String>,
    factory_info: &HonoFactoryInfo,
    outer_factories: &FxHashSet<String>,
) -> bool {
    let mut local_factories = outer_factories.clone();
    for stmt in &body.statements {
        if let Statement::VariableDeclaration(decl) = stmt {
            for d in &decl.declarations {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    if is_zero_arg_create_factory(init, factory_info) {
                        local_factories.insert(id.name.as_str().to_string());
                    }
                    if is_new_hono_root(init, hono_classes, &local_factories) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Analyze nested function bodies inline during AST visit (zero lifetime tricks!).
struct NestedScopeAnalyzer<'a, 'b> {
    ctx: &'a AdapterContext<'a>,
    rt: &'b HonoRuntimeRefs,
    jsx_env: &'b HonoJsxEnv<'a>,
    detected: &'b HonoClassDetection,
    hono_wrapper_fns: &'b FxHashMap<String, bool>,
    factory_info: &'b HonoFactoryInfo,
    top_factory_vars: &'b FxHashSet<String>,
    top_handler_arrays: &'b FxHashMap<String, Vec<&'a Expression<'a>>>,
    openapi: &'b OpenApiInfo,
    top_sub_snapshot: &'b FxHashMap<String, SubAppSnapshot>,
    factory_sub_apps: &'b FxHashMap<String, FactorySubAppIr>,
    fetch_wrappers: &'b FxHashSet<String>,
    export_default_aliases: &'b FxHashSet<String>,
    named_exported_names: &'b FxHashSet<String>,
    pending_fn_name: Option<String>,
    compiled_apps: Vec<AnalyzedHonoApp>,
    mounted_only_apps: Vec<MountedOnlyApp>,
    compiled_spans: Vec<(usize, usize)>,
    mounted_top_subs: FxHashSet<String>,
    elided_openapi: bool,
    diagnostics: Vec<Diagnostic>,
}

impl<'a, 'b> Visit<'a> for NestedScopeAnalyzer<'a, 'b> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let prev = self.pending_fn_name.take();
        self.pending_fn_name = func
            .id
            .as_ref()
            .map(|id| id.name.as_str().to_string())
            .or(prev);
        walk::walk_function(self, func, flags);
        self.pending_fn_name = None;
    }

    fn visit_variable_declarator(&mut self, it: &oxc_ast::ast::VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&it.id, &it.init)
            && matches!(
                unwrap_parens(init),
                Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
            ) {
                let prev = self.pending_fn_name.take();
                self.pending_fn_name = Some(id.name.as_str().to_string());
                self.visit_expression(init);
                self.pending_fn_name = prev;
                return;
            }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        let s = body.span.start as usize;
        let e = body.span.end as usize;
        let fn_name = self.pending_fn_name.take();
        if self
            .detected
            .class_spans
            .iter()
            .any(|&(cs, ce)| s >= cs && e <= ce)
        {
            return;
        }
        // Skip function bodies already inside a compiled outer app's init/reg span
        if self
            .compiled_spans
            .iter()
            .any(|&(cs, ce)| s >= cs && e <= ce)
        {
            return;
        }

        if body_has_direct_hono_decl(
            body,
            &self.detected.classes,
            self.factory_info,
            self.top_factory_vars,
        ) {
            let allow_direct_return = fn_name.as_deref().is_some_and(|n| {
                can_safely_return_hono_app(
                    n,
                    self.ctx.program,
                    self.named_exported_names,
                    self.export_default_aliases,
                    self.fetch_wrappers,
                )
            });

            let mut pass1 = pass1_collect_scope(
                &body.statements,
                self.ctx.source,
                self.rt,
                self.jsx_env,
                &self.detected.classes,
                self.hono_wrapper_fns,
                self.factory_info,
                self.top_factory_vars,
                self.top_handler_arrays,
                self.openapi,
                self.top_sub_snapshot,
                self.factory_sub_apps,
                self.export_default_aliases,
            );

            let non_route_refs = run_fixpoint_escape_check(
                &body.statements,
                &mut pass1.apps,
                false,
                allow_direct_return,
                self.fetch_wrappers,
                self.export_default_aliases,
                self.named_exported_names,
                &[],
            );

            // Compute mounted sub-apps ONLY from surviving compiled parents
            let mut local_mounted_subs: FxHashSet<String> = FxHashSet::default();
            for app in pass1.apps.values() {
                if app.is_supported() && !app.is_factory_alias && !app.routes.is_empty() {
                    for sub_name in &app.mounted_subs {
                        if pass1.apps.contains_key(sub_name) {
                            local_mounted_subs.insert(sub_name.clone());
                        } else if self.top_sub_snapshot.contains_key(sub_name) {
                            self.mounted_top_subs.insert(sub_name.clone());
                        }
                    }
                }
            }

            let is_factory_sub_fn = fn_name
                .as_deref()
                .is_some_and(|n| self.factory_sub_apps.contains_key(n));

            for name in pass1.order {
                if let Some(app) = pass1.apps.remove(&name) {
                    if let Some(reason) = app.fallback_reason {
                        if !is_factory_sub_fn {
                            self.diagnostics.push(Diagnostic::fallback(
                                "hono",
                                "hono.app.fallback",
                                format!("Fallback for Hono app `{}`: {reason}", app.var_name),
                                Some((app.init_start, app.init_end)),
                            ));
                        }
                        continue;
                    }
                    if local_mounted_subs.contains(&name) && !non_route_refs.contains(&name) {
                        self.compiled_spans.push((app.init_start, app.init_end));
                        self.compiled_spans
                            .extend(app.reg_spans.iter().map(|&(s, e, _)| (s, e)));
                        self.mounted_only_apps.push(MountedOnlyApp {
                            var_name: app.var_name,
                            init_start: app.init_start,
                            init_end: app.init_end,
                            reg_spans: app.reg_spans,
                        });
                        continue;
                    }
                    if !app.routes.is_empty() && !app.is_factory_alias {
                        if app.elided_openapi {
                            self.elided_openapi = true;
                        }
                        self.compiled_spans.push((app.init_start, app.init_end));
                        self.compiled_spans
                            .extend(app.reg_spans.iter().map(|&(s, e, _)| (s, e)));
                        self.compiled_apps.push(AnalyzedHonoApp {
                            ir: HonoAppIr {
                                var_name: app.var_name,
                                routes: app.routes,
                                on_error_handler: app.on_error_handler,
                                on_error_span: app.on_error_span,
                                not_found_handler: app.not_found_handler,
                                not_found_span: app.not_found_span,
                                strict_trailing_slash: app.strict_trailing_slash,
                                track_route_meta: false,
                            },
                            init_start: app.init_start,
                            init_end: app.init_end,
                            reg_spans: app.reg_spans,
                            used_runtime: app.used_runtime,
                            is_inline: true,
                        });
                    }
                }
            }
        }

        walk::walk_function_body(self, body);
    }
}

/// Count all user `new Hono(...)` and `factory.createApp()` sites in the program (excluding Hono's own classes).
struct UserHonoInstCollector<'a> {
    hono_classes: &'a FxHashSet<String>,
    class_spans: &'a [(usize, usize)],
    factory_vars: &'a FxHashSet<String>,
    spans: Vec<(usize, usize)>,
}

impl<'a> Visit<'a> for UserHonoInstCollector<'a> {
    fn visit_class(&mut self, class: &oxc_ast::ast::Class<'a>) {
        let s = class.span.start as usize;
        let e = class.span.end as usize;
        if self
            .class_spans
            .iter()
            .any(|&(cs, ce)| s >= cs && e <= ce)
        {
            return;
        }
        walk::walk_class(self, class);
    }

    fn visit_new_expression(&mut self, ne: &oxc_ast::ast::NewExpression<'a>) {
        if let Expression::Identifier(callee) = unwrap_parens(&ne.callee)
            && self.hono_classes.contains(callee.name.as_str()) {
                self.spans
                    .push((ne.span.start as usize, ne.span.end as usize));
            }
        walk::walk_new_expression(self, ne);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if call.arguments.is_empty()
            && let Some(me) = call.callee.as_member_expression()
                && me.static_property_name().and_then(|s| s.as_str()) == Some("createApp")
                    && matches!(unwrap_parens(me.object()), Expression::Identifier(id) if self.factory_vars.contains(id.name.as_str()))
                {
                    self.spans
                        .push((call.span.start as usize, call.span.end as usize));
                }
        walk::walk_call_expression(self, call);
    }
}

/// Collect identifier references outside excluded byte spans (for dead factory sub-app analysis).
struct OutsideRefCollector<'a> {
    excluded_spans: &'a [(usize, usize)],
    target_names: &'a FxHashSet<String>,
    refs: FxHashSet<String>,
}

impl<'a> Visit<'a> for OutsideRefCollector<'a> {
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if !self.target_names.contains(name) {
            return;
        }
        let s = id.span.start as usize;
        let e = id.span.end as usize;
        if self
            .excluded_spans
            .iter()
            .any(|&(es, ee)| s >= es && e <= ee)
        {
            return;
        }
        self.refs.insert(name.to_string());
    }
}

#[expect(clippy::too_many_arguments)]
fn count_uncompiled_hono_apps(
    ctx: &AdapterContext<'_>,
    detected: &HonoClassDetection,
    factory_info: &HonoFactoryInfo,
    factory_vars: &FxHashSet<String>,
    factory_sub_apps: &FxHashMap<String, FactorySubAppIr>,
    named_exported_names: &FxHashSet<String>,
    export_default_aliases: &FxHashSet<String>,
    compiled_apps: &[AnalyzedHonoApp],
    mounted_only_apps: &[MountedOnlyApp],
) -> usize {
    let mut ignored_class_spans = detected.class_spans.clone();
    ignored_class_spans.extend(factory_info.factory_class_spans.iter().copied());
    let mut inst_collector = UserHonoInstCollector {
        hono_classes: &detected.classes,
        class_spans: &ignored_class_spans,
        factory_vars,
        spans: Vec::new(),
    };
    inst_collector.visit_program(ctx.program);

    let mut eliminated_spans: Vec<(usize, usize)> = Vec::new();
    for app in compiled_apps {
        eliminated_spans.push((app.init_start, app.init_end));
        eliminated_spans.extend(app.reg_spans.iter().map(|&(s, e, _)| (s, e)));
    }
    for sub in mounted_only_apps {
        eliminated_spans.push((sub.init_start, sub.init_end));
        eliminated_spans.extend(sub.reg_spans.iter().map(|&(s, e, _)| (s, e)));
    }

    // Determine which factory sub-apps are transitively dead (no live callers outside eliminated spans).
    if !factory_sub_apps.is_empty() {
        let factory_names: FxHashSet<String> = factory_sub_apps.keys().cloned().collect();
        let mut excl_for_roots = eliminated_spans.clone();
        for fac in factory_sub_apps.values() {
            excl_for_roots.push(fac.decl_span);
        }
        let mut root_refs = OutsideRefCollector {
            excluded_spans: &excl_for_roots,
            target_names: &factory_names,
            refs: FxHashSet::default(),
        };
        root_refs.visit_program(ctx.program);

        let mut live_factories: FxHashSet<String> = root_refs.refs;
        for name in &factory_names {
            if named_exported_names.contains(name) || export_default_aliases.contains(name) {
                live_factories.insert(name.clone());
            }
        }

        // Collect factory -> factory edges from declaration spans
        let mut edges: FxHashMap<String, Vec<String>> = FxHashMap::default();
        for (fname, fac) in factory_sub_apps {
            let (ds, de) = fac.decl_span;
            let body_src = &ctx.source[ds..de];
            let mut deps = Vec::new();
            for other in &factory_names {
                if other != fname && body_src.contains(other.as_str()) {
                    deps.push(other.clone());
                }
            }
            edges.insert(fname.clone(), deps);
        }

        let mut worklist: Vec<String> = live_factories.iter().cloned().collect();
        while let Some(curr) = worklist.pop() {
            if let Some(deps) = edges.get(&curr) {
                for dep in deps {
                    if live_factories.insert(dep.clone()) {
                        worklist.push(dep.clone());
                    }
                }
            }
        }

        for (fname, fac) in factory_sub_apps {
            if !live_factories.contains(fname) {
                eliminated_spans.push(fac.decl_span);
            }
        }
    }

    inst_collector
        .spans
        .into_iter()
        .filter(|&(s, e)| {
            !eliminated_spans
                .iter()
                .any(|&(es, ee)| s >= es && e <= ee)
        })
        .count()
}

fn analyze_hono_apps(
    ctx: &AdapterContext<'_>,
    detected: &HonoClassDetection,
    hono_wrapper_fns: &FxHashMap<String, bool>,
    factory_info: &HonoFactoryInfo,
    openapi: &OpenApiInfo,
) -> HonoAnalysisResult {
    let prefix = pick_safe_prefix(ctx.source, "__ak_rh");
    let rt = HonoRuntimeRefs::with_prefix(&prefix);
    let jsx_env = HonoJsxEnv::detect(ctx);

    let fetch_wrappers = collect_fetch_only_wrappers(ctx.program);

    let mut export_default_aliases: FxHashSet<String> = FxHashSet::default();
    let mut named_exported_names: FxHashSet<String> = FxHashSet::default();
    for stmt in &ctx.program.body {
        match stmt {
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    if spec.exported.name().as_str() == "default" {
                        export_default_aliases.insert(spec.local.name().as_str().to_string());
                    } else {
                        named_exported_names.insert(spec.local.name().as_str().to_string());
                    }
                }
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        collect_binding_names(&d.id, &mut named_exported_names);
                    }
                }
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        named_exported_names.insert(id.name.as_str().to_string());
                    }
                }
                oxc_ast::ast::Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        named_exported_names.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(exp) => {
                if let ExportDefaultDeclarationKind::Identifier(id) = &exp.declaration {
                    export_default_aliases.insert(id.name.as_str().to_string());
                } else if let Some(expr) = exp.declaration.as_expression()
                    && let Expression::Identifier(id) = unwrap_parens(expr) {
                        export_default_aliases.insert(id.name.as_str().to_string());
                    }
            }
            _ => {}
        }
    }

    // Collect top-level factory vars & handler arrays for Pass 0 + nested scopes
    let mut top_factory_vars: FxHashSet<String> = FxHashSet::default();
    let mut top_handler_arrays: FxHashMap<String, Vec<&Expression<'_>>> = FxHashMap::default();
    for stmt in &ctx.program.body {
        if let Statement::VariableDeclaration(decl) = stmt {
            for d in &decl.declarations {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    if is_zero_arg_create_factory(init, factory_info) {
                        top_factory_vars.insert(id.name.as_str().to_string());
                    } else if let Some(elems) =
                        try_extract_create_handlers(init, factory_info, &top_factory_vars)
                    {
                        top_handler_arrays.insert(id.name.as_str().to_string(), elems);
                    }
                }
            }
        }
    }

    // Pass 0: Factory sub-routers
    let factory_sub_apps = extract_factory_sub_apps(
        ctx,
        &detected.classes,
        hono_wrapper_fns,
        factory_info,
        &top_factory_vars,
        &top_handler_arrays,
        openapi,
        &rt,
        &jsx_env,
    );

    let empty_outer_subs: FxHashMap<String, SubAppSnapshot> = FxHashMap::default();

    // Pass 1 (Top-level): Collect top-level Hono apps
    let mut top_pass1 = pass1_collect_scope(
        &ctx.program.body,
        ctx.source,
        &rt,
        &jsx_env,
        &detected.classes,
        hono_wrapper_fns,
        factory_info,
        &top_factory_vars,
        &top_handler_arrays,
        openapi,
        &empty_outer_subs,
        &factory_sub_apps,
        &export_default_aliases,
    );

    let top_sub_snapshot =
        build_sub_snapshot_from_apps(&top_pass1.apps, &empty_outer_subs, None);

    // Pass 1b (Nested function scopes): Analyze `function createApp(...) { const app = new Hono(); ... return Sentry.withSentry(opts, app); }` etc.
    let mut nested = NestedScopeAnalyzer {
        ctx,
        rt: &rt,
        jsx_env: &jsx_env,
        detected,
        hono_wrapper_fns,
        factory_info,
        top_factory_vars: &top_pass1.factory_vars,
        top_handler_arrays: &top_pass1.handler_arrays,
        openapi,
        top_sub_snapshot: &top_sub_snapshot,
        factory_sub_apps: &factory_sub_apps,
        fetch_wrappers: &fetch_wrappers,
        export_default_aliases: &export_default_aliases,
        named_exported_names: &named_exported_names,
        pending_fn_name: None,
        compiled_apps: Vec::new(),
        mounted_only_apps: Vec::new(),
        compiled_spans: Vec::new(),
        mounted_top_subs: FxHashSet::default(),
        elided_openapi: false,
        diagnostics: Vec::new(),
    };
    nested.visit_program(ctx.program);

    // Pass 2 (Top-level): Fixpoint escape check (Bench Bug #2: propagates uncompiled parent -> sub-router!)
    let non_route_refs = run_fixpoint_escape_check(
        &ctx.program.body,
        &mut top_pass1.apps,
        true,
        false,
        &fetch_wrappers,
        &export_default_aliases,
        &named_exported_names,
        &nested.compiled_spans,
    );

    // Mounted sub-names ONLY from surviving compiled parents + compiled nested parents!
    let mut mounted_sub_names = nested.mounted_top_subs;
    for app in top_pass1.apps.values() {
        if app.is_supported() && !app.is_factory_alias && !app.routes.is_empty() {
            for sub_name in &app.mounted_subs {
                mounted_sub_names.insert(sub_name.clone());
            }
        }
    }

    let mut compiled_apps = Vec::new();
    let mut mounted_only_apps = Vec::new();
    let mut diagnostics = nested.diagnostics;
    let mut elided_openapi = nested.elided_openapi;

    for name in top_pass1.order {
        if let Some(app) = top_pass1.apps.remove(&name) {
            if let Some(reason) = app.fallback_reason {
                diagnostics.push(Diagnostic::fallback(
                    "hono",
                    "hono.app.fallback",
                    format!("Fallback for Hono app `{}`: {reason}", app.var_name),
                    Some((app.init_start, app.init_end)),
                ));
                continue;
            }
            if mounted_sub_names.contains(&name) && !non_route_refs.contains(&name) {
                mounted_only_apps.push(MountedOnlyApp {
                    var_name: app.var_name,
                    init_start: app.init_start,
                    init_end: app.init_end,
                    reg_spans: app.reg_spans,
                });
                continue;
            }
            if !app.routes.is_empty() && !app.is_factory_alias {
                if app.elided_openapi {
                    elided_openapi = true;
                }
                compiled_apps.push(AnalyzedHonoApp {
                    ir: HonoAppIr {
                        var_name: app.var_name,
                        routes: app.routes,
                        on_error_handler: app.on_error_handler,
                        on_error_span: app.on_error_span,
                        not_found_handler: app.not_found_handler,
                        not_found_span: app.not_found_span,
                        strict_trailing_slash: app.strict_trailing_slash,
                        track_route_meta: false,
                    },
                    init_start: app.init_start,
                    init_end: app.init_end,
                    reg_spans: app.reg_spans,
                    used_runtime: app.used_runtime,
                    is_inline: false,
                });
            }
        }
    }

    compiled_apps.extend(nested.compiled_apps);
    mounted_only_apps.extend(nested.mounted_only_apps);

    let uncompiled_apps = count_uncompiled_hono_apps(
        ctx,
        detected,
        factory_info,
        &top_pass1.factory_vars,
        &factory_sub_apps,
        &named_exported_names,
        &export_default_aliases,
        &compiled_apps,
        &mounted_only_apps,
    );

    HonoAnalysisResult {
        apps: compiled_apps,
        mounted_only_apps,
        uncompiled_apps,
        elided_openapi,
        diagnostics,
    }
}

fn is_known_fetch_wrapper_name(name: &str) -> bool {
    let is_suffixed = |base: &str| {
        name == base
            || name
                .strip_prefix(base)
                .and_then(|rest| rest.strip_prefix('_'))
                .is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
    };
    is_suffixed("withSentry") || is_suffixed("instrument")
}

fn is_safe_wrapper_callee(callee: &Expression<'_>, fetch_wrappers: &FxHashSet<String>) -> bool {
    let c = unwrap_parens(callee);
    match c {
        Expression::Identifier(id) => {
            let n = id.name.as_str();
            fetch_wrappers.contains(n) || is_known_fetch_wrapper_name(n)
        }
        Expression::StaticMemberExpression(me) => {
            is_known_fetch_wrapper_name(me.property.name.as_str())
        }
        // `(0, Sentry.withSentry)(opts, app)`
        Expression::SequenceExpression(seq) => seq
            .expressions
            .last()
            .is_some_and(|last| is_safe_wrapper_callee(last, fetch_wrappers)),
        _ => false,
    }
}

struct EscapeChecker<'a> {
    active_app_names: &'a FxHashSet<String>,
    active_allowed_spans: &'a FxHashSet<(usize, usize)>,
    fetch_wrappers: &'a FxHashSet<String>,
    export_default_aliases: &'a FxHashSet<String>,
    allow_direct_return: bool,
    skip_compiled_spans: &'a [(usize, usize)],
    scope: ScopeStack<'a>,
    escaped: FxHashSet<String>,
    safe_fetch_used: FxHashSet<String>,
}



impl<'a> Visit<'a> for EscapeChecker<'a> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        let sp = stmt.span();
        let s = sp.start as usize;
        let e = sp.end as usize;
        if self
            .skip_compiled_spans
            .iter()
            .any(|&(cs, ce)| s >= cs && e <= ce)
        {
            return;
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.active_app_names.contains(n);
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), pred);
        }
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.active_app_names.contains(n);
        for p in &arrow.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(rest) = &arrow.params.rest {
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.active_app_names.contains(n);
        for s in &body.statements {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.active_app_names.contains(n);
        for s in &block.body {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_return_statement(&mut self, ret: &oxc_ast::ast::ReturnStatement<'a>) {
        if self.allow_direct_return
            && let Some(arg) = &ret.argument
        {
            match unwrap_parens(arg) {
                Expression::Identifier(id) => {
                    let name = id.name.as_str();
                    if self.active_app_names.contains(name) && !self.scope.is_shadowed(name) {
                        self.safe_fetch_used.insert(name.to_string());
                        return;
                    }
                }
                Expression::SequenceExpression(seq) if seq.expressions.len() >= 2 => {
                    if let Some(Expression::Identifier(id)) =
                        seq.expressions.last().map(unwrap_parens)
                    {
                        let name = id.name.as_str();
                        if self.active_app_names.contains(name) && !self.scope.is_shadowed(name) {
                            for e in &seq.expressions[..seq.expressions.len() - 1] {
                                self.visit_expression(e);
                            }
                            self.safe_fetch_used.insert(name.to_string());
                            return;
                        }
                    }
                }
                _ => {}
            }
        }
        walk::walk_return_statement(self, ret);
    }

    fn visit_export_named_declaration(
        &mut self,
        it: &oxc_ast::ast::ExportNamedDeclaration<'a>,
    ) {
        // Vite 8 / Rolldown emit `export { app as default }` directly instead of
        // `var _default = app; export { _default as default }`. Treat a default export
        // specifier identically to `export default app`, while keeping named exports
        // (`export { app }`, `export { app as foo }`) as escapes.
        for spec in &it.specifiers {
            let local_name = spec.local.name().as_str();
            if spec.exported.name().as_str() == "default"
                && self.active_app_names.contains(local_name)
                && !self.scope.is_shadowed(local_name)
            {
                self.safe_fetch_used.insert(local_name.to_string());
                continue;
            }
            walk::walk_export_specifier(self, spec);
        }
    }

    fn visit_export_default_declaration(
        &mut self,
        it: &oxc_ast::ast::ExportDefaultDeclaration<'a>,
    ) {
        if let Some(expr) = it.declaration.as_expression()
            && let Expression::Identifier(id) = unwrap_parens(expr) {
                let name = id.name.as_str();
                if self.active_app_names.contains(name) && !self.scope.is_shadowed(name) {
                    self.safe_fetch_used.insert(name.to_string());
                    return;
                }
            }
        if let ExportDefaultDeclarationKind::Identifier(id) = &it.declaration {
            let name = id.name.as_str();
            if self.active_app_names.contains(name) && !self.scope.is_shadowed(name) {
                self.safe_fetch_used.insert(name.to_string());
                return;
            }
        }
        walk::walk_export_default_declaration(self, it);
    }

    fn visit_variable_declarator(&mut self, it: &oxc_ast::ast::VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&it.id, &it.init)
            && self.export_default_aliases.contains(lhs.name.as_str())
                && let Expression::Identifier(rhs) = unwrap_parens(init) {
                    let name = rhs.name.as_str();
                    if self.active_app_names.contains(name) && !self.scope.is_shadowed(name) {
                        self.safe_fetch_used.insert(name.to_string());
                        return;
                    }
                }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let cs = call.span.start as usize;
        let ce = call.span.end as usize;
        if self
            .skip_compiled_spans
            .iter()
            .any(|&(ss, se)| cs >= ss && ce <= se)
        {
            return;
        }

        // Safe `{ fetch }` wrapper call: `withSentry(opts, app)` / `Sentry.withSentry(opts, app)` / `instrument(app, opts)`
        if is_safe_wrapper_callee(&call.callee, self.fetch_wrappers) {
            for arg in &call.arguments {
                if let Some(e) = arg.as_expression()
                    && let Expression::Identifier(id) = unwrap_parens(e) {
                        let name = id.name.as_str();
                        if self.active_app_names.contains(name) && !self.scope.is_shadowed(name) {
                            self.safe_fetch_used.insert(name.to_string());
                            continue;
                        }
                    }
                self.visit_argument(arg);
            }
            return;
        }

        // Note: `parent.route("/prefix", sub)` is handled via exact `active_allowed_spans`
        // (containing `parent.mounted_arg_spans` ONLY while `parent` remains compilable).
        // If `parent` bails for ANY reason, its `mounted_arg_spans` are dropped on the next
        // fixpoint iteration, immediately propagating bailout to `sub` (and transitively to
        // any grandchild mounted into `sub`).
        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&it.object) {
            let name = id.name.as_str();
            if self.active_app_names.contains(name)
                && !self.scope.is_shadowed(name)
                && matches!(it.property.name.as_str(), "fetch" | "request")
            {
                self.safe_fetch_used.insert(name.to_string());
                return;
            }
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.active_app_names.contains(name) && !self.scope.is_shadowed(name) {
            if self
                .active_allowed_spans
                .contains(&(it.span.start as usize, it.span.end as usize))
            {
                return;
            }
            self.escaped.insert(name.to_string());
        }
    }
}

fn collect_binding_names(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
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
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_names(&assign.left, out);
        }
    }
}
