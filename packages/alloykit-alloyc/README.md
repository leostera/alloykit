# `@alloykit/alloyc`

Standalone post-bundle optimizing compiler CLI (`alloyc`) and programmatic API for AlloyKit.

Takes an **already-bundled** JavaScript artifact (esbuild, Rollup/Vite, Rolldown, Bun, Webpack, or `wrangler` — unminified or minified, with optional `.js.map`) and runs AlloyKit's full optimization chain with **zero `node_modules` required**:

1. **Provenance & Fingerprinting** — Source Map V3 provenance index (when `.js.map` is present) + structural AST fingerprinting fallback (when no `.js.map` is present) locates bundled framework bindings (`Hono`, `Zod`, `Valibot`, `ArkType`, `Yup`, `tRPC`, `XState`).
2. **In-Bundle AOT Framework Compilation** — Slices schemas directly out of the bundle itself, compiles routers/validators/statecharts into straight-line zero-eval JS using `@alloykit/{schema,hono,trpc,xstate}`.
3. **Reachability-Based Dead Library Erasure + Tree-Shaking** — Deletes unreachable bundled library runtimes (even side-effectful initializers left behind after bundling stripped `package.json` `"sideEffects": false`).
4. **Whole-Program `@alloykit/ts` Optimization** — Runs cross-file constant folding, dead-branch elimination, array pipeline deforestation, inlining, tail-call elimination, and `ts:autoFreeBuffer` over the remaining bundle.
5. **Final Minify + Column-Exact Source Map V3 Chaining** — Preserves original `sources` and lossless `sourcesContent`.

## CLI Usage

```sh
alloyc worker.js -o worker.opt.js
alloyc worker.js --sourcemap worker.js.map --target cloudflare-workerd-v8 -o worker.opt.js --stats
alloyc worker.js --no-minify --optimize size
```

## Programmatic Usage

```ts
import { compileBundle } from "@alloykit/alloyc";

const result = await compileBundle(bundledJs, {
  filePath: "worker.js",
  sourceMap: bundledJsMap,
  minify: true,
});
```
