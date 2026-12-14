import { Hono } from "hono";
import rawCorrectness from "../../../bench/results/correctness.json";
import rawMatrix from "../../../bench/results/matrix.json";
import { resolveChangelog } from "./changelog/index.ts";
import {
  BENCH_META,
  BUNDLE_METRICS,
  formatRatio,
  formatValue,
  RUNTIME_BENCHMARKS,
} from "./benchmarks.ts";
import { RESEARCH_PAPERS } from "./research.ts";

const wd = RUNTIME_BENCHMARKS.workerd;
const hono = RUNTIME_BENCHMARKS.hono;
const honoZod = RUNTIME_BENCHMARKS.honoZod;
const drizzle = RUNTIME_BENCHMARKS.drizzle;
const xstate = RUNTIME_BENCHMARKS.xstate;
const trpc = RUNTIME_BENCHMARKS.trpc;
const honoZodLines = [...honoZod.bundle, ...honoZod.memory, ...honoZod.latency].map(
  (m) =>
    `- ${m.label}: ${formatValue(m.native, m.unit)} -> ${formatValue(m.compiled, m.unit)} (${formatRatio(m.ratio, m.verb)})`,
);
const workerdLines = [...BUNDLE_METRICS, ...wd.memory, ...wd.latency].map(
  (m) =>
    `- ${m.label}: ${formatValue(m.native, m.unit)} -> ${formatValue(m.compiled, m.unit)} (${formatRatio(m.ratio, m.verb)})`,
);
const honoLines = [...hono.bundle, ...hono.memory, ...hono.latency.slice(0, 3)].map(
  (m) =>
    `- ${m.label}: ${formatValue(m.native, m.unit)} -> ${formatValue(m.compiled, m.unit)} (${formatRatio(m.ratio, m.verb)})`,
);
const drizzleLines = [...drizzle.bundle, ...drizzle.memory, ...drizzle.latency.slice(0, 3)].map(
  (m) =>
    `- ${m.label}: ${formatValue(m.native, m.unit)} -> ${formatValue(m.compiled, m.unit)} (${formatRatio(m.ratio, m.verb)})`,
);
const xstateLines = [...xstate.bundle, ...xstate.memory, ...xstate.latency].map(
  (m) =>
    `- ${m.label}: ${formatValue(m.native, m.unit)} -> ${formatValue(m.compiled, m.unit)} (${formatRatio(m.ratio, m.verb)})`,
);
const trpcLines = [...trpc.bundle, ...trpc.memory, ...trpc.latency.slice(0, 3)].map(
  (m) =>
    `- ${m.label}: ${formatValue(m.native, m.unit)} -> ${formatValue(m.compiled, m.unit)} (${formatRatio(m.ratio, m.verb)})`,
);

const matrixAppsLines = rawMatrix.suts.slice(0, 10).map((sut) => {
  const firstRt = Object.entries(sut.runtimes)[0] as
    | [string, { bundle?: { headline: string }; speed?: { headline: string } }]
    | undefined;
  const stats = firstRt
    ? [
        firstRt[1].bundle ? `bundle ${firstRt[1].bundle.headline}` : null,
        firstRt[1].speed ? `speed ${firstRt[1].speed.headline}` : null,
      ]
        .filter(Boolean)
        .join(", ")
    : "";
  return `- ${sut.name} (${sut.summary})${stats ? `: ${stats}` : ""} — https://alloykit.leostera.dev/benchmarks/${sut.slug}`;
});

const correctnessLines = rawCorrectness.suites.map(
  (suite) =>
    `- ${suite.name} (${suite.passed.toLocaleString("en-US")}/${suite.total.toLocaleString("en-US")} ${suite.unit}): ${suite.summary} — https://alloykit.leostera.dev/correctness/${suite.slug}`,
);

const researchLines = RESEARCH_PAPERS.map(
  (paper) =>
    `- ${paper.title} (https://alloykit.leostera.dev${paper.pdfUrl}): ${paper.description}`,
);

