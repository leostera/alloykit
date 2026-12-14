#!/usr/bin/env bun
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  ARCHIVES,
  NPM,
  OUTPUT,
  TARGETS,
  archiveName,
  checkVersions,
  npmSlug,
  object,
  parseManifest,
  parseSha,
  parseTag,
  parseVersion,
  positiveId,
  requireThat,
  sameNames,
  type Manifest,
} from "./release/model";
import { hash, identity, localFile, requirePublisher, run, sourceGuard, tarFiles, tarMember, verifyFiles } from "./release/io";
import { publishGithub, publishNpm, reconcile } from "./release/publish";
import { bootstrapGc } from "./release/bootstrap";
import { checkReleaseEnvironment, checkSourceCi } from "./release/environment";
import { assertCredentialIsolation, isolateCredentials } from "./release/credentials";

function options(args: string[]): Map<string, string> {
  const values = new Map<string, string>();
  for (let i = 0; i < args.length; i += 2) {
    const key = args[i], value = args[i + 1];
    requireThat(key !== undefined && key.startsWith("--") && value !== undefined && !value.startsWith("--") && !values.has(key), "invalid/duplicate CLI option");
    requireThat(["--version", "--tag", "--source", "--manifest", "--out", "--channel", "--binary"].includes(key), `unknown option ${key}`);
    values.set(key, value);
  }
  return values;
}

function argument(values: Map<string, string>, key: string): string {
  const value = values.get(key);
  requireThat(value !== undefined, `missing ${key}`);
  return value;
}

export async function preflight(tag: string, source: string): Promise<void> {
  const { version } = parseTag(tag);
  parseSha(source);
  checkVersions(process.cwd(), version);
  await run(["git", "fetch", "--no-tags", "origin", "refs/heads/main:refs/remotes/origin/main"]);
  await sourceGuard(tag, source);
  await checkReleaseEnvironment(tag);
  await checkSourceCi(source);
}

async function zipMember(path: string): Promise<Uint8Array> {
  const proc = Bun.spawn(["unzip", "-p", path, "alloyc.exe"], { stdout: "pipe", stderr: "inherit" });
  const [code, bytes] = await Promise.all([proc.exited, new Response(proc.stdout).arrayBuffer()]);
  requireThat(code === 0 && bytes.byteLength > 0 && bytes.byteLength <= 64 * 1024 * 1024, "invalid Windows archive");
  return new Uint8Array(bytes);
}

async function inspectPayloads(root: string, manifest: Manifest): Promise<void> {
  const sums = Object.entries(manifest.archives).filter(([name]) => name !== "SHA256SUMS.txt")
    .map(([name, file]) => `${file.sha256}  ${name}`).sort().join("\n") + "\n";
  requireThat(readFileSync(join(root, manifest.archives["SHA256SUMS.txt"]!.path), "utf8") === sums, "checksum inventory differs");
  for (const name of NPM) {
    const bytes = localFile(root, manifest.npm[name]!.path);
    const rawPkg = new TextDecoder().decode(await tarMember(bytes, "package/package.json"));
    requireThat(!rawPkg.includes("workspace:"), `packed npm manifest still contains workspace: protocol: ${name}`);
    const pkg = object(JSON.parse(rawPkg), "packed npm manifest");
    requireThat(pkg.name === name && pkg.version === manifest.version, `packed npm version differs: ${name}`);
  }
  const vendor = await tarFiles(localFile(root, manifest.npm["@alloykit/alloyc"]!.path));
  const expectedPaths = Object.values(TARGETS).flatMap(p => [
    `package/vendor/${p}/${p.startsWith("win32-") ? "alloyc.exe" : "alloyc"}`,
    `package/vendor/${p}/alloyc.node`,
  ]);
  requireThat(sameNames([...vendor.keys()].filter(p => p.startsWith("package/vendor/")), expectedPaths), "unexpected vendor file inventory");
  for (const [target, platform] of Object.entries(TARGETS)) {
    const path = manifest.archives[archiveName(target)]!.path;
    const native = target.includes("windows") ? await zipMember(join(root, path))
      : await tarMember(localFile(root, path), "alloyc");
    requireThat(native.byteLength > 0 && native.byteLength <= 64 * 1024 * 1024, "native binary exceeds verifier size contract");
    const file = vendor.get(`package/vendor/${platform}/${platform.startsWith("win32-") ? "alloyc.exe" : "alloyc"}`)!;
    requireThat(hash(new Uint8Array(await file.arrayBuffer())) === hash(native), `vendor/archive differs: ${target}`);
    const napi = vendor.get(`package/vendor/${platform}/alloyc.node`)!;
    const napiBytes = new Uint8Array(await napi.arrayBuffer());
    requireThat(napiBytes.byteLength > 0 && napiBytes.byteLength <= 64 * 1024 * 1024, `vendor N-API addon exceeds size contract: ${target}`);
  }
}

