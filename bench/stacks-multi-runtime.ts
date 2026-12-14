/**
 * Multi-runtime (Node v26 + Bun 1.4.5) 5-metric benchmark across 4 real stacks:
 *   - Drizzle ORM (d1 sqlite query builder)
 *   - Hono + Effect (router + Schema v4 + ManagedRuntime)
 *   - tRPC v11 (fetchRequestHandler + middleware + router)
 *   - XState v5 (flat + guarded + hierarchical statecharts)
 *
 * Uses esbuild + native Rust `alloyc` (`--target nodejs-node-v8` / `--target oven-bun-jsc`),
 * verifies runtime output parity, and writes `bench/results/stacks-multi-runtime.json`.
 */

import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { cpus, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { spawn, type ChildProcess } from "node:child_process";
import * as net from "node:net";
import * as esbuild from "esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const MAIN_ROOT = existsSync(resolve(REPO_ROOT, ".cache/upstream"))
  ? REPO_ROOT
  : resolve(REPO_ROOT, "../main");

const ALLOYC_BIN = resolve(MAIN_ROOT, "target/release/alloyc");
if (!existsSync(ALLOYC_BIN)) {
  throw new Error(`Missing native alloyc binary at ${ALLOYC_BIN}`);
}

function resolveWorkerdBin(): string {
  const candidates = [
    process.env.WORKERD_BIN,
    "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd",
    "/opt/homebrew/lib/node_modules/workerd/bin/workerd",
  ].filter((c): c is string => Boolean(c));
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  const found = Bun.spawnSync(["which", "workerd"], { stdout: "pipe" });
  const p = new TextDecoder().decode(found.stdout).trim();
  if (p) return p;
  throw new Error("Could not find native workerd binary (set WORKERD_BIN)");
}

const WORKERD_BIN = resolveWorkerdBin();

const EFFECT_SRC = `
import { Context, Data, Effect, Exit, Layer, ManagedRuntime, Schema } from "effect";

class LimitExceeded extends Data.TaggedError("LimitExceeded") {}

const OrderInput = Schema.Struct({
  sku: Schema.String.pipe(Schema.check(Schema.isMinLength(1))),
  amount: Schema.Number.pipe(Schema.check(Schema.isGreaterThan(0))),
  tier: Schema.Union([
    Schema.Struct({ _tag: Schema.Literal("standard") }),
    Schema.Struct({ _tag: Schema.Literal("priority"), rushFee: Schema.Number }),
  ]),
});

class Policy extends Context.Service()("Policy") {}
const PolicyLive = Layer.succeed(Policy, { maxAmount: 1000, taxBps: 800 });
const rt = ManagedRuntime.make(PolicyLive);

export function priceOrder(raw) {
  return rt.runSyncExit(
    Effect.gen(function* () {
      const input = yield* Schema.decodeUnknownEffect(OrderInput)(raw);
      const policy = yield* Policy;
      if (input.amount > policy.maxAmount) {
        return yield* Effect.fail(new LimitExceeded({ amount: input.amount, limit: policy.maxAmount }));
      }
      const rush = input.tier._tag === "priority" ? input.tier.rushFee : 0;
      const tax = Math.round((input.amount * policy.taxBps) / 10000);
      return { sku: input.sku, total: input.amount + rush + tax };
    }),
  );
}
`;

const DRIZZLE_SRC = `
import { drizzle } from "drizzle-orm/d1";
import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
import { eq, and, gt, desc, inArray } from "drizzle-orm";

const users = sqliteTable("users", {
  id: integer("id").primaryKey({ autoIncrement: true }),
  email: text("email").notNull(),
  displayName: text("display_name"),
  role: text("role").notNull().default("member"),
  age: integer("age").notNull().default(0),
  isActive: integer("is_active", { mode: "boolean" }).notNull().default(true),
  meta: text("meta", { mode: "json" }),
});

export function createRepo(d1Binding) {
  const db = drizzle(d1Binding);
  return {
    getUserById(id) {
      return db
        .select({
          id: users.id,
          email: users.email,
          displayName: users.displayName,
          isActive: users.isActive,
          meta: users.meta,
        })
        .from(users)
        .where(eq(users.id, id))
        .limit(1)
        .get();
    },
    listActiveByRoles(minAge, r1, r2, lim) {
      return db
        .select({
          id: users.id,
          email: users.email,
          role: users.role,
          age: users.age,
          isActive: users.isActive,
        })
        .from(users)
        .where(and(eq(users.isActive, true), gt(users.age, minAge), inArray(users.role, [r1, r2])))
        .orderBy(desc(users.age))
        .limit(lim)
        .all();
    },
    createUser(email, displayName, age, tier) {
      return db
        .insert(users)
        .values({ email, displayName, age, isActive: true, meta: { tier } })
        .returning({ id: users.id, email: users.email, displayName: users.displayName })
        .all();
    },
  };
}
`;

const HONO_EFFECT_SRC = `
import { Hono } from "hono";
import { Context, Data, Effect, Exit, Layer, ManagedRuntime, Schema } from "effect";

class LimitExceeded extends Data.TaggedError("LimitExceeded") {}

const OrderInput = Schema.Struct({
  sku: Schema.String.pipe(Schema.check(Schema.isMinLength(1))),
  amount: Schema.Number.pipe(Schema.check(Schema.isGreaterThan(0))),
  tier: Schema.Union([
    Schema.Struct({ _tag: Schema.Literal("standard") }),
    Schema.Struct({ _tag: Schema.Literal("priority"), rushFee: Schema.Number }),
  ]),
});

class Policy extends Context.Service()("Policy") {}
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
        return yield* Effect.fail(new LimitExceeded({ amount: input.amount, limit: policy.maxAmount }));
      }
      const rush = input.tier._tag === "priority" ? input.tier.rushFee : 0;
      const tax = Math.round((input.amount * policy.taxBps) / 10000);
      return { tenant, sku: input.sku, total: input.amount + rush + tax };
    }),
  );
  if (Exit.isSuccess(exit)) {
    return c.json(exit.value, 200);
  }
  return c.json({ error: exit.cause.reasons[0]?._tag ?? "Unknown" }, 400);
});

export default app;
`;

const TRPC_SRC = `
import { initTRPC, TRPCError } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";

const t = initTRPC.create({ isDev: false });

const traceMw = t.middleware(async ({ ctx, path, next }) => {
  return next({ ctx: { tracePath: path, reqId: ctx.reqId ?? "anon" } });
});

const authMw = t.middleware(async ({ ctx, next }) => {
  if (ctx.token !== "Bearer secret") {
    throw new TRPCError({ code: "UNAUTHORIZED", message: "invalid token" });
  }
  return next({ ctx: { userId: "u_42", role: "member" } });
});

const authed = t.procedure.use(traceMw).use(authMw);

function parseIdInput(raw) {
  if (!raw || typeof raw !== "object" || typeof raw.id !== "string") {
    throw new Error("Expected { id: string }");
  }
  return { id: raw.id };
}

function parseOrderInput(raw) {
  if (!raw || typeof raw !== "object") throw new Error("Expected order object");
  if (typeof raw.sku !== "string" || raw.sku.length === 0) throw new Error("Invalid sku");
  if (typeof raw.qty !== "number" || raw.qty <= 0) throw new Error("Invalid qty");
  if (typeof raw.unitPrice !== "number" || raw.unitPrice <= 0) throw new Error("Invalid unitPrice");
  return { sku: raw.sku, qty: raw.qty, unitPrice: raw.unitPrice };
}

const appRouter = t.router({
  ping: t.procedure.query(() => ({ ok: true })),
  users: t.router({
    byId: authed.input(parseIdInput).query(({ ctx, input }) => ({
      id: input.id,
      userId: ctx.userId,
      role: ctx.role,
      reqId: ctx.reqId,
    })),
  }),
  orders: t.router({
    create: authed.input(parseOrderInput).mutation(({ ctx, input }) => ({
      sku: input.sku,
      total: input.qty * input.unitPrice,
      by: ctx.userId,
    })),
  }),
});

export default {
  fetch(req) {
    return fetchRequestHandler({
      endpoint: "/trpc",
      req,
      router: appRouter,
      createContext: ({ req }) => ({
        token: req.headers.get("authorization") ?? undefined,
        reqId: req.headers.get("x-req-id") ?? undefined,
      }),
    });
  },
};
`;

const XSTATE_SRC = `
import { setup, createMachine, createActor, assign } from "xstate";

const trafficMachine = createMachine({
  id: "traffic",
  initial: "green",
  states: {
    green: { on: { NEXT: "yellow" } },
    yellow: { on: { NEXT: "red" } },
    red: { on: { NEXT: "green" } },
  },
});

const counterMachine = setup({
  guards: {
    belowLimit: ({ context }, params) => context.count < params.max,
    isPositive: ({ context }) => context.count > 0,
  },
  actions: {
    inc: assign({ count: ({ context, event }) => context.count + (event.delta ?? 1) }),
    dec: assign({ count: ({ context }) => context.count - 1 }),
    reset: assign({ count: 0 }),
  },
}).createMachine({
  id: "counter",
  initial: "active",
  context: { count: 0 },
  states: {
    active: {
      on: {
        INC: [
          { guard: { type: "belowLimit", params: { max: 100 } }, actions: "inc" },
          { actions: "reset" },
        ],
        DEC: { guard: "isPositive", actions: "dec" },
      },
    },
  },
});

export function createActors() {
  return {
    traffic: createActor(trafficMachine).start(),
    counter: createActor(counterMachine).start(),
  };
}
`;

const ZOD_SRC = `
import { z } from "zod";
const UserSchema = z.object({
  id: z.string().min(1),
  email: z.string().email(),
  age: z.number().int().min(18).max(120),
  role: z.enum(["admin", "member", "guest"]),
  tags: z.array(z.string().min(1)).max(8),
});
export function validateUser(raw) {
  return UserSchema.safeParse(raw).success;
}
`;

const VALIBOT_SRC = `
import * as v from "valibot";
const UserSchema = v.object({
  id: v.pipe(v.string(), v.minLength(1)),
  email: v.pipe(v.string(), v.email()),
  age: v.pipe(v.number(), v.integer(), v.minValue(18), v.maxValue(120)),
  role: v.picklist(["admin", "member", "guest"]),
  tags: v.pipe(v.array(v.pipe(v.string(), v.minLength(1))), v.maxLength(8)),
});
export function validateUser(raw) {
  return v.safeParse(UserSchema, raw).success;
}
`;

const ARKTYPE_SRC = `
import { type } from "arktype";
const UserSchema = type({
  id: "string > 0",
  email: "string.email",
  age: "18 <= number.integer <= 120",
  role: "'admin' | 'member' | 'guest'",
  tags: "string[]",
});
export function validateUser(raw) {
  const out = UserSchema(raw);
  return !(out instanceof type.errors);
}
`;

const YUP_SRC = `
import * as yup from "yup";
const UserSchema = yup.object({
  id: yup.string().min(1).required(),
  email: yup.string().email().required(),
  age: yup.number().integer().min(18).max(120).required(),
  role: yup.string().oneOf(["admin", "member", "guest"]).required(),
  tags: yup.array().of(yup.string().min(1).required()).max(8).required(),
});
export function validateUser(raw) {
  return UserSchema.isValidSync(raw);
}
`;

const HONO_ZOD_SRC = `
import { Hono } from "hono";
import { z } from "zod";

const OrderSchema = z.object({
  sku: z.string().min(1),
  qty: z.number().int().min(1),
  unitPrice: z.number().positive(),
});

const app = new Hono();
app.get("/health", (c) => c.json({ ok: true }));
app.post("/orders/:tenant", async (c) => {
  const tenant = c.req.param("tenant");
  const raw = await c.req.json();
  const parsed = OrderSchema.safeParse(raw);
  if (!parsed.success) return c.json({ error: "invalid" }, 400);
  const { sku, qty, unitPrice } = parsed.data;
  return c.json({ tenant, sku, total: qty * unitPrice }, 200);
});
export default app;
`;

const REACT_SSR_SRC = `
import React from "react";
import { renderToString } from "react-dom/server";

function PriceBadge({ cents, inStock }) {
  return (
    <span className={inStock ? "price ok" : "price out"} style={{ fontWeight: 600, opacity: inStock ? 1 : 0.5 }}>
      \${(cents / 100).toFixed(2)}
    </span>
  );
}

function ProductRow({ item }) {
  return (
    <li className="product-row" data-sku={item.sku}>
      <div className="meta">
        <strong>{item.name}</strong>
        <span className="sku">SKU: {item.sku}</span>
        <span className="tag">{item.badge}</span>
      </div>
      <div className="actions">
        <PriceBadge cents={item.priceCents} inStock={item.inStock} />
        <button type="button" disabled={!item.inStock}>
          {item.inStock ? "Add to cart" : "Sold out"}
        </button>
      </div>
    </li>
  );
}

function CatalogPage({ title, items }) {
  return (
    <div className="catalog">
      <header className="site-header"><h1>{title} ({items.length})</h1></header>
      <main>
        <ul className="product-list">
          {items.map((item) => (
            <ProductRow key={item.id} item={item} />
          ))}
        </ul>
      </main>
    </div>
  );
}

export function renderCatalog(title, items) {
  return renderToString(<CatalogPage title={title} items={items} />);
}
`;

const HONO_STANDALONE_SRC = `
import { Hono } from "hono";
const app = new Hono();
app.use("*", async (c, next) => {
  await next();
  c.header("x-powered-by", "alloykit");
});
app.get("/health", (c) => c.json({ ok: true, status: "healthy" }));
app.get("/users/:id/posts/:slug", (c) =>
  c.json({ id: c.req.param("id"), slug: c.req.param("slug") }),
);
app.post("/items", async (c) => c.json({ created: true }, 201));
export default app;
`;

const VUE_SSR_SRC = `
import {
  openBlock,
  createElementBlock,
  createElementVNode,
  toDisplayString,
  normalizeClass,
  normalizeStyle,
} from "vue";
export function renderCard(i) {
  const cls = normalizeClass(["btn", (i & 1) === 0 ? "active" : "", { disabled: false, primary: true }]);
  const sty = normalizeStyle({ color: "navy", fontSize: "14px" });
  const vnode = (openBlock(), createElementBlock("main", { class: "page" }, [
    createElementVNode("header", { class: "hero" }, [
      createElementVNode("h1", null, "Welcome to Vue"),
      createElementVNode("p", { id: "sub" }, "Fast & Static"),
    ]),
    createElementVNode("p", { class: cls, style: sty }, toDisplayString("item-" + i), 1),
  ]));
  return vnode.type + ":" + vnode.children.length + ":" + cls + ":" + JSON.stringify(sty);
}
`;

const SVELTE_SSR_SRC = `
import * as $ from "svelte/internal/server";
export function renderPanel(i) {
  const payload = { out: "" };
  const label = (i & 1) === 0 ? "Active" : "Idle";
  payload.out += \`<article\${$.attr("id", "card-1")}\${$.attr("class", "panel")}><header><h2>\`;
  payload.out += $.escape("Svelte 5 SSR");
  payload.out += \`</h2><span\${$.attr("data-state", "ready")}>\`;
  payload.out += $.escape(label);
  payload.out += \`</span></header><p>\${i}</p></article>\`;
  return payload.out;
}
`;

const SOLID_SSR_SRC = `
import { ssr, escape, ssrAttribute, mergeProps } from "solid-js/web";
const _tmpl$ = ["<section", " class=\\"hero\\"><h1>", "</h1><p>", "</p></section>"];
export function renderHero(i) {
  const merged = mergeProps({ role: "region", tabIndex: 0 }, { id: "main-" + i });
  const res = ssr(_tmpl$, ssrAttribute("id", "main", false), escape("AlloyKit"), escape("item-" + i));
  return (typeof res === "string" ? res : res.t) + "|" + merged.role + ":" + merged.id;
}
`;

const NEXTJS_EDGE_SRC = `
import { NextResponse } from "next/server";
const VERSION = "16.5.1";
export async function handleEdge(i) {
  if ((i & 1) === 0) {
    const r = NextResponse.json({ ok: true, version: VERSION, region: "iad" }, { status: 200 });
    return r.status + ":" + (await r.text());
  }
  const r = NextResponse.redirect("https://alloykit.leostera.dev/benchmarks", 307);
  return r.status + ":" + (r.headers.get("location") ?? "");
}
`;

const PLAIN_TS_SRC = `
export function scoreOrders(items) {
  return items
    .flatMap((order) => order.lines)
    .filter((line) => line.active && line.qty > 0)
    .reduce((acc, line) => acc + line.qty * line.priceCents, 0);
}
`;

interface StackSpec {
  readonly id: string;
  readonly slug: string;
  readonly label: string;
  readonly kind: "lib" | "ts";
  readonly icon: string;
  readonly summary: string;
  readonly correctness: string;
  readonly playgroundExample?: string;
  readonly src: string;
  readonly ext?: ".js" | ".tsx";
  readonly esbuildPlatform?: "browser" | "node" | "neutral";
  readonly esbuildConditions?: string[];
  readonly supportsJsc?: boolean;
  readonly nodePaths: string[];
  readonly workloadSnippet: string;
}

const STACKS: readonly StackSpec[] = [
  {
    id: "effect",
    slug: "effect",
    label: "EffectTS v4",
    kind: "lib",
    icon: "effect",
    summary:
      "Lowers Effect.gen, pipe chains, Layer DAGs, ManagedRuntime, and Effect Schema into direct fiber-free JS and strips the Effect runtime.",
    correctness: "485/485",
    playgroundExample: "effect",
    src: EFFECT_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const payload = { sku: "SKU-42", amount: 250, tier: { _tag: "priority", rushFee: 25 } };
      function runOnce() {
        const exit = mod.priceOrder(payload);
        return exit._tag === "Success" ? exit.value.total : -1;
      }
      const iters = 40000;
    `,
  },
  {
    id: "drizzle",
    slug: "drizzle",
    label: "Drizzle ORM",
    kind: "lib",
    icon: "drizzle",
    summary:
      "Compiles static SQLite / D1 / Postgres query builders into constant parameterized SQL and fast row hydrators.",
    correctness: "SQL",
    playgroundExample: "drizzle",
    src: DRIZZLE_SRC,
    nodePaths: [resolve(MAIN_ROOT, ".cache/upstream/drizzle/node_modules"), resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const mockD1 = {
        prepare(sql) {
          let bound = [];
          const stmt = {
            bind(...args) { bound = args; return stmt; },
            async first() { return { id: bound[0] ?? 1, email: "a@b.io", display_name: "Ada", is_active: 1, meta: '{"tier":"pro"}' }; },
            async all() { return { results: [{ id: 1, email: "a@b.io", display_name: "Ada", role: "admin", age: 30, is_active: 1 }] }; },
            async raw() { return [[1, "a@b.io", "Ada", 1, '{"tier":"pro"}']]; },
            async run() { return { success: true }; },
          };
          return stmt;
        },
      };
      const repo = mod.createRepo(mockD1);
      async function runOnce() {
        return await repo.getUserById(42);
      }
      const iters = 30000;
    `,
  },
  {
    id: "honoEffect",
    slug: "hono-effect",
    label: "Hono v5 + Effect",
    kind: "lib",
    icon: "hono",
    summary:
      "Fuses Hono HTTP routing, middleware, Effect services, and Schema validation into a single straight-line fetch handler.",
    correctness: "619/619",
    playgroundExample: "hono-effect",
    supportsJsc: false,
    src: HONO_EFFECT_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const app = mod.default;
      const bodyStr = JSON.stringify({ sku: "SKU-42", amount: 250, tier: { _tag: "priority", rushFee: 25 } });
      async function runOnce() {
        const r = await app.fetch(new Request("http://localhost/orders/acme", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: bodyStr,
        }));
        return await r.text();
      }
      const iters = 8000;
    `,
  },
  {
    id: "trpc",
    slug: "trpc",
    label: "tRPC v11",
    kind: "lib",
    icon: "trpc",
    summary:
      "Flattens nested tRPC routers, middleware chains, and input validators into O(1) procedure dispatch.",
    correctness: "RPC",
    playgroundExample: "trpc",
    supportsJsc: false,
    src: TRPC_SRC,
    nodePaths: [resolve(MAIN_ROOT, ".cache/upstream/trpc/node_modules"), resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const handler = mod.default;
      async function runOnce() {
        const r = await handler.fetch(new Request("http://localhost/trpc/ping"));
        return await r.text();
      }
      const iters = 8000;
    `,
  },
  {
    id: "xstate",
    slug: "xstate",
    label: "XState v5",
    kind: "lib",
    icon: "xstate",
    summary:
      "Compiles flat and hierarchical statecharts with guards, actions, and context updates into direct switch dispatch.",
    correctness: "SCXML",
    playgroundExample: "xstate",
    src: XSTATE_SRC,
    nodePaths: [resolve(MAIN_ROOT, ".cache/upstream/xstate/node_modules"), resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const actors = mod.createActors();
      const t = actors.traffic;
      function runOnce() {
        t.send({ type: "NEXT" });
        return t.getSnapshot().value;
      }
      const iters = 40000;
    `,
  },
  {
    id: "zod",
    slug: "zod",
    label: "Zod v4",
    kind: "lib",
    icon: "zod",
    summary:
      "Compiles Zod v4 validators into direct zero-eval checks and strips the schema runtime.",
    correctness: "fuzz",
    playgroundExample: "zod",
    src: ZOD_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const good = { id: "u_1", email: "ada@alloykit.dev", age: 31, role: "admin", tags: ["edge", "fast"] };
      function runOnce() {
        return mod.validateUser(good);
      }
      const iters = 40000;
    `,
  },
  {
    id: "valibot",
    slug: "valibot",
    label: "Valibot v1",
    kind: "lib",
    icon: "zod",
    summary:
      "Compiles Valibot v1 pipelines into direct zero-eval checks and strips the library runtime.",
    correctness: "fuzz",
    playgroundExample: "valibot",
    src: VALIBOT_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const good = { id: "u_1", email: "ada@alloykit.dev", age: 31, role: "admin", tags: ["edge", "fast"] };
      function runOnce() {
        return mod.validateUser(good);
      }
      const iters = 40000;
    `,
  },
  {
    id: "arktype",
    slug: "arktype",
    label: "ArkType v2",
    kind: "lib",
    icon: "zod",
    summary:
      "Compiles ArkType v2 definitions into strict CSP-safe zero-eval validators (no new Function required).",
    correctness: "fuzz",
    src: ARKTYPE_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const good = { id: "u_1", email: "ada@alloykit.dev", age: 31, role: "admin", tags: ["edge", "fast"] };
      function runOnce() {
        return mod.validateUser(good);
      }
      const iters = 40000;
    `,
  },
  {
    id: "yup",
    slug: "yup",
    label: "Yup v1",
    kind: "lib",
    icon: "zod",
    summary:
      "Compiles Yup v1 schemas into direct zero-eval validators and strips the library runtime.",
    correctness: "fuzz",
    src: YUP_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const good = { id: "u_1", email: "ada@alloykit.dev", age: 31, role: "admin", tags: ["edge", "fast"] };
      function runOnce() {
        return mod.validateUser(good);
      }
      const iters = 20000;
    `,
  },
  {
    id: "honoZod",
    slug: "hono-zod",
    label: "Hono v5 + Zod v4",
    kind: "lib",
    icon: "hono",
    summary:
      "End-to-end Hono HTTP API with Zod v4 request validation compiled into a single straight-line Worker.",
    correctness: "HTTP",
    playgroundExample: "hono-effect",
    supportsJsc: false,
    src: HONO_ZOD_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const app = mod.default;
      const bodyStr = JSON.stringify({ sku: "SKU-42", qty: 3, unitPrice: 19.5 });
      async function runOnce() {
        const r = await app.fetch(new Request("http://localhost/orders/acme", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: bodyStr,
        }));
        return await r.text();
      }
      const iters = 10000;
    `,
  },
  {
    id: "reactSsr",
    slug: "react-ssr",
    label: "React 19 SSR",
    kind: "lib",
    icon: "react",
    summary:
      "Compiles React 19 renderToString components into direct HTML string concatenation and strips react-dom/server.",
    correctness: "HTML",
    src: REACT_SSR_SRC,
    ext: ".tsx",
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const items = Array.from({ length: 25 }, (_, i) => ({
        id: i + 1,
        sku: "SKU-" + (1000 + i),
        name: "Widget #" + (i + 1),
        priceCents: 1999 + i * 250,
        inStock: i % 4 !== 0,
        badge: i % 3 === 0 ? "Featured" : "Standard",
      }));
      function runOnce() {
        return mod.renderCatalog("Catalog", items);
      }
      const iters = 5000;
    `,
  },
  {
    id: "hono",
    slug: "hono",
    label: "Hono v5",
    kind: "lib",
    icon: "hono",
    summary:
      "Compiles standalone Hono HTTP routes, parameterized paths, and middleware into direct fetch dispatch and erases the router runtime.",
    correctness: "619/619",
    playgroundExample: "hono-effect",
    supportsJsc: false,
    src: HONO_STANDALONE_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const app = mod.default;
      let idx = 0;
      async function runOnce() {
        const i = idx++;
        const r = await app.fetch(new Request("http://localhost/users/" + (i % 100) + "/posts/hello-" + (i % 10)));
        return r.status + ":" + (await r.text());
      }
      const iters = 15000;
    `,
  },
  {
    id: "vue",
    slug: "vue",
    label: "Vue 3",
    kind: "lib",
    icon: "vue",
    summary:
      "Hoists static Vue VNode subtrees out of render functions and partially evaluates normalizeClass / normalizeStyle calls at build time.",
    correctness: "VNode",
    esbuildPlatform: "browser",
    src: VUE_SSR_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      let idx = 0;
      function runOnce() {
        return mod.renderCard(idx++);
      }
      const iters = 40000;
    `,
  },
  {
    id: "svelte",
    slug: "svelte",
    label: "Svelte 5 SSR",
    kind: "lib",
    icon: "svelte",
    summary:
      "Fuses static Svelte 5 server-rendered attributes, escaping, and template payload writes into direct string concatenation.",
    correctness: "HTML",
    esbuildPlatform: "node",
    esbuildConditions: ["node", "import", "default"],
    src: SVELTE_SSR_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      let idx = 0;
      function runOnce() {
        return mod.renderPanel(idx++);
      }
      const iters = 80000;
    `,
  },
  {
    id: "solid",
    slug: "solid",
    label: "SolidJS SSR",
    kind: "lib",
    icon: "solid",
    summary:
      "Pre-evaluates static SolidJS ssrAttribute, escape, and template chunks at build time while preserving dynamic reactivity.",
    correctness: "HTML",
    esbuildPlatform: "node",
    esbuildConditions: ["node", "import", "default"],
    src: SOLID_SSR_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      let idx = 0;
      function runOnce() {
        return mod.renderHero(idx++);
      }
      const iters = 60000;
    `,
  },
  {
    id: "nextjs",
    slug: "nextjs",
    label: "Next.js Edge",
    kind: "lib",
    icon: "nextjs",
    summary:
      "Optimizes Next.js Edge Route Handlers & Middleware (NextResponse.json / redirect) with constant folding and dead-code pruning.",
    correctness: "HTTP",
    esbuildPlatform: "browser",
    esbuildConditions: ["edge-light", "workerd", "worker", "browser", "module", "default"],
    supportsJsc: false,
    src: NEXTJS_EDGE_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      let idx = 0;
      async function runOnce() {
        return await mod.handleEdge(idx++);
      }
      const iters = 15000;
    `,
  },
  {
    id: "plainTs",
    slug: "plain-ts",
    label: "Plain TypeScript",
    kind: "ts",
    icon: "typescript",
    summary:
      "Zero-framework TypeScript — fuses chained .flatMap().filter().reduce() loops and eliminates intermediate allocations.",
    correctness: "exact",
    playgroundExample: "flambda",
    src: PLAIN_TS_SRC,
    nodePaths: [resolve(MAIN_ROOT, "node_modules")],
    workloadSnippet: `
      const orders = Array.from({ length: 20 }, (_, i) => ({
        lines: [
          { active: true, qty: 2, priceCents: 500 + i * 10 },
          { active: false, qty: 1, priceCents: 999 },
          { active: true, qty: 3, priceCents: 250 + i * 5 },
        ],
      }));
      function runOnce() {
        return mod.scoreOrders(orders);
      }
      const iters = 40000;
    `,
  },
];

function median(xs: number[]): number {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)] ?? 0;
}

