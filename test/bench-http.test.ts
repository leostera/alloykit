import { expect, test } from "bun:test";
import { readFileSync, unlinkSync, rmdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { summarizeHttp } from "../bench/apps/statistics";
import { measureHttp, preflight, timedReads, type HttpCase, type HttpServer, type ResponseData } from "../bench/apps/http";

async function loopback(
  fetch: (req: Request) => Response | Promise<Response>,
  run: (server: HttpServer) => Promise<void>,
) {
  const startedAt = performance.now();
  const server = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch });
  const close = async () => { await server.stop(true); };
  try {
    await run({
      url: server.url.origin, startedAt, readyMs: performance.now() - startedAt, pid: process.pid, close,
    });
  } finally {
    await close();
  }
}

const get: HttpCase = { method: "GET", path: "/one", status: 200, body: "café", timed: true };
const create: HttpCase = {
  method: "POST", path: "/records", generatedId: true, status: 201,
  requestHeaders: { "content-type": "application/json" }, requestBody: '{"name":"sample"}',
  body: '{"id":":createdId"}', headers: { location: "/records/:createdId" },
};
const read: HttpCase = { method: "GET", path: "/records/:createdId", status: 200, body: create.body! };

test("preflight retains raw responses while matching server-generated IDs and HTTP dates", async () => {
  const seen: string[] = [];
  let id = "abcdef123_-";
  let date = "Fri, 01 Jan 2021 00:00:00 GMT";
  await loopback(async req => {
    seen.push(new URL(req.url).pathname);
    if (req.method === "POST" &&
        (req.headers.get("content-type") !== "application/json" || await req.text() !== create.requestBody)) {
      return new Response("Wrong request", { status: 400 });
    }
    return Response.json({ id }, {
      status: req.method === "POST" ? 201 : 200, headers: { date, location: "/records/" + id },
    });
  }, async ({ url }) => {
    const raw: ResponseData[] = [];
    const reference = await preflight(url, [create, read], raw);
    expect(raw[0]!.headers.date).toBe(date);
    expect(raw[1]!.headers.location).toBe("/records/" + id);
    expect(raw[1]!.body).toBe(JSON.stringify({ id }));
    expect(reference[0]!.headers.date).toBe("<date>");
    expect(reference[1]!.body).toBe(read.body!);
    id = "QWERTY789_0";
    date = "Sat, 02 Jan 2021 00:00:00 GMT";
    const candidate: ResponseData[] = [];
    expect(await preflight(url, [create, read], candidate, reference)).toEqual(reference);
    expect(candidate[0]!.headers.date).toBe(date);
    expect(candidate[1]!.body).toBe(JSON.stringify({ id }));
    expect(seen).toEqual(["/records", "/records/abcdef123_-", "/records", "/records/QWERTY789_0"]);
  });
});

test("preflight rejects malformed or repeated IDs, unresolved paths and invalid dates", async () => {
  let id = "short";
  let date = "Fri, 01 Jan 2021 00:00:00 GMT";
  await loopback(() => Response.json({ id }, {
    status: 201, headers: { date, location: "/records/" + id },
  }), async ({ url }) => {
    const raw: ResponseData[] = [];
    await expect(preflight(url, [read], raw)).rejects.toThrow("resolved loopback");
    expect(raw).toHaveLength(0);
    await expect(preflight(url, [create], raw)).rejects.toThrow("Invalid generated ID");
    expect(raw[0]!.body).toBe('{"id":"short"}');
    id = "abcdefghijk";
    await expect(preflight(url, [create, create], [])).rejects.toThrow("Invalid generated ID");
    date = "not an HTTP date";
    await expect(preflight(url, [create], [])).rejects.toThrow("Invalid HTTP date");
  });
});

