import { existsSync, mkdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

interface ProfileArgs {
  bundle: string;
  outFile: string;
  cliPath: string;
  napiPath: string;
  mode: "samply" | "size";
}

function parseProfileArgs(argv: string[], repoRoot: string): ProfileArgs {
  const args: ProfileArgs = {
    bundle: "/tmp/alloykit-postbundle/bundles/effect-schema.esbuild.unmin.mjs",
    outFile: "/tmp/alloyc-profile.json.gz",
    cliPath: join(repoRoot, "target/release/alloyc"),
    napiPath: join(repoRoot, "target/release/alloyc.node"),
    mode: "samply",
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = argv[i + 1];
    if (a === "--bundle" && next) {
      args.bundle = resolve(next);
      i++;
    } else if (a === "--out" && next) {
      args.outFile = resolve(next);
      i++;
    } else if (a === "--cli" && next) {
      args.cliPath = resolve(next);
      i++;
    } else if (a === "--napi" && next) {
      args.napiPath = resolve(next);
      i++;
    } else if (a === "--size-only") {
      args.mode = "size";
    }
  }
  return args;
}

function printBinarySections(label: string, binPath: string): void {
  if (!existsSync(binPath)) {
    console.log(`[${label}] missing: ${binPath}`);
    return;
  }
  console.log(`=== Binary Sections: ${label} (${binPath}) ===`);
  const proc = Bun.spawnSync(["size", "-m", binPath], { stdout: "pipe", stderr: "pipe" });
  if (proc.exitCode === 0) {
    console.log(new TextDecoder().decode(proc.stdout));
  } else {
    console.log(new TextDecoder().decode(proc.stderr));
  }
}

function main(): void {
  const here = dirname(fileURLToPath(import.meta.url));
  const repoRoot = resolve(here, "../..");
  const args = parseProfileArgs(process.argv.slice(2), repoRoot);

  printBinarySections("alloyc CLI", args.cliPath);
  printBinarySections("alloyc.node NAPI", args.napiPath);

  if (args.mode === "size") return;
  if (!existsSync(args.cliPath)) {
    throw new Error(`Missing alloyc CLI at ${args.cliPath}. Build with: cargo gc build --release -p alloyc-cli`);
  }
  if (!existsSync(args.bundle)) {
    throw new Error(`Missing target bundle: ${args.bundle}`);
  }

  mkdirSync(dirname(args.outFile), { recursive: true });
  const which = Bun.spawnSync(["which", "samply"], { stdout: "pipe" });
  if (which.exitCode !== 0) {
    throw new Error("samply not found in PATH. Install via: brew install samply");
  }

  console.log(`Recording samply profile of ${args.cliPath} on ${args.bundle} -> ${args.outFile}`);
  const rec = Bun.spawnSync(
    ["samply", "record", "--save-only", "-o", args.outFile, "--", args.cliPath, args.bundle, "-o", "/tmp/alloyc-prof-out.mjs", "--stats"],
    { stdout: "inherit", stderr: "inherit" },
  );
  if (rec.exitCode !== 0) {
    throw new Error(`samply failed with exit code ${rec.exitCode}`);
  }
  console.log(`Profile saved -> ${args.outFile} (open with: samply load ${args.outFile})`);
}

main();
