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
import {
  resolveTargetProfile,
  type AlloyKitDiagnostic,
  type AlloyKitTargetInput,
  type SourceMapV3,
} from "@alloykit/core";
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

export interface NativeDiagnostic {
  readonly source: string;
  readonly kind: "compiled" | "fallback" | "warning" | string;
  readonly code: string;
  readonly message: string;
  readonly span_start?: number;
  readonly span_end?: number;
  readonly line?: number;
  readonly col?: number;
}

export interface NativeCompileResult {
  readonly code: string;
  readonly map?: SourceMapV3;
  readonly engine: "rust";
  readonly transport: "napi" | "cli";
  readonly binaryPath: string;
  readonly stats: NativeAlloycStats;
  readonly diagnostics?: ReadonlyArray<NativeDiagnostic>;
}

export interface CompileBundleAutoOptions extends CompileBundleOptions {
  /**
   * Execution engine:
   * - `"auto"` (default): use native Rust `alloyc` (NAPI in-process preferred, else CLI binary) when available and compatible, else TS fallback.
   * - `"rust"`: require native Rust `alloyc` (throws if neither NAPI addon nor CLI binary can be found).
   * - `"ts"`: force the TypeScript post-bundle pipeline.
   */
  readonly engine?: AlloycEngine;
  /** Explicit path to the native Rust `alloyc` executable (forces CLI transport when set). */
  readonly nativeBinary?: string;
  /** Explicit path to the native Rust `alloyc.node` NAPI addon. */
  readonly nativeAddon?: string;
}

export interface CompileBundleAutoResult {
  readonly code: string;
  readonly map?: SourceMapV3;
  readonly engine: "rust" | "ts";
  readonly transport?: "napi" | "cli";
  readonly binaryPath?: string;
  readonly nativeStats?: NativeAlloycStats;
  readonly nativeDiagnostics?: ReadonlyArray<NativeDiagnostic>;
  readonly tsResult?: CompileBundleResult;
}

interface LoadedNapiDiagnostic {
  source: string;
  kind: string;
  code: string;
  message: string;
  spanStart?: number;
  spanEnd?: number;
  line?: number;
  col?: number;
}

interface LoadedNapiAddon {
  compileBundleSync(
    code: string,
    options?: {
      filePath?: string;
      sourceMapJson?: string;
      target?: string;
      enableAdapters?: boolean;
      enableConstFold?: boolean;
      minify?: boolean;
      computeGzipStats?: boolean;
    },
  ): {
    code: string;
    sourceMap?: string;
    stats: {
      file: string;
      target: string;
      inputBytes: number;
      outputBytes: number;
      inputGzipBytes?: number;
      outputGzipBytes?: number;
      adapterSites: number;
      erasedPackages: string[];
      deletedLibraryStatements: number;
      constFoldSites: number;
      totalMs: number;
      parseMs: number;
      provenanceMs: number;
      adaptersMs: number;
      eraseMs: number;
      constFoldMs: number;
      minifyMs: number;
    };
    diagnostics?: LoadedNapiDiagnostic[];
  };
}

const BIN_NAME = process.platform === "win32" ? "alloyc.exe" : "alloyc";
const NAPI_FILE_NAME = "alloyc.node";
const VENDOR_PLATFORMS: Record<string, { readonly bin: string; readonly napi: string }> = {
  "darwin:arm64": { bin: "darwin-arm64/alloyc", napi: "darwin-arm64/alloyc.node" },
  "darwin:x64": { bin: "darwin-x64/alloyc", napi: "darwin-x64/alloyc.node" },
  "linux:x64": { bin: "linux-x64/alloyc", napi: "linux-x64/alloyc.node" },
  "linux:arm64": { bin: "linux-arm64/alloyc", napi: "linux-arm64/alloyc.node" },
  "win32:x64": { bin: "win32-x64/alloyc.exe", napi: "win32-x64/alloyc.node" },
};

const napiCache = new Map<string, LoadedNapiAddon | null>();

