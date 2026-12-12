/**
 * Real Cloudflare `workerd` V8 verification & deep JSG/KJ microbenchmark harness
 * for `alloyc-target-workerd` (`cloudflare-workerd-v8`).
 *
 * Runs three suites against the native `workerd` binary:
 *   Suite A: Live `WorkerdTarget` JSG boundary & platform primitives emitted by
 *            `crates/alloyc-target-workerd/examples/emit_workerd_harness.rs`
 *            (100% parity gate + p50/p95/p99 latency & ops/sec throughput).
 *   Suite B: 16-isolate cold-start boot latency & OS RSS footprint comparing an
 *            empty Worker vs module-scope hoisted JSG objects (`Headers`, `TextEncoder`,
 *            `TextDecoder`, 32-route null-prototype dispatch table).
 *   Suite C: End-to-end `alloyc --target cloudflare-workerd-v8` compilation of a
 *            real `hono@5.0.0` + `zod@4.6.7` Worker (100% HTTP parity + bundle size +
 *            V8 isolate heap via CDP + p50/p99 latency & req/s throughput on `workerd`).
 *
 * Raw results are persisted to `bench/results/target-workerd.json`.
 */

import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { arch, platform, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";

const REPO_ROOT = resolve(import.meta.dir, "..");
const RESULTS_PATH = resolve(REPO_ROOT, "bench/results/target-workerd.json");
const LOOP_HOST = "127.0.0.1";
const ISOLATE_REPLICAS = 16;

interface OpStats {
  readonly p50Ns: number;
  readonly p95Ns: number;
  readonly p99Ns: number;
  readonly opsPerSec: number;
}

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
  const fromPath = new TextDecoder().decode(found.stdout).trim();
  if (fromPath) return fromPath;
  throw new Error("Could not locate native workerd binary (set WORKERD_BIN)");
}

function listenFreePort(resolvePort: (p: number) => void, rejectPort: (e: Error) => void): void {
  const srv = createServer();
  srv.on("error", rejectPort);
  srv.listen(0, LOOP_HOST, () => {
    const addr = srv.address();
    const port = typeof addr === "object" && addr !== null ? addr.port : 0;
    srv.close(() => {
      resolvePort(port);
    });
  });
}

function findFreePort(): Promise<number> {
  return new Promise(listenFreePort);
}

async function findFreePorts(count: number, acc: number[] = []): Promise<number[]> {
  if (acc.length >= count) return acc;
  acc.push(await findFreePort());
  return findFreePorts(count, acc);
}

function percentile(sorted: ReadonlyArray<number>, p: number): number {
  if (sorted.length === 0) return 0;
  const idx = Math.min(sorted.length - 1, Math.floor((sorted.length - 1) * p));
  return sorted[idx] ?? 0;
}

function round2(n: number): number {
  return Math.round(n * 100) / 100;
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null;
}

function readRssKb(pid: number): number {
  const res = Bun.spawnSync(["ps", "-o", "rss=", "-p", String(pid)], { stdout: "pipe" });
  const parsed = Number.parseInt(new TextDecoder().decode(res.stdout).trim(), 10);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : 0;
}

async function pollHealthUntilReady(url: string, deadlineMs: number): Promise<void> {
  if (Date.now() >= deadlineMs) {
    throw new Error(`workerd did not become healthy at ${url}`);
  }
  try {
    const resp = await fetch(url, { signal: AbortSignal.timeout(1000) });
    if (resp.ok) return;
  } catch {
    // Socket not yet bound; retry until deadline.
  }
  await Bun.sleep(10);
  return pollHealthUntilReady(url, deadlineMs);
}

async function fetchTimedMs(url: string): Promise<number> {
  const t0 = Bun.nanoseconds();
  const resp = await fetch(url, { signal: AbortSignal.timeout(30_000) });
  await resp.text();
  if (!resp.ok) throw new Error(`workerd HTTP ${resp.status} for ${url}`);
  return (Bun.nanoseconds() - t0) / 1e6;
}

async function collectSamples(url: string, count: number, acc: number[] = []): Promise<number[]> {
  if (acc.length >= count) return acc;
  acc.push(await fetchTimedMs(url));
  return collectSamples(url, count, acc);
}

async function measureOpStats(port: number, name: string, targetN: number, rounds = 9): Promise<OpStats> {
  const warmN = Math.max(100, Math.floor(targetN / 5));
  const warmUrl = `http://${LOOP_HOST}:${port}/op?name=${name}&n=${warmN}`;
  await fetchTimedMs(warmUrl);
  await fetchTimedMs(warmUrl);

  const noopUrl = `http://${LOOP_HOST}:${port}/op?name=noop&n=0`;
  const opUrl = `http://${LOOP_HOST}:${port}/op?name=${name}&n=${targetN}`;
  const baseSamples = (await collectSamples(noopUrl, 5)).sort((a, b) => a - b);
  const baseMedianMs = percentile(baseSamples, 0.5);
  const workSamples = await collectSamples(opUrl, rounds);
  const perOpNs = workSamples
    .map((ms) => (Math.max(0.001, ms - baseMedianMs) * 1e6) / targetN)
    .sort((a, b) => a - b);

  const p50Ns = round2(percentile(perOpNs, 0.5));
  const p95Ns = round2(percentile(perOpNs, 0.95));
  const p99Ns = round2(percentile(perOpNs, 0.99));
  const opsPerSec = Math.round(1e9 / Math.max(1, p50Ns));
  return { p50Ns, p95Ns, p99Ns, opsPerSec };
}

