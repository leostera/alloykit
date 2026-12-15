//! Comprehensive unit, integration, soundness, and Node.js runtime execution oracle tests
//! for `alloyc-adapter-react`.

use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind, ProvenanceIndex};
use alloyc_adapter_react::ir::{
    escape_html, format_static_attr, format_static_style_number, hyphenate_style_name,
    is_unitless_css_prop, is_void_element, map_react_prop_to_html, AttrKind, PropHtmlMapping,
    ReactVersion, StaticAttrVal,
};
use alloyc_adapter_react::ReactAdapter;
use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY};
use alloyc_mir::apply_text_edits;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_sourcemap::SourceMapBuilder;
use oxc_span::SourceType;
use std::process::Command;

fn transform_only(
    source: &str,
    provenance: Option<&ProvenanceIndex>,
) -> (String, alloyc_adapter::AdapterResult) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "input parse errors: {:?}\n{source}",
        parsed.diagnostics
    );
    let ctx = AdapterContext {
        source,
        program: &parsed.program,
        provenance,
        target: &CLOUDFLARE_WORKERD_V8,
    };
    let res = ReactAdapter.transform(&ctx);
    let out = apply_text_edits(source, &res.edits);
    let alloc_out = Allocator::default();
    let parsed_out = Parser::new(&alloc_out, &out, SourceType::mjs()).parse();
    assert!(
        parsed_out.diagnostics.is_empty(),
        "output JS syntax error: {:?}\n--- OUTPUT ---\n{out}",
        parsed_out.diagnostics
    );
    (out, res)
}

