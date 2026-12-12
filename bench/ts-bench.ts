/**
 * Benchmark for @alloykit/ts (default plain-TypeScript bundle-time optimizer).
 * Compares native esbuild bundle vs AlloyKit default (@alloykit/ts) on realistic
 * TypeScript workloads with ZERO Effect or Hono imports.
 */

import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { gzipSync } from "node:zlib";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const TS_PKG_ENTRY = resolve(REPO_ROOT, "packages/alloykit-comptime/src/index.ts");

const WORKLOAD_SRC = `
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

export const LOOKUP = comptime(() => buildLookup(64));

export function pipelineScore(items: Array<{ id: string; price: number; qty: number; active: boolean }>): number {
  return items
    .filter((it) => it.active)
    .map((it) => clamp(it.price * it.qty, 0, CONFIG.maxLimit))
    .reduce((acc, v) => acc + v, 0);
}

export function indexById(items: Array<{ id: string; price: number; active: boolean }>) {
  return Object.fromEntries(items.filter((x) => x.active).map((x) => [x.id, x.price]));
}

export function buildMapById(items: Array<{ id: string; price: number; active: boolean }>) {
  return new Map(items.filter((x) => x.active).map((x) => [x.id, x.price]));
}

export function guardRequest(method: string, country: string, role: string, slug: string) {
  const slugRe = new RegExp("^[a-z0-9-]+$", "i");
  if (CONFIG.debug) console.log("debug", method, country);
  return (
    ALLOWED_METHODS.includes(method) &&
    !BLOCKED_COUNTRIES.includes(country) &&
    new Set(["admin", "editor", "member"]).has(role) &&
    slugRe.test(slug)
  );
}

export function makeRequestMeta(id: string) {
  return {
    url: \`https://\${CONFIG.host}/v\${CONFIG.version}/orders/\${id}\`,
    ...DEFAULTS,
  };
}

export function healthJson() {
  return JSON.stringify({ ok: true, host: CONFIG.host, version: CONFIG.version });
}

export function statusLookup(code: number) {
  return new Map([[200, "OK"], [201, "Created"], [400, "Bad Request"], [404, "Not Found"], [500, "Error"]]).get(code);
}

export function roleScore(role: string) {
  return ({ admin: 100, editor: 50, member: 20, guest: 5 } as Record<string, number>)[role];
}

export function sumReduce(nums: number[]) {
  return nums.reduce((acc, x) => acc + x, 0);
}
`;

function bench(name: string, fn: () => unknown, iters = 200_000): number {
  for (let i = 0; i < 10_000; i++) fn();
  const t0 = performance.now();
  let sink: unknown;
  for (let i = 0; i < iters; i++) sink = fn();
  const dtMs = performance.now() - t0;
  if (sink === Symbol()) console.log(sink);
  return (dtMs * 1e6) / iters;
}

async function main() {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-ts-bench-"));
  const entry = join(dir, "workload.ts");
  await writeFile(entry, WORKLOAD_SRC);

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
  const nOut = join(dir, "native.mjs");
  const cOut = join(dir, "compiled.mjs");
  await writeFile(nOut, nCode);
  await writeFile(cOut, cCode);

  const nMod = await import(pathToFileURL(nOut).href);
  const cMod = await import(pathToFileURL(cOut).href);

  const nums50 = Array.from({ length: 50 }, (_, i) => i + 1);
  const items = Array.from({ length: 50 }, (_, i) => ({
    id: `item-${i}`,
    price: (i % 15) + 1,
    qty: (i % 5) + 1,
    active: i % 3 !== 0,
  }));

  const rows: Array<[string, number, number]> = [
    ["pipelineScore (50 items, filter->map->clamp->reduce)", bench("n", () => nMod.pipelineScore(items), 150_000), bench("c", () => cMod.pipelineScore(items), 150_000)],
    ["indexById (50 items, Object.fromEntries(filter->map))", bench("n", () => nMod.indexById(items), 50_000), bench("c", () => cMod.indexById(items), 50_000)],
    ["buildMapById (50 items, new Map(filter->map))", bench("n", () => nMod.buildMapById(items), 50_000), bench("c", () => cMod.buildMapById(items), 50_000)],
    ["guardRequest (includes + Set.has + RegExp + dead-if)", bench("n", () => nMod.guardRequest("POST", "gb", "editor", "order-42"), 300_000), bench("c", () => cMod.guardRequest("POST", "gb", "editor", "order-42"), 300_000)],
    ["makeRequestMeta (template fold + spread scalarize)", bench("n", () => nMod.makeRequestMeta("ord_99"), 400_000), bench("c", () => cMod.makeRequestMeta("ord_99"), 400_000)],
    ["healthJson (static JSON.stringify folding)", bench("n", () => nMod.healthJson(), 300_000), bench("c", () => cMod.healthJson(), 300_000)],
    ["statusLookup (static new Map().get unrolling)", bench("n", () => nMod.statusLookup(404), 200_000), bench("c", () => cMod.statusLookup(404), 200_000)],
    ["roleScore (static inline lookup obj hoisting)", bench("n", () => nMod.roleScore("member"), 300_000), bench("c", () => cMod.roleScore("member"), 300_000)],
    ["sumReduce (50 items, single-stage .reduce)", bench("n", () => nMod.sumReduce(nums50), 200_000), bench("c", () => cMod.sumReduce(nums50), 200_000)],
  ];

  console.log("\n=== @alloykit/ts Plain-TypeScript Benchmark (zero Effect, zero Hono) ===");
  console.log(`Bundle (min): native=${nCode.length} B  compiled=${cCode.length} B  (gz: ${gzipSync(nCode).length} B vs ${gzipSync(cCode).length} B)`);
  for (const [label, nNs, cNs] of rows) {
    const speedup = nNs / cNs;
    console.log(`  ${label.padEnd(55)} native=${nNs.toFixed(1).padStart(7)} ns  compiled=${cNs.toFixed(1).padStart(7)} ns  (${speedup.toFixed(2)}x)`);
  }

  await rm(dir, { recursive: true, force: true });
}

main();
