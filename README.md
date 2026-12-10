# AlloyKit

Keep the library. Delete the runtime.

AlloyKit is a bundle-time optimizing compiler for TypeScript. You keep writing normal TypeScript and standard libraries — Hono, Zod, Valibot, ArkType, Yup, Drizzle, XState, tRPC, and Effect — and AlloyKit compiles the static parts into plain, monomorphic JavaScript during your production build.

Nothing changes in your application code. Plain TypeScript is optimized by default, specialized adapters compose in a single pass, and anything dynamic falls back to the native library automatically. Output uses zero `eval` or `new Function`, so it runs under strict Cloudflare Workers CSP.

Try it live in the browser at [alloykit.leostera.dev](https://alloykit.leostera.dev).

## Setup

Install the plugin for your bundler:

```bash
npm install -D @alloykit/vite
# or: @alloykit/esbuild, @alloykit/bun
```

Add it to your config. AlloyKit runs on production builds by default, so dev and tests keep full native diagnostics.

```ts
// vite.config.ts
import { defineConfig } from "vite";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [alloykit()],
});
```

Every built-in adapter is enabled by default and can be toggled individually (`{ effect, schema, drizzle, xstate, trpc, hono, ts }`), or extended via `adapters: [myAdapter]`.

## What it optimizes

Adapters run in one staged pipeline and fuse cleanly across libraries:

- Plain TypeScript (`@alloykit/ts`, on by default) — `comptime(() => expr)`, array and `Object.entries` pipeline deforestation, local and cross-file immutable `const` folding, TS `enum` erasure, dead-branch elimination, membership unrolling/hoisting, static Web APIs (`JSON`, `URL`, `TextEncoder`, `RegExp`), and budgeted pure function inlining.
- Hono v4/v5 (`@alloykit/hono`) — method-partitioned first-match routing, O(1) static `switch` dispatch, `Context` scalarization, and middleware onion compilation.
- Schemas (`@alloykit/schema`) — zero-`eval` AOT validators for Zod v3/v4, Valibot v1, ArkType v2/v3, and Yup v1, including recursive `lazy` schemas, polymorphic validation helpers, and file-wide sub-validator deduplication.
- Drizzle ORM (`@alloykit/drizzle`) — static SQLite, Cloudflare D1, `bun:sqlite`, and Postgres queries lowered to constant parameterized SQL, cached statements, and monomorphic row hydration.
- XState v5 (`@alloykit/xstate`) — flat and hierarchical statecharts compiled to flat integer `switch` FSMs with SCXML LCA exit/entry order and FIFO re-entrant queuing.
- tRPC v11 (`@alloykit/trpc`) — static, nested, and merged routers flattened into O(1) `switch` dispatch for `fetchRequestHandler` and `createCallerFactory`, including `?batch=1` and middleware chains.
- Effect v4 (`@alloykit/effect`) — two-tier lowering for fiber-free `Effect.gen`/`fn`/`pipe`, diamond-memoized `Layer` DAGs, `ManagedRuntime`, lexical `Effect.scoped`, and fused Effect Schema v4, with automatic fallback for fibers and streams.

## Benchmarks on `workerd` (V8)

Measured directly on Cloudflare `workerd` across bundle size, latency, cold isolate RSS, and startup time:

| Target | Bundle (gzip) | Hot-path speedup | Isolate RSS | Cold boot |
|---|---:|---:|---:|---:|
| Plain TypeScript (`@alloykit/ts`) | zero runtime | up to 125.9× | — | — |
| Hono + Effect v4 + Schema | 61.8× smaller (2.10 KB) | up to 225.3× | 652.9× smaller | 9.0× faster |
| Effect v4 Worker | 78.0× smaller (1.57 KB) | up to 225.3× | 359.1× smaller | 31.1× faster |
| Zod v4 / Valibot / ArkType / Yup | 46%–98.7% smaller | 10.2×–75.7× | 42×–804× smaller | up to 16.8× |
| Drizzle ORM (SQLite / D1) | 23.0× smaller (0.82 KB) | 21.4×–322.6× | 197.4× smaller | 3.5× faster |
| XState v5 statecharts | 8.0× smaller (1.94 KB) | 74.1×–373.4× | 42.8× smaller | 2.8× faster |
| tRPC v11 router | 4.6× smaller (3.48 KB) | 4.3×–10.7× | 8.9× smaller | 18.2× faster |

Validated on real production Cloudflare Workers with zero regressions:

- Cloudflare Workflows (22 Vite 8 Workers, 2,850+ Norns/`workerd` tests): 2,749 `@alloykit/ts` optimizations, 7 Hono apps compiled AOT (up to 9.5% smaller).
- KeystoneDB Worker (Hono + Valibot + Durable Objects, 12/12 `workerd` tests): 2.26× faster `POST /put`, 15.5% smaller gzip, 427 ms Vite build.
- `mcpfs-server` (1.8 MB Worker, 163/163 Vitest tests): 2.85×–9.31× faster Zod v4 parsers with default `alloykit()`.

## Safety

Every transformation is checked across three layers:

- Mechanized Lean 4.36.0 proofs across 11 modules (3,695 LOC, 92 theorems with concrete non-vacuity witnesses and necessity counterexamples, 0 `sorry`, 0 `axiom`).
- 54 dual-semantics Spock specs (191 models) simulating native vs. compiled execution.
- 6,970 zero-regression checks across local differential oracles, randomized fuzzers, upstream `hono@5.0.0` (619 tests), upstream `effect@4.2.1` (1,379 tests), and unmodified open-source Effect libraries (2,754 tests).

## Read more

- Website & browser playground: [alloykit.leostera.dev](https://alloykit.leostera.dev)
- Technical report (16 pp.): [`paper/alloykit-technical-report.pdf`](paper/alloykit-technical-report.pdf)
- Companion papers: [`paper/`](paper/)
- Contributing, tests, benchmarks, and formal proofs: [`CONTRIBUTING.md`](CONTRIBUTING.md)
- Citation metadata: [`CITATION.cff`](CITATION.cff)