fn run_pipeline(source: &str, minify: bool) -> alloyc_opt::CompileResult {
    let react = ReactAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&react];
    compile_bundle(
        source,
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

fn eval_node_esm(js_module_code: &str, harness_tail: &str) -> String {
    let full = format!("{js_module_code}\n{harness_tail}");
    let out = Command::new("node")
        .args(["--input-type=module", "-e", &full])
        .output()
        .expect("spawn node for JS execution oracle");
    assert!(
        out.status.success(),
        "node execution failed:\nSTDOUT:\n{}\nSTDERR:\n{}\n--- CODE ---\n{full}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8 stdout")
}

// ---------------------------------------------------------------------------
// 1. Unit tests for HTML / CSS Parity Tables
// ---------------------------------------------------------------------------

#[test]
fn html_escape_and_void_elements_match_react_parity() {
    assert_eq!(escape_html("plain text 123"), "plain text 123");
    assert_eq!(
        escape_html(r#"<script>alert("x&'y")</script>"#),
        "&lt;script&gt;alert(&quot;x&amp;&#x27;y&quot;)&lt;/script&gt;"
    );

    for tag in [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "keygen", "link", "menuitem",
        "meta", "param", "source", "track", "wbr",
    ] {
        assert!(is_void_element(tag), "{tag} should be void");
    }
    for tag in ["div", "span", "p", "script", "style", "textarea", "svg"] {
        assert!(!is_void_element(tag), "{tag} should not be void");
    }
}

#[test]
fn css_style_name_and_number_rules_match_react_parity() {
    assert_eq!(hyphenate_style_name("backgroundColor"), "background-color");
    assert_eq!(hyphenate_style_name("fontSize"), "font-size");
    assert_eq!(hyphenate_style_name("msTransform"), "-ms-transform");
    assert_eq!(hyphenate_style_name("WebkitFlex"), "-webkit-flex");
    assert_eq!(hyphenate_style_name("--brand-accent"), "--brand-accent");

    assert!(is_unitless_css_prop("opacity"));
    assert!(is_unitless_css_prop("zIndex"));
    assert!(is_unitless_css_prop("fontWeight"));
    assert!(is_unitless_css_prop("WebkitLineClamp"));
    assert!(is_unitless_css_prop("scale"));
    assert!(!is_unitless_css_prop("width"));
    assert!(!is_unitless_css_prop("paddingTop"));

    assert_eq!(
        format_static_style_number("width", 100.0).as_deref(),
        Some("100px")
    );
    assert_eq!(
        format_static_style_number("margin", 0.0).as_deref(),
        Some("0")
    );
    assert_eq!(
        format_static_style_number("opacity", 0.5).as_deref(),
        Some("0.5")
    );
    assert_eq!(
        format_static_style_number("zIndex", 10.0).as_deref(),
        Some("10")
    );
    assert_eq!(
        format_static_style_number("--cols", 3.0).as_deref(),
        Some("3")
    );
}

#[test]
fn prop_to_html_attr_mapping_and_formatting_match_react_parity() {
    assert_eq!(
        map_react_prop_to_html("div", "className"),
        PropHtmlMapping::Mapped {
            html_name: "class".to_string(),
            kind: AttrKind::String,
        }
    );
    assert_eq!(
        map_react_prop_to_html("label", "htmlFor"),
        PropHtmlMapping::Mapped {
            html_name: "for".to_string(),
            kind: AttrKind::String,
        }
    );
    assert_eq!(
        map_react_prop_to_html("svg", "viewBox"),
        PropHtmlMapping::Mapped {
            html_name: "viewBox".to_string(),
            kind: AttrKind::String,
        }
    );
    assert_eq!(
        map_react_prop_to_html("button", "onClick"),
        PropHtmlMapping::Ignored
    );
    assert_eq!(
        map_react_prop_to_html("input", "defaultValue"),
        PropHtmlMapping::Mapped {
            html_name: "value".to_string(),
            kind: AttrKind::BooleanishString,
        }
    );
    assert!(matches!(
        map_react_prop_to_html("textarea", "value"),
        PropHtmlMapping::Unsupported { .. }
    ));

    assert_eq!(
        format_static_attr("disabled", AttrKind::Boolean, &StaticAttrVal::Bool(true)),
        " disabled=\"\""
    );
    assert_eq!(
        format_static_attr("disabled", AttrKind::Boolean, &StaticAttrVal::Bool(false)),
        ""
    );
    assert_eq!(
        format_static_attr(
            "aria-hidden",
            AttrKind::BooleanishString,
            &StaticAttrVal::Bool(true)
        ),
        " aria-hidden=\"true\""
    );
    assert_eq!(
        format_static_attr(
            "download",
            AttrKind::OverloadedBoolean,
            &StaticAttrVal::Str("a.pdf".to_string())
        ),
        " download=\"a.pdf\""
    );
    assert_eq!(
        format_static_attr("id", AttrKind::String, &StaticAttrVal::Bool(true)),
        ""
    );
}

// ---------------------------------------------------------------------------
// 2. Detection & Provenance (React 18 vs 19, Bundled/Minified, SourceMap V3)
// ---------------------------------------------------------------------------

#[test]
fn detects_react_18_and_react_19_bundled_and_provenance() {
    let r18_src = r#"
var E = Symbol.for("react.element");
function j(t, c, k) {
  return { $$typeof: E, type: t, key: k !== void 0 ? "" + k : null, ref: null, props: c, _owner: null };
}
export function Card(p) {
  return j("div", { className: p.cls, children: j("span", { children: "static" }) });
}
"#;
    let alloc18 = Allocator::default();
    let parsed18 = Parser::new(&alloc18, r18_src, SourceType::mjs()).parse();
    let ctx18 = AdapterContext {
        source: r18_src,
        program: &parsed18.program,
        provenance: None,
        target: &CLOUDFLARE_WORKERD_V8,
    };
    let info18 = alloyc_adapter_react::analyze::detect_react_module(&ctx18);
    assert_eq!(info18.version, ReactVersion::React18);
    assert!(info18.bindings.contains_key("j"));

    let r19_src = r#"
var T = Symbol.for("react.transitional.element");
function q(t, c, k) {
  return { $$typeof: T, type: t, key: k !== void 0 ? "" + k : null, ref: null, props: c };
}
export function Card(p) {
  return q("div", { className: p.cls, children: "hi" });
}
"#;
    let alloc19 = Allocator::default();
    let parsed19 = Parser::new(&alloc19, r19_src, SourceType::mjs()).parse();
    let ctx19 = AdapterContext {
        source: r19_src,
        program: &parsed19.program,
        provenance: None,
        target: &CLOUDFLARE_WORKERD_V8,
    };
    let info19 = alloyc_adapter_react::analyze::detect_react_module(&ctx19);
    assert_eq!(info19.version, ReactVersion::React19);
    assert!(info19.bindings.contains_key("q"));

    // SourceMap V3 provenance detection for a renamed function without React string markers
    let prov_code = "function x1(a,b){return{a,b}}\nfunction x2(el){return ''}\nexport function App(){return x2(x1('div',{children:'ok'}));}\n";
    let mut builder = SourceMapBuilder::default();
    builder.set_file("bundle.mjs");
    let react_sid = builder.add_source_and_content(
        "node_modules/react/cjs/react-jsx-runtime.production.js",
        "",
    );
    let dom_sid = builder.add_source_and_content(
        "node_modules/react-dom/cjs/react-dom-server.browser.production.js",
        "",
    );
    let user_sid = builder.add_source_and_content("src/app.tsx", "");
    let jsx_nid = builder.add_name("jsx");
    let rts_nid = builder.add_name("renderToString");
    builder.add_token(0, 0, 0, 0, Some(react_sid), None);
    builder.add_token(0, 9, 0, 9, Some(react_sid), Some(jsx_nid));
    builder.add_token(1, 0, 0, 0, Some(dom_sid), None);
    builder.add_token(1, 9, 0, 9, Some(dom_sid), Some(rts_nid));
    builder.add_token(2, 0, 0, 0, Some(user_sid), None);
    let map_json = builder.into_sourcemap().to_json_string();
    let prov = ProvenanceIndex::from_json_str(prov_code, &map_json).expect("provenance");

    let (out, res) = transform_only(prov_code, Some(&prov));
    assert_eq!(res.compiled_sites, 1);
    assert!(out.contains("\"<div>ok</div>\""), "expected AOT SSR output:\n{out}");
    assert!(res.erased_packages.contains("react-dom"));
}

// ---------------------------------------------------------------------------
// 3. Static JSX VNode & Constant Props Hoisting (Runtime Oracle)
// ---------------------------------------------------------------------------

#[test]
fn hoists_static_vnodes_and_style_props_with_reference_equality() {
    let src = r#"
var E = Symbol.for("react.transitional.element");
function jsx(type, props, key) {
  return { $$typeof: E, type, key: key !== void 0 ? "" + key : null, ref: null, props };
}
var jsxs = jsx;

export function StaticBanner() {
  return jsxs("header", {
    className: "banner",
    children: [
      jsx("h1", { children: "AlloyKit" }),
      jsx("p", { children: "Zero overhead" }),
    ],
  });
}

export function DynamicCard(title) {
  return jsxs("section", {
    style: { display: "flex", gap: 8 },
    children: [
      jsx("span", { className: "icon", children: "*" }),
      jsx("h2", { style: { display: "flex", gap: 8 }, children: title }),
    ],
  });
}
"#;
    let (out, res) = transform_only(src, None);
    assert!(res.compiled_sites >= 4, "sites: {}", res.compiled_sites);
    assert!(out.contains("/* @__PURE__ */"), "expected @__PURE__ annotations:\n{out}");
    // Static style objects deduplicated into one module const
    assert_eq!(
        out.matches("{ display: \"flex\", gap: 8 }").count(),
        1,
        "identical static style objects should deduplicate:\n{out}"
    );

    let result = eval_node_esm(
        &out,
        r#"
const b1 = StaticBanner();
const b2 = StaticBanner();
if (b1 !== b2) throw new Error("StaticBanner should return identical hoisted VNode reference");
if (b1.$$typeof !== Symbol.for("react.transitional.element")) throw new Error("wrong $$typeof");
if (b1.type !== "header" || b1.props.children[0].props.children !== "AlloyKit") throw new Error("wrong tree");

const c1 = DynamicCard("One");
const c2 = DynamicCard("Two");
if (c1 === c2) throw new Error("DynamicCard must allocate fresh outer VNode");
if (c1.props.style !== c2.props.style) throw new Error("style prop must be hoisted & shared");
if (c1.props.style !== c1.props.children[1].props.style) throw new Error("duplicate style prop should share ref");
if (c1.props.children[0] !== c2.props.children[0]) throw new Error("static child icon VNode must be hoisted");
if (c1.props.children[1].props.children !== "One" || c2.props.children[1].props.children !== "Two") {
  throw new Error("dynamic children mismatch");
}
console.log("OK");
"#,
    );
    assert_eq!(result.trim(), "OK");
}

#[test]
fn does_not_hoist_mutated_ref_or_handler_vnodes() {
    let src = r#"
var E = Symbol.for("react.element");
function jsx(type, props, key) {
  return { $$typeof: E, type, key: key !== void 0 ? "" + key : null, ref: props.ref ?? null, props, _owner: null };
}

export function Mutated() {
  const el = jsx("div", { className: "a" });
  el.props.className = "b";
  return el;
}

export function WithRef(r) {
  return jsx("input", { ref: r, type: "text" });
}

export function WithHandler() {
  return jsx("button", { onClick: () => 42, children: "Click" });
}
"#;
    let (out, res) = transform_only(src, None);
    // Mutated binding emits fallback diagnostic & is NOT hoisted
    assert!(res.diagnostics.iter().any(|d| {
        d.kind == DiagnosticKind::Fallback && d.code == "react.vnode.mutated"
    }));
    // React 18 ref prop emits fallback diagnostic & is NOT fast-path lowered
    assert!(res.diagnostics.iter().any(|d| {
        d.kind == DiagnosticKind::Fallback && d.code == "react.jsx_fastpath.ref_prop"
    }));
    // Mutated() must still return distinct objects per call
    let check = eval_node_esm(
        &out,
        r#"
const m1 = Mutated();
const m2 = Mutated();
if (m1 === m2) throw new Error("mutated VNode must not be hoisted");
if (m1.props.className !== "b") throw new Error("mutation lost");
const h1 = WithHandler();
const h2 = WithHandler();
if (h1 === h2) throw new Error("closure handler VNode must not be hoisted");
console.log("OK");
"#,
    );
    assert_eq!(check.trim(), "OK");
}

// ---------------------------------------------------------------------------
// 4. JSX Runtime Fast-Path Lowering (React 18 vs React 19 + Bundled CJS)
// ---------------------------------------------------------------------------

#[test]
fn jsx_fast_path_respects_react_18_vs_19_shapes_and_key_coercion() {
    let r18_cjs = r#"
function __commonJS(cb) {
  let mod;
  return () => (mod || Object.values(cb)[0]((mod = { exports: {} }).exports), mod.exports);
}
var require_jsx = __commonJS({
  "node_modules/react/cjs/react-jsx-runtime.production.min.js"(exports) {
    var l = Symbol.for("react.element");
    exports.jsx = function(c, a, g) {
      return { $$typeof: l, type: c, key: g !== void 0 ? "" + g : null, ref: null, props: a, _owner: null };
    };
    exports.jsxs = exports.jsx;
  }
});
var import_jsx = require_jsx();

export function Item(id, label) {
  return (0, import_jsx.jsx)("li", { children: label }, id);
}
export function NullKey(label) {
  return (0, import_jsx.jsx)("li", { children: label }, null);
}
export function SpreadFallback(extra) {
  return (0, import_jsx.jsx)("div", { ...extra, id: "x" });
}
export function KeyInProps(label) {
  return (0, import_jsx.jsx)("li", { key: "k", children: label });
}
"#;
    let (out18, res18) = transform_only(r18_cjs, None);
    assert!(res18
        .diagnostics
        .iter()
        .any(|d| d.code == "react.jsx_fastpath.spread_props" && d.kind == DiagnosticKind::Fallback));
    assert!(res18
        .diagnostics
        .iter()
        .any(|d| d.code == "react.jsx_fastpath.key_in_props" && d.kind == DiagnosticKind::Fallback));

    let check18 = eval_node_esm(
        &out18,
        r#"
const a = Item(7, "seven");
if (a.$$typeof !== Symbol.for("react.element")) throw new Error("expected react.element");
if (a.key !== "7") throw new Error("expected stringified key '7', got " + a.key);
if (!("_owner" in a) || a._owner !== null) throw new Error("React 18 must include _owner: null");

const u = Item(undefined, "undef");
if (u.key !== null) throw new Error("undefined key must produce null");

const n = NullKey("nullkey");
if (n.key !== "null") throw new Error("null key must coerce to string 'null', got " + JSON.stringify(n.key));
console.log("OK18");
"#,
    );
    assert_eq!(check18.trim(), "OK18");

    // React 19 allows simple ref identifier inside props without stripping
    let r19_src = r#"
var E = Symbol.for("react.transitional.element");
function jsx(t, p, k) {
  return { $$typeof: E, type: t, key: k !== void 0 ? "" + k : null, ref: p.ref !== void 0 ? p.ref : null, props: p };
}
export function Input(myRef, val) {
  return jsx("input", { ref: myRef, value: val });
}
"#;
    let (out19, _res19) = transform_only(r19_src, None);
    let check19 = eval_node_esm(
        &out19,
        r#"
const r = { current: null };
const el = Input(r, "abc");
if (el.$$typeof !== Symbol.for("react.transitional.element")) throw new Error("expected react.transitional.element");
if ("_owner" in el) throw new Error("React 19 fast-path should not add _owner");
if (el.ref !== r || el.props.ref !== r) throw new Error("React 19 ref mismatch");
const el2 = Input(undefined, "abc");
if (el2.ref !== null) throw new Error("undefined ref must normalize to null");
console.log("OK19");
"#,
    );
    assert_eq!(check19.trim(), "OK19");
}

// ---------------------------------------------------------------------------
// 5. React SSR `renderToString` & `renderToStaticMarkup` AOT Compilation
// ---------------------------------------------------------------------------

#[test]
fn ssr_aot_full_html_parity_and_runtime_oracle() {
    let src = r##"
import { jsx, jsxs, Fragment } from "react/jsx-runtime";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

function Badge({ label, active = false }) {
  return jsx("span", {
    className: active ? "badge on" : "badge off",
    "data-active": active,
    children: label,
  });
}

function Guarded({ show, text }) {
  if (!show) return null;
  return jsx("em", { children: text });
}

export function renderStatic() {
  return renderToString(
    jsxs("div", {
      className: "card",
      style: { backgroundColor: "white", fontSize: 16, opacity: 0.9, margin: 0, msTransform: "scale(1)", "--accent": "#09f" },
      children: [
        jsx("label", { htmlFor: "email", children: "Email" }),
        jsx("input", { id: "email", type: "email", disabled: true, required: false, defaultValue: "a@b.c", defaultChecked: true }),
        jsx("br", {}),
        jsx(Badge, { label: "Pro", active: true }),
        jsx("div", { dangerouslySetInnerHTML: { __html: "<b>raw</b>" } }),
      ],
    })
  );
}

export function renderHydrated(name, count, show, dynStyle, items) {
  return renderToString(
    jsxs("main", {
      "aria-live": "polite",
      style: dynStyle,
      children: [
        jsxs("p", { children: ["Hello ", name, "!"] }),
        jsxs("p", { children: [name, " items: ", count] }),
        jsx("div", { children: count && jsx("span", { children: "nonzero" }) }),
        jsx(Guarded, { show, text: name }),
        jsx("ul", { children: items.map((it) => jsx("li", { key: it.id, children: it.title })) }),
        jsx(Fragment, { children: ["A", "B"] }),
      ],
    })
  );
}

export function renderStaticMarkup(name, items) {
  return renderToStaticMarkup(
    jsxs("p", {
      onClick: () => {},
      children: ["Hello ", name, "!", jsx(Fragment, { children: [" X", "Y"] }), items.map((x) => x)],
    })
  );
}
"##;
    let (out, res) = transform_only(src, None);
    let ssr_count = res
        .diagnostics
        .iter()
        .filter(|d| d.code == "react.ssr.compiled")
        .count();
    assert_eq!(ssr_count, 3, "diagnostics: {:?}\n{out}", res.diagnostics);
    assert!(
        res.erased_packages.contains("react-dom"),
        "expected react-dom erasure when all SSR sites compile"
    );
    assert!(
        !out.contains("react-dom/server"),
        "react-dom/server import should be deleted:\n{out}"
    );
    // Fully static tree must collapse to a single constant HTML string literal!
    assert!(
        out.contains(
            r#""<div class=\"card\" style=\"background-color:white;font-size:16px;opacity:0.9;margin:0;-ms-transform:scale(1);--accent:#09f\"><label for=\"email\">Email</label><input id=\"email\" type=\"email\" disabled=\"\" checked=\"\" value=\"a@b.c\"/><br/><span class=\"badge on\" data-active=\"true\">Pro</span><div><b>raw</b></div></div>""#
        ),
        "expected fully constant-folded static HTML:\n{out}"
    );

    // Provide a minimal stub for the external `react/jsx-runtime` import (only needed for the
    // unexported `Badge`/`Guarded` client-side functions; SSR functions need zero React runtime!).
    let runnable = out.replace(
        "import { jsx, jsxs, Fragment } from \"react/jsx-runtime\";",
        "const jsx = (t, p) => ({ $$typeof: Symbol.for(\"react.transitional.element\"), type: t, key: null, ref: null, props: p });",
    );
    let check = eval_node_esm(
        &runnable,
        r#"
const s = renderStatic();
const expectedStatic = '<div class="card" style="background-color:white;font-size:16px;opacity:0.9;margin:0;-ms-transform:scale(1);--accent:#09f"><label for="email">Email</label><input id="email" type="email" disabled="" checked="" value="a@b.c"/><br/><span class="badge on" data-active="true">Pro</span><div><b>raw</b></div></div>';
if (s !== expectedStatic) throw new Error("static mismatch:\nGOT: " + s + "\nEXP: " + expectedStatic);

const h1 = renderHydrated("<Ada & 'Bob'>", 0, true, { paddingTop: 12, zIndex: 5, color: null }, [{ id: 1, title: "One" }, { id: 2, title: "Two" }]);
const expH1 = '<main aria-live="polite" style="padding-top:12px;z-index:5"><p>Hello <!-- -->&lt;Ada &amp; &#x27;Bob&#x27;&gt;<!-- -->!</p><p>&lt;Ada &amp; &#x27;Bob&#x27;&gt;<!-- --> items: <!-- -->0</p><div>0</div><em>&lt;Ada &amp; &#x27;Bob&#x27;&gt;</em><ul><li>One</li><li>Two</li></ul>A<!-- -->B</main>';
if (h1 !== expH1) throw new Error("h1 mismatch:\nGOT: " + h1 + "\nEXP: " + expH1);

// When `name` is null: ["Hello ", null, "!"] still has `<!-- -->`, while [null, " items: ", 3] has NO leading `<!-- -->`!
const h2 = renderHydrated(null, 3, false, null, []);
const expH2 = '<main aria-live="polite"><p>Hello <!-- -->!</p><p> items: <!-- -->3</p><div><span>nonzero</span></div><ul></ul>A<!-- -->B</main>';
if (h2 !== expH2) throw new Error("h2 mismatch:\nGOT: " + h2 + "\nEXP: " + expH2);

// renderToStaticMarkup has ZERO `<!-- -->` separators and strips event handlers!
const m = renderStaticMarkup("World", ["!", "?"]);
const expM = '<p>Hello World! XY!?</p>';
if (m !== expM) throw new Error("staticMarkup mismatch:\nGOT: " + m + "\nEXP: " + expM);

console.log("SSR_OK");
"#,
    );
    assert_eq!(check.trim(), "SSR_OK");
}

#[test]
fn ssr_erases_bundled_react_dom_server_in_full_compile_bundle_pipeline() {
    let bundled = r#"
function __commonJS(cb) {
  let m;
  return () => (m || cb((m = { exports: {} }).exports), m.exports);
}
var require_react_dom_server = __commonJS({
  "node_modules/react-dom/cjs/react-dom-server.browser.production.js"(exports) {
    function renderToString(el) { return "<!-- -->" + String(el); }
    function renderToStaticMarkup(el) { return String(el); }
    exports.renderToString = renderToString;
    exports.renderToStaticMarkup = renderToStaticMarkup;
  }
});
var ReactDOMServer = require_react_dom_server();
var E = Symbol.for("react.transitional.element");
function jsx(t, p, k) { return { $$typeof: E, type: t, key: k ?? null, ref: null, props: p }; }

export function renderPage(title) {
  return ReactDOMServer.renderToString(
    jsx("html", { children: jsx("body", { children: jsx("h1", { children: title }) }) })
  );
}
"#;
    let res = run_pipeline(bundled, true);
    assert!(
        res.stats.erased_packages.iter().any(|p| p == "react-dom"),
        "expected react-dom in erased_packages: {:?}",
        res.stats.erased_packages
    );
    assert!(
        !res.code.contains("react-dom-server.browser.production.js"),
        "dead react-dom/server bundle should be erased:\n{}",
        res.code
    );
    let check = eval_node_esm(
        &res.code,
        r#"
if (renderPage("Hi <3>") !== "<html><body><h1>Hi &lt;3&gt;</h1></body></html>") {
  throw new Error("wrong output: " + renderPage("Hi <3>"));
}
console.log("PIPELINE_OK");
"#,
    );
    assert_eq!(check.trim(), "PIPELINE_OK");
}

// ---------------------------------------------------------------------------
// 6. Soundness Fallbacks, Shadowing, and Prefix Hygiene
// ---------------------------------------------------------------------------

#[test]
fn ssr_bails_out_soundly_on_hooks_error_boundaries_suspense_context_recursion_and_spread() {
    let src = r#"
import React, { useState, Suspense, createContext } from "react";
import { jsx } from "react/jsx-runtime";
import { renderToString } from "react-dom/server";

const ThemeCtx = createContext("light");

function Stateful() {
  const [n] = useState(0);
  return jsx("div", { children: n });
}

class ErrorBoundary extends React.Component {
  componentDidCatch() {}
  render() { return jsx("div", { children: "err" }); }
}

function Rec(p) {
  return jsx(Rec, { depth: p.depth });
}

export const a = renderToString(jsx(Stateful, {}));
export const b = renderToString(jsx(ErrorBoundary, {}));
export const c = renderToString(jsx(Suspense, { children: "x" }));
export const d = renderToString(jsx(ThemeCtx.Provider, { value: "dark", children: "x" }));
export const e = renderToString(jsx(Rec, { depth: 1 }));
export const f = renderToString(jsx("div", { ...globalThis.extra }));
export const g = renderToString(jsx(globalThis.DynTag, {}));
"#;
    let (_out, res) = transform_only(src, None);
    let fallback_codes: Vec<&str> = res
        .diagnostics
        .iter()
        .filter(|d| d.kind == DiagnosticKind::Fallback)
        .map(|d| d.code.as_str())
        .collect();

    assert!(fallback_codes.contains(&"react.ssr.hooks_unsupported"), "{fallback_codes:?}");
    assert!(fallback_codes.contains(&"react.ssr.error_boundary"), "{fallback_codes:?}");
    assert!(fallback_codes.contains(&"react.ssr.unsupported_component"), "{fallback_codes:?}");
    assert!(fallback_codes.contains(&"react.ssr.context_unsupported"), "{fallback_codes:?}");
    assert!(fallback_codes.contains(&"react.ssr.recursive_component"), "{fallback_codes:?}");
    assert!(fallback_codes.contains(&"react.ssr.spread_props"), "{fallback_codes:?}");
    assert!(fallback_codes.contains(&"react.ssr.dynamic_tag"), "{fallback_codes:?}");
    assert!(
        !res.erased_packages.contains("react-dom"),
        "must NOT erase react-dom when SSR sites fall back"
    );
}

#[test]
fn respects_shadowed_react_bindings_and_collision_free_prefix() {
    let src = r#"
import { jsx } from "react/jsx-runtime";
import { renderToString } from "react-dom/server";

const __ak_rx_el = "user-reserved";

export function Shadowed(jsx, renderToString) {
  return renderToString(jsx("div", { children: __ak_rx_el }));
}

export function Real() {
  return renderToString(jsx("p", { children: "ok" }));
}
"#;
    let (out, res) = transform_only(src, None);
    assert_eq!(res.compiled_sites, 1);
    // Shadowed function MUST remain untouched!
    assert!(
        out.contains("return renderToString(jsx(\"div\", { children: __ak_rx_el }));"),
        "shadowed bindings must remain untouched:\n{out}"
    );
    // Real() compiled to constant HTML!
    assert!(out.contains("return \"<p>ok</p>\";"), "Real() should compile:\n{out}");
    // Because Shadowed shadowed `renderToString` and Real compiled, `react-dom/server` has 0 unshadowed uses!
    assert!(res.erased_packages.contains("react-dom"));
}

#[test]
fn does_not_erase_react_dom_when_client_import_coexists() {
    let src = r#"
import { jsx } from "react/jsx-runtime";
import { createRoot } from "react-dom/client";
import { renderToString } from "react-dom/server";

export const html = renderToString(jsx("div", { children: "hello" }));
export const mount = (el) => createRoot(el);
"#;
    let (_out, res) = transform_only(src, None);
    assert_eq!(res.compiled_sites, 1);
    assert!(
        !res.erased_packages.contains("react-dom"),
        "must NOT erase react-dom package when react-dom/client is also used"
    );
}

#[test]
fn create_element_hoisting_and_ssr_multi_children_work_end_to_end() {
    let src = r#"
import React, { createElement, Fragment } from "react";
import { renderToString } from "react-dom/server";

export function StaticIcon() {
  return createElement("svg", { viewBox: "0 0 24 24" }, createElement("path", { d: "M0 0" }));
}

export function renderCreateEl(name) {
  return renderToString(
    createElement(
      "div",
      { className: "box" },
      "Hi ",
      name,
      React.createElement(Fragment, null, "!", "?")
    )
  );
}
"#;
    let (out, res) = transform_only(src, None);
    assert!(res.diagnostics.iter().any(|d| d.code == "react.vnode.hoisted"));
    assert!(res.diagnostics.iter().any(|d| d.code == "react.ssr.compiled"));
    assert!(res.erased_packages.contains("react-dom"));

    let runnable = out.replace(
        "import React, { createElement, Fragment } from \"react\";",
        "const Fragment = Symbol.for(\"react.fragment\"); const createElement = (type, props, ...children) => ({ type, props, children }); const React = { createElement, Fragment };",
    );
    let check = eval_node_esm(
        &runnable,
        r#"
if (StaticIcon() !== StaticIcon()) throw new Error("createElement static VNode should be hoisted");
const html = renderCreateEl("Ada");
if (html !== '<div class="box">Hi <!-- -->Ada<!-- -->!<!-- -->?</div>') {
  throw new Error("unexpected createElement SSR: " + html);
}
console.log("CE_OK");
"#,
    );
    assert_eq!(check.trim(), "CE_OK");
}

#[test]
fn jsx_dev_calls_are_skipped_without_hoisting_or_lowering() {
    let src = r#"
import { jsxDEV } from "react/jsx-dev-runtime";

export function DevComp() {
  return jsxDEV("div", { children: "dev" }, void 0, false, { fileName: "a.tsx", lineNumber: 1 }, this);
}
"#;
    let (out, res) = transform_only(src, None);
    assert_eq!(res.compiled_sites, 0);
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "react.jsx_dev.skipped"));
    assert_eq!(out, src);
}

