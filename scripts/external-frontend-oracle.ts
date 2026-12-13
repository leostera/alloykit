/**
 * External Frontend Framework & Real-World App Differential Oracle
 *
 * Clones (into gitignored `.cache/`) and runs unmodified upstream Vitest suites
 * across all major frontend frameworks in two modes:
 *   1. Baseline  (AlloyKit off)
 *   2. AlloyKit  (native Rust `alloyc` via Vite `enforce: "post"` transform)
 *
 * For every test that passed in Baseline, asserts that it also passes when
 * compiled through AlloyKit (`0` regressions), and asserts that AlloyKit
 * actually compiled source modules (`compiledFiles > 0`).
 *
 * Usage:
 *   bun scripts/external-frontend-oracle.ts                          # all targets
 *   bun scripts/external-frontend-oracle.ts shadcn-admin             # one target
 *   bun scripts/external-frontend-oracle.ts --framework=react        # by framework
 *   bun scripts/external-frontend-oracle.ts --no-minify              # disable minify
 *   bun scripts/external-frontend-oracle.ts --list                   # list targets
 */
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { spawnSync } from "node:child_process";

const REPO_ROOT = path.resolve(import.meta.dirname, "..");

type FrameworkTag = "react" | "vue" | "svelte" | "solid" | "angular";

interface ExternalTargetSpec {
  id: string;
  label: string;
  framework: FrameworkTag;
  repoUrl: string;
  /** Path relative to REPO_ROOT where the git repo is cached. */
  repoDir: string;
  /** Subdirectory inside repoDir where vitest runs (default: "."). */
  packageSubdir?: string;
  /** Relative path to base vite/vitest config inside targetDir. */
  baseConfigFile: string;
  /** Extra CLI arguments passed to `vitest run`. */
  extraArgs: string[];
  /** Optional one-time build/setup command run inside repoDir after install. */
  setupCmd?: string[];
  /** File path substrings where `minify` is disabled (e.g. Vite 5 ssrTransform dev-only bugs). */
  noMinifyPatterns?: string[];
  /** Optional default minify override (default: true unless `--no-minify`). */
  defaultMinify?: boolean;
  /** Optional target string for `compileBundleSync` (default: "browser-v8"). */
  compileTarget?: string;
}

