use alloyc_adapter::{
    AdapterContext, AdapterResult, BundleAdapter, Diagnostic, DiagnosticKind, ProvenanceError,
    SourceLineIndex,
};
use alloyc_adapter_hono::HonoAdapter;
use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::TextEdit;
use alloyc_opt::{
    compile_bundle, minify_js, minify_js_with_map, CompileError, CompileOptions, CompileStage,
};
use oxc_sourcemap::{OwnedSourceMap, SourceMapBuilder};

/// Helper: convert byte offset in `code` to 0-based `(line, col)` for SourceMap V3 lookup.
fn byte_to_zero_based_line_col(code: &str, byte_offset: usize) -> (u32, u32) {
    let idx = SourceLineIndex::new(code);
    let lc = idx.line_col(byte_offset);
    ((lc.line - 1) as u32, (lc.col - 1) as u32)
}

/// Build a realistic bundled JS string + SourceMap V3 JSON simulating `esbuild`/`Rollup` bundling
/// multiple original TypeScript files (`node_modules/hono/dist/hono.js`, `src/config.ts`,
/// `src/user-helpers.ts`, `src/worker.ts`) with `sourcesContent` and `names`.
fn build_realistic_ts_bundle_and_map() -> (String, String) {
    let hono_ts = "\
export class SmartRouter { name = 'SmartRouter'; add() {} match() {} }
export class HonoBase { notFoundHandler() {} errorHandler() {} dispatch() {} }
export class Hono extends HonoBase { constructor(o = {}) { super(o); this.router = new SmartRouter(); } }
";
    let config_ts = "\
export const APP_CFG = {
  version: '4.2.0',
  enableDebug: false,
  roles: ['admin', 'member'],
};
";
    let helpers_ts = "\
// line 0: header comment
// line 1: helper module
export function formatGreeting(name: string): string {
  return 'hello:' + name;
}
export function computeChecksum(seed: number): number {
  return (seed * 31 + 7) >>> 0;
}
";
    let worker_ts = "\
import { Hono } from 'hono';
import { APP_CFG } from './config';
import { formatGreeting, computeChecksum } from './user-helpers';

const app = new Hono();
app.get('/greet/:name', (c) => {
  if (APP_CFG.enableDebug) { return c.json({ debug: true }); }
  const who = c.req.param('name');
  return c.json({ msg: formatGreeting(who), ver: APP_CFG.version, sum: computeChecksum(9) });
});
export default { fetch: app.fetch };
";

    let mut builder = SourceMapBuilder::default();
    builder.set_file("bundle.mjs");
    let sid_hono = builder.add_source_and_content("node_modules/hono/dist/hono.js", hono_ts);
    let sid_cfg = builder.add_source_and_content("src/config.ts", config_ts);
    let sid_helpers = builder.add_source_and_content("src/user-helpers.ts", helpers_ts);
    let sid_worker = builder.add_source_and_content("src/worker.ts", worker_ts);

    let nid_greeting = builder.add_name("formatGreeting");
    let nid_checksum = builder.add_name("computeChecksum");
    let nid_cfg = builder.add_name("APP_CFG");

    // Construct bundled JS line-by-line while recording accurate VLQ tokens.
    let mut lines: Vec<&str> = Vec::new();

    // 40 lines of dead Hono library code BEFORE user code (will be erased!)
    let mut push_line = |text: &'static str, src_id: u32, src_line: u32, name_id: Option<u32>| {
        let dst_line = lines.len() as u32;
        lines.push(text);
        builder.add_token(dst_line, 0, src_line, 0, Some(src_id), name_id);
        if let Some(pos) = text.find("return ") {
            builder.add_token(
                dst_line,
                pos as u32,
                src_line,
                2,
                Some(src_id),
                name_id,
            );
        }
    };

    push_line("var SmartRouter = class { name = \"SmartRouter\"; add() {} match() {} };", sid_hono, 0, None);
    for _ in 0..35 {
        push_line("var __hono_pad_helper = () => \"SmartRouter\";", sid_hono, 0, None);
    }
    push_line("var HonoBase = class { notFoundHandler() {} errorHandler() {} dispatch() {} };", sid_hono, 1, None);
    push_line("var Hono = class extends HonoBase { constructor(o = {}) { super(o); this.router = new SmartRouter(); } };", sid_hono, 2, None);

    // Config from src/config.ts
    push_line("var APP_CFG = { version: \"4.2.0\", enableDebug: false, roles: [\"admin\", \"member\"] };", sid_cfg, 0, Some(nid_cfg));

    // User helpers from src/user-helpers.ts (original TS lines 2..7)
    push_line("export function formatGreeting(name) {", sid_helpers, 2, Some(nid_greeting));
    push_line("  return \"hello:\" + name;", sid_helpers, 3, Some(nid_greeting));
    push_line("}", sid_helpers, 4, None);
    push_line("export function computeChecksum(seed) {", sid_helpers, 5, Some(nid_checksum));
    push_line("  return (seed * 31 + 7) >>> 0;", sid_helpers, 6, Some(nid_checksum));
    push_line("}", sid_helpers, 7, None);

    // Worker routes from src/worker.ts (original TS lines 4..10)
    push_line("var app = new Hono();", sid_worker, 4, None);
    push_line("app.get(\"/greet/:name\", (c) => {", sid_worker, 5, None);
    push_line("  if (APP_CFG.enableDebug) { return c.json({ debug: true }); }", sid_worker, 6, None);
    push_line("  const who = c.req.param(\"name\");", sid_worker, 7, None);
    push_line("  return c.json({ msg: formatGreeting(who), ver: APP_CFG.version, sum: computeChecksum(9) });", sid_worker, 8, None);
    push_line("});", sid_worker, 9, None);
    push_line("var def = { fetch: app.fetch };", sid_worker, 10, None);
    push_line("export { def as default };", sid_worker, 10, None);

    let bundle_code = format!("{}\n", lines.join("\n"));
    let map_json = builder.into_sourcemap().to_json_string();
    (bundle_code, map_json)
}

