# `alloyc-mir`

Framework-agnostic **Mid-level Intermediate Representation (MIR)** primitives shared by optimizer passes and adapters.

## Responsibilities
- `TextEdit` & `apply_text_edits`: Non-overlapping byte-span source edit buffer.
- `ConstPrim` / `ConstValue`: Static constant propagation lattice.
- `ReachabilityGraph` / `StmtNode`: $O(V + E)$ top-level statement reachability analysis for dead library erasure.
- `ScopeStack<'a>`: Zero-allocation undo-log lexical shadowing tracker for Oxc AST visitors.

## Boundaries (Enforced by `semguard`)
- 100% framework-agnostic (zero Hono/Zod/Valibot/tRPC/XState awareness).
- Must not depend on `alloyc-air`, `alloyc-codegen-js`, `alloyc-adapter*`, or `rquickjs`.