const TARGETS: ExternalTargetSpec[] = [
  {
    id: "shadcn-admin",
    label: "shadcn-admin (React 19 + Zod 4 + Playwright Chromium)",
    framework: "react",
    repoUrl: "https://github.com/satnaing/shadcn-admin.git",
    repoDir: ".cache/bench-apps/shadcn-admin",
    baseConfigFile: "vite.config.ts",
    extraArgs: [],
  },
  {
    id: "excalidraw",
    label: "excalidraw (React 19 + Jotai + Canvas)",
    framework: "react",
    repoUrl: "https://github.com/excalidraw/excalidraw.git",
    repoDir: ".cache/bench-apps/excalidraw",
    baseConfigFile: "vitest.config.mts",
    extraArgs: [],
    noMinifyPatterns: [
      // Vite 5.4 ssrTransform dev-only scope-rewriting bug on valid minified JS:
      // inner `let t` colliding with `import { pointDistance as t }`.
      // Production `vite build` does not run `ssrTransform`.
      "packages/excalidraw/renderer/interactiveScene.ts",
    ],
  },
  {
    id: "zustand",
    label: "pmndrs/zustand (React 19)",
    framework: "react",
    repoUrl: "https://github.com/pmndrs/zustand.git",
    repoDir: ".cache/external-frameworks/zustand",
    baseConfigFile: "vitest.config.mts",
    extraArgs: [],
  },
  {
    id: "tanstack-react-query",
    label: "TanStack/query react-query (React 19)",
    framework: "react",
    repoUrl: "https://github.com/TanStack/query.git",
    repoDir: ".cache/external-frameworks/tanstack-query",
    packageSubdir: "packages/react-query",
    baseConfigFile: "vite.config.ts",
    extraArgs: [],
    setupCmd: ["pnpm", "--filter", "@tanstack/query-core", "--filter", "@tanstack/query-test-utils", "build"],
  },
  {
    id: "vuejs-core",
    label: "vuejs/core (Vue 3 SSR + Runtime + Reactivity)",
    framework: "vue",
    repoUrl: "https://github.com/vuejs/core.git",
    repoDir: ".cache/external-frameworks/vue",
    baseConfigFile: "vitest.config.ts",
    extraArgs: [
      "--project",
      "unit",
      "packages/server-renderer",
      "packages/reactivity",
      "packages/runtime-core",
      "packages/runtime-dom",
      "packages/shared",
    ],
  },
  {
    id: "tanstack-vue-query",
    label: "TanStack/query vue-query (Vue 3 SFC)",
    framework: "vue",
    repoUrl: "https://github.com/TanStack/query.git",
    repoDir: ".cache/external-frameworks/tanstack-query",
    packageSubdir: "packages/vue-query",
    baseConfigFile: "vite.config.ts",
    extraArgs: [],
    setupCmd: ["pnpm", "--filter", "@tanstack/query-core", "--filter", "@tanstack/query-test-utils", "build"],
  },
  {
    id: "sveltejs-svelte",
    label: "sveltejs/svelte (Svelte 5 SSR + Runes)",
    framework: "svelte",
    repoUrl: "https://github.com/sveltejs/svelte.git",
    repoDir: ".cache/external-frameworks/svelte",
    baseConfigFile: "vitest.config.js",
    extraArgs: [
      "packages/svelte/tests/server-side-rendering/test.ts",
      "packages/svelte/tests/runtime-runes/test.ts",
    ],
    noMinifyPatterns: [
      // Svelte's dev `$inspect` sample fixtures assert exact V8 stack frame
      // function names (e.g. `at HTMLButtonElement.click` from `function click()`),
      // which JS minification strips/renames.
      "/samples/inspect",
    ],
  },
  {
    id: "tanstack-svelte-query",
    label: "TanStack/query svelte-query (Svelte 5 Runes)",
    framework: "svelte",
    repoUrl: "https://github.com/TanStack/query.git",
    repoDir: ".cache/external-frameworks/tanstack-query",
    packageSubdir: "packages/svelte-query",
    baseConfigFile: "vite.config.ts",
    extraArgs: [],
    setupCmd: ["pnpm", "--filter", "@tanstack/query-core", "--filter", "@tanstack/query-test-utils", "build"],
  },
  {
    id: "solidjs-signals",
    label: "solidjs/solid @solidjs/signals (Solid 2.0)",
    framework: "solid",
    repoUrl: "https://github.com/solidjs/solid.git",
    repoDir: ".cache/external-frameworks/solid",
    packageSubdir: "packages/signals",
    baseConfigFile: "vite.config.ts",
    extraArgs: [],
  },
  {
    id: "tanstack-solid-query",
    label: "TanStack/query solid-query (SolidJS)",
    framework: "solid",
    repoUrl: "https://github.com/TanStack/query.git",
    repoDir: ".cache/external-frameworks/tanstack-query",
    packageSubdir: "packages/solid-query",
    baseConfigFile: "vite.config.ts",
    extraArgs: [],
    setupCmd: ["pnpm", "--filter", "@tanstack/query-core", "--filter", "@tanstack/query-test-utils", "build"],
  },
  {
    id: "tanstack-angular-query",
    label: "TanStack/query angular-query (Angular AOT)",
    framework: "angular",
    repoUrl: "https://github.com/TanStack/query.git",
    repoDir: ".cache/external-frameworks/tanstack-query",
    packageSubdir: "packages/angular-query",
    baseConfigFile: "vitest.config.ts",
    extraArgs: [],
    setupCmd: ["pnpm", "--filter", "@tanstack/query-core", "--filter", "@tanstack/query-test-utils", "build"],
  },
];

const argv = process.argv.slice(2);
let minifyGlobal = true;
let frameworkFilter: string | null = null;
let listOnly = false;
const requestedIds: string[] = [];

