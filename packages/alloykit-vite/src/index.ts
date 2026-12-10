/**
 * Drop-in Vite plugin for AlloyKit (compatible with @cloudflare/vite-plugin and Vite 6/7/8).
 * By default activates only in production builds (`apply: "build"`) so dev/tests keep native diagnostics.
 */

import type { Plugin } from "vite";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";

export interface AlloyKitViteOptions extends EffectTransformOptions {
  /** Also compile during `vite dev` (default: false). */
  readonly dev?: boolean;
  /** File filter (default: /\.[cm]?[jt]sx?$/). */
  readonly include?: RegExp;
}

export function alloykit(options: AlloyKitViteOptions = {}): Plugin {
  const include = options.include ?? /\.[cm]?[jt]sx?$/;

  return {
    name: "alloykit",
    enforce: "pre",
    ...(options.dev ? {} : { apply: "build" as const }),

    async transform(code, id) {
      const qIdx = id.indexOf("?");
      const cleanId = qIdx === -1 ? id : id.slice(0, qIdx);
      if (!include.test(cleanId) || cleanId.includes("node_modules")) return null;

      const result = await transformEffectSource(code, cleanId, options);
      if (!result) return null;
      return { code: result.code, map: null };
    },
  };
}

export const alloykitVite = alloykit;
export default alloykit;
