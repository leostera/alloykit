use alloyc_adapter::{BundleAdapter, Diagnostic, DiagnosticKind, SourceLineIndex};
use alloyc_adapter_angular::AngularAdapter;
use alloyc_adapter_drizzle::DrizzleAdapter;
use alloyc_adapter_effect::EffectAdapter;
use alloyc_adapter_hono::HonoAdapter;
use alloyc_adapter_nextjs::NextjsAdapter;
use alloyc_adapter_react::ReactAdapter;
use alloyc_adapter_schema::SchemaAdapter;
use alloyc_adapter_solid::SolidAdapter;
use alloyc_adapter_svelte::SvelteAdapter;
use alloyc_adapter_trpc::TrpcAdapter;
use alloyc_adapter_vue::VueAdapter;
use alloyc_adapter_xstate::XStateAdapter;
use alloyc_air::target::{resolve_target_profile, OptimizePreset, GENERIC_ES_ANY};
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer::{TransformOptions, Transformer};
use serde::{Deserialize, Serialize};
use std::alloc::{alloc as std_alloc, dealloc as std_dealloc, Layout};
use std::path::Path;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmCompileRequest {
    pub code: String,
    pub file_path: Option<String>,
    pub source_map_json: Option<String>,
    pub target: Option<String>,
    pub optimize: Option<String>,
    pub enable_adapters: Option<bool>,
    pub enable_const_fold: Option<bool>,
    pub minify: Option<bool>,
    pub compute_gzip_stats: Option<bool>,
    /// Optional allow-list of adapter names (e.g. `["hono", "schema", "effect"]`).
    /// When `None`, all 12 framework adapters are enabled.
    pub adapters: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmDiagnostic {
    pub source: String,
    pub kind: &'static str,
    pub code: String,
    pub message: String,
    pub span_start: Option<u32>,
    pub span_end: Option<u32>,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmCompileStats {
    pub file: String,
    pub target: String,
    pub input_bytes: u32,
    pub output_bytes: u32,
    pub input_gzip_bytes: Option<u32>,
    pub output_gzip_bytes: Option<u32>,
    pub adapter_sites: u32,
    pub erased_packages: Vec<String>,
    pub deleted_library_statements: u32,
    pub const_fold_sites: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmCompileResponse {
    pub ok: bool,
    pub code: String,
    pub pretty: String,
    pub changed: bool,
    pub source_map: Option<String>,
    pub stats: Option<WasmCompileStats>,
    pub diagnostics: Vec<WasmDiagnostic>,
    pub error: Option<String>,
}

#[derive(Debug)]
enum StripTsError {
    Parse(String),
    Transform(String),
}

impl std::fmt::Display for StripTsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(msg) | Self::Transform(msg) => f.write_str(msg),
        }
    }
}

