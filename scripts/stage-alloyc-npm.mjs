#!/usr/bin/env node
// Stages the single multi-arch `@alloykit/alloyc` npm package from built Rust `alloyc`
// binaries (and optional NAPI `.node` addons), following the `spock-cli` vendor layout.
//
// Usage:
//   node scripts/stage-alloyc-npm.mjs --target aarch64-apple-darwin --binary target/release/alloyc [--napi target/release/liballoyc_napi.dylib] --out target/release-ci/npm
//   node scripts/stage-alloyc-npm.mjs --main --out target/release-ci/npm [--allow-partial]

import { chmodSync, copyFileSync, cpSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

export const TARGETS = {
  "aarch64-apple-darwin": {
    vendorDir: "darwin-arm64",
    os: "darwin",
    bin: "alloyc",
    napi: "alloyc.node",
  },
  "x86_64-apple-darwin": {
    vendorDir: "darwin-x64",
    os: "darwin",
    bin: "alloyc",
    napi: "alloyc.node",
  },
  "x86_64-unknown-linux-musl": {
    vendorDir: "linux-x64",
    os: "linux",
    bin: "alloyc",
    napi: "alloyc.node",
  },
  "aarch64-unknown-linux-musl": {
    vendorDir: "linux-arm64",
    os: "linux",
    bin: "alloyc",
    napi: "alloyc.node",
  },
  "x86_64-pc-windows-msvc": {
    vendorDir: "win32-x64",
    os: "win32",
    bin: "alloyc.exe",
    napi: "alloyc.node",
  },
  "aarch64-pc-windows-msvc": {
    vendorDir: "win32-arm64",
    os: "win32",
    bin: "alloyc.exe",
    napi: "alloyc.node",
  },
};

function workspaceVersion() {
  const cargoToml = readFileSync(join(REPO_ROOT, "Cargo.toml"), "utf8");
  const match = cargoToml.match(/\[workspace\.package\][\s\S]*?^version\s*=\s*"([^"]+)"/m);
  if (!match) {
    throw new Error("Could not find [workspace.package] version in Cargo.toml");
  }
  return match[1];
}

function parseArgs(argv) {
  const opts = {
    main: false,
    allowPartial: false,
    target: null,
    binary: null,
    napi: null,
    out: null,
    version: null,
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--main") opts.main = true;
    else if (arg === "--allow-partial") opts.allowPartial = true;
    else if (arg === "--target") opts.target = argv[++i];
    else if (arg === "--binary") opts.binary = argv[++i];
    else if (arg === "--napi") opts.napi = argv[++i];
    else if (arg === "--out") opts.out = argv[++i];
    else if (arg === "--version") opts.version = argv[++i];
    else throw new Error(`Unknown argument: ${arg}`);
  }
  if (!opts.out) throw new Error("--out DIR is required");
  if (!opts.main && (!opts.target || !opts.binary)) {
    throw new Error("Pass either --main or both --target and --binary");
  }
  opts.version = opts.version || workspaceVersion();
  return opts;
}

function stageTarget({ target, binary, napi, out }) {
  const spec = TARGETS[target];
  if (!spec) {
    throw new Error(`Unknown target '${target}'. Expected one of: ${Object.keys(TARGETS).join(", ")}`);
  }

  const destDir = join(out, "alloykit-alloyc", "vendor", spec.vendorDir);
  mkdirSync(destDir, { recursive: true });

  const destBin = join(destDir, spec.bin);
  copyFileSync(binary, destBin);
  if (spec.os !== "win32") {
    chmodSync(destBin, 0o755);
  }
  console.log(`staged ${target} -> ${destBin}`);

  if (napi) {
    const destNapi = join(destDir, spec.napi);
    copyFileSync(napi, destNapi);
    console.log(`staged ${target} (napi) -> ${destNapi}`);
  }
}

function stageMain({ out, version, allowPartial }) {
  const srcDir = join(REPO_ROOT, "packages/alloykit-alloyc");
  const pkgDir = join(out, "alloykit-alloyc");
  const binDir = join(pkgDir, "bin");
  mkdirSync(binDir, { recursive: true });

  for (const [target, spec] of Object.entries(TARGETS)) {
    const destBin = join(pkgDir, "vendor", spec.vendorDir, spec.bin);
    if (!existsSync(destBin)) {
      if (allowPartial) continue;
      throw new Error(`Missing staged binary for ${target} at ${destBin}`);
    }
    if (spec.os !== "win32") {
      chmodSync(destBin, 0o755);
    }
    const destNapi = join(pkgDir, "vendor", spec.vendorDir, spec.napi);
    if (!existsSync(destNapi) && !allowPartial) {
      throw new Error(`Missing staged N-API addon for ${target} at ${destNapi}`);
    }
  }

  const pkgJson = JSON.parse(readFileSync(join(srcDir, "package.json"), "utf8"));
  if (pkgJson.version !== version) {
    throw new Error(
      `Source packages/alloykit-alloyc/package.json version (${pkgJson.version}) does not match expected version (${version})`,
    );
  }
  delete pkgJson.optionalDependencies;

  writeFileSync(join(pkgDir, "package.json"), JSON.stringify(pkgJson, null, 2) + "\n");
  for (const file of Object.values(pkgJson.bin)) {
    copyFileSync(join(srcDir, file), join(pkgDir, file));
    chmodSync(join(pkgDir, file), 0o755);
  }
  copyFileSync(join(srcDir, "bin/bundled.cjs"), join(pkgDir, "bin/bundled.cjs"));
  if (existsSync(join(srcDir, "dist"))) {
    cpSync(join(srcDir, "dist"), join(pkgDir, "dist"), { recursive: true });
  }
  if (existsSync(join(srcDir, "README.md"))) {
    copyFileSync(join(srcDir, "README.md"), join(pkgDir, "README.md"));
  }
  if (existsSync(join(REPO_ROOT, "LICENSE"))) {
    copyFileSync(join(REPO_ROOT, "LICENSE"), join(pkgDir, "LICENSE"));
  }

  console.log(`staged bundled @alloykit/alloyc@${version} -> ${pkgDir}`);
}

const opts = parseArgs(process.argv.slice(2));
if (opts.main) {
  stageMain(opts);
} else {
  stageTarget(opts);
}
