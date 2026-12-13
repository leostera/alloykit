use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, OVEN_BUN_JSC};
use alloyc_mir::apply_text_edits;
use alloyc_opt::buffer_reclaim::run_buffer_reclaim_pass;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn run_br(src: &str, target: &alloyc_air::TargetProfile) -> (String, usize, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let out = run_buffer_reclaim_pass(&parsed.program, src, target);
    let code = apply_text_edits(src, &out.edits);
    let alloc2 = Allocator::default();
    let parsed2 = Parser::new(&alloc2, &code, SourceType::mjs()).parse();
    assert!(
        parsed2.diagnostics.is_empty(),
        "buffer_reclaim emitted invalid JS: {:?}\n{code}",
        parsed2.diagnostics
    );
    (code, out.auto_free_sites, out.pre_await_drop_sites)
}

#[test]
fn buffer_reclaim_respects_target_profile_thresholds_and_pre_await_drop() {
    let src = r#"
export async function processPayload(fetchFn) {
  const scratch = new Uint8Array(4096);
  for (let i = 0; i < 16; i++) {
    scratch[i] = i;
  }
  let sum = scratch[0] + scratch[1];
  const parsed = JSON.parse('{"a":1}');
  const tag = parsed.a;
  const resp = await fetchFn(tag);
  return sum + resp;
}
"#;
    // V8 / workerd: auto_free_min_bytes=4096, pre_await_drop=true
    let (v8_code, v8_free, v8_drop) = run_br(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(v8_free, 1, "4096B scratch buffer should auto-free on workerd V8:\n{v8_code}");
    assert!(v8_code.contains(".transfer(0)"), "must emit ES2024 .transfer(0):\n{v8_code}");
    assert_eq!(v8_drop, 1, "dead `parsed` payload before await should drop on workerd V8:\n{v8_code}");
    assert!(v8_code.contains("parsed=void 0;"), "must insert pre-await drop:\n{v8_code}");

    // Bun / JSC: auto_free_min_bytes=8192 (4096 < 8192!), pre_await_drop=false!
    let (jsc_code, jsc_free, jsc_drop) = run_br(src, &OVEN_BUN_JSC);
    assert_eq!(jsc_free, 0, "4096B buffer must NOT auto-free on Bun JSC (min 8192):\n{jsc_code}");
    assert_eq!(jsc_drop, 0, "pre_await_drop must stay disabled on Bun JSC:\n{jsc_code}");
}

#[test]
fn buffer_reclaim_enforces_audit8_and_audit9_spock_invariants() {
    let src = r#"
// A8-1: Bracket string/dynamic escape MUST NOT auto-free!
export function bracketBuffer() {
  const u = new Uint8Array(4096);
  const ab = u["buffer"];
  return ab.byteLength;
}
export function dynamicKey(k) {
  const u = new Uint8Array(4096);
  return u[k];
}
// A8-2: cfg.length could hold a caller ArrayBuffer — MUST NOT auto-free!
export function hostileLength(cfg) {
  const u = new Uint8Array(cfg.length);
  u[0] = 42;
  return u[0];
}
// Self-returning TypedArray methods (`fill`/`reverse`/`sort`/`copyWithin`) whose
// return value is captured (`const alias = u.fill(4)`) MUST NOT auto-free!
export function escapedFillReturn() {
  const u = new Uint8Array(4096);
  const alias = u.fill(4);
  return alias;
}
// A9-5 (GUARD_CONST_MUT): const reassignment must NOT rewrite const -> let!
export async function mutatedConstPreAwait(fetchFn) {
  const payload = JSON.parse('{"x":1}');
  payload = null;
  await fetchFn();
  return 1;
}
// GUARD_CLOSURE: closure-captured local must NOT be dropped before await!
export async function closureCaptured(fetchFn) {
  const payload = JSON.parse('{"x":1}');
  const read = () => payload.x;
  await fetchFn();
  return read();
}
// GUARD_LIVENESS: local read after await must NOT be dropped!
export async function liveAfterAwait(fetchFn) {
  const payload = JSON.parse('{"x":1}');
  await fetchFn();
  return payload.x;
}
"#;
    let (code, free_sites, drop_sites) = run_br(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(free_sites, 0, "Audit #8 A8-1/A8-2 cases must NOT auto-free:\n{code}");
    assert_eq!(drop_sites, 0, "Audit #9 A9-5 & Spock pre-await guards must block all 3 drops:\n{code}");
}

#[test]
fn sroa_plus_buffer_reclaim_never_leaves_dangling_void_0_drop() {
    // Repro from 7315db7c (Bug 1): when an object literal is dead before `await` AND eligible for
    // SROA, running SROA and buffer_reclaim in the same AST batch dropped `const -> let` while
    // keeping `obj = void 0;`, throwing `ReferenceError: obj is not defined` in strict-mode ESM!
    let src = r#"
export async function run(x, finish) {
  const obj = { a: Math.max(0, x - 1), b: Math.max(0, x - 2) };
  const payload = [obj.a, obj.b];
  await finish(payload);
  return payload;
}
"#;
    let res = alloyc_opt::compile_bundle(
        src,
        &[],
        &alloyc_opt::CompileOptions {
            file_path: "bundle.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: false,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");

    assert!(
        !res.code.contains("obj=void 0") && !res.code.contains("obj = void 0"),
        "SROA-eliminated binding `obj` must NEVER leave a dangling `obj = void 0;`:
{}",
        res.code
    );
    assert!(
        res.code.contains("__ak_sr0"),
        "expected SROA to scalarize `obj` cleanly:
{}",
        res.code
    );
}
