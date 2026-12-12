use alloyc_air::{
    ArrayHoleCheckSpec, BufferKind, BufferReclaimSpec, CryptoHashAlgorithm, JsonResponseSpec,
    LoopDeclKind, ObjectEntriesLoopSpec, PreAwaitDropSpec, StreamTransformSpec, StringDispatchArm,
    StringDispatchTable, UrlParseCheckSpec, UrlPathnameSpec, WebCryptoDigestSpec,
};
use alloyc_codegen_js::TargetCodegen;
use alloyc_target_workerd::{
    emit_abort_signal_timeout, emit_encode_into, emit_fast_query_get, emit_hoisted_json_response,
    emit_hoisted_text_decoder, emit_html_rewriter, emit_monomorphic_clone, emit_redirect_response,
    emit_streaming_digest, emit_zero_copy_subarray, AbortTimeoutSpec, CloneFieldSpec,
    EncodeIntoSpec, HoistedJsonPayload, HoistedJsonResponseSpec, HtmlRewriterRule,
    HtmlRewriterSpec, JsonUndefinedPolicy, MonomorphicCloneSpec, QueryParamGetSpec,
    RedirectResponseSpec, RedirectUrlKind, StreamingDigestSpec, WorkerdTarget, ZeroCopySliceSpec,
};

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

fn emit_dispatch_fn(
    target: &WorkerdTarget,
    fn_name: &str,
    tbl_var: &str,
    table: &StringDispatchTable,
) -> String {
    let emitted = target.emit_hoisted_string_dispatch(table, tbl_var);
    let hoisted = emitted.hoisted_decl.unwrap_or_default();
    format!("{hoisted}\nfunction {fn_name}(key){{{}}}", emitted.dispatch_stmt)
}

struct EmittedSnippets {
    hoisted_block: String,
    json_ok: String,
    json_created: String,
    json_strict: String,
    json_preserialized: String,
    json_hoisted_dyn: String,
    json_hoisted_static: String,
    redir_abs: String,
    reclaim_owned: String,
    reclaim_dynamic: String,
    pre_await: String,
    url_can_parse: String,
    url_pathname: String,
    query_sort: String,
    encode_into_expr: String,
    subarray_expr: String,
    mono_clone_expr: String,
    abort_timeout_expr: String,
    crypto_digest: String,
    stream_digest: String,
    crypto_uuid: String,
    stream_fixed: String,
    stream_identity: String,
    html_rewriter: String,
    hole_check: String,
    entries_loop: String,
    export_stmt: String,
}

