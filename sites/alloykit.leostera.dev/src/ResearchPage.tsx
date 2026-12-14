import { RESEARCH_PAPERS } from "./research";
import { PageHeader } from "./SiteChrome";

interface ResearchPageProps {
  onCopyBibtex: (bibtex: string, title: string) => void;
  onNavigateHome: () => void;
}

export function ResearchPage({ onCopyBibtex }: ResearchPageProps) {
  return (
    <section className="page-band benchmarks-page-band research-page" aria-labelledby="research-title">
      <div className="container">
        <PageHeader id="research-title" title="Research">
          Technical reports and formal work behind AlloyKit&apos;s bundle-time compilers.
        </PageHeader>

        <div className="paper-list">
          {RESEARCH_PAPERS.map((paper) => (
            <article key={paper.id} className="paper-row" aria-labelledby={`paper-${paper.id}`}>
              <div className="paper-row-top">
                <h2 id={`paper-${paper.id}`}>
                  <a href={paper.pdfUrl}>{paper.title}</a>
                </h2>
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

              <div className="paper-row-meta">
                <span>{paper.date}</span>
                <span aria-hidden="true">·</span>
                <span>{paper.author}</span>
                <span aria-hidden="true">·</span>
                <span>{paper.company}</span>
              </div>

              <p className="paper-row-desc">{paper.description}</p>
            </article>
          ))}
        </div>
      </div>
    </section>
  );
}
