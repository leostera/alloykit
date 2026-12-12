import { useEffect, useRef, useState, type KeyboardEvent, type MouseEvent } from "react";
import { AlloyMark } from "../AlloyMark";
import { BrandIcon, type BrandIconId } from "../brandIcons";
import { highlightLine } from "../CodeStage";
import type { AlloyKitTarget } from "@alloykit/core";
import type {
  AdapterToggles,
  CompileRequest,
  CompileResponse,
} from "./compiler.worker";

const TARGET_TRIPLES: readonly { readonly id: AlloyKitTarget; readonly label: string }[] = [
  { id: "cloudflare-workerd-v8", label: "cloudflare-workerd-v8" },
  { id: "oven-bun-jsc", label: "oven-bun-jsc" },
  { id: "nodejs-node-v8", label: "nodejs-node-v8" },
  { id: "google-chromium-v8", label: "google-chromium-v8" },
  { id: "apple-safari-jsc", label: "apple-safari-jsc" },
  { id: "mozilla-firefox-spidermonkey", label: "mozilla-firefox-spidermonkey" },
  { id: "fastly-compute-spidermonkey", label: "fastly-compute-spidermonkey" },
  { id: "oracle-graalvm-graaljs", label: "oracle-graalvm-graaljs" },
  { id: "generic-es-any", label: "generic-es-any" },
];
import { PLAYGROUND_EXAMPLES } from "./examples";

interface PlaygroundPageProps {
  onGoHome: (e: MouseEvent<HTMLAnchorElement>) => void;
  onCopy: (text: string, message: string) => void;
}

const DEFAULT_ADAPTERS: AdapterToggles = {
  ts: true,
  effect: true,
  schema: true,
  hono: true,
  drizzle: true,
  xstate: true,
  trpc: true,
};

const ADAPTER_PILLS: readonly {
  readonly key: keyof AdapterToggles;
  readonly label: string;
  readonly icon: BrandIconId;
}[] = [
  { key: "ts", label: "TS", icon: "typescript" },
  { key: "effect", label: "Effect", icon: "effect" },
  { key: "schema", label: "Schema", icon: "zod" },
  { key: "hono", label: "Hono", icon: "hono" },
  { key: "drizzle", label: "Drizzle", icon: "drizzle" },
  { key: "xstate", label: "XState", icon: "xstate" },
  { key: "trpc", label: "tRPC", icon: "trpc" },
];

function encodeShareHash(
  code: string,
  adapters: AdapterToggles,
  target: AlloyKitTarget,
): string {
  const payload = JSON.stringify({ c: code, a: adapters, t: target });
  const bytes = new TextEncoder().encode(payload);
  let bin = "";
  for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]!);
  return "#code=" + btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function decodeShareHash(
  hash: string,
): {
  readonly code: string;
  readonly adapters?: Partial<AdapterToggles>;
  readonly target?: AlloyKitTarget;
} | null {
  if (!hash.startsWith("#code=")) return null;
  try {
    const raw = hash.slice(6).replace(/-/g, "+").replace(/_/g, "/");
    const padded = raw + "=".repeat((4 - (raw.length % 4)) % 4);
    const bin = atob(padded);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    const parsed = JSON.parse(new TextDecoder().decode(bytes)) as {
      c?: unknown;
      a?: Partial<AdapterToggles>;
      t?: AlloyKitTarget;
    };
    if (typeof parsed.c === "string") {
      return { code: parsed.c, adapters: parsed.a, target: parsed.t };
    }
  } catch {
    // Ignore malformed share links
  }
  return null;
}

function formatBytes(str: string): string {
  const len = new TextEncoder().encode(str).length;
  if (len >= 1024) return `${(len / 1024).toFixed(2)} KB`;
  return `${len} B`;
}

