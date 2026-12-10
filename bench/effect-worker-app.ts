/**
 * Shared Effect v4.2.1 Cloudflare Worker source used across:
 *   - Multi-runtime benchmark (Bun JSC, Node V8, native workerd V8)
 *   - Property-based ∀ args differential equivalence tests
 */

export const EFFECT_WORKER_APP_SRC = `
import { Effect, Layer, Context, ManagedRuntime, Data, Match, Schema } from "effect";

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
  {
    readonly find: (id: string) => Effect.Effect<{ readonly id: string; readonly name: string }, NotFound>;
    readonly findAsync: (id: string) => Effect.Effect<{ readonly id: string; readonly name: string }, NotFound>;
  }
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
      findAsync: (id: string) =>
        id === "u1"
          ? Effect.promise(() => Promise.resolve({ id, name: cfg.tenant + ":alice" }))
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
const AppRuntime = ManagedRuntime.make(AppLive);

const processSync = Effect.fn("processSync")(function* (raw: unknown) {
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

const processAsync = Effect.fn("processAsync")(function* (raw: unknown) {
  const req = yield* Schema.decodeUnknownEffect(RequestSchema)(raw);
  if (req.action === "ping") {
    return { status: 200, body: "pong:" + req.seq };
  }
  const auth = yield* Auth;
  const users = yield* Users;
  yield* auth.requireAdmin(req.role);
  const user = yield* users.findAsync(req.id);
  return { status: 200, body: user.name };
});

export function handleSync(raw: unknown) {
  return Effect.runSync(
    processSync(raw).pipe(
      Effect.catchTags({
        NotFound: (e) => Effect.succeed({ status: 404, body: "not_found:" + e.id }),
        Forbidden: (e) => Effect.succeed({ status: 403, body: "forbidden:" + e.role }),
      }),
      Effect.catch(() => Effect.succeed({ status: 400, body: "bad_request" })),
      Effect.provide(AppLive),
    ),
  );
}

export function handleManaged(raw: unknown) {
  return AppRuntime.runSync(
    processSync(raw).pipe(
      Effect.catchTags({
        NotFound: (e) => Effect.succeed({ status: 404, body: "not_found:" + e.id }),
        Forbidden: (e) => Effect.succeed({ status: 403, body: "forbidden:" + e.role }),
      }),
      Effect.catch(() => Effect.succeed({ status: 400, body: "bad_request" })),
    ),
  );
}

export function handleAsync(raw: unknown) {
  return Effect.runPromise(
    processAsync(raw).pipe(
      Effect.catchTags({
        NotFound: (e) => Effect.succeed({ status: 404, body: "not_found:" + e.id }),
        Forbidden: (e) => Effect.succeed({ status: 403, body: "forbidden:" + e.role }),
      }),
      Effect.catch(() => Effect.succeed({ status: 400, body: "bad_request" })),
      Effect.provide(AppLive),
    ),
  );
}

const BENCH_VALID = { action: "get_user", id: "u1", role: "admin" };
const BENCH_ERR = { action: "get_user", id: "u2", role: "admin" };
const BENCH_BAD = { bad: true };

export default {
  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/health") return new Response("ok");
    if (url.pathname === "/verify") {
      const inputs = [
        BENCH_VALID,
        BENCH_ERR,
        { action: "get_user", id: "u1", role: "guest" },
        { action: "ping", seq: 7 },
        { action: "ping", seq: -1 },
        BENCH_BAD,
      ];
      const syncOut = inputs.map((p) => handleSync(p));
      const managedOut = inputs.map((p) => handleManaged(p));
      const asyncOut = await Promise.all(inputs.map((p) => handleAsync(p)));
      return Response.json({ syncOut, managedOut, asyncOut });
    }
    const op = url.searchParams.get("op") ?? "noop";
    const n = Number(url.searchParams.get("n") ?? "0");
    if (op === "noop") return new Response("0");
    let sink = 0;
    if (op === "valid") {
      for (let i = 0; i < n; i++) sink += handleSync(BENCH_VALID).status;
    } else if (op === "managed_valid") {
      for (let i = 0; i < n; i++) sink += handleManaged(BENCH_VALID).status;
    } else if (op === "typed_err") {
      for (let i = 0; i < n; i++) sink += handleSync(BENCH_ERR).status;
    } else if (op === "schema_reject") {
      for (let i = 0; i < n; i++) sink += handleSync(BENCH_BAD).status;
    } else if (op === "async_valid") {
      for (let i = 0; i < n; i++) sink += (await handleAsync(BENCH_VALID)).status;
    }
    return new Response(String(sink));
  },
};
`;