#[test]
fn ssr_mixed_dynamic_style_and_text_map_and_lexical_scope_preservation() {
    let src = r#"
import { jsx, jsxs } from "react/jsx-runtime";
import { renderToString } from "react-dom/server";

const THEME = "module-dark";

function ThemedCard({ title }) {
  return jsx("div", { className: THEME, children: title });
}

export function renderLexicalSafe(title) {
  const THEME = "caller-shadowed";
  void THEME;
  return renderToString(jsx(ThemedCard, { title }));
}

export function renderMixedStyleAndTextMap(color, width, opacity, names) {
  return renderToString(
    jsxs("section", {
      style: { color, width, opacity, margin: 0, "--cols": 4 },
      children: names.map((n) => n),
    })
  );
}
"#;
    let (out, res) = transform_only(src, None);
    assert!(res.erased_packages.contains("react-dom"));
    let runnable = out.replace(
        "import { jsx, jsxs } from \"react/jsx-runtime\";",
        "const jsx = (t, p) => ({ $$typeof: Symbol.for(\"react.transitional.element\"), type: t, key: null, ref: null, props: p });",
    );
    let check = eval_node_esm(
        &runnable,
        r#"
const card = renderLexicalSafe("Hello");
if (card !== '<div class="module-dark">Hello</div>') {
  throw new Error("lexical scope broken: " + card);
}
const styled = renderMixedStyleAndTextMap("red", 24, 0.5, ["A", "B", "C"]);
const exp = '<section style="color:red;width:24px;opacity:0.5;margin:0;--cols:4">A<!-- -->B<!-- -->C</section>';
if (styled !== exp) {
  throw new Error("mixed style/map mismatch:\nGOT: " + styled + "\nEXP: " + exp);
}
const zeroWidth = renderMixedStyleAndTextMap(null, 0, null, ["Only"]);
const expZero = '<section style="width:0;margin:0;--cols:4">Only</section>';
if (zeroWidth !== expZero) {
  throw new Error("zero width mismatch:\nGOT: " + zeroWidth + "\nEXP: " + expZero);
}
console.log("LEX_STYLE_OK");
"#,
    );
    assert_eq!(check.trim(), "LEX_STYLE_OK");
}

