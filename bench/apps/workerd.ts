import { spawn, spawnSync } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { isAbsolute, join, relative } from "node:path";
import { createInterface } from "node:readline";

const timeoutMs = 10_000;

function configuration(modules: readonly string[]): string {
  if (!modules.length) throw new Error("workerd needs an entry module");
  const entries = modules.map((file) => {
    if (!file || file === "." || file === ".." || /[\\/\0]/.test(file)) {
      throw new Error(`Expected a module basename, got ${JSON.stringify(file)}`);
    }
    const name = JSON.stringify(file);
    return `(name = ${name}, esModule = embed ${name})`;
  });
  return `using W = import "/workerd/workerd.capnp";
const config :W.Config = (
  services = [(name = "app", worker = (
    modules = [${entries.join(", ")}],
    bindings = [(name = "NODE_ENV", text = "production")],
    compatibilityDate = "2026-01-01", compatibilityFlags = ["nodejs_compat"]
  ))],
  sockets = [(name = "local", address = "127.0.0.1:0", http = (), service = "app")]
);`;
}

function launch(binary: string, dir: string, source: string) {
  const file = `alloykit-${crypto.randomUUID()}.capnp`;
  const config = join(dir, file);
  writeFileSync(config, source, { flag: "wx" });
  try {
    const startedAt = performance.now();
    const child = spawn(binary, ["serve", "--experimental", "--control-fd=1", file], {
      cwd: dir,
      stdio: ["ignore", "pipe", "pipe"],
    });
    return { child, startedAt, config };
  } catch (error) {
    rmSync(config, { force: true });
    throw error;
  }
}

// Listening is a separate milestone. A health probe here would warm the first request.
export async function startWorker(binary: string, dir: string, modules: readonly string[]) {
  return startConfiguredWorker(binary, dir, configuration(modules));
}

export async function startConfiguredWorker(binary: string, dir: string, source: string) {
  const { child, startedAt, config } = launch(binary, dir, source);
  let diagnostic = "";
  child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
    diagnostic = (diagnostic + chunk).slice(-2048);
  });
  const stopped = new Promise<void>((resolve) => child.once("close", () => resolve()));
  async function close() {
    const timer = setTimeout(() => child.kill("SIGKILL"), 1_000);
    try {
      if (child.pid !== undefined && child.exitCode === null && child.signalCode === null) {
        child.kill("SIGTERM");
      }
      await stopped;
    } finally {
      clearTimeout(timer);
      rmSync(config, { force: true });
    }
  }

  const lines = createInterface({ input: child.stdout });
  const deadline = AbortSignal.timeout(timeoutMs);
  try {
    const port = await new Promise<number>((resolve, reject) => {
      child.once("error", reject);
      child.once("close", (code) => {
        reject(new Error(`workerd exited before listening (${code}) ${diagnostic}`));
      });
      deadline.onabort = () => reject(new Error(`workerd listener timed out ${diagnostic}`));
      lines.on("line", (line) => {
        try {
          const event = JSON.parse(line);
          if (event.event !== "listen") return;
          if (!Number.isInteger(event.port) || event.port < 1 || event.port > 65535) {
            throw new Error(`Invalid workerd listen event ${line}`);
          }
          resolve(event.port);
        } catch (error) {
          reject(error);
        }
      });
    });
    if (child.pid === undefined) throw new Error("Missing workerd process ID");
    return {
      url: `http://127.0.0.1:${port}`,
      readyMs: performance.now() - startedAt,
      startedAt,
      pid: child.pid,
      close,
    };
  } catch (error) {
    await close();
    throw error;
  } finally {
    deadline.onabort = null;
    lines.close();
  }
}

export function processRssKiB(pid: number): number | null {
  const result = spawnSync("ps", ["-p", String(pid), "-o", "rss="], {
    encoding: "utf8",
    timeout: timeoutMs,
  });
  const value = Number(result.stdout);
  return result.status === 0 && Number.isSafeInteger(value) && value > 0 ? value : null;
}

/** Peak resident set (VmHWM) of a process in KiB. Linux only; null elsewhere. */
export function processPeakRssKiB(pid: number): number | null {
  try {
    const match = /^VmHWM:\s+(\d+) kB/m.exec(readFileSync(`/proc/${pid}/status`, "utf8"));
    return match ? Number(match[1]) : null;
  } catch {
    return null;
  }
}

export interface WorkerOptions {
  binary: string;
  file: string;
  dir: string;
  path: string;
  warmup: number;
  samples: number;
  expected: { status: number; body: string };
}

/** One fresh workerd process, a single application service and serial loopback HTTP. */
export async function measureWorker(options: WorkerOptions) {
  const { binary, file, dir, path, expected, warmup, samples } = options;
  if (!path.startsWith("/")) throw new Error("Expected an absolute request path");
  if (!Number.isSafeInteger(warmup) || warmup < 0 || !Number.isSafeInteger(samples) || samples < 1) {
    throw new Error("Expected a nonnegative warmup count and a positive sample count");
  }

  const body = Buffer.from(expected.body);
  const worker = await startWorker(binary, dir, [isAbsolute(file) ? relative(dir, file) : file]);
  const url = worker.url + path;
  async function request(index: number) {
    const start = performance.now();
    const response = await fetch(url, { redirect: "manual", signal: AbortSignal.timeout(timeoutMs) });
    const payload = await response.arrayBuffer();
    const end = performance.now();
    const received = Buffer.from(payload);
    if (response.status !== expected.status || !received.equals(body)) {
      throw new Error(
        `${file} GET ${path} request ${index} expected ${expected.status} (${body.length} bytes), ` +
        `received ${response.status} (${received.length} bytes) ${received.toString("utf8", 0, 100)}`,
      );
    }
    return { end, latencyUs: (end - start) * 1000 };
  }

  try {
    const first = await request(1);
    const coldRssKiB = processRssKiB(worker.pid);
    for (let i = 0; i < warmup; i++) await request(2 + i);

    const latencyUs: number[] = [];
    const start = performance.now();
    for (let i = 0; i < samples; i++) latencyUs.push((await request(2 + warmup + i)).latencyUs);
    const elapsedMs = performance.now() - start;
    // Body sizes are exact because every response was compared byte for byte.
    return {
      spawnToBodyMs: first.end - worker.startedAt,
      readyMs: worker.readyMs,
      coldRssKiB,
      rssKiB: processRssKiB(worker.pid),
      peakRssKiB: processPeakRssKiB(worker.pid),
      latencyUs,
      elapsedMs,
      bytes: samples * body.length,
    };
  } finally {
    await worker.close();
  }
}
