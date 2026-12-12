pub mod dispatch;
pub mod hidden_class;
pub mod json_buffer;
pub mod memory;

use alloyc_air::{
    ArrayHoleCheckSpec, BufferReclaimSpec, JsonResponseSpec, ObjectEntriesLoopSpec,
    PreAwaitDropSpec, StreamTransformSpec, StringDispatchTable, TargetProfile, UrlParseCheckSpec,
    UrlPathnameSpec, WebCryptoDigestSpec, GOOGLE_CHROMIUM_V8, NODEJS_NODE_V8,
};
use alloyc_codegen_js::{
    emit_array_hole_check_for_profile, emit_buffer_reclaim_for_profile,
    emit_object_entries_loop_for_profile, emit_pre_await_drop_for_profile,
    emit_stream_transform_for_profile, emit_url_can_parse_for_profile,
    emit_url_pathname_for_profile, emit_web_crypto_digest_for_profile, EmittedDispatch,
    TargetCodegen,
};

pub use hidden_class::{
    ArrayCollectSpec, ClassFieldSpec, ClearPropertySpec, MonomorphicClassSpec,
    MonomorphicObjectSpec, ObjectFieldSpec,
};
pub use json_buffer::HoistedJsonResponse;
pub use memory::AutoFreeBufferSpec;

/// Concrete V8 host runtime differentiating Node.js-native fast paths from Chromium Web APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V8Runtime {
    /// Node.js V8 (`nodejs-node-v8`): native `Buffer` fast paths, undici header tuning,
    /// guaranteed ES2024 `ArrayBuffer.prototype.transfer(0)`.
    NodeJs,
    /// Chromium / Chrome V8 (`google-chromium-v8`): pure Web Platform APIs (`TextEncoder`,
    /// `Uint8Array`) with feature-guarded `ArrayBuffer.prototype.transfer`.
    Chromium,
}

/// V8-specific optimization thresholds and codegen switches, empirically calibrated on V8 14.6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V8Tuning {
    /// Minimum dispatch arms before switching from an `if/else if` chain to
    /// `Object.assign(Object.create(null), ...)` + dense integer `switch` (default: 8).
    pub string_dispatch_threshold: usize,
    /// Minimum `ArrayBuffer` size (bytes) eligible for deterministic `transfer(0)` reclamation
    /// (default: 4096, matching V8's external-memory page boundary).
    pub auto_free_min_bytes: usize,
    /// Skip `typeof ab.transfer === "function"` guard when ES2024 transfer is guaranteed native.
    pub omit_transfer_feature_check: bool,
    /// Clear dead uncaptured locals (`x = undefined;`) before `await` to shrink async frames.
    pub pre_await_drop: bool,
    /// Hot-function inline bytecode budget matching V8 Maglev's ~100B small-function heuristic.
    pub inline_bytecode_budget: usize,
    /// Prefer `[]` + `.push()` over `new Array(n)` to keep `PACKED_*_ELEMENTS`.
    pub prefer_packed_arrays: bool,
    /// Lower UTF-8 encoding, byte-length, and concatenation to Node.js native `Buffer` APIs.
    pub use_node_buffer_fast_paths: bool,
    /// Maximum own properties kept in-object before V8 spills to an out-of-object backing store.
    pub max_fast_in_object_properties: usize,
}

impl V8Tuning {
    pub const fn node_default() -> Self {
        Self {
            string_dispatch_threshold: NODEJS_NODE_V8.string_dispatch_threshold,
            auto_free_min_bytes: NODEJS_NODE_V8.auto_free_min_bytes,
            omit_transfer_feature_check: true,
            pre_await_drop: NODEJS_NODE_V8.pre_await_drop,
            inline_bytecode_budget: NODEJS_NODE_V8.inline_bytecode_budget,
            prefer_packed_arrays: !NODEJS_NODE_V8.prefer_new_array_collect,
            use_node_buffer_fast_paths: true,
            max_fast_in_object_properties: 32,
        }
    }

