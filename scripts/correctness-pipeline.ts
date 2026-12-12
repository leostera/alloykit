/**
 * AlloyKit Oracle — Unified Correctness Pipeline Runner.
 *
 * Runs ALL AlloyKit differential oracle suites across compiler engines
 * (`rust`, `ts`, `ts-postbundle`, or `all`) without triggering Cargo/tsc builds.
 *
 * Usage:
 *   bun scripts/correctness-pipeline.ts                          # default: rust + ts
 *   bun scripts/correctness-pipeline.ts --engine=rust            # native Rust alloyc only
 *   bun scripts/correctness-pipeline.ts --engine=ts              # per-file TS only
 *   bun scripts/correctness-pipeline.ts --engine=ts-postbundle   # post-bundle TS alloyc only
 *   bun scripts/correctness-pipeline.ts --engine=all             # all 3 engines
 *   bun scripts/correctness-pipeline.ts --suite=hono,schema,audit10
 *   bun scripts/correctness-pipeline.ts --with-upstream          # also run 619-test Hono@5.0.0 upstream suite
 *   bun scripts/correctness-pipeline.ts --json                   # emit JSON scorecard
 */

import { existsSync } from "node:fs";
import { resolve } from "node:path";

const REPO_ROOT = resolve(import.meta.dir, "..");

type EngineMode = "rust" | "ts" | "ts-postbundle";

interface SuiteDef {
  readonly id: string;
  readonly file: string;
  readonly timeoutMs: number;
  /** Whether this suite runs for all engines or only specific ones. */
  readonly engines?: ReadonlyArray<EngineMode>;
}

const ALL_SUITES: ReadonlyArray<SuiteDef> = [
  { id: "audit10", file: "test/audit10-soundness.test.ts", timeoutMs: 30_000 },
  { id: "audit11", file: "test/audit11-soundness.test.ts", timeoutMs: 30_000 },
  { id: "audit12", file: "test/audit12-soundness.test.ts", timeoutMs: 30_000 },
  { id: "audit13", file: "test/audit13-soundness.test.ts", timeoutMs: 30_000 },
  { id: "alloyc", file: "test/alloyc-oracle.test.ts", timeoutMs: 30_000 },
  { id: "plugins", file: "test/plugins-postbundle.test.ts", timeoutMs: 30_000 },
  { id: "hono", file: "test/hono-oracle.test.ts", timeoutMs: 30_000 },
  { id: "schema", file: "test/schema-oracle.test.ts", timeoutMs: 45_000 },
  { id: "ts", file: "test/ts-oracle.test.ts", timeoutMs: 45_000 },
  { id: "trpc", file: "test/trpc-oracle.test.ts", timeoutMs: 30_000 },
  { id: "xstate", file: "test/xstate-oracle.test.ts", timeoutMs: 30_000 },
  { id: "drizzle", file: "test/drizzle-oracle.test.ts", timeoutMs: 30_000 },
  { id: "effect", file: "test/oracle.test.ts", timeoutMs: 45_000 },
  { id: "equivalence", file: "test/equivalence.test.ts", timeoutMs: 45_000 },
  { id: "fuzz", file: "test/fuzz.test.ts", timeoutMs: 45_000 },
];

interface SuiteRunResult {
  readonly suite: string;
  readonly engine: EngineMode;
  readonly ok: boolean;
  readonly pass: number;
  readonly fail: number;
  readonly skip: number;
  readonly ms: number;
  readonly errorSnippet?: string;
}

function parseBunTestSummary(output: string): { pass: number; fail: number; skip: number } {
  const passM = output.match(/^\s*(\d+)\s+pass\b/m);
  const failM = output.match(/^\s*(\d+)\s+fail\b/m);
  const skipM = output.match(/^\s*(\d+)\s+skip\b/m);
  return {
    pass: passM ? Number(passM[1]) : 0,
    fail: failM ? Number(failM[1]) : 0,
    skip: skipM ? Number(skipM[1]) : 0,
  };
}

