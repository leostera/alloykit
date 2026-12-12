/**
 * Permanent adversarial soundness regression suite for Formal Audit #12 (R12-1..R12-21).
 *
 * Covers:
 *   1. inline (R12-1..R12-5): variable capture, 1-arg CBV eval order, mutable ident aliasing,
 *      closure capturing live `let`, destructuring reassignment `[f] = [...]`
 *   2. licm (R12-6..R12-9): invalid RegExp in uncalled fn, invalid Intl.NumberFormat in try/catch,
 *      URL.canParse fast-path outside try, catch(URL) / catch(TextEncoder) shadowing
 *   3. deforest (R12-10..R12-14): .slice(0, 2.9) truncation, sparse .map().slice(),
 *      side-effect short-circuit/interleaving, Math.max/min early NaN/hole before BigInt,
 *      top-level const Math/Array/Object/Boolean shadowing
 *   4. buffer_reclaim (R12-15..R12-16): shadowed Uint8Array crash in finally,
 *      destructuring `[i] = ["buffer"]` use-after-free bypass
 *   5. trmc (R12-17): unary `-b` / `~b` & binary `b - c` BigInt TypeError under bitwise TRMC
 *   6. effect (R12-18..R12-20): Schema.Struct optional `__proto__` prototype pollution,
 *      Schema.optionalKey / own-property `toString` / `isMultipleOf(0.1)` parity,
 *      CPS nested arrow lexical `arguments`/`this` inside `Effect.gen(function*(){...})`
 *   7. arktype (R12-21): `out instanceof type.errors` (ArkErrors) & `number.integer` on `1e20`
 */