test("redirects are observed directly and cannot send the client off the loopback origin", async () => {
  const seen: string[] = [];
  await loopback(req => {
    seen.push(new URL(req.url).pathname);
    return new Response(null, { status: 302, headers: { location: "/destination" } });
  }, async server => {
    const { url } = server;
    const redirect = { ...get, status: 302, body: "", headers: { location: "/destination" } };
    const expected = await preflight(url, [redirect], []);
    await measureHttp(server, [redirect], expected, 0, 1);
    await expect(preflight(url, [{ ...get, path: "//localhost/other" }], [])).rejects.toThrow("resolved loopback");
    expect(seen).toEqual(["/one", "/one", "/one"]);
  });
});

test("preflight checks specified headers and exact bodies, then compares all other response fields", async () => {
  let version = "v1";
  await loopback(() => new Response("café", { headers: { "x-version": version } }), async ({ url }) => {
    const expected = await preflight(url, [get], []);
    for (const mismatch of [{ status: 404 }, { body: "cafe" }, { headers: { "x-version": "v2" } }]) {
      await expect(preflight(url, [{ ...get, ...mismatch }], [])).rejects.toThrow("Unexpected response");
    }
    version = "v2";
    const raw: ResponseData[] = [];
    await expect(preflight(url, [get], raw, expected)).rejects.toThrow("Parity failed");
    expect(raw[0]!.headers["x-version"]).toBe(version);
    await expect(preflight(url, [get], [], [])).rejects.toThrow("Incomplete reference");
  });
});

test("an ID returned by POST must be the one on every subsequent read", async () => {
  const id = "same-record";
  await loopback(req => {
    if (req.method === "POST") {
      return Response.json({ id }, { status: 201, headers: { location: "/records/" + id } });
    }
    return Response.json({ id: "wrong-value" });
  }, async ({ url }) => {
    const raw: ResponseData[] = [];
    await expect(preflight(url, [create, read], raw)).rejects.toThrow("Unexpected response");
    expect(raw[1]!.body).toBe('{"id":"wrong-value"}');
  });
});

test("invalid UTF-8 and a leading byte-order mark cannot silently match an exact body", async () => {
  let payload = new Uint8Array([0xff]);
  await loopback(() => new Response(payload), async ({ url }) => {
    await expect(preflight(url, [{ ...get, body: "�" }], [])).rejects.toThrow();
    payload = new Uint8Array([0xef, 0xbb, 0xbf, 0x61]);
    await expect(preflight(url, [{ ...get, body: "a" }], [])).rejects.toThrow("Unexpected response");
  });
});

test("timed reads require independent GETs with exact bodies before mutations", () => {
  const head = { ...get, method: "HEAD", timed: false };
  expect(timedReads([head, get, { ...get, body: "" }, create])).toEqual([1, 2]);
  expect(() => timedReads([create])).toThrow("No timed reads");
  for (const cases of [
    [create, get], [{ ...head, timed: true }], [{ ...read, timed: true }], [{ ...create, timed: true }],
    [{ method: "GET", path: "/", status: 200, contains: "partial", timed: true }],
  ]) expect(() => timedReads(cases)).toThrow("Timed requests must be GETs");
});

test("timing counts UTF-8 bytes and only measured reads, excluding cold, warmup and preflight", async () => {
  const seen: string[] = [];
  const cases = [get, { ...get, path: "/skip", timed: false }, { ...get, path: "/two", body: "⟁" }];
  await loopback(req => {
    const path = new URL(req.url).pathname;
    seen.push(path);
    return new Response(path === "/two" ? "⟁" : "café");
  }, async server => {
    const expected = await preflight(server.url, cases, []);
    seen.length = 0;
    const result = await measureHttp(server, cases, expected, 1, 2);
    expect(seen).toEqual(["/one", "/one", "/two", "/one", "/two", "/one", "/two"]);
    expect(result.latencyUs).toHaveLength(4);
    expect(result.bytes).toBe(2 * Buffer.byteLength("café⟁"));
  });
});

