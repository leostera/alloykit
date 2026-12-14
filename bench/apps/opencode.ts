import { Database } from "bun:sqlite";
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { sha256 } from "./bundle.ts";
import { sourceCache } from "./fixtures.ts";

export const OPENCODE = {
  repo: "anomalyco/opencode",
  version: "1.19.6",
  commit: "f4e363c8295fa90a03dddc451882fffe8fbce357",
  lockSha256: "3dcba6333708d2829ac29e550aebf117ce90dbec187c63e55c2190330ea80487",
} as const;

const models = "test/tool/fixtures/models-api.json";
const install = ["install", "--filter", "opencode", "--frozen-lockfile", "--ignore-scripts"];

// Run inside packages/opencode to resolve its own pinned Solid transform.
// Follow script/build.ts with JS output instead of embedding Bun in a binary.
// The offline catalog is an upstream snapshot, never a live model service.
const builder = `
import { createSolidTransformPlugin } from "@opentui/solid/bun-plugin"
import { createRequire } from "node:module"
import { dirname, join } from "node:path"

const parser = "opentui-tree-sitter-worker.js"
const parserPath = Bun.fileURLToPath(import.meta.resolve("@opentui/core/parser.worker"))
const { optionalDependencies } = await Bun.file(join(dirname(parserPath), "package.json")).json()
const resolveNative = createRequire(parserPath)
const external = ["node-gyp"]
for (const pkg of Object.keys(optionalDependencies)) {
  try { resolveNative.resolve(pkg) } catch { external.push(pkg) }
}
const linux = process.platform === "linux"
const musl = linux && external.includes("@opentui/core-linux-" + process.arch)
const result = await Bun.build({
  entrypoints: ["./src/index.ts", "./src/cli/tui/worker.ts", parser],
  files: { [parser]: await Bun.file(parserPath).text() },
  target: "bun", conditions: ["bun", "node"], tsconfig: "./tsconfig.json",
  plugins: [createSolidTransformPlugin()], external, format: "esm",
  minify: true, splitting: true, sourcemap: "linked", outdir: process.env.OUT,
  define: {
    FFF_LIBC: JSON.stringify(musl ? "musl" : "gnu"),
    OPENCODE_VERSION: JSON.stringify("${OPENCODE.version}"),
    OPENCODE_MODELS_DEV: await Bun.file("${models}").text(),
    OTUI_TREE_SITTER_WORKER_PATH: JSON.stringify("./" + parser),
    OPENCODE_WORKER_PATH: JSON.stringify("./src/cli/tui/worker.js"),
    OPENCODE_CHANNEL: JSON.stringify("latest"),
    OPENCODE_LIBC: JSON.stringify(linux ? musl ? "musl" : "glibc" : ""),
    ...(linux ? { "process.env.OPENTUI_LIBC": JSON.stringify(musl ? "musl" : "glibc") } : {}),
  },
})
if (!result.success) throw new AggregateError(result.logs, "OpenCode build failed")
console.log(JSON.stringify({ external, outputs: result.outputs.length }))
`;

export function buildOpenCode(root: string) {
  const source = join(root, "source");
  const dir = join(root, "dist");
  const entry = "src/index.js";
  const cwd = join(source, "packages/opencode");
  const home = join(root, "build-home");
  const tmp = join(root, "build-tmp");
  mkdirSync(source);
  mkdirSync(home);
  mkdirSync(tmp);
  const git = (...args: string[]) =>
    execFileSync("git", ["--no-replace-objects", ...args], { cwd: source, encoding: "utf8" }).trim();
  git("init", "--quiet");
  git("fetch", "--quiet", "--depth=1", "--no-tags", sourceCache(OPENCODE), OPENCODE.commit);
  git("checkout", "--quiet", "--detach", OPENCODE.commit);
  if (git("rev-parse", "HEAD") !== OPENCODE.commit) throw new Error("OpenCode checkout mismatch");
  const lockHash = () => sha256(readFileSync(join(source, "bun.lock")));
  if (lockHash() !== OPENCODE.lockSha256) throw new Error("OpenCode lock mismatch");
  const env = { HOME: home, TMPDIR: tmp, PATH: process.env.PATH ?? "" };
  execFileSync(process.execPath, install, { cwd: source, timeout: 240_000, env });
  if (lockHash() !== OPENCODE.lockSha256) throw new Error("OpenCode lock changed during installation");
  const build = execFileSync(process.execPath, ["--no-install", "-"], {
    input: builder, cwd, encoding: "utf8", timeout: 120_000,
    env: { ...env, NODE_ENV: "production", OUT: dir },
  });
  if (!existsSync(join(dir, entry))) throw new Error("Missing OpenCode CLI entry");
  const provenance = {
    ...OPENCODE, bun: Bun.version, install, target: "bun", minify: true, splitting: true,
    sourcemap: "linked", nativeExecutable: false, embeddedWebUI: false,
    builderSha256: sha256(builder), models, modelsSha256: sha256(readFileSync(join(cwd, models))),
    build: JSON.parse(build),
  };
  return { dir, entry, provenance };
}

