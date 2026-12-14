"use strict";

const { existsSync } = require("node:fs");
const { join, resolve } = require("node:path");

const PLATFORMS = {
  "darwin:arm64": "darwin-arm64/alloyc",
  "darwin:x64": "darwin-x64/alloyc",
  "linux:x64": "linux-x64/alloyc",
  "linux:arm64": "linux-arm64/alloyc",
  "win32:x64": "win32-x64/alloyc.exe",
  "win32:arm64": "win32-arm64/alloyc.exe",
};

const NAPI_ADDONS = {
  "darwin:arm64": "darwin-arm64/alloyc.node",
  "darwin:x64": "darwin-x64/alloyc.node",
  "linux:x64": "linux-x64/alloyc.node",
  "linux:arm64": "linux-arm64/alloyc.node",
  "win32:x64": "win32-x64/alloyc.node",
  "win32:arm64": "win32-arm64/alloyc.node",
};

function findWorkspaceBinary() {
  const binName = process.platform === "win32" ? "alloyc.exe" : "alloyc";
  let dir = resolve(__dirname, "..");
  for (let i = 0; i < 6; i++) {
    const rel = join(dir, "target", "release", binName);
    if (existsSync(rel)) return rel;
    const dbg = join(dir, "target", "debug", binName);
    if (existsSync(dbg)) return dbg;
    const parent = resolve(dir, "..");
    if (parent === dir) break;
    dir = parent;
  }
  return null;
}

function bundledBinary() {
  const key = `${process.platform}:${process.arch}`;
  const rel = PLATFORMS[key];
  if (!rel) {
    throw new Error(
      `alloyc: no prebuilt binary for ${process.platform}/${process.arch}.\n` +
        "Build from source with: cargo gc build --release -p alloyc-cli",
    );
  }

  const vendorBin = join(__dirname, "..", "vendor", rel);
  if (existsSync(vendorBin)) {
    return vendorBin;
  }

  const devBin = findWorkspaceBinary();
  if (devBin) {
    return devBin;
  }

  throw new Error(
    `alloyc: bundled binary missing at ${vendorBin}.\n` +
      "Reinstall @alloykit/alloyc or build from source with: cargo gc build --release -p alloyc-cli",
  );
}

function bundledNapiAddon() {
  const key = `${process.platform}:${process.arch}`;
  const rel = NAPI_ADDONS[key];
  if (rel) {
    const vendorAddon = join(__dirname, "..", "vendor", rel);
    if (existsSync(vendorAddon)) return vendorAddon;
  }
  return null;
}

bundledBinary.bundledNapiAddon = bundledNapiAddon;
bundledBinary.PLATFORMS = PLATFORMS;
bundledBinary.NAPI_ADDONS = NAPI_ADDONS;

module.exports = bundledBinary;
