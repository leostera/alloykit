use alloyc_air::{
    ArrayHoleCheckSpec, BufferKind, BufferReclaimSpec, CryptoHashAlgorithm, JsonResponseSpec,
    LoopDeclKind, ObjectEntriesLoopSpec, PreAwaitDropSpec, StreamTransformSpec, StringDispatchArm,
    StringDispatchTable, UrlParseCheckSpec, UrlPathnameSpec, WebCryptoDigestSpec,
};
use alloyc_codegen_js::TargetCodegen;
use alloyc_target_workerd::{
    JsonUndefinedPolicy, WorkerdCompatibilityDate, WorkerdConfig, WorkerdConstraintKind,
    WorkerdIsolateLimits, WorkerdStreamMode, WorkerdTarget,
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
        arms: (0..10)
            .map(|i| StringDispatchArm {
                key: if i == 9 {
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
