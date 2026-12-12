//! JSC/Bun string dispatch lowering.
//!
//! Tuning validated on Bun 1.4.5 (JSC FTL):
//! - `0` arms: emit default body directly (no dead branch).
//! - `1` arm: direct `if (scrutinee === key)` check.
//! - `2..threshold` (default `< 16`): native `switch (scrutinee)` — evaluates `scrutinee`
//!   exactly once (sound for side-effectful expressions), allocates zero lookup tables, and
//!   lowers to JSC's native `op_switch_string` jump table (1.4x–8.8x faster than `if/else if`).
//! - `>= threshold`: hoisted JSC `Map` lookup + dense `0..N-1` integer `switch` (`op_switch_imm`),
//!   immune to prototype keys (`__proto__`, `constructor`, `toString`).
//!
//! Emits `alloyc_codegen_js::EmittedDispatch` so callers hoist `const table = new Map([...]);`
//! once to module scope (avoiding per-call `Map` allocation — 140x–365x faster in Bun 1.4.5).

use crate::expr::{wrap_arg, wrap_equality_operand};
use alloyc_air::{StringDispatchArm, StringDispatchTable};
use alloyc_codegen_js::{js_string_literal, EmittedDispatch};
use std::collections::HashSet;

/// Deduplicate arms by key preserving first-match semantics (matching sequential `if/else if`
/// and `switch` behavior even when lowered to `new Map([...])`, which otherwise keeps the last).
fn deduplicate_arms_first_wins(arms: &[StringDispatchArm]) -> Vec<&StringDispatchArm> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(arms.len());
    let mut unique = Vec::with_capacity(arms.len());
    for arm in arms {
        if seen.insert(arm.key.as_str()) {
            unique.push(arm);
        }
    }
    unique
}

/// Lower a `StringDispatchTable` into an `EmittedDispatch` (optional module-scope `Map`
/// declaration when at/above `threshold`, plus a JSC-tuned hot-path dispatch statement).
pub fn emit_bun_hoisted_string_dispatch(
    table: &StringDispatchTable,
    table_var: &str,
    threshold: usize,
) -> EmittedDispatch {
    let arms = deduplicate_arms_first_wins(&table.arms);
    let scrutinee = table.scrutinee_js.trim();

    if arms.is_empty() {
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: table.default_js.clone().unwrap_or_default(),
        };
    }

    if arms.len() == 1 {
        let arm = arms[0];
        let lhs = wrap_equality_operand(scrutinee);
        let mut js = format!(
            "if({lhs}==={}){{{}}}",
            js_string_literal(&arm.key),
            arm.body_js
        );
        if let Some(def) = &table.default_js {
            js.push_str(&format!("else{{{def}}}"));
        }
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: js,
        };
    }

    if arms.len() < threshold {
        let mut js = format!("switch({scrutinee}){{");
        for arm in &arms {
            js.push_str(&format!(
                "case {}:{{{}}}break;",
                js_string_literal(&arm.key),
                arm.body_js
            ));
        }
        if let Some(def) = &table.default_js {
            js.push_str(&format!("default:{{{def}}}"));
        }
        js.push('}');
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: js,
        };
    }

    let entries: Vec<String> = arms
        .iter()
        .enumerate()
        .map(|(i, arm)| format!("[{},{i}]", js_string_literal(&arm.key)))
        .collect();
    let table_init = format!("const {table_var}=new Map([{}]);", entries.join(","));

    let scrutinee_arg = wrap_arg(scrutinee);
    let mut dispatch = format!("switch({table_var}.get({scrutinee_arg})){{");
    for (i, arm) in arms.iter().enumerate() {
        dispatch.push_str(&format!("case {i}:{{{}}}break;", arm.body_js));
    }
    if let Some(def) = &table.default_js {
        dispatch.push_str(&format!("default:{{{def}}}"));
    }
    dispatch.push('}');

    EmittedDispatch {
        hoisted_decl: Some(table_init),
        dispatch_stmt: dispatch,
    }
}