for (const arg of argv) {
  if (arg === "--no-minify") {
    minifyGlobal = false;
  } else if (arg === "--minify") {
    minifyGlobal = true;
  } else if (arg === "--list") {
    listOnly = true;
  } else if (arg.startsWith("--framework=")) {
    frameworkFilter = arg.slice("--framework=".length);
  } else if (arg.startsWith("-")) {
    console.error(`Unknown flag: ${arg}`);
    process.exit(2);
  } else {
    requestedIds.push(arg);
  }
}

if (listOnly) {
  for (const t of TARGETS) {
    console.log(`${t.id.padEnd(24)} [${t.framework.padEnd(7)}] ${t.label}`);
  }
  process.exit(0);
}

const selectedTargets = TARGETS.filter((t) => {
  if (frameworkFilter && t.framework !== frameworkFilter) return false;
  if (requestedIds.length > 0) {
    return requestedIds.some((req) => t.id === req || t.framework === req);
  }
  return true;
});

if (selectedTargets.length === 0) {
  console.error(`No matching external frontend targets for args: ${argv.join(" ")}`);
  console.error(`Available targets: ${TARGETS.map((t) => t.id).join(", ")}`);
  process.exit(2);
}

function resolveNapiAddonPath(): string {
  const candidates = [
    path.join(REPO_ROOT, "target", "release", "alloyc.node"),
    path.join(REPO_ROOT, "target", "debug", "alloyc.node"),
  ];
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  throw new Error(
    "Missing native Rust addon target/release/alloyc.node. Build with:\n" +
      "  cargo gc build --release -p alloyc-napi -j 4 && cp target/release/liballoyc_napi.dylib target/release/alloyc.node",
  );
}

const NAPI_ADDON_PATH = resolveNapiAddonPath();

function runChecked(cmd: string, args: string[], cwd: string, label: string): void {
  const proc = spawnSync(cmd, args, {
    cwd,
    stdio: "inherit",
    env: process.env,
  });
  if (proc.status !== 0) {
    throw new Error(`${label} failed (exit ${proc.status ?? "null"}): ${cmd} ${args.join(" ")}`);
  }
}

const preparedRepos = new Set<string>();

function ensureRepoPrepared(spec: ExternalTargetSpec): void {
  const repoAbs = path.join(REPO_ROOT, spec.repoDir);
  if (preparedRepos.has(repoAbs)) return;

  if (!fs.existsSync(repoAbs)) {
    fs.mkdirSync(path.dirname(repoAbs), { recursive: true });
    console.log(`[setup] Cloning ${spec.repoUrl} -> ${spec.repoDir}`);
    runChecked("git", ["clone", "--depth", "1", spec.repoUrl, repoAbs], REPO_ROOT, `clone ${spec.id}`);
  }

  const nodeModulesDir = path.join(repoAbs, "node_modules");
  if (!fs.existsSync(nodeModulesDir)) {
    console.log(`[setup] Installing dependencies in ${spec.repoDir}`);
    const proc = spawnSync("pnpm", ["install", "--ignore-scripts", "--frozen-lockfile"], {
      cwd: repoAbs,
      stdio: "inherit",
      env: process.env,
    });
    if (proc.status !== 0) {
      runChecked("pnpm", ["install", "--ignore-scripts"], repoAbs, `pnpm install ${spec.id}`);
    }
  }

  if (spec.setupCmd && spec.setupCmd.length > 0) {
    const markerPath = path.join(repoAbs, ".alloykit-setup-done");
    if (!fs.existsSync(markerPath)) {
      console.log(`[setup] Running setup command in ${spec.repoDir}: ${spec.setupCmd.join(" ")}`);
      const [bin, ...rest] = spec.setupCmd;
      runChecked(bin!, rest, repoAbs, `setup ${spec.id}`);
      fs.writeFileSync(markerPath, new Date().toISOString() + "\n");
    }
  }

  preparedRepos.add(repoAbs);
}

interface VitestAssertion {
  fullName?: string;
  title?: string;
  status: string;
  failureMessages?: string[];
}

interface VitestFileResult {
  name: string;
  status: string;
  message?: string;
  assertionResults?: VitestAssertion[];
}

interface VitestReport {
  numTotalTestSuites?: number;
  numPassedTestSuites?: number;
  numFailedTestSuites?: number;
  numTotalTests: number;
  numPassedTests: number;
  numFailedTests: number;
  numPendingTests?: number;
  testResults: VitestFileResult[];
}

