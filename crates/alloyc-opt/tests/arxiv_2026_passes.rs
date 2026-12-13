use alloyc_air::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::apply_text_edits;
use alloyc_opt::deforest::run_deforest_pass;
use alloyc_opt::egraph::run_egraph_pass;
use alloyc_opt::fn_merge::run_fn_merge_pass;
use alloyc_opt::sccp::run_sccp_pass;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn compile_min(code: &str) -> String {
    let res = compile_bundle(
        code,
        &[],
        &CompileOptions {
            file_path: "test.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");
    res.code
}

#[test]
fn sccp_propagates_mutable_let_and_narrows_branch_guards() {
    let src = r#"
export function flow(x, cond) {
  let a = 1;
  const first = a + 2;
  a = 10;
  const second = a + 5;
  let tag = "none";
  if (x === "prod") {
    tag = x === "prod" ? "live" : "dead";
  }
  if (typeof cond === "boolean") {
    if (typeof cond === "string") {
      return "impossible";
    }
  }
  return [first, second, tag];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_sccp_pass(&parsed.program, src);
    let rewritten = apply_text_edits(src, &out.edits);
    assert!(out.compiled_sites >= 4, "expected SCCP edits, got:\n{rewritten}");
    assert!(rewritten.contains("const first = 3;"), "first should fold a=1 -> 3:\n{rewritten}");
    assert!(rewritten.contains("const second = 15;"), "second should fold a=10 -> 15:\n{rewritten}");
    assert!(
        !rewritten.contains("\"impossible\""),
        "typeof refinement should eliminate impossible branch:\n{rewritten}"
    );
}

#[test]
fn sccp_respects_higher_order_closure_writes_and_negative_zero() {
    let src = r#"
export function closureMut(cb) {
  let x = 1;
  cb(() => { x = 2; });
  return x;
}
export function negZeroGuard(z) {
  if (z === 0) {
    return Object.is(z, -0);
  }
  return false;
}
export function numericMemberSafety() {
  let numVal = 42;
  numVal = 7;
  return numVal.toString();
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_sccp_pass(&parsed.program, src);
    let rewritten = apply_text_edits(src, &out.edits);
    // Closure-mutated `x` MUST NOT be folded to `1`!
    assert!(
        rewritten.contains("return x;"),
        "closure-written variable must never be folded:\n{rewritten}"
    );
    // `z === 0` MUST NOT substitute `+0` into `Object.is(z, -0)`!
    assert!(
        rewritten.contains("Object.is(z, -0)"),
        "z === 0 must not erase -0 distinction:\n{rewritten}"
    );
    // `n.toString()` must become `(7).toString()`, NEVER invalid `7.toString()`!
    assert!(
        rewritten.contains("(7).toString()"),
        "numeric literal before dot must be parenthesized:\n{rewritten}"
    );
    let compiled = compile_min(src);
    assert!(!compiled.is_empty());
}

#[test]
fn egraph_simplifies_boolean_absorption_consensus_and_prunes_cycles() {
    let src = r#"
export function logic(a, b, c) {
  const r1 = (a === 1 && b === 2) || (a === 1 && !(b === 2));
  const r2 = !(a === b);
  const r3 = !c ? a : b;
  const r4 = ((a | 0) | 0) & 255 & 15;
  const r5 = (a === 1) ? true : false;
  return [r1, r2, r3, r4, r5];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_egraph_pass(&parsed.program, src);
    let rewritten = apply_text_edits(src, &out.edits);
    assert!(out.rewritten_sites >= 4, "expected >=4 e-graph rewrites:\n{rewritten}");
    assert!(
        out.pruned_dead_enodes > 0,
        "Eclear LocalPrune should prune cyclic e-nodes from symmetric rules"
    );
    assert!(rewritten.contains("const r1 = a===1;"), "consensus rule:\n{rewritten}");
    assert!(rewritten.contains("a!==b"), "negated eq:\n{rewritten}");
    assert!(rewritten.contains("const r3 = c?b:a;"), "flipped ternary:\n{rewritten}");
    assert!(rewritten.contains("const r5 = a===1;"), "bool ternary:\n{rewritten}");
    // Bitwise mask folding: ((a | 0) | 0) & 255 & 15 -> (a|0)&15 or a&15
    assert!(
        rewritten.contains("&15"),
        "bitwise mask reassociation:\n{rewritten}"
    );
}

#[test]
fn fn_merge_outlines_parameterized_duplicates_and_preserves_syntax() {
    let src = r#"
export function validateAdmin(input, ctx) {
  if (!input || typeof input !== "object") return { ok: false, role: "admin", code: 401 };
  const name = String(input.name || "").trim();
  if (name.length < 3) return { ok: false, role: "admin", code: 400 };
  return { ok: true, role: "admin", user: name, tenant: ctx.tenant };
}
export function validateEditor(input, ctx) {
  if (!input || typeof input !== "object") return { ok: false, role: "editor", code: 401 };
  const name = String(input.name || "").trim();
  if (name.length < 3) return { ok: false, role: "editor", code: 400 };
  return { ok: true, role: "editor", user: name, tenant: ctx.tenant };
}
export function validateViewer(input, ctx) {
  if (!input || typeof input !== "object") return { ok: false, role: "viewer", code: 401 };
  const name = String(input.name || "").trim();
  if (name.length < 3) return { ok: false, role: "viewer", code: 400 };
  return { ok: true, role: "viewer", user: name, tenant: ctx.tenant };
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_fn_merge_pass(&parsed.program, src);
    let rewritten = apply_text_edits(src, &out.edits);
    assert_eq!(out.merged_functions, 3, "all 3 validators should merge:\n{rewritten}");
    assert_eq!(out.helper_count, 1, "should emit 1 shared helper:\n{rewritten}");
    assert!(out.estimated_bytes_saved > 100, "should save substantial bytes");
    // Distinct exported wrappers remain (preserving identity, .name, .length)
    assert!(rewritten.contains("export function validateAdmin(input, ctx) {return __ak_m0("));
    assert!(rewritten.contains("export function validateEditor(input, ctx) {return __ak_m0("));
    assert!(rewritten.contains("export function validateViewer(input, ctx) {return __ak_m0("));
    // Verify merged output parses & compiles cleanly!
    let compiled = compile_min(src);
    assert!(compiled.len() < src.len());
}

#[test]
fn deforest_fuses_flatmap_literal_zero_alloc_and_dynamic_fallback() {
    let src = r#"
export function expandAndFilter(xs) {
  return xs.flatMap((x) => [x, x * 2]).filter((y) => y > 3);
}
export function expandDynamic(xs) {
  return xs.flatMap((x) => x).filter((y) => y > 0);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_deforest_pass(&parsed.program, src);
    let rewritten = apply_text_edits(src, &out.edits);
    assert_eq!(out.compiled_sites, 2, "both flatMap pipelines should fuse:\n{rewritten}");
    assert!(
        rewritten.contains("__ak_dffj0_0===0?(x):(x * 2)"),
        "literal flatMap should unroll elements without inner array allocation:\n{rewritten}"
    );
    assert!(
        rewritten.contains("Array.isArray"),
        "dynamic flatMap must check Array.isArray:\n{rewritten}"
    );
}

#[test]
fn deforest_join_is_target_gated_v8_only_and_preserves_spec() {
    let src = r#"
export function fmt(xs) {
  return xs.map((x) => x * 2).filter((y) => y > 10).join(",");
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let v8_out = alloyc_opt::deforest::run_deforest_pass_for_target(
        &parsed.program,
        src,
        &alloyc_air::CLOUDFLARE_WORKERD_V8,
    );
    let v8_code = apply_text_edits(src, &v8_out.edits);
    assert_eq!(v8_out.compiled_sites, 1, "V8 should fuse .join():\n{v8_code}");
    assert!(
        v8_code.contains("==null?\"\":`") && v8_code.contains("return __ak_dfo0;})(xs)"),
        "V8 fused .join() must fuse terminal join with spec-exact nullish/ToString template:\n{v8_code}"
    );

    let jsc_out = alloyc_opt::deforest::run_deforest_pass_for_target(
        &parsed.program,
        src,
        &alloyc_air::OVEN_BUN_JSC,
    );
    let jsc_code = apply_text_edits(src, &jsc_out.edits);
    assert!(
        jsc_code.contains(".join(\",\")"),
        "JSC/Bun must preserve native C++ .join() (only fuse inner map.filter):\n{jsc_code}"
    );
}

#[test]
fn egraph_seeds_local_const_bool_and_int32_facts_without_tdz_unsoundness() {
    let src = r#"
export function bitAndBool(a, b) {
  const x = a | 0;
  const p = a > 0;
  const r1 = (x ^ x) | (x & -1);
  const r2 = (p && !p) || (!p ? b : a);
  return [r1, r2];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_egraph_pass(&parsed.program, src);
    let rewritten = apply_text_edits(src, &out.edits);
    assert!(
        rewritten.contains("const r1 = x;"),
        "const int32 x should fold (x ^ x) | (x & -1) -> x:\n{rewritten}"
    );
    assert!(
        rewritten.contains("const r2 = (p?a:b);") || rewritten.contains("const r2 = p?a:b;"),
        "const bool p should fold (p && !p) || (!p ? b : a) -> (p?a:b):\n{rewritten}"
    );
}

#[test]
#[ignore]
fn ablation_excalidraw_chunks() {
    use std::fs;
    use std::path::Path;
    use std::time::Instant;

    let dir = Path::new("../../.cache/bench-apps/excalidraw/excalidraw-app/build/assets");
    assert!(dir.exists(), "excalidraw build assets missing");
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("js"))
        .collect();
    files.sort();

    let (mut sccp_sites, mut sccp_delta, mut sccp_ms) = (0usize, 0isize, 0.0f64);
    let (mut eg_sites, mut eg_pruned, mut eg_delta, mut eg_ms) = (0usize, 0usize, 0isize, 0.0f64);
    let (mut fm_merged, mut fm_helpers, mut fm_delta, mut fm_ms) = (0usize, 0usize, 0isize, 0.0f64);
    let (mut df_sites, mut df_delta, mut df_ms) = (0usize, 0isize, 0.0f64);

    for path in &files {
        let code = fs::read_to_string(path).unwrap();
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &code, SourceType::mjs()).parse();

        let t = Instant::now();
        let sc = run_sccp_pass(&parsed.program, &code);
        sccp_ms += t.elapsed().as_secs_f64() * 1000.0;
        sccp_sites += sc.compiled_sites;
        if !sc.edits.is_empty() {
            let after = apply_text_edits(&code, &sc.edits);
            sccp_delta += after.len() as isize - code.len() as isize;
        }

        let t = Instant::now();
        let eg = run_egraph_pass(&parsed.program, &code);
        eg_ms += t.elapsed().as_secs_f64() * 1000.0;
        eg_sites += eg.rewritten_sites;
        eg_pruned += eg.pruned_dead_enodes;
        if !eg.edits.is_empty() {
            let after = apply_text_edits(&code, &eg.edits);
            eg_delta += after.len() as isize - code.len() as isize;
        }

        let t = Instant::now();
        let fm = run_fn_merge_pass(&parsed.program, &code);
        fm_ms += t.elapsed().as_secs_f64() * 1000.0;
        fm_merged += fm.merged_functions;
        fm_helpers += fm.helper_count;
        if !fm.edits.is_empty() {
            let after = apply_text_edits(&code, &fm.edits);
            fm_delta += after.len() as isize - code.len() as isize;
        }

        let t = Instant::now();
        let df = run_deforest_pass(&parsed.program, &code);
        df_ms += t.elapsed().as_secs_f64() * 1000.0;
        df_sites += df.compiled_sites;
        if !df.edits.is_empty() {
            let after = apply_text_edits(&code, &df.edits);
            df_delta += after.len() as isize - code.len() as isize;
        }
    }

    println!("=== Excalidraw 82-chunk (5.36 MB) Per-Pass Ablation ===");
    println!("1. SCCP (JSIR + SSA-no-dom): sites={sccp_sites}, raw_delta={sccp_delta:+} B, time={sccp_ms:.2} ms");
    println!("2. E-Graph + Eclear        : sites={eg_sites}, pruned_cyclic_enodes={eg_pruned}, raw_delta={eg_delta:+} B, time={eg_ms:.2} ms");
    println!("3. FnMerge (GraphDecomp)   : merged_fns={fm_merged}, helpers={fm_helpers}, raw_delta={fm_delta:+} B, time={fm_ms:.2} ms");
    println!("4. Deforest (incl flatMap) : sites={df_sites}, raw_delta={df_delta:+} B, time={df_ms:.2} ms");
}
