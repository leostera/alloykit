use alloyc_air::{
    CLOUDFLARE_WORKERD_V8, GOOGLE_CHROMIUM_V8, OVEN_BUN_JSC, TargetProfile,
};
use alloyc_opt::dispatch::run_dispatch_pass;
use alloyc_opt::inline::run_inline_pass_for_target;
use alloyc_opt::licm::run_licm_pass;
use alloyc_opt::sroa::run_sroa_pass;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::process::Command;

fn parse_and_sroa(src: &str) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {src}");
    let out = run_sroa_pass(&parsed.program, src);
    (alloyc_mir::apply_text_edits(src, &out.edits), out.scalarized_sites)
}

fn parse_and_dispatch(src: &str, target: &TargetProfile) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {src}");
    let out = run_dispatch_pass(&parsed.program, src, target);
    (alloyc_mir::apply_text_edits(src, &out.edits), out.lowered_sites)
}

fn parse_and_licm(src: &str) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {src}");
    let out = run_licm_pass(&parsed.program, src);
    (alloyc_mir::apply_text_edits(src, &out.edits), out.hoisted_sites)
}

fn run_node_mjs(code: &str) -> String {
    let out = Command::new("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(code)
        .output()
        .expect("node must be available for runtime parity tests");
    assert!(
        out.status.success(),
        "node exited with {:?}\nstderr: {}\ncode:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
        code
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn fn_merge_preserves_self_and_forward_captures_in_chainable_builders() {
    // Pi's bundled Markdown parser returns a builder from its own methods.
    for declarations in [
        "let builder = { append: item => { value += item; return builder; }, read: () => value };",
        "const append = item => { value += item; return builder; }, builder = { append, read: () => value };",
        "const append = item => { value += item; return builder; }; const builder = { append, read: () => value };",
    ] {
        let src = format!(
            r#"
function a(value) {{ {declarations} return builder; }}
function b(value) {{ {declarations} return builder; }}
function c(value) {{ {declarations} return builder; }}
console.log([a,b,c].map(f => f("start").append("!").read()).join(","));
"#
        );
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &src, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        let out = alloyc_opt::fn_merge::run_fn_merge_pass(&parsed.program, &src);
        let rewritten = alloyc_mir::apply_text_edits(&src, &out.edits);
        assert_eq!(run_node_mjs(&rewritten), "start!,start!,start!");
    }
}

#[test]
fn sroa_scalarizes_non_escaping_objects_and_tuples_with_writes() {
    let src = r#"
export function bbox(x, y, w, h) {
  const box = { x: x, y: y, right: x + w, bottom: y + h };
  box.right += 2;
  const pair = [x + w, y + h];
  pair[0]++;
  return box.x + box.right + box.y + box.bottom + pair[0] + pair[1] + pair.length;
}
"#;
    let (out, sites) = parse_and_sroa(src);
    assert_eq!(sites, 2, "expected both object and tuple scalarized:\n{out}");
    assert!(!out.contains("{ x:"), "object literal should be eliminated:\n{out}");
    assert!(!out.contains("[x + w"), "tuple literal should be eliminated:\n{out}");
    assert!(out.contains("let __ak_sr"), "mutated scalar should use `let`:\n{out}");

    let driver = "\nconsole.log(JSON.stringify([bbox(1,2,3,4), bbox(-5,10,0,7)]));";
    assert_eq!(
        run_node_mjs(&format!("{src}{driver}")),
        run_node_mjs(&format!("{out}{driver}"))
    );
}

#[test]
fn sroa_bails_out_on_all_soundness_hazards() {
    // 1. Escapes to function call
    let (_, sites) = parse_and_sroa("function f() { const o = { a: 1 }; g(o); return o.a; }");
    assert_eq!(sites, 0);

    // 2. Method call (`this` binding)
    let (_, sites) = parse_and_sroa(
        "function f() { const o = { x: 1, m: function() { return this.x; } }; return o.m(); }",
    );
    assert_eq!(sites, 0);

    // 3. Closure capture
    let (_, sites) = parse_and_sroa(
        "function f() { const o = { a: 1 }; const g = () => o.a; o.a = 2; return g(); }",
    );
    assert_eq!(sites, 0);

    // 4. Inherited Object.prototype key
    let (_, sites) = parse_and_sroa("function f() { const o = { a: 1 }; return o.toString; }");
    assert_eq!(sites, 0);

    // 5. `__proto__` property
    let (_, sites) = parse_and_sroa("function f() { const o = { __proto__: null, a: 1 }; return o.a; }");
    assert_eq!(sites, 0);

    // 6. Direct `eval` in scope
    let (_, sites) = parse_and_sroa("function f(s) { const o = { a: 1 }; eval(s); return o.a; }");
    assert_eq!(sites, 0);

    // 7. Reassigned binding
    let (_, sites) = parse_and_sroa("function f() { let o = { a: 1 }; o = { a: 2 }; return o.a; }");
    assert_eq!(sites, 0);

    // 8. Optional chaining / spread / sparse array
    let (_, sites) = parse_and_sroa("function f() { const o = { a: 1 }; return o?.a; }");
    assert_eq!(sites, 0);
    let (_, sites) = parse_and_sroa("function f(x) { const a = [1, ...x]; return a[0]; }");
    assert_eq!(sites, 0);
    let (_, sites) = parse_and_sroa("function f() { const a = [1, , 3]; return a[0]; }");
    assert_eq!(sites, 0);
}

#[test]
fn dispatch_lowers_string_switch_for_v8_and_jsc_with_exact_parity() {
    let src = r#"
let calls = 0;
function getKey(x) { calls++; return x; }
export function classify(raw) {
  let acc = "";
  switch (getKey(raw)) {
    case "alpha":
      acc += "A";
    case "beta":
      acc += "B";
      break;
    case "gamma": return "G";
    case "delta": return "D";
    case "epsilon": return "E";
    case "zeta": return "Z";
    case "eta": return "H";
    case "theta": return "T";
    case "iota": return "I";
    case "kappa": return "K";
    case "lambda": return "L";
    case "mu": return "M";
    case "nu": return "N";
    case "xi": return "X";
    case "__proto__": return "PROTO";
    case "123": return "NUMSTR";
    default: return "OTHER";
  }
  return acc;
}
export function getCalls() { return calls; }
"#;

    let (v8_out, v8_sites) = parse_and_dispatch(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(v8_sites, 1);
    assert!(v8_out.contains("new Map(["), "V8 should emit MapIntSwitch table at >=12 arms:\n{v8_out}");
    assert!(v8_out.contains(r#"["__proto__",14]"#), "must safely handle __proto__ key:\n{v8_out}");

    let (jsc_out, jsc_sites) = parse_and_dispatch(src, &OVEN_BUN_JSC);
    assert_eq!(jsc_sites, 0, "JSC keeps native op_switch_string without Map overhead");

    let driver = r#"
const inputs = ["alpha", "beta", "gamma", "__proto__", "123", 123, null, undefined, { toString() { return "gamma"; } }, "toString", "missing"];
const res = inputs.map(x => classify(x));
console.log(JSON.stringify({ res, calls: getCalls() }));
"#;
    let expected = run_node_mjs(&format!("{src}{driver}"));
    assert_eq!(expected, run_node_mjs(&format!("{v8_out}{driver}")));
    assert_eq!(expected, run_node_mjs(&format!("{jsc_out}{driver}")));
}

#[test]
fn dispatch_handles_minified_no_space_case_literals() {
    let src = r#"export function f(k){switch(k){case`a`:return 1;case"b":return 2;case"c":return 3;case"d":return 4;case"e":return 5;case"f":return 6;case"g":return 7;case"h":return 8;case"i":return 9;case"j":return 10;case"k":return 11;case"l":return 12;case"m":return 13;case"n":return 14;case"o":return 15;case"p":return 16;default:return 0}}"#;
    let (out, sites) = parse_and_dispatch(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(sites, 1);
    assert!(!out.contains("case0:"), "must keep space between case and int:\n{out}");
    let driver = r#"console.log(JSON.stringify(["a","b","l","z"].map(f)));"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{out}\n{driver}"))
    );
}

#[test]
fn dispatch_bails_when_object_or_map_is_shadowed() {
    let src = r#"
const Object = {};
function f(k) {
  switch (k) {
    case "a": return 1; case "b": return 2; case "c": return 3; case "d": return 4;
    case "e": return 5; case "f": return 6; case "g": return 7; case "h": return 8;
    default: return 0;
  }
}
"#;
    let (_, sites) = parse_and_dispatch(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(sites, 0);
}

#[test]
fn licm_hoists_readonly_sets_and_maps_and_rejects_mutations() {
    let src = r#"
export function check(k) {
  const allowed = new Set(["admin", "editor", "viewer"]);
  const scores = new Map([["admin", 10], ["editor", 5]]);
  const inlineHit = new Set(["x", "y"]).has(k);
  return allowed.has(k) ? (scores.get(k) ?? 1) : (inlineHit ? 2 : 0);
}
export function mutated(k) {
  const s = new Set(["a"]);
  s.add(k);
  return s.size;
}
export function mutableMapVal(k) {
  const m = new Map([["a", { count: 0 }]]);
  const v = m.get(k);
  if (v) v.count++;
  return v ? v.count : 0;
}
"#;
    let (out, sites) = parse_and_licm(src);
    assert_eq!(sites, 3, "should hoist allowed Set, scores Map, and inline Set:\n{out}");
    assert!(out.contains("const __ak_lc0=/* @__PURE__ */new Set("), "{out}");
    assert!(out.contains("new Map([[\"admin\", 10]"), "{out}");

    let driver = r#"
console.log(JSON.stringify([
  check("admin"), check("viewer"), check("x"), check("none"),
  mutated("b"), mutated("c"),
  mutableMapVal("a"), mutableMapVal("a")
]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{src}{driver}")),
        run_node_mjs(&format!("{out}{driver}"))
    );
}

#[test]
fn browser_target_inline_budget_avoids_multi_call_bloat() {
    // 40-char helper called 4 times: fits workerd (<=64 * 4 = 160 <= 280), exceeds browser (<=24).
    let src = r#"
const fmt = (a, b) => a.trim().toLowerCase() + ":" + b.trim();
export function run(x, y) {
  return [fmt(x, y), fmt(y, x), fmt(x, "1"), fmt(y, "2")];
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let workerd_inl = run_inline_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    let chrome_inl = run_inline_pass_for_target(&parsed.program, src, &GOOGLE_CHROMIUM_V8);
    assert!(workerd_inl.compiled_sites > 0, "workerd should inline 40-char helper");
    assert_eq!(chrome_inl.compiled_sites, 0, "browser target should avoid 4x multi-call bloat");
}

#[test]
fn full_pipeline_combines_inline_sroa_licm_and_dispatch() {
    let src = r#"
const makePoint = (x, y) => ({ x: x + 1, y: y * 2 });
export function compute(kind, x, y) {
  const p = makePoint(x, y);
  const tags = new Set(["a", "b", "c"]);
  let bonus = tags.has(kind) ? 10 : 0;
  switch (kind) {
    case "a": return p.x + p.y + bonus;
    case "b": return p.x - p.y + bonus;
    case "c": return p.x * p.y + bonus;
    case "d": return p.x + 1;
    case "e": return p.y + 2;
    case "f": return p.x + 3;
    case "g": return p.y + 4;
    case "h": return p.x + p.y;
    default: return 0;
  }
}
"#;
    let compiled = compile_bundle(
        src,
        &[],
        &CompileOptions {
            file_path: "app.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");

    let driver = r#"
console.log(JSON.stringify(["a","b","c","d","e","f","g","h","z"].map(k => compute(k, 3, 4))));
"#;
    assert_eq!(
        run_node_mjs(&format!("{src}{driver}")),
        run_node_mjs(&format!("{}{driver}", compiled.code))
    );
}

#[test]
fn hashbang_cannot_swallow_lifted_callbacks() {
    // Node CLIs such as JSON Server retain their hashbang after bundling.
    let hashbang = "#!/usr/bin/env node";
    for ending in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
        let prefix = format!("{hashbang}{ending}");
        let src = format!(
            "{prefix}export function lower(xs){{return xs.map(x=>x.toLowerCase())}}console.log(lower(['JSON'])[0]);"
        );
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &src, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        assert_eq!(alloyc_mir::compute_hoist_insert_pos(&parsed.program), prefix.len());
        let out = alloyc_opt::lambda_lift::run_lambda_lift_pass(&parsed.program, &src);
        assert!(out.hoisted_closures > 0);
        let rewritten = alloyc_mir::apply_text_edits(&src, &out.edits);
        assert!(rewritten.starts_with(&prefix));
        assert_eq!(run_node_mjs(&rewritten), "json");
    }
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, hashbang, SourceType::mjs()).parse();
    assert_eq!(alloyc_mir::compute_hoist_insert_pos(&parsed.program), hashbang.len());
}
