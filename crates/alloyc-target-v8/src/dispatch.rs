use alloyc_air::{StringDispatchArm, StringDispatchMode, StringDispatchTable};
use alloyc_codegen_js::{js_object_property_key, js_string_literal, EmittedDispatch};
use std::collections::HashSet;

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

/// Lower a `StringDispatchTable` into a hoisted lookup table + dense integer `switch`
/// tuned for V8 Maglev/TurboFan inline caches and jump tables.
///
/// Guarantees:
/// - First-arm-wins key deduplication (exact parity with `if/else if` and `switch`).
/// - Single-evaluation scrutinee binding below threshold for non-identifier expressions.
/// - Computed `["__proto__"]` key syntax on null-prototype lookup objects.
pub(crate) fn emit_v8_hoisted_dispatch(
    table: &StringDispatchTable,
    table_var: &str,
    mode: StringDispatchMode,
    threshold: usize,
) -> EmittedDispatch {
    let unique_arms = dedup_arms(&table.arms);
    if unique_arms.len() < threshold {
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: emit_small_chain(
                &table.scrutinee_js,
                &unique_arms,
                table.default_js.as_deref(),
                table_var,
            ),
        };
    }

    if matches!(mode, StringDispatchMode::Native) {
        let mut dispatch_stmt = format!("switch({}){{", table.scrutinee_js);
        for arm in &unique_arms {
            dispatch_stmt.push_str(&format!(
                "case {}:{{{}}}break;",
                js_string_literal(&arm.key),
                arm.body_js
            ));
        }
        if let Some(def) = &table.default_js {
            dispatch_stmt.push_str(&format!("default:{{{def}}}"));
        }
        dispatch_stmt.push('}');
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt,
        };
    }

    let (hoisted_decl, switch_head) = match mode {
        StringDispatchMode::Native => unreachable!(),
        StringDispatchMode::NullProtoIntSwitch => {
            let entries: Vec<String> = unique_arms
                .iter()
                .enumerate()
                .map(|(i, arm)| format!("{}:{i}", js_object_property_key(&arm.key)))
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

    EmittedDispatch {
        hoisted_decl: Some(hoisted_decl),
        dispatch_stmt,
    }
}
