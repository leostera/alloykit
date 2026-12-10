# Contributing to AlloyKit

## Repository layout

- `packages/alloykit-core` — shared AST source edits, lexical scope tracking, batched build-time expression slicing (`evaluateExpressionSlices`), dead-code pruning, and the `AlloyKitAdapter` contract.
- `packages/alloykit-ts` — default plain-TypeScript partial evaluator (`comptime`, deforestation, const lattice, inlining).
- `packages/alloykit-effect` — Effect v4 capability analyzer, IR, zero-alloc codegen, Tier-2 CPS generator erasure, Schema v4 compiler, and zero-dependency runtime.
- `packages/alloykit-schema` — multi-frontend zero-`eval` schema compiler (Zod v3/v4, Valibot v1, ArkType v2/v3, Yup v1) with polymorphic helper specialization and `SharedEmitRegistry` deduplication.
- `packages/alloykit-drizzle` — SQLite, Cloudflare D1, `bun:sqlite`, and Postgres static SQL compiler.
- `packages/alloykit-xstate` — XState v5 hierarchical statechart to flat integer FSM compiler.
- `packages/alloykit-trpc` — `@trpc/server` v11 static/nested/merged router and middleware compiler.
- `packages/alloykit-hono` — Hono v4/v5 method-partitioned router, context scalarizer, and middleware compiler.
- `packages/alloykit-vite`, `packages/alloykit-esbuild`, `packages/alloykit-bun` — drop-in bundler plugins with automatic `@alloykit/*/runtime` resolution for strict pnpm installs.
- `test/` — differential oracle, randomized AST fuzzer, and `∀ args` equivalence suites (61 tests / 2,218 assertions across 9 files).
- `tests/external/` — shallow git submodules of open-source Effect v4 libraries (`effect-machine`, `effetch`, `effect-local`).
- `specs/` — 54 dual-semantics Spock finite-state specs (191 models).
- `formal/` — 11 Lean 4.36.0 proof modules (3,695 LOC, 92 theorems + 11 non-vacuity witnesses, 0 `sorry`, 0 `axiom`).
- `paper/` — flagship 16-page technical report and 3 companion LaTeX papers with compiled PDFs.
- `bench/` — `workerd` V8, Node V8, and Bun JSC benchmarks with versioned JSON results under `bench/results/`.
- `sites/alloykit.leostera.dev/` — marketing site, benchmark explorer, research page, and zero-`eval` browser playground.
- `.semguard/rules/` — architectural Datalog invariants enforced by Semguard.

## Local development

```bash
bun install
bun run build          # compile all 11 @alloykit/* packages
bun run check          # strict TypeScript typecheck
bun run test           # local differential oracle, equivalence, and fuzzer suites
```

## Formal checks & architectural rules

```bash
bun run specs          # Spock dual-semantics model checks (requires spock)
bun run formal         # Lean 4.36.0 mechanized proofs (requires lake / Lean 4)
bun run lint           # Semguard architectural rules (requires semguard)
bun run paper          # rebuild paper PDFs (requires tectonic)
```

Architectural invariants enforced by Semguard:

- Compiler IR and codegen modules (`ir.ts`, `codegen.ts`) remain pure (zero imports of `typescript`, target libraries, or bundlers).
- Zero-dependency `runtime.ts` entrypoints have zero imports.
- Zero `eval` or `new Function` across all compiler output and site code.

## Upstream & external library oracles

Run the upstream `honojs/hono@5.0.0` oracle (619 tests across 19 suites):

```bash
bun run test:hono
```

Run the upstream `Effect-TS/effect@4.2.1` oracle (1,379 tests) and open-source Effect library suites (2,754 tests):

```bash
bun run test:upstream
bun run setup:external
bun run test:external
```

## Benchmarks

```bash
bun run bench:multi              # Effect Worker on Bun (JSC), Node (V8), and workerd (V8)
bun bench/hono-workerd.ts        # Hono + Effect + Schema on workerd
bun bench/ts-workerd.ts          # Plain TypeScript @alloykit/ts on workerd
bun bench/schema-workerd.ts      # Zod / Valibot / ArkType / Yup on workerd
bun bench/drizzle-workerd.ts     # Drizzle SQLite/D1 on workerd
bun bench/xstate-workerd.ts      # XState v5 statecharts on workerd
bun bench/trpc-workerd.ts        # tRPC v11 routers on workerd
```

## Releasing

```bash
bun run release:dry-run                                 # pack all 11 tarballs & dry-run npm publish
bun scripts/publish-all.ts --verify-version 0.1.0       # local topological publish
```

Tagging `v*` triggers `.github/workflows/release.yml`, which verifies manifests and tests, creates a GitHub Release, and publishes all 11 `@alloykit/*` packages to npm with OIDC provenance.
