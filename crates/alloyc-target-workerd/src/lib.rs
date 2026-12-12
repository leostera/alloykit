pub mod config;
pub mod constraints;
pub mod jsg;
pub mod platform;

use alloyc_air::{
    BufferReclaimSpec, JsonResponseSpec, PreAwaitDropSpec, StreamTransformSpec,
    StringDispatchTable, TargetProfile, UrlParseCheckSpec, UrlPathnameSpec, WebCryptoDigestSpec,
    CLOUDFLARE_WORKERD_V8,
};
use alloyc_codegen_js::{
    emit_buffer_reclaim_for_profile, emit_hoisted_string_dispatch_for_profile,
    emit_json_response_for_profile, emit_pre_await_drop_for_profile, emit_url_pathname_for_profile,
    js_string_literal, EmittedDispatch, TargetCodegen,
};

pub use config::{
    JsonUndefinedPolicy, WorkerdCompatibilityDate, WorkerdConfig, WorkerdConfigError,
    WorkerdIsolateLimits, WorkerdStreamMode,
};
pub use constraints::{
    validate_workerd_bundle, WorkerdAdvisory, WorkerdAdvisoryKind, WorkerdConstraintKind,
    WorkerdConstraintViolation, WorkerdValidationReport,
};
pub use jsg::{
    emit_abort_signal_timeout, emit_encode_into, emit_fast_query_get, emit_hoisted_headers,
    emit_hoisted_json_response, emit_hoisted_text_decoder, emit_hoisted_text_encoder,
    emit_monomorphic_clone, emit_redirect_response, emit_zero_copy_subarray, AbortTimeoutSpec,
    CloneFieldSpec, EncodeIntoSpec, HoistedHeadersSpec, HoistedJsExpr, HoistedJsonPayload,
    HoistedJsonResponseSpec, MonomorphicCloneSpec, QueryParamGetSpec, RedirectResponseSpec,
    RedirectUrlKind, StaticHeaderEntry, ZeroCopySliceSpec,
};
pub use platform::{
    emit_d1_batch, emit_durable_object_stub, emit_edge_cache_read_through, emit_html_rewriter,
    emit_kv_get, emit_pass_through_on_exception, emit_r2_stream_response, emit_streaming_digest,
    emit_wait_until, D1BatchSpec, DurableObjectIdSource, DurableObjectStubSpec, EdgeCacheSpec,
    HtmlRewriterRule, HtmlRewriterSpec, KvGetSpec, KvReadType, R2StreamResponseSpec,
    StreamingDigestSpec, WaitUntilSpec,
};

/// Cloudflare Workers (`cloudflare-workerd-v8`) target lowering backend.
///
/// Tunes framework-agnostic AIR primitives for `workerd`'s V8 + C++ JSG/KJ runtime:
/// - Native `Response.json(...)` and hoisted `new Headers(...)` + `ResponseInit` fast-paths
/// - Hoisted V8 null-prototype Smi jump tables (`Object.create(null)` + dense `switch`)
/// - Deterministic `ArrayBuffer.prototype.transfer(0)` reclamation without `typeof` guards
/// - Pre-`await` dead-binding drops (`x=undefined;`) protecting the 128 MiB isolate heap
/// - JSG boundary-eliminating helpers: zero-alloc pathname & single-key query scan, hoisted
///   `TextEncoder`/`TextDecoder`/`encodeInto`, `Response.redirect`, monomorphic shape clones,
///   zero-copy `Uint8Array.subarray`, and `AbortSignal.timeout`
/// - Native Workers platform intrinsics: `FixedLengthStream`, `IdentityTransformStream`,
///   `crypto.DigestStream`, `HTMLRewriter`, `caches.default` + `ctx.waitUntil`, KV/D1/R2/DO
/// - Static runtime constraint & JSG advisory validator (`eval`, `new Function`, dynamic Wasm,
///   global-scope I/O, unhoisted text codecs, hot-path `new URL`, `structuredClone`)
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorkerdTarget {
    pub config: WorkerdConfig,
}

