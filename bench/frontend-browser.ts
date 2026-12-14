#!/usr/bin/env bun
/**
 * Repeatable real-browser (Google Chrome CDP) benchmark for AlloyKit on large
 * open-source React/Vite frontend applications.
 *
 * Apps benchmarked (auto-cached under `.cache/bench-apps/`):
 *   1. `shadcn-admin` (satnaing/shadcn-admin — Vite 8, React 19, TanStack Router/Table/Query, Recharts, Zod v4, Radix UI)
 *   2. `excalidraw`   (excalidraw/excalidraw — Vite 5, React 19, Canvas/Geometry/Rendering engine)
 *
 * Usage:
 *   bun bench/frontend-browser.ts
 *   bun bench/frontend-browser.ts --app shadcn-admin --runs 15
 *   bun bench/frontend-browser.ts --skip-build --runs 21
 *   bun bench/frontend-browser.ts --no-browser
 */

import { brotliCompressSync, constants as zlibConstants, gzipSync } from "node:zlib";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { extname, join, resolve } from "node:path";

const REPO_ROOT = resolve(import.meta.dir, "..");
const CACHE_ROOT = join(REPO_ROOT, ".cache", "bench-apps");
const RESULTS_PATH = join(REPO_ROOT, "bench", "results", "frontend-browser.json");
const ALLOYC_BIN = join(REPO_ROOT, "target", "release", "alloyc");

const CHROME_CANDIDATES = [
  process.env.CHROME_BIN,
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/Applications/Chromium.app/Contents/MacOS/Chromium",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
].filter((p): p is string => Boolean(p));

interface CliOptions {
  readonly apps: ReadonlyArray<string>;
  readonly runs: number;
  readonly warmup: number;
  readonly skipBuild: boolean;
  readonly noBrowser: boolean;
  readonly target: string;
}

function parseCli(argv: readonly string[]): CliOptions {
  let appFilter: string | null = null;
  let runs = 11;
  let warmup = 2;
  let skipBuild = false;
  let noBrowser = false;
  let target = "google-chromium-v8";

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--app") appFilter = argv[++i] ?? null;
    else if (arg === "--runs") runs = Math.max(1, Number(argv[++i] ?? 11));
    else if (arg === "--warmup") warmup = Math.max(0, Number(argv[++i] ?? 2));
    else if (arg === "--skip-build") skipBuild = true;
    else if (arg === "--no-browser") noBrowser = true;
    else if (arg === "--target") target = argv[++i] ?? target;
    else if (arg === "--help") {
      console.log(
        "Usage: bun bench/frontend-browser.ts [--app shadcn-admin|excalidraw] [--runs 11] [--warmup 2] [--skip-build] [--no-browser] [--target google-chromium-v8]",
      );
      process.exit(0);
    }
  }

  const allApps = ["shadcn-admin", "excalidraw", "drawdb", "it-tools", "mermaid-live-editor"];
  const apps = appFilter ? appFilter.split(",").map(s => s.trim()).filter(Boolean) : allApps;
  return { apps, runs, warmup, skipBuild, noBrowser, target };
}

interface AppSpec {
  readonly name: string;
  readonly repoUrl: string;
  readonly dir: string;
  readonly buildSubdir: string;
  readonly outDirName: string;
  readonly installCmd: readonly string[];
  readonly buildCmd: readonly string[];
  readonly buildEnv?: Record<string, string>;
  readonly preBuildHook?: (appDir: string) => void;
  readonly readyExpression: string;
  readonly interactiveWorkload: (cdp: CdpPage, baseUrl: string) => Promise<InteractiveSample>;
}

interface BundleStats {
  readonly jsFiles: number;
  readonly rawBytes: number;
  readonly gzipBytes: number;
  readonly brotliBytes: number;
}

interface AlloycSummary {
  readonly compileMs: number;
  readonly chunksCompiled: number;
  readonly adapterSites: number;
  readonly constFoldSites: number;
  readonly deletedLibraryStatements: number;
  readonly erasedPackages: readonly string[];
  readonly warningCount: number;
  readonly sampleWarnings: readonly string[];
}

interface ColdLoadSample {
  readonly domInteractiveMs: number;
  readonly domContentLoadedMs: number;
  readonly loadMs: number;
  readonly firstPaintMs: number;
  readonly firstContentfulPaintMs: number;
  readonly readyMs: number;
  readonly scriptDurationMs: number;
  readonly taskDurationMs: number;
  readonly jsHeapUsedMb: number;
  readonly nodes: number;
  readonly initialJsRequests: number;
  readonly initialJsBytes: number;
  readonly consoleErrors: readonly string[];
  readonly pageExceptions: readonly string[];
}

interface InteractiveSample {
  readonly wallMs: number;
  readonly scriptDurationMs: number;
  readonly taskDurationMs: number;
  readonly jsHeapUsedMb: number;
  readonly stepsCompleted: number;
  readonly consoleErrors: readonly string[];
  readonly pageExceptions: readonly string[];
}

interface SummaryStat {
  readonly median: number;
  readonly mean: number;
  readonly p95: number;
  readonly min: number;
  readonly max: number;
}

function summarize(values: readonly number[]): SummaryStat {
  if (values.length === 0) return { median: 0, mean: 0, p95: 0, min: 0, max: 0 };
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  const median = sorted.length % 2 === 1 ? sorted[mid]! : (sorted[mid - 1]! + sorted[mid]!) / 2;
  const mean = sorted.reduce((a, b) => a + b, 0) / sorted.length;
  const p95 = sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * 0.95))]!;
  return {
    median: round2(median),
    mean: round2(mean),
    p95: round2(p95),
    min: round2(sorted[0]!),
    max: round2(sorted[sorted.length - 1]!),
  };
}

function round2(n: number): number {
  return Math.round(n * 100) / 100;
}

function pctDelta(base: number, next: number): string {
  if (base === 0) return "n/a";
  const pct = ((next - base) / base) * 100;
  return `${pct >= 0 ? "+" : ""}${pct.toFixed(2)}%`;
}

