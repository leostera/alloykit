/**
 * Differential oracle tests for @alloykit/trpc against native @trpc/server v11.
 *
 * Compares native `@trpc/server` (`fetchRequestHandler` & `createCallerFactory`)
 * against `@alloykit/trpc` compiled bundles built with esbuild across:
 *   - Queries, mutations, HEAD, wrong HTTP methods (405 + Allow), missing content-type (415)
 *   - Nested routers, inline router records, mergeRouters, destructured t helpers
 *   - Middleware chains (t.middleware, derived procedures, interleaved .use/.input/.use/.output,
 *     context augmentation, post-next() observation, auth short-circuiting)
 *   - Batching (?batch=1 GET & POST, 200 / 207 / uniform error status, resHeaders, batching disabled)
 *   - TRPCError status & JSON-RPC code mapping (400, 401, 403, 404, 409, 422, 429, 500)
 *   - createCallerFactory(router)(ctx)
 *   - 100% @trpc/server stripping + zero eval/new Function
 *   - Graceful onUnsupported: "fallback" for subscriptions, superjson transformers, dynamic routers
 */

import { describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { runAlloyKitAdapters, type AlloyKitDiagnostic } from "../packages/alloykit-core/src/index.ts";
import { AlloyTrpcUnsupportedError, trpcAdapter } from "../packages/alloykit-trpc/src/index.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const TRPC_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-trpc/src/runtime.ts");
const UPSTREAM_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/trpc/node_modules");
const ROOT_NODE_MODULES = resolve(REPO_ROOT, "node_modules");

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

function makeTrpcEsbuildPlugin(
  onUnsupported: "fallback" | "warn" | "error",
  diagnostics: AlloyKitDiagnostic[],
): esbuild.Plugin {
  const adapters = [trpcAdapter({ runtimeModule: "@alloykit/trpc/runtime" })];
  return {
    name: "alloykit-trpc-test",
    setup(build) {
      build.onLoad({ filter: /\.(ts|tsx|mts|js|mjs)$/ }, async (args) => {
        if (args.path.includes("node_modules") || args.path === TRPC_RUNTIME) return null;
        const source = await readFile(args.path, "utf8");
        const transformed = await runAlloyKitAdapters(source, args.path, adapters, {
          onUnsupported,
          onDiagnostic: (d) => diagnostics.push(d),
        });
        if (transformed === null) return null;
        const loader = args.path.endsWith(".ts") || args.path.endsWith(".mts") ? "ts" : "js";
        return { contents: transformed, loader };
      });
    },
  };
}

