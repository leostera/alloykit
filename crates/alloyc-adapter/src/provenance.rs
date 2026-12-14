use oxc_sourcemap::OwnedSourceMap;
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};
use thiserror::Error;

/// Canonical npm package & symbol origin of an exported or imported ESM binding across chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOrigin {
    /// Resolved npm package name (e.g. `"zod"`, `"hono"`, `"react"`, `"@trpc/server"`).
    pub package: String,
    /// Original/canonical symbol name in that package (e.g. `"object"`, `"string"`, `"Hono"`),
    /// or `None` when the binding represents a whole package namespace or an unnamed symbol.
    pub original_name: Option<String>,
    /// Original source path (from SourceMap V3, bare specifier subpath, or producer chunk path).
    pub source_path: Option<String>,
    /// `true` when this binding represents a package namespace object (e.g. `z`, `import * as ns`).
    pub is_namespace: bool,
}

/// Top-level local symbol discovered in a chunk by an adapter's optional `discover_exports` hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSymbol {
    pub local_name: String,
    pub origin: ExportOrigin,
}

/// Resolved namespace import (`import * as ns from "./vendor.js"`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamespaceOrigin {
    /// POSIX-normalized relative path of the producer chunk.
    pub source_chunk: String,
    /// Shared map from exported member name on `source_chunk` -> resolved `ExportOrigin`.
    /// Wrapped in `Arc` so high fan-out `import * as ns` across hundreds of chunks shares
    /// export tables in O(1) memory instead of cloning per consumer (Audit #17 R2 P0).
    pub members: Arc<FxHashMap<String, ExportOrigin>>,
    /// Package name when all known package exports in `members` belong to a single package.
    pub sole_package: Option<String>,
}

/// Cross-chunk ESM import provenance resolved for a single consumer chunk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkImportProvenance {
    /// Local binding name (from named/default imports) -> resolved `ExportOrigin`.
    pub symbols: FxHashMap<String, ExportOrigin>,
    /// Local namespace identifier (from `import * as ns`) -> resolved `NamespaceOrigin`.
    pub namespaces: FxHashMap<String, NamespaceOrigin>,
}

impl ChunkImportProvenance {
    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty() && self.namespaces.is_empty()
    }

    pub fn imported_symbol(&self, local_name: &str) -> Option<&ExportOrigin> {
        self.symbols.get(local_name)
    }

    pub fn imported_namespace(&self, local_name: &str) -> Option<&NamespaceOrigin> {
        self.namespaces.get(local_name)
    }

    pub fn imported_namespace_member(
        &self,
        ns_name: &str,
        prop_name: &str,
    ) -> Option<&ExportOrigin> {
        self.namespaces
            .get(ns_name)
            .and_then(|ns| ns.members.get(prop_name))
    }

    pub fn imports_package(&self, pkg: &str) -> bool {
        self.has_any_package(|p| p == pkg)
    }

    pub fn has_any_package(&self, pred: impl Fn(&str) -> bool) -> bool {
        self.symbols.values().any(|o| pred(&o.package))
            || self.namespaces.values().any(|ns| {
                ns.sole_package.as_deref().is_some_and(&pred)
                    || ns.members.values().any(|o| pred(&o.package))
            })
    }
}

/// Errors returned while constructing a `BundleProvenanceIndex` from a Source Map V3 JSON payload.
#[derive(Debug, Error)]
pub enum ProvenanceError {
    #[error("failed to parse source map: {0}")]
    SourceMapParse(#[from] oxc_sourcemap::Error),
}

/// UTF-8 offsets of ECMAScript line starts, including an empty final line.
/// Skip runs of ordinary bytes and inspect only possible line terminators.
pub fn js_line_starts(source: &str) -> Vec<usize> {
    let bytes = source.as_bytes();
    let mut starts = vec![0];
    for i in memchr::memchr3_iter(b'\n', b'\r', 0xe2, bytes) {
        match bytes[i] {
            // The LF in CRLF will add the single start for this pair.
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => {}
            b'\r' | b'\n' => starts.push(i + 1),
            _ if matches!(bytes.get(i + 1..i + 3), Some([0x80, 0xa8 | 0xa9])) => {
                starts.push(i + 3);
            }
            _ => {}
        }
    }
    starts
}

/// UTF-8 byte and UTF-16 unit offsets for a non-ASCII JavaScript line.
/// A minified bundle can be a single megabyte-long line. Bound each
/// lookup to a single block, with direct arithmetic in ASCII blocks.
#[derive(Debug)]
pub struct Utf16Line<'a> {
    text: Cow<'a, str>,
    checkpoints: Vec<(usize, u32)>,
}

