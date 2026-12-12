//! Post-bundle **Vue 3** AOT compiler adapter (`VueAdapter`) for `alloyc`.
//!
//! All Vue 3 IR (`ir`), Oxc AST analysis (`analyze`), and JS lowering + minimal inline
//! SSR runtime (`codegen`) live strictly inside this crate.

pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{analyze_vue_module, detect_vue_symbols, VuePackageKind};
use crate::codegen::{emit_vue_runtime, VueRuntimeRefs};
use crate::ir::js_string_literal;
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter, Diagnostic};
use alloyc_mir::{pick_safe_prefix, TextEdit};
use oxc_ast::ast::Statement;
use oxc_span::GetSpan;
use rustc_hash::FxHashSet;

/// Top-level init markers safe to drop when `@vue/server-renderer` is 100% erased.
const VUE_SSR_ERASURE_INIT_MARKERS: &[&str] = &[
    "ssrUtils",
    "init_server_renderer",
    "renderToString",
];

/// Declaration markers identifying bundled `@vue/server-renderer` code when SourceMap V3
/// provenance is unavailable.
const VUE_SSR_ERASURE_DECL_MARKERS: &[&str] = &[
    "@vue/server-renderer",
    "ssrRenderAttrs",
    "ssrRenderDynamicAttr",
    "ssrRenderAttr",
    "ssrRenderClass",
    "ssrRenderStyle",
    "ssrInterpolate",
    "ssrRenderComponent",
    "ssrRenderSlot",
    "ssrRenderSlotInner",
    "ssrRenderTeleport",
    "ssrRenderSuspense",
    "ssrRenderList",
    "ssrIncludeBooleanAttr",
    "ssrLooseEqual",
    "ssrLooseContain",
    "ssrGetDynamicModelProps",
    "ssrRenderDynamicModel",
    "renderComponentVNode",
    "renderToString",
    "renderToNodeStream",
    "renderToWebStream",
    "unrollBuffer",
    "createBuffer",
    "isSSRSafeAttrName",
    "isRenderableAttrValue",
];

/// Declaration markers identifying bundled `@vue/shared` helpers when 100% erased.
const VUE_SHARED_ERASURE_DECL_MARKERS: &[&str] = &[
    "@vue/shared",
    "normalizeClass",
    "normalizeStyle",
    "parseStringStyle",
    "stringifyStyle",
    "toDisplayString",
    "escapeHtml",
    "hyphenate",
];

/// Declaration markers identifying bundled `vue` / `@vue/runtime-core` / `@vue/runtime-dom`
/// declarations when 100% erased (e.g. pure static SSR endpoints).
const VUE_CORE_ERASURE_DECL_MARKERS: &[&str] = &[
    "@vue/runtime-core",
    "@vue/runtime-dom",
    "createBaseVNode",
    "createElementVNode",
    "createElementBlock",
    "createStaticVNode",
    "createSSRApp",
    "ensureHydrationRenderer",
    "__v_isVNode",
];

/// Post-bundle Vue 3 AOT adapter implementing `alloyc_adapter::BundleAdapter`.
#[derive(Debug, Default, Clone, Copy)]
pub struct VueAdapter;

fn find_after_imports_offset(ctx: &AdapterContext<'_>) -> usize {
    let mut offset = 0usize;
    for stmt in &ctx.program.body {
        if matches!(stmt, Statement::ImportDeclaration(_)) {
            offset = stmt.span().end as usize;
        }
    }
    offset
}