fn strip_ts_to_js(source: &str, file_path: &str) -> Result<(String, Option<String>), StripTsError> {
    let lower = file_path.to_ascii_lowercase();
    let is_ts = lower.ends_with(".ts") || lower.ends_with(".tsx") || lower.ends_with(".mts");
    if !is_ts {
        return Ok((source.to_string(), None));
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(file_path).unwrap_or_else(|_| SourceType::ts());
    let ret = Parser::new(&allocator, source, source_type).parse();
    if !ret.diagnostics.is_empty() {
        let msgs: Vec<String> = ret.diagnostics.iter().map(|e| e.to_string()).collect();
        return Err(StripTsError::Parse(msgs.join("\n")));
    }
    let mut program = ret.program;
    let scoping = SemanticBuilder::new().build(&program).semantic.into_scoping();
    let mut options = TransformOptions::default();
    options.typescript.only_remove_type_imports = false;
    let tr = Transformer::new(&allocator, Path::new(file_path), &options)
        .build_with_scoping(scoping, &mut program);
    if !tr.diagnostics.is_empty() {
        let msgs: Vec<String> = tr.diagnostics.iter().map(|e| e.to_string()).collect();
        return Err(StripTsError::Transform(msgs.join("\n")));
    }
    let cg = Codegen::new()
        .with_options(CodegenOptions {
            source_map_path: Some(Path::new(file_path).to_path_buf()),
            ..CodegenOptions::default()
        })
        .build(&program);
    let sm = cg.map.map(|m| m.to_json_string());
    Ok((cg.code, sm))
}

fn pretty_format_js(code: &str, file_path: &str) -> String {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if !ret.diagnostics.is_empty() {
        return code.trim().to_string();
    }
    let cg = Codegen::new()
        .with_options(CodegenOptions {
            indent_width: 2,
            ..CodegenOptions::default()
        })
        .build(&ret.program);
    let _ = file_path;
    cg.code.trim().to_string()
}

fn build_diagnostics(bundle_code: &str, diagnostics: Vec<Diagnostic>) -> Vec<WasmDiagnostic> {
    if diagnostics.is_empty() {
        return Vec::new();
    }
    let line_index = SourceLineIndex::new(bundle_code);
    diagnostics
        .into_iter()
        .map(|d| {
            let (span_start, span_end, line, col) = match d.span {
                Some((start, end)) => {
                    let pos = line_index.line_col(start);
                    (
                        Some(start as u32),
                        Some(end as u32),
                        Some(pos.line as u32),
                        Some(pos.col as u32),
                    )
                }
                None => (None, None, None, None),
            };
            let kind = match d.kind {
                DiagnosticKind::Compiled => "compiled",
                DiagnosticKind::Fallback => "fallback",
                DiagnosticKind::Warning => "warning",
            };
            WasmDiagnostic {
                source: d.source.to_string(),
                kind,
                code: d.code,
                message: d.message,
                span_start,
                span_end,
                line,
                col,
            }
        })
        .collect()
}

pub fn compile_request(req: WasmCompileRequest) -> WasmCompileResponse {
    let file_path = req.file_path.as_deref().unwrap_or("bundle.mjs");
    let target_name = req.target.as_deref().unwrap_or("cloudflare-workerd-v8");
    let opt_preset = req
        .optimize
        .as_deref()
        .and_then(OptimizePreset::parse)
        .unwrap_or(OptimizePreset::Balanced);
    let target = resolve_target_profile(target_name)
        .unwrap_or(GENERIC_ES_ANY)
        .with_optimize(opt_preset);

    let (js_code, ts_sm) = match strip_ts_to_js(&req.code, file_path) {
        Ok(pair) => pair,
        Err(err) => {
            return WasmCompileResponse {
                ok: false,
                code: req.code.clone(),
                pretty: req.code,
                changed: false,
                source_map: None,
                stats: None,
                diagnostics: Vec::new(),
                error: Some(err.to_string()),
            };
        }
    };
    let effective_sm = req.source_map_json.as_deref().or(ts_sm.as_deref());

    let schema = SchemaAdapter;
    let hono = HonoAdapter;
    let nextjs = NextjsAdapter;
    let trpc = TrpcAdapter;
    let drizzle = DrizzleAdapter;
    let xstate = XStateAdapter;
    let effect = EffectAdapter;
    let react = ReactAdapter;
    let solid = SolidAdapter;
    let svelte = SvelteAdapter;
    let angular = AngularAdapter;
    let vue = VueAdapter;

    let all_adapters: [(&str, &dyn BundleAdapter); 12] = [
        ("schema", &schema),
        ("hono", &hono),
        ("nextjs", &nextjs),
        ("trpc", &trpc),
        ("drizzle", &drizzle),
        ("xstate", &xstate),
        ("effect", &effect),
        ("react", &react),
        ("solid", &solid),
        ("svelte", &svelte),
        ("angular", &angular),
        ("vue", &vue),
    ];

    let adapters: Vec<&dyn BundleAdapter> = match &req.adapters {
        Some(allow) => all_adapters
            .into_iter()
            .filter(|(name, _)| allow.iter().any(|a| a.eq_ignore_ascii_case(name)))
            .map(|(_, a)| a)
            .collect(),
        None => all_adapters.into_iter().map(|(_, a)| a).collect(),
    };

    match compile_bundle(
        &js_code,
        &adapters,
        &CompileOptions {
            file_path,
            source_map_json: effective_sm,
            target,
            enable_adapters: req.enable_adapters.unwrap_or(true),
            enable_const_fold: req.enable_const_fold.unwrap_or(true),
            minify: req.minify.unwrap_or(false),
            compute_gzip_stats: req.compute_gzip_stats.unwrap_or(false),
        },
    ) {
        Ok(res) => {
            let diagnostics = build_diagnostics(&js_code, res.diagnostics);
            let s = res.stats;
            let changed = res.code.trim() != js_code.trim();
            let pretty = pretty_format_js(&res.code, file_path);
            WasmCompileResponse {
                ok: true,
                code: res.code,
                pretty,
                changed,
                source_map: res.source_map,
                stats: Some(WasmCompileStats {
                    file: file_path.to_string(),
                    target: target.triple.to_string(),
                    input_bytes: s.input_bytes as u32,
                    output_bytes: s.output_bytes as u32,
                    input_gzip_bytes: (s.input_gzip_bytes > 0).then_some(s.input_gzip_bytes as u32),
                    output_gzip_bytes: (s.output_gzip_bytes > 0)
                        .then_some(s.output_gzip_bytes as u32),
                    adapter_sites: s.adapter_sites as u32,
                    erased_packages: s.erased_packages,
                    deleted_library_statements: s.deleted_library_statements as u32,
                    const_fold_sites: s.const_fold_sites as u32,
                }),
                diagnostics,
                error: None,
            }
        }
        Err(err) => WasmCompileResponse {
            ok: false,
            code: req.code.clone(),
            pretty: req.code,
            changed: false,
            source_map: None,
            stats: None,
            diagnostics: Vec::new(),
            error: Some(err.to_string()),
        },
    }
}

/// Allocate `len` bytes in wasm linear memory for the JS host to write UTF-8 request JSON.
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    if len == 0 {
        return std::ptr::null_mut();
    }
    let Ok(layout) = Layout::from_size_align(len, 1) else {
        return std::ptr::null_mut();
    };
    // SAFETY: layout has non-zero size and alignment 1.
    unsafe { std_alloc(layout) }
}