    pub const fn chromium_default() -> Self {
        Self {
            string_dispatch_threshold: GOOGLE_CHROMIUM_V8.string_dispatch_threshold,
            auto_free_min_bytes: GOOGLE_CHROMIUM_V8.auto_free_min_bytes,
            omit_transfer_feature_check: GOOGLE_CHROMIUM_V8.omit_transfer_feature_check,
            pre_await_drop: GOOGLE_CHROMIUM_V8.pre_await_drop,
            inline_bytecode_budget: GOOGLE_CHROMIUM_V8.inline_bytecode_budget,
            prefer_packed_arrays: !GOOGLE_CHROMIUM_V8.prefer_new_array_collect,
            use_node_buffer_fast_paths: false,
            max_fast_in_object_properties: 32,
        }
    }
}

/// Node.js / Chromium V8 target lowering backend implementing `TargetCodegen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V8Target {
    pub profile: TargetProfile,
    pub runtime: V8Runtime,
    pub tuning: V8Tuning,
}

impl V8Target {
    /// Target for `nodejs-node-v8` with Node.js native `Buffer` and undici JSON tuning.
    pub const fn node() -> Self {
        let tuning = V8Tuning::node_default();
        let mut profile = NODEJS_NODE_V8;
        profile.omit_transfer_feature_check = tuning.omit_transfer_feature_check;
        Self {
            profile,
            runtime: V8Runtime::NodeJs,
            tuning,
        }
    }

    /// Target for `google-chromium-v8` with Web-standard Buffer/TextEncoder lowering.
    pub const fn chromium() -> Self {
        Self {
            profile: GOOGLE_CHROMIUM_V8,
            runtime: V8Runtime::Chromium,
            tuning: V8Tuning::chromium_default(),
        }
    }

    /// Construct a `V8Target` from a `TargetProfile` if it matches `nodejs-node-v8` or
    /// `google-chromium-v8`, preserving every profile flag verbatim.
    pub fn from_profile(profile: TargetProfile) -> Option<Self> {
        match profile.triple {
            "nodejs-node-v8" => Some(Self {
                profile,
                runtime: V8Runtime::NodeJs,
                tuning: V8Tuning {
                    string_dispatch_threshold: profile.string_dispatch_threshold,
                    auto_free_min_bytes: profile.auto_free_min_bytes,
                    omit_transfer_feature_check: profile.omit_transfer_feature_check,
                    pre_await_drop: profile.pre_await_drop,
                    inline_bytecode_budget: profile.inline_bytecode_budget,
                    prefer_packed_arrays: !profile.prefer_new_array_collect,
                    ..V8Tuning::node_default()
                },
            }),
            "google-chromium-v8" => Some(Self {
                profile,
                runtime: V8Runtime::Chromium,
                tuning: V8Tuning {
                    string_dispatch_threshold: profile.string_dispatch_threshold,
                    auto_free_min_bytes: profile.auto_free_min_bytes,
                    omit_transfer_feature_check: profile.omit_transfer_feature_check,
                    pre_await_drop: profile.pre_await_drop,
                    inline_bytecode_budget: profile.inline_bytecode_budget,
                    prefer_packed_arrays: !profile.prefer_new_array_collect,
                    ..V8Tuning::chromium_default()
                },
            }),
            _ => None,
        }
    }

    /// Override tuning parameters while synchronizing the underlying `TargetProfile` fields.
    pub const fn with_tuning(mut self, tuning: V8Tuning) -> Self {
        self.tuning = tuning;
        self.profile.string_dispatch_threshold = tuning.string_dispatch_threshold;
        self.profile.auto_free_min_bytes = tuning.auto_free_min_bytes;
        self.profile.omit_transfer_feature_check = tuning.omit_transfer_feature_check;
        self.profile.pre_await_drop = tuning.pre_await_drop;
        self.profile.inline_bytecode_budget = tuning.inline_bytecode_budget;
        self.profile.prefer_new_array_collect = !tuning.prefer_packed_arrays;
        self
    }
}

