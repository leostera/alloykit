use crate::compat::is_simple_js_ident;
use crate::osr::{emit_int32_guarded_switch, Int32GuardedSwitchSpec};
use alloyc_air::{StringDispatchArm, StringDispatchTable};
use alloyc_codegen_js::{js_arg_expr, js_string_literal, EmittedDispatch};
use std::collections::HashSet;

/// Minimum static string arms before switching from `if/else if` to JSC's `op_switch_string`.
/// Measured on Apple WebKit JSC: at N=1..2 `if/else if` is faster (23.3 ns vs 33.4 ns);
/// at N>=3 `switch (str)` drops via JSC's compiled string jump table (3.7x faster at N=8).
pub const DEFAULT_STRING_SWITCH_MIN_ARMS: usize = 3;

/// Minimum static string arms before promoting from `switch (str)` to a hoisted `Map`
/// plus `undefined`-guarded dense integer `switch`.
pub const DEFAULT_MAP_DISPATCH_THRESHOLD: usize = 16;

/// Empirically tuned JSC codegen thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JscTuning {
    /// Arm count at which `if/else if` switches to `switch (str)` (`op_switch_string`).
    pub string_switch_min_arms: usize,
    /// Arm count at which `switch (str)` switches to `Map` + guarded dense integer `switch`.
    pub map_dispatch_threshold: usize,
    /// Maximum fixed length for pre-sized `new Array(n)` contiguous Butterfly collects.
    pub contiguous_array_limit: usize,
    /// JSC FTL hot-function inline bytecode budget in bytes.
    pub inline_bytecode_budget: usize,
}

impl Default for JscTuning {
    fn default() -> Self {
        Self {
            string_switch_min_arms: DEFAULT_STRING_SWITCH_MIN_ARMS,
            map_dispatch_threshold: DEFAULT_MAP_DISPATCH_THRESHOLD,
            contiguous_array_limit: crate::allocation::JSC_CONTIGUOUS_ARRAY_LIMIT,
            inline_bytecode_budget: 700,
        }
    }
}

fn deduplicate_arms(arms: &[StringDispatchArm]) -> Vec<&StringDispatchArm> {
    let mut seen = HashSet::with_capacity(arms.len());
    let mut unique = Vec::with_capacity(arms.len());
    for arm in arms {
        if seen.insert(arm.key.as_str()) {
            unique.push(arm);
        }
    }
    unique
}

/// Lower `table` into a JSC-tuned split dispatch (`if/else if` -> `op_switch_string` ->
/// hoisted `Map` + `SpecInt32Only`-guarded dense integer `switch`).
pub fn emit_hoisted_string_dispatch(
    table: &StringDispatchTable,
    table_var: &str,
    tuning: JscTuning,
) -> EmittedDispatch {
    let arms = deduplicate_arms(&table.arms);
    if arms.is_empty() {
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: table.default_js.clone().unwrap_or_default(),
        };
    }

    if arms.len() < tuning.string_switch_min_arms && arms.len() < tuning.map_dispatch_threshold {
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: emit_small_if_chain(
                &table.scrutinee_js,
                &arms,
                table.default_js.as_deref(),
                table_var,
            ),
        };
    }

    if arms.len() < tuning.map_dispatch_threshold {
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: emit_string_switch(
                &table.scrutinee_js,
                &arms,
                table.default_js.as_deref(),
            ),
        };
    }

    emit_map_int_dispatch(
        &table.scrutinee_js,
        &arms,
        table.default_js.as_deref(),
        table_var,
    )
}

fn emit_small_if_chain(
    scrutinee_js: &str,
    arms: &[&StringDispatchArm],
    default_js: Option<&str>,
    table_var: &str,
) -> String {
    let mut out = String::new();
    let key_expr = if arms.len() == 1 && is_simple_js_ident(scrutinee_js) {
        scrutinee_js.to_string()
    } else if arms.len() == 1 {
        js_arg_expr(scrutinee_js)
    } else if is_simple_js_ident(scrutinee_js) {
        scrutinee_js.to_string()
    } else {
        let bound = format!("{table_var}_k");
        out.push_str(&format!("const {bound}={};", js_arg_expr(scrutinee_js)));
        bound
    };

    for (idx, arm) in arms.iter().enumerate() {
        let kw = if idx == 0 { "if" } else { "else if" };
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

fn emit_string_switch(
    scrutinee_js: &str,
    arms: &[&StringDispatchArm],
    default_js: Option<&str>,
) -> String {
    let mut out = format!("switch({scrutinee_js}){{");
    for arm in arms {
        out.push_str(&format!(
            "case {}:{{{}}}break;",
            js_string_literal(&arm.key),
            arm.body_js
        ));
    }
    if let Some(def) = default_js {
        out.push_str(&format!("default:{{{def}}}"));
    }
    out.push('}');
    out
}

fn emit_map_int_dispatch(
    scrutinee_js: &str,
    arms: &[&StringDispatchArm],
    default_js: Option<&str>,
    table_var: &str,
) -> EmittedDispatch {
    let entries: Vec<String> = arms
        .iter()
        .enumerate()
        .map(|(idx, arm)| format!("[{},{idx}]", js_string_literal(&arm.key)))
        .collect();
    let hoisted_decl = format!("const {table_var}=new Map([{}]);", entries.join(","));

    let id_var = format!("{table_var}_i");
    let lookup_expr = format!("{table_var}.get({})", js_arg_expr(scrutinee_js));
    let bodies: Vec<&str> = arms.iter().map(|arm| arm.body_js.as_str()).collect();
    let dispatch_stmt = emit_int32_guarded_switch(&Int32GuardedSwitchSpec {
        scrutinee_expr_js: &lookup_expr,
        id_var: &id_var,
        case_bodies_js: &bodies,
        default_js,
    });

    EmittedDispatch {
        hoisted_decl: Some(hoisted_decl),
        dispatch_stmt,
    }
}
