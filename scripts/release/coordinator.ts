import { lstatSync, readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { createInterface } from "node:readline/promises";
import { REPO, checkVersions, parseVersion, requireThat } from "../../.github/scripts/release/model.ts";
import { absolutePaths, cleanMain, protectedEnvironment, PUSH, remoteTag, runner, sameSource, type Run } from "./git.ts";
import { currentVersion, planVersionEdits, type VersionEdit } from "./versions.ts";
import { printReleaseStatus, waitForCI } from "./runs.ts";

export interface Options {
  version: string;
  mode: "release" | "plan" | "resume" | "status";
  confirm?: string;
  retryFailed: boolean;
}

export const HELP = `Usage: bun run release --version MAJOR.MINOR.PATCH [--plan | --resume | --status]

  --plan                 Read-only version edit preview (fetches main)
  --resume               Resume prepared main, or inspect an immutable existing release
  --retry-failed         With --resume, request retry of the existing failed Release run
  --status               Read-only producer and independent-verifier status
  --confirm vMAJOR.MINOR.PATCH  Explicit noninteractive preparation/tag approval

Default: require clean synchronized actual main; review scoped version edits;
commit/push versions; wait for CI; confirm and push an annotated immutable tag.
Pushing the tag publishes npm and GitHub; there is no later approval.
No registry login, credential creation, alternate checkout or force operation.
`;

export function parseOptions(args: string[]): Options {
  const values = new Map<string, string | true>();
  const flags = new Set(["--plan", "--resume", "--status", "--retry-failed"]);
  for (let index = 0; index < args.length; index++) {
    const key = args[index]!;
    requireThat(!values.has(key), `duplicate option: ${key}`);
    if (flags.has(key)) values.set(key, true);
    else {
      requireThat(key === "--version" || key === "--confirm", `unknown option: ${key}`);
      const value = args[++index];
      requireThat(value && !value.startsWith("--"), `missing value: ${key}`);
      values.set(key, value);
    }
  }
  requireThat(typeof values.get("--version") === "string", "--version is required");
  const version = parseVersion(values.get("--version") as string);
  const modes = ["plan", "resume", "status"] as const;
  const selected = modes.filter(mode => values.has(`--${mode}`));
  requireThat(selected.length <= 1, "choose only one mode");
  const mode: Options["mode"] = selected.length === 0 ? "release" : selected[0]!;
  const confirm = values.get("--confirm") as string | undefined;
  requireThat(confirm === undefined || confirm === `v${version}`, "--confirm must equal the requested canonical tag");
  requireThat(confirm === undefined || mode === "release" || mode === "resume", "read-only modes cannot accept approval");
  const retryFailed = values.has("--retry-failed");
  requireThat(!retryFailed || mode === "resume", "--retry-failed requires --resume");
  return { version, mode, confirm, retryFailed };
}

export async function approve(options: Options, action: string): Promise<void> {
  const tag = `v${options.version}`;
  if (options.confirm === tag) return;
  requireThat(process.stdin.isTTY && process.stdout.isTTY,
    "interactive approval required; use --confirm <exact-tag> only after explicit release approval");
  const terminal = createInterface({ input: process.stdin, output: process.stdout });
  try {
    requireThat(await terminal.question(`${action}\nType ${tag} to approve: `) === tag, "release not approved; stopped");
  } finally { terminal.close(); }
}

/** Compare-and-swap every planned file; never overwrite another session's edits. */
export function applyEdits(root: string, edits: VersionEdit[]): void {
  const paths = absolutePaths(root, edits.map(edit => edit.path));
  requireThat(new Set(paths).size === paths.length && paths.length > 0, "invalid version edit inventory");
  for (const [index, file] of paths.entries()) {
    requireThat(lstatSync(file).isFile() && readFileSync(file, "utf8") === edits[index]!.before,
      `source changed: ${edits[index]!.path}`);
  }
  // Leave partial preparation visible after I/O failure. Never reset/stash/restore to conceal it.
  for (const [index, file] of paths.entries()) writeFileSync(file, edits[index]!.after);
}

async function prepare(root: string, run: Run, options: Options): Promise<void> {
  const before = await cleanMain(root, run);
  const date = new Date().toISOString().slice(0, 10);
  const edits = planVersionEdits(root, options.version, date);
  console.log(`Prepare ${currentVersion(root)} → ${options.version} on ${before.source}:`);
  for (const edit of edits) console.log(`  ${edit.path}`);
  if (options.mode === "plan") return;
  await protectedEnvironment(run);
  await approve(options, "Prepare and push ONLY these version files to main. Publication tag follows only after passing CI and a final freeze check.");
  sameSource(await cleanMain(root, run), before);
  requireThat(await remoteTag(run, `v${options.version}`) === undefined, "tag already exists; use --status or --resume");
  applyEdits(root, edits);
  checkVersions(root, options.version);
  await run(["bun", "run", "test:release"]);
  const changed = (await run(["git", "diff", "--name-only"])).split("\n").filter(Boolean).sort();
  requireThat(JSON.stringify(changed) === JSON.stringify(edits.map(edit => edit.path).sort()),
    "unexpected preparation changes; retained for inspection, no commit created");
  requireThat(await run(["git", "diff", "--cached", "--name-only"]) === "" &&
    await run(["git", "ls-files", "--others", "--exclude-standard"]) === "", "index or untracked files changed during preparation");
  for (const edit of edits) requireThat(readFileSync(resolve(root, edit.path), "utf8") === edit.after,
    `prepared bytes changed: ${edit.path}`);
  requireThat(await run(["git", "rev-parse", "HEAD"]) === before.source, "HEAD moved during preparation");
  await run(["git", "fetch", "--no-tags", "origin"]);
  requireThat(await run(["git", "rev-parse", "origin/main"]) === before.source, "main advanced during preparation; stop and reconcile");
  await run(["git", "add", "--", ...edits.map(edit => edit.path)]);
  console.log(await run(["git", "diff", "--cached", "--stat"]));
  await run(["git", "-c", "user.name=Leo Ostera", "-c", "user.email=lostera@cloudflare.com",
    "commit", "-m", `chore: prepare ${options.version} release`, "--", ...edits.map(edit => edit.path)]);
  await run([...PUSH, "main"]);
}

async function tagPrepared(root: string, run: Run, options: Options): Promise<void> {
  const frozen = await cleanMain(root, run);
  checkVersions(root, options.version);
  await waitForCI(run, frozen.source);
  await protectedEnvironment(run);
  await approve(options, `Create and push immutable annotated tag v${options.version} at ${frozen.source}. This builds and publishes npm and GitHub with no further approval. The site is deployed separately.`);
  sameSource(await cleanMain(root, run), frozen);
  const tag = `v${options.version}`;
  requireThat(await remoteTag(run, tag) === undefined, "remote tag appeared; inspect instead of creating another release");
  const local = await run(["git", "tag", "--list", tag]);
  requireThat(local === "", "local tag exists; inspect it and explicitly push the verified original, never recreate it");
  await run(["git", "-c", "user.name=Leo Ostera", "-c", "user.email=lostera@cloudflare.com",
    "tag", "--annotate", tag, frozen.source, "--message", `AlloyKit ${options.version}\n\nSource: ${frozen.source}`]);
  sameSource(await cleanMain(root, run), frozen);
  await run([...PUSH, `refs/tags/${tag}`]);
  requireThat(await remoteTag(run, tag) === frozen.source, "remote tag identity differs; stop and reconcile");
  console.log(`Frozen ${tag} at ${frozen.source}. Keep main unchanged until every channel is verified.`);
  await printReleaseStatus(run, frozen.source, tag);
}

async function resumeExisting(root: string, run: Run, options: Options, source: string): Promise<void> {
  const tag = `v${options.version}`;
  const producer = await printReleaseStatus(run, source, tag);
  if (!options.retryFailed) return;
  sameSource(await cleanMain(root, run), { source });
  await protectedEnvironment(run);
  requireThat(producer.length === 1, "ambiguous/missing producer; never create a replacement run");
  const original = producer[0]!;
  requireThat(original.status === "completed" && original.conclusion === "failure", "producer is not a completed failed run");
  await approve(options, `Retry only failed jobs of ORIGINAL run ${original.databaseId} at ${source}. Public bytes are reconciled; conflicts stop.`);
  sameSource(await cleanMain(root, run), { source });
  requireThat(await remoteTag(run, tag) === source, "immutable tag moved; refusing recovery");
  await run(["gh", "run", "rerun", String(original.databaseId), "--failed", "--repo", REPO]);
}

export async function execute(root: string, run: Run, options: Options): Promise<void> {
  const tag = `v${options.version}`;
  const publishedSource = await remoteTag(run, tag);
  if (options.mode === "status") {
    requireThat(publishedSource, "release tag does not exist");
    await printReleaseStatus(run, publishedSource, tag);
    return;
  }
  if (options.mode === "resume" && publishedSource) {
    if (options.retryFailed) requireThat(!process.env.CI, "run operator recovery outside CI");
    await resumeExisting(root, run, options, publishedSource);
    return;
  }
  requireThat(!process.env.CI || options.mode === "plan", "operator release command cannot mutate from CI");
  requireThat(publishedSource === undefined, "release tag already exists; use --status or --resume");
  requireThat(!options.retryFailed, "there is no original run to retry");
  if (options.mode === "resume") {
    requireThat(currentVersion(root) === options.version, "no prepared version; omit --resume");
  } else await prepare(root, run, options);
  if (options.mode !== "plan") await tagPrepared(root, run, options);
}

export async function main(args = process.argv.slice(2)): Promise<void> {
  if (args.length === 1 && args[0] === "--help") { console.log(HELP); return; }
  const options = parseOptions(args);
  const root = resolve(import.meta.dir, "../..");
  await execute(root, runner(root), options);
}
