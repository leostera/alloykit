use crate::arg_promote::run_arg_promote_pass;
use crate::bag_specialize::run_bag_specialize_pass;
use crate::buffer_reclaim::run_buffer_reclaim_pass;
use crate::capture_project::run_capture_project_pass;
use crate::cjs_shake::{run_cjs_shake_pass, run_lazy_cjs_pass};
use crate::collapse_ns::run_collapse_ns_pass;
use crate::const_fold::run_const_fold_pass;
use crate::const_pool::run_const_pool_pass;
use crate::context_split::run_context_split_mapped;
use crate::contify::run_contify_pass_for_target;
use crate::cse::run_cse_pass;
use crate::deforest::run_deforest_mapped;
use crate::devirt::run_devirt_pass_for_target;
use crate::dispatch::run_dispatch_pass;
use crate::egraph::run_egraph_pass;
use crate::erase::{compute_dead_library_erase_with_chain, ErasureMarkers};
use crate::error::CompileError;
use crate::esm_sweep::{compute_dead_export_edits, compute_dead_import_edits};
use crate::fn_merge::run_fn_merge_pass_for_target;
use crate::for_of::run_for_of_pass;
use crate::fuel_eval::run_fuel_eval_pass;
use crate::guard_merge::run_guard_merge_pass_for_target;
use crate::inline::run_inline_mapped;
use crate::ipsccp::run_ipsccp_pass;
use crate::lambda_lift::run_lambda_lift_mapped;
use crate::lazy_rodata::run_lazy_rodata_pass;
use crate::let_float::run_let_float_pass;
use crate::licm::run_licm_mapped;
use crate::loop_unswitch::run_loop_unswitch_pass;
use crate::minify::{
    apply_bun_pragma_and_ascii, has_leading_bun_pragma, has_non_ascii_tagged_template,
    minify_js_with_parsed_chain, minify_program_with_chain, MinifyOptions,
};
use crate::object_spread::run_object_spread_pass;
use crate::regexp_specialize::run_regexp_specialize_pass;
use crate::rodata::run_rodata_pass;
use crate::sccp::run_sccp_pass;
use crate::shape_opt::run_shape_opt_pass;
use crate::sourcemap::{ChainedSourceContext, EditOffsetChain, EditOrigins};
use crate::specialize::run_specialize_pass_for_target;
use crate::sroa::run_sroa_pass;
use crate::string_build::run_string_build_pass;
use crate::string_unpin::run_string_unpin_pass;
use crate::trmc::run_trmc_mapped;
use crate::typed_array::run_typed_array_pass;
use crate::uncurry::run_uncurry_pass_for_target;
use alloyc_adapter::{
    AdapterContext, BundleAdapter, ChunkImportProvenance, Diagnostic, ProvenanceIndex,
};
use alloyc_air::{OptimizePreset, TargetProfile};
use alloyc_mir::{apply_text_edits, normalize_token_boundary_edits, TextEdit};
use flate2::{write::GzEncoder, Compression};
use oxc_allocator::Allocator;
use oxc_ast::ast::Program;
use oxc_parser::Parser;
use oxc_sourcemap::OwnedSourceMap;
use oxc_span::SourceType;
use rustc_hash::FxHashSet;
use serde::Serialize;
use std::io::Write;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
#[derive(Copy, Clone)]
struct Instant;
#[cfg(target_arch = "wasm32")]
impl Instant {
    fn now() -> Self {
        Self
    }
    fn elapsed(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
}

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

/// Optional whole-directory cross-chunk provenance and Pass 3 dead-export/erasure hints.
#[derive(Debug, Default, Clone, Copy)]
pub struct CrossChunkCompileHints<'a> {
    /// Resolved cross-chunk ESM import provenance for this chunk (Pass 2).
    pub imports: Option<&'a ChunkImportProvenance>,
    /// Exported names on this chunk proven dead across the directory (Pass 3).
    pub dead_exports: Option<&'a FxHashSet<String>>,
    /// Packages erased by consumer chunks that may now be erased from this producer chunk (Pass 3).
    pub extra_erased_packages: Option<&'a FxHashSet<String>>,
    /// Adapter-supplied top-level init markers for `extra_erased_packages`.
    pub extra_init_markers: &'a [&'static str],
    /// Adapter-supplied unmapped declaration markers for `extra_erased_packages`.
    pub extra_decl_markers: &'a [&'static str],
    /// Relative import specifiers whose target chunk became empty after Pass 3 erasure.
    pub empty_import_targets: Option<&'a FxHashSet<String>>,
}

#[derive(Debug, Clone)]
pub struct CompileResult {
    pub code: String,
    pub source_map: Option<String>,
    pub target: TargetProfile,
    pub stats: CompileStats,
    pub timings: CompileTimings,
    pub diagnostics: Vec<Diagnostic>,
    /// Adapter-declared top-level init markers collected for erased packages (for Pass 3).
    pub erasure_init_markers: Vec<&'static str>,
    /// Adapter-declared unmapped decl markers collected for erased packages (for Pass 3).
    pub erasure_decl_markers: Vec<&'static str>,
}

fn round_ms(elapsed: std::time::Duration) -> f64 {
    (elapsed.as_secs_f64() * 1000.0 * 100.0).round() / 100.0
}

pub fn gzip_size(bytes: &[u8]) -> usize {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    let _ = enc.write_all(bytes);
    enc.finish().map(|v| v.len()).unwrap_or(0)
}

