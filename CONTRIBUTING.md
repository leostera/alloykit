# Contributing to AlloyKit

## Repository layout

- `packages/alloykit-core` — shared AST source edits, lexical scope tracking, build-time expression slicing, and iterative dead-code pruning.
- `packages/alloykit-effect` — Effect v4 capability analyzer, IR, zero-alloc codegen, Tier-2 CPS generator erasure, Schema v4 compiler, and zero-dependency runtime.
- `packages/alloykit-vite`, `packages/alloykit-esbuild`, `packages/alloykit-bun` — bundler plugins.
- `test/` — differential oracle, randomized AST fuzzer, and `∀ args` equivalence suites.
- `tests/external/` — shallow git submodules of real open-source Effect v4 libraries (`effect-machine`, `effetch`, `effect-local`).
- `specs/` — Spock finite-state models.
- `formal/` — Lean 4 mechanized proof (`AlloyKit/EffectLowering.lean`).
- `paper/` — LaTeX whitepapers and compiled PDFs.
- `bench/` — multi-runtime benchmarks for `workerd` V8, Node V8, and Bun JSC.
- `.semguard/rules/` — architectural Datalog invariants enforced by Semguard.

## Local development

```bash
bun install
bun run build          # compile all @alloykit/* packages
bun run check          # strict TypeScript typecheck
bun run test           # local oracle, equivalence, and AST fuzzer suites
```

## Formal checks & architectural rules

```bash
bun run specs          # Spock model checks (requires spock)
bun run formal         # Lean 4 mechanized proof (requires lake / Lean 4)
bun run lint           # Semguard architectural rules (requires semguard)
bun run paper          # rebuild paper/capability-guided-effect-lowering.pdf (requires tectonic)
```

Architectural invariants enforced by Semguard:

- `packages/alloykit-effect/src/{ir,codegen,schema-v4}.ts` must remain pure (no imports of `typescript`, `effect`, or any bundler).
- `packages/alloykit-effect/src/runtime.ts` must have zero imports.

## Upstream & external library oracles

Rehydrate the shallow git submodules and run their full Vitest suites before and after AlloyKit:

```bash
bun run setup:external
bun run test:external
```

Run the upstream `Effect-TS/effect@4.2.1` oracle (after sparse-cloning into `.cache/upstream/effect`):

```bash
bun run test:upstream
```

## Benchmarks

```bash
bun run bench:multi    # runs Bun (JSC), Node (V8), and native workerd (V8)
```

Raw JSON output is written to `bench/results/multi-runtime.json`.