impl<'a> Utf16Line<'a> {
    pub fn new(text: Cow<'a, str>) -> Self {
        const STRIDE: usize = 256;
        let mut checkpoints = Vec::with_capacity(text.len() / STRIDE + 2);
        let mut units = 0;
        let mut at = 0;
        while at < text.len() {
            checkpoints.push((at, units));
            let end = text.ceil_char_boundary((at + STRIDE).min(text.len()));
            let block = &text[at..end];
            units += if block.is_ascii() {
                block.len()
            } else {
                block.encode_utf16().count()
            } as u32;
            at = end;
        }
        checkpoints.push((at, units));
        Self { text, checkpoints }
    }

    pub fn byte_to_column(&self, byte: usize) -> u32 {
        let i = self.checkpoints.partition_point(|&(at, _)| at <= byte);
        let (start, col) = self.checkpoints[i - 1];
        let Some(&(end, next)) = self.checkpoints.get(i) else {
            return col;
        };
        if end - start == (next - col) as usize {
            return col + (byte - start) as u32;
        }
        let prefix = &self.text[start..self.text.floor_char_boundary(byte)];
        col + prefix.encode_utf16().count() as u32
    }

    pub fn column_to_byte(&self, column: u32) -> usize {
        let i = self.checkpoints.partition_point(|&(_, col)| col <= column);
        let (start, mut units) = self.checkpoints[i - 1];
        let Some(&(end, next)) = self.checkpoints.get(i) else {
            return start;
        };
        if end - start == (next - units) as usize {
            return start + (column - units) as usize;
        }
        for (offset, ch) in self.text[start..end].char_indices() {
            if units >= column {
                return start + offset;
            }
            units += ch.len_utf16() as u32;
        }
        end
    }
}

/// Only a complete node_modules path component identifies an npm package.
pub fn classify_source_path(src: &str) -> String {
    let normalized: Cow<'_, str> = if src.as_bytes().contains(&b'\\') {
        Cow::Owned(src.replace('\\', "/"))
    } else {
        Cow::Borrowed(src)
    };
    // A URL host, query string or fragment is not part of the package path.
    let path = normalized.split(['?', '#']).next().unwrap_or_default();
    let path = match path
        .split_once("://")
        .map(|(_, s)| s)
        .or_else(|| path.strip_prefix("//"))
    {
        Some(authority) => authority.split_once('/').map_or("", |(_, path)| path),
        None => path,
    };
    let Some(after) = path
        .rsplit_once("/node_modules/")
        .map(|(_, tail)| tail)
        .or_else(|| path.strip_prefix("node_modules/"))
    else {
        return "<user>".to_string();
    };
    if after.split('/').any(|part| part == "..") {
        return "<user>".to_string();
    }
    let mut parts = after.split('/');
    let Some(first) = parts.next() else {
        return "<unknown>".to_string();
    };
    if first.starts_with('@')
        && let Some(second) = parts.next()
    {
        return format!("{first}/{second}");
    }
    first.to_string()
}

#[derive(Debug, Clone, Copy)]
struct CompactTok {
    dst_col: u32,
    // A one-field source map segment ends the preceding origin. Keep its
    // column even though it has no source ID.
    origin: Option<Origin>,
}

#[derive(Debug, Clone, Copy)]
struct Origin {
    source_id: u32,
    name_id: Option<u32>,
}

impl From<oxc_sourcemap::Token> for CompactTok {
    fn from(tok: oxc_sourcemap::Token) -> Self {
        Self {
            dst_col: tok.get_dst_col(),
            origin: tok.get_source_id().map(|source_id| Origin {
                source_id,
                name_id: tok.get_name_id(),
            }),
        }
    }
}

/// Flat Compressed Sparse Row (CSR) token table: ONE contiguous `Vec<CompactTok>`
/// + `line_offsets` slice boundaries, avoiding thousands of inner `Vec` heap allocations.
#[derive(Debug)]
struct CsrTokens {
    tokens: Vec<CompactTok>,
    /// `line_offsets[line]..line_offsets[line + 1]` slices into `tokens`.
    line_offsets: Vec<u32>,
}