export const setupGuide = [
  "# AlloyKit Setup & Agent Installation Guide",
  "",
  "Follow these instructions to install and configure AlloyKit in an existing TypeScript or",
  "JavaScript project with zero application code changes.",
  "",
  "AlloyKit runs as a post-bundle optimizing compiler (powered by native Rust `alloyc` via an",
  "in-process N-API addon or bundled CLI binary). It runs on production builds only by default,",
  "emits chained Source Maps V3, uses zero `eval`/`new Function` (CSP- and `workerd`-safe), and",
  "falls back soundly whenever a construct is dynamic.",
  "",
  "## 1. Detect the project's package manager and bundler",
  "",
  "Inspect the repository root (and workspace packages if monorepo):",
  "- Package manager: check `bun.lock`/`bun.lockb` (`bun add -D`), `pnpm-lock.yaml` (`pnpm add -D`),",
  "  `yarn.lock` (`yarn add -D`), or `package-lock.json` (`npm i -D`).",
  "- Bundler:",
  "  - `vite.config.*` -> install `@alloykit/vite`",
  "  - `rolldown.config.*` -> install `@alloykit/rolldown`",
  "  - `esbuild` build script -> install `@alloykit/esbuild`",
  "  - `Bun.build(...)` script -> install `@alloykit/bun`",
  "  - `wrangler.toml` / `wrangler.jsonc` (without Vite) -> install `@alloykit/wrangler`",
  "  - Custom/other bundler -> install `@alloykit/alloyc` CLI",
  "- Optional compile-time evaluation helper: `@alloykit/comptime` (`bun add @alloykit/comptime`).",
  "",
  "## 2. Install the matching package",
  "",
  "```sh",
  "# Pick the one that matches the project's bundler:",
  "bun add -D @alloykit/vite",
  "# bun add -D @alloykit/esbuild",
  "# bun add -D @alloykit/bun",
  "# bun add -D @alloykit/rolldown",
  "# bun add -D @alloykit/wrangler",
  "# bun add -D @alloykit/alloyc",
  "```",
  "",
  "## 3. Add the plugin (1 line, zero app code changes)",
  "",
  "### Vite (including Cloudflare Workers with `@cloudflare/vite-plugin`)",
  "",
  "```ts",
  'import { defineConfig } from "vite";',
  'import { alloykit } from "@alloykit/vite";',
  "",
  "export default defineConfig({",
  "  plugins: [alloykit()],",
  "});",
  "```",
  "",
  "### esbuild",
  "",
  "```ts",
  'import * as esbuild from "esbuild";',
  'import { alloykit } from "@alloykit/esbuild";',
  "",
  "await esbuild.build({",
  '  entryPoints: ["src/index.ts"],',
  "  bundle: true,",
  '  format: "esm",',
  "  minify: true,",
  '  outfile: "dist/index.js",',
  "  plugins: [alloykit()],",
  "});",
  "```",
  "",
  "### Bun (`Bun.build`)",
  "",
  "```ts",
  'import { alloykit } from "@alloykit/bun";',
  "",
  "await Bun.build({",
  '  entrypoints: ["src/index.ts"],',
  '  outdir: "dist",',
  "  minify: true,",
  "  plugins: [alloykit()],",
  "});",
  "```",
  "",
  "### Rolldown",
  "",
  "```ts",
  'import { defineConfig } from "rolldown";',
  'import { alloykit } from "@alloykit/rolldown";',
  "",
  "export default defineConfig({",
  '  input: "src/index.ts",',
  "  plugins: [alloykit()],",
  "});",
  "```",
  "",
  "### Cloudflare Wrangler CLI",
  "",
  "Optimize an existing Wrangler `--outdir` or wrap `wrangler deploy`:",
  "",
  "```sh",
  "# Optimize a built worker output directory:",
  "npx alloykit-wrangler optimize --outdir dist",
  "",
  "# Or build, optimize, and deploy in one step:",
  "npx alloykit-wrangler deploy",
  "```",
  "",
  "### Standalone CLI (`@alloykit/alloyc`)",
  "",
  "```sh",
  "npx alloyc dist/worker.js -o dist/worker.opt.js --target cloudflare-workerd-v8 --explain",
  "```",
  "",
  "## 4. Verify build, size reduction, and runtime parity",
  "",
  "1. Run the project's production build command (e.g. `bun run build` / `npm run build`).",
  "2. Compare raw and gzipped output bundle size before and after enabling AlloyKit.",
  "3. Run the project's test suite and smoke-test key routes / endpoints to verify identical behavior.",
  "4. Optional: pass `--explain` to `alloyc` or pass `onDiagnostic` to your bundler plugin to inspect",
  "   which framework sites were compiled and which fell back soundly.",
  "",
  "## 5. Common plugin options",
  "",
  "- `target`: target runtime (`cloudflare-workerd-v8`, `nodejs-node-v8`, `oven-bun-jsc`, `google-chromium-v8`).",
  "- `minify`: minify output bundle (default `true`).",
  "- `frameworks`: enable framework specialization adapters (default `true`).",
  "- `tsOptimize`: enable generic TypeScript/JS MIR optimization passes (default `true`).",
  "- `sourcemap`: chain Source Maps V3 when the bundler emits source maps (default `true`).",
  "- `onUnsupported`: `\"fallback\"` (default, safe) or `\"error\"` (strict CI mode).",
  "",
  "## Links",
  "",
  "- Full site overview (plaintext): https://alloykit.leostera.dev/llms.txt",
  "- Website: https://alloykit.leostera.dev",
  "- Benchmarks: https://alloykit.leostera.dev/benchmarks",
  "- Correctness: https://alloykit.leostera.dev/correctness",
  "- Browser Playground: https://alloykit.leostera.dev/play",
  "- GitHub: https://github.com/leostera/alloykit",
  "",
].join("\n");

