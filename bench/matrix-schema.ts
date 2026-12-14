export type MatrixRuntimeId = "workerd" | "node" | "bun" | "jsc" | "browser";
export type MatrixSutKind = "app" | "lib" | "ts";

export interface MatrixRuntimeDef {
  readonly id: MatrixRuntimeId;
  readonly label: string;
  readonly icon: string;
  readonly speedCol: string;
  readonly memCol: string;
  readonly bootCol: string;
}

export interface MatrixCell {
  readonly headline: string;
  readonly before: string;
  readonly after: string;
  readonly unit?: string;
  readonly tone: "good" | "neutral";
}

export interface MatrixPercentilesNs {
  readonly p50: number;
  readonly p90: number;
  readonly p95: number;
  readonly p99: number;
  readonly p999: number;
}

export interface MatrixMemoryPlot {
  readonly title: string;
  readonly xStart: string;
  readonly xMid: string;
  readonly xEnd: string;
  readonly unit: "KB" | "MB";
  readonly native: readonly number[];
  readonly compiled: readonly number[];
}

export interface MatrixBarRow {
  readonly label: string;
  readonly nativeVal: number;
  readonly compiledVal: number;
  readonly before: string;
  readonly after: string;
  readonly ratio: string;
  readonly tone: "good" | "neutral";
}

export interface MatrixBarPanel {
  readonly title: string;
  readonly caption?: string;
  readonly rows: readonly MatrixBarRow[];
}

export interface MatrixTelemetry {
  readonly volume?: string;
  readonly errorRate?: string;
  readonly minifiedBundle?: string;
  readonly extraLabel?: string;
  readonly extraValue?: string;
  readonly percentiles?: {
    readonly native: MatrixPercentilesNs;
    readonly compiled: MatrixPercentilesNs;
    readonly caption: string;
  };
  readonly memoryPlot?: MatrixMemoryPlot;
  readonly barPanels?: readonly MatrixBarPanel[];
}

export interface MatrixRuntimeEntry {
  readonly bundle?: MatrixCell;
  readonly speed?: MatrixCell;
  readonly memory?: MatrixCell;
  readonly boot?: MatrixCell;
  readonly telemetry: MatrixTelemetry;
}

export interface MatrixSut {
  readonly slug: string;
  readonly name: string;
  readonly summary: string;
  readonly kind: MatrixSutKind;
  readonly icon: string;
  readonly correctness: string;
  readonly reproduceCmd: string;
  readonly reproduceNotes: string;
  readonly sourceLabel?: string;
  readonly href?: string;
  readonly playgroundExample?: string;
  readonly workloadSource?: string;
  readonly runtimes: Partial<Record<MatrixRuntimeId, MatrixRuntimeEntry>>;
}

export interface BenchmarkMatrix {
  readonly schemaVersion: 1;
  readonly generatedAt: string;
  readonly machine: {
    readonly cpu: string;
    readonly platform: string;
    readonly arch: string;
  };
  readonly runtimes: readonly MatrixRuntimeDef[];
  readonly suts: readonly MatrixSut[];
}
