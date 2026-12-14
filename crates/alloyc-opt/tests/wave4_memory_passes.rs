use alloyc_air::{TargetProfile, CLOUDFLARE_WORKERD_V8, OVEN_BUN_JSC};
use alloyc_mir::apply_text_edits;
use alloyc_opt::buffer_reclaim::run_buffer_reclaim_pass;
use alloyc_opt::capture_project::run_capture_project_pass;
use alloyc_opt::const_pool::run_const_pool_pass;
use alloyc_opt::context_split::run_context_split_pass;
use alloyc_opt::lazy_rodata::run_lazy_rodata_pass;
use alloyc_opt::shape_opt::run_shape_opt_pass;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn assert_valid_js(code: &str) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "invalid JS emitted:\n{code}\ndiagnostics: {:?}",
        parsed.diagnostics
    );
}

fn run_reclaim(src: &str, target: &TargetProfile) -> (String, usize, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty());
    let out = run_buffer_reclaim_pass(&parsed.program, src, target);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);
    (code, out.auto_free_sites, out.pre_await_drop_sites)
}

#[test]
fn buffer_reclaim_trims_dead_async_params_on_v8_and_jsc_and_respects_try_catch() {
    let src = r#"
export async function processReq(bigPayload, liveInCatch, fetcher) {
  try {
    const id = bigPayload.id, meta = { k: bigPayload.tag };
    const key = meta.k + id;
    const res = await fetcher(key);
    return res;
  } catch (err) {
    return liveInCatch.fallback;
  }
}
"#;
    // On V8/workerd: BOTH `bigPayload` (param) AND `meta` (multi-decl local!) drop before `await`!
    // `liveInCatch` MUST NOT be dropped because `catch` reads it!
    let (v8_out, _, v8_drops) = run_reclaim(src, &CLOUDFLARE_WORKERD_V8);
    assert!(
        v8_drops >= 2,
        "expected >=2 drops (param + multi-decl local) on V8; drops={v8_drops}\n{v8_out}"
    );
    assert!(v8_out.contains("bigPayload=void 0;"), "{v8_out}");
    assert!(v8_out.contains("meta=void 0;"), "{v8_out}");
    assert!(
        !v8_out.contains("liveInCatch=void 0;"),
        "must NOT drop param referenced in catch!\n{v8_out}"
    );

    // On Bun/JSC (`pre_await_drop: false`, `pre_await_drop_params: true`):
    // `bigPayload` (param) MUST still drop (JSC leaks async params even after 3k JIT warmups!),
    // while local `meta` is NOT rewritten `const -> let`!
    let (jsc_out, _, jsc_drops) = run_reclaim(src, &OVEN_BUN_JSC);
    assert_eq!(
        jsc_drops, 1,
        "expected exactly 1 param drop on JSC; drops={jsc_drops}\n{jsc_out}"
    );
    assert!(jsc_out.contains("bigPayload=void 0;"), "{jsc_out}");
    assert!(!jsc_out.contains("meta=void 0;"), "{jsc_out}");
}

