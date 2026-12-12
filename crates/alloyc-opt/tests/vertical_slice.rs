use alloyc_adapter::BundleAdapter;
use alloyc_adapter_hono::HonoAdapter;
use alloyc_adapter_zod::ZodAdapter;
use alloyc_opt::{compile_bundle, CompileOptions};
use alloyc_target_workerd::CLOUDFLARE_WORKERD_V8;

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

    let zod = ZodAdapter;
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
