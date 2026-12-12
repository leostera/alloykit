use crate::const_fold::run_const_fold_pass;
use crate::erase::{compute_dead_library_erase, ErasureMarkers};
use crate::error::CompileError;
use crate::minify::{minify_js_with_parsed_chain, minify_program_with_chain, MinifyOptions};
use crate::sourcemap::{ChainedSourceContext, EditOffsetChain};
use alloyc_adapter::{AdapterContext, BundleAdapter, Diagnostic, ProvenanceIndex};
use alloyc_air::TargetProfile;
use alloyc_mir::{apply_text_edits, TextEdit};
use flate2::{write::GzEncoder, Compression};
use oxc_allocator::Allocator;
use oxc_ast::ast::Program;
use oxc_parser::Parser;
use oxc_sourcemap::OwnedSourceMap;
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

struct FinishOutput {
    code: String,
    source_map: Option<String>,
    const_fold_sites: usize,
    const_fold_ms: f64,
    minify_ms: f64,
}

/// Complete const-fold + minify using an already-parsed `(allocator, program)` for `code`,
/// avoiding redundant Oxc parses whenever preceding stages made no text edits!
#[allow(clippy::too_many_arguments)]
fn finish_from_parsed<'a>(
    allocator: &'a Allocator,
    program: Program<'a>,
    code: &str,
    initial_code: &str,
    chain: &mut EditOffsetChain,
    options: &CompileOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
) -> Result<FinishOutput, CompileError> {
    let t_cf = Instant::now();
    if !options.enable_const_fold {
        let const_fold_ms = round_ms(t_cf.elapsed());
        let t_min = Instant::now();
        let (out_code, out_map) = if options.minify || options.source_map_json.is_some() {
            let chain_ctx = ChainedSourceContext {
                original_bundle: initial_code,
                post_edit_code: code,
                chain,
            };
            let min_out = minify_program_with_chain(
                allocator,
                program,
                code,
                &MinifyOptions {
                    file_path: options.file_path,
                    mangle: options.minify,
                    input_map_json: options.source_map_json,
                },
                parsed_input_map,
                Some(&chain_ctx),
            )?;
            (min_out.code, min_out.source_map)
        } else {
            (code.to_string(), None)
        };
        return Ok(FinishOutput {
            code: out_code,
            source_map: out_map,
            const_fold_sites: 0,
            const_fold_ms,
            minify_ms: round_ms(t_min.elapsed()),
        });
    }

    let cf0 = run_const_fold_pass(&program, code);
    if cf0.edits.is_empty() {
        let const_fold_ms = round_ms(t_cf.elapsed());
        let t_min = Instant::now();
        let (out_code, out_map) = if options.minify || options.source_map_json.is_some() {
            let chain_ctx = ChainedSourceContext {
                original_bundle: initial_code,
                post_edit_code: code,
                chain,
            };
            let min_out = minify_program_with_chain(
                allocator,
                program,
                code,
                &MinifyOptions {
                    file_path: options.file_path,
                    mangle: options.minify,
                    input_map_json: options.source_map_json,
                },
                parsed_input_map,
                Some(&chain_ctx),
            )?;
            (min_out.code, min_out.source_map)
        } else {
            (code.to_string(), None)
        };
        return Ok(FinishOutput {
            code: out_code,
            source_map: out_map,
            const_fold_sites: 0,
            const_fold_ms,
            minify_ms: round_ms(t_min.elapsed()),
        });
    }

    let mut const_fold_sites = cf0.compiled_sites;
    chain.record_pass(code, &cf0.edits);
    let code1 = apply_text_edits(code, &cf0.edits);
    if !cf0.needs_fixpoint {
        let const_fold_ms = round_ms(t_cf.elapsed());
        let t_min = Instant::now();
        let (out_code, out_map) = if options.minify || options.source_map_json.is_some() {
            let chain_ctx = ChainedSourceContext {
                original_bundle: initial_code,
                post_edit_code: &code1,
                chain,
            };
            let min_out = minify_js_with_parsed_chain(
                &code1,
                &MinifyOptions {
                    file_path: options.file_path,
                    mangle: options.minify,
                    input_map_json: options.source_map_json,
                },
                parsed_input_map,
                Some(&chain_ctx),
            )?;
            (min_out.code, min_out.source_map)
        } else {
            (code1, None)
        };
        return Ok(FinishOutput {
            code: out_code,
            source_map: out_map,
            const_fold_sites,
            const_fold_ms,
            minify_ms: round_ms(t_min.elapsed()),
        });
    }

    let alloc1 = Allocator::default();
    let parsed1 = Parser::new(&alloc1, &code1, SourceType::mjs()).parse();
    let cf1 = run_const_fold_pass(&parsed1.program, &code1);
    if cf1.edits.is_empty() {
        let const_fold_ms = round_ms(t_cf.elapsed());
        let t_min = Instant::now();
        let (out_code, out_map) = if options.minify || options.source_map_json.is_some() {
            let chain_ctx = ChainedSourceContext {
                original_bundle: initial_code,
                post_edit_code: &code1,
                chain,
            };
            let min_out = minify_program_with_chain(
                &alloc1,
                parsed1.program,
                &code1,
                &MinifyOptions {
                    file_path: options.file_path,
                    mangle: options.minify,
                    input_map_json: options.source_map_json,
                },
                parsed_input_map,
                Some(&chain_ctx),
            )?;
            (min_out.code, min_out.source_map)
        } else {
            (code1, None)
        };
        return Ok(FinishOutput {
            code: out_code,
            source_map: out_map,
            const_fold_sites,
            const_fold_ms,
            minify_ms: round_ms(t_min.elapsed()),
        });
    }

    const_fold_sites += cf1.compiled_sites;
    chain.record_pass(&code1, &cf1.edits);
    let code2 = apply_text_edits(&code1, &cf1.edits);
    let const_fold_ms = round_ms(t_cf.elapsed());
    let t_min = Instant::now();
    let (out_code, out_map) = if options.minify || options.source_map_json.is_some() {
        let chain_ctx = ChainedSourceContext {
            original_bundle: initial_code,
            post_edit_code: &code2,
            chain,
        };
        let min_out = minify_js_with_parsed_chain(
            &code2,
            &MinifyOptions {
                file_path: options.file_path,
                mangle: options.minify,
                input_map_json: options.source_map_json,
            },
            parsed_input_map,
            Some(&chain_ctx),
        )?;
        (min_out.code, min_out.source_map)
    } else {
        (code2, None)
    };
    Ok(FinishOutput {
        code: out_code,
        source_map: out_map,
        const_fold_sites,
        const_fold_ms,
        minify_ms: round_ms(t_min.elapsed()),
    })
}

