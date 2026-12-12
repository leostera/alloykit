//! Oven Bun (`oven-bun-jsc`) target profile and JS lowering backend for `alloyc`.
//!
//! Implements the full unified `alloyc_codegen_js::TargetCodegen` trait with JSC + Bun native
//! API tuning:
//! - Native Zig `Response.json(...)` fast-path (`OVEN_BUN_JSC.use_fast_json_response = true`).
//! - JSC string dispatch: native `switch (str)` below threshold (`op_switch_string`, single
//!   scrutinee evaluation) and hoisted `Map` + dense int `switch` (`op_switch_imm`) at/above
//!   threshold with first-match key deduplication (`EmittedDispatch`).
//! - Guard-free ES2024 `ArrayBuffer.prototype.transfer(0)` reclamation above `8192` bytes
//!   (`omit_transfer_feature_check = true`) and JSC `pre_await_drop = false`.
//! - Native `URL.canParse`, zero-alloc URL pathname slicing, BoringSSL Web Crypto (`crypto.subtle`
//!   & `crypto.randomUUID`), Web Streams, JSC `(idx in arr)` hole checks, and JSC `for-in`
//!   `Object.entries` loops.
//! - Bun-specific extensions: `Bun.serve({ routes, fetch })`, `Bun.hash.*`, `Bun.escapeHTML`,
//!   `Buffer.byteLength`, `Buffer.from` / `TextEncoder`, and JSC `new Array(n)` collection.

pub mod dispatch;
mod expr;
pub mod intrinsics;
pub mod response;
pub mod serve;

pub use dispatch::emit_bun_hoisted_string_dispatch;
pub use intrinsics::{ArrayCollectSpec, BunHashAlgorithm};
pub use response::emit_bun_json_response;
pub use serve::{BunMethodRoute, BunRouteEntry, BunRouteTarget, BunServeSpec};

use crate::expr::{wrap_arg, wrap_equality_operand};
use alloyc_air::{
    ArrayHoleCheckSpec, BufferReclaimSpec, JsonResponseSpec, ObjectEntriesLoopSpec,
    PreAwaitDropSpec, StreamTransformSpec, StringDispatchTable, TargetProfile, UrlParseCheckSpec,
    UrlPathnameSpec, WebCryptoDigestSpec, OVEN_BUN_JSC,
};
use alloyc_codegen_js::{
    emit_buffer_reclaim_for_profile, emit_object_entries_loop_for_profile,
    emit_pre_await_drop_for_profile, emit_url_pathname_for_profile, js_string_literal,
    EmittedDispatch, TargetCodegen,
};

/// Oven Bun (`oven-bun-jsc`) target lowering backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BunTarget {
    dispatch_threshold: usize,
    auto_free_min_bytes: usize,
}

impl BunTarget {
    /// Construct the default `oven-bun-jsc` target using `OVEN_BUN_JSC` profile defaults.
    pub const fn new() -> Self {
        Self {
            dispatch_threshold: OVEN_BUN_JSC.string_dispatch_threshold,
            auto_free_min_bytes: OVEN_BUN_JSC.auto_free_min_bytes,
        }
    }

    /// Configured minimum `ArrayBuffer` byte length for automatic `transfer(0)` reclamation.
    pub const fn auto_free_min_bytes(&self) -> usize {
        self.auto_free_min_bytes
    }

    /// Override the string dispatch threshold (minimum arms before switching to `Map` int switch).
    pub const fn with_dispatch_threshold(mut self, threshold: usize) -> Self {
        self.dispatch_threshold = threshold;
        self
    }

    /// Override the minimum `ArrayBuffer` byte length for automatic `transfer(0)` reclamation.
    pub const fn with_auto_free_min_bytes(mut self, min_bytes: usize) -> Self {
        self.auto_free_min_bytes = min_bytes;
        self
    }
}

impl Default for BunTarget {
    fn default() -> Self {
        Self::new()
    }
}

impl TargetCodegen for BunTarget {
    fn profile(&self) -> TargetProfile {
        TargetProfile {
            string_dispatch_threshold: self.dispatch_threshold,
            auto_free_min_bytes: self.auto_free_min_bytes,
            ..OVEN_BUN_JSC
        }
    }

    fn emit_json_response(&self, spec: &JsonResponseSpec) -> String {
        emit_bun_json_response(spec)
    }

    fn emit_hoisted_string_dispatch(
        &self,
        table: &StringDispatchTable,
        table_var: &str,
    ) -> EmittedDispatch {
        emit_bun_hoisted_string_dispatch(table, table_var, self.dispatch_threshold)
    }

    fn emit_buffer_reclaim(&self, spec: &BufferReclaimSpec) -> Option<String> {
        emit_buffer_reclaim_for_profile(spec, &self.profile())
    }