function getHeapUsedBytes(inspectorPort: number, serviceName: string): Promise<number> {
  return new Promise((resolveHeap, rejectHeap) => {
    const ws = new WebSocket(`ws://${LOOP_HOST}:${inspectorPort}/${serviceName}`);
    const timer = setTimeout(() => {
      ws.close();
      rejectHeap(new Error(`CDP timeout for ${serviceName}`));
    }, 5000);
    ws.onopen = () => {
      ws.send(JSON.stringify({ id: 1, method: "Runtime.getHeapUsage" }));
    };
    ws.onmessage = (ev) => {
      const parsed: unknown = JSON.parse(String(ev.data));
      if (isRecord(parsed) && parsed.id === 1) {
        clearTimeout(timer);
        ws.close();
        const result = isRecord(parsed.result) ? parsed.result : undefined;
        const used = typeof result?.usedSize === "number" ? result.usedSize : 0;
        resolveHeap(used);
      }
    };
    ws.onerror = () => {
      clearTimeout(timer);
      rejectHeap(new Error(`CDP WebSocket error for ${serviceName}`));
    };
  });
}

function runCmdCapture(cmd: ReadonlyArray<string>, cwd: string): string {
  const proc = Bun.spawnSync([...cmd], { cwd, stdout: "pipe", stderr: "pipe" });
  if (proc.exitCode !== 0) {
    const stderr = new TextDecoder().decode(proc.stderr);
    throw new Error(`Command failed (${cmd.join(" ")}): ${stderr}`);
  }
  return new TextDecoder().decode(proc.stdout);
}

function assertEq(actual: unknown, expected: unknown, label: string): void {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    throw new Error(`Parity failure [${label}]: actual=${a} expected=${e}`);
  }
}

async function computeExpectedSha256Hex(input: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(input));
  return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
}

function speedup(base: OpStats, fast: OpStats): number {
  return round2(base.p50Ns / Math.max(0.01, fast.p50Ns));
}

