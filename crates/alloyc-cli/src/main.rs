use alloyc_adapter::BundleAdapter;
use alloyc_adapter_drizzle::DrizzleAdapter;
use alloyc_adapter_hono::HonoAdapter;
use alloyc_adapter_schema::SchemaAdapter;
use alloyc_air::target::{resolve_target_profile, GENERIC_ES_ANY};
use alloyc_opt::{compile_bundle, CompileOptions};
use clap::Parser;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(name = "alloyc", about = "Native Rust post-bundle optimizing compiler for AlloyKit")]
struct Cli {
    /// Input bundled JavaScript file or Wrangler dry-run output directory
    input: PathBuf,

    /// Output file path (defaults to stdout for file input, or in-place for directory input)
    #[arg(short = 'o', long = "out")]
    out: Option<PathBuf>,

    /// Optional input Source Map V3 path (auto-detects <input>.map if present)
    #[arg(short = 'm', long = "sourcemap")]
    sourcemap: Option<PathBuf>,

    /// Disable automatic <input>.map loading and emission
    #[arg(long = "no-sourcemap")]
    no_sourcemap: bool,

    /// AIR Target triple (cloudflare-workerd-v8, oven-bun-jsc, mozilla-firefox-spidermonkey, generic-es-any)
    #[arg(long = "target", alias = "target-triple", default_value = "cloudflare-workerd-v8")]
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
    _optimize: String,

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

    /// Print JSON stats & timings to stderr
    #[arg(long = "json")]
    json: bool,
}

fn fmt_kb(bytes: usize) -> String {
    format!("{:.2} KB", bytes as f64 / 1024.0)
}

fn fmt_pct(before: usize, after: usize) -> String {
    if before == 0 {
        return "0.0%".to_string();
    }
    let delta = ((after as f64 - before as f64) / before as f64) * 100.0;
    format!("{}{:.1}%", if delta > 0.0 { "+" } else { "" }, delta)
}

/// Locate the primary Worker entry JS bundle inside a Wrangler dry-run output directory.
fn resolve_wrangler_outdir_entry(dir: &Path) -> Result<PathBuf, String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    let mut js_files: Vec<(PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_js = name.ends_with(".js") || name.ends_with(".mjs") || name.ends_with(".cjs");
        if is_js && !name.ends_with(".opt.js") && !name.ends_with(".opt.mjs") {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            js_files.push((path, size));
        }
    }
    if js_files.is_empty() {
        return Err(format!("No .js/.mjs bundle found in directory: {}", dir.display()));
    }
    if let Some((preferred, _)) = js_files.iter().find(|(p, _)| {
        matches!(
            p.file_name().and_then(|n| n.to_str()),
            Some("index.js" | "index.mjs")
        )
    }) {
        return Ok(preferred.clone());
    }
    js_files.sort_by(|a, b| b.1.cmp(&a.1));
    Ok(js_files[0].0.clone())
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let (input_path, implicit_out) = if cli.input.is_dir() {
        match resolve_wrangler_outdir_entry(&cli.input) {
            Ok(entry) => {
                let imp = if cli.out.is_none() { Some(entry.clone()) } else { None };
                (entry, imp)
            }
            Err(e) => {
                eprintln!("alloyc: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        (cli.input.clone(), None)
    };

    let input_code = match fs::read_to_string(&input_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("alloyc: failed to read {}: {e}", input_path.display());
            return ExitCode::FAILURE;
        }
    };

    let source_map_json = if cli.no_sourcemap {
        None
    } else {
        let candidate = cli.sourcemap.clone().unwrap_or_else(|| {
            let mut p = input_path.as_os_str().to_os_string();
            p.push(".map");
            PathBuf::from(p)
        });
        if candidate.exists() {
            fs::read_to_string(&candidate).ok()
        } else {
            None
        }
    };

    let target = resolve_target_profile(&cli.target).unwrap_or(GENERIC_ES_ANY);
    let schema = SchemaAdapter;
    let hono = HonoAdapter;
    let drizzle = DrizzleAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&schema, &hono, &drizzle];

    let file_str = input_path.to_string_lossy();
    let opts = CompileOptions {
        file_path: &file_str,
        source_map_json: source_map_json.as_deref(),
        target,
        enable_adapters: !cli.no_adapters,
        enable_const_fold: !cli.no_const_fold,
        minify: !cli.no_minify,
        compute_gzip_stats: cli.stats || cli.json,
    };

    let res = match compile_bundle(&input_code, &adapters, &opts) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("alloyc: compile error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let effective_out = cli.out.as_ref().or(implicit_out.as_ref());
    if let Some(out_path) = effective_out {
        let mut final_code = res.code.clone();
        if let Some(map_json) = &res.source_map {
            let mut map_os = out_path.as_os_str().to_os_string();
            map_os.push(".map");
            let map_path = PathBuf::from(map_os);
            if let Err(e) = fs::write(&map_path, map_json) {
                eprintln!("alloyc: failed to write {}: {e}", map_path.display());
                return ExitCode::FAILURE;
            }
            if let Some(map_name) = map_path.file_name().and_then(|n| n.to_str()) {
                final_code.push_str(&format!("\n//# sourceMappingURL={map_name}\n"));
            }
        }
        if let Err(e) = fs::write(out_path, &final_code) {
            eprintln!("alloyc: failed to write {}: {e}", out_path.display());
            return ExitCode::FAILURE;
        }
    } else {
        print!("{}", res.code);
    }

    if cli.json {
        let payload = serde_json::json!({
            "target": res.target.triple,
            "stats": res.stats,
            "timings": res.timings,
        });
        eprintln!("{}", serde_json::to_string_pretty(&payload).unwrap());
    } else if cli.stats {
        let s = &res.stats;
        let t = &res.timings;
        eprintln!(
            "alloyc(rs) {} -> {} [{}] ({:.2} ms)",
            input_path.file_name().unwrap_or_default().to_string_lossy(),
            effective_out
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "stdout".to_string()),
            res.target.triple,
            t.total_ms
        );
        eprintln!(
            "  size   : {} -> {} ({}) | gzip: {} -> {} ({})",
            fmt_kb(s.input_bytes),
            fmt_kb(s.output_bytes),
            fmt_pct(s.input_bytes, s.output_bytes),
            fmt_kb(s.input_gzip_bytes),
            fmt_kb(s.output_gzip_bytes),
            fmt_pct(s.input_gzip_bytes, s.output_gzip_bytes),
        );
        eprintln!(
            "  passes : adapters={}, erased=[{}] ({} stmts), const_fold={}",
            s.adapter_sites,
            s.erased_packages.join(", "),
            s.deleted_library_statements,
            s.const_fold_sites
        );
        eprintln!(
            "  time   : parse={:.2}ms prov={:.2}ms adapters={:.2}ms erase={:.2}ms const={:.2}ms min={:.2}ms",
            t.parse_ms, t.provenance_ms, t.adapters_ms, t.erase_ms, t.const_fold_ms, t.minify_ms
        );
    }

    ExitCode::SUCCESS
}
