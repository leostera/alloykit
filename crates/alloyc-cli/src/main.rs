mod diagnostics_fmt;
mod directory;

use alloyc_adapter::BundleAdapter;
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
use clap::Parser;
use diagnostics_fmt::{
    build_file_report, format_pretty_directory_report, format_pretty_file_report,
    format_stats_only_file, DiagnosticsFormat, FileReport,
};
use directory::{
    compile_directory, discover_directory_files, is_js_chunk_name, sourcemap_path_for,
    write_compiled_chunk, CliError, DirCompileConfig,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "alloyc",
    version,
    about = "Native Rust post-bundle optimizing compiler for AlloyKit"
)]
struct Cli {
    /// Input bundled JavaScript file or bundle output directory (e.g. `dist/`)
    input: PathBuf,

    /// Output file or directory path (defaults to stdout for file input, or in-place for directory input)
    #[arg(short = 'o', long = "out")]
    out: Option<PathBuf>,

    /// Optional input Source Map V3 path (auto-detects <input>.map if present)
    #[arg(short = 'm', long = "sourcemap")]
    sourcemap: Option<PathBuf>,

    /// Disable automatic <input>.map loading and emission
    #[arg(long = "no-sourcemap")]
    no_sourcemap: bool,

    /// AIR Target triple (cloudflare-workerd-v8, oven-bun-jsc, mozilla-firefox-spidermonkey, generic-es-any)
    #[arg(
        long = "target",
        alias = "target-triple",
        default_value = "cloudflare-workerd-v8"
    )]
    target: String,

    /// Skip framework AOT adapters
    #[arg(long = "no-adapters", alias = "no-frameworks")]
    no_adapters: bool,

    /// Skip whole-program const-fold / dead-branch pass
    #[arg(long = "no-const-fold", alias = "no-ts")]
    no_const_fold: bool,

    /// Skip final Oxc minification
    #[arg(long = "no-minify")]
    no_minify: bool,

    /// Optimization preset (speed | balanced | size)
    #[arg(long = "optimize", default_value = "balanced")]
    optimize: String,

    /// JS output syntax target (compatibility flag)
    #[arg(long = "es-target", default_value = "es2022")]
    _es_target: String,

    /// Disable automatic ArrayBuffer reclamation (compatibility flag)
    #[arg(long = "no-auto-free-buffers")]
    _no_auto_free_buffers: bool,

    /// Minimum buffer size for automatic reclamation (compatibility flag)
    #[arg(long = "auto-free-min-bytes")]
    _auto_free_min_bytes: Option<usize>,

    /// Print human-readable size & timing breakdown to stderr
    #[arg(long = "stats")]
    stats: bool,

    /// Print JSON stats, timings & diagnostics to stderr
    #[arg(long = "json")]
    json: bool,

    /// Print detailed compile/fallback diagnostics with byte spans, line:col, erased packages & savings
    #[arg(long = "explain")]
    explain: bool,

    /// Emit structured diagnostics report (`pretty` | `json`) to stderr
    #[arg(long = "diagnostics", value_enum)]
    diagnostics: Option<DiagnosticsFormat>,
}

fn wants_gzip_stats(cli: &Cli) -> bool {
    cli.stats || cli.json || cli.explain || cli.diagnostics.is_some()
}

fn effective_diagnostics_mode(cli: &Cli) -> Option<DiagnosticsFormat> {
    if let Some(fmt) = cli.diagnostics {
        return Some(fmt);
    }
    if cli.explain {
        return Some(DiagnosticsFormat::Pretty);
    }
    None
}

fn emit_file_report(cli: &Cli, report: &FileReport) -> Result<(), CliError> {
    if let Some(mode) = effective_diagnostics_mode(cli) {
        match mode {
            DiagnosticsFormat::Json => {
                eprintln!("{}", serde_json::to_string_pretty(report)?);
            }
            DiagnosticsFormat::Pretty => {
                eprint!("{}", format_pretty_file_report(report));
            }
        }
        return Ok(());
    }
    if cli.json {
        let payload = serde_json::json!({
            "file": report.file,
            "target": report.target,
            "stats": report.stats,
            "timings": report.timings,
            "savings": report.savings,
            "diagnostics": report.diagnostics,
        });
        eprintln!("{}", serde_json::to_string_pretty(&payload)?);
    } else if cli.stats {
        eprint!("{}", format_stats_only_file(report));
    }
    Ok(())
}

