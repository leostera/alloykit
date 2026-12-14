import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import type { WorkerFixture } from "./fixtures";
import type { Runtime, Variant } from "./statistics";

export const TARGET = {
  workerd: "cloudflare-workerd-v8", node: "nodejs-node-v8", bun: "oven-bun-jsc",
} as const;

export const sha256 = (bytes: Buffer | string) => createHash("sha256").update(bytes).digest("hex");

export function bundle(spec: WorkerFixture, appDir: string, dir: string) {
  const args = ["build", spec.entryRel, "--target=browser", "--minify", "--sourcemap=linked",
    "--outdir=" + dir, ...(spec.externalCloudflareWorkers ? ["--external", "cloudflare:workers"] : [])];
  execFileSync(process.execPath, args, { cwd: appDir, env: { ...process.env, NODE_ENV: "production" }, timeout: 120_000 });
  return {
    args: args.map(arg => arg.startsWith("--outdir=") ? "--outdir=<output>" : arg),
    bundleSha256: sha256(readFileSync(join(dir, "index.js"))),
    sourceMapSha256: sha256(readFileSync(join(dir, "index.js.map"))),
  };
}

export function preparePair(
  compiler: string | null, spec: WorkerFixture, dir: string, runtime: Runtime,
) {
  const output = runtime + ".js";
  const args = ["index.js", "--sourcemap", "index.js.map", "--target", TARGET[runtime],
    "--optimize", "balanced", "--out", output, "--json"];
  function runCompiler(binary: string) {
    const proc = spawnSync(binary, args, {
      cwd: dir, encoding: "utf8", timeout: 120_000, env: { ...process.env, NODE_ENV: "production" },
    });
    if (proc.status !== 0) throw proc.error ?? new Error(proc.stderr.slice(-1200));
    const info = JSON.parse(proc.stderr);
    return { args, stats: info.stats, timings: info.timings, diagnostics: info.diagnostics };
  }
  const shim = runtime !== "workerd" && spec.externalCloudflareWorkers === true;
  function materialize(variant: Variant, file: string) {
    const folder = join(dir, runtime, variant);
    mkdirSync(folder, { recursive: true });
    const code = readFileSync(join(dir, file), "utf8").replace(/\n\/\/# sourceMappingURL=.*$/m, "");
    // The original tRPC example imports a Worker-only base class. Apply the
    // exact same compatibility adaptation on both sides and save both hashes.
    const runnable = shim ? code.replace(
      /import\s*\{\s*WorkerEntrypoint(?:\s+as\s+([\w$]+))?\s*\}\s*from\s*["']cloudflare:workers["'];?/g,
      (_match, alias) => `class ${alias || "WorkerEntrypoint"} {};`,
    ) : code;
    if (shim && runnable === code) throw new Error("WorkerEntrypoint import was not recognized");
    writeFileSync(join(folder, "app.mjs"), runnable);
    for (const helper of ["driver.mjs", "local.mjs"]) {
      copyFileSync(join(import.meta.dir, helper), join(folder, helper));
    }
    return {
      sha256: sha256(code), runnableSha256: sha256(runnable), bytes: Buffer.byteLength(code),
      gzipBytes: gzipSync(code).length, mapBytes: readFileSync(join(dir, file + ".map")).length,
    };
  }
  const original = materialize("original", "index.js");
  const info = compiler ? runCompiler(compiler) : null;
  const compiled = materialize("compiled", info ? output : "index.js");
  if (!info && original.runnableSha256 !== compiled.runnableSha256) throw new Error("Unequal control");
  return { ...info, workerEntrypointShim: shim, original, compiled };
}
