# `alloyc-mir`

Framework-agnostic **Mid-level Intermediate Representation (MIR)** primitives shared by optimizer passes and adapters.

## Responsibilities
- `TextEdit` & `apply_text_edits`: Non-overlapping byte-span source edit buffer.
- `ConstPrim` / `ConstValue`: Static constant propagation lattice.
- `ReachabilityGraph` / `StmtNode`: $O(V + E)$ top-level statement reachability analysis for dead library erasure.
- `ScopeStack<'a>`: Zero-allocation undo-log lexical shadowing tracker for Oxc AST visitors.
- `ast_util`: Shared Oxc AST/scope helpers (`unwrap_parens`, `push_binding_names*`, `push_stmt_decl_names*`, `get_static_string`, `get_static_uint_index`, `try_eval_static_json`).
- `purity`: Shared closed-pure-function verifier (`verify_closed_pure_fn`, `is_closed_pure_fn_expr`, `is_pure_constant_literal`, `PURE_GLOBALS`).
- `escape`: Shared lexical escape & access analyzer (`analyze_binding_in_stmts`) for SROA, function-level hoisting, and adapter analyses.

## Boundaries (Enforced by `semguard`)
- 100% framework-agnostic (zero Hono/Zod/Valibot/tRPC/XState awareness).
- Must not depend on `alloyc-air`, `alloyc-codegen-js`, `alloyc-adapter*`, or `rquickjs`.
