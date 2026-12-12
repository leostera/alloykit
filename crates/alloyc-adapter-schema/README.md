# `alloyc-adapter-schema`

Post-bundle **schema validation** adapter (`SchemaAdapter`) for **Zod v3/v4**, **Valibot**, and **Standard Schema**.

## Responsibilities
- Detects top-level schema declarations, `~standard` sites, inline validator arguments (`zValidator` / `sValidator` / `vValidator`), `z.compile(...)`, and `@alloykit/schema` `compile(...)` sites.
- **Fast path (`static_zod.rs`):** Extracts static Zod AST chains (namespace objects, tree-shaken Rolldown/Bun direct factories, and `exactOptional`) directly into `SchemaIr` in pure Rust with zero JS runtime startup.
- **Sandboxed fallback (`rquickjs`):** Zero-copy slices and evaluates dynamic/composed Zod & Valibot schemas (including recursive `z.lazy` / `v.lazy`, `catch` / `v.fallback`, and deterministic static defaults) inside a thread-local pooled QuickJS runtime (pre-evaluated inspector, `globalThis` isolation, 64 MB RAM / 1500 ms CPU cap, zero FS/network).
- Lowers `SchemaIr` via `codegen.rs` with Standard Schema v1 parity, performs lexical escape pruning, emits structured `Diagnostic::compiled` / `Diagnostic::fallback` entries, and withholds vendor erasure markers whenever any schema from that vendor falls back.

## Boundaries (Enforced by `semguard`)
- Only crate permitted to depend on `rquickjs`.
- Must not depend on `alloyc-opt` or sibling adapters (`alloyc-adapter-hono`, etc.).
