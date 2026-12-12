use crate::V8Target;
use alloyc_air::{StringDispatchArm, StringDispatchMode, StringDispatchTable};
use alloyc_codegen_js::js_string_literal;
use std::collections::HashSet;

/// Split string-dispatch lowering separating a one-time hoisted lookup table
/// declaration from the per-call dispatch statement.
///
/// Hoisting the table out of hot functions avoids allocating the lookup object on
/// every call (measured ~10x-240x faster on V8 14.6 for 4..64 arms).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoistedDispatch {
    /// Optional module/closure-scoped table declaration (e.g. `const _t=Object.assign(...);`).
    pub table_decl: Option<String>,
    /// Dispatch statement referencing `table_var` (or an inline `if/else if` chain).
    pub dispatch_stmt: String,
}

/// Returns true when `expr` is a plain JS identifier safe to evaluate multiple times
/// without side effects or repeated string slicing.
pub(crate) fn is_simple_js_ident(expr: &str) -> bool {
    let mut chars = expr.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Format a property key for an object literal so `"__proto__"` always defines an own
/// data property (computed `["__proto__"]`) instead of triggering Annex B prototype
/// mutation or silent key loss under `Object.assign(Object.create(null), {...})`.
pub(crate) fn format_safe_object_key(key: &str) -> String {
    if key == "__proto__" {
        "[\"__proto__\"]".to_string()
    } else {
        js_string_literal(key)
    }
}

/// Deduplicate dispatch arms preserving first-arm-wins semantics (matching `if/else if`
/// and JS `switch` statements).
fn dedup_arms(arms: &[StringDispatchArm]) -> Vec<&StringDispatchArm> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(arms.len());
    let mut unique = Vec::with_capacity(arms.len());
    for arm in arms {
        if seen.insert(arm.key.as_str()) {
            unique.push(arm);
        }
    }
    unique
}

fn emit_small_chain(
    scrutinee_js: &str,
    arms: &[&StringDispatchArm],
    default_js: Option<&str>,
    table_var: &str,
) -> String {
    let mut out = String::new();
    if arms.is_empty() {
        if !is_simple_js_ident(scrutinee_js) {
            out.push_str(&format!("{scrutinee_js};"));
        }
        if let Some(def) = default_js {
            out.push_str(def);
        }
        return out;
    }

    let bound_key: String;
    let key_expr = if arms.len() > 1 && !is_simple_js_ident(scrutinee_js) {
        bound_key = format!("{table_var}_k");
        out.push_str(&format!("const {bound_key}={scrutinee_js};"));
        bound_key.as_str()
    } else {
        scrutinee_js
    };

    for (i, arm) in arms.iter().enumerate() {
        let kw = if i == 0 { "if" } else { "else if" };
        out.push_str(&format!(
            "{kw}({key_expr}==={}){{{}}}",
            js_string_literal(&arm.key),
            arm.body_js
        ));
    }
    if let Some(def) = default_js {
        out.push_str(&format!("else{{{def}}}"));
    }
    out
}

impl V8Target {
    /// Emit a hoisted `Object.create(null)` + dense integer `switch` string dispatch
    /// tuned for V8 Maglev/TurboFan inline caches and jump tables.
    pub fn emit_hoisted_string_dispatch(
        &self,
        table: &StringDispatchTable,
        table_var: &str,
    ) -> HoistedDispatch {
        let unique_arms = dedup_arms(&table.arms);
        if unique_arms.len() < self.tuning.string_dispatch_threshold {
            return HoistedDispatch {
                table_decl: None,
                dispatch_stmt: emit_small_chain(
                    &table.scrutinee_js,
                    &unique_arms,
                    table.default_js.as_deref(),
                    table_var,
                ),
            };
        }

        let (table_decl, switch_head) = match self.profile.string_dispatch_mode {
            StringDispatchMode::NullProtoIntSwitch => {
                let entries: Vec<String> = unique_arms
                    .iter()
                    .enumerate()
                    .map(|(i, arm)| format!("{}:{i}", format_safe_object_key(&arm.key)))
                    .collect();
                (
                    format!(
                        "const {table_var}=Object.assign(Object.create(null),{{{}}});",
                        entries.join(",")
                    ),
                    format!("switch({table_var}[{}]){{", table.scrutinee_js),
                )
            }
            StringDispatchMode::MapIntSwitch => {
                let entries: Vec<String> = unique_arms
                    .iter()
                    .enumerate()
                    .map(|(i, arm)| format!("[{},{i}]", js_string_literal(&arm.key)))
                    .collect();
                (
                    format!("const {table_var}=new Map([{}]);", entries.join(",")),
                    format!("switch({table_var}.get({})){{", table.scrutinee_js),
                )
            }
        };

        let mut dispatch_stmt = switch_head;
        for (i, arm) in unique_arms.iter().enumerate() {
            dispatch_stmt.push_str(&format!("case {i}:{{{}}}break;", arm.body_js));
        }
        if let Some(def) = &table.default_js {
            dispatch_stmt.push_str(&format!("default:{{{def}}}"));
        }
        dispatch_stmt.push('}');

        HoistedDispatch {
            table_decl: Some(table_decl),
            dispatch_stmt,
        }
    }
}
