/**
 * Drop-in esbuild plugin for AlloyKit.
 * Runs specialized library adapters (Effect, Schema [Zod/Valibot/ArkType/Yup], Drizzle,
 * XState, tRPC, Hono, plus any custom adapters) followed by default plain-TypeScript
 * optimization (@alloykit/ts).
 */

import { existsSync } from "node:fs";
import { readdir, readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { join, resolve } from "node:path";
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
import type { Loader, Plugin } from "esbuild";
import { SourceMapPipeline, runAlloyKitAdapters, toInlineSourceMapComment, type AlloyKitAdapter, type AlloyKitDiagnostic, type AlloyKitTargetInput } from "@alloykit/core";

/** Skip huge (>500 KB) or pre-minified single-line files so vendored/generated assets never burn build time. */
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

export type AlloyKitEsbuildPostBundleOptions = Omit<
  CompileBundleAutoOptions,
  "filePath" | "sourceMap" | "target" | "optimize"
>;

export interface AlloyKitEsbuildOptions extends Omit<EffectTransformOptions, "onDiagnostic"> {
  /** Diagnostic hook invoked per compiled or fallback site with `adapter` populated. */
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
  /** File path filter (default: /\.[cm]?[jt]sx?$/). */
  readonly filter?: RegExp;
  /** Override @alloykit/hono/runtime import path. */
  readonly honoRuntimeModule?: string;
  /** Override @alloykit/schema/runtime import path. */
  readonly schemaRuntimeModule?: string;
  /** Override @alloykit/drizzle/runtime import path. */
  readonly drizzleRuntimeModule?: string;
  /** Override @alloykit/xstate/runtime import path. */
  readonly xstateRuntimeModule?: string;
  /** Override @alloykit/trpc/runtime import path. */
  readonly trpcRuntimeModule?: string;
  readonly effect?: boolean;
  readonly schema?: boolean;
  readonly drizzle?: boolean;
  readonly xstate?: boolean;
  readonly trpc?: boolean;
  readonly hono?: boolean;
  /** General-purpose TypeScript optimizations (default: true). */
  readonly ts?: boolean;
  /** Extra module resolution paths forwarded to build-time schema evaluation. */
  readonly nodePaths?: ReadonlyArray<string>;
  /** Chain Source Map V3 into esbuild's output `.js.map` (default: auto-enabled whenever esbuild `sourcemap` is truthy). */
  readonly sourcemap?: boolean;
  /** Target triple or short alias (e.g. "cloudflare-workerd-v8", "nodejs-node-v8"). */
  readonly target?: AlloyKitTargetInput;
  /**
   * Run AlloyKit's whole-program post-bundle compiler (`alloyc`, preferring native Rust
   * `alloyc` with automatic TS fallback) in esbuild's `onEnd` hook instead of per-file.
   * Works with both `write: false` (`result.outputFiles`) and `write: true` (`outfile`/`outdir`).
   */
  readonly postBundle?: boolean | AlloyKitEsbuildPostBundleOptions;
  /**
   * Run per-file transforms during `onLoad`.
   * Defaults to `false` when `postBundle` is enabled, and `true` otherwise.
   */
  readonly perFile?: boolean;
  /** Additional custom AlloyKit adapters to run in the pipeline. */
  readonly adapters?: ReadonlyArray<AlloyKitAdapter>;
}

async function collectJsFilesInDir(dir: string): Promise<string[]> {
  const out: string[] = [];
  const entries = await readdir(dir, { withFileTypes: true });
  for (const entry of entries) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...(await collectJsFilesInDir(full)));
    } else if (entry.isFile() && /\.[cm]?js$/.test(entry.name)) {
      out.push(full);
    }
  }
  return out;
}

