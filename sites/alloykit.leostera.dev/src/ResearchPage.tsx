import { RESEARCH_PAPERS } from "./research";

interface ResearchPageProps {
  onCopyBibtex: (bibtex: string, title: string) => void;
  onNavigateHome: () => void;
}

export function ResearchPage({ onCopyBibtex, onNavigateHome }: ResearchPageProps) {
  return (
    <section className="research-page" aria-labelledby="research-title">
      <div className="container">
        <div className="research-header">
          <a
            href="/"
            className="research-back"
            onClick={(e) => {
              if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
              e.preventDefault();
              onNavigateHome();
            }}
          >
            ← Back to AlloyKit
          </a>
          <h1 id="research-title">Research</h1>
          <p className="research-lede">
            Technical reports and formal work behind AlloyKit's bundle-time compilers.
          </p>
        </div>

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
