import { afterEach, beforeEach, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { NPM, NPM_DIRS, REPO } from "../../.github/scripts/release/model.ts";
import { applyEdits, execute, parseOptions } from "./coordinator.ts";
import { checkEnvironment, cleanMain, remoteTag, sameSource, type Run } from "./git.ts";
import { parseRuns } from "./runs.ts";
import { currentVersion } from "./versions.ts";

const SOURCE = "a".repeat(40), OTHER = "b".repeat(40);
const checkout = resolve(import.meta.dir, "../..");
const roots: string[] = [];
function temp(): string {
  const root = mkdtempSync(join(tmpdir(), "alloykit-coordinator-"));
  roots.push(root);
  return root;
}
// The operator command refuses to mutate from CI; these tests simulate an operator.
const ci = process.env.CI;
beforeEach(() => { delete process.env.CI; });
afterEach(() => {
  if (ci === undefined) delete process.env.CI; else process.env.CI = ci;
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

test("the operator command refuses to mutate from CI", async () => {
  const { root, run, state, version } = harness(true);
  process.env.CI = "true";
  await expect(execute(root, run, options(version, "--resume", "--confirm", `v${version}`))).rejects.toThrow("CI");
  expect(mutations(state.calls)).toEqual([]);
});

const environment = () => ({
  name: "release",
  protection_rules: [{ type: "branch_policy" }],
  deployment_branch_policy: { custom_branch_policies: true, protected_branches: false },
});
const policies = () => ({ branch_policies: [{ type: "tag", name: "v*" }] });

function harness(withSource = false) {
  const root = temp();
  mkdirSync(join(root, ".git"));
  if (withSource) {
    const paths = [
      "Cargo.toml",
      "Cargo.lock",
      ...NPM.map(name => `${NPM_DIRS[name]}/package.json`),
      ...readdirSync(join(checkout, "crates"), { withFileTypes: true })
        .filter(d => d.isDirectory())
        .map(dir => `crates/${dir.name}/Cargo.toml`),
    ];
    for (const path of paths) {
      mkdirSync(dirname(join(root, path)), { recursive: true });
      cpSync(join(checkout, path), join(root, path));
    }
  }
  const state = {
    root,
    dirty: "",
    branch: "main",
    origin: `https://github.com/${REPO}.git`,
    source: SOURCE,
    upstream: SOURCE,
    common: join(root, ".git"),
    existingTag: false,
    tagCreated: false,
    pushed: false,
    env: environment() as unknown,
    ci: "success",
    changeAfterCI: false,
    producer: "failure",
    calls: [] as string[][],
  };
  const version = currentVersion(checkout), tag = `v${version}`;
  const run: Run = async argv => {
    state.calls.push(argv);
    const command = argv.join(" ");
    if (command.includes("ls-remote")) return state.existingTag || state.pushed
      ? `${OTHER}\trefs/tags/${tag}\n${SOURCE}\trefs/tags/${tag}^{}` : "";
    if (command === "git rev-parse --path-format=absolute --git-dir --git-common-dir") return `${root}/.git\n${state.common}`;
    if (command === "git rev-parse --show-toplevel") return root;
    if (command === "git branch --show-current") return state.branch;
    if (command === "git remote get-url origin") return state.origin;
    if (command === "git status --porcelain=v1 --untracked-files=all") return state.dirty;
    if (command === "git fetch --no-tags origin") return "";
    if (command === "git rev-parse HEAD") return state.source;
    if (command === "git rev-parse refs/remotes/origin/main") return state.upstream;
    if (command === `gh api repos/${REPO}/environments/release`) return JSON.stringify(state.env);
    if (command.endsWith("/deployment-branch-policies")) return JSON.stringify(policies());
    if (command.includes("gh run list")) {
      const workflow = argv[argv.indexOf("--workflow") + 1];
      const event = argv[argv.indexOf("--event") + 1];
      const conclusion = workflow === "ci.yml" ? state.ci : state.producer;
      if (workflow === "verify-release.yml") return "[]";
      if (workflow === "ci.yml" && state.changeAfterCI) state.source = state.upstream = OTHER;
      return JSON.stringify([{
        databaseId: 123, headSha: SOURCE, event, status: "completed", conclusion,
        url: `https://github.com/${REPO}/actions/runs/123`,
      }]);
    }
    if (command === `git tag --list ${tag}`) return state.tagCreated ? tag : "";
    if (command.includes("tag --annotate")) { state.tagCreated = true; return ""; }
    if (command.includes("push origin refs/tags/")) { state.pushed = true; return ""; }
    if (command.startsWith("gh run rerun")) return "";
    throw new Error(`unexpected command: ${command}`);
  };
  return { state, run, root, version };
}

const options = (version = "0.2.0", ...extra: string[]) => parseOptions(["--version", version, ...extra]);
const mutations = (calls: string[][]) => calls.filter(argv =>
  (argv[0] === "git" && ["commit", "--annotate", "push", "add"].some(command => argv.includes(command))) ||
  (argv[0] === "gh" && argv[1] === "run" && argv[2] === "rerun"));

test("CLI requires exact canonical version and explicit matching approval", () => {
  expect(options().mode).toBe("release");
  expect(options("0.2.0", "--plan").mode).toBe("plan");
  expect(options("0.2.0", "--confirm", "v0.2.0").confirm).toBe("v0.2.0");
  for (const args of [
    [], ["--version", "0.2.01"], ["--version", "0.02.0"],
    ["--version", "0.2.0", "--version", "0.3.0"], ["--version", "0.2.0", "--force"],
    ["--version", "0.2.0", "--confirm", "v0.3.0"], ["--version", "0.2.0", "--confirm", "yes"],
    ["--version", "0.2.0", "--status", "--resume"], ["--version", "0.2.0", "--retry-failed"],
    ["--version", "0.2.0", "--plan", "--confirm", "v0.2.0"],
  ]) expect(() => parseOptions(args)).toThrow();
});

test("clean actual main fetches freshly and returns an exact SHA", async () => {
  const { root, run, state } = harness();
  expect(await cleanMain(root, run)).toEqual({ source: SOURCE });
  expect(state.calls.some(argv => argv.join(" ") === "git fetch --no-tags origin")).toBe(true);
  expect(mutations(state.calls)).toEqual([]);
});

test.each([" M shared.rs", "M  Cargo.toml", "?? untracked.txt"])("refuses dirty main %s before any mutation", async dirty => {
  const { root, run, state } = harness();
  state.dirty = dirty;
  await expect(cleanMain(root, run)).rejects.toThrow("staged, unstaged or untracked");
  expect(mutations(state.calls)).toEqual([]);
});

test("refuses a separate worktree instead of evading the actual-main boundary", async () => {
  const { root, run, state } = harness();
  state.common = temp();
  await expect(cleanMain(root, run)).rejects.toThrow("actual main clone");
});

test("refuses wrong branch, repository or stale upstream", async () => {
  const { root, run, state } = harness();
  state.branch = "release";
  await expect(cleanMain(root, run)).rejects.toThrow("requires main");
  state.branch = "main";
  state.origin = "https://github.com/someone/alloykit.git";
  await expect(cleanMain(root, run)).rejects.toThrow("unexpected origin");
  state.origin = `https://github.com/${REPO}.git`;
  state.upstream = OTHER;
  await expect(cleanMain(root, run)).rejects.toThrow("freshly fetched");
});

test("environment needs no reviewer but exactly the tag-only policy", () => {
  expect(() => checkEnvironment(environment(), policies())).not.toThrow();
  expect(() => checkEnvironment({ ...environment(), protection_rules: [] }, policies())).not.toThrow();
  for (const env of [null, {}, { ...environment(), deployment_branch_policy: null }]) expect(() => checkEnvironment(env, policies())).toThrow();
  for (const policy of [
    {},
    { branch_policies: [] },
    { branch_policies: [{ type: "branch", name: "v*" }] },
    { branch_policies: [{ type: "tag", name: "v*" }, { type: "branch", name: "main" }] },
  ]) {
    expect(() => checkEnvironment(environment(), policy)).toThrow();
  }
});

test("version CAS never overwrites another edit, duplicate paths, traversal or symlinks", () => {
  const root = temp();
  writeFileSync(join(root, "version"), "old");
  const edit = { path: "version", before: "old", after: "new" };
  expect(() => applyEdits(root, [{ ...edit, before: "stale" }])).toThrow("source changed");
  expect(readFileSync(join(root, "version"), "utf8")).toBe("old");
  expect(() => applyEdits(root, [edit, edit])).toThrow("inventory");
  expect(() => applyEdits(root, [{ ...edit, path: "../outside" }])).toThrow("unsafe");
  symlinkSync("version", join(root, "link"));
  expect(() => applyEdits(root, [{ ...edit, path: "link" }])).toThrow("source changed");
  applyEdits(root, [edit]);
  expect(readFileSync(join(root, "version"), "utf8")).toBe("new");
});

test("remote existing tags must be annotated; lightweight tags cannot be relabeled", async () => {
  expect(await remoteTag(async () => "", "v0.2.0")).toBeUndefined();
  await expect(remoteTag(async () => `${SOURCE}\trefs/tags/v0.2.0`, "v0.2.0")).rejects.toThrow("annotated");
  expect(() => sameSource({ source: SOURCE }, { source: OTHER })).toThrow("freeze changed");
});

test("run metadata is parsed before being used to recover", () => {
  const good = {
    databaseId: 9, headSha: SOURCE, event: "push", status: "completed", conclusion: "failure",
    url: `https://github.com/${REPO}/actions/runs/9`,
  };
  expect(parseRuns([good], SOURCE)).toHaveLength(1);
  for (const change of [
    { event: "workflow_dispatch" }, { headSha: OTHER }, { databaseId: "9" },
    { url: "https://github.com/another/repo/actions/runs/9" },
  ]) expect(() => parseRuns([{ ...good, ...change }], SOURCE)).toThrow("identity");
  expect(parseRuns([{ ...good, event: "workflow_run" }], SOURCE, "workflow_run")).toHaveLength(1);
});

test("prepared-main resume tags only after successful exact-source CI", async () => {
  const { root, run, state, version } = harness(true);
  await execute(root, run, options(version, "--resume", "--confirm", `v${version}`));
  expect(state.tagCreated && state.pushed).toBe(true);
  const check = state.calls.findIndex(argv => argv.includes("ci.yml"));
  const tag = state.calls.findIndex(argv => argv.includes("--annotate"));
  expect(tag).toBeGreaterThan(check);
  expect(state.calls.filter(argv => argv.includes("commit") || argv.includes("add"))).toEqual([]);
});

test("failed CI, missing environment and freeze changes all prevent a tag", async () => {
  for (const failure of ["ci", "environment", "freeze"]) {
    const { root, run, state, version } = harness(true);
    if (failure === "ci") state.ci = "failure";
    if (failure === "environment") state.env = {};
    if (failure === "freeze") state.changeAfterCI = true;
    await expect(execute(root, run, options(version, "--resume", "--confirm", `v${version}`))).rejects.toThrow();
    expect(mutations(state.calls)).toEqual([]);
  }
});

test("existing release resume is read-only by default, even if main is dirty", async () => {
  const { root, run, state, version } = harness();
  state.existingTag = true;
  state.dirty = " M shared";
  await execute(root, run, options(version, "--resume"));
  expect(mutations(state.calls)).toEqual([]);
  expect(state.calls.some(argv => argv.includes("status"))).toBe(false);
});

test("retry uses only failed jobs of the original run and refuses changed main", async () => {
  const { root, run, state, version } = harness();
  state.existingTag = true;
  await execute(root, run, options(version, "--resume", "--retry-failed", "--confirm", `v${version}`));
  expect(mutations(state.calls).map(argv => argv.join(" "))).toEqual([`gh run rerun 123 --failed --repo ${REPO}`]);
  state.calls.length = 0;
  state.source = state.upstream = OTHER;
  await expect(execute(root, run, options(version, "--resume", "--retry-failed", "--confirm", `v${version}`))).rejects.toThrow("freeze changed");
  expect(mutations(state.calls)).toEqual([]);
});

test("successful producers cannot be rerun casually", async () => {
  const { root, run, state, version } = harness();
  state.existingTag = true;
  state.producer = "success";
  await expect(execute(root, run, options(version, "--resume", "--retry-failed", "--confirm", `v${version}`))).rejects.toThrow("failed run");
  expect(mutations(state.calls)).toEqual([]);
});
