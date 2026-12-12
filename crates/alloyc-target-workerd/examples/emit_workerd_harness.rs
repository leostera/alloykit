use alloyc_air::{
    ArrayHoleCheckSpec, BufferKind, BufferReclaimSpec, CryptoHashAlgorithm, JsonResponseSpec,
    LoopDeclKind, ObjectEntriesLoopSpec, PreAwaitDropSpec, StreamTransformSpec, StringDispatchArm,
    StringDispatchTable, UrlParseCheckSpec, UrlPathnameSpec, WebCryptoDigestSpec,
};
use alloyc_codegen_js::TargetCodegen;
use alloyc_target_workerd::{JsonUndefinedPolicy, WorkerdTarget};

fn build_dispatch_table(count: usize, include_proto: bool) -> StringDispatchTable {
    let mut arms: Vec<StringDispatchArm> = (0..count)
        .map(|i| StringDispatchArm {
            key: format!("/api/v1/resource/{i}"),
            body_js: format!("return {i};"),
        })
        .collect();
    if include_proto && count >= 3 {
        arms[count - 3].key = "__proto__".to_string();
        arms[count - 2].key = "constructor".to_string();
        arms[count - 1].key = "toString".to_string();
    }
    StringDispatchTable {
        scrutinee_js: "key".to_string(),
        arms,
        default_js: Some("return -1;".to_string()),
    }
}

fn emit_dispatch_fn(target: &WorkerdTarget, fn_name: &str, tbl_var: &str, table: &StringDispatchTable) -> String {
    let emitted = target.emit_hoisted_string_dispatch(table, tbl_var);
    let hoisted = emitted.hoisted_decl.unwrap_or_default();
    format!("{hoisted}\nfunction {fn_name}(key){{{}}}", emitted.dispatch_stmt)
}

