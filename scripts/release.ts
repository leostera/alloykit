#!/usr/bin/env bun
/**
 * Topological npm release script for @alloykit/* packages.
 *
 * Usage:
 *   bun scripts/release.ts --dry-run
 *   bun scripts/release.ts [--otp=123456] [--tag=latest]
 */

import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const PUBLISH_ORDER = [
  "packages/alloykit-core",
  "packages/alloykit-ts",
  "packages/alloykit-effect",
  "packages/alloykit-schema",
  "packages/alloykit-drizzle",
  "packages/alloykit-xstate",
  "packages/alloykit-trpc",
  "packages/alloykit-hono",
  "packages/alloykit-vite",
  "packages/alloykit-esbuild",
  "packages/alloykit-bun",
] as const;

const args = process.argv.slice(2);
const dryRun = args.includes("--dry-run");
const skipChecks = args.includes("--skip-checks");
const otpArg = args.find((a) => a.startsWith("--otp="));
const tagArg = args.find((a) => a.startsWith("--tag="));

function run(cmd: string, cmdArgs: string[], cwd: string): void {
  console.log(`$ (${cwd.split("/").slice(-2).join("/")}) ${cmd} ${cmdArgs.join(" ")}`);
  const res = spawnSync(cmd, cmdArgs, { cwd, stdio: "inherit" });
  if (res.status !== 0) {
    process.exit(res.status ?? 1);
  }
}

const repoRoot = resolve(import.meta.dir, "..");

if (!skipChecks) {
  run("bun", ["run", "build"], repoRoot);
  run("bun", ["run", "check"], repoRoot);
  run("bun", ["test", "--timeout", "15000", "test/"], repoRoot);
}

for (const relDir of PUBLISH_ORDER) {
  const pkgDir = resolve(repoRoot, relDir);
  const pkg = JSON.parse(readFileSync(resolve(pkgDir, "package.json"), "utf8")) as {
    name: string;
    version: string;
  };
  console.log(`\n=== Publishing ${pkg.name}@${pkg.version}${dryRun ? " (dry-run)" : ""} ===`);
  const pubArgs = ["publish", "--access", "public"];
  if (dryRun) pubArgs.push("--dry-run");
  if (otpArg) pubArgs.push(otpArg);
  if (tagArg) pubArgs.push(tagArg);
  run("bun", pubArgs, pkgDir);
}

console.log(`\nDone! All ${PUBLISH_ORDER.length} packages ${dryRun ? "dry-run verified" : "published"}.`);
