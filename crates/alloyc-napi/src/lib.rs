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
use alloyc_opt::{compile_bundle, CompileOptions, CompileStats, CompileTimings};
use napi::Result;
use napi_derive::napi;

#[napi(object)]
#[derive(Debug, Default)]
pub struct NapiCompileOptions {
    pub file_path: Option<String>,
    pub source_map_json: Option<String>,
    pub target: Option<String>,
    pub optimize: Option<String>,
    pub enable_adapters: Option<bool>,
    pub enable_const_fold: Option<bool>,
    pub minify: Option<bool>,
    pub compute_gzip_stats: Option<bool>,
}

#[napi(object)]
#[derive(Debug)]
pub struct NapiCompileStats {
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
    pub total_ms: f64,
    pub parse_ms: f64,
    pub provenance_ms: f64,
    pub adapters_ms: f64,
    pub erase_ms: f64,
    pub const_fold_ms: f64,
    pub minify_ms: f64,
}

#[napi(string_enum = "lowercase")]
#[derive(Debug, PartialEq, Eq)]
pub enum NapiDiagnosticKind {
    Compiled,
    Fallback,
    Warning,
}

impl From<DiagnosticKind> for NapiDiagnosticKind {
    fn from(kind: DiagnosticKind) -> Self {
        match kind {
            DiagnosticKind::Compiled => Self::Compiled,
            DiagnosticKind::Fallback => Self::Fallback,
            DiagnosticKind::Warning => Self::Warning,
        }
    }
}

#[napi(object)]
#[derive(Debug)]
pub struct NapiDiagnostic {
    pub source: String,
    pub kind: NapiDiagnosticKind,
    pub code: String,
    pub message: String,
    pub span_start: Option<u32>,
    pub span_end: Option<u32>,
    /// 1-based line number in the input bundle when `span_start` is present.
    pub line: Option<u32>,
    /// 1-based column number in the input bundle when `span_start` is present.
    pub col: Option<u32>,
}

#[napi(object)]
#[derive(Debug)]
pub struct NapiCompileResult {
    pub code: String,
    pub source_map: Option<String>,
    pub stats: NapiCompileStats,
    pub diagnostics: Vec<NapiDiagnostic>,
}

fn build_napi_diagnostics(bundle_code: &str, diagnostics: Vec<Diagnostic>) -> Vec<NapiDiagnostic> {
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
            NapiDiagnostic {
                source: d.source.to_string(),
                kind: NapiDiagnosticKind::from(d.kind),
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

fn build_napi_stats(
    file_path: &str,
    target_triple: &str,
    s: CompileStats,
    t: CompileTimings,
) -> NapiCompileStats {
    NapiCompileStats {
        file: file_path.to_string(),
        target: target_triple.to_string(),
        input_bytes: s.input_bytes as u32,
        output_bytes: s.output_bytes as u32,
        input_gzip_bytes: (s.input_gzip_bytes > 0).then_some(s.input_gzip_bytes as u32),
        output_gzip_bytes: (s.output_gzip_bytes > 0).then_some(s.output_gzip_bytes as u32),
        adapter_sites: s.adapter_sites as u32,
        erased_packages: s.erased_packages,
        deleted_library_statements: s.deleted_library_statements as u32,
        const_fold_sites: s.const_fold_sites as u32,
        total_ms: t.total_ms,
        parse_ms: t.parse_ms,
        provenance_ms: t.provenance_ms,
        adapters_ms: t.adapters_ms,
        erase_ms: t.erase_ms,
        const_fold_ms: t.const_fold_ms,
        minify_ms: t.minify_ms,
    }
}

/// Compile a bundled JS string directly in-process via the native Rust `alloyc` pipeline
/// (zero subprocess spawn, zero temp files).
#[napi]
pub fn compile_bundle_sync(
    bundle_code: String,
    options: Option<NapiCompileOptions>,
) -> Result<NapiCompileResult> {
    let opts = options.unwrap_or_default();
    let file_path = opts.file_path.as_deref().unwrap_or("bundle.mjs");
    let target_name = opts.target.as_deref().unwrap_or("cloudflare-workerd-v8");
    let opt_preset = opts
        .optimize
        .as_deref()
        .and_then(OptimizePreset::parse)
        .unwrap_or(OptimizePreset::Balanced);
    let target = resolve_target_profile(target_name)
        .unwrap_or(GENERIC_ES_ANY)
        .with_optimize(opt_preset);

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
    let adapters: Vec<&dyn BundleAdapter> = vec![
        &schema, &hono, &nextjs, &trpc, &drizzle, &xstate, &effect, &react, &solid, &svelte,
        &angular, &vue,
    ];

    let res = compile_bundle(
        &bundle_code,
        &adapters,
        &CompileOptions {
            file_path,
            source_map_json: opts.source_map_json.as_deref(),
            target,
            enable_adapters: opts.enable_adapters.unwrap_or(true),
            enable_const_fold: opts.enable_const_fold.unwrap_or(true),
            minify: opts.minify.unwrap_or(true),
            compute_gzip_stats: opts.compute_gzip_stats.unwrap_or(false),
        },
    )
    .map_err(|e| napi::Error::from_reason(e.to_string()))?;

    let diagnostics = build_napi_diagnostics(&bundle_code, res.diagnostics);
    let stats = build_napi_stats(file_path, target.triple, res.stats, res.timings);
    Ok(NapiCompileResult {
        code: res.code,
        source_map: res.source_map,
        stats,
        diagnostics,
    })
}
