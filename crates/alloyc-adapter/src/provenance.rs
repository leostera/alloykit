use oxc_sourcemap::OwnedSourceMap;
use thiserror::Error;

/// Errors returned while constructing a `BundleProvenanceIndex` from a Source Map V3 JSON payload.
#[derive(Debug, Error)]
pub enum ProvenanceError {
    #[error("failed to parse source map: {0}")]
    SourceMapParse(#[from] oxc_sourcemap::Error),
}

/// Classify a Source Map V3 source path into npm package name vs `"<user>"`.
pub fn classify_source_path(src: &str) -> String {
    let normalized = src.replace('\\', "/");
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

/// Zero-allocation O(log N) byte-offset -> original npm package / symbol provenance index.
#[derive(Debug)]
pub struct BundleProvenanceIndex {
    source_pkgs: Vec<String>,
    names: Vec<String>,
    line_starts: Vec<usize>,
    lines: Vec<Vec<CompactTok>>,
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
        let names: Vec<String> = map.get_names().map(ToString::to_string).collect();

        let mut line_starts = vec![0usize];
        for (i, b) in code.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }

        let mut lines: Vec<Vec<CompactTok>> = Vec::with_capacity(line_starts.len());
        for tok in map.get_tokens() {
            let Some(source_id) = tok.get_source_id() else {
                continue;
            };
            let dst_line = tok.get_dst_line() as usize;
            if lines.len() <= dst_line {
                lines.resize_with(dst_line + 1, Vec::new);
            }
            lines[dst_line].push(CompactTok {
                dst_col: tok.get_dst_col(),
                source_id,
                name_id: tok.get_name_id(),
            });
        }

        Ok(Self {
            source_pkgs,
            names,
            line_starts,
            lines,
        })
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
    fn find_tok(&self, offset: usize) -> Option<CompactTok> {
        let (line, col) = self.offset_to_line_col(offset);
        let segs = self.lines.get(line)?;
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
        let name = tok
            .name_id
            .and_then(|id| self.names.get(id as usize).map(String::as_str));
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
