import { describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { exportFixtureSource, WORKERS } from "../bench/apps/fixtures.ts";

describe("pinned Worker fixtures", () => {
  test("every entry uses an immutable revision and an exact dependency lock", () => {
    expect(new Set(WORKERS.map((spec) => spec.id)).size).toBe(5);
    for (const spec of WORKERS) {
      expect(spec.commit).toMatch(/^[a-f0-9]{40}$/);
      const path = join(import.meta.dir, "../bench/apps/locks", `${spec.lock}.bun.lock`);
      const lock = Bun.JSONC.parse(readFileSync(path, "utf8")) as {
        workspaces: { "": { dependencies: Record<string, string> } };
        packages: Record<string, unknown[]>;
      };
      const deps = lock.workspaces[""].dependencies;
      expect(Object.keys(deps).length).toBeGreaterThan(0);
      for (const [pkg, version] of Object.entries(deps)) {
        expect(version).toMatch(/^\d+\.\d+\.\d+$/);
        expect(lock.packages[pkg]?.[0]).toBe(`${pkg}@${version}`);
        expect(lock.packages[pkg]?.at(-1)).toMatch(/^sha512-/);
      }
    }
  });

  test("the revision wins over a newer HEAD, dirty files, and local replace refs", () => {
    const root = mkdtempSync(join(tmpdir(), "alloykit-fixture-"));
    const git = (...args: string[]) =>
      execFileSync("git", ["-c", "user.name=Fixture", "-c", "user.email=test@example.com", ...args], {
        cwd: root, encoding: "utf8", stdio: "pipe",
      }).trim();
    try {
      const base = WORKERS[0]!;
      const subdir = join(root, base.subdir);
      const entry = join(subdir, base.entryRel);
      git("init", "--quiet");
      mkdirSync(join(subdir, "src"), { recursive: true });
      writeFileSync(entry, "pinned");
      writeFileSync(join(subdir, "tsconfig.json"), "{}");
      writeFileSync(join(subdir, "package.json"), "upstream workspace");
      git("add", ".");
      git("commit", "--no-gpg-sign", "-qm", "fixture");
      const spec = { ...base, commit: git("rev-parse", "HEAD") };
      writeFileSync(entry, "new HEAD");
      git("commit", "--no-gpg-sign", "-qam", "drift");
      git("replace", spec.commit, "HEAD");
      writeFileSync(entry, "dirty");
      writeFileSync(join(subdir, "src/untracked.ts"), "untracked");

      const gitDir = join(root, ".git");
      const app = join(root, "app");
      expect(exportFixtureSource(spec, gitDir, app)).toBe(spec.commit);
      expect(readFileSync(join(app, spec.entryRel), "utf8")).toBe("pinned");
      expect(existsSync(join(app, "tsconfig.json"))).toBe(true);
      expect(existsSync(join(app, "package.json"))).toBe(false);
      expect(existsSync(join(app, "src/untracked.ts"))).toBe(false);
      expect(() => exportFixtureSource(spec, gitDir, app)).toThrow();
      for (const commit of ["HEAD", spec.commit.slice(0, 10), "0".repeat(40)]) {
        expect(() => exportFixtureSource({ ...spec, commit }, gitDir, join(root, "missing"))).toThrow();
      }
      expect(existsSync(join(root, "missing"))).toBe(false);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});
