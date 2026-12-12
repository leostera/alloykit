use crate::diagnostics_fmt::{build_file_report, DirectoryReport, FileReport, SavingsSummary};
use alloyc_adapter::BundleAdapter;
use alloyc_adapter_drizzle::DrizzleAdapter;
use alloyc_adapter_effect::EffectAdapter;
use alloyc_adapter_hono::HonoAdapter;
use alloyc_adapter_schema::SchemaAdapter;
use alloyc_adapter_trpc::TrpcAdapter;
use alloyc_adapter_xstate::XStateAdapter;
use alloyc_air::TargetProfile;
use alloyc_opt::{compile_bundle, CompileError, CompileOptions};
use rayon::prelude::*;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CliError {
    #[error("failed to read {path}: {source}")]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to write {path}: {source}")]
    WriteFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to copy asset {from} -> {to}: {source}")]
    CopyAsset {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("no .js/.mjs/.cjs bundle chunks found in directory: {0}")]
    NoChunksFound(PathBuf),
    #[error("compile error in {path}: {source}")]
    Compile {
        path: PathBuf,
        #[source]
        source: CompileError,
    },
    #[error("failed to serialize JSON report: {0}")]
    Json(#[from] serde_json::Error),
}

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

fn collect_recursive(root: &Path, current: &Path, all_files: &mut Vec<PathBuf>) -> Result<(), CliError> {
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
            if !is_git {
                collect_recursive(root, &path, all_files)?;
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
    let mut all_files = Vec::new();
    collect_recursive(root, root, &mut all_files)?;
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
) -> Result<(), CliError> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| CliError::WriteFile {
            path: out_path.to_path_buf(),
            source,
        })?;
    }

    let mut final_code = code.to_string();
    if let Some(map_json) = source_map {
        let map_path = sourcemap_path_for(out_path);
        fs::write(&map_path, map_json).map_err(|source| CliError::WriteFile {
            path: map_path.clone(),
            source,
        })?;
        if let Some(map_name) = map_path.file_name().and_then(|n| n.to_str()) {
            final_code.push_str(&format!("\n//# sourceMappingURL={map_name}\n"));
        }
    }
    fs::write(out_path, final_code).map_err(|source| CliError::WriteFile {
        path: out_path.to_path_buf(),
        source,
    })
}

fn compile_one_chunk(
    input_dir: &Path,
    output_dir: &Path,
    rel_path: &Path,
    config: DirCompileConfig,
) -> Result<FileReport, CliError> {
    let in_path = input_dir.join(rel_path);
    let out_path = output_dir.join(rel_path);
    let input_code = fs::read_to_string(&in_path).map_err(|source| CliError::ReadFile {
        path: in_path.clone(),
        source,
    })?;

    let source_map_json = if config.no_sourcemap {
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

    let schema = SchemaAdapter;
    let hono = HonoAdapter;
    let trpc = TrpcAdapter;
    let drizzle = DrizzleAdapter;
    let xstate = XStateAdapter;
    let effect = EffectAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&schema, &hono, &trpc, &drizzle, &xstate, &effect];
    let file_str = rel_path.to_string_lossy();
    let res = compile_bundle(
        &input_code,
        &adapters,
        &CompileOptions {
            file_path: &file_str,
            source_map_json: source_map_json.as_deref(),
            target: config.target,
            enable_adapters: config.enable_adapters,
            enable_const_fold: config.enable_const_fold,
            minify: config.minify,
            compute_gzip_stats: config.compute_gzip_stats,
        },
    )
    .map_err(|source| CliError::Compile {
        path: in_path.clone(),
        source,
    })?;

    write_compiled_chunk(&out_path, &res.code, res.source_map.as_deref())?;

    Ok(build_file_report(
        file_str.into_owned(),
        out_path.to_string_lossy().into_owned(),
        &input_code,
        &res,
    ))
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

/// Optimize every JS chunk inside `input_dir` in parallel with `rayon`, preserving cross-chunk
/// exports/imports, sourcemaps, and all non-JS assets.
pub fn compile_directory(
    input_dir: &Path,
    output_dir: &Path,
    config: DirCompileConfig,
) -> Result<DirectoryReport, CliError> {
    let t_start = Instant::now();
    let discovered = discover_directory_files(input_dir)?;
    if discovered.js_chunks.is_empty() {
        return Err(CliError::NoChunksFound(input_dir.to_path_buf()));
    }

    let chunks: Vec<FileReport> = discovered
        .js_chunks
        .par_iter()
        .map(|rel| compile_one_chunk(input_dir, output_dir, rel, config))
        .collect::<Result<Vec<_>, _>>()?;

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
