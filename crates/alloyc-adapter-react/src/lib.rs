//! Post-bundle **React 18 / 19** AOT compiler adapter (`ReactAdapter`) for `alloyc`.
//!
//! Performs four target post-bundle optimizations across unbundled ESM and bundled/minified
//! Vite/esbuild/Rolldown output:
//! 1. SourceMap V3 provenance + structural AST fingerprinting for React 18/19 and `react-dom/server`.
//! 2. Module-scope hoisting of pure static JSX VNode subtrees and constant prop objects (`style={{ ... }}`).
//! 3. Monomorphic JSX runtime fast-path lowering matching exact React 18/19 `$$typeof` and element shapes.
//! 4. Zero-VDOM AOT compilation of `renderToString` / `renderToStaticMarkup` trees and pure components,
//!    with dead-library erasure markers for `react-dom/server` when all SSR sites compile.

pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{analyze_react_module, detect_react_module, CjsModuleKind, ReactBindingKind};
use crate::codegen::{
    emit_fast_path_prefix, emit_fast_path_suffix, emit_react_runtime, emit_ssr_helper_fn,
    emit_ssr_root,
};
use crate::ir::{ReactRuntimeFeature, ReactRuntimeRefs, ReactVersion};
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter, DiscoveredSymbol, ExportOrigin};
use alloyc_mir::{pick_safe_prefix, TextEdit};
use rustc_hash::FxHashSet;
use std::collections::BTreeSet;

/// Erasure init markers for `react-dom/server` top-level setup statements when all SSR sites compile.
const REACT_DOM_SERVER_ERASURE_INIT_MARKERS: &[&str] = &[
    "exports.renderToString",
    "exports.renderToStaticMarkup",
];

/// Erasure declaration markers strictly identifying `react-dom/server` implementation blocks
/// when SourceMap V3 provenance is unavailable.
const REACT_DOM_SERVER_ERASURE_DECL_MARKERS: &[&str] = &[
    "react-dom/server",
    "react-dom-server.browser",
    "react-dom-server.edge",
    "react-dom-server.node",
    "renderToStaticMarkup",
    "The server used \"renderToString\"",
    "ReactDOMServer",
];

/// Post-bundle React 18/19 AOT adapter implementing `alloyc_adapter::BundleAdapter`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReactAdapter;

