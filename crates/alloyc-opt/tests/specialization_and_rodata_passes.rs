use alloyc_air::{CLOUDFLARE_WORKERD_V8, NODEJS_NODE_V8, OVEN_BUN_JSC};
use alloyc_mir::apply_text_edits;
use alloyc_opt::object_spread::run_object_spread_pass;
use alloyc_opt::regexp_specialize::run_regexp_specialize_pass;
use alloyc_opt::rodata::run_rodata_pass;
use alloyc_opt::sccp::run_sccp_pass;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn parse_ok(code: &str) {
    let alloc = Allocator::default();
    let res = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        res.diagnostics.is_empty(),
        "expected valid JS, got parse errors: {:?}\ncode:\n{code}",
        res.diagnostics
    );
}

#[test]
fn object_spread_fuses_fresh_literal_spread() {
    let src = r#"
export function mk(a, b, c) {
  return { ...{ x: a, y: b }, z: c };
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_object_spread_pass(&parsed.program, src, &NODEJS_NODE_V8);
    assert_eq!(out.fused_fresh_spreads, 1);
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("{x: a,y: b,z: c}"), "unexpected:\n{code}");
}

#[test]
fn object_spread_skips_proto_in_fresh_literal() {
    let src = r#"
export function mk(p, a) {
  return { ...{ __proto__: p, x: a }, y: 1 };
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_object_spread_pass(&parsed.program, src, &NODEJS_NODE_V8);
    assert_eq!(out.fused_fresh_spreads, 0);
}

#[test]
fn object_spread_lifts_conditional_empty_and_logical_and_spreads() {
    let src = r#"
export function a(x, flag, v) {
  return { x, ...(flag ? { extra: v } : {}) };
}
export function b(x, flag, v) {
  return { x, ...(flag && { extra: v }) };
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_object_spread_pass(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(out.lifted_cond_spreads, 2);
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(!code.contains("..."), "expected spreads lifted:\n{code}");
    assert!(code.contains("((flag)?{x,extra: v}:{x})"), "unexpected:\n{code}");
}

#[test]
fn object_spread_skips_conditional_lift_when_outer_prop_impure() {
    let src = r#"
export function a(sideEffect, flag, v) {
  return { x: sideEffect(), ...(flag && { extra: v }) };
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_object_spread_pass(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(out.lifted_cond_spreads, 0);
}

#[test]
fn object_assign_respects_v8_single_source_clone_ic_vs_jsc() {
    let src = r#"
export function one(x, v) {
  const a = { k: x };
  return Object.assign({}, a, { b: v });
}
export function two(x, y) {
  const a = { k: x };
  const b = { m: y };
  return Object.assign({}, a, b);
}
export function unknownSource(s, v) {
  return Object.assign({}, s, { b: v });
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    let v8 = run_object_spread_pass(&parsed.program, src, &NODEJS_NODE_V8);
    assert_eq!(v8.lowered_object_assigns, 1, "V8 lowers 1 proven-plain source Object.assign and rejects unknown/2-source");
    let v8_code = apply_text_edits(src, &v8.edits);
    parse_ok(&v8_code);
    assert!(v8_code.contains("({...(a),b: v})"));
    assert!(v8_code.contains("Object.assign({}, a, b)"));
    assert!(v8_code.contains("Object.assign({}, s, { b: v })"));

    let jsc = run_object_spread_pass(&parsed.program, src, &OVEN_BUN_JSC);
    assert_eq!(jsc.lowered_object_assigns, 2, "JSC lowers 2 proven-plain source Object.assign too");
    let jsc_code = apply_text_edits(src, &jsc.edits);
    parse_ok(&jsc_code);
    assert!(jsc_code.contains("({...(a),...(b)})"));
    assert!(jsc_code.contains("Object.assign({}, s, { b: v })"));
}

#[test]
fn object_spread_expands_known_shape_local_object() {
    let src = r#"
export function f(x, y, z) {
  const base = { a: x, b: y };
  return { ...base, c: z };
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_object_spread_pass(&parsed.program, src, &NODEJS_NODE_V8);
    assert_eq!(out.expanded_known_shapes, 1);
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("a:base.a,b:base.b,c: z"), "unexpected:\n{code}");
}

#[test]
fn regexp_specialize_rewrites_pure_tests_and_guards_unknown_types() {
    let src = r#"
const EXACT = /^application\/json$/;
export function check(s, raw) {
  const a = EXACT.test(s);
  const b = /^https:\/\//.test(String(raw));
  const c = /\.json$/.test(s);
  const d = /^(px|em|rem)$/.test(s);
  const e = /foo/i.test(s);
  const f = /bar/g.test(s);
  const g = String(raw).replace(/old/, "new");
  const h = String(raw).replace(/old/g, "new");
  return [a, b, c, d, e, f, g, h];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_regexp_specialize_pass(&parsed.program, src, &NODEJS_NODE_V8);
    assert_eq!(out.specialized_tests, 4, "exact + prefix + suffix + exactAlt");
    assert_eq!(out.specialized_replaces, 1, "only non-global .replace");
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("typeof s===\"string\"?s===\"application/json\":EXACT.test(s)"));
    assert!(code.contains("(String(raw)).startsWith(\"https://\")"));
    assert!(code.contains("typeof s===\"string\"?s.endsWith(\".json\"):/\\.json$/.test(s)"));
    assert!(code.contains("(s===\"px\"||s===\"em\"||s===\"rem\")"));
    assert!(code.contains("/foo/i.test(s)"));
    assert!(code.contains("/bar/g.test(s)"));
    assert!(code.contains(".replace(\"old\", \"new\")"));
    assert!(code.contains(".replace(/old/g, \"new\")"));
}

#[test]
fn rodata_specializes_inline_includes_and_respects_v8_vs_jsc_set_caps() {
    let src = r#"
const S2 = new Set(["a", "b"]);
const S4 = new Set(["a", "b", "c", "d"]);
const M2 = new Map([["x", 1], ["y", 2]]);
export function run(k) {
  const r1 = ["top", "bottom"].includes(k);
  const r2 = ["a", "b", "c", "d", "e"].includes(k);
  const r3 = S2.has(k);
  const r4 = S4.has(k);
  const r5 = M2.get(k);
  const r6 = ({ ok: 200, nf: 404 })[k];
  return [r1, r2, r3, r4, r5, r6];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    let v8 = run_rodata_pass(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(v8.specialized_lookups, 3, "r1 (inline 2) + r3 (S2) + r5 (M2); NOT S4 on V8");
    assert_eq!(v8.hoisted_sets, 1, "r2 (inline 5) hoisted to Set");
    assert_eq!(v8.hoisted_objects, 1, "r6 inline object hoisted");
    let v8_code = apply_text_edits(src, &v8.edits);
    parse_ok(&v8_code);
    assert!(v8_code.contains("(k===\"top\"||k===\"bottom\")"));
    assert!(v8_code.contains("new Set([\"a\",\"b\",\"c\",\"d\",\"e\"])"));
    assert!(v8_code.contains("S4.has(k)"), "V8 must NOT inline N=4 string Set:\n{v8_code}");
    assert!(v8_code.contains("(k===\"x\"?1:k===\"y\"?2:void 0)"));

    let jsc = run_rodata_pass(&parsed.program, src, &OVEN_BUN_JSC);
    assert_eq!(jsc.specialized_lookups, 4, "JSC inlines S4 too (small_string_set_inline_max=4)");
    let jsc_code = apply_text_edits(src, &jsc.edits);
    parse_ok(&jsc_code);
    assert!(!jsc_code.contains("S4.has(k)"));
}

#[test]
fn sccp_eliminates_flow_and_arithmetic_redundant_nullish_coalesce() {
    let src = r#"
export function compute(raw, x) {
  const a = (x + 1) ?? 0;
  const b = Number(raw) ?? -1;
  const c = raw ?? "fallback";
  const d = c ?? "dead";
  const e = ({ ok: true }) ?? {};
  return [a, b, d, e];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_sccp_pass(&parsed.program, src);
    assert!(out.compiled_sites >= 4, "expected >=4 nullish folds, got {}", out.compiled_sites);
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(!code.contains("?? 0"), "arithmetic ?? 0 must fold:\n{code}");
    assert!(!code.contains("?? -1"), "Number(raw) ?? -1 must fold:\n{code}");
    assert!(!code.contains("?? \"dead\""), "flow-proven non-null c ?? dead must fold:\n{code}");
    assert!(!code.contains("?? {}"), "object literal ?? {{}} must fold:\n{code}");
    assert!(code.contains("raw ?? \"fallback\""), "nullable raw ?? fallback must remain:\n{code}");
}

#[test]
fn end_to_end_pipeline_runs_specialization_and_rodata_cleanly() {
    let src = r#"
export function handler(s, flag, k) {
  const obj = { a: 1, ...(flag ? { b: 2 } : {}) };
  const ok = /^api\//.test(String(s));
  const hit = ["get", "post"].includes(k);
  const score = (obj.a + 1) ?? 0;
  return { obj, ok, hit, score };
}
"#;
    let res = compile_bundle(
        src,
        &[],
        &CompileOptions {
            file_path: "specialization_and_rodata.mjs",
            source_map_json: None,
            minify: true,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle succeeded");
    parse_ok(&res.code);
    assert!(!res.code.contains("..."), "spread should be lifted:\n{}", res.code);
    assert!(
        res.code.contains(".startsWith(\"api/\")") || res.code.contains(".startsWith(`api/`)"),
        "regex should specialize:\n{}",
        res.code
    );
    assert!(!res.code.contains(".includes("), "inline 2-elem includes should specialize:\n{}", res.code);
    assert!(!res.code.contains("??"), "arithmetic ?? should be eliminated:\n{}", res.code);
}
