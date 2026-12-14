/**
 * Real Cloudflare `workerd` V8 5-metric benchmark for @alloykit/schema across
 * Zod v4, Valibot v1, ArkType v2, and Yup v1.
 *
 * Metrics measured on Cloudflare Workers V8 (`workerd`):
 *   1. Correctness parity (valid + invalid payloads verified inside workerd)
 *   2. Bundle size (minified + gzipped, zero eval/new Function, library stripped)
 *   3. Throughput / latency (valid ns/op & invalid ns/op inside workerd V8)
 *   4. Memory (OS RSS delta per isolate across 20 isolates)
 *   5. Cold isolate boot time (ms/isolate across 20 isolates)
 */

import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import * as net from "node:net";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

const REPO_ROOT = resolve(import.meta.dir, "..");
const UPSTREAM_NM = resolve(REPO_ROOT, ".cache/upstream/schema/node_modules");
const NODE_PATHS = [UPSTREAM_NM, join(REPO_ROOT, "node_modules")];

function locateWorkerdBin(): string {
  const envBin = process.env.WORKERD_BIN;
  if (envBin && existsSync(envBin)) return envBin;

  const which = spawnSync("which", ["workerd"], { encoding: "utf8" });
  const onPath = which.stdout?.trim();
  if (which.status === 0 && onPath && existsSync(onPath)) return onPath;

  const platformPkg = `@cloudflare/workerd-${process.platform}-${process.arch}`;
  const localCandidates = [
    join(REPO_ROOT, "node_modules/.bin/workerd"),
    join(REPO_ROOT, "node_modules", platformPkg, "bin/workerd"),
  ];
  for (const cand of localCandidates) {
    if (existsSync(cand)) return cand;
  }

  for (const cellarRoot of ["/opt/homebrew/Cellar/wrangler", "/usr/local/Cellar/wrangler"]) {
    if (!existsSync(cellarRoot)) continue;
    const versions = readdirSync(cellarRoot).sort().reverse();
    for (const ver of versions) {
      const cand = join(
        cellarRoot,
        ver,
        "libexec/lib/node_modules/wrangler/node_modules",
        platformPkg,
        "bin/workerd",
      );
      if (existsSync(cand)) return cand;
    }
  }

  throw new Error(
    "Could not locate workerd binary; install workerd/wrangler or set WORKERD_BIN=/path/to/workerd",
  );
}

const WORKERD_BIN = locateWorkerdBin();

interface FrontendBenchCase {
  readonly id: "zod" | "valibot" | "arktype" | "yup";
  readonly label: string;
  readonly source: string;
  readonly strippedPattern: RegExp;
}