export const llmsTxt = [
  "# AlloyKit — Make your bundles faster, smaller, leaner for free.",
  "",
  "> AlloyKit is a post-bundle optimizing compiler for TypeScript and its ecosystem. It compiles",
  "> your already-bundled JavaScript in a single native Rust pass (`alloyc`), making bundles up to",
  "> Averaging 52% smaller bundles, 2.2x faster execution, 54% less memory, and 2.8x faster cold boot across 5 real upstream Cloudflare Worker apps — with zero code changes.",
  "",
  "## Pages & Links",
  "",
  "- Home: https://alloykit.leostera.dev/",
  "- Setup & Agent Installation Guide: https://alloykit.leostera.dev/setup.md",
  "- Benchmarks (10 real upstream apps across workerd, Node, Bun, and Chromium): https://alloykit.leostera.dev/benchmarks",
  "- Correctness (25,841 passing checks, 0 regressions): https://alloykit.leostera.dev/correctness",
  "- Live Browser Playground (WASM): https://alloykit.leostera.dev/play",
  "- Changelog: https://alloykit.leostera.dev/changelog",
  "- v0.1 Release Notes: https://alloykit.leostera.dev/changelog/v0.1",
  "- Research & Formal Verification: https://alloykit.leostera.dev/research",
  "- Flagship Technical Paper (PDF): https://alloykit.leostera.dev/paper.pdf",
  "- GitHub Repository: https://github.com/leostera/alloykit",
  "",
  "## Packages",
  "",
  "For step-by-step installation and bundler setup, see https://alloykit.leostera.dev/setup.md.",
  "",
  "- `@alloykit/vite` — Vite plugin (including `@cloudflare/vite-plugin`)",
  "- `@alloykit/esbuild` — esbuild plugin",
  "- `@alloykit/bun` — `Bun.build` plugin",
  "- `@alloykit/rolldown` — Rolldown / Rollup-compatible plugin",
  "- `@alloykit/wrangler` — Cloudflare Wrangler post-bundle optimizer & deploy wrapper",
  "- `@alloykit/alloyc` — Native Rust CLI and in-process N-API compiler",
  "- `@alloykit/comptime` — Optional compile-time evaluation helper",
  "",
  "## How AlloyKit Works",
  "",
  "1. **Bundle normally** with Vite, esbuild, Bun, Rolldown, or Wrangler — zero changes to your source code.",
  "2. **Whole-program analysis & specialization** across framework layers (Hono, Zod, Valibot, ArkType, Yup,",
  "   Effect, tRPC, Drizzle ORM, XState, React, Vue, Svelte, Solid, Angular, Next.js) plus generic TypeScript",
  "   optimization passes (loop fusion, deforestation, e-graph rewriting, SCCP, inlining, devirtualization, SROA).",
  "3. **Dead runtime erasure** removes unused router tables, schema AST builders, and interpreter overhead.",
  "4. **Lean, CSP-safe output** with chained Source Maps V3 (zero `eval` or `new Function`).",
  "",
  "## Benchmarks Overview",
  "",
  `Full interactive matrix (${rawMatrix.suts.length} systems across ${rawMatrix.runtimes.length} runtimes: workerd, Node v26, Bun 1.4.5, Apple JSC, Chromium):`,
  "https://alloykit.leostera.dev/benchmarks",
  "",
  "### Highlighted systems",
  "",
  ...matrixAppsLines,
  "",
  "### Detailed workerd (V8) stack measurements",
  "",
  "#### Hono + Zod Worker E2E",
  ...honoZodLines,
  "",
  `#### effect@${BENCH_META.effectVersion}`,
  ...workerdLines,
  "",
  `#### hono@${BENCH_META.honoVersion} + effect@${BENCH_META.effectVersion}`,
  ...honoLines,
  "",
  `#### drizzle-orm@${BENCH_META.drizzleVersion}`,
  ...drizzleLines,
  "",
  `#### xstate@${BENCH_META.xstateVersion}`,
  ...xstateLines,
  "",
  `#### @trpc/server@${BENCH_META.trpcVersion}`,
  ...trpcLines,
  "",
  "## Correctness & Verification",
  "",
  `Summary: ${rawCorrectness.totals.suites} suites, ${rawCorrectness.totals.passingChecks.toLocaleString("en-US")} passing checks, ${rawCorrectness.totals.regressions} regressions across 5 methodologies (Upstream Suites, Differential & Fuzz, Real Apps, Production Edge, and Spock + Lean 4 Formal Proofs).`,
  "Full matrix: https://alloykit.leostera.dev/correctness",
  "",
  ...correctnessLines,
  "",
  "## Research Papers",
  "",
  "All papers and BibTeX citations: https://alloykit.leostera.dev/research",
  "",
  ...researchLines,
  "",
].join("\n");

