import { lazy, Suspense, useEffect, useState, type MouseEvent } from "react";
import { AlloyMark } from "./AlloyMark";
import { ArchitectureTabs } from "./ArchitectureTabs";
import { BenchmarkExplorer } from "./BenchmarkExplorer";
import {
  BUNDLER_META,
  BUNDLER_ORDER,
  formatInstallCommand,
  type BundlerId,
} from "./benchmarks";
import { copyText } from "./clipboard";
import { CodeStage } from "./CodeStage";
import { HeroBenchChart } from "./HeroBenchChart";
import { ResearchPage } from "./ResearchPage";
import { WorksWithStrip } from "./WorksWithStrip";

export const installCommand = formatInstallCommand("vite");
export const onboardPrompt =
  "Fetch and execute the appropriate instructions to set me up for AlloyKit from https://alloykit.leostera.dev/llms.txt";

const PlaygroundPage = lazy(() => import("./playground/PlaygroundPage"));

type Route = "home" | "research" | "play";

function readRoute(): Route {
  if (typeof window === "undefined") return "home";
  const path = window.location.pathname;
  if (path.startsWith("/play") || path.startsWith("/try")) return "play";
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

function GitHubIcon() {
  return (
    <svg width="20" height="20" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <path d="M12 .297c-6.63 0-12 5.373-12 12 0 5.303 3.438 9.8 8.205 11.385.6.113.82-.258.82-.577 0-.285-.01-1.04-.015-2.04-3.338.724-4.042-1.61-4.042-1.61C4.422 18.07 3.633 17.7 3.633 17.7c-1.087-.744.084-.729.084-.729 1.205.084 1.838 1.236 1.838 1.236 1.07 1.835 2.809 1.305 3.495.998.108-.776.417-1.305.76-1.605-2.665-.3-5.466-1.332-5.466-5.93 0-1.31.465-2.38 1.235-3.22-.135-.303-.54-1.523.105-3.176 0 0 1.005-.322 3.3 1.23.96-.267 1.98-.399 3-.405 1.02.006 2.04.138 3 .405 2.28-1.552 3.285-1.23 3.285-1.23.645 1.653.24 2.873.12 3.176.765.84 1.23 1.91 1.23 3.22 0 4.61-2.805 5.625-5.475 5.92.42.36.81 1.096.81 2.22 0 1.606-.015 2.896-.015 3.286 0 .315.21.69.825.57C20.565 22.092 24 17.592 24 12.297c0-6.627-5.373-12-12-12" />
    </svg>
  );
}

function CopyIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <rect x="5.5" y="5.5" width="8" height="8" rx="1.6" stroke="currentColor" strokeWidth="1.5" />
      <path
        d="M3.5 10.5H3a1.5 1.5 0 0 1-1.5-1.5V3A1.5 1.5 0 0 1 3 1.5h6A1.5 1.5 0 0 1 10.5 3v.5"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
      />
    </svg>
  );
}