const FRONTEND_CASES: ReadonlyArray<FrontendBenchCase> = [
  {
    id: "zod",
    label: "Zod v4",
    strippedPattern: /_zod|\$ZodError/,
    source: `
import { z } from "zod";
const OrderSchema = z.strictObject({
  id: z.string().min(1),
  sku: z.string().min(2).max(32),
  qty: z.number().int().min(1).max(999),
  price: z.number().min(0),
  tags: z.array(z.string().min(1)).max(8),
  tier: z.discriminatedUnion("kind", [
    z.object({ kind: z.literal("std") }),
    z.object({ kind: z.literal("rush"), fee: z.number().min(0) }),
  ]),
});
export function parseValid(x: unknown) { return OrderSchema.safeParse(x).success; }
export function parseInvalid(x: unknown) { return OrderSchema.safeParse(x).success; }
`,
  },
  {
    id: "valibot",
    label: "Valibot v1",
    strippedPattern: /ValiError|_getStandardProps/,
    source: `
import * as v from "valibot";
const OrderSchema = v.strictObject({
  id: v.pipe(v.string(), v.minLength(1)),
  sku: v.pipe(v.string(), v.minLength(2), v.maxLength(32)),
  qty: v.pipe(v.number(), v.integer(), v.minValue(1), v.maxValue(999)),
  price: v.pipe(v.number(), v.finite(), v.minValue(0)),
  tags: v.pipe(v.array(v.pipe(v.string(), v.minLength(1))), v.maxLength(8)),
  tier: v.variant("kind", [
    v.strictObject({ kind: v.literal("std") }),
    v.strictObject({ kind: v.literal("rush"), fee: v.pipe(v.number(), v.finite(), v.minValue(0)) }),
  ]),
});
export function parseValid(x: unknown) { return v.safeParse(OrderSchema, x).success; }
export function parseInvalid(x: unknown) { return v.safeParse(OrderSchema, x).success; }
`,
  },
  {
    id: "arktype",
    label: "ArkType v2",
    strippedPattern: /arkKind|ArkErrors/,
    source: `
import { type } from "arktype";
const OrderSchema = type({
  "+": "reject",
  id: "string >= 1",
  sku: "2 <= string <= 32",
  qty: "1 <= number.integer <= 999",
  price: "number >= 0",
  tags: "(string >= 1)[] <= 8",
  tier: type({ "+": "reject", kind: "'std'" }).or({ "+": "reject", kind: "'rush'", fee: "number >= 0" }),
});
export function parseValid(x: unknown) { return OrderSchema.allows(x); }
export function parseInvalid(x: unknown) { return OrderSchema.allows(x); }
`,
  },
  {
    id: "yup",
    label: "Yup v1",
    strippedPattern: /__isYupSchema__|ValidationError/,
    source: `
import * as yup from "yup";
const OrderSchema = yup
  .object({
    id: yup.string().required().min(1),
    sku: yup.string().required().min(2).max(32),
    qty: yup.number().required().integer().min(1).max(999),
    price: yup.number().required().min(0),
    tags: yup.array(yup.string().required().min(1)).required().max(8),
  })
  .noUnknown()
  .strict();
export function parseValid(x: unknown) { return OrderSchema.isValidSync(x); }
export function parseInvalid(x: unknown) { return OrderSchema.isValidSync(x); }
`,
  },
];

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
  });
}

