/**
 * Drop-in esbuild plugin for AlloyKit (@alloykit/effect).
 */

import { readFile } from "node:fs/promises";
import type { Plugin } from "esbuild";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";
import { transformHonoSource } from "@alloykit/hono";

export interface AlloyKitEsbuildOptions extends EffectTransformOptions {
  /** File path filter (default: /\.[cm]?[jt]sx?$/). */
  readonly filter?: RegExp;
  /** Override @alloykit/hono/runtime import path. */
  readonly honoRuntimeModule?: string;
}

export function alloykitEsbuild(options: AlloyKitEsbuildOptions = {}): Plugin {
  const filter = options.filter ?? /\.[cm]?[jt]sx?$/;

  return {
    name: "alloykit",
    setup(build) {
      build.onLoad({ filter }, async (args) => {
        if (args.path.includes("node_modules")) return null;
        let current = await readFile(args.path, "utf8");
        let changed = false;

        // Pass 1: @alloykit/effect (erases Effect + Schema inside route handlers first!)
        const effRes = await transformEffectSource(current, args.path, options);
        if (effRes) {
          current = effRes.code;
          changed = true;
        }

        // Pass 2: @alloykit/hono (lowers static Hono router + scalarizes Context around compiled handlers!)
        const honoRes = transformHonoSource(current, args.path, {
          ...(options.honoRuntimeModule ? { runtimeModule: options.honoRuntimeModule } : {}),
          ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
          ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
        });
        if (honoRes) {
          current = honoRes.code;
          changed = true;
        }

        if (!changed) return null;
        const result = { code: current };

        const loader = args.path.endsWith(".tsx")
          ? "tsx"
          : args.path.endsWith(".jsx")
            ? "jsx"
            : args.path.endsWith(".ts") || args.path.endsWith(".mts") || args.path.endsWith(".cts")
              ? "ts"
              : "js";

        return { contents: result.code, loader };
      });
    },
  };
}

export default alloykitEsbuild;
