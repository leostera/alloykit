/**
 * Permanent adversarial soundness regression suite for Formal Audit #11 (R11-1..R11-10)
 * + Audit #10 P2 edge case (R10-13e).
 *
 * Covers:
 *   - R11-1: Zod Object `__proto__` prototype-pollution safety
 *   - R11-2: `static_zod` string transform/check ordering (`min(5).trim()` vs `trim().min(5)`)
 *   - R11-3: `static_zod` `z.number().int()` safe-integer bounds (`1e20` bypass)
 *   - R11-4: Wrapped `.optional().nullable()` & `.nullable().optional()` absent-key omission
 *   - R11-5: tRPC malformed percent-encoding `?batch=1&input=%E0%A4%A` (no uncaught URIError)
 *   - R11-6: tRPC `createCallerFactory` wrapping raw `Error` in `TRPCError`
 *   - R11-7: `minify.rs` `guard_tdz_hazards` SourceMap V3 line-mapping preservation
 *   - R11-8: Drizzle `$defaultFn` invoked on runtime `undefined` (no NULL PK insert)
 *   - R11-9: Drizzle `better-sqlite3`-shaped sync driver (no `.values()` method)
 *   - R11-10: Drizzle `update().set({ col: undefined })` preserves existing column (no NULL wipe)
 *   - R10-13e: Hono raw `new Response(...)` `Set-Cookie` parity with prior `c.header(..., { append: true })`
 */

import { afterAll, describe, expect, test } from "bun:test";
import { Database } from "bun:sqlite";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { compileBundle, compileBundleAuto } from "@alloykit/alloyc";
import { lookupOriginalPosition, type SourceMapV3 } from "@alloykit/core";
import { getOracleEngine } from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const DRIZZLE_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/drizzle/node_modules");
const TRPC_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/trpc/node_modules");
const SCHEMA_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/schema/node_modules");
const ROOT_NODE_MODULES = join(REPO_ROOT, "node_modules");

const tempDirs: string[] = [];

afterAll(async () => {
  for (const d of tempDirs) {
    await rm(d, { recursive: true, force: true });
  }
});

type EngineUnderTest = "rust" | "ts";

function enginesToRun(): EngineUnderTest[] {
  if (!process.env.ALLOYKIT_ORACLE_ENGINE) return ["rust", "ts"];
  const env = getOracleEngine();
  if (env === "rust") return ["rust"];
  return ["ts"];
}