fn finish_from_code(
    code: &str,
    initial_code: &str,
    chain: &mut EditOffsetChain,
    options: &CompileOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
) -> Result<FinishOutput, CompileError> {
    if !options.enable_const_fold && !options.minify && options.source_map_json.is_none() {
        return Ok(FinishOutput {
            code: code.to_string(),
            source_map: None,
            const_fold_sites: 0,
            const_fold_ms: 0.0,
            minify_ms: 0.0,
        });
    }
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    finish_from_parsed(
        &alloc,
        parsed.program,
        code,
        initial_code,
        chain,
        options,
        parsed_input_map,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_compile_result(
    bundle_code: &str,
    options: &CompileOptions<'_>,
    t_total: Instant,
    provenance_ms: f64,
    mut ad_state: AdapterPhaseState,
    deleted_library_statements: usize,
    erase_ms: f64,
    finish: FinishOutput,
) -> CompileResult {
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
    if finish.const_fold_sites > 0 {
        ad_state.diagnostics.push(Diagnostic::compiled(
            "const_fold",
            "const_fold.applied",
            format!("folded {} constant/dead-branch site(s)", finish.const_fold_sites),
            None,
        ));
    }

    let (input_gzip_bytes, output_gzip_bytes) = if options.compute_gzip_stats {
        (
            gzip_size(bundle_code.as_bytes()),
            gzip_size(finish.code.as_bytes()),
        )
    } else {
        (0, 0)
    };

    CompileResult {
        stats: CompileStats {
            input_bytes: bundle_code.len(),
            output_bytes: finish.code.len(),
            input_gzip_bytes,
            output_gzip_bytes,
            adapter_sites: ad_state.adapter_sites,
            erased_packages: erased_vec,
            deleted_library_statements,
            const_fold_sites: finish.const_fold_sites,
        },
        timings: CompileTimings {
            parse_ms: ad_state.parse_ms,
            provenance_ms,
            adapters_ms: ad_state.adapters_ms,
            erase_ms,
            const_fold_ms: finish.const_fold_ms,
            minify_ms: finish.minify_ms,
            total_ms: round_ms(t_total.elapsed()),
        },
        code: finish.code,
        source_map: finish.source_map,
        target: options.target,
        diagnostics: ad_state.diagnostics,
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
    let mut cur_code = initial_code.clone();
    let mut chain = EditOffsetChain::new();

    let t_prov = Instant::now();
    let provenance = match options.source_map_json {
        Some(json) => Some(ProvenanceIndex::from_json_str(&cur_code, json)?),
        None => None,
    };
    let provenance_ms = round_ms(t_prov.elapsed());
    let parsed_input_map = provenance.as_ref().map(ProvenanceIndex::source_map);

    let mut ad_state = AdapterPhaseState::new();
    let mut prov_valid = provenance.is_some();

    if options.enable_adapters && !adapters.is_empty() {
        let mut idx = 0usize;

        // Initial parse: runs pre_normalize and all leading no-op adapters on a single AST!
        // If NO adapter emits edits, reuse this exact AST directly for const-fold & minify!
        let initial_edits = {
            let t_p0 = Instant::now();
            let alloc0 = Allocator::default();
            let parsed0 = Parser::new(&alloc0, &cur_code, SourceType::mjs()).parse();
            ad_state.parse_ms += round_ms(t_p0.elapsed());

            let t_ad = Instant::now();
            let ctx0 = AdapterContext {
                source: &cur_code,
                program: &parsed0.program,
                provenance: provenance.as_ref(),
                target: &options.target,
            };
            let mut norm_edits = Vec::new();
            for adapter in adapters {
                norm_edits.extend(adapter.pre_normalize(&ctx0));
            }
            ad_state.adapters_ms += round_ms(t_ad.elapsed());

            if !norm_edits.is_empty() {
                Some(norm_edits)
            } else {
                let mut first_edits = None;
                for (i, adapter) in adapters.iter().enumerate() {
                    let t_ad_i = Instant::now();
                    let res = adapter.transform(&ctx0);
                    ad_state.adapters_ms += round_ms(t_ad_i.elapsed());
                    idx = i + 1;
                    if let Some(edits) =
                        ad_state.record_adapter_result(adapter.name(), res, &chain)
                    {
                        first_edits = Some(edits);
                        break;
                    }
                }
                if first_edits.is_none() {
                    // ZERO adapters made edits -> erased_packages is empty; skip erase and
                    // reuse parsed0 directly for const-fold + minify (ZERO re-parses!).
                    let finish = finish_from_parsed(
                        &alloc0,
                        parsed0.program,
                        &cur_code,
                        &initial_code,
                        &mut chain,
                        options,
                        parsed_input_map,
                    )?;
                    return Ok(build_compile_result(
                        bundle_code,
                        options,
                        t_total,
                        provenance_ms,
                        ad_state,
                        0,
                        0.0,
                        finish,
                    ));
                }
                first_edits
            }
        };

        if let Some(edits) = initial_edits {
            chain.record_pass(&cur_code, &edits);
            cur_code = apply_text_edits(&cur_code, &edits);
            prov_valid = false;
        }

        while idx < adapters.len() {
            let pending = {
                let t_pa = Instant::now();
                let alloc_a = Allocator::default();
                let parsed_a = Parser::new(&alloc_a, &cur_code, SourceType::mjs()).parse();
                ad_state.parse_ms += round_ms(t_pa.elapsed());

                let ctx_a = AdapterContext {
                    source: &cur_code,
                    program: &parsed_a.program,
                    provenance: if prov_valid { provenance.as_ref() } else { None },
                    target: &options.target,
                };

                let mut applied_edits = None;
                while idx < adapters.len() {
                    let adapter = adapters[idx];
                    let t_ad = Instant::now();
                    let res = adapter.transform(&ctx_a);
                    ad_state.adapters_ms += round_ms(t_ad.elapsed());
                    idx += 1;
                    if let Some(edits) =
                        ad_state.record_adapter_result(adapter.name(), res, &chain)
                    {
                        applied_edits = Some(edits);
                        break;
                    }
                }

                if applied_edits.is_none() && ad_state.erased_packages.is_empty() {
                    let finish = finish_from_parsed(
                        &alloc_a,
                        parsed_a.program,
                        &cur_code,
                        &initial_code,
                        &mut chain,
                        options,
                        parsed_input_map,
                    )?;
                    return Ok(build_compile_result(
                        bundle_code,
                        options,
                        t_total,
                        provenance_ms,
                        ad_state,
                        0,
                        0.0,
                        finish,
                    ));
                }
                applied_edits
            };
            if let Some(edits) = pending {
                chain.record_pass(&cur_code, &edits);
                cur_code = apply_text_edits(&cur_code, &edits);
                prov_valid = false;
            }
        }
    }

    // Dead library erasure pass: if erase emits no edits, reuse its parsed AST for const-fold + minify!
    let t_erase = Instant::now();
    if !ad_state.erased_packages.is_empty() {
        let alloc_e = Allocator::default();
        let parsed_e = Parser::new(&alloc_e, &cur_code, SourceType::mjs()).parse();
        let markers = ErasureMarkers {
            init_markers: &ad_state.erasure_init_markers,
            decl_markers: &ad_state.erasure_decl_markers,
        };
        let out = compute_dead_library_erase(
            &parsed_e.program,
            &cur_code,
            &ad_state.erased_packages,
            &markers,
            None,
            0,
        );
        if out.edits.is_empty() {
            let erase_ms = round_ms(t_erase.elapsed());
            let finish = finish_from_parsed(
                &alloc_e,
                parsed_e.program,
                &cur_code,
                &initial_code,
                &mut chain,
                options,
                parsed_input_map,
            )?;
            return Ok(build_compile_result(
                bundle_code,
                options,
                t_total,
                provenance_ms,
                ad_state,
                0,
                erase_ms,
                finish,
            ));
        }
        chain.record_pass(&cur_code, &out.edits);
        cur_code = apply_text_edits(&cur_code, &out.edits);
        let erase_ms = round_ms(t_erase.elapsed());
        let finish = finish_from_code(
            &cur_code,
            &initial_code,
            &mut chain,
            options,
            parsed_input_map,
        )?;
        return Ok(build_compile_result(
            bundle_code,
            options,
            t_total,
            provenance_ms,
            ad_state,
            out.deleted_statements,
            erase_ms,
            finish,
        ));
    }

    let erase_ms = round_ms(t_erase.elapsed());
    let finish = finish_from_code(
        &cur_code,
        &initial_code,
        &mut chain,
        options,
        parsed_input_map,
    )?;
    Ok(build_compile_result(
        bundle_code,
        options,
        t_total,
        provenance_ms,
        ad_state,
        0,
        erase_ms,
        finish,
    ))
}
