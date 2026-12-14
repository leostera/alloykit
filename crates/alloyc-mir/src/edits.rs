use oxc_span::Span;
use serde::{Deserialize, Serialize};

/// Half-open byte span `[start, end)` in UTF-8 JS source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    #[inline]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    #[inline]
    pub const fn from_oxc(span: Span) -> Self {
        Self {
            start: span.start as usize,
            end: span.end as usize,
        }
    }

    #[inline]
    pub const fn as_tuple(self) -> (usize, usize) {
        (self.start, self.end)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    #[inline]
    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Returns `true` when `other` is contained inside `self` (`self.start <= other.start && other.end <= self.end`).
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }

    /// Returns `true` when half-open spans `[self.start, self.end)` and `[other.start, other.end)` overlap.
    #[inline]
    pub const fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    /// Slice `source` at this span, clamping defensively to bounds.
    #[inline]
    pub fn slice(self, source: &str) -> &str {
        source.get(self.start..self.end).unwrap_or("")
    }
}

/// Returns `true` if `span` overlaps any span in `spans`.
#[inline]
pub fn overlaps_any_span(spans: &[ByteSpan], span: ByteSpan) -> bool {
    spans.iter().any(|s| s.overlaps(span))
}

/// Sorted, non-overlapping `ByteSpan` index with O(1) append fast-path (for in-order AST
/// traversals) and O(log N) overlap check / insertion via binary search. Eliminates O(N^2)
/// edit-tracking overhead on large bundles (Audit #17 P1).
#[derive(Debug, Default, Clone)]
pub struct SpanSet {
    spans: Vec<ByteSpan>,
}

impl SpanSet {
    #[inline]
    pub fn new() -> Self {
        Self { spans: Vec::new() }
    }

    /// Returns `true` if `span` overlaps any already-inserted span.
    #[inline]
    pub fn overlaps(&self, span: ByteSpan) -> bool {
        if let Some(&last) = self.spans.last()
            && span.start >= last.end
        {
            return false;
        }
        let idx = self.spans.partition_point(|s| s.end <= span.start);
        self.spans.get(idx).is_some_and(|s| s.overlaps(span))
    }

    /// Inserts `span` if it does not overlap any existing span, returning `true` on insert.
    #[inline]
    pub fn try_insert(&mut self, span: ByteSpan) -> bool {
        if let Some(&last) = self.spans.last()
            && span.start >= last.end
        {
            self.spans.push(span);
            return true;
        }
        let idx = self.spans.partition_point(|s| s.end <= span.start);
        if self.spans.get(idx).is_some_and(|s| s.overlaps(span)) {
            return false;
        }
        self.spans.insert(idx, span);
        true
    }
}

/// Non-overlapping byte-offset edit into UTF-8 JS source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
}

impl TextEdit {
    pub fn new(start: usize, end: usize, replacement: impl Into<String>) -> Self {
        Self {
            start,
            end,
            replacement: replacement.into(),
        }
    }

    pub fn insert(offset: usize, text: impl Into<String>) -> Self {
        Self::new(offset, offset, text)
    }

    pub fn delete(start: usize, end: usize) -> Self {
        Self::new(start, end, String::new())
    }
}

#[inline]
const fn is_js_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Prevent minified JS token pasting when an AST replacement replaces a punctuation-delimited
/// node (e.g. `return(0,jsx)(...)`, `return{...}`, `throw[...]`) with an identifier or keyword
/// (e.g. `__ak_rx_v90`, `__ak_ro0`), which would otherwise merge into `return__ak_rx_v90`.
///
/// Mutates `edits` in place BEFORE `EditOffsetChain::record_pass` + `apply_text_edits` so
/// SourceMap V3 byte offsets stay 100% column-exact.
pub fn normalize_token_boundary_edits(source: &str, edits: &mut [TextEdit]) {
    let bytes = source.as_bytes();
    for edit in edits.iter_mut() {
        if edit.start >= edit.end || edit.end > bytes.len() || edit.replacement.is_empty() {
            continue;
        }
        let orig_first = bytes[edit.start];
        let orig_last = bytes[edit.end - 1];
        if edit.start > 0 {
            let prev = bytes[edit.start - 1];
            let repl_first = edit.replacement.as_bytes()[0];
            let needs_left_space = (is_js_ident_byte(prev)
                && !is_js_ident_byte(orig_first)
                && is_js_ident_byte(repl_first))
                || (prev == b'-' && orig_first != b'-' && repl_first == b'-')
                || (prev == b'+' && orig_first != b'+' && repl_first == b'+');
            if needs_left_space {
                edit.replacement.insert(0, ' ');
            }
        }
        if edit.end < bytes.len() {
            let next = bytes[edit.end];
            let repl_last = *edit.replacement.as_bytes().last().unwrap_or(&0);
            let needs_right_space = (is_js_ident_byte(next)
                && !is_js_ident_byte(orig_last)
                && is_js_ident_byte(repl_last))
                || (next == b'-' && orig_last != b'-' && repl_last == b'-')
                || (next == b'+' && orig_last != b'+' && repl_last == b'+');
            if needs_right_space {
                edit.replacement.push(' ');
            }
        }
    }
}

/// Apply non-overlapping `TextEdit`s to `source` in a single O(N) linear pass.
pub fn apply_text_edits(source: &str, edits: &[TextEdit]) -> String {
    if edits.is_empty() {
        return source.to_string();
    }
    let mut sorted: Vec<&TextEdit> = edits.iter().collect();
    sorted.sort_by_key(|e| (e.start, e.end));

    let mut out = String::with_capacity(source.len());
    let mut cursor = 0usize;
    for edit in sorted {
        if edit.start < cursor {
            // Skip genuinely overlapping replacement edit defensively
            continue;
        }
        // Zero-width inserts at the same offset (`edit.start == edit.end == cursor`) concatenate cleanly!
        out.push_str(&source[cursor..edit.start]);
        out.push_str(&edit.replacement);
        cursor = edit.end;
    }
    out.push_str(&source[cursor..]);
    out
}

/// Pick a collision-free identifier prefix not appearing anywhere in `source`.
pub fn pick_safe_prefix(source: &str, base: &str) -> String {
    if !source.contains(base) {
        return base.to_string();
    }
    let mut i = 0u32;
    loop {
        let cand = format!("{base}_{i}");
        if !source.contains(&cand) {
            return cand;
        }
        i += 1;
    }
}
