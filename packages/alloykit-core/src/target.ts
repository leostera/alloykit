/**
 * AIR (AlloyKit Intermediate Representation) Target Triples & Backend Profiles.
 *
 * Follows LLVM/rustc `<vendor>-<runtime>-<engine>` triple conventions so AlloyKit's
 * target-independent mid-end can dispatch to engine-optimal JS backend lowerings:
 *   - `"cloudflare-workerd-v8"` (Cloudflare Workers / workerd V8 + JSG)
 *   - `"google-chromium-v8"` / `"nodejs-node-v8"` (V8 Maglev / TurboFan)
 *   - `"oven-bun-jsc"` / `"apple-safari-jsc"` (JavaScriptCore DFG / FTL)
 *   - `"mozilla-firefox-spidermonkey"` / `"fastly-compute-spidermonkey"` (SpiderMonkey CacheIR / Warp / Ion)
 *   - `"oracle-graalvm-graaljs"` (GraalVM / TruffleJS)
 *   - `"generic-es-any"` (default balanced cross-engine target)
 */

export type AlloyKitTarget =
  | "cloudflare-workerd-v8"
  | "google-chromium-v8"
  | "nodejs-node-v8"
  | "oven-bun-jsc"
  | "apple-safari-jsc"
  | "mozilla-firefox-spidermonkey"
  | "fastly-compute-spidermonkey"
  | "oracle-graalvm-graaljs"
  | "generic-es-any";

export type AlloyKitTargetAlias =
  | "workerd"
  | "cloudflare"
  | "v8"
  | "chromium"
  | "node"
  | "bun"
  | "jsc"
  | "safari"
  | "spidermonkey"
  | "firefox"
  | "fastly"
  | "graaljs"
  | "graalvm"
  | "generic";

export type AlloyKitTargetInput = AlloyKitTarget | AlloyKitTargetAlias;

export type TargetEngine = "v8" | "jsc" | "spidermonkey" | "graaljs" | "any";

export interface TargetProfile {
  readonly triple: AlloyKitTarget;
  readonly vendor: string;
  readonly runtime: string;
  readonly engine: TargetEngine;
  /** Minimum byteLength for automatic `ArrayBuffer.prototype.transfer(0)` reclamation. */
  readonly autoFreeMinBytes: number;
  /** True when ES2024 `ArrayBuffer.prototype.transfer` is guaranteed native (skips `typeof` guard). */
  readonly omitTransferFeatureCheck: boolean;
  /** Preferred dispatch strategy for static string route/procedure tables above threshold. */
  readonly stringDispatchMode: "map-int-switch" | "null-obj-int-switch";
  /** Minimum static string cases before switching from `switch (str)` to O(1) lookup + dense int switch. */
  readonly stringDispatchThreshold: number;
  /** Preferred sparse-array hole check operator (`in` is 7.2x faster on JSC; `hasOwn` is 17-27% faster on SM). */
  readonly arrayHoleCheck: "in" | "hasOwn";
  /** Preferred `for (const [k, v] of Object.entries(o))` lowering (`for-in` on V8/JSC; indexed `Object.keys` on SM). */
  readonly objectEntriesLoop: "for-in" | "keys-indexed";
  /** Prefer `new Array(n)` over `[] + push` for fixed-length collects (2.0-2.55x faster in JSC, HOLEY tax in V8). */
  readonly preferNewArrayCollect: boolean;
  /** Hot-function inline bytecode budget (V8 Maglev 100B, SM Warp 140B, JSC FTL 700B). */
  readonly inlineBytecodeBudget: number;
  /** True when the engine benefits from explicit `x = undefined` before `await` for dead payloads. */
  readonly preferNullBeforeAwait: boolean;
  /** True when `Response.json(data)` & `URL.canParse(s)` hit native C++ fast paths (e.g. workerd JSG). */
  readonly preferNativeWebFastPaths: boolean;
}

export const CLOUDFLARE_WORKERD_V8: TargetProfile = {
  triple: "cloudflare-workerd-v8",
  vendor: "cloudflare",
  runtime: "workerd",
  engine: "v8",
  autoFreeMinBytes: 4096,
  omitTransferFeatureCheck: true,
  stringDispatchMode: "map-int-switch",
  stringDispatchThreshold: 8,
  arrayHoleCheck: "in",
  objectEntriesLoop: "for-in",
  preferNewArrayCollect: false,
  inlineBytecodeBudget: 100,
  preferNullBeforeAwait: true,
  preferNativeWebFastPaths: true,
};

export const GOOGLE_CHROMIUM_V8: TargetProfile = {
  triple: "google-chromium-v8",
  vendor: "google",
  runtime: "chromium",
  engine: "v8",
  autoFreeMinBytes: 4096,
  omitTransferFeatureCheck: false,
  stringDispatchMode: "map-int-switch",
  stringDispatchThreshold: 8,
  arrayHoleCheck: "in",
  objectEntriesLoop: "for-in",
  preferNewArrayCollect: false,
  inlineBytecodeBudget: 100,
  preferNullBeforeAwait: true,
  preferNativeWebFastPaths: true,
};

