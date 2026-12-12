/**
 * Real Cloudflare `workerd` V8 5-metric SSR benchmark for React 19 (`react` +
 * `react/jsx-runtime` + `react-dom/server`) vs native Rust post-bundle `alloyc`.
 *
 * Metrics measured on Cloudflare Workers V8 (`workerd`):
 *   1. Correctness parity (byte-for-byte `renderToString` & `renderToStaticMarkup`
 *      equivalence verified inside `workerd` before recording timings)
 *   2. Bundle size (minified + gzipped, zero `eval`/`new Function`, library stripping status)
 *   3. Latency & throughput (us/render & renders/sec for static page, dynamic 25-row
 *      catalog, and mixed shell+SVG+XSS page inside `workerd` V8)
 *   4. Memory (OS RSS delta per isolate across 16 isolates vs empty baseline)
 *   5. Cold isolate boot time (ms/isolate across 16 isolates)
 *
 * Persists structured JSON to `bench/results/react-ssr-workerd.json`.
 */

import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { arch, cpus, platform, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { spawn, type ChildProcess } from "node:child_process";
import * as net from "node:net";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const NODE_PATHS = [join(REPO_ROOT, "node_modules")];
const RESULTS_PATH = join(REPO_ROOT, "bench/results/react-ssr-workerd.json");
const ISO_COUNT = 16;

function resolveWorkerdBin(): string {
  const candidates = [
    process.env.WORKERD_BIN,
    "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd",
    "/opt/homebrew/lib/node_modules/workerd/bin/workerd",
  ].filter((c): c is string => Boolean(c));
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  const found = Bun.spawnSync(["which", "workerd"], { stdout: "pipe" });
  const p = new TextDecoder().decode(found.stdout).trim();
  if (p) return p;
  throw new Error("Could not find native workerd binary (set WORKERD_BIN)");
}

const WORKERD_BIN = resolveWorkerdBin();

const REACT_SSR_APP_SRC = `
import React from "react";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

interface Product {
  readonly id: number;
  readonly sku: string;
  readonly name: string;
  readonly priceCents: number;
  readonly inStock: boolean;
  readonly badge: string;
}

function StaticNavbar() {
  return (
    <header className="site-header">
      <nav aria-label="Main">
        <a href="/" className="brand">AlloyKit Store</a>
        <ul className="nav-links">
          <li><a href="/products">Products</a></li>
          <li><a href="/docs">Docs</a></li>
          <li><a href="/pricing">Pricing</a></li>
        </ul>
      </nav>
    </header>
  );
}

function StaticFooter() {
  return (
    <footer className="site-footer">
      <p>Built for Cloudflare Workers V8 isolates.</p>
      <hr />
      <small>Zero eval · Byte-for-byte SSR parity</small>
    </footer>
  );
}

function StaticLandingPage() {
  return (
    <html lang="en">
      <head>
        <meta charSet="utf-8" />
        <title>AlloyKit React SSR Benchmark</title>
      </head>
      <body>
        <StaticNavbar />
        <main className="hero">
          <h1>Post-Bundle AOT Compilation</h1>
          <p>Static JSX hoisting and server HTML specialization with zero runtime overhead.</p>
          <section className="features">
            <article><h2>Fast</h2><p>Direct string emission for static subtrees.</p></article>
            <article><h2>Sound</h2><p>Verified against React 19 SSR oracle.</p></article>
            <article><h2>Small</h2><p>Dead framework code eliminated at build time.</p></article>
          </section>
        </main>
        <StaticFooter />
      </body>
    </html>
  );
}

function PriceBadge({ cents, inStock }: { cents: number; inStock: boolean }) {
  return (
    <span className={inStock ? "price ok" : "price out"} style={{ fontWeight: 600, opacity: inStock ? 1 : 0.5 }}>
      \${(cents / 100).toFixed(2)}
    </span>
  );
}

function ProductRow({ item }: { item: Product }) {
  return (
    <li className="product-row" data-sku={item.sku}>
      <div className="meta">
        <strong>{item.name}</strong>
        <span className="sku">SKU: {item.sku}</span>
        <span className="tag">{item.badge}</span>
      </div>
      <div className="actions">
        <PriceBadge cents={item.priceCents} inStock={item.inStock} />
        <button type="button" disabled={!item.inStock}>
          {item.inStock ? "Add to cart" : "Sold out"}
        </button>
      </div>
    </li>
  );
}

function CatalogPage({ title, items }: { title: string; items: Product[] }) {
  return (
    <div className="catalog">
      <StaticNavbar />
      <main>
        <h1>{title} ({items.length})</h1>
        <ul className="product-list">
          {items.map((item) => (
            <ProductRow key={item.id} item={item} />
          ))}
        </ul>
      </main>
      <StaticFooter />
    </div>
  );
}

function MixedProfilePage({
  user,
  count,
  bioHtml,
}: {
  user: string;
  count: number;
  bioHtml: string;
}) {
  return (
    <section className="profile" style={{ width: 640, margin: 0, lineHeight: 1.5 }}>
      <svg viewBox="0 0 24 24" width={20} height={20} strokeWidth={2} fill="none" stroke="currentColor">
        <circle cx={12} cy={8} r={4} />
        <path d="M4 20c0-4 4-6 8-6s8 2 8 6" />
      </svg>
      <h2>Hello, {user}!</h2>
      <p>Notifications: {count} / Status: {count > 0 ? "active" : "idle"}</p>
      <div className="bio" dangerouslySetInnerHTML={{ __html: bioHtml }} />
      <input type="text" defaultValue={user} readOnly={true} />
    </section>
  );
}

const CATALOG_ITEMS: Product[] = Array.from({ length: 25 }, (_, i) => ({
  id: i + 1,
  sku: "AK-" + String(1000 + i),
  name: i % 5 === 0 ? 'Edge Widget "' + i + '" & Kit <v2>' : "Worker Module #" + (i + 1),
  priceCents: 1900 + i * 250,
  inStock: i % 4 !== 0,
  badge: i % 3 === 0 ? "Popular" : "Standard",
}));

export function renderStaticPageString(): string {
  return renderToString(<StaticLandingPage />);
}

export function renderStaticPageMarkup(): string {
  return renderToStaticMarkup(<StaticLandingPage />);
}

export function renderCatalogString(): string {
  return renderToString(<CatalogPage title='Q4 "Edge" & Cloud Catalog' items={CATALOG_ITEMS} />);
}

export function renderCatalogMarkup(): string {
  return renderToStaticMarkup(<CatalogPage title='Q4 "Edge" & Cloud Catalog' items={CATALOG_ITEMS} />);
}

export function renderMixedString(): string {
  return renderToString(
    <MixedProfilePage user='Ada <Lovelace> & "Team"' count={0} bioHtml="<b>Systems</b> &amp; <em>Compilers</em>" />,
  );
}

export function renderMixedMarkup(): string {
  return renderToStaticMarkup(
    <MixedProfilePage user='Ada <Lovelace> & "Team"' count={0} bioHtml="<b>Systems</b> &amp; <em>Compilers</em>" />,
  );
}
`;

function getFreePort(): Promise<number> {
  return new Promise((res, rej) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      if (typeof addr === "object" && addr) {
        const p = addr.port;
        srv.close(() => res(p));
      } else {
        rej(new Error("failed to allocate free port"));
      }
    });
    srv.on("error", rej);
  });
}

