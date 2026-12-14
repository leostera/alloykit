import { execFileSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import { sha256, TARGET } from "./bundle";
import { CLI_PACKAGES, type Cli, type NodeCli } from "./cli-inputs";
import { buildOpenCode } from "./opencode";

function installCli(id: NodeCli, root: string) {
  const spec = CLI_PACKAGES[id];
  const lock = readFileSync(join(import.meta.dir, "locks", id + ".bun.lock"));
  const manifest = { private: true, type: "module", dependencies: { [spec.name]: spec.version } };
  writeFileSync(join(root, "package.json"), JSON.stringify(manifest));
  writeFileSync(join(root, "bun.lock"), lock);
  const args = ["install", "--frozen-lockfile", "--ignore-scripts"];
  execFileSync(process.execPath, args, { cwd: root, stdio: "pipe", timeout: 180_000 });
  if (!readFileSync(join(root, "bun.lock")).equals(lock)) throw new Error("Dependency lock drift");
  const dir = join(root, "node_modules", spec.name);
  const pkg = JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
  if (pkg.name !== spec.name || pkg.version !== spec.version) throw new Error("Unexpected CLI package");
  return {
    dir, entry: spec.entry, bundles: spec.bundles,
    provenance: { ...spec, lockSha256: sha256(lock), install: args, source: "published npm package" },
  };
}

function listJS(dir: string, paths: readonly string[]) {
  const files = paths.flatMap(path => statSync(join(dir, path)).isDirectory()
    ? readdirSync(join(dir, path), { recursive: true, encoding: "utf8" }).map(p => join(path, p))
    : [path]).filter(path => /\.[cm]?js$/.test(path)).sort();
  if (!files.length || files.length !== new Set(files).size) throw new Error("Empty or duplicate bundle set");
  return files;
}

function measure(dir: string, files: readonly string[]) {
  const chunks = files.map(path => {
    const bytes = readFileSync(join(dir, path));
    return { path, sha256: sha256(bytes), bytes: bytes.length, gzipBytes: gzipSync(bytes, { level: 9 }).length };
  });
  return {
    chunks, digest: sha256(JSON.stringify(chunks)),
    bytes: chunks.reduce((n, x) => n + x.bytes, 0),
    gzipBytes: chunks.reduce((n, x) => n + x.gzipBytes, 0),
  };
}

// Stage the selected production chunks separately. Keep other files (CLI
// launchers, templates, native modules and data) identical in both copies.
export function createCandidate(root: string, source: string, files: string[], compiler: string | null, target: string) {
  const compiled = join(root, "compiled");
  cpSync(source, compiled, { recursive: true });
  if (!compiler) return { compiled, compile: null };
  const chunks = join(root, "chunks");
  mkdirSync(chunks);
  for (const file of files) {
    cpSync(join(source, file), join(chunks, file));
    if (existsSync(join(source, file + ".map"))) cpSync(join(source, file + ".map"), join(chunks, file + ".map"));
  }
  const args = ["chunks", "--out", "output", "--target", target, "--optimize", "balanced", "--json"];
  const result = Bun.spawnSync([compiler, ...args], {
    cwd: root, timeout: 180_000, stdout: "pipe", stderr: "pipe", maxBuffer: 20 * 1024 * 1024,
  });
  if (!result.success) throw new Error(result.stderr.toString().slice(-1600) || "Compilation failed");
  const report = JSON.parse(result.stderr.toString());
  if (report.chunks_compiled !== files.length || report.chunks?.length !== files.length) {
    throw new Error(`Expected ${files.length} chunks, compiled ${report.chunks_compiled}`);
  }
  for (const file of files) {
    cpSync(join(root, "output", file), join(compiled, file));
    const map = join(root, "output", file + ".map");
    if (existsSync(map)) cpSync(map, join(compiled, file + ".map"));
  }
  return { compiled, compile: { args, totalMs: report.total_ms, chunks: report.chunks_compiled } };
}

export function prepareCli(id: Cli, root: string) {
  const app = id === "opencode" ? { ...buildOpenCode(root), bundles: ["."] } : installCli(id, root);
  const target = id === "opencode" ? TARGET.bun : TARGET.node;
  const binary = id === "opencode" ? process.execPath : Bun.which("node");
  if (!binary) throw new Error("Node is required");
  const files = listJS(app.dir, app.bundles);
  const original = join(root, "original");
  cpSync(app.dir, original, { recursive: true });
  const baseline = measure(original, files);
  const runtime = execFileSync(binary, ["--version"], { encoding: "utf8" }).trim();
  return {
    original: join(original, app.entry), binary, baseline,
    provenance: { ...app.provenance, runtime, target, entry: app.entry },
    candidate(compiler: string | null) {
      const { compiled, compile } = createCandidate(root, original, files, compiler, target);
      const artifact = measure(compiled, files);
      if (!compiler && artifact.digest !== baseline.digest) throw new Error("Unequal CLI control");
      return { entry: join(compiled, app.entry), compile, artifact };
    },
  };
}
