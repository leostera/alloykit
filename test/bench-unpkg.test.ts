import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { sourcePin } from "../bench/apps/http";
import { startUnpkg, unpkgCases } from "../bench/apps/unpkg";

test("timed UNPKG reads are independent GETs before writes with distinct paths and bodies", () => {
  const timed = unpkgCases.filter(c => c.timed);
  expect(timed.length).toBeGreaterThanOrEqual(3);
  expect(new Set(timed.map(c => c.path)).size).toBe(timed.length);
  expect(new Set(timed.map(c => c.body)).size).toBe(timed.length);
  for (const c of timed) {
    expect(c.method).toBe("GET");
    expect(c.body).toBeDefined();
  }
  expect(unpkgCases.some(c => c.path.endsWith("/index.js") && c.contains === "hljs-keyword")).toBeTrue();
  expect(unpkgCases.some(c => c.path.endsWith("/styles.css") && c.contains === "accent-color")).toBeTrue();
});

test("UNPKG refuses shared state and invalid entry paths before launch", async () => {
  const dir = mkdtempSync(join(tmpdir(), "alloykit-unpkg-"));
  try {
    await expect(startUnpkg("unused", dir, "../index.mjs")).rejects.toThrow("basename");
    writeFileSync(join(dir, "cache-shim.mjs"), "");
    await expect(startUnpkg("unused", dir, "index.mjs")).rejects.toThrow("EEXIST");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("UNPKG catalog pin enforces immutable commit, entry, and pnpm lock hashes", () => {
  const pin = sourcePin("unpkg/unpkg");
  expect(pin.commit).toMatch(/^[a-f0-9]{40}$/);
  expect(pin.entry).toBe("packages/unpkg-app/src/worker.ts");
  expect(pin.entrySha256).toMatch(/^[a-f0-9]{64}$/);
  expect(pin.lockSha256?.["pnpm-lock.yaml"]).toMatch(/^[a-f0-9]{64}$/);
});
