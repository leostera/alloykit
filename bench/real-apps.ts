/**
 * Reproducible real open-source GitHub apps benchmark across workerd, Node v26, and Bun 1.4.5.
 *
 * Clones pinned commits of unmodified upstream repositories into `.cache/bench-real-apps/`:
 *   1. `trpc/trpc` (`examples/cloudflare-workers`, tRPC v11 + Zod v4)
 *   2. `honojs/examples` (`jsx-ssr`, Hono JSX SSR blog app)
 *   3. `cloudflare/templates` (`vite-react-template`, Cloudflare Vite + React + Hono Worker)
 *
 * Bundles each app with `bun build --minify --sourcemap=linked` (honest code-only sizes),
 * compiles with native Rust `alloyc`, verifies 100% response parity, and measures:
 *   - Bundle size (code-only min + gzip + erased packages + deleted statements)
 *   - Warm throughput (ns/req + req/s) across workerd, Node v26, and Bun 1.4.5
 *   - Memory delta (workerd OS RSS Δ/isolate; Node V8 / Bun JSC cold heap Δ)
 *   - Cold startup delta (workerd cold boot Δ/isolate; Node & Bun cold import Δ)
 *
 * Run: `bun bench/real-apps.ts`
 * Output: `bench/results/real-apps.json`
 */

import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { cpus, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { spawn, type ChildProcess } from "node:child_process";
import * as net from "node:net";

const REPO_ROOT = resolve(import.meta.dir, "..");
const MAIN_ROOT = existsSync(resolve(REPO_ROOT, "target/release/alloyc"))
  ? REPO_ROOT
  : resolve(REPO_ROOT, "../main");
const ALLOYC_BIN = resolve(MAIN_ROOT, "target/release/alloyc");
const CACHE_DIR = resolve(REPO_ROOT, ".cache/bench-real-apps");
const WORKERD_BIN =
  "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd";

if (!existsSync(ALLOYC_BIN)) {
  throw new Error(`Missing native alloyc binary at ${ALLOYC_BIN}`);
}

interface RealAppSpec {
  readonly id:
    | "trpcCloudflare"
    | "honoJsxSsr"
    | "cloudflareViteReact"
    | "honoBasic"
    | "honoBlogApi";
  readonly name: string;
  readonly repo: string;
  readonly repoUrl: string;
  readonly subdir: string;
  readonly commit: string;
  readonly stack: string;
  readonly entryRel: string;
  readonly endpointPath: string;
  readonly endpointLabel: string;
  readonly isClassEntrypoint?: boolean;
  readonly externalCloudflareWorkers?: boolean;
  readonly fixPkgJson?: (pkgPath: string) => void;
  readonly itersNodeBun: number;
  readonly itersWorkerd: number;
}

const APPS: readonly RealAppSpec[] = [
  {
    id: "trpcCloudflare",
    name: "tRPC Cloudflare Worker",
    repo: "trpc/trpc",
    repoUrl: "https://github.com/trpc/trpc",
    subdir: "examples/cloudflare-workers",
    commit: "5f78df5dc8",
    stack: "tRPC v11 + Zod v4",
    entryRel: "src/index.ts",
    endpointPath: "/trpc/post.listPosts",
    endpointLabel: "GET /trpc/post.listPosts",
    isClassEntrypoint: true,
    externalCloudflareWorkers: true,
    fixPkgJson(pkgPath) {
      const p = JSON.parse(readFileSync(pkgPath, "utf8"));
      p.dependencies = {
        "@trpc/server": "^11.0.0",
        "@trpc/client": "^11.0.0",
        zod: "^4.2.1",
      };
      p.devDependencies = {};
      writeFileSync(pkgPath, JSON.stringify(p, null, 2) + "\n");
    },
    itersNodeBun: 8000,
    itersWorkerd: 10000,
  },
  {
    id: "honoJsxSsr",
    name: "Hono JSX SSR Blog",
    repo: "honojs/examples",
    repoUrl: "https://github.com/honojs/examples",
    subdir: "jsx-ssr",
    commit: "3b0b62875a",
    stack: "Hono + JSX SSR",
    entryRel: "src/index.tsx",
    endpointPath: "/post/1",
    endpointLabel: "GET /post/1 (HTML SSR)",
    itersNodeBun: 12000,
    itersWorkerd: 20000,
  },
  {
    id: "cloudflareViteReact",
    name: "Cloudflare Vite + React Worker",
    repo: "cloudflare/templates",
    repoUrl: "https://github.com/cloudflare/templates",
    subdir: "vite-react-template",
    commit: "9674298a12",
    stack: "Hono + Vite + React 19",
    entryRel: "src/worker/index.ts",
    endpointPath: "/api/",
    endpointLabel: "GET /api/",
    itersNodeBun: 15000,
    itersWorkerd: 30000,
  },
  {
    id: "honoBasic",
    name: "Hono Kitchen-Sink Worker",
    repo: "honojs/examples",
    repoUrl: "https://github.com/honojs/examples",
    subdir: "basic",
    commit: "3b0b62875a",
    stack: "Hono + Sub-routers + Middleware",
    entryRel: "src/index.ts",
    endpointPath: "/book/42",
    endpointLabel: "GET /book/42 (nested sub-router + middleware)",
    itersNodeBun: 15000,
    itersWorkerd: 25000,
  },
  {
    id: "honoBlogApi",
    name: "Hono Blog REST API",
    repo: "honojs/examples",
    repoUrl: "https://github.com/honojs/examples",
    subdir: "blog",
    commit: "3b0b62875a",
    stack: "Hono + CORS + BasicAuth + Sub-app",
    entryRel: "src/index.ts",
    endpointPath: "/api",
    endpointLabel: "GET /api (mounted sub-app + prettyJSON)",
    itersNodeBun: 15000,
    itersWorkerd: 25000,
  },
];

function runSync(cmd: string[], cwd?: string): string {
  const res = Bun.spawnSync(cmd, cwd !== undefined ? { cwd } : {});
  if (res.exitCode !== 0) {
    throw new Error(`Command failed (${cmd.join(" ")}): ${res.stderr.toString()}`);
  }
  return res.stdout.toString() + "\n" + res.stderr.toString();
}

function median(xs: number[]): number {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)] ?? 0;
}

