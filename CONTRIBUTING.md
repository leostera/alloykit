# Contributing to AlloyKit

## Repository layout

### Native Rust compiler (`crates/` — 23 Cargo crates)

See [`crates/README.md`](crates/README.md) for the full layered diagram (enforced by Semguard):

- `crates/alloyc-air` — pure framework-agnostic AIR primitives (`StringDispatch`, `JsonResponseSpec`), 4-engine `TargetProfile` TTI knobs, and `OptimizePreset` (`Size | Balanced | Speed`).
- `crates/alloyc-codegen-js` — framework-agnostic JS lowering trait (`TargetCodegen`) and generic emitters.
- `crates/alloyc-target-{workerd,v8,jsc,bun}` — specialized engine lowering hooks for Cloudflare `workerd` (V8), Node/Chromium (V8), WebKit/Safari (JSC), and Bun (JSC).
- `crates/alloyc-mir` — framework-agnostic MIR utilities (`ByteSpan`, `TextEdit`, `ConstValue`, `ReachabilityGraph`, `ScopeStack`, `free_vars`, `ast_util`, `purity`, `escape`, `js_emit`/`HoistPool`).
- `crates/alloyc-adapter` — `BundleAdapter` trait, `Diagnostic`, SourceMap V3 `ProvenanceIndex`, and 3-pass `CrossChunkEsmGraph`.
- `crates/alloyc-adapter-*` (12 crates) — strictly framework-isolated adapters: `angular`, `drizzle`, `effect`, `hono`, `nextjs`, `react`, `schema`, `solid`, `svelte`, `trpc`, `vue`, `xstate`.
- `crates/alloyc-opt` — 14-stage framework-agnostic optimization pipeline (`fuel_eval`, `inline`, `sroa`, `trmc`, `buffer_reclaim`, `licm`, `deforest`, `dispatch`, `sccp`, `egraph`, `contify`, `uncurry`, `cse`, `specialize`, `devirt`, `fn_merge`, `const_fold`, `erase`, `minify`, `sourcemap`).
- `crates/alloyc-cli` — standalone native binary (`alloyc`) supporting single-file and parallel multi-chunk directory compilation.
- `crates/alloyc-napi` — in-process NAPI-RS addon (`alloyc.node`) exporting `compileBundleSync`.

### TypeScript / npm workspace (`packages/` — 7 published packages)

- `packages/alloykit-alloyc` — `@alloykit/alloyc` multi-arch CLI wrapper + N-API bindings (`vendor/<platform-arch>/`).
- `packages/alloykit-comptime` — `@alloykit/comptime` zero-dependency `comptime(() => ...)` runtime marker.
- `packages/alloykit-vite`, `packages/alloykit-esbuild`, `packages/alloykit-bun`, `packages/alloykit-rolldown`, `packages/alloykit-wrangler` — drop-in bundler integrations calling native `alloyc` post-bundle with chained ECMA-426 Source Maps V3.

### Verification, benchmarks, papers & website

- `test/` — 139 local differential oracle, randomized AST fuzzer, and equivalence tests across 14 files (3,243 assertions).
- `tests/external/` — shallow git submodules of open-source Effect v4 libraries (`effect-machine`, `effetch`, `effect-local`).
- `specs/` — 72 dual-semantics Spock finite-state specs (304 passing models across 14 formal audits).
- `formal/` — 12 Lean 4 proof modules (196 proved theorems/lemmas, 0 `sorry`, 0 `axiom`).
- `paper/` — technical report and 4 companion LaTeX papers with compiled PDFs.
- `bench/` — `workerd` V8, Node V8, Bun JSC, and Chromium browser benchmarks with versioned JSON results under `bench/results/`.
- `sites/alloykit.leostera.dev/` — marketing site, benchmark explorer, changelog, research page, and `/llms.txt` Worker.
- `.semguard/rules/` — 154 architectural Datalog invariants enforced by Semguard.

## Local development

```bash
# Rust compiler workspace (23 crates)
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release -p alloyc-cli -p alloyc-napi
cp target/release/liballoyc_napi.dylib target/release/alloyc.node   # macOS

# TypeScript / npm packages & local oracle suites
bun install
bun run build          # compile all 7 @alloykit/* packages
bun run check          # strict TypeScript typecheck
bun run test           # local differential oracle, equivalence, and fuzzer suites (139 tests)
bun run test:release   # release pipeline & verifier contract tests (170 tests)
```

## Formal checks & architectural rules

```bash
bun run specs          # Spock dual-semantics model checks (72 specs / 304 models)
bun run formal         # Lean 4 mechanized proofs (12 modules / 196 theorems)
bun run lint           # Semguard architectural rules (154 rules, 0 errors required)
bun run paper          # rebuild paper PDFs (requires tectonic)
```

Key architectural invariants enforced by Semguard:

- All framework-specific IR, analysis, and JS lowering lives strictly inside `crates/alloyc-adapter-*` (`rust-crate-boundaries.dl`).
- Only `alloyc-adapter-schema` may depend on `rquickjs`.
- Zero stringy errors (`rust-typed-errors.dl`): typed `thiserror::Error` enums only; zero module cycles.
- Zero `eval` or `new Function` across all compiler output and site code.
- Every crate under `crates/*/` maintains an accurate `README.md`.

## Upstream & external library oracles

```bash
bun run test:hono               # upstream honojs/hono@5.0.0 oracle (619 tests)
bun run test:upstream           # upstream Effect-TS/effect@4.2.1 oracle
bun run setup:external
bun run test:external           # open-source Effect library suites
bun run test:external:frontend  # 11 upstream frontend suites across 5 frameworks (17,974 tests)
```

## Benchmarks

```bash
bun bench/generic-multi-runtime.ts   # 9-compiler generic passes on workerd V8, Node V8, Bun JSC
bun run bench:multi                  # Effect Worker on workerd V8, Node V8, Bun JSC
bun bench/target-workerd.ts          # Hono v5 + Zod v4 E2E & JSG primitives on workerd
bun bench/hono-workerd.ts            # Hono + Effect + Schema on workerd
bun bench/ts-workerd.ts              # Plain TypeScript optimization on workerd
bun bench/schema-workerd.ts          # Zod / Valibot / ArkType / Yup on workerd
bun bench/react-ssr-workerd.ts       # React 19 SSR on workerd
bun bench/drizzle-workerd.ts         # Drizzle SQLite/D1 on workerd
bun bench/xstate-workerd.ts          # XState v5 statecharts on workerd
bun bench/trpc-workerd.ts            # tRPC v11 routers on workerd
```

## Releasing

AlloyKit uses a hardened 4-stage OIDC trusted-publishing pipeline (`.github/workflows/release.yml`) plus an independent public verifier (`.github/workflows/verify-release.yml`):

```bash
bun run test:release                  # 170 release & verification contract tests
bun run release --version 0.1.0       # local coordinator driving CI release + verification
```

Canonical releases use `MAJOR.MINOR.0` versioning and publish all 7 `@alloykit/*` packages (with multi-arch prebuilt `alloyc` + `alloyc.node` inside `@alloykit/alloyc/vendor/`) using npm OIDC provenance.
