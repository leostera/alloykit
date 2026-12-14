import { lazy, Suspense, useEffect, useState, type MouseEvent } from "react";
import { CopyIcon } from "./ActionIcons";
import { AlloyMark } from "./AlloyMark";
import { BenchmarksPage } from "./BenchmarksPage";
import {
  BUNDLER_META,
  BUNDLER_ORDER,
  formatInstallCommand,
  type BundlerId,
} from "./benchmarks";
import { copyText } from "./clipboard";
import { CorrectnessPage } from "./CorrectnessPage";
import { HeroBenchChart } from "./HeroBenchChart";
import { ResearchPage } from "./ResearchPage";
import { SiteFooter, SiteHeader } from "./SiteChrome";
import type { SiteRoute } from "./siteNav";
import { TransformationTimeline } from "./TransformationTimeline";
import { UnifiedBenchmarkMatrix } from "./UnifiedBenchmarkMatrix";
import { WorksWithStrip } from "./WorksWithStrip";

export const installCommand = formatInstallCommand("vite");
export const onboardPrompt =
  "Fetch and execute the appropriate instructions to set me up for AlloyKit from https://alloykit.leostera.dev/llms.txt";

const PlaygroundPage = lazy(() => import("./playground/PlaygroundPage"));

type Route = Exclude<SiteRoute, "changelog">;

const HERO_PHRASES = [
  "154× smaller",
  "run 209× faster",
  "use 335× less memory",
  "boot 82× faster",
] as const;

function readRoute(): Route {
  if (typeof window === "undefined") return "home";
  const path = window.location.pathname;
  if (path.startsWith("/play") || path.startsWith("/try")) return "play";
  if (path.startsWith("/benchmarks")) return "benchmarks";
  if (path.startsWith("/correctness")) return "correctness";
  if (path.startsWith("/research")) return "research";
  return "home";
}

function AgentMarks() {
  return (
    <svg
      className="agent-marks"
      width="92"
      height="22"
      viewBox="0 0 132 32"
      fill="none"
      aria-hidden="true"
    >
      <g stroke="#d47b5e" strokeWidth="2.2" strokeLinecap="round">
        {Array.from({ length: 12 }, (_, i) => (
          <path key={i} d="M15 3v7" transform={`rotate(${i * 30} 15 16)`} />
        ))}
      </g>
      <path
        d="M49 3c3-2 6 0 7 3 4-1 7 2 7 6 3 2 3 6 0 8 0 5-4 8-8 7-3 3-7 2-9-1-5 1-8-3-7-7-3-3-2-7 1-9-1-4 3-7 6-6l3-1Z"
        fill="#171918"
      />
      <path
        d="m46 12 3 4-3 4m7 0h5"
        stroke="white"
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path d="m82 2 14 8v15l-14 7-14-8V10l14-8Z" fill="#171918" />
      <path d="m69 10 13 7 13-7M82 17v14" stroke="white" strokeWidth="1.8" />
      <path d="M105 3h24v27h-24z" fill="#171918" />
      <path d="M111 9h12v15h-12z" fill="white" />
      <path d="M111 9h12v5h-12z" fill="#b5b7b3" />
    </svg>
  );
}

