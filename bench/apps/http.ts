import { readFileSync } from "node:fs";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { processRssKiB, type startWorker } from "./workerd";

export interface HttpCase {
  method: string;
  path: string;
  status: number;
  headers?: Record<string, string>;
  body?: string;
  contains?: string;
  requestBody?: string;
  requestHeaders?: Record<string, string>;
  timed?: boolean;
  generatedId?: boolean;
}

export function sourcePin(repo: string) {
  const catalog = JSON.parse(readFileSync(join(import.meta.dir, "applications.json"), "utf8")) as {
    groups: Record<string, { repo: string; commit: string; split: string; status: string; entry: string; entrySha256: string; lockSha256?: Record<string, string> }[]>;
  };
  const matches = Object.values(catalog.groups).flat().filter(row => row.repo === repo);
  const entry = matches[0];
  if (matches.length !== 1 || !entry || entry.status !== "http" ||
      !["pilot", "development"].includes(entry.split) || !/^[0-9a-f]{40}$/.test(entry.commit) ||
      !entry.entry || !/^[0-9a-f]{64}$/.test(entry.entrySha256) ||
      ((repo === "typicode/json-server" || repo === "cloudflare/serverless-registry" || repo === "unpkg/unpkg") && !/^[0-9a-f]{64}$/.test(entry.lockSha256?.["pnpm-lock.yaml"] ?? ""))) {
    throw new Error(`Expected one pinned non-holdout application for ${repo}`);
  }
  return entry;
}

export type HttpServer = Awaited<ReturnType<typeof startWorker>> & {
  verifyState?: (request: HttpCase, id: string | undefined) => void;
};
export interface ResponseData {
  status: number;
  headers: Record<string, string>;
  body: string;
}

export function timedReads(cases: HttpCase[]) {
  const indices: number[] = [];
  let afterWrite = false;
  cases.forEach((c, i) => {
    if (c.method !== "GET" && c.method !== "HEAD") afterWrite = true;
    if (!c.timed) return;
    if (afterWrite || c.method !== "GET" || c.body === undefined || c.path.includes(":createdId")) {
      throw new Error("Timed requests must be GETs with exact bodies before any mutations");
    }
    indices.push(i);
  });
  if (!indices.length) throw new Error("No timed reads");
  return indices;
}

const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

async function request(origin: string, c: HttpCase, id?: string) {
  const path = c.path.replaceAll(":createdId", id ?? ":createdId");
  const url = new URL(path, origin);
  if (url.origin !== origin || url.hostname !== "127.0.0.1" || !path.startsWith("/") || path.includes(":createdId")) {
    throw new Error("Expected a resolved loopback request");
  }
  const options = {
    method: c.method, redirect: "manual", signal: AbortSignal.timeout(10_000),
    ...(c.requestBody === undefined ? {} : { body: c.requestBody }),
    ...(c.requestHeaders ? { headers: c.requestHeaders } : {}),
  } as const;
  const start = performance.now();
  const res = await fetch(url, options);
  const bytes = await res.arrayBuffer();
  const end = performance.now();
  const data = { status: res.status, body: decoder.decode(bytes), headers: Object.fromEntries(res.headers) };
  return { data, bytes: bytes.byteLength, end, latencyUs: (end - start) * 1000 };
}

function check(c: HttpCase, raw: ResponseData, id?: string, origin?: string): ResponseData {
  const replaceId = (v: string) => {
    if (id && v.includes(":createdId")) throw new Error("Reserved ID marker in response");
    return id ? v.replaceAll(id, ":createdId") : v;
  };
  const normalizeHeader = (v: string) => {
    if (origin && v.includes("<origin>")) throw new Error("Reserved origin marker in response");
    const withId = replaceId(v);
    return origin ? withId.replaceAll(origin, "<origin>") : withId;
  };
  const headers: Record<string, string> = {};
  for (const [name, value] of Object.entries(raw.headers)) {
    if (name === "date") {
      const date = new Date(value);
      if (!Number.isFinite(date.valueOf()) || date.toUTCString() !== value) throw new Error("Invalid HTTP date");
      headers[name] = "<date>";
    } else headers[name] = normalizeHeader(value);
  }
  const body = replaceId(raw.body);
  if (raw.status !== c.status || (c.body !== undefined && c.body !== body) ||
      (c.contains !== undefined && !body.includes(c.contains)) ||
      Object.entries(c.headers ?? {}).some(([key, value]) => headers[key] !== value)) {
    throw new Error(`Unexpected response to ${c.method} ${c.path} (status ${raw.status})`);
  }
  return { status: raw.status, body, headers };
}

export async function preflight(
  origin: string, cases: HttpCase[], raw: ResponseData[], expected?: ResponseData[], verifyState?: HttpServer["verifyState"],
) {
  let id: string | undefined;
  const rows: ResponseData[] = [];
  if (expected && expected.length !== cases.length) throw new Error("Incomplete reference");
  for (const [index, c] of cases.entries()) {
    const { data } = await request(origin, c, id);
    raw.push(data);
    if (c.generatedId) {
      const next = JSON.parse(data.body).id;
      if (id || typeof next !== "string" || !/^[A-Za-z0-9_-]{11}$/.test(next)) throw new Error("Invalid generated ID");
      id = next;
    }
    const row = check(c, data, id, origin);
    if (expected && !isDeepStrictEqual(row, expected[index])) throw new Error(`Parity failed for ${c.method} ${c.path}`);
    verifyState?.(c, id);
    rows.push(row);
  }
  return rows;
}

export async function measureHttp(
  server: HttpServer, cases: HttpCase[], expected: ResponseData[], warmupCycles: number, cycles: number,
) {
  if (!Number.isSafeInteger(cycles) || cycles < 1 || !Number.isSafeInteger(warmupCycles) || warmupCycles < 0) {
    throw new Error("Invalid cycle count");
  }
  const indices = timedReads(cases);
  async function read(index: number) {
    const c = cases[index]!;
    const result = await request(server.url, c);
    if (!isDeepStrictEqual(check(c, result.data, undefined, server.url), expected[index])) {
      throw new Error(`Timed response changed for ${c.path}`);
    }
    return result;
  }
  const first = await read(indices[0]!);
  const coldRssKiB = processRssKiB(server.pid);
  for (let n = 0; n < warmupCycles; n++) for (const index of indices) await read(index);
  const latencyUs: number[] = [];
  let bytes = 0;
  const start = performance.now();
  for (let n = 0; n < cycles; n++) {
    for (const index of indices) {
      const sample = await read(index);
      latencyUs.push(sample.latencyUs);
      bytes += sample.bytes;
    }
  }
  const elapsedMs = performance.now() - start;
  return {
    spawnToBodyMs: first.end - server.startedAt, readyMs: server.readyMs, coldRssKiB,
    rssKiB: processRssKiB(server.pid), latencyUs, elapsedMs, bytes,
  };
}
