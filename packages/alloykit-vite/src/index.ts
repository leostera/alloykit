/**
 * Drop-in Vite plugin for AlloyKit (compatible with @cloudflare/vite-plugin and Vite 6/7/8).
 * Runs Effect -> Schema -> Drizzle -> XState -> tRPC -> Hono -> custom adapters -> default @alloykit/ts.
 */

import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const ALLOYKIT_RUNTIME_SPECIFIERS = new Set([
  "@alloykit/effect/runtime",
  "@alloykit/schema/runtime",
  "@alloykit/drizzle/runtime",
  "@alloykit/xstate/runtime",
  "@alloykit/trpc/runtime",
  "@alloykit/hono/runtime",
]);

function resolveAlloyKitRuntime(id: string): string | null {
  if (!ALLOYKIT_RUNTIME_SPECIFIERS.has(id)) return null;
  try {
    return fileURLToPath(import.meta.resolve(id));
  } catch {
    try {
      return createRequire(import.meta.url).resolve(id);
    } catch {
      return null;
    }
  }
}
import type { Plugin } from "vite";
import { runAlloyKitAdapters, type AlloyKitAdapter } from "@alloykit/core";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";
import { transformSchemaSource } from "@alloykit/schema";
import { transformDrizzleSource } from "@alloykit/drizzle";
import { transformXStateSource } from "@alloykit/xstate";
import { transformTrpcSource } from "@alloykit/trpc";
import { transformHonoSource } from "@alloykit/hono";
import { runPreStagingConstFold, transformTsSource } from "@alloykit/ts/compiler";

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
  /** Enable built-in @alloykit/effect adapter (default: true). */
  readonly effect?: boolean;
  /** Enable built-in @alloykit/schema adapter (default: true). */
  readonly schema?: boolean;
  /** Enable built-in @alloykit/drizzle adapter (default: true). */
  readonly drizzle?: boolean;
  /** Enable built-in @alloykit/xstate adapter (default: true). */
  readonly xstate?: boolean;
  /** Enable built-in @alloykit/trpc adapter (default: true). */
  readonly trpc?: boolean;
  /** Enable built-in @alloykit/hono adapter (default: true). */
  readonly hono?: boolean;
  /** General-purpose TypeScript optimizations (default: true). */
  readonly ts?: boolean;
  /** Additional custom AlloyKit adapters to run in the pipeline. */
  readonly adapters?: ReadonlyArray<AlloyKitAdapter>;
}

export function alloykit(options: AlloyKitViteOptions = {}): Plugin {
  const include = options.include ?? /\.[cm]?[jt]sx?$/;
  const enabledBuiltins = new Set<string>();
  if (options.effect !== false) enabledBuiltins.add("effect");
  if (options.schema !== false) enabledBuiltins.add("schema");
  if (options.drizzle !== false) enabledBuiltins.add("drizzle");
  if (options.xstate !== false) enabledBuiltins.add("xstate");
  if (options.trpc !== false) enabledBuiltins.add("trpc");
  if (options.hono !== false) enabledBuiltins.add("hono");
  if (options.ts !== false) enabledBuiltins.add("ts");
  const customAdapters = (options.adapters ?? []).filter((a) => !enabledBuiltins.has(a.name));

  return {
    name: "alloykit",
    enforce: "pre",
    ...(options.dev ? {} : { apply: "build" as const }),

    resolveId(id) {
      return resolveAlloyKitRuntime(id);
    },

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

      if (options.ts !== false) {
        const preFolded = runPreStagingConstFold(current, cleanId);
        if (preFolded !== null) { current = preFolded; changed = true; }
      }

      if (options.effect !== false) {
        const effRes = await transformEffectSource(current, cleanId, options);
        if (effRes) { current = effRes.code; changed = true; }
      }

      if (options.schema !== false) {
        const schemaRes = await transformSchemaSource(current, cleanId, {
          ...baseOpts,
          ...(options.schemaRuntimeModule ? { runtimeModule: options.schemaRuntimeModule } : {}),
        });
        if (schemaRes) { current = schemaRes.code; changed = true; }
      }

      if (options.drizzle !== false) {
        const drizzleRes = transformDrizzleSource(current, cleanId, {
          ...baseOpts,
          ...(options.drizzleRuntimeModule ? { runtimeModule: options.drizzleRuntimeModule } : {}),
        });
        if (drizzleRes) { current = drizzleRes.code; changed = true; }
      }

      if (options.xstate !== false) {
        const xstateRes = transformXStateSource(current, cleanId, {
          ...baseOpts,
          ...(options.xstateRuntimeModule ? { runtimeModule: options.xstateRuntimeModule } : {}),
        });
        if (xstateRes) { current = xstateRes.code; changed = true; }
      }

      if (options.trpc !== false) {
        const trpcRes = transformTrpcSource(current, cleanId, {
          ...baseOpts,
          ...(options.trpcRuntimeModule ? { runtimeModule: options.trpcRuntimeModule } : {}),
        });
        if (trpcRes) { current = trpcRes.code; changed = true; }
      }

      if (options.hono !== false) {
        const honoRes = transformHonoSource(current, cleanId, {
          ...baseOpts,
          ...(options.honoRuntimeModule ? { runtimeModule: options.honoRuntimeModule } : {}),
        });
        if (honoRes) { current = honoRes.code; changed = true; }
      }

      if (customAdapters.length > 0) {
        const customRes = await runAlloyKitAdapters(current, cleanId, customAdapters, {
          ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
        });
        if (customRes !== null) { current = customRes; changed = true; }
      }

      if (options.ts !== false) {
        const tsRes = await transformTsSource(current, cleanId, {
          ...baseOpts,
          ...(options.optimize ? { optimize: options.optimize } : {}),
        });
        if (tsRes) { current = tsRes.code; changed = true; }
      }

      if (!changed) return null;
      return { code: current, map: null };
    },
  };
}

export const alloykitVite = alloykit;
export default alloykit;
