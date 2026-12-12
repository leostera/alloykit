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
import { SourceMapPipeline, runAlloyKitAdapters, type AlloyKitAdapter, type AlloyKitDiagnostic, type AlloyKitTargetInput } from "@alloykit/core";

function isSkippedLargeOrMinified(code: string): boolean {
  if (code.length > 500_000) return true;
  if (code.length > 20_000) {
    let lines = 1;
    for (let i = 0; i < code.length; i++) if (code.charCodeAt(i) === 10) lines++;
    if (code.length / lines > 500) return true;
  }
  return false;
}
import { transformEffectSource, type EffectTransformOptions } from "@alloykit/effect";
import { transformSchemaSource } from "@alloykit/schema";
import { transformDrizzleSource } from "@alloykit/drizzle";
import { transformXStateSource } from "@alloykit/xstate";
import { transformTrpcSource } from "@alloykit/trpc";
import { transformHonoSource } from "@alloykit/hono";
import { runPreStagingConstFold, transformTsSource } from "@alloykit/ts/compiler";
import { compileBundleAuto, forwardNativeDiagnostics, type CompileBundleAutoOptions } from "@alloykit/alloyc";

export type AlloyKitPostBundleOptions = Omit<
  CompileBundleAutoOptions,
  "filePath" | "sourceMap" | "target" | "optimize"
>;

export interface AlloyKitViteOptions extends Omit<EffectTransformOptions, "onDiagnostic"> {
  /** Diagnostic hook invoked per compiled or fallback site with `adapter` populated. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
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
  /** Emit Source Map V3 mapping compiled code back to original source (default: true). */
  readonly sourcemap?: boolean;
  /** Target triple or short alias (e.g. "cloudflare-workerd-v8", "google-chromium-v8"). */
  readonly target?: AlloyKitTargetInput;
  /** Restrict Vite Environment API execution to specific environments (e.g. ["ssr", "worker"]). */
  readonly environments?: ReadonlyArray<string>;
  /**
   * Run AlloyKit's whole-program post-bundle compiler (`alloyc`, preferring native Rust
   * `alloyc` with automatic TS fallback) in `generateBundle` with automatic `minify: true`.
   *
   * When enabled, per-file `transform()` is skipped by default (`perFile: false`) so all
   * optimization happens once at the end of the bundle pipeline.
   */
  readonly postBundle?: boolean | AlloyKitPostBundleOptions;
  /**
   * Run per-file transforms during `transform()`.
   * Defaults to `false` when `postBundle` is enabled, and `true` otherwise.
   */
  readonly perFile?: boolean;
  /** Additional custom AlloyKit adapters to run in the pipeline. */
  readonly adapters?: ReadonlyArray<AlloyKitAdapter>;
}

