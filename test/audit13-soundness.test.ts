/**
 * Permanent adversarial soundness regression suite for Formal Audit #13:
 *   - Part 1 (R13-1..R13-17): 17 Rust alloyc soundness root causes across fuel_eval.rs
 *     (UTF-16 slice/split, charCodeAt(-1), 2nd-arg startsWith/endsWith/includes/indexOf/split,
 *     trim BOM, ToNumber, Number->String exp, loose ==, Math.pow(±1, ±Infinity), non-canonical
 *     array index, Uint8Array Infinity/overflow, Array map/filter/reduce snapshot) and
 *     alloyc-adapter-schema (Record __proto__ after key_fn, Zod v4 enum record exhaustive,
 *     Valibot multipleOf(0.1) parity).
 *   - Part 2 (9 TS @alloykit/* bugs): fuel-eval.ts 2nd args, @alloykit/effect schema-v4 & cps
 *     (optional __proto__, optionalKey, own-prop toString, isMultipleOf(0.1), nested arrow
 *     lexical arguments), and @alloykit/schema ArkType `instanceof type.errors`.
 */

import { afterAll, describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { compileBundle, compileBundleAuto } from "@alloykit/alloyc";
import { alloykitEsbuild } from "@alloykit/esbuild";
import { getOracleEngine, testPerFileOnly } from "./_alloyc-harness.ts";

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
  const dir = await mkdtemp(join(tmpdir(), `ak-audit13-${name.replace(/\W+/g, "_")}-`));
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
  const optPath = join(dir, "opt.rust.mjs");
  const compiled = (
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

describe("Formal Audit #13 soundness regression suite (R13-1..R13-17 + 9 TS bugs)", () => {
  test("fuel_eval (R13-1..R13-14): UTF-16 slice/split, charCodeAt(-1), 2nd args, BOM trim, ToNumber, exp string, loose ==, Math.pow, non-canonical index, Uint8Array, map snapshot", async () => {
    await runDiff(
      "R13-1-14",
      `
      function fuelStringMethods() {
        return {
          // R13-1: UTF-16 slice
          sliceEmoji: "😀a".slice(0, 2),
          // R13-2: UTF-16 split("")
          splitEmojiLen: "😀".split("").length,
          // R13-3: charCodeAt(-1) is NaN
          charCodeNegIsNaN: Number.isNaN("abc".charCodeAt(-1)),
          // R13-4: startsWith / endsWith / includes 2nd position arg
          starts: "hello".startsWith("ell", 1),
          ends: "hello".endsWith("hel", 3),
          incl: "hello".includes("he", 2),
          // R13-5: Array includes / indexOf 2nd fromIndex arg
          arrIncl: [1, 2, 3].includes(1, 1),
          arrIdx: [1, 2, 1].indexOf(1, 1),
          // R13-6: String.split limit
          splitLim: "a,b,c".split(",", 2),
          // R13-7: trim U+FEFF BOM
          trimBom: "\\uFEFFabc\\uFEFF".trim(),
        };
      }

      function fuelNumbersAndCoercion() {
        return {
          // R13-8: ToNumber string parsing
          numInfIsNaN: Number.isNaN(Number("inf")),
          numHex: Number("0x10"),
          numBin: Number("0b101"),
          numOct: Number("0o10"),
          numBom: Number("\\uFEFF42"),
          // R13-9: Number->String exp format
          strBig: "" + 1e21,
          strSmall: "" + 1e-7,
          // R13-10: loose ==
          eqFalseZero: (false == "0"),
          eqHex: ("0x10" == 16),
          eqInf: ("inf" == Infinity),
          // R13-11: ** and Math.pow(±1, ±Infinity)
          pow1: Number.isNaN(1 ** Infinity),
          powNeg1: Number.isNaN((-1) ** Infinity),
          mpow1: Number.isNaN(Math.pow(1, -Infinity)),
          // R13-12: non-canonical array index
          idx01: [10, 20]["01"],
          idxPlus1: [10, 20]["+1"],
          // R13-13: Uint8Array Infinity / 1e20 overflow -> ToUint8 == 0
          u8: (() => {
            const b = new Uint8Array(2);
            b[0] = Infinity;
            b[1] = 1e20;
            return [b[0], b[1]];
          })(),
          // R13-14: Array.map in-place mutation visibility
          mapMut: (() => {
            const a = [1, 2, 3];
            return a.map((x, i, arr) => {
              arr[1] = 99;
              return x;
            });
          })(),
        };
      }

      const S_RES = fuelStringMethods();
      const N_RES = fuelNumbersAndCoercion();
      export function run() {
        return { S_RES, N_RES };
      }
      `,
      (m) => m.run(),
    );
  });

  test("schema (R13-15..R13-17): Record __proto__ after key_fn, Zod v4 enum record exhaustive, Valibot multipleOf(0.1)", async () => {
    // R13-15: SECURITY PROTO POLLUTION — z.record(z.string().trim(), ...) with " __proto__ "
    await runDiff(
      "R13-15",
      `
      import { z } from "zod";
      const Rec = z.record(z.string().trim(), z.object({ admin: z.boolean() }));
      export function run() {
        const out: any = Rec.parse({ " __proto__ ": { admin: true }, ok: { admin: false } });
        return {
          admin: out.admin ?? null,
          globalAdmin: ({} as any).admin ?? null,
          okAdmin: out.ok?.admin ?? null,
        };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );

    // R13-16: Zod v4 z.record(z.enum(["a", "b"]), z.number()) requires all enum keys
    await runDiff(
      "R13-16",
      `
      import { z } from "zod";
      const EnumRec = z.record(z.enum(["a", "b"]), z.number());
      export function run() {
        return [
          EnumRec.safeParse({ a: 1 }).success,
          EnumRec.safeParse({ a: 1, b: 2 }).success,
        ];
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );

    // R13-17: Valibot v.pipe(v.number(), v.multipleOf(0.1)) parity
    await runDiff(
      "R13-17",
      `
      import * as v from "valibot";
      const Mult = v.pipe(v.number(), v.multipleOf(0.1));
      export function run() {
        return [0.3, 0.35, 1.0, 2.0].map((n) => v.safeParse(Mult, n).success);
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );
  });

  test("lambda-hoist TDZ (7315db7c): hoisted __ak_lcN callbacks must NOT hit ReferenceError when mid-file import precedes hoisting point", async () => {
    const src = `
      import { join } from "node:path";
      export function createParser(...parsers) {
        const a = parsers.sort((a, b) => a[0] - b[0]).map((p) => p[1]);
        const b = parsers.sort((a, b) => a[0] - b[0]).map((p) => p[1]);
        return [a, b, join("a", "b")];
      }
      export const defaultParser = createParser([2, "b"], [1, "a"]);
      import { basename } from "node:path";
      export function run() {
        return { defaultParser, base: basename("/a/b") };
      }
    `;
    await runDiff("R13-lc-tdz-min", src, (m) => m.run(), { minify: true });
    await runDiff("R13-lc-tdz-unmin", src, (m) => m.run(), { minify: false });
  });

  testPerFileOnly("TS bundle-time plugins (Audit #13 Part 2 — all 9 TS bugs): fuel-eval 2nd args, Effect schema-v4 + CPS arrow arguments, ArkType instanceof type.errors", async () => {
    const dir = await mkdtemp(join(tmpdir(), "ak-audit13-ts-plugins-"));
    tempDirs.push(dir);
    const entry = join(dir, "entry.ts");
    const src = `
      import { Effect, Schema } from "effect";
      import { type } from "arktype";

      // 1-3: fuel-eval 2nd-arg methods via top-level pure helper
      function fuel2ndArgs() {
        return {
          starts: "hello".startsWith("ell", 1),
          ends: "hello".endsWith("hel", 3),
          incl: "hello".includes("he", 2),
          arrIncl: [1, 2, 3].includes(1, 1),
          arrIdx: [1, 2, 1].indexOf(1, 1),
          splitLim: "a,b,c".split(",", 2),
        };
      }
      const FUEL = fuel2ndArgs();

      // 4-8: Effect Schema v4 + CPS nested arrow lexical arguments
      const ProtoStruct = Schema.Struct({
        ["__proto__"]: Schema.optional(Schema.Unknown),
        ok: Schema.String,
      });
      const OptKeyStruct = Schema.Struct({
        a: Schema.optionalKey(Schema.String),
      });
      const ToStrStruct = Schema.Struct({
        toString: Schema.Unknown,
      });
      const OptToStrStruct = Schema.Struct({
        toString: Schema.optional(Schema.Unknown),
        x: Schema.Number,
      });
      const MultSchema = Schema.Number.check(Schema.isMultipleOf(0.1));

      function runGenWithArrow(a: number, b: number, c: number) {
        return Effect.runSync(
          Effect.gen(function* () {
            const getArgLen = () => arguments.length;
            const x = yield* Effect.succeed(a + b);
            return x + getArgLen() + c;
          }),
        );
      }

      // 9: ArkType instanceof type.errors
      const User = type({ name: "string", count: "number.integer" });

      export function run() {
        const raw = JSON.parse('{"ok":"yes","__proto__":{"admin":true}}');
        const outProto: any = Schema.decodeUnknownSync(ProtoStruct)(raw);
        const outOptToStr: any = Schema.decodeUnknownSync(OptToStrStruct)({ x: 1 });
        const badArk = User({ name: 123, count: 1 });
        const okArk = User({ name: "ada", count: 42 });
        return {
          fuel: FUEL,
          ownProto: Object.prototype.hasOwnProperty.call(outProto, "__proto__"),
          protoAdmin: outProto.admin ?? null,
          globalAdmin: ({} as any).admin ?? null,
          optKeyAbsent: Schema.is(OptKeyStruct)({}),
          optKeyUndef: Schema.is(OptKeyStruct)({ a: undefined }),
          optKeyStr: Schema.is(OptKeyStruct)({ a: "ok" }),
          toStrEmpty: Schema.is(ToStrStruct)({}),
          toStrOwn: Schema.is(ToStrStruct)({ toString: 1 }),
          optToStrOwn: Object.prototype.hasOwnProperty.call(outOptToStr, "toString"),
          mult: [0.3, 1.0, 0.15].map((n) => Schema.is(MultSchema)(n)),
          cpsArrowArgs: runGenWithArrow(10, 2, 0),
          arkBadIsErrors: badArk instanceof type.errors,
          arkOkIsErrors: okArk instanceof type.errors,
          arkOkName: !(okArk instanceof type.errors) ? okArk.name : null,
        };
      }
    `;
    await writeFile(entry, src, "utf8");

    const natOut = join(dir, "native.mjs");
    const cmpOut = join(dir, "compiled.mjs");
    const nodePaths = [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES];

    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      outfile: natOut,
      nodePaths,
    });

    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      outfile: cmpOut,
      nodePaths,
      plugins: [alloykitEsbuild()],
    });

    const natMod = await import(pathToFileURL(natOut).href + "?t=" + Math.random());
    const cmpMod = await import(pathToFileURL(cmpOut).href + "?t=" + Math.random());
    const compiledCode = await Bun.file(cmpOut).text();

    // ArkType runtime should STILL be 100% stripped even with `instanceof type.errors`!
    expect(compiledCode).not.toContain("arkKind");
    expect(cmpMod.run()).toEqual(natMod.run());
  });
});
