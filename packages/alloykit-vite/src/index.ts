/**
 * Drop-in Vite plugin for AlloyKit (compatible with @cloudflare/vite-plugin and Vite 6/7/8).
 * Runs Effect -> Schema -> Drizzle -> XState -> tRPC -> Hono -> custom adapters -> default @alloykit/ts.
 */

import type { Plugin } from "vite";
import { runAlloyKitAdapters, type AlloyKitAdapter } from "@alloykit/core";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";
import { transformSchemaSource } from "@alloykit/schema";
import { transformDrizzleSource } from "@alloykit/drizzle";
import { transformXStateSource } from "@alloykit/xstate";
import { transformTrpcSource } from "@alloykit/trpc";
import { transformHonoSource } from "@alloykit/hono";
import { transformTsSource } from "@alloykit/ts/compiler";

export interface AlloyKitViteOptions extends EffectTransformOptions {
  /** Also compile during `vite dev` (default: false). */
  readonly dev?: boolean;
  /** File filter (default: /\.[cm]?[jt]sx?$/). */
  readonly include?: RegExp;
  readonly honoRuntimeModule?: string;
  readonly schemaRuntimeModule?: string;
  readonly drizzleRuntimeModule?: string;
  readonly xstateRuntimeModule?: string;
  readonly trpcRuntimeModule?: string;
  /** General-purpose TypeScript optimizations (default: true). */
  readonly ts?: boolean;
  /** Additional custom AlloyKit adapters to run in the pipeline. */
  readonly adapters?: ReadonlyArray<AlloyKitAdapter>;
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

      let current = code;
      let changed = false;

      const baseOpts = {
        ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
        ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
      };

      const effRes = await transformEffectSource(current, cleanId, options);
      if (effRes) { current = effRes.code; changed = true; }

      const schemaRes = await transformSchemaSource(current, cleanId, {
        ...baseOpts,
        ...(options.schemaRuntimeModule ? { runtimeModule: options.schemaRuntimeModule } : {}),
      });
      if (schemaRes) { current = schemaRes.code; changed = true; }

      const drizzleRes = transformDrizzleSource(current, cleanId, {
        ...baseOpts,
        ...(options.drizzleRuntimeModule ? { runtimeModule: options.drizzleRuntimeModule } : {}),
      });
      if (drizzleRes) { current = drizzleRes.code; changed = true; }

      const xstateRes = transformXStateSource(current, cleanId, {
        ...baseOpts,
        ...(options.xstateRuntimeModule ? { runtimeModule: options.xstateRuntimeModule } : {}),
      });
      if (xstateRes) { current = xstateRes.code; changed = true; }

      const trpcRes = transformTrpcSource(current, cleanId, {
        ...baseOpts,
        ...(options.trpcRuntimeModule ? { runtimeModule: options.trpcRuntimeModule } : {}),
      });
      if (trpcRes) { current = trpcRes.code; changed = true; }

      const honoRes = transformHonoSource(current, cleanId, {
        ...baseOpts,
        ...(options.honoRuntimeModule ? { runtimeModule: options.honoRuntimeModule } : {}),
      });
      if (honoRes) { current = honoRes.code; changed = true; }

      if (options.adapters && options.adapters.length > 0) {
        const customRes = await runAlloyKitAdapters(current, cleanId, options.adapters, {
          ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
        });
        if (customRes !== null) { current = customRes; changed = true; }
      }

      if (options.ts !== false) {
        const tsRes = await transformTsSource(current, cleanId, baseOpts);
        if (tsRes) { current = tsRes.code; changed = true; }
      }

      if (!changed) return null;
      return { code: current, map: null };
    },
  };
}

export const alloykitVite = alloykit;
export default alloykit;
