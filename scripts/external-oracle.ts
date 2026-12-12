/**
 * Real-world Open-Source Effect Library Differential Oracle.
 *
 * Runs unmodified third-party Effect repositories (pinned as shallow git submodules
 * under `tests/external/`) through their own Vitest suites:
 *   1. Baseline (native `effect`, AlloyKit off)
 *   2. AlloyKit (`@alloykit/vite` compiling BOTH library `src/` and `test/` files)
 *
 * Verifies 0 regressions across every single test case and reports AOT compilation
 * coverage split by `src/` vs `test/`.
 *
 * Usage:
 *   bun run test:external                                     # runs all submodules
 *   bun scripts/external-oracle.ts tests/external/effetch     # runs one library
 */

import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

const repoRoot = path.resolve(import.meta.dirname, "..");

interface TargetSpec {
  readonly label: string;
  readonly dir: string;
  readonly extraArgs: ReadonlyArray<string>;
}

const DEFAULT_TARGETS: ReadonlyArray<TargetSpec> = [
  { label: "effetch", dir: path.join(repoRoot, "tests/external/effetch"), extraArgs: [] },
  { label: "effect-local/packages/local", dir: path.join(repoRoot, "tests/external/effect-local/packages/local"), extraArgs: [] },
  { label: "effect-machine", dir: path.join(repoRoot, "tests/external/effect-machine"), extraArgs: [] },
];

let oracleEngine = (process.env.ALLOYKIT_ORACLE_ENGINE ?? "ts").trim().toLowerCase();
const rawArgs: string[] = [];
for (const a of process.argv.slice(2)) {
  if (a.startsWith("--engine=")) {
    oracleEngine = a.slice("--engine=".length).trim().toLowerCase();
  } else {
    rawArgs.push(a);
  }
}

const cliTarget = rawArgs[0];
const targets: ReadonlyArray<TargetSpec> = cliTarget
  ? [{ label: cliTarget, dir: path.resolve(repoRoot, cliTarget), extraArgs: rawArgs.slice(1) }]
  : DEFAULT_TARGETS;

interface VitestAssertion {
  readonly fullName: string;
  readonly status: "passed" | "failed" | "skipped" | "pending" | "todo";
  readonly failureMessages: ReadonlyArray<string>;
}
interface VitestFileResult {
  readonly name: string;
  readonly status: string;
  readonly message?: string;
  readonly assertionResults: ReadonlyArray<VitestAssertion>;
}
interface VitestReport {
  readonly numTotalTests: number;
  readonly numPassedTests: number;
  readonly numFailedTests: number;
  readonly testResults: ReadonlyArray<VitestFileResult>;
}

function findVitestMjs(startDir: string): string {
  let cur = startDir;
  for (let i = 0; i < 6; i++) {
    const candidate = path.join(cur, "node_modules", "vitest", "vitest.mjs");
    if (fs.existsSync(candidate)) return candidate;
    const parent = path.dirname(cur);
    if (parent === cur) break;
    cur = parent;
  }
  throw new Error(`vitest not found walking up from ${startDir}. Run: bun run setup:external`);
}

function indexTests(targetDir: string, report: VitestReport): Map<string, { status: string; msg?: string }> {
  const m = new Map<string, { status: string; msg?: string }>();
  for (const file of report.testResults) {
    const rel = path.relative(targetDir, file.name);
    for (const a of file.assertionResults) {
      m.set(`${rel}::${a.fullName}`, { status: a.status, msg: a.failureMessages[0] });
    }
  }
  return m;
}

interface SummaryRow {
  readonly label: string;
  readonly basePassed: number;
  readonly baseTotal: number;
  readonly fusedPassed: number;
  readonly regressions: number;
  readonly srcCompiled: number;
  readonly srcTotal: number;
  readonly totalCompiled: number;
  readonly totalSites: number;
  readonly baseMs: number;
  readonly fusedMs: number;
}

function runTarget(spec: TargetSpec): SummaryRow {
  const targetDir = spec.dir;
  if (!fs.existsSync(targetDir)) {
    throw new Error(`Submodule missing at ${targetDir}. Run: bun run setup:external`);
  }
  const vitestMjs = findVitestMjs(targetDir);
  const origConfig = ["vitest.config.ts", "vitest.config.mts", "vitest.config.js", "vitest.config.mjs"]
    .map((f) => path.join(targetDir, f))
    .find((p) => fs.existsSync(p));

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "alloykit-ext-oracle-"));
  const wrapperConfigPath = path.join(tmpDir, "vitest.alloykit.config.mjs");
  const alloykitViteDist = path.join(repoRoot, "packages/alloykit-vite/dist/index.js");
  const alloykitRuntimeDist = path.join(repoRoot, "packages/alloykit-effect/dist/runtime.js");
  const napiAddonPath = path.join(repoRoot, "target/release/alloyc.node");

  const wrapperConfig = `
import * as fs from "node:fs";
import { createRequire } from "node:module";
import * as path from "node:path";
import { alloykit } from ${JSON.stringify(alloykitViteDist)};

${
  origConfig
    ? `import origMod from ${JSON.stringify(origConfig)};
