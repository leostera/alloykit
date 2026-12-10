/**
 * Drop-in esbuild plugin for AlloyKit (@alloykit/effect).
 */

import { readFile } from "node:fs/promises";
import type { Plugin } from "esbuild";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";

export interface AlloyKitEsbuildOptions extends EffectTransformOptions {
  /** File path filter (default: /\.[cm]?[jt]sx?$/). */
  readonly filter?: RegExp;
}

export function alloykitEsbuild(options: AlloyKitEsbuildOptions = {}): Plugin {
  const filter = options.filter ?? /\.[cm]?[jt]sx?$/;

  return {
    name: "alloykit",
    setup(build) {
      build.onLoad({ filter }, async (args) => {
        if (args.path.includes("node_modules")) return null;
        const source = await readFile(args.path, "utf8");
        const result = await transformEffectSource(source, args.path, options);
        if (!result) return null;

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
