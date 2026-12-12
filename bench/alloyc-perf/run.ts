import { createRequire } from "node:module";
import { copyFileSync, existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { gzipSync } from "node:zlib";

interface NapiCompileOptions {
  filePath?: string;
  sourceMapJson?: string;
  target?: string;
  enableAdapters?: boolean;
  enableConstFold?: boolean;
  minify?: boolean;
  computeGzipStats?: boolean;
}

interface NapiCompileStats {
  inputBytes: number;
  outputBytes: number;
  adapterSites: number;
  erasedPackages: string[];
  deletedLibraryStatements: number;
  constFoldSites: number;
  totalMs: number;
  parseMs: number;
  provenanceMs: number;
  adaptersMs: number;
  eraseMs: number;
  constFoldMs: number;
  minifyMs: number;
}

interface NapiCompileResult {
  code: string;
  sourceMap?: string;
  stats: NapiCompileStats;
}

interface NapiBinding {
  compileBundleSync: (code: string, opts?: NapiCompileOptions) => NapiCompileResult;
}

interface CorpusEntry {
  name: string;
  path: string;
  oracle?: "hono-only" | "hono-zod";
}

interface BundleReport {
  name: string;
  inputBytes: number;
  outputBytes: number;
  outputGzipBytes: number;
  wallMs: number;
  minWallMs: number;
  parseMs: number;
  provenanceMs: number;
  adaptersMs: number;
  eraseMs: number;
  constFoldMs: number;
  minifyMs: number;
  adapterSites: number;
  deletedLibraryStatements: number;
  constFoldSites: number;
  oracle: "pass" | "fail" | "n/a";
}

interface PerfReport {
  timestamp: string;
  iters: number;
  napiPath: string;
  cliPath: string;
  binaries: {
    cliBytes: number;
    napiBytes: number;
  };
  totals: {
    wallMs: number;
    minWallMs: number;
    parseMs: number;
    provenanceMs: number;
    adaptersMs: number;
    eraseMs: number;
    constFoldMs: number;
    minifyMs: number;
    outputBytes: number;
    outputGzipBytes: number;
  };
  bundles: BundleReport[];
}

interface CliConfig {
  napiPath: string;
  abBaselineNapi?: string;
  cliPath: string;
  corpusDir: string;
  iters: number;
  savePath?: string;
  comparePath?: string;
  skipOracle: boolean;
}

function parseArgs(argv: string[], repoRoot: string): CliConfig {
  const cfg: CliConfig = {
    napiPath: join(repoRoot, "target/release/alloyc.node"),
    cliPath: join(repoRoot, "target/release/alloyc"),
    corpusDir: "/tmp/alloykit-postbundle",
    iters: 7,
    skipOracle: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = argv[i + 1];
    if (arg === "--napi" && next) {
      cfg.napiPath = resolve(next);
      i++;
    } else if (arg === "--cli" && next) {
      cfg.cliPath = resolve(next);
      i++;
    } else if (arg === "--corpus" && next) {
      cfg.corpusDir = resolve(next);
      i++;
    } else if (arg === "--iters" && next) {
      const parsed = Number.parseInt(next, 10);
      if (Number.isFinite(parsed) && parsed > 0) cfg.iters = parsed;
      i++;
    } else if (arg === "--save" && next) {
      cfg.savePath = resolve(next);
      i++;
    } else if (arg === "--compare" && next) {
      cfg.comparePath = resolve(next);
      i++;
    } else if (arg === "--ab" && next) {
      cfg.abBaselineNapi = resolve(next);
      i++;
    } else if (arg === "--skip-oracle") {
      cfg.skipOracle = true;
    }
  }
  return cfg;
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null;
}

function loadNapiBinding(napiPath: string): NapiBinding {
  if (!existsSync(napiPath)) {
    const dir = dirname(napiPath);
    const dylib = join(dir, "liballoyc_napi.dylib");
    const so = join(dir, "liballoyc_napi.so");
    if (existsSync(dylib)) copyFileSync(dylib, napiPath);
    else if (existsSync(so)) copyFileSync(so, napiPath);
  }
  if (!existsSync(napiPath)) {
    throw new Error(`Missing NAPI addon at ${napiPath}. Run: cargo gc build --release -p alloyc-napi`);
  }
  const req = createRequire(import.meta.url);
  const raw: unknown = req(napiPath);
  if (!isRecord(raw) || typeof raw.compileBundleSync !== "function") {
    throw new Error(`Invalid NAPI addon at ${napiPath}: missing compileBundleSync`);
  }
  const fn = raw.compileBundleSync;
  return {
    compileBundleSync: (code: string, opts?: NapiCompileOptions): NapiCompileResult => {
      const out: unknown = fn(code, opts);
      if (!isRecord(out) || typeof out.code !== "string" || !isRecord(out.stats)) {
        throw new Error("Unexpected compileBundleSync return shape");
      }
      return {
        code: out.code,
        ...(typeof out.sourceMap === "string" ? { sourceMap: out.sourceMap } : {}),
        stats: parseStats(out.stats),
      };
    },
  };
}

function numField(obj: Record<string, unknown>, key: string): number {
  const v = obj[key];
  return typeof v === "number" ? v : 0;
}

function parseStats(raw: Record<string, unknown>): NapiCompileStats {
  const pkgsRaw = raw.erasedPackages;
  const erasedPackages: string[] = Array.isArray(pkgsRaw)
    ? pkgsRaw.filter((x): x is string => typeof x === "string")
    : [];
  return {
    inputBytes: numField(raw, "inputBytes"),
    outputBytes: numField(raw, "outputBytes"),
    adapterSites: numField(raw, "adapterSites"),
    erasedPackages,
    deletedLibraryStatements: numField(raw, "deletedLibraryStatements"),
    constFoldSites: numField(raw, "constFoldSites"),
    totalMs: numField(raw, "totalMs"),
    parseMs: numField(raw, "parseMs"),
    provenanceMs: numField(raw, "provenanceMs"),
    adaptersMs: numField(raw, "adaptersMs"),
    eraseMs: numField(raw, "eraseMs"),
    constFoldMs: numField(raw, "constFoldMs"),
    minifyMs: numField(raw, "minifyMs"),
  };
}

function buildCorpus(corpusDir: string): CorpusEntry[] {
  const bigHz = join(corpusDir, "rust-bench/hono-zod-2.4mb.mjs");
  const baseHz = join(corpusDir, "bundles/hono-zod.esbuild.unmin.mjs");
  if (!existsSync(bigHz) && existsSync(baseHz)) {
    mkdirSync(dirname(bigHz), { recursive: true });
    const base = readFileSync(baseHz, "utf8");
    const pad = Array.from(
      { length: 1600 },
      (_, i) => `var _unusedLib${i} = { id: ${i}, name: "dead_payload_${i}", fn(a, b) { return a + b + ${i}; } };`,
    ).join("\n");
    writeFileSync(bigHz, `${pad}\n${base}`, "utf8");
  }

  const all: CorpusEntry[] = [
    { name: "hono-only.esbuild.min", path: join(corpusDir, "rust-bench/hono-only.esbuild.min.mjs"), oracle: "hono-only" },
    { name: "hono-zod.rolldown.min", path: join(corpusDir, "bundles/hono-zod.rolldown.min.mjs"), oracle: "hono-zod" },
    { name: "hono-zod.rolldown.unmin", path: join(corpusDir, "bundles/hono-zod.rolldown.unmin.mjs"), oracle: "hono-zod" },
    { name: "hono-zod.bun.unmin", path: join(corpusDir, "rust-bench/hono-zod.bun.mjs"), oracle: "hono-zod" },
    { name: "hono-zod.esbuild.min", path: join(corpusDir, "bundles/hono-zod.esbuild.min.mjs"), oracle: "hono-zod" },
    { name: "hono-zod.esbuild.unmin", path: join(corpusDir, "bundles/hono-zod.esbuild.unmin.mjs"), oracle: "hono-zod" },
    { name: "hono-zod-2.4mb.esbuild", path: bigHz, oracle: "hono-zod" },
    { name: "hono-big-2.4mb (hono-only)", path: join(corpusDir, "rust-bench/hono-big-2mb.mjs"), oracle: "hono-only" },
    { name: "effect-schema.esb (no-op)", path: join(corpusDir, "bundles/effect-schema.esbuild.unmin.mjs") },
  ];
  return all.filter((entry) => existsSync(entry.path));
}

const ORACLE_ORIGIN = "https:" + "//test.local";

async function checkOracle(
  kind: "hono-only" | "hono-zod",
  code: string,
  name: string,
  tmpDir: string,
  origin = ORACLE_ORIGIN,
): Promise<boolean> {
  mkdirSync(tmpDir, { recursive: true });
  const safeName = name.replace(/[^a-z0-9]/gi, "_");
  const outPath = join(tmpDir, `oracle-${safeName}.mjs`);
  writeFileSync(outPath, code, "utf8");
  const mod: unknown = await import(`${pathToFileURL(outPath).href}?t=${Date.now()}-${Math.random()}`);
  if (!isRecord(mod) || !isRecord(mod.default) || typeof mod.default.fetch !== "function") {
    return false;
  }
  const fetchFn = mod.default.fetch;
  const r1: unknown = await fetchFn(new Request(`${origin}/health`));
  if (!(r1 instanceof Response) || r1.status !== 200) return false;
  if (kind === "hono-zod") {
    const r3: unknown = await fetchFn(
      new Request(`${origin}/users`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "Ada", email: "ada@example.com", age: 30 }),
      }),
    );
    const r4: unknown = await fetchFn(
      new Request(`${origin}/users`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: "A", email: "bad", age: 10 }),
      }),
    );
    if (!(r3 instanceof Response) || r3.status !== 201) return false;
    if (!(r4 instanceof Response) || r4.status !== 400) return false;
  }
  return true;
}

