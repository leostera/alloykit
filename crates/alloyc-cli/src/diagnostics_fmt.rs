use alloyc_adapter::{Diagnostic, DiagnosticKind, SourceLineIndex};
use alloyc_opt::{CompileResult, CompileStats, CompileTimings};
use clap::ValueEnum;
use serde::Serialize;
use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DiagnosticsFormat {
    Pretty,
    Json,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticReportEntry {
    pub source: String,
    pub kind: DiagnosticKind,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<[usize; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SavingsSummary {
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub bytes_saved: isize,
    pub bytes_pct: f64,
    pub input_gzip_bytes: usize,
    pub output_gzip_bytes: usize,
    pub gzip_bytes_saved: isize,
    pub gzip_pct: f64,
}

impl SavingsSummary {
    pub fn from_counts(
        input_bytes: usize,
        output_bytes: usize,
        input_gzip_bytes: usize,
        output_gzip_bytes: usize,
    ) -> Self {
        Self {
            input_bytes,
            output_bytes,
            bytes_saved: input_bytes as isize - output_bytes as isize,
            bytes_pct: delta_pct(input_bytes, output_bytes),
            input_gzip_bytes,
            output_gzip_bytes,
            gzip_bytes_saved: input_gzip_bytes as isize - output_gzip_bytes as isize,
            gzip_pct: delta_pct(input_gzip_bytes, output_gzip_bytes),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FileReport {
    pub file: String,
    pub output: String,
    pub target: String,
    pub stats: CompileStats,
    pub timings: CompileTimings,
    pub savings: SavingsSummary,
    pub diagnostics: Vec<DiagnosticReportEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectoryReport {
    pub input_dir: String,
    pub output_dir: String,
    pub target: String,
    pub chunks_compiled: usize,
    pub assets_copied: usize,
    pub total_ms: f64,
    pub adapter_sites: usize,
    pub const_fold_sites: usize,
    pub deleted_library_statements: usize,
    pub erased_packages: Vec<String>,
    pub savings: SavingsSummary,
    pub chunks: Vec<FileReport>,
}

pub fn delta_pct(before: usize, after: usize) -> f64 {
    if before == 0 {
        return 0.0;
    }
    let raw = ((after as f64 - before as f64) / before as f64) * 100.0;
    (raw * 10.0).round() / 10.0
}

pub fn fmt_kb(bytes: usize) -> String {
    format!("{:.2} KB", bytes as f64 / 1024.0)
}

pub fn fmt_pct(before: usize, after: usize) -> String {
    if before == 0 {
        return "0.0%".to_string();
    }
    let delta = ((after as f64 - before as f64) / before as f64) * 100.0;
    format!("{}{:.1}%", if delta > 0.0 { "+" } else { "" }, delta)
}

pub fn build_diagnostic_entries(
    input_source: &str,
    diagnostics: &[Diagnostic],
) -> Vec<DiagnosticReportEntry> {
    if diagnostics.is_empty() {
        return Vec::new();
    }
    let line_index = SourceLineIndex::new(input_source);
    diagnostics
        .iter()
        .map(|d| {
            let (span, line, col) = match d.span {
                Some((start, end)) => {
                    let lc = line_index.line_col(start);
                    (Some([start, end]), Some(lc.line), Some(lc.col))
                }
                None => (None, None, None),
            };
            DiagnosticReportEntry {
                source: d.source.to_string(),
                kind: d.kind,
                code: d.code.clone(),
                message: d.message.clone(),
                span,
                line,
                col,
            }
        })
        .collect()
}

pub fn build_file_report(
    file: String,
    output: String,
    input_source: &str,
    res: &CompileResult,
) -> FileReport {
    let s = &res.stats;
    FileReport {
        file,
        output,
        target: res.target.triple.to_string(),
        stats: s.clone(),
        timings: res.timings.clone(),
        savings: SavingsSummary::from_counts(
            s.input_bytes,
            s.output_bytes,
            s.input_gzip_bytes,
            s.output_gzip_bytes,
        ),
        diagnostics: build_diagnostic_entries(input_source, &res.diagnostics),
    }
}

fn write_diagnostic_lines(out: &mut String, file_prefix: Option<&str>, entries: &[DiagnosticReportEntry]) {
    for d in entries {
        let loc = match (d.line, d.col, d.span) {
            (Some(line), Some(col), Some([start, end])) => match file_prefix {
                Some(file) => format!(" at {file}:{line}:{col} [bytes {start}..{end}]"),
                None => format!(" at {line}:{col} [bytes {start}..{end}]"),
            },
            _ => match file_prefix {
                Some(file) => format!(" ({file})"),
                None => String::new(),
            },
        };
        let _ = writeln!(
            out,
            "    [{}] {} ({}){}: {}",
            d.kind.as_str(),
            d.source,
            d.code,
            loc,
            d.message
        );
    }
}

struct DiagnosticCounts {
    compiled: usize,
    fallback: usize,
    warning: usize,
}

fn count_kinds(entries: &[DiagnosticReportEntry]) -> DiagnosticCounts {
    let mut counts = DiagnosticCounts {
        compiled: 0,
        fallback: 0,
        warning: 0,
    };
    for d in entries {
        match d.kind {
            DiagnosticKind::Compiled => counts.compiled += 1,
            DiagnosticKind::Fallback => counts.fallback += 1,
            DiagnosticKind::Warning => counts.warning += 1,
        }
    }
    counts
}

pub fn format_pretty_file_report(report: &FileReport) -> String {
    let mut out = String::new();
    let s = &report.stats;
    let t = &report.timings;
    let _ = writeln!(
        out,
        "alloyc(rs) {} -> {} [{}] ({:.2} ms)",
        report.file, report.output, report.target, t.total_ms
    );
    let _ = writeln!(
        out,
        "  size   : {} -> {} ({}) | gzip: {} -> {} ({})",
        fmt_kb(s.input_bytes),
        fmt_kb(s.output_bytes),
        fmt_pct(s.input_bytes, s.output_bytes),
        fmt_kb(s.input_gzip_bytes),
        fmt_kb(s.output_gzip_bytes),
        fmt_pct(s.input_gzip_bytes, s.output_gzip_bytes),
    );
    let _ = writeln!(
        out,
        "  passes : adapters={}, erased=[{}] ({} stmts), const_fold={}",
        s.adapter_sites,
        s.erased_packages.join(", "),
        s.deleted_library_statements,
        s.const_fold_sites
    );
    let _ = writeln!(
        out,
        "  time   : parse={:.2}ms prov={:.2}ms adapters={:.2}ms erase={:.2}ms const={:.2}ms min={:.2}ms",
        t.parse_ms, t.provenance_ms, t.adapters_ms, t.erase_ms, t.const_fold_ms, t.minify_ms
    );
    let counts = count_kinds(&report.diagnostics);
    let _ = writeln!(
        out,
        "  diagnostics : {} compiled, {} fallback, {} warning",
        counts.compiled, counts.fallback, counts.warning
    );
    write_diagnostic_lines(&mut out, None, &report.diagnostics);
    out
}

pub fn format_pretty_directory_report(report: &DirectoryReport, verbose: bool) -> String {
    let mut out = String::new();
    let sv = &report.savings;
    let _ = writeln!(
        out,
        "alloyc(rs) {} -> {} [{}] ({} chunks, {} assets copied, {:.2} ms)",
        report.input_dir,
        report.output_dir,
        report.target,
        report.chunks_compiled,
        report.assets_copied,
        report.total_ms
    );
    let _ = writeln!(
        out,
        "  size   : {} -> {} ({}) | gzip: {} -> {} ({})",
        fmt_kb(sv.input_bytes),
        fmt_kb(sv.output_bytes),
        fmt_pct(sv.input_bytes, sv.output_bytes),
        fmt_kb(sv.input_gzip_bytes),
        fmt_kb(sv.output_gzip_bytes),
        fmt_pct(sv.input_gzip_bytes, sv.output_gzip_bytes),
    );
    let _ = writeln!(
        out,
        "  passes : adapters={}, erased=[{}] ({} stmts), const_fold={}",
        report.adapter_sites,
        report.erased_packages.join(", "),
        report.deleted_library_statements,
        report.const_fold_sites
    );
    if verbose {
        let mut total_compiled = 0usize;
        let mut total_fallback = 0usize;
        let mut total_warning = 0usize;
        for chunk in &report.chunks {
            let counts = count_kinds(&chunk.diagnostics);
            total_compiled += counts.compiled;
            total_fallback += counts.fallback;
            total_warning += counts.warning;
        }
        let _ = writeln!(
            out,
            "  diagnostics : {} compiled, {} fallback, {} warning",
            total_compiled, total_fallback, total_warning
        );
        for chunk in &report.chunks {
            let cs = &chunk.stats;
            let _ = writeln!(
                out,
                "  chunk {} : {} -> {} ({}) [adapters={}, const_fold={}]",
                chunk.file,
                fmt_kb(cs.input_bytes),
                fmt_kb(cs.output_bytes),
                fmt_pct(cs.input_bytes, cs.output_bytes),
                cs.adapter_sites,
                cs.const_fold_sites
            );
            write_diagnostic_lines(&mut out, Some(&chunk.file), &chunk.diagnostics);
        }
    }
    out
}

pub fn format_stats_only_file(report: &FileReport) -> String {
    let mut out = String::new();
    let s = &report.stats;
    let t = &report.timings;
    let _ = writeln!(
        out,
        "alloyc(rs) {} -> {} [{}] ({:.2} ms)",
        report.file, report.output, report.target, t.total_ms
    );
    let _ = writeln!(
        out,
        "  size   : {} -> {} ({}) | gzip: {} -> {} ({})",
        fmt_kb(s.input_bytes),
        fmt_kb(s.output_bytes),
        fmt_pct(s.input_bytes, s.output_bytes),
        fmt_kb(s.input_gzip_bytes),
        fmt_kb(s.output_gzip_bytes),
        fmt_pct(s.input_gzip_bytes, s.output_gzip_bytes),
    );
    let _ = writeln!(
        out,
        "  passes : adapters={}, erased=[{}] ({} stmts), const_fold={}",
        s.adapter_sites,
        s.erased_packages.join(", "),
        s.deleted_library_statements,
        s.const_fold_sites
    );
    let _ = writeln!(
        out,
        "  time   : parse={:.2}ms prov={:.2}ms adapters={:.2}ms erase={:.2}ms const={:.2}ms min={:.2}ms",
        t.parse_ms, t.provenance_ms, t.adapters_ms, t.erase_ms, t.const_fold_ms, t.minify_ms
    );
    out
}
