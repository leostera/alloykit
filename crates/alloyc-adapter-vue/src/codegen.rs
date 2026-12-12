//! JavaScript codegen and minimal zero-dependency inline runtime helpers for
//! `alloyc-adapter-vue`.

use crate::ir::{
    compact_push_chunks, escape_html, js_number_to_string, js_object_key, js_string_literal,
    ClassSegmentIr, NormalizedClassIr, NormalizedStyleIr, SsrAttrPart, SsrAttrsIr, SsrPushChunk,
    StaticStyleScalar, StaticStyleVal, StyleEntryExpr,
};
use std::collections::BTreeSet;

/// Minimal inline Vue SSR runtime helpers emitted only when needed (e.g. when erasing
/// `@vue/server-renderer` while dynamic attribute/interpolation expressions survive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VueRuntimeFeature {
    EscapeHtml,
    SsrInterpolate,
    SsrAttr,
    SsrBoolAttr,
    SsrStyle,
}

/// Collision-free runtime helper identifiers derived from `pick_safe_prefix`.
#[derive(Debug, Clone)]
pub struct VueRuntimeRefs {
    pub escape_html: String,
    pub ssr_interpolate: String,
    pub ssr_attr: String,
    pub ssr_bool_attr: String,
    pub ssr_style: String,
}

impl VueRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            escape_html: format!("{prefix}_esc"),
            ssr_interpolate: format!("{prefix}_interp"),
            ssr_attr: format!("{prefix}_attr"),
            ssr_bool_attr: format!("{prefix}_battr"),
            ssr_style: format!("{prefix}_style"),
        }
    }
}

fn wrap_cond(cond: &str) -> String {
    let trimmed = cond.trim();
    if is_atomic_expr(trimmed) {
        trimmed.to_string()
    } else {
        format!("({trimmed})")
    }
}

fn is_atomic_expr(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.starts_with('(') && s.ends_with(')') {
        // Only atomic if the opening paren matches the final closing paren
        let mut depth = 0i32;
        for (i, b) in s.bytes().enumerate() {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 && i + 1 < s.len() {
                        return false;
                    }
                }
                _ => {}
            }
        }
        return depth == 0;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'.'))
}

fn needs_add_parens(expr: &str) -> bool {
    let t = expr.trim();
    !(t.starts_with('"') && t.ends_with('"')
        || t.starts_with('\'') && t.ends_with('\'')
        || is_atomic_expr(t))
}

/// Emit a partially evaluated `normalizeClass(...)` expression.
pub fn emit_normalized_class(ir: &NormalizedClassIr) -> String {
    emit_normalized_class_inner(ir, false)
}

/// Emit a partially evaluated `ssrRenderClass(...)` expression with all static class names
/// HTML-escaped at compile time.
pub fn emit_escaped_normalized_class(ir: &NormalizedClassIr) -> String {
    emit_normalized_class_inner(ir, true)
}

fn maybe_escape(s: &str, html_escape: bool) -> String {
    if html_escape {
        escape_html(s)
    } else {
        s.to_string()
    }
}

fn join_non_empty(parts: &[&str]) -> String {
    let mut out = String::new();
    for p in parts {
        if p.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(p);
    }
    out
}