fn collect_snippets(target: &WorkerdTarget) -> EmittedSnippets {
    let strict_target = target.with_json_undefined_policy(JsonUndefinedPolicy::StrictFetchTypeError);

    let dispatch6 = emit_dispatch_fn(target, "dispatch6", "__d6", &build_dispatch_table(6, false));
    let dispatch16 = emit_dispatch_fn(target, "dispatch16", "__d16", &build_dispatch_table(16, true));
    let dispatch32 = emit_dispatch_fn(target, "dispatch32", "__d32", &build_dispatch_table(32, true));

    let hoisted_dyn = emit_hoisted_json_response(&HoistedJsonResponseSpec {
            headers_var: "__HJ0".into(),
            init_var: "__IJ0".into(),
            status: 200,
            extra_headers: vec![],
            payload: HoistedJsonPayload::DynamicExpr("payload".into()),
        })
        .expect("valid hoisted dyn json");
    let hoisted_static = emit_hoisted_json_response(&HoistedJsonResponseSpec {
            headers_var: "__HJ1".into(),
            init_var: "__IJ1".into(),
            status: 200,
            extra_headers: vec![],
            payload: HoistedJsonPayload::PreSerializedJson(r#"{"ok":true,"static":1}"#.into()),
        })
        .expect("valid hoisted static json");
    let enc_into = emit_encode_into(&EncodeIntoSpec {
        encoder_var: "__TE".into(),
        scratch_var: "__SB".into(),
        scratch_bytes: 2048,
        input_js: "str".into(),
    })
    .expect("valid encodeInto");
    let td_decl = emit_hoisted_text_decoder("__TD").expect("valid td");

    let hoisted_block = format!(
        "{dispatch6}\n{dispatch16}\n{dispatch32}\n{}\n{}\n{}\n{td_decl}",
        hoisted_dyn.hoisted_decl, hoisted_static.hoisted_decl, enc_into.hoisted_decl
    );

    EmittedSnippets {
        hoisted_block,
        json_ok: target.emit_json_response(&JsonResponseSpec {
            payload_js: "payload".into(),
            status_js: None,
            headers_js: None,
        }),
        json_created: target.emit_json_response(&JsonResponseSpec {
            payload_js: "payload".into(),
            status_js: Some("201".into()),
            headers_js: Some(r#"{"x-target":"workerd"}"#.into()),
        }),
        json_strict: strict_target.emit_json_response(&JsonResponseSpec {
            payload_js: "payload".into(),
            status_js: None,
            headers_js: None,
        }),
        json_preserialized: target.emit_pre_serialized_json_response(r#"{"ok":true,"static":1}"#, None),
        json_hoisted_dyn: hoisted_dyn.expr_js,
        json_hoisted_static: hoisted_static.expr_js,
        redir_abs: emit_redirect_response(&RedirectResponseSpec {
                location_js: "loc".into(),
                status: 302,
                url_kind: RedirectUrlKind::Absolute,
            })
            .expect("valid redirect"),
        reclaim_owned: target
            .emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "buf".into(),
                kind: BufferKind::TypedArray,
                static_byte_length: Some(8192),
                size_var_js: None,
            })
            .expect("8192 >= 4096 must emit reclaim"),
        reclaim_dynamic: target
            .emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "view".into(),
                kind: BufferKind::TypedArray,
                static_byte_length: None,
                size_var_js: Some("sz".into()),
            })
            .expect("dynamic buffer must emit reclaim"),
        pre_await: target
            .emit_pre_await_drop(&PreAwaitDropSpec {
                bindings_js: vec!["bigPayload".into()],
            })
            .expect("workerd enables pre_await_drop"),
        url_can_parse: target.emit_url_can_parse(&UrlParseCheckSpec {
            input_js: "raw".into(),
        }),
        url_pathname: target.emit_url_pathname(&UrlPathnameSpec {
            url_expr_js: "raw".into(),
        }),
        query_sort: emit_fast_query_get(&QueryParamGetSpec {
            url_expr_js: "raw".into(),
            key: "sort".into(),
        }),
        encode_into_expr: enc_into.expr_js,
        subarray_expr: emit_zero_copy_subarray(&ZeroCopySliceSpec {
            view_js: "bytes".into(),
            start_js: "1024".into(),
            end_js: Some("33792".into()),
        }),
        mono_clone_expr: emit_monomorphic_clone(&MonomorphicCloneSpec {
            source_js: "src".into(),
            fields: vec![
                CloneFieldSpec {
                    key: "ok".into(),
                    value_expr_js: None,
                },
                CloneFieldSpec {
                    key: "id".into(),
                    value_expr_js: None,
                },
                CloneFieldSpec {
                    key: "roles".into(),
                    value_expr_js: Some("[src.roles[0],src.roles[1]]".into()),
                },
                CloneFieldSpec {
                    key: "count".into(),
                    value_expr_js: None,
                },
            ],
        }),
        abort_timeout_expr: emit_abort_signal_timeout(&AbortTimeoutSpec {
            timeout_ms_js: "5000".into(),
        }),
        crypto_digest: target.emit_web_crypto_digest(&WebCryptoDigestSpec {
            algorithm: CryptoHashAlgorithm::Sha256,
            data_js: "bytes".into(),
        }),
        stream_digest: emit_streaming_digest(&StreamingDigestSpec {
            algorithm: CryptoHashAlgorithm::Sha256,
            readable_stream_js: "bodyStream".into(),
        }),
        crypto_uuid: target.emit_web_crypto_uuid(),
        stream_fixed: target.emit_stream_transform(&StreamTransformSpec {
            fixed_length_js: Some("len".into()),
        }),
        stream_identity: target.emit_stream_transform(&StreamTransformSpec {
            fixed_length_js: None,
        }),
        html_rewriter: emit_html_rewriter(&HtmlRewriterSpec {
            rules: vec![HtmlRewriterRule {
                selector: "title".into(),
                handler_js: r#"{element(e){e.setInnerContent("AlloyKit")}}"#.into(),
            }],
            document_handler_js: None,
            response_js: "resp".into(),
        }),
        hole_check: target.emit_array_hole_check(&ArrayHoleCheckSpec {
            array_js: "arr".into(),
            index_js: "i".into(),
        }),
        entries_loop: target.emit_object_entries_loop(&ObjectEntriesLoopSpec {
            object_js: "obj".into(),
            key_var: "k".into(),
            value_var: "v".into(),
            decl_kind: LoopDeclKind::Const,
            body_js: "sum+=v;".into(),
            uid: 0,
        }),
        export_stmt: target.emit_worker_module_export("handleFetch"),
    }
}

