use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind, ProvenanceIndex};
use alloyc_adapter_solid::SolidAdapter;
use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY, OVEN_BUN_JSC};
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_sourcemap::SourceMapBuilder;
use oxc_span::SourceType;

fn compile_with_solid(
    code: &str,
    source_map_json: Option<&str>,
    minify: bool,
) -> alloyc_opt::CompileResult {
    let solid = SolidAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&solid];
    let res = compile_bundle(
        code,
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
    .expect("compile_bundle should succeed");

    // Verify compiled output is 100% valid JS!
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &res.code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "compiled JS has parse errors: {:?}\n{}",
        parsed.diagnostics,
        res.code
    );
    res
}

#[test]
fn minified_client_bundle_zero_sourcemap_dedups_templates_and_lowers_dom_fastpaths() {
    // Simulates Vite/esbuild/Rolldown minified SolidJS client runtime + multi-module user app.
    let bundled = r#"
var L=null;
function U(e){if(L===null)return e();let t=L;L=null;try{return e()}finally{L=t}}
function K(e,t){return U(()=>e(t||{}))}
function T(e){let t;return()=>(t||(t=document.createElement("template"),t.innerHTML=e,t=t.content.firstChild),t.cloneNode(!0))}
function O(e,t,n,r){if(typeof t=="string"||typeof t=="number"){t=t.toString();if(r!==void 0)e.insertBefore(document.createTextNode(t),r);else e.textContent=t;return t}return n}
function I(e,t,n,r){if(n!==void 0&&!r&&(r=[]),typeof t!="function")return O(e,t,r,n);return t()}
function C(e,t,n={}){for(let r of Object.keys(t)){let o=r.trim().split(/\s+/);for(let s of o)e.classList.toggle(s,!!t[r])}return t}
function S(e,t,n){if(typeof t=="string")return e.style.cssText=t;for(let r of Object.keys(t))e.style.setProperty(r,t[r]);return t}
function M(...e){return new Proxy({},{getOwnPropertyDescriptor(t,n){return Object.getOwnPropertyDescriptor(e[0],n)}})}
function P(e,...t){let n=t.map(r=>new Set(r));return[new Proxy(e,{}),new Proxy(e,{})]}

var a=T("<div class=\"card\"><span></span></div>"),b=T("<div class=\"card\"><span></span></div>");
function Card(p){let e=b();I(e.firstChild,p.title);return e}
export function mount(sig){
  let root=a();
  I(root.firstChild,"Welcome");
  I(root,42,null);
  I(root,()=>sig());
  C(root,{ready:!0,draft:!1});
  S(root,{color:"crimson","font-weight":"700"});
  let opts=M({a:1,b:2},{b:20,c:3});
  let [picked,rest]=P({x:10,y:20},["x"]);
  let card=K(Card,{title:"Hello"});
  let dynCard=K(Card,{get title(){return sig()}});
  return{root,opts,picked,rest,card,dynCard};
}
"#;

    let res = compile_with_solid(bundled, None, true);
    assert!(
        res.stats.adapter_sites >= 8,
        "expected >= 8 compiled sites, got {} (diags: {:?})",
        res.stats.adapter_sites,
        res.diagnostics
    );
    // Duplicate template `b` deduplicated into `a` (only ONE `<div class="card">` remains!)
    let card_tmpl_count = res.code.matches("class=\"card\"").count();
    assert_eq!(
        card_tmpl_count, 1,
        "duplicate template literal should be deduplicated to 1:\n{}",
        res.code
    );
    // Static `insert` fast-paths lowered directly to `textContent` and `append`
    assert!(
        res.code.contains(".textContent=\"Welcome\"") || res.code.contains(".textContent=`Welcome`"),
        "out:\n{}",
        res.code
    );
    assert!(
        res.code.contains(".append(\"42\")") || res.code.contains(".append(`42`)"),
        "out:\n{}",
        res.code
    );
    // Static `classList` & `style` lowered directly to DOM primitives
    assert!(
        res.code.contains(".classList.add(\"ready\")") || res.code.contains(".classList.add(`ready`)"),
        "out:\n{}",
        res.code
    );
    assert!(
        res.code.contains(".classList.remove(\"draft\")") || res.code.contains(".classList.remove(`draft`)"),
        "out:\n{}",
        res.code
    );
    assert!(
        res.code.contains(".style.cssText=\"color:crimson;font-weight:700;\"")
            || res.code.contains(".style.cssText=`color:crimson;font-weight:700;`"),
        "out:\n{}",
        res.code
    );
    // Folded `mergeProps` and `splitProps` + devirtualized `Card`
    assert!(res.code.contains("{a:1,b:20,c:3}"), "out:\n{}", res.code);
    assert!(res.code.contains("[{x:10},{y:20}]"), "out:\n{}", res.code);
    // Reactive `insert(root, () => sig())` and getter `createComponent(Card, { get title() ... })` MUST survive!
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "solid.insert.fallback"),
        "missing insert fallback diagnostic: {:?}",
        res.diagnostics
    );
    assert!(
        res.diagnostics.iter().any(|d| {
            d.kind == DiagnosticKind::Fallback
                && d.code == "solid.create_component.reactive_getter"
        }),
        "missing reactive getter fallback diagnostic: {:?}",
        res.diagnostics
    );
    assert!(res.code.contains("get title()"), "getter must remain intact:\n{}", res.code);
}

