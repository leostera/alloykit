use alloyc_mir::apply_text_edits;
use alloyc_opt::deforest::{run_deforest_pass, run_deforest_pass_for_target};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn run_df(src: &str) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let out = run_deforest_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    // Verify emitted JS always parses cleanly!
    let alloc2 = Allocator::default();
    let parsed2 = Parser::new(&alloc2, &code, SourceType::mjs()).parse();
    assert!(
        parsed2.diagnostics.is_empty(),
        "deforested JS failed to parse: {:?}\n{code}",
        parsed2.diagnostics
    );
    (code, out.compiled_sites)
}

#[test]
fn deforest_fuses_map_filter_reduce_and_guards_array_is_array() {
    let src = r#"
export function sumPosDoubles(xs) {
  return xs.filter((x) => x > 0).map((x) => x * 2).reduce((acc, v) => acc + v, 0);
}
export function countEven(xs) {
  return xs.filter((x) => x % 2 === 0).length;
}
export function firstBig() {
  return [1, 2, 12].map((x) => x + 1).find((x) => x > 10);
}
"#;
    let (out, sites) = run_df(src);
    assert_eq!(sites, 3, "expected 3 fused pipelines:\n{out}");
    assert!(out.contains("Array.isArray("), "must guard with Array.isArray:\n{out}");
    assert!(out.contains("for(let "), "must emit fused for loop:\n{out}");
    assert!(out.contains("in __ak_df"), "must preserve sparse-hole check:\n{out}");
}

#[test]
fn deforest_fuses_object_entries_with_spock_soundness_guards() {
    let src = r#"
export function activeKeys(obj) {
  return Object.entries(obj)
    .filter(([k, v]) => v > 0 && k !== "skip")
    .map(([k, v]) => `${k}:${v}`);
}
export function sumEntries(obj) {
  return Object.entries(obj)
    .filter(([, v]) => v > 0)
    .map(([, v]) => v * 10)
    .reduce((a, b) => a + b, 0);
}
"#;
    let (out, sites) = run_df(src);
    assert_eq!(sites, 2, "expected 2 fused Object.entries pipelines:\n{out}");
    assert!(
        out.contains("typeof __ak_dfe0!==\"object\"||__ak_dfe0===null"),
        "must guard null & non-object per ts_object_entries_fusion.spock:\n{out}"
    );
    assert!(
        out.contains("Object.keys("),
        "V8 target must use Object.keys indexed loop (own enumerable keys, 1.1x-2.0x faster on V8):\n{out}"
    );
    // JSC target uses `for..in` + `Object.prototype.hasOwnProperty.call` (14x-17.5x faster on JSC).
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let jsc_df = run_deforest_pass_for_target(&parsed.program, src, &alloyc_air::OVEN_BUN_JSC);
    let jsc_out = apply_text_edits(src, &jsc_df.edits);
    assert!(
        jsc_out.contains("Object.getOwnPropertyDescriptor("),
        "JSC target must re-check live own enumerable descriptor via Object.getOwnPropertyDescriptor:\n{jsc_out}"
    );
}

#[test]
fn deforest_fuses_math_max_min_spread_with_ieee754_semantics() {
    let src = r#"
export function peak(xs) {
  return Math.max(...xs);
}
export function lowPos(xs) {
  return Math.min(...xs.filter((x) => x > 0).map((x) => x * 2));
}
"#;
    let (out, sites) = run_df(src);
    assert_eq!(sites, 2, "expected 2 fused Math.max/min sites:\n{out}");
    assert!(out.contains("-Infinity") && out.contains("Infinity"), "must preserve empty-array identities:\n{out}");
    assert!(
        out.contains("=NaN") && !out.contains("return NaN"),
        "must propagate sticky NaN & sparse holes without early-breaking before remaining ToNumber coercions (R12-13):\n{out}"
    );
    assert!(out.contains("1/"), "must preserve -0 vs +0 semantics:\n{out}");
}

#[test]
fn deforest_respects_shadowed_builtins_and_never_relowers_fallback() {
    let src = r#"
export function shadowed(xs) {
  const Array = { isArray: () => true };
  return xs.filter((x) => x > 0).map((x) => x + 1);
}
export function shadowedMath(xs) {
  const Math = { max: () => 0 };
  return Math.max(...xs);
}
"#;
    let (out, sites) = run_df(src);
    assert_eq!(sites, 0, "shadowed Array/Math must NOT deforest:\n{out}");

    // Second pass on already-deforested code must be a complete no-op (fixpoint stability!)
    let simple = "export const f = (xs) => xs.filter((x) => x > 0).map((x) => x * 2);";
    let (pass1, s1) = run_df(simple);
    assert_eq!(s1, 1);
    let (_pass2, s2) = run_df(&pass1);
    assert_eq!(s2, 0, "deforest must NEVER re-lower its own fallback branch:\n{pass1}");
}
