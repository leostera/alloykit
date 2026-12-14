use alloyc_air::{OptimizePreset, CLOUDFLARE_WORKERD_V8, NODEJS_NODE_V8};
use alloyc_mir::apply_text_edits;
use alloyc_opt::collapse_ns::run_collapse_ns_pass;
use alloyc_opt::lambda_lift::run_lambda_lift_pass;
use alloyc_opt::let_float::run_let_float_pass;
use alloyc_opt::loop_unswitch::run_loop_unswitch_pass;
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
fn collapse_ns_collapses_rollup_frozen_esbuild_export_and_plain_sealed_ns() {
    let src = r#"
function add(a, b) { return a + b; }
function usesThis(x) { return this.offset + x; }
const RollupNs = Object.freeze(Object.defineProperty({ __proto__: null, add, usesThis, get getAdd() { return add; } }, Symbol.toStringTag, { value: "Module" }));
var EsbuildNs = {};
__export(EsbuildNs, { add: () => add });
const SealedNs = { add };
export function run(x, y) {
  return RollupNs.add(x, y) + RollupNs.getAdd(x, y) + RollupNs.usesThis(x) + EsbuildNs.add(x, y) + SealedNs.add(x, y);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_collapse_ns_pass(&parsed.program, src);
    assert_eq!(out.collapsed_sites, 4, "must collapse 4 this-free calls and preserve RollupNs.usesThis");
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("RollupNs.usesThis(x)"), "must preserve this-binding call:\n{code}");
    assert!(!code.contains("RollupNs.add("));
    assert!(!code.contains("EsbuildNs.add("));
    assert!(!code.contains("SealedNs.add("));
}

#[test]
fn collapse_ns_rejects_escaped_plain_ns_and_shadowed_target() {
    let src = r#"
function add(a, b) { return a + b; }
const Escaped = { add };
const Sealed = { add };
export function leak(ext) {
  ext(Escaped);
  return Escaped.add(1, 2);
}
export function shadowed(add) {
  return Sealed.add(1, 2) + add;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_collapse_ns_pass(&parsed.program, src);
    assert_eq!(out.collapsed_sites, 0, "must reject escaped plain ns and shadowed target");
}

#[test]
fn loop_unswitch_clones_ternary_and_if_loops_and_skips_unsafe_or_size_mode() {
    let src = r#"
export function layout(arr, flag, out) {
  for (let i = 0; i < arr.length; i++) {
    out[i] = flag ? arr[i] * 2 : arr[i] + 1;
  }
}
export function unsafeRel(arr, a, b, out) {
  for (let i = 0; i < arr.length; i++) {
    out[i] = a < b ? arr[i] : 0;
  }
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    let out = run_loop_unswitch_pass(&parsed.program, src, &NODEJS_NODE_V8);
    assert_eq!(out.unswitched_loops, 1, "only pure zero-trip-safe `flag` unswitched, not `a < b`");
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("if(flag){"), "expected unswitched branch:\n{code}");
    assert!(code.contains("!0 ? arr[i] * 2 : arr[i] + 1"));
    assert!(code.contains("!1 ? arr[i] * 2 : arr[i] + 1"));

    let size_out = run_loop_unswitch_pass(
        &parsed.program,
        src,
        &NODEJS_NODE_V8.with_optimize(OptimizePreset::Size),
    );
    assert_eq!(size_out.unswitched_loops, 0, "Size preset must not duplicate loops");
}

#[test]
fn lambda_lift_hoists_and_dedups_zero_capture_closures_but_keeps_capturing_ones() {
    let src = r#"
function helper(x) { return x * 2; }
export function render(items, mult) {
  const a = items.map((x) => helper(x) + 1);
  const b = items.map((x) => helper(x) + 1);
  const c = items.map((x) => x * mult);
  const props = { onClick: (ev) => console.log(ev) };
  return [a, b, c, props];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_lambda_lift_pass(&parsed.program, src);
    assert_eq!(out.hoisted_closures, 2, "2 dup HOF callbacks hoisted; escaping object prop & capturing `mult` stay inline for identity soundness");
    assert_eq!(out.deduplicated_closures, 1, "2 identical HOF callbacks deduped into 1");
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    assert!(code.contains("const __ak_ll_0=/* @__PURE__ */ ((x) => helper(x) + 1);"), "unexpected:\n{code}");
    assert!(code.contains("items.map((x) => x * mult)"), "capturing closure must stay inline:\n{code}");
}

#[test]
fn let_float_sinks_allocating_consts_past_early_exit_and_into_single_branch() {
    let src = r#"
export function earlyExit(a, b, fast) {
  const keep = a + 1, cfg = { a, b };
  if (fast) return keep;
  return cfg.a + cfg.b + keep;
}
export function singleBranch(a, b, cond) {
  const pair = [a, b];
  if (cond) {
    return pair[0] + pair[1];
  } else {
    return 0;
  }
}
export function impureInitNotFloated(obj, fast) {
  const v = obj.prop;
  if (fast) return 0;
  return v;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_let_float_pass(&parsed.program, src);
    assert_eq!(out.floated_in_sites, 2, "earlyExit multi-decl + singleBranch; NOT throwing obj.prop");
    let code = apply_text_edits(src, &out.edits);
    parse_ok(&code);
    let idx_if = code.find("if (fast) return keep;").expect("guard present");
    let idx_cfg = code.find("const cfg = { a, b };").expect("cfg sunk after guard");
    assert!(idx_cfg > idx_if, "cfg must sink AFTER early-exit guard:\n{code}");
    assert!(code.contains("if (cond) {const pair = [a, b];"), "pair must sink into then branch:\n{code}");
}

#[test]
fn end_to_end_pipeline_runs_hoisting_and_collapses_unswitched_branches() {
    let src = r#"
function doubleVal(v) { return v * 2; }
const MathNs = Object.freeze(Object.defineProperty({ __proto__: null, doubleVal }, Symbol.toStringTag, { value: "Module" }));
export function process(arr, flag, out) {
  const meta = { count: arr.length };
  if (arr.length === 0) return 0;
  for (let i = 0; i < arr.length; i++) {
    out[i] = flag ? MathNs.doubleVal(arr[i]) : arr[i] + 1;
  }
  return meta.count;
}
"#;
    let res = compile_bundle(
        src,
        &[],
        &CompileOptions {
            file_path: "hoisting_and_unswitch.mjs",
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
    // Rollup frozen namespace collapsed + doubleVal inlined, loop unswitched and folded!
    assert!(!res.code.contains("MathNs"), "frozen ns binding should collapse:\n{}", res.code);
    assert!(res.code.contains("*2"), "collapsed doubleVal should inline into loop:\n{}", res.code);
    assert!(!res.code.contains("?"), "unswitched ternary branches should fold away:\n{}", res.code);
}
