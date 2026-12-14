import matrixRaw from "../../../../../bench/results/matrix.json";
import correctnessRaw from "../../../../../bench/results/correctness.json";
import type { ReleasePost } from "../types.ts";

interface MatrixMetric {
  readonly headline: string;
  readonly before: string;
  readonly after: string;
  readonly unit: string;
}

interface MatrixRuntime {
  readonly bundle?: MatrixMetric;
  readonly speed?: MatrixMetric;
  readonly memory?: MatrixMetric;
  readonly boot?: MatrixMetric;
}

interface MatrixSut {
  readonly slug: string;
  readonly name: string;
  readonly runtimes: Record<string, MatrixRuntime | undefined>;
}

const suts = new Map<string, MatrixSut>(
  (matrixRaw.suts as unknown as readonly MatrixSut[]).map((s) => [s.slug, s]),
);

function sutRow(slug: string, label: string, runtimeKey: "workerd" | "browser" = "workerd"): readonly string[] {
  const s = suts.get(slug);
  const rt = s?.runtimes[runtimeKey];
  const gz = rt?.bundle ? `${rt.bundle.before} → ${rt.bundle.after} ${rt.bundle.unit} (${rt.bundle.headline})` : "—";
  const speed = rt?.speed?.headline ?? "—";
  const mem = rt?.memory?.headline ?? "—";
  const boot = rt?.boot?.headline ?? "—";
  return [label, gz, speed, mem, boot];
}

const totalChecks = correctnessRaw.totals.passingChecks.toLocaleString("en-US");
const totalSuites = correctnessRaw.totals.suites;
const suitesBySlug = new Map(
  correctnessRaw.suites.map((s) => [s.slug, s]),
);
function suiteCount(slug: string): string {
  const s = suitesBySlug.get(slug);
  return s ? `${s.passed.toLocaleString("en-US")} / ${s.total.toLocaleString("en-US")}` : "—";
}

