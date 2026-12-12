import { realpathSync } from "node:fs";
import { resolve } from "node:path";
import { REPO, requireThat } from "../../.github/scripts/release/model.ts";

export type Run = (argv: string[]) => Promise<string>;

/** Commands are argument arrays, never shell fragments; credentials never enter logs. */
export function runner(root: string): Run {
  return async (argv) => {
    const child = Bun.spawn(argv, { cwd: root, stdout: "pipe", stderr: "inherit" });
    const output = await new Response(child.stdout).text();
    requireThat(await child.exited === 0, `command failed: ${argv[0]} ${argv[1] ?? ""}`);
    return output.trim();
  };
}

export const PUSH = [
  "git", "-c", "credential.helper=", "-c", "credential.https://github.com.helper=",
  "-c", "credential.https://github.com.helper=!gh auth git-credential", "push", "origin",
];

export interface MainIdentity { source: string }

export async function cleanMain(root: string, run: Run): Promise<MainIdentity> {
  const [gitDir, commonDir] = (await run([
    "git", "rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir",
  ])).split("\n");
  requireThat(Boolean(gitDir && commonDir) && realpathSync(gitDir!) === realpathSync(commonDir!),
    "release must run in the actual main clone, not a linked worktree");
  const top = await run(["git", "rev-parse", "--show-toplevel"]);
  requireThat(realpathSync(top) === realpathSync(root), "wrong release source root");
  requireThat(await run(["git", "branch", "--show-current"]) === "main", "release requires main");
  const origin = await run(["git", "remote", "get-url", "origin"]);
  requireThat([`https://github.com/${REPO}.git`, `git@github.com:${REPO}.git`].includes(origin),
    "unexpected origin; refusing another repository");
  requireThat(await run(["git", "status", "--porcelain=v1", "--untracked-files=all"]) === "",
    "main has staged, unstaged or untracked files; integrate them before releasing");
  await run(["git", "fetch", "--no-tags", "origin"]);
  const source = await run(["git", "rev-parse", "HEAD"]);
  requireThat(/^[a-f0-9]{40}$/.test(source), "invalid HEAD");
  requireThat(source === await run(["git", "rev-parse", "refs/remotes/origin/main"]),
    "HEAD differs from freshly fetched origin/main");
  return { source };
}

/** OIDC trust names this environment; GitHub silently creates an empty one if it is missing. */
export function checkEnvironment(raw: unknown, policies: unknown): void {
  const env = raw as Record<string, unknown> | null;
  const rules = env?.protection_rules;
  requireThat(env?.name === "release" && Array.isArray(rules), "missing release environment");
  const depPolicy = env.deployment_branch_policy as Record<string, unknown> | null | undefined;
  requireThat(depPolicy?.custom_branch_policies === true &&
    depPolicy?.protected_branches === false, "release must use custom tag-only policies");
  const branches = (policies as Record<string, unknown> | null)?.branch_policies as Array<Record<string, unknown>> | undefined;
  requireThat(Array.isArray(branches) && branches.length === 1 &&
    branches[0]?.type === "tag" && branches[0]?.name === "v*", "release environment must allow only tags v*");
}

export async function protectedEnvironment(run: Run): Promise<void> {
  const prefix = ["gh", "api", `repos/${REPO}/environments/release`];
  checkEnvironment(JSON.parse(await run(prefix)), JSON.parse(await run([...prefix.slice(0, -1),
    `repos/${REPO}/environments/release/deployment-branch-policies`])));
}

export async function remoteTag(run: Run, tag: string): Promise<string | undefined> {
  const rows = (await run(["git", "ls-remote", "--tags", "origin", `refs/tags/${tag}`, `refs/tags/${tag}^{}`]))
    .split("\n").filter(Boolean).map(line => line.split(/\s+/));
  if (rows.length === 0) return undefined;
  const peeled = rows.find(row => row[1] === `refs/tags/${tag}^{}`);
  requireThat(rows.length === 2 && peeled && /^[a-f0-9]{40}$/.test(peeled[0]!),
    "release tag exists but is not an annotated tag; never move it");
  return peeled[0];
}

export function sameSource(actual: MainIdentity, expected: MainIdentity): void {
  requireThat(actual.source === expected.source, "release freeze changed; stop and reconcile, never retag");
}

export function absolutePaths(root: string, paths: readonly string[]): string[] {
  return paths.map(path => {
    const absolute = resolve(root, path);
    requireThat(absolute.startsWith(`${resolve(root)}/`) && !path.startsWith(".git/"), "unsafe version path");
    return absolute;
  });
}
