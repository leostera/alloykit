//! Post-bundle SolidJS (`solid-js` & `solid-js/web`) AOT compiler adapter (`SolidAdapter`).
//!
//! Keeps ALL SolidJS IR (`ir`), AST detection & analysis (`analyze`), and zero-dependency
//! JS lowering (`codegen`) strictly inside this crate.

pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{analyze_solid_module, compute_pre_normalize_edits, detect_solid_bindings};
use crate::codegen::emit_opt_site;
use crate::ir::ByteSpan;
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter, Diagnostic};
use alloyc_mir::{pick_safe_prefix, TextEdit};
use rustc_hash::FxHashSet;

/// Post-bundle SolidJS adapter implementing `alloyc_adapter::BundleAdapter`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SolidAdapter;

/// SolidJS top-level init markers safe to drop when `solid-js` is 100% erased.
const SOLID_ERASURE_INIT_MARKERS: &[&str] = &[
    "sharedConfig",
    "resolveSSRNode",
    "renderToString",
    "ssrAttribute",
    "ssrElement",
    "delegateEvents",
];

/// SolidJS library declaration markers identifying bundled runtime internals when
/// SourceMap V3 provenance is unavailable.
const SOLID_ERASURE_DECL_MARKERS: &[&str] = &[
    "resolveSSRNode",
    "insertExpression",
    "normalizeIncomingArray",
    "sharedConfig",
    "createComponent",
    "renderToString",
    "ssrAttribute",
    "ssrElement",
    "mergeProps",
    "splitProps",
    "propTraps",
    "VoidElements",
    "delegateEvents",
    "createRenderEffect",
    "createSignal",
    "createMemo",
    "&quot;",
    "&amp;",
    "classList.toggle",
];

use alloyc_mir::overlaps_any_span as overlaps_any;

