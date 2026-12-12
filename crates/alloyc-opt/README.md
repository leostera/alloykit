# `alloyc-opt`

**Framework-agnostic** whole-program post-bundle optimizer pipeline (`compile_bundle`).

## Pipeline Stages
1. Optional SourceMap V3 `ProvenanceIndex` construction (returning typed `CompileError::Provenance`, parsed once and reused through minification).
2. Pluggable `&[&dyn BundleAdapter]` execution (`pre_normalize` + sequential `transform`, reusing parsed Oxc ASTs across unchanged stages through const-fold & minify and forwarding structured `Diagnostic`s).
3. Demand-driven zero-copy $O(V + E)$ reachability-based dead library erasure (`erase.rs`) driven purely by adapter-returned `erased_packages` and `ErasureMarkers`, preserving ESM `import`/`export` boundaries.
4. Zero-copy whole-program constant folding (`const_fold.rs`) with candidate pre-filtering, lexical `ScopeStack` shadowing, nested mutation/escape analysis, dead-branch elimination, and `.includes()` unrolling.
5. `oxc_minifier` + `oxc_codegen` emission with single-parse TDZ hazard guarding and `LookupCursor`-accelerated multi-pass `EditOffsetChain` SourceMap V3 chaining (`sourcemap.rs` + `minify.rs`).

## Boundaries (Enforced by `semguard`)
- **100% framework-agnostic:** Zero runtime dependencies on `alloyc-adapter-*`, `alloyc-codegen-js`, or `rquickjs`, and zero hardcoded framework identifiers (`SmartRouter`, `HonoBase`, `$Zod`, `__zod_global`, etc.) in `src/`.