test("responses changing only on the second measured request invalidate the trial", async () => {
  for (const drift of ["body", "header"]) {
    let n = 0;
    await loopback(() => {
      const changed = ++n === 5; // preflight, cold, warmup, sample 1, sample 2
      return new Response(changed && drift === "body" ? "stale" : "café", {
        headers: { "x-version": changed && drift === "header" ? "v2" : "v1" },
      });
    }, async server => {
      const expected = await preflight(server.url, [get], []);
      await expect(measureHttp(server, [get], expected, 1, 2)).rejects.toThrow(
        drift === "body" ? "Unexpected response" : "Timed response changed",
      );
      expect(n).toBe(5);
    });
  }
});

test("a literal ID placeholder cannot masquerade as the generated ID in a body or header", async () => {
  const id = "abc_def-123";
  for (const field of ["header", "body"]) {
    await loopback(req => {
      if (req.method === "POST") {
        return Response.json({ id }, { status: 201, headers: { location: "/records/" + id } });
      }
      return Response.json({ id: field === "body" ? ":createdId" : id }, {
        headers: { location: "/records/" + (field === "header" ? ":createdId" : id) },
      });
    }, async ({ url }) => {
      const followUp = { ...read, headers: { location: "/records/:createdId" } };
      await expect(preflight(url, [create, followUp], [])).rejects.toThrow("Reserved ID marker");
    });
  }
});

test("invalid cycle counts fail before a cold read", async () => {
  let hits = 0;
  await loopback(() => {
    hits++;
    return new Response("café");
  }, async server => {
    const expected = await preflight(server.url, [get], []);
    for (const [warmup, cycles] of [[-1, 1], [0.5, 1], [0, 0], [1, -1], [0, 1.5], [0, NaN]] as const) {
      await expect(measureHttp(server, [get], expected, warmup, cycles)).rejects.toThrow("Invalid cycle count");
    }
    expect(hits).toBe(1);
  });
});

test("a missing compiler blocks both HTTP rows before any upstream installation", () => {
  const result = Bun.spawnSync([process.execPath, "bench/http.ts", "--smoke"], {
    cwd: join(import.meta.dir, ".."), env: { ...process.env, ALLOYC_BIN: join(import.meta.dir, "absent-alloyc") },
    stderr: "pipe", stdout: "pipe",
  });
  expect(result.exitCode).toBe(1);
  const path = result.stdout.toString().split("\n")[0]!;
  expect(path).toStartWith(join(import.meta.dir, "../bench/results/runs/"));
  const report = JSON.parse(readFileSync(path, "utf8"));
  unlinkSync(path);
  rmdirSync(dirname(path));
  expect(report.status).toBe("failed");
  expect(report.rows).toHaveLength(3);
  for (const row of report.rows) {
    expect(row).toMatchObject({ status: "blocked", stage: "setup", blocks: [] });
    expect(row.error).toContain("absent-alloyc");
    expect(row).not.toHaveProperty("summary");
  }
});

test("mixed-route pooled percentiles cannot determine paired HTTP performance", () => {
  const sample = (latencyUs: number[]) => ({
    latencyUs, spawnToBodyMs: 1, elapsedMs: 1, bytes: 42, coldRssKiB: null, rssKiB: null,
  });
  const blocks = [{
    original: sample([12, 1, 16, 15, 3, 2]), compiled: sample([15, 5, 13, 9, 2, 2]),
    order: ["original", "compiled"] as const,
  }];
  const settings = { blocks: 1, cycles: 3 };
  const result = summarizeHttp(blocks, [0, 3], settings);
  expect(result.distributionUs.original.p50).toBe(7.5);
  expect(result.distributionUs.compiled.p50).toBe(7);
  expect(result).not.toHaveProperty("latencyUs");
  expect(result.cycleUs).toMatchObject({ original: 13, compiled: 20, ratio: 13 / 20 });
  expect(result.routes.map(r => [r.caseIndex, r.latencyUs.ratio])).toEqual([[0, 12 / 13], [3, 2 / 5]]);
  expect(() => summarizeHttp(blocks, [0, 3], { ...settings, cycles: 4 })).toThrow("Missing samples");
  expect(() => summarizeHttp(blocks, [0, 0], settings)).toThrow("Invalid HTTP workload");
});
