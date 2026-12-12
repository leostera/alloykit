//! Zero-dependency JS code generator for `alloyc-adapter-solid`.
//!
//! Lowers analyzed SolidJS IR sites directly into native DOM / JS expressions with
//! zero injected runtime helpers.

use crate::ir::{
    ClassListLowering, ComponentDevirtLowering, InsertLowering, MergePropsLowering, SolidOptKind,
    SplitPropsLowering, SsrLowering, StaticPropEntry, StaticValue, StyleLowering,
};
use crate::ir::format_js_number;

/// Return true if `s` is a safe unquoted ECMAScript identifier for property keys.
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

/// Format a JS string literal using valid JSON escaping.
pub fn emit_js_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Format a static primitive value as a JS literal expression.
pub fn emit_static_value(val: &StaticValue) -> String {
    match val {
        StaticValue::String(s) => emit_js_string(s),
        StaticValue::Number(n) => format_js_number(*n).unwrap_or_else(|| "0".to_string()),
        StaticValue::Bool(true) => "true".to_string(),
        StaticValue::Bool(false) => "false".to_string(),
        StaticValue::Null => "null".to_string(),
        StaticValue::Undefined => "void 0".to_string(),
    }
}

/// Format a property key (`foo` or `"foo-bar"`).
pub fn emit_prop_key(key: &str) -> String {
    if is_valid_js_ident(key) {
        key.to_string()
    } else {
        emit_js_string(key)
    }
}

/// Format a plain object literal `{ a: 1, "b-c": "x" }`.
pub fn emit_object_literal(entries: &[StaticPropEntry], needs_parens: bool) -> String {
    let inner = if entries.is_empty() {
        "{}".to_string()
    } else {
        let parts: Vec<String> = entries
            .iter()
            .map(|e| format!("{}: {}", emit_prop_key(&e.key), e.value_src))
            .collect();
        format!("{{ {} }}", parts.join(", "))
    };
    if needs_parens {
        format!("({inner})")
    } else {
        inner
    }
}

/// Parenthesize a receiver expression before `.prop` if it isn't obviously a simple
/// identifier or member expression.
fn emit_member_receiver(expr_src: &str) -> String {
    let trimmed = expr_src.trim();
    if is_simple_member_or_ident(trimmed) {
        trimmed.to_string()
    } else {
        format!("({trimmed})")
    }
}

fn is_simple_member_or_ident(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    s.split('.').all(is_valid_js_ident)
}

/// Emit JS replacement for an `insert(...)` fast-path site.
pub fn emit_insert(lowering: &InsertLowering) -> String {
    match lowering {
        InsertLowering::TextContent {
            parent_src,
            value,
            in_statement_pos,
        } => {
            let p = emit_member_receiver(parent_src);
            let lit = emit_js_string(value);
            if *in_statement_pos {
                format!("{p}.textContent = {lit}")
            } else {
                format!("({p}.textContent = {lit})")
            }
        }
        InsertLowering::Append { parent_src, value } => {
            let p = emit_member_receiver(parent_src);
            let lit = emit_js_string(value);
            format!("{p}.append({lit})")
        }
    }
}

/// Emit JS replacement for a static `classList(el, { ... })` site.
pub fn emit_class_list(lowering: &ClassListLowering, safe_tmp: &str) -> String {
    let p = emit_member_receiver(&lowering.el_src);
    let add_lits: Vec<String> = lowering
        .add_classes
        .iter()
        .map(|c| emit_js_string(c))
        .collect();
    let rem_lits: Vec<String> = lowering
        .remove_classes
        .iter()
        .map(|c| emit_js_string(c))
        .collect();

    match (add_lits.is_empty(), rem_lits.is_empty()) {
        (true, true) => {
            if lowering.el_is_simple_ident {
                "void 0".to_string()
            } else {
                format!("void ({})", lowering.el_src.trim())
            }
        }
        (false, true) => format!("{p}.classList.add({})", add_lits.join(", ")),
        (true, false) => format!("{p}.classList.remove({})", rem_lits.join(", ")),
        (false, false) => {
            let adds = add_lits.join(", ");
            let rems = rem_lits.join(", ");
            if lowering.el_is_simple_ident {
                format!("({p}.classList.add({adds}), {p}.classList.remove({rems}))")
            } else {
                format!(
                    "(({safe_tmp}) => {{ {safe_tmp}.add({adds}); {safe_tmp}.remove({rems}); }})({p}.classList)"
                )
            }
        }
    }
}

