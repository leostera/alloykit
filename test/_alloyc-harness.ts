/**
 * Shared correctness-pipeline harness for running AlloyKit's differential oracle
 * test suites across compiler engines:
 *
 *   ALLOYKIT_ORACLE_ENGINE=ts             (default) per-file TS adapters via bundler plugins
 *   ALLOYKIT_ORACLE_ENGINE=rust           native Rust `alloyc` post-bundle compiler (N-API / CLI)
 *   ALLOYKIT_ORACLE_ENGINE=ts-postbundle  TypeScript `@alloykit/alloyc` post-bundle compiler
 *
 * Every test suite keeps 100% of its behavioral equivalence / soundness assertions
 * active across ALL engines — even for frameworks not yet ported to Rust `alloyc`
 * (proving the golden soundness invariant: `alloyc` must NEVER break an uncompiled
 * framework bundle). Stripping & per-file-only diagnostic assertions are gated by
 * capability flags that flip on as each adapter lands in Rust.
 */

import { test } from "bun:test";
import {
  compileBundle,
  compileBundleAuto,
  type NativeAlloycStats,
} from "@alloykit/alloyc";
import type { AlloyKitTargetInput, SourceMapV3 } from "@alloykit/core";

export type OracleEngine = "ts" | "rust" | "ts-postbundle";

export type OracleAdapter =
  | "hono"
  | "zod"
  | "valibot"
  | "arktype"
  | "yup"
  | "trpc"
  | "xstate"
  | "drizzle"
  | "effect"
  | "ts-full";

/**
 * Adapters currently ported to native Rust `alloyc` (flip to `true` as each
 * Rust adapter lands in `crates/` to enable strict stripping assertions across
 * the corresponding oracle suite!).
 */
export const RUST_PORTED_ADAPTERS: ReadonlySet<OracleAdapter> = new Set<OracleAdapter>([
  "hono",
  "zod",
  "valibot",
  "arktype",
  "yup",
  "trpc",
  "drizzle",
  "xstate",
  "effect",
]);

/**
 * Adapters implemented in the TypeScript post-bundle `@alloykit/alloyc` pipeline.
 */
export const TS_POSTBUNDLE_ADAPTERS: ReadonlySet<OracleAdapter> = new Set<OracleAdapter>([
  "hono",
  "zod",
  "valibot",
  "trpc",
  "xstate",
  "ts-full",
]);

export function getOracleEngine(): OracleEngine {
  const raw = (process.env.ALLOYKIT_ORACLE_ENGINE ?? "ts").trim().toLowerCase();
  if (raw === "rust" || raw === "alloyc-rs" || raw === "native") return "rust";
  if (raw === "ts-postbundle" || raw === "alloyc-ts" || raw === "postbundle") {
    return "ts-postbundle";
  }
  return "ts";
}

export function isPerFileOracle(): boolean {
  return getOracleEngine() === "ts";
}

export function isPostBundleOracle(): boolean {
  return getOracleEngine() !== "ts";
}

export function isRustOracle(): boolean {
  return getOracleEngine() === "rust";
}

/**
 * Whether stripping/optimization-specific code assertions (e.g. `not.toContain("SmartRouter")`,
 * `not.toContain("ZodObject")`, `toContain("__ak_")`) should be enforced for `adapter`
 * under the active oracle engine.
 *
 * Behavioral equivalence assertions MUST ALWAYS run regardless of this flag!
 */
export function shouldAssertOptimized(adapter: OracleAdapter): boolean {
  const engine = getOracleEngine();
  if (engine === "ts") return true;
  if (engine === "rust") return RUST_PORTED_ADAPTERS.has(adapter);
  return TS_POSTBUNDLE_ADAPTERS.has(adapter);
}

/**
 * Whether `test` tests a per-file TS compiler API directly (e.g. `transformHonoSource`,
 * `onUnsupported: "error"` throw behavior, per-file `AlloyKitDiagnostic` hooks) that does
 * not apply to post-bundle `alloyc`. Runs normally in default `ts` mode; skipped in
 * post-bundle `rust` / `ts-postbundle` modes.
 */
export const testPerFileOnly: typeof test = isPerFileOracle()
  ? test
  : (test.skip as unknown as typeof test);

export interface OracleCompileResult {
  readonly code: string;
  readonly map?: SourceMapV3;
  readonly engine: "rust" | "ts";
  readonly transport?: "napi" | "cli";
  readonly nativeStats?: NativeAlloycStats;
}

/**
 * Compile an esbuild-bundled JS artifact with the active post-bundle engine
 * (`rust` or `ts-postbundle`).
 */
export async function compileNativeBundleWithOracle(
  nativeCode: string,
  options: {
    readonly filePath?: string;
    readonly sourceMap?: string | SourceMapV3;
    readonly target?: AlloyKitTargetInput;
    readonly minify?: boolean;
  } = {},
): Promise<OracleCompileResult> {
  const engine = getOracleEngine();
  const filePath = options.filePath ?? "bundle.mjs";
  const target = options.target ?? "cloudflare-workerd-v8";
  const minify = options.minify ?? true;

  if (engine === "rust") {
    const res = await compileBundleAuto(nativeCode, {
      filePath,
      ...(options.sourceMap !== undefined ? { sourceMap: options.sourceMap } : {}),
      target,
      minify,
      engine: "rust",
    });
    return {
      code: res.code,
      ...(res.map !== undefined ? { map: res.map } : {}),
      engine: "rust",
      ...(res.transport !== undefined ? { transport: res.transport } : {}),
      ...(res.nativeStats !== undefined ? { nativeStats: res.nativeStats } : {}),
    };
  }

  const res = await compileBundle(nativeCode, {
    filePath,
    ...(options.sourceMap !== undefined ? { sourceMap: options.sourceMap } : {}),
    target,
    minify,
  });
  return {
    code: res.code,
    ...(res.map !== undefined ? { map: res.map } : {}),
    engine: "ts",
  };
}
