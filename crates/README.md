# `crates/` — Native Rust `alloyc` Post-Bundle Compiler

`alloyc` is AlloyKit's native Rust post-bundle JavaScript/TypeScript optimizing compiler built on `oxc 0.162`. All framework-specific IR, analysis, and JS lowering lives strictly inside each `alloyc-adapter-*` crate; shared crates are 100% framework-agnostic.

## Layered Architecture (Enforced by `semguard`)

```
Layer 0 (Pure AIR)     : alloyc-air            — Framework-agnostic AIR primitives (StringDispatch, JsonResponseSpec) & TargetProfile
Layer 1 (JS & Targets) : alloyc-codegen-js     — Framework-agnostic JS lowering trait (`TargetCodegen`) & generic emitters
                         alloyc-target-workerd — Cloudflare Workers (workerd / V8) target hooks
                         alloyc-target-v8      — Node.js / Chromium V8 target hooks
                         alloyc-target-jsc     — Apple WebKit / JavaScriptCore target hooks
                         alloyc-target-bun     — Oven Bun (JSC) target hooks
                         alloyc-mir            — Framework-agnostic MIR (`TextEdit`, `ConstValue`, `ReachabilityGraph`, `ScopeStack`)
Layer 2 (Adapter API)  : alloyc-adapter        — `BundleAdapter` trait, `Diagnostic`, SourceMap V3 `ProvenanceIndex`
Layer 3 (Adapters)     : alloyc-adapter-*      — Self-contained framework adapters (IR + analysis + JS lowering): hono, schema, ...
Layer 4 (Optimizer)    : alloyc-opt            — Framework-agnostic pipeline: adapters -> dead-lib erasure -> const-fold -> minify
Layer 5 (Frontends)    : alloyc-cli            — Native CLI binary (`alloyc`)
                         alloyc-napi           — In-process Node/Bun NAPI addon (`alloyc.node`)
```
