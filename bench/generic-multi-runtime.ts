/**
 * Real 3-Runtime Generic TypeScript Optimizer & TTI Benchmark Suite:
 *   - Cloudflare workerd (V8, target = cloudflare-workerd-v8)
 *   - Node.js v26 (V8, target = nodejs-node-v8)
 *   - Bun 1.4 (JavaScriptCore, target = oven-bun-jsc)
 *
 * Compares minified esbuild baseline (no AlloyKit) vs native Rust `alloyc`
 * (bcc9058+, minify: true, zero framework adapters) on 12 generic JS/TS passes.
 *
 * Verifies 100% functional parity on ALL 3 runtimes BEFORE recording latency,
 * uses external host `performance.now()` median-of-5 batches for `workerd`
 * (immune to Spectre Date.now() freeze), and writes `bench/results/generic-multi-runtime.json`.
 */

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { createServer } from "node:net";
import { arch, cpus, platform, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import * as esbuild from "esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const RESULTS_PATH = resolve(REPO_ROOT, "bench/results/generic-multi-runtime.json");
const LOOP_HOST = "127.0.0.1";

const req = createRequire(import.meta.url);
const { compileBundleSync } = req(resolve(REPO_ROOT, "target/release/alloyc.node")) as {
  compileBundleSync: (
    code: string,
    opts: { filePath: string; target: string; minify: boolean; enableAdapters?: boolean },
  ) => { code: string; stats: { constFoldSites: number; outputBytes: number } };
};

function resolveWorkerdBin(): string {
  const candidates = [
    process.env.WORKERD_BIN,
    "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd",
    "/opt/homebrew/lib/node_modules/.cf-1.0.0-beta.10-backup/node_modules/workerd/bin/workerd",
    "/opt/homebrew/lib/node_modules/workerd/bin/workerd",
  ].filter((c): c is string => Boolean(c));
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  throw new Error("Could not find native workerd binary (set WORKERD_BIN)");
}

// Pure generic TypeScript workloads — ZERO framework imports, ZERO hand-tuning.
const WORKLOAD_SRC = `
// 1. Deforest: .flatMap() literal zero-alloc + filter/reduce fusion
export function flatMapPipeline(xs: number[]): number {
  return xs
    .flatMap((x) => [x, x * 2, x + 1])
    .filter((v) => (v & 1) === 0)
    .reduce((a, b) => a + b, 0);
}

// 2. Deforest (TTI V8-gated): .filter().map().join(",")
export function joinPipeline(xs: number[]): string {
  return xs
    .filter((x) => x > 10)
    .map((x) => x * 2)
    .join(",");
}

// 3. Deforest (TTI V8+JSC): map-only pipeline -> new Array(n) prealloc
export function mapPrealloc(xs: number[]): number[] {
  return xs.map((x) => x + 1).map((x) => x * 3);
}

// 4. Deforest (TTI V8 KeysIndexed vs JSC ForIn): Object.entries fusion
export function entriesClean(obj: Record<string, number>): number {
  return Object.entries(obj)
    .filter(([k, v]) => v > 0 && k !== "skip")
    .map(([, v]) => v * 2)
    .reduce((a, b) => a + b, 0);
}

// 5. Elixir Protocol.Consolidate: closed dynamic handler map M[op](a, b) -> switch
function opAdd(a: number, b: number) { return a + b; }
function opSub(a: number, b: number) { return a - b; }
function opMul(a: number, b: number) { return a * b; }
function opXor(a: number, b: number) { return (a | 0) ^ (b | 0); }
function opMax(a: number, b: number) { return a > b ? a : b; }
function opMin(a: number, b: number) { return a < b ? a : b; }
function opAvg(a: number, b: number) { return (a + b) * 0.5; }
function opMod(a: number, b: number) { return b === 0 ? 0 : a % b; }
const HANDLERS: Record<string, (a: number, b: number) => number> = {
  add: opAdd, sub: opSub, mul: opMul, xor: opXor,
  max: opMax, min: opMin, avg: opAvg, mod: opMod,
};
export function handlerMapDispatch(ops: string[], a: number, b: number): number {
  let acc = 0;
  for (let i = 0; i < ops.length; i++) {
    acc += HANDLERS[ops[i]](a + i, b + 1);
  }
  return acc;
}

// 6. Gleam 16-arm if/else-if string chain -> MapIntSwitch (V8) / native switch (JSC)
export function ifChainDispatch(keys: string[]): number {
  let acc = 0;
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i];
    if (k === "route_alpha") acc += 1;
    else if (k === "route_beta") acc += 2;
    else if (k === "route_gamma") acc += 3;
    else if (k === "route_delta") acc += 4;
    else if (k === "route_epsilon") acc += 5;
    else if (k === "route_zeta") acc += 6;
    else if (k === "route_eta") acc += 7;
    else if (k === "route_theta") acc += 8;
    else if (k === "route_iota") acc += 9;
    else if (k === "route_kappa") acc += 10;
    else if (k === "route_lambda") acc += 11;
    else if (k === "route_mu") acc += 12;
    else if (k === "route_nu") acc += 13;
    else if (k === "route_xi") acc += 14;
    else if (k === "route_omicron") acc += 15;
    else if (k === "route_pi") acc += 16;
    else acc += 0;
  }
  return acc;
}

// 7. Erlang beam_ssa_type + bs_match: charAt/slice/indexOf -> charCodeAt/startsWith
export function strPrefixScan(paths: string[]): number {
  let acc = 0;
  for (let i = 0; i < paths.length; i++) {
    const s = paths[i];
    if (typeof s !== "string") continue;
    if (s.charAt(0) === "/") acc += 1;
    if (s.slice(0, 4) === "http") acc += 2;
    if (s.slice(0, 1) === "!") acc += 4;
    if (s.indexOf("api/") === 0) acc += 8;
  }
  return acc;
}

// 8. E-graph + Eclear: boolean absorption/consensus & int32 algebraic simplification
export function boolIntEgraph(n: number): number {
  let acc = 0;
  for (let i = 0; i < n; i++) {
    const a = (i & 1) === 0;
    const b = (i & 2) === 0;
    const c = (i & 4) === 0;
    const x = i | 0;
    const flag = (a || (a && b)) && (!(!a) || b) && ((b && c) || (!b && c) || (a && c));
    const v = ((x | 0) | 0) + ((x ^ x) | 0) + (x & x);
    acc += flag ? v : (v >> 1);
  }
  return acc;
}

// 9. Region-SSA SCCP: mutable let propagation + dead branch elimination
export function sccpMutableConfig(n: number): number {
  let mode = "prod";
  let factor = 3;
  let debug = false;
  let acc = 0;
  for (let i = 0; i < n; i++) {
    if (debug) {
      acc -= i * 999;
    } else if (mode === "prod") {
      acc += i * factor;
    } else {
      acc += i * 17;
    }
  }
  return acc;
}

// 10. Zig mixed static/dynamic partial specialization
function computeScore(x: number, mode: string, bias: number): number {
  if (mode === "fast") return x * 10 + bias;
  if (mode === "accurate") return x * 13 + bias * 2;
  return x + bias;
}
export function specializeHotMode(xs: number[]): number {
  let acc = 0;
  for (let i = 0; i < xs.length; i++) {
    acc += computeScore(xs[i], "fast", 3) + computeScore(xs[i] + 1, "fast", 3);
  }
  return acc;
}

// 11. MoonBit contification + PureScript uncurrying (TTI JSC-gated, V8 neutral)
const curriedScale = (k: number) => (x: number) => x * k + 1;
export function contifyAndUncurry(xs: number[]): number {
  const step = (v: number) => v * 2 + 3;
  let acc = 0;
  for (let i = 0; i < xs.length; i++) {
    acc += curriedScale(5)(step(xs[i]));
  }
  return acc;
}

// 12. PureScript param-closed HOF arrow hoisting + LLVM EarlyCSE
function applySum(xs: number[], fn: (v: number) => number): number {
  let s = 0;
  for (let i = 0; i < xs.length; i++) s += fn(xs[i]);
  return s;
}
export function hoistedHofAndCse(xs: number[], a: number, b: number): number {
  const x = a | 0;
  const y = b | 0;
  const k1 = Math.imul(x, y);
  const k2 = Math.imul(x, y);
  let acc = k1 + k2;
  for (let i = 0; i < 8; i++) {
    acc += applySum(xs, (v) => v * 2 + 1);
  }
  return acc;
}
`;

interface OpSpec {
  id: string;
  label: string;
  pass: string;
  iters: number;
  callJs: string;
}

const OPS: readonly OpSpec[] = [
  { id: "flatMapPipeline", label: ".flatMap().filter().reduce()", pass: "deforest (arXiv 2026)", iters: 4000, callJs: "flatMapPipeline(NUMS)" },
  { id: "joinPipeline", label: ".filter().map().join(',')", pass: "deforest (TTI V8-gated)", iters: 4000, callJs: "joinPipeline(NUMS).length" },
  { id: "mapPrealloc", label: ".map().map() prealloc", pass: "deforest (TTI new Array(n))", iters: 6000, callJs: "mapPrealloc(NUMS).length" },
  { id: "entriesClean", label: "Object.entries().filter().map().reduce()", pass: "deforest (TTI KeysIndexed/ForIn)", iters: 8000, callJs: "entriesClean(OBJ)" },
  { id: "handlerMapDispatch", label: "Dynamic handler map M[op](a, b)", pass: "devirt (Elixir Consolidate)", iters: 8000, callJs: "handlerMapDispatch(OP_KEYS, 17, 5)" },
  { id: "ifChainDispatch", label: "16-arm if/else-if string chain", pass: "dispatch (Gleam + TTI)", iters: 6000, callJs: "ifChainDispatch(ROUTE_KEYS)" },
  { id: "strPrefixScan", label: "charAt/slice/indexOf prefix scan", pass: "sccp (Erlang bs_match)", iters: 8000, callJs: "strPrefixScan(PATHS)" },
  { id: "boolIntEgraph", label: "Boolean/int32 e-graph simplification", pass: "egraph + Eclear (arXiv 2026)", iters: 6000, callJs: "boolIntEgraph(64)" },
  { id: "sccpMutableConfig", label: "Mutable-let SCCP + dead branches", pass: "sccp (Region-SSA)", iters: 8000, callJs: "sccpMutableConfig(64)" },
  { id: "specializeHotMode", label: "Mixed static/dynamic specialization", pass: "specialize (Zig)", iters: 8000, callJs: "specializeHotMode(NUMS)" },
  { id: "contifyAndUncurry", label: "Local closure + curried helper", pass: "contify+uncurry (TTI JSC-gated)", iters: 8000, callJs: "contifyAndUncurry(NUMS)" },
  { id: "hoistedHofAndCse", label: "HOF arrow hoist + EarlyCSE", pass: "licm + cse (PureScript+LLVM)", iters: 4000, callJs: "hoistedHofAndCse(NUMS, 19, 23)" },
];

const FIXTURE_JS = `
const NUMS = Array.from({ length: 64 }, (_, i) => i + 1);
const OBJ = {};
for (let i = 0; i < 32; i++) OBJ[i === 7 ? "skip" : "k" + i] = (i % 3 === 0) ? -i : i + 1;
// Realistic non-interned runtime strings (matching URL.pathname / JSON.parse payloads)
const OP_KEYS = ["add","sub","mul","xor","max","min","avg","mod","add","mul","xor","sub","max","min","avg","mod"].map((s) => ("/" + s).slice(1));
const ROUTE_KEYS = [
  "route_alpha","route_epsilon","route_iota","route_pi","route_gamma","route_mu",
  "route_theta","route_unknown","route_beta","route_omicron","route_lambda","route_delta",
  "route_nu","route_xi","route_zeta","route_eta","route_kappa","route_pi"
].map((s) => ("/" + s).slice(1));
const PATHS = [
  "/api/v1/users","https://edge.example.com/ok","!bang/flag","api/orders/42",
  "/health","http://localhost:8787","plain","api/items","/a/b/c","!urgent"
].map((s) => ("x" + s).slice(1));
`;

function buildHarnessModule(workloadImport: string): string {
  const runnerFns = OPS.map(
    (op) => `  "${op.id}": function run_${op.id}(iters) { let s = 0; for (let r = 0; r < iters; r++) s += W.${op.callJs}; return s; }`,
  ).join(",\n");
  const verifyEntries = OPS.map((op) => `"${op.id}": W.${op.callJs}`).join(", ");
  return `import * as W from ${JSON.stringify(workloadImport)};
${FIXTURE_JS}
export function verifyAll() { return { ${verifyEntries} }; }
export const RUNNERS = {
  noop(iters) { return iters; },
${runnerFns}
};
export function runOp(name, iters) {
  const fn = RUNNERS[name];
  if (!fn) throw new Error("unknown op: " + name);
  return fn(iters);
}
export default {
  fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/health") return new Response("ok");
    if (u.pathname === "/verify") return new Response(JSON.stringify(verifyAll()), { headers: { "content-type": "application/json" } });
    const op = u.searchParams.get("op") || "noop";
    const iters = Number(u.searchParams.get("iters") || "1");
    return new Response(String(runOp(op, iters)));
  }
};
`;
}

function median(values: number[]): number {
  const s = [...values].sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)] ?? 0;
}

