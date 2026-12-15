/** Pinned applications running in their native HTTP hosts. See bench/README.md. */
import { execFileSync, spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { cpus, release, tmpdir } from "node:os";
import { basename, dirname, join, relative, resolve } from "node:path";
import { parseArgs } from "node:util";
import { gzipSync } from "node:zlib";
import { sha256, TARGET } from "./apps/bundle";
import { measureHttp, preflight, timedReads, type HttpServer, type ResponseData } from "./apps/http";
import { jsonServerCases, prepareJsonServer, startJsonServer } from "./apps/json-server";
import { prepareR2Registry, r2RegistryCases, startR2Registry } from "./apps/r2-registry";
import { prepareShortener, shortenerCases, startShortener } from "./apps/shortener";
import { orderFor, summarizeHttp, type Block, type Sample, type Variant } from "./apps/statistics";
import { prepareUnpkg, startUnpkg, unpkgCases } from "./apps/unpkg";

const apps = [
  { id: "json-server", runtime: "node", cases: jsonServerCases, prepare: prepareJsonServer, start: startJsonServer },
  { id: "shortener", runtime: "workerd", cases: shortenerCases, prepare: prepareShortener, start: startShortener },
  { id: "r2-registry", runtime: "workerd", cases: r2RegistryCases, prepare: prepareR2Registry, start: startR2Registry },
  { id: "unpkg", runtime: "workerd", cases: unpkgCases, prepare: prepareUnpkg, start: startUnpkg },
] as const;
type App = typeof apps[number];
const root = resolve(import.meta.dir, "..");
const compiler = resolve(process.env.ALLOYC_BIN || join(root, "target/release/alloyc"));

function options() {
  const { values } = parseArgs({
    args: process.argv.slice(2), options: {
      app: { type: "string" }, smoke: { type: "boolean" }, control: { type: "boolean" },
      help: { type: "boolean", short: "h" },
    },
  });
  const all = apps.map(x => x.id);
  if (values.help) {
    console.log(`bun run bench:http [--app ${all.join(",")}] [--smoke] [--control]
Use Node and pnpm for json-server. Set WORKERD or put workerd on PATH for shortener.
--control uses the identical original on both sides. --smoke only checks execution and parity.`);
    process.exit(0);
  }
  const selected = values.app?.split(",") ?? all;
  if (new Set(selected).size !== selected.length || selected.some(id => !apps.some(x => x.id === id))) {
    throw new Error(`Choose distinct values from ${all.join(", ")}`);
  }
  const smoke = values.smoke ?? false;
  return { selected, control: values.control ?? false, smoke, ...(smoke
    ? { blocks: 2, warmupCycles: 2, cycles: 5 }
    : { blocks: 6, warmupCycles: 25, cycles: 100 }) };
}
type Settings = ReturnType<typeof options>;

function command(binary: string, ...args: string[]) {
  return execFileSync(binary, args, { cwd: root, encoding: "utf8", timeout: 15_000, stdio: "pipe" }).trim();
}

function describe(file: string) {
  const js = readFileSync(file);
  const map = existsSync(file + ".map") ? readFileSync(file + ".map") : null;
  return {
    sha256: sha256(js), bytes: js.length, gzipBytes: gzipSync(js).length,
    sourceMap: map && { sha256: sha256(map), bytes: map.length },
  };
}

function compile(file: string, runtime: App["runtime"], dir: string) {
  const entry = basename(file);
  const output = join(dir, "compiled");
  mkdirSync(output);
  const args = [entry, "--target", TARGET[runtime], "--optimize", "balanced",
    "--out", relative(dirname(file), join(output, entry)), "--json"];
  const proc = spawnSync(compiler, args, {
    cwd: dirname(file), encoding: "utf8", timeout: 120_000, env: { ...process.env, NODE_ENV: "production" },
  });
  if (proc.status !== 0) throw proc.error ?? new Error(proc.stderr.slice(-1500));
  const { stats, timings, diagnostics } = JSON.parse(proc.stderr);
  return { file: join(output, entry), info: { args, stats, timings, diagnostics } };
}

interface Row {
  id: App["id"];
  runtime: App["runtime"];
  status: "pending" | "blocked" | "failed" | "passed";
  stage: string;
  error?: string;
  version?: string;
  provenance?: object;
  artifact?: { original: ReturnType<typeof describe>; compiled?: ReturnType<typeof describe>; compiler?: object };
  cases: App["cases"];
  timedIndices: number[];
  parity: Record<Variant, ResponseData[]>;
  blocks: Block[];
  summary?: ReturnType<typeof summarizeHttp>;
}

async function run(app: App, row: Row, settings: Settings, dir: string) {
  const binary = Bun.which(app.runtime === "node" ? "node" : process.env.WORKERD || "workerd");
  if (!binary) throw new Error(`Missing ${app.runtime} executable`);
  row.version = command(binary, "--version");
  row.timedIndices = timedReads(app.cases);
  const prepared = await app.prepare(dir);
  row.provenance = prepared.provenance;
  const { file } = prepared;
  const entry = basename(file);
  row.artifact = { original: describe(file) };

  async function withServer<T>(bundle: string, fn: (server: HttpServer) => Promise<T>) {
    const trial = mkdtempSync(join(dir, "trial-"));
    try {
      cpSync(dirname(file), trial, { recursive: true });
      if (bundle !== file) {
        cpSync(bundle, join(trial, entry));
        if (existsSync(bundle + ".map")) cpSync(bundle + ".map", join(trial, entry + ".map"));
        else rmSync(join(trial, entry + ".map"), { force: true });
      }
      const server = await app.start(binary!, trial, entry);
      try { return await fn(server); }
      finally { await server.close(); }
    } finally { rmSync(trial, { recursive: true, force: true }); }
  }

  row.stage = "baseline";
  const expected = await withServer(file, s => preflight(s.url, app.cases, row.parity.original, undefined, s.verifyState));
  row.stage = "compile";
  const candidate = settings.control ? null : compile(file, app.runtime, dir);
  const compiled = candidate?.file ?? file;
  if (candidate) row.artifact.compiler = candidate.info;
  row.artifact.compiled = describe(compiled);
  if (!candidate && row.artifact.original.sha256 !== row.artifact.compiled.sha256) throw new Error("Unequal control");
  row.stage = "parity";
  await withServer(compiled, s => preflight(s.url, app.cases, row.parity.compiled, expected, s.verifyState));

  row.stage = "measurement";
  for (let i = 0; i < settings.blocks; i++) {
    const order = orderFor(i, apps.indexOf(app));
    const pair: Partial<Record<Variant, Sample>> = {};
    for (const side of order) {
      pair[side] = await withServer(side === "original" ? file : compiled,
        s => measureHttp(s, app.cases, expected, settings.warmupCycles, settings.cycles));
    }
    row.blocks.push({ order, original: pair.original!, compiled: pair.compiled! });
  }
  const summary = summarizeHttp(row.blocks, row.timedIndices, settings);
  if (!settings.smoke) row.summary = summary;
  row.stage = "complete";
  row.status = "passed";
}

async function main() {
  const settings = options();
  const started = new Date().toISOString();
  const runId = started.replace(/[:.]/g, "-") + "-http-" + crypto.randomUUID().slice(0, 8);
  const output = join(root, "bench/results/runs", runId);
  mkdirSync(output, { recursive: true });
  const rows: Row[] = apps.filter(app => settings.selected.includes(app.id)).map(app => ({
    id: app.id, runtime: app.runtime, cases: app.cases, timedIndices: [], stage: "setup",
    status: "pending", parity: { original: [], compiled: [] }, blocks: [],
  }));
  const report = {
    started, settings, rows, status: "running", bun: Bun.version, host: { platform: process.platform, arch: process.arch, release: release(), cpu: cpus()[0]?.model },
    git: { commit: command("git", "rev-parse", "HEAD"), dirty: !!command("git", "status", "--porcelain") },
    compiler: null as { sha256: string; version: string } | null,
  };
  function save() {
    writeFileSync(join(output, "partial"), JSON.stringify(report, null, 2) + "\n");
    renameSync(join(output, "partial"), join(output, "http.json"));
  }
  console.log(join(output, "http.json"));
  save();
  for (const row of rows) {
    const dir = mkdtempSync(join(tmpdir(), "alloykit-http-"));
    try {
      if (!settings.control && !report.compiler) {
        report.compiler = { sha256: sha256(readFileSync(compiler)), version: command(compiler, "--version") };
      }
      await run(apps.find(x => x.id === row.id)!, row, settings, dir);
    } catch (error) {
      row.status = row.stage === "setup" ? "blocked" : "failed";
      row.error = String(error).slice(-2000);
    } finally {
      rmSync(dir, { recursive: true, force: true });
      save();
    }
  }
  if (report.compiler && (!existsSync(compiler) || report.compiler.sha256 !== sha256(readFileSync(compiler)))) {
    for (const row of rows) {
      row.status = "blocked";
      row.error = "Compiler changed during run";
      delete row.summary;
    }
  }
  report.status = rows.every(row => row.status === "passed") ? "passed" : "failed";
  save();
  for (const row of rows) {
    console.log(row.id, row.status, row.stage, row.error ?? "", row.summary ? { cycleUs: row.summary.cycleUs } : "");
    if (row.status !== "passed") process.exitCode = 1;
  }
}
await main();