function getRssKb(pid: number): number {
  const proc = Bun.spawnSync(["ps", "-o", "rss=", "-p", String(pid)], { stdout: "pipe" });
  return Number(new TextDecoder().decode(proc.stdout).trim()) || 0;
}

async function waitForHttp(url: string, timeoutMs = 15000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (r.ok) return;
    } catch {
      // workerd still starting up
    }
    await new Promise((r) => setTimeout(r, 30));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function buildBundle(compile: boolean): Promise<string> {
  const dir = mkdtempSync(join(tmpdir(), "ak-react-ssr-build-"));
  const entry = join(dir, "app.tsx");
  const outfile = join(dir, "bundle.mjs");
  writeFileSync(entry, REACT_SSR_APP_SRC);

  try {
    const res = await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      minify: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      conditions: ["workerd", "browser", "import", "default"],
      define: { "process.env.NODE_ENV": '"production"' },
      jsx: "automatic",
      nodePaths: NODE_PATHS,
      sourcemap: true,
      outfile,
      write: false,
      ...(compile
        ? {
            plugins: [alloykitEsbuild({ target: "cloudflare-workerd-v8", minify: true })],
          }
        : {}),
    });
    const jsFile = res.outputFiles?.find((f) => f.path.endsWith(".mjs"));
    if (!jsFile) throw new Error("esbuild produced no .mjs output");
    return jsFile.text;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

