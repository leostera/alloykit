//! Dedicated regression tests for all 17 Formal Audit #12 soundness root causes
//! (R12-1 through R12-17) in `crates/alloyc-opt/`.

use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::apply_text_edits;
use alloyc_opt::buffer_reclaim::run_buffer_reclaim_pass;
use alloyc_opt::deforest::run_deforest_pass;
use alloyc_opt::fuel_eval::run_fuel_eval_pass;
use alloyc_opt::inline::run_inline_pass;
use alloyc_opt::licm::{run_licm_pass, run_licm_pass_for_target};
use alloyc_opt::trmc::run_trmc_pass;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn assert_valid_js(code: &str) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "emitted JS failed to parse: {:?}\n{code}",
        parsed.diagnostics
    );
}

fn run_inline(src: &str) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let out = run_inline_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);
    (code, out.compiled_sites)
}

fn run_licm(src: &str, workerd: bool) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let out = if workerd {
        run_licm_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8)
    } else {
        run_licm_pass(&parsed.program, src)
    };
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);
    (code, out.hoisted_sites)
}

fn run_deforest(src: &str) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let out = run_deforest_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);
    (code, out.compiled_sites)
}

fn run_buffer_reclaim(src: &str) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let out = run_buffer_reclaim_pass(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);
    (code, out.auto_free_sites)
}

fn run_trmc(src: &str) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let out = run_trmc_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);
    (code, out.compiled_sites)
}

// --- R12-1..R12-5: inline.rs ---

#[test]
fn r12_1_inline_blocks_variable_capture_by_inner_scope() {
    let src = r#"
const makeAdder = (x) => (y) => x + y;
export function testCapture() {
  const y = 5;
  return makeAdder(y)(10);
}
export function testSafeConst() {
  const z = 5;
  return makeAdder(z)(10);
}
"#;
    let (code, sites) = run_inline(src);
    assert_eq!(sites, 1, "only non-capturing makeAdder(z) should inline:\n{code}");
    assert!(
        code.contains("makeAdder(y)(10)"),
        "R12-1: makeAdder(y) MUST NOT inline and capture inner param `y`:\n{code}"
    );
    assert!(
        code.contains("((y) => (z) + y)(10)"),
        "non-capturing const z should still inline:\n{code}"
    );
}

#[test]
fn r12_2_inline_preserves_1arg_cbv_evaluation_order() {
    let src = r#"
const log = [];
function side() { log.push("body"); return 1; }
function arg() { log.push("arg"); return 2; }
const f = (x) => side() + x;
export function run() {
  return f(arg());
}
"#;
    let (code, sites) = run_inline(src);
    assert_eq!(sites, 0, "R12-2: must NOT reorder 1-arg `arg()` past `side()`:\n{code}");
    assert!(code.contains("f(arg())"), "{code}");
}

#[test]
fn r12_3_inline_blocks_mutable_ident_aliasing_across_effects() {
    let src = r#"
let y = 1;
function mutate() { y = 99; return 10; }
const f = (x) => mutate() + x;
export function runMutable() {
  return f(y);
}
export function runImmutableConst() {
  const c = 7;
  return f(c);
}
"#;
    let (code, sites) = run_inline(src);
    assert_eq!(
        sites, 1,
        "R12-3: mutable `let y` must NOT inline across `mutate()`, immutable `const c` may:\n{code}"
    );
    assert!(code.contains("return f(y);"), "R12-3 mutable ident blocked:\n{code}");
    assert!(code.contains("mutate() + (c)"), "const c inlined:\n{code}");
}

#[test]
fn r12_4_inline_never_substitutes_mutable_let_into_closure() {
    let src = r#"
const capture = (x) => () => x;
export function runLet() {
  let y = 1;
  const g = capture(y);
  y = 2;
  return g();
}
export function runParam(p) {
  const g = capture(p);
  p = 99;
  return g();
}
export function runConst() {
  const k = 42;
  const g = capture(k);
  return g();
}
"#;
    let (code, sites) = run_inline(src);
    assert_eq!(
        sites, 1,
        "R12-4: only immutable `const k` may substitute into closure, never `let y` or param `p`:\n{code}"
    );
    assert!(code.contains("const g = capture(y);"), "{code}");
    assert!(code.contains("const g = capture(p);"), "{code}");
    assert!(code.contains("(() => (k))"), "{code}");
}

