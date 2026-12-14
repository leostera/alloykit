export type CorrectnessCategoryId = "all" | "upstream" | "oracles" | "apps" | "edge" | "formal";

export type CorrectnessKind = "upstream" | "oracle" | "fuzz" | "app" | "edge" | "proof";

export interface CorrectnessCategoryMeta {
  readonly id: CorrectnessCategoryId;
  readonly label: string;
  readonly description: string;
}

export interface CorrectnessFact {
  readonly label: string;
  readonly value: string;
}

export interface CorrectnessBreakdownRow {
  readonly name: string;
  readonly target: string;
  readonly passed: number;
  readonly total: number;
  readonly note?: string;
}

export interface CorrectnessSuite {
  readonly slug: string;
  readonly name: string;
  readonly category: Exclude<CorrectnessCategoryId, "all">;
  readonly kind: CorrectnessKind;
  readonly icon: string;
  readonly status: "pass";
  readonly passed: number;
  readonly total: number;
  readonly unit: string;
  readonly scope: string;
  readonly parity: string;
  readonly summary: string;
  readonly sourceLabel: string;
  readonly href: string;
  readonly runnerCmd: string;
  readonly facts: readonly CorrectnessFact[];
  readonly breakdown: readonly CorrectnessBreakdownRow[];
}

export interface CorrectnessMatrix {
  readonly generatedAt: string;
  readonly compiler: string;
  readonly totals: {
    readonly suites: number;
    readonly passingChecks: number;
    readonly regressions: number;
  };
  readonly categories: readonly CorrectnessCategoryMeta[];
  readonly suites: readonly CorrectnessSuite[];
}
