# AlloyKit

**Make your bundles up to 154× smaller, 209× faster, 335× less memory hungry, and 82× faster to boot — for free.**

AlloyKit is an optimizing TypeScript compiler that works on your bundled code at the end of your production build. Keep writing normal TypeScript with the libraries you already love — Hono, Zod, Valibot, ArkType, Yup, Effect, Drizzle, XState, tRPC, React, Next.js, Vue, Svelte, Solid, and Angular — and AlloyKit compiles away the runtime overhead with **zero code changes**.

Nothing changes in dev or test. Anything dynamic falls back cleanly to the native library, every bundle keeps exact Source Maps V3 back to your original `.ts` lines, and all emitted code is strict CSP-safe (zero `eval` or `new Function`).

- **Website:** [alloykit.leostera.dev](https://alloykit.leostera.dev)
- **Benchmarks:** [alloykit.leostera.dev/benchmarks](https://alloykit.leostera.dev/benchmarks)
- **Live Playground:** [alloykit.leostera.dev/play](https://alloykit.leostera.dev/play)
- **Agent onboarding:** [alloykit.leostera.dev/llms.txt](https://alloykit.leostera.dev/llms.txt)

## Setup

Install the plugin for your bundler (or the standalone CLI):

```bash
bun add -D @alloykit/vite
# or: @alloykit/esbuild, @alloykit/bun, @alloykit/rolldown, @alloykit/wrangler, @alloykit/alloyc
```

Add one line to your bundler config. AlloyKit runs on production builds only by default, so local dev and tests keep full native stack traces and diagnostics:

```ts
// vite.config.ts
import { defineConfig } from "vite";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [alloykit()],
});
```

Or run the CLI directly on any built bundle or `dist/` directory:

```bash
npx alloyc dist/worker.js -o dist/worker.opt.js --target cloudflare-workerd-v8 --optimize balanced --explain
npx alloyc dist/ --target cloudflare-workerd-v8 --diagnostics pretty
```

### Optimization presets & targets

- `--optimize balanced` *(default)* — best all-around bundle size, cold boot, and throughput
- `--optimize speed` — aggressive inlining and hot-loop specialization for CPU-bound APIs & SSR
- `--optimize size` — smallest raw & gzipped output for strict bundle limits
- `--target` — engine-calibrated output for `cloudflare-workerd-v8`, `nodejs-node-v8`, `oven-bun-jsc`, `google-chromium-v8`, `apple-safari-jsc`, `mozilla-firefox-spidermonkey`, `fastly-compute-spidermonkey`, `oracle-graalvm-graaljs`, and `generic-es-any`

## How it works

1. **Your bundle arrives** — Vite, esbuild, Bun, Rolldown, or Wrangler finishes bundling your app into a single file or chunk graph, with framework runtimes, router tables, and schema interpreters sitting right alongside your application code.
2. **Understands your code** — AlloyKit analyzes your whole bundle across files and libraries: which routes exist, which schemas validate which payloads, which queries and statecharts are static, and which helpers can be fused or inlined.
3. **Compiles away the overhead** — Static framework abstractions lower directly into plain, zero-allocation JavaScript (`if`/`switch` dispatch, flat validators, direct SQL templates, fused loops) and the dead library runtime is erased completely.
4. **Verified against the real thing** — Anything dynamic falls back safely to the native library, Source Maps V3 chain cleanly back to your original `.ts` lines, and every optimization is checked against upstream library test suites and randomized fuzzing.
5. **Ships smaller, faster, leaner** — Deploy the exact same app to Cloudflare Workers, Node, Bun, or browsers with dramatically smaller bundles, higher throughput, lower memory footprint, and faster cold starts.

## Packages

| Package | Role |
|---|---|
| `@alloykit/vite` | Drop-in Vite plugin (`@cloudflare/vite-plugin` compatible) with chained Source Maps V3 |
| `@alloykit/esbuild` | Drop-in esbuild post-bundle plugin with chained Source Maps V3 |
| `@alloykit/bun` | Drop-in `Bun.build` plugin |
| `@alloykit/rolldown` | Drop-in Rolldown plugin with cross-chunk provenance |
| `@alloykit/wrangler` | Cloudflare Wrangler custom-build wrapper targeting `cloudflare-workerd-v8` |
| `@alloykit/alloyc` | Standalone CLI (`alloyc`) & programmatic JS API |
| `@alloykit/comptime` | Zero-dependency `comptime(() => expr)` build-time evaluation marker |

## What it optimizes

- **Your own TypeScript (always on)** — fuses chained `.filter().map().reduce()` / `.flatMap()` / `Object.entries()` pipelines into zero-allocation loops, evaluates `comptime()` constants, folds dead branches, unboxes option objects, lowers tail-recursive builders into loops, and hoists loop-invariant allocations.
- **Hono** — compiles static and parameterized routes + middleware into straight-line dispatch and strips the router runtime.
- **Schemas (Zod v3/v4, Valibot v1, ArkType, Yup, Standard Schema)** — compiles schemas into fast zero-`eval` validators and deletes the schema runtime.
- **Effect v3/v4** — lowers fiber-free `Effect.gen` / `pipe`, `Layer` DAGs, `ManagedRuntime`, `Effect.scoped`, and Effect Schema into direct JS.
- **Drizzle ORM** — compiles static SQLite / D1 / Postgres queries into constant parameterized SQL and fast row hydrators.
- **XState v5** — compiles flat and hierarchical statecharts into flat `switch` state machines.
- **tRPC v11** — flattens static and nested routers + middleware chains into O(1) procedure dispatch.
- **Frontend & SSR (React 18/19, Next.js, Vue 3, Svelte 5, SolidJS, Angular)** — static VNode/props hoisting, monomorphic JSX lowering, and direct SSR string concatenation (`renderToString` / `renderToStaticMarkup`).

## Benchmarks

Every number below is generated directly from [`bench/results/matrix.json`](bench/results/matrix.json) — the same live dataset rendered at [alloykit.leostera.dev/benchmarks](https://alloykit.leostera.dev/benchmarks) with full `p50..p99.9` latency percentiles and live memory plots. Every run verifies output parity before timing and uses the default `--optimize balanced` preset.

Reproduce locally:

```bash
bun run bench:real-apps   # Upstream GitHub apps on workerd, Node v26, Bun 1.4.5
bun run bench:stacks      # All 12 library & TS suites on workerd, Node v26, Bun 1.4.5
bun run bench:matrix      # Regenerates bench/results/matrix.json
```

### Real open-source GitHub apps (unmodified upstream clones)

| App | Bundle (gz) | `workerd` (Speed / RSS / Boot) | Node v26 (Speed / Heap / Boot) | Bun 1.4.5 (Speed / Heap / Boot) |
|---|---:|---:|---:|---:|
| [`Cloudflare Vite + React Worker`](https://github.com/cloudflare/templates/tree/9674298a12/vite-react-template) | **-91%** (7.5 → 0.68 KB) | **1.2×** · **-86%** · **8.7×** | **1.1×** · **-64%** · **54.7×** | **1.8×** · **-87%** · **5.4×** |
| [`tRPC Cloudflare Worker`](https://github.com/trpc/trpc/tree/5f78df5dc8/examples/cloudflare-workers) | **-32%** (38.5 → 26.1 KB) | **3.2×** · **-25%** · 0.40× | **2.4×** · **-33%** · **1.3×** | **7.1×** · **-31%** · **1.5×** |
| [`Hono JSX SSR Blog`](https://github.com/honojs/examples/tree/3b0b62875a/jsx-ssr) | **-39%** (14.1 → 8.6 KB) | 0.69× · **-6.9%** · 0.80× | 0.81× · **-34%** · **1.6×** | 0.86× · **-20%** · **1.6×** |

*(Honest client-side SPA baselines in headless Chromium via `bun bench/frontend-browser.ts`: [`Excalidraw`](https://github.com/excalidraw/excalidraw) -2.2% gz / -1% JS heap / 0 errs; [`shadcn-admin`](https://github.com/satnaing/shadcn-admin) +0.5% gz / 0 errs.)*

### Library & TypeScript suites (`workerd`, Node v26, Bun 1.4.5)

| Library | Bundle (gz) | `workerd` (Speed / RSS / Boot) | Node v26 (Speed / Heap / Boot) | Bun 1.4.5 (Speed / Heap / Boot) |
|---|---:|---:|---:|---:|
| **EffectTS v4** | **-99.3%** (122 → 0.89 KB) | **17.6×** · **-99.6%** · **12.8×** | **12.1×** · **-98%** · **216×** | **8.8×** · **-100.0%** · **74.5×** |
| **Hono v5 + Effect** | **-98%** (130 → 2.2 KB) | **1.3×** · **-98%** · **7.2×** | **1.3×** · **-98%** · **115×** | **2.2×** · **-99.3%** · **71.5×** |
| **Zod v4** | **-99.1%** (92 → 0.84 KB) | **4.7×** · **-98%** · **3.9×** | **3.1×** · **-98%** · **197×** | **7.8×** · **-99.9%** · **35.6×** |
| **Hono v5 + Zod v4** | **-98%** (99.7 → 1.6 KB) | 1.00× · **-98%** · **7.6×** | **1.1×** · **-98%** · **100×** | **1.4×** · **-98%** · **40.8×** |
| **Yup v1** | **-91%** (13.3 → 1.2 KB) | **46.4×** · **-83%** · **3.7×** | **36.6×** · **-87%** · **25.2×** | **54.4×** · **-99.5%** · **12.1×** |
| **XState v5** | **-89%** (12.8 → 1.4 KB) | **31.7×** · **-94%** · **2×** | **18×** · **-83%** · **12.4×** | **24.8×** · **-75%** · **4.7×** |
| **tRPC v11** | **-76%** (16 → 3.9 KB) | **3.1×** · **-77%** · **3.4×** | **2.4×** · **-93%** · **7.7×** | **7.6×** · **-90%** · **6.7×** |
| **Drizzle ORM** | **-65%** (18.8 → 6.5 KB) | **40.6×** · **-77%** · **8.5×** | **39.5×** · **-70%** · **3.3×** | **29.3×** · **-75%** · **3.8×** |
| **Valibot v1** | **-40%** (1.8 → 1.1 KB) | **5.1×** · **-13%** · **1.5×** | **3.1×** · **-34%** · **3.4×** | **2.6×** · **-73%** · **1.4×** |
| **React 19 SSR** | -1% (67.6 → 66.9 KB) | **4.3×** · **-15%** · **10×** | **4.4×** · +10.7% · 1.00× | **5.1×** · +5.8% · 0.90× |
| **ArkType v2** | -1.3% (122 → 121 KB) | **1.1×** · +8.1% · 1.00× | 1.00× · +23.1% · 1.00× | 1.00× · +1.1% · 1.00× |
| **Plain TypeScript** | — | **1.3×** | 1.00× | **1.3×** |

## Correctness

Every optimization is checked against upstream library test suites (Hono, Effect, Drizzle, XState, tRPC, React, Vue, Svelte, Solid, Angular) plus randomized differential fuzzing and machine-checked soundness proofs — so compiled bundles preserve native runtime behavior across edge cases.

## Links

- **Website:** [alloykit.leostera.dev](https://alloykit.leostera.dev)
- **Full Benchmarks:** [alloykit.leostera.dev/benchmarks](https://alloykit.leostera.dev/benchmarks)
- **Live Playground:** [alloykit.leostera.dev/play](https://alloykit.leostera.dev/play)
- **Research & Papers:** [alloykit.leostera.dev/research](https://alloykit.leostera.dev/research) ([`paper/`](paper/))
- **Changelog:** [alloykit.leostera.dev/changelog](https://alloykit.leostera.dev/changelog)
- **Contributing & internals:** [`CONTRIBUTING.md`](CONTRIBUTING.md) · [`crates/README.md`](crates/README.md) · [`CITATION.cff`](CITATION.cff)