#[test]
fn r12_5_inline_detects_destructuring_and_loop_reassignment() {
    let src = r#"
function fArr(a) { return a + 1; }
function fObj(a) { return a + 2; }
function fDef(a) { return a + 3; }
function fRest(a) { return a + 4; }
function fForOf(a) { return a + 5; }
export function run() {
  [fArr] = [(a) => a + 100];
  ({ fn: fObj } = { fn: (a) => a + 200 });
  [fDef = (a) => a + 300] = [];
  [...fRest] = [1];
  for (fForOf of [(a) => a + 500]) {}
  return fArr(5) + fObj(5) + fDef(5) + fForOf(5) + fRest.length;
}
"#;
    let (code, sites) = run_inline(src);
    assert_eq!(
        sites, 0,
        "R12-5: destructuring / default / rest / for-of reassigned functions MUST NOT inline:\n{code}"
    );
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let fe = run_fuel_eval_pass(&parsed.program, src);
    assert_eq!(
        fe.compiled_sites, 0,
        "R12-5: fuel_eval must also NOT fold destructuring / default / rest / for-of reassigned functions"
    );
}

// --- R12-6..R12-9: licm.rs ---

#[test]
fn r12_6_licm_rejects_invalid_regexp_flags_and_syntax() {
    let src = r#"
export function badRegexes(s) {
  const a = new RegExp("[unclosed", "z").test(s);
  const b = new RegExp("[unclosed", "i").test(s);
  const c = new RegExp("abc", "z").test(s);
  const d = new RegExp("abc", "ii").test(s);
  const e = new RegExp("abc", "uv").test(s);
  const f = new RegExp("(?<x>a)(?<x>b)").test(s);
  const g = new RegExp("^[a-z]+$", "im").test(s);
  return [a, b, c, d, e, f, g];
}
"#;
    let (code, sites) = run_licm(src, false);
    assert_eq!(
        sites, 1,
        "R12-6: ONLY valid stateless `new RegExp(\"^[a-z]+$\", \"im\")` may hoist:\n{code}"
    );
    assert!(code.contains("new RegExp(\"[unclosed\", \"z\").test(s)"), "{code}");
    assert!(code.contains("new RegExp(\"[unclosed\", \"i\").test(s)"), "{code}");
    assert!(code.contains("new RegExp(\"abc\", \"z\").test(s)"), "{code}");
    assert!(code.contains("new RegExp(\"abc\", \"ii\").test(s)"), "{code}");
    assert!(code.contains("new RegExp(\"abc\", \"uv\").test(s)"), "{code}");
    assert!(code.contains("new RegExp(\"(?<x>a)(?<x>b)\").test(s)"), "{code}");
    assert!(
        code.contains("/* @__PURE__ */new RegExp(\"^[a-z]+$\", \"im\")"),
        "{code}"
    );
}

