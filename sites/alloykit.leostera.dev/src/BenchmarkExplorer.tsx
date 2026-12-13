import { useState } from "react";
import { BrandIcon, type BrandIconId } from "./brandIcons";
import {
  barPercent,
  BENCH_META,
  BUNDLER_META,
  formatRatio,
  formatValue,
  RUNTIME_BENCHMARKS,
  type BundlerId,
  type MetricRow,
  type RuntimeId,
} from "./benchmarks";

export type BenchRuntimeChoice = "workerd" | "node" | "bun";
export type BenchLibraryChoice =
  | "ts"
  | "honoZod"
  | "effect"
  | "hono"
  | "schema"
  | "drizzle"
  | "xstate"
  | "trpc";

interface RuntimeOption {
  readonly id: BenchRuntimeChoice;
  readonly label: string;
  readonly icon: BrandIconId;
  readonly libraries: readonly BenchLibraryChoice[];
}

interface LibraryOption {
  readonly id: BenchLibraryChoice;
  readonly label: string;
  readonly icon: BrandIconId;
}

export const BENCH_RUNTIME_OPTIONS: readonly RuntimeOption[] = [
  {
    id: "workerd",
    label: "workerd",
    icon: "workers",
    libraries: ["ts", "honoZod", "effect", "hono", "schema", "drizzle", "xstate", "trpc"],
  },
  {
    id: "node",
    label: "Node v26",
    icon: "node",
    libraries: ["ts", "effect"],
  },
  {
    id: "bun",
    label: "Bun 1.4.5",
    icon: "bun",
    libraries: ["ts", "effect"],
  },
];

export const BENCH_LIBRARY_OPTIONS: Record<BenchLibraryChoice, LibraryOption> = {
  ts: { id: "ts", label: "Your Code", icon: "typescript" },
  honoZod: { id: "honoZod", label: "Hono + Zod · alloyc", icon: "hono" },
  effect: { id: "effect", label: "EffectTS", icon: "effect" },
  hono: { id: "hono", label: "Hono + Effect", icon: "hono" },
  schema: { id: "schema", label: "Zod / Schema", icon: "zod" },
  drizzle: { id: "drizzle", label: "Drizzle", icon: "drizzle" },
  xstate: { id: "xstate", label: "XState", icon: "xstate" },
  trpc: { id: "trpc", label: "tRPC", icon: "trpc" },
};

function resolveBenchmarkKey(
  rt: BenchRuntimeChoice,
  lib: BenchLibraryChoice,
): RuntimeId {
  if (rt === "node") return lib === "ts" ? "tsNode" : "node";
  if (rt === "bun") return lib === "ts" ? "tsBun" : "bun";
  if (lib === "effect") return "workerd";
  return lib;
}

interface BenchmarkExplorerProps {
  bundler: BundlerId;
  onCopyConfig: (snippet: string) => void;
}

