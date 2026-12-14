import { expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { preflight } from "../bench/apps/http";
import { databaseVerifier, seedDatabase, jsonServerCases, prepareJsonServer, startJsonServer } from "../bench/apps/json-server";

test("timed JSON Server queries are independent reads with distinct results", () => {
  const timed = jsonServerCases.filter(c => c.timed);
  expect(timed.length).toBeGreaterThanOrEqual(4);
  expect(new Set(timed.map(c => c.path)).size).toBe(timed.length);
  expect(new Set(timed.map(c => c.body)).size).toBe(timed.length);
  for (const c of timed) {
    expect(c.method).toBe("GET");
    expect(c.status).toBe(200);
    expect(c.body).toBeTruthy();
    expect(JSON.stringify(c)).not.toContain(":createdId");
  }
  const page = JSON.parse(timed.find(c => c.path.includes("_page=3"))!.body!);
  expect(page.items).toBe(120);
  expect(page.data.map((p: { score: number }) => p.score)).toEqual([398, 394, 390, 386, 382, 378, 374, 370, 366, 362]);
});

test("one server-assigned ID follows the whole CRUD sequence, including page changes", () => {
  const cases = jsonServerCases.filter(c => !c.timed);
  expect(cases.filter(c => c.generatedId)).toHaveLength(1);
  const creation = cases.find(c => c.generatedId)!;
  expect(creation.status).toBe(201);
  expect(JSON.parse(creation.requestBody!)).not.toHaveProperty("id");
  const reads = cases.filter(c => c.path === "/posts/:createdId");
  expect(reads.map(c => [c.method, c.status])).toEqual([
    ["GET", 200], ["PATCH", 200], ["GET", 200], ["DELETE", 200], ["GET", 404],
  ]);
  expect(reads[0]!.body).toBe(creation.body);
  expect(reads[1]!.body).not.toBe(creation.body);
  expect(reads[2]!.body).toBe(reads[1]!.body);
  expect(reads[3]!.body).toBe(reads[1]!.body);
  const pages = cases.filter(c => c.path.includes("_page=1")).map(c => JSON.parse(c.body!));
  expect(pages.map(p => p.items)).toEqual([121, 120]);
  expect(pages[0].data[0]).toEqual(JSON.parse(creation.body!));
  expect(pages[0].data.slice(1)).toEqual(pages[1].data.slice(0, 9));
});

test("JSON Server rejects shared database state and non-basename entries", async () => {
  const dir = mkdtempSync(join(tmpdir(), "alloykit-json-server-"));
  try {
    await expect(startJsonServer("unused", dir, "../index.mjs")).rejects.toThrow("basename");
    writeFileSync(join(dir, "index.mjs"), "");
    writeFileSync(join(dir, "db.json"), "stale");
    await expect(startJsonServer("unused", dir, "index.mjs")).rejects.toThrow("EEXIST");
    expect(readFileSync(join(dir, "db.json"), "utf8")).toBe("stale");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// A fresh source build fetches pinned packages. Keep the default test run offline.
test.skipIf(process.env.ALLOYKIT_JSON_SERVER_INTEGRATION !== "1")(
  "the upstream server satisfies all probes and persists exactly the expected writes",
  async () => {
    const dir = mkdtempSync(join(tmpdir(), "alloykit-json-server-"));
    try {
      const buildDir = join(dir, "real");
      const alias = join(dir, "alias");
      mkdirSync(buildDir);
      symlinkSync(buildDir, alias, "dir");
      const { file } = await prepareJsonServer(alias);
      const { sources } = JSON.parse(readFileSync(file + ".map", "utf8")) as { sources: string[] };
      expect(sources.length).toBeGreaterThan(1);
      expect(sources.every(path => path.startsWith("../source/"))).toBeTrue();
      const trial = join(dir, "trial");
      cpSync(dirname(file), trial, { recursive: true });
      const server = await startJsonServer(Bun.which("node")!, trial, basename(file));
      try {
        expect(server.url).toMatch(/^http:\/\/127\.0\.0\.1:\d+$/);
        const saved = () => JSON.parse(readFileSync(join(trial, "db.json"), "utf8")).posts;
        const initial = saved();
        let id = "";
        for (const c of jsonServerCases) {
          const response = await fetch(server.url + c.path.replaceAll(":createdId", id), {
            method: c.method, redirect: "manual", signal: AbortSignal.timeout(3000),
            ...(c.requestBody ? { body: c.requestBody, headers: c.requestHeaders! } : {}),
          });
          const body = await response.text();
          expect(response.status).toBe(c.status);
          if (c.generatedId) {
            id = JSON.parse(body).id;
            expect(id).toMatch(/^[A-Za-z0-9_-]{11}$/);
          }
          server.verifyState(c, id);
          const expected = c.body!.replaceAll(":createdId", id);
          expect(body).toBe(expected);
          for (const [key, value] of Object.entries(c.headers ?? {})) {
            expect(response.headers.get(key)).toBe(value);
          }
          if (c.generatedId || c.method === "PATCH") expect(saved()).toEqual([...initial, JSON.parse(expected)]);
        }
        expect(saved()).toEqual(initial);
      } finally {
        await server.close();
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 240_000,
);

test("a matching HTTP response cannot hide a dropped write or an unrelated database change", async () => {
  const dir = mkdtempSync(join(tmpdir(), "alloykit-json-check-"));
  const create = jsonServerCases.find(c => c.generatedId)!;
  const reject = jsonServerCases.find(c => c.status === 400)!;
  let reply = create;
  const server = Bun.serve({
    hostname: "127.0.0.1", port: 0,
    fetch: () => new Response(reply.body!.replaceAll(":createdId", "0123456789a"), {
      status: reply.status, headers: reply.headers!,
    }),
  });
  try {
    seedDatabase(dir);
    const check = () => preflight(server.url.origin, [reply], [], undefined, databaseVerifier(dir));
    await expect(check()).rejects.toThrow("Unexpected database after POST");
    reply = reject;
    expect(await check()).toHaveLength(1);
    const file = join(dir, "db.json");
    const state = JSON.parse(readFileSync(file, "utf8"));
    state.posts.push({ id: "unexpected", category: 1 });
    writeFileSync(file, JSON.stringify(state));
    await expect(check()).rejects.toThrow("Unexpected database after POST");
  } finally {
    await server.stop(true);
    rmSync(dir, { recursive: true, force: true });
  }
});
