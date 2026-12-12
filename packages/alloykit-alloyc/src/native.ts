/**
 * Native Rust `alloyc` binary resolution and invocation bridge.
 *
 * Allows `@alloykit/alloyc`, `@alloykit/vite`, `@alloykit/esbuild`, and `@alloykit/bun`
 * to execute the native Rust `alloyc` compiler (`crates/alloyc-cli`) directly at the end
 * of a bundle pipeline, with automatic fallback to the TypeScript pipeline when a native
 * binary is not available or an adapter not yet ported to Rust is detected.
 */

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { resolveTargetProfile, type AlloyKitTargetInput, type SourceMapV3 } from "@alloykit/core";
import { compileBundle, type CompileBundleOptions, type CompileBundleResult } from "./pipeline.js";

export type AlloycEngine = "auto" | "rust" | "ts";

export interface NativeAlloycStats {
  readonly file: string;
  readonly target: string;
  readonly input_bytes: number;
  readonly output_bytes: number;
  readonly input_gzip_bytes?: number;
  readonly output_gzip_bytes?: number;
  readonly adapter_sites: number;
  readonly erased_packages: ReadonlyArray<string>;
  readonly deleted_library_statements: number;
  readonly const_fold_sites: number;
  readonly total_ms: number;
  readonly parse_ms: number;
  readonly provenance_ms: number;
  readonly adapters_ms: number;
  readonly erase_ms: number;
  readonly const_fold_ms: number;
  readonly minify_ms: number;
}

export interface NativeCompileOptions {
  /** Logical filename for parser & stats (default: "bundle.mjs"). */
  readonly filePath?: string;
  /** Optional Source Map V3 JSON string or object for the input bundle. */
  readonly sourceMap?: string | SourceMapV3;
  /** Target triple or short alias (default: "cloudflare-workerd-v8"). */
  readonly target?: AlloyKitTargetInput;
  /** Enable framework adapters (default: true). */
  readonly frameworks?: boolean;
  /** Enable const-fold / dead-branch passes (default: true). */
  readonly tsOptimize?: boolean;
  /** Run Oxc minifier + codegen (default: true). */
  readonly minify?: boolean;
  /** Explicit path to the native Rust `alloyc` executable. */
  readonly binaryPath?: string;
}

export interface NativeCompileResult {
  readonly code: string;
  readonly engine: "rust";
  readonly binaryPath: string;
  readonly stats: NativeAlloycStats;
}

export interface CompileBundleAutoOptions extends CompileBundleOptions {
  /**
   * Execution engine:
   * - `"auto"` (default): use native Rust `alloyc` when available and compatible, else TS fallback.
   * - `"rust"`: require native Rust `alloyc` (throws if binary cannot be found).
   * - `"ts"`: force the TypeScript post-bundle pipeline.
   */
  readonly engine?: AlloycEngine;
  /** Explicit path to the native Rust `alloyc` executable. */
  readonly nativeBinary?: string;
}

export interface CompileBundleAutoResult {
  readonly code: string;
  readonly map?: SourceMapV3;
  readonly engine: "rust" | "ts";
  readonly binaryPath?: string;
  readonly nativeStats?: NativeAlloycStats;
  readonly tsResult?: CompileBundleResult;
}

const BIN_NAME = process.platform === "win32" ? "alloyc.exe" : "alloyc";

