# `alloyc-adapter`

Core **adapter abstraction** and **SourceMap V3 provenance index** decoupling framework adapters from the optimizer pipeline.

## Responsibilities
- `BundleAdapter` trait (`name`, `pre_normalize`, `transform`).
- `AdapterContext<'a>` (source text, parsed Oxc `Program`, optional `ProvenanceIndex`, `TargetProfile`).
- `AdapterResult` (text edits, compiled site count, erased package names, and adapter-declared `erasure_init_markers` / `erasure_decl_markers`).
- `ProvenanceIndex`: Fast SourceMap V3 byte-offset to `node_modules` package mapping.

## Boundaries (Enforced by `semguard`)
- Must not depend on concrete adapters (`alloyc-adapter-*`), `alloyc-codegen-js`, `alloyc-opt`, or `rquickjs`.
