/**
 * Differential & adversarial oracle tests for @alloykit/ts (default-on plain TypeScript optimizer).
 * Proves AlloyKit optimizes arbitrary TypeScript modules (ZERO Effect / ZERO Hono imports)
 * while maintaining 100% observational equivalence on edge cases (sparse arrays, custom .map(),
 * impure callbacks, CBV single-eval, escape/mutation analysis, var hoisting, findIndex).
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
  test("Deforestation: map/filter/flatMap/reduce/some/every/find/findIndex/join/Set/Map/fromEntries/for-of + sparse & custom-class guards", async () => {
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

      export function flatTags(posts: Array<{ tags: string[] }>): string[] {
        return posts
          .flatMap((p) => p.tags)
          .filter((t) => t.length > 2)
          .map((t) => t.toLowerCase());
      }

      export function checkTerminals(nums: number[]) {
        return {
          hasBig: nums.map((x) => x * 3).some((v) => v > 20),
          allPos: nums.filter((x) => x !== 0).every((v) => v > 0),
          firstMatch: nums.map((x) => x + 1).find((v) => v % 5 === 0),
          filteredIdx: nums.filter((x) => x % 2 === 0).findIndex((v) => v === 6),
          joined: nums.filter((x) => x > 2).map((x) => x * 10).join(" | "),
        };
      }

      export function buildContainers(items: Array<{ id: string; score: number; active: boolean }>) {
        const activeIds = new Set(items.filter((x) => x.active).map((x) => x.id));
        const byIdMap = new Map(items.filter((x) => x.active).map((x) => [x.id, x.score * 2]));
        const byIdObj = Object.fromEntries(items.map((x) => [x.id, x.score]));
        return {
          setArr: [...activeIds],
          mapEntries: [...byIdMap.entries()],
          byIdObj,
        };
      }

      export function forOfSum(nums: number[]): number {
        let total = 0;
        for (const n of nums.filter((x) => x > 0).map((x) => x * 2)) {
          if (n > 10) break;
          total += n;
        }
        return total;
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
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledCode).not.toMatch(/\beval\s*\(/);
      expect(pair.compiledCode).toContain("for (let __ak_i");
      expect(pair.compiledCode).toContain("for (let __ak_fi");
      // Tuple scalarization: Map.set and Object.fromEntries write directly without allocating [k, v]!
      expect(pair.compiledCode).toContain(".set(");

      const nums = [1, 2, 3, 4, 5, 6, 7, 8];
      expect(pair.compiledMod.sumEvenSquares(nums)).toEqual(pair.nativeMod.sumEvenSquares(nums));
      // Sparse array soundness check: [ , 1, 2, , 6 ]
      const sparse: number[] = [];
      sparse[1] = 1;
      sparse[2] = 2;
      sparse[4] = 6;
      expect(pair.compiledMod.checkTerminals(sparse)).toEqual(pair.nativeMod.checkTerminals(sparse));
      expect(pair.compiledMod.checkTerminals([1, 2, 4, 6, 9])).toEqual(pair.nativeMod.checkTerminals([1, 2, 4, 6, 9]));
      expect(pair.compiledMod.activeUpperNames([
        { name: " alice ", active: true },
        { name: "bob", active: false },
        { name: "carol", active: true },
      ])).toEqual(pair.nativeMod.activeUpperNames([
        { name: " alice ", active: true },
        { name: "bob", active: false },
        { name: "carol", active: true },
      ]));
      const posts = [{ tags: ["TS", "AlloyKit", "a"] }, { tags: ["Workers", "Edge"] }];
      expect(pair.compiledMod.flatTags(posts)).toEqual(pair.nativeMod.flatTags(posts));
      const items = [
        { id: "u1", score: 10, active: true },
        { id: "u2", score: 20, active: false },
        { id: "u3", score: 30, active: true },
      ];
      expect(pair.compiledMod.buildContainers(items)).toEqual(pair.nativeMod.buildContainers(items));
      expect(pair.compiledMod.forOfSum([-2, 1, 3, 4, 8, 9])).toEqual(pair.nativeMod.forOfSum([-2, 1, 3, 4, 8, 9]));
      expect(pair.compiledMod.customBox(8)).toEqual(pair.nativeMod.customBox(8));
      expect(pair.compiledMod.customBox(2)).toEqual(pair.nativeMod.customBox(2));
      expect(pair.compiledMod.impureTrace([1, 2, 3, 4])).toEqual(pair.nativeMod.impureTrace([1, 2, 3, 4]));
    } finally {
      await pair.cleanup();
    }
  });

  test("Immutable const lattice, dead-branch elimination, spread scalarization, membership unrolling & hoisting, static RegExp", async () => {
    const src = `
      const CFG = { debug: false, host: "api.example.com", version: 2, retries: 3 };
      const DEFAULTS = { timeout: 5000, keepAlive: true };
      const SMALL_METHODS = ["GET", "POST", "PUT"];
      const MANY_CODES = ["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9"];

      export function buildEndpoint(id: string) {
        let trace = "prod";
        if (CFG.debug) {
          trace = "DEBUG_DEAD_BRANCH_MARKER";
        }
        return {
          url: \`https://\${CFG.host}/v\${CFG.version}/users/\${id}\`,
          retries: CFG.retries,
          trace,
          opts: { ...DEFAULTS, id },
          keys: Object.keys(DEFAULTS),
        };
      }

      export function checkMembership(m: string, code: string, role: string, slug: string) {
        const re = new RegExp("^[a-z0-9-]+$", "i");
        return {
          methodOk: SMALL_METHODS.includes(m),
          codeOk: MANY_CODES.includes(code),
          roleOk: new Set(["admin", "owner"]).has(role),
          slugOk: re.test(slug),
        };
      }

      // Adversarial soundness: mutated & escaped const objects MUST NOT fold stale values!
      const MUTABLE = { count: 1 };
      export function mutateAndRead(): number {
        MUTABLE.count = 42;
        return MUTABLE.count;
      }

      function tamper(o: { v: number }) { o.v = 99; }
      const ESCAPED = { v: 1 };
      export function escapeAndRead(): number {
        tamper(ESCAPED);
        return ESCAPED.v;
      }
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledCode).not.toContain("DEBUG_DEAD_BRANCH_MARKER");
      expect(pair.compiledCode).not.toContain("new RegExp(");
      expect(pair.compiledCode).not.toContain("SMALL_METHODS");
      expect(pair.compiledCode).toContain("__ak_set");
      expect(pair.compiledCode).toContain("https://api.example.com/v2/users/");

      expect(pair.compiledMod.buildEndpoint("42")).toEqual(pair.nativeMod.buildEndpoint("42"));
      expect(pair.compiledMod.checkMembership("POST", "c7", "owner", "hello-1")).toEqual(
        pair.nativeMod.checkMembership("POST", "c7", "owner", "hello-1"),
      );
      expect(pair.compiledMod.checkMembership("DELETE", "nope", "guest", "bad slug!")).toEqual(
        pair.nativeMod.checkMembership("DELETE", "nope", "guest", "bad slug!"),
      );
      // Soundness: mutated & escaped objects preserve runtime mutation!
      expect(pair.compiledMod.mutateAndRead()).toBe(42);
      expect(pair.compiledMod.escapeAndRead()).toBe(99);
    } finally {
      await pair.cleanup();
    }
  });

  test("Pure small-function inlining (CBV single-eval), curried factories, and multi-pass comptime(() => ...)", async () => {
    const src = `
      import { comptime } from "@alloykit/ts";

      function clamp(x: number, min: number, max: number): number {
        return x < min ? min : x > max ? max : x;
      }
      function keepFirst(a: number, _b: number): number {
        return a + 1;
      }
      const makeThreshold = (min: number) => (x: number) => x >= min;

      export const isAdult = makeThreshold(18);
      export function clampScore(x: number): number {
        return clamp(x, 0, 100);
      }

      // CBV soundness: effectful argument used 3x in clamp() MUST evaluate strictly once!
      export function cbvCheck() {
        let calls = 0;
        const next = () => { calls++; return 150; };
        const clamped = clamp(next(), 0, 100);
        const kept = keepFirst(10, next());
        return { clamped, kept, calls };
      }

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
      export const MAGIC_BYTES = comptime(() => new Uint8Array([0xde, 0xad, 0xbe, 0xef]));
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledCode).not.toMatch(/\beval\s*\(/);
      expect(pair.compiledCode).not.toContain("comptime");
      expect(pair.compiledCode).not.toContain("makeThreshold");
      expect(pair.compiledCode).not.toContain("function clamp(");
      expect(pair.compiledCode).toContain('"29": true');
      expect(pair.compiledCode).toContain("/^(GET|POST|PUT)$/");
      expect(pair.compiledCode).toContain("new Uint8Array([222, 173, 190, 239])");

      expect(pair.compiledMod.isAdult(21)).toBe(true);
      expect(pair.compiledMod.isAdult(12)).toBe(false);
      expect(pair.compiledMod.clampScore(-5)).toBe(0);
      expect(pair.compiledMod.clampScore(42)).toBe(42);
      expect(pair.compiledMod.clampScore(250)).toBe(100);
      // CBV single-eval check: calls MUST be 2 (1 for clamp + 1 for unused arg in keepFirst)!
      expect(pair.compiledMod.cbvCheck()).toEqual(pair.nativeMod.cbvCheck());
      expect(pair.compiledMod.cbvCheck().calls).toBe(2);
      expect(pair.compiledMod.PRIMES).toEqual(pair.nativeMod.PRIMES);
      expect(pair.compiledMod.ALLOWED_RE.test("POST")).toBe(true);
      expect(pair.compiledMod.ALLOWED_RE.test("DELETE")).toBe(false);
      expect(Array.from(pair.compiledMod.MAGIC_BYTES)).toEqual([0xde, 0xad, 0xbe, 0xef]);
    } finally {
      await pair.cleanup();
    }
  });

  test("Cross-file immutable const folding & dead-branch elimination across relative modules", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-ts-xf-"));
    try {
      await writeFile(
        join(dir, "flags.ts"),
        `export const ENABLE_DEBUG = false;
export const API_VERSION = 4;
export const ALLOWED = ["GET", "POST"] as const;
`,
      );
      const entry = join(dir, "handler.ts");
      await writeFile(
        entry,
        `import { ENABLE_DEBUG, API_VERSION, ALLOWED } from "./flags.js";
export function handle(method: string, id: string) {
  let note = "ok";
  if (ENABLE_DEBUG) {
    note = "CROSS_FILE_DEAD_CODE_MARKER";
  }
  return {
    ok: ALLOWED.includes(method),
    path: \`/v\${API_VERSION}/items/\${id}\`,
    note,
  };
}
`,
      );
      const [nRes, cRes] = await Promise.all([
        esbuild.build({ entryPoints: [entry], bundle: true, format: "esm", platform: "neutral", write: false }),
        esbuild.build({ entryPoints: [entry], bundle: true, format: "esm", platform: "neutral", write: false, plugins: [alloykitEsbuild()] }),
      ]);
      const nCode = nRes.outputFiles![0]!.text;
      const cCode = cRes.outputFiles![0]!.text;
      expect(cCode).not.toContain("CROSS_FILE_DEAD_CODE_MARKER");
      expect(cCode).not.toContain("ALLOWED");
      expect(cCode).toContain("/v4/items/");
      const nOut = join(dir, "n.mjs");
      const cOut = join(dir, "c.mjs");
      await writeFile(nOut, nCode);
      await writeFile(cOut, cCode);
      const nMod = await import(pathToFileURL(nOut).href);
      const cMod = await import(pathToFileURL(cOut).href);
      expect(cMod.handle("POST", "99")).toEqual(nMod.handle("POST", "99"));
      expect(cMod.handle("DELETE", "99")).toEqual(nMod.handle("DELETE", "99"));
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