export const openCodeArgs = ["session", "list", "--format", "json", "-n", "25"];

export function openCodeEnv(work: string): Record<string, string> {
  return {
    OPENCODE_DB: join(work, "home/opencode.db"),
    OPENCODE_TEST_HOME: join(work, "home"),
    OPENCODE_PURE: "1",
    OPENCODE_DISABLE_AUTOUPDATE: "1",
    OPENCODE_DISABLE_MODELS_FETCH: "1",
    OPENCODE_DISABLE_DEFAULT_PLUGINS: "1",
    OPENCODE_DISABLE_PROJECT_CONFIG: "1",
    OPENCODE_DISABLE_LSP_DOWNLOAD: "1",
    OPENCODE_DISABLE_EXTERNAL_SKILLS: "1",
    OPENCODE_DISABLE_FFF: "1",
    OPENCODE_EXPERIMENTAL_DISABLE_FILEWATCHER: "1",
  };
}

// Use OpenCode's own schema migrations, then insert predictable records without
// invoking an AI provider. Run from a fresh directory outside any Git worktree.
export function seedOpenCode(binary: string, entry: string, work: string, env: Record<string, string>): string {
  const dbPath = join(work, "home/opencode.db");
  if (env.OPENCODE_DB !== dbPath || existsSync(dbPath)) throw new Error("Expected a fresh OpenCode DB");
  const init = spawnSync(binary, ["--no-install", entry, "db", "SELECT 1 AS ok", "--format", "json"], {
    cwd: work, env, timeout: 30_000, encoding: "utf8",
  });
  if (init.error) throw init.error;
  if (init.status !== 0 || JSON.stringify(JSON.parse(init.stdout)) !== '[{"ok":1}]') {
    throw new Error(`OpenCode database initialization failed: ${init.stderr.slice(-1200)}`);
  }

  const db = new Database(dbPath, { create: false });
  const idFor = (i: number) => "ses_" + String(i).padStart(26, "0");
  const rows = Array.from({ length: 500 }, (_, i) => {
    const updated = 1_700_000_000_000 + 999 * i;
    return {
      id: idFor(i), title: `Session "café" ⟁ ${i}`, updated, created: updated - 88,
      projectId: i % 5 === 4 ? "other" : "global", directory: "/local/fixture",
      parent: i % 5 === 3 ? idFor(i - 1) : null,
    };
  });
  try {
    db.transaction(() => {
      for (const id of ["global", "other"]) {
        db.run("INSERT INTO project(id,worktree,time_created,time_updated,sandboxes) VALUES(?,?,1,1,'[]')",
          [id, id === "global" ? "/" : "/other"]);
      }
      const insert = db.prepare(`INSERT INTO session
        (id,project_id,parent_id,slug,directory,title,version,time_created,time_updated)
        VALUES(?,?,?,?,?,?,?,?,?)`);
      for (const row of rows) {
        insert.run(row.id, row.projectId, row.parent, row.id, row.directory, row.title,
          OPENCODE.version, row.created, row.updated);
      }
    })();
  } finally {
    db.close();
  }

  // Expected output comes from the input records, independently of either CLI.
  const expected = rows.filter(row => row.projectId === "global" && row.parent === null)
    .sort((a, b) => b.updated - a.updated).slice(0, 25)
    .map(({ parent, ...session }) => session);
  return JSON.stringify(expected, null, 2) + "\n";
}
