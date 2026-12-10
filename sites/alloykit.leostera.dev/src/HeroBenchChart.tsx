import { useEffect, useRef, useState } from "react";
import { AlloyMark } from "./AlloyMark";
import {
  BENCH_META,
  BUNDLE_METRICS,
  DRIZZLE_BUNDLE_METRICS,
  formatValue,
  HONO_BUNDLE_METRICS,
  RUNTIME_BENCHMARKS,
  TRPC_BUNDLE_METRICS,
  XSTATE_BUNDLE_METRICS,
  type MetricUnit,
} from "./benchmarks";

export type HeroChartTabId = "bundle" | "latency" | "memory" | "boot";

export interface LibraryBandRow {
  readonly id: string;
  readonly library: string;
  readonly version: string;
  readonly withAlloy: number;
  readonly withoutAlloy: number;
  readonly ratio: number;
}

interface AxisTick {
  readonly value: number;
  readonly label: string;
}

interface HeroChartTab {
  readonly id: HeroChartTabId;
  readonly tabLabel: string;
  readonly title: string;
  readonly subtitle: string;
  readonly unit: MetricUnit;
  readonly axisMax: number;
  readonly ticks: readonly AxisTick[];
  readonly rows: readonly LibraryBandRow[];
  readonly note: string;
}

const effGz = BUNDLE_METRICS[1]!;
const honoGz = HONO_BUNDLE_METRICS[1]!;
const drizzleGz = DRIZZLE_BUNDLE_METRICS[1]!;
const xstateGz = XSTATE_BUNDLE_METRICS[1]!;
const trpcGz = TRPC_BUNDLE_METRICS[1]!;
const wd = RUNTIME_BENCHMARKS.workerd;
const hono = RUNTIME_BENCHMARKS.hono;
const drizzle = RUNTIME_BENCHMARKS.drizzle;
const xstate = RUNTIME_BENCHMARKS.xstate;
const trpc = RUNTIME_BENCHMARKS.trpc;
const ts = RUNTIME_BENCHMARKS.ts;

function sortByWithoutAsc(rows: readonly LibraryBandRow[]): readonly LibraryBandRow[] {
  return [...rows].sort((a, b) => a.withoutAlloy - b.withoutAlloy);
}

/** Picks a clean axis ceiling slightly above the highest measured value with 4 evenly-spaced ticks. */
function buildNiceAxis(
  rows: readonly LibraryBandRow[],
  unit: MetricUnit,
): { readonly axisMax: number; readonly ticks: readonly AxisTick[] } {
  const rawMax = Math.max(...rows.map((r) => Math.max(r.withAlloy, r.withoutAlloy)), 1);
  const padded = rawMax * 1.1;

  // Choose nice display scale + unit suffix
  let scale = 1;
  let suffix: string = unit === "kb" ? "KB" : unit === "ms" ? "ms" : "ns";
  if (unit === "kb" && padded >= 1000) {
    scale = 1000;
    suffix = "MB";
  } else if (unit === "ns" && padded >= 1000) {
    scale = 1000;
    suffix = "µs";
  }

  const scaled = padded / scale;
  const mag = 10 ** Math.floor(Math.log10(scaled));
  const norm = scaled / mag;
  const niceSteps = [1, 1.2, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10];
  const niceNorm = niceSteps.find((s) => s >= norm) ?? 10;
  const niceScaledMax = niceNorm * mag;
  const axisMax = niceScaledMax * scale;

  // Pick 3 or 4 clean intervals depending on niceNorm
  const divisions =
    niceNorm === 1.5 || niceNorm === 3 || niceNorm === 6 ? 3 : 4;

  const ticks: AxisTick[] = [];
  for (let i = 0; i <= divisions; i++) {
    const val = (axisMax * i) / divisions;
    const disp = (niceScaledMax * i) / divisions;
    const numStr = Number.isInteger(disp) ? String(disp) : disp.toFixed(1).replace(/.0$/, "");
    const label = i === 0 ? "0" : i === divisions ? `${numStr} ${suffix}` : numStr;
    ticks.push({ value: val, label });
  }

  return { axisMax, ticks };
}

function makeTab(
  config: Omit<HeroChartTab, "axisMax" | "ticks" | "rows"> & {
    readonly rows: readonly LibraryBandRow[];
  },
): HeroChartTab {
  const rows = sortByWithoutAsc(config.rows);
  const { axisMax, ticks } = buildNiceAxis(rows, config.unit);
  return { ...config, rows, axisMax, ticks };
}

/**
 * 5-library paired-band chart across 4 rubrics:
 * top copper band = with alloykit, bottom dark band = without alloykit,
 * plotted on an actual measured physical axis slightly above max.
 */
