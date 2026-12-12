# `alloyc-codegen-js`

Framework-agnostic **AIR + `TargetProfile` -> JavaScript** lowering contract (`TargetCodegen`) and default profile-driven JS emitters implemented by `alloyc-target-{workerd,v8,jsc,bun}`.

## Responsibilities
- `TargetCodegen` trait & `EmittedDispatch`:
  - `emit_json_response`, `emit_default_json_response`, `emit_hoisted_headers`
  - `emit_string_dispatch` / `emit_hoisted_string_dispatch` (with `["__proto__"]` key safety)
  - `emit_buffer_reclaim` (`ArrayBuffer.prototype.transfer(0)`)
  - `emit_pre_await_drop` (NLL `x = undefined;` before `await`)
  - `emit_url_can_parse`, `emit_url_pathname`, `emit_fast_query_get`, `emit_fast_query_get_fn`
  - `emit_web_crypto_digest`, `emit_web_crypto_uuid`
  - `emit_stream_transform`
  - `emit_array_hole_check`, `emit_object_entries_loop`
- Default `*_for_profile` implementations so every `alloyc-target-*` crate inherits sound defaults and overrides only engine/runtime-specific fast-paths.

## Boundaries (Enforced by `semguard`)
- Depends **only** on `alloyc-air` (and `serde_json` for literal escaping).
- Zero framework-specific code; must not depend on `oxc_*`, `rquickjs`, `alloyc-mir`, `alloyc-adapter*`, or `alloyc-opt`.
