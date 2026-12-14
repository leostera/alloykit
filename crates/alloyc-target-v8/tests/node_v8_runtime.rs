use alloyc_air::{
    ArrayHoleCheckSpec, BufferKind, BufferReclaimSpec, CryptoHashAlgorithm, JsonResponseSpec,
    LoopDeclKind, ObjectEntriesLoopSpec, PreAwaitDropSpec, StreamTransformSpec, StringDispatchArm,
    StringDispatchTable, UrlParseCheckSpec, UrlPathnameSpec, WebCryptoDigestSpec,
};
use alloyc_codegen_js::TargetCodegen;
use alloyc_target_v8::{
    ArrayCollectSpec, AutoFreeBufferSpec, ClassFieldSpec, ClearPropertySpec, MonomorphicClassSpec,
    MonomorphicObjectSpec, ObjectFieldSpec, V8Target,
};
use std::process::Command;

fn run_node_v8(script: &str, allow_natives: bool) -> String {
    let mut cmd = Command::new("node");
    if allow_natives {
        cmd.arg("--allow-natives-syntax");
    }
    let output = cmd
        .arg("-e")
        .arg(script)
        .output()
        .expect("node binary must be available for V8 runtime verification");
    assert!(
        output.status.success(),
        "node exited with {:?}\nstdout:\n{}\nstderr:\n{}\nscript:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        script,
    );
    String::from_utf8(output.stdout)
        .expect("node stdout must be valid UTF-8")
        .trim()
        .to_string()
}

#[test]
fn v8_runtime_monomorphic_objects_share_hidden_class_and_fast_properties() {
    let target = V8Target::node();
    let full = target.emit_monomorphic_object(&MonomorphicObjectSpec {
        fields: vec![
            ObjectFieldSpec::value("id", "1"),
            ObjectFieldSpec::value("name", "\"alice\""),
            ObjectFieldSpec::value("tag", "\"admin\""),
        ],
    });
    let sparse = target.emit_monomorphic_object(&MonomorphicObjectSpec {
        fields: vec![
            ObjectFieldSpec::value("id", "2"),
            ObjectFieldSpec::value("name", "\"bob\""),
            ObjectFieldSpec::undefined("tag"),
        ],
    });
    let clear = target.emit_clear_property(&ClearPropertySpec {
        target_expr: "a".to_string(),
        key: "tag".to_string(),
    });

    let script = format!(
        "const a={full};const b={sparse};\
         const beforeSame=%HaveSameMap(a,b);\
         const beforeFast=%HasFastProperties(a)&&%HasFastProperties(b);\
         {clear}\
         const afterSame=%HaveSameMap(a,b);\
         const afterFast=%HasFastProperties(a);\
         console.log(JSON.stringify({{beforeSame,beforeFast,afterSame,afterFast,aTag:a.tag===undefined}}));"
    );

    let out = run_node_v8(&script, true);
    assert_eq!(
        out,
        "{\"beforeSame\":true,\"beforeFast\":true,\"afterSame\":true,\"afterFast\":true,\"aTag\":true}"
    );
}

#[test]
fn v8_runtime_monomorphic_class_keeps_single_map_across_instances() {
    let target = V8Target::node();
    let cls = target.emit_monomorphic_class(&MonomorphicClassSpec {
        class_name: "RouteFrame".to_string(),
        params: vec!["path".to_string(), "code".to_string()],
        fields: vec![
            ClassFieldSpec {
                name: "path".to_string(),
                init_js: "path".to_string(),
            },
            ClassFieldSpec {
                name: "code".to_string(),
                init_js: "code??200".to_string(),
            },
            ClassFieldSpec {
                name: "meta".to_string(),
                init_js: "undefined".to_string(),
            },
        ],
        methods_js: vec!["label(){return this.path+':'+this.code;}".to_string()],
    });

    let script = format!(
        "{cls}\
         const x=new RouteFrame('/a',200);\
         const y=new RouteFrame('/b',undefined);\
         console.log(JSON.stringify({{sameMap:%HaveSameMap(x,y),fast:%HasFastProperties(x)&&%HasFastProperties(y),lx:x.label(),ly:y.label()}}));"
    );

    let out = run_node_v8(&script, true);
    assert_eq!(
        out,
        "{\"sameMap\":true,\"fast\":true,\"lx\":\"/a:200\",\"ly\":\"/b:200\"}"
    );
}