export default function PlaygroundPage({ onGoHome, onCopy }: PlaygroundPageProps) {
  const initialShared =
    typeof window !== "undefined" ? decodeShareHash(window.location.hash) : null;
  const firstExample = PLAYGROUND_EXAMPLES[0]!;

  const [exampleId, setExampleId] = useState<string>(initialShared ? "" : firstExample.id);
  const [code, setCode] = useState<string>(initialShared ? initialShared.code : firstExample.code);
  const [fileName, setFileName] = useState<string>(
    initialShared ? "playground.ts" : firstExample.fileName,
  );
  const [blurb, setBlurb] = useState<string>(
    initialShared ? "Shared snippet" : firstExample.blurb,
  );
  const [target, setTarget] = useState<AlloyKitTarget>(
    initialShared?.target ?? "cloudflare-workerd-v8",
  );
  const [adapters, setAdapters] = useState<AdapterToggles>({
    ...DEFAULT_ADAPTERS,
    ...(initialShared?.adapters ?? {}),
  });
  const [draft, setDraft] = useState<string | null>(null);
  const [outputTab, setOutputTab] = useState<"js" | "raw" | "map" | "passes">("js");

  const [compiling, setCompiling] = useState<boolean>(true);
  const [result, setResult] = useState<CompileResponse | null>(null);
  const [workerError, setWorkerError] = useState<string | null>(null);

  const workerRef = useRef<Worker | null>(null);
  const reqIdRef = useRef<number>(0);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const paintRef = useRef<HTMLPreElement>(null);
  const gutterRef = useRef<HTMLDivElement>(null);

  // Spin up the dedicated browser compiler Web Worker once on mount
  useEffect(() => {
    const worker = new Worker(new URL("./compiler.worker.ts", import.meta.url), {
      type: "module",
    });
    workerRef.current = worker;

    worker.addEventListener("message", (ev: MessageEvent<CompileResponse>) => {
      if (ev.data.id !== reqIdRef.current) return;
      setResult(ev.data);
      setCompiling(false);
      setWorkerError(null);
    });

    worker.addEventListener("error", (ev) => {
      setCompiling(false);
      setWorkerError(ev.message || "Compiler worker failed to initialize");
    });

    return () => {
      worker.terminate();
      workerRef.current = null;
    };
  }, []);

  function runCompile(
    nextCode: string,
    nextFile: string,
    nextAdapters: AdapterToggles,
    nextTarget: AlloyKitTarget,
  ) {
    const worker = workerRef.current;
    if (!worker) return;
    const id = ++reqIdRef.current;
    setCompiling(true);
    const req: CompileRequest = {
      id,
      code: nextCode,
      fileName: nextFile,
      target: nextTarget,
      adapters: nextAdapters,
    };
    worker.postMessage(req);
  }

  // Real-time compilation on every edit / adapter / target toggle (110ms debounce)
  useEffect(() => {
    const timer = window.setTimeout(() => {
      runCompile(code, fileName, adapters, target);
    }, 110);
    return () => window.clearTimeout(timer);
  }, [code, fileName, adapters, target]);

  function handleSelectExample(id: string) {
    if (!id) {
      if (draft !== null) {
        setExampleId("");
        setCode(draft);
        setFileName("playground.ts");
        setBlurb("Your custom draft");
      }
      return;
    }
    const ex = PLAYGROUND_EXAMPLES.find((e) => e.id === id);
    if (!ex) return;
    if (exampleId === "" && code.trim().length > 0) {
      setDraft(code);
    }
    setExampleId(ex.id);
    setCode(ex.code);
    setFileName(ex.fileName);
    setBlurb(ex.blurb);
  }

  function handleCodeChange(next: string) {
    setCode(next);
    if (exampleId !== "") {
      const ex = PLAYGROUND_EXAMPLES.find((e) => e.id === exampleId);
      if (ex && next !== ex.code) {
        setExampleId("");
        setBlurb("Edited locally · compiles live in your browser");
      }
    }
  }

  function toggleAdapter(key: keyof AdapterToggles) {
    setAdapters((prev) => ({ ...prev, [key]: !prev[key] }));
  }

  function handleEditorScroll() {
    const ta = textareaRef.current;
    if (!ta) return;
    if (paintRef.current) {
      paintRef.current.scrollTop = ta.scrollTop;
      paintRef.current.scrollLeft = ta.scrollLeft;
    }
    if (gutterRef.current) {
      gutterRef.current.scrollTop = ta.scrollTop;
    }
  }

  function handleEditorKeyDown(e: KeyboardEvent<HTMLTextAreaElement>) {
    if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
      e.preventDefault();
      runCompile(code, fileName, adapters, target);
      return;
    }
    if (e.key === "Tab") {
      e.preventDefault();
      const ta = e.currentTarget;
      const start = ta.selectionStart;
      const end = ta.selectionEnd;
      const next = code.slice(0, start) + "  " + code.slice(end);
      handleCodeChange(next);
      requestAnimationFrame(() => {
        ta.selectionStart = ta.selectionEnd = start + 2;
      });
    }
  }

  function handleShare() {
    const hash = encodeShareHash(code, adapters, target);
    const url = `${window.location.origin}/play${hash}`;
    window.history.replaceState({}, "", `/play${hash}`);
    onCopy(url, "Copied shareable playground link");
  }

  const inputLines = code.split("\n");
  const outputText =
    outputTab === "raw"
      ? (result?.output ?? "")
      : outputTab === "map"
        ? (result?.sourcemapJson ?? "// No edits fired yet — edit the source to emit a V3 .js.map")
        : (result?.pretty ?? "");
  const outputLines = outputText.split("\n");
  const diagCount = result?.diagnostics.length ?? 0;

  return (
    <div className="play-page">
      <header className="play-bar">
        <a className="play-home" href="/" onClick={onGoHome} aria-label="AlloyKit home">
          <AlloyMark size={30} bindParent />
          <span>alloykit</span>
        </a>
        <span className="play-crumb">/ playground</span>

        <label className="play-field">
          <span>Example</span>
          <select
            value={exampleId}
            onChange={(e) => handleSelectExample(e.target.value)}
            aria-label="Choose example"
          >
            {PLAYGROUND_EXAMPLES.map((ex) => (
              <option key={ex.id} value={ex.id}>
                {ex.title}
              </option>
            ))}
            <option value="">Your code</option>
          </select>
        </label>

        <label className="play-field">
          <span>Target</span>
          <select
            value={target}
            onChange={(e) => setTarget(e.target.value as AlloyKitTarget)}
            aria-label="Choose AIR target triple"
          >
            {TARGET_TRIPLES.map((t) => (
              <option key={t.id} value={t.id}>
                {t.label}
              </option>
            ))}
          </select>
        </label>

        <div className="play-adapters" role="group" aria-label="Toggle compiler adapters">
          {ADAPTER_PILLS.map((pill) => {
            const on = adapters[pill.key];
            return (
              <button
                key={pill.key}
                type="button"
                aria-pressed={on}
                className="play-adapter-pill"
                onClick={() => toggleAdapter(pill.key)}
                title={`Toggle @alloykit/${pill.key}`}
              >
                <BrandIcon id={pill.icon} size={13} />
                <span>{pill.label}</span>
              </button>
            );
          })}
        </div>

        <span className="play-grow" />

        <div className="play-bar-actions">
          <button type="button" className="play-btn-quiet" onClick={handleShare}>
            Share
          </button>
          <button
            type="button"
            className="play-btn-primary"
            onClick={() => onCopy(outputText, "Copied compiled JavaScript")}
            disabled={!outputText}
          >
            Copy JS
          </button>
        </div>
      </header>

      <div className="play-panes">
        <section className="play-pane play-pane-input" aria-label="TypeScript input">
          <div className="play-pane-head">
            <span className="play-file">{fileName}</span>
            <p className="play-blurb">{blurb}</p>
            <span className="play-bytes">{formatBytes(code)}</span>
            {draft !== null && exampleId !== "" ? (
              <button
                type="button"
                className="play-mini-btn"
                onClick={() => handleSelectExample("")}
              >
                Back to draft
              </button>
            ) : null}
          </div>

          <div className="play-editor">
            <div ref={gutterRef} className="play-gutter" aria-hidden="true">
              {inputLines.map((_, idx) => (
                <div key={idx}>{idx + 1}</div>
              ))}
            </div>
            <pre ref={paintRef} className="play-paint" aria-hidden="true">
              <code>
                {inputLines.map((line, idx) => (
                  <div key={idx} className="play-paint-line">
                    {line.length > 0 ? highlightLine(line) : "\u00a0"}
                  </div>
                ))}
              </code>
            </pre>
            <textarea
              ref={textareaRef}
              className="play-textarea"
              value={code}
              onChange={(e) => handleCodeChange(e.target.value)}
              onScroll={handleEditorScroll}
              onKeyDown={handleEditorKeyDown}
              spellCheck={false}
              autoCapitalize="off"
              autoComplete="off"
              autoCorrect="off"
              wrap="off"
              aria-label="TypeScript source code"
            />
          </div>
        </section>

        <section className="play-pane play-pane-output" aria-label="Compiled output">
          <div className="play-pane-head play-pane-head-dark">
            <div className="play-status-wrap" role="status" aria-live="polite">
              {workerError ? (
                <span className="play-status is-err">{workerError}</span>
              ) : compiling && !result ? (
                <span className="play-status">Loading compiler worker…</span>
              ) : result && !result.ok ? (
                <span className="play-status is-err">Compile error: {result.error}</span>
              ) : result ? (
                <>
                  <span className="play-status is-ok">
                    {compiling ? "Compiling…" : `${result.elapsedMs.toFixed(1)} ms`}
                  </span>
                  {result.fired.length > 0 ? (
                    <span className="play-fired-list">
                      {result.fired.map((name) => (
                        <span key={name} className="play-fired-tag">
                          {name.replace("@alloykit/", "")}
                        </span>
                      ))}
                    </span>
                  ) : (
                    <span className="play-status is-dim">no transforms fired</span>
                  )}
                </>
              ) : null}
            </div>

            <div className="play-out-tabs" role="tablist" aria-label="Output view">
              <button
                type="button"
                role="tab"
                aria-selected={outputTab === "js"}
                className="play-out-tab"
                onClick={() => setOutputTab("js")}
              >
                Compiled JS
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={outputTab === "raw"}
                className="play-out-tab"
                onClick={() => setOutputTab("raw")}
              >
                Raw
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={outputTab === "map"}
                className="play-out-tab"
                onClick={() => setOutputTab("map")}
              >
                .map
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={outputTab === "passes"}
                className="play-out-tab"
                onClick={() => setOutputTab("passes")}
              >
                Diagnostics ({diagCount})
              </button>
            </div>
          </div>

          {outputTab !== "passes" ? (
            <div className="play-output-scroll">
              {outputTab === "map" && result?.sourcemapJson ? (
                <div className="play-map-banner">
                  <span>
                    ECMA-426 Source Map V3 ·{" "}
                    {result.recoveredExact
                      ? "lossless original source recovery verified ✓"
                      : "chained multi-stage VLQ mappings"}
                  </span>
                  <button
                    type="button"
                    className="play-map-copy"
                    onClick={() => onCopy(result.sourcemapJson!, "Copied Source Map V3 (.js.map)")}
                  >
                    Copy .map
                  </button>
                </div>
              ) : null}
              <pre>
                <code>
                  {outputLines.map((line, idx) => (
                    <div key={idx} className="code-line">
                      <span className="code-ln" aria-hidden="true">
                        {idx + 1}
                      </span>
                      <span className="code-txt">
                        {line.length > 0 ? highlightLine(line) : " "}
                      </span>
                    </div>
                  ))}
                </code>
              </pre>
            </div>
          ) : (
            <div className="play-diag-list">
              {result && result.diagnostics.length > 0 ? (
                result.diagnostics.map((d, idx) => (
                  <div key={idx} className={`play-diag-row is-${d.kind}`}>
                    <span className="play-diag-badge">{d.kind}</span>
                    <code className="play-diag-adapter">{d.adapter}</code>
                    <code className="play-diag-site">{d.site}</code>
                    {d.reason ? <span className="play-diag-reason">{d.reason}</span> : null}
                  </div>
                ))
              ) : (
                <p className="play-diag-empty">
                  {result?.changed
                    ? "All active transforms lowered cleanly with zero fallbacks."
                    : "Edit the TypeScript on the left or pick an example to see live optimizations."}
                </p>
              )}
            </div>
          )}

          <div className="play-output-foot">
            <span>
              Runs 100% in your browser via Web Worker · zero server calls · zero eval in emitted JS
            </span>
            <span>{formatBytes(outputText)}</span>
          </div>
        </section>
      </div>
    </div>
  );
}