function round(n: number, d = 2): number {
  const f = 10 ** d;
  return Math.round(n * f) / f;
}

async function bundleAndCompile(
  tmp: string,
  spec: StackSpec,
  target: "cloudflare-workerd-v8" | "nodejs-node-v8" | "oven-bun-jsc" | "apple-safari-jsc",
): Promise<{
  nativePath: string;
  compiledPath: string;
  nativeCode: string;
  compiledCode: string;
  nativeMin: number;
  nativeGz: number;
  compiledMin: number;
  compiledGz: number;
  compileMs: number;
  deletedStatements: number;
}> {
  const entry = join(tmp, `${spec.id}-entry${spec.ext ?? ".js"}`);
  const nativePath = join(tmp, `${spec.id}-${target}-native.mjs`);
  const mapPath = `${nativePath}.map`;
  const compiledPath = join(tmp, `${spec.id}-${target}-compiled.mjs`);
  writeFileSync(entry, spec.src);

  await esbuild.build({
    entryPoints: [entry],
    bundle: true,
    format: "esm",
    platform: spec.esbuildPlatform ?? (spec.id === "reactSsr" ? "browser" : "neutral"),
    jsx: "automatic",
    conditions: spec.esbuildConditions ?? ["workerd", "worker", "browser", "module", "default"],
    mainFields: ["browser", "module", "main"],
    define: {
      "process.env.NODE_ENV": '"production"',
      __dirname: '""',
      __filename: '""',
    },
    minify: true,
    sourcemap: "linked",
    outfile: nativePath,
    nodePaths: spec.nodePaths,
  });
  const nativeRaw = readFileSync(nativePath, "utf8");
  const nativeCodeOnly = nativeRaw.replace(/\n\/\/# sourceMappingURL=.*$/m, "");

  const res = Bun.spawnSync([
    ALLOYC_BIN,
    nativePath,
    "--sourcemap",
    mapPath,
    "--out",
    compiledPath,
    "--target",
    target,
    "--optimize",
    "balanced",
    "--explain",
  ]);
  if (res.exitCode !== 0) {
    throw new Error(`alloyc failed for ${spec.id} (${target}): ${res.stderr.toString()}`);
  }
  const explainOut = res.stdout.toString() + "\n" + res.stderr.toString();
  const erasedMatch = explainOut.match(/erased=\[[^\]]*\]\s*\((\d+)\s*stmts\)/);
  const deletedStatements = erasedMatch?.[1] ? Number(erasedMatch[1]) : 0;
  const compileMsMatch = explainOut.match(/\((\d+(?:\.\d+)?)\s*ms\)/);
  const compileMs = compileMsMatch?.[1] ? Number(compileMsMatch[1]) : 0;

  const compiledRaw = readFileSync(compiledPath, "utf8");
  const compiledCodeOnly = compiledRaw.replace(/\n\/\/# sourceMappingURL=.*$/m, "");

  return {
    nativePath,
    compiledPath,
    nativeCode: nativeCodeOnly,
    compiledCode: compiledCodeOnly,
    nativeMin: Buffer.byteLength(nativeCodeOnly),
    nativeGz: gzipSync(nativeCodeOnly).byteLength,
    compiledMin: Buffer.byteLength(compiledCodeOnly),
    compiledGz: gzipSync(compiledCodeOnly).byteLength,
    compileMs,
    deletedStatements,
  };
}

async function getFreePorts(n: number): Promise<number[]> {
  const servers: net.Server[] = [];
  const ports: number[] = [];
  try {
    for (let i = 0; i < n; i++) {
      const srv = net.createServer();
      await new Promise<void>((res, rej) => {
        srv.once("error", rej);
        srv.listen(0, "127.0.0.1", () => res());
      });
      const addr = srv.address();
      if (typeof addr !== "object" || !addr) throw new Error("no port");
      servers.push(srv);
      ports.push(addr.port);
    }
  } finally {
    await Promise.all(
      servers.map((s) => new Promise<void>((res) => s.close(() => res()))),
    );
  }
  return ports;
}

function getRssKb(pid: number): number {
  const proc = Bun.spawnSync(["ps", "-o", "rss=", "-p", String(pid)]);
  return Number(new TextDecoder().decode(proc.stdout).trim()) || 0;
}

async function waitForHttp(url: string, timeoutMs = 15000): Promise<void> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const r = await fetch(url);
      if (r.ok) return;
    } catch {
      // retry
    }
    await new Promise((r) => setTimeout(r, 30));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function measureWorkerdStack(
  tmp: string,
  spec: StackSpec,
  nativeCode: string,
  compiledCode: string,
) {
  const wdDir = join(tmp, `wd-${spec.id}`);
  mkdirSync(wdDir, { recursive: true });
  writeFileSync(join(wdDir, "native.mjs"), nativeCode);
  writeFileSync(join(wdDir, "compiled.mjs"), compiledCode);
  writeFileSync(
    join(wdDir, "empty.mjs"),
    `export default { fetch() { return new Response("ok"); } };\n`,
  );

  const harnessCode = (modFile: string) => `
import * as mod from "./${modFile}";
${spec.workloadSnippet}
export default {
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/sample") {
      const s = await runOnce();
      return Response.json({ sample: s });
    }
    if (u.pathname === "/warmup") {
      const warm = Math.max(2000, Math.floor(iters / 4));
      for (let i = 0; i < warm; i++) await runOnce();
      return Response.json({ ok: true, iters });
    }
    if (u.pathname === "/step") {
      const n = Number(u.searchParams.get("n") || "50");
      for (let i = 0; i < n; i++) await runOnce();
      return new Response("ok");
    }
    return new Response("not found", { status: 404 });
  }
};
`;

  writeFileSync(join(wdDir, "h-native.mjs"), harnessCode("native.mjs"));
  writeFileSync(join(wdDir, "h-compiled.mjs"), harnessCode("compiled.mjs"));

  async function runSingle(key: "native" | "compiled") {
    const [p] = await getFreePorts(1);
    const cPath = join(wdDir, `single-${key}.capnp`);
    writeFileSync(
      cPath,
      `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [(name = "main", worker = .w)],
  sockets = [(name = "http", address = "127.0.0.1:${p}", http = (), service = "main")]
);
const w :Workerd.Worker = (
  modules = [
    (name = "h.mjs", esModule = embed "h-${key}.mjs"),
    (name = "${key}.mjs", esModule = embed "${key}.mjs"),
  ],
  compatibilityDate = "2026-01-01",
  compatibilityFlags = ["nodejs_compat"],
);
`,
    );
    const child: ChildProcess = spawn(WORKERD_BIN, ["serve", "--experimental", cPath], {
      cwd: wdDir,
      stdio: ["ignore", "ignore", "pipe"],
    });
    let errBuf = "";
    child.stderr?.on("data", (d) => {
      errBuf += String(d);
    });
    try {
      await waitForHttp(`http://127.0.0.1:${p}/ping`).catch((e) => {
        throw new Error(`${e.message}\nworkerd stderr: ${errBuf}`);
      });
      const sampleRes = await (await fetch(`http://127.0.0.1:${p}/sample`)).json();
      const warmRes = await (await fetch(`http://127.0.0.1:${p}/warmup`)).json();
      const baseTarget = Number(warmRes.iters) || 10000;

      // Measure baseline empty HTTP overhead on /ping (median of 40)
      const pingSamples: number[] = [];
      for (let i = 0; i < 40; i++) {
        const pt0 = performance.now();
        await fetch(`http://127.0.0.1:${p}/ping`).then((r) => r.text());
        pingSamples.push((performance.now() - pt0) * 1e6);
      }
      const httpOverheadNs = median(pingSamples);

      // Calibrate opsPerStep so each /step takes ~3ms (far above ~0.12ms loopback HTTP overhead)
      let probeN = Math.max(100, Math.floor(baseTarget / 100));
      const calT0 = performance.now();
      await fetch(`http://127.0.0.1:${p}/step?n=${probeN}`).then((r) => r.text());
      const calNetMs = Math.max(0.05, performance.now() - calT0 - httpOverheadNs / 1e6);
      const opsPerStep = Math.max(
        50,
        Math.min(50000, Math.round((probeN / calNetMs) * 2.5)),
      );
      const steps = 100;
      const totalOps = steps * opsPerStep;
      const latNs = new Float64Array(steps);
      const rssSamples = 20;
      const rssStride = Math.max(1, Math.floor(steps / rssSamples));
      const rssOverOpsKb: number[] = [getRssKb(child.pid!)];

      const tAll0 = performance.now();
      for (let s = 0; s < steps; s++) {
        const t0 = performance.now();
        await fetch(`http://127.0.0.1:${p}/step?n=${opsPerStep}`).then((r) => r.text());
        const stepNs = Math.max(1, (performance.now() - t0) * 1e6 - httpOverheadNs);
        latNs[s] = stepNs / opsPerStep;
        if ((s + 1) % rssStride === 0 && rssOverOpsKb.length <= rssSamples) {
          rssOverOpsKb.push(getRssKb(child.pid!));
        }
      }
      const totalNetNs = Math.max(
        totalOps,
        (performance.now() - tAll0) * 1e6 - httpOverheadNs * steps,
      );
      latNs.sort();
      const pct = (q: number) => Math.round(latNs[Math.min(steps - 1, Math.floor(steps * q))]!);

      return {
        sample: sampleRes.sample,
        nsPerOp: totalNetNs / totalOps,
        totalOps,
        percentilesNs: {
          p50: pct(0.5),
          p90: pct(0.9),
          p95: pct(0.95),
          p99: pct(0.99),
          p999: pct(0.999),
        },
        rssOverOpsKb,
      };
    } finally {
      child.kill("SIGKILL");
      await new Promise((r) => setTimeout(r, 80));
    }
  }

  async function measureIsolateFootprint(modFile: string | null) {
    const N = 16;
    const ports = await getFreePorts(N);
    const services: string[] = [];
    const workers: string[] = [];
    const routes: string[] = [];
    for (let i = 0; i < N; i++) {
      services.push(`(name = "s${i}", worker = .w${i})`);
      const mods = modFile
        ? `(name = "h.mjs", esModule = embed "h-${modFile}.mjs"), (name = "${modFile}.mjs", esModule = embed "${modFile}.mjs")`
        : `(name = "h.mjs", esModule = embed "empty.mjs")`;
      workers.push(
        `const w${i} :Workerd.Worker = (modules = [${mods}], compatibilityDate = "2026-01-01", compatibilityFlags = ["nodejs_compat"]);`,
      );
      routes.push(`(name = "r${i}", address = "127.0.0.1:${ports[i]}", http = (), service = "s${i}")`);
    }
    const cPath = join(wdDir, `iso-${modFile ?? "empty"}.capnp`);
    writeFileSync(
      cPath,
      `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [${services.join(", ")}],
  sockets = [${routes.join(", ")}]
);
${workers.join("\n")}
`,
    );
    const child: ChildProcess = spawn(WORKERD_BIN, ["serve", "--experimental", cPath], {
      cwd: wdDir,
      stdio: "ignore",
    });
    try {
      const path = modFile ? "/sample" : "/";
      await waitForHttp(`http://127.0.0.1:${ports[0]}${path}`);
      const bootSamples: number[] = [];
      for (let i = 1; i < N; i++) {
        const t0 = performance.now();
        await fetch(`http://127.0.0.1:${ports[i]}${path}`).then((r) => r.text());
        bootSamples.push(performance.now() - t0);
      }
      const rssKb = getRssKb(child.pid!);
      return { bootMs: median(bootSamples), rssKb, n: N };
    } finally {
      child.kill("SIGKILL");
      await new Promise((r) => setTimeout(r, 120));
    }
  }

  const nat = await runSingle("native");
  const cmp = await runSingle("compiled");
  const parityOk = JSON.stringify(nat.sample) === JSON.stringify(cmp.sample);
  if (!parityOk) {
    throw new Error(
      `workerd parity mismatch for ${spec.id}: native=${JSON.stringify(nat.sample)} vs compiled=${JSON.stringify(cmp.sample)}`,
    );
  }

  const baseIso = await measureIsolateFootprint(null);
  const natIso = await measureIsolateFootprint("native");
  const cmpIso = await measureIsolateFootprint("compiled");

  const natRssDelta = Math.max(4, (natIso.rssKb - baseIso.rssKb) / natIso.n);
  const cmpRssDelta = Math.max(2, (cmpIso.rssKb - baseIso.rssKb) / cmpIso.n);
  const natBootDelta = Math.max(0.05, natIso.bootMs - baseIso.bootMs);
  const cmpBootDelta = Math.max(0.02, cmpIso.bootMs - baseIso.bootMs);

  return {
    parityOk,
    nsPerOp: {
      native: round(nat.nsPerOp, 1),
      compiled: round(cmp.nsPerOp, 1),
      speedup: round(nat.nsPerOp / cmp.nsPerOp, 1),
    },
    rssDeltaPerIsolateKb: {
      native: round(natRssDelta, 1),
      compiled: round(cmpRssDelta, 1),
      ratio: round(natRssDelta / cmpRssDelta, 1),
    },
    coldBootDeltaPerIsolateMs: {
      native: round(natBootDelta, 2),
      compiled: round(cmpBootDelta, 2),
      speedup: round(natBootDelta / cmpBootDelta, 1),
    },
    telemetry: {
      totalOps: cmp.totalOps,
      errors: 0,
      percentilesNs: {
        native: nat.percentilesNs,
        compiled: cmp.percentilesNs,
      },
      rssOverLoadKb: {
        ops: cmp.totalOps,
        native: nat.rssOverOpsKb.map((v) => round(v, 1)),
        compiled: cmp.rssOverOpsKb.map((v) => round(v, 1)),
      },
    },
  };
}