#[test]
fn sourcemap_v3_chaining_preserves_original_ts_locations_after_erasure_const_fold_and_minify() {
    let (bundle_code, bundle_map) = build_realistic_ts_bundle_and_map();
    let hono = HonoAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&hono];

    let res = compile_bundle(
        &bundle_code,
        &adapters,
        &CompileOptions {
            file_path: "dist/worker.mjs",
            source_map_json: Some(&bundle_map),
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: true,
        },
    )
    .expect("compile_bundle with sourcemap should succeed");

    assert!(!res.code.contains("SmartRouter"), "Hono should be erased");
    assert!(res.stats.deleted_library_statements >= 30, "dead library padding should be erased");
    assert!(res.stats.const_fold_sites >= 2, "APP_CFG should be folded");

    let out_map_json = res.source_map.expect("chained sourcemap must be emitted");
    let out_map = OwnedSourceMap::from_json_string(&out_map_json)
        .expect("chained sourcemap must be valid V3 JSON");

    // 1. Original TS sources & sourcesContent & names must be preserved
    let sources: Vec<&str> = out_map.get_sources().flatten().collect();
    assert!(sources.contains(&"src/user-helpers.ts"));
    assert!(sources.contains(&"src/worker.ts"));
    assert!(sources.contains(&"src/config.ts"));
    let helper_src_idx = sources
        .iter()
        .position(|s| *s == "src/user-helpers.ts")
        .expect("src/user-helpers.ts index") as u32;
    let helper_content = out_map
        .get_source_content(helper_src_idx)
        .expect("sourcesContent preserved");
    assert!(
        helper_content.contains("export function formatGreeting(name: string): string"),
        "original TS sourcesContent must be intact"
    );
    let names: Vec<&str> = out_map.get_names().collect();
    assert!(names.contains(&"formatGreeting"));
    assert!(names.contains(&"computeChecksum"));

    // 2. Lookup `formatGreeting` and `computeChecksum` in the minified output!
    // Even though 35+ lines of Hono were erased ABOVE them, EditOffsetChain must map them
    // back to `src/user-helpers.ts` lines 2..7 (NOT shifted into `node_modules/hono/dist/hono.js`).
    let lookup = out_map.generate_lookup_table();

    let greet_pos = res
        .code
        .find("function formatGreeting")
        .expect("exported function formatGreeting present in output");
    let (g_line, g_col) = byte_to_zero_based_line_col(&res.code, greet_pos);
    let g_tok = out_map
        .lookup_token(&lookup, g_line, g_col)
        .expect("formatGreeting token should resolve");
    let g_src = g_tok
        .get_source_id()
        .and_then(|id| out_map.get_source(id))
        .expect("source path for formatGreeting");
    assert_eq!(g_src, "src/user-helpers.ts", "formatGreeting must map to original TS file");
    assert_eq!(g_tok.get_src_line(), 2, "formatGreeting must map to original TS line 2");

    let hello_pos = res
        .code
        .find("hello:")
        .expect("hello: literal present in output");
    let (h_line, h_col) = byte_to_zero_based_line_col(&res.code, hello_pos);
    let h_tok = out_map
        .lookup_token(&lookup, h_line, h_col)
        .expect("hello literal token should resolve");
    let h_src = h_tok
        .get_source_id()
        .and_then(|id| out_map.get_source(id))
        .expect("source path for hello literal");
    assert_eq!(h_src, "src/user-helpers.ts");
    assert_eq!(h_tok.get_src_line(), 3, "hello literal must map to original TS line 3");

    let csum_pos = res
        .code
        .find("function computeChecksum")
        .expect("exported function computeChecksum present in output");
    let (c_line, c_col) = byte_to_zero_based_line_col(&res.code, csum_pos);
    let c_tok = out_map
        .lookup_token(&lookup, c_line, c_col)
        .expect("computeChecksum token should resolve");
    let c_src = c_tok
        .get_source_id()
        .and_then(|id| out_map.get_source(id))
        .expect("source path for computeChecksum");
    assert_eq!(c_src, "src/user-helpers.ts");
    assert_eq!(c_tok.get_src_line(), 5, "computeChecksum must map to original TS line 5");
}

