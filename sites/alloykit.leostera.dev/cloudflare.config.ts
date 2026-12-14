import { bindings, defineConfig } from "cf/config";
import * as entrypoint from "./src/worker.ts" with { type: "cf-worker" };

export default defineConfig(({ isPreview }) => ({
  worker: {
    name: isPreview ? "alloykit-site-preview" : "alloykit-site",
    compatibilityDate: "2026-11-15",
    entrypoint,
    domains: isPreview ? [] : ["alloykit.leostera.dev"],
    workersDev: false,
    previewUrls: false,
    assets: {
      runWorkerFirst: [
        "/llms.txt",
        "/setup.md",
        "/changelog",
        "/changelog/*",
        "/benchmarks",
        "/benchmarks/*",
        "/correctness",
        "/correctness/*",
        "/play",
        "/play/",
        "/try",
        "/try/",
        "/research",
        "/research/",
      ],
      notFoundHandling: "single-page-application",
    },
    env: { ASSETS: bindings.assets() },
  },
}));
