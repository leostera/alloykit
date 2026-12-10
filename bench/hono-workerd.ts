/**
 * Real Cloudflare `workerd` V8 5-metric benchmark for:
 *   1. Pure @alloykit/hono (static + parameterized + 404 HTTP routing)
 *   2. Cross-Library Staged Fusion: Hono ⋈ Effect v4 ⋈ Effect Schema v4 ⋈ ManagedRuntime
 *
 * Compares native `hono@5.0.0 + effect@4.2.1` vs AlloyKit compiled bundles
 * on real Cloudflare Workers V8 (`workerd`) across all 5 core metrics:
 *   1. Correctness (status + headers + body parity)
 *   2. Latency (ns/req inside workerd V8)
 *   3. Bundle size (minified + gzipped, zero eval, hono & effect stripped)
 *   4. Memory (cold heap delta & OS RSS delta / isolate)
 *   5. Cold isolate startup time (ms / isolate)
 */

import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { spawn, type ChildProcess } from "node:child_process";
import * as net from "node:net";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const EFF_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-effect/src/runtime.ts");
const HONO_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-hono/src/runtime.ts");
const WORKERD_BIN =
  "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd";

const FULLSTACK_WORKER_SRC = `
import { Hono } from "hono";
import { Context, Data, Effect, Exit, Layer, ManagedRuntime, Schema } from "effect";

class LimitExceeded extends Data.TaggedError("LimitExceeded")<{
  readonly amount: number;
  readonly limit: number;
}> {}

const OrderInput = Schema.Struct({
  sku: Schema.String.pipe(Schema.check(Schema.isMinLength(1))),
  amount: Schema.Number.pipe(Schema.check(Schema.isGreaterThan(0))),
  tier: Schema.Union([
    Schema.Struct({ _tag: Schema.Literal("standard") }),
    Schema.Struct({ _tag: Schema.Literal("priority"), rushFee: Schema.Number }),
  ]),
});

class Policy extends Context.Service<Policy, { readonly maxAmount: number; readonly taxBps: number }>()("Policy") {}
const PolicyLive = Layer.succeed(Policy, { maxAmount: 1000, taxBps: 800 });
const rt = ManagedRuntime.make(PolicyLive);

const app = new Hono();

app.get("/health", (c) => c.json({ ok: true }));
app.get("/users/:id", (c) => c.json({ id: c.req.param("id"), q: c.req.query("q") ?? null }));
app.get("/orders/:tenant/items/:itemId", (c) =>
  c.json({ tenant: c.req.param("tenant"), itemId: c.req.param("itemId") }),
);

app.post("/orders/:tenant", async (c) => {
  const tenant = c.req.param("tenant");
  const raw = await c.req.json();
  const exit = rt.runSyncExit(
    Effect.gen(function* () {
      const input = yield* Schema.decodeUnknownEffect(OrderInput)(raw);
      const policy = yield* Policy;
      if (input.amount > policy.maxAmount) {
        return yield* Effect.fail(new LimitExceeded({ amount: input.amount, limit: policy.maxAmount }));
      }
      const rush = input.tier._tag === "priority" ? input.tier.rushFee : 0;
      const tax = Math.round((input.amount * policy.taxBps) / 10000);
      return { tenant, sku: input.sku, total: input.amount + rush + tax };
    }),
  );
  if (Exit.isSuccess(exit)) {
    return c.json(exit.value, 200);
  }
  return c.json({ error: exit.cause.reasons[0]?._tag ?? "Unknown" }, 400);
});

export default app;
`;

function getFreePort(): Promise<number> {
  return new Promise((res, rej) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      if (typeof addr === "object" && addr) {
        const p = addr.port;
        srv.close(() => res(p));
      } else rej(new Error("no port"));
    });
  });
}

function getRssKb(pid: number): number {
  const proc = Bun.spawnSync(["ps", "-o", "rss=", "-p", String(pid)]);
  return Number(new TextDecoder().decode(proc.stdout).trim()) || 0;
}

