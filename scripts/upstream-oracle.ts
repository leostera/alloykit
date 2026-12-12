/**
 * Upstream Library Test-Suite Oracle Runner.
 *
 * Runs Effect's own upstream Vitest suite (`effect@4.2.1`) TWICE:
 *   1. Baseline (unmodified)
 *   2. Fused (transformed by `@alloykit/vite` in fallback mode)
 *
 * Compares per-test pass/fail status (failing loudly if ANY baseline-passing test
 * regresses under fusion) and summarizes AOT compilation rate + top fallback reasons.
 *
 * Usage:
 *   bun scripts/upstream-oracle.ts [test files...]
 *   bun scripts/upstream-oracle.ts --engine=rust [test files...]
 *   bun scripts/upstream-oracle.ts Effect.test.ts Layer.test.ts Match.test.ts Data.test.ts Context.test.ts Exit.test.ts
 */

import { existsSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const REPO_ROOT = resolve(import.meta.dir, "..");
const UPSTREAM_TEST_DIR = join(REPO_ROOT, ".cache/upstream/effect/packages/effect/test");

const defaultSuites = [
  "Context.test.ts",
  "Data.test.ts",
  "Effect.test.ts",
  "Exit.test.ts",
  "Layer.test.ts",
  "Match.test.ts",
];

let engine = (process.env.ALLOYKIT_ORACLE_ENGINE ?? "rust").trim().toLowerCase();
const positional: string[] = [];
for (const arg of process.argv.slice(2)) {
  if (arg.startsWith("--engine=")) {
    engine = arg.slice("--engine=".length).trim().toLowerCase();
  } else {
    positional.push(arg);
  }
}

const targets = (positional.length > 0 ? positional : defaultSuites).map((f) =>
  f.startsWith("/") || f.startsWith(".") ? f : join(UPSTREAM_TEST_DIR, f),
);

interface VitestAssertion {
  readonly fullName: string;
  readonly status: "passed" | "failed" | "skipped" | "pending" | "todo";
  readonly failureMessages?: ReadonlyArray<string>;
}

interface VitestFileResult {
  readonly name: string;
  readonly assertionResults: ReadonlyArray<VitestAssertion>;
}

interface VitestReport {
  readonly numTotalTests: number;
  readonly numPassedTests: number;
  readonly numFailedTests: number;
  readonly testResults: ReadonlyArray<VitestFileResult>;
}

async function runVitest(mode: "baseline" | "fused", diagLog?: string): Promise<VitestReport> {
  const outFile = join(tmpdir(), `alloykit-vitest-${mode}-${process.pid}.json`);
  if (existsSync(outFile)) rmSync(outFile);

  const proc = Bun.spawn(
    [
      join(REPO_ROOT, "node_modules/.bin/vitest"),
      "run",
      "--config",
      join(REPO_ROOT, "vitest.upstream.config.ts"),
      "--reporter=json",
      `--outputFile=${outFile}`,
      ...targets,
    ],
    {
      cwd: REPO_ROOT,
      env: {
        ...process.env,
        ALLOYKIT_FUSE: mode === "fused" ? "1" : "0",
        ALLOYKIT_ORACLE_ENGINE: engine,
        ...(diagLog ? { ALLOYKIT_DIAG_LOG: diagLog } : {}),
      },
      stdout: "pipe",
      stderr: "pipe",
    },
  );

  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);

  if (!existsSync(outFile)) {
    console.error(`[${mode}] vitest produced no JSON report (exit ${code})`);
    console.error(stderr.slice(-2000));
    console.error(stdout.slice(-2000));
    process.exit(1);
  }

  const report = JSON.parse(readFileSync(outFile, "utf8")) as VitestReport;
  rmSync(outFile, { force: true });
  return report;
}

const diagLog = join(tmpdir(), `alloykit-diag-${process.pid}.jsonl`);
if (existsSync(diagLog)) rmSync(diagLog);

console.log(`Running ${targets.length} upstream Effect@4.2.1 test file(s): baseline vs engine=${engine}...\n`);
const baseline = await runVitest("baseline");
const fused = await runVitest("fused", diagLog);

const baseStatus = new Map<string, string>();
for (const file of baseline.testResults) {
  for (const t of file.assertionResults) {
    baseStatus.set(`${file.name}::${t.fullName}`, t.status);
  }
}

const regressions: Array<{ key: string; msg: string }> = [];
const fusedStatus = new Map<string, string>();
for (const file of fused.testResults) {
  for (const t of file.assertionResults) {
    const key = `${file.name}::${t.fullName}`;
    fusedStatus.set(key, t.status);
    if (baseStatus.get(key) === "passed" && t.status !== "passed") {
      regressions.push({ key, msg: (t.failureMessages?.[0] ?? t.status).slice(0, 300) });
    }
  }
}

// Check for files that crashed at load time in fused mode
for (const [key, st] of baseStatus) {
  if (st === "passed" && !fusedStatus.has(key)) {
    regressions.push({ key, msg: "test missing in fused run (likely module compile/load error)" });
  }
}

console.log(`Baseline : ${baseline.numPassedTests}/${baseline.numTotalTests} passed (${baseline.numFailedTests} failed)`);
console.log(`Fused    : ${fused.numPassedTests}/${fused.numTotalTests} passed (${fused.numFailedTests} failed)`);
console.log(`Regress  : ${regressions.length}\n`);

if (existsSync(diagLog)) {
  const lines = readFileSync(diagLog, "utf8").trim().split("\n").filter(Boolean);
  let compiled = 0;
  let fallback = 0;
  const reasons = new Map<string, number>();
  for (const line of lines) {
    const d = JSON.parse(line) as { kind: string; reason?: string };
    if (d.kind === "compiled") compiled++;
    else {
      fallback++;
      const bucket = (d.reason ?? "unknown").replace(/:.*/s, "").trim();
      reasons.set(bucket, (reasons.get(bucket) ?? 0) + 1);
    }
  }
  const total = compiled + fallback;
  const pct = total > 0 ? ((compiled / total) * 100).toFixed(1) : "0.0";
  console.log(`Sites    : ${compiled} compiled, ${fallback} fallback (${pct}% AOT)`);
  const top = [...reasons.entries()].sort((a, b) => b[1] - a[1]).slice(0, 12);
  if (top.length > 0) {
    console.log("\nTop fallback reasons:");
    for (const [r, c] of top) {
      console.log(`  ${String(c).padStart(4)}  ${r}`);
    }
  }
  rmSync(diagLog, { force: true });
}

if (regressions.length > 0) {
  console.log("\n=== REGRESSIONS (first 15) ===");
  for (const r of regressions.slice(0, 15)) {
    const shortKey = r.key.replace(UPSTREAM_TEST_DIR + "/", "");
    console.log(`\n- ${shortKey}\n  ${r.msg.replace(/\n/g, "\n  ")}`);
  }
  process.exit(1);
}
