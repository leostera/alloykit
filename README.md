# AlloyKit

Keep the library. Delete the runtime.

AlloyKit is a native Rust post-bundle optimizing compiler (`alloyc`, 23 Cargo crates built on `oxc`) for TypeScript and its ecosystem. You keep writing normal TypeScript and standard libraries — Hono, Zod, Valibot, ArkType, Yup, Effect, Drizzle, XState, tRPC, React, Vue, Svelte, Solid, Angular, and Next.js — and `alloyc` compiles the static parts into plain, monomorphic JavaScript in a single whole-program pass at the end of your production build.

Nothing changes in your application code. Plain TypeScript is optimized by default with 4-engine TTI calibration (`workerd`, `v8`, `jsc`, `bun`), 12 isolated framework adapters compose in one pass, and anything dynamic falls back cleanly to the native library with structured diagnostics. All output emits zero `eval` or `new Function`, so it runs under strict Cloudflare Workers CSP.

Try it live at [alloykit.leostera.dev](https://alloykit.leostera.dev).

## Setup

Install the plugin for your bundler (or use `@alloykit/alloyc` directly):

```bash
npm install -D @alloykit/vite
# or: @alloykit/esbuild, @alloykit/bun, @alloykit/rolldown, @alloykit/wrangler, @alloykit/alloyc
```

Add one line to your config. AlloyKit runs on production builds by default, so dev and tests keep full native diagnostics:

```ts
// vite.config.ts
import { defineConfig } from "vite";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [alloykit()],
});
```

Or invoke the standalone native CLI directly on any bundled JS file or multi-chunk `dist/` directory:

```bash
npx alloyc dist/worker.js -o dist/worker.opt.js --target cloudflare-workerd-v8 --optimize balanced --explain
npx alloyc dist/ --target cloudflare-workerd-v8 --diagnostics pretty
```

Options include `--target` (`cloudflare-workerd-v8`, `nodejs-node-v8`, `oven-bun-jsc`, `apple-safari-jsc`, `google-chromium-v8`, etc.) and `--optimize` (`size` | `balanced` | `speed`).

## Packages

AlloyKit publishes 7 npm packages backed by a single multi-arch native Rust binary + in-process N-API addon:

| Package | Role |
|---|---|
| `@alloykit/alloyc` | Standalone native Rust CLI (`alloyc`) and in-process N-API addon (`compileBundleSync`) |
| `@alloykit/vite` | Drop-in Vite plugin (`@cloudflare/vite-plugin` compatible) with chained Source Map V3 |
| `@alloykit/esbuild` | Drop-in esbuild post-bundle plugin with chained Source Map V3 |
| `@alloykit/bun` | Drop-in `Bun.build` plugin powered by in-process N-API `alloyc` |
| `@alloykit/rolldown` | Drop-in Rolldown plugin with cross-chunk ESM provenance |
| `@alloykit/wrangler` | Cloudflare Wrangler custom-build wrapper targeting `cloudflare-workerd-v8` |
| `@alloykit/comptime` | Zero-dependency Zig-style `comptime(() => expr)` compile-time evaluation marker |

## What it optimizes

All 12 framework adapters are strictly isolated inside `crates/alloyc-adapter-*` and feed a 14-stage, 100% framework-agnostic optimizer (`alloyc-opt`):

- **Plain TypeScript & 9-compiler generic passes (always on)** — `comptime(() => expr)` fuel evaluation, sparse-safe array/`.flatMap()`/`.join()`/`Object.entries` deforestation, bounded E-graph + `Eclear` pruning, Region-SSA SCCP & `bs_match` string lowering, LLVM EarlyCSE, SROA scalarization, OCaml 5 TRMC, Perceus/Grain `ArrayBuffer` reclamation + pre-await NLL drops, MoonBit contification, PureScript uncurrying, Gleam/V8 `MapIntSwitch` vs. JSC native `switch`, Elixir `Protocol.Consolidate` devirtualization, Zig partial specialization, parameterized `fn_merge` outlining, LICM hoisting, and `oxc_minifier` + ECMA-426 Source Map V3 chaining.
- **Hono v4/v5** — method-partitioned O(1) static dispatch, coalesced middleware chains, hoisted static `__ak_hs` arrays, `Context` scalarization, `hono/factory` & `hono-openapi` metadata elision, and exact `routePath` / `onError` / `notFound` parity.
- **Schemas (Zod v3/v4, Valibot v1.6+, ArkType v2/v3, Yup v1, Standard Schema v1)** — zero-`eval` AOT validators with pure-Rust `StaticZodEnv` & `StaticValibotEnv` extraction (including Zod v4.5+ `compile(schema, opts)` wrapper detection + transitive escape pruning, minified Valibot structural fingerprinting, custom messages & multi-field issue collection, `Infinity`/`-Infinity` literals, and bounded QuickJS fallback).
- **Effect v3/v4** — capability-guided two-tier lowering for fiber-free `Effect.gen`/`fn`/`pipe`, diamond-memoized `Layer` DAGs, `ManagedRuntime`, lexical `Effect.scoped`, and fused Effect Schema v4.
- **Drizzle ORM** — static SQLite, Cloudflare D1, `bun:sqlite`, and Postgres queries lowered to constant parameterized SQL, cached statements, and monomorphic row hydration.
- **XState v5** — flat and hierarchical statecharts compiled to flat integer `switch` FSMs with SCXML LCA exit/entry order and FIFO re-entrant queuing.
- **tRPC v11** — static, nested, and merged routers flattened into O(1) `switch` dispatch for `fetchRequestHandler` and `createCallerFactory`, including `?batch=1` and middleware chains.
- **Frontend & SSR (React 18/19, Vue 3, Svelte 5, SolidJS, Angular, Next.js)** — cross-chunk ESM provenance, static VNode & props hoisting, monomorphic JSX lowering, zero-VDOM SSR string-concatenation fusion (`renderToString` / `renderToStaticMarkup`), and template deduplication.

## Benchmarks

All numbers below are loaded from committed reproducible JSONs in [`bench/results/`](bench/results/) with 100% functional parity verified prior to timing and zero `eval` / `new Function`.

### Cloudflare `workerd` (V8) framework & runtime suites

| Target | Bundle (gzip) | Hot-path speedup | Isolate OS RSS | Cold boot |
|---|---:|---:|---:|---:|
| Hono v5 + Zod v4 E2E (`target-workerd.json`) | 93.7% smaller (1.99 KB) | 1.19×–1.38× HTTP | 62.2% smaller V8 heap | — |
| Hono v5 + Effect v4 + Schema | 59.0× smaller (2.20 KB) | 1.2×–1.5× HTTP | 465.1× smaller (14 KB) | 7.0× faster |
| Effect v4 Worker | 55.1× smaller (2.27 KB) | 40.2×–204.3× | 87.0× smaller (66 KB) | 82.3× faster |
| Zod v4 / Valibot v1 / ArkType / Yup | 46.3%–98.7% smaller | 10.2×–75.7× | 42×–804× smaller | up to 16.8× |
| React 19 SSR (`renderToString` / `Markup`) | 96.5% smaller (2.41 KB) | 5.6×–101× | 67.5× smaller (42 KB) | 40.5× faster |
| Drizzle ORM (SQLite / D1) | 23.0× smaller (0.82 KB) | 21.4×–322.6× | 197.4× smaller (5 KB) | 3.5× faster |
| XState v5 statecharts | 8.0× smaller (2.07 KB) | 74.1×–373.4× | 42.8× smaller (19 KB) | 4.0× faster |
| tRPC v11 router | 4.6× smaller (3.48 KB) | 1.6×–10.7× | 8.9× smaller (65 KB) | 18.2× faster |

### Multi-engine generic optimizer (zero framework adapters)

Measured across 3 engines with 4-engine TTI calibration ([`bench/results/generic-multi-runtime.json`](bench/results/generic-multi-runtime.json) and [`bench/results/ts-workerd.json`](bench/results/ts-workerd.json)):

| Engine | Target triple | Peak speedup | Highlights |
|---|---|---:|---|
| Cloudflare `workerd` (V8) | `cloudflare-workerd-v8` | **25.8×** (generic) / **38.9×** (plain TS) | `.flatMap()` fusion (25.8×), `new Array(n)` prealloc (9.2×), `Object.entries` `KeysIndexed` (5.5×) |
| Node.js v26 (V8) | `nodejs-node-v8` | **24.7×** | `.flatMap()` fusion (24.7×), `Object.entries` (4.6×), `if`-chain `MapIntSwitch` (2.8×) |
| Bun 1.4.5 (JSC) | `oven-bun-jsc` | **15.6×** | `Object.entries` `ForIn` (15.6×), `.flatMap()` fusion (10.7×), `bs_match` prefix scan (5.5×) |

## Safety & Verification

Every transformation is verified offline in AlloyKit's repository across four layers (user builds invoke only the prebuilt `@alloykit/alloyc` binary/N-API addon with zero Lean or SMT dependency):

- **Mechanized Lean 4 proofs** — 12 modules under `formal/AlloyKit/` (**196 proved theorems/lemmas**, 0 `sorry`, 0 `axiom`).
- **Dual-semantics Spock model checking** — 72 executable specs under `specs/` (**304 / 304 passing models** across 14 formal soundness audits).
- **Architectural invariants** — **0 errors across 154 Semguard Datalog rules** enforcing strict crate purity, zero framework leakage outside `alloyc-adapter-*`, typed errors, and zero `eval` / `new Function`.
- **Differential, fuzz & upstream suites** — 139 local differential oracle/equivalence/fuzzer tests (3,243 assertions), 170 release contract tests, **17,974 / 17,974** external upstream frontend oracle tests (11 suites across 5 frameworks), **619 / 619** upstream `hono@5.0.0` tests, and **4,133** upstream `effect@4.2.1` + open-source Effect library tests.

## Read more

- Website & benchmark explorer: [alloykit.leostera.dev](https://alloykit.leostera.dev)
- Technical report: [`paper/alloykit-technical-report.pdf`](paper/alloykit-technical-report.pdf)
- Companion papers: [`paper/`](paper/)
- Rust crate architecture: [`crates/README.md`](crates/README.md)
- Contributing, tests, benchmarks, and formal proofs: [`CONTRIBUTING.md`](CONTRIBUTING.md)
- Citation metadata: [`CITATION.cff`](CITATION.cff)
