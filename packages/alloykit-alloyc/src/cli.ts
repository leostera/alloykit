#!/usr/bin/env node
/**
 * `alloyc` CLI programmatic entrypoint — delegates directly to the native Rust `alloyc` binary.
 */

import { spawnSync } from "node:child_process";
import { resolveNativeAlloycBinary } from "./native.js";

export function runAlloycCli(argv: ReadonlyArray<string> = process.argv.slice(2)): number {
  const bin = resolveNativeAlloycBinary();
  if (!bin) {
    console.error(
      "alloyc: native Rust binary not found. Reinstall @alloykit/alloyc or build with `cargo gc build --release -p alloyc-cli`.",
    );
    return 1;
  }
  const result = spawnSync(bin, [...argv], { stdio: "inherit" });
  if (result.error) {
    console.error(`alloyc: failed to execute ${bin}: ${result.error.message}`);
    return 1;
  }
  if (result.signal) {
    process.kill(process.pid, result.signal);
  }
  return result.status ?? 1;
}

export const runCli = runAlloycCli;

if (
  typeof process !== "undefined" &&
  process.argv[1] &&
  import.meta.url.endsWith(process.argv[1].replace(/\\/g, "/"))
) {
  process.exit(runAlloycCli());
}