/// Emit JS replacement for a static `style(el, ...)` site.
pub fn emit_style(lowering: &StyleLowering) -> String {
    let p = emit_member_receiver(&lowering.el_src);
    let lit = emit_js_string(&lowering.css_text);
    if lowering.in_statement_pos {
        format!("{p}.style.cssText = {lit}")
    } else {
        format!("({p}.style.cssText = {lit})")
    }
}

/// Emit JS replacement for a static `mergeProps(...)` site.
pub fn emit_merge_props(lowering: &MergePropsLowering) -> String {
    emit_object_literal(&lowering.entries, lowering.needs_parens)
}

/// Emit JS replacement for a static `splitProps(...)` site.
pub fn emit_split_props(lowering: &SplitPropsLowering) -> String {
    let groups: Vec<String> = lowering
        .groups
        .iter()
        .map(|g| emit_object_literal(g, false))
        .collect();
    format!("[{}]", groups.join(", "))
}

/// Emit JS replacement for a devirtualized `createComponent(...)` site.
pub fn emit_create_component(lowering: &ComponentDevirtLowering) -> String {
    match lowering {
        ComponentDevirtLowering::DirectCall {
            callee_name,
            args_src,
        } => format!("{callee_name}({args_src})"),
        ComponentDevirtLowering::UntrackedCall {
            untrack_callee,
            callee_name,
            props_src,
        } => format!("{untrack_callee}(() => {callee_name}({props_src}))"),
        ComponentDevirtLowering::InlinedStaticSsr { html, needs_parens } => {
            emit_ssr_node_literal(html, *needs_parens)
        }
    }
}

/// Emit `{ t: "..." }` (parenthesized when needed in expression / arrow-body position).
pub fn emit_ssr_node_literal(html: &str, needs_parens: bool) -> String {
    let inner = format!("{{ t: {} }}", emit_js_string(html));
    if needs_parens {
        format!("({inner})")
    } else {
        inner
    }
}

/// Emit JS replacement for a static or partially-fused `ssr(...)` / `ssrElement(...)` site.
pub fn emit_ssr(lowering: &SsrLowering) -> String {
    match lowering {
        SsrLowering::FullStatic { html, needs_parens } => {
            emit_ssr_node_literal(html, *needs_parens)
        }
        SsrLowering::PartialFused {
            callee_src,
            chunks,
            dynamic_args_src,
        } => {
            let chunk_lits: Vec<String> = chunks.iter().map(|c| emit_js_string(c)).collect();
            format!(
                "{callee_src}([{}], {})",
                chunk_lits.join(", "),
                dynamic_args_src.join(", ")
            )
        }
    }
}

/// Emit JS replacement for any planned `SolidOptKind`.
pub fn emit_opt_site(kind: &SolidOptKind, safe_tmp: &str) -> String {
    match kind {
        SolidOptKind::Insert(l) => emit_insert(l),
        SolidOptKind::ClassList(l) => emit_class_list(l, safe_tmp),
        SolidOptKind::Style(l) => emit_style(l),
        SolidOptKind::MergeProps(l) => emit_merge_props(l),
        SolidOptKind::SplitProps(l) => emit_split_props(l),
        SolidOptKind::CreateComponent(l) => emit_create_component(l),
        SolidOptKind::Ssr(l) => emit_ssr(l),
        SolidOptKind::StaticLiteral(v) => emit_static_value(v),
    }
}
