import { existsSync, lstatSync, readFileSync, readdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import {
  NPM,
  NPM_DIRS,
  WORKSPACE_CRATES,
  checkVersions,
  minorRequirement,
  object,
  parseVersion,
  requireThat,
  sameNames,
} from "../../.github/scripts/release/model.ts";

export interface VersionEdit {
  /** Repository-relative path; before/after are complete file contents, not fragments. */
  path: string;
  before: string;
  after: string;
}

const MEMBERS: readonly string[] = [...WORKSPACE_CRATES];
const DEPENDENCY_KINDS = ["dependencies", "dev-dependencies", "build-dependencies"];

function read(root: string, path: string): string {
  requireThat(lstatSync(join(root, path)).isFile(), `${path}: release inputs must be regular files, not symlinks`);
  return readFileSync(join(root, path), "utf8");
}

const toml = (text: string, label: string) => object(Bun.TOML.parse(text), label);
const escape = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** Wording promotion is a reviewed input, never a global version substitution. */
export class ManualPromotionRequired extends Error {
  constructor(public readonly paths: string[], reason: string) {
    super(`manual release-copy promotion required (${paths.join(", ")}): ${reason}`);
    this.name = "ManualPromotionRequired";
  }
}

export function currentVersion(root: string): string {
  const workspace = object(toml(read(root, "Cargo.toml"), "Cargo.toml").workspace, "workspace");
  const version = object(workspace.package, "workspace.package").version;
  requireThat(typeof version === "string", "workspace.package.version must be a string");
  return parseVersion(version);
}

class FilePlan implements VersionEdit {
  readonly before: string;
  after: string;
  constructor(root: string, public readonly path: string) {
    this.before = this.after = read(root, path);
  }
  replace(pattern: RegExp, count: number, update: (match: RegExpExecArray) => string): void {
    const matches = [...this.after.matchAll(pattern)];
    requireThat(matches.length === count, `${this.path}: expected ${count} catalog matches for ${pattern}, got ${matches.length}`);
    for (const match of matches.reverse()) {
      this.after = this.after.slice(0, match.index!) + update(match) + this.after.slice(match.index! + match[0].length);
    }
  }
}

function changeField(file: FilePlan, pattern: RegExp, before: string, after: string, count = 1): void {
  file.replace(pattern, count, match => {
    requireThat(match[2] === before, `${file.path}: version drift, expected ${before}, got ${match[2]}`);
    return match[1]! + after + match[3]!;
  });
}

function parseDate(date: string): string {
  requireThat(/^\d{4}-\d{2}-\d{2}$/.test(date) && !date.startsWith("0000-"), "expected release date YYYY-MM-DD");
  const parsed = new Date(`${date}T00:00:00Z`);
  requireThat(Number.isFinite(parsed.getTime()) && parsed.toISOString().slice(0, 10) === date, "invalid release calendar date");
  return date;
}

function requireForward(current: string, next: string): void {
  const [major, minor, patch] = current.split(".").map(BigInt);
  const [nextMajor, nextMinor, nextPatch] = next.split(".").map(BigInt);
  requireThat(
    nextMajor! > major! ||
      (nextMajor === major && nextMinor! > minor!) ||
      (nextMajor === major && nextMinor === minor && nextPatch! >= patch!),
    "release version must not decrease",
  );
}

interface Member { name: string; path: string; doc: Record<string, unknown> }

function workspaceMembers(root: string, version: string): Member[] {
  const members = readdirSync(join(root, "crates"), { withFileTypes: true }).filter(entry => entry.isDirectory()).map(entry => {
    const path = `crates/${entry.name}/Cargo.toml`;
    const doc = toml(read(root, path), path);
    const pkg = object(doc.package, path);
    const expectedName = entry.name;
    requireThat(pkg.name === expectedName && MEMBERS.includes(expectedName), `${path}: workspace member inventory changed`);
    const inherited = typeof pkg.version === "object" && pkg.version !== null && object(pkg.version, path).workspace === true;
    requireThat(inherited || pkg.version === version, `${path}: package version differs`);
    return { name: expectedName, path, doc };
  });
  requireThat(sameNames(members.map(member => member.name), MEMBERS), "workspace member inventory changed");
  return members;
}

/** Only inline path requirements are rewritten; a new TOML layout requires catalog review. */
function planRequirements(file: FilePlan, groups: Record<string, unknown>[], root: string, members: Member[], current: string, next: string): void {
  const counts = new Map<string, number>();
  for (const group of groups) {
    for (const [alias, raw] of Object.entries(group)) {
      if (typeof raw !== "object" || raw === null) {
        requireThat(!MEMBERS.includes(alias), `${file.path}: internal dependency ${alias} needs an explicit workspace/path contract`);
        continue;
      }
      const dep = object(raw, alias);
      if (dep.workspace === true) continue;
      const name = typeof dep.package === "string" ? dep.package : alias;
      if (dep.path === undefined) {
        requireThat(!MEMBERS.includes(name), `${file.path}: internal dependency ${alias} has no local path`);
        continue;
      }
      const member = members.find(candidate => candidate.name === name);
      requireThat(member && typeof dep.path === "string", `${file.path}: unknown local dependency ${alias}`);
      requireThat(resolve(root, dirname(file.path), dep.path) === resolve(root, dirname(member.path)), `${file.path}: unexpected dependency path for ${alias}`);
      if (dep.version !== undefined) {
        requireThat(dep.version === minorRequirement(current), `${file.path}: wrong internal requirement for ${alias}`);
        counts.set(alias, (counts.get(alias) ?? 0) + 1);
      }
    }
  }
  for (const [alias, count] of counts) {
    changeField(
      file,
      new RegExp(`^([ \\t]*${escape(alias)}[ \\t]*=[ \\t]*\\{[^\\r\\n]*?\\bversion[ \\t]*=[ \\t]*")([^"]+)("[^\\r\\n]*)$`, "gm"),
      minorRequirement(current),
      minorRequirement(next),
      count,
    );
  }
}

function dependencyGroups(doc: Record<string, unknown>): Record<string, unknown>[] {
  const targets = Object.values(object(doc.target ?? {}, "target")).map(value => object(value, "target group"));
  return [doc, ...targets].flatMap(group => DEPENDENCY_KINDS.map(kind => object(group[kind] ?? {}, kind)));
}

function planCargo(root: string, current: string, next: string): FilePlan[] {
  const rootFile = new FilePlan(root, "Cargo.toml");
  const workspace = object(toml(rootFile.before, rootFile.path).workspace, "workspace");
  const expectedMembers = MEMBERS.map(name => `crates/${name}`);
  requireThat(
    Array.isArray(workspace.members) && workspace.members.every(member => typeof member === "string") &&
    sameNames(workspace.members, expectedMembers) && workspace.exclude === undefined,
    "workspace membership layout changed",
  );
  const members = workspaceMembers(root, current);
  const requirements = object(workspace.dependencies ?? {}, "workspace.dependencies");
  const names = new Set(members.map(member => member.name));
  for (const member of members) {
    for (const group of dependencyGroups(member.doc)) {
      for (const [alias, raw] of Object.entries(group)) {
        if (typeof raw !== "object" || raw === null || object(raw, alias).workspace !== true) continue;
        requireThat(requirements[alias] !== undefined, `${member.path}: missing workspace dependency ${alias}`);
        if (names.has(alias)) requireThat(object(requirements[alias], alias).path !== undefined, `internal workspace dependency ${alias} has no path`);
      }
    }
  }
  changeField(rootFile, /(^\[workspace\.package\]\r?\nversion\s*=\s*")([^"]+)(")/gm, current, next);
  planRequirements(rootFile, [requirements], root, members, current, next);
  const files = [rootFile];
  for (const member of members) {
    const file = new FilePlan(root, member.path);
    if (typeof object(member.doc.package, member.path).version === "string") {
      changeField(file, /(^version\s*=\s*")([^"]+)(")/gm, current, next);
    }
    planRequirements(file, dependencyGroups(member.doc), root, members, current, next);
    files.push(file);
  }
  return [...files, planCargoLock(root, current, next)];
}

function planCargoLock(root: string, current: string, next: string): FilePlan {
  const file = new FilePlan(root, "Cargo.lock");
  const packages = toml(file.before, file.path).package;
  requireThat(Array.isArray(packages), "Cargo.lock: missing packages");
  const local = packages.map(raw => object(raw, "lock package")).filter(pkg => pkg.source === undefined);
  requireThat(sameNames(local.map(pkg => String(pkg.name)), MEMBERS), `Cargo.lock: source-less inventory changed (expected all ${MEMBERS.length} workspace packages)`);
  for (const pkg of local) requireThat(pkg.version === current, `Cargo.lock: wrong workspace version for ${pkg.name}`);
  let changed = 0;
  file.after = file.before.replace(/^\[\[package\]\][\s\S]*?(?=^\[\[package\]\]|$(?![\s\S]))/gm, block => {
    const parsed = toml(block, "lock block").package as Record<string, unknown>[];
    const pkg = parsed[0]!;
    if (pkg.source !== undefined) return block;
    changed++;
    return block.replace(/^(version\s*=\s*")[^"]+(".*)$/m, (_, prefix, suffix) => prefix + next + suffix);
  });
  requireThat(changed === MEMBERS.length, "Cargo.lock: unsupported package layout");
  return file;
}

function planPackages(root: string, current: string, next: string): FilePlan[] {
  return NPM.map(name => {
    const dir = NPM_DIRS[name];
    const lockPath = `${dir}/package-lock.json`;
    if (existsSync(join(root, lockPath))) throw new ManualPromotionRequired([lockPath], "new source-package lock needs an explicit version policy");
    const file = new FilePlan(root, `${dir}/package.json`);
    const pkg = object(JSON.parse(file.before), file.path);
    requireThat(pkg.name === name && pkg.version === current, `${file.path}: source package identity/version differs`);
    changeField(file, /(^\s*"version"\s*:\s*")([^"]+)(")/gm, current, next);
    return file;
  });
}

function planCitation(root: string, current: string, next: string, date: string): FilePlan {
  const file = new FilePlan(root, "CITATION.cff");
  changeField(file, /(^version:\s*")([^"]+)(")/gm, current, next);
  file.replace(/(^date-released:\s*")([^"]+)(")/gm, 1, match => {
    parseDate(match[2]!);
    return match[1]! + date + match[3]!;
  });
  return file;
}

/** No writes, subprocesses or network. The coordinator must CAS before applying a plan. */
export function planVersionEdits(root: string, next: string, date: string): VersionEdit[] {
  next = parseVersion(next);
  date = parseDate(date);
  const current = currentVersion(root);
  requireForward(current, next);
  checkVersions(root, current);
  return [
    ...planCargo(root, current, next),
    ...planPackages(root, current, next),
    planCitation(root, current, next, date),
  ]
    .filter(file => file.before !== file.after)
    .map(({ path, before, after }) => ({ path, before, after }))
    .sort((left, right) => (left.path < right.path ? -1 : left.path > right.path ? 1 : 0));
}
