import { useEffect, useRef, useState, type KeyboardEvent, type MouseEvent } from "react";
import { AlloyMark } from "../AlloyMark";
import { BrandIcon, type BrandIconId } from "../brandIcons";
import { highlightLine } from "../CodeStage";
import type {
  AdapterToggles,
  AlloyKitTarget,
  CompileRequest,
  CompileResponse,
  OptimizePreset,
  PlayOptimizationSettings,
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
  effect: true,
  schema: true,
  hono: true,
  drizzle: true,
  xstate: true,
  trpc: true,
  react: true,
  nextjs: true,
  vue: true,
  svelte: true,
  solid: true,
  angular: true,
};

const DEFAULT_OPTIMIZATIONS: PlayOptimizationSettings = {
  preset: "balanced",
  wholeProgram: true,
  minify: false,
  enablePlugins: true,
};

const OPTIMIZE_PRESETS: readonly {
  readonly id: OptimizePreset;
  readonly label: string;
  readonly hint: string;
}[] = [
  { id: "balanced", label: "Balanced", hint: "Default size + speed trade-off" },
  { id: "size", label: "Size", hint: "Prioritize smallest gzipped output" },
  { id: "speed", label: "Speed", hint: "Aggressive inlining & unrolling" },
];

const BACKEND_PLUGINS: readonly {
  readonly key: keyof AdapterToggles;
  readonly label: string;
  readonly detail: string;
  readonly icon: BrandIconId;
}[] = [
  { key: "effect", label: "Effect", detail: "EffectTS v4", icon: "effect" },
  { key: "schema", label: "Schema", detail: "Zod · Valibot · ArkType · Yup", icon: "zod" },
  { key: "hono", label: "Hono", detail: "Router & middleware", icon: "hono" },
  { key: "drizzle", label: "Drizzle", detail: "SQL query compilation", icon: "drizzle" },
  { key: "xstate", label: "XState", detail: "State machines", icon: "xstate" },
  { key: "trpc", label: "tRPC", detail: "Procedure dispatch", icon: "trpc" },
];

const FRONTEND_PLUGINS: readonly {
  readonly key: keyof AdapterToggles;
  readonly label: string;
  readonly detail: string;
}[] = [
  { key: "react", label: "React", detail: "JSX & SSR" },
  { key: "nextjs", label: "Next.js", detail: "App & Pages" },
  { key: "vue", label: "Vue", detail: "Templates" },
  { key: "svelte", label: "Svelte", detail: "Components" },
  { key: "solid", label: "Solid", detail: "Signals" },
  { key: "angular", label: "Angular", detail: "Templates" },
];

