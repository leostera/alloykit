import { appendFileSync } from "node:fs";
import { resolve } from "node:path";
import { defineConfig } from "vitest/config";
import { alloykit } from "@alloykit/vite";

const fuse = process.env.ALLOYKIT_FUSE === "1";
const diagLog = process.env.ALLOYKIT_DIAG_LOG;
const runtimeEntry = resolve(import.meta.dirname, "packages/alloykit-effect/src/runtime.ts");

export default defineConfig({
  plugins: fuse
    ? [
        alloykit({
          dev: true,
          onUnsupported: "fallback",
          bridgeTestEffects: true,
          runtimeSpecifier: runtimeEntry,
          onDiagnostic: diagLog
            ? (d) => {
                appendFileSync(diagLog, JSON.stringify(d) + "\n");
              }
            : undefined,
        }),
      ]
    : [],
  test: {
    include: [".cache/upstream/effect/packages/effect/test/**/*.test.ts"],
    testTimeout: 15_000,
  },
});
