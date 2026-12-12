# `alloyc-opt`

**Framework-agnostic** whole-program post-bundle optimizer pipeline (`compile_bundle`).

## Pipeline Stages
1. Optional SourceMap V3 `ProvenanceIndex` construction.
2. Pluggable `&[&dyn BundleAdapter]` execution (`pre_normalize` + sequential `transform`, reusing parsed Oxc ASTs across no-op adapters).
3. $O(V + E)$ reachability-based dead library erasure (`erase.rs`) driven purely by adapter-returned `erased_packages` and `ErasureMarkers`.
4. Whole-program constant folding (`const_fold.rs`) with lexical `ScopeStack` shadowing, mutation/escape analysis, dead-branch elimination, and `.includes()` unrolling.
5. `oxc_minifier` + `oxc_codegen` emission with chained SourceMap V3 generation (`minify.rs`).

## Boundaries (Enforced by `semguard`)
- **100% framework-agnostic:** Zero runtime dependencies on `alloyc-adapter-*`, `alloyc-codegen-js`, or `rquickjs`, and zero hardcoded framework identifiers (`SmartRouter`, `HonoBase`, `$Zod`, `__zod_global`, etc.) in `src/`.
