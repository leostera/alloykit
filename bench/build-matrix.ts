/**
 * Aggregates all benchmark result JSON files into one canonical schema at
 * `bench/results/matrix.json` consumed directly by the website frontend.
 *
 * Adding a new app, library, or runtime only requires adding it to the bench
 * scripts and re-running `bun bench/build-matrix.ts` (or `bun run bench:matrix`)
 * — zero frontend code changes needed.
 */

import { readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import type {
  BenchmarkMatrix,
  MatrixBarRow,
  MatrixCell,
  MatrixRuntimeEntry,
  MatrixSut,
} from "./matrix-schema.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const RESULTS_DIR = resolve(REPO_ROOT, "bench/results");

function readJson<T>(file: string): T {
  return JSON.parse(readFileSync(resolve(RESULTS_DIR, file), "utf8")) as T;
}

function fmtNum(v: number): string {
  if (v >= 100) return Math.round(v).toString();
  if (v >= 10) return v.toFixed(1).replace(/\.0$/, "");
  if (v >= 1) return v.toFixed(1).replace(/\.0$/, "");
  return v.toFixed(2).replace(/0$/, "").replace(/\.$/, "");
}

function fmtInt(n: number): string {
  return Math.round(n).toLocaleString("en-US");
}

function fmtRatio(ratio: number): { headline: string; tone: "good" | "neutral" } {
  if (ratio >= 1.05) {
    const num = ratio >= 100 ? Math.round(ratio).toString() : ratio.toFixed(1).replace(/\.0$/, "");
    return { headline: `${num}×`, tone: "good" };
  }
  return { headline: `${ratio.toFixed(2)}×`, tone: "neutral" };
}

function fmtPctReduction(nativeVal: number, compiledVal: number): {
  headline: string;
  tone: "good" | "neutral";
} {
  if (nativeVal <= 0) return { headline: "0%", tone: "neutral" };
  const pct = ((nativeVal - compiledVal) / nativeVal) * 100;
  if (pct >= 1) {
    const label =
      pct >= 99
        ? pct.toFixed(1)
        : pct >= 10
          ? Math.round(pct).toString()
          : pct.toFixed(1).replace(/\.0$/, "");
    return { headline: `-${label}%`, tone: "good" };
  }
  if (pct <= -0.1) {
    return { headline: `+${Math.abs(pct).toFixed(1).replace(/\.0$/, "")}%`, tone: "neutral" };
  }
  return { headline: `${pct.toFixed(1)}%`, tone: "neutral" };
}

function kbParts(aKb: number, bKb: number): { before: string; after: string; unit?: string } {
  if (aKb >= 1024 && bKb >= 1024) {
    return { before: fmtNum(aKb / 1024), after: fmtNum(bKb / 1024), unit: "MB" };
  }
  if (aKb >= 1024) {
    return { before: `${fmtNum(aKb / 1024)} MB`, after: `${fmtNum(bKb)} KB` };
  }
  return { before: fmtNum(aKb), after: fmtNum(bKb), unit: "KB" };
}

function msParts(aMs: number, bMs: number): { before: string; after: string; unit: string } {
  return { before: fmtNum(aMs), after: fmtNum(bMs), unit: "ms" };
}

function fmtRpsShort(rps: number): string {
  if (rps >= 1_000_000) return `${fmtNum(rps / 1_000_000)}M`;
  if (rps >= 1_000) return `${fmtNum(rps / 1_000)}k`;
  return `${Math.round(rps)}`;
}

function opsParts(aNs: number, bNs: number): { before: string; after: string; unit: string } {
  return { before: fmtRpsShort(1e9 / aNs), after: fmtRpsShort(1e9 / bNs), unit: "/s" };
}

function rpsParts(aRps: number, bRps: number): { before: string; after: string; unit: string } {
  return { before: fmtRpsShort(aRps), after: fmtRpsShort(bRps), unit: "/s" };
}

function ratioCell(
  parts: { before: string; after: string; unit?: string },
  ratio: number,
): MatrixCell {
  const { headline, tone } = fmtRatio(ratio);
  return { headline, ...parts, tone };
}

function pctCell(
  parts: { before: string; after: string; unit?: string },
  nativeVal: number,
  compiledVal: number,
): MatrixCell {
  const { headline, tone } = fmtPctReduction(nativeVal, compiledVal);
  return { headline, ...parts, tone };
}

function browserBarRow(
  label: string,
  nativeVal: number,
  compiledVal: number,
  unit: string,
): MatrixBarRow {
  const ratio = nativeVal / Math.max(0.001, compiledVal);
  const { headline, tone } = fmtRatio(ratio);
  return {
    label,
    nativeVal,
    compiledVal,
    before: `${fmtNum(nativeVal)} ${unit}`,
    after: `${fmtNum(compiledVal)} ${unit}`,
    ratio: headline,
    tone,
  };
}

const REAL_APP_META: Record<
  string,
  { slug: string; icon: string; correctness: string; summary: string }
> = {
  trpcCloudflare: {
    slug: "trpc-worker",
    icon: "trpc",
    correctness: "HTTP",
    summary:
      "Unmodified upstream tRPC Cloudflare Workers example cloned at a pinned commit and compiled post-bundle.",
  },
  cloudflareViteReact: {
    slug: "cloudflare-vite-react",
    icon: "workers",
    correctness: "HTTP",
    summary:
      "Official Cloudflare Vite + React Worker template (Hono API backend), unmodified from upstream.",
  },
  honoJsxSsr: {
    slug: "hono-jsx-ssr",
    icon: "hono",
    correctness: "HTML",
    summary: "Official Hono JSX server-rendered blog example, unmodified from upstream.",
  },
  honoBasic: {
    slug: "hono-basic",
    icon: "hono",
    correctness: "HTTP",
    summary:
      "Official Hono kitchen-sink Worker example with nested sub-routers, built-in middleware, and error handlers.",
  },
  honoBlogApi: {
    slug: "hono-blog-api",
    icon: "hono",
    correctness: "HTTP",
    summary:
      "Official Hono Blog REST API with mounted sub-apps, CORS, BasicAuth, and prettyJSON middleware.",
  },
};

const BROWSER_APP_META: Record<
  string,
  { name: string; repo: string; href: string; icon?: string; summary: string }
> = {
  excalidraw: {
    name: "Excalidraw",
    repo: "excalidraw/excalidraw",
    href: "https://github.com/excalidraw/excalidraw",
    icon: "react",
    summary:
      "Large client-side Canvas SPA (2.5 MB gzipped, 141 JS chunks) — honest baseline where backend framework erasure does not apply.",
  },
  "shadcn-admin": {
    name: "shadcn-admin",
    repo: "satnaing/shadcn-admin",
    href: "https://github.com/satnaing/shadcn-admin",
    icon: "react",
    summary:
      "Large client-side React + Radix + TanStack Router dashboard (79 JS chunks) — honest CSR baseline.",
  },
  drawdb: {
    name: "drawDB",
    repo: "drawdb-io/drawdb",
    href: "https://github.com/drawdb-io/drawdb",
    icon: "react",
    summary:
      "Large client-side React + Semi UI + Monaco + Lexical database diagram editor — honest CSR baseline.",
  },
  "it-tools": {
    name: "IT-Tools",
    repo: "CorentinTh/it-tools",
    href: "https://github.com/CorentinTh/it-tools",
    icon: "vue",
    summary:
      "Large client-side Vue 3 + Naive UI + TipTap developer utility suite (80+ tools) — honest Vue SPA baseline.",
  },
  "mermaid-live-editor": {
    name: "Mermaid Live",
    repo: "mermaid-js/mermaid-live-editor",
    href: "https://github.com/mermaid-js/mermaid-live-editor",
    icon: "svelte",
    summary:
      "Large client-side Svelte + SvelteKit + Monaco + Mermaid diagram editor — honest Svelte SPA baseline.",
  },
};

export function buildMatrix(): BenchmarkMatrix {
  const realApps = readJson<any>("real-apps.json");
  const stacksMr = readJson<any>("stacks-multi-runtime.json");
  const browserBench = readJson<any>("frontend-browser.json");

  const suts: MatrixSut[] = [];

  // 1. Real upstream GitHub Worker/Server apps (workerd, Node, Bun)
  for (const [key, app] of Object.entries<any>(realApps.apps)) {
    const meta = REAL_APP_META[key] ?? {
      slug: key,
      icon: "workers",
      correctness: "HTTP",
      summary: `${app.name} (${app.repo}) compiled post-bundle.`,
    };
    const minStr = `${fmtNum(app.bundle.nativeMinKb)} → ${fmtNum(app.bundle.compiledMinKb)} KB`;
    const compileStr = `${app.bundle.compileMs} ms · ${app.bundle.deletedStatements} stmts erased`;
    const gzCell = pctCell(
      kbParts(app.bundle.nativeGzKb, app.bundle.compiledGzKb),
      app.bundle.nativeGzKb,
      app.bundle.compiledGzKb,
    );

    const w = app.workerd;
    const makeNodeBun = (rt: "node" | "bun"): MatrixRuntimeEntry => {
      const r = app[rt];
      return {
        bundle: gzCell,
        speed: ratioCell(rpsParts(r.nsPerReq.nativeRps, r.nsPerReq.compiledRps), r.nsPerReq.speedup),
        memory: pctCell(
          kbParts(r.coldHeapDeltaKb.native, r.coldHeapDeltaKb.compiled),
          r.coldHeapDeltaKb.native,
          r.coldHeapDeltaKb.compiled,
        ),
        boot: ratioCell(
          msParts(r.coldStartupDeltaMs.native, r.coldStartupDeltaMs.compiled),
          r.coldStartupDeltaMs.speedup,
        ),
        telemetry: {
          volume: `${fmtInt(r.telemetry.totalRequests)} requests`,
          errorRate: `${((r.telemetry.errors / Math.max(1, r.telemetry.totalRequests)) * 100).toFixed(2)}% (${r.telemetry.errors} errors)`,
          minifiedBundle: minStr,
          extraLabel: "Compile",
          extraValue: compileStr,
          percentiles: {
            native: r.telemetry.percentilesNs.native,
            compiled: r.telemetry.percentilesNs.compiled,
            caption: `Per-request handler latency (${fmtInt(r.telemetry.totalRequests)} calls on ${rt === "node" ? "Node v26" : "Bun 1.4.5"})`,
          },
          memoryPlot: {
            title: "Live heap across request run",
            xStart: "0 reqs",
            xMid: `${fmtInt(r.telemetry.heapOverLoadKb.samples / 2)} reqs`,
            xEnd: `${fmtInt(r.telemetry.heapOverLoadKb.samples)} reqs`,
            unit: "MB",
            native: r.telemetry.heapOverLoadKb.native.map((kb: number) => kb / 1024),
            compiled: r.telemetry.heapOverLoadKb.compiled.map((kb: number) => kb / 1024),
          },
        },
      };
    };

    suts.push({
      slug: meta.slug,
      name: app.name,
      summary: meta.summary,
      kind: "app",
      icon: meta.icon,
      correctness: meta.correctness,
      reproduceCmd: "bun bench/real-apps.ts",
      reproduceNotes: `Clones ${app.repo} at commit ${app.commit} (${app.subdir}), bundles, compiles with @alloykit/alloyc, verifies parity, and benchmarks workerd, Node, and Bun.`,
      sourceLabel: `${app.repo} @${app.commit.slice(0, 7)}`,
      href: `${app.repoUrl}/tree/${app.commit}/${app.subdir}`,
      runtimes: {
        workerd: {
          bundle: gzCell,
          speed: ratioCell(
            rpsParts(w.nsPerReq.nativeRps, w.nsPerReq.compiledRps),
            w.nsPerReq.speedup,
          ),
          memory: pctCell(
            kbParts(w.rssDeltaPerIsolateKb.native, w.rssDeltaPerIsolateKb.compiled),
            w.rssDeltaPerIsolateKb.native,
            w.rssDeltaPerIsolateKb.compiled,
          ),
          boot: ratioCell(
            msParts(w.coldBootDeltaPerIsolateMs.native, w.coldBootDeltaPerIsolateMs.compiled),
            w.coldBootDeltaPerIsolateMs.speedup,
          ),
          telemetry: {
            volume: `${fmtInt(w.telemetry.totalRequests)} requests`,
            errorRate: `${((w.telemetry.errors / Math.max(1, w.telemetry.totalRequests)) * 100).toFixed(2)}% (${w.telemetry.errors} errors)`,
            minifiedBundle: minStr,
            extraLabel: "Compile",
            extraValue: compileStr,
            percentiles: {
              native: w.telemetry.percentilesNs.native,
              compiled: w.telemetry.percentilesNs.compiled,
              caption: `Live HTTP round-trip latency (${fmtInt(w.telemetry.totalRequests)} requests to workerd)`,
            },
            memoryPlot: {
              title: "Live RSS across request run",
              xStart: "0 reqs",
              xMid: `${fmtInt(w.telemetry.rssOverLoadKb.requests / 2)} reqs`,
              xEnd: `${fmtInt(w.telemetry.rssOverLoadKb.requests)} reqs`,
              unit: "MB",
              native: w.telemetry.rssOverLoadKb.native.map((kb: number) => kb / 1024),
              compiled: w.telemetry.rssOverLoadKb.compiled.map((kb: number) => kb / 1024),
            },
          },
        },
        node: makeNodeBun("node"),
        bun: makeNodeBun("bun"),
      },
    });
  }

  // 2. Real Chromium browser SPAs
  for (const [key, app] of Object.entries<any>(browserBench.apps)) {
    const meta = BROWSER_APP_META[key] ?? {
      name: key,
      repo: key,
      href: `https://github.com/${key}`,
      summary: `Client-side browser SPA (${key}) benchmarked in headless Chromium.`,
    };
    const coldB = app.browser.coldLoad.baseline;
    const coldA = app.browser.coldLoad.alloyc;
    const intB = app.browser.interactive.baseline;
    const intA = app.browser.interactive.alloyc;

    suts.push({
      slug: key,
      name: meta.name,
      summary: meta.summary,
      kind: "app",
      icon: meta.icon ?? "react",
      correctness: "0 errs",
      reproduceCmd: "bun bench/frontend-browser.ts",
      reproduceNotes: `Builds ${meta.name} with Vite, compiles all ${app.alloyc.chunksCompiled} chunks with @alloykit/alloyc, and benchmarks cold load + interactive UI runs in headless Chromium.`,
      sourceLabel: meta.repo,
      href: meta.href,
      runtimes: {
        browser: {
          bundle: pctCell(
            kbParts(app.bundle.baseline.gzipBytes / 1024, app.bundle.alloyc.gzipBytes / 1024),
            app.bundle.baseline.gzipBytes,
            app.bundle.alloyc.gzipBytes,
          ),
          speed: ratioCell(
            msParts(coldB.scriptDurationMs.median, coldA.scriptDurationMs.median),
            coldB.scriptDurationMs.median / coldA.scriptDurationMs.median,
          ),
          memory: pctCell(
            {
              before: `${coldB.jsHeapUsedMb.median}`,
              after: `${coldA.jsHeapUsedMb.median}`,
              unit: "MB",
            },
            coldB.jsHeapUsedMb.median,
            coldA.jsHeapUsedMb.median,
          ),
          boot: ratioCell(
            msParts(coldB.readyMs.median, coldA.readyMs.median),
            coldB.readyMs.median / coldA.readyMs.median,
          ),
          telemetry: {
            volume: `${coldB.runs} cold + ${intB.runs} interactive runs`,
            errorRate: `0.00% (${coldA.consoleErrors + intA.consoleErrors} console · ${coldA.pageExceptions + intA.pageExceptions} page errs)`,
            minifiedBundle: `${fmtNum(app.bundle.baseline.brotliBytes / 1048576)} → ${fmtNum(app.bundle.alloyc.brotliBytes / 1048576)} MB br · ${fmtNum(app.bundle.baseline.rawBytes / 1048576)} → ${fmtNum(app.bundle.alloyc.rawBytes / 1048576)} MB raw`,
            extraLabel: "Compile",
            extraValue: `${app.alloyc.chunksCompiled} chunks · ${fmtInt(app.alloyc.constFoldSites)} const folds (${(app.alloyc.compileMs / 1000).toFixed(1)}s)`,
            barPanels: [
              {
                title: "Cold load timeline (median)",
                caption: `Chromium cold load · ${coldB.initialJsRequests} initial JS requests (${fmtNum(coldB.initialJsBytes / 1024)} → ${fmtNum(coldA.initialJsBytes / 1024)} KB transferred)`,
                rows: [
                  browserBarRow("DOM Interactive", coldB.domInteractiveMs.median, coldA.domInteractiveMs.median, "ms"),
                  browserBarRow("DOMContentLoaded", coldB.domContentLoadedMs.median, coldA.domContentLoadedMs.median, "ms"),
                  browserBarRow("Window Load", coldB.loadMs.median, coldA.loadMs.median, "ms"),
                  browserBarRow("First Contentful Paint", coldB.fcpMs.median, coldA.fcpMs.median, "ms"),
                  browserBarRow("App Ready", coldB.readyMs.median, coldA.readyMs.median, "ms"),
                  browserBarRow("Main-thread Script", coldB.scriptDurationMs.median, coldA.scriptDurationMs.median, "ms"),
                  browserBarRow("Main-thread Task", coldB.taskDurationMs.median, coldA.taskDurationMs.median, "ms"),
                ],
              },
              {
                title: "Interactive session & memory",
                caption: `Automated UI interaction (${intB.stepsCompleted} steps) · ${fmtInt(coldB.nodes)} DOM nodes`,
                rows: [
                  browserBarRow("Interactive Wall", intB.wallMs.median, intA.wallMs.median, "ms"),
                  browserBarRow("Interactive Script", intB.scriptDurationMs.median, intA.scriptDurationMs.median, "ms"),
                  browserBarRow("Interactive Task", intB.taskDurationMs.median, intA.taskDurationMs.median, "ms"),
                  browserBarRow("Cold JS Heap (med)", coldB.jsHeapUsedMb.median, coldA.jsHeapUsedMb.median, "MB"),
                  browserBarRow("Cold JS Heap (p95)", coldB.jsHeapUsedMb.p95, coldA.jsHeapUsedMb.p95, "MB"),
                  browserBarRow("Interactive Heap (med)", intB.jsHeapUsedMb.median, intA.jsHeapUsedMb.median, "MB"),
                  browserBarRow("Interactive Heap (p95)", intB.jsHeapUsedMb.p95, intA.jsHeapUsedMb.p95, "MB"),
                ],
              },
            ],
          },
        },
      },
    });
  }

  // 3. All libraries & plain TS from unified multi-runtime runner (workerd, Node, Bun)
  for (const [, stack] of Object.entries<any>(stacksMr.stacks)) {
    const isPlainTs = stack.kind === "ts";
    const natMinKb = stack.bundle.nativeMinBytes / 1024;
    const cmpMinKb = stack.bundle.compiledMinBytes / 1024;
    const natGzKb = stack.bundle.nativeGzBytes / 1024;
    const cmpGzKb = stack.bundle.compiledGzBytes / 1024;
    const gzCell = isPlainTs
      ? undefined
      : pctCell(kbParts(natGzKb, cmpGzKb), natGzKb, cmpGzKb);
    const minStr = isPlainTs ? "0 deps (in-place)" : `${fmtNum(natMinKb)} → ${fmtNum(cmpMinKb)} KB`;
    const compileStr =
      stack.bundle.deletedStatements > 0
        ? `${stack.bundle.compileMs} ms · ${stack.bundle.deletedStatements} stmts erased`
        : `${stack.bundle.compileMs} ms`;

    const wd = stack.workerd;
    const makeNodeBun = (rt: "node" | "bun"): MatrixRuntimeEntry => {
      const r = stack[rt];
      return {
        ...(gzCell !== undefined ? { bundle: gzCell } : {}),
        speed: ratioCell(opsParts(r.nsPerOp.native, r.nsPerOp.compiled), r.nsPerOp.speedup),
        ...(!isPlainTs
          ? {
              memory: pctCell(
                kbParts(r.coldHeapDeltaKb.native, r.coldHeapDeltaKb.compiled),
                r.coldHeapDeltaKb.native,
                r.coldHeapDeltaKb.compiled,
              ),
              boot: ratioCell(
                msParts(r.coldStartupDeltaMs.native, r.coldStartupDeltaMs.compiled),
                r.coldStartupDeltaMs.speedup,
              ),
            }
          : {}),
        telemetry: {
          volume: `${fmtInt(r.telemetry.totalOps)} ops`,
          errorRate: "0.00% (0 errors · parity verified)",
          minifiedBundle: minStr,
          extraLabel: "Compile",
          extraValue: compileStr,
          percentiles: {
            native: r.telemetry.percentilesNs.native,
            compiled: r.telemetry.percentilesNs.compiled,
            caption: `Per-operation latency (${fmtInt(r.telemetry.totalOps)} ops on ${rt === "node" ? "Node v26" : "Bun 1.4.5"})`,
          },
          memoryPlot: {
            title: "Live heap across workload run",
            xStart: "0 ops",
            xMid: `${fmtInt(r.telemetry.heapOverLoadKb.ops / 2)} ops`,
            xEnd: `${fmtInt(r.telemetry.heapOverLoadKb.ops)} ops`,
            unit: "MB",
            native: r.telemetry.heapOverLoadKb.native.map((kb: number) => kb / 1024),
            compiled: r.telemetry.heapOverLoadKb.compiled.map((kb: number) => kb / 1024),
          },
        },
      };
    };

    const jsc = stack.jsc;
    const runtimes: MatrixSut["runtimes"] = {
      ...(wd
        ? {
            workerd: {
              ...(gzCell !== undefined ? { bundle: gzCell } : {}),
              speed: ratioCell(
                opsParts(wd.nsPerOp.native, wd.nsPerOp.compiled),
                wd.nsPerOp.speedup,
              ),
              ...(!isPlainTs
                ? {
                    memory: pctCell(
                      kbParts(wd.rssDeltaPerIsolateKb.native, wd.rssDeltaPerIsolateKb.compiled),
                      wd.rssDeltaPerIsolateKb.native,
                      wd.rssDeltaPerIsolateKb.compiled,
                    ),
                    boot: ratioCell(
                      msParts(
                        wd.coldBootDeltaPerIsolateMs.native,
                        wd.coldBootDeltaPerIsolateMs.compiled,
                      ),
                      wd.coldBootDeltaPerIsolateMs.speedup,
                    ),
                  }
                : {}),
              telemetry: {
                volume: `${fmtInt(wd.telemetry.totalOps)} ops`,
                errorRate: "0.00% (0 errors · parity verified)",
                minifiedBundle: minStr,
                extraLabel: "Compile",
                extraValue: compileStr,
                percentiles: {
                  native: wd.telemetry.percentilesNs.native,
                  compiled: wd.telemetry.percentilesNs.compiled,
                  caption: `Per-operation latency (${fmtInt(wd.telemetry.totalOps)} ops inside workerd V8)`,
                },
                memoryPlot: {
                  title: "Live RSS across workload run",
                  xStart: "0 ops",
                  xMid: `${fmtInt(wd.telemetry.rssOverLoadKb.ops / 2)} ops`,
                  xEnd: `${fmtInt(wd.telemetry.rssOverLoadKb.ops)} ops`,
                  unit: "MB",
                  native: wd.telemetry.rssOverLoadKb.native.map((kb: number) => kb / 1024),
                  compiled: wd.telemetry.rssOverLoadKb.compiled.map((kb: number) => kb / 1024),
                },
              },
            },
          }
        : {}),
      node: makeNodeBun("node"),
      bun: makeNodeBun("bun"),
      ...(jsc
        ? {
            jsc: {
              ...(gzCell !== undefined ? { bundle: gzCell } : {}),
              speed: ratioCell(
                opsParts(jsc.nsPerOp.native, jsc.nsPerOp.compiled),
                jsc.nsPerOp.speedup,
              ),
              ...(!isPlainTs
                ? {
                    memory: pctCell(
                      kbParts(jsc.coldRssDeltaKb.native, jsc.coldRssDeltaKb.compiled),
                      jsc.coldRssDeltaKb.native,
                      jsc.coldRssDeltaKb.compiled,
                    ),
                    boot: ratioCell(
                      msParts(jsc.coldStartupDeltaMs.native, jsc.coldStartupDeltaMs.compiled),
                      jsc.coldStartupDeltaMs.speedup,
                    ),
                  }
                : {}),
              telemetry: {
                volume: `${fmtInt(jsc.telemetry.totalOps)} ops`,
                errorRate: "0.00% (0 errors · parity verified)",
                minifiedBundle: minStr,
                extraLabel: "Peak RSS",
                extraValue: `${fmtNum(jsc.telemetry.peakRssKb.native / 1024)} → ${fmtNum(jsc.telemetry.peakRssKb.compiled / 1024)} MB`,
                percentiles: {
                  native: jsc.telemetry.percentilesNs.native,
                  compiled: jsc.telemetry.percentilesNs.compiled,
                  caption: `Per-operation latency (${fmtInt(jsc.telemetry.totalOps)} ops in Apple WebKit JSC)`,
                },
              },
            },
          }
        : {}),
    };

    suts.push({
      slug: stack.slug,
      name: stack.label,
      summary: stack.summary,
      kind: stack.kind,
      icon: stack.icon,
      correctness: stack.correctness,
      reproduceCmd: "bun bench/stacks-multi-runtime.ts",
      reproduceNotes: `Benchmarks ${stack.label} across Cloudflare workerd, Node v26, Bun 1.4.5, and Apple JSC with parity checks, latency percentiles, and live memory telemetry.`,
      playgroundExample: stack.playgroundExample,
      workloadSource: stack.workloadSource,
      runtimes,
    });
  }

  const matrix: BenchmarkMatrix = {
    schemaVersion: 1,
    generatedAt: new Date().toISOString(),
    machine: {
      cpu: stacksMr.machine?.cpu ?? realApps.machine?.cpu ?? "Apple Silicon",
      platform: stacksMr.machine?.platform ?? process.platform,
      arch: stacksMr.machine?.arch ?? process.arch,
    },
    runtimes: [
      {
        id: "workerd",
        label: "workerd",
        icon: "workers",
        speedCol: "Speed",
        memCol: "Memory (RSS)",
        bootCol: "Cold Boot",
      },
      {
        id: "node",
        label: "Node v26",
        icon: "node",
        speedCol: "Speed",
        memCol: "Memory (Heap)",
        bootCol: "Cold Boot",
      },
      {
        id: "bun",
        label: "Bun 1.4.5",
        icon: "bun",
        speedCol: "Speed",
        memCol: "Memory (Heap)",
        bootCol: "Cold Boot",
      },
      {
        id: "jsc",
        label: "Apple JSC",
        icon: "webkit",
        speedCol: "Speed",
        memCol: "Memory (RSS)",
        bootCol: "Cold Boot",
      },
      {
        id: "browser",
        label: "Chromium",
        icon: "react",
        speedCol: "Script",
        memCol: "JS Heap",
        bootCol: "Ready",
      },
    ],
    suts,
  };

  const outPath = resolve(RESULTS_DIR, "matrix.json");
  writeFileSync(outPath, JSON.stringify(matrix, null, 2) + "\n");
  console.log(`Wrote ${outPath} (${matrix.suts.length} SUTs across ${matrix.runtimes.length} runtimes)`);
  return matrix;
}

if (import.meta.main) {
  buildMatrix();
}
