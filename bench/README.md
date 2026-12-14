# Application benchmarks

How does compiling the same production bundle with `alloyc --optimize balanced` change the bytes, memory and time needed to complete a verified operation? Require zero observed behavior mismatches before timing a Worker. Require 100% coverage of the declared fixtures before reporting a suite ratio. A local result describes the measured workload and machine only.

## Reproduce a run

Use Git, tar, Rust, Bun, Node and a local workerd binary. Browser runs also use npm, pnpm and headless Chrome or Chromium. Use a clean checkout and an idle machine. The first build downloads pinned sources and packages. Browser fixtures run upstream build scripts. Use an isolated development environment with no private credentials or services.

```sh
bun install --frozen-lockfile
bun run build
cargo build --release --locked -p alloyc-cli
# If workerd is not on PATH
npm install --prefix .cache/workerd --no-save workerd@1.20261113.1
export WORKERD="$PWD/.cache/workerd/node_modules/.bin/workerd"

bun run test:bench
bun run bench:real-apps --smoke
bun run bench:real-apps --control
bun run bench:real-apps
bun run bench:browser --app shadcn-admin,drawdb
```

Run commands individually. The application commands exit nonzero when a selected row fails or a prerequisite is missing. The runner's own tests can pass while an application fails its behavior checks. `WORKERD`, `ALLOYC_BIN` and `CHROME_BIN` can select binaries. Use `--help` for selections. For example, `bun run bench:real-apps --runtime workerd --app honoJsxSsr,honoBasic` runs a diagnostic subset.

Every attempt has its own `bench/results/runs/<run-id>/workers.json` or `browser.json`. Share the whole run including failures and raw observations. Incomplete attempts remain visible. Inspect the recorded commit, dirty flag, compiler hash, runtime versions, machine, arguments and artifact hashes before comparing results. Build the compiler from that same commit. The runner checks binary identity during the run but cannot prove where an externally supplied executable came from.

The old `bench/results/real-apps.json`, `frontend-browser.json` and site matrix are historical. The site and the matrix builder still consume those snapshots. Neither application command updates them. Combining old and new observations or rerunning the matrix builder will not reproduce this study.

## Worker fixtures

These are five example entry points from three upstream repositories. Three come from honojs/examples. Treat them as regression fixtures. Running each on three runtimes gives 15 comparisons, with no additional independent apps or native server workloads.

* [Fixture definitions](apps/fixtures.ts) select full Git commits, source trees and TypeScript configs. Each entry uses a minimal manifest with a frozen [runtime dependency lock](apps/locks/). Bun builds one production browser-target bundle with minification and a linked source map. Each target uses those input bytes.
* [Behavior checks](apps/probes.ts) call the Worker API directly in fresh processes to expose even a body on a HEAD response. Check baseline status and selected content expectations, then compare status, headers and complete UTF-8 bodies. Keep error responses, invalid input, batched JSONL, writes and follow-up reads. Normalize only integer `x-response-time` values on the Hono basic fixture. Exceptions fail the check. The probes cover specific behaviors. They do not verify stream timing, every chunk boundary or every route.
* The tRPC example needs a WorkerEntrypoint base class. Node and Bun use the same minimal class substitution on both sides. Record both hashes. Timing uses just the first GET from each sequence with fresh state. For the Hono blog API that is a greeting, so no database or write performance can be inferred.
* Each side starts in a new process. Alternate order over six paired blocks. Measure the first response separately, warm up with 100 requests, then record 250 sequential requests. Check status and body bytes throughout. `--smoke` uses two blocks, four warmups and ten requests without scoring.
* `--control` runs a second identical original in the `compiled` slot, verifies matching executable bytes and skips the compiler. Inspect the paired differences and repeat on another quiet session to estimate noise. Control runs never earn a suite score. Treat changes in the range seen with identical code as inconclusive.

