# `alloyc-mir`

Framework-agnostic **Mid-level Intermediate Representation (MIR)** primitives shared by optimizer passes and adapters.

## Responsibilities
- `ByteSpan`, `TextEdit`, `overlaps_any_span`, & `apply_text_edits`: Non-overlapping byte-span source edit engine.
- `ConstPrim` / `ConstValue`: Static constant propagation lattice.
- `ReachabilityGraph` / `StmtNode`: $O(V + E)$ top-level statement reachability analysis for dead library erasure.
- `ScopeStack<'a>`: Zero-allocation undo-log lexical shadowing tracker for Oxc AST visitors.
- `ast_util`: Shared Oxc AST/scope helpers (`compute_hoist_insert_pos`, `unwrap_parens`, `push_binding_names*`, `push_stmt_decl_names*`, `get_static_string`, `get_static_uint_index`, `try_eval_static_json`).
- `js_emit`: Shared JS/HTML emission helpers (`is_valid_js_ident`, `emit_js_string`, `emit_prop_key`, `escape_html_with_apos`, `is_html_void_element`, `is_html_raw_text_element`) and deduped module-level `HoistPool`.
- `purity`: Shared closed-pure-function verifier (`verify_closed_pure_fn`, `is_closed_pure_fn_expr`, `is_pure_constant_literal`, `PURE_GLOBALS`).
- `escape`: Shared lexical escape & access analyzer (`analyze_binding_in_stmts`) for SROA, function-level hoisting, and adapter analyses.
- `free_vars`: Higher-order closure free-variable write & hoisted-declaration analysis (`analyze_higher_order_vars`, `collect_written_vars_in_expr`, `collect_written_vars_in_stmt`, `collect_written_vars_in_target`, `has_hoisted_decl_in_stmt`) for flow-sensitive mutable-`let` SCCP.

## Boundaries (Enforced by `semguard`)
- 100% framework-agnostic (zero Hono/Zod/Valibot/tRPC/XState awareness).
- Must not depend on `alloyc-air`, `alloyc-codegen-js`, `alloyc-adapter*`, or `rquickjs`.
