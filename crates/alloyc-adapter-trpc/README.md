# `alloyc-adapter-trpc`

Post-bundle **tRPC v11** framework adapter (`TrpcAdapter`).

## Responsibilities
- Detects `@trpc/server` bindings (`initTRPC`, `TRPCError`, `fetchRequestHandler`, and namespace imports) via ESM imports, SourceMap V3 provenance, and zero-provenance structural AST fingerprinting (both unminified and minified bundles).
- Splits multi-declarator top-level tRPC statements in `pre_normalize` so minified bundles preserve exact evaluation order and zero-TDZ hoisting.
- Statically analyzes `initTRPC.context().meta().create(opts?)`, destructured/aliased helpers, `t.middleware(fn)`, reusable derived `t.procedure` chains (`.use()`, `.input()`, `.output()`, `.query()`, `.mutation()`), nested routers, inline router records, `t.mergeRouters(...)` (with duplicate-key checks), `fetchRequestHandler(...)`, and `createCallerFactory(...)` into `TrpcRouterIr` (`src/ir.rs`).
- Lowers routers (`src/codegen.rs`) into target-specialized O(1) dispatchers (`TargetProfile` string/Map/null-proto jump tables) and emits only the needed inline zero-dependency runtime helpers (batching `?batch=1`, JSON-RPC error formatting, `TRPCError`, sync-first input/output validators interoperating with `SchemaAdapter` / Standard Schema / Zod / Valibot, and null-prototype caller factories).
- Emits structured `Diagnostic`s (`compiled` / `fallback`) and declares `@trpc/server` dead-library erasure markers on `AdapterResult` so `alloyc-opt` remains 100% framework-agnostic.

## Boundaries (Enforced by `semguard`)
- All tRPC IR, Oxc AST analysis, and JS lowering live strictly inside this crate.
- Must not depend on `alloyc-opt` (in `[dependencies]`), `rquickjs`, or sibling adapters (`alloyc-adapter-hono`, `alloyc-adapter-schema`, etc.).
