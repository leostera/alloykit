# `alloyc-adapter-svelte`

Post-bundle **Svelte 5 Runes** (SSR + Client) AOT compiler adapter (`SvelteAdapter`).

## Responsibilities
- Detects bundled and unbundled `svelte/internal/server` and `svelte/internal/client` bindings via SourceMap V3 provenance (`BundleProvenanceIndex`) and structural Oxc AST fingerprinting (supporting unbundled ESM, CJS/esbuild wrappers, and Vite/Rollup/esbuild minified bundles with zero source maps).
- **Svelte 5 Server SSR (`svelte/internal/server`) Static Fusion & Escaping:**
  - Evaluates constant `$.escape(val, is_attr?)`, `$.attr(name, val, is_boolean?)`, `$.attr_class(val, hash?, directives?)`, `$.clsx(args...)`, and `$.stringify(prim)` at compile time with exact Svelte 5 HTML escaping rules (`&`, `<`, and `"` in attribute mode).
  - Simplifies static interpolations in template literals and string concatenations.
  - Coalesces consecutive `$$payload.out += "..."` (and Svelte 5.30+ `$$payload.out.push("...", "...")`) statements and minified comma sequences into single fused string writes while preserving hydration comment markers (`<!--[-->`, `<!--]-->`, `<!---->`).
  - Prunes unused `svelte/internal/server` ESM imports and signals `"svelte"` package erasure when all Svelte usages are eliminated.
- **Svelte 5 Client (`svelte/internal/client`) Template & Effect Optimization:**
  - Deduplicates identical hoisted `$.from_html(...)`, `$.template(...)`, `$.from_svg(...)`, and `$.from_mathml(...)` roots across bundled components into shared module-level template bindings.
  - Lowers zero-signal constant `$.template_effect(...)` blocks (`$.set_text`, `$.set_attribute`, `$.set_class`) into one-shot direct DOM writes (`node.nodeValue = ...`, `node.setAttribute(...)`, `node.className = ...`), eliminating reactive effect subscriptions.
  - Folds static `$.clsx(...)` and non-mutated, non-escaping constant `$.derived(() => constExpr)` / `$.derived_by(...)` bindings (with chained fixpoint propagation).
- **Soundness:** Never eliminates any `$.template_effect` or `$.derived` that reads a reactive signal (`$.get`), prop getter, or external mutable binding; emits structured `Diagnostic::fallback(...)` on every bailout.

## Boundaries (Enforced by `semguard`)
- All Svelte 5 IR (`src/ir.rs`), AST analysis (`src/analyze.rs`), and JS codegen (`src/codegen.rs`) live strictly inside `crates/alloyc-adapter-svelte/`.
- Must not depend on `alloyc-opt` in `[dependencies]`, `rquickjs`, or sibling `alloyc-adapter-*` crates.
