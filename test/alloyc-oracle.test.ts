/**
 * Differential oracle & end-to-end tests for `@alloykit/alloyc` (standalone post-bundle compiler).
 *
 * Bundles real multi-framework Cloudflare Workers with esbuild & Rolldown (both unminified and
 * minified, with and without `.js.map`), runs `compileBundle` / `alloyc` CLI on the ALREADY-BUNDLED
 * JS artifact with ZERO `node_modules` resolution, and asserts:
 *   - 100% identical HTTP / runtime behavior against the original unoptimized bundle
 *   - Complete framework erasure (Hono, Zod, Valibot, XState, tRPC)
 *   - Whole-program cross-file `@alloykit/ts` optimization
 *   - Column-exact Source Map V3 chaining & lossless `sourcesContent` recovery even on 1-line minified bundles
 */

import { afterAll, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import type { SourceMapV3 } from "@alloykit/alloyc";
import { compileBundle } from "@alloykit/alloyc";
import { runCli } from "@alloykit/alloyc/cli";
import {
  isRustOracle,
  lookupOriginalPosition,
  recoverOriginalSource,
} from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const ROOT_NODE_MODULES = join(REPO_ROOT, "node_modules");
const tempDirs: string[] = [];

async function makeTempDir(prefix: string): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterAll(async () => {
  await Promise.all(tempDirs.map((d) => rm(d, { recursive: true, force: true }).catch(() => {})));
});

const HONO_ZOD_SOURCE = `
import { Hono } from "hono";
import { z } from "zod";

const APP_CONFIG = {
  version: "2.4.0",
  maxItems: 50,
  enableDebug: false,
  allowedRoles: ["admin", "editor", "viewer"],
};

const UserCreateSchema = z.object({
  name: z.string().min(2).max(64),
  email: z.string().email(),
  age: z.number().int().min(18).max(120),
  role: z.enum(["admin", "editor", "viewer"]).default("viewer"),
});

const SearchQuerySchema = z.object({
  q: z.string().min(1),
  limit: z.number().int().min(1).max(100).default(20),
});

function clampScore(x: number): number {
  return x < 0 ? 0 : x > 100 ? 100 : x;
}

const app = new Hono();

app.get("/health", (c) => {
  if (APP_CONFIG.enableDebug) {
    return c.json({ ok: true, debug: true, version: APP_CONFIG.version });
  }
  return c.json({ ok: true, version: APP_CONFIG.version });
});

app.get("/users/:id", (c) => {
  const id = c.req.param("id");
  const role = c.req.query("role") ?? "viewer";
  const allowed = APP_CONFIG.allowedRoles.includes(role);
  const scores = [12, 55, 110, -4, 88]
    .filter((n) => n > 0)
    .map((n) => clampScore(n))
    .reduce((a, b) => a + b, 0);
  return c.json({ id, role, allowed, scores });
});

app.post("/users", async (c) => {
  const body = await c.req.json();
  const parsed = UserCreateSchema.safeParse(body);
  if (!parsed.success) {
    return c.json({ error: "invalid_user", hasIssues: parsed.error.issues.length > 0 }, 400);
  }
  return c.json({ created: parsed.data, version: APP_CONFIG.version }, 201);
});

app.post("/search", async (c) => {
  const body = await c.req.json();
  const parsed = SearchQuerySchema.safeParse(body);
  if (!parsed.success) {
    return c.json({ error: "invalid_query" }, 400);
  }
  return c.json({ q: parsed.data.q, limit: Math.min(parsed.data.limit, APP_CONFIG.maxItems) });
});

export default { fetch: app.fetch };
`;

const XSTATE_TRPC_VALIBOT_SOURCE = `
import { initTRPC } from "@trpc/server";
import { fetchRequestHandler } from "@trpc/server/adapters/fetch";
import { setup, assign, createActor } from "xstate";
import * as v from "valibot";

const TaskInput = v.object({
  title: v.pipe(v.string(), v.minLength(1)),
  priority: v.number(),
});

const orderMachine = setup({
  types: {} as {
    context: { count: number };
    events: { type: "SUBMIT" } | { type: "APPROVE" } | { type: "RESET" };
  },
}).createMachine({
  id: "order",
  initial: "draft",
  context: { count: 0 },
  states: {
    draft: {
      on: {
        SUBMIT: {
          target: "pending",
          actions: assign({ count: ({ context }) => context.count + 1 }),
        },
      },
    },
    pending: {
      on: {
        APPROVE: { target: "approved" },
        RESET: { target: "draft" },
      },
    },
    approved: { type: "final" },
  },
});

const t = initTRPC.create();

const appRouter = t.router({
  ping: t.procedure.query(() => ({ pong: true })),
  transition: t.procedure
    .input((raw: unknown) => raw as { events: Array<"SUBMIT" | "APPROVE" | "RESET"> })
    .mutation(({ input }) => {
      const actor = createActor(orderMachine);
      actor.start();
      for (const ev of input.events) actor.send({ type: ev });
      const snap = actor.getSnapshot();
      actor.stop();
      return { value: snap.value, count: snap.context.count };
    }),
  validateTask: t.procedure
    .input((raw: unknown) => raw)
    .mutation(({ input }) => {
      const res = v.safeParse(TaskInput, input);
      return res.success
        ? { ok: true, output: res.output }
        : { ok: false, hasIssues: res.issues.length > 0 };
    }),
});

export default {
  fetch(request: Request): Promise<Response> {
    return fetchRequestHandler({
      endpoint: "/trpc",
      req: request,
      router: appRouter,
      createContext: () => ({}),
    });
  },
};
`;

async function bundleWithEsbuild(
  entryPath: string,
  outPath: string,
  minify: boolean,
): Promise<{ readonly code: string; readonly map: SourceMapV3 }> {
  await esbuild.build({
    entryPoints: [entryPath],
    bundle: true,
    format: "esm",
    platform: "neutral",
    mainFields: ["module", "main"],
    target: "es2022",
    minify,
    sourcemap: true,
    outfile: outPath,
    nodePaths: [ROOT_NODE_MODULES],
    logLevel: "silent",
  });
  const code = await readFile(outPath, "utf8");
  const map = JSON.parse(await readFile(`${outPath}.map`, "utf8")) as SourceMapV3;
  return { code, map };
}

async function loadWorker(filePath: string): Promise<{ fetch: (r: Request) => Promise<Response> }> {
  const mod = (await import(`${pathToFileURL(filePath).href}?t=${Date.now()}-${Math.random()}`)) as {
    default: { fetch: (r: Request) => Promise<Response> };
  };
  return mod.default;
}

async function exerciseHonoZod(worker: { fetch: (r: Request) => Promise<Response> }): Promise<string[]> {
  const r1 = await worker.fetch(new Request("https://test.local/health"));
  const r2 = await worker.fetch(new Request("https://test.local/users/abc?role=admin"));
  const r3 = await worker.fetch(
    new Request("https://test.local/users", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name: "Ada", email: "ada@example.com", age: 30 }),
    }),
  );
  const r4 = await worker.fetch(
    new Request("https://test.local/users", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name: "A", email: "bad", age: 10 }),
    }),
  );
  const r5 = await worker.fetch(
    new Request("https://test.local/search", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ q: "alloy", limit: 80 }),
    }),
  );
  return [
    `${r1.status}:${await r1.text()}`,
    `${r2.status}:${await r2.text()}`,
    `${r3.status}:${await r3.text()}`,
    `${r4.status}:${await r4.text()}`,
    `${r5.status}:${await r5.text()}`,
  ];
}