    fn emit_pre_await_drop(&self, spec: &PreAwaitDropSpec) -> Option<String> {
        emit_pre_await_drop_for_profile(spec, &self.profile())
    }

    fn emit_url_can_parse(&self, spec: &UrlParseCheckSpec) -> String {
        format!("URL.canParse({})", wrap_arg(&spec.input_js))
    }

    fn emit_url_pathname(&self, spec: &UrlPathnameSpec) -> String {
        emit_url_pathname_for_profile(spec, &self.profile())
    }

    fn emit_web_crypto_digest(&self, spec: &WebCryptoDigestSpec) -> String {
        format!(
            "crypto.subtle.digest({},{})",
            js_string_literal(spec.algorithm.as_web_crypto_name()),
            wrap_arg(&spec.data_js)
        )
    }

    fn emit_web_crypto_uuid(&self) -> String {
        "crypto.randomUUID()".to_string()
    }

    fn emit_stream_transform(&self, _spec: &StreamTransformSpec) -> String {
        "new TransformStream()".to_string()
    }

    fn emit_array_hole_check(&self, spec: &ArrayHoleCheckSpec) -> String {
        let idx = wrap_equality_operand(&spec.index_js);
        let arr = wrap_equality_operand(&spec.array_js);
        format!("({idx} in {arr})")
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
        StringDispatchArm, StringDispatchMode, TargetEngine,
    };

    fn make_arms(n: usize) -> Vec<StringDispatchArm> {
        (0..n)
            .map(|i| StringDispatchArm {
                key: format!("/r/{i}"),
                body_js: format!("return {i};"),
            })
            .collect()
    }

    #[test]
    fn profile_matches_oven_bun_jsc_invariants() {
        let target = BunTarget::default();
        let profile = target.profile();
        assert_eq!(profile, OVEN_BUN_JSC);
        assert_eq!(profile.triple, "oven-bun-jsc");
        assert_eq!(profile.engine, TargetEngine::Jsc);
        assert_eq!(profile.string_dispatch_mode, StringDispatchMode::MapIntSwitch);
        assert_eq!(profile.string_dispatch_threshold, 16);
        assert_eq!(profile.auto_free_min_bytes, 8192);
        assert!(profile.omit_transfer_feature_check);
        assert!(!profile.pre_await_drop);
        assert!(profile.use_fast_json_response);
        assert!(profile.prefer_native_web_fast_paths);
        assert_eq!(profile.inline_bytecode_budget, 700);
        assert_eq!(profile.array_hole_check, ArrayHoleCheck::In);
        assert_eq!(profile.object_entries_loop, ObjectEntriesLoop::ForIn);
        assert!(profile.prefer_new_array_collect);
    }