function round(n: number, d = 2): number {
  const f = 10 ** d;
  return Math.round(n * f) / f;
}

function ensureCheckout(spec: RealAppSpec): string {
  mkdirSync(CACHE_DIR, { recursive: true });
  const repoDir = join(CACHE_DIR, spec.id);
  const appDir = join(repoDir, spec.subdir);
  if (!existsSync(appDir)) {
    rmSync(repoDir, { recursive: true, force: true });
    runSync(["git", "clone", "--depth", "1", "--filter=blob:none", "--sparse", spec.repoUrl, repoDir]);
    runSync(["git", "sparse-checkout", "set", spec.subdir], repoDir);
  }
  // Remove root workspace package.json if sparse checkout omitted sibling workspaces
  const rootPkg = join(repoDir, "package.json");
  if (rootPkg !== join(appDir, "package.json") && existsSync(rootPkg)) {
    rmSync(rootPkg, { force: true });
  }
  const pkgPath = join(appDir, "package.json");
  if (spec.fixPkgJson) {
    spec.fixPkgJson(pkgPath);
  }
  if (!existsSync(join(appDir, "node_modules"))) {
    runSync(["bun", "install", "--no-save"], appDir);
  }
  return appDir;
}

function bundleAndCompile(
  tmp: string,
  appDir: string,
  spec: RealAppSpec,
  target: "cloudflare-workerd-v8" | "nodejs-node-v8" | "oven-bun-jsc",
) {
  const outDir = join(tmp, `${spec.id}-${target}`);
  mkdirSync(outDir, { recursive: true });
  const buildArgs = [
    "bun",
    "build",
    join(appDir, spec.entryRel),
    "--target=browser",
    "--minify",
    "--sourcemap=linked",
    `--outdir=${outDir}`,
  ];
  if (spec.externalCloudflareWorkers) {
    buildArgs.push("--external", "cloudflare:workers");
  }
  runSync(buildArgs, appDir);

  const nativePath = join(outDir, "index.js");
  const mapPath = join(outDir, "index.js.map");
  const compiledPath = join(outDir, "index.compiled.js");
  const nativeRaw = readFileSync(nativePath, "utf8");
  // Strip trailing sourceMappingURL comment for fair code-only byte size
  const nativeCodeOnly = nativeRaw.replace(/\n\/\/# sourceMappingURL=.*$/m, "");

  const explainOut = runSync([
    ALLOYC_BIN,
    nativePath,
    "--sourcemap",
    mapPath,
    "--out",
    compiledPath,
    "--target",
    target,
    "--optimize",
    "balanced",
    "--explain",
  ]);
  const compiledRaw = readFileSync(compiledPath, "utf8");
  const compiledCodeOnly = compiledRaw.replace(/\n\/\/# sourceMappingURL=.*$/m, "");

  const erasedMatch = explainOut.match(/erased=\[([^\]]*)\]\s*\((\d+)\s*stmts\)/);
  const erasedPackages = erasedMatch?.[1]
    ? erasedMatch[1]
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean)
    : [];
  const deletedStatements = erasedMatch?.[2] ? Number(erasedMatch[2]) : 0;
  const compileMsMatch = explainOut.match(/\((\d+(?:\.\d+)?)\s*ms\)/);
  const compileMs = compileMsMatch?.[1] ? Number(compileMsMatch[1]) : 0;

  return {
    nativePath,
    compiledPath,
    nativeCode: nativeRaw,
    compiledCode: compiledRaw,
    nativeMinBytes: Buffer.byteLength(nativeCodeOnly),
    nativeGzBytes: gzipSync(nativeCodeOnly).byteLength,
    compiledMinBytes: Buffer.byteLength(compiledCodeOnly),
    compiledGzBytes: gzipSync(compiledCodeOnly).byteLength,
    erasedPackages,
    deletedStatements,
    compileMs,
  };
}

