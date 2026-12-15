/**
 * Differential oracle tests for @alloykit/hono AND Cross-Library Fusion
 * (Hono ⋈ Effect v4 ⋈ Effect Schema v4 ⋈ ManagedRuntime).
 */

import { describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import {
  compileNativeBundleWithOracle,
  isPostBundleOracle,
  shouldAssertOptimized,
} from "./_alloyc-harness.ts";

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

  if (isPostBundleOracle()) {
    const nOut = join(dir, "native.mjs");
    const cOut = join(dir, "compiled.mjs");
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: [join(REPO_ROOT, "node_modules")],
      sourcemap: true,
      outfile: nOut,
    });
    const nativeCode = await readFile(nOut, "utf8");
    const nativeMap = await readFile(`${nOut}.map`, "utf8");
    const opt = await compileNativeBundleWithOracle(nativeCode, {
      filePath: nOut,
      sourceMap: nativeMap,
      minify: true,
    });
    const compiledCode = opt.code;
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
      if (shouldAssertOptimized("effect")) {
        expect(pair.compiledCode).not.toContain("FiberRuntime");
        expect(pair.compiledCode).not.toContain("EffectPrimitive");
        expect(pair.compiledCode).not.toContain("node_modules/effect");
      }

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

      if (shouldAssertOptimized("effect")) {
        expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length / 20);
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Validator middleware fusion: sValidator / zValidator / vValidator + c.req.valid() + custom hook strips hono & @hono/*-validator 100%", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-hono-val-"));
    try {
      const src = `
        import { Hono } from "hono";
        import { sValidator } from "@hono/standard-validator";
        import { zValidator } from "@hono/zod-validator";

        const BodyStd = {
          "~standard": {
            version: 1 as const,
            vendor: "test",
            validate(v: unknown) {
              if (typeof v !== "object" || v === null) return { issues: [{ message: "expected object" }] };
              const o = v as Record<string, unknown>;
              if (typeof o.name !== "string" || o.name.length < 1) return { issues: [{ message: "bad name", path: ["name"] }] };
              return { value: { name: o.name.toUpperCase() } };
            },
          },
        };

        const QueryStd = {
          "~standard": {
            version: 1 as const,
            vendor: "test",
            validate(v: unknown) {
              const o = v as Record<string, string>;
              if (!o.q) return { issues: [{ message: "missing q" }] };
              return { value: { q: o.q } };
            },
          },
        };

        const app = new Hono();
        app.post("/users", sValidator("json", BodyStd), (c) => {
          const data = c.req.valid("json");
          return c.json({ created: data.name }, 201);
        });
        app.post(
          "/hooked",
          zValidator("json", BodyStd, (res, c) => {
            if (!res.success) return c.json({ custom: true }, 422);
          }),
          (c) => c.json({ ok: c.req.valid("json") }),
        );
        app.get("/search", sValidator("query", QueryStd), (c) => {
          return c.json({ query: c.req.valid("query").q });
        });
        export default app;
      `;

      const entry = join(dir, "app.ts");
      await writeFile(entry, src, "utf8");
      const compiledOut = join(dir, "compiled.mjs");

      if (isPostBundleOracle()) {
        const natOut = join(dir, "native.mjs");
        await esbuild.build({
          entryPoints: [entry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          sourcemap: true,
          outfile: natOut,
          nodePaths: [join(process.cwd(), "node_modules")],
        });
        const opt = await compileNativeBundleWithOracle(await readFile(natOut, "utf8"), {
          filePath: natOut,
          sourceMap: await readFile(`${natOut}.map`, "utf8"),
          minify: true,
        });
        await writeFile(compiledOut, opt.code, "utf8");
      } else {
        await esbuild.build({
          entryPoints: [entry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          outfile: compiledOut,
          nodePaths: [join(process.cwd(), "node_modules")],
          plugins: [
            alloykitEsbuild({
              tsOptimize: false,
            }),
          ],
        });
      }

      const compiledCode = await readFile(compiledOut, "utf8");
      const compiledNoComments = compiledCode.replace(/^\s*\/\/.*$/gm, "");
      assertHonoStrippedAndSafe(compiledNoComments);
      expect(compiledNoComments).not.toContain("@hono/standard-validator");
      expect(compiledNoComments).not.toContain("@hono/zod-validator");

      const mod = (await import(pathToFileURL(compiledOut).href)) as { default: { fetch: (r: Request) => Promise<Response> | Response } };
      const app = mod.default;

      // 1. Valid JSON -> transformed via ~standard + returned via c.req.valid("json")
      const r1 = await app.fetch(new Request("http://localhost/users", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "ada" }),
      }));
      expect(r1.status).toBe(201);
      expect(await r1.json()).toEqual({ created: "ADA" });

      // 2. Invalid schema payload -> 400
      const r2 = await app.fetch(new Request("http://localhost/users", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "" }),
      }));
      expect(r2.status).toBe(400);

      // 3. Malformed JSON -> 400
      const r3 = await app.fetch(new Request("http://localhost/users", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: "{bad json",
      }));
      expect(r3.status).toBe(400);

      // 4. Custom hook -> 422 override
      const r4 = await app.fetch(new Request("http://localhost/hooked", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "" }),
      }));
      expect(r4.status).toBe(422);
      expect(await r4.json()).toEqual({ custom: true });

      // 5. Query target -> c.req.valid("query")
      const r5 = await app.fetch(new Request("http://localhost/search?q=alloy"));
      expect(r5.status).toBe(200);
      expect(await r5.json()).toEqual({ query: "alloy" });

      const r6 = await app.fetch(new Request("http://localhost/search"));
      expect(r6.status).toBe(400);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("3-Way Fusion: Hono ⋈ zValidator/sValidator ⋈ Zod v4 AND tRPC ⋈ Zod v4 strip ALL runtimes 100%", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-3way-fusion-"));
    try {
      const schemaNodeModules = join(process.cwd(), ".cache/upstream/schema/node_modules");
      const trpcNodeModules = join(process.cwd(), ".cache/upstream/trpc/node_modules");

      // 1) Hono + zValidator + sValidator + Zod v4
      const honoSrc = `
        import { Hono } from "hono";
        import { z } from "zod";
        import { zValidator } from "@hono/zod-validator";
        import { sValidator } from "@hono/standard-validator";

        const CreateUser = z.object({ name: z.string().min(2), age: z.number().int().min(18) });
        const SearchQuery = z.object({ q: z.string().min(1) });

        const app = new Hono();
        app.post("/users", zValidator("json", CreateUser), (c) => {
          const u = c.req.valid("json");
          return c.json({ ok: true, name: u.name, age: u.age }, 201);
        });
        app.get("/find", sValidator("query", SearchQuery), (c) => {
          return c.json({ found: c.req.valid("query").q });
        });
        export default app;
      `;
      const honoEntry = join(dir, "hono-zod.ts");
      const honoOut = join(dir, "hono-zod.mjs");
      await writeFile(honoEntry, honoSrc, "utf8");
      if (isPostBundleOracle()) {
        const honoNat = join(dir, "hono-zod.nat.mjs");
        await esbuild.build({
          entryPoints: [honoEntry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          sourcemap: true,
          outfile: honoNat,
          nodePaths: [schemaNodeModules, join(process.cwd(), "node_modules")],
        });
        const opt = await compileNativeBundleWithOracle(await readFile(honoNat, "utf8"), {
          filePath: honoNat,
          sourceMap: await readFile(`${honoNat}.map`, "utf8"),
          minify: true,
        });
        await writeFile(honoOut, opt.code, "utf8");
      } else {
        await esbuild.build({
          entryPoints: [honoEntry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          outfile: honoOut,
          nodePaths: [schemaNodeModules, join(process.cwd(), "node_modules")],
          plugins: [
            alloykitEsbuild(),
          ],
        });
      }
      const honoCode = await readFile(honoOut, "utf8");
      const honoNoComments = honoCode.replace(/^\s*\/\/.*$/gm, "");
      assertHonoStrippedAndSafe(honoNoComments);
      expect(honoNoComments).not.toContain("ZodObject");
      expect(honoNoComments).not.toContain("@hono/zod-validator");
      expect(honoNoComments).not.toContain("@hono/standard-validator");

      const hApp = ((await import(pathToFileURL(honoOut).href)) as { default: { fetch: (r: Request) => Promise<Response> | Response } }).default;
      const hr1 = await hApp.fetch(new Request("http://localhost/users", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "Ada", age: 36 }),
      }));
      expect(hr1.status).toBe(201);
      expect(await hr1.json()).toEqual({ ok: true, name: "Ada", age: 36 });
      const hr2 = await hApp.fetch(new Request("http://localhost/users", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "A", age: 12 }),
      }));
      expect(hr2.status).toBe(400);
      const hr2Body = (await hr2.json()) as { success: boolean; error: { name: string; message: string } };
      expect(Object.keys(hr2Body).sort()).toEqual(["error", "success"]);
      expect(hr2Body.success).toBe(false);
      expect(Object.keys(hr2Body.error).sort()).toEqual(["message", "name"]);
      expect(hr2Body.error.name).toBe("ZodError");
      expect(Array.isArray(JSON.parse(hr2Body.error.message))).toBe(true);
      const hr3 = await hApp.fetch(new Request("http://localhost/find?q=ts"));
      expect(hr3.status).toBe(200);
      expect(await hr3.json()).toEqual({ found: "ts" });
      const hr4 = await hApp.fetch(new Request("http://localhost/find?q="));
      expect(hr4.status).toBe(400);
      const hr4Body = (await hr4.json()) as { success: boolean; data: unknown; error: unknown[] };
      expect(Object.keys(hr4Body).sort()).toEqual(["data", "error", "success"]);
      expect(hr4Body.success).toBe(false);
      expect(Array.isArray(hr4Body.error)).toBe(true);
      expect(hr4Body.error.length).toBeGreaterThan(0);

      // 2) tRPC v11 + Zod v4 (.input + .output) -> BOTH @trpc/server AND zod stripped 100%!
      const trpcSrc = `
        import { initTRPC } from "@trpc/server";
        import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
        import { z } from "zod";

        const t = initTRPC.create();
        const GreetIn = z.object({ name: z.string().min(1) });
        const GreetOut = z.object({ greeting: z.string() });

        const appRouter = t.router({
          greet: t.procedure
            .input(GreetIn)
            .output(GreetOut)
            .query(({ input }) => ({ greeting: "Hello " + input.name })),
        });

        export function handle(req: Request) {
          return fetchRequestHandler({
            endpoint: "/trpc",
            req,
            router: appRouter,
            createContext: () => ({}),
          });
        }
      `;
      const trpcEntry = join(dir, "trpc-zod.ts");
      const trpcOut = join(dir, "trpc-zod.mjs");
      await writeFile(trpcEntry, trpcSrc, "utf8");
      if (isPostBundleOracle()) {
        const trpcNat = join(dir, "trpc-zod.nat.mjs");
        await esbuild.build({
          entryPoints: [trpcEntry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          sourcemap: true,
          outfile: trpcNat,
          nodePaths: [schemaNodeModules, trpcNodeModules, join(process.cwd(), "node_modules")],
        });
        const opt = await compileNativeBundleWithOracle(await readFile(trpcNat, "utf8"), {
          filePath: trpcNat,
          sourceMap: await readFile(`${trpcNat}.map`, "utf8"),
          minify: true,
        });
        await writeFile(trpcOut, opt.code, "utf8");
      } else {
        await esbuild.build({
          entryPoints: [trpcEntry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          outfile: trpcOut,
          nodePaths: [schemaNodeModules, trpcNodeModules, join(process.cwd(), "node_modules")],
          plugins: [
            alloykitEsbuild(),
          ],
        });
      }
      const trpcCode = await readFile(trpcOut, "utf8");
      if (shouldAssertOptimized("trpc")) {
        expect(trpcCode).not.toContain("ZodObject");
        expect(trpcCode).not.toContain("initTRPC");
        expect(trpcCode).not.toContain("new Function");
      }

      const tMod = (await import(pathToFileURL(trpcOut).href)) as { handle: (r: Request) => Promise<Response> };
      const tr1 = await tMod.handle(new Request("http://localhost/trpc/greet?input=" + encodeURIComponent(JSON.stringify({ name: "Leo" }))));
      expect(tr1.status).toBe(200);
      expect(await tr1.json()).toEqual({ result: { data: { greeting: "Hello Leo" } } });
      const tr2 = await tMod.handle(new Request("http://localhost/trpc/greet?input=" + encodeURIComponent(JSON.stringify({ name: "" }))));
      expect(tr2.status).toBe(400);

      // 3) 3-Way Fusion: Hono ⋈ sValidator ⋈ Effect v4 Schema.toStandardSchemaV1 strips hono, @hono/standard-validator, AND effect 100%!
      const effHonoSrc = `
        import { Hono } from "hono";
        import { sValidator } from "@hono/standard-validator";
        import { Schema } from "effect";

        const ItemStd = Schema.toStandardSchemaV1(
          Schema.Struct({ sku: Schema.String, qty: Schema.Number }),
        );
        const BracketStd = Schema.toStandardSchemaV1(
          Schema.Struct({ "a]b": Schema.Number, 'a"b]c': Schema.String }),
        );
        export function checkBracketStd(v: unknown) {
          return BracketStd["~standard"].validate(v);
        }
        const app = new Hono();
        app.post("/items", sValidator("json", ItemStd), (c) => {
          const item = c.req.valid("json");
          return c.json({ ok: true, sku: item.sku, qty: item.qty }, 201);
        });
        export default app;
      `;
      const effEntry = join(dir, "hono-effect-std.ts");
      const effOut = join(dir, "hono-effect-std.mjs");
      await writeFile(effEntry, effHonoSrc, "utf8");
      if (isPostBundleOracle()) {
        const effNat = join(dir, "hono-effect-std.nat.mjs");
        await esbuild.build({
          entryPoints: [effEntry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          sourcemap: true,
          outfile: effNat,
          nodePaths: [join(process.cwd(), "node_modules")],
        });
        const opt = await compileNativeBundleWithOracle(await readFile(effNat, "utf8"), {
          filePath: effNat,
          sourceMap: await readFile(`${effNat}.map`, "utf8"),
          minify: true,
        });
        await writeFile(effOut, opt.code, "utf8");
      } else {
        await esbuild.build({
          entryPoints: [effEntry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          outfile: effOut,
          nodePaths: [join(process.cwd(), "node_modules")],
          plugins: [
            alloykitEsbuild(),
          ],
        });
      }
      const effCode = await readFile(effOut, "utf8");
      const effNoComments = effCode.replace(/^\s*\/\/.*$/gm, "");
      assertHonoStrippedAndSafe(effNoComments);
      if (shouldAssertOptimized("effect")) {
        expect(effNoComments).not.toContain("node_modules/effect");
      }
      expect(effNoComments).not.toContain("@hono/standard-validator");
      const effMod = (await import(pathToFileURL(effOut).href)) as {
        default: { fetch: (r: Request) => Promise<Response> | Response };
        checkBracketStd: (v: unknown) => { issues?: Array<{ path?: Array<PropertyKey> }> };
      };
      const effApp = effMod.default;
      // Audit #4 A4-2 regression: quoted keys containing "]" & escaped quotes in _parseStdPath!
      expect(effMod.checkBracketStd({ "a]b": "bad", 'a"b]c': "ok" }).issues?.[0]?.path).toEqual(["a]b"]);
      expect(effMod.checkBracketStd({ "a]b": 1, 'a"b]c': 99 }).issues?.[0]?.path).toEqual(['a"b]c']);
      const er1 = await effApp.fetch(new Request("http://localhost/items", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ sku: "bolt", qty: 4 }),
      }));
      expect(er1.status).toBe(201);
      expect(await er1.json()).toEqual({ ok: true, sku: "bolt", qty: 4 });
      const er2 = await effApp.fetch(new Request("http://localhost/items", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ sku: 123, qty: "bad" }),
      }));
      expect(er2.status).toBe(400);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Pre-staging const/branch fold (Flambda phase ordering): dead feature-flagged dynamic Hono route folds BEFORE @alloykit/hono, unlocking 100% hono stripping", async () => {
    const src = `
      import { Hono } from "hono";

      const ENABLE_DEBUG_ADMIN = false;
      const app = new Hono();
      app.get("/health", (c) => c.json({ ok: true }));
      if (ENABLE_DEBUG_ADMIN) {
        const dynamicPath = "/" + Math.random().toString(36);
        app.get(dynamicPath, (c) => c.text("debug"));
      }

      export default app;
    `;
    const pair = await buildHonoPair(src);
    try {
      // Without pre-staging fold, dynamicPath would disqualify Hono AOT!
      // With pre-staging fold, the dead branch vanishes first -> hono stripped 100%!
      if (shouldAssertOptimized("ts-full")) {
        expect(pair.compiledCode).not.toContain("hono-base");
      }
      const nRes = await pair.nativeApp.fetch(new Request("http://localhost/health"));
      const cRes = await pair.compiledApp.fetch(new Request("http://localhost/health"));
      expect(cRes.status).toBe(nRes.status);
      expect(await cRes.json()).toEqual(await nRes.json());
    } finally {
      await pair.cleanup();
    }
  });

  test("Formal Audit #7 D7-11: _HonoCtx bodyCache allows middleware + handler to both await c.req.json() without ERR_BODY_ALREADY_USED", async () => {
    const src = `
      import { Hono } from "hono";

      const app = new Hono();
      app.use("*", async (c, next) => {
        if (c.req.method === "POST") {
          const preview = await c.req.json();
          c.set("seen", preview.ok);
        }
        await next();
      });
      app.post("/double-json", async (c) => {
        const body = await c.req.json();
        return c.json({ ok: body.ok, seen: c.get("seen") });
      });
      export default app;
    `;
    const pair = await buildHonoPair(src);
    try {
      const mkReq = () =>
        new Request("http://localhost/double-json", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ ok: 1 }),
        });
      const nRes = await pair.nativeApp.fetch(mkReq());
      const cRes = await pair.compiledApp.fetch(mkReq());
      expect(cRes.status).toBe(200);
      expect(cRes.status).toBe(nRes.status);
      expect(await cRes.json()).toEqual(await nRes.json());
    } finally {
      await pair.cleanup();
    }
  });

  test("Formal Audit #9 A9-2: c.json() with undefined, function, Symbol, or { toJSON() { return undefined } } matches native Hono v5 TypeError parity across all runtimes", async () => {
    const src = `
      import { Hono } from "hono";

      const app = new Hono();
      app.onError((err, c) => c.json({ err: err.name + ":" + err.message }, 400));
      app.get("/undef", (c) => c.json(undefined as any));
      app.get("/fn", (c) => c.json((() => {}) as any));
      app.get("/sym", (c) => c.json(Symbol("s") as any));
      app.get("/tojson-undef", (c) => c.json({ toJSON() { return undefined; } } as any));
      app.get("/status-fn", (c) => c.json((() => {}) as any, 201));
      app.get("/ok", (c) => c.json({ ok: true }));
      export default app;
    `;
    const pair = await buildHonoPair(src);
    try {
      for (const path of ["/undef", "/fn", "/sym", "/tojson-undef", "/status-fn", "/ok"]) {
        const nRes = await pair.nativeApp.fetch(new Request(`http://localhost${path}`));
        const cRes = await pair.compiledApp.fetch(new Request(`http://localhost${path}`));
        expect(cRes.status).toBe(nRes.status);
        expect(await cRes.text()).toBe(await nRes.text());
        expect(cRes.headers.get("content-type")).toBe(nRes.headers.get("content-type"));
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Chained single-return factory sub-routers + sub-app .onError + Sentry.withSentry(opts, app) inside createApp() strip hono 100%", async () => {
    const src = `
      import { Hono } from "hono";
      const Sentry = {
        withSentry(_opts: any, handler: { fetch: (r: Request, e?: any, c?: any) => any }) {
          return { fetch: (req: Request, env?: any, ctx?: any) => handler.fetch(req, env, ctx) };
        },
      };
      function createLeafRoutes() {
        return new Hono()
          .get("/items", (c) => c.json({ list: true }))
          .post("/items", (c) => c.json({ created: true }, 201))
          .get("/boom", () => { throw new Error("leaf-err"); });
      }
      function createSubApp() {
        return new Hono()
          .onError((err, c) => c.text("sub:" + err.message, 500))
          .use("/items", async (c, next) => { c.header("x-sub", "yes"); await next(); })
          .route("/", createLeafRoutes());
      }
      function createApp(opts = {}) {
        const app = new Hono();
        const sub = createSubApp();
        app.route("/v1", sub);
        app.route("/v2", sub);
        return Sentry.withSentry(opts, app);
      }
      export default { fetch: (req: Request) => createApp().fetch(req) };
    `;
    const pair = await buildHonoPair(src);
    try {
      expect(pair.compiledCode).not.toContain("SmartRouter");
      for (const [method, path] of [
        ["GET", "/v1/items"],
        ["POST", "/v2/items"],
        ["GET", "/v1/boom"],
        ["GET", "/v2/boom"],
        ["GET", "/missing"],
      ] as const) {
        const nRes = await pair.nativeApp.fetch(new Request(`http://localhost${path}`, { method }));
        const cRes = await pair.compiledApp.fetch(new Request(`http://localhost${path}`, { method }));
        expect(cRes.status).toBe(nRes.status);
        expect(cRes.headers.get("x-sub")).toBe(nRes.headers.get("x-sub"));
        expect(await cRes.text()).toBe(await nRes.text());
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Multi-file default-exported sub-app aliases (var posts_default = app) & inline route(new Hono()) strip hono 100%", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-hono-subalias-"));
    try {
      await writeFile(
        join(dir, "posts.ts"),
        `
        import { Hono } from "hono";
        const app = new Hono();
        app.get("/", (c) => c.json({ posts: ["a", "b"] }));
        app.get("/:slug", (c) => c.json({ slug: c.req.param("slug") }));
        export default app;
        `,
        "utf8",
      );
      await writeFile(
        join(dir, "entry.ts"),
        `
        import { Hono } from "hono";
        import posts from "./posts.ts";
        const app = new Hono();
        app.route("/posts", posts);
        app.route("/meta", new Hono().get("/ping", (c) => c.text("pong")));
        export default app;
        `,
        "utf8",
      );
      const natOut = join(dir, "nat.mjs");
      const cmpOut = join(dir, "cmp.mjs");
      await esbuild.build({
        entryPoints: [join(dir, "entry.ts")],
        bundle: true,
        format: "esm",
        platform: "neutral",
        sourcemap: true,
        outfile: natOut,
        nodePaths: [join(process.cwd(), "node_modules")],
      });
      const opt = await compileNativeBundleWithOracle(await readFile(natOut, "utf8"), {
        filePath: natOut,
        sourceMap: await readFile(`${natOut}.map`, "utf8"),
        minify: true,
      });
      await writeFile(cmpOut, opt.code, "utf8");
      assertHonoStrippedAndSafe(opt.code);
      const natMod = (await import(pathToFileURL(natOut).href)) as { default: { fetch: (r: Request) => Promise<Response> | Response } };
      const cmpMod = (await import(pathToFileURL(cmpOut).href)) as { default: { fetch: (r: Request) => Promise<Response> | Response } };
      for (const path of ["/posts", "/posts/hello-world", "/meta/ping", "/missing"]) {
        const nRes = await natMod.default.fetch(new Request(`http://localhost${path}`));
        const cRes = await cmpMod.default.fetch(new Request(`http://localhost${path}`));
        expect(cRes.status).toBe(nRes.status);
        expect(await cRes.text()).toBe(await nRes.text());
      }
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Adversarial c.json() toJSON getters, Proxy traps, and status/header paths match native Hono v5 across both scalar fast routes and full-ctx middleware routes on workerd, node, and bun", async () => {
    const makeAppSource = (mode: "scalar" | "full_ctx" | "full_ctx_destructured") => `
      import { Hono } from "hono";

      function buildPayload(kind: string) {
        switch (kind) {
          case "getter-count": {
            let reads = 0;
            return { get toJSON() { const n = ++reads; return () => ({ n }); } };
          }
          case "getter-throw-second": {
            let reads = 0;
            return { get toJSON() { if (++reads > 1) throw new Error("double-read"); return () => ({ single: true, reads }); } };
          }
          case "getter-non-callable": {
            let reads = 0;
            return { a: 7, get toJSON() { reads++; return 42 as any; }, get reads() { return reads; } };
          }
          case "getter-throws": {
            return { get toJSON(): any { throw new Error("getter-boom"); } };
          }
          case "tojson-undef": {
            let calls = 0;
            return { toJSON() { calls++; return undefined; } };
          }
          case "tojson-key-root": {
            const obj = { toJSON(k: string) { return { k, isSelf: this === obj }; } };
            return obj;
          }
          case "tojson-key-nested": {
            const inner = { toJSON(k: string) { return { k, isInner: this === inner }; } };
            return { child: inner };
          }
          case "proxy-throw-has": {
            return new Proxy({ ok: 1, b: "two" }, {
              has() { throw new Error("Proxy has trap must never run"); },
            });
          }
          case "proxy-trap-trace": {
            const trace: string[] = [];
            const p = new Proxy({ x: 10 }, {
              has(t, k) { trace.push("has:" + String(k)); return Reflect.has(t, k); },
              get(t, k, r) { trace.push("get:" + String(k)); return Reflect.get(t, k, r); },
              ownKeys(t) { trace.push("ownKeys"); return Reflect.ownKeys(t); },
              getOwnPropertyDescriptor(t, k) { trace.push("gopd:" + String(k)); return Reflect.getOwnPropertyDescriptor(t, k); },
            });
            return { payload: p, trace };
          }
          case "proto-tojson": {
            const proto = { toJSON(this: any) { return { fromProto: this.v }; } };
            const inst = Object.create(proto);
            inst.v = 99;
            return inst;
          }
          case "date":
            return new Date("2026-01-02T03:04:05.000Z");
          case "bigint":
            return { big: 1n } as any;
          case "neg-zero":
            return -0;
          case "null-prim":
            return null;
          default:
            return { unknown: kind };
        }
      }

      const app = new Hono();
      ${mode !== "scalar" ? `app.use("*", async (c, next) => {
        if (c.req.header("x-pre-hdr") === "1") c.header("x-from-mw", "mw");
        if (c.req.header("x-pre-st") === "1") c.status(202);
        await next();
      });` : ""}
      app.get("/case/:kind", (c) => {
        const p = buildPayload(c.req.param("kind"));
        ${mode === "full_ctx_destructured" ? "const { json } = c; return json(p);" : "return c.json(p);"}
      });
      app.get("/status/:kind", (c) => {
        const p = buildPayload(c.req.param("kind"));
        ${mode === "full_ctx_destructured" ? "const { json } = c; return json(p, 201);" : "return c.json(p, 201);"}
      });
      app.get("/custom/:kind", (c) => {
        const p = buildPayload(c.req.param("kind"));
        ${mode === "full_ctx_destructured" ? 'const { json } = c; return json(p, 201, { "x-extra": "yes" });' : 'return c.json(p, 201, { "x-extra": "yes" });'}
      });
      export default app;
    `;

    const cases = [
      "getter-count",
      "getter-throw-second",
      "getter-non-callable",
      "getter-throws",
      "tojson-undef",
      "tojson-key-root",
      "tojson-key-nested",
      "proxy-throw-has",
      "proxy-trap-trace",
      "proto-tojson",
      "date",
      "bigint",
      "neg-zero",
      "null-prim",
    ];

    const dir = await mkdtemp(join(tmpdir(), "alloykit-hono-tojson14-"));
    try {
      for (const mode of ["scalar", "full_ctx", "full_ctx_destructured"] as const) {
        const entry = join(dir, `${mode}.ts`);
        const natOut = join(dir, `${mode}.nat.mjs`);
        await writeFile(entry, makeAppSource(mode), "utf8");
        await esbuild.build({
          entryPoints: [entry],
          bundle: true,
          format: "esm",
          platform: "neutral",
          mainFields: ["module", "main"],
          sourcemap: true,
          outfile: natOut,
          nodePaths: [join(REPO_ROOT, "node_modules")],
        });
        const natCode = await readFile(natOut, "utf8");
        const natMap = await readFile(`${natOut}.map`, "utf8");
        const natMod = await import(pathToFileURL(natOut).href);

        for (const target of ["cloudflare-workerd-v8", "nodejs-node-v8", "oven-bun-jsc"] as const) {
          for (const optimize of ["balanced", "speed"] as const) {
            const opt = await compileNativeBundleWithOracle(natCode, {
              filePath: natOut,
              sourceMap: natMap,
              target,
              optimize,
              minify: true,
            });
            expect(opt.code).not.toContain("SmartRouter");
            expect(opt.code).not.toContain('"toJSON"in');
            expect(opt.code).not.toContain(".toJSON");
            const cmpOut = join(dir, `${mode}-${target}-${optimize}.mjs`);
            await writeFile(cmpOut, opt.code, "utf8");
            const cmpMod = await import(pathToFileURL(cmpOut).href);

            for (const kind of cases) {
              for (const prefix of ["/case", "/status", "/custom"]) {
                for (const hdrs of [{}, { "x-pre-hdr": "1", "x-pre-st": "1" }]) {
                  if (mode === "scalar" && Object.keys(hdrs).length > 0) continue;
                  const req1 = new Request(`http://localhost${prefix}/${kind}`, { headers: hdrs });
                  const req2 = new Request(`http://localhost${prefix}/${kind}`, { headers: hdrs });
                  const [nSnap, cSnap] = await Promise.all([
                    Promise.resolve(natMod.default.fetch(req1)).then(snap),
                    Promise.resolve(cmpMod.default.fetch(req2)).then(snap),
                  ]);
                  expect(cSnap.status).toBe(nSnap.status);
                  expect(cSnap.body).toBe(nSnap.body);
                  expect(cSnap.headers["content-type"]).toBe(nSnap.headers["content-type"]);
                  expect(cSnap.headers["x-extra"]).toBe(nSnap.headers["x-extra"]);
                  expect(cSnap.headers["x-from-mw"]).toBe(nSnap.headers["x-from-mw"]);
                }
              }
            }
          }
        }
      }
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
