# `alloyc-adapter-nextjs`

Post-bundle **Next.js App Router / Edge Middleware / Server** AOT compiler adapter (`NextjsAdapter`) for `alloyc`.

## Responsibilities
- **Detection & Provenance (`src/analyze.rs`):** Detects `next/server` (`NextResponse`, `NextRequest`), `next/headers` (`headers`, `cookies`), `next/navigation` (`redirect`, `notFound`), `next/cache`, and Next.js App Router Route Handler / Edge Middleware exports across both unbundled ESM and bundled/minified Webpack, Turbopack, esbuild, and OpenNext outputs using SourceMap V3 provenance and structural AST fingerprinting.
- **`NextResponse` Lowering (`src/codegen.rs`):**
  - Lowers `NextResponse.json(body, init?)` into target-specialized native `Response` construction: pre-serializes static JSON payloads at compile time via `alloyc_mir::try_eval_static_json` (zero runtime `JSON.stringify`), hoists constant `Headers` / `ResponseInit` objects (`new Headers(...)` on `workerd`/`bun` for native `Headers::clone()`), and uses `Response.json(...)` on JSC fast-JSON targets.
  - Lowers `NextResponse.redirect(url, statusOrInit?)`, `NextResponse.next(init?)`, and `NextResponse.rewrite(dest, init?)` into zero-wrapper native `Response` construction with exact Next.js header semantics (`location`, `x-middleware-next`, `x-middleware-rewrite`, `x-middleware-override-headers`, `x-middleware-request-*`).
  - Folds consecutive static `res.headers.set(k, v)` middleware chains directly into the hoisted `ResponseInit`.
- **`NextRequest` Scalarization & Path Dispatch:**
  - Scalarizes `req.nextUrl.pathname`, `req.nextUrl.searchParams.get/has(...)`, `req.nextUrl.search`, and `req.nextUrl.href` into zero-allocation URL scanning helpers without allocating `NextURL` or `URLSearchParams`.
  - Compiles Next.js Edge Middleware `config.matcher` static patterns into zero-RegExp predicates and lowers dense static `pathname` branching chains into target-tuned O(1) lookup tables via `alloyc-codegen-js`.
- **Static Metadata & Dead-Library Erasure:**
  - Folds pure static `export const metadata`, `export const viewport`, and zero-argument pure `generateMetadata()` into canonical static object literals.
  - Declares `next/server` dead-library erasure markers on `AdapterResult` when 100% of `next/server` sites in the bundle compile cleanly.
- **Soundness Bailouts:** Emits structured `Diagnostic::fallback(...)` and preserves original runtime code whenever `NextResponse.cookies`, `NextRequest.geo`/`ip`/`cookies`, `basePath`/`i18n` locale rewriting, `waitUntil`, `nextConfig`, `NextURL.clone()`, dynamic/escaping responses, or shadowed/mutable bindings are encountered.

## Boundaries (Enforced by `semguard`)
- All Next.js IR, Oxc AST analysis, and JS lowering live strictly inside this crate.
- Must not depend on `alloyc-opt` (in `[dependencies]`), `rquickjs`, or sibling adapters (`alloyc-adapter-hono`, `alloyc-adapter-trpc`, etc.).