export const HERO_CHART_TABS: readonly HeroChartTab[] = [
  makeTab({
    id: "bundle",
    tabLabel: "Bundle",
    title: "Worker bundle size",
    subtitle: "Gzipped kilobytes on workerd · lower is better",
    unit: "kb",
    rows: [
      {
        id: "drizzle",
        library: "Drizzle",
        version: `v${BENCH_META.drizzleVersion}`,
        withAlloy: drizzleGz.compiled,
        withoutAlloy: drizzleGz.native,
        ratio: drizzleGz.ratio,
      },
      {
        id: "effect",
        library: "EffectTS",
        version: `v${BENCH_META.effectVersion}`,
        withAlloy: effGz.compiled,
        withoutAlloy: effGz.native,
        ratio: effGz.ratio,
      },
      {
        id: "hono",
        library: "Hono + Effect",
        version: `v${BENCH_META.honoVersion} + v4.2`,
        withAlloy: honoGz.compiled,
        withoutAlloy: honoGz.native,
        ratio: honoGz.ratio,
      },
      {
        id: "trpc",
        library: "tRPC",
        version: `v${BENCH_META.trpcVersion}`,
        withAlloy: trpcGz.compiled,
        withoutAlloy: trpcGz.native,
        ratio: trpcGz.ratio,
      },
      {
        id: "xstate",
        library: "XState",
        version: `v${BENCH_META.xstateVersion}`,
        withAlloy: xstateGz.compiled,
        withoutAlloy: xstateGz.native,
        ratio: xstateGz.ratio,
      },
    ],
    note: `100% runtime stripped across all 5 stacks (Drizzle ${DRIZZLE_BUNDLE_METRICS[0]!.ratio.toFixed(1)}× min · EffectTS ${BUNDLE_METRICS[0]!.ratio.toFixed(1)}× · Hono+Effect ${HONO_BUNDLE_METRICS[0]!.ratio.toFixed(1)}× · XState ${XSTATE_BUNDLE_METRICS[0]!.ratio.toFixed(1)}× · tRPC ${TRPC_BUNDLE_METRICS[0]!.ratio.toFixed(1)}×)`,
  }),
  makeTab({
    id: "latency",
    tabLabel: "Speed",
    title: "Execution speed",
    subtitle: "Cloudflare workerd (V8) · lower is better",
    unit: "ns",
    rows: [
      {
        id: "drizzle",
        library: "Drizzle",
        version: "insertReturning",
        withAlloy: drizzle.latency[0]!.compiled,
        withoutAlloy: drizzle.latency[0]!.native,
        ratio: drizzle.latency[0]!.ratio,
      },
      {
        id: "effect",
        library: "EffectTS",
        version: "ManagedRuntime",
        withAlloy: wd.latency[0]!.compiled,
        withoutAlloy: wd.latency[0]!.native,
        ratio: wd.latency[0]!.ratio,
      },
      {
        id: "hono",
        library: "Hono + Effect",
        version: "GET /users/:id",
        withAlloy: hono.latency[0]!.compiled,
        withoutAlloy: hono.latency[0]!.native,
        ratio: hono.latency[0]!.ratio,
      },
      {
        id: "trpc",
        library: "tRPC",
        version: "GET query",
        withAlloy: trpc.latency[0]!.compiled,
        withoutAlloy: trpc.latency[0]!.native,
        ratio: trpc.latency[0]!.ratio,
      },
      {
        id: "xstate",
        library: "XState",
        version: "statechart LCA",
        withAlloy: xstate.latency[0]!.compiled,
        withoutAlloy: xstate.latency[0]!.native,
        ratio: xstate.latency[0]!.ratio,
      },
    ],
    note: `Cloudflare workerd (V8) · Your Code (plain TS, zero frameworks) also runs up to ${ts.latency[0]!.ratio.toFixed(1)}× faster below`,
  }),
  makeTab({
    id: "memory",
    tabLabel: "Memory",
    title: "Isolate OS RSS delta",
    subtitle: "Cloudflare workerd (V8) · per isolate (lower is better)",
    unit: "kb",
    rows: [
      {
        id: "drizzle",
        library: "Drizzle",
        version: `v${BENCH_META.drizzleVersion}`,
        withAlloy: drizzle.memory[0]!.compiled,
        withoutAlloy: drizzle.memory[0]!.native,
        ratio: drizzle.memory[0]!.ratio,
      },
      {
        id: "effect",
        library: "EffectTS",
        version: `v${BENCH_META.effectVersion}`,
        withAlloy: wd.memory[1]!.compiled,
        withoutAlloy: wd.memory[1]!.native,
        ratio: wd.memory[1]!.ratio,
      },
      {
        id: "hono",
        library: "Hono + Effect",
        version: `v${BENCH_META.honoVersion} + v4.2`,
        withAlloy: hono.memory[0]!.compiled,
        withoutAlloy: hono.memory[0]!.native,
        ratio: hono.memory[0]!.ratio,
      },
      {
        id: "trpc",
        library: "tRPC",
        version: `v${BENCH_META.trpcVersion}`,
        withAlloy: trpc.memory[0]!.compiled,
        withoutAlloy: trpc.memory[0]!.native,
        ratio: trpc.memory[0]!.ratio,
      },
      {
        id: "xstate",
        library: "XState",
        version: `v${BENCH_META.xstateVersion}`,
        withAlloy: xstate.memory[0]!.compiled,
        withoutAlloy: xstate.memory[0]!.native,
        ratio: xstate.memory[0]!.ratio,
      },
    ],
    note: "Measured above empty baseline Worker isolate · Drizzle RSS drops 197.4× (5 KB vs 987 KB) · EffectTS 359.1×",
  }),
  makeTab({
    id: "boot",
    tabLabel: "Cold Boot",
    title: "Isolate cold boot delta",
    subtitle: "Cloudflare workerd (V8) · milliseconds (lower is better)",
    unit: "ms",
    rows: [
      {
        id: "drizzle",
        library: "Drizzle",
        version: `v${BENCH_META.drizzleVersion}`,
        withAlloy: drizzle.memory[1]!.compiled,
        withoutAlloy: drizzle.memory[1]!.native,
        ratio: drizzle.memory[1]!.ratio,
      },
      {
        id: "effect",
        library: "EffectTS",
        version: `v${BENCH_META.effectVersion}`,
        withAlloy: wd.memory[2]!.compiled,
        withoutAlloy: wd.memory[2]!.native,
        ratio: wd.memory[2]!.ratio,
      },
      {
        id: "hono",
        library: "Hono + Effect",
        version: `v${BENCH_META.honoVersion} + v4.2`,
        withAlloy: hono.memory[1]!.compiled,
        withoutAlloy: hono.memory[1]!.native,
        ratio: hono.memory[1]!.ratio,
      },
      {
        id: "trpc",
        library: "tRPC",
        version: `v${BENCH_META.trpcVersion}`,
        withAlloy: trpc.memory[1]!.compiled,
        withoutAlloy: trpc.memory[1]!.native,
        ratio: trpc.memory[1]!.ratio,
      },
      {
        id: "xstate",
        library: "XState",
        version: `v${BENCH_META.xstateVersion}`,
        withAlloy: xstate.memory[1]!.compiled,
        withoutAlloy: xstate.memory[1]!.native,
        ratio: xstate.memory[1]!.ratio,
      },
    ],
    note: `Cold isolate boot delta on ${BENCH_META.cpu} (${BENCH_META.platform}) · Node v26 EffectTS boot: 0.24 ms vs 28.1 ms (117.1×)`,
  }),
];