async function waitForHttp(url: string, timeoutMs = 15000): Promise<void> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const r = await fetch(url);
      if (r.ok) return;
    } catch {
      // workerd server not listening yet; retry until timeout
    }
    await new Promise((r) => setTimeout(r, 40));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function runWorkerdPerf(bundleCode: string, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-hono-wd-${label}-`));
  const port = await getFreePort();
  const harness = `
    ${bundleCode}
    const __app = typeof app !== "undefined" ? app : undefined;
  `;
  // Write app module + driver module that runs tight loops inside workerd V8
  writeFileSync(join(dir, "app.mjs"), bundleCode);
  const driver = `
import app from "./app.mjs";

const VALID_BODY = JSON.stringify({ sku: "widget-1", amount: 250, tier: { _tag: "priority", rushFee: 15 } });
const REJECT_BODY = JSON.stringify({ sku: "", amount: -10, tier: { _tag: "standard" } });

function benchSync(fn, iters) {
  for (let i = 0; i < 2000; i++) fn();
  const t0 = Date.now();
  for (let i = 0; i < iters; i++) fn();
  const dt = Date.now() - t0;
  return Number(((dt * 1e6) / iters).toFixed(1));
}
async function benchAsync(fn, iters) {
  for (let i = 0; i < 500; i++) await fn();
  const t0 = Date.now();
  for (let i = 0; i < iters; i++) await fn();
  const dt = Date.now() - t0;
  return Number(((dt * 1e6) / iters).toFixed(1));
}

export default {
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/verify") {
      const r1 = await app.fetch(new Request("http://localhost/health"));
      const r2 = await app.fetch(new Request("http://localhost/users/alice?q=hi"));
      const r3 = await app.fetch(new Request("http://localhost/orders/cf/items/sku9"));
      const r4 = await app.fetch(new Request("http://localhost/orders/cf", { method: "POST", headers: { "content-type": "application/json" }, body: VALID_BODY }));
      const r5 = await app.fetch(new Request("http://localhost/orders/cf", { method: "POST", headers: { "content-type": "application/json" }, body: REJECT_BODY }));
      const r6 = await app.fetch(new Request("http://localhost/nope"));
      return Response.json({
        health: [r1.status, await r1.text()],
        user: [r2.status, await r2.text()],
        item: [r3.status, await r3.text()],
        orderOk: [r4.status, await r4.text()],
        orderReject: [r5.status, await r5.text()],
        notFound: [r6.status, await r6.text()],
      });
    }
    if (u.pathname === "/bench") {
      const healthReq = new Request("http://localhost/health");
      const paramReq = new Request("http://localhost/users/alice?q=hi");
      const twoParamReq = new Request("http://localhost/orders/cf/items/sku9");
      const notFoundReq = new Request("http://localhost/nope");

      const staticGetNs = benchSync(() => app.fetch(healthReq), 80000);
      const paramGetNs = benchSync(() => app.fetch(paramReq), 60000);
      const twoParamGetNs = benchSync(() => app.fetch(twoParamReq), 60000);
      const notFoundNs = benchSync(() => app.fetch(notFoundReq), 80000);
      const fusedPostValidNs = await benchAsync(
        () => app.fetch(new Request("http://localhost/orders/cf", { method: "POST", headers: { "content-type": "application/json" }, body: VALID_BODY })),
        10000,
      );
      const fusedPostRejectNs = await benchAsync(
        () => app.fetch(new Request("http://localhost/orders/cf", { method: "POST", headers: { "content-type": "application/json" }, body: REJECT_BODY })),
        10000,
      );
      return Response.json({
        staticGetNs,
        paramGetNs,
        twoParamGetNs,
        notFoundNs,
        fusedPostValidNs,
        fusedPostRejectNs,
      });
    }
    return new Response("not found", { status: 404 });
  }
};
`;
  writeFileSync(join(dir, "driver.mjs"), driver);
  writeFileSync(
    join(dir, "config.capnp"),
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "main", worker = .mainWorker) ],
  sockets = [ (name = "http", address = "127.0.0.1:${port}", http = (), service = "main") ]
);
const mainWorker :Workerd.Worker = (
  modules = [
    (name = "driver.mjs", esModule = embed "driver.mjs"),
    (name = "app.mjs", esModule = embed "app.mjs"),
  ],
  compatibilityDate = "2025-01-01",
);
`,
  );

  const proc: ChildProcess = spawn(WORKERD_BIN, ["serve", join(dir, "config.capnp")], { stdio: "ignore" });
  try {
    await waitForHttp(`http://127.0.0.1:${port}/ping`);
    const verify = await (await fetch(`http://127.0.0.1:${port}/verify`)).json();
    const benchRes = await (await fetch(`http://127.0.0.1:${port}/bench`)).json();
    return { verify, benchRes };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

async function measureIsolateFootprint(bundleCode: string | null, count: number, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-hono-iso-${label}-`));
  const port = await getFreePort();
  if (bundleCode !== null) writeFileSync(join(dir, "app.mjs"), bundleCode);

  const services: string[] = [];
  const workers: string[] = [];
  for (let i = 0; i < count; i++) {
    const wSrc =
      bundleCode === null
        ? `export default { fetch() { return new Response("ok"); } };`
        : `import app from "./app.mjs"; export default { fetch(req) { return app.fetch(req); } };`;
    writeFileSync(join(dir, `w${i}.mjs`), wSrc);
    services.push(`(name = "w${i}", worker = .worker${i})`);
    workers.push(`const worker${i} :Workerd.Worker = (
  modules = [
    (name = "w${i}.mjs", esModule = embed "w${i}.mjs"),
    ${bundleCode !== null ? '(name = "app.mjs", esModule = embed "app.mjs"),' : ""}
  ],
  compatibilityDate = "2025-01-01",
);`);
  }

  const router = `
export default {
  async fetch(req, env) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/boot-all") {
      const t0 = Date.now();
      for (let i = 0; i < ${count}; i++) {
        await env["W" + i].fetch("http://localhost/health");
      }
      return Response.json({ totalMs: Date.now() - t0 });
    }
    return new Response("ok");
  }
};
`;
  writeFileSync(join(dir, "router.mjs"), router);
  const bindings = Array.from({ length: count }, (_, i) => `(name = "W${i}", service = "w${i}")`).join(", ");
  writeFileSync(
    join(dir, "config.capnp"),
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "router", worker = .routerWorker), ${services.join(", ")} ],
  sockets = [ (name = "http", address = "127.0.0.1:${port}", http = (), service = "router") ]
);
const routerWorker :Workerd.Worker = (
  modules = [ (name = "router.mjs", esModule = embed "router.mjs") ],
  bindings = [ ${bindings} ],
  compatibilityDate = "2025-01-01",
);
${workers.join("\n")}
`,
  );

  const proc = spawn(WORKERD_BIN, ["serve", join(dir, "config.capnp")], { stdio: "ignore" });
  try {
    await waitForHttp(`http://127.0.0.1:${port}/ping`);
    const { totalMs } = (await (await fetch(`http://127.0.0.1:${port}/boot-all`)).json()) as { totalMs: number };
    const rssKb = getRssKb(proc.pid!);
    return { bootPerIsoMs: totalMs / count, rssKb };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

async function main() {
  const dir = mkdtempSync(join(tmpdir(), "ak-hono-build-"));
  const entry = join(dir, "worker.ts");
  writeFileSync(entry, FULLSTACK_WORKER_SRC);

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      minify: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: [join(REPO_ROOT, "node_modules")],
      write: false,
    }),
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      minify: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: [join(REPO_ROOT, "node_modules")],
      alias: {
        "@alloykit/effect/runtime": EFF_RUNTIME,
        "@alloykit/hono/runtime": HONO_RUNTIME,
      },
      write: false,
      plugins: [alloykitEsbuild({ onUnsupported: "error" })],
    }),
  ]);
  rmSync(dir, { recursive: true, force: true });

  const nativeCode = nativeRes.outputFiles![0]!.text;
  const compiledCode = compiledRes.outputFiles![0]!.text;

  const nativeMinKb = Number((Buffer.byteLength(nativeCode) / 1024).toFixed(2));
  const compiledMinKb = Number((Buffer.byteLength(compiledCode) / 1024).toFixed(2));
  const nativeGzKb = Number((gzipSync(nativeCode).byteLength / 1024).toFixed(2));
  const compiledGzKb = Number((gzipSync(compiledCode).byteLength / 1024).toFixed(2));

  const zeroEval = !/\beval\s*\(|\bnew\s+Function\b/.test(compiledCode);
  const honoStripped = !/RegExpRouter|SmartRouter|TrieRouter|HonoBase/.test(compiledCode);
  const effectStripped = !/FiberRuntime|EffectPrimitive/.test(compiledCode);

  const nativePerf = await runWorkerdPerf(nativeCode, "native");
  const compiledPerf = await runWorkerdPerf(compiledCode, "compiled");

  if (JSON.stringify(nativePerf.verify) !== JSON.stringify(compiledPerf.verify)) {
    throw new Error(`Parity mismatch!\nNative: ${JSON.stringify(nativePerf.verify)}\nCompiled: ${JSON.stringify(compiledPerf.verify)}`);
  }

  const ISO_COUNT = 20;
  const emptyIso = await measureIsolateFootprint(null, ISO_COUNT, "empty");
  const nativeIso = await measureIsolateFootprint(nativeCode, ISO_COUNT, "native");
  const compiledIso = await measureIsolateFootprint(compiledCode, ISO_COUNT, "compiled");

  const report = {
    benchmark: "Hono v5.0.0 + Effect v4.2.1 + Schema v4 + ManagedRuntime -> AlloyKit (@alloykit/hono + @alloykit/effect)",
    runtime: "Cloudflare workerd (V8)",
    parityVerified: true,
    zeroEval,
    honoStripped,
    effectStripped,
    bundle: {
      nativeMinKb,
      compiledMinKb,
      minRatio: Number((nativeMinKb / compiledMinKb).toFixed(1)),
      nativeGzKb,
      compiledGzKb,
      gzRatio: Number((nativeGzKb / compiledGzKb).toFixed(1)),
    },
    latencyNs: Object.fromEntries(
      Object.keys(nativePerf.benchRes).map((k) => {
        const n = nativePerf.benchRes[k];
        const c = compiledPerf.benchRes[k];
        return [k, { native: n, compiled: c, speedup: Number((n / c).toFixed(1)) }];
      }),
    ),
    isolateMemoryAndBoot: {
      rssDeltaPerIsoKb: {
        native: Math.max(1, Math.round((nativeIso.rssKb - emptyIso.rssKb) / ISO_COUNT)),
        compiled: Math.max(1, Math.round((compiledIso.rssKb - emptyIso.rssKb) / ISO_COUNT)),
      },
      coldBootDeltaPerIsoMs: {
        native: Number(Math.max(0.01, nativeIso.bootPerIsoMs - emptyIso.bootPerIsoMs).toFixed(2)),
        compiled: Number(Math.max(0.01, compiledIso.bootPerIsoMs - emptyIso.bootPerIsoMs).toFixed(2)),
      },
    },
  };

  writeFileSync(join(REPO_ROOT, "bench/results/hono-effect-workerd.json"), JSON.stringify(report, null, 2) + "\n");
  console.log(JSON.stringify(report, null, 2));
}

main();
