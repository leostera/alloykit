use crate::const_fold::run_const_fold_pass;
use crate::erase::{compute_dead_library_erase, ErasureMarkers};
use crate::error::CompileError;
use crate::minify::{minify_js_with_chain, MinifyOptions};
use crate::sourcemap::{ChainedSourceContext, EditOffsetChain};
use alloyc_adapter::{AdapterContext, BundleAdapter, Diagnostic, ProvenanceIndex};
use alloyc_air::TargetProfile;
use alloyc_mir::{apply_text_edits, TextEdit};
use flate2::{write::GzEncoder, Compression};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustc_hash::FxHashSet;
use serde::Serialize;
use std::io::Write;
use std::time::Instant;

#[derive(Debug, Clone)]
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

#[derive(Debug, Clone)]
pub struct CompileResult {
    pub code: String,
    pub source_map: Option<String>,
    pub target: TargetProfile,
    pub stats: CompileStats,
    pub timings: CompileTimings,
    pub diagnostics: Vec<Diagnostic>,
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

fn remap_diagnostic_span(mut diag: Diagnostic, chain: &EditOffsetChain) -> Diagnostic {
    if !chain.is_empty()
        && let Some((start, end)) = diag.span
    {
        let orig_start = chain.map_to_original(start);
        let orig_end = chain.map_to_original(end).max(orig_start);
        diag.span = Some((orig_start, orig_end));
    }
    diag
}

struct AdapterPhaseState {
    parse_ms: f64,
    adapters_ms: f64,
    adapter_sites: usize,
    erased_packages: FxHashSet<String>,
    erasure_init_markers: Vec<&'static str>,
    erasure_decl_markers: Vec<&'static str>,
    diagnostics: Vec<Diagnostic>,
}

impl AdapterPhaseState {
    fn new() -> Self {
        Self {
            parse_ms: 0.0,
            adapters_ms: 0.0,
            adapter_sites: 0,
            erased_packages: FxHashSet::default(),
            erasure_init_markers: Vec::new(),
            erasure_decl_markers: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn record_adapter_result(
        &mut self,
        adapter_name: &'static str,
        res: alloyc_adapter::AdapterResult,
        chain: &EditOffsetChain,
    ) -> Option<Vec<TextEdit>> {
        let had_diags = !res.diagnostics.is_empty();
        for diag in res.diagnostics {
            self.diagnostics.push(remap_diagnostic_span(diag, chain));
        }
        if res.compiled_sites == 0 || res.edits.is_empty() {
            return None;
        }
        if !had_diags {
            let first_span = res.edits.first().map(|e| (e.start, e.end));
            let diag = Diagnostic::compiled(
                adapter_name,
                format!("{adapter_name}.compiled"),
                format!("compiled {} site(s)", res.compiled_sites),
                first_span,
            );
            self.diagnostics.push(remap_diagnostic_span(diag, chain));
        }
        self.adapter_sites += res.compiled_sites;
        self.erased_packages.extend(res.erased_packages);
        self.erasure_init_markers.extend(res.erasure_init_markers);
        self.erasure_decl_markers.extend(res.erasure_decl_markers);
        Some(res.edits)
    }
}

struct PipelineBuffer {
    code: String,
    chain: EditOffsetChain,
}

struct InitialPassOutcome {
    next_idx: usize,
    edits: Option<Vec<TextEdit>>,
}

impl PipelineBuffer {
    fn new(code: String) -> Self {
        Self {
            code,
            chain: EditOffsetChain::new(),
        }
    }

    fn apply_edits(&mut self, edits: &[TextEdit]) {
        self.chain.record_pass(&self.code, edits);
        self.code = apply_text_edits(&self.code, edits);
    }

    fn run_initial_adapter_pass(
        &self,
        adapters: &[&dyn BundleAdapter],
        provenance: Option<&ProvenanceIndex>,
        target: &TargetProfile,
        state: &mut AdapterPhaseState,
    ) -> InitialPassOutcome {
        let t_p0 = Instant::now();
        let alloc0 = Allocator::default();
        let parsed0 = Parser::new(&alloc0, &self.code, SourceType::mjs()).parse();
        state.parse_ms += round_ms(t_p0.elapsed());

        let t_ad = Instant::now();
        let ctx0 = AdapterContext {
            source: &self.code,
            program: &parsed0.program,
            provenance,
            target,
        };
        let mut norm_edits = Vec::new();
        for adapter in adapters {
            norm_edits.extend(adapter.pre_normalize(&ctx0));
        }
        state.adapters_ms += round_ms(t_ad.elapsed());
        if !norm_edits.is_empty() {
            return InitialPassOutcome {
                next_idx: 0,
                edits: Some(norm_edits),
            };
        }

        let mut next_idx = 0usize;
        for (i, adapter) in adapters.iter().enumerate() {
            let t_ad_i = Instant::now();
            let res = adapter.transform(&ctx0);
            state.adapters_ms += round_ms(t_ad_i.elapsed());
            next_idx = i + 1;
            if let Some(edits) = state.record_adapter_result(adapter.name(), res, &self.chain) {
                return InitialPassOutcome {
                    next_idx,
                    edits: Some(edits),
                };
            }
        }
        InitialPassOutcome {
            next_idx,
            edits: None,
        }
    }

    fn run_adapters(
        &mut self,
        adapters: &[&dyn BundleAdapter],
        provenance: Option<&ProvenanceIndex>,
        target: &TargetProfile,
    ) -> AdapterPhaseState {
        let mut state = AdapterPhaseState::new();
        let mut prov_valid = provenance.is_some();

        let initial = self.run_initial_adapter_pass(adapters, provenance, target, &mut state);
        let mut idx = initial.next_idx;
        if let Some(edits) = initial.edits {
            self.apply_edits(&edits);
            prov_valid = false;
        }

        while idx < adapters.len() {
            let pending = {
                let t_pa = Instant::now();
                let alloc_a = Allocator::default();
                let parsed_a = Parser::new(&alloc_a, &self.code, SourceType::mjs()).parse();
                state.parse_ms += round_ms(t_pa.elapsed());

                let ctx_a = AdapterContext {
                    source: &self.code,
                    program: &parsed_a.program,
                    provenance: if prov_valid { provenance } else { None },
                    target,
                };

                let mut applied_edits = None;
                while idx < adapters.len() {
                    let adapter = adapters[idx];
                    let t_ad = Instant::now();
                    let res = adapter.transform(&ctx_a);
                    state.adapters_ms += round_ms(t_ad.elapsed());
                    idx += 1;
                    if let Some(edits) =
                        state.record_adapter_result(adapter.name(), res, &self.chain)
                    {
                        applied_edits = Some(edits);
                        break;
                    }
                }
                applied_edits
            };
            if let Some(edits) = pending {
                self.apply_edits(&edits);
                prov_valid = false;
            }
        }
        state
    }

    fn run_erase(
        &mut self,
        erased_packages: &FxHashSet<String>,
        init_markers: &[&'static str],
        decl_markers: &[&'static str],
    ) -> usize {
        if erased_packages.is_empty() {
            return 0;
        }
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &self.code, SourceType::mjs()).parse();
        let markers = ErasureMarkers {
            init_markers,
            decl_markers,
        };
        let out = compute_dead_library_erase(
            &parsed.program,
            &self.code,
            erased_packages,
            &markers,
            None,
            0,
        );
        if !out.edits.is_empty() {
            self.apply_edits(&out.edits);
            return out.deleted_statements;
        }
        0
    }

    fn run_const_fold_fixpoint(&mut self) -> usize {
        let mut const_fold_sites = 0usize;
        for _ in 0..2 {
            let alloc = Allocator::default();
            let parsed = Parser::new(&alloc, &self.code, SourceType::mjs()).parse();
            let cf = run_const_fold_pass(&parsed.program, &self.code);
            if cf.edits.is_empty() {
                break;
            }
            const_fold_sites += cf.compiled_sites;
            self.apply_edits(&cf.edits);
        }
        const_fold_sites
    }
    fn run_minify(
        &mut self,
        initial_code: &str,
        options: &CompileOptions<'_>,
    ) -> Result<Option<String>, CompileError> {
        if !options.minify && options.source_map_json.is_none() {
            return Ok(None);
        }
        let chain_ctx = ChainedSourceContext {
            original_bundle: initial_code,
            post_edit_code: &self.code,
            chain: &self.chain,
        };
        let min_out = minify_js_with_chain(
            &self.code,
            &MinifyOptions {
                file_path: options.file_path,
                mangle: options.minify,
                input_map_json: options.source_map_json,
            },
            Some(&chain_ctx),
        )?;
        self.code = min_out.code;
        Ok(min_out.source_map)
    }
}

/// Run the full native Rust post-bundle compilation pipeline on `bundle_code`.
pub fn compile_bundle(
    bundle_code: &str,
    adapters: &[&dyn BundleAdapter],
    options: &CompileOptions<'_>,
) -> Result<CompileResult, CompileError> {
    let t_total = Instant::now();
    let initial_code = strip_sourcemap_comment(bundle_code);
    let mut buf = PipelineBuffer::new(initial_code.clone());

    let t_prov = Instant::now();
    let provenance = match options.source_map_json {
        Some(json) => Some(ProvenanceIndex::from_json_str(&buf.code, json)?),
        None => None,
    };
    let provenance_ms = round_ms(t_prov.elapsed());

    let mut ad_state = if options.enable_adapters && !adapters.is_empty() {
        buf.run_adapters(adapters, provenance.as_ref(), &options.target)
    } else {
        AdapterPhaseState::new()
    };

    let t_erase = Instant::now();
    let deleted_library_statements = buf.run_erase(
        &ad_state.erased_packages,
        &ad_state.erasure_init_markers,
        &ad_state.erasure_decl_markers,
    );
    let erase_ms = round_ms(t_erase.elapsed());

    let mut erased_vec: Vec<String> = ad_state.erased_packages.into_iter().collect();
    erased_vec.sort();
    if deleted_library_statements > 0 {
        ad_state.diagnostics.push(Diagnostic::compiled(
            "erase",
            "erase.dead_library",
            format!(
                "erased {deleted_library_statements} dead statement(s) from [{}]",
                erased_vec.join(", ")
            ),
            None,
        ));
    }

    let t_cf = Instant::now();
    let const_fold_sites = if options.enable_const_fold {
        buf.run_const_fold_fixpoint()
    } else {
        0
    };
    let const_fold_ms = round_ms(t_cf.elapsed());
    if const_fold_sites > 0 {
        ad_state.diagnostics.push(Diagnostic::compiled(
            "const_fold",
            "const_fold.applied",
            format!("folded {const_fold_sites} constant/dead-branch site(s)"),
            None,
        ));
    }

    let t_min = Instant::now();
    let source_map = buf.run_minify(&initial_code, options)?;
    let minify_ms = round_ms(t_min.elapsed());

    let (input_gzip_bytes, output_gzip_bytes) = if options.compute_gzip_stats {
        (gzip_size(bundle_code.as_bytes()), gzip_size(buf.code.as_bytes()))
    } else {
        (0, 0)
    };

    Ok(CompileResult {
        stats: CompileStats {
            input_bytes: bundle_code.len(),
            output_bytes: buf.code.len(),
            input_gzip_bytes,
            output_gzip_bytes,
            adapter_sites: ad_state.adapter_sites,
            erased_packages: erased_vec,
            deleted_library_statements,
            const_fold_sites,
        },
        timings: CompileTimings {
            parse_ms: ad_state.parse_ms,
            provenance_ms,
            adapters_ms: ad_state.adapters_ms,
            erase_ms,
            const_fold_ms,
            minify_ms,
            total_ms: round_ms(t_total.elapsed()),
        },
        code: buf.code,
        source_map,
        target: options.target,
        diagnostics: ad_state.diagnostics,
    })
}
