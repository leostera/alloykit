use alloyc_air::{
    ArrayHoleCheck, ArrayHoleCheckSpec, BufferKind, BufferReclaimSpec, CryptoHashAlgorithm,
    JsonResponseSpec, LoopDeclKind, ObjectEntriesLoop, ObjectEntriesLoopSpec, PreAwaitDropSpec,
    StreamTransformSpec, StringDispatchArm, StringDispatchMode, StringDispatchTable, TargetEngine,
    UrlParseCheckSpec, UrlPathnameSpec, WebCryptoDigestSpec, APPLE_WEBKIT_JSC,
};
use alloyc_codegen_js::TargetCodegen;
use alloyc_target_jsc::{
    emit_fixed_shape_object, emit_int32_coercion, emit_int32_guarded_switch, emit_property_clear,
    emit_try_catch_helper, fits_inline_storage, ArrayCollectLength, ArrayCollectSpec,
    Int32GuardedSwitchSpec, JscTarget, JscTuning, ObjectFieldSpec, PropertyClearSpec,
    TryCatchHelperSpec, WebKitCompat, DEFAULT_MAP_DISPATCH_THRESHOLD, JSC_CONTIGUOUS_ARRAY_LIMIT,
    JSC_INLINE_PROPERTY_CAPACITY,
};
use std::path::Path;
use std::process::Command;

const APPLE_JSC_BIN: &str =
    "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";

fn make_arms(count: usize) -> Vec<StringDispatchArm> {
    (0..count)
        .map(|i| StringDispatchArm {
            key: format!("/api/v1/r{i}"),
            body_js: format!("return {i};"),
        })
        .collect()
}

