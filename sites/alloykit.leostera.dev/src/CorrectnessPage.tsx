import type { CorrectnessMatrix } from "../../../bench/correctness-schema";
import rawCorrectness from "../../../bench/results/correctness.json";
import { UnifiedCorrectnessMatrix } from "./UnifiedCorrectnessMatrix";

const MATRIX = rawCorrectness as unknown as CorrectnessMatrix;

interface CorrectnessPageProps {
  onCopy?: (text: string, message: string) => void;
}

export function CorrectnessPage({ onCopy }: CorrectnessPageProps) {
  return (
    <section className="page-band benchmarks-page-band" aria-labelledby="correctness-page-title">
      <div className="container">
        <div className="benchmarks-page-head correctness-page-head">
          <h1 id="correctness-page-title">Correctness</h1>
          <p>
            AlloyKit is rigorously tested with 5 independent methodologies, currently passing{" "}
            <span className="cmatrix-inline-pill is-win">
              ✓ {MATRIX.totals.passingChecks.toLocaleString("en-US")} checks
            </span>{" "}
            with{" "}
            <span className="cmatrix-inline-pill">{MATRIX.totals.regressions} regressions</span>. We
            run unmodified upstream test suites to verify libraries still pass their own tests after
            optimization, differential oracles and AST fuzzers to assert behavioral equivalence
            across every pass, real open-source Workers and browser apps end-to-end, and production
            trace verification on services deployed at the edge. In addition, our compiler pipeline
            and rewrite passes are formally verified with Spock and mechanized in Lean 4.
          </p>
        </div>

        <UnifiedCorrectnessMatrix syncUrl onCopy={onCopy} />
      </div>
    </section>
  );
}
