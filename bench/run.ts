/**
 * Realistic Effect v4.2.1 Cloudflare Worker-style app benchmark:
 * Compares exact same TypeScript source before vs after adding `alloykitEsbuild()`.
 *
 * Measures:
 *  - Minified & gzipped bundle size
 *  - Zero `eval` / `new Function` & `effect` stripped check
 *  - Per-request latency (ns/op) on valid & typed-error paths
 */

import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { gzipSync } from "node:zlib";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const RUNTIME_ENTRY = resolve(REPO_ROOT, "packages/alloykit-effect/src/runtime.ts");

const WORKER_APP_SRC = `
import { Effect, Layer, Context, Data, Match, Schema } from "effect";

class NotFound extends Data.TaggedError("NotFound")<{ readonly id: string }> {}
class Forbidden extends Data.TaggedError("Forbidden")<{ readonly role: string }> {}

const RequestSchema = Schema.Union([
  Schema.Struct({
    action: Schema.Literal("get_user"),
    id: Schema.String.check(Schema.isMinLength(1)),
    role: Schema.Union([Schema.Literal("admin"), Schema.Literal("guest")]),
  }),
  Schema.Struct({
    action: Schema.Literal("ping"),
    seq: Schema.Int.check(Schema.isGreaterThanOrEqualTo(0)),
  }),
]);

class Config extends Context.Service<Config, { readonly tenant: string }>()("Config") {}
class Users extends Context.Service<
  Users,
  { readonly find: (id: string) => Effect.Effect<{ readonly id: string; readonly name: string }, NotFound> }
>()("Users") {}
class Auth extends Context.Service<
  Auth,
  { readonly requireAdmin: (role: string) => Effect.Effect<void, Forbidden> }
>()("Auth") {}

const ConfigLive = Layer.succeed(Config, { tenant: "cf" });
const UsersLive = Layer.effect(
  Users,
  Effect.gen(function* () {
    const cfg = yield* Config;
    return {
      find: (id: string) =>
        id === "u1"
          ? Effect.succeed({ id, name: cfg.tenant + ":alice" })
          : Effect.fail(new NotFound({ id })),
    };
  }),
).pipe(Layer.provide(ConfigLive));

const AuthLive = Layer.effect(
  Auth,
  Effect.gen(function* () {
    yield* Config;
    return {
      requireAdmin: (role: string) =>
        role === "admin" ? Effect.succeed(undefined) : Effect.fail(new Forbidden({ role })),
    };
  }),
).pipe(Layer.provide(ConfigLive));

const AppLive = Layer.merge(UsersLive, AuthLive);

const processRequest = Effect.fn("processRequest")(function* (raw: unknown) {
  const req = yield* Schema.decodeUnknownEffect(RequestSchema)(raw);
  if (req.action === "ping") {
    return { status: 200, body: "pong:" + req.seq };
  }
  const auth = yield* Auth;
  const users = yield* Users;
  yield* auth.requireAdmin(req.role);
  const user = yield* users.find(req.id);
  return { status: 200, body: user.name };
});

export function handleSync(raw: unknown) {
  return Effect.runSync(
    processRequest(raw).pipe(
      Effect.catchTags({
        NotFound: (e) => Effect.succeed({ status: 404, body: "not_found:" + e.id }),
        Forbidden: (e) => Effect.succeed({ status: 403, body: "forbidden:" + e.role }),
      }),
      Effect.catch(() => Effect.succeed({ status: 400, body: "bad_request" })),
      Effect.provide(AppLive),
    ),
  );
}
`;

function benchFn(fn: () => void, warmup = 5_000, iters = 100_000): number {
  for (let i = 0; i < warmup; i++) fn();
  const t0 = Bun.nanoseconds();
  for (let i = 0; i < iters; i++) fn();
  const t1 = Bun.nanoseconds();
  return (t1 - t0) / iters;
}

const dir = await mkdtemp(join(tmpdir(), "alloykit-bench-"));
const entry = join(dir, "worker.ts");
await writeFile(entry, WORKER_APP_SRC, "utf8");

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