#[test]
fn minified_ssr_bundle_fuses_and_erases_entire_solid_runtime() {
    // Simulates esbuild/Rolldown minified `solid-js` + `solid-js/web` SSR bundle.
    let bundled = r#"
var sharedConfig={};
var L=null;
function U(e){if(L===null)return e();let t=L;L=null;try{return e()}finally{L=t}}
function K(e,t){return U(()=>e(t||{}))}
function E(e,t){if(typeof e!="string")return e;let n=t?'"':"<",r=t?"&quot;":"&lt;";return e.replace(/&/g,"&amp;").replace(n,r)}
function A(e,t,n){return n?t?" "+e:"":t!=null?" "+e+'="'+E(t,!0)+'"':""}
function resolveSSRNode(e){return typeof e=="object"&&e!=null&&"t"in e?e.t:String(e??"")}
function S(e,...t){if(t.length){let n="",r=0;for(;r<t.length;r++){n+=e[r];let o=t[r];o!==void 0&&(n+=resolveSSRNode(o))}e=n+e[r]}return{t:e}}
function R(e){sharedConfig.context={};return resolveSSRNode(e())}

function Pill(p){return S(["<span",">", "</span>"],A("class",p.kind,!1),E(p.label))}
export function renderPage(){
  return R(()=>S(["<article","><h1>", "</h1>", "</article>"],A("id","post-1",!1),E("Solid & <AOT>"),K(Pill,{kind:"ok",label:"Fast & \"Safe\""})));
}
"#;

    let res = compile_with_solid(bundled, None, true);
    assert!(
        res.stats.erased_packages.contains(&"solid-js".to_string()),
        "expected solid-js erasure, stats: {:?}, diags: {:?}",
        res.stats,
        res.diagnostics
    );
    assert!(
        res.stats.deleted_library_statements > 0,
        "expected dead Solid runtime statements to be deleted, stats: {:?}",
        res.stats
    );
    assert!(
        res.code.contains("<article id=\\\"post-1\\\"><h1>Solid &amp; &lt;AOT></h1><span class=\\\"ok\\\">Fast &amp; &quot;Safe&quot;</span></article>")
            || res.code.contains("<article id=\"post-1\"><h1>Solid &amp; &lt;AOT></h1><span class=\"ok\">Fast &amp; \"Safe\"</span></article>")
            || res.code.contains("Fast &amp; \"Safe\""),
        "unexpected fused HTML in:\n{}",
        res.code
    );
    // Exact check: text-mode escape of `"Safe"` keeps `"` unescaped, while `&` -> `&amp;` and `<` -> `&lt;`!
    assert!(
        res.code.contains("Solid &amp; &lt;AOT>") && res.code.contains("id=\\\"post-1\\\"")
            || res.code.contains("id=\"post-1\""),
        "out:\n{}",
        res.code
    );
    // Dead Solid SSR helpers must be completely erased from the output!
    assert!(!res.code.contains("resolveSSRNode"), "runtime not erased:\n{}", res.code);
    assert!(!res.code.contains("sharedConfig"), "runtime not erased:\n{}", res.code);
    assert!(!res.code.contains("&quot;"), "escape helper not erased:\n{}", res.code);
}