#[test]
fn ssr_compiles_react_forward_ref_rest_props_and_memo_wrappers_with_parity() {
    let src = r#"
import React from "react";
import { jsx, jsxs } from "react/jsx-runtime";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

// Exact resend/react-email component pattern: React.forwardRef with rest-prop forwarding!
export const Button = React.forwardRef(({ children, target = "_blank", ...props }, ref) =>
  jsx("a", { ...props, ref, target, children })
);

// Override precedence check: explicit prop before vs after rest spread.
const OverrideAfter = React.forwardRef(({ children, ...props }, ref) =>
  jsx("a", { ...props, ref, target: "_self", children })
);
const OverrideBefore = React.forwardRef(({ children, ...props }, ref) =>
  jsx("a", { target: "_self", ...props, ref, children })
);

// React.memo(React.forwardRef(...), throwingCompare) — compare must NOT run in SSR!
const MemoBtn = React.memo(
  React.forwardRef((props, ref) =>
    jsxs("button", {
      ref,
      "data-ref": String(ref),
      "data-has-ref": String("ref" in props),
      children: props.label,
    })
  ),
  () => { throw new Error("compare must not run during SSR"); }
);

export function renderEmailButton() {
  return renderToStaticMarkup(
    jsx(Button, { href: "https://alloykit.dev", className: "cta", children: "Launch" })
  );
}

export function renderOverrides() {
  return renderToStaticMarkup(
    jsxs("div", {
      children: [
        jsx(OverrideAfter, { target: "_blank", id: "a", children: "A" }),
        jsx(OverrideBefore, { target: "_blank", id: "b", children: "B" }),
      ],
    })
  );
}

export function renderMemoFwd(refObj) {
  return [
    renderToString(jsx(MemoBtn, { label: "NoRef" })),
    renderToString(jsx(MemoBtn, { label: "WithRef", ref: refObj })),
  ];
}
"#;
    let (out, res) = transform_only(src, None);
    let ssr_count = res
        .diagnostics
        .iter()
        .filter(|d| d.code == "react.ssr.compiled")
        .count();
    assert_eq!(ssr_count, 4, "expected all 4 SSR sites compiled: {:?}\n{out}", res.diagnostics);
    assert!(
        res.erased_packages.contains("react-dom"),
        "expected react-dom erasure when all forwardRef/memo SSR sites compile:\n{out}"
    );
    // Fully static React.forwardRef Button with ...props collapses to a constant HTML string!
    assert!(
        out.contains(
            r#""<a href=\"https://alloykit.dev\" class=\"cta\" target=\"_blank\">Launch</a>""#
        ),
        "expected constant-folded static HTML for forwardRef Button:\n{out}"
    );

    let runnable = out
        .replace(
            r#"import React from "react";"#,
            r#"const React = { forwardRef: (fn) => ({ $$typeof: Symbol.for("react.forward_ref"), render: fn }), memo: (t, c) => ({ $$typeof: Symbol.for("react.memo"), type: t, compare: c || null }) };"#,
        )
        .replace(
            r#"import { jsx, jsxs } from "react/jsx-runtime";"#,
            "const jsx = (t, p) => ({ type: t, props: p }), jsxs = jsx;",
        );
    let check = eval_node_esm(
        &runnable,
        r#"
const btn = renderEmailButton();
if (btn !== '<a href="https://alloykit.dev" class="cta" target="_blank">Launch</a>') {
  throw new Error("button mismatch: " + btn);
}
const ov = renderOverrides();
if (ov !== '<div><a target="_self" id="a">A</a><a target="_blank" id="b">B</a></div>') {
  throw new Error("override mismatch: " + ov);
}
const [m1, m2] = renderMemoFwd({ current: null });
if (m1 !== '<button data-ref="null" data-has-ref="false">NoRef</button>') {
  throw new Error("memo no-ref mismatch: " + m1);
}
if (m2 !== '<button data-ref="[object Object]" data-has-ref="false">WithRef</button>') {
  throw new Error("memo with-ref mismatch: " + m2);
}
console.log("FORWARD_REF_MEMO_OK");
"#,
    );
    assert_eq!(check.trim(), "FORWARD_REF_MEMO_OK");
}

