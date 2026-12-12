# `alloyc-target-workerd`

Cloudflare Workers (`cloudflare-workerd-v8`) target profile, JS lowering hooks, and runtime constraint verifier for `alloyc`.

## Lowering Primitives (`TargetCodegen`)
- **Native JSON responses:** `Response.json(...)` C++ JSG fast-paths (status, headers, plus optional strict Fetch `undefined` `TypeError` guard and pre-serialized static JSON literals).
- **V8 Null-Prototype Smi Dispatch:** Hoisted `Object.assign(Object.create(null), ...)` + dense integer `switch` jump tables above threshold (`>= 8` arms), with `["__proto__"]` key safety; inline `if/else if` below threshold to fit V8 Maglev's 100-byte inline bytecode budget.
- **Isolate Memory Reclamation:** Deterministic `ArrayBuffer.prototype.transfer(0)` lowering (`auto_free_min_bytes: 4096`, omitting `typeof` feature check) and pre-`await` dead-binding drops (`x = undefined;`) protecting Workers' 128 MiB isolate heap.
- **Native Web / JSG Fast-Paths:** `URL.canParse`, zero-allocation URL pathname slicing, BoringSSL `crypto.subtle.digest` / `crypto.randomUUID`, and zero-copy JSG `FixedLengthStream` / `IdentityTransformStream`.
- **Runtime Constraint Verification:** `validate_workerd_bundle` statically rejects `eval()`, `new Function()`, dynamic `AsyncFunction` / `.constructor.constructor`, runtime `WebAssembly.compile` / `new WebAssembly.Module`, and oversized bundles.

## Boundaries (Enforced by `semguard`)
- Depends only on `alloyc-air` and `alloyc-codegen-js`.
- Zero framework-specific code (no Hono/Zod/tRPC/XState/Drizzle/Effect).