fn emit_normalized_class_inner(ir: &NormalizedClassIr, html_escape: bool) -> String {
    match ir {
        NormalizedClassIr::Static(s) => js_string_literal(&maybe_escape(s, html_escape)),
        NormalizedClassIr::SemiStatic {
            segments,
            needs_outer_trim,
        } => {
            if segments.is_empty() {
                return "\"\"".to_string();
            }

            // Fast path: exactly ONE dynamic segment (with optional static before/after)
            // -> emits a single zero-allocation ternary returning two constant strings!
            let dyn_indices: Vec<usize> = segments
                .iter()
                .enumerate()
                .filter_map(|(i, seg)| match seg {
                    ClassSegmentIr::Static(_) => None,
                    _ => Some(i),
                })
                .collect();

            if dyn_indices.len() == 1 && !needs_outer_trim {
                let d_idx = dyn_indices[0];
                let before_parts: Vec<&str> = segments[..d_idx]
                    .iter()
                    .filter_map(|s| match s {
                        ClassSegmentIr::Static(v) => Some(v.as_str()),
                        _ => None,
                    })
                    .collect();
                let after_parts: Vec<&str> = segments[d_idx + 1..]
                    .iter()
                    .filter_map(|s| match s {
                        ClassSegmentIr::Static(v) => Some(v.as_str()),
                        _ => None,
                    })
                    .collect();
                let before = join_non_empty(&before_parts);
                let after = join_non_empty(&after_parts);

                match &segments[d_idx] {
                    ClassSegmentIr::CondFlag {
                        cond_src,
                        class_name,
                    } => {
                        let then_s = join_non_empty(&[&before, class_name.as_str(), &after]);
                        let else_s = join_non_empty(&[&before, &after]);
                        return format!(
                            "({} ? {} : {})",
                            wrap_cond(cond_src),
                            js_string_literal(&maybe_escape(&then_s, html_escape)),
                            js_string_literal(&maybe_escape(&else_s, html_escape)),
                        );
                    }
                    ClassSegmentIr::CondTernary {
                        cond_src,
                        then_class,
                        else_class,
                    } => {
                        let then_s = join_non_empty(&[&before, then_class.as_str(), &after]);
                        let else_s = join_non_empty(&[&before, else_class.as_str(), &after]);
                        return format!(
                            "({} ? {} : {})",
                            wrap_cond(cond_src),
                            js_string_literal(&maybe_escape(&then_s, html_escape)),
                            js_string_literal(&maybe_escape(&else_s, html_escape)),
                        );
                    }
                    ClassSegmentIr::Static(_) => {}
                }
            }

            // General path: multiple dynamic segments.
            // If starts with a non-empty Static prefix and !needs_outer_trim, prepend " "
            // before each subsequent segment so zero `.trim()` is needed!
            let starts_with_static = !needs_outer_trim
                && matches!(segments.first(), Some(ClassSegmentIr::Static(s)) if !s.is_empty());
            let ends_with_static = !needs_outer_trim
                && matches!(segments.last(), Some(ClassSegmentIr::Static(s)) if !s.is_empty());

            if starts_with_static {
                let mut pieces: Vec<String> = Vec::with_capacity(segments.len());
                for (idx, seg) in segments.iter().enumerate() {
                    match seg {
                        ClassSegmentIr::Static(s) => {
                            let val = if idx == 0 {
                                maybe_escape(s, html_escape)
                            } else {
                                format!(" {}", maybe_escape(s, html_escape))
                            };
                            pieces.push(js_string_literal(&val));
                        }
                        ClassSegmentIr::CondFlag {
                            cond_src,
                            class_name,
                        } => {
                            let prefixed = format!(" {}", maybe_escape(class_name, html_escape));
                            pieces.push(format!(
                                "({} ? {} : \"\")",
                                wrap_cond(cond_src),
                                js_string_literal(&prefixed)
                            ));
                        }
                        ClassSegmentIr::CondTernary {
                            cond_src,
                            then_class,
                            else_class,
                        } => {
                            let t = if then_class.is_empty() {
                                String::new()
                            } else {
                                format!(" {}", maybe_escape(then_class, html_escape))
                            };
                            let e = if else_class.is_empty() {
                                String::new()
                            } else {
                                format!(" {}", maybe_escape(else_class, html_escape))
                            };
                            pieces.push(format!(
                                "({} ? {} : {})",
                                wrap_cond(cond_src),
                                js_string_literal(&t),
                                js_string_literal(&e)
                            ));
                        }
                    }
                }
                return format!("({})", pieces.join(" + "));
            }

            if ends_with_static {
                let last_idx = segments.len() - 1;
                let mut pieces: Vec<String> = Vec::with_capacity(segments.len());
                for (idx, seg) in segments.iter().enumerate() {
                    match seg {
                        ClassSegmentIr::Static(s) => {
                            let val = if idx == last_idx {
                                maybe_escape(s, html_escape)
                            } else {
                                format!("{} ", maybe_escape(s, html_escape))
                            };
                            pieces.push(js_string_literal(&val));
                        }
                        ClassSegmentIr::CondFlag {
                            cond_src,
                            class_name,
                        } => {
                            let suffixed = format!("{} ", maybe_escape(class_name, html_escape));
                            pieces.push(format!(
                                "({} ? {} : \"\")",
                                wrap_cond(cond_src),
                                js_string_literal(&suffixed)
                            ));
                        }
                        ClassSegmentIr::CondTernary {
                            cond_src,
                            then_class,
                            else_class,
                        } => {
                            let t = if then_class.is_empty() {
                                String::new()
                            } else {
                                format!("{} ", maybe_escape(then_class, html_escape))
                            };
                            let e = if else_class.is_empty() {
                                String::new()
                            } else {
                                format!("{} ", maybe_escape(else_class, html_escape))
                            };
                            pieces.push(format!(
                                "({} ? {} : {})",
                                wrap_cond(cond_src),
                                js_string_literal(&t),
                                js_string_literal(&e)
                            ));
                        }
                    }
                }
                return format!("({})", pieces.join(" + "));
            }

            // Fallback: trailing spaces + `.trim()` matches `@vue/shared` verbatim.
            let mut pieces: Vec<String> = Vec::with_capacity(segments.len());
            for seg in segments {
                match seg {
                    ClassSegmentIr::Static(s) => {
                        let suffixed = format!("{} ", maybe_escape(s, html_escape));
                        pieces.push(js_string_literal(&suffixed));
                    }
                    ClassSegmentIr::CondFlag {
                        cond_src,
                        class_name,
                    } => {
                        let suffixed = format!("{} ", maybe_escape(class_name, html_escape));
                        pieces.push(format!(
                            "({} ? {} : \"\")",
                            wrap_cond(cond_src),
                            js_string_literal(&suffixed)
                        ));
                    }
                    ClassSegmentIr::CondTernary {
                        cond_src,
                        then_class,
                        else_class,
                    } => {
                        let t = if then_class.is_empty() {
                            String::new()
                        } else {
                            format!("{} ", maybe_escape(then_class, html_escape))
                        };
                        let e = if else_class.is_empty() {
                            String::new()
                        } else {
                            format!("{} ", maybe_escape(else_class, html_escape))
                        };
                        pieces.push(format!(
                            "({} ? {} : {})",
                            wrap_cond(cond_src),
                            js_string_literal(&t),
                            js_string_literal(&e)
                        ));
                    }
                }
            }
            format!("({}).trim()", pieces.join(" + "))
        }
    }
}