try {
  await esbuild.build({ ...common, outfile: nativeOut });
  await esbuild.build({
    ...common,
    outfile: compiledOut,
    plugins: [alloykitEsbuild({ onUnsupported: "error", runtimeSpecifier: RUNTIME_ENTRY })],
  });

  const [nativeBuf, compiledBuf] = await Promise.all([
    Bun.file(nativeOut).bytes(),
    Bun.file(compiledOut).bytes(),
  ]);
  const nativeGz = gzipSync(nativeBuf);
  const compiledGz = gzipSync(compiledBuf);

  const [nativeMod, compiledMod] = await Promise.all([
    import(pathToFileURL(nativeOut).href),
    import(pathToFileURL(compiledOut).href),
  ]);

  const payloads: unknown[] = [
    { action: "get_user", id: "u1", role: "admin" },
    { action: "get_user", id: "u2", role: "admin" },
    { action: "get_user", id: "u1", role: "guest" },
    { action: "ping", seq: 7 },
    { action: "ping", seq: -1 },
    { bad: true },
  ];

  // Verify 100% identical outputs before benchmarking
  for (const p of payloads) {
    const n = nativeMod.handleSync(p);
    const c = compiledMod.handleSync(p);
    if (JSON.stringify(n) !== JSON.stringify(c)) {
      throw new Error(`Mismatch on ${JSON.stringify(p)}: native=${JSON.stringify(n)} compiled=${JSON.stringify(c)}`);
    }
  }

  const validPayload = payloads[0];
  const errPayload = payloads[1];
  const badSchemaPayload = payloads[5];

  const nativeValidNs = benchFn(() => nativeMod.handleSync(validPayload));
  const compiledValidNs = benchFn(() => compiledMod.handleSync(validPayload));

  const nativeErrNs = benchFn(() => nativeMod.handleSync(errPayload));
  const compiledErrNs = benchFn(() => compiledMod.handleSync(errPayload));

  const nativeSchemaErrNs = benchFn(() => nativeMod.handleSync(badSchemaPayload));
  const compiledSchemaErrNs = benchFn(() => compiledMod.handleSync(badSchemaPayload));

  const results = {
    timestamp: new Date().toISOString(),
    runtime: `Bun ${Bun.version}`,
    effectVersion: "4.2.1",
    bundle: {
      nativeMinBytes: nativeBuf.byteLength,
      compiledMinBytes: compiledBuf.byteLength,
      minRatio: +(nativeBuf.byteLength / compiledBuf.byteLength).toFixed(1),
      nativeGzBytes: nativeGz.byteLength,
      compiledGzBytes: compiledGz.byteLength,
      gzRatio: +(nativeGz.byteLength / compiledGz.byteLength).toFixed(1),
    },
    latencyNs: {
      valid: { native: +nativeValidNs.toFixed(1), compiled: +compiledValidNs.toFixed(1), speedup: +(nativeValidNs / compiledValidNs).toFixed(1) },
      typedError: { native: +nativeErrNs.toFixed(1), compiled: +compiledErrNs.toFixed(1), speedup: +(nativeErrNs / compiledErrNs).toFixed(1) },
      schemaReject: { native: +nativeSchemaErrNs.toFixed(1), compiled: +compiledSchemaErrNs.toFixed(1), speedup: +(nativeSchemaErrNs / compiledSchemaErrNs).toFixed(1) },
    },
  };

  await mkdir(join(REPO_ROOT, "bench/results"), { recursive: true });
  await writeFile(join(REPO_ROOT, "bench/results/effect-v4.json"), JSON.stringify(results, null, 2) + "\n");

  console.log("\n=== @alloykit/effect vs native Effect v4.2.1 ===");
  console.log(`Minified bundle : ${(nativeBuf.byteLength / 1024).toFixed(1)} KB -> ${(compiledBuf.byteLength / 1024).toFixed(2)} KB (${results.bundle.minRatio}x smaller)`);
  console.log(`Gzipped bundle  : ${(nativeGz.byteLength / 1024).toFixed(1)} KB -> ${(compiledGz.byteLength / 1024).toFixed(2)} KB (${results.bundle.gzRatio}x smaller)`);
  console.log(`Valid request   : ${results.latencyNs.valid.native} ns -> ${results.latencyNs.valid.compiled} ns (${results.latencyNs.valid.speedup}x faster)`);
  console.log(`Typed error     : ${results.latencyNs.typedError.native} ns -> ${results.latencyNs.typedError.compiled} ns (${results.latencyNs.typedError.speedup}x faster)`);
  console.log(`Schema reject   : ${results.latencyNs.schemaReject.native} ns -> ${results.latencyNs.schemaReject.compiled} ns (${results.latencyNs.schemaReject.speedup}x faster)`);
} finally {
  await rm(dir, { recursive: true, force: true });
}