function walkUpForBinary(startDir: string): string | null {
  let dir = resolve(startDir);
  for (let i = 0; i < 8; i++) {
    const rel = join(dir, "target", "release", BIN_NAME);
    if (existsSync(rel)) return rel;
    const dbg = join(dir, "target", "debug", BIN_NAME);
    if (existsSync(dbg)) return dbg;
    const parent = dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  return null;
}

/**
 * Locate the native Rust `alloyc` binary:
 * 1. Explicit `overridePath`
 * 2. `process.env.ALLOYC_BIN`
 * 3. Workspace-local `target/release/alloyc` or `target/debug/alloyc`
 * 4. Optional platform package `@alloykit/alloyc-<platform>-<arch>/bin/alloyc`
 */
export function resolveNativeAlloycBinary(overridePath?: string): string | null {
  if (overridePath) {
    return existsSync(overridePath) ? resolve(overridePath) : null;
  }
  const envBin = process.env.ALLOYC_BIN;
  if (envBin && existsSync(envBin)) {
    return resolve(envBin);
  }

  try {
    const here = dirname(fileURLToPath(import.meta.url));
    const fromPkg = walkUpForBinary(here);
    if (fromPkg) return fromPkg;
  } catch {
    // ignore
  }

  const fromCwd = walkUpForBinary(process.cwd());
  if (fromCwd) return fromCwd;

  try {
    const req = createRequire(import.meta.url);
    const pkgBin = req.resolve(`@alloykit/alloyc-${process.platform}-${process.arch}/bin/${BIN_NAME}`);
    if (existsSync(pkgBin)) return pkgBin;
  } catch {
    // optional platform package not installed
  }

  return null;
}

function runNativeProcess(
  binPath: string,
  args: ReadonlyArray<string>,
): Promise<{ stdout: string; stderr: string; exitCode: number }> {
  return new Promise((resolvePromise, reject) => {
    const child = spawn(binPath, args, {
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk: string) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk: string) => {
      stderr += chunk;
    });
    child.on("error", reject);
    child.on("close", (code) => {
      resolvePromise({ stdout, stderr, exitCode: code ?? 1 });
    });
  });
}

function buildNativeArgs(
  inputPath: string,
  outputPath: string,
  options: NativeCompileOptions,
  mapPath?: string,
): string[] {
  const args = [inputPath, "-o", outputPath, "--json"];
  if (mapPath) {
    args.push("--sourcemap", mapPath);
  }
  if (options.target !== undefined) {
    args.push("--target", resolveTargetProfile(options.target).triple);
  }
  if (options.frameworks === false) {
    args.push("--no-adapters");
  }
  if (options.tsOptimize === false) {
    args.push("--no-const-fold");
  }
  if (options.minify === false) {
    args.push("--no-minify");
  }
  return args;
}

/**
 * Compile an on-disk JS bundle directly with the native Rust `alloyc` binary.
 */
export async function compileFileNative(
  inputPath: string,
  outputPath: string,
  options: NativeCompileOptions & { readonly sourceMapPath?: string } = {},
): Promise<{ readonly binaryPath: string; readonly stats: NativeAlloycStats }> {
  const binPath = resolveNativeAlloycBinary(options.binaryPath);
  if (!binPath) {
    throw new Error(
      "Native Rust `alloyc` binary not found. Build it with `cargo gc build --release` or set `ALLOYC_BIN`.",
    );
  }

  const args = buildNativeArgs(inputPath, outputPath, options, options.sourceMapPath);
  const { stdout, stderr, exitCode } = await runNativeProcess(binPath, args);
  if (exitCode !== 0) {
    throw new Error(`Native alloyc failed (exit ${exitCode}): ${stderr.trim() || stdout.trim()}`);
  }

  const rawStats = stderr.trim() || stdout.trim();
  const stats = JSON.parse(rawStats) as NativeAlloycStats;
  return { binaryPath: binPath, stats };
}

/**
 * Compile an in-memory JS bundle string using the native Rust `alloyc` binary.
 */
