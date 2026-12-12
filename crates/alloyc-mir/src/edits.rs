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
