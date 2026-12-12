use crate::compat::is_simple_js_ident;
use alloyc_codegen_js::js_string_literal;

/// Specification for a dense integer `switch` narrowed against `undefined`
/// to keep JSC DFG/FTL `SwitchImm` strictly `SpecInt32Only`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Int32GuardedSwitchSpec<'a> {
    /// JS expression returning either a dense `0..N-1` Int32 or `undefined` on miss.
    pub scrutinee_expr_js: &'a str,
    /// Local binding receiving the lookup result before the `!== undefined` check.
    pub id_var: &'a str,
    /// Ordered branch bodies for dense integer cases `0..case_bodies_js.len()`.
    pub case_bodies_js: &'a [&'a str],
    /// Optional fallback body executed when the lookup returns `undefined`.
    pub default_js: Option<&'a str>,
}

/// Specification for clearing an object property without triggering JSC Dictionary Mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PropertyClearSpec<'a> {
    pub object_js: &'a str,
    pub property: &'a str,
}

/// Specification for an outlined cold-path `try/catch` helper function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TryCatchHelperSpec<'a> {
    pub fn_name: &'a str,
    pub params_js: &'a str,
    pub try_body_js: &'a str,
    pub catch_body_js: &'a str,
}

/// Emit a `!== undefined`-guarded dense integer `switch` statement.
///
/// In JSC DFG/FTL, passing `Map.prototype.get(k)` directly to `switch` mixes
/// `SpecInt32Only` hits with `SpecOther` (`undefined`) misses, risking OSR exits or
/// blocking dense `SwitchImm` lowering. Guarding `id !== undefined` lets CFA narrow
/// `id` to `SpecInt32Only` inside the switch while routing misses cleanly to `else`.
pub fn emit_int32_guarded_switch(spec: &Int32GuardedSwitchSpec<'_>) -> String {
    let mut out = format!(
        "const {}={};if({}!==undefined){{switch({}){{",
        spec.id_var, spec.scrutinee_expr_js, spec.id_var, spec.id_var
    );
    for (idx, body) in spec.case_bodies_js.iter().enumerate() {
        out.push_str(&format!("case {idx}:{{{body}}}break;"));
    }
    out.push_str("}}");
    if let Some(def) = spec.default_js {
        out.push_str(&format!("else{{{def}}}"));
    }
    out
}

/// Emit a Structure-preserving property clear (`obj.prop = undefined`) instead of `delete`.
///
/// `delete` transitions a JSC `JSObject` into an uncacheable dictionary `Structure`,
/// invalidating monomorphic inline caches and triggering DFG/FTL OSR exits.
pub fn emit_property_clear(spec: &PropertyClearSpec<'_>) -> String {
    if is_simple_js_ident(spec.property) {
        format!("{}.{}=undefined;", spec.object_js, spec.property)
    } else {
        format!(
            "{}[{}]=undefined;",
            spec.object_js,
            js_string_literal(spec.property)
        )
    }
}

/// Emit a bitwise `|0` coercion to keep an index or counter in JSC `SpecInt32Only`.
pub fn emit_int32_coercion(expr_js: &str) -> String {
    if is_simple_js_ident(expr_js) {
        format!("({expr_js}|0)")
    } else {
        format!("(({expr_js})|0)")
    }
}

/// Emit a standalone `try/catch` helper function for cold-path outlining.
///
/// Outlining `try/catch` keeps hot caller loops free of exception-handler edges so
/// JSC FTL can apply LICM and aggressive inlining within its 700-byte bytecode budget.
pub fn emit_try_catch_helper(spec: &TryCatchHelperSpec<'_>) -> String {
    format!(
        "function {}({}){{try{{{}}}catch(_){{{}}}}}",
        spec.fn_name, spec.params_js, spec.try_body_js, spec.catch_body_js
    )
}
