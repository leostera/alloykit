import { useEffect, useState, type MouseEvent } from "react";
import type {
  BenchmarkMatrix,
  MatrixBarPanel,
  MatrixCell,
  MatrixMemoryPlot,
  MatrixPercentilesNs,
  MatrixRuntimeId,
  MatrixSut,
} from "../../../bench/matrix-schema";
import rawMatrix from "../../../bench/results/matrix.json";
import { BrandIcon, type BrandIconId } from "./brandIcons";

const MATRIX = rawMatrix as unknown as BenchmarkMatrix;
const VALID_RUNTIMES = new Set<MatrixRuntimeId>(MATRIX.runtimes.map((r) => r.id));

function fmtNum(v: number): string {
  if (v >= 100) return Math.round(v).toString();
  if (v >= 10) return v.toFixed(1).replace(/\.0$/, "");
  if (v >= 1) return v.toFixed(1).replace(/\.0$/, "");
  return v.toFixed(2).replace(/0$/, "").replace(/\.$/, "");
}

function fmtNs(ns: number): string {
  if (ns >= 1_000_000) return `${fmtNum(ns / 1_000_000)} ms`;
  if (ns >= 1_000) return `${fmtNum(ns / 1_000)} µs`;
  return `${fmtNum(ns)} ns`;
}

function fmtRatio(ratio: number): { headline: string; tone: "good" | "neutral" } {
  if (ratio >= 1.05) {
    const num = ratio >= 100 ? Math.round(ratio).toString() : ratio.toFixed(1).replace(/\.0$/, "");
    return { headline: `${num}×`, tone: "good" };
  }
  return { headline: `${ratio.toFixed(2)}×`, tone: "neutral" };
}

function buildReproducePrompt(row: MatrixSut, runtimeLabel: string): string {
  const lines = [
    `Reproduce the AlloyKit benchmark for "${row.name}" on ${runtimeLabel}:`,
    ``,
    `1. Clone https://github.com/leostera/alloykit (shallow clone is fine) and run \`bun install\`.`,
    `2. Run \`${row.reproduceCmd}\` (uses the \`@alloykit/alloyc\` CLI — no compiler source build needed).`,
    `3. Run \`bun bench/build-matrix.ts\` to regenerate \`bench/results/matrix.json\`.`,
    `4. Verify:`,
    `   - Output parity passes (0 errors / mismatches).`,
    `   - Gzipped & minified bundle size, latency percentiles (p50–p99.9), live memory during the run, and cold boot.`,
    ``,
    `Context: ${row.reproduceNotes}`,
  ];
  if (row.href) {
    lines.push(`Upstream source: ${row.href}`);
  }
  return lines.join("\n");
}

function readBenchUrlState(): { runtime: MatrixRuntimeId; sutSlug: string | null } {
  const fallbackRt: MatrixRuntimeId = MATRIX.runtimes[0]?.id ?? "workerd";
  if (typeof window === "undefined") return { runtime: fallbackRt, sutSlug: null };
  const params = new URLSearchParams(window.location.search);
  const rtParam = params.get("runtime") as MatrixRuntimeId | null;
  const runtime: MatrixRuntimeId =
    rtParam && VALID_RUNTIMES.has(rtParam) ? rtParam : fallbackRt;

  const match = window.location.pathname.match(/^\/benchmarks\/([^/]+)\/?$/);
  const rawSlug = match?.[1] ? decodeURIComponent(match[1]) : null;
  const sut = rawSlug ? MATRIX.suts.find((r) => r.slug === rawSlug) : undefined;
  return {
    runtime:
      sut && !sut.runtimes[runtime]
        ? ((Object.keys(sut.runtimes)[0] as MatrixRuntimeId) ?? runtime)
        : runtime,
    sutSlug: sut ? sut.slug : null,
  };
}

function MetricCellView({ cell }: { cell?: MatrixCell }) {
  if (!cell) {
    return <span className="umatrix-dash">—</span>;
  }
  return (
    <div className="umatrix-cell">
      <span className={`umatrix-headline${cell.tone === "neutral" ? " is-neutral" : ""}`}>
        {cell.headline}
      </span>
      <span className="umatrix-pair">
        <span className="umatrix-before">{cell.before}</span>
        <span className="umatrix-arrow" aria-hidden="true">
          →
        </span>
        <span className="umatrix-after">
          {cell.after}
          {cell.unit ? `${cell.unit === "/s" ? "" : " "}${cell.unit}` : ""}
        </span>
      </span>
    </div>
  );
}

