/**
 * Upstream Hono@5.0.0 differential oracle (619 tests across 19 upstream suites).
 *
 * Usage:
 *   bun scripts/hono-upstream-oracle.ts                        # default: per-file TS (@alloykit/hono)
 *   bun scripts/hono-upstream-oracle.ts --engine=rust          # post-bundle native Rust `alloyc`
 *   bun scripts/hono-upstream-oracle.ts --engine=ts-postbundle # post-bundle TS `@alloykit/alloyc`
 *   bun scripts/hono-upstream-oracle.ts --engine=rust src/hono.test.ts
 */

import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import * as esbuild from "esbuild";
import { compileBundle, compileBundleAuto } from "@alloykit/alloyc";

const REPO_ROOT = resolve(import.meta.dir, "..");
const HONO_ROOT = resolve(REPO_ROOT, ".cache/upstream/hono");
const HONO_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-hono/src/runtime.ts");
const HONO_COMPILER = resolve(REPO_ROOT, "packages/alloykit-hono/dist/index.js");

const DEFAULT_SUITES = [
  "src/hono.test.ts",
  "src/middleware/cors/index.test.ts",
  "src/middleware/bearer-auth/index.test.ts",
  "src/middleware/basic-auth/index.test.ts",
  "src/middleware/powered-by/index.test.ts",
  "src/middleware/request-id/index.test.ts",
  "src/middleware/secure-headers/index.test.ts",
  "src/middleware/logger/index.test.ts",
  "src/middleware/timing/index.test.ts",
  "src/middleware/pretty-json/index.test.ts",
  "src/middleware/body-limit/index.test.ts",
  "src/middleware/combine/index.test.ts",
  "src/middleware/csrf/index.test.ts",
  "src/middleware/etag/index.test.ts",
  "src/middleware/ip-restriction/index.test.ts",
  "src/middleware/language/index.test.ts",
  "src/middleware/method-override/index.test.ts",
  "src/middleware/timeout/index.test.ts",
  "src/middleware/trailing-slash/index.test.ts",
];

type HonoOracleEngine = "ts" | "rust" | "ts-postbundle";

interface VitestReport {
  testResults: Array<{
    name: string;
    assertionResults: Array<{
      fullName: string;
      status: string;
      failureMessages?: string[];
    }>;
  }>;
}

function parseReport(report: VitestReport, stripPrefix: string) {
  const results = new Map<string, { status: string; msg: string }>();
  let passed = 0;
  let total = 0;
  for (const file of report.testResults) {
    const shortFile = file.name
      .replace(`${stripPrefix}/`, "")
      .replace(/\.alloyc\.test\.mjs$/, ".test.ts");
    for (const a of file.assertionResults) {
      if (a.status === "pending" || a.status === "skipped" || a.status === "todo") continue;
      total++;
      if (a.status === "passed") passed++;
      results.set(`${shortFile}::${a.fullName}`, {
        status: a.status,
        msg: a.failureMessages?.[0] ?? "",
      });
    }
  }
  return { passed, total, results };
}

function runPerFileSuite(suites: string[], fused: boolean) {
  const dir = mkdtempSync(join(tmpdir(), `ak-hono-up-${fused ? "fused" : "base"}-`));
  const outPath = join(dir, "report.json");
  const diagPath = join(dir, "diag.jsonl");
  const cfgPath = join(REPO_ROOT, `.cache/vitest-hono-${fused ? "fused" : "base"}.mjs`);

  const cfgLines = [
    `import { appendFileSync } from "node:fs";`,
    `import { defineConfig } from "vitest/config";`,
    `import { transformHonoSource } from ${JSON.stringify(HONO_COMPILER)};`,
    `const diagPath = ${JSON.stringify(diagPath)};`,
    `export default defineConfig({`,
    `  cacheDir: ${JSON.stringify(join(dir, "vite-cache"))},`,
    `  resolve: { alias: { "@alloykit/hono/runtime": ${JSON.stringify(HONO_RUNTIME)} } },`,
    fused
      ? `  plugins: [{
    name: "alloykit-hono-oracle",
    enforce: "pre",
    transform(code, id) {
      const cleanId = id.split("?")[0];
      if (!cleanId.endsWith(".test.ts")) return null;
      const res = transformHonoSource(code, cleanId, {
        isHonoModule: (spec) => spec === "./hono" || spec.endsWith("/hono"),
        onUnsupported: "fallback",
        onDiagnostic: (d) => appendFileSync(diagPath, JSON.stringify(d) + String.fromCharCode(10)),
      });
      if (!res) return null;
      return { code: res.code, map: null };
    },
  }],`
      : `  plugins: [],`,
    `  test: {`,
    `    globals: true,`,
    `    root: ${JSON.stringify(HONO_ROOT)},`,
    `    reporters: ["json"],`,
    `    outputFile: ${JSON.stringify(outPath)},`,
    `  },`,
    `});`,
  ];
  writeFileSync(cfgPath, cfgLines.join("\n"));

  const proc = Bun.spawnSync(["bunx", "vitest", "run", "--config", cfgPath, ...suites], {
    cwd: REPO_ROOT,
    stdout: "pipe",
    stderr: "pipe",
  });

  let report: VitestReport = { testResults: [] };
  try {
    report = JSON.parse(readFileSync(outPath, "utf8")) as VitestReport;
  } catch {
    console.error("Vitest failed:", new TextDecoder().decode(proc.stderr).slice(0, 1200));
  }

  let compiledApps = 0;
  try {
    const lines = readFileSync(diagPath, "utf8").trim().split("\n").filter(Boolean);
    compiledApps = lines.length;
  } catch {
    // no diag file on baseline
  }

  rmSync(dir, { recursive: true, force: true });
  return { ...parseReport(report, HONO_ROOT), compiledApps };
}

