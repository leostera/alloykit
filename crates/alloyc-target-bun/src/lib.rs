//! Oven Bun (`oven-bun-jsc`) target profile and JS lowering backend for `alloyc`.
//!
//! Implements `alloyc_codegen_js::TargetCodegen` with JSC + Bun native API tuning:
//! - Native Zig `Response.json(...)` fast-path (1.26x–1.89x faster than `new Response(JSON.stringify(...))`).
//! - JSC string dispatch: native `switch (str)` below threshold (single scrutinee evaluation,
//!   JSC `op_switch_string` jump table) and hoisted/inline `Map` + dense int `switch` at/above
//!   threshold with first-match key deduplication.
//! - Native `Bun.serve({ routes, fetch })` static & method-map HTTP lowering.
//! - Native `Bun.hash.*`, `Bun.escapeHTML`, `Buffer.byteLength`, `Buffer.from` / `TextEncoder`,
//!   `URL.canParse`, guard-free `ArrayBuffer.prototype.transfer(0)`, JSC `new Array(n)` collect,
//!   and JSC `in` sparse-array hole checks.

pub mod dispatch;
mod expr;
pub mod intrinsics;
pub mod response;
pub mod serve;

pub use dispatch::{
    emit_bun_hoisted_string_dispatch, emit_bun_string_dispatch, HoistedStringDispatch,
};
pub use intrinsics::{ArrayCollectSpec, ArrayHoleCheckSpec, BunHashAlgorithm};
pub use response::emit_bun_json_response;
pub use serve::{BunMethodRoute, BunRouteEntry, BunRouteTarget, BunServeSpec};

use alloyc_air::{JsonResponseSpec, StringDispatchTable, TargetProfile, OVEN_BUN_JSC};
use alloyc_codegen_js::TargetCodegen;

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

    /// Lower a `StringDispatchTable` into a hoisted module-scope `Map` declaration (when at or
    /// above threshold) and a hot-path dispatch statement.
    pub fn emit_hoisted_string_dispatch(
        &self,
        table: &StringDispatchTable,
        table_var: &str,
    ) -> HoistedStringDispatch {
        emit_bun_hoisted_string_dispatch(table, table_var, self.dispatch_threshold)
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

    fn emit_string_dispatch(&self, table: &StringDispatchTable, table_var: &str) -> String {
        emit_bun_string_dispatch(table, table_var, self.dispatch_threshold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_air::{StringDispatchArm, StringDispatchMode, TargetEngine};

    fn make_arms(n: usize) -> Vec<StringDispatchArm> {
        (0..n)
            .map(|i| StringDispatchArm {
                key: format!("/r/{i}"),
                body_js: format!("return {i};"),
            })
            .collect()
    }

    #[test]
    fn profile_matches_oven_bun_jsc() {
        let target = BunTarget::default();
        let profile = target.profile();
        assert_eq!(profile, OVEN_BUN_JSC);
        assert_eq!(profile.triple, "oven-bun-jsc");
        assert_eq!(profile.engine, TargetEngine::Jsc);
        assert_eq!(profile.string_dispatch_mode, StringDispatchMode::MapIntSwitch);
        assert_eq!(profile.string_dispatch_threshold, 16);
    }

    #[test]
    fn json_response_uses_native_bun_fast_path() {
        let target = BunTarget::default();
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: None,
                headers_js: None,
            }),
            "Response.json(data)"
        );
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
                payload_js: "data".into(),
                status_js: Some("200".into()),
                headers_js: None,
            }),
            "Response.json(data)"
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
                status_js: Some("200".into()),
                headers_js: Some("hdrs".into()),
            }),
            "Response.json(data,{headers:hdrs})"
        );
        assert_eq!(
            target.emit_json_response(&JsonResponseSpec {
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
    fn string_dispatch_empty_single_small_and_large() {
        let target = BunTarget::default();

        let empty = StringDispatchTable {
            scrutinee_js: "p".into(),
            arms: vec![],
            default_js: Some("return -1;".into()),
        };
        assert_eq!(target.emit_string_dispatch(&empty, "_t"), "return -1;");

        let one = StringDispatchTable {
            scrutinee_js: "p".into(),
            arms: make_arms(1),
            default_js: Some("return -1;".into()),
        };
        assert_eq!(
            target.emit_string_dispatch(&one, "_t"),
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
        let small_js = target.emit_string_dispatch(&small, "_t");
        assert!(small_js.starts_with(r#"switch(getPath()){case "/r/0":{return 0;}break;"#));
        assert!(small_js.contains(r#"case "/users/{}/profile":{return 99;}break;"#));
        assert!(small_js.ends_with("default:{return -1;}}"));
        assert!(!small_js.contains("new Map"));

        let large = StringDispatchTable {
            scrutinee_js: "p".into(),
            arms: make_arms(16),
            default_js: Some("return -1;".into()),
        };
        let hoisted = target.emit_hoisted_string_dispatch(&large, "_tbl");
        let init = hoisted.table_init_js.as_deref().unwrap_or("");
        assert!(init.starts_with(r#"const _tbl=new Map([["/r/0",0],"#));
        assert!(init.ends_with(r#"["/r/15",15]]);"#));
        assert!(hoisted.dispatch_js.starts_with("switch(_tbl.get(p)){case 0:{return 0;}break;"));
        assert!(hoisted.dispatch_js.ends_with("default:{return -1;}}"));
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
        assert_eq!(target.emit_url_can_parse("u", None), "URL.canParse(u)");
        assert_eq!(
            target.emit_url_can_parse("u", Some(r#""https://a.test""#)),
            r#"URL.canParse(u,"https://a.test")"#
        );
        assert_eq!(target.emit_array_buffer_reclaim("ab", Some(4096)), None);
        assert_eq!(
            target.emit_array_buffer_reclaim("ab", Some(8192)),
            Some("ab.transfer(0)".into())
        );
        assert_eq!(
            target.emit_array_buffer_reclaim("a ?? b", None),
            Some("(a ?? b).transfer(0)".into())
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
        assert_eq!(
            target.emit_array_hole_check(&ArrayHoleCheckSpec {
                array_js: "arr".into(),
                index_js: "i".into(),
            }),
            "(i in arr)"
        );
    }
}