function MetricBarPanelView({ panel }: { panel: MatrixBarPanel }) {
  return (
    <div className="umatrix-viz-box">
      <div className="umatrix-viz-head">
        <span className="umatrix-subhead">{panel.title}</span>
        <span className="umatrix-viz-legend">
          <i className="is-native" /> Native <i className="is-compiled" /> AlloyKit
        </span>
      </div>
      <div className="umatrix-pct-list">
        {panel.rows.map((r) => {
          const rowMax = Math.max(0.001, r.nativeVal, r.compiledVal);
          const nPct = Math.max(3, (r.nativeVal / rowMax) * 100);
          const cPct = Math.max(3, (r.compiledVal / rowMax) * 100);
          return (
            <div key={r.label} className="umatrix-pct-row is-wide">
              <span className="umatrix-pct-key">{r.label}</span>
              <div className="umatrix-pct-bars">
                <div className="umatrix-pct-bar is-native" style={{ width: `${nPct}%` }} />
                <div className="umatrix-pct-bar is-compiled" style={{ width: `${cPct}%` }} />
              </div>
              <span className="umatrix-pct-nums">
                <span className="umatrix-before">{r.before}</span>
                <span className="umatrix-arrow">→</span>
                <span className="umatrix-after">{r.after}</span>
              </span>
              <span className={`umatrix-pct-ratio${r.tone === "neutral" ? " is-neutral" : ""}`}>
                {r.ratio}
              </span>
            </div>
          );
        })}
      </div>
      {panel.caption && <div className="umatrix-viz-cap">{panel.caption}</div>}
    </div>
  );
}

function LatencyPercentilesView({
  data,
}: {
  data: { readonly native: MatrixPercentilesNs; readonly compiled: MatrixPercentilesNs; readonly caption: string };
}) {
  const rows: readonly { label: string; n: number; c: number }[] = [
    { label: "p50", n: data.native.p50, c: data.compiled.p50 },
    { label: "p90", n: data.native.p90, c: data.compiled.p90 },
    { label: "p95", n: data.native.p95, c: data.compiled.p95 },
    { label: "p99", n: data.native.p99, c: data.compiled.p99 },
    { label: "p99.9", n: data.native.p999, c: data.compiled.p999 },
  ];
  const maxVal = Math.max(1, ...rows.flatMap((r) => [r.n, r.c]));

  return (
    <div className="umatrix-viz-box">
      <div className="umatrix-viz-head">
        <span className="umatrix-subhead">Latency percentiles</span>
        <span className="umatrix-viz-legend">
          <i className="is-native" /> Native <i className="is-compiled" /> AlloyKit
        </span>
      </div>
      <div className="umatrix-pct-list">
        {rows.map((r) => {
          const ratio = r.n / Math.max(1, r.c);
          const { headline, tone } = fmtRatio(ratio);
          const nPct = Math.max(2, (r.n / maxVal) * 100);
          const cPct = Math.max(2, (r.c / maxVal) * 100);
          return (
            <div key={r.label} className="umatrix-pct-row">
              <span className="umatrix-pct-key">{r.label}</span>
              <div className="umatrix-pct-bars">
                <div className="umatrix-pct-bar is-native" style={{ width: `${nPct}%` }} />
                <div className="umatrix-pct-bar is-compiled" style={{ width: `${cPct}%` }} />
              </div>
              <span className="umatrix-pct-nums">
                <span className="umatrix-before">{fmtNs(r.n)}</span>
                <span className="umatrix-arrow">→</span>
                <span className="umatrix-after">{fmtNs(r.c)}</span>
              </span>
              <span className={`umatrix-pct-ratio${tone === "neutral" ? " is-neutral" : ""}`}>
                {headline}
              </span>
            </div>
          );
        })}
      </div>
      <div className="umatrix-viz-cap">{data.caption}</div>
    </div>
  );
}

