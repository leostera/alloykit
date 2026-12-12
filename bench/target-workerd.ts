/**
 * Real Cloudflare `workerd` V8 verification & microbenchmark harness for
 * `alloyc-target-workerd` (`cloudflare-workerd-v8`).
 *
 * Runs two suites against the native `workerd` binary:
 *   Suite A: Live `WorkerdTarget` lowering primitives emitted by
 *            `crates/alloyc-target-workerd/examples/emit_workerd_harness.rs`
 *            (100% parity gate + high-resolution external timing microbenchmarks).
 *   Suite B: End-to-end `alloyc --target cloudflare-workerd-v8` compilation of a
 *            multi-route Hono + Zod Worker bundle (100% HTTP parity + bundle size +
 *            V8 isolate heap via CDP + request throughput on real `workerd`).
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
const EXPECTED_SHA256_HEX =
  "a9e532b99b2a1d194d9086600cf45136a6e1791188bf142289e5a65928378f98";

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

function median(values: ReadonlyArray<number>): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)] ?? 0;
}

function round2(n: number): number {
  return Math.round(n * 100) / 100;
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null;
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
  await Bun.sleep(15);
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

async function measureOpNs(port: number, name: string, targetN: number): Promise<number> {
  const warmN = Math.max(200, Math.floor(targetN / 5));
  const warmUrl = `http://${LOOP_HOST}:${port}/op?name=${name}&n=${warmN}`;
  await fetchTimedMs(warmUrl);
  await fetchTimedMs(warmUrl);

  const noopUrl = `http://${LOOP_HOST}:${port}/op?name=noop&n=0`;
  const opUrl = `http://${LOOP_HOST}:${port}/op?name=${name}&n=${targetN}`;
  const baseSamples = await collectSamples(noopUrl, 5);
  const workSamples = await collectSamples(opUrl, 5);
  const netMs = Math.max(0.001, median(workSamples) - median(baseSamples));
  return round2((netMs * 1e6) / targetN);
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

async function runSuiteAPrimitives(workerdBin: string) {
  const workerJs = runCmdCapture(
    ["cargo", "gc", "run", "--quiet", "-p", "alloyc-target-workerd", "--example", "emit_workerd_harness"],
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
    assertEq(verify.jsonCreatedOk, true, "Response.json status+headers parity");
    assertEq(verify.jsonStaticOk, true, "pre-serialized static JSON parity");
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
    assertEq(verify.digestHex, shaExpected || EXPECTED_SHA256_HEX, "Web Crypto SHA-256 parity");
    assertEq(verify.uuidValid, true, "crypto.randomUUID format");
    assertEq(verify.streamsMatch, true, "FixedLengthStream & IdentityTransformStream parity");
    assertEq(verify.holeCount, 3, "array hole check parity");
    assertEq(verify.objSum, 42, "Object.entries for-in loop parity");

    const jsonFastNs = await measureOpNs(port, "json_fast", 8_000);
    const jsonStaticNs = await measureOpNs(port, "json_static", 8_000);
    const jsonBaseNs = await measureOpNs(port, "json_base", 8_000);

    const d16NullProtoNs = await measureOpNs(port, "dispatch16_nullproto", 200_000);
    const d16MapNs = await measureOpNs(port, "dispatch16_map", 200_000);
    const d16LinearNs = await measureOpNs(port, "dispatch16_linear", 200_000);

    const d32NullProtoNs = await measureOpNs(port, "dispatch32_nullproto", 200_000);
    const d32MapNs = await measureOpNs(port, "dispatch32_map", 200_000);

    const urlCanParseFastNs = await measureOpNs(port, "url_canparse_fast", 50_000);
    const urlCanParseBaseNs = await measureOpNs(port, "url_canparse_base", 50_000);

    const pathnameFastNs = await measureOpNs(port, "pathname_fast", 100_000);
    const pathnameBaseNs = await measureOpNs(port, "pathname_base", 100_000);

    const streamIdentityNs = await measureOpNs(port, "stream_identity", 150);
    const streamFixedNs = await measureOpNs(port, "stream_fixed", 150);
    const streamStandardNs = await measureOpNs(port, "stream_standard", 150);

    return {
      parityPassed: true,
      emittedBytes: workerJs.length,
      benchmarks: {
        jsonResponse: {
          workerdResponseJsonNs: jsonFastNs,
          workerdPreSerializedNs: jsonStaticNs,
          baselineJsonStringifyNs: jsonBaseNs,
          fastVsBaselineSpeedup: round2(jsonBaseNs / Math.max(0.01, jsonFastNs)),
          staticVsBaselineSpeedup: round2(jsonBaseNs / Math.max(0.01, jsonStaticNs)),
        },
        stringDispatch16: {
          nullProtoIntSwitchNs: d16NullProtoNs,
          mapIntSwitchNs: d16MapNs,
          linearScanNs: d16LinearNs,
          vsMapSpeedup: round2(d16MapNs / Math.max(0.01, d16NullProtoNs)),
          vsLinearSpeedup: round2(d16LinearNs / Math.max(0.01, d16NullProtoNs)),
        },
        stringDispatch32: {
          nullProtoIntSwitchNs: d32NullProtoNs,
          mapIntSwitchNs: d32MapNs,
          vsMapSpeedup: round2(d32MapNs / Math.max(0.01, d32NullProtoNs)),
        },
        urlCanParse: {
          nativeUrlCanParseNs: urlCanParseFastNs,
          tryNewUrlNs: urlCanParseBaseNs,
          speedup: round2(urlCanParseBaseNs / Math.max(0.01, urlCanParseFastNs)),
        },
        urlPathname: {
          zeroAllocSliceNs: pathnameFastNs,
          newUrlPathnameNs: pathnameBaseNs,
          speedup: round2(pathnameBaseNs / Math.max(0.01, pathnameFastNs)),
        },
        streams64KiB: {
          identityTransformStreamNs: streamIdentityNs,
          fixedLengthStreamNs: streamFixedNs,
          standardTransformStreamNs: streamStandardNs,
          identityVsStandardSpeedup: round2(streamStandardNs / Math.max(0.01, streamIdentityNs)),
          fixedVsStandardSpeedup: round2(streamStandardNs / Math.max(0.01, streamFixedNs)),
        },
      },
    };
  } finally {
    proc.kill("SIGKILL");
    await rm(dir, { recursive: true, force: true });
  }
}

const E2E_WORKER_FIXTURE = `
class SmartRouter {
  constructor() {
    this.name = "SmartRouter";
    this.routes = [];
  }
  add(method, path, handler) {
    this.routes.push([method, path, handler]);
  }
  match(method, path) {
    for (let i = 0; i < this.routes.length; i++) {
      const [m, p, h] = this.routes[i];
      if (m !== method && m !== "ALL") continue;
      if (p === path) return { handler: h, params: {} };
      if (p.includes(":")) {
        const ps = p.split("/");
        const us = path.split("/");
        if (ps.length === us.length) {
          const params = {};
          let ok = true;
          for (let j = 0; j < ps.length; j++) {
            if (ps[j].startsWith(":")) params[ps[j].slice(1)] = decodeURIComponent(us[j]);
            else if (ps[j] !== us[j]) { ok = false; break; }
          }
          if (ok) return { handler: h, params };
        }
      }
    }
    return null;
  }
}
class HonoBase {
  constructor() {
    this.router = new SmartRouter();
    this.notFoundHandler = () => new Response("404 Not Found", { status: 404, headers: { "content-type": "text/plain; charset=UTF-8" } });
    this.errorHandler = () => new Response("Internal Server Error", { status: 500, headers: { "content-type": "text/plain; charset=UTF-8" } });
    this.fetch = (req, env, ctx) => this.dispatch(req, env, ctx);
  }
  get(path, handler) { this.router.add("GET", path, handler); return this; }
  post(path, handler) { this.router.add("POST", path, handler); return this; }
  dispatch(req, env, ctx) {
    const u = new URL(req.url);
    const m = this.router.match(req.method, u.pathname);
    if (!m) return this.notFoundHandler();
    const c = {
      req: {
        raw: req,
        param(k) { return k === undefined ? m.params : m.params[k]; },
        query(k) {
          if (k === undefined) return Object.fromEntries(u.searchParams.entries());
          return u.searchParams.has(k) ? u.searchParams.get(k) : undefined;
        },
        json() { return req.json(); },
      },
      json(data, status) {
        return new Response(JSON.stringify(data), { status: status || 200, headers: { "content-type": "application/json" } });
      },
      text(data, status) {
        return new Response(data, { status: status || 200, headers: { "content-type": "text/plain; charset=UTF-8" } });
      },
    };
    return m.handler(c);
  }
}
class Hono extends HonoBase {}

const __zod_global = { version: "4.0.0", sentinel: "ZOD_UNUSED_RUNTIME_BLOCK" };
function zString(min) {
  return {
    _zod: { def: { type: "string", checks: [{ _zod: { def: { check: "min_length", minimum: min } } }] } },
  };
}
function zObject(shape) {
  return {
    _zod: { def: { type: "object", shape } },
    safeParse(input) {
      if (typeof input !== "object" || input === null || Array.isArray(input)) {
        return { success: false, error: { issues: [{ code: "invalid_type", path: [], message: "Expected object" }] } };
      }
      const out = {};
      for (const k of Object.keys(shape)) {
        const v = input[k];
        const min = shape[k]._zod.def.checks[0]._zod.def.minimum;
        if (typeof v !== "string" || v.length < min) {
          return { success: false, error: { issues: [{ code: "too_small", path: [k], message: "Too small" }] } };
        }
        out[k] = v;
      }
      return { success: true, data: out };
    },
  };
}

const APP_CONFIG = {
  version: "2.4.0",
  enableDebug: false,
  allowedRoles: ["admin", "editor", "viewer"],
};

const CreateItemSchema = zObject({
  sku: zString(3),
  region: zString(2),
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

const worker = { fetch: app.fetch };
export { worker as default };
`;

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
        for (let i = 0; i < n; i++) acc += (await app.fetch(healthReq)).status;
      } else if (name === "param_get") {
        for (let i = 0; i < n; i++) acc += (await app.fetch(userReq)).status;
      } else if (name === "not_found") {
        for (let i = 0; i < n; i++) acc += (await app.fetch(missReq)).status;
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
    const staticGetNs = await measureOpNs(httpPort, "static_get", 6_000);
    const paramGetNs = await measureOpNs(httpPort, "param_get", 6_000);
    const notFoundNs = await measureOpNs(httpPort, "not_found", 6_000);
    const postValidNs = await measureOpNs(httpPort, "post_valid", 1_500);
    return {
      verify,
      heapKb: round2(heapBytes / 1024),
      bytes: appJs.length,
      gzipBytes: gzipSync(Buffer.from(appJs, "utf8")).length,
      latencyNs: { staticGetNs, paramGetNs, notFoundNs, postValidNs },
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

async function buildRealHonoZodBundle(dir: string): Promise<{ readonly code: string; readonly sourceKind: string }> {
  const nm = resolveRealHonoZodNodeModules();
  if (!nm) {
    return { code: E2E_WORKER_FIXTURE, sourceKind: "inline-fixture" };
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
    throw new Error(`Bun.build failed for real Hono+Zod bundle: ${built.logs.map(String).join("\n")}`);
  }
  const out = built.outputs[0];
  if (!out) throw new Error("Bun.build returned no output");
  return { code: await out.text(), sourceKind: "real-hono-5+zod-4" };
}

async function runSuiteBE2E(workerdBin: string) {
  runCmdCapture(["cargo", "gc", "build", "--release", "-p", "alloyc-cli"], REPO_ROOT);
  const alloycBin = resolve(REPO_ROOT, "target/release/alloyc");
  const dir = await mkdtemp(join(tmpdir(), "ak-workerd-compile-"));
  try {
    const built = await buildRealHonoZodBundle(dir);
    const inPath = join(dir, "worker.mjs");
    const outPath = join(dir, "worker.opt.mjs");
    await writeFile(inPath, built.code, "utf8");
    const statsProc = Bun.spawnSync(
      [alloycBin, inPath, "-o", outPath, "--target", "cloudflare-workerd-v8", "--json"],
      { cwd: REPO_ROOT, stdout: "pipe", stderr: "pipe" },
    );
    if (statsProc.exitCode !== 0) {
      throw new Error(`alloyc failed: ${new TextDecoder().decode(statsProc.stderr)}`);
    }
    const compiledJs = await Bun.file(outPath).text();
    const nativeRes = await runE2EBundleOnWorkerd(workerdBin, built.code, "native");
    const compiledRes = await runE2EBundleOnWorkerd(workerdBin, compiledJs, "compiled");

    assertEq(compiledRes.verify, nativeRes.verify, "End-to-end workerd HTTP parity");
    if (compiledJs.includes("SmartRouter") || compiledJs.includes("HonoBase")) {
      throw new Error("Expected Hono router classes to be erased in compiled workerd bundle");
    }

    return {
      parityPassed: true,
      sourceKind: built.sourceKind,
      native: {
        bytes: nativeRes.bytes,
        gzipBytes: nativeRes.gzipBytes,
        heapKb: nativeRes.heapKb,
        latencyNs: nativeRes.latencyNs,
      },
      compiled: {
        bytes: compiledRes.bytes,
        gzipBytes: compiledRes.gzipBytes,
        heapKb: compiledRes.heapKb,
        latencyNs: compiledRes.latencyNs,
      },
      speedups: {
        sizeReductionPct: round2(((nativeRes.bytes - compiledRes.bytes) / nativeRes.bytes) * 100),
        gzipReductionPct: round2(((nativeRes.gzipBytes - compiledRes.gzipBytes) / nativeRes.gzipBytes) * 100),
        heapReductionPct: round2(((nativeRes.heapKb - compiledRes.heapKb) / Math.max(0.01, nativeRes.heapKb)) * 100),
        staticGet: round2(nativeRes.latencyNs.staticGetNs / Math.max(0.01, compiledRes.latencyNs.staticGetNs)),
        paramGet: round2(nativeRes.latencyNs.paramGetNs / Math.max(0.01, compiledRes.latencyNs.paramGetNs)),
        notFound: round2(nativeRes.latencyNs.notFoundNs / Math.max(0.01, compiledRes.latencyNs.notFoundNs)),
        postValid: round2(nativeRes.latencyNs.postValidNs / Math.max(0.01, compiledRes.latencyNs.postValidNs)),
      },
    };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

async function main() {
  const workerdBin = resolveWorkerdBin();
  console.log(`[target-workerd] Using native workerd: ${workerdBin}`);
  const suiteA = await runSuiteAPrimitives(workerdBin);
  const suiteB = await runSuiteBE2E(workerdBin);

  const report = {
    generatedAt: new Date().toISOString(),
    target: "cloudflare-workerd-v8",
    platform: `${platform()}-${arch()}`,
    workerdBin,
    suiteA_primitives: suiteA,
    suiteB_e2e: suiteB,
  };

  await mkdir(resolve(REPO_ROOT, "bench/results"), { recursive: true });
  await writeFile(RESULTS_PATH, `${JSON.stringify(report, null, 2)}\n`, "utf8");
  console.log(JSON.stringify(report, null, 2));
}

await main();
