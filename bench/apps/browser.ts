import { sha256 } from "./bundle.ts";
import {
  cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync,
  renameSync, rmSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { sourceCache } from "./fixtures.ts";

export interface BrowserFixture {
  readonly repo: string;
  readonly commit: string;
  readonly lock: "pnpm-lock.yaml" | "package-lock.json";
  readonly lockSha256: string;
}

// Fresh upstream pins for this study. Older frontend-browser.json rows have no
// verified source revisions and must not inherit these values.
export const BROWSER_FIXTURES: Record<string, BrowserFixture> = {
  "shadcn-admin": {
    repo: "satnaing/shadcn-admin",
    commit: "de00d9aecf83d50a2aba9770fdf25c4811b39281",
    lock: "pnpm-lock.yaml",
    lockSha256: "c51e746d3752602227641336392f202bb837fd82eb4c948448e1b1e985ebd79b",
  },
  "excalidraw": {
    repo: "excalidraw/excalidraw",
    commit: "a97628b79786b2c42dd044c5bcb587a1edc72960",
    lock: "pnpm-lock.yaml",
    lockSha256: "b434726a7c6a0ab844c5d81a4e9e76d545259c9ad95378eb69c2a57759ebeb2a",
  },
  "drawdb": {
    repo: "drawdb-io/drawdb",
    commit: "19e1dc4fb8baf5972f5023f0f3b7f57a1b73d0f9",
    lock: "package-lock.json",
    lockSha256: "874f0a5b4171919640389fff3f68e1dd86431bc56ab0438f819cbb159cb3b285",
  },
  "it-tools": {
    repo: "CorentinTh/it-tools",
    commit: "d505845f918e946ec300af7b36efc107e2f66e9e",
    lock: "pnpm-lock.yaml",
    lockSha256: "89f7442384f5365ddc8f274d3968725366379375917f2a39e46ec688aad2e23e",
  },
  "mermaid-live-editor": {
    repo: "mermaid-js/mermaid-live-editor",
    commit: "d65e919b59f2e96d54a4511d03059152122cdc83",
    lock: "pnpm-lock.yaml",
    lockSha256: "1fd93476a63cf4f48aef020591d2b940b845669761299cdebe49bd7980cc3419",
  },
};

export function runCmd(cmd: readonly string[], cwd: string, env?: Record<string, string>) {
  const start = performance.now();
  const p = Bun.spawnSync([...cmd], { cwd, env: { ...process.env, ...env }, stdout: "pipe", stderr: "pipe" });
  const ms = performance.now() - start;
  const stdout = p.stdout.toString();
  const stderr = p.stderr.toString();
  if (p.exitCode !== 0) {
    throw new Error(`${cmd.join(" ")} failed (${p.exitCode ?? p.signalCode})\n${stdout.slice(-1200)}\n${stderr.slice(-4000)}`);
  }
  return { stdout, stderr, ms };
}

export function checkBrowserPin(pin: BrowserFixture) {
  if (!/^[0-9a-f]{40}$/.test(pin.commit) || !/^[0-9a-f]{64}$/.test(pin.lockSha256)) {
    throw new Error(`Unpinned browser fixture ${pin.repo}. Supply a full commit and lock hash.`);
  }
}

// Never build inside the cache. In particular, an old node_modules or untracked
// .env file must not leak into a new measurement.
export function checkoutBrowserSource(pin: BrowserFixture, gitDir: string, dest: string) {
  checkBrowserPin(pin);
  mkdirSync(dest);
  const git = (...args: string[]) => runCmd(["git", "--no-replace-objects", ...args], dest).stdout.trim();
  git("init", "--quiet");
  git("fetch", "--quiet", "--no-tags", "--depth=1", gitDir, pin.commit);
  git("checkout", "--quiet", "--detach", pin.commit);
  const commit = git("rev-parse", "--verify", "HEAD");
  if (commit !== pin.commit) throw new Error(`Wrong checkout for ${pin.repo}: ${commit}`);
  const lockSha256 = sha256(readFileSync(join(dest, pin.lock)));
  if (lockSha256 !== pin.lockSha256) throw new Error(`Lock hash mismatch for ${pin.repo}`);
  return { repo: pin.repo, commit, lock: pin.lock, lockSha256 };
}

export function hashDirectory(dir: string): string {
  const entries: [string, string][] = [];
  function walk(rel: string) {
    for (const entry of readdirSync(join(dir, rel), { withFileTypes: true })) {
      const path = join(rel, entry.name);
      if (entry.isDirectory()) walk(path);
      else if (entry.isFile()) entries.push([path, sha256(readFileSync(join(dir, path)))]);
      else throw new Error(`Unsupported build artifact ${path}`);
    }
  }
  walk("");
  if (!entries.length) throw new Error("No build artifacts");
  return sha256(JSON.stringify(entries.sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0)));
}

