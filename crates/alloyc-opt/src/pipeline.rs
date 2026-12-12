use crate::const_fold::run_const_fold_pass;
use crate::erase::compute_dead_library_erase;
use crate::minify::minify_js_with_map;
use alloyc_adapter::{AdapterContext, BundleAdapter, ProvenanceIndex};
use alloyc_air::TargetProfile;
use alloyc_mir::apply_text_edits;
use flate2::{write::GzEncoder, Compression};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustc_hash::FxHashSet;
use serde::Serialize;
use std::io::Write;
use std::time::Instant;

pub struct CompileOptions<'a> {
    pub file_path: &'a str,
    pub source_map_json: Option<&'a str>,
    pub target: TargetProfile,
    pub enable_adapters: bool,
    pub enable_const_fold: bool,
    pub minify: bool,
    pub compute_gzip_stats: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompileTimings {
    pub parse_ms: f64,
    pub provenance_ms: f64,
    pub adapters_ms: f64,
    pub erase_ms: f64,
    pub const_fold_ms: f64,
    pub minify_ms: f64,
    pub total_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompileStats {
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub input_gzip_bytes: usize,
    pub output_gzip_bytes: usize,
    pub adapter_sites: usize,
    pub erased_packages: Vec<String>,
    pub deleted_library_statements: usize,
    pub const_fold_sites: usize,
}

pub struct CompileResult {
    pub code: String,
    pub source_map: Option<String>,
    pub target: TargetProfile,
    pub stats: CompileStats,
    pub timings: CompileTimings,
}

fn round_ms(elapsed: std::time::Duration) -> f64 {
    (elapsed.as_secs_f64() * 1000.0 * 100.0).round() / 100.0
}

fn gzip_size(bytes: &[u8]) -> usize {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    let _ = enc.write_all(bytes);
    enc.finish().map(|v| v.len()).unwrap_or(0)
}

fn strip_sourcemap_comment(src: &str) -> String {
    if let Some(pos) = src.rfind("//# sourceMappingURL=") {
        src[..pos].trim_end().to_string()
    } else {
        src.to_string()
    }
}

/// Run the full native Rust post-bundle compilation pipeline on `bundle_code`.
pub fn compile_bundle(
    bundle_code: &str,
    adapters: &[&dyn BundleAdapter],
    options: &CompileOptions<'_>,
) -> Result<CompileResult, String> {
    let t_total = Instant::now();
    let input_bytes = bundle_code.len();
    let mut code = strip_sourcemap_comment(bundle_code);

    // 1. Optional SourceMap V3 Provenance index
    let t_prov = Instant::now();
    let provenance = match options.source_map_json {
        Some(json) => Some(ProvenanceIndex::from_json_str(&code, json)?),
        None => None,
    };
    let provenance_ms = round_ms(t_prov.elapsed());

    let mut parse_ms = 0.0;
    let mut adapters_ms = 0.0;
    let mut adapter_sites = 0usize;
    let mut erased_packages = FxHashSet::default();

    // 2. Framework Adapters (pre_normalize + transform; single parse when no pre_normalize edits!)
    if options.enable_adapters && !adapters.is_empty() {
        let norm_edits = {
            let t_p0 = Instant::now();
            let alloc0 = Allocator::default();
            let parsed0 = Parser::new(&alloc0, &code, SourceType::mjs()).parse();
            parse_ms += round_ms(t_p0.elapsed());

            let t_ad = Instant::now();
            let ctx0 = AdapterContext {
                source: &code,
                program: &parsed0.program,
                provenance: provenance.as_ref(),
                target: &options.target,
            };
            let mut edits = Vec::new();
            for adapter in adapters {
                edits.extend(adapter.pre_normalize(&ctx0));
            }
            if edits.is_empty() {
                // Reuse `parsed0` directly — ZERO second parse!
                let mut ad_edits = Vec::new();
                for adapter in adapters {
                    let res = adapter.transform(&ctx0);
                    if res.compiled_sites > 0 {
                        adapter_sites += res.compiled_sites;
                        ad_edits.extend(res.edits);
                        erased_packages.extend(res.erased_packages);
                    }
                }
                adapters_ms += round_ms(t_ad.elapsed());
                if !ad_edits.is_empty() {
                    code = apply_text_edits(&code, &ad_edits);
                }
                None
            } else {
                adapters_ms += round_ms(t_ad.elapsed());
                Some(edits)
            }
        };

        if let Some(edits) = norm_edits {
            code = apply_text_edits(&code, &edits);
            let t_p1 = Instant::now();
            let alloc1 = Allocator::default();
            let parsed1 = Parser::new(&alloc1, &code, SourceType::mjs()).parse();
            parse_ms += round_ms(t_p1.elapsed());

            let t_ad2 = Instant::now();
            let ctx1 = AdapterContext {
                source: &code,
                program: &parsed1.program,
                provenance: None,
                target: &options.target,
            };
            let mut ad_edits = Vec::new();
            for adapter in adapters {
                let res = adapter.transform(&ctx1);
                if res.compiled_sites > 0 {
                    adapter_sites += res.compiled_sites;
                    ad_edits.extend(res.edits);
                    erased_packages.extend(res.erased_packages);
                }
            }
            adapters_ms += round_ms(t_ad2.elapsed());
            if !ad_edits.is_empty() {
                code = apply_text_edits(&code, &ad_edits);
            }
        }
    }

    // 3. Reachability-based Dead Library Erasure (O(V + E))
    let t_erase = Instant::now();
    let mut deleted_library_statements = 0usize;
    if !erased_packages.is_empty() {
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &code, SourceType::mjs()).parse();
        let out = compute_dead_library_erase(&parsed.program, &code, &erased_packages, None, 0);
        if !out.edits.is_empty() {
            code = apply_text_edits(&code, &out.edits);
            deleted_library_statements = out.deleted_statements;
        }
    }
    let erase_ms = round_ms(t_erase.elapsed());

    // 4. Whole-Program Const-Fold + Dead-Branch + Static .includes() pass (2-pass fixpoint!)
    let t_cf = Instant::now();
    let mut const_fold_sites = 0usize;
    if options.enable_const_fold {
        for _ in 0..2 {
            let alloc = Allocator::default();
            let parsed = Parser::new(&alloc, &code, SourceType::mjs()).parse();
            let cf = run_const_fold_pass(&parsed.program, &code);
            if cf.edits.is_empty() {
                break;
            }
            const_fold_sites += cf.compiled_sites;
            code = apply_text_edits(&code, &cf.edits);
        }
    }
    let const_fold_ms = round_ms(t_cf.elapsed());

    // 5. Native Oxc Minifier + Codegen (dead code + DCE + mangle + chained Source Map V3)
    let t_min = Instant::now();
    let source_map = if options.minify || options.source_map_json.is_some() {
        let (out_code, out_map) =
            minify_js_with_map(&code, options.file_path, options.minify, options.source_map_json)?;
        code = out_code;
        out_map
    } else {
        None
    };
    let minify_ms = round_ms(t_min.elapsed());

    let total_ms = round_ms(t_total.elapsed());
    let output_bytes = code.len();
    let (input_gzip_bytes, output_gzip_bytes) = if options.compute_gzip_stats {
        (gzip_size(bundle_code.as_bytes()), gzip_size(code.as_bytes()))
    } else {
        (0, 0)
    };
    let mut erased_vec: Vec<String> = erased_packages.into_iter().collect();
    erased_vec.sort();

    Ok(CompileResult {
        code,
        source_map,
        target: options.target,
        stats: CompileStats {
            input_bytes,
            output_bytes,
            input_gzip_bytes,
            output_gzip_bytes,
            adapter_sites,
            erased_packages: erased_vec,
            deleted_library_statements,
            const_fold_sites,
        },
        timings: CompileTimings {
            parse_ms,
            provenance_ms,
            adapters_ms,
            erase_ms,
            const_fold_ms,
            minify_ms,
            total_ms,
        },
    })
}
