use alloyc_adapter::BundleAdapter;
use alloyc_adapter_hono::HonoAdapter;
use alloyc_adapter_schema::SchemaAdapter;
use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
use alloyc_opt::{compile_bundle, CompileOptions};

#[test]
fn vertical_slice_erases_hono_and_folds_consts_on_workerd() {
    let bundled = r#"
var SmartRouter = class { name = "SmartRouter"; add() {} match() {} };
var HonoBase = class {
  notFoundHandler() {}
  errorHandler() {}
  dispatch() {}
  route(path, app) { return app.routes; }
};
var Hono = class extends HonoBase {
  constructor(o = {}) { super(o); this.router = new SmartRouter(); }
};
var CONFIG = { version: "3.1.0", enableDebug: false, allowedRoles: ["admin", "viewer"] };
var app = new Hono();
app.get("/health", (c) => {
  if (CONFIG.enableDebug) { return c.json({ debug: true }); }
  return c.json({ ok: true, version: CONFIG.version });
});
app.get("/users/:id", (c) => {
  const id = c.req.param("id");
  const role = c.req.query("role") ?? "viewer";
  const allowed = CONFIG.allowedRoles.includes(role);
  return c.json({ id, role, allowed });
});
var def = { fetch: app.fetch };
export { def as default };
"#;

    let hono = HonoAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&hono];
    let res = compile_bundle(
        bundled,
        &adapters,
        &CompileOptions {
            file_path: "worker.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");

    assert_eq!(res.stats.adapter_sites, 1);
    assert_eq!(res.stats.erased_packages, vec!["hono".to_string()]);
    assert!(res.stats.const_fold_sites >= 3);
    assert!(!res.code.contains("SmartRouter"), "SmartRouter should be erased");
    assert!(!res.code.contains("HonoBase"), "HonoBase should be erased");
    assert!(!res.code.contains("enableDebug"), "dead branch should be eliminated");
    assert!(res.code.contains("3.1.0"), "CONFIG.version should be folded");
    assert!(res.code.contains("application/json"), "workerd JSON runtime should be emitted");
}

#[test]
fn vertical_slice_quickjs_compiles_and_erases_zod() {
    let bundled = r#"
var __zod_marker = "ZOD_RUNTIME_SENTINEL";
function makeZodString(min) {
  return { _zod: { def: { type: "string", checks: [{ _zod: { def: { check: "min_length", minimum: min } } }] } } };
}
function makeZodObject(shape) {
  return { _zod: { def: { type: "object", shape } }, safeParse(v) { return { success: true, data: v }; } };
}
var UserSchema = makeZodObject({ name: makeZodString(2) });
export function validateUser(input) {
  return UserSchema.safeParse(input);
}
"#;

    let zod = SchemaAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&zod];
    let res = compile_bundle(
        bundled,
        &adapters,
        &CompileOptions {
            file_path: "worker.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle with QuickJS ZodAdapter should succeed");

    assert_eq!(res.stats.adapter_sites, 1);
    assert_eq!(res.stats.erased_packages, vec!["zod".to_string()]);
    assert!(!res.code.contains("makeZodObject"), "Zod builder should be erased");
    assert!(!res.code.contains("ZOD_RUNTIME_SENTINEL"), "dead Zod sentinel should be erased");
    assert!(res.code.contains("Too small"), "compiled min-length check should be emitted");
    assert!(res.code.contains("~standard"), "Standard Schema v1 wrapper should be emitted");
}

#[test]
fn vertical_slice_hono_middleware_zvalidator_subrouter_and_sentry() {
    let bundled = r#"
class SmartRouter { name = "SmartRouter"; }
class HonoBase {
  constructor() { this.router = new SmartRouter(); this.notFoundHandler = () => {}; this.errorHandler = () => {}; }
  dispatch() {}
  get() { return this; }
  post() { return this; }
  use() { return this; }
  route() { return this; }
  onError() { return this; }
}
class Hono extends HonoBase {}
class HonoRequest { body() { return parseBody(this); } }
function parseBody(r) { return r instanceof HonoRequest ? {} : null; }
export class HTTPException extends Error { constructor(status) { super(String(status)); this.status = status; } }

function honoValidator(t, cb) {
  return async (c, next) => {
    const r = await cb(c);
    if (r instanceof Response) return r;
    c.req.addValidatedData(t, r);
    return next();
  };
}
function zValidator(target, schema) { return honoValidator(target, (c) => schema.safeParse(c)); }

function zString(min) {
  return { _zod: { def: { type: "string", checks: [{ _zod: { def: { check: "min_length", minimum: min } } }] } } };
}
function zPipeId(inner) {
  return { _zod: { def: { type: "pipe", in: inner, out: { _zod: { def: { type: "transform", transform: (v) => v } } } } } };
}
function zObject(shape) {
  return { _zod: { def: { type: "object", shape } }, safeParse(v) { return { success: true, data: v }; } };
}

const CreateUser = zObject({ name: zPipeId(zString(2)) });

function createLeaf() {
  const s = new Hono();
  s.get("/ping", (c) => c.text("pong"));
  return s;
}

const sub = new Hono();
sub.onError((err, c) => c.json({ subErr: err.message }, 500));
sub.post("/users", zValidator("json", CreateUser), (c) => c.json({ ok: true, u: c.req.valid("json") }));
sub.route("/leaf", createLeaf());

const app = new Hono();
app.use("*", async (c, next) => { c.header("x-powered-by", "alloykit"); await next(); });
app.route("/api", sub);

const Sentry = { withSentry: (opts, handler) => handler };
export default Sentry.withSentry(() => ({}), app);
"#;

    let zod = SchemaAdapter;
    let hono = HonoAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&zod, &hono];
    let res = compile_bundle(
        bundled,
        &adapters,
        &CompileOptions {
            file_path: "worker.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");

    assert!(res.stats.adapter_sites >= 2, "expected both Zod + Hono sites compiled");
    assert!(!res.code.contains("SmartRouter"), "SmartRouter should be erased");
    assert!(!res.code.contains("HonoBase"), "HonoBase should be erased");
    assert!(!res.code.contains("HonoRequest"), "dead HonoRequest<->parseBody cycle should be erased");
    assert!(!res.code.contains("function parseBody"), "dead top-level parseBody cycle should be erased");
    assert!(res.code.contains("HTTPException"), "exported HTTPException must survive");
    assert!(res.code.contains("/api/users"), "flattened sub-router route should be present");
    assert!(res.code.contains("/api/leaf/ping"), "flattened factory sub-router route should be present");
    assert!(res.code.contains("Too small"), "compiled branded Zod schema should be inlined");
}