#[test]
fn sourcemap_v3_multi_pass_chaining_across_two_alloyc_invocations() {
    let (bundle_code, bundle_map) = build_realistic_ts_bundle_and_map();
    let hono = HonoAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&hono];

    // Pass 1: adapters + erasure + const-fold WITHOUT minification
    let pass1 = compile_bundle(
        &bundle_code,
        &adapters,
        &CompileOptions {
            file_path: "dist/worker.pass1.mjs",
            source_map_json: Some(&bundle_map),
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: false,
            compute_gzip_stats: false,
        },
    )
    .expect("pass 1 should succeed");
    let pass1_map = pass1.source_map.expect("pass 1 map");

    // Pass 2: minification + mangling chaining onto pass 1's map
    let pass2 = compile_bundle(
        &pass1.code,
        &[],
        &CompileOptions {
            file_path: "dist/worker.final.mjs",
            source_map_json: Some(&pass1_map),
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: false,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("pass 2 should succeed");

    let final_map_json = pass2.source_map.expect("pass 2 map");
    let final_map = OwnedSourceMap::from_json_string(&final_map_json)
        .expect("double-chained map must parse cleanly");
    let lookup = final_map.generate_lookup_table();

    let csum_pos = pass2
        .code
        .find("function computeChecksum")
        .expect("function computeChecksum present after pass 2");
    let (line, col) = byte_to_zero_based_line_col(&pass2.code, csum_pos);
    let tok = final_map
        .lookup_token(&lookup, line, col)
        .expect("token after double chaining");
    let src = tok
        .get_source_id()
        .and_then(|id| final_map.get_source(id))
        .expect("original source preserved across two passes");
    assert_eq!(src, "src/user-helpers.ts");
    assert_eq!(tok.get_src_line(), 5);
}

#[test]
fn typed_errors_for_invalid_sourcemap_and_syntax() {
    // 1. Invalid source map in compile_bundle -> CompileError::Provenance(ProvenanceError::SourceMapParse)
    let err = compile_bundle(
        "export const x = 1;",
        &[],
        &CompileOptions {
            file_path: "bad.mjs",
            source_map_json: Some("not-json"),
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: false,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect_err("invalid map should error");
    assert!(matches!(
        err,
        CompileError::Provenance(ProvenanceError::SourceMapParse(_))
    ));

    // 2. Invalid JS syntax in minify_js -> CompileError::Parse with typed OxcDiagnostic source
    let parse_err = minify_js("export const = ;", true).expect_err("invalid JS should error");
    assert!(matches!(
        parse_err,
        CompileError::Parse {
            stage: CompileStage::Minify,
            ..
        }
    ));
    assert!(std::error::Error::source(&parse_err).is_some());

    let parse_err_no_mangle =
        minify_js("export const = ;", false).expect_err("invalid JS should error");
    assert!(matches!(
        parse_err_no_mangle,
        CompileError::Parse {
            stage: CompileStage::Minify,
            ..
        }
    ));
    assert!(std::error::Error::source(&parse_err_no_mangle).is_some());

    // 3. Invalid source map directly in minify_js_with_map -> CompileError::SourceMapParse
    let map_err = minify_js_with_map("export const x = 1;", "a.mjs", true, Some("{bad"))
        .expect_err("invalid map should error");
    assert!(matches!(map_err, CompileError::SourceMapParse(_)));
}

/// Mock adapter pair verifying that diagnostic spans emitted by a second adapter are remapped
/// back through earlier edits to the original input bundle offsets.
struct PrefixDeletingAdapter;
impl BundleAdapter for PrefixDeletingAdapter {
    fn name(&self) -> &'static str {
        "prefix_strip"
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        if let Some(end) = ctx.source.find('\n') {
            let mut res = AdapterResult {
                edits: vec![TextEdit::delete(0, end + 1)],
                compiled_sites: 1,
                ..AdapterResult::default()
            };
            res.diagnostics.push(Diagnostic::compiled(
                "prefix_strip",
                "prefix.removed",
                "removed header line",
                Some((0, end)),
            ));
            res
        } else {
            AdapterResult::default()
        }
    }
}

struct FallbackReportingAdapter;
impl BundleAdapter for FallbackReportingAdapter {
    fn name(&self) -> &'static str {
        "custom_fw"
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let mut res = AdapterResult::default();
        if let Some(pos) = ctx.source.find("dynamicTarget()") {
            res.diagnostics.push(Diagnostic::fallback(
                "custom_fw",
                "custom_fw.dynamic_call",
                "dynamic target cannot be specialized AOT",
                Some((pos, pos + "dynamicTarget()".len())),
            ));
            res.diagnostics.push(Diagnostic::warning(
                "custom_fw",
                "custom_fw.partial",
                "kept fallback runtime",
                None,
            ));
        }
        res
    }
}

#[test]
fn diagnostics_flow_through_pipeline_and_remap_spans_to_original_input() {
    let input = "const DEAD_BANNER = 'remove me';\nexport function entry() {\n  return dynamicTarget();\n}\n";
    let orig_pos = input
        .find("dynamicTarget()")
        .expect("dynamicTarget present");

    let a1 = PrefixDeletingAdapter;
    let a2 = FallbackReportingAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&a1, &a2];

    let res = compile_bundle(
        input,
        &adapters,
        &CompileOptions {
            file_path: "entry.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: false,
            minify: false,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed");

    let fb = res
        .diagnostics
        .iter()
        .find(|d| d.kind == DiagnosticKind::Fallback)
        .expect("fallback diagnostic present");
    assert_eq!(fb.source, "custom_fw");
    assert_eq!(fb.code, "custom_fw.dynamic_call");
    assert_eq!(
        fb.span,
        Some((orig_pos, orig_pos + "dynamicTarget()".len())),
        "fallback byte span must remap back to original input bundle coordinates"
    );

    let line_idx = SourceLineIndex::new(input);
    let lc = line_idx.line_col(fb.span.expect("span").0);
    assert_eq!(lc.line, 3);
    assert_eq!(lc.col, 10);

    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.code == "custom_fw.partial"));
}