export interface BrowserBuildSpec {
  readonly name: string;
  readonly buildSubdir: string;
  readonly outDirName: string;
  readonly buildCmd: readonly string[];
  readonly buildEnv?: Record<string, string>;
  readonly preBuildHook?: (dir: string) => void;
}

export function prepareBrowserBuild(app: BrowserBuildSpec, cacheDir: string, skipBuild: boolean) {
  const pin = BROWSER_FIXTURES[app.name]!;
  checkBrowserPin(pin);
  const installCmd = pin.lock === "pnpm-lock.yaml"
    ? ["pnpm", "install", "--frozen-lockfile"]
    : ["npm", "ci", "--no-audit", "--no-fund"];
  const temp = mkdtempSync(join(tmpdir(), "alloykit-browser-build-"));
  try {
    const src = join(temp, "source");
    const fixture = checkoutBrowserSource(pin, sourceCache(pin), src);
    const node = runCmd(["node", "--version"], src).stdout.trim();
    const manager = runCmd([installCmd[0]!, "--version"], src).stdout.trim();
    const build = {
      fixture, node, manager, installCmd, buildCmd: app.buildCmd, env: { ...app.buildEnv, NODE_ENV: "production" },
      buildSubdir: app.buildSubdir, outDirName: app.outDirName,
    };
    const cache = join(cacheDir, app.name, sha256(JSON.stringify(build)));
    const baselineDir = join(cache, "dist");
    const manifest = join(cache, "sha256");
    let viteBuildMs: number | null = null;
    if (skipBuild) {
      if (!existsSync(manifest) || hashDirectory(baselineDir) !== readFileSync(manifest, "utf8").trim()) {
        throw new Error(`Missing or changed cached baseline for ${app.name}. Rebuild without --skip-build.`);
      }
    } else {
      runCmd(installCmd, src, { NODE_ENV: "development", HUSKY: "0" });
      app.preBuildHook?.(src);
      const buildDir = join(src, app.buildSubdir);
      viteBuildMs = runCmd(app.buildCmd, buildDir, build.env).ms;
      if (sha256(readFileSync(join(src, pin.lock))) !== fixture.lockSha256) {
        throw new Error(`Lock changed during ${app.name} build`);
      }
      mkdirSync(cache, { recursive: true });
      rmSync(baselineDir, { recursive: true, force: true });
      cpSync(join(buildDir, app.outDirName), baselineDir, { recursive: true });
      writeFileSync(manifest, hashDirectory(baselineDir));
    }
    return { baselineDir, build, viteBuildMs, baselineSha256: readFileSync(manifest, "utf8").trim() };
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

export function browserRunWriter(root: string) {
  mkdirSync(root, { recursive: true });
  const runId = new Date().toISOString().replaceAll(":", "-") + "-browser-" + crypto.randomUUID().slice(0, 8);
  const dir = join(root, runId);
  mkdirSync(dir);
  const path = join(dir, "browser.json");
  return {
    runId, path,
    save(value: unknown) {
      writeFileSync(path + ".tmp", JSON.stringify(value, null, 2) + "\n");
      renameSync(path + ".tmp", path);
    },
  };
}
