use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind};
use alloyc_adapter_trpc::TrpcAdapter;
use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY, OVEN_BUN_JSC};
use alloyc_mir::apply_text_edits;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn compile_with_trpc(source: &str, minify: bool) -> alloyc_opt::CompileResult {
    let trpc = TrpcAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&trpc];
    compile_bundle(
        source,
        &adapters,
        &CompileOptions {
            file_path: "bundle.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed")
}

fn transform_only(
    source: &str,
    target: &alloyc_air::TargetProfile,
) -> (String, alloyc_adapter::AdapterResult) {
    let adapter = TrpcAdapter;
    let alloc0 = Allocator::default();
    let parsed0 = Parser::new(&alloc0, source, SourceType::mjs()).parse();
    let ctx0 = AdapterContext {
        source,
        program: &parsed0.program,
        provenance: None,
        target,
    };
    let norm = adapter.pre_normalize(&ctx0);
    let normalized = if norm.is_empty() {
        source.to_string()
    } else {
        apply_text_edits(source, &norm)
    };
    let alloc1 = Allocator::default();
    let parsed1 = Parser::new(&alloc1, &normalized, SourceType::mjs()).parse();
    let ctx1 = AdapterContext {
        source: &normalized,
        program: &parsed1.program,
        provenance: None,
        target,
    };
    let res = adapter.transform(&ctx1);
    let out = apply_text_edits(&normalized, &res.edits);
    (out, res)
}

#[test]
fn hoists_module_init_factories_once_with_zero_tdz_for_eager_caller() {
    let src = r#"
import { initTRPC } from "@trpc/server";

let mwCalls = 0;
function makeMw() {
  mwCalls++;
  return ({ next }) => next();
}
function makeResolver() {
  return () => mwCalls;
}

const t = initTRPC.create({ isDev: false });
const mw = t.middleware(makeMw());
const appRouter = t.router({
  count: t.procedure.use(mw).query(makeResolver()),
});

export const createCaller = t.createCallerFactory(appRouter);
export const eager = createCaller({}).count();
"#;
    let (out, res) = transform_only(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("@trpc/server"));
    // Hoisted factories are declared as module-init consts BEFORE createCaller
    let mw_pos = out.find("makeMw()").expect("hoisted makeMw()");
    let res_pos = out.find("makeResolver()").expect("hoisted makeResolver()");
    let caller_pos = out.find("export const createCaller").expect("createCaller");
    assert!(mw_pos < caller_pos);
    assert!(res_pos < caller_pos);
    // Stage cache uses `var` at prelude so eager top-level call never hits TDZ
    assert!(out.contains("var __ak_trpc_st0;"));

    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &out, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty(), "{:?}\n{out}", parsed.diagnostics);
}

#[test]
fn respects_prefix_hygiene_and_trpc_error_shadowing() {
    let src = r#"
import { initTRPC, TRPCError } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";

const __ak_trpc_path = "user-path";
const __ak_trpc_ctx = "user-ctx";

function helperThrow() {
  throw new TRPCError({ code: "CONFLICT", message: "boom" });
}

const t = initTRPC.create({ isDev: false });
const appRouter = t.router({
  shadow: t.procedure.query(() => {
    const fn = (TRPCError) => TRPCError;
    return fn(__ak_trpc_path + ":" + __ak_trpc_ctx);
  }),
  boom: t.procedure.query(() => helperThrow()),
});

export default {
  fetch(req) {
    return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter });
  },
};
"#;
    let (out, res) = transform_only(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("@trpc/server"));
    // Collision-free prefix shifted away from `__ak_trpc`
    assert!(out.contains("__ak_trpc_0_handleFetch"));
    // Shadowed parameter `(TRPCError) => TRPCError` is preserved intact
    assert!(out.contains("(TRPCError) => TRPCError"));
    // Unshadowed helper `new TRPCError(...)` is rewritten to inline runtime error class
    assert!(out.contains("new __ak_trpc_0_Err("));
}

