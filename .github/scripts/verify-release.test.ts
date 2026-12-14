import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import * as crypto from "node:crypto";
import * as path from "node:path";

type Step = { id?: string; uses?: string; with?: Record<string, unknown>; run?: string; env?: Record<string, string> };
type Workflow = {
  on: Record<string, unknown>;
  permissions: Record<string, string>;
  jobs: { verify: { "runs-on": string; permissions?: unknown; environment?: unknown; steps: Step[] } };
};
const workflow = Bun.YAML.parse(readFileSync(new URL("../workflows/verify-release.yml", import.meta.url), "utf8")) as Workflow;
const steps = workflow.jobs.verify.steps;
const bootstrap = steps.find((step) => step.id === "identity")!;
const verifier = steps.find((step) => step.run?.includes("verify_release.py"))!;
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
const authenticate = new AsyncFunction("github", "context", "core", "require", "process", bootstrap.with!.script);
const sha = "a".repeat(40);
const tagSha = "b".repeat(40);
const zip = Buffer.from("original API ZIP bytes; deliberately not a re-zipped directory");

function fixture() {
  const repository = { id: 91, full_name: "leostera/alloykit" };
  const run = {
    id: 123, run_attempt: 1, workflow_id: 456,
    repository: { ...repository }, head_repository: { ...repository },
    event: "push", status: "completed", conclusion: "success",
    head_branch: "v7.8.0", head_sha: sha, path: ".github/workflows/release.yml",
  };
  return {
    context: {
      eventName: "workflow_run", repo: { owner: "leostera", repo: "alloykit" },
      payload: { repository, workflow_run: structuredClone(run) },
    },
    process: { platform: "darwin", arch: "arm64", env: { RUNNER_TEMP: "/private/runner-temp" } },
    run,
    workflow: { id: 456, path: ".github/workflows/release.yml" },
    ref: { ref: "refs/tags/v7.8.0", object: { type: "tag", sha: tagSha } },
    annotated: { sha: tagSha, tag: "v7.8.0", object: { type: "commit", sha } },
    inventory: {
      total_count: 1,
      artifacts: [{
        id: 789, name: "npm-tested-tarballs", expired: false, size_in_bytes: zip.length,
        digest: "sha256:" + createHash("sha256").update(zip).digest("hex"),
        workflow_run: { id: 123, repository_id: 91, head_repository_id: 91, head_branch: "v7.8.0", head_sha: sha },
      }],
    },
    download: zip as Buffer | ArrayBuffer,
  };
}
type Fixture = ReturnType<typeof fixture>;

function harness(data = fixture(), failedRequest?: string) {
  const calls: { method: string; args: unknown }[] = [];
  const files = new Map<string, Buffer>();
  const outputs = new Map<string, string>();
  function api(method: string, response: () => unknown) {
    return async (args: unknown) => {
      calls.push({ method, args });
      if (method === failedRequest) throw new Error("HTTP 403 fixture; never treat as absence");
      return { data: response() };
    };
  }
  const github = {
    rest: {
      actions: {
        getWorkflowRun: api("getWorkflowRun", () => data.run),
        getWorkflow: api("getWorkflow", () => data.workflow),
        listWorkflowRunArtifacts: api("listWorkflowRunArtifacts", () => data.inventory),
        downloadArtifact: api("downloadArtifact", () => data.download),
      },
      git: {
        getRef: api("getRef", () => data.ref),
        getTag: api("getTag", () => data.annotated),
      },
    },
  };
  const modules: Record<string, unknown> = {
    "node:crypto": crypto,
    "node:path": path,
    "node:fs": {
      writeFileSync: (file: string, bytes: string | Buffer, options: { flag: string; mode: number }) => {
        expect(options).toEqual({ flag: "wx", mode: 0o600 });
        expect(files.has(file)).toBe(false);
        files.set(file, Buffer.from(bytes));
      },
    },
  };
  return {
    files,
    outputs,
    calls,
    run: () => authenticate(
      github,
      data.context,
      { setOutput: (name: string, value: string) => outputs.set(name, value) },
      (name: string) => {
        if (!(name in modules)) throw new Error(`unexpected module ${name}`);
        return modules[name];
      },
      data.process,
    ),
  };
}

