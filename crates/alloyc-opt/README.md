# `alloyc-opt`

**Framework-agnostic** whole-program post-bundle optimizer pipeline (`compile_bundle`).

## Pipeline Stages
1. Optional SourceMap V3 `ProvenanceIndex` construction (returning typed `CompileError::Provenance`, parsed once and reused through minification).
2. Pluggable `&[&dyn BundleAdapter]` execution (`pre_normalize` + sequential `transform`, reusing parsed Oxc ASTs across unchanged stages through whole-program optimization & minify and forwarding structured `Diagnostic`s).
3. Cross-chunk dead ESM import/export sweeping (`esm_sweep.rs`) and demand-driven zero-copy $O(V + E)$ reachability-based dead library erasure (`erase.rs`) driven purely by adapter-returned `erased_packages` and `ErasureMarkers`, preserving live/entry ESM `import`/`export` boundaries and mapping producer offsets via `EditOffsetChain` when SourceMap V3 provenance is present.
4. Whole-program framework-agnostic optimizer passes (reusing parsed Oxc ASTs across consecutive no-op passes):
   - `fuel_eval.rs`: Fuel-bounded pure AST partial evaluator (recursive functions, corecursive `function*` generators, `.take()/.drop()/.toArray()`) + `@alloykit/comptime` evaluation with Audit #3 & Audit #7 DAG/null-proto/sparse-hole soundness guards.
   - `const_fold.rs`: Zero-copy whole-program constant folding with candidate pre-filtering, lexical `ScopeStack` shadowing, nested member-chain mutation & alias escape analysis, dead-branch elimination, and `.includes()` unrolling.
   - `deforest.rs`: Array pipeline loop fusion (`.map()/.filter()/.flatMap()/.reduce()/.find()/.some()/.every()/.length/.slice(0,K)`, plus target-gated V8 `.join(sep)` fusion), zero-tuple `Object.entries(obj)` fusion (`specs/ts_object_entries_fusion.spock`), and IEEE-754-exact `Math.max/min(...arr)` loop fusion.
   - `inline.rs`: Target-aware pure small-function inlining with CBV single-evaluation and lexical hygiene guards.
   - `sroa.rs`: Scalar replacement of non-escaping local object literals and tuple arrays.
   - `trmc.rs`: Self-tail-call elimination & OCaml-style `[@tail_mod_cons]` TRMC (`while (true)` lowering for direct tail calls, logical short-circuits, array cons, object-spread TRMC with ECMA-262 `CopyDataProperties`/`ToPropertyKey` & Audit #6b guards, exact const-int addition, and primitive-number bitwise accumulators).
   - `licm.rs`: Pure handler- & loop-invariant lifting (`new TextEncoder()`, non-stateful `new RegExp()`, `Intl.NumberFormat`/`DateTimeFormat`, readonly `Set`/`Map`, and Web/JSG fast paths) to deduplicated module-level `/* @__PURE__ */` constants.
   - `dispatch.rs`: Target-profile-tuned string `switch` lookup-table lowering (`NullProtoIntSwitch` vs `MapIntSwitch`).
   - `buffer_reclaim.rs`: Deterministic `ArrayBuffer`/`TypedArray` backing-store reclamation (`transfer(0)`) and pre-await NLL local drops (`specs/ts_pre_await_drop.spock`), parameterized by `TargetProfile`.
   - `sccp.rs`: Flow-sensitive Region-SSA sparse/dense conditional constant propagation & guard narrowing over mutable `let` bindings never written by nested closures.
   - `egraph.rs`: Bounded equality saturation with per-e-class abstract types (`is_bool`, `is_int32`, `const_bool`, `const_i32`), TDZ-safe local `const` type seeding, and `Eclear` B-hypergraph `local_prune()` for lossless cyclic e-node elimination.
   - `fn_merge.rs`: Generalized alpha-normalized + constant-parameterized top-level function outlining with thin identity/`.name`/`.length`-preserving wrappers.
5. `oxc_minifier` + `oxc_codegen` emission with single-parse TDZ hazard guarding, JSC `for`-init-with-`in` compatibility splitting, and `LookupCursor`-accelerated multi-pass `EditOffsetChain` SourceMap V3 chaining (`sourcemap.rs` + `minify.rs`).

## Boundaries (Enforced by `semguard`)
- **100% framework-agnostic:** Zero runtime dependencies on `alloyc-adapter-*`, `alloyc-codegen-js`, or `rquickjs`, and zero hardcoded framework identifiers (`SmartRouter`, `HonoBase`, `$Zod`, `__zod_global`, etc.) in `src/`.