export function alloykitEsbuild(options: AlloyKitEsbuildOptions = {}): Plugin {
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
          return resolved ? { path: resolved } : null;
        });

        build.onLoad({ filter, namespace: "file" }, async (args) => {
        if (args.path.includes("node_modules")) return null;
        let current = await readFile(args.path, "utf8");
        if (isSkippedLargeOrMinified(current)) return null;
        try {
        let changed = false;
        const emitMap = options.sourcemap ?? Boolean(build.initialOptions.sourcemap);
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

        // 0. Pre-staging lightweight const/dead-branch fold (unlocks library adapters on feature-flagged code!)
        if (options.ts !== false) {
          const preFolded = runPreStagingConstFold(current, args.path);
          if (preFolded !== null) { sm?.recordStage(current, preFolded); current = preFolded; changed = true; }
        }

        const nodePaths = options.nodePaths ?? build.initialOptions.nodePaths;

        // 1. Effect v4 + Effect Schema v4
        if (options.effect !== false) {
          const { onDiagnostic: _od, ...effectOpts } = options;
          const effRes = await transformEffectSource(current, args.path, {
            ...effectOpts,
            ...stageOpts("effect"),
            ...(nodePaths ? { nodePaths } : {}),
          });
          if (effRes) { sm?.recordStage(current, effRes.code); current = effRes.code; changed = true; }
        }

        // 2. Standalone Schema (Zod / Valibot / ArkType / Yup)
        if (options.schema !== false) {
          const schemaRes = await transformSchemaSource(current, args.path, {
            ...stageOpts("schema"),
            ...(options.target ? { target: options.target } : {}),
            ...(options.schemaRuntimeModule ? { runtimeModule: options.schemaRuntimeModule } : {}),
            ...(nodePaths ? { nodePaths } : {}),
          });
          if (schemaRes) { sm?.recordStage(current, schemaRes.code); current = schemaRes.code; changed = true; }
        }

        // 3. Drizzle ORM (SQLite/D1 & Postgres)
        if (options.drizzle !== false) {
          const drizzleRes = transformDrizzleSource(current, args.path, {
            ...stageOpts("drizzle"),
            ...(options.drizzleRuntimeModule ? { runtimeModule: options.drizzleRuntimeModule } : {}),
          });
          if (drizzleRes) { sm?.recordStage(current, drizzleRes.code); current = drizzleRes.code; changed = true; }
        }

        // 4. XState v5 statecharts -> flat FSM
        if (options.xstate !== false) {
          const xstateRes = transformXStateSource(current, args.path, {
            ...stageOpts("xstate"),
            ...(options.xstateRuntimeModule ? { runtimeModule: options.xstateRuntimeModule } : {}),
          });
          if (xstateRes) { sm?.recordStage(current, xstateRes.code); current = xstateRes.code; changed = true; }
        }

        // 5. tRPC v11 routers & middleware
        if (options.trpc !== false) {
          const trpcRes = transformTrpcSource(current, args.path, {
            ...stageOpts("trpc"),
            ...(options.target ? { target: options.target } : {}),
            ...(options.trpcRuntimeModule ? { runtimeModule: options.trpcRuntimeModule } : {}),
          });
          if (trpcRes) { sm?.recordStage(current, trpcRes.code); current = trpcRes.code; changed = true; }
        }

        // 6. Hono v5 routing & middleware
        if (options.hono !== false) {
          const honoRes = transformHonoSource(current, args.path, {
            ...stageOpts("hono"),
            ...(options.target ? { target: options.target } : {}),
            ...(options.honoRuntimeModule ? { runtimeModule: options.honoRuntimeModule } : {}),
          });
          if (honoRes) { sm?.recordStage(current, honoRes.code); current = honoRes.code; changed = true; }
        }

        // 7. User-supplied custom adapters (deduped against enabled built-ins)
        if (customAdapters.length > 0) {
          const customRes = await runAlloyKitAdapters(current, args.path, customAdapters, {
            ...(options.onUnsupported ? { onUnsupported: options.onUnsupported } : {}),
            ...(options.onDiagnostic ? { onDiagnostic: options.onDiagnostic } : {}),
          });
          if (customRes !== null) { sm?.recordStage(current, customRes); current = customRes; changed = true; }
        }

        // 8. Default general-purpose TypeScript optimizer (@alloykit/ts)
        if (options.ts !== false) {
          const tsRes = await transformTsSource(current, args.path, {
            ...stageOpts("ts"),
            ...(options.optimize ? { optimize: options.optimize } : {}),
            ...(options.target ? { target: options.target } : {}),
            ...(emitMap ? { sourcemap: true } : {}),
          });
          if (tsRes) { sm?.recordStage(current, tsRes.code, tsRes.map); current = tsRes.code; changed = true; }
        }

        if (!changed) return null;
        const finalMap = sm?.getMap();
        if (finalMap) {
          current += toInlineSourceMapComment(finalMap);
        }

        // Respect esbuild's configured extension loader (e.g. .js -> "jsx") before falling back to extension default
        const dotIdx = args.path.lastIndexOf(".");
        const ext = dotIdx !== -1 ? args.path.slice(dotIdx) : "";
        const configuredLoader = ext ? build.initialOptions.loader?.[ext] : undefined;
        const loader: Loader = configuredLoader ?? (
          args.path.endsWith(".tsx")
            ? "tsx"
            : args.path.endsWith(".jsx")
              ? "jsx"
              : args.path.endsWith(".ts") || args.path.endsWith(".mts") || args.path.endsWith(".cts")
                ? "ts"
                : "js"
        );

        return { contents: current, loader };
        } catch (err) {
          if (options.onUnsupported === "error") throw err;
          options.onDiagnostic?.({
            adapter: "alloykit",
            filePath: args.path,
            kind: "fallback",
            site: "alloykit:esbuild",
            reason: err instanceof Error ? err.message : String(err),
          });
          return null;
        }
      });
      }

      if (options.postBundle) {
        const pbOpts: AlloyKitEsbuildPostBundleOptions =
          typeof options.postBundle === "object" ? options.postBundle : {};
        const emitMap = options.sourcemap ?? Boolean(build.initialOptions.sourcemap);
        const enc = new TextEncoder();

        build.onEnd(async (result) => {
          if (result.errors.length > 0) return;

          // 1. In-memory builds (`write: false`): rewrite `result.outputFiles` in-place
          if (result.outputFiles && result.outputFiles.length > 0) {
            const byPath = new Map(result.outputFiles.map((f) => [f.path, f]));
            for (const file of result.outputFiles) {
              if (!/\.[cm]?js$/.test(file.path)) continue;
              const mapFile = byPath.get(`${file.path}.map`);
              const inputMap = mapFile?.text;
              try {
                const res = await compileBundleAuto(file.text, {
                  filePath: file.path,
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
                file.contents = enc.encode(res.code);
                Object.defineProperty(file, "text", { value: res.code, configurable: true, enumerable: true });
                if (res.map && mapFile) {
                  const mapJson = JSON.stringify(res.map);
                  mapFile.contents = enc.encode(mapJson);
                  Object.defineProperty(mapFile, "text", { value: mapJson, configurable: true, enumerable: true });
                }
                forwardNativeDiagnostics(res, file.path, options.onDiagnostic);
              } catch (err) {
                if (options.onUnsupported === "error") throw err;
                options.onDiagnostic?.({
                  adapter: "alloyc",
                  filePath: file.path,
                  kind: "fallback",
                  site: "alloykit:esbuild:postBundle",
                  reason: err instanceof Error ? err.message : String(err),
                });
              }
            }
            return;
          }

          // 2. On-disk builds (`write: true`, esbuild default)
          if (build.initialOptions.write === false) return;
          const absWorkingDir = build.initialOptions.absWorkingDir ?? process.cwd();
          const jsTargets = new Set<string>();
          if (result.metafile?.outputs) {
            for (const outRel of Object.keys(result.metafile.outputs)) {
              if (/\.[cm]?js$/.test(outRel)) {
                jsTargets.add(resolve(absWorkingDir, outRel));
              }
            }
          } else if (build.initialOptions.outfile) {
            const p = resolve(absWorkingDir, build.initialOptions.outfile);
            if (/\.[cm]?js$/.test(p) && existsSync(p)) jsTargets.add(p);
          } else if (build.initialOptions.outdir) {
            const outDir = resolve(absWorkingDir, build.initialOptions.outdir);
            if (existsSync(outDir)) {
              for (const p of await collectJsFilesInDir(outDir)) {
                jsTargets.add(p);
              }
            }
          }

          for (const jsPath of jsTargets) {
            const mapPath = `${jsPath}.map`;
            const hasMap = existsSync(mapPath);
            const code = await readFile(jsPath, "utf8");
            const inputMap = hasMap ? await readFile(mapPath, "utf8") : undefined;
            try {
              const res = await compileBundleAuto(code, {
                filePath: jsPath,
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
              await writeFile(jsPath, res.code, "utf8");
              if (res.map && hasMap) {
                await writeFile(mapPath, JSON.stringify(res.map), "utf8");
              }
              forwardNativeDiagnostics(res, jsPath, options.onDiagnostic);
            } catch (err) {
              if (options.onUnsupported === "error") throw err;
              options.onDiagnostic?.({
                adapter: "alloyc",
                filePath: jsPath,
                kind: "fallback",
                site: "alloykit:esbuild:postBundle",
                reason: err instanceof Error ? err.message : String(err),
              });
            }
          }
        });
      }
    },
  };
}

/**
 * Shorthand for post-bundle-only esbuild integration powered by `alloyc` (native Rust preferred).
 */
export function alloykitEsbuildPostBundle(
  options: Omit<AlloyKitEsbuildOptions, "postBundle" | "perFile"> & AlloyKitEsbuildPostBundleOptions = {},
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
  return alloykitEsbuild({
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

export default alloykitEsbuild;
