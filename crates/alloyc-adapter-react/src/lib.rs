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

use crate::analyze::{analyze_with_origins, detect_react_module, CjsModuleKind, ReactBindingKind, VNodeOrigins};
use crate::codegen::{
    emit_fast_path_factory_edits, emit_fast_path_factory_init, emit_fast_path_prefix,
    emit_fast_path_suffix, emit_react_runtime, emit_ssr_helper_fn, emit_ssr_root,
};
use crate::ir::{FastPathKeyIr, FastPathTagIr, ReactRuntimeFeature, ReactRuntimeRefs, ReactVersion};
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
        self.transform_with_origins(ctx, None)
    }

    fn transform_with_origins(
        &self,
        ctx: &AdapterContext<'_>,
        mut record: Option<&mut alloyc_adapter::RecordInsertion<'_>>,
    ) -> AdapterResult {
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
        let mut copies = record.as_ref().map(|_| VNodeOrigins::default());
        let analysis = analyze_with_origins(ctx, &refs, copies.as_mut());

        if !analysis.info.has_any_react() {
            return AdapterResult::default();
        }

        let mut edits: Vec<TextEdit> = Vec::new();
        let mut used_runtime: BTreeSet<ReactRuntimeFeature> = BTreeSet::new();
        let mut prelude = Declarations::default();
        let mut post_init = Declarations::default();
        let mut compiled_sites = 0usize;

        for helper in &analysis.ssr_helpers {
            let emitted = emit_ssr_helper_fn(helper, &refs);
            used_runtime.extend(emitted.used_runtime);
            prelude.code.push_str(&emitted.code);
            prelude.code.push('\n');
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
            let decls = if vnode.needs_post_react_init { &mut post_init } else { &mut prelude };
            let fragments = copies.as_mut().and_then(|c| c.remove(&vnode.span));
            decls.declare(&vnode.var_name, &vnode.init_js, fragments.into_iter().flatten());
            compiled_sites += 1;
        }

        for prop in &analysis.hoisted_props {
            edits.push(TextEdit::new(
                prop.span.start,
                prop.span.end,
                prop.var_name.clone(),
            ));
            if prop.emit_decl {
                let fragment = record.is_some().then_some((0, prop.span));
                prelude.declare(&prop.var_name, &prop.init_js, fragment);
            }
            compiled_sites += 1;
        }

        let has_factory_required_site = analysis.fast_path_sites.iter().any(|s| {
            matches!(s.tag, FastPathTagIr::Expr(_))
                || matches!(s.key, FastPathKeyIr::DynamicExprSpan(_))
        });
        let has_dynamic_key_span = analysis
            .fast_path_sites
            .iter()
            .any(|s| matches!(s.key, FastPathKeyIr::DynamicExprSpan(_)));
        let use_jsx_factory = has_factory_required_site
            || (ctx.target.optimize != alloyc_air::OptimizePreset::Speed
                && analysis.fast_path_sites.len() >= 8);
        let jsx_factory_var = if use_jsx_factory {
            used_runtime.insert(ReactRuntimeFeature::ElementSymbol);
            let var_name = format!("{}_jx", refs.prefix);
            let init_js = emit_fast_path_factory_init(analysis.info.version, &refs);
            prelude.declare(&var_name, &init_js, None);
            Some(var_name)
        } else {
            None
        };
        let key_helper_var = if has_dynamic_key_span {
            let var_name = format!("{}_rk", refs.prefix);
            prelude.declare(&var_name, "(k=>k!==void 0?\"\"+k:null)", None);
            Some(var_name)
        } else {
            None
        };

        for site in &analysis.fast_path_sites {
            used_runtime.insert(ReactRuntimeFeature::ElementSymbol);
            if let Some(ref fvar) = jsx_factory_var {
                for (start, end, text) in
                    emit_fast_path_factory_edits(site, fvar, key_helper_var.as_deref())
                {
                    edits.push(TextEdit::new(start, end, text));
                }
            } else {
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
            }
            compiled_sites += 1;
        }

        if compiled_sites == 0 {
            return AdapterResult {
                diagnostics: analysis.diagnostics,
                ..AdapterResult::default()
            };
        }

        let use_bun_escape_html =
            ctx.target.triple == "oven-bun-jsc" && !ctx.source.contains("Bun");
        let runtime_js = emit_react_runtime(
            &refs,
            analysis.info.version,
            analysis.info.jsx_probe_callee.as_deref(),
            &used_runtime,
            use_bun_escape_html,
        );

        alloyc_mir::normalize_token_boundary_edits(ctx.source, &mut edits);
        let start = analysis.info.after_imports_offset;
        prelude.insert(start, runtime_js, &mut record, &mut edits);
        let after_init = analysis.info.react_init_end_offset.max(start);
        post_init.insert(after_init, String::new(), &mut record, &mut edits);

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

#[derive(Default)]
struct Declarations {
    code: String,
    fragments: Vec<(usize, alloyc_mir::ByteSpan)>,
}

impl Declarations {
    fn declare(
        &mut self,
        name: &str,
        init: &str,
        fragments: impl IntoIterator<Item = (usize, alloyc_mir::ByteSpan)>,
    ) {
        use std::fmt::Write;
        write!(self.code, "const {name} = /* @__PURE__ */ ").unwrap();
        let at = self.code.len();
        self.fragments.extend(fragments.into_iter().map(|(i, span)| (at + i, span)));
        self.code.push_str(init);
        self.code.push_str(";\n");
    }

    fn insert(
        self,
        pos: usize,
        mut runtime: String,
        record: &mut Option<&mut alloyc_adapter::RecordInsertion<'_>>,
        edits: &mut Vec<TextEdit>,
    ) {
        if self.code.is_empty() && runtime.is_empty() {
            return;
        }
        if !runtime.is_empty() {
            runtime.push('\n');
        }
        if pos != 0 {
            runtime.insert(0, '\n');
        }
        if let Some(record) = record {
            for (index, span) in self.fragments {
                record(pos, runtime.len() + index, span);
            }
        }
        runtime.push_str(&self.code);
        edits.push(TextEdit::insert(pos, runtime));
    }
}