function runCmd(cmd: readonly string[], cwd: string, env?: Record<string, string>): { stdout: string; stderr: string; ms: number } {
  const t0 = performance.now();
  const proc = Bun.spawnSync([...cmd], {
    cwd,
    env: env ? { ...process.env, ...env } : process.env,
    stdout: "pipe",
    stderr: "pipe",
  });
  const ms = performance.now() - t0;
  const stdout = new TextDecoder().decode(proc.stdout);
  const stderr = new TextDecoder().decode(proc.stderr);
  if (proc.exitCode !== 0) {
    throw new Error(`Command failed (${proc.exitCode}): ${cmd.join(" ")}\n--- stdout ---\n${stdout.slice(-2000)}\n--- stderr ---\n${stderr.slice(-2000)}`);
  }
  return { stdout, stderr, ms };
}

function findJsFiles(dir: string): string[] {
  const out: string[] = [];
  const walk = (cur: string) => {
    for (const entry of readdirSync(cur, { withFileTypes: true })) {
      const full = join(cur, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.isFile() && /\.[cm]?js$/.test(entry.name)) out.push(full);
    }
  };
  walk(dir);
  return out.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
}

function measureBundleStats(dir: string): BundleStats {
  const files = findJsFiles(dir);
  let rawBytes = 0;
  let gzipBytes = 0;
  let brotliBytes = 0;
  for (const file of files) {
    const buf = readFileSync(file);
    rawBytes += buf.byteLength;
    gzipBytes += gzipSync(buf, { level: 9 }).byteLength;
    brotliBytes += brotliCompressSync(buf, {
      params: { [zlibConstants.BROTLI_PARAM_QUALITY]: 6 },
    }).byteLength;
  }
  return { jsFiles: files.length, rawBytes, gzipBytes, brotliBytes };
}

function mimeType(filePath: string): string {
  switch (extname(filePath).toLowerCase()) {
    case ".html": return "text/html; charset=utf-8";
    case ".js":
    case ".mjs":
    case ".cjs": return "application/javascript; charset=utf-8";
    case ".css": return "text/css; charset=utf-8";
    case ".json":
    case ".webmanifest": return "application/json; charset=utf-8";
    case ".svg": return "image/svg+xml";
    case ".png": return "image/png";
    case ".jpg":
    case ".jpeg": return "image/jpeg";
    case ".webp": return "image/webp";
    case ".woff2": return "font/woff2";
    case ".woff": return "font/woff";
    case ".wasm": return "application/wasm";
    case ".ico": return "image/x-icon";
    default: return "application/octet-stream";
  }
}

function startStaticServer(rootDir: string) {
  const indexHtmlPath = join(rootDir, "index.html");
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(req) {
      const url = new URL(req.url);
      let reqPath = decodeURIComponent(url.pathname);
      if (reqPath === "/") reqPath = "/index.html";
      const candidate = resolve(rootDir, "." + reqPath);
      if (!candidate.startsWith(rootDir)) {
        return new Response("Forbidden", { status: 403 });
      }
      let target = candidate;
      if (!existsSync(target) || statSync(target).isDirectory()) {
        // SPA fallback for client-side routes without file extensions
        if (!extname(reqPath) && existsSync(indexHtmlPath)) {
          target = indexHtmlPath;
        } else {
          return new Response("Not Found", { status: 404 });
        }
      }
      return new Response(Bun.file(target), {
        headers: {
          "Content-Type": mimeType(target),
          "Cache-Control": "no-store, no-cache, must-revalidate",
        },
      });
    },
  });
  return {
    url: `http://127.0.0.1:${server.port}`,
    stop: () => server.stop(true),
  };
}

class CdpConnection {
  private ws: WebSocket;
  private nextId = 1;
  private pending = new Map<number, { resolve: (v: unknown) => void; reject: (e: Error) => void }>();
  private listeners = new Map<string, Set<(params: Record<string, unknown>, sessionId?: string) => void>>();

  private constructor(ws: WebSocket) {
    this.ws = ws;
    ws.addEventListener("message", ev => {
      const msg = JSON.parse(String(ev.data)) as {
        id?: number;
        method?: string;
        params?: Record<string, unknown>;
        sessionId?: string;
        result?: unknown;
        error?: { message?: string };
      };
      if (msg.id !== undefined) {
        const entry = this.pending.get(msg.id);
        if (entry) {
          this.pending.delete(msg.id);
          if (msg.error) entry.reject(new Error(`CDP error: ${msg.error.message ?? JSON.stringify(msg.error)}`));
          else entry.resolve(msg.result);
        }
      } else if (msg.method) {
        const set = this.listeners.get(msg.method);
        if (set) {
          for (const fn of set) fn(msg.params ?? {}, msg.sessionId);
        }
      }
    });
  }

  static async connect(wsUrl: string): Promise<CdpConnection> {
    const ws = new WebSocket(wsUrl);
    await new Promise<void>((res, rej) => {
      ws.addEventListener("open", () => res(), { once: true });
      ws.addEventListener("error", () => rej(new Error(`WebSocket connect failed: ${wsUrl}`)), { once: true });
    });
    return new CdpConnection(ws);
  }

  send<T = Record<string, unknown>>(method: string, params: Record<string, unknown> = {}, sessionId?: string): Promise<T> {
    const id = this.nextId++;
    const payload: Record<string, unknown> = { id, method, params };
    if (sessionId) payload.sessionId = sessionId;
    return new Promise<T>((res, rej) => {
      this.pending.set(id, { resolve: v => res(v as T), reject: rej });
      this.ws.send(JSON.stringify(payload));
    });
  }

  on(method: string, fn: (params: Record<string, unknown>, sessionId?: string) => void): () => void {
    let set = this.listeners.get(method);
    if (!set) {
      set = new Set();
      this.listeners.set(method, set);
    }
    set.add(fn);
    return () => set.delete(fn);
  }

  close(): void {
    this.ws.close();
  }
}

