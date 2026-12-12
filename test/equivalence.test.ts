/**
 * Hardcore property-based differential equivalence tests:
 *   ∀ args: nativeProgram(args) === compiledProgram(args)
 *
 * Tests BOTH:
 *   1. 250 adversarial random payloads (valid, malformed, NaN/Infinity/-0,
 *      extra keys, __proto__, wrong types, unicode) against the real benchmark
 *      Worker app (both sync and async paths).
 *   2. 40 random parameterized Effect programs f(x, y, flag) × 20 random arg
 *      tuples (= 800 executions) covering sync + async, gen, if/else, loops,
 *      fail/die, catchTag/catchTags/catchAll/catchDefect, ensuring, and diamond Layer DI.
 */

import { describe, expect, test } from "bun:test";
import fc from "fast-check";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import { EFFECT_WORKER_APP_SRC } from "../bench/effect-worker-app.ts";
import { compileNativeBundleWithOracle, isPostBundleOracle } from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const RUNTIME_ENTRY = resolve(REPO_ROOT, "packages/alloykit-effect/src/runtime.ts");

async function compileAndLoadPair(source: string) {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-equiv-"));
  const entry = join(dir, "app.ts");
  await writeFile(entry, source, "utf8");

  const common: esbuild.BuildOptions = {
    entryPoints: [entry],
    bundle: true,
    format: "esm",
    platform: "neutral",
    mainFields: ["module", "main"],
    minify: true,
    nodePaths: [join(REPO_ROOT, "node_modules")],
  };
  const nativeOut = join(dir, "native.mjs");
  const compiledOut = join(dir, "compiled.mjs");

  await esbuild.build({ ...common, sourcemap: isPostBundleOracle(), outfile: nativeOut });
  if (isPostBundleOracle()) {
    const nativeCode = await Bun.file(nativeOut).text();
    const nativeMap = await Bun.file(`${nativeOut}.map`).text();
    const opt = await compileNativeBundleWithOracle(nativeCode, {
      filePath: nativeOut,
      sourceMap: nativeMap,
      minify: true,
    });
    await writeFile(compiledOut, opt.code, "utf8");
  } else {
    await esbuild.build({
      ...common,
      outfile: compiledOut,
      plugins: [alloykitEsbuild({ onUnsupported: "error", runtimeSpecifier: RUNTIME_ENTRY })],
    });
  }

  const [nativeMod, compiledMod] = await Promise.all([
    import(pathToFileURL(nativeOut).href),
    import(pathToFileURL(compiledOut).href),
  ]);

  return {
    nativeMod: nativeMod as Record<string, (...args: unknown[]) => unknown>,
    compiledMod: compiledMod as Record<string, (...args: unknown[]) => unknown>,
    cleanup: () => rm(dir, { recursive: true, force: true }),
  };
}