impl CsrTokens {
    fn build(map: &OwnedSourceMap, expected_lines: usize) -> Self {
        let raw_tokens = map.get_tokens();
        let total = raw_tokens.len();
        let mut tokens: Vec<CompactTok> = Vec::with_capacity(total);
        let mut line_offsets: Vec<u32> = Vec::with_capacity(expected_lines + 1);
        line_offsets.push(0);

        let mut cur_line: usize = 0;
        let mut out_of_order = false;

        for tok in raw_tokens {
            let dst_line = tok.get_dst_line() as usize;
            if dst_line < cur_line
                || (dst_line == cur_line
                    && tokens.last().is_some_and(|t| t.dst_col > tok.get_dst_col()))
            {
                out_of_order = true;
                break;
            }
            while cur_line < dst_line {
                line_offsets.push(tokens.len() as u32);
                cur_line += 1;
            }
            tokens.push(tok.into());
        }

        if !out_of_order {
            line_offsets.push(tokens.len() as u32);
            return Self {
                tokens,
                line_offsets,
            };
        }

        // Fallback for non-monotonic source maps: sort by (dst_line, dst_col) and pack into CSR.
        let mut pairs: Vec<(u32, CompactTok)> = Vec::with_capacity(total);
        for tok in map.get_tokens() {
            pairs.push((tok.get_dst_line(), tok.into()));
        }
        pairs.sort_by_key(|(line, t)| (*line, t.dst_col));

        tokens.clear();
        line_offsets.clear();
        line_offsets.push(0);
        cur_line = 0;
        for (dst_line, ct) in pairs {
            let dl = dst_line as usize;
            while cur_line < dl {
                line_offsets.push(tokens.len() as u32);
                cur_line += 1;
            }
            tokens.push(ct);
        }
        line_offsets.push(tokens.len() as u32);

        Self {
            tokens,
            line_offsets,
        }
    }

    #[inline]
    fn line_slice(&self, line: usize) -> Option<&[CompactTok]> {
        let start = *self.line_offsets.get(line)? as usize;
        let end = *self.line_offsets.get(line + 1)? as usize;
        Some(&self.tokens[start..end])
    }
}

/// Zero-allocation O(log N) byte-offset -> original npm package / symbol provenance index,
/// optionally enriched with resolved cross-chunk ESM import provenance.
/// Retains the parsed `OwnedSourceMap` (when present) so downstream codegen can compose
/// source maps without re-parsing the input JSON a second time.
#[derive(Debug)]
pub struct BundleProvenanceIndex {
    map: Option<OwnedSourceMap>,
    source_pkgs: Vec<String>,
    line_starts: Vec<usize>,
    /// Audit #17 (`provenance.rs:336`): store raw UTF-8 line text ONLY for lines containing
    /// non-ASCII characters so `offset_to_line_col` returns exact SourceMap V3 UTF-16 code-unit
    /// columns with zero overhead on ASCII lines.
    non_ascii_lines: FxHashMap<usize, Utf16Line<'static>>,
    csr: OnceLock<CsrTokens>,
    cross_chunk: ChunkImportProvenance,
}

impl BundleProvenanceIndex {
    pub fn from_json_str(code: &str, map_json: &str) -> Result<Self, ProvenanceError> {
        let map = OwnedSourceMap::from_json_string(map_json)?;
        let source_pkgs: Vec<String> = map
            .get_sources()
            .map(|opt| {
                opt.map(classify_source_path)
                    .unwrap_or_else(|| "<unmapped>".to_string())
            })
            .collect();

        let line_starts = js_line_starts(code);

        let mut non_ascii_lines = FxHashMap::default();
        for line_idx in 0..line_starts.len() {
            let start = line_starts[line_idx];
            let end = line_starts.get(line_idx + 1).copied().unwrap_or(code.len());
            let slice = &code[start..end];
            if !slice.is_ascii() {
                non_ascii_lines.insert(line_idx, Utf16Line::new(Cow::Owned(slice.to_string())));
            }
        }

        Ok(Self {
            map: Some(map),
            source_pkgs,
            line_starts,
            non_ascii_lines,
            csr: OnceLock::new(),
            cross_chunk: ChunkImportProvenance::default(),
        })
    }

    /// Build a provenance index containing only cross-chunk ESM import provenance
    /// (for chunks without a Source Map V3 file, such as production Vite/Rolldown builds).
    pub fn from_cross_chunk_imports(cross_chunk: ChunkImportProvenance) -> Self {
        Self {
            map: None,
            source_pkgs: Vec::new(),
            line_starts: Vec::new(),
            non_ascii_lines: FxHashMap::default(),
            csr: OnceLock::new(),
            cross_chunk,
        }
    }

    /// Attach resolved cross-chunk ESM import provenance to an existing index.
    pub fn with_cross_chunk_imports(mut self, cross_chunk: ChunkImportProvenance) -> Self {
        self.cross_chunk = cross_chunk;
        self
    }

