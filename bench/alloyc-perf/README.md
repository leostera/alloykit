# `bench/alloyc-perf/` — Native Rust `alloyc` Performance & Profiling Suite

Reproducible benchmark, A/B regression comparison, binary-size breakdown, and CPU flamegraph harness for the native Rust `alloyc` compiler (`alloyc-napi` + `alloyc-cli`).

## Usage

```bash
# Build release artifacts
cargo gc build --release -p alloyc-cli -p alloyc-napi
cp target/release/liballoyc_napi.dylib target/release/alloyc.node

# Build the postbundle corpus (roster apps at their pinned commits), then benchmark it
bun run bench:corpus
bun bench/alloyc-perf/run.ts

# The older hand-made Hono/Zod corpus with live oracle checks, if you have it
bun bench/alloyc-perf/run.ts --corpus /tmp/alloykit-postbundle

# Save a baseline snapshot
bun bench/alloyc-perf/run.ts --iters 7 --save bench/alloyc-perf/baseline.json

# Compare current build against baseline snapshot
bun bench/alloyc-perf/run.ts --iters 7 --compare bench/alloyc-perf/baseline.json

# Noise-immune interleaved A/B comparison against a baseline alloyc.node binary
bun bench/alloyc-perf/run.ts --iters 9 --ab /tmp/alloyc-baseline.node

# Inspect binary sections or record a samply CPU flamegraph
bun bench/alloyc-perf/flamegraph.ts --size-only
bun bench/alloyc-perf/flamegraph.ts --bundle /tmp/alloykit-postbundle/bundles/effect-schema.esbuild.unmin.mjs
```

## Metrics Tracked
- **Per-phase compile time (ms):** wall (median & min), parse, provenance, adapters, erase, const-fold, minify.
- **Output size:** raw KB and gzip KB across all corpus bundles.
- **Binary size:** `target/release/alloyc` and `target/release/alloyc.node` bytes + Mach-O section breakdown.
- **Oracle gate:** executes compiled Hono / Hono+Zod bundles in-process to verify identical HTTP status/body behavior.
