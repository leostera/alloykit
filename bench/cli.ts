import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { cpus, release, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { sha256 } from "./apps/bundle";
import { prepareCli } from "./apps/cli-build";
import { CLI_IDS, CLI_PACKAGES, operation, type Cli } from "./apps/cli-inputs";
import { runCli, summarizeCli, verifyCli } from "./apps/cli-run";
import { OPENCODE, openCodeArgs } from "./apps/opencode";
import { orderFor, type Variant } from "./apps/statistics";

const root = resolve(import.meta.dir, "..");
const compiler = resolve(process.env.ALLOYC_BIN || join(root, "target/release/alloyc"));

export function cliOptions(argv: string[]) {
  const { values } = parseArgs({ args: argv, options: {
    app: { type: "string" }, smoke: { type: "boolean" }, control: { type: "boolean" }, help: { type: "boolean" },
  } });
  if (values.help) {
    console.log(`bun run bench:cli [--app ${CLI_IDS.join(",")}] [--control] [--smoke]`);
    process.exit(0);
  }
  const apps = values.app?.split(",") ?? [...CLI_IDS];
  if (new Set(apps).size !== apps.length || apps.some(id => !CLI_IDS.some(x => x === id))) {
    throw new Error(`Select distinct CLI names from ${CLI_IDS.join(", ")}`);
  }
  return { apps: apps as Cli[], smoke: !!values.smoke, control: !!values.control, blocks: values.smoke ? 2 : 10 };
}

type Sample = ReturnType<typeof runCli>;
type Pair = Record<Variant, Sample> & { order: readonly Variant[] };

function describe(id: Cli) {
  if (id === "opencode") return {
    ...OPENCODE, args: openCodeArgs, description: "List 25 root sessions for the current project from 500 seeded records",
  };
  const task = operation(id);
  return {
    ...CLI_PACKAGES[id], description: task.description, args: task.args, input: task.input, output: task.output,
    inputBytes: Buffer.byteLength(task.source), inputSha256: sha256(task.source),
  };
}

interface Row {
  id: Cli;
  operation: ReturnType<typeof describe>;
  status: "pending" | "passed" | "failed" | "blocked";
  stage: "prepare" | "original" | "compile" | "compiled" | "measure" | "done";
  error?: string;
  provenance?: object;
  baseline?: object;
  candidate?: object;
  checks: Partial<Record<Variant, Sample>>;
  blocks: Pair[];
  summary?: ReturnType<typeof summarizeCli>;
}

async function main() {
  const settings = cliOptions(process.argv.slice(2));
  const rows: Row[] = settings.apps.map(id => ({
    id, operation: describe(id), status: "pending", stage: "prepare", checks: {}, blocks: [],
  }));
  const git = (...args: string[]) => execFileSync("git", args, { cwd: root, encoding: "utf8" }).trim();
  const generatedAt = new Date().toISOString();
  const runId = generatedAt.replaceAll(":", "-") + "-cli-" + crypto.randomUUID().slice(0, 8);
  const dir = join(root, "bench/results/runs", runId);
  mkdirSync(dir, { recursive: true });
  const path = join(dir, "cli.json");
  const report = {
    schemaVersion: 2, runId, generatedAt, finishedAt: null as string | null,
    status: "running", argv: process.argv.slice(2), settings,
    git: { commit: git("rev-parse", "HEAD"), dirty: !!git("status", "--porcelain") },
    machine: { platform: process.platform, arch: process.arch, os: release(), cpu: cpus()[0]?.model, bun: Bun.version },
    comparison: settings.control ? "A/A. Both slots contain the original JS." : "original vs alloyc balanced",
    compiler: null as { sha256: string; version: string } | null,
    method: "One fresh CLI process per operation, spawn through exit. Setup and validation excluded. One preflight per side. Median paired ratios, no suite score. Peak process RSS in KiB on macOS. Bytes cover selected JS chunks only.",
    coverage: { passed: 0, selected: rows.length, total: CLI_IDS.length }, rows,
  };
  const save = () => {
    report.coverage.passed = rows.filter(r => r.status === "passed").length;
    writeFileSync(path + ".tmp", JSON.stringify(report, null, 2) + "\n");
    renameSync(path + ".tmp", path);
  };
  console.log("Writing", path);
  save();
  try {
    if (!settings.control) report.compiler = {
      sha256: sha256(readFileSync(compiler)),
      version: execFileSync(compiler, ["--version"], { encoding: "utf8", timeout: 10_000 }).trim(),
    };
    for (const row of rows) {
      console.log(row.id, row.operation.description);
      const stage = mkdtempSync(join(tmpdir(), "alloykit-cli-"));
      try {
        const app = prepareCli(row.id, stage);
        row.provenance = app.provenance;
        row.baseline = app.baseline;
        row.stage = "original";
        save();
        const sample = (entry: string) => runCli(row.id, app.binary, app.original, entry);
        const reference = sample(app.original);
        row.checks.original = reference;
        row.stage = "compile";
        save();
        const { entry, ...candidate } = app.candidate(settings.control ? null : compiler);
        row.candidate = candidate;
        row.stage = "compiled";
        save();
        row.checks.compiled = sample(entry);
        verifyCli(reference, row.checks.compiled);
        row.stage = "measure";
        save();
        for (let i = 0; i < settings.blocks; i++) {
          const order = orderFor(i, CLI_IDS.indexOf(row.id));
          const pair: Partial<Pair> = {};
          for (const variant of order) {
            const value = sample(variant === "original" ? app.original : entry);
            verifyCli(reference, value);
            pair[variant] = value;
          }
          if (!pair.original || !pair.compiled) throw new Error("Incomplete pair");
          row.blocks.push({ order, original: pair.original, compiled: pair.compiled });
          save();
        }
        if (!settings.smoke) row.summary = summarizeCli(row.blocks, settings.blocks);
        row.status = "passed";
        row.stage = "done";
      } catch (error) {
        row.status = row.stage === "prepare" ? "blocked" : "failed";
        row.error = String(error).slice(-2000);
      } finally {
        save();
        rmSync(stage, { recursive: true, force: true });
      }
      console.log(row.id, row.status, row.error?.slice(-650) ?? `${row.blocks.length} pairs`);
    }
    if (report.compiler && report.compiler.sha256 !== sha256(readFileSync(compiler))) {
      throw new Error("Compiler changed during run");
    }
  } catch (error) {
    for (const row of rows) {
      if (row.status === "failed") continue;
      row.status = "blocked";
      row.error = String(error).slice(-1600);
      delete row.summary;
    }
    console.error(String(error));
  }
  report.finishedAt = new Date().toISOString();
  report.status = rows.every(r => r.status === "passed") ? "passed" : "failed";
  save();
  console.log(`${report.coverage.passed}/${rows.length} selected CLIs passed`);
  if (report.status !== "passed") process.exitCode = 1;
}

if (import.meta.main) await main();