#[test]
fn r12_7_licm_validates_intl_locale_options_and_never_escapes_try() {
    let src = r#"
export function badIntl(x) {
  let a = "";
  try {
    a = new Intl.NumberFormat("not-a-valid-locale-!!!").format(x);
  } catch {
    a = "caught";
  }
  let b = "";
  try {
    b = new Intl.NumberFormat("en-US").format(x);
  } catch {
    b = "caught";
  }
  const c = new Intl.NumberFormat("en-US", { style: "currency" }).format(x);
  const d = new Intl.NumberFormat("en-US", { minimumFractionDigits: 5, maximumFractionDigits: 2 }).format(x);
  const e = new Intl.DateTimeFormat("en-US", { timeZone: "Mars/Olympus" }).format(x);
  const f = new Intl.DateTimeFormat("en-US", { dateStyle: "short", year: "numeric" }).format(x);
  const ok1 = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" }).format(x);
  const ok2 = new Intl.DateTimeFormat("zh-Hans-CN", { timeZone: "UTC", dateStyle: "medium" }).format(x);
  return [a, b, c, d, e, f, ok1, ok2];
}
"#;
    let (code, sites) = run_licm(src, false);
    assert_eq!(
        sites, 2,
        "R12-7: ONLY validated Intl ctors outside `try` may hoist:\n{code}"
    );
    assert!(code.contains("not-a-valid-locale-!!!"), "{code}");
    assert!(
        !code.contains("/* @__PURE__ */new Intl.NumberFormat(\"not-a-valid-locale-!!!\")"),
        "{code}"
    );
    assert!(
        !code.contains("/* @__PURE__ */new Intl.NumberFormat(\"en-US\")"),
        "R12-7: Intl inside try block must NOT hoist out of try:\n{code}"
    );
    assert!(
        code.contains("/* @__PURE__ */new Intl.NumberFormat(\"en-US\", { style: \"currency\", currency: \"USD\" })"),
        "{code}"
    );
    assert!(
        code.contains("/* @__PURE__ */new Intl.DateTimeFormat(\"zh-Hans-CN\", { timeZone: \"UTC\", dateStyle: \"medium\" })"),
        "{code}"
    );
}

#[test]
fn r12_8_licm_keeps_url_can_parse_inside_try() {
    let src = r#"
export function checkTdz() {
  try {
    new URL(u);
    return true;
  } catch {
    return false;
  }
  let u = "https://example.com";
}
export function checkUndeclaredBase(u) {
  try {
    new URL(u, undeclaredBase);
    return true;
  } catch {
    return false;
  }
}
"#;
    let (code, sites) = run_licm(src, true);
    assert_eq!(sites, 2, "{code}");
    assert!(
        code.contains("try{if(typeof u===\"string\")return URL.canParse(u);new URL(u);return true;}catch{return false;}"),
        "R12-8: 1-arg URL.canParse MUST be inside try/catch:\n{code}"
    );
    assert!(
        code.contains("try{if(typeof u===\"string\"&&(typeof undeclaredBase===\"string\"||undeclaredBase===undefined))return URL.canParse(u,undeclaredBase);new URL(u,undeclaredBase);return true;}catch{return false;}"),
        "R12-8: 2-arg URL.canParse MUST be inside try/catch:\n{code}"
    );
}

#[test]
fn r12_9_licm_tracks_catch_clause_and_exported_top_level_shadowing() {
    let src = r#"
export function catchShadow(s) {
  try {
    throw class { encode(x) { return "caught:" + x; } };
  } catch (TextEncoder) {
    return new TextEncoder().encode(s);
  }
}
export function catchUrlShadow(u) {
  try {
    throw class {};
  } catch (URL) {
    try {
      new URL(u);
      return true;
    } catch {
      return false;
    }
  }
}
"#;
    let (code, sites) = run_licm(src, true);
    assert_eq!(
        sites, 0,
        "R12-9: catch(TextEncoder) and catch(URL) MUST block LICM/URL.canParse:\n{code}"
    );
    assert!(!code.contains("URL.canParse"), "{code}");
    assert!(!code.contains("/* @__PURE__ */"), "{code}");
}

// --- R12-10..R12-14: deforest.rs ---

#[test]
fn r12_10_deforest_truncates_non_integer_slice_limit() {
    let src = r#"
export function takeFrac(a, b, c) {
  return [a, b, c].map((x) => x * 2).slice(0, 2.9);
}
"#;
    let (code, sites) = run_deforest(src);
    assert_eq!(sites, 1, "{code}");
    assert!(
        code.contains("__ak_dfk0=(2);") && code.contains("let __ak_dfv0=__ak_dfa0[__ak_dfi0];"),
        "R12-10: slice(0, 2.9) must truncate limit to integer 2 and bind loop element:\n{code}"
    );
}

