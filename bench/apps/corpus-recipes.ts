import { builtinModules } from "node:module";
import type { CorpusRecipe } from "./corpus";

// One recipe per roster application. Each recipe checks out the roster's pinned
// commit, installs with the upstream lockfile, runs the upstream production
// build where one is needed, then either bundles the production entry with
// esbuild or collects the JavaScript the upstream build emitted.
//
// Keep recipes minimal and upstream-shaped. A recipe that cannot build is
// still useful: bench:corpus records the failure stage and error.

const node = (entry: string, extra: Partial<CorpusRecipe["esbuild"] & object> = {}) => ({
  entry, platform: "node" as const, format: "esm" as const,
  // Native addons and optional peer tooling stay external on both sides.
  external: ["*.node", "fsevents", ...(extra.external ?? [])],
  ...extra,
});

export const CLI_RECIPES: readonly CorpusRecipe[] = [
  // ---- CLIs ---------------------------------------------------------------
  {
    repo: "markedjs/marked",
    build: [["npm", "run", "build:esbuild"]],
    esbuild: node("bin/marked.js"),
  },
  {
    repo: "terser/terser",
    install: ["npm", "ci", "--no-audit", "--no-fund", "--ignore-scripts"],
    build: [["npm", "run", "build"]],
    esbuild: node("bin/terser", { format: "cjs", loader: { "": "js" } }),
  },
  {
    repo: "prettier/prettier",
    build: [["corepack", "yarn", "build"]],
    collect: "dist/prettier",
    note: "Prettier ships a pre-split dist with lazy-loaded parser chunks. Collect them as the upstream build emits them.",
  },
  {
    repo: "mochajs/mocha",
    esbuild: node("bin/mocha.js", { format: "cjs" }),
    note: "The CLI runs from source. The rollup build only produces the browser bundle.",
  },
  {
    repo: "webpack/webpack",
    install: ["corepack", "yarn", "install", "--frozen-lockfile", "--ignore-scripts"],
    esbuild: node("bin/webpack.js", { format: "cjs" }),
    note: "webpack runs from lib/ without a build step. The CLI shim itself lives in webpack-cli, outside this repository.",
  },
  {
    repo: "privatenumber/tsx",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    build: [["corepack", "pnpm", "run", "build"]],
    collect: "dist",
  },
  {
    repo: "TypeStrong/typedoc",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    build: [["npx", "hereby", "build:prod"]],
    esbuild: node("dist/index.js", { format: "cjs", external: ["typescript"] }),
    note: "TypeScript is a peer dependency and stays external.",
  },
  {
    repo: "vitejs/vite",
    dir: "packages/vite",
    build: [["corepack", "pnpm", "run", "build-bundle"]],
    collect: "dist/node",
  },
  {
    repo: "vitest-dev/vitest",
    build: [["corepack", "pnpm", "--filter", "vitest...", "--filter", "!@vitest/ui", "run", "build"]],
    dir: "packages/vitest",
    collect: "dist",
  },
  {
    repo: "jestjs/jest",
    install: ["npx", "-y", "@yarnpkg/cli-dist@4.18.0", "install", "--immutable", "--mode=skip-build"],
    build: [["npx", "-y", "@yarnpkg/cli-dist@4.18.0", "build:js"]],
    dir: "packages/jest-cli",
    esbuild: node("bin/jest.js", { format: "cjs" }),
  },
  {
    repo: "microsoft/playwright",
    build: [["npm", "run", "build", "--prefix", "../.."]],
    dir: "packages/playwright",
    esbuild: node("cli.js", { format: "cjs", external: ["chromium-bidi", "electron"] }),
  },
  {
    repo: "nrwl/nx",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    dir: "packages/nx",
    esbuild: node("bin/nx.ts", {
      format: "cjs", external: ["oxfmt", "prettier-plugin-*", "@prettier/plugin-*", "@zackad/*", "prettier", "typescript"],
    }),
    note: "Bundles the TypeScript CLI from source. The Rust native binding stays external.",
  },
  {
    repo: "meta/docusaurus",
    install: ["npx", "-y", "pnpm@12.26.0", "install", "--frozen-lockfile", "--ignore-scripts"],
    build: [["npx", "-y", "pnpm@12.26.0", "--filter", "@docusaurus/core...", "run", "build"]],
    dir: "packages/docusaurus",
    esbuild: node("bin/docusaurus.mjs", { external: ["@swc/*", "@napi-rs/*", "sharp", "emitter", "../src/build/*"] }),
  },
  {
    repo: "tailwindlabs/tailwindcss",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    build: [["corepack", "pnpm", "--filter", "tailwindcss", "--filter", "@tailwindcss/node", "run", "build"]],
    dir: "packages/@tailwindcss-cli",
    esbuild: node("src/index.ts", { external: ["@tailwindcss/oxide", "lightningcss"] }),
    note: "The Rust scanner (@tailwindcss/oxide) and lightningcss are native and stay external.",
  },
  {
    repo: "GoogleChrome/lighthouse",
    install: ["corepack", "yarn", "install", "--frozen-lockfile", "--ignore-scripts"],
    esbuild: node("cli/index.js", { external: ["puppeteer-core", "chrome-launcher"] }),
  },
  {
    repo: "google-gemini/gemini-cli",
    install: ["npm", "ci", "--no-audit", "--no-fund", "--ignore-scripts"],
    build: [["npm", "run", "bundle"]],
    collect: "bundle",
    note: "Upstream already ships an esbuild bundle. Collect it as published.",
  },
  {
    repo: "changesets/changesets",
    build: [["corepack", "pnpm", "-w", "run", "build"]],
    dir: "packages/cli",
    esbuild: node("bin.js"),
  },
];

