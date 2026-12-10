# AlloyKit

**Keep the library. Delete the runtime.**

Bundle-time partial evaluation & AOT optimizing compilers for TypeScript libraries. Write idiomatic EffectTS (and upcoming Hono, Drizzle, XState, RxJS); ship zero-overhead, zero-`eval`, straight-line JS in production.

## `@alloykit/effect` — Native `effect@4.2.1` vs Compiled

Exact same Cloudflare Worker TypeScript source (`Context.Service`, diamond `Layer`, `ManagedRuntime`, `Effect.fn`, `Effect.gen`, fused `Schema.decodeUnknownEffect`, `Data.TaggedError`, `Effect.catchTags`), before → after adding `alloykitEsbuild()` / `alloykit()` (zero code changes, zero `eval`/`new Function`, `effect` 100% tree-shaken):

| Metric (`bench/results/multi-runtime.json`) | `workerd` (V8) | Node v26 (V8) | Bun 1.4.5 (JSC) |
|---|---:|---:|---:|
| **Minified bundle** | 367.4 → **7.18 KB** (**51.2×**) | 367.4 → **7.18 KB** | 367.4 → **7.18 KB** |
| **Gzipped bundle** | 122.2 → **1.73 KB** (**70.7×**) | 122.2 → **1.73 KB** | 122.2 → **1.73 KB** |
| **Cold heap Δ** | 1,985 → **22.7 KB** (**87.4×**) | 2,636 → **28.1 KB** (**93.8×**) | 2,549 → **48.0 KB** (**53.1×**) |
| **OS RSS Δ / isolate** | 5,746 → **69.0 KB** (**83.3×**) | 11,873 → **~1 KB** | 8,208 → **~1 KB** |
| **Cold startup Δ** | 28.52 → **0.65 ms** (**43.9×**) | 20.64 → **0.17 ms** (**121.4×**) | 25.74 → **0.38 ms** (**67.7×**) |
| **`ManagedRuntime` valid** | 3,652 → **46.2 ns** (**79.0×**) | 6,604 → **253 ns** (**26.1×**) | 7,044 → **231 ns** (**30.5×**) |
| **`Effect.provide` valid** | 11,077 → **106.6 ns** (**103.9×**) | 25,871 → **523 ns** (**49.4×**) | 25,004 → **641 ns** (**39.0×**) |
| **Typed error (`NotFound`)** | 16,148 → **135.6 ns** (**119.1×**) | 32,960 → **431 ns** (**76.4×**) | 23,484 → **976 ns** (**24.1×**) |
| **Schema reject** | 14,465 → **106.8 ns** (**135.4×**) | 17,290 → **139 ns** (**124.8×**) | 21,419 → **612 ns** (**35.0×**) |
| **Async `Promise`** | 11,342 → **530.9 ns** (**21.4×**) | 13,135 → **567 ns** (**23.2×**) | 19,823 → **1,520 ns** (**13.0×**) |

## Verification & Research Artifacts

- **Lean 4 mechanized proof (`formal/AlloyKit/EffectLowering.lean`):** Zero-`sorry` observational bisimulation theorem (`lowering_sound`) over `(Outcome, Trace)`, capability soundness (`canFail_sound`), and `Fail`/`Die` channel separation.
- **Spock model checks (`specs/*.spock`):** 7/7 models passing (channel unwinding, diamond Layer memoization, TS `ExpressionWithTypeArguments` pruning safety).
- **Differential, upstream & third-party library oracles:**
  - 1,393 local `∀ args` property/fuzz/oracle assertions
  - **1,268/1,268 upstream `Effect-TS/effect@4.2.1` Vitest tests** across 30 suites incl. `httpapi`, `sql`, `cli`, `rpc`, `ai`, `workflow` (0 regressions)
  - **2,743/2,743 tests across 3 real third-party Effect v4 libraries** pinned as shallow git submodules under `tests/external/` (0 regressions):
    - [`typeonce-dev/effect-machine`](https://github.com/typeonce-dev/effect-machine) (369 TS files, 1,955/1,955 passing — **45.1% `src/` AOT**)
    - [`monarcode/effetch`](https://github.com/monarcode/effetch) (166 TS files, 733/733 passing — **58.3% `src/` AOT**)
    - [`lucas-barake/effect-local`](https://github.com/lucas-barake/effect-local) (`packages/local`, 55/55 passing — **65.0% AOT**)
- **Architectural invariants (`.semguard/rules/`):** Enforces zero-dependency `runtime.ts` and pure bundler-agnostic IR/codegen.
- **Whitepapers (`docs/papers/`):** LaTeX paper `001-capability-guided-effect-lowering/main.tex` (`bun run paper:001`).

## 1-Line Setup

```ts
// vite.config.ts
import { defineConfig } from "vite";
import { alloykit } from "@alloykit/vite"; // also @alloykit/esbuild, @alloykit/bun

export default defineConfig({
  plugins: [alloykit()],
});
```

## Development

```bash
bun install
bun run build          # tsc -b across all @alloykit/* packages
bun run check          # strict TypeScript typecheck
bun run test           # differential oracle, ∀ args equivalence, AST fuzzer
bun run test:upstream  # Effect@4.2.1 upstream Vitest oracle (baseline vs fused)
bun run setup:external # init shallow git submodules + install deps in tests/external/*
bun run test:external  # run all third-party Effect v4 library test suites (baseline vs AlloyKit)
bun run specs          # Spock formal model checks
bun run formal         # Lean 4 mechanized proof (lake build)
bun run lint           # semguard architectural Datalog rules
bun run bench:multi    # Bun (JSC) + Node (V8) + native workerd (V8) benchmark
bun run paper:001      # compile LaTeX whitepaper via tectonic
```
