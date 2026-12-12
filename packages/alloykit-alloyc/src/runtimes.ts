/**
 * Embedded / lazy-bundled AlloyKit runtime provider for `alloyc`.
 *
 * Resolves AlloyKit's tiny zero-dependency runtimes (`hono`, `schema`, `trpc`, `xstate`)
 * into virtual in-memory ESM strings so post-bundle esbuild tree-shaking requires
 * ZERO `node_modules` in the user's project directory.
 */

import { createRequire } from "node:module";
import * as esbuild from "esbuild";

export type AlloycRuntimeId = "hono" | "schema" | "trpc" | "xstate";

export const VIRTUAL_RUNTIME_SPECIFIERS: Readonly<Record<AlloycRuntimeId, string>> = {
  hono: "virtual:alloykit-hono-runtime",
  schema: "virtual:alloykit-schema-runtime",
  trpc: "virtual:alloykit-trpc-runtime",
  xstate: "virtual:alloykit-xstate-runtime",
};

const PACKAGE_RUNTIME_SPECIFIERS: Readonly<Record<AlloycRuntimeId, string>> = {
  hono: "@alloykit/hono/runtime",
  schema: "@alloykit/schema/runtime",
  trpc: "@alloykit/trpc/runtime",
  xstate: "@alloykit/xstate/runtime",
};

const runtimeCache = new Map<AlloycRuntimeId, string>();
const req = createRequire(import.meta.url);

/** Load (and memoize) the self-contained JS source of a minimal AlloyKit runtime. */
export async function getEmbeddedRuntimeSource(id: AlloycRuntimeId): Promise<string> {
  const cached = runtimeCache.get(id);
  if (cached !== undefined) return cached;

  const entryPath = req.resolve(PACKAGE_RUNTIME_SPECIFIERS[id]);
  const built = await esbuild.build({
    entryPoints: [entryPath],
    bundle: true,
    write: false,
    format: "esm",
    platform: "neutral",
    target: "es2022",
    logLevel: "silent",
  });
  const text = built.outputFiles[0]?.text ?? "";
  runtimeCache.set(id, text);
  return text;
}

/** Create an esbuild plugin that resolves `virtual:alloykit-*-runtime` from memory. */
export function createEmbeddedRuntimePlugin(): esbuild.Plugin {
  return {
    name: "alloyc-embedded-runtimes",
    setup(build) {
      build.onResolve({ filter: /^virtual:alloykit-(hono|schema|trpc|xstate)-runtime$/ }, (args) => ({
        path: args.path,
        namespace: "alloyc-runtime",
      }));
      // Any other import already present in the input bundle (cloudflare:workers, node:*,
      // ./assets/*.wasm, ./assets/*.sql, etc.) is intentionally external to the bundle!
      build.onResolve({ filter: /.*/ }, (args) => {
        if (args.kind === "entry-point" || args.namespace === "alloyc-runtime") return null;
        return { path: args.path, external: true };
      });
      build.onLoad({ filter: /.*/, namespace: "alloyc-runtime" }, async (args) => {
        const m = /^virtual:alloykit-(hono|schema|trpc|xstate)-runtime$/.exec(args.path);
        const id = m?.[1] as AlloycRuntimeId | undefined;
        if (!id) return null;
        const contents = await getEmbeddedRuntimeSource(id);
        return { contents, loader: "js" };
      });
    },
  };
}