const REPLAY_DURATION_MS = 1050;

function easeOutCubic(t: number): number {
  return 1 - (1 - t) ** 3;
}

function bandPercent(value: number, tab: HeroChartTab): number {
  if (tab.axisMax <= 0) return 0;
  return Math.min(100, Math.max((value / tab.axisMax) * 100, 1.8));
}

function formatRatioShort(ratio: number): string {
  if (ratio >= 100) return `${Math.round(ratio)}×`;
  return `${ratio.toFixed(1)}×`;
}

export function HeroBenchChart() {
  const [activeId, setActiveId] = useState<HeroChartTabId>("bundle");
  const [progress, setProgress] = useState(0);
  const [replaying, setReplaying] = useState(false);
  const rafRef = useRef<number | null>(null);

  const tab = HERO_CHART_TABS.find((t) => t.id === activeId) ?? HERO_CHART_TABS[0]!;
  const maxBarValue = Math.max(...tab.rows.map((r) => r.withoutAlloy), 1);

  const startReplay = () => {
    if (rafRef.current !== null) cancelAnimationFrame(rafRef.current);
    if (
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-reduced-motion: reduce)").matches
    ) {
      setProgress(1);
      setReplaying(false);
      return;
    }

    setReplaying(true);
    setProgress(0);
    const startedAt = performance.now();

    const frame = (now: number) => {
      const t = Math.min(1, (now - startedAt) / REPLAY_DURATION_MS);
      setProgress(t);
      if (t < 1) {
        rafRef.current = requestAnimationFrame(frame);
      } else {
        setReplaying(false);
        rafRef.current = null;
      }
    };

    rafRef.current = requestAnimationFrame(frame);
  };

  useEffect(() => {
    startReplay();
    return () => {
      if (rafRef.current !== null) cancelAnimationFrame(rafRef.current);
    };
  }, [activeId]);

  return (
    <div className="hero-chart-col">
      <div className="hero-chart-mascot">
        <AlloyMark size={74} bindParent />
        <span className="hero-chart-brand">AlloyKit</span>
      </div>

      <div className="bun-chart">
        <div className="bun-chart-tabs" role="tablist" aria-label="Hero benchmark rubrics">
          {HERO_CHART_TABS.map((item) => {
            const active = item.id === activeId;
            return (
              <button
                key={item.id}
                type="button"
                role="tab"
                aria-selected={active}
                className="bun-chart-tab"
                onClick={() => setActiveId(item.id)}
              >
                {item.tabLabel}
              </button>
            );
          })}
        </div>

        <div className="bun-chart-body" role="tabpanel" aria-label={tab.title}>
          <div className="bun-chart-head">
            <div>
              <h2>{tab.title}</h2>
              <p>{tab.subtitle}</p>
            </div>
            <div className="bun-chart-legend" aria-label="Legend">
              <span className="bun-legend-item">
                <span className="bun-legend-swatch is-with" aria-hidden="true" />
                with alloykit
              </span>
              <span className="bun-legend-item">
                <span className="bun-legend-swatch is-without" aria-hidden="true" />
                without
              </span>
            </div>
          </div>

          <div className="bun-lib-rows">
            {tab.rows.map((row) => {
              const withRatio = row.withAlloy / maxBarValue;
              const withoutRatio = row.withoutAlloy / maxBarValue;

              const withDuration = Math.max(0.24, Math.sqrt(Math.max(withRatio, 0.01)));
              const withoutDuration = Math.max(0.24, Math.sqrt(Math.max(withoutRatio, 0.01)));

              const withFactor = easeOutCubic(Math.min(1, progress / withDuration));
              const withoutFactor = easeOutCubic(Math.min(1, progress / withoutDuration));

              const withWidth = bandPercent(row.withAlloy, tab) * withFactor;
              const withoutWidth = bandPercent(row.withoutAlloy, tab) * withoutFactor;

              const withShown = row.withAlloy * withFactor;
              const withoutShown = row.withoutAlloy * withoutFactor;

              return (
                <div key={row.id} className="bun-lib-group">
                  <div className="bun-row-label">
                    <strong>{row.library}</strong>
                    <span>{row.version}</span>
                  </div>

                  <div className="bun-lib-bands">
                    <div className="bun-band-row">
                      <div className="bun-band-track">
                        <div className="bun-band-bar bar-winner" style={{ width: `${withWidth}%` }} />
                        {withWidth < 74 ? (
                          <span
                            className="bun-band-ratio"
                            style={{ left: `calc(${Math.max(withWidth, 2.5)}% + 8px)` }}
                          >
                            {formatRatioShort(row.ratio)}
                          </span>
                        ) : null}
                      </div>
                      <span className="bun-band-val is-with">{formatValue(withShown, tab.unit)}</span>
                    </div>

                    <div className="bun-band-row">
                      <div className="bun-band-track">
                        <div
                          className="bun-band-bar bar-native"
                          style={{ width: `${withoutWidth}%` }}
                        />
                      </div>
                      <span className="bun-band-val is-without">
                        {formatValue(withoutShown, tab.unit)}
                      </span>
                    </div>
                  </div>
                </div>
              );
            })}
          </div>

          <div className="bun-axis-wrap" aria-hidden="true">
            <div className="bun-axis">
              {tab.ticks.map((tick) => {
                const leftPct = tab.axisMax > 0 ? (tick.value / tab.axisMax) * 100 : 0;
                return (
                  <div key={tick.label} className="bun-tick" style={{ left: `${leftPct}%` }}>
                    <span className="bun-tick-mark" />
                    <span className="bun-tick-label">{tick.label}</span>
                  </div>
                );
              })}
            </div>
          </div>

          <div className="bun-chart-foot">
            <p className="bun-chart-note">{tab.note}</p>
            <div className="bun-chart-controls">
              <button
                type="button"
                className="bun-replay-btn"
                onClick={startReplay}
                disabled={replaying}
              >
                <span className="bun-play-tri" aria-hidden="true">
                  ▶
                </span>
                {replaying ? "replaying…" : "replay in real time"}
              </button>
              <a className="bun-repro-link" href="#benchmarks">
                reproduce
              </a>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
