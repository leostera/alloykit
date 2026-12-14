/**
 * Run the pinned Worker fixtures. See bench/README.md for clock boundaries,
 * parity checks and interpretation. This command never updates the website.
 */
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { cpus, release, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { bundle, preparePair, sha256, TARGET } from "./apps/bundle";
import { prepareFixture, WORKERS, type WorkerFixture } from "./apps/fixtures";
import { differences, probesFor, type Outcome, type Probe } from "./apps/probes";
import { completeGeomean, orderFor, RUNTIMES, summarize, type Block, type Runtime, type Sample } from "./apps/statistics";
import { measureWorker, startWorker } from "./apps/workerd";

const root = resolve(import.meta.dir, "..");
const compiler = resolve(process.env.ALLOYC_BIN || join(root, "target/release/alloyc"));

function command(binary: string, args: string[], cwd = root, input?: string) {
  return execFileSync(binary, args, {
    cwd, env: { ...process.env, NODE_ENV: "production" }, encoding: "utf8", timeout: 60_000, maxBuffer: 8 * 1024 * 1024, stdio: "pipe",
    ...(input ? { input } : {}),
  }).trim();
}

function select<T extends string>(filter: string | undefined, all: readonly T[]) {
  if (filter === undefined) return [...all];
  const selected = filter.split(",");
  if (new Set(selected).size !== selected.length || selected.some(x => !all.includes(x as T))) {
    throw new Error(`Choose distinct values from ${all.join(", ")}`);
  }
  return all.filter(x => selected.includes(x));
}

function options() {
  const { values } = parseArgs({
    args: process.argv.slice(2), options: {
      app: { type: "string" }, runtime: { type: "string" }, smoke: { type: "boolean" },
      control: { type: "boolean" },
      help: { type: "boolean", short: "h" },
    },
  });
  if (values.help) {
    console.log(`bun bench/real-apps.ts [--runtime workerd,node,bun] [--app id,id] [--smoke] [--control]
Worker IDs: ${WORKERS.map(s => s.id).join(", ")}
Set WORKERD or install workerd on PATH. Optional ALLOYC_BIN overrides target/release/alloyc.
Use --control to run the identical original twice per block and estimate noise without alloyc.
Smoke runs check behavior and execution only. All failed or blocked entries cause exit 1.`);
    process.exit(0);
  }
  const apps = select(values.app, WORKERS.map(x => x.id));
  const runtimes = select(values.runtime, RUNTIMES);
  const smoke = values.smoke ?? false;
  return { apps, runtimes, smoke, control: values.control ?? false, ...(smoke
    ? { blocks: 2, warmup: 4, samples: 10 }
    : { blocks: 6, warmup: 100, samples: 250 }) };
}

type Settings = ReturnType<typeof options>;
interface Row {
  id: string;
  runtime: Runtime;
  status: "pending" | "passed" | "failed" | "blocked";
  error?: string;
  artifact?: ReturnType<typeof preparePair>;
  parity?: {
    original: Outcome[];
    compiled?: Outcome[];
    mismatches?: ReturnType<typeof differences>;
  };
  blocks: Block[];
  summary?: ReturnType<typeof summarize>;
}

function executable(runtime: Runtime) {
  if (runtime === "bun") return process.execPath;
  if (runtime === "node") return Bun.which("node");
  return Bun.which(process.env.WORKERD || "workerd");
}

function local<T>(binary: string, dir: string, params: object): T {
  const response = command(binary, ["local.mjs"], dir, JSON.stringify(params));
  return JSON.parse(response);
}

async function observe(runtime: Runtime, binary: string, dir: string, probes: Probe[]): Promise<Outcome[]> {
  if (runtime !== "workerd") return local(binary, dir, { probes });
  const server = await startWorker(binary, dir, ["driver.mjs", "app.mjs"]);
  try {
    const response = await fetch(server.url, {
      method: "POST", body: JSON.stringify(probes), signal: AbortSignal.timeout(15_000),
    });
    if (!response.ok) throw new Error(`Probe runner HTTP ${response.status}`);
    return await response.json() as Outcome[];
  } finally {
    await server.close();
  }
}

async function runRow(
  row: Row, fixture: WorkerFixture, dir: string, checks: Probe[], settings: Settings, save: () => void,
) {
  const { runtime } = row;
  const binary = executable(runtime);
  if (!binary) throw new Error(`Missing ${runtime} executable`);
  row.artifact = preparePair(settings.control ? null : compiler, fixture, dir, runtime);
  const original = await observe(runtime, binary, join(dir, runtime, "original"), checks);
  row.parity = { original };
  const compiled = await observe(runtime, binary, join(dir, runtime, "compiled"), checks);
  const mismatches = differences(checks, original, compiled, fixture.id === "honoBasic");
  row.parity = { original, compiled, mismatches };
  if (mismatches.length) {
    row.status = "failed";
    row.error = `${mismatches.length}/${checks.length} behavior checks failed`;
    return;
  }
  save();
  const first = original[0]!;
  if ("threw" in first) throw new Error("Missing baseline response");
  const { status, body } = first;
  const { warmup, samples, blocks } = settings;
  const params = { path: fixture.endpointPath, warmup, samples, expected: { status, body } };
  for (let i = 0; i < blocks; i++) {
    const order = orderFor(i, WORKERS.indexOf(fixture));
    const pair: Partial<Block> = { order };
    for (const variant of order) {
      const cwd = join(dir, runtime, variant);
      pair[variant] = runtime === "workerd"
        ? await measureWorker({ binary, file: "app.mjs", dir: cwd, ...params })
        : local<Sample>(binary, cwd, params);
    }
    if (!pair.original || !pair.compiled) throw new Error("Unpaired block");
    row.blocks.push({ order, original: pair.original, compiled: pair.compiled });
    save();
  }
  if (!settings.smoke) row.summary = summarize(row.blocks, runtime, settings);
  row.status = "passed";
}

function message(e: unknown) {
  return (e instanceof Error ? e.message : String(e)).slice(-1600);
}

function describeRuntime(runtime: Runtime) {
  const path = executable(runtime);
  const measurement = runtime === "workerd"
    ? { transport: "serial loopback HTTP", startup: "spawn to first body", compatibilityDate: "2026-01-01", flags: ["nodejs_compat"] }
    : { transport: "in-process Worker fetch", startup: "driver and app import to first body" };
  let version = null;
  if (path) {
    try { version = command(path, ["--version"]); } catch { /* captured as a blocked row */ }
  }
  return { runtime, version, target: TARGET[runtime], ...measurement };
}

async function main() {
  const settings = options();
  const fixtures = WORKERS.filter(x => settings.apps.includes(x.id));
  const rows: Row[] = fixtures.flatMap(({ id }) => settings.runtimes.map(runtime => ({
    id, runtime, status: "pending", blocks: [],
  })));
  const runId = new Date().toISOString().replaceAll(":", "-") + "-" + crypto.randomUUID().slice(0, 8);
  const out = join(root, "bench/results/runs", runId);
  const path = join(out, "workers.json");
  mkdirSync(out, { recursive: true });
  const provenance: Record<string, object> = {};
  const checks = Object.fromEntries(fixtures.map(spec => [spec.id, probesFor(spec)]));
  const runtimes = settings.runtimes.map(describeRuntime);
  const report = {
    schemaVersion: 2, runId, generatedAt: new Date().toISOString(), finishedAt: null as string | null,
    git: { commit: command("git", ["rev-parse", "HEAD"]), dirty: !!command("git", ["status", "--porcelain"]) },
    machine: { platform: process.platform, os: release(), arch: process.arch, cpu: cpus()[0]?.model },
    bun: Bun.version, nodeEnv: "production", compiler: null as { version: string; sha256: string } | null,
    argv: process.argv.slice(2), settings, fixtures, provenance, checks, runtimes, rows,
    comparison: settings.control ? "A/A control. Both original and compiled fields contain the original bundle." : "original vs alloyc balanced",
    status: "running",
    notes: "Local, serial. RSS is a whole-process snapshot after fixed load. Ratios are medians of within-block original/compiled values. Each runtime has a separate complete-suite gate.",
    coverage: {} as Record<string, object>,
  };
  function save() {
    writeFileSync(path + ".tmp", JSON.stringify(report, null, 2) + "\n");
    renameSync(path + ".tmp", path);
  }
  console.log(`Writing ${path}`);
  save();
  const tmp = mkdtempSync(join(tmpdir(), "alloykit-workers-"));
  try {
    if (!settings.control) {
      report.compiler = { version: command(compiler, ["--version"]), sha256: sha256(readFileSync(compiler)) };
    }
    for (const spec of fixtures) {
      const dir = join(tmp, spec.id);
      const targets = rows.filter(row => row.id === spec.id);
      try {
        const { appDir, ...source } = prepareFixture(spec, dir);
        provenance[spec.id] = source;
        provenance[spec.id] = { ...source, build: bundle(spec, appDir, dir) };
      } catch (e) {
        for (const row of targets) {
          row.status = "blocked";
          row.error = message(e);
        }
        console.error(spec.id, message(e));
        save();
        continue;
      }
      for (const row of targets) {
        try {
          if (!runtimes.find(x => x.runtime === row.runtime)?.version) {
            row.status = "blocked";
            row.error = `Unavailable runtime: ${row.runtime}`;
          } else {
            await runRow(row, spec, dir, checks[spec.id]!, settings, save);
          }
        } catch (e) {
          row.status = "failed";
          row.error = message(e);
        }
        save();
        console.log(spec.id, row.runtime, row.status, row.error ?? `${row.blocks.length} paired blocks`);
      }
    }
  } catch (e) {
    for (const row of rows.filter(x => x.status === "pending")) {
      row.status = "blocked";
      row.error = message(e);
    }
    console.error(message(e));
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
  let unchanged = true;
  if (report.compiler) {
    try { unchanged = report.compiler.sha256 === sha256(readFileSync(compiler)); }
    catch { unchanged = false; }
  }
  if (!unchanged) {
    for (const row of rows) {
      row.status = "blocked";
      row.error = "Compiler changed during measurement";
      delete row.summary;
    }
  }
  for (const runtime of settings.runtimes) {
    const group = rows.filter(row => row.runtime === runtime);
    const passed = group.filter(row => row.status === "passed").length;
    const geomean = settings.control || settings.smoke || report.git.dirty ? null : completeGeomean(WORKERS.map(s => s.id), group.map(row => ({
      id: row.id, status: row.status, ...(row.summary ? { ratio: row.summary.latencyUs.ratio } : {}),
    })));
    report.coverage[runtime] = { passed, selected: group.length, total: WORKERS.length, latencyGeomean: geomean };
    console.log(`${runtime} ${passed}/${group.length} passed, ${WORKERS.length} total. Suite latency ratio: ${geomean ?? "withheld"}`);
  }
  report.status = rows.every(row => row.status === "passed") ? "passed" : "failed";
  report.finishedAt = new Date().toISOString();
  save();
  if (report.status !== "passed") process.exitCode = 1;
}

await main();
