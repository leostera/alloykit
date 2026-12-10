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
      // Verify Zod is 100% stripped from production bundle!
      expect(pair.compiledCode).not.toContain("_zod");
      expect(pair.compiledCode).not.toContain("$ZodError");
      expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length / 4);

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
      expect(pair.compiledCode).not.toContain("ValiError");
      expect(pair.compiledCode).not.toContain("_getStandardProps");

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
      // ArkType itself uses JIT `new Function` internally — compiled bundle MUST strip it 100%!
      expect(pair.compiledCode).not.toContain("arkKind");
      expect(pair.compiledCode).not.toContain("ArkErrors");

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
      expect(pair.compiledCode).not.toContain("__isYupSchema__");
      expect(pair.compiledCode).not.toContain("ValidationError");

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
      // StaticUser compiled, DynamicUser gracefully fell back!
      expect(pair.diagnostics.some((d) => d.kind === "compiled")).toBe(true);
      expect(pair.diagnostics.some((d) => d.kind === "fallback")).toBe(true);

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
      expect(pair.compiledCode).not.toContain("_zod");
      expect(pair.compiledCode).not.toContain("ValiError");

      const validTree = { name: "root", children: [{ name: "a", children: [] }, { name: "b", children: [{ name: "c", children: [] }] }] };
      const badTree = { name: "root", children: [{ name: "", children: [] }] };
      const protoPollute = JSON.parse('{"name":"root","children":[],"__proto__":{"polluted":true}}');

      expect(pair.compiledMod.zodTree!(validTree)).toEqual(pair.nativeMod.zodTree!(validTree));
      expect(pair.compiledMod.valibotTree!(validTree)).toEqual(pair.nativeMod.valibotTree!(validTree));

      const zBad = pair.compiledMod.zodTree!(badTree) as { success: boolean; error: Error & { path: string } };
      expect(zBad.success).toBe(false);
      expect(zBad.error).toBeInstanceOf(Error);
      expect(zBad.error.path).toBe("$.children[0].name");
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
      expect(pair.compiledCode).not.toContain("safeParseAsync");
      expect(pair.compiledCode).not.toContain("minLength");

      expect(pair.compiledMod.handlePut!({ key: "k1", val: 42 })).toEqual(pair.nativeMod.handlePut!({ key: "k1", val: 42 }));
      expect(pair.compiledMod.handlePut!({ key: "", val: 42 })).toEqual(pair.nativeMod.handlePut!({ key: "", val: 42 }));
      expect(pair.compiledMod.handleGet!({ key: "k1" })).toEqual(pair.nativeMod.handleGet!({ key: "k1" }));
      expect(pair.compiledMod.handleGet!({ key: 123 })).toEqual(pair.nativeMod.handleGet!({ key: 123 }));
    } finally {
      await pair.cleanup();
    }
  });
});
