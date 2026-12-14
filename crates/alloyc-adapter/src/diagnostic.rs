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

impl DiagnosticKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Compiled => "compiled",
            Self::Fallback => "fallback",
            Self::Warning => "warning",
        }
    }
}

/// 1-based line and column coordinates for human-facing diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
}

/// Fast O(log N) byte-offset -> 1-based `(line, col)` resolver for diagnostic spans.
#[derive(Debug, Clone)]
pub struct SourceLineIndex<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> SourceLineIndex<'a> {
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            line_starts: crate::js_line_starts(source),
        }
    }

    /// Resolve a UTF-8 byte offset in `source` to 1-based `(line, col)` character coordinates.
    pub fn line_col(&self, byte_offset: usize) -> LineCol {
        let clamped = byte_offset.min(self.source.len());
        let line_idx = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let prefix = self
            .source
            .get(line_start..clamped)
            .unwrap_or_else(|| {
                let mut end = clamped;
                while end > line_start && !self.source.is_char_boundary(end) {
                    end -= 1;
                }
                &self.source[line_start..end]
            });
        let col = if prefix.is_ascii() {
            prefix.len() + 1
        } else {
            prefix.chars().count() + 1
        };
        LineCol {
            line: line_idx + 1,
            col,
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_line_index_resolves_multiline_and_unicode() {
        let src = "const a = 1;\nconst emoji = \"\u{1F680}\";\nreturn a;\n";
        let idx = SourceLineIndex::new(src);

        assert_eq!(idx.line_col(0), LineCol { line: 1, col: 1 });
        let second_line = src.find("const emoji").expect("line 2");
        assert_eq!(idx.line_col(second_line), LineCol { line: 2, col: 1 });

        let after_emoji_semi = src.find(";\nreturn").expect("semi after emoji");
        // `const emoji = "` (15) + 1 char emoji + `"` (1) = 17 chars -> 1-based col 18
        assert_eq!(idx.line_col(after_emoji_semi), LineCol { line: 2, col: 18 });

        let ret_pos = src.find("return").expect("line 3");
        assert_eq!(idx.line_col(ret_pos), LineCol { line: 3, col: 1 });

        // Out-of-bounds offset clamps cleanly without panicking
        let eof = idx.line_col(src.len() + 999);
        assert_eq!(eof, LineCol { line: 4, col: 1 });
    }

    #[test]
    fn diagnostics_use_javascript_line_breaks_and_character_columns() {
        let src = "a\rb\r\nc\nd\u{2028}e\u{2029}😀x";
        let idx = SourceLineIndex::new(src);
        assert_eq!(idx.line_col(src.len() - 1), LineCol { line: 6, col: 2 });
    }

    #[test]
    fn diagnostic_constructors_and_kind_strings() {
        let c = Diagnostic::compiled("hono", "hono.app", "compiled app", Some((0, 10)));
        assert_eq!(c.kind.as_str(), "compiled");
        let f = Diagnostic::fallback("schema", "schema.refine", "dynamic refine", Some((12, 24)));
        assert_eq!(f.kind.as_str(), "fallback");
        let w = Diagnostic::warning("erase", "erase.partial", "partial", None);
        assert_eq!(w.kind.as_str(), "warning");
    }
}
