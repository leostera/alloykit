import type { MouseEvent } from "react";
import { UnifiedBenchmarkMatrix } from "./UnifiedBenchmarkMatrix";

interface BenchmarksPageProps {
  onOpenPlaygroundExample?: (e: MouseEvent<HTMLAnchorElement>, exampleId: string) => void;
  onCopy?: (text: string, message: string) => void;
}

export function BenchmarksPage({ onOpenPlaygroundExample, onCopy }: BenchmarksPageProps) {
  return (
    <section className="page-band benchmarks-page-band" aria-labelledby="benchmarks-page-title">
      <div className="container">
        <div className="benchmarks-page-head">
          <h1 id="benchmarks-page-title">Benchmarks</h1>
          <p>
            Switch runtimes or click any row to inspect full bundle, throughput, memory, and
            cold-boot results.
          </p>
        </div>

        <UnifiedBenchmarkMatrix
          syncUrl
          onOpenPlaygroundExample={onOpenPlaygroundExample}
          onCopy={onCopy}
        />
      </div>
    </section>
  );
}
