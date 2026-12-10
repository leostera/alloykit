/**
 * Differential oracle tests for @alloykit/drizzle:
 *   1. Full CRUD, WHERE operators, joins, codecs, SQL injection safety, and .toSQL()
 *      parity against native drizzle-orm on real in-memory bun:sqlite
 *   2. Cloudflare D1 driver parity (both .raw() and .all()/.first()/.run() D1 bindings)
 *   3. Postgres dialect ($1/$2 placeholders, pgTable, ilike, jsonb, mock pg client)
 *   4. Graceful onUnsupported: "fallback" on sql`` fragments, dynamic inArray, and
 *      runtime-conditional query builders (including mixed static + dynamic modules)
 *   5. Cross-Library Fusion: Hono + Drizzle D1 with 100% stripping of both libraries
 */

import { describe, expect, test } from "bun:test";
import { Database } from "bun:sqlite";
import { existsSync } from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import {
  AlloyDrizzleUnsupportedError,
  transformDrizzleSource,
} from "../packages/alloykit-drizzle/src/index.js";

const REPO_ROOT = resolve(import.meta.dir, "..");
const DRIZZLE_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/drizzle/node_modules");
const DRIZZLE_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-drizzle/src/runtime.ts");
const HONO_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-hono/src/runtime.ts");

if (!existsSync(join(DRIZZLE_NODE_MODULES, "drizzle-orm"))) {
  throw new Error(
    `Missing upstream drizzle-orm in ${DRIZZLE_NODE_MODULES}. Run: mkdir -p .cache/upstream/drizzle && cd .cache/upstream/drizzle && bun add drizzle-orm`,
  );
}

function assertDrizzleStrippedAndSafe(code: string) {
  expect(code).not.toMatch(/\beval\s*\(/);
  expect(code).not.toMatch(/\bnew\s+Function\b/);
  expect(code).not.toContain("SQLiteSelectBase");
  expect(code).not.toContain("SQLiteDialect");
  expect(code).not.toContain("SQLiteBunSession");
  expect(code).not.toContain("SQLiteD1Session");
  expect(code).not.toContain("PgDialect");
  expect(code).not.toContain("mapResultRow");
  expect(code).not.toContain("entityKind");
}

async function buildDrizzlePair(
  src: string,
  opts: {
    readonly onUnsupported?: "fallback" | "warn" | "error";
    readonly external?: string[];
  } = {},
) {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-drizzle-"));
  const entry = join(dir, "app.ts");
  await writeFile(entry, src);

  const nodePaths = [DRIZZLE_NODE_MODULES, join(REPO_ROOT, "node_modules")];
  const external = opts.external ?? ["bun:sqlite"];
  const diagnostics: Array<{ adapter: string; kind: string; site: string; reason?: string }> = [];

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths,
      external,
      write: false,
    }),
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths,
      external,
      alias: {
        "@alloykit/drizzle/runtime": DRIZZLE_RUNTIME,
        "@alloykit/hono/runtime": HONO_RUNTIME,
      },
      write: false,
      plugins: [
        alloykitEsbuild({
          onUnsupported: opts.onUnsupported ?? "error",
          drizzleRuntimeModule: "@alloykit/drizzle/runtime",
          onDiagnostic: (d) =>
            diagnostics.push({ adapter: "@alloykit/drizzle", kind: d.kind, site: d.site, ...(d.reason ? { reason: d.reason } : {}) }),
        }),
      ],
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
}

/** In-memory bun:sqlite-backed Cloudflare D1 binding simulator (supports both .raw() and .all()/.first()/.run()). */
function createD1FromSqlite(sqlite: Database, withRaw = true) {
  return {
    prepare(sql: string) {
      const makeBound = (params: unknown[]) => {
        const stmt = sqlite.prepare(sql);
        const bound: Record<string, unknown> = {
          async all() {
            const results = stmt.all(...(params as any[]));
            return { results, success: true, meta: {} };
          },
          async first() {
            const row = stmt.get(...(params as any[]));
            return row ?? null;
          },
          async run() {
            const info = stmt.run(...(params as any[]));
            return { results: [], success: true, meta: { changes: info.changes, last_row_id: info.lastInsertRowid } };
          },
        };
        if (withRaw) {
          bound.raw = async () => stmt.values(...(params as any[]));
        }
        return bound;
      };
      return {
        bind(...params: unknown[]) {
          return makeBound(params);
        },
        ...makeBound([]),
      };
    },
  };
}