for (const annotated of [true, false]) {
  test(`accept pinned ${annotated ? "annotated" : "lightweight"} tag, retain original ZIP and exact identity`, async () => {
    const data = fixture();
    if (!annotated) data.ref.object = { type: "commit", sha };
    const h = harness(data);
    await h.run();
    const testedZip = "/private/runner-temp/alloykit-tested-123-1.zip";
    expect(h.files.get(testedZip)).toEqual(zip);
    expect(Object.fromEntries(h.outputs)).toEqual({ tag: "v7.8.0", commit: sha, run_id: "123", tested_zip: testedZip });
    const identity = JSON.parse(h.files.get("/private/runner-temp/alloykit-release-identity.json")!.toString());
    expect(identity.producer).toEqual({ run_id: 123, run_attempt: 1, workflow_id: 456, event: "push" });
    expect(identity.artifact).toMatchObject({ id: 789, run_id: 123, digest: data.inventory.artifacts[0]!.digest });
    expect(h.calls.find((call) => call.method === "downloadArtifact")!.args).toEqual({
      owner: "leostera", repo: "alloykit", artifact_id: 789, archive_format: "zip",
    });
    expect(h.calls.find((call) => call.method === "listWorkflowRunArtifacts")!.args).toMatchObject({
      run_id: 123, name: "npm-tested-tarballs", per_page: 100,
    });
  });
}

test("GitHub ArrayBuffer download and tag-qualified workflow path preserve the ZIP", async () => {
  const data = fixture();
  data.download = Uint8Array.from(zip).buffer;
  data.run.path = data.context.payload.workflow_run.path = ".github/workflows/release.yml@refs/tags/v7.8.0";
  const h = harness(data);
  await h.run();
  expect(h.files.get("/private/runner-temp/alloykit-tested-123-1.zip")).toEqual(zip);
});

test("publication retry may finish on attempt 2 with the original staging artifact", async () => {
  const data = fixture();
  data.run.run_attempt = data.context.payload.workflow_run.run_attempt = 2;
  const h = harness(data);
  await h.run();
  const identity = JSON.parse(h.files.get("/private/runner-temp/alloykit-release-identity.json")!.toString());
  expect(identity.producer.run_attempt).toBe(2);
  expect(identity.artifact.id).toBe(789);
  expect(h.files.get("/private/runner-temp/alloykit-tested-123-2.zip")).toEqual(zip);
});

