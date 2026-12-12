/**
 * Drop-in Vite plugin for AlloyKit powered by native Rust `alloyc`.
 *
 * Performs zero per-file transforms; hooks `generateBundle` at the end of the build
 * and compiles emitted JS bundles in one whole-program pass via `@alloykit/alloyc`
 * (in-process N-API addon `alloyc.node` preferred, else bundled native CLI binary).
 */

import type { Plugin } from "vite";
import {
  compileBundle,
  forwardNativeDiagnostics,
  type AlloyKitDiagnostic,
  type AlloyKitTargetInput,
  type CompileBundleOptions,
} from "@alloykit/alloyc";

export interface AlloyKitViteOptions
  extends Omit<CompileBundleOptions, "filePath" | "sourceMap" | "target"> {
  /** Target triple or short alias (e.g. "cloudflare-workerd-v8", "google-chromium-v8"). */
  readonly target?: AlloyKitTargetInput;
  /** Emit chained Source Map V3 when Vite emits source maps (default: true). */
  readonly sourcemap?: boolean;
  /** Only optimize entry chunks (default: true). Set false to optimize all JS chunks. */
  readonly entryOnly?: boolean;
  /** Restrict Vite Environment API execution to specific environments (e.g. ["ssr", "worker"]). */
  readonly environments?: ReadonlyArray<string>;
  /** Throw on compilation errors instead of falling back (default: "fallback"). */
  readonly onUnsupported?: "fallback" | "error";
  /** Diagnostic hook invoked per compiled/fallback/warning site emitted by `alloyc`. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
}

export function alloykit(options: AlloyKitViteOptions = {}): Plugin {
  const entryOnly = options.entryOnly ?? true;
  const emitMap = options.sourcemap !== false;

  return {
    name: "alloykit",
    apply: "build",
    applyToEnvironment(env: { name: string }) {
      if (!options.environments || options.environments.length === 0) return true;
      return options.environments.includes(env.name);
    },
    async generateBundle(
      _outputOptions: unknown,
      bundle: Record<
        string,
        { type: string; isEntry?: boolean; code?: string; map?: unknown; source?: string | Uint8Array }
      >,
    ) {
      for (const [fileName, item] of Object.entries(bundle)) {
        if (item.type !== "chunk" || typeof item.code !== "string") continue;
        if (entryOnly && !item.isEntry) continue;
        if (!/\.[cm]?js$/.test(fileName)) continue;

        const mapFileName = `${fileName}.map`;
        const mapAsset = bundle[mapFileName];
        let inputMap: string | undefined;
        if (mapAsset && mapAsset.type === "asset" && typeof mapAsset.source === "string") {
          inputMap = mapAsset.source;
        } else if (item.map && typeof item.map === "object") {
          inputMap = JSON.stringify(item.map);
        }

        try {
          const res = await compileBundle(item.code, {
            filePath: fileName,
            ...(inputMap !== undefined ? { sourceMap: inputMap } : {}),
            ...(options.target !== undefined ? { target: options.target } : {}),
            ...(options.binaryPath !== undefined ? { binaryPath: options.binaryPath } : {}),
            ...(options.nativeBinary !== undefined ? { nativeBinary: options.nativeBinary } : {}),
            ...(options.addonPath !== undefined ? { addonPath: options.addonPath } : {}),
            ...(options.nativeAddon !== undefined ? { nativeAddon: options.nativeAddon } : {}),
            minify: options.minify ?? true,
            frameworks: options.frameworks ?? true,
            tsOptimize: options.tsOptimize ?? true,
            emitSourceMap: options.emitSourceMap ?? (emitMap && inputMap !== undefined),
          });
          item.code = res.code;
          if (res.map && mapAsset && mapAsset.type === "asset") {
            mapAsset.source = JSON.stringify(res.map);
          }
          forwardNativeDiagnostics(res, fileName, options.onDiagnostic);
        } catch (err) {
          if (options.onUnsupported === "error") throw err;
          options.onDiagnostic?.({
            adapter: "alloyc",
            filePath: fileName,
            kind: "fallback",
            site: "alloykit:vite",
            reason: err instanceof Error ? err.message : String(err),
          });
        }
      }
    },
  };
}

export const alloykitVite = alloykit;
export const alloykitVitePostBundle = alloykit;
export default alloykit;
