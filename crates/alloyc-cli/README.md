# `alloyc-cli`

Native CLI frontend (`alloyc`) over `alloyc-opt` and all 12 Rust adapters (`SchemaAdapter`, `HonoAdapter`, `TrpcAdapter`, `DrizzleAdapter`, `XStateAdapter`, `EffectAdapter`, `ReactAdapter`, `VueAdapter`, `SvelteAdapter`, `SolidAdapter`, `AngularAdapter`, `NextjsAdapter`) in both single-file and multi-chunk directory modes.

In directory mode, `alloyc` runs a 3-pass parallel Cross-Chunk ESM Provenance & Multi-Chunk Library Erasure pipeline: (1) whole-directory export/re-export indexing combining SourceMap V3 and adapter-discovered symbols, (2) cross-chunk import resolution injected into `ProvenanceIndex`, and (3) fixed-point dead cross-chunk export/import sweeping and producer library erasure while preserving public entry exports and dynamic import targets.

## Usage
```bash
# Single bundle with chained SourceMap V3, optimization preset, and detailed diagnostic report
alloyc dist/index.mjs -o dist/index.opt.mjs --target cloudflare-workerd-v8 --optimize balanced --explain

# Machine-readable JSON diagnostics report
alloyc dist/index.mjs -o dist/index.opt.mjs --diagnostics json

# Multi-chunk directory mode (parallel via rayon; preserves cross-chunk imports/exports & assets)
alloyc dist/ --target cloudflare-workerd-v8 --explain
alloyc dist/ -o dist-opt/ --target cloudflare-workerd-v8 --diagnostics pretty
```

## Boundaries
- Thin CLI wrapper: argument parsing, single-file & parallel multi-chunk directory I/O, target profile resolution, adapter registration, and `--explain` / `--diagnostics json|pretty` reporting. Contains no optimization logic.
