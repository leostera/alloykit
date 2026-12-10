/**
 * Real Cloudflare Workers (workerd V8) benchmark for @alloykit/ts
 * (default plain-TypeScript bundle-time optimizer — ZERO Effect, ZERO Hono!).
 *
 * Measures V8 execution latency across 9 realistic plain-TS hot paths + bundle size (min & gz)
 * + zero-eval CSP safety, and writes results to bench/results/ts-workerd.json.
 */

import { spawn } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const TS_PKG_ENTRY = resolve(REPO_ROOT, "packages/alloykit-ts/src/index.ts");
const WORKERD_BIN =
  process.env.WORKERD_BIN ??
  "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd";

const WORKER_SRC = `
import { comptime } from "@alloykit/ts";

const CONFIG = { debug: false, host: "api.example.com", version: 3, maxLimit: 100 };
const DEFAULTS = { retries: 3, keepAlive: true, region: "lhr" };
const ALLOWED_METHODS = ["GET", "POST", "PUT", "PATCH", "DELETE"];
const BLOCKED_COUNTRIES = ["c0","c1","c2","c3","c4","c5","c6","c7","c8","c9","c10","c11"];

function clamp(x: number, min: number, max: number): number {
  return x < min ? min : x > max ? max : x;
}

function buildLookup(n: number): Record<string, number> {
  const m: Record<string, number> = {};
  for (let i = 0; i < n; i++) m["k" + i] = i * 7;
  return m;
}

const LOOKUP = comptime(() => buildLookup(64));

function pipelineScore(items: Array<{ id: string; price: number; qty: number; active: boolean }>): number {
  return items
    .filter((it) => it.active)
    .map((it) => clamp(it.price * it.qty, 0, CONFIG.maxLimit))
    .reduce((acc, v) => acc + v, 0);
}

function indexById(items: Array<{ id: string; price: number; active: boolean }>) {
  return Object.fromEntries(items.filter((x) => x.active).map((x) => [x.id, x.price]));
}

function buildMapById(items: Array<{ id: string; price: number; active: boolean }>) {
  return new Map(items.filter((x) => x.active).map((x) => [x.id, x.price]));
}

function guardRequest(method: string, country: string, role: string, slug: string) {
  const slugRe = new RegExp("^[a-z0-9-]+$", "i");
  if (CONFIG.debug) console.log("debug", method, country);
  return (
    ALLOWED_METHODS.includes(method) &&
    !BLOCKED_COUNTRIES.includes(country) &&
    new Set(["admin", "editor", "member"]).has(role) &&
    slugRe.test(slug)
  );
}

function makeRequestMeta(id: string) {
  return {
    url: \`https://\${CONFIG.host}/v\${CONFIG.version}/orders/\${id}\`,
    ...DEFAULTS,
  };
}

function healthJson() {
  return JSON.stringify({ ok: true, host: CONFIG.host, version: CONFIG.version });
}

function statusLookup(code: number) {
  return new Map([[200, "OK"], [201, "Created"], [400, "Bad Request"], [404, "Not Found"], [500, "Error"]]).get(code);
}

function roleScore(role: string) {
  return ({ admin: 100, editor: 50, member: 20, guest: 5 } as Record<string, number>)[role];
}

function sumReduce(nums: number[]) {
  return nums.reduce((acc, x) => acc + x, 0);
}

const ITEMS = Array.from({ length: 50 }, (_, i) => ({
  id: "item-" + i,
  price: (i % 15) + 1,
  qty: (i % 5) + 1,
  active: i % 3 !== 0,
}));
const NUMS = Array.from({ length: 50 }, (_, i) => i + 1);

function runBench(fn: () => unknown, iters: number): number {
  for (let i = 0; i < 5_000; i++) fn();
  const t0 = Date.now();
  // Use Date.now with large inner batches since workerd caps performance.now() for Spectre
  let sink: unknown;
  for (let i = 0; i < iters; i++) sink = fn();
  const dtMs = Date.now() - t0;
  if (sink === Symbol()) console.log(sink);
  return (dtMs * 1e6) / iters;
}

export default {
  async fetch(req: Request): Promise<Response> {
    const url = new URL(req.url);
    if (url.pathname === "/bench") {
      // High iteration counts so millisecond-resolution wall clock in workerd is accurate!
      const results = {
        lookupCheck: LOOKUP["k10"],
        pipelineScore: runBench(() => pipelineScore(ITEMS), 120_000),
        indexById: runBench(() => indexById(ITEMS), 40_000),
        buildMapById: runBench(() => buildMapById(ITEMS), 40_000),
        guardRequest: runBench(() => guardRequest("POST", "gb", "editor", "order-42"), 600_000),
        makeRequestMeta: runBench(() => makeRequestMeta("ord_99"), 600_000),
        healthJson: runBench(() => healthJson(), 600_000),
        statusLookup: runBench(() => statusLookup(404), 400_000),
        roleScore: runBench(() => roleScore("member"), 600_000),
        sumReduce: runBench(() => sumReduce(NUMS), 250_000),
      };
      return Response.json(results);
    }
    return new Response("ok");
  },
};
`;

