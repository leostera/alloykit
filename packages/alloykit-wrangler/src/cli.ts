#!/usr/bin/env node
/**
 * `alloykit-wrangler` — Post-bundle Cloudflare Wrangler CLI wrapper backed by native Rust `alloyc`.
 */

import { basename } from "node:path";
import { optimizeWranglerOutdir, wranglerDeployWithAlloyc } from "./index.js";
import type { AlloycEngine } from "@alloykit/alloyc";

const HELP = `alloykit-wrangler — Post-bundle Cloudflare Workers optimizer powered by native Rust alloyc

Usage:
  alloykit-wrangler optimize <outdir> [--engine auto|rust|ts] [--all-chunks]
  alloykit-wrangler deploy [--dry-run] [--outdir <dir>] [--engine auto|rust|ts] [-- <wrangler args...>]
`;

async function main(argv: ReadonlyArray<string>): Promise<number> {
  const cmd = argv[0];
  if (!cmd || cmd === "-h" || cmd === "--help") {
    process.stdout.write(HELP);
    return cmd ? 0 : 1;
  }

  let engine: AlloycEngine = "auto";
  let allChunks = false;
  let dryRun = false;
  let outDir: string | undefined;
  const positional: string[] = [];
  const wranglerArgs: string[] = [];

  for (let i = 1; i < argv.length; i++) {
    const a = argv[i]!;
    if (a === "--") {
      wranglerArgs.push(...argv.slice(i + 1));
      break;
    } else if (a === "--engine") {
      const next = argv[++i];
      if (next !== "auto" && next !== "rust" && next !== "ts") {
        throw new Error(`--engine must be "auto", "rust", or "ts"`);
      }
      engine = next;
    } else if (a === "--all-chunks") {
      allChunks = true;
    } else if (a === "--dry-run") {
      dryRun = true;
    } else if (a === "--outdir") {
      outDir = argv[++i];
    } else if (cmd === "deploy") {
      wranglerArgs.push(a);
    } else {
      positional.push(a);
    }
  }

  if (cmd === "optimize") {
    const dir = positional[0];
    if (!dir) throw new Error("alloykit-wrangler optimize requires an <outdir> path");
    const res = await optimizeWranglerOutdir(dir, { engine, allChunks });
    for (const f of res.files) {
      const pct = f.inputBytes > 0 ? (((f.outputBytes - f.inputBytes) / f.inputBytes) * 100).toFixed(1) : "0.0";
      process.stderr.write(
        `alloykit-wrangler [${f.engine}${f.transport ? `/${f.transport}` : ""}] ${basename(f.filePath)}: ${(f.inputBytes / 1024).toFixed(2)} KB -> ${(f.outputBytes / 1024).toFixed(2)} KB (${pct}%) in ${f.totalMs} ms\n`,
      );
    }
    return 0;
  }

  if (cmd === "deploy") {
    await wranglerDeployWithAlloyc({
      engine,
      allChunks,
      dryRun,
      ...(outDir ? { outDir } : {}),
      wranglerArgs,
    });
    return 0;
  }

  throw new Error(`Unknown command: ${cmd}. Use "optimize" or "deploy".`);
}

main(process.argv.slice(2))
  .then((code) => {
    if (code !== 0) process.exit(code);
  })
  .catch((err: unknown) => {
    process.stderr.write(`alloykit-wrangler: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exit(1);
  });
