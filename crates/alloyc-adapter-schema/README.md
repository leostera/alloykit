# `alloyc-adapter-schema`

Post-bundle **schema validation** adapter (`SchemaAdapter`) for **Zod v3/v4**, **Valibot**, and **Standard Schema**.

## Responsibilities
- Detects top-level schema declarations, `~standard` sites, inline validator arguments (`zValidator` / `sValidator` / `vValidator`), `z.compile(...)`, `z.toJSONSchema(...)` / `~standard.jsonSchema`, and `@alloykit/schema` `compile` / `compileJson` / `compileStringify` sites.
- **Fast path (`static_zod.rs`):** Extracts static Zod AST chains (namespace objects, tree-shaken Rolldown/Bun direct factories, `discriminatedUnion`, `intersection`, `coerce`, `pipe`, `catch`, `prefault`, `looseObject`, `exactOptional`, and recursive `z.lazy`) directly into `SchemaIr` in pure Rust with zero JS runtime startup.
- **Closed-function verifier (`closed_fn.rs`):** Verifies pure zero-capture predicates and transforms (`v.custom`, `v.check`, `v.transform`) via Oxc AST lexical scope analysis before hoisting AOT.
- **Sandboxed fallback (`rquickjs`):** Zero-copy slices and evaluates dynamic/composed Zod v3/v4 & Valibot v1 schemas and static JSON Schemas inside a thread-local pooled QuickJS runtime (pre-evaluated inspector, `globalThis` isolation, 64 MB RAM / 1500 ms CPU cap, zero FS/network).
- Lowers `SchemaIr` via `codegen.rs` (O(1) `switch` discriminated unions, strict/peer-key intersections, schema-specialized JSON parser & stringifier, static JSON Schema folding, Standard Schema v1 parity), performs lexical escape pruning, emits structured `Diagnostic::compiled` / `Diagnostic::fallback` entries, and withholds vendor erasure markers whenever any schema from that vendor falls back.

## Boundaries (Enforced by `semguard`)
- Only crate permitted to depend on `rquickjs`.
- Must not depend on `alloyc-opt` or sibling adapters (`alloyc-adapter-hono`, etc.).
