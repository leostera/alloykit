import { useState, type ReactNode } from "react";
import { CODE_EXAMPLES, type CodeTabId } from "./codeExamples";

interface CodeStageProps {
  onCopy: (code: string, label: string) => void;
}

const KEYWORDS = new Set([
  "import",
  "from",
  "export",
  "function",
  "const",
  "let",
  "return",
  "if",
  "else",
  "switch",
  "case",
  "default",
  "class",
  "extends",
  "new",
  "typeof",
  "yield",
  "await",
  "async",
  "readonly",
  "in",
  "null",
  "undefined",
  "true",
  "false",
]);

const API_TYPES = new Set([
  "Effect",
  "Layer",
  "Context",
  "ManagedRuntime",
  "Data",
  "Schema",
  "Fiber",
  "Schedule",
  "Array",
  "NotFound",
  "Users",
  "UsersLive",
  "AppRuntime",
  "ProfileRepo",
  "Req",
  "unknown",
  "string",
]);

const TOKEN_RE =
  /(\/\/[^\n]*|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\b\d+(?:\.\d+)?\b|\b[A-Za-z_$][A-Za-z0-9_$]*\b)/g;

export function highlightLine(line: string): ReactNode[] {
  const nodes: ReactNode[] = [];
  let last = 0;
  let key = 0;

  for (const match of line.matchAll(TOKEN_RE)) {
    const idx = match.index ?? 0;
    if (idx > last) {
      nodes.push(line.slice(last, idx));
    }
    const token = match[0];
    let cls: string | null = null;
    if (token.startsWith("//")) {
      cls = "tok-cmt";
    } else if (token.startsWith('"') || token.startsWith("'")) {
      cls = "tok-str";
    } else if (/^\d/.test(token)) {
      cls = "tok-num";
    } else if (KEYWORDS.has(token)) {
      cls = "tok-kw";
    } else if (API_TYPES.has(token)) {
      cls = "tok-type";
    } else if (token.startsWith("__ak_") || token.startsWith("_")) {
      cls = "tok-ak";
    }

    if (cls) {
      nodes.push(
        <span key={key++} className={cls}>
          {token}
        </span>,
      );
    } else {
      nodes.push(token);
    }
    last = idx + token.length;
  }

  if (last < line.length) {
    nodes.push(line.slice(last));
  }
  return nodes;
}

function CodePane({
  title,
  tag,
  code,
  tone,
  onCopy,
}: {
  title: string;
  tag: string;
  code: string;
  tone: "source" | "compiled";
  onCopy: () => void;
}) {
  const lines = code.split("\n");
  return (
    <div className={`code-pane code-pane-${tone}`}>
      <div className="code-pane-head">
        <div className="code-pane-meta">
          <span className="code-pane-file">{title}</span>
          <span className={`code-pane-tag tag-${tone}`}>{tag}</span>
        </div>
        <button
          type="button"
          className="code-copy-btn"
          onClick={onCopy}
          aria-label={`Copy ${title}`}
        >
          Copy
        </button>
      </div>
      <div className="code-scroll" tabIndex={0} role="region" aria-label={`${title} source code`}>
        <pre>
          <code>
            {lines.map((line, i) => (
              <span key={i} className="code-line">
                <span className="code-ln" aria-hidden="true">
                  {i + 1}
                </span>
                <span className="code-txt">{highlightLine(line)}</span>
              </span>
            ))}
          </code>
        </pre>
      </div>
    </div>
  );
}

export function CodeStage({ onCopy }: CodeStageProps) {
  const [activeId, setActiveId] = useState<CodeTabId>("lowering");
  const [mobileSide, setMobileSide] = useState<"left" | "right">("right");
  const active = CODE_EXAMPLES.find((t) => t.id === activeId) ?? CODE_EXAMPLES[0]!;

  return (
    <div className="code-stage">
      <div className="code-stage-bar">
        <div className="stage-tabs" role="tablist" aria-label="Code compilation examples">
          {CODE_EXAMPLES.map((tab) => (
            <button
              key={tab.id}
              type="button"
              role="tab"
              aria-selected={activeId === tab.id}
              className="stage-tab"
              onClick={() => setActiveId(tab.id)}
            >
              {tab.label}
            </button>
          ))}
        </div>
        <div className="mobile-side-switch" role="group" aria-label="Code view side">
          <button
            type="button"
            aria-pressed={mobileSide === "left"}
            onClick={() => setMobileSide("left")}
          >
            {active.leftTitle}
          </button>
          <button
            type="button"
            aria-pressed={mobileSide === "right"}
            onClick={() => setMobileSide("right")}
          >
            {active.rightTitle}
          </button>
        </div>
      </div>

      <div className={`code-split mobile-show-${mobileSide}`}>
        <CodePane
          title={active.leftTitle}
          tag={active.leftTag}
          code={active.leftCode}
          tone="source"
          onCopy={() => onCopy(active.leftCode, active.leftTitle)}
        />
        <CodePane
          title={active.rightTitle}
          tag={active.rightTag}
          code={active.rightCode}
          tone="compiled"
          onCopy={() => onCopy(active.rightCode, active.rightTitle)}
        />
      </div>

      <div className="code-stage-foot">
        <span>{active.footnote}</span>
      </div>
    </div>
  );
}