interface VerifyPayload {
  readonly staticString: string;
  readonly staticMarkup: string;
  readonly catalogString: string;
  readonly catalogMarkup: string;
  readonly mixedString: string;
  readonly mixedMarkup: string;
}

interface WorkloadTiming {
  readonly usPerRender: number;
  readonly rendersPerSec: number;
  readonly iters: number;
}

interface BenchPayload {
  readonly staticString: WorkloadTiming;
  readonly staticMarkup: WorkloadTiming;
  readonly catalogString: WorkloadTiming;
  readonly catalogMarkup: WorkloadTiming;
  readonly mixedString: WorkloadTiming;
  readonly mixedMarkup: WorkloadTiming;
}

async function runWorkerdPerf(
  bundleCode: string,
  label: string,
): Promise<{ verify: VerifyPayload; bench: BenchPayload }> {
  const dir = mkdtempSync(join(tmpdir(), `ak-react-wd-${label}-`));
  const port = await getFreePort();
  writeFileSync(join(dir, "app.mjs"), bundleCode);

  const driver = `
import {
  renderStaticPageString,
  renderStaticPageMarkup,
  renderCatalogString,
  renderCatalogMarkup,
  renderMixedString,
  renderMixedMarkup,
} from "./app.mjs";

function median(arr) {
  const s = arr.slice().sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)];
}

function benchSync(fn, iters, warmups = 200, rounds = 5) {
  let sink = 0;
  for (let i = 0; i < warmups; i++) sink += fn().length;
  const samples = [];
  for (let r = 0; r < rounds; r++) {
    const t0 = Date.now();
    for (let i = 0; i < iters; i++) sink += fn().length;
    const dtMs = Math.max(1, Date.now() - t0);
    samples.push((dtMs * 1000) / iters);
  }
  if (sink === -1) console.log(sink);
  const usPerRender = Number(median(samples).toFixed(2));
  const rendersPerSec = Math.round(1e6 / usPerRender);
  return { usPerRender, rendersPerSec, iters };
}

export default {
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/verify") {
      return Response.json({
        staticString: renderStaticPageString(),
        staticMarkup: renderStaticPageMarkup(),
        catalogString: renderCatalogString(),
        catalogMarkup: renderCatalogMarkup(),
        mixedString: renderMixedString(),
        mixedMarkup: renderMixedMarkup(),
      });
    }
    if (u.pathname === "/bench") {
      return Response.json({
        staticString: benchSync(renderStaticPageString, 2000),
        staticMarkup: benchSync(renderStaticPageMarkup, 2000),
        catalogString: benchSync(renderCatalogString, 600, 100),
        catalogMarkup: benchSync(renderCatalogMarkup, 600, 100),
        mixedString: benchSync(renderMixedString, 2000),
        mixedMarkup: benchSync(renderMixedMarkup, 2000),
      });
    }
    return new Response("not found", { status: 404 });
  }
};
`;

  writeFileSync(join(dir, "driver.mjs"), driver);
  writeFileSync(
    join(dir, "config.capnp"),
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "main", worker = .mainWorker) ],
  sockets = [ (name = "http", address = "127.0.0.1:${port}", http = (), service = "main") ]
);
const mainWorker :Workerd.Worker = (
  modules = [
    (name = "driver.mjs", esModule = embed "driver.mjs"),
    (name = "app.mjs", esModule = embed "app.mjs"),
  ],
  compatibilityDate = "2025-01-01",
);
`,
  );

  const proc: ChildProcess = spawn(WORKERD_BIN, ["serve", join(dir, "config.capnp")], {
    stdio: "ignore",
  });
  try {
    await waitForHttp(`http://127.0.0.1:${port}/ping`);
    const verify = (await (
      await fetch(`http://127.0.0.1:${port}/verify`, { signal: AbortSignal.timeout(15000) })
    ).json()) as VerifyPayload;
    const bench = (await (
      await fetch(`http://127.0.0.1:${port}/bench`, { signal: AbortSignal.timeout(60000) })
    ).json()) as BenchPayload;
    return { verify, bench };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