#[test]
fn buffer_reclaim_skips_async_params_when_arguments_or_closure_captures() {
    let src = r#"
export async function withArgs(big, p) {
  const n = arguments.length + big.id;
  const r = await p(n);
  return r;
}
export async function withClosure(big, p) {
  const fn = () => big.id;
  const r = await p();
  return r + fn();
}
"#;
    let (out, _, drops) = run_reclaim(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(drops, 0, "must NOT drop params when `arguments` or closure captures them:\n{out}");
}

#[test]
fn capture_project_extracts_plain_and_json_fields_before_closure_and_bails_on_mutations() {
    let src = r#"
export function makeHandler(raw, promise) {
  const big = JSON.parse(raw);
  const tag = big.tag;
  return promise.then((v) => v + big.id + big.code + tag);
}
export function makeFromLit(x) {
  const obj = { id: x, huge: new Array(1000) };
  return (y) => y + obj.id;
}
export function unsafeMutated(x) {
  const obj = { id: x, huge: [1, 2, 3] };
  const fn = (y) => y + obj.id;
  obj.id = 999;
  return fn;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_capture_project_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);

    assert_eq!(
        out.projected_closures, 2,
        "expected 2 projected closures (JSON + literal, skipping mutated); code:\n{code}"
    );
    assert!(code.contains("=big.code") && code.contains("=big.id"), "{code}");
    assert!(code.contains("=obj.id"), "{code}");
    // Verify `unsafeMutated` was NOT touched
    let unsafe_part = code.split("unsafeMutated").nth(1).unwrap();
    assert!(unsafe_part.contains("y + obj.id"), "mutated obj must not project:\n{unsafe_part}");
}

#[test]
fn context_split_isolates_escaping_closure_via_deduped_factory() {
    let src = r#"
export function setup(i) {
  const bigPayload = { data: new Array(1000).fill(i), tag: "abc" };
  const tagLen = bigPayload.tag.length;
  const shortSum = [1, 2, 3].map((x) => x + bigPayload.data.length);
  return () => tagLen + shortSum.length;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_context_split_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);

    assert_eq!(out.split_closures, 1, "expected 1 split closure:\n{code}");
    assert_eq!(out.factories_hoisted, 1, "expected 1 factory:\n{code}");
    assert!(code.contains("__ak_cs_0(shortSum,tagLen)"), "{code}");
    assert!(code.contains("const __ak_cs_0=(shortSum,tagLen)=>"), "{code}");
}

#[test]
fn lazy_rodata_uses_lazy_lit_on_v8_and_lazy_json_on_jsc_and_skips_eager_reads() {
    let big_entries: String = (0..120)
        .map(|i| format!("k{i}:\"value_{i}_padding_text\""))
        .collect::<Vec<_>>()
        .join(",");
    let src = format!(
        r#"
const BIG_TABLE = {{{big_entries}}};
const EAGER_TABLE = {{{big_entries}}};
export const eagerVal = EAGER_TABLE.k0;
export function lookup(k) {{
  return BIG_TABLE[k];
}}
export function wrap() {{
  return {{ BIG_TABLE }};
}}
"#
    );

    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &src, SourceType::mjs()).parse();

    // V8/workerd: `lazy_lit` (no JSON.parse!)
    let v8_res = run_lazy_rodata_pass(&parsed.program, &src, &CLOUDFLARE_WORKERD_V8);
    let v8_code = apply_text_edits(&src, &v8_res.edits);
    assert_valid_js(&v8_code);
    assert_eq!(v8_res.deferred_literals, 1, "only BIG_TABLE should defer (EAGER_TABLE read at top level)");
    assert_eq!(v8_res.rewritten_reads, 2);
    assert!(v8_code.contains("function __ak_lg0(){return __ak_ld0??={k0:"), "{v8_code}");
    assert!(!v8_code.contains("JSON.parse"), "V8 must use lazy_lit, not JSON.parse!");
    assert!(v8_code.contains("BIG_TABLE:__ak_lg0()"), "shorthand prop must expand cleanly!");

    // JSC/Bun: `lazy_json` (`JSON.parse(...)`)
    let jsc_res = run_lazy_rodata_pass(&parsed.program, &src, &OVEN_BUN_JSC);
    let jsc_code = apply_text_edits(&src, &jsc_res.edits);
    assert_valid_js(&jsc_code);
    assert_eq!(jsc_res.deferred_literals, 1);
    assert!(jsc_code.contains("JSON.parse("), "JSC must emit lazy JSON.parse!\n{jsc_code}");
}