| Quantity | Boundary |
| --- | --- |
| Worker code bytes | Raw and gzip JavaScript without the source map directive, before the Node/Bun shim. Map bytes reported separately. |
| workerd | Loopback HTTP to a dedicated process. Startup spans spawn through first full body. Readiness comes from a control descriptor with no prior request. |
| Node and Bun | In-process Request through full body. Startup includes driver and app import through first body. Excludes process startup. |
| Memory | Whole-process RSS in KiB after the first body and after a fixed load. Unavailable RSS stays null. Node and Bun also record JS heap bytes. No baseline subtraction, floors or forced GC. These snapshots do not measure peak or retained memory. |
| Warm latency | Individual request through full body, before validation. Serial rates include validation. Single-client measurements do not estimate load capacity. |

[Statistics](apps/statistics.ts) retain raw observations and report p50, p95, p99 and max. For each paired block, divide original by compiled using that block's median latency or corresponding first-response or RSS observation. Report the median and range of paired ratios. A ratio below one is a regression. The range describes the trials and is not a confidence interval. Use blocks as the unit for uncertainty. Requests within a process share state.

A clean, complete non-control run may report the geometric mean of fixture latency ratios separately for each runtime. Smoke runs, subsets, duplicates, missing samples, failures and dirty checkouts cannot earn that score. Never select a best runtime per app. Never combine the transports or equate fixture results with a population estimate.

## Browser fixtures

[Browser pins](apps/browser.ts) include the upstream lock digest and full Git revision. Install with frozen dependencies, build in production mode and compile a copy of that build. `--skip-build` requires a matching cached production build and verifies the full output tree. `--no-browser` records artifact sizes only. The default is two excluded warmups and ten measured pairs per phase.

* Sum all JavaScript assets with per-file gzip and Brotli, separately from initial JavaScript transfer observed by Chrome through readiness.
* Alternate order, use fresh browser contexts with the cache disabled and check page load, readiness, paint, script errors, console errors and recorded actions. The browser process stays alive. Ready time includes automation and two animation frames. Heap is Chrome's used JS heap in MiB. This is a local page load with selected third parties blocked and drawDB social responses fixed.
* shadcn-admin checks navigation and headings. drawDB creates a PostgreSQL diagram and verifies a table appeared. Excalidraw, IT-Tools and Mermaid Live Editor have exploratory interactions. Their input traces do not establish equivalent UI outcomes. Withhold interactive comparisons until each has an observable result. No browser-wide score is produced.

## Proposed expansion

Start with 15 independent applications, five per category. Before measuring, record candidates, licensing, inclusion rules, upstream commit and lock, deployment mode, expected output, normal and large inputs, and a failure case. Keep a register of every attempted app, including unsupported builds. Do not select by whether an AlloyKit adapter fires.

| Category | Pilot | Target | Held out | Required operation |
| --- | ---: | ---: | ---: | --- |
| Servers | 5 | 35 | 7 | Native process over HTTP, seeded reads, mutation plus read-back, SSR or streaming where applicable |
| Workers | 5 | 25 | 5 | Actual Worker deployment entry, deterministic local bindings, cache hit and miss or state change |
| Frontends | 5 | 40 | 8 | Initial navigation and an interaction with verifiable rendered or persisted state |

Count one independent upstream product once. Group forks, templates, common codebases, multiple entry points and runtime variants together. Keep the existing examples as diagnostics outside the target count. Balance framework families, bundle sizes and workloads within each category. Freeze the split by repository family before tuning. Reserve 20 applications for release evaluation and track their results separately.

Advance from 15 to 40 to 100 after independent clean builds, A/A repeats, differential checks and reproducible failures work for each category. Add a separate ramped load study for concurrent throughput, tail latency, errors and peak memory. Keep request mixes, datasets, machine limits and stopping rules fixed for both variants. Publish absolute distributions, uncertainty across independent trials, coverage and regressions by category, including every failed or unsupported application.
