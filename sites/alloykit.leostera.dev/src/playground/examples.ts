export interface PlaygroundExample {
  readonly id: string;
  readonly title: string;
  readonly fileName: string;
  readonly blurb: string;
  readonly code: string;
}

export const PLAYGROUND_EXAMPLES: readonly PlaygroundExample[] = [
  {
    id: "flambda",
    title: "Flambda + ReScript + OCaml TRMC (Zero-Stack)",
    fileName: "flambda.ts",
    blurb: "OCaml TRMC [@tail_mod_cons], uncurrying, option-bag unboxing, flow narrowing, IIFE flatten, LICM",
    code: `// 1. OCaml TRMC ([@tail_mod_cons]): non-tail recursion -> zero-stack while(true)
export function filterPos(arr: number[], i: number): number[] {
  if (i >= arr.length) return [];
  const v = arr[i]!;
  return v > 0 ? [v, ...filterPos(arr, i + 1)] : filterPos(arr, i + 1);
}

// 1b. Object-Spread TRMC: O(n^2) -> O(n) zero-stack while(true)
export function makeKeys(v: string, n: number): Record<number, string> {
  if (n <= 0) return {};
  return { [n]: v, ...makeKeys(v, n - 1) };
}

// 2. ReScript uncurried arity specialization + fixpoint inlining -> x * y + 5
const mulAdd = (a: number) => (b: number) => (c: number) => a * b + c;
export function linear(x: number, y: number): number {
  return mulAdd(x)(y)(5);
}

// 3. Flambda worker-wrapper option-bag unboxing (zero object alloc per call)
function formatUrl({
  host,
  port = 443,
  tls = true,
}: {
  host: string;
  port?: number;
  tls?: boolean;
}) {
  return (tls ? "https://" : "http://") + host + ":" + port;
}

export function apiEndpoints(host: string) {
  return [
    formatUrl({ host }),
    formatUrl({ host, port: 8443, tls: true }),
    formatUrl({ host, port: 8080, tls: false }),
  ];
}

// 4. Flow-sensitive Array.isArray narrowing + Return-IIFE statement flattening
export function sumPositive(xs: unknown): number {
  if (Array.isArray(xs)) {
    return xs
      .filter((n: number) => n > 0)
      .map((n: number) => n * 2)
      .reduce((a: number, b: number) => a + b, 0);
  }
  return 0;
}

// 5. LICM TextEncoder hoisting with /*#__PURE__*/
export function encodeBatch(items: string[]): Uint8Array[] {
  const out: Uint8Array[] = [];
  for (let i = 0; i < items.length; i++) {
    out.push(new TextEncoder().encode(items[i]!));
  }
  return out;
}
`,
  },
  {
    id: "ts",
    title: "Your Code (Plain TS + comptime)",
    fileName: "metrics.ts",
    blurb: "Zero frameworks: pipeline fusion, static Map/TextEncoder/JSON folding, and comptime()",
    code: `import { comptime } from "@alloykit/comptime";

const CONFIG = { debug: false, maxLimit: 100, version: "4.2" };
const ALLOWED_ROLES = ["admin", "editor", "member"];

function clamp(x: number, min: number, max: number): number {
  return x < min ? min : x > max ? max : x;
}

// Evaluated once at bundle time -> static literal, @alloykit/comptime pruned
export const STATUS_TABLE = comptime(() =>
  Object.fromEntries([200, 201, 400, 404].map((s) => [s, "HTTP_" + s])),
);

// Single zero-alloc loop with sparse-hole & Array.isArray guards
export function pipelineScore(
  items: Array<{ price: number; qty: number; active: boolean }>,
): number {
  return items
    .filter((it) => it.active)
    .map((it) => clamp(it.price * it.qty, 0, CONFIG.maxLimit))
    .reduce((acc, v) => acc + v, 0);
}

// Point-free filter(Boolean).map(Number) fusion
export function sumTruthy(raw: Array<string | null | undefined>): number {
  return raw.filter(Boolean).map(Number).reduce((a, b) => a + b, 0);
}

// Zero-tuple Object.entries fusion + prototype-safe lookup
export function activeHeaders(headers: Record<string, string>) {
  return Object.fromEntries(
    Object.entries(headers).filter(([k, v]) => k.startsWith("x-") && v.length > 0),
  );
}

// Static Map unroll + TextEncoder byte fold + dead-branch elimination
export function checkRole(role: string) {
  if (CONFIG.debug) console.log("checking", role);
  const weight = new Map([["admin", 10], ["editor", 5], ["member", 1]]).get(role) ?? 0;
  return { allowed: ALLOWED_ROLES.includes(role), weight };
}

export function encodePing() {
  return new TextEncoder().encode("event: ping\\ndata: ok\\n\\n");
}

// Wave 6 fuel-bounded pure evaluator folds recursive functions at build time
function factorial(n: number): number {
  return n <= 1 ? 1 : n * factorial(n - 1);
}
export const FACT_10 = factorial(10);
`,
  },
  {
    id: "hono-effect",
    title: "Hono + Effect + Schema (Cross-Library Fusion)",
    fileName: "worker.ts",
    blurb: "Erases BOTH hono and effect into a single flat Cloudflare Worker fetch handler",
    code: `import { Hono } from "hono";
import { Context, Data, Effect, Exit, Layer, ManagedRuntime, Schema } from "effect";

class LimitExceeded extends Data.TaggedError("LimitExceeded")<{
  readonly amount: number;
  readonly limit: number;
}> {}

const OrderInput = Schema.Struct({
  sku: Schema.String.pipe(Schema.check(Schema.isMinLength(1))),
  amount: Schema.Number.pipe(Schema.check(Schema.isGreaterThan(0))),
  tier: Schema.Union([
    Schema.Struct({ _tag: Schema.Literal("standard") }),
    Schema.Struct({ _tag: Schema.Literal("priority"), rushFee: Schema.Number }),
  ]),
});

class Policy extends Context.Service<
  Policy,
  { readonly maxAmount: number; readonly taxBps: number }
>()("Policy") {}
const PolicyLive = Layer.succeed(Policy, { maxAmount: 1000, taxBps: 800 });
const rt = ManagedRuntime.make(PolicyLive);

const app = new Hono();

app.get("/health", (c) => c.json({ ok: true }));
app.get("/users/:id", (c) => c.json({ id: c.req.param("id"), q: c.req.query("q") ?? null }));

app.post("/orders/:tenant", async (c) => {
  const tenant = c.req.param("tenant");
  const raw = await c.req.json();
  const exit = rt.runSyncExit(
    Effect.gen(function* () {
      const input = yield* Schema.decodeUnknownEffect(OrderInput)(raw);
      const policy = yield* Policy;
      if (input.amount > policy.maxAmount) {
        return yield* Effect.fail(
          new LimitExceeded({ amount: input.amount, limit: policy.maxAmount }),
        );
      }
      const rush = input.tier._tag === "priority" ? input.tier.rushFee : 0;
      const tax = Math.round((input.amount * policy.taxBps) / 10000);
      return { tenant, sku: input.sku, total: input.amount + rush + tax };
    }),
  );
  if (Exit.isSuccess(exit)) return c.json(exit.value, 200);
  return c.json({ error: exit.cause.reasons[0]?._tag ?? "BadRequest" }, 400);
});

export default app;
`,
  },
  {
    id: "effect",
    title: "Effect v4 (Layers + ManagedRuntime + Schema)",
    fileName: "handler.ts",
    blurb: "Diamond Layer memoization, lazy-stack TaggedError, and fiber-free Tier 1 erasure",
    code: `import { Context, Data, Effect, Layer, ManagedRuntime, Schema } from "effect";

class NotFound extends Data.TaggedError("NotFound")<{ readonly id: string }> {}

const Req = Schema.Struct({
  id: Schema.String.pipe(Schema.check(Schema.isMinLength(1))),
});

class Users extends Context.Service<
  Users,
  { readonly find: (id: string) => Effect.Effect<{ name: string }, NotFound> }
>()("Users") {}

const UsersLive = Layer.succeed(Users, {
  find: (id) =>
    id === "u1"
      ? Effect.succeed({ name: "alice" })
      : Effect.fail(new NotFound({ id })),
});

const AppRuntime = ManagedRuntime.make(UsersLive);

export function handleUser(raw: unknown) {
  return AppRuntime.runSync(
    Effect.gen(function* () {
      const { id } = yield* Schema.decodeUnknownEffect(Req)(raw);
      const users = yield* Users;
      const user = yield* users.find(id);
      return { status: 200, body: user.name };
    }).pipe(
      Effect.catchTags({
        NotFound: (e) => Effect.succeed({ status: 404, body: e.id }),
        SchemaError: () => Effect.succeed({ status: 400, body: "invalid" }),
      }),
    ),
  );
}
`,
  },
  {
    id: "zod",
    title: "Zod v4 (Zero-Eval Schema Compilation)",
    fileName: "validate.ts",
    blurb: "Compiles Zod v4 objects, unions, and refinements into straight-line JS — strips zod 100%",
    code: `import { z } from "zod";

const EventSchema = z.discriminatedUnion("type", [
  z.object({
    type: z.literal("signup"),
    email: z.string().email(),
    age: z.number().int().min(18),
  }),
  z.object({
    type: z.literal("purchase"),
    sku: z.string().min(1),
    cents: z.number().int().positive(),
    coupon: z.string().optional(),
  }),
]);

// Static JSON Schema folded at build time -> 0 ms startup for MCP / AI SDK / OpenAPI
export const EVENT_JSON_SCHEMA = z.toJSONSchema(EventSchema);

// Static JSON Schema folded at build time -> 0 ms startup for MCP / AI SDK / OpenAPI
export const EVENT_JSON_SCHEMA = z.toJSONSchema(EventSchema);

// Static JSON Schema folded at build time -> 0 ms startup for MCP / AI SDK / OpenAPI
export const EVENT_JSON_SCHEMA = z.toJSONSchema(EventSchema);

export function parseEvent(raw: unknown) {
  const res = EventSchema.safeParse(raw);
  if (!res.success) return { ok: false as const, issues: res.error.issues };
  return { ok: true as const, event: res.data };
}
`,
  },
  {
    id: "valibot",
    title: "Valibot v1 (Polymorphic Helper Specialization)",
    fileName: "api-body.ts",
    blurb: "Specializes parseBody(raw, schema) across call sites so valibot disappears completely",
    code: `import * as v from "valibot";

const CreateUser = v.object({
  name: v.pipe(v.string(), v.minLength(1)),
  role: v.picklist(["admin", "member"]),
});

const RenameUser = v.object({
  id: v.pipe(v.string(), v.minLength(1)),
  name: v.pipe(v.string(), v.minLength(1)),
});

function parseBody<T extends v.GenericSchema>(raw: unknown, schema: T) {
  const res = v.safeParse(schema, raw);
  if (!res.success) return { ok: false as const };
  return { ok: true as const, data: res.output };
}

export function handleCreate(raw: unknown) {
  return parseBody(raw, CreateUser);
}

export function handleRename(raw: unknown) {
  return parseBody(raw, RenameUser);
}
`,
  },
  {
    id: "drizzle",
    title: "Drizzle ORM (Cloudflare D1 / SQLite)",
    fileName: "repo.ts",
    blurb: "Compiles static Drizzle chains into constant parameterized SQL + monomorphic row hydrators",
    code: `import { and, desc, eq, gt } from "drizzle-orm";
import { drizzle } from "drizzle-orm/d1";
import { integer, sqliteTable, text } from "drizzle-orm/sqlite-core";

const orders = sqliteTable("orders", {
  id: integer("id").primaryKey(),
  tenant: text("tenant").notNull(),
  amount: integer("amount").notNull(),
  status: text("status").notNull(),
});

export function createRepo(d1: D1Database) {
  const db = drizzle(d1);

  return {
    async getById(id: number) {
      return await db.select().from(orders).where(eq(orders.id, id)).get();
    },
    async topTenantOrders(tenant: string, minAmount: number) {
      return await db
        .select({ id: orders.id, amount: orders.amount })
        .from(orders)
        .where(and(eq(orders.tenant, tenant), gt(orders.amount, minAmount)))
        .orderBy(desc(orders.amount))
        .limit(20)
        .all();
    },
    async createOrder(tenant: string, amount: number) {
      return await db
        .insert(orders)
        .values({ tenant, amount, status: "open" })
        .returning()
        .all();
    },
  };
}
`,
  },
  {
    id: "xstate",
    title: "XState v5 (Flat Integer-Tagged FSM)",
    fileName: "checkout.ts",
    blurb: "Lowers guarded statecharts, assign actions, and always microsteps into a flat switch FSM",
    code: `import { assign, createActor, setup } from "xstate";

const checkoutMachine = setup({
  types: {
    context: {} as { retries: number; total: number },
    events: {} as
      | { type: "SUBMIT"; total: number }
      | { type: "FAIL" }
      | { type: "SUCCEED" },
  },
  guards: {
    canRetry: ({ context }) => context.retries < 3,
    isPositive: ({ event }) => event.type === "SUBMIT" && event.total > 0,
  },
  actions: {
    recordTotal: assign({ total: ({ event }) => (event.type === "SUBMIT" ? event.total : 0) }),
    bumpRetries: assign({ retries: ({ context }) => context.retries + 1 }),
  },
}).createMachine({
  id: "checkout",
  initial: "idle",
  context: { retries: 0, total: 0 },
  states: {
    idle: {
      on: {
        SUBMIT: { target: "charging", guard: "isPositive", actions: "recordTotal" },
      },
    },
    charging: {
      on: {
        SUCCEED: "paid",
        FAIL: [
          { target: "charging", guard: "canRetry", actions: "bumpRetries" },
          { target: "failed" },
        ],
      },
    },
    paid: { type: "final" },
    failed: { type: "final" },
  },
});

export function runCheckout() {
  const actor = createActor(checkoutMachine).start();
  actor.send({ type: "SUBMIT", total: 4200 });
  actor.send({ type: "SUCCEED" });
  return actor.getSnapshot();
}
`,
  },
  {
    id: "trpc",
    title: "tRPC v11 (O(1) Switch Worker Handler)",
    fileName: "trpc-worker.ts",
    blurb: "Flattens nested routers, middleware chains, and fetchRequestHandler — strips @trpc/server",
    code: `import { initTRPC, TRPCError } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";

const t = initTRPC.context<{ userId: string | null }>().create();

const authedProcedure = t.procedure.use(({ ctx, next }) => {
  if (!ctx.userId) {
    throw new TRPCError({ code: "UNAUTHORIZED", message: "Missing user" });
  }
  return next({ ctx: { userId: ctx.userId } });
});

const appRouter = t.router({
  health: t.procedure.query(() => ({ ok: true })),
  users: t.router({
    me: authedProcedure.query(({ ctx }) => ({ id: ctx.userId })),
    rename: authedProcedure.mutation(({ ctx, input }) => ({
      id: ctx.userId,
      name: String(input),
    })),
  }),
});

export type AppRouter = typeof appRouter;

export default {
  fetch(req: Request) {
    return fetchRequestHandler({
      endpoint: "/trpc",
      req,
      router: appRouter,
      createContext: () => ({ userId: req.headers.get("x-user-id") }),
    });
  },
};
`,
  },
];