async function runPostBundleSuite(suites: string[], engine: "rust" | "ts-postbundle") {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), `ak-hono-up-${engine}-`)));
  const outPath = join(dir, "report.json");
  const cfgPath = join(REPO_ROOT, `.cache/vitest-hono-${engine}.mjs`);
  const compiledFiles: string[] = [];
  let compiledApps = 0;

  try {
    for (const suite of suites) {
      const srcEntry = join(HONO_ROOT, suite);
      const bundledPath = join(dir, "bundled", suite.replace(/\.ts$/, ".mjs"));
      const relCompiled = suite.replace(/\.test\.ts$/, ".alloyc.test.mjs");
      const compiledPath = join(dir, relCompiled);
      mkdirSync(dirname(bundledPath), { recursive: true });
      mkdirSync(dirname(compiledPath), { recursive: true });

      await esbuild.build({
        entryPoints: [srcEntry],
        bundle: true,
        format: "esm",
        platform: "node",
        target: "es2022",
        sourcemap: true,
        outfile: bundledPath,
        external: ["vitest", "@vitest/*", "node:*"],
        nodePaths: [join(HONO_ROOT, "node_modules"), join(REPO_ROOT, "node_modules")],
      });

      const bundledCode = readFileSync(bundledPath, "utf8");
      const bundledMap = readFileSync(`${bundledPath}.map`, "utf8");

      if (engine === "rust") {
        const res = await compileBundleAuto(bundledCode, {
          filePath: bundledPath,
          sourceMap: bundledMap,
          target: "cloudflare-workerd-v8",
          minify: false,
          engine: "rust",
        });
        compiledApps += res.nativeStats?.adapter_sites ?? 0;
        writeFileSync(compiledPath, res.code, "utf8");
      } else {
        const res = await compileBundle(bundledCode, {
          filePath: bundledPath,
          sourceMap: bundledMap,
          target: "cloudflare-workerd-v8",
          minify: false,
        });
        compiledApps += res.stats.honoAppsCompiled;
        writeFileSync(compiledPath, res.code, "utf8");
      }

      compiledFiles.push(relCompiled);
    }

    const cfgLines = [
      `import { defineConfig } from "vitest/config";`,
      `export default defineConfig({`,
      `  cacheDir: ${JSON.stringify(join(dir, "vite-cache"))},`,
      `  test: {`,
      `    globals: true,`,
      `    root: ${JSON.stringify(dir)},`,
      `    include: ["**/*.alloyc.test.mjs"],`,
      `    reporters: ["json"],`,
      `    outputFile: ${JSON.stringify(outPath)},`,
      `  },`,
      `});`,
    ];
    writeFileSync(cfgPath, cfgLines.join("\n"));

    const proc = Bun.spawnSync(["bunx", "vitest", "run", "--config", cfgPath, ...compiledFiles], {
      cwd: REPO_ROOT,
      stdout: "pipe",
      stderr: "pipe",
    });

    let report: VitestReport = { testResults: [] };
    try {
      report = JSON.parse(readFileSync(outPath, "utf8")) as VitestReport;
    } catch {
      console.error("Vitest failed:", new TextDecoder().decode(proc.stderr).slice(0, 1200));
    }

    return { ...parseReport(report, dir), compiledApps };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

// Parse CLI flags
let engine: HonoOracleEngine = "ts";
const positional: string[] = [];
for (const arg of process.argv.slice(2)) {
  if (arg.startsWith("--engine=")) {
    const val = arg.slice("--engine=".length).trim().toLowerCase();
    if (val === "rust" || val === "ts" || val === "ts-postbundle") {
      engine = val;
    } else {
      console.error(`Unknown --engine=${val}. Expected ts | rust | ts-postbundle.`);
      process.exit(2);
    }
  } else {
    positional.push(arg);
  }
}

const suites = positional.length > 0 ? positional : DEFAULT_SUITES;
console.log(
  `Running ${suites.length} upstream Hono@5.0.0 test file(s): baseline vs engine=${engine}...`,
);

const base = runPerFileSuite(suites, false);
const fused =
  engine === "ts"
    ? runPerFileSuite(suites, true)
    : await runPostBundleSuite(suites, engine);

const regressions: Array<{ key: string; msg: string }> = [];
for (const [k, bv] of base.results) {
  if (bv.status === "passed") {
    const fv = fused.results.get(k);
    if (!fv || fv.status !== "passed") {
      regressions.push({ key: k, msg: fv?.msg ?? "missing" });
    }
  }
}

console.log(`\nEngine   : ${engine}`);
console.log(`Baseline : ${base.passed}/${base.total} passed`);
console.log(`Compiled : ${fused.passed}/${fused.total} passed`);
console.log(`Regress  : ${regressions.length}`);
console.log(`Apps AOT : ${fused.compiledApps} compiled site(s)`);

if (regressions.length > 0) {
  console.log(`\n=== REGRESSIONS (first 25) ===`);
  for (const r of regressions.slice(0, 25)) {
    console.log(`- ${r.key}\n  ${r.msg.split("\n").slice(0, 3).join("\n  ")}`);
  }
  process.exit(1);
}
