import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { BROWSER_FIXTURES } from "../bench/apps/browser";
import { sha256 } from "../bench/apps/bundle";
import { CLI_IDS } from "../bench/apps/cli-inputs";
import { OPENCODE } from "../bench/apps/opencode";

type Candidate = {
  name: string;
  repo: string;
  commit: string;
  license: string;
  operation: string;
  split: string;
  status: string;
  entry?: string;
  entrySha256?: string;
};
const path = join(import.meta.dir, "../bench/apps/applications.json");
const catalog = JSON.parse(readFileSync(path, "utf8")) as { groups: Record<string, Candidate[]> };
const all = Object.values(catalog.groups).flat();

test("application roster counts each upstream once and holds out 20% by category", () => {
  expect(all).toHaveLength(100);
  expect(new Set(all.map(row => row.repo.toLowerCase())).size).toBe(all.length);
  expect(new Set(all.map(row => row.name.toLowerCase())).size).toBe(all.length);
  for (const [group, size] of Object.entries({ server: 30, worker: 10, frontend: 35, cli: 25 })) {
    const apps = catalog.groups[group]!;
    expect(apps).toHaveLength(size);
    expect(apps.filter(r => r.split === "pilot")).toHaveLength(5);
    const rank = (r: Candidate) => sha256("alloykit-apps-v1/" + r.repo.toLowerCase());
    const rest = apps.filter(r => r.split !== "pilot").sort((a, b) => rank(a).localeCompare(rank(b)));
    for (const [index, row] of rest.entries()) {
      expect(row.split).toBe(index < size / 5 ? "holdout" : "development");
      expect(row.status).toBe("candidate");
    }
  }
});

test("source candidates stay distinct from executable drivers and pins track their upstream repos", () => {
  for (const row of all) {
    expect(row.commit).toMatch(/^[a-f0-9]{40}$/);
    expect(row.license.length).toBeGreaterThan(0);
    expect(row.operation.length).toBeGreaterThan(15);
    if (row.status === "source-reviewed") {
      expect(row.entry).toBeTruthy();
      expect(row.entrySha256).toMatch(/^[a-f0-9]{64}$/);
    }
    if (row.status === "browser") {
      expect(Object.values(BROWSER_FIXTURES).find(app => app.repo === row.repo)?.commit).toBe(row.commit);
    }
  }
  expect(all.filter(r => r.status === "cli").map(r => r.name.toLowerCase())).toEqual([...CLI_IDS]);
  expect(all.find(r => r.repo === OPENCODE.repo)?.commit).toBe(OPENCODE.commit);
});