fn strip_sourcemap_comment(src: &str) -> String {
    // Audit #17 P0: Only strip a trailing `//# sourceMappingURL=...` comment on the final
    // non-empty line! Never match inside string literals like
    // `export const banner = "//# sourceMappingURL=foo";` or non-final comments!
    let trimmed = src.trim_end();
    let line_start = trimmed
        .rfind(['\n', '\r'])
        .map(|i| i + 1)
        .unwrap_or(0);
    let last_line = &trimmed[line_start..];
    if last_line.starts_with("//# sourceMappingURL=")
        || last_line.starts_with("//@ sourceMappingURL=")
    {
        trimmed[..line_start].trim_end().to_string()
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
/// Inputs below this size are snippets where guards and specialization legitimately add bytes.
const RAW_GROWTH_GUARD_MIN_BYTES: usize = 32 * 1024;

/// Re-runs the generic pipeline with the size-monotone preset on the same input.
fn try_size_candidate(
    code: &str,
    initial_code: &str,
    base_chain: &EditOffsetChain,
    options: &CompileOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
) -> Option<(FinishOutput, EditOffsetChain)> {
    let mut size_target = options.target;
    size_target.optimize = OptimizePreset::Size;
    let size_opts = CompileOptions {
        target: size_target,
        ..*options
    };
    let mut size_chain = base_chain.clone();
    let size_alloc = Allocator::default();
    let size_parsed = Parser::new(&size_alloc, code, SourceType::mjs()).parse();
    if !size_parsed.diagnostics.is_empty() {
        return None;
    }
    match finish_from_parsed_inner(
        &size_alloc,
        size_parsed.program,
        code,
        initial_code,
        &mut size_chain,
        &size_opts,
        parsed_input_map,
    ) {
        Ok((cand, _, true)) => Some((cand, size_chain)),
        _ => None,
    }
}

/// Minify-only fallback: no generic passes, just the final minifier over the input text.
fn minify_only_candidate(
    code: &str,
    initial_code: &str,
    base_chain: &EditOffsetChain,
    options: &CompileOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
) -> Option<FinishOutput> {
    let t = Instant::now();
    let (out, map) = if options.minify || options.source_map_json.is_some() {
        let chain_ctx = ChainedSourceContext {
            original_bundle: initial_code,
            post_edit_code: code,
            chain: base_chain,
        };
        let min_out = minify_js_with_parsed_chain(
            code,
            &MinifyOptions {
                file_path: options.file_path,
                mangle: options.minify,
                input_map_json: options.source_map_json,
            },
            parsed_input_map,
            Some(&chain_ctx),
        )
        .ok()?;
        (min_out.code, min_out.source_map)
    } else {
        (code.to_string(), None)
    };
    Some(FinishOutput {
        code: out,
        source_map: map,
        const_fold_sites: 0,
        const_fold_ms: 0.0,
        minify_ms: round_ms(t.elapsed()),
    })
}

fn finish_from_parsed<'a>(
    allocator: &'a Allocator,
    program: Program<'a>,
    code: &str,
    initial_code: &str,
    bundle_code: &str,
    chain: &mut EditOffsetChain,
    options: &CompileOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
    allow_dm_guard: bool,
    allow_passthrough: bool,
) -> Result<FinishOutput, CompileError> {
    let base_chain_empty = chain.is_empty();
    // Balanced on non-web targets skips the gzip budget (speed-biased), but still gets the raw-size guard.
    let raw_guard = !allow_dm_guard && options.target.optimize == OptimizePreset::Balanced;
    let base_chain = (allow_dm_guard || raw_guard).then(|| chain.clone());
    let (cand, fe0_fired, ran_generic_edits) = finish_from_parsed_inner(
        allocator,
        program,
        code,
        initial_code,
        chain,
        options,
        parsed_input_map,
    )?;
    let explicit_comptime = fe0_fired && code.contains("@alloykit/comptime");
    if !(allow_dm_guard || raw_guard) || explicit_comptime {
        return Ok(cand);
    }
    let mut best_cost = (gzip_size(cand.code.as_bytes()), cand.code.len());
    let mut best = cand;
    let mut size_fallback_taken = false;

    if ran_generic_edits
        && allow_dm_guard
        && let Some(ref b_chain) = base_chain
    {
        let t_dm = Instant::now();
        let (dm_code, dm_map) = if options.minify || options.source_map_json.is_some() {
            let chain_ctx = ChainedSourceContext {
                original_bundle: initial_code,
                post_edit_code: code,
                chain: b_chain,
            };
            let min_out = minify_js_with_parsed_chain(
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
        let dm_cost = (gzip_size(dm_code.as_bytes()), dm_code.len());
        if dm_cost < best_cost {
            best_cost = dm_cost;
            best = FinishOutput {
                code: dm_code,
                source_map: dm_map,
                const_fold_sites: 0,
                const_fold_ms: best.const_fold_ms,
                minify_ms: round_ms(t_dm.elapsed()),
            };
            // When full Balanced/Speed const-fold exceeded the gzip budget (e.g. due to
            // size-expanding speed passes like deforest/inline/loop_unswitch/specialize on
            // large browser SPA chunks), try the size-monotone pass subset (`OptimizePreset::Size`)
            // before reverting all the way to `const_fold_sites = 0`!
            if options.target.optimize != OptimizePreset::Size
                && let Some((size_cand, size_chain)) =
                    try_size_candidate(code, initial_code, b_chain, options, parsed_input_map)
            {
                let size_cost = (gzip_size(size_cand.code.as_bytes()), size_cand.code.len());
                // Require a clear gzip improvement (>= 0.1%, capped at 1 KiB) over `best_cost`
                // so minor miniz_oxide vs zlib level-9 variance on multi-MB chunks cannot flip
                // a tie into a net gzip regression.
                let min_gain = (best_cost.0 / 1000).clamp(1, 1024);
                if size_cost.0 + min_gain <= best_cost.0 {
                    best_cost = size_cost;
                    *chain = size_chain;
                    best = FinishOutput {
                        const_fold_ms: best.const_fold_ms + size_cand.const_fold_ms,
                        ..size_cand
                    };
                    size_fallback_taken = true;
                }
            }
        }
    }

    if ran_generic_edits
        && let Some(ref b_chain) = base_chain
    {
        // Raw-size guard: gzip hides code growth, but parse/compile time and code-space RSS
        // follow raw bytes. When the full preset inflated the bundle by more than 5% over its
        // input, take the size-monotone subset if it is smaller in raw bytes and no worse in gzip.
        if !size_fallback_taken
            && options.target.optimize != OptimizePreset::Size
            && best.const_fold_sites > 0
            && code.len() >= RAW_GROWTH_GUARD_MIN_BYTES
            && best.code.len() > code.len() + code.len() / 20
            && let Some((size_cand, size_chain)) =
                try_size_candidate(code, initial_code, b_chain, options, parsed_input_map)
        {
            let size_cost = (gzip_size(size_cand.code.as_bytes()), size_cand.code.len());
            if size_cost.1 < best_cost.1 && size_cost.0 <= best_cost.0 {
                best_cost = size_cost;
                *chain = size_chain;
                best = FinishOutput {
                    const_fold_ms: best.const_fold_ms + size_cand.const_fold_ms,
                    ..size_cand
                };
            }
        }
        // Still inflated: the generic passes cost more bytes than they save here, so keep the
        // minify-only output when it is smaller in raw bytes and no worse in gzip.
        if options.target.optimize != OptimizePreset::Size
            && code.len() >= RAW_GROWTH_GUARD_MIN_BYTES
            && best.code.len() > code.len() + code.len() / 20
            && let Some(mo) =
                minify_only_candidate(code, initial_code, b_chain, options, parsed_input_map)
        {
            let mo_cost = (gzip_size(mo.code.as_bytes()), mo.code.len());
            if mo_cost.1 < best_cost.1 && mo_cost.0 <= best_cost.0 {
                *chain = b_chain.clone();
                best = FinishOutput {
                    const_fold_ms: best.const_fold_ms,
                    ..mo
                };
            }
        }
    }

    if allow_passthrough && options.minify && base_chain_empty {
        let pt_ref = if options.source_map_json.is_some() {
            initial_code
        } else {
            bundle_code
        };
        let pt_cost = (gzip_size(pt_ref.as_bytes()), pt_ref.len());
        if pt_cost < best_cost {
            best = FinishOutput {
                code: pt_ref.to_string(),
                source_map: options.source_map_json.map(str::to_owned),
                const_fold_sites: 0,
                const_fold_ms: best.const_fold_ms,
                minify_ms: best.minify_ms,
            };
        }
    }

    Ok(best)
}

#[allow(clippy::too_many_arguments)]
fn finish_from_parsed_inner<'a>(
    allocator: &'a Allocator,
    program: Program<'a>,
    code: &str,
    initial_code: &str,
    chain: &mut EditOffsetChain,
    options: &CompileOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
) -> Result<(FinishOutput, bool, bool), CompileError> {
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
        return Ok((
            FinishOutput {
                code: out_code,
                source_map: out_map,
                const_fold_sites: 0,
                const_fold_ms,
                minify_ms: round_ms(t_min.elapsed()),
            },
            false,
            false,
        ));
    }

    // Whole-program optimizer pipeline reusing parsed Oxc ASTs across every consecutive
    // no-op pass:
    //   0. fuel_eval (@alloykit/comptime + pure fn/generator partial eval)
    //   1. const_fold (pass 1)
    //   2. fuel_eval + const_fold fixpoint (only when pass 0/1 changed or simplified a branch)
    //   3. deforest (array pipelines, Object.entries, Math.max/min(...arr))
    //   4. inline (pure small-function inlining)
    //   5. trmc (self-TCO & TRMC lowering)
    //   6. licm (stateless TextEncoder / RegExp / Intl hoisting)
    //   7. buffer_reclaim (TargetProfile-gated ArrayBuffer transfer(0) + pre_await_drop)
    //
    // Fast path: run all passes directly against the already-parsed `(allocator, program)`
    // until the first pass produces edits. If NO pass produces edits, hand `(allocator,
    // program)` straight into `minify_program_with_chain` with ZERO extra parses!
    let mut const_fold_sites = 0usize;
    let mut origins = EditOrigins::new(options.source_map_json.is_some());
    let mut first_dirty: Option<(usize, Vec<TextEdit>)> = None;

    // Pre-pass: General CJS barrel export-property tree-shaking & dead CJS module pruning.
    // Runs before all downstream passes so orphaned CJS modules are dropped immediately,
    // followed by lazy pure-CJS deferral (stage 0) before const_pool/inline rewrite call shapes.
    {
        let cs0 = run_cjs_shake_pass(&program, code);
        if !cs0.edits.is_empty() {
            const_fold_sites += cs0.total_sites();
            first_dirty = Some((0, cs0.edits));
        }
    }
    if first_dirty.is_none() {
        let lc0 = run_lazy_cjs_pass(&program, code);
        if !lc0.edits.is_empty() {
            const_fold_sites += lc0.deferred_modules;
            first_dirty = Some((1, lc0.edits));
        }
    }

    // Pass 0..9 fast path on the borrowed `(allocator, &program, code)`
    let mut fe0_fired = false;
    if first_dirty.is_none() {
        let fe0 = run_fuel_eval_pass(&program, code);
        if !fe0.edits.is_empty() {
            fe0_fired = true;
            const_fold_sites += fe0.compiled_sites;
            first_dirty = Some((1, fe0.edits));
        }
    }
    if first_dirty.is_none() {
        let cf0 = run_const_fold_pass(&program, code);
        if !cf0.edits.is_empty() {
            const_fold_sites += cf0.compiled_sites;
            let next_stage = if cf0.needs_fixpoint { 2 } else { 3 };
            first_dirty = Some((next_stage, cf0.edits));
        }
    }
    let is_size_preset = options.target.optimize == OptimizePreset::Size;
    if first_dirty.is_none() {
        let mut batch_edits: Vec<TextEdit> = Vec::new();
        let cn0 = run_collapse_ns_pass(&program, code);
        if !cn0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, cn0.edits) {
            const_fold_sites += cn0.collapsed_sites;
        }
        let dv0 = run_devirt_pass_for_target(&program, code, &options.target);
        if !dv0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, dv0.edits) {
            const_fold_sites += dv0.devirtualized_calls;
        }
        let uc0 = run_uncurry_pass_for_target(&program, code, &options.target);
        if !uc0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, uc0.edits) {
            const_fold_sites += uc0.uncurried_functions;
        }
        if !batch_edits.is_empty() {
            first_dirty = Some((4, batch_edits));
        }
    }
    if first_dirty.is_none() && !is_size_preset {
        let mut batch_edits: Vec<TextEdit> = Vec::new();
        let df0 = run_deforest_mapped(&program, code, &options.target, &mut origins);
        if !df0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, df0.edits) {
            const_fold_sites += df0.compiled_sites;
        }
        let fo0 = run_for_of_pass(&program, code);
        if !fo0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, fo0.edits) {
            const_fold_sites += fo0.lowered_loops;
        }
        if !batch_edits.is_empty() {
            first_dirty = Some((5, batch_edits));
        }
    }
    if first_dirty.is_none() {
        let ip0 = run_ipsccp_pass(&program, code);
        if !ip0.edits.is_empty() {
            const_fold_sites += ip0.propagated_params + ip0.folded_returns;
            first_dirty = Some((6, ip0.edits));
        }
    }
    if first_dirty.is_none() {
        let ap0 = run_arg_promote_pass(&program, code);
        if !ap0.edits.is_empty() {
            const_fold_sites += ap0.promoted_params;
            first_dirty = Some((7, ap0.edits));
        }
    }
    if first_dirty.is_none() && !is_size_preset {
        let bs0 = run_bag_specialize_pass(&program, code, &options.target);
        if !bs0.edits.is_empty() {
            const_fold_sites += bs0.specialized_clones + bs0.rewritten_calls;
            first_dirty = Some((9, bs0.edits));
        }
    }
    if first_dirty.is_none() && !is_size_preset {
        let sp0 = run_specialize_pass_for_target(&program, code, &options.target);
        if !sp0.edits.is_empty() {
            const_fold_sites += sp0.specialized_clones;
            first_dirty = Some((10, sp0.edits));
        }
    }
    if first_dirty.is_none() {
        let inl0 = run_inline_mapped(&program, code, &options.target, &mut origins);
        if !inl0.edits.is_empty() {
            const_fold_sites += inl0.compiled_sites;
            first_dirty = Some((11, inl0.edits));
        }
    }
    if first_dirty.is_none() {
        let mut batch_edits: Vec<TextEdit> = Vec::new();
        let ct0 = run_contify_pass_for_target(&program, code, &options.target);
        if !ct0.edits.is_empty() {
            const_fold_sites += ct0.eliminated_closures;
            merge_non_overlapping_edits(&mut batch_edits, ct0.edits);
        }
        let os0 = run_object_spread_pass(&program, code, &options.target);
        if !os0.edits.is_empty() {
            const_fold_sites += os0.total_sites();
            merge_non_overlapping_edits(&mut batch_edits, os0.edits);
        }
        let so0 = run_shape_opt_pass(&program, code, &options.target);
        if !so0.edits.is_empty() {
            const_fold_sites += so0.deletes_eliminated;
            merge_non_overlapping_edits(&mut batch_edits, so0.edits);
        }
        if !batch_edits.is_empty() {
            first_dirty = Some((12, batch_edits));
        }
    }
    if first_dirty.is_none() {
        // Run SROA + TRMC before BufferReclaim in a separate stage so SROA-eliminated object
        // bindings never collide with BufferReclaim's paired (const->let, ident=void 0) edits.
        let mut batch_edits: Vec<TextEdit> = Vec::new();
        let sr0 = run_sroa_pass(&program, code);
        if !sr0.edits.is_empty() {
            const_fold_sites += sr0.scalarized_sites;
            merge_non_overlapping_edits(&mut batch_edits, sr0.edits);
        }
        if !is_size_preset {
            let tc0 = run_trmc_mapped(&program, code, &mut origins);
            if !tc0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, tc0.edits) {
                const_fold_sites += tc0.compiled_sites;
            }
        }
        if !batch_edits.is_empty() {
            first_dirty = Some((13, batch_edits));
        }
    }
    if first_dirty.is_none() {
        let cp0 = run_capture_project_pass(&program, code);
        if !cp0.edits.is_empty() {
            const_fold_sites += cp0.projected_closures;
            first_dirty = Some((14, cp0.edits));
        }
    }
    if first_dirty.is_none() && options.target.optimize != OptimizePreset::Size {
        let cs0 = run_context_split_mapped(&program, code, &mut origins);
        if !cs0.edits.is_empty() {
            const_fold_sites += cs0.split_closures;
            first_dirty = Some((15, cs0.edits));
        }
    }
    if first_dirty.is_none() {
        let br0 = run_buffer_reclaim_pass(&program, code, &options.target);
        if !br0.edits.is_empty() {
            const_fold_sites += br0.auto_free_sites + br0.pre_await_drop_sites;
            first_dirty = Some((16, br0.edits));
        }
    }
    if first_dirty.is_none() {
        let mut batch_edits: Vec<TextEdit> = Vec::new();
        let rx0 = run_regexp_specialize_pass(&program, code, &options.target);
        if !rx0.edits.is_empty() {
            const_fold_sites += rx0.total_sites();
            merge_non_overlapping_edits(&mut batch_edits, rx0.edits);
        }
        let ro0 = run_rodata_pass(&program, code, &options.target);
        if !ro0.edits.is_empty() {
            const_fold_sites += ro0.total_sites();
            merge_non_overlapping_edits(&mut batch_edits, ro0.edits);
        }
        let ta0 = run_typed_array_pass(&program, code);
        if !ta0.edits.is_empty() {
            const_fold_sites += ta0.total_sites();
            merge_non_overlapping_edits(&mut batch_edits, ta0.edits);
        }
        if !batch_edits.is_empty() {
            first_dirty = Some((17, batch_edits));
        }
    }
    if first_dirty.is_none() && options.target.optimize != OptimizePreset::Size {
        let mut batch_edits: Vec<TextEdit> = Vec::new();
        let sb0 = run_string_build_pass(&program, code);
        if !sb0.edits.is_empty() {
            const_fold_sites += sb0.rewritten_loops;
            merge_non_overlapping_edits(&mut batch_edits, sb0.edits);
        }
        // Amortize the ~520B `__ak_unpin` chunked-copy helper in Balanced mode across >= 8
        // escaping slice sites so 1-2 slice sites in small bundles never bloat raw/gzip size.
        let su0 = run_string_unpin_pass(&program, code, &options.target);
        let su0_sites = su0.unpinned_slices + su0.unpinned_subarrays;
        if !su0.edits.is_empty()
            && (options.target.optimize == OptimizePreset::Speed || su0_sites >= 8)
            && merge_non_overlapping_edits(&mut batch_edits, su0.edits)
        {
            const_fold_sites += su0_sites;
        }
        if !batch_edits.is_empty() {
            first_dirty = Some((18, batch_edits));
        }
    }
    if first_dirty.is_none() {
        let ll0 = run_lambda_lift_mapped(&program, code, &options.target, &mut origins);
        if !ll0.edits.is_empty() {
            const_fold_sites += ll0.hoisted_closures;
            first_dirty = Some((19, ll0.edits));
        }
    }
    if first_dirty.is_none() {
        let lc0 = run_licm_mapped(&program, code, &options.target, &mut origins);
        if !lc0.edits.is_empty() {
            const_fold_sites += lc0.hoisted_sites;
            first_dirty = Some((20, lc0.edits));
        }
    }
    if first_dirty.is_none() {
        let mut batch_edits: Vec<TextEdit> = Vec::new();
        if !is_size_preset {
            let lu0 = run_loop_unswitch_pass(&program, code, &options.target);
            if !lu0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, lu0.edits) {
                const_fold_sites += lu0.unswitched_loops;
            }
            let dt0 = run_dispatch_pass(&program, code, &options.target);
            if !dt0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, dt0.edits) {
                const_fold_sites += dt0.lowered_sites;
            }
        }
        let gm0 = run_guard_merge_pass_for_target(&program, code, &options.target);
        let gm0_sites = gm0.total_sites();
        if !gm0.edits.is_empty() && merge_non_overlapping_edits(&mut batch_edits, gm0.edits) {
            const_fold_sites += gm0_sites;
        }
        if !batch_edits.is_empty() {
            first_dirty = Some((21, batch_edits));
        }
    }
    if first_dirty.is_none() {
        // Odin-inspired batched edit application: run SCCP + E-Graph + EarlyCSE on one AST!
        let mut batch_edits: Vec<TextEdit> = Vec::new();
        let sc0 = run_sccp_pass(&program, code);
        if !sc0.edits.is_empty() {
            const_fold_sites += sc0.compiled_sites;
            merge_non_overlapping_edits(&mut batch_edits, sc0.edits);
        }
        let eg0 = run_egraph_pass(&program, code);
        if !eg0.edits.is_empty() {
            const_fold_sites += eg0.rewritten_sites;
            merge_non_overlapping_edits(&mut batch_edits, eg0.edits);
        }
        let cs0 = run_cse_pass(&program, code);
        if !cs0.edits.is_empty() {
            const_fold_sites += cs0.eliminated_sites;
            merge_non_overlapping_edits(&mut batch_edits, cs0.edits);
        }
        if !batch_edits.is_empty() {
            first_dirty = Some((22, batch_edits));
        }
    }
    if first_dirty.is_none() {
        let lf0 = run_let_float_pass(&program, code);
        if !lf0.edits.is_empty() {
            const_fold_sites += lf0.floated_in_sites;
            first_dirty = Some((23, lf0.edits));
        }
    }
    if first_dirty.is_none() {
        let lr0 = run_lazy_rodata_pass(&program, code, &options.target);
        if !lr0.edits.is_empty() {
            const_fold_sites += lr0.deferred_literals;
            first_dirty = Some((24, lr0.edits));
        }
    }
    if first_dirty.is_none() {
        let pl0 = run_const_pool_pass(&program, code);
        if !pl0.edits.is_empty() {
            const_fold_sites += pl0.total_sites();
            first_dirty = Some((25, pl0.edits));
        }
    }
    if first_dirty.is_none() {
        let fm0 = run_fn_merge_pass_for_target(&program, code, &options.target);
        if !fm0.edits.is_empty() {
            const_fold_sites += fm0.merged_functions;
            first_dirty = Some((26, fm0.edits));
        }
    }

    let Some((mut stage, mut first_edits)) = first_dirty else {
        // ZERO optimizer edits — reuse `(allocator, program)` directly into minify!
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
        return Ok((
            FinishOutput {
                code: out_code,
                source_map: out_map,
                const_fold_sites: 0,
                const_fold_ms,
                minify_ms: round_ms(t_min.elapsed()),
            },
            false,
            false,
        ));
    };
    normalize_token_boundary_edits(code, &mut first_edits);
    let mut cur_code = {
        let candidate = apply_text_edits(code, &first_edits);
        let check_alloc = Allocator::default();
        let check_parsed = Parser::new(&check_alloc, &candidate, SourceType::mjs()).parse();
        if check_parsed.diagnostics.is_empty() {
            chain.record_with_origins(code, &first_edits, &mut origins);
            candidate
        } else {
            origins = EditOrigins::new(options.source_map_json.is_some());
            code.to_string()
        }
    };
    let mut prev_valid_code: Option<String> = None;

    // Remaining stages (`1..26`), reusing a single parsed AST across every consecutive
    // no-op stage AND batching non-overlapping edits across independent passes (Odin-style
    // re-parse elimination) before handing the final AST straight into `minify_program_with_chain`!
    // Stages:
    //   1: const_fold (after fuel_eval pass 0)
    //   2: fuel_eval (fixpoint pass 2)
    //   3: const_fold (fixpoint pass 2) + collapse_ns + devirt + uncurry
    //   4: deforest + for_of (array pipelines, Object.entries, Math.max/min, proven local for-of -> indexed for)
    //   5: ipsccp (LLVM interprocedural constant arg + pure constant return propagation)
    //   6: arg_promote (LLVM ArgumentPromotion / Flambda object & tuple arg unboxing)
    //   7: const_fold (prune dead branches unlocked by ipsccp BEFORE bag_specialize/specialize/inline!)
    //   8: bag_specialize (PureScript fresh inline callback-bag unpacking, feeds specialize/inline!)
    //   9: specialize (Zig-style mixed static/dynamic partial specialization)
    //  10: inline (target-aware small-fn inlining)
    //  11: contify + object_spread + shape_opt (closure elim + spread/assign + V8 delete->void 0)
    //  12: sroa + trmc (must run before buffer_reclaim so scalarized bindings never get dangling void 0 drops)
    //  13: capture_project (closure & Promise .then field projection — unlocks context_split & buffer_reclaim!)
    //  14: context_split (shared FunctionContext/JSLexicalEnvironment factory isolation)
    //  15: buffer_reclaim (ArrayBuffer transfer(0) + universal dead async param & multi-decl/try pre_await_drop)
    //  16: regexp_specialize + rodata + typed_array (RegExp -> string ops + RODATA + TypedArray bulk set/fill/subarray)
    //  17: string_build + string_unpin (ConsString loop->join + sliced-string/regex/subarray anti-pinning)
    //  18: lambda_lift (GHC general zero-local-capture closure hoisting & deduplication)
    //  19: licm (stateless TextEncoder/RegExp/Intl/Set/Map + PureScript closed HOF callback hoisting)
    //  20: loop_unswitch + dispatch + guard_merge (loop unswitching + lookup tables + optional-chain/guard merging)
    //  21: batched local fold: sccp (with interproc return shapes + Erlang beam_ssa_type + bs_match + ??) + egraph + EarlyCSE
    //  22: let_float (GHC Float-In sinking pure/allocating consts past early-exit guards & into single branches)
    //  23: lazy_rodata (lazy memoized large static literals >= 2 KB: lazy_lit on V8, lazy_json on JSC)
    //  24: const_pool (stateless RegExp literal dedup & long string constant pooling)
    //  25: fn_merge (generalized alpha-normalized + constant-parameterized function merging)
    //  26: done -> minify
    while stage < 26 {
        let iter_alloc = Allocator::default();
        let parsed = Parser::new(&iter_alloc, &cur_code, SourceType::mjs()).parse();
        // Soundness guard (Audit #17 P0.1): if the previous stage introduced ANY parse diagnostic
        // or panic, roll back `cur_code` and `chain` to the last known-valid program and continue
        // from the next stage rather than corrupting or silently emitting 0 bytes!
        if !parsed.diagnostics.is_empty()
            && let Some(prev) = prev_valid_code.take()
        {
            cur_code = prev;
            chain.pop_pass();
            continue;
        }
        let mut next_code: Option<String> = None;

        while stage < 26 {
            let edits = match stage {
                0 => {
                    let mut batch = Vec::new();
                    let lc = run_lazy_cjs_pass(&parsed.program, &cur_code);
                    if !lc.edits.is_empty() {
                        const_fold_sites += lc.deferred_modules;
                        batch = lc.edits;
                    } else {
                        let fe = run_fuel_eval_pass(&parsed.program, &cur_code);
                        if !fe.edits.is_empty() {
                            fe0_fired = true;
                            const_fold_sites += fe.compiled_sites;
                            batch = fe.edits;
                        }
                    }
                    stage = 1;
                    batch
                }
                1 => {
                    let cf = run_const_fold_pass(&parsed.program, &cur_code);
                    const_fold_sites += cf.compiled_sites;
                    stage = 2;
                    cf.edits
                }
                2 => {
                    let fe = run_fuel_eval_pass(&parsed.program, &cur_code);
                    const_fold_sites += fe.compiled_sites;
                    stage = 3;
                    fe.edits
                }
                3 => {
                    let mut batch = Vec::new();
                    let cf = run_const_fold_pass(&parsed.program, &cur_code);
                    const_fold_sites += cf.compiled_sites;
                    merge_non_overlapping_edits(&mut batch, cf.edits);
                    let cn = run_collapse_ns_pass(&parsed.program, &cur_code);
                    const_fold_sites += cn.collapsed_sites;
                    merge_non_overlapping_edits(&mut batch, cn.edits);
                    let dv = run_devirt_pass_for_target(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += dv.devirtualized_calls;
                    merge_non_overlapping_edits(&mut batch, dv.edits);
                    let uc = run_uncurry_pass_for_target(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += uc.uncurried_functions;
                    merge_non_overlapping_edits(&mut batch, uc.edits);
                    stage = 4;
                    batch
                }
                4 => {
                    stage = 5;
                    if is_size_preset {
                        Vec::new()
                    } else {
                        let mut batch = Vec::new();
                        let df = run_deforest_mapped(&parsed.program, &cur_code, &options.target, &mut origins);
                        if !df.edits.is_empty() && merge_non_overlapping_edits(&mut batch, df.edits) {
                            const_fold_sites += df.compiled_sites;
                        }
                        let fo = run_for_of_pass(&parsed.program, &cur_code);
                        if !fo.edits.is_empty() && merge_non_overlapping_edits(&mut batch, fo.edits) {
                            const_fold_sites += fo.lowered_loops;
                        }
                        batch
                    }
                }
                5 => {
                    let ip = run_ipsccp_pass(&parsed.program, &cur_code);
                    const_fold_sites += ip.propagated_params + ip.folded_returns;
                    stage = 6;
                    ip.edits
                }
                6 => {
                    let ap = run_arg_promote_pass(&parsed.program, &cur_code);
                    const_fold_sites += ap.promoted_params;
                    stage = 7;
                    ap.edits
                }
                7 => {
                    let cf = run_const_fold_pass(&parsed.program, &cur_code);
                    const_fold_sites += cf.compiled_sites;
                    stage = 8;
                    cf.edits
                }
                8 => {
                    stage = 9;
                    if is_size_preset {
                        Vec::new()
                    } else {
                        let bs = run_bag_specialize_pass(&parsed.program, &cur_code, &options.target);
                        const_fold_sites += bs.specialized_clones + bs.rewritten_calls;
                        bs.edits
                    }
                }
                9 => {
                    stage = 10;
                    if is_size_preset {
                        Vec::new()
                    } else {
                        let sp = run_specialize_pass_for_target(&parsed.program, &cur_code, &options.target);
                        const_fold_sites += sp.specialized_clones;
                        sp.edits
                    }
                }
                10 => {
                    let inl = run_inline_mapped(&parsed.program, &cur_code, &options.target, &mut origins);
                    const_fold_sites += inl.compiled_sites;
                    stage = 11;
                    inl.edits
                }
                11 => {
                    let mut batch = Vec::new();
                    let ct = run_contify_pass_for_target(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += ct.eliminated_closures;
                    merge_non_overlapping_edits(&mut batch, ct.edits);
                    let os = run_object_spread_pass(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += os.total_sites();
                    merge_non_overlapping_edits(&mut batch, os.edits);
                    let so = run_shape_opt_pass(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += so.deletes_eliminated;
                    merge_non_overlapping_edits(&mut batch, so.edits);
                    stage = 12;
                    batch
                }
                12 => {
                    let mut batch = Vec::new();
                    let sr = run_sroa_pass(&parsed.program, &cur_code);
                    if !sr.edits.is_empty() && merge_non_overlapping_edits(&mut batch, sr.edits) {
                        const_fold_sites += sr.scalarized_sites;
                    }
                    if !is_size_preset {
                        let tc = run_trmc_mapped(&parsed.program, &cur_code, &mut origins);
                        if !tc.edits.is_empty() && merge_non_overlapping_edits(&mut batch, tc.edits) {
                            const_fold_sites += tc.compiled_sites;
                        }
                    }
                    stage = 13;
                    batch
                }
                13 => {
                    let cp = run_capture_project_pass(&parsed.program, &cur_code);
                    const_fold_sites += cp.projected_closures;
                    stage = 14;
                    cp.edits
                }
                14 => {
                    stage = 15;
                    if options.target.optimize == OptimizePreset::Size {
                        Vec::new()
                    } else {
                        let cs = run_context_split_mapped(&parsed.program, &cur_code, &mut origins);
                        const_fold_sites += cs.split_closures;
                        cs.edits
                    }
                }
                15 => {
                    let br = run_buffer_reclaim_pass(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += br.auto_free_sites + br.pre_await_drop_sites;
                    stage = 16;
                    br.edits
                }
                16 => {
                    let mut batch = Vec::new();
                    let rx = run_regexp_specialize_pass(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += rx.total_sites();
                    merge_non_overlapping_edits(&mut batch, rx.edits);
                    let ro = run_rodata_pass(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += ro.total_sites();
                    merge_non_overlapping_edits(&mut batch, ro.edits);
                    let ta = run_typed_array_pass(&parsed.program, &cur_code);
                    const_fold_sites += ta.total_sites();
                    merge_non_overlapping_edits(&mut batch, ta.edits);
                    stage = 17;
                    batch
                }
                17 => {
                    stage = 18;
                    if options.target.optimize == OptimizePreset::Size {
                        Vec::new()
                    } else {
                        let mut batch = Vec::new();
                        let sb = run_string_build_pass(&parsed.program, &cur_code);
                        const_fold_sites += sb.rewritten_loops;
                        merge_non_overlapping_edits(&mut batch, sb.edits);
                        let su = run_string_unpin_pass(&parsed.program, &cur_code, &options.target);
                        let su_sites = su.unpinned_slices + su.unpinned_subarrays;
                        if !su.edits.is_empty()
                            && (options.target.optimize == OptimizePreset::Speed || su_sites >= 8)
                            && merge_non_overlapping_edits(&mut batch, su.edits)
                        {
                            const_fold_sites += su_sites;
                        }
                        batch
                    }
                }
                18 => {
                    let ll = run_lambda_lift_mapped(&parsed.program, &cur_code, &options.target, &mut origins);
                    const_fold_sites += ll.hoisted_closures;
                    stage = 19;
                    ll.edits
                }
                19 => {
                    let lc = run_licm_mapped(&parsed.program, &cur_code, &options.target, &mut origins);
                    const_fold_sites += lc.hoisted_sites;
                    stage = 20;
                    lc.edits
                }
                20 => {
                    let mut batch = Vec::new();
                    if !is_size_preset {
                        let lu = run_loop_unswitch_pass(&parsed.program, &cur_code, &options.target);
                        if !lu.edits.is_empty() && merge_non_overlapping_edits(&mut batch, lu.edits) {
                            const_fold_sites += lu.unswitched_loops;
                        }
                        let dt = run_dispatch_pass(&parsed.program, &cur_code, &options.target);
                        if !dt.edits.is_empty() && merge_non_overlapping_edits(&mut batch, dt.edits) {
                            const_fold_sites += dt.lowered_sites;
                        }
                    }
                    let gm = run_guard_merge_pass_for_target(&parsed.program, &cur_code, &options.target);
                    let gm_sites = gm.total_sites();
                    if !gm.edits.is_empty() && merge_non_overlapping_edits(&mut batch, gm.edits) {
                        const_fold_sites += gm_sites;
                    }
                    stage = 21;
                    batch
                }
                21 => {
                    let mut batch = Vec::new();
                    let sc = run_sccp_pass(&parsed.program, &cur_code);
                    const_fold_sites += sc.compiled_sites;
                    merge_non_overlapping_edits(&mut batch, sc.edits);
                    let eg = run_egraph_pass(&parsed.program, &cur_code);
                    const_fold_sites += eg.rewritten_sites;
                    merge_non_overlapping_edits(&mut batch, eg.edits);
                    let cs = run_cse_pass(&parsed.program, &cur_code);
                    const_fold_sites += cs.eliminated_sites;
                    merge_non_overlapping_edits(&mut batch, cs.edits);
                    stage = 22;
                    batch
                }
                22 => {
                    let lf = run_let_float_pass(&parsed.program, &cur_code);
                    const_fold_sites += lf.floated_in_sites;
                    stage = 23;
                    lf.edits
                }
                23 => {
                    let lr = run_lazy_rodata_pass(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += lr.deferred_literals;
                    stage = 24;
                    lr.edits
                }
                24 => {
                    let pl = run_const_pool_pass(&parsed.program, &cur_code);
                    const_fold_sites += pl.total_sites();
                    stage = 25;
                    pl.edits
                }
                25 => {
                    let fm = run_fn_merge_pass_for_target(&parsed.program, &cur_code, &options.target);
                    const_fold_sites += fm.merged_functions;
                    stage = 26;
                    fm.edits
                }
                _ => {
                    stage = 26;
                    Vec::new()
                }
            };
            if !edits.is_empty() {
                let mut edits = edits;
                normalize_token_boundary_edits(&cur_code, &mut edits);
                chain.record_with_origins(&cur_code, &edits, &mut origins);
                prev_valid_code = Some(cur_code.clone());
                next_code = Some(apply_text_edits(&cur_code, &edits));
                break;
            }
        }

        if let Some(updated) = next_code {
            cur_code = updated;
        } else {
            // Reached stage 9 with no edits on `parsed.program` — reuse it directly for minify!
            let const_fold_ms = round_ms(t_cf.elapsed());
            let t_min = Instant::now();
            let (out_code, out_map) = if options.minify || options.source_map_json.is_some() {
                let chain_ctx = ChainedSourceContext {
                    original_bundle: initial_code,
                    post_edit_code: &cur_code,
                    chain,
                };
                let min_out = minify_program_with_chain(
                    &iter_alloc,
                    parsed.program,
                    &cur_code,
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
                (cur_code, None)
            };
            return Ok((
                FinishOutput {
                    code: out_code,
                    source_map: out_map,
                    const_fold_sites,
                    const_fold_ms,
                    minify_ms: round_ms(t_min.elapsed()),
                },
                fe0_fired,
                true,
            ));
        }
    }

    // Verify final post-edit buffer parses cleanly before handing to minify (Audit #17 P0.1).
    if let Some(prev) = prev_valid_code.take() {
        let final_alloc = Allocator::default();
        let final_parsed = Parser::new(&final_alloc, &cur_code, SourceType::mjs()).parse();
        if !final_parsed.diagnostics.is_empty() {
            cur_code = prev;
            chain.pop_pass();
        }
    }

    let const_fold_ms = round_ms(t_cf.elapsed());
    let t_min = Instant::now();
    let (out_code, out_map) = if options.minify || options.source_map_json.is_some() {
        let chain_ctx = ChainedSourceContext {
            original_bundle: initial_code,
            post_edit_code: &cur_code,
            chain,
        };
        let min_out = minify_js_with_parsed_chain(
            &cur_code,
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
        if has_leading_bun_pragma(initial_code) || has_leading_bun_pragma(&cur_code) {
            let bun_alloc = Allocator::default();
            let bun_parsed = Parser::new(&bun_alloc, &cur_code, SourceType::mjs()).parse();
            let allow_pragma = bun_parsed.diagnostics.is_empty()
                && !has_non_ascii_tagged_template(&bun_parsed.program);
            apply_bun_pragma_and_ascii(
                &mut cur_code,
                None,
                has_leading_bun_pragma(initial_code) && allow_pragma,
            );
        }
        (cur_code, None)
    };
    Ok((
        FinishOutput {
            code: out_code,
            source_map: out_map,
            const_fold_sites,
            const_fold_ms,
            minify_ms: round_ms(t_min.elapsed()),
        },
        fe0_fired,
        true,
    ))
}

/// Atomic edit batcher: merges edits from a subsequent independent pass into `acc` ONLY IF
/// the ENTIRE incoming batch is disjoint from `acc` (including same-offset point insertions).
/// Rejecting the whole incoming batch on any conflict guarantees multi-edit passes (e.g. a
/// hoisted declaration + multiple reference rewrites) are never partially applied!
/// Atomically merge `incoming` edits into `acc` ONLY if zero edits in `incoming` overlap
/// or share an insertion point with `acc`. Returns `true` iff `incoming` was accepted so
/// callers only attribute statistics for accepted pass batches (Audit #17 C10).
fn merge_non_overlapping_edits(acc: &mut Vec<TextEdit>, incoming: Vec<TextEdit>) -> bool {
    if incoming.is_empty() {
        return false;
    }
    if acc.is_empty() {
        *acc = incoming;
        return true;
    }
    let any_conflict = incoming.iter().any(|edit| {
        acc.iter().any(|existing| {
            if existing.start == existing.end && edit.start == edit.end {
                existing.start == edit.start
            } else if existing.start == existing.end {
                existing.start >= edit.start && existing.start <= edit.end
            } else if edit.start == edit.end {
                edit.start >= existing.start && edit.start <= existing.end
            } else {
                existing.start < edit.end && edit.start < existing.end
            }
        })
    });
    if !any_conflict {
        acc.extend(incoming);
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_from_code(
    code: &str,
    initial_code: &str,
    bundle_code: &str,
    chain: &mut EditOffsetChain,
    options: &CompileOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
    allow_dm_guard: bool,
    allow_passthrough: bool,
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
    if let Some(err) = parsed.diagnostics.into_iter().next() {
        return Err(CompileError::Parse {
            stage: crate::error::CompileStage::Minify,
            source: Box::new(err),
        });
    }
    finish_from_parsed(
        &alloc,
        parsed.program,
        code,
        initial_code,
        bundle_code,
        chain,
        options,
        parsed_input_map,
        allow_dm_guard,
        allow_passthrough,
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
        erasure_init_markers: ad_state.erasure_init_markers,
        erasure_decl_markers: ad_state.erasure_decl_markers,
    }
}

fn collect_removable_import_locals(
    imports: Option<&ChunkImportProvenance>,
    erased_packages: &FxHashSet<String>,
) -> FxHashSet<String> {
    let mut removable = FxHashSet::default();
    let Some(imp) = imports else {
        return removable;
    };
    if erased_packages.is_empty() {
        return removable;
    }
    for (local, origin) in &imp.symbols {
        if erased_packages.contains(&origin.package) {
            removable.insert(local.clone());
        }
    }
    for (ns_name, ns) in &imp.namespaces {
        let all_erased = ns
            .sole_package
            .as_ref()
            .is_some_and(|p| erased_packages.contains(p))
            || (!ns.members.is_empty()
                && ns
                    .members
                    .values()
                    .all(|o| erased_packages.contains(&o.package)));
        if all_erased {
            removable.insert(ns_name.clone());
        }
    }
    removable
}

/// Run the full native Rust post-bundle compilation pipeline on `bundle_code`.
pub fn compile_bundle(
    bundle_code: &str,
    adapters: &[&dyn BundleAdapter],
    options: &CompileOptions<'_>,
) -> Result<CompileResult, CompileError> {
    compile_bundle_with_hints(
        bundle_code,
        adapters,
        options,
        &CrossChunkCompileHints::default(),
    )
}

/// Run the full native Rust post-bundle compilation pipeline on `bundle_code`, enriched with
/// whole-directory cross-chunk ESM import provenance (Pass 2) and optional dead-export /
/// producer-erasure hints (Pass 3).
pub fn compile_bundle_with_hints(
    bundle_code: &str,
    adapters: &[&dyn BundleAdapter],
    options: &CompileOptions<'_>,
    hints: &CrossChunkCompileHints<'_>,
) -> Result<CompileResult, CompileError> {
    let t_total = Instant::now();
    let initial_code = strip_sourcemap_comment(bundle_code);
    let mut cur_code = initial_code.clone();
    let mut chain = EditOffsetChain::new();
    let empty_targets_default = FxHashSet::default();
    let empty_targets = hints.empty_import_targets.unwrap_or(&empty_targets_default);

    let t_prov = Instant::now();
    let provenance = match (options.source_map_json, hints.imports) {
        (Some(json), Some(imp)) if !imp.is_empty() => {
            Some(ProvenanceIndex::from_json_str(&cur_code, json)?.with_cross_chunk_imports(imp.clone()))
        }
        (Some(json), _) => Some(ProvenanceIndex::from_json_str(&cur_code, json)?),
        (None, Some(imp)) if !imp.is_empty() => {
            Some(ProvenanceIndex::from_cross_chunk_imports(imp.clone()))
        }
        (None, _) => None,
    };
    let provenance_ms = round_ms(t_prov.elapsed());
    let parsed_input_map = provenance.as_ref().and_then(ProvenanceIndex::source_map);
    let cross_chunk_only_prov = provenance.as_ref().and_then(ProvenanceIndex::without_sourcemap);

    let mut ad_state = AdapterPhaseState::new();
    let mut prov_valid = provenance.is_some();

    // Audit #17 C11: Classic script detection — if input is a non-.mjs file that either fails
    // ESM parsing while parsing cleanly as a classic script (e.g. `var await = 5;`) OR contains
    // top-level classic global `var`/`function` declarations with zero ESM/CJS syntax, bypass
    // module-mode optimization/erasure so global script bindings are never dropped or lost!
    if !options.file_path.ends_with(".mjs") && !options.file_path.ends_with(".mts") {
        let alloc_cs = Allocator::default();
        let mjs_parsed = Parser::new(&alloc_cs, &cur_code, SourceType::mjs()).parse();
        let bypass_reason = if !mjs_parsed.diagnostics.is_empty() {
            let alloc_sc = Allocator::default();
            let script_parsed = Parser::new(&alloc_sc, &cur_code, SourceType::script()).parse();
            if script_parsed.diagnostics.is_empty() {
                Some("classic script syntax (non-ESM); bypassing module optimizer")
            } else {
                None
            }
        } else {
            let has_esm = mjs_parsed.program.body.iter().any(|s| {
                matches!(
                    s,
                    oxc_ast::ast::Statement::ImportDeclaration(_)
                        | oxc_ast::ast::Statement::ExportDeclaration(_)
                        | oxc_ast::ast::Statement::ExportNamedDeclaration(_)
                        | oxc_ast::ast::Statement::ExportDefaultDeclaration(_)
                        | oxc_ast::ast::Statement::ExportAllDeclaration(_)
                )
            });
            let has_cjs = cur_code.contains("module.exports")
                || cur_code.contains("exports.")
                || cur_code.contains("require(");
            let has_classic_globals = mjs_parsed.program.body.iter().any(|s| match s {
                oxc_ast::ast::Statement::FunctionDeclaration(_) => true,
                oxc_ast::ast::Statement::VariableDeclaration(vd) => {
                    vd.kind == oxc_ast::ast::VariableDeclarationKind::Var
                }
                _ => false,
            });
            if !has_esm && !has_cjs && has_classic_globals {
                Some("classic script globals; bypassing module-mode optimizer")
            } else {
                None
            }
        };
        if let Some(reason) = bypass_reason {
            ad_state.diagnostics.push(Diagnostic::fallback(
                "alloyc",
                "classic-script",
                reason,
                None,
            ));
            return Ok(build_compile_result(
                bundle_code,
                options,
                t_total,
                provenance_ms,
                ad_state,
                0,
                0.0,
                FinishOutput {
                    // No transformation took place. Pass the matching input map
                    // through so callers can emit it alongside the relocated script.
                    code: if options.source_map_json.is_some() {
                        initial_code
                    } else {
                        bundle_code.to_string()
                    },
                    source_map: options.source_map_json.map(str::to_owned),
                    const_fold_sites: 0,
                    const_fold_ms: 0.0,
                    minify_ms: 0.0,
                },
            ));
        }
    }

    // Pass 3 pre-step: strip exports proven dead across the directory so downstream dead-library
    // erasure on this producer chunk can drop unreachable library declarations.
    if let Some(dead_exports) = hints.dead_exports
        && !dead_exports.is_empty()
    {
        let alloc_exp = Allocator::default();
        let parsed_exp = Parser::new(&alloc_exp, &cur_code, SourceType::mjs()).parse();
        let exp_edits =
            compute_dead_export_edits(&parsed_exp.program, &cur_code, dead_exports, empty_targets);
        if !exp_edits.is_empty() {
            chain.record_pass(&cur_code, &exp_edits);
            cur_code = apply_text_edits(&cur_code, &exp_edits);
            prov_valid = false;
        }
    }

    let has_post_hints = hints.extra_erased_packages.is_some_and(|s| !s.is_empty())
        || !empty_targets.is_empty();

    if options.enable_adapters && !adapters.is_empty() {
        let mut idx = 0usize;
        let mut origins = EditOrigins::new(options.source_map_json.is_some());

        // Initial parse: runs pre_normalize and all leading no-op adapters on a single AST!
        // If NO adapter emits edits and no Pass 3 hints are active, reuse this exact AST
        // directly for const-fold & minify (ZERO re-parses!).
        let initial_edits = {
            let t_p0 = Instant::now();
            let alloc0 = Allocator::default();
            let parsed0 = Parser::new(&alloc0, &cur_code, SourceType::mjs()).parse();
            ad_state.parse_ms += round_ms(t_p0.elapsed());
            if let Some(err) = parsed0.diagnostics.into_iter().next() {
                return Err(CompileError::Parse {
                    stage: crate::error::CompileStage::Minify,
                    source: Box::new(err),
                });
            }

            let t_ad = Instant::now();
            let ctx0 = AdapterContext {
                source: &cur_code,
                program: &parsed0.program,
                provenance: if prov_valid {
                    provenance.as_ref()
                } else {
                    cross_chunk_only_prov.as_ref()
                },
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
                    let res = origins.transform(*adapter, &ctx0);
                    ad_state.adapters_ms += round_ms(t_ad_i.elapsed());
                    idx = i + 1;
                    if let Some(edits) =
                        ad_state.record_adapter_result(adapter.name(), res, &chain)
                    {
                        first_edits = Some(edits);
                        break;
                    }
                }
                if first_edits.is_none() && !has_post_hints {
                    let allow_dm = options.target.enforce_generic_gzip_budget();
                    let allow_pt = allow_dm && ad_state.adapter_sites == 0;
                    let finish = finish_from_parsed(
                        &alloc0,
                        parsed0.program,
                        &cur_code,
                        &initial_code,
                        bundle_code,
                        &mut chain,
                        options,
                        parsed_input_map,
                        allow_dm,
                        allow_pt,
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

        if let Some(mut edits) = initial_edits {
            normalize_token_boundary_edits(&cur_code, &mut edits);
            chain.record_with_origins(&cur_code, &edits, &mut origins);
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
                    provenance: if prov_valid {
                        provenance.as_ref()
                    } else {
                        cross_chunk_only_prov.as_ref()
                    },
                    target: &options.target,
                };

                let mut applied_edits = None;
                while idx < adapters.len() {
                    let adapter = adapters[idx];
                    let t_ad = Instant::now();
                    let res = origins.transform(adapter, &ctx_a);
                    ad_state.adapters_ms += round_ms(t_ad.elapsed());
                    idx += 1;
                    if let Some(edits) =
                        ad_state.record_adapter_result(adapter.name(), res, &chain)
                    {
                        applied_edits = Some(edits);
                        break;
                    }
                }

                if applied_edits.is_none()
                    && !has_post_hints
                    && hints.imports.is_none_or(ChunkImportProvenance::is_empty)
                {
                    if ad_state.erased_packages.is_empty() {
                        let allow_dm = options.target.enforce_generic_gzip_budget();
                        let allow_pt = allow_dm && ad_state.adapter_sites == 0;
                        let finish = finish_from_parsed(
                            &alloc_a,
                            parsed_a.program,
                            &cur_code,
                            &initial_code,
                            bundle_code,
                            &mut chain,
                            options,
                            parsed_input_map,
                            allow_dm,
                            allow_pt,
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
                    // All remaining adapters were no-ops, so `parsed_a` is ALREADY the exact
                    // parsed AST for `cur_code` — run dead-library erasure directly on it
                    // (eliminating a full-bundle Oxc re-parse!).
                    let t_erase = Instant::now();
                    let markers = ErasureMarkers {
                        init_markers: &ad_state.erasure_init_markers,
                        decl_markers: &ad_state.erasure_decl_markers,
                    };
                    let out = compute_dead_library_erase_with_chain(
                        &parsed_a.program,
                        &cur_code,
                        &ad_state.erased_packages,
                        &markers,
                        provenance.as_ref(),
                        0,
                        Some(&chain),
                    );
                    if out.edits.is_empty() {
                        let erase_ms = round_ms(t_erase.elapsed());
                        let allow_dm = options.target.enforce_generic_gzip_budget();
                        let allow_pt = allow_dm && ad_state.adapter_sites == 0;
                        let finish = finish_from_parsed(
                            &alloc_a,
                            parsed_a.program,
                            &cur_code,
                            &initial_code,
                            bundle_code,
                            &mut chain,
                            options,
                            parsed_input_map,
                            allow_dm,
                            allow_pt,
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
                    let erased_code = apply_text_edits(&cur_code, &out.edits);
                    let erase_ms = round_ms(t_erase.elapsed());
                    let allow_dm = options.target.enforce_generic_gzip_budget();
                    let allow_pt =
                        allow_dm && ad_state.adapter_sites == 0 && out.deleted_statements == 0;
                    let finish = finish_from_code(
                        &erased_code,
                        &initial_code,
                        bundle_code,
                        &mut chain,
                        options,
                        parsed_input_map,
                        allow_dm,
                        allow_pt,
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
                applied_edits
            };
            if let Some(mut edits) = pending {
                normalize_token_boundary_edits(&cur_code, &mut edits);
                chain.record_with_origins(&cur_code, &edits, &mut origins);
                cur_code = apply_text_edits(&cur_code, &edits);
                prov_valid = false;
            }
        }
    }

    // Merge Pass 3 cross-chunk producer erasure packages & adapter-supplied markers.
    if let Some(extra_pkgs) = hints.extra_erased_packages {
        ad_state.erased_packages.extend(extra_pkgs.iter().cloned());
    }
    ad_state
        .erasure_init_markers
        .extend_from_slice(hints.extra_init_markers);
    ad_state
        .erasure_decl_markers
        .extend_from_slice(hints.extra_decl_markers);

    // Sweep dead cross-chunk import specifiers whose package was erased (and any bare imports
    // targeting chunks that became completely empty in Pass 3).
    let removable_locals = collect_removable_import_locals(hints.imports, &ad_state.erased_packages);
    if !removable_locals.is_empty() || !empty_targets.is_empty() {
        let alloc_imp = Allocator::default();
        let parsed_imp = Parser::new(&alloc_imp, &cur_code, SourceType::mjs()).parse();
        let imp_edits =
            compute_dead_import_edits(&parsed_imp.program, &cur_code, &removable_locals, empty_targets);
        if !imp_edits.is_empty() {
            chain.record_pass(&cur_code, &imp_edits);
            cur_code = apply_text_edits(&cur_code, &imp_edits);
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
        // Map verbatim post-adapter byte offsets back to original SourceMap V3 provenance
        // via EditOffsetChain (`map_verbatim_to_original` returns `None` for synthesized edits).
        let erase_prov = provenance.as_ref();
        let erase_chain = if erase_prov.is_some() {
            Some(&chain)
        } else {
            None
        };
        let out = compute_dead_library_erase_with_chain(
            &parsed_e.program,
            &cur_code,
            &ad_state.erased_packages,
            &markers,
            erase_prov,
            0,
            erase_chain,
        );
        if out.edits.is_empty() {
            let erase_ms = round_ms(t_erase.elapsed());
            let allow_dm = options.target.enforce_generic_gzip_budget();
            let allow_pt = allow_dm && ad_state.adapter_sites == 0;
            let finish = finish_from_parsed(
                &alloc_e,
                parsed_e.program,
                &cur_code,
                &initial_code,
                bundle_code,
                &mut chain,
                options,
                parsed_input_map,
                allow_dm,
                allow_pt,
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
        let allow_dm = options.target.enforce_generic_gzip_budget();
        let allow_pt = allow_dm && ad_state.adapter_sites == 0 && out.deleted_statements == 0;
        let finish = finish_from_code(
            &cur_code,
            &initial_code,
            bundle_code,
            &mut chain,
            options,
            parsed_input_map,
            allow_dm,
            allow_pt,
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
    let allow_dm = options.target.enforce_generic_gzip_budget();
    let allow_pt = allow_dm && ad_state.adapter_sites == 0;
    let finish = finish_from_code(
        &cur_code,
        &initial_code,
        bundle_code,
        &mut chain,
        options,
        parsed_input_map,
        allow_dm,
        allow_pt,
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
