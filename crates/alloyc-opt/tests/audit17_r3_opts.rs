use alloyc_air::{CLOUDFLARE_WORKERD_V8, NODEJS_NODE_V8, OVEN_BUN_JSC};
use alloyc_opt::{compile_bundle, CompileOptions};
use std::process::Command;

fn run_node_mjs(code: &str) -> String {
    let out = Command::new("node")
        .args(["--input-type=module", "-e", code])
        .output()
        .expect("node must be available");
    assert!(
        out.status.success(),
        "node execution failed:\nstdout: {}\nstderr: {}\ncode:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        code
    );
    String::from_utf8(out.stdout).unwrap()
}

fn opt_for(src: &str, target: alloyc_air::TargetProfile) -> String {
    compile_bundle(
        src,
        &[],
        &CompileOptions {
            file_path: "r3.mjs",
            source_map_json: None,
            target,
            enable_adapters: false,
            enable_const_fold: true,
            minify: false,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle")
    .code
}

#[test]
fn r3_loop_carried_sroa_eliminates_per_iteration_object_allocation_with_exact_parity() {
    let src = r#"export function f(a,x){let p={x:x,y:1};for(let i=0;i<a.length;i++){p={x:p.y+a[i],y:(p.x+i)&255}}return p.x+p.y}"#;
    let out = opt_for(src, NODEJS_NODE_V8);
    assert!(
        !out.contains("let p="),
        "loop-carried state object must be scalarized:\n{out}"
    );
    let driver = r#"
const a = [1, 7, 13, 29, 41, 100, -5];
console.log(JSON.stringify([f(a, 0), f(a, 42), f([], 9)]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{out}\n{driver}"))
    );

    // Soundness: exception mid-RHS must not partially mutate scalar state!
    let exc_src = r#"export function g(a){let p={x:10,y:20};try{for(let i=0;i<a.length;i++){p={x:p.x+1,y:a[i]()}}}catch{}return p.x*100+p.y}"#;
    let exc_out = opt_for(exc_src, NODEJS_NODE_V8);
    let exc_driver = r#"
console.log(g([() => 30, () => { throw new Error("boom"); }]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{exc_src}\n{exc_driver}")),
        run_node_mjs(&format!("{exc_out}\n{exc_driver}"))
    );
}

#[test]
fn r3_private_array_spread_append_lowers_to_push_with_exact_parity() {
    let src = r#"export function f(a,x){let out=[];for(let i=0;i<a.length;i++)out=[...out,a[i]+x];return out}"#;
    let out = opt_for(src, NODEJS_NODE_V8);
    assert!(
        out.contains("out.push(") && !out.contains("[...out"),
        "private array spread-append must lower to out.push:\n{out}"
    );
    let driver = r#"console.log(JSON.stringify([f([1,2,3], 10), f([], 5)]));"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{out}\n{driver}"))
    );

    // Negative: aliased inside loop must NOT mutate in place!
    let alias_src = r#"export function h(a){let out=[];const snaps=[];for(let i=0;i<a.length;i++){snaps.push(out);out=[...out,a[i]]}return snaps}"#;
    let alias_out = opt_for(alias_src, NODEJS_NODE_V8);
    assert!(
        alias_out.contains("[...out"),
        "aliased spread-append must bail out:\n{alias_out}"
    );
}

#[test]
fn r3_split_first_lowers_to_index_of_slice_with_exact_parity() {
    let src = r#"export function f(a){return a.split(":")[0]}"#;
    let out = opt_for(src, NODEJS_NODE_V8);
    assert!(
        out.contains(".indexOf(") && out.contains(".slice(0,"),
        "split(sep)[0] must lower to indexOf+slice helper:\n{out}"
    );
    let driver = r#"
const custom = { split(d) { return ["custom-" + d, "rest"]; } };
console.log(JSON.stringify([
  f("foo:bar:baz"),
  f(":leading"),
  f("nosep"),
  f(""),
  f(custom),
]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{out}\n{driver}"))
    );

    // Negative: empty separator "".split("")[0] is undefined, not ""!
    let empty_sep = r#"export function g(a){return a.split("")[0]}"#;
    let empty_out = opt_for(empty_sep, NODEJS_NODE_V8);
    assert!(
        !empty_out.contains(".indexOf("),
        "empty separator split must not lower:\n{empty_out}"
    );
}

#[test]
fn r3_text_encoder_byte_length_lowers_per_target_with_exact_parity() {
    let src = r#"export function f(a){return new TextEncoder().encode(a).byteLength}"#;
    let node_out = opt_for(src, NODEJS_NODE_V8);
    assert!(
        node_out.contains("Buffer.byteLength("),
        "Node target must lower to Buffer.byteLength:\n{node_out}"
    );
    let bun_out = opt_for(src, OVEN_BUN_JSC);
    assert!(
        bun_out.contains("Buffer.byteLength("),
        "Bun target must lower to Buffer.byteLength:\n{bun_out}"
    );
    let web_out = opt_for(src, CLOUDFLARE_WORKERD_V8);
    assert!(
        web_out.contains(".encodeInto(") && !web_out.contains("Buffer.byteLength"),
        "workerd target must lower to encodeInto scratch:\n{web_out}"
    );

    let driver = r#"
const cases = ["", "hello", "café ☕ 🚀", "a".repeat(2000), "🔥".repeat(1500), 123, null, undefined];
console.log(JSON.stringify(cases.map(x => f(x))));
"#;
    let expected = run_node_mjs(&format!("{src}\n{driver}"));
    assert_eq!(expected, run_node_mjs(&format!("{node_out}\n{driver}")));
    assert_eq!(expected, run_node_mjs(&format!("{web_out}\n{driver}")));
}

#[test]
fn r3_uint8array_to_hex_and_to_base64_with_exact_fallback_parity() {
    let hex_src = r#"export function toHex(a){let s="";for(let i=0;i<a.length;i++)s+=a[i].toString(16).padStart(2,"0");return s}"#;
    let hex_out = opt_for(hex_src, NODEJS_NODE_V8);
    assert!(
        hex_out.contains(".toHex()"),
        "hex loop must emit guarded toHex() fast path:\n{hex_out}"
    );
    let hex_driver = r#"
console.log(JSON.stringify([
  toHex(new Uint8Array([0, 1, 15, 16, 255])),
  toHex(new Uint8Array([])),
  toHex([0, 10, 255]),
]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{hex_src}\n{hex_driver}")),
        run_node_mjs(&format!("{hex_out}\n{hex_driver}"))
    );

    let b64_src = r#"export function toB64(a){return btoa(String.fromCharCode(...a))}"#;
    let b64_out = opt_for(b64_src, NODEJS_NODE_V8);
    assert!(
        b64_out.contains(".toBase64()"),
        "btoa(String.fromCharCode(...a)) must emit guarded toBase64() fast path:\n{b64_out}"
    );
    let b64_driver = r#"
console.log(JSON.stringify([
  toB64(new Uint8Array([72, 101, 108, 108, 111])),
  toB64(new Uint8Array([])),
  toB64([65, 66, 67]),
]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{b64_src}\n{b64_driver}")),
        run_node_mjs(&format!("{b64_out}\n{b64_driver}"))
    );
}

#[test]
fn r2_string_build_skips_small_const_loops_and_lazy_rodata_skips_json_parse_for_numeric_arrays() {
    let small_sb = r#"export function f(x){let s="";for(let i=0;i<128;i++)s+=x;return s}"#;
    let small_out = opt_for(small_sb, NODEJS_NODE_V8);
    assert!(
        !small_out.contains(".join(\"\")"),
        "128-iter fixed string concat loop must stay native ConsString/RopeString:\n{small_out}"
    );

    let nums: String = (0..1000).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let num_arr_src = format!("const NUMS = [{nums}];\nexport function get(i){{return NUMS[i]}}");
    let jsc_out = opt_for(&num_arr_src, OVEN_BUN_JSC);
    assert!(
        !jsc_out.contains("JSON.parse("),
        "flat numeric array must not serialize through JSON.parse on JSC:\n{jsc_out}"
    );
    assert!(
        jsc_out.contains("??="),
        "flat numeric array should still be lazily initialized:\n{jsc_out}"
    );
}

#[test]
fn deforest_guards_own_overridden_array_methods() {
    let src = r#"export function f(a){return a.map(x=>x+1).filter(x=>x>1)}"#;
    let out = opt_for(src, CLOUDFLARE_WORKERD_V8);
    assert!(
        out.contains(r#"getOwnPropertyDescriptor"#) && out.contains(r#""map""#),
        "deforest must guard against own overridden .map property:\n{out}"
    );
    let driver = r#"
const a = [1, 2];
a.map = () => [10];
const b = [1, 2];
console.log(JSON.stringify([f(a), f(b)]));
"#;
    assert_eq!(
        run_node_mjs(&format!("{src}\n{driver}")),
        run_node_mjs(&format!("{out}\n{driver}"))
    );
}

#[test]
fn deforest_object_entries_snapshots_before_valueof_and_getter_interleaving() {
    let src = r#"
export function entries(row) {
  let n = 0;
  for (const [k, v] of Object.entries(row)) { n += v; }
  return n;
}
let total = 0;
export function entriesTotal(row) {
  total = 0;
  for (const [k, v] of Object.entries(row)) { total += v; }
  return total;
}
export function getTotal() { return total; }
export function entriesPipe(row) {
  return Object.entries(row).filter(([, v]) => v > 0).map(([, v]) => v * 10).reduce((a, b) => a + b, 0);
}
"#;
    let out = opt_for(src, NODEJS_NODE_V8);
    let driver = r#"
let scale = 1;
const r1 = entries({ a: { valueOf() { return scale; } }, get b() { scale = 7; return 2; } });
const rPlain = entries({ a: 7, b: 2 });
const rowMut = { a: { valueOf() { rowMut.b = 99; return 1; } }, b: 2 };
const rMut = entries(rowMut);
let threw = false;
try { entriesTotal({ a: 1, get b() { throw new Error("boom"); } }); } catch { threw = true; }
const rTotalAfterThrow = getTotal();
let scale2 = 1;
const rPipe = entriesPipe({ a: { valueOf() { return scale2; } }, get b() { scale2 = 7; return 2; } });
console.log(JSON.stringify({ r1, rPlain, rMut, threw, rTotalAfterThrow, rPipe }));
"#;
    let native = run_node_mjs(&format!("{src}\n{driver}"));
    let compiled = run_node_mjs(&format!("{out}\n{driver}"));
    assert_eq!(native, compiled, "compiled:\n{out}");
    assert!(native.contains(r#""r1":9"#), "expected r1=9, got {native}");
    assert!(native.contains(r#""rPlain":9"#), "expected rPlain=9, got {native}");
    assert!(native.contains(r#""rMut":3"#), "expected rMut=3, got {native}");
    assert!(native.contains(r#""rTotalAfterThrow":0"#), "expected rTotalAfterThrow=0, got {native}");
    assert!(native.contains(r#""rPipe":90"#), "expected rPipe=90, got {native}");
}
