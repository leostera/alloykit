/**
 * Multi-runtime benchmark for @alloykit/effect vs native Effect v4.2.1 across:
 *   1. Native Cloudflare `workerd` V8 (bundle size, cold V8 heap Δ, 16-isolate OS RSS Δ/iso,
 *      16-isolate cold boot Δ/iso, and real Worker HTTP fetch throughput)
 *   2. Node.js V8 (throughput on valid sync, typed error, schema reject, async valid)
 *   3. Bun JSC (throughput on valid sync, typed error, schema reject, async valid)
 *
 * Verifies exact functional parity on all 3 runtimes BEFORE recording numbers,
 * and persists full raw provenance to `bench/results/multi-runtime.json`.
 */

import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { arch, cpus, platform, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { gzipSync } from "node:zlib";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import { EFFECT_WORKER_APP_SRC } from "./effect-worker-app.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const RUNTIME_ENTRY = resolve(REPO_ROOT, "packages/alloykit-effect/src/runtime.ts");
const RESULTS_PATH = resolve(REPO_ROOT, "bench/results/multi-runtime.json");
const LOOP_HOST = "127.0.0.1";
const ISOLATE_REPLICAS = 16;
const STARTUP_RUNS = 3;

const EMPTY_WORKER_SRC = `export default {
  fetch() { return new Response("ok"); }
};
`;

function resolveWorkerdBin(): string {
  const candidates = [
    process.env.WORKERD_BIN,
    "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd",
    "/opt/homebrew/lib/node_modules/workerd/bin/workerd",
  ].filter((c): c is string => Boolean(c));
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  const found = Bun.spawnSync(["which", "workerd"], { stdout: "pipe" });
  const p = new TextDecoder().decode(found.stdout).trim();
  if (p) return p;
  throw new Error("Could not find native workerd binary (set WORKERD_BIN)");
}

function findFreePort(): Promise<number> {
  return new Promise((res, rej) => {
    const srv = createServer();
    srv.listen(0, LOOP_HOST, () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close(() => res(port));
    });
    srv.on("error", rej);
  });
}

async function findFreePorts(n: number): Promise<number[]> {
  const ports: number[] = [];
  for (let i = 0; i < n; i++) ports.push(await findFreePort());
  return ports;
}

function median(values: ReadonlyArray<number>): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)] ?? 0;
}

async function waitForHealth(url: string, deadlineMs: number): Promise<void> {
  while (Date.now() < deadlineMs) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (r.ok) return;
    } catch {
      // retry until socket binds
    }
    await new Promise((r) => setTimeout(r, 8));
  }
  throw new Error(`workerd did not become healthy at ${url}`);
}

function readRssKb(pid: number): number | null {
  const res = Bun.spawnSync(["ps", "-o", "rss=", "-p", String(pid)], { stdout: "pipe" });
  const kb = Number.parseInt(new TextDecoder().decode(res.stdout).trim(), 10);
  return Number.isFinite(kb) && kb > 0 ? kb : null;
}

function getHeapUsedBytes(inspectorPort: number, serviceName: string): Promise<number> {
  return new Promise((res, rej) => {
    const ws = new WebSocket(`ws://${LOOP_HOST}:${inspectorPort}/${serviceName}`);
    const timer = setTimeout(() => { ws.close(); rej(new Error(`CDP timeout for ${serviceName}`)); }, 5000);
    ws.onopen = () => ws.send(JSON.stringify({ id: 1, method: "Runtime.getHeapUsage" }));
    ws.onmessage = (ev) => {
      const msg = JSON.parse(String(ev.data)) as { id?: number; result?: { usedSize?: number } };
      if (msg.id === 1) {
        clearTimeout(timer);
        ws.close();
        res(msg.result?.usedSize ?? 0);
      }
    };
    ws.onerror = (err) => { clearTimeout(timer); rej(err); };
  });
}

