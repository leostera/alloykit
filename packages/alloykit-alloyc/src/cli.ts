#!/usr/bin/env node
/**
 * `alloyc` — Standalone post-bundle optimizing compiler CLI for AlloyKit.
 *
 * Usage:
 *   alloyc <input.js> [-o <output.js>] [--sourcemap [input.js.map]]
 *          [--no-minify] [--no-frameworks] [--no-ts] [--no-auto-free-buffers]
 *          [--optimize speed|balanced|size] [--target es2022] [--stats] [--json]
 */

import { existsSync, realpathSync, statSync } from "node:fs";
import { readdir, readFile, writeFile } from "node:fs/promises";
import { basename, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import type { AlloyKitTargetInput, OptimizePreset } from "@alloykit/core";
import { compileBundleAuto, type AlloycEngine } from "./native.js";

interface ParsedArgs {
  inputPath?: string;
  outputPath?: string;
  sourceMapPath?: string;
  autoSourceMap: boolean;
  emitSourceMap?: boolean;
  engine: AlloycEngine;
  frameworks: boolean;
  tsOptimize: boolean;
  autoFreeBuffers: boolean;
  autoFreeMinBytes?: number;
  minify: boolean;
  optimize: OptimizePreset;
  target?: AlloyKitTargetInput;
  esTarget: string;
  stats: boolean;
  json: boolean;
  help: boolean;
}

const HELP_TEXT = `alloyc — AlloyKit standalone post-bundle optimizing compiler

Usage:
  alloyc <input.js | wrangler-outdir> [options]

Wrangler workflow (zero Vite required):
  wrangler deploy --dry-run --outdir dist
  alloyc dist --target cloudflare-workerd-v8 --stats

Options:
  -o, --out <file>          Write optimized bundle to <file> (default: stdout)
  -m, --sourcemap [file]    Input Source Map V3 path (auto-detects <input>.map if present)
  --no-sourcemap            Do not load or emit a source map
  --no-minify               Skip final esbuild minification
  --no-frameworks           Skip framework AOT compilation & erasure (run @alloykit/ts only)
  --no-ts                   Skip plain-JS @alloykit/ts optimization pass
  --no-auto-free-buffers    Disable automatic ArrayBuffer transfer(0) reclamation
  --auto-free-min-bytes <n> Minimum buffer size for auto transfer(0) (default: 4096)
  --optimize <preset>       Optimization preset: speed | balanced | size (default: balanced)
  --engine <auto|rust|ts>   Compiler backend: auto (prefer native Rust alloyc), rust, or ts (default: auto)
  --target <triple>         AIR target triple (cloudflare-workerd-v8, oven-bun-jsc, mozilla-firefox-spidermonkey, generic-es-any)
  --es-target <es>          JS output syntax target (default: es2022)
  --stats                   Print size reduction & compile timing summary to stderr
  --json                    Print machine-readable JSON stats to stderr
  -h, --help                Show this help message
`;

export function parseCliArgs(argv: ReadonlyArray<string>): ParsedArgs {
  const out: ParsedArgs = {
    autoSourceMap: true,
    engine: "auto",
    frameworks: true,
    tsOptimize: true,
    autoFreeBuffers: true,
    minify: true,
    optimize: "balanced",
    esTarget: "es2022",
    stats: false,
    json: false,
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "-h" || arg === "--help") {
      out.help = true;
    } else if (arg === "-o" || arg === "--out") {
      const next = argv[++i];
      if (!next) throw new Error(`${arg} requires a file path`);
      out.outputPath = next;
    } else if (arg === "-m" || arg === "--sourcemap") {
      out.emitSourceMap = true;
      const next = argv[i + 1];
      if (next && !next.startsWith("-")) {
        out.sourceMapPath = next;
        i++;
      }
    } else if (arg === "--no-sourcemap") {
      out.autoSourceMap = false;
      out.emitSourceMap = false;
    } else if (arg === "--no-minify") {
      out.minify = false;
    } else if (arg === "--no-frameworks") {
      out.frameworks = false;
    } else if (arg === "--no-ts") {
      out.tsOptimize = false;
    } else if (arg === "--no-auto-free-buffers") {
      out.autoFreeBuffers = false;
    } else if (arg === "--auto-free-min-bytes") {
      const next = Number(argv[++i]);
      if (!Number.isFinite(next) || next < 0) {
        throw new Error("--auto-free-min-bytes requires a non-negative integer");
      }
      out.autoFreeMinBytes = next;
    } else if (arg === "--target" || arg === "--target-triple") {
      const next = argv[++i];
      if (!next) throw new Error(`${arg} requires an AIR target triple`);
      out.target = next as AlloyKitTargetInput;
    } else if (arg === "--optimize") {
      const next = argv[++i];
      if (next !== "speed" && next !== "balanced" && next !== "size") {
        throw new Error(`--optimize must be "speed", "balanced", or "size"`);
      }
      out.optimize = next;
    } else if (arg === "--engine") {
      const next = argv[++i];
      if (next !== "auto" && next !== "rust" && next !== "ts") {
        throw new Error(`--engine must be "auto", "rust", or "ts"`);
      }
      out.engine = next;
    } else if (arg === "--es-target") {
      const next = argv[++i];
      if (!next) throw new Error("--es-target requires a value (e.g. es2022)");
      out.esTarget = next;
    } else if (arg === "--stats") {
      out.stats = true;
    } else if (arg === "--json") {
      out.json = true;
    } else if (arg.startsWith("-")) {
      throw new Error(`Unknown option: ${arg}`);
    } else if (!out.inputPath) {
      out.inputPath = arg;
    } else {
      throw new Error(`Unexpected extra positional argument: ${arg}`);
    }
  }

  return out;
}