type Refusal = { name: string; change: (data: Fixture) => void; error: RegExp; afterDownload?: boolean };
const refusals: Refusal[] = [
  { name: "arbitrary dispatch", change: (d) => { d.context.eventName = "workflow_dispatch"; }, error: /wrong verification event/ },
  { name: "fork context", change: (d) => { d.context.repo.owner = "fork"; }, error: /wrong verification event/ },
  { name: "wrong webhook repository", change: (d) => { d.context.payload.repository.full_name = "other/alloykit"; }, error: /wrong verification event/ },
  { name: "invalid repository ID", change: (d) => { d.context.payload.repository.id = 0; }, error: /wrong verification event/ },
  { name: "Linux host", change: (d) => { d.process.platform = "linux"; }, error: /native macOS ARM64/ },
  { name: "Intel/Rosetta host", change: (d) => { d.process.arch = "x64"; }, error: /native macOS ARM64/ },
  { name: "invalid run ID", change: (d) => { d.context.payload.workflow_run.id = -1; }, error: /missing producer run identity/ },
  { name: "missing run attempt", change: (d) => { d.context.payload.workflow_run.run_attempt = 0; }, error: /missing producer run identity/ },
  { name: "fork producer", change: (d) => { d.run.repository.full_name = "fork/alloykit"; }, error: /source is not this repository/ },
  { name: "fork head", change: (d) => { d.run.head_repository.id = 92; }, error: /source is not this repository/ },
  { name: "fork event head", change: (d) => { d.context.payload.workflow_run.head_repository.full_name = "fork/alloykit"; }, error: /source is not this repository/ },
  { name: "dispatch producer", change: (d) => { d.run.event = "workflow_dispatch"; }, error: /successful PUSH/ },
  { name: "PR event", change: (d) => { d.context.payload.workflow_run.event = "pull_request"; }, error: /successful PUSH/ },
  { name: "producer still running", change: (d) => { d.run.status = "in_progress"; }, error: /successful PUSH/ },
  { name: "failed producer", change: (d) => { d.run.conclusion = "failure"; }, error: /successful PUSH/ },
  { name: "cancelled event", change: (d) => { d.context.payload.workflow_run.conclusion = "cancelled"; }, error: /successful PUSH/ },
  { name: "wrong workflow ID", change: (d) => { d.run.workflow_id = 457; }, error: /not release.yml/ },
  { name: "wrong workflow path", change: (d) => { d.workflow.path = ".github/workflows/other.yml"; }, error: /not release.yml/ },
  { name: "wrong producer path", change: (d) => { d.run.path = ".github/workflows/other.yml"; }, error: /unexpected producer workflow path/ },
  { name: "unrelated ref suffix", change: (d) => { d.run.path += "@refs/heads/main"; }, error: /unexpected producer workflow path/ },
  { name: "run ID changed", change: (d) => { d.run.id = 124; }, error: /identity changed/ },
  { name: "run attempt changed", change: (d) => { d.run.run_attempt = 2; }, error: /identity changed/ },
  { name: "commit changed", change: (d) => { d.run.head_sha = "c".repeat(40); }, error: /identity changed/ },
  { name: "branch changed", change: (d) => { d.run.head_branch = "v7.9.0"; }, error: /identity changed/ },
  { name: "branch push", change: (d) => { d.run.head_branch = d.context.payload.workflow_run.head_branch = "main"; }, error: /canonical release tag/ },
  { name: "prerelease tag", change: (d) => { d.run.head_branch = d.context.payload.workflow_run.head_branch = "v7.8.1-rc.1"; }, error: /canonical release tag/ },
  { name: "tag with leading zero", change: (d) => { d.run.head_branch = d.context.payload.workflow_run.head_branch = "v07.8.0"; }, error: /canonical release tag/ },
  { name: "shell injection tag", change: (d) => { d.run.head_branch = d.context.payload.workflow_run.head_branch = "v7.8.0\n$(false)"; }, error: /canonical release tag/ },
  { name: "short commit", change: (d) => { d.run.head_sha = d.context.payload.workflow_run.head_sha = "aaaaaaa"; }, error: /canonical release tag/ },
  { name: "wrong tag ref", change: (d) => { d.ref.ref = "refs/heads/v7.8.0"; }, error: /wrong tag ref/ },
  { name: "wrong annotated tag SHA", change: (d) => { d.annotated.sha = sha; }, error: /wrong annotated tag/ },
  { name: "wrong annotated tag name", change: (d) => { d.annotated.tag = "v7.9.0"; }, error: /wrong annotated tag/ },
  { name: "tag points elsewhere", change: (d) => { d.annotated.object.sha = "c".repeat(40); }, error: /different commit/ },
  { name: "nested/noncommit tag", change: (d) => { d.annotated.object.type = "tag"; }, error: /different commit/ },
  { name: "absent artifact", change: (d) => { d.inventory.total_count = 0; d.inventory.artifacts = []; }, error: /exactly one original/ },
  { name: "ambiguous artifact count", change: (d) => { d.inventory.total_count = 2; }, error: /exactly one original/ },
  { name: "duplicate artifact rows", change: (d) => { d.inventory.artifacts.push(structuredClone(d.inventory.artifacts[0]!)); }, error: /exactly one original/ },
  { name: "wrong artifact name", change: (d) => { d.inventory.artifacts[0]!.name = "npm-all"; }, error: /invalid tested artifact/ },
  { name: "expired artifact", change: (d) => { d.inventory.artifacts[0]!.expired = true; }, error: /invalid tested artifact/ },
  { name: "invalid artifact ID", change: (d) => { d.inventory.artifacts[0]!.id = 0; }, error: /invalid tested artifact/ },
  { name: "oversized artifact", change: (d) => { d.inventory.artifacts[0]!.size_in_bytes = 129 * 1024 * 1024; }, error: /invalid tested artifact/ },
  { name: "empty artifact", change: (d) => { d.inventory.artifacts[0]!.size_in_bytes = 0; }, error: /invalid tested artifact/ },
  { name: "missing digest", change: (d) => { d.inventory.artifacts[0]!.digest = ""; }, error: /invalid tested artifact/ },
  { name: "wrong digest algorithm", change: (d) => { d.inventory.artifacts[0]!.digest = "sha512:" + "a".repeat(64); }, error: /invalid tested artifact/ },
  { name: "artifact from different run", change: (d) => { d.inventory.artifacts[0]!.workflow_run.id = 124; }, error: /different run or source/ },
  { name: "artifact from different commit", change: (d) => { d.inventory.artifacts[0]!.workflow_run.head_sha = "c".repeat(40); }, error: /different run or source/ },
  { name: "artifact from different tag", change: (d) => { d.inventory.artifacts[0]!.workflow_run.head_branch = "v7.9.0"; }, error: /different run or source/ },
  { name: "artifact from different repository", change: (d) => { d.inventory.artifacts[0]!.workflow_run.repository_id = 92; }, error: /different run or source/ },
  { name: "artifact from fork head", change: (d) => { d.inventory.artifacts[0]!.workflow_run.head_repository_id = 92; }, error: /different run or source/ },
  { name: "downloaded ZIP bytes changed", change: (d) => { d.download = Buffer.from("altered ZIP"); }, error: /ZIP digest or size mismatch/, afterDownload: true },
  { name: "original ZIP digest changed", change: (d) => { d.inventory.artifacts[0]!.digest = "sha256:" + "0".repeat(64); }, error: /ZIP digest or size mismatch/, afterDownload: true },
];