impl Default for V8Target {
    fn default() -> Self {
        Self::node()
    }
}

impl TargetCodegen for V8Target {
    fn profile(&self) -> TargetProfile {
        self.profile
    }

    fn emit_json_response(&self, spec: &JsonResponseSpec) -> String {
        self.emit_v8_json_response_expr(spec)
    }

    fn emit_hoisted_string_dispatch(
        &self,
        table: &StringDispatchTable,
        table_var: &str,
    ) -> EmittedDispatch {
        dispatch::emit_v8_hoisted_dispatch(
            table,
            table_var,
            self.profile.string_dispatch_mode,
            self.tuning.string_dispatch_threshold,
        )
    }

    fn emit_buffer_reclaim(&self, spec: &BufferReclaimSpec) -> Option<String> {
        emit_buffer_reclaim_for_profile(spec, &self.profile())
    }

    fn emit_pre_await_drop(&self, spec: &PreAwaitDropSpec) -> Option<String> {
        emit_pre_await_drop_for_profile(spec, &self.profile())
    }

    fn emit_url_can_parse(&self, spec: &UrlParseCheckSpec) -> String {
        emit_url_can_parse_for_profile(spec, &self.profile())
    }

    fn emit_url_pathname(&self, spec: &UrlPathnameSpec) -> String {
        emit_url_pathname_for_profile(spec, &self.profile())
    }

    fn emit_web_crypto_digest(&self, spec: &WebCryptoDigestSpec) -> String {
        emit_web_crypto_digest_for_profile(spec)
    }

    fn emit_web_crypto_uuid(&self) -> String {
        "crypto.randomUUID()".to_string()
    }

    fn emit_stream_transform(&self, spec: &StreamTransformSpec) -> String {
        emit_stream_transform_for_profile(spec)
    }

    fn emit_array_hole_check(&self, spec: &ArrayHoleCheckSpec) -> String {
        emit_array_hole_check_for_profile(spec, &self.profile())
    }