const baseCfg = typeof origMod === "function" ? await origMod({ mode: "test", command: "serve" }) : (origMod ?? {});`
    : `const baseCfg = {};`
}

const enabled = process.env.ALLOYKIT_FUSE === "1";
const engine = (process.env.ALLOYKIT_ORACLE_ENGINE ?? "ts").trim().toLowerCase();
const statsFile = process.env.ALLOYKIT_STATS_FILE;

const existingAliases = baseCfg.resolve?.alias;
const runtimeAlias = {
  find: /^@alloykit\\/effect\\/runtime$/,
  replacement: ${JSON.stringify(alloykitRuntimeDist)},
};
let mergedAlias;
if (Array.isArray(existingAliases)) {
  mergedAlias = [...existingAliases, runtimeAlias];
} else if (existingAliases && typeof existingAliases === "object") {
  mergedAlias = { ...existingAliases, "@alloykit/effect/runtime": ${JSON.stringify(alloykitRuntimeDist)} };
} else {
  mergedAlias = [runtimeAlias];
}

const plugins = [...(baseCfg.plugins ?? [])];
if (enabled) {
  if (engine === "rust") {
    const req = createRequire(import.meta.url);
    const napi = req(${JSON.stringify(napiAddonPath)});
    plugins.push({
      name: "alloykit-oracle-rust-post",
      enforce: "post",
      transform(code, id) {
        const cleanId = id.split("?")[0];
        if (cleanId.includes("node_modules") || !/\\.(?:[cm]?ts|[cm]?js)$/.test(cleanId)) return null;
        const res = napi.compileBundleSync(code, {
          filePath: cleanId,
          target: "cloudflare-workerd-v8",
          minify: false,
        });
        if (statsFile && (res.stats.adapterSites > 0 || res.stats.constFoldSites > 0)) {
          fs.appendFileSync(statsFile, JSON.stringify({ filePath: cleanId, kind: "compiled", site: "rust:alloyc" }) + "\\n");
        }
        if (res.code === code) return null;
        return { code: res.code, map: null };
      },
    });
  } else {
    plugins.push(
      alloykit({
        dev: true,
        onUnsupported: "fallback",
        bridgeTestEffects: true,
        onDiagnostic(d) {
          if (statsFile) {
            fs.appendFileSync(statsFile, JSON.stringify(d) + "\\n");
          }
        },
      }),
    );
  }
}

export default {
  ...baseCfg,
  root: ${JSON.stringify(targetDir)},
  cacheDir: path.join(${JSON.stringify(tmpDir)}, enabled ? "vite-cache-fused" : "vite-cache-base"),
  resolve: {
    ...(baseCfg.resolve ?? {}),
    alias: mergedAlias,
  },
  plugins,
  test: {
    ...(baseCfg.test ?? {}),
    typecheck: { enabled: false },
  },
};
`;

  fs.writeFileSync(wrapperConfigPath, wrapperConfig);

  function execVitest(fuse: boolean): { report: VitestReport; statsPath?: string; wallMs: number } {
    const outPath = path.join(tmpDir, `${fuse ? "fused" : "base"}.json`);
    const statsPath = fuse ? path.join(tmpDir, "stats.jsonl") : undefined;
    const t0 = performance.now();
    const proc = spawnSync(
      "node",
      [
        "--expose-gc",
        vitestMjs,
        "run",
        "--config",
        wrapperConfigPath,
        "--reporter=json",
        `--outputFile=${outPath}`,
        ...spec.extraArgs,
      ],
      {
        cwd: targetDir,
        env: {
          ...process.env,
          ALLOYKIT_FUSE: fuse ? "1" : "0",
          ALLOYKIT_ORACLE_ENGINE: oracleEngine,
          ...(statsPath ? { ALLOYKIT_STATS_FILE: statsPath } : {}),
        },
        encoding: "utf8",
        maxBuffer: 64 * 1024 * 1024,
      },
    );
    const wallMs = performance.now() - t0;
    if (!fs.existsSync(outPath)) {
      fs.rmSync(tmpDir, { recursive: true, force: true });
      throw new Error(`Vitest failed to produce JSON report (fuse=${fuse}):\n${proc.stdout}\n${proc.stderr}`);
    }
    const report = JSON.parse(fs.readFileSync(outPath, "utf8")) as VitestReport;
    return { report, statsPath, wallMs };
  }

  try {
    console.log(`\n=== External Effect Library Oracle (${oracleEngine}): ${spec.label} ===`);
    const base = execVitest(false);
    const fused = execVitest(true);

    const baseMap = indexTests(targetDir, base.report);
    const fusedMap = indexTests(targetDir, fused.report);

    const regressions: Array<{ id: string; msg: string }> = [];
    for (const [id, b] of baseMap) {
      if (b.status !== "passed") continue;
      const f = fusedMap.get(id);
      if (!f) {
        regressions.push({ id, msg: "test missing in fused run (likely module transform/load error)" });
      } else if (f.status !== "passed") {
        regressions.push({ id, msg: f.msg ?? `status=${f.status}` });
      }
    }

    let srcCompiled = 0, srcFallback = 0, testCompiled = 0, testFallback = 0;
    const compiledSites = new Map<string, number>();
    if (fused.statsPath && fs.existsSync(fused.statsPath)) {
      for (const line of fs.readFileSync(fused.statsPath, "utf8").split("\n")) {
        if (!line.trim()) continue;
        const d = JSON.parse(line) as { filePath: string; kind: "compiled" | "fallback"; site: string };
        const isTest = d.filePath.includes("/test/") || d.filePath.includes(".test.");
        if (d.kind === "compiled") {
          if (isTest) testCompiled++;
          else srcCompiled++;
          compiledSites.set(d.site, (compiledSites.get(d.site) ?? 0) + 1);
        } else {
          if (isTest) testFallback++;
          else srcFallback++;
        }
      }
    }

    const srcTotal = srcCompiled + srcFallback;
    const totalCompiled = srcCompiled + testCompiled;
    const totalSites = srcTotal + testCompiled + testFallback;
    const srcPct = srcTotal > 0 ? ((srcCompiled / srcTotal) * 100).toFixed(1) : "n/a";
    console.log(`Baseline : ${base.report.numPassedTests}/${base.report.numTotalTests} passed (${(base.wallMs / 1000).toFixed(2)}s)`);
    console.log(`AlloyKit : ${fused.report.numPassedTests}/${fused.report.numTotalTests} passed (${(fused.wallMs / 1000).toFixed(2)}s)`);
    console.log(`Regress  : ${regressions.length}`);
    console.log(`src/ AOT : ${srcCompiled}/${srcTotal} (${srcPct}%) | total: ${totalCompiled}/${totalSites}`);
    if (compiledSites.size > 0) {
      console.log(`Sites    : ${[...compiledSites.entries()].sort((a, b) => b[1] - a[1]).map(([k, v]) => `${k}=${v}`).join(", ")}`);
    }
    if (regressions.length > 0) {
      console.log("\n=== REGRESSIONS (first 10) ===");
      for (const r of regressions.slice(0, 10)) {
        console.log(`- ${r.id}\n  ${r.msg.slice(0, 260)}`);
      }
    }

    return {
      label: spec.label,
      basePassed: base.report.numPassedTests,
      baseTotal: base.report.numTotalTests,
      fusedPassed: fused.report.numPassedTests,
      regressions: regressions.length,
      srcCompiled,
      srcTotal,
      totalCompiled,
      totalSites,
      baseMs: base.wallMs,
      fusedMs: fused.wallMs,
    };
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

const rows: SummaryRow[] = [];
for (const spec of targets) {
  rows.push(runTarget(spec));
}

if (rows.length > 1) {
  console.log("\n=== EXTERNAL EFFECT LIBRARIES SUMMARY ===");
  let totalBase = 0, totalFused = 0, totalReg = 0;
  for (const r of rows) {
    totalBase += r.basePassed;
    totalFused += r.fusedPassed;
    totalReg += r.regressions;
    const srcPct = r.srcTotal > 0 ? `${((r.srcCompiled / r.srcTotal) * 100).toFixed(1)}%` : "n/a";
    console.log(
      `  ${r.label.padEnd(28)} base=${r.basePassed}/${r.baseTotal}  fused=${r.fusedPassed}/${r.baseTotal}  regress=${r.regressions}  srcAOT=${r.srcCompiled}/${r.srcTotal} (${srcPct})`,
    );
  }
  console.log(`  ${"TOTAL".padEnd(28)} base=${totalBase}  fused=${totalFused}  regress=${totalReg}`);
}

if (rows.some((r) => r.regressions > 0)) {
  process.exit(1);
}