async function fetchTimedMs(url: string): Promise<number> {
  const t0 = Bun.nanoseconds();
  const r = await fetch(url, { signal: AbortSignal.timeout(30_000) });
  await r.text();
  if (!r.ok) throw new Error(`workerd HTTP ${r.status} for ${url}`);
  return (Bun.nanoseconds() - t0) / 1e6;
}

async function measureWorkerdOpNs(port: number, op: string, targetN: number): Promise<number> {
  const warmN = Math.max(500, Math.floor(targetN / 5));
  await fetchTimedMs(`http://${LOOP_HOST}:${port}/?op=${op}&n=${warmN}`);
  await fetchTimedMs(`http://${LOOP_HOST}:${port}/?op=${op}&n=${warmN}`);

  const base: number[] = [];
  const work: number[] = [];
  for (let i = 0; i < 5; i++) base.push(await fetchTimedMs(`http://${LOOP_HOST}:${port}/?op=noop&n=0`));
  for (let i = 0; i < 5; i++) work.push(await fetchTimedMs(`http://${LOOP_HOST}:${port}/?op=${op}&n=${targetN}`));
  const netMs = Math.max(0.001, median(work) - median(base));
  return +((netMs * 1e6) / targetN).toFixed(1);
}

async function measureBoot16(workerdBin: string, dir: string, fileName: string) {
  const boots: number[] = [];
  const rssSamples: number[] = [];
  for (let run = 0; run < STARTUP_RUNS; run++) {
    const ports = await findFreePorts(ISOLATE_REPLICAS);
    const names = ports.map((_, i) => `r${i}`);
    const capnp = `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [
${names.map((n) => `    (name = "${n}", worker = .worker${n}),`).join("\n")}
  ],
  sockets = [
${names.map((n, i) => `    (name = "h${i}", address = "${LOOP_HOST}:${ports[i]}", http = (), service = "${n}"),`).join("\n")}
  ],
);
${names.map((n) => `const worker${n} :Workerd.Worker = (
  modules = [(name = "worker.mjs", esModule = embed "${fileName}")],
  compatibilityDate = "2026-03-15",
);`).join("\n")}
`;
    const cfgPath = join(dir, `boot-${fileName}-${run}.capnp`);
    await writeFile(cfgPath, capnp, "utf8");
    const t0 = Bun.nanoseconds();
    const proc = Bun.spawn([workerdBin, "serve", cfgPath], { cwd: dir, stdout: "ignore", stderr: "pipe" });
    try {
      const deadline = Date.now() + 15_000;
      await Promise.all(ports.map((p) => waitForHealth(`http://${LOOP_HOST}:${p}/health`, deadline)));
      boots.push((Bun.nanoseconds() - t0) / 1e6);
      const rss = readRssKb(proc.pid);
      if (rss !== null) rssSamples.push(rss);
    } finally {
      proc.kill("SIGKILL");
      proc.unref();
    }
  }
  return {
    boot16Ms: median(boots),
    rss16Kb: rssSamples.length > 0 ? median(rssSamples) : null,
  };
}

