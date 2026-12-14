import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

// Pin the runtime dependencies of each Worker entry independently of upstream
// workspaces, development tools, and the compiler's own package versions.
const DEPENDENCIES = {
  trpc: { "@trpc/server": "11.36.14", zod: "4.6.7" },
  hono: { hono: "4.13.18" },
  vite: { hono: "4.11.1" },
} as const;

export type WorkerFixture = {
  readonly id: "trpcCloudflare" | "honoJsxSsr" | "cloudflareViteReact" | "honoBasic" | "honoBlogApi";
  readonly name: string;
  readonly repo: string;
  readonly commit: string;
  readonly subdir: string;
  readonly entryRel: string;
  readonly endpointPath: string;
  readonly lock: keyof typeof DEPENDENCIES;
  readonly externalCloudflareWorkers?: boolean;
};

const HONO = {
  repo: "honojs/examples",
  commit: "3b0b62875a0e1265763fea1c6388866d5697ef81",
  lock: "hono",
} as const;

export const WORKERS: readonly WorkerFixture[] = [
  {
    id: "trpcCloudflare",
    name: "tRPC Cloudflare Worker",
    repo: "trpc/trpc",
    commit: "5f78df5dc8a689833d593c1fad25422e1b9914b0",
    subdir: "examples/cloudflare-workers",
    entryRel: "src/index.ts",
    endpointPath: "/trpc/post.listPosts",
    lock: "trpc",
    externalCloudflareWorkers: true,
  },
  {
    ...HONO,
    id: "honoJsxSsr",
    name: "Hono JSX SSR Blog",
    subdir: "jsx-ssr",
    entryRel: "src/index.tsx",
    endpointPath: "/post/1",
  },
  {
    id: "cloudflareViteReact",
    name: "Cloudflare Vite + React Worker",
    repo: "cloudflare/templates",
    commit: "9674298a122ac464f8d4d8d2b38c3491d6b35d18",
    subdir: "vite-react-template",
    entryRel: "src/worker/index.ts",
    endpointPath: "/api/",
    lock: "vite",
  },
  {
    ...HONO,
    id: "honoBasic",
    name: "Hono Kitchen-Sink Worker",
    subdir: "basic",
    entryRel: "src/index.ts",
    endpointPath: "/book/42",
  },
  {
    ...HONO,
    id: "honoBlogApi",
    name: "Hono Blog REST API",
    subdir: "blog",
    entryRel: "src/index.ts",
    endpointPath: "/api",
  },
];

const CACHE = resolve(import.meta.dir, "../../.cache/bench-apps");

function checkCommit(commit: string) {
  if (!/^[a-f0-9]{40}$/.test(commit)) throw new Error("Expected a full fixture commit SHA");
}

export function sourceCache(spec: Pick<WorkerFixture, "repo" | "commit">): string {
  checkCommit(spec.commit);
  const gitDir = join(CACHE, `${spec.repo}.git`);
  if (!existsSync(gitDir)) {
    mkdirSync(gitDir, { recursive: true });
    execFileSync("git", ["init", "--bare", "--quiet", gitDir]);
  }
  const git = ["--no-replace-objects", "--git-dir", gitDir];
  const cached = spawnSync("git", [...git, "cat-file", "-e", spec.commit]);
  if (cached.status !== 0) {
    execFileSync("git", [
      ...git, "fetch", "--depth=1", "--no-tags", `https://github.com/${spec.repo}.git`,
      `${spec.commit}:refs/fixtures/${spec.commit}`,
    ]);
  }
  return gitDir;
}

// Export from a specific Git tree. HEAD, the working directory, and any
// installed packages in a previous benchmark run cannot affect this input.
export function exportFixtureSource(spec: WorkerFixture, gitDir: string, appDir: string): string {
  checkCommit(spec.commit);
  const git = ["--no-replace-objects", "--git-dir", gitDir];
  const commit = execFileSync("git", [...git, "rev-parse", "--verify", "--quiet", `${spec.commit}^{commit}`], {
    encoding: "utf8",
  }).trim();
  if (commit !== spec.commit) throw new Error(`Unexpected commit for ${spec.id}: ${commit}`);

  const tree = `${commit}:${spec.subdir}`;
  const archive = execFileSync("git", [
    ...git, "archive", "--format=tar", tree, "--", "src", "tsconfig*.json",
  ]);
  mkdirSync(appDir);
  execFileSync("tar", ["-xf", "-", "-C", appDir], { input: archive });
  if (!statSync(join(appDir, spec.entryRel)).isFile()) throw new Error(`Missing entry for ${spec.id}`);
  return commit;
}

export function prepareFixture(spec: WorkerFixture, dir: string) {
  mkdirSync(dir, { recursive: true });
  const appDir = resolve(dir, "app");
  const commit = exportFixtureSource(spec, sourceCache(spec), appDir);
  const dependencies = DEPENDENCIES[spec.lock];
  const lock = readFileSync(join(import.meta.dir, "locks", `${spec.lock}.bun.lock`));
  writeFileSync(join(appDir, "package.json"), JSON.stringify({ private: true, dependencies }));
  writeFileSync(join(appDir, "bun.lock"), lock);
  execFileSync(process.execPath, ["install", "--frozen-lockfile", "--ignore-scripts"], { cwd: appDir });
  if (!readFileSync(join(appDir, "bun.lock")).equals(lock)) {
    throw new Error(`Bun changed the frozen lock for ${spec.id}`);
  }
  const lockSha256 = createHash("sha256").update(lock).digest("hex");
  return { appDir, commit, lockSha256, dependencies };
}