function setupSchema(sqlite: Database) {
  sqlite.run(`
    CREATE TABLE users (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      email TEXT NOT NULL UNIQUE,
      display_name TEXT,
      role TEXT NOT NULL DEFAULT 'member',
      age INTEGER NOT NULL DEFAULT 0,
      is_active INTEGER NOT NULL DEFAULT 1,
      created_at INTEGER,
      updated_ms INTEGER,
      meta TEXT
    );
    CREATE TABLE posts (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      user_id INTEGER NOT NULL,
      title TEXT NOT NULL,
      views INTEGER NOT NULL DEFAULT 0
    );
  `);
}

describe("@alloykit/drizzle differential oracle", () => {
  test("bun:sqlite full CRUD, WHERE operators, joins, codecs, SQL injection safety, and zero drizzle-orm bundle", async () => {
    const src = `
      import { drizzle } from "drizzle-orm/bun-sqlite";
      import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
      import {
        eq, ne, gt, gte, lt, lte, and, or, not,
        isNull, isNotNull, inArray, notInArray, like, notLike,
        between, notBetween, asc, desc
      } from "drizzle-orm";

      const users = sqliteTable("users", {
        id: integer("id").primaryKey({ autoIncrement: true }),
        email: text("email").notNull(),
        displayName: text("display_name"),
        role: text("role").notNull().default("member"),
        age: integer("age").notNull().default(0),
        isActive: integer("is_active", { mode: "boolean" }).notNull().default(true),
        createdAt: integer("created_at", { mode: "timestamp" }),
        updatedMs: integer("updated_ms", { mode: "timestamp_ms" }),
        meta: text("meta", { mode: "json" }),
      });

      const posts = sqliteTable("posts", {
        id: integer("id").primaryKey({ autoIncrement: true }),
        userId: integer("user_id").notNull(),
        title: text("title").notNull(),
        views: integer("views").notNull().default(0),
      });

      export async function runSuite(sqlite: any) {
        const db = drizzle(sqlite);

        const ts1 = new Date("2025-01-15T12:30:00.000Z");
        const ts2 = new Date("2025-06-01T08:00:00.250Z");

        // 1. Insert with defaults, codecs, returning full & partial
        const ins1 = db.insert(users).values({
          email: "alice@acme.com",
          displayName: "Alice",
          role: "admin",
          age: 30,
          isActive: true,
          createdAt: ts1,
          updatedMs: ts2,
          meta: { tier: "pro", tags: ["a", "b"] },
        }).returning().all();

        const insBatch = db.insert(users).values([
          { email: "bob@acme.com", displayName: null, age: 22, isActive: false, meta: null },
          { email: "carol@beta.io", displayName: "Carol", role: "editor", age: 41, isActive: true },
        ]).returning({ id: users.id, email: users.email, role: users.role }).all();

        // onConflictDoNothing
        const conflictRun = db.insert(users).values({
          email: "alice@acme.com",
          age: 99,
        }).onConflictDoNothing().run();

        // Insert posts
        db.insert(posts).values([
          { userId: ins1[0]!.id, title: "Hello AlloyKit", views: 100 },
          { userId: ins1[0]!.id, title: "Zero Overhead SQL", views: 250 },
          { userId: insBatch[1]!.id, title: "Edge Workers", views: 50 },
        ]).run();

        // 2. SQL + params comparison via .toSQL()
        const sqlChecks = {
          selectAll: db.select().from(users).toSQL(),
          selectProj: db.select({ id: users.id, name: users.displayName })
            .from(users)
            .where(and(eq(users.isActive, true), gte(users.age, 25)))
            .orderBy(desc(users.age), asc(users.id))
            .limit(5)
            .offset(0)
            .toSQL(),
          selectComplex: db.select().from(users).where(
            or(
              isNull(users.displayName),
              not(eq(users.age, 30)),
              inArray(users.id, [1, 2]),
              notInArray(users.id, [99]),
              like(users.email, "%@acme.com"),
              notLike(users.email, "%spam%"),
              between(users.age, 20, 35),
              notBetween(users.age, 100, 200),
            ),
          ).toSQL(),
          emptyIn: db.select().from(users).where(inArray(users.id, [])).toSQL(),
          emptyNotIn: db.select().from(users).where(notInArray(users.id, [])).toSQL(),
          joinSql: db.select({ email: users.email, title: posts.title })
            .from(posts)
            .innerJoin(users, eq(posts.userId, users.id))
            .where(gt(posts.views, 60))
            .orderBy(desc(posts.views))
            .toSQL(),
        };

        // 3. Real query executions (sync .all/.get/.values + await)
        const allUsers = await db.select().from(users).orderBy(users.id);
        const activeAdults = db.select({ id: users.id, email: users.email, active: users.isActive })
          .from(users)
          .where(and(eq(users.isActive, true), gte(users.age, 25), lte(users.age, 45)))
          .orderBy(desc(users.age), asc(users.id))
          .limit(10)
          .offset(0)
          .all();

        const oneUser = db.select().from(users).where(eq(users.email, "alice@acme.com")).get();
        const missingUser = db.select().from(users).where(eq(users.id, 9999)).get();
        const distinctRoles = db.selectDistinct({ role: users.role }).from(users).orderBy(asc(users.role)).all();
        const rawVals = db.select({ id: users.id, email: users.email }).from(users).orderBy(asc(users.id)).values();

        const nullNames = db.select({ email: users.email }).from(users).where(isNull(users.displayName)).all();
        const nonNullNames = db.select({ email: users.email }).from(users).where(isNotNull(users.displayName)).orderBy(asc(users.id)).all();
        const inEmptyRes = db.select().from(users).where(inArray(users.id, [])).all();
        const notInEmptyRes = db.select({ id: users.id }).from(users).where(notInArray(users.id, [])).orderBy(asc(users.id)).all();
        const inListRes = db.select({ id: users.id, email: users.email }).from(users).where(inArray(users.id, [ins1[0]!.id, insBatch[0]!.id])).orderBy(asc(users.id)).all();
        const neRes = db.select({ email: users.email }).from(users).where(and(ne(users.role, "admin"), lt(users.age, 30))).all();
        const betweenRes = db.select({ email: users.email }).from(users).where(between(users.age, 25, 45)).orderBy(asc(users.age)).all();

        // 4. Inner Join & Left Join & nested projection
        const innerJoined = db.select({ email: users.email, title: posts.title, views: posts.views })
          .from(posts)
          .innerJoin(users, eq(posts.userId, users.id))
          .where(gt(posts.views, 60))
          .orderBy(desc(posts.views))
          .all();

        const nestedJoined = db.select({
          author: { id: users.id, email: users.email },
          article: { title: posts.title, views: posts.views },
        })
          .from(posts)
          .innerJoin(users, eq(posts.userId, users.id))
          .orderBy(asc(posts.id))
          .all();

        const leftJoined = db.select({ email: users.email, title: posts.title })
          .from(users)
          .leftJoin(posts, eq(users.id, posts.userId))
          .orderBy(asc(users.id), asc(posts.id))
          .all();

        // 5. SQL Injection resilience test (adversarial payloads strictly parameterized)
        const evilEmail = "alice@acme.com' OR '1'='1'; DROP TABLE users; --";
        const evilSelect = db.select().from(users).where(eq(users.email, evilEmail)).all();
        const evilInsert = db.insert(users).values({
          email: "'; DROP TABLE posts; --",
          displayName: "Robert'); DROP TABLE users;--",
          age: 19,
        }).returning({ id: users.id, email: users.email, displayName: users.displayName }).all();

        // 6. Update + Delete with returning
        const updated = db.update(users)
          .set({ displayName: "Alice Updated", isActive: false, meta: { tier: "enterprise" } })
          .where(eq(users.id, ins1[0]!.id))
          .returning({ id: users.id, displayName: users.displayName, isActive: users.isActive, meta: users.meta })
          .all();

        const deleted = db.delete(users)
          .where(eq(users.id, evilInsert[0]!.id))
          .returning({ id: users.id, email: users.email })
          .all();

        const remainingCount = db.select({ id: users.id }).from(users).orderBy(asc(users.id)).all();

        return {
          ins1,
          insBatch,
          conflictChanges: conflictRun.changes,
          sqlChecks,
          allUsers,
          activeAdults,
          oneUser,
          missingUser,
          distinctRoles,
          rawVals,
          nullNames,
          nonNullNames,
          inEmptyRes,
          notInEmptyRes,
          inListRes,
          neRes,
          betweenRes,
          innerJoined,
          nestedJoined,
          leftJoined,
          evilSelect,
          evilInsert,
          updated,
          deleted,
          remainingCount,
        };
      }
    `;

    const pair = await buildDrizzlePair(src);
    try {
      assertDrizzleStrippedAndSafe(pair.compiledCode);
      // Compiled bundle should be dramatically smaller than native drizzle-orm!
      expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length / 5);

      const dbNative = new Database(":memory:");
      const dbCompiled = new Database(":memory:");
      setupSchema(dbNative);
      setupSchema(dbCompiled);

      const [nativeOut, compiledOut] = await Promise.all([
        pair.nativeMod.runSuite(dbNative),
        pair.compiledMod.runSuite(dbCompiled),
      ]);

      expect(compiledOut).toEqual(nativeOut);
      expect(compiledOut.evilSelect).toEqual([]);
      expect(compiledOut.remainingCount.length).toBe(3);
    } finally {
      await pair.cleanup();
    }
  });

  test("Cloudflare D1 driver parity (both .raw() and .all()/.first()/.run() bindings) with 100% stripping", async () => {
    const src = `
      import { drizzle } from "drizzle-orm/d1";
      import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
      import { eq, desc, and, gt } from "drizzle-orm";

      const users = sqliteTable("users", {
        id: integer("id").primaryKey({ autoIncrement: true }),
        email: text("email").notNull(),
        displayName: text("display_name"),
        age: integer("age").notNull().default(0),
        isActive: integer("is_active", { mode: "boolean" }).notNull().default(true),
        meta: text("meta", { mode: "json" }),
      });

      export async function runD1(d1Binding: any) {
        const db = drizzle(d1Binding);

        const ins = await db.insert(users).values({
          email: "d1@cf.dev",
          displayName: "Worker",
          age: 28,
          isActive: true,
          meta: { region: "lhr" },
        }).returning().all();

        await db.insert(users).values({
          email: "d2@cf.dev",
          displayName: "Edge",
          age: 35,
          isActive: false,
        }).run();

        const one = await db.select({ id: users.id, email: users.email, name: users.displayName, active: users.isActive, meta: users.meta })
          .from(users)
          .where(eq(users.id, ins[0]!.id))
          .limit(1)
          .get();

        const missing = await db.select().from(users).where(eq(users.id, 999)).get();

        const list = await db.select({ email: users.email, age: users.age, active: users.isActive })
          .from(users)
          .where(and(gt(users.age, 20)))
          .orderBy(desc(users.age));

        const upd = await db.update(users)
          .set({ displayName: "Worker v2" })
          .where(eq(users.id, ins[0]!.id))
          .returning({ id: users.id, displayName: users.displayName })
          .all();

        const delRun = await db.delete(users).where(eq(users.email, "d2@cf.dev")).run();

        return { ins, one, missing, list, upd, delSuccess: delRun.success };
      }
    `;

    const pair = await buildDrizzlePair(src);
    try {
      assertDrizzleStrippedAndSafe(pair.compiledCode);

      // Test 1: Real D1-compatible binding with .raw()
      const s1 = new Database(":memory:");
      const s2 = new Database(":memory:");
      setupSchema(s1);
      setupSchema(s2);
      const [nOut, cOut] = await Promise.all([
        pair.nativeMod.runD1(createD1FromSqlite(s1, true)),
        pair.compiledMod.runD1(createD1FromSqlite(s2, true)),
      ]);
      expect(cOut).toEqual(nOut);

      // Test 2: Compiled bundle ALSO works on minimal D1 bindings exposing only .all()/.first()/.run()!
      const s3 = new Database(":memory:");
      setupSchema(s3);
      const cObjOut = await pair.compiledMod.runD1(createD1FromSqlite(s3, false));
      expect(cObjOut).toEqual(nOut);
    } finally {
      await pair.cleanup();
    }
  });

  test("Postgres dialect ($1/$2 placeholders, pgTable, ilike, jsonb, mock pg client) parity & stripping", async () => {
    const src = `
      import { drizzle } from "drizzle-orm/postgres-js";
      import { pgTable, serial, text, integer, boolean, jsonb } from "drizzle-orm/pg-core";
      import { eq, and, ilike, inArray, desc } from "drizzle-orm";

      const accounts = pgTable("accounts", {
        id: serial("id").primaryKey(),
        email: text("email").notNull(),
        displayName: text("display_name"),
        age: integer("age").notNull(),
        active: boolean("active").notNull().default(true),
        prefs: jsonb("prefs"),
      });

      export async function runPg(pgClient: any) {
        const db = drizzle(pgClient);
        const qSelect = db.select({ id: accounts.id, name: accounts.displayName, active: accounts.active, prefs: accounts.prefs })
          .from(accounts)
          .where(and(eq(accounts.active, true), ilike(accounts.email, "%@cf.dev"), inArray(accounts.age, [20, 30])))
          .orderBy(desc(accounts.id))
          .limit(10)
          .offset(2)
          .toSQL();

        const qInsert = db.insert(accounts)
          .values({ email: "pg@cf.dev", age: 31, prefs: { theme: "dark" } })
          .returning({ id: accounts.id, email: accounts.email })
          .toSQL();

        const qUpdate = db.update(accounts)
          .set({ displayName: "Updated", active: false })
          .where(eq(accounts.id, 7))
          .returning()
          .toSQL();

        const qDelete = db.delete(accounts)
          .where(eq(accounts.id, 7))
          .toSQL();

        const rows = await db.select({ id: accounts.id, name: accounts.displayName, prefs: accounts.prefs })
          .from(accounts)
          .where(eq(accounts.id, 42));

        return { qSelect, qInsert, qUpdate, qDelete, rows };
      }
    `;

    // Transform directly and verify compiled SQL matches Drizzle PgDialect 1:1
    const transformed = transformDrizzleSource(src, "pg-app.ts", {
      runtimeModule: DRIZZLE_RUNTIME,
      onUnsupported: "error",
    });
    expect(transformed).not.toBeNull();
    expect(transformed!.compiledQueries).toBe(5);
    assertDrizzleStrippedAndSafe(transformed!.code);
    expect(transformed!.code).not.toContain("drizzle-orm");

    // Bundle compiled module and run against a mock postgres-js client
    const dir = await mkdtemp(join(tmpdir(), "alloykit-drizzle-pg-"));
    try {
      const entry = join(dir, "pg-compiled.ts");
      await writeFile(entry, transformed!.code);
      const res = await esbuild.build({
        entryPoints: [entry],
        bundle: true,
        format: "esm",
        platform: "neutral",
        write: false,
      });
      const outPath = join(dir, "pg.mjs");
      await writeFile(outPath, res.outputFiles![0]!.text);
      const mod = await import(pathToFileURL(outPath).href);

      const captured: Array<{ sql: string; params: unknown[] }> = [];
      const mockPg = {
        async unsafe(sql: string, params: unknown[]) {
          captured.push({ sql, params });
          return [{ id: 42, display_name: "Ada", prefs: { theme: "dark" } }];
        },
      };

      const out = await mod.runPg(mockPg);
      expect(out.qSelect).toEqual({
        sql: 'select "id", "display_name", "active", "prefs" from "accounts" where ("accounts"."active" = $1 and "accounts"."email" ilike $2 and "accounts"."age" in ($3, $4)) order by "accounts"."id" desc limit $5 offset $6',
        params: [true, "%@cf.dev", 20, 30, 10, 2],
      });
      expect(out.qInsert).toEqual({
        sql: 'insert into "accounts" ("id", "email", "display_name", "age", "active", "prefs") values (default, $1, default, $2, default, $3) returning "id", "email"',
        params: ["pg@cf.dev", 31, '{"theme":"dark"}'],
      });
      expect(out.qUpdate).toEqual({
        sql: 'update "accounts" set "display_name" = $1, "active" = $2 where "accounts"."id" = $3 returning "id", "email", "display_name", "age", "active", "prefs"',
        params: ["Updated", false, 7],
      });
      expect(out.qDelete).toEqual({
        sql: 'delete from "accounts" where "accounts"."id" = $1',
        params: [7],
      });
      expect(captured).toEqual([
        { sql: 'select "id", "display_name", "prefs" from "accounts" where "accounts"."id" = $1', params: [42] },
      ]);
      expect(out.rows).toEqual([{ id: 42, name: "Ada", prefs: { theme: "dark" } }]);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("Graceful onUnsupported: 'fallback' for dynamic sql`` fragments, dynamic inArray, and conditional builders", async () => {
    const src = `
      import { drizzle } from "drizzle-orm/bun-sqlite";
      import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
      import { eq, inArray, sql } from "drizzle-orm";

      const users = sqliteTable("users", {
        id: integer("id").primaryKey({ autoIncrement: true }),
        email: text("email").notNull(),
        displayName: text("display_name"),
        age: integer("age").notNull().default(0),
      });

      export function runMixed(sqlite: any, ids: number[], filterByAge: boolean) {
        const db = drizzle(sqlite);

        // Static insert & select -> COMPILED to direct driver calls!
        db.insert(users).values([
          { email: "a@x.io", displayName: "A", age: 20 },
          { email: "b@x.io", displayName: "B", age: 40 },
        ]).run();
        const staticGet = db.select({ id: users.id, email: users.email }).from(users).where(eq(users.email, "a@x.io")).get();

        // 1. Dynamic sql\`\` fragment -> FALLBACK to native Drizzle!
        const sqlFrag = db.select().from(users).where(sql\`\${users.age} > 25\`).all();

        // 2. Dynamic-length inArray -> FALLBACK to native Drizzle!
        const dynIn = db.select({ email: users.email }).from(users).where(inArray(users.id, ids)).all();

        // 3. Runtime-conditional builder -> FALLBACK to native Drizzle!
        let qb: any = db.select({ email: users.email }).from(users);
        if (filterByAge) {
          qb = qb.where(eq(users.age, 40));
        }
        const condRes = qb.all();

        return { staticGet, sqlFrag, dynIn, condRes };
      }
    `;

    // onUnsupported: "error" MUST throw AlloyDrizzleUnsupportedError
    expect(() =>
      transformDrizzleSource(src, "mixed.ts", { onUnsupported: "error" }),
    ).toThrow(AlloyDrizzleUnsupportedError);

    // onUnsupported: "fallback" compiles the 2 static queries and falls back cleanly on the 3 dynamic ones
    const pair = await buildDrizzlePair(src, { onUnsupported: "fallback" });
    try {
      const compiledCount = pair.diagnostics.filter((d) => d.kind === "compiled").length;
      const fallbackCount = pair.diagnostics.filter((d) => d.kind === "fallback").length;
      expect(compiledCount).toBe(2);
      expect(fallbackCount).toBeGreaterThanOrEqual(3);

      const s1 = new Database(":memory:");
      const s2 = new Database(":memory:");
      setupSchema(s1);
      setupSchema(s2);

      const nOut = pair.nativeMod.runMixed(s1, [1, 2], true);
      const cOut = pair.compiledMod.runMixed(s2, [1, 2], true);
      expect(cOut).toEqual(nOut);
    } finally {
      await pair.cleanup();
    }
  });

  test("Cross-Library Fusion: Hono + Drizzle D1 strips BOTH hono and drizzle-orm 100%", async () => {
    const src = `
      import { Hono } from "hono";
      import { drizzle } from "drizzle-orm/d1";
      import { sqliteTable, integer, text } from "drizzle-orm/sqlite-core";
      import { eq } from "drizzle-orm";

      const users = sqliteTable("users", {
        id: integer("id").primaryKey({ autoIncrement: true }),
        email: text("email").notNull(),
        displayName: text("display_name"),
        age: integer("age").notNull().default(0),
      });

      const app = new Hono<{ Bindings: { DB: any } }>();

      app.get("/users/:id", async (c) => {
        const db = drizzle(c.env.DB);
        const user = await db.select({ id: users.id, email: users.email, name: users.displayName })
          .from(users)
          .where(eq(users.id, Number(c.req.param("id"))))
          .limit(1)
          .get();
        if (!user) return c.json({ error: "not_found" }, 404);
        return c.json(user);
      });

      app.post("/users", async (c) => {
        const body = await c.req.json();
        const db = drizzle(c.env.DB);
        const rows = await db.insert(users)
          .values({ email: body.email, displayName: body.name, age: body.age })
          .returning({ id: users.id, email: users.email })
          .all();
        return c.json(rows[0], 201);
      });

      export default app;
    `;

    const pair = await buildDrizzlePair(src);
    try {
      assertDrizzleStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledCode).not.toContain("RegExpRouter");
      expect(pair.compiledCode).not.toContain("HonoBase");

      const sNative = new Database(":memory:");
      const sCompiled = new Database(":memory:");
      setupSchema(sNative);
      setupSchema(sCompiled);
      const envNative = { DB: createD1FromSqlite(sNative, true) };
      const envCompiled = { DB: createD1FromSqlite(sCompiled, true) };

      const reqs = [
        new Request("http://localhost/users", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ email: "fused@cf.dev", name: "Fused", age: 29 }),
        }),
        new Request("http://localhost/users/1"),
        new Request("http://localhost/users/999"),
      ];

      for (const req of reqs) {
        const [nRes, cRes] = await Promise.all([
          pair.nativeMod.default.fetch(req.clone(), envNative),
          pair.compiledMod.default.fetch(req.clone(), envCompiled),
        ]);
        expect(cRes.status).toBe(nRes.status);
        expect(await cRes.text()).toBe(await nRes.text());
      }
    } finally {
      await pair.cleanup();
    }
  });
});
