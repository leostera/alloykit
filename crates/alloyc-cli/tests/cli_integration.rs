use oxc_sourcemap::{OwnedSourceMap, SourceMapBuilder};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn alloyc_bin() -> &'static str {
    env!("CARGO_BIN_EXE_alloyc")
}

fn make_simple_map(file: &str, orig_src: &str, orig_content: &str, code: &str) -> String {
    let mut b = SourceMapBuilder::default();
    b.set_file(file);
    let sid = b.add_source_and_content(orig_src, orig_content);
    for (line_idx, _) in code.lines().enumerate() {
        b.add_token(line_idx as u32, 0, line_idx as u32, 0, Some(sid), None);
    }
    b.into_sourcemap().to_json_string()
}

fn sample_hono_bundle() -> String {
    let mut s = String::from(
        "var SmartRouter = class { name = \"SmartRouter\"; add() {} match() {} };\n",
    );
    for i in 0..40 {
        s.push_str(&format!(
            "function __hono_internal_helper_{i}(a, b) {{ return \"SmartRouter_\" + a + \"_\" + b + \"_{i}\"; }}\n"
        ));
    }
    s.push_str(
        r#"var HonoBase = class { notFoundHandler() {} errorHandler() {} dispatch() {} };
var Hono = class extends HonoBase { constructor() { super(); this.router = new SmartRouter(); } };
var CFG = { ver: "2.0.0", debug: false };
var app = new Hono();
app.get("/health", (c) => {
  if (CFG.debug) { return c.json({ debug: true }); }
  return c.json({ ok: true, ver: CFG.ver });
});
export default { fetch: app.fetch };
"#,
    );
    s
}

