/**
 * Drop-in Bun.build plugin for AlloyKit.
 * Runs Effect -> Schema -> Drizzle -> XState -> tRPC -> Hono -> custom adapters -> default @alloykit/ts.
 */

import { existsSync } from "node:fs";
import { readFile, writeFile } from "node:fs/promises";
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
import { SourceMapPipeline, runAlloyKitAdapters, toInlineSourceMapComment, type AlloyKitAdapter, type AlloyKitDiagnostic, type AlloyKitTargetInput } from "@alloykit/core";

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

export type AlloyKitBunPostBundleOptions = Omit<
  CompileBundleAutoOptions,
  "filePath" | "sourceMap" | "target" | "optimize"
>;

export interface AlloyKitBunOptions extends Omit<EffectTransformOptions, "onDiagnostic"> {
  /** Diagnostic hook invoked per compiled or fallback site with `adapter` populated. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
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
  /** Target triple or short alias (defaults to "oven-bun-jsc"). */
  readonly target?: AlloyKitTargetInput;
  /**
   * Run AlloyKit's whole-program post-bundle compiler (`alloyc`, preferring native Rust
   * `alloyc` with automatic TS fallback) in Bun.build's `onEnd` hook instead of per-file.
   */
  readonly postBundle?: boolean | AlloyKitBunPostBundleOptions;
  /**
   * Run per-file transforms during `onLoad`.
   * Defaults to `false` when `postBundle` is enabled, and `true` otherwise.
   */
  readonly perFile?: boolean;
  /** Additional custom AlloyKit adapters to run in the pipeline. */
  readonly adapters?: ReadonlyArray<AlloyKitAdapter>;
}