class CdpPage {
  constructor(
    readonly cdp: CdpConnection,
    readonly sessionId: string,
    readonly consoleErrors: string[],
    readonly pageExceptions: string[],
  ) {}

  async evalJson<T>(expression: string): Promise<T> {
    const res = await this.cdp.send<{ result?: { value?: T }; exceptionDetails?: { text?: string; exception?: { description?: string } } }>(
      "Runtime.evaluate",
      {
        expression: `JSON.stringify((() => { ${expression} })())`,
        returnByValue: true,
        awaitPromise: true,
      },
      this.sessionId,
    );
    if (res.exceptionDetails) {
      throw new Error(`Page eval error: ${res.exceptionDetails.exception?.description ?? res.exceptionDetails.text ?? "unknown"}`);
    }
    const raw = res.result?.value;
    if (typeof raw !== "string") return undefined as T;
    return JSON.parse(raw) as T;
  }

  async evalAsync<T>(asyncBody: string): Promise<T> {
    const res = await this.cdp.send<{ result?: { value?: T }; exceptionDetails?: { text?: string; exception?: { description?: string } } }>(
      "Runtime.evaluate",
      {
        expression: `(async () => { ${asyncBody} })()`,
        returnByValue: true,
        awaitPromise: true,
      },
      this.sessionId,
    );
    if (res.exceptionDetails) {
      throw new Error(`Page async eval error: ${res.exceptionDetails.exception?.description ?? res.exceptionDetails.text ?? "unknown"}`);
    }
    return res.result?.value as T;
  }

  async metrics(): Promise<Map<string, number>> {
    const res = await this.cdp.send<{ metrics: Array<{ name: string; value: number }> }>(
      "Performance.getMetrics",
      {},
      this.sessionId,
    );
    const map = new Map<string, number>();
    for (const m of res.metrics) map.set(m.name, m.value);
    return map;
  }

  async waitFor(predicateJs: string, timeoutMs = 15_000): Promise<number> {
    const t0 = performance.now();
    while (performance.now() - t0 < timeoutMs) {
      const ok = await this.evalAsync<boolean>(`return Boolean(${predicateJs});`);
      if (ok) return performance.now() - t0;
      await Bun.sleep(25);
    }
    throw new Error(`Timed out waiting for predicate after ${timeoutMs}ms: ${predicateJs}`);
  }
}