#[test]
fn r12_11_deforest_preserves_sparse_holes_in_map_slice() {
    let src = r#"
export function sparseSlice(a, b) {
  return [a, , b].map((x) => x * 2).slice(0, 2);
}
"#;
    let (code, sites) = run_deforest(src);
    assert_eq!(sites, 1, "{code}");
    assert!(
        code.contains(".length++;if(") && code.contains("break;continue;"),
        "R12-11: map().slice() must preserve sparse holes AND check slice limit on holes:\n{code}"
    );
}

#[test]
fn r12_12_deforest_blocks_impure_multi_stage_short_circuit_and_interleaving() {
    let src = r#"
export function sideEffectSlice(xs) {
  let count = 0;
  const r = xs.map((x) => (count++, x * 2)).slice(0, 1);
  return { count, r };
}
export function sideEffectInterleave(xs) {
  const log = [];
  const r = xs
    .map((x) => (log.push("m" + x), x * 2))
    .filter((x) => (log.push("f" + x), x > 2));
  return { log, r };
}
export function sideEffectFind(xs) {
  let n = 0;
  return [xs.map((x) => (n += 1, x * 2)).find((x) => x > 2), n];
}
export function sideEffectSome(xs) {
  const log = [];
  return [xs.map((x) => (log.push(x), x)).some((x) => x === 1), log];
}
export function sideEffectEvery(xs) {
  const log = [];
  return [xs.map((x) => (log.push(x), x)).every((x) => x > 0), log];
}
"#;
    let (code, sites) = run_deforest(src);
    assert_eq!(
        sites, 0,
        "R12-12: impure multi-stage / short-circuiting pipelines MUST NOT fuse:\n{code}"
    );
}

#[test]
fn r12_13_deforest_math_max_coerces_all_elements_without_early_nan_return() {
    let src = r#"
export function maxAll(xs) {
  return Math.max(...xs);
}
export function minAll(xs) {
  return Math.min(...xs);
}
"#;
    let (code, sites) = run_deforest(src);
    assert_eq!(sites, 2, "{code}");
    assert!(
        !code.contains("return NaN"),
        "R12-13: Math.max/min MUST NOT early-return NaN before coercing remaining elements (e.g. [NaN, 1n] / [, 1n]):\n{code}"
    );
    assert!(
        code.contains("=NaN;continue;}") && code.contains("=NaN;else if("),
        "R12-13: must mark acc=NaN and continue coercing every element:\n{code}"
    );
}

#[test]
fn r12_14_deforest_respects_top_level_and_catch_global_shadowing() {
    let src = r#"
const Math = { max: (...a) => a.length * 100 };
const Array = { isArray: () => false };
const Object = { entries: () => [] };
export function topShadowed(xs, obj) {
  const a = Math.max(...xs);
  const b = xs.filter((x) => x > 0).map((x) => x * 2);
  const c = Object.entries(obj).filter(([k, v]) => v > 0).map(([k, v]) => k);
  return [a, b, c];
}
"#;
    let (code, sites) = run_deforest(src);
    assert_eq!(
        sites, 0,
        "R12-14: top-level shadowed Math / Array / Object MUST block deforest:\n{code}"
    );
}

// --- R12-15..R12-16: buffer_reclaim.rs ---

#[test]
fn r12_15_buffer_reclaim_tracks_all_scope_shadowing() {
    let top_shadow = r#"
class Uint8Array { constructor(n) { this.length = n; } }
export function useTopShadowed() {
  const u = new Uint8Array(4096);
  return u.length;
}
"#;
    let (c1, s1) = run_buffer_reclaim(top_shadow);
    assert_eq!(s1, 0, "R12-15: top-level class Uint8Array must block auto-free:\n{c1}");

    let local_shadow = r#"
export function useLocalShadowed() {
  class Uint8Array { constructor(n) { this.length = n; } }
  const u = new Uint8Array(4096);
  return u.length;
}
export function useCatchShadowed() {
  try {
    throw class { constructor(n) { this.length = n; } };
  } catch (Uint8Array) {
    const u = new Uint8Array(4096);
    return u.length;
  }
}
export function useBlockShadowed() {
  {
    const ArrayBuffer = class { constructor(n) { this.byteLength = n; } };
    const fn = () => {
      const ab = new ArrayBuffer(4096);
      return ab.byteLength;
    };
    return fn();
  }
}
"#;
    let (c2, s2) = run_buffer_reclaim(local_shadow);
    assert_eq!(
        s2, 0,
        "R12-15: local / catch / block shadowed Uint8Array & ArrayBuffer must block auto-free:\n{c2}"
    );
}

