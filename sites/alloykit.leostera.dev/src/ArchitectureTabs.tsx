import { useState, type KeyboardEvent } from "react";
import { ARCHITECTURE_TABS } from "./codeExamples";

export function ArchitectureTabs() {
  const [index, setIndex] = useState(0);
  const active = ARCHITECTURE_TABS[index] ?? ARCHITECTURE_TABS[0]!;

  function handleKeyDown(e: KeyboardEvent<HTMLDivElement>) {
    if (e.key === "ArrowRight") {
      e.preventDefault();
      setIndex((i) => (i + 1) % ARCHITECTURE_TABS.length);
    } else if (e.key === "ArrowLeft") {
      e.preventDefault();
      setIndex((i) => (i - 1 + ARCHITECTURE_TABS.length) % ARCHITECTURE_TABS.length);
    } else if (e.key === "Home") {
      e.preventDefault();
      setIndex(0);
    } else if (e.key === "End") {
      e.preventDefault();
      setIndex(ARCHITECTURE_TABS.length - 1);
    }
  }

  return (
    <div className="arch-shell">
      <div
        className="arch-tablist"
        role="tablist"
        aria-label="Compiler architecture"
        onKeyDown={handleKeyDown}
      >
        {ARCHITECTURE_TABS.map((tab, i) => (
          <button
            key={tab.id}
            type="button"
            role="tab"
            id={`arch-tab-${tab.id}`}
            aria-selected={index === i}
            aria-controls={`arch-panel-${tab.id}`}
            tabIndex={index === i ? 0 : -1}
            className="arch-tab"
            onClick={() => setIndex(i)}
          >
            {tab.title}
          </button>
        ))}
      </div>

      <div
        className="arch-panel"
        role="tabpanel"
        id={`arch-panel-${active.id}`}
        aria-labelledby={`arch-tab-${active.id}`}
      >
        <div className="arch-copy">
          <h3>{active.title}</h3>
          <p className="arch-summary">{active.summary}</p>
          <ul className="arch-points">
            {active.points.map((point) => (
              <li key={point}>{point}</li>
            ))}
          </ul>
        </div>

        <div className="arch-trace" aria-label={active.traceTitle}>
          <div className="arch-trace-head">
            <span className="trace-dot" aria-hidden="true" />
            <span>{active.traceTitle}</span>
          </div>
          <pre className="arch-trace-body">
            <code>
              {active.traceLines.map((line, i) => (
                <span key={i} className={`trace-line trace-${line.kind}`}>
                  {line.text}
                </span>
              ))}
            </code>
          </pre>
        </div>
      </div>
    </div>
  );
}