fn emit_static_style_val(val: &StaticStyleVal) -> String {
    match val {
        StaticStyleVal::String(s) => js_string_literal(s),
        StaticStyleVal::Number(n) => js_number_to_string(*n),
        StaticStyleVal::Array(arr) => {
            let items: Vec<String> = arr
                .iter()
                .map(|item| match item {
                    StaticStyleScalar::String(s) => js_string_literal(s),
                    StaticStyleScalar::Number(n) => js_number_to_string(*n),
                })
                .collect();
            format!("[{}]", items.join(", "))
        }
        StaticStyleVal::NullOrBool => "null".to_string(),
    }
}

fn emit_style_object_entries(entries: &[(String, StyleEntryExpr)]) -> String {
    let props: Vec<String> = entries
        .iter()
        .map(|(k, v)| {
            let val_s = match v {
                StyleEntryExpr::Static(sv) => emit_static_style_val(sv),
                StyleEntryExpr::DynamicExpr(expr) => expr.clone(),
            };
            format!("{}: {val_s}", js_object_key(k))
        })
        .collect();
    format!("{{ {} }}", props.join(", "))
}

/// Emit a partially evaluated `normalizeStyle(...)` expression.
pub fn emit_normalized_style(ir: &NormalizedStyleIr) -> String {
    match ir {
        NormalizedStyleIr::Passthrough { expr_src } => expr_src.clone(),
        NormalizedStyleIr::Undefined => "void 0".to_string(),
        NormalizedStyleIr::StaticObject(entries) => {
            let props: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("{}: {}", js_object_key(k), emit_static_style_val(v)))
                .collect();
            format!("{{ {} }}", props.join(", "))
        }
        NormalizedStyleIr::SemiStaticObject(entries) => emit_style_object_entries(entries),
        NormalizedStyleIr::Conditional {
            cond_src,
            then_entries,
            else_entries,
        } => {
            format!(
                "({} ? {} : {})",
                wrap_cond(cond_src),
                emit_style_object_entries(then_entries),
                emit_style_object_entries(else_entries),
            )
        }
    }
}