export function alloykitBun(options: AlloyKitBunOptions = {}): BunPlugin {
  const filter = options.filter ?? /\.[cm]?[jt]sx?$/;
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
    setup(build) {
      if (runPerFile) {
        build.onResolve({ filter: /^@alloykit\/[a-z]+\/runtime$/ }, (args) => {
          const resolved = resolveAlloyKitRuntime(args.path);
          return resolved ? { path: resolved } : undefined;
        });

        build.onLoad({ filter }, async (args) => {
        if (args.path.includes("node_modules")) return undefined;
        let current = await readFile(args.path, "utf8");
        if (isSkippedLargeOrMinified(current)) return undefined;
        try {
        let changed = false;
        const emitMap = Boolean(options.sourcemap);
        const sm = emitMap ? new SourceMapPipeline(args.path) : null;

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
          const preFolded = runPreStagingConstFold(current, args.path);
          if (preFolded !== null) { sm?.recordStage(current, preFolded); current = preFolded; changed = true; }
        }

        if (options.effect !== false) {
          const { onDiagnostic: _od, ...effectOpts } = options;
          const effRes = await transformEffectSource(current, args.path, {
            ...effectOpts,
            ...stageOpts("effect"),
          });
          if (effRes) { sm?.recordStage(current, effRes.code); current = effRes.code; changed = true; }
        }

        if (options.schema !== false) {
          const schemaRes = await transformSchemaSource(current, args.path, {
            ...stageOpts("schema"),
            target: options.target ?? "oven-bun-jsc",
            ...(options.schemaRuntimeModule ? { runtimeModule: options.schemaRuntimeModule } : {}),
          });
          if (schemaRes) { sm?.recordStage(current, schemaRes.code); current = schemaRes.code; changed = true; }
        }

        if (options.drizzle !== false) {
          const drizzleRes = transformDrizzleSource(current, args.path, {
            ...stageOpts("drizzle"),
            ...(options.drizzleRuntimeModule ? { runtimeModule: options.drizzleRuntimeModule } : {}),
          });
          if (drizzleRes) { sm?.recordStage(current, drizzleRes.code); current = drizzleRes.code; changed = true; }
        }

        if (options.xstate !== false) {
          const xstateRes = transformXStateSource(current, args.path, {
            ...stageOpts("xstate"),
            ...(options.xstateRuntimeModule ? { runtimeModule: options.xstateRuntimeModule } : {}),
          });
          if (xstateRes) { sm?.recordStage(current, xstateRes.code); current = xstateRes.code; changed = true; }
        }

        if (options.trpc !== false) {
          const trpcRes = transformTrpcSource(current, args.path, {
            ...stageOpts("trpc"),
            target: options.target ?? "oven-bun-jsc",
            ...(options.trpcRuntimeModule ? { runtimeModule: options.trpcRuntimeModule } : {}),
          });
          if (trpcRes) { sm?.recordStage(current, trpcRes.code); current = trpcRes.code; changed = true; }
        }

        if (options.hono !== false) {
          const honoRes = transformHonoSource(current, args.path, {
            ...stageOpts("hono"),
            target: options.target ?? "oven-bun-jsc",
            ...(options.honoRuntimeModule ? { runtimeModule: options.honoRuntimeModule } : {}),
          });
          if (honoRes) { sm?.recordStage(current, honoRes.code); current = honoRes.code; changed = true; }
        }

        if (customAdapters.length > 0) {
          const customRes = await runAlloyKitAdapters(current, args.path, customAdapters, {
            ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
            ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
          });
          if (customRes !== null) { sm?.recordStage(current, customRes); current = customRes; changed = true; }
        }

        if (options.ts !== false) {
          const tsRes = await transformTsSource(current, args.path, {
            ...stageOpts("ts"),
            ...(options.optimize ? { optimize: options.optimize } : {}),
            target: options.target ?? "oven-bun-jsc",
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
        } catch (err) {
          if (options.onUnsupported === "error") throw err;
          options.onDiagnostic?.({
            adapter: "alloykit",
            filePath: args.path,
            kind: "fallback",
            site: "alloykit:bun",
            reason: err instanceof Error ? err.message : String(err),
          });
          return undefined;
        }
      });
      }

      if (options.postBundle) {
        const pbOpts: AlloyKitBunPostBundleOptions =
          typeof options.postBundle === "object" ? options.postBundle : {};
        const emitMap = Boolean(options.sourcemap);
        const buildWithOnEnd = build as unknown as {
          onEnd?: (
            cb: (result: {
              success?: boolean;
              outputs?: ReadonlyArray<{ path: string; kind?: string; text?: () => Promise<string> }>;
            }) => Promise<void> | void,
          ) => void;
        };

        if (typeof buildWithOnEnd.onEnd === "function") {
          buildWithOnEnd.onEnd(async (result) => {
            if (result.success === false || !result.outputs) return;
            for (const artifact of result.outputs) {
              if (artifact.kind && artifact.kind !== "entry-point" && artifact.kind !== "chunk") continue;
              if (!/\.[cm]?js$/.test(artifact.path) || !existsSync(artifact.path)) continue;

              const mapPath = `${artifact.path}.map`;
              const hasMap = existsSync(mapPath);
              const code = await readFile(artifact.path, "utf8");
              const inputMap = hasMap ? await readFile(mapPath, "utf8") : undefined;

              try {
                const res = await compileBundleAuto(code, {
                  filePath: artifact.path,
                  ...(inputMap !== undefined ? { sourceMap: inputMap } : {}),
                  target: options.target ?? "oven-bun-jsc",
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
                await writeFile(artifact.path, res.code, "utf8");
                if (res.map && hasMap) {
                  await writeFile(mapPath, JSON.stringify(res.map), "utf8");
                }
                forwardNativeDiagnostics(res, artifact.path, options.onDiagnostic);
              } catch (err) {
                if (options.onUnsupported === "error") throw err;
                options.onDiagnostic?.({
                  adapter: "alloyc",
                  filePath: artifact.path,
                  kind: "fallback",
                  site: "alloykit:bun:postBundle",
                  reason: err instanceof Error ? err.message : String(err),
                });
              }
            }
          });
        }
      }
    },
  };
}

/**
 * Shorthand for post-bundle-only Bun.build integration powered by `alloyc` (native Rust preferred).
 */
export function alloykitBunPostBundle(
  options: Omit<AlloyKitBunOptions, "postBundle" | "perFile"> & AlloyKitBunPostBundleOptions = {},
): BunPlugin {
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
  return alloykitBun({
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

export default alloykitBun;
