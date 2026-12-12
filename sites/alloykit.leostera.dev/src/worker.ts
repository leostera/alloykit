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
const drizzle = RUNTIME_BENCHMARKS.drizzle;
const xstate = RUNTIME_BENCHMARKS.xstate;
const trpc = RUNTIME_BENCHMARKS.trpc;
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
  "AlloyKit is a bundle-time optimizing compiler for TypeScript and its libraries,",
  "shipping 7 composable built-in adapters in one pipeline: @alloykit/effect,",
  "@alloykit/schema (Zod/Valibot/ArkType/Yup/Standard Schema v1 + static JSON Schema folding),",
  "@alloykit/drizzle, @alloykit/xstate, @alloykit/trpc (.input/.output fusion),",
  "@alloykit/hono (sValidator/zValidator/vValidator + Effect fusion), default-on @alloykit/ts (Wave 6",
  "+ Flambda/TRMC/ReScript passes: .akx cross-module summaries, pre-staging fold, self-TCO & TRMC",
  "([@tail_mod_cons]) -> while(true), uncurrying, option-bag unboxing, flow narrowing, return-IIFE",
  "flattening, LICM, cost presets, and chained recoverable ECMA-426 Source Maps V3 (.js.map)),",
  "standalone @alloykit/comptime, and custom adapters?: AlloyKitAdapter[] — 12 packages, zero eval.",
  "",
  "- Zero changes to your application code.",
  "- Plain TS optimization (@alloykit/ts: up to 102.1x faster on workerd with zero frameworks)",
  "  is ON by default; target any JS engine via LLVM-style AIR Target Triples (cloudflare-workerd-v8,",
  "  oven-bun-jsc, nodejs-node-v8, mozilla-firefox-spidermonkey, oracle-graalvm-graaljs, generic-es-any).",
  "- Production builds only by default (dev and tests keep native diagnostics).",
  "- Zero eval or new Function — safe under strict Cloudflare Workers CSP.",
  "- Note: Lean 4 & Spock run strictly offline in AlloyKit's own repo to verify our compiler's rewrite rules —",
  "  user builds run only pure TypeScript inside Vite/esbuild/Bun with zero Lean dependency.",
  "- Verified across 7,564 zero-regression checks (95/95 local suites / 2,812 assertions + upstream Effect & Hono),",
  "  11/11 offline Lean 4.36.0 proof modules (4,927 LOC, 135 theorems + 11 non-vacuity witnesses, 0 sorry, 0 axiom), 64 dual-semantics Spock specs (236/236 models),",
  "  2,850+ real Cloudflare Workflows workerd tests across 22 Vite 8 Workers (24/24 Valibot sites lowered),",
  "  KeystoneDB Worker (2.26x faster writes, -15.5% gzip, 427 ms Vite build, 12/12 workerd) & mcpfs-server (163/163), and 0 Semguard errors.",
  "",
  "## 1. Install",
  "",
  "Pick the plugin for your bundler:",
  "",
  "```sh",
  "bun add -D @alloykit/vite",
  "# or: @alloykit/esbuild, @alloykit/bun",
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
  "### esbuild",
  "",
  "```ts",
  'import { alloykitEsbuild } from "@alloykit/esbuild";',
  "",
  "await esbuild.build({",
  '  entryPoints: ["src/index.ts"],',
  "  bundle: true,",
  "  plugins: [alloykitEsbuild()],",
  "});",
  "```",
  "",
  "### Bun.build",
  "",
  "```ts",
  'import { alloykitBun } from "@alloykit/bun";',
  "",
  "await Bun.build({",
  '  entrypoints: ["src/index.ts"],',
  "  plugins: [alloykitBun()],",
  "});",
  "```",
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
