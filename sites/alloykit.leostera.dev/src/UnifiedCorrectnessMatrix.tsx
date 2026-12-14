import { Fragment, useEffect, useState } from "react";
import type {
  CorrectnessCategoryId,
  CorrectnessMatrix,
  CorrectnessSuite,
} from "../../../bench/correctness-schema";
import rawCorrectness from "../../../bench/results/correctness.json";
import { BrandIcon, type BrandIconId } from "./brandIcons";

const MATRIX = rawCorrectness as unknown as CorrectnessMatrix;

const VALID_CATEGORIES = new Set<CorrectnessCategoryId>(MATRIX.categories.map((c) => c.id));

const KIND_LABELS: Record<CorrectnessSuite["kind"], string> = {
  upstream: "OSS",
  oracle: "Oracle",
  fuzz: "Fuzz",
  app: "App",
  proof: "Proof",
};

function readInitialCategory(): CorrectnessCategoryId {
  if (typeof window === "undefined") return "all";
  const c = new URLSearchParams(window.location.search).get("category");
  if (c && VALID_CATEGORIES.has(c as CorrectnessCategoryId)) {
    return c as CorrectnessCategoryId;
  }
  return "all";
}

function readInitialExpanded(): string | null {
  if (typeof window === "undefined") return null;
  const m = /^\/correctness\/([^/?#]+)\/?$/.exec(window.location.pathname);
  if (m) {
    const slug = decodeURIComponent(m[1]);
    if (MATRIX.suites.some((s) => s.slug === slug)) return slug;
  }
  return null;
}

function buildReproducePrompt(suite: CorrectnessSuite): string {
  return [
    `Reproduce the AlloyKit correctness suite "${suite.name}" (${suite.passed.toLocaleString("en-US")} / ${suite.total.toLocaleString("en-US")} ${suite.unit}, ${suite.parity}).`,
    "",
    `Summary: ${suite.summary}`,
    `Source: ${suite.href}`,
    "",
    "Run from the AlloyKit repository root:",
    `  ${suite.runnerCmd}`,
    "",
    "Verify that all tests pass with 0 regressions against the uncompiled baseline.",
  ].join("\n");
}

function shareUrlFor(slug: string, category: CorrectnessCategoryId): string {
  const origin =
    typeof window !== "undefined" ? window.location.origin : "https://alloykit.leostera.dev";
  const qs = category === "all" ? "" : `?category=${encodeURIComponent(category)}`;
  return `${origin}/correctness/${encodeURIComponent(slug)}${qs}`;
}

interface UnifiedCorrectnessMatrixProps {
  syncUrl?: boolean;
  onCopy?: (text: string, message: string) => void;
}

export function UnifiedCorrectnessMatrix({
  syncUrl = false,
  onCopy,
}: UnifiedCorrectnessMatrixProps) {
  const [category, setCategory] = useState<CorrectnessCategoryId>(readInitialCategory);
  const [expandedSlug, setExpandedSlug] = useState<string | null>(readInitialExpanded);
  const [copiedPromptSlug, setCopiedPromptSlug] = useState<string | null>(null);
  const [copiedLinkSlug, setCopiedLinkSlug] = useState<string | null>(null);

  const visibleSuites =
    category === "all" ? MATRIX.suites : MATRIX.suites.filter((s) => s.category === category);

  useEffect(() => {
    if (!syncUrl || typeof window === "undefined") return;
    const onPop = () => {
      setCategory(readInitialCategory());
      setExpandedSlug(readInitialExpanded());
    };
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, [syncUrl]);

  const updateUrl = (nextSlug: string | null, nextCat: CorrectnessCategoryId) => {
    if (!syncUrl || typeof window === "undefined") return;
    const base = nextSlug ? `/correctness/${encodeURIComponent(nextSlug)}` : "/correctness";
    const qs = nextCat === "all" ? "" : `?category=${encodeURIComponent(nextCat)}`;
    const target = `${base}${qs}`;
    if (`${window.location.pathname}${window.location.search}` !== target) {
      window.history.replaceState(null, "", target);
    }
  };

  const selectCategory = (next: CorrectnessCategoryId) => {
    setCategory(next);
    const keepExpanded =
      expandedSlug &&
      (next === "all" || MATRIX.suites.find((s) => s.slug === expandedSlug)?.category === next)
        ? expandedSlug
        : null;
    setExpandedSlug(keepExpanded);
    updateUrl(keepExpanded, next);
  };

  const toggleRow = (slug: string) => {
    const next = expandedSlug === slug ? null : slug;
    setExpandedSlug(next);
    updateUrl(next, category);
  };

  const copyText = (text: string, label: string) => {
    if (onCopy) {
      onCopy(text, label);
      return;
    }
    if (typeof navigator !== "undefined" && navigator.clipboard) {
      navigator.clipboard.writeText(text).catch(() => {});
    }
  };

  return (
    <div className="umatrix-shell cmatrix">
      <div className="umatrix-toolbar cmatrix-toolbar">
        <div className="umatrix-runtime-seg" role="tablist" aria-label="Correctness suite category">
          {MATRIX.categories.map((cat) => {
            const active = cat.id === category;
            const count =
              cat.id === "all"
                ? MATRIX.suites.length
                : MATRIX.suites.filter((s) => s.category === cat.id).length;
            return (
              <button
                key={cat.id}
                type="button"
                role="tab"
                aria-selected={active}
                className="umatrix-rt-btn"
                onClick={() => selectCategory(cat.id)}
              >
                <span>{cat.label}</span>
                <span className="cmatrix-tab-count">{count}</span>
              </button>
            );
          })}
        </div>

        <div className="cmatrix-totals" aria-label="Verification summary">
          <span className="cmatrix-total-pill is-win">
            ✓ {MATRIX.totals.passingChecks.toLocaleString("en-US")} passing
          </span>
          <span className="cmatrix-total-pill">{MATRIX.totals.regressions} regressions</span>
        </div>
      </div>

      <div className="umatrix-table-wrap">
        <table className="umatrix-table cmatrix-table">
          <colgroup>
            <col className="cmatrix-col-suite" />
            <col className="cmatrix-col-status" />
            <col className="cmatrix-col-checks" />
            <col className="cmatrix-col-scope" />
            <col className="cmatrix-col-parity" />
          </colgroup>
          <thead>
            <tr>
              <th>Suite</th>
              <th>Status</th>
              <th>Passing</th>
              <th>Scope</th>
              <th>Parity</th>
            </tr>
          </thead>
          <tbody>
            {visibleSuites.map((suite) => {
              const isOpen = expandedSlug === suite.slug;
              return (
                <Fragment key={suite.slug}>
                  <tr
                    className={`umatrix-row${isOpen ? " is-open" : ""}`}
                    onClick={() => toggleRow(suite.slug)}
                    tabIndex={0}
                    aria-expanded={isOpen}
                    onKeyDown={(e) => {
                      if (e.key === "Enter" || e.key === " ") {
                        e.preventDefault();
                        toggleRow(suite.slug);
                      }
                    }}
                  >
                    <td className="umatrix-sut-td">
                      <div className="umatrix-sut">
                        <span
                          className={`umatrix-kind ${suite.kind === "app" || suite.kind === "upstream" ? "is-app" : "is-lib"}`}
                        >
                          {KIND_LABELS[suite.kind]}
                        </span>
                        <span className="umatrix-sut-icon" aria-hidden="true">
                          <BrandIcon id={suite.icon as BrandIconId} size={16} />
                        </span>
                        <span className="umatrix-sut-name">{suite.name}</span>
                        <span className={`umatrix-chev${isOpen ? " is-open" : ""}`} aria-hidden="true">
                          ▾
                        </span>
                      </div>
                    </td>
                    <td>
                      <span className="umatrix-ok">✓ PASS</span>
                    </td>
                    <td>
                      <div className="umatrix-cell">
                        <span className="umatrix-cell-ratio is-win">
                          {suite.passed.toLocaleString("en-US")} /{" "}
                          {suite.total.toLocaleString("en-US")}
                        </span>
                        <span className="umatrix-cell-sub">{suite.unit}</span>
                      </div>
                    </td>
                    <td>
                      <span className="cmatrix-scope-val">{suite.scope}</span>
                    </td>
                    <td>
                      <span className="umatrix-ok">{suite.parity}</span>
                    </td>
                  </tr>

                  {isOpen && (
                    <tr className="umatrix-detail-row">
                      <td colSpan={5}>
                        <div className="umatrix-card">
                          <div className="umatrix-card-top">
                            <p className="umatrix-card-summary">{suite.summary}</p>
                            <div className="umatrix-card-actions">
                              <a
                                href={suite.href}
                                target="_blank"
                                rel="noreferrer"
                                className="umatrix-card-btn is-primary"
                                onClick={(e) => e.stopPropagation()}
                              >
                                {suite.sourceLabel} ↗
                              </a>
                              <button
                                type="button"
                                className={`umatrix-card-btn${copiedPromptSlug === suite.slug ? " is-copied" : ""}`}
                                onClick={(e) => {
                                  e.stopPropagation();
                                  copyText(
                                    buildReproducePrompt(suite),
                                    `Copied reproduce prompt for ${suite.name}`,
                                  );
                                  setCopiedPromptSlug(suite.slug);
                                  window.setTimeout(() => {
                                    setCopiedPromptSlug((cur) => (cur === suite.slug ? null : cur));
                                  }, 2000);
                                }}
                              >
                                {copiedPromptSlug === suite.slug ? "✓ Prompt copied" : "Reproduce"}
                              </button>
                              <button
                                type="button"
                                className="umatrix-card-btn"
                                onClick={(e) => {
                                  e.stopPropagation();
                                  copyText(
                                    shareUrlFor(suite.slug, category),
                                    `Copied link to ${suite.name}`,
                                  );
                                  setCopiedLinkSlug(suite.slug);
                                  window.setTimeout(() => {
                                    setCopiedLinkSlug((cur) => (cur === suite.slug ? null : cur));
                                  }, 2000);
                                }}
                              >
                                {copiedLinkSlug === suite.slug ? "✓ Copied" : "Copy link"}
                              </button>
                            </div>
                          </div>

                          <div className="umatrix-facts">
                            {suite.facts.map((fact) => (
                              <div key={fact.label} className="umatrix-fact">
                                <span>{fact.label}</span>
                                <strong className={fact.label === "Regressions" || fact.label === "Failures" ? "is-good" : undefined}>
                                  {fact.value}
                                </strong>
                              </div>
                            ))}
                          </div>

                          <div className="cmatrix-cmd-bar">
                            <span className="cmatrix-cmd-prompt">$</span>
                            <code>{suite.runnerCmd}</code>
                          </div>

                          {suite.breakdown.length > 0 && (
                            <div className="cmatrix-breakdown-wrap">
                              <table className="cmatrix-breakdown">
                                <thead>
                                  <tr>
                                    <th>Target / Module</th>
                                    <th>Scope</th>
                                    <th className="num">Result</th>
                                  </tr>
                                </thead>
                                <tbody>
                                  {suite.breakdown.map((item) => (
                                    <tr key={`${suite.slug}-${item.name}`}>
                                      <td>
                                        <span className="cmatrix-bd-name">{item.name}</span>
                                        {item.note && (
                                          <span className="cmatrix-bd-note">{item.note}</span>
                                        )}
                                      </td>
                                      <td className="cmatrix-bd-target">{item.target}</td>
                                      <td className="num">
                                        <span className="umatrix-ok">
                                          {item.passed.toLocaleString("en-US")} /{" "}
                                          {item.total.toLocaleString("en-US")}
                                        </span>
                                      </td>
                                    </tr>
                                  ))}
                                </tbody>
                              </table>
                            </div>
                          )}
                        </div>
                      </td>
                    </tr>
                  )}
                </Fragment>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}