export const NODEJS_NODE_V8: TargetProfile = {
  ...GOOGLE_CHROMIUM_V8,
  triple: "nodejs-node-v8",
  vendor: "nodejs",
  runtime: "node",
};

export const OVEN_BUN_JSC: TargetProfile = {
  triple: "oven-bun-jsc",
  vendor: "oven",
  runtime: "bun",
  engine: "jsc",
  autoFreeMinBytes: 16384,
  omitTransferFeatureCheck: true,
  stringDispatchMode: "null-obj-int-switch",
  stringDispatchThreshold: 16,
  arrayHoleCheck: "in",
  objectEntriesLoop: "for-in",
  preferNewArrayCollect: true,
  inlineBytecodeBudget: 700,
  preferNullBeforeAwait: false,
  preferNativeWebFastPaths: true,
};

export const APPLE_SAFARI_JSC: TargetProfile = {
  ...OVEN_BUN_JSC,
  triple: "apple-safari-jsc",
  vendor: "apple",
  runtime: "safari",
  omitTransferFeatureCheck: false,
};

export const MOZILLA_FIREFOX_SPIDERMONKEY: TargetProfile = {
  triple: "mozilla-firefox-spidermonkey",
  vendor: "mozilla",
  runtime: "firefox",
  engine: "spidermonkey",
  autoFreeMinBytes: 4096,
  omitTransferFeatureCheck: false,
  stringDispatchMode: "null-obj-int-switch",
  stringDispatchThreshold: 24,
  arrayHoleCheck: "hasOwn",
  objectEntriesLoop: "keys-indexed",
  preferNewArrayCollect: false,
  inlineBytecodeBudget: 140,
  preferNullBeforeAwait: true,
  preferNativeWebFastPaths: true,
};

export const FASTLY_COMPUTE_SPIDERMONKEY: TargetProfile = {
  ...MOZILLA_FIREFOX_SPIDERMONKEY,
  triple: "fastly-compute-spidermonkey",
  vendor: "fastly",
  runtime: "compute",
};

export const ORACLE_GRAALVM_GRAALJS: TargetProfile = {
  triple: "oracle-graalvm-graaljs",
  vendor: "oracle",
  runtime: "graalvm",
  engine: "graaljs",
  autoFreeMinBytes: 8192,
  omitTransferFeatureCheck: false,
  stringDispatchMode: "map-int-switch",
  stringDispatchThreshold: 12,
  arrayHoleCheck: "in",
  objectEntriesLoop: "for-in",
  preferNewArrayCollect: false,
  inlineBytecodeBudget: 140,
  preferNullBeforeAwait: false,
  preferNativeWebFastPaths: false,
};

export const GENERIC_ES_ANY: TargetProfile = {
  triple: "generic-es-any",
  vendor: "generic",
  runtime: "es",
  engine: "any",
  autoFreeMinBytes: 4096,
  omitTransferFeatureCheck: false,
  stringDispatchMode: "map-int-switch",
  stringDispatchThreshold: 12,
  arrayHoleCheck: "in",
  objectEntriesLoop: "for-in",
  preferNewArrayCollect: false,
  inlineBytecodeBudget: 100,
  preferNullBeforeAwait: true,
  preferNativeWebFastPaths: true,
};

const TARGET_MAP: Record<AlloyKitTargetInput, TargetProfile> = {
  "cloudflare-workerd-v8": CLOUDFLARE_WORKERD_V8,
  workerd: CLOUDFLARE_WORKERD_V8,
  cloudflare: CLOUDFLARE_WORKERD_V8,
  "google-chromium-v8": GOOGLE_CHROMIUM_V8,
  chromium: GOOGLE_CHROMIUM_V8,
  v8: GOOGLE_CHROMIUM_V8,
  "nodejs-node-v8": NODEJS_NODE_V8,
  node: NODEJS_NODE_V8,
  "oven-bun-jsc": OVEN_BUN_JSC,
  bun: OVEN_BUN_JSC,
  jsc: OVEN_BUN_JSC,
  "apple-safari-jsc": APPLE_SAFARI_JSC,
  safari: APPLE_SAFARI_JSC,
  "mozilla-firefox-spidermonkey": MOZILLA_FIREFOX_SPIDERMONKEY,
  firefox: MOZILLA_FIREFOX_SPIDERMONKEY,
  spidermonkey: MOZILLA_FIREFOX_SPIDERMONKEY,
  "fastly-compute-spidermonkey": FASTLY_COMPUTE_SPIDERMONKEY,
  fastly: FASTLY_COMPUTE_SPIDERMONKEY,
  "oracle-graalvm-graaljs": ORACLE_GRAALVM_GRAALJS,
  graaljs: ORACLE_GRAALVM_GRAALJS,
  graalvm: ORACLE_GRAALVM_GRAALJS,
  "generic-es-any": GENERIC_ES_ANY,
  generic: GENERIC_ES_ANY,
};

/** Resolve an AlloyKit target triple or short alias to its concrete backend TargetProfile. */
export function resolveTargetProfile(target?: AlloyKitTargetInput): TargetProfile {
  if (!target) return GENERIC_ES_ANY;
  return TARGET_MAP[target] ?? GENERIC_ES_ANY;
}
