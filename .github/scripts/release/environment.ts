import { REPO, object, parseSha, parseTag, requireThat } from "./model";
import { jsonRemote, readRemote, type ReadRemote } from "./io";

export function assertReleaseEnvironment(raw: unknown, rawPolicies: unknown): void {
  const env = object(raw, "release environment");
  requireThat(env.name === "release" && Array.isArray(env.protection_rules), "release environment is missing");
  // No reviewer: a pushed v* tag publishes. The tag-only policy is what OIDC trust relies on.
  const policy = object(env.deployment_branch_policy, "deployment branch policy");
  requireThat(policy.protected_branches === false && policy.custom_branch_policies === true, "custom deployment policies are required");
  const data = object(rawPolicies, "deployment policies");
  requireThat(data.total_count === 1 && Array.isArray(data.branch_policies) && data.branch_policies.length === 1,
    "release environment must allow only one tag policy");
  const only = object(data.branch_policies[0], "tag policy");
  requireThat(only.type === "tag" && only.name === "v*", "release environment must allow only tags v*");
}

export function assertSourceCi(raw: unknown, source: string): void {
  parseSha(source);
  const data = object(raw, "CI workflow runs");
  requireThat(Array.isArray(data.workflow_runs) && data.workflow_runs.length > 0, "required CI run is missing");
  const run = object(data.workflow_runs[0], "latest source CI");
  requireThat(run.head_sha === source && run.head_branch === "main" && run.event === "push"
    && run.path === ".github/workflows/ci.yml" && run.status === "completed" && run.conclusion === "success",
    "latest required source CI is not completed/successful");
  requireThat(object(run.repository, "CI repository").full_name === REPO
    && object(run.head_repository, "CI head repository").full_name === REPO, "CI source repository differs");
}

export async function checkSourceCi(source: string, read: ReadRemote = readRemote): Promise<void> {
  parseSha(source);
  const url = `https://api.github.com/repos/${REPO}/actions/workflows/ci.yml/runs?head_sha=${source}&branch=main&event=push&per_page=100`;
  assertSourceCi(await jsonRemote(read, url), source);
}

// Authenticated reads: anonymous API calls from shared runner addresses hit rate limits (HTTP 403).
export async function checkReleaseEnvironment(tag: string, read: ReadRemote = readRemote): Promise<void> {
  parseTag(tag);
  const api = `https://api.github.com/repos/${REPO}/environments/release`;
  const env = await jsonRemote(read, api);
  const policies = await jsonRemote(read, `${api}/deployment-branch-policies?per_page=100`);
  assertReleaseEnvironment(env, policies);
}
