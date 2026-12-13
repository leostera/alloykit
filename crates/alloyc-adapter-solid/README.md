# `alloyc-adapter-solid`

Post-bundle **SolidJS** (`solid-js` & `solid-js/web`) AOT adapter (`SolidAdapter`).

## Responsibilities
- **Detection & Provenance:** Detects `solid-js` and `solid-js/web` bindings across unbundled ESM, CJS interop, and Vite/esbuild/Rolldown minified bundles via SourceMap V3 provenance AND zero-provenance structural Oxc AST fingerprinting (`template`, `insert`, `memo`, `effect`, `createComponent`, `untrack`, `mergeProps`, `splitProps`, `classList`, `style`, `ssr`, `ssrElement`, `ssrAttribute`, `escape`, `renderToString`, `createSignal`, `createMemo`, `createContext`, `useContext`, `ErrorBoundary`, `Suspense`).
- **Pre-normalization:** Unwraps CJS indirect calls `(0, ns.fn)(...)` and splits top-level multi-declarator `var`/`const`/`let` statements touching Solid templates or helpers so minified bundles preserve exact evaluation order and deduplication.
- **Static `createComponent` Devirtualization & Prop-Object Elimination:**
  - Devirtualizes `createComponent(Comp, staticProps)` for known pure local function components (non-escaped, no `ErrorBoundary`/`Suspense`/`Context` mutation) with static plain props (no reactive getters or spreads):
    - Proven non-tracking components lower to direct `Comp(...)` calls (and scalarize non-escaping `props` into flat positional parameters or inline single-return pure SSR components to eliminate prop-object allocation).
    - Components that may read signals preserve Solid's tracking boundary via `untrack(() => Comp(props))` when `untrack` is in scope, or bail out cleanly with a diagnostic.
  - Folds static `mergeProps({ a: 1 }, { b: 2 })` (honoring Solid's `undefined` fallthrough rule) and static `splitProps(staticObj, ["a"])` at compile time.
- **Static `template("...")` Deduplication & DOM Fast-Paths:**
  - Deduplicates identical top-level `template("<div>...</div>", ...)` declarations across bundled modules into a single shared template factory.
  - Lowers static-primitive `insert(parent, staticStrOrNum)` directly to `parent.textContent = "..."` (2-arg / `undefined` marker) and `insert(parent, staticStrOrNum, null)` (void position) to `parent.append("...")`, skipping Solid's polymorphic `insertExpression` reconciler.
  - Folds static 2-arg `classList(el, { a: true, b: false })` and static 2-arg `style(el, { color: "red" })` / `style(el, "color: red")` into direct `el.classList.add(...)` / `el.classList.remove(...)` and `el.style.cssText = ...`.
- **Solid SSR Static Fusion & Dead-Library Erasure:**
  - Evaluates constant `escape(...)`, `ssrAttribute(...)`, `ssrElement(...)`, `ssr([...], ...)` (both full and partial adjacent-chunk fusion), and static `renderToString(() => ...)` at compile time into pre-escaped string literals.
  - Strips dead `solid-js` / `solid-js/web` ESM imports and declares dead-library erasure markers on `AdapterResult` when all Solid call sites compile cleanly with zero surviving user references.
- **Soundness:** Guards zero-provenance activation via tightened `has_solid_signal` / `SplitProps` checks (preventing false positives on non-Solid bundles), strictly preserves Solid's reactive tracking boundaries (never unwraps reactive getter props `get x() { ... }`, signal calls, spreads, or reactive thunks), and emits structured `Diagnostic::fallback(...)` on every bail-out.

## Boundaries (Enforced by `semguard`)
- All SolidJS IR (`src/ir.rs`), AST analysis (`src/analyze.rs`), and JS lowering (`src/codegen.rs`) live strictly inside `crates/alloyc-adapter-solid/`.
- Must not depend on `alloyc-opt` (in `[dependencies]`), `rquickjs`, or sibling adapters (`alloyc-adapter-hono`, `alloyc-adapter-trpc`, etc.).