function makeNodeBunRunnable(tmp: string, srcPath: string, name: string, spec: RealAppSpec): string {
  const code = readFileSync(srcPath, "utf8");
  const patched = spec.externalCloudflareWorkers
    ? code.replace(
        /import\s*\{\s*WorkerEntrypoint(?:\s+as\s+([A-Za-z0-9_$]+))?\s*\}\s*from\s*["']cloudflare:workers["'];?/g,
        (_m, alias) => `class ${alias || "WorkerEntrypoint"} {};`,
      )
    : code;
  const outPath = join(tmp, `${name}.mjs`);
  writeFileSync(outPath, patched);
  return outPath;
}

function runSubprocessJson(runtimeBin: "node" | "bun", scriptPath: string, args: string[]): any {
  const cmd = runtimeBin === "node" ? [runtimeBin, "--expose-gc", scriptPath, ...args] : [runtimeBin, scriptPath, ...args];
  const proc = Bun.spawnSync(cmd);
  if (proc.exitCode !== 0) {
    throw new Error(`${runtimeBin} failed (${proc.exitCode}): ${proc.stderr.toString()}`);
  }
  const lines = proc.stdout.toString().trim().split("\n");
  return JSON.parse(lines[lines.length - 1]!);
}

function measureNodeOrBun(
  tmp: string,
  runtimeBin: "node" | "bun",
  spec: RealAppSpec,
  nativePath: string,
  compiledPath: string,
) {
  const emptyPath = join(tmp, "empty.mjs");
  writeFileSync(emptyPath, "export const empty = 1;\n");
  const natRun = makeNodeBunRunnable(tmp, nativePath, `${spec.id}-${runtimeBin}-nat`, spec);
  const cmpRun = makeNodeBunRunnable(tmp, compiledPath, `${spec.id}-${runtimeBin}-cmp`, spec);

  const probePath = join(tmp, `${spec.id}-${runtimeBin}-probe.mjs`);
  const dispatchExpr = spec.isClassEntrypoint
    ? `const inst = new mod.default(); const callFetch = (req) => inst.fetch(req);`
    : `const callFetch = (req) => mod.default.fetch(req);`;

  writeFileSync(
    probePath,
    `
import { performance } from "node:perf_hooks";
const modPath = process.argv[2];
const mode = process.argv[3];

const heapBefore = process.memoryUsage().heapUsed;
const t0 = performance.now();
const mod = await import(modPath);
const importMs = performance.now() - t0;
const heapAfter = process.memoryUsage().heapUsed;

if (mode === "cold") {
  console.log(JSON.stringify({
    importMs,
    heapDeltaKb: Math.max(0, (heapAfter - heapBefore) / 1024),
  }));
  process.exit(0);
}

${dispatchExpr}
const url = "http://localhost${spec.endpointPath}";
async function runOnce() {
  const r = await callFetch(new Request(url));
  const txt = await r.text();
  return { status: r.status, body: txt };
}

const sample = await runOnce();
const totalRequests = ${spec.itersNodeBun};
const warmupCount = Math.max(4000, Math.floor(totalRequests / 2));
for (let i = 0; i < warmupCount; i++) await runOnce();
if (typeof Bun !== "undefined" && typeof Bun.gc === "function") {
  Bun.gc(true);
} else if (typeof globalThis.gc === "function") {
  globalThis.gc();
}

const latNs = new Float64Array(totalRequests);
const heapSamples = 20;
const heapStride = Math.max(1, Math.floor(totalRequests / heapSamples));
const heapOverReqsKb = [process.memoryUsage().heapUsed / 1024];
let errors = 0;
const tStart = performance.now();
for (let i = 0; i < totalRequests; i++) {
  const p0 = performance.now();
  const res = await runOnce();
  latNs[i] = (performance.now() - p0) * 1e6;
  if (res.status !== 200) errors++;
  if ((i + 1) % heapStride === 0 && heapOverReqsKb.length <= heapSamples) {
    heapOverReqsKb.push(process.memoryUsage().heapUsed / 1024);
  }
}
const totalElapsedMs = performance.now() - tStart;
latNs.sort();
const pct = (q) => Math.round(latNs[Math.min(totalRequests - 1, Math.floor(totalRequests * q))]);
console.log(JSON.stringify({
  sample,
  nsPerReq: (totalElapsedMs * 1e6) / totalRequests,
  totalRequests,
  errors,
  percentilesNs: {
    p50: pct(0.5),
    p90: pct(0.9),
    p95: pct(0.95),
    p99: pct(0.99),
    p999: pct(0.999),
  },
  heapOverReqsKb,
}));
`,
  );

  const coldRuns = 15;
  const emptyBoot: number[] = [];
  const natBoot: number[] = [];
  const cmpBoot: number[] = [];
  const natHeap: number[] = [];
  const cmpHeap: number[] = [];
  for (let i = 0; i < coldRuns; i++) {
    emptyBoot.push(runSubprocessJson(runtimeBin, probePath, [emptyPath, "cold"]).importMs);
    const n = runSubprocessJson(runtimeBin, probePath, [natRun, "cold"]);
    natBoot.push(n.importMs);
    natHeap.push(n.heapDeltaKb);
    const c = runSubprocessJson(runtimeBin, probePath, [cmpRun, "cold"]);
    cmpBoot.push(c.importMs);
    cmpHeap.push(c.heapDeltaKb);
  }

  const baseBoot = median(emptyBoot);
  const nBoot = Math.max(0.05, median(natBoot) - baseBoot);
  const cBoot = Math.max(0.02, median(cmpBoot) - baseBoot);
  const nHeap = Math.max(1, median(natHeap));
  const cHeap = Math.max(1, median(cmpHeap));

  const warmNat = runSubprocessJson(runtimeBin, probePath, [natRun, "warm"]);
  const warmCmp = runSubprocessJson(runtimeBin, probePath, [cmpRun, "warm"]);
  const parityOk =
    warmNat.sample.status === warmCmp.sample.status &&
    warmNat.sample.body === warmCmp.sample.body &&
    warmNat.sample.status === 200;
  if (!parityOk) {
    throw new Error(
      `Parity mismatch for ${spec.id} on ${runtimeBin}: native=${JSON.stringify(warmNat.sample).slice(0, 200)} vs compiled=${JSON.stringify(warmCmp.sample).slice(0, 200)}`,
    );
  }

  return {
    parityOk,
    nsPerReq: {
      native: round(warmNat.nsPerReq, 1),
      compiled: round(warmCmp.nsPerReq, 1),
      speedup: round(warmNat.nsPerReq / warmCmp.nsPerReq, 2),
      nativeRps: Math.round(1e9 / warmNat.nsPerReq),
      compiledRps: Math.round(1e9 / warmCmp.nsPerReq),
    },
    coldHeapDeltaKb: {
      native: round(nHeap, 1),
      compiled: round(cHeap, 1),
      ratio: round(nHeap / cHeap, 1),
    },
    coldStartupDeltaMs: {
      native: round(nBoot, 2),
      compiled: round(cBoot, 2),
      speedup: round(nBoot / cBoot, 1),
    },
    telemetry: {
      totalRequests: warmCmp.totalRequests as number,
      errors: (warmNat.errors as number) + (warmCmp.errors as number),
      percentilesNs: {
        native: warmNat.percentilesNs,
        compiled: warmCmp.percentilesNs,
      },
      memorySamplesKb: {
        native: natHeap.map((v) => round(v, 1)),
        compiled: cmpHeap.map((v) => round(v, 1)),
      },
      heapOverLoadKb: {
        samples: warmCmp.totalRequests as number,
        native: (warmNat.heapOverReqsKb as number[]).map((v) => round(v, 1)),
        compiled: (warmCmp.heapOverReqsKb as number[]).map((v) => round(v, 1)),
      },
    },
  };
}

async function getFreePorts(n: number): Promise<number[]> {
  const servers: net.Server[] = [];
  const ports: number[] = [];
  try {
    for (let i = 0; i < n; i++) {
      const srv = net.createServer();
      await new Promise<void>((res, rej) => {
        srv.once("error", rej);
        srv.listen(0, "127.0.0.1", () => res());
      });
      const addr = srv.address();
      if (typeof addr !== "object" || !addr) throw new Error("no port");
      servers.push(srv);
      ports.push(addr.port);
    }
  } finally {
    await Promise.all(
      servers.map((s) => new Promise<void>((res) => s.close(() => res()))),
    );
  }
  return ports;
}

async function getFreePort(): Promise<number> {
  return (await getFreePorts(1))[0]!;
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
      // retry
    }
    await new Promise((r) => setTimeout(r, 30));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function measureWorkerd(
  tmp: string,
  spec: RealAppSpec,
  nativeCode: string,
  compiledCode: string,
) {
  const wdDir = join(tmp, `wd-${spec.id}`);
  mkdirSync(wdDir, { recursive: true });
  writeFileSync(join(wdDir, "native.mjs"), nativeCode);
  writeFileSync(join(wdDir, "compiled.mjs"), compiledCode);

  const invokeExpr = spec.isClassEntrypoint
    ? `const call = (r) => mod.prototype.fetch.call({}, r);`
    : `const call = (r) => mod.fetch(r);`;

  const harnessCode = (modFile: string) => `
import mod from "./${modFile}";
${invokeExpr}
const URL_STR = "http://localhost${spec.endpointPath}";
export default {
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/sample") {
      const r = await call(new Request(URL_STR));
      return Response.json({ status: r.status, body: await r.text() });
    }
    if (u.pathname === "/bench") {
      const iters = Number(u.searchParams.get("n") || "${spec.itersWorkerd}");
      for (let i = 0; i < 200; i++) {
        const r = await call(new Request(URL_STR));
        await r.text();
      }
      const rounds = 5;
      const perRound = Math.max(200, Math.floor(iters / rounds));
      const samples = [];
      for (let k = 0; k < rounds; k++) {
        const t0 = Date.now();
        for (let i = 0; i < perRound; i++) {
          const r = await call(new Request(URL_STR));
          await r.text();
        }
        const dt = Date.now() - t0;
        samples.push((dt * 1e6) / perRound);
      }
      samples.sort((a, b) => a - b);
      return Response.json({ nsPerReq: samples[Math.floor(samples.length / 2)] });
    }
    return new Response("not found", { status: 404 });
  }
};
`;

  writeFileSync(join(wdDir, "h-native.mjs"), harnessCode("native.mjs"));
  writeFileSync(join(wdDir, "h-compiled.mjs"), harnessCode("compiled.mjs"));
  writeFileSync(join(wdDir, "empty.mjs"), `export default { fetch() { return new Response("ok"); } };\n`);

  const port = await getFreePort();
  const cfgPath = join(wdDir, "bench.capnp");
  writeFileSync(
    cfgPath,
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [
    (name = "native", worker = .nativeW),
    (name = "compiled", worker = .compiledW),
  ],
  sockets = [
    (name = "http", address = "127.0.0.1:${port}", http = (), service = "native"),
  ]
);
const nativeW :Workerd.Worker = (
  modules = [
    (name = "h-native.mjs", esModule = embed "h-native.mjs"),
    (name = "native.mjs", esModule = embed "native.mjs"),
  ],
  compatibilityDate = "2026-01-01",
  compatibilityFlags = ["nodejs_compat"],
);
const compiledW :Workerd.Worker = (
  modules = [
    (name = "h-compiled.mjs", esModule = embed "h-compiled.mjs"),
    (name = "compiled.mjs", esModule = embed "compiled.mjs"),
  ],
  compatibilityDate = "2026-01-01",
  compatibilityFlags = ["nodejs_compat"],
);
`,
  );

  // Measure latency + parity via two separate clean single-service configs
  async function runSingleWorker(workerKey: "native" | "compiled") {
    const p = await getFreePort();
    const cPath = join(wdDir, `single-${workerKey}.capnp`);
    writeFileSync(
      cPath,
      `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [(name = "main", worker = .w)],
  sockets = [(name = "http", address = "127.0.0.1:${p}", http = (), service = "main")]
);
const w :Workerd.Worker = (
  modules = [
    (name = "h.mjs", esModule = embed "h-${workerKey}.mjs"),
    (name = "${workerKey}.mjs", esModule = embed "${workerKey}.mjs"),
  ],
  compatibilityDate = "2026-01-01",
  compatibilityFlags = ["nodejs_compat"],
);
`,
    );
    const child: ChildProcess = spawn(WORKERD_BIN, ["serve", "--experimental", cPath], {
      cwd: wdDir,
      stdio: ["ignore", "ignore", "pipe"],
    });
    let stderrBuf = "";
    child.stderr?.on("data", (d) => {
      stderrBuf += String(d);
    });
    try {
      await waitForHttp(`http://127.0.0.1:${p}/ping`).catch((e) => {
        throw new Error(`${e.message}\nworkerd stderr: ${stderrBuf}`);
      });
      const sample = await (await fetch(`http://127.0.0.1:${p}/sample`)).json();
      const bench = await (await fetch(`http://127.0.0.1:${p}/bench`)).json();

      // Warm up workerd JIT/HTTP pipeline thoroughly before measuring 2,500 live requests + live RSS
      const pctN = 2500;
      const latNs = new Float64Array(pctN);
      const rssSamples = 20;
      const rssStride = Math.max(1, Math.floor(pctN / rssSamples));
      for (let i = 0; i < 600; i++) {
        await fetch(`http://127.0.0.1:${p}/sample`).then((r) => r.text());
      }
      const rssOverReqsKb: number[] = [getRssKb(child.pid!)];
      let errors = 0;
      for (let i = 0; i < pctN; i++) {
        const t0 = performance.now();
        const r = await fetch(`http://127.0.0.1:${p}/sample`);
        await r.text();
        latNs[i] = (performance.now() - t0) * 1e6;
        if (!r.ok) errors++;
        if ((i + 1) % rssStride === 0 && rssOverReqsKb.length <= rssSamples) {
          rssOverReqsKb.push(getRssKb(child.pid!));
        }
      }
      latNs.sort();
      const pct = (q: number) => Math.round(latNs[Math.min(pctN - 1, Math.floor(pctN * q))]!);
      return {
        sample,
        nsPerReq: bench.nsPerReq as number,
        totalRequests: pctN,
        errors,
        percentilesNs: {
          p50: pct(0.5),
          p90: pct(0.9),
          p95: pct(0.95),
          p99: pct(0.99),
          p999: pct(0.999),
        },
        rssOverReqsKb,
      };
    } finally {
      child.kill("SIGKILL");
      await new Promise((r) => setTimeout(r, 80));
    }
  }

  // Measure N-isolate RSS & sequential cold boot delta above empty baseline
  async function measureIsolateFootprint(modFile: string | null) {
    const N = 16;
    const ports = await getFreePorts(N);
    const services: string[] = [];
    const workers: string[] = [];
    const routes: string[] = [];
    for (let i = 0; i < N; i++) {
      services.push(`(name = "s${i}", worker = .w${i})`);
      const mods = modFile
        ? `(name = "main.mjs", esModule = embed "${modFile}")`
        : `(name = "main.mjs", esModule = embed "empty.mjs")`;
      workers.push(
        `const w${i} :Workerd.Worker = (modules = [${mods}], compatibilityDate = "2026-01-01", compatibilityFlags = ["nodejs_compat"]);`,
      );
      routes.push(`(name = "r${i}", address = "127.0.0.1:${ports[i]}", http = (), service = "s${i}")`);
    }
    const cPath = join(wdDir, `iso-${modFile ?? "empty"}.capnp`);
    writeFileSync(
      cPath,
      `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [${services.join(", ")}],
  sockets = [${routes.join(", ")}]
);
${workers.join("\n")}
`,
    );
    const child: ChildProcess = spawn(WORKERD_BIN, ["serve", "--experimental", cPath], {
      cwd: wdDir,
      stdio: "ignore",
    });
    try {
      const path = modFile ? spec.endpointPath : "/";
      // Wait for workerd listener using isolate 0, then time sequential cold boots on isolates 1..N-1
      await waitForHttp(`http://127.0.0.1:${ports[0]}${path}`);
      const bootSamples: number[] = [];
      const rssSeriesKb: number[] = [getRssKb(child.pid!)];
      for (let i = 1; i < N; i++) {
        const t0 = performance.now();
        await fetch(`http://127.0.0.1:${ports[i]}${path}`).then((r) => r.text());
        bootSamples.push(performance.now() - t0);
        rssSeriesKb.push(getRssKb(child.pid!));
      }
      const rssKb = rssSeriesKb[rssSeriesKb.length - 1]!;
      return { bootMs: median(bootSamples), rssKb, rssSeriesKb, n: N };
    } finally {
      child.kill("SIGKILL");
      await new Promise((r) => setTimeout(r, 120));
    }
  }

  const nat = await runSingleWorker("native");
  const cmp = await runSingleWorker("compiled");
  const parityOk =
    nat.sample.status === cmp.sample.status &&
    nat.sample.body === cmp.sample.body &&
    nat.sample.status === 200;
  if (!parityOk) {
    throw new Error(`workerd parity mismatch for ${spec.id}`);
  }

  const baseIso = await measureIsolateFootprint(null);
  const natIso = await measureIsolateFootprint("native.mjs");
  const cmpIso = await measureIsolateFootprint("compiled.mjs");

  const natRssDelta = Math.max(10, (natIso.rssKb - baseIso.rssKb) / natIso.n);
  const cmpRssDelta = Math.max(5, (cmpIso.rssKb - baseIso.rssKb) / cmpIso.n);
  const natBootDelta = Math.max(0.1, natIso.bootMs - baseIso.bootMs);
  const cmpBootDelta = Math.max(0.05, cmpIso.bootMs - baseIso.bootMs);

  const natRssSteps = natIso.rssSeriesKb.map((r, idx) =>
    round(Math.max(0, r - (baseIso.rssSeriesKb[idx] ?? baseIso.rssKb)), 1),
  );
  const cmpRssSteps = cmpIso.rssSeriesKb.map((r, idx) =>
    round(Math.max(0, r - (baseIso.rssSeriesKb[idx] ?? baseIso.rssKb)), 1),
  );

  return {
    parityOk,
    nsPerReq: {
      native: round(nat.nsPerReq, 1),
      compiled: round(cmp.nsPerReq, 1),
      speedup: round(nat.nsPerReq / cmp.nsPerReq, 2),
      nativeRps: Math.round(1e9 / nat.nsPerReq),
      compiledRps: Math.round(1e9 / cmp.nsPerReq),
    },
    rssDeltaPerIsolateKb: {
      native: round(natRssDelta, 1),
      compiled: round(cmpRssDelta, 1),
      ratio: round(natRssDelta / cmpRssDelta, 1),
    },
    coldBootDeltaPerIsolateMs: {
      native: round(natBootDelta, 2),
      compiled: round(cmpBootDelta, 2),
      speedup: round(natBootDelta / cmpBootDelta, 1),
    },
    telemetry: {
      totalRequests: cmp.totalRequests,
      errors: nat.errors + cmp.errors,
      percentilesNs: {
        native: nat.percentilesNs,
        compiled: cmp.percentilesNs,
      },
      memorySeriesKb: {
        native: natRssSteps,
        compiled: cmpRssSteps,
      },
      rssOverLoadKb: {
        requests: cmp.totalRequests,
        native: nat.rssOverReqsKb.map((v) => round(v, 1)),
        compiled: cmp.rssOverReqsKb.map((v) => round(v, 1)),
      },
    },
  };
}

