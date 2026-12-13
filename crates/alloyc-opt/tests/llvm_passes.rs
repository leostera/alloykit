use alloyc_air::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::apply_text_edits;
use alloyc_opt::arg_promote::run_arg_promote_pass;
use alloyc_opt::deforest::run_deforest_pass;
use alloyc_opt::for_of::run_for_of_pass;
use alloyc_opt::ipsccp::run_ipsccp_pass;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn parse_ok(code: &str) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "emitted JS failed to parse: {:?}\n{code}",
        parsed.diagnostics
    );
}

fn compile_full(src: &str, minify: bool) -> String {
    let res = compile_bundle(
        src,
        &[],
        &CompileOptions {
            file_path: "test.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle failed");
    parse_ok(&res.code);
    res.code
}

#[test]
fn ipsccp_propagates_constant_args_and_prunes_dead_branches() {
    let src = r#"
function compute(x, mode, debug) {
  if (debug) {
    return "DEBUG:" + x;
  }
  if (mode === "fast") {
    return x * 2 + 1;
  }
  return x * 3 + 7;
}
export function run(a, b) {
  return compute(a, "fast", false) + compute(b, "fast", false);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_ipsccp_pass(&parsed.program, src);
    assert_eq!(out.propagated_params, 2);
    let after_ip = apply_text_edits(src, &out.edits);
    parse_ok(&after_ip);

    // Full pipeline folds dead branches and shrinks `compute`!
    let full = compile_full(src, true);
    assert!(
        !full.contains("DEBUG:"),
        "dead debug branch must be eliminated:\n{full}"
    );
    assert!(
        !full.contains("*3"),
        "dead slow mode branch must be eliminated:\n{full}"
    );
}

#[test]
fn ipsccp_respects_shorthand_defaults_mutation_and_escape() {
    let src = r#"
function wrap(flag, x) {
  return { flag, x };
}
function withDefault(x, fallback = 42) {
  return x + fallback;
}
function mutated(n) {
  n = n + 1;
  return n;
}
function escaped(k) {
  return k * 2;
}
export const leak = escaped;
export function run(v) {
  return [wrap(true, v), withDefault(v), mutated(10), escaped(5)];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_ipsccp_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(
        code.contains("flag: true"),
        "shorthand property must expand cleanly:\n{code}"
    );
    assert!(
        code.contains("return x + fallback"),
        "default param with undefined arg must NOT fold to void 0:\n{code}"
    );
    assert!(
        code.contains("n = n + 1"),
        "mutated param must NOT be folded:\n{code}"
    );
    assert!(
        code.contains("return k * 2"),
        "escaped function must NOT be folded:\n{code}"
    );
}

#[test]
fn ipsccp_folds_pure_constant_returning_private_fn() {
    let src = r#"
function version() {
  return 42;
}
export function check(x) {
  return x + version();
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_ipsccp_pass(&parsed.program, src);
    assert_eq!(out.folded_returns, 1);
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("x + (42)"), "expected folded return (42):\n{code}");
}

#[test]
fn ipsccp_parenthesizes_numeric_literal_before_member_access() {
    let src = r#"
function statusCode(d, s) {
  const st = typeof s === "number" ? s : (s && s.status) || 200;
  return d + st;
}
export function run(a, b) {
  return statusCode(a, 201) + statusCode(b, 201);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_ipsccp_pass(&parsed.program, src);
    assert_eq!(out.propagated_params, 1);
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("(201).status"), "must emit valid (201).status:\n{code}");
    let min = compile_full(src, true);
    assert!(!min.is_empty(), "minified output must remain valid:\n{min}");
}

#[test]
fn arg_promote_unboxes_object_destructuring_and_tuple_args() {
    let src = r#"
function area(rect) {
  return rect.w * rect.h + (rect.pad ?? 0);
}
function formatAddr({ host, port = 443 }) {
  return host + ":" + port;
}
function dot2(a, b) {
  return a[0] * b[0] + a[1] * b[1];
}
export function run(x, y, h) {
  const a1 = area({ w: x, h: y, pad: 2 });
  const a2 = area({ w: x + 1, h: y + 1 });
  const u1 = formatAddr({ host: h });
  const u2 = formatAddr({ host: h, port: 8080 });
  const d = dot2([x, y], [3, 4]);
  return [a1, a2, u1, u2, d];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_arg_promote_pass(&parsed.program, src);
    assert_eq!(out.promoted_params, 4, "expected rect + destruct + a + b promoted");
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(!code.contains("rect.w"), "rect.w should be scalarized:\n{code}");
    assert!(!code.contains("{ host, port = 443 }"), "destructured obj should unbox:\n{code}");
    assert!(code.contains("host, port = 443"), "default param preserved:\n{code}");
    assert!(!code.contains("[3, 4]"), "tuple literal should be unpacked:\n{code}");
}

#[test]
fn arg_promote_bails_on_impure_key_reordering_and_proto_keys() {
    let src = r#"
function pair(o) {
  return o.a - o.b;
}
function protoRead(o) {
  return o.toString;
}
export function run(f1, f2) {
  const r1 = pair({ a: f1(), b: f2() });
  const r2 = pair({ b: f2(), a: f1() });
  const p = protoRead({ x: 1 });
  return [r1, r2, p];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_arg_promote_pass(&parsed.program, src);
    assert_eq!(
        out.promoted_params, 0,
        "must bail on impure key reorder & Object.prototype access"
    );
}

#[test]
fn for_of_lowers_proven_typed_array_and_object_keys_but_bails_on_mutation() {
    let src = r#"
export function sumTyped(n, obj) {
  const buf = new Int32Array(n);
  let total = 0;
  for (const v of buf) {
    total += v;
  }
  for (const k of Object.keys(obj)) {
    total += k.length;
  }
  const dyn = [1, 2, 3];
  for (const x of dyn) {
    if (x === 1) dyn.push(4);
    total += x;
  }
  return total;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_for_of_pass(&parsed.program, src);
    assert_eq!(out.lowered_loops, 2, "expected Int32Array + Object.keys lowered, mutated dyn skipped");
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("buf.length"), "Int32Array loop should cache .length:\n{code}");
    assert!(code.contains("for (const x of dyn)"), "mutated array loop must stay for-of:\n{code}");
}

#[test]
fn deforest_caps_new_array_prealloc_at_65536() {
    let src = r#"
export function dbl(xs) {
  return xs.map((x) => x + 1).map((x) => x * 2);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_deforest_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(
        code.contains("<=65536?new Array("),
        "must cap new Array(n) at 65536:\n{code}"
    );
    assert!(
        code.contains(">65536&&"),
        "must preserve sparse trailing length when n > 65536:\n{code}"
    );
}
