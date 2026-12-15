use crate::diagnostics_fmt::{build_file_report, DirectoryReport, FileReport, SavingsSummary};
use crate::error::CliError;
use crate::map_output::{encode_component, relocate_map};
use alloyc_adapter::{
    extract_chunk_module_info, find_bare_empty_import_specifiers, normalize_chunk_path,
    scan_chunk_import_usage, AdapterContext,
    BundleAdapter, ChunkImportProvenance, ChunkModuleInfo, ChunkUsageSnapshot, CrossChunkGraph,
    DiagnosticKind, ProvenanceIndex,
};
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
use alloyc_air::TargetProfile;
use alloyc_mir::apply_text_edits;
use alloyc_opt::esm_sweep::{compute_dead_export_edits, compute_dead_import_edits};
use alloyc_opt::{
    compile_bundle_with_hints, CompileOptions, CompileResult, CrossChunkCompileHints,
};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Copy)]
pub struct DirCompileConfig {
    pub target: TargetProfile,
    pub enable_adapters: bool,
    pub enable_const_fold: bool,
    pub minify: bool,
    pub no_sourcemap: bool,
    pub compute_gzip_stats: bool,
}

#[derive(Debug, Default)]
pub struct DiscoveredFiles {
    /// Relative paths (from input root) of JS chunks to compile.
    pub js_chunks: Vec<PathBuf>,
    /// Relative paths (from input root) of non-JS assets to preserve/copy verbatim.
    pub assets: Vec<PathBuf>,
}

struct LoadedChunk {
    rel_path: PathBuf,
    norm_path: String,
    in_path: PathBuf,
    input_code: String,
    source_map_json: Option<String>,
}

struct CompiledChunk {
    imports: ChunkImportProvenance,
    res: CompileResult,
}

struct Pass3Markers {
    packages: FxHashSet<String>,
    init_markers: Vec<&'static str>,
    decl_markers: Vec<&'static str>,
}

pub fn is_js_chunk_name(name: &str) -> bool {
    let is_js = name.ends_with(".js") || name.ends_with(".mjs") || name.ends_with(".cjs");
    is_js
        && !name.ends_with(".opt.js")
        && !name.ends_with(".opt.mjs")
        && !name.ends_with(".opt.cjs")
}

pub fn sourcemap_path_for(js_path: &Path) -> PathBuf {
    let mut os = js_path.as_os_str().to_os_string();
    os.push(".map");
    PathBuf::from(os)
}


fn collect_recursive(
    root: &Path,
    current: &Path,
    exclude_dir: Option<&Path>,
    all_files: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    let entries = fs::read_dir(current).map_err(|source| CliError::ReadDir {
        path: current.to_path_buf(),
        source,
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|source| CliError::ReadDir {
            path: current.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.is_dir() {
            let is_git = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == ".git");
            let is_excluded = exclude_dir.is_some_and(|ex| {
                path == ex
                    || fs::canonicalize(&path)
                        .ok()
                        .is_some_and(|canon| canon == ex)
            });
            if !is_git && !is_excluded {
                collect_recursive(root, &path, exclude_dir, all_files)?;
            }
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            all_files.push(rel.to_path_buf());
        }
    }
    Ok(())
}

pub fn discover_directory_files(root: &Path) -> Result<DiscoveredFiles, CliError> {
    discover_directory_files_excluding(root, None)
}

pub fn discover_directory_files_excluding(
    root: &Path,
    exclude_output_dir: Option<&Path>,
) -> Result<DiscoveredFiles, CliError> {
    let canon_root = fs::canonicalize(root).ok();
    let canon_exclude = exclude_output_dir.and_then(|ex| {
        let resolved = fs::canonicalize(ex).unwrap_or_else(|_| {
            if ex.is_absolute() {
                ex.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(ex))
                    .unwrap_or_else(|_| ex.to_path_buf())
            }
        });
        // Never exclude root itself (in-place mode `-o dist` with input `dist`).
        if canon_root.as_deref() == Some(resolved.as_path()) || root == ex {
            None
        } else {
            Some(resolved)
        }
    });
    let mut all_files = Vec::new();
    collect_recursive(root, root, canon_exclude.as_deref(), &mut all_files)?;
    all_files.sort();

    let mut js_chunks = Vec::new();
    let mut chunk_maps: HashSet<PathBuf> = HashSet::new();
    for rel in &all_files {
        let is_chunk = rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_js_chunk_name);
        if is_chunk {
            js_chunks.push(rel.clone());
            chunk_maps.insert(sourcemap_path_for(rel));
        }
    }

    let mut assets = Vec::new();
    let chunk_set: HashSet<&PathBuf> = js_chunks.iter().collect();
    for rel in &all_files {
        if !chunk_set.contains(rel) && !chunk_maps.contains(rel) {
            assets.push(rel.clone());
        }
    }

    Ok(DiscoveredFiles { js_chunks, assets })
}

