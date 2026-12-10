import { resolve } from "node:path";
import react from "@vitejs/plugin-react";
import { cloudflare } from "@cloudflare/vite-plugin";
import { defineConfig, type Plugin } from "vite";

const REPO_ROOT = resolve(import.meta.dirname, "../..");
const SITE_ROOT = import.meta.dirname;

const NODE_SHIM = resolve(SITE_ROOT, "src/playground/nodeShim.ts");
const EVAL_SLICE_BROWSER = resolve(SITE_ROOT, "src/playground/evalSliceBrowser.ts");

const WORKSPACE_MAP: Record<string, string> = {
  "@alloykit/core": resolve(REPO_ROOT, "packages/alloykit-core/dist/index.js"),
  "@alloykit/ts/compiler": resolve(REPO_ROOT, "packages/alloykit-ts/dist/compiler.js"),
  "@alloykit/ts": resolve(REPO_ROOT, "packages/alloykit-ts/dist/index.js"),
  "@alloykit/effect": resolve(REPO_ROOT, "packages/alloykit-effect/dist/index.js"),
  "@alloykit/schema": resolve(REPO_ROOT, "packages/alloykit-schema/dist/index.js"),
  "@alloykit/hono": resolve(REPO_ROOT, "packages/alloykit-hono/dist/index.js"),
  "@alloykit/drizzle": resolve(REPO_ROOT, "packages/alloykit-drizzle/dist/index.js"),
  "@alloykit/xstate": resolve(REPO_ROOT, "packages/alloykit-xstate/dist/index.js"),
  "@alloykit/trpc": resolve(REPO_ROOT, "packages/alloykit-trpc/dist/index.js"),
};

/**
 * Browser-only shims for the Playground Web Worker so all 7 real AlloyKit
 * compiler adapters run live in the browser with zero server roundtrips.
 */
function alloykitPlaygroundWorkerPlugin(): Plugin {
  return {
    name: "alloykit-playground-worker",
    enforce: "pre",
    resolveId(source, importer) {
      if (source in WORKSPACE_MAP) {
        return WORKSPACE_MAP[source];
      }
      if (
        source === "node:fs" ||
        source === "node:fs/promises" ||
        source === "node:path" ||
        source === "node:os" ||
        source === "node:url" ||
        source === "node:crypto" ||
        source === "fs" ||
        source === "path" ||
        source === "os" ||
        source === "crypto" ||
        source === "perf_hooks"
      ) {
        return NODE_SHIM;
      }
      if (
        importer &&
        importer.includes("packages/alloykit-core/") &&
        (source === "./eval-slice.js" || source === "./eval-slice.ts" || source === "./eval-slice")
      ) {
        return EVAL_SLICE_BROWSER;
      }
      return null;
    },
  };
}

export default defineConfig({
  plugins: [react(), cloudflare()],
  worker: {
    format: "es",
    plugins: () => [alloykitPlaygroundWorkerPlugin()],
  },
  server: {
    host: "127.0.0.1",
    port: 5180,
    fs: { allow: ["../.."] },
  },
});
