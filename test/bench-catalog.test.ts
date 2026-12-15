import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { BROWSER_FIXTURES } from "../bench/apps/browser";
import { sha256 } from "../bench/apps/bundle";
import { CLI_IDS } from "../bench/apps/cli-inputs";
import { sourcePin } from "../bench/apps/http";
import { jsonServerCases } from "../bench/apps/json-server";
import { OPENCODE } from "../bench/apps/opencode";
import { r2RegistryCases } from "../bench/apps/r2-registry";
import { shortenerCases } from "../bench/apps/shortener";
import { unpkgCases } from "../bench/apps/unpkg";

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
  lockSha256?: Record<string, string>;
};
const path = join(import.meta.dir, "../bench/apps/applications.json");
const catalog = JSON.parse(readFileSync(path, "utf8")) as { groups: Record<string, Candidate[]> };
const all = Object.values(catalog.groups).flat();

// Adding a driver must never move a project into the pilot set or change
// which of the other repositories count as holdouts.
const pilots = {
  server: ["node-red/node-red", "verdaccio/verdaccio", "actualbudget/actual", "louislam/uptime-kuma", "TryGhost/Ghost"],
  worker: ["unpkg/unpkg", "cloudflare/serverless-registry", "cloudflare/workers-sdk", "xyTom/Url-Shorten-Worker", "cloudflare/wildebeest"],
  frontend: ["drawdb-io/drawdb", "excalidraw/excalidraw", "mermaid-js/mermaid-live-editor", "CorentinTh/it-tools", "GoogleChromeLabs/squoosh"],
  cli: ["earendil-works/pi", "anomalyco/opencode", "prettier/prettier", "markedjs/marked", "terser/terser"],
};
const http = [
  {
    repo: "typicode/json-server", group: "server", split: "development", entry: "src/bin.ts",
    locks: ["pnpm-lock.yaml"], cases: jsonServerCases,
  },
  {
    repo: "xyTom/Url-Shorten-Worker", group: "worker", split: "pilot", entry: "index.js",
    locks: [], cases: shortenerCases,
  },
  {
    repo: "cloudflare/serverless-registry", group: "worker", split: "pilot", entry: "index.ts",
    locks: ["pnpm-lock.yaml"], cases: r2RegistryCases,
  },
  {
    repo: "unpkg/unpkg", group: "worker", split: "pilot", entry: "packages/unpkg-app/src/worker.ts",
    locks: ["pnpm-lock.yaml"], cases: unpkgCases,
  },
];

test("application roster preserves the pilots and holds out 20% by category", () => {
  expect(all).toHaveLength(100);
  expect(new Set(all.map(row => row.repo.toLowerCase())).size).toBe(all.length);
  expect(new Set(all.map(row => row.name.toLowerCase())).size).toBe(all.length);
  const sizes = { server: 30, worker: 10, frontend: 35, cli: 25 };
  for (const group of Object.keys(sizes) as (keyof typeof sizes)[]) {
    const apps = catalog.groups[group]!;
    expect(apps).toHaveLength(sizes[group]);
    expect(apps.filter(r => r.split === "pilot").map(r => r.repo).sort()).toEqual([...pilots[group]].sort());
    const rank = (r: Candidate) => sha256("alloykit-apps-v1/" + r.repo.toLowerCase());
    const rest = apps.filter(r => r.split !== "pilot").sort((a, b) => rank(a).localeCompare(rank(b)));
    for (const [index, row] of rest.entries()) {
      expect(row.split).toBe(index < sizes[group] / 5 ? "holdout" : "development");
      if (row.split === "holdout") expect(row.status).toBe("candidate");
    }
  }
});

test("roster status matches available drivers and their upstream metadata", () => {
  for (const [group, rows] of Object.entries(catalog.groups)) {
    for (const row of rows) {
      expect(row.commit).toMatch(/^[a-f0-9]{40}$/);
      expect(row.license.length).toBeGreaterThan(0);
      expect(row.operation.length).toBeGreaterThan(15);
      const browser = Object.values(BROWSER_FIXTURES).find(app => app.repo === row.repo);
      if (http.some(app => app.repo === row.repo)) {
        expect(row.status).toBe("http");
      } else if (browser) {
        expect(group).toBe("frontend");
        expect(row.status).toBe("browser");
        expect(row.commit).toBe(browser.commit);
      } else if (group === "cli" && row.split === "pilot") {
        expect(row.status).toBe("cli");
      } else if (["server", "worker"].includes(group) && row.split === "pilot") {
        expect(row.status).toBe("source-reviewed");
      } else {
        expect(row.status).toBe("candidate");
      }
      if (row.status === "source-reviewed" || row.status === "http") {
        expect(row.entry).toBeTruthy();
        expect(row.entrySha256).toMatch(/^[a-f0-9]{64}$/);
        expect(row.lockSha256).toBeObject();
        for (const digest of Object.values(row.lockSha256!)) expect(digest).toMatch(/^[a-f0-9]{64}$/);
      }
    }
  }
  expect(all.filter(r => r.status === "cli").map(r => r.name.toLowerCase())).toEqual([...CLI_IDS]);
  expect(all.find(r => r.repo === OPENCODE.repo)?.commit).toBe(OPENCODE.commit);
});

test("only registered HTTP workloads resolve to runnable production entries", () => {
  for (const driver of http) {
    const row = catalog.groups[driver.group]!.find(r => r.repo === driver.repo)!;
    expect(row.split).toBe(driver.split);
    expect(row.entry).toBe(driver.entry);
    expect(Object.keys(row.lockSha256!)).toEqual(driver.locks);
    expect(sourcePin(driver.repo)).toMatchObject({
      commit: row.commit, entry: driver.entry, entrySha256: row.entrySha256, lockSha256: row.lockSha256,
    });
    expect(driver.cases.some(c => c.timed)).toBeTrue();
    expect(driver.cases.some(c => !c.timed && c.status >= 400)).toBeTrue();
  }
  for (const row of all.filter(r => r.status !== "http")) {
    expect(() => sourcePin(row.repo)).toThrow();
  }
});