pub fn write_compiled_chunk(
    out_path: &Path,
    code: &str,
    source_map: Option<&str>,
    input_map_path: &Path,
) -> Result<(), CliError> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| CliError::WriteFile {
            path: out_path.to_path_buf(),
            source,
        })?
    }

    let mut final_code = code.to_string();
    if let Some(map_json) = source_map {
        let map_path = sourcemap_path_for(out_path);
        let map_json = relocate_map(map_json, input_map_path, out_path)?;
        fs::write(&map_path, map_json).map_err(|source| CliError::WriteFile {
            path: map_path.clone(),
            source,
        })?;
        if let Some(name) = map_path.file_name() {
            let map_name = encode_component(name);
            final_code.push_str(&format!("\n//# sourceMappingURL={map_name}\n"));
        }
    }
    fs::write(out_path, final_code).map_err(|source| CliError::WriteFile {
        path: out_path.to_path_buf(),
        source,
    })
}

fn load_chunks_parallel(
    input_dir: &Path,
    rel_paths: &[PathBuf],
    no_sourcemap: bool,
) -> Result<Vec<LoadedChunk>, CliError> {
    rel_paths
        .par_iter()
        .map(|rel_path| {
            let in_path = input_dir.join(rel_path);
            let input_code = fs::read_to_string(&in_path).map_err(|source| CliError::ReadFile {
                path: in_path.clone(),
                source,
            })?;
            let source_map_json = if no_sourcemap {
                None
            } else {
                let map_path = sourcemap_path_for(&in_path);
                if map_path.exists() {
                    Some(
                        fs::read_to_string(&map_path).map_err(|source| CliError::ReadFile {
                            path: map_path,
                            source,
                        })?,
                    )
                } else {
                    None
                }
            };
            let norm_path = normalize_chunk_path(&rel_path.to_string_lossy());
            Ok(LoadedChunk {
                rel_path: rel_path.clone(),
                norm_path,
                in_path,
                input_code,
                source_map_json,
            })
        })
        .collect()
}

/// Pass 1: Index all ESM exports, re-exports, and imports across every JS chunk in parallel,
/// combining SourceMap V3 provenance with optional adapter-discovered symbols.
fn build_cross_chunk_graph(chunks: &[LoadedChunk], config: DirCompileConfig) -> CrossChunkGraph {
    let infos: Vec<ChunkModuleInfo> = chunks
        .par_iter()
        .map(|chunk| {
            // Parse the actual chunk. A sourceMappingURL string can occur inside
            // a literal, and a trailing comment is harmless to this AST scan.
            let code = chunk.input_code.as_str();
            let alloc = Allocator::default();
            let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
            let prov = chunk
                .source_map_json
                .as_deref()
                .and_then(|json| ProvenanceIndex::from_json_str(code, json).ok());

            let mut discovered = Vec::new();
            if config.enable_adapters {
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
                let adapters: [&dyn BundleAdapter; 12] = [
                    &schema, &hono, &nextjs, &trpc, &drizzle, &xstate, &effect, &react, &solid,
                    &svelte, &angular, &vue,
                ];
                let ctx = AdapterContext {
                    source: code,
                    program: &parsed.program,
                    provenance: prov.as_ref(),
                    target: &config.target,
                };
                for adapter in adapters {
                    discovered.extend(adapter.discover_exports(&ctx));
                }
            }

            extract_chunk_module_info(&chunk.norm_path, &parsed.program, prov.as_ref(), &discovered)
        })
        .collect();

    let mut graph = CrossChunkGraph::new();
    for info in infos {
        graph.add_chunk(info);
    }
    graph.resolve_all();
    graph
}

