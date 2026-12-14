/**
 * Drop-in esbuild plugin for AlloyKit powered by native Rust `alloyc`.
 *
 * Performs zero per-file transforms; hooks esbuild's `onEnd` at the end of the build
 * and compiles emitted JS bundles in one whole-program pass via `@alloykit/alloyc`.
 * Works with both `write: false` (`result.outputFiles`) and `write: true` (`outfile`/`outdir`).
 */

import { readFile, realpath, unlink, writeFile } from "node:fs/promises";
import { basename, resolve } from "node:path";
import type { Plugin } from "esbuild";
import {
  compileBundle,
  decodeInlineSourceMap,
  forwardNativeDiagnostics,
  inlineSourceMapUrl,
  splitSourceMapComment,
  type AlloyKitDiagnostic,
  type AlloyKitTargetInput,
  type CompileBundleOptions,
} from "@alloykit/alloyc";

export interface AlloyKitEsbuildOptions
  extends Omit<CompileBundleOptions, "filePath" | "sourceMap" | "target"> {
  /** Target triple or short alias (e.g. "cloudflare-workerd-v8", "nodejs-node-v8"). */
  readonly target?: AlloyKitTargetInput;
  /** Preserve esbuild's source map delivery mode. Set false to omit JS maps after compilation. */
  readonly sourcemap?: boolean;
  /** Throw on compilation errors instead of falling back (default: "fallback"). */
  readonly onUnsupported?: "fallback" | "error";
  /** Diagnostic hook invoked per compiled/fallback/warning site emitted by `alloyc`. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
}

export function alloykitEsbuild(options: AlloyKitEsbuildOptions = {}): Plugin {
  const { sourcemap, onDiagnostic, onUnsupported, ...native } = options;
  const emitMap = native.emitSourceMap ?? sourcemap ?? true;

  return {
    name: "alloykit",
    setup(build) {
      const initial = build.initialOptions;
      const enc = new TextEncoder();
      // Only process files esbuild emitted in this build. A previous linked build
      // can leave a sibling .map even after switching to inline or disabling maps.
      const disk = initial.write !== false && Boolean(initial.outfile || initial.outdir);
      const hideMetafile = disk && initial.metafile !== true;
      if (disk) initial.metafile = true;

      build.onEnd(async (result) => {
        const metadata = result.metafile?.outputs;
        if (hideMetafile) result.metafile = undefined;
        if (result.errors.length > 0 || (!result.outputFiles && !disk)) return;

        // esbuild resolves the working directory through symlinks (e.g. /var on macOS).
        const cwd = metadata && initial.absWorkingDir ? await realpath(initial.absWorkingDir) : process.cwd();
        const names = new Map(Object.keys(metadata ?? {}).map((name) => [resolve(cwd, name), name]));
        const memory = result.outputFiles && new Map(result.outputFiles.map((f) => [f.path, f]));
        const outputs = memory ?? names;
        const read = (path: string) => memory ? memory.get(path)!.text : readFile(path, "utf8");
        const write = async (path: string, text: string) => {
          // esbuild's OutputFile.text getter follows contents.
          if (memory) memory.get(path)!.contents = enc.encode(text);
          else await writeFile(path, text, "utf8");
          const name = names.get(path);
          if (name && metadata?.[name]) metadata[name].bytes = Buffer.byteLength(text);
        };

        for (const path of outputs.keys()) {
          const stdout = path === "<stdout>";
          if (!stdout && !/\.[cm]?js$/.test(path)) continue;
          const filePath = stdout ? "bundle.mjs" : path;
          const mapPath = `${path}.map`;
          // For sourcemap:true esbuild embeds the map on stdout and links it otherwise.
          const mode = initial.sourcemap === true ? (stdout ? "inline" : "linked") : initial.sourcemap;
          const sidecar = mode && mode !== "inline" && outputs.has(mapPath);
          try {
            const { code, url } = splitSourceMapComment(await read(path));
            let inputMap: string | undefined;
            if (sidecar) inputMap = await read(mapPath);
            if (mode === "inline" && url) inputMap = decodeInlineSourceMap(url);
            if (mode && inputMap === undefined) {
              throw new Error(`Missing esbuild source map for ${path}`);
            }

            const res = await compileBundle(code, {
              ...native,
              filePath,
              ...(inputMap !== undefined ? { sourceMap: inputMap } : {}),
              emitSourceMap: emitMap && inputMap !== undefined,
            });
            let outCode = splitSourceMapComment(res.code).code;
            if (mode && emitMap) {
              if (!res.map) throw new Error(`Missing alloyc source map for ${path}`);
              const json = JSON.stringify({ ...res.map, file: basename(filePath) });
              // external has a sidecar with no directive. both has a sidecar
              // and embeds the same JSON so the JS file can stand alone.
              if (mode !== "external") {
                const link = mode === "linked"
                  ? url ?? encodeURIComponent(basename(mapPath))
                  : inlineSourceMapUrl(json);
                outCode = `${outCode.trimEnd()}\n//# sourceMappingURL=${link}\n`;
              }
              if (sidecar) await write(mapPath, json);
            } else if (sidecar) {
              // We still supplied the input map for framework provenance.
              if (memory) memory.delete(mapPath);
              else await unlink(mapPath);
              const name = names.get(mapPath);
              if (name && metadata) delete metadata[name];
            }
            await write(path, outCode);
            forwardNativeDiagnostics(res, path, onDiagnostic);
          } catch (err) {
            if (onUnsupported === "error") throw err;
            onDiagnostic?.({
              adapter: "alloyc",
              filePath: path,
              kind: "fallback",
              site: "alloykit:esbuild",
              reason: err instanceof Error ? err.message : String(err),
            });
          }
        }
        if (memory && memory.size !== result.outputFiles?.length) {
          result.outputFiles = [...memory.values()];
        }
      });
    },
  };
}

export const alloykit = alloykitEsbuild;
export const alloykitEsbuildPostBundle = alloykitEsbuild;
export default alloykit;