async function measureIsolateFootprint(
  bundleCode: string | null,
  count: number,
  label: string,
): Promise<{ bootPerIsoMs: number; rssKb: number }> {
  const dir = mkdtempSync(join(tmpdir(), `ak-react-iso-${label}-`));
  const port = await getFreePort();
  if (bundleCode !== null) writeFileSync(join(dir, "app.mjs"), bundleCode);

  const services: string[] = [];
  const workers: string[] = [];
  for (let i = 0; i < count; i++) {
    const wSrc =
      bundleCode === null
        ? `export default { fetch() { return new Response("ok"); } };`
        : `import { renderStaticPageString } from "./app.mjs"; export default { fetch() { return new Response(renderStaticPageString()); } };`;
    writeFileSync(join(dir, `w${i}.mjs`), wSrc);
    services.push(`(name = "w${i}", worker = .worker${i})`);
    workers.push(`const worker${i} :Workerd.Worker = (
  modules = [
    (name = "w${i}.mjs", esModule = embed "w${i}.mjs"),
    ${bundleCode !== null ? '(name = "app.mjs", esModule = embed "app.mjs"),' : ""}
  ],
  compatibilityDate = "2025-01-01",
);`);
  }

  const router = `
export default {
  async fetch(req, env) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/boot-all") {
      const t0 = Date.now();
      for (let i = 0; i < ${count}; i++) {
        await env["W" + i].fetch("http://localhost/");
      }
      return Response.json({ totalMs: Date.now() - t0 });
    }
    return new Response("ok");
  }
};
`;
  writeFileSync(join(dir, "router.mjs"), router);
  const bindings = Array.from({ length: count }, (_, i) => `(name = "W${i}", service = "w${i}")`).join(
    ", ",
  );
  writeFileSync(
    join(dir, "config.capnp"),
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "router", worker = .routerWorker), ${services.join(", ")} ],
  sockets = [ (name = "http", address = "127.0.0.1:${port}", http = (), service = "router") ]
);
const routerWorker :Workerd.Worker = (
  modules = [ (name = "router.mjs", esModule = embed "router.mjs") ],
  bindings = [ ${bindings} ],
  compatibilityDate = "2025-01-01",
);
${workers.join("\n")}
`,
  );

  const proc = spawn(WORKERD_BIN, ["serve", join(dir, "config.capnp")], { stdio: "ignore" });
  try {
    await waitForHttp(`http://127.0.0.1:${port}/ping`);
    const resp = await fetch(`http://127.0.0.1:${port}/boot-all`, {
      signal: AbortSignal.timeout(30000),
    });
    const data = (await resp.json()) as { totalMs: number };
    const rssKb = proc.pid !== undefined ? getRssKb(proc.pid) : 0;
    return { bootPerIsoMs: Number((data.totalMs / count).toFixed(2)), rssKb };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

function readPkgVersion(pkg: string): string {
  try {
    const raw = readFileSync(join(REPO_ROOT, "node_modules", pkg, "package.json"), "utf8");
    return (JSON.parse(raw) as { version?: string }).version ?? "unknown";
  } catch {
    return "unknown";
  }
}

