use crate::HonoAdapter;
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter, DiagnosticKind};
use alloyc_air::CLOUDFLARE_WORKERD_V8;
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
    let full = format!("{MOCK_HONO_RUNTIME}\n{user_code}");
    let target = CLOUDFLARE_WORKERD_V8;
    let adapter = HonoAdapter;

    // Pass 1: pre_normalize
    let normalized = {
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &full, SourceType::mjs()).parse();
        let ctx = AdapterContext {
            source: &full,
            program: &parsed.program,
            provenance: None,
            target: &target,
        };
        let norm_edits = adapter.pre_normalize(&ctx);
        if norm_edits.is_empty() {
            full
        } else {
            apply_text_edits(&full, &norm_edits)
        }
    };

    // Pass 2: transform
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &normalized, SourceType::mjs()).parse();
    let ctx = AdapterContext {
        source: &normalized,
        program: &parsed.program,
        provenance: None,
        target: &target,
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
    assert!(scalar_out.contains("if(!s&&!h)return new Response(t)"));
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
    assert!(out.contains("void 0"));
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