    /// Return a lightweight provenance view retaining only cross-chunk ESM imports
    /// (safe to keep across adapter passes after byte-offset SourceMap tokens shift).
    pub fn without_sourcemap(&self) -> Option<Self> {
        if self.cross_chunk.is_empty() {
            None
        } else {
            Some(Self::from_cross_chunk_imports(self.cross_chunk.clone()))
        }
    }

    /// Returns `true` when any source-map entry or resolved cross-chunk import belongs to a
    /// package matching `pred`. O(#sources + #imports), never scans tokens or AST.
    #[inline]
    pub fn has_any_package(&self, pred: impl Fn(&str) -> bool) -> bool {
        self.source_pkgs.iter().any(|p| pred(p)) || self.cross_chunk.has_any_package(pred)
    }

    /// Returns `true` when a Source Map V3 payload is present for byte-offset lookups.
    #[inline]
    pub fn has_sourcemap(&self) -> bool {
        self.map.is_some()
    }

    /// Borrow the retained parsed `OwnedSourceMap` for zero-reparse source map composition.
    #[inline]
    pub fn source_map(&self) -> Option<&OwnedSourceMap> {
        self.map.as_ref()
    }

    /// Borrow the resolved cross-chunk ESM import provenance for this chunk.
    #[inline]
    pub fn cross_chunk_imports(&self) -> &ChunkImportProvenance {
        &self.cross_chunk
    }

    /// Lookup the resolved `ExportOrigin` of a local identifier imported from another chunk.
    #[inline]
    pub fn imported_symbol(&self, local_name: &str) -> Option<&ExportOrigin> {
        self.cross_chunk.imported_symbol(local_name)
    }

    /// Lookup the resolved `NamespaceOrigin` of a local namespace imported via `import * as ns`.
    #[inline]
    pub fn imported_namespace(&self, local_name: &str) -> Option<&NamespaceOrigin> {
        self.cross_chunk.imported_namespace(local_name)
    }

    /// Lookup `ns.prop` on a cross-chunk namespace import.
    #[inline]
    pub fn imported_namespace_member(
        &self,
        ns_name: &str,
        prop_name: &str,
    ) -> Option<&ExportOrigin> {
        self.cross_chunk
            .imported_namespace_member(ns_name, prop_name)
    }

    /// Returns `true` if this chunk imports any symbol or namespace from npm package `pkg`.
    #[inline]
    pub fn imports_package(&self, pkg: &str) -> bool {
        self.cross_chunk.imports_package(pkg)
    }

    #[inline]
    pub fn offset_to_line_col(&self, offset: usize) -> (usize, u32) {
        if self.line_starts.is_empty() {
            return (0, 0);
        }
        let line = match self.line_starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let rel_byte = offset.saturating_sub(self.line_starts[line]);
        let col = self
            .non_ascii_lines
            .get(&line)
            .map_or(rel_byte as u32, |index| index.byte_to_column(rel_byte));
        (line, col)
    }

    #[inline]
    fn csr(&self) -> Option<&CsrTokens> {
        let map = self.map.as_ref()?;
        Some(
            self.csr
                .get_or_init(|| CsrTokens::build(map, self.line_starts.len())),
        )
    }

    #[inline]
    fn find_tok(&self, offset: usize) -> Option<Origin> {
        let csr = self.csr()?;
        let (line, col) = self.offset_to_line_col(offset);
        let segs = csr.line_slice(line)?;
        // Match Oxc's lookup cursor, including repeated columns.
        let next = segs.partition_point(|t| t.dst_col < col);
        let tok = match segs.get(next) {
            Some(at) if at.dst_col == col => at,
            _ => segs.get(next.checked_sub(1)?)?,
        };
        tok.origin
    }

    /// Lookup package name (`"hono"`, `"zod"`, `"<user>"`, etc.) at a byte offset.
    #[inline]
    pub fn pkg_at(&self, offset: usize) -> &str {
        let Some(tok) = self.find_tok(offset) else {
            return "<unmapped>";
        };
        self.source_pkgs
            .get(tok.source_id as usize)
            .map(String::as_str)
            .unwrap_or("<unmapped>")
    }

    /// Lookup `(pkg, original_name)` at a byte offset.
    #[inline]
    pub fn lookup_symbol(&self, offset: usize) -> Option<(&str, Option<&str>)> {
        let map = self.map.as_ref()?;
        let tok = self.find_tok(offset)?;
        let pkg = self.source_pkgs.get(tok.source_id as usize)?.as_str();
        let name = tok.name_id.and_then(|id| map.get_name(id));
        Some((pkg, name))
    }