#[test]
fn react_minified_return_jsx_static_vnode_hoist_preserves_space() {
    let code = r#"import { jsx as t } from "react/jsx-runtime";
export function jMe(){return(0,t)("svg",{width:16,height:16,children:(0,t)("path",{d:"M0 0h16v16H0z"})})}
export function MMe(){return(0,t)("svg",{width:24,height:24,children:(0,t)("path",{d:"M1 1h22v22H1z"})})}
"#;
    let (out, res) = transform_only(code, None);
    assert!(
        res.compiled_sites > 0,
        "expected React static VNode hoisting on minified return(0,t)(...), got:\n{out}"
    );
    assert!(
        !out.contains("return__ak_"),
        "minified `return(0,jsx)(...)` hoist must preserve whitespace after `return`, got:\n{out}"
    );
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &out, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "compiled React output must parse cleanly: {:?}\n{out}",
        parsed.diagnostics
    );
}



#[test]
fn hoisted_nested_jsx_keeps_distinct_prop_origins() {
    let source = r#"import {jsx, jsxs} from 'react/jsx-runtime';
export function View() {
  return jsxs("header", {children: [
    jsx("h1", {title:"same", children:"left"}),
    jsx("h2", {title:"same", children:"right"})
  ]});
}"#;
    let mut builder = SourceMapBuilder::default();
    let sid = builder.add_source_and_content("src/view.tsx", source);
    for (line, text) in source.lines().enumerate() {
        for col in 0..text.len() as u32 {
            builder.add_token(line as u32, col, line as u32, col, Some(sid), None);
        }
    }
    let input_map = builder.into_sourcemap().to_json_string();
    for minify in [false, true] {
        let out = compile_bundle(
            source,
            &[&ReactAdapter],
            &CompileOptions {
                file_path: "bundle.mjs",
                source_map_json: Some(&input_map),
                target: GENERIC_ES_ANY,
                enable_adapters: true,
                enable_const_fold: true,
                minify,
                compute_gzip_stats: false,
            },
        )
        .unwrap();
        assert!(out.diagnostics.iter().any(|d| d.code == "react.vnode.hoisted"));
        let json = out.source_map.unwrap();
        let map = oxc_sourcemap::OwnedSourceMap::from_json_string(&json).unwrap();
        let table = map.generate_lookup_table();
        let labels: Vec<_> = out.code.match_indices("same").collect();
        assert_eq!(labels.len(), 2, "{}", out.code);
        for (i, (pos, _)) in labels.iter().enumerate() {
            let prefix = &out.code[..pos - 1];
            let line = prefix.matches('\n').count() as u32;
            let col = prefix.rsplit('\n').next().unwrap().len() as u32;
            let tok = map.lookup_token(&table, line, col).unwrap();
            let original = source.lines().nth(i + 3).unwrap();
            assert_eq!(tok.get_source_id(), Some(sid));
            assert_eq!(tok.get_src_line(), (i + 3) as u32);
            assert_eq!(tok.get_src_col(), original.find("\"same\"").unwrap() as u32);
        }
    }
}

