/**
 * Cloudflare Wrangler post-bundle integration for AlloyKit powered by native Rust `alloyc`.
 *
 * Workflow:
 *   1. `wrangler deploy --dry-run --outdir dist`
 *   2. `optimizeWranglerOutdir("dist")` (or `alloykit-wrangler optimize dist`)
 *   3. `wrangler deploy dist/index.js --no-bundle` (or 1-shot `alloykit-wrangler deploy`)
 */

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import type { AlloyKitDiagnostic, AlloyKitTargetInput } from "@alloykit/core";
import {
  compileBundleAuto,
  forwardNativeDiagnostics,
  type CompileBundleAutoOptions,
  type NativeDiagnostic,
} from "@alloykit/alloyc";

export interface OptimizeWranglerOptions
  extends Omit<CompileBundleAutoOptions, "filePath" | "sourceMap" | "target"> {
  /** AIR target triple (defaults to `"cloudflare-workerd-v8"`). */
  readonly target?: AlloyKitTargetInput;
  /** Optimize all `.js`/`.mjs` files in the directory instead of only the primary entry file (default: false). */
  readonly allChunks?: boolean;
  /** Structured diagnostic hook invoked per compiled/fallback/warning site emitted by `alloyc`. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
}

export interface OptimizedWranglerFile {
  readonly filePath: string;
  readonly engine: "rust" | "ts";
  readonly transport?: "napi" | "cli";
  readonly inputBytes: number;
  readonly outputBytes: number;
  readonly totalMs: number;
  readonly diagnostics?: ReadonlyArray<NativeDiagnostic>;
}

export interface OptimizeWranglerResult {
  readonly outDir: string;
  readonly primaryEntry: string;
  readonly files: ReadonlyArray<OptimizedWranglerFile>;
}

/**
 * Find the primary Worker entry bundle emitted by `wrangler deploy --dry-run --outdir <dir>`.
 */
export async function findWranglerEntryFiles(outDir: string, allChunks = false): Promise<string[]> {
  const absDir = resolve(outDir);
  const entries = await readdir(absDir, { withFileTypes: true });
  const jsFiles: { path: string; name: string; size: number }[] = [];

  for (const entry of entries) {
    if (!entry.isFile()) continue;
    if (!/\.[cm]?js$/.test(entry.name)) continue;
    if (entry.name.endsWith(".opt.js") || entry.name.endsWith(".opt.mjs")) continue;
    const full = join(absDir, entry.name);
    const info = await stat(full);
    jsFiles.push({ path: full, name: entry.name, size: info.size });
  }

  if (jsFiles.length === 0) {
    throw new Error(`No .js/.mjs Worker bundle found in Wrangler outdir: ${absDir}`);
  }

  if (allChunks) {
    return jsFiles.sort((a, b) => b.size - a.size).map((f) => f.path);
  }

  const preferred =
    jsFiles.find((f) => f.name === "index.js" || f.name === "index.mjs") ??
    jsFiles.sort((a, b) => b.size - a.size)[0]!;
  return [preferred.path];
}

/**
 * Optimize a `wrangler deploy --dry-run --outdir <dir>` bundle directory in-place
 * using native Rust `alloyc` (in-process N-API preferred, else bundled CLI binary).
 */
export async function optimizeWranglerOutdir(
  outDir: string,
  options: OptimizeWranglerOptions = {},
): Promise<OptimizeWranglerResult> {
  const absDir = resolve(outDir);
  const targets = await findWranglerEntryFiles(absDir, options.allChunks ?? false);
  const results: OptimizedWranglerFile[] = [];

  for (const jsPath of targets) {
    const t0 = performance.now();
    const inputCode = await readFile(jsPath, "utf8");
    const mapPath = `${jsPath}.map`;
    const hasMap = existsSync(mapPath);
    const inputMap = hasMap ? await readFile(mapPath, "utf8") : undefined;

    const compiled = await compileBundleAuto(inputCode, {
      filePath: jsPath,
      ...(inputMap !== undefined ? { sourceMap: inputMap } : {}),
      target: options.target ?? "cloudflare-workerd-v8",
      ...(options.engine !== undefined ? { engine: options.engine } : {}),
      ...(options.nativeBinary !== undefined ? { nativeBinary: options.nativeBinary } : {}),
      ...(options.nativeAddon !== undefined ? { nativeAddon: options.nativeAddon } : {}),
      minify: options.minify ?? true,
      frameworks: options.frameworks ?? true,
      tsOptimize: options.tsOptimize ?? true,
      ...(options.autoFreeBuffers !== undefined ? { autoFreeBuffers: options.autoFreeBuffers } : {}),
      ...(options.autoFreeMinBytes !== undefined ? { autoFreeMinBytes: options.autoFreeMinBytes } : {}),
      ...(options.esTarget !== undefined ? { esTarget: options.esTarget } : {}),
      ...(options.emitSourceMap !== undefined ? { emitSourceMap: options.emitSourceMap } : {}),
    });

    await writeFile(jsPath, compiled.code, "utf8");
    if (compiled.map && hasMap) {
      await writeFile(mapPath, JSON.stringify(compiled.map), "utf8");
    }
    forwardNativeDiagnostics(compiled, jsPath, options.onDiagnostic);

    results.push({
      filePath: jsPath,
      engine: compiled.engine,
      ...(compiled.transport !== undefined ? { transport: compiled.transport } : {}),
      inputBytes: Buffer.byteLength(inputCode, "utf8"),
      outputBytes: Buffer.byteLength(compiled.code, "utf8"),
      totalMs: Number((performance.now() - t0).toFixed(2)),
      ...(compiled.nativeDiagnostics ? { diagnostics: compiled.nativeDiagnostics } : {}),
    });
  }

  return {
    outDir: absDir,
    primaryEntry: targets[0]!,
    files: results,
  };
}

function runCommand(cmd: string, args: ReadonlyArray<string>, cwd?: string): Promise<number> {
  return new Promise((resolvePromise, reject) => {
    const child = spawn(cmd, args, {
      ...(cwd ? { cwd } : {}),
      stdio: "inherit",
    });
    child.on("error", reject);
    child.on("close", (code) => resolvePromise(code ?? 1));
  });
}

export interface WranglerDeployOptions extends OptimizeWranglerOptions {
  /** Extra CLI arguments forwarded to `wrangler deploy`. */
  readonly wranglerArgs?: ReadonlyArray<string>;
  /** Working directory (default: `process.cwd()`). */
  readonly cwd?: string;
  /** Wrangler executable name or path (default: `"wrangler"`). */
  readonly wranglerBin?: string;
  /** Stop after building & optimizing into `outDir` without actually deploying. */
  readonly dryRun?: boolean;
  /** Custom output directory (defaults to an ephemeral temp dir cleaned up after deploy). */
  readonly outDir?: string;
}

/**
 * 1-command Wrangler deploy wrapper:
 *   1. `wrangler deploy --dry-run --outdir <outDir> ...`
 *   2. `optimizeWranglerOutdir(<outDir>)` with native Rust `alloyc`
 *   3. `wrangler deploy <primaryEntry> --no-bundle ...` (unless `dryRun: true`)
 */
export async function wranglerDeployWithAlloyc(
  options: WranglerDeployOptions = {},
): Promise<OptimizeWranglerResult> {
  const wranglerBin = options.wranglerBin ?? "wrangler";
  const extraArgs = options.wranglerArgs ?? [];
  const tempOut = options.outDir ? null : await mkdtemp(join(tmpdir(), "alloykit-wrangler-"));
  const outDir = resolve(options.outDir ?? tempOut!);

  try {
    const buildCode = await runCommand(
      wranglerBin,
      ["deploy", "--dry-run", "--outdir", outDir, ...extraArgs],
      options.cwd,
    );
    if (buildCode !== 0) {
      throw new Error(`wrangler dry-run bundle failed with exit code ${buildCode}`);
    }

    const optRes = await optimizeWranglerOutdir(outDir, options);
    for (const f of optRes.files) {
      const pct = f.inputBytes > 0 ? (((f.outputBytes - f.inputBytes) / f.inputBytes) * 100).toFixed(1) : "0.0";
      process.stderr.write(
        `alloykit-wrangler [${f.engine}${f.transport ? `/${f.transport}` : ""}] ${basename(f.filePath)}: ${(f.inputBytes / 1024).toFixed(2)} KB -> ${(f.outputBytes / 1024).toFixed(2)} KB (${pct}%) in ${f.totalMs} ms\n`,
      );
    }

    if (!options.dryRun) {
      const deployCode = await runCommand(
        wranglerBin,
        ["deploy", optRes.primaryEntry, "--no-bundle", ...extraArgs],
        options.cwd,
      );
      if (deployCode !== 0) {
        throw new Error(`wrangler deploy failed with exit code ${deployCode}`);
      }
    }

    return optRes;
  } finally {
    if (tempOut && !options.dryRun) {
      await rm(tempOut, { recursive: true, force: true });
    }
  }
}
