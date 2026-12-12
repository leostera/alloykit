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

export const V0_1: ReleasePost = {
  slug: "v0.1",
  version: "0.1.0",
  tag: "v0.1.0",
  date: "2026-12-12",
  dateLabel: "Dec. 12, 2026",
  title: "Keep the library. Delete the runtime.",
  summary:
    "Inaugural release of AlloyKit 0.1.0: 12 zero-eval packages spanning plain-TypeScript optimization (@alloykit/ts + @alloykit/comptime), OCaml Flambda/TRMC and ReScript compiler passes, 7 composable library staging adapters with 4 ecosystem interop bridges, chained recoverable ECMA-426 Source Maps V3, and offline Lean 4 + Spock verification.",
  intro: [
    "Today we are releasing **AlloyKit 0.1.0**, a bundle-time optimizing compiler for TypeScript and its libraries. Write idiomatic TypeScript with Effect, Hono, Zod, Valibot, ArkType, Yup, Drizzle, XState, or tRPC — keep full native diagnostics in dev and test — and delete the runtime interpreter, router, and framework overhead automatically at build time.",
    "Every transform emits **zero `eval` and zero `new Function`**, runs inside **Vite, esbuild, and Bun**, and optimizes plain TypeScript (`@alloykit/ts`) by default even in apps with zero external frameworks.",
  ],
  installCmd: "bun add -D @alloykit/vite",
  sections: [
    {
      id: "packages",
      heading: "12 zero-eval packages across Vite, esbuild, and Bun",
      blocks: [
        {
          kind: "p",
          text: "AlloyKit 0.1.0 ships as **12 focused packages** built on one shared staging kernel (`@alloykit/core`). Install the bundler plugin for Vite, esbuild, or Bun, toggle any built-in adapter individually, or plug in custom `AlloyKitAdapter[]` passes.",
        },
        {
          kind: "table",
          caption: "All 12 @alloykit/* packages shipped in v0.1.0",
          headers: ["Package", "Role"],
          rows: [
            [
              "`@alloykit/core`",
              "Shared compiler kernel: LLVM-style AIR Target Triples (`cloudflare-workerd-v8`, `oven-bun-jsc`, `nodejs-node-v8`, `mozilla-firefox-spidermonkey`, `oracle-graalvm-graaljs`, `generic-es-any`), `.akx` cross-module summaries, scope & purity analysis, batched slice evaluation, dead-code pruning, and `SourceMapPipeline` (ECMA-426 V3).",
            ],
            [
              "`@alloykit/ts`",
              "Default-on plain-TypeScript optimizer: deforestation, const/enum lattice, Oxc/Rolldown/SWC/Bun AOT passes, 4,096-step fuel evaluator, and Flambda/TRMC/ReScript passes.",
            ],
            [
              "`@alloykit/comptime`",
              "Standalone zero-runtime `comptime(() => ...)` marker folded to static JS literals at bundle time and pruned completely.",
            ],
            [
              "`@alloykit/effect`",
              `Capability-guided Effect v4 lowering (\`effect@${BENCH_META.effectVersion}\`): diamond \`Layer\` memoization, \`ManagedRuntime\`, \`Schema.decodeUnknownEffect\`, and fiber-free Tier 1 erasure.`,
            ],
            [
              "`@alloykit/schema`",
              "Zero-eval AOT schema compiler for Zod v4/v3, Valibot v1, ArkType v2, Yup v1, Standard Schema v1 (`~standard`), file-wide `SharedEmitRegistry` dedup, and static `toJSONSchema` folding.",
            ],
            [
              "`@alloykit/hono`",
              `Standalone Hono v5 (\`hono@${BENCH_META.honoVersion}\`) route/context lowering plus 3-way Hono ⋈ Effect ⋈ Schema and \`sValidator\`/\`zValidator\`/\`vValidator\` fusion.`,
            ],
            [
              "`@alloykit/drizzle`",
              `Static Drizzle ORM (\`drizzle-orm@${BENCH_META.drizzleVersion}\`) SQLite/D1/Postgres compilation into constant parameterized SQL + monomorphic row hydrators.`,
            ],
            [
              "`@alloykit/xstate`",
              `XState v5 (\`xstate@${BENCH_META.xstateVersion}\`) hierarchical statechart lowering into flat integer-tagged \`switch\` FSMs.`,
            ],
            [
              "`@alloykit/trpc`",
              `tRPC v11 (\`@trpc/server@${BENCH_META.trpcVersion}\`) nested router, middleware, and \`.input()\`/\`.output()\` schema fusion into O(1) \`switch\` Worker handlers.`,
            ],
            [
              "`@alloykit/vite`",
              "One-line Vite / Rolldown plugin (Cloudflare Workers `@cloudflare/vite-plugin` compatible) with pre-staging fold & chained `.js.map` emission.",
            ],
            [
              "`@alloykit/esbuild`",
              "esbuild plugin running the full multi-adapter pipeline with chained Source Map V3 output.",
            ],
            [
              "`@alloykit/bun`",
              "`Bun.build` plugin with full adapter composition, `OptimizePreset`, and chained `.js.map` support.",
            ],
          ],
        },
        {
          kind: "code",
          lang: "ts",
          caption: "vite.config.ts — one line enables plain TS + all 6 library adapters",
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
      heading: "7 library adapters and 4 ecosystem interop bridges",
      blocks: [
        {
          kind: "p",
          text: "All 6 library staging adapters compose in one pipeline alongside `@alloykit/ts` and ship with **4 cross-library interop bridges** so frameworks and validators disappear together:",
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
          text: "Aggressive AOT optimization should never break stack traces or debugger stepping. AlloyKit 0.1.0 ships an **ECMA-426 Source Map V3** `SourceMapPipeline` in `@alloykit/core` that composes VLQ mappings across every active adapter and chains straight into Vite, esbuild, and Bun `.js.map` outputs.",
        },
        {
          kind: "bullets",
          items: [
            "**Lossless original source recovery:** Every emitted `.js.map` embeds `sourcesContent` so `recoverOriginalSource(mapJson)` reconstructs your exact pre-optimization TypeScript byte-for-byte.",
            "**Position lookup API:** `@alloykit/core` exports `lookupOriginalPosition(map, line, col)` and `composeSourceMaps(prev, next)` for tooling and stack-trace symbolication.",
            "**Live in the Playground:** Open the `.map` tab in the [browser playground](/play) to inspect the chained V3 source map and lossless recovery verification on every edit.",
          ],
        },
        {
          kind: "code",
          lang: "ts",
          caption: "Recovering original TypeScript and mapping compiled positions",
          code: `import { lookupOriginalPosition, recoverOriginalSource } from "@alloykit/core";
import { transformTsSource } from "@alloykit/ts/compiler";

const res = await transformTsSource(source, "src/worker.ts", { sourcemap: true });
const original = recoverOriginalSource(JSON.stringify(res.map));
const pos = lookupOriginalPosition(res.map, /* compiledLine */ 4, /* compiledCol */ 2);`,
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
          text: "**Lean 4 and Spock run strictly offline inside AlloyKit's own repository** to prove our compiler's rewrite rules and catch subtle JS semantic bugs before release. Your builds run **only pure TypeScript inside Vite, esbuild, or Bun** with zero Lean, SMT, or native binary dependencies.",
        },
        {
          kind: "p",
          text: "Across **9 adversarial formal audits**, we caught and fixed **119 compiler edge-case bugs** pre-release (68 formal-audit root causes + 51 cross-adapter bug-hunt fixes covering TDZ ordering, sparse arrays, getter side effects, closure capture in loops, `Object.prototype` shadowing, non-empty `finally` blocks, pre-await drop liveness, and more) and validated the compiler end-to-end on real production Cloudflare Workers:",
        },
        {
          kind: "table",
          caption: "AlloyKit v0.1.0 verification & production validation corpus",
          headers: ["Layer", "Coverage", "Status"],
          rows: [
            [
              "**Lean 4.36.0** (offline proofs)",
              "12 modules · 5,413 LOC · 158 theorems + 14 non-vacuity witnesses",
              "`0 sorry` · `0 axiom` · `0 native_decide`",
            ],
            [
              "**Spock v0.15.0** (dual-semantics)",
              "67 executable `obs_equiv` specs · 251 models",
              "**251 / 251 passing**",
            ],
            [
              "**Local differential & fuzz oracles**",
              "95 test suites across all 12 packages",
              "**2,812 / 2,812 assertions**",
            ],
            [
              "**Upstream Effect & Hono suites**",
              "`effect@4.2.1` (1,379) + 3 Effect libs (2,754) + `hono@5.0.0` (619)",
              "**4,752 / 4,752 passing** (7,564 core checks)",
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
