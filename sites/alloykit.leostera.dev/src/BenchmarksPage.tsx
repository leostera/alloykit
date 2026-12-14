import type { MouseEvent } from "react";
import { PageHeader } from "./SiteChrome";
import { UnifiedBenchmarkMatrix } from "./UnifiedBenchmarkMatrix";

interface BenchmarksPageProps {
  onOpenPlaygroundExample?: (e: MouseEvent<HTMLAnchorElement>, exampleId: string) => void;
  onCopy?: (text: string, message: string) => void;
}

export function BenchmarksPage({ onOpenPlaygroundExample, onCopy }: BenchmarksPageProps) {
  return (
    <section className="page-band benchmarks-page-band" aria-labelledby="benchmarks-page-title">
      <div className="container">
        <PageHeader id="benchmarks-page-title" title="Benchmarks">
          Switch runtimes or click any row to inspect full bundle, throughput, memory, and cold-boot
          results.
        </PageHeader>

        <UnifiedBenchmarkMatrix
          syncUrl
          onOpenPlaygroundExample={onOpenPlaygroundExample}
          onCopy={onCopy}
        />
      </div>
    </section>
  );
}