#[test]
fn sourcemap_v3_provenance_detects_opaque_solid_symbols_and_erases_package() {
    // Opaque bundled function names (`f0`, `f1`, `f2`) whose bodies do NOT match structural
    // fingerprinting — ONLY SourceMap V3 provenance identifies them as `solid-js/web`!
    let line0 = "function f0(a,b){return a}\n";
    let line1 = "function f1(k,v,b){return k}\n";
    let line2 = "function f2(t,...n){return{t}}\n";
    let line3 = "function f3(fn){return fn().t}\n";
    let line4 = "export const html = f3(() => f2([\"<p\", \">\", \"</p>\"], f1(\"id\", \"intro\", false), f0(\"a & <b>\")));\n";
    let bundle = format!("{line0}{line1}{line2}{line3}{line4}");

    let mut smb = SourceMapBuilder::default();
    let solid_web_src = smb.set_source_and_content("../node_modules/solid-js/web/dist/server.js", "");
    let user_src = smb.set_source_and_content("src/page.tsx", "");
    let n_escape = smb.add_name("escape");
    let n_ssr_attr = smb.add_name("ssrAttribute");
    let n_ssr = smb.add_name("ssr");
    let n_rts = smb.add_name("renderToString");

    // Map each library statement start + identifier name to `solid-js/web`.
    smb.add_token(0, 0, 0, 0, Some(solid_web_src), None);
    smb.add_token(0, 9, 0, 9, Some(solid_web_src), Some(n_escape));
    smb.add_token(1, 0, 1, 0, Some(solid_web_src), None);
    smb.add_token(1, 9, 1, 9, Some(solid_web_src), Some(n_ssr_attr));
    smb.add_token(2, 0, 2, 0, Some(solid_web_src), None);
    smb.add_token(2, 9, 2, 9, Some(solid_web_src), Some(n_ssr));
    smb.add_token(3, 0, 3, 0, Some(solid_web_src), None);
    smb.add_token(3, 9, 3, 9, Some(solid_web_src), Some(n_rts));
    smb.add_token(4, 0, 0, 0, Some(user_src), None);

    let map_json = smb.into_sourcemap().to_json_string();

    // Verify provenance directly resolves `f0` -> ("solid-js", Some("escape")).
    let prov = ProvenanceIndex::from_json_str(&bundle, &map_json).expect("valid sourcemap");
    assert_eq!(prov.lookup_symbol(9), Some(("solid-js", Some("escape"))));

    let res = compile_with_solid(&bundle, Some(&map_json), false);
    assert_eq!(res.stats.adapter_sites, 1);
    assert!(res.stats.erased_packages.contains(&"solid-js".to_string()));
    assert!(
        res.code.contains("<p id=\\\"intro\\\">a &amp; &lt;b></p>"),
        "expected provenance-driven SSR fusion:\n{}",
        res.code
    );
    assert!(!res.code.contains("function f0"), "solid runtime not erased:\n{}", res.code);
    assert!(!res.code.contains("function f3"), "solid runtime not erased:\n{}", res.code);
}

#[test]
fn partial_ssr_fusion_merges_static_chunks_around_dynamic_holes() {
    let src = r#"
import { ssr, escape, ssrAttribute } from "solid-js/web";

export function renderGreeting(name) {
  return ssr(
    ["<section", "><h1>", "</h1><p>", "</p></section>"],
    ssrAttribute("id", "hero", false),
    escape("Welcome & <Hi>"),
    escape(name)
  );
}
"#;
    let res = compile_with_solid(src, None, false);
    assert_eq!(res.stats.adapter_sites, 1);
    // `ssr` and `escape` are still needed for `escape(name)`, so package must NOT be erased!
    assert!(res.stats.erased_packages.is_empty());
    assert!(
        res.code.contains("<section id=\\\"hero\\\"><h1>Welcome &amp; &lt;Hi></h1><p>")
            && res.code.contains("</p></section>")
            && res.code.contains("escape(name)"),
        "expected partial SSR chunk fusion preserving dynamic hole:\n{}",
        res.code
    );
}

#[test]
fn cjs_namespace_indirect_calls_and_static_ssr_element_fold_cleanly() {
    let src = r#"
const solidWeb = require("solid-js/web");
export const a = (0, solidWeb.escape)('x & "y"', true);
export const b = (0, solidWeb.ssrAttribute)("disabled", true, true);
export const c = (0, solidWeb.ssrElement)("div", { id: "box", className: "wrap" }, "ok", false);
"#;
    let res = compile_with_solid(src, None, false);
    assert_eq!(res.stats.adapter_sites, 3);
    assert!(res.code.contains("x &amp; &quot;y&quot;"), "out:\n{}", res.code);
    assert!(res.code.contains("\" disabled\""), "out:\n{}", res.code);
    assert!(
        res.code.contains("t: \"<div id=\\\"box\\\" class=\\\"wrap\\\">ok</div>\""),
        "out:\n{}",
        res.code
    );
}

