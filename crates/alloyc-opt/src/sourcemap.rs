use alloyc_mir::TextEdit;
use oxc_sourcemap::{OwnedSourceMap, SourceMap, Token};
use rustc_hash::FxHashMap;
use std::borrow::Cow;

/// Single contiguous mapping segment produced by one `apply_text_edits` pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EditSegment {
    /// Start byte offset in the post-edit text.
    new_start: usize,
    /// Exclusive end byte offset in the post-edit text.
    new_end: usize,
    /// Anchor byte offset in the pre-edit text.
    old_start: usize,
    kind: SegmentKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentKind {
    Unchanged,
    /// Generated copies retain positions for debugging. They are not
    /// original declarations eligible for dead-library erasure.
    Copy,
    Anchor,
    Inserted,
}

/// Fragments of replacements copied from known AST spans. Coordinates
/// are relative to each replacement, so unrelated edits in a batch (or
/// edits dropped on conflict) cannot shift another rewrite's fragments.
#[derive(Default)]
pub(crate) struct EditOrigins {
    enabled: bool,
    fragments: FxHashMap<(usize, usize), Vec<EditSegment>>,
}

impl EditOrigins {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub(crate) fn transform(
        &mut self,
        adapter: &dyn alloyc_adapter::BundleAdapter,
        ctx: &alloyc_adapter::AdapterContext<'_>,
    ) -> alloyc_adapter::AdapterResult {
        if !self.enabled {
            return adapter.transform(ctx);
        }
        self.fragments.clear();
        adapter.transform_with_origins(
            ctx,
            Some(&mut |pos, at, span| {
                self.copy((pos, pos), at, span.start..span.end);
            }),
        )
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn copy(
        &mut self,
        edit: (usize, usize),
        at: usize,
        original: std::ops::Range<usize>,
    ) {
        if self.enabled && !original.is_empty() {
            self.fragments.entry(edit).or_default().push(EditSegment {
                new_start: at,
                new_end: at + original.len(),
                old_start: original.start,
                kind: SegmentKind::Copy,
            });
        }
    }

    /// Flatten an edited body into its enclosing replacement. A substitution
    /// may have come from outside the body (e.g. an inlined argument).
    pub(crate) fn body(
        &mut self,
        edit: (usize, usize),
        at: usize,
        original: std::ops::Range<usize>,
        changes: &[TextEdit],
        mut substitute: impl FnMut(&mut Self, usize, &TextEdit),
    ) {
        if !self.enabled {
            return;
        }
        let mut sorted = changes.iter().collect::<Vec<_>>();
        sorted.sort_by_key(|e| (e.start, e.end));
        let (mut old, mut new) = (0, at);
        for change in sorted {
            if change.start < old {
                continue;
            }
            self.copy(
                edit,
                new,
                original.start + old..original.start + change.start,
            );
            new += change.start - old;
            substitute(self, new, change);
            new += change.replacement.len();
            old = change.end;
        }
        self.copy(edit, new, original.start + old..original.end);
    }
}

/// Both lambda lifting and closure conversion emit one const per distinct
/// initializer. Each executable body has the origin of its first definition.
pub(crate) struct ClosurePool {
    pool: alloyc_mir::HoistPool,
    copies: Option<Vec<(usize, std::ops::Range<usize>)>>,
}

impl ClosurePool {
    pub(crate) fn new(prefix: String, origins: &EditOrigins) -> Self {
        Self {
            pool: alloyc_mir::HoistPool::new(prefix),
            copies: origins.enabled().then(Vec::new),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.pool.len()
    }

    pub(crate) fn intern(
        &mut self,
        init: String,
        at: usize,
        span: std::ops::Range<usize>,
    ) -> String {
        let before = self.pool.len();
        let name = self.pool.intern(init);
        if self.pool.len() != before
            && let Some(copies) = &mut self.copies
        {
            copies.push((at, span));
        }
        name
    }

    pub(crate) fn emit(self, pos: usize, leading: &str, origins: &mut EditOrigins) -> TextEdit {
        use std::fmt::Write;
        let mut out = String::from(leading);
        let mut copies = self.copies.into_iter().flatten();
        for (id, init) in self.pool.entries() {
            write!(out, "const {id}=").unwrap();
            if let Some((at, span)) = copies.next() {
                origins.copy((pos, pos), out.len() + at, span);
            }
            out.push_str(init);
            out.push(';');
        }
        out.push('\n');
        TextEdit::insert(pos, out)
    }
}

/// Byte-offset reverse map for a single `apply_text_edits` pass (`post -> pre`).
#[derive(Debug, Clone)]
pub struct EditOffsetPass {
    segments: Vec<EditSegment>,
    old_len: usize,
}

impl EditOffsetPass {
    /// Build a reverse offset map matching `alloyc_mir::apply_text_edits(source, edits)`.
    pub fn from_edits(source: &str, edits: &[TextEdit]) -> Self {
        Self::with_origins(source, edits, &mut EditOrigins::default())
    }

