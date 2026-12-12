//! Framework-agnostic JavaScript & HTML emission helpers and deduped hoist pool.
//!
//! Shared across all `alloyc-adapter-*` crates and `alloyc-opt` so adapters never
//! duplicate string escaping, identifier validation, HTML escaping, or hoisted-constant
//! deduplication.

use rustc_hash::FxHashMap;
use std::fmt::Write as _;

/// Return `true` if `s` is a safe ASCII ECMAScript identifier (`[A-Za-z_$][A-Za-z0-9_$]*`).
#[inline]
pub fn is_valid_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Emit a safely double-quoted JavaScript string literal, escaping control characters
/// and JS line terminators (`\u2028`, `\u2029`).
pub fn emit_js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Emit an object literal property key (`foo` when a valid ASCII identifier, otherwise a
/// quoted JS string literal).
#[inline]
pub fn emit_prop_key(key: &str) -> String {
    if is_valid_js_ident(key) {
        key.to_string()
    } else {
        emit_js_string(key)
    }
}

/// Escape `&`, `<`, `>`, `"`, and `'` for HTML text/attribute output using the caller's
/// exact apostrophe entity (e.g. `"&#x27;"` for React, `"&#39;"` for Vue).
pub fn escape_html_with_apos(input: &str, apos_entity: &str) -> String {
    if !input
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'&' | b'<' | b'>' | b'"' | b'\''))
    {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str(apos_entity),
            other => out.push(other),
        }
    }
    out
}

/// Returns `true` for standard HTML5 void elements (`area`, `base`, `br`, `col`, `embed`,
/// `hr`, `img`, `input`, `link`, `meta`, `param`, `source`, `track`, `wbr`).
#[inline]
pub fn is_html_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// Returns `true` for HTML raw-text elements (`script`, `style`) whose text children are
/// not HTML-escaped.
#[inline]
pub fn is_html_raw_text_element(tag: &str) -> bool {
    matches!(tag, "script" | "style")
}

/// Deduplicating module-level constant hoist pool (value-numbering sink).
///
/// Interns identical pure JS initializer expressions into a single module-scoped `const`
/// binding (e.g. `const __ak_0=<expr>;`) in deterministic insertion order.
#[derive(Debug, Clone)]
pub struct HoistPool {
    prefix: String,
    entries: Vec<(String, String)>,
    index: FxHashMap<String, String>,
}

impl HoistPool {
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            entries: Vec::new(),
            index: FxHashMap::default(),
        }
    }

    /// Intern `init_expr_js`, returning the hoisted identifier (creating a new binding if
    /// unseen or reusing the existing one when byte-identical).
    pub fn intern(&mut self, init_expr_js: impl Into<String>) -> String {
        let expr = init_expr_js.into();
        if let Some(existing) = self.index.get(&expr) {
            return existing.clone();
        }
        let id = format!("{}_{}", self.prefix, self.entries.len());
        self.index.insert(expr.clone(), id.clone());
        self.entries.push((id.clone(), expr));
        id
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }

    /// Render all interned entries as compact `const <id>=<expr>;` declarations.
    pub fn emit_const_decls(&self) -> String {
        let mut out = String::new();
        for (id, expr) in &self.entries {
            let _ = write!(out, "const {id}={expr};");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_string_escapes_line_separators_and_controls() {
        assert_eq!(emit_js_string("a\"b\\c\n\u{2028}\u{2029}\x07"), "\"a\\\"b\\\\c\\n\\u2028\\u2029\\u0007\"");
    }

    #[test]
    fn escape_html_respects_apos_entity() {
        assert_eq!(escape_html_with_apos("a'b<c>&\"", "&#x27;"), "a&#x27;b&lt;c&gt;&amp;&quot;");
        assert_eq!(escape_html_with_apos("a'b<c>&\"", "&#39;"), "a&#39;b&lt;c&gt;&amp;&quot;");
        assert_eq!(escape_html_with_apos("plain text", "&#39;"), "plain text");
    }

    #[test]
    fn hoist_pool_deduplicates_deterministically() {
        let mut pool = HoistPool::new("__ak_h");
        let a = pool.intern("new RegExp(\"^a$\")");
        let b = pool.intern("new Set([1,2])");
        let a2 = pool.intern("new RegExp(\"^a$\")");
        assert_eq!(a, "__ak_h_0");
        assert_eq!(b, "__ak_h_1");
        assert_eq!(a2, "__ak_h_0");
        assert_eq!(pool.len(), 2);
        assert_eq!(
            pool.emit_const_decls(),
            "const __ak_h_0=new RegExp(\"^a$\");const __ak_h_1=new Set([1,2]);"
        );
    }
}
