import { useEffect, useRef, useState, type MouseEvent } from "react";
import rawRealApps from "../../../bench/results/real-apps.json";
import { AlloyMark } from "./AlloyMark";
import { BrandIcon, type BrandIconId } from "./brandIcons";
import { formatValue, type MetricUnit } from "./benchmarks";

export type HeroRuntimeId = "workerd" | "node" | "bun";
export type HeroChartTabId = "bundle" | "latency" | "memory" | "boot";
export type HeroUnit = MetricUnit | "ops";

export interface LibraryBandRow {
  readonly id: string;
  readonly kind: "app" | "lib";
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

export interface HeroChartTab {
  readonly id: HeroChartTabId;
  readonly tabLabel: string;
  readonly title: string;
  readonly subtitle: string;
  readonly unit: HeroUnit;
  readonly higherIsBetter?: boolean;
  readonly axisMax: number;
  readonly ticks: readonly AxisTick[];
  readonly rows: readonly LibraryBandRow[];
  readonly note: string;
}

interface HeroRuntimeOption {
  readonly id: HeroRuntimeId;
  readonly label: string;
  readonly icon: BrandIconId;
}

export const HERO_RUNTIME_OPTIONS: readonly HeroRuntimeOption[] = [
  { id: "workerd", label: "workerd", icon: "workers" },
  { id: "node", label: "Node v26", icon: "node" },
  { id: "bun", label: "Bun 1.4.5", icon: "bun" },
];

const REAL_APPS = (rawRealApps as any).apps;
const MACHINE_CPU = (rawRealApps as any).machine?.cpu ?? "Apple Silicon";
const MACHINE_PLAT = (rawRealApps as any).machine?.platform ?? "darwin";

function niceStep(rawStep: number): number {
  if (rawStep <= 0) return 1;
  const pow = Math.pow(10, Math.floor(Math.log10(rawStep)));
  const norm = rawStep / pow;
  if (norm <= 1) return 1 * pow;
  if (norm <= 2) return 2 * pow;
  if (norm <= 2.5) return 2.5 * pow;
  if (norm <= 5) return 5 * pow;
  return 10 * pow;
}

function formatAxisTick(value: number, unit: HeroUnit, isLast: boolean, inMb = false): string {
  if (value === 0) return "0";
  if (unit === "ops") {
    const label =
      value >= 1_000_000
        ? `${Number((value / 1_000_000).toFixed(1))}M`
        : value >= 1_000
          ? `${Math.round(value / 1_000)}k`
          : `${Math.round(value)}`;
    return isLast ? `${label} /s` : label;
  }
  if (unit === "kb") {
    if (inMb) {
      const mb = value / 1024;
      const s = Number.isInteger(mb) ? `${mb}` : Number(mb.toFixed(1)).toString();
      return isLast ? `${s} MB` : s;
    }
    return isLast ? `${Math.round(value)} KB` : `${Math.round(value)}`;
  }
  if (unit === "ms") {
    const s = Number.isInteger(value) ? `${value}` : value.toFixed(1);
    return isLast ? `${s} ms` : s;
  }
  const s = value >= 1000 ? `${Number((value / 1000).toFixed(1))}µs` : `${Math.round(value)}`;
  return isLast ? `${s} ns` : s;
}

function buildNiceAxis(
  rows: readonly LibraryBandRow[],
  unit: HeroUnit,
): { axisMax: number; ticks: readonly AxisTick[] } {
  const maxVal = Math.max(...rows.flatMap((r) => [r.withAlloy, r.withoutAlloy]), 1);
  const inMb = unit === "kb" && maxVal >= 1024;
  const scaledMax = inMb ? maxVal / 1024 : maxVal;
  const stepScaled = niceStep(scaledMax / 3);
  const count = Math.max(3, Math.ceil(scaledMax / stepScaled));
  const axisMax = (inMb ? stepScaled * 1024 : stepScaled) * count;
  const step = inMb ? stepScaled * 1024 : stepScaled;
  const tickValues: number[] = [];
  for (let i = 0; i <= count; i++) {
    tickValues.push(Number((step * i).toFixed(4)));
  }
  const ticks: AxisTick[] = tickValues.map((value, idx) => ({
    value,
    label: formatAxisTick(value, unit, idx === tickValues.length - 1, inMb),
  }));
  return { axisMax, ticks };
}

function sortRows(rows: readonly LibraryBandRow[], higherIsBetter: boolean): readonly LibraryBandRow[] {
  return [...rows].sort((a, b) =>
    higherIsBetter ? a.withAlloy - b.withAlloy : a.withoutAlloy - b.withoutAlloy,
  );
}

function makeTab(config: {
  id: HeroChartTabId;
  tabLabel: string;
  title: string;
  subtitle: string;
  unit: HeroUnit;
  higherIsBetter?: boolean;
  rows: readonly LibraryBandRow[];
  note: string;
}): HeroChartTab {
  const rows = sortRows(config.rows, Boolean(config.higherIsBetter));
  const { axisMax, ticks } = buildNiceAxis(rows, config.unit);
  return { ...config, rows, axisMax, ticks };
}

function buildRuntimeTabs(runtime: HeroRuntimeId): readonly HeroChartTab[] {
  const rtLabel =
    runtime === "workerd" ? "workerd" : runtime === "node" ? "Node v26" : "Bun 1.4.5";

  const apps = [
    { id: "cfapp", label: "CF Vite+React", repo: "cloudflare/templates", data: REAL_APPS.cloudflareViteReact },
    { id: "honoblog", label: "Hono Blog API", repo: "honojs/examples", data: REAL_APPS.honoBlogApi },
    { id: "honobasic", label: "Hono Basic", repo: "honojs/examples", data: REAL_APPS.honoBasic },
    { id: "honojsssr", label: "Hono JSX SSR", repo: "honojs/examples", data: REAL_APPS.honoJsxSsr },
    { id: "trpcapp", label: "tRPC Worker", repo: "trpc/trpc", data: REAL_APPS.trpcCloudflare },
  ] as const;

  const isWd = runtime === "workerd";
  const appRt = (app: any) => app[runtime];
  const memVal = (entry: any) => (isWd ? entry.rssDeltaPerIsolateKb : entry.coldHeapDeltaKb);
  const bootVal = (entry: any) => (isWd ? entry.coldBootDeltaPerIsolateMs : entry.coldStartupDeltaMs);

  // 5 real upstream GitHub Worker apps (identical 5 rows across all 4 tabs & 3 runtimes)
  const bundleRows: readonly LibraryBandRow[] = apps.map((a) => ({
    id: a.id,
    kind: "app",
    library: a.label,
    version: a.repo,
    withAlloy: a.data.bundle.compiledGzKb,
    withoutAlloy: a.data.bundle.nativeGzKb,
    ratio: a.data.bundle.nativeGzKb / a.data.bundle.compiledGzKb,
  }));

  const speedRows: readonly LibraryBandRow[] = apps.map((a) => ({
    id: a.id,
    kind: "app",
    library: a.label,
    version: `${a.repo} · req/s`,
    withAlloy: appRt(a.data).nsPerReq.compiledRps,
    withoutAlloy: appRt(a.data).nsPerReq.nativeRps,
    ratio: appRt(a.data).nsPerReq.speedup,
  }));

  const memRows: readonly LibraryBandRow[] = apps.map((a) => ({
    id: a.id,
    kind: "app",
    library: a.label,
    version: a.repo,
    withAlloy: memVal(appRt(a.data)).compiled,
    withoutAlloy: memVal(appRt(a.data)).native,
    ratio: memVal(appRt(a.data)).ratio,
  }));

  const bootRows: readonly LibraryBandRow[] = apps.map((a) => ({
    id: a.id,
    kind: "app",
    library: a.label,
    version: a.repo,
    withAlloy: bootVal(appRt(a.data)).compiled,
    withoutAlloy: bootVal(appRt(a.data)).native,
    ratio: bootVal(appRt(a.data)).speedup,
  }));

  return [
    makeTab({
      id: "bundle",
      tabLabel: "Bundle",
      title: isWd ? "Worker bundle size" : "ESM bundle size",
      subtitle: `Gzipped KB · ${rtLabel} · lower is better`,
      unit: "kb",
      rows: bundleRows,
      note: "5 real upstream GitHub Worker apps · zero eval, CSP-safe.",
    }),
    makeTab({
      id: "latency",
      tabLabel: "Speed",
      title: "Throughput",
      subtitle: `Requests/sec · ${rtLabel} · higher is better`,
      unit: "ops",
      higherIsBetter: true,
      rows: speedRows,
      note: `Warmed-up HTTP throughput on ${rtLabel} · output parity verified.`,
    }),
    makeTab({
      id: "memory",
      tabLabel: "Memory",
      title: isWd ? "Isolate OS RSS delta" : "Cold heap delta",
      subtitle: isWd
        ? "Per isolate · workerd (V8) · lower is better"
        : `Kilobytes · ${rtLabel} · lower is better`,
      unit: "kb",
      rows: memRows,
      note: isWd
        ? `Per-isolate RSS delta across 16 isolates on ${MACHINE_CPU}.`
        : `Cold heap Δ in fresh ${rtLabel} processes on ${MACHINE_CPU}.`,
    }),
    makeTab({
      id: "boot",
      tabLabel: "Cold Boot",
      title: isWd ? "Isolate cold boot" : "Module cold startup",
      subtitle: `Milliseconds · ${rtLabel} · lower is better`,
      unit: "ms",
      rows: bootRows,
      note: `Cold startup delta on ${MACHINE_CPU} (${MACHINE_PLAT}).`,
    }),
  ];
}

export const HERO_CHART_TABS: readonly HeroChartTab[] = buildRuntimeTabs("workerd");

const HERO_TABS_BY_RUNTIME: Record<HeroRuntimeId, readonly HeroChartTab[]> = {
  workerd: HERO_CHART_TABS,
  node: buildRuntimeTabs("node"),
  bun: buildRuntimeTabs("bun"),
};

function formatHeroValue(value: number, unit: HeroUnit): string {
  if (unit === "ops") {
    if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(1)}M /s`;
    if (value >= 1_000) return `${Math.round(value / 1_000).toLocaleString("en-US")}k /s`;
    return `${Math.round(value)} /s`;
  }
  if (unit === "kb" && value >= 1024) {
    return `${(value / 1024).toFixed(1)} MB`;
  }
  return formatValue(value, unit);
}

function formatRatioShort(ratio: number): string {
  if (ratio >= 100) return `${Math.round(ratio)}×`;
  return `${ratio.toFixed(1)}×`;
}

function easeOutCubic(t: number): number {
  return 1 - Math.pow(1 - t, 3);
}

function bandPercent(value: number, tab: HeroChartTab): number {
  if (tab.axisMax <= 0) return 0;
  return Math.max(2.2, Math.min(100, (value / tab.axisMax) * 100));
}

const REPLAY_DURATION_MS = 1050;

interface HeroBenchChartProps {
  onOpenBenchmarks?: (e: MouseEvent<HTMLAnchorElement>) => void;
}

export function HeroBenchChart(_props: HeroBenchChartProps) {
  const [runtime, setRuntime] = useState<HeroRuntimeId>("workerd");
  const [activeId, setActiveId] = useState<HeroChartTabId>("bundle");
  const [progress, setProgress] = useState(1);
  const [replaying, setReplaying] = useState(false);
  const rafRef = useRef<number | null>(null);

  const tabs = HERO_TABS_BY_RUNTIME[runtime];
  const tab = tabs.find((t) => t.id === activeId) ?? tabs[0]!;
  const maxBarValue = Math.max(...tab.rows.flatMap((r) => [r.withAlloy, r.withoutAlloy]), 1);

  const startReplay = () => {
    if (typeof window === "undefined") return;
    if (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) {
      setProgress(1);
      setReplaying(false);
      return;
    }

    if (rafRef.current !== null) cancelAnimationFrame(rafRef.current);
    setReplaying(true);
    setProgress(0);
    const startedAt = performance.now();

    const frame = (now: number) => {
      const t = Math.max(0, Math.min(1, (now - startedAt) / REPLAY_DURATION_MS));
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
  }, [activeId, runtime]);

  return (
    <div className="hero-chart-col">
      <div className="hero-chart-mascot">
        <AlloyMark size={74} bindParent />
        <span className="hero-chart-brand">AlloyKit</span>
      </div>

      <div className="bun-chart">
        <div className="bun-runtime-bar" role="tablist" aria-label="Target runtime">
          {HERO_RUNTIME_OPTIONS.map((rt) => {
            const active = rt.id === runtime;
            return (
              <button
                key={rt.id}
                type="button"
                role="tab"
                aria-selected={active}
                className="bun-runtime-btn"
                onClick={() => setRuntime(rt.id)}
              >
                <BrandIcon id={rt.icon} size={15} />
                <span>{rt.label}</span>
              </button>
            );
          })}
        </div>

        <div className="bun-chart-tabs" role="tablist" aria-label="Hero benchmark rubrics">
          {tabs.map((item) => {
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
                            className={`bun-band-ratio${row.ratio < 1.05 ? " is-neutral" : ""}`}
                            style={{ left: `calc(${Math.max(withWidth, 2.5)}% + 8px)` }}
                          >
                            {formatRatioShort(row.ratio)}
                          </span>
                        ) : (
                          <span
                            className="bun-band-ratio is-inside"
                            style={{ left: "8px", color: "#ffffff" }}
                          >
                            {formatRatioShort(row.ratio)}
                          </span>
                        )}
                      </div>
                      <span className="bun-band-val is-with">
                        {formatHeroValue(withShown, tab.unit)}
                      </span>
                    </div>

                    <div className="bun-band-row">
                      <div className="bun-band-track">
                        <div
                          className="bun-band-bar bar-native"
                          style={{ width: `${withoutWidth}%` }}
                        />
                      </div>
                      <span className="bun-band-val is-without">
                        {formatHeroValue(withoutShown, tab.unit)}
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
                const pct = tab.axisMax > 0 ? (tick.value / tab.axisMax) * 100 : 0;
                return (
                  <div key={tick.label} className="bun-tick" style={{ left: `${pct}%` }}>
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
                <span className="bun-replay-dot" aria-hidden="true">
                  ▶
                </span>
                {replaying ? "replaying…" : "replay in real time"}
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