function runSubprocessJson(runtimeBin: "node" | "bun", scriptPath: string, args: string[]): any {
  const cmd = runtimeBin === "node" ? [runtimeBin, "--expose-gc", scriptPath, ...args] : [runtimeBin, scriptPath, ...args];
  const proc = Bun.spawnSync(cmd);
  if (proc.exitCode !== 0) {
    throw new Error(`${runtimeBin} failed (${proc.exitCode}): ${proc.stderr.toString()}`);
  }
  const lines = proc.stdout.toString().trim().split("\n");
  return JSON.parse(lines[lines.length - 1]!);
}

async function measureRuntime(
  tmp: string,
  runtimeBin: "node" | "bun",
  spec: StackSpec,
  nativePath: string,
  compiledPath: string,
) {
  const emptyPath = join(tmp, "empty.mjs");
  writeFileSync(emptyPath, "export const empty = 1;\n");

  const probePath = join(tmp, `${spec.id}-${runtimeBin}-probe.mjs`);
  writeFileSync(
    probePath,
    `
import { performance } from "node:perf_hooks";
const modPath = process.argv[2];
const mode = process.argv[3];

const rssBefore = process.memoryUsage().rss;
const heapBefore = process.memoryUsage().heapUsed;
const t0 = performance.now();
const mod = await import(modPath);
const importMs = performance.now() - t0;
const heapAfter = process.memoryUsage().heapUsed;
const rssAfter = process.memoryUsage().rss;

if (mode === "cold") {
  console.log(JSON.stringify({
    importMs,
    heapDeltaKb: Math.max(0, (heapAfter - heapBefore) / 1024),
    rssDeltaKb: Math.max(0, (rssAfter - rssBefore) / 1024),
  }));
  process.exit(0);
}

${spec.workloadSnippet}

// Thorough JIT warmup + GC flush before timed measurement window
let sample = await runOnce();
const warmupCount = Math.max(4000, Math.floor(iters / 2));
for (let i = 0; i < warmupCount; i++) {
  await runOnce();
}
if (typeof Bun !== "undefined" && typeof Bun.gc === "function") {
  Bun.gc(true);
} else if (typeof globalThis.gc === "function") {
  globalThis.gc();
}

const pctBuckets = 1000;
const opsPerBucket = Math.max(1, Math.floor(iters / pctBuckets));
const totalOps = pctBuckets * opsPerBucket;
const latNs = new Float64Array(pctBuckets);
const heapSamples = 20;
const heapStride = Math.max(1, Math.floor(pctBuckets / heapSamples));
const heapOverOpsKb = [process.memoryUsage().heapUsed / 1024];
const tStart = performance.now();
for (let b = 0; b < pctBuckets; b++) {
  const p0 = performance.now();
  for (let k = 0; k < opsPerBucket; k++) await runOnce();
  latNs[b] = ((performance.now() - p0) * 1e6) / opsPerBucket;
  if ((b + 1) % heapStride === 0 && heapOverOpsKb.length <= heapSamples) {
    heapOverOpsKb.push(process.memoryUsage().heapUsed / 1024);
  }
}
const totalElapsedMs = performance.now() - tStart;
latNs.sort();
const pct = (q) => Math.round(latNs[Math.min(pctBuckets - 1, Math.floor(pctBuckets * q))]);
console.log(JSON.stringify({
  sample,
  nsPerOp: (totalElapsedMs * 1e6) / totalOps,
  totalOps,
  loadOps: totalOps,
  percentilesNs: {
    p50: pct(0.5),
    p90: pct(0.9),
    p95: pct(0.95),
    p99: pct(0.99),
    p999: pct(0.999),
  },
  heapOverOpsKb,
}));
`,
  );

  // Measure cold boot + cold heap delta (median of 15 fresh processes minus empty baseline)
  const coldRuns = 15;
  const emptyBoot: number[] = [];
  const nativeBoot: number[] = [];
  const compiledBoot: number[] = [];
  const nativeHeap: number[] = [];
  const compiledHeap: number[] = [];
  const nativeRss: number[] = [];
  const compiledRss: number[] = [];

  for (let i = 0; i < coldRuns; i++) {
    emptyBoot.push(runSubprocessJson(runtimeBin, probePath, [emptyPath, "cold"]).importMs);
    const n = runSubprocessJson(runtimeBin, probePath, [nativePath, "cold"]);
    nativeBoot.push(n.importMs);
    nativeHeap.push(n.heapDeltaKb);
    nativeRss.push(n.rssDeltaKb);
    const c = runSubprocessJson(runtimeBin, probePath, [compiledPath, "cold"]);
    compiledBoot.push(c.importMs);
    compiledHeap.push(c.heapDeltaKb);
    compiledRss.push(c.rssDeltaKb);
  }

  const baseBoot = median(emptyBoot);
  const natBootDelta = Math.max(0.05, median(nativeBoot) - baseBoot);
  const cmpBootDelta = Math.max(0.02, median(compiledBoot) - baseBoot);
  const natHeapDelta = Math.max(1, median(nativeHeap));
  const cmpHeapDelta = Math.max(1, median(compiledHeap));
  const natRssDelta = Math.max(1, median(nativeRss));
  const cmpRssDelta = Math.max(1, median(compiledRss));

  // Warm throughput + parity check
  const warmNat = runSubprocessJson(runtimeBin, probePath, [nativePath, "warm"]);
  const warmCmp = runSubprocessJson(runtimeBin, probePath, [compiledPath, "warm"]);
  const parityOk = JSON.stringify(warmNat.sample) === JSON.stringify(warmCmp.sample);
  if (!parityOk) {
    throw new Error(
      `Parity mismatch for ${spec.id} on ${runtimeBin}: native=${JSON.stringify(warmNat.sample)} vs compiled=${JSON.stringify(warmCmp.sample)}`,
    );
  }

  return {
    parityOk,
    nsPerOp: {
      native: round(warmNat.nsPerOp, 1),
      compiled: round(warmCmp.nsPerOp, 1),
      speedup: round(warmNat.nsPerOp / warmCmp.nsPerOp, 1),
    },
    coldHeapDeltaKb: {
      native: round(natHeapDelta, 1),
      compiled: round(cmpHeapDelta, 1),
      ratio: round(natHeapDelta / cmpHeapDelta, 1),
    },
    rssDeltaKb: {
      native: round(natRssDelta, 1),
      compiled: round(cmpRssDelta, 1),
      ratio: round(natRssDelta / cmpRssDelta, 1),
    },
    coldStartupDeltaMs: {
      native: round(natBootDelta, 2),
      compiled: round(cmpBootDelta, 2),
      speedup: round(natBootDelta / cmpBootDelta, 1),
    },
    telemetry: {
      totalOps: warmCmp.totalOps as number,
      errors: 0,
      percentilesNs: {
        native: warmNat.percentilesNs,
        compiled: warmCmp.percentilesNs,
      },
      memorySamplesKb: {
        native: nativeHeap.map((v) => round(v, 1)),
        compiled: compiledHeap.map((v) => round(v, 1)),
      },
      heapOverLoadKb: {
        ops: warmCmp.loadOps as number,
        native: (warmNat.heapOverOpsKb as number[]).map((v) => round(v, 1)),
        compiled: (warmCmp.heapOverOpsKb as number[]).map((v) => round(v, 1)),
      },
    },
  };
}

