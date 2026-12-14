import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { sha256 } from "./bundle";
import { operation, type Cli } from "./cli-inputs";
import { openCodeArgs, openCodeEnv, seedOpenCode } from "./opencode";
import { paired } from "./statistics";

export function cliEnv(id: Cli, work: string, binary: string, entry: string) {
  const home = join(work, "home");
  const env: Record<string, string> = {
    PATH: dirname(binary) + ":/usr/bin:/bin", HOME: home, TMPDIR: join(work, "tmp"),
    XDG_CONFIG_HOME: join(home, "config"), XDG_CACHE_HOME: join(home, "cache"),
    XDG_STATE_HOME: join(home, "state"), XDG_DATA_HOME: join(home, "data"),
    TZ: "UTC", LANG: "en_US.UTF-8", NO_COLOR: "1", NODE_ENV: "production", NODE_DISABLE_COMPILE_CACHE: "1",
  };
  if (id === "opencode") Object.assign(env, openCodeEnv(work));
  if (id === "pi") {
    env.PI_PACKAGE_DIR = dirname(dirname(dirname(entry)));
    env.PI_OFFLINE = "1";
  }
  return env;
}

export function runCli(id: Cli, binary: string, original: string, entry: string) {
  const work = mkdtempSync(join(tmpdir(), "alloykit-cli-run-"));
  try {
    mkdirSync(join(work, "home"));
    mkdirSync(join(work, "tmp"));
    const env = cliEnv(id, work, binary, entry);
    const task = id === "opencode" ? null : operation(id);
    const args = task ? [entry, ...task.args] : ["--no-install", entry, ...openCodeArgs];
    const expected = id === "pi" ? "Exported to: session.html\n"
      : task ? "" : seedOpenCode(binary, original, work, env);
    if (task) writeFileSync(join(work, task.input), task.source);
    const start = performance.now();
    const proc = Bun.spawnSync([binary, ...args], {
      cwd: work, env, stdin: "ignore", stdout: "pipe", stderr: "pipe", timeout: 30_000, maxBuffer: 1024 * 1024,
    });
    const wallMs = performance.now() - start;
    const stderr = proc.stderr.toString();
    if (!proc.success || stderr || !proc.stdout.equals(Buffer.from(expected))) {
      throw new Error(`exit=${proc.exitCode}, signal=${proc.signalCode}, stdout=${proc.stdout.length} bytes\n` +
        (stderr ? stderr.split("\n").filter(s => s.length < 500).join("\n").slice(0, 1600) : proc.stdout.toString().slice(0, 500)));
    }
    const output = task ? readFileSync(join(work, task.output)) : proc.stdout;
    if (task) task.verify(new TextDecoder("utf8", { fatal: true, ignoreBOM: true }).decode(output));
    const peak = proc.resourceUsage?.maxRSS;
    // Bun exposes Darwin's ru_maxrss in bytes. Do not guess units on other hosts.
    const peakRssKiB = process.platform === "darwin" && peak && peak > 0 ? peak / 1024 : null;
    return { wallMs, peakRssKiB, outputBytes: output.length, outputSha256: sha256(output) };
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

type Sample = ReturnType<typeof runCli>;

export function verifyCli(expected: Sample, observed: Sample) {
  if (!expected.outputBytes || observed.outputBytes !== expected.outputBytes ||
      observed.outputSha256 !== expected.outputSha256) throw new Error("CLI output changed");
}

export function summarizeCli(blocks: { original: Sample; compiled: Sample }[], expected: number) {
  if (blocks.length !== expected || !blocks.length) throw new Error("Missing CLI pairs");
  const before = blocks.map(x => x.original);
  const after = blocks.map(x => x.compiled);
  for (const sample of [...before, ...after]) verifyCli(before[0]!, sample);
  return {
    wallMs: paired(before.map(x => x.wallMs), after.map(x => x.wallMs)),
    peakRssKiB: blocks.every(x => x.original.peakRssKiB !== null && x.compiled.peakRssKiB !== null)
      ? paired(before.map(x => x.peakRssKiB!), after.map(x => x.peakRssKiB!)) : null,
  };
}