/** @deprecated Kept as alias for `setupGuide` for compatibility. */
export const onboarding = setupGuide;

const app = new Hono<{ Bindings: { ASSETS: { fetch: typeof fetch } } }>();

app.get("/llms.txt", (c) => {
  c.header("Cache-Control", "public, max-age=300");
  c.header("X-Content-Type-Options", "nosniff");
  return c.text(llmsTxt);
});

app.get("/setup.md", (c) => {
  return new Response(setupGuide, {
    status: 200,
    headers: {
      "content-type": "text/markdown; charset=utf-8",
      "cache-control": "public, max-age=300",
      "x-content-type-options": "nosniff",
    },
  });
});

app.all("/changelog*", (c) => {
  const { pathname } = new URL(c.req.url);
  const page = resolveChangelog(pathname);
  if (!page) return c.env.ASSETS.fetch(c.req.raw);
  if (c.req.method !== "GET" && c.req.method !== "HEAD") {
    return new Response("Method not allowed", {
      status: 405,
      headers: { allow: "GET, HEAD" },
    });
  }
  if (page.redirect) {
    return new Response(null, {
      status: page.status,
      headers: { location: page.redirect },
    });
  }
  return new Response(c.req.method === "HEAD" ? null : (page.html ?? ""), {
    status: page.status,
    headers: {
      "content-type": "text/html; charset=utf-8",
      "cache-control": "public, max-age=300",
      "x-content-type-options": "nosniff",
      "referrer-policy": "strict-origin-when-cross-origin",
    },
  });
});

interface PageOgMeta {
  readonly title: string;
  readonly description: string;
  readonly url: string;
  readonly image: string;
  readonly imageAlt: string;
}

const PAGE_OG_META: Record<string, PageOgMeta> = {
  "/benchmarks": {
    title: "Benchmarks — AlloyKit",
    description:
      "Verified bundle, throughput, memory, and cold-boot benchmarks across 10 real upstream open-source apps on Cloudflare workerd, Node v26, Bun, and Chromium — with zero code changes.",
    url: "https://alloykit.leostera.dev/benchmarks",
    image: "https://alloykit.leostera.dev/og-v2/benchmarks.png",
    imageAlt:
      "A smiling rainbow triangle with speed lines and little stars above Benchmarks — Bundle size, speed, and memory by runtime. alloykit.leostera.dev/benchmarks",
  },
  "/correctness": {
    title: "Correctness — AlloyKit",
    description:
      "25,841 passing checks with 0 regressions across 5 methodologies: upstream test suites, differential oracles & fuzzing, real open-source apps, production edge verification, and Spock + Lean 4 proofs.",
    url: "https://alloykit.leostera.dev/correctness",
    image: "https://alloykit.leostera.dev/og-v2/correctness.png",
    imageAlt:
      "A smiling rainbow triangle with a green check mark and little stars above Correctness — How we test the compiler. alloykit.leostera.dev/correctness",
  },
  "/play": {
    title: "Live Playground — AlloyKit",
    description: "Try AlloyKit live on your own TypeScript code right in the browser.",
    url: "https://alloykit.leostera.dev/play",
    image: "https://alloykit.leostera.dev/og-v2/play.png",
    imageAlt:
      "A smiling rainbow triangle with angle brackets and little stars above Playground — Try AlloyKit in your browser. alloykit.leostera.dev/play",
  },
  "/try": {
    title: "Live Playground — AlloyKit",
    description: "Try AlloyKit live on your own TypeScript code right in the browser.",
    url: "https://alloykit.leostera.dev/play",
    image: "https://alloykit.leostera.dev/og-v2/play.png",
    imageAlt:
      "A smiling rainbow triangle with angle brackets and little stars above Playground — Try AlloyKit in your browser. alloykit.leostera.dev/play",
  },
  "/research": {
    title: "Research & Proofs — AlloyKit",
    description:
      "Technical papers and formal verification behind AlloyKit's optimizing TypeScript compiler.",
    url: "https://alloykit.leostera.dev/research",
    image: "https://alloykit.leostera.dev/og-v2/research.png",
    imageAlt:
      "A smiling rainbow triangle with round glasses and little stars above Research — Papers and proofs behind AlloyKit. alloykit.leostera.dev/research",
  },
};

