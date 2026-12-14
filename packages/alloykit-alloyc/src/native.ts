/**
 * Native Rust `alloyc` bridge (in-process N-API addon `alloyc.node` preferred,
 * with native CLI binary fallback when `binaryPath` is explicitly requested or
 * the N-API addon is unavailable).
 */

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  resolveTargetTriple,
  type AlloyKitDiagnostic,
  type AlloyKitTargetInput,
  type SourceMapV3,
} from "./types.js";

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
  /** Ergonomic camelCase views derived from native Rust stats & diagnostics. */
  readonly inputBytes: number;
  readonly outputBytes: number;
  readonly erasedPackages: ReadonlyArray<string>;
  readonly honoAppsCompiled: number;
  readonly schemasCompiled: number;
  readonly trpcRoutersCompiled: number;
  readonly xstateMachinesCompiled: number;
  readonly xstateActorsCompiled: number;
  readonly drizzleQueriesCompiled: number;
  readonly effectSitesCompiled: number;
  readonly tsSitesCompiled: number;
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

export interface CompileBundleOptions {
  /** Logical filename for parser & stats (default: "bundle.mjs"). */
  readonly filePath?: string;
  /** Optional Source Map V3 JSON string or object for the input bundle. */
  readonly sourceMap?: string | SourceMapV3 | null;
  /** Target triple or short alias (default: "cloudflare-workerd-v8"). */
  readonly target?: AlloyKitTargetInput;
  /** Optimization preset ("balanced" | "speed" | "size", default: "balanced"). */
  readonly optimize?: "balanced" | "speed" | "size";
  /** Enable framework AOT adapters (default: true). */
  readonly frameworks?: boolean;
  /** Enable whole-program JS/TS optimization passes (default: true). */
  readonly tsOptimize?: boolean;
  /** Run Oxc minifier + codegen (default: true). */
  readonly minify?: boolean;
  /** Emit chained Source Map V3 when `sourceMap` is supplied (default: true when `sourceMap` is given). */
  readonly emitSourceMap?: boolean;
  /** Compute input/output gzip byte stats (default: false). */
  readonly computeGzipStats?: boolean;
  /** Explicit path to the native Rust `alloyc` CLI binary (forces CLI transport when set). */
  readonly binaryPath?: string;
  /** Alias for `binaryPath`. */
  readonly nativeBinary?: string;
  /** Explicit path to the native Rust `alloyc.node` N-API addon. */
  readonly addonPath?: string;
  /** Alias for `addonPath`. */
  readonly nativeAddon?: string;
}

export type NativeCompileOptions = CompileBundleOptions;
export type CompileBundleAutoOptions = CompileBundleOptions;

export interface CompileBundleResult {
  readonly code: string;
  readonly map?: SourceMapV3;
  readonly engine: "rust";
  readonly transport: "napi" | "cli";
  readonly binaryPath: string;
  readonly targetProfile: {
    readonly triple: string;
    readonly shortName: string;
    readonly engine: "v8" | "jsc" | "spidermonkey" | "any";
  };
  readonly stats: NativeAlloycStats;
  readonly nativeStats: NativeAlloycStats;
  readonly diagnostics?: ReadonlyArray<NativeDiagnostic>;
  readonly nativeDiagnostics?: ReadonlyArray<NativeDiagnostic>;
}