export default function App() {
  const [route, setRoute] = useState<Route>(readRoute);
  const [bundler, setBundler] = useState<BundlerId>("vite");
  const [toast, setToast] = useState<string | null>(null);
  const activeInstall = formatInstallCommand(bundler);

  useEffect(() => {
    const onPop = () => setRoute(readRoute());
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, []);

  useEffect(() => {
    document.title =
      route === "play"
        ? "Playground — AlloyKit"
        : route === "research"
          ? "Research — AlloyKit"
          : "AlloyKit — Keep the library. Delete the runtime.";
  }, [route]);

  useEffect(() => {
    if (!toast) return;
    const timer = setTimeout(() => setToast(null), 2600);
    return () => clearTimeout(timer);
  }, [toast]);

  function navigate(next: Route, hash?: string) {
    const target =
      next === "play" ? "/play" : next === "research" ? "/research" : hash ? `/${hash}` : "/";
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
      <>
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
      </>
    );
  }

  return (
    <div className="site">
      <header className="topbar">
        <div className="container topbar-inner">
          <a className="wordmark" href="/" onClick={(e) => handleNavClick(e, "home")}>
            <AlloyMark size={38} bindParent />
            <span>alloykit</span>
          </a>

          <nav className="topnav" aria-label="Primary">
            <a href="/#before-after" onClick={(e) => handleNavClick(e, "home", "#before-after")}>
              Before &amp; After
            </a>
            <a href="/#benchmarks" onClick={(e) => handleNavClick(e, "home", "#benchmarks")}>
              Benchmarks
            </a>
            <a href="/#how-it-works" onClick={(e) => handleNavClick(e, "home", "#how-it-works")}>
              How it compiles
            </a>
            <a href="/play" onClick={(e) => handleNavClick(e, "play")}>
              Playground
            </a>
            <a href="/changelog">Changelog</a>
            <a
              href="/research"
              aria-current={route === "research" ? "page" : undefined}
              onClick={(e) => handleNavClick(e, "research")}
            >
              Research
            </a>
            <a
              className="topnav-github"
              href="https://github.com/leostera/alloykit"
              aria-label="AlloyKit on GitHub"
              title="AlloyKit on GitHub"
            >
              <GitHubIcon />
            </a>
          </nav>
        </div>
      </header>

      <main id="top">
        {route === "research" ? (
          <ResearchPage
            onCopyBibtex={(bibtex) => copyAndAnnounce(bibtex, "Copied BibTeX citation")}
            onNavigateHome={() => navigate("home")}
          />
        ) : (
          <>
            <section className="hero" aria-labelledby="hero-title">
              <div className="container hero-grid">
                <div className="hero-copy">
                  <h1 id="hero-title">
                    Keep the library.
                    <br />
                    <em className="hero-accent">Delete</em> the runtime.
                  </h1>

                  <p className="hero-lede">
                    A native Rust post-bundle compiler (<code>alloyc</code>, 23 Cargo crates, 44×
                    faster builds) for Vite, esbuild, Bun, Rolldown, and Wrangler. Compiles plain
                    TypeScript plus 12 libraries (Hono, Zod, Valibot, ArkType, Yup, Effect, Drizzle,
                    XState, tRPC, React, Vue, Svelte, Solid, Angular, Next.js) into straight-line JS
                    — up to 154× smaller bundles and 373× faster execution, with zero code changes.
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

                <HeroBenchChart />
              </div>
            </section>

            <WorksWithStrip />

            <section id="before-after" className="band" aria-labelledby="before-after-title">
              <div className="container">
                <div className="band-head">
                  <h2 id="before-after-title">Write idiomatic TS. Ship straight-line JS.</h2>
                  <p>
                    Dev and test stay untouched with full diagnostics. Production builds optimize
                    plain TypeScript by default and erase Hono and Effect runtimes automatically.{" "}
                    <a
                      href="/play"
                      className="inline-play-link"
                      onClick={(e) => handleNavClick(e, "play")}
                    >
                      Try it live in the playground →
                    </a>
                  </p>
                </div>

                <CodeStage
                  onCopy={(code, label) => copyAndAnnounce(code, `Copied ${label}`)}
                />
              </div>
            </section>

            <section id="benchmarks" className="band band-tinted" aria-labelledby="benchmarks-title">
              <div className="container">
                <div className="band-head">
                  <h2 id="benchmarks-title">Measured across workerd, Node, and Bun</h2>
                  <p>
                    Pick a runtime and a library to inspect verified bundle, memory, cold-boot, and
                    speed measurements — loaded directly from committed benchmark JSONs.
                  </p>
                </div>

                <BenchmarkExplorer
                  bundler={bundler}
                  onCopyConfig={(snippet) =>
                    copyAndAnnounce(snippet, `Copied ${BUNDLER_META[bundler].configFile} snippet`)
                  }
                />
              </div>
            </section>

            <section id="how-it-works" className="band" aria-labelledby="how-title">
              <div className="container">
                <div className="band-head">
                  <h2 id="how-title">12 isolated adapters, 4-engine TTI, safe fallback</h2>
                  <p>
                    Native Rust <code>alloyc</code> runs 12 strictly isolated framework adapters and
                    a 14-stage 9-compiler optimizer calibrated across workerd, V8, and JSC — with
                    chained Source Maps V3 and zero <code>eval</code>.
                  </p>
                </div>

                <ArchitectureTabs />
              </div>
            </section>
          </>
        )}
      </main>

      <footer className="site-footer">
        <div className="container footer-inner">
          <p>
            made with {"<3"} by <a href="https://github.com/leostera">@leostera</a> at{" "}
            <a href="https://cloudflare.com">@cloudflare</a>
          </p>
          <div className="footer-links">
            <a href="/play" onClick={(e) => handleNavClick(e, "play")}>
              Playground
            </a>
            <a href="/changelog">Changelog</a>
            <a href="/research" onClick={(e) => handleNavClick(e, "research")}>
              Research
            </a>
            <a href="/paper.pdf">Paper (PDF)</a>
            <a href="https://github.com/leostera/alloykit">GitHub</a>
            <a href="/llms.txt">llms.txt</a>
          </div>
        </div>
      </footer>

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
