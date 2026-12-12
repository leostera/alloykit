pub mod ast_util;
pub mod const_lattice;
pub mod edits;
pub mod escape;
pub mod graph;
pub mod purity;
pub mod scope;

pub use ast_util::{
    get_static_string, get_static_uint_index, push_binding_names, push_binding_names_filtered,
    push_one_stmt_decl_names_filtered, push_stmt_decl_names, push_stmt_decl_names_filtered,
    try_eval_static_json, unwrap_parens, unwrap_parens_and_ts,
};
pub use const_lattice::{ConstPrim, ConstValue};
pub use edits::{apply_text_edits, pick_safe_prefix, TextEdit};
pub use escape::{
    analyze_binding_in_stmts, AccessKey, EscapeOptions, EscapeReport, MemberAccess,
    MethodCallAccess,
};
pub use graph::{ReachabilityGraph, StmtNode};
pub use purity::{
    is_closed_pure_fn_expr, is_pure_constant_literal, is_pure_global, verify_closed_pure_fn,
    PURE_GLOBALS,
};
pub use scope::ScopeStack;
