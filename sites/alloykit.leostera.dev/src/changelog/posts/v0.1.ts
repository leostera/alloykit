import {
  BENCH_META,
  RUNTIME_BENCHMARKS,
  formatRatio,
  formatValue,
} from "../../benchmarks.ts";
import type { ReleasePost } from "../types.ts";

const wdEffect = RUNTIME_BENCHMARKS.workerd;
const effBundle = wdEffect.bundle[0]!;
const effRss = wdEffect.memory[0]!;
const effHit = wdEffect.latency[0]!;

const wdHono = RUNTIME_BENCHMARKS.hono;
const heBundle = wdHono.bundle[0]!;
const heRss = wdHono.memory[0]!;

const tsPeak = RUNTIME_BENCHMARKS.ts.latency.reduce((a, b) => (b.ratio > a.ratio ? b : a));

const zodMin = RUNTIME_BENCHMARKS.schema.bundle[0]!;
const zodValid = RUNTIME_BENCHMARKS.schema.latency[0]!;

const drMin = RUNTIME_BENCHMARKS.drizzle.bundle[0]!;
const drFast = RUNTIME_BENCHMARKS.drizzle.latency[0]!;

const xsMin = RUNTIME_BENCHMARKS.xstate.bundle[0]!;
const xsFast = RUNTIME_BENCHMARKS.xstate.latency[0]!;

const trpcMin = RUNTIME_BENCHMARKS.trpc.bundle[0]!;
const trpcFast = RUNTIME_BENCHMARKS.trpc.latency[0]!;

const hz = RUNTIME_BENCHMARKS.honoZod;
const hzMin = hz.bundle[0]!;
const hzHeap = hz.memory[0]!;

