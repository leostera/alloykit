# `alloyc-adapter-effect`

Post-bundle **EffectTS (v4 & v3)** AOT compiler adapter (`EffectAdapter`) implementing `alloyc_adapter::BundleAdapter`.

## Responsibilities
- **Namespace & Library Detection (`src/analyze.rs`):** Fingerprints bundled (minified or unminified) `__export` namespaces and ESM imports for `Effect`, `Layer`, `Context`/`ServiceMap`, `Data`, `Match`, `Schema`, `Exit`, `ManagedRuntime`, `pipe`, and ambient fiber namespaces (`Fiber`, `Clock`, `Scheduler`, etc.) with or without SourceMap V3 provenance.
- **Pure Effect IR & Capability Lattice (`src/ir.rs`):** Tracks `is_async`, `can_fail`, `can_die`, required `services`, and lexical `needs_scope` across 40+ Effect constructors, pipe/data-first combinators, `LayerIr` DAGs, `GenStep`s, and `MatchIr`.
- **Zero-Allocation JS Lowering (`src/codegen.rs`):** Compiles `Effect.gen`, `Effect.fn`, `Effect.runSync`/`runSyncExit`/`runPromise`/`runPromiseExit`, `ManagedRuntime`, diamond-memoized `Layer` DI, service method specialization, lexical `Effect.scoped` LIFO finalizers, `Data.TaggedError`, `Exit.isSuccess`/`isFailure`, and `Match.value` switches into zero-generator JS with a minimal inline runtime preamble.
- **Tier-2 CPS Generator Erasure (`src/cps.rs`):** Compiles standalone `Effect.gen` and `Effect.fnUntraced` bodies yielding external/fiber Effects into native `Effect.suspend` / `flatMap` / `map` / `asVoid` chains obeying `specs/cps_generator_erasure.spock`.
- **Static Effect Schema v4 Compiler (`src/schema_v4.rs`):** Pure-Rust AST analysis and monomorphic JS validator codegen for `Schema.decodeUnknownEffect`, `Schema.decodeUnknownSync`, `Schema.is`, and `Schema.toStandardSchemaV1` (discriminated union switch, literal unions, optional keys, arrays/tuples, all v4 checks).
- **Soundness & Erasure:** Enforces Formal Audit #7/#9 soundness invariants (D7-9 `try/finally` fallible `yield*` fallback, D7-10 nested `Exit.isSuccess(Effect.runSyncExit(...))`, A9-1 function-scoped local binding isolation, hybrid fiber fallback), emits structured `Diagnostic`s, and declares `effect` erasure markers on `AdapterResult` so `alloyc-opt` remains 100% framework-agnostic.

## Boundaries (Enforced by `semguard`)
- All Effect IR, CPS erasure, Schema v4 analysis, and JS lowering live strictly inside this crate.
- Must not depend on `alloyc-opt` (in `[dependencies]`), `rquickjs`, or sibling adapters (`alloyc-adapter-hono`, `alloyc-adapter-schema`, etc.).