    /// Lookup `(pkg, original_name, source_path)` at a byte offset.
    #[inline]
    pub fn lookup_symbol_with_source(
        &self,
        offset: usize,
    ) -> Option<(&str, Option<&str>, Option<&str>)> {
        let map = self.map.as_ref()?;
        let tok = self.find_tok(offset)?;
        let pkg = self.source_pkgs.get(tok.source_id as usize)?.as_str();
        let name = tok.name_id.and_then(|id| map.get_name(id));
        let source = map.get_source(tok.source_id);
        Some((pkg, name, source))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_sourcemap_returns_typed_provenance_error() {
        let err = BundleProvenanceIndex::from_json_str("const x = 1;", "{not valid json")
            .expect_err("invalid JSON should return ProvenanceError");
        assert!(matches!(err, ProvenanceError::SourceMapParse(_)));
        assert!(err.to_string().contains("failed to parse source map"));
    }

    #[test]
    fn classify_source_path_distinguishes_scoped_unscoped_and_user() {
        assert_eq!(
            classify_source_path("../node_modules/hono/dist/index.js"),
            "hono"
        );
        assert_eq!(
            classify_source_path("node_modules/@hono/zod-validator/dist/index.js"),
            "@hono/zod-validator"
        );
        assert_eq!(classify_source_path("src/routes/users.ts"), "<user>");
        assert_eq!(
            classify_source_path(r"C:\app\node_modules\hono\src.js"),
            "hono"
        );
        assert_eq!(
            classify_source_path("webpack://app/./node_modules/a/node_modules/b/index.js"),
            "b"
        );
        for path in [
            "src/custom_node_modules/hono/index.ts",
            "src/page.ts?source=node_modules/hono/index.js",
            "src/page.ts#/node_modules/hono/index.js",
            "https://node_modules/hono/index.js",
            "node_modules/hono/../../src/app.js",
        ] {
            assert_eq!(classify_source_path(path), "<user>", "{path}");
        }
    }

    #[test]
    fn long_lines_round_trip_utf16_positions_across_checkpoint_boundaries() {
        let code = format!(
            "{}🚋{}λ{}€{}",
            "a".repeat(255),
            "b".repeat(800),
            "🚋".repeat(150),
            "z".repeat(300)
        );
        let index = Utf16Line::new(Cow::Borrowed(&code));
        let mut units = 0;
        for (byte, ch) in code.char_indices() {
            assert_eq!(index.column_to_byte(units), byte);
            for offset in byte..byte + ch.len_utf8() {
                assert_eq!(index.byte_to_column(offset), units);
            }
            units += ch.len_utf16() as u32;
        }
        assert_eq!(index.byte_to_column(code.len() + 1), units);
        assert_eq!(index.column_to_byte(units + 1), code.len());
    }

    #[test]
    fn provenance_honors_unmapped_boundaries_and_utf16_columns() {
        // Mapped at column 0, explicitly unmapped at 2, mapped to user.ts at 4.
        let code = "ab😀cd";
        let map = r#"{"version":3,"sources":["node_modules/hono/index.js","user.ts"],"names":["Hono"],"mappings":"AAAAA,E,ECAA"}"#;
        let index = BundleProvenanceIndex::from_json_str(code, map).unwrap();
        assert_eq!(index.lookup_symbol(1), Some(("hono", Some("Hono"))));
        assert_eq!(index.pkg_at(2), "<unmapped>");
        assert_eq!(index.lookup_symbol(2), None);
        assert_eq!(index.lookup_symbol_with_source(2), None);
        assert_eq!(index.offset_to_line_col(6), (0, 4));
        assert_eq!(
            index.lookup_symbol_with_source(6),
            Some(("<user>", None, Some("user.ts")))
        );
    }

    #[test]
    fn provenance_uses_ecmascript_lines_and_stops_at_an_empty_line() {
        for separator in ["\n", "\r\n", "\r", "\u{2028}", "\u{2029}"] {
            let code = format!("a{separator}€{separator}x{separator}");
            let map = r#"{"version":3,"sources":["node_modules/hono/index.js","user.ts"],"names":[],"mappings":"AAAA;;ACAA"}"#;
            let index = BundleProvenanceIndex::from_json_str(&code, map).unwrap();
            assert_eq!(index.pkg_at(0), "hono");
            assert_eq!(index.pkg_at(code.find('€').unwrap()), "<unmapped>");
            assert_eq!(index.pkg_at(code.find('x').unwrap()), "<user>");
            assert_eq!(index.offset_to_line_col(code.len()), (3, 0));
        }
    }
}
