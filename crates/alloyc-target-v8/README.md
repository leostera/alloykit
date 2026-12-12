# `alloyc-target-v8`

V8 (`nodejs-node-v8`, `google-chromium-v8`) target profile, tuning parameters, and JS lowering hooks implementing the unified `alloyc_codegen_js::TargetCodegen` trait.

## Lowering Hooks & V8 Calibration

- **Unified `TargetCodegen` implementation (`V8Target`)**:
  - `V8Target::node()` (`nodejs-node-v8`) and `V8Target::chromium()` (`google-chromium-v8`), plus `V8Target::from_profile(...)` and `V8Target::with_tuning(...)`.
  - `emit_hoisted_string_dispatch` / `emit_string_dispatch`: inline `if`/`else if` chain (with single-evaluation scrutinee binding) below threshold (`8` arms), and hoisted `Object.assign(Object.create(null), ...)` + dense `0..N` integer `switch` at/above threshold. Preserves first-arm-wins deduplication and computed `["__proto__"]` key safety.
  - `emit_json_response` / `emit_json_response_with_shared_headers`: monomorphic `{status,headers}` init literals and module-hoisted plain `{"content-type":"application/json"}` header objects (avoids undici's `Headers` iterator-cloning slow path and beats `Response.json(...)` on Node.js V8 14.6).
  - `emit_buffer_reclaim` / `emit_auto_free_buffer`: ES2024 `ArrayBuffer.prototype.transfer(0)` cleanup gated by `auto_free_min_bytes` (`4096` bytes), `size_var_js` borrowed-buffer guard, and `omit_transfer_feature_check` (`true` on Node.js, `false` on Chromium).
  - `emit_pre_await_drop`: emits `x=undefined;` before `await` when `pre_await_drop` is enabled (`true` on V8).
  - `emit_url_can_parse`, `emit_url_pathname`, `emit_web_crypto_digest`, `emit_web_crypto_uuid`, `emit_stream_transform`, `emit_array_hole_check` (`in`), `emit_object_entries_loop` (`for..in` + `hasOwnProperty`).
- **Hidden-class & elements-kind helpers (`hidden_class`)**:
  - `emit_monomorphic_object`, `emit_monomorphic_class`, `emit_clear_property`: deterministic property order with explicit `undefined` slots and zero `delete` (preserving `%HaveSameMap` and `%HasFastProperties`).
  - `emit_array_collect`: emits `[]` + `.push(...)` to maintain `PACKED_*_ELEMENTS` instead of V8's `HOLEY_*` elements kind.
- **Node.js native Buffer fast paths (`json_buffer`)**:
  - `emit_utf8_encode`, `emit_utf8_byte_length`, `emit_bytes_concat`, `emit_json_buffer`: lower to `Buffer.from`, `Buffer.byteLength`, and `Buffer.concat` on `nodejs-node-v8`, and Web-standard `TextEncoder` / `Uint8Array` on `google-chromium-v8`.

## Verification & Benchmarks

- Unit + Node.js V8 runtime verification (`--allow-natives-syntax`):
  `cargo gc test -p alloyc-target-v8`
- Reproducible Node.js V8 microbenchmarks (writes `benches/results.json`):
  `node crates/alloyc-target-v8/benches/v8_shapes_bench.mjs`

## Boundaries (Enforced by `semguard`)
- Depends only on `alloyc-air` and `alloyc-codegen-js`.
- Zero framework-specific code.