    fn emit_object_entries_loop(&self, spec: &ObjectEntriesLoopSpec) -> String {
        emit_object_entries_loop_for_profile(spec, &self.profile())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_air::{
        ArrayHoleCheck, BufferKind, CryptoHashAlgorithm, LoopDeclKind, ObjectEntriesLoop,
        StringDispatchArm, CLOUDFLARE_WORKERD_V8, OVEN_BUN_JSC,
    };

    fn make_arms(count: usize) -> Vec<StringDispatchArm> {
        (0..count)
            .map(|i| StringDispatchArm {
                key: format!("/r/{i}"),
                body_js: format!("return {i};"),
            })
            .collect()
    }

    #[test]
    fn profiles_and_from_profile_match_node_and_chromium() {
        let node = V8Target::node();
        assert_eq!(node.profile().triple, "nodejs-node-v8");
        assert_eq!(node.runtime, V8Runtime::NodeJs);
        assert!(node.tuning.use_node_buffer_fast_paths);
        assert!(node.tuning.omit_transfer_feature_check);
        assert!(node.profile().omit_transfer_feature_check);
        assert!(node.tuning.pre_await_drop);
        assert_eq!(node.tuning.auto_free_min_bytes, 4096);
        assert_eq!(node.tuning.string_dispatch_threshold, 8);
        assert_eq!(node.profile().array_hole_check, ArrayHoleCheck::In);
        assert_eq!(node.profile().object_entries_loop, ObjectEntriesLoop::ForIn);
        assert!(!node.profile().prefer_new_array_collect);

        let chrome = V8Target::chromium();
        assert_eq!(chrome.profile(), GOOGLE_CHROMIUM_V8);
        assert_eq!(chrome.runtime, V8Runtime::Chromium);
        assert!(!chrome.tuning.use_node_buffer_fast_paths);
        assert!(!chrome.tuning.omit_transfer_feature_check);
        assert!(chrome.tuning.pre_await_drop);

        let from_node = V8Target::from_profile(NODEJS_NODE_V8).expect("nodejs profile");
        assert_eq!(from_node.profile(), NODEJS_NODE_V8);
        assert_eq!(from_node.runtime, V8Runtime::NodeJs);
        assert_eq!(V8Target::from_profile(GOOGLE_CHROMIUM_V8), Some(chrome));
        assert_eq!(V8Target::from_profile(CLOUDFLARE_WORKERD_V8), None);
        assert_eq!(V8Target::from_profile(OVEN_BUN_JSC), None);
    }

    #[test]
    fn with_tuning_syncs_profile_thresholds() {
        let mut tuning = V8Tuning::node_default();
        tuning.string_dispatch_threshold = 12;
        tuning.auto_free_min_bytes = 8192;
        tuning.omit_transfer_feature_check = false;
        tuning.pre_await_drop = false;
        tuning.inline_bytecode_budget = 140;

        let target = V8Target::node().with_tuning(tuning);
        assert_eq!(target.profile().string_dispatch_threshold, 12);
        assert_eq!(target.profile().auto_free_min_bytes, 8192);
        assert!(!target.profile().omit_transfer_feature_check);
        assert!(!target.profile().pre_await_drop);
        assert_eq!(target.profile().inline_bytecode_budget, 140);
    }

    #[test]
    fn target_codegen_dispatch_handles_threshold_dedup_and_proto() {
        let target = V8Target::node();
        let codegen: &dyn TargetCodegen = &target;

        let small = StringDispatchTable {
            scrutinee_js: "getPath()".to_string(),
            arms: make_arms(3),
            default_js: Some("return -1;".to_string()),
        };
        let small_out = codegen.emit_hoisted_string_dispatch(&small, "_d");
        assert!(small_out.hoisted_decl.is_none());
        assert!(
            small_out
                .dispatch_stmt
                .starts_with("const _d_k=getPath();if(_d_k===\"/r/0\")")
        );
        assert!(small_out.dispatch_stmt.ends_with("else{return -1;}"));

        let mut large_arms = make_arms(8);
        large_arms[0].key = "__proto__".to_string();
        large_arms.push(StringDispatchArm {
            key: "__proto__".to_string(),
            body_js: "return 999;".to_string(),
        });
        let large = StringDispatchTable {
            scrutinee_js: "p".to_string(),
            arms: large_arms,
            default_js: Some("return -1;".to_string()),
        };
        let large_out = codegen.emit_hoisted_string_dispatch(&large, "_rt");
        let decl = large_out
            .hoisted_decl
            .as_deref()
            .expect("table should be hoisted at >= 8 arms");
        assert!(decl.contains("Object.assign(Object.create(null)"));
        assert!(decl.contains("[\"__proto__\"]:0"));
        assert!(
            !large_out.dispatch_stmt.contains("return 999;"),
            "duplicate key must keep first arm"
        );
        assert!(large_out.dispatch_stmt.starts_with("switch(_rt[p]){case 0:"));
        assert_eq!(
            codegen.emit_string_dispatch(&large, "_rt"),
            large_out.into_inline_js()
        );
    }

    #[test]
    fn monomorphic_object_class_and_clear_never_emit_delete() {
        let target = V8Target::node();
        let obj = target.emit_monomorphic_object(&MonomorphicObjectSpec {
            fields: vec![
                ObjectFieldSpec::value("id", "42"),
                ObjectFieldSpec::undefined("note"),
                ObjectFieldSpec::value("__proto__", "null"),
            ],
        });
        assert_eq!(obj, "{id:42,note:undefined,[\"__proto__\"]:null}");
        assert!(!obj.contains("delete"));

        let clear = target.emit_clear_property(&ClearPropertySpec {
            target_expr: "rec".to_string(),
            key: "note".to_string(),
        });
        assert_eq!(clear, "rec.note=undefined;");
        assert!(!clear.contains("delete"));

        let cls = target.emit_monomorphic_class(&MonomorphicClassSpec {
            class_name: "RecordBox".to_string(),
            params: vec!["a".to_string(), "b".to_string()],
            fields: vec![
                ClassFieldSpec {
                    name: "a".to_string(),
                    init_js: "a".to_string(),
                },
                ClassFieldSpec {
                    name: "b".to_string(),
                    init_js: "b??undefined".to_string(),
                },
                ClassFieldSpec {
                    name: "cache".to_string(),
                    init_js: "null".to_string(),
                },
            ],
            methods_js: vec!["sum(){return this.a+(this.b|0)}".to_string()],
        });
        assert!(cls.starts_with(
            "class RecordBox{constructor(a,b){this.a=a;this.b=b??undefined;this.cache=null;}"
        ));
        assert!(!cls.contains("delete"));
    }

    #[test]
    fn target_codegen_buffer_reclaim_and_pre_await_drop() {
        let node = V8Target::node();
        let chrome = V8Target::chromium();

        assert_eq!(
            node.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "ab".to_string(),
                kind: BufferKind::ArrayBuffer,
                static_byte_length: Some(1024),
                size_var_js: None,
            }),
            None
        );

