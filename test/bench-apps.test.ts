import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { preparePair } from "../bench/apps/bundle";
import { WORKERS } from "../bench/apps/fixtures";
import { differences, probesFor, type Observation } from "../bench/apps/probes";
import { completeGeomean, median, orderFor, paired, summarize, type Sample } from "../bench/apps/statistics";

const base: Observation = { status: 404, body: "", headers: [["content-type", "text/plain"]] };
const head = { method: "HEAD", path: "/missing", status: 404 };

test("check the whole response sequence, including HEAD bodies and headers", () => {
  const changed = { ...base, body: "404 Not Found" };
  expect(differences([head, head], [base, base], [base, changed])).toEqual([{ index: 1, fields: ["body"] }]);
  expect(differences([head], [base], [{ ...base, headers: [] }])[0]?.fields).toEqual(["headers"]);
  expect(differences([head], [changed], [changed])[0]?.fields).toEqual(["invalid baseline"]);
  expect(differences([head], [base], [{ ...base, status: 200 }])[0]?.fields).toEqual(["status"]);
  expect(differences([head], [base], [{ threw: "no response" }])[0]?.fields).toEqual(["compiled threw"]);
  expect(() => differences([head], [], [])).toThrow();
});

test("only numeric elapsed time is normalized, only when requested", () => {
  const row = (value: string): Observation => ({ ...base, headers: [["x-response-time", value]] });
  expect(differences([head], [row("0ms")], [row("42ms")], true)).toEqual([]);
  expect(differences([head], [row("0ms")], [row("42ms")])).toHaveLength(1);
  expect(differences([head], [row("0ms")], [row("broken")], true)).toHaveLength(1);
});

test("rejected tRPC mutations leave the known list unchanged on both sides", () => {
  const probes = probesFor(WORKERS.find(spec => spec.id === "trpcCloudflare")!);
  const rejected = probes.flatMap((probe, i) =>
    probe.method === "POST" && probe.status >= 400 ? [i] : []);
  expect(rejected).toHaveLength(6);
  expect(rejected.some(i => probes[i]?.path.includes("%63onnectionParams=x&connectionParams=null"))).toBeTrue();
  expect(rejected.some(i => probes[i]?.headers?.accept === "application/jsonl")).toBeTrue();
  for (const i of rejected) {
    const read = probes[i + 1]!;
    expect(read).toMatchObject({ method: "GET", path: "/trpc/post.listPosts", status: 200 });
    const body = read.expectedBody!;
    const posts = [{ id: 1, title: "hello" }, { id: 2, title: "café & 茶" }];
    expect(JSON.parse(body)).toEqual({ result: { data: posts } });
    const ok = { ...base, status: 200, body };
    const extra = { ...ok, body: JSON.stringify({ result: { data: [...posts, { id: 3, title: "extra" }] } }) };
    expect(differences([read], [ok], [ok])).toEqual([]);
    expect(differences([read], [ok], [extra])[0]?.fields).toEqual(["invalid compiled", "body"]);
    expect(differences([read], [extra], [extra])[0]?.fields).toEqual(["invalid baseline", "invalid compiled"]);
  }
});

test("error headers must be present or absent as specified, even when outputs agree", () => {
  const trpc = probesFor(WORKERS.find(spec => spec.id === "trpcCloudflare")!);
  const methodError = trpc.find(p => p.expectedHeaders?.allow === "POST")!;
  const row = { ...base, status: 200, body: "METHOD_NOT_SUPPORTED" };
  expect(differences([methodError], [row], [row])[0]?.fields).toEqual(["invalid baseline", "invalid compiled"]);
  const hono = probesFor(WORKERS.find(spec => spec.id === "honoBasic")!);
  const error = hono.find(p => p.path === "/type-error" && p.method === "HEAD")!;
  const original = { ...base, status: 500 };
  const extra: Observation = { ...original, headers: [...base.headers, ["x-response-time", "1ms"]] };
  expect(differences([error], [original], [extra], true)[0]?.fields).toEqual(["invalid compiled", "headers"]);
});

test("the timed GET has an independent expectation, and known regressions stay covered", () => {
  for (const spec of WORKERS) {
    const checks = probesFor(spec);
    expect(checks[0]).toMatchObject({ path: spec.endpointPath, status: 200, method: "GET" });
    expect(checks[0]?.contains).toBeTruthy();
    if (spec.id === "cloudflareViteReact") expect(checks).toContainEqual(head);
    if (spec.id === "trpcCloudflare") {
      const streaming = checks.filter(p => p.headers?.accept === "application/jsonl");
      expect(streaming.some(p => p.status === 400)).toBeTrue();
      expect(streaming.some(p => p.path.includes("?batch=1") && p.status === 200)).toBeTrue();
    }
  }
});

