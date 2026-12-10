/**
 * Drop-in Bun.build plugin for AlloyKit.
 */

import { readFile } from "node:fs/promises";
import type { BunPlugin } from "bun";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";

export interface AlloyKitBunOptions extends EffectTransformOptions {
  readonly filter?: RegExp;
}

export function alloykitBun(options: AlloyKitBunOptions = {}): BunPlugin {
  const filter = options.filter ?? /\.[cm]?[jt]sx?$/;

  return {
    name: "alloykit",
    setup(build) {
      build.onLoad({ filter }, async (args) => {
        if (args.path.includes("node_modules")) return undefined;
        const source = await readFile(args.path, "utf8");
        const result = await transformEffectSource(source, args.path, options);
        if (!result) return undefined;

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

export default alloykitBun;
