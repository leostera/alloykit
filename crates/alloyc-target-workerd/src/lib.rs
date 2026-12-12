pub mod config;
pub mod constraints;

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
    validate_workerd_bundle, WorkerdConstraintKind, WorkerdConstraintViolation,
    WorkerdValidationReport,
};

/// Cloudflare Workers (`cloudflare-workerd-v8`) target lowering backend.
///
/// Tunes framework-agnostic AIR primitives for `workerd`'s V8 + C++ JSG runtime:
/// - Native `Response.json(...)` C++ fast-paths (with optional strict Fetch `undefined` guard)
/// - Hoisted V8 null-prototype Smi jump tables (`Object.create(null)` + dense `switch`)
/// - Deterministic `ArrayBuffer.prototype.transfer(0)` reclamation without `typeof` guards
/// - Pre-`await` dead-binding drops (`x=undefined;`) protecting the 128 MiB isolate heap
/// - Native JSG `URL.canParse`, zero-alloc pathname slicing, BoringSSL Web Crypto,
///   and zero-copy `FixedLengthStream` / `IdentityTransformStream` byte streams
/// - Static constraint verification ensuring zero `eval` / `new Function` / dynamic Wasm compile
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

    /// Validate an emitted JS bundle against Cloudflare Workers runtime constraints.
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
        // Below 4096 static threshold -> skipped
        assert_eq!(
            target.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "small".into(),
                kind: BufferKind::TypedArray,
                static_byte_length: Some(1024),
                size_var_js: None,
            }),
            None
        );
        // Static >= 4096 -> no runtime byteLength check and no typeof transfer check
        assert_eq!(
            target.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "buf".into(),
                kind: BufferKind::TypedArray,
                static_byte_length: Some(8192),
                size_var_js: None,
            }),
            Some("if(!buf.buffer.detached)buf.buffer.transfer(0);".into())
        );
        // Dynamic TypedArray with size_var guard against borrowed caller ArrayBuffer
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
    fn constraint_validator_catches_dynamic_codegen_and_ignores_strings_comments() {
        let target = WorkerdTarget::default();
        let clean = r#"
// eval("commented out") and new Function("x")
const msg = "eval('inside string') new Function('x') WebAssembly.compile(b)";
const tpl = `hello ${"Function('inner')"} world`;
const obj = { eval(x) { return x; } };
obj.eval(42);
export default { fetch() { return Response.json({ ok: true }); } };
"#;
        let ok_report = target.validate_bundle(clean);
        assert!(
            ok_report.is_valid(),
            "unexpected violations: {:?}",
            ok_report.violations
        );

        let bad = r#"
const a = eval("1+1");
const b = new Function("return 2");
const c = (async()=>{}).constructor.constructor("return 3");
const d = WebAssembly.compile(buf);
const e = `tpl ${eval("4")}`;
"#;
        let report = target.validate_bundle(bad);
        assert!(!report.is_valid());
        let kinds: Vec<WorkerdConstraintKind> = report.violations.iter().map(|v| v.kind).collect();
        assert_eq!(
            kinds,
            vec![
                WorkerdConstraintKind::EvalCall,
                WorkerdConstraintKind::FunctionConstructor,
                WorkerdConstraintKind::AsyncFunctionConstructor,
                WorkerdConstraintKind::DynamicWebAssemblyCompile,
                WorkerdConstraintKind::EvalCall,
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