async function runSuiteAJsgPrimitives(workerdBin: string) {
  const workerJs = runCmdCapture(
    ["cargo", "gc", "run", "-j", "2", "--quiet", "-p", "alloyc-target-workerd", "--example", "emit_workerd_harness"],
    REPO_ROOT,
  );
  const dir = await mkdtemp(join(tmpdir(), "ak-workerd-suite-a-"));
  const port = await findFreePort();
  const cfgPath = join(dir, "config.capnp");
  await writeFile(join(dir, "worker.mjs"), workerJs, "utf8");
  await writeFile(
    cfgPath,
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "main", worker = .mainWorker) ],
  sockets = [ (name = "http", address = "${LOOP_HOST}:${port}", http = (), service = "main") ],
);
const mainWorker :Workerd.Worker = (
  modules = [ (name = "worker.mjs", esModule = embed "worker.mjs") ],
  compatibilityDate = "2026-03-15",
);
`,
    "utf8",
  );

  const proc = Bun.spawn([workerdBin, "serve", cfgPath], { stdout: "ignore", stderr: "pipe" });
  try {
    await pollHealthUntilReady(`http://${LOOP_HOST}:${port}/health`, Date.now() + 15_000);

    const verifyResp = await fetch(`http://${LOOP_HOST}:${port}/verify`, {
      signal: AbortSignal.timeout(10_000),
    });
    const verify: unknown = await verifyResp.json();
    if (!isRecord(verify)) throw new Error("Expected JSON object from /verify");

    const shaExpected = await computeExpectedSha256Hex("alloykit-workerd");
    assertEq(verify.jsonOkMatch, true, "Response.json fast-path parity");
    assertEq(verify.jsonHoistedDynMatch, true, "hoisted Headers+ResponseInit dyn JSON parity");
    assertEq(verify.jsonHoistedStaticMatch, true, "hoisted Headers+ResponseInit static JSON parity");
    assertEq(verify.jsonCreatedOk, true, "Response.json status+headers parity");
    assertEq(verify.jsonStaticOk, true, "pre-serialized static JSON parity");
    assertEq(verify.redirectOk, true, "Response.redirect parity");
    assertEq(verify.strictThrows, true, "StrictFetchTypeError throws TypeError on undefined");
    assertEq(verify.dispatch6Ok, true, "6-arm inline if dispatch parity");
    assertEq(verify.dispatch16Ok, true, "16-arm NullProtoIntSwitch + __proto__ parity");
    assertEq(verify.dispatch32Ok, true, "32-arm NullProtoIntSwitch + __proto__ parity");
    assertEq(verify.ownedReclaim, { sum: 42, detached: true, byteLength: 0 }, "owned buffer reclaim");
    assertEq(verify.dynOwned, { first: 77, detached: true, byteLength: 0 }, "dynamic owned buffer reclaim");
    assertEq(verify.dynBorrowedPreserved, true, "borrowed caller ArrayBuffer preserved");
    assertEq(verify.dropRes, { summary: 262144, cleared: true }, "pre_await_drop clears dead binding");
    assertEq(verify.urlCanParseMatch, true, "URL.canParse parity");
    assertEq(verify.urlPathnameMatch, true, "zero-alloc URL pathname parity");
    assertEq(verify.queryScanMatch, true, "zero-alloc single-key query scan parity");
    assertEq(verify.codecMatch, true, "hoisted TextEncoder.encodeInto + TextDecoder parity");
    assertEq(verify.subarrayZeroCopy, true, "zero-copy Uint8Array.subarray parity");
    assertEq(verify.cloneMatch, true, "monomorphic shape clone parity");
    assertEq(verify.abortOk, true, "AbortSignal.timeout parity");
    assertEq(verify.digestHex, shaExpected, "Web Crypto SHA-256 parity");
    assertEq(verify.streamDigestMatch, true, "crypto.DigestStream parity");
    assertEq(verify.uuidValid, true, "crypto.randomUUID format");
    assertEq(verify.streamsMatch, true, "FixedLengthStream & IdentityTransformStream parity");
    assertEq(verify.htmlRewriterOk, true, "HTMLRewriter streaming transform parity");
    assertEq(verify.holeCount, 3, "array hole check parity");
    assertEq(verify.objSum, 42, "Object.entries for-in loop parity");

    const jsonFresh = await measureOpStats(port, "json_fresh_base", 8_000);
    const jsonRespJson = await measureOpStats(port, "json_response_json", 8_000);
    const jsonHoistedDyn = await measureOpStats(port, "json_hoisted_dyn", 8_000);
    const jsonHoistedStatic = await measureOpStats(port, "json_hoisted_static", 8_000);

    const redirFast = await measureOpStats(port, "redirect_fast", 8_000);
    const redirBase = await measureOpStats(port, "redirect_base", 8_000);

    const d16NullProto = await measureOpStats(port, "dispatch16_nullproto", 200_000);
    const d16Map = await measureOpStats(port, "dispatch16_map", 200_000);
    const d16Linear = await measureOpStats(port, "dispatch16_linear", 200_000);

    const d32NullProto = await measureOpStats(port, "dispatch32_nullproto", 200_000);
    const d32Map = await measureOpStats(port, "dispatch32_map", 200_000);

    const urlCanParseFast = await measureOpStats(port, "url_canparse_fast", 40_000);
    const urlCanParseBase = await measureOpStats(port, "url_canparse_base", 20_000);

    const pathnameFast = await measureOpStats(port, "pathname_fast", 100_000);
    const pathnameBase = await measureOpStats(port, "pathname_base", 40_000);

    const queryFast = await measureOpStats(port, "query_fast", 100_000);
    const queryUsp = await measureOpStats(port, "query_usp", 30_000);
    const queryUrl = await measureOpStats(port, "query_url", 30_000);

    const teFresh = await measureOpStats(port, "te_fresh", 20_000);
    const teHoisted = await measureOpStats(port, "te_hoisted", 40_000);
    const teEncodeInto = await measureOpStats(port, "te_encode_into", 50_000);
    const tdFresh = await measureOpStats(port, "td_fresh", 20_000);
    const tdHoisted = await measureOpStats(port, "td_hoisted", 50_000);

    const cloneStructured = await measureOpStats(port, "clone_structured", 20_000);
    const cloneMono = await measureOpStats(port, "clone_mono", 200_000);

    const u8Slice = await measureOpStats(port, "u8_slice", 20_000);
    const u8Subarray = await measureOpStats(port, "u8_subarray", 200_000);

    const abortTimeout = await measureOpStats(port, "abort_timeout", 2_000);
    const abortController = await measureOpStats(port, "abort_controller", 2_000);

    const streamIdentity = await measureOpStats(port, "stream_identity", 150, 7);
    const streamFixed = await measureOpStats(port, "stream_fixed", 150, 7);
    const streamStandard = await measureOpStats(port, "stream_standard", 150, 7);

    return {
      parityPassed: true,
      parityChecks: 28,
      emittedBytes: workerJs.length,
      benchmarks: {
        jsonResponse: {
          freshObjectHeaders: jsonFresh,
          responseJson1Arg: jsonRespJson,
          hoistedHeadersDynamic: jsonHoistedDyn,
          hoistedHeadersStatic: jsonHoistedStatic,
          responseJsonVsFreshSpeedup: speedup(jsonFresh, jsonRespJson),
          hoistedDynVsFreshSpeedup: speedup(jsonFresh, jsonHoistedDyn),
          hoistedStaticVsFreshSpeedup: speedup(jsonFresh, jsonHoistedStatic),
        },
        redirect: {
          nativeResponseRedirect: redirFast,
          newResponseHeaders: redirBase,
          speedup: speedup(redirBase, redirFast),
        },
        stringDispatch16: {
          nullProtoIntSwitch: d16NullProto,
          mapIntSwitch: d16Map,
          linearScan: d16Linear,
          vsMapSpeedup: speedup(d16Map, d16NullProto),
          vsLinearSpeedup: speedup(d16Linear, d16NullProto),
        },
        stringDispatch32: {
          nullProtoIntSwitch: d32NullProto,
          mapIntSwitch: d32Map,
          vsMapSpeedup: speedup(d32Map, d32NullProto),
        },
        urlCanParse: {
          nativeUrlCanParse: urlCanParseFast,
          tryNewUrl: urlCanParseBase,
          speedup: speedup(urlCanParseBase, urlCanParseFast),
        },
        urlPathname: {
          zeroAllocSlice: pathnameFast,
          newUrlPathname: pathnameBase,
          speedup: speedup(pathnameBase, pathnameFast),
        },
        queryParamGet: {
          zeroAllocScan: queryFast,
          urlSearchParams: queryUsp,
          newUrlSearchParams: queryUrl,
          vsUrlSearchParamsSpeedup: speedup(queryUsp, queryFast),
          vsNewUrlSpeedup: speedup(queryUrl, queryFast),
        },
        textCodecs: {
          textEncoderFresh: teFresh,
          textEncoderHoisted: teHoisted,
          textEncoderEncodeInto: teEncodeInto,
          textDecoderFresh: tdFresh,
          textDecoderHoisted: tdHoisted,
          encodeIntoVsFreshSpeedup: speedup(teFresh, teEncodeInto),
          decoderHoistedVsFreshSpeedup: speedup(tdFresh, tdHoisted),
        },
        objectClone: {
          structuredClone: cloneStructured,
          monomorphicLiteral: cloneMono,
          speedup: speedup(cloneStructured, cloneMono),
        },
        byteView32KiB: {
          uint8SliceCopy: u8Slice,
          uint8SubarrayZeroCopy: u8Subarray,
          speedup: speedup(u8Slice, u8Subarray),
        },
        abortTimeout: {
          abortSignalTimeout: abortTimeout,
          abortControllerTimer: abortController,
          speedup: speedup(abortController, abortTimeout),
        },
        streams64KiB: {
          identityTransformStream: streamIdentity,
          fixedLengthStream: streamFixed,
          standardTransformStream: streamStandard,
          identityVsStandardSpeedup: speedup(streamStandard, streamIdentity),
          fixedVsStandardSpeedup: speedup(streamStandard, streamFixed),
        },
      },
    };
  } finally {
    proc.kill("SIGKILL");
    await rm(dir, { recursive: true, force: true });
  }
}