impl BundleAdapter for SolidAdapter {
    fn name(&self) -> &'static str {
        "solid"
    }

    fn pre_normalize(&self, ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        compute_pre_normalize_edits(ctx)
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let bindings = detect_solid_bindings(ctx);
        if bindings.is_empty() {
            return AdapterResult::default();
        }

        let analyzed = analyze_solid_module(ctx, &bindings);
        let mut diagnostics = Vec::new();
        for fb in &analyzed.fallbacks {
            diagnostics.push(Diagnostic::fallback(
                "solid",
                fb.code,
                fb.message.clone(),
                Some(fb.span.as_tuple()),
            ));
        }

        let total_sites = analyzed.opt_sites.len() + analyzed.template_dedups.len();
        if total_sites == 0 {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        let safe_tmp = pick_safe_prefix(ctx.source, "__ak_sc");
        let mut edits: Vec<TextEdit> = Vec::new();
        let mut emitted_spans: Vec<ByteSpan> = Vec::new();

        // 1. Delete dead non-exported pure SSR components that were 100% inlined away.
        for &sp in &analyzed.dead_comp_spans {
            edits.push(TextEdit::delete(sp.start, sp.end));
            emitted_spans.push(sp);
        }

        // 2. Emit all expression/call-site lowerings.
        for site in &analyzed.opt_sites {
            if overlaps_any(&emitted_spans, site.span) {
                continue;
            }
            let replacement = emit_opt_site(&site.kind, &safe_tmp);
            edits.push(TextEdit::new(site.span.start, site.span.end, replacement));
            emitted_spans.push(site.span);
            diagnostics.push(Diagnostic::compiled(
                "solid",
                site.diag_code,
                site.diag_message.clone(),
                Some(site.span.as_tuple()),
            ));
        }

        // 3. Emit component prop-object scalarization edits (params + prop reads).
        for plan in &analyzed.scalarizations {
            if !overlaps_any(&emitted_spans, plan.params_span) {
                edits.push(TextEdit::new(
                    plan.params_span.start,
                    plan.params_span.end,
                    format!("({})", plan.new_param_names.join(", ")),
                ));
                emitted_spans.push(plan.params_span);
            }
            for (rsp, param_name) in &plan.prop_read_edits {
                if !overlaps_any(&emitted_spans, *rsp) {
                    edits.push(TextEdit::new(rsp.start, rsp.end, param_name.clone()));
                    emitted_spans.push(*rsp);
                }
            }
        }

        // 4. Emit static `template("...")` deduplication edits.
        for td in &analyzed.template_dedups {
            if td.duplicate_is_exported {
                if !overlaps_any(&emitted_spans, td.duplicate_init_span) {
                    edits.push(TextEdit::new(
                        td.duplicate_init_span.start,
                        td.duplicate_init_span.end,
                        td.canonical_name.clone(),
                    ));
                    emitted_spans.push(td.duplicate_init_span);
                }
            } else {
                if !overlaps_any(&emitted_spans, td.duplicate_decl_span) {
                    edits.push(TextEdit::delete(
                        td.duplicate_decl_span.start,
                        td.duplicate_decl_span.end,
                    ));
                    emitted_spans.push(td.duplicate_decl_span);
                }
                for &rsp in &td.ref_spans {
                    if !overlaps_any(&emitted_spans, rsp) {
                        edits.push(TextEdit::new(rsp.start, rsp.end, td.canonical_name.clone()));
                        emitted_spans.push(rsp);
                    }
                }
            }
            diagnostics.push(Diagnostic::compiled(
                "solid",
                "solid.template.deduplicated",
                format!(
                    "Deduplicated static template `{}` into shared `{}`",
                    td.duplicate_name, td.canonical_name
                ),
                Some(td.duplicate_decl_span.as_tuple()),
            ));
        }

        // 5. Remove dead ESM imports whose bindings have zero surviving user references.
        for &imp_sp in &analyzed.dead_import_spans {
            if !overlaps_any(&emitted_spans, imp_sp) {
                edits.push(TextEdit::delete(imp_sp.start, imp_sp.end));
                emitted_spans.push(imp_sp);
            }
        }

        // 6. Declare erased packages ONLY when 100% of Solid call sites compiled cleanly and
        // zero references to Solid bindings survive anywhere in user code.
        let mut erased_packages = FxHashSet::default();
        let mut erasure_init_markers = Vec::new();
        let mut erasure_decl_markers = Vec::new();
        if analyzed.can_erase_solid {
            erased_packages.insert("solid-js".to_string());
            erased_packages.insert("dom-expressions".to_string());
            erasure_init_markers.extend_from_slice(SOLID_ERASURE_INIT_MARKERS);
            erasure_decl_markers.extend_from_slice(SOLID_ERASURE_DECL_MARKERS);
        }

        AdapterResult {
            edits,
            compiled_sites: total_sites,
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
    use crate::ir::{
        escape_solid_html, eval_ssr_attribute, eval_ssr_element, fold_ssr_chunks,
        merge_static_props, split_static_props, SsrArgIr, SsrFoldOutcome, StaticPropEntry,
        StaticValue,
    };
    use alloyc_adapter::DiagnosticKind;
    use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
    use alloyc_mir::apply_text_edits;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn run_adapter(source: &str) -> (String, AdapterResult) {
        let adapter = SolidAdapter;
        let alloc0 = Allocator::default();
        let parsed0 = Parser::new(&alloc0, source, SourceType::mjs()).parse();
        assert!(
            parsed0.diagnostics.is_empty(),
            "input JS parse error: {:?}",
            parsed0.diagnostics
        );
        let ctx0 = AdapterContext {
            source,
            program: &parsed0.program,
            provenance: None,
            target: &CLOUDFLARE_WORKERD_V8,
        };
        let norm_edits = adapter.pre_normalize(&ctx0);
        let normalized = if norm_edits.is_empty() {
            source.to_string()
        } else {
            apply_text_edits(source, &norm_edits)
        };

        let alloc1 = Allocator::default();
        let parsed1 = Parser::new(&alloc1, &normalized, SourceType::mjs()).parse();
        assert!(
            parsed1.diagnostics.is_empty(),
            "normalized JS parse error: {:?}\n{}",
            parsed1.diagnostics,
            normalized
        );
        let ctx1 = AdapterContext {
            source: &normalized,
            program: &parsed1.program,
            provenance: None,
            target: &CLOUDFLARE_WORKERD_V8,
        };
        let res = adapter.transform(&ctx1);
        let out = apply_text_edits(&normalized, &res.edits);

        let alloc2 = Allocator::default();
        let parsed2 = Parser::new(&alloc2, &out, SourceType::mjs()).parse();
        assert!(
            parsed2.diagnostics.is_empty(),
            "output JS parse error: {:?}\n{}",
            parsed2.diagnostics,
            out
        );
        (out, res)
    }

    #[test]
    fn ir_solid_escape_and_ssr_attribute_exact_semantics() {
        assert_eq!(
            escape_solid_html("a & b < c > \"d\"", false),
            "a &amp; b &lt; c > \"d\""
        );
        assert_eq!(
            escape_solid_html("a & b < c > \"d\"", true),
            "a &amp; b < c > &quot;d&quot;"
        );
        assert_eq!(
            eval_ssr_attribute("id", &StaticValue::String("hero".into()), false).as_deref(),
            Some(" id=\"hero\"")
        );
        assert_eq!(
            eval_ssr_attribute("title", &StaticValue::String("a & \"b\"".into()), false).as_deref(),
            Some(" title=\"a &amp; &quot;b&quot;\"")
        );
        assert_eq!(
            eval_ssr_attribute("disabled", &StaticValue::Bool(true), true).as_deref(),
            Some(" disabled")
        );
        assert_eq!(
            eval_ssr_attribute("disabled", &StaticValue::Bool(false), true).as_deref(),
            Some("")
        );
        assert_eq!(
            eval_ssr_attribute("id", &StaticValue::Null, false).as_deref(),
            Some("")
        );
    }

    #[test]
    fn ir_ssr_element_and_chunk_fusion() {
        let html = eval_ssr_element(
            "input",
            Some(&[
                ("type".into(), StaticValue::String("text".into())),
                ("disabled".into(), StaticValue::Bool(true)),
                ("className".into(), StaticValue::String("field".into())),
            ]),
            None,
        )
        .expect("void element");
        assert_eq!(html, "<input type=\"text\" disabled class=\"field\">");

        let full = fold_ssr_chunks(
            &["<div".into(), ">".into(), "</div>".into()],
            &[
                SsrArgIr::Static(" id=\"hero\"".into()),
                SsrArgIr::Static("Hello &amp; Bye".into()),
            ],
        );
        assert_eq!(
            full,
            SsrFoldOutcome::FullStatic("<div id=\"hero\">Hello &amp; Bye</div>".into())
        );

        let partial = fold_ssr_chunks(
            &["<div".into(), ">".into(), "<span>".into(), "</span></div>".into()],
            &[
                SsrArgIr::Static(" id=\"hero\"".into()),
                SsrArgIr::Static("Hi ".into()),
                SsrArgIr::Dynamic("user.name".into()),
            ],
        );
        assert_eq!(
            partial,
            SsrFoldOutcome::PartialFused {
                chunks: vec!["<div id=\"hero\">Hi <span>".into(), "</span></div>".into()],
                dynamic_args: vec!["user.name".into()],
                fused_count: 2,
            }
        );
    }

    #[test]
    fn ir_merge_and_split_props_honor_solid_undefined_fallthrough() {
        let mk = |k: &str, v: &str, undef: bool| StaticPropEntry {
            key: k.into(),
            value_src: v.into(),
            is_undefined: undef,
            static_value: None,
        };
        let merged = merge_static_props(&[
            vec![mk("a", "1", false), mk("b", "2", false)],
            vec![mk("a", "undefined", true), mk("b", "20", false), mk("c", "3", false)],
        ]);
        let pairs: Vec<(&str, &str)> = merged
            .iter()
            .map(|e| (e.key.as_str(), e.value_src.as_str()))
            .collect();
        // Solid's `mergeProps({ a: 1 }, { a: undefined })` keeps `a: 1`!
        assert_eq!(pairs, vec![("a", "1"), ("b", "20"), ("c", "3")]);

        let split = split_static_props(&merged, &[vec!["a".into()], vec!["c".into()]]);
        assert_eq!(split.len(), 3);
        assert_eq!(split[0].len(), 1);
        assert_eq!(split[0][0].key, "a");
        assert_eq!(split[1].len(), 1);
        assert_eq!(split[1][0].key, "c");
        assert_eq!(split[2].len(), 1);
        assert_eq!(split[2][0].key, "b");
    }

    #[test]
    fn folds_static_merge_props_and_split_props() {
        let src = r#"
import { mergeProps, splitProps } from "solid-js";
export const merged = mergeProps({ a: 1, keep: "yes" }, { keep: undefined, b: 2 });
export const [local, rest] = splitProps({ a: 1, b: 2, c: 3 }, ["a", "c"]);
"#;
        let (out, res) = run_adapter(src);
        assert_eq!(res.compiled_sites, 2);
        assert!(res.erased_packages.contains("solid-js"));
        assert!(!out.contains("solid-js"));
        assert!(out.contains("a: 1, keep: \"yes\", b: 2"), "out:\n{out}");
        assert!(out.contains("[{ a: 1, c: 3 }, { b: 2 }]"), "out:\n{out}");
    }

    #[test]
    fn deduplicates_identical_templates_and_lowers_insert_classlist_style() {
        let src = r#"
import { template, insert, classList, style } from "solid-js/web";

const _tmpl$ = template("<div><span></span></div>");
const _tmpl$2 = template("<div><span></span></div>");
const _tmpl$svg = template("<svg><path></path></svg>", false, true);

export function renderCard() {
  const a = _tmpl$();
  const b = _tmpl$2();
  const s = _tmpl$svg();
  insert(a.firstChild, "Hello");
  insert(b.firstChild, 42, null);
  classList(a, { active: true, "foo bar": true, hidden: false });
  style(b, { color: "red", "font-size": "14px" });
  return [a, b, s];
}
"#;
        let (out, res) = run_adapter(src);
        assert_eq!(res.compiled_sites, 5);
        assert!(!out.contains("_tmpl$2"), "duplicate template not removed:\n{out}");
        assert!(out.contains("a.firstChild.textContent = \"Hello\""), "out:\n{out}");
        assert!(out.contains("b.firstChild.append(\"42\")"), "out:\n{out}");
        assert!(
            out.contains("a.classList.add(\"active\", \"foo\", \"bar\")")
                && out.contains("a.classList.remove(\"hidden\")"),
            "out:\n{out}"
        );
        assert!(
            out.contains("b.style.cssText = \"color:red;font-size:14px;\""),
            "out:\n{out}"
        );
    }

    #[test]
    fn devirtualizes_pure_component_and_scalarizes_props() {
        let src = r#"
import { createComponent } from "solid-js";
import { template, insert } from "solid-js/web";

const _tmpl$ = template("<span></span>");

function Badge(props) {
  const el = _tmpl$();
  el.textContent = props.label;
  el.setAttribute("data-rank", props.rank);
  return el;
}

export function mount() {
  return createComponent(Badge, { label: "Pro", rank: 1 });
}
"#;
        let (out, res) = run_adapter(src);
        assert_eq!(res.compiled_sites, 1);
        assert!(!out.contains("createComponent"), "out:\n{out}");
        assert!(out.contains("Badge(\"Pro\", 1)"), "expected scalarized call, got:\n{out}");
        assert!(!out.contains("{ label:"), "prop object should be eliminated:\n{out}");
    }

    #[test]
    fn preserves_reactive_getters_signals_and_boundaries_with_fallbacks() {
        let src = r#"
import { createComponent, createSignal, createContext, useContext, ErrorBoundary } from "solid-js";
import { template, insert, classList, style } from "solid-js/web";

const ThemeCtx = createContext("light");
const _tmpl$ = template("<div></div>");

function PureComp(props) {
  const el = _tmpl$();
  el.textContent = props.label;
  return el;
}

function ReactiveComp(props) {
  const [count] = createSignal(0);
  const el = _tmpl$();
  insert(el, () => count());
  return el;
}

function ContextComp() {
  const theme = useContext(ThemeCtx);
  const el = _tmpl$();
  el.textContent = theme;
  return el;
}

export function App(dynProps) {
  const [active] = createSignal(true);
  const el = _tmpl$();
  classList(el, { active: active() });
  style(el, { color: active() ? "red" : "blue" });
  insert(el, () => active());
  const c1 = createComponent(PureComp, { get label() { return active() ? "a" : "b"; } });
  const c2 = createComponent(PureComp, { ...dynProps });
  const c3 = createComponent(ReactiveComp, { x: 1 });
  const c4 = createComponent(ContextComp, {});
  const c5 = createComponent(ErrorBoundary, { fallback: "err" });
  return [el, c1, c2, c3, c4, c5];
}
"#;
        let (out, res) = run_adapter(src);
        assert_eq!(res.compiled_sites, 0, "NO unsafe sites may compile:\n{out}");
        assert!(res.edits.is_empty());
        assert!(res.erased_packages.is_empty());

        let codes: Vec<&str> = res
            .diagnostics
            .iter()
            .filter(|d| d.kind == DiagnosticKind::Fallback)
            .map(|d| d.code.as_str())
            .collect();
        assert!(codes.contains(&"solid.create_component.reactive_getter"), "{codes:?}");
        assert!(codes.contains(&"solid.create_component.spread_props"), "{codes:?}");
        assert!(codes.contains(&"solid.create_component.tracking_boundary"), "{codes:?}");
        assert!(codes.contains(&"solid.create_component.dynamic_component"), "{codes:?}");
        assert!(codes.contains(&"solid.insert.fallback"), "{codes:?}");
        assert!(codes.contains(&"solid.class_list.fallback"), "{codes:?}");
        assert!(codes.contains(&"solid.style.fallback"), "{codes:?}");
    }

    #[test]
    fn uses_untrack_for_reactive_component_when_untrack_in_scope() {
        let src = r#"
import { createComponent, createSignal, untrack } from "solid-js";
import { template, insert } from "solid-js/web";

const _tmpl$ = template("<div></div>");

function Counter(props) {
  const [n] = createSignal(props.initial);
  const el = _tmpl$();
  insert(el, () => n());
  return el;
}

export function mount() {
  return createComponent(Counter, { initial: 5 });
}
"#;
        let (out, res) = run_adapter(src);
        assert_eq!(res.compiled_sites, 1);
        assert!(
            out.contains("untrack(() => Counter({ initial: 5 }))"),
            "expected untrack boundary preservation:\n{out}"
        );
    }

    #[test]
    fn folds_static_ssr_and_erases_solid_web_completely() {
        let src = r#"
import { createComponent } from "solid-js";
import { ssr, escape, ssrAttribute, renderToString } from "solid-js/web";

function Badge(props) {
  return ssr(["<span", ">", "</span>"], ssrAttribute("class", props.cls, false), escape(props.text));
}

export const html = renderToString(() =>
  ssr(
    ["<main", ">", "</main>"],
    ssrAttribute("id", "hero", false),
    createComponent(Badge, { cls: "pill", text: "A & <B>" })
  )
);
"#;
        let (out, res) = run_adapter(src);
        assert!(res.compiled_sites >= 1);
        assert!(res.erased_packages.contains("solid-js"), "should erase solid-js:\n{out}");
        assert!(!out.contains("solid-js"), "imports should be stripped:\n{out}");
        assert!(!out.contains("Badge"), "dead pure SSR component should be pruned:\n{out}");
        assert!(
            out.contains("\"<main id=\\\"hero\\\"><span class=\\\"pill\\\">A &amp; &lt;B></span></main>\""),
            "unexpected SSR output:\n{out}"
        );
    }

    #[test]
    fn no_false_positive_split_props_on_non_solid_server_bundle() {
        let src = r#"
function splitProps(obj, keys) {
  const s = new Set(keys);
  const picked = {};
  const other = {};
  for (const k of Object.keys(obj)) {
    if (s.has(k)) picked[k] = obj[k];
    else other[k] = obj[k];
  }
  return [picked, other];
}
function createComponent(tag, opts) {
  return { tag, opts };
}
export function handle(req) {
  const [a, b] = splitProps(req, ["id"]);
  return createComponent("div", { a, b });
}
"#;
        let (_out, res) = run_adapter(src);
        assert_eq!(res.compiled_sites, 0);
        assert!(res.edits.is_empty());
        assert!(
            res.diagnostics.is_empty(),
            "non-Solid server bundle must emit ZERO Solid diagnostics, got: {:?}",
            res.diagnostics
        );
    }
}