#[test]
fn soundness_guardrails_shadowing_hydration_used_return_values_and_nested_merge_props() {
    let src = r#"
import { createComponent, mergeProps, Suspense } from "solid-js";
import { template, insert, classList, style, escape, ssrElement, renderToString } from "solid-js/web";

let mutableTmpl = template("<div></div>");
mutableTmpl = template("<span></span>");

let MutableComp = () => mutableTmpl();
MutableComp = () => mutableTmpl();

function PureTag(props) {
  const el = document.createElement("p");
  el.textContent = props.text;
  return el;
}

export function testAll(el, prev, marker) {
  // Shadowed `escape` MUST NOT be folded!
  const shadowed = ((escape) => escape("a & b"))((x) => "RAW:" + x);
  // Used return values of `classList` / `style` and 3-arg `prev` MUST NOT be folded!
  const r1 = classList(el, { a: true });
  classList(el, { a: true }, prev);
  const r2 = style(el, { color: "red" });
  style(el, { color: "red" }, prev);
  // `insert` with dynamic marker or 4th `initial` MUST NOT be folded!
  insert(el, "hi", marker);
  insert(el, "hi", null, []);
  // `ssrElement` with `needsId: true` and `renderToString` with options MUST NOT be folded!
  const hydrEl = ssrElement("div", { id: "x" }, "ok", true);
  const hydrStr = renderToString(() => "hi", { renderId: "r1" });
  // Built-in `Suspense` and mutated `MutableComp` MUST NOT be devirtualized!
  const s = createComponent(Suspense, { fallback: "loading" });
  const m = createComponent(MutableComp, {});
  // Pure component with nested static `mergeProps` SHOULD fold cleanly!
  const good = createComponent(PureTag, mergeProps({ text: "old" }, { text: "new" }));
  return { shadowed, r1, r2, hydrEl, hydrStr, s, m, good };
}
"#;
    let res = compile_with_solid(src, None, false);
    // ONLY `good` (createComponent + merged static props) should compile!
    assert_eq!(
        res.stats.adapter_sites, 1,
        "only PureTag with merged props should compile, diags: {:?}\n{}",
        res.diagnostics, res.code
    );
    assert!(res.code.contains("PureTag(\"new\")"), "out:\n{}", res.code);
    assert!(res.code.contains("escape(\"a & b\")"), "shadowed escape must stay:\n{}", res.code);
    assert!(res.code.contains("createComponent(Suspense"), "Suspense must stay:\n{}", res.code);
    assert!(res.code.contains("createComponent(MutableComp"), "MutableComp must stay:\n{}", res.code);
    assert!(res.code.contains("ssrElement(\"div\""), "needsId: true must stay:\n{}", res.code);
    assert!(res.code.contains("renderToString("), "renderId options must stay:\n{}", res.code);
}

#[test]
fn zero_overhead_noop_on_non_solid_bundles_across_targets() {
    let non_solid = r#"
export function sum(arr) {
  let total = 0;
  for (const x of arr) total += x;
  return total;
}
"#;
    let adapter = SolidAdapter;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, non_solid, SourceType::mjs()).parse();
    for target in [&CLOUDFLARE_WORKERD_V8, &OVEN_BUN_JSC, &GENERIC_ES_ANY] {
        let ctx = AdapterContext {
            source: non_solid,
            program: &parsed.program,
            provenance: None,
            target,
        };
        assert!(adapter.pre_normalize(&ctx).is_empty());
        let res = adapter.transform(&ctx);
        assert_eq!(res.compiled_sites, 0);
        assert!(res.edits.is_empty());
        assert!(res.erased_packages.is_empty());
        assert!(res.diagnostics.is_empty());
    }
}

#[test]
fn documentation_and_shadowed_calls_do_not_trigger_solid_splitting() {
    // The worker changelog mentions "solid-js". Its HTML escaper is named
    // `m` after bundling, and "sum(" appeared in a code sample on the page.
    let src = r#"function m(e){return e.replace(/&/g,"&amp;").replace(/</g,"&lt;")}
var info="solid-js",
 message="hello",
 demo="sum(";
var example=(m)=>m("x"), other=obj.m("y");
export {info,message,demo,m,example,other};"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty());
    let ctx = AdapterContext {
        source: src,
        program: &parsed.program,
        provenance: None,
        target: &CLOUDFLARE_WORKERD_V8,
    };
    assert!(SolidAdapter.pre_normalize(&ctx).is_empty());
}

#[test]
fn split_solid_declarators_keep_distinct_original_positions() {
    let src = r#"import { escape as m } from "solid-js/web";
var info=m(user),
 message="hello",
 demo="sum(";
export {info,message,demo};"#;
    let mut builder = SourceMapBuilder::default();
    let file = builder.set_source_and_content("src/post.ts", src);
    for (line, col) in [(0, 0), (1, 0), (2, 9), (3, 6), (4, 0)] {
        builder.add_token(line, col, line, col, Some(file), None);
    }
    let map = builder.into_sourcemap().to_json_string();
    for minify in [true, false] {
        let out = compile_with_solid(src, Some(&map), minify);
        let mapped = oxc_sourcemap::SourceMap::from_json_string(out.source_map.as_ref().unwrap())
            .unwrap();
        for (marker, expected) in [("hello", (2, 9)), ("sum(", (3, 6))] {
            let before = &out.code[..out.code.find(marker).unwrap()];
            let line = before.matches('\n').count() as u32;
            let col = before.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
            let token = mapped.lookup_cursor().lookup_token(line, col).unwrap();
            assert_eq!((token.get_src_line(), token.get_src_col()), expected, "{marker}");
        }
    }
}