function round(n: number, d = 2): number {
  const f = 10 ** d;
  return Math.round(n * f) / f;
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

async function waitForHealth(url: string, deadlineMs: number): Promise<void> {
  while (Date.now() < deadlineMs) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (r.ok) return;
    } catch {
      // retry
    }
    await new Promise((r) => setTimeout(r, 10));
  }
  throw new Error(`workerd did not become healthy at ${url}`);
}

async function runSingleProcessMeasure(
  runtimeCmd: string[],
  modPath: string,
): Promise<{ version: string; verify: string; ops: Record<string, number> }> {
  const runnerJs = `
import * as mod from ${JSON.stringify(modPath)};
const OPS = ${JSON.stringify(OPS.map((o) => ({ id: o.id, iters: o.iters })))};
function median(a) { const s = [...a].sort((x, y) => x - y); return s[Math.floor(s.length / 2)]; }
function measure(id, iters) {
  let sink = 0;
  for (let w = 0; w < 8; w++) sink += mod.runOp(id, Math.max(100, Math.floor(iters / 2)));
  const samples = [];
  for (let r = 0; r < 9; r++) {
    const t0 = performance.now();
    sink += mod.runOp(id, iters);
    const dt = performance.now() - t0;
    samples.push((dt * 1e6) / iters);
  }
  if (sink === -999999999) console.log(sink);
  return median(samples);
}
const ops = {};
for (const op of OPS) ops[op.id] = Math.round(measure(op.id, op.iters) * 10) / 10;
const ver = typeof Bun !== "undefined" ? "Bun " + Bun.version : "Node " + process.version;
console.log(JSON.stringify({ version: ver, verify: JSON.stringify(mod.verifyAll()), ops }));
`;
  const proc = Bun.spawn([...runtimeCmd, "-e", runnerJs], { stdout: "pipe", stderr: "pipe" });
  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  if (code !== 0) {
    throw new Error(`${runtimeCmd.join(" ")} failed (exit ${code}):\n${stderr}\n${stdout}`);
  }
  const lines = stdout.trim().split("\n");
  return JSON.parse(lines[lines.length - 1] ?? "{}");
}