function MemoryPlotView({ plot }: { plot: MatrixMemoryPlot }) {
  const W = 420;
  const H = 148;
  const padL = 50;
  const padR = 56;
  const padT = 14;
  const padB = 26;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;

  const n = Math.max(plot.native.length, plot.compiled.length);
  const rawMax = Math.max(0.1, ...plot.native, ...plot.compiled);
  const maxV = rawMax * 1.12;
  const xAt = (i: number) => padL + (n > 1 ? (i / (n - 1)) * plotW : plotW / 2);
  const yAt = (v: number) => padT + plotH - (v / maxV) * plotH;

  const natPts = plot.native.map((v, i) => `${xAt(i).toFixed(1)},${yAt(v).toFixed(1)}`).join(" ");
  const cmpPts = plot.compiled.map((v, i) => `${xAt(i).toFixed(1)},${yAt(v).toFixed(1)}`).join(" ");
  const natLast = plot.native[plot.native.length - 1] ?? 0;
  const cmpLast = plot.compiled[plot.compiled.length - 1] ?? 0;
  const yTicks = [0, maxV / 2, maxV];

  const natEndY = yAt(natLast);
  const rawCmpEndY = yAt(cmpLast);
  const cmpEndY =
    Math.abs(rawCmpEndY - natEndY) < 13
      ? rawCmpEndY >= natEndY
        ? natEndY + 13
        : natEndY - 13
      : rawCmpEndY;

  return (
    <div className="umatrix-viz-box">
      <div className="umatrix-viz-head">
        <span className="umatrix-subhead">{plot.title}</span>
        <span className="umatrix-viz-legend">
          <i className="is-native" /> Native <i className="is-compiled" /> AlloyKit
        </span>
      </div>
      <svg viewBox={`0 0 ${W} ${H}`} className="umatrix-hist-svg" role="img" aria-label={plot.title}>
        {yTicks.map((tv, idx) => {
          const y = yAt(tv);
          return (
            <g key={idx}>
              <line
                x1={padL}
                y1={y}
                x2={padL + plotW}
                y2={y}
                stroke={idx === 0 ? "rgba(22,29,33,0.22)" : "rgba(22,29,33,0.09)"}
                strokeDasharray={idx === 0 ? undefined : "3 3"}
              />
              <text
                x={padL - 7}
                y={y + 3.5}
                textAnchor="end"
                fontSize="10"
                fill="#5d6b73"
                fontFamily="monospace"
              >
                {fmtNum(tv)} {plot.unit}
              </text>
            </g>
          );
        })}
        <polyline
          fill="none"
          stroke="#8a969c"
          strokeWidth="2.2"
          strokeLinejoin="round"
          points={natPts}
        />
        <polyline
          fill="none"
          stroke="#157a46"
          strokeWidth="2.4"
          strokeLinejoin="round"
          points={cmpPts}
        />
        <circle cx={xAt(plot.native.length - 1)} cy={natEndY} r="3.2" fill="#8a969c" />
        <circle cx={xAt(plot.compiled.length - 1)} cy={rawCmpEndY} r="3.4" fill="#157a46" />
        <text
          x={padL + plotW + 6}
          y={natEndY + 3.5}
          fontSize="10.5"
          fontWeight="700"
          fill="#5d6b73"
          fontFamily="monospace"
        >
          {fmtNum(natLast)} {plot.unit}
        </text>
        <text
          x={padL + plotW + 6}
          y={cmpEndY + 3.5}
          fontSize="10.5"
          fontWeight="700"
          fill="#157a46"
          fontFamily="monospace"
        >
          {fmtNum(cmpLast)} {plot.unit}
        </text>
        <text x={padL} y={H - 6} textAnchor="start" fontSize="10" fill="#5d6b73" fontFamily="monospace">
          {plot.xStart}
        </text>
        <text
          x={padL + plotW / 2}
          y={H - 6}
          textAnchor="middle"
          fontSize="10"
          fill="#5d6b73"
          fontFamily="monospace"
        >
          {plot.xMid}
        </text>
        <text
          x={padL + plotW}
          y={H - 6}
          textAnchor="end"
          fontSize="10"
          fill="#5d6b73"
          fontFamily="monospace"
        >
          {plot.xEnd}
        </text>
      </svg>
    </div>
  );
}

function ReproduceIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <rect x="1.5" y="2.5" width="13" height="11" rx="2" stroke="currentColor" strokeWidth="1.4" />
      <path
        d="M4.5 6.2 6.8 8 4.5 9.8M8.2 9.8h3.1"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function LinkIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <path
        d="M6.7 9.3a3 3 0 0 0 4.2 0l2-2a3 3 0 0 0-4.2-4.2L7.6 4.2M9.3 6.7a3 3 0 0 0-4.2 0l-2 2a3 3 0 0 0 4.2 4.2l1.1-1.1"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function CheckIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <path
        d="M3.2 8.4 6.5 11.7 13 4.8"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

interface UnifiedBenchmarkMatrixProps {
  syncUrl?: boolean;
  onOpenPlaygroundExample?: (e: MouseEvent<HTMLAnchorElement>, exampleId: string) => void;
  onCopy?: (text: string, message: string) => void;
}

export function UnifiedBenchmarkMatrix({
  syncUrl = false,
  onOpenPlaygroundExample,
  onCopy,
}: UnifiedBenchmarkMatrixProps) {
  const initial = syncUrl
    ? readBenchUrlState()
    : { runtime: (MATRIX.runtimes[0]?.id ?? "workerd") as MatrixRuntimeId, sutSlug: null };
  const [runtime, setRuntime] = useState<MatrixRuntimeId>(initial.runtime);
  const [selectedSlug, setSelectedSlug] = useState<string | null>(initial.sutSlug);
  const [copiedPromptSlug, setCopiedPromptSlug] = useState<string | null>(null);
  const [copiedLinkSlug, setCopiedLinkSlug] = useState<string | null>(null);

  useEffect(() => {
    if (!syncUrl) return;
    const onPop = () => {
      const next = readBenchUrlState();
      setRuntime(next.runtime);
      setSelectedSlug(next.sutSlug);
    };
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, [syncUrl]);

  function pushBenchUrl(nextSlug: string | null, nextRuntime: MatrixRuntimeId) {
    if (typeof window === "undefined") return;
    if (!syncUrl && !nextSlug) return;
    const base = nextSlug ? `/benchmarks/${encodeURIComponent(nextSlug)}` : "/benchmarks";
    const qs = nextSlug || nextRuntime !== "workerd" ? `?runtime=${nextRuntime}` : "";
    window.history.pushState(null, "", `${base}${qs}`);
  }

  function selectRuntime(nextRt: MatrixRuntimeId) {
    setRuntime(nextRt);
    if (selectedSlug) {
      const cur = MATRIX.suts.find((r) => r.slug === selectedSlug);
      const keepOpen = Boolean(cur?.runtimes[nextRt]);
      const nextSlug = keepOpen ? selectedSlug : null;
      setSelectedSlug(nextSlug);
      if (syncUrl) pushBenchUrl(nextSlug, nextRt);
    } else if (syncUrl) {
      pushBenchUrl(null, nextRt);
    }
  }

  function toggleRow(slug: string) {
    const nextSlug = selectedSlug === slug ? null : slug;
    setSelectedSlug(nextSlug);
    if (syncUrl) {
      pushBenchUrl(nextSlug, runtime);
    }
  }

  function handleCopyPrompt(row: MatrixSut, runtimeLabel: string) {
    const prompt = buildReproducePrompt(row, runtimeLabel);
    if (onCopy) {
      onCopy(prompt, "Reproduction prompt copied");
    } else if (typeof navigator !== "undefined" && navigator.clipboard) {
      void navigator.clipboard.writeText(prompt);
    }
    setCopiedPromptSlug(row.slug);
    window.setTimeout(() => {
      setCopiedPromptSlug((cur) => (cur === row.slug ? null : cur));
    }, 2400);
  }

  function handleCopyLink(row: MatrixSut, shareUrl: string) {
    if (onCopy) {
      onCopy(shareUrl, `Copied /benchmarks/${row.slug} link`);
    } else if (typeof navigator !== "undefined" && navigator.clipboard) {
      void navigator.clipboard.writeText(shareUrl);
    }
    setCopiedLinkSlug(row.slug);
    window.setTimeout(() => {
      setCopiedLinkSlug((cur) => (cur === row.slug ? null : cur));
    }, 2000);
  }

  const rtDef = MATRIX.runtimes.find((r) => r.id === runtime) ?? MATRIX.runtimes[0]!;
  const visibleRows = MATRIX.suts.filter((row) => Boolean(row.runtimes[runtime]));

  return (
    <div className="umatrix-shell">
      <div className="umatrix-toolbar">
        <div className="umatrix-runtime-seg" role="tablist" aria-label="Benchmark runtime">
          {MATRIX.runtimes.map((rt) => (
            <button
              key={rt.id}
              type="button"
              role="tab"
              aria-selected={runtime === rt.id}
              className="umatrix-rt-btn"
              onClick={() => selectRuntime(rt.id)}
            >
              <BrandIcon id={rt.icon as BrandIconId} size={15} />
              <span>{rt.label}</span>
            </button>
          ))}
        </div>
      </div>

      <div className="umatrix-table-wrap">
        <table className="umatrix-table">
          <colgroup>
            <col className="umatrix-col-sut" />
            <col className="umatrix-col-ok" />
            <col className="umatrix-col-m" />
            <col className="umatrix-col-m" />
            <col className="umatrix-col-m" />
            <col className="umatrix-col-m" />
          </colgroup>
          <thead>
            <tr>
              <th>SUT</th>
              <th>Correctness</th>
              <th>Bundle (gz)</th>
              <th>{rtDef.speedCol}</th>
              <th>{rtDef.memCol}</th>
              <th>{rtDef.bootCol}</th>
            </tr>
          </thead>
          <tbody>
            {visibleRows.map((row) => {
              const m = row.runtimes[runtime]!;
              const t = m.telemetry;
              const isOpen = selectedSlug === row.slug;
              const otherRuntimes = MATRIX.runtimes.filter(
                (rt) => rt.id !== runtime && Boolean(row.runtimes[rt.id]),
              );
              const shareUrl =
                typeof window !== "undefined"
                  ? `${window.location.origin}/benchmarks/${row.slug}?runtime=${runtime}`
                  : `https://alloykit.leostera.dev/benchmarks/${row.slug}?runtime=${runtime}`;

              return [
                <tr
                  key={row.slug}
                  className={`umatrix-row${isOpen ? " is-open" : ""}`}
                  onClick={() => toggleRow(row.slug)}
                  aria-expanded={isOpen}
                  tabIndex={0}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      toggleRow(row.slug);
                    }
                  }}
                >
                  <td className="umatrix-sut-td">
                    <div className="umatrix-sut">
                      <span className={`umatrix-kind is-${row.kind}`}>
                        {row.kind === "app" ? "App" : row.kind === "ts" ? "TS" : "Lib"}
                      </span>
                      <span className="umatrix-sut-icon" aria-hidden="true">
                        <BrandIcon id={row.icon as BrandIconId} size={16} />
                      </span>
                      <span className="umatrix-sut-name">{row.name}</span>
                      <span className={`umatrix-chev${isOpen ? " is-open" : ""}`} aria-hidden="true">
                        ▾
                      </span>
                    </div>
                  </td>

                  <td>
                    <span className="umatrix-ok">✓ {row.correctness}</span>
                  </td>

                  <td>
                    <MetricCellView cell={m.bundle} />
                  </td>
                  <td>
                    <MetricCellView cell={m.speed} />
                  </td>
                  <td>
                    <MetricCellView cell={m.memory} />
                  </td>
                  <td>
                    <MetricCellView cell={m.boot} />
                  </td>
                </tr>,
                isOpen ? (
                  <tr key={`${row.slug}-detail`} className="umatrix-detail-row">
                    <td colSpan={6}>
                      <div className="umatrix-card">
                        <div className="umatrix-card-top">
                          <p className="umatrix-card-summary">{row.summary}</p>
                          <div className="umatrix-card-actions">
                            {row.playgroundExample && (
                              <a
                                href={`/play?example=${row.playgroundExample}`}
                                className="umatrix-card-btn is-primary"
                                onClick={(e) => {
                                  e.stopPropagation();
                                  if (onOpenPlaygroundExample && row.playgroundExample) {
                                    onOpenPlaygroundExample(e, row.playgroundExample);
                                  }
                                }}
                              >
                                Try in Playground →
                              </a>
                            )}
                            {row.href && (
                              <a
                                href={row.href}
                                target="_blank"
                                rel="noreferrer"
                                className="umatrix-card-btn is-primary"
                                onClick={(e) => e.stopPropagation()}
                              >
                                {row.sourceLabel ?? "Source"} ↗
                              </a>
                            )}
                            <button
                              type="button"
                              className={`umatrix-card-btn${copiedPromptSlug === row.slug ? " is-copied" : ""}`}
                              onClick={(e) => {
                                e.stopPropagation();
                                handleCopyPrompt(row, rtDef.label);
                              }}
                            >
                              {copiedPromptSlug === row.slug ? (
                                <>
                                  <CheckIcon />
                                  <span>Prompt copied</span>
                                </>
                              ) : (
                                <>
                                  <ReproduceIcon />
                                  <span>Reproduce</span>
                                </>
                              )}
                            </button>
                            <button
                              type="button"
                              className={`umatrix-card-btn${copiedLinkSlug === row.slug ? " is-copied" : ""}`}
                              onClick={(e) => {
                                e.stopPropagation();
                                handleCopyLink(row, shareUrl);
                              }}
                            >
                              {copiedLinkSlug === row.slug ? (
                                <>
                                  <CheckIcon />
                                  <span>Copied</span>
                                </>
                              ) : (
                                <>
                                  <LinkIcon />
                                  <span>Copy link</span>
                                </>
                              )}
                            </button>
                          </div>
                        </div>

                        <div className="umatrix-facts">
                          {t.volume && (
                            <div className="umatrix-fact">
                              <span>Volume</span>
                              <strong>{t.volume}</strong>
                            </div>
                          )}
                          {t.errorRate && (
                            <div className="umatrix-fact">
                              <span>Error rate</span>
                              <strong className="is-good">{t.errorRate}</strong>
                            </div>
                          )}
                          {t.minifiedBundle && (
                            <div className="umatrix-fact">
                              <span>Minified bundle</span>
                              <strong>{t.minifiedBundle}</strong>
                            </div>
                          )}
                          {t.extraLabel && t.extraValue && (
                            <div className="umatrix-fact">
                              <span>{t.extraLabel}</span>
                              <strong>{t.extraValue}</strong>
                            </div>
                          )}
                        </div>

                        {(t.percentiles || t.memoryPlot) && (
                          <div
                            className={`umatrix-viz-grid${t.percentiles && t.memoryPlot ? "" : " is-single"}`}
                          >
                            {t.percentiles && <LatencyPercentilesView data={t.percentiles} />}
                            {t.memoryPlot && <MemoryPlotView plot={t.memoryPlot} />}
                          </div>
                        )}

                        {t.barPanels && t.barPanels.length > 0 && (
                          <div
                            className={`umatrix-viz-grid${t.barPanels.length > 1 ? "" : " is-single"}`}
                          >
                            {t.barPanels.map((panel) => (
                              <MetricBarPanelView key={panel.title} panel={panel} />
                            ))}
                          </div>
                        )}

                        {row.workloadSource && (
                          <details
                            className="umatrix-src-details"
                            onClick={(e) => e.stopPropagation()}
                          >
                            <summary>
                              View benchmarked source ({row.workloadSource.split("\n").length} lines)
                            </summary>
                            <pre className="umatrix-src-pre">
                              <code>{row.workloadSource}</code>
                            </pre>
                          </details>
                        )}

                        <div className="umatrix-card-foot">
                          <span className="umatrix-card-env">
                            {MATRIX.machine.cpu} ({MATRIX.machine.platform}/{MATRIX.machine.arch})
                          </span>
                          {otherRuntimes.length > 0 && (
                            <div className="umatrix-card-rts">
                              <span>Also on:</span>
                              <div className="umatrix-runtime-seg is-compact">
                                {otherRuntimes.map((rt) => (
                                  <button
                                    key={rt.id}
                                    type="button"
                                    className="umatrix-rt-btn is-compact"
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      selectRuntime(rt.id);
                                    }}
                                  >
                                    <BrandIcon id={rt.icon as BrandIconId} size={13} />
                                    <span>{rt.label}</span>
                                  </button>
                                ))}
                              </div>
                            </div>
                          )}
                        </div>
                      </div>
                    </td>
                  </tr>
                ) : null,
              ];
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}