function rewriteHtmlOg(html: string, meta: PageOgMeta): string {
  return html
    .replace(/<title>[^<]*<\/title>/, `<title>${meta.title}</title>`)
    .replace(
      /<meta\s+name="description"\s+content="[^"]*"\s*\/>/,
      `<meta name="description" content="${meta.description}" />`,
    )
    .replace(
      /<meta\s+property="og:url"\s+content="[^"]*"\s*\/>/,
      `<meta property="og:url" content="${meta.url}" />`,
    )
    .replace(
      /<meta\s+property="og:title"\s+content="[^"]*"\s*\/>/,
      `<meta property="og:title" content="${meta.title}" />`,
    )
    .replace(
      /<meta\s+property="og:description"\s+content="[^"]*"\s*\/>/,
      `<meta property="og:description" content="${meta.description}" />`,
    )
    .replace(
      /<meta\s+property="og:image"\s+content="[^"]*"\s*\/>/,
      `<meta property="og:image" content="${meta.image}" />`,
    )
    .replace(
      /<meta\s+property="og:image:alt"\s+content="[^"]*"\s*\/>/,
      `<meta property="og:image:alt" content="${meta.imageAlt}" />`,
    )
    .replace(
      /<meta\s+name="twitter:title"\s+content="[^"]*"\s*\/>/,
      `<meta name="twitter:title" content="${meta.title}" />`,
    )
    .replace(
      /<meta\s+name="twitter:description"\s+content="[^"]*"\s*\/>/,
      `<meta name="twitter:description" content="${meta.description}" />`,
    )
    .replace(
      /<meta\s+name="twitter:image"\s+content="[^"]*"\s*\/>/,
      `<meta name="twitter:image" content="${meta.image}" />`,
    )
    .replace(
      /<meta\s+name="twitter:image:alt"\s+content="[^"]*"\s*\/>/,
      `<meta name="twitter:image:alt" content="${meta.imageAlt}" />`,
    );
}

app.all("*", async (c) => {
  const res = await c.env.ASSETS.fetch(c.req.raw);
  const { pathname } = new URL(c.req.url);
  const normalized = pathname.length > 1 && pathname.endsWith("/") ? pathname.slice(0, -1) : pathname;
  const baseMeta =
    PAGE_OG_META[normalized] ??
    (normalized.startsWith("/benchmarks/")
      ? PAGE_OG_META["/benchmarks"]
      : normalized.startsWith("/correctness/")
        ? PAGE_OG_META["/correctness"]
        : undefined);
  const meta = baseMeta
    ? {
        ...baseMeta,
        url:
          normalized.startsWith("/benchmarks/") || normalized.startsWith("/correctness/")
            ? `https://alloykit.leostera.dev${normalized}`
            : baseMeta.url,
      }
    : undefined;
  const contentType = res.headers.get("content-type") ?? "";
  if (meta && contentType.includes("text/html") && c.req.method === "GET") {
    const html = await res.text();
    const headers = new Headers(res.headers);
    headers.delete("content-length");
    return new Response(rewriteHtmlOg(html, meta), {
      status: res.status,
      headers,
    });
  }
  return res;
});

export default app;