    fn with_origins(source: &str, edits: &[TextEdit], origins: &mut EditOrigins) -> Self {
        let mut sorted: Vec<&TextEdit> = edits.iter().collect();
        sorted.sort_by_key(|e| (e.start, e.end));

        let mut segments = Vec::with_capacity(sorted.len() * 2 + 1);
        let mut old_cursor = 0usize;
        let mut new_cursor = 0usize;

        for edit in sorted {
            if edit.start < old_cursor {
                continue;
            }
            if edit.start > old_cursor {
                let len = edit.start - old_cursor;
                segments.push(EditSegment {
                    new_start: new_cursor,
                    new_end: new_cursor + len,
                    old_start: old_cursor,
                    kind: SegmentKind::Unchanged,
                });
                new_cursor += len;
            }
            let rep_len = edit.replacement.len();
            let mut cursor = 0;
            let append_anchor = |segments: &mut Vec<EditSegment>, start, end| {
                if start < end {
                    segments.push(EditSegment {
                        new_start: new_cursor + start,
                        new_end: new_cursor + end,
                        old_start: edit.start,
                        kind: if edit.start == edit.end {
                            SegmentKind::Inserted
                        } else {
                            SegmentKind::Anchor
                        },
                    });
                }
            };
            if let Some(mut pieces) = origins.fragments.remove(&(edit.start, edit.end)) {
                pieces.sort_by_key(|s| s.new_start);
                for piece in pieces {
                    let old_end = piece.old_start + piece.new_end - piece.new_start;
                    // Boundary normalization or a conflicting rewrite must
                    // never cause us to attribute different bytes as copied.
                    if piece.new_start < cursor
                        || piece.new_end > rep_len
                        || edit.replacement.get(piece.new_start..piece.new_end)
                            != source.get(piece.old_start..old_end)
                    {
                        continue;
                    }
                    append_anchor(&mut segments, cursor, piece.new_start);
                    segments.push(EditSegment {
                        new_start: new_cursor + piece.new_start,
                        new_end: new_cursor + piece.new_end,
                        ..piece
                    });
                    cursor = piece.new_end;
                }
            }
            append_anchor(&mut segments, cursor, rep_len);
            new_cursor += rep_len;
            old_cursor = edit.end;
        }

        if old_cursor < source.len() {
            let len = source.len() - old_cursor;
            segments.push(EditSegment {
                new_start: new_cursor,
                new_end: new_cursor + len,
                old_start: old_cursor,
                kind: SegmentKind::Unchanged,
            });
        }

        Self {
            segments,
            old_len: source.len(),
        }
    }

    /// Look up the pre-edit coordinate once. Diagnostics can use the insertion
    /// site as a fallback. Source maps and package erasure need stricter rules.
    fn trace(&self, offset: usize) -> (usize, SegmentKind) {
        let next = self.segments.partition_point(|s| s.new_start <= offset);
        if next == 0 {
            let kind = if offset <= self.old_len {
                SegmentKind::Unchanged
            } else {
                SegmentKind::Anchor
            };
            return (offset.min(self.old_len), kind);
        }
        let seg = self.segments[next - 1];
        let old = match seg.kind {
            SegmentKind::Unchanged | SegmentKind::Copy => {
                seg.old_start + (offset.min(seg.new_end) - seg.new_start)
            }
            SegmentKind::Anchor | SegmentKind::Inserted => seg.old_start,
        };
        let kind = if offset >= seg.new_end {
            SegmentKind::Anchor
        } else {
            seg.kind
        };
        (old, kind)
    }

    pub fn map_to_prev(&self, new_offset: usize) -> usize {
        self.trace(new_offset).0
    }

