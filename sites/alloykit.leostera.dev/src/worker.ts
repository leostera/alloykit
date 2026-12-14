import { Hono } from "hono";
import { resolveChangelog } from "./changelog/index.ts";
import {
  BENCH_META,
  BUNDLE_METRICS,
  formatRatio,
  formatValue,
  RUNTIME_BENCHMARKS,
} from "./benchmarks.ts";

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

export const onboarding = [
  "# AlloyKit — Keep the library. Delete the runtime.",
  "",
  "AlloyKit is a native Rust post-bundle optimizing compiler (alloyc, 23 Cargo crates, shipping as",
  "@alloykit/alloyc CLI + in-process N-API addon) for TypeScript and its libraries. It runs as a",
  "single whole-program post-bundle pass across 5 drop-in bundler integrations (@alloykit/vite,",
  "@alloykit/esbuild, @alloykit/bun, @alloykit/rolldown, @alloykit/wrangler) with 12 framework-isolated",
  "adapters (Hono v5, Schema [Zod v3/v4, Valibot v1.6+, ArkType v2/v3, Yup v1], Effect v3/v4, tRPC v11,",
  "Drizzle ORM, XState v5, React, Vue, Svelte, Solid, Angular, Next.js), pure-Rust StaticZodEnv &",
  "StaticValibotEnv extraction, framework-agnostic AIR + JS codegen, OptimizePreset (size|balanced|speed),",
  "4-engine LLVM-style TTI targets (workerd, v8, jsc, bun), and a 14-stage 9-compiler generic MIR/AST",
  "pipeline (deforest, egraph, sccp, devirt, dispatch, specialize, contify, uncurry, cse, licm, sroa,",
  "trmc, buffer_reclaim, fn_merge) + chained ECMA-426 Source Maps V3.",
  "",
  "- Zero changes to your application code; zero eval or new Function (CSP-safe for workerd).",
  "- 44.1x faster compile speed: 9-bundle corpus cut from 7,919.5 ms -> 179.49 ms",
  "  (hono-big-2.4mb: 7,351 ms -> 48.04 ms, 153x faster; Hono+Valibot Worker: 944 ms -> 100.3 ms, 9.4x).",
  "- Production builds only by default (dev and tests keep native diagnostics).",
  "- Note: Lean 4 & Spock run strictly offline in AlloyKit's own repo to verify our compiler's rewrite rules —",
  "  user builds run only the prebuilt @alloykit/alloyc binary/N-API addon with zero Lean dependency.",
  "- Verified across 196 proved Lean 4 theorems/lemmas (0 sorry, 12 modules), 72/72 Spock specs",
  "  (304/304 models including Formal Audit #14), 23 Rust workspace crates, 17,974/17,974 external",
  "  upstream frontend oracle tests (11 suites across 5 frameworks), 619/619 upstream hono@5.0.0 tests,",
  "  2,850+ real Cloudflare Workflows workerd tests across 22 Vite 8 Workers, and 0 Semguard errors across 154 rules.",
  "",
  "## 1. Install",
  "",
  "Pick the plugin for your bundler (or use @alloykit/alloyc CLI directly):",
  "",
  "```sh",
  "bun add -D @alloykit/vite",
  "# or: @alloykit/esbuild, @alloykit/bun, @alloykit/rolldown, @alloykit/wrangler, @alloykit/alloyc",
  "```",
  "",
  "## 2. Add 1 line to your bundler config",
  "",
  "### Vite (including Cloudflare Workers with @cloudflare/vite-plugin)",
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
  "### Rolldown / esbuild / Bun.build / Wrangler / CLI",
  "",
  "```ts",
  'import { alloykitRolldown } from "@alloykit/rolldown";',
  'import { alloykitEsbuild } from "@alloykit/esbuild";',
  'import { alloykitBun } from "@alloykit/bun";',
  "",
  "// Rolldown: plugins: [alloykitRolldown()]",
  "// esbuild:  plugins: [alloykitEsbuild()]",
  "// Bun:      plugins: [alloykitBun()]",
  '// Wrangler: "build": { "command": "alloykit-wrangler" }',
  "// CLI:      npx alloyc dist/worker.js --target cloudflare-workerd-v8 --optimize balanced --explain",
  "```",
  "",
  "## 2b. Fresh Rust alloyc workerd (V8) E2E (hono@5.0.0 + zod@4.6.7) & JSG primitives",
  "",
  ...honoZodLines,
  "",
  `## 3. Verified workerd (V8) impact on effect@${BENCH_META.effectVersion}`,
  "",
  ...workerdLines,
  "",
  `## 4. Verified workerd (V8) impact on hono@${BENCH_META.honoVersion} + effect@${BENCH_META.effectVersion}`,
  "",
  ...honoLines,
  "",
  `## 5. Verified workerd (V8) impact on drizzle-orm@${BENCH_META.drizzleVersion}`,
  "",
  ...drizzleLines,
  "",
  `## 6. Verified workerd (V8) impact on xstate@${BENCH_META.xstateVersion}`,
  "",
  ...xstateLines,
  "",
  `## 7. Verified workerd (V8) impact on @trpc/server@${BENCH_META.trpcVersion}`,
  "",
  ...trpcLines,
  "",
  "## 8. Technical papers & repository",
  "",
  "- Benchmarks: https://alloykit.leostera.dev/benchmarks",
  "- Correctness: https://alloykit.leostera.dev/correctness",
  "- Playground: https://alloykit.leostera.dev/play",
  "- Changelog: https://alloykit.leostera.dev/changelog",
  "- Research: https://alloykit.leostera.dev/research",
  "- Paper: https://alloykit.leostera.dev/paper.pdf",
  "- Repository: https://github.com/leostera/alloykit",
  "",
].join("\n");