#[test]
fn size_preset_skips_jsx_fastpath_bloat_while_speed_enables_it() {
    use alloyc_air::target::{OptimizePreset, GOOGLE_CHROMIUM_V8};

    let src = r#"
import { jsx } from "react/jsx-runtime";
export function Card(p) {
  return jsx("div", { className: "card", children: p.label });
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty());

    let mut size_target = GOOGLE_CHROMIUM_V8;
    size_target.optimize = OptimizePreset::Size;
    let sz_ctx = AdapterContext {
        source: src,
        program: &parsed.program,
        provenance: None,
        target: &size_target,
    };
    let sz_res = ReactAdapter.transform(&sz_ctx);
    assert_eq!(
        sz_res.compiled_sites, 0,
        "Size preset must keep compact jsx() calls instead of expanding dynamic JSX literals"
    );

    let mut speed_target = GOOGLE_CHROMIUM_V8;
    speed_target.optimize = OptimizePreset::Speed;
    let spd_ctx = AdapterContext {
        source: src,
        program: &parsed.program,
        provenance: None,
        target: &speed_target,
    };
    let spd_res = ReactAdapter.transform(&spd_ctx);
    assert_eq!(
        spd_res.compiled_sites, 1,
        "Browser Speed preset must enable jsx_fastpath lowering"
    );
}

