# `alloyc-target-jsc`

JavaScriptCore (`apple-webkit-jsc`) implementation of `alloyc_codegen_js::TargetCodegen`, plus JSC-specific Structure/Butterfly allocation, DFG/FTL OSR-exit avoidance, and WebKit/Safari runtime compatibility lowerings.

## Lowering Strategies

- **String dispatch (`dispatch.rs`)**:
  - `1..2` arms: `if`/`else if` chain (binds non-identifier scrutinees once).
  - `3..15` arms: `switch (scrutinee)` targeting JSC's compiled `op_switch_string` jump table without heap allocation.
  - `>= 16` arms (`APPLE_WEBKIT_JSC.string_dispatch_threshold`): hoistable `Map` + `!== undefined`-guarded dense integer `switch` (`emit_split_string_dispatch`), deduplicating duplicate keys with first-arm-wins semantics and keeping prototype/numeric keys (`"__proto__"`, `"constructor"`, `"0"`) safe.
- **Structure & Butterfly allocation (`allocation.rs`)**:
  - Fixed-shape monomorphic object literals (`emit_fixed_shape_object`) with `JSC_INLINE_PROPERTY_CAPACITY` (`6` `JSFinalObject` inline slots) and safe computed `["__proto__"]` keys.
  - Contiguous `new Array(n)` + indexed store (`emit_array_collect`) capped at `JSC_CONTIGUOUS_ARRAY_LIMIT` (`65_536`) to stay out of JSC's sparse `ArrayStorage` mode.
  - Sparse array hole checks via `(i in arr)` (`emit_array_hole_check`) and zero-tuple `Object.entries` loops via `for (const k in o) if (Object.hasOwn(o, k))` (`emit_object_entries_loop`).
- **DFG/FTL OSR exit avoidance (`osr.rs`)**:
  - `!== undefined`-narrowed dense integer switches (`emit_int32_guarded_switch`) to keep `SwitchImm` strictly `SpecInt32Only`.
  - Structure-preserving property resets (`obj.prop = undefined`, never `delete`) via `emit_property_clear`.
  - Int32 coercion (`emit_int32_coercion`) and cold-path `try/catch` helper outlining (`emit_try_catch_helper`, tuned for JSC FTL's 700-byte inline bytecode budget).
- **WebKit / Safari compatibility (`compat.rs`)**:
  - `WebKitCompat::Safari15Plus` (default for `JscTarget::new()`): `new Response(JSON.stringify(...), ...)` with fixed-shape inline options, feature-guarded `ArrayBuffer.prototype.transfer(0)` (`auto_free_min_bytes = 8192`), and feature-guarded `URL.canParse`.
  - `WebKitCompat::Safari17_4Plus` (`JscTarget::safari_17_4()`): direct `Response.json(...)` (when no custom headers), ungated `ArrayBuffer.prototype.transfer(0)`, and direct `URL.canParse(...)`.
  - `emit_pre_await_drop` is a no-op (`pre_await_drop = false` on JSC).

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