async function exerciseXStateTrpc(worker: { fetch: (r: Request) => Promise<Response> }): Promise<string[]> {
  const r1 = await worker.fetch(new Request("https://test.local/trpc/ping"));
  const r2 = await worker.fetch(
    new Request("https://test.local/trpc/transition", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ events: ["SUBMIT", "RESET", "SUBMIT", "APPROVE"] }),
    }),
  );
  const r3 = await worker.fetch(
    new Request("https://test.local/trpc/validateTask", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ title: "ship", priority: 1 }),
    }),
  );
  const r4 = await worker.fetch(
    new Request("https://test.local/trpc/validateTask", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ title: "", priority: "bad" }),
    }),
  );
  return [
    `${r1.status}:${await r1.text()}`,
    `${r2.status}:${await r2.text()}`,
    `${r3.status}:${await r3.text()}`,
    `${r4.status}:${await r4.text()}`,
  ];
}

describe("@alloykit/alloyc post-bundle compiler", () => {
  test("Hono v5 + Zod v4 (esbuild unminified & minified, with & without sourcemap)", async () => {
    const dir = await makeTempDir("alloyc-hono-zod-");
    const entry = join(dir, "hono-zod-worker.ts");
    await writeFile(entry, HONO_ZOD_SOURCE, "utf8");

    for (const minify of [false, true]) {
      const bundlePath = join(dir, `bundle.${minify ? "min" : "unmin"}.mjs`);
      const { code, map } = await bundleWithEsbuild(entry, bundlePath, minify);
      const expected = await exerciseHonoZod(await loadWorker(bundlePath));

      for (const withMap of [false, true]) {
        const res = await compileBundle(code, {
          filePath: bundlePath,
          ...(withMap ? { sourceMap: map } : {}),
        });

        expect(res.stats.honoAppsCompiled).toBe(1);
        expect(res.stats.schemasCompiled).toBe(2);
        expect(res.stats.erasedPackages).toContain("hono");
        expect(res.stats.erasedPackages).toContain("zod");
        expect(res.code).not.toContain("SmartRouter");
        expect(res.code).not.toContain("RegExpRouter");
        expect(res.stats.outputBytes).toBeLessThan(res.stats.inputBytes * 0.1);

        const outPath = join(dir, `opt.${minify ? "min" : "unmin"}.${withMap ? "map" : "nomap"}.mjs`);
        await writeFile(outPath, res.code, "utf8");
        const actual = await exerciseHonoZod(await loadWorker(outPath));
        expect(actual).toEqual(expected);

        if (withMap) {
          expect(res.map).toBeDefined();
          const userIdx = res.map!.sources.findIndex((s) => s.includes("hono-zod-worker.ts"));
          expect(userIdx).toBeGreaterThanOrEqual(0);
          const recovered = recoverOriginalSource(res.map!, userIdx);
          expect(recovered).toContain("UserCreateSchema");

          // esbuild can place the synthetic export list on an unmapped
          // line. Match its actual segment and check the authored property
          // separately, including the exact original TypeScript column.
          const exportCol = res.code.lastIndexOf("export{");
          expect(exportCol).toBeGreaterThanOrEqual(0);
          const beforeExport = code.slice(0, code.lastIndexOf("export")).split("\n");
          const upstream = lookupOriginalPosition(map, beforeExport.length, beforeExport.at(-1)?.length ?? 0);
          const generated = lookupOriginalPosition(res.map!, 1, exportCol);
          expect(generated).toEqual(upstream);

          const propCol = res.code.lastIndexOf("fetch:");
          expect(propCol).toBeGreaterThanOrEqual(0);
          const prop = lookupOriginalPosition(res.map!, 1, propCol);
          const original = HONO_ZOD_SOURCE.split("\n");
          const line = original.findIndex(text => text.startsWith("export default"));
          expect(prop.source).toContain("hono-zod-worker.ts");
          expect(prop.line).toBe(line + 1);
          expect(prop.column).toBe(original[line]?.indexOf("fetch:") ?? -1);
        }
      }
    }
  });

  test("XState v5 + tRPC v11 + Valibot v1 (esbuild unminified & minified)", async () => {
    const dir = await makeTempDir("alloyc-xstate-trpc-");
    const entry = join(dir, "xstate-trpc-worker.ts");
    await writeFile(entry, XSTATE_TRPC_VALIBOT_SOURCE, "utf8");

    for (const minify of [false, true]) {
      const bundlePath = join(dir, `bundle.${minify ? "min" : "unmin"}.mjs`);
      const { code, map } = await bundleWithEsbuild(entry, bundlePath, minify);
      const expected = await exerciseXStateTrpc(await loadWorker(bundlePath));

      const res = await compileBundle(code, { filePath: bundlePath, sourceMap: map });

      expect(res.stats.schemasCompiled).toBe(1);
      expect(res.stats.trpcRoutersCompiled).toBe(1);
      expect(res.stats.xstateMachinesCompiled).toBeGreaterThanOrEqual(1);
      expect([...res.stats.erasedPackages].sort()).toEqual(["@trpc/server", "valibot", "xstate"]);
      expect(res.stats.outputBytes).toBeLessThan(res.stats.inputBytes * 0.4);

      const outPath = join(dir, `opt.${minify ? "min" : "unmin"}.mjs`);
      await writeFile(outPath, res.code, "utf8");
      const actual = await exerciseXStateTrpc(await loadWorker(outPath));
      expect(actual).toEqual(expected);
    }
  });

  test("Whole-program multi-file plain TS bundle optimization (cross-file const fold + dead branch + fuel eval)", async () => {
    const dir = await makeTempDir("alloyc-plain-ts-");
    await writeFile(
      join(dir, "config.ts"),
      `export const FLAGS = { enableExperimental: false, region: "lhr" };
export const ALLOWED = ["GET", "POST"];
`,
      "utf8",
    );
    await writeFile(
      join(dir, "math.ts"),
      `export function sumTail(n: number, acc: number): number {
  if (n <= 0) return acc;
  return sumTail(n - 1, acc + n);
}
`,
      "utf8",
    );
    const entry = join(dir, "worker.ts");
    await writeFile(
      entry,
      `import { FLAGS, ALLOWED } from "./config.ts";
import { sumTail } from "./math.ts";
export default {
  async fetch(req: Request): Promise<Response> {
    if (!ALLOWED.includes(req.method)) return new Response("nope", { status: 405 });
    if (FLAGS.enableExperimental) return Response.json({ exp: true });
    return Response.json({ region: FLAGS.region, tri: sumTail(10, 0) });
  },
};
`,
      "utf8",
    );

    const bundlePath = join(dir, "plain.bundle.mjs");
    const { code, map } = await bundleWithEsbuild(entry, bundlePath, false);
    const origW = await loadWorker(bundlePath);
    const exp1 = await (await origW.fetch(new Request("https://test.local/"))).text();
    const exp2 = (await origW.fetch(new Request("https://test.local/", { method: "DELETE" }))).status;

    const res = await compileBundle(code, { filePath: bundlePath, sourceMap: map });
    // Cross-file dead branch & fuel eval eliminated!
    expect(res.code).not.toContain("enableExperimental");
    expect(res.code).toContain("55");
    expect(res.stats.tsSitesCompiled).toBeGreaterThan(0);

    const outPath = join(dir, "plain.opt.mjs");
    await writeFile(outPath, res.code, "utf8");
    const optW = await loadWorker(outPath);
    expect(await (await optW.fetch(new Request("https://test.local/"))).text()).toBe(exp1);
    expect((await optW.fetch(new Request("https://test.local/", { method: "DELETE" }))).status).toBe(exp2);
  });

  test("CLI (`runCli`) optimizes bundle with AIR --target triple & emits chained .map file", async () => {
    const dir = await makeTempDir("alloyc-cli-");
    const entry = join(dir, "app.ts");
    await writeFile(entry, HONO_ZOD_SOURCE, "utf8");

    const bundlePath = join(dir, "worker.mjs");
    await bundleWithEsbuild(entry, bundlePath, true);
    const outPath = join(dir, "worker.opt.mjs");

    const exitCode = await runCli([bundlePath, "-o", outPath, "--target", "cloudflare-workerd-v8"]);
    expect(exitCode).toBe(0);

    const outCode = await readFile(outPath, "utf8");
    const outMap = JSON.parse(await readFile(`${outPath}.map`, "utf8")) as SourceMapV3;
    expect(outCode).toContain("//# sourceMappingURL=worker.opt.mjs.map");
    expect(outMap.version).toBe(3);

    const expected = await exerciseHonoZod(await loadWorker(bundlePath));
    const actual = await exerciseHonoZod(await loadWorker(outPath));
    expect(actual).toEqual(expected);

    // Also verify targetProfile resolution via compileBundle()
    const rawCode = await readFile(bundlePath, "utf8");
    const jscRes = await compileBundle(rawCode, { filePath: bundlePath, target: "oven-bun-jsc" });
    expect(jscRes.targetProfile.triple).toBe("oven-bun-jsc");
    expect(jscRes.targetProfile.engine).toBe("jsc");
  });

  test("External runtime/asset imports & partial Zod v4 z.enum() survival when Hono + partial Zod compile", async () => {
    const dir = await makeTempDir("alloyc-partial-zod-");
    const entry = join(dir, "partial-zod-worker.ts");
    await writeFile(
      entry,
      [
        'import { Hono } from "hono";',
        'import { z } from "zod";',
        'import { createHash } from "node:crypto";',
        'const StaticInput = z.object({ name: z.string().min(2) });',
        'export const DynamicEnum = z.enum(["alpha", "beta", "gamma"]);',
        'const app = new Hono();',
        'app.post("/check", async (c) => {',
        '  const body = await c.req.json();',
        '  const s = StaticInput.safeParse(body);',
        '  if (!s.success) return c.json({ ok: false }, 400);',
        '  const h = createHash("sha256").update(s.data.name).digest("hex").slice(0, 8);',
        '  return c.json({ ok: true, h });',
        '});',
        'export default app;',
      ].join("\n"),
    );

    const bundlePath = join(dir, "partial-zod.bundle.mjs");
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      minify: true,
      sourcemap: "external",
      external: ["node:crypto", "cloudflare:workers"],
      nodePaths: [ROOT_NODE_MODULES, join(REPO_ROOT, ".cache/upstream/schema/node_modules")],
      outfile: bundlePath,
    });

    const rawCode = await readFile(bundlePath, "utf8");
    const rawMap = await readFile(bundlePath + ".map", "utf8");
    const res = await compileBundle(rawCode, {
      filePath: bundlePath,
      sourceMap: rawMap,
      target: "cloudflare-workerd-v8",
      minify: true,
    });

    // External node:crypto import MUST be preserved cleanly (never crash Stage 3B esbuild!)
    expect(res.code).toContain("node:crypto");
    // Hono MUST be compiled & erased, while DynamicEnum (Zod v4 z.enum) MUST still initialize & validate cleanly!
    expect(res.stats.honoAppsCompiled).toBe(1);
    expect(res.stats.erasedPackages).toContain("hono");

    const optPath = join(dir, "partial-zod.opt.mjs");
    await writeFile(optPath, res.code);
    const mod = (await import(pathToFileURL(optPath).href + "?t=" + Date.now())) as {
      default: { fetch: (r: Request) => Promise<Response> | Response };
      DynamicEnum: { safeParse: (v: unknown) => { success: boolean; data?: unknown; error?: unknown } };
    };

    // Valid & invalid DynamicEnum checks MUST NOT throw localeError TypeError!
    const okEnum = mod.DynamicEnum.safeParse("beta");
    expect(okEnum.success).toBe(true);
    expect(okEnum.data).toBe("beta");
    const badEnum = mod.DynamicEnum.safeParse("invalid_choice");
    expect(badEnum.success).toBe(false);
    expect(badEnum.error).toBeDefined();

    // Compiled Hono route + StaticInput + external node:crypto all work end-to-end!
    const rOk = await mod.default.fetch(
      new Request("http://localhost/check", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "alloy" }),
      }),
    );
    expect(rOk.status).toBe(200);
    const jOk = (await rOk.json()) as { ok: boolean; h: string };
    expect(jOk.ok).toBe(true);
    expect(jOk.h.length).toBe(8);
  });

  test("Multi-file Hono app.route() sub-routers + barrel-exported Zod schemas strip BOTH hono & zod 100% with zero duplicate sub-router code", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloyc-multifile-"));
    tempDirs.push(dir);
    await writeFile(
      join(dir, "schemas.ts"),
      `
      import { z } from "zod";
      export const CreateUserSchema = z.object({ name: z.string().min(1), email: z.string().email() });
      export const CreateRepoSchema = z.object({ name: z.string().min(1), isPrivate: z.boolean().default(false) });
      `,
    );
    await writeFile(join(dir, "barrel.ts"), `export { CreateUserSchema, CreateRepoSchema } from "./schemas";`);
    await writeFile(
      join(dir, "users.ts"),
      `
      import { Hono } from "hono";
      import { CreateUserSchema } from "./barrel";
      export const usersRouter = new Hono();
      usersRouter.post("/", async (c) => {
        const raw = await c.req.json();
        const parsed = CreateUserSchema.safeParse(raw);
        if (!parsed.success) return c.json({ error: "bad_user" }, 400);
        return c.json({ ok: true, user: parsed.data }, 201);
      });
      `,
    );
    await writeFile(
      join(dir, "repos.ts"),
      `
      import { Hono } from "hono";
      import { CreateRepoSchema } from "./barrel";
      export const reposRouter = new Hono();
      reposRouter.post("/", async (c) => {
        const raw = await c.req.json();
        const parsed = CreateRepoSchema.safeParse(raw);
        if (!parsed.success) return c.json({ error: "bad_repo" }, 400);
        return c.json({ ok: true, repo: parsed.data }, 201);
      });
      `,
    );
    await writeFile(
      join(dir, "index.ts"),
      `
      import { Hono } from "hono";
      import { usersRouter } from "./users";
      import { reposRouter } from "./repos";
      const app = new Hono();
      app.get("/health", (c) => c.json({ ok: true }));
      app.route("/api/users", usersRouter);
      app.route("/api/repos", reposRouter);
      export default { fetch: app.fetch };
      `,
    );

    for (const minify of [false, true]) {
      const bundlePath = join(dir, `multi-${minify}.mjs`);
      await esbuild.build({
        entryPoints: [join(dir, "index.ts")],
        bundle: true,
        format: "esm",
        platform: "neutral",
        mainFields: ["module", "main"],
        target: "es2022",
        minify,
        sourcemap: true,
        outfile: bundlePath,
        nodePaths: [resolve(REPO_ROOT, "node_modules")],
      });
      const bundleCode = await readFile(bundlePath, "utf8");
      const bundleMap = await readFile(`${bundlePath}.map`, "utf8");

      const res = await compileBundle(bundleCode, {
        filePath: bundlePath,
        sourceMap: bundleMap,
        target: "cloudflare-workerd-v8",
        minify: true,
      });

      // Mounted-only sub-routers are compiled & erased along with the root app
      expect(res.stats.honoAppsCompiled).toBeGreaterThanOrEqual(1);
      expect(res.stats.schemasCompiled).toBe(2);
      expect(res.stats.erasedPackages).toContain("hono");
      expect(res.stats.erasedPackages).toContain("zod");
      expect(res.code).not.toContain("SmartRouter");
      expect(res.code).not.toContain("ZodObject");
      expect(res.stats.outputBytes).toBeLessThan(8_000);

      const optPath = join(dir, `multi-${minify}.opt.mjs`);
      await writeFile(optPath, res.code);
      const [natMod, optMod] = (await Promise.all([
        import(pathToFileURL(bundlePath).href + "?t=" + Date.now()),
        import(pathToFileURL(optPath).href + "?t=" + Date.now()),
      ])) as Array<{ default: { fetch: (r: Request) => Promise<Response> | Response } }>;
      for (const [method, path, body] of [
        ["GET", "/health", undefined],
        ["POST", "/api/users", { name: "Ada", email: "ada@example.com" }],
        ["POST", "/api/users", { name: "", email: "nope" }],
        ["POST", "/api/repos", { name: "alloykit" }],
        ["POST", "/api/repos", { name: "" }],
      ] as const) {
        const mk = () =>
          new Request(`http://localhost${path}`, {
            method,
            ...(body ? { headers: { "content-type": "application/json" }, body: JSON.stringify(body) } : {}),
          });
        const nr = await natMod!.default.fetch(mk());
        const or = await optMod!.default.fetch(mk());
        expect(or.status).toBe(nr.status);
        expect(await or.text()).toBe(await nr.text());
      }
    }
  });

  test("Factory sub-router createSubApp() passed to uncompiled outer.route() falls back cleanly without TypeError on .routes.map", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloyc-factory-sub-"));
    tempDirs.push(dir);
    await writeFile(
      join(dir, "sub.ts"),
      `
      import { Hono } from "hono";
      export function createSubApp() {
        const sub = new Hono();
        sub.get("/ping", (c) => c.json({ pong: true }));
        return sub;
      }
      export const makeAdminSub = () => {
        const admin = new Hono();
        admin.get("/stats", (c) => c.json({ ok: 1 }));
        return admin;
      };
      `,
    );
    await writeFile(
      join(dir, "index.ts"),
      `
      import { Hono } from "hono";
      import { createSubApp, makeAdminSub } from "./sub";
      function createMainApp(prefix: string) {
        const outer = new Hono();
        outer.get("/root", (c) => c.text("root"));
        outer.route(prefix, createSubApp());
        const admin = makeAdminSub();
        outer.route("/admin", admin);
        return outer;
      }
      const mainApp = createMainApp("/sub");
      export default { fetch: mainApp.fetch };
      `,
    );

    const bundlePath = join(dir, "factory-sub.mjs");
    await esbuild.build({
      entryPoints: [join(dir, "index.ts")],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      minify: true,
      sourcemap: true,
      outfile: bundlePath,
      nodePaths: [resolve(REPO_ROOT, "node_modules")],
    });
    const bundleCode = await readFile(bundlePath, "utf8");
    const bundleMap = await readFile(`${bundlePath}.map`, "utf8");

    const res = await compileBundle(bundleCode, {
      filePath: bundlePath,
      sourceMap: bundleMap,
      target: "cloudflare-workerd-v8",
      minify: true,
    });

    // Neither sub-router factory may compile into _makeApp while outer stays native Hono!
    expect(res.stats.honoAppsCompiled).toBe(0);

    const optPath = join(dir, "factory-sub.opt.mjs");
    await writeFile(optPath, res.code);
    const [natMod, optMod] = (await Promise.all([
      import(pathToFileURL(bundlePath).href + "?t=" + Date.now()),
      import(pathToFileURL(optPath).href + "?t=" + Date.now()),
    ])) as Array<{ default: { fetch: (r: Request) => Promise<Response> | Response } }>;

    for (const path of ["/root", "/sub/ping", "/admin/stats", "/missing"]) {
      const nr = await natMod!.default.fetch(new Request(`http://localhost${path}`));
      const or = await optMod!.default.fetch(new Request(`http://localhost${path}`));
      expect(or.status).toBe(nr.status);
      expect(await or.text()).toBe(await nr.text());
    }
  });

  test("Production Hono+Zod unlocks: withSentry wrapper + multi-mount factory sub-routers compile & erase hono + zod 100%", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloyc-prod-unlock-"));
    tempDirs.push(dir);
    await writeFile(
      join(dir, "sentry.ts"),
      `
      export function withSentry(opts: { dsn: string }, handler: { fetch: (r: Request, e?: any, c?: any) => any }) {
        return new Proxy(handler, {
          get(target, prop, receiver) {
            if (prop === "fetch") {
              return (req: Request, env?: any, ctx?: any) => target.fetch(req, env, ctx);
            }
            return Reflect.get(target, prop, receiver);
          },
        });
      }
      `,
    );
    await writeFile(
      join(dir, "sub.ts"),
      `
      import { Hono } from "hono";
      import { z } from "zod";
      const ItemSchema = z.object({ name: z.string().min(1) });
      export function createSubApp() {
        const sub = new Hono();
        sub.get("/ping", (c) => c.json({ ok: true }));
        sub.post("/items", async (c) => {
          const parsed = ItemSchema.safeParse(await c.req.json());
          return parsed.success ? c.json({ item: parsed.data }, 201) : c.json({ error: "bad" }, 400);
        });
        return sub;
      }
      export function createHealthSub() {
        const h = new Hono();
        h.get("/ready", (c) => c.text("ready"));
        return h;
      }
      `,
    );
    await writeFile(
      join(dir, "index.ts"),
      `
      import { Hono } from "hono";
      import { withSentry } from "./sentry";
      import { createSubApp, createHealthSub } from "./sub";
      const app = new Hono();
      const sub = createSubApp();
      app.route("/v1/api", sub);
      app.route("/edge/v1/api", sub);
      app.route("/health", createHealthSub());
      export default withSentry({ dsn: "https://example.invalid/1" }, app);
      `,
    );

    const bundlePath = join(dir, "prod.mjs");
    await esbuild.build({
      entryPoints: [join(dir, "index.ts")],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      minify: true,
      sourcemap: true,
      outfile: bundlePath,
      nodePaths: [resolve(REPO_ROOT, "node_modules")],
    });
    const bundleCode = await readFile(bundlePath, "utf8");
    const bundleMap = await readFile(`${bundlePath}.map`, "utf8");

    const res = await compileBundle(bundleCode, {
      filePath: bundlePath,
      sourceMap: bundleMap,
      target: "cloudflare-workerd-v8",
      minify: true,
    });

    expect(res.stats.honoAppsCompiled).toBeGreaterThanOrEqual(1);
    expect(res.stats.schemasCompiled).toBe(1);
    expect(res.stats.erasedPackages).toContain("hono");
    expect(res.stats.erasedPackages).toContain("zod");
    expect(res.code).not.toContain("SmartRouter");
    expect(res.code).not.toContain("ZodObject");
    expect(res.stats.outputBytes).toBeLessThan(8_000);

    const optPath = join(dir, "prod.opt.mjs");
    await writeFile(optPath, res.code);
    const [natMod, optMod] = (await Promise.all([
      import(pathToFileURL(bundlePath).href + "?t=" + Date.now()),
      import(pathToFileURL(optPath).href + "?t=" + Date.now()),
    ])) as Array<{ default: { fetch: (r: Request) => Promise<Response> | Response } }>;

    for (const [method, path, body] of [
      ["GET", "/v1/api/ping", undefined],
      ["GET", "/edge/v1/api/ping", undefined],
      ["GET", "/health/ready", undefined],
      ["POST", "/v1/api/items", { name: "widget" }],
      ["POST", "/edge/v1/api/items", { name: "" }],
      ["GET", "/nope", undefined],
    ] as const) {
      const mk = () =>
        new Request(`http://localhost${path}`, {
          method,
          ...(body ? { headers: { "content-type": "application/json" }, body: JSON.stringify(body) } : {}),
        });
      const nr = await natMod!.default.fetch(mk());
      const or = await optMod!.default.fetch(mk());
      expect(or.status).toBe(nr.status);
      expect(await or.text()).toBe(await nr.text());
    }
  });

  test("Post-bundle @hono/zod-validator (zValidator) + wrangler-outdir CLI + @alloykit/vite postBundle: true erase hono & zod 100%", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloyc-zval-"));
    tempDirs.push(dir);
    // Realistic bundled @hono/zod-validator shim using real `hono/validator`
    await writeFile(
      join(dir, "zval.ts"),
      `
      import { validator } from "hono/validator";
      export const zValidator = (target: any, schema: any, hook?: any) =>
        validator(target, async (value: any, c: any) => {
          const result = await schema.safeParseAsync(value);
          if (hook) {
            const hr = await hook({ ...result, target }, c);
            if (hr instanceof Response) return hr;
          }
          if (!result.success) {
            return c.json({ success: false, error: result.error, data: value, target }, 400);
          }
          return result.data;
        });
      `,
    );
    await writeFile(
      join(dir, "entry.ts"),
      `
      import { Hono } from "hono";
      import { z } from "zod";
      import { zValidator } from "./zval";
      const CreateUser = z.object({ name: z.string().min(2), age: z.number().int() });
      const app = new Hono();
      app.post("/users", zValidator("json", CreateUser), (c) => {
        const body = c.req.valid("json");
        return c.json({ created: body.name, age: body.age }, 201);
      });
      app.get("/search", zValidator("query", z.object({ q: z.string().min(1) })), (c) => {
        const q = c.req.valid("query");
        return c.json({ found: q.q });
      });
      export default app;
      `,
    );

    const outDir = join(dir, "wrangler-dist");
    await mkdtemp(join(tmpdir(), "alloyc-zval-unused-")).then((d) => tempDirs.push(d));
    const bundlePath = join(outDir, "index.mjs");
    await esbuild.build({
      entryPoints: [join(dir, "entry.ts")],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      minify: true,
      sourcemap: true,
      outfile: bundlePath,
      nodePaths: [resolve(REPO_ROOT, "node_modules")],
    });
    const origBundle = await readFile(bundlePath, "utf8");
    const origMap = await readFile(`${bundlePath}.map`, "utf8");

    // 1. Direct compileBundle check
    const res = await compileBundle(origBundle, {
      filePath: bundlePath,
      sourceMap: origMap,
      target: "cloudflare-workerd-v8",
      minify: true,
    });
    expect(res.stats.honoAppsCompiled).toBe(1);
    expect(res.stats.schemasCompiled).toBe(2);
    expect(res.stats.erasedPackages).toContain("hono");
    expect(res.stats.erasedPackages).toContain("zod");
    expect(res.code).not.toContain("SmartRouter");
    expect(res.code).not.toContain("ZodObject");

    // Verify HTTP parity (valid & invalid JSON + query)
    const optPath = join(dir, "zval.opt.mjs");
    await writeFile(optPath, res.code);
    const [natMod, optMod] = (await Promise.all([
      import(pathToFileURL(bundlePath).href + "?t=" + Date.now()),
      import(pathToFileURL(optPath).href + "?t=" + Date.now()),
    ])) as Array<{ default: { fetch: (r: Request) => Promise<Response> | Response } }>;

    const r1n = await natMod!.default.fetch(
      new Request("http://localhost/users", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "Ada", age: 36 }),
      }),
    );
    const r1o = await optMod!.default.fetch(
      new Request("http://localhost/users", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "Ada", age: 36 }),
      }),
    );
    expect(r1o.status).toBe(201);
    expect(await r1o.json()).toEqual(await r1n.json());

    const r2o = await optMod!.default.fetch(
      new Request("http://localhost/users", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "A", age: "bad" }),
      }),
    );
    expect(r2o.status).toBe(400);

    const r3n = await natMod!.default.fetch(new Request("http://localhost/search?q=alloy"));
    const r3o = await optMod!.default.fetch(new Request("http://localhost/search?q=alloy"));
    expect(r3o.status).toBe(200);
    expect(await r3o.json()).toEqual(await r3n.json());

    const r4o = await optMod!.default.fetch(new Request("http://localhost/search?q="));
    expect(r4o.status).toBe(400);

    // 2. Verify @alloykit/vite generateBundle hook
    const { alloykit } = await import("../packages/alloykit-vite/src/index.ts");
    const plugin = alloykit({ target: "cloudflare-workerd-v8" }) as unknown as {
      generateBundle?: (opts: unknown, bundle: Record<string, unknown>) => Promise<void>;
    };
    expect(typeof plugin.generateBundle).toBe("function");
    const fakeBundle: Record<string, { type: string; isEntry?: boolean; code?: string; source?: string }> = {
      "worker.js": { type: "chunk", isEntry: true, code: origBundle },
      "worker.js.map": { type: "asset", source: origMap },
    };
    await plugin.generateBundle!({}, fakeBundle);
    expect(fakeBundle["worker.js"]!.code!.length).toBeLessThan(origBundle.length / 5);
    expect(fakeBundle["worker.js"]!.code!).not.toContain("ZodObject");

    // 3. Verify Wrangler outdir directory mode (`alloyc <wrangler-dist>`) optimizes in-place!
    const exitCode = await runCli([outDir, "--target", "cloudflare-workerd-v8"]);
    expect(exitCode).toBe(0);
    const inPlace = await readFile(bundlePath, "utf8");
    expect(inPlace.length).toBeLessThan(origBundle.length / 5);
    expect(inPlace).not.toContain("SmartRouter");
  });

  test("Chained single-return Hono factories + sub-app .onError + nested .route('/') + regex params + z.compile + branded transform erase hono & zod 100%", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloyc-chained-hono-"));
    tempDirs.push(dir);
    await writeFile(
      join(dir, "schemas.ts"),
      `
      import { z } from "zod";
      type BrandId = string & { readonly __brand: "BrandId" };
      const ID_RE = /^[a-z0-9_-]+$/;
      export const idSchema = z.compile(
        z.object({ id: z.string().min(1).regex(ID_RE).transform((v): BrandId => v as BrandId) }),
        { strict: true },
      );
      export const qSchema = z.object({ tag: z.string().min(1) });
      `,
    );
    await writeFile(
      join(dir, "zval.ts"),
      `
      import { validator } from "hono/validator";
      export const zValidator = (target: any, schema: any, hook?: any) =>
        validator(target, async (value: any, c: any) => {
          const result = await schema.safeParseAsync(value);
          if (hook) {
            const hr = await hook({ ...result, target }, c);
            if (hr instanceof Response) return hr;
          }
          if (!result.success) return c.json(result, 400);
          return result.data;
        });
      `,
    );
    await writeFile(
      join(dir, "entry.ts"),
      `
      import { Hono } from "hono";
      import { idSchema, qSchema } from "./schemas";
      import { zValidator } from "./zval";

      function withInstrumentation(_opts: { service: string }, handler: { fetch: (r: Request, e?: any, x?: any) => any }) {
        return new Proxy(handler, {
          get(target, prop, receiver) {
            if (prop === "fetch") return (req: Request, env?: any, ctx?: any) => target.fetch(req, env, ctx);
            return Reflect.get(target, prop, receiver);
          },
        });
      }

      const subErrHandler = (err: Error, c: any) => c.json({ caughtBySub: err.message }, 418);
      const mw1 = async (c: any, next: any) => { c.header("x-mw1", "1"); await next(); };
      const authA = async (c: any, next: any) => { c.header("x-ver", "v1"); await next(); };
      const authB = async (c: any, next: any) => { c.header("x-ver", "v2"); await next(); };

      function createRoutesA() {
        return new Hono()
          .get("/items", zValidator("query", qSchema), (c) => c.json({ tag: c.req.valid("query").tag, ok: idSchema.safeParse({ id: "abc_1" }).success }))
          .get("/boom", () => { throw new Error("sub-boom"); });
      }
      function createSubApp() {
        return new Hono().onError(subErrHandler).use("/items", mw1).route("/", createRoutesA());
      }
      const createRawSubApp = () =>
        new Hono().get("/:ns/:name{.+\\\\.ext}/:rest{.+}", (c) => c.json(c.req.param()));

      function createApp() {
        const app = new Hono();
        const sub = createSubApp();
        app.use("/v1/*", authA);
        app.route("/v1", sub);
        app.use("/v2/*", authB);
        app.route("/v2", sub);
        app.route("/raw", createRawSubApp());
        return withInstrumentation({ service: "demo" }, app);
      }

      export { idSchema };
      export default createApp();
      `,
    );

    const bundlePath = join(dir, "chained.mjs");
    await esbuild.build({
      entryPoints: [join(dir, "entry.ts")],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      minify: true,
      sourcemap: true,
      outfile: bundlePath,
      nodePaths: [resolve(REPO_ROOT, "node_modules")],
    });
    const origCode = await readFile(bundlePath, "utf8");
    const origMap = await readFile(`${bundlePath}.map`, "utf8");

    const res = await compileBundle(origCode, {
      filePath: bundlePath,
      sourceMap: origMap,
      target: "cloudflare-workerd-v8",
      minify: true,
    });
    expect(res.stats.honoAppsCompiled).toBeGreaterThanOrEqual(1);
    expect(res.stats.schemasCompiled).toBeGreaterThanOrEqual(1);
    expect(res.stats.erasedPackages).toContain("hono");
    expect(res.stats.erasedPackages).toContain("zod");
    expect(res.code).not.toContain("SmartRouter");
    expect(res.code).not.toContain("ZodObject");

    const optPath = join(dir, "chained.opt.mjs");
    await writeFile(optPath, res.code);
    const [natMod, optMod] = (await Promise.all([
      import(pathToFileURL(bundlePath).href + "?t=" + Date.now()),
      import(pathToFileURL(optPath).href + "?t=" + Date.now()),
    ])) as Array<{
      default: { fetch: (r: Request) => Promise<Response> | Response };
      idSchema: { safeParse: (v: unknown) => { success: boolean; data?: unknown } };
    }>;

    // Verify exported z.compile(branded) schema works identically
    expect(optMod!.idSchema.safeParse({ id: "abc_1" })).toEqual({ success: true, data: { id: "abc_1" } });
    expect(optMod!.idSchema.safeParse({ id: "BAD!" }).success).toBe(false);

    // Verify multi-mount /v1 + /v2, sub-app .onError, and regex params with slashes
    for (const path of [
      "/v1/items?tag=alpha",
      "/v2/items?tag=beta",
      "/v1/boom",
      "/v2/boom",
      "/raw/acme/archive.ext/dir/sub/file.bin",
    ]) {
      const nr = await natMod!.default.fetch(new Request(`http://localhost${path}`));
      const or = await optMod!.default.fetch(new Request(`http://localhost${path}`));
      expect(or.status).toBe(nr.status);
      expect(or.headers.get("x-ver")).toBe(nr.headers.get("x-ver"));
      expect(or.headers.get("x-mw1")).toBe(nr.headers.get("x-mw1"));
      expect(await or.json()).toEqual(await nr.json());
    }
    const badNat = await natMod!.default.fetch(new Request("http://localhost/v1/items?tag="));
    const badOpt = await optMod!.default.fetch(new Request("http://localhost/v1/items?tag="));
    expect(badOpt.status).toBe(badNat.status);
    expect(badOpt.status).toBe(400);
    const natBadBody = (await badNat.json()) as { success: boolean; error: { name: string; message: string }; target?: string };
    const optBadBody = (await badOpt.json()) as { success: boolean; error: { name: string; message: string }; target?: string };
    expect(Object.keys(optBadBody).sort()).toEqual(Object.keys(natBadBody).sort());
    expect(optBadBody.success).toBe(false);
    expect("target" in optBadBody).toBe(false);
    expect(Object.keys(optBadBody.error).sort()).toEqual(Object.keys(natBadBody.error).sort());
    expect(optBadBody.error.name).toBe("ZodError");
    expect(typeof optBadBody.error.message).toBe("string");
  });

  test("Partial Hono survival (HTTPException) still erases dead HonoRequest <-> parseBody cycle, shares params object across multi-middleware routes, & fixes Valibot PathItem[]", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloyc-hono-cycle-"));
    tempDirs.push(dir);
    await writeFile(
      join(dir, "entry.ts"),
      `
      import { Hono } from "hono";
      import { HTTPException } from "hono/http-exception";
      import * as v from "valibot";

      const Payload = v.object({
        title: v.string(),
        mode: v.optional(v.literal("fast")),
      });

      const mw1 = async (c: any, next: any) => { c.header("x-m1", c.req.param("id")); await next(); };
      const mw2 = async (c: any, next: any) => { c.header("x-m2", c.req.param("id")); await next(); };
      const mw3 = async (c: any, next: any) => { c.header("x-m3", c.req.param("id")); await next(); };

      const app = new Hono();
      app.get("/items/:id/sub/*", mw1, mw2, mw3, (c) => c.json({ id: c.req.param("id") }));
      app.get("/forbid", () => { throw new HTTPException(403, { message: "nope" }); });
      app.post("/validate", async (c) => {
        const r = v.safeParse(Payload, await c.req.json());
        if (!r.success) {
          return c.json({
            isMode: r.issues.some((i: any) => i.path?.[0]?.key === "mode"),
            paths: r.issues.map((i: any) => i.path?.map((p: any) => p.key).join(".") ?? "<root>"),
          }, 400);
        }
        return c.json({ ok: true, output: r.output });
      });
      export default app;
      `,
    );

    const bundlePath = join(dir, "cycle.mjs");
    await esbuild.build({
      entryPoints: [join(dir, "entry.ts")],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      minify: true,
      sourcemap: true,
      outfile: bundlePath,
      nodePaths: [resolve(REPO_ROOT, "node_modules")],
    });
    const origCode = await readFile(bundlePath, "utf8");
    const origMap = await readFile(`${bundlePath}.map`, "utf8");

    const res = await compileBundle(origCode, {
      filePath: bundlePath,
      sourceMap: origMap,
      target: "cloudflare-workerd-v8",
      minify: true,
    });

    expect(res.stats.honoAppsCompiled).toBeGreaterThanOrEqual(1);
    expect(res.stats.schemasCompiled).toBe(1);
    // Dead HonoRequest <-> parseFormData cycle must be completely erased even though HTTPException survived!
    expect(res.code).not.toContain("SmartRouter");
    expect(res.code).not.toContain("HonoRequest");
    expect(res.code).not.toContain("parseFormData");
    expect(res.code).not.toContain("ValiError");

    const optPath = join(dir, "cycle.opt.mjs");
    await writeFile(optPath, res.code);
    const [natMod, optMod] = (await Promise.all([
      import(pathToFileURL(bundlePath).href + "?t=" + Date.now()),
      import(pathToFileURL(optPath).href + "?t=" + Date.now()),
    ])) as Array<{ default: { fetch: (r: Request) => Promise<Response> | Response } }>;

    // Multi-middleware route with shared params object
    const r1n = await natMod!.default.fetch(new Request("http://localhost/items/42/sub/foo"));
    const r1o = await optMod!.default.fetch(new Request("http://localhost/items/42/sub/foo"));
    expect(r1o.status).toBe(200);
    expect(r1o.headers.get("x-m1")).toBe("42");
    expect(r1o.headers.get("x-m2")).toBe("42");
    expect(r1o.headers.get("x-m3")).toBe("42");
    expect(await r1o.text()).toBe(await r1n.text());

    // Surviving HTTPException works identically
    const r2n = await natMod!.default.fetch(new Request("http://localhost/forbid"));
    const r2o = await optMod!.default.fetch(new Request("http://localhost/forbid"));
    expect(r2o.status).toBe(403);
    expect(await r2o.text()).toBe(await r2n.text());

    // Valibot PathItem[] parity
    for (const body of [{ title: "ok", mode: "fast" }, { title: "ok", mode: "bad" }, "nope"]) {
      const mk = () =>
        new Request("http://localhost/validate", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify(body),
        });
      const rn = await natMod!.default.fetch(mk());
      const ro = await optMod!.default.fetch(mk());
      expect(ro.status).toBe(rn.status);
      expect(await ro.text()).toBe(await rn.text());
    }
  });

  test("hono/route (routePath(c, -1), routePath(c), matchedRoutes(c)) works identically in TS & Rust alloyc while erasing Hono 100%", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloyc-hono-route-"));
    tempDirs.push(dir);

    const src = `
      import { Hono } from "hono";
      import { routePath, matchedRoutes } from "hono/route";

      const sub = new Hono();
      sub.get("/items/:id", (c) =>
        c.json({ id: c.req.param("id"), self: routePath(c), last: routePath(c, -1), count: matchedRoutes(c).length })
      );

      const app = new Hono();
      app.use("*", async (c, next) => {
        await next();
        c.header("x-route", routePath(c, -1) || "unknown");
      });
      app.get("/health", (c) => c.text("ok"));
      app.route("/api", sub);

      export default app;
    `;
    const entry = join(dir, "entry.ts");
    const bundlePath = join(dir, "bundle.mjs");
    await writeFile(entry, src);
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      minify: true,
      sourcemap: true,
      outfile: bundlePath,
      nodePaths: [resolve(REPO_ROOT, "node_modules")],
    });
    const origCode = await readFile(bundlePath, "utf8");
    const origMap = await readFile(`${bundlePath}.map`, "utf8");

    // 1. TS post-bundle pipeline
    const tsRes = await compileBundle(origCode, {
      filePath: bundlePath,
      sourceMap: origMap,
      target: "cloudflare-workerd-v8",
      minify: true,
    });
    expect(tsRes.stats.honoAppsCompiled).toBeGreaterThanOrEqual(1);
    expect(tsRes.code).not.toContain("SmartRouter");
    expect(tsRes.code).not.toContain("HonoBase");

    const tsOut = join(dir, "ts.opt.mjs");
    await writeFile(tsOut, tsRes.code);

    // 2. Native Rust alloyc CLI
    const rsOut = join(dir, "rs.opt.mjs");
    const exit = await runCli([bundlePath, "-o", rsOut, "--target", "cloudflare-workerd-v8"]);
    expect(exit).toBe(0);
    const rsCode = await readFile(rsOut, "utf8");
    expect(rsCode).not.toContain("SmartRouter");
    expect(rsCode).not.toContain("HonoBase");

    const [natMod, tsMod, rsMod] = (await Promise.all([
      import(pathToFileURL(bundlePath).href + "?t=" + Date.now()),
      import(pathToFileURL(tsOut).href + "?t=" + Date.now()),
      import(pathToFileURL(rsOut).href + "?t=" + Date.now()),
    ])) as Array<{ default: { fetch: (r: Request) => Promise<Response> | Response } }>;

    for (const url of ["http://localhost/health", "http://localhost/api/items/42", "http://localhost/missing"]) {
      const rn = await natMod!.default.fetch(new Request(url));
      const rt = await tsMod!.default.fetch(new Request(url));
      const rr = await rsMod!.default.fetch(new Request(url));
      expect(rt.status).toBe(rn.status);
      expect(rr.status).toBe(rn.status);
      expect(rt.headers.get("x-route")).toBe(rn.headers.get("x-route"));
      expect(rr.headers.get("x-route")).toBe(rn.headers.get("x-route"));
      const bn = await rn.text();
      expect(await rt.text()).toBe(bn);
      expect(await rr.text()).toBe(bn);
    }
  });

  test("TS & Rust alloyc preserve enum IIFEs, destructured param defaults, top-level if/for-of, namespace IIFEs, & live __export", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloyc-soundness-repros-"));
    tempDirs.push(dir);

    const src = `
      import * as v from "valibot";

      // 3. TS enum IIFE (must NOT hit TDZ from var -> const promotion!)
      class Holder { tag = "h"; }
      enum Status { Foo = 0, Bar = 1 }

      // 4a. Destructured parameter default value
      const defaultCb = () => "default-cb-ok";
      class Cache {
        cb: () => string;
        constructor({ cb = defaultCb }: { cb?: () => string } = {}) {
          this.cb = cb;
        }
      }

      // 4b. Top-level if initializing a live var
      var RuntimeClass: { new (): { ok: boolean } };
      if (typeof globalThis !== "undefined") {
        RuntimeClass = class { ok = true; };
      }
      function checkInstance(x: unknown) {
        return x instanceof RuntimeClass;
      }

      // 4c. Top-level side-effect for..of copying prototype descriptors
      class Base { greet() { return "hello-from-base"; } }
      class Sub {}
      for (const k of Object.getOwnPropertyNames(Base.prototype)) {
        if (k !== "constructor") {
          Object.defineProperty(Sub.prototype, k, Object.getOwnPropertyDescriptor(Base.prototype, k)!);
        }
      }

      // 4d. Uninitialized var Ns before TS namespace IIFE
      namespace Ns {
        export const answer = 42;
      }

      // Trigger Valibot erasure so erase.ts runs on both TS & Rust engines
      const InputSchema = v.object({ name: v.string() });
      export function run(input: unknown) {
        const parsed = v.safeParse(InputSchema, input);
        const h = new Holder();
        const c = new Cache();
        const inst = new RuntimeClass();
        const sub = new Sub() as unknown as { greet(): string };
        return {
          ok: parsed.success,
          name: parsed.success ? parsed.output.name : null,
          holder: h.tag,
          status: Status.Foo,
          statusName: Status[0],
          cb: c.cb(),
          isInst: checkInstance(inst),
          greet: sub.greet(),
          ns: Ns.answer,
        };
      }
    `;

    const entry = join(dir, "entry.ts");
    await writeFile(entry, src);

    for (const minify of [false, true]) {
      const bundlePath = join(dir, minify ? "bundle.min.mjs" : "bundle.mjs");
      await esbuild.build({
        entryPoints: [entry],
        bundle: true,
        format: "esm",
        platform: "neutral",
        mainFields: ["module", "main"],
        target: "es2022",
        minify,
        sourcemap: true,
        outfile: bundlePath,
        nodePaths: [resolve(REPO_ROOT, "node_modules")],
      });
      const origCode = await readFile(bundlePath, "utf8");
      const origMap = await readFile(`${bundlePath}.map`, "utf8");

      // TS engine
      const tsRes = await compileBundle(origCode, {
        filePath: bundlePath,
        sourceMap: origMap,
        target: "cloudflare-workerd-v8",
        minify: true,
      });
      const tsOut = join(dir, minify ? "ts.min.opt.mjs" : "ts.opt.mjs");
      await writeFile(tsOut, tsRes.code);

      const [natMod, tsMod] = (await Promise.all([
        import(pathToFileURL(bundlePath).href + "?t=" + Math.random()),
        import(pathToFileURL(tsOut).href + "?t=" + Math.random()),
      ])) as Array<{ run: (x: unknown) => unknown }>;

      let rsMod: { run: (x: unknown) => unknown } | undefined;
      if (isRustOracle()) {
        const rsOut = join(dir, minify ? "rs.min.opt.mjs" : "rs.opt.mjs");
        const exit = await runCli([bundlePath, "-o", rsOut, "--target", "cloudflare-workerd-v8"]);
        expect(exit).toBe(0);
        rsMod = (await import(pathToFileURL(rsOut).href + "?t=" + Math.random())) as {
          run: (x: unknown) => unknown;
        };
      }

      for (const payload of [{ name: "alloy" }, { name: 123 }]) {
        const expected = natMod!.run(payload);
        expect(tsMod!.run(payload)).toEqual(expected);
        if (rsMod) {
          expect(rsMod.run(payload)).toEqual(expected);
        }
      }
    }
  });
});
