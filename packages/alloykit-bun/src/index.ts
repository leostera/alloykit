/**
 * Drop-in Bun.build plugin for AlloyKit powered by native Rust `alloyc`.
 *
 * Performs zero per-file transforms; hooks Bun.build's `onEnd` at the end of the build
 * and compiles emitted JS bundles in one whole-program pass via `@alloykit/alloyc`.
 */

import { existsSync } from "node:fs";
import { readFile, writeFile } from "node:fs/promises";
import type { BunPlugin } from "bun";
import {
  compileBundle,
  forwardNativeDiagnostics,
  type AlloyKitDiagnostic,
  type AlloyKitTargetInput,
  type CompileBundleOptions,
} from "@alloykit/alloyc";

export interface AlloyKitBunOptions
  extends Omit<CompileBundleOptions, "filePath" | "sourceMap" | "target"> {
  /** Target triple or short alias (defaults to `"oven-bun-jsc"`). */
  readonly target?: AlloyKitTargetInput;
  /** Chain Source Map V3 into Bun.build's `.js.map` when present (default: true). */
  readonly sourcemap?: boolean;
  /** Throw on compilation errors instead of falling back (default: "fallback"). */
  readonly onUnsupported?: "fallback" | "error";
  /** Diagnostic hook invoked per compiled/fallback/warning site emitted by `alloyc`. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
}

export function alloykitBun(options: AlloyKitBunOptions = {}): BunPlugin {
  const emitMap = options.sourcemap !== false;

  return {
    name: "alloykit",
    setup(build) {
      const buildWithOnEnd = build as unknown as {
        onEnd?: (
          cb: (result: {
            outputs?: ReadonlyArray<{ path: string; kind?: string }>;
            success?: boolean;
          }) => Promise<void> | void,
        ) => void;
      };

      if (typeof buildWithOnEnd.onEnd === "function") {
        buildWithOnEnd.onEnd(async (result) => {
          if (result.success === false || !result.outputs) return;
          for (const artifact of result.outputs) {
            if (artifact.kind && artifact.kind !== "entry-point" && artifact.kind !== "chunk") continue;
            if (!/\.[cm]?js$/.test(artifact.path) || !existsSync(artifact.path)) continue;

            const mapPath = `${artifact.path}.map`;
            const hasMap = existsSync(mapPath);
            const code = await readFile(artifact.path, "utf8");
            const inputMap = hasMap ? await readFile(mapPath, "utf8") : undefined;

            try {
              const res = await compileBundle(code, {
                filePath: artifact.path,
                ...(inputMap !== undefined ? { sourceMap: inputMap } : {}),
                target: options.target ?? "oven-bun-jsc",
                ...(options.binaryPath !== undefined ? { binaryPath: options.binaryPath } : {}),
                ...(options.nativeBinary !== undefined ? { nativeBinary: options.nativeBinary } : {}),
                ...(options.addonPath !== undefined ? { addonPath: options.addonPath } : {}),
                ...(options.nativeAddon !== undefined ? { nativeAddon: options.nativeAddon } : {}),
                minify: options.minify ?? true,
                frameworks: options.frameworks ?? true,
                tsOptimize: options.tsOptimize ?? true,
                emitSourceMap: options.emitSourceMap ?? (emitMap && inputMap !== undefined),
              });
              await writeFile(artifact.path, res.code, "utf8");
              if (res.map && hasMap) {
                await writeFile(mapPath, JSON.stringify(res.map), "utf8");
              }
              forwardNativeDiagnostics(res, artifact.path, options.onDiagnostic);
            } catch (err) {
              if (options.onUnsupported === "error") throw err;
              options.onDiagnostic?.({
                adapter: "alloyc",
                filePath: artifact.path,
                kind: "fallback",
                site: "alloykit:bun",
                reason: err instanceof Error ? err.message : String(err),
              });
            }
          }
        });
      }
    },
  };
}

export const alloykit = alloykitBun;
export const alloykitBunPostBundle = alloykitBun;
export default alloykit;
