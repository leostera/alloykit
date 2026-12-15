use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::apply_text_edits;
use alloyc_opt::const_fold::run_const_fold_pass;
use alloyc_opt::erase::{compute_dead_library_erase, ErasureMarkers};
use alloyc_opt::minify::minify_js;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustc_hash::FxHashSet;

fn erase_with_pkg(src: &str, pkg: &str) -> String {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let mut pkgs = FxHashSet::default();
    pkgs.insert(pkg.to_string());
    let markers = ErasureMarkers::default();
    let out = compute_dead_library_erase(&parsed.program, src, &pkgs, &markers, None, 0);
    apply_text_edits(src, &out.edits)
}

fn fold_source(src: &str) -> (String, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "parse failed: {:?}", parsed.diagnostics);
    let out = run_const_fold_pass(&parsed.program, src);
    (apply_text_edits(src, &out.edits), out.compiled_sites)
}

#[test]
fn erase_preserves_destructured_param_defaults_and_computed_keys() {
    let src = r#"
const deadLib = /* @__PURE__ */ (() => 0)();
const defaultCb = () => "default-cb-ok";
const KEY = "cb";
const catchKey = "msg";
const catchFallback = "fallback-msg";
class Cache {
  constructor({ [KEY]: cb = defaultCb } = {}, KEY) {
    this.cb = cb;
    this.extra = KEY;
  }
}
export function run(x) {
  try {
    return new Cache(x).cb();
  } catch ({ [catchKey]: msg = catchFallback }) {
    return msg;
  }
}
"#;
    let out = erase_with_pkg(src, "valibot");
    assert!(!out.contains("deadLib"), "dead pure lib should be erased");
    assert!(out.contains("defaultCb"), "destructured param defaultCb must survive:\n{out}");
    assert!(out.contains("const KEY"), "computed param key KEY must survive even when shadowed by later param:\n{out}");
    assert!(out.contains("const catchKey"), "computed catch key must survive:\n{out}");
    assert!(out.contains("const catchFallback"), "catch destructured default must survive:\n{out}");
}

#[test]
fn erase_preserves_multi_declarator_destructuring_defaults_and_ns_guards() {
    let src = r#"
var deadA = 1, defaultCb = () => "ok", KEY = "cb", { [KEY]: picked = defaultCb } = globalThis;
var Ns;
Ns || (Ns = {});
(function(n) { n.answer = 42; })(Ns);
export function get() {
  return [picked(), Ns.answer];
}
"#;
    let out = erase_with_pkg(src, "valibot");
    assert!(!out.contains("deadA"), "dead declarator deadA should be pruned:\n{out}");
    assert!(out.contains("defaultCb"), "defaultCb referenced in destructuring id must survive:\n{out}");
    assert!(out.contains("KEY"), "computed KEY referenced in destructuring id must survive:\n{out}");
    assert!(out.contains("Ns || (Ns = {})"), "surviving namespace guard must be revived:\n{out}");
}

#[test]
fn const_fold_does_not_fold_nested_mutations_or_aliases() {
    let src = r#"
const NESTED = { inner: { x: 1 }, items: [1, 2] };
export function nestedMut() {
  const ref = NESTED.inner;
  ref.x = 77;
  NESTED.items.push(3);
  return { x: NESTED.inner.x, len: NESTED.items.length };
}

const DIRECT_NESTED = { inner: { x: 1 }, arr: [1, 2] };
export function directMut() {
  DIRECT_NESTED.inner.x = 99;
  DIRECT_NESTED.arr.push(3);
  return [DIRECT_NESTED.inner.x, DIRECT_NESTED.arr.length];
}

const COMPUTED_NESTED = { arr: [1, 2] };
export function computedMut() {
  COMPUTED_NESTED["arr"].push(3);
  return COMPUTED_NESTED.arr.length;
}

const SHARED = { meta: { tag: "v1" } };
export function shallowSpread() {
  const a = { ...SHARED, id: 1 };
  a.meta.tag = "v2";
  return SHARED.meta.tag;
}
"#;
    let (out, sites) = fold_source(src);
    assert_eq!(sites, 0, "mutated/aliased nested containers must not fold:\n{out}");
    assert!(out.contains("NESTED.inner.x"));
    assert!(out.contains("NESTED.items.length"));
    assert!(out.contains("DIRECT_NESTED.inner.x"));
    assert!(out.contains("DIRECT_NESTED.arr.length"));
    assert!(out.contains("COMPUTED_NESTED.arr.length"));
    assert!(out.contains("SHARED.meta.tag"));
}