#[test]
fn react19_lowers_component_tags_and_side_effectful_dynamic_keys_preserving_eval_order() {
    let r19_src = r#"
function __commonJS(cb) {
  let mod;
  return () => (mod || Object.values(cb)[0]((mod = { exports: {} }).exports), mod.exports);
}
var require_jsx = __commonJS({
  "node_modules/react/cjs/react-jsx-runtime.production.js"(exports) {
    var l = Symbol.for("react.transitional.element");
    exports.jsx = function(c, a, g) {
      return { $$typeof: l, type: c, key: g !== void 0 ? "" + g : null, ref: a.ref !== void 0 ? a.ref : null, props: a };
    };
    exports.jsxs = exports.jsx;
  }
});
var import_jsx = require_jsx();

function Item(props) { return props; }
export function renderList(log, items) {
  return items.map((it) =>
    import_jsx.jsx(
      (log.push("tag:" + it.id), Item),
      { value: (log.push("prop:" + it.id), it.v), child: import_jsx.jsx("span", { children: it.v }) },
      (log.push("key:" + it.id), it.k)
    )
  );
}
"#;
    let (out, res) = transform_only(r19_src, None);
    assert!(
        res.compiled_sites >= 2,
        "React 19 must lower both component tag and nested intrinsic JSX:\n{out}"
    );
    assert!(
        !res.diagnostics
            .iter()
            .any(|d| d.code == "react.jsx_fastpath.dynamic_tag" || d.code == "react.jsx_fastpath.dynamic_key"),
        "React 19 component tag + dynamic key must not fall back: {:?}",
        res.diagnostics
    );

    let check = eval_node_esm(
        &out,
        r#"
const log = [];
const els = renderList(log, [{ id: 1, v: "a", k: 42 }, { id: 2, v: "b", k: undefined }]);
if (log.join(",") !== "tag:1,prop:1,key:1,tag:2,prop:2,key:2") {
  throw new Error("eval order mismatch: " + log.join(","));
}
if (els[0].$$typeof !== Symbol.for("react.transitional.element")) throw new Error("bad $$typeof");
if (els[0].key !== "42" || els[1].key !== null) throw new Error("bad keys: " + els[0].key + "," + els[1].key);
if (els[0].ref !== null || els[0].props.child.type !== "span") throw new Error("bad child/ref");
console.log("R19_COMP_OK");
"#,
    );
    assert_eq!(check.trim(), "R19_COMP_OK");

    // React 18 MUST still fall back on component tags (because React 18 jsxProd resolves defaultProps).
    let r18_src = r#"
function __commonJS(cb) {
  let mod;
  return () => (mod || Object.values(cb)[0]((mod = { exports: {} }).exports), mod.exports);
}
var require_jsx = __commonJS({
  "node_modules/react/cjs/react-jsx-runtime.production.min.js"(exports) {
    var l = Symbol.for("react.element");
    exports.jsx = function(c, a, g) {
      return { $$typeof: l, type: c, key: g !== void 0 ? "" + g : null, ref: null, props: a, _owner: null };
    };
    exports.jsxs = exports.jsx;
  }
});
var import_jsx = require_jsx();
function Item(p) { return p; }
export function renderOne(v) { return import_jsx.jsx(Item, { v }); }
"#;
    let (_out18, res18) = transform_only(r18_src, None);
    assert_eq!(res18.compiled_sites, 0, "React 18 must NOT lower component tag");
    assert!(
        res18.diagnostics.iter().any(|d| d.code == "react.jsx_fastpath.dynamic_tag"),
        "React 18 component tag must emit dynamic_tag fallback"
    );
}
