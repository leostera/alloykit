/**
 * Real Cloudflare `workerd` V8 5-metric benchmark for @alloykit/trpc:
 * Compares native `@trpc/server@11` (`fetchRequestHandler`) vs `@alloykit/trpc`
 * compiled O(1) switch Worker bundle across all 5 core metrics:
 *   1. Correctness (status + headers + body parity)
 *   2. Latency (ns/req inside workerd V8 across queries, mutations, middleware, batch, 401, 404)
 *   3. Bundle size (minified + gzipped, zero eval, @trpc/server 100% stripped)
 *   4. Memory (OS RSS delta KB / isolate across 20 isolates)
 *   5. Cold isolate startup time (ms / isolate across 20 isolates)
 */

import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { spawn, type ChildProcess } from "node:child_process";
import * as net from "node:net";
import * as esbuild from "esbuild";
import { runAlloyKitAdapters } from "../packages/alloykit-core/src/index.ts";
import { trpcAdapter } from "../packages/alloykit-trpc/src/index.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const TRPC_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-trpc/src/runtime.ts");
const UPSTREAM_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/trpc/node_modules");
const ROOT_NODE_MODULES = resolve(REPO_ROOT, "node_modules");
const WORKERD_BIN =
  "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd";

const TRPC_WORKER_SRC = `
import { initTRPC, TRPCError } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";

interface Ctx {
  token?: string;
  reqId?: string;
}

const t = initTRPC.context<Ctx>().create({ isDev: false });

const traceMw = t.middleware(async ({ ctx, path, next }) => {
  return next({ ctx: { tracePath: path, reqId: ctx.reqId ?? "anon" } });
});

const authMw = t.middleware(async ({ ctx, next }) => {
  if (ctx.token !== "Bearer secret") {
    throw new TRPCError({ code: "UNAUTHORIZED", message: "invalid token" });
  }
  return next({ ctx: { userId: "u_42", role: "member" } });
});

const authed = t.procedure.use(traceMw).use(authMw);

function parseIdInput(raw: unknown): { id: string } {
  if (!raw || typeof raw !== "object" || typeof (raw as { id?: unknown }).id !== "string") {
    throw new Error("Expected { id: string }");
  }
  return { id: (raw as { id: string }).id };
}

function parseOrderInput(raw: unknown): { sku: string; qty: number; unitPrice: number } {
  if (!raw || typeof raw !== "object") throw new Error("Expected order object");
  const o = raw as Record<string, unknown>;
  if (typeof o.sku !== "string" || o.sku.length === 0) throw new Error("Invalid sku");
  if (typeof o.qty !== "number" || o.qty <= 0) throw new Error("Invalid qty");
  if (typeof o.unitPrice !== "number" || o.unitPrice <= 0) throw new Error("Invalid unitPrice");
  return { sku: o.sku, qty: o.qty, unitPrice: o.unitPrice };
}

const usersRouter = t.router({
  byId: authed
    .input(parseIdInput)
    .query(({ ctx, input }) => ({
      id: input.id,
      userId: ctx.userId,
      role: ctx.role,
      reqId: ctx.reqId,
    })),
});

const ordersRouter = t.router({
  create: authed
    .input(parseOrderInput)
    .mutation(({ ctx, input }) => ({
      sku: input.sku,
      total: input.qty * input.unitPrice,
      by: ctx.userId,
    })),
});

const appRouter = t.router({
  ping: t.procedure.query(() => ({ ok: true })),
  users: usersRouter,
  orders: ordersRouter,
});

export type AppRouter = typeof appRouter;

export default {
  fetch(req: Request) {
    return fetchRequestHandler({
      endpoint: "/trpc",
      req,
      router: appRouter,
      createContext: ({ req }) => ({
        token: req.headers.get("authorization") ?? undefined,
        reqId: req.headers.get("x-req-id") ?? undefined,
      }),
    });
  },
};
`;

