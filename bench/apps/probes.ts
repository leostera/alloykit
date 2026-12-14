import { isDeepStrictEqual } from "node:util";
import type { WorkerFixture } from "./fixtures";

export interface Probe {
  path: string;
  method: string;
  status: number;
  contains?: string;
  expectedBody?: string;
  expectedHeaders?: Record<string, string | null>;
  headers?: Record<string, string>;
  body?: string;
}

export type Outcome = Observation | { threw: string };

export interface Observation {
  status: number;
  headers: [string, string][];
  body: string;
}

const get = (path: string, status = 200, contains?: string): Probe => ({
  path, method: "GET", status, ...(contains === undefined ? {} : { contains }),
});
const head = (path: string, status: number): Probe => ({ path, method: "HEAD", status });
const post = (path: string, status: number, body: string): Probe => ({
  method: "POST", path, status, body, headers: { "content-type": "application/json" },
});

// The first GET is the timed operation. Run this entire sequence in a separate
// process so writes, lazy initialization and failed requests cannot prime it.
export function probesFor(spec: WorkerFixture): Probe[] {
  const path = spec.endpointPath;
  switch (spec.id) {
    case "trpcCloudflare": {
      const stream = { accept: "application/jsonl" };
      // Only the first valid mutation may extend the fixture's initial list.
      const unchanged = {
        ...get(path),
        expectedBody: '{"result":{"data":[{"id":1,"title":"hello"},{"id":2,"title":"café & 茶"}]}}',
      };
      const mixed = post("/trpc/post.createPost,hello?batch=1", 400, '{"0":{"title":"mixed"},"1":"x"}');
      return [
        get(path, 200, '"title":"hello"'),
        get("/trpc/hello", 200, "hello world"),
        get("/trpc/hello?input=%22Leo%22", 200, "hello Leo"),
        post("/trpc/post.createPost", 200, '{"title":"café & 茶"}'),
        get(path, 200, "café & 茶"),
        get(path + "?batch=1"),
        { ...get(path, 400, "Streaming requests must be batched"), headers: stream },
        { ...get(path, 400), headers: { "trpc-accept": "application/jsonl" } },
        { ...get(path, 400), headers: { accept: "text/html, application/jsonl" } },
        { ...get(path + "?batch=1", 200, "\n"), headers: stream },
        { ...get("/trpc/hello,hello?batch=1&input=%7B%221%22%3A%22Leo%22%7D", 200, "\n"), headers: stream },
        post("/trpc/post.createPost", 400, '{"title":false}'),
        unchanged,
        get("/trpc/missing", 404),
        get("/trpc/%68ello", 200, "hello world"),
        get("/trpc/hello?%69nput=%22Leo%22", 200, "hello Leo"),
        get("/trpc/hello?%69nput=%22first%22&input=%22second%22", 200, "hello first"),
        get("/trpc/hello?input&input=%22Leo%22", 200, "hello world"),
        get("/trpc/hello?input=%22100%%22", 200, "hello 100%"),
        { ...get("/trpc/post.createPost?batch=1", 200, "METHOD_NOT_SUPPORTED"),
          headers: stream, expectedHeaders: { allow: "POST" } },
        { ...post("/trpc/post.createPost", 415, '{"title":"wrong media type"}'),
          headers: { "content-type": "application/jsonx" } },
        unchanged,
        post("/trpc/post.createPost?connectionParams=x", 400, '{"title":"invalid metadata"}'),
        unchanged,
        post("/trpc/post.createPost?%63onnectionParams=x&connectionParams=null", 400, '{"title":"duplicate metadata"}'),
        unchanged,
        mixed,
        unchanged,
        { ...mixed, headers: { ...mixed.headers, ...stream } },
        unchanged,
      ];
    }
    case "honoJsxSsr":
      return [
        get(path, 200, "Good Morning"), get("/", 200, "Posts"),
        get("/post/2"), get("/post/3"), get("/post/4"), get("/post/5", 200, "こんにちは"),
        get("/post/01", 404), get("/post/6", 404), get("/post/x", 404),
        get("/post/%31"), get(path + "?x=1"), head(path, 200), head("/missing", 404),
        post(path, 404, "{}"),
      ];
    case "cloudflareViteReact":
      return [
        get(path, 200, '{"name":"Cloudflare"}'), head(path, 200), get(path + "?debug=1"),
        get("/api", 404), get("/missing", 404), head("/missing", 404), post(path, 404, "{}"),
      ];
    case "honoBasic": {
      const expectedHeaders = { "x-powered-by": null, "x-response-time": null };
      return [
        get(path, 200, "Get Book: 42"), get("/book/", 404), get("/book/a%20b", 200, "Get Book: a b"),
        head(path, 200), head("/missing", 404), post("/book", 200, "{}"),
        get("/entry/word", 200, "Your ID is word"), get("/api/posts", 200, "Good Night"),
        get("/api/posts?pretty"), get("/missing", 404),
        get("/error", 500, "Custom Error Message"), head("/error", 500),
        { ...get("/type-error", 500, "Custom Error Message"), expectedHeaders },
        { ...head("/type-error", 500), expectedHeaders },
      ];
    }
    case "honoBlogApi":
      return [
        get(path, 200, '{"message":"Hello"}'), get(path + "?pretty", 200, "Hello"),
        get("/", 200, "Pretty Blog API"), get("/api/", 404), get("/missing", 404),
        head(path, 200), head("/missing", 404), post(path, 404, "{}"),
      ];
    default:
      throw new Error(`No behavior checks for ${spec.id}`);
  }
}

function headers(row: Observation, timing: boolean) {
  return row.headers.map(([name, value]) => [
    name, timing && name === "x-response-time" && /^\d+ms$/.test(value) ? "<elapsed>" : value,
  ]).sort(([a], [b]) => a!.localeCompare(b!));
}

function matchesExpectedResponse(probe: Probe, row: Observation) {
  if (probe.expectedBody !== undefined && row.body !== probe.expectedBody) return false;
  return Object.entries(probe.expectedHeaders ?? {}).every(([name, expected]) => {
    const values = row.headers.filter(([key]) => key === name);
    return expected === null ? values.length === 0 : values.length === 1 && values[0]?.[1] === expected;
  });
}

// Preserve both raw sequences in the run file. Do not normalize error bodies,
// repeated header values, JSON ordering, stack traces or stream framing.
export function differences(
  probes: readonly Probe[], original: Outcome[], compiled: Outcome[], timing = false,
) {
  if (!probes.length || original.length !== probes.length || compiled.length !== probes.length) {
    throw new Error("Incomplete behavior check");
  }
  return probes.flatMap((probe, index) => {
    const before = original[index]!;
    const after = compiled[index]!;
    const fields: string[] = [];
    if ("threw" in before || "threw" in after) {
      if ("threw" in before) fields.push("original threw");
      if ("threw" in after) fields.push("compiled threw");
      return [{ index, fields }];
    }
    if (!matchesExpectedResponse(probe, before) || before.status !== probe.status ||
        (probe.method === "HEAD" && before.body !== "") ||
        (probe.contains !== undefined && !before.body.includes(probe.contains))) fields.push("invalid baseline");
    if (!matchesExpectedResponse(probe, after)) fields.push("invalid compiled");
    if (before.status !== after.status) fields.push("status");
    if (!isDeepStrictEqual(headers(before, timing), headers(after, timing))) fields.push("headers");
    if (before.body !== after.body) fields.push("body");
    return fields.length ? [{ index, fields }] : [];
  });
}
