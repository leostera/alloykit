//! Regression & adversarial soundness tests for the 5 benchmark-driven optimization tracks:
//!   1. Single-stage `Math.max/min(...items.map(x => x.price))` deferred-ToNumber fusion
//!   2. Fast-path sparse hole guard (`v === void 0 && !(i in a)`) in deforested loops
//!   3. `sccp` prefix/suffix dead-branch pruning (nested `else if` + unswitched loops) +
//!      `const_fold`/`inline` hoist-safe dead-tail pruning after `return`
//!   4. `erase.rs` dead esbuild CJS helper erasure (`__create`, `__defProp`, `__hasOwnProp`)
//!   5. `licm.rs` workerd Web/JSG `new URL(u).pathname`, `new URL(u).searchParams.get(k)`,
//!      and `Response.redirect` with full WHATWG URL parity

use alloyc_air::{OptimizePreset, TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_opt::erase::{compute_dead_library_erase, ErasureMarkers};
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustc_hash::FxHashSet;

fn opts(target: TargetProfile) -> CompileOptions<'static> {
    CompileOptions {
        file_path: "bench_outliers.mjs",
        source_map_json: None,
        target,
        enable_adapters: false,
        enable_const_fold: true,
        minify: false,
        compute_gzip_stats: false,
    }
}

#[test]
fn track1_math_max_single_stage_member_map_fuses_with_deferred_tonumber() {
    let src = r#"
export function maxPrice(items) {
  return Math.max(...items.map((x) => x.price));
}
"#;
    let res = compile_bundle(src, &[], &opts(CLOUDFLARE_WORKERD_V8)).expect("compile ok");
    assert!(
        res.code.contains("typeof") && res.code.contains("-Infinity"),
        "expected fused deferred-ToNumber Math.max loop, got:\n{}",
        res.code
    );
    assert!(
        res.code.contains("if(!(") && res.code.contains(" in "),
        "expected Proxy-safe HasProperty-first sparse guard, got:\n{}",
        res.code
    );
}

#[test]
fn track3_sccp_collapses_nested_else_if_and_ipsccp_dead_tail_unlocks_inline() {
    let src = r#"
export function sccpMutableConfig(n) {
  let mode = "prod";
  let factor = 3;
  let debug = false;
  let acc = 0;
  for (let i = 0; i < n; i++) {
    if (debug) {
      acc -= i * 999;
    } else if (mode === "prod") {
      acc += i * factor;
    } else {
      acc += i * 17;
    }
  }
  return acc;
}

function computeScore(x, mode, bias) {
  if (mode === "fast") return x * 10 + bias;
  if (mode === "accurate") return x * 13 + bias * 2;
  return x + bias;
}

export function specializeHotMode(xs) {
  let acc = 0;
  for (let i = 0; i < xs.length; i++) {
    acc += computeScore(xs[i], "fast", 3) + computeScore(xs[i] + 1, "fast", 3);
  }
  return acc;
}
"#;
    let res = compile_bundle(src, &[], &opts(CLOUDFLARE_WORKERD_V8)).expect("compile ok");
    assert!(
        !res.code.contains("999") && !res.code.contains("* 17") && res.code.contains("* 3"),
        "expected nested else-if & factor=3 to fold completely, got:\n{}",
        res.code
    );
    let spec_idx = res.code.find("export function specializeHotMode").unwrap();
    assert!(
        !res.code[spec_idx..].contains("computeScore("),
        "expected computeScore to be inlined into specializeHotMode after dead-tail pruning, got:\n{}",
        res.code
    );
}

#[test]
fn track4_erase_drops_dead_esbuild_cjs_helpers() {
    let src = r#"
var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
export function alive(x) { return x + 1; }
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let mut erased = FxHashSet::default();
    erased.insert("react-dom".to_string());
    let markers = ErasureMarkers::default();
    let er = compute_dead_library_erase(&parsed.program, src, &erased, &markers, None, 0);
    let out = alloyc_mir::apply_text_edits(src, &er.edits);
    for helper in [
        "__create",
        "__defProp",
        "__getOwnPropDesc",
        "__getOwnPropNames",
        "__getProtoOf",
        "__hasOwnProp",
    ] {
        assert!(
            !out.contains(helper),
            "expected dead esbuild helper `{helper}` to be erased, got:\n{}",
            out
        );
    }
}

#[test]
fn track5_licm_workerd_url_pathname_qget_and_response_redirect() {
    let src = r#"
export function routeInfo(reqUrl, key) {
  return new URL(reqUrl).pathname + ":" + new URL(reqUrl).searchParams.get(key);
}
export function goHome() {
  return new Response(null, { status: 302, headers: { location: "https://example.com/home" } });
}
"#;
    let res = compile_bundle(src, &[], &opts(CLOUDFLARE_WORKERD_V8)).expect("compile ok");
    assert!(
        res.code.contains("Response.redirect(\"https://example.com/home\",302)"),
        "expected Response.redirect lowering, got:\n{}",
        res.code
    );
    assert!(
        res.code.contains("startsWith(\"https://\")") && res.code.contains("indexOf(\"/.\")"),
        "expected WHATWG-guarded URL pathname/query helpers on workerd Balanced, got:\n{}",
        res.code
    );

    let mut size_target = CLOUDFLARE_WORKERD_V8;
    size_target.optimize = OptimizePreset::Size;
    let res_size = compile_bundle(src, &[], &opts(size_target)).expect("compile size ok");
    assert!(
        !res_size.code.contains("indexOf(\"/.\")"),
        "expected URL helpers gated off in OptimizePreset::Size, got:\n{}",
        res_size.code
    );
    assert!(
        res_size.code.contains("Response.redirect("),
        "Response.redirect shrinks code so it stays enabled in Size preset, got:\n{}",
        res_size.code
    );
}

#[test]
fn rodata_minified_return_object_preserves_space() {
    let src = r#"export function roleScore(r){return{admin:100,editor:50,member:20,guest:5}[r]}"#;
    let res = compile_bundle(src, &[], &opts(CLOUDFLARE_WORKERD_V8)).expect("compile ok");
    assert!(
        !res.code.contains("return__ak_ro"),
        "rodata must insert space after `return` on minified input:\n{}",
        res.code
    );
    assert!(
        res.code.contains("return __ak_ro"),
        "expected hoisted rodata lookup with space after return:\n{}",
        res.code
    );
}
