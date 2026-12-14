import { UnifiedCorrectnessMatrix } from "./UnifiedCorrectnessMatrix";

interface CorrectnessPageProps {
  onCopy?: (text: string, message: string) => void;
}

export function CorrectnessPage({ onCopy }: CorrectnessPageProps) {
  return (
    <section className="page-band benchmarks-page-band" aria-labelledby="correctness-page-title">
      <div className="container">
        <div className="benchmarks-page-head">
          <h1 id="correctness-page-title">Correctness</h1>
          <p>
            Every upstream test suite, differential oracle, fuzzer, real app parity check, and
            soundness proof run against AlloyKit. Click any row to inspect details or reproduce.
          </p>
        </div>

        <UnifiedCorrectnessMatrix syncUrl onCopy={onCopy} />
      </div>
    </section>
  );
}