// Workers bundle for the workerd runtime. Cloudflare and Node built-ins stay
// imports because the runtime provides them.
const worker = (entry: string, extra: Partial<CorpusRecipe["esbuild"] & object> = {}) => ({
  entry, platform: "neutral" as const, format: "esm" as const,
  conditions: ["workerd", "worker", "browser"],
  mainFields: ["browser", "module", "main"],
  external: ["cloudflare:*", "node:*", ...builtinModules, ...(extra.external ?? [])],
  ...extra,
});

export const WORKER_RECIPES: readonly CorpusRecipe[] = [
  { repo: "xyTom/Url-Shorten-Worker", install: null, esbuild: worker("index.js", { format: "iife" }) },
  {
    repo: "cloudflare/serverless-registry",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    esbuild: worker("index.ts"),
  },
  {
    repo: "unpkg/unpkg",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    build: [["corepack", "pnpm", "--filter", "unpkg-files", "--filter", "unpkg-worker", "run", "build"]],
    esbuild: worker("packages/unpkg-app/src/worker.ts"),
  },
  {
    repo: "cloudflare/workers-sdk",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts", "--filter", "@cloudflare/workers-shared..."],
    esbuild: worker("packages/workers-shared/asset-worker/src/worker.ts"),
  },
  {
    repo: "cloudflare/wildebeest",
    install: ["corepack", "yarn", "install", "--frozen-lockfile", "--ignore-scripts"],
    esbuild: worker("consumer/src/index.ts"),
  },
  {
    repo: "honojs/website",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    esbuild: worker("worker.ts"),
  },
  {
    repo: "dreamhunter2333/cloudflare_temp_email",
    dir: "worker",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    esbuild: worker("src/worker.ts"),
  },
  {
    repo: "miantiao-me/Sink",
    install: ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
    build: [["corepack", "pnpm", "run", "build"]],
    env: { NITRO_PRESET: "cloudflare_module" },
    collect: "dist",
    note: "Nuxt/Nitro Worker. Collect the server output the cloudflare_module preset emits.",
  },
];

export const CORPUS_RECIPES: readonly CorpusRecipe[] = [...CLI_RECIPES, ...WORKER_RECIPES];