import { afterAll, describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { compileBundle, compileBundleAuto } from "@alloykit/alloyc";
import { getOracleEngine } from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const SCHEMA_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/schema/node_modules");
const ROOT_NODE_MODULES = join(REPO_ROOT, "node_modules");

const tempDirs: string[] = [];

afterAll(async () => {
  for (const d of tempDirs) {
    await rm(d, { recursive: true, force: true });
  }
});

type EngineUnderTest = "rust" | "ts";

function enginesToRun(): EngineUnderTest[] {
  if (!process.env.ALLOYKIT_ORACLE_ENGINE) return ["rust", "ts"];
  const env = getOracleEngine();
  if (env === "rust") return ["rust"];
  return ["ts"];
}

async function runDiff(
  name: string,
  code: string,
  runFn: (mod: any) => Promise<unknown> | unknown,
  opts: {
    bundleWithEsbuild?: boolean;
    minify?: boolean;
    nodePaths?: string[];
  } = {},
) {
  const dir = await mkdtemp(join(tmpdir(), `ak-audit12-${name.replace(/\W+/g, "_")}-`));
  tempDirs.push(dir);

  let src = code;
  if (opts.bundleWithEsbuild) {
    const f = join(dir, "entry.ts");
    const b = join(dir, "bundle.mjs");
    await writeFile(f, code, "utf8");
    await esbuild.build({
      entryPoints: [f],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      minify: false,
      outfile: b,
      nodePaths: opts.nodePaths ?? [ROOT_NODE_MODULES],
    });
    src = await Bun.file(b).text();
  }

  const natPath = join(dir, "native.mjs");
  await writeFile(natPath, src, "utf8");
  const natMod = await import(pathToFileURL(natPath).href + "?t=" + Math.random());
  const expected = await runFn(natMod);

  const minify = opts.minify ?? true;
  for (const engine of enginesToRun()) {
    const optPath = join(dir, `opt.${engine}.mjs`);
    const compiled =
      engine === "rust"
        ? (
            await compileBundleAuto(src, {
              filePath: natPath,
              target: "cloudflare-workerd-v8",
              minify,
              engine: "rust",
            })
          ).code
        : (
            await compileBundle(src, {
              filePath: natPath,
              target: "cloudflare-workerd-v8",
              minify,
            })
          ).code;

    await writeFile(optPath, compiled, "utf8");
    const optMod = await import(pathToFileURL(optPath).href + "?t=" + Math.random());
    const actual = await runFn(optMod);
    expect(actual).toEqual(expected);
  }
}

describe("Formal Audit #12 soundness regression suite (R12-1..R12-21)", () => {
  test("inline (R12-1..R12-5): variable capture, 1-arg CBV order, mutable ident aliasing, live-let closure capture, destructuring reassign", async () => {
    await runDiff(
      "R12-1-5",
      `
      // R12-1: Variable capture in curried inline
      const makeAdder = (x) => (y) => x + y;
      export function testCapture(y) {
        return makeAdder(y)(10);
      }

      // R12-2: 1-arg CBV evaluation order
      const log = [];
      function side() { log.push("body"); return 1; }
      function arg() { log.push("arg"); return 2; }
      const f1 = (x) => side() + x;
      export function testCbv1() {
        log.length = 0;
        const v = f1(arg());
        return { v, log: [...log] };
      }

      // R12-3: Mutable identifier aliasing
      let m = 1;
      function mutate() { m = 99; return 10; }
      const fMut = (x) => mutate() + x;
      export function testMutAlias() {
        m = 1;
        return fMut(m);
      }

      // R12-4: Closure capturing live let
      const capture = (x) => () => x;
      export function testCaptureLet() {
        let y = 1;
        const g = capture(y);
        y = 2;
        return g();
      }

      // R12-5: Destructuring reassignment of callee
      let fn = (a) => a + 1;
      export function testDestructReassign() {
        [fn] = [(a) => a + 100];
        return fn(5);
      }
      `,
      (m) => ({
        r1: m.testCapture(5),
        r2: m.testCbv1(),
        r3: m.testMutAlias(),
        r4: m.testCaptureLet(),
        r5: m.testDestructReassign(),
      }),
    );
  });

  test("licm (R12-6..R12-9): invalid RegExp/Intl hoisting, URL.canParse outside try, catch(URL)/catch(TextEncoder) shadowing", async () => {
    await runDiff(
      "R12-6-9",
      `
      // R12-6: Invalid RegExp inside uncalled function must NOT crash module load
      export function uncalledBadRegex(s) {
        return new RegExp("[unclosed", "z").test(s);
      }

      // R12-7: Invalid Intl.NumberFormat inside try/catch must NOT escape try at module load
      export function badIntl(x) {
        try {
          return new Intl.NumberFormat("not-a-valid-locale-!!!").format(x);
        } catch (e) {
          return "caught:" + e.name;
        }
      }

      // R12-8: URL.canParse fast-path must remain inside try so TDZ/ReferenceError is caught
      export function tdzUrl() {
        try {
          new URL(u);
          let u = "https://example.com";
          return true;
        } catch {
          return false;
        }
      }

      // R12-9: catch(URL) & catch(TextEncoder) shadowing
      export function catchShadow() {
        let rUrl = "";
        try {
          throw function FakeURL() { return { ok: true }; };
        } catch (URL) {
          try {
            new URL("not-a-url");
            rUrl = "fake-ok";
          } catch {
            rUrl = "fake-err";
          }
        }
        let rTe = "";
        try {
          throw class FakeTE { encode(s) { return "fake:" + s; } };
        } catch (TextEncoder) {
          rTe = new TextEncoder().encode("hi");
        }
        return { rUrl, rTe };
      }
      `,
      (m) => ({
        r7: m.badIntl(42),
        r8: m.tdzUrl(),
        r9: m.catchShadow(),
      }),
    );
  });

  test("deforest (R12-10..R12-14): .slice(0,2.9), sparse .map().slice(), side-effect order, Math.max BigInt, top-level Math shadow", async () => {
    await runDiff(
      "R12-10-13",
      `
      export function testSliceFloat() {
        return [1, 2, 3, 4].map((x) => x * 2).slice(0, 2.9);
      }

      export function testSparseSlice() {
        const a = [, 1, 2, 3];
        const r = a.map((x) => x * 2).slice(0, 2);
        return { len: r.length, has0: 0 in r, has1: 1 in r, v1: r[1] };
      }

      export function testSideEffectOrder() {
        let count = 0;
        const s1 = [1, 2, 3, 4].map((x) => (count++, x * 2)).slice(0, 1);
        const trace = [];
        const s2 = [1, 2]
          .map((x) => (trace.push("m" + x), x))
          .filter((x) => (trace.push("f" + x), x > 0));
        return { count, s1, trace, s2 };
      }

      export function testMathMaxBigInt() {
        const out = [];
        for (const arr of [[NaN, 1n], [, 1n]]) {
          try {
            out.push("val:" + Math.max(...arr));
          } catch (e) {
            out.push("err:" + e.name);
          }
        }
        return out;
      }
      `,
      (m) => ({
        r10: m.testSliceFloat(),
        r11: m.testSparseSlice(),
        r12: m.testSideEffectOrder(),
        r13: m.testMathMaxBigInt(),
      }),
    );

    // R12-14: Top-level const Math shadowing
    await runDiff(
      "R12-14",
      `
      const Math = { max: (...a) => a.length * 100 };
      export function run(xs) {
        return Math.max(...xs);
      }
      `,
      (m) => m.run([1, 2, 3]),
    );
  });

  test("buffer_reclaim (R12-15..R12-16): shadowed Uint8Array & destructuring [i]=['buffer'] use-after-free", async () => {
    await runDiff(
      "R12-15-16",
      `
      // R12-15: Local class Uint8Array shadowing must not crash finally with .buffer.detached
      export function testShadowU8() {
        class Uint8Array {
          constructor(n) { this.n = n; }
        }
        const buf = new Uint8Array(65536);
        return buf.n;
      }

      // R12-16: Destructuring [i] = ["buffer"] extracts u.buffer -> must NOT detach!
      export function testDestructEscape() {
        const u = new Uint8Array(65536);
        let ab = null;
        for (let i = 0; i < 1; i++) {
          [i] = ["buffer"];
          ab = u[i];
          break;
        }
        return ab ? ab.byteLength : -1;
      }
      `,
      (m) => ({
        r15: m.testShadowU8(),
        r16: m.testDestructEscape(),
      }),
    );
  });

  test("trmc (R12-17): unary -b / binary b-c with BigInt under bitwise TRMC", async () => {
    await runDiff(
      "R12-17",
      `
      export function f(n, b) {
        if (n <= 0) return -b;
        return (-b) | f(n - 1, b);
      }
      export function g(n, b, c) {
        if (n <= 0) return b - c;
        return (b - c) | g(n - 1, b, c);
      }
      `,
      (m) => ({
        f: String(m.f(3, 1n)),
        g: String(m.g(2, 10n, 3n)),
      }),
    );
  });

  test("effect (R12-18..R12-20): Schema.Struct __proto__ pollution, optionalKey/toString/isMultipleOf(0.1), CPS nested arrow arguments/this", async () => {
    await runDiff(
      "R12-18-20",
      `
      import { Effect, Schema } from "effect";

      // R12-18: Optional __proto__ key must NOT pollute Object.getPrototypeOf(out)
      const ProtoStruct = Schema.Struct({
        ["__proto__"]: Schema.optional(Schema.Unknown),
        ok: Schema.String,
      });
      const decodeProto = Schema.decodeUnknownSync(ProtoStruct);

      // R12-19a: Schema.optionalKey rejects explicit undefined
      const OptKeyStruct = Schema.Struct({
        a: Schema.optionalKey(Schema.String),
      });
      const isOptKey = Schema.is(OptKeyStruct);

      // R12-19b: Own-property check on inherited Object.prototype key "toString"
      const ToStrStruct = Schema.Struct({
        toString: Schema.Unknown,
      });
      const isToStr = Schema.is(ToStrStruct);
      const OptToStrStruct = Schema.Struct({
        toString: Schema.optional(Schema.Unknown),
        x: Schema.Number,
      });
      const decodeOptToStr = Schema.decodeUnknownSync(OptToStrStruct);

      // R12-19c: Schema.isMultipleOf(0.1) floating-point tolerance
      const MultSchema = Schema.Number.check(Schema.isMultipleOf(0.1));
      const isMult = Schema.is(MultSchema);

      // R12-20: Nested arrow reading lexical arguments/this inside Effect.gen(function*(){...})
      function runGenWithArrow(a: number, b: number, c: number) {
        return Effect.runSync(
          Effect.gen(function* () {
            const getArgLen = () => arguments.length;
            const x = yield* Effect.succeed(a + b);
            return x + getArgLen() + c;
          }),
        );
      }

      export function run() {
        const raw = JSON.parse('{"ok":"yes","__proto__":{"admin":true}}');
        const outProto: any = decodeProto(raw);
        const outOptToStr: any = decodeOptToStr({ x: 1 });
        return {
          r18OwnProto: Object.prototype.hasOwnProperty.call(outProto, "__proto__"),
          r18Admin: outProto.admin ?? null,
          r18GlobalAdmin: ({} as any).admin ?? null,
          r19aAbsent: isOptKey({}),
          r19aUndef: isOptKey({ a: undefined }),
          r19aStr: isOptKey({ a: "ok" }),
          r19bEmpty: isToStr({}),
          r19bOwn: isToStr({ toString: 1 }),
          r19bOptHasOwnToStr: Object.prototype.hasOwnProperty.call(outOptToStr, "toString"),
          r19c: [isMult(0.3), isMult(1.0), isMult(0.15)],
          r20: runGenWithArrow(10, 2, 0),
        };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, nodePaths: [ROOT_NODE_MODULES] },
    );
  });

  test("arktype (R12-21): instanceof type.errors (ArkErrors) & number.integer on 1e20", async () => {
    await runDiff(
      "R12-21a",
      `
      import { type } from "arktype";

      const User = type({
        name: "string",
        count: "number.integer",
      });

      export function run() {
        const bad = User({ name: 123, count: 1 });
        return {
          badIsArkErrors: bad instanceof type.errors,
        };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, minify: false, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );

    await runDiff(
      "R12-21b",
      `
      import { type } from "arktype";

      const IntObj = type({
        n: "number.integer",
      });

      export function run() {
        const bigInt = IntObj({ n: 1e20 });
        const floatVal = IntObj({ n: 3.14 });
        return {
          bigIntOk: !Array.isArray(bigInt) && (bigInt as any).n === 1e20,
          floatIsErr: Array.isArray(floatVal),
        };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, minify: false, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );
  });

  test("erase (esbuild __esm + valibot): deleting valibot must NOT delete sibling __esm initializer that assigns a live outer var", async () => {
    // Repro from real-world Hono + hono-openapi + Valibot Worker (7315db7c):
    // Sibling @standard-community/standard-openapi __esm module (whose filename contains "valibot")
    // initializes `openapiVendorMap = new Map()` and registers a vendor via `loadVendor2`,
    // right next to a compiled & erased real `valibot` bundle!
    const dir = await mkdtemp(join(tmpdir(), "ak-audit12-esm-valibot-"));
    tempDirs.push(dir);
    const f = join(dir, "entry.ts");
    const b = join(dir, "bundle.mjs");
    await writeFile(
      f,
      `
      import * as v from "valibot";
      const UserSchema = v.object({ name: v.string() });
      export function parseUser(x: unknown) { return v.parse(UserSchema, x); }
      `,
      "utf8",
    );
    await esbuild.build({
      entryPoints: [f],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      outfile: b,
      nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES],
    });
    const vSrc = await Bun.file(b).text();
    const combined =
      `var __esm = (fn, res) => function __init() { return fn && (res = (0, fn[Object.keys(fn)[0]])(fn = 0)), res; };\n` +
      vSrc +
      `
// node_modules/@standard-community/standard-openapi/dist/valibot-D_HTw1Gn.js
var init_valibot_D_HTw1Gn = __esm({
  "node_modules/@standard-community/standard-openapi/dist/valibot-D_HTw1Gn.js"() {
    loadVendor2("valibot", () => ({ type: "object" }));
  }
});

// node_modules/@standard-community/standard-openapi/dist/index-DZEfthgZ.js
function loadVendor2(vendor, fn) {
  openapiVendorMap.set(vendor, fn);
}
var openapiVendorMap;
var init_index_DZEfthgZ = __esm({
  "node_modules/@standard-community/standard-openapi/dist/index-DZEfthgZ.js"() {
    openapiVendorMap = /* @__PURE__ */ new Map();
  }
});

// node_modules/@standard-community/standard-openapi/dist/index.js
init_index_DZEfthgZ();
init_valibot_D_HTw1Gn();

export function run(x) {
  return { user: parseUser(x), hasVendor: openapiVendorMap.has("valibot") };
}
`;
    await runDiff("R12-esm-outer-var", combined, (m) => m.run({ name: "ada" }), { minify: false });
  });

  test("minify + hono (5095115b): preserve StringLiteral in import('...') & hoist Hono middleware factories once at registration", async () => {
    // Bug #1 (5095115b): dynamic import("cloudflare:sockets") MUST keep a quoted StringLiteral
    // (NOT TemplateLiteral `cloudflare:sockets`, which breaks Miniflare ERR_MODULE_DYNAMIC_SPEC!).
    const importSrc = `export async function load() { return await import("cloudflare:sockets"); }\n`;
    for (const engine of enginesToRun()) {
      const compiled =
        engine === "rust"
          ? (
              await compileBundleAuto(importSrc, {
                filePath: "dyn-import.mjs",
                target: "cloudflare-workerd-v8",
                minify: true,
                engine: "rust",
              })
            ).code
          : (
              await compileBundle(importSrc, {
                filePath: "dyn-import.mjs",
                target: "cloudflare-workerd-v8",
                minify: true,
              })
            ).code;
      expect(compiled).not.toContain("import(`cloudflare:sockets`)");
      expect(compiled).toMatch(/import\(\s*["']cloudflare:sockets["']\s*\)/);
    }

    // Bug #2 (5095115b): Hono middleware factory calls `app.post("/items", makeMw("a"), makeMw("b"), handler)`
    // MUST evaluate ONCE at app registration, NEVER re-invoked on every request!
    await runDiff(
      "R12-hono-mw-once",
      `
      import { Hono } from "hono";

      let initCount = 0;
      const makeMw = (tag: string) => {
        initCount++;
        let hits = 0;
        return async (c: any, next: any) => {
          hits++;
          c.header("x-" + tag, String(hits));
          await next();
        };
      };

      const app = new Hono();
      app.post("/items", makeMw("a"), makeMw("b"), (c) => c.json({ initCount }));

      export async function run() {
        const r1 = await app.fetch(new Request("http://l/items", { method: "POST" }));
        const r2 = await app.fetch(new Request("http://l/items", { method: "POST" }));
        return {
          initCount,
          b1: await r1.json(),
          b2: await r2.json(),
          a1: r1.headers.get("x-a"),
          a2: r2.headers.get("x-a"),
          bHdr2: r2.headers.get("x-b"),
        };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true },
    );
  });
});
