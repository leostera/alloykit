/**
 * Drop-in Bun.build plugin for AlloyKit (@alloykit/effect + @alloykit/hono).
 */

import { readFile } from "node:fs/promises";
import type { BunPlugin } from "bun";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";
import { transformHonoSource } from "@alloykit/hono";

export interface AlloyKitBunOptions extends EffectTransformOptions {
  /** File path filter (default: /\.[cm]?[jt]sx?$/). */
  readonly filter?: RegExp;
  /** Override @alloykit/hono/runtime import path. */
  readonly honoRuntimeModule?: string;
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