function getRssKb(pid: number): number {
  const proc = Bun.spawnSync(["ps", "-o", "rss=", "-p", String(pid)]);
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
    await new Promise((r) => setTimeout(r, 40));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function buildBundle(source: string, compile: boolean): Promise<string> {
  const dir = mkdtempSync(join(tmpdir(), "ak-schema-build-"));
  const entry = join(dir, "app.ts");
  writeFileSync(entry, source);

  try {
    const res = await esbuild.build({
      entryPoints: [entry],
      outfile: join(dir, "app.mjs"),
      bundle: true,
      minify: true,
      sourcemap: "external",
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths: NODE_PATHS,
      write: false,
      ...(compile
        ? {
            plugins: [alloykitEsbuild({ target: "cloudflare-workerd-v8" })],
          }
        : {}),
    });
    const outFile = res.outputFiles?.find((f) => f.path.endsWith(".mjs"));
    if (!outFile) throw new Error("esbuild produced no output");
    return outFile.text;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

async function runWorkerdPerf(bundleCode: string, includeTier: boolean, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-schema-wd-${label}-`));
  const port = await getFreePort();
  writeFileSync(join(dir, "app.mjs"), bundleCode);

  const validObj = includeTier
    ? `{ id: "ord-1", sku: "WIDGET-42", qty: 3, price: 49.95, tags: ["fast", "edge"], tier: { kind: "rush", fee: 9.5 } }`
    : `{ id: "ord-1", sku: "WIDGET-42", qty: 3, price: 49.95, tags: ["fast", "edge"] }`;
  const invalidObj = includeTier
    ? `{ id: "ord-1", sku: "WIDGET-42", qty: -5, price: 49.95, tags: ["fast"], tier: { kind: "rush", fee: 9.5 }, extra: 1 }`
    : `{ id: "ord-1", sku: "WIDGET-42", qty: -5, price: 49.95, tags: ["fast"], extra: 1 }`;

  const driver = `
import { parseValid, parseInvalid } from "./app.mjs";

const VALID = ${validObj};
const INVALID = ${invalidObj};

function runLoop(fn, iters) {
  let acc = 0;
  for (let i = 0; i < iters; i++) acc += fn() ? 1 : 0;
  return acc;
}

export default {
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/verify") {
      try {
        return Response.json({ ok: true, valid: parseValid(VALID), invalid: parseInvalid(INVALID) });
      } catch (err) {
        return Response.json({ ok: false, error: err instanceof Error ? err.message : String(err) });
      }
    }
    if (u.pathname === "/bench-valid" || u.pathname === "/bench-invalid") {
      try {
        const iters = Number(u.searchParams.get("iters") || "100000");
        const fn = u.pathname === "/bench-valid" ? () => parseValid(VALID) : () => parseInvalid(INVALID);
        const acc = runLoop(fn, iters);
        return Response.json({ ok: true, acc, iters });
      } catch (err) {
        return Response.json({ ok: false, error: err instanceof Error ? err.message : String(err) });
      }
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

  const proc: ChildProcess = spawn(WORKERD_BIN, ["serve", join(dir, "config.capnp")], { stdio: "ignore" });
  try {
    await waitForHttp(`http://127.0.0.1:${port}/ping`);
    const verifyResp = await fetch(`http://127.0.0.1:${port}/verify`, { signal: AbortSignal.timeout(10000) });
    const verify = (await verifyResp.json()) as { ok: boolean; valid?: boolean; invalid?: boolean; error?: string };
    if (!verify.ok || verify.valid !== true || verify.invalid !== false) {
      return { verify, benchRes: { ok: false, error: `parity check failed: ${JSON.stringify(verify)}` } };
    }
    // Time batches externally with high-resolution host performance.now() so workerd's
    // Spectre-clamped in-isolate Date.now() never flattens synchronous timing loops.
    const ITERS = 100000;
    const ROUNDS = 5;
    const measureEndpoint = async (endpoint: string): Promise<number> => {
      await fetch(`http://127.0.0.1:${port}${endpoint}?iters=5000`, { signal: AbortSignal.timeout(15000) });
      const samples: number[] = [];
      for (let r = 0; r < ROUNDS; r++) {
        const t0 = performance.now();
        const resp = await fetch(`http://127.0.0.1:${port}${endpoint}?iters=${ITERS}`, {
          signal: AbortSignal.timeout(30000),
        });
        const body = (await resp.json()) as { ok: boolean; error?: string };
        const dt = performance.now() - t0;
        if (!body.ok) throw new Error(body.error ?? "bench failed");
        samples.push((dt * 1e6) / ITERS);
      }
      samples.sort((a, b) => a - b);
      return Number(samples[Math.floor(samples.length / 2)]!.toFixed(1));
    };
    const validNs = await measureEndpoint("/bench-valid");
    const invalidNs = await measureEndpoint("/bench-invalid");
    const benchRes = { ok: true, validNs, invalidNs };
    return { verify, benchRes };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

async function measureIsolateFootprint(bundleCode: string | null, count: number, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-schema-iso-${label}-`));
  const port = await getFreePort();
  if (bundleCode !== null) writeFileSync(join(dir, "app.mjs"), bundleCode);

  const services: string[] = [];
  const workers: string[] = [];
  for (let i = 0; i < count; i++) {
    const wSrc =
      bundleCode === null
        ? `export default { fetch() { return new Response("ok"); } };`
        : `import { parseValid } from "./app.mjs"; export default { fetch() { return new Response(String(parseValid({}))); } };`;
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
  const bindings = Array.from({ length: count }, (_, i) => `(name = "W${i}", service = "w${i}")`).join(", ");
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
    const resp = await fetch(`http://127.0.0.1:${port}/boot-all`, { signal: AbortSignal.timeout(30000) });
    const data = (await resp.json()) as { totalMs: number };
    const rssKb = proc.pid !== undefined ? getRssKb(proc.pid) : 0;
    return { bootPerIsoMs: Number((data.totalMs / count).toFixed(2)), rssKb };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

async function main() {
  const ISO_COUNT = 20;
  const emptyIso = await measureIsolateFootprint(null, ISO_COUNT, "empty");
  const results: Array<Record<string, unknown>> = [];

  for (const fc of FRONTEND_CASES) {
    const [nativeCode, compiledCode] = await Promise.all([
      buildBundle(fc.source, false),
      buildBundle(fc.source, true),
    ]);

    const nativeMinKb = Number((Buffer.byteLength(nativeCode) / 1024).toFixed(2));
    const compiledMinKb = Number((Buffer.byteLength(compiledCode) / 1024).toFixed(2));
    const nativeGzKb = Number((gzipSync(nativeCode).byteLength / 1024).toFixed(2));
    const compiledGzKb = Number((gzipSync(compiledCode).byteLength / 1024).toFixed(2));

    const zeroEval = !/\beval\s*\(|\bnew\s+Function\b/.test(compiledCode);
    const libraryStripped = !fc.strippedPattern.test(compiledCode);
    const includeTier = fc.id !== "yup";

    const compiledPerf = await runWorkerdPerf(compiledCode, includeTier, `${fc.id}-compiled`);
    let nativePerf: { verify: unknown; benchRes: unknown } | null = null;
    try {
      nativePerf = await runWorkerdPerf(nativeCode, includeTier, `${fc.id}-native`);
    } catch (err) {
      nativePerf = {
        verify: { ok: false, error: err instanceof Error ? err.message : String(err) },
        benchRes: { ok: false, error: "workerd CSP blocked native eval/new Function" },
      };
    }

    const compiledIso = await measureIsolateFootprint(compiledCode, ISO_COUNT, `${fc.id}-compiled`);
    let nativeIso: { bootPerIsoMs: number; rssKb: number } | null = null;
    try {
      nativeIso = await measureIsolateFootprint(nativeCode, ISO_COUNT, `${fc.id}-native`);
    } catch {
      nativeIso = null;
    }

    const row = {
      frontend: fc.label,
      zeroEval,
      libraryStripped,
      bundle: {
        nativeMinKb,
        compiledMinKb,
        nativeGzKb,
        compiledGzKb,
        gzReductionPct: Number((((nativeGzKb - compiledGzKb) / nativeGzKb) * 100).toFixed(1)),
      },
      verify: {
        native: nativePerf.verify,
        compiled: compiledPerf.verify,
      },
      latencyNsPerOp: {
        native: nativePerf.benchRes,
        compiled: compiledPerf.benchRes,
      },
      isolateFootprint: {
        emptyRssKb: emptyIso.rssKb,
        nativeRssDeltaPerIsoKb:
          nativeIso !== null ? Number(((nativeIso.rssKb - emptyIso.rssKb) / ISO_COUNT).toFixed(1)) : null,
        compiledRssDeltaPerIsoKb: Number(((compiledIso.rssKb - emptyIso.rssKb) / ISO_COUNT).toFixed(1)),
        nativeBootMs: nativeIso?.bootPerIsoMs ?? null,
        compiledBootMs: compiledIso.bootPerIsoMs,
      },
    };
    results.push(row);
    console.log(JSON.stringify(row, null, 2));
  }

  const outDir = join(REPO_ROOT, "bench/results");
  mkdirSync(outDir, { recursive: true });
  const outPath = join(outDir, "schema-workerd.json");
  writeFileSync(
    outPath,
    JSON.stringify(
      {
        benchmark: "@alloykit/schema (Zod v4, Valibot v1, ArkType v2, Yup v1)",
        runtime: "Cloudflare workerd (V8)",
        timestamp: new Date().toISOString(),
        results,
      },
      null,
      2,
    ),
  );
  console.log(`\nSaved raw benchmark data to ${outPath}`);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
