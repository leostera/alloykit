/**
 * Differential oracle tests for @alloykit/hono AND Cross-Library Fusion
 * (Hono ⋈ Effect v4 ⋈ Effect Schema v4 ⋈ ManagedRuntime).
 */

import { describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const EFF_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-effect/src/runtime.ts");
const HONO_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-hono/src/runtime.ts");

async function snap(res: Response) {
  const headers: Record<string, string> = {};
  res.headers.forEach((v, k) => {
    headers[k.toLowerCase()] = v;
  });
  return {
    status: res.status,
    headers,
    body: await res.text(),
  };
}

async function buildHonoPair(src: string, onUnsupported: "fallback" | "error" = "error") {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-hono-"));
  const entry = join(dir, "app.ts");
  await writeFile(entry, src);

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: [join(REPO_ROOT, "node_modules")],
      write: false,
    }),
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: [join(REPO_ROOT, "node_modules")],
      alias: {
        "@alloykit/effect/runtime": EFF_RUNTIME,
        "@alloykit/hono/runtime": HONO_RUNTIME,
      },
      write: false,
      plugins: [alloykitEsbuild({ onUnsupported })],
    }),
  ]);

  const nativeCode = nativeRes.outputFiles![0]!.text;
  const compiledCode = compiledRes.outputFiles![0]!.text;

  const nOut = join(dir, "native.mjs");
  const cOut = join(dir, "compiled.mjs");
  await writeFile(nOut, nativeCode);
  await writeFile(cOut, compiledCode);

  const nativeMod = await import(pathToFileURL(nOut).href);
  const compiledMod = await import(pathToFileURL(cOut).href);

  return {
    nativeCode,
    compiledCode,
    nativeApp: nativeMod.default,
    compiledApp: compiledMod.default,
    cleanup: () => rm(dir, { recursive: true, force: true }),
  };
}

