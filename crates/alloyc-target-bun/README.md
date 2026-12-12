# `alloyc-target-bun`

Oven Bun (`oven-bun-jsc`) target profile and JS lowering backend implementing `alloyc_codegen_js::TargetCodegen`.

## Boundaries (Enforced by `semguard`)
- Depends only on `alloyc-air` and `alloyc-codegen-js`.
- 100% framework-agnostic (zero framework identifiers or adapter logic).

## Lowering Hooks

### `TargetCodegen` Implementation (`BunTarget`)
- **`profile()`**: Returns `OVEN_BUN_JSC` (`oven-bun-jsc`, `TargetEngine::Jsc`, `MapIntSwitch`, threshold `16`, `auto_free_min_bytes: 8192`).
- **`emit_json_response(&JsonResponseSpec)`**: Lowers to Bun's native Zig `Response.json(payload[, { status, headers }])`, preserving caller-supplied `Content-Type` headers, `Headers` / tuple / object bags, comma-expression payload parenthesization, and Fetch-spec `TypeError` on non-serializable payloads (`undefined`, circular objects).
- **`emit_string_dispatch(&StringDispatchTable, table_var)`**:
  - `0` arms: emits default body directly.
  - `1` arm: direct `if (scrutinee === key)` branch.
  - `2..threshold` (`< 16`): JSC native `switch (scrutinee)` (`op_switch_string` jump table, single scrutinee evaluation, zero table allocation).
  - `>= threshold` (`>= 16`): JSC `Map` + dense `0..N-1` integer `switch` (`op_switch_imm`), immune to prototype keys (`__proto__`, `constructor`, `toString`).
  - Deduplicates duplicate keys preserving first-match semantics across all tiers.

### Bun / JSC Native Extensions on `BunTarget`
- **`emit_hoisted_string_dispatch`**: Splits module-scope `const tbl = new Map([...]);` from the hot-path `switch (tbl.get(scrutinee))` so adapters avoid per-call `Map` allocation.
- **`emit_serve(&BunServeSpec)`**: Lowers static `Response` routes, parameterized routes (`/users/:id`), and per-HTTP-method maps (`{ GET, POST }`) to Bun's native Zig `Bun.serve({ routes, fetch })` router.
- **`emit_hash(BunHashAlgorithm, input_js, seed_js)`**: Native `Bun.hash.{wyhash,rapidhash,crc32,adler32,xxHash32,xxHash64,xxHash3}` for non-cryptographic digests.
- **`emit_escape_html(input_js)`**: SIMD `Bun.escapeHTML` (exact 5-character `& < > " '` parity).
- **`emit_utf8_byte_length(input_js)`**: Zero-allocation `Buffer.byteLength` (100% parity with `TextEncoder.encode(s).byteLength` including CJK, emoji, and lone surrogates).
- **`emit_utf8_encode(input_js, encoder_var)`**: Uses hoisted `<te>.encode(s)` when strict `Uint8Array` identity is required, or `Buffer.from(s, "utf8")` for bulk encoding.
- **`emit_url_can_parse(url_js, base_js)`**: Native `URL.canParse` without exception allocation.
- **`emit_array_buffer_reclaim(buf_js, known_bytes)`**: Guard-free ES2024 `buf.transfer(0)` above `auto_free_min_bytes`.
- **`emit_array_collect(&ArrayCollectSpec)`**: JSC FTL `new Array(len)` + indexed writes.
- **`emit_array_hole_check(&ArrayHoleCheckSpec)`**: JSC `(index in array)` sparse-array check (sound on plain arrays without numeric prototype properties).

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
