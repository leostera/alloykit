import { REPO, requireThat } from "../../.github/scripts/release/model.ts";
import type { Run } from "./git.ts";

export interface WorkflowRun {
  databaseId: number;
  headSha: string;
  event: string;
  status: string;
  conclusion: string | null;
  url: string;
}

export function parseRuns(raw: unknown, source: string, expectedEvent = "push"): WorkflowRun[] {
  requireThat(Array.isArray(raw), "invalid workflow run response");
  return raw.map(row => {
    requireThat(row && typeof row === "object", "invalid workflow run");
    const { databaseId, headSha, event, status, conclusion, url } = row as Record<string, unknown>;
    requireThat(
      Number.isSafeInteger(databaseId) && (databaseId as number) > 0 && headSha === source && event === expectedEvent &&
      typeof status === "string" && (conclusion === null || typeof conclusion === "string") &&
      typeof url === "string" && url === `https://github.com/${REPO}/actions/runs/${databaseId}`,
      "workflow run identity differs",
    );
    return {
      databaseId: databaseId as number,
      headSha: headSha as string,
      event: event as string,
      status,
      conclusion: conclusion as string | null,
      url,
    };
  });
}

export async function runs(run: Run, workflow: string, source: string, branch?: string, event = "push"): Promise<WorkflowRun[]> {
  const args = ["gh", "run", "list", "--repo", REPO, "--workflow", workflow,
    "--commit", source, "--event", event, "--limit", "100", "--json",
    "databaseId,headSha,event,status,conclusion,url"];
  if (branch) args.push("--branch", branch);
  return parseRuns(JSON.parse(await run(args)), source, event);
}

/** Waiting is bounded; a network failure or missing check is never a successful check. */
export async function waitForCI(run: Run, source: string, sleep = Bun.sleep): Promise<void> {
  const deadline = Date.now() + 60 * 60 * 1000;
  while (Date.now() < deadline) {
    const found = await runs(run, "ci.yml", source, "main");
    requireThat(found.length <= 1, "ambiguous main CI runs; inspect before tagging");
    if (found.length === 1) {
      const check = found[0]!;
      console.log(`CI: ${check.url} (${check.status})`);
      if (check.status === "completed") {
        requireThat(check.conclusion === "success", "main CI did not pass; no tag created; repair main, then --resume");
        return;
      }
    }
    await sleep(15_000);
  }
  throw new Error("main CI timed out; no tag created; inspect checks, then --resume");
}

export async function printReleaseStatus(run: Run, source: string, tag: string): Promise<WorkflowRun[]> {
  const producer = await runs(run, "release.yml", source, tag);
  const verifier = await runs(run, "verify-release.yml", source, undefined, "workflow_run");
  for (const [label, entries] of [["Release", producer], ["Public verification", verifier]] as const) {
    if (entries.length === 0) console.log(`${label}: not started`);
    for (const item of entries) console.log(`${label}: ${item.conclusion || item.status} ${item.url}`);
  }
  // A producer success alone is not public verification, and the verifier checks its own provenance.
  console.log("Only a successful independent public-verification run establishes a complete release.");
  return producer;
}