fn compile_chunk_with_hints(
    chunk: &LoadedChunk,
    config: DirCompileConfig,
    hints: &CrossChunkCompileHints<'_>,
) -> Result<CompileResult, CliError> {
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
    let adapters: [&dyn BundleAdapter; 12] = [
        &schema, &hono, &nextjs, &trpc, &drizzle, &xstate, &effect, &react, &solid, &svelte,
        &angular, &vue,
    ];
    let file_str = chunk.rel_path.to_string_lossy();
    compile_bundle_with_hints(
        &chunk.input_code,
        &adapters,
        &CompileOptions {
            file_path: &file_str,
            source_map_json: chunk.source_map_json.as_deref(),
            target: config.target,
            enable_adapters: config.enable_adapters,
            enable_const_fold: config.enable_const_fold,
            minify: config.minify,
            compute_gzip_stats: config.compute_gzip_stats,
        },
        hints,
    )
    .map_err(|source| CliError::Compile {
        path: chunk.in_path.clone(),
        source,
    })
}

fn collect_pass3_markers(compiled: &[CompiledChunk]) -> Pass3Markers {
    let mut packages = FxHashSet::default();
    let mut init_seen = FxHashSet::default();
    let mut decl_seen = FxHashSet::default();
    let mut init_markers = Vec::new();
    let mut decl_markers = Vec::new();

    for c in compiled {
        for pkg in &c.res.stats.erased_packages {
            packages.insert(pkg.clone());
        }
        for &m in &c.res.erasure_init_markers {
            if init_seen.insert(m) {
                init_markers.push(m);
            }
        }
        for &m in &c.res.erasure_decl_markers {
            if decl_seen.insert(m) {
                decl_markers.push(m);
            }
        }
    }

    Pass3Markers {
        packages,
        init_markers,
        decl_markers,
    }
}

fn scan_usage_parallel(chunks: &[LoadedChunk], codes: &[String]) -> Vec<ChunkUsageSnapshot> {
    chunks
        .par_iter()
        .zip(codes.par_iter())
        .map(|(chunk, code)| {
            let alloc = Allocator::default();
            let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
            scan_chunk_import_usage(&chunk.norm_path, &parsed.program)
        })
        .collect()
}

/// Fixed-point Pass 3 dead-export discovery across all compiled chunks (handles arbitrary
/// re-export chains `A -> B -> C` while preserving public entry exports and dynamic targets).
fn discover_dead_exports_fixpoint(
    chunks: &[LoadedChunk],
    compiled: &[CompiledChunk],
    graph: &CrossChunkGraph,
    erased_packages: &FxHashSet<String>,
) -> Vec<FxHashSet<String>> {
    let n = chunks.len();
    let mut dead_per_chunk: Vec<FxHashSet<String>> = vec![FxHashSet::default(); n];
    if n <= 1 || erased_packages.is_empty() || graph.has_unknown_dynamic_import() {
        return dead_per_chunk;
    }

    let mut cur_codes: Vec<String> = compiled.iter().map(|c| c.res.code.clone()).collect();
    let empty_set = FxHashSet::default();
    let max_iters = n.clamp(2, 16);

    for _ in 0..max_iters {
        let snapshots = scan_usage_parallel(chunks, &cur_codes);
        if snapshots.iter().any(|s| s.has_dynamic_unknown_import) {
            return vec![FxHashSet::default(); n];
        }

        let mut live_imported: FxHashMap<String, FxHashSet<String>> = FxHashMap::default();
        let mut live_ns_targets: FxHashSet<String> = FxHashSet::default();
        for snap in &snapshots {
            for (target, name) in &snap.imported_names {
                live_imported
                    .entry(target.clone())
                    .or_default()
                    .insert(name.clone());
            }
            for target in &snap.namespace_or_star_targets {
                live_ns_targets.insert(target.clone());
            }
        }

        let mut newly_dead_chunks: Vec<usize> = Vec::new();
        for i in 0..n {
            let path = &chunks[i].norm_path;
            if live_ns_targets.contains(path) || graph.is_dynamic_import_target(path) {
                continue;
            }
            let Some(exports) = graph.chunk_exports(path) else {
                continue;
            };
            let mut added = false;
            for (exp_name, origin) in exports {
                if dead_per_chunk[i].contains(exp_name) {
                    continue;
                }
                if !erased_packages.contains(&origin.package) {
                    continue;
                }
                if !graph.was_originally_imported(path, exp_name) {
                    continue;
                }
                if !snapshots[i].exported_names.contains(exp_name) {
                    continue;
                }
                let still_live = live_imported
                    .get(path)
                    .is_some_and(|set| set.contains(exp_name));
                if !still_live {
                    dead_per_chunk[i].insert(exp_name.clone());
                    added = true;
                }
            }
            if added {
                newly_dead_chunks.push(i);
            }
        }

        if newly_dead_chunks.is_empty() {
            break;
        }

        // Update in-memory copies of chunks that just dropped exports (so barrel/re-exporter
        // chunks drop their upstream re-exports & imports before the next fixpoint iteration).
        for i in newly_dead_chunks {
            let alloc = Allocator::default();
            let parsed = Parser::new(&alloc, &cur_codes[i], SourceType::mjs()).parse();
            let exp_edits = compute_dead_export_edits(
                &parsed.program,
                &cur_codes[i],
                &dead_per_chunk[i],
                &empty_set,
            );
            if !exp_edits.is_empty() {
                cur_codes[i] = apply_text_edits(&cur_codes[i], &exp_edits);
                let removable: FxHashSet<String> = compiled[i]
                    .imports
                    .symbols
                    .iter()
                    .filter(|(_, o)| erased_packages.contains(&o.package))
                    .map(|(k, _)| k.clone())
                    .collect();
                if !removable.is_empty() {
                    let alloc2 = Allocator::default();
                    let parsed2 = Parser::new(&alloc2, &cur_codes[i], SourceType::mjs()).parse();
                    let imp_edits = compute_dead_import_edits(
                        &parsed2.program,
                        &cur_codes[i],
                        &removable,
                        &empty_set,
                    );
                    if !imp_edits.is_empty() {
                        cur_codes[i] = apply_text_edits(&cur_codes[i], &imp_edits);
                    }
                }
            }
        }
    }

    dead_per_chunk
}

