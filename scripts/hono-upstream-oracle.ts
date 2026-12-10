import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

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

function runSuite(suites: string[], fused: boolean) {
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

  const proc = Bun.spawnSync(
    ["bunx", "vitest", "run", "--config", cfgPath, ...suites],
    { cwd: REPO_ROOT, stdout: "pipe", stderr: "pipe" },
  );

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

  const results = new Map<string, { status: string; msg: string }>();
  let passed = 0;
  let total = 0;
  for (const file of report.testResults) {
    const shortFile = file.name.replace(`${HONO_ROOT}/`, "");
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
  return { passed, total, compiledApps, results };
}

const suites = process.argv.slice(2).length > 0 ? process.argv.slice(2) : DEFAULT_SUITES;
console.log(`Running ${suites.length} upstream Hono@5.0.0 test file(s): baseline vs @alloykit/hono...`);

const base = runSuite(suites, false);
const fused = runSuite(suites, true);

const regressions: Array<{ key: string; msg: string }> = [];
for (const [k, bv] of base.results) {
  if (bv.status === "passed") {
    const fv = fused.results.get(k);
    if (!fv || fv.status !== "passed") {
      regressions.push({ key: k, msg: fv?.msg ?? "missing" });
    }
  }
}

console.log(`\nBaseline : ${base.passed}/${base.total} passed`);
console.log(`Compiled : ${fused.passed}/${fused.total} passed`);
console.log(`Regress  : ${regressions.length}`);
console.log(`Apps AOT : ${fused.compiledApps} Hono app(s) compiled`);

if (regressions.length > 0) {
  console.log(`\n=== REGRESSIONS (first 25) ===`);
  for (const r of regressions.slice(0, 25)) {
    console.log(`- ${r.key}\n  ${r.msg.split("\n").slice(0, 3).join("\n  ")}`);
  }
  process.exit(1);
}
