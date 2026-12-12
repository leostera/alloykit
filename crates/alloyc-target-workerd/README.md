# `alloyc-target-workerd`

Cloudflare Workers (`cloudflare-workerd-v8`) target profile, V8 <-> C++ JSG/KJ boundary-eliminating lowering primitives, platform intrinsics, and static isolate constraint verifier for `alloyc`.

## Modules
- **`config`:** `WorkerdConfig`, `WorkerdCompatibilityDate`, `WorkerdIsolateLimits` (128 MiB heap, 10 ms Free / 30 s Paid CPU, 50 / 1,000 subrequests, 3 / 10 MiB script limit, 4 KiB `auto_free_min_bytes`, 100 B V8 Maglev inline budget), `JsonUndefinedPolicy`, `WorkerdStreamMode`, and `thiserror`-typed `WorkerdConfigError`.
- **`jsg` (V8 <-> C++ JSG/KJ Boundary Lowerings):**
  - `emit_hoisted_headers` / `emit_hoisted_json_response` — module-scope `new Headers(...)` + `ResponseInit` hitting JSG C++ `Headers::clone()` (2.43x–3.11x faster than fresh object-literal headers).
  - `emit_redirect_response` — native `Response.redirect(url, status)` for proven absolute URLs (1.67x faster).
  - `emit_fast_query_get` — zero-alloc V8 single-key query lookup avoiding `new URL` / `URLSearchParams` JSG crossings (5.83x–6.89x faster).
  - `emit_hoisted_text_encoder` / `emit_hoisted_text_decoder` / `emit_encode_into` — module-scope codecs avoiding per-request ICU handle allocation (1.56x–5.65x faster).
  - `emit_zero_copy_subarray` — zero-copy `Uint8Array.prototype.subarray` replacing `.slice()` memcpy (26.3x faster).
  - `emit_monomorphic_clone` — monomorphic object-literal clone replacing `structuredClone` ValueSerializer crossing (66.8x faster).
  - `emit_abort_signal_timeout` — native JSG `AbortSignal.timeout(ms)` replacing `AbortController` + `setTimeout` (1.35x faster).
- **`platform` (Cloudflare Workers Intrinsics & Binding Patterns):**
  - `emit_streaming_digest` (`crypto.DigestStream` for O(1)-memory hashing of large `ReadableStream`s).
  - `emit_html_rewriter` (native `lol-html` streaming `HTMLRewriter`).
  - `emit_edge_cache_read_through` (`caches.default` + non-blocking `ctx.waitUntil`), `emit_wait_until`, `emit_pass_through_on_exception`.
  - `emit_kv_get` (typed KV reads), `emit_d1_batch` (`db.batch([...])`), `emit_r2_stream_response` (`obj.writeHttpMetadata`), `emit_durable_object_stub`.
- **`constraints`:** `validate_workerd_bundle` statically rejects `eval()`, `new Function()`, dynamic `AsyncFunction`/`.constructor.constructor`, runtime `WebAssembly.compile`/`new WebAssembly.Module`, top-level global-scope I/O (`fetch`/`setTimeout`/`setInterval`), and oversized bundles, while emitting non-fatal JSG boundary advisories (`UnhoistedTextCodec`, `JsgUrlHotPath`, `StructuredCloneBoundary`).

## Boundaries (Enforced by `semguard`)
- Depends only on `alloyc-air`, `alloyc-codegen-js`, and `thiserror`.
- Zero framework-specific code (no Hono/Zod/tRPC/XState/Drizzle/Effect).