for (const { name, change, error, afterDownload } of refusals) {
  test(`refuse ${name} before writing source inputs or emitting checkout outputs`, async () => {
    const data = fixture();
    change(data);
    const h = harness(data);
    await expect(h.run()).rejects.toThrow(error);
    expect(h.outputs.size).toBe(0);
    expect(h.files.size).toBe(0);
    expect(h.calls.filter((call) => call.method === "downloadArtifact").length).toBe(afterDownload ? 1 : 0);
  });
}

for (const method of ["getWorkflowRun", "getWorkflow", "getRef", "getTag", "listWorkflowRunArtifacts", "downloadArtifact"]) {
  test(`refuse ${method} API/auth failure without emitting checkout inputs`, async () => {
    const h = harness(fixture(), method);
    await expect(h.run()).rejects.toThrow(/HTTP 403/);
    expect(h.files.size).toBe(0);
    expect(h.outputs.size).toBe(0);
  });
}

test("workflow boundary is read-only and checkout is pinned only after authentication", () => {
  expect(workflow.on).toEqual({ workflow_run: { workflows: ["Release"], types: ["completed"] } });
  expect(workflow.permissions).toEqual({ contents: "read", actions: "read" });
  expect(workflow.jobs.verify["runs-on"]).toBe("macos-15");
  expect(workflow.jobs.verify.permissions).toBeUndefined();
  expect(workflow.jobs.verify.environment).toBeUndefined();
  expect(steps[0]).toBe(bootstrap);
  expect(steps[1]!.uses).toStartWith("actions/checkout@");
  expect(steps[1]!.with).toMatchObject({
    repository: "leostera/alloykit",
    ref: "${{ steps.identity.outputs.commit }}",
    "persist-credentials": false,
  });
  for (const step of steps.filter((step) => step.uses)) expect(step.uses).toMatch(/@[0-9a-f]{40}$/);
  expect(verifier.run).toContain('--tested-zip "$TESTED_ZIP" --go');
  expect(verifier.run).toContain('env -i PATH="$PATH" HOME="$RUNNER_TEMP" python3 -I');
  expect(JSON.stringify(workflow)).not.toMatch(/secrets\.|id-token|NPM_TOKEN|CARGO_REGISTRY_TOKEN|workflow_dispatch/);
});

for (const exitCode of [0, 13]) {
  test(`public verifier exit ${exitCode} is retained in JSON and returned despite runner bash -e`, () => {
    const dir = mkdtempSync(join(tmpdir(), "alloykit-verifier-test-"));
    try {
      // A fake Python command avoids all public reads, source execution and released binaries.
      writeFileSync(
        join(dir, "python3"),
        `#!/bin/sh\ntest -z "\${GH_TOKEN:-}" || exit 99\nprintf 'fixture verifier\\n'\nexit ${exitCode}\n`,
        { mode: 0o700 },
      );
      const result = Bun.spawnSync(["/bin/bash", "-e", "-o", "pipefail", "-c", verifier.run!], {
        env: {
          PATH: `${dir}:/usr/bin:/bin`,
          RUNNER_TEMP: dir,
          GH_TOKEN: "must-not-reach-verifier",
          RELEASE_TAG: "v7.8.0",
          RELEASE_COMMIT: sha,
          PRODUCER_RUN_ID: "123",
          TESTED_ZIP: join(dir, "original.zip"),
        },
      });
      expect(result.exitCode).toBe(exitCode);
      expect(JSON.parse(readFileSync(join(dir, "alloykit-release-verification.json"), "utf8"))).toEqual({
        schema: 1, tag: "v7.8.0", commit: sha, producer_run_id: 123, exit_code: exitCode,
      });
      expect(readFileSync(join(dir, "alloykit-release-verification.log"), "utf8")).toContain("fixture verifier");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
}