export type NativeCompileResult = CompileBundleResult;
export type CompileBundleAutoResult = CompileBundleResult;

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
      optimize?: string;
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
  "win32:arm64": { bin: "win32-arm64/alloyc.exe", napi: "win32-arm64/alloyc.node" },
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
 * 2. Bundled multi-arch `vendor/<platform-arch>/alloyc.node`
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
 * 3. Bundled multi-arch `vendor/<platform-arch>/alloyc`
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
  options: CompileBundleOptions,
  mapPath?: string,
): string[] {
  const args = [inputPath, "-o", outputPath, "--json"];
  if (mapPath) {
    args.push("--sourcemap", mapPath);
  }
  if (options.target !== undefined) {
    args.push("--target", resolveTargetTriple(options.target));
  }
  if (options.optimize !== undefined) {
    args.push("--optimize", options.optimize);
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

type RawNativeStats = Omit<
  NativeAlloycStats,
  | "inputBytes"
  | "outputBytes"
  | "erasedPackages"
  | "honoAppsCompiled"
  | "schemasCompiled"
  | "trpcRoutersCompiled"
  | "xstateMachinesCompiled"
  | "xstateActorsCompiled"
  | "drizzleQueriesCompiled"
  | "effectSitesCompiled"
  | "tsSitesCompiled"
>;

function enrichStats(
  raw: RawNativeStats,
  diagnostics?: ReadonlyArray<NativeDiagnostic>,
): NativeAlloycStats {
  let honoAppsCompiled = 0;
  let schemasCompiled = 0;
  let trpcRoutersCompiled = 0;
  let xstateMachinesCompiled = 0;
  let xstateActorsCompiled = 0;
  let drizzleQueriesCompiled = 0;
  let effectSitesCompiled = 0;
  for (const d of diagnostics ?? []) {
    if (d.kind !== "compiled") continue;
    if (d.source === "hono") honoAppsCompiled++;
    else if (d.source === "schema") schemasCompiled++;
    else if (d.source === "trpc") trpcRoutersCompiled++;
    else if (d.source === "xstate") {
      if (d.code.includes("actor")) xstateActorsCompiled++;
      else xstateMachinesCompiled++;
    } else if (d.source === "drizzle") drizzleQueriesCompiled++;
    else if (d.source === "effect") effectSitesCompiled++;
  }
  return {
    ...raw,
    inputBytes: raw.input_bytes,
    outputBytes: raw.output_bytes,
    erasedPackages: raw.erased_packages,
    honoAppsCompiled,
    schemasCompiled,
    trpcRoutersCompiled,
    xstateMachinesCompiled,
    xstateActorsCompiled,
    drizzleQueriesCompiled,
    effectSitesCompiled,
    tsSitesCompiled: raw.const_fold_sites,
  };
}

function makeTargetProfile(triple: string): {
  readonly triple: string;
  readonly shortName: string;
  readonly engine: "v8" | "jsc" | "spidermonkey" | "any";
} {
  const map: Record<string, { shortName: string; engine: "v8" | "jsc" | "spidermonkey" | "any" }> = {
    "cloudflare-workerd-v8": { shortName: "workerd", engine: "v8" },
    "oven-bun-jsc": { shortName: "bun", engine: "jsc" },
    "nodejs-v8": { shortName: "node", engine: "v8" },
    "apple-safari-jsc": { shortName: "safari", engine: "jsc" },
    "google-chrome-v8": { shortName: "chrome", engine: "v8" },
    "mozilla-firefox-spidermonkey": { shortName: "firefox", engine: "spidermonkey" },
    "generic-es-any": { shortName: "generic", engine: "any" },
  };
  const hit = map[triple];
  return { triple, shortName: hit?.shortName ?? triple, engine: hit?.engine ?? "any" };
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
    const stats = enrichStats(
      {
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
      },
      diagnostics,
    );
    return { stats, ...(diagnostics ? { diagnostics } : {}) };
  }
  const stats = enrichStats(parsed as unknown as RawNativeStats, diagnostics);
  return { stats, ...(diagnostics ? { diagnostics } : {}) };
}

/**
 * Compile an on-disk JS bundle directly with the native Rust `alloyc` CLI binary.
 */
export async function compileFileNative(
  inputPath: string,
  outputPath: string,
  options: CompileBundleOptions & { readonly sourceMapPath?: string } = {},
): Promise<{
  readonly binaryPath: string;
  readonly stats: NativeAlloycStats;
  readonly diagnostics?: ReadonlyArray<NativeDiagnostic>;
}> {
  const binPath = resolveNativeAlloycBinary(options.binaryPath ?? options.nativeBinary);
  if (!binPath) {
    throw new Error(
      "Native Rust `alloyc` binary not found. Build it with `cargo gc build --release -p alloyc-cli` or set `ALLOYC_BIN`.",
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
 * Compile an in-memory JS bundle synchronously in-process via the native Rust N-API addon
 * (`alloyc.node`) with zero subprocess spawn and zero temporary files.
 */
export function compileBundleNapi(
  code: string,
  options: CompileBundleOptions = {},
): CompileBundleResult | null {
  const addonPath = resolveNativeNapiAddon(options.addonPath ?? options.nativeAddon);
  if (!addonPath) return null;
  const addon = loadNapiAddon(addonPath);
  if (!addon) return null;

  const mapJson =
    options.sourceMap == null
      ? undefined
      : typeof options.sourceMap === "string"
        ? options.sourceMap
        : JSON.stringify(options.sourceMap);

  const raw = addon.compileBundleSync(code, {
    ...(options.filePath !== undefined ? { filePath: options.filePath } : {}),
    ...(mapJson !== undefined ? { sourceMapJson: mapJson } : {}),
    ...(options.target !== undefined ? { target: resolveTargetTriple(options.target) } : {}),
    ...(options.optimize !== undefined ? { optimize: options.optimize } : {}),
    ...(options.frameworks !== undefined ? { enableAdapters: options.frameworks } : {}),
    ...(options.tsOptimize !== undefined ? { enableConstFold: options.tsOptimize } : {}),
    ...(options.minify !== undefined ? { minify: options.minify } : {}),
    ...(options.computeGzipStats !== undefined ? { computeGzipStats: options.computeGzipStats } : {}),
  });

  const s = raw.stats;
  const map =
    raw.sourceMap && options.emitSourceMap !== false
      ? (JSON.parse(raw.sourceMap) as SourceMapV3)
      : undefined;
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
  const stats = enrichStats(
    {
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
    diagnostics,
  );
  return {
    code: raw.code,
    ...(map ? { map } : {}),
    engine: "rust",
    transport: "napi",
    binaryPath: addonPath,
    targetProfile: makeTargetProfile(stats.target),
    stats,
    nativeStats: stats,
    ...(diagnostics ? { diagnostics, nativeDiagnostics: diagnostics } : {}),
  };
}

/**
 * Compile an in-memory JS bundle synchronously via the native Rust N-API addon (`alloyc.node`).
 * Throws if `alloyc.node` cannot be located or loaded.
 */
export function compileBundleSync(
  code: string,
  options: CompileBundleOptions = {},
): CompileBundleResult {
  const res = compileBundleNapi(code, options);
  if (!res) {
    throw new Error(
      "Native Rust `alloyc.node` N-API addon not found. Build it with `cargo gc build --release -p alloyc-napi` or set `ALLOYC_NAPI`.",
    );
  }
  return res;
}

/**
 * Compile an in-memory JS bundle using native Rust `alloyc`.
 * Prefers the in-process N-API addon (`alloyc.node`) with zero subprocess overhead,
 * falling back to the native `alloyc` CLI binary if `binaryPath` is explicitly set
 * or the N-API addon is unavailable.
 */
export async function compileBundle(
  code: string,
  options: CompileBundleOptions = {},
): Promise<CompileBundleResult> {
  const explicitBin = options.binaryPath ?? options.nativeBinary;
  if (!explicitBin) {
    const napiRes = compileBundleNapi(code, options);
    if (napiRes) return napiRes;
  }

  const binPath = resolveNativeAlloycBinary(explicitBin);
  if (!binPath) {
    throw new Error(
      "Native Rust `alloyc` binary not found. Build it with `cargo gc build --release -p alloyc-cli -p alloyc-napi` or set `ALLOYC_BIN`.",
    );
  }

  const dir = await mkdtemp(join(tmpdir(), "alloyc-native-"));
  try {
    const safeName = basename(options.filePath || "bundle.mjs").replace(/[^a-zA-Z0-9._-]/g, "_");
    const inFile = join(
      dir,
      safeName.endsWith(".js") || safeName.endsWith(".mjs") || safeName.endsWith(".cjs")
        ? safeName
        : `${safeName}.mjs`,
    );
    const outFile = join(dir, `out.${basename(inFile)}`);
    await writeFile(inFile, code, "utf8");

    let mapPath: string | undefined;
    if (options.sourceMap != null) {
      mapPath = `${inFile}.map`;
      const mapJson =
        typeof options.sourceMap === "string"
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
    const outMap =
      options.emitSourceMap !== false && existsSync(outMapPath)
        ? (JSON.parse(await readFile(outMapPath, "utf8")) as SourceMapV3)
        : undefined;
    return {
      code: outCode,
      ...(outMap ? { map: outMap } : {}),
      engine: "rust",
      transport: "cli",
      binaryPath: binPath,
      targetProfile: makeTargetProfile(stats.target),
      stats,
      nativeStats: stats,
      ...(diagnostics ? { diagnostics, nativeDiagnostics: diagnostics } : {}),
    };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

export const compileBundleNative = compileBundle;
export const compileBundleAuto = compileBundle;

function normalizeDiagnosticKind(kind: string): AlloyKitDiagnostic["kind"] {
  if (kind === "fallback" || kind === "warning") return kind;
  return "compiled";
}

/**
 * Forward structured native Rust `alloyc` diagnostics onto a bundler plugin's `onDiagnostic` hook.
 */
export function forwardNativeDiagnostics(
  res: CompileBundleResult,
  filePath: string,
  onDiagnostic?: (diag: AlloyKitDiagnostic) => void,
): void {
  const diags = res.diagnostics ?? res.nativeDiagnostics;
  if (!onDiagnostic || !diags) return;
  for (const d of diags) {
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