#[test]
fn supports_escaped_router_without_factories_and_falls_back_with_factories() {
    let pure_escaped = r#"
import { initTRPC, TRPCError } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";

const t = initTRPC.create({ isDev: false });
export const appRouter = t.router({
  ping: t.procedure.query(() => "pong"),
  err: t.procedure.query(() => { throw new TRPCError({ code: "BAD_REQUEST" }); }),
});

export default {
  fetch(req) {
    return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter });
  },
};
"#;
    let (out, res) = transform_only(pure_escaped, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(res.compiled_sites, 1);
    // Exported router escapes -> cannot strip @trpc/server or rewrite native TRPCError
    assert!(res.erased_packages.is_empty());
    assert!(out.contains("import { initTRPC, TRPCError } from \"@trpc/server\";"));
    assert!(out.contains("new TRPCError({ code: \"BAD_REQUEST\" })"));
    assert!(out.contains("__ak_trpc_handleFetch"));

    let factory_escaped = r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";

function makeHandler() { return () => "ok"; }
const t = initTRPC.create({ isDev: false });
export const appRouter = t.router({
  ping: t.procedure.query(makeHandler()),
});

export default {
  fetch(req) {
    return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter });
  },
};
"#;
    let (_out2, res2) = transform_only(factory_escaped, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(res2.compiled_sites, 0);
    assert!(res2.edits.is_empty());
    assert!(res2
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "trpc.escaped_factory"));
}

#[test]
fn propagates_is_dev_settings_and_multi_input_chaining() {
    for (opts, expected_lit) in [
        ("", "\"env\""),
        ("{ isDev: true }", "true"),
        ("{ isDev: false }", "false"),
        ("{ isDev: !0 }", "true"),
        ("{ isDev: !1 }", "false"),
    ] {
        let src = format!(
            r#"
import {{ initTRPC }} from "@trpc/server";
import {{ fetchRequestHandler }} from "@trpc/server/adapters/fetch";
const t = initTRPC.create({opts});
const appRouter = t.router({{
  merged: t.procedure.input(sA).input(sB).output(sOut).query(({{ input }}) => input),
}});
export default {{ fetch(req) {{ return fetchRequestHandler({{ endpoint: "/trpc", req, router: appRouter }}); }} }};
"#
        );
        let (out, res) = transform_only(&src, &GENERIC_ES_ANY);
        assert_eq!(res.compiled_sites, 1);
        assert!(
            out.contains(&format!("__ak_trpc_dispatch_0, {expected_lit})")),
            "expected isDev={expected_lit} in:\n{out}"
        );
        // Second .input() stage passes previous parsed input for object merging
        assert!(out.contains("__ak_trpc_parseInput((sB), __ak_trpc_raw, __ak_trpc_in)"));
        assert!(out.contains("__ak_trpc_parseOutput((sOut), __ak_trpc_out)"));
    }
}

#[test]
fn handles_prototype_keys_safely_in_jump_tables_and_callers() {
    let mut entries = vec![
        "constructor: t.router({ get: t.procedure.query(() => 'ctor') })".to_string(),
        "toString: t.procedure.query(() => 'str')".to_string(),
        "\"__proto__\": t.procedure.query(() => 'proto')".to_string(),
    ];
    for i in 0..14 {
        entries.push(format!("p{i}: t.procedure.query(() => {i})"));
    }
    let src = format!(
        r#"
import {{ initTRPC }} from "@trpc/server";
const t = initTRPC.create({{ isDev: false }});
const r = t.router({{ {} }});
export const createCaller = t.createCallerFactory(r);
"#,
        entries.join(", ")
    );
    let (v8_out, _) = transform_only(&src, &CLOUDFLARE_WORKERD_V8);
    assert!(v8_out.contains("[\"__proto__\", 2]"));
    assert!(v8_out.contains("new Map(["));

    let (bun_out, _) = transform_only(&src, &OVEN_BUN_JSC);
    assert!(bun_out.contains(r#"case "__proto__":"#));
}

#[test]
fn strips_trpc_license_block_while_preserving_other_package_licenses() {
    let src = r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create({ isDev: false });
const r = t.router({ ping: t.procedure.query(() => "pong") });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r }); } };
/*! Bundled license information:

@trpc/server/dist/resolveResponse-123.mjs:
  (*! is-plain-object MIT *)

some-other-lib/index.js:
  (*! some-other-lib Apache-2.0 *)
*/
"#;
    let res = compile_with_trpc(src, false);
    assert!(!res.code.contains("@trpc/server"));
    assert!(!res.code.contains("resolveResponse"));
    assert!(res.code.contains("some-other-lib"));
}