fn compute_producer_erased_packages(
    chunk_path: &str,
    dead_exports: &FxHashSet<String>,
    had_fallback: bool,
    graph: &CrossChunkGraph,
    dir_erased_packages: &FxHashSet<String>,
) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    if dead_exports.is_empty() || had_fallback {
        return out;
    }
    let Some(exports) = graph.chunk_exports(chunk_path) else {
        return out;
    };

    let mut swept_pkgs = FxHashSet::default();
    let mut surviving_pkgs = FxHashSet::default();
    for (exp_name, origin) in exports {
        if dead_exports.contains(exp_name) {
            swept_pkgs.insert(origin.package.as_str());
        } else {
            surviving_pkgs.insert(origin.package.as_str());
        }
    }

    for pkg in swept_pkgs {
        if dir_erased_packages.contains(pkg) && !surviving_pkgs.contains(pkg) {
            out.insert(pkg.to_string());
        }
    }
    out
}

/// Pass 3: Sweep dead cross-chunk exports and re-compile affected producer/re-exporter chunks
/// so dead library code (e.g. a split Zod runtime) is erased cleanly with chained SourceMaps.
fn run_pass3_producer_erasure(
    chunks: &[LoadedChunk],
    compiled: &mut [CompiledChunk],
    graph: &CrossChunkGraph,
    config: DirCompileConfig,
) -> Result<Vec<bool>, CliError> {
    let mut pass3_coupled = vec![false; chunks.len()];
    if !config.enable_adapters || chunks.len() <= 1 {
        return Ok(pass3_coupled);
    }
    let markers = collect_pass3_markers(compiled);
    if markers.packages.is_empty() {
        return Ok(pass3_coupled);
    }

    let dead_per_chunk =
        discover_dead_exports_fixpoint(chunks, compiled, graph, &markers.packages);
    let affected: Vec<usize> = dead_per_chunk
        .iter()
        .enumerate()
        .filter_map(|(i, s)| (!s.is_empty()).then_some(i))
        .collect();
    if affected.is_empty() {
        return Ok(pass3_coupled);
    }
    for &i in &affected {
        pass3_coupled[i] = true;
    }

    let recompiled: Vec<(usize, CompileResult)> = affected
        .par_iter()
        .map(|&i| {
            let had_fallback = compiled[i]
                .res
                .diagnostics
                .iter()
                .any(|d| d.kind == DiagnosticKind::Fallback);
            let extra_pkgs = compute_producer_erased_packages(
                &chunks[i].norm_path,
                &dead_per_chunk[i],
                had_fallback,
                graph,
                &markers.packages,
            );
            let hints = CrossChunkCompileHints {
                imports: Some(&compiled[i].imports),
                dead_exports: Some(&dead_per_chunk[i]),
                extra_erased_packages: Some(&extra_pkgs),
                extra_init_markers: &markers.init_markers,
                extra_decl_markers: &markers.decl_markers,
                empty_import_targets: None,
            };
            let res = compile_chunk_with_hints(&chunks[i], config, &hints)?;
            Ok((i, res))
        })
        .collect::<Result<Vec<_>, CliError>>()?;

    for (i, res) in recompiled {
        compiled[i].res = res;
    }

    // If any erased producer chunk became completely empty, drop redundant bare side-effect
    // imports (`import "./empty-vendor.js";`) from consumers while preserving SourceMap chaining.
    let empty_chunks: FxHashSet<String> = chunks
        .iter()
        .zip(compiled.iter())
        .filter(|(_, c)| c.res.code.trim().is_empty())
        .map(|(ch, _)| ch.norm_path.clone())
        .collect();
    if !empty_chunks.is_empty() {
        let consumer_updates: Vec<(usize, CompileResult)> = (0..chunks.len())
            .into_par_iter()
            .filter_map(|i| {
                let alloc = Allocator::default();
                let parsed = Parser::new(&alloc, &compiled[i].res.code, SourceType::mjs()).parse();
                let empty_specs = find_bare_empty_import_specifiers(
                    &chunks[i].norm_path,
                    &parsed.program,
                    &empty_chunks,
                );
                if empty_specs.is_empty() {
                    return None;
                }
                let had_fallback = compiled[i]
                    .res
                    .diagnostics
                    .iter()
                    .any(|d| d.kind == DiagnosticKind::Fallback);
                let extra_pkgs = compute_producer_erased_packages(
                    &chunks[i].norm_path,
                    &dead_per_chunk[i],
                    had_fallback,
                    graph,
                    &markers.packages,
                );
                let hints = CrossChunkCompileHints {
                    imports: Some(&compiled[i].imports),
                    dead_exports: if dead_per_chunk[i].is_empty() {
                        None
                    } else {
                        Some(&dead_per_chunk[i])
                    },
                    extra_erased_packages: if extra_pkgs.is_empty() {
                        None
                    } else {
                        Some(&extra_pkgs)
                    },
                    extra_init_markers: &markers.init_markers,
                    extra_decl_markers: &markers.decl_markers,
                    empty_import_targets: Some(&empty_specs),
                };
                Some(compile_chunk_with_hints(&chunks[i], config, &hints).map(|r| (i, r)))
            })
            .collect::<Result<Vec<_>, CliError>>()?;
        for (i, res) in consumer_updates {
            pass3_coupled[i] = true;
            compiled[i].res = res;
        }
    }
    // Any consumer chunk whose erased_packages triggered a Pass 3 producer sweep is part of the
    // coherent cross-chunk erasure group and must stay paired with its swept producer chunk.
    for (i, comp) in compiled.iter().enumerate() {
        if !comp.res.stats.erased_packages.is_empty() {
            pass3_coupled[i] = true;
        }
    }
    Ok(pass3_coupled)
}

