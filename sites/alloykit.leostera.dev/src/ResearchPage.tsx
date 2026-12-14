import { RESEARCH_PAPERS } from "./research";

interface ResearchPageProps {
  onCopyBibtex: (bibtex: string, title: string) => void;
  onNavigateHome: () => void;
}

export function ResearchPage({ onCopyBibtex }: ResearchPageProps) {
  return (
    <div className="editorial-page">
      <section className="editorial-hero" aria-labelledby="research-title">
        <div className="prose-col">
          <h1 id="research-title">Research</h1>
          <p className="editorial-lede">
            Technical reports and formal work behind AlloyKit&apos;s bundle-time compilers.
          </p>
        </div>
      </section>

      <section className="editorial-index-band" aria-label="Technical papers">
        <div className="prose-col">
          <div className="editorial-index-list">
            {RESEARCH_PAPERS.map((paper) => (
              <article
                key={paper.id}
                className="editorial-index-row"
                aria-labelledby={`paper-${paper.id}`}
              >
                <div className="editorial-row-head">
                  <p className="editorial-byline">
                    <span>{paper.date}</span>
                    <span className="editorial-sep" aria-hidden="true">
                      ·
                    </span>
                    <span>{paper.author}</span>
                    <span className="editorial-sep" aria-hidden="true">
                      ·
                    </span>
                    <span className="editorial-pill">{paper.company}</span>
                  </p>
                  <div className="paper-row-actions">
                    <a className="paper-pdf-btn" href={paper.pdfUrl}>
                      pdf
                    </a>
                    <button
                      type="button"
                      className="paper-bibtex-btn"
                      onClick={() => onCopyBibtex(paper.bibtex, paper.title)}
                    >
                      bibtex
                    </button>
                  </div>
                </div>

                <h2 id={`paper-${paper.id}`}>
                  <a href={paper.pdfUrl}>{paper.title}</a>
                </h2>

                <p className="editorial-summary">{paper.description}</p>
              </article>
            ))}
          </div>
        </div>
      </section>
    </div>
  );
}