async function buildTrpcPair(
  src: string,
  onUnsupported: "fallback" | "warn" | "error" = "error",
  silent = false,
) {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-trpc-"));
  const entry = join(dir, "app.ts");
  await writeFile(entry, src);
  const diagnostics: AlloyKitDiagnostic[] = [];

  const common: esbuild.BuildOptions = {
    entryPoints: [entry],
    bundle: true,
    format: "esm",
    platform: "neutral",
    mainFields: ["module", "main"],
    nodePaths: [UPSTREAM_NODE_MODULES, ROOT_NODE_MODULES],
    write: false,
    ...(silent ? { logLevel: "silent" } : {}),
  };

  try {
    const [nativeRes, compiledRes] = await Promise.all([
      esbuild.build(common),
      esbuild.build({
        ...common,
        alias: {
          "@alloykit/trpc/runtime": TRPC_RUNTIME,
        },
        plugins: [makeTrpcEsbuildPlugin(onUnsupported, diagnostics)],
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
      nativeMod,
      compiledMod,
      diagnostics,
      cleanup: () => rm(dir, { recursive: true, force: true }),
    };
  } catch (err) {
    await rm(dir, { recursive: true, force: true });
    throw err;
  }
}

function assertTrpcStrippedAndSafe(code: string) {
  expect(code).not.toMatch(/\beval\s*\(/);
  expect(code).not.toMatch(/\bnew\s+Function\b/);
  expect(code).not.toContain("initTRPC");
  expect(code).not.toContain("fetchRequestHandler");
  expect(code).not.toContain("createCallerFactory");
  expect(code).not.toContain("resolveResponse");
  expect(code).not.toContain("@trpc/server");
}

describe("@alloykit/trpc differential oracle", () => {
  test("Queries, mutations, nested routers, mergeRouters, HEAD, wrong method (405), 415, 404, 400, 500, and type-only export", async () => {
    const src = `
      import { initTRPC, TRPCError } from "@trpc/server";
      import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
      import { z } from "zod";

      const t = initTRPC.context<{ reqId?: string; user?: string }>().create({ isDev: false });

      function requireNonEmpty(label: string) {
        if (!label) throw new TRPCError({ code: "BAD_REQUEST", message: "empty label" });
      }

      const mathRouter = t.router({
        add: t.procedure
          .input(z.object({ a: z.number(), b: z.number() }))
          .mutation(({ input }) => ({ sum: input.a + input.b })),
        double: t.procedure
          .input((raw: unknown) => {
            if (typeof raw !== "number") throw new Error("expected number");
            return raw;
          })
          .query(({ input }) => input * 2),
      });

      const extraRouter = t.router({
        info: t.procedure.query(({ ctx }) => ({ reqId: ctx.reqId ?? null })),
        nested: {
          deep: t.procedure
            .input(z.object({ a: z.string() }))
            .input(z.object({ b: z.number() }))
            .query(({ input }) => ({ label: input.a, count: input.b })),
        },
      });

      const mergedRouter = t.mergeRouters(mathRouter, extraRouter);

      const appRouter = t.router({
        ping: t.procedure.query(() => "pong"),
        check: t.procedure
          .input(z.object({ label: z.string() }))
          .query(({ input }) => {
            requireNonEmpty(input.label);
            return { ok: true, label: input.label };
          }),
        plainCrash: t.procedure.query(() => {
          throw new Error("unexpected failure");
        }),
        api: mergedRouter,
      });

      export type AppRouter = typeof appRouter;

      export default {
        fetch(req: Request) {
          return fetchRequestHandler({
            endpoint: "/trpc",
            req,
            router: appRouter,
            createContext: ({ req, resHeaders }) => {
              resHeaders.set("x-trpc-ctx", "yes");
              return {
                reqId: req.headers.get("x-req-id") ?? undefined,
                user: req.headers.get("x-user") ?? undefined,
              };
            },
          });
        },
      };
    `;

    const pair = await buildTrpcPair(src);
    try {
      assertTrpcStrippedAndSafe(pair.compiledCode);

      const reqs: Request[] = [
        new Request("http://localhost/trpc/ping"),
        new Request("http://localhost/trpc/ping", { method: "HEAD" }),
        new Request("http://localhost/trpc/ping", { method: "POST" }),
        new Request("http://localhost/trpc/ping", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: "{}",
        }),
        new Request("http://localhost/trpc/api.add", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ a: 19, b: 23 }),
        }),
        new Request("http://localhost/trpc/api.add?input=" + encodeURIComponent(JSON.stringify({ a: 1, b: 2 }))),
        new Request("http://localhost/trpc/api.double?input=" + encodeURIComponent(JSON.stringify(21))),
        new Request("http://localhost/trpc/api.double?input=" + encodeURIComponent(JSON.stringify("bad"))),
        new Request("http://localhost/trpc/api.info", { headers: { "x-req-id": "req-99" } }),
        new Request(
          "http://localhost/trpc/api.nested.deep?input=" +
            encodeURIComponent(JSON.stringify({ a: "widgets", b: 5 })),
        ),
        new Request(
          "http://localhost/trpc/check?input=" + encodeURIComponent(JSON.stringify({ label: "" })),
        ),
        new Request(
          "http://localhost/trpc/check?input=" + encodeURIComponent(JSON.stringify({ label: "ok" })),
        ),
        new Request("http://localhost/trpc/check?input=not-json"),
        new Request("http://localhost/trpc/api.add", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: "{not-json",
        }),
        new Request("http://localhost/trpc/plainCrash"),
        new Request("http://localhost/trpc/does.not.exist"),
        new Request("http://localhost/trpc/"),
      ];

      for (const req of reqs) {
        const [nRes, cRes] = await Promise.all([
          pair.nativeMod.default.fetch(req.clone()),
          pair.compiledMod.default.fetch(req.clone()),
        ]);
        expect(await snap(cRes)).toEqual(await snap(nRes));
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Middleware chains, context augmentation, interleaved .use/.input/.use/.output, post-next() hooks, and TRPCError status codes", async () => {
    const src = `
      import { initTRPC, TRPCError } from "@trpc/server";
      import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
      import { z } from "zod";

      const t = initTRPC.context<{ token?: string; trace: string[] }>().create({ isDev: false });
      const { router, procedure, middleware } = t;

      const traceMw = middleware(async ({ ctx, path, type, next }) => {
        const res = await next({
          ctx: { trace: [...ctx.trace, "before:" + path + ":" + type] },
        });
        return res;
      });

      const authMw = middleware(async ({ ctx, next }) => {
        if (!ctx.token) {
          throw new TRPCError({ code: "UNAUTHORIZED", message: "missing token" });
        }
        if (ctx.token === "banned") {
          throw new TRPCError({ code: "FORBIDDEN", message: "user banned" });
        }
        return next({
          ctx: { userId: "u-" + ctx.token, role: ctx.token === "root" ? "admin" : "member" },
        });
      });

      const authedProcedure = procedure.use(traceMw).use(authMw);

      const postInputMw = async ({ ctx, input, next }: any) => {
        return next({ ctx: { seenInput: input, roleTag: ctx.role + "-tag" } });
      };

      const appRouter = router({
        profile: authedProcedure.query(({ ctx }) => ({
          userId: ctx.userId,
          role: ctx.role,
          trace: ctx.trace,
        })),
        compute: authedProcedure
          .input(z.object({ n: z.number().int().positive() }))
          .use(postInputMw)
          .output(z.object({ result: z.number(), roleTag: z.string(), seenInput: z.object({ n: z.number() }) }))
          .query(({ ctx, input }) => ({
            result: input.n * 10,
            roleTag: (ctx as any).roleTag,
            seenInput: (ctx as any).seenInput,
          })),
        badOutput: procedure
          .output(z.object({ ok: z.boolean() }))
          .query(() => ({ ok: "invalid" }) as any),
        throwCode: procedure
          .input(z.object({ code: z.string() }))
          .query(({ input }) => {
            throw new TRPCError({ code: input.code as any, message: "err:" + input.code });
          }),
      });

      export default {
        fetch(req: Request) {
          return fetchRequestHandler({
            endpoint: "/api/trpc",
            req,
            router: appRouter,
            createContext: ({ req }) => ({
              token: req.headers.get("x-token") ?? undefined,
              trace: [],
            }),
          });
        },
      };
    `;

    const pair = await buildTrpcPair(src);
    try {
      assertTrpcStrippedAndSafe(pair.compiledCode);

      const codes = [
        "BAD_REQUEST",
        "UNAUTHORIZED",
        "FORBIDDEN",
        "NOT_FOUND",
        "CONFLICT",
        "UNPROCESSABLE_CONTENT",
        "TOO_MANY_REQUESTS",
        "INTERNAL_SERVER_ERROR",
      ];

      const reqs: Request[] = [
        new Request("http://localhost/api/trpc/profile"),
        new Request("http://localhost/api/trpc/profile", { headers: { "x-token": "banned" } }),
        new Request("http://localhost/api/trpc/profile", { headers: { "x-token": "alice" } }),
        new Request(
          "http://localhost/api/trpc/compute?input=" + encodeURIComponent(JSON.stringify({ n: 7 })),
          { headers: { "x-token": "root" } },
        ),
        // Auth short-circuits BEFORE input validation even when input is invalid!
        new Request(
          "http://localhost/api/trpc/compute?input=" + encodeURIComponent(JSON.stringify({ n: -5 })),
        ),
        // Valid auth, invalid input -> 400
        new Request(
          "http://localhost/api/trpc/compute?input=" + encodeURIComponent(JSON.stringify({ n: -5 })),
          { headers: { "x-token": "root" } },
        ),
        new Request("http://localhost/api/trpc/badOutput"),
        ...codes.map(
          (code) =>
            new Request(
              "http://localhost/api/trpc/throwCode?input=" +
                encodeURIComponent(JSON.stringify({ code })),
            ),
        ),
      ];

      for (const req of reqs) {
        const [nRes, cRes] = await Promise.all([
          pair.nativeMod.default.fetch(req.clone()),
          pair.compiledMod.default.fetch(req.clone()),
        ]);
        expect(await snap(cRes)).toEqual(await snap(nRes));
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Batching (?batch=1) GET & POST: all ok (200), mixed ok+err (207), uniform err (401), distinct errs (207), and batching disabled", async () => {
    const src = `
      import { initTRPC, TRPCError } from "@trpc/server";
      import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
      import { z } from "zod";

      const t = initTRPC.context<{ authed: boolean }>().create({ isDev: false });

      const secret = t.procedure.use(({ ctx, next }) => {
        if (!ctx.authed) throw new TRPCError({ code: "UNAUTHORIZED", message: "nope" });
        return next({ ctx: { clearance: 5 } });
      });

      const appRouter = t.router({
        ping: t.procedure.query(() => "pong"),
        echo: t.procedure.input(z.object({ msg: z.string() })).query(({ input }) => input.msg),
        secret: secret.query(({ ctx }) => ({ clearance: ctx.clearance })),
        inc: t.procedure.input(z.object({ n: z.number() })).mutation(({ input }) => input.n + 1),
      });

      export default {
        fetch(req: Request) {
          const disableBatch = req.headers.get("x-no-batch") === "1";
          return fetchRequestHandler({
            endpoint: "/trpc",
            req,
            router: appRouter,
            batching: { enabled: !disableBatch },
            createContext: ({ req, resHeaders }) => {
              resHeaders.set("x-batch-test", "ok");
              return { authed: req.headers.get("authorization") === "Bearer ok" };
            },
          });
        },
      };
    `;

    const pair = await buildTrpcPair(src);
    try {
      assertTrpcStrippedAndSafe(pair.compiledCode);

      const reqs: Request[] = [
        // Batch GET all ok -> 200
        new Request(
          "http://localhost/trpc/ping,echo,secret?batch=1&input=" +
            encodeURIComponent(JSON.stringify({ "1": { msg: "hi" } })),
          { headers: { authorization: "Bearer ok" } },
        ),
        // Batch GET mixed ok + 401 -> 207
        new Request(
          "http://localhost/trpc/ping,secret?batch=1",
        ),
        // Batch GET uniform 401 + 401 -> 401
        new Request(
          "http://localhost/trpc/secret,secret?batch=1",
        ),
        // Batch GET 401 + 404 -> 207
        new Request(
          "http://localhost/trpc/secret,missing?batch=1",
        ),
        // Batch POST mutations -> 200
        new Request("http://localhost/trpc/inc,inc?batch=1", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ "0": { n: 1 }, "1": { n: 41 } }),
        }),
        // Batching disabled -> 400
        new Request("http://localhost/trpc/ping,ping?batch=1", {
          headers: { "x-no-batch": "1" },
        }),
      ];

      for (const req of reqs) {
        const [nRes, cRes] = await Promise.all([
          pair.nativeMod.default.fetch(req.clone()),
          pair.compiledMod.default.fetch(req.clone()),
        ]);
        expect(await snap(cRes)).toEqual(await snap(nRes));
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("createCallerFactory(router) differential parity across nested routes, middleware context, and TRPCError", async () => {
    const src = `
      import { initTRPC, TRPCError } from "@trpc/server";
      import { z } from "zod";

      const t = initTRPC.context<{ user?: string }>().create({ isDev: false });

      const authed = t.procedure.use(({ ctx, next }) => {
        if (!ctx.user) throw new TRPCError({ code: "UNAUTHORIZED", message: "login required" });
        return next({ ctx: { user: ctx.user, role: "editor" } });
      });

      const userRouter = t.router({
        me: authed.query(({ ctx }) => ({ user: ctx.user, role: ctx.role })),
        rename: authed
          .input(z.object({ name: z.string().min(2) }))
          .mutation(({ ctx, input }) => ({ old: ctx.user, next: input.name })),
      });

      const appRouter = t.router({
        health: t.procedure.query(() => ({ ok: true })),
        users: userRouter,
      });

      export const createCaller = t.createCallerFactory(appRouter);
    `;

    const pair = await buildTrpcPair(src);
    try {
      assertTrpcStrippedAndSafe(pair.compiledCode);

      const nAnon = pair.nativeMod.createCaller({});
      const cAnon = pair.compiledMod.createCaller({});
      const nAuth = pair.nativeMod.createCaller({ user: "leo" });
      const cAuth = pair.compiledMod.createCaller({ user: "leo" });

      expect(await cAnon.health()).toEqual(await nAnon.health());
      expect(await cAuth.users.me()).toEqual(await nAuth.users.me());
      expect(await cAuth.users.rename({ name: "leostera" })).toEqual(
        await nAuth.users.rename({ name: "leostera" }),
      );

      // Verify UNAUTHORIZED TRPCError parity
      let nErr: any;
      let cErr: any;
      try {
        await nAnon.users.me();
      } catch (e) {
        nErr = e;
      }
      try {
        await cAnon.users.me();
      } catch (e) {
        cErr = e;
      }
      expect(cErr).toBeDefined();
      expect(cErr.name).toBe(nErr.name);
      expect(cErr.code).toBe(nErr.code);
      expect(cErr.message).toBe(nErr.message);

      // Verify BAD_REQUEST validation error parity
      let nBad: any;
      let cBad: any;
      try {
        await nAuth.users.rename({ name: "x" });
      } catch (e) {
        nBad = e;
      }
      try {
        await cAuth.users.rename({ name: "x" });
      } catch (e) {
        cBad = e;
      }
      expect(cBad).toBeDefined();
      expect(cBad.code).toBe(nBad.code);
      expect(cBad.message).toBe(nBad.message);
    } finally {
      await pair.cleanup();
    }
  });

  test("Graceful onUnsupported: fallback for subscriptions, custom transformers (superjson), and dynamic routers", async () => {
    const unsupportedCases = [
      {
        name: "subscription",
        src: `
          import { initTRPC } from "@trpc/server";
          import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
          const t = initTRPC.create({ isDev: false });
          const appRouter = t.router({
            ping: t.procedure.query(() => "pong"),
            stream: t.procedure.subscription(async function* () { yield "tick"; }),
          });
          export default {
            fetch(req: Request) {
              return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter });
            },
          };
        `,
      },
      {
        name: "custom transformer",
        src: `
          import { initTRPC } from "@trpc/server";
          import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
          const customTransformer = {
            serialize: (v: unknown) => v,
            deserialize: (v: unknown) => v,
          };
          const t = initTRPC.create({ isDev: false, transformer: customTransformer });
          const appRouter = t.router({
            ping: t.procedure.query(() => "pong"),
          });
          export default {
            fetch(req: Request) {
              return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter });
            },
          };
        `,
      },
      {
        name: "dynamic router (computed key)",
        src: `
          import { initTRPC } from "@trpc/server";
          import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
          const t = initTRPC.create({ isDev: false });
          const dynKey = "ping";
          const appRouter = t.router({
            [dynKey]: t.procedure.query(() => "pong"),
          });
          export default {
            fetch(req: Request) {
              return fetchRequestHandler({ endpoint: "/trpc", req, router: appRouter });
            },
          };
        `,
      },
    ];

    for (const tc of unsupportedCases) {
      // 1. onUnsupported: "fallback" falls back cleanly and preserves exact behavior
      const pair = await buildTrpcPair(tc.src, "fallback");
      try {
        expect(pair.diagnostics.some((d) => d.kind === "fallback")).toBe(true);
        const req = new Request("http://localhost/trpc/ping");
        const [nRes, cRes] = await Promise.all([
          pair.nativeMod.default.fetch(req.clone()),
          pair.compiledMod.default.fetch(req.clone()),
        ]);
        expect(await snap(cRes)).toEqual(await snap(nRes));
      } finally {
        await pair.cleanup();
      }

      // 2. onUnsupported: "error" rejects with AlloyTrpcUnsupportedError
      let threw = false;
      try {
        await buildTrpcPair(tc.src, "error", true);
      } catch (err) {
        threw =
          err instanceof AlloyTrpcUnsupportedError ||
          String(err).includes("AlloyTrpcUnsupportedError") ||
          String(err).includes("Cannot statically compile tRPC module");
      }
      expect(threw).toBe(true);
    }
  });
});