function fileSizeOrZero(path: string): number {
  return existsSync(path) ? statSync(path).size : 0;
}

function fmtDelta(cur: number, base: number): string {
  if (base === 0) return "n/a";
  const pct = ((cur - base) / base) * 100;
  const sign = pct > 0 ? "+" : "";
  return `${sign}${pct.toFixed(1)}%`;
}

function parseSavedReport(path: string): PerfReport | undefined {
  if (!existsSync(path)) return undefined;
  const parsed: unknown = JSON.parse(readFileSync(path, "utf8"));
  if (!isRecord(parsed) || !isRecord(parsed.totals) || !Array.isArray(parsed.bundles)) {
    return undefined;
  }
  const bundles: BundleReport[] = [];
  for (const item of parsed.bundles) {
    if (!isRecord(item) || typeof item.name !== "string") continue;
    bundles.push({
      name: item.name,
      inputBytes: numField(item, "inputBytes"),
      outputBytes: numField(item, "outputBytes"),
      outputGzipBytes: numField(item, "outputGzipBytes"),
      wallMs: numField(item, "wallMs"),
      minWallMs: numField(item, "minWallMs"),
      parseMs: numField(item, "parseMs"),
      provenanceMs: numField(item, "provenanceMs"),
      adaptersMs: numField(item, "adaptersMs"),
      eraseMs: numField(item, "eraseMs"),
      constFoldMs: numField(item, "constFoldMs"),
      minifyMs: numField(item, "minifyMs"),
      adapterSites: numField(item, "adapterSites"),
      deletedLibraryStatements: numField(item, "deletedLibraryStatements"),
      constFoldSites: numField(item, "constFoldSites"),
      oracle: item.oracle === "pass" || item.oracle === "fail" ? item.oracle : "n/a",
    });
  }
  const bins = isRecord(parsed.binaries) ? parsed.binaries : {};
  return {
    timestamp: typeof parsed.timestamp === "string" ? parsed.timestamp : "",
    iters: numField(parsed, "iters"),
    napiPath: typeof parsed.napiPath === "string" ? parsed.napiPath : "",
    cliPath: typeof parsed.cliPath === "string" ? parsed.cliPath : "",
    binaries: {
      cliBytes: numField(bins, "cliBytes"),
      napiBytes: numField(bins, "napiBytes"),
    },
    totals: {
      wallMs: numField(parsed.totals, "wallMs"),
      minWallMs: numField(parsed.totals, "minWallMs"),
      parseMs: numField(parsed.totals, "parseMs"),
      provenanceMs: numField(parsed.totals, "provenanceMs"),
      adaptersMs: numField(parsed.totals, "adaptersMs"),
      eraseMs: numField(parsed.totals, "eraseMs"),
      constFoldMs: numField(parsed.totals, "constFoldMs"),
      minifyMs: numField(parsed.totals, "minifyMs"),
      outputBytes: numField(parsed.totals, "outputBytes"),
      outputGzipBytes: numField(parsed.totals, "outputGzipBytes"),
    },
    bundles,
  };
}