async function measureIsolateBoot16Once(
  workerdBin: string,
  dir: string,
  fileName: string,
): Promise<{ readonly bootMs: number; readonly rssKb: number }> {
  const ports = await findFreePorts(ISOLATE_REPLICAS);
  const names = ports.map((_, i) => `iso${i}`);
  const capnp = `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [${names.map((n) => `(name = "${n}", worker = .w${n})`).join(",")}],
  sockets = [${names.map((n, i) => `(name = "s${i}", address = "${LOOP_HOST}:${ports[i]}", http = (), service = "${n}")`).join(",")}],
);
${names.map((n) => `const w${n} :Workerd.Worker = (modules = [(name = "w.mjs", esModule = embed "${fileName}")], compatibilityDate = "2026-03-15");`).join("\n")}
`;
  const cfgPath = join(dir, `boot-${fileName}.capnp`);
  await writeFile(cfgPath, capnp, "utf8");
  const t0 = Bun.nanoseconds();
  const proc = Bun.spawn([workerdBin, "serve", cfgPath], { cwd: dir, stdout: "ignore", stderr: "pipe" });
  try {
    const deadline = Date.now() + 15_000;
    await Promise.all(ports.map((p) => pollHealthUntilReady(`http://${LOOP_HOST}:${p}/ping`, deadline)));
    const bootMs = (Bun.nanoseconds() - t0) / 1e6;
    const rssKb = readRssKb(proc.pid);
    return { bootMs, rssKb };
  } finally {
    proc.kill("SIGKILL");
  }
}

