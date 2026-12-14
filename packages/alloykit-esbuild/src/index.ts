/**
 * Drop-in esbuild plugin for AlloyKit powered by native Rust `alloyc`.
 *
 * Performs zero per-file transforms; hooks esbuild's `onEnd` at the end of the build
 * and compiles emitted JS bundles in one whole-program pass via `@alloykit/alloyc`.
 * Works with both `write: false` (`result.outputFiles`) and `write: true` (`outfile`/`outdir`).
 */

import { existsSync } from "node:fs";
import { readdir, readFile, writeFile } from "node:fs/promises";
import { basename, join, resolve } from "node:path";
import type { Plugin } from "esbuild";
import {
  compileBundle,
  forwardNativeDiagnostics,
  type AlloyKitDiagnostic,
  type AlloyKitTargetInput,
  type CompileBundleOptions,
} from "@alloykit/alloyc";

export interface AlloyKitEsbuildOptions
  extends Omit<CompileBundleOptions, "filePath" | "sourceMap" | "target"> {
  /** Target triple or short alias (e.g. "cloudflare-workerd-v8", "nodejs-node-v8"). */
  readonly target?: AlloyKitTargetInput;
  /** Chain Source Map V3 into esbuild's `.js.map` (default: auto-enabled when esbuild `sourcemap` is truthy). */
  readonly sourcemap?: boolean;
  /** Throw on compilation errors instead of falling back (default: "fallback"). */
  readonly onUnsupported?: "fallback" | "error";
  /** Diagnostic hook invoked per compiled/fallback/warning site emitted by `alloyc`. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
}

async function collectJsFilesInDir(dir: string): Promise<string[]> {
  const out: string[] = [];
  const entries = await readdir(dir, { withFileTypes: true });
  for (const entry of entries) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...(await collectJsFilesInDir(full)));
    } else if (entry.isFile() && /\.[cm]?js$/.test(entry.name)) {
      out.push(full);
    }
  }
  return out;
}

export function alloykitEsbuild(options: AlloyKitEsbuildOptions = {}): Plugin {
  return {
    name: "alloykit",
    setup(build) {
      const emitMap = options.sourcemap ?? Boolean(build.initialOptions.sourcemap);
      const enc = new TextEncoder();
      // Audit #17 (`esbuild/index.ts`): enable esbuild metafile when writing to disk so
      // `onEnd` only compiles files produced by THIS build and never touches stale `.js` files.
      if (build.initialOptions.write !== false && build.initialOptions.metafile === undefined) {
        build.initialOptions.metafile = true;
      }

      build.onEnd(async (result) => {
        if (result.errors.length > 0) return;

        // 1. In-memory builds (`write: false`): rewrite `result.outputFiles` in-place
        if (result.outputFiles && result.outputFiles.length > 0) {
          const byPath = new Map(result.outputFiles.map((f) => [f.path, f]));
          for (const file of result.outputFiles) {
            const isStdout = file.path === "<stdout>";
            if (!isStdout && !/\.[cm]?js$/.test(file.path)) continue;
            const logicalPath = isStdout ? "bundle.mjs" : file.path;
            const mapFile = byPath.get(`${file.path}.map`);
            const inputMap = mapFile?.text;
            try {
              const res = await compileBundle(file.text, {
                filePath: logicalPath,
                ...(inputMap !== undefined ? { sourceMap: inputMap } : {}),
                ...(options.target !== undefined ? { target: options.target } : {}),
                ...(options.optimize !== undefined ? { optimize: options.optimize } : {}),
                ...(options.binaryPath !== undefined ? { binaryPath: options.binaryPath } : {}),
                ...(options.nativeBinary !== undefined ? { nativeBinary: options.nativeBinary } : {}),
                ...(options.addonPath !== undefined ? { addonPath: options.addonPath } : {}),
                ...(options.nativeAddon !== undefined ? { nativeAddon: options.nativeAddon } : {}),
                minify: options.minify ?? true,
                frameworks: options.frameworks ?? true,
                tsOptimize: options.tsOptimize ?? true,
                emitSourceMap: options.emitSourceMap ?? (emitMap && inputMap !== undefined),
              });
              let outCode = res.code.replace(/\n?\/\/# sourceMappingURL=[^\n]*\n?$/u, "");
              if (res.map && mapFile) {
                if (!isStdout) {
                  outCode = `${outCode}\n//# sourceMappingURL=${basename(mapFile.path)}\n`;
                }
                const mapJson = JSON.stringify(res.map);
                mapFile.contents = enc.encode(mapJson);
                Object.defineProperty(mapFile, "text", {
                  value: mapJson,
                  configurable: true,
                  enumerable: true,
                });
              }
              file.contents = enc.encode(outCode);
              Object.defineProperty(file, "text", {
                value: outCode,
                configurable: true,
                enumerable: true,
              });
              forwardNativeDiagnostics(res, file.path, options.onDiagnostic);
            } catch (err) {
              if (options.onUnsupported === "error") throw err;
              options.onDiagnostic?.({
                adapter: "alloyc",
                filePath: file.path,
                kind: "fallback",
                site: "alloykit:esbuild",
                reason: err instanceof Error ? err.message : String(err),
              });
            }
          }
          return;
        }

        // 2. On-disk builds (`write: true`, esbuild default)
        if (build.initialOptions.write === false) return;
        const absWorkingDir = build.initialOptions.absWorkingDir ?? process.cwd();
        const jsTargets = new Set<string>();
        if (result.metafile?.outputs) {
          for (const outRel of Object.keys(result.metafile.outputs)) {
            if (/\.[cm]?js$/.test(outRel)) {
              jsTargets.add(resolve(absWorkingDir, outRel));
            }
          }
        } else if (build.initialOptions.outfile) {
          const p = resolve(absWorkingDir, build.initialOptions.outfile);
          if (/\.[cm]?js$/.test(p) && existsSync(p)) jsTargets.add(p);
        } else if (build.initialOptions.outdir) {
          const outDir = resolve(absWorkingDir, build.initialOptions.outdir);
          if (existsSync(outDir)) {
            for (const p of await collectJsFilesInDir(outDir)) {
              jsTargets.add(p);
            }
          }
        }

        for (const jsPath of jsTargets) {
          const mapPath = `${jsPath}.map`;
          const hasMap = existsSync(mapPath);
          const code = await readFile(jsPath, "utf8");
          const inputMap = hasMap ? await readFile(mapPath, "utf8") : undefined;
          try {
            const res = await compileBundle(code, {
              filePath: jsPath,
              ...(inputMap !== undefined ? { sourceMap: inputMap } : {}),
              ...(options.target !== undefined ? { target: options.target } : {}),
              ...(options.optimize !== undefined ? { optimize: options.optimize } : {}),
              ...(options.binaryPath !== undefined ? { binaryPath: options.binaryPath } : {}),
              ...(options.nativeBinary !== undefined ? { nativeBinary: options.nativeBinary } : {}),
              ...(options.addonPath !== undefined ? { addonPath: options.addonPath } : {}),
              ...(options.nativeAddon !== undefined ? { nativeAddon: options.nativeAddon } : {}),
              minify: options.minify ?? true,
              frameworks: options.frameworks ?? true,
              tsOptimize: options.tsOptimize ?? true,
              emitSourceMap: options.emitSourceMap ?? (emitMap && inputMap !== undefined),
            });
            let outCode = res.code.replace(/\n?\/\/# sourceMappingURL=[^\n]*\n?$/u, "");
            if (res.map && hasMap) {
              outCode = `${outCode}\n//# sourceMappingURL=${basename(mapPath)}\n`;
              await writeFile(mapPath, JSON.stringify(res.map), "utf8");
            }
            await writeFile(jsPath, outCode, "utf8");
            forwardNativeDiagnostics(res, jsPath, options.onDiagnostic);
          } catch (err) {
            if (options.onUnsupported === "error") throw err;
            options.onDiagnostic?.({
              adapter: "alloyc",
              filePath: jsPath,
              kind: "fallback",
              site: "alloykit:esbuild",
              reason: err instanceof Error ? err.message : String(err),
            });
          }
        }
      });
    },
  };
}

export const alloykit = alloykitEsbuild;
export const alloykitEsbuildPostBundle = alloykitEsbuild;
export default alloykit;