function runBunSuite(suite: SuiteDef, engine: EngineMode): SuiteRunResult {
  const t0 = performance.now();
  const proc = Bun.spawnSync(
    ["bun", "test", "--timeout", String(suite.timeoutMs), suite.file],
    {
      cwd: REPO_ROOT,
      env: {
        ...process.env,
        ALLOYKIT_ORACLE_ENGINE: engine,
      },
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  const ms = Math.round(performance.now() - t0);
  const out =
    new TextDecoder().decode(proc.stdout) + "\n" + new TextDecoder().decode(proc.stderr);
  const counts = parseBunTestSummary(out);
  const ok = proc.exitCode === 0 && counts.fail === 0;

  let errorSnippet: string | undefined;
  if (!ok) {
    const failLines = out
      .split("\n")
      .filter((l) => l.includes("(fail)") || l.includes("error:") || l.includes("Error:"))
      .slice(0, 8);
    errorSnippet = failLines.length > 0 ? failLines.join("\n") : out.slice(-600);
  }

  return {
    suite: suite.id,
    engine,
    ok,
    pass: counts.pass,
    fail: counts.fail,
    skip: counts.skip,
    ms,
    ...(errorSnippet !== undefined ? { errorSnippet } : {}),
  };
}

function runHonoUpstream(engine: EngineMode): SuiteRunResult {
  const t0 = performance.now();
  const proc = Bun.spawnSync(
    ["bun", "scripts/hono-upstream-oracle.ts", `--engine=${engine}`],
    {
      cwd: REPO_ROOT,
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  const ms = Math.round(performance.now() - t0);
  const out =
    new TextDecoder().decode(proc.stdout) + "\n" + new TextDecoder().decode(proc.stderr);
  const compiledM = out.match(/Compiled\s*:\s*(\d+)\/(\d+)\s+passed/);
  const regM = out.match(/Regress\s*:\s*(\d+)/);
  const pass = compiledM ? Number(compiledM[1]) : 0;
  const total = compiledM ? Number(compiledM[2]) : 0;
  const fail = regM ? Number(regM[1]) : Math.max(0, total - pass);
  const ok = proc.exitCode === 0 && fail === 0;

  return {
    suite: "hono-upstream-619",
    engine,
    ok,
    pass,
    fail,
    skip: 0,
    ms,
    ...(!ok ? { errorSnippet: out.slice(-800) } : {}),
  };
}

function runEffectUpstream(engine: EngineMode): SuiteRunResult {
  const t0 = performance.now();
  const proc = Bun.spawnSync(
    ["bun", "scripts/upstream-oracle.ts", `--engine=${engine}`],
    {
      cwd: REPO_ROOT,
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  const ms = Math.round(performance.now() - t0);
  const out =
    new TextDecoder().decode(proc.stdout) + "\n" + new TextDecoder().decode(proc.stderr);
  const fusedM = out.match(/Fused\s*:\s*(\d+)\/(\d+)\s+passed/);
  const regM = out.match(/Regress\s*:\s*(\d+)/);
  const pass = fusedM ? Number(fusedM[1]) : 0;
  const total = fusedM ? Number(fusedM[2]) : 0;
  const fail = regM ? Number(regM[1]) : Math.max(0, total - pass);
  const ok = proc.exitCode === 0 && fail === 0;

  return {
    suite: "effect-upstream",
    engine,
    ok,
    pass,
    fail,
    skip: 0,
    ms,
    ...(!ok ? { errorSnippet: out.slice(-800) } : {}),
  };
}

function runExternalRepos(engine: EngineMode): SuiteRunResult {
  const t0 = performance.now();
  const proc = Bun.spawnSync(
    ["bun", "scripts/external-oracle.ts", `--engine=${engine}`],
    {
      cwd: REPO_ROOT,
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  const ms = Math.round(performance.now() - t0);
  const out =
    new TextDecoder().decode(proc.stdout) + "\n" + new TextDecoder().decode(proc.stderr);
  const totM = out.match(/TOTAL\s+base=(\d+)\s+fused=(\d+)\s+regress=(\d+)/);
  const pass = totM ? Number(totM[2]) : 0;
  const fail = totM ? Number(totM[3]) : proc.exitCode === 0 ? 0 : 1;
  const ok = proc.exitCode === 0 && fail === 0;

  return {
    suite: "external-repos",
    engine,
    ok,
    pass,
    fail,
    skip: 0,
    ms,
    ...(!ok ? { errorSnippet: out.slice(-800) } : {}),
  };
}

// Parse CLI flags
let engines: EngineMode[] = ["rust", "ts"];
let suiteFilter: Set<string> | null = null;
let withUpstream = false;
let jsonMode = false;

for (const arg of process.argv.slice(2)) {
  if (arg.startsWith("--engine=")) {
    const val = arg.slice("--engine=".length).trim().toLowerCase();
    if (val === "all") engines = ["rust", "ts", "ts-postbundle"];
    else if (val === "rust" || val === "ts" || val === "ts-postbundle") engines = [val];
    else {
      console.error(`Unknown --engine=${val}. Expected rust | ts | ts-postbundle | all.`);
      process.exit(2);
    }
  } else if (arg.startsWith("--suite=")) {
    suiteFilter = new Set(
      arg
        .slice("--suite=".length)
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean),
    );
  } else if (arg === "--with-upstream") {
    withUpstream = true;
  } else if (arg === "--json") {
    jsonMode = true;
  } else {
    console.error(`Unknown flag: ${arg}`);
    process.exit(2);
  }
}

// Verify Rust binary / NAPI addon exists before running rust mode
if (engines.includes("rust")) {
  const hasNapi = existsSync(resolve(REPO_ROOT, "target/release/alloyc.node"));
  const hasCli = existsSync(resolve(REPO_ROOT, "target/release/alloyc"));
  if (!hasNapi && !hasCli) {
    console.error(
      "Missing native Rust alloyc binary/addon in target/release/. Build alloyc-cli/alloyc-napi first.",
    );
    process.exit(2);
  }
}

const selectedSuites = ALL_SUITES.filter((s) => !suiteFilter || suiteFilter.has(s.id));
const results: SuiteRunResult[] = [];

if (!jsonMode) {
  console.log(
    `AlloyKit Oracle Correctness Pipeline — engines=[${engines.join(", ")}] suites=${selectedSuites.length}${withUpstream ? " + hono-upstream-619" : ""}\n`,
  );
}

for (const engine of engines) {
  for (const suite of selectedSuites) {
    if (suite.engines && !suite.engines.includes(engine)) continue;
    const res = runBunSuite(suite, engine);
    results.push(res);
    if (!jsonMode) {
      const status = res.ok ? "PASS" : "FAIL";
      console.log(
        `[${status}] ${engine.padEnd(13)} ${suite.id.padEnd(16)} pass=${String(res.pass).padStart(3)} fail=${String(res.fail).padStart(2)} skip=${String(res.skip).padStart(2)} (${res.ms}ms)`,
      );
      if (!res.ok && res.errorSnippet) {
        console.log(
          res.errorSnippet
            .split("\n")
            .map((l) => `       ${l}`)
            .join("\n"),
        );
      }
    }
  }
  if (withUpstream) {
    for (const runFn of [runHonoUpstream, runEffectUpstream, runExternalRepos]) {
      const up = runFn(engine);
      results.push(up);
      if (!jsonMode) {
        const status = up.ok ? "PASS" : "FAIL";
        console.log(
          `[${status}] ${engine.padEnd(13)} ${up.suite.padEnd(16)} pass=${String(up.pass).padStart(4)} fail=${String(up.fail).padStart(2)} skip= 0 (${up.ms}ms)`,
        );
        if (!up.ok && up.errorSnippet) {
          console.log(
            up.errorSnippet
              .split("\n")
              .map((l) => `       ${l}`)
              .join("\n"),
          );
        }
      }
    }
  }
}

const totalPass = results.reduce((a, r) => a + r.pass, 0);
const totalFail = results.reduce((a, r) => a + r.fail, 0);
const totalSkip = results.reduce((a, r) => a + r.skip, 0);
const failedSuites = results.filter((r) => !r.ok);

if (jsonMode) {
  console.log(
    JSON.stringify(
      {
        ok: failedSuites.length === 0,
        engines,
        totals: { pass: totalPass, fail: totalFail, skip: totalSkip, suites: results.length, failedSuites: failedSuites.length },
        results,
      },
      null,
      2,
    ),
  );
} else {
  console.log(
    `\nSUMMARY: ${results.length - failedSuites.length}/${results.length} suite runs PASS | tests: ${totalPass} pass, ${totalFail} fail, ${totalSkip} skip`,
  );
}

if (failedSuites.length > 0) {
  process.exit(1);
}
