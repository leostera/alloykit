import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { sourcePin } from "../bench/apps/http";
import { prepareShortener, shortenerCases, startShortener } from "../bench/apps/shortener";

test("only successful short-link lookups are timed and each expects a distinct target", () => {
  const timed = shortenerCases.filter(c => c.timed);
  expect(timed.length).toBeGreaterThanOrEqual(3);
  expect(new Set(timed.map(c => c.path.split("?")[0])).size).toBe(timed.length);
  expect(new Set(timed.map(c => c.headers?.location)).size).toBe(timed.length);
  for (const c of timed) {
    expect(c.method).toBe("GET");
    expect(c.status).toBe(302);
    expect(c.headers?.location).toMatch(/^https:\/\//);
    expect(c.body).toBe("");
  }
});

test("the shortener refuses shared KV state and invalid entry paths before launch", async () => {
  const dir = mkdtempSync(join(tmpdir(), "alloykit-shortener-"));
  try {
    await expect(startShortener("unused", dir, "../index.js")).rejects.toThrow("basename");
    mkdirSync(join(dir, "links"));
    await expect(startShortener("unused", dir, "index.js")).rejects.toThrow("EEXIST");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// The suite must stay offline. Use the benchmark's cached upstream commit
// when available, without installing packages or fetching the source in CI.
const binary = process.env.WORKERD || Bun.which("workerd");
const pin = sourcePin("xyTom/Url-Shorten-Worker");
const cache = join(import.meta.dir, "../.cache/bench-apps", pin.repo + ".git");
const cached = binary && spawnSync("git", [
  "--no-replace-objects", "--git-dir", cache, "cat-file", "-e", pin.commit,
]).status === 0;

test.skipIf(!cached)("the minified upstream classic Worker satisfies every local KV operation", async () => {
  const dir = mkdtempSync(join(tmpdir(), "alloykit-shortener-"));
  try {
    const { file, provenance } = await prepareShortener(dir);
    expect(pin.entrySha256).toBe(provenance.entrySha256);
    expect(provenance.args).toContain("--minify");
    const worker = await startShortener(binary!, dirname(file), basename(file));
    try {
      for (const c of shortenerCases) {
        const res = await fetch(worker.url + c.path, {
          method: c.method, redirect: "manual", signal: AbortSignal.timeout(2000),
        });
        expect(res.status).toBe(c.status);
        for (const [header, expected] of Object.entries(c.headers ?? {})) {
          expect(res.headers.get(header)).toBe(expected);
        }
        const body = await res.text();
        if (c.contains !== undefined) expect(body).toContain(c.contains);
        else if (c.body !== undefined) expect(body).toBe(c.body);
        else throw new Error(`Missing expected body for ${c.path}`);
      }
    } finally {
      await worker.close();
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
