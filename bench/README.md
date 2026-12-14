# Application benchmarks

How does compiling the same production bundle with `alloyc --optimize balanced` change the bytes, memory and time needed to complete a verified operation? Require zero observed behavior mismatches before timing a Worker. Require 100% coverage of the declared fixtures before reporting a suite ratio. A local result describes the measured workload and machine only.

## Reproduce a run

Use Git, tar, Rust, Bun and Node. The Worker runner also needs a local workerd binary. The native HTTP runner uses workerd and pnpm. Browser runs also use npm, pnpm and headless Chrome or Chromium. Use a clean checkout and an idle machine. The first build downloads pinned sources and packages. Browser fixtures run upstream build scripts. Use an isolated development environment with no private credentials or services.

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
bun run bench:http --smoke
bun run bench:http --control
bun run bench:http
bun run bench:browser --app shadcn-admin,drawdb
```

Run commands individually. The application commands exit nonzero when a selected row fails or a prerequisite is missing. The runner's own tests can pass while an application fails its behavior checks. `WORKERD`, `ALLOYC_BIN` and `CHROME_BIN` can select binaries. Use `--help` for selections. For example, `bun run bench:real-apps --runtime workerd --app honoJsxSsr,honoBasic` runs a diagnostic subset.

Every attempt has its own `bench/results/runs/<run-id>/workers.json`, `http.json`, `browser.json` or `cli.json`. Share the whole run including failures and raw observations. Incomplete attempts remain visible. Inspect the recorded commit, dirty flag, compiler hash, runtime versions, machine, arguments and artifact hashes before comparing results. Build the compiler from that same commit. The runner checks binary identity during the run but cannot prove where an externally supplied executable came from.

The old `bench/results/real-apps.json`, `frontend-browser.json` and site matrix are historical. The site and the matrix builder still consume those snapshots. All four application commands leave those snapshots unchanged. Combining old and new observations or rerunning the matrix builder will not reproduce this study.

## Worker fixtures

These are five example entry points from three upstream repositories. Three come from honojs/examples. Treat them as regression fixtures. Running each on three runtimes gives 15 comparisons, with no additional independent apps or native server workloads.

* [Fixture definitions](apps/fixtures.ts) select full Git commits, source trees and TypeScript configs. Each entry uses a minimal manifest with a frozen [runtime dependency lock](apps/locks/). Bun builds one production browser-target bundle with minification and a linked source map. Each target uses those input bytes.
* [Behavior checks](apps/probes.ts) call the Worker API directly in fresh processes to expose even a body on a HEAD response. Check baseline status and selected content expectations, then compare status, headers and complete UTF-8 bodies. Keep error responses, invalid input, encoded routes, batched JSONL, writes and follow-up reads. After each rejected tRPC write, verify the complete list against the expected state on both sides. Check method and error headers independently. Normalize only integer `x-response-time` values on the Hono basic fixture. Exceptions fail the check. The probes cover specific behaviors. They do not verify stream timing, every chunk boundary or every route.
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

## Native HTTP applications

Run `bun run bench:http` for both applications or select one with `--app json-server` or `--app shortener`. The original is a minified deployment bundle. The candidate uses that same file as input to the balanced preset for the corresponding runtime. Compare actual entry file bytes and gzip bytes, recording source maps separately. Assets and the runtime are excluded. There is no combined score.

* [JSON Server](apps/json-server.ts) is a development project. Install its pinned production dependencies with frozen pnpm and lifecycle scripts disabled. Bundle its CLI as Node ESM using esbuild with a linked map. A preload on both sides binds to loopback and signals readiness without serving a request. Start each trial with the same 480 posts and 12 authors. Time four GETs covering lookup, relation embedding, filtering and sorted pagination. Preflight also rejects an invalid POST, creates a record, reads it back, checks its position on a page, edits it, verifies the edit, deletes it and checks the resulting page. Both processes must preserve the full expected database on disk after each preflight request.
* [URL Shorten Worker](apps/shortener.ts) is a pilot. Bun minifies the classic Worker into an IIFE. Run it in workerd with a seeded read-only disk KV namespace and outbound fetch restricted to an empty directory. Time three successful redirects, including query merging. Follow none of them. Check HEAD, a missing key, raw content, and method errors separately. Local KV timings exclude remote storage latency.

[Preflight](apps/http.ts) runs each side in a separate process. Save raw observations. Require the expected status, specified headers and body checks, then compare all headers exposed by fetch and the complete UTF-8 bodies. Normalize valid HTTP dates and the single validated server-generated ID. Use that actual ID in follow-up requests. A mismatch or an unavailable dependency prevents a result for that row and causes a nonzero exit.

Use six alternating pairs of fresh processes. Measure spawn through the first full body, excluding fixture setup. Then warm up for 25 cycles and measure 100 cycles of serial reads in the recorded order. Each read occurs once per cycle and must match its preflight response. For each pair compare median full-cycle costs (the sum of all request latencies in a cycle) and each route’s own median. Report medians and ranges of the within-pair ratios. The pooled request percentiles describe the mixture only. A median across unlike routes can reverse the direction of a comparison. Record RSS in KiB after the first body and after load. Latency ends at body receipt. Serial rates include validation. These measurements exclude write latency, peak memory and concurrent load. `--smoke` uses two pairs with two warmup and five measured cycles and omits summaries. `--control` runs identical bytes in both slots. Inspect the raw pairs for noise before interpreting any difference.

## Browser fixtures

[Browser pins](apps/browser.ts) include the upstream lock digest and full Git revision. Install with frozen dependencies, build in production mode and compile a copy of that build. `--skip-build` requires a matching cached production build and verifies the full output tree. `--no-browser` records artifact sizes only. The default is two excluded warmups and ten measured pairs per phase.

* Sum all JavaScript assets with per-file gzip and Brotli, separately from initial JavaScript transfer observed by Chrome through readiness.
* Alternate order, use fresh browser contexts with the cache disabled and check page load, readiness, paint, script errors, console errors and recorded actions. The browser process stays alive. Ready time includes automation and two animation frames. Heap is Chrome's used JS heap in MiB. This is a local page load with selected third parties blocked and drawDB social responses fixed.
* shadcn-admin checks navigation and headings. drawDB creates a PostgreSQL diagram and verifies a table appeared. Excalidraw, IT-Tools and Mermaid Live Editor have exploratory interactions. Their input traces do not establish equivalent UI outcomes. Withhold interactive comparisons until each has an observable result. No browser-wide score is produced.

## Command lines

Can the compiler preserve the output of an offline CLI operation while reducing the bytes of its bundled JavaScript, time to exit or peak resident memory? Use the same application build before and after `--optimize balanced`. Require a correct result on both preflight calls and every timed invocation. Preserve failures and withhold timing comparisons on any failed row. A pilot can identify regressions. No combined CLI score is produced.

```sh
bun run bench:cli --app pi,opencode --smoke
bun run bench:cli --control
bun run bench:cli
```

Use the setup above with Bun 1.4.4 and Node 26.13.0 to match the pilot. This suite needs Git and the release CLI. It has no workerd or Chrome dependency. The first build downloads public repositories and packages. Measured commands use local inputs, fresh home and work directories, an allowlist of environment variables, disabled Node compile cache, and no model or user account. The runner does not impose an OS network sandbox.

| CLI | Source and code measured | Operation and check |
| --- | --- | --- |
| [Pi](https://github.com/earendil-works/pi/tree/v1.10.0) | Published `@earendil-works/pi-coding-agent` 1.10.0, JS under `dist/bundle` | Export 100 messages with a branch, Unicode and embedded markup. Decode the HTML payload and compare the header, entries and leaf. Check the full HTML bytes against the original. |
| [OpenCode](https://github.com/anomalyco/opencode/tree/f4e363c8295fa90a03dddc451882fffe8fbce357) | Bun JS build of 1.19.6 with upstream lock, Solid transform, TUI workers and local model catalog | Seed 500 SQLite records using the original schema. Check the 25 newest root sessions in the current project against a list computed directly from the input records. |
| [Prettier](https://github.com/prettier/prettier) | 3.10.3, legacy CLI, index, TypeScript and ESTree chunks | Format 300 TypeScript records in place. Check the entire file. |
| [Marked](https://github.com/markedjs/marked) | 18.4.1, ESM renderer | Render a 300-section Markdown file. Check the exact HTML including escaping. |
| [Terser](https://github.com/terser/terser) | 5.51.4, bundled minifier | Compress 300 exports. Verify all names and folded return values in the emitted module. |

[Inputs](apps/cli-inputs.ts), [package staging](apps/cli-build.ts), [OpenCode build and seed](apps/opencode.ts) and [measurement](apps/cli-run.ts) define the fixtures. Node launches the upstream CLI entry in a full package copy. Only the listed JS is processed. OpenCode runs from a single minified split JS build per attempt, using Bun as the runtime. Its native executable and embedded web UI are outside the comparison. Asset and dependency sizes are excluded. Absolute paths embedded by Bun can vary across clean builds. Compare variants from the same run. The npm lock, selected paths, chunk hashes, compiler and runtime versions are recorded in `cli.json`.

Each row has one excluded preflight per side and ten order-balanced pairs of new processes. `--smoke` keeps two pairs and omits summaries. `--control` checks two copies of the original without invoking AlloyKit. The clock covers process launch through exit, including the operation and its file I/O. Fixture creation, schema setup and output validation are outside the clock. Check exit status, stderr, stdout and output bytes every time. Report absolute milliseconds, macOS peak process RSS in KiB where available, and median within-pair original/compiled ratios. These observations are command-specific. They cannot measure inference, persistent interactive sessions, disk-cold startup or saturated throughput.

## Application roster

[The roster](apps/applications.json) is a selection of 100 open-source projects, with five pilots per category. It lists proposed operations, upstream revisions, license metadata and repository star counts at selection. Popularity helps identify familiar software and carries no statistical weight. Coverage is intentionally varied. The Worker group includes smaller projects with real bindings, scheduling and queue behavior. Wildebeest is a historical queue workload. Keep it separate from HTTP latency.

| Category | Pilot | Total | Held out | Required operation |
| --- | ---: | ---: | ---: | --- |
| Servers | 5 | 30 | 6 | Native process over HTTP, seeded reads, mutation plus read-back, SSR or streaming where applicable |
| Workers | 5 | 10 | 2 | Actual deployment entry, deterministic local bindings, cache hit and miss or state change |
| Frontends | 5 | 35 | 7 | Initial navigation and a verifiable rendered or persisted result |
| CLIs | 5 | 25 | 5 | Fresh process, representative local operation, expected output or persisted file |

`candidate` means selected. `source-reviewed` adds a pinned production entry and lock hashes where available. Neither status implies a successful build. `browser`, `cli` and `http` identify available drivers. A driver is not a passing result. The browser limitations above still apply. The earlier Worker examples and shadcn-admin template stay outside the roster. Count each product once. Keep forks, templates and runtime variants together. Flag shared implementations when attributing gains or defects, including Markdown processing in Pi and Marked.

The pilot set is fixed. For the other 80 repositories, sort within category by SHA-256 of `alloykit-apps-v1/` followed by the lowercased upstream repository slug. Reserve the first 20% of each category's **total** count as holdouts. Keep those families out of tuning. Report them separately at release evaluation. Version any later replacements and preserve the reasons for exclusions.

Before promoting candidates, verify licensing, dependencies, production entry, clean rebuilds, A/A stability, differential checks and representative inputs, including a failure case and a large workload. Preserve every blocked attempt. Add a separate load study for concurrency, tail latency and peak memory. Keep request mixes, datasets, machine limits and stopping rules fixed for both variants. Publish absolute distributions, uncertainty across independent trials, coverage and regressions by category.
