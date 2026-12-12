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
  "AlloyKit is a native Rust post-bundle optimizing compiler (alloyc, 17 Cargo crates, shipping as",
  "@alloykit/alloyc CLI + in-process N-API addon) for TypeScript and its libraries. It runs as a",
  "single whole-program post-bundle pass across 5 drop-in bundler integrations (@alloykit/vite,",
  "@alloykit/esbuild, @alloykit/bun, @alloykit/rolldown, @alloykit/wrangler) with 6 framework-isolated",
  "adapters (Hono v5, Schema [Zod v3/v4, Valibot v1, ArkType v2, Yup v1], Effect v3/v4, tRPC v11,",
  "Drizzle ORM across 9 drivers, XState v5), framework-agnostic AIR + JS codegen, 4 specialized engine",
  "targets (workerd, v8, jsc, bun), and 7 whole-program MIR passes (fuel_eval/@alloykit/comptime,",
  "const_fold, deforest, inline, trmc, licm, buffer_reclaim) + chained ECMA-426 Source Maps V3.",
  "",
  "- Zero changes to your application code; zero eval or new Function (CSP-safe for workerd).",
  "- 44.1x faster compile speed: 9-bundle corpus cut from 7,919.5 ms -> 179.49 ms",
  "  (hono-big-2.4mb: 7,351 ms -> 48.04 ms, 153x faster; Hono+Valibot Worker: 944 ms -> 100.3 ms, 9.4x).",
  "- Production builds only by default (dev and tests keep native diagnostics).",
  "- Note: Lean 4 & Spock run strictly offline in AlloyKit's own repo to verify our compiler's rewrite rules —",
  "  user builds run only the prebuilt @alloykit/alloyc binary/N-API addon with zero Lean dependency.",
  "- Verified across 184 proved Lean 4 theorems + 16 counterexample witnesses (0 sorry, 12 formal audits),",
  "  69/69 Spock specs (271/271 models verified in 0.19s), 176/176 Rust workspace tests across 17 crates,",
  "  13/13 Rust oracle suites, 619/619 upstream hono@5.0.0 tests (197 AOT sites, 0 regressions),",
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
  "// CLI:      npx alloyc dist/worker.js --target cloudflare-workerd-v8 --explain",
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

app.all("*", (c) => c.env.ASSETS.fetch(c.req.raw));

export default app;
