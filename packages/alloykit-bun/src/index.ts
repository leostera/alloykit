/**
 * Drop-in Bun.build plugin for AlloyKit.
 * Runs Effect -> Schema -> Drizzle -> XState -> tRPC -> Hono -> custom adapters -> default @alloykit/ts.
 */

import { readFile } from "node:fs/promises";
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
import type { BunPlugin } from "bun";
import { SourceMapPipeline, runAlloyKitAdapters, toInlineSourceMapComment, type AlloyKitAdapter } from "@alloykit/core";
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";
import { transformSchemaSource } from "@alloykit/schema";
import { transformDrizzleSource } from "@alloykit/drizzle";
import { transformXStateSource } from "@alloykit/xstate";
import { transformTrpcSource } from "@alloykit/trpc";
import { transformHonoSource } from "@alloykit/hono";
import { runPreStagingConstFold, transformTsSource } from "@alloykit/ts/compiler";

export interface AlloyKitBunOptions extends EffectTransformOptions {
  /** File path filter (default: /\.[cm]?[jt]sx?$/). */
  readonly filter?: RegExp;
  readonly honoRuntimeModule?: string;
  readonly schemaRuntimeModule?: string;
  readonly drizzleRuntimeModule?: string;
  readonly xstateRuntimeModule?: string;
  readonly trpcRuntimeModule?: string;
  readonly effect?: boolean;
  readonly schema?: boolean;
  readonly drizzle?: boolean;
  readonly xstate?: boolean;
  readonly trpc?: boolean;
  readonly hono?: boolean;
  /** General-purpose TypeScript optimizations (default: true). */
  readonly ts?: boolean;
  /** Chain Source Map V3 into Bun.build's output `.js.map` (default: false). */
  readonly sourcemap?: boolean;
  /** Additional custom AlloyKit adapters to run in the pipeline. */
  readonly adapters?: ReadonlyArray<AlloyKitAdapter>;
}

export function alloykitBun(options: AlloyKitBunOptions = {}): BunPlugin {
  const filter = options.filter ?? /\.[cm]?[jt]sx?$/;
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
    setup(build) {
      build.onResolve({ filter: /^@alloykit\/[a-z]+\/runtime$/ }, (args) => {
        const resolved = resolveAlloyKitRuntime(args.path);
        return resolved ? { path: resolved } : undefined;
      });

      build.onLoad({ filter }, async (args) => {
        if (args.path.includes("node_modules")) return undefined;
        let current = await readFile(args.path, "utf8");
        let changed = false;
        const emitMap = Boolean(options.sourcemap);
        const sm = emitMap ? new SourceMapPipeline(args.path) : null;

        const baseOpts = {
          ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
          ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
        };

        if (options.ts !== false) {
          const preFolded = runPreStagingConstFold(current, args.path);
          if (preFolded !== null) { sm?.recordStage(current, preFolded); current = preFolded; changed = true; }
        }

        if (options.effect !== false) {
          const effRes = await transformEffectSource(current, args.path, options);
          if (effRes) { sm?.recordStage(current, effRes.code); current = effRes.code; changed = true; }
        }

        if (options.schema !== false) {
          const schemaRes = await transformSchemaSource(current, args.path, {
            ...baseOpts,
            ...(options.schemaRuntimeModule ? { runtimeModule: options.schemaRuntimeModule } : {}),
          });
          if (schemaRes) { sm?.recordStage(current, schemaRes.code); current = schemaRes.code; changed = true; }
        }

        if (options.drizzle !== false) {
          const drizzleRes = transformDrizzleSource(current, args.path, {
            ...baseOpts,
            ...(options.drizzleRuntimeModule ? { runtimeModule: options.drizzleRuntimeModule } : {}),
          });
          if (drizzleRes) { sm?.recordStage(current, drizzleRes.code); current = drizzleRes.code; changed = true; }
        }

        if (options.xstate !== false) {
          const xstateRes = transformXStateSource(current, args.path, {
            ...baseOpts,
            ...(options.xstateRuntimeModule ? { runtimeModule: options.xstateRuntimeModule } : {}),
          });
          if (xstateRes) { sm?.recordStage(current, xstateRes.code); current = xstateRes.code; changed = true; }
        }

        if (options.trpc !== false) {
          const trpcRes = transformTrpcSource(current, args.path, {
            ...baseOpts,
            ...(options.trpcRuntimeModule ? { runtimeModule: options.trpcRuntimeModule } : {}),
          });
          if (trpcRes) { sm?.recordStage(current, trpcRes.code); current = trpcRes.code; changed = true; }
        }

        if (options.hono !== false) {
          const honoRes = transformHonoSource(current, args.path, {
            ...baseOpts,
            ...(options.honoRuntimeModule ? { runtimeModule: options.honoRuntimeModule } : {}),
          });
          if (honoRes) { sm?.recordStage(current, honoRes.code); current = honoRes.code; changed = true; }
        }

        if (customAdapters.length > 0) {
          const customRes = await runAlloyKitAdapters(current, args.path, customAdapters, {
            ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
          });
          if (customRes !== null) { sm?.recordStage(current, customRes); current = customRes; changed = true; }
        }

        if (options.ts !== false) {
          const tsRes = await transformTsSource(current, args.path, {
            ...baseOpts,
            ...(options.optimize ? { optimize: options.optimize } : {}),
            ...(emitMap ? { sourcemap: true } : {}),
          });
          if (tsRes) { sm?.recordStage(current, tsRes.code, tsRes.map); current = tsRes.code; changed = true; }
        }

        if (!changed) return undefined;
        const finalMap = sm?.getMap();
        if (finalMap) {
          current += toInlineSourceMapComment(finalMap);
        }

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
