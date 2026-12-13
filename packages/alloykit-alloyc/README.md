# `@alloykit/alloyc`

Standalone native Rust post-bundle optimizing compiler CLI (`alloyc`) and in-process N-API addon (`alloyc.node`) for AlloyKit.

Takes an **already-bundled** JavaScript artifact or multi-chunk `dist/` directory (Vite, Rolldown, esbuild, Bun, Rollup, Webpack, or Wrangler — unminified or minified, with optional `.js.map`) and runs AlloyKit's full optimization chain with **zero `node_modules` required**:

1. **Provenance, Cross-Chunk ESM & Structural Fingerprinting** — Source Map V3 provenance + 3-pass cross-chunk ESM resolution + zero-provenance AST fingerprinting locates bundled framework bindings across 12 adapters (Hono, Zod/Valibot/ArkType/Yup, Effect, Drizzle, XState, tRPC, React, Vue, Svelte, Solid, Angular, Next.js).
2. **In-Bundle AOT Framework Compilation** — Pure-Rust static extractors (`StaticZodEnv`, `StaticValibotEnv`) + bounded QuickJS fallback compile schemas, routers, statecharts, SQL queries, effects, and JSX/SSR trees into straight-line, zero-`eval` JS.
3. **Reachability-Based Dead Library Erasure** — Deletes unreachable bundled library runtimes once all usages compile cleanly with zero surviving escapes.
4. **14-Stage 9-Compiler Whole-Program Optimizer & 4-Engine TTI** — Runs `fuel_eval`, `inline`, `sroa`, `trmc`, `buffer_reclaim`, `licm`, `deforest`, `dispatch`, `sccp`, `egraph`, `contify`, `uncurry`, `cse`, `specialize`, `devirt`, `fn_merge`, and `const_fold` calibrated for `cloudflare-workerd-v8`, `nodejs-node-v8`, `oven-bun-jsc`, and `apple-safari-jsc`.
5. **Final Minify + Chained ECMA-426 Source Map V3** — Preserves original `sources` and lossless `sourcesContent`.

## CLI Usage

```sh
alloyc worker.js -o worker.opt.js
alloyc worker.js --sourcemap worker.js.map --target cloudflare-workerd-v8 --optimize balanced -o worker.opt.js --explain
alloyc dist/ --target cloudflare-workerd-v8 --diagnostics json
alloyc worker.js --no-minify --optimize size
```

## Programmatic Usage

```ts
import { compileBundle } from "@alloykit/alloyc";

const result = await compileBundle(bundledJs, {
  filePath: "worker.js",
  sourceMap: bundledJsMap,
  target: "cloudflare-workerd-v8",
  optimize: "balanced", // "size" | "balanced" | "speed"
  minify: true,
});
```