/// Emit a partially evaluated `ssrRenderAttrs(...)` expression into compacted `SsrPushChunk`s.
pub fn emit_ssr_attrs_chunks(
    ir: &SsrAttrsIr,
    refs: &VueRuntimeRefs,
    used_runtime: &mut BTreeSet<VueRuntimeFeature>,
) -> Vec<SsrPushChunk> {
    let mut chunks: Vec<SsrPushChunk> = Vec::with_capacity(ir.parts.len() + 2);
    for part in &ir.parts {
        match part {
            SsrAttrPart::StaticHtml(s) => {
                if !s.is_empty() {
                    chunks.push(SsrPushChunk::Static(s.clone()));
                }
            }
            SsrAttrPart::DynamicClass(cls_ir) => {
                chunks.push(SsrPushChunk::Static(" class=\"".to_string()));
                match cls_ir {
                    NormalizedClassIr::Static(s) => {
                        chunks.push(SsrPushChunk::Static(escape_html(s)));
                    }
                    NormalizedClassIr::SemiStatic { .. } => {
                        chunks.push(SsrPushChunk::DynamicExpr(emit_escaped_normalized_class(
                            cls_ir,
                        )));
                    }
                }
                chunks.push(SsrPushChunk::Static("\"".to_string()));
            }
            SsrAttrPart::DynamicAttr {
                attr_name,
                is_boolean,
                value_expr_src,
            } => {
                if *is_boolean {
                    used_runtime.insert(VueRuntimeFeature::SsrBoolAttr);
                    chunks.push(SsrPushChunk::DynamicExpr(format!(
                        "{}({}, {})",
                        refs.ssr_bool_attr,
                        js_string_literal(attr_name),
                        value_expr_src
                    )));
                } else {
                    used_runtime.insert(VueRuntimeFeature::EscapeHtml);
                    used_runtime.insert(VueRuntimeFeature::SsrAttr);
                    chunks.push(SsrPushChunk::DynamicExpr(format!(
                        "{}({}, {})",
                        refs.ssr_attr,
                        js_string_literal(attr_name),
                        value_expr_src
                    )));
                }
            }
            SsrAttrPart::DynamicStyleExpr { expr_src } => {
                used_runtime.insert(VueRuntimeFeature::EscapeHtml);
                used_runtime.insert(VueRuntimeFeature::SsrStyle);
                chunks.push(SsrPushChunk::Static(" style=\"".to_string()));
                chunks.push(SsrPushChunk::DynamicExpr(format!(
                    "{}({})",
                    refs.ssr_style, expr_src
                )));
                chunks.push(SsrPushChunk::Static("\"".to_string()));
            }
        }
    }
    compact_push_chunks(chunks)
}

/// Emit compacted `SsrPushChunk`s as a single JS string concatenation expression.
pub fn emit_ssr_chunks_expr(chunks: &[SsrPushChunk]) -> String {
    if chunks.is_empty() {
        return "\"\"".to_string();
    }
    if chunks.len() == 1 {
        return match &chunks[0] {
            SsrPushChunk::Static(s) => js_string_literal(s),
            SsrPushChunk::DynamicExpr(e) => e.clone(),
        };
    }
    let parts: Vec<String> = chunks
        .iter()
        .map(|c| match c {
            SsrPushChunk::Static(s) => js_string_literal(s),
            SsrPushChunk::DynamicExpr(e) => {
                if needs_add_parens(e) {
                    format!("({e})")
                } else {
                    e.clone()
                }
            }
        })
        .collect();
    parts.join(" + ")
}

/// Emit `ssrRenderAttrs(...)` as a single JS expression.
pub fn emit_ssr_attrs_expr(
    ir: &SsrAttrsIr,
    refs: &VueRuntimeRefs,
    used_runtime: &mut BTreeSet<VueRuntimeFeature>,
) -> String {
    let chunks = emit_ssr_attrs_chunks(ir, refs, used_runtime);
    emit_ssr_chunks_expr(&chunks)
}

