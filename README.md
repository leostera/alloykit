# AlloyKit

Keep the library. Delete the runtime.

AlloyKit is a bundle-time optimizing compiler for TypeScript libraries, starting with Effect v4. You keep writing normal Effect code — generators, typed errors, layers, schemas, and `ManagedRuntime` — and AlloyKit compiles the fiber-free parts into plain, straight-line JavaScript during your production build.

Nothing changes in your application code. Anything that needs Effect's fiber runtime (forking, queues, streams, schedules, test clocks) falls back to native Effect automatically.

## Setup

Add the plugin to your bundler config. AlloyKit only runs on production builds by default, so dev and tests keep full Effect diagnostics.

```ts
// vite.config.ts
import { defineConfig } from "vite";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [alloykit()],
});
```

Plugins are also available for esbuild (`@alloykit/esbuild`) and Bun (`@alloykit/bun`).

## What it does to a Worker

On a Cloudflare Worker written with Effect 4.2.1 (`Context.Service`, diamond `Layer`, `ManagedRuntime`, `Effect.gen`, `Schema.decodeUnknownEffect`, `Data.TaggedError`, and `Effect.catchTags`), adding the plugin with zero code changes produces:

| Metric on `workerd` (V8) | Native `effect@4.2.1` | With AlloyKit |
|---|---:|---:|
| Minified bundle | 367.4 KB | 7.18 KB (51× smaller) |
| Gzipped bundle | 122.2 KB | 1.73 KB (71× smaller) |
| Cold V8 heap | 1,985 KB | 22.7 KB (87× smaller) |
| Isolate cold startup | 28.52 ms | 0.65 ms (44× faster) |
| `ManagedRuntime` valid request | 3,652 ns | 46.2 ns (79× faster) |
| `Effect.provide` valid request | 11,077 ns | 106.6 ns (104× faster) |
| Typed error (`NotFound`) | 16,148 ns | 135.6 ns (119× faster) |
| Schema validation rejection | 14,465 ns | 106.8 ns (135× faster) |
| Async request (`Promise`) | 11,342 ns | 530.9 ns (21× faster) |

Compiled output uses zero `eval` or `new Function`, so it runs cleanly under strict Cloudflare Workers CSP.

## What compiles today

AlloyKit compiles Effect v4 code in two tiers, falling back to native Effect whenever a subtree needs the fiber runtime:

- Full runtime erasure for fiber-free handlers: `Effect.gen`, `Effect.fn` / `fnUntraced`, `pipe`, core combinators (`map`, `flatMap`, `andThen`, `tap`, `catch*`, `match*`, `orElse*`, `ensuring`, `all`, `forEach`, `filter`, `partition`, `acquireUseRelease`), diamond-memoized `Layer` graphs, `ManagedRuntime.make`, `Match.value`, and inlined Effect Schema v4 validation.
- Generator erasure for library code: standalone `Effect.gen` and `Effect.fnUntraced` functions that yield external effects, services, or async I/O are rewritten into `Effect.suspend` / `flatMap` / `map`, removing `function*` generator and iterator overhead while staying compatible with native Effect.
- Automatic fallback for fiber features: `Fiber`, `Clock` / `TestClock`, `Schedule`, `Stream`, `Queue`, `Deferred`, `Ref`, `STM`, `Tracer`, and `Logger` run on native Effect untouched.

## Safety

Every optimization is checked against a mechanized Lean 4 soundness proof (`formal/AlloyKit/EffectLowering.lean`), Spock model checks (`specs/`), randomized differential fuzzing, 1,268 upstream Effect 4.2.1 tests, and 2,743 tests across unmodified open-source Effect v4 libraries (`effect-machine`, `effetch`, and `effect-local`) with zero regressions.

## Read more

- Technical paper: [`paper/capability-guided-effect-lowering.pdf`](paper/capability-guided-effect-lowering.pdf)
- Contributing, tests, benchmarks, and formal proofs: [`CONTRIBUTING.md`](CONTRIBUTING.md)
- Citation metadata: [`CITATION.cff`](CITATION.cff)
