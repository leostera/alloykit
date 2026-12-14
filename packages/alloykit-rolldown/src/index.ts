/**
 * Drop-in post-bundle Rolldown (and Rollup-compatible) plugin for AlloyKit
 * powered by native Rust `alloyc`.
 */

import {
  compileBundlerChunk,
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
  sourcemapFileName?: string | null;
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

    async generateBundle(outputOptions, bundle) {
      for (const [fileName, item] of Object.entries(bundle)) {
        if (item.type !== "chunk") continue;
        if (entryOnly && item.isEntry === false) continue;
        if (!/\.[cm]?js$/.test(fileName)) continue;

        try {
          const res = await compileBundlerChunk(fileName, item, bundle, outputOptions, options);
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
