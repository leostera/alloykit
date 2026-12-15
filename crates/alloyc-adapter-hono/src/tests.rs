use crate::HonoAdapter;
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter, DiagnosticKind, ProvenanceIndex};
use alloyc_air::{TargetProfile, CLOUDFLARE_WORKERD_V8, OVEN_BUN_JSC};
use alloyc_mir::apply_text_edits;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

const MOCK_HONO_RUNTIME: &str = r#"
class SmartRouter { name = "SmartRouter"; }
class HonoBase {
  constructor() { this.router = new SmartRouter(); this.routes = []; }
  notFoundHandler() {}
  errorHandler() {}
  dispatch() {}
  basePath() {}
}
class Hono extends HonoBase {}
"#;

fn run_adapter(user_code: &str) -> (String, AdapterResult) {
    run_adapter_for_target(user_code, &CLOUDFLARE_WORKERD_V8)
}

#[test]
fn source_map_boundaries_must_not_turn_a_local_class_into_a_hono_router() {
    let local = r#"class Hono { get(){return this} request(){return "custom"} }
        const app=new Hono();app.get("/",c=>c.text("OK"));export default app;"#;
    let vendor = "node_modules/hono/dist/hono.js";
    // The vendor prefix occupies ten UTF-16 columns. A one-field segment at
    // column ten ends that mapping, even when no other source follows it.
    for (separator, first_source, mappings) in [
        ("", vendor, "AAAA,U"),
        ("", vendor, "AAAA,UCAA"),
        ("\n", vendor, "AAAA;ACAA"),
        ("\r\n", vendor, "AAAA;ACAA"),
        ("\r", vendor, "AAAA;ACAA"),
        ("\u{2028}", vendor, "AAAA;ACAA"),
        ("\u{2029}", vendor, "AAAA;ACAA"),
        ("", "src/custom_node_modules/hono/index.ts", "AAAA"),
        ("", vendor, "AAAA"),
    ] {
        let code = format!("/*vendor*/{separator}{local}");
        let map = serde_json::json!({
            "version": 3, "sources": [first_source, "user.ts"], "names": [], "mappings": mappings
        });
        let provenance = ProvenanceIndex::from_json_str(&code, &map.to_string()).unwrap();
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &code, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        let result = HonoAdapter.transform(&AdapterContext {
            source: &code,
            program: &parsed.program,
            provenance: Some(&provenance),
            target: &CLOUDFLARE_WORKERD_V8,
        });
        if first_source == vendor && mappings == "AAAA" {
            // The positive control still recognizes a mapped Hono class.
            assert_eq!(result.compiled_sites, 1);
            continue;
        }
        assert_eq!(result.compiled_sites, 0, "{separator:?} {map}");
        let output = apply_text_edits(&code, &result.edits);
        let script = format!("{output}\nconsole.log(await app.request('/'));");
        let run = std::process::Command::new("node")
            .args(["--input-type=module", "-e", &script])
            .output()
            .expect("node");
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "custom");
    }
}

fn run_adapter_for_target(user_code: &str, target: &TargetProfile) -> (String, AdapterResult) {
    let full = format!("{MOCK_HONO_RUNTIME}\n{user_code}");
    let adapter = HonoAdapter;

    // Pass 1: pre_normalize
    let normalized = {
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &full, SourceType::mjs()).parse();
        let ctx = AdapterContext {
            source: &full,
            program: &parsed.program,
            provenance: None,
            target,
        };
        let norm_edits = adapter.pre_normalize(&ctx);
        assert!(
            norm_edits.is_empty(),
            "HonoAdapter::pre_normalize must return empty to avoid full-bundle re-parse"
        );
        full
    };

    // Pass 2: transform
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &normalized, SourceType::mjs()).parse();
    let ctx = AdapterContext {
        source: &normalized,
        program: &parsed.program,
        provenance: None,
        target,
    };
    let res = adapter.transform(&ctx);
    let out = if res.edits.is_empty() {
        normalized
    } else {
        apply_text_edits(&normalized, &res.edits)
    };
    (out, res)
}

