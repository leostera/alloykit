/**
 * Differential oracle tests for @alloykit/schema across all 4 supported frontends:
 *   1. Zod (v4 live + v3 AST shape)
 *   2. Valibot v1
 *   3. ArkType v2
 *   4. Yup v1
 *
 * Verifies exact behavioral parity on valid & adversarial payloads, 100% library
 * stripping, zero eval / new Function (workerd CSP safe), monomorphic literal +
 * rejectsUndefined + discriminated-union ObjectEmitHints emission, lazy-stack
 * safeParse errors, and graceful `onUnsupported: "fallback"` on dynamic schemas.
 */

import { describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { runAlloyKitAdapters, type AlloyKitDiagnostic } from "@alloykit/core";
import {
  compileIRToModule,
  createSchemaAdapter,
  extractZodIR,
  transformSchemaSource,
} from "../packages/alloykit-schema/src/index.js";
import {
  compileNativeBundleWithOracle,
  isPerFileOracle,
  isPostBundleOracle,
  shouldAssertOptimized,
} from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const SCHEMA_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-schema/src/runtime.ts");
const SCHEMA_INDEX = resolve(REPO_ROOT, "packages/alloykit-schema/src/runtime.ts");
const UPSTREAM_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/schema/node_modules");
const NODE_PATHS = [UPSTREAM_NODE_MODULES, join(REPO_ROOT, "node_modules")];

function makeSchemaEsbuildPlugin(
  onUnsupported: "fallback" | "warn" | "error" = "error",
  diagnostics?: AlloyKitDiagnostic[],
): esbuild.Plugin {
  const adapter = createSchemaAdapter({
    nodePaths: NODE_PATHS,
    onUnsupported,
    ...(diagnostics ? { onDiagnostic: (d) => diagnostics.push(d) } : {}),
  });
  return {
    name: "alloykit-schema-test",
    setup(build) {
      build.onLoad({ filter: /\.(?:[cm]?ts|[cm]?js)$/ }, async (args) => {
        if (args.path.includes("node_modules")) return null;
        const src = await Bun.file(args.path).text();
        const transformed = await runAlloyKitAdapters(src, args.path, [adapter], {
          onUnsupported,
          ...(diagnostics ? { onDiagnostic: (d) => diagnostics.push(d) } : {}),
        });
        if (transformed === null) return null;
        return {
          contents: transformed,
          loader: args.path.endsWith(".ts") ? "ts" : "js",
        };
      });
    },
  };
}

async function buildPair(
  src: string,
  options: { onUnsupported?: "fallback" | "warn" | "error" } = {},
) {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-schema-"));
  const entry = join(dir, "mod.ts");
  await writeFile(entry, src);
  const diagnostics: AlloyKitDiagnostic[] = [];

  if (isPostBundleOracle()) {
    const nOut = join(dir, "native.mjs");
    const cOut = join(dir, "compiled.mjs");
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: NODE_PATHS,
      alias: {
        "@alloykit/schema": SCHEMA_INDEX,
        "@alloykit/schema/runtime": SCHEMA_RUNTIME,
      },
      sourcemap: true,
      outfile: nOut,
    });
    const nativeCode = await Bun.file(nOut).text();
    const nativeMap = await Bun.file(`${nOut}.map`).text();
    const opt = await compileNativeBundleWithOracle(nativeCode, {
      filePath: nOut,
      sourceMap: nativeMap,
      minify: true,
    });
    const compiledCode = opt.code;
    await writeFile(cOut, compiledCode);

    const nativeMod = (await import(pathToFileURL(nOut).href)) as Record<string, (...args: unknown[]) => unknown>;
    const compiledMod = (await import(pathToFileURL(cOut).href)) as Record<string, (...args: unknown[]) => unknown>;
    return {
      nativeCode,
      compiledCode,
      nativeMod,
      compiledMod,
      diagnostics,
      cleanup: () => rm(dir, { recursive: true, force: true }),
    };
  }

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: NODE_PATHS,
      alias: {
        "@alloykit/schema": SCHEMA_INDEX,
        "@alloykit/schema/runtime": SCHEMA_RUNTIME,
      },
      write: false,
    }),
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: NODE_PATHS,
      alias: {
        "@alloykit/schema": SCHEMA_INDEX,
        "@alloykit/schema/runtime": SCHEMA_RUNTIME,
      },
      plugins: [makeSchemaEsbuildPlugin(options.onUnsupported ?? "error", diagnostics)],
      write: false,
    }),
  ]);

  const nativeCode = nativeRes.outputFiles?.[0]?.text ?? "";
  const compiledCode = compiledRes.outputFiles?.[0]?.text ?? "";

  const nOut = join(dir, "native.mjs");
  const cOut = join(dir, "compiled.mjs");
  await writeFile(nOut, nativeCode);
  await writeFile(cOut, compiledCode);

  const nativeMod = (await import(pathToFileURL(nOut).href)) as Record<string, (...args: unknown[]) => unknown>;
  const compiledMod = (await import(pathToFileURL(cOut).href)) as Record<string, (...args: unknown[]) => unknown>;

  return {
    nativeCode,
    compiledCode,
    nativeMod,
    compiledMod,
    diagnostics,
    cleanup: () => rm(dir, { recursive: true, force: true }),
  };
}