function fmtKB(bytes: number): string {
  return `${(bytes / 1024).toFixed(2)} KB`;
}

function fmtPct(before: number, after: number): string {
  if (before === 0) return "0.0%";
  const delta = ((after - before) / before) * 100;
  return `${delta <= 0 ? "" : "+"}${delta.toFixed(1)}%`;
}

export async function runCli(argv: ReadonlyArray<string>): Promise<number> {
  const args = parseCliArgs(argv);
  if (args.help || !args.inputPath) {
    process.stdout.write(HELP_TEXT);
    return args.help ? 0 : 1;
  }

  let absInput = resolve(args.inputPath);
  let implicitOutPath: string | undefined;

  // Support Wrangler dry-run output directories directly (`wrangler deploy --dry-run --outdir dist && alloyc dist`)
  if (existsSync(absInput) && statSync(absInput).isDirectory()) {
    const entries = await readdir(absInput);
    const jsFiles = entries.filter(
      (f) => /\.[cm]?js$/.test(f) && !f.endsWith(".opt.js") && !f.endsWith(".opt.mjs"),
    );
    if (jsFiles.length === 0) {
      throw new Error(`No .js/.mjs bundle found in directory: ${absInput}`);
    }
    const preferred =
      jsFiles.find((f) => f === "index.js" || f === "index.mjs") ??
      jsFiles.sort((a, b) => statSync(join(absInput, b)).size - statSync(join(absInput, a)).size)[0]!;
    absInput = join(absInput, preferred);
    if (!args.outputPath) implicitOutPath = absInput;
  }

  const inputCode = await readFile(absInput, "utf8");

  let inputMapJson: string | undefined;
  const candidateMapPath = args.sourceMapPath
    ? resolve(args.sourceMapPath)
    : args.autoSourceMap
      ? `${absInput}.map`
      : undefined;
  if (candidateMapPath && existsSync(candidateMapPath)) {
    inputMapJson = await readFile(candidateMapPath, "utf8");
  }

  const res = await compileBundleAuto(inputCode, {
    filePath: absInput,
    engine: args.engine,
    ...(inputMapJson !== undefined ? { sourceMap: inputMapJson } : {}),
    emitSourceMap: args.emitSourceMap ?? (args.engine !== "rust" && inputMapJson !== undefined),
    frameworks: args.frameworks,
    tsOptimize: args.tsOptimize,
    autoFreeBuffers: args.autoFreeBuffers,
    ...(args.autoFreeMinBytes !== undefined ? { autoFreeMinBytes: args.autoFreeMinBytes } : {}),
    ...(args.target !== undefined ? { target: args.target } : {}),
    optimize: args.optimize,
    minify: args.minify,
    esTarget: args.esTarget,
  });

  const effectiveOutputPath = args.outputPath ?? implicitOutPath;
  if (effectiveOutputPath) {
    const absOut = resolve(effectiveOutputPath);
    let finalCode = res.code;
    if (res.map) {
      const mapPath = `${absOut}.map`;
      await writeFile(mapPath, JSON.stringify(res.map), "utf8");
      finalCode = `${finalCode}\n//# sourceMappingURL=${basename(mapPath)}\n`;
    }
    await writeFile(absOut, finalCode, "utf8");
  } else {
    process.stdout.write(res.code);
  }

  if (args.json) {
    if (res.engine === "rust" && res.nativeStats) {
      process.stderr.write(JSON.stringify({ engine: "rust", stats: res.nativeStats }, null, 2) + "\n");
    } else if (res.tsResult) {
      process.stderr.write(
        JSON.stringify({ engine: "ts", stats: res.tsResult.stats, timings: res.tsResult.timings }, null, 2) + "\n",
      );
    }
  } else if (args.stats) {
    if (res.engine === "rust" && res.nativeStats) {
      const ns = res.nativeStats;
      const lines = [
        `alloyc(rs) ${basename(absInput)} -> ${effectiveOutputPath ? basename(effectiveOutputPath) : "stdout"} [${ns.target}] (${ns.total_ms} ms)`,
        `  size   : ${fmtKB(ns.input_bytes)} -> ${fmtKB(ns.output_bytes)} (${fmtPct(ns.input_bytes, ns.output_bytes)})`,
        `  passes : adapters=${ns.adapter_sites}, erased=[${ns.erased_packages.join(", ")}] (${ns.deleted_library_statements} stmts), const_fold=${ns.const_fold_sites}`,
      ];
      process.stderr.write(lines.join("\n") + "\n");
    } else if (res.tsResult) {
      const s = res.tsResult.stats;
      const t = res.tsResult.timings;
      const lines = [
        `alloyc ${basename(absInput)} -> ${effectiveOutputPath ? basename(effectiveOutputPath) : "stdout"} [${res.tsResult.targetProfile.triple}] (${t.totalMs} ms)`,
        `  size   : ${fmtKB(s.inputBytes)} -> ${fmtKB(s.outputBytes)} (${fmtPct(s.inputBytes, s.outputBytes)}) | gzip: ${fmtKB(s.inputGzipBytes)} -> ${fmtKB(s.outputGzipBytes)} (${fmtPct(s.inputGzipBytes, s.outputGzipBytes)})`,
        `  aot    : schemas=${s.schemasCompiled}, hono=${s.honoAppsCompiled}, trpc=${s.trpcRoutersCompiled}, xstate=${s.xstateMachinesCompiled}/${s.xstateActorsCompiled}, ts=${s.tsSitesCompiled}`,
        `  erased : ${s.erasedPackages.length > 0 ? s.erasedPackages.join(", ") : "(none)"} (${s.deletedLibraryStatements} statements)`,
      ];
      process.stderr.write(lines.join("\n") + "\n");
    }
  }

  return 0;
}

const isDirectRun =
  (import.meta as { main?: boolean }).main === true ||
  (Boolean(process.argv[1]) &&
    (() => {
      try {
        return pathToFileURL(realpathSync(process.argv[1]!)).href === import.meta.url;
      } catch {
        return false;
      }
    })());

if (isDirectRun) {
  runCli(process.argv.slice(2))
    .then((code) => {
      if (code !== 0) process.exit(code);
    })
    .catch((err: unknown) => {
      process.stderr.write(`alloyc: ${err instanceof Error ? err.message : String(err)}\n`);
      process.exit(1);
    });
}
