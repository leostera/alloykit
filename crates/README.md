# `crates/` — Native Rust `alloyc` Post-Bundle Compiler

`alloyc` is AlloyKit's native Rust post-bundle JavaScript/TypeScript optimizing compiler built on `oxc 0.162`. All framework-specific IR, analysis, and JS lowering lives strictly inside each `alloyc-adapter-*` crate; shared crates are 100% framework-agnostic.

## Layered Architecture (Enforced by `semguard`)

```
Layer 0 (Pure AIR)     : alloyc-air            — Framework-agnostic AIR primitives, 4-engine `TargetProfile` TTI, and `OptimizePreset` (`Size | Balanced | Speed`)
Layer 1 (JS & Targets) : alloyc-codegen-js     — Framework-agnostic JS lowering trait (`TargetCodegen`) & generic emitters
                         alloyc-target-workerd — Cloudflare Workers (workerd / V8) target hooks
                         alloyc-target-v8      — Node.js / Chromium V8 target hooks
                         alloyc-target-jsc     — Apple WebKit / JavaScriptCore target hooks
                         alloyc-target-bun     — Oven Bun (JSC) target hooks
                         alloyc-mir            — Framework-agnostic MIR (`ByteSpan`, `TextEdit`, `ConstValue`, `ReachabilityGraph`, `ScopeStack`, `free_vars`, `ast_util`, `purity`, `escape`, `js_emit`/`HoistPool`)
Layer 2 (Adapter API)  : alloyc-adapter        — `BundleAdapter` trait, `Diagnostic`, SourceMap V3 `ProvenanceIndex`, 3-pass `CrossChunkEsmGraph`
Layer 3 (Adapters)     : alloyc-adapter-*      — Self-contained framework adapters (12): angular, drizzle, effect, hono, nextjs, react, schema, solid, svelte, trpc, vue, xstate
Layer 4 (Optimizer)    : alloyc-opt            — 14-stage framework-agnostic pipeline: adapters -> dead-lib erasure -> fuel_eval -> specialize/devirt -> inline -> sroa+trmc -> buffer_reclaim -> deforest/licm/dispatch -> sccp/egraph/cse -> contify/uncurry/fn_merge -> const-fold -> minify
Layer 5 (Frontends)    : alloyc-cli            — Native CLI binary (`alloyc`, single-file & parallel multi-chunk directory mode)
                         alloyc-napi           — In-process Node/Bun NAPI addon (`alloyc.node`)
```