#[inline]
fn gzip_len(bytes: &[u8]) -> usize {
    alloyc_opt::gzip_size(bytes)
}

/// Coherent chunk-group size discipline for browser / `OptimizePreset::Size` directory builds:
/// when a chunk is NOT part of a cross-chunk Pass 3 erasure group (`!pass3_coupled[i]`) and
/// erased zero library statements locally (`deleted_library_statements == 0`), non-erasing
/// client-side adapter expansions (e.g. inline form validators while `zod` stays live in a
/// shared vendor chunk) must not inflate compressed output above the internal minifier baseline.
fn enforce_coherent_chunk_gzip_baseline(
    chunks: &[LoadedChunk],
    compiled: &mut [CompiledChunk],
    pass3_coupled: &[bool],
    config: DirCompileConfig,
) -> Result<(), CliError> {
    if !config.enable_adapters || !config.target.enforce_generic_gzip_budget() {
        return Ok(());
    }
    let min_only_cfg = DirCompileConfig {
        enable_adapters: false,
        enable_const_fold: false,
        ..config
    };
    let candidates: Vec<usize> = compiled
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let code_in = chunks[i].input_code.as_str();
            let is_minified_or_large_chunk = code_in.len() >= 2048
                || (config.minify
                    && code_in.len() >= 384
                    && code_in
                        .lines()
                        .filter(|l| {
                            let t = l.trim_start();
                            !t.is_empty() && !t.starts_with("//")
                        })
                        .count()
                        <= 3);
            if pass3_coupled[i]
                || !is_minified_or_large_chunk
                || c.res.stats.adapter_sites == 0
                || c.res.stats.deleted_library_statements > 0
            {
                return None;
            }
            let in_cost = (
                gzip_len(chunks[i].input_code.as_bytes()),
                chunks[i].input_code.len(),
            );
            let cur_cost = (
                gzip_len(c.res.code.as_bytes()),
                c.res.code.len(),
            );
            // Only replace when non-erasing adapter output actually grew larger than the input chunk
            // (e.g. standalone inline Zod validators on already-minified SPA chunks where zod remains
            // live in vendor), keeping unminified or size-reducing React VNode hoists intact!
            (cur_cost > in_cost).then_some(i)
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }

    let replacements: Vec<(usize, Option<CompileResult>)> = candidates
        .par_iter()
        .map(|&i| {
            let base = compile_chunk_with_hints(
                &chunks[i],
                min_only_cfg,
                &CrossChunkCompileHints::default(),
            )?;
            let cur_cost = (
                gzip_len(compiled[i].res.code.as_bytes()),
                compiled[i].res.code.len(),
            );
            let base_cost = (gzip_len(base.code.as_bytes()), base.code.len());
            if base_cost < cur_cost {
                Ok((i, Some(base)))
            } else {
                Ok((i, None))
            }
        })
        .collect::<Result<Vec<_>, CliError>>()?;

    for (i, maybe_base) in replacements {
        if let Some(mut base) = maybe_base {
            // Retain non-Compiled fallback/warning diagnostics from the adapter scan for auditability.
            for d in &compiled[i].res.diagnostics {
                if d.kind != DiagnosticKind::Compiled {
                    base.diagnostics.push(d.clone());
                }
            }
            compiled[i].res = base;
        }
    }
    Ok(())
}