#[test]
fn oracle_bug4_text_fast_path_returns_bare_response_without_content_type() {
    let (out, res) = run_adapter(
        r#"
        const app = new Hono();
        app.use("*", async (c, next) => { await next(); c.header("x-trace", "1"); });
        app.get("/", (c) => c.text("root"));
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("hono"));
    assert!(out.contains("!this._h&&!this._res&&!this._st&&!s&&!h&&!this.finalized"));
    assert!(out.contains("return this._fin(new Response(t))"));

    let (scalar_out, scalar_res) = run_adapter(
        r#"
        const app = new Hono();
        app.get("/", (c) => c.text("root"));
        export default app;
        "#,
    );
    assert_eq!(scalar_res.compiled_sites, 1);
    assert!(scalar_out.contains(r#"new Response("root")"#));
    assert!(!scalar_out.contains("Promise.resolve("));
}

#[test]
fn oracle_bug5_factory_returning_sentry_wrapped_app_compiles_and_erases_hono() {
    let (out, res) = run_adapter(
        r#"
        const Sentry = {
          withSentry(_opts, handler) {
            return { fetch: (req, env, ctx) => handler.fetch(req, env, ctx) };
          },
        };
        function createLeafRoutes() {
          return new Hono()
            .get("/items", (c) => c.json({ list: true }))
            .post("/items", (c) => c.json({ created: true }, 201))
            .get("/boom", () => { throw new Error("leaf-err"); });
        }
        function createSubApp() {
          return new Hono()
            .onError((err, c) => c.text("sub:" + err.message, 500))
            .use("/items", async (c, next) => { c.header("x-sub", "yes"); await next(); })
            .route("/", createLeafRoutes());
        }
        function createApp(opts = {}) {
          let app = new Hono(), sub = createSubApp();
          return app.route("/v1", sub), app.route("/v2", sub), Sentry.withSentry(opts, app);
        }
        export default { fetch: (req) => createApp().fetch(req) };
        "#,
    );
    assert_eq!(res.compiled_sites, 1);
    assert!(
        res.erased_packages.contains("hono"),
        "all Hono instances accounted for (compiled + dead factories), so hono must be erased"
    );
    assert!(!res.erasure_init_markers.is_empty());
    assert!(out.contains("/v1/items"));
    assert!(out.contains("/v2/items"));
    assert!(out.contains("/v1/boom"));
    // Sub-app `createSubApp()` is replaced by an inline hoisted handler array instead of `new Hono()`
    assert!(!out.contains("sub = createSubApp()"));
    assert!(out.contains("((__ak_s)=>("));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Compiled && d.code == "hono.app.compiled"));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Compiled && d.code == "hono.subapp.inlined"));
}

#[test]
fn bench_bug2_fixpoint_subrouter_bails_when_mounted_into_uncompiled_parent() {
    let (_out, res) = run_adapter(
        r#"
        const leaf = new Hono();
        leaf.get("/leaf", (c) => c.text("leaf"));

        const mid = new Hono();
        mid.route("/l", leaf);

        const parent = new Hono();
        parent.route("/m", mid);
        parent.get(globalThis.dynamicPath, (c) => c.text("dyn"));
        export default parent;
        "#,
    );
    // Fixpoint propagation: parent fails -> mid bails -> leaf bails!
    assert_eq!(res.compiled_sites, 0);
    assert!(res.erased_packages.is_empty());
    assert!(res.erasure_init_markers.is_empty());
    assert!(res.erasure_decl_markers.is_empty());
    assert_eq!(
        res.diagnostics
            .iter()
            .filter(|d| d.kind == DiagnosticKind::Fallback && d.code == "hono.app.fallback")
            .count(),
        3
    );
}

#[test]
fn bench_bug2_partial_compilation_keeps_hono_runtime_and_emits_warning() {
    let (_out, res) = run_adapter(
        r#"
        const good = new Hono();
        good.get("/ok", (c) => c.text("ok"));

        const bad = new Hono();
        bad.get(globalThis.dynamicPath, (c) => c.text("dyn"));

        export default {
          fetch(req) {
            return req.url.includes("/ok") ? good.fetch(req) : bad.fetch(req);
          }
        };
        "#,
    );
    assert_eq!(res.compiled_sites, 1);
    // Uncompiled `bad` remains -> MUST NOT erase hono or emit SmartRouter markers!
    assert!(!res.erased_packages.contains("hono"));
    assert!(res.erasure_init_markers.is_empty());
    assert!(res.erasure_decl_markers.is_empty());
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.code == "hono.partial.no_erasure"));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "hono.app.fallback"));
}

#[test]
fn hono_factory_create_handlers_and_create_middleware_compile() {
    let (out, res) = run_adapter(
        r#"
        class Factory {
          createMiddleware = (mw) => mw;
          createHandlers = (...handlers) => handlers.filter((h) => h !== void 0);
          createApp = () => new Hono();
        }
        const createFactory = (init) => new Factory(init);

        const factory = createFactory();
        const mw = factory.createMiddleware(async (c, next) => { c.header("x-f", "1"); await next(); });
        const handlers = factory.createHandlers(mw, (c) => c.json({ fromVar: true }));

        const app = factory.createApp();
        app.get("/var", ...handlers);
        app.get("/inline", ...factory.createHandlers((c) => c.text("inline")));
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("hono"));
    assert!(out.contains("/var"));
    assert!(out.contains("/inline"));
}

#[test]
fn hono_openapi_describe_route_elides_pure_metadata_and_bails_on_generate_specs() {
    let (out, res) = run_adapter(
        r#"
        function describeRoute(specs) {
          const mw = async (c, next) => {
            if (specs?.validateResponse) { await next(); return; }
            await next();
          };
          mw[Symbol.for("uniqueSymbol")] = specs;
          return mw;
        }
        const app = new Hono();
        app.get("/health", describeRoute({ description: "Health check" }), (c) => c.json({ ok: true }));
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("hono"));
    assert!(!out.contains("class __ak_rh_Ctx"));

    let (_out2, res2) = run_adapter(
        r#"
        function generateSpecs(app) { return app.routes; }
        const app = new Hono();
        app.get("/health", (c) => c.json({ ok: true }));
        app.get("/openapi.json", (c) => c.json(generateSpecs(app)));
        export default app;
        "#,
    );
    assert_eq!(res2.compiled_sites, 0);
    assert!(!res2.erased_packages.contains("hono"));
    assert!(res2
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback));
}