const app = new Hono<{ Bindings: { ASSETS: { fetch: typeof fetch } } }>();

app.get("/llms.txt", (c) => {
  c.header("Cache-Control", "public, max-age=300");
  c.header("X-Content-Type-Options", "nosniff");
  return c.text(onboarding);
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
}

const PAGE_OG_META: Record<string, PageOgMeta> = {
  "/benchmarks": {
    title: "Benchmarks — AlloyKit",
    description:
      "Verified bundle, throughput, memory, and cold-boot benchmarks across 27 real apps and libraries on Cloudflare workerd, Node v26, Bun, Apple JSC, and Chromium — with zero code changes.",
    url: "https://alloykit.leostera.dev/benchmarks",
    image: "https://alloykit.leostera.dev/og-benchmarks.png",
  },
  "/correctness": {
    title: "Correctness — AlloyKit",
    description:
      "25,841 passing checks with 0 regressions across 5 methodologies: upstream test suites, differential oracles & fuzzing, real open-source apps, production edge verification, and Spock + Lean 4 proofs.",
    url: "https://alloykit.leostera.dev/correctness",
    image: "https://alloykit.leostera.dev/og-correctness.png",
  },
  "/play": {
    title: "Live Playground — AlloyKit",
    description: "Try AlloyKit live on your own TypeScript code right in the browser.",
    url: "https://alloykit.leostera.dev/play",
    image: "https://alloykit.leostera.dev/og-play.png",
  },
  "/try": {
    title: "Live Playground — AlloyKit",
    description: "Try AlloyKit live on your own TypeScript code right in the browser.",
    url: "https://alloykit.leostera.dev/play",
    image: "https://alloykit.leostera.dev/og-play.png",
  },
  "/research": {
    title: "Research & Proofs — AlloyKit",
    description:
      "Technical papers and formal verification behind AlloyKit's optimizing TypeScript compiler.",
    url: "https://alloykit.leostera.dev/research",
    image: "https://alloykit.leostera.dev/og-research.png",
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