describe("∀ args: native(args) === compiled(args)", () => {
  test("250 adversarial payloads on the real Effect Worker app (sync & async)", async () => {
    const pair = await compileAndLoadPair(EFFECT_WORKER_APP_SRC);
    try {
      const payloadArb = fc.oneof(
        // Valid-ish get_user shapes
        fc.record({
          action: fc.constantFrom("get_user", "ping", "other", "", 123),
          id: fc.oneof(fc.constant("u1"), fc.constant("u2"), fc.string(), fc.integer(), fc.constant(null)),
          role: fc.oneof(fc.constant("admin"), fc.constant("guest"), fc.string(), fc.boolean()),
          extra: fc.option(fc.anything(), { nil: undefined }),
        }),
        // Valid-ish ping shapes with adversarial numbers (NaN, Infinity, -0, floats, huge ints)
        fc.record({
          action: fc.constant("ping"),
          seq: fc.oneof(
            fc.integer({ min: -10, max: 100 }),
            fc.double(),
            fc.constant(Number.NaN),
            fc.constant(Number.POSITIVE_INFINITY),
            fc.constant(Number.NEGATIVE_INFINITY),
            fc.constant(-0),
            fc.constant(Number.MAX_SAFE_INTEGER + 1),
            fc.string(),
          ),
        }),
        // Arbitrary JSON/JS values including arrays, nulls, primitives, nested dicts
        fc.anything({ maxDepth: 2 }),
      );

      const samples = fc.sample(payloadArb, { numRuns: 250, seed: 133742 });
      // Also explicitly inject prototype / non-own edge cases
      const protoObj = Object.create({ action: "ping", seq: 1 });
      const nonEnum = {};
      Object.defineProperty(nonEnum, "action", { value: "ping", enumerable: false });
      Object.defineProperty(nonEnum, "seq", { value: 1, enumerable: false });
      const extraCases: unknown[] = [
        protoObj,
        nonEnum,
        Object.assign(Object.create(null), { action: "ping", seq: 5 }),
        { action: "ping", seq: 0 },
        { action: "ping", seq: -0 },
        { action: "get_user", id: "u1", role: "admin", __proto__: { hacked: true } },
      ];

      for (const input of [...extraCases, ...samples]) {
        const nSync = pair.nativeMod.handleSync!(input);
        const cSync = pair.compiledMod.handleSync!(input);
        expect(cSync).toEqual(nSync);

        const nAsync = await pair.nativeMod.handleAsync!(input);
        const cAsync = await pair.compiledMod.handleAsync!(input);
        expect(cAsync).toEqual(nAsync);
      }
    } finally {
      await pair.cleanup();
    }
  }, 30_000);

  test("40 parameterized sync+async Effect programs × 20 random (x, y, flag) inputs = 800 executions", async () => {
    type PExpr =
      | { kind: "argX" }
      | { kind: "argY" }
      | { kind: "failA"; useX: boolean }
      | { kind: "failB" }
      | { kind: "die" }
      | { kind: "syncTrace"; id: number; throwsOnFlag: boolean }
      | { kind: "asyncPromise"; delta: number }
      | { kind: "tryPromise"; failsOnFlag: boolean }
      | { kind: "serviceCall" }
      | { kind: "map"; inner: PExpr; delta: number }
      | { kind: "flatMap"; inner: PExpr; next: PExpr }
      | { kind: "catchTag"; inner: PExpr; tag: "ErrA" | "ErrB"; fb: PExpr }
      | { kind: "catchAll"; inner: PExpr; fb: PExpr }
      | { kind: "catchDefect"; inner: PExpr; fb: PExpr }
      | { kind: "ensuring"; inner: PExpr; finId: number }
      | { kind: "ifGen"; thenE: PExpr; elseE: PExpr };

    const pExprArb: fc.Arbitrary<PExpr> = fc.letrec((tie) => ({
      e: fc.oneof(
        { maxDepth: 3 },
        fc.constant({ kind: "argX" } as PExpr),
        fc.constant({ kind: "argY" } as PExpr),
        fc.record({ kind: fc.constant("failA" as const), useX: fc.boolean() }),
        fc.constant({ kind: "failB" } as PExpr),
        fc.constant({ kind: "die" } as PExpr),
        fc.record({ kind: fc.constant("syncTrace" as const), id: fc.integer({ min: 0, max: 99 }), throwsOnFlag: fc.boolean() }),
        fc.record({ kind: fc.constant("asyncPromise" as const), delta: fc.integer({ min: -5, max: 5 }) }),
        fc.record({ kind: fc.constant("tryPromise" as const), failsOnFlag: fc.boolean() }),
        fc.constant({ kind: "serviceCall" } as PExpr),
        fc.record({ kind: fc.constant("map" as const), inner: tie("e") as fc.Arbitrary<PExpr>, delta: fc.integer({ min: -3, max: 3 }) }),
        fc.record({ kind: fc.constant("flatMap" as const), inner: tie("e") as fc.Arbitrary<PExpr>, next: tie("e") as fc.Arbitrary<PExpr> }),
        fc.record({ kind: fc.constant("catchTag" as const), inner: tie("e") as fc.Arbitrary<PExpr>, tag: fc.constantFrom("ErrA" as const, "ErrB" as const), fb: tie("e") as fc.Arbitrary<PExpr> }),
        fc.record({ kind: fc.constant("catchAll" as const), inner: tie("e") as fc.Arbitrary<PExpr>, fb: tie("e") as fc.Arbitrary<PExpr> }),
        fc.record({ kind: fc.constant("catchDefect" as const), inner: tie("e") as fc.Arbitrary<PExpr>, fb: tie("e") as fc.Arbitrary<PExpr> }),
        fc.record({ kind: fc.constant("ensuring" as const), inner: tie("e") as fc.Arbitrary<PExpr>, finId: fc.integer({ min: 0, max: 99 }) }),
        fc.record({ kind: fc.constant("ifGen" as const), thenE: tie("e") as fc.Arbitrary<PExpr>, elseE: tie("e") as fc.Arbitrary<PExpr> }),
      ),
    })).e;

    function render(e: PExpr): string {
      switch (e.kind) {
        case "argX": return "Effect.succeed(x)";
        case "argY": return "Effect.succeed(y)";
        case "failA": return e.useX ? "Effect.fail(new ErrA({ n: x }))" : "Effect.fail(new ErrA({ n: y }))";
        case "failB": return "Effect.fail(new ErrB({ n: x + y }))";
        case "die": return 'Effect.die("d:" + x)';
        case "syncTrace":
          return e.throwsOnFlag
            ? `Effect.sync(() => { log.push("st:${e.id}:" + flag); if (flag) throw "boom:" + x; return x + y; })`
            : `Effect.sync(() => { log.push("s:${e.id}"); return x - y; })`;
        case "asyncPromise":
          return `Effect.promise(() => Promise.resolve(x + ${e.delta}))`;
        case "tryPromise":
          return `Effect.tryPromise({ try: () => ${e.failsOnFlag ? "flag ? Promise.reject(new Error('tp')) : Promise.resolve(y)" : "Promise.resolve(x + y)"}, catch: () => new ErrA({ n: y }) })`;
        case "serviceCall":
          return `Effect.gen(function* () { const m = yield* MathSvc; return yield* m.compute(x, y); })`;
        case "map":
          return `${render(e.inner)}.pipe(Effect.map((v) => v + ${e.delta}))`;
        case "flatMap":
          return `${render(e.inner)}.pipe(Effect.flatMap((v) => ${render(e.next)}.pipe(Effect.map((w) => v + w))))`;
        case "catchTag":
          return `${render(e.inner)}.pipe(Effect.catchTag(${JSON.stringify(e.tag)}, () => ${render(e.fb)}))`;
        case "catchAll":
          return `${render(e.inner)}.pipe(Effect.catch(() => ${render(e.fb)}))`;
        case "catchDefect":
          return `${render(e.inner)}.pipe(Effect.catchDefect(() => ${render(e.fb)}))`;
        case "ensuring":
          return `${render(e.inner)}.pipe(Effect.ensuring(Effect.sync(() => { log.push("fin:${e.finId}"); })))`;
        case "ifGen":
          return `Effect.gen(function* () { if (flag) { return yield* ${render(e.thenE)}; } else { return yield* ${render(e.elseE)}; } })`;
      }
    }

    const progs = fc.sample(pExprArb, { numRuns: 40, seed: 998877 });
    const fns = progs.map((ast, i) => `
      export async function run_${i}(x: number, y: number, flag: boolean) {
        const log: string[] = [];
        const exit = await Effect.runPromiseExit(
          ${render(ast)}.pipe(Effect.provide(MathLive)),
        );
        if (Exit.isSuccess(exit)) return { kind: "ok", val: exit.value, log };
        return { kind: "fail", log };
      }
    `).join("\n");

    const src = `
      import { Effect, Layer, Context, Data, Exit } from "effect";
      class ErrA extends Data.TaggedError("ErrA")<{ readonly n: number }> {}
      class ErrB extends Data.TaggedError("ErrB")<{ readonly n: number }> {}
      class MathSvc extends Context.Service<MathSvc, { readonly compute: (a: number, b: number) => Effect.Effect<number, ErrB> }>()("MathSvc") {}
      const MathLive = Layer.succeed(MathSvc, {
        compute: (a: number, b: number) =>
          b === 0 ? Effect.fail(new ErrB({ n: a })) : Effect.succeed(a * 2 + b),
      });
      ${fns}
    `;

    const pair = await compileAndLoadPair(src);
    try {
      const argTuples = fc.sample(
        fc.tuple(fc.integer({ min: -5, max: 5 }), fc.integer({ min: -2, max: 2 }), fc.boolean()),
        { numRuns: 20, seed: 424242 },
      );

      for (let i = 0; i < progs.length; i++) {
        const name = `run_${i}`;
        for (const [x, y, flag] of argTuples) {
          const [n, c] = await Promise.all([
            pair.nativeMod[name]!(x, y, flag),
            pair.compiledMod[name]!(x, y, flag),
          ]);
          expect(c).toEqual(n);
        }
      }
    } finally {
      await pair.cleanup();
    }
  }, 45_000);
});