fn copy_assets_parallel(
    input_dir: &Path,
    output_dir: &Path,
    assets: &[PathBuf],
) -> Result<usize, CliError> {
    assets.par_iter().try_for_each(|rel| {
        let from = input_dir.join(rel);
        let to = output_dir.join(rel);
        if let Some(parent) = to.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| CliError::CopyAsset {
                from: from.clone(),
                to: to.clone(),
                source,
            })?;
        }
        fs::copy(&from, &to).map_err(|source| CliError::CopyAsset { from, to, source })?;
        Ok::<(), CliError>(())
    })?;
    Ok(assets.len())
}

/// Optimize every JS chunk inside `input_dir` in parallel with `rayon`, using 3-pass
/// Cross-Chunk ESM Provenance & Multi-Chunk Library Erasure while preserving live/entry
/// exports, sourcemaps, and all non-JS assets.
pub fn compile_directory(
    input_dir: &Path,
    output_dir: &Path,
    config: DirCompileConfig,
) -> Result<DirectoryReport, CliError> {
    let t_start = Instant::now();
    let discovered = discover_directory_files_excluding(input_dir, Some(output_dir))?;
    if discovered.js_chunks.is_empty() {
        return Err(CliError::NoChunksFound(input_dir.to_path_buf()));
    }

    // Pass 1: Load all JS chunks + sourcemaps and build whole-directory ESM provenance graph.
    let loaded = load_chunks_parallel(input_dir, &discovered.js_chunks, config.no_sourcemap)?;
    let graph = if config.enable_adapters && loaded.len() > 1 {
        build_cross_chunk_graph(&loaded, config)
    } else {
        CrossChunkGraph::new()
    };

    // Pass 2: Compile every JS chunk in parallel with resolved cross-chunk import provenance.
    let mut compiled: Vec<CompiledChunk> = loaded
        .par_iter()
        .map(|chunk| {
            let imports = graph.resolve_imports_for_chunk(&chunk.norm_path);
            let hints = CrossChunkCompileHints {
                imports: if imports.is_empty() {
                    None
                } else {
                    Some(&imports)
                },
                ..CrossChunkCompileHints::default()
            };
            let res = compile_chunk_with_hints(chunk, config, &hints)?;
            Ok(CompiledChunk { imports, res })
        })
        .collect::<Result<Vec<_>, CliError>>()?;

    // Pass 3: Sweep dead cross-chunk exports and erase dead library code in producer chunks.
    let pass3_coupled = run_pass3_producer_erasure(&loaded, &mut compiled, &graph, config)?;
    enforce_coherent_chunk_gzip_baseline(&loaded, &mut compiled, &pass3_coupled, config)?;

    // Write all compiled chunks and build per-file reports in parallel.
    let chunks: Vec<FileReport> = loaded
        .par_iter()
        .zip(compiled.par_iter())
        .map(|(chunk, comp)| {
            let out_path = output_dir.join(&chunk.rel_path);
            write_compiled_chunk(
                &out_path,
                &comp.res.code,
                comp.res.source_map.as_deref(),
                &sourcemap_path_for(&chunk.in_path),
            )?;
            Ok(build_file_report(
                chunk.rel_path.to_string_lossy().into_owned(),
                out_path.to_string_lossy().into_owned(),
                &chunk.input_code,
                &comp.res,
            ))
        })
        .collect::<Result<Vec<_>, CliError>>()?;

    let in_place = output_dir == input_dir;
    let assets_copied = if in_place {
        0
    } else {
        copy_assets_parallel(input_dir, output_dir, &discovered.assets)?
    };

    let mut total_in = 0usize;
    let mut total_out = 0usize;
    let mut total_in_gz = 0usize;
    let mut total_out_gz = 0usize;
    let mut adapter_sites = 0usize;
    let mut const_fold_sites = 0usize;
    let mut deleted_library_statements = 0usize;
    let mut erased_set: BTreeSet<String> = BTreeSet::new();

    for c in &chunks {
        total_in += c.stats.input_bytes;
        total_out += c.stats.output_bytes;
        total_in_gz += c.stats.input_gzip_bytes;
        total_out_gz += c.stats.output_gzip_bytes;
        adapter_sites += c.stats.adapter_sites;
        const_fold_sites += c.stats.const_fold_sites;
        deleted_library_statements += c.stats.deleted_library_statements;
        erased_set.extend(c.stats.erased_packages.iter().cloned());
    }

    let total_ms = (t_start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    Ok(DirectoryReport {
        input_dir: input_dir.to_string_lossy().into_owned(),
        output_dir: output_dir.to_string_lossy().into_owned(),
        target: config.target.triple.to_string(),
        chunks_compiled: chunks.len(),
        assets_copied,
        total_ms,
        adapter_sites,
        const_fold_sites,
        deleted_library_statements,
        erased_packages: erased_set.into_iter().collect(),
        savings: SavingsSummary::from_counts(total_in, total_out, total_in_gz, total_out_gz),
        chunks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_excludes_nested_output_dir_but_allows_in_place() {
        let tmp = std::env::temp_dir().join(format!(
            "alloyc_dir_excl_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let nested_out = tmp.join("opt");
        fs::create_dir_all(&nested_out).unwrap();
        fs::write(tmp.join("entry.mjs"), "export const x = 1;\n").unwrap();
        fs::write(tmp.join("notice.txt"), "hello\n").unwrap();
        fs::write(nested_out.join("entry.mjs"), "export const x = 1;\n").unwrap();
        fs::write(nested_out.join("notice.txt"), "hello\n").unwrap();

        let excl = discover_directory_files_excluding(&tmp, Some(&nested_out)).unwrap();
        assert_eq!(excl.js_chunks, vec![PathBuf::from("entry.mjs")]);
        assert_eq!(excl.assets, vec![PathBuf::from("notice.txt")]);

        // In-place mode (-o dist with input dist) must not exclude root itself.
        let in_place = discover_directory_files_excluding(&tmp, Some(&tmp)).unwrap();
        assert_eq!(in_place.js_chunks.len(), 2);

        let _ = fs::remove_dir_all(&tmp);
    }
}