export function alloykit(options: AlloyKitViteOptions = {}): Plugin {
  const include = options.include ?? /\.[cm]?[jt]sx?$/;
  const runPerFile = options.perFile ?? !options.postBundle;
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
    ...(options.environments
      ? {
          applyToEnvironment(env: { name: string }) {
            return options.environments!.includes(env.name);
          },
        }
      : {}),

    resolveId(id) {
      return runPerFile ? resolveAlloyKitRuntime(id) : null;
    },

    ...(runPerFile
      ? {
          async transform(code: string, id: string) {
            const qIdx = id.indexOf("?");
            const cleanId = qIdx === -1 ? id : id.slice(0, qIdx);
            if (!include.test(cleanId) || cleanId.includes("node_modules")) return null;
            if (isSkippedLargeOrMinified(code)) return null;

            try {
              let current = code;
              let changed = false;
              const emitMap = options.sourcemap !== false;
              const sm = emitMap ? new SourceMapPipeline(cleanId) : null;

              const stageOpts = (adapter: string) => ({
                ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
                ...(options.onDiagnostic
                  ? {
                      onDiagnostic: (d: Omit<AlloyKitDiagnostic, "adapter"> & { readonly adapter?: string }) =>
                        options.onDiagnostic!({ ...d, adapter: d.adapter ?? adapter }),
                    }
                  : {}),
              });

              if (options.ts !== false) {
                const preFolded = runPreStagingConstFold(current, cleanId);
                if (preFolded !== null) { sm?.recordStage(current, preFolded); current = preFolded; changed = true; }
              }

              if (options.effect !== false) {
                const { onDiagnostic: _od, ...effectOpts } = options;
                const effRes = await transformEffectSource(current, cleanId, {
                  ...effectOpts,
                  ...stageOpts("effect"),
                });
                if (effRes) { sm?.recordStage(current, effRes.code); current = effRes.code; changed = true; }
              }

              if (options.schema !== false) {
                const schemaRes = await transformSchemaSource(current, cleanId, {
                  ...stageOpts("schema"),
                  ...(options.target ? { target: options.target } : {}),
                  ...(options.schemaRuntimeModule ? { runtimeModule: options.schemaRuntimeModule } : {}),
                });
                if (schemaRes) { sm?.recordStage(current, schemaRes.code); current = schemaRes.code; changed = true; }
              }

              if (options.drizzle !== false) {
                const drizzleRes = transformDrizzleSource(current, cleanId, {
                  ...stageOpts("drizzle"),
                  ...(options.drizzleRuntimeModule ? { runtimeModule: options.drizzleRuntimeModule } : {}),
                });
                if (drizzleRes) { sm?.recordStage(current, drizzleRes.code); current = drizzleRes.code; changed = true; }
              }

              if (options.xstate !== false) {
                const xstateRes = transformXStateSource(current, cleanId, {
                  ...stageOpts("xstate"),
                  ...(options.xstateRuntimeModule ? { runtimeModule: options.xstateRuntimeModule } : {}),
                });
                if (xstateRes) { sm?.recordStage(current, xstateRes.code); current = xstateRes.code; changed = true; }
              }

              if (options.trpc !== false) {
                const trpcRes = transformTrpcSource(current, cleanId, {
                  ...stageOpts("trpc"),
                  ...(options.target ? { target: options.target } : {}),
                  ...(options.trpcRuntimeModule ? { runtimeModule: options.trpcRuntimeModule } : {}),
                });
                if (trpcRes) { sm?.recordStage(current, trpcRes.code); current = trpcRes.code; changed = true; }
              }

              if (options.hono !== false) {
                const honoRes = transformHonoSource(current, cleanId, {
                  ...stageOpts("hono"),
                  ...(options.target ? { target: options.target } : {}),
                  ...(options.honoRuntimeModule ? { runtimeModule: options.honoRuntimeModule } : {}),
                });
                if (honoRes) { sm?.recordStage(current, honoRes.code); current = honoRes.code; changed = true; }
              }

              if (customAdapters.length > 0) {
                const customRes = await runAlloyKitAdapters(current, cleanId, customAdapters, {
                  ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
                  ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
                });
                if (customRes !== null) { sm?.recordStage(current, customRes); current = customRes; changed = true; }
              }

              if (options.ts !== false) {
                const tsRes = await transformTsSource(current, cleanId, {
                  ...stageOpts("ts"),
                  ...(options.optimize ? { optimize: options.optimize } : {}),
                  ...(options.target ? { target: options.target } : {}),
                  ...(emitMap ? { sourcemap: true } : {}),
                });
                if (tsRes) { sm?.recordStage(current, tsRes.code, tsRes.map); current = tsRes.code; changed = true; }
              }

              if (!changed) return null;
              const finalMap = sm?.getMap();
              return { code: current, map: finalMap ? { ...finalMap, sources: [...finalMap.sources], sourcesContent: [...finalMap.sourcesContent], names: [...finalMap.names] } : null };
            } catch (err) {
              if (options.onUnsupported === "error") throw err;
              options.onDiagnostic?.({
                adapter: "alloykit",
                filePath: cleanId,
                kind: "fallback",
                site: "alloykit:vite",
                reason: err instanceof Error ? err.message : String(err),
              });
              return null;
            }
          },
        }
      : {}),

    ...(options.postBundle
      ? {
          async generateBundle(
            _outputOptions: unknown,
            bundle: Record<string, { type: string; isEntry?: boolean; code?: string; map?: unknown; source?: string | Uint8Array }>,
          ) {
            const pbOpts: AlloyKitPostBundleOptions =
              typeof options.postBundle === "object" ? options.postBundle : {};
            const emitMap = options.sourcemap !== false;
            for (const [fileName, item] of Object.entries(bundle)) {
              if (item.type !== "chunk" || !item.isEntry || typeof item.code !== "string") continue;
              if (!/\.[cm]?js$/.test(fileName)) continue;

              const mapFileName = `${fileName}.map`;
              const mapAsset = bundle[mapFileName];
              let inputMap: string | undefined;
              if (mapAsset && mapAsset.type === "asset" && typeof mapAsset.source === "string") {
                inputMap = mapAsset.source;
              } else if (item.map && typeof item.map === "object") {
                inputMap = JSON.stringify(item.map);
              }

              try {
                const res = await compileBundleAuto(item.code, {
                  filePath: fileName,
                  ...(inputMap !== undefined ? { sourceMap: inputMap } : {}),
                  ...(options.target !== undefined ? { target: options.target } : {}),
                  ...(options.optimize !== undefined ? { optimize: options.optimize } : {}),
                  ...(pbOpts.engine !== undefined ? { engine: pbOpts.engine } : {}),
                  ...(pbOpts.nativeBinary !== undefined ? { nativeBinary: pbOpts.nativeBinary } : {}),
                  minify: pbOpts.minify ?? true,
                  frameworks: pbOpts.frameworks ?? true,
                  tsOptimize: pbOpts.tsOptimize ?? true,
                  ...(pbOpts.autoFreeBuffers !== undefined ? { autoFreeBuffers: pbOpts.autoFreeBuffers } : {}),
                  ...(pbOpts.autoFreeMinBytes !== undefined ? { autoFreeMinBytes: pbOpts.autoFreeMinBytes } : {}),
                  ...(pbOpts.esTarget !== undefined ? { esTarget: pbOpts.esTarget } : {}),
                  emitSourceMap: pbOpts.emitSourceMap ?? (emitMap && inputMap !== undefined && pbOpts.engine !== "rust"),
                });
                item.code = res.code;
                if (res.map && mapAsset && mapAsset.type === "asset") {
                  mapAsset.source = JSON.stringify(res.map);
                }
                forwardNativeDiagnostics(res, fileName, options.onDiagnostic);
              } catch (err) {
                if (options.onUnsupported === "error") throw err;
                options.onDiagnostic?.({
                  adapter: "alloyc",
                  filePath: fileName,
                  kind: "fallback",
                  site: "alloykit:vite:postBundle",
                  reason: err instanceof Error ? err.message : String(err),
                });
              }
            }
          },
        }
      : {}),
  };
}

