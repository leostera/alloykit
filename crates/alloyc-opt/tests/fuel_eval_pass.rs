use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::apply_text_edits;
use alloyc_opt::fuel_eval::run_fuel_eval_pass;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn run_fuel(src: &str) -> (String, usize, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let out = run_fuel_eval_pass(&parsed.program, src);
    (apply_text_edits(src, &out.edits), out.compiled_sites, out.comptime_sites)
}

#[test]
fn fuel_eval_evaluates_recursive_functions_and_corecursive_generators() {
    let src = r#"
function fib(n) {
  if (n <= 1) return n;
  return fib(n - 1) + fib(n - 2);
}
function* quicksort(arr) {
  if (arr.length <= 1) {
    yield* arr;
    return;
  }
  const pivot = arr[0];
  const rest = arr.slice(1);
  yield* quicksort(rest.filter((x) => x < pivot));
  yield pivot;
  yield* quicksort(rest.filter((x) => x >= pivot));
}
export const FIB10 = fib(10);
export const SORTED = [...quicksort([9, 3, 7, 1, 8, 2, 5, 4, 6])];
export const TOP3 = quicksort([9, 3, 7, 1, 8, 2, 5, 4, 6]).take(3).toArray();
"#;
    let (out, sites, _) = run_fuel(src);
    assert_eq!(sites, 3, "expected 3 fuel-eval sites:\n{out}");
    assert!(out.contains("export const FIB10 = 55;"), "fib(10) should fold to 55:\n{out}");
    assert!(
        out.contains("export const SORTED = [1,2,3,4,5,6,7,8,9];"),
        "quicksort spread should fold:\n{out}"
    );
    assert!(
        out.contains("export const TOP3 = [1,2,3];"),
        "quicksort.take(3).toArray() should fold:\n{out}"
    );
}

#[test]
fn fuel_eval_evaluates_comptime_and_prunes_import() {
    let src = r#"
import { comptime } from "@alloykit/comptime";
function buildPrimes(limit) {
  const out = [];
  for (let n = 2; n <= limit; n++) {
    let prime = true;
    for (let d = 2; d * d <= n; d++) {
      if (n % d === 0) { prime = false; break; }
    }
    if (prime) out.push(n);
  }
  return out;
}
export const PRIMES = comptime(() => buildPrimes(15));
export const BYTES = comptime(() => new Uint8Array([0xde, 0xad, 0xbe, 0xef]));
export const ALLOWED = comptime(() => new RegExp("^(" + ["GET", "POST"].join("|") + ")$"));
export const NULL_PROTO = comptime(() => { const o = Object.create(null); o.a = 1; return o; });
export const SPARSE = comptime(() => [1, ,]);
"#;
    let (out, _, comptime_sites) = run_fuel(src);
    assert_eq!(comptime_sites, 5, "expected 5 comptime sites:\n{out}");
    assert!(!out.contains("@alloykit/comptime"), "comptime import should be pruned:\n{out}");
    assert!(out.contains("[2,3,5,7,11,13]"), "PRIMES should fold:\n{out}");
    assert!(out.contains("new Uint8Array([222,173,190,239])"), "Uint8Array should fold:\n{out}");
    assert!(out.contains("new RegExp(\"^(GET|POST)$\")"), "RegExp should fold:\n{out}");
    assert!(out.contains("Object.assign(Object.create(null)"), "null proto must be preserved:\n{out}");
    assert!(out.contains("[1,,]"), "trailing sparse hole must be preserved:\n{out}");
}

#[test]
fn fuel_eval_enforces_audit7_soundness_and_fuel_termination() {
    let src = r#"
function comptime(fn) { return fn(); }
function infinite(n) { while (true) { n++; } return n; }
export const DAG = comptime(() => { const s = { x: 1 }; return [s, s]; });
export const INF = infinite(0);
"#;
    let (out, sites, comptime_sites) = run_fuel(src);
    assert_eq!(sites, 0, "DAG alias and infinite loop must abort cleanly:\n{out}");
    assert_eq!(comptime_sites, 0);
    assert!(out.contains("return [s, s]"));
    assert!(out.contains("infinite(0)"));

    // End-to-end compile_bundle with bundled comptime wrapper + minification erases build helper
    let bundled = r#"
function comptime(fn) { return fn(); }
function buildAlphabet() {
  let s = "";
  for (let i = 65; i <= 70; i++) s += String.fromCharCode(i);
  return s;
}
export const ALPHA = comptime(() => buildAlphabet());
"#;
    let res = compile_bundle(
        bundled,
        &[],
        &CompileOptions {
            file_path: "bundle.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");
    assert!(res.code.contains("ABCDEF"), "comptime alphabet should fold:\n{}", res.code);
    assert!(!res.code.contains("buildAlphabet"), "dead build helper should be DCE'd:\n{}", res.code);
    assert!(!res.code.contains("comptime"), "dead comptime wrapper should be DCE'd:\n{}", res.code);
}
