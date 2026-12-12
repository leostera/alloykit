# `alloyc-cli`

Native CLI frontend (`alloyc`) over `alloyc-opt` and all enabled Rust adapters (`SchemaAdapter`, `HonoAdapter`).

## Usage
```bash
# Single bundle with chained SourceMap V3 and detailed diagnostic report
alloyc dist/index.mjs -o dist/index.opt.mjs --target cloudflare-workerd-v8 --explain

# Machine-readable JSON diagnostics report
alloyc dist/index.mjs -o dist/index.opt.mjs --diagnostics json

# Multi-chunk directory mode (parallel via rayon; preserves cross-chunk imports/exports & assets)
alloyc dist/ --target cloudflare-workerd-v8 --explain
alloyc dist/ -o dist-opt/ --target cloudflare-workerd-v8 --diagnostics pretty
```

## Boundaries
- Thin CLI wrapper: argument parsing, single-file & parallel multi-chunk directory I/O, target profile resolution, adapter registration, and `--explain` / `--diagnostics json|pretty` reporting. Contains no optimization logic.
