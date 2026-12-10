/**
 * Drop-in Bun.build plugin for AlloyKit.
 * Optimizes plain TypeScript by default (@alloykit/ts) and runs specialized adapters
 * (@alloykit/effect, @alloykit/hono, plus any user-supplied adapters).
 */

import { readFile } from "node:fs/promises";
import type { BunPlugin } from "bun";
import { runAlloyKitAdapters, type AlloyKitAdapter } from "@alloykit/core";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";
import { transformHonoSource } from "@alloykit/hono";
import { transformTsSource } from "@alloykit/ts/compiler";

export interface AlloyKitBunOptions extends EffectTransformOptions {
  /** File path filter (default: /\.[cm]?[jt]sx?$/). */
  readonly filter?: RegExp;
  /** Override @alloykit/hono/runtime import path. */
  readonly honoRuntimeModule?: string;
  /** General-purpose TypeScript optimizations (default: true). */
  readonly ts?: boolean;
  /** Additional custom AlloyKit adapters to run in the pipeline. */
  readonly adapters?: ReadonlyArray<AlloyKitAdapter>;
}

export function alloykitBun(options: AlloyKitBunOptions = {}): BunPlugin {
  const filter = options.filter ?? /\.[cm]?[jt]sx?$/;

  return {
    name: "alloykit",
    setup(build) {
      build.onLoad({ filter }, async (args) => {
        if (args.path.includes("node_modules")) return undefined;
        let current = await readFile(args.path, "utf8");
        let changed = false;

        const effRes = await transformEffectSource(current, args.path, options);
        if (effRes) {
          current = effRes.code;
          changed = true;
        }

        const honoRes = transformHonoSource(current, args.path, {
          ...(options.honoRuntimeModule ? { runtimeModule: options.honoRuntimeModule } : {}),
          ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
          ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
        });
        if (honoRes) {
          current = honoRes.code;
          changed = true;
        }

        if (options.adapters && options.adapters.length > 0) {
          const customRes = await runAlloyKitAdapters(current, args.path, options.adapters, {
            ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
          });
          if (customRes !== null) {
            current = customRes;
            changed = true;
          }
        }

        if (options.ts !== false) {
          const tsRes = await transformTsSource(current, args.path, {
            ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
            ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
          });
          if (tsRes) {
            current = tsRes.code;
            changed = true;
          }
        }

        if (!changed) return undefined;

        const loader = args.path.endsWith(".tsx")
          ? "tsx"
          : args.path.endsWith(".jsx")
            ? "jsx"
            : args.path.endsWith(".ts") || args.path.endsWith(".mts") || args.path.endsWith(".cts")
              ? "ts"
              : "js";

        return { contents: current, loader };
      });
    },
  };
}

export default alloykitBun;