/// Emit minimal inline Vue SSR runtime helpers for the requested features.
pub fn emit_vue_runtime(
    refs: &VueRuntimeRefs,
    used: &BTreeSet<VueRuntimeFeature>,
) -> String {
    if used.is_empty() {
        return String::new();
    }
    let mut decls: Vec<String> = Vec::new();

    if used.contains(&VueRuntimeFeature::EscapeHtml)
        || used.contains(&VueRuntimeFeature::SsrInterpolate)
        || used.contains(&VueRuntimeFeature::SsrAttr)
        || used.contains(&VueRuntimeFeature::SsrStyle)
    {
        decls.push(format!(
            r#"function {esc}(s) {{
  const str = "" + s;
  const m = /["'&<>]/.exec(str);
  if (!m) return str;
  let html = "", last = 0, i = m.index;
  for (; i < str.length; i++) {{
    let e;
    switch (str.charCodeAt(i)) {{
      case 34: e = "&quot;"; break;
      case 38: e = "&amp;"; break;
      case 39: e = "&#39;"; break;
      case 60: e = "&lt;"; break;
      case 62: e = "&gt;"; break;
      default: continue;
    }}
    if (last !== i) html += str.slice(last, i);
    last = i + 1;
    html += e;
  }}
  return last !== i ? html + str.slice(last, i) : html;
}}"#,
            esc = refs.escape_html
        ));
    }

    if used.contains(&VueRuntimeFeature::SsrInterpolate) {
        decls.push(format!(
            r#"function {interp}(v) {{
  if (v == null) return "";
  const s = (Array.isArray(v) || (typeof v === "object" && (v.toString === Object.prototype.toString || typeof v.toString !== "function")))
    ? JSON.stringify(v, null, 2)
    : String(v);
  return {esc}(s);
}}"#,
            interp = refs.ssr_interpolate,
            esc = refs.escape_html
        ));
    }

    if used.contains(&VueRuntimeFeature::SsrAttr) {
        decls.push(format!(
            r#"function {attr}(k, v) {{
  if (v == null) return "";
  const t = typeof v;
  if (t !== "string" && t !== "number" && t !== "boolean") return "";
  return v === "" ? " " + k : " " + k + '="' + {esc}(v) + '"';
}}"#,
            attr = refs.ssr_attr,
            esc = refs.escape_html
        ));
    }

    if used.contains(&VueRuntimeFeature::SsrBoolAttr) {
        decls.push(format!(
            r#"function {battr}(k, v) {{
  return v || v === "" ? " " + k : "";
}}"#,
            battr = refs.ssr_bool_attr
        ));
    }

    if used.contains(&VueRuntimeFeature::SsrStyle) {
        decls.push(format!(
            r#"function {style}(raw) {{
  if (!raw) return "";
  if (typeof raw === "string") return {esc}(raw);
  const norm = Array.isArray(raw) ? raw.reduce((acc, item) => {{
    if (typeof item === "string") {{
      item.replace(/\/\*[^]*?\*\//g, "").split(/;(?![^(]*\))/).forEach((p) => {{
        const i = p.indexOf(":");
        if (i > 0 && i + 1 < p.length) acc[p.slice(0, i).trim()] = p.slice(i + 1).trim();
      }});
    }} else if (item && typeof item === "object") {{
      Object.assign(acc, item);
    }}
    return acc;
  }}, {{}}) : raw;
  let ret = "";
  for (const k in norm) {{
    const v = norm[k];
    const nk = k.startsWith("--") ? k : k.replace(/\B([A-Z])/g, "-$1").toLowerCase();
    if (Array.isArray(v)) {{
      for (let i = 0; i < v.length; i++) ret += nk + ":" + v[i] + ";";
    }} else if (typeof v === "string" || typeof v === "number") {{
      ret += nk + ":" + v + ";";
    }}
  }}
  return ret ? {esc}(ret) : "";
}}"#,
            style = refs.ssr_style,
            esc = refs.escape_html
        ));
    }

    decls.join("\n")
}