async function launchChrome(): Promise<{ cdp: CdpConnection; close: () => Promise<void> }> {
  const chromeBin = CHROME_CANDIDATES.find(p => existsSync(p));
  if (!chromeBin) {
    throw new Error(`Google Chrome / Chromium not found. Checked: ${CHROME_CANDIDATES.join(", ")}`);
  }
  const userDataDir = mkdtempSync(join(tmpdir(), "alloykit-chrome-bench-"));
  const port = 19222 + Math.floor(Math.random() * 10_000);
  const proc = Bun.spawn(
    [
      chromeBin,
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--disable-dev-shm-usage",
      "--disable-extensions",
      "--disable-background-networking",
      "--disable-default-apps",
      "--disable-sync",
      "--no-first-run",
      "--mute-audio",
      "--window-size=1440,900",
      `--remote-debugging-port=${port}`,
      `--user-data-dir=${userDataDir}`,
      "about:blank",
    ],
    { stdout: "ignore", stderr: "ignore" },
  );

  let wsUrl: string | null = null;
  for (let i = 0; i < 80; i++) {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/json/version`);
      if (res.ok) {
        const doc = (await res.json()) as { webSocketDebuggerUrl?: string };
        if (doc.webSocketDebuggerUrl) {
          wsUrl = doc.webSocketDebuggerUrl;
          break;
        }
      }
    } catch {
      // Chrome still starting
    }
    await Bun.sleep(100);
  }
  if (!wsUrl) {
    proc.kill();
    rmSync(userDataDir, { recursive: true, force: true });
    throw new Error("Timed out waiting for Chrome DevTools Protocol");
  }

  const cdp = await CdpConnection.connect(wsUrl);
  return {
    cdp,
    close: async () => {
      cdp.close();
      proc.kill();
      await proc.exited.catch(() => {});
      rmSync(userDataDir, { recursive: true, force: true });
    },
  };
}

async function withFreshPage<T>(
  cdp: CdpConnection,
  fn: (page: CdpPage, trackNet: { jsRequests: number; jsBytes: number }) => Promise<T>,
): Promise<T> {
  const { browserContextId } = await cdp.send<{ browserContextId: string }>("Target.createBrowserContext", {
    disposeOnDetach: true,
  });
  const { targetId } = await cdp.send<{ targetId: string }>("Target.createTarget", {
    url: "about:blank",
    browserContextId,
  });
  const { sessionId } = await cdp.send<{ sessionId: string }>("Target.attachToTarget", {
    targetId,
    flatten: true,
  });

  const consoleErrors: string[] = [];
  const pageExceptions: string[] = [];
  const trackNet = { jsRequests: 0, jsBytes: 0 };
  const jsReqIds = new Set<string>();

  const unsubs = [
    cdp.on("Runtime.consoleAPICalled", (params, sid) => {
      if (sid !== sessionId) return;
      if (params.type === "error") {
        const args = (params.args as Array<{ value?: unknown; description?: string }> | undefined) ?? [];
        const msg = args.map(a => a.description ?? String(a.value ?? "")).join(" ");
        // Ignore expected offline/network errors from third-party URLs in isolated localhost bench
        if (!/Failed to load resource|ERR_NAME_NOT_RESOLVED|ERR_CONNECTION_REFUSED/.test(msg)) {
          consoleErrors.push(msg);
        }
      }
    }),
    cdp.on("Runtime.exceptionThrown", (params, sid) => {
      if (sid !== sessionId) return;
      const details = params.exceptionDetails as { text?: string; exception?: { description?: string } } | undefined;
      pageExceptions.push(details?.exception?.description ?? details?.text ?? "uncaught exception");
    }),
    cdp.on("Network.responseReceived", (params, sid) => {
      if (sid !== sessionId) return;
      const resp = params.response as { url?: string; mimeType?: string } | undefined;
      const reqId = params.requestId as string | undefined;
      if (reqId && resp && (resp.mimeType?.includes("javascript") || /\.[cm]?js(\?|$)/.test(resp.url ?? ""))) {
        jsReqIds.add(reqId);
        trackNet.jsRequests += 1;
      }
    }),
    cdp.on("Network.loadingFinished", (params, sid) => {
      if (sid !== sessionId) return;
      const reqId = params.requestId as string | undefined;
      const len = params.encodedDataLength as number | undefined;
      if (reqId && jsReqIds.has(reqId) && typeof len === "number") {
        trackNet.jsBytes += len;
      }
    }),
  ];

  try {
    await Promise.all([
      cdp.send("Page.enable", {}, sessionId),
      cdp.send("Runtime.enable", {}, sessionId),
      cdp.send("Network.enable", {}, sessionId),
      cdp.send("Performance.enable", { timeDomain: "timeTicks" }, sessionId),
      cdp.send("Network.setCacheDisabled", { cacheDisabled: true }, sessionId),
      // Block external network hosts so Chrome benchmarks stay 100% deterministic & local
      cdp.send("Network.setBlockedURLs", {
        urls: [
          "*://fonts.googleapis.com/*",
          "*://fonts.gstatic.com/*",
          "*://*.excalidraw.com/*",
          "*://*.googleapis.com/*",
          "*://*.firebaseio.com/*",
          "*://*.cloudfunctions.net/*",
          "*://*.sentry.io/*",
        ],
      }, sessionId),
    ]);
    const page = new CdpPage(cdp, sessionId, consoleErrors, pageExceptions);
    return await fn(page, trackNet);
  } finally {
    for (const off of unsubs) off();
    await cdp.send("Target.closeTarget", { targetId }).catch(() => {});
    await cdp.send("Target.disposeBrowserContext", { browserContextId }).catch(() => {});
  }
}

async function measureColdLoad(cdp: CdpConnection, url: string, readyExpression: string): Promise<ColdLoadSample> {
  return withFreshPage(cdp, async (page, trackNet) => {
    const loadDone = new Promise<void>(res => {
      const off = cdp.on("Page.loadEventFired", (_params, sid) => {
        if (sid === page.sessionId) {
          off();
          res();
        }
      });
    });

    const navStart = performance.now();
    await cdp.send("Page.navigate", { url }, page.sessionId);
    await Promise.race([loadDone, Bun.sleep(15_000)]);
    await page.waitFor(readyExpression, 15_000);
    // Let React effects & initial paint settle
    await page.evalAsync("await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));");
    const readyMs = performance.now() - navStart;

    const timing = await page.evalJson<{
      domInteractive: number;
      domContentLoaded: number;
      load: number;
      fp: number;
      fcp: number;
    }>(`
      const nav = performance.getEntriesByType('navigation')[0];
      const paints = performance.getEntriesByType('paint');
      const fp = paints.find(p => p.name === 'first-paint')?.startTime ?? 0;
      const fcp = paints.find(p => p.name === 'first-contentful-paint')?.startTime ?? 0;
      return {
        domInteractive: nav ? nav.domInteractive : 0,
        domContentLoaded: nav ? nav.domContentLoadedEventEnd : 0,
        load: nav ? nav.loadEventEnd : 0,
        fp,
        fcp,
      };
    `);

    const m = await page.metrics();
    return {
      domInteractiveMs: round2(timing.domInteractive),
      domContentLoadedMs: round2(timing.domContentLoaded),
      loadMs: round2(timing.load),
      firstPaintMs: round2(timing.fp),
      firstContentfulPaintMs: round2(timing.fcp),
      readyMs: round2(readyMs),
      scriptDurationMs: round2((m.get("ScriptDuration") ?? 0) * 1000),
      taskDurationMs: round2((m.get("TaskDuration") ?? 0) * 1000),
      jsHeapUsedMb: round2((m.get("JSHeapUsedSize") ?? 0) / (1024 * 1024)),
      nodes: m.get("Nodes") ?? 0,
      initialJsRequests: trackNet.jsRequests,
      initialJsBytes: trackNet.jsBytes,
      consoleErrors: [...page.consoleErrors],
      pageExceptions: [...page.pageExceptions],
    };
  });
}

async function measureInteractive(
  cdp: CdpConnection,
  url: string,
  app: AppSpec,
): Promise<InteractiveSample> {
  return withFreshPage(cdp, async page => {
    await cdp.send("Page.navigate", { url }, page.sessionId);
    await page.waitFor(app.readyExpression, 15_000);
    await page.evalAsync("await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));");
    return await app.interactiveWorkload(page, url);
  });
}

const APPS: Record<string, AppSpec> = {
  "shadcn-admin": {
    name: "shadcn-admin",
    repoUrl: "https://github.com/satnaing/shadcn-admin.git",
    dir: join(CACHE_ROOT, "shadcn-admin"),
    buildSubdir: ".",
    outDirName: "dist",
    installCmd: ["bun", "install", "--no-save"],
    buildCmd: ["bunx", "vite", "build"],
    readyExpression: `document.querySelector('#root')?.innerText?.length > 100`,
    async interactiveWorkload(page) {
      const m0 = await page.metrics();
      const t0 = performance.now();
      // Click through real sidebar navigation links across 3 full tours of the SPA
      const routeHrefs = ["/tasks", "/apps", "/chats", "/users", "/settings", "/settings/account", "/"];
      let stepsCompleted = 0;
      for (let round = 0; round < 3; round++) {
        for (const href of routeHrefs) {
          const clicked = await page.evalAsync<boolean>(`
            const a = document.querySelector('a[href="${href}"]')
              || [...document.querySelectorAll('a')].find(el => new URL(el.href, location.origin).pathname === "${href}");
            if (!a) return false;
            a.click();
            await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
            return true;
          `);
          if (clicked) {
            await page.waitFor(`location.pathname === "${href}"`, 5_000).catch(() => {});
            await page.evalAsync("await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));");
            stepsCompleted++;
          }
        }
      }
      const wallMs = performance.now() - t0;
      const m1 = await page.metrics();
      return {
        wallMs: round2(wallMs),
        scriptDurationMs: round2(((m1.get("ScriptDuration") ?? 0) - (m0.get("ScriptDuration") ?? 0)) * 1000),
        taskDurationMs: round2(((m1.get("TaskDuration") ?? 0) - (m0.get("TaskDuration") ?? 0)) * 1000),
        jsHeapUsedMb: round2((m1.get("JSHeapUsedSize") ?? 0) / (1024 * 1024)),
        stepsCompleted,
        consoleErrors: [...page.consoleErrors],
        pageExceptions: [...page.pageExceptions],
      };
    },
  },
  excalidraw: {
    name: "excalidraw",
    repoUrl: "https://github.com/excalidraw/excalidraw.git",
    dir: join(CACHE_ROOT, "excalidraw"),
    buildSubdir: "excalidraw-app",
    outDirName: "build",
    installCmd: ["pnpm", "install", "--frozen-lockfile"],
    buildCmd: ["../node_modules/.bin/vite", "build"],
    buildEnv: { VITE_APP_DISABLE_SENTRY: "true" },
    preBuildHook(appDir) {
      // Prevent vite-plugin-html's lookupFile from walking above the cached repo into $HOME/.env.local
      const envLocal = join(appDir, ".env.local");
      if (!existsSync(envLocal)) writeFileSync(envLocal, "");
    },
    readyExpression: `document.querySelector('canvas.excalidraw__canvas') !== null`,
    async interactiveWorkload(page) {
      const m0 = await page.metrics();
      const t0 = performance.now();
      // Draw 20 shapes across the Excalidraw canvas via real CDP mouse + keyboard events
      const keys = ["2", "3", "4", "5"]; // rectangle, diamond, ellipse, arrow
      let stepsCompleted = 0;
      for (let i = 0; i < 20; i++) {
        const key = keys[i % keys.length]!;
        await page.cdp.send("Input.dispatchKeyEvent", { type: "keyDown", key, text: key }, page.sessionId);
        await page.cdp.send("Input.dispatchKeyEvent", { type: "keyUp", key }, page.sessionId);
        const x1 = 220 + (i % 5) * 180;
        const y1 = 180 + Math.floor(i / 5) * 130;
        const x2 = x1 + 120;
        const y2 = y1 + 80;
        await page.cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", x: x1, y: y1 }, page.sessionId);
        await page.cdp.send("Input.dispatchMouseEvent", { type: "mousePressed", x: x1, y: y1, button: "left", clickCount: 1 }, page.sessionId);
        await page.cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", x: (x1 + x2) / 2, y: (y1 + y2) / 2, buttons: 1 }, page.sessionId);
        await page.cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", x: x2, y: y2, buttons: 1 }, page.sessionId);
        await page.cdp.send("Input.dispatchMouseEvent", { type: "mouseReleased", x: x2, y: y2, button: "left", clickCount: 1 }, page.sessionId);
        stepsCompleted++;
      }
      await page.evalAsync("await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));");
      const wallMs = performance.now() - t0;
      const m1 = await page.metrics();
      return {
        wallMs: round2(wallMs),
        scriptDurationMs: round2(((m1.get("ScriptDuration") ?? 0) - (m0.get("ScriptDuration") ?? 0)) * 1000),
        taskDurationMs: round2(((m1.get("TaskDuration") ?? 0) - (m0.get("TaskDuration") ?? 0)) * 1000),
        jsHeapUsedMb: round2((m1.get("JSHeapUsedSize") ?? 0) / (1024 * 1024)),
        stepsCompleted,
        consoleErrors: [...page.consoleErrors],
        pageExceptions: [...page.pageExceptions],
      };
    },
  },
  drawdb: {
    name: "drawdb",
    repoUrl: "https://github.com/drawdb-io/drawdb.git",
    dir: join(CACHE_ROOT, "drawdb"),
    buildSubdir: ".",
    outDirName: "dist",
    installCmd: ["bun", "install", "--no-save"],
    buildCmd: ["bunx", "vite", "build"],
    readyExpression: `(document.querySelector('#root')?.innerText?.length ?? 0) > 60`,
    async interactiveWorkload(page) {
      const m0 = await page.metrics();
      const t0 = performance.now();
      let stepsCompleted = 0;
      // Navigate to the interactive diagram editor and toggle tabs/modals
      const opened = await page.evalAsync<boolean>(`
        const a = document.querySelector('a[href*="/editor"]')
          || [...document.querySelectorAll('a, button')].find(el => /try it|editor|start/i.test(el.textContent || ''));
        if (!a) return false;
        a.click();
        await new Promise(r => setTimeout(r, 400));
        return true;
      `);
      if (opened) stepsCompleted++;
      await page.waitFor(`document.querySelectorAll('button').length > 5`, 8_000).catch(() => {});
      for (let i = 0; i < 6; i++) {
        const clicked = await page.evalAsync<boolean>(`
          const tabs = [...document.querySelectorAll('[role="tab"], .semi-tabs-tab, nav button')].filter(el => el.offsetParent !== null);
          const target = tabs[${i} % Math.max(1, tabs.length)];
          if (!target) return false;
          target.click();
          await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
          return true;
        `);
        if (clicked) stepsCompleted++;
      }
      const wallMs = performance.now() - t0;
      const m1 = await page.metrics();
      return {
        wallMs: round2(wallMs),
        scriptDurationMs: round2(((m1.get("ScriptDuration") ?? 0) - (m0.get("ScriptDuration") ?? 0)) * 1000),
        taskDurationMs: round2(((m1.get("TaskDuration") ?? 0) - (m0.get("TaskDuration") ?? 0)) * 1000),
        jsHeapUsedMb: round2((m1.get("JSHeapUsedSize") ?? 0) / (1024 * 1024)),
        stepsCompleted,
        consoleErrors: [...page.consoleErrors],
        pageExceptions: [...page.pageExceptions],
      };
    },
  },
  "it-tools": {
    name: "it-tools",
    repoUrl: "https://github.com/CorentinTh/it-tools.git",
    dir: join(CACHE_ROOT, "it-tools"),
    buildSubdir: ".",
    outDirName: "dist",
    installCmd: ["pnpm", "install", "--ignore-workspace", "--frozen-lockfile"],
    buildCmd: ["./node_modules/.bin/vite", "build"],
    buildEnv: { NODE_OPTIONS: "--max_old_space_size=4096" },
    readyExpression: `(document.querySelector('#app')?.innerText?.length ?? 0) > 100`,
    async interactiveWorkload(page) {
      const m0 = await page.metrics();
      const t0 = performance.now();
      const routes = [
        "/token-generator",
        "/hash-text",
        "/uuid-generator",
        "/json-prettify",
        "/base64-string-converter",
        "/jwt-parser",
        "/",
      ];
      let stepsCompleted = 0;
      for (let round = 0; round < 2; round++) {
        for (const href of routes) {
          const clicked = await page.evalAsync<boolean>(`
            const a = document.querySelector('a[href="${href}"]')
              || [...document.querySelectorAll('a')].find(el => new URL(el.href, location.origin).pathname === "${href}");
            if (!a) return false;
            a.click();
            await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
            return true;
          `);
          if (clicked) {
            await page.waitFor(`location.pathname === "${href}"`, 5_000).catch(() => {});
            await page.evalAsync("await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));");
            stepsCompleted++;
          }
        }
      }
      const wallMs = performance.now() - t0;
      const m1 = await page.metrics();
      return {
        wallMs: round2(wallMs),
        scriptDurationMs: round2(((m1.get("ScriptDuration") ?? 0) - (m0.get("ScriptDuration") ?? 0)) * 1000),
        taskDurationMs: round2(((m1.get("TaskDuration") ?? 0) - (m0.get("TaskDuration") ?? 0)) * 1000),
        jsHeapUsedMb: round2((m1.get("JSHeapUsedSize") ?? 0) / (1024 * 1024)),
        stepsCompleted,
        consoleErrors: [...page.consoleErrors],
        pageExceptions: [...page.pageExceptions],
      };
    },
  },
  "mermaid-live-editor": {
    name: "mermaid-live-editor",
    repoUrl: "https://github.com/mermaid-js/mermaid-live-editor.git",
    dir: join(CACHE_ROOT, "mermaid-live-editor"),
    buildSubdir: ".",
    outDirName: "docs",
    installCmd: ["pnpm", "install", "--ignore-workspace", "--frozen-lockfile"],
    buildCmd: ["pnpm", "run", "build"],
    buildEnv: { NODE_OPTIONS: "--max_old_space_size=4096" },
    readyExpression: `(document.body?.innerText?.length ?? 0) > 80 && (document.querySelector('svg') !== null)`,
    async interactiveWorkload(page) {
      const m0 = await page.metrics();
      const t0 = performance.now();
      let stepsCompleted = 0;
      for (let i = 0; i < 6; i++) {
        const clicked = await page.evalAsync<boolean>(`
          const btns = [...document.querySelectorAll('button, [role="tab"]')].filter(el => el.offsetParent !== null && !el.disabled);
          const target = btns[${i + 2} % Math.max(1, btns.length)];
          if (!target) return false;
          target.click();
          await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
          return true;
        `);
        if (clicked) stepsCompleted++;
      }
      const wallMs = performance.now() - t0;
      const m1 = await page.metrics();
      return {
        wallMs: round2(wallMs),
        scriptDurationMs: round2(((m1.get("ScriptDuration") ?? 0) - (m0.get("ScriptDuration") ?? 0)) * 1000),
        taskDurationMs: round2(((m1.get("TaskDuration") ?? 0) - (m0.get("TaskDuration") ?? 0)) * 1000),
        jsHeapUsedMb: round2((m1.get("JSHeapUsedSize") ?? 0) / (1024 * 1024)),
        stepsCompleted,
        consoleErrors: [...page.consoleErrors],
        pageExceptions: [...page.pageExceptions],
      };
    },
  },
};

function ensureAppPrepared(app: AppSpec): void {
  mkdirSync(CACHE_ROOT, { recursive: true });
  if (!existsSync(app.dir)) {
    console.log(`[setup] cloning ${app.name} into ${app.dir}...`);
    runCmd(["git", "clone", "--depth", "1", app.repoUrl, app.dir], CACHE_ROOT);
  }
  if (!existsSync(join(app.dir, "node_modules"))) {
    console.log(`[setup] installing dependencies for ${app.name}...`);
    runCmd(app.installCmd, app.dir);
  }
  app.preBuildHook?.(app.dir);
}

function compileWithAlloyc(inDir: string, outDir: string, target: string): AlloycSummary {
  rmSync(outDir, { recursive: true, force: true });
  cpSync(inDir, outDir, { recursive: true });
  const res = runCmd(
    [ALLOYC_BIN, outDir, "-o", outDir, "--target", target, "--no-sourcemap", "--json"],
    REPO_ROOT,
  );
  const report = JSON.parse(res.stderr) as {
    total_ms: number;
    chunks_compiled: number;
    adapter_sites: number;
    const_fold_sites: number;
    deleted_library_statements: number;
    erased_packages: string[];
    chunks: Array<{ file: string; diagnostics?: Array<{ kind: string; code: string; message: string }> }>;
  };
  const warnings = report.chunks.flatMap(c =>
    (c.diagnostics ?? []).filter(d => d.kind !== "compiled").map(d => `${c.file}: [${d.code}] ${d.message}`),
  );
  return {
    compileMs: round2(report.total_ms),
    chunksCompiled: report.chunks_compiled,
    adapterSites: report.adapter_sites,
    constFoldSites: report.const_fold_sites,
    deletedLibraryStatements: report.deleted_library_statements,
    erasedPackages: report.erased_packages ?? [],
    warningCount: warnings.length,
    sampleWarnings: warnings.slice(0, 8),
  };
}

function summarizeCold(samples: readonly ColdLoadSample[]) {
  return {
    runs: samples.length,
    fcpMs: summarize(samples.map(s => s.firstContentfulPaintMs)),
    domInteractiveMs: summarize(samples.map(s => s.domInteractiveMs)),
    domContentLoadedMs: summarize(samples.map(s => s.domContentLoadedMs)),
    loadMs: summarize(samples.map(s => s.loadMs)),
    readyMs: summarize(samples.map(s => s.readyMs)),
    scriptDurationMs: summarize(samples.map(s => s.scriptDurationMs)),
    taskDurationMs: summarize(samples.map(s => s.taskDurationMs)),
    jsHeapUsedMb: summarize(samples.map(s => s.jsHeapUsedMb)),
    nodes: samples[0]?.nodes ?? 0,
    initialJsRequests: samples[0]?.initialJsRequests ?? 0,
    initialJsBytes: samples[0]?.initialJsBytes ?? 0,
    consoleErrors: samples.reduce((a, s) => a + s.consoleErrors.length, 0),
    pageExceptions: samples.reduce((a, s) => a + s.pageExceptions.length, 0),
  };
}

function summarizeInteractive(samples: readonly InteractiveSample[]) {
  return {
    runs: samples.length,
    wallMs: summarize(samples.map(s => s.wallMs)),
    scriptDurationMs: summarize(samples.map(s => s.scriptDurationMs)),
    taskDurationMs: summarize(samples.map(s => s.taskDurationMs)),
    jsHeapUsedMb: summarize(samples.map(s => s.jsHeapUsedMb)),
    stepsCompleted: samples[0]?.stepsCompleted ?? 0,
    consoleErrors: samples.reduce((a, s) => a + s.consoleErrors.length, 0),
    pageExceptions: samples.reduce((a, s) => a + s.pageExceptions.length, 0),
  };
}

async function main() {
  const opts = parseCli(process.argv.slice(2));
  if (!existsSync(ALLOYC_BIN)) {
    throw new Error(`Missing release binary ${ALLOYC_BIN}. Build with: cargo gc build --release -p alloyc-cli -p alloyc-napi`);
  }

  let gitSha = process.env.ALLOYKIT_GIT_SHA ?? "unknown";
  try {
    gitSha = runCmd(["git", "rev-parse", "--short", "HEAD"], REPO_ROOT).stdout.trim();
  } catch {
    // Allow running inside synced remote workspaces without `.git` (e.g. cloudbuild).
  }
  const alloycVersion = runCmd([ALLOYC_BIN, "--version"], REPO_ROOT).stdout.trim();
  const chrome = opts.noBrowser ? null : await launchChrome();

  const existingApps: Record<string, unknown> = existsSync(RESULTS_PATH)
    ? ((JSON.parse(readFileSync(RESULTS_PATH, "utf8")) as { apps?: Record<string, unknown> }).apps ?? {})
    : {};
  const results: Record<string, unknown> = {
    timestamp: new Date().toISOString(),
    gitSha,
    alloycVersion,
    target: opts.target,
    runs: opts.runs,
    warmup: opts.warmup,
    apps: { ...existingApps } as Record<string, unknown>,
  };

  try {
    for (const appName of opts.apps) {
      const app = APPS[appName];
      if (!app) throw new Error(`Unknown app '${appName}'. Known: ${Object.keys(APPS).join(", ")}`);
      console.log(`\n==================== ${app.name} ====================`);
      ensureAppPrepared(app);

      const buildCwd = join(app.dir, app.buildSubdir);
      const rawOutDir = join(buildCwd, app.outDirName);
      const baselineDir = join(buildCwd, `${app.outDirName}-baseline`);
      const alloycDir = join(buildCwd, `${app.outDirName}-alloyc`);

      let viteBuildMs = 0;
      if (!opts.skipBuild || !existsSync(baselineDir)) {
        console.log(`[build] running baseline Vite production build for ${app.name}...`);
        const b = runCmd(app.buildCmd, buildCwd, app.buildEnv);
        viteBuildMs = round2(b.ms);
        rmSync(baselineDir, { recursive: true, force: true });
        cpSync(rawOutDir, baselineDir, { recursive: true });
      }

      console.log(`[alloyc] compiling all JS chunks (${opts.target})...`);
      const alloycSummary = compileWithAlloyc(baselineDir, alloycDir, opts.target);

      const baseBundle = measureBundleStats(baselineDir);
      const optBundle = measureBundleStats(alloycDir);

      console.log(`  Bundle JS files:   ${baseBundle.jsFiles} chunks (alloyc compiled ${alloycSummary.chunksCompiled} in ${alloycSummary.compileMs}ms)`);
      console.log(`  Raw JS bytes:      ${baseBundle.rawBytes.toLocaleString()} -> ${optBundle.rawBytes.toLocaleString()} (${pctDelta(baseBundle.rawBytes, optBundle.rawBytes)})`);
      console.log(`  Gzip JS bytes:     ${baseBundle.gzipBytes.toLocaleString()} -> ${optBundle.gzipBytes.toLocaleString()} (${pctDelta(baseBundle.gzipBytes, optBundle.gzipBytes)})`);
      console.log(`  Brotli JS bytes:   ${baseBundle.brotliBytes.toLocaleString()} -> ${optBundle.brotliBytes.toLocaleString()} (${pctDelta(baseBundle.brotliBytes, optBundle.brotliBytes)})`);
      console.log(`  Alloyc transforms: adapter_sites=${alloycSummary.adapterSites}, const_fold_sites=${alloycSummary.constFoldSites}, erased=[${alloycSummary.erasedPackages.join(", ")}]`);

      let browserReport: Record<string, unknown> | null = null;
      if (chrome) {
        const baseSrv = startStaticServer(baselineDir);
        const optSrv = startStaticServer(alloycDir);
        try {
          console.log(`[chrome] running ${opts.warmup} warmup + ${opts.runs} interleaved A/B cold loads...`);
          for (let w = 0; w < opts.warmup; w++) {
            await measureColdLoad(chrome.cdp, baseSrv.url, app.readyExpression);
            await measureColdLoad(chrome.cdp, optSrv.url, app.readyExpression);
          }

          const baseCold: ColdLoadSample[] = [];
          const optCold: ColdLoadSample[] = [];
          for (let i = 0; i < opts.runs; i++) {
            // Interleave A/B vs B/A every other iteration to cancel CPU/thermal drift
            if (i % 2 === 0) {
              baseCold.push(await measureColdLoad(chrome.cdp, baseSrv.url, app.readyExpression));
              optCold.push(await measureColdLoad(chrome.cdp, optSrv.url, app.readyExpression));
            } else {
              optCold.push(await measureColdLoad(chrome.cdp, optSrv.url, app.readyExpression));
              baseCold.push(await measureColdLoad(chrome.cdp, baseSrv.url, app.readyExpression));
            }
          }

          const interactiveRuns = Math.max(3, Math.min(5, opts.runs));
          console.log(`[chrome] running ${interactiveRuns} interleaved interactive workload sessions...`);
          const baseInter: InteractiveSample[] = [];
          const optInter: InteractiveSample[] = [];
          for (let i = 0; i < interactiveRuns; i++) {
            if (i % 2 === 0) {
              baseInter.push(await measureInteractive(chrome.cdp, baseSrv.url, app));
              optInter.push(await measureInteractive(chrome.cdp, optSrv.url, app));
            } else {
              optInter.push(await measureInteractive(chrome.cdp, optSrv.url, app));
              baseInter.push(await measureInteractive(chrome.cdp, baseSrv.url, app));
            }
          }

          const bc = summarizeCold(baseCold);
          const oc = summarizeCold(optCold);
          const bi = summarizeInteractive(baseInter);
          const oi = summarizeInteractive(optInter);

          console.log(`  Cold Load (median of ${opts.runs} fresh Chrome contexts):`);
          console.log(`    Initial JS wire: ${bc.initialJsBytes.toLocaleString()} -> ${oc.initialJsBytes.toLocaleString()} bytes (${pctDelta(bc.initialJsBytes, oc.initialJsBytes)}, ${bc.initialJsRequests} reqs)`);
          console.log(`    FCP:             ${bc.fcpMs.median} ms -> ${oc.fcpMs.median} ms (${pctDelta(bc.fcpMs.median, oc.fcpMs.median)})`);
          console.log(`    DOMContentLoaded:${bc.domContentLoadedMs.median} ms -> ${oc.domContentLoadedMs.median} ms (${pctDelta(bc.domContentLoadedMs.median, oc.domContentLoadedMs.median)})`);
          console.log(`    App Ready:       ${bc.readyMs.median} ms -> ${oc.readyMs.median} ms (${pctDelta(bc.readyMs.median, oc.readyMs.median)})`);
          console.log(`    ScriptDuration:  ${bc.scriptDurationMs.median} ms -> ${oc.scriptDurationMs.median} ms (${pctDelta(bc.scriptDurationMs.median, oc.scriptDurationMs.median)})`);
          console.log(`    TaskDuration:    ${bc.taskDurationMs.median} ms -> ${oc.taskDurationMs.median} ms (${pctDelta(bc.taskDurationMs.median, oc.taskDurationMs.median)})`);
          console.log(`    JSHeapUsed:      ${bc.jsHeapUsedMb.median} MB -> ${oc.jsHeapUsedMb.median} MB (${pctDelta(bc.jsHeapUsedMb.median, oc.jsHeapUsedMb.median)})`);
          console.log(`    Parity:          base(errs=${bc.consoleErrors}, exc=${bc.pageExceptions}, nodes=${bc.nodes}) | alloyc(errs=${oc.consoleErrors}, exc=${oc.pageExceptions}, nodes=${oc.nodes})`);
          console.log(`  Interactive Workload (median of ${interactiveRuns} sessions, ${bi.stepsCompleted} steps):`);
          console.log(`    Wall time:       ${bi.wallMs.median} ms -> ${oi.wallMs.median} ms (${pctDelta(bi.wallMs.median, oi.wallMs.median)})`);
          console.log(`    ScriptDuration:  ${bi.scriptDurationMs.median} ms -> ${oi.scriptDurationMs.median} ms (${pctDelta(bi.scriptDurationMs.median, oi.scriptDurationMs.median)})`);
          console.log(`    TaskDuration:    ${bi.taskDurationMs.median} ms -> ${oi.taskDurationMs.median} ms (${pctDelta(bi.taskDurationMs.median, oi.taskDurationMs.median)})`);
          console.log(`    JSHeapUsed:      ${bi.jsHeapUsedMb.median} MB -> ${oi.jsHeapUsedMb.median} MB (${pctDelta(bi.jsHeapUsedMb.median, oi.jsHeapUsedMb.median)})`);

          browserReport = {
            coldLoad: { baseline: bc, alloyc: oc },
            interactive: { baseline: bi, alloyc: oi },
          };
        } finally {
          baseSrv.stop();
          optSrv.stop();
        }
      }

      (results.apps as Record<string, unknown>)[app.name] = {
        viteBuildMs,
        bundle: { baseline: baseBundle, alloyc: optBundle },
        alloyc: alloycSummary,
        browser: browserReport,
      };
    }
  } finally {
    if (chrome) await chrome.close();
  }

  mkdirSync(join(REPO_ROOT, "bench", "results"), { recursive: true });
  writeFileSync(RESULTS_PATH, JSON.stringify(results, null, 2) + "\n");
  console.log(`\nSaved benchmark report -> ${RESULTS_PATH}`);
}

main().catch(err => {
  console.error(err);
  process.exit(1);
});
