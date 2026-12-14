/**
 * Drop-in post-bundle Rolldown (and Rollup-compatible) plugin for AlloyKit
 * powered by native Rust `alloyc`.
 */

import {
  compileBundle,
  forwardNativeDiagnostics,
  type AlloyKitDiagnostic,
  type AlloyKitTargetInput,
  type CompileBundleOptions,
} from "@alloykit/alloyc";

export interface AlloyKitRolldownOptions
  extends Omit<CompileBundleOptions, "filePath" | "sourceMap" | "target"> {
  /** Target triple or short alias (e.g. "cloudflare-workerd-v8", "nodejs-node-v8"). */
  readonly target?: AlloyKitTargetInput;
  /** Only optimize entry chunks (default: true). Set false to optimize all JS chunks. */
  readonly entryOnly?: boolean;
  /** Throw on compilation errors instead of falling back (default: "fallback"). */
  readonly onUnsupported?: "fallback" | "error";
  /** Diagnostic hook invoked per compiled/fallback/warning site emitted by `alloyc`. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
}

export interface RolldownOutputChunkLike {
  type: "chunk";
  isEntry?: boolean;
  code: string;
  map?: unknown;
}

export interface RolldownOutputAssetLike {
  type: "asset";
  source: string | Uint8Array;
}

export interface AlloyKitRolldownPlugin {
  readonly name: "alloykit-rolldown";
  generateBundle(
    outputOptions: unknown,
    bundle: Record<string, RolldownOutputChunkLike | RolldownOutputAssetLike>,
  ): Promise<void>;
}

export function alloykitRolldown(options: AlloyKitRolldownOptions = {}): AlloyKitRolldownPlugin {
  const entryOnly = options.entryOnly ?? true;

  return {
    name: "alloykit-rolldown",

    async generateBundle(_outputOptions, bundle) {
      for (const [fileName, item] of Object.entries(bundle)) {
        if (item.type !== "chunk") continue;
        if (entryOnly && item.isEntry === false) continue;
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
            ...(options.emitSourceMap !== undefined ? { emitSourceMap: options.emitSourceMap } : {}),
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
            site: "alloykit:rolldown",
            reason: err instanceof Error ? err.message : String(err),
          });
        }
      }
    },
  };
}

export const alloykit = alloykitRolldown;
export default alloykit;
