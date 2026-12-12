use alloyc_adapter::BundleAdapter;
use alloyc_adapter_hono::HonoAdapter;
use alloyc_adapter_zod::ZodAdapter;
use alloyc_air::target::GENERIC_ES_ANY;
use alloyc_opt::{compile_bundle, CompileOptions};
use alloyc_target_workerd::resolve_workerd_target;
use clap::Parser;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(name = "alloyc", about = "Native Rust post-bundle optimizing compiler for AlloyKit")]
struct Cli {
    /// Input bundled JavaScript file
    input: PathBuf,

    /// Output file path (defaults to stdout)
    #[arg(short = 'o', long = "out")]
    out: Option<PathBuf>,

    /// Optional input Source Map V3 path (auto-detects <input>.map if present)
    #[arg(short = 'm', long = "sourcemap")]
    sourcemap: Option<PathBuf>,

    /// Disable automatic <input>.map loading
    #[arg(long = "no-sourcemap")]
    no_sourcemap: bool,

    /// AIR Target triple (cloudflare-workerd-v8, generic-es-any)
    #[arg(long = "target", default_value = "cloudflare-workerd-v8")]
    target: String,

    /// Skip framework AOT adapters
    #[arg(long = "no-adapters")]
    no_adapters: bool,

    /// Skip whole-program const-fold / dead-branch pass
    #[arg(long = "no-const-fold")]
    no_const_fold: bool,

    /// Skip final Oxc minification
    #[arg(long = "no-minify")]
    no_minify: bool,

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

fn main() -> ExitCode {
    let cli = Cli::parse();

    let input_code = match fs::read_to_string(&cli.input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("alloyc: failed to read {}: {e}", cli.input.display());
            return ExitCode::FAILURE;
        }
    };

    let source_map_json = if cli.no_sourcemap {
        None
    } else {
        let candidate = cli.sourcemap.clone().unwrap_or_else(|| {
            let mut p = cli.input.as_os_str().to_os_string();
            p.push(".map");
            PathBuf::from(p)
        });
        if candidate.exists() {
            fs::read_to_string(&candidate).ok()
        } else {
            None
        }
    };

    let target = resolve_workerd_target(&cli.target).unwrap_or(GENERIC_ES_ANY);
    let zod = ZodAdapter;
    let hono = HonoAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&zod, &hono];

    let file_str = cli.input.to_string_lossy();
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

    if let Some(out_path) = &cli.out {
        if let Err(e) = fs::write(out_path, &res.code) {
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
            cli.input.file_name().unwrap_or_default().to_string_lossy(),
            cli.out
                .as_ref()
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