function assertHonoStrippedAndSafe(code: string) {
  expect(code).not.toMatch(/\beval\s*\(/);
  expect(code).not.toMatch(/\bnew\s+Function\b/);
  expect(code).not.toContain("RegExpRouter");
  expect(code).not.toContain("SmartRouter");
  expect(code).not.toContain("TrieRouter");
  expect(code).not.toContain("HonoBase");
}

describe("@alloykit/hono differential oracle", () => {
  test("Static routes, HEAD stripping, params, regex params, query, headers, JSON, HTML, redirect, 404, 500", async () => {
    const src = `
      import { Hono } from "hono";

      const app = new Hono();

      app.get("/", (c) => c.text("root"));
      app.get("/health", (c) => c.json({ ok: true, env: c.env }));
      app.get("/page", (c) => c.html("<h1>Hi</h1>"));
      app.get("/old", (c) => c.redirect("/health", 301));
      app.get("/users/:id", (c) =>
        c.json({
          id: c.req.param("id"),
          all: c.req.param(),
          q: c.req.query("q") ?? null,
          hdr: c.req.header("x-tenant") ?? null,
          path: c.req.path,
        }),
      );
      app.get("/posts/:num{[0-9]+}", (c) => c.json({ postId: Number(c.req.param("num")) }));
      app.get("/orders/:tenant/items/:itemId", (c) =>
        c.json({ tenant: c.req.param("tenant"), itemId: c.req.param("itemId") }),
      );
      app.post("/echo", async (c) => {
        const body = await c.req.json();
        return c.json({ echoed: body }, 201);
      });
      app.get("/boom", () => {
        throw new Error("kaboom");
      });

      export default app;
    `;

    const pair = await buildHonoPair(src);
    try {
      assertHonoStrippedAndSafe(pair.compiledCode);
      const env = { REGION: "lhr" };

      const reqs: Request[] = [
        new Request("http://localhost/"),
        new Request("http://localhost/", { method: "HEAD" }),
        new Request("http://localhost/health"),
        new Request("http://localhost/health", { method: "HEAD" }),
        new Request("http://localhost/page"),
        new Request("http://localhost/old"),
        new Request("http://localhost/users/a%20b?q=hello"),
        new Request("http://localhost/users/42", { headers: { "x-tenant": "acme" } }),
        new Request("http://localhost/posts/123"),
        new Request("http://localhost/posts/abc"),
        new Request("http://localhost/orders/cf/items/sku-9"),
        new Request("http://localhost/echo", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ n: 7 }),
        }),
        new Request("http://localhost/missing"),
        new Request("http://localhost/health", { method: "POST" }),
        new Request("http://localhost/boom"),
      ];

      for (const req of reqs) {
        const [nRes, cRes] = await Promise.all([
          pair.nativeApp.fetch(req.clone(), env),
          pair.compiledApp.fetch(req.clone(), env),
        ]);
        expect(await snap(cRes)).toEqual(await snap(nRes));
      }

      const [nr, cr] = await Promise.all([
        pair.nativeApp.request("/users/99?q=ok"),
        pair.compiledApp.request("/users/99?q=ok"),
      ]);
      expect(await snap(cr)).toEqual(await snap(nr));
    } finally {
      await pair.cleanup();
    }
  });

  test("Middleware onion order, c.header, c.set/c.get/c.var, short-circuit auth, sub-app app.route, custom notFound & onError", async () => {
    const src = `
      import { Hono } from "hono";

      const api = new Hono();
      api.get("/items/:id", (c) =>
        c.json({
          id: c.req.param("id"),
          reqId: c.get("reqId"),
          viaVar: c.var.reqId,
        }),
      );
      api.get("/fail", () => {
        throw new Error("api-err");
      });

      const app = new Hono();

      app.use("*", async (c, next) => {
        c.set("reqId", "r-123");
        await next();
        c.header("x-trace", "traced");
      });

      app.use("/api/*", async (c, next) => {
        if (c.req.header("authorization") !== "Bearer secret") {
          return c.json({ error: "unauthorized" }, 401);
        }
        await next();
        c.header("x-api", "v1");
      });

      app.get("/public", (c) => c.text("open:" + c.get("reqId")));
      app.route("/api", api);

      app.notFound((c) => c.json({ notFound: c.req.path }, 404));
      app.onError((err, c) => c.json({ caught: err.message, path: c.req.path }, 500));

      export default app;
    `;

    const pair = await buildHonoPair(src);
    try {
      assertHonoStrippedAndSafe(pair.compiledCode);

      const reqs = [
        new Request("http://localhost/public"),
        new Request("http://localhost/api/items/42"),
        new Request("http://localhost/api/items/42", {
          headers: { authorization: "Bearer secret" },
        }),
        new Request("http://localhost/api/fail", {
          headers: { authorization: "Bearer secret" },
        }),
        new Request("http://localhost/nope"),
      ];

      for (const req of reqs) {
        const [nRes, cRes] = await Promise.all([
          pair.nativeApp.fetch(req.clone()),
          pair.compiledApp.fetch(req.clone()),
        ]);
        expect(await snap(cRes)).toEqual(await snap(nRes));
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Cross-Library Fusion: Hono ⋈ Effect v4 ⋈ Effect Schema v4 ⋈ ManagedRuntime strips BOTH hono AND effect 100%", async () => {
    const src = `
      import { Hono } from "hono";
      import { Context, Data, Effect, Exit, Layer, ManagedRuntime, Schema } from "effect";

      class LimitExceeded extends Data.TaggedError("LimitExceeded")<{
        readonly amount: number;
        readonly limit: number;
      }> {}

      const OrderInput = Schema.Struct({
        sku: Schema.String.pipe(Schema.check(Schema.isMinLength(1))),
        amount: Schema.Number.pipe(Schema.check(Schema.isGreaterThan(0))),
      });

      class Policy extends Context.Service<Policy, { readonly maxAmount: number }>()("Policy") {}
      const PolicyLive = Layer.succeed(Policy, { maxAmount: 500 });
      const rt = ManagedRuntime.make(PolicyLive);

      const app = new Hono();

      app.get("/health", (c) => c.json({ status: "ok" }));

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
            return { tenant, sku: input.sku, total: input.amount };
          }),
        );
        if (Exit.isSuccess(exit)) {
          return c.json(exit.value, 200);
        }
        return c.json({ error: exit.cause.reasons[0]?._tag }, 400);
      });

      export default app;
    `;

    const pair = await buildHonoPair(src);
    try {
      assertHonoStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledCode).not.toContain("FiberRuntime");
      expect(pair.compiledCode).not.toContain("EffectPrimitive");
      expect(pair.compiledCode).not.toContain("node_modules/effect");

      const reqs = [
        new Request("http://localhost/health"),
        new Request("http://localhost/orders/acme", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ sku: "widget", amount: 120 }),
        }),
        new Request("http://localhost/orders/acme", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ sku: "widget", amount: 999 }),
        }),
        new Request("http://localhost/orders/acme", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ sku: "", amount: -5 }),
        }),
      ];

      for (const req of reqs) {
        const [nRes, cRes] = await Promise.all([
          pair.nativeApp.fetch(req.clone()),
          pair.compiledApp.fetch(req.clone()),
        ]);
        expect(await snap(cRes)).toEqual(await snap(nRes));
      }

      expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length / 20);
    } finally {
      await pair.cleanup();
    }
  });
});
