/**
 * Shared public types for `@alloykit/alloyc` and its bundler plugins
 * (`@alloykit/{vite,esbuild,bun,rolldown,wrangler}`).
 */

export interface SourceMapV3 {
  readonly version: 3;
  readonly file?: string;
  readonly sourceRoot?: string;
  readonly sources: ReadonlyArray<string>;
  readonly sourcesContent?: ReadonlyArray<string | null>;
  readonly names: ReadonlyArray<string>;
  readonly mappings: string;
}

export interface AlloyKitDiagnostic {
  readonly adapter: string;
  readonly filePath: string;
  readonly kind: "compiled" | "fallback" | "warning";
  readonly site: string;
  readonly reason: string;
  readonly code?: string;
  readonly line?: number;
  readonly col?: number;
  readonly spanStart?: number;
  readonly spanEnd?: number;
}

export type AlloyKitTargetTriple =
  | "cloudflare-workerd-v8"
  | "nodejs-node-v8"
  | "google-chromium-v8"
  | "denoland-deno-v8"
  | "oven-bun-jsc"
  | "apple-webkit-jsc"
  | "mozilla-firefox-spidermonkey"
  | "generic-es-any";

export type AlloyKitTargetAlias =
  | "workerd"
  | "cloudflare"
  | "workers"
  | "node"
  | "nodejs"
  | "v8"
  | "chromium"
  | "chrome"
  | "deno"
  | "bun"
  | "jsc"
  | "webkit"
  | "safari"
  | "firefox"
  | "spidermonkey"
  | "generic"
  | "any";

export type AlloyKitTargetInput = AlloyKitTargetTriple | AlloyKitTargetAlias | (string & {});

const TARGET_ALIASES: Record<string, AlloyKitTargetTriple> = {
  "cloudflare-workerd-v8": "cloudflare-workerd-v8",
  workerd: "cloudflare-workerd-v8",
  cloudflare: "cloudflare-workerd-v8",
  workers: "cloudflare-workerd-v8",
  "nodejs-node-v8": "nodejs-node-v8",
  node: "nodejs-node-v8",
  nodejs: "nodejs-node-v8",
  v8: "nodejs-node-v8",
  "google-chromium-v8": "google-chromium-v8",
  chromium: "google-chromium-v8",
  chrome: "google-chromium-v8",
  "denoland-deno-v8": "denoland-deno-v8",
  deno: "denoland-deno-v8",
  "oven-bun-jsc": "oven-bun-jsc",
  bun: "oven-bun-jsc",
  "apple-webkit-jsc": "apple-webkit-jsc",
  jsc: "apple-webkit-jsc",
  webkit: "apple-webkit-jsc",
  safari: "apple-webkit-jsc",
  "mozilla-firefox-spidermonkey": "mozilla-firefox-spidermonkey",
  firefox: "mozilla-firefox-spidermonkey",
  spidermonkey: "mozilla-firefox-spidermonkey",
  "generic-es-any": "generic-es-any",
  generic: "generic-es-any",
  any: "generic-es-any",
};

/** Normalize any target alias or canonical triple to a canonical AIR target triple. */
export function resolveTargetTriple(target?: AlloyKitTargetInput): AlloyKitTargetTriple {
  if (!target) return "cloudflare-workerd-v8";
  const key = target.trim().toLowerCase();
  const mapped = TARGET_ALIASES[key];
  if (mapped) return mapped;
  throw new Error(
    `Unknown AlloyKit target "${target}". Expected one of: cloudflare-workerd-v8, nodejs-node-v8, google-chromium-v8, denoland-deno-v8, oven-bun-jsc, apple-webkit-jsc, mozilla-firefox-spidermonkey, generic-es-any.`,
  );
}
