use alloyc_mir::apply_text_edits;
use alloyc_opt::inline::run_inline_pass;
use alloyc_air::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY};
use alloyc_opt::licm::{run_licm_pass, run_licm_pass_for_target};
use alloyc_opt::trmc::run_trmc_pass;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn parse_and_verify(code: &str) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "emitted JS failed to parse: {:?}\n{code}",
        parsed.diagnostics
    );
}

#[test]
fn inline_handles_pure_calls_and_blocks_cbv_and_hygiene_hazards() {
    let src = r#"
const double = (x) => x * 2;
const K = 10;
const addK = (n) => n + K;
function pickLeft(cond, fallback) { return cond ? 0 : fallback; }
function revSub(a, b) { return b - a; }

export function ok(v) {
  return double(v) + addK(5);
}
export function lexicalHygiene() {
  const K = 999;
  return addK(5) + (K - 999);
}
export function cbvGuards() {
  let count = 0;
  const r1 = pickLeft(true, ++count);
  let x = 2;
  const r2 = revSub(x++, x * 10);
  return { r1, count, r2 };
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_inline_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    parse_and_verify(&code);

    assert_eq!(out.compiled_sites, 2, "only ok's double(v) and addK(5) should inline:\n{code}");
    assert!(code.contains("((v) * 2)"), "double(v) should inline:\n{code}");
    assert!(code.contains("const K = 999;\n  return addK(5)"), "shadowed K must block addK inlining:\n{code}");
    assert!(code.contains("pickLeft(true, ++count)"), "CBV short-circuit drop must be blocked:\n{code}");
    assert!(code.contains("revSub(x++, x * 10)"), "CBV arg reordering must be blocked:\n{code}");
}

#[test]
fn trmc_lowers_tco_array_cons_const_add_and_bitwise_safely() {
    let src = r#"
export function sumTail(n, acc) {
  if (n <= 0) return acc;
  return sumTail(n - 1, acc + n);
}
export function rangeCons(n) {
  if (n <= 0) return [];
  return [n, ...rangeCons(n - 1)];
}
export function countSteps(n) {
  if (n <= 0) return 0;
  return 1 + countSteps(n - 1);
}
export function orBits(n) {
  if (n <= 0) return 0;
  return (1 << (n % 20)) | orBits(n - 1);
}
export function fibNonTail(n) {
  if (n <= 1) return n;
  return fibNonTail(n - 1) + fibNonTail(n - 2);
}
export function closureCapturesParam(n, acc) {
  if (n <= 0) return acc;
  acc.push(() => n);
  return closureCapturesParam(n - 1, acc);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_trmc_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    parse_and_verify(&code);

    assert_eq!(out.compiled_sites, 4, "expected 4 TCO/TRMC functions lowered:\n{code}");
    assert!(code.contains("while(true)"), "must emit while(true) loop:\n{code}");
    assert!(code.contains("for(const "), "array cons TRMC must spread iterable base via for..of:\n{code}");
    assert!(code.contains("Number.isSafeInteger"), "const-add TRMC must guard float64 precision:\n{code}");
    assert!(code.contains("fibNonTail(n - 1) + fibNonTail(n - 2)"), "non-tail fib must stay recursive:\n{code}");
    assert!(
        code.contains("return closureCapturesParam(n - 1, acc)"),
        "closure capturing loop param must NOT be lowered:\n{code}"
    );
}

#[test]
fn licm_hoists_and_dedups_stateless_allocations_and_rejects_stateful_or_shadowed() {
    let src = r#"
export function encodeAll(a, b) {
  const x = new TextEncoder().encode(a);
  const y = new TextEncoder().encode(b);
  const ok = new RegExp("^[a-z]+$", "i").test(a);
  const stateful = new RegExp("a", "g").test(a);
  const fmt = new Intl.NumberFormat("en-US").format(42);
  return [x, y, ok, stateful, fmt];
}
export function shadowed() {
  const TextEncoder = class { encode(s) { return s; } };
  return new TextEncoder().encode("hi");
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_licm_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    parse_and_verify(&code);

    assert_eq!(out.hoisted_sites, 4, "expected 2 TextEncoder + 1 stateless RegExp + 1 Intl.NumberFormat hoisted:\n{code}");
    // Two identical `new TextEncoder()` calls must deduplicate into ONE top-level binding!
    assert_eq!(
        code.matches("/* @__PURE__ */new TextEncoder()").count(),
        1,
        "identical TextEncoder allocations must deduplicate:\n{code}"
    );
    assert!(
        code.contains("new RegExp(\"a\", \"g\").test(a)"),
        "stateful /g RegExp must NOT be hoisted:\n{code}"
    );
    assert!(
        code.contains("const TextEncoder = class"),
        "shadowed TextEncoder must NOT be hoisted:\n{code}"
    );
}

#[test]
fn trmc_lowers_object_spread_and_enforces_audit6b_guards() {
    let src = r#"
export function many(x, n) {
  if (n <= 0) return {};
  return { [n]: x, ...many(x, n - 1) };
}
export function shadowedObjSpread(n) {
  const Object = null;
  const Reflect = null;
  function inner(k) {
    if (k <= 0) return { end: Object === null && Reflect === null };
    return { ["x" + k]: k, ...inner(k - 1) };
  }
  return inner(n);
}
export function nonComputedProto(n) {
  if (n <= 0) return {};
  return { __proto__: null, a: n, ...nonComputedProto(n - 1) };
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let out = run_trmc_pass(&parsed.program, src);
    let code = apply_text_edits(src, &out.edits);
    parse_and_verify(&code);

    assert_eq!(
        out.compiled_sites, 1,
        "only `many` should lower; shadowed Object/Reflect & non-computed __proto__ must bail:\n{code}"
    );
    assert!(
        code.contains("Object.defineProperty"),
        "must use CreateDataPropertyOrThrow:\n{code}"
    );
    assert!(
        code.contains("Reflect.ownKeys"),
        "must preserve ToPropertyKey order:\n{code}"
    );
}

#[test]
fn licm_workerd_jsg_hoists_text_decoder_headers_and_lowers_url_can_parse() {
    let src = r#"
export function handle(bytes, body, st, u, b) {
  const s1 = new TextDecoder().decode(bytes);
  const s2 = new TextDecoder("utf-8", { fatal: true }).decode(bytes, { stream: false });
  const streaming = new TextDecoder().decode(bytes, { stream: true });
  const badLbl = new TextDecoder("not-a-real-encoding").decode(bytes);
  const r1 = new Response(body, { status: 200, headers: { "content-type": "application/json" } });
  const r2 = new Response(body, { status: st, headers: new Headers({ "x-mode": "edge" }) });
  const badHdr = new Response(body, { status: 200, headers: { "bad\nname": "v" } });
  return [s1, s2, streaming, badLbl, r1, r2, badHdr];
}
export function isUrl1(u) {
  try {
    new URL(u);
    return true;
  } catch {
    return false;
  }
}
export function isUrl2(u, base) {
  if (u) try {
    new URL(u, base);
    return true;
  } catch {
    return false;
  }
  return false;
}
export function shadowedUrl(u) {
  const URL = class {};
  try {
    new URL(u);
    return true;
  } catch {
    return false;
  }
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    // Generic target must NOT emit workerd/JSG-specific lowerings
    let generic_out = run_licm_pass_for_target(&parsed.program, src, &GENERIC_ES_ANY);
    assert_eq!(generic_out.hoisted_sites, 0, "generic target must gate JSG LICM");

    // Workerd target hoists stateless TextDecoder (2), constant ResponseInit (1), dynamic-status
    // read-only `new Headers` (1), and lowers 1-arg + 2-arg `URL.canParse` (2) = 6 sites!
    let out = run_licm_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    let code = apply_text_edits(src, &out.edits);
    parse_and_verify(&code);

    assert_eq!(out.hoisted_sites, 6, "unexpected workerd LICM count:\n{code}");
    assert!(code.contains("/* @__PURE__ */new TextDecoder()"), "{code}");
    assert!(
        code.contains("/* @__PURE__ */new TextDecoder(\"utf-8\", { fatal: true })"),
        "{code}"
    );
    assert!(
        code.contains("new TextDecoder().decode(bytes, { stream: true })"),
        "streaming TextDecoder MUST NOT be hoisted:\n{code}"
    );
    assert!(
        code.contains("new TextDecoder(\"not-a-real-encoding\").decode(bytes)"),
        "invalid encoding label MUST NOT be hoisted:\n{code}"
    );
    assert!(
        code.contains("headers:new Headers({ \"content-type\": \"application/json\" })"),
        "constant ResponseInit should promote to hoisted new Headers:\n{code}"
    );
    assert!(
        code.contains("/* @__PURE__ */new Headers({ \"x-mode\": \"edge\" })"),
        "read-only new Headers inside dynamic-status ResponseInit should hoist:\n{code}"
    );
    assert!(
        code.contains("\"bad\\nname\""),
        "invalid HTTP header name MUST NOT be hoisted:\n{code}"
    );
    assert!(
        code.contains("try{if(typeof u===\"string\")return URL.canParse(u);"),
        "1-arg try/new URL should lower to guarded URL.canParse INSIDE try (R12-8):\n{code}"
    );
    assert!(
        code.contains(
            "try{if(typeof u===\"string\"&&(typeof base===\"string\"||base===undefined))return URL.canParse(u,base);"
        ),
        "2-arg try/new URL should lower to guarded URL.canParse INSIDE try (R12-8):\n{code}"
    );
    // Shadowed URL must remain untouched (only 2 URL.canParse occurrences total)
    assert_eq!(code.matches("URL.canParse(").count(), 2, "{code}");
}
