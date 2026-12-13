# `alloyc-air`

Pure, 100% framework-agnostic **Alloy Intermediate Representation (AIR)** lowering specs and runtime **`TargetProfile`** metadata shared across all adapters, codegen backends, and target crates.

## Responsibilities
- Runtime engine & platform target profiles (`TargetProfile`, `CLOUDFLARE_WORKERD_V8`, `NODEJS_NODE_V8`, `GOOGLE_CHROMIUM_V8`, `OVEN_BUN_JSC`, `APPLE_WEBKIT_JSC`, `MOZILLA_FIREFOX_SPIDERMONKEY`, `ORACLE_GRAALJS`, `GENERIC_ES_ANY`, `resolve_target_profile`), 4-engine TTI calibration knobs, and `OptimizePreset` (`Size | Balanced | Speed`).
- Framework-agnostic lowering specs:
  - `dispatch`: `StringDispatchTable`, `StringDispatchArm`
  - `json`: `JsonResponseSpec`
  - `memory`: `BufferReclaimSpec`, `BufferKind`, `PreAwaitDropSpec`
  - `web`: `UrlParseCheckSpec`, `UrlPathnameSpec`, `WebCryptoDigestSpec`, `CryptoHashAlgorithm`, `StreamTransformSpec`
  - `loops`: `ArrayHoleCheckSpec`, `ObjectEntriesLoopSpec`, `LoopDeclKind`

## Boundaries (Enforced by `semguard`)
- **Zero framework code:** All framework-specific IR lives strictly in `alloyc-adapter-*`.
- **Zero codegen:** No JS string emission or runtime helper generation (lives in `alloyc-codegen-js` / `alloyc-target-*`).
- **Zero parser/runtime deps:** Must not depend on `oxc_*`, `rquickjs`, `alloyc-mir`, `alloyc-adapter*`, or `alloyc-opt`.