async function benchInProcessRuntime(
  runtimeCmd: string[],
  nativePath: string,
  compiledPath: string,
): Promise<{
  version: string;
  ops: Record<string, { nativeNs: number; compiledNs: number; speedup: number }>;
}> {
  // Run native and compiled in clean isolated processes (no cross-module V8 IC pollution!)
  const nat = await runSingleProcessMeasure(runtimeCmd, nativePath);
  const cmp = await runSingleProcessMeasure(runtimeCmd, compiledPath);
  if (nat.verify !== cmp.verify) {
    throw new Error(`PARITY MISMATCH (${nat.version}):\nNATIVE:   ${nat.verify}\nCOMPILED: ${cmp.verify}`);
  }
  const ops: Record<string, { nativeNs: number; compiledNs: number; speedup: number }> = {};
  for (const op of OPS) {
    const nativeNs = nat.ops[op.id]!;
    const compiledNs = cmp.ops[op.id]!;
    ops[op.id] = {
      nativeNs,
      compiledNs,
      speedup: round(nativeNs / Math.max(compiledNs, 0.01), 2),
    };
  }
  return { version: nat.version, ops };
}

async function benchWorkerd(
  dir: string,
  nativeFile: string,
  compiledFile: string,
): Promise<{
  version: string;
  ops: Record<string, { nativeNs: number; compiledNs: number; speedup: number }>;
}> {
  const workerdBin = resolveWorkerdBin();
  const verProc = Bun.spawnSync([workerdBin, "--version"], { stdout: "pipe", stderr: "pipe" });
  const version = (
    new TextDecoder().decode(verProc.stdout).trim() ||
    new TextDecoder().decode(verProc.stderr).trim() ||
    "workerd"
  ).split("\n")[0]!;

  const natPort = await findFreePort();
  const cmpPort = await findFreePort();
  const cfgPath = join(dir, "config.capnp");
  const cfg = `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [
    (name = "native", worker = .nativeWorker),
    (name = "compiled", worker = .compiledWorker),
  ],
  sockets = [
    (name = "native-http", address = "${LOOP_HOST}:${natPort}", http = (), service = "native"),
    (name = "compiled-http", address = "${LOOP_HOST}:${cmpPort}", http = (), service = "compiled"),
  ],
);
const nativeWorker :Workerd.Worker = (
  modules = [
    (name = "worker.mjs", esModule = embed "${nativeFile}"),
    (name = "workload-native.mjs", esModule = embed "workload-native.mjs"),
  ],
  compatibilityDate = "2026-03-01",
);
const compiledWorker :Workerd.Worker = (
  modules = [
    (name = "worker.mjs", esModule = embed "${compiledFile}"),
    (name = "workload-workerd.mjs", esModule = embed "workload-workerd.mjs"),
  ],
  compatibilityDate = "2026-03-01",
);
`;
  await writeFile(cfgPath, cfg);

  const proc = spawn(workerdBin, ["serve", cfgPath], { stdio: ["ignore", "pipe", "pipe"] });
  let stderr = "";
  proc.stderr?.on("data", (d) => { stderr += String(d); });

  try {
    const natBase = `http://${LOOP_HOST}:${natPort}`;
    const cmpBase = `http://${LOOP_HOST}:${cmpPort}`;
    await Promise.all([
      waitForHealth(`${natBase}/health`, Date.now() + 8000),
      waitForHealth(`${cmpBase}/health`, Date.now() + 8000),
    ]);

    // 1. Verify 100% parity before measuring
    const [nv, cv] = await Promise.all([
      fetch(`${natBase}/verify`).then((r) => r.text()),
      fetch(`${cmpBase}/verify`).then((r) => r.text()),
    ]);
    if (nv !== cv) {
      throw new Error(`workerd parity mismatch!\nNATIVE:   ${nv}\nCOMPILED: ${cv}`);
    }

    // 2. Measure HTTP noop baseline
    async function timeBatch(base: string, op: string, iters: number): Promise<number> {
      const url = `${base}/?op=${op}&iters=${iters}`;
      for (let w = 0; w < 3; w++) await fetch(url).then((r) => r.text());
      const times: number[] = [];
      for (let r = 0; r < 5; r++) {
        const t0 = performance.now();
        await fetch(url).then((r) => r.text());
        times.push(performance.now() - t0);
      }
      return median(times);
    }

    const natNoop = await timeBatch(natBase, "noop", 1);
    const cmpNoop = await timeBatch(cmpBase, "noop", 1);

    const ops: Record<string, { nativeNs: number; compiledNs: number; speedup: number }> = {};
    for (const op of OPS) {
      // Scale iterations so each HTTP batch is ~20-80ms (well above ~0.2ms HTTP overhead)
      const batchIters = op.iters * 4;
      const natMs = Math.max(0.05, (await timeBatch(natBase, op.id, batchIters)) - natNoop);
      const cmpMs = Math.max(0.05, (await timeBatch(cmpBase, op.id, batchIters)) - cmpNoop);
      const nativeNs = (natMs * 1e6) / batchIters;
      const compiledNs = (cmpMs * 1e6) / batchIters;
      ops[op.id] = {
        nativeNs: round(nativeNs, 1),
        compiledNs: round(compiledNs, 1),
        speedup: round(nativeNs / Math.max(compiledNs, 0.01), 2),
      };
    }
    return { version, ops };
  } catch (err) {
    throw new Error(`${String(err)}\nworkerd stderr:\n${stderr}`);
  } finally {
    proc.kill("SIGKILL");
  }
}

