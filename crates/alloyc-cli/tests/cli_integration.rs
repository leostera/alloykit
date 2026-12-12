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
