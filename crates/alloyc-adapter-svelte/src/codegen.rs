//! Pure JS codegen for `alloyc-adapter-svelte`.
//!
//! Lowers `SvelteOptPlan` into non-overlapping `TextEdit`s and structured `Diagnostic`s.

use crate::ir::{
    DomWriteIr, FoldedDerived, FusedPayloadSite, LoweredTemplateEffect, SsrPayloadOp, SsrPushArg,
    SvelteOptPlan, SveltePrim, TemplateDedupGroup, format_js_number,
};
use alloyc_adapter::Diagnostic;
use alloyc_mir::TextEdit;

/// Emit a safely quoted JavaScript double-quoted string literal (escaping `\u2028`/`\u2029` too).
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
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Escape text for safe embedding inside a JS template literal quasi (`` `...` ``).
pub fn escape_template_quasi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => out.push_str("\\\\"),
            '`' => out.push_str("\\`"),
            '$' if i + 1 < chars.len() && chars[i + 1] == '{' => {
                out.push_str("\\$");
            }
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
        i += 1;
    }
    out
}

/// Emit a JavaScript primitive literal expression.
pub fn emit_js_prim(prim: &SveltePrim) -> Option<String> {
    match prim {
        SveltePrim::Undefined => Some("void 0".to_string()),
        SveltePrim::Null => Some("null".to_string()),
        SveltePrim::Bool(true) => Some("true".to_string()),
        SveltePrim::Bool(false) => Some("false".to_string()),
        SveltePrim::Number(n) => {
            if *n == 0.0 && n.is_sign_negative() {
                Some("-0".to_string())
            } else {
                format_js_number(*n).ok()
            }
        }
        SveltePrim::Str(s) => Some(emit_js_string(s)),
    }
}

/// Emit a single lowered DOM write expression.
pub fn emit_dom_write(write: &DomWriteIr) -> String {
    match write {
        DomWriteIr::SetText {
            target_ident,
            value,
        } => {
            format!("{target_ident}.nodeValue = {}", emit_js_string(value))
        }
        DomWriteIr::SetAttribute {
            target_ident,
            attr_name,
            value,
        } => match value {
            Some(v) => format!(
                "{target_ident}.setAttribute({}, {})",
                emit_js_string(attr_name),
                emit_js_string(v)
            ),
            None => format!(
                "{target_ident}.removeAttribute({})",
                emit_js_string(attr_name)
            ),
        },
        DomWriteIr::SetClass {
            target_ident,
            is_html,
            value,
        } => match value {
            Some(v) if *is_html => {
                format!("{target_ident}.className = {}", emit_js_string(v))
            }
            Some(v) => {
                format!("{target_ident}.setAttribute(\"class\", {})", emit_js_string(v))
            }
            None => format!("{target_ident}.removeAttribute(\"class\")"),
        },
    }
}

/// Emit a lowered `$.template_effect(...)` replacement expression.
/// Uses a parenthesized comma expression for multiple writes so the replacement is valid
/// in statement, unbraced `if`/`else`, and expression positions alike.
pub fn emit_lowered_effect(effect: &LoweredTemplateEffect) -> String {
    if effect.writes.len() == 1 {
        emit_dom_write(&effect.writes[0])
    } else {
        let parts: Vec<String> = effect.writes.iter().map(emit_dom_write).collect();
        format!("({})", parts.join(", "))
    }
}

/// Emit a fused SSR payload write statement or expression.
pub fn emit_fused_payload(site: &FusedPayloadSite) -> String {
    let body = match &site.op {
        SsrPayloadOp::PlusAssign {
            target_expr,
            fused_string,
        } => format!("{target_expr} += {}", emit_js_string(fused_string)),
        SsrPayloadOp::Push { target_expr, args } => {
            let rendered: Vec<String> = args
                .iter()
                .map(|arg| match arg {
                    SsrPushArg::Static(s) => emit_js_string(s),
                    SsrPushArg::Dynamic(raw) => raw.clone(),
                })
                .collect();
            format!("{target_expr}.push({})", rendered.join(", "))
        }
    };
    if site.is_statement {
        format!("{body};")
    } else {
        body
    }
}

/// Emit `TextEdit`s for a deduplicated template root group.
fn emit_template_dedup(group: &TemplateDedupGroup, edits: &mut Vec<TextEdit>) {
    let decl = if group.inline_var_decl {
        format!("{} = {}, ", group.shared_var, group.init_expr)
    } else {
        format!("const {} = {};\n", group.shared_var, group.init_expr)
    };
    edits.push(TextEdit::insert(group.insert_at, decl));
    for sp in &group.call_spans {
        edits.push(TextEdit::new(sp.start, sp.end, group.shared_var.clone()));
    }
}

/// Emit `TextEdit`s for a folded constant `$.derived(() => constExpr)` binding.
fn emit_folded_derived(derived: &FoldedDerived, edits: &mut Vec<TextEdit>) -> bool {
    let Some(lit) = emit_js_prim(&derived.value) else {
        return false;
    };
    edits.push(TextEdit::new(
        derived.init_span.start,
        derived.init_span.end,
        lit.clone(),
    ));
    for sp in &derived.read_spans {
        edits.push(TextEdit::new(sp.start, sp.end, lit.clone()));
    }
    true
}

