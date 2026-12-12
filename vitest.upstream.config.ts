import { appendFileSync } from "node:fs";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { defineConfig } from "vitest/config";

const fuse = process.env.ALLOYKIT_FUSE === "1";
const diagLog = process.env.ALLOYKIT_DIAG_LOG;
const napiAddonPath = resolve(import.meta.dirname, "target/release/alloyc.node");

function makeRustPostPlugin() {
  const req = createRequire(import.meta.url);
  const napi = req(napiAddonPath) as {
    compileBundleSync: (
      code: string,
      opts?: { filePath?: string; target?: string; minify?: boolean },
    ) => { code: string; stats: { adapterSites: number; constFoldSites: number } };
  };
  return {
    name: "alloykit-oracle-rust-post",
    enforce: "post" as const,
    transform(code: string, id: string) {
      const cleanId = id.split("?")[0] ?? id;
      if (cleanId.includes("node_modules") || !/\.(?:[cm]?ts|[cm]?js)$/.test(cleanId)) return null;
      const res = napi.compileBundleSync(code, {
        filePath: cleanId,
        target: "cloudflare-workerd-v8",
        minify: false,
      });
      if (diagLog && (res.stats.adapterSites > 0 || res.stats.constFoldSites > 0)) {
        appendFileSync(
          diagLog,
          JSON.stringify({
            filePath: cleanId,
            kind: "compiled",
            site: `rust:adapters=${res.stats.adapterSites},constFold=${res.stats.constFoldSites}`,
          }) + "\n",
        );
      }
      if (res.code === code) return null;
      return { code: res.code, map: null };
    },
  };
}

export default defineConfig({
  plugins: fuse ? [makeRustPostPlugin()] : [],
  test: {
    include: [".cache/upstream/effect/packages/effect/test/**/*.test.ts"],
    testTimeout: 15_000,
  },
});