async function main(): Promise<void> {
  const here = dirname(fileURLToPath(import.meta.url));
  const repoRoot = resolve(here, "../..");
  const cfg = parseArgs(process.argv.slice(2), repoRoot);
  const napi = loadNapiBinding(cfg.napiPath);
  const corpus = buildCorpus(cfg.corpusDir);

  if (corpus.length === 0) {
    throw new Error(`No corpus bundles found under ${cfg.corpusDir}`);
  }

  if (cfg.abBaselineNapi) {
    const baseNapi = loadNapiBinding(cfg.abBaselineNapi);
    console.log(
      `${"BUNDLE".padEnd(28)} | ${"BASE".padStart(7)} ${"OPT".padStart(7)} ${"DELTA".padStart(8)} | ` +
        `PARSE(B->O)  PROV(B->O) ADAPT(B->O) ERASE(B->O) CONST(B->O) MINIF(B->O)`,
    );
    console.log("-".repeat(138));
    let baseSum = 0;
    let optSum = 0;
    for (const item of corpus) {
      const code = readFileSync(item.path, "utf8");
      const mapPath = `${item.path}.map`;
      const map = existsSync(mapPath) ? readFileSync(mapPath, "utf8") : undefined;
      const opts: NapiCompileOptions = {
        filePath: item.path,
        ...(map !== undefined ? { sourceMapJson: map } : {}),
        target: "cloudflare-workerd-v8",
      };
      baseNapi.compileBundleSync(code, opts);
      napi.compileBundleSync(code, opts);

      const baseRuns: Array<{ wall: number; stats: NapiCompileStats }> = [];
      const optRuns: Array<{ wall: number; stats: NapiCompileStats }> = [];
      for (let i = 0; i < cfg.iters; i++) {
        const t0 = performance.now();
        const br = baseNapi.compileBundleSync(code, opts);
        baseRuns.push({ wall: performance.now() - t0, stats: br.stats });
        const t1 = performance.now();
        const or = napi.compileBundleSync(code, opts);
        optRuns.push({ wall: performance.now() - t1, stats: or.stats });
      }
      baseRuns.sort((a, b) => a.wall - b.wall);
      optRuns.sort((a, b) => a.wall - b.wall);
      const bm = baseRuns[0];
      const om = optRuns[0];
      if (!bm || !om) continue;
      baseSum += bm.wall;
      optSum += om.wall;
      const fmtPair = (a: number, b: number): string => `${a.toFixed(1)}->${b.toFixed(1)}`.padStart(11);
      console.log(
        `${item.name.padEnd(28)} | ${bm.wall.toFixed(2).padStart(7)} ${om.wall.toFixed(2).padStart(7)} ` +
          `${fmtDelta(om.wall, bm.wall).padStart(8)} | ` +
          `${fmtPair(bm.stats.parseMs, om.stats.parseMs)} ${fmtPair(bm.stats.provenanceMs, om.stats.provenanceMs)} ` +
          `${fmtPair(bm.stats.adaptersMs, om.stats.adaptersMs)} ${fmtPair(bm.stats.eraseMs, om.stats.eraseMs)} ` +
          `${fmtPair(bm.stats.constFoldMs, om.stats.constFoldMs)} ${fmtPair(bm.stats.minifyMs, om.stats.minifyMs)}`,
      );
    }
    console.log("-".repeat(138));
    console.log(
      `${`CORPUS SUM (min of ${cfg.iters})`.padEnd(28)} | ${baseSum.toFixed(2).padStart(7)} ` +
        `${optSum.toFixed(2).padStart(7)} ${fmtDelta(optSum, baseSum).padStart(8)} |`,
    );
    return;
  }

  const cliBytes = fileSizeOrZero(cfg.cliPath);
  const napiBytes = fileSizeOrZero(cfg.napiPath);
  const oracleTmpDir = join(cfg.corpusDir, "rust-bench/perf-oracle");

  console.log(
    `${"BUNDLE".padEnd(28)} ${"IN KB".padStart(7)} ${"OUT KB".padStart(7)} ${"GZ KB".padStart(6)} | ` +
      `${"TOTAL".padStart(6)} ${"MIN".padStart(6)} ${"PARSE".padStart(6)} ${"PROV".padStart(6)} ` +
      `${"ADAPT".padStart(6)} ${"ERASE".padStart(6)} ${"CONST".padStart(6)} ${"MINIF".padStart(6)} | ORACLE`,
  );
  console.log("-".repeat(123));

  const bundles: BundleReport[] = [];
  const oracleChecks: Array<{ index: number; kind: "hono-only" | "hono-zod"; code: string; name: string }> = [];

  for (const item of corpus) {
    const code = readFileSync(item.path, "utf8");
    const mapPath = `${item.path}.map`;
    const map = existsSync(mapPath) ? readFileSync(mapPath, "utf8") : undefined;

    // 1 warmup iteration
    const compileOpts: NapiCompileOptions = {
      filePath: item.path,
      ...(map !== undefined ? { sourceMapJson: map } : {}),
      target: "cloudflare-workerd-v8",
    };
    let last = napi.compileBundleSync(code, compileOpts);

    const runs: Array<{ wall: number; stats: NapiCompileStats }> = [];
    for (let i = 0; i < cfg.iters; i++) {
      const t0 = performance.now();
      last = napi.compileBundleSync(code, compileOpts);
      runs.push({ wall: performance.now() - t0, stats: last.stats });
    }
    runs.sort((a, b) => a.wall - b.wall);
    const med = runs[Math.floor(runs.length / 2)];
    const minRun = runs[0];
    if (!med || !minRun) continue;

    const gzBytes = gzipSync(last.code).length;
    const report: BundleReport = {
      name: item.name,
      inputBytes: Buffer.byteLength(code, "utf8"),
      outputBytes: Buffer.byteLength(last.code, "utf8"),
      outputGzipBytes: gzBytes,
      wallMs: Number(med.wall.toFixed(2)),
      minWallMs: Number(minRun.wall.toFixed(2)),
      parseMs: med.stats.parseMs,
      provenanceMs: med.stats.provenanceMs,
      adaptersMs: med.stats.adaptersMs,
      eraseMs: med.stats.eraseMs,
      constFoldMs: med.stats.constFoldMs,
      minifyMs: med.stats.minifyMs,
      adapterSites: med.stats.adapterSites,
      deletedLibraryStatements: med.stats.deletedLibraryStatements,
      constFoldSites: med.stats.constFoldSites,
      oracle: "n/a",
    };

    if (!cfg.skipOracle && item.oracle) {
      oracleChecks.push({ index: bundles.length, kind: item.oracle, code: last.code, name: item.name });
    }
    bundles.push(report);
  }

  const oracleResults = await Promise.all(
    oracleChecks.map(async (chk) => ({
      index: chk.index,
      ok: await checkOracle(chk.kind, chk.code, chk.name, oracleTmpDir),
    })),
  );
  for (const res of oracleResults) {
    const entry = bundles[res.index];
    if (entry) entry.oracle = res.ok ? "pass" : "fail";
  }

  const totals = {
    wallMs: 0,
    minWallMs: 0,
    parseMs: 0,
    provenanceMs: 0,
    adaptersMs: 0,
    eraseMs: 0,
    constFoldMs: 0,
    minifyMs: 0,
    outputBytes: 0,
    outputGzipBytes: 0,
  };

  let oracleFailed = false;
  for (const b of bundles) {
    totals.wallMs += b.wallMs;
    totals.minWallMs += b.minWallMs;
    totals.parseMs += b.parseMs;
    totals.provenanceMs += b.provenanceMs;
    totals.adaptersMs += b.adaptersMs;
    totals.eraseMs += b.eraseMs;
    totals.constFoldMs += b.constFoldMs;
    totals.minifyMs += b.minifyMs;
    totals.outputBytes += b.outputBytes;
    totals.outputGzipBytes += b.outputGzipBytes;
    if (b.oracle === "fail") oracleFailed = true;

    console.log(
      `${b.name.padEnd(28)} ${(b.inputBytes / 1024).toFixed(1).padStart(7)} ` +
        `${(b.outputBytes / 1024).toFixed(2).padStart(7)} ${(b.outputGzipBytes / 1024).toFixed(2).padStart(6)} | ` +
        `${b.wallMs.toFixed(2).padStart(6)} ${b.minWallMs.toFixed(2).padStart(6)} ${b.parseMs.toFixed(2).padStart(6)} ` +
        `${b.provenanceMs.toFixed(2).padStart(6)} ${b.adaptersMs.toFixed(2).padStart(6)} ${b.eraseMs.toFixed(2).padStart(6)} ` +
        `${b.constFoldMs.toFixed(2).padStart(6)} ${b.minifyMs.toFixed(2).padStart(6)} | ${b.oracle.toUpperCase()}`,
    );
  }

  console.log("-".repeat(123));
  console.log(
    `${`CORPUS SUM (${bundles.length} bundles)`.padEnd(28)} ${"".padStart(7)} ` +
      `${(totals.outputBytes / 1024).toFixed(2).padStart(7)} ${(totals.outputGzipBytes / 1024).toFixed(2).padStart(6)} | ` +
      `${totals.wallMs.toFixed(2).padStart(6)} ${totals.minWallMs.toFixed(2).padStart(6)} ${totals.parseMs.toFixed(2).padStart(6)} ` +
      `${totals.provenanceMs.toFixed(2).padStart(6)} ${totals.adaptersMs.toFixed(2).padStart(6)} ${totals.eraseMs.toFixed(2).padStart(6)} ` +
      `${totals.constFoldMs.toFixed(2).padStart(6)} ${totals.minifyMs.toFixed(2).padStart(6)} |`,
  );
  console.log(
    `BINARIES: alloyc=${(cliBytes / 1024).toFixed(1)} KB (${(cliBytes / (1024 * 1024)).toFixed(2)} MB), ` +
      `alloyc.node=${(napiBytes / 1024).toFixed(1)} KB (${(napiBytes / (1024 * 1024)).toFixed(2)} MB)`,
  );

  const report: PerfReport = {
    timestamp: new Date().toISOString(),
    iters: cfg.iters,
    napiPath: cfg.napiPath,
    cliPath: cfg.cliPath,
    binaries: { cliBytes, napiBytes },
    totals: {
      wallMs: Number(totals.wallMs.toFixed(2)),
      minWallMs: Number(totals.minWallMs.toFixed(2)),
      parseMs: Number(totals.parseMs.toFixed(2)),
      provenanceMs: Number(totals.provenanceMs.toFixed(2)),
      adaptersMs: Number(totals.adaptersMs.toFixed(2)),
      eraseMs: Number(totals.eraseMs.toFixed(2)),
      constFoldMs: Number(totals.constFoldMs.toFixed(2)),
      minifyMs: Number(totals.minifyMs.toFixed(2)),
      outputBytes: totals.outputBytes,
      outputGzipBytes: totals.outputGzipBytes,
    },
    bundles,
  };

  if (cfg.comparePath) {
    const base = parseSavedReport(cfg.comparePath);
    if (base) {
      console.log(`\nCOMPARE vs ${cfg.comparePath}:`);
      const byName = new Map(base.bundles.map((b) => [b.name, b]));
      for (const cur of report.bundles) {
        const prev = byName.get(cur.name);
        if (!prev) continue;
        console.log(
          `  ${cur.name.padEnd(28)} wall: ${prev.wallMs.toFixed(2)} -> ${cur.wallMs.toFixed(2)} ms (${fmtDelta(cur.wallMs, prev.wallMs)}) | ` +
            `min: ${prev.minWallMs.toFixed(2)} -> ${cur.minWallMs.toFixed(2)} ms (${fmtDelta(cur.minWallMs, prev.minWallMs)}) | ` +
            `out: ${(prev.outputBytes / 1024).toFixed(2)} -> ${(cur.outputBytes / 1024).toFixed(2)} KB`,
        );
      }
      console.log(
        `  ${"TOTAL".padEnd(28)} wall: ${base.totals.wallMs.toFixed(2)} -> ${report.totals.wallMs.toFixed(2)} ms (${fmtDelta(report.totals.wallMs, base.totals.wallMs)}) | ` +
          `min: ${base.totals.minWallMs.toFixed(2)} -> ${report.totals.minWallMs.toFixed(2)} ms (${fmtDelta(report.totals.minWallMs, base.totals.minWallMs)})`,
      );
      console.log(
        `  ${"BINARIES".padEnd(28)} cli: ${fmtDelta(report.binaries.cliBytes, base.binaries.cliBytes)}, ` +
          `napi: ${fmtDelta(report.binaries.napiBytes, base.binaries.napiBytes)}`,
      );
    }
  }

  if (cfg.savePath) {
    mkdirSync(dirname(cfg.savePath), { recursive: true });
    writeFileSync(cfg.savePath, JSON.stringify(report, null, 2) + "\n", "utf8");
    console.log(`Saved report -> ${cfg.savePath}`);
  }

  if (oracleFailed) {
    throw new Error("One or more oracle checks failed!");
  }
}

await main();