async function runBoot16Trials(
  workerdBin: string,
  dir: string,
  fileName: string,
  remaining: number,
  acc: Array<{ readonly bootMs: number; readonly rssKb: number }> = [],
): Promise<{ readonly boot16Ms: number; readonly rss16Kb: number }> {
  if (remaining <= 0) {
    const boots = acc.map((r) => r.bootMs).sort((a, b) => a - b);
    const rsses = acc.map((r) => r.rssKb).sort((a, b) => a - b);
    return {
      boot16Ms: round2(percentile(boots, 0.5)),
      rss16Kb: Math.round(percentile(rsses, 0.5)),
    };
  }
  acc.push(await measureIsolateBoot16Once(workerdBin, dir, fileName));
  return runBoot16Trials(workerdBin, dir, fileName, remaining - 1, acc);
}

async function runSuiteBColdStart(workerdBin: string) {
  const dir = await mkdtemp(join(tmpdir(), "ak-workerd-boot16-"));
  try {
    await writeFile(
      join(dir, "empty.mjs"),
      `export default { fetch() { return new Response("ok"); } };`,
      "utf8",
    );
    await writeFile(
      join(dir, "hoisted.mjs"),
      `const TE = new TextEncoder(), TD = new TextDecoder();
const H_JSON = new Headers({ "content-type": "application/json" });
const H_TEXT = new Headers({ "content-type": "text/plain; charset=UTF-8" });
const INIT_200 = { status: 200, headers: H_JSON };
const RT = Object.assign(Object.create(null), Object.fromEntries(Array.from({ length: 32 }, (_, i) => ["/r/" + i, i])));
export default { fetch() { return new Response("ok", INIT_200); } };`,
      "utf8",
    );
    const emptyRes = await runBoot16Trials(workerdBin, dir, "empty.mjs", 3);
    const hoistedRes = await runBoot16Trials(workerdBin, dir, "hoisted.mjs", 3);
    return {
      isolateReplicas: ISOLATE_REPLICAS,
      empty: emptyRes,
      hoistedJsgPrealloc: hoistedRes,
      deltaBootPerIsolateMs: round2((hoistedRes.boot16Ms - emptyRes.boot16Ms) / ISOLATE_REPLICAS),
      deltaRssPerIsolateKb: round2((hoistedRes.rss16Kb - emptyRes.rss16Kb) / ISOLATE_REPLICAS),
    };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

const E2E_DRIVER_SRC = `
import app from "./app.mjs";

const VALID_ITEM = JSON.stringify({ sku: "widget-99", region: "eu" });
const INVALID_ITEM = JSON.stringify({ sku: "x", region: "eu" });

export default {
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/health") return new Response("ok");
    if (u.pathname === "/verify") {
      const r1 = await app.fetch(new Request("http://localhost/health"));
      const r2 = await app.fetch(new Request("http://localhost/users/alice?role=admin"));
      const r3 = await app.fetch(new Request("http://localhost/users/bob?role=guest"));
      const r4 = await app.fetch(new Request("http://localhost/items", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: VALID_ITEM,
      }));
      const r5 = await app.fetch(new Request("http://localhost/items", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: INVALID_ITEM,
      }));
      const r6 = await app.fetch(new Request("http://localhost/missing"));
      return Response.json({
        health: [r1.status, r1.headers.get("content-type"), await r1.text()],
        userAdmin: [r2.status, r2.headers.get("content-type"), await r2.text()],
        userGuest: [r3.status, r3.headers.get("content-type"), await r3.text()],
        postValid: [r4.status, r4.headers.get("content-type"), await r4.text()],
        postInvalid: [r5.status, r5.headers.get("content-type"), await r5.text()],
        notFound: [r6.status, await r6.text()],
      });
    }
    if (u.pathname === "/op") {
      const name = u.searchParams.get("name") || "noop";
      const n = Number(u.searchParams.get("n") || "0");
      if (name === "noop") return new Response("0");
      let acc = 0;
      const healthReq = new Request("http://localhost/health");
      const userReq = new Request("http://localhost/users/alice?role=admin");
      const missReq = new Request("http://localhost/missing");
      if (name === "static_get") {
        for (let i = 0; i < n; i++) {
          const r = app.fetch(healthReq);
          acc += (r instanceof Promise ? (await r).status : r.status);
        }
      } else if (name === "param_get") {
        for (let i = 0; i < n; i++) {
          const r = app.fetch(userReq);
          acc += (r instanceof Promise ? (await r).status : r.status);
        }
      } else if (name === "not_found") {
        for (let i = 0; i < n; i++) {
          const r = app.fetch(missReq);
          acc += (r instanceof Promise ? (await r).status : r.status);
        }
      } else if (name === "post_valid") {
        for (let i = 0; i < n; i++) {
          const r = await app.fetch(new Request("http://localhost/items", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: VALID_ITEM,
          }));
          acc += r.status;
        }
      }
      return new Response(String(acc));
    }
    return new Response("404", { status: 404 });
  },
};
`;

async function runE2EBundleOnWorkerd(workerdBin: string, appJs: string, label: string) {
  const dir = await mkdtemp(join(tmpdir(), `ak-workerd-e2e-${label}-`));
  const httpPort = await findFreePort();
  const inspectorPort = await findFreePort();
  const cfgPath = join(dir, "config.capnp");
  await writeFile(join(dir, "app.mjs"), appJs, "utf8");
  await writeFile(join(dir, "driver.mjs"), E2E_DRIVER_SRC, "utf8");
  await writeFile(
    cfgPath,
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "main", worker = .mainWorker) ],
  sockets = [ (name = "http", address = "${LOOP_HOST}:${httpPort}", http = (), service = "main") ],
);
const mainWorker :Workerd.Worker = (
  modules = [
    (name = "driver.mjs", esModule = embed "driver.mjs"),
    (name = "app.mjs", esModule = embed "app.mjs"),
  ],
  compatibilityDate = "2026-03-15",
);
`,
    "utf8",
  );

  const proc = Bun.spawn(
    [workerdBin, "serve", `--inspector-addr=${LOOP_HOST}:${inspectorPort}`, cfgPath],
    { stdout: "ignore", stderr: "pipe" },
  );
  try {
    await pollHealthUntilReady(`http://${LOOP_HOST}:${httpPort}/health`, Date.now() + 15_000);
    const verifyResp = await fetch(`http://${LOOP_HOST}:${httpPort}/verify`, {
      signal: AbortSignal.timeout(10_000),
    });
    const verify: unknown = await verifyResp.json();
    const heapBytes = await getHeapUsedBytes(inspectorPort, "main");
    const staticGet = await measureOpStats(httpPort, "static_get", 8_000, 7);
    const paramGet = await measureOpStats(httpPort, "param_get", 8_000, 7);
    const notFound = await measureOpStats(httpPort, "not_found", 8_000, 7);
    const postValid = await measureOpStats(httpPort, "post_valid", 2_000, 7);
    return {
      verify,
      heapKb: round2(heapBytes / 1024),
      bytes: appJs.length,
      gzipBytes: gzipSync(Buffer.from(appJs, "utf8")).length,
      latency: { staticGet, paramGet, notFound, postValid },
    };
  } finally {
    proc.kill("SIGKILL");
    await rm(dir, { recursive: true, force: true });
  }
}