#[test]
fn v8_runtime_packed_array_collect_avoids_holey_elements() {
    let target = V8Target::node();
    let collect = target.emit_array_collect(&ArrayCollectSpec {
        result_var: "doubled".to_string(),
        item_var: "x".to_string(),
        source_js: "[1,2,3,4,5]".to_string(),
        item_expr_js: "x*2".to_string(),
    });

    let script = format!(
        "{collect}\
         console.log(JSON.stringify({{smi:%HasSmiElements(doubled),holey:%HasHoleyElements(doubled),vals:doubled}}));"
    );

    let out = run_node_v8(&script, true);
    assert_eq!(out, "{\"smi\":true,\"holey\":false,\"vals\":[2,4,6,8,10]}");
}

#[test]
fn v8_runtime_string_dispatch_semantics_and_proto_pollution_safety() {
    let target = V8Target::node();
    let codegen: &dyn TargetCodegen = &target;

    let small = StringDispatchTable {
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
            StringDispatchArm {
                key: "gamma".to_string(),
                body_js: "return 30;".to_string(),
            },
        ],
        default_js: Some("return -1;".to_string()),
    };
    let small_stmt = codegen.emit_string_dispatch(&small, "_sm");

    let large = StringDispatchTable {
        scrutinee_js: "k".to_string(),
        arms: vec![
            StringDispatchArm {
                key: "__proto__".to_string(),
                body_js: "return 'proto-arm';".to_string(),
            },
            StringDispatchArm {
                key: "__proto__".to_string(),
                body_js: "return 'shadowed-dup';".to_string(),
            },
            StringDispatchArm {
                key: "toString".to_string(),
                body_js: "return 'to-string-arm';".to_string(),
            },
            StringDispatchArm {
                key: "k2".to_string(),
                body_js: "return 'k2';".to_string(),
            },
            StringDispatchArm {
                key: "k3".to_string(),
                body_js: "return 'k3';".to_string(),
            },
            StringDispatchArm {
                key: "k4".to_string(),
                body_js: "return 'k4';".to_string(),
            },
            StringDispatchArm {
                key: "k5".to_string(),
                body_js: "return 'k5';".to_string(),
            },
            StringDispatchArm {
                key: "k6".to_string(),
                body_js: "return 'k6';".to_string(),
            },
            StringDispatchArm {
                key: "k7".to_string(),
                body_js: "return 'k7';".to_string(),
            },
            StringDispatchArm {
                key: "k8".to_string(),
                body_js: "return 'k8';".to_string(),
            },
            StringDispatchArm {
                key: "k9".to_string(),
                body_js: "return 'k9';".to_string(),
            },
            StringDispatchArm {
                key: "k10".to_string(),
                body_js: "return 'k10';".to_string(),
            },
            StringDispatchArm {
                key: "k11".to_string(),
                body_js: "return 'k11';".to_string(),
            },
            StringDispatchArm {
                key: "k12".to_string(),
                body_js: "return 'k12';".to_string(),
            },
            StringDispatchArm {
                key: "k13".to_string(),
                body_js: "return 'k13';".to_string(),
            },
            StringDispatchArm {
                key: "k14".to_string(),
                body_js: "return 'k14';".to_string(),
            },
            StringDispatchArm {
                key: "k15".to_string(),
                body_js: "return 'k15';".to_string(),
            },
        ],
        default_js: Some("return 'miss';".to_string()),
    };
    let hoisted = codegen.emit_hoisted_string_dispatch(&large, "_tbl");
    let decl = hoisted.hoisted_decl.expect("table must be hoisted");

    let script = format!(
        "let calls=0;let cur='gamma';function nextKey(){{calls++;return cur;}}\
         function runSmall(){{{small_stmt}}}\
         const rSmall=runSmall();\
         {decl}\
         function runLarge(k){{{large_stmt}}}\
         console.log(JSON.stringify({{\
           rSmall,calls,\
           proto:runLarge('__proto__'),\
           toStr:runLarge('toString'),\
           ctor:runLarge('constructor'),\
           k7:runLarge('k7'),\
           miss:runLarge('other'),\
           isMap:_tbl instanceof Map\
         }}));",
        large_stmt = hoisted.dispatch_stmt
    );

    let out = run_node_v8(&script, false);
    assert_eq!(
        out,
        "{\"rSmall\":30,\"calls\":1,\"proto\":\"proto-arm\",\"toStr\":\"to-string-arm\",\"ctor\":\"miss\",\"k7\":\"k7\",\"miss\":\"miss\",\"isMap\":true}"
    );
}