#[test]
fn emits_structured_fallback_diagnostics_for_all_unsupported_cases() {
    let cases = [
        (
            "trpc.unsupported_error_formatter",
            r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create({ errorFormatter: ({ shape }) => shape });
const r = t.router({ p: t.procedure.query(() => 1) });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r }); } };
"#,
        ),
        (
            "trpc.computed_router_key",
            r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const k = "ping";
const t = initTRPC.create();
const r = t.router({ [k]: t.procedure.query(() => 1) });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r }); } };
"#,
        ),
        (
            "trpc.spread_router_prop",
            r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const extra = {};
const t = initTRPC.create();
const r = t.router({ ...extra, ping: t.procedure.query(() => 1) });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r }); } };
"#,
        ),
        (
            "trpc.unsupported_fetch_option",
            r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create();
const r = t.router({ ping: t.procedure.query(() => 1) });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r, responseMeta: () => ({}) }); } };
"#,
        ),
        (
            "trpc.middleware_pipe",
            r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create();
const mw1 = t.middleware(({ next }) => next());
const r = t.router({ ping: t.procedure.use(mw1.unstable_pipe(({ next }) => next())).query(() => 1) });
export default { fetch(req) { return fetchRequestHandler({ endpoint: "/trpc", req, router: r }); } };
"#,
        ),
    ];

    for (code, src) in cases {
        let (_out, res) = transform_only(src, &GENERIC_ES_ANY);
        assert_eq!(res.compiled_sites, 0, "expected fallback for {code}");
        assert!(res.edits.is_empty(), "expected zero edits for {code}");
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.kind == DiagnosticKind::Fallback && d.code == code),
            "expected diagnostic {code}, got {:?}",
            res.diagnostics
        );
    }
}

#[test]
fn trpc_documentation_alone_does_not_trigger_normalization() {
    let source = r#"var name="@trpc/server",example="initTRPC.create()",other=42;"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty());
    let ctx = AdapterContext {
        source,
        program: &parsed.program,
        provenance: None,
        target: &CLOUDFLARE_WORKERD_V8,
    };
    assert!(TrpcAdapter.pre_normalize(&ctx).is_empty());
}

#[test]
fn trpc_split_preserves_comments_and_maps_even_for_duplicate_requests() {
    let source = r#"import {initTRPC} from "@trpc/server";
const a=f(1,2)/* , */,t=initTRPC.create()// ,
,/* , */b=g("third");"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
    assert!(parsed.diagnostics.is_empty());
    let ctx = AdapterContext {
        source,
        program: &parsed.program,
        provenance: None,
        target: &CLOUDFLARE_WORKERD_V8,
    };
    let mut edits = TrpcAdapter.pre_normalize(&ctx);
    assert_eq!(edits.len(), 2);
    // Other adapters can request an identical split in the same batch.
    edits.extend_from_within(..);
    let output = apply_text_edits(source, &edits);
    assert_eq!(
        output,
        r#"import {initTRPC} from "@trpc/server";
const a=f(1,2)/* , */;
const t=initTRPC.create()// ,
;
const /* , */b=g("third");"#
    );
    let offsets = alloyc_opt::EditOffsetPass::from_edits(source, &edits);
    for fragment in ["f(1,2)", "initTRPC.create()", "/* , */b", "third"] {
        assert_eq!(
            offsets.map_verbatim_to_prev(output.find(fragment).unwrap()),
            source.find(fragment)
        );
    }
}

#[test]
fn emits_jsonl_batch_streaming_and_unbatched_400_guard() {
    let src = r#"
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
const t = initTRPC.create();
const appRouter = t.router({
  hello: t.procedure.query(() => "world"),
});
export default {
  fetch(req) {
    return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter, createContext: () => ({}) });
  }
};
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let ctx = AdapterContext {
        source: src,
        program: &parsed.program,
        provenance: None,
        target: &CLOUDFLARE_WORKERD_V8,
    };
    let res = TrpcAdapter.transform(&ctx);
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("@trpc/server"));
    let out = apply_text_edits(src, &res.edits);
    assert!(
        out.contains("Streaming requests must be batched (you can do a batch of 1)"),
        "must reject unbatched application/jsonl requests with 400:\n{out}"
    );
    assert!(
        out.contains("_jsonlStream(") && out.contains("transfer-encoding"),
        "must emit native JSONL batch stream producer:\n{out}"
    );
    assert!(
        out.contains("Cannot mix procedure types in call:")
            && out.contains("Invalid connection params shape")
            && out.contains("Not JSON-parsable query params")
            && out.contains("split(\";\",1)[0].trim()!==\"application/json\"")
            && out.contains("new URLSearchParams(ru.slice(qi,ue))"),
        "must enforce strict Content-Type, mixed-procedure-type rejection, connectionParams validation, and WHATWG URLSearchParams(ru.slice(qi,ue)) before execution:\n{out}"
    );
}