function resolveRealHonoZodNodeModules(): string | null {
  const candidates = [
    resolve(REPO_ROOT, "node_modules"),
    resolve(REPO_ROOT, "../main/node_modules"),
  ];
  for (const nm of candidates) {
    if (existsSync(join(nm, "hono/package.json")) && existsSync(join(nm, "zod/package.json"))) {
      return nm;
    }
  }
  return null;
}

async function buildRealHonoZodBundle(dir: string): Promise<string> {
  const nm = resolveRealHonoZodNodeModules();
  if (!nm) {
    throw new Error("Could not find hono + zod in node_modules for Suite C E2E benchmark");
  }
  const honoEntry = join(nm, "hono/dist/index.js");
  const zodEntry = join(nm, "zod/v4/index.js");
  const zodPath = existsSync(zodEntry) ? zodEntry : join(nm, "zod/index.js");
  const srcPath = join(dir, "real-worker-src.ts");
  await writeFile(
    srcPath,
    `import { Hono } from ${JSON.stringify(honoEntry)};
import { z } from ${JSON.stringify(zodPath)};

const APP_CONFIG = {
  version: "2.4.0",
  enableDebug: false,
  allowedRoles: ["admin", "editor", "viewer"],
};

const CreateItemSchema = z.object({
  sku: z.string().min(3),
  region: z.string().min(2),
});

const app = new Hono();
app.get("/health", (c) => {
  if (APP_CONFIG.enableDebug) {
    return c.json({ debug: true, version: APP_CONFIG.version });
  }
  return c.json({ ok: true, version: APP_CONFIG.version });
});
app.get("/users/:id", (c) => {
  const id = c.req.param("id");
  const role = c.req.query("role") ?? "viewer";
  const allowed = APP_CONFIG.allowedRoles.includes(role);
  return c.json({ id, role, allowed });
});
app.post("/items", async (c) => {
  const body = await c.req.json();
  const parsed = CreateItemSchema.safeParse(body);
  if (!parsed.success) {
    return c.json({ ok: false, error: "invalid_item" }, 400);
  }
  return c.json({ ok: true, item: parsed.data }, 201);
});

export default app;
`,
    "utf8",
  );
  const built = await Bun.build({
    entrypoints: [srcPath],
    target: "browser",
    format: "esm",
    minify: true,
  });
  if (!built.success || built.outputs.length === 0) {
    throw new Error(`Bun.build failed: ${built.logs.map(String).join("\n")}`);
  }
  const out = built.outputs[0];
  if (!out) throw new Error("Bun.build returned no output");
  return out.text();
}