function assertZeroEval(code: string): void {
  if (!isPerFileOracle()) return;
  expect(code).not.toMatch(/\beval\s*\(/);
  expect(code).not.toMatch(/\bnew\s+Function\b/);
}

describe("@alloykit/schema differential oracle", () => {
  test("Zod v4: objects, strict objects, discriminated unions, arrays, tuples, records, defaults, transforms, JSON, stringify, 100% stripped", async () => {
    const src = `
      import { z } from "zod";
      import { compile, compileJson, compileStringify } from "@alloykit/schema";

      const EventSchema = z.discriminatedUnion("type", [
        z.object({ type: z.literal("click"), x: z.number().int().min(0), y: z.number().int().min(0) }),
        z.object({ type: z.literal("text"), value: z.string().trim().min(1).max(64) }),
      ]);

      const UserSchema = z.strictObject({
        id: z.string().min(1),
        email: z.email(),
        role: z.enum(["admin", "member", "guest"]).default("member"),
        age: z.number().int().min(0).max(150).optional(),
        tags: z.array(z.string().min(1)).max(5),
        coords: z.tuple([z.number(), z.number()]),
        meta: z.record(z.string(), z.number()),
        event: EventSchema,
      });

      const userParser = compile(UserSchema);
      const userJson = compileJson(UserSchema);
      const userStringify = compileStringify(UserSchema);

      export function parseAuto(x: unknown) { return UserSchema.parse(x); }
      export function safeAuto(x: unknown) { return UserSchema.safeParse(x); }
      export function parseMacro(x: unknown) { return userParser.parse(x); }
      export function safeMacro(x: unknown) { return userParser.safeParse(x); }
      export function isMacro(x: unknown) { return userParser.is(x); }
      export function parseJson(s: string) { return userJson.safeParse(s); }
      export function stringifyMacro(v: any) { return userStringify(v); }
    `;

    const pair = await buildPair(src);
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        // Verify Zod is 100% stripped from production bundle!
        expect(pair.compiledCode).not.toContain("_zod");
        expect(pair.compiledCode).not.toContain("$ZodError");
        expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length / 4);
      }

      const payloads: unknown[] = [
        {
          id: "u1",
          email: "leo@example.com",
          tags: ["rust", "ts"],
          coords: [10, 20],
          meta: { score: 99 },
          event: { type: "click", x: 5, y: 12 },
        },
        {
          id: "u2",
          email: "a@b.co",
          role: "admin",
          age: 34,
          tags: [],
          coords: [-1.5, 2.5],
          meta: {},
          event: { type: "text", value: "  hello world  " },
        },
        // Adversarial / invalid payloads
        null,
        undefined,
        [],
        { id: "u1", email: "not-an-email", tags: [], coords: [1, 2], meta: {}, event: { type: "click", x: 1, y: 2 } },
        { id: "u1", email: "a@b.co", extra: 123, tags: [], coords: [1, 2], meta: {}, event: { type: "click", x: 1, y: 2 } },
        { id: "u1", email: "a@b.co", age: -1, tags: [], coords: [1, 2], meta: {}, event: { type: "click", x: 1, y: 2 } },
        { id: "u1", email: "a@b.co", tags: ["a", "b", "c", "d", "e", "f"], coords: [1, 2], meta: {}, event: { type: "click", x: 1, y: 2 } },
        { id: "u1", email: "a@b.co", tags: [], coords: [1], meta: {}, event: { type: "click", x: 1, y: 2 } },
        { id: "u1", email: "a@b.co", tags: [], coords: [1, 2], meta: { bad: "nope" }, event: { type: "click", x: 1, y: 2 } },
        { id: "u1", email: "a@b.co", tags: [], coords: [1, 2], meta: {}, event: { type: "click", x: 1.5, y: 2 } },
        { id: "u1", email: "a@b.co", tags: [], coords: [1, 2], meta: {}, event: { type: "text", value: "   " } },
        { id: "u1", email: "a@b.co", tags: [], coords: [1, 2], meta: {}, event: { type: "unknown" } },
        { id: "u1", email: "a@b.co", tags: [], coords: [NaN, 2], meta: {}, event: { type: "click", x: 1, y: 2 } },
      ];

      for (const p of payloads) {
        const natSafe = pair.nativeMod.safeAuto!(p) as { success: boolean; data?: unknown; error?: unknown };
        const cmpSafe = pair.compiledMod.safeAuto!(p) as { success: boolean; data?: unknown; error?: Error };
        expect(cmpSafe.success).toBe(natSafe.success);
        if (natSafe.success) {
          expect(cmpSafe.data).toEqual(natSafe.data);
          expect(pair.compiledMod.parseAuto!(p)).toEqual(pair.nativeMod.parseAuto!(p));
          expect(pair.compiledMod.isMacro!(p)).toBe(true);
          expect(pair.compiledMod.parseMacro!(p)).toEqual(natSafe.data);
          expect(JSON.parse(pair.compiledMod.stringifyMacro!(cmpSafe.data) as string)).toEqual(cmpSafe.data);
        } else {
          expect(cmpSafe.error).toBeInstanceOf(Error);
          expect(pair.compiledMod.isMacro!(p)).toBe(false);
          expect(() => pair.compiledMod.parseAuto!(p)).toThrow();
        }
      }

      // JSON parse & invalid JSON
      const validJson = JSON.stringify(payloads[0]);
      expect(pair.compiledMod.parseJson!(validJson)).toEqual({
        ok: true,
        value: pair.nativeMod.parseAuto!(payloads[0]),
      });
      const badJson = pair.compiledMod.parseJson!("{broken") as { ok: boolean; path: string };
      expect(badJson.ok).toBe(false);
      expect(badJson.path).toBe("$");
    } finally {
      await pair.cleanup();
    }
  });

  test("Valibot v1: strictObject, object, pipe, variant, optional/exactOptional/fallback/nullable, 100% stripped", async () => {
    const src = `
      import * as v from "valibot";

      const ActionSchema = v.variant("kind", [
        v.strictObject({ kind: v.literal("inc"), by: v.pipe(v.number(), v.integer(), v.minValue(1)) }),
        v.strictObject({ kind: v.literal("rename"), name: v.pipe(v.string(), v.trim(), v.nonEmpty()) }),
      ]);

      const PayloadSchema = v.strictObject({
        id: v.pipe(v.string(), v.minLength(1)),
        score: v.fallback(v.pipe(v.number(), v.finite()), 0),
        note: v.optional(v.string()),
        exact: v.exactOptional(v.number()),
        tags: v.array(v.string()),
        action: ActionSchema,
      });

      export function runParse(x: unknown) { return v.parse(PayloadSchema, x); }
      export function runSafe(x: unknown) { return v.safeParse(PayloadSchema, x); }
      export function runIs(x: unknown) { return v.is(PayloadSchema, x); }
    `;

    const pair = await buildPair(src);
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        expect(pair.compiledCode).not.toContain("ValiError");
        expect(pair.compiledCode).not.toContain("_getStandardProps");
      }

      const payloads: unknown[] = [
        { id: "p1", score: 42, tags: ["a"], action: { kind: "inc", by: 3 } },
        { id: "p2", score: "bad-falls-back", note: "hi", tags: [], action: { kind: "rename", name: "  neo  " } },
        { id: "p3", tags: [], exact: 7, action: { kind: "inc", by: 1 } },
        // Invalid cases
        { id: "p4", tags: [], exact: undefined, action: { kind: "inc", by: 1 } }, // exactOptional rejects explicit undefined
        { id: "p5", extra: true, tags: [], action: { kind: "inc", by: 1 } },
        { id: "", tags: [], action: { kind: "inc", by: 1 } },
        { id: "p6", tags: [], action: { kind: "inc", by: 0 } },
        { id: "p7", tags: [], action: { kind: "rename", name: "   " } },
        { id: "p8", tags: [], action: { kind: "other" } },
        null,
      ];

      for (const p of payloads) {
        const nat = pair.nativeMod.runSafe!(p) as { success: boolean; output?: unknown };
        const cmp = pair.compiledMod.runSafe!(p) as { success: boolean; output?: unknown; issues?: unknown[] };
        expect(cmp.success).toBe(nat.success);
        expect(pair.compiledMod.runIs!(p)).toBe(pair.nativeMod.runIs!(p));
        if (nat.success) {
          expect(cmp.output).toEqual(nat.output);
          expect(pair.compiledMod.runParse!(p)).toEqual(pair.nativeMod.runParse!(p));
        } else {
          expect(Array.isArray(cmp.issues)).toBe(true);
          expect(() => pair.compiledMod.runParse!(p)).toThrow();
        }
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("ArkType v2: strict/delete objects, defaults, discriminated unions, morphs, allows(), zero eval & 100% stripped", async () => {
    const src = `
      import { type } from "arktype";

      const Order = type({
        "+": "reject",
        sku: "string >= 1",
        qty: "number.integer >= 1",
        "coupon?": "string",
        "tier": "'free' | 'pro' = 'free'",
        items: "string[]",
      });

      const Trimmed = type("string.trim");

      export function runApply(x: unknown) { return Order(x); }
      export function runAssert(x: unknown) { return Order.assert(x); }
      export function runAllows(x: unknown) { return Order.allows(x); }
      export function runTrim(x: unknown) { return Trimmed(x); }
      export function runTrimAllows(x: unknown) { return Trimmed.allows(x); }
    `;

    const pair = await buildPair(src);
    try {
      assertZeroEval(pair.compiledCode);
      if (shouldAssertOptimized("arktype")) {
        // ArkType itself uses JIT `new Function` internally — compiled bundle MUST strip it 100%!
        expect(pair.compiledCode).not.toContain("arkKind");
        expect(pair.compiledCode).not.toContain("ArkErrors");
      }

      const payloads: unknown[] = [
        { sku: "ABC", qty: 2, items: ["x", "y"] },
        { sku: "XYZ", qty: 1, coupon: "SAVE10", tier: "pro", items: [] },
        // Invalid
        { sku: "", qty: 1, items: [] },
        { sku: "ABC", qty: 1.5, items: [] },
        { sku: "ABC", qty: 1, items: [], extra: 1 },
        { sku: "ABC", qty: 1, coupon: undefined, items: [] },
        { sku: "ABC", qty: 1, tier: "vip", items: [] },
        null,
        42,
      ];

      for (const p of payloads) {
        const natAllows = pair.nativeMod.runAllows!(p);
        const cmpAllows = pair.compiledMod.runAllows!(p);
        expect(cmpAllows).toBe(natAllows);

        let natOk = true;
        let natVal: unknown;
        try {
          natVal = pair.nativeMod.runAssert!(p);
        } catch {
          natOk = false;
        }
        if (natOk) {
          expect(pair.compiledMod.runAssert!(p)).toEqual(natVal);
          expect(pair.compiledMod.runApply!(p)).toEqual(natVal);
        } else {
          expect(() => pair.compiledMod.runAssert!(p)).toThrow();
          const errObj = pair.compiledMod.runApply!(p) as { summary?: string; count?: number; throw?: () => never };
          expect(typeof errObj.summary).toBe("string");
          expect(errObj.count).toBe(1);
          expect(() => errObj.throw!()).toThrow();
        }
      }

      expect(pair.compiledMod.runTrim!("  hi  ")).toBe("hi");
      expect(pair.compiledMod.runTrimAllows!("  hi  ")).toBe(true);
      expect(pair.compiledMod.runTrimAllows!(123)).toBe(false);
    } finally {
      await pair.cleanup();
    }
  });

  test("Yup v1: strict & non-strict coercion, noUnknown, exact, required/nullable/default, oneOf/notOneOf, 100% stripped", async () => {
    const src = `
      import * as yup from "yup";

      const StrictProfile = yup
        .object({
          name: yup.string().required().min(2),
          age: yup.number().required().integer().min(0),
          role: yup.string().oneOf(["admin", "user"]).required(),
          banned: yup.string().notOneOf(["root"]).optional(),
        })
        .noUnknown()
        .strict();

      const CoerceForm = yup
        .object({
          count: yup.number().required().integer().min(1),
          active: yup.boolean().default(false),
          label: yup.string().trim().lowercase().required(),
        })
        .noUnknown();

      export function validateStrict(x: unknown) { return StrictProfile.validateSync(x); }
      export function isValidStrict(x: unknown) { return StrictProfile.isValidSync(x); }
      export function validateCoerce(x: unknown) { return CoerceForm.validateSync(x); }
      export function castCoerce(x: unknown) { return CoerceForm.cast(x); }
    `;

    const pair = await buildPair(src);
    try {
      assertZeroEval(pair.compiledCode);
      if (shouldAssertOptimized("yup")) {
        expect(pair.compiledCode).not.toContain("__isYupSchema__");
        expect(pair.compiledCode).not.toContain("ValidationError");
      }

      const strictPayloads: unknown[] = [
        { name: "Leo", age: 30, role: "admin" },
        { name: "Ada", age: 25, role: "user", banned: "guest" },
        // Invalid
        { name: "A", age: 30, role: "admin" },
        { name: "Leo", age: "30", role: "admin" }, // strict rejects string coercion
        { name: "Leo", age: 30, role: "other" },
        { name: "Leo", age: 30, role: "admin", banned: "root" },
        { name: "Leo", age: 30, role: "admin", extra: 1 },
        null,
      ];

      for (const p of strictPayloads) {
        const natValid = pair.nativeMod.isValidStrict!(p);
        expect(pair.compiledMod.isValidStrict!(p)).toBe(natValid);
        if (natValid) {
          expect(pair.compiledMod.validateStrict!(p)).toEqual(pair.nativeMod.validateStrict!(p));
        } else {
          expect(() => pair.compiledMod.validateStrict!(p)).toThrow();
        }
      }

      const coercePayloads: unknown[] = [
        { count: "5", active: "true", label: "  HELLO  ", extra: "stripped" },
        { count: 3, label: "World" },
        { count: "0", label: "fail" },
        { count: "abc", label: "fail" },
      ];

      for (const p of coercePayloads) {
        let natOk = true;
        let natVal: unknown;
        try {
          natVal = pair.nativeMod.validateCoerce!(p);
        } catch {
          natOk = false;
        }
        if (natOk) {
          expect(pair.compiledMod.validateCoerce!(p)).toEqual(natVal);
        } else {
          expect(() => pair.compiledMod.validateCoerce!(p)).toThrow();
        }
      }

      expect(pair.compiledMod.castCoerce!({ count: "7", active: "1", label: " Hi ", extra: 1 })).toEqual(
        pair.nativeMod.castCoerce!({ count: "7", active: "1", label: " Hi ", extra: 1 }),
      );
    } finally {
      await pair.cleanup();
    }
  });

  test("Zod v3 AST compatibility: extracts Zod v3 _def.typeName graphs cleanly", async () => {
    const v3Schema = {
      _def: {
        typeName: "ZodObject",
        unknownKeys: "strict",
        shape: () => ({
          name: { _def: { typeName: "ZodString", checks: [{ kind: "min", value: 2 }, { kind: "trim" }] } },
          age: { _def: { typeName: "ZodNumber", checks: [{ kind: "int" }, { kind: "min", value: 0, inclusive: true }] } },
          role: { _def: { typeName: "ZodEnum", values: ["admin", "user"] } },
        }),
      },
    };
    const ir = extractZodIR(v3Schema);
    const code = compileIRToModule(ir, { runtimeSpecifier: SCHEMA_RUNTIME });
    assertZeroEval(code);
    // Verify monomorphic object literal + rejectsUndefined key-check elision!
    expect(code).toContain("return { name:");
    expect(code).not.toContain('"name" in v');

    const dir = await mkdtemp(join(tmpdir(), "alloykit-zodv3-"));
    try {
      const modPath = join(dir, "v3.mjs");
      const built = await esbuild.build({
        stdin: { contents: code, resolveDir: REPO_ROOT, loader: "ts" },
        bundle: true,
        format: "esm",
        platform: "neutral",
        write: false,
      });
      await writeFile(modPath, built.outputFiles![0]!.text);
      const mod = (await import(pathToFileURL(modPath).href)) as {
        parse: (v: unknown) => unknown;
        safeParse: (v: unknown) => { ok: boolean; value?: unknown };
      };
      expect(mod.parse({ name: "  Ada  ", age: 28, role: "admin" })).toEqual({
        name: "Ada",
        age: 28,
        role: "admin",
      });
      expect(mod.safeParse({ name: "A", age: 28, role: "admin" }).ok).toBe(false);
      expect(mod.safeParse({ name: "Ada", age: 28, role: "admin", extra: 1 }).ok).toBe(false);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Graceful onUnsupported: 'fallback' preserves native library for dynamic schemas while compiling static ones", async () => {
    const src = `
      import { z } from "zod";

      const StaticUser = z.object({ name: z.string().min(1), count: z.number().int() });
      const DynamicUser = z.object({ a: z.number(), b: z.number() }).refine((v) => v.a < v.b, "a must be < b");

      export function parseStatic(x: unknown) { return StaticUser.parse(x); }
      export function parseDynamic(x: unknown) { return DynamicUser.safeParse(x); }
    `;

    const pair = await buildPair(src, { onUnsupported: "fallback" });
    try {
      if (isPerFileOracle()) {
        // StaticUser compiled, DynamicUser gracefully fell back!
        expect(pair.diagnostics.some((d) => d.kind === "compiled")).toBe(true);
        expect(pair.diagnostics.some((d) => d.kind === "fallback")).toBe(true);
      }

      expect(pair.compiledMod.parseStatic!({ name: "ok", count: 5, extra: "stripped" })).toEqual({
        name: "ok",
        count: 5,
      });
      expect(pair.compiledMod.parseDynamic!({ a: 1, b: 2 })).toEqual({ success: true, data: { a: 1, b: 2 } });
      expect((pair.compiledMod.parseDynamic!({ a: 5, b: 2 }) as { success: boolean }).success).toBe(false);
    } finally {
      await pair.cleanup();
    }
  });

  test("Nested calls & top-level evaluation have zero TDZ and zero overlapping edits; codegen uses monomorphic literals & ObjectEmitHints", async () => {
    const src = `
      import { z } from "zod";

      const Inner = z.object({ kind: z.literal("a"), x: z.number() });
      const Union = z.discriminatedUnion("kind", [
        Inner,
        z.object({ kind: z.literal("b"), y: z.string() }),
      ]);

      export const BOOT_VALUE = Union.parse(Inner.parse({ kind: "a", x: 7, extra: true }));
      export function run(v: unknown) { return Union.parse(v); }
    `;

    const transformed = await transformSchemaSource(src, join(REPO_ROOT, "virtual-test.ts"), {
      nodePaths: NODE_PATHS,
      onUnsupported: "error",
    });
    expect(transformed).not.toBeNull();
    // Monomorphic object literal + discriminated-union ObjectEmitHints (knownDisc skips rechecking `kind`!)
    expect(transformed!.code).toContain('return { kind: "a", x:');
    expect(transformed!.code).toContain('return { kind: "b", y:');
    expect(transformed!.code).toContain("switch (v.kind)");

    const pair = await buildPair(src);
    try {
      assertZeroEval(pair.compiledCode);
      expect(pair.compiledMod.BOOT_VALUE as unknown).toEqual({ kind: "a", x: 7 });
      expect(pair.compiledMod.run!({ kind: "b", y: "hi", ignored: 1 })).toEqual({ kind: "b", y: "hi" });
      expect(() => pair.compiledMod.run!({ kind: "c" })).toThrow();
    } finally {
      await pair.cleanup();
    }
  });

  test("Recursive schemas (z.lazy, v.lazy, yup.lazy), __proto__ pollution safety, and lazy-stack safeParse errors", async () => {
    const src = `
      import { z } from "zod";
      import * as v from "valibot";

      interface TreeNode {
        name: string;
        children: TreeNode[];
      }

      const ZodTree: z.ZodType<TreeNode> = z.lazy(() =>
        z.strictObject({
          name: z.string().min(1),
          children: z.array(ZodTree),
        }),
      );

      const ValibotTree: v.GenericSchema<TreeNode> = v.lazy(() =>
        v.strictObject({
          name: v.pipe(v.string(), v.minLength(1)),
          children: v.array(ValibotTree),
        }),
      );

      export function zodTree(x: unknown) { return ZodTree.safeParse(x); }
      export function valibotTree(x: unknown) { return v.safeParse(ValibotTree, x); }
    `;

    const pair = await buildPair(src);
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        expect(pair.compiledCode).not.toContain("_zod");
        expect(pair.compiledCode).not.toContain("ValiError");
      }

      const validTree = { name: "root", children: [{ name: "a", children: [] }, { name: "b", children: [{ name: "c", children: [] }] }] };
      const badTree = { name: "root", children: [{ name: "", children: [] }] };
      const protoPollute = JSON.parse('{"name":"root","children":[],"__proto__":{"polluted":true}}');

      expect(pair.compiledMod.zodTree!(validTree)).toEqual(pair.nativeMod.zodTree!(validTree));
      expect(pair.compiledMod.valibotTree!(validTree)).toEqual(pair.nativeMod.valibotTree!(validTree));

      const zBad = pair.compiledMod.zodTree!(badTree) as { success: boolean; error: Error & { path: string } };
      expect(zBad.success).toBe(false);
      expect(zBad.error).toBeInstanceOf(Error);
      if (isPerFileOracle()) {
        expect(zBad.error.path).toBe("$.children[0].name");
      }
      expect(typeof zBad.error.stack).toBe("string");

      const vBad = pair.compiledMod.valibotTree!(badTree) as { success: boolean };
      expect(vBad.success).toBe(false);

      // Strict object rejects __proto__ key without polluting Object.prototype
      expect((pair.compiledMod.zodTree!(protoPollute) as { success: boolean }).success).toBe(
        (pair.nativeMod.zodTree!(protoPollute) as { success: boolean }).success,
      );
      expect(({} as Record<string, unknown>).polluted).toBeUndefined();
    } finally {
      await pair.cleanup();
    }
  });

  test("Polymorphic schema-parameter helper specialization (KeystoneDB parseJsonBody pattern) strips Valibot 100%", async () => {
    const src = `
      import * as v from "valibot";

      const PutSchema = v.object({
        key: v.pipe(v.string(), v.minLength(1)),
        val: v.number(),
      });
      const GetSchema = v.object({
        key: v.pipe(v.string(), v.minLength(1)),
      });

      function parseBody<S extends v.GenericSchema>(schema: S, raw: unknown) {
        const res = v.safeParse(schema, raw);
        return res.success ? { ok: true, data: res.output } : { ok: false };
      }

      export function handlePut(raw: unknown) {
        return parseBody(PutSchema, raw);
      }
      export function handleGet(raw: unknown) {
        return parseBody(GetSchema, raw);
      }
    `;

    const pair = await buildPair(src);
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        expect(pair.compiledCode).not.toContain("safeParseAsync");
        expect(pair.compiledCode).not.toContain("minLength");
      }

      expect(pair.compiledMod.handlePut!({ key: "k1", val: 42 })).toEqual(pair.nativeMod.handlePut!({ key: "k1", val: 42 }));
      expect(pair.compiledMod.handlePut!({ key: "", val: 42 })).toEqual(pair.nativeMod.handlePut!({ key: "", val: 42 }));
      expect(pair.compiledMod.handleGet!({ key: "k1" })).toEqual(pair.nativeMod.handleGet!({ key: "k1" }));
      expect(pair.compiledMod.handleGet!({ key: 123 })).toEqual(pair.nativeMod.handleGet!({ key: 123 }));
    } finally {
      await pair.cleanup();
    }
  });

  test("Zod v4 soundness guards: z.exactOptional AOT parity + clean fallback on z.xor, z.stringbool, z.codec, z.looseRecord", async () => {
    const src = `
      import { z } from "zod";

      const ExactObj = z.object({ a: z.string().exactOptional() });
      const ExactSingle = z.string().exactOptional();
      const XorSchema = z.xor([z.object({ a: z.string() }), z.object({ b: z.number() })]);
      const BoolStr = z.stringbool();
      const NumCodec = z.codec(z.string(), z.number(), { decode: (s) => Number(s), encode: (n) => String(n) });
      const LooseRec = z.looseRecord(z.string().min(2), z.number());

      export function parseExactObj(x: unknown) { return ExactObj.safeParse(x); }
      export function parseExactSingle(x: unknown) { return ExactSingle.safeParse(x); }
      export function parseXor(x: unknown) { return XorSchema.safeParse(x); }
      export function parseBoolStr(x: unknown) { return BoolStr.safeParse(x); }
      export function parseCodec(x: unknown) { return NumCodec.safeParse(x); }
      export function parseLooseRec(x: unknown) { return LooseRec.safeParse(x); }
    `;

    const pair = await buildPair(src, { onUnsupported: "fallback" });
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        // ExactObj & ExactSingle MUST compile AOT; xor / stringbool / codec / looseRecord MUST fall back cleanly!
        expect(pair.diagnostics.filter((d) => d.kind === "compiled").length).toBe(2);
        expect(pair.diagnostics.filter((d) => d.kind === "fallback").length).toBe(4);
      }

      for (const inp of [{}, { a: "hi" }, { a: undefined }, { a: 123 }]) {
        expect((pair.compiledMod.parseExactObj!(inp) as { success: boolean }).success).toBe(
          (pair.nativeMod.parseExactObj!(inp) as { success: boolean }).success,
        );
      }
      for (const inp of ["hi", undefined, 123]) {
        expect((pair.compiledMod.parseExactSingle!(inp) as { success: boolean }).success).toBe(
          (pair.nativeMod.parseExactSingle!(inp) as { success: boolean }).success,
        );
      }
      for (const inp of [{ a: "ok" }, { b: 1 }, { a: "ok", b: 1 }, {}]) {
        expect((pair.compiledMod.parseXor!(inp) as { success: boolean }).success).toBe(
          (pair.nativeMod.parseXor!(inp) as { success: boolean }).success,
        );
      }
      for (const inp of ["true", "false", "maybe"]) {
        expect(pair.compiledMod.parseBoolStr!(inp)).toEqual(pair.nativeMod.parseBoolStr!(inp));
      }
      expect(pair.compiledMod.parseCodec!("42")).toEqual(pair.nativeMod.parseCodec!("42"));
      expect(pair.compiledMod.parseLooseRec!({ ab: 1, x: "keep" })).toEqual(
        pair.nativeMod.parseLooseRec!({ ab: 1, x: "keep" }),
      );
    } finally {
      await pair.cleanup();
    }
  });

  test("Adversarial helper specialization guards: named export, recursion, sibling defaults, var redecl, arguments, optional chaining, catch shadowing, and directive prologue", async () => {
    const src = `"use strict";
      import * as v from "valibot";
      import { z } from "zod";
      import { type } from "arktype";
      import { compile } from "@alloykit/schema";

      const V1 = v.object({ a: v.string() });
      const V2 = v.object({ b: v.number() });
      const Z1 = z.object({ a: z.string() });
      const ArkS = type({ a: "string" });

      // 1. Named re-export escapes -> MUST NOT specialize
      function exportedHelper(raw: unknown, schema: any) { return v.safeParse(schema, raw); }
      export { exportedHelper };
      export function callExported(raw: unknown) { return exportedHelper(raw, V1); }

      // 2. Self-recursive helper -> MUST track & compile BOTH outer and recursive call sites!
      function recursiveHelper(raw: unknown, schema: any, retry: boolean): any {
        const res = v.safeParse(schema, raw);
        if (!res.success && retry) return recursiveHelper(raw, V2, false);
        return res;
      }
      export function callRecursive(raw: unknown) { return recursiveHelper(raw, V1, true); }

      // 3. Sibling parameter default referencing schema -> MUST NOT specialize
      function siblingDefaultHelper(raw: unknown, schema: any, kind = schema.type) {
        return { ok: v.safeParse(schema, raw).success, kind };
      }
      export function callSiblingDefault(raw: unknown) { return siblingDefaultHelper(raw, V1); }

      // 4. Function-scoped var schema = V2 inside branch -> MUST NOT specialize
      function varRedeclHelper(raw: unknown, schema: any, useAlt: boolean) {
        if (useAlt) { var schema = V2; }
        return v.safeParse(schema, raw);
      }
      export function callVarRedecl(raw: unknown, useAlt: boolean) { return varRedeclHelper(raw, V1, useAlt); }

      // 5. arguments access -> MUST NOT specialize
      function argsHelper(raw: unknown, schema: any) {
        return { ok: v.safeParse(schema, raw).success, kind: arguments[1].type };
      }
      export function callArgs(raw: unknown) { return argsHelper(raw, V1); }

      // 6. Optional chaining schema?.parse -> MUST NOT specialize
      function optionalChainHelper(raw: unknown, schema?: any) {
        return schema?.parse(raw);
      }
      export function callOptionalChain(raw: unknown) { return optionalChainHelper(raw, Z1); }

      // 7. catch (schema) shadowing -> SAFE to specialize!
      function catchShadowHelper(raw: unknown, schema: any) {
        try { return v.safeParse(schema, raw); }
        catch (schema) { return { err: schema }; }
      }
      export function callCatchShadow(raw: unknown) { return catchShadowHelper(raw, V1); }

      // 8. ArkType arrow wrapper + explicit compile(Z1) passed to helper -> ZERO spurious fallbacks!
      const arkWrap = (x: unknown) => ArkS(x);
      function runCompiled(raw: unknown, parser: any) { return parser.parse(raw); }
      export function callArkWrap(raw: unknown) { return arkWrap(raw); }
      export function callCompiledArg(raw: unknown) { return runCompiled(raw, compile(Z1)); }
    `;

    const pair = await buildPair(src, { onUnsupported: "fallback" });
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        // Zero spurious fallbacks from arkWrap or runCompiled(compile(Z1))!
        expect(pair.diagnostics.filter((d) => d.kind === "fallback").length).toBe(0);
      }

      // External caller passing a native Valibot schema to named-exported helper MUST work!
      const dynValibot = (await import(resolve(UPSTREAM_NODE_MODULES, "valibot/dist/index.mjs"))).object({
        c: (await import(resolve(UPSTREAM_NODE_MODULES, "valibot/dist/index.mjs"))).number(),
      });
      expect((pair.compiledMod.exportedHelper!({ c: 9 }, dynValibot) as { success: boolean }).success).toBe(true);
      expect(pair.compiledMod.callExported!({ a: "hi" })).toEqual(pair.nativeMod.callExported!({ a: "hi" }));
      expect(pair.compiledMod.callRecursive!({ b: 7 })).toEqual(pair.nativeMod.callRecursive!({ b: 7 }));
      expect(pair.compiledMod.callSiblingDefault!({ a: "hi" })).toEqual({ ok: true, kind: "object" });
      expect(pair.compiledMod.callVarRedecl!({ b: 9 }, true)).toEqual(pair.nativeMod.callVarRedecl!({ b: 9 }, true));
      expect(pair.compiledMod.callArgs!({ a: "hi" })).toEqual({ ok: true, kind: "object" });
      expect(pair.compiledMod.callOptionalChain!({ a: "hi" })).toEqual({ a: "hi" });
      expect(pair.compiledMod.callCatchShadow!({ a: "hi" })).toEqual(pair.nativeMod.callCatchShadow!({ a: "hi" }));
      expect(pair.compiledMod.callArkWrap!({ a: "hello" })).toEqual({ a: "hello" });
      expect(pair.compiledMod.callCompiledArg!({ a: "ok" })).toEqual({ a: "ok" });
    } finally {
      await pair.cleanup();
    }
  });

  test("ArkType non-enumerable own property descriptor preservation & Valibot dev-mode compile() fallback", async () => {
    const src = `
      import { type } from "arktype";
      const StrictArk = type({ "+": "reject", a: "string", "b?": "number", c: "string = 'def'" });
      export function parseArk(x: unknown) { return StrictArk(x); }
    `;

    const pair = await buildPair(src, { onUnsupported: "error" });
    try {
      const nonEnum: Record<string, unknown> = { a: "hi" };
      Object.defineProperty(nonEnum, "b", { value: 1, enumerable: false });
      const cmpArk = pair.compiledMod.parseArk!(nonEnum) as Record<string, unknown>;
      const natArk = pair.nativeMod.parseArk!(nonEnum) as Record<string, unknown>;
      expect(Object.keys(cmpArk).sort()).toEqual(Object.keys(natArk).sort());
      expect(Object.getOwnPropertyDescriptor(cmpArk, "b")?.enumerable).toBe(false);
      expect(Object.getOwnPropertyDescriptor(cmpArk, "b")?.value).toBe(1);
    } finally {
      await pair.cleanup();
    }

    // Exercise uncompiled/dev-mode runtime.ts compile(valibotSchema) directly
    const v = await import(resolve(UPSTREAM_NODE_MODULES, "valibot/dist/index.mjs"));
    const rt = await import(SCHEMA_RUNTIME);
    const dyn = v.object({ a: v.pipe(v.string(), v.minLength(3)) });
    const p = rt.compile(dyn);
    expect(p.parse({ a: "hello" })).toEqual({ a: "hello" });
    expect(p.safeParse({ a: "hello" })).toEqual({ ok: true, value: { a: "hello" } });
    expect(p.safeParse({ a: "hi" }).ok).toBe(false);
    expect(p.is({ a: "hello" })).toBe(true);
    expect(p.is({ a: "hi" })).toBe(false);

    // Audit #9 A9-3: custom prototype with read-only property, prototype setter, and read-only symbol in ArkType "+": "delete" mode
    const delSrc = `
      import { type } from "arktype";
      const Strip = type({ "+": "delete", a: "number", b: "string" });
      export const strip = (x: unknown) => Strip(x);
    `;
    const delPair = await buildPair(delSrc, { onUnsupported: "error" });
    try {
      const sym = Symbol("roSym");
      const proto: Record<PropertyKey, unknown> = {};
      Object.defineProperty(proto, "a", { value: 0, writable: false, enumerable: true, configurable: false });
      let setterCalls = 0;
      Object.defineProperty(proto, "b", {
        get() { return "protoB"; },
        set() { setterCalls++; },
        enumerable: true,
        configurable: true,
      });
      Object.defineProperty(proto, sym, { value: "protoSym", writable: false, enumerable: true, configurable: false });

      const makeInput = () => {
        const obj = Object.create(proto) as Record<PropertyKey, unknown>;
        Object.defineProperty(obj, "a", { value: 42, writable: true, enumerable: true, configurable: true });
        Object.defineProperty(obj, "b", { value: "ok", writable: true, enumerable: true, configurable: true });
        Object.defineProperty(obj, sym, { value: "ownSym", writable: true, enumerable: true, configurable: true });
        obj.extra = 999;
        return obj;
      };

      const natDel = delPair.nativeMod.strip!(makeInput()) as Record<PropertyKey, unknown>;
      const cmpDel = delPair.compiledMod.strip!(makeInput()) as Record<PropertyKey, unknown>;
      expect(setterCalls).toBe(0);
      expect(Object.getPrototypeOf(cmpDel)).toBe(proto);
      expect(cmpDel.a).toBe(natDel.a);
      expect(cmpDel.b).toBe(natDel.b);
      expect(cmpDel[sym]).toBe(natDel[sym]);
      expect(Object.keys(cmpDel)).toEqual(Object.keys(natDel));
      expect("extra" in cmpDel).toBe(false);

      // Non-enumerable own declared property in "+": "delete" mode preserves enumerable: false in ArkType v2!
      const nonEnumIn = { b: "ok", extra: 1 } as Record<string, unknown>;
      Object.defineProperty(nonEnumIn, "a", { value: 7, enumerable: false, writable: true, configurable: true });
      const cmpNonEnum = delPair.compiledMod.strip!(nonEnumIn) as Record<string, unknown>;
      expect(cmpNonEnum.a).toBe(7);
      expect(Object.getOwnPropertyDescriptor(cmpNonEnum, "a")?.enumerable).toBe(false);
      expect("extra" in cmpNonEnum).toBe(false);

      // ArkType v3 parity (root node_modules/arktype): strips undeclared own symbols & promotes non-enum declared keys to enumerable: true!
      const v3Dir = await mkdtemp(join(tmpdir(), "alloykit-arkv3-"));
      try {
        const v3Entry = join(v3Dir, "v3.ts");
        await writeFile(v3Entry, delSrc);
        const v3NodePaths = [join(REPO_ROOT, "node_modules")];
        const v3Alias = { "@alloykit/schema": SCHEMA_INDEX, "@alloykit/schema/runtime": SCHEMA_RUNTIME };
        const [v3NatRes, v3CmpRes] = await Promise.all([
          esbuild.build({ entryPoints: [v3Entry], bundle: true, format: "esm", platform: "neutral", mainFields: ["module", "main"], nodePaths: v3NodePaths, alias: v3Alias, write: false }),
          esbuild.build({
            entryPoints: [v3Entry],
            bundle: true,
            format: "esm",
            platform: "neutral",
            mainFields: ["module", "main"],
            nodePaths: v3NodePaths,
            alias: v3Alias,
            plugins: [{
              name: "alloykit-schema-v3-test",
              setup(build) {
                build.onLoad({ filter: /\.[cm]?[jt]sx?$/ }, async (args) => {
                  if (args.path.includes("node_modules")) return null;
                  const src = await Bun.file(args.path).text();
                  const out = await transformSchemaSource(src, args.path, { onUnsupported: "error", nodePaths: v3NodePaths });
                  return out ? { contents: out.code, loader: "ts" } : null;
                });
              },
            }],
            write: false,
          }),
        ]);
        const v3NatPath = join(v3Dir, "nat.mjs");
        const v3CmpPath = join(v3Dir, "cmp.mjs");
        await Promise.all([
          writeFile(v3NatPath, v3NatRes.outputFiles![0]!.text),
          writeFile(v3CmpPath, v3CmpRes.outputFiles![0]!.text),
        ]);
        const v3NatMod = (await import(pathToFileURL(v3NatPath).href)) as { strip: (x: unknown) => Record<PropertyKey, unknown> };
        const v3CmpMod = (await import(pathToFileURL(v3CmpPath).href)) as { strip: (x: unknown) => Record<PropertyKey, unknown> };

        // 1. Custom proto with read-only a, setter b, read-only symbol + extra key
        const v3Nat1 = v3NatMod.strip(makeInput());
        const v3Cmp1 = v3CmpMod.strip(makeInput());
        expect(setterCalls).toBe(0);
        expect(Object.getPrototypeOf(v3Cmp1)).toBe(proto);
        expect(Object.getOwnPropertySymbols(v3Cmp1).length).toBe(Object.getOwnPropertySymbols(v3Nat1).length);
        expect(v3Cmp1[sym]).toBe(v3Nat1[sym]);
        expect(Object.keys(v3Cmp1)).toEqual(Object.keys(v3Nat1));

        // 2. Non-enumerable own declared key `a` with extra key -> enumerable: true in ArkType v3!
        const makeNonEnum = (withExtra: boolean) => {
          const o: Record<string, unknown> = withExtra ? { b: "ok", extra: 99 } : { b: "ok" };
          Object.defineProperty(o, "a", { value: 7, enumerable: false, writable: true, configurable: true });
          return o;
        };
        for (const withExtra of [true, false]) {
          const n = v3NatMod.strip(makeNonEnum(withExtra));
          const c = v3CmpMod.strip(makeNonEnum(withExtra));
          expect(Object.keys(c)).toEqual(Object.keys(n));
          expect(Object.getOwnPropertyDescriptor(c, "a")?.enumerable).toBe(
            Object.getOwnPropertyDescriptor(n, "a")?.enumerable,
          );
        }
      } finally {
        await rm(v3Dir, { recursive: true, force: true });
      }
    } finally {
      await delPair.cleanup();
    }
  });

  test("Cloudflare Workflows patterns: pure closed v.custom / v.check / v.transform, 0-arg deterministic defaults/fallbacks, and wrapped v.array(row) helper specialization strip Valibot 100%", async () => {
    const src = `
      import * as v from "valibot";

      const NumberSchema = v.custom<number>((x) => typeof x === "number" && Number.isFinite(x));
      const NotArraySchema = v.custom<unknown>((x) => !Array.isArray(x));
      const StrictNotArrayObj = v.pipe(NotArraySchema, v.object({ id: v.string(), count: NumberSchema }));
      const LooseNotArrayObj = v.pipe(NotArraySchema, v.looseObject({ k: v.string() }));
      const NotArrayRec = v.pipe(NotArraySchema, v.record(v.string(), NumberSchema));
      const ChainedCustom = v.pipe(NotArraySchema, v.custom<unknown>((x) => x !== null));
      const JwtExpSchema = v.pipe(v.union([v.string(), v.number()]), v.toNumber());
      const PositiveCustomNum = v.pipe(NumberSchema, v.gtValue(0), v.integer());
      const RangeSchema = v.pipe(
        v.strictObject({ min: NumberSchema, max: NumberSchema }),
        v.check((o) => o.min <= o.max, "min must be <= max"),
      );
      const ScopeSchema = v.pipe(
        v.union([v.string(), v.array(v.string())]),
        v.transform((scope) => [scope].flat()),
      );
      const RevSchema = v.pipe(
        v.object({ revision: v.number() }),
        v.transform(({ revision }) => revision),
      );
      const DefaultsSchema = v.object({
        note: v.optional(v.nullable(v.string()), () => null),
        meta: v.fallback(v.record(v.string(), v.unknown()), () => ({})),
      });
      const RowA = v.object({ id: v.string(), count: NumberSchema });
      const RowB = v.object({ name: v.string() });

      async function queryAccount<T>(accountId: string, row: v.GenericSchema<unknown, T>, rows: unknown) {
        const parsed = v.safeParse(v.array(row), rows);
        return { accountId, ok: parsed.success, data: parsed.success ? parsed.output : null };
      }

      export function parseNumber(x: unknown) { return v.safeParse(NumberSchema, x); }
      export function parseNotArray(x: unknown) { return v.is(NotArraySchema, x); }
      export function parseRange(x: unknown) { return v.safeParse(RangeSchema, x); }
      export function parseScope(x: unknown) { return v.parse(ScopeSchema, x); }
      export function parseRev(x: unknown) { return v.parse(RevSchema, x); }
      export function parseDefaults(x: unknown) { return v.parse(DefaultsSchema, x); }
      export function parseNotArrObj(x: unknown) { return v.safeParse(StrictNotArrayObj, x); }
      export function parseNotArrLoose(x: unknown) { return v.safeParse(LooseNotArrayObj, x); }
      export function parseNotArrRec(x: unknown) { return v.safeParse(NotArrayRec, x); }
      export function parseChainedCustom(x: unknown) { return v.safeParse(ChainedCustom, x); }
      export function parseJwtExp(x: unknown) { return v.safeParse(JwtExpSchema, x); }
      export function parsePosCustomNum(x: unknown) { return v.safeParse(PositiveCustomNum, x); }
      export function queryA(rows: unknown) { return queryAccount("acc1", RowA, rows); }
      export function queryB(rows: unknown) { return queryAccount("acc2", RowB, rows); }
    `;

    const pair = await buildPair(src, { onUnsupported: "error" });
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        // Valibot MUST be 100% stripped!
        expect(pair.compiledCode).not.toContain("safeParseAsync");
        expect(pair.compiledCode).not.toContain("ValiError");
      }

      for (const n of [0, 42, -3.5, NaN, Infinity, "42"]) {
        expect((pair.compiledMod.parseNumber!(n) as { success: boolean }).success).toBe(
          (pair.nativeMod.parseNumber!(n) as { success: boolean }).success,
        );
      }
      for (const x of [{}, "hi", 1, null, [], [1, 2]]) {
        expect(pair.compiledMod.parseNotArray!(x)).toBe(pair.nativeMod.parseNotArray!(x));
      }
      for (const r of [{ min: 1, max: 5 }, { min: 5, max: 5 }, { min: 6, max: 5 }, { min: 1, max: 5, extra: 1 }]) {
        expect((pair.compiledMod.parseRange!(r) as { success: boolean }).success).toBe(
          (pair.nativeMod.parseRange!(r) as { success: boolean }).success,
        );
      }
      expect(pair.compiledMod.parseScope!("read")).toEqual(["read"]);
      expect(pair.compiledMod.parseScope!(["read", "write"])).toEqual(["read", "write"]);
      expect(pair.compiledMod.parseRev!({ revision: 7 })).toBe(7);

      // Verify () => ({}) allocates a FRESH object every call (no shared mutable default!)
      const d1 = pair.compiledMod.parseDefaults!({ meta: "bad" }) as { note: null; meta: Record<string, unknown> };
      const d2 = pair.compiledMod.parseDefaults!({ meta: "bad" }) as { note: null; meta: Record<string, unknown> };
      expect(d1).toEqual({ note: null, meta: {} });
      d1.meta.mutated = true;
      expect(d2.meta.mutated).toBeUndefined();

      expect(await pair.compiledMod.queryA!([{ id: "a", count: 2 }])).toEqual(
        await pair.nativeMod.queryA!([{ id: "a", count: 2 }]),
      );
      expect(await pair.compiledMod.queryA!([{ id: "a", count: Infinity }])).toEqual(
        await pair.nativeMod.queryA!([{ id: "a", count: Infinity }]),
      );
      expect(await pair.compiledMod.queryB!([{ name: "wf" }])).toEqual(
        await pair.nativeMod.queryB!([{ name: "wf" }]),
      );

      // v.pipe(NotArraySchema, v.object / v.looseObject / v.record / v.custom) & v.toNumber()
      for (const x of [{ id: "ok", count: 1 }, Object.assign([], { id: "ok", count: 1 }), null, { id: "ok", count: NaN }]) {
        expect((pair.compiledMod.parseNotArrObj!(x) as { success: boolean }).success).toBe(
          (pair.nativeMod.parseNotArrObj!(x) as { success: boolean }).success,
        );
      }
      expect(pair.compiledMod.parseNotArrLoose!({ k: "a", extra: 9 })).toEqual(
        pair.nativeMod.parseNotArrLoose!({ k: "a", extra: 9 }),
      );
      expect((pair.compiledMod.parseNotArrLoose!(Object.assign([], { k: "a" })) as { success: boolean }).success).toBe(false);
      expect(pair.compiledMod.parseNotArrRec!({ a: 1, b: 2 })).toEqual(pair.nativeMod.parseNotArrRec!({ a: 1, b: 2 }));
      expect((pair.compiledMod.parseNotArrRec!([]) as { success: boolean }).success).toBe(false);
      expect((pair.compiledMod.parseChainedCustom!({ ok: true }) as { success: boolean }).success).toBe(true);
      expect((pair.compiledMod.parseChainedCustom!(null) as { success: boolean }).success).toBe(false);
      expect((pair.compiledMod.parseChainedCustom!([]) as { success: boolean }).success).toBe(false);
      for (const exp of ["1700000000", 1700000000, "abc", "", "Infinity", NaN, null]) {
        const cmp = pair.compiledMod.parseJwtExp!(exp) as { success: boolean; output: unknown };
        const nat = pair.nativeMod.parseJwtExp!(exp) as { success: boolean; output: unknown };
        expect(cmp.success).toBe(nat.success);
        if (nat.success) expect(cmp.output).toBe(nat.output);
      }
      for (const n of [1, 42, 0, -1, 1.5, NaN, Infinity, "5"]) {
        expect((pair.compiledMod.parsePosCustomNum!(n) as { success: boolean }).success).toBe(
          (pair.nativeMod.parsePosCustomNum!(n) as { success: boolean }).success,
        );
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Closed-function soundness guards: closures with free variables, impure defaults, and exported wrapped helpers fall back cleanly", async () => {
    const src = `
      import * as v from "valibot";

      const ALLOWED = new Set(["prod", "staging"]);
      let seq = 0;

      const ClosureCustom = v.custom<string>((x) => typeof x === "string" && ALLOWED.has(x));
      const StatefulDefault = v.object({ id: v.optional(v.number(), () => ++seq) });
      const ParamFallback = v.fallback(v.number(), (info) => (info.issues.length > 0 ? -1 : 0));

      export function parseClosure(x: unknown) { return v.safeParse(ClosureCustom, x); }
      export function parseStateful(x: unknown) { return v.parse(StatefulDefault, x); }
      export function parseParamFallback(x: unknown) { return v.parse(ParamFallback, x); }
      // Exported helper wrapping param in v.array(row) MUST NOT emit noisy shadowed-ident esbuild error!
      export function exportedQuery<T>(row: v.GenericSchema<unknown, T>, rows: unknown) {
        return v.safeParse(v.array(row), rows);
      }
    `;

    const pair = await buildPair(src, { onUnsupported: "fallback" });
    try {
      if (isPerFileOracle()) {
        // ClosureCustom, StatefulDefault, ParamFallback fall back (3); exportedQuery skipped cleanly (0 noisy errors!)
        expect(pair.diagnostics.filter((d) => d.kind === "fallback").length).toBe(3);
      }

      expect((pair.compiledMod.parseClosure!("prod") as { success: boolean }).success).toBe(true);
      expect((pair.compiledMod.parseClosure!("dev") as { success: boolean }).success).toBe(false);
      expect(pair.compiledMod.parseStateful!({})).toEqual({ id: 1 });
      expect(pair.compiledMod.parseStateful!({})).toEqual({ id: 2 });
      expect(pair.compiledMod.parseParamFallback!("bad")).toBe(-1);
    } finally {
      await pair.cleanup();
    }
  });

  test("Batched slice evaluation + file-wide SharedEmitRegistry deduplicates shared recursive sub-schemas (KeystoneDB jsonValue/tupleItem pattern)", async () => {
    const src = `
      import * as v from "valibot";
      import { z } from "zod";

      type JsonValue = string | number | boolean | null | JsonValue[] | { [k: string]: JsonValue };
      const jsonValueSchema: v.GenericSchema<JsonValue> = v.lazy(() =>
        v.union([
          v.string(),
          v.number(),
          v.boolean(),
          v.null(),
          v.array(jsonValueSchema),
          v.record(v.string(), jsonValueSchema),
        ]),
      );

      type TupleItem = string | number | boolean | null | TupleItem[];
      const tupleItemSchema: v.GenericSchema<TupleItem> = v.lazy(() =>
        v.union([v.string(), v.number(), v.boolean(), v.null(), v.array(tupleItemSchema)]),
      );

      const PutBody = v.object({ key: v.array(tupleItemSchema), value: jsonValueSchema, ttl: v.optional(v.number()) });
      const BatchPutBody = v.object({ entries: v.array(v.object({ key: v.array(tupleItemSchema), value: jsonValueSchema })) });
      const CasBody = v.object({ key: v.array(tupleItemSchema), expected: jsonValueSchema, next: jsonValueSchema });
      const PatchBody = v.object({ key: v.array(tupleItemSchema), patch: v.record(v.string(), jsonValueSchema) });
      const QueryBody = v.object({ prefix: v.array(tupleItemSchema), filter: v.optional(jsonValueSchema) });
      const DeleteBody = v.object({ keys: v.array(v.array(tupleItemSchema)) });
      const StrictPair = z.strictObject({ a: z.string() });
      const IntersectPair = z.intersection(StrictPair, z.strictObject({ b: z.number() }));

      function parseJsonBody<S extends v.GenericSchema>(schema: S, raw: unknown) {
        return v.safeParse(schema, raw);
      }

      export function handlePut(x: unknown) { return parseJsonBody(PutBody, x); }
      export function handleBatch(x: unknown) { return parseJsonBody(BatchPutBody, x); }
      export function handleCas(x: unknown) { return parseJsonBody(CasBody, x); }
      export function handlePatch(x: unknown) { return parseJsonBody(PatchBody, x); }
      export function handleQuery(x: unknown) { return parseJsonBody(QueryBody, x); }
      export function handleDelete(x: unknown) { return parseJsonBody(DeleteBody, x); }
      export function handleStrict(x: unknown) { return StrictPair.safeParse(x); }
      export function handleIntersect(x: unknown) { return IntersectPair.safeParse(x); }
    `;

    const pair = await buildPair(src, { onUnsupported: "error" });
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        expect(pair.compiledCode).not.toContain("_zod");
        expect(pair.compiledCode).not.toContain("$ZodError");
        expect(pair.compiledCode).not.toContain("ValiError");

        // Verify shared recursive sub-schemas were emitted ONCE (not duplicated per outer schema!)
        // Count how many validator functions check `no union variant matched` — jsonValue + tupleItem = 2 (NOT 10+!)
        const unionFnMatches = pair.compiledCode.match(/no union variant matched/g) ?? [];
        expect(unionFnMatches.length).toBe(2);
      }

      // Verify exact parity on deeply nested recursive payloads & strict/intersect isolation!
      const nestedJson = { a: [1, "x", true, null, { deep: [2, false] }] };
      const nestedKey = ["users", 42, ["sub", null]];
      expect(pair.compiledMod.handlePut!({ key: nestedKey, value: nestedJson })).toEqual(
        pair.nativeMod.handlePut!({ key: nestedKey, value: nestedJson }),
      );
      expect(pair.compiledMod.handleBatch!({ entries: [{ key: nestedKey, value: nestedJson }] })).toEqual(
        pair.nativeMod.handleBatch!({ entries: [{ key: nestedKey, value: nestedJson }] }),
      );
      expect(pair.compiledMod.handleCas!({ key: nestedKey, expected: null, next: nestedJson })).toEqual(
        pair.nativeMod.handleCas!({ key: nestedKey, expected: null, next: nestedJson }),
      );
      expect(pair.compiledMod.handlePatch!({ key: nestedKey, patch: { x: nestedJson } })).toEqual(
        pair.nativeMod.handlePatch!({ key: nestedKey, patch: { x: nestedJson } }),
      );
      expect(pair.compiledMod.handleQuery!({ prefix: nestedKey, filter: nestedJson })).toEqual(
        pair.nativeMod.handleQuery!({ prefix: nestedKey, filter: nestedJson }),
      );
      expect(pair.compiledMod.handleDelete!({ keys: [nestedKey] })).toEqual(
        pair.nativeMod.handleDelete!({ keys: [nestedKey] }),
      );
      // Strict vs non-strict intersection MUST NOT collide in SharedEmitRegistry!
      expect((pair.compiledMod.handleStrict!({ a: "ok", b: 1 }) as { success: boolean }).success).toBe(false);
      expect(pair.compiledMod.handleIntersect!({ a: "ok", b: 1 })).toEqual(
        pair.nativeMod.handleIntersect!({ a: "ok", b: 1 }),
      );
      expect((pair.compiledMod.handleIntersect!({ a: "ok", b: 1, c: 2 }) as { success: boolean }).success).toBe(false);
    } finally {
      await pair.cleanup();
    }
  });

  test("Standard Schema v1 (~standard): compile(S) exposes ~standard & auto-mode S['~standard'].validate(x) strips Zod & Valibot 100%", async () => {
    const src = `
      import { z } from "zod";
      import * as v from "valibot";
      import { compile, type StandardSchemaV1 } from "@alloykit/schema";

      const TeamZod = z.object({
        name: z.string().min(1),
        users: z.array(z.object({ email: z.string().min(3), age: z.number().int() })),
      });
      const TeamValibot = v.object({
        name: v.pipe(v.string(), v.minLength(1)),
        users: v.array(v.object({ email: v.pipe(v.string(), v.minLength(3)), age: v.pipe(v.number(), v.integer()) })),
      });

      const compiledZod = compile(TeamZod);
      const compiledValibot = compile(TeamValibot);

      // Generic downstream Standard Schema v1 consumer (e.g. sValidator / TanStack Form / tRPC)
      function runStandard<O>(schema: StandardSchemaV1<unknown, O>, input: unknown) {
        const std = schema["~standard"];
        if (std.version !== 1) throw new Error("bad version");
        return std.validate(input);
      }

      export function viaCompiledZod(x: unknown) { return runStandard(compiledZod, x); }
      export function viaCompiledValibot(x: unknown) { return runStandard(compiledValibot, x); }
      export function autoZodStd(x: unknown) { return TeamZod["~standard"].validate(x); }
      export function autoValibotStd(x: unknown) { return TeamValibot["~standard"].validate(x); }
    `;

    const pair = await buildPair(src);
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        // Both Zod and Valibot stripped 100% even through Standard Schema v1!
        expect(pair.compiledCode).not.toContain("ZodObject");
        expect(pair.compiledCode).not.toContain("safeParseAsync");
      }

      const ok = { name: "core", users: [{ email: "a@b.io", age: 30 }] };
      const badNested = { name: "core", users: [{ email: "x", age: 30 }] };
      const badRoot = "not-an-object";

      for (const fn of ["viaCompiledZod", "viaCompiledValibot", "autoZodStd", "autoValibotStd"] as const) {
        const resOk = pair.compiledMod[fn]!(ok) as { value?: unknown; issues?: unknown };
        expect(resOk.issues).toBeUndefined();
        expect(resOk.value).toEqual(ok);

        const resBad = pair.compiledMod[fn]!(badNested) as { value?: unknown; issues?: Array<{ message: string; path?: unknown[] }> };
        expect(resBad.value).toBeUndefined();
        expect(Array.isArray(resBad.issues)).toBe(true);
        expect(resBad.issues!.length).toBeGreaterThan(0);
        expect(resBad.issues![0]!.path).toEqual(["users", 0, "email"]);

        const resRoot = pair.compiledMod[fn]!(badRoot) as { value?: unknown; issues?: Array<{ message: string; path?: unknown[] }> };
        expect(resRoot.value).toBeUndefined();
        expect(resRoot.issues!.length).toBeGreaterThan(0);
        expect(resRoot.issues![0]!.path).toBeUndefined();
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Bridge #3: Static JSON Schema folding (z.toJSONSchema + Standard JSON Schema v1) has exact parity, fresh-object mutation safety, clean fallback, and 100% Zod stripping", async () => {
    const bigFields = Array.from(
      { length: 45 },
      (_, i) => `field_${i}: z.string().min(1).max(64).describe("Description for field ${i}")`,
    ).join(",\n        ");
    const src = `
      import { z } from "zod";

      const SmallUser = z.strictObject({
        id: z.string().min(1),
        email: z.email(),
        role: z.enum(["admin", "member"]).default("member"),
      });

      const BigSchema = z.object({
        ${bigFields}
      });

      export function getSmallJsonSchema() {
        return z.toJSONSchema(SmallUser);
      }

      export function getDraft7JsonSchema() {
        return z.toJSONSchema(SmallUser, { target: "draft-07" });
      }

      export function getStdInputJsonSchema() {
        return SmallUser["~standard"].jsonSchema.input({ target: "draft-2020-12" });
      }

      export function getBigJsonSchema() {
        return z.toJSONSchema(BigSchema);
      }
    `;

    const pair = await buildPair(src, { onUnsupported: "error" });
    try {
      assertZeroEval(pair.compiledCode);
      if (isPerFileOracle()) {
        // 100% Zod stripped!
        expect(pair.compiledCode).not.toContain("_zod");
        expect(pair.compiledCode).not.toContain("$ZodError");
        expect(pair.compiledCode).not.toContain("toJSONSchema");
        // BigSchema (> 2 KB) uses hoisted JSON string + JSON.parse(...) for fresh mutable allocation!
        expect(pair.compiledCode).toContain("JSON.parse(");
      }

      // Exact bit-for-bit parity vs native Zod v4!
      expect(pair.compiledMod.getSmallJsonSchema!()).toEqual(pair.nativeMod.getSmallJsonSchema!());
      expect(pair.compiledMod.getDraft7JsonSchema!()).toEqual(pair.nativeMod.getDraft7JsonSchema!());
      expect(pair.compiledMod.getStdInputJsonSchema!()).toEqual(pair.nativeMod.getStdInputJsonSchema!());
      expect(pair.compiledMod.getBigJsonSchema!()).toEqual(pair.nativeMod.getBigJsonSchema!());

      // Mutation-aliasing soundness: mutating one returned schema MUST NOT affect subsequent calls!
      const s1 = pair.compiledMod.getSmallJsonSchema!() as Record<string, any>;
      s1.title = "MUTATED_SMALL";
      s1.properties.id.minLength = 999;
      const s2 = pair.compiledMod.getSmallJsonSchema!() as Record<string, any>;
      expect(s2.title).toBeUndefined();
      expect(s2.properties.id.minLength).toBe(1);

      const b1 = pair.compiledMod.getBigJsonSchema!() as Record<string, any>;
      b1.title = "MUTATED_BIG";
      b1.properties.field_0.maxLength = 1;
      const b2 = pair.compiledMod.getBigJsonSchema!() as Record<string, any>;
      expect(b2.title).toBeUndefined();
      expect(b2.properties.field_0.maxLength).toBe(64);
    } finally {
      await pair.cleanup();
    }

    // Dynamic opts / unrepresentable schema (z.date()) MUST fall back cleanly!
    const fallbackSrc = `
      import { z } from "zod";
      const S = z.object({ a: z.string() });
      const Unrep = z.object({ d: z.date() });
      export function getStatic() { return z.toJSONSchema(S); }
      export function getDynamic(target: "draft-07" | "draft-2020-12") { return z.toJSONSchema(S, { target }); }
      export function getUnrep() { try { return z.toJSONSchema(Unrep); } catch { return "threw"; } }
    `;
    const fbPair = await buildPair(fallbackSrc, { onUnsupported: "fallback" });
    try {
      expect(fbPair.compiledMod.getStatic!()).toEqual(fbPair.nativeMod.getStatic!());
      expect(fbPair.compiledMod.getDynamic!("draft-07")).toEqual(fbPair.nativeMod.getDynamic!("draft-07"));
      expect(fbPair.compiledMod.getUnrep!()).toBe("threw");
    } finally {
      await fbPair.cleanup();
    }
  });

  test("Bridge #2: tRPC .input/.output and Hono sValidator/zValidator auto-compile schema args with ~standard + safeParseAsync parity and 100% library stripping", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-bridge2-"));
    try {
      // Minimal faithful shims matching native @trpc/server v11, @hono/standard-validator, and @hono/zod-validator!
      const trpcShim = join(dir, "trpc-shim.mjs");
      const sValShim = join(dir, "sval-shim.mjs");
      const zValShim = join(dir, "zval-shim.mjs");
      await Promise.all([
        writeFile(
          trpcShim,
          `export const initTRPC = {
            create() {
              const makeProc = (inSchema, outSchema) => ({
                input(s) { return makeProc(s, outSchema); },
                output(s) { return makeProc(inSchema, s); },
                query(fn) {
                  return async (raw) => {
                    let parsed = raw;
                    if (inSchema) {
                      if (typeof inSchema === "function") parsed = inSchema(raw);
                      else if (inSchema["~standard"]) {
                        const r = await inSchema["~standard"].validate(raw);
                        if (r.issues) throw new Error(r.issues[0].message);
                        parsed = r.value;
                      } else parsed = inSchema.parse(raw);
                    }
                    const out = await fn({ input: parsed });
                    if (outSchema && outSchema["~standard"]) {
                      const r = await outSchema["~standard"].validate(out);
                      if (r.issues) throw new Error(r.issues[0].message);
                      return r.value;
                    }
                    return out;
                  };
                },
              });
              return { procedure: makeProc(null, null) };
            },
          };`,
        ),
        writeFile(
          sValShim,
          `export function sValidator(target, schema) {
            return async (val) => {
              const r = await schema["~standard"].validate(val);
              return r.issues ? { ok: false, target, message: r.issues[0].message } : { ok: true, target, data: r.value };
            };
          }`,
        ),
        writeFile(
          zValShim,
          `export function zValidator(target, schema) {
            return async (val) => {
              const r = await schema.safeParseAsync(val);
              return r.success ? { ok: true, target, data: r.data } : { ok: false, target };
            };
          }`,
        ),
      ]);

      const src = `
        import { initTRPC } from "@trpc/server";
        import { sValidator } from "@hono/standard-validator";
        import { zValidator } from "@hono/zod-validator";
        import { z } from "zod";
        import * as v from "valibot";

        const t = initTRPC.create();
        const CreateUserIn = z.strictObject({ name: z.string().trim().min(1), age: z.number().int().min(0) });
        const CreateUserOut = v.object({ ok: v.boolean(), label: v.string() });
        const QuerySchema = v.object({ q: v.pipe(v.string(), v.minLength(1)) });
        const BodyZod = z.object({ count: z.number().int().min(1) });

        export const createUser = t.procedure
          .input(CreateUserIn)
          .output(CreateUserOut)
          .query(({ input }: any) => ({ ok: true, label: input.name + ":" + input.age }));

        export const customFnProc = t.procedure
          .input((raw: unknown) => ({ custom: raw }))
          .query(({ input }: any) => input);

        export const honoStd = sValidator("query", QuerySchema);
        export const honoZod = zValidator("json", BodyZod);
      `;

      const entry = join(dir, "app.ts");
      await writeFile(entry, src);
      const diagnostics: AlloyKitDiagnostic[] = [];
      const alias = {
        "@alloykit/schema": SCHEMA_INDEX,
        "@alloykit/schema/runtime": SCHEMA_RUNTIME,
        "@trpc/server": trpcShim,
        "@hono/standard-validator": sValShim,
        "@hono/zod-validator": zValShim,
      };
      const [nativeRes, compiledRes] = await Promise.all([
        esbuild.build({ entryPoints: [entry], bundle: true, format: "esm", platform: "neutral", mainFields: ["module", "main"], nodePaths: NODE_PATHS, alias, write: false }),
        esbuild.build({ entryPoints: [entry], bundle: true, format: "esm", platform: "neutral", mainFields: ["module", "main"], nodePaths: NODE_PATHS, alias, plugins: [makeSchemaEsbuildPlugin("error", diagnostics)], write: false }),
      ]);

      const compiledCode = compiledRes.outputFiles![0]!.text;
      assertZeroEval(compiledCode);
      // Both Zod AND Valibot are 100% stripped from the bundle!
      expect(compiledCode).not.toContain("_zod");
      expect(compiledCode).not.toContain("ValiError");
      expect(diagnostics.filter((d) => d.kind === "compiled").length).toBe(4);
      expect(diagnostics.filter((d) => d.kind === "fallback").length).toBe(0);

      const nOut = join(dir, "native.mjs");
      const cOut = join(dir, "compiled.mjs");
      await Promise.all([writeFile(nOut, nativeRes.outputFiles![0]!.text), writeFile(cOut, compiledCode)]);
      const nativeMod = (await import(pathToFileURL(nOut).href)) as Record<string, (...a: unknown[]) => Promise<unknown>>;
      const compiledMod = (await import(pathToFileURL(cOut).href)) as Record<string, (...a: unknown[]) => Promise<unknown>>;

      // tRPC chained .input(Zod).output(Valibot) parity!
      expect(await compiledMod.createUser!({ name: "  Ada  ", age: 30 })).toEqual(
        await nativeMod.createUser!({ name: "  Ada  ", age: 30 }),
      );
      let cErr = false;
      try { await compiledMod.createUser!({ name: "", age: -1 }); } catch { cErr = true; }
      expect(cErr).toBe(true);
      // Custom function validator in .input((raw) => ...) stays untouched!
      expect(await compiledMod.customFnProc!("hi")).toEqual({ custom: "hi" });

      // Hono sValidator("query", Valibot) via ~standard.validate!
      expect(await compiledMod.honoStd!({ q: "alloy" })).toEqual(await nativeMod.honoStd!({ q: "alloy" }));
      expect(((await compiledMod.honoStd!({ q: "" })) as { ok: boolean }).ok).toBe(false);

      // Hono zValidator("json", Zod) via safeParseAsync!
      expect(await compiledMod.honoZod!({ count: 5 })).toEqual(await nativeMod.honoZod!({ count: 5 }));
      expect(((await compiledMod.honoZod!({ count: 0 })) as { ok: boolean }).ok).toBe(false);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Multi-file cross-module Zod schemas & shared RegExp constants strip zod 100% even in files without zod import", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-schema-xfile-"));
    try {
      const constantsPath = join(dir, "constants.ts");
      const schemasPath = join(dir, "schemas.ts");
      const barrelPath = join(dir, "index.ts");
      const routePath = join(dir, "route.ts");

      await writeFile(
        constantsPath,
        'export const SAFE_NAME = /^[a-z0-9_-]{2,20}$/;\nexport const MAX_AGE = 120;\n',
      );
      await writeFile(
        schemasPath,
        [
          'import { z } from "zod";',
          'import { SAFE_NAME, MAX_AGE } from "./constants";',
          'export const UserSchema = z.object({',
          '  name: z.string().regex(SAFE_NAME),',
          '  age: z.number().int().min(0).max(MAX_AGE),',
          '});',
          'export const formatTag = (s: string) => "user:" + s;',
        ].join("\n") + "\n",
      );
      await writeFile(barrelPath, 'export { UserSchema, formatTag } from "./schemas";\n');
      await writeFile(
        routePath,
        [
          'import { UserSchema, formatTag } from "./index";',
          'export function validateUser(raw: unknown) {',
          '  const res = UserSchema.safeParse(raw);',
          '  return res.success ? { ok: true, tag: formatTag(res.data.name), age: res.data.age } : { ok: false };',
          '}',
        ].join("\n") + "\n",
      );

      const nOut = join(dir, "native.mjs");
      const cOut = join(dir, "compiled.mjs");
      await esbuild.build({
        entryPoints: [routePath],
        bundle: true,
        format: "esm",
        outfile: nOut,
        nodePaths: NODE_PATHS,
      });
      await esbuild.build({
        entryPoints: [routePath],
        bundle: true,
        format: "esm",
        outfile: cOut,
        nodePaths: NODE_PATHS,
        plugins: [makeSchemaEsbuildPlugin("error")],
      });

      const compiledCode = await Bun.file(cOut).text();
      // Zod MUST be 100% stripped from the multi-file bundle!
      expect(compiledCode).not.toContain("_zod");
      expect(compiledCode).not.toContain("ZodError");
      expect(compiledCode.length).toBeLessThan(12_000);

      const nativeMod = (await import(pathToFileURL(nOut).href)) as Record<string, (x: unknown) => unknown>;
      const compiledMod = (await import(pathToFileURL(cOut).href)) as Record<string, (x: unknown) => unknown>;

      for (const p of [
        { name: "leo_1", age: 30 },
        { name: "a", age: 30 },
        { name: "BAD NAME!", age: 30 },
        { name: "ok_user", age: 121 },
        { name: "ok_user", age: 12.5 },
        null,
      ]) {
        expect(compiledMod.validateUser!(p)).toEqual(nativeMod.validateUser!(p));
      }
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Declaration-site z.compile(schema, { strict: true }) + branded identity .transform() strips zod 100% with zero new Function()", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-zcompile-"));
    try {
      await writeFile(
        join(dir, "entry.ts"),
        `
        import { z } from "zod";
        type BrandId = string & { readonly __brand: "BrandId" };
        const ID_RE = /^[a-z0-9_-]+$/;
        const idSchema = z.compile(
          z.object({ id: z.string().min(1).regex(ID_RE).transform((v): BrandId => v as BrandId) }),
          { strict: true },
        );
        export function parseId(x: unknown) {
          return idSchema.safeParse(x);
        }
        `,
      );
      const cOut = join(dir, "compiled.mjs");
      await esbuild.build({
        entryPoints: [join(dir, "entry.ts")],
        bundle: true,
        format: "esm",
        platform: "neutral",
        mainFields: ["module", "main"],
        target: "es2022",
        outfile: cOut,
        plugins: [makeSchemaEsbuildPlugin("error")],
        nodePaths: NODE_PATHS,
      });
      const compiledCode = await Bun.file(cOut).text();
      expect(compiledCode).not.toContain("ZodObject");
      expect(compiledCode).not.toContain("new Function");
      const mod = (await import(pathToFileURL(cOut).href + "?t=" + Date.now())) as {
        parseId: (x: unknown) => { success: boolean; data?: unknown };
      };
      expect(mod.parseId({ id: "user_1" })).toEqual({ success: true, data: { id: "user_1" } });
      expect(mod.parseId({ id: "NO!" }).success).toBe(false);

      // Soundness guard: exported `z.compile(...)` composed inside an uncompiled cross-file
      // `z.object({ id: idSchema, raw: customTransform })` must retain `._zod` (zero `optin` crash!)
      await writeFile(
        join(dir, "a.ts"),
        `
        import * as z from "zod";
        export const idSchema = z.compile(z.string().min(1), { strict: true });
        `,
      );
      await writeFile(
        join(dir, "b.ts"),
        `
        import * as z from "zod";
        import { idSchema } from "./a";
        export const rowSchema = z.compile(
          z.object({
            id: idSchema,
            raw: z.string().transform((v, ctx) => {
              if (!v) { ctx.addIssue({ code: "custom", message: "bad" }); return z.NEVER; }
              return v.toUpperCase();
            }),
          }).strict(),
          { strict: true },
        );
        export function parseRow(x: unknown) { return rowSchema.safeParse(x); }
        `,
      );
      const bOut = join(dir, "composed.mjs");
      await esbuild.build({
        entryPoints: [join(dir, "b.ts")],
        bundle: true,
        format: "esm",
        platform: "neutral",
        mainFields: ["module", "main"],
        target: "es2022",
        outfile: bOut,
        plugins: [makeSchemaEsbuildPlugin("fallback")],
        nodePaths: NODE_PATHS,
      });
      const modB = (await import(pathToFileURL(bOut).href + "?t=" + Date.now())) as {
        parseRow: (x: unknown) => { success: boolean; data?: unknown };
      };
      expect(modB.parseRow({ id: "abc", raw: "hi" })).toEqual({
        success: true,
        data: { id: "abc", raw: "HI" },
      });
      expect(modB.parseRow({ id: "abc", raw: "" }).success).toBe(false);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Valibot safeParse issues[i].path emits PathItem[] ({ type, origin, key }) or undefined at root, matching native Valibot", async () => {
    const pair = await buildPair(`
      import * as v from "valibot";
      const Schema = v.object({
        title: v.string(),
        mode: v.optional(v.literal("fast")),
        nested: v.optional(v.object({ id: v.string() })),
        items: v.optional(v.array(v.object({ id: v.number() }))),
      });
      export function check(x: unknown) {
        const r = v.safeParse(Schema, x);
        if (r.success) return { ok: true, output: r.output };
        return {
          ok: false,
          isMode: r.issues.some((i: any) => i.path?.[0]?.key === "mode"),
          paths: r.issues.map((i: any) => i.path?.map((p: any) => p.key).join(".") ?? "<root>"),
          types: r.issues.map((i: any) => i.path?.map((p: any) => p.type) ?? null),
        };
      }
    `);
    try {
      if (isPerFileOracle()) {
        expect(pair.compiledCode).not.toContain("~run");
      }
      for (const inp of [
        { title: "ok", mode: "fast", nested: { id: "a" }, items: [{ id: 1 }] },
        { title: "ok", mode: "bad" },
        { title: "ok", nested: { id: 42 } },
        { title: "ok", items: [{ id: "nope" }] },
        "not-an-object",
      ]) {
        expect(pair.compiledMod.check!(inp)).toEqual(pair.nativeMod.check!(inp));
      }
    } finally {
      await pair.cleanup();
    }
  });
});