fn emit_primitives_worker(target: &WorkerdTarget) -> String {
    let strict_target = target.with_json_undefined_policy(JsonUndefinedPolicy::StrictFetchTypeError);

    let json_ok = target.emit_json_response(&JsonResponseSpec {
        payload_js: "payload".into(),
        status_js: None,
        headers_js: None,
    });
    let json_created = target.emit_json_response(&JsonResponseSpec {
        payload_js: "payload".into(),
        status_js: Some("201".into()),
        headers_js: Some(r#"{"x-target":"workerd"}"#.into()),
    });
    let json_strict = strict_target.emit_json_response(&JsonResponseSpec {
        payload_js: "payload".into(),
        status_js: None,
        headers_js: None,
    });
    let json_preserialized = target.emit_pre_serialized_json_response(r#"{"ok":true,"static":1}"#, None);

    let dispatch6 = emit_dispatch_fn(target, "dispatch6", "__d6", &build_dispatch_table(6, false));
    let dispatch16 = emit_dispatch_fn(target, "dispatch16", "__d16", &build_dispatch_table(16, true));
    let dispatch32 = emit_dispatch_fn(target, "dispatch32", "__d32", &build_dispatch_table(32, true));

    let reclaim_owned = target
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "buf".into(),
            kind: BufferKind::TypedArray,
            static_byte_length: Some(8192),
            size_var_js: None,
        })
        .expect("8192 >= 4096 must emit reclaim");
    let reclaim_dynamic = target
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "view".into(),
            kind: BufferKind::TypedArray,
            static_byte_length: None,
            size_var_js: Some("sz".into()),
        })
        .expect("dynamic buffer must emit reclaim");
    let pre_await = target
        .emit_pre_await_drop(&PreAwaitDropSpec {
            bindings_js: vec!["bigPayload".into()],
        })
        .expect("workerd enables pre_await_drop");

    let url_can_parse = target.emit_url_can_parse(&UrlParseCheckSpec {
        input_js: "raw".into(),
    });
    let url_pathname = target.emit_url_pathname(&UrlPathnameSpec {
        url_expr_js: "raw".into(),
    });
    let crypto_digest = target.emit_web_crypto_digest(&WebCryptoDigestSpec {
        algorithm: CryptoHashAlgorithm::Sha256,
        data_js: "bytes".into(),
    });
    let crypto_uuid = target.emit_web_crypto_uuid();
    let stream_fixed = target.emit_stream_transform(&StreamTransformSpec {
        fixed_length_js: Some("len".into()),
    });
    let stream_identity = target.emit_stream_transform(&StreamTransformSpec {
        fixed_length_js: None,
    });
    let hole_check = target.emit_array_hole_check(&ArrayHoleCheckSpec {
        array_js: "arr".into(),
        index_js: "i".into(),
    });
    let entries_loop = target.emit_object_entries_loop(&ObjectEntriesLoopSpec {
        object_js: "obj".into(),
        key_var: "k".into(),
        value_var: "v".into(),
        decl_kind: LoopDeclKind::Const,
        body_js: "sum+=v;".into(),
        uid: 0,
    });

    let export_stmt = target.emit_worker_module_export("handleFetch");

    format!(
        r#"// Generated live by `alloyc-target-workerd` (`WorkerdTarget`).
{dispatch6}
{dispatch16}
{dispatch32}

function emitJsonOk(payload) {{ return {json_ok}; }}
function emitJsonCreated(payload) {{ return {json_created}; }}
function emitJsonStrict(payload) {{ return {json_strict}; }}
function emitJsonStatic() {{ return {json_preserialized}; }}

function checkUrl(raw) {{ return {url_can_parse}; }}
function extractPathname(raw) {{ return {url_pathname}; }}
function sha256(bytes) {{ return {crypto_digest}; }}
function makeUuid() {{ return {crypto_uuid}; }}
function makeFixedStream(len) {{ return {stream_fixed}; }}
function makeIdentityStream() {{ return {stream_identity}; }}

function countPresent(arr) {{
  let n = 0;
  for (let i = 0; i < arr.length; i++) if ({hole_check}) n++;
  return n;
}}

function sumObjectValues(obj) {{
  let sum = 0;
  {entries_loop}
  return sum;
}}

function reclaimOwnedBuffer() {{
  const buf = new Uint8Array(8192);
  let sum = 0;
  try {{
    buf[0] = 21;
    buf[8191] = 21;
    sum = buf[0] + buf[8191];
  }} finally {{
    {reclaim_owned}
  }}
  return {{ sum, detached: buf.buffer.detached, byteLength: buf.buffer.byteLength }};
}}

function reclaimDynamicBuffer(arg) {{
  const sz = arg;
  const view = new Uint8Array(sz);
  let first = 0;
  try {{
    view[0] = 77;
    first = view[0];
  }} finally {{
    {reclaim_dynamic}
  }}
  return {{ first, detached: view.buffer.detached, byteLength: view.buffer.byteLength }};
}}

async function preAwaitDropCheck() {{
  let bigPayload = "x".repeat(262144);
  const summary = bigPayload.length;
  {pre_await}
  await Promise.resolve();
  return {{ summary, cleared: bigPayload === undefined }};
}}

// Baseline reference implementations for parity & microbenchmarks
const SHARED_JSON_HEADERS = {{ "content-type": "application/json" }};
function baselineJsonOk(payload) {{
  return new Response(JSON.stringify(payload), {{ status: 200, headers: SHARED_JSON_HEADERS }});
}}
function baselineUrlCanParse(raw) {{
  try {{ new URL(raw); return true; }} catch {{ return false; }}
}}
function baselinePathname(raw) {{
  return new URL(raw).pathname;
}}

const ROUTES_16 = Array.from({{ length: 16 }}, (_, i) => i < 13 ? "/api/v1/resource/" + i : ["__proto__", "constructor", "toString"][i - 13]);
const MAP_16 = new Map(ROUTES_16.map((k, i) => [k, i]));
function baselineMapDispatch16(key) {{
  switch (MAP_16.get(key)) {{
    case 0: return 0; case 1: return 1; case 2: return 2; case 3: return 3;
    case 4: return 4; case 5: return 5; case 6: return 6; case 7: return 7;
    case 8: return 8; case 9: return 9; case 10: return 10; case 11: return 11;
    case 12: return 12; case 13: return 13; case 14: return 14; case 15: return 15;
    default: return -1;
  }}
}}
function baselineLinearDispatch16(key) {{
  for (let i = 0; i < ROUTES_16.length; i++) if (ROUTES_16[i] === key) return i;
  return -1;
}}

const ROUTES_32 = Array.from({{ length: 32 }}, (_, i) => i < 29 ? "/api/v1/resource/" + i : ["__proto__", "constructor", "toString"][i - 29]);
const MAP_32 = new Map(ROUTES_32.map((k, i) => [k, i]));
function baselineMapDispatch32(key) {{
  const idx = MAP_32.get(key);
  return idx === undefined ? -1 : idx;
}}

const STREAM_CHUNK_64K = new Uint8Array(65536);
async function pipeNativeBody(stream, chunk) {{
  const src = new Response(chunk).body;
  const out = await new Response(src.pipeThrough(stream)).arrayBuffer();
  return new Uint8Array(out);
}}

async function handleFetch(req) {{
  const u = new URL(req.url);
  if (u.pathname === "/health") return new Response("ok");
  if (u.pathname === "/verify") {{
    const sample = {{ ok: true, id: "usr_42", roles: ["admin", "ops"] }};
    const rFast = emitJsonOk(sample);
    const rBase = baselineJsonOk(sample);
    const rCreated = emitJsonCreated(sample);
    const rStatic = emitJsonStatic();

    let strictThrows = false;
    try {{ emitJsonStrict(undefined); }} catch (e) {{ strictThrows = e instanceof TypeError; }}

    const d6 = [0, 1, 2, 3, 4, 5].map((i) => dispatch6("/api/v1/resource/" + i)).concat([dispatch6("/miss")]);
    const d16 = ROUTES_16.map((k) => dispatch16(k)).concat([dispatch16("/miss")]);
    const d16Base = ROUTES_16.map((k) => baselineMapDispatch16(k)).concat([baselineMapDispatch16("/miss")]);
    const d32 = ROUTES_32.map((k) => dispatch32(k)).concat([dispatch32("/miss")]);
    const d32Base = ROUTES_32.map((k) => baselineMapDispatch32(k)).concat([baselineMapDispatch32("/miss")]);

    const ownedReclaim = reclaimOwnedBuffer();
    const dynOwned = reclaimDynamicBuffer(8192);
    const callerAb = new ArrayBuffer(8192);
    const dynBorrowed = reclaimDynamicBuffer(callerAb);
    const dropRes = await preAwaitDropCheck();

    const urls = [
      "https://api.example.com/v1/users?a=1#top",
      "https://example.com",
      "https://example.com/",
      "https://example.com?a=1/b",
      "https://example.com#frag/slash",
      "https://example.com/users#a?b=1",
      "https://[::1]:8787/api/v2/items?q=1",
      "http://localhost:8787/a%20b/c",
    ];
    const invalidUrls = ["not a url", "://bad", "", "http://"];
    const urlCanParseMatch = [...urls, ...invalidUrls].every((s) => checkUrl(s) === baselineUrlCanParse(s));
    const urlPathnameMatch = urls.every((s) => extractPathname(s) === baselinePathname(s));

    const digestBuf = await sha256(new TextEncoder().encode("alloykit-workerd"));
    const digestHex = Array.from(new Uint8Array(digestBuf), (b) => b.toString(16).padStart(2, "0")).join("");
    const uuid = makeUuid();

    const payloadBytes = new TextEncoder().encode("hello-workerd-streams");
    const fixedOut = await pipeNativeBody(makeFixedStream(payloadBytes.byteLength), payloadBytes);
    const identOut = await pipeNativeBody(makeIdentityStream(), payloadBytes);
    const stdOut = await pipeNativeBody(new TransformStream(), payloadBytes);
    const dec = new TextDecoder();

    const sparse = [1, , 3, , 5];
    const holeCount = countPresent(sparse);
    const objSum = sumObjectValues({{ a: 10, b: 20, c: 12 }});

    return Response.json({{
      jsonOkMatch: rFast.status === rBase.status && rFast.headers.get("content-type") === rBase.headers.get("content-type") && (await rFast.text()) === (await rBase.text()),
      jsonCreatedOk: rCreated.status === 201 && rCreated.headers.get("x-target") === "workerd" && rCreated.headers.get("content-type") === "application/json",
      jsonStaticOk: rStatic.status === 200 && (await rStatic.text()) === '{{"ok":true,"static":1}}',
      strictThrows,
      dispatch6Ok: JSON.stringify(d6) === JSON.stringify([0, 1, 2, 3, 4, 5, -1]),
      dispatch16Ok: JSON.stringify(d16) === JSON.stringify(d16Base),
      dispatch32Ok: JSON.stringify(d32) === JSON.stringify(d32Base),
      ownedReclaim,
      dynOwned,
      dynBorrowedPreserved: !callerAb.detached && callerAb.byteLength === 8192 && !dynBorrowed.detached,
      dropRes,
      urlCanParseMatch,
      urlPathnameMatch,
      digestHex,
      uuidValid: /^[0-9a-f]{{8}}-[0-9a-f]{{4}}-4[0-9a-f]{{3}}-[89ab][0-9a-f]{{3}}-[0-9a-f]{{12}}$/.test(uuid),
      streamsMatch: dec.decode(fixedOut) === "hello-workerd-streams" && dec.decode(identOut) === "hello-workerd-streams" && dec.decode(stdOut) === "hello-workerd-streams",
      holeCount,
      objSum,
    }});
  }}

  if (u.pathname === "/op") {{
    const op = u.searchParams.get("name") || "noop";
    const n = Number(u.searchParams.get("n") || "0");
    if (op === "noop") return new Response("0");
    let acc = 0;
    const payload = {{ ok: true, id: "usr_42", roles: ["admin", "ops"], count: 7 }};
    if (op === "json_fast") {{
      for (let i = 0; i < n; i++) acc += emitJsonOk(payload).status;
    }} else if (op === "json_static") {{
      for (let i = 0; i < n; i++) acc += emitJsonStatic().status;
    }} else if (op === "json_base") {{
      for (let i = 0; i < n; i++) acc += baselineJsonOk(payload).status;
    }} else if (op === "dispatch16_nullproto") {{
      const keys = [...ROUTES_16, "/miss"];
      for (let i = 0; i < n; i++) acc += dispatch16(keys[i % keys.length]);
    }} else if (op === "dispatch16_map") {{
      const keys = [...ROUTES_16, "/miss"];
      for (let i = 0; i < n; i++) acc += baselineMapDispatch16(keys[i % keys.length]);
    }} else if (op === "dispatch16_linear") {{
      const keys = [...ROUTES_16, "/miss"];
      for (let i = 0; i < n; i++) acc += baselineLinearDispatch16(keys[i % keys.length]);
    }} else if (op === "dispatch32_nullproto") {{
      const keys = [...ROUTES_32, "/miss"];
      for (let i = 0; i < n; i++) acc += dispatch32(keys[i % keys.length]);
    }} else if (op === "dispatch32_map") {{
      const keys = [...ROUTES_32, "/miss"];
      for (let i = 0; i < n; i++) acc += baselineMapDispatch32(keys[i % keys.length]);
    }} else if (op === "url_canparse_fast") {{
      const samples = ["https://api.example.com/v1/users?a=1", "not-a-valid-url"];
      for (let i = 0; i < n; i++) acc += checkUrl(samples[i & 1]) ? 1 : 0;
    }} else if (op === "url_canparse_base") {{
      const samples = ["https://api.example.com/v1/users?a=1", "not-a-valid-url"];
      for (let i = 0; i < n; i++) acc += baselineUrlCanParse(samples[i & 1]) ? 1 : 0;
    }} else if (op === "pathname_fast") {{
      for (let i = 0; i < n; i++) acc += extractPathname("https://api.example.com/v1/users/42?role=admin").length;
    }} else if (op === "pathname_base") {{
      for (let i = 0; i < n; i++) acc += baselinePathname("https://api.example.com/v1/users/42?role=admin").length;
    }} else if (op === "stream_identity") {{
      for (let i = 0; i < n; i++) acc += (await pipeNativeBody(makeIdentityStream(), STREAM_CHUNK_64K)).byteLength;
    }} else if (op === "stream_fixed") {{
      for (let i = 0; i < n; i++) acc += (await pipeNativeBody(makeFixedStream(65536), STREAM_CHUNK_64K)).byteLength;
    }} else if (op === "stream_standard") {{
      for (let i = 0; i < n; i++) acc += (await pipeNativeBody(new TransformStream(), STREAM_CHUNK_64K)).byteLength;
    }}
    return new Response(String(acc));
  }}

  return new Response("Not Found", {{ status: 404 }});
}}

{export_stmt}
"#
    )
}

fn main() {
    let target = WorkerdTarget::default();
    let worker_js = emit_primitives_worker(&target);
    let report = target.validate_bundle(&worker_js);
    assert!(
        report.is_valid(),
        "emitted workerd harness violated Workers runtime constraints: {:?}",
        report.violations
    );
    print!("{worker_js}");
}
