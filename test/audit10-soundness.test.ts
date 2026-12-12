/**
 * Permanent adversarial soundness regression suite for Formal Audit #10 (R10-1..R10-18)
 * and real-world post-bundle differential repros.
 *
 * Runs against BOTH the native Rust `alloyc` compiler (`engine: "rust"`) and the
 * TypeScript `@alloykit/alloyc` compiler (`engine: "ts"`), or whichever engine is
 * selected via `ALLOYKIT_ORACLE_ENGINE`.
 *
 * Every test compiles an identical JS/TS bundle twice — native vs post-bundle `alloyc` —
 * and asserts bit-exact runtime equivalence across all 4 compiler passes:
 *   - Group A: Dead library erasure (side-effecting decls, arbitrary calls, class static blocks, live __export)
 *   - Group B: Constant folding (lexical shadowing, alias/delete/destructuring/hoisted-var escape, dead-if var hoisting, spread .includes)
 *   - Group C: Schema AOT (Zod Record __proto__, Number.isFinite, optional key omission, int/int32 bounds, readonly freeze, non-Zod .compile(), Valibot pipe ordering)
 *   - Group D: Hono AOT (body memoization, per-handler param isolation, tryDecodeURI + scalar multi-segment regex, async onError/Set-Cookie/Headers/void-notFound, async Standard Schema v1, missing/hyphenated params & CtxScalarizer shadowing)
 */