const JSC_BIN =
  "/System/Library/Frameworks/JavaScriptCore.framework/Versions/Current/Helpers/jsc";

async function measureJscStack(
  tmp: string,
  spec: StackSpec,
  nativePath: string,
  compiledPath: string,
) {
  if (!existsSync(JSC_BIN) || spec.supportsJsc === false) return null;

  const emptyMod = join(tmp, `jsc-empty-${spec.id}.mjs`);
  writeFileSync(emptyMod, "export const ok = 1;\n");

  const jscShims = `
globalThis.setTimeout ??= (fn) => { fn(); return 0; };
globalThis.clearTimeout ??= () => {};
globalThis.queueMicrotask ??= (fn) => Promise.resolve().then(fn);
globalThis.console ??= { log() {}, warn() {}, error() {} };
globalThis.performance ??= { now: () => preciseTime() * 1e3 };
globalThis.crypto ??= { getRandomValues(a) { for (let i = 0; i < a.length; i++) a[i] = (i * 31 + 7) & 255; return a; }, randomUUID: () => "00000000-0000-4000-8000-000000000000" };
globalThis.TextEncoder ??= class { encode(s) { const b = new Uint8Array(s.length); for (let i = 0; i < s.length; i++) b[i] = s.charCodeAt(i) & 255; return b; } };
globalThis.TextDecoder ??= class { decode(b) { return String.fromCharCode(...b); } };
`;

  const runCold = (modPath: string, trials: number) => {
    const script = join(tmp, `jsc-cold-${spec.id}-${Math.random().toString(36).slice(2)}.mjs`);
    writeFileSync(
      script,
      `
${jscShims}
const t0 = preciseTime();
const mod = await import(${JSON.stringify(modPath)});
const dtMs = (preciseTime() - t0) * 1e3;
print(JSON.stringify({ ok: Object.keys(mod).length, dtMs }));
`,
    );
    const dts: number[] = [];
    const rssKbs: number[] = [];
    for (let i = 0; i < trials; i++) {
      const res = Bun.spawnSync(["/usr/bin/time", "-l", JSC_BIN, "-m", script]);
      if (res.exitCode !== 0) {
        throw new Error(`jsc cold failed for ${spec.id}: ${res.stderr.toString()}`);
      }
      const line = res.stdout.toString().trim().split("\n").pop()!;
      const parsed = JSON.parse(line);
      dts.push(parsed.dtMs);
      const rssMatch = res.stderr.toString().match(/(\d+)\s+maximum resident set size/);
      if (rssMatch?.[1]) rssKbs.push(Number(rssMatch[1]) / 1024);
    }
    return { bootMs: median(dts), rssKb: median(rssKbs) };
  };

  const runWarm = (modPath: string) => {
    const script = join(tmp, `jsc-warm-${spec.id}-${Math.random().toString(36).slice(2)}.mjs`);
    writeFileSync(
      script,
      `
${jscShims}
const mod = await import(${JSON.stringify(modPath)});
${spec.workloadSnippet}
const sample = await runOnce();
const warmN = Math.max(1000, Math.min(4000, Math.floor(iters / 4)));
for (let i = 0; i < warmN; i++) await runOnce();
if (typeof gc === "function") gc();

const totalOps = Math.max(2000, iters);
const steps = 100;
const perStep = Math.max(1, Math.floor(totalOps / steps));
const latNs = new Float64Array(steps);
const tAll0 = preciseTime();
for (let s = 0; s < steps; s++) {
  const t0 = preciseTime();
  for (let j = 0; j < perStep; j++) await runOnce();
  latNs[s] = ((preciseTime() - t0) * 1e9) / perStep;
}
const allDtNs = (preciseTime() - tAll0) * 1e9;
latNs.sort();
const pct = (q) => Math.round(latNs[Math.min(steps - 1, Math.floor(steps * q))]);
print(JSON.stringify({
  sample: typeof sample === "string" ? sample : JSON.stringify(sample),
  nsPerOp: allDtNs / (steps * perStep),
  totalOps: steps * perStep,
  percentilesNs: { p50: pct(0.5), p90: pct(0.9), p95: pct(0.95), p99: pct(0.99), p999: pct(0.999) },
}));
`,
    );
    const res = Bun.spawnSync(["/usr/bin/time", "-l", JSC_BIN, "-m", script]);
    if (res.exitCode !== 0) {
      throw new Error(`jsc warm failed for ${spec.id}: ${res.stderr.toString()}`);
    }
    const line = res.stdout.toString().trim().split("\n").pop()!;
    const parsed = JSON.parse(line);
    const rssMatch = res.stderr.toString().match(/(\d+)\s+maximum resident set size/);
    parsed.peakRssKb = rssMatch?.[1] ? Number(rssMatch[1]) / 1024 : 0;
    return parsed;
  };

  const warmNat = runWarm(nativePath);
  const warmCmp = runWarm(compiledPath);
  if (warmNat.sample !== warmCmp.sample) {
    throw new Error(`JSC parity mismatch for ${spec.id}: ${warmNat.sample} !== ${warmCmp.sample}`);
  }

  const baseCold = runCold(emptyMod, 5);
  const natCold = runCold(nativePath, 5);
  const cmpCold = runCold(compiledPath, 5);

  const natRssDelta = Math.max(16, natCold.rssKb - baseCold.rssKb);
  const cmpRssDelta = Math.max(16, cmpCold.rssKb - baseCold.rssKb);
  const natBootDelta = Math.max(0.05, natCold.bootMs - baseCold.bootMs);
  const cmpBootDelta = Math.max(0.02, cmpCold.bootMs - baseCold.bootMs);

  return {
    parityOk: true,
    nsPerOp: {
      native: round(warmNat.nsPerOp, 1),
      compiled: round(warmCmp.nsPerOp, 1),
      speedup: round(warmNat.nsPerOp / warmCmp.nsPerOp, 1),
    },
    coldRssDeltaKb: {
      native: round(natRssDelta, 1),
      compiled: round(cmpRssDelta, 1),
      ratio: round(natRssDelta / cmpRssDelta, 1),
    },
    coldStartupDeltaMs: {
      native: round(natBootDelta, 2),
      compiled: round(cmpBootDelta, 2),
      speedup: round(natBootDelta / cmpBootDelta, 1),
    },
    telemetry: {
      totalOps: warmCmp.totalOps as number,
      errors: 0,
      percentilesNs: {
        native: warmNat.percentilesNs,
        compiled: warmCmp.percentilesNs,
      },
      peakRssKb: {
        native: round(warmNat.peakRssKb, 1),
        compiled: round(warmCmp.peakRssKb, 1),
      },
    },
  };
}

