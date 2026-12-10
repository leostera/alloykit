/**
 * Real Cloudflare `workerd` V8 5-metric benchmark for `@alloykit/drizzle`:
 *   Compares native `drizzle-orm/d1` vs `@alloykit/drizzle` compiled bundle
 *   on real Cloudflare Workers V8 (`workerd`) across all 5 core metrics:
 *     1. Correctness (SQL + params + hydrated rows parity)
 *     2. Latency (ns/query inside workerd V8 across SELECT / filtered SELECT / INSERT / UPDATE / DELETE)
 *     3. Bundle size (minified + gzipped, zero eval, drizzle-orm 100% stripped)
 *     4. Memory (OS RSS delta per V8 isolate)
 *     5. Cold isolate startup time (ms per V8 isolate)
 */

import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { spawn, type ChildProcess } from "node:child_process";
import * as net from "node:net";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import { drizzleAdapter } from "../packages/alloykit-drizzle/src/index.js";

const REPO_ROOT = resolve(import.meta.dir, "..");
const DRIZZLE_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/drizzle/node_modules");
const DRIZZLE_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-drizzle/src/runtime.ts");
const WORKERD_BIN =
  "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd";

const WORKER_DRIZZLE_APP_SRC = `
import { drizzle } from "drizzle-orm/d1";
import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
import { eq, and, gt, desc, inArray } from "drizzle-orm";

const users = sqliteTable("users", {
  id: integer("id").primaryKey({ autoIncrement: true }),
  email: text("email").notNull(),
  displayName: text("display_name"),
  role: text("role").notNull().default("member"),
  age: integer("age").notNull().default(0),
  isActive: integer("is_active", { mode: "boolean" }).notNull().default(true),
  meta: text("meta", { mode: "json" }),
});

export function createRepo(d1Binding: any) {
  const db = drizzle(d1Binding);
  return {
    getUserById(id: number) {
      return db
        .select({
          id: users.id,
          email: users.email,
          displayName: users.displayName,
          isActive: users.isActive,
          meta: users.meta,
        })
        .from(users)
        .where(eq(users.id, id))
        .limit(1)
        .get();
    },
    listActiveByRoles(minAge: number, r1: string, r2: string, lim: number) {
      return db
        .select({
          id: users.id,
          email: users.email,
          role: users.role,
          age: users.age,
          isActive: users.isActive,
        })
        .from(users)
        .where(and(eq(users.isActive, true), gt(users.age, minAge), inArray(users.role, [r1, r2])))
        .orderBy(desc(users.age))
        .limit(lim)
        .all();
    },
    createUser(email: string, displayName: string, age: number, tier: string) {
      return db
        .insert(users)
        .values({ email, displayName, age, isActive: true, meta: { tier } })
        .returning({ id: users.id, email: users.email, displayName: users.displayName })
        .all();
    },
    updateDisplayName(id: number, displayName: string, active: boolean) {
      return db
        .update(users)
        .set({ displayName, isActive: active })
        .where(eq(users.id, id))
        .returning({ id: users.id, displayName: users.displayName, isActive: users.isActive })
        .all();
    },
    deleteUser(id: number) {
      return db.delete(users).where(eq(users.id, id)).run();
    },
  };
}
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
      // workerd starting up; retry until timeout
    }
    await new Promise((r) => setTimeout(r, 40));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function runWorkerdPerf(bundleCode: string, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-drizzle-wd-${label}-`));
  const port = await getFreePort();
  writeFileSync(join(dir, "app.mjs"), bundleCode);

  const driver = `
import { createRepo } from "./app.mjs";

const SINGLE_ROW = [[1, "alice@cf.dev", "Alice", 1, '{"tier":"pro"}']];
const MULTI_ROWS = [
  [1, "alice@cf.dev", "admin", 34, 1],
  [2, "bob@cf.dev", "editor", 29, 1],
  [3, "carol@cf.dev", "admin", 41, 1],
];
const RET_INS = [[10, "new@cf.dev", "New"]];
const RET_UPD = [[1, "Alice v2", 0]];

function makeRecordingD1() {
  const log = [];
  return {
    log,
    prepare(sql) {
      const mk = (params) => ({
        async raw() {
          log.push({ sql, params });
          if (sql.startsWith("insert")) return RET_INS;
          if (sql.startsWith("update")) return RET_UPD;
          if (sql.includes("order by")) return MULTI_ROWS;
          return SINGLE_ROW;
        },
        async run() {
          log.push({ sql, params });
          return { results: [], success: true, meta: { changes: 1 } };
        },
      });
      return { bind: (...params) => mk(params), ...mk([]) };
    },
  };
}

function makeFastD1() {
  return {
    prepare(sql) {
      const isIns = sql.charCodeAt(0) === 105;
      const isUpd = sql.charCodeAt(0) === 117;
      const isList = sql.includes("order by");
      const rawData = isIns ? RET_INS : isUpd ? RET_UPD : isList ? MULTI_ROWS : SINGLE_ROW;
      const mk = () => ({
        raw() { return Promise.resolve(rawData); },
        run() { return Promise.resolve({ results: [], success: true, meta: { changes: 1 } }); },
      });
      return { bind: () => mk(), ...mk() };
    },
  };
}

async function benchAsync(fn, iters) {
  for (let i = 0; i < 2000; i++) await fn();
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
      const d1 = makeRecordingD1();
      const repo = createRepo(d1);
      const r1 = await repo.getUserById(1);
      const r2 = await repo.listActiveByRoles(21, "admin", "editor", 10);
      const r3 = await repo.createUser("new@cf.dev", "New", 27, "pro");
      const r4 = await repo.updateDisplayName(1, "Alice v2", false);
      const r5 = await repo.deleteUser(1);
      return Response.json({ r1, r2, r3, r4, r5, log: d1.log });
    }
    if (u.pathname === "/bench") {
      const repo = createRepo(makeFastD1());
      const selectByIdNs = await benchAsync(() => repo.getUserById(1), 50000);
      const selectFilteredNs = await benchAsync(() => repo.listActiveByRoles(21, "admin", "editor", 10), 40000);
      const insertReturningNs = await benchAsync(() => repo.createUser("new@cf.dev", "New", 27, "pro"), 40000);
      const updateReturningNs = await benchAsync(() => repo.updateDisplayName(1, "Alice v2", false), 40000);
      const deleteRunNs = await benchAsync(() => repo.deleteUser(1), 50000);
      return Response.json({
        selectByIdNs,
        selectFilteredNs,
        insertReturningNs,
        updateReturningNs,
        deleteRunNs,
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
  const dir = mkdtempSync(join(tmpdir(), `ak-drizzle-iso-${label}-`));
  const port = await getFreePort();
  if (bundleCode !== null) writeFileSync(join(dir, "app.mjs"), bundleCode);

  const services: string[] = [];
  const workers: string[] = [];
  for (let i = 0; i < count; i++) {
    const wSrc =
      bundleCode === null
        ? `export default { fetch() { return new Response("ok"); } };`
        : `import { createRepo } from "./app.mjs";
