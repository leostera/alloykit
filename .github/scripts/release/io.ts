import { createHash } from "node:crypto";
import { lstatSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { gunzipSync } from "node:zlib";
import { OUTPUT, REPO, type FileIdentity, requireThat, type Manifest } from "./model";

export function hash(bytes: Uint8Array): string {
  return createHash("sha256").update(bytes).digest("hex");
}

export function integrity(bytes: Uint8Array): string {
  return "sha512-" + createHash("sha512").update(bytes).digest("base64");
}

export function localFile(root: string, relative: string): Uint8Array {
  const path = resolve(root, relative);
  requireThat(path.startsWith(resolve(root, OUTPUT) + "/") || path.startsWith(resolve(root, OUTPUT) + "\\"), "artifact outside release output");
  requireThat(lstatSync(path).isFile() && !lstatSync(path).isSymbolicLink(), "artifact is not a regular file");
  return readFileSync(path);
}

export function identity(root: string, path: string): FileIdentity {
  const bytes = localFile(root, path);
  return { path, size: bytes.byteLength, sha256: hash(bytes) };
}

export function verifyFiles(root: string, manifest: Manifest): void {
  for (const file of [...Object.values(manifest.archives), ...Object.values(manifest.npm)]) {
    const actual = identity(root, file.path);
    requireThat(actual.size === file.size && actual.sha256 === file.sha256, `local artifact changed: ${file.path}`);
  }
}

export async function tarFiles(bytes: Uint8Array): Promise<Map<string, File>> {
  const raw = gunzipSync(bytes, { maxOutputLength: 512 * 1024 * 1024 });
  return new Bun.Archive(raw).files();
}

export async function tarMember(bytes: Uint8Array, name: string): Promise<Uint8Array> {
  const file = (await tarFiles(bytes)).get(name);
  requireThat(file !== undefined, `missing tar member: ${name}`);
  return new Uint8Array(await file.arrayBuffer());
}

export interface CommandResult { exitCode: number; stdout: string }
export type Runner = (args: string[], env?: Record<string, string | undefined>) => Promise<CommandResult>;

export const run: Runner = async (args, env = {}) => {
  const process = Bun.spawn(args, { stdout: "pipe", stderr: "inherit", env: { ...Bun.env, ...env } });
  const [exitCode, stdout] = await Promise.all([process.exited, new Response(process.stdout).text()]);
  requireThat(exitCode === 0, `command failed (${exitCode}): ${args[0]} ${args[1] ?? ""}`);
  return { exitCode, stdout: stdout.trim() };
};

export type ReadRemote = (url: string, missing?: boolean) => Promise<Uint8Array | null>;

// Only fixed provider URLs are accepted; credentials never accompany downloads/redirects.
export const readRemote = async (
  url: string,
  missing = false,
  authToken: string | null = Bun.env.GH_TOKEN ?? null,
): Promise<Uint8Array | null> => {
  const parsed = new URL(url);
  requireThat(parsed.protocol === "https:" && [
    "api.github.com", "github.com", "registry.npmjs.org",
  ].includes(parsed.hostname), "unexpected registry host");
  const headers: Record<string, string> = { "User-Agent": `alloykit-release-ci (https://github.com/${REPO})` };
  if (parsed.hostname === "api.github.com" && authToken) headers.Authorization = `Bearer ${authToken}`;
  const response = await fetch(url, { headers, signal: AbortSignal.timeout(120_000), redirect: "follow" });
  if (response.status === 404 && missing) return null;
  requireThat(response.ok, `registry read failed: ${parsed.hostname} HTTP ${response.status}`);
  const reader = response.body?.getReader();
  requireThat(reader, "registry response has no body");
  const chunks: Uint8Array[] = [];
  let size = 0;
  try {
    while (true) {
      const chunk = await reader.read();
      if (chunk.done) break;
      size += chunk.value.byteLength;
      requireThat(size <= 256 * 1024 * 1024, "registry response too large");
      chunks.push(chunk.value);
    }
  } finally { await reader.cancel(); }
  return new Uint8Array(Buffer.concat(chunks));
};

export async function jsonRemote(read: ReadRemote, url: string, missing = false): Promise<unknown | null> {
  const bytes = await read(url, missing);
  return bytes === null ? null : JSON.parse(new TextDecoder().decode(bytes));
}

export async function sourceGuard(tag: string, source: string, runner: Runner = run): Promise<void> {
  const git = async (...args: string[]) => (await runner(["git", ...args])).stdout;
  // A fork's origin cannot supply the release source lease.
  const origin = await git("remote", "get-url", "origin");
  requireThat(origin === `https://github.com/${REPO}` || origin === `https://github.com/${REPO}.git`
    || origin === `git@github.com:${REPO}.git`, "unexpected origin repository");
  // actions/checkout writes the pushed tag as a lightweight ref to the commit, so read the
  // published tag object and main again before checking them.
  await git("fetch", "--force", "--no-tags", "origin",
    `+refs/tags/${tag}:refs/tags/${tag}`, "+refs/heads/main:refs/remotes/origin/main");
  requireThat(await git("rev-parse", "HEAD") === source, "HEAD differs from release source");
  requireThat(await git("cat-file", "-t", `refs/tags/${tag}`) === "tag", "release tag must be annotated");
  requireThat(await git("rev-parse", `refs/tags/${tag}^{commit}`) === source, "tag source differs");
  requireThat(
    await git("merge-base", source, "refs/remotes/origin/main") === source,
    "release source is not on upstream main",
  );
  requireThat(await git("status", "--porcelain", "--untracked-files=all") === "", "release source is dirty");
}

export function requirePublisher(manifest: Manifest, env: Record<string, string | undefined>): void {
  requireThat(env.GITHUB_ACTIONS === "true" && env.GITHUB_REPOSITORY === REPO
    && env.GITHUB_EVENT_NAME === "push" && env.GITHUB_REF === `refs/tags/${manifest.tag}`
    && env.GITHUB_SHA === manifest.source && env.GITHUB_RUN_ID === manifest.runId,
  "publication is restricted to the pinned release tag-push run");
}
