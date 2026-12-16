// One Node or Bun process per variant and phase. This is a fetch-handler
// measurement. No HTTP server or network transport participates.
import { readFileSync } from "node:fs";
import { performance } from "node:perf_hooks";

const options = JSON.parse(readFileSync(0, "utf8"));
if (options.probes) {
  const { check } = await import("./driver.mjs");
  console.log(JSON.stringify(await check(options.probes)));
} else {
  const { expected, path, samples, warmup } = options;
  const expectedBytes = Buffer.from(expected.body);
  const url = "http://localhost" + path;
  const origin = performance.now();
  const { call } = await import("./driver.mjs");
  const loaded = performance.now();
  const latencyUs = [];
  async function run(record) {
    const start = performance.now();
    const response = await call(new Request(url));
    const body = await response.arrayBuffer();
    const end = performance.now();
    if (response.status !== expected.status || !Buffer.from(body).equals(expectedBytes)) {
      throw Error(`Unexpected response after ${latencyUs.length} timed samples (status ${response.status})`);
    }
    if (record) latencyUs.push((end - start) * 1000);
    return end;
  }
  const first = await run(false);
  const cold = process.memoryUsage();
  for (let i = 0; i < warmup; i++) await run(false);
  const t0 = performance.now();
  for (let i = 0; i < samples; i++) await run(true);
  const elapsedMs = performance.now() - t0;
  const warm = process.memoryUsage();
  console.log(JSON.stringify({
    importMs: loaded - origin, importToBodyMs: first - origin,
    // Boot phases: module evaluation vs the first request. Peak RSS is the process high-water mark
    // (resourceUsage reports KiB in Node and Bun on Linux).
    firstRequestMs: first - loaded,
    peakRssKiB: process.resourceUsage().maxRSS,
    coldRssKiB: cold.rss / 1024, rssKiB: warm.rss / 1024,
    coldHeapBytes: cold.heapUsed, heapBytes: warm.heapUsed,
    latencyUs, elapsedMs, bytes: expectedBytes.length * samples,
  }));
}