export async function compileBundleNative(
  code: string,
  options: NativeCompileOptions = {},
): Promise<NativeCompileResult> {
  const binPath = resolveNativeAlloycBinary(options.binaryPath);
  if (!binPath) {
    throw new Error(
      "Native Rust `alloyc` binary not found. Build it with `cargo gc build --release` or set `ALLOYC_BIN`.",
    );
  }

  const dir = await mkdtemp(join(tmpdir(), "alloyc-native-"));
  try {
    const safeName = basename(options.filePath || "bundle.mjs").replace(/[^a-zA-Z0-9._-]/g, "_");
    const inFile = join(dir, safeName.endsWith(".js") || safeName.endsWith(".mjs") || safeName.endsWith(".cjs") ? safeName : `${safeName}.mjs`);
    const outFile = join(dir, `out.${basename(inFile)}`);
    await writeFile(inFile, code, "utf8");

    let mapPath: string | undefined;
    if (options.sourceMap !== undefined) {
      mapPath = `${inFile}.map`;
      const mapJson = typeof options.sourceMap === "string"
        ? options.sourceMap
        : JSON.stringify(options.sourceMap);
      await writeFile(mapPath, mapJson, "utf8");
    }

    const { stats } = await compileFileNative(inFile, outFile, {
      ...options,
      binaryPath: binPath,
      ...(mapPath ? { sourceMapPath: mapPath } : {}),
    });
    const outCode = await readFile(outFile, "utf8");
    return {
      code: outCode,
      engine: "rust",
      binaryPath: binPath,
      stats,
    };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

/**
 * Detect framework features not yet ported to the Rust `alloyc` vertical slice
 * so `"auto"` mode stays 100% lossless during migration to Rust.
 */
function needsTsFallbackInAutoMode(code: string, options: CompileBundleAutoOptions): boolean {
  // SourceMap V3 output chaining is not yet emitted by the Rust CLI
  if (options.emitSourceMap) return true;
  // Adapters still being ported from TS to Rust:
  if (code.includes("zValidator") || code.includes("initTRPC") || code.includes("createMachine") || code.includes("xstate.init")) {
    return true;
  }
  return false;
}

/**
 * Unified post-bundle compilation entry point used by `@alloykit/{vite,esbuild,bun}`:
 * prefers the native Rust `alloyc` binary (`engine: "auto" | "rust"`), with seamless
 * fallback to TS `compileBundle` when needed.
 */
export async function compileBundleAuto(
  code: string,
  options: CompileBundleAutoOptions = {},
): Promise<CompileBundleAutoResult> {
  const engine = options.engine ?? "auto";

  if (engine === "rust") {
    const res = await compileBundleNative(code, {
      ...(options.filePath !== undefined ? { filePath: options.filePath } : {}),
      ...(options.sourceMap != null ? { sourceMap: options.sourceMap } : {}),
      ...(options.target !== undefined ? { target: options.target } : {}),
      ...(options.frameworks !== undefined ? { frameworks: options.frameworks } : {}),
      ...(options.tsOptimize !== undefined ? { tsOptimize: options.tsOptimize } : {}),
      ...(options.minify !== undefined ? { minify: options.minify } : {}),
      ...(options.nativeBinary !== undefined ? { binaryPath: options.nativeBinary } : {}),
    });
    return {
      code: res.code,
      engine: "rust",
      binaryPath: res.binaryPath,
      nativeStats: res.stats,
    };
  }

  if (engine === "auto" && !needsTsFallbackInAutoMode(code, options)) {
    const binPath = resolveNativeAlloycBinary(options.nativeBinary);
    if (binPath) {
      try {
        const res = await compileBundleNative(code, {
          ...(options.filePath !== undefined ? { filePath: options.filePath } : {}),
          ...(options.sourceMap != null ? { sourceMap: options.sourceMap } : {}),
          ...(options.target !== undefined ? { target: options.target } : {}),
          ...(options.frameworks !== undefined ? { frameworks: options.frameworks } : {}),
          ...(options.tsOptimize !== undefined ? { tsOptimize: options.tsOptimize } : {}),
          ...(options.minify !== undefined ? { minify: options.minify } : {}),
          binaryPath: binPath,
        });
        return {
          code: res.code,
          engine: "rust",
          binaryPath: res.binaryPath,
          nativeStats: res.stats,
        };
      } catch {
        // Fall through to TS pipeline if native Rust bails out on an edge case
      }
    }
  }

  const tsRes = await compileBundle(code, options);
  return {
    code: tsRes.code,
    ...(tsRes.map ? { map: tsRes.map } : {}),
    engine: "ts",
    tsResult: tsRes,
  };
}