function encodeShareHash(
  code: string,
  adapters: AdapterToggles,
  target: AlloyKitTarget,
  optimizations: PlayOptimizationSettings,
): string {
  const payload = JSON.stringify({ c: code, a: adapters, t: target, o: optimizations });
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
  readonly optimizations?: Partial<PlayOptimizationSettings>;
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
      o?: Partial<PlayOptimizationSettings>;
    };
    if (typeof parsed.c === "string") {
      return { code: parsed.c, adapters: parsed.a, target: parsed.t, optimizations: parsed.o };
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
  const requestedExampleId =
    typeof window !== "undefined"
      ? new URLSearchParams(window.location.search).get("example")
      : null;
  const initialExample =
    PLAYGROUND_EXAMPLES.find((ex) => ex.id === requestedExampleId) ?? PLAYGROUND_EXAMPLES[0]!;

  const [exampleId, setExampleId] = useState<string>(initialShared ? "" : initialExample.id);
  const [code, setCode] = useState<string>(initialShared ? initialShared.code : initialExample.code);
  const [fileName, setFileName] = useState<string>(
    initialShared ? "playground.ts" : initialExample.fileName,
  );
  const [blurb, setBlurb] = useState<string>(
    initialShared ? "Shared snippet" : initialExample.blurb,
  );
  const [target, setTarget] = useState<AlloyKitTarget>(
    initialShared?.target ?? "cloudflare-workerd-v8",
  );
  const [adapters, setAdapters] = useState<AdapterToggles>({
    ...DEFAULT_ADAPTERS,
    ...(initialShared?.adapters ?? {}),
  });
  const [optimizations, setOptimizations] = useState<PlayOptimizationSettings>({
    ...DEFAULT_OPTIMIZATIONS,
    ...(initialShared?.optimizations ?? {}),
  });
  const [settingsOpen, setSettingsOpen] = useState<boolean>(false);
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
    nextOptimizations: PlayOptimizationSettings,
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
      optimizations: nextOptimizations,
    };
    worker.postMessage(req);
  }

  // Real-time compilation on every edit / adapter / optimization / target toggle (110ms debounce)
  useEffect(() => {
    const timer = window.setTimeout(() => {
      runCompile(code, fileName, adapters, target, optimizations);
    }, 110);
    return () => window.clearTimeout(timer);
  }, [code, fileName, adapters, target, optimizations]);

  // Close settings drawer on Escape
  useEffect(() => {
    if (!settingsOpen) return;
    const onKey = (e: globalThis.KeyboardEvent) => {
      if (e.key === "Escape") setSettingsOpen(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [settingsOpen]);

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

  function setAllAdapters(value: boolean) {
    setAdapters({
      effect: value,
      schema: value,
      hono: value,
      drizzle: value,
      xstate: value,
      trpc: value,
      react: value,
      nextjs: value,
      vue: value,
      svelte: value,
      solid: value,
      angular: value,
    });
  }

  function resetSettings() {
    setAdapters(DEFAULT_ADAPTERS);
    setOptimizations(DEFAULT_OPTIMIZATIONS);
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
      runCompile(code, fileName, adapters, target, optimizations);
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
    const hash = encodeShareHash(code, adapters, target, optimizations);
    const url = `${window.location.origin}/play${hash}`;
    window.history.replaceState({}, "", `/play${hash}`);
    onCopy(url, "Copied shareable playground link");
  }

  const enabledPluginCount = Object.values(adapters).filter(Boolean).length;
  const totalPluginCount = Object.keys(adapters).length;
  const isCustomized =
    optimizations.preset !== DEFAULT_OPTIMIZATIONS.preset ||
    optimizations.wholeProgram !== DEFAULT_OPTIMIZATIONS.wholeProgram ||
    optimizations.minify !== DEFAULT_OPTIMIZATIONS.minify ||
    optimizations.enablePlugins !== DEFAULT_OPTIMIZATIONS.enablePlugins ||
    enabledPluginCount !== totalPluginCount;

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
          <button
            type="button"
            className={`play-btn-settings${settingsOpen ? " is-open" : ""}`}
            onClick={() => setSettingsOpen((prev) => !prev)}
            aria-expanded={settingsOpen}
            aria-controls="play-settings-drawer"
            title="Configure optimizations and plugins"
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <circle cx="12" cy="12" r="3" />
              <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
            </svg>
            <span>Settings</span>
            {isCustomized && <span className="play-settings-dot" aria-hidden="true" />}
          </button>
        </div>
      </header>

      {settingsOpen && (
        <>
          <div
            className="play-drawer-backdrop"
            onClick={() => setSettingsOpen(false)}
            aria-hidden="true"
          />
          <aside
            id="play-settings-drawer"
            className="play-drawer"
            role="dialog"
            aria-label="Compiler settings"
          >
            <div className="play-drawer-head">
              <div>
                <h2>Compiler settings</h2>
                <p>Changes recompile live in your browser.</p>
              </div>
              <button
                type="button"
                className="play-drawer-close"
                onClick={() => setSettingsOpen(false)}
                aria-label="Close settings"
              >
                ✕
              </button>
            </div>

            <div className="play-drawer-body">
              <section className="play-drawer-sec">
                <div className="play-drawer-sec-head">
                  <h3>Optimization goal</h3>
                </div>
                <div className="play-preset-seg" role="radiogroup" aria-label="Optimization goal">
                  {OPTIMIZE_PRESETS.map((p) => (
                    <button
                      key={p.id}
                      type="button"
                      role="radio"
                      aria-checked={optimizations.preset === p.id}
                      className={`play-preset-btn${optimizations.preset === p.id ? " is-active" : ""}`}
                      onClick={() =>
                        setOptimizations((prev) => ({ ...prev, preset: p.id }))
                      }
                    >
                      {p.label}
                    </button>
                  ))}
                </div>
                <p className="play-drawer-hint">
                  {OPTIMIZE_PRESETS.find((p) => p.id === optimizations.preset)?.hint}
                </p>
              </section>

              <section className="play-drawer-sec">
                <div className="play-drawer-sec-head">
                  <h3>Optimizations</h3>
                </div>
                <div className="play-toggle-list">
                  <label className="play-toggle-row">
                    <div>
                      <strong>Whole-program TypeScript passes</strong>
                      <span>Inlining, constant folding, loop fusion, uncurrying &amp; recursion lowering</span>
                    </div>
                    <input
                      type="checkbox"
                      checked={optimizations.wholeProgram}
                      onChange={(e) =>
                        setOptimizations((prev) => ({ ...prev, wholeProgram: e.target.checked }))
                      }
                    />
                  </label>

                  <label className="play-toggle-row">
                    <div>
                      <strong>Minify output</strong>
                      <span>Strip whitespace, mangle local identifiers &amp; fold dead branches</span>
                    </div>
                    <input
                      type="checkbox"
                      checked={optimizations.minify}
                      onChange={(e) =>
                        setOptimizations((prev) => ({ ...prev, minify: e.target.checked }))
                      }
                    />
                  </label>

                  <label className="play-toggle-row">
                    <div>
                      <strong>Library &amp; framework plugins</strong>
                      <span>Compile away runtime abstractions &amp; dead framework code</span>
                    </div>
                    <input
                      type="checkbox"
                      checked={optimizations.enablePlugins}
                      onChange={(e) =>
                        setOptimizations((prev) => ({ ...prev, enablePlugins: e.target.checked }))
                      }
                    />
                  </label>
                </div>
              </section>

              <section
                className={`play-drawer-sec${optimizations.enablePlugins ? "" : " is-disabled"}`}
              >
                <div className="play-drawer-sec-head">
                  <h3>
                    Plugins{" "}
                    <span className="play-drawer-count">
                      {optimizations.enablePlugins ? enabledPluginCount : 0}/{totalPluginCount}
                    </span>
                  </h3>
                  <div className="play-drawer-links">
                    <button
                      type="button"
                      disabled={!optimizations.enablePlugins}
                      onClick={() => setAllAdapters(true)}
                    >
                      All
                    </button>
                    <span>·</span>
                    <button
                      type="button"
                      disabled={!optimizations.enablePlugins}
                      onClick={() => setAllAdapters(false)}
                    >
                      None
                    </button>
                  </div>
                </div>

                <div className="play-plugin-group-label">Backend &amp; Data</div>
                <div className="play-plugin-grid">
                  {BACKEND_PLUGINS.map((p) => {
                    const checked = optimizations.enablePlugins && adapters[p.key];
                    return (
                      <label
                        key={p.key}
                        className={`play-plugin-card${checked ? " is-on" : ""}`}
                      >
                        <input
                          type="checkbox"
                          checked={adapters[p.key]}
                          disabled={!optimizations.enablePlugins}
                          onChange={() => toggleAdapter(p.key)}
                        />
                        <span className="play-plugin-icon">
                          <BrandIcon id={p.icon} size={15} />
                        </span>
                        <span className="play-plugin-text">
                          <strong>{p.label}</strong>
                          <span>{p.detail}</span>
                        </span>
                      </label>
                    );
                  })}
                </div>

                <div className="play-plugin-group-label">Frontend Frameworks</div>
                <div className="play-plugin-grid">
                  {FRONTEND_PLUGINS.map((p) => {
                    const checked = optimizations.enablePlugins && adapters[p.key];
                    return (
                      <label
                        key={p.key}
                        className={`play-plugin-card${checked ? " is-on" : ""}`}
                      >
                        <input
                          type="checkbox"
                          checked={adapters[p.key]}
                          disabled={!optimizations.enablePlugins}
                          onChange={() => toggleAdapter(p.key)}
                        />
                        <span className="play-plugin-text">
                          <strong>{p.label}</strong>
                          <span>{p.detail}</span>
                        </span>
                      </label>
                    );
                  })}
                </div>
              </section>
            </div>

            <div className="play-drawer-foot">
              <button
                type="button"
                className="play-btn-quiet"
                onClick={resetSettings}
                disabled={!isCustomized}
              >
                Reset defaults
              </button>
              <button
                type="button"
                className="play-btn-primary"
                onClick={() => setSettingsOpen(false)}
              >
                Done
              </button>
            </div>
          </aside>
        </>
      )}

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