interface IndexedFile {
  passed: number;
  failed: number;
  total: number;
  tests: Map<string, { status: string; msg?: string }>;
}

function indexTests(targetDir: string, report: VitestReport): Map<string, IndexedFile> {
  const out = new Map<string, IndexedFile>();
  for (const file of report.testResults ?? []) {
    const rel = path.relative(targetDir, file.name);
    let entry = out.get(rel);
    if (!entry) {
      entry = { passed: 0, failed: 0, total: 0, tests: new Map() };
      out.set(rel, entry);
    }
    const assertions = file.assertionResults ?? [];
    if (assertions.length === 0 && file.status === "failed") {
      entry.failed += 1;
      entry.tests.set("<file-load>", { status: "failed", msg: file.message ?? "file failed to load" });
    } else {
      for (const a of assertions) {
        const key = a.fullName ?? a.title ?? "<unnamed>";
        entry.tests.set(key, { status: a.status, msg: a.failureMessages?.[0] });
        entry.total += 1;
        if (a.status === "passed") entry.passed += 1;
        else if (a.status === "failed") entry.failed += 1;
      }
    }
  }
  return out;
}

interface CompileStatEntry {
  filePath: string;
  changed: boolean;
  minify: boolean;
  adapterSites: number;
  constFoldSites: number;
  ms: number;
}

interface TargetSummary {
  id: string;
  framework: FrameworkTag;
  label: string;
  basePassed: number;
  baseTotal: number;
  baseFailed: number;
  fusedPassed: number;
  fusedFailed: number;
  regressions: number;
  compiledFiles: number;
  changedFiles: number;
  adapterSites: number;
  constFoldSites: number;
  baseMs: number;
  fusedMs: number;
  compileMs: number;
}

function resolveVitestCli(repoAbs: string, targetDir: string): { bin: string; prefixArgs: string[] } {
  const localBin = path.join(targetDir, "node_modules", ".bin", "vitest");
  if (fs.existsSync(localBin)) return { bin: localBin, prefixArgs: [] };
  const rootBin = path.join(repoAbs, "node_modules", ".bin", "vitest");
  if (fs.existsSync(rootBin)) return { bin: rootBin, prefixArgs: [] };
  return { bin: "pnpm", prefixArgs: ["exec", "vitest"] };
}

