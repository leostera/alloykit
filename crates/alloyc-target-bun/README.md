# `alloyc-target-bun`

Oven Bun (`oven-bun-jsc`) target profile and JS lowering backend implementing the full unified `alloyc_codegen_js::TargetCodegen` trait.

## Boundaries (Enforced by `semguard`)
- Depends only on `alloyc-air` and `alloyc-codegen-js`.
- 100% framework-agnostic (zero framework identifiers or adapter logic).

## Lowering Hooks

### Unified `TargetCodegen` Implementation (`BunTarget`)
- **`profile()`**: Returns `OVEN_BUN_JSC` (`oven-bun-jsc`, `TargetEngine::Jsc`, `MapIntSwitch`, threshold `16`, `auto_free_min_bytes: 8192`, `omit_transfer_feature_check: true`, `pre_await_drop: false`, `use_fast_json_response: true`, `prefer_native_web_fast_paths: true`, `inline_bytecode_budget: 700`, `array_hole_check: In`, `object_entries_loop: ForIn`, `prefer_new_array_collect: true`).
- **`emit_json_response(&JsonResponseSpec)`**: Lowers to Bun's native Zig `Response.json(payload[, { status, headers }])`, preserving caller-supplied `Content-Type` headers, `Headers` / tuple / object bags, comma-expression payload parenthesization, and Fetch-spec `TypeError` on non-serializable payloads.
- **`emit_hoisted_string_dispatch(&StringDispatchTable, table_var)`** & **`emit_string_dispatch`**:
  - `0` arms: emits default body directly.
  - `1` arm: direct `if (scrutinee === key)` branch.
  - `2..threshold` (`< 16`): JSC native `switch (scrutinee)` (`op_switch_string` jump table, single scrutinee evaluation, zero table allocation).
  - `>= threshold` (`>= 16`): `EmittedDispatch` splitting module-scope `const tbl = new Map([...]);` from hot-path `switch (tbl.get(scrutinee))` (`op_switch_imm`), immune to prototype keys (`__proto__`, `constructor`, `toString`), with first-match key deduplication.
- **`emit_buffer_reclaim(&BufferReclaimSpec)`**: Guard-free ES2024 `transfer(0)` reclamation above `8192` bytes (`omit_transfer_feature_check = true`), with borrowed-buffer `size_var_js` safety and `!detached` guard.
- **`emit_pre_await_drop(&PreAwaitDropSpec)`**: Disabled (`None`) on JSC (`pre_await_drop = false`).
- **`emit_url_can_parse(&UrlParseCheckSpec)`**: Native `URL.canParse(...)` with safe comma parenthesization.
- **`emit_url_pathname(&UrlPathnameSpec)`**: Zero-allocation URL pathname slicing.
- **`emit_web_crypto_digest(&WebCryptoDigestSpec)`** & **`emit_web_crypto_uuid()`**: Native BoringSSL `crypto.subtle.digest(...)` and `crypto.randomUUID()`.
- **`emit_stream_transform(&StreamTransformSpec)`**: Standard `new TransformStream()`.
- **`emit_array_hole_check(&ArrayHoleCheckSpec)`**: JSC `(<index> in <array>)` sparse-array check with safe operand parenthesization.
- **`emit_object_entries_loop(&ObjectEntriesLoopSpec)`**: JSC `for-in` loop with `Object.prototype.hasOwnProperty.call` guard.

### Bun / JSC Native Extensions on `BunTarget`
- **`emit_serve(&BunServeSpec)`**: Lowers static `Response` routes, parameterized routes (`/users/:id`), and per-HTTP-method maps (`{ GET, POST }`) to Bun's native Zig `Bun.serve({ routes, fetch })` router.
- **`emit_hash(BunHashAlgorithm, input_js, seed_js)`**: Native `Bun.hash.{wyhash,rapidhash,crc32,adler32,xxHash32,xxHash64,xxHash3}` for non-cryptographic digests.
- **`emit_escape_html(input_js)`**: SIMD `Bun.escapeHTML` (exact 5-character `& < > " '` parity).
- **`emit_utf8_byte_length(input_js)`**: Zero-allocation `Buffer.byteLength` (100% parity with `TextEncoder.encode(s).byteLength` including CJK, emoji, and lone surrogates).
- **`emit_utf8_encode(input_js, encoder_var)`**: Hoisted `<te>.encode(s)` for strict `Uint8Array` identity, or `Buffer.from(s, "utf8")` for bulk encoding.
- **`emit_url_can_parse_with_base(url_js, base_js)`**: Native `URL.canParse(url[, base])`.
- **`emit_array_collect(&ArrayCollectSpec)`**: JSC FTL `new Array(len)` + indexed writes.

## Verification & Microbenchmarks

```bash
# Unit tests + live Oven Bun runtime semantic parity tests (including Bun.serve HTTP roundtrip)
cargo gc test -p alloyc-target-bun

# Strict Clippy + workspace tests + architectural purity gate
cargo gc clippy -p alloyc-target-bun --all-targets -- -D warnings
cargo gc test --workspace
~/.cargo/bin/semguard check

# Live Bun microbenchmark suite (verifies parity before timing; saves optional raw JSON)
bun run crates/alloyc-target-bun/benches/bun_microbench.ts
```