fn emit_primitives_worker(target: &WorkerdTarget) -> String {
    let s = collect_snippets(target);
    format!(
        r#"// Generated live by `alloyc-target-workerd` (`WorkerdTarget`).
{hoisted_block}

function emitJsonOk(payload) {{ return {json_ok}; }}
function emitJsonCreated(payload) {{ return {json_created}; }}
function emitJsonStrict(payload) {{ return {json_strict}; }}
function emitJsonStatic() {{ return {json_preserialized}; }}
function emitJsonHoistedDyn(payload) {{ return {json_hoisted_dyn}; }}
function emitJsonHoistedStatic() {{ return {json_hoisted_static}; }}
function emitRedirectFast(loc) {{ return {redir_abs}; }}

function checkUrl(raw) {{ return {url_can_parse}; }}
function extractPathname(raw) {{ return {url_pathname}; }}
function extractSortQuery(raw) {{ return {query_sort}; }}
function encodeIntoScratch(str) {{ return {encode_into_expr}; }}
function decodeHoisted(bytes) {{ return __TD.decode(bytes); }}
function sliceZeroCopy(bytes) {{ return {subarray_expr}; }}
function cloneMono(src) {{ return {mono_clone_expr}; }}
function makeAbortTimeout() {{ return {abort_timeout_expr}; }}
function sha256(bytes) {{ return {crypto_digest}; }}
function sha256Stream(bodyStream) {{ return {stream_digest}; }}
function makeUuid() {{ return {crypto_uuid}; }}
function makeFixedStream(len) {{ return {stream_fixed}; }}
function makeIdentityStream() {{ return {stream_identity}; }}
function rewriteHtml(resp) {{ return {html_rewriter}; }}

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

// Baseline reference implementations for parity & JSG boundary microbenchmarks
function baselineJsonFresh(payload) {{
  return new Response(JSON.stringify(payload), {{ status: 200, headers: {{ "content-type": "application/json" }} }});
}}
function baselineRedirect(loc) {{
  return new Response(null, {{ status: 302, headers: {{ location: loc }} }});
}}
function baselineUrlCanParse(raw) {{
  try {{ new URL(raw); return true; }} catch {{ return false; }}
}}
function baselinePathname(raw) {{
  return new URL(raw).pathname;
}}
function baselineQueryUrl(raw) {{
  return new URL(raw).searchParams.get("sort");
}}
function baselineQueryUsp(raw) {{
  const q = raw.indexOf("?");
  return q === -1 ? null : new URLSearchParams(raw.slice(q + 1)).get("sort");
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
const SAMPLE_TEXT = "hello-cloudflare-workerd-v8-jsg-boundary-crossing-benchmark-payload-1234567890";
const SAMPLE_1K_BYTES = __TE.encode("a".repeat(1024));
const SAMPLE_QUERY_URL = "https://api.example.com/v1/users/42?role=admin&page=3&sort=desc#top";

async function pipeNativeBody(stream, chunk) {{
  const src = new Response(chunk).body;
  const out = await new Response(src.pipeThrough(stream)).arrayBuffer();
  return new Uint8Array(out);
}}

async function handleFetch(req) {{
  const u = new URL(req.url);
  if (u.pathname === "/health") return new Response("ok");
  if (u.pathname === "/verify") {{
    const sample = {{ ok: true, id: "usr_42", roles: ["admin", "ops"], count: 7 }};
    const rFast = emitJsonOk(sample);
    const rHoistedDyn = emitJsonHoistedDyn(sample);
    const rHoistedStatic = emitJsonHoistedStatic();
    const rBase = baselineJsonFresh(sample);
    const rCreated = emitJsonCreated(sample);
    const rStatic = emitJsonStatic();
    const rRedir = emitRedirectFast("https://example.com/ok");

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
    const queryUrls = [
      SAMPLE_QUERY_URL,
      "https://example.com/a?sort=asc+1&x=2#sort=fake",
      "https://example.com/a?sort=a%2Fb",
      "https://example.com/a?sort",
      "https://example.com/a?x=1",
    ];
    const queryScanMatch = queryUrls.every((s) => extractSortQuery(s) === baselineQueryUrl(s));

    const encRes = encodeIntoScratch(SAMPLE_TEXT);
    const codecMatch = decodeHoisted(__SB.subarray(0, encRes.written)) === SAMPLE_TEXT;
    const subView = sliceZeroCopy(STREAM_CHUNK_64K);
    const subarrayZeroCopy = subView.byteLength === 32768 && subView.buffer === STREAM_CHUNK_64K.buffer;
    const cloned = cloneMono(sample);
    const cloneMatch = JSON.stringify(cloned) === JSON.stringify(sample) && cloned !== sample && cloned.roles !== sample.roles;
    const abortOk = makeAbortTimeout() instanceof AbortSignal;

    const digestInput = __TE.encode("alloykit-workerd");
    const digestBuf = await sha256(digestInput);
    const streamDigestBuf = await sha256Stream(new Response(digestInput).body);
    const toHex = (b) => Array.from(new Uint8Array(b), (x) => x.toString(16).padStart(2, "0")).join("");
    const digestHex = toHex(digestBuf);
    const streamDigestMatch = toHex(streamDigestBuf) === digestHex;
    const uuid = makeUuid();

    const payloadBytes = __TE.encode("hello-workerd-streams");
    const fixedOut = await pipeNativeBody(makeFixedStream(payloadBytes.byteLength), payloadBytes);
    const identOut = await pipeNativeBody(makeIdentityStream(), payloadBytes);
    const stdOut = await pipeNativeBody(new TransformStream(), payloadBytes);

    const htmlOut = await rewriteHtml(new Response("<html><head><title>Old</title></head><body>Ok</body></html>", {{ headers: {{ "content-type": "text/html" }} }})).text();

    const sparse = [1, , 3, , 5];
    const holeCount = countPresent(sparse);
    const objSum = sumObjectValues({{ a: 10, b: 20, c: 12 }});

    const baseText = await rBase.text();
    return Response.json({{
      jsonOkMatch: rFast.status === rBase.status && rFast.headers.get("content-type") === rBase.headers.get("content-type") && (await rFast.text()) === baseText,
      jsonHoistedDynMatch: rHoistedDyn.status === 200 && rHoistedDyn.headers.get("content-type") === "application/json" && (await rHoistedDyn.text()) === baseText,
      jsonHoistedStaticMatch: rHoistedStatic.status === 200 && rHoistedStatic.headers.get("content-type") === "application/json" && (await rHoistedStatic.text()) === '{{"ok":true,"static":1}}',
      jsonCreatedOk: rCreated.status === 201 && rCreated.headers.get("x-target") === "workerd" && rCreated.headers.get("content-type") === "application/json",
      jsonStaticOk: rStatic.status === 200 && (await rStatic.text()) === '{{"ok":true,"static":1}}',
      redirectOk: rRedir.status === 302 && rRedir.headers.get("location") === "https://example.com/ok",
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
      queryScanMatch,
      codecMatch,
      subarrayZeroCopy,
      cloneMatch,
      abortOk,
      digestHex,
      streamDigestMatch,
      uuidValid: /^[0-9a-f]{{8}}-[0-9a-f]{{4}}-4[0-9a-f]{{3}}-[89ab][0-9a-f]{{3}}-[0-9a-f]{{12}}$/.test(uuid),
      streamsMatch: decodeHoisted(fixedOut) === "hello-workerd-streams" && decodeHoisted(identOut) === "hello-workerd-streams" && decodeHoisted(stdOut) === "hello-workerd-streams",
      htmlRewriterOk: htmlOut.includes("<title>AlloyKit</title>"),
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
    if (op === "json_fresh_base") {{
      for (let i = 0; i < n; i++) acc += baselineJsonFresh(payload).status;
    }} else if (op === "json_response_json") {{
      for (let i = 0; i < n; i++) acc += emitJsonOk(payload).status;
    }} else if (op === "json_hoisted_dyn") {{
      for (let i = 0; i < n; i++) acc += emitJsonHoistedDyn(payload).status;
    }} else if (op === "json_hoisted_static") {{
      for (let i = 0; i < n; i++) acc += emitJsonHoistedStatic().status;
    }} else if (op === "redirect_fast") {{
      for (let i = 0; i < n; i++) acc += emitRedirectFast("https://example.com/ok").status;
    }} else if (op === "redirect_base") {{
      for (let i = 0; i < n; i++) acc += baselineRedirect("https://example.com/ok").status;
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
      for (let i = 0; i < n; i++) acc += extractPathname(SAMPLE_QUERY_URL).length;
    }} else if (op === "pathname_base") {{
      for (let i = 0; i < n; i++) acc += baselinePathname(SAMPLE_QUERY_URL).length;
    }} else if (op === "query_fast") {{
      for (let i = 0; i < n; i++) acc += (extractSortQuery(SAMPLE_QUERY_URL) || "").length;
    }} else if (op === "query_usp") {{
      for (let i = 0; i < n; i++) acc += (baselineQueryUsp(SAMPLE_QUERY_URL) || "").length;
    }} else if (op === "query_url") {{
      for (let i = 0; i < n; i++) acc += (baselineQueryUrl(SAMPLE_QUERY_URL) || "").length;
    }} else if (op === "te_fresh") {{
      for (let i = 0; i < n; i++) acc += new TextEncoder().encode(SAMPLE_TEXT).byteLength;
    }} else if (op === "te_hoisted") {{
      for (let i = 0; i < n; i++) acc += __TE.encode(SAMPLE_TEXT).byteLength;
    }} else if (op === "te_encode_into") {{
      for (let i = 0; i < n; i++) acc += encodeIntoScratch(SAMPLE_TEXT).written;
    }} else if (op === "td_fresh") {{
      for (let i = 0; i < n; i++) acc += new TextDecoder().decode(SAMPLE_1K_BYTES).length;
    }} else if (op === "td_hoisted") {{
      for (let i = 0; i < n; i++) acc += decodeHoisted(SAMPLE_1K_BYTES).length;
    }} else if (op === "clone_structured") {{
      for (let i = 0; i < n; i++) acc += structuredClone(payload).roles.length;
    }} else if (op === "clone_mono") {{
      for (let i = 0; i < n; i++) acc += cloneMono(payload).roles.length;
    }} else if (op === "u8_slice") {{
      for (let i = 0; i < n; i++) acc += STREAM_CHUNK_64K.slice(1024, 33792).byteLength;
    }} else if (op === "u8_subarray") {{
      for (let i = 0; i < n; i++) acc += sliceZeroCopy(STREAM_CHUNK_64K).byteLength;
    }} else if (op === "abort_timeout") {{
      for (let i = 0; i < n; i++) acc += makeAbortTimeout().aborted ? 1 : 0;
    }} else if (op === "abort_controller") {{
      for (let i = 0; i < n; i++) {{ const ac = new AbortController(); const t = setTimeout(() => ac.abort(), 5000); clearTimeout(t); acc += ac.signal.aborted ? 1 : 0; }}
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
"#,
        hoisted_block = s.hoisted_block,
        json_ok = s.json_ok,
        json_created = s.json_created,
        json_strict = s.json_strict,
        json_preserialized = s.json_preserialized,
        json_hoisted_dyn = s.json_hoisted_dyn,
        json_hoisted_static = s.json_hoisted_static,
        redir_abs = s.redir_abs,
        reclaim_owned = s.reclaim_owned,
        reclaim_dynamic = s.reclaim_dynamic,
        pre_await = s.pre_await,
        url_can_parse = s.url_can_parse,
        url_pathname = s.url_pathname,
        query_sort = s.query_sort,
        encode_into_expr = s.encode_into_expr,
        subarray_expr = s.subarray_expr,
        mono_clone_expr = s.mono_clone_expr,
        abort_timeout_expr = s.abort_timeout_expr,
        crypto_digest = s.crypto_digest,
        stream_digest = s.stream_digest,
        crypto_uuid = s.crypto_uuid,
        stream_fixed = s.stream_fixed,
        stream_identity = s.stream_identity,
        html_rewriter = s.html_rewriter,
        hole_check = s.hole_check,
        entries_loop = s.entries_loop,
        export_stmt = s.export_stmt,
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
