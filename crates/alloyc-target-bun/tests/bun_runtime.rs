//! Real Oven Bun runtime verification tests for `alloyc-target-bun`.
//!
//! Executes actual JS emitted by `BunTarget` inside `bun` to prove syntactic validity
//! and exact runtime semantic equivalence across all Bun/JSC lowering hooks.

use alloyc_air::{JsonResponseSpec, StringDispatchArm, StringDispatchTable};
use alloyc_codegen_js::TargetCodegen;
use alloyc_target_bun::{
    ArrayCollectSpec, ArrayHoleCheckSpec, BunHashAlgorithm, BunMethodRoute, BunRouteEntry,
    BunRouteTarget, BunServeSpec, BunTarget,
};
use std::process::Command;

fn run_in_bun(script: &str) {
    let output = Command::new("bun")
        .arg("-e")
        .arg(script)
        .output()
        .expect("failed to spawn bun; ensure bun is on PATH");

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "bun exited with {:?}\n--- script ---\n{script}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
            output.status.code()
        );
    }
}

#[test]
fn bun_runtime_json_response_semantics() {
    let target = BunTarget::default();

    let expr_default = target.emit_json_response(&JsonResponseSpec {
        payload_js: "{ok:true,n:42}".into(),
        status_js: None,
        headers_js: None,
    });
    let expr_status = target.emit_json_response(&JsonResponseSpec {
        payload_js: "[1,2,3]".into(),
        status_js: Some("201".into()),
        headers_js: None,
    });
    let expr_headers = target.emit_json_response(&JsonResponseSpec {
        payload_js: "{x:1}".into(),
        status_js: Some("202".into()),
        headers_js: Some("new Headers({\"x-trace\":\"abc\"})".into()),
    });
    let expr_custom_ct = target.emit_json_response(&JsonResponseSpec {
        payload_js: "{err:\"bad\"}".into(),
        status_js: Some("400".into()),
        headers_js: Some("{\"Content-Type\":\"application/problem+json\",\"x-a\":\"1\"}".into()),
    });
    let expr_comma = target.emit_json_response(&JsonResponseSpec {
        payload_js: "sideCalls++,{comma:true}".into(),
        status_js: None,
        headers_js: None,
    });
    let expr_undef = target.emit_json_response(&JsonResponseSpec {
        payload_js: "undefined".into(),
        status_js: None,
        headers_js: None,
    });

    let script = format!(
        r#"
const assert = (c, m) => {{ if (!c) throw new Error("ASSERT: " + m); }};

const r1 = {expr_default};
assert(r1.status === 200, "r1 status");
assert(r1.headers.get("content-type")?.startsWith("application/json"), "r1 ct");
assert(await r1.text() === '{{"ok":true,"n":42}}', "r1 body");

const r2 = {expr_status};
assert(r2.status === 201, "r2 status");
assert(await r2.text() === "[1,2,3]", "r2 body");

const r3 = {expr_headers};
assert(r3.status === 202, "r3 status");
assert(r3.headers.get("x-trace") === "abc", "r3 custom header");
assert(r3.headers.get("content-type")?.startsWith("application/json"), "r3 default ct");

const r4 = {expr_custom_ct};
assert(r4.status === 400, "r4 status");
assert(r4.headers.get("content-type") === "application/problem+json", "r4 custom ct preserved");
assert(r4.headers.get("x-a") === "1", "r4 header");

let sideCalls = 0;
const r5 = {expr_comma};
assert(sideCalls === 1, "comma side effect ran once");
assert(await r5.text() === '{{"comma":true}}', "r5 body");

let threw = false;
try {{ {expr_undef}; }} catch (e) {{ threw = e instanceof TypeError; }}
assert(threw, "undefined throws TypeError");
"#
    );

    run_in_bun(&script);
}