/// Emitted `TextEdit`s, compiled site count, and structured diagnostics from `emit_svelte_plan`.
#[derive(Debug, Default)]
pub struct EmittedSveltePlan {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
    pub diagnostics: Vec<Diagnostic>,
}

/// Lower a complete `SvelteOptPlan` into `EmittedSveltePlan`.
pub fn emit_svelte_plan(plan: &SvelteOptPlan) -> EmittedSveltePlan {
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut compiled_sites = 0usize;

    // 1. Client template deduplication
    for group in &plan.template_dedups {
        emit_template_dedup(group, &mut edits);
        let saved = group.call_spans.len().saturating_sub(1);
        compiled_sites += saved;
        diagnostics.push(Diagnostic::compiled(
            "svelte",
            "svelte.template.deduped",
            format!(
                "Deduplicated {} identical hoisted template roots into `{}`",
                group.call_spans.len(),
                group.shared_var
            ),
            group.call_spans.first().map(|s| s.as_tuple()),
        ));
    }

    // 2. Constant derived folding
    for derived in &plan.folded_deriveds {
        if emit_folded_derived(derived, &mut edits) {
            compiled_sites += 1 + derived.read_spans.len();
            diagnostics.push(Diagnostic::compiled(
                "svelte",
                "svelte.derived.folded",
                format!(
                    "Folded constant derived `{}` ({} read site(s))",
                    derived.var_name,
                    derived.read_spans.len()
                ),
                Some(derived.init_span.as_tuple()),
            ));
        }
    }

    // 3. Zero-signal template_effect lowering
    for effect in &plan.lowered_effects {
        let replacement = emit_lowered_effect(effect);
        edits.push(TextEdit::new(
            effect.call_span.start,
            effect.call_span.end,
            replacement,
        ));
        compiled_sites += 1;
        diagnostics.push(Diagnostic::compiled(
            "svelte",
            "svelte.template_effect.lowered",
            format!(
                "Lowered constant template_effect into {} direct DOM write(s)",
                effect.writes.len()
            ),
            Some(effect.call_span.as_tuple()),
        ));
    }

    // 4. SSR payload coalescing
    for fused in &plan.fused_payloads {
        let replacement = emit_fused_payload(fused);
        edits.push(TextEdit::new(
            fused.span.start,
            fused.span.end,
            replacement,
        ));
        compiled_sites += fused.merged_count;
        diagnostics.push(Diagnostic::compiled(
            "svelte",
            "svelte.ssr.payload_fused",
            format!(
                "Coalesced {} SSR payload string write(s) into a single write",
                fused.merged_count
            ),
            Some(fused.span.as_tuple()),
        ));
    }

    // 5. Standalone folded SSR / clsx expressions
    for folded in &plan.folded_exprs {
        let replacement = if folded.is_raw_js {
            folded.value.clone()
        } else {
            emit_js_string(&folded.value)
        };
        edits.push(TextEdit::new(
            folded.span.start,
            folded.span.end,
            replacement,
        ));
        compiled_sites += 1;
        diagnostics.push(Diagnostic::compiled(
            "svelte",
            folded.kind.diag_code(),
            "Evaluated static Svelte expression at compile time",
            Some(folded.span.as_tuple()),
        ));
    }

    // 6. Unused ESM import pruning
    for prune in &plan.import_prunes {
        edits.push(TextEdit::new(
            prune.span.start,
            prune.span.end,
            prune.replacement.clone(),
        ));
    }

    // 7. Structured fallback diagnostics
    for fb in &plan.fallbacks {
        diagnostics.push(Diagnostic::fallback(
            "svelte",
            fb.code,
            fb.message.clone(),
            Some(fb.span.as_tuple()),
        ));
    }

    EmittedSveltePlan {
        edits,
        compiled_sites,
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emit_js_string_escapes_special_chars_and_line_separators() {
        assert_eq!(
            emit_js_string("a\"b\\c\nd\u{2028}e"),
            "\"a\\\"b\\\\c\\nd\\u2028e\""
        );
    }

    #[test]
    fn escape_template_quasi_escapes_backticks_and_interpolation() {
        assert_eq!(
            escape_template_quasi("hello `world` ${x} $y \\z"),
            "hello \\`world\\` \\${x} $y \\\\z"
        );
    }

    #[test]
    fn emit_lowered_effect_handles_single_and_multiple_writes() {
        let single = LoweredTemplateEffect {
            call_span: crate::ir::ByteSpan::new(0, 10),
            writes: vec![DomWriteIr::SetText {
                target_ident: "t".into(),
                value: "Hi".into(),
            }],
        };
        assert_eq!(emit_lowered_effect(&single), "t.nodeValue = \"Hi\"");

        let multi = LoweredTemplateEffect {
            call_span: crate::ir::ByteSpan::new(0, 20),
            writes: vec![
                DomWriteIr::SetText {
                    target_ident: "t".into(),
                    value: "Hi".into(),
                },
                DomWriteIr::SetAttribute {
                    target_ident: "el".into(),
                    attr_name: "data-ok".into(),
                    value: Some("1".into()),
                },
                DomWriteIr::SetClass {
                    target_ident: "el".into(),
                    is_html: true,
                    value: Some("card active".into()),
                },
            ],
        };
        assert_eq!(
            emit_lowered_effect(&multi),
            "(t.nodeValue = \"Hi\", el.setAttribute(\"data-ok\", \"1\"), el.className = \"card active\")"
        );
    }
}
