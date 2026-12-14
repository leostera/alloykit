use alloyc_adapter::{BundleAdapter, DiagnosticKind};
use alloyc_adapter_svelte::SvelteAdapter;
use alloyc_air::target::GENERIC_ES_ANY;
use alloyc_opt::{CompileOptions, CompileResult, compile_bundle};
use oxc_sourcemap::SourceMapBuilder;

fn compile_svelte(code: &str, minify: bool) -> CompileResult {
    let adapter = SvelteAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&adapter];
    compile_bundle(
        code,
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

fn compile_svelte_with_map(code: &str, map_json: &str, minify: bool) -> CompileResult {
    let adapter = SvelteAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&adapter];
    compile_bundle(
        code,
        &adapters,
        &CompileOptions {
            file_path: "bundle.mjs",
            source_map_json: Some(map_json),
            target: GENERIC_ES_ANY,
            enable_adapters: true,
            enable_const_fold: true,
            minify,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle with sourcemap should succeed")
}

#[test]
fn ssr_unbundled_esm_folds_helpers_fuses_payload_and_prunes_import() {
    let src = r#"
import * as $ from "svelte/internal/server";

export function Hero($$payload) {
  $$payload.out += "<!--[-->";
  $$payload.out += `<section${$.attr("class", $.clsx("hero", { featured: true, draft: false }), false)}${$.attr("disabled", true, true)}${$.attr("hidden", false, true)}>`;
  $$payload.out += "<h1>";
  $$payload.out += $.escape('Tom & "Jerry" <1> > 0');
  $$payload.out += "</h1><span";
  $$payload.out += $.attr("data-title", 'A "quoted" & <safe> val', false);
  $$payload.out += ">";
  $$payload.out += $.stringify(42);
  $$payload.out += $.stringify(null);
  $$payload.out += "</span></section><!--]-->";
}
"#;

    let res = compile_svelte(src, false);
    assert!(
        !res.code.contains("svelte/internal/server"),
        "unused svelte/internal/server import should be erased:\n{}",
        res.code
    );
    assert!(
        !res.code.contains("$.escape")
            && !res.code.contains("$.attr")
            && !res.code.contains("$.clsx")
            && !res.code.contains("$.stringify"),
        "all static SSR helpers should be folded:\n{}",
        res.code
    );

    let expected_html = concat!(
        "<!--[-->",
        "<section class=\"hero featured\" disabled>",
        "<h1>Tom &amp; \"Jerry\" &lt;1> > 0</h1>",
        "<span data-title=\"A &quot;quoted&quot; &amp; &lt;safe> val\">42</span>",
        "</section><!--]-->"
    );
    let expected_lit = serde_json::to_string(expected_html).unwrap();
    assert!(
        res.code.contains(&format!("$$payload.out += {expected_lit};")),
        "expected single fused payload write with exact escaping & hydration markers.\nExpected literal: {expected_lit}\nGot:\n{}",
        res.code
    );
    assert!(
        res.stats.erased_packages.contains(&"svelte".to_string()),
        "pure static SSR module should mark svelte erased: {:?}",
        res.stats.erased_packages
    );
}

#[test]
fn ssr_svelte_530_push_coalescing_and_partial_import_pruning() {
    let src = r#"
import { escape, attr, clsx, stringify } from "svelte/internal/server";

export function StaticCard($$payload) {
  $$payload.out.push("<!--[-->");
  $$payload.out.push("<div", attr("class", clsx("card", ["shadow", { active: true }]), false), ">");
  $$payload.out.push(escape("Hi & <bye>"), stringify(7), "</div><!--]-->");
}

export function DynamicCard($$payload, user) {
  $$payload.out.push("<p>", escape("Hello, "), escape(user), "</p>");
}
"#;

    let res = compile_svelte(src, false);
    assert!(
        res.code.contains(
            r#"$$payload.out.push("<!--[--><div class=\"card shadow active\">Hi &amp; &lt;bye>7</div><!--]-->");"#
        ),
        "consecutive static push calls should coalesce into one push:\n{}",
        res.code
    );
    assert!(
        res.code
            .contains(r#"$$payload.out.push("<p>Hello, ", escape(user), "</p>");"#),
        "mixed static/dynamic push should merge adjacent static args:\n{}",
        res.code
    );
    // `attr`, `clsx`, and `stringify` are 100% eliminated, while `escape` is still used by DynamicCard.
    assert!(
        res.code
            .contains(r#"import { escape } from "svelte/internal/server";"#),
        "unused named imports should be pruned while preserving live `escape`:\n{}",
        res.code
    );
    assert!(
        !res.stats.erased_packages.contains(&"svelte".to_string()),
        "module with live dynamic escape(user) must NOT erase svelte package"
    );
}

#[test]
fn ssr_minified_bundle_fingerprinting_sequence_fusion_and_runtime_erasure() {
    // Realistic Vite/Rollup/esbuild minified Svelte 5 SSR bundle with ZERO source maps.
    let src = r#"
const R1=/[&"<]/g,R2=/[&<]/g;
function xe(e,t=!1){const r=String(e??"");const n=t?R1:R2;n.lastIndex=0;let s="",a=0;while(n.test(r)){const o=n.lastIndex-1,c=r[o];s+=r.substring(a,o)+(c==="&"?"&amp;":c==='"'?"&quot;":"&lt;"),a=o+1}return s+r.substring(a)}
function ae(e,t,r=!1){if(t==null||!t&&r)return"";const n=r?"":'="'+xe(t,!0)+'"';return" "+e+n}
function se(e){return typeof e=="string"?e:e==null?"":e+""}
function tv(e){var t,n,r="";if(typeof e=="string"||typeof e=="number")r+=e;else if(typeof e=="object")if(Array.isArray(e)){for(t=0;t<e.length;t++)e[t]&&(n=tv(e[t]))&&(r&&(r+=" "),r+=n)}else for(n in e)e[n]&&(r&&(r+=" "),r+=n);return r}
function cx(){for(var e,t,n=0,r="",o=arguments.length;n<o;n++)(e=arguments[n])&&(t=tv(e))&&(r&&(r+=" "),r+=t);return r}
export function Page(t){t.out+="<!--[-->",t.out+=`<div${ae("class",cx("btn",{on:!0,off:!1}),!1)}>${xe("1 < 2 & 3")}`,t.out+=se(99),t.out+="</div><!--]-->"}
"#;

    let res = compile_svelte(src, true);
    assert!(
        res.code
            .contains("<!--[--><div class=\"btn on\">1 &lt; 2 &amp; 399</div><!--]-->")
            || res.code.contains(
                r#"<!--[--><div class=\"btn on\">1 &lt; 2 &amp; 399</div><!--]-->"#
            ),
        "minified sequence SSR writes should fold & coalesce into one literal:\n{}",
        res.code
    );
    assert!(
        res.stats.erased_packages.contains(&"svelte".to_string()),
        "all bundled svelte server helpers should be erased: {:?}",
        res.stats
    );
    assert!(
        !res.code.contains("&quot;"),
        "dead minified escape helper should be completely erased from output:\n{}",
        res.code
    );
}

#[test]
fn ssr_sourcemap_v3_provenance_detects_mangled_svelte_helper() {
    // Line 0: mangled helper mapped via SourceMap V3 to `node_modules/svelte/src/internal/server/index.js` ("escape")
    // Line 1: user SSR component calling `z("a & <b")`
    let src = "function z(v){return String(v)}\nexport function View($$payload){$$payload.out+=\"<p>\";$$payload.out+=z(\"a & <b\");$$payload.out+=\"</p>\";}\n";

    let mut builder = SourceMapBuilder::default();
    let svelte_src_id = builder.add_source_and_content(
        "node_modules/svelte/src/internal/server/index.js",
        "export function escape(v) { return String(v); }",
    );
    let user_src_id = builder.add_source_and_content("src/View.svelte", "<div></div>");
    let escape_name_id = builder.add_name("escape");
    // Map `function z` (line 0, col 0 & col 9) to svelte with original name "escape"
    builder.add_token(0, 0, 0, 0, Some(svelte_src_id), Some(escape_name_id));
    builder.add_token(0, 9, 0, 9, Some(svelte_src_id), Some(escape_name_id));
    builder.add_token(1, 0, 0, 0, Some(user_src_id), None);
    let map_json = builder.into_sourcemap().to_json_string();

    let res = compile_svelte_with_map(src, &map_json, false);
    assert!(
        res.code
            .contains(r#"$$payload.out += "<p>a &amp; &lt;b</p>";"#),
        "SourceMap V3 provenance should identify mangled `z` as `escape` and fuse payload:\n{}",
        res.code
    );
    assert!(
        res.stats.erased_packages.contains(&"svelte".to_string()),
        "provenance-detected svelte helper should be erased"
    );
}

#[test]
fn ssr_head_block_fuses_consecutive_writes() {
    let src = r#"
import * as $ from "svelte/internal/server";

export function Layout($$payload) {
  $.head($$payload, ($$payload) => {
    $$payload.out += "<title>";
    $$payload.out += $.escape("My App & Docs");
    $$payload.out += "</title>";
    $$payload.out += `<meta${$.attr("name", "description", false)}${$.attr("content", "Fast AOT", false)}>`;
  });
}
"#;

    let res = compile_svelte(src, false);
    assert!(
        res.code.contains(
            r#"$$payload.out += "<title>My App &amp; Docs</title><meta name=\"description\" content=\"Fast AOT\">";"#
        ),
        "consecutive writes inside $.head callback should coalesce:\n{}",
        res.code
    );
}

#[test]
fn client_deduplicates_identical_hoisted_templates_preserving_flags_and_markers() {
    let src = r#"
import * as $ from "svelte/internal/client";

var root_a = $.from_html(`<div class="card"><h1> </h1></div>`);
var root_b = $.from_html(`<div class="card"><h1> </h1></div>`);
var root_c = $.from_html(`<div class="card"><h1> </h1></div>`);
var frag_a = $.from_html(`<!><p> </p>`, 1);
var frag_b = $.from_html(`<!><p> </p>`, 1);
var frag_diff_flag = $.from_html(`<!><p> </p>`, 0);
var legacy_a = $.template(`<span> </span>`);
var legacy_b = $.template(`<span> </span>`);

export function mountAll() {
  return [root_a(), root_b(), root_c(), frag_a(), frag_b(), frag_diff_flag(), legacy_a(), legacy_b()];
}
"#;

    let res = compile_svelte(src, false);
    // 3 identical `from_html` calls collapse to 1 shared root!
    assert_eq!(
        res.code.matches(r#"<div class="card"><h1> </h1></div>"#).count(),
        1,
        "3 identical from_html templates should deduplicate to 1:\n{}",
        res.code
    );
    // `<!><p> </p>` with flag 1 deduplicated to 1, while flag 0 kept separate (total 2 occurrences).
    assert_eq!(
        res.code.matches("<!><p> </p>").count(),
        2,
        "flag=1 group deduplicates separately from flag=0, preserving <!> marker:\n{}",
        res.code
    );
    // Legacy `$.template` deduplicates to 1.
    assert_eq!(
        res.code.matches("<span> </span>").count(),
        1,
        "2 identical $.template roots should deduplicate to 1:\n{}",
        res.code
    );
}

#[test]
fn client_template_dedup_safe_inside_minified_multi_var_declaration() {
    // Minified bundle where `from_html` helper and template roots share a single `var` statement!
    let src = r#"
var fh = (c, f) => { var n; var hs = !c.startsWith("<!>"); return () => { if (!n) { n = document.createElement("template"); n.innerHTML = hs ? c : c.slice(3); } return n.cloneNode(true); }; },
    r1 = fh("<div> </div>"),
    r2 = fh("<div> </div>");
export const roots = [r1, r2];
"#;

    let res = compile_svelte(src, false);
    // Must not hoist before `fh` is initialized!
    let fh_pos = res.code.find("var fh =").expect("fh decl");
    let tpl_pos = res.code.find("__ak_sv_tpl_0 = fh(").expect("inline dedup decl");
    assert!(
        tpl_pos > fh_pos,
        "deduped template var must be declared AFTER `fh` inside multi-var:\n{}",
        res.code
    );
    assert_eq!(
        res.code.matches("<div> </div>").count(),
        1,
        "duplicate template literal should appear once:\n{}",
        res.code
    );
}

#[test]
fn client_lowers_constant_template_effect_and_chained_constant_derived() {
    let src = r#"
import * as $ from "svelte/internal/client";

export function StaticBanner($$anchor) {
  const base = $.derived(() => 21 * 2);
  const label = $.derived(() => "Score: " + $.get(base));
  var div = document.createElement("div");
  var text = document.createTextNode("");
  var svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");

  $.template_effect(() => {
    $.set_text(text, $.get(label));
    $.set_attribute(div, "data-score", $.get(base));
    $.set_attribute(div, "data-obsolete", null);
    $.set_class(div, 1, $.clsx("banner", { ready: true, hidden: false }));
    $.set_class(svg, 0, "icon");
  });

  $.template_effect(() => $.set_text(text, "Direct One-Shot"));
  return div;
}
"#;

    let res = compile_svelte(src, false);
    assert!(
        !res.code.contains("$.template_effect"),
        "zero-signal constant template_effects must be eliminated:\n{}",
        res.code
    );
    assert!(
        !res.code.contains("$.derived") && !res.code.contains("$.get"),
        "chained constant deriveds must be folded away:\n{}",
        res.code
    );
    assert!(
        res.code.contains(r#"text.nodeValue = "Score: 42""#),
        "expected lowered set_text with chained derived value:\n{}",
        res.code
    );
    assert!(
        res.code.contains(r#"div.setAttribute("data-score", "42")"#),
        "expected lowered set_attribute for data-* attr:\n{}",
        res.code
    );
    assert!(
        res.code.contains(r#"div.removeAttribute("data-obsolete")"#),
        "expected lowered removeAttribute for null attr:\n{}",
        res.code
    );
    assert!(
        res.code.contains(r#"div.className = "banner ready""#),
        "expected lowered HTML set_class:\n{}",
        res.code
    );
    assert!(
        res.code.contains(r#"svg.setAttribute("class", "icon")"#),
        "expected lowered SVG set_class:\n{}",
        res.code
    );
    assert!(
        res.code.contains(r#"text.nodeValue = "Direct One-Shot""#),
        "expected lowered expression-body template_effect:\n{}",
        res.code
    );
    assert!(
        !res.code.contains("svelte/internal/client"),
        "unused client import should be pruned when all calls compiled:\n{}",
        res.code
    );
}

#[test]
fn soundness_never_eliminates_reactive_prop_mutable_or_escaping_constructs() {
    let src = r#"
import * as $ from "svelte/internal/client";

const OUTER_CONST = "Outer";
let externalMutable = "Initial";

export const exportedDerived = $.derived(() => 100);

export function ReactiveComponent($$anchor, $$props) {
  let count = $.state(0);
  const reactiveDerived = $.derived(() => $.get(count) * 2);
  const propDerived = $.derived(() => $$props.label);
  const writableDerived = $.derived(() => 10);
  $.set(writableDerived, 20);
  const escapingDerived = $.derived(() => 99);

  var t1 = document.createTextNode("");
  var t2 = document.createTextNode("");
  var t3 = document.createTextNode("");
  var t4 = document.createTextNode("");
  var t5 = document.createTextNode("");
  var inp = document.createElement("input");

  // 1. Reads signal via $.get -> MUST NOT lower
  $.template_effect(() => {
    $.set_text(t1, $.get(count));
  });

  // 2. Reads prop getter $$props.title -> MUST NOT lower
  $.template_effect(() => {
    $.set_text(t2, $$props.title);
  });

  // 3. Reads external mutable `let` -> MUST NOT lower
  $.template_effect(() => {
    $.set_text(t3, externalMutable);
  });

  // 4. Two-arg dependency array template_effect -> MUST NOT lower
  $.template_effect(($0) => {
    $.set_text(t4, $0);
  }, [() => $.get(reactiveDerived)]);

  // 5. Shadowed outer const by function parameter -> MUST NOT lower
  function inner(OUTER_CONST) {
    $.template_effect(() => {
      $.set_text(t5, OUTER_CONST);
    });
  }

  // 6. Non-string DOM property attribute (`disabled` boolean) -> MUST NOT lower to setAttribute
  $.template_effect(() => {
    $.set_attribute(inp, "disabled", true);
  });

  // 7. Reads writable/mutated derived -> MUST NOT fold
  $.template_effect(() => {
    $.set_text(t1, $.get(writableDerived));
  });

  return { inner, escapingDerived, propDerived };
}
"#;

    let res = compile_svelte(src, false);

    // Every single one of those 7 template_effects MUST remain intact!
    assert_eq!(
        res.code.matches("$.template_effect(").count(),
        7,
        "NONE of the reactive/prop/mutable/shadowed/setter template_effects may be eliminated:\n{}",
        res.code
    );
    // Every single one of those 5 deriveds MUST remain intact!
    assert_eq!(
        res.code.matches("$.derived(").count(),
        5,
        "NONE of the exported/reactive/prop/writable/escaping deriveds may be folded:\n{}",
        res.code
    );
    // Structured Diagnostic::fallback MUST be emitted for every bailout!
    let fallback_codes: Vec<&str> = res
        .diagnostics
        .iter()
        .filter(|d| d.kind == DiagnosticKind::Fallback)
        .map(|d| d.code.as_str())
        .collect();
    assert!(
        fallback_codes.contains(&"svelte.template_effect.fallback"),
        "expected svelte.template_effect.fallback diagnostics: {:?}",
        res.diagnostics
    );
    assert!(
        fallback_codes.contains(&"svelte.derived.fallback"),
        "expected svelte.derived.fallback diagnostics: {:?}",
        res.diagnostics
    );
    assert!(
        !res.stats.erased_packages.contains(&"svelte".to_string()),
        "bundle with reactive fallbacks must NEVER erase svelte"
    );
}

#[test]
fn client_minified_bundle_fingerprinting_lowers_constant_effect_and_derived() {
    // Realistic minified client bundle with ZERO source maps and mangled 2-letter helpers.
    let src = r#"
function fh(c, f) { var n; var hs = !c.startsWith("<!>"); return () => { if (!n) { n = document.createElement("template"); n.innerHTML = hs ? c : c.slice(3); } return n.cloneNode(true); }; }
function st(e, t) { var r = t == null ? "" : typeof t == "object" ? t + "" : t; r !== (e.__t ??= e.nodeValue) && (e.__t = r, e.nodeValue = r + ""); }
function sa(e, t, r) { var n = e.__attributes ??= {}; if (n[t] === (n[t] = r)) return; r == null ? e.removeAttribute(t) : e.setAttribute(t, r); }
function te(fn) { return render_effect(fn, deps); }
function dv(fn) { return { f: 1, deps: null, reactions: null, fn: fn }; }
function gt(s) { active_reaction && s.reactions; return s.v; }
var root_1 = fh("<div> </div>");
var root_2 = fh("<div> </div>");
export function App(a) {
  const k = dv(() => "Ready");
  var el = root_1();
  var el2 = root_2();
  var t = el.firstChild;
  te(() => { st(t, gt(k)); sa(el, "data-state", "ok"); });
  return [el, el2];
}
"#;

    let res = compile_svelte(src, true);
    assert_eq!(
        res.code.matches("<div> </div>").count(),
        1,
        "minified fingerprinted from_html should deduplicate to 1:\n{}",
        res.code
    );
    assert!(
        res.code.contains(r#".nodeValue="Ready""#)
            || res.code.contains(r#".nodeValue=`Ready`"#)
            || res.code.contains(r#".nodeValue = "Ready""#),
        "minified fingerprinted template_effect + derived should lower to direct nodeValue write:\n{}",
        res.code
    );
    assert!(
        res.code.contains(r#".setAttribute("data-state","ok")"#)
            || res.code.contains(r#".setAttribute(`data-state`,`ok`)"#)
            || res.code.contains(r#".setAttribute("data-state", "ok")"#),
        "minified fingerprinted set_attribute should lower to direct setAttribute:\n{}",
        res.code
    );
}

#[test]
fn ssr_cjs_indirect_calls_and_partial_template_literal_simplification() {
    let src = r#"
var sv = __toESM(require("svelte/internal/server"));

export function Greeting($$payload, user) {
  $$payload.out += `<div${(0, sv.attr)("class", (0, sv.clsx)("greet", { bold: true }), false)}>${(0, sv.escape)("Hi & welcome, ")}${(0, sv.escape)(user)}</div>`;
}
"#;

    let res = compile_svelte(src, false);
    assert!(
        res.code
            .contains(r#"`<div class="greet bold">Hi &amp; welcome, ${(0, sv.escape)(user)}</div>`"#),
        "CJS indirect static helpers should fold directly into template quasis:\n{}",
        res.code
    );
}

#[test]
fn client_folds_static_clsx_inside_reactive_template_effect_without_lowering_effect() {
    let src = r#"
import * as $ from "svelte/internal/client";

export function Counter($$anchor) {
  let count = $.state(0);
  var btn = document.createElement("button");
  var txt = document.createTextNode("");
  $.template_effect(() => {
    $.set_text(txt, $.get(count));
    $.set_class(btn, 1, $.clsx("btn", ["primary", { active: true, off: false }]));
  });
  return btn;
}
"#;

    let res = compile_svelte(src, false);
    // Effect reads `$.get(count)`, so it MUST NOT be eliminated!
    assert!(
        res.code.contains("$.template_effect("),
        "reactive template_effect must remain intact:\n{}",
        res.code
    );
    // Yet the inner pure constant `$.clsx(...)` MUST fold cleanly!
    assert!(
        res.code.contains(r#"$.set_class(btn, 1, "btn primary active")"#),
        "static $.clsx inside reactive template_effect should fold:\n{}",
        res.code
    );
    assert!(
        !res.code.contains("$.clsx("),
        "folded $.clsx call should be gone:\n{}",
        res.code
    );
}

#[test]
fn non_svelte_bundle_is_untouched_noop() {
    let src = r#"
export function add(a, b) {
  return a + b;
}
"#;
    let res = compile_svelte(src, false);
    assert_eq!(res.stats.adapter_sites, 0);
    assert!(res.diagnostics.is_empty());
    assert!(res.stats.erased_packages.is_empty());
}

#[test]
fn non_svelte_react_tailwind_clsx_escape_html_until_found_zero_false_positives() {
    // Regression: real-world React + Tailwind (`react-email`) & server (`opencode`) bundles
    // contain `hidden="until-found"`, `<!>`, `.__t`, `escape-html` (with `&gt;`/`&#39;`),
    // `clsx`, `stringify`, and `{ get, set }` — NONE of these are Svelte!
    let src = r#"
const HIDDEN_ATTR = "until-found";
const EMPTY_COMMENT = "<!>";
function escapeHtml(str) {
  return String(str)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}
function toVal(mix) {
  var k, y, str = "";
  if (typeof mix === "string" || typeof mix === "number") {
    str += mix;
  } else if (typeof mix === "object") {
    if (Array.isArray(mix)) {
      for (k = 0; k < mix.length; k++) { if (mix[k] && (y = toVal(mix[k]))) { str && (str += " "); str += y; } }
    } else {
      for (y in mix) { if (mix[y]) { str && (str += " "); str += y; } }
    }
  }
  return str;
}
function clsx() {
  var i = 0, tmp, x, str = "";
  while (i < arguments.length) {
    if ((tmp = arguments[i++]) && (x = toVal(tmp))) { str && (str += " "); str += x; }
  }
  return str;
}
function stringify(v) { return typeof v === "string" ? v : v == null ? "" : String(v); }
const store = { get: (x) => x.__t, set: (x, v) => { x.__t = v; } };
export function renderEmail(props) {
  return `<div hidden="${HIDDEN_ATTR}" class="${clsx("p-4", props.cls)}">${escapeHtml("<a>'b'</a>")}${EMPTY_COMMENT}${stringify(props.name)}</div>`;
}
export { store };
"#;
    let res = compile_svelte(src, false);
    assert_eq!(
        res.stats.adapter_sites, 0,
        "svelte adapter must NEVER rewrite non-Svelte React/Tailwind helpers:\n{}",
        res.code
    );
    let svelte_diags: Vec<_> = res
        .diagnostics
        .iter()
        .filter(|d| d.source == "svelte")
        .collect();
    assert!(
        svelte_diags.is_empty(),
        "svelte adapter must emit ZERO diagnostics on non-Svelte bundles: {:?}",
        svelte_diags
    );
    assert!(
        res.code.contains("escapeHtml(") && res.code.contains("clsx("),
        "non-Svelte escapeHtml/clsx calls must remain intact:\n{}",
        res.code
    );
}