#[test]
fn r12_16_buffer_reclaim_blocks_destructuring_and_loop_index_uaf() {
    let src = r#"
export function destructArrayBypass() {
  const u = new Uint8Array(4096);
  let ab;
  for (let i = 0; i < 1; i++) {
    [i] = ["buffer"];
    ab = u[i];
  }
  return ab;
}
export function destructObjBypass() {
  const u = new Uint8Array(4096);
  let ab;
  for (let i = 0; i < 1; i++) {
    ({ k: i } = { k: "buffer" });
    ab = u[i];
  }
  return ab;
}
export function destructDefaultBypass() {
  const u = new Uint8Array(4096);
  let ab;
  for (let i = 0; i < 1; i++) {
    [i = "buffer"] = [];
    ab = u[i];
  }
  return ab;
}
export function forInBypass() {
  const u = new Uint8Array(4096);
  let ab;
  for (let i = 0; i < 1; i++) {
    for (i in { buffer: 1 }) {
      ab = u[i];
    }
  }
  return ab;
}
export function forOfBypass() {
  const u = new Uint8Array(4096);
  let ab;
  for (let i = 0; i < 1; i++) {
    for (i of ["buffer"]) {
      ab = u[i];
    }
  }
  return ab;
}
"#;
    let (code, sites) = run_buffer_reclaim(src);
    assert_eq!(
        sites, 0,
        "R12-16: destructuring / default / for-in / for-of reassignment of loop index MUST block auto-free:\n{code}"
    );
}

// --- R12-17: trmc.rs ---

#[test]
fn r12_17_trmc_rejects_bigint_producing_unary_and_binary_ops() {
    let src = r#"
export function negBigInt(n, b) {
  if (n <= 0) return 0n;
  return (-b) | negBigInt(n - 1, b);
}
export function tildeBigInt(n, b) {
  if (n <= 0) return 0n;
  return (~b) | tildeBigInt(n - 1, b);
}
export function subBigInt(n, b, c) {
  if (n <= 0) return 0n;
  return (b - c) | subBigInt(n - 1, b, c);
}
export function mulBigInt(n, b, c) {
  if (n <= 0) return 0n;
  return (b * c) & mulBigInt(n - 1, b, c);
}
export function shiftBigInt(n, b, c) {
  if (n <= 0) return 0n;
  return (b << c) ^ shiftBigInt(n - 1, b, c);
}
export function safePlusNum(n, b) {
  if (n <= 0) return 0;
  return (+b) | safePlusNum(n - 1, b);
}
export function safeUshrNum(n, b, c) {
  if (n <= 0) return 0;
  return (b >>> c) | safeUshrNum(n - 1, b, c);
}
export function safeNumberCall(n, b) {
  if (n <= 0) return 0;
  return Number(b) | safeNumberCall(n - 1, b);
}
export function safeMathCall(n, b) {
  if (n <= 0) return 0;
  return Math.imul(b, 3) | safeMathCall(n - 1, b);
}
"#;
    let (code, sites) = run_trmc(src);
    assert_eq!(
        sites, 4,
        "R12-17: ONLY guaranteed primitive-number ops (+b, b>>>c, Number(b), Math.imul) may lower; BigInt-capable -b/~b/b-c/b*c/b<<c MUST NOT lower:\n{code}"
    );
    assert!(code.contains("return (-b) | negBigInt(n - 1, b);"), "{code}");
    assert!(code.contains("return (~b) | tildeBigInt(n - 1, b);"), "{code}");
    assert!(code.contains("return (b - c) | subBigInt(n - 1, b, c);"), "{code}");
    assert!(code.contains("return (b * c) & mulBigInt(n - 1, b, c);"), "{code}");
    assert!(code.contains("return (b << c) ^ shiftBigInt(n - 1, b, c);"), "{code}");
}
