# `alloyc-target-jsc`

JavaScriptCore (`apple-webkit-jsc`) implementation of the unified `alloyc_codegen_js::TargetCodegen` trait, plus JSC-specific Structure/Butterfly allocation, DFG/FTL OSR-exit avoidance, and WebKit/Safari runtime compatibility lowerings.

## Unified `TargetCodegen` Implementation

`JscTarget` wires all `TargetCodegen` hooks for `apple-webkit-jsc`:

- **`emit_hoisted_string_dispatch` / `emit_string_dispatch` (`dispatch.rs`)**:
  - `1..2` arms: `if`/`else if` chain (binds non-identifier scrutinees once).
  - `3..15` arms: `switch (scrutinee)` targeting JSC's compiled `op_switch_string` jump table without heap allocation.
  - `>= 16` arms (`APPLE_WEBKIT_JSC.string_dispatch_threshold`): hoistable `Map` + `!== undefined`-guarded dense integer `switch` returning `EmittedDispatch`, deduplicating duplicate keys first-arm-wins and keeping prototype/numeric keys (`"__proto__"`, `"constructor"`, `"0"`) safe.
- **`emit_json_response` & `emit_url_can_parse` (`compat.rs`)**:
  - `WebKitCompat::Safari15Plus` (default): `new Response(JSON.stringify(...), ...)` with fixed-shape inline options and feature-guarded `URL.canParse`.
  - `WebKitCompat::Safari17_4Plus` (`JscTarget::safari_17_4()`): direct `Response.json(...)` and direct `URL.canParse(...)`.
- **`emit_buffer_reclaim` & `emit_pre_await_drop`**:
  - Deterministic `ArrayBuffer.prototype.transfer(0)` reclamation respecting `auto_free_min_bytes = 8192`, `TypedArray.buffer`, `size_var_js` borrowed-buffer guards, and Safari 15+ `typeof ...transfer === "function"` checks (ungated on `Safari17_4Plus`).
  - `emit_pre_await_drop` returns `None` (`pre_await_drop = false` on JSC).
- **`emit_url_pathname`, `emit_web_crypto_digest`, `emit_web_crypto_uuid`, `emit_stream_transform`**:
  - Zero-allocation URL pathname slicing, standard Web Crypto (`crypto.subtle.digest`, `crypto.randomUUID()`), and WHATWG `new TransformStream()`.
- **`emit_array_hole_check` & `emit_object_entries_loop`**:
  - Sparse array hole checks via `(i in arr)` and `for-in` + `Object.prototype.hasOwnProperty.call` entries loops with `Object.entries(null)` throw parity.

## Additional JSC Allocation & OSR Primitives

- **Structure & Butterfly allocation (`allocation.rs`)**:
  - Fixed-shape monomorphic object literals (`emit_fixed_shape_object`) with `JSC_INLINE_PROPERTY_CAPACITY` (`6` `JSFinalObject` inline slots) and safe computed `["__proto__"]` keys.
  - Contiguous `new Array(n)` + indexed store (`JscTarget::emit_array_collect`) capped at `JSC_CONTIGUOUS_ARRAY_LIMIT` (`65_536`) to avoid JSC's sparse `ArrayStorage` mode.
- **DFG/FTL OSR exit avoidance (`osr.rs`)**:
  - `!== undefined`-narrowed dense integer switches (`emit_int32_guarded_switch`) keeping `SwitchImm` strictly `SpecInt32Only`.
  - Structure-preserving property resets (`obj.prop = undefined`, never `delete`) via `emit_property_clear`.
  - Int32 `|0` coercion (`emit_int32_coercion`) and cold-path `try/catch` helper outlining (`emit_try_catch_helper`, tuned for JSC FTL's 700-byte inline bytecode budget).

## Verification & Benchmarks

```sh
cargo gc test -p alloyc-target-jsc
/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc crates/alloyc-target-jsc/benches/jsc_patterns.js
bun crates/alloyc-target-jsc/benches/jsc_patterns.js
```

Raw host measurements are saved alongside the script in `benches/results.json`.

## Boundaries (Enforced by `semguard`)
- Depends only on `alloyc-air` and `alloyc-codegen-js`.
- Zero framework-specific code.