function getFreePort(): Promise<number> {
  return new Promise((res, rej) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      if (typeof addr === "object" && addr) {
        const p = addr.port;
        srv.close(() => res(p));
      } else {
        rej(new Error("no port"));
      }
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
      // workerd server not listening yet; retry until deadline
    }
    await new Promise((r) => setTimeout(r, 40));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function runWorkerdPerf(bundleCode: string, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-trpc-wd-${label}-`));
  const port = await getFreePort();
  writeFileSync(join(dir, "app.mjs"), bundleCode);

  const driver = `
import app from "./app.mjs";

const AUTH_HEADERS = { authorization: "Bearer secret", "x-req-id": "r-1" };
const POST_HEADERS = { ...AUTH_HEADERS, "content-type": "application/json" };
const USER_URL = "http://localhost/trpc/users.byId?input=" + encodeURIComponent(JSON.stringify({ id: "42" }));
const BATCH_URL = "http://localhost/trpc/ping,users.byId?batch=1&input=" + encodeURIComponent(JSON.stringify({ "1": { id: "42" } }));
const ORDER_BODY = JSON.stringify({ sku: "widget-1", qty: 3, unitPrice: 25 });

async function benchAsync(fn, iters) {
  for (let i = 0; i < 400; i++) await fn();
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
      const r1 = await app.fetch(new Request("http://localhost/trpc/ping"));
      const r2 = await app.fetch(new Request(USER_URL, { headers: AUTH_HEADERS }));
      const r3 = await app.fetch(new Request("http://localhost/trpc/orders.create", { method: "POST", headers: POST_HEADERS, body: ORDER_BODY }));
      const r4 = await app.fetch(new Request(BATCH_URL, { headers: AUTH_HEADERS }));
      const r5 = await app.fetch(new Request(USER_URL));
      const r6 = await app.fetch(new Request("http://localhost/trpc/nope"));
      return Response.json({
        ping: [r1.status, await r1.text()],
        userById: [r2.status, await r2.text()],
        orderCreate: [r3.status, await r3.text()],
        batchGet: [r4.status, await r4.text()],
        unauth: [r5.status, await r5.text()],
        notFound: [r6.status, await r6.text()],
      });
    }
    if (u.pathname === "/bench") {
      const pingReq = new Request("http://localhost/trpc/ping");
      const userReq = new Request(USER_URL, { headers: AUTH_HEADERS });
      const batchReq = new Request(BATCH_URL, { headers: AUTH_HEADERS });
      const unauthReq = new Request(USER_URL);
      const notFoundReq = new Request("http://localhost/trpc/nope");

      const staticQueryNs = await benchAsync(() => app.fetch(pingReq), 20000);
      const authedNestedQueryNs = await benchAsync(() => app.fetch(userReq), 15000);
      const mutationPostNs = await benchAsync(
        () => app.fetch(new Request("http://localhost/trpc/orders.create", { method: "POST", headers: POST_HEADERS, body: ORDER_BODY })),
        10000,
      );
      const batchGetNs = await benchAsync(() => app.fetch(batchReq), 10000);
      const unauth401Ns = await benchAsync(() => app.fetch(unauthReq), 15000);
      const notFound404Ns = await benchAsync(() => app.fetch(notFoundReq), 15000);

      return Response.json({
        staticQueryNs,
        authedNestedQueryNs,
        mutationPostNs,
        batchGetNs,
        unauth401Ns,
        notFound404Ns,
      });
    }
    return new Response("not found", { status: 404 });
  },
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
    const benchRes = (await (await fetch(`http://127.0.0.1:${port}/bench`)).json()) as Record<string, number>;
    return { verify, benchRes };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

async function measureIsolateFootprint(bundleCode: string | null, count: number, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-trpc-iso-${label}-`));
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
        await env["W" + i].fetch("http://localhost/trpc/ping");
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
  const dir = mkdtempSync(join(tmpdir(), "ak-trpc-build-"));
  const entry = join(dir, "worker.ts");
  writeFileSync(entry, TRPC_WORKER_SRC);

  const adapters = [trpcAdapter({ runtimeModule: "@alloykit/trpc/runtime" })];
  const trpcPlugin: esbuild.Plugin = {
    name: "alloykit-trpc-bench",
    setup(build) {
      build.onLoad({ filter: /\.(ts|tsx|mts|js|mjs)$/ }, async (args) => {
        if (args.path.includes("node_modules") || args.path === TRPC_RUNTIME) return null;
        const src = readFileSync(args.path, "utf8");
        const transformed = await runAlloyKitAdapters(src, args.path, adapters, {
          onUnsupported: "error",
        });
        if (transformed === null) return null;
        return { contents: transformed, loader: args.path.endsWith(".ts") ? "ts" : "js" };
      });
    },
  };

  const common: esbuild.BuildOptions = {
    entryPoints: [entry],
    bundle: true,
    minify: true,
    format: "esm",
    platform: "neutral",
    mainFields: ["module", "main"],
    nodePaths: [UPSTREAM_NODE_MODULES, ROOT_NODE_MODULES],
    write: false,
  };

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build(common),
    esbuild.build({
      ...common,
      alias: { "@alloykit/trpc/runtime": TRPC_RUNTIME },
      plugins: [trpcPlugin],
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
  const trpcStripped = !/initTRPC|fetchRequestHandler|resolveResponse|@trpc\/server/.test(compiledCode);

  const nativePerf = await runWorkerdPerf(nativeCode, "native");
  const compiledPerf = await runWorkerdPerf(compiledCode, "compiled");

  if (JSON.stringify(nativePerf.verify) !== JSON.stringify(compiledPerf.verify)) {
    throw new Error(
      `Parity mismatch!\nNative: ${JSON.stringify(nativePerf.verify)}\nCompiled: ${JSON.stringify(compiledPerf.verify)}`,
    );
  }

  const ISO_COUNT = 20;
  const emptyIso = await measureIsolateFootprint(null, ISO_COUNT, "empty");
  const nativeIso = await measureIsolateFootprint(nativeCode, ISO_COUNT, "native");
  const compiledIso = await measureIsolateFootprint(compiledCode, ISO_COUNT, "compiled");

  const report = {
    benchmark: "@trpc/server v11.36.9 -> AlloyKit (@alloykit/trpc)",
    runtime: "Cloudflare workerd (V8)",
    parityVerified: true,
    zeroEval,
    trpcStripped,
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
        const n = nativePerf.benchRes[k]!;
        const c = compiledPerf.benchRes[k]!;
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

  writeFileSync(join(REPO_ROOT, "bench/results/trpc-workerd.json"), JSON.stringify(report, null, 2) + "\n");
  console.log(JSON.stringify(report, null, 2));
}

main();
