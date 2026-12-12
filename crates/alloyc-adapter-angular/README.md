# `alloyc-adapter-angular`

Post-bundle **Angular Ivy** AOT optimizer adapter (`AngularAdapter`).

## Responsibilities
- Detects `@angular/core` Ivy runtime instructions (`ɵɵdefineComponent`, `ɵɵdefineInjectable`, `ɵɵdefinePipe`, `ɵɵelementStart`, `ɵɵelementEnd`, `ɵɵelement`, `ɵɵtext`, `ɵɵtextInterpolate*`, `ɵɵproperty`, `ɵɵpropertyInterpolate*`, `ɵɵadvance`, `ɵɵselect`, `ɵɵinject`, `ɵɵdirectiveInject`, `ɵɵpureFunction0..8`, `ɵɵclassProp`, `ɵɵstyleProp`, `ɵsetClassDebugInfo`, `ɵsetClassMetadata`, `ɵsetClassMetadataAsync`) across ESM imports, CJS wrappers, SourceMap V3 provenance, and zero-provenance structural AST fingerprinting (both unbundled ESM and esbuild/Webpack/Angular-CLI minified bundles).
- Normalizes CJS indirect namespace calls (`(0, i0.ɵɵtext)(...)`) and splits top-level multi-declarator Angular statements during `pre_normalize`.
- Folds `ɵɵpureFunction0..8(slotOffset, pureFn, staticArgs...)` with closed pure functions (`alloyc_mir::is_closed_pure_fn_expr`, no `throw`, no `thisArg`) and compile-time constant arguments into hoisted module-level constants (or direct constant primitives), eliminating per-change-detection-cycle binding-slot checks.
- Deduplicates and hoists repeated static `consts` / `TAttributes` arrays across and within `ɵɵdefineComponent` definitions while preserving exact `consts` indices.
- Strips production-dead Angular debug metadata (`ɵsetClassDebugInfo`, `ɵsetClassMetadata`, `ɵsetClassMetadataAsync`) and `ngDevMode`-guarded dev assertions (preserving `else` branches when present).
- Folds static `ɵɵtextInterpolate` / `ɵɵtextInterpolate1..8` / `ɵɵtextInterpolateV` calls into creation-mode `ɵɵtext(idx, "folded")` while strictly preserving Ivy `LView` / `TView` `decls` slot indices and `rf & 1` vs `rf & 2` invariants, simplifies constant `ɵɵpropertyInterpolate*` into `ɵɵproperty`, coalesces consecutive `ɵɵadvance(a); ɵɵadvance(b);` into `ɵɵadvance(a + b)`, removes dead trailing `ɵɵadvance`, and eliminates empty `if (rf & 2) { }` / `rf & 2 && (...)` update blocks.
- Analyzes static DI (`ɵɵdefineInjectable` / `ɵɵinject` / `ɵɵdirectiveInject`): erases unreferenced non-exported pure `providedIn: "root"` zero-dependency services and specializes closed-world singletons to lazy O(1) direct instantiation fast paths, bailing out cleanly with `Diagnostic::fallback(...)` when services are exported, overridden in `providers`, define `ngOnDestroy`, or escape dynamically.

## Boundaries (Enforced by `semguard`)
- All Angular Ivy IR (`src/ir.rs`), Oxc AST analysis (`src/analyze.rs`), and JS lowering (`src/codegen.rs`) live strictly inside this crate.
- Must not depend on `alloyc-opt` (in `[dependencies]`), `rquickjs`, or sibling adapters (`alloyc-adapter-hono`, `alloyc-adapter-trpc`, `alloyc-adapter-xstate`, etc.).
- All errors use typed `#[derive(Debug, thiserror::Error)]` enums (`rust-typed-errors.dl`).