#[test]
fn cross_chunk_exports_and_imports_survive_erasure_and_const_fold() {
    let chunk = r#"
import { externalDep } from "./dep.mjs";
var SmartRouter = class { name = "SmartRouter"; add() {} match() {} };
var HonoBase = class { notFoundHandler() {} errorHandler() {} dispatch() {} };
var Hono = class extends HonoBase { constructor() { super(); this.router = new SmartRouter(); } };
function pureSharedHelper(x) {
  return externalDep(x) + 1;
}
const SHARED_OBJ = { count: 1 };
var app = new Hono();
app.get("/ping", (c) => c.text("pong"));
export { pureSharedHelper as sharedHelper, SHARED_OBJ };
export default { fetch: app.fetch };
"#;
    let hono = HonoAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&hono];
    let res = compile_bundle(
        chunk,
        &adapters,
        &CompileOptions {
            file_path: "chunks/routes.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("chunk compile should succeed");

    assert!(!res.code.contains("SmartRouter"), "Hono must still be erased");
    assert!(res.code.contains("./dep.mjs"), "cross-chunk import must survive");
    assert!(
        res.code.contains("sharedHelper"),
        "renamed pure export must survive erasure & minification"
    );
    assert!(
        res.code.contains("SHARED_OBJ"),
        "exported shared object must survive"
    );
}

#[test]
fn sourcemap_preserves_mangled_names_and_folded_if_branch_lines() {
    let ts_bundle = "function computeAnswer(x) {\n  if (x === 42) {\n    throw new Error(\"boom\");\n  }\n  return x * 2;\n}\nexport function run() {\n  return computeAnswer(42);\n}\n";
    let in_map = serde_json::json!({
        "version": 3,
        "sources": ["worker.ts"],
        "sourcesContent": [ts_bundle],
        "names": [],
        "mappings": "AAAA;AACA;AACA,IAAI,MAAM,IAAI,MAAM;AACpB;AACA;AACA;AACA;AACA"
    }).to_string();
    let res = compile_bundle(
        ts_bundle,
        &[],
        &CompileOptions {
            file_path: "worker.mjs",
            source_map_json: Some(&in_map),
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .expect("compile should succeed");
    let map_json = res.source_map.expect("must emit chained source map");
    assert!(
        map_json.contains("\"computeAnswer\""),
        "composed sourcemap must intern pre-mangle identifier names from gen_map when input map had empty names:\n{map_json}"
    );
    let parsed_map = oxc_sourcemap::SourceMap::from_json_string(&map_json).expect("valid map");
    let has_line_3_throw = parsed_map
        .get_tokens()
        .any(|t| t.get_src_line() == 2);
    assert!(
        has_line_3_throw,
        "folded if-branch must preserve line 3 (0-indexed 2) mapping on throw statement:\n{map_json}"
    );
}

#[test]
fn browser_and_generic_gzip_cost_guard_prevents_bloat_preserves_maps_and_keeps_worker_cli_distinct() {
    use alloyc_air::{GOOGLE_CHROMIUM_V8, NODEJS_NODE_V8};
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    fn gz_len(s: &str) -> usize {
        let mut e = GzEncoder::new(Vec::new(), Compression::default());
        e.write_all(s.as_bytes()).unwrap();
        e.finish().unwrap().len()
    }

    let minified_chunk = "export function p(a,b){return a.filter(x=>x>0).map(x=>x+b).filter(x=>x<99)}";
    let in_map = serde_json::json!({
        "version": 3,
        "sources": ["app.ts"],
        "sourcesContent": [minified_chunk],
        "names": ["p"],
        "mappings": "AAAA"
    }).to_string();

    let browser_res = compile_bundle(
        minified_chunk,
        &[],
        &CompileOptions {
            file_path: "app.js",
            source_map_json: Some(&in_map),
            target: GOOGLE_CHROMIUM_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: true,
        },
    )
    .expect("browser compile should succeed");
    assert!(
        gz_len(&browser_res.code) <= gz_len(minified_chunk),
        "browser target must never regress gzip size ({} > {}):\n{}",
        gz_len(&browser_res.code),
        gz_len(minified_chunk),
        browser_res.code
    );
    let b_map = browser_res.source_map.expect("browser fallback must preserve valid source map");
    let parsed_b_map = oxc_sourcemap::SourceMap::from_json_string(&b_map).expect("valid V3 map");
    assert_eq!(parsed_b_map.get_source(0), Some("app.ts"));

    for target in [CLOUDFLARE_WORKERD_V8, NODEJS_NODE_V8] {
        let srv_res = compile_bundle(
            minified_chunk,
            &[],
            &CompileOptions {
                file_path: "srv.mjs",
                source_map_json: None,
                target,
                enable_adapters: true,
                enable_const_fold: true,
                minify: true,
                compute_gzip_stats: false,
            },
        )
        .expect("server/worker compile should succeed");
        assert!(
            srv_res.code.contains("Array.isArray"),
            "distinct target {} must keep hot-loop deforest active in Balanced mode:\n{}",
            target.triple,
            srv_res.code
        );
    }
}
