pub mod ast_util;
pub mod const_lattice;
pub mod edits;
pub mod escape;
pub mod free_vars;
pub mod graph;
pub mod js_emit;
pub mod purity;
pub mod scope;

pub use ast_util::{
    compute_hoist_insert_pos, get_static_string, get_static_uint_index, push_binding_names,
    push_binding_names_filtered, push_one_stmt_decl_names_filtered, push_stmt_decl_names,
    push_stmt_decl_names_filtered, split_variable_declaration, try_eval_static_json, unwrap_parens,
    unwrap_parens_and_ts,
};
pub use const_lattice::{ConstPrim, ConstValue};
pub use edits::{
    apply_text_edits, normalize_token_boundary_edits, overlaps_any_span, pick_safe_prefix,
    ByteSpan, SpanSet, TextEdit,
};
pub use escape::{
    analyze_binding_in_stmts, AccessKey, EscapeOptions, EscapeReport, MemberAccess,
    MethodCallAccess,
};
pub use free_vars::{
    analyze_higher_order_vars, collect_written_vars_in_expr, collect_written_vars_in_stmt,
    collect_written_vars_in_target, has_hoisted_decl_in_stmt, HigherOrderVarSummary,
};
pub use graph::{ReachabilityGraph, StmtNode};
pub use js_emit::{
    emit_js_string, emit_prop_key, escape_html_with_apos, is_html_raw_text_element,
    is_html_void_element, is_valid_js_ident, HoistPool,
};
pub use purity::{
    is_closed_pure_fn_expr, is_pure_constant_literal, is_pure_global, verify_closed_pure_fn,
    verify_closed_pure_fn_with_consts, PURE_GLOBALS,
};
pub use scope::ScopeStack;