#[test]
fn cli_explain_and_diagnostics_pretty_and_json() {
    let dir = unique_temp_dir("alloyc-cli-diag");
    let in_file = dir.join("worker.mjs");
    let out_file = dir.join("worker.opt.mjs");
    fs::write(&in_file, sample_hono_bundle()).expect("write input");

    // 1. `--explain` produces human-readable compiled sites, erased packages, and byte/gzip savings
    let out_explain = Command::new(alloyc_bin())
        .args([
            in_file.to_str().expect("in"),
            "-o",
            out_file.to_str().expect("out"),
            "--explain",
        ])
        .output()
        .expect("run alloyc --explain");
    assert!(
        out_explain.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_explain.stderr)
    );
    let stderr = String::from_utf8_lossy(&out_explain.stderr);
    assert!(stderr.contains("gzip:"), "must report gzip savings:\n{stderr}");
    assert!(stderr.contains("erased=[hono]"), "must report erased packages:\n{stderr}");
    assert!(stderr.contains("diagnostics :"), "must report diagnostics summary:\n{stderr}");
    assert!(stderr.contains("[compiled] hono"), "must list hono compiled diagnostic:\n{stderr}");
    assert!(stderr.contains("[bytes "), "must include byte span for compiled site:\n{stderr}");

    // 2. `--diagnostics json` produces valid JSON report with savings + diagnostics
    let out_json = Command::new(alloyc_bin())
        .args([
            in_file.to_str().expect("in"),
            "-o",
            out_file.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc --diagnostics json");
    assert!(out_json.status.success());
    let json_str = String::from_utf8_lossy(&out_json.stderr);
    let parsed: serde_json::Value =
        serde_json::from_str(&json_str).expect("valid JSON diagnostic report");
    assert_eq!(parsed["target"], "cloudflare-workerd-v8");
    assert!(
        parsed["savings"]["bytes_saved"].as_i64().unwrap_or(0) > 0,
        "expected positive byte savings: {parsed}"
    );
    assert!(
        parsed["savings"]["gzip_bytes_saved"].as_i64().is_some(),
        "expected gzip savings field"
    );
    let diags = parsed["diagnostics"].as_array().expect("diagnostics array");
    assert!(!diags.is_empty(), "expected non-empty diagnostics");
    let hono_diag = diags
        .iter()
        .find(|d| d["source"] == "hono")
        .expect("hono diagnostic");
    assert_eq!(hono_diag["kind"], "compiled");
    assert!(hono_diag["line"].as_u64().unwrap_or(0) >= 1);
    assert!(hono_diag["col"].as_u64().unwrap_or(0) >= 1);
    assert!(hono_diag["span"].as_array().is_some_and(|a| a.len() == 2));

    let _ = fs::remove_dir_all(&dir);
}

fn write_multi_chunk_fixture(dist_dir: &Path) {
    fs::create_dir_all(dist_dir.join("chunks")).expect("chunks dir");
    fs::create_dir_all(dist_dir.join("assets")).expect("assets dir");

    let shared_js = r#"var __zod_marker = "ZOD_SENTINEL";
function makeZodString(min) {
  return { _zod: { def: { type: "string", checks: [{ _zod: { def: { check: "min_length", minimum: min } } }] } } };
}
function makeZodObject(shape) {
  return { _zod: { def: { type: "object", shape } }, safeParse(v) { return { success: true, data: v }; } };
}
var UserSchema = makeZodObject({ name: makeZodString(2) });
const API_TAG = "v9-multi";
function validateUser(input) {
  return UserSchema.safeParse(input);
}
export { API_TAG, validateUser };
"#;
    let shared_map = make_simple_map("chunks/shared.mjs", "src/shared.ts", shared_js, shared_js);
    fs::write(dist_dir.join("chunks/shared.mjs"), shared_js).expect("write shared.mjs");
    fs::write(dist_dir.join("chunks/shared.mjs.map"), shared_map).expect("write shared.mjs.map");

    let math_js = r#"const MATH_CFG = { mult: 3, dead: false };
export function triple(n) {
  if (MATH_CFG.dead) { return -999; }
  return n * MATH_CFG.mult;
}
"#;
    fs::write(dist_dir.join("chunks/math.mjs"), math_js).expect("write math.mjs");

    let index_js = r#"import { API_TAG, validateUser } from "./chunks/shared.mjs";
import { triple } from "./chunks/math.mjs";
var SmartRouter = class { name = "SmartRouter"; add() {} match() {} };
var HonoBase = class { notFoundHandler() {} errorHandler() {} dispatch() {} };
var Hono = class extends HonoBase { constructor() { super(); this.router = new SmartRouter(); } };
var app = new Hono();
app.get("/check/:name", (c) => {
  const checked = validateUser({ name: c.req.param("name") });
  return c.json({ tag: API_TAG, ok: checked.success, n: triple(7) });
});
export default { fetch: app.fetch };
"#;
    let index_map = make_simple_map("index.mjs", "src/index.ts", index_js, index_js);
    fs::write(dist_dir.join("index.mjs"), index_js).expect("write index.mjs");
    fs::write(dist_dir.join("index.mjs.map"), index_map).expect("write index.mjs.map");

    // Non-JS assets (text SVG + binary WASM header)
    fs::write(
        dist_dir.join("assets/logo.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    )
    .expect("write svg");
    fs::write(
        dist_dir.join("assets/kernel.wasm"),
        [0x00u8, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00],
    )
    .expect("write wasm");
}

#[test]
fn cli_directory_mode_parallel_preserves_cross_chunk_imports_exports_sourcemaps_and_assets() {
    let root = unique_temp_dir("alloyc-cli-multichunk");
    let dist_in = root.join("dist");
    let dist_out = root.join("dist-opt");
    write_multi_chunk_fixture(&dist_in);

    // 1. Out-of-place directory optimization: `alloyc dist -o dist-opt --diagnostics json`
    let res = Command::new(alloyc_bin())
        .args([
            dist_in.to_str().expect("in"),
            "-o",
            dist_out.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc dir mode");
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );

    let report: serde_json::Value =
        serde_json::from_slice(&res.stderr).expect("valid DirectoryReport JSON");
    assert_eq!(report["chunks_compiled"], 3);
    assert_eq!(report["assets_copied"], 2);
    let erased: Vec<&str> = report["erased_packages"]
        .as_array()
        .expect("erased array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(erased.contains(&"hono"), "expected hono erased: {erased:?}");
    assert!(erased.contains(&"zod"), "expected zod erased: {erased:?}");

    // Verify all JS chunks were optimized & cross-chunk imports/exports preserved
    let out_index = fs::read_to_string(dist_out.join("index.mjs")).expect("read out index");
    let out_shared =
        fs::read_to_string(dist_out.join("chunks/shared.mjs")).expect("read out shared");
    let out_math = fs::read_to_string(dist_out.join("chunks/math.mjs")).expect("read out math");

    assert!(!out_index.contains("SmartRouter"));
    assert!(out_index.contains("./chunks/shared.mjs"));
    assert!(out_index.contains("./chunks/math.mjs"));
    assert!(!out_shared.contains("makeZodObject"));
    assert!(!out_shared.contains("ZOD_SENTINEL"));
    assert!(out_shared.contains("validateUser"));
    assert!(out_shared.contains("API_TAG"));
    assert!(!out_math.contains("-999"), "dead branch eliminated in math chunk");
    assert!(out_math.contains("triple"));

    // Verify chained sourcemaps were emitted for chunks that had input maps
    let out_index_map =
        fs::read_to_string(dist_out.join("index.mjs.map")).expect("read out index map");
    let parsed_index_map =
        OwnedSourceMap::from_json_string(&out_index_map).expect("valid index V3 map");
    assert!(parsed_index_map
        .get_sources()
        .flatten()
        .any(|s| s == "src/index.ts"));

    let out_shared_map =
        fs::read_to_string(dist_out.join("chunks/shared.mjs.map")).expect("read out shared map");
    let parsed_shared_map =
        OwnedSourceMap::from_json_string(&out_shared_map).expect("valid shared V3 map");
    assert!(parsed_shared_map
        .get_sources()
        .flatten()
        .any(|s| s == "src/shared.ts"));

    // Verify non-JS assets copied verbatim byte-for-byte
    assert_eq!(
        fs::read_to_string(dist_out.join("assets/logo.svg")).expect("read svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>"
    );
    assert_eq!(
        fs::read(dist_out.join("assets/kernel.wasm")).expect("read wasm"),
        vec![0x00u8, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]
    );

    // Execute the optimized multi-chunk ESM bundle in Node if available to verify runtime equivalence!
    if let Ok(node_out) = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            &format!(
                "import mod from '{}'; \
                 const r1 = await mod.fetch(new Request('http://localhost/check/Ada')); \
                 const r2 = await mod.fetch(new Request('http://localhost/check/A')); \
                 console.log(JSON.stringify([await r1.json(), await r2.json()]));",
                dist_out.join("index.mjs").display()
            ),
        ])
        .output()
    {
        assert!(
            node_out.status.success(),
            "node execution of optimized multi-chunk bundle failed: {}",
            String::from_utf8_lossy(&node_out.stderr)
        );
        let stdout = String::from_utf8_lossy(&node_out.stdout);
        let vals: serde_json::Value = serde_json::from_str(stdout.trim()).expect("node JSON");
        assert_eq!(vals[0]["tag"], "v9-multi");
        assert_eq!(vals[0]["ok"], true);
        assert_eq!(vals[0]["n"], 21);
        assert_eq!(vals[1]["ok"], false);
    }

    // 2. In-place directory optimization: `alloyc dist --explain`
    let inplace_res = Command::new(alloyc_bin())
        .args([dist_in.to_str().expect("in"), "--explain"])
        .output()
        .expect("run alloyc dir in-place");
    assert!(inplace_res.status.success());
    let explain_err = String::from_utf8_lossy(&inplace_res.stderr);
    assert!(explain_err.contains("3 chunks"), "stderr:\n{explain_err}");
    assert!(explain_err.contains("chunk index.mjs"), "stderr:\n{explain_err}");
    assert_eq!(
        fs::read(dist_in.join("assets/kernel.wasm")).expect("in-place wasm untouched"),
        vec![0x00u8, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_explain_and_json_report_schema_fallback_diagnostics_with_spans_and_line_col() {
    let dir = unique_temp_dir("alloyc-cli-schema-fb");
    let in_file = dir.join("schema-mixed.mjs");
    let out_file = dir.join("schema-mixed.opt.mjs");

    // Bundle containing:
    // 1. `CompiledSchema`: straightforward Zod object -> compiles AOT (`schema.compiled`)
    // 2. `EscapedSchema`: passed to an opaque external helper -> falls back (`schema.escape.fallback`)
    // 3. `UnsupportedSchema`: unsupported Zod def type -> falls back (`schema.<reason>.fallback`)
    // Also includes a Hono app so we exercise mixed Hono + Schema diagnostics in one bundle.
    let bundle = r#"var SmartRouter = class { name = "SmartRouter"; add() {} match() {} };
var HonoBase = class { notFoundHandler() {} errorHandler() {} dispatch() {} };
var Hono = class extends HonoBase { constructor() { super(); this.router = new SmartRouter(); } };
function makeZodString(min) {
  return { _zod: { def: { type: "string", checks: [{ _zod: { def: { check: "min_length", minimum: min } } }] } } };
}
function makeZodObject(shape) {
  return { _zod: { def: { type: "object", shape } }, safeParse(v) { return { success: true, data: v }; } };
}
function makeUnsupportedZod() {
  return { _zod: { def: { type: "custom_unsupported_kind" } }, safeParse(v) { return { success: true, data: v }; } };
}
var CompiledSchema = makeZodObject({ name: makeZodString(2) });
var EscapedSchema = makeZodObject({ id: makeZodString(1) });
var UnsupportedSchema = makeUnsupportedZod();
var app = new Hono();
app.get("/ok", (c) => c.json(CompiledSchema.safeParse({ name: "Ada" })));
export function inspectRuntime(ext) {
  return [EscapedSchema.safeParse({ id: "a" }), ext(EscapedSchema), UnsupportedSchema.safeParse({})];
}
export default { fetch: app.fetch };
"#;
    fs::write(&in_file, bundle).expect("write schema-mixed.mjs");

    // 1. `--explain` pretty report shows both `[compiled]` and `[fallback]` with `line:col [bytes start..end]`
    let explain = Command::new(alloyc_bin())
        .args([
            in_file.to_str().expect("in"),
            "-o",
            out_file.to_str().expect("out"),
            "--explain",
        ])
        .output()
        .expect("run alloyc --explain");
    assert!(
        explain.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&explain.stderr)
    );
    let stderr_pretty = String::from_utf8_lossy(&explain.stderr);
    assert!(
        stderr_pretty.contains("[compiled] schema (schema.compiled)"),
        "expected schema compiled diagnostic:\n{stderr_pretty}"
    );
    assert!(
        stderr_pretty.contains("[fallback] schema (schema.escape.fallback)"),
        "expected schema.escape.fallback diagnostic:\n{stderr_pretty}"
    );
    assert!(
        stderr_pretty.contains("[compiled] hono"),
        "expected hono compiled diagnostic:\n{stderr_pretty}"
    );
    assert!(
        stderr_pretty.contains(" at ") && stderr_pretty.contains("[bytes "),
        "expected line:col and byte span in --explain:\n{stderr_pretty}"
    );

    // 2. `--diagnostics json` emits exact line/col/span for fallback & compiled sites
    let json_out = Command::new(alloyc_bin())
        .args([
            in_file.to_str().expect("in"),
            "-o",
            out_file.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc --diagnostics json");
    assert!(json_out.status.success());
    let report: serde_json::Value =
        serde_json::from_slice(&json_out.stderr).expect("valid JSON report");
    let diags = report["diagnostics"].as_array().expect("diagnostics array");

    let escape_fb = diags
        .iter()
        .find(|d| d["kind"] == "fallback" && d["code"] == "schema.escape.fallback")
        .expect("schema.escape.fallback entry in JSON diagnostics");
    // `var EscapedSchema = ...` is on line 14 (1-based)
    assert_eq!(escape_fb["source"], "schema");
    assert_eq!(escape_fb["line"], 14);
    assert!(escape_fb["col"].as_u64().unwrap_or(0) >= 1);
    assert!(escape_fb["span"].as_array().is_some_and(|a| a.len() == 2));

    let unsupported_fb = diags
        .iter()
        .find(|d| {
            d["kind"] == "fallback"
                && d["source"] == "schema"
                && d["code"] != "schema.escape.fallback"
        })
        .expect("unsupported schema fallback diagnostic in JSON");
    assert_eq!(unsupported_fb["line"], 15);
    assert!(unsupported_fb["span"].as_array().is_some_and(|a| a.len() == 2));

    // Partial erasure guard: `hono` is erased, while `zod` MUST NOT be erased because Zod schemas fell back!
    let erased: Vec<&str> = report["stats"]["erased_packages"]
        .as_array()
        .expect("erased_packages")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(erased.contains(&"hono"), "hono should be erased: {erased:?}");
    assert!(
        !erased.contains(&"zod"),
        "zod must not be erased when a Zod schema fell back: {erased:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn synthetic_vite_zod_v4_runtime(extra_helpers: usize) -> String {
    let mut s = String::from(
        r#"function $ctor(tag, init) {
  function Cls(def) {
    this._zod = { def: Object.assign({ type: def.type }, def), tag };
    init(this, def);
  }
  return Cls;
}
var eb = $ctor("ZodString", (e, t) => {
  e.min = (n) => e;
});
var Mx = $ctor("ZodObject", (e, t) => {
  e.safeParse = (v) => {
    if (!v || typeof v !== "object") return { success: false, error: new Error("obj") };
    const out = {};
    for (const k of Object.keys(t.shape)) {
      if (typeof v[k] !== "string") return { success: false, error: new Error(k) };
      out[k] = v[k];
    }
    return { success: true, data: out };
  };
  e.parse = (v) => {
    const r = e.safeParse(v);
    if (!r.success) throw r.error;
    return r.data;
  };
});
function Sg(Cls, p) {
  return new Cls({ type: "string", ...p });
}
function tb(p) {
  return Sg(eb, p);
}
function Nx(shape, p) {
  return new Mx({ type: "object", shape: shape ?? {}, ...p });
}
var __zod_global = { version: 4, tag: "ZOD_RUNTIME_SENTINEL" };
"#,
    );
    for i in 0..extra_helpers {
        s.push_str(&format!(
            "function __zod_internal_helper_{i}(x) {{ return \"$Zod_helper_{i}_\" + String(x); }}\n"
        ));
    }
    s
}

#[test]
fn cross_chunk_zod_compilation_and_dead_vendor_erasure_without_and_with_sourcemaps() {
    // Part A: Zero-sourcemap Vite/Rolldown split chunks (producer exports minified Zod v4 + app helper)
    let root = unique_temp_dir("alloyc-cross-chunk-zod");
    let dist_in = root.join("dist");
    let dist_out = root.join("dist-opt");
    fs::create_dir_all(dist_in.join("assets")).expect("assets dir");

    let mut vendor_js = synthetic_vite_zod_v4_runtime(80);
    vendor_js.push_str(
        r#"function formatBadge(name) {
  return "[" + name + "]";
}
export { tb as b, Nx as y, formatBadge as h };
"#,
    );
    let route_js = r#"import { b as j, y as F, h as badge } from "./vendor.mjs";
var UserSchema = F({ id: j(), email: j() });
export function handleUser(input) {
  const res = UserSchema.safeParse(input);
  if (!res.success) return { ok: false };
  return { ok: true, label: badge(res.data.id) };
}
"#;
    fs::write(dist_in.join("assets/vendor.mjs"), &vendor_js).expect("write vendor");
    fs::write(dist_in.join("assets/route.mjs"), route_js).expect("write route");

    let res = Command::new(alloyc_bin())
        .args([
            dist_in.to_str().expect("in"),
            "-o",
            dist_out.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc cross-chunk zod");
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&res.stderr).expect("valid DirectoryReport JSON");
    assert_eq!(report["chunks_compiled"], 2);
    assert!(
        report["adapter_sites"].as_u64().unwrap_or(0) >= 1,
        "expected cross-chunk Zod site compiled: {report}"
    );
    assert!(
        report["deleted_library_statements"].as_u64().unwrap_or(0) >= 50,
        "expected dead Zod runtime statements erased from vendor chunk: {report}"
    );
    assert!(
        report["savings"]["bytes_saved"].as_i64().unwrap_or(0) > 2000,
        "expected substantial vendor byte savings: {report}"
    );

    let out_vendor = fs::read_to_string(dist_out.join("assets/vendor.mjs")).expect("out vendor");
    let out_route = fs::read_to_string(dist_out.join("assets/route.mjs")).expect("out route");
    assert!(
        !out_vendor.contains("ZOD_RUNTIME_SENTINEL") && !out_vendor.contains("$Zod_helper_"),
        "dead Zod runtime must be erased from vendor.mjs:\n{out_vendor}"
    );
    assert!(
        out_vendor.contains("export{") && out_vendor.contains("as h"),
        "live non-Zod export `h` must survive in vendor.mjs:\n{out_vendor}"
    );
    assert!(
        !out_vendor.contains("as b") && !out_vendor.contains("as y"),
        "dead Zod exports `b` and `y` must be swept from vendor.mjs:\n{out_vendor}"
    );
    assert!(
        out_route.contains("vendor.mjs") && !out_route.contains("b as") && !out_route.contains("y as"),
        "dead Zod imports must be swept from route.mjs while keeping `h`:\n{out_route}"
    );

    if let Ok(node_out) = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            &format!(
                "import {{ handleUser }} from '{}'; \
                 console.log(JSON.stringify([handleUser({{ id: 'u1', email: 'a@b.c' }}), handleUser({{ id: 42, email: 'a@b.c' }})]));",
                dist_out.join("assets/route.mjs").display()
            ),
        ])
        .output()
    {
        assert!(
            node_out.status.success(),
            "node execution failed: {}",
            String::from_utf8_lossy(&node_out.stderr)
        );
        let vals: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&node_out.stdout).trim())
                .expect("valid JSON");
        assert_eq!(vals[0]["ok"], true);
        assert_eq!(vals[0]["label"], "[u1]");
        assert_eq!(vals[1]["ok"], false);
    }

    // Part B: With SourceMap V3 provenance (minified vendor without structural Zod markers,
    // resolved purely via SourceMap V3 `node_modules/zod/...` + `names`)
    let sm_in = root.join("dist-sm");
    let sm_out = root.join("dist-sm-opt");
    fs::create_dir_all(&sm_in).expect("sm_in dir");

    let sm_vendor = "function o(s){return{t:s}}\nfunction s(){return{t:1}}\nfunction unused_zod_internal(){return 999999}\nfunction liveUtil(x){return x+1}\nexport{o as a,s as b,liveUtil as u};\n";
    let mut smb = SourceMapBuilder::default();
    smb.set_file("vendor.mjs");
    let sid_zod = smb.add_source_and_content("node_modules/zod/v4/classic/schemas.js", "");
    let sid_app = smb.add_source_and_content("src/util.ts", "export function liveUtil(x){return x+1}\n");
    let n_obj = smb.add_name("object");
    let n_str = smb.add_name("string");
    smb.add_token(0, 0, 0, 0, Some(sid_zod), None);
    smb.add_token(0, 9, 0, 9, Some(sid_zod), Some(n_obj));
    smb.add_token(1, 0, 1, 0, Some(sid_zod), None);
    smb.add_token(1, 9, 1, 9, Some(sid_zod), Some(n_str));
    smb.add_token(2, 0, 2, 0, Some(sid_zod), None);
    smb.add_token(3, 0, 0, 0, Some(sid_app), None);
    let sm_vendor_map = smb.into_sourcemap().to_json_string();

    let sm_route = "import{a as F,b as j,u as inc}from\"./vendor.mjs\";\nvar S=F({name:j()});\nexport function run(x){const r=S.safeParse(x);return r.success?inc(1):0;}\n";
    let sm_route_map = make_simple_map("route.mjs", "src/route.ts", sm_route, sm_route);

    fs::write(sm_in.join("vendor.mjs"), sm_vendor).expect("write sm vendor");
    fs::write(sm_in.join("vendor.mjs.map"), sm_vendor_map).expect("write sm vendor map");
    fs::write(sm_in.join("route.mjs"), sm_route).expect("write sm route");
    fs::write(sm_in.join("route.mjs.map"), sm_route_map).expect("write sm route map");

    let sm_res = Command::new(alloyc_bin())
        .args([
            sm_in.to_str().expect("in"),
            "-o",
            sm_out.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc sm cross-chunk");
    assert!(
        sm_res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sm_res.stderr)
    );
    let sm_report: serde_json::Value =
        serde_json::from_slice(&sm_res.stderr).expect("valid SM JSON report");
    assert_eq!(sm_report["adapter_sites"], 1);
    let out_sm_vendor = fs::read_to_string(sm_out.join("vendor.mjs")).expect("out sm vendor");
    assert!(
        !out_sm_vendor.contains("999999"),
        "dead SourceMap-provenance Zod helper must be erased:\n{out_sm_vendor}"
    );
    assert!(
        out_sm_vendor.contains("as u"),
        "live app export `u` must remain in vendor.mjs:\n{out_sm_vendor}"
    );
    let out_sm_vendor_map =
        fs::read_to_string(sm_out.join("vendor.mjs.map")).expect("out sm vendor map");
    let parsed_vmap =
        OwnedSourceMap::from_json_string(&out_sm_vendor_map).expect("valid chained vendor map");
    assert!(
        parsed_vmap.get_sources().flatten().any(|s| s == "src/util.ts"),
        "chained vendor sourcemap must preserve src/util.ts"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cross_chunk_reexport_chain_and_namespace_imports_erase_upstream_vendor() {
    let root = unique_temp_dir("alloyc-cross-chunk-reexport");
    let dist_in = root.join("dist");
    let dist_out = root.join("dist-opt");
    fs::create_dir_all(&dist_in).expect("dist dir");

    // 3-hop chain: vendor.mjs -> barrel.mjs (re-export from) -> relay.mjs (import + export) -> consumer-named.mjs
    // Plus namespace consumer: consumer-ns.mjs (`import * as Z from "./vendor.mjs"; Z.y({ id: Z.b() })`)
    let mut vendor_js = synthetic_vite_zod_v4_runtime(60);
    vendor_js.push_str("export { Nx as y, tb as b };\n");

    let barrel_js = "export { y as obj, b as str } from \"./vendor.mjs\";\n";
    let relay_js =
        "import { obj as o, str as s } from \"./barrel.mjs\";\nexport { o as O, s as S };\n";
    let consumer_named = r#"import { O as F, S as j } from "./relay.mjs";
var TaskSchema = F({ title: j() });
export function checkTask(x) {
  return TaskSchema.safeParse(x);
}
"#;
    let consumer_ns = r#"import * as Z from "./vendor.mjs";
var ItemSchema = Z.y({ id: Z.b() });
export function checkItem(x) {
  return ItemSchema.safeParse(x);
}
"#;

    fs::write(dist_in.join("vendor.mjs"), vendor_js).expect("write vendor");
    fs::write(dist_in.join("barrel.mjs"), barrel_js).expect("write barrel");
    fs::write(dist_in.join("relay.mjs"), relay_js).expect("write relay");
    fs::write(dist_in.join("consumer-named.mjs"), consumer_named).expect("write consumer-named");
    fs::write(dist_in.join("consumer-ns.mjs"), consumer_ns).expect("write consumer-ns");

    let res = Command::new(alloyc_bin())
        .args([
            dist_in.to_str().expect("in"),
            "-o",
            dist_out.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc reexport chain");
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&res.stderr).expect("valid JSON report");
    assert_eq!(report["chunks_compiled"], 5);
    assert_eq!(
        report["adapter_sites"], 2,
        "both 3-hop named consumer and namespace consumer must compile AOT: {report}"
    );

    let out_vendor = fs::read_to_string(dist_out.join("vendor.mjs")).expect("out vendor");
    assert!(
        !out_vendor.contains("ZOD_RUNTIME_SENTINEL") && !out_vendor.contains("$Zod_helper_"),
        "dead Zod runtime in upstream vendor.mjs must be completely erased:\n{out_vendor}"
    );
    assert!(
        out_vendor.trim().is_empty(),
        "pure Zod vendor.mjs should become completely empty after Pass 3 erasure, got:\n{out_vendor}"
    );

    let out_named =
        fs::read_to_string(dist_out.join("consumer-named.mjs")).expect("out consumer-named");
    let out_ns = fs::read_to_string(dist_out.join("consumer-ns.mjs")).expect("out consumer-ns");
    assert!(
        !out_ns.contains("vendor.mjs"),
        "empty vendor bare import should be stripped from consumer-ns.mjs:\n{out_ns}"
    );
    assert!(
        out_named.contains("checkTask") && out_ns.contains("checkItem"),
        "public consumer entry exports must be preserved"
    );

    if let Ok(node_out) = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            &format!(
                "import {{ checkTask }} from '{}'; \
                 import {{ checkItem }} from '{}'; \
                 console.log(JSON.stringify([checkTask({{ title: 'ok' }}), checkTask({{ title: 1 }}), checkItem({{ id: 'x' }}), checkItem({{ id: null }})]));",
                dist_out.join("consumer-named.mjs").display(),
                dist_out.join("consumer-ns.mjs").display()
            ),
        ])
        .output()
    {
        assert!(
            node_out.status.success(),
            "node execution failed: {}",
            String::from_utf8_lossy(&node_out.stderr)
        );
        let vals: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&node_out.stdout).trim())
                .expect("valid JSON");
        assert_eq!(vals[0]["success"], true);
        assert_eq!(vals[1]["success"], false);
        assert_eq!(vals[2]["success"], true);
        assert_eq!(vals[3]["success"], false);
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cross_chunk_preserves_entry_exports_dynamic_imports_and_partial_fallbacks() {
    let root = unique_temp_dir("alloyc-cross-chunk-preserve");
    let dist_in = root.join("dist");
    let dist_out = root.join("dist-opt");
    fs::create_dir_all(&dist_in).expect("dist dir");

    let mut vendor_js = synthetic_vite_zod_v4_runtime(20);
    vendor_js.push_str(
        r#"function sharedTag() { return "live-tag"; }
export { Nx as y, tb as b, sharedTag as t };
"#,
    );

    // Consumer 1: compiles Zod AOT & drops its Zod imports cleanly.
    let route_compiled = r#"import { y as F, b as j, t as tag } from "./vendor.mjs";
var FastSchema = F({ name: j() });
export function runFast(x) {
  const r = FastSchema.safeParse(x);
  return { ok: r.success, tag: tag() };
}
"#;

    // Consumer 2: escapes its schema to an opaque external helper -> falls back to runtime Zod!
    let route_fallback = r#"import { y as F, b as j } from "./vendor.mjs";
var EscapedSchema = F({ name: j() });
export function runFallback(x, ext) {
  return [EscapedSchema.safeParse(x), ext(EscapedSchema)];
}
"#;

    // Dynamically imported lazy chunk: all exports MUST be preserved!
    let lazy_js = r#"export function LazyWidget() { return "lazy-ok"; }
"#;

    // Entry point with public unimported exports + dynamic import of lazy.mjs
    let entry_js = r#"export function publicEntryApi() { return "public-ok"; }
export async function loadLazy() {
  const mod = await import("./lazy.mjs");
  return mod.LazyWidget();
}
"#;

    fs::write(dist_in.join("vendor.mjs"), vendor_js).expect("write vendor");
    fs::write(dist_in.join("route-compiled.mjs"), route_compiled).expect("write route-compiled");
    fs::write(dist_in.join("route-fallback.mjs"), route_fallback).expect("write route-fallback");
    fs::write(dist_in.join("lazy.mjs"), lazy_js).expect("write lazy");
    fs::write(dist_in.join("entry.mjs"), entry_js).expect("write entry");

    let res = Command::new(alloyc_bin())
        .args([
            dist_in.to_str().expect("in"),
            "-o",
            dist_out.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc preserve test");
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&res.stderr).expect("valid JSON report");
    assert_eq!(report["adapter_sites"], 1);

    let out_vendor = fs::read_to_string(dist_out.join("vendor.mjs")).expect("out vendor");
    let out_fast =
        fs::read_to_string(dist_out.join("route-compiled.mjs")).expect("out route-compiled");
    let out_entry = fs::read_to_string(dist_out.join("entry.mjs")).expect("out entry");
    let out_lazy = fs::read_to_string(dist_out.join("lazy.mjs")).expect("out lazy");

    // 1. Fast consumer dropped dead Zod imports while keeping `t`
    assert!(
        !out_fast.contains("y as") && !out_fast.contains("b as") && out_fast.contains("vendor.mjs"),
        "fast route should drop unused Zod imports while keeping live `t`:\n{out_fast}"
    );
    // 2. Vendor chunk MUST preserve Zod exports & runtime because route-fallback still imports them!
    assert!(
        out_vendor.contains("as y") && out_vendor.contains("as b") && out_vendor.contains("ZodObject"),
        "vendor.mjs must preserve live Zod exports & runtime when a consumer falls back:\n{out_vendor}"
    );
    // 3. Entry-point public exports and dynamically imported chunk exports MUST be preserved!
    assert!(out_entry.contains("publicEntryApi") && out_entry.contains("loadLazy"));
    assert!(out_lazy.contains("LazyWidget"));

    if let Ok(node_out) = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            &format!(
                "import {{ runFast }} from '{}'; \
                 import {{ runFallback }} from '{}'; \
                 import {{ publicEntryApi, loadLazy }} from '{}'; \
                 const [fbRes, tag] = runFallback({{ name: 'Ada' }}, s => s._zod.def.type); \
                 console.log(JSON.stringify([runFast({{ name: 'Ada' }}), fbRes.success, tag, publicEntryApi(), await loadLazy()]));",
                dist_out.join("route-compiled.mjs").display(),
                dist_out.join("route-fallback.mjs").display(),
                dist_out.join("entry.mjs").display()
            ),
        ])
        .output()
    {
        assert!(
            node_out.status.success(),
            "node execution failed: {}",
            String::from_utf8_lossy(&node_out.stderr)
        );
        let vals: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&node_out.stdout).trim())
                .expect("valid JSON");
        assert_eq!(vals[0]["ok"], true);
        assert_eq!(vals[0]["tag"], "live-tag");
        assert_eq!(vals[1], true);
        assert_eq!(vals[2], "object");
        assert_eq!(vals[3], "public-ok");
        assert_eq!(vals[4], "lazy-ok");
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cross_chunk_shadcn_admin_real_vite_bundle_when_cached() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest_dir.join("../../.cache/bench-apps/shadcn-admin/dist"),
        manifest_dir.join("../../../main/.cache/bench-apps/shadcn-admin/dist"),
    ];
    let Some(shadcn_dist) = candidates.into_iter().find(|p| p.is_dir()) else {
        return;
    };

    let root = unique_temp_dir("alloyc-shadcn-cross-chunk");
    let dist_out = root.join("dist-opt");

    let res = Command::new(alloyc_bin())
        .args([
            shadcn_dist.to_str().expect("in"),
            "-o",
            dist_out.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc on shadcn-admin/dist");
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&res.stderr).expect("valid DirectoryReport JSON");
    assert_eq!(report["chunks_compiled"], 79);
    assert!(
        report["adapter_sites"].as_u64().unwrap_or(0) >= 1,
        "expected cross-chunk Zod compilation on shadcn-admin tasks chunk: {report}"
    );
    assert!(
        report["const_fold_sites"].as_u64().unwrap_or(0) > 0,
        "expected const-fold sites on shadcn-admin"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_compiles_nextjs_route_handler_and_reports_diagnostics() {
    let dir = unique_temp_dir("alloyc-cli-nextjs");
    let in_file = dir.join("route.mjs");
    let out_file = dir.join("route.opt.mjs");
    let bundle = r#"
import { NextResponse } from "next/server";
export function GET(req) {
  if (req.nextUrl.pathname === "/health") {
    return NextResponse.json({ ok: true, service: "edge" });
  }
  return NextResponse.next();
}
"#;
    fs::write(&in_file, bundle).expect("write nextjs input");

    let out = Command::new(alloyc_bin())
        .args([
            in_file.to_str().expect("in"),
            "-o",
            out_file.to_str().expect("out"),
            "--diagnostics",
            "json",
        ])
        .output()
        .expect("run alloyc on nextjs bundle");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("valid JSON report");
    let diags = report["diagnostics"].as_array().expect("diagnostics array");
    assert!(
        diags
            .iter()
            .any(|d| d["source"] == "nextjs" && d["kind"] == "compiled"),
        "expected nextjs compiled diagnostic: {diags:?}"
    );
    let erased: Vec<&str> = report["stats"]["erased_packages"]
        .as_array()
        .expect("erased_packages")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        erased.contains(&"next/server"),
        "expected next/server erased: {erased:?}"
    );

    let compiled_code = fs::read_to_string(&out_file).expect("read compiled nextjs output");
    assert!(!compiled_code.contains("next/server"));
    assert!(!compiled_code.contains("nextUrl"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cross_chunk_react_rollup_and_rolldown_cjs_chains() {
    let root = unique_temp_dir("alloyc-cross-chunk-react");
    let dist_in = root.join("dist");
    let dist_out = root.join("dist-opt");
    fs::create_dir_all(dist_in.join("assets")).expect("assets dir");

    // 1. Vite 5 / Rollup CJS export assignment chain (Excalidraw pattern):
    //    F5.Fragment = vJ; F5.jsx = xP; F5.jsxs = xP; _P.exports = F5;
    //    var X4 = _P.exports; const g = X4.jsx, R = X4.jsxs; export { g as j, R as s };
    let rollup_vendor = r#"
var _P = { exports: {} }, F5 = {};
var EJ = Symbol.for("react.transitional.element"), vJ = Symbol.for("react.fragment");
function xP(e, t, n) {
  var s = null;
  if (n !== void 0) s = "" + n;
  if (t.key !== void 0) s = "" + t.key;
  var p = t;
  if ("key" in t) { p = {}; for (var i in t) if (i !== "key") p[i] = t[i]; }
  var ref = p.ref;
  return { $$typeof: EJ, type: e, key: s, ref: ref !== void 0 ? ref : null, props: p };
}
F5.Fragment = vJ;
F5.jsx = xP;
F5.jsxs = xP;
_P.exports = F5;
var X4 = _P.exports;
const ae = X4.Fragment, g = X4.jsx, R = X4.jsxs;
export { g as j, R as s, ae as f };
"#;
    let rollup_page = r#"
import { j as L, s as S } from "./rollup-vendor.mjs";
export function RollupCard(props) {
  return S("section", {
    className: "card",
    children: [
      L("span", { className: "badge", children: "Static" }),
      L("h2", { children: props.title }),
    ],
  });
}
"#;

    // 2. Vite 7 / Rolldown CJS lazy thunk + multi-declarator consumer (shadcn-admin pattern):
    let rolldown_vendor = r#"
var o = (e, t) => () => (t || (e((t = { exports: {} }).exports, t), e = null), t.exports);
var f = o((e => {
  var t = Symbol.for(`react.transitional.element`);
  function n(e, n, r) {
    var i = null;
    if (r !== void 0) i = `` + r;
    if (n.key !== void 0) i = `` + n.key;
    var a = n;
    if (`key` in n) { a = {}; for (var k in n) if (k !== `key`) a[k] = n[k]; }
    var ref = a.ref;
    return { $$typeof: t, type: e, key: i, ref: ref === void 0 ? null : ref, props: a };
  }
  e.Fragment = Symbol.for(`react.fragment`), e.jsx = n, e.jsxs = n;
}));
var p = o(((e, t) => { t.exports = f(); }));
export { p as t };
"#;
    let rolldown_page = r#"
import { t } from "./rolldown-vendor.mjs";
var a = t(), Badge = ({ text }) => a.jsxs("div", {
  className: "badge",
  children: [
    a.jsx("i", { className: "dot" }),
    text,
  ],
});
export { Badge };
"#;

    fs::write(dist_in.join("assets/rollup-vendor.mjs"), rollup_vendor).expect("write rv");
    fs::write(dist_in.join("assets/rollup-page.mjs"), rollup_page).expect("write rp");
    fs::write(dist_in.join("assets/rolldown-vendor.mjs"), rolldown_vendor).expect("write dv");
    fs::write(dist_in.join("assets/rolldown-page.mjs"), rolldown_page).expect("write dp");

    let out = Command::new(alloyc_bin())
        .args([
            dist_in.to_str().expect("in"),
            "-o",
            dist_out.to_str().expect("out"),
            "--target",
            "google-chromium-v8",
            "--json",
        ])
        .output()
        .expect("run alloyc dir on cross-chunk react");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("valid JSON dir report");
    let chunks = report["chunks"].as_array().expect("chunks");
    let sites_for = |suffix: &str| -> u64 {
        chunks
            .iter()
            .find(|c| c["file"].as_str().is_some_and(|f| f.ends_with(suffix)))
            .and_then(|c| c["stats"]["adapter_sites"].as_u64())
            .unwrap_or(0)
    };
    assert!(
        sites_for("rollup-page.mjs") >= 2,
        "rollup consumer chunk must compile static VNode + fast-path JSX: {report}"
    );
    assert!(
        sites_for("rolldown-page.mjs") >= 2,
        "rolldown consumer chunk must compile static VNode + fast-path JSX: {report}"
    );

    // Verify zero runtime probe (React 19 version propagated across chunks via CrossChunkGraph!)
    let rp_out = fs::read_to_string(dist_out.join("assets/rollup-page.mjs")).unwrap();
    let dp_out = fs::read_to_string(dist_out.join("assets/rolldown-page.mjs")).unwrap();
    assert!(
        rp_out.contains("react.transitional.element"),
        "rollup consumer must use React 19 symbol directly:\n{rp_out}"
    );
    assert!(
        dp_out.contains("react.transitional.element"),
        "rolldown consumer must use React 19 symbol directly:\n{dp_out}"
    );

    // Verify 100% runtime equivalence in Node.js (including static VNode reference equality!)
    let verify_script = format!(
        r#"
import {{ RollupCard as BaseRollup }} from {in_rp};
import {{ RollupCard as OptRollup }} from {out_rp};
import {{ Badge as BaseBadge }} from {in_dp};
import {{ Badge as OptBadge }} from {out_dp};
import assert from "node:assert/strict";

const r1 = BaseRollup({{ title: "Hello" }});
const r2 = OptRollup({{ title: "Hello" }});
const r3 = OptRollup({{ title: "World" }});
assert.deepStrictEqual(r2, r1);
assert.strictEqual(r2.props.children[0], r3.props.children[0], "static span VNode must be hoisted & referentially identical");

const b1 = BaseBadge({{ text: "New" }});
const b2 = OptBadge({{ text: "New" }});
const b3 = OptBadge({{ text: "Old" }});
assert.deepStrictEqual(b2, b1);
assert.strictEqual(b2.props.children[0], b3.props.children[0], "static dot VNode must be hoisted & referentially identical");
console.log("OK");
"#,
        in_rp = serde_json::to_string(&dist_in.join("assets/rollup-page.mjs")).unwrap(),
        out_rp = serde_json::to_string(&dist_out.join("assets/rollup-page.mjs")).unwrap(),
        in_dp = serde_json::to_string(&dist_in.join("assets/rolldown-page.mjs")).unwrap(),
        out_dp = serde_json::to_string(&dist_out.join("assets/rolldown-page.mjs")).unwrap(),
    );
    let node_out = Command::new("node")
        .args(["--input-type=module", "-e", &verify_script])
        .output()
        .expect("run node verification");
    assert!(
        node_out.status.success(),
        "node parity failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&node_out.stdout),
        String::from_utf8_lossy(&node_out.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}

fn assert_original_frame(output: &Path, original: &Path) {
    let result = Command::new("node")
        .arg("--enable-source-maps")
        .arg(output)
        .output()
        .expect("node");
    assert!(!result.status.success(), "the fixture throws");
    let trace = String::from_utf8_lossy(&result.stderr).replace('\\', "/");
    let resolved = original
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    let location = format!("{}:1:1", resolved.trim_start_matches("//?/"));
    assert!(
        trace
            .lines()
            .any(|line| line.trim_start().starts_with("at ") && line.contains(&location)),
        "expected {location} in {trace}"
    );
}

#[test]
fn cli_relocates_an_explicit_map_and_escapes_the_output_link() {
    let root = unique_temp_dir("alloyc-cli-map-file");
    let input = root.join("bundle.mjs");
    let map = root.join("vendor maps/entry.map");
    let output = root.join("out/chunks/bundle #100%.mjs");
    let original = root.join("src/original.ts");
    fs::create_dir_all(map.parent().unwrap()).unwrap();
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    let code = "throw new Error('boom');";
    fs::write(&original, code).unwrap();
    fs::write(&input, code).unwrap();
    fs::write(
        &map,
        r#"{"version":3,"file":"old.mjs","sources":["original.ts"],"sourceRoot":"../src/","names":[],"mappings":"AAAA"}"#,
    )
    .unwrap();

    let result = Command::new(alloyc_bin())
        .arg(&input)
        .arg("--sourcemap")
        .arg(&map)
        .arg("--out")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let code = fs::read_to_string(&output).unwrap();
    assert!(
        code.ends_with("//# sourceMappingURL=bundle%20%23100%25.mjs.map\n"),
        "{code}"
    );
    let map: serde_json::Value =
        serde_json::from_slice(&fs::read(output.with_extension("mjs.map")).unwrap()).unwrap();
    assert_eq!(map["file"], "bundle #100%.mjs");
    assert_eq!(map["sourceRoot"], "../../vendor%20maps/../src/");
    assert_original_frame(&output, &original);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cli_directory_relocates_relative_sources_and_keeps_classic_script_maps() {
    let root = unique_temp_dir("alloyc-cli-map-dir");
    let dist = root.join("dist");
    let published = root.join("publish/chunks");
    let original = root.join("src/original.ts");
    fs::create_dir_all(&dist).unwrap();
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::write(&original, "throw new Error('boom');").unwrap();
    fs::write(
        dist.join("classic.js"),
        "function run(){throw new Error('boom')}run();\n//# sourceMappingURL=classic.js.map\n",
    )
    .unwrap();
    fs::write(
        dist.join("classic.js.map"),
        r#"{"version":3,"sources":["../src/original.ts"],"names":[],"mappings":"AAAA"}"#,
    )
    .unwrap();
    fs::write(dist.join("module.mjs"), "throw new Error('boom');").unwrap();
    fs::write(
        dist.join("module.mjs.map"),
        r#"{"version":3,"sources":["../src/original.ts","https://example.org/vendor.ts","webpack:///app.ts","/absolute.ts"],"names":[],"mappings":"AAAA"}"#,
    )
    .unwrap();

    let result = Command::new(alloyc_bin())
        .arg(&dist)
        .arg("--no-minify")
        .arg("--out")
        .arg(&published)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let classic = published.join("classic.js");
    let code = fs::read_to_string(&classic).unwrap();
    assert_eq!(code.matches("//# sourceMappingURL=").count(), 1);
    assert_original_frame(&classic, &original);
    assert_original_frame(&published.join("module.mjs"), &original);

    let map: serde_json::Value =
        serde_json::from_slice(&fs::read(published.join("module.mjs.map")).unwrap()).unwrap();
    assert!(map.get("sourceRoot").is_none());
    assert_eq!(
        map["sources"],
        serde_json::json!([
            "../../dist/../src/original.ts",
            "https://example.org/vendor.ts",
            "webpack:///app.ts",
            "/absolute.ts"
        ])
    );
    fs::remove_dir_all(root).unwrap();
}