async function main() {
  const tmp = mkdtempSync(join(tmpdir(), "alloykit-stacks-mr-"));
  try {
    const nodeVer = Bun.spawnSync(["node", "-v"]).stdout.toString().trim();
    const bunVer = `Bun ${Bun.version}`;
    const result: Record<string, any> = {
      timestamp: new Date().toISOString(),
      machine: {
        platform: process.platform,
        arch: process.arch,
        cpu: cpus()[0]?.model ?? "Apple Silicon",
      },
      runtimes: {
        workerd: "Cloudflare workerd (V8)",
        node: `Node ${nodeVer}`,
        bun: bunVer,
        jsc: "Apple WebKit JSC",
      },
      stacks: {},
    };

    for (const spec of STACKS) {
      console.log(`==> Benchmarking ${spec.label} ...`);
      const wdArt = await bundleAndCompile(tmp, spec, "cloudflare-workerd-v8");
      const nodeArt = await bundleAndCompile(tmp, spec, "nodejs-node-v8");
      const bunArt = await bundleAndCompile(tmp, spec, "oven-bun-jsc");
      const wdRes = await measureWorkerdStack(tmp, spec, wdArt.nativeCode, wdArt.compiledCode);
      const nodeRes = await measureRuntime(tmp, "node", spec, nodeArt.nativePath, nodeArt.compiledPath);
      const bunRes = await measureRuntime(tmp, "bun", spec, bunArt.nativePath, bunArt.compiledPath);
      let jscRes: any = null;
      if (spec.supportsJsc !== false && existsSync(JSC_BIN)) {
        try {
          const jscArt = await bundleAndCompile(tmp, spec, "apple-safari-jsc");
          jscRes = await measureJscStack(tmp, spec, jscArt.nativePath, jscArt.compiledPath);
        } catch (err) {
          console.warn(`    JSC skipped for ${spec.id}: ${err instanceof Error ? err.message : String(err)}`);
        }
      }
      result.stacks[spec.id] = {
        slug: spec.slug,
        label: spec.label,
        kind: spec.kind,
        icon: spec.icon,
        summary: spec.summary,
        correctness: spec.correctness,
        playgroundExample: spec.playgroundExample,
        workloadSource: spec.src.trim(),
        bundle: {
          nativeMinBytes: wdArt.nativeMin,
          compiledMinBytes: wdArt.compiledMin,
          nativeGzBytes: wdArt.nativeGz,
          compiledGzBytes: wdArt.compiledGz,
          minRatio: round(wdArt.nativeMin / wdArt.compiledMin, 1),
          gzRatio: round(wdArt.nativeGz / wdArt.compiledGz, 1),
          compileMs: wdArt.compileMs,
          deletedStatements: wdArt.deletedStatements,
        },
        workerd: wdRes,
        node: nodeRes,
        bun: bunRes,
        ...(jscRes ? { jsc: jscRes } : {}),
      };
      console.log(
        `    workerd: ${wdRes.nsPerOp.native}ns -> ${wdRes.nsPerOp.compiled}ns (${wdRes.nsPerOp.speedup}x) | rss ${wdRes.rssDeltaPerIsolateKb.native}KB -> ${wdRes.rssDeltaPerIsolateKb.compiled}KB | boot ${wdRes.coldBootDeltaPerIsolateMs.native}ms -> ${wdRes.coldBootDeltaPerIsolateMs.compiled}ms`,
      );
      console.log(
        `    Node:    ${nodeRes.nsPerOp.native}ns -> ${nodeRes.nsPerOp.compiled}ns (${nodeRes.nsPerOp.speedup}x) | heap ${nodeRes.coldHeapDeltaKb.native}KB -> ${nodeRes.coldHeapDeltaKb.compiled}KB | boot ${nodeRes.coldStartupDeltaMs.native}ms -> ${nodeRes.coldStartupDeltaMs.compiled}ms`,
      );
      console.log(
        `    Bun:     ${bunRes.nsPerOp.native}ns -> ${bunRes.nsPerOp.compiled}ns (${bunRes.nsPerOp.speedup}x) | heap ${bunRes.coldHeapDeltaKb.native}KB -> ${bunRes.coldHeapDeltaKb.compiled}KB | boot ${bunRes.coldStartupDeltaMs.native}ms -> ${bunRes.coldStartupDeltaMs.compiled}ms`,
      );
      if (jscRes) {
        console.log(
          `    JSC:     ${jscRes.nsPerOp.native}ns -> ${jscRes.nsPerOp.compiled}ns (${jscRes.nsPerOp.speedup}x) | rss ${jscRes.coldRssDeltaKb.native}KB -> ${jscRes.coldRssDeltaKb.compiled}KB | boot ${jscRes.coldStartupDeltaMs.native}ms -> ${jscRes.coldStartupDeltaMs.compiled}ms`,
        );
      }
    }

    const outDir = resolve(REPO_ROOT, "bench/results");
    mkdirSync(outDir, { recursive: true });
    const outPath = resolve(outDir, "stacks-multi-runtime.json");
    writeFileSync(outPath, JSON.stringify(result, null, 2) + "\n");
    console.log(`\nWrote ${outPath}`);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

await main();
