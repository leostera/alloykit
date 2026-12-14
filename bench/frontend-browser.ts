#!/usr/bin/env bun
/**
 * Local Chromium measurements of pinned production SPA builds. Every attempt
 * writes its own browser.json under bench/results/runs/. The historical
 * bench/results/frontend-browser.json is neither read nor updated.
 *
 *   bun bench/frontend-browser.ts --app shadcn-admin --runs 10
 *   bun bench/frontend-browser.ts --app shadcn-admin --skip-build
 *   bun bench/frontend-browser.ts --no-browser  # sizes only, no browser claim
 */

import { brotliCompressSync, constants as zlibConstants, gzipSync } from "node:zlib";
import { cpSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { cpus, release, tmpdir } from "node:os";
import { extname, join, resolve } from "node:path";
import { sha256 } from "./apps/bundle.ts";
import { orderFor, paired, type Variant } from "./apps/statistics.ts";
import {
  BROWSER_FIXTURES, browserRunWriter, hashDirectory, prepareBrowserBuild, runCmd, type BrowserBuildSpec,
} from "./apps/browser.ts";

const OPTIMIZE = "balanced";
const REPO_ROOT = resolve(import.meta.dir, "..");
const CACHE_ROOT = join(REPO_ROOT, ".cache", "bench-browser");
const ALLOYC_BIN = resolve(process.env.ALLOYC_BIN || join(REPO_ROOT, "target", "release", "alloyc"));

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

export function parseCli(argv: readonly string[]): CliOptions {
  let apps = Object.keys(BROWSER_FIXTURES);
  let runs = 10;
  let warmup = 2;
  let skipBuild = false;
  let noBrowser = false;
  let target = "google-chromium-v8";
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    const value = () => {
      const next = argv[++i]?.trim();
      if (!next || next.startsWith("--")) throw new Error(`Missing value for ${arg}`);
      return next;
    };
    if (arg === "--app") apps = value().split(",").map(s => s.trim());
    else if (arg === "--runs") runs = Number(value());
    else if (arg === "--warmup") warmup = Number(value());
    else if (arg === "--skip-build") skipBuild = true;
    else if (arg === "--no-browser") noBrowser = true;
    else if (arg === "--target") target = value();
    else if (arg === "--help") {
      console.log(`Usage: bun bench/frontend-browser.ts [--app ${apps.join(",")}] [--runs 10] [--warmup 2] [--skip-build] [--no-browser] [--target google-chromium-v8]`);
      process.exit(0);
    } else throw new Error(`Unknown flag ${arg}`);
  }
  if (apps.some(id => !Object.hasOwn(BROWSER_FIXTURES, id)) || new Set(apps).size !== apps.length) {
    throw new Error(`Unknown, missing or duplicate browser fixture in ${apps.join(",")}`);
  }
  if (!Number.isSafeInteger(runs) || runs < 1 || !Number.isSafeInteger(warmup) || warmup < 0) {
    throw new Error("--runs must be a positive integer and --warmup a nonnegative integer");
  }
  return { apps, runs, warmup, skipBuild, noBrowser, target };
}

