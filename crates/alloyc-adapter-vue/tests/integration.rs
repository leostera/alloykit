use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind, ProvenanceIndex};
use alloyc_adapter_vue::VueAdapter;
use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY, OVEN_BUN_JSC};
use alloyc_mir::apply_text_edits;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_sourcemap::SourceMapBuilder;
use oxc_span::SourceType;
use std::process::Command;

fn compile_vue(
    source: &str,
    source_map_json: Option<&str>,
    minify: bool,
) -> alloyc_opt::CompileResult {
    let vue = VueAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&vue];
    compile_bundle(
        source,
        &adapters,
        &CompileOptions {
            file_path: "bundle.mjs",
            source_map_json,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed")
}

fn transform_vue(
    source: &str,
    provenance: Option<&ProvenanceIndex>,
) -> (String, alloyc_adapter::AdapterResult) {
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
        provenance,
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
fn detects_and_compiles_minified_vite_rollup_vue_bundle_without_sourcemap() {
    // Realistic minified Vue 3 runtime + shared + SSR helpers (1-letter identifiers, zero sourcemaps)
    let minified_bundle = r#"
var St = Symbol("v-stc"), bStack = [], curBlock = null;
function ob(e = !1) { bStack.push(curBlock = e ? null : []); }
function sb(e) { return e.dynamicChildren = curBlock, bStack.pop(), curBlock = bStack[bStack.length - 1] || null, e; }
function bv(e, t = null, n = null, r = 0, o = null, a = 1, i = !1) {
  const s = { __v_isVNode: !0, type: e, props: t, children: n, patchFlag: r, dynamicProps: o, shapeFlag: a, dynamicChildren: null };
  return curBlock && !i && r > 0 && curBlock.push(s), s;
}
function eb(e, t, n, r, o, a) { return sb(bv(e, t, n, r, o, a, !0)); }
function sv(e, t) { const n = bv(St, null, e); return n.staticCount = t, n; }
function nc(e) {
  let t = "";
  if (typeof e == "string") t = e;
  else if (Array.isArray(e)) { for (let n = 0; n < e.length; n++) { const r = nc(e[n]); r && (t += r + " "); } }
  else if (e && typeof e == "object") { for (const n in e) e[n] && (t += n + " "); }
  return t.trim();
}
function ps(e) { const t = {}; return e.split(";").forEach((n) => { const r = n.split(":"); r.length > 1 && (t[r[0].trim()] = r[1].trim()); }), t; }
function ns(e) {
  if (Array.isArray(e)) { const t = {}; for (let n = 0; n < e.length; n++) { const r = e[n], o = typeof r == "string" ? ps(r) : ns(r); if (o) for (const a in o) t[a] = o[a]; } return t; }
  else if (typeof e == "string" || e && typeof e == "object") return e;
}
export function render(ctx) {
  return (ob(), eb("section", { class: nc(["card", ctx.active ? "on" : "", { disabled: !1 }]), style: ns(["padding: 8px", { color: ctx.color }]) }, [
    bv("header", { class: "hdr" }, [
      bv("h1", null, "AlloyKit"),
      bv("p", null, "Post-Bundle")
    ]),
    bv("hr", null),
    bv("span", null, ctx.label, 1)
  ]));
}
"#;

    let (out, res) = transform_vue(minified_bundle, None);
    // 1 fused createStaticVNode (header + hr = 2 roots, 4 elements) + normalizeClass + normalizeStyle
    assert_eq!(res.compiled_sites, 3, "unexpected output:\n{out}");
    assert!(
        out.contains(
            r#"sv("<header class=\"hdr\"><h1>AlloyKit</h1><p>Post-Bundle</p></header><hr>", 2)"#
        ),
        "missing fused createStaticVNode:\n{out}"
    );
    assert!(
        out.contains(r#"(ctx.active ? "card on" : "card")"#),
        "missing compiled normalizeClass:\n{out}"
    );
    assert!(
        out.contains(r#"{ padding: "8px", color: ctx.color }"#),
        "missing compiled normalizeStyle:\n{out}"
    );
    // Hoisted constant must appear AFTER `sv` declaration (zero TDZ)
    let sv_pos = out.find("function sv(").expect("sv decl");
    let hoist_pos = out.find("const __ak_vue_h0").expect("hoisted decl");
    assert!(hoist_pos > sv_pos, "hoist before sv risks TDZ:\n{out}");

    // Also run full `compile_bundle` with minify=true
    let compiled = compile_vue(minified_bundle, None, true);
    assert!(compiled.stats.adapter_sites >= 3);
    assert!(compiled.code.contains("<header class=\\\"hdr\\\">") || compiled.code.contains("<header class=\"hdr\">"));
}

#[test]
fn detects_minified_vue_helpers_via_sourcemap_v3_provenance() {
    // Opaque single-letter helpers whose bodies would NOT match structural fingerprints,
    // identified strictly through SourceMap V3 provenance!
    let code = "function x(v){return v}\nfunction y(v){return v}\nexport const out = x([\"btn\", { active: true }]);\nexport const st = y({ color: \"red\" });\n";
    let mut b = SourceMapBuilder::default();
    let src_id = b.set_source_and_content("node_modules/@vue/shared/dist/shared.esm-bundler.js", "");
    let n_cls = b.add_name("normalizeClass");
    let n_sty = b.add_name("normalizeStyle");
    // Line 0, col 9 -> `x` is `normalizeClass`
    b.add_token(0, 0, 0, 0, Some(src_id), None);
    b.add_token(0, 9, 0, 9, Some(src_id), Some(n_cls));
    // Line 1, col 9 -> `y` is `normalizeStyle`
    b.add_token(1, 0, 1, 0, Some(src_id), None);
    b.add_token(1, 9, 1, 9, Some(src_id), Some(n_sty));
    let map_json = b.into_sourcemap().to_json_string();

    let prov = ProvenanceIndex::from_json_str(code, &map_json).expect("valid sourcemap");
    let (out, res) = transform_vue(code, Some(&prov));
    assert_eq!(res.compiled_sites, 2, "expected 2 compiled sites via provenance:\n{out}");
    assert!(out.contains(r#"export const out = "btn active";"#), "{out}");
    assert!(out.contains(r#"export const st = { color: "red" };"#), "{out}");
    assert!(res.erased_packages.contains("@vue/shared"));
}

#[test]
fn falls_back_to_plain_vnode_hoist_when_create_static_vnode_missing_or_svg_root() {
    // Case 1: Tree-shaken bundle without createStaticVNode
    let no_csv_bundle = r#"
function bv(e, t, n, r, o, a) {
  return { __v_isVNode: !0, type: e, props: t, children: n, patchFlag: r, dynamicProps: o, shapeFlag: a, dynamicChildren: null };
}
export function render(ctx) {
  return bv("div", null, [
    bv("section", { class: "box" }, [bv("h2", null, "Static"), bv("p", null, "Copy")]),
    bv("span", null, ctx.name, 1)
  ]);
}
"#;
    let (out1, res1) = transform_vue(no_csv_bundle, None);
    assert_eq!(res1.compiled_sites, 1);
    assert!(out1.contains("const __ak_vue_h0 = /*#__PURE__*/ bv(\"section\""));
    assert!(!out1.contains("createStaticVNode"));
    assert!(res1.diagnostics.iter().any(|d| d.code == "vue.vnode.hoisted"));

    // Case 2: SVG root inside a bundle that DOES have createStaticVNode -> must NOT use div.innerHTML
    let svg_esm = r#"
import { openBlock, createElementBlock, createElementVNode, createStaticVNode } from "vue";
export function render(ctx) {
  return (openBlock(), createElementBlock("div", null, [
    createElementVNode("svg", { viewBox: "0 0 24 24" }, [
      createElementVNode("path", { d: "M0 0h24v24H0z" })
    ]),
    createElementVNode("span", null, ctx.label, 1)
  ]));
}
"#;
    let (out2, res2) = transform_vue(svg_esm, None);
    assert_eq!(res2.compiled_sites, 1);
    assert!(out2.contains("const __ak_vue_h0 = /*#__PURE__*/ createElementVNode(\"svg\""));
    assert!(!out2.contains("createStaticVNode(\"<svg"));
}

#[test]
fn erases_bundled_server_renderer_through_full_opt_pipeline() {
    let ssr_bundle = r#"
function escapeHtml(s) {
  const str = "" + s;
  const m = /["'&<>]/.exec(str);
  if (!m) return str;
  let h = "";
  for (let i = 0; i < str.length; i++) {
    switch (str.charCodeAt(i)) {
      case 34: h += "&quot;"; break;
      case 38: h += "&amp;"; break;
      case 39: h += "&#39;"; break;
      case 60: h += "&lt;"; break;
      case 62: h += "&gt;"; break;
      default: h += str[i];
    }
  }
  return h;
}
function toDisplayString(v) {
  return v == null ? "" : Array.isArray(v) || typeof v === "object" ? JSON.stringify(v, null, 2) : String(v);
}
function ssrInterpolate(v) { return escapeHtml(toDisplayString(v)); }
function ssrRenderAttrs(props, tag) {
  let ret = "";
  for (const k in props) {
    if (k === "innerHTML" || k === "textContent" || k === "ref_key" || (tag === "textarea" && k === "value")) continue;
    if (k === "class") ret += ` class="${escapeHtml(props[k])}"`;
    else if (k === "style") ret += ` style="${escapeHtml(props[k])}"`;
    else ret += ` ${k}="${escapeHtml(props[k])}"`;
  }
  return ret;
}
function renderToString(app) {
  const unrollBuffer = (b) => b.join("");
  const buf = [];
  app.ssrRender({}, (c) => buf.push(c));
  return Promise.resolve(unrollBuffer(buf));
}
function createSSRApp(comp) { return comp; }

const Banner = {
  ssrRender(_ctx, _push) {
    _push(`<header${ssrRenderAttrs({ class: "hero", id: "top" })}>`);
    _push(`<h1>${ssrInterpolate("AlloyKit & Vue 3")}</h1>`);
    _push(`</header>`);
  }
};

export function renderBanner() {
  return renderToString(createSSRApp(Banner));
}
"#;

    let res = compile_vue(ssr_bundle, None, true);
    assert!(
        res.stats
            .erased_packages
            .contains(&"@vue/server-renderer".to_string()),
        "expected @vue/server-renderer erasure, got {:?}",
        res.stats.erased_packages
    );
    assert!(!res.code.contains("unrollBuffer"), "dead SSR runtime survived:\n{}", res.code);
    assert!(
        res.code.contains("AlloyKit &amp; Vue 3"),
        "missing pre-rendered HTML:\n{}",
        res.code
    );
}

#[test]
fn respects_prefix_hygiene_and_all_targets() {
    let src = r#"
import { openBlock, createElementBlock, createElementVNode, createStaticVNode } from "vue";
const __ak_vue_h0 = "user-owned";
export function render(ctx) {
  return (openBlock(), createElementBlock("div", null, [
    createElementVNode("p", null, "A"),
    createElementVNode("p", null, "B"),
    createElementVNode("span", null, __ak_vue_h0 + ctx.x, 1)
  ]));
}
"#;
    for target in [CLOUDFLARE_WORKERD_V8, OVEN_BUN_JSC, GENERIC_ES_ANY] {
        let vue = VueAdapter;
        let adapters: Vec<&dyn BundleAdapter> = vec![&vue];
        let res = compile_bundle(
            src,
            &adapters,
            &CompileOptions {
                file_path: "app.mjs",
                source_map_json: None,
                target,
                enable_adapters: true,
                enable_const_fold: true,
                minify: false,
                compute_gzip_stats: false,
            },
        )
        .expect("compile should succeed");
        assert!(res.code.contains("const __ak_vue_0_h0 ="), "{}", res.code);
        assert!(res.code.contains(r#"const __ak_vue_h0 = "user-owned""#), "{}", res.code);
    }
}

#[test]
fn bails_out_soundly_on_vmodel_keepalive_suspense_slots_and_shadowed_bindings() {
    let src = r#"
import {
  createElementVNode,
  createVNode,
  withDirectives,
  vModelText,
  KeepAlive,
  Suspense,
  renderSlot
} from "vue";
import { ssrRenderSlot, ssrRenderAttrs, renderToString } from "@vue/server-renderer";

const DynComp = {
  setup() { return { count: 1 }; },
  render() { return createElementVNode("div", null, "hi"); }
};

export function renderAll(_ctx, $slots) {
  const m = withDirectives(createElementVNode("input", { "onUpdate:modelValue": (v) => (_ctx.v = v) }), [[vModelText, _ctx.v]]);
  const ka = createVNode(KeepAlive, null, { default: () => createElementVNode("div", null, "cached") });
  const su = createVNode(Suspense, null, { default: () => createElementVNode("div", null, "async") });
  const sl = renderSlot($slots, "header");
  const sh = (ssrRenderAttrs) => ssrRenderAttrs({ id: "shadow" });
  return { m, ka, su, sl, sh };
}

export function ssrAll(_ctx, _push, _parent, _attrs) {
  _push(`<div${ssrRenderAttrs(_attrs)}>`);
  ssrRenderSlot(_ctx.$slots, "default", {}, null, _push, _parent);
  _push(`</div>`);
}

export function renderDyn() {
  return renderToString(createVNode(DynComp));
}
"#;
    let (_out, res) = transform_vue(src, None);
    assert_eq!(res.compiled_sites, 0);
    assert!(res.erased_packages.is_empty());
    let fallbacks: Vec<&str> = res
        .diagnostics
        .iter()
        .filter(|d| d.kind == DiagnosticKind::Fallback)
        .map(|d| d.code.as_str())
        .collect();
    assert!(fallbacks.contains(&"vue.directive.fallback"), "{fallbacks:?}");
    assert!(fallbacks.contains(&"vue.builtin_component.fallback"), "{fallbacks:?}");
    assert!(fallbacks.contains(&"vue.slot.fallback"), "{fallbacks:?}");
    assert!(fallbacks.contains(&"vue.shadowed_binding.fallback"), "{fallbacks:?}");
    assert!(fallbacks.contains(&"vue.ssr_attrs.fallback"), "{fallbacks:?}");
    assert!(fallbacks.contains(&"vue.ssr_component.fallback"), "{fallbacks:?}");
}

/// Differential execution oracle: runs BOTH the native Vue 3 runtime bundle AND the
/// alloyc-compiled bundle inside Bun/Node and asserts byte-for-byte identical outputs across:
/// - `normalizeClass` (static, nested arrays, objects, whitespace, conditionals, logical AND)
/// - `normalizeStyle` (static, string parsing with comments & `url(...)`, arrays, overrides, dynamic)
/// - `ssrRenderAttrs` (static, semi-static, boolean attrs, empty attrs, escaping, ignored props, `textarea`, custom elements)
/// - `ssrInterpolate` (static & dynamic primitives, objects, arrays, null/undefined, HTML entities)
/// - `_push(...)` folding
/// - Pure static `renderToString` components (both `render()` and `ssrRender()`)
/// - Static VNode hoisting & `createStaticVNode` fusion (including identity reuse across renders!)
#[test]
fn differential_execution_parity_in_js_runtime() {
    let runtime = if Command::new("bun").arg("--version").output().is_ok() {
        "bun"
    } else if Command::new("node").arg("--version").output().is_ok() {
        "node"
    } else {
        panic!("Neither bun nor node found in PATH for differential parity test");
    };

    // Exact Vue 3 (@vue/shared + @vue/runtime-core + @vue/server-renderer) semantics in a
    // self-contained ESM bundle so BOTH native and alloyc-compiled bundles execute identically.
    let bundle_src = r##"
const isArray = Array.isArray;
const isString = (v) => typeof v === "string";
const isObject = (v) => v !== null && typeof v === "object";
const isFunction = (v) => typeof v === "function";
const objectToString = Object.prototype.toString;
const isOn = (k) => k.charCodeAt(0) === 111 && k.charCodeAt(1) === 110 && (k.charCodeAt(2) > 122 || k.charCodeAt(2) < 97);

const hyphenateRE = /\B([A-Z])/g;
function hyphenate(str) { return str.replace(hyphenateRE, "-$1").toLowerCase(); }

function escapeHtml(string) {
  const str = "" + string;
  const match = /["'&<>]/.exec(str);
  if (!match) return str;
  let html = "", escaped, index, lastIndex = 0;
  for (index = match.index; index < str.length; index++) {
    switch (str.charCodeAt(index)) {
      case 34: escaped = "&quot;"; break;
      case 38: escaped = "&amp;"; break;
      case 39: escaped = "&#39;"; break;
      case 60: escaped = "&lt;"; break;
      case 62: escaped = "&gt;"; break;
      default: continue;
    }
    if (lastIndex !== index) html += str.slice(lastIndex, index);
    lastIndex = index + 1;
    html += escaped;
  }
  return lastIndex !== index ? html + str.slice(lastIndex, index) : html;
}

function normalizeClass(value) {
  let res = "";
  if (isString(value)) {
    res = value;
  } else if (isArray(value)) {
    for (let i = 0; i < value.length; i++) {
      const normalized = normalizeClass(value[i]);
      if (normalized) res += normalized + " ";
    }
  } else if (isObject(value)) {
    for (const name in value) {
      if (value[name]) res += name + " ";
    }
  }
  return res.trim();
}

const listDelimiterRE = /;(?![^(]*\))/g;
const propertyDelimiterRE = /:([^]+)/;
const styleCommentRE = /\/\*[^]*?\*\//g;
function parseStringStyle(cssText) {
  const ret = {};
  cssText.replace(styleCommentRE, "").split(listDelimiterRE).forEach((item) => {
    if (item) {
      const tmp = item.split(propertyDelimiterRE);
      tmp.length > 1 && (ret[tmp[0].trim()] = tmp[1].trim());
    }
  });
  return ret;
}

function normalizeStyle(value) {
  if (isArray(value)) {
    const res = {};
    for (let i = 0; i < value.length; i++) {
      const item = value[i];
      const normalized = isString(item) ? parseStringStyle(item) : normalizeStyle(item);
      if (normalized) {
        for (const key in normalized) res[key] = normalized[key];
      }
    }
    return res;
  } else if (isString(value) || isObject(value)) {
    return value;
  }
}

function stringifyStyle(styles) {
  let ret = "";
  if (!styles || isString(styles)) return ret;
  for (const key in styles) {
    const value = styles[key];
    const normalizedKey = key.startsWith("--") ? key : hyphenate(key);
    if (isArray(value)) {
      for (let i = 0; i < value.length; i++) ret += `${normalizedKey}:${value[i]};`;
    } else if (isString(value) || typeof value === "number") {
      ret += `${normalizedKey}:${value};`;
    }
  }
  return ret;
}

function toDisplayString(val) {
  return val == null
    ? ""
    : isArray(val) || (isObject(val) && (val.toString === objectToString || !isFunction(val.toString)))
      ? JSON.stringify(val, null, 2)
      : String(val);
}

const specialBooleanAttrs = new Set("itemscope,allowfullscreen,formnovalidate,ismap,nomodule,novalidate,readonly,async,autofocus,autoplay,controls,default,defer,disabled,hidden,inert,loop,open,required,reversed,scoped,seamless,checked,muted,multiple,selected".split(","));
const propsToAttrMap = { acceptCharset: "accept-charset", className: "class", htmlFor: "for", httpEquiv: "http-equiv" };
const ignoredProps = new Set(["", "key", "ref", "innerHTML", "textContent", "ref_key", "ref_for"]);
const voidTags = new Set("area,base,br,col,embed,hr,img,input,link,meta,param,source,track,wbr".split(","));

function ssrInterpolate(v) { return escapeHtml(toDisplayString(v)); }
function ssrRenderClass(raw) { return escapeHtml(normalizeClass(raw)); }
function ssrRenderStyle(raw) {
  if (!raw) return "";
  if (isString(raw)) return escapeHtml(raw);
  const styles = stringifyStyle(normalizeStyle(raw));
  return styles ? escapeHtml(styles) : "";
}
function ssrRenderDynamicAttr(key, value, tag) {
  if (value == null) return "";
  const t = typeof value;
  if (t !== "string" && t !== "number" && t !== "boolean") return "";
  const attrName = tag && tag.indexOf("-") > 0 ? key : propsToAttrMap[key] || key.toLowerCase();
  if (specialBooleanAttrs.has(attrName)) return (!!value || value === "") ? ` ${attrName}` : "";
  if (/[>/="'\u0009\u000a\u000c\u0020]/.test(attrName)) return "";
  return value === "" ? ` ${attrName}` : ` ${attrName}="${escapeHtml(value)}"`;
}
function ssrRenderAttrs(props, tag) {
  let ret = "";
  for (const key in props) {
    if (ignoredProps.has(key) || isOn(key) || (tag === "textarea" && key === "value")) continue;
    const value = props[key];
    if (key === "class") ret += ` class="${ssrRenderClass(value)}"`;
    else if (key === "style") ret += ` style="${ssrRenderStyle(value)}"`;
    else ret += ssrRenderDynamicAttr(key, value, tag);
  }
  return ret;
}

const Static = Symbol("v-stc");
const blockStack = [];
let currentBlock = null;
function openBlock(disableTracking = false) { blockStack.push(currentBlock = disableTracking ? null : []); }
function setupBlock(vnode) {
  vnode.dynamicChildren = currentBlock;
  blockStack.pop();
  currentBlock = blockStack[blockStack.length - 1] || null;
  return vnode;
}
function createBaseVNode(type, props = null, children = null, patchFlag = 0, dynamicProps = null, shapeFlag = 1, isBlockNode = false) {
  const vnode = { __v_isVNode: true, type, props, children, patchFlag, dynamicProps, shapeFlag, dynamicChildren: null };
  if (currentBlock && !isBlockNode && patchFlag > 0) currentBlock.push(vnode);
  return vnode;
}
function createElementBlock(type, props, children, patchFlag, dynamicProps, shapeFlag) {
  return setupBlock(createBaseVNode(type, props, children, patchFlag, dynamicProps, shapeFlag, true));
}
function createStaticVNode(content, numberOfNodes) {
  const vnode = createBaseVNode(Static, null, content);
  vnode.staticCount = numberOfNodes;
  return vnode;
}
function renderVNodeToHtml(v) {
  if (v == null) return "";
  if (typeof v === "string" || typeof v === "number") return escapeHtml(v);
  if (v.type === Static) return v.children;
  let out = `<${v.type}${v.props ? ssrRenderAttrs(v.props, v.type) : ""}>`;
  if (!voidTags.has(v.type)) {
    if (Array.isArray(v.children)) {
      for (const c of v.children) out += renderVNodeToHtml(c);
    } else if (v.children != null) {
      out += renderVNodeToHtml(v.children);
    }
    out += `</${v.type}>`;
  }
  return out;
}
function createSSRApp(comp) { return comp; }
async function renderToString(comp) {
  const unrollBuffer = (b) => b.join("");
  if (comp.ssrRender) {
    const buf = [];
    comp.ssrRender({}, (c) => buf.push(c));
    return unrollBuffer(buf);
  }
  return renderVNodeToHtml(comp.render());
}

// --- User Application Code ---

const StaticRenderComp = {
  render() {
    return createBaseVNode("article", { class: ["post", { featured: true }], id: "p-1" }, [
      createBaseVNode("h1", null, "Vue 3 <AOT> & SSR"),
      createBaseVNode("p", { style: { color: "red", fontSize: "14px", "--accent": "#0f0" } }, "Fast"),
      createBaseVNode("img", { src: "/pic.png", alt: "" }),
      createBaseVNode("input", { disabled: true, readonly: false })
    ]);
  }
};

const StaticSsrComp = {
  ssrRender(_ctx, _push) {
    _push(`<nav${ssrRenderAttrs({ class: ["nav", "sticky"], "data-role": "main" })}>`);
    _push(`<a href="/">${ssrInterpolate("Home & Docs")}</a>`);
    _push(`</nav>`);
  }
};

export function testNormalizeClass(cond, isLarge, isErr) {
  return [
    normalizeClass("  foo  bar  "),
    normalizeClass(["btn", cond ? "active" : "", { disabled: false }]),
    normalizeClass(["card", { lg: isLarge, err: isErr, fixed: true }]),
    normalizeClass([{ a: cond, b: isLarge }]),
    normalizeClass([null, undefined, false, 0, "ok"]),
    normalizeClass({ " pad ": true, " gap ": true }),
    normalizeClass(cond && "shown"),
  ];
}

export function testNormalizeStyle(cond, dynColor) {
  return [
    normalizeStyle("color: red"),
    normalizeStyle({ color: "red", fontSize: "14px" }),
    normalizeStyle(["/* comment */ color: red; background: url(data:image/png;base64,a;b); font-size: 14px", { color: "blue", margin: "4px" }]),
    normalizeStyle(["display: flex", { color: dynColor }]),
    normalizeStyle([{ color: "red" }, cond ? { fontWeight: "bold" } : null]),
    normalizeStyle(null),
  ];
}

export function testSsr(ctx) {
  const buf = [];
  function _push(s) { buf.push(s); }
  function ssrRender(_ctx, _push) {
    _push(`<div${ssrRenderAttrs({ class: ["box", _ctx.active ? "on" : ""], id: _ctx.id, disabled: _ctx.disabled, htmlFor: "f1", title: "", onClick: () => {}, key: "k" })}>`);
    _push(`<h2>${ssrInterpolate("Hello <World> & 'Vue'")}</h2>`);
    _push(`<p>${ssrInterpolate(_ctx.val)}</p>`);
    _push(`<textarea${ssrRenderAttrs({ value: "ignored", rows: 3 }, "textarea")}></textarea>`);
    _push(`<my-el${ssrRenderAttrs({ camelAttr: "ok" }, "my-el")}></my-el>`);
    _push(`</div>`);
  }
  ssrRender(ctx, _push);
  return buf.join("");
}

export async function testStaticSsr() {
  const h1 = await renderToString(createSSRApp(StaticRenderComp));
  const h2 = await renderToString(createSSRApp(StaticSsrComp));
  return { h1, h2 };
}

export function testClientRender(ctx) {
  return (openBlock(), createElementBlock("main", { class: normalizeClass(["wrap", ctx.dark ? "dark" : ""]) }, [
    createBaseVNode("header", { class: "top" }, [
      createBaseVNode("h1", null, "Title"),
      createBaseVNode("p", null, "Lead <text>")
    ]),
    createBaseVNode("hr", null),
    createBaseVNode("span", null, toDisplayString(ctx.count), 1)
  ]));
}

export function renderClientHtml(ctx) {
  return renderVNodeToHtml(testClientRender(ctx));
}
"##;

    let compiled = compile_vue(bundle_src, None, true);
    assert!(
        compiled.stats.adapter_sites >= 10,
        "expected >= 10 compiled Vue sites, got {}\n{}",
        compiled.stats.adapter_sites,
        compiled.code
    );

    let tmp = std::env::temp_dir().join(format!(
        "alloyc-vue-diff-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp dir");
    let native_path = tmp.join("native.mjs");
    let compiled_path = tmp.join("compiled.mjs");
    let runner_path = tmp.join("runner.mjs");

    std::fs::write(&native_path, bundle_src).expect("write native");
    std::fs::write(&compiled_path, &compiled.code).expect("write compiled");

    let runner = r##"
import * as nativeMod from "./native.mjs";
import * as compiledMod from "./compiled.mjs";

async function runSuite(mod) {
  const clsCases = [
    mod.testNormalizeClass(true, true, false),
    mod.testNormalizeClass(false, false, true),
    mod.testNormalizeClass(false, true, true),
    mod.testNormalizeClass(true, false, false),
  ];
  const styleCases = [
    mod.testNormalizeStyle(true, "green"),
    mod.testNormalizeStyle(false, "#333"),
  ];
  const ssrCases = [
    mod.testSsr({ active: true, id: "x&1", disabled: true, val: "<b>hi</b>" }),
    mod.testSsr({ active: false, id: "", disabled: false, val: null }),
    mod.testSsr({ active: true, id: null, disabled: "", val: { a: 1, b: [2] } }),
    mod.testSsr({ active: false, id: 42, disabled: 0, val: [1, "x"] }),
  ];
  const staticSsr = await mod.testStaticSsr();
  const clientHtml = [
    mod.renderClientHtml({ dark: true, count: 7 }),
    mod.renderClientHtml({ dark: false, count: 0 }),
  ];
  return { clsCases, styleCases, ssrCases, staticSsr, clientHtml };
}

const nOut = JSON.stringify(await runSuite(nativeMod));
const cOut = JSON.stringify(await runSuite(compiledMod));

if (nOut !== cOut) {
  console.error("MISMATCH!\nNATIVE:  ", nOut, "\nCOMPILED:", cOut);
  process.exit(1);
}

// Verify static VNode hoisting actually reuses the exact same VNode reference across renders!
const v1 = compiledMod.testClientRender({ dark: true, count: 1 });
const v2 = compiledMod.testClientRender({ dark: false, count: 2 });
if (v1.children[0] !== v2.children[0]) {
  console.error("Expected hoisted static VNode reference reuse across renders!");
  process.exit(2);
}
if (v1.children[0].staticCount !== 2) {
  console.error("Expected fused createStaticVNode staticCount === 2, got:", v1.children[0]);
  process.exit(3);
}
console.log("OK");
"##;
    std::fs::write(&runner_path, runner).expect("write runner");

    let out = Command::new(runtime)
        .arg(&runner_path)
        .output()
        .expect("execute JS differential oracle");

    let _ = std::fs::remove_dir_all(&tmp);

    assert!(
        out.status.success(),
        "differential oracle failed (status {:?}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "OK");
}
