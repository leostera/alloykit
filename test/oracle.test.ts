/**
 * Differential oracle & bundler E2E tests for @alloykit/effect.
 *
 * Every test compiles the EXACT same Effect v4 TypeScript source twice with esbuild:
 *   1. Native:   plain esbuild (ships real `effect@4.2.1`)
 *   2. Compiled: esbuild + `alloykitEsbuild()`
 * and asserts identical outputs, errors, defects, side-effect traces, zero `eval`,
 * and complete tree-shaking of `effect` on fiber-free programs.
 */

import { describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const RUNTIME_ENTRY = resolve(REPO_ROOT, "packages/alloykit-effect/src/runtime.ts");

interface BundlePair {
  readonly nativeCode: string;
  readonly compiledCode: string;
  readonly nativeMod: Record<string, any>;
  readonly compiledMod: Record<string, any>;
  readonly cleanup: () => Promise<void>;
}

async function buildAndLoadPair(
  source: string,
  options: { readonly onUnsupported?: "fallback" | "warn" | "error" } = {},
): Promise<BundlePair> {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-oracle-"));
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

  await esbuild.build({ ...common, outfile: nativeOut });
  await esbuild.build({
    ...common,
    outfile: compiledOut,
    plugins: [
      alloykitEsbuild({
        onUnsupported: options.onUnsupported ?? "error",
        runtimeSpecifier: RUNTIME_ENTRY,
      }),
    ],
  });

  const [nativeCode, compiledCode] = await Promise.all([
    Bun.file(nativeOut).text(),
    Bun.file(compiledOut).text(),
  ]);

  const [nativeMod, compiledMod] = await Promise.all([
    import(pathToFileURL(nativeOut).href),
    import(pathToFileURL(compiledOut).href),
  ]);

  return {
    nativeCode,
    compiledCode,
    nativeMod,
    compiledMod,
    cleanup: () => rm(dir, { recursive: true, force: true }),
  };
}

function assertEffectStrippedAndSafe(compiledCode: string) {
  expect(compiledCode).not.toContain("effect/Fiber");
  expect(compiledCode).not.toContain("effect/Effect");
  expect(compiledCode).not.toMatch(/\bnew Function\b/);
  expect(compiledCode).not.toMatch(/\beval\(/);
}

describe("@alloykit/effect differential oracle", () => {
  test("Effect.gen + pipe + fail vs die separation + ensuring unwind order", async () => {
    const src = `
      import { Effect, Data, Exit } from "effect";

      export class NotFound extends Data.TaggedError("NotFound")<{ readonly id: string }> {}
      export class Forbidden extends Data.TaggedError("Forbidden")<{ readonly reason: string }> {}

      export function runAll() {
        const log: string[] = [];

        // 1. Laziness: yielding same thunk twice runs twice
        let ticks = 0;
        const inc = Effect.sync(() => { ticks++; log.push("tick:" + ticks); return ticks; });
        const lazyRes = Effect.runSync(Effect.gen(function* () {
          const a = yield* inc;
          const b = yield* inc;
          return a + b;
        }));

        // 2. Typed failure caught by catchTag, non-matching tag passes through
        const caughtA = Effect.runSync(
          Effect.fail(new NotFound({ id: "42" })).pipe(
            Effect.catchTag("Forbidden", () => Effect.succeed("nope")),
            Effect.catchTag("NotFound", (e) => Effect.succeed("found:" + e.id)),
          ),
        );

        // 3. Defect (Effect.die & sync throw) bypasses catch / catchTag, caught by catchDefect
        const defectBypassed = Effect.runSyncExit(
          Effect.die("fatal-boom").pipe(
            Effect.catch(() => Effect.succeed("WRONG")),
          ),
        );
        const defectRecovered = Effect.runSync(
          Effect.sync(() => { throw new Error("sync-explode"); }).pipe(
            Effect.catch(() => Effect.succeed("WRONG")),
            Effect.catchDefect((d) => Effect.succeed("recovered:" + (d as Error).message)),
          ),
        );

        // 4. ensuring runs on succeed, fail, AND die in exact order
        const ensOk = Effect.runSync(
          Effect.succeed(10).pipe(
            Effect.map((n) => n * 2),
            Effect.ensuring(Effect.sync(() => { log.push("ens:ok"); })),
          ),
        );
        const ensFail = Effect.runSyncExit(
          Effect.fail(new Forbidden({ reason: "no" })).pipe(
            Effect.ensuring(Effect.sync(() => { log.push("ens:fail"); })),
          ),
        );
        const ensDie = Effect.runSyncExit(
          Effect.die("d").pipe(
            Effect.ensuring(Effect.sync(() => { log.push("ens:die"); })),
          ),
        );

        // 5. Effect.try catches throws into typed fail
        const tryRes = Effect.runSync(
          Effect.try({
            try: () => { throw new Error("bad-json"); },
            catch: (e) => new NotFound({ id: (e as Error).message }),
          }).pipe(Effect.catchTag("NotFound", (e) => Effect.succeed("try:" + e.id))),
        );

        // 6. Control flow inside Effect.gen (if/else + for loop)
        const loopRes = Effect.runSync(Effect.gen(function* () {
          let sum = 0;
          for (let i = 1; i <= 4; i++) {
            const v = yield* Effect.succeed(i);
            if (v % 2 === 0) {
              sum += yield* Effect.succeed(v * 10);
            } else {
              sum += v;
            }
          }
          return sum;
        }));

        return {
          lazyRes,
          caughtA,
          defectIsFailure: Exit.isFailure(defectBypassed),
          defectRecovered,
          ensOk,
          ensFailIsFailure: Exit.isFailure(ensFail),
          ensDieIsFailure: Exit.isFailure(ensDie),
          tryRes,
          loopRes,
          log,
        };
      }
    `;

    const pair = await buildAndLoadPair(src);
    try {
      assertEffectStrippedAndSafe(pair.compiledCode);
      // Compiled bundle should be dramatically smaller than native Effect bundle
      expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length / 10);
      expect(pair.compiledMod.runAll()).toEqual(pair.nativeMod.runAll());
    } finally {
      await pair.cleanup();
    }
  });

  test("Diamond Layer memoization + Service methods returning Effects + async tryPromise", async () => {
    const src = `
      import { Effect, Layer, Context, Data, Match } from "effect";

      class NotFound extends Data.TaggedError("NotFound")<{ readonly id: string }> {}
      class Unauthorized extends Data.TaggedError("Unauthorized")<{ readonly user: string }> {}

      class Config extends Context.Service<Config, { readonly prefix: string }>()("Config") {}
      class UserRepo extends Context.Service<
        UserRepo,
        { readonly find: (id: string) => Effect.Effect<string, NotFound> }
      >()("UserRepo") {}
      class Auth extends Context.Service<
        Auth,
        { readonly check: (u: string) => Effect.Effect<boolean, Unauthorized> }
      >()("Auth") {}

      export async function runServiceScenario(id: string) {
        let configBuilds = 0;

        const ConfigLive = Layer.sync(Config, () => {
          configBuilds++;
          return { prefix: "usr" };
        });

        const UserRepoLive = Layer.effect(
          UserRepo,
          Effect.gen(function* () {
            const cfg = yield* Config;
            return {
              find: (uid: string) =>
                uid === "1"
                  ? Effect.promise(() => Promise.resolve(cfg.prefix + ":alice"))
                  : Effect.fail(new NotFound({ id: uid })),
            };
          }),
        ).pipe(Layer.provide(ConfigLive));

        const AuthLive = Layer.effect(
          Auth,
          Effect.gen(function* () {
            const cfg = yield* Config;
            return {
              check: (u: string) =>
                u.startsWith(cfg.prefix)
                  ? Effect.succeed(true)
                  : Effect.fail(new Unauthorized({ user: u })),
            };
          }),
        ).pipe(Layer.provide(ConfigLive));

        const AppLive = Layer.merge(UserRepoLive, AuthLive);

        const loadProfile = Effect.fn("loadProfile")(function* (targetId: string) {
          const repo = yield* UserRepo;
          const auth = yield* Auth;
          const name = yield* repo.find(targetId);
          const ok = yield* auth.check(name);
          return { name, ok };
        });

        const result = await Effect.runPromise(
          loadProfile(id).pipe(
            Effect.map((p) => ({ status: 200, body: p.name })),
            Effect.catchTags({
              NotFound: (e) => Effect.succeed({ status: 404, body: "missing:" + e.id }),
              Unauthorized: (e) => Effect.succeed({ status: 403, body: "denied:" + e.user }),
            }),
            Effect.provide(AppLive),
          ),
        );

        const tagLabel = Match.value(
          (id === "1" ? new NotFound({ id }) : new Unauthorized({ user: id })) as NotFound | Unauthorized,
        ).pipe(
          Match.tag("NotFound", (e) => "nf:" + e.id),
          Match.tag("Unauthorized", (e) => "unauth:" + e.user),
          Match.exhaustive,
        );

        return { result, configBuilds, tagLabel };
      }
    `;

    const pair = await buildAndLoadPair(src);
    try {
      assertEffectStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length / 10);

      for (const id of ["1", "999"]) {
        const nativeRes = await pair.nativeMod.runServiceScenario(id);
        const compiledRes = await pair.compiledMod.runServiceScenario(id);
        expect(compiledRes).toEqual(nativeRes);
        expect(compiledRes.configBuilds).toBe(1); // Diamond Layer built ONCE!
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Fused Effect Schema v4 inside Effect.gen + standalone decodeUnknownSync & is", async () => {
    const src = `
      import { Effect, Schema } from "effect";

      const EventSchema = Schema.Union([
        Schema.Struct({
          type: Schema.Literal("join"),
          user: Schema.String.check(Schema.isMinLength(1)),
          tags: Schema.Array(Schema.String),
        }),
        Schema.Struct({
          type: Schema.Literal("score"),
          points: Schema.Int.check(Schema.isGreaterThanOrEqualTo(0)),
          note: Schema.optional(Schema.String),
        }),
      ]);

      export function handlePayload(raw: unknown) {
        return Effect.runSync(
          Effect.gen(function* () {
            const ev = yield* Schema.decodeUnknownEffect(EventSchema)(raw);
            return { ok: true as const, ev };
          }).pipe(
            Effect.catch(() => Effect.succeed({ ok: false as const, ev: null })),
          ),
        );
      }

      export function isEvent(raw: unknown): boolean {
        return Schema.is(EventSchema)(raw);
      }
    `;

    const pair = await buildAndLoadPair(src);
    try {
      assertEffectStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length / 10);

      const inputs: unknown[] = [
        { type: "join", user: "leo", tags: ["cf", "ts"] },
        { type: "join", user: "", tags: [] },
        { type: "score", points: 42 },
        { type: "score", points: 10, note: "gg" },
        { type: "score", points: -1 },
        { type: "score", points: 1.5 },
        { type: "unknown" },
        null,
        "nope",
      ];

      for (const input of inputs) {
        expect(pair.compiledMod.handlePayload(input)).toEqual(pair.nativeMod.handlePayload(input));
        expect(pair.compiledMod.isEvent(input)).toEqual(pair.nativeMod.isEvent(input));
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Hybrid fallback: fiber code stays on native Effect while hot path compiles", async () => {
    const src = `
      import { Effect, Fiber } from "effect";

      export function fastPath(x: number): number {
        return Effect.runSync(
          Effect.gen(function* () {
            const a = yield* Effect.succeed(x + 1);
            return a * 2;
          }),
        );
      }

      export async function fiberPath(x: number): Promise<number> {
        return Effect.runPromise(
          Effect.gen(function* () {
            const f = yield* Effect.forkChild(Effect.succeed(x + 10));
            return yield* Fiber.join(f);
          }),
        );
      }
    `;

    const pair = await buildAndLoadPair(src, { onUnsupported: "fallback" });
    try {
      expect(pair.compiledMod.fastPath(5)).toBe(pair.nativeMod.fastPath(5));
      expect(await pair.compiledMod.fiberPath(5)).toBe(await pair.nativeMod.fiberPath(5));
    } finally {
      await pair.cleanup();
    }
  });

  test("Sequential Effect.all short-circuits and concurrent Effect.all resolves all", async () => {
    const src = `
      import { Effect } from "effect";

      export async function testAll() {
        const log: string[] = [];
        const seqExit = Effect.runSyncExit(
          Effect.all([
            Effect.sync(() => { log.push("s1"); return 1; }),
            Effect.fail("stop"),
            Effect.sync(() => { log.push("s3-should-not-run"); return 3; }),
          ]),
        );

        const parRes = await Effect.runPromise(
          Effect.all(
            [
              Effect.promise(() => Promise.resolve(10)),
              Effect.promise(() => Promise.resolve(20)),
              Effect.succeed(30),
            ],
            { concurrency: "unbounded" },
          ),
        );

        return { seqTag: seqExit._tag, log, parRes };
      }
    `;

    const pair = await buildAndLoadPair(src);
    try {
      assertEffectStrippedAndSafe(pair.compiledCode);
      expect(await pair.compiledMod.testAll()).toEqual(await pair.nativeMod.testAll());
    } finally {
      await pair.cleanup();
    }
  });

  test("Wave 2 ops: ManagedRuntime (hoisted Layer), AllRecord, ForEach, Filter, Partition, Flip, Match, AcquireUseRelease, inline yield*", async () => {
    const src = `
      import { Effect, Layer, Context, ManagedRuntime, Data } from "effect";

      class NegErr extends Data.TaggedError("NegErr")<{ readonly n: number }> {}
      class Cfg extends Context.Service<Cfg, { readonly mult: number }>()("Cfg") {}

      let cfgBuilds = 0;
      const CfgLive = Layer.sync(Cfg, () => { cfgBuilds++; return { mult: 3 }; });
      const rt = ManagedRuntime.make(CfgLive);

      export function runWave2() {
        const log: string[] = [];

        // ManagedRuntime reuses hoisted Layer across calls (cfgBuilds === 1!)
        const m1 = rt.runSync(Effect.gen(function* () { const c = yield* Cfg; return c.mult * 2; }));
        const m2 = rt.runSync(Effect.gen(function* () { const c = yield* Cfg; return c.mult * 5; }));

        // Record Effect.all + inline yield* inside expressions + local thunk inside gen
        const recAndInline = Effect.runSync(Effect.gen(function* () {
          const step = Effect.succeed(10).pipe(Effect.map((x) => x + 1));
          const sum = (yield* step) + (yield* Effect.succeed(4));
          const rec = yield* Effect.all({ a: Effect.succeed("hi"), b: Effect.succeed(sum) });
          return rec;
        }));

        // forEach, filter, partition
        const colRes = Effect.runSync(Effect.gen(function* () {
          const doubled = yield* Effect.forEach([1, 2, 3], (n) => Effect.succeed(n * 2));
          const evens = yield* Effect.filter([1, 2, 3, 4], (n) => Effect.succeed(n % 2 === 0));
          const [passes, fails] = yield* Effect.partition([0, 1, 2, 3], (n) =>
            n % 2 === 0 ? Effect.fail(n) : Effect.succeed(n * 10),
          );
          return { doubled, evens, passes, fails };
        }));

        // flip, match, orElseSucceed, acquireUseRelease
        const flipped = Effect.runSync(Effect.fail("ok-now").pipe(Effect.flip));
        const matched = Effect.runSync(
          Effect.fail(new NegErr({ n: -5 })).pipe(
            Effect.match({ onFailure: (e) => "neg:" + e.n, onSuccess: () => "ok" }),
          ),
        );
        const orElseVal = Effect.runSync(Effect.fail("x").pipe(Effect.orElseSucceed(() => 99)));
        const acqVal = Effect.runSync(
          Effect.acquireUseRelease(
            Effect.sync(() => { log.push("acq"); return "handle"; }),
            (h) => Effect.sync(() => { log.push("use:" + h); return h.toUpperCase(); }),
            (h) => Effect.sync(() => { log.push("rel:" + h); }),
          ),
        );

        return { m1, m2, cfgBuilds, recAndInline, colRes, flipped, matched, orElseVal, acqVal, log };
      }
    `;

    const pair = await buildAndLoadPair(src);
    try {
      assertEffectStrippedAndSafe(pair.compiledCode);
      const nRes = pair.nativeMod.runWave2();
      const cRes = pair.compiledMod.runWave2();
      expect(cRes).toEqual(nRes);
      expect(cRes.cfgBuilds).toBe(1);
    } finally {
      await pair.cleanup();
    }
  });
});