/// Free memory previously allocated by `alloc` or returned by `compile_bundle_json`.
#[unsafe(no_mangle)]
pub extern "C" fn dealloc(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    if let Ok(layout) = Layout::from_size_align(len, 1) {
        // SAFETY: ptr was allocated with align 1 and size len.
        unsafe { std_dealloc(ptr, layout) };
    }
}

/// Compile a bundle from a UTF-8 JSON `WasmCompileRequest` buffer in linear memory.
/// Returns packed `(out_ptr << 32) | out_len` pointing to a UTF-8 JSON `WasmCompileResponse`.
/// The host must free the returned buffer with `dealloc(out_ptr, out_len)`.
#[unsafe(no_mangle)]
pub extern "C" fn compile_bundle_json(req_ptr: *const u8, req_len: usize) -> u64 {
    let response = if req_ptr.is_null() || req_len == 0 {
        WasmCompileResponse {
            ok: false,
            code: String::new(),
            pretty: String::new(),
            changed: false,
            source_map: None,
            stats: None,
            diagnostics: Vec::new(),
            error: Some("empty request buffer".to_string()),
        }
    } else {
        // SAFETY: host passed a valid buffer allocated via `alloc`.
        let bytes = unsafe { std::slice::from_raw_parts(req_ptr, req_len) };
        match serde_json::from_slice::<WasmCompileRequest>(bytes) {
            Ok(req) => compile_request(req),
            Err(err) => WasmCompileResponse {
                ok: false,
                code: String::new(),
                pretty: String::new(),
                changed: false,
                source_map: None,
                stats: None,
                diagnostics: Vec::new(),
                error: Some(format!("invalid request json: {err}")),
            },
        }
    };

    let json = serde_json::to_vec(&response).unwrap_or_else(|e| {
        format!("{{\"ok\":false,\"code\":\"\",\"sourceMap\":null,\"stats\":null,\"diagnostics\":[],\"error\":\"serialize error: {e}\"}}").into_bytes()
    });
    let len = json.len();
    let ptr = alloc(len);
    if ptr.is_null() {
        return 0;
    }
    // SAFETY: ptr is freshly allocated with capacity `len`.
    unsafe {
        std::ptr::copy_nonoverlapping(json.as_ptr(), ptr, len);
    }
    ((ptr as u64) << 32) | (len as u64)
}