test("a failed, stale, duplicate, missing or nonpositive app cannot improve the suite score", () => {
  const ids = ["a", "b"];
  const a = { id: "a", status: "passed", ratio: 4 };
  const b = { id: "b", status: "passed", ratio: 0.25 };
  expect(completeGeomean(ids, [a, b])).toBeCloseTo(1);
  expect(completeGeomean(ids, [a])).toBeNull();
  expect(completeGeomean(ids, [a, a])).toBeNull();
  for (const invalid of [{ ...b, status: "failed" }, { ...b, id: "c" }, { ...b, ratio: 0 },
                         { ...b, ratio: NaN }, { id: "b", status: "passed" }]) {
    expect(completeGeomean(ids, [a, invalid])).toBeNull();
  }
});

test("alternation, paired gains and absolute clocks preserve regressions", () => {
  expect(orderFor(0, 0)).toEqual(orderFor(1, 1));
  expect(orderFor(0, 0)).toEqual([...orderFor(1, 0)].reverse());
  expect(median([1, 5, 7, 2])).toBe(3.5);
  expect(paired([30, 8, 100], [60, 4, 100]).ratio).toBe(1);
  expect(() => paired([1], [1, 2])).toThrow();
  const sample: Sample = {
    latencyUs: [1, 4], elapsedMs: 1, bytes: 12, coldRssKiB: null, rssKiB: null, spawnToBodyMs: 0.001,
  };
  const row = { original: sample, compiled: { ...sample, latencyUs: [2, 8] }, order: orderFor(0, 0) };
  const settings = { blocks: 1, samples: 2 };
  const result = summarize([row], "workerd", settings);
  expect(result.latencyUs.ratio).toBe(0.5);
  expect(result.firstBodyMs).toMatchObject({ original: 0.001, compiled: 0.001, ratio: 1 });
  expect(result.rssKiB).toBeNull();
  expect(result.distributionUs.original).toMatchObject({ p50: 2.5, p95: 4, max: 4, count: 2 });
  expect(() => summarize([row], "node", settings)).toThrow();
  expect(() => summarize([], "workerd", settings)).toThrow();
  expect(() => summarize([row], "workerd", { ...settings, samples: 3 })).toThrow();
});

test("an A/A pair runs identical code and verifies the full UTF-8 payload on every call", () => {
  const root = mkdtempSync(join(tmpdir(), "alloykit-control-"));
  try {
    const fixture = WORKERS.find(x => x.id === "honoBasic")!;
    writeFileSync(join(root, "index.js"), `export default {
      fetch() { return new Response("\\uFEFF茶") }
    }`);
    writeFileSync(join(root, "index.js.map"), "{}");
    const artifact = preparePair(null, fixture, root, "bun");
    expect(artifact.compiled).toEqual(artifact.original);
    expect(artifact.args).toBeUndefined();
    const run = (body: string) => execFileSync(process.execPath, ["local.mjs"], {
      cwd: join(root, "bun/compiled"), stdio: "pipe", encoding: "utf8",
      input: JSON.stringify({ expected: { status: 200, body }, path: "/", samples: 2, warmup: 1 }),
    });
    expect(JSON.parse(run("\uFEFF茶")).bytes).toBe(12);
    expect(() => run("茶")).toThrow();
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("a missing compiler preserves the failed attempt and cannot produce an aggregate", () => {
  const repo = mkdtempSync(join(tmpdir(), "alloykit-incomplete-"));
  try {
    const git = (...args: string[]) => execFileSync("git", args, { cwd: repo, stdio: "pipe" });
    git("init", "--quiet");
    const bench = join(repo, "bench");
    mkdirSync(bench);
    for (const name of ["real-apps.ts", "apps"]) {
      cpSync(join(import.meta.dir, "../bench", name), join(bench, name), { recursive: true });
    }
    git("add", "bench");
    git("-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "--no-gpg-sign", "-qm", "test");
    const result = Bun.spawnSync([process.execPath, "bench/real-apps.ts", "--runtime", "bun"], {
      cwd: repo, env: { ...process.env, ALLOYC_BIN: join(repo, "absent") }, stderr: "pipe", stdout: "pipe",
    });
    expect(result.exitCode).toBe(1);
    const root = join(bench, "results/runs");
    const names = readdirSync(root);
    expect(names).toHaveLength(1);
    const report = JSON.parse(readFileSync(join(root, names[0]!, "workers.json"), "utf8"));
    expect(report.git.dirty).toBeFalse();
    expect(report.status).toBe("failed");
    expect(report.rows).toHaveLength(WORKERS.length);
    for (const row of report.rows) expect(row).toMatchObject({ status: "blocked", blocks: [] });
    expect(report.coverage.bun).toMatchObject({ passed: 0, latencyGeomean: null });
  } finally {
    rmSync(repo, { recursive: true, force: true });
  }
});