#[test]
fn vertical_slice_valibot_path_items_and_zod_compile() {
    let bundled = r#"
const z = {
  compile(schema) { return new Function("v", "return v"); }
};
const BrandedSchema = {
  _zod: { def: { type: "object", shape: { id: { _zod: { def: { type: "string", checks: [{ _zod: { def: { check: "min_length", minimum: 3 } } }] } } } } } }
};
export const fastCheck = z.compile(BrandedSchema, { strict: true });

const ValiUser = {
  kind: "schema",
  type: "object",
  "~run"(d) { return d; },
  entries: {
    email: { kind: "schema", type: "string", pipe: [{ kind: "schema", type: "string" }, { type: "email" }] }
  }
};
export function checkVali(x) { return ValiUser.safeParse(x); }
"#;

    let zod = SchemaAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&zod];
    let res = compile_bundle(
        bundled,
        &adapters,
        &CompileOptions {
            file_path: "worker.mjs",
            source_map_json: None,
            target: alloyc_air::resolve_target_profile("oven-bun-jsc").unwrap(),
            enable_adapters: true,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");

    assert_eq!(res.target.triple, "oven-bun-jsc");
    assert!(!res.code.contains("new Function"), "z.compile should eliminate runtime new Function()");
    assert!(
        res.code.contains("origin:\"value\"")
            || res.code.contains("origin:'value'")
            || res.code.contains("origin:`value`"),
        "Valibot issues must emit PathItem[] objects, got:\n{}",
        res.code
    );
}

#[test]
fn vertical_slice_static_zod_direct_factories_rolldown_bun() {
    // Minified Rolldown/Bun tree-shaken Zod v4 direct factories (backtick literals + !0/!1).
    // P() throws at runtime so this test ONLY passes if static_zod.rs extracts the schema purely
    // from the Oxc AST with ZERO QuickJS fallback!
    let bundled = r#"
function P(name, init) { throw new Error("QuickJS fallback must not run for " + name); }
const ps = /* @__PURE__ */ P(`ZodString`, (e, t) => {});
const Rs = /* @__PURE__ */ P(`ZodNumber`, (e, t) => {});
const Js = /* @__PURE__ */ P(`ZodObject`, (e, t) => {});
const ec = /* @__PURE__ */ P(`ZodEnum`, (e, t) => {});
function ia(e, t) { return new e({ type: `string`, ...t }); }
function ja(e, t) { return new e({ type: `number`, checks: [], ...t }); }
function ms(e) { return ia(ps, e); }
function zs(e) { return ja(Rs, e); }
function Ys(e, t) { let n = { type: `object`, shape: e ?? {} }; return new Js(n); }
function tc(e, t) { let n = Array.isArray(e) ? Object.fromEntries(e.map((x) => [x, x])) : e; return new ec({ type: `enum`, entries: n }); }
const UserSchema = Ys({
  name: ms().min(2).max(64),
  age: zs().int().min(18),
  role: tc([`admin`, `viewer`]).default(`viewer`),
});
export function validate(x) { return UserSchema.safeParse(x); }
"#;

    let zod = SchemaAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&zod];
    let res = compile_bundle(
        bundled,
        &adapters,
        &CompileOptions {
            file_path: "rolldown.min.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");

    assert_eq!(res.stats.adapter_sites, 1);
    assert_eq!(res.stats.erased_packages, vec!["zod".to_string()]);
    assert!(
        !res.code.contains("QuickJS fallback"),
        "Zod runtime should be erased, got:\n{}",
        res.code
    );
    assert!(
        res.code.contains("viewer"),
        "default value `viewer` should be lowered, got:\n{}",
        res.code
    );
}
