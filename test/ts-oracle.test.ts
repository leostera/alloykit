/**
 * Differential oracle tests for @alloykit/ts (default-on plain TypeScript optimizer).
 * Proves AlloyKit works out-of-the-box on arbitrary TypeScript modules with ZERO
 * Effect or Hono imports — AND composes safely with custom .map() classes & impure callbacks.
 */

import { describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const TS_PKG_ENTRY = resolve(REPO_ROOT, "packages/alloykit-ts/src/index.ts");

async function buildTsPair(src: string) {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-ts-"));
  const entry = join(dir, "mod.ts");
  await writeFile(entry, src);

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      nodePaths: [join(REPO_ROOT, "node_modules")],
      alias: { "@alloykit/ts": TS_PKG_ENTRY },
      write: false,
    }),
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      nodePaths: [join(REPO_ROOT, "node_modules")],
      alias: { "@alloykit/ts": TS_PKG_ENTRY },
      write: false,
      plugins: [alloykitEsbuild()],
    }),
  ]);

  const nativeCode = nativeRes.outputFiles![0]!.text;
  const compiledCode = compiledRes.outputFiles![0]!.text;
  const nOut = join(dir, "native.mjs");
  const cOut = join(dir, "compiled.mjs");
  await writeFile(nOut, nativeCode);
  await writeFile(cOut, compiledCode);

  const nativeMod = await import(pathToFileURL(nOut).href);
  const compiledMod = await import(pathToFileURL(cOut).href);

  return {
    nativeCode,
    compiledCode,
    nativeMod,
    compiledMod,
    cleanup: () => rm(dir, { recursive: true, force: true }),
  };
}

describe("@alloykit/ts default plain-TypeScript optimizer", () => {
  test("Fuses pure .map/.filter/.reduce/.some/.every/.find into single loops & preserves custom .map() classes + impure order", async () => {
    const src = `
      export function sumEvenSquares(nums: number[]): number {
        return nums
          .map((x) => x * x)
          .filter((sq) => sq % 2 === 0)
          .reduce((acc, n) => acc + n, 0);
      }

      export function activeUpperNames(users: Array<{ name: string; active: boolean }>): string[] {
        return users
          .filter((u) => u.active)
          .map((u) => u.name.trim().toUpperCase());
      }

      export function checkTerminals(nums: number[]) {
        return {
          hasBig: nums.map((x) => x * 3).some((v) => v > 20),
          allPos: nums.filter((x) => x !== 0).every((v) => v > 0),
          firstMatch: nums.map((x) => x + 1).find((v) => v % 5 === 0),
        };
      }

      // Custom non-Array class with .map()/.filter() MUST NOT be miscompiled!
      class Box {
        constructor(readonly val: number) {}
        map(fn: (x: number) => number) { return new Box(fn(this.val)); }
        filter(fn: (x: number) => boolean) { return fn(this.val) ? this : new Box(-1); }
      }
      export function customBox(n: number): number {
        return new Box(n).map((x) => x + 5).filter((x) => x > 10).val;
      }

      // Impure callbacks MUST NOT reorder side effects!
      export function impureTrace(nums: number[]) {
        const log: string[] = [];
        const out = nums
          .map((x) => { log.push("m:" + x); return x * 2; })
          .filter((x) => { log.push("f:" + x); return x > 4; });
        return { out, log };
      }

      // Static Object.keys/values/entries folding + pure curried factory specialization
      const makeThreshold = (min: number) => (x: number) => x >= min;
      export const isAdult = makeThreshold(18);
      export function staticMeta() {
        return {
          keys: Object.keys({ a: 1, b: 2, c: 3 }),
          vals: Object.values({ a: 1, b: 2 }),
          entries: Object.entries({ x: "hi", y: "yo" }),
        };
      }
    `;

    const pair = await buildTsPair(src);
    try {
      // Zero eval, array pipeline compiled to a fused for-loop, makeThreshold pruned!
      expect(pair.compiledCode).not.toMatch(/\beval\s*\(/);
      expect(pair.compiledCode).toContain("for (let __ak_i");
      expect(pair.compiledCode).not.toContain("makeThreshold");
      expect(pair.compiledCode).not.toContain("Object.keys(");

      const nums = [1, 2, 3, 4, 5, 6, 7, 8];
      expect(pair.compiledMod.sumEvenSquares(nums)).toEqual(pair.nativeMod.sumEvenSquares(nums));
      expect(pair.compiledMod.activeUpperNames([
        { name: " alice ", active: true },
        { name: "bob", active: false },
        { name: "carol", active: true },
      ])).toEqual(pair.nativeMod.activeUpperNames([
        { name: " alice ", active: true },
        { name: "bob", active: false },
        { name: "carol", active: true },
      ]));
      expect(pair.compiledMod.checkTerminals([1, 2, 4, 9])).toEqual(pair.nativeMod.checkTerminals([1, 2, 4, 9]));
      expect(pair.compiledMod.customBox(8)).toEqual(pair.nativeMod.customBox(8));
      expect(pair.compiledMod.customBox(2)).toEqual(pair.nativeMod.customBox(2));
      expect(pair.compiledMod.impureTrace([1, 2, 3, 4])).toEqual(pair.nativeMod.impureTrace([1, 2, 3, 4]));
      expect(pair.compiledMod.isAdult(21)).toBe(true);
      expect(pair.compiledMod.isAdult(12)).toBe(false);
      expect(pair.compiledMod.staticMeta()).toEqual(pair.nativeMod.staticMeta());
    } finally {
      await pair.cleanup();
    }
  });

  test("comptime(() => ...) evaluates closed pure tables at build time and strips @alloykit/ts & build helpers", async () => {
    const src = `
      import { comptime } from "@alloykit/ts";

      function buildPrimeLookup(limit: number): Record<string, boolean> {
        const out: Record<string, boolean> = {};
        for (let n = 2; n <= limit; n++) {
          let prime = true;
          for (let d = 2; d * d <= n; d++) {
            if (n % d === 0) { prime = false; break; }
          }
          if (prime) out[String(n)] = true;
        }
        return out;
      }

      export const PRIMES = comptime(() => buildPrimeLookup(30));
      export const ALLOWED_RE = comptime(() => new RegExp("^(" + ["GET", "POST", "PUT"].join("|") + ")$"));
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledCode).not.toMatch(/\beval\s*\(/);
      expect(pair.compiledCode).not.toContain("comptime");
      expect(pair.compiledCode).toContain('"29": true');
      expect(pair.compiledCode).toContain("/^(GET|POST|PUT)$/");

      expect(pair.compiledMod.PRIMES).toEqual(pair.nativeMod.PRIMES);
      expect(pair.compiledMod.ALLOWED_RE.test("POST")).toBe(true);
      expect(pair.compiledMod.ALLOWED_RE.test("DELETE")).toBe(false);
    } finally {
      await pair.cleanup();
    }
  });
});
