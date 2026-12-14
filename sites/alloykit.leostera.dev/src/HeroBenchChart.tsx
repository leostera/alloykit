import { useEffect, useRef, useState, type MouseEvent } from "react";
import rawRealApps from "../../../bench/results/real-apps.json";
import rawStacksMulti from "../../../bench/results/stacks-multi-runtime.json";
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
const STACKS = (rawStacksMulti as any).stacks;
const MACHINE_CPU = (rawStacksMulti as any).machine?.cpu ?? "Apple Silicon";
const MACHINE_PLAT = (rawStacksMulti as any).machine?.platform ?? "darwin";

function nsToOpsPerSec(ns: number): number {
  return ns > 0 ? 1e9 / ns : 0;
}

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

  const cfApp = REAL_APPS.cloudflareViteReact;
  const trpcApp = REAL_APPS.trpcCloudflare;
  const drizzle = STACKS.drizzle;
  const effect = STACKS.effect;
  const honoEffect = STACKS.honoEffect;

  // 2 real upstream apps + 3 flagship libraries (identical 5 rows across all 4 tabs & 3 runtimes)
  const bundleRows: readonly LibraryBandRow[] = [
    {
      id: "cfapp",
      kind: "app",
      library: "CF Vite+React",
      version: "App · cloudflare",
      withAlloy: cfApp.bundle.compiledGzKb,
      withoutAlloy: cfApp.bundle.nativeGzKb,
      ratio: cfApp.bundle.nativeGzKb / cfApp.bundle.compiledGzKb,
    },
    {
      id: "trpcapp",
      kind: "app",
      library: "tRPC Worker",
      version: "App · trpc/trpc",
      withAlloy: trpcApp.bundle.compiledGzKb,
      withoutAlloy: trpcApp.bundle.nativeGzKb,
      ratio: trpcApp.bundle.nativeGzKb / trpcApp.bundle.compiledGzKb,
    },
    {
      id: "drizzle",
      kind: "lib",
      library: "Drizzle ORM",
      version: "Lib · SQL",
      withAlloy: drizzle.bundle.compiledGzBytes / 1024,
      withoutAlloy: drizzle.bundle.nativeGzBytes / 1024,
      ratio: drizzle.bundle.nativeGzBytes / drizzle.bundle.compiledGzBytes,
    },
    {
      id: "effect",
      kind: "lib",
      library: "EffectTS",
      version: "Lib · v4",
      withAlloy: effect.bundle.compiledGzBytes / 1024,
      withoutAlloy: effect.bundle.nativeGzBytes / 1024,
      ratio: effect.bundle.nativeGzBytes / effect.bundle.compiledGzBytes,
    },
    {
      id: "hono",
      kind: "lib",
      library: "Hono + Effect",
      version: "Lib · v5 + v4",
      withAlloy: honoEffect.bundle.compiledGzBytes / 1024,
      withoutAlloy: honoEffect.bundle.nativeGzBytes / 1024,
      ratio: honoEffect.bundle.nativeGzBytes / honoEffect.bundle.compiledGzBytes,
    },
  ];

  const appRt = (app: any) => app[runtime];
  const stackRt = (s: any) => s[runtime];

  const speedRows: readonly LibraryBandRow[] = [
    {
      id: "cfapp",
      kind: "app",
      library: "CF Vite+React",
      version: "App · req/s",
      withAlloy: appRt(cfApp).nsPerReq.compiledRps,
      withoutAlloy: appRt(cfApp).nsPerReq.nativeRps,
      ratio: appRt(cfApp).nsPerReq.speedup,
    },
    {
      id: "trpcapp",
      kind: "app",
      library: "tRPC Worker",
      version: "App · req/s",
      withAlloy: appRt(trpcApp).nsPerReq.compiledRps,
      withoutAlloy: appRt(trpcApp).nsPerReq.nativeRps,
      ratio: appRt(trpcApp).nsPerReq.speedup,
    },
    {
      id: "drizzle",
      kind: "lib",
      library: "Drizzle ORM",
      version: "Lib · queries/s",
      withAlloy: nsToOpsPerSec(stackRt(drizzle).nsPerOp.compiled),
      withoutAlloy: nsToOpsPerSec(stackRt(drizzle).nsPerOp.native),
      ratio: stackRt(drizzle).nsPerOp.speedup,
    },
    {
      id: "effect",
      kind: "lib",
      library: "EffectTS",
      version: "Lib · ops/s",
      withAlloy: nsToOpsPerSec(stackRt(effect).nsPerOp.compiled),
      withoutAlloy: nsToOpsPerSec(stackRt(effect).nsPerOp.native),
      ratio: stackRt(effect).nsPerOp.speedup,
    },
    {
      id: "hono",
      kind: "lib",
      library: "Hono + Effect",
      version: "Lib · req/s",
      withAlloy: nsToOpsPerSec(stackRt(honoEffect).nsPerOp.compiled),
      withoutAlloy: nsToOpsPerSec(stackRt(honoEffect).nsPerOp.native),
      ratio: stackRt(honoEffect).nsPerOp.speedup,
    },
  ];

  const memVal = (entry: any, isWorkerd: boolean) =>
    isWorkerd ? entry.rssDeltaPerIsolateKb : entry.coldHeapDeltaKb;
  const bootVal = (entry: any, isWorkerd: boolean) =>
    isWorkerd ? entry.coldBootDeltaPerIsolateMs : entry.coldStartupDeltaMs;
  const isWd = runtime === "workerd";

  const memRows: readonly LibraryBandRow[] = [
    {
      id: "cfapp",
      kind: "app",
      library: "CF Vite+React",
      version: "App · cloudflare",
      withAlloy: memVal(appRt(cfApp), isWd).compiled,
      withoutAlloy: memVal(appRt(cfApp), isWd).native,
      ratio: memVal(appRt(cfApp), isWd).ratio,
    },
    {
      id: "trpcapp",
      kind: "app",
      library: "tRPC Worker",
      version: "App · trpc/trpc",
      withAlloy: memVal(appRt(trpcApp), isWd).compiled,
      withoutAlloy: memVal(appRt(trpcApp), isWd).native,
      ratio: memVal(appRt(trpcApp), isWd).ratio,
    },
    {
      id: "drizzle",
      kind: "lib",
      library: "Drizzle ORM",
      version: "Lib · SQL",
      withAlloy: memVal(stackRt(drizzle), isWd).compiled,
      withoutAlloy: memVal(stackRt(drizzle), isWd).native,
      ratio: memVal(stackRt(drizzle), isWd).ratio,
    },
    {
      id: "effect",
      kind: "lib",
      library: "EffectTS",
      version: "Lib · v4",
      withAlloy: memVal(stackRt(effect), isWd).compiled,
      withoutAlloy: memVal(stackRt(effect), isWd).native,
      ratio: memVal(stackRt(effect), isWd).ratio,
    },
    {
      id: "hono",
      kind: "lib",
      library: "Hono + Effect",
      version: "Lib · v5 + v4",
      withAlloy: memVal(stackRt(honoEffect), isWd).compiled,
      withoutAlloy: memVal(stackRt(honoEffect), isWd).native,
      ratio: memVal(stackRt(honoEffect), isWd).ratio,
    },
  ];

  const bootRows: readonly LibraryBandRow[] = [
    {
      id: "cfapp",
      kind: "app",
      library: "CF Vite+React",
      version: "App · cloudflare",
      withAlloy: bootVal(appRt(cfApp), isWd).compiled,
      withoutAlloy: bootVal(appRt(cfApp), isWd).native,
      ratio: bootVal(appRt(cfApp), isWd).speedup,
    },
    {
      id: "trpcapp",
      kind: "app",
      library: "tRPC Worker",
      version: "App · trpc/trpc",
      withAlloy: bootVal(appRt(trpcApp), isWd).compiled,
      withoutAlloy: bootVal(appRt(trpcApp), isWd).native,
      ratio: bootVal(appRt(trpcApp), isWd).speedup,
    },
    {
      id: "drizzle",
      kind: "lib",
      library: "Drizzle ORM",
      version: "Lib · SQL",
      withAlloy: bootVal(stackRt(drizzle), isWd).compiled,
      withoutAlloy: bootVal(stackRt(drizzle), isWd).native,
      ratio: bootVal(stackRt(drizzle), isWd).speedup,
    },
    {
      id: "effect",
      kind: "lib",
      library: "EffectTS",
      version: "Lib · v4",
      withAlloy: bootVal(stackRt(effect), isWd).compiled,
      withoutAlloy: bootVal(stackRt(effect), isWd).native,
      ratio: bootVal(stackRt(effect), isWd).speedup,
    },
    {
      id: "hono",
      kind: "lib",
      library: "Hono + Effect",
      version: "Lib · v5 + v4",
      withAlloy: bootVal(stackRt(honoEffect), isWd).compiled,
      withoutAlloy: bootVal(stackRt(honoEffect), isWd).native,
      ratio: bootVal(stackRt(honoEffect), isWd).speedup,
    },
  ];

  return [
    makeTab({
      id: "bundle",
      tabLabel: "Bundle",
      title: isWd ? "Worker bundle size" : "ESM bundle size",
      subtitle: `Gzipped KB · ${rtLabel} · lower is better`,
      unit: "kb",
      rows: bundleRows,
      note: "2 real upstream GitHub apps + 3 libraries · zero eval, CSP-safe.",
    }),
    makeTab({
      id: "latency",
      tabLabel: "Speed",
      title: "Throughput",
      subtitle: `Ops/sec · ${rtLabel} · higher is better`,
      unit: "ops",
      higherIsBetter: true,
      rows: speedRows,
      note: `Warmed-up throughput on ${rtLabel} · output parity verified.`,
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

export function HeroBenchChart({ onOpenBenchmarks }: HeroBenchChartProps) {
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
                          <span className="bun-band-ratio is-inside">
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
              <a
                href="/benchmarks"
                className="bun-full-link"
                onClick={onOpenBenchmarks}
              >
                all benchmarks →
              </a>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