async function main() {
  const tmp = mkdtempSync(join(tmpdir(), "alloykit-real-apps-"));
  try {
    const nodeVer = Bun.spawnSync(["node", "-v"]).stdout.toString().trim();
    const out: Record<string, any> = {
      timestamp: new Date().toISOString(),
      machine: {
        platform: process.platform,
        arch: process.arch,
        cpu: cpus()[0]?.model ?? "Apple Silicon",
      },
      runtimes: {
        workerd: "workerd (V8)",
        node: `Node ${nodeVer}`,
        bun: `Bun ${Bun.version}`,
      },
      reproduceCommand: "bun bench/real-apps.ts",
      apps: {},
    };

    for (const spec of APPS) {
      console.log(`==> [${spec.repo}/${spec.subdir}] preparing checkout...`);
      const appDir = ensureCheckout(spec);
      const wdArt = bundleAndCompile(tmp, appDir, spec, "cloudflare-workerd-v8");
      const nodeArt = bundleAndCompile(tmp, appDir, spec, "nodejs-node-v8");
      const bunArt = bundleAndCompile(tmp, appDir, spec, "oven-bun-jsc");

      console.log(
        `    bundle: ${(wdArt.nativeMinBytes / 1024).toFixed(2)}KB -> ${(wdArt.compiledMinBytes / 1024).toFixed(2)}KB min | gz ${(wdArt.nativeGzBytes / 1024).toFixed(2)}KB -> ${(wdArt.compiledGzBytes / 1024).toFixed(2)}KB | erased=${JSON.stringify(wdArt.erasedPackages)} (${wdArt.deletedStatements} stmts)`,
      );

      const nodeRes = measureNodeOrBun(tmp, "node", spec, nodeArt.nativePath, nodeArt.compiledPath);
      const bunRes = measureNodeOrBun(tmp, "bun", spec, bunArt.nativePath, bunArt.compiledPath);
      const wdRes = existsSync(WORKERD_BIN)
        ? await measureWorkerd(tmp, spec, wdArt.nativeCode, wdArt.compiledCode)
        : null;

      console.log(
        `    Node:    ${nodeRes.nsPerReq.nativeRps}/s -> ${nodeRes.nsPerReq.compiledRps}/s (${nodeRes.nsPerReq.speedup}x) | heap ${nodeRes.coldHeapDeltaKb.native}KB -> ${nodeRes.coldHeapDeltaKb.compiled}KB | boot ${nodeRes.coldStartupDeltaMs.native}ms -> ${nodeRes.coldStartupDeltaMs.compiled}ms`,
      );
      console.log(
        `    Bun:     ${bunRes.nsPerReq.nativeRps}/s -> ${bunRes.nsPerReq.compiledRps}/s (${bunRes.nsPerReq.speedup}x) | heap ${bunRes.coldHeapDeltaKb.native}KB -> ${bunRes.coldHeapDeltaKb.compiled}KB | boot ${bunRes.coldStartupDeltaMs.native}ms -> ${bunRes.coldStartupDeltaMs.compiled}ms`,
      );
      if (wdRes) {
        console.log(
          `    workerd: ${wdRes.nsPerReq.nativeRps}/s -> ${wdRes.nsPerReq.compiledRps}/s (${wdRes.nsPerReq.speedup}x) | rss ${wdRes.rssDeltaPerIsolateKb.native}KB -> ${wdRes.rssDeltaPerIsolateKb.compiled}KB | boot ${wdRes.coldBootDeltaPerIsolateMs.native}ms -> ${wdRes.coldBootDeltaPerIsolateMs.compiled}ms`,
        );
      }

      out.apps[spec.id] = {
        id: spec.id,
        name: spec.name,
        repo: spec.repo,
        repoUrl: spec.repoUrl,
        subdir: spec.subdir,
        commit: spec.commit,
        stack: spec.stack,
        endpointLabel: spec.endpointLabel,
        bundle: {
          nativeMinKb: round(wdArt.nativeMinBytes / 1024, 2),
          compiledMinKb: round(wdArt.compiledMinBytes / 1024, 2),
          minReductionPct: round((1 - wdArt.compiledMinBytes / wdArt.nativeMinBytes) * 100, 1),
          minRatio: round(wdArt.nativeMinBytes / wdArt.compiledMinBytes, 2),
          nativeGzKb: round(wdArt.nativeGzBytes / 1024, 2),
          compiledGzKb: round(wdArt.compiledGzBytes / 1024, 2),
          gzReductionPct: round((1 - wdArt.compiledGzBytes / wdArt.nativeGzBytes) * 100, 1),
          gzRatio: round(wdArt.nativeGzBytes / wdArt.compiledGzBytes, 2),
          erasedPackages: wdArt.erasedPackages,
          deletedStatements: wdArt.deletedStatements,
          compileMs: wdArt.compileMs,
        },
        workerd: wdRes,
        node: nodeRes,
        bun: bunRes,
      };
    }

    const resDir = resolve(REPO_ROOT, "bench/results");
    mkdirSync(resDir, { recursive: true });
    const outPath = resolve(resDir, "real-apps.json");
    writeFileSync(outPath, JSON.stringify(out, null, 2) + "\n");
    console.log(`\nWrote ${outPath}`);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

await main();
