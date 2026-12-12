# `alloyc-air`

Pure **Alloy Intermediate Representation (AIR)** data types and runtime **`TargetProfile`** metadata shared across all adapters and codegen backends.

## Responsibilities
- Canonical framework IR definitions (`hono::HonoAppIr`, `schema::SchemaIr`, path parsing/joining utilities).
- Runtime engine & platform target profiles (`TargetProfile`, `CLOUDFLARE_WORKERD_V8`, `resolve_target_profile` for 9 triples across V8, JSC, SpiderMonkey, Hermes, and QuickJS).

## Boundaries (Enforced by `semguard`)
- **Zero codegen:** No JS string emission or runtime helper generation (lives in `alloyc-codegen-js`).
- **Zero parser/runtime deps:** Must not depend on `oxc_*`, `rquickjs`, `alloyc-mir`, `alloyc-adapter*`, or `alloyc-opt`.
