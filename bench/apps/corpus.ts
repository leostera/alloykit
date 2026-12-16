import { execFileSync, spawnSync } from "node:child_process";
import {
  cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { brotliCompressSync, constants, gzipSync } from "node:zlib";
import { sha256 } from "./bundle";
import { sourceCache } from "./fixtures";

// The postbundle corpus holds one production JavaScript build per roster
// application, built from the roster's pinned commit. It answers two questions
// without a runtime driver: how many bytes does the compiler remove, and how
// long does it take to compile a real application. It never claims that the
// build runs. Runtime drivers (bench:http, bench:cli, bench:browser) do that.

export type Group = "server" | "worker" | "frontend" | "cli";
export type Split = "pilot" | "development" | "holdout";

export interface RosterRow {
  name: string;
  repo: string;
  commit: string;
  split: Split;
  status: string;
}

export interface EsbuildStep {
  /** Entry relative to the recipe directory. */
  readonly entry: string;
  /** node for CLIs and servers, browser for Workers (webworker conditions). */
  readonly platform: "node" | "browser" | "neutral";
  readonly format: "esm" | "cjs" | "iife";
  readonly conditions?: readonly string[];
  /** Kept as imports, for example native addons or runtime-provided modules. */
  readonly external?: readonly string[];
  readonly loader?: Readonly<Record<string, "text" | "file" | "empty" | "json" | "binary">>;
  readonly define?: Readonly<Record<string, string>>;
  readonly mainFields?: readonly string[];
  readonly jsx?: "automatic" | "transform";
  readonly jsxImportSource?: string;
  readonly tsconfig?: string;
}

export interface CorpusRecipe {
  /** Roster key. Must match exactly one row in applications.json. */
  readonly repo: string;
  /** Working directory inside the checkout. Defaults to the repository root. */
  readonly dir?: string;
  /** Install command run at the repository root. Inferred from the lockfile when absent. `null` skips installs. */
  readonly install?: readonly string[] | null;
  /** Upstream build commands run in `dir`, in order. */
  readonly build?: readonly (readonly string[])[];
  readonly env?: Readonly<Record<string, string>>;
  /** Bundle a production entry with esbuild into a single minified file. */
  readonly esbuild?: EsbuildStep;
  /** Or collect the JavaScript an upstream build already emitted, relative to `dir`. */
  readonly collect?: string;
  /** Why the build looks the way it does. Recorded in the manifest. */
  readonly note?: string;
}

export interface CorpusFile {
  readonly path: string;
  readonly sha256: string;
  readonly bytes: number;
  readonly gzipBytes: number;
  readonly brotliBytes: number;
}

export interface CorpusEntry {
  readonly repo: string;
  readonly name: string;
  readonly group: Group;
  readonly split: Split;
  readonly commit: string;
  readonly status: "bundled" | "failed";
  readonly builtAt: string;
  readonly recipeSha256: string;
  readonly dir?: string;
  readonly files?: readonly CorpusFile[];
  readonly bytes?: number;
  readonly gzipBytes?: number;
  readonly brotliBytes?: number;
  readonly buildMs?: number;
  readonly lock?: { readonly file: string; readonly sha256: string };
  readonly tools?: Readonly<Record<string, string>>;
  readonly stage?: "checkout" | "install" | "build" | "bundle" | "collect";
  readonly error?: string;
}

export interface CorpusIndex {
  schemaVersion: 1;
  description: string;
  entries: Record<string, CorpusEntry>;
}

const ROOT = resolve(import.meta.dir, "../..");
export const CORPUS_DIR = join(ROOT, ".cache/postbundle");
/** Holdout builds never share a directory with the tuning corpus. */
export const HOLDOUT_DIR = join(ROOT, ".cache/postbundle-holdout");

export function loadRoster(path = join(import.meta.dir, "applications.json")) {
  const catalog = JSON.parse(readFileSync(path, "utf8")) as { groups: Record<Group, RosterRow[]> };
  const rows = new Map<string, RosterRow & { group: Group }>();
  for (const [group, list] of Object.entries(catalog.groups) as [Group, RosterRow[]][]) {
    for (const row of list) rows.set(row.repo, { ...row, group });
  }
  return rows;
}

export function slug(repo: string) {
  return repo.toLowerCase().replace(/[^a-z0-9._-]+/g, "__");
}

const LOCKS = ["pnpm-lock.yaml", "yarn.lock", "package-lock.json", "bun.lock", "bun.lockb"] as const;

export function detectLock(dir: string) {
  return LOCKS.find(lock => existsSync(join(dir, lock))) ?? null;
}

export function inferInstall(lock: string | null): readonly string[] | null {
  switch (lock) {
    case "pnpm-lock.yaml": return ["corepack", "pnpm", "install", "--frozen-lockfile"];
    case "yarn.lock": return ["corepack", "yarn", "install", "--immutable"];
    case "package-lock.json": return ["npm", "ci", "--no-audit", "--no-fund"];
    case "bun.lock": case "bun.lockb": return [process.execPath, "install", "--frozen-lockfile"];
    default: return null;
  }
}

export function measureFiles(dir: string, paths: readonly string[]): CorpusFile[] {
  return [...paths].sort().map(path => {
    const bytes = readFileSync(join(dir, path));
    return {
      path, sha256: sha256(bytes), bytes: bytes.length,
      gzipBytes: gzipSync(bytes, { level: 9 }).length,
      brotliBytes: brotliCompressSync(bytes, { params: { [constants.BROTLI_PARAM_QUALITY]: 11 } }).length,
    };
  });
}

export function listJavaScript(dir: string): string[] {
  if (!existsSync(dir) || !statSync(dir).isDirectory()) throw new Error(`Missing build output ${dir}`);
  return readdirSync(dir, { recursive: true, encoding: "utf8" })
    .filter(path => /\.(?:m|c)?js$/.test(path) && statSync(join(dir, path)).isFile())
    .sort();
}

function run(cmd: readonly string[], cwd: string, env: Record<string, string | undefined>, timeout: number) {
  const proc = spawnSync(cmd[0]!, cmd.slice(1), {
    cwd, env, encoding: "utf8", timeout, maxBuffer: 64 * 1024 * 1024,
  });
  if (proc.status !== 0) {
    const reason = proc.error?.message ?? `exit ${proc.status ?? proc.signal}`;
    throw new Error(`${cmd.join(" ")}: ${reason}\n${(proc.stdout ?? "").slice(-1500)}\n${(proc.stderr ?? "").slice(-3000)}`);
  }
}

function checkout(repo: string, commit: string, dest: string) {
  const gitDir = sourceCache({ repo, commit });
  mkdirSync(dest, { recursive: true });
  const git = (...args: string[]) => execFileSync("git", ["--no-replace-objects", ...args], {
    cwd: dest, encoding: "utf8", maxBuffer: 64 * 1024 * 1024,
  }).trim();
  git("init", "--quiet");
  git("fetch", "--quiet", "--no-tags", "--depth=1", gitDir, commit);
  git("-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", commit);
  if (git("rev-parse", "HEAD") !== commit) throw new Error(`Wrong checkout for ${repo}`);
  if (existsSync(join(dest, ".gitmodules"))) {
    git("submodule", "update", "--init", "--depth=1", "--recursive");
  }
}

async function esbuildBundle(step: EsbuildStep, cwd: string, outfile: string) {
  const { build } = await import("esbuild");
  const result = await build({
    absWorkingDir: cwd,
    entryPoints: [step.entry],
    outfile,
    bundle: true,
    minify: true,
    sourcemap: "linked",
    legalComments: "none",
    logLevel: "silent",
    platform: step.platform,
    format: step.format,
    target: "es2022",
    conditions: step.conditions ? [...step.conditions] : step.platform === "browser" ? ["workerd", "worker", "browser"] : undefined,
    mainFields: step.mainFields ? [...step.mainFields] : undefined,
    external: step.external ? [...step.external] : undefined,
    // Native addons are not JavaScript. They stay out of the measured bytes.
    loader: { ".node": "empty", ...step.loader },
    define: { "process.env.NODE_ENV": '"production"', ...step.define },
    jsx: step.jsx,
    jsxImportSource: step.jsxImportSource,
    tsconfig: step.tsconfig,
    metafile: true,
  });
  if (result.errors.length) throw new Error(result.errors.map(e => e.text).join("\n"));
  return result.warnings.length;
}

function readIndex(dir: string): CorpusIndex {
  const path = join(dir, "corpus.json");
  if (existsSync(path)) return JSON.parse(readFileSync(path, "utf8")) as CorpusIndex;
  return {
    schemaVersion: 1,
    description: "Postbundle corpus. One production JS build per roster app at its pinned commit. Generated by bench/corpus.ts.",
    entries: {},
  };
}

function writeIndex(dir: string, index: CorpusIndex) {
  mkdirSync(dir, { recursive: true });
  const path = join(dir, "corpus.json");
  const sorted = Object.fromEntries(Object.entries(index.entries).sort(([a], [b]) => a.localeCompare(b)));
  writeFileSync(path + ".tmp", JSON.stringify({ ...index, entries: sorted }, null, 2) + "\n");
  renameSync(path + ".tmp", path);
}

export function readCorpus(dir = CORPUS_DIR): CorpusIndex {
  return readIndex(dir);
}

function toolVersions() {
  const version = (cmd: string, ...args: string[]) => {
    const proc = spawnSync(cmd, args, { encoding: "utf8" });
    return proc.status === 0 ? proc.stdout.trim() : "unavailable";
  };
  return { node: version("node", "--version"), bun: Bun.version, git: version("git", "--version") };
}

export async function buildCorpusEntry(
  recipe: CorpusRecipe,
  options: { outDir: string; keepWork?: boolean; timeoutMs?: number },
): Promise<CorpusEntry> {
  const roster = loadRoster();
  const row = roster.get(recipe.repo);
  if (!row) throw new Error(`${recipe.repo} is not in the roster`);
  const recipeSha256 = sha256(JSON.stringify(recipe));
  const timeout = options.timeoutMs ?? 30 * 60_000;
  const work = mkdtempSync(join(tmpdir(), "alloykit-corpus-"));
  const src = join(work, "source");
  const base = {
    repo: row.repo, name: row.name, group: row.group, split: row.split, commit: row.commit,
    builtAt: new Date().toISOString(), recipeSha256,
  };
  let stage: NonNullable<CorpusEntry["stage"]> = "checkout";
  const env = {
    ...process.env, CI: "1", HUSKY: "0", COREPACK_ENABLE_DOWNLOAD_PROMPT: "0",
    COREPACK_ENABLE_STRICT: "0", NEXT_TELEMETRY_DISABLED: "1", ...recipe.env,
  };
  try {
    checkout(row.repo, row.commit, src);
    const cwd = join(src, recipe.dir ?? ".");
    // Most repositories lock at the root. Some Worker repositories keep the
    // lockfile next to the Worker, so install there instead.
    const root = detectLock(src) || !detectLock(cwd) ? src : cwd;
    const lockFile = detectLock(root);
    const lock = lockFile ? { file: lockFile, sha256: sha256(readFileSync(join(root, lockFile))) } : undefined;
    const started = performance.now();
    stage = "install";
    const install = recipe.install === undefined ? inferInstall(lockFile) : recipe.install;
    if (install) run(install, root, env, timeout);
    if (lock && sha256(readFileSync(join(root, lock.file))) !== lock.sha256) throw new Error("Install changed the lockfile");
    stage = "build";
    for (const cmd of recipe.build ?? []) run(cmd, cwd, { ...env, NODE_ENV: "production" }, timeout);
    const slot = join(options.outDir, slug(row.repo), recipeSha256.slice(0, 16));
    rmSync(slot, { recursive: true, force: true });
    const filesDir = join(slot, "files");
    mkdirSync(filesDir, { recursive: true });
    let paths: string[];
    if (recipe.esbuild) {
      stage = "bundle";
      const ext = recipe.esbuild.format === "cjs" ? ".cjs" : recipe.esbuild.format === "esm" ? ".mjs" : ".js";
      await esbuildBundle(recipe.esbuild, cwd, join(filesDir, "bundle" + ext));
      paths = ["bundle" + ext];
    } else if (recipe.collect) {
      stage = "collect";
      const out = join(cwd, recipe.collect);
      paths = listJavaScript(out);
      if (!paths.length) throw new Error(`No JavaScript in ${recipe.collect}`);
      for (const path of paths) {
        mkdirSync(dirname(join(filesDir, path)), { recursive: true });
        cpSync(join(out, path), join(filesDir, path));
        if (existsSync(join(out, path + ".map"))) cpSync(join(out, path + ".map"), join(filesDir, path + ".map"));
      }
    } else {
      throw new Error("Recipe needs esbuild or collect");
    }
    const buildMs = Math.round(performance.now() - started);
    const files = measureFiles(filesDir, paths);
    const entry: CorpusEntry = {
      ...base, status: "bundled", dir: relative(options.outDir, slot), files,
      bytes: files.reduce((n, f) => n + f.bytes, 0),
      gzipBytes: files.reduce((n, f) => n + f.gzipBytes, 0),
      brotliBytes: files.reduce((n, f) => n + f.brotliBytes, 0),
      buildMs, lock, tools: toolVersions(),
    };
    writeFileSync(join(slot, "manifest.json"), JSON.stringify({ ...entry, recipe }, null, 2) + "\n");
    return entry;
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return { ...base, status: "failed", stage, error: message.slice(-4000) };
  } finally {
    if (!options.keepWork) rmSync(work, { recursive: true, force: true });
  }
}

/** Build each recipe and record the outcome, including failures, in corpus.json. */
export async function buildCorpus(
  recipes: readonly CorpusRecipe[],
  options: { holdouts: boolean; keepWork?: boolean; log?: (line: string) => void },
) {
  const roster = loadRoster();
  const outDir = options.holdouts ? HOLDOUT_DIR : CORPUS_DIR;
  const results: CorpusEntry[] = [];
  for (const recipe of recipes) {
    const row = roster.get(recipe.repo);
    if (!row) throw new Error(`${recipe.repo} is not in the roster`);
    if ((row.split === "holdout") !== options.holdouts) continue;
    options.log?.(`building ${row.name} (${row.repo})`);
    const entry = await buildCorpusEntry(recipe, { outDir, keepWork: options.keepWork });
    const index = readIndex(outDir);
    index.entries[row.repo] = entry;
    writeIndex(outDir, index);
    options.log?.(entry.status === "bundled"
      ? `  bundled ${entry.files!.length} file(s), ${entry.bytes} B, ${entry.gzipBytes} B gzip in ${entry.buildMs} ms`
      : `  failed at ${entry.stage}: ${entry.error!.split("\n")[0]}`);
    results.push(entry);
  }
  return results;
}