#[test]
fn const_pool_dedups_stateless_regexes_and_long_strings_but_skips_stateful_g_y() {
    let src = r#"
export function parseA(s) {
  const a = /^[A-Z][a-z0-9_]+$/.test(s);
  const b = /foo/g.exec(s);
  return a && b ? "this is a long repeated error message template for pooling" : "";
}
export function parseB(s) {
  const a = /^[A-Z][a-z0-9_]+$/.test(s);
  const b = /foo/g.exec(s);
  return a && b ? "this is a long repeated error message template for pooling" : "";
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_const_pool_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);

    assert_eq!(out.pooled_regexes, 1, "should pool stateless regex once:\n{code}");
    assert_eq!(out.pooled_strings, 1, "should pool long string once:\n{code}");
    assert!(code.contains("__ak_rx0=/^[A-Z][a-z0-9_]+$/"), "{code}");
    assert!(code.contains("__ak_sp0=\"this is a long repeated error message template for pooling\""), "{code}");
    // Stateful `/foo/g` MUST remain inline at both sites!
    assert_eq!(code.matches("/foo/g").count(), 2, "stateful /g regex must NEVER be pooled!\n{code}");
}

#[test]
fn shape_opt_rewrites_non_enumerated_delete_on_v8_and_skips_jsc_or_enumerated() {
    let src = r#"
export function fast(x) {
  const o = { a: x, b: 2, c: 3 };
  delete o.b;
  return o.a + o.c;
}
export function enumerated(x) {
  const o = { a: x, b: 2 };
  delete o.b;
  return Object.keys(o).length;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    let v8_res = run_shape_opt_pass(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    let v8_code = apply_text_edits(src, &v8_res.edits);
    assert_valid_js(&v8_code);
    assert_eq!(v8_res.deletes_eliminated, 1, "only non-enumerated delete should rewrite:\n{v8_code}");
    assert!(v8_code.contains("o.b=void 0;"), "{v8_code}");
    let enum_part = v8_code.split("enumerated").nth(1).unwrap();
    assert!(enum_part.contains("delete o.b;"), "enumerated obj must keep delete:\n{enum_part}");

    // JSC disables delete -> void 0
    let jsc_res = run_shape_opt_pass(&parsed.program, src, &OVEN_BUN_JSC);
    assert_eq!(jsc_res.deletes_eliminated, 0, "JSC must disable shape_opt delete rewrite");
}

#[test]
fn end_to_end_pipeline_chains_capture_project_context_split_and_buffer_reclaim() {
    let src = r#"
export async function handle(raw, fetchFn) {
  const big = JSON.parse(raw);
  const tag = big.tag;
  const helperSum = [1, 2, 3].map((x) => x + big.tag.length);
  const res = await fetchFn(tag);
  return (v) => v + big.id + res + helperSum.length;
}
"#;
    let res = compile_bundle(
        src,
        &[],
        &CompileOptions {
            file_path: "mem.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: false,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle succeeded");
    assert_valid_js(&res.code);
    // `capture_project` projects `big.id` AND `buffer_reclaim` trims `raw` before `await`!
    assert!(res.code.contains("raw=void 0;"), "dead async param must drop:\n{}", res.code);
    assert!(res.code.contains("=big.id"), "capture_project must project big.id:\n{}", res.code);
}

#[test]
fn context_split_guards_grandparent_block_locals_and_minified_return() {
    let src = r#"
export function outer(c) {
  return function inner(idx, params) {
    const big = new Uint8Array(65536);
    const touch = () => big.byteLength;
    globalThis.__t = touch;
    return (res) => { c.idx = idx; c.p = params; return res; };
  };
}
export function withBlock(flag) {
  const big = new Uint8Array(65536);
  const touch = () => big.byteLength;
  globalThis.__t2 = touch;
  if (flag) {
    const k = 42;
    return () => k;
  }
  return () => 0;
}
export function minRet(a, b) {
  const big = new Uint8Array(65536);
  const hold = () => big.byteLength;
  globalThis.__h = hold;
  return(x)=>x+a+b;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_context_split_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    assert_valid_js(&code);
    assert!(
        !code.contains("return__ak_cs"),
        "minified return(x)=>... must keep space before factory call:\n{code}"
    );
    assert!(
        code.contains("return __ak_cs_"),
        "minRet should still split safely with leading space:\n{code}"
    );
    for line in code.lines() {
        if line.contains("__ak_cs_") && line.contains("const ") {
            assert!(
                !line.contains("c.idx") && !line.contains("=> k"),
                "hoisted factory must never capture grandparent or block-local vars:\n{line}"
            );
        }
    }
}
