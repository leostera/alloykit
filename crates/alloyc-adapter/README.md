# `alloyc-adapter`

Core **adapter abstraction** and **SourceMap V3 provenance index** decoupling framework adapters from the optimizer pipeline.

## Responsibilities
- `BundleAdapter` trait (`name`, `discover_exports`, `pre_normalize`, `transform`).
- `AdapterContext<'a>` (source text, parsed Oxc `Program`, optional `ProvenanceIndex`, `TargetProfile`).
- `AdapterResult` (text edits, compiled site count, erased package names, adapter-declared `erasure_init_markers` / `erasure_decl_markers`, and structured `diagnostics`).
- `Diagnostic`, `DiagnosticKind`, `LineCol`, `SourceLineIndex`: Structured compile/fallback/warning diagnostics with byte-span to 1-based `line:col` resolution.
- `ProvenanceIndex` & `ProvenanceError`: SIMD newline-indexed, lazy flat-CSR SourceMap V3 byte-offset to `node_modules` package mapping with typed errors; retains parsed `OwnedSourceMap` for zero-reparse downstream map composition and carries resolved cross-chunk ESM import provenance.
- `CrossChunkGraph`, `ExportOrigin`, `ChunkImportProvenance`, `NamespaceOrigin`, `DiscoveredSymbol`: Framework-agnostic whole-directory ESM export/import provenance graph resolving direct exports, re-export chains, `export *`, namespace imports, and dynamic import targets.

## Boundaries (Enforced by `semguard`)
- Must not depend on concrete adapters (`alloyc-adapter-*`), `alloyc-codegen-js`, `alloyc-opt`, or `rquickjs`.