fn run_single_file(cli: &Cli, input_path: &Path, out_path: Option<&Path>) -> Result<(), CliError> {
    let input_code = fs::read_to_string(input_path).map_err(|source| CliError::ReadFile {
        path: input_path.to_path_buf(),
        source,
    })?;

    let source_map_json = if cli.no_sourcemap {
        None
    } else {
        let candidate = cli
            .sourcemap
            .clone()
            .unwrap_or_else(|| sourcemap_path_for(input_path));
        if candidate.exists() {
            Some(fs::read_to_string(&candidate).map_err(|source| CliError::ReadFile {
                path: candidate,
                source,
            })?)
        } else {
            None
        }
    };

    let opt_preset = OptimizePreset::parse(&cli.optimize).unwrap_or(OptimizePreset::Balanced);
    let target = resolve_target_profile(&cli.target)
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
    let file_str = input_path.to_string_lossy();

    let res = compile_bundle(
        &input_code,
        &adapters,
        &CompileOptions {
            file_path: &file_str,
            source_map_json: source_map_json.as_deref(),
            target,
            enable_adapters: !cli.no_adapters,
            enable_const_fold: !cli.no_const_fold,
            minify: !cli.no_minify,
            compute_gzip_stats: wants_gzip_stats(cli),
        },
    )
    .map_err(|source| CliError::Compile {
        path: input_path.to_path_buf(),
        source,
    })?;

    if let Some(out) = out_path {
        write_compiled_chunk(out, &res.code, res.source_map.as_deref())?;
    } else {
        print!("{}", res.code);
    }

    let file_label = input_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_str.into_owned());
    let out_label = out_path
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "stdout".to_string());
    let report = build_file_report(file_label, out_label, &input_code, &res);
    emit_file_report(cli, &report)
}

fn run_directory(cli: &Cli) -> Result<(), CliError> {
    if let Some(out) = &cli.out {
        let out_looks_like_js = out
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_js_chunk_name);
        if out_looks_like_js {
            let discovered = discover_directory_files(&cli.input)?;
            if discovered.js_chunks.len() == 1 {
                let single_in = cli.input.join(&discovered.js_chunks[0]);
                return run_single_file(cli, &single_in, Some(out));
            }
        }
    }

    let opt_preset = OptimizePreset::parse(&cli.optimize).unwrap_or(OptimizePreset::Balanced);
    let target = resolve_target_profile(&cli.target)
        .unwrap_or(GENERIC_ES_ANY)
        .with_optimize(opt_preset);
    let out_dir = cli.out.as_deref().unwrap_or(&cli.input);
    let report = compile_directory(
        &cli.input,
        out_dir,
        DirCompileConfig {
            target,
            enable_adapters: !cli.no_adapters,
            enable_const_fold: !cli.no_const_fold,
            minify: !cli.no_minify,
            no_sourcemap: cli.no_sourcemap,
            compute_gzip_stats: wants_gzip_stats(cli),
        },
    )?;

    if let Some(mode) = effective_diagnostics_mode(cli) {
        match mode {
            DiagnosticsFormat::Json => {
                eprintln!("{}", serde_json::to_string_pretty(&report)?);
            }
            DiagnosticsFormat::Pretty => {
                eprint!("{}", format_pretty_directory_report(&report, true));
            }
        }
    } else if cli.json {
        eprintln!("{}", serde_json::to_string_pretty(&report)?);
    } else if cli.stats {
        eprint!("{}", format_pretty_directory_report(&report, false));
    }
    Ok(())
}

fn run(cli: &Cli) -> Result<(), CliError> {
    if cli.input.is_dir() {
        run_directory(cli)
    } else {
        run_single_file(cli, &cli.input, cli.out.as_deref())
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("alloyc: {err}");
            ExitCode::FAILURE
        }
    }
}
