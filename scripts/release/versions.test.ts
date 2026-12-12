import { afterEach, describe, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { NPM, NPM_DIRS, checkVersions } from "../../.github/scripts/release/model.ts";
import { applyEdits } from "./coordinator.ts";
import { ManualPromotionRequired, currentVersion, planVersionEdits } from "./versions.ts";

const checkout = resolve(import.meta.dir, "../..");
const roots: string[] = [];

afterEach(() => {
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function fixture(): string {
  const root = mkdtempSync(join(tmpdir(), "alloykit-versions-"));
  roots.push(root);
  const files = [
    "Cargo.toml",
    "Cargo.lock",
    "CITATION.cff",
    ...NPM.map(name => `${NPM_DIRS[name]}/package.json`),
    ...readdirSync(join(checkout, "crates"), { withFileTypes: true })
      .filter(d => d.isDirectory())
      .map(d => `crates/${d.name}/Cargo.toml`),
  ];
  for (const path of files) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    cpSync(join(checkout, path), join(root, path));
  }
  return root;
}

const read = (root: string, path: string) => readFileSync(join(root, path), "utf8");
const write = (root: string, path: string, content: string) => writeFileSync(join(root, path), content);
const json = (root: string, path: string) => JSON.parse(read(root, path));

function manualError(fn: () => unknown): ManualPromotionRequired {
  try {
    fn();
  } catch (error) {
    expect(error).toBeInstanceOf(ManualPromotionRequired);
    return error as ManualPromotionRequired;
  }
  throw new Error("expected ManualPromotionRequired");
}

describe("version edit planner", () => {
  test("plans exact forward bump across Cargo.toml, Cargo.lock, all 7 npm packages, and CITATION.cff", () => {
    const root = fixture();
    const cur = currentVersion(root);
    const [maj, min] = cur.split(".").map(Number);
    const next = `${maj}.${min! + 1}.0`;
    const edits = planVersionEdits(root, next, "2026-12-12");
    expect(edits.map(e => e.path)).toEqual([
      "CITATION.cff",
      "Cargo.lock",
      "Cargo.toml",
      ...NPM.map(name => `${NPM_DIRS[name]}/package.json`),
    ].sort());
    applyEdits(root, edits);
    expect(() => checkVersions(root, next)).not.toThrow();
    expect(read(root, "CITATION.cff")).toContain(`version: "${next}"`);
    expect(read(root, "CITATION.cff")).toContain('date-released: "2026-12-12"');
  });

  test("rejects downgrade and invalid dates", () => {
    const root = fixture();
    expect(() => planVersionEdits(root, "0.0.0", "2026-12-12")).toThrow("must not decrease");
    expect(() => planVersionEdits(root, "0.2.0", "2026-02-30")).toThrow("invalid release calendar date");
  });

  test("unclassified new workspace crate fails closed", () => {
    const root = fixture();
    mkdirSync(join(root, "crates/new_member"));
    write(root, "crates/new_member/Cargo.toml", '[package]\nname = "new_member"\nversion.workspace = true\n');
    expect(() => planVersionEdits(root, "0.2.0", "2026-12-12")).toThrow("inventory changed");
  });

  test("new source-package locks require an explicit policy", () => {
    const root = fixture();
    const path = "packages/alloykit-alloyc/package-lock.json";
    write(root, path, '{"lockfileVersion":3}\n');
    const error = manualError(() => planVersionEdits(root, "0.2.0", "2026-12-12"));
    expect(error.paths).toEqual([path]);
  });

  test("mismatched npm source identity fails closed", () => {
    const root = fixture();
    const path = "packages/alloykit-alloyc/package.json";
    const pkg = json(root, path);
    pkg.version = "0.0.0";
    write(root, path, JSON.stringify(pkg));
    expect(() => planVersionEdits(root, "0.2.0", "2026-12-12")).toThrow("wrong npm source identity");
  });

  test("symlinked version inputs are refused", () => {
    const root = fixture();
    const path = "CITATION.cff";
    const copy = "citation-target.cff";
    write(root, copy, read(root, path));
    rmSync(join(root, path));
    symlinkSync(copy, join(root, path));
    expect(() => planVersionEdits(root, "0.2.0", "2026-12-12")).toThrow("regular files, not symlinks");
  });

  test("duplicate local lock packages fail closed", () => {
    const root = fixture();
    write(root, "Cargo.lock", read(root, "Cargo.lock") + '\n[[package]]\nname = "alloyc-extra"\nversion = "0.1.0"\n');
    expect(() => planVersionEdits(root, "0.2.0", "2026-12-12")).toThrow("source-less inventory changed");
  });
});
