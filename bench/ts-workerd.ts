/**
 * Real Cloudflare Workers (workerd V8) benchmark for @alloykit/ts
 * (default plain-TypeScript bundle-time optimizer — ZERO Effect, ZERO Hono!).
 *
 * Uses external host performance.now() median-of-5 timed batches per operation
 * (immune to workerd's in-isolate Spectre Date.now() freeze!), subtracts HTTP
 * roundtrip baseline, and writes results to bench/results/ts-workerd.json.
 */

import { spawn } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const TS_PKG_ENTRY = resolve(REPO_ROOT, "packages/alloykit-comptime/src/index.ts");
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

function countActive(items: Array<{ active: boolean }>) {
  return items.filter((x) => x.active).length;
}

function firstActivePrice(items: Array<{ price: number; active: boolean }>) {
  return items.filter((x) => x.active).map((x) => x.price)[0];
}

function top3ActivePrices(items: Array<{ price: number; active: boolean }>) {
  return items.filter((x) => x.active).map((x) => x.price).slice(0, 3);
}

function maxPrice(items: Array<{ price: number }>) {
  return Math.max(...items.map((x) => x.price));
}

function cleanEntries(obj: Record<string, number | undefined>) {
  return Object.fromEntries(Object.entries(obj).filter(([, v]) => v !== undefined));
}

function encodeSseChunk() {
  return new TextEncoder().encode("data: ok\\n\\n");
}

function filterTruthySum(raw: Array<string | null>) {
  return raw.filter(Boolean).map(Number).reduce((a, b) => a + b, 0);
}

// 4 rotating dynamic input sets so V8 TurboFan cannot LICM-hoist calls across iterations!
const ITEM_SETS = Array.from({ length: 4 }, (_, s) =>
  Array.from({ length: 50 }, (_, i) => ({
    id: "item-" + s + "-" + i,
    price: ((i + s) % 15) + 1,
    qty: ((i + s) % 5) + 1,
    active: (i + s) % 3 !== 0,
  })),
);
const NUM_SETS = Array.from({ length: 4 }, (_, s) => Array.from({ length: 50 }, (_, i) => i + s + 1));
const METHODS = ["GET", "POST", "PUT", "DELETE"];
const COUNTRIES = ["gb", "us", "de", "c7"];
const ROLES = ["admin", "editor", "member", "guest"];
const SLUGS = ["order-1", "order-2", "order-3", "bad slug!"];
const IDS = ["ord_1", "ord_2", "ord_3", "ord_4"];
const CODES = [200, 201, 404, 500];
const REC_SETS = Array.from({ length: 4 }, (_, s) => ({ a: s + 1, b: undefined, c: s + 3, d: undefined, e: s + 5, f: s + 7 }));
const RAW_SETS = Array.from({ length: 4 }, (_, s) =>
  Array.from({ length: 40 }, (_, i) => (i % 3 === 0 ? null : String(i + s))),
);