async function main() {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-generic-bench-"));
  try {
    // 1. Produce unminified ESM bundle via esbuild, plus minified baseline (no AlloyKit)
    const [unminBuilt, minBuilt] = await Promise.all([
      esbuild.build({
        stdin: { contents: WORKLOAD_SRC, resolveDir: REPO_ROOT, loader: "ts" },
        bundle: true,
        format: "esm",
        minify: false,
        write: false,
      }),
      esbuild.build({
        stdin: { contents: WORKLOAD_SRC, resolveDir: REPO_ROOT, loader: "ts" },
        bundle: true,
        format: "esm",
        minify: true,
        write: false,
      }),
    ]);
    const unminCode = unminBuilt.outputFiles[0]!.text;
    const baselineMinCode = minBuilt.outputFiles[0]!.text;

    // 2. Compile target-specific AlloyKit bundles (zero adapters — pure generic alloyc-opt!)
    const wdCompiled = compileBundleSync(unminCode, {
      filePath: "workload.mjs",
      target: "cloudflare-workerd-v8",
      minify: true,
      enableAdapters: false,
    });
    const nodeCompiled = compileBundleSync(unminCode, {
      filePath: "workload.mjs",
      target: "nodejs-node-v8",
      minify: true,
      enableAdapters: false,
    });
    const bunCompiled = compileBundleSync(unminCode, {
      filePath: "workload.mjs",
      target: "oven-bun-jsc",
      minify: true,
      enableAdapters: false,
    });

    const natHarnessPath = join(dir, "native.mjs");
    const wdHarnessPath = join(dir, "compiled-workerd.mjs");
    const nodeHarnessPath = join(dir, "compiled-node.mjs");
    const bunHarnessPath = join(dir, "compiled-bun.mjs");

    await Promise.all([
      writeFile(join(dir, "workload-native.mjs"), baselineMinCode),
      writeFile(join(dir, "workload-workerd.mjs"), wdCompiled.code),
      writeFile(join(dir, "workload-node.mjs"), nodeCompiled.code),
      writeFile(join(dir, "workload-bun.mjs"), bunCompiled.code),
      writeFile(natHarnessPath, buildHarnessModule("./workload-native.mjs")),
      writeFile(wdHarnessPath, buildHarnessModule("./workload-workerd.mjs")),
      writeFile(nodeHarnessPath, buildHarnessModule("./workload-node.mjs")),
      writeFile(bunHarnessPath, buildHarnessModule("./workload-bun.mjs")),
    ]);

    console.log("Running 3-runtime generic AlloyKit benchmark (workerd V8, Node V8, Bun JSC)...");
    const workerdRes = await benchWorkerd(dir, "native.mjs", "compiled-workerd.mjs");
    const nodeRes = await benchInProcessRuntime(["node", "--input-type=module"], natHarnessPath, nodeHarnessPath);
    const bunRes = await benchInProcessRuntime(["bun"], natHarnessPath, bunHarnessPath);

    const result = {
      benchmark: "AlloyKit Generic JS/TS Optimizer (2026 arXiv + 9-Compiler Passes + 4-Engine TTI)",
      timestamp: new Date().toISOString(),
      machine: {
        platform: platform(),
        arch: arch(),
        cpu: cpus()[0]?.model ?? "unknown",
      },
      parityVerified: true,
      zeroEval: !wdCompiled.code.includes("eval(") && !wdCompiled.code.includes("new Function"),
      bundle: {
        baselineMinBytes: baselineMinCode.length,
        baselineGzBytes: gzipSync(baselineMinCode).length,
        workerdMinBytes: wdCompiled.code.length,
        workerdGzBytes: gzipSync(wdCompiled.code).length,
        bunMinBytes: bunCompiled.code.length,
        bunGzBytes: gzipSync(bunCompiled.code).length,
        workerdFoldSites: wdCompiled.stats.constFoldSites,
        bunFoldSites: bunCompiled.stats.constFoldSites,
      },
      opsMeta: OPS.map(({ id, label, pass }) => ({ id, label, pass })),
      runtimes: {
        workerd: workerdRes,
        node: nodeRes,
        bun: bunRes,
      },
    };

    await mkdir(resolve(REPO_ROOT, "bench/results"), { recursive: true });
    await writeFile(RESULTS_PATH, JSON.stringify(result, null, 2) + "\n");

    console.log("\n=== 3-RUNTIME GENERIC OPTIMIZER BENCHMARK (minified baseline vs minified alloyc) ===");
    console.log(
      "Op".padEnd(22),
      "workerd V8".padStart(16),
      "Node V8".padStart(16),
      "Bun JSC".padStart(16),
    );
    for (const op of OPS) {
      const w = workerdRes.ops[op.id]!;
      const n = nodeRes.ops[op.id]!;
      const b = bunRes.ops[op.id]!;
      console.log(
        op.id.padEnd(22),
        `${w.speedup.toFixed(2)}x (${w.compiledNs}ns)`.padStart(16),
        `${n.speedup.toFixed(2)}x (${n.compiledNs}ns)`.padStart(16),
        `${b.speedup.toFixed(2)}x (${b.compiledNs}ns)`.padStart(16),
      );
    }
    console.log(`\nSaved -> ${RESULTS_PATH}`);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

await main();