export function BenchmarkExplorer({ bundler, onCopyConfig }: BenchmarkExplorerProps) {
  const [selectedRuntime, setSelectedRuntime] = useState<BenchRuntimeChoice>("workerd");
  const [selectedLibrary, setSelectedLibrary] = useState<BenchLibraryChoice>("ts");

  const rtOption =
    BENCH_RUNTIME_OPTIONS.find((o) => o.id === selectedRuntime) ?? BENCH_RUNTIME_OPTIONS[0]!;
  const effectiveLibrary: BenchLibraryChoice = rtOption.libraries.includes(selectedLibrary)
    ? selectedLibrary
    : rtOption.libraries[0]!;

  const benchKey = resolveBenchmarkKey(selectedRuntime, effectiveLibrary);
  const data = RUNTIME_BENCHMARKS[benchKey];
  const bundlerMeta = BUNDLER_META[bundler];

  function handleSelectRuntime(next: BenchRuntimeChoice) {
    setSelectedRuntime(next);
    const nextRt = BENCH_RUNTIME_OPTIONS.find((o) => o.id === next)!;
    if (!nextRt.libraries.includes(selectedLibrary)) {
      setSelectedLibrary(nextRt.libraries[0]!);
    }
  }

  const sections: { readonly title: string; readonly rows: readonly MetricRow[] }[] = [
    ...(data.bundle.length > 0 ? [{ title: "Bundle size", rows: data.bundle }] : []),
    ...(data.memory.length > 0 ? [{ title: "Memory & cold boot", rows: data.memory }] : []),
    ...(data.latency.length > 0 ? [{ title: "Speed", rows: data.latency }] : []),
  ];

  return (
    <div className="bench-shell">
      <div className="bench-controls">
        <div className="bench-control-group">
          <span className="bench-control-label">Runtime</span>
          <div className="bench-seg" role="tablist" aria-label="Target runtime">
            {BENCH_RUNTIME_OPTIONS.map((opt) => (
              <button
                key={opt.id}
                type="button"
                role="tab"
                aria-selected={selectedRuntime === opt.id}
                className="bench-pill"
                onClick={() => handleSelectRuntime(opt.id)}
              >
                <span className="bench-pill-icon">
                  <BrandIcon id={opt.icon} size={15} />
                </span>
                <span>{opt.label}</span>
              </button>
            ))}
          </div>
        </div>

        <div className="bench-control-group">
          <span className="bench-control-label">Library</span>
          <div className="bench-seg" role="tablist" aria-label="Library workload">
            {rtOption.libraries.map((libId) => {
              const lib = BENCH_LIBRARY_OPTIONS[libId];
              return (
                <button
                  key={lib.id}
                  type="button"
                  role="tab"
                  aria-selected={effectiveLibrary === lib.id}
                  className="bench-pill"
                  onClick={() => setSelectedLibrary(lib.id)}
                >
                  <span className="bench-pill-icon">
                    <BrandIcon id={lib.icon} size={15} />
                  </span>
                  <span>{lib.label}</span>
                </button>
              );
            })}
          </div>
        </div>
      </div>

      <div className="bench-table-card" role="tabpanel" aria-label={`${rtOption.label} ${BENCH_LIBRARY_OPTIONS[effectiveLibrary].label} benchmarks`}>
        <div className="bench-table-meta">
          <span>{data.engine}</span>
          <span>0 eval · lower is better</span>
        </div>

        <div className="bench-table-scroll">
          <table className="bench-table">
            <thead>
              <tr>
                <th scope="col">Metric</th>
                <th scope="col" className="is-num">
                  Without
                </th>
                <th scope="col" className="is-num">
                  With AlloyKit
                </th>
                <th scope="col" className="is-bar">
                  Comparison
                </th>
                <th scope="col" className="is-num">
                  Gain
                </th>
              </tr>
            </thead>
            <tbody>
              {sections.map((section) => (
                <FragmentRows key={section.title} title={section.title} rows={section.rows} />
              ))}
            </tbody>
          </table>
        </div>

        <div className="bench-config-strip">
          <div className="bench-config-left">
            <span className="bench-config-file">{bundlerMeta.configFile}</span>
            <button
              type="button"
              className="bench-config-btn"
              onClick={() => onCopyConfig(bundlerMeta.snippet)}
              title="Copy bundler plugin line"
            >
              <code>{bundlerMeta.snippet}</code>
            </button>
          </div>
          <span className="bench-provenance">
            Source: <code>{data.sourceFile}</code> on {BENCH_META.cpu} ({BENCH_META.platform})
          </span>
        </div>
      </div>
    </div>
  );
}

function FragmentRows({
  title,
  rows,
}: {
  title: string;
  rows: readonly MetricRow[];
}) {
  return (
    <>
      <tr className="bench-group-row">
        <th colSpan={5} scope="colgroup">
          {title}
        </th>
      </tr>
      {rows.map((row) => {
        const max = Math.max(row.native, row.compiled);
        return (
          <tr key={row.id} className="bench-data-row">
            <td className="bench-cell-metric">{row.label}</td>
            <td className="bench-cell-num is-without">{formatValue(row.native, row.unit)}</td>
            <td className="bench-cell-num is-with">{formatValue(row.compiled, row.unit)}</td>
            <td className="bench-cell-bar" aria-hidden="true">
              <div className="bench-mini-bars">
                <div className="bench-mini-track">
                  <div
                    className="bench-mini-fill is-with"
                    style={{ width: `${barPercent(row.compiled, max)}%` }}
                  />
                </div>
                <div className="bench-mini-track">
                  <div
                    className="bench-mini-fill is-without"
                    style={{ width: `${barPercent(row.native, max)}%` }}
                  />
                </div>
              </div>
            </td>
            <td className="bench-cell-gain">
              <span className="bench-ratio-pill">{formatRatio(row.ratio, row.verb)}</span>
            </td>
          </tr>
        );
      })}
    </>
  );
}
