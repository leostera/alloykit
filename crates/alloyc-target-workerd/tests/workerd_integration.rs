use alloyc_air::{
    ArrayHoleCheckSpec, BufferKind, BufferReclaimSpec, CryptoHashAlgorithm, JsonResponseSpec,
    LoopDeclKind, ObjectEntriesLoopSpec, PreAwaitDropSpec, StreamTransformSpec, StringDispatchArm,
    StringDispatchTable, UrlParseCheckSpec, UrlPathnameSpec, WebCryptoDigestSpec,
};
use alloyc_codegen_js::TargetCodegen;
use alloyc_target_workerd::{
    emit_abort_signal_timeout, emit_edge_cache_read_through, emit_encode_into, emit_fast_query_get,
    emit_hoisted_json_response, emit_hoisted_text_decoder, emit_html_rewriter,
    emit_monomorphic_clone, emit_redirect_response, emit_streaming_digest, emit_zero_copy_subarray,
    AbortTimeoutSpec, CloneFieldSpec, EdgeCacheSpec, EncodeIntoSpec, HoistedJsonPayload,
    HoistedJsonResponseSpec, HtmlRewriterRule, HtmlRewriterSpec, JsonUndefinedPolicy,
    MonomorphicCloneSpec, QueryParamGetSpec, RedirectResponseSpec, RedirectUrlKind,
    StaticHeaderEntry, StreamingDigestSpec, WorkerdCompatibilityDate, WorkerdConfig,
    WorkerdConstraintKind, WorkerdIsolateLimits, WorkerdStreamMode, WorkerdTarget,
    ZeroCopySliceSpec,
};

#[test]
fn target_codegen_trait_object_works_for_workerd() {
    let target = WorkerdTarget::default();
    let dyn_target: &dyn TargetCodegen = &target;

    assert_eq!(dyn_target.profile().triple, "cloudflare-workerd-v8");
    assert_eq!(
        dyn_target.emit_json_response(&JsonResponseSpec {
            payload_js: "payload".into(),
            status_js: None,
            headers_js: None,
        }),
        "Response.json(payload)"
    );
    assert_eq!(
        dyn_target.emit_url_can_parse(&UrlParseCheckSpec {
            input_js: "u".into(),
        }),
        "URL.canParse(u)"
    );
    assert_eq!(
        dyn_target.emit_stream_transform(&StreamTransformSpec {
            fixed_length_js: Some("n".into()),
        }),
        "new FixedLengthStream(n)"
    );
    assert_eq!(
        dyn_target.emit_stream_transform(&StreamTransformSpec {
            fixed_length_js: None,
        }),
        "new IdentityTransformStream()"
    );
    assert_eq!(dyn_target.emit_web_crypto_uuid(), "crypto.randomUUID()");
    assert_eq!(
        dyn_target.emit_web_crypto_digest(&WebCryptoDigestSpec {
            algorithm: CryptoHashAlgorithm::Sha384,
            data_js: "buf".into(),
        }),
        r#"crypto.subtle.digest("SHA-384",buf)"#
    );
}

#[test]
fn custom_workerd_config_overrides_profile_and_policies() {
    let compat = WorkerdCompatibilityDate::parse("2026-01-01").expect("valid compat date");
    let mut limits = WorkerdIsolateLimits::free();
    limits.auto_free_min_bytes = 2048;

    let target = WorkerdTarget::new(WorkerdConfig {
        compatibility_date: compat,
        limits,
        json_undefined_policy: JsonUndefinedPolicy::StrictFetchTypeError,
        stream_mode: WorkerdStreamMode::StandardTransformStream,
        string_dispatch_threshold_override: Some(4),
    });

    assert_eq!(target.profile().auto_free_min_bytes, 2048);
    assert_eq!(target.profile().string_dispatch_threshold, 4);
    assert_eq!(target.config.limits.max_cpu_ms, 10);
    assert_eq!(target.config.limits.max_subrequests, 50);

    // 2048 meets custom threshold -> emits reclaim
    assert!(target
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "b".into(),
            kind: BufferKind::ArrayBuffer,
            static_byte_length: Some(2048),
            size_var_js: None,
        })
        .is_some());

    // 4 arms meets overridden threshold -> hoisted null-proto table
    let arms: Vec<StringDispatchArm> = (0..4)
        .map(|i| StringDispatchArm {
            key: format!("k{i}"),
            body_js: format!("return {i};"),
        })
        .collect();
    let dispatch = target.emit_hoisted_string_dispatch(
        &StringDispatchTable {
            scrutinee_js: "k".into(),
            arms,
            default_js: None,
        },
        "__t",
    );
    assert!(dispatch.hoisted_decl.is_some());

    // Strict JSON response checks undefined
    let json_js = target.emit_json_response(&JsonResponseSpec {
        payload_js: "x".into(),
        status_js: None,
        headers_js: None,
    });
    assert!(json_js.contains("throw new TypeError"));

    // StandardTransformStream override
    assert_eq!(
        target.emit_stream_transform(&StreamTransformSpec {
            fixed_length_js: Some("128".into()),
        }),
        "new TransformStream()"
    );
}