impl WorkerdTarget {
    pub const fn new(config: WorkerdConfig) -> Self {
        Self { config }
    }

    pub const fn for_free_tier() -> Self {
        Self {
            config: WorkerdConfig::free(),
        }
    }

    pub const fn with_json_undefined_policy(mut self, policy: JsonUndefinedPolicy) -> Self {
        self.config.json_undefined_policy = policy;
        self
    }

    pub const fn with_stream_mode(mut self, mode: WorkerdStreamMode) -> Self {
        self.config.stream_mode = mode;
        self
    }

    /// Validate an emitted JS bundle against Cloudflare Workers runtime constraints
    /// and collect non-fatal JSG boundary performance advisories.
    pub fn validate_bundle(&self, source: &str) -> WorkerdValidationReport {
        validate_workerd_bundle(source, &self.config.limits)
    }

    /// Emit a Cloudflare Workers ES module `export default { fetch: ... };` entrypoint.
    pub fn emit_worker_module_export(&self, fetch_expr_js: &str) -> String {
        format!("export default{{fetch:{fetch_expr_js}}};")
    }

    /// Emit a zero-serialization `Response` when a JSON body is statically known at compile time,
    /// avoiding both runtime `JSON.stringify` and JSG object-graph traversal.
    pub fn emit_pre_serialized_json_response(
        &self,
        json_text: &str,
        status_js: Option<&str>,
    ) -> String {
        let lit = js_string_literal(json_text);
        let status = status_js.unwrap_or("200");
        format!(
            "new Response({lit},{{status:{status},headers:{{\"content-type\":\"application/json\"}}}})"
        )
    }
}

impl TargetCodegen for WorkerdTarget {
    fn profile(&self) -> TargetProfile {
        let mut base = CLOUDFLARE_WORKERD_V8;
        base.auto_free_min_bytes = self.config.limits.auto_free_min_bytes;
        base.inline_bytecode_budget = self.config.limits.inline_bytecode_budget;
        if let Some(threshold) = self.config.string_dispatch_threshold_override {
            base.string_dispatch_threshold = threshold;
        }
        base
    }

    fn emit_json_response(&self, spec: &JsonResponseSpec) -> String {
        match self.config.json_undefined_policy {
            JsonUndefinedPolicy::NativeFastPath => {
                emit_json_response_for_profile(spec, &self.profile())
            }
            JsonUndefinedPolicy::StrictFetchTypeError => emit_strict_json_response(spec),
        }
    }

    fn emit_hoisted_string_dispatch(
        &self,
        table: &StringDispatchTable,
        table_var: &str,
    ) -> EmittedDispatch {
        emit_hoisted_string_dispatch_for_profile(table, table_var, &self.profile())
    }

    fn emit_buffer_reclaim(&self, spec: &BufferReclaimSpec) -> Option<String> {
        emit_buffer_reclaim_for_profile(spec, &self.profile())
    }

    fn emit_pre_await_drop(&self, spec: &PreAwaitDropSpec) -> Option<String> {
        emit_pre_await_drop_for_profile(spec, &self.profile())
    }

    fn emit_url_can_parse(&self, spec: &UrlParseCheckSpec) -> String {
        format!("URL.canParse({})", spec.input_js)
    }

    fn emit_url_pathname(&self, spec: &UrlPathnameSpec) -> String {
        emit_url_pathname_for_profile(spec, &self.profile())
    }

    fn emit_web_crypto_digest(&self, spec: &WebCryptoDigestSpec) -> String {
        format!(
            "crypto.subtle.digest({},{})",
            js_string_literal(spec.algorithm.as_web_crypto_name()),
            spec.data_js
        )
    }

    fn emit_web_crypto_uuid(&self) -> String {
        "crypto.randomUUID()".to_string()
    }