#[test]
fn bun_runtime_string_dispatch_small_large_and_edge_keys() {
    let target = BunTarget::default();

    let small_table = StringDispatchTable {
        scrutinee_js: "nextKey()".into(),
        arms: vec![
            StringDispatchArm {
                key: "/users/{}/profile".into(),
                body_js: "return \"braces\";".into(),
            },
            StringDispatchArm {
                key: "__proto__".into(),
                body_js: "return \"proto\";".into(),
            },
            StringDispatchArm {
                key: "a\"b\\n".into(),
                body_js: "return \"escaped\";".into(),
            },
            StringDispatchArm {
                key: "/users/{}/profile".into(),
                body_js: "return \"shadowed\";".into(),
            },
        ],
        default_js: Some("return \"miss\";".into()),
    };
    let small_js = target.emit_string_dispatch(&small_table, "_s");

    let mut large_arms: Vec<StringDispatchArm> = (0..20)
        .map(|i| StringDispatchArm {
            key: format!("/api/v1/item/{i}"),
            body_js: format!("return {i};"),
        })
        .collect();
    large_arms.push(StringDispatchArm {
        key: "constructor".into(),
        body_js: "return 900;".into(),
    });
    large_arms.push(StringDispatchArm {
        key: "/api/v1/item/0".into(),
        body_js: "return 999;".into(),
    });

    let large_table = StringDispatchTable {
        scrutinee_js: "nextKey()".into(),
        arms: large_arms,
        default_js: Some("return -1;".into()),
    };
    let hoisted = target.emit_hoisted_string_dispatch(&large_table, "_routeMap");
    let init_js = hoisted
        .table_init_js
        .expect("large table (>= 16 arms) must emit hoisted Map initializer");

    let script = format!(
        r#"
const assert = (c, m) => {{ if (!c) throw new Error("ASSERT: " + m); }};

let evalCount = 0;
let cur = "";
const nextKey = () => {{ evalCount++; return cur; }};

function dispatchSmall(k) {{
  evalCount = 0;
  cur = k;
  {small_js}
}}

assert(dispatchSmall("/users/{{}}/profile") === "braces" && evalCount === 1, "small braces + single eval");
assert(dispatchSmall("__proto__") === "proto" && evalCount === 1, "small __proto__");
assert(dispatchSmall("a\"b\\n") === "escaped" && evalCount === 1, "small escaped");
assert(dispatchSmall("toString") === "miss" && evalCount === 1, "small miss");

{init_js}
function dispatchLarge(k) {{
  evalCount = 0;
  cur = k;
  {dispatch_js}
}}

for (let i = 0; i < 20; i++) {{
  assert(dispatchLarge(`/api/v1/item/${{i}}`) === i && evalCount === 1, `large item ${{i}}`);
}}
assert(dispatchLarge("constructor") === 900 && evalCount === 1, "large constructor key");
assert(dispatchLarge("__proto__") === -1 && evalCount === 1, "large __proto__ safe miss");
assert(dispatchLarge("toString") === -1 && evalCount === 1, "large toString safe miss");
"#,
        dispatch_js = hoisted.dispatch_js
    );

    run_in_bun(&script);
}

#[test]
fn bun_runtime_bun_serve_http_roundtrip() {
    let target = BunTarget::default();
    let serve_expr = target.emit_serve(&BunServeSpec {
        port_js: Some("0".into()),
        hostname_js: Some("\"127.0.0.1\"".into()),
        routes: vec![
            BunRouteEntry {
                path: "/health".into(),
                target: BunRouteTarget::StaticResponse {
                    expr_js: "new Response(\"ok\")".into(),
                },
            },
            BunRouteEntry {
                path: "/users/:id".into(),
                target: BunRouteTarget::MethodMap(vec![
                    BunMethodRoute {
                        method: "GET".into(),
                        fn_js: "req=>Response.json({id:req.params.id,method:\"GET\"})".into(),
                    },
                    BunMethodRoute {
                        method: "POST".into(),
                        fn_js: "req=>Response.json({id:req.params.id,created:true},{status:201})"
                            .into(),
                    },
                ]),
            },
        ],
        fetch_js: Some("()=>new Response(\"fallback-404\",{status:404})".into()),
        error_js: None,
    });

    let script = format!(
        r#"
const assert = (c, m) => {{ if (!c) throw new Error("ASSERT: " + m); }};
const server = {serve_expr};
try {{
  const base = `http://127.0.0.1:${{server.port}}`;

  const r1 = await fetch(`${{base}}/health`);
  assert(r1.status === 200 && await r1.text() === "ok", "GET /health");

  const r2 = await fetch(`${{base}}/users/42`);
  assert(r2.status === 200, "GET /users/42 status");
  assert(await r2.text() === '{{"id":"42","method":"GET"}}', "GET /users/42 body");

  const r3 = await fetch(`${{base}}/users/99`, {{ method: "POST" }});
  assert(r3.status === 201, "POST /users/99 status");
  assert(await r3.text() === '{{"id":"99","created":true}}', "POST /users/99 body");

  const r4 = await fetch(`${{base}}/missing`);
  assert(r4.status === 404 && await r4.text() === "fallback-404", "GET /missing fallback");
}} finally {{
  server.stop(true);
}}
"#
    );

    run_in_bun(&script);
}