export const V0_1: ReleasePost = {
  slug: "v0.1",
  version: "0.1.0",
  tag: "v0.1.0",
  date: "2026-12-13",
  dateLabel: "Dec. 13, 2026",
  title: "Keep the library. Delete the runtime.",
  summary:
    "Inaugural release of AlloyKit 0.1.0 powered by native Rust alloyc (23 Cargo crates, 44.1× faster builds): single whole-program post-bundle compiler shipping as @alloykit/alloyc (CLI + N-API) across 5 drop-in bundler plugins (Vite, esbuild, Bun, Rolldown, Wrangler), 12 isolated framework adapters, a 14-stage 9-compiler MIR optimizer with 4-engine TTI calibration, chained Source Maps V3, and 196 zero-sorry Lean 4 theorems + 304 Spock models.",
  intro: [
    "Today we are releasing **AlloyKit 0.1.0**, powered by the **native Rust post-bundle compiler `alloyc`** (23 Cargo crates shipping as `@alloykit/alloyc` CLI + in-process N-API addon). Write idiomatic TypeScript with Hono, Zod, Valibot, ArkType, Yup, Effect, Drizzle, XState, tRPC, React, Vue, Svelte, Solid, Angular, or Next.js — keep full native diagnostics in dev and test — and delete the runtime interpreter, router, and framework overhead in a single whole-program post-bundle pass.",
    "Every transform emits **zero `eval` and zero `new Function`**, compiles **44.1× faster** than our original TypeScript pipeline (9-bundle corpus cut from **7,919.5 ms → 179.49 ms**; `hono-big-2.4mb` **7,351 ms → 48.04 ms, 153× faster**), supports `--optimize size|balanced|speed`, and plugs into **Vite, esbuild, Bun, Rolldown, and Wrangler** in one line.",
  ],
  installCmd: "bun add -D @alloykit/vite",
  sections: [
    {
      id: "packages",
      heading: "Native Rust alloyc (23 Cargo crates) & 5 drop-in bundler plugins",
      blocks: [
        {
          kind: "p",
          text: "AlloyKit 0.1.0 is powered by **`alloyc`**, a ground-up native Rust post-bundle compiler organized into **23 strictly-layered Cargo crates** shipping as one multi-arch npm package (`@alloykit/alloyc` CLI binary + in-process N-API addon `alloyc.node`). Because it runs once over the emitted bundle (or multi-chunk `dist/` directory), per-file plugin overhead disappears: **7,919.5 ms → 179.49 ms (44.1× faster)** across our 9-bundle corpus, and **11.2%–26.7% smaller gzip** than the legacy TS compiler.",
        },
        {
          kind: "table",
          caption: "Native Rust alloyc 23-crate architecture & 5 bundler integrations",
          headers: ["Layer / Package", "Role"],
          rows: [
            [
              "**`@alloykit/alloyc`** (CLI + N-API)",
              "Prebuilt multi-arch native Rust binary + in-process `alloyc.node` addon with `--optimize size|balanced|speed`, `--explain`, `--diagnostics pretty|json`, cross-chunk ESM directory mode, and chained SourceMap V3 via `EditOffsetChain`.",
            ],
            [
              "**12 isolated adapter crates**",
              "`alloyc-adapter-{hono,schema,trpc,drizzle,xstate,effect,react,vue,svelte,solid,angular,nextjs}` — 100% framework-isolated AOT frontends covering Hono v5 (`hono/factory`, `hono-openapi`), pure-Rust Zod v3/v4 & Valibot v1.6+ extraction (+ ArkType v2/v3, Yup v1), Effect v3/v4, tRPC v11, Drizzle ORM, XState v5, and React/Vue/Svelte/Solid/Angular/Next.js.",
            ],
            [
              "**AIR + 14-stage 9-compiler MIR pipeline**",
              "`alloyc-air`, `alloyc-mir`, `alloyc-codegen-js`, and `alloyc-opt`: `fuel_eval` (`@alloykit/comptime`), `const_fold`, `deforest` (`.flatMap`/`.join`/`Object.entries`), `inline`, `sroa`, `trmc`, `buffer_reclaim`, `licm`, `dispatch`, `sccp`, `egraph`, `contify`, `uncurry`, `cse`, `specialize`, `devirt`, and `fn_merge`.",
            ],
            [
              "**4 specialized engine targets (TTI)**",
              "`alloyc-target-{workerd,v8,jsc,bun}` — 4-engine LLVM-style TTI calibration across Cloudflare `workerd` (V8), Node/Chromium (V8), WebKit (JSC), and Bun (JSC) with JSG-aware `workerd` codegen.",
            ],
            [
              "**`@alloykit/vite`**",
              "One-line Vite plugin (Cloudflare Workers `@cloudflare/vite-plugin` compatible) invoking `alloyc` post-bundle with chained `.js.map` emission.",
            ],
            [
              "**`@alloykit/esbuild`**",
              "esbuild plugin running native `alloyc` over emitted bundles with chained Source Map V3 output.",
            ],
            [
              "**`@alloykit/bun`**",
              "`Bun.build` plugin calling in-process N-API `alloyc` with `OptimizePreset` and `.js.map` support.",
            ],
            [
              "**`@alloykit/rolldown`**",
              "Drop-in Rolldown plugin for single-pass whole-program post-bundle optimization.",
            ],
            [
              "**`@alloykit/wrangler`**",
              "Cloudflare Wrangler custom-build wrapper (`alloykit-wrangler`) targeting `cloudflare-workerd-v8` out of the box.",
            ],
            [
              "**`@alloykit/comptime`**",
              "Standalone zero-runtime `comptime(() => ...)` marker folded to static JS literals by `fuel_eval` and pruned 100%.",
            ],
          ],
        },
        {
          kind: "code",
          lang: "ts",
          caption: "vite.config.ts — one line enables plain TS + all 12 framework adapters",
          code: `import { defineConfig } from "vite";
import { cloudflare } from "@cloudflare/vite-plugin";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [alloykit(), cloudflare()],
});`,
        },
      ],
    },
    {
      id: "plain-ts",
      heading: "Plain TypeScript by default: @alloykit/ts and @alloykit/comptime",
      blocks: [
        {
          kind: "p",
          text: "Even if you use **zero frameworks**, `@alloykit/ts` runs by default in production builds (up to **" +
            formatRatio(tsPeak.ratio, "faster") +
            "** on `workerd` plain-TS workloads) while preserving sparse-hole, `Array.isArray`, CBV single-evaluation, and prototype-safe semantics.",
        },
        {
          kind: "bullets",
          items: [
            "**Array & `Object.entries` deforestation:** Fuses `.filter().map().reduce()`, point-free `filter(Boolean).map(Number)`, `for (const x of xs.filter(...))`, and `Object.fromEntries(Object.entries(obj).filter(...))` into single zero-allocation loops.",
            "**Const lattice & enum erasure:** Cross-module relative `const` and `enum` propagation, dead-branch elimination, Rolldown-style deferred-write `let` promotion, static `Map`/`Set`/`Array.includes` unrolling, and `TextEncoder` byte folding.",
            "**Oxc, Rolldown, SWC, and Bun AOT passes:** Optional-chain folding, IIFE parameter specialization, large static literals (`>= 1 KB`) lowered to `JSON.parse(...)`, dead `#private` class member removal, unused trailing `...rest` stripping, identical `switch` case merging, and partial `.join()` / static `.concat()` folding.",
            "**4,096-step fuel-bounded pure AST & generator evaluator:** Evaluates pure local recursive functions and `function*` generators (`[...gen(staticArgs)]`) at build time — and deletes dead helper bodies.",
            "**Standalone `@alloykit/comptime`:** `import { comptime } from \"@alloykit/comptime\"` evaluates arbitrary pure setup tables once at bundle time and prunes the import 100%.",
          ],
        },
        {
          kind: "code",
          lang: "ts",
          caption: "Plain TypeScript with @alloykit/comptime — before & after",
          code: `// Input
import { comptime } from "@alloykit/comptime";

export const STATUS = comptime(() =>
  Object.fromEntries([200, 201, 404].map((s) => [s, "HTTP_" + s])),
);

function factorial(n: number): number {
  return n <= 1 ? 1 : n * factorial(n - 1);
}
export const FACT_10 = factorial(10);

// Output (@alloykit/comptime and dead factorial() completely pruned)
export const STATUS = { "200": "HTTP_200", "201": "HTTP_201", "404": "HTTP_404" };
export const FACT_10 = 3628800;`,
        },
      ],
    },
    {
      id: "flambda-rescript",
      heading: "OCaml Flambda, TRMC ([@tail_mod_cons]), and ReScript passes",
      blocks: [
        {
          kind: "p",
          text: "Inspired directly by OCaml's **Flambda / Flambda 2** middle-end and **ReScript's** V8-targeted JS passes, AlloyKit 0.1.0 ships a full suite of interprocedural and allocation-eliminating optimizations designed for V8 and `workerd`:",
        },
        {
          kind: "bullets",
          items: [
            "**`.akx` cross-module summary + shared AST cache (`@alloykit/core`):** Caches per-module exports, constants, purity flags, and parsed ASTs across passes instead of reparsing source text repeatedly.",
            "**Pre-staging const & dead-branch fold:** Runs before library adapters in Vite, esbuild, and Bun so dead `if (ENABLE_DEBUG) { app.get(dynamicPath, ...); }` blocks vanish *before* `@alloykit/hono` runs — unlocking 100% runtime stripping.",
            "**Self-tail-call elimination & OCaml TRMC (`[@tail_mod_cons]`):** Lowers both self-tail recursion and tail-modulo-constructor recursion (`return n + sum(n - 1)`, array spread `[v, ...filterPos(arr, i + 1)]`, **object-spread TRMC** `{ [n]: x, ...many(x, n - 1) }` turning O(n²) into O(n) with full ECMA-262 key-order/Symbol/`__proto__` parity, bitwise `|`/`&`/`^`, and short-circuit `&&`/`||`/`??`) into zero-stack labeled `while (true)` loops — verified to 100,000+ frames with zero stack overflow.",
            "**Uncurried arity specialization:** Lowers multi-arg curried helpers (`mulAdd(x)(y)(5)`) directly into uncurried calls and composes with fixpoint inlining straight into `x * y + 5`.",
            "**Flambda worker-wrapper option-bag unboxing:** Rewrites private `function formatUrl({ host, port = 443, tls = true })` into flat positional arguments `function formatUrl(host, port = 443, tls = true)` with zero per-call object allocation (preserving exact JS evaluation order).",
            "**Two-level lexical return-IIFE flattening & flow-sensitive shape narrowing:** Flattens pipeline IIFEs into enclosing statements and tracks proven `Array.isArray`, `typeof`, `!= null`, and `_tag` facts (with mutated-`let` guards) so redundant `Array.isArray` fallbacks disappear inside guarded branches.",
            "**AIR Target Triples & Cross-Engine JIT Codegen:** Target-driven O(1) Map/null-proto + dense int switch in Hono & tRPC, no-`delete` Schema strip mode + `URL.canParse`, direct class fields & `Response.json` fast paths on `workerd`, flattened sync Effect IIFEs, `ts:preAwaitDrop` NLL `x = undefined` before `await`, hoisted `/*#__PURE__*/` static `TextEncoder` + Perceus `ArrayBuffer.transfer(0)` reclamation, and `optimize: \"size\" | \"balanced\" | \"speed\"` cost presets.",
          ],
        },
        {
          kind: "code",
          lang: "ts",
          caption: "OCaml TRMC ([@tail_mod_cons]) in TypeScript -> zero-stack while (true)",
          code: `// Input: non-tail array spread recursion (blows V8 call stack at ~10k elements)
export function filterPos(arr: number[], i: number): number[] {
  if (i >= arr.length) return [];
  const v = arr[i]!;
  return v > 0 ? [v, ...filterPos(arr, i + 1)] : filterPos(arr, i + 1);
}

// Output: zero-stack labeled while (true) loop (survives 100,000+ elements)
export function filterPos(arr, i) {
  const __ak_tmc0 = [];
  __ak_tco0: while (true) {
    if (i >= arr.length) return __ak_tmc0;
    const v = arr[i];
    if (v > 0) {
      __ak_tmc0.push(v);
      i = i + 1;
      continue __ak_tco0;
    } else {
      i = i + 1;
      continue __ak_tco0;
    }
  }
}`,
        },
      ],
    },
    {
      id: "adapters",
      heading: "12 framework adapters and 4 ecosystem interop bridges",
      blocks: [
        {
          kind: "p",
          text: "All **12 strictly isolated framework adapters** (backend + frontend/SSR) compose in one pipeline alongside our 14-stage generic optimizer and ship with **4 cross-library interop bridges** so frameworks and validators disappear together:",
        },
        {
          kind: "bullets",
          items: [
            "**Standard Schema v1 (`~standard`) & Effect `Schema.toStandardSchemaV1`:** Any Standard Schema v1 validator (Zod v4, Valibot v1, ArkType v2, Effect Schema) compiles AOT with zero runtime wrapper.",
            "**Hono `sValidator` / `zValidator` / `vValidator` + `c.req.valid()` fusion:** Deletes `hono`, `@hono/*-validator`, AND `zod`/`valibot` 100% into a single flat Worker `fetch` handler — alongside full 3-way **Hono ⋈ Effect ⋈ Schema** fusion.",
            "**tRPC `.input(S)` / `.output(S)` fusion:** Deletes both `@trpc/server` AND `zod`/`valibot` 100% into an O(1) `switch` Worker handler.",
            "**Build-time static JSON Schema folding:** `z.toJSONSchema(S)`, `@valibot/to-json-schema`, `zod-to-json-schema`, and Standard JSON Schema v1 fold at build time to static JSON literals — **0 ms startup** for MCP servers, AI SDK tool definitions, and OpenAPI specs.",
            "**File-wide `SharedEmitRegistry` sub-validator dedup + closed-function inlining:** Deduplicates shared sub-schemas across multi-schema Workers (cutting KeystoneDB emitted validator size by **-69.2% raw / -41.3% gz**) and inlines pure `v.custom`/`v.check`/`v.transform` closures with zero `eval`.",
          ],
        },
        {
          kind: "table",
          caption: "Measured Cloudflare workerd (V8) impact across committed bench/results/*.json",
          headers: ["Adapter / Workload", "Minified Bundle", "Runtime / Memory Impact"],
          rows: [
            [
              "`@alloykit/ts` (Plain TS)",
              "Zero runtime added",
              `Up to **${formatRatio(tsPeak.ratio, "faster")}** (${tsPeak.label})`,
            ],
            [
              "`@alloykit/effect` (Effect v4)",
              `${formatValue(effBundle.native, effBundle.unit)} → **${formatValue(effBundle.compiled, effBundle.unit)}** (${formatRatio(effBundle.ratio, "smaller")})`,
              `**${formatRatio(effHit.ratio, "faster")}** ManagedRuntime hit · **${formatRatio(effRss.ratio, "smaller")}** OS RSS`,
            ],
            [
              "`alloyc` Hono v5 + Zod v4 E2E",
              `${formatValue(hzMin.native, hzMin.unit)} → **${formatValue(hzMin.compiled, hzMin.unit)}** (-94.9% min / -93.7% gz)`,
              `Beats native on **4/4 routes** (**1.19×–1.38×**) · V8 heap **${formatValue(hzHeap.native, hzHeap.unit)} → ${formatValue(hzHeap.compiled, hzHeap.unit)}** (-62.2%)`,
            ],
            [
              "`@alloykit/hono` + Effect + Schema",
              `${formatValue(heBundle.native, heBundle.unit)} → **${formatValue(heBundle.compiled, heBundle.unit)}** (${formatRatio(heBundle.ratio, "smaller")})`,
              `**${formatRatio(heRss.ratio, "smaller")}** isolate OS RSS (${formatValue(heRss.native, heRss.unit)} → ${formatValue(heRss.compiled, heRss.unit)})`,
            ],
            [
              "`@alloykit/schema` (Zod v4)",
              `${formatValue(zodMin.native, zodMin.unit)} → **${formatValue(zodMin.compiled, zodMin.unit)}** (${formatRatio(zodMin.ratio, "smaller")})`,
              `**${formatRatio(zodValid.ratio, "faster")}** valid parse (zero \`eval\`, \`zod\` 100% stripped)`,
            ],
            [
              "`@alloykit/drizzle` (D1 / SQLite)",
              `${formatValue(drMin.native, drMin.unit)} → **${formatValue(drMin.compiled, drMin.unit)}** (${formatRatio(drMin.ratio, "smaller")})`,
              `**${formatRatio(drFast.ratio, "faster")}** (${drFast.label})`,
            ],
            [
              "`@alloykit/xstate` (XState v5)",
              `${formatValue(xsMin.native, xsMin.unit)} → **${formatValue(xsMin.compiled, xsMin.unit)}** (${formatRatio(xsMin.ratio, "smaller")})`,
              `**${formatRatio(xsFast.ratio, "faster")}** (${xsFast.label})`,
            ],
            [
              "`@alloykit/trpc` (tRPC v11)",
              `${formatValue(trpcMin.native, trpcMin.unit)} → **${formatValue(trpcMin.compiled, trpcMin.unit)}** (${formatRatio(trpcMin.ratio, "smaller")})`,
              `**${formatRatio(trpcFast.ratio, "faster")}** (${trpcFast.label})`,
            ],
          ],
        },
      ],
    },
    {
      id: "sourcemaps",
      heading: "Chained, recoverable Source Map V3 (.js.map)",
      blocks: [
        {
          kind: "p",
          text: "Aggressive AOT optimization should never break stack traces or debugger stepping. Native Rust `alloyc` ships a `LookupCursor`-accelerated **ECMA-426 Source Map V3** `EditOffsetChain` in `alloyc-opt` that composes VLQ mappings across all 12 adapters, 14 MIR stages, and `oxc_minifier` directly into Vite, esbuild, Bun, Rolldown, and Wrangler `.js.map` outputs.",
        },
        {
          kind: "bullets",
          items: [
            "**Lossless original source recovery:** Every emitted `.js.map` preserves original `sources` and `sourcesContent` byte-for-byte across chained post-bundle passes.",
            "**In-process N-API & CLI chaining:** `@alloykit/alloyc` accepts upstream bundler `.js.map` JSON and emits column-exact chained V3 maps alongside structured `diagnostics`.",
            "**Live in the Playground:** Open the `.map` tab in the [browser playground](/play) to inspect chained V3 source maps on every edit.",
          ],
        },
        {
          kind: "code",
          lang: "ts",
          caption: "Compiling a bundle with chained Source Map V3 via @alloykit/alloyc",
          code: `import { compileBundle } from "@alloykit/alloyc";

const res = await compileBundle(bundledJs, {
  filePath: "dist/worker.js",
  sourceMap: bundledJsMap,
  target: "cloudflare-workerd-v8",
  optimize: "balanced",
});
// res.code + res.sourceMap (chained ECMA-426 V3) + res.diagnostics`,
        },
      ],
    },
    {
      id: "verification",
      heading: "Offline formal verification & production Worker validation",
      blocks: [
        {
          kind: "callout",
          title: "Zero Lean or Spock dependency in your builds",
          text: "**Lean 4 and Spock run strictly offline inside AlloyKit's own repository** to prove our compiler's rewrite rules and catch subtle JS semantic bugs before release. Your builds invoke **only the prebuilt native Rust `@alloykit/alloyc` binary/N-API addon** inside Vite, esbuild, Bun, Rolldown, or Wrangler with zero Lean or SMT dependencies.",
        },
        {
          kind: "p",
          text: "Across **14 adversarial formal soundness audits**, we caught and fixed subtle JS semantic edge cases (TDZ ordering, sparse arrays, getter side effects, closure capture in loops, `Object.prototype` shadowing, non-empty `finally` blocks, pre-await drop liveness, `__esm` initializer revival, SROA/`buffer_reclaim` stage separation, `Infinity`/`-Infinity` literal fidelity) and validated `alloyc` end-to-end across upstream suites and real-world apps:",
        },
        {
          kind: "table",
          caption: "AlloyKit v0.1.0 verification & validation corpus",
          headers: ["Layer", "Coverage", "Status"],
          rows: [
            [
              "**Lean 4.36.0** (offline proofs)",
              "196 proved theorems/lemmas across 12 modules (14 formal audits)",
              "`0 sorry` · `0 axiom` · `0 native_decide`",
            ],
            [
              "**Spock v0.15.0** (dual-semantics)",
              "72 executable `obs_equiv` specs · 304 models verified",
              "**304 / 304 passing**",
            ],
            [
              "**Rust `alloyc` workspace & oracles**",
              "23 Cargo crates · full workspace test suite + 139 oracle/fuzz tests + 170 release contract tests",
              "**100% passing** · 0 `semguard` errors (154 rules)",
            ],
            [
              "**External upstream frontend oracle**",
              "11 upstream suites across 5 frameworks (8,884 opt sites) + Excalidraw 82-chunk Vite build (1,719 React AOT sites)",
              "**17,974 / 17,974 passing** · 0 regressions",
            ],
            [
              "**Upstream Hono & Effect suites**",
              "`hono@5.0.0` (619 tests, 197 AOT sites) + `effect@4.2.1` + 3 Effect libs (4,133)",
              "**4,752 / 4,752 passing** · 0 regressions",
            ],
            [
              "**Cloudflare Workflows** (production)",
              "22 real Vite 8 Workers · 24/24 Valibot sites lowered",
              "**2,850+ `workerd` tests · 0 regressions**",
            ],
            [
              "**KeystoneDB Worker** (production)",
              "12/12 `workerd` tests · 427 ms Vite build (9.3× faster)",
              "**2.26× faster `POST /put` · -15.5% gzip** (every route faster)",
            ],
            [
              "**`mcpfs-server` Worker** (production)",
              "Full MCP Worker compiled AOT with AlloyKit",
              "**163 / 163 tests passing**",
            ],
          ],
        },
        {
          kind: "links",
          items: [
            { label: "Try AlloyKit live in the Playground", href: "/play" },
            { label: "Read the 16-page Technical Report", href: "/research" },
            { label: "Agent onboarding guide (/llms.txt)", href: "/llms.txt" },
            { label: "Browse source on GitHub", href: "https://github.com/leostera/alloykit" },
          ],
        },
      ],
    },
  ],
};