interface AppSpec extends BrowserBuildSpec {
  readonly readyExpression: string;
  readonly interactiveWorkload: (page: CdpPage) => Promise<string[]>;
  readonly verifiedActions: boolean;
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
  readonly actions: readonly string[];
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
  if (values.length === 0 || !values.every(Number.isFinite)) throw new Error("Missing or non-finite browser samples");
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  const median = sorted.length % 2 === 1 ? sorted[mid]! : (sorted[mid - 1]! + sorted[mid]!) / 2;
  const mean = sorted.reduce((a, b) => a + b, 0) / sorted.length;
  const p95 = sorted[Math.ceil(sorted.length * 0.95) - 1]!;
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
  if (!files.length || !existsSync(join(dir, "index.html"))) throw new Error("Incomplete SPA output");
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
    ws.addEventListener("close", () => {
      for (const entry of this.pending.values()) entry.reject(new Error("Chrome disconnected"));
      this.pending.clear();
    });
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
    if (this.ws.readyState !== WebSocket.OPEN) return Promise.reject(new Error("Chrome disconnected"));
    const id = this.nextId++;
    const payload: Record<string, unknown> = { id, method, params };
    if (sessionId) payload.sessionId = sessionId;
    let timer: ReturnType<typeof setTimeout>;
    return new Promise<T>((res, rej) => {
      timer = setTimeout(() => rej(new Error(`Timed out sending ${method}`)), 30_000);
      this.pending.set(id, { resolve: v => res(v as T), reject: rej });
      this.ws.send(JSON.stringify(payload));
    }).finally(() => {
      this.pending.delete(id);
      clearTimeout(timer);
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
    if (typeof raw !== "string") throw new Error("Missing CDP result");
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
    for (const key of ["ScriptDuration", "TaskDuration", "JSHeapUsedSize", "Nodes"]) {
      if (!Number.isFinite(map.get(key))) throw new Error(`Missing Chrome metric ${key}`);
    }
    return map;
  }

  async waitFor(predicateJs: string, timeoutMs = 15_000): Promise<void> {
    await this.evalAsync(`
      const start = performance.now();
      while (!(${predicateJs})) {
        if (performance.now() - start > ${timeoutMs}) throw new Error(${JSON.stringify("Timed out waiting for " + predicateJs)});
        await new Promise(requestAnimationFrame);
      }
    `);
  }

  // One click, then observe a state transition. Waiting cannot repeat a click or
  // count a pre-existing state. Record the observed label, route and outcome.
  async clickAndObserve(selector: string, label: string, outcome: string): Promise<string> {
    return this.evalAsync<string>(`
      const text = el => (el.getAttribute("aria-label") || el.innerText || el.title || "").trim().replace(/\\s+/g, " ");
      const visible = selector => [...document.querySelectorAll(selector)].filter(el =>
        el.getClientRects().length && getComputedStyle(el).visibility !== "hidden" && !el.disabled);
      const find = (selector, label) => visible(selector).find(el => text(el) === label);
      const observe = () => (${outcome});
      const label = ${JSON.stringify(label)};
      const target = find(${JSON.stringify(selector)}, label);
      if (!target || observe()) throw new Error("Missing or redundant action " + label);
      const observedLabel = text(target);
      target.click();
      const start = performance.now();
      let result;
      while (!(result = observe())) {
        if (performance.now() - start > 8000) throw new Error("No observed transition after " + label);
        await new Promise(requestAnimationFrame);
      }
      const path = location.pathname.replace(/^\\/editor\\/diagrams\\/[0-9a-f-]+$/, "/editor/diagrams/:id");
      return observedLabel + " → " + path + " " + result;
    `);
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
    // drawDB loads live popularity counters and tweet embeds. Feed fixed local
    // responses on both sides so neither run waits on those third parties.
    cdp.on("Fetch.requestPaused", (params, sid) => {
      if (sid !== sessionId) return;
      const url = (params.request as { url: string }).url;
      const json = url.startsWith("https://api.github-star-counter.workers.dev/")
        ? { stars: 18000, forks: 1200 } : { data: null };
      void cdp.send("Fetch.fulfillRequest", {
        requestId: params.requestId, responseCode: 200,
        responseHeaders: [
          { name: "Content-Type", value: "application/json" },
          { name: "Access-Control-Allow-Origin", value: "*" },
        ],
        body: Buffer.from(JSON.stringify(json)).toString("base64"),
      }, sessionId).catch(error => consoleErrors.push(String(error)));
    }),
    cdp.on("Runtime.consoleAPICalled", (params, sid) => {
      if (sid !== sessionId) return;
      if (params.type === "error") {
        const args = (params.args as Array<{ value?: unknown; description?: string }> | undefined) ?? [];
        const msg = args.map(a => a.description ?? String(a.value ?? "")).join(" ");
        consoleErrors.push(msg);
      }
    }),
    cdp.on("Runtime.exceptionThrown", (params, sid) => {
      if (sid !== sessionId) return;
      const details = params.exceptionDetails as { text?: string; exception?: { description?: string } } | undefined;
      pageExceptions.push(details?.exception?.description ?? details?.text ?? "uncaught exception");
    }),
    cdp.on("Network.responseReceived", (params, sid) => {
      if (sid !== sessionId) return;
      const resp = params.response as { url?: string; mimeType?: string; status?: number } | undefined;
      if (resp?.url?.startsWith("http://127.0.0.1:") && (resp.status ?? 0) >= 400 && params.type === "Script") {
        consoleErrors.push(`Local script ${new URL(resp.url).pathname} failed with HTTP ${resp.status}`);
      }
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
      cdp.send("Emulation.setLocaleOverride", { locale: "en_US" }, sessionId),
      cdp.send("Runtime.enable", {}, sessionId),
      cdp.send("Network.enable", {}, sessionId),
      cdp.send("Performance.enable", { timeDomain: "timeTicks" }, sessionId),
      cdp.send("Network.setCacheDisabled", { cacheDisabled: true }, sessionId),
      cdp.send("Fetch.enable", { patterns: [
        { urlPattern: "https://api.github-star-counter.workers.dev/user/drawdb-io" },
        { urlPattern: "https://react-tweet.vercel.app/api/tweet/*" },
      ] }, sessionId),
      cdp.send("Network.setBlockedURLs", {
        urls: [
          "*://*/_vercel/insights/*",
          "*://va.vercel-scripts.com/*",
          "*://cdn.jsdelivr.net/*",
          "*://cdnjs.cloudflare.com/*",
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
    const timeout = AbortSignal.timeout(15_000);
    await Promise.race([loadDone, new Promise<never>((_, reject) => {
      timeout.addEventListener("abort", () => reject(new Error("Timed out loading page")), { once: true });
    })]);
    await page.waitFor(readyExpression, 15_000);
    // Let React effects & initial paint settle
    await page.evalAsync("await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));");
    const readyMs = performance.now() - navStart;
    const initialJsRequests = trackNet.jsRequests;
    const initialJsBytes = trackNet.jsBytes;

    await page.waitFor(`performance.getEntriesByName("first-contentful-paint").length > 0`, 3_000);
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
      domInteractiveMs: timing.domInteractive,
      domContentLoadedMs: timing.domContentLoaded,
      loadMs: timing.load,
      firstPaintMs: timing.fp,
      firstContentfulPaintMs: timing.fcp,
      readyMs,
      scriptDurationMs: m.get("ScriptDuration")! * 1000,
      taskDurationMs: m.get("TaskDuration")! * 1000,
      jsHeapUsedMb: m.get("JSHeapUsedSize")! / (1024 * 1024),
      nodes: m.get("Nodes")!,
      initialJsRequests,
      initialJsBytes,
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
    const before = await page.metrics();
    const start = performance.now();
    const actions = await app.interactiveWorkload(page);
    const wallMs = performance.now() - start;
    const after = await page.metrics();
    return {
      wallMs, actions, stepsCompleted: actions.length,
      scriptDurationMs: (after.get("ScriptDuration")! - before.get("ScriptDuration")!) * 1000,
      taskDurationMs: (after.get("TaskDuration")! - before.get("TaskDuration")!) * 1000,
      jsHeapUsedMb: after.get("JSHeapUsedSize")! / (1024 * 1024),
      consoleErrors: [...page.consoleErrors],
      pageExceptions: [...page.pageExceptions],
    };
  });
}

const APPS: Record<string, AppSpec> = {
  "shadcn-admin": {
    name: "shadcn-admin",
    verifiedActions: true,
    buildSubdir: ".",
    outDirName: "dist",
    buildCmd: ["./node_modules/.bin/vite", "build"],
    readyExpression: `document.querySelector('#root')?.innerText?.length > 100`,
    async interactiveWorkload(page) {
      const routes = [
        ["/tasks", "Tasks", "Tasks"], ["/apps", "Apps", "App Integrations"],
        ["/chats", "Chats 3", "Inbox"], ["/users", "Users", "User List"],
        ["/settings", "Profile", "Profile"], ["/settings/account", "Account", "Account"],
        ["/", "Dashboard", "Dashboard"],
      ] as const;
      const actions: string[] = [];
      for (let round = 0; round < 3; round++) {
        for (const [href, label, heading] of routes) {
          if (href === "/settings" && !await page.evalAsync<boolean>(`return !!document.querySelector('a[href="/settings"]');`)) {
            actions.push(await page.clickAndObserve("button", "Settings",
              `find('a[href="/settings"]', "Profile") && "Profile link visible"`));
          }
          actions.push(await page.clickAndObserve(`a[href="${href}"]`, label,
            `location.pathname === "${href}" && find("main :is(h1,h2,h3,h4)", "${heading}") && "${heading}"`));
        }
      }
      return actions;
    },
  },
  excalidraw: {
    name: "excalidraw",
    verifiedActions: false,
    buildSubdir: "excalidraw-app",
    outDirName: "build",
    buildCmd: ["../node_modules/.bin/vite", "build"],
    buildEnv: { VITE_APP_DISABLE_SENTRY: "true" },
    preBuildHook(appDir) {
      // Prevent vite-plugin-html's lookupFile from walking above the cached repo into $HOME/.env.local
      const envLocal = join(appDir, ".env.local");
      if (!existsSync(envLocal)) writeFileSync(envLocal, "");
    },
    readyExpression: `document.querySelector('canvas.excalidraw__canvas') !== null`,
    async interactiveWorkload(page) {
      // Draw 20 shapes across the Excalidraw canvas via real CDP mouse + keyboard events
      const shapes = ["rectangle", "diamond", "ellipse", "arrow"];
      const actions: string[] = [];
      for (let i = 0; i < 20; i++) {
        const index = i % shapes.length;
        const key = String(index + 2);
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
        actions.push(shapes[index]!);
      }
      await page.evalAsync("await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));");
      return actions;
    },
  },
  drawdb: {
    name: "drawdb",
    verifiedActions: true,
    buildSubdir: ".",
    outDirName: "dist",
    buildCmd: ["./node_modules/.bin/vite", "build"],
    readyExpression: `(document.querySelector('#root')?.innerText?.length ?? 0) > 60`,
    async interactiveWorkload(page) {
      const actions: string[] = [];
      const dialog = '[role="dialog"] button';
      actions.push(await page.clickAndObserve('a[href="/editor"]', "Try it for yourself",
        `location.pathname === "/editor" && find('${dialog}', "PostgreSQL") && "Choose a database"`));
      actions.push(await page.clickAndObserve(dialog, "PostgreSQL",
        `find('${dialog}', "Continue") && "Continue enabled"`));
      actions.push(await page.clickAndObserve(dialog, "Continue",
        `find('${dialog}', "Create") && document.body.innerText.includes("Blank canvas") && "Blank canvas"`));
      const selected = '[role="tab"][aria-selected="true"]';
      actions.push(await page.clickAndObserve(dialog, "Create",
        `!visible('[role="dialog"]').length && find('${selected}', "Tables (0)") && "Tables (0)"`));
      for (const [tab, empty] of [["Views (0)", "No views"], ["Tables (0)", "No tables"]] as const) {
        actions.push(await page.clickAndObserve('[role="tab"]', tab,
          `find('${selected}', "${tab}") && visible('[role="tabpanel"]').some(el => text(el).includes("${empty}")) && "${empty}"`));
      }
      actions.push(await page.clickAndObserve('[role="tabpanel"] button', "Add table",
        `location.pathname.startsWith("/editor/diagrams/") && find('${selected}', "Tables (1)") && "Tables (1)"`));
      return actions;
    },
  },
  "it-tools": {
    name: "it-tools",
    verifiedActions: false,
    buildSubdir: ".",
    outDirName: "dist",
    buildCmd: ["./node_modules/.bin/vite", "build"],
    buildEnv: { NODE_OPTIONS: "--max_old_space_size=4096" },
    readyExpression: `(document.querySelector('#app')?.innerText?.length ?? 0) > 100`,
    async interactiveWorkload(page) {
      const routes = [
        "/token-generator",
        "/hash-text",
        "/uuid-generator",
        "/json-prettify",
        "/base64-string-converter",
        "/jwt-parser",
        "/",
      ];
      const actions: string[] = [];
      for (let round = 0; round < 2; round++) {
        for (const href of routes) {
          const clicked = await page.evalAsync<boolean>(`
            if (location.pathname === "${href}") return false;
            const a = document.querySelector('a[href="${href}"]')
              || [...document.querySelectorAll('a')].find(el => new URL(el.href, location.origin).pathname === "${href}");
            if (!a) return false;
            a.click();
            return true;
          `);
          if (!clicked) throw new Error(`Missing navigation link ${href}`);
          await page.waitFor(`location.pathname === "${href}"`, 5_000);
          actions.push(href);
        }
      }
      return actions;
    },
  },
  "mermaid-live-editor": {
    name: "mermaid-live-editor",
    verifiedActions: false,
    buildSubdir: ".",
    outDirName: "docs",
    buildCmd: ["pnpm", "run", "build"],
    buildEnv: { NODE_OPTIONS: "--max_old_space_size=4096" },
    readyExpression: `document.querySelector("#view svg[aria-roledescription]") !== null`,
    async interactiveWorkload(page) {
      const actions: string[] = [];
      // Exercise sample diagrams instead of clicking whichever six buttons
      // happen to be visible. Each step must render the chosen diagram type.
      for (let i = 0; i < 2; i++) {
        for (const name of ["Sequence", "Class", "Flowchart"]) {
          const type = name.toLowerCase();
          actions.push(await page.clickAndObserve("button", name,
            `visible('#view svg[aria-roledescription^="${type}" i]').length && "${type} rendered"`));
        }
      }
      return actions;
    },
  },
};

function compileWithAlloyc(inDir: string, outDir: string, target: string): AlloycSummary {
  cpSync(inDir, outDir, { recursive: true });
  const res = runCmd(
    [ALLOYC_BIN, outDir, "-o", outDir, "--target", target, "--optimize", OPTIMIZE, "--no-sourcemap", "--json"],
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
  if (!Number.isFinite(report.total_ms) || !report.chunks_compiled || report.chunks.length !== report.chunks_compiled) {
    throw new Error("Incomplete compiler directory report");
  }
  const warnings = report.chunks.flatMap(c =>
    (c.diagnostics ?? []).filter(d => d.kind !== "compiled").map(d => `${c.file}: [${d.code}] ${d.message}`),
  );
  return {
    compileMs: report.total_ms,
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
    nodes: summarize(samples.map(s => s.nodes)),
    initialJsRequests: summarize(samples.map(s => s.initialJsRequests)),
    initialJsBytes: summarize(samples.map(s => s.initialJsBytes)),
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
    stepsCompleted: summarize(samples.map(s => s.stepsCompleted)),
    consoleErrors: samples.reduce((a, s) => a + s.consoleErrors.length, 0),
    pageExceptions: samples.reduce((a, s) => a + s.pageExceptions.length, 0),
  };
}

type PageSample = ColdLoadSample | InteractiveSample;
type Observation = {
  phase: "warmup" | "coldLoad" | "interactive";
  block: number;
  variant: Variant;
  sample: PageSample;
};

export function checkBrowserSample(sample: PageSample) {
  if (sample.pageExceptions.length || sample.consoleErrors.length) throw new Error("Browser errors during workload");
  for (const [name, value] of Object.entries(sample)) {
    if (Array.isArray(value)) continue;
    if (!Number.isFinite(value) || value < 0) throw new Error(`Invalid measurement ${name}`);
  }
  if (!(sample.jsHeapUsedMb > 0)) throw new Error("Missing JS heap measurement");
  if ("readyMs" in sample) {
    if (![sample.readyMs, sample.firstContentfulPaintMs, sample.nodes, sample.initialJsBytes,
          sample.initialJsRequests, sample.loadMs, sample.firstPaintMs, sample.domContentLoadedMs,
          sample.domInteractiveMs].every(v => v > 0)) throw new Error("Incomplete cold load");
  } else if (!sample.stepsCompleted || sample.stepsCompleted !== sample.actions.length || !(sample.wallMs > 0)) {
    throw new Error("Incomplete interactive workload");
  }
}

export function interactiveSummary(app: string, samples: Record<Variant, InteractiveSample[]>) {
  if (!APPS[app]?.verifiedActions) {
    return { status: "exploratory-smoke-only", summary: null, pairedMs: null };
  }
  if (!samples.original.length || samples.original.length !== samples.compiled.length) {
    throw new Error("Incomplete action pairs");
  }
  for (const [i, original] of samples.original.entries()) {
    const compiled = samples.compiled[i]!;
    checkBrowserSample(original);
    checkBrowserSample(compiled);
    if (JSON.stringify(original.actions) !== JSON.stringify(compiled.actions)) {
      throw new Error("Original and compiled pages completed different actions");
    }
  }
  return {
    status: "observed-transitions",
    summary: { original: summarizeInteractive(samples.original), compiled: summarizeInteractive(samples.compiled) },
    pairedMs: paired(samples.original.map(x => x.wallMs), samples.compiled.map(x => x.wallMs)),
  };
}

async function measureBrowser(
  cdp: CdpConnection, app: AppSpec, opts: CliOptions, original: string, compiled: string,
  raw: Observation[], save: () => void,
) {
  const base = startStaticServer(original);
  const opt = startStaticServer(compiled);
  const urls = { original: base.url, compiled: opt.url };
  const index = opts.apps.indexOf(app.name);
  async function collect<T extends PageSample>(
    phase: Observation["phase"], count: number, sample: (url: string) => Promise<T>,
  ) {
    const results: Record<Variant, T[]> = { original: [], compiled: [] };
    for (let block = 0; block < count; block++) {
      for (const variant of orderFor(block, index)) {
        const value = await sample(urls[variant]);
        raw.push({ phase, block, variant, sample: value });
        save();
        checkBrowserSample(value);
        results[variant].push(value);
      }
    }
    return results;
  }
  try {
    await collect("warmup", opts.warmup, url => measureColdLoad(cdp, url, app.readyExpression));
    const cold = await collect("coldLoad", opts.runs, url => measureColdLoad(cdp, url, app.readyExpression));
    const ui = interactiveSummary(app.name, await collect("interactive", opts.runs, url => measureInteractive(cdp, url, app)));
    return {
      coldLoad: { original: summarizeCold(cold.original), compiled: summarizeCold(cold.compiled) },
      interactiveStatus: ui.status,
      interactive: ui.summary,
      paired: {
        readyMs: paired(cold.original.map(x => x.readyMs), cold.compiled.map(x => x.readyMs)),
        jsHeapUsedMb: paired(cold.original.map(x => x.jsHeapUsedMb), cold.compiled.map(x => x.jsHeapUsedMb)),
        initialJsBytes: paired(cold.original.map(x => x.initialJsBytes), cold.compiled.map(x => x.initialJsBytes)),
        interactiveMs: ui.pairedMs,
      },
    };
  } finally {
    base.stop();
    opt.stop();
  }
}

interface BrowserAttempt {
  status: "pending" | "running" | "passed" | "failed" | "blocked";
  pin: typeof BROWSER_FIXTURES[string];
  raw: Observation[];
  error?: string;
  build?: ReturnType<typeof prepareBrowserBuild>["build"];
  viteBuildMs?: number | null;
  bundle?: Partial<Record<Variant, BundleStats & { sha256: string }>>;
  alloyc?: AlloycSummary;
  browser?: Awaited<ReturnType<typeof measureBrowser>> | null;
}

async function runApp(
  row: BrowserAttempt, app: AppSpec, opts: CliOptions, cdp: CdpConnection | undefined, save: () => void,
) {
  console.log(`[browser] ${app.name} @ ${row.pin.commit}`);
  const { baselineDir, build, viteBuildMs, baselineSha256 } = prepareBrowserBuild(app, CACHE_ROOT, opts.skipBuild);
  row.build = build;
  row.viteBuildMs = viteBuildMs;
  const original = measureBundleStats(baselineDir);
  row.bundle = { original: { ...original, sha256: baselineSha256 } };
  save();
  const compiledDir = mkdtempSync(join(tmpdir(), "alloykit-compiled-"));
  try {
    row.alloyc = compileWithAlloyc(baselineDir, compiledDir, opts.target);
    const compiled = measureBundleStats(compiledDir);
    if (original.jsFiles !== row.alloyc.chunksCompiled || compiled.jsFiles !== original.jsFiles) {
      throw new Error("Missing JS chunks");
    }
    row.bundle.compiled = { ...compiled, sha256: hashDirectory(compiledDir) };
    save();
    console.log(`[browser] all chunks gzip ${original.gzipBytes} → ${compiled.gzipBytes} bytes`);
    row.browser = cdp ? await measureBrowser(cdp, app, opts, baselineDir, compiledDir, row.raw, save) : null;
    if (!opts.noBrowser && !row.browser) throw new Error("Missing browser measurements");
    if (row.browser) {
      console.log(`[browser] interactive ${row.browser.interactiveStatus}`);
      const ready = row.browser.paired.readyMs;
      console.log(`[browser] ready ${ready.original} → ${ready.compiled} ms`);
    }
  } finally {
    rmSync(compiledDir, { recursive: true, force: true });
  }
}

async function main() {
  const opts = parseCli(process.argv.slice(2));
  const git = (...args: string[]) => runCmd(["git", ...args], REPO_ROOT).stdout.trim();
  const apps: Record<string, BrowserAttempt> = {};
  for (const id of opts.apps) apps[id] = { status: "pending", pin: BROWSER_FIXTURES[id]!, raw: [] };
  const writer = browserRunWriter(join(REPO_ROOT, "bench", "results", "runs"));
  console.log(`[browser] report ${writer.path}`);
  const report = {
    schemaVersion: 2, runId: writer.runId, argv: process.argv.slice(2), generatedAt: new Date().toISOString(), status: "running",
    mode: opts.noBrowser ? "bundle-only" : "browser", options: opts,
    coverage: { selected: opts.apps.length, passed: 0, total: Object.keys(BROWSER_FIXTURES).length },
    environment: {
      platform: process.platform, arch: process.arch, osRelease: release(), cpu: cpus()[0]?.model,
      bun: Bun.version, chrome: null as unknown,
    },
    repository: null as null | { commit: string; dirty: boolean },
    compiler: null as null | { version: string; sha256: string; optimize: string; sourcemap: boolean },
    method: {
      bytes: "Total JS assets compressed individually at gzip 9 and Brotli 6. Initial JS counts local CDP transfer bytes through readiness.",
      browser: "Fresh contexts, disabled cache. JS heap is live CDP JSHeapUsedSize in MiB without forced GC. Warmups excluded.",
      checks: "Passed means the selected checks completed. No full semantic parity claim. Only shadcn-admin and drawDB have observed UI outcomes. Other interactive traces are exploratory smoke only.",
      external: "Third-party assets and Vercel analytics blocked. drawDB receives static star and fork counts and no embedded tweet data.",
    },
    apps, error: null as string | null, finishedAt: null as string | null,
  };
  const save = () => writer.save(report);
  save();
  let chrome: Awaited<ReturnType<typeof launchChrome>> | undefined;
  try {
    report.repository = {
      commit: git("rev-parse", "HEAD"),
      dirty: !!git("status", "--porcelain", "--", ".", ":(exclude)bench/results/runs"),
    };
    if (!existsSync(ALLOYC_BIN)) throw new Error(`Missing ${ALLOYC_BIN}. Build alloyc or set ALLOYC_BIN.`);
    report.compiler = {
      version: runCmd([ALLOYC_BIN, "--version"], REPO_ROOT).stdout.trim(), optimize: OPTIMIZE, sourcemap: false,
      sha256: sha256(readFileSync(ALLOYC_BIN)),
    };
    if (!opts.noBrowser) {
      chrome = await launchChrome();
      report.environment.chrome = await chrome.cdp.send("Browser.getVersion");
    }
    for (const id of opts.apps) {
      const row = apps[id]!;
      row.status = "running";
      save();
      try {
        await runApp(row, APPS[id]!, opts, chrome?.cdp, save);
        row.status = "passed";
        report.coverage.passed++;
      } catch (error) {
        row.status = row.build ? "failed" : "blocked";
        row.error = String(error);
        console.error(`[browser] ${id} failed: ${row.error}`);
      }
      save();
    }
    if (report.compiler.sha256 !== sha256(readFileSync(ALLOYC_BIN))) throw new Error("Compiler changed during run");
    if (opts.apps.some(id => apps[id]?.status !== "passed")) throw new Error("Incomplete browser study");
    report.status = "passed";
  } catch (error) {
    report.error = String(error);
    for (const row of Object.values(apps)) {
      if (row.status === "pending") { row.status = "blocked"; row.error = report.error; }
    }
    report.status = "failed";
    throw error;
  } finally {
    report.finishedAt = new Date().toISOString();
    save();
    await chrome?.close();
  }
}

if (import.meta.main) main().catch(err => {
  console.error(err);
  process.exit(1);
});