    /// Only untouched source is eligible for package erasure.
    pub fn map_verbatim_to_prev(&self, new_offset: usize) -> Option<usize> {
        let (old, kind) = self.trace(new_offset);
        (kind == SegmentKind::Unchanged).then_some(old)
    }
}

/// Multi-pass reverse byte-offset chain (`final pre-minify text -> original input bundle`).
#[derive(Debug, Default, Clone)]
pub struct EditOffsetChain {
    passes: Vec<EditOffsetPass>,
}

impl EditOffsetChain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_pass(&mut self, prev_source: &str, edits: &[TextEdit]) {
        if !edits.is_empty() {
            self.passes
                .push(EditOffsetPass::from_edits(prev_source, edits));
        }
    }

    pub(crate) fn record_with_origins(
        &mut self,
        source: &str,
        edits: &[TextEdit],
        origins: &mut EditOrigins,
    ) {
        self.passes
            .push(EditOffsetPass::with_origins(source, edits, origins));
        origins.fragments.clear();
    }

    pub fn pop_pass(&mut self) {
        self.passes.pop();
    }

    pub fn is_empty(&self) -> bool {
        self.passes.is_empty()
    }

    /// Map a byte offset in the current edited buffer all the way back to the original bundle.
    pub fn map_to_original(&self, mut offset: usize) -> usize {
        for pass in self.passes.iter().rev() {
            offset = pass.map_to_prev(offset);
        }
        offset
    }

    fn source_position(&self, mut offset: usize) -> Option<usize> {
        for pass in self.passes.iter().rev() {
            let (old, kind) = pass.trace(offset);
            if kind == SegmentKind::Inserted {
                return None;
            }
            offset = old;
        }
        Some(offset)
    }

    /// Map a byte offset in the current edited buffer back to the original bundle ONLY when
    /// every pass preserved that byte verbatim. Returns `None` for synthesized/rewritten code.
    pub fn map_verbatim_to_original(&self, mut offset: usize) -> Option<usize> {
        for pass in self.passes.iter().rev() {
            offset = pass.map_verbatim_to_prev(offset)?;
        }
        Some(offset)
    }
}

/// Context needed to translate `oxc_codegen`'s post-edit `(line, col)` back through
/// `EditOffsetChain` to the original bundle's `(line, col)` before composing with `in_map`.
#[derive(Debug)]
pub struct ChainedSourceContext<'a> {
    pub original_bundle: &'a str,
    pub post_edit_code: &'a str,
    pub chain: &'a EditOffsetChain,
}

struct LineTable<'a> {
    len: usize,
    line_starts: Vec<usize>,
    non_ascii: FxHashMap<usize, alloyc_adapter::provenance::Utf16Line<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Utf16LineCol {
    line: u32,
    col: u32,
}

impl<'a> LineTable<'a> {
    fn new(source: &'a str) -> Self {
        let line_starts = alloyc_adapter::js_line_starts(source);
        let mut non_ascii = FxHashMap::default();
        for (line, &start) in line_starts.iter().enumerate() {
            let end = line_starts.get(line + 1).copied().unwrap_or(source.len());
            let text = &source[start..end];
            if !text.is_ascii() {
                non_ascii.insert(
                    line,
                    alloyc_adapter::provenance::Utf16Line::new(Cow::Borrowed(text)),
                );
            }
        }
        Self {
            len: source.len(),
            line_starts,
            non_ascii,
        }
    }

    fn line_col_to_byte(&self, line: u32, col: u32) -> usize {
        let i = (line as usize).min(self.line_starts.len() - 1);
        let start = self.line_starts[i];
        if let Some(index) = self.non_ascii.get(&i) {
            return start + index.column_to_byte(col);
        }
        let end = self.line_starts.get(i + 1).copied().unwrap_or(self.len);
        start + (col as usize).min(end - start)
    }

    fn byte_to_line_col(&self, offset: usize) -> Utf16LineCol {
        let byte = offset.min(self.len);
        let i = self.line_starts.partition_point(|&start| start <= byte) - 1;
        let rel = byte - self.line_starts[i];
        let col = self
            .non_ascii
            .get(&i)
            .map_or(rel as u32, |index| index.byte_to_column(rel));
        Utf16LineCol {
            line: i as u32,
            col,
        }
    }
}