        assert_eq!(
            node.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "ab".to_string(),
                kind: BufferKind::ArrayBuffer,
                static_byte_length: Some(4096),
                size_var_js: None,
            }),
            Some("if(!ab.detached)ab.transfer(0);".to_string())
        );

        let dyn_typed = chrome
            .emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "view".to_string(),
                kind: BufferKind::TypedArray,
                static_byte_length: None,
                size_var_js: Some("__sz".to_string()),
            })
            .expect("dynamic TypedArray emits reclaim guard");
        assert!(dyn_typed.contains("typeof __sz===\"number\""));
        assert!(dyn_typed.contains("view.byteLength>=4096"));
        assert!(dyn_typed.contains("!view.buffer.detached"));
        assert!(dyn_typed.contains("typeof view.buffer.transfer===\"function\""));

        assert_eq!(
            node.emit_auto_free_buffer(&AutoFreeBufferSpec {
                buffer_expr: "ab".to_string(),
                known_byte_length: Some(4096),
                region_body_js: "work(ab);".to_string(),
            }),
            "try{work(ab);}finally{if(!ab.detached)ab.transfer(0);}"
        );

        assert_eq!(
            node.emit_pre_await_drop(&PreAwaitDropSpec {
                bindings_js: vec!["raw".to_string(), "parsed".to_string()],
            }),
            Some("raw=undefined;parsed=undefined;".to_string())
        );
        assert_eq!(
            node.emit_pre_await_drop(&PreAwaitDropSpec {
                bindings_js: vec![],
            }),
            None
        );

        let mut no_drop = V8Tuning::node_default();
        no_drop.pre_await_drop = false;
        assert_eq!(
            node.with_tuning(no_drop)
                .emit_pre_await_drop(&PreAwaitDropSpec {
                    bindings_js: vec!["raw".to_string()],
                }),
            None
        );
    }

    #[test]
    fn target_codegen_web_crypto_url_streams_and_loops() {
        let node = V8Target::node();
        let codegen: &dyn TargetCodegen = &node;

        assert_eq!(
            codegen.emit_url_can_parse(&UrlParseCheckSpec {
                input_js: "raw".to_string(),
            }),
            "URL.canParse(raw)"
        );
        assert!(codegen
            .emit_url_pathname(&UrlPathnameSpec {
                url_expr_js: "req.url".to_string(),
            })
            .contains("u.indexOf(\"://\")"));
        assert_eq!(
            codegen.emit_web_crypto_digest(&WebCryptoDigestSpec {
                algorithm: CryptoHashAlgorithm::Sha256,
                data_js: "bytes".to_string(),
            }),
            "crypto.subtle.digest(\"SHA-256\",bytes)"
        );
        assert_eq!(codegen.emit_web_crypto_uuid(), "crypto.randomUUID()");
        assert_eq!(
            codegen.emit_stream_transform(&StreamTransformSpec {
                fixed_length_js: Some("128".to_string()),
            }),
            "new TransformStream()"
        );
        assert_eq!(
            codegen.emit_array_hole_check(&ArrayHoleCheckSpec {
                array_js: "arr".to_string(),
                index_js: "i".to_string(),
            }),
            "(i in arr)"
        );
        let loop_js = codegen.emit_object_entries_loop(&ObjectEntriesLoopSpec {
            object_js: "obj".to_string(),
            key_var: "k".to_string(),
            value_var: "v".to_string(),
            decl_kind: LoopDeclKind::Const,
            body_js: "acc+=v;".to_string(),
            uid: 0,
        });
        assert!(loop_js.contains("for(const __ak_ok0 in __ak_oe0)"));
        assert!(loop_js.contains("Object.prototype.hasOwnProperty.call"));
    }

    #[test]
    fn node_vs_chromium_json_and_buffer_lowering() {
        let node = V8Target::node();
        let chrome = V8Target::chromium();

        let spec = JsonResponseSpec {
            payload_js: "data".to_string(),
            status_js: Some("201".to_string()),
            headers_js: None,
        };
        assert_eq!(
            node.emit_json_response(&spec),
            "new Response(JSON.stringify(data),{status:201,headers:{\"content-type\":\"application/json\"}})"
        );

        let hoisted_node = node.emit_json_response_with_shared_headers(&spec, "_JH");
        assert_eq!(
            hoisted_node.header_decl.as_deref(),
            Some("const _JH={\"content-type\":\"application/json\"};")
        );
        assert_eq!(
            hoisted_node.response_expr,
            "new Response(JSON.stringify(data),{status:201,headers:_JH})"
        );

        let hoisted_chrome = chrome.emit_json_response_with_shared_headers(&spec, "_JH");
        assert_eq!(
            hoisted_chrome.header_decl.as_deref(),
            Some("const _JH={\"content-type\":\"application/json\"};")
        );

        assert_eq!(node.emit_utf8_encode("s"), "Buffer.from(s,\"utf8\")");
        assert_eq!(chrome.emit_utf8_encode("s"), "new TextEncoder().encode(s)");
        assert_eq!(
            node.emit_utf8_byte_length("s"),
            "Buffer.byteLength(s,\"utf8\")"
        );
        assert_eq!(
            chrome.emit_utf8_byte_length("s"),
            "new TextEncoder().encode(s).byteLength"
        );
        assert_eq!(node.emit_bytes_concat(&["a", "b"]), "Buffer.concat([a,b])");
        assert!(chrome
            .emit_bytes_concat(&["a", "b"])
            .contains("new Uint8Array(n)"));
        assert_eq!(
            node.emit_json_buffer("obj"),
            "Buffer.from(JSON.stringify(obj),\"utf8\")"
        );
        assert_eq!(
            chrome.emit_json_buffer("obj"),
            "new TextEncoder().encode(JSON.stringify(obj))"
        );

        let comma_spec = JsonResponseSpec {
            payload_js: "track(),data".to_string(),
            status_js: Some("bump(),201".to_string()),
            headers_js: None,
        };
        assert_eq!(
            node.emit_json_response(&comma_spec),
            "new Response(JSON.stringify((track(),data)),{status:(bump(),201),headers:{\"content-type\":\"application/json\"}})"
        );
        assert_eq!(
            node.emit_utf8_encode("a(),b"),
            "Buffer.from((a(),b),\"utf8\")"
        );
    }
}