function resolveAlloycBin(): string {
  const candidates = [
    process.env.ALLOYC_BIN,
    resolve(REPO_ROOT, "target/release/alloyc"),
    resolve(REPO_ROOT, "../main/target/release/alloyc"),
  ].filter((c): c is string => Boolean(c));
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  runCmdCapture(["cargo", "gc", "build", "-j", "2", "--release", "-p", "alloyc-cli"], REPO_ROOT);
  return resolve(REPO_ROOT, "target/release/alloyc");
}

async function runSuiteCE2E(workerdBin: string) {
  const alloycBin = resolveAlloycBin();
  const dir = await mkdtemp(join(tmpdir(), "ak-workerd-compile-"));
  try {
    const bundleCode = await buildRealHonoZodBundle(dir);
    const inPath = join(dir, "worker.mjs");
    const outPath = join(dir, "worker.opt.mjs");
    await writeFile(inPath, bundleCode, "utf8");
    const statsProc = Bun.spawnSync(
      [alloycBin, inPath, "-o", outPath, "--target", "cloudflare-workerd-v8", "--json"],
      { cwd: REPO_ROOT, stdout: "pipe", stderr: "pipe" },
    );
    if (statsProc.exitCode !== 0) {
      throw new Error(`alloyc failed: ${new TextDecoder().decode(statsProc.stderr)}`);
    }
    const compiledJs = await Bun.file(outPath).text();
    const nativeRes = await runE2EBundleOnWorkerd(workerdBin, bundleCode, "native");
    const compiledRes = await runE2EBundleOnWorkerd(workerdBin, compiledJs, "compiled");

    assertEq(compiledRes.verify, nativeRes.verify, "End-to-end workerd HTTP parity");
    if (compiledJs.includes("SmartRouter") || compiledJs.includes("HonoBase")) {
      throw new Error("Expected Hono router classes to be erased in compiled workerd bundle");
    }

    return {
      parityPassed: true,
      sourceKind: "real-hono-5+zod-4",
      native: {
        bytes: nativeRes.bytes,
        gzipBytes: nativeRes.gzipBytes,
        heapKb: nativeRes.heapKb,
        latency: nativeRes.latency,
      },
      compiled: {
        bytes: compiledRes.bytes,
        gzipBytes: compiledRes.gzipBytes,
        heapKb: compiledRes.heapKb,
        latency: compiledRes.latency,
      },
      speedups: {
        sizeReductionPct: round2(((nativeRes.bytes - compiledRes.bytes) / nativeRes.bytes) * 100),
        gzipReductionPct: round2(((nativeRes.gzipBytes - compiledRes.gzipBytes) / nativeRes.gzipBytes) * 100),
        heapReductionPct: round2(((nativeRes.heapKb - compiledRes.heapKb) / Math.max(0.01, nativeRes.heapKb)) * 100),
        staticGet: speedup(nativeRes.latency.staticGet, compiledRes.latency.staticGet),
        paramGet: speedup(nativeRes.latency.paramGet, compiledRes.latency.paramGet),
        notFound: speedup(nativeRes.latency.notFound, compiledRes.latency.notFound),
        postValid: speedup(nativeRes.latency.postValid, compiledRes.latency.postValid),
      },
    };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

async function runSuiteADynamicPathnameDispatch(workerdBin: string) {
  const sizes = [8, 16, 32, 64, 128];
  const makeDispatchers = (n: number) => {
    const keys = Array.from({ length: n }, (_, i) => `/api/v1/svc${i % 4}/res-${i}`);
    const nullEntries = keys.map((k, i) => `${JSON.stringify(k)}:${i}`).join(",");
    const mapEntries = keys.map((k, i) => `[${JSON.stringify(k)},${i}]`).join(",");
    const cases = keys.map((_, i) => `case ${i}:return ${i};`).join("");
    const ifChain = keys
      .map((k, i) => `${i === 0 ? "if" : "else if"}(p===${JSON.stringify(k)})return ${i};`)
      .join("");
    const urls = [...keys.map((k) => `https://worker.example.com${k}?t=1`), "https://worker.example.com/api/v1/not-found?t=1"];
    return `
const NULL_${n} = Object.assign(Object.create(null), {${nullEntries}});
const MAP_${n} = new Map([${mapEntries}]);
function dispNull_${n}(p) { switch (NULL_${n}[p]) { ${cases} default: return -1; } }
function dispMap_${n}(p) { switch (MAP_${n}.get(p)) { ${cases} default: return -1; } }
function dispIf_${n}(p) { ${ifChain} return -1; }
const URLS_${n} = ${JSON.stringify(urls)};
`;
  };

  const workerJs = `
function extractPath(u) {
  const s = u.indexOf("://"), a = s === -1 ? 0 : u.indexOf("/", s + 3);
  if (a === -1) return "/";
  const q = u.indexOf("?", a);
  return q === -1 ? u.slice(a) : u.slice(a, q);
}
function dynPath(baseUrl, salt) {
  return extractPath(baseUrl + "&x=" + salt);
}
${sizes.map(makeDispatchers).join("\n")}
const OPS = {
  ${sizes
    .map(
      (n) => `
  "overhead_${n}": (iters) => { let a = 0; const us = URLS_${n}, len = us.length; for (let i = 0; i < iters; i++) a += dynPath(us[i % len], i & 7).length; return a; },
  "null_${n}": (iters) => { let a = 0; const us = URLS_${n}, len = us.length; for (let i = 0; i < iters; i++) a += dispNull_${n}(dynPath(us[i % len], i & 7)); return a; },
  "map_${n}": (iters) => { let a = 0; const us = URLS_${n}, len = us.length; for (let i = 0; i < iters; i++) a += dispMap_${n}(dynPath(us[i % len], i & 7)); return a; },
  "if_${n}": (iters) => { let a = 0; const us = URLS_${n}, len = us.length; for (let i = 0; i < iters; i++) a += dispIf_${n}(dynPath(us[i % len], i & 7)); return a; },
  `,
    )
    .join("")}
};
export default {
  fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/health") return new Response("ok");
    if (u.pathname === "/op") {
      const name = u.searchParams.get("name") || "noop";
      const n = Number(u.searchParams.get("n") || "0");
      if (name === "noop") return new Response("0");
      return new Response(String(OPS[name](n)));
    }
    return new Response("404", { status: 404 });
  },
};
`;

  const dir = await mkdtemp(join(tmpdir(), "ak-workerd-dyn-disp-"));
  const port = await findFreePort();
  const cfgPath = join(dir, "config.capnp");
  await writeFile(join(dir, "worker.mjs"), workerJs, "utf8");
  await writeFile(
    cfgPath,
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "main", worker = .mainWorker) ],
  sockets = [ (name = "http", address = "${LOOP_HOST}:${port}", http = (), service = "main") ],
);
const mainWorker :Workerd.Worker = (
  modules = [ (name = "worker.mjs", esModule = embed "worker.mjs") ],
  compatibilityDate = "2026-03-15",
);
`,
    "utf8",
  );

  const proc = Bun.spawn([workerdBin, "serve", cfgPath], { stdout: "ignore", stderr: "pipe" });
  try {
    await pollHealthUntilReady(`http://${LOOP_HOST}:${port}/health`, Date.now() + 15_000);
    const results: Record<
      string,
      {
        overheadP50Ns: number;
        nullProtoNetNs: number;
        mapNetNs: number;
        ifChainNetNs: number;
        nullVsMapSpeedup: number;
        nullVsIfSpeedup: number;
        winner: string;
      }
    > = {};
    for (const sz of sizes) {
      const iters = 120_000;
      const ov = await measureOpStats(port, `overhead_${sz}`, iters);
      const np = await measureOpStats(port, `null_${sz}`, iters);
      const mp = await measureOpStats(port, `map_${sz}`, iters);
      const ic = await measureOpStats(port, `if_${sz}`, iters);
      const npNet = round2(Math.max(0.01, np.p50Ns - ov.p50Ns));
      const mpNet = round2(Math.max(0.01, mp.p50Ns - ov.p50Ns));
      const icNet = round2(Math.max(0.01, ic.p50Ns - ov.p50Ns));
      results[`routes_${sz}`] = {
        overheadP50Ns: ov.p50Ns,
        nullProtoNetNs: npNet,
        mapNetNs: mpNet,
        ifChainNetNs: icNet,
        nullVsMapSpeedup: round2(mpNet / npNet),
        nullVsIfSpeedup: round2(icNet / npNet),
        winner: npNet <= mpNet ? "NullProtoIntSwitch" : "MapIntSwitch",
      };
    }
    return results;
  } finally {
    proc.kill("SIGKILL");
    await rm(dir, { recursive: true, force: true });
  }
}

async function main() {
  const workerdBin = resolveWorkerdBin();
  console.log(`[target-workerd] Using native workerd: ${workerdBin}`);
  const suiteA = await runSuiteAJsgPrimitives(workerdBin);
  const suiteADynDispatch = await runSuiteADynamicPathnameDispatch(workerdBin);
  const suiteB = await runSuiteBColdStart(workerdBin);
  const suiteC = await runSuiteCE2E(workerdBin);

  const report = {
    generatedAt: new Date().toISOString(),
    target: "cloudflare-workerd-v8",
    platform: `${platform()}-${arch()}`,
    workerdBin,
    suiteA_jsg_primitives: suiteA,
    suiteA2_dynamic_pathname_dispatch: suiteADynDispatch,
    suiteB_cold_start_16iso: suiteB,
    suiteC_e2e_hono_zod: suiteC,
  };

  await mkdir(resolve(REPO_ROOT, "bench/results"), { recursive: true });
  await writeFile(RESULTS_PATH, `${JSON.stringify(report, null, 2)}\n`, "utf8");
  console.log(JSON.stringify(report, null, 2));
}

await main();