#[test]
fn p0_uncompiled_parent_route_sub_with_hono_openapi_describe_route_and_validator() {
    // Exact regression for workflows bench P0:
    // Leaf `sub = new Hono()` with hono-openapi `describeRoute(...)` + `validator(...)`
    // mounted into uncompiled parent `app.route("/sub", sub)` (parent escapes into
    // `openAPIRouteHandler(app)` which reads `app.routes`).
    // `sub` MUST NOT be compiled to `{ fetch }` (which has no `.routes` and crashes at boot
    // with `TypeError: Cannot read properties of undefined (reading 'routes')`), and `hono`
    // MUST NOT be erased!
    let openapi_preamble = r#"
        function honoValidator(target, fn) {
          return async (c, next) => {
            const val = await fn(undefined, c);
            if (val instanceof Response) return val;
            c.req.addValidatedData(target, val);
            await next();
          };
        }
        function validator(target, schema) {
          const mw = honoValidator(target, async (_v, c) => schema.parse(await c.req.json()));
          mw[Symbol.for("uniqueSymbol")] = { target, schema };
          return mw;
        }
        function describeRoute(specs) {
          const mw = async (c, next) => {
            if (specs?.validateResponse) { await next(); return; }
            await next();
          };
          mw[Symbol.for("uniqueSymbol")] = specs;
          return mw;
        }
        function openAPIRouteHandler(app) {
          return (c) => c.json({ routes: app.routes.length });
        }
        const ItemSchema = { parse: (v) => v };
    "#;

    // Case 1: Statement `app.route("/sub", sub)` + `openAPIRouteHandler(app)`
    let (out1, res1) = run_adapter(&format!(
        r#"{openapi_preamble}
        const sub = new Hono();
        sub.post(
          "/items",
          describeRoute({{ description: "Create item" }}),
          validator("json", ItemSchema),
          (c) => c.json(c.req.valid("json"))
        );

        const app = new Hono();
        app.route("/sub", sub);
        app.get("/openapi.json", openAPIRouteHandler(app));
        export default app;
        "#
    ));
    assert_eq!(res1.compiled_sites, 0);
    assert!(out1.contains("const sub = new Hono()"));
    assert!(out1.contains("const app = new Hono()"));
    assert!(out1.contains(r#"app.route("/sub", sub)"#));
    assert!(res1.erased_packages.is_empty());
    assert!(res1.erasure_init_markers.is_empty());
    assert!(res1.erasure_decl_markers.is_empty());
    assert_eq!(
        res1.diagnostics
            .iter()
            .filter(|d| d.kind == DiagnosticKind::Fallback && d.code == "hono.app.fallback")
            .count(),
        2
    );

    // Case 2: Chained `const app = new Hono().route("/sub", sub)` + `openAPIRouteHandler(app)`
    let (out2, res2) = run_adapter(&format!(
        r#"{openapi_preamble}
        const sub = new Hono().post(
          "/items",
          describeRoute({{ description: "Create item" }}),
          validator("json", ItemSchema),
          (c) => c.json(c.req.valid("json"))
        );
        const app = new Hono().route("/sub", sub);
        app.get("/openapi.json", openAPIRouteHandler(app));
        export default app;
        "#
    ));
    assert_eq!(res2.compiled_sites, 0);
    assert!(out2.contains("const sub = new Hono()"));
    assert!(out2.contains(r#"const app = new Hono().route("/sub", sub)"#));
    assert!(res2.erased_packages.is_empty());

    // Case 3: Partial bundle — an independent `health` app compiles while `app` + `sub` stay real Hono.
    // `sub` MUST remain a real `new Hono()`, and `hono` MUST NOT be erased!
    let (out3, res3) = run_adapter(&format!(
        r#"{openapi_preamble}
        const health = new Hono();
        health.get("/health", (c) => c.text("ok"));

        const sub = new Hono();
        sub.post(
          "/items",
          describeRoute({{ description: "Create item" }}),
          validator("json", ItemSchema),
          (c) => c.json(c.req.valid("json"))
        );

        const app = new Hono();
        app.route("/sub", sub);
        app.get("/openapi.json", openAPIRouteHandler(app));

        export default {{
          fetch(req) {{
            return req.url.endsWith("/health") ? health.fetch(req) : app.fetch(req);
          }}
        }};
        "#
    ));
    assert_eq!(res3.compiled_sites, 1);
    assert!(out3.contains("const sub = new Hono()"));
    assert!(out3.contains("const app = new Hono()"));
    assert!(!res3.erased_packages.contains("hono"));
    assert!(res3.erasure_init_markers.is_empty());
    assert!(res3.erasure_decl_markers.is_empty());
    assert!(res3
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.code == "hono.partial.no_erasure"));
}

#[test]
fn p0_chained_inline_route_mount_compiles_when_parent_is_clean() {
    let (out, res) = run_adapter(
        r#"
        const leaf = new Hono().get("/ping", (c) => c.text("pong"));
        const app = new Hono().route("/sub", leaf);
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("hono"));
    assert!(out.contains("/sub/ping"));
    assert!(out.contains("void 0"));
}

#[test]
fn m2_workerd_sync_get_fast_path_response_json_static_json_and_hoisted_regex() {
    let (out, res) = run_adapter(
        r#"
        const app = new Hono();
        app.get("/health", (c) => c.json({ ok: true, v: 1 }));
        app.get("/users/:id", (c) => c.json({ id: c.req.param("id") }));
        app.get("/files/:rest{.+}", (c) => c.text(c.req.param("rest")));
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("hono"));
    // Sync GET fast path: zero Promise.resolve and zero IIFE wrapper for expression routes
    assert!(!out.contains("Promise.resolve("));
    assert!(!out.contains("(() => {"));
    // Pre-serialized static JSON literal (zero runtime JSON.stringify)
    assert!(out.contains(r#"new Response("{\"ok\":true,\"v\":1}""#));
    // Dynamic JSON serializes once via JSON.stringify(d) + cached _GI() init (zero toJSON probe)
    assert!(out.contains("const b=JSON.stringify(d);") && out.contains("new Response(b,__ak_rh_json_GI())"));
    // Route RegExp is hoisted outside the fetch handler function
    let fetch_pos = out.find("function __ak_rh_fetch_0(").unwrap();
    let re_pos = out.find("new RegExp(").unwrap();
    assert!(
        re_pos < fetch_pos,
        "route RegExp must be hoisted before fetch function"
    );
}

#[test]
fn m2_hoisted_string_dispatch_uses_target_profile_null_proto_on_workerd_and_map_on_bun() {
    let mut routes = String::from("const app = new Hono();\n");
    for i in 0..16 {
        routes.push_str(&format!(
            "app.get(\"/r{i}\", (c) => c.json({{ route: {i} }}));\n"
        ));
    }
    routes.push_str("export default app;\n");

    let (workerd_out, workerd_res) = run_adapter_for_target(&routes, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(workerd_res.compiled_sites, 1);
    assert!(workerd_res.erased_packages.contains("hono"));
    assert!(workerd_out.contains("new Map(["));
    assert!(workerd_out.contains("switch(__ak_rh_fetch_0_st0.get(__ak_p)){"));
    let w_fetch = workerd_out.find("function __ak_rh_fetch_0(").unwrap();
    let w_tbl = workerd_out.find("const __ak_rh_fetch_0_st0=").unwrap();
    assert!(w_tbl < w_fetch, "jump table must be hoisted before fetch");

    let (bun_out, bun_res) = run_adapter_for_target(&routes, &OVEN_BUN_JSC);
    assert_eq!(bun_res.compiled_sites, 1);
    assert!(bun_res.erased_packages.contains("hono"));
    assert!(bun_out.contains("switch(__ak_p){"));
    assert!(!bun_out.contains("new Map(["), "JSC uses native C++ op_switch_string");
}

#[test]
fn middleware_factories_hoist_once_at_registration_and_methods_group_into_switch() {
    let src = r#"
        const makeMw = (tag) => async (c, next) => { c.header("x-" + tag, "1"); await next(); };
        const app = new Hono();
        app.get("/a", makeMw("g"), (c) => c.json({ ok: 1 }));
        app.post("/b", makeMw("p1"), makeMw("p2"), (c) => c.json({ ok: 2 }));
        app.delete("/c", makeMw("d"), (c) => c.json({ ok: 3 }));
        app.get("/meta", (c) => c.text(c.req.routePath));
        export default app;
    "#;
    let (out, res) = run_adapter_for_target(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(res.compiled_sites, 1);
    let fetch_pos = out.find("function __ak_rh_fetch_0(").unwrap();
    let fetch_end = out[fetch_pos..].find("return __ak_out;\n}").unwrap();
    let fetch_body = &out[fetch_pos..fetch_pos + fetch_end];
    assert!(
        !fetch_body.contains("makeMw("),
        "middleware factories must NEVER be invoked inside fetch():\n{fetch_body}"
    );
    assert!(
        fetch_body.contains("switch (__ak_em)"),
        "3+ HTTP methods must group into switch(__ak_em):\n{fetch_body}"
    );
    assert!(
        out.contains("const __ak_rh_fetch_0_rd0="),
        "route descriptors must be hoisted once at module top:\n{out}"
    );
    assert!(
        out.contains("let __ak_rh_h0,"),
        "handler slots must be declared at top without TDZ:\n{out}"
    );
}

#[test]
fn coalesced_middleware_push_and_isolated_static_hoisted_hs() {
    // Case A: global `*` middleware + 5-handler static route + matchedRoutes tracking.
    // Must coalesce the 5 route handlers into ONE `__ak_hs.push(...)` and ONE `__ak_mr.push(...)`
    // (NOT 10 separate `.push()` calls).
    let src_global = r#"
import { Hono } from "hono";
import { matchedRoutes } from "hono/route";
const app = new Hono();
const mw1 = async (c, next) => { await next(); };
const mw2 = async (c, next) => { await next(); };
const mw3 = async (c, next) => { await next(); };
const mw4 = async (c, next) => { await next(); };
app.use("*", mw1);
app.get("/multi", mw1, mw2, mw3, mw4, (c) => c.json({ p: c.req.routePath }));
export default app;
"#;
    let (out_a, res_a) = run_adapter_for_target(src_global, &CLOUDFLARE_WORKERD_V8);
    assert!(res_a.compiled_sites >= 1);
    let fetch_pos_a = out_a.find("function __ak_rh_fetch_0(").unwrap();
    let fetch_end_a = out_a[fetch_pos_a..].find("\nfunction ").unwrap_or(out_a.len() - fetch_pos_a);
    let fetch_a = &out_a[fetch_pos_a..fetch_pos_a + fetch_end_a];
    // 1 push for `*` + 1 coalesced push for `/multi` = 2 total `__ak_hs.push(` (was 6!).
    assert_eq!(
        fetch_a.matches("__ak_hs.push(").count(),
        2,
        "expected 2 coalesced __ak_hs.push calls (1 global + 1 for 5-handler route):\n{fetch_a}"
    );
    assert_eq!(
        fetch_a.matches("__ak_mr.push(").count(),
        2,
        "expected 2 coalesced __ak_mr.push calls (1 global + 1 for 5-handler route):\n{fetch_a}"
    );

    // Case B: isolated static routes with multi-middleware (NO global `*` or regex routes).
    // Must hoist the readonly `__ak_hs` array once at registration and emit ZERO `.push(`.
    let src_isolated = r#"
import { Hono } from "hono";
const app = new Hono();
const mw1 = async (c, next) => { await next(); };
const mw2 = async (c, next) => { await next(); };
const mw3 = async (c, next) => { await next(); };
app.get("/a", mw1, mw2, mw3, (c) => c.text("a"));
app.get("/b", mw1, mw2, (c) => c.text("b"));
export default app;
"#;
    let (out_b, res_b) = run_adapter_for_target(src_isolated, &CLOUDFLARE_WORKERD_V8);
    assert!(res_b.compiled_sites >= 1);
    let fetch_pos_b = out_b.find("function __ak_rh_fetch_0(").unwrap();
    let fetch_end_b = out_b[fetch_pos_b..].find("\nfunction ").unwrap_or(out_b.len() - fetch_pos_b);
    let fetch_b = &out_b[fetch_pos_b..fetch_pos_b + fetch_end_b];
    assert_eq!(
        fetch_b.matches("__ak_hs.push(").count(),
        0,
        "isolated static routes must reuse hoisted readonly hs arrays with ZERO .push():\n{fetch_b}"
    );
    assert!(
        fetch_b.contains("__ak_hs="),
        "isolated static routes must assign hoisted __ak_hs array:\n{fetch_b}"
    );
}

#[test]
fn route_path_tracks_matched_route_in_middleware_unwind_and_on_error() {
    // Repro from 7315db7c (Bug 2): c.req.routePath must return the matched route pattern
    // ("/status" after await next() unwinds, "/items" inside app.onError) instead of "/*".
    let src = r#"
import { Hono } from "hono";
const app = new Hono();
const seen = [];
app.use(async (c, next) => { await next(); seen.push(c.req.routePath); });
app.onError((err, c) => c.json({ route: c.req.routePath }, 400));
app.post("/items", (c) => { throw new Error("boom"); });
app.post("/status", (c) => c.json({ ok: true }));
export { seen };
export default app;
"#;
    let (out, res) = run_adapter_for_target(src, &CLOUDFLARE_WORKERD_V8);
    assert_eq!(res.compiled_sites, 1, "expected Hono app to compile:\n{out}");
    assert!(
        out.contains("this._lri=0") && out.contains("this._mr[this._lri]?.path"),
        "HonoReq.routePath must read last dispatched route index _lri:\n{out}"
    );
    assert!(
        out.contains("function onErr(e){const er=handleErr(e);"),
        "onError must run while c.req.routeIndex & c.req._p still belong to the throwing route:\n{out}"
    );
}

#[test]
fn route_mounts_esbuild_default_export_subapp_aliases_and_inline_new_hono() {
    // Pattern 1 (honojs/examples/blog): esbuild bundles `export default app` from a sub-router
    // file as `var posts_default = app;` then mounts `parent.route("/posts", posts_default)`.
    // Pattern 2: inline `parent.route("/inline", new Hono().get("/ping", ...))`.
    let (out, res) = run_adapter(
        r#"
        const sub = new Hono();
        sub.get("/", (c) => c.json({ list: true }));
        sub.get("/:id", (c) => c.json({ id: c.req.param("id") }));
        var posts_default = sub;
        var posts_reexport = posts_default;

        const parent = new Hono();
        parent.route("/posts", posts_reexport);
        parent.route("/inline", new Hono().get("/ping", (c) => c.text("pong")));
        export default parent;
        "#,
    );
    assert_eq!(res.compiled_sites, 1, "expected parent to compile:\n{out}");
    assert!(
        res.erased_packages.contains("hono"),
        "expected 100% hono erasure across aliased + inline sub-apps:\n{out}"
    );
    assert!(out.contains("/posts"));
    assert!(out.contains("/inline/ping"));

    // Soundness guard A: if the alias escapes (`console.log(posts_default)`), BOTH alias AND
    // underlying `sub` must bail soundly and keep `hono` intact.
    let (esc_out, esc_res) = run_adapter(
        r#"
        const sub = new Hono();
        sub.get("/", (c) => c.text("ok"));
        const posts_default = sub;
        console.log(posts_default);
        const parent = new Hono();
        parent.route("/posts", posts_default);
        export default parent;
        "#,
    );
    assert!(
        !esc_res.erased_packages.contains("hono"),
        "escaping sub-app alias must preserve hono runtime:\n{esc_out}"
    );
    assert!(
        esc_out.contains("const sub = new Hono()"),
        "underlying sub-app must not be erased when its alias escapes:\n{esc_out}"
    );

    // Soundness guard B: if the parent fails, BOTH alias AND underlying `sub` must fall back.
    let (fail_out, fail_res) = run_adapter(
        r#"
        const sub = new Hono();
        sub.get("/", (c) => c.text("ok"));
        const posts_default = sub;
        const parent = new Hono();
        parent.route("/posts", posts_default);
        parent.get(globalThis.dynamicRoute, (c) => c.text("dyn"));
        export default parent;
        "#,
    );
    assert_eq!(fail_res.compiled_sites, 0);
    assert!(!fail_res.erased_packages.contains("hono"));
    assert!(fail_out.contains("const sub = new Hono()"));
}

#[test]
fn compiles_hono_app_exported_as_default_specifier_and_bails_named_export() {
    // Vite 8 / Rolldown emit `export { app as default };` directly instead of `export default app;`.
    let (out, res) = run_adapter(
        r#"
        const app = new Hono();
        app.get("/health", (c) => c.json({ ok: true }));
        export { app as default };
        "#,
    );
    assert_eq!(res.compiled_sites, 1, "expected Hono app to compile:\n{out}");
    assert!(
        res.erased_packages.contains("hono"),
        "expected Hono runtime to be erased for `export {{ app as default }}`:\n{out}"
    );
    assert!(out.contains("export { app as default }") || out.contains("export {app as default}"));

    // Soundness guard: named exports (`export { app }`) still escape because external callers
    // may call arbitrary Hono methods on the exported binding.
    let (named_out, named_res) = run_adapter(
        r#"
        const app = new Hono();
        app.get("/health", (c) => c.json({ ok: true }));
        export { app };
        "#,
    );
    assert_eq!(
        named_res.compiled_sites, 0,
        "named export of Hono app must bail soundly:\n{named_out}"
    );
    assert!(!named_res.erased_packages.contains("hono"));
}

#[test]
fn embedded_wildcard_routes_fall_back_soundly() {
    // Audit #17 P0.9: `/changelog*`, `/api/*.json`, and mounted sub-apps with embedded
    // wildcards MUST fall back to native Hono instead of compiling as literal static strings!
    for path in ["/changelog*", "/api/*.json", "/foo*bar"] {
        let src = format!(
            r#"
            const app = new Hono();
            app.all({path:?}, (c) => c.text("ok"));
            export default app;
            "#
        );
        let (out, res) = run_adapter(&src);
        assert_eq!(
            res.compiled_sites, 0,
            "embedded wildcard {path} must fall back, got:\n{out}"
        );
        assert!(
            !res.erased_packages.contains("hono"),
            "embedded wildcard {path} must preserve hono runtime"
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.message.contains("embedded wildcard")),
            "expected embedded wildcard fallback diagnostic for {path}, got: {:?}",
            res.diagnostics
        );
    }

    // Standalone wildcard segment `/changelog/*` still compiles cleanly!
    let (ok_out, ok_res) = run_adapter(
        r#"
        const app = new Hono();
        app.all("/changelog/*", (c) => c.text("ok"));
        export default app;
        "#,
    );
    assert_eq!(
        ok_res.compiled_sites, 1,
        "standalone `/changelog/*` should still compile:\n{ok_out}"
    );

    // Regex param quantifier `/:id{[0-9]*}` still compiles cleanly!
    let (re_out, re_res) = run_adapter(
        r#"
        const app = new Hono();
        app.get("/:id{[0-9]*}", (c) => c.text(c.req.param("id")));
        export default app;
        "#,
    );
    assert_eq!(
        re_res.compiled_sites, 1,
        "regex quantifier `/:id{{[0-9]*}}` should still compile:\n{re_out}"
    );
}

#[test]
fn query_first_write_wins_fragment_strip_and_parse_body_all() {
    let (out, res) = run_adapter(
        r#"
        const app = new Hono();
        app.get("/q", (c) => c.json(c.req.query()));
        app.post("/f", async (c) => c.json(await c.req.parseBody({ all: true })));
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1, "{out}");
    assert!(
        !out.contains("Object.fromEntries(p.entries())")
            && !out.contains("Object.fromEntries(sp.entries())"),
        "query() must use first-write-wins instead of Object.fromEntries:\n{out}"
    );
    assert!(
        out.contains("h!==-1&&h<q"),
        "query() must strip fragments appearing before '?':\n{out}"
    );
    assert!(
        out.contains("opts&&opts.all"),
        "parseBody() must support {{ all: true }}:\n{out}"
    );
}

#[test]
fn on_error_preserves_middleware_headers_set_before_next() {
    let (out, res) = run_adapter(
        r#"
        const app = new Hono();
        app.use("*", async (c, next) => {
            c.header("x-mw", "before");
            await next();
        });
        app.get("/boom", () => { throw new Error("kaboom"); });
        app.onError((err, c) => c.text(err.message, 502));
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1, "{out}");
    assert!(
        !out.contains("c._h=null;c.error=e"),
        "C17: handleErr must not wipe middleware c._h headers before calling onError:\n{out}"
    );
}

#[test]
fn head_requests_strip_body_on_404_and_500_and_lazy_headers_skip_top_level_alloc() {
    let (out, res) = run_adapter(
        r#"
        const app = new Hono();
        app.post("/only-post", (c) => c.json({ ok: true }));
        app.get("/boom", () => { throw new Error("kaboom"); });
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1, "{out}");
    assert!(
        out.contains("__ak_isHead ? __ak_rh_head(__ak_rh_nf()) : __ak_rh_nf()"),
        "unmatched 404 fallback must strip body on HEAD:\n{out}"
    );
    assert!(
        out.contains("const __ak_er = __ak_rh_err(__ak_e); return __ak_isHead ? __ak_rh_head(__ak_er) : __ak_er;"),
        "sync catch 500 fallback must strip body on HEAD:\n{out}"
    );
    assert!(
        !out.contains("const __ak_rh_nf_I=") && !out.contains("const __ak_rh_json_JH="),
        "Headers/ResponseInit caches must initialize lazily via ??= instead of eager top-level new Headers:\n{out}"
    );
}

#[test]
fn non_response_handler_return_isolates_error_headers_like_upstream_hono() {
    let (out, res) = run_adapter(
        r#"
        const app = new Hono();
        app.use("*", async (c, next) => { await next(); c.res.headers.set("X-Powered-By", "Hono"); });
        app.use("*", async (c, next) => { await next(); c.header("X-Response-Time", "1ms"); });
        app.onError((err, c) => c.text("Custom Error Message", 500));
        app.get("/type-error", () => "return not Response instance");
        export default app;
        "#,
    );
    assert_eq!(res.compiled_sites, 1, "{out}");
    assert!(
        out.contains("if(r&&!c.finalized){c.res=r}")
            && out.contains("if(!(this._res instanceof Response))this._res=new Response(this._res.body,this._res)")
            && out.contains("function outerErr(rawE)"),
        "non-Response handler return must assign c.res and unwind outer middleware via outerErr:\n{out}"
    );
}

#[test]
fn json_response_serializes_once_without_to_json_or_in_probes_on_scalar_and_full_ctx_routes() {
    use alloyc_air::{OptimizePreset, NODEJS_NODE_V8, OVEN_BUN_JSC};

    let full_ctx_src = r#"
        const app = new Hono();
        app.use("*", async (c, next) => { await next(); });
        app.get("/api", (c) => {
            let reads = 0;
            return c.json({ get toJSON() { const n = ++reads; return () => ({ n }); } });
        });
        export default app;
    "#;
    let scalar_fast_src = r#"
        const app = new Hono();
        app.get("/api", (c) => {
            let reads = 0;
            return c.json({ get toJSON() { const n = ++reads; return () => ({ n }); } });
        });
        app.get("/created", (c) => c.json(c.req.param("x") ?? { a: 1 }, 201));
        export default app;
    "#;

    for base_target in [CLOUDFLARE_WORKERD_V8, NODEJS_NODE_V8, OVEN_BUN_JSC] {
        for preset in [OptimizePreset::Size, OptimizePreset::Balanced, OptimizePreset::Speed] {
            let mut target = base_target;
            target.optimize = preset;

            for (label, src) in [("full_ctx", full_ctx_src), ("scalar_fast", scalar_fast_src)] {
                let (out, res) = run_adapter_for_target(src, &target);
                assert_eq!(res.compiled_sites, 1, "{label} {target:?}");
                assert!(
                    !out.contains("d.toJSON")
                        && !out.contains(r#""toJSON"in d"#)
                        && !out.contains("Response.json(d"),
                    "{label} ({:?} {:?}) must never probe d.toJSON or 'toJSON' in d or call Response.json(d):\n{out}",
                    target.triple,
                    preset
                );
                assert_eq!(
                    out.matches("JSON.stringify(d)").count(),
                    1,
                    "{label} ({:?} {:?}) must emit JSON.stringify(d) once in its JSON helper:\n{out}",
                    target.triple,
                    preset
                );
            }
        }
    }
}

#[test]
fn hono_jsx_and_html_ssr_partially_evaluates_to_direct_strings() {
    let src = r#"
        const RENDERED_JSX = Symbol("RENDERED_JSX");
        const htmlTag = (t, ...e) => { let r = [""]; r[0] += t.at(-1); return "callbacks" in r ? r[0] : r[0]; };
        function jsxFn(t, e, r) { let n; if (!e || !("children" in e)) n = [t, e, []]; else { let o = e.children; n = Array.isArray(o) ? [t, e, o] : [t, e, [o]]; } return n.key = r, n; }
        const Layout = (p) => htmlTag`<!DOCTYPE html><html><head><title>${p.title}</title></head><body>${p.children}</body></html>`;
        const Item = (p) => jsxFn("li", { children: jsxFn("a", { href: `/post/${p.post.id}`, children: p.post.title }) });
        const Top = (p) => jsxFn(Layout, { title: "Top", children: jsxFn("ul", { children: p.posts.map((x) => jsxFn(Item, { post: x })) }) });
        const app = new Hono();
        app.get("/", (c) => c.html(jsxFn(Top, { posts: [{ id: "1", title: "Hi" }] })));
        export default app;
    "#;
    let (out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 1, "{out}");
    assert!(
        out.contains("__ak_rh_esc(") && out.contains("<title>Top</title></head><body><ul>"),
        "c.html(<Top />) must partially evaluate Layout + Top + Item into fused static HTML + __ak_rh_esc:\n{out}"
    );
    assert!(
        !out.contains("__ak_rh_html(jsxFn("),
        "compiled handler must not call jsxFn at runtime:\n{out}"
    );
}

#[test]
fn hono5_dead_matched_routes_and_shadowed_ident_keep_scalar_fast_path() {
    let src = r#"
        const SYM = Symbol("GET_MATCH_RESULT");
        var et = (c) => c.req[SYM][0].map(([[, e]]) => e),
            Pe = (c, i) => et(c).at(i ?? c.req.routeIndex)?.path ?? "";
        class SmartRouter { name = "SmartRouter"; }
        class HonoBase {
          constructor() { this.router = new SmartRouter(); this.routes = []; }
          notFoundHandler() {}
          errorHandler() {}
          dispatch() {}
          basePath() {}
          mount() { return (c) => Pe(c); }
        }
        class Hono extends HonoBase {}
        function unrelatedHelper(x) { let et = x + 1; return et; }
        const app = new Hono();
        app.get("/ping", (c) => c.text("ok:" + unrelatedHelper(1)));
        export default app;
    "#;
    let (out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 1, "{out}");
    assert!(
        !out.contains("_mr") && !out.contains("class __ak_rh_Ctx"),
        "dead Hono 5.0 matchedRoutes/routePath + shadowed local 'et' must not disable scalar fast path:\n{out}"
    );
}

#[test]
fn full_ctx_middleware_app_preserializes_static_json_and_partially_evaluates_jsx_ssr() {
    let src = r#"
        const RENDERED_JSX = Symbol("RENDERED_JSX");
        function jsxFn(t, e, r) { let n; if (!e || !("children" in e)) n = [t, e, []]; else { let o = e.children; n = Array.isArray(o) ? [t, e, o] : [t, e, [o]]; } return n.key = r, n; }
        const Badge = (p) => jsxFn("span", { class: "badge", children: p.label });
        const app = new Hono();
        app.use(async (c, next) => { await next(); c.header("X-Powered", "Alloy"); });
        app.get("/api", (c) => c.json({ ok: true, msg: "Hello" }));
        app.get("/ui", (c) => c.html(jsxFn(Badge, { label: c.req.param("x") ?? "hi" })));
        app.notFound((c) => c.json({ ok: false }, 404));
        export default app;
    "#;
    let (out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 1, "{out}");
    assert!(
        out.contains(r#"c._sj("{\"ok\":true,\"msg\":\"Hello\"}")"#)
            && out.contains(r#"c._sj("{\"ok\":false}",404)"#),
        "full-ctx c.json(<const>) must pre-serialize static JSON via c._sj:\n{out}"
    );
    assert!(
        out.contains("header(k,v,o){")
            && !out.contains("get header()")
            && out.contains("c.html(")
            && out.contains(r#"<span class=\"badge\">"#),
        "inline-only full-ctx app must emit direct prototype methods (zero getter closures) and compile JSX SSR:\n{out}"
    );
    assert!(
        !out.contains("function __ak_rh_json(") && !out.contains("function __ak_rh_html("),
        "full-ctx app must not emit unused scalar __ak_rh_json / __ak_rh_html helpers:\n{out}"
    );
}