impl BundleAdapter for VueAdapter {
    fn name(&self) -> &'static str {
        "vue"
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let symbols = detect_vue_symbols(ctx);
        if symbols.is_empty() {
            return AdapterResult::default();
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_vue");
        let refs = VueRuntimeRefs::with_prefix(&prefix);
        let analysis = analyze_vue_module(ctx, symbols, &refs, &prefix);

        let mut diagnostics = analysis.diagnostics;
        if analysis.replacements.is_empty() {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        // Sort and filter overlapping replacements defensively
        let mut sorted = analysis.replacements;
        sorted.sort_by_key(|r| (r.span.start, std::cmp::Reverse(r.span.end)));

        let mut edits: Vec<TextEdit> = Vec::with_capacity(sorted.len() + 4);
        let mut accepted_spans: Vec<(usize, usize)> = Vec::with_capacity(sorted.len());
        let mut compiled_sites = 0usize;

        for repl in sorted {
            let overlaps = accepted_spans
                .iter()
                .any(|&(s, e)| repl.span.start < e && repl.span.end > s);
            if overlaps {
                continue;
            }
            accepted_spans.push(repl.span.as_tuple());
            diagnostics.push(Diagnostic::compiled(
                "vue",
                repl.diag_code,
                repl.diag_message,
                Some(repl.span.as_tuple()),
            ));
            edits.push(TextEdit::new(
                repl.span.start,
                repl.span.end,
                repl.replacement,
            ));
            compiled_sites += 1;
        }

        if compiled_sites == 0 {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        // Add `createStaticVNode` ESM import if needed for unbundled ESM `createStaticVNode` fusion
        if let Some((spec, alias)) = &analysis.needs_esm_static_vnode_import {
            edits.push(TextEdit::insert(
                0,
                format!(
                    "import {{ createStaticVNode as {alias} }} from {};\n",
                    js_string_literal(spec)
                ),
            ));
        }

        // Emit minimal inline Vue SSR runtime helpers once (after imports)
        let runtime_decls = emit_vue_runtime(&refs, &analysis.used_runtime);
        if !runtime_decls.is_empty() {
            let rt_offset = find_after_imports_offset(ctx);
            let formatted = if rt_offset > 0 {
                format!("\n{runtime_decls}\n")
            } else {
                format!("{runtime_decls}\n")
            };
            edits.push(TextEdit::insert(rt_offset, formatted));
        }

        // Emit hoisted static VNode / createStaticVNode constants at zero-TDZ offset
        if !analysis.hoisted_decls.is_empty() {
            let decl_lines: Vec<String> = analysis
                .hoisted_decls
                .iter()
                .map(|h| format!("const {} = {};", h.var_name, h.init_expr))
                .collect();
            let offset = analysis.hoist_insert_offset;
            let formatted = if offset > 0 {
                format!("\n{}\n", decl_lines.join("\n"))
            } else {
                format!("{}\n", decl_lines.join("\n"))
            };
            edits.push(TextEdit::insert(offset, formatted));
        }

        // Strip fully eliminated Vue ESM imports and populate dead-library erasure markers
        let mut erased_packages = FxHashSet::default();
        let mut erasure_init_markers: Vec<&'static str> = Vec::new();
        let mut erasure_decl_markers: Vec<&'static str> = Vec::new();

        if analysis.can_erase_ssr {
            erased_packages.insert("@vue/server-renderer".to_string());
            erasure_init_markers.extend_from_slice(VUE_SSR_ERASURE_INIT_MARKERS);
            erasure_decl_markers.extend_from_slice(VUE_SSR_ERASURE_DECL_MARKERS);
        }
        if analysis.can_erase_shared {
            erased_packages.insert("@vue/shared".to_string());
            erasure_decl_markers.extend_from_slice(VUE_SHARED_ERASURE_DECL_MARKERS);
        }
        if analysis.can_erase_core {
            erased_packages.insert("vue".to_string());
            erased_packages.insert("@vue/runtime-core".to_string());
            erased_packages.insert("@vue/runtime-dom".to_string());
            erasure_decl_markers.extend_from_slice(VUE_CORE_ERASURE_DECL_MARKERS);
        }

        for imp in &analysis.symbols.import_decls {
            let can_strip = match imp.pkg {
                VuePackageKind::ServerRenderer => analysis.can_erase_ssr,
                VuePackageKind::Shared => analysis.can_erase_shared,
                VuePackageKind::Vue
                | VuePackageKind::RuntimeCore
                | VuePackageKind::RuntimeDom => {
                    analysis.can_erase_core && (!analysis.symbols.has_shared_pkg || analysis.can_erase_shared)
                }
            };
            if can_strip {
                edits.push(TextEdit::delete(imp.span.start, imp.span.end));
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_adapter::DiagnosticKind;
    use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
    use alloyc_mir::apply_text_edits;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn run_vue_adapter(source: &str) -> (String, AdapterResult) {
        let adapter = VueAdapter;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "input parse errors: {:?}",
            parsed.diagnostics
        );
        let ctx = AdapterContext {
            source,
            program: &parsed.program,
            provenance: None,
            target: &CLOUDFLARE_WORKERD_V8,
        };
        let res = adapter.transform(&ctx);
        let out = apply_text_edits(source, &res.edits);

        let alloc2 = Allocator::default();
        let parsed2 = Parser::new(&alloc2, &out, SourceType::mjs()).parse();
        assert!(
            parsed2.diagnostics.is_empty(),
            "output parse errors: {:?}\n{out}",
            parsed2.diagnostics
        );
        (out, res)
    }

    #[test]
    fn hoists_and_fuses_static_vnode_children_respecting_open_block() {
        let src = r#"
import { openBlock, createElementBlock, createElementVNode, createStaticVNode, toDisplayString } from "vue";

export function render(_ctx) {
  return (openBlock(), createElementBlock("main", { class: "page" }, [
    createElementVNode("header", { class: "hero" }, [
      createElementVNode("h1", null, "Welcome to Vue"),
      createElementVNode("p", { id: "sub" }, "Fast & Static")
    ]),
    createElementVNode("p", null, toDisplayString(_ctx.msg), 1)
  ]));
}
"#;
        let (out, res) = run_vue_adapter(src);
        assert_eq!(res.compiled_sites, 1);
        assert!(out.contains("const __ak_vue_h0 = /*#__PURE__*/ createStaticVNode("));
        assert!(out.contains(r#"<header class=\"hero\"><h1>Welcome to Vue</h1><p id=\"sub\">Fast &amp; Static</p></header>"#));
        // openBlock / createElementBlock root and dynamic patchFlag=1 child preserved!
        assert!(out.contains("openBlock(), createElementBlock(\"main\""));
        assert!(out.contains("toDisplayString(_ctx.msg), 1"));
        assert!(res.diagnostics.iter().any(|d| d.code == "vue.static_vnode.fused"));
    }

    #[test]
    fn partially_evaluates_normalize_class_and_normalize_style() {
        let src = r#"
import { normalizeClass, normalizeStyle } from "@vue/shared";

export function compute(cond, isLarge, dynColor) {
  const c1 = normalizeClass(["btn", cond ? "active" : "", { disabled: false }]);
  const c2 = normalizeClass(["card", { lg: isLarge, fixed: true }]);
  const s1 = normalizeStyle({ color: "red", fontSize: "14px" });
  const s2 = normalizeStyle(["color: red; font-size: 14px", { color: "blue", margin: "4px" }]);
  const s3 = normalizeStyle(["display: flex", { color: dynColor }]);
  return { c1, c2, s1, s2, s3 };
}
"#;
        let (out, res) = run_vue_adapter(src);
        assert_eq!(res.compiled_sites, 5);
        assert!(res.erased_packages.contains("@vue/shared"));
        assert!(!out.contains("normalizeClass("));
        assert!(!out.contains("normalizeStyle("));
        assert!(out.contains(r#"(cond ? "btn active" : "btn")"#));
        assert!(out.contains(r#"(isLarge ? "card lg fixed" : "card fixed")"#));
        assert!(out.contains(r#"{ color: "red", fontSize: "14px" }"#));
        assert!(out.contains(r#"{ color: "blue", "font-size": "14px", margin: "4px" }"#));
        assert!(out.contains(r#"{ display: "flex", color: dynColor }"#));
    }

    #[test]
    fn compiles_ssr_attrs_interpolate_folds_push_and_erases_server_renderer() {
        let src = r#"
import { ssrRenderAttrs, ssrInterpolate } from "@vue/server-renderer";

export function ssrRender(_ctx, _push) {
  _push(`<div${ssrRenderAttrs({ class: ["card", _ctx.active ? "on" : ""], id: "app" })}>`);
  _push(`<h1>${ssrInterpolate("Hello <Vue> & Friends")}</h1>`);
  _push(`<p>${ssrInterpolate(_ctx.user)}</p>`);
  _push(`</div>`);
}
"#;
        let (out, res) = run_vue_adapter(src);
        assert_eq!(res.compiled_sites, 1);
        assert!(res.erased_packages.contains("@vue/server-renderer"));
        assert!(!out.contains("@vue/server-renderer"));
        assert!(out.contains("vue.ssr_push.folded") || res.diagnostics.iter().any(|d| d.code == "vue.ssr_push.folded"));
        assert!(out.contains("Hello &lt;Vue&gt; &amp; Friends"));
        assert!(out.contains("__ak_vue_interp(_ctx.user)"));
    }

    #[test]
    fn compiles_pure_static_ssr_component_render_to_string() {
        let src = r#"
import { createSSRApp, createElementVNode } from "vue";
import { renderToString } from "@vue/server-renderer";

const StaticHero = {
  render() {
    return createElementVNode("section", { class: ["hero", { dark: true }], id: "top" }, [
      createElementVNode("h1", null, "AlloyKit <Vue>"),
      createElementVNode("img", { src: "/logo.png", alt: "" }),
      createElementVNode("input", { disabled: true })
    ]);
  }
};

export function handler() {
  return renderToString(createSSRApp(StaticHero));
}
"#;
        let (out, res) = run_vue_adapter(src);
        assert!(res.erased_packages.contains("@vue/server-renderer"));
        assert!(out.contains(
            r#"Promise.resolve("<section class=\"hero dark\" id=\"top\"><h1>AlloyKit &lt;Vue&gt;</h1><img src=\"/logo.png\" alt><input disabled></section>")"#
        ));
    }

    #[test]
    fn emits_fallback_diagnostics_for_unsound_constructs() {
        let src = r#"
import { createElementVNode, withDirectives, renderSlot, Teleport, normalizeClass } from "vue";
import { ssrRenderAttrs } from "@vue/server-renderer";

export function render(_ctx, $slots) {
  const shadowed = (normalizeClass) => normalizeClass(["a", "b"]);
  const d = withDirectives(createElementVNode("input", { modelValue: _ctx.x }), []);
  const s = renderSlot($slots, "default");
  const t = createElementVNode(Teleport, { to: "body" }, [createElementVNode("div", null, "hi")]);
  const spread = createElementVNode("div", { ..._ctx.props }, "x");
  const dynAttrs = ssrRenderAttrs({ ..._ctx.attrs });
  return [shadowed, d, s, t, spread, dynAttrs];
}
"#;
        let (_out, res) = run_vue_adapter(src);
        assert_eq!(res.compiled_sites, 0);
        assert!(res.erased_packages.is_empty());
        let codes: Vec<&str> = res
            .diagnostics
            .iter()
            .filter(|d| d.kind == DiagnosticKind::Fallback)
            .map(|d| d.code.as_str())
            .collect();
        assert!(codes.contains(&"vue.shadowed_binding.fallback"), "{codes:?}");
        assert!(codes.contains(&"vue.directive.fallback"), "{codes:?}");
        assert!(codes.contains(&"vue.slot.fallback"), "{codes:?}");
        assert!(codes.contains(&"vue.builtin_component.fallback"), "{codes:?}");
        assert!(codes.contains(&"vue.dynamic_props.fallback"), "{codes:?}");
    }
}
