# AlloyKit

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

[Run the application benchmarks](bench/README.md) to compare a production build with the same build processed by AlloyKit. The Worker runner checks behavior before timing and keeps failed comparisons in the report. The [100-project roster](bench/apps/applications.json) separates candidates from runnable workloads. The HTTP runner checks JSON Server on Node and URL Shorten Worker in workerd. The CLI runner checks Pi, OpenCode, Prettier, Marked and Terser on local inputs. The browser runner measures all JavaScript assets separately from initial page transfer and records which interactions have verified outcomes.

```sh
bun run test:bench
bun run bench:real-apps --control  # Run identical Worker bundles to estimate noise
bun run bench:real-apps            # Compare the original and compiled Worker bundles
bun run bench:http --control      # Estimate noise on the native HTTP workloads
bun run bench:http
bun run bench:browser --app shadcn-admin,drawdb
bun run bench:cli --app pi,opencode
```

Each run writes a separate report under `bench/results/runs/`. The [historical matrix](bench/results/matrix.json) used different workloads and measurement methods. Its peak speed, boot and memory ratios should not be used to predict application performance. These commands leave the historical website data unchanged.

## Correctness

Every optimization is checked against upstream library test suites (Hono, Effect, Drizzle, XState, tRPC, React, Vue, Svelte, Solid, Angular) plus randomized differential fuzzing and machine-checked soundness proofs — so compiled bundles preserve native runtime behavior across edge cases.

## Links

- **Website:** [alloykit.leostera.dev](https://alloykit.leostera.dev)
- **Full Benchmarks:** [alloykit.leostera.dev/benchmarks](https://alloykit.leostera.dev/benchmarks)
- **Live Playground:** [alloykit.leostera.dev/play](https://alloykit.leostera.dev/play)
- **Research & Papers:** [alloykit.leostera.dev/research](https://alloykit.leostera.dev/research) ([`paper/`](paper/))
- **Changelog:** [alloykit.leostera.dev/changelog](https://alloykit.leostera.dev/changelog)
- **Contributing & internals:** [`CONTRIBUTING.md`](CONTRIBUTING.md) · [`crates/README.md`](crates/README.md) · [`CITATION.cff`](CITATION.cff)
