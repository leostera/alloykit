# `alloyc-adapter-vue`

Post-bundle **Vue 3** AOT compiler adapter (`VueAdapter`) for `alloyc`.

## Responsibilities
- **Detection & Provenance (`src/analyze.rs`):** Identifies `vue`, `@vue/runtime-core`, `@vue/runtime-dom`, `@vue/shared`, and `@vue/server-renderer` bindings across both unbundled ESM and bundled/minified Vite, Rollup, and esbuild output using SourceMap V3 provenance and structural AST fingerprinting (`createElementVNode`, `createVNode`, `createElementBlock`, `openBlock`, `createStaticVNode`, `createTextVNode`, `createCommentVNode`, `toDisplayString`, `normalizeClass`, `normalizeStyle`, `ssrRenderAttrs`, `ssrInterpolate`, `ssrRenderClass`, `ssrRenderStyle`, `ssrRenderAttr`, `renderToString`, `createSSRApp`).
- **Static VNode Hoisting & `createStaticVNode` Fusion (`src/analyze.rs`, `src/codegen.rs`):** Hoists pure static `createElementVNode` / `createVNode` subtrees out of render functions to module scope (respecting `openBlock`/`createElementBlock` boundaries and per-instance root ownership) and fuses multi-node HTML-safe static subtrees and contiguous static sibling runs into hoisted `createStaticVNode(staticHtml, rootCount)` calls for Vue 3's fast `innerHTML` mount path.
- **`normalizeClass` & `normalizeStyle` Partial Evaluation (`src/ir.rs`, `src/codegen.rs`):** Compiles static and semi-static `normalizeClass(...)` and `normalizeStyle(...)` calls at compile time into direct string/object literals or minimal ternary concatenations with exact `@vue/shared` parity.
- **Vue SSR AOT Compilation (`src/ir.rs`, `src/analyze.rs`, `src/codegen.rs`):** Pre-renders static and semi-static `ssrRenderAttrs`, `ssrInterpolate`, `ssrRenderClass`, `ssrRenderStyle`, and `ssrRenderAttr` calls with exact Vue HTML escaping parity, folds adjacent string `_push(...)` buffer writes into single concatenations, and compiles pure static `renderToString` components directly into `Promise.resolve("<html>")` emitters — declaring `@vue/server-renderer` (and dead `vue`/`@vue/shared` imports) erasable when all sites compile.
- **Sound Fallbacks (`src/lib.rs`):** Strictly bails out with `Diagnostic::fallback(...)` on dynamic directives (`withDirectives` / `resolveDirective`), slots, `v-model`, built-in structural components (`Teleport`, `Suspense`, `KeepAlive`, `Transition`), shadowed bindings (tracked via `alloyc_mir::ScopeStack`), dynamic props spreads, and dynamic patch-flag nodes.

## Boundaries (Enforced by `semguard`)
- All Vue 3 IR, Oxc AST analysis, and JS codegen live strictly inside `crates/alloyc-adapter-vue/`.
- Must not depend on `alloyc-opt` in `[dependencies]`, `rquickjs`, or sibling adapters (`alloyc-adapter-*`).