/**
 * Shorthand for post-bundle-only Vite integration powered by `alloyc` (native Rust preferred).
 */
export function alloykitVitePostBundle(
  options: Omit<AlloyKitViteOptions, "postBundle" | "perFile"> & AlloyKitPostBundleOptions = {},
): Plugin {
  const {
    engine,
    nativeBinary,
    minify,
    frameworks,
    tsOptimize,
    autoFreeBuffers,
    autoFreeMinBytes,
    esTarget,
    emitSourceMap,
    ...rest
  } = options;
  return alloykit({
    ...rest,
    perFile: false,
    postBundle: {
      ...(engine !== undefined ? { engine } : {}),
      ...(nativeBinary !== undefined ? { nativeBinary } : {}),
      ...(minify !== undefined ? { minify } : {}),
      ...(frameworks !== undefined ? { frameworks } : {}),
      ...(tsOptimize !== undefined ? { tsOptimize } : {}),
      ...(autoFreeBuffers !== undefined ? { autoFreeBuffers } : {}),
      ...(autoFreeMinBytes !== undefined ? { autoFreeMinBytes } : {}),
      ...(esTarget !== undefined ? { esTarget } : {}),
      ...(emitSourceMap !== undefined ? { emitSourceMap } : {}),
    },
  });
}

export const alloykitVite = alloykit;
export default alloykit;