const fakeD1 = { prepare: () => ({ bind: () => ({ raw: () => Promise.resolve([[1, "a@b.c", "A", 1, null]]) }) }) };
export default { async fetch() { const r = await createRepo(fakeD1).getUserById(1); return Response.json(r); } };`;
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
        await env["W" + i].fetch("http://localhost/");
      }
      return Response.json({ totalMs: Date.now() - t0 });
    }
    return new Response("ok");
  },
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
  const dir = mkdtempSync(join(tmpdir(), "ak-drizzle-build-"));
  const entry = join(dir, "worker.ts");
  writeFileSync(entry, WORKER_DRIZZLE_APP_SRC);

  const nodePaths = [DRIZZLE_NODE_MODULES, join(REPO_ROOT, "node_modules")];

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      minify: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths,
      write: false,
    }),
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      minify: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths,
      alias: {
        "@alloykit/drizzle/runtime": DRIZZLE_RUNTIME,
      },
      write: false,
      plugins: [
        alloykitEsbuild({
          onUnsupported: "error",
          adapters: [drizzleAdapter({ runtimeModule: "@alloykit/drizzle/runtime" })],
        }),
      ],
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
  const drizzleStripped = !/SQLiteSelectBase|SQLiteDialect|SQLiteD1Session|mapResultRow|entityKind/.test(compiledCode);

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
    benchmark: "Drizzle ORM v0.45.4 (D1 / SQLite) -> AlloyKit (@alloykit/drizzle)",
    runtime: "Cloudflare workerd (V8)",
    parityVerified: true,
    zeroEval,
    drizzleStripped,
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

  mkdirSync(join(REPO_ROOT, "bench/results"), { recursive: true });
  writeFileSync(join(REPO_ROOT, "bench/results/drizzle-workerd.json"), JSON.stringify(report, null, 2) + "\n");
  console.log(JSON.stringify(report, null, 2));
}

main();
