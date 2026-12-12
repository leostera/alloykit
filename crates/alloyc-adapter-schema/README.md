# `alloyc-adapter-schema`

Post-bundle **schema validation** adapter (`SchemaAdapter`) for **Zod v3/v4**, **Valibot**, and **Standard Schema**.

## Responsibilities
- Detects top-level schema declarations, inline validator arguments (`zValidator` / `sValidator` / `vValidator`), and `z.compile(...)` sites.
- **Fast path (`static_zod.rs`):** Extracts static Zod AST chains directly into `alloyc_air::schema::SchemaIr` in pure Rust with zero JS runtime startup.
- **Sandboxed fallback (`rquickjs`):** Slices and evaluates dynamic/composed Zod & Valibot schemas inside an isolated QuickJS runtime (64 MB RAM / 250 ms CPU cap, zero FS/network).
- Lowers `SchemaIr` via `alloyc-codegen-js`, performs lexical escape pruning, and declares Zod/Valibot erasure markers on `AdapterResult`.

## Boundaries (Enforced by `semguard`)
- Only crate permitted to depend on `rquickjs`.
- Must not depend on `alloyc-opt` or sibling adapters (`alloyc-adapter-hono`, etc.).