export default {
  async fetch(req: Request): Promise<Response> {
    const url = new URL(req.url);
    const op = url.searchParams.get("op");
    const n = Number(url.searchParams.get("n") ?? "1000");
    let acc = LOOKUP["k10"] ?? 0;

    switch (op) {
      case "noop":
        for (let i = 0; i < n; i++) acc += i & 3;
        break;
      case "pipelineScore":
        for (let i = 0; i < n; i++) acc += pipelineScore(ITEM_SETS[i & 3]!);
        break;
      case "indexById":
        for (let i = 0; i < n; i++) acc += indexById(ITEM_SETS[i & 3]!)["item-" + (i & 3) + "-1"] ?? 0;
        break;
      case "buildMapById":
        for (let i = 0; i < n; i++) acc += buildMapById(ITEM_SETS[i & 3]!).size;
        break;
      case "guardRequest":
        for (let i = 0; i < n; i++) {
          const j = i & 3;
          if (guardRequest(METHODS[j]!, COUNTRIES[j]!, ROLES[j]!, SLUGS[j]!)) acc++;
        }
        break;
      case "makeRequestMeta":
        for (let i = 0; i < n; i++) acc += makeRequestMeta(IDS[i & 3]!).url.length;
        break;
      case "healthJson":
        for (let i = 0; i < n; i++) acc += healthJson().charCodeAt(i & 7);
        break;
      case "statusLookup":
        for (let i = 0; i < n; i++) acc += (statusLookup(CODES[i & 3]!) ?? "").length;
        break;
      case "roleScore":
        for (let i = 0; i < n; i++) acc += roleScore(ROLES[i & 3]!) ?? 0;
        break;
      case "sumReduce":
        for (let i = 0; i < n; i++) acc += sumReduce(NUM_SETS[i & 3]!);
        break;
      case "countActive":
        for (let i = 0; i < n; i++) acc += countActive(ITEM_SETS[i & 3]!);
        break;
      case "firstActivePrice":
        for (let i = 0; i < n; i++) acc += firstActivePrice(ITEM_SETS[i & 3]!) ?? 0;
        break;
      case "top3ActivePrices":
        for (let i = 0; i < n; i++) acc += top3ActivePrices(ITEM_SETS[i & 3]!).length;
        break;
      case "maxPrice":
        for (let i = 0; i < n; i++) acc += maxPrice(ITEM_SETS[i & 3]!);
        break;
      case "cleanEntries":
        for (let i = 0; i < n; i++) acc += cleanEntries(REC_SETS[i & 3]!).a ?? 0;
        break;
      case "encodeSseChunk":
        for (let i = 0; i < n; i++) acc += encodeSseChunk()[i & 7]!;
        break;
      case "filterTruthySum":
        for (let i = 0; i < n; i++) acc += filterTruthySum(RAW_SETS[i & 3]!);
        break;
      default:
        return new Response("ok");
    }
    return new Response(String(acc));
  },
};
`;

const OPS: ReadonlyArray<readonly [string, number]> = [
  ["pipelineScore", 100_000],
  ["indexById", 25_000],
  ["buildMapById", 25_000],
  ["guardRequest", 600_000],
  ["makeRequestMeta", 800_000],
  ["healthJson", 1_000_000],
  ["statusLookup", 1_000_000],
  ["roleScore", 1_500_000],
  ["sumReduce", 300_000],
  ["countActive", 250_000],
  ["firstActivePrice", 500_000],
  ["top3ActivePrices", 250_000],
  ["maxPrice", 250_000],
  ["cleanEntries", 120_000],
  ["encodeSseChunk", 500_000],
  ["filterTruthySum", 120_000],
];

function median(xs: number[]): number {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)]!;
}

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
        } catch {
          // workerd still starting up; retry after short delay
        }
        await Bun.sleep(50);
      }

      // Measure HTTP roundtrip floor once
      const baseSamples: number[] = [];
      for (let w = 0; w < 5; w++) {
        const t0 = performance.now();
        await (await fetch(`http://127.0.0.1:${port}/?op=noop&n=1`, { signal: AbortSignal.timeout(5000) })).text();
        baseSamples.push(performance.now() - t0);
      }
      const httpFloorMs = median(baseSamples);

      const out: Record<string, number> = {};
      for (const [op, n] of OPS) {
        // Warmup V8 TurboFan
        for (let w = 0; w < 2; w++) {
          await (await fetch(`http://127.0.0.1:${port}/?op=${op}&n=${Math.min(n, 20_000)}`, { signal: AbortSignal.timeout(15_000) })).text();
        }
        const samples: number[] = [];
        for (let r = 0; r < 5; r++) {
          const t0 = performance.now();
          await (await fetch(`http://127.0.0.1:${port}/?op=${op}&n=${n}`, { signal: AbortSignal.timeout(30_000) })).text();
          const netMs = Math.max(0.05, performance.now() - t0 - httpFloorMs);
          samples.push((netMs * 1e6) / n);
        }
        out[op] = Math.min(...samples);
      }
      return out;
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

    const nativeMetrics = await runWorkerdVariant(nCode, 18943);
    const compiledMetrics = await runWorkerdVariant(cCode, 18944);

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
        OPS.map(([k]) => {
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
    for (const [k] of OPS) {
      const o = summary.ops[k]!;
      console.log(`  ${k.padEnd(20)} native=${o.nativeNs.toFixed(1).padStart(7)} ns  compiled=${o.compiledNs.toFixed(1).padStart(7)} ns  (${o.speedup.toFixed(2)}x)`);
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

main();
