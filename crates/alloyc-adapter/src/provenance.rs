use oxc_sourcemap::OwnedSourceMap;
use std::borrow::Cow;
use std::sync::OnceLock;
use thiserror::Error;

/// Errors returned while constructing a `BundleProvenanceIndex` from a Source Map V3 JSON payload.
#[derive(Debug, Error)]
pub enum ProvenanceError {
    #[error("failed to parse source map: {0}")]
    SourceMapParse(#[from] oxc_sourcemap::Error),
}

/// Classify a Source Map V3 source path into npm package name vs `"<user>"`.
pub fn classify_source_path(src: &str) -> String {
    let normalized: Cow<'_, str> = if src.as_bytes().contains(&b'\\') {
        Cow::Owned(src.replace('\\', "/"))
    } else {
        Cow::Borrowed(src)
    };
    let Some(nm_idx) = normalized.rfind("node_modules/") else {
        return "<user>".to_string();
    };
    let after = &normalized[nm_idx + "node_modules/".len()..];
    let mut parts = after.split('/');
    let Some(first) = parts.next() else {
        return "<unknown>".to_string();
    };
    if first.starts_with('@') {
        if let Some(second) = parts.next() {
            return format!("{first}/{second}");
        }
    }
    first.to_string()
}

#[derive(Debug, Clone, Copy)]
struct CompactTok {
    dst_col: u32,
    source_id: u32,
    name_id: Option<u32>,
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
            let Some(source_id) = tok.get_source_id() else {
                continue;
            };
            let dst_line = tok.get_dst_line() as usize;
            if dst_line < cur_line {
                out_of_order = true;
                break;
            }
            while cur_line < dst_line {
                line_offsets.push(tokens.len() as u32);
                cur_line += 1;
            }
            tokens.push(CompactTok {
                dst_col: tok.get_dst_col(),
                source_id,
                name_id: tok.get_name_id(),
            });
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
            let Some(source_id) = tok.get_source_id() else {
                continue;
            };
            pairs.push((
                tok.get_dst_line(),
                CompactTok {
                    dst_col: tok.get_dst_col(),
                    source_id,
                    name_id: tok.get_name_id(),
                },
            ));
        }
        pairs.sort_unstable_by_key(|(line, t)| (*line, t.dst_col));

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

/// Zero-allocation O(log N) byte-offset -> original npm package / symbol provenance index.
/// Retains the parsed `OwnedSourceMap` so downstream codegen can compose source maps
/// without re-parsing the input JSON a second time.
#[derive(Debug)]
pub struct BundleProvenanceIndex {
    map: OwnedSourceMap,
    source_pkgs: Vec<String>,
    line_starts: Vec<usize>,
    csr: OnceLock<CsrTokens>,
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

        let bytes = code.as_bytes();
        let mut line_starts = Vec::with_capacity((bytes.len() / 48).max(16));
        line_starts.push(0);
        for pos in memchr::memchr_iter(b'\n', bytes) {
            line_starts.push(pos + 1);
        }

        Ok(Self {
            map,
            source_pkgs,
            line_starts,
            csr: OnceLock::new(),
        })
    }

    /// Borrow the retained parsed `OwnedSourceMap` for zero-reparse source map composition.
    #[inline]
    pub fn source_map(&self) -> &OwnedSourceMap {
        &self.map
    }

    #[inline]
    pub fn offset_to_line_col(&self, offset: usize) -> (usize, u32) {
        let line = match self.line_starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let col = offset.saturating_sub(self.line_starts[line]) as u32;
        (line, col)
    }

    #[inline]
    fn csr(&self) -> &CsrTokens {
        self.csr
            .get_or_init(|| CsrTokens::build(&self.map, self.line_starts.len()))
    }

    #[inline]
    fn find_tok(&self, offset: usize) -> Option<CompactTok> {
        let (line, col) = self.offset_to_line_col(offset);
        let segs = self.csr().line_slice(line)?;
        if segs.is_empty() || col < segs[0].dst_col {
            return None;
        }
        let idx = match segs.binary_search_by_key(&col, |t| t.dst_col) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        segs.get(idx).copied()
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
        let tok = self.find_tok(offset)?;
        let pkg = self.source_pkgs.get(tok.source_id as usize)?.as_str();
        let name = tok.name_id.and_then(|id| self.map.get_name(id));
        Some((pkg, name))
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
        assert_eq!(classify_source_path("../node_modules/hono/dist/index.js"), "hono");
        assert_eq!(
            classify_source_path("node_modules/@hono/zod-validator/dist/index.js"),
            "@hono/zod-validator"
        );
        assert_eq!(classify_source_path("src/routes/users.ts"), "<user>");
    }
}
