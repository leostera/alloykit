import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { cliOptions } from "../bench/cli";
import { CLI_IDS, CLI_PACKAGES, operation } from "../bench/apps/cli-inputs";
import { cliEnv, runCli, summarizeCli } from "../bench/apps/cli-run";

test("CLI selection is explicit, unique, and deterministic", () => {
  expect(cliOptions([]).apps).toEqual([...CLI_IDS]);
  expect(cliOptions(["--app", "pi,opencode", "--smoke", "--control"])).toEqual({
    apps: ["pi", "opencode"], smoke: true, control: true, blocks: 2,
  });
  for (const value of ["pi,pi", "", "marked,", "other", "constructor"]) {
    expect(() => cliOptions(["--app", value])).toThrow();
  }
});

test("npm releases have exact versions and integrity-pinned package tarballs", () => {
  for (const [id, pkg] of Object.entries(CLI_PACKAGES)) {
    const file = join(import.meta.dir, "../bench/apps/locks", id + ".bun.lock");
    const lock = Bun.JSONC.parse(readFileSync(file, "utf8")) as {
      workspaces: { "": { dependencies: Record<string, string> } };
      packages: Record<string, string[]>;
    };
    expect(lock.workspaces[""].dependencies).toEqual({ [pkg.name]: pkg.version });
    expect(lock.packages[pkg.name]![0]).toBe(pkg.name + "@" + pkg.version);
    for (const value of Object.values(lock.packages)) expect(value.at(-1)).toMatch(/^sha512-/);
  }
});

test("Pi validation checks embedded session contents and branching", () => {
  const op = operation("pi");
  const [header, ...entries] = op.source.trim().split("\n").map(s => JSON.parse(s));
  expect(entries).toHaveLength(100);
  expect(entries[50].parentId).toBe(entries[25].id);
  const exportHtml = () => {
    const json = JSON.stringify({ header, entries, leafId: entries.at(-1).id });
    const data = Buffer.from(json).toString("base64");
    return '<!DOCTYPE html><title>Session Export</title><script id="session-data" type="application/json">' +
      data + "</script>";
  };
  op.verify(exportHtml());
  entries[50].parentId = entries[49].id;
  expect(() => op.verify(exportHtml())).toThrow();
  for (const id of ["marked", "terser", "prettier"] as const) {
    const task = operation(id);
    expect(() => task.verify(task.source)).toThrow();
  }
});

test("CLI probes use fresh homes, reject failures and require the requested file", () => {
  const dir = mkdtempSync(join(tmpdir(), "cli-contract-"));
  try {
    const file = join(dir, "entry.mjs");
    const env = cliEnv("pi", dir, process.execPath, file);
    expect(env.HOME).toBe(join(dir, "home"));
    expect(env.PI_OFFLINE).toBe("1");
    expect(env.NODE_OPTIONS).toBeUndefined();
    for (const source of ["process.exit(2)", "console.error('warning')", "", "await Bun.write('review.html','wrong')"]) {
      writeFileSync(file, source);
      expect(() => runCli("marked", process.execPath, file, file)).toThrow();
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("CLI results reject missing pairs and changed bytes, and keep slowdowns", () => {
  const original = { wallMs: 20, peakRssKiB: null, outputBytes: 3, outputSha256: "a" };
  const pair = { original, compiled: { ...original, wallMs: 40 } };
  const summary = summarizeCli([pair], 1);
  expect(summary.wallMs.ratio).toBe(0.5);
  expect(summary.peakRssKiB).toBeNull();
  expect(() => summarizeCli([pair], 2)).toThrow();
  pair.compiled.outputSha256 = "b";
  expect(() => summarizeCli([pair], 1)).toThrow();
});