#[test]
fn emitted_complete_worker_passes_workerd_constraints() {
    let target = WorkerdTarget::default();
    let table = StringDispatchTable {
        scrutinee_js: "p".into(),
        arms: (0..12)
            .map(|i| StringDispatchArm {
                key: if i == 11 {
                    "__proto__".into()
                } else {
                    format!("/r{i}")
                },
                body_js: format!(
                    "return {};",
                    target.emit_json_response(&JsonResponseSpec {
                        payload_js: format!("{{id:{i}}}"),
                        status_js: None,
                        headers_js: None,
                    })
                ),
            })
            .collect(),
        default_js: Some("return new Response(\"Not Found\",{status:404});".into()),
    };

    let emitted = target.emit_hoisted_string_dispatch(&table, "__rt");
    let pathname = target.emit_url_pathname(&UrlPathnameSpec {
        url_expr_js: "req.url".into(),
    });
    let drop_js = target
        .emit_pre_await_drop(&PreAwaitDropSpec {
            bindings_js: vec!["tmp".into()],
        })
        .expect("pre_await_drop enabled on workerd");
    let hole = target.emit_array_hole_check(&ArrayHoleCheckSpec {
        array_js: "arr".into(),
        index_js: "i".into(),
    });
    let entries = target.emit_object_entries_loop(&ObjectEntriesLoopSpec {
        object_js: "obj".into(),
        key_var: "k".into(),
        value_var: "v".into(),
        decl_kind: LoopDeclKind::Const,
        body_js: "acc+=v;".into(),
        uid: 0,
    });

    let worker_src = format!(
        "{hoisted}\nasync function onFetch(req){{let tmp=req.url;const p={pathname};{drop_js}await Promise.resolve();{dispatch}}}\nfunction helper(arr,obj){{let acc=0;for(let i=0;i<arr.length;i++)if({hole})acc++;{entries}return acc;}}\n{export}",
        hoisted = emitted.hoisted_decl.expect("hoisted table"),
        dispatch = emitted.dispatch_stmt,
        export = target.emit_worker_module_export("onFetch"),
    );

    let report = target.validate_bundle(&worker_src);
    assert!(
        report.is_valid(),
        "valid emitted worker must have zero violations: {:?}",
        report.violations
    );

    // Injecting dynamic codegen must be flagged immediately
    let tainted = format!("{worker_src}\nconst bad = new Function(\"return 1\");");
    let tainted_report = target.validate_bundle(&tainted);
    assert!(!tainted_report.is_valid());
    assert_eq!(
        tainted_report.violations[0].kind,
        WorkerdConstraintKind::FunctionConstructor
    );
}

fn find_workerd_binary() -> Option<std::path::PathBuf> {
    if let Ok(env_path) = std::env::var("WORKERD_BIN") {
        let p = std::path::PathBuf::from(env_path);
        if p.exists() {
            return Some(p);
        }
    }
    let known = [
        "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd",
        "/opt/homebrew/lib/node_modules/workerd/bin/workerd",
    ];
    for candidate in known {
        let p = std::path::PathBuf::from(candidate);
        if p.exists() {
            return Some(p);
        }
    }
    let which_out = std::process::Command::new("which").arg("workerd").output().ok()?;
    if which_out.status.success() {
        let s = String::from_utf8_lossy(&which_out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(std::path::PathBuf::from(s));
        }
    }
    None
}