impl BundleAdapter for ReactAdapter {
    fn name(&self) -> &'static str {
        "react"
    }

    fn discover_exports(&self, ctx: &AdapterContext<'_>) -> Vec<DiscoveredSymbol> {
        let has_prov = ctx.provenance.is_some_and(|p| {
            p.has_any_package(|pkg| {
                pkg == "react"
                    || pkg == "react-dom"
                    || pkg.starts_with("react/")
                    || pkg.starts_with("react-dom/")
            })
        });
        if !has_prov && !source_might_contain_react(ctx.source) {
            return Vec::new();
        }
        let info = detect_react_module(ctx);
        if !info.has_any_react_or_cjs() {
            return Vec::new();
        }
        let version_hint = match info.version {
            ReactVersion::React19 => Some("react@19".to_string()),
            ReactVersion::React18 => Some("react@18".to_string()),
            ReactVersion::Unknown => None,
        };
        let mut out = Vec::new();
        for (local, kind) in info.bindings {
            let origin = match kind {
                ReactBindingKind::Jsx => Some(("react/jsx-runtime", Some("jsx"), false)),
                ReactBindingKind::Jsxs => Some(("react/jsx-runtime", Some("jsxs"), false)),
                ReactBindingKind::JsxDev => Some(("react/jsx-dev-runtime", Some("jsxDEV"), false)),
                ReactBindingKind::CreateElement => Some(("react", Some("createElement"), false)),
                ReactBindingKind::Fragment => Some(("react", Some("Fragment"), false)),
                ReactBindingKind::ForwardRef => Some(("react", Some("forwardRef"), false)),
                ReactBindingKind::Memo => Some(("react", Some("memo"), false)),
                ReactBindingKind::RenderToString => {
                    Some(("react-dom", Some("renderToString"), false))
                }
                ReactBindingKind::RenderToStaticMarkup => {
                    Some(("react-dom", Some("renderToStaticMarkup"), false))
                }
                ReactBindingKind::ReactNamespace => Some(("react", None, true)),
                ReactBindingKind::JsxRuntimeNamespace => Some(("react/jsx-runtime", None, true)),
                ReactBindingKind::JsxDevRuntimeNamespace => {
                    Some(("react/jsx-dev-runtime", None, true))
                }
                ReactBindingKind::ReactDomServerNamespace => Some(("react-dom", None, true)),
                ReactBindingKind::UnsupportedReactSpecial => None,
            };
            if let Some((pkg, orig, is_ns)) = origin {
                out.push(DiscoveredSymbol {
                    local_name: local,
                    origin: ExportOrigin {
                        package: pkg.to_string(),
                        original_name: orig.map(str::to_string),
                        source_path: version_hint.clone(),
                        is_namespace: is_ns,
                    },
                });
            }
        }
        for (local, cjs_kind) in info.cjs_modules {
            let (pkg, orig) = match cjs_kind {
                CjsModuleKind::React => ("react", "__cjs_react"),
                CjsModuleKind::JsxRuntime => ("react/jsx-runtime", "__cjs_jsx_runtime"),
                CjsModuleKind::JsxDevRuntime => ("react/jsx-dev-runtime", "__cjs_jsx_dev_runtime"),
                CjsModuleKind::ReactDomServer => ("react-dom", "__cjs_react_dom_server"),
            };
            out.push(DiscoveredSymbol {
                local_name: local,
                origin: ExportOrigin {
                    package: pkg.to_string(),
                    original_name: Some(orig.to_string()),
                    source_path: version_hint.clone(),
                    is_namespace: false,
                },
            });
        }
        out
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let has_prov = ctx.provenance.is_some_and(|p| {
            p.has_any_package(|pkg| {
                pkg == "react"
                    || pkg == "react-dom"
                    || pkg.starts_with("react/")
                    || pkg.starts_with("react-dom/")
            })
        });
        if !has_prov && !source_might_contain_react(ctx.source) {
            return AdapterResult::default();
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_rx");
        let refs = ReactRuntimeRefs::with_prefix(&prefix);
        let analysis = analyze_react_module(ctx, &refs);

        if !analysis.info.has_any_react() {
            return AdapterResult::default();
        }

        let mut edits: Vec<TextEdit> = Vec::new();
        let mut used_runtime: BTreeSet<ReactRuntimeFeature> = BTreeSet::new();
        let mut prelude_decls: Vec<String> = Vec::new();
        let mut post_init_decls: Vec<String> = Vec::new();
        let mut compiled_sites = 0usize;

        for helper in &analysis.ssr_helpers {
            let emitted = emit_ssr_helper_fn(helper, &refs);
            used_runtime.extend(emitted.used_runtime);
            prelude_decls.push(emitted.code);
        }

        for site in &analysis.ssr_sites {
            let emitted = emit_ssr_root(&site.root, site.mode, &refs);
            used_runtime.extend(emitted.used_runtime);
            edits.push(TextEdit::new(site.span.start, site.span.end, emitted.code));
            compiled_sites += 1;
        }

        for vnode in &analysis.hoisted_vnodes {
            if vnode.needs_post_react_init && vnode.span.start < analysis.info.react_init_end_offset
            {
                // Avoid TDZ if a raw VNode appears inside the same multi-declarator init block
                // before `react_init_end_offset`.
                continue;
            }
            if vnode.uses_el_sym {
                used_runtime.insert(ReactRuntimeFeature::ElementSymbol);
            }
            edits.push(TextEdit::new(
                vnode.span.start,
                vnode.span.end,
                vnode.var_name.clone(),
            ));
            let decl = format!(
                "const {} = /* @__PURE__ */ {};",
                vnode.var_name, vnode.init_js
            );
            if vnode.needs_post_react_init {
                post_init_decls.push(decl);
            } else {
                prelude_decls.push(decl);
            }
            compiled_sites += 1;
        }

        for prop in &analysis.hoisted_props {
            edits.push(TextEdit::new(
                prop.span.start,
                prop.span.end,
                prop.var_name.clone(),
            ));
            if prop.emit_decl {
                prelude_decls.push(format!(
                    "const {} = /* @__PURE__ */ {};",
                    prop.var_name, prop.init_js
                ));
            }
            compiled_sites += 1;
        }

        for site in &analysis.fast_path_sites {
            used_runtime.insert(ReactRuntimeFeature::ElementSymbol);
            edits.push(TextEdit::new(
                site.call_span.start,
                site.props_span.start,
                emit_fast_path_prefix(site, &refs),
            ));
            edits.push(TextEdit::new(
                site.props_span.end,
                site.call_span.end,
                emit_fast_path_suffix(site),
            ));
            compiled_sites += 1;
        }

        if compiled_sites == 0 {
            return AdapterResult {
                diagnostics: analysis.diagnostics,
                ..AdapterResult::default()
            };
        }

        let runtime_js = emit_react_runtime(
            &refs,
            analysis.info.version,
            analysis.info.jsx_probe_callee.as_deref(),
            &used_runtime,
        );

        let mut top_block: Vec<String> = Vec::new();
        if !runtime_js.is_empty() {
            top_block.push(runtime_js);
        }
        top_block.extend(prelude_decls);

        alloyc_mir::normalize_token_boundary_edits(ctx.source, &mut edits);

        if !top_block.is_empty() {
            let offset = analysis.info.after_imports_offset;
            let joined = top_block.join("\n");
            let formatted = if offset > 0 {
                format!("\n{joined}\n")
            } else {
                format!("{joined}\n")
            };
            edits.push(TextEdit::insert(offset, formatted));
        }

        if !post_init_decls.is_empty() {
            let offset = analysis
                .info
                .react_init_end_offset
                .max(analysis.info.after_imports_offset);
            let formatted = format!("\n{}\n", post_init_decls.join("\n"));
            edits.push(TextEdit::insert(offset, formatted));
        }

        let mut erased_packages = FxHashSet::default();
        let mut erasure_init_markers = Vec::new();
        let mut erasure_decl_markers = Vec::new();

        if analysis.can_erase_react_dom_server {
            for sp in &analysis.info.react_dom_server_import_spans {
                edits.push(TextEdit::delete(sp.start, sp.end));
            }
            erased_packages.insert("react-dom".to_string());
            erasure_init_markers.extend_from_slice(REACT_DOM_SERVER_ERASURE_INIT_MARKERS);
            erasure_decl_markers.extend_from_slice(REACT_DOM_SERVER_ERASURE_DECL_MARKERS);
        }

        AdapterResult {
            edits,
            compiled_sites,
            erased_packages,
            erasure_init_markers,
            erasure_decl_markers,
            diagnostics: analysis.diagnostics,
        }
    }
}

fn source_might_contain_react(source: &str) -> bool {
    source.contains("react")
        || source.contains("$$typeof")
        || source.contains("renderToString")
        || source.contains("renderToStaticMarkup")
}