function walkUpForArtifact(startDir: string, fileName: string): string | null {
  let dir = resolve(startDir);
  for (let i = 0; i < 8; i++) {
    const rel = join(dir, "target", "release", fileName);
    if (existsSync(rel)) return rel;
    const dbg = join(dir, "target", "debug", fileName);
    if (existsSync(dbg)) return dbg;
    const parent = dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  return null;
}

/**
 * Locate the in-process native Rust N-API addon (`alloyc.node`):
 * 1. Explicit `overridePath` or `process.env.ALLOYC_NAPI`
 * 2. Bundled multi-arch `vendor/<platform-arch>/alloyc.node` (spock layout)
 * 3. Workspace-local `target/release/alloyc.node` or `target/debug/alloyc.node`
 */
export function resolveNativeNapiAddon(overridePath?: string): string | null {
  if (overridePath) {
    return existsSync(overridePath) ? resolve(overridePath) : null;
  }
  const envAddon = process.env.ALLOYC_NAPI;
  if (envAddon && existsSync(envAddon)) {
    return resolve(envAddon);
  }

  const platformSpec = VENDOR_PLATFORMS[`${process.platform}:${process.arch}`];
  try {
    const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
    if (platformSpec) {
      const vendorAddon = join(pkgRoot, "vendor", platformSpec.napi);
      if (existsSync(vendorAddon)) return vendorAddon;
    }
    const fromPkg = walkUpForArtifact(pkgRoot, NAPI_FILE_NAME);
    if (fromPkg) return fromPkg;
  } catch {
    // ignore
  }

  const fromCwd = walkUpForArtifact(process.cwd(), NAPI_FILE_NAME);
  if (fromCwd) return fromCwd;

  return null;
}

function loadNapiAddon(addonPath: string): LoadedNapiAddon | null {
  if (napiCache.has(addonPath)) {
    return napiCache.get(addonPath) ?? null;
  }
  try {
    const req = createRequire(import.meta.url);
    const loaded = req(addonPath) as LoadedNapiAddon;
    if (loaded && typeof loaded.compileBundleSync === "function") {
      napiCache.set(addonPath, loaded);
      return loaded;
    }
  } catch {
    // fall back cleanly to CLI binary
  }
  napiCache.set(addonPath, null);
  return null;
}

/**
 * Locate the native Rust `alloyc` CLI binary:
 * 1. Explicit `overridePath`
 * 2. `process.env.ALLOYC_BIN`
 * 3. Bundled multi-arch `vendor/<platform-arch>/alloyc` (spock-cli layout)
 * 4. Workspace-local `target/release/alloyc` or `target/debug/alloyc`
 */
export function resolveNativeAlloycBinary(overridePath?: string): string | null {
  if (overridePath) {
    return existsSync(overridePath) ? resolve(overridePath) : null;
  }
  const envBin = process.env.ALLOYC_BIN;
  if (envBin && existsSync(envBin)) {
    return resolve(envBin);
  }

  const platformSpec = VENDOR_PLATFORMS[`${process.platform}:${process.arch}`];
  try {
    const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
    if (platformSpec) {
      const vendorBin = join(pkgRoot, "vendor", platformSpec.bin);
      if (existsSync(vendorBin)) return vendorBin;
    }
    const fromPkg = walkUpForArtifact(pkgRoot, BIN_NAME);
    if (fromPkg) return fromPkg;
  } catch {
    // ignore
  }

  const fromCwd = walkUpForArtifact(process.cwd(), BIN_NAME);
  if (fromCwd) return fromCwd;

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

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function parseCliDiagnostics(raw: unknown): NativeDiagnostic[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out: NativeDiagnostic[] = [];
  for (const item of raw) {
    if (!isRecord(item)) continue;
    const source = typeof item.source === "string" ? item.source : "";
    const kind = typeof item.kind === "string" ? item.kind : "compiled";
    const code = typeof item.code === "string" ? item.code : "";
    const message = typeof item.message === "string" ? item.message : "";
    const span = Array.isArray(item.span) && item.span.length === 2 ? item.span : undefined;
    const spanStart =
      typeof item.span_start === "number"
        ? item.span_start
        : span && typeof span[0] === "number"
          ? span[0]
          : undefined;
    const spanEnd =
      typeof item.span_end === "number"
        ? item.span_end
        : span && typeof span[1] === "number"
          ? span[1]
          : undefined;
    const line = typeof item.line === "number" ? item.line : undefined;
    const col = typeof item.col === "number" ? item.col : undefined;
    out.push({
      source,
      kind,
      code,
      message,
      ...(spanStart !== undefined ? { span_start: spanStart } : {}),
      ...(spanEnd !== undefined ? { span_end: spanEnd } : {}),
      ...(line !== undefined ? { line } : {}),
      ...(col !== undefined ? { col } : {}),
    });
  }
  return out;
}

function parseCliJsonPayload(
  rawJson: string,
  fallbackFile: string,
): { readonly stats: NativeAlloycStats; readonly diagnostics?: ReadonlyArray<NativeDiagnostic> } {
  const parsed: unknown = JSON.parse(rawJson);
  if (!isRecord(parsed)) {
    throw new Error("Unexpected non-object JSON payload from native alloyc CLI");
  }
  const diagnostics = parseCliDiagnostics(parsed.diagnostics);
  if (isRecord(parsed.stats) && isRecord(parsed.timings)) {
    const s = parsed.stats;
    const t = parsed.timings;
    const stats: NativeAlloycStats = {
      file: typeof parsed.file === "string" ? parsed.file : fallbackFile,
      target: typeof parsed.target === "string" ? parsed.target : "cloudflare-workerd-v8",
      input_bytes: typeof s.input_bytes === "number" ? s.input_bytes : 0,
      output_bytes: typeof s.output_bytes === "number" ? s.output_bytes : 0,
      ...(typeof s.input_gzip_bytes === "number" ? { input_gzip_bytes: s.input_gzip_bytes } : {}),
      ...(typeof s.output_gzip_bytes === "number" ? { output_gzip_bytes: s.output_gzip_bytes } : {}),
      adapter_sites: typeof s.adapter_sites === "number" ? s.adapter_sites : 0,
      erased_packages: Array.isArray(s.erased_packages)
        ? s.erased_packages.filter((p): p is string => typeof p === "string")
        : [],
      deleted_library_statements:
        typeof s.deleted_library_statements === "number" ? s.deleted_library_statements : 0,
      const_fold_sites: typeof s.const_fold_sites === "number" ? s.const_fold_sites : 0,
      total_ms: typeof t.total_ms === "number" ? t.total_ms : 0,
      parse_ms: typeof t.parse_ms === "number" ? t.parse_ms : 0,
      provenance_ms: typeof t.provenance_ms === "number" ? t.provenance_ms : 0,
      adapters_ms: typeof t.adapters_ms === "number" ? t.adapters_ms : 0,
      erase_ms: typeof t.erase_ms === "number" ? t.erase_ms : 0,
      const_fold_ms: typeof t.const_fold_ms === "number" ? t.const_fold_ms : 0,
      minify_ms: typeof t.minify_ms === "number" ? t.minify_ms : 0,
    };
    return { stats, ...(diagnostics ? { diagnostics } : {}) };
  }
  const stats = parsed as unknown as NativeAlloycStats;
  return { stats, ...(diagnostics ? { diagnostics } : {}) };
}

/**
 * Compile an on-disk JS bundle directly with the native Rust `alloyc` binary.
 */
export async function compileFileNative(
  inputPath: string,
  outputPath: string,
  options: NativeCompileOptions & { readonly sourceMapPath?: string } = {},
): Promise<{
  readonly binaryPath: string;
  readonly stats: NativeAlloycStats;
  readonly diagnostics?: ReadonlyArray<NativeDiagnostic>;
}> {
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
  const { stats, diagnostics } = parseCliJsonPayload(rawStats, options.filePath ?? inputPath);
  return { binaryPath: binPath, stats, ...(diagnostics ? { diagnostics } : {}) };
}

/**
 * Compile an in-memory JS bundle string directly in-process via the native Rust N-API addon
 * (`alloyc.node`) with zero subprocess spawn and zero temporary files.
 */
export function compileBundleNapi(
  code: string,
  options: NativeCompileOptions & { readonly addonPath?: string } = {},
): NativeCompileResult | null {
  const addonPath = resolveNativeNapiAddon(options.addonPath);
  if (!addonPath) return null;
  const addon = loadNapiAddon(addonPath);
  if (!addon) return null;

  const mapJson = options.sourceMap === undefined
    ? undefined
    : typeof options.sourceMap === "string"
      ? options.sourceMap
      : JSON.stringify(options.sourceMap);

  const raw = addon.compileBundleSync(code, {
    ...(options.filePath !== undefined ? { filePath: options.filePath } : {}),
    ...(mapJson !== undefined ? { sourceMapJson: mapJson } : {}),
    ...(options.target !== undefined ? { target: resolveTargetProfile(options.target).triple } : {}),
    ...(options.frameworks !== undefined ? { enableAdapters: options.frameworks } : {}),
    ...(options.tsOptimize !== undefined ? { enableConstFold: options.tsOptimize } : {}),
    ...(options.minify !== undefined ? { minify: options.minify } : {}),
  });

  const s = raw.stats;
  const map = raw.sourceMap ? (JSON.parse(raw.sourceMap) as SourceMapV3) : undefined;
  const diagnostics: NativeDiagnostic[] | undefined = raw.diagnostics?.map((d) => ({
    source: d.source,
    kind: d.kind,
    code: d.code,
    message: d.message,
    ...(d.spanStart !== undefined ? { span_start: d.spanStart } : {}),
    ...(d.spanEnd !== undefined ? { span_end: d.spanEnd } : {}),
    ...(d.line !== undefined ? { line: d.line } : {}),
    ...(d.col !== undefined ? { col: d.col } : {}),
  }));
  return {
    code: raw.code,
    ...(map ? { map } : {}),
    engine: "rust",
    transport: "napi",
    binaryPath: addonPath,
    stats: {
      file: s.file,
      target: s.target,
      input_bytes: s.inputBytes,
      output_bytes: s.outputBytes,
      ...(s.inputGzipBytes !== undefined ? { input_gzip_bytes: s.inputGzipBytes } : {}),
      ...(s.outputGzipBytes !== undefined ? { output_gzip_bytes: s.outputGzipBytes } : {}),
      adapter_sites: s.adapterSites,
      erased_packages: s.erasedPackages,
      deleted_library_statements: s.deletedLibraryStatements,
      const_fold_sites: s.constFoldSites,
      total_ms: s.totalMs,
      parse_ms: s.parseMs,
      provenance_ms: s.provenanceMs,
      adapters_ms: s.adaptersMs,
      erase_ms: s.eraseMs,
      const_fold_ms: s.constFoldMs,
      minify_ms: s.minifyMs,
    },
    ...(diagnostics ? { diagnostics } : {}),
  };
}

/**
 * Compile an in-memory JS bundle string using native Rust `alloyc`
 * (prefers in-process N-API `alloyc.node` when available unless `binaryPath` is explicitly set).
 */
export async function compileBundleNative(
  code: string,
  options: NativeCompileOptions & { readonly addonPath?: string } = {},
): Promise<NativeCompileResult> {
  if (!options.binaryPath) {
    const napiRes = compileBundleNapi(code, options);
    if (napiRes) return napiRes;
  }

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

    const { stats, diagnostics } = await compileFileNative(inFile, outFile, {
      ...options,
      binaryPath: binPath,
      ...(mapPath ? { sourceMapPath: mapPath } : {}),
    });
    const outCode = await readFile(outFile, "utf8");
    const outMapPath = `${outFile}.map`;
    const outMap = existsSync(outMapPath)
      ? (JSON.parse(await readFile(outMapPath, "utf8")) as SourceMapV3)
      : undefined;
    return {
      code: outCode,
      ...(outMap ? { map: outMap } : {}),
      engine: "rust",
      transport: "cli",
      binaryPath: binPath,
      stats,
      ...(diagnostics ? { diagnostics } : {}),
    };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

/**
 * Detect framework features not yet ported to the Rust `alloyc` vertical slice
 * so `"auto"` mode stays 100% lossless during migration to Rust.
 */
function needsTsFallbackInAutoMode(code: string, _options: CompileBundleAutoOptions): boolean {
  // Only adapters not yet ported to Rust fall back to TS (Hono, Zod, Valibot, zValidator,
  // all 9 AIR targets, and SourceMap V3 chaining now run natively in Rust!).
  if (
    code.includes("initTRPC") ||
    code.includes("createMachine") ||
    code.includes("xstate.init")
  ) {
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
      ...(options.nativeAddon !== undefined ? { addonPath: options.nativeAddon } : {}),
    });
    return {
      code: res.code,
      ...(res.map && options.emitSourceMap !== false ? { map: res.map } : {}),
      engine: "rust",
      transport: res.transport,
      binaryPath: res.binaryPath,
      nativeStats: res.stats,
      ...(res.diagnostics ? { nativeDiagnostics: res.diagnostics } : {}),
    };
  }

  if (engine === "auto" && !needsTsFallbackInAutoMode(code, options)) {
    const hasNative = Boolean(
      resolveNativeNapiAddon(options.nativeAddon) || resolveNativeAlloycBinary(options.nativeBinary),
    );
    if (hasNative) {
      try {
        const res = await compileBundleNative(code, {
          ...(options.filePath !== undefined ? { filePath: options.filePath } : {}),
          ...(options.sourceMap != null ? { sourceMap: options.sourceMap } : {}),
          ...(options.target !== undefined ? { target: options.target } : {}),
          ...(options.frameworks !== undefined ? { frameworks: options.frameworks } : {}),
          ...(options.tsOptimize !== undefined ? { tsOptimize: options.tsOptimize } : {}),
          ...(options.minify !== undefined ? { minify: options.minify } : {}),
          ...(options.nativeBinary !== undefined ? { binaryPath: options.nativeBinary } : {}),
          ...(options.nativeAddon !== undefined ? { addonPath: options.nativeAddon } : {}),
        });
        return {
          code: res.code,
          ...(res.map && options.emitSourceMap !== false ? { map: res.map } : {}),
          engine: "rust",
          transport: res.transport,
          binaryPath: res.binaryPath,
          nativeStats: res.stats,
          ...(res.diagnostics ? { nativeDiagnostics: res.diagnostics } : {}),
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

function normalizeDiagnosticKind(kind: string): AlloyKitDiagnostic["kind"] {
  if (kind === "fallback" || kind === "warning") return kind;
  return "compiled";
}

/**
 * Forward structured native Rust `alloyc` diagnostics onto a bundler plugin's `onDiagnostic` hook.
 */
export function forwardNativeDiagnostics(
  res: CompileBundleAutoResult,
  filePath: string,
  onDiagnostic?: (diag: AlloyKitDiagnostic) => void,
): void {
  if (!onDiagnostic || !res.nativeDiagnostics) return;
  for (const d of res.nativeDiagnostics) {
    onDiagnostic({
      adapter: d.source,
      filePath,
      kind: normalizeDiagnosticKind(d.kind),
      site: d.code,
      reason: d.message,
      code: d.code,
      ...(d.line !== undefined ? { line: d.line } : {}),
      ...(d.col !== undefined ? { col: d.col } : {}),
      ...(d.span_start !== undefined ? { spanStart: d.span_start } : {}),
      ...(d.span_end !== undefined ? { spanEnd: d.span_end } : {}),
    });
  }
}