    #[test]
    fn json_response_uses_native_bun_fast_path() {
        let target = BunTarget::default();
        let cg: &dyn TargetCodegen = &target;
        assert_eq!(
            cg.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: None,
                headers_js: None,
            }),
            "Response.json(data)"
        );
        assert_eq!(
            cg.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: Some("200".into()),
                headers_js: None,
            }),
            "Response.json(data)"
        );
        assert_eq!(
            cg.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: Some("201".into()),
                headers_js: None,
            }),
            "Response.json(data,{status:201})"
        );
        assert_eq!(
            cg.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: Some("200".into()),
                headers_js: Some("hdrs".into()),
            }),
            "Response.json(data,{headers:hdrs})"
        );
        assert_eq!(
            cg.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: Some("400".into()),
                headers_js: Some(r#"{"x-err":"1"}"#.into()),
            }),
            r#"Response.json(data,{status:400,headers:{"x-err":"1"}})"#
        );
    }

    #[test]
    fn json_response_parenthesizes_comma_expression_payload() {
        let target = BunTarget::default();
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
                payload_js: "sideEffect(),result".into(),
                status_js: None,
                headers_js: None,
            }),
            "Response.json((sideEffect(),result))"
        );
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
                payload_js: "{a:1,b:2}".into(),
                status_js: None,
                headers_js: None,
            }),
            "Response.json({a:1,b:2})"
        );
    }

    #[test]
    fn string_dispatch_empty_single_small_and_large_via_trait() {
        let target = BunTarget::default();
        let cg: &dyn TargetCodegen = &target;

        let empty = StringDispatchTable {
            scrutinee_js: "p".into(),
            arms: vec![],
            default_js: Some("return -1;".into()),
        };
        assert_eq!(cg.emit_string_dispatch(&empty, "_t"), "return -1;");

        let one = StringDispatchTable {
            scrutinee_js: "p".into(),
            arms: make_arms(1),
            default_js: Some("return -1;".into()),
        };
        assert_eq!(
            cg.emit_string_dispatch(&one, "_t"),
            r#"if(p==="/r/0"){return 0;}else{return -1;}"#
        );

        let mut small_arms = make_arms(3);
        small_arms.push(StringDispatchArm {
            key: "/users/{}/profile".into(),
            body_js: "return 99;".into(),
        });
        let small = StringDispatchTable {
            scrutinee_js: "getPath()".into(),
            arms: small_arms,
            default_js: Some("return -1;".into()),
        };
        let small_emitted = cg.emit_hoisted_string_dispatch(&small, "_t");
        assert!(small_emitted.hoisted_decl.is_none());
        assert!(small_emitted
            .dispatch_stmt
            .starts_with(r#"switch(getPath()){case "/r/0":{return 0;}break;"#));
        assert!(small_emitted
            .dispatch_stmt
            .contains(r#"case "/users/{}/profile":{return 99;}break;"#));
        assert!(small_emitted.dispatch_stmt.ends_with("default:{return -1;}}"));

        let large = StringDispatchTable {
            scrutinee_js: "p".into(),
            arms: make_arms(16),
            default_js: Some("return -1;".into()),
        };
        let hoisted = cg.emit_hoisted_string_dispatch(&large, "_tbl");
        let init = hoisted.hoisted_decl.as_deref().unwrap_or("");
        assert!(init.starts_with(r#"const _tbl=new Map([["/r/0",0],"#));
        assert!(init.ends_with(r#"["/r/15",15]]);"#));
        assert!(hoisted
            .dispatch_stmt
            .starts_with("switch(_tbl.get(p)){case 0:{return 0;}break;"));
        assert!(hoisted.dispatch_stmt.ends_with("default:{return -1;}}"));
    }

    #[test]
    fn string_dispatch_deduplicates_duplicate_keys_first_wins() {
        let target = BunTarget::new().with_dispatch_threshold(2);
        let table = StringDispatchTable {
            scrutinee_js: "k".into(),
            arms: vec![
                StringDispatchArm {
                    key: "dup".into(),
                    body_js: "return 1;".into(),
                },
                StringDispatchArm {
                    key: "other".into(),
                    body_js: "return 2;".into(),
                },
                StringDispatchArm {
                    key: "dup".into(),
                    body_js: "return 99;".into(),
                },
            ],
            default_js: Some("return 0;".into()),
        };
        let js = target.emit_string_dispatch(&table, "_m");
        assert!(js.contains(r#"["dup",0],["other",1]"#));
        assert!(!js.contains("return 99;"));
    }

    #[test]
    fn unified_memory_web_and_loop_trait_hooks() {
        let target = BunTarget::default();
        let cg: &dyn TargetCodegen = &target;

        // Buffer reclaim: skipped below 8192, guard-free transfer(0) at/above 8192.
        assert_eq!(
            cg.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "small".into(),
                kind: BufferKind::ArrayBuffer,
                static_byte_length: Some(4096),
                size_var_js: None,
            }),
            None
        );
        assert_eq!(
            cg.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "ab".into(),
                kind: BufferKind::ArrayBuffer,
                static_byte_length: Some(8192),
                size_var_js: None,
            }),
            Some("if(!ab.detached)ab.transfer(0);".into())
        );
        assert_eq!(
            cg.emit_buffer_reclaim(&BufferReclaimSpec {
                binding_js: "view".into(),
                kind: BufferKind::TypedArray,
                static_byte_length: None,
                size_var_js: Some("__sz0".into()),
            }),
            Some(
                r#"if(typeof __sz0==="number"&&view.byteLength>=8192&&!view.buffer.detached)view.buffer.transfer(0);"#
                    .into()
            )
        );

        // Pre-await drop: disabled on JSC (`pre_await_drop = false`).
        assert_eq!(
            cg.emit_pre_await_drop(&PreAwaitDropSpec {
                bindings_js: vec!["payload".into()],
            }),
            None
        );

        // URL, Web Crypto, Web Streams.
        assert_eq!(
            cg.emit_url_can_parse(&UrlParseCheckSpec {
                input_js: "raw".into(),
            }),
            "URL.canParse(raw)"
        );
        assert_eq!(
            cg.emit_url_can_parse(&UrlParseCheckSpec {
                input_js: "a(),b".into(),
            }),
            "URL.canParse((a(),b))"
        );
        assert!(cg
            .emit_url_pathname(&UrlPathnameSpec {
                url_expr_js: "req.url".into(),
            })
            .contains(r#"u.indexOf("://")"#));
        assert_eq!(
            cg.emit_web_crypto_digest(&WebCryptoDigestSpec {
                algorithm: CryptoHashAlgorithm::Sha256,
                data_js: "bytes".into(),
            }),
            r#"crypto.subtle.digest("SHA-256",bytes)"#
        );
        assert_eq!(cg.emit_web_crypto_uuid(), "crypto.randomUUID()");
        assert_eq!(
            cg.emit_stream_transform(&StreamTransformSpec {
                fixed_length_js: Some("1024".into()),
            }),
            "new TransformStream()"
        );

        // Loops: JSC `in` hole check & `for-in` Object.entries lowering.
        assert_eq!(
            cg.emit_array_hole_check(&ArrayHoleCheckSpec {
                array_js: "arr".into(),
                index_js: "i".into(),
            }),
            "(i in arr)"
        );
        assert_eq!(
            cg.emit_array_hole_check(&ArrayHoleCheckSpec {
                array_js: "a ?? b".into(),
                index_js: "i + 1".into(),
            }),
            "((i + 1) in (a ?? b))"
        );
        let oe = cg.emit_object_entries_loop(&ObjectEntriesLoopSpec {
            object_js: "obj".into(),
            key_var: "k".into(),
            value_var: "v".into(),
            decl_kind: LoopDeclKind::Const,
            body_js: "acc+=v;".into(),
            uid: 0,
        });
        assert!(oe.contains("for(const __ak_ok0 in __ak_oe0)"));
        assert!(oe.contains("Object.prototype.hasOwnProperty.call(__ak_oe0,__ak_ok0)"));
    }

    #[test]
    fn bun_serve_emits_static_routes_and_method_maps() {
        let target = BunTarget::default();
        let js = target.emit_serve(&BunServeSpec {
            port_js: Some("3000".into()),
            hostname_js: Some(r#""127.0.0.1""#.into()),
            routes: vec![
                BunRouteEntry {
                    path: "/health".into(),
                    target: BunRouteTarget::StaticResponse {
                        expr_js: r#"new Response("ok")"#.into(),
                    },
                },
                BunRouteEntry {
                    path: "/users/:id".into(),
                    target: BunRouteTarget::MethodMap(vec![
                        BunMethodRoute {
                            method: "get".into(),
                            fn_js: "req=>Response.json({id:req.params.id})".into(),
                        },
                        BunMethodRoute {
                            method: "POST".into(),
                            fn_js: "req=>Response.json({created:true},{status:201})".into(),
                        },
                    ]),
                },
            ],
            fetch_js: Some(r#"()=>new Response("Not Found",{status:404})"#.into()),
            error_js: None,
        });
        assert_eq!(
            js,
            r#"Bun.serve({port:3000,hostname:"127.0.0.1",routes:{"/health":new Response("ok"),"/users/:id":{GET:req=>Response.json({id:req.params.id}),POST:req=>Response.json({created:true},{status:201})}},fetch:()=>new Response("Not Found",{status:404})})"#
        );
    }

    #[test]
    fn bun_intrinsics_emit_expected_fast_paths() {
        let target = BunTarget::default();
        assert_eq!(
            target.emit_hash(BunHashAlgorithm::Wyhash, "s", None),
            "Bun.hash.wyhash(s)"
        );
        assert_eq!(
            target.emit_hash(BunHashAlgorithm::Wyhash, "s", Some("42")),
            "Bun.hash.wyhash(s,42)"
        );
        assert_eq!(
            target.emit_hash(BunHashAlgorithm::Wyhash32, "s", None),
            "Number(Bun.hash.wyhash(s)&0xffffffffn)"
        );
        assert_eq!(
            target.emit_hash(BunHashAlgorithm::Rapidhash, "buf", None),
            "Bun.hash.rapidhash(buf)"
        );
        assert_eq!(
            target.emit_hash(BunHashAlgorithm::Crc32, "buf", None),
            "Bun.hash.crc32(buf)"
        );
        assert_eq!(
            target.emit_hash(BunHashAlgorithm::Adler32, "buf", Some("99")),
            "Bun.hash.adler32(buf)"
        );
        assert_eq!(target.emit_escape_html("raw"), "Bun.escapeHTML(raw)");
        assert_eq!(target.emit_utf8_byte_length("str"), "Buffer.byteLength(str)");
        assert_eq!(
            target.emit_utf8_encode("str", Some("_te")),
            "_te.encode(str)"
        );
        assert_eq!(
            target.emit_utf8_encode("str", None),
            r#"Buffer.from(str,"utf8")"#
        );
        assert_eq!(
            target.emit_url_can_parse_with_base("u", Some(r#""https://a.test""#)),
            r#"URL.canParse(u,"https://a.test")"#
        );
        assert_eq!(
            target.emit_array_collect(&ArrayCollectSpec {
                length_js: "src.length".into(),
                out_var: "_o".into(),
                index_var: "_i".into(),
                elem_js: "src[_i]*2".into(),
            }),
            "const _o=new Array(src.length);for(let _i=0;_i<_o.length;_i++){_o[_i]=src[_i]*2;}"
        );
    }
}
