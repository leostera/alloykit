# `crates/` — Native Rust `alloyc` Post-Bundle Compiler

`alloyc` is AlloyKit's native Rust post-bundle JavaScript/TypeScript optimizing compiler built on `oxc 0.162`. It parses a bundled ESM entry (plus optional SourceMap V3), extracts framework constructs into pure Alloy Intermediate Representation (AIR), emits target-tuned JavaScript, erases dead framework runtimes via reachability analysis, runs whole-program constant folding, and minifies with chained source maps.

## Layered Architecture (Enforced by `semguard`)

```
Layer 0 (Pure Data)    : alloyc-air            — Pure AIR structs & TargetProfile metadata (no Oxc, no codegen, no QuickJS)
Layer 1 (MIR + Codegen): alloyc-mir            — Framework-agnostic MIR (TextEdit, ConstValue, ReachabilityGraph, ScopeStack)
                         alloyc-codegen-js     — Pure AIR + TargetProfile -> JavaScript lowering emitters
Layer 2 (Adapter API)  : alloyc-adapter        — BundleAdapter trait, AdapterContext/Result, SourceMap V3 ProvenanceIndex
Layer 3 (Adapters)     : alloyc-adapter-hono   — Hono v5 router, middleware, sub-router, hono/route & validator compilation
                         alloyc-adapter-schema — Zod v3/v4, Valibot & Standard Schema compilation (static AST + QuickJS)
Layer 4 (Optimizer)    : alloyc-opt            — Framework-agnostic pipeline: adapters -> dead-lib erasure -> const-fold -> minify
Layer 5 (Frontends)    : alloyc-cli            — Native CLI binary (`alloyc`)
                         alloyc-napi           — In-process Node/Bun NAPI addon (`alloyc.node`)
```

## Build & Verify

```bash
cargo gc test --workspace
cargo gc clippy --workspace
cargo gc build --release -p alloyc-cli -p alloyc-napi
~/.cargo/bin/semguard check
```