#[test]
fn live_workerd_test_verifies_emitted_primitives_and_edge_cases() {
    let Some(workerd_bin) = find_workerd_binary() else {
        eprintln!("skipping live workerd test: workerd binary not found");
        return;
    };

    let target = WorkerdTarget::default();
    let strict_target = target.with_json_undefined_policy(JsonUndefinedPolicy::StrictFetchTypeError);

    let json_ok = target.emit_json_response(&JsonResponseSpec {
        payload_js: "{ok:true,n:42}".into(),
        status_js: None,
        headers_js: None,
    });
    let json_comma = target.emit_json_response(&JsonResponseSpec {
        payload_js: "sideCalls++,{comma:true}".into(),
        status_js: None,
        headers_js: None,
    });
    let json_headers = target.emit_json_response(&JsonResponseSpec {
        payload_js: "{err:\"bad\"}".into(),
        status_js: Some("400".into()),
        headers_js: Some(r#"{"content-type":"application/problem+json","x-a":"1"}"#.into()),
    });
    let json_strict = strict_target.emit_json_response(&JsonResponseSpec {
        payload_js: "undefined".into(),
        status_js: None,
        headers_js: None,
    });
    let json_static = target.emit_pre_serialized_json_response(r#"{"static":true}"#, Some("201"));

    // 14-arm table (>= threshold 12) with duplicate key (first-match wins!) and __proto__/constructor
    let mut arms: Vec<StringDispatchArm> = (0..11)
        .map(|i| StringDispatchArm {
            key: format!("/r/{i}"),
            body_js: format!("return {i};"),
        })
        .collect();
    arms.push(StringDispatchArm {
        key: "/r/0".into(),
        body_js: "return 999;".into(),
    });
    arms.push(StringDispatchArm {
        key: "__proto__".into(),
        body_js: "return 77;".into(),
    });
    arms.push(StringDispatchArm {
        key: "constructor".into(),
        body_js: "return 88;".into(),
    });
    let dispatch = target.emit_hoisted_string_dispatch(
        &StringDispatchTable {
            scrutinee_js: "k".into(),
            arms,
            default_js: Some("return -1;".into()),
        },
        "__wd_rt",
    );
    let reclaim_owned = target
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "buf".into(),
            kind: BufferKind::TypedArray,
            static_byte_length: Some(8192),
            size_var_js: None,
        })
        .expect("reclaim owned");
    let reclaim_dyn = target
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "view".into(),
            kind: BufferKind::TypedArray,
            static_byte_length: None,
            size_var_js: Some("sz".into()),
        })
        .expect("reclaim dyn");
    let pre_await = target
        .emit_pre_await_drop(&PreAwaitDropSpec {
            bindings_js: vec!["heavy".into()],
        })
        .expect("pre_await_drop");
    let url_can_parse = target.emit_url_can_parse(&UrlParseCheckSpec {
        input_js: "raw".into(),
    });
    let url_pathname = target.emit_url_pathname(&UrlPathnameSpec {
        url_expr_js: "raw".into(),
    });
    let digest = target.emit_web_crypto_digest(&WebCryptoDigestSpec {
        algorithm: CryptoHashAlgorithm::Sha256,
        data_js: "bytes".into(),
    });
    let uuid = target.emit_web_crypto_uuid();
    let fixed_stream = target.emit_stream_transform(&StreamTransformSpec {
        fixed_length_js: Some("n".into()),
    });
    let ident_stream = target.emit_stream_transform(&StreamTransformSpec {
        fixed_length_js: None,
    });

    let test_module = format!(
        r#"{hoisted}
function dispatch(k) {{ {dispatch_stmt} }}
function checkUrl(raw) {{ return {url_can_parse}; }}
function getPath(raw) {{ return {url_pathname}; }}
function hash(bytes) {{ return {digest}; }}
function makeFixed(n) {{ return {fixed_stream}; }}
function makeIdent() {{ return {ident_stream}; }}

function assert(cond, msg) {{ if (!cond) throw new Error("Assertion failed: " + msg); }}

export default {{
  async test() {{
    // 1. JSON fast-paths + comma precedence + custom content-type + strict undefined
    const rOk = {json_ok};
    assert(rOk.status === 200 && rOk.headers.get("content-type") === "application/json", "rOk headers");
    assert(await rOk.text() === '{{"ok":true,"n":42}}', "rOk body");

    let sideCalls = 0;
    const rComma = {json_comma};
    assert(sideCalls === 1 && rComma.status === 200 && await rComma.text() === '{{"comma":true}}', "comma expr");

    const rHdr = {json_headers};
    assert(rHdr.status === 400 && rHdr.headers.get("content-type") === "application/problem+json" && rHdr.headers.get("x-a") === "1", "custom headers");

    let threw = false;
    try {{ void ({json_strict}); }} catch (e) {{ threw = e instanceof TypeError; }}
    assert(threw, "strict json throws TypeError on undefined");

    const rStatic = {json_static};
    assert(rStatic.status === 201 && await rStatic.text() === '{{"static":true}}', "pre-serialized static json");

    // 2. Hoisted NullProtoIntSwitch + first-match dedup + __proto__/constructor safety
    assert(dispatch("/r/0") === 0, "first-match wins on duplicate key");
    assert(dispatch("__proto__") === 77, "__proto__ key matches");
    assert(dispatch("constructor") === 88, "constructor key matches");
    assert(dispatch("toString") === -1, "inherited Object.prototype key misses");
    assert(dispatch("/miss") === -1, "unknown key misses");

    // 3. Buffer reclaim: owned freed, borrowed caller preserved
    const buf = new Uint8Array(8192);
    buf[0] = 9;
    try {{ assert(buf[0] === 9, "buf read"); }} finally {{ {reclaim_owned} }}
    assert(buf.buffer.detached && buf.buffer.byteLength === 0, "owned buf detached");

    const callerAb = new ArrayBuffer(8192);
    const sz = callerAb;
    const view = new Uint8Array(sz);
    try {{ view[0] = 5; }} finally {{ {reclaim_dyn} }}
    assert(!callerAb.detached && callerAb.byteLength === 8192, "borrowed callerAb preserved");

    // 4. Pre-await drop
    let heavy = "a".repeat(16384);
    const len = heavy.length;
    {pre_await}
    await Promise.resolve();
    assert(len === 16384 && heavy === undefined, "pre_await_drop cleared binding");

    // 5. URL.canParse + zero-alloc pathname parity
    assert(checkUrl("https://example.com/a?b=1") === true, "valid URL");
    assert(checkUrl("not a url") === false, "invalid URL");
    for (const u of [
      "https://example.com",
      "https://example.com/",
      "https://example.com?a=1/b",
      "https://example.com#x/y",
      "https://example.com/u/1#a?b",
      "https://[::1]:8787/v1/items?k=v",
    ]) {{
      assert(getPath(u) === new URL(u).pathname, "pathname parity for " + u);
    }}

    // 6. Web Crypto + native JSG Streams
    const d = await hash(new TextEncoder().encode("workerd"));
    assert(d.byteLength === 32, "SHA-256 32 bytes");
    assert(/^[0-9a-f-]{{36}}$/.test({uuid}), "UUID v4");

    const bytes = new TextEncoder().encode("stream-ok");
    const fixedOut = await new Response(new Response(bytes).body.pipeThrough(makeFixed(bytes.byteLength))).text();
    const identOut = await new Response(new Response(bytes).body.pipeThrough(makeIdent())).text();
    assert(fixedOut === "stream-ok" && identOut === "stream-ok", "JSG stream parity");
  }}
}};
"#,
        hoisted = dispatch.hoisted_decl.expect("hoisted table"),
        dispatch_stmt = dispatch.dispatch_stmt,
    );

    let report = target.validate_bundle(&test_module);
    assert!(
        report.is_valid(),
        "test module violated workerd constraints: {:?}",
        report.violations
    );

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("alloyc-workerd-test-{stamp}"));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let mod_path = dir.join("test.mjs");
    let cfg_path = dir.join("config.capnp");
    std::fs::write(&mod_path, &test_module).expect("write test.mjs");
    std::fs::write(
        &cfg_path,
        r#"using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "test", worker = .testWorker) ],
);
const testWorker :Workerd.Worker = (
  modules = [ (name = "test.mjs", esModule = embed "test.mjs") ],
  compatibilityDate = "2026-03-15",
);
"#,
    )
    .expect("write config.capnp");

    let output = std::process::Command::new(&workerd_bin)
        .arg("test")
        .arg(&cfg_path)
        .output()
        .expect("spawn workerd test");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "workerd test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn live_workerd_test_verifies_jsg_boundary_and_platform_intrinsics() {
    let Some(workerd_bin) = find_workerd_binary() else {
        eprintln!("skipping live workerd JSG/platform test: workerd binary not found");
        return;
    };

    let target = WorkerdTarget::default();
    let hoisted_dyn = emit_hoisted_json_response(&HoistedJsonResponseSpec {
            headers_var: "__HJ0".into(),
            init_var: "__IJ0".into(),
            status: 200,
            extra_headers: vec![StaticHeaderEntry {
                name: "x-cache".into(),
                value: "hit".into(),
            }],
            payload: HoistedJsonPayload::DynamicExpr("payload".into()),
        })
        .expect("hoisted dyn json");
    let hoisted_static = emit_hoisted_json_response(&HoistedJsonResponseSpec {
            headers_var: "__HJ1".into(),
            init_var: "__IJ1".into(),
            status: 201,
            extra_headers: vec![],
            payload: HoistedJsonPayload::PreSerializedJson(r#"{"fast":true}"#.into()),
        })
        .expect("hoisted static json");
    let redir_abs = emit_redirect_response(&RedirectResponseSpec {
            location_js: r#""https://example.com/ok""#.into(),
            status: 301,
            url_kind: RedirectUrlKind::Absolute,
        })
        .expect("abs redirect");
    let redir_rel = emit_redirect_response(&RedirectResponseSpec {
            location_js: r#""/next""#.into(),
            status: 302,
            url_kind: RedirectUrlKind::RelativeOrDynamic,
        })
        .expect("rel redirect");
    let query_role = emit_fast_query_get(&QueryParamGetSpec {
        url_expr_js: "u".into(),
        key: "role".into(),
    });
    let query_empty = emit_fast_query_get(&QueryParamGetSpec {
        url_expr_js: "u".into(),
        key: "flag".into(),
    });
    let enc_into = emit_encode_into(&EncodeIntoSpec {
        encoder_var: "__TE".into(),
        scratch_var: "__SB".into(),
        scratch_bytes: 256,
        input_js: "msg".into(),
    })
    .expect("encodeInto");
    let td_decl = emit_hoisted_text_decoder("__TD").expect("hoisted td");
    let sub_expr = emit_zero_copy_subarray(&ZeroCopySliceSpec {
        view_js: "src".into(),
        start_js: "2".into(),
        end_js: Some("6".into()),
    });
    let clone_expr = emit_monomorphic_clone(&MonomorphicCloneSpec {
        source_js: "orig".into(),
        fields: vec![
            CloneFieldSpec {
                key: "id".into(),
                value_expr_js: None,
            },
            CloneFieldSpec {
                key: "tags".into(),
                value_expr_js: Some("[orig.tags[0],orig.tags[1]]".into()),
            },
        ],
    });
    let abort_expr = emit_abort_signal_timeout(&AbortTimeoutSpec {
        timeout_ms_js: "5000".into(),
    });
    let stream_digest = emit_streaming_digest(&StreamingDigestSpec {
        algorithm: CryptoHashAlgorithm::Sha256,
        readable_stream_js: "bodyStream".into(),
    });
    let html_rewriter = emit_html_rewriter(&HtmlRewriterSpec {
        rules: vec![HtmlRewriterRule {
            selector: "title".into(),
            handler_js: r#"{element(e){e.setInnerContent("AlloyKit")}}"#.into(),
        }],
        document_handler_js: None,
        response_js: "htmlResp".into(),
    });
    let edge_cache = emit_edge_cache_read_through(&EdgeCacheSpec {
        cache_key_js: "cacheKey".into(),
        ctx_js: "ctx".into(),
        compute_response_js: r#"(computes++,new Response("fresh",{status:200,headers:{"cache-control":"max-age=60"}}))"#.into(),
    });

    let test_module = format!(
        r#"{hd_decl}
{hs_decl}
{te_decl}
{td_decl}

function getRole(u) {{ return {query_role}; }}
function getFlag(u) {{ return {query_empty}; }}
function encodeMsg(msg) {{ return {te_expr}; }}
function assert(cond, msg) {{ if (!cond) throw new Error("Assertion failed: " + msg); }}

export default {{
  async test(_ctrl, _env, ctx) {{
    // 1. Hoisted Headers + ResponseInit JSON fast-paths
    const payload = {{ ok: true, v: 7 }};
    const rDyn = {hd_expr};
    assert(rDyn.status === 200 && rDyn.headers.get("content-type") === "application/json" && rDyn.headers.get("x-cache") === "hit", "hoisted dyn headers");
    assert(await rDyn.text() === '{{"ok":true,"v":7}}', "hoisted dyn body");
    const rStat = {hs_expr};
    assert(rStat.status === 201 && rStat.headers.get("content-type") === "application/json" && await rStat.text() === '{{"fast":true}}', "hoisted static json");

    // 2. Redirect fast-paths
    const rAbs = {redir_abs};
    assert(rAbs.status === 301 && rAbs.headers.get("location") === "https://example.com/ok", "abs redirect");
    const rRel = {redir_rel};
    assert(rRel.status === 302 && rRel.headers.get("location") === "/next", "rel redirect");

    // 3. Zero-alloc query scan parity against URLSearchParams
    for (const u of [
      "https://example.com/a?role=super+admin&flag#frag",
      "https://example.com/a?other=1&role=ops%2F1&flag=yes",
      "https://example.com/a?role_extra=no#role=fake",
      "https://example.com/a",
    ]) {{
      const sp = new URL(u).searchParams;
      assert(getRole(u) === sp.get("role"), "query role parity: " + u);
      assert(getFlag(u) === sp.get("flag"), "query flag parity: " + u);
    }}

    // 4. Hoisted TextEncoder.encodeInto + TextDecoder + zero-copy subarray
    const encRes = encodeMsg("hello-jsg");
    assert(encRes.written === 9, "encodeInto written");
    assert(__TD.decode(__SB.subarray(0, encRes.written)) === "hello-jsg", "hoisted TD decode");
    const src = new Uint8Array([10, 20, 30, 40, 50, 60, 70]);
    const sub = {sub_expr};
    assert(sub.byteLength === 4 && sub.buffer === src.buffer && sub[0] === 30 && sub[3] === 60, "zero-copy subarray");

    // 5. Monomorphic clone + AbortSignal.timeout
    const orig = {{ id: "u1", tags: ["a", "b"] }};
    const cloned = {clone_expr};
    assert(JSON.stringify(cloned) === JSON.stringify(orig) && cloned !== orig && cloned.tags !== orig.tags, "monomorphic clone");
    const sig = {abort_expr};
    assert(sig instanceof AbortSignal && !sig.aborted, "AbortSignal.timeout");

    // 6. crypto.DigestStream matches crypto.subtle.digest byte-for-byte
    const data = new TextEncoder().encode("cloudflare-workerd-digest-stream-parity");
    const bodyStream = new Response(data).body;
    const dsBuf = await {stream_digest};
    const subtleBuf = await crypto.subtle.digest("SHA-256", data);
    const hex = (b) => Array.from(new Uint8Array(b), (x) => x.toString(16).padStart(2, "0")).join("");
    assert(hex(dsBuf) === hex(subtleBuf), "DigestStream matches subtle.digest");

    // 7. HTMLRewriter single-pass streaming transform
    const htmlResp = new Response("<html><head><title>Old</title></head><body>Hi</body></html>", {{ headers: {{ "content-type": "text/html" }} }});
    const rewritten = await ({html_rewriter}).text();
    assert(rewritten.includes("<title>AlloyKit</title>"), "HTMLRewriter transform");

    // 8. caches.default + ctx.waitUntil read-through (miss -> waitUntil(put) -> hit)
    const memStore = new Map();
    let computes = 0;
    const caches = {{
      default: {{
        async match(k) {{ const v = memStore.get(k.url); return v ? v.clone() : undefined; }},
        async put(k, r) {{ memStore.set(k.url, r.clone()); }},
      }}
    }};
    const cacheKey = new Request("https://alloykit.test/cached-item");
    const missRes = await {edge_cache};
    assert(missRes.status === 200 && await missRes.text() === "fresh" && computes === 1, "edge cache miss");
    const hitRes = await {edge_cache};
    assert(hitRes.status === 200 && await hitRes.text() === "fresh" && computes === 1, "edge cache hit");
  }}
}};
"#,
        hd_decl = hoisted_dyn.hoisted_decl,
        hd_expr = hoisted_dyn.expr_js,
        hs_decl = hoisted_static.hoisted_decl,
        hs_expr = hoisted_static.expr_js,
        te_decl = enc_into.hoisted_decl,
        te_expr = enc_into.expr_js,
    );

    let report = target.validate_bundle(&test_module);
    assert!(
        report.is_valid(),
        "JSG/platform test module violated workerd constraints: {:?}",
        report.violations
    );

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("alloyc-workerd-jsg-test-{stamp}"));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::write(dir.join("test.mjs"), &test_module).expect("write test.mjs");
    let cfg_path = dir.join("config.capnp");
    std::fs::write(
        &cfg_path,
        r#"using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "test", worker = .testWorker) ],
);
const testWorker :Workerd.Worker = (
  modules = [ (name = "test.mjs", esModule = embed "test.mjs") ],
  compatibilityDate = "2026-03-15",
);
"#,
    )
    .expect("write config.capnp");

    let output = std::process::Command::new(&workerd_bin)
        .arg("test")
        .arg(&cfg_path)
        .output()
        .expect("spawn workerd test");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "workerd JSG/platform test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