fn run_in_apple_jsc(script: &str) -> Option<String> {
    if !Path::new(APPLE_JSC_BIN).exists() {
        return None;
    }
    let out = Command::new(APPLE_JSC_BIN)
        .arg("-e")
        .arg(script)
        .output()
        .expect("failed to execute macOS JavaScriptCore binary");
    assert!(
        out.status.success(),
        "Apple JSC execution failed:\nstdout: {}\nstderr: {}\nscript:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        script
    );
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_in_bun_jsc(script: &str) -> Option<String> {
    let out = Command::new("bun").arg("-e").arg(script).output().ok()?;
    assert!(
        out.status.success(),
        "Bun JSC execution failed:\nstdout: {}\nstderr: {}\nscript:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        script
    );
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[test]
fn default_jsc_target_matches_apple_webkit_profile() {
    let target = JscTarget::default();
    let profile = target.profile();
    assert_eq!(profile, APPLE_WEBKIT_JSC);
    assert_eq!(profile.triple, "apple-webkit-jsc");
    assert_eq!(profile.engine, TargetEngine::Jsc);
    assert_eq!(profile.string_dispatch_mode, StringDispatchMode::MapIntSwitch);
    assert_eq!(profile.string_dispatch_threshold, DEFAULT_MAP_DISPATCH_THRESHOLD);
    assert_eq!(profile.auto_free_min_bytes, 8192);
    assert!(!profile.omit_transfer_feature_check);
    assert!(!profile.pre_await_drop);
    assert!(!profile.use_fast_json_response);
    assert!(profile.prefer_native_web_fast_paths);
    assert!(!profile.disallow_dynamic_codegen);
    assert_eq!(profile.inline_bytecode_budget, 700);
    assert_eq!(profile.array_hole_check, ArrayHoleCheck::In);
    assert_eq!(profile.object_entries_loop, ObjectEntriesLoop::ForIn);
    assert!(profile.prefer_new_array_collect);
}

#[test]
fn safari_17_4_profile_enables_fast_json_and_ungated_transfer() {
    let target = JscTarget::safari_17_4();
    let profile = target.profile();
    assert_eq!(profile.triple, "apple-webkit-jsc");
    assert!(profile.use_fast_json_response);
    assert!(profile.omit_transfer_feature_check);
    assert!(target.compat.supports_response_json());
    assert!(target.compat.supports_array_buffer_transfer());
    assert!(target.compat.supports_url_can_parse());
}

#[test]
fn custom_tuning_updates_profile_threshold_and_inline_budget() {
    let custom = JscTarget::with_config(
        WebKitCompat::Safari15Plus,
        JscTuning {
            string_switch_min_arms: 4,
            map_dispatch_threshold: 24,
            contiguous_array_limit: 16_384,
            inline_bytecode_budget: 512,
        },
    );
    let profile = custom.profile();
    assert_eq!(profile.string_dispatch_threshold, 24);
    assert_eq!(profile.inline_bytecode_budget, 512);
}

#[test]
fn string_dispatch_empty_emits_only_default() {
    let target = JscTarget::new();
    let table = StringDispatchTable {
        scrutinee_js: "p".to_string(),
        arms: vec![],
        default_js: Some("return 404;".to_string()),
    };
    let split = target.emit_hoisted_string_dispatch(&table, "_t");
    assert_eq!(split.hoisted_decl, None);
    assert_eq!(split.dispatch_stmt, "return 404;");
}

#[test]
fn string_dispatch_small_arms_use_if_chain_and_bind_complex_scrutinee_once() {
    let target = JscTarget::new();
    let table = StringDispatchTable {
        scrutinee_js: "nextKey()".to_string(),
        arms: make_arms(2),
        default_js: Some("return -1;".to_string()),
    };
    let split = target.emit_hoisted_string_dispatch(&table, "_t");
    assert_eq!(split.hoisted_decl, None);
    assert!(split.dispatch_stmt.starts_with("const _t_k=nextKey();if(_t_k==="));
    assert!(!split.dispatch_stmt.contains("new Map"));
    assert!(!split.dispatch_stmt.contains("switch("));
}

#[test]
fn string_dispatch_medium_arms_use_jsc_op_switch_string() {
    let target = JscTarget::new();
    let table = StringDispatchTable {
        scrutinee_js: "path".to_string(),
        arms: make_arms(8),
        default_js: Some("return -1;".to_string()),
    };
    let split = target.emit_hoisted_string_dispatch(&table, "_t");
    assert_eq!(split.hoisted_decl, None);
    assert!(split.dispatch_stmt.starts_with("switch(path){case \"/api/v1/r0\":"));
    assert!(split.dispatch_stmt.contains("default:{return -1;}"));
    assert!(!split.dispatch_stmt.contains("new Map"));
}

#[test]
fn string_dispatch_at_threshold_uses_hoistable_map_and_int32_guard() {
    let target = JscTarget::new();
    let table = StringDispatchTable {
        scrutinee_js: "path".to_string(),
        arms: make_arms(16),
        default_js: Some("return -1;".to_string()),
    };
    let split = target.emit_hoisted_string_dispatch(&table, "_rt");
    let decl = split
        .hoisted_decl
        .as_deref()
        .expect("16+ arms must emit hoistable Map declaration");
    assert!(decl.starts_with("const _rt=new Map([["));
    assert!(split
        .dispatch_stmt
        .starts_with("const _rt_i=_rt.get(path);if(_rt_i!==undefined){switch(_rt_i){case 0:"));
    assert!(split.dispatch_stmt.ends_with("}}else{return -1;}"));

    let inline = target.emit_string_dispatch(&table, "_rt");
    assert_eq!(inline, format!("{decl}{}", split.dispatch_stmt));
}

#[test]
fn string_dispatch_deduplicates_keys_preserving_first_arm() {
    let target = JscTarget::with_config(
        WebKitCompat::Safari15Plus,
        JscTuning {
            string_switch_min_arms: 2,
            map_dispatch_threshold: 2,
            contiguous_array_limit: JSC_CONTIGUOUS_ARRAY_LIMIT,
            inline_bytecode_budget: 700,
        },
    );
    let table = StringDispatchTable {
        scrutinee_js: "k".to_string(),
        arms: vec![
            StringDispatchArm {
                key: "dup".to_string(),
                body_js: "return 1;".to_string(),
            },
            StringDispatchArm {
                key: "other".to_string(),
                body_js: "return 2;".to_string(),
            },
            StringDispatchArm {
                key: "dup".to_string(),
                body_js: "return 99;".to_string(),
            },
        ],
        default_js: Some("return -1;".to_string()),
    };
    let split = target.emit_hoisted_string_dispatch(&table, "_d");
    let decl = split.hoisted_decl.expect("expected Map table");
    assert_eq!(decl, "const _d=new Map([[\"dup\",0],[\"other\",1]]);");
    assert!(!split.dispatch_stmt.contains("return 99;"));
}

#[test]
fn json_response_respects_webkit_compat_modes() {
    let safari15 = JscTarget::new();
    let safari174 = JscTarget::safari_17_4();

    let default_spec = JsonResponseSpec {
        payload_js: "data".to_string(),
        status_js: None,
        headers_js: None,
    };
    assert_eq!(
        safari15.emit_json_response(&default_spec),
        "new Response(JSON.stringify(data),{status:200,headers:{\"content-type\":\"application/json\"}})"
    );
    assert_eq!(safari174.emit_json_response(&default_spec), "Response.json(data)");

    let status_spec = JsonResponseSpec {
        payload_js: "data".to_string(),
        status_js: Some("201".to_string()),
        headers_js: None,
    };
    assert_eq!(
        safari174.emit_json_response(&status_spec),
        "Response.json(data,{status:201})"
    );

    let custom_headers_spec = JsonResponseSpec {
        payload_js: "data".to_string(),
        status_js: Some("202".to_string()),
        headers_js: Some("hdrs".to_string()),
    };
    assert_eq!(
        safari15.emit_json_response(&custom_headers_spec),
        "new Response(JSON.stringify(data),{status:202,headers:hdrs})"
    );
    assert_eq!(
        safari174.emit_json_response(&custom_headers_spec),
        "Response.json(data,{status:202,headers:hdrs})"
    );

    let comma_spec = JsonResponseSpec {
        payload_js: "side(), payload".to_string(),
        status_js: Some("bump(), 201".to_string()),
        headers_js: None,
    };
    assert_eq!(
        safari174.emit_json_response(&comma_spec),
        "Response.json((side(), payload),{status:(bump(), 201)})"
    );
    assert_eq!(
        safari15.emit_json_response(&comma_spec),
        "new Response(JSON.stringify((side(), payload)),{status:(bump(), 201),headers:{\"content-type\":\"application/json\"}})"
    );
}

#[test]
fn unified_target_codegen_trait_methods_work_via_dyn_dispatch() {
    let safari15 = JscTarget::new();
    let safari174 = JscTarget::safari_17_4();
    let dyn15: &dyn TargetCodegen = &safari15;
    let dyn174: &dyn TargetCodegen = &safari174;

    // Buffer reclaim respects JSC's 8192B threshold, TypedArray .buffer, size_var guard, and Safari 15+ typeof check.
    assert_eq!(
        dyn15.emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "small".to_string(),
            kind: BufferKind::TypedArray,
            static_byte_length: Some(4096),
            size_var_js: None,
        }),
        None
    );
    let reclaim_15 = dyn15
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "view".to_string(),
            kind: BufferKind::TypedArray,
            static_byte_length: None,
            size_var_js: Some("__sz".to_string()),
        })
        .expect("dynamic TypedArray should emit reclaim");
    assert_eq!(
        reclaim_15,
        r#"if(typeof __sz==="number"&&view.byteLength>=8192&&!view.buffer.detached&&typeof view.buffer.transfer==="function")view.buffer.transfer(0);"#
    );
    let reclaim_174 = dyn174
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "ab".to_string(),
            kind: BufferKind::ArrayBuffer,
            static_byte_length: Some(16_384),
            size_var_js: None,
        })
        .expect("large static ArrayBuffer should emit reclaim");
    assert_eq!(reclaim_174, "if(!ab.detached)ab.transfer(0);");

    // Pre-await drops are disabled on JSC.
    assert_eq!(
        dyn15.emit_pre_await_drop(&PreAwaitDropSpec {
            bindings_js: vec!["payload".to_string()],
        }),
        None
    );

    // Web APIs: URL.canParse, zero-alloc pathname, Web Crypto, standard TransformStream.
    assert!(dyn15
        .emit_url_can_parse(&UrlParseCheckSpec {
            input_js: "raw".to_string(),
        })
        .contains(r#"typeof URL.canParse==="function""#));
    assert_eq!(
        dyn174.emit_url_can_parse(&UrlParseCheckSpec {
            input_js: "raw".to_string(),
        }),
        "URL.canParse(raw)"
    );
    assert!(dyn15
        .emit_url_pathname(&UrlPathnameSpec {
            url_expr_js: "req.url".to_string(),
        })
        .contains(r#"u.indexOf("://")"#));
    assert_eq!(
        dyn15.emit_web_crypto_digest(&WebCryptoDigestSpec {
            algorithm: CryptoHashAlgorithm::Sha256,
            data_js: "bytes".to_string(),
        }),
        r#"crypto.subtle.digest("SHA-256",bytes)"#
    );
    assert_eq!(dyn15.emit_web_crypto_uuid(), "crypto.randomUUID()");
    assert_eq!(
        dyn15.emit_stream_transform(&StreamTransformSpec {
            fixed_length_js: Some("1024".to_string()),
        }),
        "new TransformStream()"
    );

    // Loop primitives: (i in arr) hole check + for-in Object.entries lowering.
    assert_eq!(
        dyn15.emit_array_hole_check(&ArrayHoleCheckSpec {
            array_js: "arr".to_string(),
            index_js: "i".to_string(),
        }),
        "(i in arr)"
    );
    let entries = dyn15.emit_object_entries_loop(&ObjectEntriesLoopSpec {
        object_js: "obj".to_string(),
        key_var: "k".to_string(),
        value_var: "v".to_string(),
        decl_kind: LoopDeclKind::Const,
        body_js: "sum+=v;".to_string(),
        uid: 0,
    });
    assert!(entries.contains("for(const __ak_ok0 in __ak_oe0)"));
    assert!(entries.contains("if(__ak_oe0==null)Object.entries(__ak_oe0)"));
}

#[test]
fn allocation_and_osr_emitters_produce_jsc_friendly_js() {
    assert!(fits_inline_storage(JSC_INLINE_PROPERTY_CAPACITY));
    assert!(!fits_inline_storage(JSC_INLINE_PROPERTY_CAPACITY + 1));

    let obj = emit_fixed_shape_object(&[
        ObjectFieldSpec {
            key: "id",
            value_js: "1",
        },
        ObjectFieldSpec {
            key: "__proto__",
            value_js: "\"safe\"",
        },
        ObjectFieldSpec {
            key: "content-type",
            value_js: "\"application/json\"",
        },
    ]);
    assert_eq!(
        obj,
        "{id:1,[\"__proto__\"]:\"safe\",\"content-type\":\"application/json\"}"
    );

    let target = JscTarget::new();
    let static_small = target.emit_array_collect(&ArrayCollectSpec {
        array_var: "out",
        index_var: "i",
        length: ArrayCollectLength::Static(32),
        elem_expr_js: "i*2",
    });
    assert_eq!(
        static_small,
        "const out=new Array(32);for(let i=0;i<32;i++)out[i]=i*2;"
    );

    let static_huge = target.emit_array_collect(&ArrayCollectSpec {
        array_var: "out",
        index_var: "i",
        length: ArrayCollectLength::Static(JSC_CONTIGUOUS_ARRAY_LIMIT + 1),
        elem_expr_js: "i",
    });
    assert!(static_huge.starts_with("const out=[];for(let i=0;"));
    assert!(static_huge.contains("out.push(i);"));

    let cleared = emit_property_clear(&PropertyClearSpec {
        object_js: "ctx",
        property: "cache",
    });
    assert_eq!(cleared, "ctx.cache=undefined;");
    assert!(!cleared.contains("delete"));

    assert_eq!(emit_int32_coercion("idx"), "(idx|0)");
    assert_eq!(emit_int32_coercion("a+b"), "((a+b)|0)");

    let helper = emit_try_catch_helper(&TryCatchHelperSpec {
        fn_name: "_tryDecode",
        params_js: "s",
        try_body_js: "return decodeURIComponent(s);",
        catch_body_js: "return s;",
    });
    assert_eq!(
        helper,
        "function _tryDecode(s){try{return decodeURIComponent(s);}catch(_){return s;}}"
    );

    let guarded = emit_int32_guarded_switch(&Int32GuardedSwitchSpec {
        scrutinee_expr_js: "t.get(k)",
        id_var: "_i",
        case_bodies_js: &["return 10;", "return 20;"],
        default_js: Some("return -1;"),
    });
    assert_eq!(
        guarded,
        "const _i=t.get(k);if(_i!==undefined){switch(_i){case 0:{return 10;}break;case 1:{return 20;}break;}}else{return -1;}"
    );
}

#[test]
fn emitted_jsc_patterns_execute_correctly_on_real_apple_jsc() {
    let target = JscTarget::new();

    let two_arm = target.emit_string_dispatch(
        &StringDispatchTable {
            scrutinee_js: "nextKey()".to_string(),
            arms: vec![
                StringDispatchArm {
                    key: "alpha".to_string(),
                    body_js: "return 10;".to_string(),
                },
                StringDispatchArm {
                    key: "beta".to_string(),
                    body_js: "return 20;".to_string(),
                },
            ],
            default_js: Some("return -1;".to_string()),
        },
        "_t2",
    );

    let six_arm = target.emit_string_dispatch(
        &StringDispatchTable {
            scrutinee_js: "k".to_string(),
            arms: make_arms(6),
            default_js: Some("return -1;".to_string()),
        },
        "_t6",
    );

    let mut twenty_arms = make_arms(16);
    twenty_arms.push(StringDispatchArm {
        key: "__proto__".to_string(),
        body_js: "return 100;".to_string(),
    });
    twenty_arms.push(StringDispatchArm {
        key: "constructor".to_string(),
        body_js: "return 101;".to_string(),
    });
    twenty_arms.push(StringDispatchArm {
        key: "0".to_string(),
        body_js: "return 102;".to_string(),
    });
    twenty_arms.push(StringDispatchArm {
        key: "a\"b\nc".to_string(),
        body_js: "return 103;".to_string(),
    });
    let split_20 = target.emit_hoisted_string_dispatch(
        &StringDispatchTable {
            scrutinee_js: "k".to_string(),
            arms: twenty_arms,
            default_js: Some("return -1;".to_string()),
        },
        "_t20",
    );
    let table_20_decl = split_20
        .hoisted_decl
        .expect("20 arms must produce hoisted Map declaration");

    let arr_collect = target.emit_array_collect(&ArrayCollectSpec {
        array_var: "collected",
        index_var: "i",
        length: ArrayCollectLength::Dynamic("n"),
        elem_expr_js: "(i * 3) + 1",
    });
    let hole_check = target.emit_array_hole_check(&ArrayHoleCheckSpec {
        array_js: "sparse".to_string(),
        index_js: "idx".to_string(),
    });
    let entries_loop = target.emit_object_entries_loop(&ObjectEntriesLoopSpec {
        object_js: "makeObj()".to_string(),
        key_var: "k".to_string(),
        value_var: "v".to_string(),
        decl_kind: LoopDeclKind::Const,
        body_js: "sum += k.length + v;".to_string(),
        uid: 0,
    });
    let entries_null_loop = target.emit_object_entries_loop(&ObjectEntriesLoopSpec {
        object_js: "null".to_string(),
        key_var: "k".to_string(),
        value_var: "v".to_string(),
        decl_kind: LoopDeclKind::Const,
        body_js: "sum += 1;".to_string(),
        uid: 1,
    });
    let fixed_obj = emit_fixed_shape_object(&[
        ObjectFieldSpec {
            key: "a",
            value_js: "1",
        },
        ObjectFieldSpec {
            key: "__proto__",
            value_js: "\"own\"",
        },
    ]);
    let clear_prop = emit_property_clear(&PropertyClearSpec {
        object_js: "state",
        property: "cached",
    });
    let reclaim_ab = target
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "ab".to_string(),
            kind: BufferKind::ArrayBuffer,
            static_byte_length: None,
            size_var_js: None,
        })
        .expect("dynamic ArrayBuffer reclaim");
    let url_pathname = target.emit_url_pathname(&UrlPathnameSpec {
        url_expr_js: "rawUrl".to_string(),
    });

    let script = format!(
        r#"
function assertEq(a, b, msg) {{
  if (a !== b) throw new Error(msg + ": expected " + b + ", got " + a);
}}

// 1. Two-arm dispatch evaluates complex scrutinee exactly once.
let calls = 0;
function makeTwo(val) {{
  function nextKey() {{ calls++; return val; }}
  {two_arm}
}}
assertEq(makeTwo("beta"), 20, "two-arm hit");
assertEq(calls, 1, "two-arm single eval");
assertEq(makeTwo("miss"), -1, "two-arm miss");
assertEq(calls, 2, "two-arm miss single eval");

// 2. Medium dispatch (op_switch_string).
function dispatch6(k) {{ {six_arm} }}
assertEq(dispatch6("/api/v1/r0"), 0, "switch6 hit 0");
assertEq(dispatch6("/api/v1/r5"), 5, "switch6 hit 5");
assertEq(dispatch6("/nope"), -1, "switch6 miss");

// 3. Hoisted Map + SpecInt32Only guarded switch (hits, misses, proto keys, numeric keys, escapes).
{table_20_decl}
function dispatch20(k) {{ {dispatch_20} }}
for (let i = 0; i < 10000; i++) {{
  assertEq(dispatch20("/api/v1/r" + (i & 15)), i & 15, "map20 warm hit");
}}
assertEq(dispatch20("__proto__"), 100, "map20 __proto__");
assertEq(dispatch20("constructor"), 101, "map20 constructor");
assertEq(dispatch20("0"), 102, "map20 numeric key");
assertEq(dispatch20("a\"b\nc"), 103, "map20 escaped key");
assertEq(dispatch20("toString"), -1, "map20 non-arm Object.prototype key");
assertEq(dispatch20("/missing"), -1, "map20 post-warmup miss");

// 4. Butterfly array collect + hole check.
function collectN(n) {{ {arr_collect} return collected; }}
const c5 = collectN(5);
assertEq(c5.length, 5, "collect length");
assertEq(c5[0], 1, "collect[0]");
assertEq(c5[4], 13, "collect[4]");

const sparse = new Array(4);
sparse[1] = 42;
function hasSlot(idx) {{ return {hole_check}; }}
assertEq(hasSlot(0), false, "hole 0");
assertEq(hasSlot(1), true, "slot 1");

// 5. Object entries loop ignores inherited properties, evaluates expr once, and throws on null.
let objCalls = 0;
const proto = {{ inherited: 999 }};
function makeObj() {{
  objCalls++;
  const o = Object.create(proto);
  o.x = 10;
  o.yy = 20;
  return o;
}}
let sum = 0;
{entries_loop}
assertEq(objCalls, 1, "entries single eval");
assertEq(sum, (1 + 10) + (2 + 20), "entries sum");

let threwOnNull = false;
try {{
  {entries_null_loop}
}} catch (err) {{
  threwOnNull = err instanceof TypeError;
}}
assertEq(threwOnNull, true, "entries throws TypeError on null");

// 6. Fixed-shape object literal keeps __proto__ as own property and preserves prototype.
const fo = {fixed_obj};
assertEq(Object.getPrototypeOf(fo), Object.prototype, "fixed obj prototype intact");
assertEq(Object.hasOwn(fo, "__proto__"), true, "fixed obj __proto__ own");
assertEq(fo["__proto__"], "own", "fixed obj __proto__ value");

// 7. Structure-preserving property clear.
const state = {{ cached: 123, keep: 456 }};
{clear_prop}
assertEq(state.cached, undefined, "cleared value");
assertEq(Object.hasOwn(state, "cached"), true, "slot retained for Structure");

// 8. ArrayBuffer.prototype.transfer(0) reclamation respects 8192B threshold.
let ab = new ArrayBuffer(4096);
{reclaim_ab}
assertEq(ab.byteLength, 4096, "small buffer retained");
ab = new ArrayBuffer(16384);
{reclaim_ab}
if (typeof ArrayBuffer.prototype.transfer === "function") {{
  assertEq(ab.byteLength, 0, "large buffer detached");
}}

// 9. Zero-allocation URL pathname extraction.
function getPath(rawUrl) {{ return {url_pathname}; }}
assertEq(getPath("https://example.com/api/v1/users?active=1#top"), "/api/v1/users", "pathname query+hash");
assertEq(getPath("https://example.com?q=1"), "/", "pathname root query");

if (typeof print === "function") print("JSC_OK");
else console.log("JSC_OK");
"#,
        dispatch_20 = split_20.dispatch_stmt,
    );

    if let Some(out) = run_in_apple_jsc(&script) {
        assert_eq!(out, "JSC_OK");
    }
    if let Some(out) = run_in_bun_jsc(&script) {
        assert_eq!(out, "JSC_OK");
    }
}

#[test]
fn emitted_web_api_lowering_executes_correctly_on_bun_jsc() {
    let safari15 = JscTarget::new();
    let safari174 = JscTarget::safari_17_4();

    let res15 = safari15.emit_json_response(&JsonResponseSpec {
        payload_js: "{ok:true,n:42}".to_string(),
        status_js: Some("201".to_string()),
        headers_js: None,
    });
    let res174 = safari174.emit_json_response(&JsonResponseSpec {
        payload_js: "{ok:true,n:42}".to_string(),
        status_js: Some("201".to_string()),
        headers_js: None,
    });
    let res174_hdrs = safari174.emit_json_response(&JsonResponseSpec {
        payload_js: "{ok:true}".to_string(),
        status_js: Some("202".to_string()),
        headers_js: Some(r#"{"x-target":"jsc"}"#.to_string()),
    });
    let can_parse_15 = safari15.emit_url_can_parse(&UrlParseCheckSpec {
        input_js: "u".to_string(),
    });
    let can_parse_174 = safari174.emit_url_can_parse(&UrlParseCheckSpec {
        input_js: "u".to_string(),
    });
    let digest_expr = safari15.emit_web_crypto_digest(&WebCryptoDigestSpec {
        algorithm: CryptoHashAlgorithm::Sha256,
        data_js: "new Uint8Array([1,2,3])".to_string(),
    });
    let uuid_expr = safari15.emit_web_crypto_uuid();
    let stream_expr = safari15.emit_stream_transform(&StreamTransformSpec {
        fixed_length_js: None,
    });

    let script = format!(
        r#"
function assertEq(a, b, msg) {{
  if (a !== b) throw new Error(msg + ": expected " + b + ", got " + a);
}}
const r15 = {res15};
const r174 = {res174};
const r174h = {res174_hdrs};
assertEq(r15.status, 201, "r15 status");
assertEq(r174.status, 201, "r174 status");
assertEq(r174h.status, 202, "r174h status");
assertEq(r15.headers.get("content-type").startsWith("application/json"), true, "r15 ct");
assertEq(r174.headers.get("content-type").startsWith("application/json"), true, "r174 ct");
assertEq(r174h.headers.get("x-target"), "jsc", "r174h custom header");
const b15 = await r15.json();
const b174 = await r174.json();
assertEq(b15.ok, true, "b15 ok");
assertEq(b15.n, 42, "b15 n");
assertEq(b174.ok, true, "b174 ok");
assertEq(b174.n, 42, "b174 n");

function check15(u) {{ return {can_parse_15}; }}
function check174(u) {{ return {can_parse_174}; }}
assertEq(check15("https://example.com/a"), true, "url15 valid");
assertEq(check15("://bad"), false, "url15 invalid");
assertEq(check174("https://example.com/a"), true, "url174 valid");
assertEq(check174("://bad"), false, "url174 invalid");

const digest = await {digest_expr};
assertEq(digest.byteLength, 32, "sha256 digest bytes");
const uuid = {uuid_expr};
assertEq(uuid.length, 36, "uuid v4 length");
const ts = {stream_expr};
assertEq(typeof ts.readable.getReader, "function", "TransformStream readable");
console.log("WEB_JSC_OK");
"#
    );

    if let Some(out) = run_in_bun_jsc(&script) {
        assert_eq!(out, "WEB_JSC_OK");
    }
}

#[test]
fn non_returning_arms_and_no_default_execute_correctly_on_apple_jsc() {
    let target = JscTarget::new();

    let arms_small: Vec<StringDispatchArm> = (0..2)
        .map(|i| StringDispatchArm {
            key: format!("k{i}"),
            body_js: format!("out = {};", i + 10),
        })
        .collect();
    let arms_med: Vec<StringDispatchArm> = (0..5)
        .map(|i| StringDispatchArm {
            key: format!("k{i}"),
            body_js: format!("out = {};", i + 20),
        })
        .collect();
    let arms_large: Vec<StringDispatchArm> = (0..18)
        .map(|i| StringDispatchArm {
            key: format!("k{i}"),
            body_js: format!("out = {};", i + 100),
        })
        .collect();

    let d_small = target.emit_string_dispatch(
        &StringDispatchTable {
            scrutinee_js: "k".to_string(),
            arms: arms_small,
            default_js: Some("out = -1;".to_string()),
        },
        "_ns",
    );
    let d_med = target.emit_string_dispatch(
        &StringDispatchTable {
            scrutinee_js: "k".to_string(),
            arms: arms_med,
            default_js: None,
        },
        "_nm",
    );
    let split_large = target.emit_hoisted_string_dispatch(
        &StringDispatchTable {
            scrutinee_js: "k".to_string(),
            arms: arms_large,
            default_js: Some("out = -9;".to_string()),
        },
        "_nl",
    );
    let large_decl = split_large
        .hoisted_decl
        .expect("18 arms must emit hoistable Map");

    let custom_small_limit = JscTarget::with_config(
        WebKitCompat::Safari15Plus,
        JscTuning {
            string_switch_min_arms: 3,
            map_dispatch_threshold: 16,
            contiguous_array_limit: 4,
            inline_bytecode_budget: 700,
        },
    );
    let dyn_collect = custom_small_limit.emit_array_collect(&ArrayCollectSpec {
        array_var: "arr",
        index_var: "i",
        length: ArrayCollectLength::Dynamic("n"),
        elem_expr_js: "i + 1",
    });

    let script = format!(
        r#"
function assertEq(a, b, msg) {{
  if (a !== b) throw new Error(msg + ": expected " + b + ", got " + a);
}}

function runSmall(k) {{ let out = 0; {d_small} return out; }}
assertEq(runSmall("k0"), 10, "small hit k0");
assertEq(runSmall("k1"), 11, "small hit k1");
assertEq(runSmall("miss"), -1, "small miss");

function runMed(k) {{ let out = 77; {d_med} return out; }}
assertEq(runMed("k3"), 23, "med hit k3");
assertEq(runMed("miss"), 77, "med miss keeps untouched out");

{large_decl}
function runLarge(k) {{ let out = 0; {large_stmt} return out; }}
assertEq(runLarge("k0"), 100, "large hit k0 (does not run else)");
assertEq(runLarge("k17"), 117, "large hit k17");
assertEq(runLarge("miss"), -9, "large miss runs else");

function runDynCollect(n) {{ {dyn_collect} return arr; }}
const below = runDynCollect(3);
const above = runDynCollect(6);
assertEq(below.length, 3, "dyn below len");
assertEq(below[2], 3, "dyn below last");
assertEq(above.length, 6, "dyn above len");
assertEq(above[5], 6, "dyn above last");

if (typeof print === "function") print("EDGE_OK");
else console.log("EDGE_OK");
"#,
        large_stmt = split_large.dispatch_stmt,
    );

    if let Some(out) = run_in_apple_jsc(&script) {
        assert_eq!(out, "EDGE_OK");
    }
    if let Some(out) = run_in_bun_jsc(&script) {
        assert_eq!(out, "EDGE_OK");
    }
}