async function measureJsImportStartupAndMem(
  runtimeCmd: string[],
  modPath: string,
  runs = 5,
): Promise<{ readonly importMs: number; readonly heapKb: number; readonly rssKb: number }> {
  const script = `
    const t0 = Number(process.hrtime.bigint());
    await import(${JSON.stringify(pathToFileURL(modPath).href)});
    const importMs = (Number(process.hrtime.bigint()) - t0) / 1e6;
    const mem = process.memoryUsage();
    console.log(JSON.stringify({ importMs, heapKb: mem.heapUsed / 1024, rssKb: mem.rss / 1024 }));
  `;
  const msSamples: number[] = [];
  const heapSamples: number[] = [];
  const rssSamples: number[] = [];
  for (let i = 0; i < runs; i++) {
    const proc = Bun.spawn([...runtimeCmd, "--input-type=module", "-e", script], { stdout: "pipe", stderr: "pipe" });
    const [out, err, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    if (code !== 0) throw new Error(`Startup probe failed on ${runtimeCmd.join(" ")}: ${err}`);
    const sample = JSON.parse(out.trim()) as { importMs: number; heapKb: number; rssKb: number };
    msSamples.push(sample.importMs);
    heapSamples.push(sample.heapKb);
    rssSamples.push(sample.rssKb);
  }
  return {
    importMs: median(msSamples),
    heapKb: median(heapSamples),
    rssKb: median(rssSamples),
  };
}

async function runJsRuntimeBench(
  runtimeCmd: string[],
  emptyPath: string,
  nativePath: string,
  compiledPath: string,
) {
  const [emptyInit, nativeInit, compiledInit] = await Promise.all([
    measureJsImportStartupAndMem(runtimeCmd, emptyPath),
    measureJsImportStartupAndMem(runtimeCmd, nativePath),
    measureJsImportStartupAndMem(runtimeCmd, compiledPath),
  ]);
  const startupNativeMs = +Math.max(0.05, nativeInit.importMs - emptyInit.importMs).toFixed(2);
  const startupCompiledMs = +Math.max(0.05, compiledInit.importMs - emptyInit.importMs).toFixed(2);
  const heapNativeKb = +Math.max(1, nativeInit.heapKb - emptyInit.heapKb).toFixed(1);
  const heapCompiledKb = +Math.max(1, compiledInit.heapKb - emptyInit.heapKb).toFixed(1);
  const rssNativeKb = +Math.max(1, nativeInit.rssKb - emptyInit.rssKb).toFixed(1);
  const rssCompiledKb = +Math.max(1, compiledInit.rssKb - emptyInit.rssKb).toFixed(1);
  const script = `
    import * as nativeMod from ${JSON.stringify(pathToFileURL(nativePath).href)};
    import * as compiledMod from ${JSON.stringify(pathToFileURL(compiledPath).href)};
    const VALID = { action: "get_user", id: "u1", role: "admin" };
    const ERR = { action: "get_user", id: "u2", role: "admin" };
    const BAD = { bad: true };

    // Parity gate
    for (const p of [VALID, ERR, BAD, { action: "ping", seq: 7 }]) {
      if (JSON.stringify(nativeMod.handleSync(p)) !== JSON.stringify(compiledMod.handleSync(p))) {
        throw new Error("Sync parity mismatch!");
      }
      if (JSON.stringify(await nativeMod.handleAsync(p)) !== JSON.stringify(await compiledMod.handleAsync(p))) {
        throw new Error("Async parity mismatch!");
      }
    }

    function nowNs() { return Number(process.hrtime.bigint()); }
    function benchSync(fn, iters = 50000) {
      for (let i = 0; i < 3000; i++) fn();
      const t0 = nowNs();
      for (let i = 0; i < iters; i++) fn();
      return (nowNs() - t0) / iters;
    }
    async function benchAsync(fn, iters = 20000) {
      for (let i = 0; i < 1000; i++) await fn();
      const t0 = nowNs();
      for (let i = 0; i < iters; i++) await fn();
      return (nowNs() - t0) / iters;
    }

    const vN = benchSync(() => nativeMod.handleSync(VALID));
    const vC = benchSync(() => compiledMod.handleSync(VALID));
    const mN = benchSync(() => nativeMod.handleManaged(VALID));
    const mC = benchSync(() => compiledMod.handleManaged(VALID));
    const eN = benchSync(() => nativeMod.handleSync(ERR));
    const eC = benchSync(() => compiledMod.handleSync(ERR));
    const sN = benchSync(() => nativeMod.handleSync(BAD));
    const sC = benchSync(() => compiledMod.handleSync(BAD));
    const aN = await benchAsync(() => nativeMod.handleAsync(VALID));
    const aC = await benchAsync(() => compiledMod.handleAsync(VALID));

    const fmt = (n, c) => ({ native: +n.toFixed(1), compiled: +c.toFixed(1), speedup: +(n / c).toFixed(1) });
    console.log(JSON.stringify({
      runtimeVersion: typeof Bun !== "undefined" ? "Bun " + Bun.version : "Node " + process.version,
      valid: fmt(vN, vC),
      managedValid: fmt(mN, mC),
      typedErr: fmt(eN, eC),
      schemaReject: fmt(sN, sC),
      asyncValid: fmt(aN, aC),
    }));
  `;

  const proc = Bun.spawn([...runtimeCmd, "--input-type=module", "-e", script], { stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  if (code !== 0) {
    throw new Error(`Runtime ${runtimeCmd.join(" ")} failed (exit ${code}): ${err}`);
  }
  const perf = JSON.parse(out.trim()) as Record<string, unknown>;
  return {
    ...perf,
    coldHeapDeltaKb: { native: heapNativeKb, compiled: heapCompiledKb, ratio: +(heapNativeKb / heapCompiledKb).toFixed(1) },
    rssDeltaKb: { native: rssNativeKb, compiled: rssCompiledKb, ratio: +(rssNativeKb / rssCompiledKb).toFixed(1) },
    coldStartupDeltaMs: { native: startupNativeMs, compiled: startupCompiledMs, speedup: +(startupNativeMs / startupCompiledMs).toFixed(1) },
  };
}

// ── Main ──

const workerdBin = resolveWorkerdBin();
const dir = await mkdtemp(join(tmpdir(), "alloykit-multi-bench-"));

try {
  const entry = join(dir, "worker.ts");
  await writeFile(entry, EFFECT_WORKER_APP_SRC, "utf8");
  await writeFile(join(dir, "empty.mjs"), EMPTY_WORKER_SRC, "utf8");

  const common: esbuild.BuildOptions = {
    entryPoints: [entry],
    bundle: true,
    minify: true,
    format: "esm",
    platform: "neutral",
    mainFields: ["module", "main"],
    nodePaths: [join(REPO_ROOT, "node_modules")],
  };

  const nativePath = join(dir, "native.mjs");
  const compiledPath = join(dir, "compiled.mjs");

  await esbuild.build({ ...common, outfile: nativePath });
  await esbuild.build({
    ...common,
    outfile: compiledPath,
    plugins: [alloykitEsbuild({ onUnsupported: "error", runtimeSpecifier: RUNTIME_ENTRY })],
  });

  const [nativeBuf, compiledBuf] = await Promise.all([
    Bun.file(nativePath).bytes(),
    Bun.file(compiledPath).bytes(),
  ]);
  const compiledText = new TextDecoder().decode(compiledBuf);
  const nativeGz = gzipSync(nativeBuf);
  const compiledGz = gzipSync(compiledBuf);

  // 1. Bun (JSC) & Node (V8) benchmarks
  console.log("Running Bun (JSC) and Node (V8) benchmarks...");
  const emptyPath = join(dir, "empty.mjs");
  const [bunBench, nodeBench] = await Promise.all([
    runJsRuntimeBench(["bun"], emptyPath, nativePath, compiledPath),
    runJsRuntimeBench(["node"], emptyPath, nativePath, compiledPath),
  ]);

  // 2. Native workerd V8 benchmark (heap, 16-isolate boot/RSS, HTTP throughput)
  console.log(`Running native workerd V8 benchmark (${workerdBin})...`);
  const [portEmpty, portNative, portCompiled, inspectorPort] = await findFreePorts(4);
  const serveCapnp = `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [
    (name = "empty", worker = .wEmpty),
    (name = "native", worker = .wNative),
    (name = "compiled", worker = .wCompiled),
  ],
  sockets = [
    (name = "hEmpty", address = "${LOOP_HOST}:${portEmpty}", http = (), service = "empty"),
    (name = "hNative", address = "${LOOP_HOST}:${portNative}", http = (), service = "native"),
    (name = "hCompiled", address = "${LOOP_HOST}:${portCompiled}", http = (), service = "compiled"),
  ],
);
const wEmpty :Workerd.Worker = (modules = [(name = "worker.mjs", esModule = embed "empty.mjs")], compatibilityDate = "2026-03-15");
const wNative :Workerd.Worker = (modules = [(name = "worker.mjs", esModule = embed "native.mjs")], compatibilityDate = "2026-03-15");
const wCompiled :Workerd.Worker = (modules = [(name = "worker.mjs", esModule = embed "compiled.mjs")], compatibilityDate = "2026-03-15");
`;
  const serveCfgPath = join(dir, "serve.capnp");
  await writeFile(serveCfgPath, serveCapnp, "utf8");

  const wdProc = Bun.spawn([workerdBin, "serve", `--inspector-addr=${LOOP_HOST}:${inspectorPort}`, serveCfgPath], {
    cwd: dir,
    stdout: "ignore",
    stderr: "pipe",
  });

  let workerdResults: Record<string, unknown>;
  try {
    const deadline = Date.now() + 15_000;
    await Promise.all([
      waitForHealth(`http://${LOOP_HOST}:${portEmpty}/health`, deadline),
      waitForHealth(`http://${LOOP_HOST}:${portNative}/health`, deadline),
      waitForHealth(`http://${LOOP_HOST}:${portCompiled}/health`, deadline),
    ]);

    // Cold V8 heap via CDP
    const [emptyHeap, nativeHeap, compiledHeap] = await Promise.all([
      getHeapUsedBytes(inspectorPort!, "empty"),
      getHeapUsedBytes(inspectorPort!, "native"),
      getHeapUsedBytes(inspectorPort!, "compiled"),
    ]);

    // Live workerd parity gate
    const [vNat, vComp] = await Promise.all([
      fetch(`http://${LOOP_HOST}:${portNative}/verify`).then((r) => r.json()),
      fetch(`http://${LOOP_HOST}:${portCompiled}/verify`).then((r) => r.json()),
    ]);
    if (JSON.stringify(vNat) !== JSON.stringify(vComp)) {
      throw new Error(`workerd parity mismatch! native=${JSON.stringify(vNat)} compiled=${JSON.stringify(vComp)}`);
    }

    // Throughput inside native workerd V8
    const wValidN = await measureWorkerdOpNs(portNative!, "valid", 10_000);
    const wValidC = await measureWorkerdOpNs(portCompiled!, "valid", 40_000);
    const wMrtN = await measureWorkerdOpNs(portNative!, "managed_valid", 10_000);
    const wMrtC = await measureWorkerdOpNs(portCompiled!, "managed_valid", 50_000);
    const wErrN = await measureWorkerdOpNs(portNative!, "typed_err", 10_000);
    const wErrC = await measureWorkerdOpNs(portCompiled!, "typed_err", 30_000);
    const wBadN = await measureWorkerdOpNs(portNative!, "schema_reject", 10_000);
    const wBadC = await measureWorkerdOpNs(portCompiled!, "schema_reject", 30_000);
    const wAsyncN = await measureWorkerdOpNs(portNative!, "async_valid", 5_000);
    const wAsyncC = await measureWorkerdOpNs(portCompiled!, "async_valid", 20_000);

    // 16-isolate boot & RSS delta
    const [bootEmpty, bootNative, bootCompiled] = await Promise.all([
      measureBoot16(workerdBin, dir, "empty.mjs"),
      measureBoot16(workerdBin, dir, "native.mjs"),
      measureBoot16(workerdBin, dir, "compiled.mjs"),
    ]);

    const fmt = (n: number, c: number) => ({ native: n, compiled: c, speedup: +(n / c).toFixed(1) });
    const coldHeapNativeKb = +Math.max(1, (nativeHeap - emptyHeap) / 1024).toFixed(1);
    const coldHeapCompiledKb = +Math.max(1, (compiledHeap - emptyHeap) / 1024).toFixed(1);
    const rssPerIsoNativeKb =
      bootNative.rss16Kb !== null && bootEmpty.rss16Kb !== null
        ? +Math.max(1, (bootNative.rss16Kb - bootEmpty.rss16Kb) / ISOLATE_REPLICAS).toFixed(1)
        : null;
    const rssPerIsoCompiledKb =
      bootCompiled.rss16Kb !== null && bootEmpty.rss16Kb !== null
        ? +Math.max(1, (bootCompiled.rss16Kb - bootEmpty.rss16Kb) / ISOLATE_REPLICAS).toFixed(1)
        : null;
    const bootPerIsoNativeMs = +Math.max(0.01, (bootNative.boot16Ms - bootEmpty.boot16Ms) / ISOLATE_REPLICAS).toFixed(2);
    const bootPerIsoCompiledMs = +Math.max(0.01, (bootCompiled.boot16Ms - bootEmpty.boot16Ms) / ISOLATE_REPLICAS).toFixed(2);

    workerdResults = {
      coldHeapDeltaKb: {
        native: coldHeapNativeKb,
        compiled: coldHeapCompiledKb,
        ratio: +(coldHeapNativeKb / coldHeapCompiledKb).toFixed(1),
      },
      rssDeltaPerIsolateKb:
        rssPerIsoNativeKb !== null && rssPerIsoCompiledKb !== null
          ? { native: rssPerIsoNativeKb, compiled: rssPerIsoCompiledKb, ratio: +(rssPerIsoNativeKb / rssPerIsoCompiledKb).toFixed(1) }
          : null,
      coldBootDeltaPerIsolateMs: {
        native: bootPerIsoNativeMs,
        compiled: bootPerIsoCompiledMs,
        speedup: +(bootPerIsoNativeMs / bootPerIsoCompiledMs).toFixed(1),
      },
      valid: fmt(wValidN, wValidC),
      managedValid: fmt(wMrtN, wMrtC),
      typedErr: fmt(wErrN, wErrC),
      schemaReject: fmt(wBadN, wBadC),
      asyncValid: fmt(wAsyncN, wAsyncC),
    };
  } finally {
    wdProc.kill("SIGKILL");
    wdProc.unref();
  }

  const report = {
    timestamp: new Date().toISOString(),
    machine: { platform: platform(), arch: arch(), cpu: cpus()[0]?.model ?? "unknown" },
    effectVersion: "4.2.1",
    bundle: {
      nativeMinBytes: nativeBuf.byteLength,
      compiledMinBytes: compiledBuf.byteLength,
      minRatio: +(nativeBuf.byteLength / compiledBuf.byteLength).toFixed(1),
      nativeGzBytes: nativeGz.byteLength,
      compiledGzBytes: compiledGz.byteLength,
      gzRatio: +(nativeGz.byteLength / compiledGz.byteLength).toFixed(1),
      hasEval: /\bnew\s+Function\b|\beval\s*\(/.test(compiledText),
      effectStripped: !compiledText.includes("effect/Fiber") && !compiledText.includes("effect/Effect"),
    },
    runtimes: {
      bun: bunBench,
      node: nodeBench,
      workerd: workerdResults,
    },
  };

  await mkdir(resolve(REPO_ROOT, "bench/results"), { recursive: true });
  await writeFile(RESULTS_PATH, JSON.stringify(report, null, 2) + "\n");

  console.log("\n=== MULTI-RUNTIME BENCHMARK (Effect v4.2.1 -> @alloykit/effect) ===");
  console.log(`Bundle min : ${(nativeBuf.byteLength / 1024).toFixed(1)} KB -> ${(compiledBuf.byteLength / 1024).toFixed(2)} KB (${report.bundle.minRatio}x smaller)`);
  console.log(`Bundle gz  : ${(nativeGz.byteLength / 1024).toFixed(1)} KB -> ${(compiledGz.byteLength / 1024).toFixed(2)} KB (${report.bundle.gzRatio}x smaller)`);
  console.log(`Zero eval  : ${!report.bundle.hasEval} | effect stripped: ${report.bundle.effectStripped}`);
  console.log("\n--- workerd (Cloudflare Workers V8) ---");
  console.log(JSON.stringify(workerdResults, null, 2));
  console.log("\n--- Node (V8) ---");
  console.log(JSON.stringify(nodeBench, null, 2));
  console.log("\n--- Bun (JSC) ---");
  console.log(JSON.stringify(bunBench, null, 2));
} finally {
  await rm(dir, { recursive: true, force: true });
}