/// Compose `in_map` (original TS -> bundled JS) with `gen_map` (post-edit JS -> optimized JS),
/// translating through `chain_ctx` whenever pre-minify text edits shifted line/column offsets,
/// and preserving original `sourceRoot`, `sources`, `sourcesContent`, and `names`.
pub fn compose_source_maps(
    in_map: &OwnedSourceMap,
    gen_map: &SourceMap,
    file_path: &str,
    chain_ctx: Option<&ChainedSourceContext<'_>>,
) -> String {
    let input = in_map.as_source_map();
    let mut cursor = input.lookup_cursor();
    let mut tokens = Vec::with_capacity(gen_map.get_tokens().len());

    let tables = chain_ctx.filter(|ctx| !ctx.chain.is_empty()).map(|ctx| {
        (
            LineTable::new(ctx.post_edit_code),
            LineTable::new(ctx.original_bundle),
            ctx.chain,
        )
    });

    let mut names: Vec<Cow<'_, str>> = input.get_names().map(Cow::Borrowed).collect();
    let mut extra_name_ids: FxHashMap<&str, u32> = input
        .get_names()
        .enumerate()
        .map(|(i, n)| (n, i as u32))
        .collect();

    // In ECMA-426 SourceMap V3, each generated line starts unmapped at column 0 and mappings
    // never carry across newlines. Emit a 1-field `Token::unmapped` ONLY when terminating an
    // active mapped span on the same `dst_line`; elide redundant leading or consecutive
    // unmapped tokens so synthesized prelude lines do not emit all-unmapped VLQ runs.
    let mut prev_dst_line = u32::MAX;
    let mut line_has_active_mapping = false;

    for tok in gen_map.get_tokens() {
        let dst_line = tok.get_dst_line();
        let dst_col = tok.get_dst_col();
        if dst_line != prev_dst_line {
            prev_dst_line = dst_line;
            line_has_active_mapping = false;
        }
        if tok.get_source_id().is_none() {
            if line_has_active_mapping {
                tokens.push(Token::unmapped(dst_line, dst_col));
                line_has_active_mapping = false;
            }
            continue;
        }
        let lookup_pos = match &tables {
            Some((post_tbl, orig_tbl, chain)) => {
                let post_byte = post_tbl.line_col_to_byte(tok.get_src_line(), tok.get_src_col());
                let Some(orig_byte) = chain.source_position(post_byte) else {
                    if line_has_active_mapping {
                        tokens.push(Token::unmapped(dst_line, dst_col));
                        line_has_active_mapping = false;
                    }
                    continue;
                };
                orig_tbl.byte_to_line_col(orig_byte)
            }
            None => Utf16LineCol {
                line: tok.get_src_line(),
                col: tok.get_src_col(),
            },
        };

        // Dropping a gap after an active mapping would extend the preceding segment across
        // generated code. If `input` was unminified, `orig.get_name_id()` is `None`; fall back
        // to `gen_map`'s pre-mangle identifier name so stack traces recover original symbol names!
        match cursor.lookup_token(lookup_pos.line, lookup_pos.col) {
            Some(orig) if orig.get_source_id().is_some() => {
                let name_id = orig.get_name_id().or_else(|| {
                    let gen_nid = tok.get_name_id()?;
                    let gen_name = gen_map.get_name(gen_nid)?;
                    if gen_name.starts_with("__ak_") {
                        return None;
                    }
                    if let Some(&id) = extra_name_ids.get(gen_name) {
                        Some(id)
                    } else {
                        let id = names.len() as u32;
                        names.push(Cow::Borrowed(gen_name));
                        extra_name_ids.insert(gen_name, id);
                        Some(id)
                    }
                });
                tokens.push(Token::new(
                    dst_line,
                    dst_col,
                    orig.get_src_line(),
                    orig.get_src_col(),
                    orig.get_source_id(),
                    name_id,
                ));
                line_has_active_mapping = true;
            }
            _ => {
                if line_has_active_mapping {
                    tokens.push(Token::unmapped(dst_line, dst_col));
                    line_has_active_mapping = false;
                }
            }
        }
    }

    // Source indexes are positional, including null slots and repeated paths.
    // Interning just the URLs can associate a different file's content or ignore flag.
    let mut sm = SourceMap::new(
        Some(Cow::Borrowed(file_path)),
        names,
        input.get_source_root().map(Cow::Borrowed),
        input.get_sources().map(|v| v.map(Cow::Borrowed)).collect(),
        input
            .get_source_contents()
            .map(|v| v.map(Cow::Borrowed))
            .collect(),
        tokens.into_boxed_slice(),
        None,
    );
    if let Some(ignored) = input.get_ignore_list() {
        sm.set_ignore_list(ignored.to_vec());
    }
    sm.to_json_string()
}