#[test]
fn v8_runtime_buffer_reclaim_detaches_owned_and_protects_borrowed() {
    let node = V8Target::node();
    let chrome = V8Target::chromium();

    let small_region = node.emit_auto_free_buffer(&AutoFreeBufferSpec {
        buffer_expr: "bSmall".to_string(),
        known_byte_length: Some(1024),
        region_body_js: "new Uint8Array(bSmall)[0]=7;".to_string(),
    });
    let large_ok = node.emit_auto_free_buffer(&AutoFreeBufferSpec {
        buffer_expr: "bLarge".to_string(),
        known_byte_length: Some(4096),
        region_body_js: "new Uint8Array(bLarge)[0]=9;".to_string(),
    });
    let large_throw = node.emit_auto_free_buffer(&AutoFreeBufferSpec {
        buffer_expr: "bThrow".to_string(),
        known_byte_length: Some(8192),
        region_body_js: "throw new Error('boom');".to_string(),
    });
    let dyn_chrome = chrome.emit_auto_free_buffer(&AutoFreeBufferSpec {
        buffer_expr: "bDyn".to_string(),
        known_byte_length: None,
        region_body_js: "new Uint8Array(bDyn)[0]=3;".to_string(),
    });
    let typed_guard = node
        .emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: "view".to_string(),
            kind: BufferKind::TypedArray,
            static_byte_length: None,
            size_var_js: Some("arg".to_string()),
        })
        .expect("dynamic typed array reclaim");

    let script = format!(
        "const bSmall=new ArrayBuffer(1024);{small_region}\
         const bLarge=new ArrayBuffer(4096);{large_ok}\
         const bThrow=new ArrayBuffer(8192);let threw=false;try{{{large_throw}}}catch(_){{threw=true;}}\
         function runDyn(sz){{const bDyn=new ArrayBuffer(sz);{dyn_chrome}return bDyn.detached;}}\
         function runTyped(arg){{const view=new Uint8Array(arg);{typed_guard}return view.buffer.detached;}}\
         const callerAb=new ArrayBuffer(8192);\
         const borrowedDetached=runTyped(callerAb);\
         const ownedDetached=runTyped(8192);\
         console.log(JSON.stringify({{\
           smallDetached:bSmall.detached,\
           largeDetached:bLarge.detached,\
           throwDetached:bThrow.detached,\
           threw,\
           dyn2k:runDyn(2048),\
           dyn8k:runDyn(8192),\
           borrowedDetached,\
           ownedDetached\
         }}));"
    );

    let out = run_node_v8(&script, false);
    assert_eq!(
        out,
        "{\"smallDetached\":false,\"largeDetached\":true,\"throwDetached\":true,\"threw\":true,\"dyn2k\":false,\"dyn8k\":true,\"borrowedDetached\":false,\"ownedDetached\":true}"
    );
}

#[test]
fn v8_runtime_pre_await_drop_clears_dead_locals_before_suspension() {
    let target = V8Target::node();
    let drop_stmt = target
        .emit_pre_await_drop(&PreAwaitDropSpec {
            bindings_js: vec!["raw".to_string()],
        })
        .expect("pre_await_drop must emit on V8");

    let script = format!(
        "(async()=>{{let raw='x'.repeat(1024);const len=raw.length;let sawUndefined=false;\
         async function checkDuringAwait(){{sawUndefined=(raw===undefined);return len;}}\
         {drop_stmt}const out=await checkDuringAwait();\
         console.log(JSON.stringify({{sawUndefined,out}}));}})();"
    );

    let out = run_node_v8(&script, false);
    assert_eq!(out, "{\"sawUndefined\":true,\"out\":1024}");
}

