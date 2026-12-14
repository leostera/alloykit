use alloyc_air::{OptimizePreset, TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_mir::apply_text_edits;
use alloyc_opt::bag_specialize::run_bag_specialize_pass;
use alloyc_opt::buffer_reclaim::run_buffer_reclaim_pass;
use alloyc_opt::guard_merge::run_guard_merge_pass;
use alloyc_opt::typed_array::run_typed_array_pass;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn parse_and_run_bag(src: &str, target: &TargetProfile) -> (String, usize, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let out = run_bag_specialize_pass(&parsed.program, src, target);
    (
        apply_text_edits(src, &out.edits),
        out.specialized_clones,
        out.rewritten_calls,
    )
}

fn parse_and_run_ta(src: &str) -> (String, usize, usize, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let out = run_typed_array_pass(&parsed.program, src);
    (
        apply_text_edits(src, &out.edits),
        out.copy_loops,
        out.fill_loops,
        out.readonly_subarrays,
    )
}

fn parse_and_run_guard(src: &str) -> (String, usize, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let out = run_guard_merge_pass(&parsed.program, src);
    (
        apply_text_edits(src, &out.edits),
        out.coalesced_opt_chains,
        out.merged_if_guards,
    )
}

fn parse_and_run_reclaim(src: &str, target: &TargetProfile) -> (String, usize, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let out = run_buffer_reclaim_pass(&parsed.program, src, target);
    (
        apply_text_edits(src, &out.edits),
        out.auto_free_sites,
        out.pre_await_drop_sites,
    )
}

#[test]
fn bag_specialize_unpacks_fresh_inline_callback_bag_and_feeds_specialize() {
    let src = r#"
function mapFilterSum(arr, ops) {
  let acc = 0;
  for (let i = 0; i < arr.length; i++) {
    const v = ops.map(arr[i]);
    if (ops.filter(v)) acc += v;
  }
  return acc;
}
export function run(xs) {
  return mapFilterSum(xs, { map: (x) => x * 2, filter: (x) => x > 10 });
}
"#;
    let (out, clones, calls) = parse_and_run_bag(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(clones, 1, "expected 1 unpacked bag clone; out={out}");
    assert_eq!(calls, 1, "expected 1 rewritten call; out={out}");
    assert!(out.contains("__ak_bs0(xs,"), "out={out}");
    assert!(!out.contains("{ map:"), "bag literal should be eliminated; out={out}");

    // Full pipeline: bag_specialize -> specialize -> inline!
    let res = compile_bundle(
        src,
        &[],
        &CompileOptions {
            file_path: "bag.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: false,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle succeeded");
    // Verify valid JS and no bag literal remains!
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &res.code, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "invalid JS:\n{}", res.code);
    assert!(!res.code.contains("{ map:"), "bag should be gone:\n{}", res.code);
}

#[test]
fn bag_specialize_skips_size_preset_and_this_using_callbacks() {
    let src = r#"
function applyOps(x, ops) {
  return ops.run(x);
}
export function run(x) {
  return applyOps(x, { run: function(v) { return this.k + v; }, k: 7 });
}
"#;
    let (_, clones, calls) = parse_and_run_bag(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(clones, 0, "must skip callback using `this`");
    assert_eq!(calls, 0);

    let pure_src = r#"
function applyOps(x, ops) { return ops.run(x); }
export function run(x) { return applyOps(x, { run: (v) => v + 1 }); }
"#;
    let mut size_target = CLOUDFLARE_WORKERD_V8;
    size_target.optimize = OptimizePreset::Size;
    let (_, clones_sz, _) = parse_and_run_bag(pure_src, &size_target);
    assert_eq!(clones_sz, 0, "must skip under OptimizePreset::Size");
}

#[test]
fn typed_array_lowers_copy_fill_and_readonly_subarray() {
    let src = r#"
export function bench(n) {
  const src = new Uint8Array(1024);
  const dst = new Uint8Array(1024);
  for (let i = 0; i < src.length; i++) src[i] = 42;
  for (let i = 0; i < src.length; i++) dst[i] = src[i];
  const view = dst.slice(0, 128);
  let sum = 0;
  for (let i = 0; i < view.length; i++) sum += view[i];
  return sum;
}
"#;
    let (out, copies, fills, subarrays) = parse_and_run_ta(src);
    assert_eq!(fills, 1, "expected fill lowering; out={out}");
    assert_eq!(copies, 1, "expected copy lowering; out={out}");
    assert_eq!(subarrays, 1, "expected readonly subarray lowering; out={out}");
    assert!(out.contains("src.fill(42);"), "out={out}");
    assert!(out.contains("dst.set(src)"), "out={out}");
    assert!(out.contains("dst.subarray(0, 128)"), "out={out}");

    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &out, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "invalid JS:\n{out}");
}

#[test]
fn typed_array_refuses_mutated_parent_or_escaping_slice() {
    let src = r#"
export function unsafeSlice() {
  const dst = new Uint8Array(1024);
  const v1 = dst.slice(0, 128);
  dst[0] = 99;
  const v2 = dst.slice(0, 64);
  return v1[0] + v2.byteLength + (v2[0] = 1);
}
"#;
    let (out, _, _, subarrays) = parse_and_run_ta(src);
    assert_eq!(subarrays, 0, "must NOT lower mutated parent or mutated view; out={out}");
}

#[test]
fn guard_merge_coalesces_bool_chains_literals_and_adjacent_ifs() {
    let src = r#"
export function check(user, flag) {
  if (user?.age && user?.verified) {
    const o = { a: user?.name, b: user?.email, c: 1 };
    let r = 0;
    if (flag) { r += 1; }
    if (flag) { r += 2; }
    return o.a ? r : 0;
  }
  return -1;
}
"#;
    let (out, opt_chains, ifs) = parse_and_run_guard(src);
    assert_eq!(opt_chains, 2, "expected 2 opt-chain merges (bool + literal); out={out}");
    assert_eq!(ifs, 1, "expected 1 adjacent if merge; out={out}");
    assert!(out.contains("(user!=null&&user.age&&user.verified)"), "out={out}");
    assert!(out.contains("user==null?{a:void 0,b:void 0,c:1}:{a:user.name,b:user.email,c:1}"), "out={out}");
    assert!(out.contains("if(flag){r += 1;r += 2;}"), "out={out}");

    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &out, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "invalid JS:\n{out}");
}

#[test]
fn guard_merge_skips_when_first_if_mutates_condition() {
    let src = r#"
export function tricky(flag) {
  let x = 0;
  if (flag) { flag = false; x += 1; }
  if (flag) { x += 2; }
  return x;
}
"#;
    let (out, _, ifs) = parse_and_run_guard(src);
    assert_eq!(ifs, 0, "must NOT merge when first branch mutates `flag`; out={out}");
}

#[test]
fn buffer_reclaim_handles_dynamic_sizes_and_nested_blocks() {
    let src = r#"
export async function handle(cond, n) {
  const sz = n * 4;
  if (cond) {
    const tmp = new Uint8Array(sz);
    tmp[0] = 7;
    const v = tmp[0];
    const big = { payload: v };
    const tag = big.payload + 1;
    const res = await Promise.resolve(tag);
    return res + 1;
  }
  return 0;
}
"#;
    let mut target = CLOUDFLARE_WORKERD_V8;
    target.auto_free_min_bytes = 65536;
    target.pre_await_drop = true;
    let (out, auto_free, pre_await) = parse_and_run_reclaim(src, &target);
    assert!(
        auto_free >= 1 && pre_await >= 1,
        "expected dynamic + nested block auto_free & pre_await_drop; auto_free={auto_free} pre_await={pre_await} out={out}"
    );
    assert!(
        out.contains(".byteLength>=65536") && out.contains(".transfer(0)"),
        "dynamic buffer must have runtime size threshold guard; out={out}"
    );
    assert!(out.contains("big=void 0;"), "must null dead local before await; out={out}");

    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &out, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "invalid JS:\n{out}");
}
