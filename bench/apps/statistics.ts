export const RUNTIMES = ["workerd", "node", "bun"] as const;
export type Runtime = typeof RUNTIMES[number];
export type Variant = "original" | "compiled";

export interface Sample {
  latencyUs: number[];
  elapsedMs: number;
  bytes: number;
  rssKiB: number | null;
  coldRssKiB: number | null;
  spawnToBodyMs?: number;
  importToBodyMs?: number;
}

export type Block = Record<Variant, Sample> & { order: readonly Variant[] };

export function orderFor(block: number, app: number): readonly Variant[] {
  return (block + app) % 2 ? ["compiled", "original"] : ["original", "compiled"];
}

function positive(values: number[]) {
  if (!values.length || values.some(x => !Number.isFinite(x) || x <= 0)) {
    throw new Error("Missing or invalid measurement");
  }
}

export function median(values: number[]) {
  positive(values);
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[mid]! : (sorted[mid - 1]! + sorted[mid]!) / 2;
}

export function paired(original: number[], compiled: number[]) {
  if (original.length !== compiled.length) throw new Error("Unpaired measurements");
  const before = median(original);
  const after = median(compiled);
  const gains = original.map((v, i) => v / compiled[i]!);
  return { original: before, compiled: after, ratio: median(gains), min: Math.min(...gains), max: Math.max(...gains) };
}

function distribution(samples: Sample[]) {
  const values = samples.flatMap(x => x.latencyUs).sort((a, b) => a - b);
  positive(values);
  const seconds = samples.reduce((sum, x) => sum + x.elapsedMs, 0) / 1000;
  const bytes = samples.reduce((sum, x) => sum + x.bytes, 0);
  return {
    count: values.length, bytes, seconds,
    serialOpsPerSecond: values.length / seconds, bodyBytesPerSecond: bytes / seconds,
    p50: median(values), p95: values[Math.ceil(values.length * .95) - 1]!,
    p99: values[Math.ceil(values.length * .99) - 1]!, max: values.at(-1)!,
  };
}

export function summarize(blocks: Block[], runtime: Runtime | "http", expected: { blocks: number; samples: number }) {
  if (blocks.length !== expected.blocks) throw new Error("Incomplete block set");
  const original = blocks.map(b => b.original);
  const compiled = blocks.map(b => b.compiled);
  for (const x of [...original, ...compiled]) {
    if (x.latencyUs.length !== expected.samples) throw new Error("Missing samples");
    positive([x.elapsedMs]);
  }
  const latency = (x: Sample) => median(x.latencyUs);
  const startup = (x: Sample) => (runtime === "workerd" || runtime === "http" ? x.spawnToBodyMs : x.importToBodyMs) ?? NaN;
  return {
    latencyUs: paired(original.map(latency), compiled.map(latency)),
    firstBodyMs: paired(original.map(startup), compiled.map(startup)),
    rssKiB: [...original, ...compiled].every(x => x.rssKiB !== null)
      ? paired(original.map(x => x.rssKiB!), compiled.map(x => x.rssKiB!)) : null,
    distributionUs: { original: distribution(original), compiled: distribution(compiled) },
  };
}

type Score = { id: string; status: string; ratio?: number };

// Require the predeclared set exactly once. No best-of-runtime selection,
// dropping slow rows, or treating missing observations as neutral results.
export function completeGeomean(expected: readonly string[], rows: Score[]): number | null {
  if (!expected.length || expected.length !== rows.length || new Set(expected).size !== expected.length ||
      new Set(rows.map(x => x.id)).size !== rows.length ||
      rows.some(x => x.status !== "passed" || !expected.includes(x.id) ||
        !Number.isFinite(x.ratio) || !(x.ratio! > 0))) return null;
  return Math.exp(rows.reduce((s, x) => s + Math.log(x.ratio!), 0) / rows.length);
}
