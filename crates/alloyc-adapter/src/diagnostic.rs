use serde::Serialize;

/// Classification of a compiler diagnostic emitted by an adapter or optimizer pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKind {
    /// A framework construct or MIR site was successfully compiled / specialized.
    Compiled,
    /// A candidate construct safely fell back to its original runtime code.
    Fallback,
    /// Non-fatal compiler warning (e.g. partial erasure or unsupported option).
    Warning,
}

/// Structured diagnostic emitted by adapters and optimizer passes for `--explain`, JSON reports,
/// and bundler plugin UX.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    /// Adapter or pass name (e.g. `"hono"`, `"schema"`, `"const_fold"`, `"erase"`).
    pub source: &'static str,
    pub kind: DiagnosticKind,
    /// Stable machine-readable code (e.g. `"hono.app.compiled"`, `"schema.refine.fallback"`).
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
    /// Optional byte span `(start, end)` in the input bundle.
    pub span: Option<(usize, usize)>,
}

impl Diagnostic {
    pub fn compiled(
        source: &'static str,
        code: impl Into<String>,
        message: impl Into<String>,
        span: Option<(usize, usize)>,
    ) -> Self {
        Self {
            source,
            kind: DiagnosticKind::Compiled,
            code: code.into(),
            message: message.into(),
            span,
        }
    }

    pub fn fallback(
        source: &'static str,
        code: impl Into<String>,
        message: impl Into<String>,
        span: Option<(usize, usize)>,
    ) -> Self {
        Self {
            source,
            kind: DiagnosticKind::Fallback,
            code: code.into(),
            message: message.into(),
            span,
        }
    }

    pub fn warning(
        source: &'static str,
        code: impl Into<String>,
        message: impl Into<String>,
        span: Option<(usize, usize)>,
    ) -> Self {
        Self {
            source,
            kind: DiagnosticKind::Warning,
            code: code.into(),
            message: message.into(),
            span,
        }
    }
}
