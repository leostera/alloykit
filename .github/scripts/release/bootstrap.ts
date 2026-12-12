import { appendFileSync, chmodSync, mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { hash, readRemote, tarFiles } from "./io";
import { REPO, requireThat } from "./model";

// v0.2 peels to d3333f7cac802990fdf9ba72677e51ec7414689a.
// Pins checked against that release's SHA256SUMS and GitHub asset digests.
export const GC_ASSETS: Record<string, { target: string; sha256: string }> = {
  "darwin-arm64": { target: "aarch64-apple-darwin", sha256: "1dd6e44687254c6e2d8581faaf655de76583465ad520135109809e73be99a846" },
  "darwin-x64": { target: "x86_64-apple-darwin", sha256: "c37b356b112004f19a7702e4db724e8a37aa9698d78987f9dfffd330d807efac" },
  "linux-arm64": { target: "aarch64-unknown-linux-gnu", sha256: "4b7e766d5e603efb5bfa274ba4c5f67b3b9b531c48930899b173930fe349178c" },
  "linux-x64": { target: "x86_64-unknown-linux-gnu", sha256: "d9c54f01095e39195173db70d97e792545a8d4745d30e80aabde33f2aa486601" },
  "win32-x64": { target: "x86_64-pc-windows-msvc", sha256: "f7ae458ec2d38b7cdffcf0423ebbf03fd5fc3b0c003bb66ce717c3818850aac9" },
};

export function gcAsset(platform: string, arch: string) {
  const asset = GC_ASSETS[`${platform}-${arch}`];
  requireThat(asset, "cargo-gc has no reviewed host artifact");
  return asset;
}

export async function bootstrapGc(): Promise<void> {
  requireThat(Bun.env.GITHUB_ACTIONS === "true" && Bun.env.GITHUB_REPOSITORY === REPO
    && Bun.env.RUNNER_TEMP && Bun.env.GITHUB_PATH, "tool bootstrap is restricted to the repository CI");
  const asset = gcAsset(process.platform, process.arch), windows = process.platform === "win32";
  const filename = `cargo-gc-v0.2-${asset.target}.${windows ? "zip" : "tar.gz"}`;
  const bytes = await readRemote(`https://github.com/leostera/cargo-gc/releases/download/v0.2/${filename}`);
  requireThat(bytes && hash(bytes) === asset.sha256, "cargo-gc archive digest mismatch");
  const dir = join(Bun.env.RUNNER_TEMP, "alloykit-tools");
  mkdirSync(dir, { recursive: true });
  const binary = join(dir, windows ? "cargo-gc.exe" : "cargo-gc");
  if (windows) {
    const archive = join(dir, filename);
    writeFileSync(archive, bytes, { flag: "wx" });
    // Windows' system bsdtar reads the verified ZIP without extracting arbitrary paths.
    const proc = Bun.spawn(["tar", "-xOf", archive, "cargo-gc.exe"], { stdout: "pipe", stderr: "inherit" });
    const [code, output] = await Promise.all([proc.exited, new Response(proc.stdout).arrayBuffer()]);
    requireThat(code === 0 && output.byteLength > 0, "cargo-gc ZIP has no binary");
    writeFileSync(binary, new Uint8Array(output), { flag: "wx" });
  } else {
    const files = await tarFiles(bytes), file = files.get("./cargo-gc") ?? files.get("cargo-gc");
    requireThat(file, "cargo-gc archive has no binary");
    writeFileSync(binary, new Uint8Array(await file.arrayBuffer()), { flag: "wx" });
    chmodSync(binary, 0o700);
  }
  appendFileSync(Bun.env.GITHUB_PATH, dir + "\n");
}