async function main() {
  const [nativeCode, compiledCode] = await Promise.all([buildBundle(false), buildBundle(true)]);

  const nativeMinKb = Number((Buffer.byteLength(nativeCode) / 1024).toFixed(2));
  const compiledMinKb = Number((Buffer.byteLength(compiledCode) / 1024).toFixed(2));
  const nativeGzKb = Number((gzipSync(nativeCode).byteLength / 1024).toFixed(2));
  const compiledGzKb = Number((gzipSync(compiledCode).byteLength / 1024).toFixed(2));
  const gzReductionPct = Number((((nativeGzKb - compiledGzKb) / nativeGzKb) * 100).toFixed(1));
  const zeroEval = !/\beval\s*\(|\bnew\s+Function\b/.test(compiledCode);
  const reactDomServerStripped = !/renderToString|ReactDOMServer/.test(compiledCode);

  const [nativeRun, compiledRun] = await Promise.all([
    runWorkerdPerf(nativeCode, "native"),
    runWorkerdPerf(compiledCode, "compiled"),
  ]);

  // Strict byte-for-byte HTML parity check across all 6 workloads before recording results
  const parityKeys: ReadonlyArray<keyof VerifyPayload> = [
    "staticString",
    "staticMarkup",
    "catalogString",
    "catalogMarkup",
    "mixedString",
    "mixedMarkup",
  ];
  const parity: Record<string, { exactMatch: boolean; htmlBytes: number }> = {};
  for (const k of parityKeys) {
    const nHtml = nativeRun.verify[k];
    const cHtml = compiledRun.verify[k];
    const exactMatch = nHtml === cHtml;
    parity[k] = { exactMatch, htmlBytes: Buffer.byteLength(nHtml) };
    if (!exactMatch) {
      throw new Error(
        `SSR HTML mismatch on workload "${k}":\n  native (${nHtml.length}B): ${nHtml.slice(0, 200)}\n  compiled (${cHtml.length}B): ${cHtml.slice(0, 200)}`,
      );
    }
  }

  const emptyIso = await measureIsolateFootprint(null, ISO_COUNT, "empty");
  const nativeIso = await measureIsolateFootprint(nativeCode, ISO_COUNT, "native");
  const compiledIso = await measureIsolateFootprint(compiledCode, ISO_COUNT, "compiled");

  const workloads: Record<
    string,
    {
      nativeUs: number;
      compiledUs: number;
      speedupX: number;
      nativeRendersPerSec: number;
      compiledRendersPerSec: number;
    }
  > = {};
  for (const k of parityKeys) {
    const n = nativeRun.bench[k];
    const c = compiledRun.bench[k];
    workloads[k] = {
      nativeUs: n.usPerRender,
      compiledUs: c.usPerRender,
      speedupX: Number((n.usPerRender / Math.max(0.01, c.usPerRender)).toFixed(2)),
      nativeRendersPerSec: n.rendersPerSec,
      compiledRendersPerSec: c.rendersPerSec,
    };
  }

  const report = {
    benchmark: "React 19 SSR (`renderToString` & `renderToStaticMarkup`): native vs alloyc",
    runtime: "Cloudflare workerd (V8)",
    timestamp: new Date().toISOString(),
    environment: {
      platform: `${platform()}-${arch()}`,
      cpu: cpus()[0]?.model ?? "unknown",
      reactVersion: readPkgVersion("react"),
      reactDomVersion: readPkgVersion("react-dom"),
      isolateReplicas: ISO_COUNT,
    },
    zeroEval,
    reactDomServerStripped,
    parity,
    bundle: {
      nativeMinKb,
      compiledMinKb,
      nativeGzKb,
      compiledGzKb,
      gzReductionPct,
    },
    workloads,
    isolateFootprint: {
      emptyRssKb: emptyIso.rssKb,
      nativeRssDeltaPerIsoKb: Number(((nativeIso.rssKb - emptyIso.rssKb) / ISO_COUNT).toFixed(1)),
      compiledRssDeltaPerIsoKb: Number(
        ((compiledIso.rssKb - emptyIso.rssKb) / ISO_COUNT).toFixed(1),
      ),
      nativeBootMs: nativeIso.bootPerIsoMs,
      compiledBootMs: compiledIso.bootPerIsoMs,
    },
  };

  mkdirSync(resolve(REPO_ROOT, "bench/results"), { recursive: true });
  writeFileSync(RESULTS_PATH, JSON.stringify(report, null, 2) + "\n");
  console.log(JSON.stringify(report, null, 2));
  console.log(`\nSaved raw benchmark data to ${RESULTS_PATH}`);
  await esbuild.stop();
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