#[test]
fn bun_runtime_intrinsics_parity() {
    let target = BunTarget::default();

    let h_wy = target.emit_hash(BunHashAlgorithm::Wyhash, "s", None);
    let h_wy_seed = target.emit_hash(BunHashAlgorithm::Wyhash, "s", Some("7"));
    let h_wy32 = target.emit_hash(BunHashAlgorithm::Wyhash32, "s", None);
    let h_rapid = target.emit_hash(BunHashAlgorithm::Rapidhash, "s", None);
    let h_crc = target.emit_hash(BunHashAlgorithm::Crc32, "s", None);
    let h_adler = target.emit_hash(BunHashAlgorithm::Adler32, "s", None);
    let h_xx32 = target.emit_hash(BunHashAlgorithm::XxHash32, "s", None);
    let h_xx64 = target.emit_hash(BunHashAlgorithm::XxHash64, "s", None);
    let h_xx3 = target.emit_hash(BunHashAlgorithm::XxHash3, "s", None);

    let esc_html = target.emit_escape_html("raw");
    let utf8_len = target.emit_utf8_byte_length("raw");
    let utf8_te = target.emit_utf8_encode("raw", Some("te"));
    let utf8_buf = target.emit_utf8_encode("raw", None);
    let url_ok = target.emit_url_can_parse("u", None);
    let url_rel = target.emit_url_can_parse("u", Some("\"https://example.com\""));
    let reclaim = target
        .emit_array_buffer_reclaim("ab", Some(8192))
        .expect("8192 >= auto_free_min_bytes");
    let collect = target.emit_array_collect(&ArrayCollectSpec {
        length_js: "src.length".into(),
        out_var: "out".into(),
        index_var: "i".into(),
        elem_js: "src[i] * 3".into(),
    });
    let hole = target.emit_array_hole_check(&ArrayHoleCheckSpec {
        array_js: "sparse".into(),
        index_js: "idx".into(),
    });

    let script = format!(
        r#"
const assert = (c, m) => {{ if (!c) throw new Error("ASSERT: " + m); }};

// 1. Hashing
const s = "alloykit-bun-target";
assert(typeof ({h_wy}) === "bigint", "wyhash bigint");
assert(({h_wy}) !== ({h_wy_seed}), "wyhash seed changes output");
const w32 = {h_wy32};
assert(typeof w32 === "number" && w32 >= 0 && w32 <= 0xffffffff, "wyhash32 u32");
assert(typeof ({h_rapid}) === "bigint", "rapidhash bigint");
assert(typeof ({h_crc}) === "number", "crc32 number");
assert(typeof ({h_adler}) === "number", "adler32 number");
assert(typeof ({h_xx32}) === "number", "xxHash32 number");
assert(typeof ({h_xx64}) === "bigint", "xxHash64 bigint");
assert(typeof ({h_xx3}) === "bigint", "xxHash3 bigint");

// 2. HTML escaping parity
const re = /[&<>"']/g;
const map = {{ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#x27;" }};
for (const raw of ["", "plain text 123", '<a href="x">A & B\'s > C</a>', "日本語 & 🚀"]) {{
  const expected = raw.replace(re, (c) => map[c]);
  assert(({esc_html}) === expected, `escapeHTML parity for ${{raw}}`);
}}

// 3. UTF-8 byteLength & encoding parity
const te = new TextEncoder();
for (const raw of ["", "hello", "héllo", "日本語", "🚀🔥", "a\uD800b"]) {{
  const encodedRef = te.encode(raw);
  assert(({utf8_len}) === encodedRef.byteLength, `byteLength parity for ${{raw}}`);
  const a = {utf8_te};
  const b = {utf8_buf};
  assert(a.byteLength === encodedRef.byteLength, "te encode len");
  assert(b.byteLength === encodedRef.byteLength, "buf encode len");
  for (let k = 0; k < encodedRef.byteLength; k++) {{
    assert(a[k] === encodedRef[k] && b[k] === encodedRef[k], "byte parity");
  }}
}}

// 4. URL.canParse parity
const tryUrl = (u, b) => {{ try {{ new URL(u, b); return true; }} catch {{ return false; }} }};
for (const u of ["https://example.com/a", "not a url", "/relative/path", "://bad"]) {{
  assert(({url_ok}) === tryUrl(u), `canParse ${{u}}`);
  assert(({url_rel}) === tryUrl(u, "https://example.com"), `canParse rel ${{u}}`);
}}

// 5. ArrayBuffer reclamation
const ab = new ArrayBuffer(8192);
{reclaim};
assert(ab.detached === true && ab.byteLength === 0, "ArrayBuffer detached");

// 6. JSC new Array(n) collect
const src = [1, 2, 3, 4, 5];
{collect}
assert(JSON.stringify(out) === "[3,6,9,12,15]", "array collect");

// 7. JSC sparse-array hole check
const sparse = [10, , 30, , 50];
for (let idx = 0; idx < sparse.length; idx++) {{
  assert(({hole}) === Object.hasOwn(sparse, idx), `hole check idx=${{idx}}`);
}}
"#
    );

    run_in_bun(&script);
}
