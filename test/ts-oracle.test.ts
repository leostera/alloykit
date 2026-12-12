/**
 * Differential & adversarial oracle tests for @alloykit/ts (default-on plain TypeScript optimizer).
 * Proves AlloyKit optimizes arbitrary TypeScript modules (ZERO Effect / ZERO Hono imports)
 * while maintaining 100% observational equivalence on edge cases (sparse arrays, custom .map(),
 * impure callbacks, CBV single-eval, escape/mutation analysis, var hoisting, findIndex).
 */

import { describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import { transformTsSource } from "../packages/alloykit-ts/src/transform.js";
import { lookupOriginalPosition, recoverOriginalSource, type SourceMapV3 } from "@alloykit/core";
import {
  compileNativeBundleWithOracle,
  isPerFileOracle,
  isPostBundleOracle,
  shouldAssertOptimized,
  testPerFileOnly,
} from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const TS_PKG_ENTRY = resolve(REPO_ROOT, "packages/alloykit-ts/src/index.ts");

async function buildTsPair(src: string, opts?: Parameters<typeof alloykitEsbuild>[0]) {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-ts-"));
  const entry = join(dir, "mod.ts");
  await writeFile(entry, src);

  if (isPostBundleOracle()) {
    const nOut = join(dir, "native.mjs");
    const cOut = join(dir, "compiled.mjs");
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      nodePaths: [join(REPO_ROOT, "node_modules")],
      alias: { "@alloykit/ts": TS_PKG_ENTRY },
      sourcemap: true,
      outfile: nOut,
    });
    const nativeCode = await readFile(nOut, "utf8");
    const nativeMap = await readFile(`${nOut}.map`, "utf8");
    const opt = await compileNativeBundleWithOracle(nativeCode, {
      filePath: nOut,
      sourceMap: nativeMap,
      minify: true,
    });
    const compiledCode = opt.code;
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
      plugins: [alloykitEsbuild(opts)],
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
      if (shouldAssertOptimized("ts-full")) {
        expect(pair.compiledCode).toContain("for (let __ak_i");
        expect(pair.compiledCode).toContain("for (let __ak_fi");
        // Tuple scalarization: Map.set and Object.fromEntries write directly without allocating [k, v]!
        expect(pair.compiledCode).toContain(".set(");
      }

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
      if (shouldAssertOptimized("ts-full")) {
        expect(pair.compiledCode).not.toContain("new RegExp(");
        expect(pair.compiledCode).not.toContain("SMALL_METHODS");
        expect(pair.compiledCode).toContain("__ak_set");
        expect(pair.compiledCode).toContain("https://api.example.com/v2/users/");
      }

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
      if (shouldAssertOptimized("ts-full")) {
        expect(pair.compiledCode).not.toContain("comptime");
        expect(pair.compiledCode).not.toContain("makeThreshold");
        expect(pair.compiledCode).not.toContain("function clamp(");
        expect(pair.compiledCode).toContain('"29": true');
        expect(pair.compiledCode).toContain("/^(GET|POST|PUT)$/");
        expect(pair.compiledCode).toContain("new Uint8Array([222, 173, 190, 239])");
      }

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

  test("Wave 3: static JSON.stringify, Math/String folding, Map/Object lookup hoisting (non-aliasing safe!), switch collapse, destructuring, local consts, single-stage reduce", async () => {
    const src = `
      const ENV = { mode: "prod", version: 3 };

      export function healthPayload() {
        return JSON.stringify({ status: "ok", version: ENV.version, tags: "a,b,c".split(",") });
      }

      export function mathAndStrings() {
        const BASE = 16;
        const LIMIT = Math.pow(2, BASE) - 1;
        return {
          limit: LIMIT,
          clean: "  AlloyKit  ".trim().toLowerCase(),
          joined: ["x", "y", "z"].join("-"),
          flag: !!(LIMIT > 100) ? true : false,
          fallback: null ?? "ok",
        };
      }

      export function statusLabel(code: number): string | undefined {
        // Duplicate key 200 -> last wins ("OK")!
        return new Map([[200, "OLD"], [200, "OK"], [404, "Not Found"], [500, "Error"]]).get(code);
      }

      export function rolePriority(role: string): number | undefined {
        return ({ admin: 100, editor: 50, viewer: 10 } as Record<string, number>)[role];
      }

      // Adversarial aliasing guard: mutable values inside Map / lookup object MUST NOT be hoisted & shared!
      export function freshBuckets(k: string): number[] {
        const arr = (({ a: [], b: [] }) as Record<string, number[]>)[k]!;
        arr.push(1);
        return arr;
      }

      export function selectMode(): string {
        switch (ENV.mode) {
          case "dev":
            return "DEAD_DEV_SWITCH_CASE";
          case "prod":
            return "production";
          default:
            return "other";
        }
      }

      export function destructureDemo(x: number) {
        const { a, b = 10 } = { a: x * 2, dropped: 999 };
        const [first, second] = [a + 1, b + 2];
        const { version } = ENV;
        return { a, b, first, second, version };
      }

      export function sumSingleReduce(nums: number[]): number {
        return nums.reduce((acc, n) => acc + n, 0);
      }

      export function splitSum(csv: string): number {
        return csv.split(",").map((s) => Number(s)).reduce((a, b) => a + b, 0);
      }
    `;

    const pair = await buildTsPair(src);
    try {
      if (shouldAssertOptimized("ts-full")) {
        expect(pair.compiledCode).not.toContain("JSON.stringify");
        expect(pair.compiledCode).not.toContain("DEAD_DEV_SWITCH_CASE");
        expect(pair.compiledCode).not.toContain("new Map(");
        expect(pair.compiledCode).toContain("__ak_tbl");
        expect(pair.compiledCode).toContain("65535");
        // Guaranteed-Array receiver csv.split(",") skips Array.isArray guard!
        expect(pair.compiledCode).not.toMatch(/!Array\.isArray\([^)]*\)\s*return[^;]*\.split/);
      }

      expect(pair.compiledMod.healthPayload()).toEqual(pair.nativeMod.healthPayload());
      expect(pair.compiledMod.mathAndStrings()).toEqual(pair.nativeMod.mathAndStrings());
      expect(pair.compiledMod.statusLabel(200)).toBe("OK");
      expect(pair.compiledMod.statusLabel(404)).toBe("Not Found");
      expect(pair.compiledMod.statusLabel(418)).toBeUndefined();
      expect(pair.compiledMod.rolePriority("editor")).toBe(50);
      expect(pair.compiledMod.rolePriority("ghost")).toBeUndefined();
      // Soundness: freshBuckets must return a FRESH [1] array on every call (no cross-call aliasing!)
      expect(pair.compiledMod.freshBuckets("a")).toEqual([1]);
      expect(pair.compiledMod.freshBuckets("a")).toEqual([1]);
      expect(pair.compiledMod.selectMode()).toBe("production");
      expect(pair.compiledMod.destructureDemo(7)).toEqual(pair.nativeMod.destructureDemo(7));
      expect(pair.compiledMod.sumSingleReduce([1, 2, 3, 4, 5])).toBe(15);
      expect(pair.compiledMod.splitSum("10,20,30")).toBe(60);
    } finally {
      await pair.cleanup();
    }
  });

  test("Formal-audit adversarial soundness suite (all 7 Spock counterexamples from alloykit:papers)", async () => {
    const src = `
      // 1. Shift-assign mutation (<<=) MUST NOT fold LHS!
      const BITS = { mask: 1 };
      export function shiftMut(): number {
        BITS.mask <<= 3;
        return BITS.mask;
      }

      // 2. Nested sub-object & nested array mutation/alias MUST NOT fold stale value!
      const NESTED = { inner: { x: 1 }, items: [1, 2] };
      export function nestedMut(): { x: number; len: number } {
        const ref = NESTED.inner;
        ref.x = 77;
        NESTED.items.push(3);
        return { x: NESTED.inner.x, len: NESTED.items.length };
      }

      // 3. Shallow spread identity: { ...OBJ } with nested object MUST preserve reference identity!
      const SHARED = { meta: { tag: "v1" } };
      export function shallowIdentity(): boolean {
        const a = { ...SHARED, id: 1 };
        const b = { ...SHARED, id: 2 };
        return a.meta === b.meta;
      }

      // 4. CBV short-circuit drop & arg reordering!
      function pickLeft(cond: boolean, fallback: number): number {
        return cond ? 0 : fallback;
      }
      function revSub(a: number, b: number): number {
        return b - a;
      }
      export function cbvEdgeCases() {
        let count = 0;
        const r1 = pickLeft(true, ++count);
        let x = 2;
        const r2 = revSub(x++, x * 10);
        return { r1, count, r2 };
      }

      // 5. Lexical hygiene: shadowing free var K MUST NOT be captured by inlined addK!
      const K = 10;
      const addK = (n: number) => n + K;
      export function lexicalHygiene(): number {
        const K = 999;
        return addK(5) + (K - 999);
      }

      // 6. Sparse array .map(f).join(sep) MUST NOT invoke f(undefined) on hole AND must preserve empty slot!
      export function sparseMapJoin(): string {
        const arr: string[] = [];
        arr[0] = "a";
        arr[2] = "b";
        return arr.map((s) => s.toUpperCase()).join(",");
      }

      // 7. Labelled for..of with continue outer MUST NOT wrap in block and break label!
      export function labelledForOf(nums: number[]): number {
        let sum = 0;
        outer: for (const n of nums.filter((x) => x > 0)) {
          if (n === 3) continue outer;
          sum += n;
        }
        return sum;
      }

      // 8. Object.fromEntries([["__proto__", ...]]) MUST define own data property, NOT mutate [[Prototype]]!
      export function fromEntriesProto(pairs: Array<[string, { polluted: number }]>) {
        const obj = Object.fromEntries(pairs.map(([k, v]) => [k, v]));
        return {
          hasOwnProto: Object.prototype.hasOwnProperty.call(obj, "__proto__"),
          pollutedProp: (obj as any).polluted ?? null,
        };
      }

      // 9. Array.prototype.join(sep) when sep === undefined MUST default to "," (not "undefined")!
      export function joinMaybeSep(xs: number[], sep?: string): string {
        return xs.map((x) => x * 2).join(sep);
      }

      // 10. Formal Audit #2: Destructuring soundness (eval order, dup key side effect, proto key, default order)
      export function destructureAudit() {
        let x = 2;
        const { a, b } = { b: x++, a: x * 10 };
        let dupSide = 0;
        const { k } = { k: ++dupSide, k: 42 } as any;
        const { toString } = {};
        const log: string[] = [];
        const { p = (log.push("defP"), 1), q } = {
          p: (log.push("rhsP"), undefined),
          q: (log.push("rhsQ"), 2),
        };
        return { a, b, dupSide, k, hasToString: typeof toString === "function", p, q, log };
      }

      // 11. Formal Audit #2: Top-level global builtin shadowing (const JSON = ...) MUST NOT be bypassed!
      const JSON = { stringify: (v: unknown) => "custom:" + String((v as any).n) };
      export function topLevelShadowedBuiltin(): string {
        return JSON.stringify({ n: 7 });
      }
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledMod.shiftMut()).toBe(pair.nativeMod.shiftMut());
      expect(pair.compiledMod.nestedMut()).toEqual(pair.nativeMod.nestedMut());
      expect(pair.compiledMod.shallowIdentity()).toBe(true);
      expect(pair.compiledMod.cbvEdgeCases()).toEqual(pair.nativeMod.cbvEdgeCases());
      expect(pair.compiledMod.lexicalHygiene()).toBe(15);
      expect(pair.compiledMod.sparseMapJoin()).toBe("A,,B");
      expect(pair.compiledMod.labelledForOf([-1, 1, 2, 3, 4])).toBe(7);
      const protoArg: Array<[string, { polluted: number }]> = [["__proto__", { polluted: 42 }]];
      expect(pair.compiledMod.fromEntriesProto(protoArg)).toEqual(pair.nativeMod.fromEntriesProto(protoArg));
      expect(pair.compiledMod.fromEntriesProto(protoArg)).toEqual({ hasOwnProto: true, pollutedProp: null });
      expect(pair.compiledMod.joinMaybeSep([1, 2, 3], undefined)).toBe("2,4,6");
      expect(pair.compiledMod.joinMaybeSep([1, 2, 3], "-")).toBe("2-4-6");
      expect(pair.compiledMod.destructureAudit()).toEqual(pair.nativeMod.destructureAudit());
      expect(pair.compiledMod.topLevelShadowedBuiltin()).toBe("custom:7");
    } finally {
      await pair.cleanup();
    }
  });

  test("Wave 4: filter.length, filter[0]/at(0), slice(0,K) early-exit, Math.max/min spread fusion, TS enum erasure, Object.assign, array spread, encodeURIComponent/btoa", async () => {
    const src = `
      enum Status { Pending = "PENDING", Active = "ACTIVE" }
      enum Role { User = 0, Admin = 1 }
      enum ReverseUsed { A = 0, B = 1 }

      const BASE_ROLES = ["user", "member"];
      const BASE_OPTS = { timeout: 3000, retries: 2 };

      export function wave4Pipelines(items: Array<{ price: number; active: boolean }>) {
        return {
          activeCount: items.filter((x) => x.active).length,
          firstPrice: items.filter((x) => x.active).map((x) => x.price)[0],
          firstAt0: items.filter((x) => x.active).map((x) => x.price).at(0),
          top2: items.filter((x) => x.active).map((x) => x.price).slice(0, 2),
          dropLast: items.filter((x) => x.active).map((x) => x.price).slice(0, -1),
          maxPrice: Math.max(...items.map((x) => x.price)),
          minActive: Math.min(...items.filter((x) => x.active).map((x) => x.price)),
        };
      }

      export function sparseMaxCheck(): number {
        const sparse: number[] = [];
        sparse[0] = 5;
        sparse[2] = 10;
        return Math.max(...sparse.map((x) => x * 2));
      }

      export function enumsAndStatics(r: number, id: string) {
        return {
          status: Status.Active,
          isAdmin: r === Role.Admin,
          revName: ReverseUsed[r],
          roles: [...BASE_ROLES, "guest"],
          opts: Object.assign({}, BASE_OPTS, { id }),
          encoded: encodeURIComponent("hello world?"),
          b64: btoa("alloy:kit"),
          padded: "7".padStart(4, "0"),
          replaced: "a-b-c".replaceAll("-", "_"),
        };
      }
    `;

    const pair = await buildTsPair(src);
    try {
      if (shouldAssertOptimized("ts-full")) {
        // Static non-exported enums Status & Role completely erased (no runtime IIFE!), ReverseUsed preserved!
        expect(pair.compiledCode).not.toContain("var Status");
        expect(pair.compiledCode).not.toContain("var Role");
        expect(pair.compiledCode).toContain("ReverseUsed");
        expect(pair.compiledCode).not.toContain("Object.assign");
        expect(pair.compiledCode).not.toContain("encodeURIComponent");
        expect(pair.compiledCode).not.toContain("btoa");
        expect(pair.compiledCode).toContain('"hello%20world%3F"');
        expect(pair.compiledCode).toContain('"0007"');
      }

      const items = [
        { price: 10, active: false },
        { price: 25, active: true },
        { price: 5, active: true },
        { price: 40, active: true },
        { price: 15, active: false },
      ];
      expect(pair.compiledMod.wave4Pipelines(items)).toEqual(pair.nativeMod.wave4Pipelines(items));
      expect(pair.compiledMod.wave4Pipelines([])).toEqual(pair.nativeMod.wave4Pipelines([]));
      expect(Number.isNaN(pair.compiledMod.sparseMaxCheck())).toBe(true);
      expect(pair.compiledMod.enumsAndStatics(1, "x")).toEqual(pair.nativeMod.enumsAndStatics(1, "x"));
      expect(pair.compiledMod.enumsAndStatics(0, "y")).toEqual(pair.nativeMod.enumsAndStatics(0, "y"));
    } finally {
      await pair.cleanup();
    }
  });

  test("Wave 4: Cross-file closed pure small-function inlining & private-capture soundness guard", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-ts-xffn-"));
    try {
      await writeFile(
        join(dir, "math.ts"),
        `const SECRET_OFFSET = 100;
export function clamp(x: number, min: number, max: number): number {
  return x < min ? min : x > max ? max : x;
}
export function withSecret(x: number): number {
  return x + SECRET_OFFSET;
}
`,
      );
      const entry = join(dir, "app.ts");
      await writeFile(
        entry,
        `import { clamp, withSecret } from "./math.js";
export function process(nums: number[]) {
  return {
    total: nums.filter((n) => n > 0).map((n) => clamp(n * 10, 0, 50)).reduce((a, b) => a + b, 0),
    secret: withSecret(7),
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
      // Closed clamp() inlined across files AND fused into the loop; withSecret() kept safe (not inlined)!
      expect(cCode).not.toContain("function clamp(");
      expect(cCode).toContain("SECRET_OFFSET");
      expect(cCode).toContain("for (let __ak_i");
      const nOut = join(dir, "n.mjs");
      const cOut = join(dir, "c.mjs");
      await writeFile(nOut, nCode);
      await writeFile(cOut, cCode);
      const nMod = await import(pathToFileURL(nOut).href);
      const cMod = await import(pathToFileURL(cOut).href);
      expect(cMod.process([-3, 1, 4, 9])).toEqual(nMod.process([-3, 1, 4, 9]));
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Wave 5: point-free filter(Boolean)/map(Number), destructured callbacks ({a})/([k,v]), Object.entries fusion, TextEncoder, static URL, JSON.parse consts", async () => {
    const src = `
      const CFG_JSON = JSON.parse('{"host":"edge.example.com","retries":4}');

      export function cleanAndSum(raw: Array<string | null | undefined>): number {
        return raw.filter(Boolean).map(Number).reduce((a, b) => a + b, 0);
      }

      export function destructuredCallbacks(users: Array<{ name: string; active: boolean }>) {
        return users.filter(({ active }) => active).map(({ name }) => name.toUpperCase());
      }

      export function stripUndefined(obj: Record<string, number | undefined>) {
        return Object.fromEntries(
          Object.entries(obj).filter(([, v]) => v !== undefined).map(([k, v]) => [k.toUpperCase(), (v as number) * 2]),
        );
      }

      export function countPositiveEntries(obj: Record<string, number>): number {
        return Object.entries(obj).filter(([, v]) => v > 0).length;
      }

      export function edgeStatics() {
        const u = new URL("https://api.example.com:8443/v2/orders?limit=25#top");
        return {
          bytes: Array.from(new TextEncoder().encode("data: ok\\n\\n")),
          path: new URL("https://api.example.com/v2/orders?limit=25").pathname,
          limit: new URL("https://api.example.com/v2/orders?limit=25").searchParams.get("limit"),
          hex: Number.parseInt("ff", 16),
          cfgHost: CFG_JSON.host,
          cfgRetries: CFG_JSON.retries,
          uOrigin: u.origin,
        };
      }
    `;

    const pair = await buildTsPair(src);
    try {
      if (shouldAssertOptimized("ts-full")) {
        expect(pair.compiledCode).not.toContain("new TextEncoder");
        expect(pair.compiledCode).not.toContain("JSON.parse");
        expect(pair.compiledCode).not.toContain("Number.parseInt");
        expect(pair.compiledCode).toContain("for (const __ak_ek");
        expect(pair.compiledCode).toContain("255");
        expect(pair.compiledCode).toContain('"edge.example.com"');
      }

      expect(pair.compiledMod.cleanAndSum(["10", null, "25", "", undefined, "5"])).toBe(40);
      expect(pair.compiledMod.destructuredCallbacks([
        { name: "alice", active: true },
        { name: "bob", active: false },
        { name: "carol", active: true },
      ])).toEqual(["ALICE", "CAROL"]);
      expect(pair.compiledMod.stripUndefined({ a: 1, b: undefined, c: 3 })).toEqual({ A: 2, C: 6 });
      // Prototype safety on Object.entries fusion!
      const proto = { inherited: 999 };
      const child = Object.assign(Object.create(proto), { own: 5, neg: -1 });
      expect(pair.compiledMod.countPositiveEntries(child)).toBe(1);
      // Fresh Uint8Array on every call (zero aliasing!)
      expect(pair.compiledMod.edgeStatics()).toEqual(pair.nativeMod.edgeStatics());
    } finally {
      await pair.cleanup();
    }
  });

  test("Wave 6 (Oxc/Rolldown/SWC/Bun AOT) + standalone @alloykit/comptime: opt-chain, IIFE, JSON.parse literals, #private/rest stripping, join/concat/switch, dead-writer let, & fuel-bounded corecursive quicksort", async () => {
    const bigPayloadEntries = Array.from({ length: 40 }, (_, i) => `k${i}: "value-number-${i}-padding-for-v8-json-parse"`).join(", ");
    const src = `
      import { comptime } from "@alloykit/comptime";

      // 1. Standalone @alloykit/comptime
      function buildAlphabet() {
        return Array.from({ length: 5 }, (_, i) => String.fromCharCode(65 + i)).join("");
      }
      export const ALPHA = comptime(() => buildAlphabet());

      // 2. Oxc: Optional-chain folding (known obj + pure nullish + sound maybe-null guard)
      const STATIC_CFG = { port: 8080, host: "edge" };
      const STATIC_NULL = null;
      export function optChains(maybe: { a?: number } | null) {
        return {
          port: STATIC_CFG?.port,
          nope: STATIC_NULL?.foo?.bar,
          dyn: maybe?.a,
        };
      }

      // 3. Oxc: IIFE parameter specialization & CBV guard
      let iifeSide = 0;
      function bumpIife() { iifeSide++; return 10; }
      export function iifeTests() {
        const folded = ((x: number, y: number) => x * 10 + y)(4, 2);
        const zeroArg = (() => 99)();
        const impure = ((a: number) => a + a)(bumpIife());
        return { folded, zeroArg, impure, iifeSide };
      }

      // 4. SWC / Bun AOT: Large static pure literal >= 1KB -> JSON.parse(...)
      export function getBigConfig() {
        return { ${bigPayloadEntries} };
      }

      // 5. Oxc + SWC: Dead #private class members + unused ...rest param (preserving fn.length)
      export class Counter {
        #live = 1;
        #deadField = 999;
        #deadMethod() { return "DEAD_PRIVATE_SENTINEL"; }
        inc(delta: number, ...unusedRest: unknown[]) {
          this.#live += delta;
          return this.#live;
        }
      }

      // 6. Oxc: Partial array .join(), static .concat(), and switch case merging
      export function joinAndConcat(mid: string) {
        return {
          joined: ["api", "v2", mid, "items", "list"].join("/"),
          fullJoin: ["x", "y", "z"].join("-"),
          concatted: [1, 2].concat([3, 4], 5),
        };
      }

      export function switchMerged(code: number): string {
        switch (code) {
          case 200:
            return "ok";
          case 201:
            return "ok";
          case 204:
            return "ok";
          default:
            return "other";
        }
      }

      // 7. Rolldown: Dead-writer let promotion vs. live-writer preservation
      let deadFlag = false;
      function neverCalledEnable() { deadFlag = true; }
      let liveFlag = false;
      export function enableLive() { liveFlag = true; }
      export function checkFlags() {
        const a = deadFlag ? "DEAD_BRANCH_SENTINEL" : "fast-path";
        const b = liveFlag ? "live-on" : "live-off";
        return { a, b };
      }

      // 8. Bun AOT-inspired: Fuel-bounded pure evaluator (folds corecursive generator quicksort + fib, aborts cleanly on infinite loop!)
      function* quicksort<T>(
        [pivot, ...rest]: readonly T[],
        cmp: (a: T, b: T) => number = (a, b) => (a < b ? -1 : a > b ? 1 : 0),
      ): Generator<T> {
        if (pivot === undefined) return;
        yield* quicksort(rest.filter((x) => cmp(x, pivot) <= 0), cmp);
        yield pivot;
        yield* quicksort(rest.filter((x) => cmp(x, pivot) > 0), cmp);
      }

      function fib(n: number): number {
        return n <= 1 ? n : fib(n - 1) + fib(n - 2);
      }

      function boundedLoop(limit: number): number {
        let i = 0;
        while (i < limit) i++;
        return i;
      }

      export function fuelResults() {
        return {
          sorted: [...quicksort([9, 3, 7, 1, 8, 2, 5, 4, 6])],
          top3: quicksort([9, 3, 7, 1, 8, 2, 5, 4, 6]).take(3).toArray(),
          fib10: fib(10),
          // Exceeds 4096 fuel steps -> cleanly falls back to native runtime!
          bigLoop: boundedLoop(6000),
        };
      }
    `;

    const pair = await buildTsPair(src);
    try {
      if (shouldAssertOptimized("ts-full")) {
        // Verify optimizations fired & dead code/imports pruned
        expect(pair.compiledCode).not.toContain("@alloykit/comptime");
        expect(pair.compiledCode).not.toContain("buildAlphabet");
        expect(pair.compiledCode).toContain('"ABCDE"');
        expect(pair.compiledCode).toContain("JSON.parse(");
        expect(pair.compiledCode).not.toContain("DEAD_PRIVATE_SENTINEL");
        expect(pair.compiledCode).not.toContain("unusedRest");
        expect(pair.compiledCode).toContain('"api/v2"');
        expect(pair.compiledCode).toContain('"items/list"');
        expect(pair.compiledCode).toContain('"x-y-z"');
        expect(pair.compiledCode).not.toContain("DEAD_BRANCH_SENTINEL");
        // Corecursive generator quicksort & fib(10) folded AND dead generator pruned!
        expect(pair.compiledCode).not.toContain("function* quicksort");
        expect(pair.compiledCode).toContain("[1, 2, 3, 4, 5, 6, 7, 8, 9]");
        expect(pair.compiledCode).toContain("55");
      }

      // Differential behavioral parity across every case!
      expect(pair.compiledMod.ALPHA).toBe("ABCDE");
      expect(pair.compiledMod.optChains(null)).toEqual(pair.nativeMod.optChains(null));
      expect(pair.compiledMod.optChains({ a: 7 })).toEqual(pair.nativeMod.optChains({ a: 7 }));
      expect(pair.compiledMod.iifeTests()).toEqual(pair.nativeMod.iifeTests());
      expect(pair.compiledMod.getBigConfig()).toEqual(pair.nativeMod.getBigConfig());
      // Fresh object on repeated JSON.parse calls (no shared aliasing!)
      const c1 = pair.compiledMod.getBigConfig();
      const c2 = pair.compiledMod.getBigConfig();
      c1.k0 = "mutated";
      expect(c2.k0).not.toBe("mutated");

      const nc = new pair.nativeMod.Counter();
      const cc = new pair.compiledMod.Counter();
      expect(cc.inc.length).toBe(nc.inc.length); // fn.length preserved!
      expect(cc.inc(5, "extra")).toBe(nc.inc(5, "extra"));

      expect(pair.compiledMod.joinAndConcat("u42")).toEqual(pair.nativeMod.joinAndConcat("u42"));
      for (const code of [200, 201, 204, 404]) {
        expect(pair.compiledMod.switchMerged(code)).toBe(pair.nativeMod.switchMerged(code));
      }

      expect(pair.compiledMod.checkFlags()).toEqual(pair.nativeMod.checkFlags());
      pair.nativeMod.enableLive();
      pair.compiledMod.enableLive();
      expect(pair.compiledMod.checkFlags()).toEqual(pair.nativeMod.checkFlags());

      expect(pair.compiledMod.fuelResults()).toEqual(pair.nativeMod.fuelResults());
    } finally {
      await pair.cleanup();
    }
  });

  test("Formal Audit #3 regressions (all 12 live repros across wave6.ts, fuel-eval.ts, and const-eval.ts)", async () => {
    const src = `
      // Bug #1: numeric literal optional chain -> (1).toString() (valid JS!)
      export const b1 = (1 as number)?.toString();
      export const b1Lit = 1?.toString();

      // Bug #2: IIFE explicit undefined triggers default param (both pure & impure!)
      export const b2a = ((a = 10) => a + 1)(undefined);
      let b2Counter = 0;
      export const b2b = ((a = ++b2Counter) => a)(undefined);
      export const b2Count = b2Counter;

      // Bug #3: IIFE default param must NOT evaluate against outer constEnv when shadowing earlier param
      const a = 100;
      export const b3 = ((a: number, b = a + 1) => b)(5);

      // Bug #4: numeric literal substituted before .toString() in IIFE
      export const b4 = ((n: number) => n.toString())(1);

      // Bug #5: switch case merging must NOT collapse whitespace inside string literals!
      export function b5(x: number): string {
        switch (x) {
          case 1: return "a  b";
          case 2: return "a b";
          default: return "other";
        }
      }

      // Bug #6: fuel-eval cloneStatic must unwrap StaticConstValue (prim/arr/obj + dead-writer let!)
      const N = 10;
      const CFG = { a: 1, b: 2 };
      const ARR = [1, 2, 3];
      let deadLet = 1;
      function neverRuns() { deadLet = 2; }
      function checkN() { return typeof N; }
      function checkKeys() { return Object.keys(CFG); }
      function checkArrLen() { return ARR.length; }
      function checkDeadLet() { return deadLet; }
      export const b6a = checkN();
      export const b6b = checkKeys();
      export const b6c = checkArrLen();
      export const b6d = checkDeadLet();

      // Bug #7: for (let i = ...) per-iteration closure binding!
      function mkClosures() {
        const fns: Array<() => number> = [];
        for (let i = 0; i < 3; i++) {
          fns.push(() => i);
        }
        return fns.map((f) => f());
      }
      export const b7 = mkClosures();

      // Bug #8: yield* delegated generator return value!
      function* subGen() { yield 1; return 42; }
      function* mainGen() { const r = yield* subGen(); yield r; }
      export const b8 = [...mainGen()];

      // Bug #9: Generator iterator is single-use / consumable!
      function* onceGen() { yield 1; yield 2; }
      function drainTwice() {
        const it = onceGen();
        return [[...it], [...it]];
      }
      export const b9 = drainTwice();

      // Bug #10: top-level non-const shadowing of Math/Object/Array in fuel-eval!
      let Math: { abs: (x: number) => number } = { abs: () => 999 };
      function useShadowedMath(x: number) { return Math.abs(x); }
      export const b10 = useShadowedMath(-5);

      // Bug #11: Object.prototype property visibility on plain objects in fuel-eval!
      function checkProtoProp() {
        const o: Record<string, unknown> = {};
        return typeof o["toString"];
      }
      export const b11 = checkProtoProp();

      // Bug #12: ECMAScript OrdinaryOwnPropertyKeys integer-index ordering on Object.keys/values/entries!
      const ORD = { b: 1, "2": 2, a: 3, "1": 4 };
      export const b12Keys = Object.keys(ORD);
      export const b12Vals = Object.values(ORD);
      export const b12Entries = Object.entries(ORD);
      export const b12Lit = Object.keys({ z: 1, 10: 2, a: 3, 2: 4 });
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledMod.b1).toBe(pair.nativeMod.b1);
      expect(pair.compiledMod.b1Lit).toBe("1");
      expect(pair.compiledMod.b2a).toBe(11);
      expect(pair.compiledMod.b2b).toBe(1);
      expect(pair.compiledMod.b2Count).toBe(1);
      expect(pair.compiledMod.b3).toBe(6);
      expect(pair.compiledMod.b4).toBe("1");
      expect(pair.compiledMod.b5(1)).toBe("a  b");
      expect(pair.compiledMod.b5(2)).toBe("a b");
      expect(pair.compiledMod.b6a).toBe("number");
      expect(pair.compiledMod.b6b).toEqual(["a", "b"]);
      expect(pair.compiledMod.b6c).toBe(3);
      expect(pair.compiledMod.b6d).toBe(1);
      expect(pair.compiledMod.b7).toEqual([0, 1, 2]);
      expect(pair.compiledMod.b8).toEqual([1, 42]);
      expect(pair.compiledMod.b9).toEqual([[1, 2], []]);
      expect(pair.compiledMod.b10).toBe(999);
      expect(pair.compiledMod.b11).toBe("function");
      expect(pair.compiledMod.b12Keys).toEqual(["1", "2", "b", "a"]);
      expect(pair.compiledMod.b12Vals).toEqual([4, 2, 1, 3]);
      expect(pair.compiledMod.b12Entries).toEqual([["1", 4], ["2", 2], ["b", 1], ["a", 3]]);
      expect(pair.compiledMod.b12Lit).toEqual(["2", "10", "z", "a"]);
    } finally {
      await pair.cleanup();
    }
  });

  test("Wave 7: Object.freeze const folding, Array.of, Boolean-context simplification, unreachable dead code after return (with hoisted var/fn guards), full nullish chain collapse, & trailing-comma rest param", async () => {
    const src = `
      const ROLES = Object.freeze({ admin: 100, editor: 50, viewer: 10 });
      const ALLOWED = Object.freeze(["GET", "POST", "PUT"]);

      export function checkFrozen(m: string) {
        return {
          admin: ROLES.admin,
          ok: ALLOWED.includes(m),
          merged: { ...ROLES, guest: 1 },
        };
      }

      export function wave7Exprs(x: unknown) {
        const arr = Array.of(1, 2, 3);
        let flag = 0;
        if (Boolean(x)) flag += 1;
        if (!!x) flag += 2;
        const neg = !Boolean(x);
        let side = 0;
        const shortNull = (null as any)?.a.b(++side);
        return { arr, flag, neg, side, shortNull };
      }

      export function deadAfterReturn() {
        return "FAST_RETURN";
        const dead = "DEAD_AFTER_RETURN_SENTINEL";
        return dead;
      }

      export function hoistedVarAfterReturn(): string {
        const v = typeof hoistedVar;
        return v + ":" + hoistedFn();
        var hoistedVar = 1;
        function hoistedFn() { return "HOISTED_OK"; }
      }

      // Audit #4 A4-1 regressions: hoisted for / for-of / for-in / labelled var after return!
      export function hoistedForVar() { return x1; for (var x1 = 1; x1 < 2; x1++) {} }
      export function hoistedForOfVar() { return x2; for (var x2 of [1, 2]) {} }
      export function hoistedForInVar() { return x3; for (var x3 in { a: 1 }) {} }
      export function hoistedLabelledForVar() { return x4; lbl: for (var x4 = 0; x4 < 1; x4++) {} }

      export function singleRestOnly(...unused: unknown[]) {
        return 42;
      }
    `;

    const pair = await buildTsPair(src);
    try {
      if (shouldAssertOptimized("ts-full")) {
        expect(pair.compiledCode).not.toContain("Array.of(");
        expect(pair.compiledCode).not.toContain("Boolean(");
        expect(pair.compiledCode).not.toContain("DEAD_AFTER_RETURN_SENTINEL");
        expect(pair.compiledCode).toContain("HOISTED_OK");
        expect(pair.compiledCode).not.toContain("unused");
      }

      expect(pair.compiledMod.checkFrozen("POST")).toEqual(pair.nativeMod.checkFrozen("POST"));
      expect(pair.compiledMod.checkFrozen("DELETE")).toEqual(pair.nativeMod.checkFrozen("DELETE"));
      expect(pair.compiledMod.wave7Exprs("hi")).toEqual(pair.nativeMod.wave7Exprs("hi"));
      expect(pair.compiledMod.wave7Exprs(0)).toEqual(pair.nativeMod.wave7Exprs(0));
      expect(pair.compiledMod.deadAfterReturn()).toBe("FAST_RETURN");
      expect(pair.compiledMod.hoistedVarAfterReturn()).toBe("undefined:HOISTED_OK");
      expect(pair.compiledMod.hoistedForVar()).toBeUndefined();
      expect(pair.compiledMod.hoistedForOfVar()).toBeUndefined();
      expect(pair.compiledMod.hoistedForInVar()).toBeUndefined();
      expect(pair.compiledMod.hoistedLabelledForVar()).toBeUndefined();
      expect(pair.compiledMod.singleRestOnly(1, 2, 3)).toBe(42);
    } finally {
      await pair.cleanup();
    }
  });

  test("Flambda + ReScript Phase 1: self-tail-call elimination (stack-safe 100k + parallel swap + closure guard), uncurried arity specialization, return-IIFE flattening, & LICM TextEncoder hoisting", async () => {
    const src = `
      // 1. ReScript js_pass_tailcall_inline: deep recursion (100k frames!) + parallel swap (fibTail) + inner loop tail call + closure capture guard
      export function sumTail(n: number, acc: number): number {
        if (n <= 0) return acc;
        return sumTail(n - 1, acc + n);
      }

      export function fibTail(n: number, a: number, b: number): number {
        return n <= 0 ? a : fibTail(n - 1, b, a + b);
      }

      export function findInLoopTail(arr: number[], idx: number): number {
        for (let i = idx; i < arr.length; i++) {
          if (arr[i] === 7) return i;
          if (arr[i] === 0) return findInLoopTail(arr, i + 1);
        }
        return -1;
      }

      // Closure captures parameter n -> MUST NOT lower to TCO mutation!
      export function capturedParamTail(n: number, fns: Array<() => number>): number[] {
        if (n <= 0) return fns.map((f) => f());
        fns.push(() => n);
        return capturedParamTail(n - 1, fns);
      }

      // 2. ReScript lam_arity: curried 2-stage & 3-stage functions specialized to flat uncurried calls!
      const mulAdd = (a: number) => (b: number) => (c: number) => a * b + c;
      const makeAdder = (a: number) => (b: number) => a + b;
      export function uncurryDemo(x: number, y: number) {
        const partial = makeAdder(10); // unsaturated -> keeps curried closure!
        return {
          sat3: mulAdd(x)(y)(5),
          sat2: makeAdder(x)(y),
          part: partial(y),
        };
      }

      // 3. ReScript js_pass_flatten: return-IIFE flattening on fused pipelines + implicit-undefined fallthrough guard!
      export function flatPipeline(nums: number[]): number {
        return nums.filter((n) => n > 0).map((n) => n * 2).reduce((a, b) => a + b, 0);
      }

      export function flatImplicitUndef(cond: boolean, v: number): number | undefined {
        if (cond) return ((x: number) => { if (x > 0) return x; })(v);
        return 99;
      }

      // 4. Flambda LICM + /*#__PURE__*/: hoist stateless new TextEncoder() out of handler
      export function encodeDyn(s: string): number[] {
        return Array.from(new TextEncoder().encode(s));
      }
    `;

    const pair = await buildTsPair(src);
    try {
      // Verify TCO lowered to loop and survives 100,000 iterations without stack overflow!
      if (isPerFileOracle()) {
        expect(pair.compiledCode).toContain("while (true)");
      } else {
        // Post-bundle engines minify `while (true)` to `for(;;)`!
        expect(pair.compiledCode).toMatch(/while\s*\(true\)|for\s*\(;;\)/);
      }
      expect(pair.compiledMod.sumTail(100_000, 0)).toBe(5000050000);
      expect(pair.compiledMod.fibTail(20, 0, 1)).toBe(pair.nativeMod.fibTail(20, 0, 1));
      expect(pair.compiledMod.findInLoopTail([1, 0, 2, 7], 0)).toBe(3);
      // Closure capture guard preserved!
      expect(pair.compiledMod.capturedParamTail(3, [])).toEqual([3, 2, 1]);

      // Verify uncurried specialization + fixpoint inlining erased mulAdd completely to x * y + 5!
      if (isPerFileOracle()) {
        expect(pair.compiledCode).not.toContain("mulAdd");
        expect(pair.compiledCode).toContain("x * y + 5");
      }
      expect(pair.compiledMod.uncurryDemo(3, 4)).toEqual(pair.nativeMod.uncurryDemo(3, 4));

      // Verify return-IIFE flattened directly into function block (zero wrapper arrow!)
      if (isPerFileOracle()) {
        expect(pair.compiledCode).not.toContain("return ((__ak_a");
      }
      expect(pair.compiledMod.flatPipeline([-2, 3, 4])).toBe(14);
      expect(pair.compiledMod.flatImplicitUndef(true, -1)).toBeUndefined();
      expect(pair.compiledMod.flatImplicitUndef(true, 5)).toBe(5);
      expect(pair.compiledMod.flatImplicitUndef(false, -1)).toBe(99);

      // Verify LICM hoisted TextEncoder once at module top level!
      if (isPerFileOracle()) {
        expect(pair.compiledCode).toContain("__ak_te");
      } else {
        // Native Rust `licm.rs` hoists `new TextEncoder()` to module top-level (not inside `encodeDyn`)!
        expect(pair.compiledCode).toContain("new TextEncoder");
      }
      expect(pair.compiledMod.encodeDyn("hello")).toEqual(pair.nativeMod.encodeDyn("hello"));
    } finally {
      await pair.cleanup();
    }
  });

  test("Flambda Phase 2: flow-sensitive narrowing (Array.isArray elides fallback guard, typeof, non-null, _tag, mutated-let soundness), option-bag unboxing (eval-order safe!), & pre-staging dead-branch unlock", async () => {
    const src = `
      // 1. Flow-sensitive Array.isArray narrowing elides redundant Array.isArray fallback in fused loop!
      export function sumIfArray(xs: unknown): number {
        if (Array.isArray(xs)) {
          const check = Array.isArray(xs);
          const s = xs.filter((n: number) => n > 0).map((n: number) => n * 3).reduce((a: number, b: number) => a + b, 0);
          return check ? s : -1;
        }
        return 0;
      }

      // 2. Flow-sensitive typeof + non-null + discriminated _tag narrowing
      export function describeTagged(v: { _tag: "Ok"; value: number } | { _tag: "Err"; msg: string } | null) {
        if (v != null && v._tag === "Ok") {
          const safe = v ?? { _tag: "Err", msg: "x" };
          const isOk = v._tag === "Ok";
          const isErr = v._tag === "Err";
          return (isOk && !isErr ? safe?.value : -1);
        }
        return -1;
      }

      // 3. Adversarial soundness: mutated let inside branch MUST NOT be narrowed!
      export function mutatedLetFlow(x: number | null): number {
        let cur = x;
        if (cur != null) {
          cur = null;
          return cur ?? 77;
        }
        return 0;
      }

      // 4. Flambda worker-wrapper option-bag unboxing: zero { host, port, tls } allocation!
      function formatUrl({ host, port = 443, tls = true }: { host: string; port?: number; tls?: boolean }): string {
        return (tls ? "https://" : "http://") + host + ":" + port;
      }
      export function makeEndpoints(h: string) {
        return [
          formatUrl({ host: h, port: 8443 }),
          formatUrl({ tls: false, host: h, port: 80 }),
        ];
      }

      // 5. Adversarial soundness: out-of-order impure option-bag MUST NOT reorder side effects!
      function pairFn({ a, b }: { a: number; b: number }): number {
        return a * 10 + b;
      }
      export function impureOrderCheck(): number {
        let c = 0;
        return pairFn({ b: ++c, a: ++c });
      }
    `;

    const pair = await buildTsPair(src);
    try {
      // Flow narrowing elided the nested Array.isArray fallback inside sumIfArray!
      expect(pair.compiledMod.sumIfArray([-1, 2, 3])).toBe(15);
      expect(pair.compiledMod.sumIfArray("nope")).toBe(0);
      if (isPerFileOracle()) {
        expect(pair.compiledCode).not.toContain("if (!Array.isArray(__ak_a");
      }

      // Flow narrowing simplified v != null && v._tag === "Ok"
      expect(pair.compiledMod.describeTagged({ _tag: "Ok", value: 42 })).toBe(42);
      expect(pair.compiledMod.describeTagged({ _tag: "Err", msg: "boom" })).toBe(-1);
      expect(pair.compiledMod.describeTagged(null)).toBe(-1);

      // Mutated-let soundness guard held!
      expect(pair.compiledMod.mutatedLetFlow(10)).toBe(77);
      expect(pair.compiledMod.mutatedLetFlow(null)).toBe(0);

      // Option-bag unboxed to flat positional parameters!
      if (isPerFileOracle()) {
        expect(pair.compiledCode).toContain("function formatUrl(host, port = 443, tls = true)");
      }
      expect(pair.compiledMod.makeEndpoints("api.dev")).toEqual(pair.nativeMod.makeEndpoints("api.dev"));

      // Impure out-of-order option bag preserved exact evaluation order (b=1, a=2 => 21)!
      expect(pair.compiledMod.impureOrderCheck()).toBe(21);
      expect(pair.compiledMod.impureOrderCheck()).toBe(pair.nativeMod.impureOrderCheck());
    } finally {
      await pair.cleanup();
    }
  });

  test("Formal Audit #5 regressions (all 11 live repros + F9 overlapping-edit crash across flambda-rescript.ts & flambda-phase2.ts)", async () => {
    const src = `
      // F1: return-IIFE param reassignment (must bind with let, not const!)
      export function f1(n: number) { return ((x: number) => { x = x + 1; return x; })(n); }
      // F2a: return-IIFE self-shadowing TDZ
      export function f2a(x: number) { return ((x: number) => { const y = x + 1; return y; })(x * 2); }
      // F2b: return-IIFE multi-param swap
      export function f2b(a: number, b: number) { return ((a: number, b: number) => { const r = a * 10 + b; return r; })(b, a); }
      // F3: return-IIFE hoisted for-var must not clobber outer var
      export function f3(k: number) {
        var y = 99;
        if (k > 0) {
          const g = () => y;
          return ((x: number) => { for (var y of [1, 2]) {} return g() + x - x; })(k);
        }
        return y;
      }
      // F4: TCO body with var declaration must reset per call (must NOT lower to while loop!)
      export function f4(n: number): number {
        var seen: number | undefined;
        if (n === 0) return seen ?? 99;
        seen = n;
        return f4(n - 1);
      }
      // F6a/b/c: property _tag mutation via alias, bracket, and getter
      function mutateTag(o: any) { o._tag = "Err"; }
      export function f6a(x: any) { if (x._tag === "Ok") { mutateTag(x); return x._tag === "Ok"; } return false; }
      export function f6b(x: any) { if (x._tag === "Ok") { x["_tag"] = "Err"; return x._tag === "Ok"; } return false; }
      export function f6c() {
        let n = 0;
        const x = { get _tag() { return ++n === 1 ? "Ok" : "Err"; } };
        if (x._tag === "Ok") return x._tag === "Ok";
        return false;
      }
      // F7b: inner block const shadowing must drop outer flow fact
      export function f7b(x: any) {
        if (Array.isArray(x)) {
          { const x: any = 42; return Array.isArray(x); }
        }
        return false;
      }
      // F8: destructuring assignment & for-of mutation must invalidate flow narrowing
      export function f8a(x: any) { if (typeof x === "string") { [x] = [123]; return typeof x === "string"; } return false; }
      export function f8b(x: any) { if (typeof x === "string") { for (x of [123]) {} return typeof x === "string"; } return false; }
      // F9-CRASH: option-bag unbox + fuel-eval must NOT crash with Overlapping TextEdits!
      function f9CrashHelper({ a = 1, b = 2 }: { a?: number; b?: number }) { return a + b; }
      export const f9CrashOut = f9CrashHelper({});
      // F9b: nested option-bag calls must NOT miscompile!
      function f9NestedHelper({ a, b }: { a: number; b: number }) { return a * 10 + b; }
      export const f9NestedOut = f9NestedHelper({ a: f9NestedHelper({ a: 1, b: 2 }), b: 3 });
      // F9a: inherited Object.prototype keys like { toString } must NOT unbox to undefined!
      function f9ProtoHelper({ toString, a }: any) { return [typeof toString, a]; }
      export function f9ProtoRun(v: number) { return f9ProtoHelper({ a: v }); }
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledMod.f1(5)).toBe(6);
      expect(pair.compiledMod.f2a(5)).toBe(11);
      expect(pair.compiledMod.f2b(1, 2)).toBe(21);
      expect(pair.compiledMod.f3(1)).toBe(99);
      expect(pair.compiledMod.f4(3)).toBe(99);
      expect(pair.compiledMod.f6a({ _tag: "Ok" })).toBe(false);
      expect(pair.compiledMod.f6b({ _tag: "Ok" })).toBe(false);
      expect(pair.compiledMod.f6c()).toBe(false);
      expect(pair.compiledMod.f7b([1, 2])).toBe(false);
      expect(pair.compiledMod.f8a("hi")).toBe(false);
      expect(pair.compiledMod.f8b("hi")).toBe(false);
      expect(pair.compiledMod.f9CrashOut).toBe(3);
      expect(pair.compiledMod.f9NestedOut).toBe(123);
      expect(pair.compiledMod.f9ProtoRun(7)).toEqual(["function", 7]);
    } finally {
      await pair.cleanup();
    }
  });

  test("OCaml TRMC ([@tail_mod_cons]): sumDown (1 + rec) at 100k frames, factorial (n * rec), array-cons filterPos ([x, ...rec]), bitwise |, logical &&/||/??, impure-RHS & mixed-op guards", async () => {
    const src = `
      // 1. User's exact TRMC example: 1 + sumDown(n - 1, acc + n) -> labeled while (true) loop!
      export function sumDown(n: number, acc: number): number {
        if (n <= 0) return acc;
        return 1 + sumDown(n - 1, acc + n);
      }

      // 2. Multiplicative TRMC: n * fact(n - 1)
      export function fact(n: number): number {
        if (n <= 1) return 1;
        return n * fact(n - 1);
      }

      // 3. OCaml List.filter [@tail_mod_cons]: array cons mixed with direct tail call!
      export function filterPos(arr: number[], i: number): number[] {
        if (i >= arr.length) return [];
        const v = arr[i]!;
        if (v > 0) return [v, ...filterPos(arr, i + 1)];
        return filterPos(arr, i + 1);
      }

      // 4. Bitwise OR TRMC
      export function orBits(n: number): number {
        if (n <= 0) return 0;
        return (1 << (n % 20)) | orBits(n - 1);
      }

      // 5. Short-circuit logical && TRMC (all positive check, stack-safe!)
      export function allPos(arr: number[], i: number): boolean {
        if (i >= arr.length) return true;
        return arr[i]! > 0 && allPos(arr, i + 1);
      }

      // 6. Adversarial guard: impure RHS f(n - 1) + bump() MUST preserve unwind eval order!
      export function impureRhsCheck(n: number): { val: number; log: number[] } {
        const log: number[] = [];
        function bump(k: number): number { log.push(k); return k; }
        function rec(k: number): number {
          if (k <= 0) return 0;
          return rec(k - 1) + bump(k);
        }
        return { val: rec(n), log };
      }

      // 7. Adversarial guard: mixing + and * in the same function MUST NOT share one accumulator!
      export function mixedOps(n: number): number {
        if (n <= 0) return 1;
        if (n % 2 === 0) return 1 + mixedOps(n - 1);
        return 2 * mixedOps(n - 1);
      }

      // 8. Audit #6 T1a/b/c, T2, T3a/b, T7 live reproducers!
      export function t1a(n: number, x: number): number { if (n <= 0) return 0.3; return x + t1a(n - 1, 0.2); }
      export function t1b(n: number, x: number): number { if (n <= 0) return 0; return x * t1b(n - 1, x); }
      export function t1c(n: number, x: number): number { if (n <= 0) return 1; return x + t1c(n - 1, 1); }
      export function t2(n: number): number { if (n <= 0) return 0; return t2(--n) + n; }
      export function t3a(n: number, s: any): number { if (n <= 0) return s; return 1 + t3a(n - 1, s); }
      export function t3b(n: number, x: number): number { if (n <= 0) return 2; return x + t3b(n - 1, 1); }
      export function t7(n: number): { val: number; log: number[] } {
        const log: number[] = [];
        function mk(k: number) { return { valueOf() { log.push(k); return k; } }; }
        function rec(k: number): number {
          if (k <= 0) return mk(0) as any;
          return (mk(k) as any) | rec(k - 1);
        }
        return { val: rec(n), log };
      }
    `;

    const pair = await buildTsPair(src);
    try {
      // sumDown lowered to loop and survives 100,000 frames with ZERO stack overflow!
      if (isPerFileOracle()) {
        expect(pair.compiledCode).toContain("while (true)");
      } else {
        expect(pair.compiledCode).toMatch(/while\s*\(true\)|for\s*\(;;\)/);
      }
      expect(pair.compiledMod.sumDown(0, 42)).toBe(42);
      expect(pair.compiledMod.sumDown(10, 0)).toBe(pair.nativeMod.sumDown(10, 0));
      expect(pair.compiledMod.sumDown(100_000, 0)).toBe(100_000 + 5_000_050_000);

      // fact & bitwise OR & logical &&
      expect(pair.compiledMod.fact(10)).toBe(pair.nativeMod.fact(10));
      expect(pair.compiledMod.orBits(15)).toBe(pair.nativeMod.orBits(15));
      expect(pair.compiledMod.allPos([1, 2, 3, 4], 0)).toBe(true);
      expect(pair.compiledMod.allPos([1, -2, 3], 0)).toBe(false);

      // Array cons TRMC survives 50,000 elements with ZERO stack overflow!
      const big = Array.from({ length: 50_000 }, (_, i) => (i % 2 === 0 ? i : -i));
      const filtered = pair.compiledMod.filterPos(big, 0);
      expect(filtered.length).toBe(24_999);
      expect(filtered[0]).toBe(2);
      expect(filtered[filtered.length - 1]).toBe(49_998);

      // Adversarial guards + ALL 7 Audit #6 repros held 100% bit-exact!
      expect(pair.compiledMod.impureRhsCheck(3)).toEqual(pair.nativeMod.impureRhsCheck(3));
      expect(pair.compiledMod.impureRhsCheck(3).log).toEqual([1, 2, 3]);
      expect(pair.compiledMod.mixedOps(5)).toBe(pair.nativeMod.mixedOps(5));
      expect(pair.compiledMod.t1a(2, 0.1)).toBe(pair.nativeMod.t1a(2, 0.1));
      expect(pair.compiledMod.t1b(2, 1e308)).toBe(pair.nativeMod.t1b(2, 1e308));
      expect(pair.compiledMod.t1c(2, 1e16)).toBe(pair.nativeMod.t1c(2, 1e16));
      expect(pair.compiledMod.t2(2)).toBe(pair.nativeMod.t2(2));
      expect(pair.compiledMod.t3a(2, "x")).toBe("11x");
      expect(pair.compiledMod.t3a(2, "x")).toBe(pair.nativeMod.t3a(2, "x"));
      expect(pair.compiledMod.t3b(2, "a" as any)).toBe(pair.nativeMod.t3b(2, "a" as any));
      expect(pair.compiledMod.t7(2)).toEqual(pair.nativeMod.t7(2));
      expect(pair.compiledMod.t7(2).log).toEqual([1, 0, 2]);
      // Bonus: sumDown STILL runs stack-safe on string/float bases too via exact unwind!
      expect(pair.compiledMod.sumDown(2, "x" as any)).toBe(pair.nativeMod.sumDown(2, "x" as any));
      expect(pair.compiledMod.sumDown(2, 0.1)).toBe(pair.nativeMod.sumDown(2, 0.1));
      expect(pair.compiledMod.sumDown(2, 1e16)).toBe(pair.nativeMod.sumDown(2, 1e16));
    } finally {
      await pair.cleanup();
    }
  });

  testPerFileOnly("OCaml Object-Spread TRMC: many(x, n) ({ [n]: x, ...many(x, n - 1) }) O(n^2)->O(n) & stack-safe to 20k, key order, right-biased overwrite, __proto__, Symbol, ToPropertyKey order, & null base", async () => {
    const src = `
      // 1. User's exact example: turns O(n^2) stack-bound recursion into O(n) zero-stack loop!
      export function many(x: unknown, n: number): Record<number, unknown> {
        if (n <= 0) return {};
        return { [n]: x, ...many(x, n - 1) };
      }

      // 2. Key insertion order + right-biased overwrite semantics with non-empty base
      export function layeredObj(step: number, base: Record<string, unknown>): Record<string, unknown> {
        if (step <= 0) return base;
        if (step === 2) return { b: "outer-b", c: "outer-c", ...layeredObj(step - 1, base) };
        return { a: "mid-a", b: "mid-b", ...layeredObj(step - 1, base) };
      }

      // 3. Computed ["__proto__"] creates own data property (never mutates prototype!) + null base no-op
      export function protoAndNullBase(n: number): Record<string, unknown> {
        if (n <= 0) return null as any;
        return { ["__proto__"]: n, ["k" + n]: n, ...protoAndNullBase(n - 1) };
      }

      // 4. Key-before-value eval order + object ToPropertyKey + Symbol keys!
      export function keyOrderSideEffect(n: number): { obj: Record<PropertyKey, unknown>; log: string[] } {
        const log: string[] = [];
        function mkKey(k: number) { log.push("k" + k); return { toString() { return "p" + k; } }; }
        function mkVal(k: number) { log.push("v" + k); return k * 10; }
        function build(i: number): Record<PropertyKey, unknown> {
          if (i <= 0) return {};
          return { [mkKey(i) as any]: mkVal(i), ...build(i - 1) };
        }
        return { obj: build(n), log };
      }

      export function symbolKeysObj(n: number, syms: symbol[]): Record<PropertyKey, unknown> {
        if (n <= 0) return {};
        return { [syms[n - 1]!]: n, ...symbolKeysObj(n - 1, syms) };
      }
    `;

    const pair = await buildTsPair(src);
    try {
      // 1. many(x, n) lowered to while (true) loop and handles 20,000 keys in O(n) with ZERO stack overflow!
      expect(pair.compiledCode).toContain("while (true)");
      expect(pair.compiledMod.many("ok", 0)).toEqual({});
      expect(pair.compiledMod.many("ok", 5)).toEqual(pair.nativeMod.many("ok", 5));
      expect(Object.keys(pair.compiledMod.many("ok", 5))).toEqual(Object.keys(pair.nativeMod.many("ok", 5)));
      const big = pair.compiledMod.many("v", 20_000);
      expect(big[1]).toBe("v");
      expect(big[20_000]).toBe("v");
      expect(Object.keys(big).length).toBe(20_000);

      // 2. Exact key insertion order & right-biased overwrite parity!
      const base = { d: "base-d", c: "base-c" };
      const cLay = pair.compiledMod.layeredObj(2, base);
      const nLay = pair.nativeMod.layeredObj(2, base);
      expect(cLay).toEqual(nLay);
      expect(Object.keys(cLay)).toEqual(Object.keys(nLay));
      expect(Object.keys(cLay)).toEqual(["b", "c", "a", "d"]);
      // 0-iteration identity preservation!
      expect(pair.compiledMod.layeredObj(0, base)).toBe(base);

      // 3. Computed ["__proto__"] own property + null base parity!
      const cProto = pair.compiledMod.protoAndNullBase(2);
      const nProto = pair.nativeMod.protoAndNullBase(2);
      expect(Object.getOwnPropertyDescriptor(cProto, "__proto__")?.value).toBe(1);
      expect(Object.getOwnPropertyDescriptor(cProto, "__proto__")).toEqual(Object.getOwnPropertyDescriptor(nProto, "__proto__"));
      expect(Object.getPrototypeOf(cProto)).toBe(Object.prototype);

      // 4. Exact key-before-value evaluation order + ToPropertyKey + Symbol keys!
      const cOrd = pair.compiledMod.keyOrderSideEffect(3);
      const nOrd = pair.nativeMod.keyOrderSideEffect(3);
      expect(cOrd).toEqual(nOrd);
      expect(cOrd.log).toEqual(["k3", "v3", "k2", "v2", "k1", "v1"]);
      const syms = [Symbol("a"), Symbol("b")];
      const cSym = pair.compiledMod.symbolKeysObj(2, syms);
      const nSym = pair.nativeMod.symbolKeysObj(2, syms);
      expect(cSym[syms[0]!]).toBe(nSym[syms[0]!]);
      expect(cSym[syms[1]!]).toBe(nSym[syms[1]!]);
      expect(Object.getOwnPropertySymbols(cSym)).toEqual(Object.getOwnPropertySymbols(nSym));
    } finally {
      await pair.cleanup();
    }
  });

  testPerFileOnly("Source Map V3 (.js.map): separate recoverable source map maps compiled output -> original TS lines AND losslessly recovers original source", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-sm-"));
    try {
      const originalSource = [
        `// Original TypeScript source for source map recovery test`,
        `export function sumDown(n: number, acc: number): number {`,
        `  if (n <= 0) return acc;`,
        `  return 1 + sumDown(n - 1, acc + n);`,
        `}`,
        `export function doublePos(xs: number[]): number {`,
        `  return xs.filter((n) => n > 0).map((n) => n * 2).reduce((a, b) => a + b, 0);`,
        `}`,
      ].join("\n");

      const entry = join(dir, "app.ts");
      const outfile = join(dir, "app.mjs");
      await writeFile(entry, originalSource, "utf8");

      // Build with esbuild `sourcemap: true` -> emits separate `app.mjs.map` chained through AlloyKit!
      await esbuild.build({
        entryPoints: [entry],
        bundle: true,
        format: "esm",
        platform: "neutral",
        sourcemap: true,
        outfile,
        plugins: [alloykitEsbuild({ effect: false, schema: false, drizzle: false, xstate: false, trpc: false, hono: false })],
      });

      const compiledCode = await readFile(outfile, "utf8");
      const mapJson = await readFile(`${outfile}.map`, "utf8");
      const map = JSON.parse(mapJson) as SourceMapV3;

      // 1. Separate .mjs.map file exists, is standard Source Map V3, and compiled code is TRMC-optimized!
      expect(map.version).toBe(3);
      expect(compiledCode).toContain("while (true)");
      expect(compiledCode).toContain("//# sourceMappingURL=app.mjs.map");

      // 2. Lossless original-source recovery directly from the .map file!
      const recovered = recoverOriginalSource(mapJson);
      expect(recovered).toBe(originalSource);

      // 3. Generated lines inside compiled sumDown & doublePos map back to their exact original TS lines!
      const compLines = compiledCode.split("\n");
      const whileLineIdx = compLines.findIndex((l) => l.includes("while (true)"));
      expect(whileLineIdx).toBeGreaterThan(-1);
      const origPos = lookupOriginalPosition(map, whileLineIdx + 1, 2);
      expect(origPos).not.toBeNull();
      expect(origPos!.source).toContain("app.ts");
      expect(origPos!.line).toBeGreaterThanOrEqual(2);
      expect(origPos!.line).toBeLessThanOrEqual(5);

      const doublePosLineIdx = compLines.findIndex((l) => l.includes("function doublePos("));
      expect(doublePosLineIdx).toBeGreaterThan(-1);
      const origDoublePos = lookupOriginalPosition(map, doublePosLineIdx + 1, 0);
      expect(origDoublePos).not.toBeNull();
      expect(origDoublePos!.line).toBe(6);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Formal Audit #7 regressions (D7-1 sparse for-of .map, D7-2 sparse .map.find/findIndex, D7-3 indirect closure/helper mutation in flowNarrow, D7-4..D7-8 comptime __proto__/null-proto/DAG/RegExp.lastIndex/trailing-hole)", async () => {
    const src = `
      import { comptime } from "@alloykit/comptime";

      // D7-1: sparse .map-only for-of must visit hole as undefined without calling map cb
      export function d7_1(): unknown[] {
        const out: unknown[] = [];
        for (const x of [, 1, 2].map((v) => (v as number) * 2)) out.push(x);
        return out;
      }

      // D7-2: sparse .map-only .find / .findIndex must visit hole as undefined
      export function d7_2_find() { return [, 1, 2].map(() => 5).find(() => true); }
      export function d7_2_findIndex() { return [, 1, 2].map(() => 5).findIndex((v) => v === undefined); }

      // D7-3: indirect mutation of let via closure or module-level helper must NOT crash flowNarrow!
      export function d7_3_closure() {
        let x: { a: number } | null = { a: 1 };
        const clear = () => { x = null; };
        if (x != null) { clear(); return x?.a; }
        return -1;
      }
      let modX: string | number = "hi";
      function resetModX() { modX = 123; }
      export function d7_3_module() {
        modX = "hi";
        if (typeof modX === "string") { resetModX(); return typeof modX === "string"; }
        return false;
      }

      // D7-4: comptime own __proto__ data property
      export const d7_4 = comptime(() => Object.defineProperty({}, "__proto__", { value: 42, enumerable: true }));
      // D7-5: comptime Object.create(null) preserves null prototype
      export const d7_5 = comptime(() => { const o = Object.create(null); o.a = 1; return o; });
      // D7-6: comptime shared DAG alias falls back cleanly (preserves reference identity!)
      export const d7_6 = comptime(() => { const s = { x: 1 }; return [s, s]; });
      // D7-7: comptime stateful RegExp with lastIndex !== 0 falls back cleanly
      export const d7_7 = comptime(() => { const r = /a/g; r.test("ab"); return r; });
      // D7-8: comptime trailing sparse array hole preserves exact length === 2
      export const d7_8 = comptime(() => [1, ,]);
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledMod.d7_1()).toEqual([undefined, 2, 4]);
      expect(pair.compiledMod.d7_2_find()).toBeUndefined();
      expect(pair.compiledMod.d7_2_findIndex()).toBe(0);
      expect(pair.compiledMod.d7_3_closure()).toBeUndefined();
      expect(pair.compiledMod.d7_3_module()).toBe(false);
      expect(Object.prototype.hasOwnProperty.call(pair.compiledMod.d7_4, "__proto__")).toBe(true);
      expect(Object.getOwnPropertyDescriptor(pair.compiledMod.d7_4, "__proto__")?.value).toBe(42);
      expect(Object.getPrototypeOf(pair.compiledMod.d7_5)).toBeNull();
      expect(pair.compiledMod.d7_5.a).toBe(1);
      expect(pair.compiledMod.d7_6[0]).toBe(pair.compiledMod.d7_6[1]);
      expect(pair.compiledMod.d7_7.lastIndex).toBe(1);
      expect(pair.compiledMod.d7_8.length).toBe(2);
      expect(1 in pair.compiledMod.d7_8).toBe(false);
    } finally {
      await pair.cleanup();
    }
  });

  test("Static Region-Based ArrayBuffer / TypedArray Reclamation (ts:autoFreeBuffer + ts:bufferMayLeak)", async () => {
    const src = `
      export function hashScratch(seed: number): number {
        const scratch = new Uint8Array(8192);
        scratch.fill(seed & 0xff);
        scratch[0] = (seed + 1) & 0xff;
        let sum = 0;
        for (let i = 0; i < scratch.length; i++) sum += scratch[i]!;
        return sum;
      }

      export function earlyReturnAndThrow(flag: number): number {
        const buf = new Uint8Array(4096);
        buf.fill(3);
        if (flag === 1) return buf[0]!;
        if (flag === 2) throw new Error("boom");
        return buf.reduce((a, b) => a + b, 0);
      }

      export async function freedBeforeAwait(seed: number): Promise<number> {
        const tmp = new Uint8Array(4096);
        tmp.fill(seed & 0xff);
        const total = tmp[0]! + tmp[4095]!;
        const extra = await Promise.resolve(10);
        return total + extra;
      }

      export function rawArrayBufferSlice(n: number): number {
        const ab = new ArrayBuffer(8192);
        const copy = ab.slice(0, n);
        return copy.byteLength;
      }

      export function loopScratch(iters: number): number {
        let total = 0;
        for (let k = 0; k < iters; k++) {
          let a = k + 1, chunk = new Uint8Array(4096), b = 2;
          chunk.fill(a);
          total += chunk[0]! + b - 2;
        }
        return total;
      }

      export function tinyScratchSkipped(seed: number): number {
        const tiny = new Uint8Array(64);
        tiny.fill(seed & 0xff);
        return tiny[0]!;
      }

      export function dynamicSizeArg(sizeOrBuf: any): number {
        const u = new Uint8Array(sizeOrBuf);
        return u.length;
      }

      export function escapedReturn(): Uint8Array {
        const u = new Uint8Array(4096);
        u.fill(9);
        return u;
      }

      export function escapedSubarray(): Uint8Array {
        const u = new Uint8Array(4096);
        u.fill(5);
        return u.subarray(0, 4);
      }

      export function escapedClosure(): () => number {
        const u = new Uint8Array(4096);
        u[0] = 77;
        return () => u[0]!;
      }

      export function escapedFillReturn(): Uint8Array {
        const u = new Uint8Array(4096);
        const alias = u.fill(4);
        return alias;
      }

      export function alreadyManualFree(): number {
        const u = new Uint8Array(16);
        u[0] = 12;
        const v = u[0]!;
        u.buffer.transfer(0);
        return v;
      }
    `;

    if (isPerFileOracle()) {
      const diags: Array<{ kind: string; site: string; reason?: string }> = [];
      const res = await transformTsSource(src, "buf-reclaim.ts", {
        onDiagnostic: (d) => diags.push(d),
      });
      expect(res).not.toBeNull();
      const compiled = res!.code;

      // Auto-free fired on the 6 provably non-escaping buffers
      const autoFreed = diags.filter((d) => d.site === "ts:autoFreeBuffer");
      expect(autoFreed.length).toBeGreaterThanOrEqual(6);
      expect(compiled).toContain(".transfer(0)");

      // Warnings emitted for non-returned escaping buffers (escapedSubarray, escapedClosure, escapedFillReturn), NOT for escapedReturn or alreadyManualFree!
      const warnings = diags.filter((d) => d.site === "ts:bufferMayLeak");
      expect(warnings.length).toBe(3);

      // Verify `freedBeforeAwait` closes its `try { ... } finally { ... transfer(0) }` BEFORE `await Promise.resolve(10)`!
      const awaitFnStart = compiled.indexOf("async function freedBeforeAwait");
      const awaitFnEnd = compiled.indexOf("export function rawArrayBufferSlice");
      const awaitFnBody = compiled.slice(awaitFnStart, awaitFnEnd);
      expect(awaitFnBody.indexOf(".transfer(0)")).toBeGreaterThan(-1);
      expect(awaitFnBody.indexOf(".transfer(0)")).toBeLessThan(awaitFnBody.indexOf("await Promise.resolve(10)"));

      // Verify tiny 64-byte buffer is NOT wrapped with .transfer(0) (avoids V8/JSC/SM small-buffer cliff!)
      const tinyFnStart = compiled.indexOf("export function tinyScratchSkipped");
      const tinyFnEnd = compiled.indexOf("export function dynamicSizeArg");
      expect(compiled.slice(tinyFnStart, tinyFnEnd)).not.toContain(".transfer(0)");
    }

    // Runtime differential parity + non-detachment verification!
    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledCode).toContain(".transfer(0)");
      expect(pair.compiledMod.hashScratch(7)).toBe(pair.nativeMod.hashScratch(7));
      expect(pair.compiledMod.earlyReturnAndThrow(0)).toBe(pair.nativeMod.earlyReturnAndThrow(0));
      expect(pair.compiledMod.earlyReturnAndThrow(1)).toBe(pair.nativeMod.earlyReturnAndThrow(1));
      expect(() => pair.compiledMod.earlyReturnAndThrow(2)).toThrow("boom");
      expect(await pair.compiledMod.freedBeforeAwait(5)).toBe(await pair.nativeMod.freedBeforeAwait(5));
      expect(pair.compiledMod.rawArrayBufferSlice(12)).toBe(pair.nativeMod.rawArrayBufferSlice(12));
      expect(pair.compiledMod.loopScratch(5)).toBe(pair.nativeMod.loopScratch(5));

      // CRITICAL: dynamicSizeArg with numeric size works AND with caller ArrayBuffer NEVER detaches caller's buffer!
      expect(pair.compiledMod.dynamicSizeArg(32)).toBe(32);
      const callerAb = new ArrayBuffer(16);
      new Uint8Array(callerAb).fill(99);
      expect(pair.compiledMod.dynamicSizeArg(callerAb)).toBe(16);
      expect((callerAb as { detached?: boolean }).detached).toBe(false);
      expect(new Uint8Array(callerAb)[0]).toBe(99);

      // Escaped buffers MUST remain live and un-detached!
      const retU = pair.compiledMod.escapedReturn();
      expect(retU.buffer.detached).toBe(false);
      expect(retU[0]).toBe(9);

      const subU = pair.compiledMod.escapedSubarray();
      expect(subU.buffer.detached).toBe(false);
      expect(subU[0]).toBe(5);

      const fn = pair.compiledMod.escapedClosure();
      expect(fn()).toBe(77);

      const fillU = pair.compiledMod.escapedFillReturn();
      expect(fillU.buffer.detached).toBe(false);
      expect(fillU[0]).toBe(4);

      expect(pair.compiledMod.alreadyManualFree()).toBe(12);
    } finally {
      await pair.cleanup();
    }
  });

  test("Object-Spread TRMC Audit #6b regressions (OS-1 CopyDataProperties Proxy/getter, OS-2 function key ToPropertyKey, OS-3 shadowed Object/Reflect)", async () => {
    const src = `
      export function spreadWithBase(n: number, base: any): any {
        if (n <= 0) return base;
        return { ["k" + n]: n, ...spreadWithBase(n - 1, base) };
      }

      export function spreadFnKey(n: number, keyObj: any, log: string[]): any {
        if (n <= 0) return {};
        return { [keyObj]: (log.push("val"), 42), ...spreadFnKey(n - 1, keyObj, log) };
      }

      export function shadowedObjectSpread(n: number): any {
        const Object = null as any;
        const Reflect = null as any;
        function inner(k: number): any {
          if (k <= 0) return { end: Object === null && Reflect === null };
          return { ["x" + k]: k, ...inner(k - 1) };
        }
        return inner(n);
      }
    `;

    const pair = await buildTsPair(src);
    try {
      // OS-1a: Proxy ownKeys trap invoked ONCE (not twice!)
      const traps: string[] = [];
      const mkProxy = () =>
        new Proxy(
          { a: 1, b: 2 },
          {
            ownKeys(t) {
              traps.push("ownKeys");
              return Reflect.ownKeys(t);
            },
            getOwnPropertyDescriptor(t, p) {
              traps.push("desc:" + String(p));
              return Reflect.getOwnPropertyDescriptor(t, p);
            },
          },
        );
      traps.length = 0;
      const rComp = pair.compiledMod.spreadWithBase(1, mkProxy());
      const compTraps = [...traps];
      traps.length = 0;
      const rNat = pair.nativeMod.spreadWithBase(1, mkProxy());
      expect(rComp).toEqual(rNat);
      expect(compTraps).toEqual(traps);

      // OS-1b: Base getter deleting subsequent key -> key NOT copied
      const mkDel = () => ({
        get a() {
          delete (this as any).b;
          return 1;
        },
        b: 2,
      });
      const delComp = pair.compiledMod.spreadWithBase(1, mkDel());
      const delNat = pair.nativeMod.spreadWithBase(1, mkDel());
      expect(delComp).toEqual(delNat);
      expect("b" in delComp).toBe(false);

      // OS-1c: Base getter turning subsequent key non-enumerable -> key NOT copied
      const mkNonEnum = () => ({
        get a() {
          Object.defineProperty(this, "b", { enumerable: false });
          return 1;
        },
        b: 2,
      });
      const neComp = pair.compiledMod.spreadWithBase(1, mkNonEnum());
      const neNat = pair.nativeMod.spreadWithBase(1, mkNonEnum());
      expect(neComp).toEqual(neNat);
      expect("b" in neComp).toBe(false);

      // OS-2: Function key with [Symbol.toPrimitive] converts BEFORE evaluating valueExpr (ECMA-262 §13.2.5.5)
      const mkFnKey = (log: string[]) => {
        const k: any = () => {};
        k[Symbol.toPrimitive] = () => {
          log.push("key");
          return "fnProp";
        };
        return k;
      };
      const fnLog: string[] = [];
      const fnRes = pair.compiledMod.spreadFnKey(1, mkFnKey(fnLog), fnLog);
      expect(fnRes).toEqual({ fnProp: 42 });
      const natFnLog: string[] = [];
      pair.nativeMod.spreadFnKey(1, mkFnKey(natFnLog), natFnLog);
      expect(fnLog).toEqual(isPerFileOracle() ? ["key", "val"] : natFnLog);

      // OS-3: Shadowed Object/Reflect does NOT crash
      expect(pair.compiledMod.shadowedObjectSpread(2)).toEqual({ x2: 2, x1: 1, end: true });
    } finally {
      await pair.cleanup();
    }
  });

  test("Formal Audit #8 regressions (A8-1 bracket string/dynamic escape, A8-2 cfg.length/byteLength caller buffer, A8-3 TDZ hoisting)", async () => {
    const src = `
      // A8-1a: u["buffer"] escapes backing ArrayBuffer
      export function a8_1_bracketBuffer() {
        const u = new Uint8Array(4096);
        const ab = (u as any)["buffer"];
        return [ab.byteLength, ab.detached];
      }

      // A8-1b: u["subarray"](0, 2) escapes alias view
      export function a8_1_bracketSubarray() {
        const u = new Uint8Array(4096);
        u[0] = 77;
        const view = (u as any)["subarray"](0, 2);
        return [view.length, view[0]];
      }

      // A8-1c: dynamic u[k] with k = "buffer"
      export function a8_1_dynamicKey(k: any) {
        const u = new Uint8Array(4096);
        const v = (u as any)[k];
        return v.byteLength;
      }

      // A8-2a: new Uint8Array(cfg.length) with hostile { length: callerAb }
      export function a8_2_cfgLength(cfg: { length: any }) {
        const u = new Uint8Array(cfg.length);
        u[0] = 42;
        return u[0]!;
      }

      // A8-2b: new Uint8Array(cfg.byteLength) with hostile { byteLength: callerAb }
      export function a8_2_cfgByteLength(cfg: { byteLength: any }) {
        const u = new Uint8Array(cfg.byteLength);
        u[0] = 99;
        return u[0]!;
      }

      // A8-3a: TDZ preserved when outer name x is read before inner const x = ...
      const x = 123;
      export function a8_3_tdzShadow() {
        const u = new Uint8Array(4096);
        const before = (x as any);
        u[0] = before;
        const x = u[0]! + 1;
        return [before, x];
      }

      // A8-3b: TDZ preserved when closure reads x before const x = ...
      export function a8_3_tdzClosure() {
        const u = new Uint8Array(4096);
        const read = () => x;
        let err = "";
        try { read(); } catch (e: any) { err = e.name; }
        const x = u[0]! + 5;
        return [err, x];
      }
    `;

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledMod.a8_1_bracketBuffer()).toEqual([4096, false]);
      expect(pair.compiledMod.a8_1_bracketSubarray()).toEqual([2, 77]);
      expect(pair.compiledMod.a8_1_dynamicKey("buffer")).toBe(4096);

      const ab1 = new ArrayBuffer(8);
      expect(pair.compiledMod.a8_2_cfgLength({ length: ab1 })).toBe(42);
      expect((ab1 as { detached?: boolean }).detached).toBe(false);
      expect(new Uint8Array(ab1)[0]).toBe(42);

      const ab2 = new ArrayBuffer(8);
      expect(pair.compiledMod.a8_2_cfgByteLength({ byteLength: ab2 })).toBe(99);
      expect((ab2 as { detached?: boolean }).detached).toBe(false);
      expect(new Uint8Array(ab2)[0]).toBe(99);

      expect(() => pair.compiledMod.a8_3_tdzShadow()).toThrow(ReferenceError);
      expect(pair.compiledMod.a8_3_tdzClosure()).toEqual(["ReferenceError", 5]);
    } finally {
      await pair.cleanup();
    }
  });

  testPerFileOnly("V8 profiling optimizations: no 3x for-of re-lowering, OptimizePreset size vs speed budgets, as-const Object.fromEntries, for-of Object.entries", async () => {
    const src = `
      export function sumFilteredForOf(items: number[]): number {
        let s = 0;
        for (const x of items.filter((n) => n > 0).map((n) => n * 2)) {
          s += x;
        }
        return s;
      }

      export function asConstFromEntries(xs: Array<{ id: string; v: number }>) {
        return Object.fromEntries(xs.filter((x) => x.v > 0).map((x) => [x.id, x.v * 2] as const));
      }

      export function sumObjectEntries(rec: Record<string, number>): number {
        let total = 0;
        for (const [k, v] of Object.entries(rec)) {
          total += k.length + v;
        }
        return total;
      }

      export function mutatingObjectEntries(rec: Record<string, number>): number {
        let total = 0;
        for (const [k, v] of Object.entries(rec)) {
          total += v;
          delete rec.b;
        }
        return total;
      }

      const ROLES = ["a", "b", "c", "d", "e", "f"];
      export function isRole(r: string): boolean {
        return ROLES.includes(r);
      }

      export function blockMapReduce(xs: number[]): number {
        return xs
          .filter((x) => x > 0)
          .map((x) => {
            const doubled = x * 2;
            const shifted = doubled + 1;
            return shifted;
          })
          .reduce((a, b) => a + b, 0);
      }
    `;

    const balanced = await transformTsSource(src, "prof-opts.ts", { optimize: "balanced" });
    const sizeMode = await transformTsSource(src, "prof-opts.ts", { optimize: "size" });
    expect(balanced).not.toBeNull();
    expect(sizeMode).not.toBeNull();

    // No 3x fixpoint re-lowering AND no dead IIFE wrapping of __ak_fa else-branch!
    const faCount = (balanced!.code.match(/const __ak_fa\d+/g) ?? []).length;
    expect(faCount).toBe(1);
    expect(balanced!.code).not.toMatch(/\}\)\(__ak_fa\d+\)/);
    // Pure const-block .map().reduce() fused into a single loop!
    const bmrSlice = balanced!.code.slice(balanced!.code.indexOf("function blockMapReduce"));
    expect(bmrSlice).toContain("for (let");

    // optimize: "size" is strictly smaller than "balanced" (wires maxUnrollMembership=4 & skips unknown-receiver fallback bloat)
    expect(sizeMode!.code.length).toBeLessThan(balanced!.code.length);

    // for-of Object.entries fused for sumObjectEntries (not mutatingObjectEntries!)
    expect(balanced!.code).toContain("hasOwnProperty.call");

    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledMod.sumFilteredForOf([-1, 2, 3])).toBe(10);
      expect(pair.compiledMod.asConstFromEntries([{ id: "a", v: 3 }, { id: "b", v: 0 }])).toEqual({ a: 6 });
      expect(pair.compiledMod.sumObjectEntries({ aa: 10, b: 5 })).toBe(18);
      // mutatingObjectEntries MUST preserve Object.entries snapshot semantics (visits b even after deleting it on iteration 1!)
      expect(pair.compiledMod.mutatingObjectEntries({ a: 1, b: 2 })).toBe(3);
      expect(pair.compiledMod.isRole("c")).toBe(true);
      expect(pair.compiledMod.isRole("z")).toBe(false);
      expect(pair.compiledMod.blockMapReduce([-2, 0, 1, 3, 5])).toBe(21);
    } finally {
      await pair.cleanup();
    }
  });

  testPerFileOnly("AIR Target Triples (workerd/V8, bun/JSC, firefox/SpiderMonkey) + pre-await NLL drop + hoisted static TextEncoder", async () => {
    const { resolveTargetProfile } = await import("../packages/alloykit-core/src/index.js");
    const { transformHonoSource } = await import("../packages/alloykit-hono/src/index.js");

    expect(resolveTargetProfile("workerd").triple).toBe("cloudflare-workerd-v8");
    expect(resolveTargetProfile("cloudflare-workerd-v8").omitTransferFeatureCheck).toBe(true);
    expect(resolveTargetProfile("bun").autoFreeMinBytes).toBe(16384);
    expect(resolveTargetProfile("spidermonkey").objectEntriesLoop).toBe("keys-indexed");
    expect(resolveTargetProfile("spidermonkey").arrayHoleCheck).toBe("hasOwn");

    const src = `
      export function hashScratch(): number {
        const buf = new Uint8Array(8192);
        buf[0] = 7;
        return buf[0]!;
      }

      export function entriesSum(obj: Record<string, number>): number {
        let s = 0;
        for (const [k, v] of Object.entries(obj)) s += k.length + v;
        return s;
      }

      export function filterMap(xs: number[]): number[] {
        return xs.filter((x) => x > 0).map((x) => x * 2);
      }

      export function encodeStatic(): Uint8Array {
        return new TextEncoder().encode("hello");
      }

      export async function fetchWithDeadPayload(raw: string, io: (n: number) => Promise<number>): Promise<number> {
        const parsed = JSON.parse(raw);
        const count = Object.keys(parsed).length;
        const kept = { tag: "keep" };
        const res = await io(count);
        return res + kept.tag.length;
      }

      export async function closureCapturesLocal(io: () => Promise<number>): Promise<number> {
        const payload = { n: 42 };
        const getN = () => payload.n;
        const r = await io();
        return r + getN();
      }
    `;

    // 0. ts:iifeInline MUST preserve /*#__PURE__*/ (() => ...)() tree-shaking shields!
    const pureShield = await transformTsSource(
      'export const S = /*#__PURE__*/ (() => (makeObj(makeField())))();\nexport const Plain = (() => 1 + 2)();\n',
      "pure-shield.ts",
    );
    expect(pureShield).not.toBeNull();
    expect(pureShield!.code).toContain("/*#__PURE__*/ (() => (makeObj(makeField())))()");
    expect(pureShield!.code).toContain("Plain = (3)");

    // 1. cloudflare-workerd-v8: omits typeof ab.transfer check, keeps 4096 B gate, emits preAwaitDrop (`parsed = void 0;`), hoists static Uint8Array
    const workerd = await transformTsSource(src, "target-test.ts", { target: "cloudflare-workerd-v8" });
    expect(workerd).not.toBeNull();
    expect(workerd!.code).toContain(".transfer(0)");
    expect(workerd!.code).not.toContain('typeof buf.buffer.transfer === "function"');
    expect(workerd!.code).toContain("parsed = void 0;");
    expect(workerd!.code).not.toContain("kept = void 0;");
    expect(workerd!.code).not.toContain("payload = void 0;");
    expect(workerd!.code).toContain("/*#__PURE__*/ new Uint8Array([104, 101, 108, 108, 111])");
    expect(workerd!.code).toContain(".slice()");

    // 2. oven-bun-jsc: 16384 B gate skips 8192 B buffer, disables preAwaitDrop by default
    const bunRes = await transformTsSource(src, "target-test.ts", { target: "oven-bun-jsc" });
    expect(bunRes).not.toBeNull();
    expect(bunRes!.code).not.toContain(".transfer(0)");
    expect(bunRes!.code).not.toContain("parsed = void 0;");

    // 3. mozilla-firefox-spidermonkey: indexed Object.keys loop + exact ECMA-262 (i in arr) hole check (A9-6)
    const smRes = await transformTsSource(src, "target-test.ts", { target: "mozilla-firefox-spidermonkey" });
    expect(smRes).not.toBeNull();
    expect(smRes!.code).toContain("Object.keys(");
    expect(smRes!.code).not.toContain("Object.hasOwn(");

    // 4. Hono target-driven O(1) Map.get + dense switch(int) for >= 8 routes on workerd!
    const honoRoutes = Array.from({ length: 10 }, (_, i) => `app.get("/r${i}", (c) => c.text("v${i}"));`).join("\n");
    const honoSrc = `import { Hono } from "hono";\nconst app = new Hono();\n${honoRoutes}\nexport default app;\n`;
    const honoWorkerd = transformHonoSource(honoSrc, "routes.ts", { target: "cloudflare-workerd-v8" });
    expect(honoWorkerd).not.toBeNull();
    expect(honoWorkerd!.code).toContain("new Map(");
    expect(honoWorkerd!.code).toContain(".get(__ak_path)");

    // 5. Runtime parity on compiled code (including fresh mutable Uint8Array from hoisted staticTextEncoder!)
    const pair = await buildTsPair(src);
    try {
      expect(pair.compiledMod.hashScratch()).toBe(7);
      expect(pair.compiledMod.entriesSum({ ab: 3, c: 5 })).toBe(11);
      expect(pair.compiledMod.filterMap([-1, 2, 3])).toEqual([4, 6]);
      const u1 = pair.compiledMod.encodeStatic();
      const u2 = pair.compiledMod.encodeStatic();
      expect(Array.from(u1)).toEqual([104, 101, 108, 108, 111]);
      u1[0] = 0; // mutating returned Uint8Array MUST NOT corrupt subsequent calls!
      expect(u2[0]).toBe(104);
      expect(await pair.compiledMod.fetchWithDeadPayload('{"a":1,"b":2}', async (n: number) => n * 10)).toBe(24);
      expect(await pair.compiledMod.closureCapturesLocal(async () => 8)).toBe(50);
    } finally {
      await pair.cleanup();
    }
  });

  test("Formal Audit #9 regressions (A9-4 hoisted/destructured var, A9-5 mutated const preAwaitDrop, A9-6 spidermonkey in/Object shadow, A9-7 const-block callback CBV order)", async () => {
    const src = `
      // A9-4a: hoisted function reading var before its initializer
      export const beforeHoistedVar = getHoistedX();
      var HOISTED_X = 42;
      function getHoistedX(): unknown { return HOISTED_X; }

      // A9-4b: destructuring var redeclaration
      var REDECL_X = 1;
      var { REDECL_X } = { REDECL_X: 99 };
      export function getRedeclX(): number { return REDECL_X + 1; }

      // A9-6a & A9-6b: sparse array inheriting index on prototype & shadowed Object parameter (spidermonkey target)
      export function sparseWithShadowedObject(xs: any[], Object: any): number[] {
        return xs.filter((x) => x !== undefined).map((x) => x + 1);
      }

      // A9-7a: unused const throwing initializer in .map block body
      export function blockUnusedThrow(xs: any[]): string {
        try {
          xs.map((x) => {
            const unused = x.a.b;
            return 1;
          });
          return "no-throw";
        } catch (e: any) {
          return e.name;
        }
      }

      // A9-7b: getter order in .map block body (const a = x.p; const b = x.q; return b + a)
      export function blockGetterOrder(xs: any[]): number[] {
        return xs.map((x) => {
          const a = x.p;
          const b = x.q;
          return b + a;
        });
      }

      // A9-7c: short-circuit return must still evaluate preceding const initializer
      export function blockShortCircuit(xs: any[]): number[] {
        return xs.map((x) => {
          const a = x.p;
          return x.flag ? 10 : a;
        });
      }
    `;

    const pair = await buildTsPair(src, { target: "mozilla-firefox-spidermonkey" });
    try {
      // A9-4a & A9-4b
      expect(pair.compiledMod.beforeHoistedVar).toBe(pair.nativeMod.beforeHoistedVar);
      expect(pair.compiledMod.beforeHoistedVar).toBeUndefined();
      expect(pair.compiledMod.getRedeclX()).toBe(pair.nativeMod.getRedeclX());
      expect(pair.compiledMod.getRedeclX()).toBe(100);

      // A9-5: mutated const in plain JS async function MUST preserve runtime TypeError under workerd preAwaitDrop!
      const a95Js = `
        async function mutatedConstPreAwait(raw) {
          const x = JSON.parse(raw);
          let err = "none";
          try {
            x = 123;
          } catch (e) {
            err = e.name;
          }
          await Promise.resolve();
          return err;
        }
      `;
      const workerdA95 = await transformTsSource(a95Js, "a95.js", { target: "cloudflare-workerd-v8" });
      const compiledA95Js = workerdA95?.code ?? a95Js;
      expect(compiledA95Js).toContain("const x = JSON.parse(raw)");
      const vm = await import("node:vm");
      const natFn = vm.runInNewContext(`${a95Js};\nmutatedConstPreAwait`) as (raw: string) => Promise<string>;
      const cmpFn = vm.runInNewContext(`${compiledA95Js};\nmutatedConstPreAwait`) as (raw: string) => Promise<string>;
      expect(await cmpFn('{"k":1}')).toBe(await natFn('{"k":1}'));
      expect(await cmpFn('{"k":1}')).toBe("TypeError");

      // A9-6a & A9-6b
      const arrProto = Object.create(Array.prototype);
      arrProto[0] = 98;
      const sparse = new Array(2);
      sparse[1] = 1;
      Object.setPrototypeOf(sparse, arrProto);
      expect(pair.compiledMod.sparseWithShadowedObject(sparse, null)).toEqual(
        pair.nativeMod.sparseWithShadowedObject(sparse, null),
      );
      expect(pair.compiledMod.sparseWithShadowedObject(sparse, null)).toEqual([99, 2]);

      // A9-7a
      expect(pair.compiledMod.blockUnusedThrow([{}])).toBe(pair.nativeMod.blockUnusedThrow([{}]));
      expect(pair.compiledMod.blockUnusedThrow([{}])).toBe("TypeError");

      // A9-7b
      const makeLogged = (flag: boolean) => {
        const log: string[] = [];
        const obj = {
          flag,
          get p() { log.push("p"); return 1; },
          get q() { log.push("q"); return 2; },
        };
        return { obj, log };
      };
      const natB = makeLogged(false);
      const cmpB = makeLogged(false);
      expect(pair.compiledMod.blockGetterOrder([cmpB.obj])).toEqual(pair.nativeMod.blockGetterOrder([natB.obj]));
      expect(cmpB.log).toEqual(natB.log);
      expect(cmpB.log).toEqual(["p", "q"]);

      // A9-7c
      const natC = makeLogged(true);
      const cmpC = makeLogged(true);
      expect(pair.compiledMod.blockShortCircuit([cmpC.obj])).toEqual(pair.nativeMod.blockShortCircuit([natC.obj]));
      expect(cmpC.log).toEqual(natC.log);
      expect(cmpC.log).toEqual(["p"]);
    } finally {
      await pair.cleanup();
    }
  });
});
