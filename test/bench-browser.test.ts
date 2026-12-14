import { describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { sha256 } from "../bench/apps/bundle.ts";
import {
  BROWSER_FIXTURES, checkBrowserPin, checkoutBrowserSource, hashDirectory,
} from "../bench/apps/browser.ts";
import { checkBrowserSample, interactiveSummary, parseCli } from "../bench/frontend-browser.ts";

function inRepo(run: (dir: string, git: (...args: string[]) => string) => void) {
  const dir = mkdtempSync(join(tmpdir(), "alloykit-browser-test-"));
  const git = (...args: string[]) => execFileSync("git", [
    "-c", "user.name=Fixture", "-c", "user.email=test@example.com", "-c", "commit.gpgSign=false", ...args,
  ], { cwd: dir, encoding: "utf8", stdio: "pipe" }).trim();
  try {
    git("init", "--quiet");
    run(dir, git);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

describe("browser benchmark", () => {
  test("every fixture is pinned, no empty selections or malformed trial sizes", () => {
    expect(parseCli([]).apps).toHaveLength(5);
    for (const pin of Object.values(BROWSER_FIXTURES)) {
      checkBrowserPin(pin);
      expect(() => checkBrowserPin({ ...pin, commit: "HEAD" })).toThrow();
      expect(() => checkBrowserPin({ ...pin, lockSha256: "" })).toThrow();
    }
    for (const args of [["--app"], ["--app", "drawdb,drawdb"], ["--app", "x"], ["--runs", "0"],
      ["--runs", "NaN"], ["--warmup", "-1"], ["--missing"]]) expect(() => parseCli(args)).toThrow();
  });

  test("checks out the requested object from a bare cache, rejecting changed locks", () => {
    inRepo((root, git) => {
      const spec = BROWSER_FIXTURES.drawdb!;
      writeFileSync(join(root, spec.lock), "lock");
      git("add", spec.lock);
      git("commit", "-qm", "source");
      const pin = { ...spec, commit: git("rev-parse", "HEAD"), lockSha256: sha256("lock") };
      writeFileSync(join(root, spec.lock), "drift");
      git("commit", "-qam", "drift");
      const cache = join(root, "cache.git");
      git("init", "--bare", "--quiet", cache);
      git("--git-dir", cache, "fetch", "--depth=1", "--no-tags", join(root, ".git"),
        pin.commit + ":refs/fixtures/" + pin.commit);
      const checkout = join(root, "checkout");
      expect(checkoutBrowserSource(pin, cache, checkout)).toEqual(pin);
      expect(readFileSync(join(checkout, spec.lock), "utf8")).toBe("lock");
      expect(() => checkoutBrowserSource({ ...pin, lockSha256: sha256("drift") }, cache, join(root, "mismatch"))).toThrow(/Lock hash/);
      expect(() => checkoutBrowserSource({ ...pin, commit: "0".repeat(40) }, cache, join(root, "absent"))).toThrow();
    });
  });

  test("changing a non-JS asset invalidates the cached baseline", () => {
    inRepo(root => {
      const dist = join(root, "dist");
      mkdirSync(dist);
      writeFileSync(join(dist, "index.js"), "export {}");
      writeFileSync(join(dist, "index.html"), "before");
      const digest = hashDirectory(dist);
      writeFileSync(join(dist, "index.html"), "after");
      expect(hashDirectory(dist)).not.toBe(digest);
    });
  });

  test("missing timings, empty interactions and page exceptions block results", () => {
    const sample = { wallMs: 4, scriptDurationMs: 1, taskDurationMs: 2, jsHeapUsedMb: 4, stepsCompleted: 1,
      actions: ["open"], consoleErrors: [], pageExceptions: [] };
    checkBrowserSample(sample);
    expect(() => checkBrowserSample({ ...sample, wallMs: NaN })).toThrow();
    expect(() => checkBrowserSample({ ...sample, stepsCompleted: 0, actions: [] })).toThrow();
    expect(() => checkBrowserSample({ ...sample, pageExceptions: ["error"] })).toThrow();
    expect(() => checkBrowserSample({ ...sample, consoleErrors: ["error"] })).toThrow();
  });

  test("interactive summaries require paired outcomes and preserve raw precision", () => {
    const item = { wallMs: 0.012345, taskDurationMs: 0.00122, scriptDurationMs: 0.001,
      jsHeapUsedMb: 7, actions: ["Add table → /editor/diagrams/:id Tables (1)"], stepsCompleted: 1,
      consoleErrors: [], pageExceptions: [] };
    const pair = { original: [item], compiled: [item] };
    expect(interactiveSummary("drawdb", pair).pairedMs?.original).toBe(0.012345);
    expect(() => interactiveSummary("drawdb", { ...pair, compiled: [] })).toThrow();
    expect(() => interactiveSummary("shadcn-admin",
      { ...pair, compiled: [{ ...item, actions: ["different outcome"] }] })).toThrow();
    for (const id of ["it-tools", "excalidraw", "mermaid-live-editor"]) {
      expect(interactiveSummary(id, pair)).toEqual({ status: "exploratory-smoke-only", summary: null, pairedMs: null });
    }
  });

  test("failed partial runs retain separate reports and preserve the historical reference", () => {
    inRepo((dir, git) => {
      const bench = join(dir, "bench");
      const results = join(bench, "results");
      mkdirSync(results, { recursive: true });
      for (const name of ["frontend-browser.ts", "apps"]) {
        cpSync(join(import.meta.dir, "../bench", name), join(bench, name), { recursive: true });
      }
      const reference = join(results, "frontend-browser.json");
      const historical = JSON.stringify({ apps: { untouched: {} } });
      writeFileSync(reference, historical);
      git("add", "bench");
      git("commit", "-qm", "fixture");
      for (let i = 0; i < 2; i++) {
        const p = Bun.spawnSync([process.execPath, "bench/frontend-browser.ts", "--app", "drawdb", "--no-browser"], {
          cwd: dir, env: { ...process.env, ALLOYC_BIN: join(dir, "missing") }, stderr: "pipe", stdout: "pipe",
        });
        expect(p.exitCode).toBe(1);
      }
      expect(readFileSync(reference, "utf8")).toBe(historical);
      const runs = join(results, "runs");
      expect(readdirSync(runs)).toHaveLength(2);
      for (const name of readdirSync(runs)) {
        const report = JSON.parse(readFileSync(join(runs, name, "browser.json"), "utf8"));
        expect(Object.keys(report.apps)).toEqual(["drawdb"]);
        expect(report.mode).toBe("bundle-only");
        expect(report.status).toBe("failed");
        expect(report.error).toContain("ALLOYC_BIN");
        expect(report.repository.dirty).toBe(false);
      }
    });
  });
});