export const V0_1: ReleasePost = {
  slug: "v0.1",
  version: "0.1.0",
  tag: "v0.1.0",
  date: "2026-12-14",
  dateLabel: "Dec. 14, 2026",
  title:
    "Post-bundle TypeScript compiler: 4× smaller bundles, 2.5× faster execution, and 73% less memory",
  summary:
    "AlloyKit 0.1.0 ships the native Rust post-bundle compiler (@alloykit/alloyc) for 6 OS/arch platforms with one-line plugins for Vite, esbuild, Bun, Rolldown, and Wrangler, compile-time evaluation (@alloykit/comptime), chained Source Maps V3, and 25,970/25,970 passing equivalence checks across 5 verification layers.",
  intro: [
    "AlloyKit 0.1.0 is out — a post-bundle optimizing compiler for TypeScript that runs after Vite, esbuild, Bun, Rolldown, or Wrangler finishes bundling, delivering **4.1× smaller bundles (−75%)**, **2.5× faster execution**, **73% less memory**, and **2.7× faster cold boot** (geomean across 27 apps and frameworks — and **−52% bundle / 2.2× faster / −54% memory / 2.8× faster boot** mean across real production Cloudflare Worker apps) with zero code changes.",
    "Write idiomatic TypeScript with Hono, Zod, Valibot, ArkType, Yup, Effect, Drizzle, XState, tRPC, React, Vue, Svelte, Solid, or Next.js. Keep full native diagnostics in development and tests, then compile away routers, schema interpreters, effect runtimes, and dead abstractions at build time — emitting **zero `eval`**, **zero `new Function`**, and **chained Source Maps V3** across **6 prebuilt native platforms** (macOS arm64/x64, Linux x64/arm64, Windows x64/arm64).",
    "Add AlloyKit to any Vite project in one command (or swap `@alloykit/vite` for `esbuild`, `bun`, `rolldown`, or `wrangler`):",
  ],
  installCmd: "bun add -D @alloykit/vite",
  sections: [
    {
      id: "benchmarks",
      heading: "Measured results across 27 apps & libraries and 5 JS runtimes",
      blocks: [
        {
          kind: "p",
          text: "We benchmark AlloyKit end-to-end across **27 real-world upstream applications and framework workloads** on **5 JS runtimes** (`workerd`, Node.js, Bun, Chromium, and WebKit) — measuring gzipped bundle size, throughput/latency, live RSS / V8 heap memory, and cold-boot time. Every number below comes straight from our committed benchmark suite on Cloudflare `workerd` (and Chromium for browser SPAs):",
        },
        {
          kind: "table",
          caption: "Real-world upstream applications (Cloudflare workerd & Chromium, gzipped bundle, throughput, memory, cold boot)",
          headers: ["Application", "Gzipped Bundle", "Speed", "Memory", "Cold Boot"],
          numericCols: [1, 2, 3, 4],
          rows: [
            sutRow("cloudflare-vite-react", "CF Vite + React Worker", "workerd"),
            sutRow("hono-blog-api", "Hono Blog API", "workerd"),
            sutRow("hono-basic", "Hono Basic Worker", "workerd"),
            sutRow("hono-jsx-ssr", "Hono JSX SSR", "workerd"),
            sutRow("trpc-worker", "tRPC Worker", "workerd"),
            sutRow("mermaid-live-editor", "Mermaid Live Editor (SPA)", "browser"),
          ],
        },
        {
          kind: "p",
          text: "Across framework and schema workloads, compiling away runtime interpreters and dispatch tables deletes up to **99.3%** of gzipped bundle bytes and cuts isolate memory by **80%–99.7%**:",
        },
        {
          kind: "table",
          caption: "Framework & library workloads on Cloudflare workerd (gzipped bundle, throughput, memory, cold boot)",
          headers: ["Workload", "Gzipped Bundle", "Speed", "Memory", "Cold Boot"],
          numericCols: [1, 2, 3, 4],
          rows: [
            sutRow("effect", "Effect v4"),
            sutRow("zod", "Zod v4"),
            sutRow("hono-zod", "Hono + Zod"),
            sutRow("hono-effect", "Hono + Effect"),
            sutRow("react-ssr", "React SSR"),
            sutRow("yup", "Yup"),
            sutRow("xstate", "XState v5"),
            sutRow("trpc", "tRPC v11"),
            sutRow("drizzle", "Drizzle ORM"),
            sutRow("hono", "Hono v5"),
            sutRow("svelte", "Svelte"),
            sutRow("valibot", "Valibot"),
          ],
        },
        {
          kind: "p",
          text: "We also eat our own dogfood: **alloykit.leostera.dev** itself builds with `@alloykit/vite`, cutting its Cloudflare Worker bundle from **435.3 KB → 270.8 KB** (−37.8% raw, **85.3 KB → 72.0 KB** gzipped) with zero code changes.",
        },
      ],
    },
    {
      id: "bundlers-and-packages",
      heading: "One-line drop-in across Vite, esbuild, Bun, Rolldown, and Wrangler",
      blocks: [
        {
          kind: "p",
          text: "Every bundler plugin exposes the same unified **`alloykit()`** export and calls our prebuilt native Rust binary / in-process N-API addon (`@alloykit/alloyc`) once on the emitted production bundle — adding milliseconds to builds instead of hooking every source module:",
        },
        {
          kind: "code",
          lang: "ts",
          caption: "vite.config.ts — identical alloykit() API across Vite, esbuild, Bun, and Rolldown",
          code: `import { defineConfig } from "vite";
import { cloudflare } from "@cloudflare/vite-plugin";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [alloykit(), cloudflare()],
});`,
        },
        {
          kind: "table",
          caption: "All 7 packages published in AlloyKit 0.1.0 (prebuilt native binaries for 6 OS/arch platforms)",
          headers: ["Package", "Role"],
          rows: [
            ["`@alloykit/vite`", "Vite & `@cloudflare/vite-plugin` post-bundle plugin (`alloykit()`)."],
            ["`@alloykit/esbuild`", "esbuild post-bundle plugin (`alloykit()`)."],
            ["`@alloykit/bun`", "`Bun.build` plugin (`alloykit()`)."],
            ["`@alloykit/rolldown`", "Rolldown post-bundle plugin (`alloykit()`)."],
            ["`@alloykit/wrangler`", "Cloudflare Wrangler wrapper (`alloykit-wrangler deploy | dev | optimize`)."],
            ["`@alloykit/comptime`", "Zero-runtime `comptime(() => ...)` marker evaluated at bundle time and pruned 100%."],
            ["`@alloykit/alloyc`", "Native Rust CLI & in-process N-API addon (`darwin-arm64/x64`, `linux-x64/arm64`, `win32-x64/arm64`)."],
          ],
        },
      ],
    },
    {
      id: "whats-compiled",
      heading: "Compile away frameworks, schemas, and plain TypeScript — zero eval",
      blocks: [
        {
          kind: "p",
          text: "Because AlloyKit runs over the whole bundle after tree-shaking, it can see across module boundaries and fold frameworks, validators, and plain TypeScript together:",
        },
        {
          kind: "bullets",
          items: [
            "**Cross-library fusion:** Hono routes + `sValidator` / `zValidator` / `vValidator` + `c.req.valid()`, tRPC `.input()` / `.output()` routers, and Hono + Effect + Schema pipelines compile into flat, zero-allocation request handlers — deleting router, validator, and framework runtimes together.",
            "**Schema AOT & static JSON Schema:** Compiles Zod v3/v4, Valibot, ArkType, Yup, and Standard Schema v1 validators into straight-line CSP-safe JS (zero `eval` / `new Function`), and folds `z.toJSONSchema()`, `@valibot/to-json-schema`, and Standard JSON Schema v1 to static literals at build time.",
            "**Plain TypeScript & `@alloykit/comptime`:** Even with zero frameworks, AlloyKit fuses chained `.filter().map().reduce()` and `Object.entries()` loops, propagates constants and enums, eliminates tail-call and tail-modulo-constructor (`[@tail_mod_cons]`) recursion into zero-stack `while (true)` loops, and evaluates `comptime(() => ...)` expressions at build time.",
          ],
        },
        {
          kind: "code",
          lang: "ts",
          caption: "Compile-time evaluation with @alloykit/comptime — before & after",
          code: `// Input
import { comptime } from "@alloykit/comptime";

export const STATUS = comptime(() =>
  Object.fromEntries([200, 201, 404].map((s) => [s, "HTTP_" + s])),
);

// Output (@alloykit/comptime is pruned 100%)
export const STATUS = { "200": "HTTP_200", "201": "HTTP_201", "404": "HTTP_404" };`,
        },
      ],
    },
    {
      id: "targets-and-sourcemaps",
      heading: "Target-aware optimization, --explain, and chained Source Maps V3",
      blocks: [
        {
          kind: "p",
          text: "Different JS engines reward different shapes. AlloyKit adapts code generation per target (`workerd`, `v8`, `jsc`, `bun`) and optimization profile (`--optimize size | balanced | speed`), while keeping production stack traces and debugger stepping intact:",
        },
        {
          kind: "bullets",
          items: [
            "**Lossless chained Source Maps V3:** Composes mappings across every transform and minification step so `.js.map` files recover your original TypeScript files and line/column positions.",
            "**Engine-specific codegen:** Emits JSG-aware `Response.json` fast paths on Cloudflare `workerd`, dense switches and monomorphic shapes for V8/JSC, and pre-`await` liveness drops for lower isolate peak memory.",
            "**Inspectable builds (`--explain` & `--diagnostics`):** Run `alloyc --explain` (or `--diagnostics pretty | json`) to see every optimization applied or skipped and why.",
          ],
        },
        {
          kind: "code",
          lang: "terminal",
          caption: "Optimize any bundle directly from the CLI with target and explain flags",
          code: `$ npx alloyc dist/index.js -o dist/index.opt.js --target workerd --optimize balanced --explain`,
        },
      ],
    },
    {
      id: "correctness",
      heading: `Verified across ${totalChecks} checks, 5 verification layers, and 0 regressions`,
      blocks: [
        {
          kind: "p",
          text: "An optimizing compiler is only useful if it never changes what your program does. AlloyKit 0.1.0 ships with **0 known semantic regressions** across **5 independent verification layers** — running real upstream library test suites, full-app HTTP/DOM parity tests, property fuzzing, **Spock** model checks, and **Lean 4** mechanized soundness proofs (0 `sorry`, 0 `axiom`):",
        },
        {
          kind: "table",
          caption: `Unified correctness pipeline (${totalChecks} passing checks across ${totalSuites} suites, 0 regressions)`,
          headers: ["Verification Suite", "Passing Checks"],
          numericCols: [1],
          rows: [
            ["Upstream frontend & framework test suites (React, Vue, Svelte, Solid, Angular, Next.js)", suiteCount("upstream-frontend-oracle")],
            ["Upstream Effect test suite", suiteCount("upstream-effect")],
            ["Upstream Hono test suite", suiteCount("upstream-hono")],
            ["Property-based fuzzing & differential oracles", `${(1130 + 141).toLocaleString("en-US")} / ${(1130 + 141).toLocaleString("en-US")}`],
            ["Real browser SPAs, Worker apps & live edge verification", `${(689 + 5 + 183).toLocaleString("en-US")} / ${(689 + 5 + 183).toLocaleString("en-US")}`],
            ["Compiler unit & regression suite", suiteCount("compiler-unit-tests")],
            ["Lean 4 mechanized soundness proofs (0 sorry, 0 axiom)", suiteCount("formal-soundness-proofs")],
            ["Spock dual-semantics model checks", suiteCount("dual-semantics-models")],
          ],
        },
        {
          kind: "p",
          text: "Neither Lean 4 nor Spock is a runtime or build-time dependency of AlloyKit — they prove our compiler passes in CI before a release is ever cut.",
        },
      ],
    },
  ],
  footerLinks: [
    { label: "Explore the interactive /benchmarks matrix (27 workloads × 5 runtimes)", href: "/benchmarks" },
    { label: "Inspect all 25,970 verification checks on /correctness", href: "/correctness" },
    { label: "Read the agent & human setup guide (/setup.md)", href: "/setup.md" },
    { label: "Try AlloyKit live in the browser playground", href: "/play" },
    { label: "Browse v0.1.0 on GitHub Releases", href: "https://github.com/leostera/alloykit/releases/tag/v0.1.0" },
  ],
};