    fn emit_stream_transform(&self, spec: &StreamTransformSpec) -> String {
        match self.config.stream_mode {
            WorkerdStreamMode::NativeJsgByteStreams => match &spec.fixed_length_js {
                Some(len_js) => format!("new FixedLengthStream({len_js})"),
                None => "new IdentityTransformStream()".to_string(),
            },
            WorkerdStreamMode::StandardTransformStream => "new TransformStream()".to_string(),
        }
    }
}

fn emit_strict_json_response(spec: &JsonResponseSpec) -> String {
    let status = spec.status_js.as_deref().unwrap_or("200");
    let headers = match &spec.headers_js {
        Some(h) => format!("{{\"content-type\":\"application/json\",...{h}}}"),
        None => "{\"content-type\":\"application/json\"}".to_string(),
    };
    format!(
        "((d)=>{{const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");return new Response(b,{{status:{status},headers:{headers}}})}})({})",
        spec.payload_js
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_air::{
        ArrayHoleCheckSpec, BufferKind, CryptoHashAlgorithm, LoopDeclKind, ObjectEntriesLoopSpec,
        StringDispatchArm, StringDispatchMode, TargetEngine,
    };

    #[test]
    fn profile_matches_workerd_v8_invariants() {
        let target = WorkerdTarget::default();
        let p = target.profile();
        assert_eq!(p.triple, "cloudflare-workerd-v8");
        assert_eq!(p.engine, TargetEngine::V8);
        assert_eq!(p.string_dispatch_mode, StringDispatchMode::NullProtoIntSwitch);
        assert_eq!(p.string_dispatch_threshold, 8);
        assert_eq!(p.auto_free_min_bytes, 4096);
        assert!(p.omit_transfer_feature_check);
        assert!(p.pre_await_drop);
        assert!(p.use_fast_json_response);
        assert!(p.prefer_native_web_fast_paths);
        assert!(p.disallow_dynamic_codegen);
        assert_eq!(p.inline_bytecode_budget, 100);
        assert!(!p.prefer_new_array_collect);
    }

    #[test]
    fn json_response_uses_native_workerd_fast_paths() {
        let target = WorkerdTarget::default();
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
                payload_js: "{ok:true}".into(),
                status_js: None,
                headers_js: None,
            }),
            "Response.json({ok:true})"
        );
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: Some("201".into()),
                headers_js: None,
            }),
            "Response.json(data,{status:201})"
        );
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: None,
                headers_js: Some(r#"{"x-id":"1"}"#.into()),
            }),
            r#"Response.json(data,{headers:{"x-id":"1"}})"#
        );
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: Some("202".into()),
                headers_js: Some("hdrs".into()),
            }),
            "Response.json(data,{status:202,headers:hdrs})"
        );
    }

    #[test]
    fn json_response_strict_policy_guards_undefined() {
        let target = WorkerdTarget::default()
            .with_json_undefined_policy(JsonUndefinedPolicy::StrictFetchTypeError);
        let js = target.emit_json_response(&JsonResponseSpec {
            payload_js: "payload".into(),
            status_js: Some("201".into()),
            headers_js: None,
        });
        assert!(js.contains("JSON.stringify(d)"));
        assert!(js.contains("throw new TypeError"));
        assert!(js.contains("status:201"));
    }

    #[test]
    fn pre_serialized_json_skips_runtime_stringify() {
        let target = WorkerdTarget::default();
        let js = target.emit_pre_serialized_json_response(r#"{"ok":true}"#, None);
        assert_eq!(
            js,
            r#"new Response("{\"ok\":true}",{status:200,headers:{"content-type":"application/json"}})"#
        );
    }

    #[test]
    fn hoisted_jsg_headers_and_json_response_emit_headers_clone_fast_path() {
        let dyn_resp = emit_hoisted_json_response(&HoistedJsonResponseSpec {
            headers_var: "__H0".into(),
            init_var: "__I0".into(),
            status: 200,
            extra_headers: vec![StaticHeaderEntry {
                name: "cache-control".into(),
                value: "no-store".into(),
            }],
            payload: HoistedJsonPayload::DynamicExpr("data".into()),
        })
        .expect("valid hoisted json spec");
        assert_eq!(
            dyn_resp.hoisted_decl,
            r#"const __H0=new Headers({"content-type":"application/json","cache-control":"no-store"});const __I0={status:200,headers:__H0};"#
        );
        assert_eq!(dyn_resp.expr_js, "new Response(JSON.stringify(data),__I0)");

        let static_resp = emit_hoisted_json_response(&HoistedJsonResponseSpec {
            headers_var: "__H1".into(),
            init_var: "__I1".into(),
            status: 201,
            extra_headers: vec![],
            payload: HoistedJsonPayload::PreSerializedJson(r#"{"ok":true}"#.into()),
        })
        .expect("valid static hoisted json spec");
        assert_eq!(static_resp.expr_js, r#"new Response("{\"ok\":true}",__I1)"#);
    }

    #[test]
    fn jsg_boundary_helpers_emit_expected_workerd_fast_paths() {
        assert_eq!(
            emit_redirect_response(&RedirectResponseSpec {
                location_js: r#""https://example.com/next""#.into(),
                status: 302,
                url_kind: RedirectUrlKind::Absolute,
            })
            .expect("valid 302"),
            r#"Response.redirect("https://example.com/next")"#
        );
        assert_eq!(
            emit_redirect_response(&RedirectResponseSpec {
                location_js: r#""https://example.com/moved""#.into(),
                status: 301,
                url_kind: RedirectUrlKind::Absolute,
            })
            .expect("valid 301"),
            r#"Response.redirect("https://example.com/moved",301)"#
        );
        assert!(emit_redirect_response(&RedirectResponseSpec {
            location_js: r#""https://example.com/bad""#.into(),
            status: 200,
            url_kind: RedirectUrlKind::Absolute,
        })
        .is_err());
        assert_eq!(
            emit_redirect_response(&RedirectResponseSpec {
                location_js: r#""/login""#.into(),
                status: 302,
                url_kind: RedirectUrlKind::RelativeOrDynamic,
            })
            .expect("relative redirect"),
            r#"new Response(null,{status:302,headers:{location:"/login"}})"#
        );

        let te = emit_encode_into(&EncodeIntoSpec {
            encoder_var: "__TE".into(),
            scratch_var: "__SB".into(),
            scratch_bytes: 2048,
            input_js: "msg".into(),
        })
        .expect("valid encodeInto");
        assert_eq!(
            te.hoisted_decl,
            "const __TE=new TextEncoder(),__SB=new Uint8Array(2048);"
        );
        assert_eq!(te.expr_js, "__TE.encodeInto(msg,__SB)");
        assert_eq!(
            emit_hoisted_text_encoder("__T").expect("te"),
            "const __T=new TextEncoder();"
        );
        assert_eq!(
            emit_hoisted_text_decoder("__D").expect("td"),
            "const __D=new TextDecoder();"
        );
        assert_eq!(
            emit_zero_copy_subarray(&ZeroCopySliceSpec {
                view_js: "buf".into(),
                start_js: "16".into(),
                end_js: Some("64".into()),
            }),
            "buf.subarray(16,64)"
        );
        assert_eq!(
            emit_monomorphic_clone(&MonomorphicCloneSpec {
                source_js: "src".into(),
                fields: vec![
                    CloneFieldSpec {
                        key: "id".into(),
                        value_expr_js: None,
                    },
                    CloneFieldSpec {
                        key: "roles".into(),
                        value_expr_js: Some("[src.roles[0]]".into()),
                    },
                ],
            }),
            r#"({"id":src["id"],"roles":[src.roles[0]]})"#
        );
        assert_eq!(
            emit_abort_signal_timeout(&AbortTimeoutSpec {
                timeout_ms_js: "5000".into(),
            }),
            "AbortSignal.timeout(5000)"
        );
        let q = emit_fast_query_get(&QueryParamGetSpec {
            url_expr_js: "req.url".into(),
            key: "role".into(),
        });
        assert!(q.contains(r#"u.startsWith("role",p)"#));
    }

    #[test]
    fn platform_intrinsics_emit_native_cloudflare_workers_apis() {
        let digest = emit_streaming_digest(&StreamingDigestSpec {
            algorithm: CryptoHashAlgorithm::Sha256,
            readable_stream_js: "req.body".into(),
        });
        assert!(digest.contains(r#"new crypto.DigestStream("SHA-256")"#));

        let html = emit_html_rewriter(&HtmlRewriterSpec {
            rules: vec![HtmlRewriterRule {
                selector: "title".into(),
                handler_js: "{element(e){e.setInnerContent(\"ok\")}}".into(),
            }],
            document_handler_js: None,
            response_js: "resp".into(),
        });
        assert_eq!(
            html,
            r#"new HTMLRewriter().on("title",{element(e){e.setInnerContent("ok")}}).transform(resp)"#
        );

        let cache = emit_edge_cache_read_through(&EdgeCacheSpec {
            cache_key_js: "req".into(),
            ctx_js: "ctx".into(),
            compute_response_js: "compute()".into(),
        });
        assert!(cache.contains("caches.default"));
        assert!(cache.contains("ctx.waitUntil(__c.put(__ck,__res.clone()))"));

        assert_eq!(
            emit_wait_until(&WaitUntilSpec {
                ctx_js: "ctx".into(),
                promise_js: "logAsync()".into(),
            }),
            "ctx.waitUntil(logAsync())"
        );
        assert_eq!(
            emit_pass_through_on_exception("ctx"),
            "ctx.passThroughOnException();"
        );
        assert_eq!(
            emit_kv_get(&KvGetSpec {
                binding_js: "env.KV".into(),
                key_js: "k".into(),
                read_type: KvReadType::Json,
                cache_ttl_secs: Some(60),
            }),
            r#"env.KV.get(k,{type:"json",cacheTtl:60})"#
        );
        assert_eq!(
            emit_d1_batch(&D1BatchSpec {
                binding_js: "env.DB".into(),
                statements_js: vec!["s1".into(), "s2".into()],
            }),
            "env.DB.batch([s1,s2])"
        );
        let r2 = emit_r2_stream_response(&R2StreamResponseSpec {
            object_js: "obj".into(),
            not_found_js: r#"new Response("404",{status:404})"#.into(),
        });
        assert!(r2.contains("__o.writeHttpMetadata(__h)"));
        assert!(r2.contains("new Response(__o.body,{headers:__h})"));
        assert_eq!(
            emit_durable_object_stub(&DurableObjectStubSpec {
                namespace_js: "env.ROOM".into(),
                id_source: DurableObjectIdSource::Name("roomId".into()),
            }),
            "env.ROOM.get(env.ROOM.idFromName(roomId))"
        );
    }

    #[test]
    fn string_dispatch_below_threshold_is_inline_if_chain() {
        let target = WorkerdTarget::default();
        let arms = (0..7)
            .map(|i| StringDispatchArm {
                key: format!("/r/{i}"),
                body_js: format!("return {i};"),
            })
            .collect();
        let emitted = target.emit_hoisted_string_dispatch(
            &StringDispatchTable {
                scrutinee_js: "path".into(),
                arms,
                default_js: Some("return -1;".into()),
            },
            "__tbl",
        );
        assert!(emitted.hoisted_decl.is_none());
        assert!(emitted.dispatch_stmt.starts_with(r#"if(path==="/r/0")"#));
        assert!(emitted.dispatch_stmt.ends_with("else{return -1;}"));
    }

    #[test]
    fn string_dispatch_at_threshold_uses_hoisted_null_proto_and_escapes_proto_key() {
        let target = WorkerdTarget::default();
        let mut arms: Vec<StringDispatchArm> = (0..7)
            .map(|i| StringDispatchArm {
                key: format!("/r/{i}"),
                body_js: format!("return {i};"),
            })
            .collect();
        arms.push(StringDispatchArm {
            key: "__proto__".into(),
            body_js: "return 7;".into(),
        });
        let emitted = target.emit_hoisted_string_dispatch(
            &StringDispatchTable {
                scrutinee_js: "path".into(),
                arms,
                default_js: Some("return -1;".into()),
            },
            "__rt0",
        );
        let hoisted = emitted.hoisted_decl.expect("expected hoisted null-proto table");
        assert!(hoisted.starts_with("const __rt0=Object.assign(Object.create(null),{"));
        assert!(
            hoisted.contains(r#"["__proto__"]:7"#),
            "__proto__ key must use computed property syntax: {hoisted}"
        );
        assert!(emitted.dispatch_stmt.starts_with("switch(__rt0[path]){"));
        assert!(emitted.dispatch_stmt.contains("case 7:{return 7;}break;"));
        assert!(emitted.dispatch_stmt.contains("default:{return -1;}"));
    }

    #[test]
    fn buffer_reclaim_respects_threshold_and_omits_transfer_feature_check() {
        let target = WorkerdTarget::default();
        assert_eq!(
            target.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "small".into(),
                kind: BufferKind::TypedArray,
                static_byte_length: Some(1024),
                size_var_js: None,
            }),
            None
        );
        assert_eq!(
            target.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "buf".into(),
                kind: BufferKind::TypedArray,
                static_byte_length: Some(8192),
                size_var_js: None,
            }),
            Some("if(!buf.buffer.detached)buf.buffer.transfer(0);".into())
        );
        assert_eq!(
            target.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "view".into(),
                kind: BufferKind::TypedArray,
                static_byte_length: None,
                size_var_js: Some("__sz0".into()),
            }),
            Some(
                r#"if(typeof __sz0==="number"&&view.byteLength>=4096&&!view.buffer.detached)view.buffer.transfer(0);"#
                    .into()
            )
        );
    }

    #[test]
    fn pre_await_drop_clears_dead_bindings() {
        let target = WorkerdTarget::default();
        assert_eq!(
            target.emit_pre_await_drop(&PreAwaitDropSpec {
                bindings_js: vec!["rawBody".into(), "parsed".into()],
            }),
            Some("rawBody=undefined;parsed=undefined;".into())
        );
        assert_eq!(
            target.emit_pre_await_drop(&PreAwaitDropSpec {
                bindings_js: vec![],
            }),
            None
        );
    }

    #[test]
    fn web_crypto_url_streams_and_loop_primitives() {
        let target = WorkerdTarget::default();
        assert_eq!(
            target.emit_url_can_parse(&UrlParseCheckSpec {
                input_js: "raw".into(),
            }),
            "URL.canParse(raw)"
        );
        assert!(target
            .emit_url_pathname(&UrlPathnameSpec {
                url_expr_js: "req.url".into(),
            })
            .contains(r#"u.indexOf("://")"#));
        assert_eq!(
            target.emit_web_crypto_digest(&WebCryptoDigestSpec {
                algorithm: CryptoHashAlgorithm::Sha256,
                data_js: "bytes".into(),
            }),
            r#"crypto.subtle.digest("SHA-256",bytes)"#
        );
        assert_eq!(target.emit_web_crypto_uuid(), "crypto.randomUUID()");
        assert_eq!(
            target.emit_stream_transform(&StreamTransformSpec {
                fixed_length_js: Some("totalBytes".into()),
            }),
            "new FixedLengthStream(totalBytes)"
        );
        assert_eq!(
            target.emit_stream_transform(&StreamTransformSpec {
                fixed_length_js: None,
            }),
            "new IdentityTransformStream()"
        );
        assert_eq!(
            target
                .with_stream_mode(WorkerdStreamMode::StandardTransformStream)
                .emit_stream_transform(&StreamTransformSpec {
                    fixed_length_js: Some("10".into()),
                }),
            "new TransformStream()"
        );
        assert_eq!(
            target.emit_array_hole_check(&ArrayHoleCheckSpec {
                array_js: "arr".into(),
                index_js: "i".into(),
            }),
            "(i in arr)"
        );
        let oe = target.emit_object_entries_loop(&ObjectEntriesLoopSpec {
            object_js: "obj".into(),
            key_var: "k".into(),
            value_var: "v".into(),
            decl_kind: LoopDeclKind::Const,
            body_js: "sum+=v;".into(),
            uid: 0,
        });
        assert!(oe.contains("for(const __ak_ok0 in __ak_oe0)"));
    }

    #[test]
    fn compatibility_date_validation() {
        let d = WorkerdCompatibilityDate::parse("2026-03-15").expect("valid date");
        assert_eq!(d.to_string(), "2026-03-15");
        assert!(WorkerdCompatibilityDate::parse("2026-13-01").is_err());
        assert!(WorkerdCompatibilityDate::parse("not-a-date").is_err());
    }

    #[test]
    fn constraint_validator_catches_dynamic_codegen_global_io_and_jsg_advisories() {
        let target = WorkerdTarget::default();
        let clean = r#"
// eval("commented out") and new Function("x") and fetch("comment")
const TE = new TextEncoder();
const TD = new TextDecoder();
const msg = "eval('inside string') new Function('x') WebAssembly.compile(b)";
const tpl = `hello ${"Function('inner')"} world`;
const obj = { eval(x) { return x; } };
obj.eval(42);
export default { async fetch(req) { return Response.json({ ok: true, len: TE.encode(req.url).byteLength }); } };
"#;
        let ok_report = target.validate_bundle(clean);
        assert!(
            ok_report.is_valid(),
            "unexpected violations: {:?}",
            ok_report.violations
        );
        assert!(
            ok_report.advisories.is_empty(),
            "hoisted codecs must not trigger advisories: {:?}",
            ok_report.advisories
        );

        let bad = r#"
const a = eval("1+1");
const b = new Function("return 2");
const c = (async()=>{}).constructor.constructor("return 3");
const d = WebAssembly.compile(buf);
const e = `tpl ${eval("4")}`;
const f = fetch("https://example.com");
setTimeout(() => {}, 10);
function handler(req, x) {
  const te = new TextEncoder();
  const u = new URL(req.url);
  return structuredClone({ x, p: u.pathname, b: te.encode("a") });
}
"#;
        let report = target.validate_bundle(bad);
        assert!(!report.is_valid());
        let v_kinds: Vec<WorkerdConstraintKind> = report.violations.iter().map(|v| v.kind).collect();
        assert_eq!(
            v_kinds,
            vec![
                WorkerdConstraintKind::EvalCall,
                WorkerdConstraintKind::FunctionConstructor,
                WorkerdConstraintKind::AsyncFunctionConstructor,
                WorkerdConstraintKind::DynamicWebAssemblyCompile,
                WorkerdConstraintKind::EvalCall,
                WorkerdConstraintKind::GlobalScopeIo,
                WorkerdConstraintKind::GlobalScopeIo,
            ]
        );
        let a_kinds: Vec<WorkerdAdvisoryKind> = report.advisories.iter().map(|a| a.kind).collect();
        assert_eq!(
            a_kinds,
            vec![
                WorkerdAdvisoryKind::UnhoistedTextCodec,
                WorkerdAdvisoryKind::JsgUrlHotPath,
                WorkerdAdvisoryKind::StructuredCloneBoundary,
            ]
        );
    }

    #[test]
    fn constraint_validator_enforces_free_tier_size_limit() {
        let mut limits = WorkerdIsolateLimits::free();
        limits.max_script_bytes = 32;
        let report = validate_workerd_bundle(
            "export default { fetch() { return new Response('too big'); } };",
            &limits,
        );
        assert!(!report.is_valid());
        assert_eq!(
            report.violations[0].kind,
            WorkerdConstraintKind::BundleSizeExceeded
        );
    }
}