#[test]
fn v8_runtime_url_crypto_streams_hole_check_and_object_entries() {
    let target = V8Target::node();
    let codegen: &dyn TargetCodegen = &target;

    let can_ok = codegen.emit_url_can_parse(&UrlParseCheckSpec {
        input_js: "'https://example.com/a'".to_string(),
    });
    let can_bad = codegen.emit_url_can_parse(&UrlParseCheckSpec {
        input_js: "'not a url'".to_string(),
    });
    let path_q = codegen.emit_url_pathname(&UrlPathnameSpec {
        url_expr_js: "'https://example.com/v1/items?x=1#top'".to_string(),
    });
    let path_root = codegen.emit_url_pathname(&UrlPathnameSpec {
        url_expr_js: "'https://example.com?x=1'".to_string(),
    });
    let digest = codegen.emit_web_crypto_digest(&WebCryptoDigestSpec {
        algorithm: CryptoHashAlgorithm::Sha256,
        data_js: "new TextEncoder().encode('alloykit')".to_string(),
    });
    let uuid = codegen.emit_web_crypto_uuid();
    let transform = codegen.emit_stream_transform(&StreamTransformSpec {
        fixed_length_js: None,
    });
    let hole_present = codegen.emit_array_hole_check(&ArrayHoleCheckSpec {
        array_js: "sparse".to_string(),
        index_js: "0".to_string(),
    });
    let hole_missing = codegen.emit_array_hole_check(&ArrayHoleCheckSpec {
        array_js: "sparse".to_string(),
        index_js: "1".to_string(),
    });
    let hole_undef = codegen.emit_array_hole_check(&ArrayHoleCheckSpec {
        array_js: "sparse".to_string(),
        index_js: "2".to_string(),
    });
    let entries_loop = codegen.emit_object_entries_loop(&ObjectEntriesLoopSpec {
        object_js: "child".to_string(),
        key_var: "k".to_string(),
        value_var: "v".to_string(),
        decl_kind: LoopDeclKind::Const,
        body_js: "pairs.push(k+':'+v);".to_string(),
        uid: 1,
    });

    let script = format!(
        "(async()=>{{\
          const sparse=[1,,undefined];\
          const proto={{inherited:99}};\
          const child=Object.assign(Object.create(proto),{{a:1,b:2}});\
          const pairs=[];{entries_loop}\
          const hashBuf=await {digest};\
          const ts={transform};\
          const w=ts.writable.getWriter();const r=ts.readable.getReader();\
          const wp=w.write('ping');const chunk=await r.read();await wp;await w.close();\
          console.log(JSON.stringify({{\
            canOk:{can_ok},\
            canBad:{can_bad},\
            pathQ:{path_q},\
            pathRoot:{path_root},\
            hashBytes:hashBuf.byteLength,\
            uuidLen:({uuid}).length,\
            streamChunk:chunk.value,\
            holes:[{hole_present},{hole_missing},{hole_undef}],\
            pairs\
          }}));\
        }})();"
    );

    let out = run_node_v8(&script, false);
    assert_eq!(
        out,
        "{\"canOk\":true,\"canBad\":false,\"pathQ\":\"/v1/items\",\"pathRoot\":\"/\",\"hashBytes\":32,\"uuidLen\":36,\"streamChunk\":\"ping\",\"holes\":[true,false,true],\"pairs\":[\"a:1\",\"b:2\"]}"
    );
}

#[test]
fn v8_runtime_node_and_chromium_json_response_and_buffer_parity() {
    let node = V8Target::node();
    let chrome = V8Target::chromium();

    let resp_spec = JsonResponseSpec {
        payload_js: "payload".to_string(),
        status_js: Some("201".to_string()),
        headers_js: None,
    };
    let node_resp = node.emit_json_response(&resp_spec);
    let hoisted_node = node.emit_json_response_with_shared_headers(&resp_spec, "_NH");
    let hoisted_chrome = chrome.emit_json_response_with_shared_headers(&resp_spec, "_CH");

    let node_enc = node.emit_utf8_encode("sample");
    let chrome_enc = chrome.emit_utf8_encode("sample");
    let node_len = node.emit_utf8_byte_length("sample");
    let chrome_len = chrome.emit_utf8_byte_length("sample");
    let node_cat = node.emit_bytes_concat(&["nEnc", "nEnc"]);
    let chrome_cat = chrome.emit_bytes_concat(&["cEnc", "cEnc"]);
    let node_jbuf = node.emit_json_buffer("payload");
    let chrome_jbuf = chrome.emit_json_buffer("payload");

    let script = format!(
        "(async()=>{{\
          const payload={{ok:true,msg:'café 日本語 ⚡🚀'}};\
          const sample='café 日本語 ⚡🚀';\
          {nh_decl}{ch_decl}\
          const r1={node_resp};\
          const r2={nh_expr};\
          const r3={ch_expr};\
          const nEnc={node_enc};const cEnc={chrome_enc};\
          const nCat={node_cat};const cCat={chrome_cat};\
          const nJb={node_jbuf};const cJb={chrome_jbuf};\
          const eq=(a,b)=>a.length===b.length&&a.every((v,i)=>v===b[i]);\
          const [t1,t2,t3]=await Promise.all([r1.text(),r2.text(),r3.text()]);\
          console.log(JSON.stringify({{\
            st:[r1.status,r2.status,r3.status],\
            ct:[r1.headers.get('content-type'),r2.headers.get('content-type'),r3.headers.get('content-type')],\
            bodyEq:t1===t2&&t2===t3,\
            lenEq:({node_len})===({chrome_len}),\
            encEq:eq(nEnc,cEnc),\
            catEq:eq(nCat,cCat),\
            jbufEq:eq(nJb,cJb)\
          }}));\
        }})();",
        nh_decl = hoisted_node.header_decl.expect("node header decl"),
        ch_decl = hoisted_chrome.header_decl.expect("chromium header decl"),
        nh_expr = hoisted_node.response_expr,
        ch_expr = hoisted_chrome.response_expr,
    );

    let out = run_node_v8(&script, false);
    assert_eq!(
        out,
        "{\"st\":[201,201,201],\"ct\":[\"application/json\",\"application/json\",\"application/json\"],\"bodyEq\":true,\"lenEq\":true,\"encEq\":true,\"catEq\":true,\"jbufEq\":true}"
    );
}
