/**
 * Shared correctness-pipeline harness for AlloyKit's differential oracle test suites.
 * Native Rust post-bundle `alloyc` (in-process N-API `alloyc.node` / CLI) is the sole engine.
 */

import { test } from "bun:test";
import {
  compileBundle,
  type AlloyKitTargetInput,
  type NativeAlloycStats,
  type SourceMapV3,
} from "@alloykit/alloyc";

export type OracleEngine = "rust";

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
  "ts-full",
]);

export function getOracleEngine(): OracleEngine {
  return "rust";
}

export function isPerFileOracle(): boolean {
  return false;
}

export function isPostBundleOracle(): boolean {
  return true;
}

export function isRustOracle(): boolean {
  return true;
}

export function shouldAssertOptimized(adapter: OracleAdapter): boolean {
  // "ts-full" guards unminified per-file identifier regexes (e.g. `__ak_i`, `__ak_set`);
  // minified native Rust `alloyc` renames internal locals while preserving all semantic passes.
  return adapter !== "ts-full";
}

export const testPerFileOnly: typeof test = test.skip as unknown as typeof test;

export interface OracleCompileResult {
  readonly code: string;
  readonly map?: SourceMapV3;
  readonly engine: "rust";
  readonly transport: "napi" | "cli";
  readonly nativeStats: NativeAlloycStats;
}

/**
 * Compile an esbuild-bundled JS artifact with native Rust post-bundle `alloyc`.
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
  const res = await compileBundle(nativeCode, {
    filePath: options.filePath ?? "bundle.mjs",
    ...(options.sourceMap !== undefined ? { sourceMap: options.sourceMap } : {}),
    target: options.target ?? "cloudflare-workerd-v8",
    minify: options.minify ?? true,
  });
  return {
    code: res.code,
    ...(res.map !== undefined ? { map: res.map } : {}),
    engine: "rust",
    transport: res.transport,
    nativeStats: res.stats,
  };
}

// ─────────────────────────────────────────────────────────────────────────────
// Standalone Source Map V3 VLQ lookup helpers (for differential SourceMap tests)
// ─────────────────────────────────────────────────────────────────────────────

const VLQ_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const VLQ_DECODE = new Int8Array(128).fill(-1);
for (let i = 0; i < VLQ_CHARS.length; i++) {
  VLQ_DECODE[VLQ_CHARS.charCodeAt(i)] = i;
}

export interface OriginalPosition {
  readonly source: string | null;
  readonly line: number | null;
  readonly column: number | null;
  readonly name: string | null;
}

/**
 * Look up the 1-based original `(source, line, column, name)` for a 1-based generated
 * `(line, column)` position in a Source Map V3 object.
 */
export function lookupOriginalPosition(
  map: SourceMapV3,
  genLine1: number,
  genCol0: number,
): OriginalPosition {
  const lines = map.mappings.split(";");
  let srcIdx = 0;
  let origLine = 0;
  let origCol = 0;
  let nameIdx = 0;

  let best: OriginalPosition = { source: null, line: null, column: null, name: null };

  for (let lineIdx = 0; lineIdx < lines.length && lineIdx < genLine1; lineIdx++) {
    const segs = lines[lineIdx]!;
    let genCol = 0;
    let pos = 0;

    while (pos < segs.length) {
      if (segs.charCodeAt(pos) === 44) {
        pos++;
        continue;
      }
      const vals: number[] = [];
      while (pos < segs.length && segs.charCodeAt(pos) !== 44) {
        let result = 0;
        let shift = 0;
        let cont = true;
        while (cont && pos < segs.length) {
          const code = segs.charCodeAt(pos++);
          const digit = code < 128 ? VLQ_DECODE[code]! : -1;
          if (digit < 0) break;
          cont = (digit & 32) !== 0;
          result += (digit & 31) << shift;
          shift += 5;
        }
        vals.push((result & 1) === 1 ? -(result >> 1) : result >> 1);
      }

      if (vals.length >= 1) {
        genCol += vals[0]!;
        // A one-field segment terminates the preceding mapping.
        if (vals.length === 1 && lineIdx === genLine1 - 1 && genCol <= genCol0) {
          best = { source: null, line: null, column: null, name: null };
        }
        if (vals.length >= 4) {
          srcIdx += vals[1]!;
          origLine += vals[2]!;
          origCol += vals[3]!;
          if (vals.length >= 5) nameIdx += vals[4]!;
          if (lineIdx === genLine1 - 1 && genCol <= genCol0) {
            best = {
              source: map.sources[srcIdx] ?? null,
              line: origLine + 1,
              column: origCol,
              name: vals.length >= 5 ? (map.names[nameIdx] ?? null) : null,
            };
          }
        }
      }
    }
  }

  return best;
}

/**
 * Recover the original source text for `sourceName` from `map.sourcesContent`, if embedded.
 */
export function recoverOriginalSource(
  map: SourceMapV3 | string,
  sourceNameOrIndex?: string | number,
): string | null {
  const parsed: SourceMapV3 = typeof map === "string" ? (JSON.parse(map) as SourceMapV3) : map;
  if (!parsed.sourcesContent || parsed.sourcesContent.length === 0) return null;
  if (typeof sourceNameOrIndex === "number") return parsed.sourcesContent[sourceNameOrIndex] ?? null;
  if (!sourceNameOrIndex) return parsed.sourcesContent[0] ?? null;
  const idx = parsed.sources.findIndex(
    (s) => s === sourceNameOrIndex || s.endsWith(sourceNameOrIndex),
  );
  return idx >= 0 ? (parsed.sourcesContent[idx] ?? null) : null;
}