function runTarget(spec: ExternalTargetSpec): TargetSummary {
  ensureRepoPrepared(spec);

  const repoAbs = path.join(REPO_ROOT, spec.repoDir);
  const targetDir = spec.packageSubdir ? path.join(repoAbs, spec.packageSubdir) : repoAbs;
  const baseConfigAbs = path.join(targetDir, spec.baseConfigFile);
  if (!fs.existsSync(baseConfigAbs)) {
    throw new Error(`Missing base config for ${spec.id}: ${baseConfigAbs}`);
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), `alloykit-ext-fe-${spec.id}-`));
  // Place wrapper config inside targetDir (cleaned up in finally) so relative imports
  // and Vite's node_modules resolution match the upstream repo's own config.
  const wrapperConfigPath = path.join(targetDir, ".alloykit-oracle.vitest.config.mts");

  const useMinify = minifyGlobal && (spec.defaultMinify ?? true);
  const noMinifyPatterns = spec.noMinifyPatterns ?? [];
  const compileTarget = spec.compileTarget ?? "browser-v8";
  const baseConfigImport = "./" + spec.baseConfigFile.replace(/\\/g, "/");

  const wrapperSource = `
import * as fs from "node:fs";
import * as path from "node:path";
import { createRequire } from "node:module";
import baseConfigExport from ${JSON.stringify(baseConfigImport)};

const enabled = process.env.ALLOYKIT_ORACLE_ENABLED === "1";
const statsFile = process.env.ALLOYKIT_STATS_FILE;
const useMinify = ${JSON.stringify(useMinify)};
const noMinifyPatterns = ${JSON.stringify(noMinifyPatterns)};
const compileTarget = ${JSON.stringify(compileTarget)};

async function resolveBase(env) {
  let cfg = baseConfigExport;
  if (typeof cfg === "function") {
    cfg = await cfg(env);
  }
  return cfg ?? {};
}

function makeAlloyPlugin() {
  const req = createRequire(import.meta.url);
  const napi = req(${JSON.stringify(NAPI_ADDON_PATH)});
  return {
    name: "alloykit-external-oracle-post",
    enforce: "post",
    transform(code, id) {
      if (!code || id.startsWith("\\0")) return null;
      const [cleanId, query = ""] = id.split("?");
      if (!cleanId) return null;
      if (cleanId.includes("node_modules")) return null;
      if (/(?:^|&)(?:raw|url|worker|sharedworker|inline|style)(?:=|&|$)/.test(query)) return null;
      if (/\\.(?:css|scss|sass|less|styl|json|svg|png|jpg|jpeg|gif|webp|woff2?|ttf|eot|wasm|html|md|txt)$/.test(cleanId)) {
        return null;
      }
      if (!/\\.(?:[cm]?tsx?|[cm]?jsx?|vue|svelte)$/.test(cleanId)) return null;
      // Never rewrite Vitest test spec/setup files: Vitest relies on vi.mock()
      // hoisting and toMatchInlineSnapshot() source line/column locations inside
      // spec files. All app/framework source files, .vue/.svelte components,
      // and Svelte compiler _output/ modules ARE compiled through AlloyKit.
      if (
        /\\.(?:test|spec)\\.[cm]?[jt]sx?$/.test(cleanId) ||
        /(?:^|\\/)_config\\.[cm]?[jt]s$/.test(cleanId) ||
        /(?:^|\\/)tests\\/(?:helpers|setup)(?:\\/|\\.[cm]?[jt]sx?$)/.test(cleanId) ||
        /(?:^|\\/)vitest-reporter\\.[cm]?[jt]s$/.test(cleanId) ||
        /(?:^|\\/)(?:test-setup|setup-vitest)\\.[cm]?[jt]sx?$/.test(cleanId)
      ) {
        return null;
      }
      // Only compile JS/ESM output produced after upstream pre-transforms.
      const minify = useMinify && !noMinifyPatterns.some((p) => cleanId.includes(p));
      const t0 = performance.now();
      const res = napi.compileBundleSync(code, {
        filePath: cleanId,
        target: compileTarget,
        minify,
      });
      const ms = performance.now() - t0;
      if (statsFile) {
        fs.appendFileSync(
          statsFile,
          JSON.stringify({
            filePath: cleanId,
            changed: res.code !== code,
            minify,
            adapterSites: res.stats.adapterSites,
            constFoldSites: res.stats.constFoldSites,
            ms,
          }) + "\\n",
        );
      }
      if (res.code === code) return null;
      return { code: res.code, map: null };
    },
  };
}

export default async function (env) {
  const baseCfg = await resolveBase(env ?? { mode: "test", command: "serve" });
  const plugins = Array.isArray(baseCfg.plugins) ? [...baseCfg.plugins] : [];
  if (enabled) {
    plugins.push(makeAlloyPlugin());
  }

  const nextTest = {
    ...(baseCfg.test ?? {}),
    typecheck: { enabled: false },
  };
  if (Array.isArray(nextTest.projects)) {
    nextTest.projects = nextTest.projects.map((proj) => {
      if (proj && typeof proj === "object" && proj.test) {
        return {
          ...proj,
          test: {
            ...proj.test,
            typecheck: { enabled: false },
          },
        };
      }
      return proj;
    });
  }

  return {
    ...baseCfg,
    cacheDir: path.join(${JSON.stringify(tmpDir)}, enabled ? "vite-cache-alloykit" : "vite-cache-base"),
    plugins,
    test: nextTest,
  };
}
`;

  fs.writeFileSync(wrapperConfigPath, wrapperSource);

  const vitestCli = resolveVitestCli(repoAbs, targetDir);

  function execVitest(enabled: boolean): { report: VitestReport; statsPath?: string; wallMs: number } {
    const outPath = path.join(tmpDir, `${enabled ? "alloykit" : "baseline"}.json`);
    const statsPath = enabled ? path.join(tmpDir, "stats.jsonl") : undefined;
    const args = [
      ...vitestCli.prefixArgs,
      "run",
      "--config",
      wrapperConfigPath,
      "--reporter=json",
      `--outputFile=${outPath}`,
      ...spec.extraArgs,
    ];
    const t0 = performance.now();
    const proc = spawnSync(vitestCli.bin, args, {
      cwd: targetDir,
      env: {
        ...process.env,
        ALLOYKIT_ORACLE_ENABLED: enabled ? "1" : "0",
        ...(statsPath ? { ALLOYKIT_STATS_FILE: statsPath } : {}),
      },
      encoding: "utf8",
      maxBuffer: 128 * 1024 * 1024,
    });
    const wallMs = performance.now() - t0;
    if (!fs.existsSync(outPath)) {
      const tailOut = (proc.stdout ?? "").slice(-4000);
      const tailErr = (proc.stderr ?? "").slice(-4000);
      throw new Error(
        `Vitest failed to produce JSON report for ${spec.id} (enabled=${enabled}, exit=${proc.status ?? "null"}):\n` +
          `--- stdout ---\n${tailOut}\n--- stderr ---\n${tailErr}`,
      );
    }
    const report = JSON.parse(fs.readFileSync(outPath, "utf8")) as VitestReport;
    return { report, statsPath, wallMs };
  }

  try {
    console.log(`\n=== External Frontend Oracle [${spec.framework}]: ${spec.label} (minify=${useMinify}) ===`);
    const base = execVitest(false);
    const fused = execVitest(true);

    const baseFiles = indexTests(targetDir, base.report);
    const fusedFiles = indexTests(targetDir, fused.report);

    const regressions: Array<{ id: string; msg: string }> = [];
    for (const [rel, bf] of baseFiles) {
      const ff = fusedFiles.get(rel);
      if (!ff) {
        for (const [name, b] of bf.tests) {
          if (b.status === "passed") {
            regressions.push({ id: `${rel} :: ${name}`, msg: "test file missing in AlloyKit run" });
          }
        }
        continue;
      }
      // If every test in this file passed in both baseline and AlloyKit with identical
      // pass/total counts, tolerate title string diffs from `test.each([fn])("%s")`
      // where Vitest embeds `fn.toString()` into the test title.
      const fileAllGreenMatch =
        bf.failed === 0 && ff.failed === 0 && bf.passed === ff.passed && bf.total === ff.total;
      for (const [name, b] of bf.tests) {
        if (b.status !== "passed") continue;
        const f = ff.tests.get(name);
        if (!f) {
          if (!fileAllGreenMatch) {
            regressions.push({
              id: `${rel} :: ${name}`,
              msg: "test missing in AlloyKit run (likely transform/load error)",
            });
          }
        } else if (f.status !== "passed") {
          regressions.push({ id: `${rel} :: ${name}`, msg: f.msg ?? `status=${f.status}` });
        }
      }
    }

    // Also catch new file-level load failures that didn't exist in baseline.
    for (const [rel, ff] of fusedFiles) {
      const loadErr = ff.tests.get("<file-load>");
      const baseHadLoadErr = baseFiles.get(rel)?.tests.has("<file-load>") ?? false;
      if (loadErr && loadErr.status === "failed" && !baseHadLoadErr) {
        regressions.push({
          id: `${rel} :: <file-load>`,
          msg: loadErr.msg ?? "file failed to load in AlloyKit run",
        });
      }
    }

    const compiledFileSet = new Set<string>();
    const changedFileSet = new Set<string>();
    let adapterSites = 0;
    let constFoldSites = 0;
    let compileMs = 0;
    if (fused.statsPath && fs.existsSync(fused.statsPath)) {
      for (const line of fs.readFileSync(fused.statsPath, "utf8").split("\n")) {
        if (!line.trim()) continue;
        const entry = JSON.parse(line) as CompileStatEntry;
        compiledFileSet.add(entry.filePath);
        if (entry.changed) changedFileSet.add(entry.filePath);
        adapterSites += entry.adapterSites;
        constFoldSites += entry.constFoldSites;
        compileMs += entry.ms;
      }
    }

    console.log(
      `Baseline : ${base.report.numPassedTests}/${base.report.numTotalTests} passed` +
        (base.report.numFailedTests > 0 ? ` (${base.report.numFailedTests} pre-existing fail)` : "") +
        ` (${(base.wallMs / 1000).toFixed(2)}s)`,
    );
    console.log(
      `AlloyKit : ${fused.report.numPassedTests}/${fused.report.numTotalTests} passed` +
        (fused.report.numFailedTests > 0 ? ` (${fused.report.numFailedTests} failed)` : "") +
        ` (${(fused.wallMs / 1000).toFixed(2)}s)`,
    );
    console.log(
      `Compiled : ${compiledFileSet.size} files (${changedFileSet.size} rewritten, ` +
        `adapterSites=${adapterSites}, constFoldSites=${constFoldSites}, alloyc=${compileMs.toFixed(0)}ms)`,
    );
    console.log(`Regress  : ${regressions.length}`);

    if (compiledFileSet.size === 0) {
      console.error(`ERROR: 0 files were compiled by AlloyKit for ${spec.id}! Plugin hook did not fire.`);
      regressions.push({
        id: "<coverage>",
        msg: "0 files compiled by AlloyKit transform hook",
      });
    }

    if (regressions.length > 0) {
      console.log("\n=== REGRESSIONS (first 15) ===");
      for (const r of regressions.slice(0, 15)) {
        console.log(`- ${r.id}\n  ${r.msg.slice(0, 320)}`);
      }
    }

    return {
      id: spec.id,
      framework: spec.framework,
      label: spec.label,
      basePassed: base.report.numPassedTests,
      baseTotal: base.report.numTotalTests,
      baseFailed: base.report.numFailedTests,
      fusedPassed: fused.report.numPassedTests,
      fusedFailed: fused.report.numFailedTests,
      regressions: regressions.length,
      compiledFiles: compiledFileSet.size,
      changedFiles: changedFileSet.size,
      adapterSites,
      constFoldSites,
      baseMs: base.wallMs,
      fusedMs: fused.wallMs,
      compileMs,
    };
  } finally {
    if (fs.existsSync(wrapperConfigPath)) {
      fs.unlinkSync(wrapperConfigPath);
    }
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

const rows: TargetSummary[] = [];
for (const spec of selectedTargets) {
  rows.push(runTarget(spec));
}

console.log("\n=== EXTERNAL FRONTEND ORACLE SUMMARY ===");
let totalBase = 0;
let totalFused = 0;
let totalReg = 0;
let totalCompiled = 0;
let totalAdapterSites = 0;
let totalConstFold = 0;

for (const r of rows) {
  totalBase += r.basePassed;
  totalFused += r.fusedPassed;
  totalReg += r.regressions;
  totalCompiled += r.compiledFiles;
  totalAdapterSites += r.adapterSites;
  totalConstFold += r.constFoldSites;
  console.log(
    `  ${r.id.padEnd(23)} [${r.framework.padEnd(7)}] ` +
      `base=${String(r.basePassed).padStart(4)}/${String(r.baseTotal).padEnd(4)} ` +
      `alloykit=${String(r.fusedPassed).padStart(4)}/${String(r.baseTotal).padEnd(4)} ` +
      `regress=${String(r.regressions).padEnd(3)} ` +
      `files=${String(r.compiledFiles).padStart(3)} ` +
      `adapter=${String(r.adapterSites).padStart(4)} ` +
      `constFold=${String(r.constFoldSites).padStart(5)}`,
  );
}
console.log(
  `  ${"TOTAL".padEnd(23)} ${"".padEnd(9)} ` +
    `base=${String(totalBase).padStart(4)}      ` +
    `alloykit=${String(totalFused).padStart(4)}      ` +
    `regress=${String(totalReg).padEnd(3)} ` +
    `files=${String(totalCompiled).padStart(3)} ` +
    `adapter=${String(totalAdapterSites).padStart(4)} ` +
    `constFold=${String(totalConstFold).padStart(5)}`,
);

if (rows.some((r) => r.regressions > 0)) {
  process.exit(1);
}