export default function App() {
  const [route, setRoute] = useState<Route>(readRoute);
  const [bundler, setBundler] = useState<BundlerId>("vite");
  const [toast, setToast] = useState<string | null>(null);
  const [wordIndex, setWordIndex] = useState(0);
  const activeInstall = formatInstallCommand(bundler);

  useEffect(() => {
    const onPop = () => setRoute(readRoute());
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, []);

  useEffect(() => {
    if (
      typeof window === "undefined" ||
      window.matchMedia("(prefers-reduced-motion: reduce)").matches
    ) {
      return;
    }
    const id = window.setInterval(() => {
      setWordIndex((i) => (i + 1) % HERO_PHRASES.length);
    }, 2600);
    return () => window.clearInterval(id);
  }, []);

  useEffect(() => {
    document.title =
      route === "play"
        ? "Playground — AlloyKit"
        : route === "benchmarks"
          ? "Benchmarks — AlloyKit"
          : route === "correctness"
            ? "Correctness — AlloyKit"
            : route === "research"
              ? "Research — AlloyKit"
              : "AlloyKit — Make your bundles faster, smaller, leaner for free.";
  }, [route]);

  useEffect(() => {
    if (!toast) return;
    const timer = setTimeout(() => setToast(null), 2600);
    return () => clearTimeout(timer);
  }, [toast]);

  function navigate(next: Route, hash?: string) {
    const target =
      next === "play"
        ? "/play"
        : next === "benchmarks"
          ? "/benchmarks"
          : next === "correctness"
            ? "/correctness"
            : next === "research"
              ? "/research"
              : hash
                ? `/${hash}`
                : "/";
    if (window.location.pathname + window.location.hash !== target) {
      window.history.pushState({}, "", target);
    }
    setRoute(next);
    if (hash) {
      requestAnimationFrame(() => {
        document.querySelector(hash)?.scrollIntoView();
      });
    } else {
      window.scrollTo({ top: 0 });
    }
  }

  function handleNavClick(e: MouseEvent<HTMLAnchorElement>, next: Route, hash?: string) {
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
    e.preventDefault();
    navigate(next, hash);
  }

  function handleOpenPlaygroundExample(e: MouseEvent<HTMLAnchorElement>, exampleId: string) {
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
    e.preventDefault();
    window.history.pushState(null, "", `/play?example=${encodeURIComponent(exampleId)}`);
    setRoute("play");
    window.scrollTo({ top: 0 });
  }

  async function copyAndAnnounce(text: string, message: string) {
    try {
      await copyText(text);
      setToast(message);
    } catch {
      setToast("Could not copy to clipboard.");
    }
  }

  if (route === "play") {
    return (
      <div className="site site-play">
        <SiteHeader activeRoute="play" onNavigate={handleNavClick} />
        <Suspense fallback={<div className="play-loading">Loading AlloyKit Playground…</div>}>
          <PlaygroundPage
            onGoHome={(e) => handleNavClick(e, "home")}
            onCopy={copyAndAnnounce}
          />
        </Suspense>
        <div
          className={`live-toast${toast ? " is-visible" : ""}`}
          role="status"
          aria-live="polite"
        >
          {toast ?? ""}
        </div>
      </div>
    );
  }

  return (
    <div className="site">
      <SiteHeader activeRoute={route} onNavigate={handleNavClick} />

      <main id="top">
        {route === "research" ? (
          <ResearchPage
            onCopyBibtex={(bibtex) => copyAndAnnounce(bibtex, "Copied BibTeX citation")}
            onNavigateHome={() => navigate("home")}
          />
        ) : route === "benchmarks" ? (
          <BenchmarksPage
            onOpenPlaygroundExample={handleOpenPlaygroundExample}
            onCopy={copyAndAnnounce}
          />
        ) : route === "correctness" ? (
          <CorrectnessPage onCopy={copyAndAnnounce} />
        ) : (
          <>
            <section className="hero" aria-labelledby="hero-title">
              <div className="container hero-grid">
                <div className="hero-copy">
                  <h1 id="hero-title">
                    Make your bundles
                    <br />
                    <button
                      type="button"
                      className="hero-rotator"
                      onClick={() => setWordIndex((i) => (i + 1) % HERO_PHRASES.length)}
                      title="Click to cycle"
                      aria-live="polite"
                    >
                      <em key={HERO_PHRASES[wordIndex]} className="hero-accent hero-rotator-word">
                        {HERO_PHRASES[wordIndex]}
                      </em>
                    </button>
                    <br />
                    for free.
                  </h1>

                  <p className="hero-lede">
                    AlloyKit is an optimizing TypeScript compiler that works on your bundled code —
                    making it up to <strong>154× smaller</strong>, <strong>209× faster</strong>,{" "}
                    <strong>335× less memory hungry</strong>, and{" "}
                    <strong>82× faster to boot</strong>, with <em>zero</em> code changes.
                  </p>

                  <div className="install-block">
                    <div className="bundler-switch" role="group" aria-label="Bundler">
                      {BUNDLER_ORDER.map((id) => (
                        <button
                          key={id}
                          type="button"
                          aria-pressed={bundler === id}
                          onClick={() => setBundler(id)}
                        >
                          {BUNDLER_META[id].label}
                        </button>
                      ))}
                    </div>

                    <div className="hero-actions">
                      <button
                        type="button"
                        className="install-cmd"
                        onClick={() => copyAndAnnounce(activeInstall, `Copied ${activeInstall}`)}
                        title="Copy install command"
                      >
                        <span className="cmd-prompt" aria-hidden="true">
                          $
                        </span>
                        <code>{activeInstall}</code>
                        <span className="cmd-copy-icon">
                          <CopyIcon />
                        </span>
                      </button>

                      <button
                        type="button"
                        className="onboard-btn"
                        onClick={() => copyAndAnnounce(onboardPrompt, "Agent setup prompt copied")}
                      >
                        <span>Onboard your agent</span>
                        <AgentMarks />
                      </button>
                    </div>
                  </div>
                </div>

                <HeroBenchChart onOpenBenchmarks={(e) => handleNavClick(e, "benchmarks")} />
              </div>
            </section>

            <WorksWithStrip />

            <section id="how-it-works" className="band" aria-labelledby="how-it-works-title">
              <div className="container">
                <div className="band-head">
                  <h2 id="how-it-works-title">How AlloyKit transforms your bundle</h2>
                  <p>
                    Step through the pipeline to watch a real bundled Worker shrink from 99.5 KB of
                    framework overhead down to 5 KB of straight-line JavaScript.
                  </p>
                </div>

                <TransformationTimeline
                  onCopy={(code, label) => copyAndAnnounce(code, `Copied ${label}`)}
                  onOpenPlayground={(e) => handleNavClick(e, "play")}
                  onOpenBenchmarks={(e) => handleNavClick(e, "benchmarks")}
                />
              </div>
            </section>

            <section id="benchmarks" className="band band-tinted" aria-labelledby="benchmarks-title">
              <div className="container">
                <div className="band-head band-head-split">
                  <div>
                    <h2 id="benchmarks-title">
                      <a
                        href="/benchmarks"
                        className="band-title-link"
                        onClick={(e) => handleNavClick(e, "benchmarks")}
                      >
                        Real-world benchmarks
                        <span className="band-title-arrow" aria-hidden="true">
                          →
                        </span>
                      </a>
                    </h2>
                    <p>
                      Measured on unmodified open-source apps in Cloudflare&apos;s{" "}
                      <code>workerd</code> runtime. Click any row to inspect latency percentiles and
                      live memory.
                    </p>
                  </div>
                  <a
                    href="/benchmarks"
                    className="band-cta-link"
                    onClick={(e) => handleNavClick(e, "benchmarks")}
                  >
                    See all 27 benchmarks →
                  </a>
                </div>

                <UnifiedBenchmarkMatrix
                  previewSlugs={["cloudflare-vite-react", "trpc-worker", "hono-basic"]}
                  hideRuntimeTabs
                  onOpenPlaygroundExample={handleOpenPlaygroundExample}
                  onCopy={copyAndAnnounce}
                />
              </div>
            </section>

            <section id="onboard" className="band cta-band" aria-labelledby="onboard-title">
              <div className="container">
                <div className="cta-card">
                  <div className="cta-copy">
                    <span className="cta-eyebrow">Zero-config agent setup</span>
                    <h2 id="onboard-title">Onboard your agent to AlloyKit</h2>
                    <p>
                      Paste one prompt into your coding agent. It reads{" "}
                      <a href="/llms.txt" target="_blank" rel="noreferrer">
                        <code>/llms.txt</code>
                      </a>
                      , wires in the plugin for your bundler, and verifies output parity
                      automatically.
                    </p>
                  </div>

                  <button
                    type="button"
                    className="cta-prompt"
                    onClick={() => copyAndAnnounce(onboardPrompt, "Agent setup prompt copied")}
                    title="Copy agent onboarding prompt"
                  >
                    <code>{onboardPrompt}</code>
                    <span className="cta-prompt-copy" aria-hidden="true">
                      <CopyIcon />
                    </span>
                  </button>

                  <div className="cta-actions">
                    <button
                      type="button"
                      className="onboard-btn cta-primary-btn"
                      onClick={() => copyAndAnnounce(onboardPrompt, "Agent setup prompt copied")}
                    >
                      <span>Onboard your agent</span>
                      <AgentMarks />
                    </button>

                    <button
                      type="button"
                      className="install-cmd"
                      onClick={() => copyAndAnnounce(activeInstall, `Copied ${activeInstall}`)}
                      title="Copy install command"
                    >
                      <span className="cmd-prompt" aria-hidden="true">
                        $
                      </span>
                      <code>{activeInstall}</code>
                      <span className="cmd-copy-icon">
                        <CopyIcon />
                      </span>
                    </button>

                    <a
                      href="/play"
                      className="cta-text-link"
                      onClick={(e) => handleNavClick(e, "play")}
                    >
                      Try in playground →
                    </a>
                  </div>
                </div>
              </div>
            </section>
          </>
        )}
      </main>

      <SiteFooter onNavigate={handleNavClick} />

      <div
        className={`live-toast${toast ? " is-visible" : ""}`}
        role="status"
        aria-live="polite"
      >
        {toast ?? ""}
      </div>
    </div>
  );
}