export async function createManifest(root: string, tag: string, source: string, runId: string, attempt: string): Promise<Manifest> {
  const { version } = parseTag(tag);
  parseSha(source);
  const files = Object.fromEntries(ARCHIVES.filter(n => n !== "SHA256SUMS.txt")
    .map(name => [name, identity(root, `${OUTPUT}/archives/${name}`)]));
  const sums = Object.entries(files).map(([name, file]) => `${file.sha256}  ${name}`).sort().join("\n") + "\n";
  writeFileSync(join(root, OUTPUT, "archives/SHA256SUMS.txt"), sums, { flag: "wx" });
  const manifest = parseManifest({
    schema: 1, tag, version, source, runId: positiveId(runId), stagingAttempt: positiveId(attempt),
    archives: Object.fromEntries(ARCHIVES.map(n => [n, identity(root, `${OUTPUT}/archives/${n}`)])),
    npm: Object.fromEntries(NPM.map(n => [n, identity(root, `${OUTPUT}/npm-tarballs/${npmSlug(n)}.tgz`)])),
  });
  await inspectPayloads(root, manifest);
  return manifest;
}

async function main(): Promise<void> {
  const [command, ...args] = Bun.argv.slice(2);
  const opts = options(args), root = process.cwd();
  if (command === "isolate-credentials") {
    isolateCredentials();
  } else if (command === "bootstrap-gc") {
    await bootstrapGc();
  } else if (command === "check-versions") {
    checkVersions(root, parseVersion(argument(opts, "--version")));
  } else if (command === "preflight") {
    await preflight(argument(opts, "--tag"), argument(opts, "--source"));
  } else if (command === "binary-version") {
    const expected = parseVersion(argument(opts, "--version"));
    const actual = await run([argument(opts, "--binary"), "--version"]);
    requireThat(actual.stdout === `alloyc ${expected}`, "compiled binary version differs from tag/source");
  } else if (command === "manifest") {
    const tag = argument(opts, "--tag"), source = argument(opts, "--source");
    await preflight(tag, source);
    const manifest = await createManifest(root, tag, source, Bun.env.GITHUB_RUN_ID ?? "", Bun.env.GITHUB_RUN_ATTEMPT ?? "");
    writeFileSync(argument(opts, "--out"), JSON.stringify(manifest, null, 2) + "\n", { flag: "wx" });
  } else if (command === "reconcile" || command === "apply") {
    const manifest = parseManifest(JSON.parse(readFileSync(argument(opts, "--manifest"), "utf8")));
    requirePublisher(manifest, Bun.env);
    assertCredentialIsolation(Bun.env);
    await preflight(manifest.tag, manifest.source);
    verifyFiles(root, manifest);
    await inspectPayloads(root, manifest);
    console.log(JSON.stringify(await reconcile(manifest, root), null, 2));
    if (command === "apply") {
      const channel = argument(opts, "--channel");
      if (channel === "npm") await publishNpm(manifest, root);
      else if (channel === "github") await publishGithub(manifest);
      else throw new Error("unknown publication channel; expected npm|github");
    }
  } else {
    throw new Error("expected isolate-credentials|bootstrap-gc|check-versions|preflight|binary-version|manifest|reconcile|apply");
  }
}

if (import.meta.main) {
  main().catch(error => {
    console.error(error instanceof Error ? error.message : "release CI failed");
    process.exitCode = 1;
  });
}