async function runDiff(
  name: string,
  code: string,
  runFn: (mod: any) => Promise<unknown> | unknown,
  opts: {
    bundleWithEsbuild?: boolean;
    minifyInput?: boolean;
    nodePaths?: string[];
    external?: string[];
    alias?: Record<string, string>;
    engines?: EngineUnderTest[];
  } = {},
) {
  const dir = await mkdtemp(join(tmpdir(), `ak-audit11-${name.replace(/\W+/g, "_")}-`));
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
      external: opts.external ?? [],
      ...(opts.alias ? { alias: opts.alias } : {}),
      nodePaths: opts.nodePaths ?? [ROOT_NODE_MODULES],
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

describe("Formal Audit #11 soundness regression suite (R11-1..R11-10 + R10-13e)", () => {
  test("Schema (R11-1..R11-4): Object __proto__, string check/transform ordering, number().int() bounds, wrapped optional().nullable() absent keys", async () => {
    // R11-1: Object __proto__ prototype-pollution safety
    await runDiff(
      "R11-1",
      `
      import { z } from "zod";
      const S = z.object({ a: z.string(), __proto__: z.any().optional() });
      const S2 = z.object({ a: z.string() });
      export function run() {
        const p = JSON.parse('{"a":"ok","__proto__":{"polluted":true}}');
        const r1 = S.safeParse(p);
        const r2 = S2.safeParse(p);
        return {
          r1Ok: r1.success,
          r1Polluted: (r1.data as any)?.polluted ?? null,
          r2Ok: r2.success,
          r2Polluted: (r2.data as any)?.polluted ?? null,
          globalPolluted: ({} as any).polluted ?? null,
        };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );

    // R11-2: static_zod string check/transform ordering
    await runDiff(
      "R11-2",
      `
      import { z } from "zod";
      const MinThenTrim = z.string().min(5).trim();
      const TrimThenMin = z.string().trim().min(5);
      export function run() {
        return {
          mtt: MinThenTrim.safeParse("  abc  "),
          ttm: TrimThenMin.safeParse("  abc  ").success,
          mttShort: MinThenTrim.safeParse(" ab ").success,
        };
      }
      `,
      (m) => {
        const res = m.run();
        return {
          mttOk: res.mtt.success,
          mttData: res.mtt.success ? res.mtt.data : null,
          ttm: res.ttm,
          mttShort: res.mttShort,
        };
      },
      { bundleWithEsbuild: true, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );

    // R11-3: static_zod z.number().int() safe-integer bounds
    await runDiff(
      "R11-3",
      `
      import { z } from "zod";
      const IntSchema = z.number().int();
      export function run() {
        return [
          IntSchema.safeParse(42).success,
          IntSchema.safeParse(3.14).success,
          IntSchema.safeParse(Number.MAX_SAFE_INTEGER).success,
          IntSchema.safeParse(1e20).success,
          IntSchema.safeParse(-1e20).success,
          IntSchema.safeParse(Infinity).success,
        ];
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );

    // R11-4: wrapped optional().nullable() & nullable().optional() absent-key omission
    await runDiff(
      "R11-4",
      `
      import { z } from "zod";
      const S = z.object({
        a: z.string(),
        b: z.string().optional().nullable(),
        c: z.string().nullable().optional(),
      });
      export function run() {
        const rAbsent = S.safeParse({ a: "hi" });
        const rNull = S.safeParse({ a: "hi", b: null, c: null });
        const rUndef = S.safeParse({ a: "hi", b: undefined, c: undefined });
        return {
          absentOk: rAbsent.success,
          absentKeys: rAbsent.success ? Object.keys(rAbsent.data) : null,
          absentHasB: rAbsent.success ? "b" in rAbsent.data : null,
          absentHasC: rAbsent.success ? "c" in rAbsent.data : null,
          nullOk: rNull.success,
          nullData: rNull.success ? rNull.data : null,
          undefOk: rUndef.success,
        };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, nodePaths: [SCHEMA_NODE_MODULES, ROOT_NODE_MODULES] },
    );
  });

  test("tRPC (R11-5..R11-6): malformed percent-encoding ?batch=1&input=%E0%A4%A & createCallerFactory raw Error wrapping", async () => {
    await runDiff(
      "R11-5-6",
      `
      import { initTRPC, TRPCError } from "@trpc/server";
      import { fetchRequestHandler } from "@trpc/server/adapters/fetch";

      const t = initTRPC.create();
      const appRouter = t.router({
        ping: t.procedure.query(() => "pong"),
        boom: t.procedure.query(() => {
          throw new Error("raw-boom");
        }),
      });
      const createCaller = t.createCallerFactory(appRouter);

      export async function run() {
        // R11-5: malformed percent-encoding must NOT throw uncaught URIError!
        const res = await fetchRequestHandler({
          endpoint: "/trpc",
          req: new Request("http://l/trpc/ping?batch=1&input=%E0%A4%A"),
          router: appRouter,
          createContext: () => ({}),
        });

        // R11-6: createCallerFactory must wrap raw Error in TRPCError(INTERNAL_SERVER_ERROR)
        const caller = createCaller({});
        let errInfo: Record<string, unknown> = {};
        try {
          await caller.boom();
        } catch (e: any) {
          errInfo = {
            isTRPCError: e instanceof TRPCError || e?.name === "TRPCError",
            code: e?.code ?? null,
            message: e?.message ?? null,
            hasCause: e?.cause instanceof Error,
          };
        }
        return { batchMalformedStatus: res.status, errInfo };
      }
      `,
      (m) => m.run(),
      { bundleWithEsbuild: true, nodePaths: [TRPC_NODE_MODULES, ROOT_NODE_MODULES] },
    );
  });

  test("SourceMap (R11-7): minify guard_tdz_hazards preserves SourceMap V3 line mapping", async () => {
    const dir = await mkdtemp(join(tmpdir(), "ak-audit11-R11_7-"));
    tempDirs.push(dir);
    const entry = join(dir, "entry.ts");
    const bundlePath = join(dir, "bundle.mjs");
    const src = [
      `// line 1`,
      `export function triggerTdz() {`,
      `  const read = () => val;`,
      `  let err = "";`,
      `  try { read(); } catch (e) { err = (e as Error).name; }`,
      `  let val = 99;`,
      `  return [err, val];`,
      `}`,
      `export function markerLine() {`,
      `  return "R11_7_MARKER";`,
      `}`,
    ].join("\n");
    await writeFile(entry, src, "utf8");
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      target: "es2022",
      sourcemap: true,
      outfile: bundlePath,
    });
    const bundleCode = await Bun.file(bundlePath).text();
    const bundleMap = await Bun.file(`${bundlePath}.map`).text();

    for (const engine of enginesToRun()) {
      const res =
        engine === "rust"
          ? await compileBundleAuto(bundleCode, {
              filePath: bundlePath,
              sourceMap: bundleMap,
              target: "cloudflare-workerd-v8",
              minify: true,
              engine: "rust",
            })
          : await compileBundle(bundleCode, {
              filePath: bundlePath,
              sourceMap: bundleMap,
              target: "cloudflare-workerd-v8",
              minify: true,
            });

      expect(res.map).toBeDefined();
      const idx = res.code.indexOf("R11_7_MARKER");
      expect(idx).toBeGreaterThan(-1);
      const before = res.code.slice(0, idx);
      const lines = before.split("\n");
      const genLine = lines.length;
      const genCol = lines[lines.length - 1]!.length;
      const orig = lookupOriginalPosition(res.map as SourceMapV3, genLine, genCol);
      expect(orig).not.toBeNull();
      // Original marker is on line 10 of entry.ts (must not shift by TDZ header newlines!)
      expect(orig!.line).toBe(10);
    }
  });

  test("Drizzle (R11-8..R11-10): $defaultFn on runtime undefined, better-sqlite3 sync driver (no .values()), & update().set({ col: undefined })", async () => {
    await runDiff(
      "R11-8-10",
      `
      import { drizzle } from "drizzle-orm/bun-sqlite";
      import { sqliteTable, text } from "drizzle-orm/sqlite-core";
      import { eq } from "drizzle-orm";

      let seq = 0;
      const profiles = sqliteTable("profiles", {
        id: text("id").primaryKey().$defaultFn(() => "gen-" + (++seq)),
        name: text("name").notNull(),
        bio: text("bio"),
      });

      export function run(rawDb: any) {
        seq = 0;
        const db = drizzle(rawDb);
        // R11-8: runtime undefined for PK with $defaultFn must invoke $defaultFn, NOT insert NULL!
        const runtimeUndef: string | undefined = Math.random() < 0 ? "never" : undefined;
        db.insert(profiles).values({ id: runtimeUndef, name: "ada", bio: "original-bio" }).run();

        // R11-10: runtime undefined in update().set(...) must preserve existing bio, NOT wipe to NULL!
        db.update(profiles)
          .set({ name: "ada-v2", bio: runtimeUndef })
          .where(eq(profiles.id, "gen-1"))
          .run();

        return db.select().from(profiles).all();
      }
      `,
      (m) => {
        const sqlite = new Database(":memory:");
        sqlite.exec("CREATE TABLE profiles (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL, bio TEXT)");
        return m.run(sqlite);
      },
      {
        bundleWithEsbuild: true,
        external: ["bun:sqlite"],
        nodePaths: [DRIZZLE_NODE_MODULES, ROOT_NODE_MODULES],
      },
    );

    // R11-9: better-sqlite3-shaped sync driver (exposes .all/.get/.run/.raw, NO .values()!)
    const bsqlStubDir = await mkdtemp(join(tmpdir(), "ak-audit11-bsql-"));
    tempDirs.push(bsqlStubDir);
    const bsqlStub = join(bsqlStubDir, "better-sqlite3.mjs");
    await writeFile(bsqlStub, "export default function BetterSqlite3() { throw new Error('stub'); }\n", "utf8");
    await runDiff(
      "R11-9",
      `
      import { drizzle } from "drizzle-orm/better-sqlite3";
      import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
      import { eq } from "drizzle-orm";

      const items = sqliteTable("items", {
        id: integer("id").primaryKey(),
        label: text("label").notNull(),
      });

      export function run(betterClient: any) {
        const db = drizzle(betterClient);
        db.insert(items).values({ id: 1, label: "bolt" }).run();
        return db.select().from(items).where(eq(items.id, 1)).all();
      }
      `,
      (m) => {
        const sqlite = new Database(":memory:");
        sqlite.exec("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)");
        // Minimal better-sqlite3 adapter wrapping bun:sqlite (specifically NO .values() method!)
        const betterClient = {
          prepare(sql: string) {
            const stmt = sqlite.query(sql);
            let isRaw = false;
            const wrapper = {
              raw(flag = true) {
                isRaw = flag;
                return wrapper;
              },
              all(...params: any[]) {
                const flat = params.length === 1 && Array.isArray(params[0]) ? params[0] : params;
                return isRaw ? stmt.values(...flat) : stmt.all(...flat);
              },
              get(...params: any[]) {
                const flat = params.length === 1 && Array.isArray(params[0]) ? params[0] : params;
                return isRaw ? stmt.values(...flat)[0] : stmt.get(...flat);
              },
              run(...params: any[]) {
                const flat = params.length === 1 && Array.isArray(params[0]) ? params[0] : params;
                return stmt.run(...flat);
              },
            };
            return wrapper;
          },
        };
        return m.run(betterClient);
      },
      {
        bundleWithEsbuild: true,
        external: ["bun:sqlite"],
        alias: { "better-sqlite3": bsqlStub },
        nodePaths: [DRIZZLE_NODE_MODULES, ROOT_NODE_MODULES],
      },
    );
  });

  test("Hono (R10-13e): raw new Response Set-Cookie parity with prior c.header(..., { append: true })", async () => {
    await runDiff(
      "R10-13e",
      `
      import { Hono } from "hono";
      const app = new Hono();
      app.use("*", async (c, next) => {
        c.header("Set-Cookie", "a=1", { append: true });
        c.header("Set-Cookie", "b=2", { append: true });
        await next();
      });
      app.get("/raw", () => new Response("ok", { headers: { "Set-Cookie": "d=4" } }));
      app.get("/ctx", (c) => {
        c.header("Set-Cookie", "c=3", { append: true });
        return c.text("ok");
      });
      export default app;
      `,
      async (m) => {
        const rRaw = await m.default.fetch(new Request("http://l/raw"));
        const rCtx = await m.default.fetch(new Request("http://l/ctx"));
        return {
          raw: rRaw.headers.getSetCookie?.() ?? [],
          ctx: rCtx.headers.getSetCookie?.() ?? [],
        };
      },
      { bundleWithEsbuild: true },
    );
  });
});
