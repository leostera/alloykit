# `alloyc-napi`

In-process **NAPI-RS** native addon (`alloyc.node`) exposing `compileBundleSync` to Node.js and Bun with zero subprocess spawn overhead.

## Exports
- `compileBundleSync(source, options)`: Accepts `filePath`, `sourceMapJson`, `target` (any of the 9 AIR target triples), `optimize` (`"size" | "balanced" | "speed"`), `enableAdapters`, `enableConstFold`, `minify`, and `computeGzipStats`; runs all 12 adapters + `alloyc-opt` and returns `{ code, sourceMap, stats, diagnostics }`, where each diagnostic carries `{ source, kind, code, message, spanStart?, spanEnd?, line?, col? }`.

## Boundaries
- Thin FFI bridge over `alloyc-opt` + adapters; consumed by `packages/alloykit-alloyc/src/native.ts` and packaged into `@alloykit/alloyc/vendor/<platform-arch>/alloyc.node`.