import { afterAll, describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { compileBundle, compileBundleAuto } from "@alloykit/alloyc";
import { getOracleEngine } from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const tempDirs: string[] = [];

afterAll(async () => {
  for (const d of tempDirs) {
    await rm(d, { recursive: true, force: true });
  }
});

type EngineUnderTest = "rust" | "ts";

function enginesToRun(): EngineUnderTest[] {
  const env = getOracleEngine();
  if (env === "rust") return ["rust"];
  if (env === "ts-postbundle") return ["ts"];
  // Default `bun test test/` runs BOTH Rust and TS post-bundle engines!
  return ["rust", "ts"];
}

async function runDiff(
  name: string,
  code: string,
  runFn: (mod: any) => Promise<unknown> | unknown,
  opts: { bundleWithEsbuild?: boolean; minifyInput?: boolean; engines?: EngineUnderTest[] } = {},
) {
  const dir = await mkdtemp(join(tmpdir(), `ak-audit10-${name.replace(/\W+/g, "_")}-`));
  tempDirs.push(dir);

  let src = code;
  let sourceMap: string | undefined;
  if (opts.bundleWithEsbuild) {
    const f = join(dir, "entry.ts");
    const b = join(dir, "bundle.mjs");
    await writeFile(f, code, "utf8");
    await esbuild.build({
      entryPoints: [f],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      target: "es2022",
      minify: opts.minifyInput ?? false,
      sourcemap: true,
      outfile: b,
      nodePaths: [join(REPO_ROOT, "node_modules")],
    });
    src = await Bun.file(b).text();
    sourceMap = await Bun.file(`${b}.map`).text();
  }

  const natPath = join(dir, "native.mjs");
  await writeFile(natPath, src, "utf8");
  const natMod = await import(pathToFileURL(natPath).href + "?t=" + Math.random());
  const expected = await runFn(natMod);

  const engines = opts.engines ?? enginesToRun();
  for (const engine of engines) {
    const optPath = join(dir, `opt.${engine}.mjs`);
    const compiled =
      engine === "rust"
        ? (
            await compileBundleAuto(src, {
              filePath: natPath,
              ...(sourceMap ? { sourceMap } : {}),
              target: "cloudflare-workerd-v8",
              minify: true,
              engine: "rust",
            })
          ).code
        : (
            await compileBundle(src, {
              filePath: natPath,
              ...(sourceMap ? { sourceMap } : {}),
              target: "cloudflare-workerd-v8",
              minify: true,
            })
          ).code;

    await writeFile(optPath, compiled, "utf8");
    const optMod = await import(pathToFileURL(optPath).href + "?t=" + Math.random());
    const actual = await runFn(optMod);
    expect(actual).toEqual(expected);
  }
}

describe("Formal Audit #10 soundness regression suite (R10-1..R10-18)", () => {
  test("Group A (erase): R10-1 side-effecting dead declarators, R10-2 user calls, R10-3 class static fields & blocks", async () => {
    await runDiff(
      "R10-1",
      `
      import { Hono } from "hono";
      let side = 0;
      function bump() { side++; return 99; }
      var unusedSide = bump(), liveVal = 42;
      const app = new Hono();
      app.get("/x", (c) => c.json({ side, liveVal }));
      export default app;
      `,
      async (m) => await (await m.default.fetch(new Request("http://l/x"))).json(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-2",
      `
      import { Hono } from "hono";
      let booted = false;
      function bootApp() { booted = true; }
      const reg: Record<string, () => string> = {};
      function register(r: Record<string, () => string>, map: Record<string, () => string>) {
        Object.assign(r, map);
      }
      bootApp();
      register(reg, { hello: () => "world" });
      const app = new Hono();
      app.get("/x", (c) => c.json({ booted, h: reg.hello?.() }));
      export default app;
      `,
      async (m) => await (await m.default.fetch(new Request("http://l/x"))).json(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-3",
      `
      import { Hono } from "hono";
      let ranField = false;
      let ranBlock = false;
      class SideC {
        static x = (ranField = true);
        static { ranBlock = true; }
      }
      const app = new Hono();
      app.get("/x", (c) => c.json({ ranField, ranBlock }));
      export default app;
      `,
      async (m) => await (await m.default.fetch(new Request("http://l/x"))).json(),
      { bundleWithEsbuild: true },
    );
  });

  test("Group B (const_fold): R10-6 shadowing, R10-7 alias/delete/hoisted-var escape, R10-8 dead-if var hoisting, R10-9 spread .includes", async () => {
    await runDiff(
      "R10-6",
      `
      const cfg = { env: "prod" };
      export function f1() { const cfg = { env: "dev" }; return cfg.env; }
      export function f2({ cfg }) { return cfg.env; }
      export function f3() { return cfg.env; }
      export function f4() { try { throw { env: "err" }; } catch (cfg) { return cfg.env; } }
      export function f5() { let out = ""; for (const cfg of [{ env: "loop" }]) out = cfg.env; return out; }
      `,
      (m) => ({ a: m.f1(), b: m.f2({ cfg: { env: "stage" } }), c: m.f3(), d: m.f4(), e: m.f5() }),
    );

    await runDiff(
      "R10-7",
      `
      const cfg = { v: 1, d: 2 };
      const alias = cfg;
      alias.v = 99;
      delete cfg.d;
      function readBefore() { return lateVar.x; }
      const before = (() => { try { return readBefore(); } catch { return "err"; } })();
      var lateVar = { x: 42 };
      export function run() { return { v: cfg.v, hasD: "d" in cfg, before, after: lateVar.x }; }
      `,
      (m) => m.run(),
    );

    await runDiff(
      "R10-8",
      `
      const FLAG = false;
      export function run() {
        if (FLAG) { var hoisted = 1; }
        return typeof hoisted;
      }
      `,
      (m) => m.run(),
    );

    await runDiff(
      "R10-9",
      `
      const ARR = ["a", "b"];
      export function run() { return ARR.includes(...["a", 1]); }
      `,
      (m) => m.run(),
    );
  });

  test("Group C (schema): R10-4b Record __proto__, R10-5a Number.isFinite, R10-5b optional key omission, R10-15a int/int32 bounds, R10-15b readonly freeze, R10-10a non-Zod .compile, R10-10b Valibot pipe ordering", async () => {
    await runDiff(
      "R10-4b",
      `
      import { z } from "zod";
      const S = z.record(z.string(), z.object({ pwn: z.boolean() }));
      export function run() {
        const r = S.safeParse(JSON.parse('{"__proto__":{"pwn":true}}'));
        return { ok: r.success, pwn: (r.data as any)?.pwn, own: Object.prototype.hasOwnProperty.call(r.data, "__proto__") };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-5a",
      `
      import { z } from "zod";
      const S = z.number();
      export function run() {
        return [S.safeParse(1).success, S.safeParse(Infinity).success, S.safeParse(-Infinity).success, S.safeParse(NaN).success];
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-5b",
      `
      import { z } from "zod";
      const S = z.object({ a: z.string(), b: z.string().optional() });
      export function run() {
        const r = S.parse({ a: "hi" });
        return { keys: Object.keys(r), hasB: "b" in r };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-15a",
      `
      import { z } from "zod";
      const S1 = z.int();
      const S2 = z.int32();
      export function run() {
        return [
          S1.safeParse(42).success,
          S1.safeParse(1e20).success,
          S2.safeParse(2147483647).success,
          S2.safeParse(2147483648).success,
          S2.safeParse(-2147483649).success,
        ];
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-15b",
      `
      import { z } from "zod";
      const S = z.object({ a: z.string() }).readonly();
      export function run() {
        const r = S.parse({ a: "ok" });
        return { a: r.a, frozen: Object.isFrozen(r) };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-10a",
      `
      import { z } from "zod";
      const myTool = { compile(s: any) { return { customTag: "MY_TOOL", hasZod: !!s._zod }; } };
      const S = z.object({ a: z.string() });
      export const out = myTool.compile(S);
      `,
      (m) => m.out,
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-10b",
      `
      import * as v from "valibot";
      const S = v.pipe(v.string(), v.minLength(5), v.trim());
      export function run() {
        const r = v.safeParse(S, "  abc  ");
        return { ok: r.success, out: r.success ? r.output : null };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true },
    );
  });

  test("Group D (hono): R10-11 body memo, R10-12a/b/c/d param isolation & decode & scalar regex, R10-13 async onError/Set-Cookie/Headers/void, R10-14 async sValidator, R10-16/17/18 hyphenated/missing params & CtxScalarizer shadowing", async () => {
    await runDiff(
      "R10-11",
      `
      import { Hono } from "hono";
      import { zValidator } from "@hono/zod-validator";
      import { z } from "zod";
      const app = new Hono();
      app.post("/u", zValidator("json", z.object({ name: z.string() })), async (c) => {
        const raw = await c.req.json();
        return c.json({ valid: c.req.valid("json"), raw });
      });
      export default app;
      `,
      async (m) =>
        await (
          await m.default.fetch(
            new Request("http://l/u", {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ name: "leo" }),
            }),
          )
        ).json(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-12a",
      `
      import { Hono } from "hono";
      const app = new Hono();
      app.use("*", async (c, next) => { await next(); });
      app.get("/:id/posts", (c) => c.json({ id: c.req.param("id") }));
      app.get("/users/:id", (c) => c.json({ uid: c.req.param("id") }));
      export default app;
      `,
      async (m) => await (await m.default.fetch(new Request("http://l/users/posts"))).json(),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-12bcd",
      `
      import { Hono } from "hono";
      const app = new Hono();
      app.get("/u/:name", (c) => c.text(c.req.param("name")));
      app.get("/files/:rest{.+}", (c) => c.text(c.req.param("rest")));
      export default app;
      `,
      async (m) => ({
        dec: await (await m.default.fetch(new Request("http://l/u/hello%20world"))).text(),
        bad: await (await m.default.fetch(new Request("http://l/u/%E0%A4%A"))).text(),
        rest: await (await m.default.fetch(new Request("http://l/files/a/b/c.txt"))).text(),
      }),
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-13",
      `
      import { Hono } from "hono";
      const app = new Hono();
      app.use("*", async (c, next) => {
        c.header("set-cookie", "a=1", { append: true });
        c.header("set-cookie", "b=2", { append: true });
        await next();
      });
      app.onError(async (err, c) => {
        await Promise.resolve();
        return c.text("ERR:" + err.message, 502);
      });
      app.notFound((c) => c.text("CUSTOM_NF", 404));
      app.get("/boom", () => { throw new Error("kaboom"); });
      app.get("/hdr", (c) => c.text("ok", { status: 200, headers: new Headers([["x-h", "yes"]]) }));
      app.get("/void", (() => {}) as any);
      export default app;
      `,
      async (m) => {
        const r1 = await m.default.fetch(new Request("http://l/boom"));
        const r2 = await m.default.fetch(new Request("http://l/hdr"));
        const r3 = await m.default.fetch(new Request("http://l/void"));
        return {
          boom: [r1.status, await r1.text()],
          hdr: [r2.status, r2.headers.get("x-h"), r2.headers.getSetCookie?.().length ?? 0],
          voidNf: [r3.status, await r3.text()],
        };
      },
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-14",
      `
      import { Hono } from "hono";
      import { sValidator } from "@hono/standard-validator";
      const asyncSchema: any = {
        "~standard": {
          version: 1,
          vendor: "custom",
          async validate(v: any) {
            await Promise.resolve();
            return typeof v?.x === "string"
              ? { value: { x: v.x.toUpperCase() } }
              : { issues: [{ message: "bad" }] };
          },
        },
      };
      const app = new Hono();
      app.post("/a", sValidator("json", asyncSchema), (c) => c.json(c.req.valid("json")));
      export default app;
      `,
      async (m) => {
        const ok = await m.default.fetch(
          new Request("http://l/a", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ x: "ok" }),
          }),
        );
        const bad = await m.default.fetch(
          new Request("http://l/a", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ x: 123 }),
          }),
        );
        return { ok: [ok.status, await ok.json()], badStatus: bad.status };
      },
      { bundleWithEsbuild: true },
    );

    await runDiff(
      "R10-16-17-18",
      `
      import { Hono } from "hono";
      const app = new Hono();
      app.get("/u/:user-id", (c) => {
        const inner = () => { const c = { json: (x: number) => x + 10 }; return c.json(5); };
        return c.json({
          uid: c.req.param("user-id"),
          missing: c.req.param("other") ?? null,
          inner: inner(),
        });
      });
      export default app;
      `,
      async (m) => await (await m.default.fetch(new Request("http://l/u/leo-42"))).json(),
      { bundleWithEsbuild: true },
    );
  });
});