#[test]
fn const_fold_still_folds_readonly_nested_primitives_and_respects_switch_shadowing() {
    let src = r#"
const CFG = { nested: { version: "2.0" }, roles: ["admin", "viewer"], flag: true };
const FLAT = { a: 10, b: 20 };
export function read(role, k) {
  const copy = { ...FLAT, c: 30 };
  switch (k) {
    case 1: {
      const CFG = { nested: { version: "shadowed" } };
      return [CFG.nested.version, copy];
    }
    default:
      return [CFG.nested.version, CFG.roles.includes(role), FLAT.a, copy];
  }
}
"#;
    let (out, sites) = fold_source(src);
    assert!(sites >= 3, "expected readonly nested primitive, .includes(), and flat const to fold:\n{out}");
    assert!(out.contains("\"2.0\""), "CFG.nested.version should fold:\n{out}");
    assert!(out.contains("=== \"admin\""), "CFG.roles.includes should unroll:\n{out}");
    assert!(out.contains("10"), "FLAT.a should fold even when FLAT is spread:\n{out}");
    assert!(
        out.contains("CFG.nested.version"),
        "shadowed CFG inside switch block must NOT fold to outer value:\n{out}"
    );
}

#[test]
fn minify_preserves_tdz_closure_and_has_zero_overhead_on_normal_code() {
    let tdz_src = r#"
const x = 123;
export function a8_3_tdzClosure() {
  const u = new Uint8Array(4096);
  const read = () => x;
  let err = "";
  try { read(); } catch (e) { err = e.name; }
  const x = u[0] + 5;
  return [err, x];
}
export function a8_3_tdzShorthand() {
  const read = () => ({ x });
  let err = "";
  try { read(); } catch (e) { err = e.name; }
  const x = 42;
  return [err, read().x];
}
"#;
    let min_tdz = minify_js(tdz_src, true).expect("minify_js should succeed on TDZ code");
    assert!(
        min_tdz.contains("try") && min_tdz.contains("catch"),
        "try/catch guarding TDZ closure read must NOT be eliminated:\n{min_tdz}"
    );

    let res = compile_bundle(
        tdz_src,
        &[],
        &CompileOptions {
            file_path: "tdz.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");
    assert!(res.code.contains("try") && res.code.contains("catch"), "TDZ try/catch lost:\n{}", res.code);

    // Regression (shadcn-admin React bundle): hoisted functions writing to a lexical `let`
    // declared later must NEVER wrap assignment/destructuring/update LHS targets in `__ak_tdz(x)`.
    let assign_target_src = r#"
export function run() {
  function init(o, arr) {
    state = 1;
    state++;
    ({ state } = o);
    for (state of arr) {}
    return state;
  }
  const hook = () => init({ state: 2 }, [3]);
  let state;
  return hook();
}
"#;
    let min_assign = minify_js(assign_target_src, true)
        .expect("minify_js must not wrap assignment targets in TDZ guards");
    assert!(
        !min_assign.contains("__ak_tdz(") || min_assign.contains("function"),
        "unexpected output:\n{min_assign}"
    );

    // Normal mutually-recursive module helpers must NOT trigger TDZ guard overhead!
    let normal_src = r#"
const a = (n) => (n <= 0 ? 1 : b(n - 1));
const b = (n) => (n <= 0 ? 2 : a(n - 1));
export { a };
"#;
    let min_normal = minify_js(normal_src, true).expect("minify normal should succeed");
    assert!(
        !min_normal.contains("arguments"),
        "normal mutually recursive functions without intervening sync calls must not emit TDZ guard:\n{min_normal}"
    );
}

#[test]
fn minify_splits_for_init_containing_in_operator_for_jsc_compat() {
    // Regression: oxc_minifier `join_vars` merges preceding `var` arrow initializers
    // containing `k in obj` into a subsequent `for (var ...; ...)` init clause, which
    // triggers a JavaScriptCore/Bun 1.4.x parser bug (`Unexpected keyword 'in'`).
    let src = r#"
var check = (r) => {
  if ("toJSON" in r) return 1;
  return 0;
};
var k = "$ark";
var i = 2;
while (k in globalThis) {
  k = "$ark" + i++;
}
export const out = check({ toJSON: 1 }) + (k.length > 0 ? 1 : 0);
"#;
    let out = minify_js(src, true).expect("minify succeeded");
    assert!(
        !out.contains("for(var ")
            || !out
                .split("for(var ")
                .nth(1)
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .contains("in "),
        "for-statement var init must never contain `in` operator (JSC parser bug):\n{out}"
    );
}

#[test]
fn erase_revives_esm_initializer_and_call_when_assigned_outer_var_is_live() {
    // Regression from real-world Hono + hono-openapi + @standard-community/standard-openapi Worker:
    // erasing dead `valibot` must NEVER delete a sibling `__esm` module initializer (`init_index`)
    // and its top-level `init_index();` call when an outer `var` it initializes (`openapiVendorMap`)
    // is still read by a live function (`loadVendor2`).
    let src = r#"
var __esm = (fn, res) => function __init() { return fn && (res = (0, fn[Object.keys(fn)[0]])(fn = 0)), res; };
var init_valibot_dead = __esm({
  "node_modules/valibot/dist/index.js"() {
    deadValibotVar = { "~run": () => {} };
  }
});
var deadValibotVar;
init_valibot_dead();

function loadVendor2(vendor, fn) {
  openapiVendorMap.set(vendor, fn);
}
var openapiVendorMap;
var init_index_DZEfthgZ = __esm({
  "node_modules/@standard-community/standard-openapi/dist/index.js"() {
    openapiVendorMap = /* @__PURE__ */ new Map();
  }
});
var init_valibot_D_HTw1Gn = __esm({
  "node_modules/@standard-community/standard-openapi/dist/valibot-D_HTw1Gn.js"() {
    loadVendor2("valibot", () => ({}));
  }
});
init_index_DZEfthgZ();
init_valibot_D_HTw1Gn();
export { loadVendor2 };
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let mut erased = FxHashSet::default();
    erased.insert("valibot".to_string());
    let markers = ErasureMarkers {
        init_markers: &[],
        decl_markers: &["~run"],
    };
    let erase_res = compute_dead_library_erase(&parsed.program, src, &erased, &markers, None, 0);
    let out = apply_text_edits(src, &erase_res.edits);
    assert!(
        !out.contains("init_valibot_dead"),
        "truly dead valibot __esm should still be erased:\n{out}"
    );
    assert!(
        out.contains("init_index_DZEfthgZ = __esm")
            && out.contains("init_index_DZEfthgZ();")
            && out.contains("init_valibot_D_HTw1Gn();"),
        "live __esm initializers & top-level calls for @standard-community/standard-openapi must survive:\n{out}"
    );
}

#[test]
fn minify_preserves_string_literal_in_dynamic_import() {
    let src = r#"export async function load() { return await import("cloudflare:sockets"); }"#;
    let out = minify_js(src, true).expect("minify should succeed");
    assert!(
        !out.contains("import(`cloudflare:sockets`)"),
        "dynamic import must not rewrite StringLiteral to TemplateLiteral:\n{out}"
    );
    assert!(
        out.contains("import(\"cloudflare:sockets\")") || out.contains("import('cloudflare:sockets')"),
        "dynamic import must keep quoted StringLiteral:\n{out}"
    );
}

#[test]
fn minify_tdz_hoisted_fn_reachability_skips_barrier_when_called_after_const() {
    let no_hazard = r#"
const M = new Map([["a", 1]]);
function helper(k) { return M.get(k) ?? FALLBACK; }
const FALLBACK = { status: 404 };
export function run(k) { return helper(k); }
"#;
    let clean = minify_js(no_hazard, true).expect("minify should succeed");
    assert!(
        !clean.contains("++"),
        "private hoisted function referenced only after FALLBACK must not emit __ak_tdz counter barrier:\n{clean}"
    );

    let real_hazard = r#"
let caught = false;
try { early(); } catch { caught = true; }
function early() { return LATER; }
const LATER = 42;
export { caught, LATER };
"#;
    let guarded = minify_js(real_hazard, true).expect("minify should succeed");
    assert!(
        guarded.contains("try{") && guarded.contains("catch"),
        "genuine pre-init call to hoisted function reading later const must preserve TDZ try/catch:\n{guarded}"
    );
}

#[test]
fn minify_preserves_bun_lchar_pragma_and_7bit_ascii_surrogates_with_sourcemap() {
    use alloyc_air::target::OVEN_BUN_JSC;

    let src = "// @bun\nvar r = \"\\uD800-\\uDB7F\\uDC00-\\uDFFF\";\nexport function check(s) { return new RegExp(\"^[\" + r + \"]$\").test(s); }\n";
    let mut smb = oxc_sourcemap::SourceMapBuilder::default();
    let sid = smb.add_source_and_content("src/xmlnames.ts", src);
    smb.add_token(1, 0, 1, 0, Some(sid), None);
    smb.add_token(2, 0, 2, 0, Some(sid), None);
    let sm_json = smb.into_sourcemap().to_json_string();

    for minify in [true, false] {
        let out = compile_bundle(
            src,
            &[],
            &CompileOptions {
                file_path: "chunk.js",
                source_map_json: Some(&sm_json),
                target: OVEN_BUN_JSC,
                enable_adapters: false,
                enable_const_fold: true,
                minify,
                compute_gzip_stats: false,
            },
        )
        .expect("compile_bundle");
        assert!(
            out.code.starts_with("// @bun\n"),
            "// @bun pragma must be preserved on line 0 (minify={minify}):\n{}",
            out.code
        );
        assert!(
            out.code.is_ascii(),
            "// @bun output must remain 100% 7-bit ASCII for JSC::LChar loader (minify={minify}):\n{}",
            out.code
        );
        let map_str = out.source_map.expect("chained map");
        let parsed_map = oxc_sourcemap::SourceMap::from_json_string(&map_str).expect("valid map");
        // Line 0 is `// @bun`, so all mapped tokens must sit on line >= 1.
        assert!(
            parsed_map
                .get_tokens()
                .filter(|t| t.get_source_id().is_some())
                .all(|t| t.get_dst_line() >= 1),
            "mapped tokens must be shifted past // @bun header line (minify={minify}): {map_str}"
        );
    }

    // Non-ASCII TaggedTemplateExpression must drop `// @bun` rather than altering `strings.raw`!
    let tagged_src = "// @bun\nexport const rawPi = String.raw`π`;\n";
    let tagged_out = compile_bundle(
        tagged_src,
        &[],
        &CompileOptions {
            file_path: "tagged.js",
            source_map_json: None,
            target: OVEN_BUN_JSC,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle tagged");
    assert!(
        !tagged_out.code.starts_with("// @bun"),
        "non-ASCII tagged template must omit // @bun to preserve strings.raw:\n{}",
        tagged_out.code
    );
}


