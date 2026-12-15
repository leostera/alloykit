# Generic bundle bench

Five adapter-free bundles (Marked, Hono + Zod, React SSR, Terser, Prettier) that track the
generic optimizer, not the framework adapters. Ratios are original / compiled (above 1 is better).

```sh
cd bench/generic && npm install   # or bun install
cargo build --release --locked -p alloyc-cli
bun bench/generic/run.ts > bench/generic/results.json
```

Besides paired size/import/work/RSS ratios it records two headroom oracles per app:

- `executedPct`: share of original bytes V8 coverage saw run. Pure dead-code removal cannot beat 100 / executedPct.
- `compileSharePct`: share of Node import time removed by a warm `NODE_COMPILE_CACHE`.

Differences under about 5% are noise on shared machines. Run `--pairs 9` on a quiet runner for a baseline.