async function runWorkerdVariant(code: string, port: number): Promise<Record<string, number>> {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-ts-wd-"));
  try {
    await writeFile(join(dir, "worker.mjs"), code);
    const capnp = `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "main", worker = .mainWorker) ],
  sockets = [ (name = "http", address = "127.0.0.1:${port}", http = (), service = "main") ]
);
const mainWorker :Workerd.Worker = (
  modules = [ (name = "worker.mjs", esModule = embed "worker.mjs") ],
  compatibilityDate = "2025-01-01",
);
`;
    await writeFile(join(dir, "config.capnp"), capnp);

    const child = spawn(WORKERD_BIN, ["serve", join(dir, "config.capnp")], { stdio: "ignore" });
    try {
      for (let i = 0; i < 60; i++) {
        try {
          const r = await fetch(`http://127.0.0.1:${port}/`, { signal: AbortSignal.timeout(1000) });
          if (r.ok) break;
        } catch {}
        await Bun.sleep(50);
      }
      const res = await fetch(`http://127.0.0.1:${port}/bench`, { signal: AbortSignal.timeout(60_000) });
      return (await res.json()) as Record<string, number>;
    } finally {
      child.kill("SIGKILL");
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

async function main() {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-ts-wdsrc-"));
  try {
    const entry = join(dir, "worker.ts");
    await writeFile(entry, WORKER_SRC);

    const [nRes, cRes] = await Promise.all([
      esbuild.build({
        entryPoints: [entry],
        bundle: true,
        minify: true,
        format: "esm",
        platform: "neutral",
        alias: { "@alloykit/ts": TS_PKG_ENTRY },
        write: false,
      }),
      esbuild.build({
        entryPoints: [entry],
        bundle: true,
        minify: true,
        format: "esm",
        platform: "neutral",
        alias: { "@alloykit/ts": TS_PKG_ENTRY },
        write: false,
        plugins: [alloykitEsbuild()],
      }),
    ]);

    const nCode = nRes.outputFiles![0]!.text;
    const cCode = cRes.outputFiles![0]!.text;
    const hasEval = /\beval\s*\(|new Function/.test(cCode);

    const nativeMetrics = await runWorkerdVariant(nCode, 18941);
    const compiledMetrics = await runWorkerdVariant(cCode, 18942);

    const keys = [
      "pipelineScore",
      "indexById",
      "buildMapById",
      "guardRequest",
      "makeRequestMeta",
      "healthJson",
      "statusLookup",
      "roleScore",
      "sumReduce",
    ] as const;

    const summary = {
      runtime: "workerd-v8",
      timestamp: new Date().toISOString(),
      zeroEval: !hasEval,
      bundle: {
        nativeMinBytes: nCode.length,
        compiledMinBytes: cCode.length,
        nativeGzBytes: gzipSync(nCode).length,
        compiledGzBytes: gzipSync(cCode).length,
      },
      ops: Object.fromEntries(
        keys.map((k) => {
          const n = nativeMetrics[k]!;
          const c = Math.max(compiledMetrics[k]!, 0.1);
          return [k, { nativeNs: Number(n.toFixed(1)), compiledNs: Number(c.toFixed(1)), speedup: Number((n / c).toFixed(2)) }];
        }),
      ),
    };

    await mkdir(join(REPO_ROOT, "bench/results"), { recursive: true });
    await writeFile(join(REPO_ROOT, "bench/results/ts-workerd.json"), JSON.stringify(summary, null, 2) + "\n");

    console.log("\n=== @alloykit/ts Real workerd V8 Benchmark (ZERO Effect, ZERO Hono) ===");
    console.log(`Bundle: native=${nCode.length} B (${gzipSync(nCode).length} B gz)  compiled=${cCode.length} B (${gzipSync(cCode).length} B gz)  zeroEval=${!hasEval}`);
    for (const k of keys) {
      const o = summary.ops[k]!;
      console.log(`  ${k.padEnd(20)} native=${o.nativeNs.toFixed(1).padStart(7)} ns  compiled=${o.compiledNs.toFixed(1).padStart(7)} ns  (${o.speedup.toFixed(2)}x)`);
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

main();
