# `alloyc-adapter-xstate`

Post-bundle **XState v5** AOT statechart adapter (`XStateAdapter`).

## Responsibilities
- Detects bundled `xstate` bindings (CJS namespaces like `(0, ns.setup)(...)`, ESM named exports, and minified ESM/CJS functions) via SourceMap V3 provenance and structural Oxc AST fingerprinting.
- Unwraps CJS indirect calls `(0, ns.fn)(...)` -> `ns.fn(...)` during `pre_normalize`.
- Analyzes static `setup({...}).createMachine(...)`, `setupVar.createMachine(...)`, `createMachine(config, impls?)`, and lexically resolved `createActor(machine, { input? })` sites with strict escape analysis, dynamic callable detection, and actor-API (`self`/`system`/`spawn`/`enqueue`) validation.
- Lowers hierarchical statecharts (`ir.rs`) into flat integer-tagged FSMs preserving exact SCXML / XState v5 semantics: child-before-parent event & wildcard `"*"` precedence, LCA transition domains, `reenter`, exit -> transition -> entry action ordering, scalarized zero-allocation guards/actions (`assign`, `and`/`or`/`not`, parameterized guards/actions), eventless `always`, nested final `onDone`, and top-level final `output` + exit ordering.
- Emits self-contained zero-dependency JS (`codegen.rs`) with flat `switch (state)` dispatch and compact inline `_XSnap`/`_XActor`/`_makeMachine`/`_createActor` runtime, structured `Diagnostic`s, and `xstate` erasure markers on `AdapterResult`.

## Boundaries (Enforced by `semguard`)
- All XState IR, AST analysis, and JS lowering live strictly inside `crates/alloyc-adapter-xstate/`.
- Must not depend on `alloyc-opt`, `rquickjs`, or sibling adapters (`alloyc-adapter-hono`, `alloyc-adapter-schema`, etc.).
