use alloyc_air::{
    ObjectEntriesLoop, OptimizePreset, StringDispatchMode, CLOUDFLARE_WORKERD_V8, NODEJS_NODE_V8,
    OVEN_BUN_JSC,
};
use alloyc_mir::apply_text_edits;
use alloyc_opt::{
    buffer_reclaim::run_buffer_reclaim_pass,
    compile_bundle,
    contify::run_contify_pass_for_target,
    cse::run_cse_pass,
    deforest::run_deforest_pass_for_target,
    devirt::{run_devirt_pass, run_devirt_pass_for_target},
    dispatch::run_dispatch_pass,
    licm::run_licm_pass,
    sccp::run_sccp_pass,
    specialize::run_specialize_pass,
    uncurry::run_uncurry_pass_for_target,
    CompileOptions,
};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::process::Command;

fn run_node_mjs(code: &str) -> String {
    let out = Command::new("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(code)
        .output()
        .expect("node must run");
    assert!(
        out.status.success(),
        "node failed:\nSTDOUT: {}\nSTDERR: {}\nCODE:\n{code}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn assert_parses(code: &str) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "emitted JS failed to parse: {:?}\n{code}",
        parsed.diagnostics
    );
}

#[test]
fn tti_profiles_match_four_engine_calibration() {
    let wd = std::hint::black_box(CLOUDFLARE_WORKERD_V8);
    assert_eq!(wd.string_dispatch_mode, StringDispatchMode::MapIntSwitch);
    assert_eq!(wd.string_dispatch_threshold, 16);
    assert_eq!(wd.object_entries_loop, ObjectEntriesLoop::KeysIndexed);
    assert!(wd.prefer_new_array_collect);
    assert!(wd.fuse_join);
    assert!(!wd.contify_non_recursive_closures);
    assert!(!wd.uncurry_small_direct);

    let bun = std::hint::black_box(OVEN_BUN_JSC);
    assert_eq!(bun.string_dispatch_mode, StringDispatchMode::Native);
    assert_eq!(bun.object_entries_loop, ObjectEntriesLoop::ForIn);
    assert!(bun.prefer_new_array_collect);
    assert!(!bun.fuse_join);
    assert!(bun.contify_non_recursive_closures);
    assert!(bun.uncurry_small_direct);
}

#[test]
fn elixir_protocol_consolidate_devirtualizes_static_and_dynamic_handler_maps() {
    let src = r#"
function add(x, y) { return x + y; }
function mul(x, y) { return x * y; }
function sub(x, y) { return x - y; }
const ops = { add: add, mul: mul, sub: sub };
export function runStatic(a, b) {
  return ops.add(a, b) + ops.mul(a, b);
}
export function runDyn(op, a, b) {
  return ops[op](a, b);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_devirt_pass(&parsed.program, src);
    assert_eq!(out.devirtualized_calls, 3, "expected 2 static + 1 dynamic consolidated call");
    let code = apply_text_edits(src, &out.edits);
    assert_parses(&code);
    assert!(code.contains("switch(__k)"), "must consolidate dynamic handler map into switch:\n{code}");

    let driver = r#"
console.log(JSON.stringify([
  runStatic(3, 4),
  runDyn("add", 10, 5),
  runDyn("mul", 10, 5),
  runDyn("sub", 10, 5),
]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{code}\n{driver}"))
    );
}

#[test]
fn gleam_if_chain_lowers_to_native_switch_on_jsc_and_map_on_v8() {
    let src = r#"
export function classify(k) {
  if (k === "a") return 1;
  else if (k === "b") return 2;
  else if (k === "c") return 3;
  else if (k === "d") return 4;
  else if (k === "e") return 5;
  else if (k === "f") return 6;
  else if (k === "g") return 7;
  else if (k === "h") return 8;
  else if (k === "i") return 9;
  else if (k === "j") return 10;
  else if (k === "k") return 11;
  else if (k === "l") return 12;
  else if (k === "m") return 13;
  else if (k === "n") return 14;
  else if (k === "o") return 15;
  else if (k === "p") return 16;
  else return 0;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let jsc = run_dispatch_pass(&parsed.program, src, &OVEN_BUN_JSC);
    assert_eq!(jsc.lowered_sites, 1);
    let jsc_code = apply_text_edits(src, &jsc.edits);
    assert_parses(&jsc_code);
    assert!(jsc_code.contains("switch(k)"), "JSC must emit native switch:\n{jsc_code}");
    assert!(!jsc_code.contains("new Map("), "JSC must not emit Map overhead:\n{jsc_code}");

    let v8 = run_dispatch_pass(&parsed.program, src, &NODEJS_NODE_V8);
    assert_eq!(v8.lowered_sites, 1);
    let v8_code = apply_text_edits(src, &v8.edits);
    assert_parses(&v8_code);
    assert!(v8_code.contains("new Map("), "V8 must emit MapIntSwitch at >=12 arms:\n{v8_code}");

    let driver = r#"console.log(JSON.stringify(["a","f","l","z",123].map(classify)));"#;
    let expected = run_node_mjs(&format!("{src}\n{driver}"));
    assert_eq!(expected, run_node_mjs(&format!("{jsc_code}\n{driver}")));
    assert_eq!(expected, run_node_mjs(&format!("{v8_code}\n{driver}")));
}

#[test]
fn moonbit_contification_and_purescript_uncurry_respect_target_gating() {
    let src = r#"
const add = (a) => (b) => a + b;
export function compute(x, y) {
  const helper = (v) => v * 2 + 1;
  return add(helper(x))(helper(y));
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    // JSC enables non-recursive contification and tiny direct uncurrying
    let ct_jsc = run_contify_pass_for_target(&parsed.program, src, &OVEN_BUN_JSC);
    assert_eq!(ct_jsc.eliminated_closures, 1);
    let uc_jsc = run_uncurry_pass_for_target(&parsed.program, src, &OVEN_BUN_JSC);
    assert_eq!(uc_jsc.uncurried_functions, 1);

    // V8 skips both to avoid V8 TurboFan regression
    let ct_v8 = run_contify_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(ct_v8.eliminated_closures, 0);
    let uc_v8 = run_uncurry_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(uc_v8.uncurried_functions, 0);

    let jsc_code = apply_text_edits(src, &ct_jsc.edits);
    assert_parses(&jsc_code);
    let driver = r#"console.log(JSON.stringify([compute(2, 3), compute(10, -4)]));"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{jsc_code}\n{driver}"))
    );
}

#[test]
fn erlang_beam_ssa_type_and_bs_match_charcode_and_startswith() {
    let src = r#"
export function parse(s) {
  if (typeof s !== "string") return -1;
  const isSlash = s.charAt(0) === "/";
  const isHttp = s.slice(0, 4) === "http";
  const isBang = s.slice(0, 1) === "!";
  const isIdx = s.indexOf("api") === 0;
  return (isSlash ? 1 : 0) + (isHttp ? 2 : 0) + (isBang ? 4 : 0) + (isIdx ? 8 : 0);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_sccp_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    assert_parses(&code);
    assert!(code.contains("s.charCodeAt(0)===47"), "charAt(0)==='/' -> charCodeAt:\n{code}");
    assert!(code.contains("s.charCodeAt(0)===33"), "slice(0,1)==='!' -> charCodeAt:\n{code}");
    assert!(code.contains("s.startsWith(\"http\")"), "slice(0,4) -> startsWith:\n{code}");
    assert!(code.contains("s.startsWith(\"api\")"), "indexOf===0 -> startsWith:\n{code}");

    let driver = r#"console.log(JSON.stringify(["/a", "https://x", "!ok", "api/v1", "", 42].map(parse)));"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{code}\n{driver}"))
    );
}

#[test]
fn llvm_early_cse_and_zig_specialize_and_purescript_hof_hoist_preserve_parity() {
    let src = r#"
function scale(x, mode, bias) {
  if (mode === "fast") return x * 10 + bias;
  return x + bias;
}
export function runAll(arr, a, b) {
  const x = a | 0;
  const y = b | 0;
  const k1 = Math.imul(x, y);
  const k2 = Math.imul(x, y);
  const m1 = k1 + k2;
  const s1 = scale(m1, "fast", 3) + scale(a, "fast", 3);
  let total = s1;
  for (let i = 0; i < 3; i++) {
    const mapped = arr.map((v) => v * 2 + 1);
    total += mapped[0];
  }
  return total;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let cse = run_cse_pass(&parsed.program, src);
    assert!(cse.eliminated_sites >= 1, "CSE should deduplicate Math.imul(x, y)");
    let spec = run_specialize_pass(&parsed.program, src);
    assert!(spec.specialized_clones >= 1, "Zig specialize should specialize scale(_, 10, 3)");
    let licm = run_licm_pass(&parsed.program, src);
    assert!(licm.hoisted_sites >= 1, "PureScript LICM should hoist closed arrow callback");

    let opts = CompileOptions {
        file_path: "test.mjs",
        source_map_json: None,
        target: CLOUDFLARE_WORKERD_V8,
        enable_adapters: false,
        enable_const_fold: true,
        minify: false,
        compute_gzip_stats: false,
    };
    let compiled = compile_bundle(src, &[], &opts).expect("compile_bundle must succeed");
    assert_parses(&compiled.code);

    let driver = r#"console.log(JSON.stringify(runAll([5, 6, 7], 3, 4)));"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{}\n{driver}", compiled.code))
    );
}

#[test]
fn grain_dynamic_buffer_reclaim_and_v8_prealloc_map_preserve_semantics() {
    let src = r#"
export function checksum(w, h) {
  const buf = new Uint8Array(w * h * 4);
  for (let i = 0; i < buf.length; i++) buf[i] = i & 255;
  let sum = 0;
  for (let i = 0; i < buf.length; i++) sum += buf[i];
  return sum;
}
export function doubled(xs) {
  return xs.map((x) => x + 1).map((x) => x * 2);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    let br = run_buffer_reclaim_pass(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(br.auto_free_sites, 1, "dynamic guaranteed-numeric TypedArray must auto-free");
    let br_code = apply_text_edits(src, &br.edits);
    assert_parses(&br_code);
    assert!(
        br_code.contains(".byteLength>=4096"),
        "dynamic buffer reclaim must guard byteLength >= min_bytes:\n{br_code}"
    );

    let df = run_deforest_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(df.compiled_sites, 1);
    let df_code = apply_text_edits(src, &df.edits);
    assert_parses(&df_code);
    assert!(
        df_code.contains("new Array("),
        "V8 map-only pipeline must preallocate with new Array(n):\n{df_code}"
    );

    let driver = r#"
const sparse = [1, , 3];
console.log(JSON.stringify([checksum(32, 32), checksum(4, 4), doubled([1, 2, 3]), 1 in doubled(sparse), doubled(sparse).length]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{br_code}\n{driver}"))
    );
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{df_code}\n{driver}"))
    );
}

#[test]
fn bundled_var_devirt_and_uncurry_respect_tti_gating() {
    // esbuild lowers top-level `const` bindings to `var` in ESM bundles.
    let src = r#"
function add(a, b) { return a + b; }
function mul(a, b) { return a * b; }
var OPS = { add: add, mul: mul };
var curried = (k) => (x) => x * k + 1;
export function run(op, x, y) {
  return OPS.add(x, y) + OPS[op](x, y) + curried(3)(x);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    // JSC (`StringDispatchMode::Native`): consolidates BOTH static OPS.add AND dynamic OPS[op].
    let dv_jsc = run_devirt_pass_for_target(&parsed.program, src, &OVEN_BUN_JSC);
    assert_eq!(dv_jsc.devirtualized_calls, 2);
    let jsc_code = apply_text_edits(src, &dv_jsc.edits);
    assert_parses(&jsc_code);
    assert!(jsc_code.contains("switch(__k)"), "JSC must emit switch dispatcher:\n{jsc_code}");

    // V8 (`StringDispatchMode::MapIntSwitch`): consolidates static OPS.add, keeps dynamic OPS[op].
    let dv_v8 = run_devirt_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(dv_v8.devirtualized_calls, 1);
    let v8_code = apply_text_edits(src, &dv_v8.edits);
    assert_parses(&v8_code);
    assert!(!v8_code.contains("switch(__k)"), "V8 must NOT emit linear string switch for M[k]:\n{v8_code}");
    assert!(v8_code.contains("add(x, y)"), "V8 must still devirtualize static M.add:\n{v8_code}");

    // Uncurry on bundled `var`: JSC uncurries small curried helper; V8 keeps it untouched.
    let uc_jsc = run_uncurry_pass_for_target(&parsed.program, src, &OVEN_BUN_JSC);
    assert_eq!(uc_jsc.uncurried_functions, 1);
    let uc_v8 = run_uncurry_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(uc_v8.uncurried_functions, 0);

    let driver = r#"console.log(JSON.stringify([run("add", 4, 5), run("mul", 4, 5)]));"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{jsc_code}\n{driver}"))
    );
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{v8_code}\n{driver}"))
    );
}

#[test]
fn optimize_preset_size_balanced_speed_differentiate_output() {
    let src = r#"
function formatTag(prefix, x) {
  if (prefix === "fast") {
    return "FAST:" + String(x) + ":" + String(x * 2);
  }
  return prefix + ":" + String(x);
}
export function h1(a, b) {
  const sum = a + b;
  return { kind: "alpha", total: sum * 3 + 1, label: "tag-alpha" };
}
export function h2(a, b) {
  const sum = a + b;
  return { kind: "beta", total: sum * 3 + 1, label: "tag-beta" };
}
export function h3(a, b) {
  const sum = a + b;
  return { kind: "gamma", total: sum * 3 + 1, label: "tag-gamma" };
}
export function h4(a, b) {
  const sum = a + b;
  return { kind: "delta", total: sum * 3 + 1, label: "tag-delta" };
}
export function runFast(n, dyn) {
  return formatTag("fast", n) + "|" + formatTag("other", n) + "|" + formatTag(dyn, n);
}
"#;
    let compile_with = |preset: OptimizePreset| {
        compile_bundle(
            src,
            &[],
            &CompileOptions {
                file_path: "preset.mjs",
                source_map_json: None,
                target: CLOUDFLARE_WORKERD_V8.with_optimize(preset),
                enable_adapters: false,
                enable_const_fold: true,
                minify: true,
                compute_gzip_stats: false,
            },
        )
        .expect("compile should succeed")
    };

    let size_res = compile_with(OptimizePreset::Size);
    let bal_res = compile_with(OptimizePreset::Balanced);
    let speed_res = compile_with(OptimizePreset::Speed);

    assert!(
        size_res.code.len() < speed_res.code.len(),
        "--optimize size ({}) must be strictly smaller than --optimize speed ({}):\nsize:\n{}\nspeed:\n{}",
        size_res.code.len(),
        speed_res.code.len(),
        size_res.code,
        speed_res.code
    );
    assert_ne!(
        size_res.code, bal_res.code,
        "--optimize size and balanced must differ when specialize/fn_merge thresholds apply"
    );
    assert_ne!(
        bal_res.code, speed_res.code,
        "--optimize balanced and speed must differ when fn_merge/inline thresholds apply"
    );

    let driver = r#"console.log(JSON.stringify([h1(2,3), h2(2,3), h3(2,3), h4(2,3), runFast(7, "dyn")]));"#;
    let expected = run_node_mjs(&format!("{src}\n{driver}"));
    for (label, res) in [("size", &size_res), ("balanced", &bal_res), ("speed", &speed_res)] {
        assert_eq!(
            run_node_mjs(&format!("{}\n{driver}", res.code)),
            expected,
            "runtime mismatch under --optimize {label}:\n{}",
            res.code
        );
    }
}