/// Correct generated positions after codegen. The edits are sorted disjoint
/// literal replacements, so both the token and edit cursors only move forward.
pub(crate) fn remap_generated_literals(
    map: &mut SourceMap<'_>,
    before: &str,
    after: &str,
    edits: &[TextEdit],
) {
    let old = LineTable::new(before);
    let new = LineTable::new(after);
    let mut parts = std::mem::take(map).into_parts();
    let mut remaining = edits;
    let (mut consumed, mut produced) = (0, 0);
    for tok in &mut parts.tokens {
        let offset = old.line_col_to_byte(tok.get_dst_line(), tok.get_dst_col());
        while let Some(edit) = remaining.first().filter(|e| e.end <= offset) {
            produced += edit.start - consumed + edit.replacement.len();
            consumed = edit.end;
            remaining = &remaining[1..];
        }
        // A rewritten specifier is one string token. Keep its opening position.
        let start = remaining.first().map_or(offset, |e| e.start.min(offset));
        let pos = new.byte_to_line_col(produced + (start - consumed));
        *tok = Token::new(
            pos.line,
            pos.col,
            tok.get_src_line(),
            tok.get_src_col(),
            tok.get_source_id(),
            tok.get_name_id(),
        );
    }
    parts.token_chunks = None;
    *map = SourceMap::from_parts(parts);
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_mir::apply_text_edits;

    #[test]
    fn synthetic_insertions_do_not_borrow_the_first_source_location() {
        let mut chain = EditOffsetChain::new();
        let mut origins = EditOrigins::new(true);
        let src = "load(item)";
        let header = "const x=item;";
        origins.copy((0, 0), 8, 5..9);
        chain.record_with_origins(src, &[TextEdit::insert(0, header.to_owned())], &mut origins);
        assert_eq!(chain.source_position(0), None);
        assert_eq!(chain.source_position(8), Some(5));
        assert_eq!(chain.source_position(12), None);
        assert_eq!(chain.source_position(header.len()), Some(0));
        assert_eq!(chain.map_verbatim_to_original(8), None);
        assert_eq!(chain.map_to_original(0), 0);
    }

    #[test]
    fn edit_offset_chain_tracks_deletion_and_inline_replacement() {
        let orig = "const LIB = 1;\nconst CFG = { v: '1' };\nexport function run() { return CFG.v + '!'; }\n";
        let lib_end = "const LIB = 1;\n".len();
        let edit1 = vec![TextEdit::delete(0, lib_end)];
        let after1 = apply_text_edits(orig, &edit1);

        let mut chain = EditOffsetChain::new();
        chain.record_pass(orig, &edit1);

        let cfg_v_pos = after1.find("CFG.v").expect("CFG.v present");
        let edit2 = vec![TextEdit::new(cfg_v_pos, cfg_v_pos + "CFG.v".len(), "'1'")];
        let after2 = apply_text_edits(&after1, &edit2);
        chain.record_pass(&after1, &edit2);

        // `export function run` moved up by `lib_end` bytes
        let run_in_after2 = after2.find("export function run").expect("run present");
        let run_in_orig = orig.find("export function run").expect("run in orig");
        assert_eq!(chain.map_to_original(run_in_after2), run_in_orig);

        // Replacement `'1'` maps back to `CFG.v` in `orig`
        let folded_in_after2 = after2.find("return '1'").expect("folded present") + "return ".len();
        let cfg_v_in_orig = orig.find("CFG.v").expect("CFG.v in orig");
        assert_eq!(chain.map_to_original(folded_in_after2), cfg_v_in_orig);

        // Trailing `+ '!'` after inline replacement shifts back accurately to `orig`
        let bang_in_after2 = after2.find("+ '!'").expect("bang present");
        let bang_in_orig = orig.find("+ '!'").expect("bang in orig");
        assert_eq!(chain.map_to_original(bang_in_after2), bang_in_orig);
    }

    #[test]
    fn line_table_handles_utf16_columns_accurately() {
        // U+1F680 is 4 UTF-8 bytes and 2 UTF-16 code units (surrogate pair).
        let src = "const s = \"\u{1F680}\";\nconst x = 1;\n";
        let tbl = LineTable::new(src);
        let semi_byte = src.find(';').expect("semicolon");
        let pos = tbl.byte_to_line_col(semi_byte);
        assert_eq!(pos, Utf16LineCol { line: 0, col: 14 });
        assert_eq!(tbl.line_col_to_byte(pos.line, pos.col), semi_byte);

        let x_byte = src.find("const x").expect("const x");
        assert_eq!(
            tbl.byte_to_line_col(x_byte),
            Utf16LineCol { line: 1, col: 0 }
        );
        assert_eq!(tbl.line_col_to_byte(1, 0), x_byte);
    }
}
