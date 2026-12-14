import { useEffect, useState, type MouseEvent, type ReactNode } from "react";
import { GitHubIcon } from "./ActionIcons";
import { AlloyMark } from "./AlloyMark";
import {
  FOOTER_NAV_ITEMS,
  PRIMARY_NAV_ITEMS,
  SITE_REPO_URL,
  type SiteNavItem,
  type SiteRoute,
} from "./siteNav";

export type SpaNavigateHandler = (
  e: MouseEvent<HTMLAnchorElement>,
  next: Exclude<SiteRoute, "changelog">,
  hash?: string,
) => void;

interface SiteHeaderProps {
  activeRoute: SiteRoute;
  onNavigate?: SpaNavigateHandler;
  /** Render full-bleed inside the Playground viewport instead of centered container */
  fluid?: boolean;
}

export function SiteHeader({ activeRoute, onNavigate, fluid = false }: SiteHeaderProps) {
  const [mobileNavOpen, setMobileNavOpen] = useState(false);

  useEffect(() => {
    setMobileNavOpen(false);
  }, [activeRoute]);

  useEffect(() => {
    if (!mobileNavOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setMobileNavOpen(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [mobileNavOpen]);

  function handleItemClick(e: MouseEvent<HTMLAnchorElement>, item: SiteNavItem) {
    setMobileNavOpen(false);
    if (item.route && onNavigate) {
      onNavigate(e, item.route, item.hash);
    }
  }

  return (
    <header className="topbar">
      <div className={`${fluid ? "topbar-inner is-fluid" : "container topbar-inner"}`}>
        <a
          className="wordmark"
          href="/"
          onClick={(e) => {
            setMobileNavOpen(false);
            if (onNavigate) onNavigate(e, "home");
          }}
        >
          <AlloyMark size={38} bindParent />
          <span>alloykit</span>
        </a>

        <nav className="topnav" aria-label="Primary">
          {PRIMARY_NAV_ITEMS.map((item) => (
            <a
              key={item.href}
              href={item.href}
              aria-current={item.activeRoute === activeRoute ? "page" : undefined}
              onClick={(e) => handleItemClick(e, item)}
            >
              {item.label}
            </a>
          ))}
          <a
            className="topnav-github"
            href={SITE_REPO_URL}
            aria-label="AlloyKit on GitHub"
            title="AlloyKit on GitHub"
          >
            <GitHubIcon />
          </a>
        </nav>

        <div className="mobile-bar-actions">
          <a
            className="topnav-github"
            href={SITE_REPO_URL}
            aria-label="AlloyKit on GitHub"
            title="AlloyKit on GitHub"
          >
            <GitHubIcon />
          </a>
          <button
            type="button"
            className={`hamburger-btn${mobileNavOpen ? " is-open" : ""}`}
            aria-expanded={mobileNavOpen}
            aria-controls="mobile-primary-nav"
            aria-label={mobileNavOpen ? "Close menu" : "Open menu"}
            onClick={() => setMobileNavOpen((open) => !open)}
          >
            {mobileNavOpen ? (
              <svg
                width="20"
                height="20"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2.2"
                strokeLinecap="round"
                aria-hidden="true"
              >
                <path d="M18 6L6 18M6 6l12 12" />
              </svg>
            ) : (
              <svg
                width="20"
                height="20"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2.2"
                strokeLinecap="round"
                aria-hidden="true"
              >
                <path d="M4 7h16M4 12h16M4 17h16" />
              </svg>
            )}
          </button>
        </div>
      </div>

      {mobileNavOpen && (
        <nav id="mobile-primary-nav" className="mobile-nav" aria-label="Mobile navigation">
          <div className={`${fluid ? "mobile-nav-inner is-fluid" : "container mobile-nav-inner"}`}>
            {PRIMARY_NAV_ITEMS.map((item) => (
              <a
                key={item.href}
                href={item.href}
                aria-current={item.activeRoute === activeRoute ? "page" : undefined}
                onClick={(e) => handleItemClick(e, item)}
              >
                {item.label}
              </a>
            ))}
          </div>
        </nav>
      )}
    </header>
  );
}

interface SiteFooterProps {
  onNavigate?: SpaNavigateHandler;
}

export function SiteFooter({ onNavigate }: SiteFooterProps) {
  return (
    <footer className="site-footer">
      <div className="container footer-inner">
        <p>
          made with {"<3"} by <a href="https://github.com/leostera">@leostera</a> at{" "}
          <a href="https://cloudflare.com">@cloudflare</a>
        </p>
        <div className="footer-links">
          {FOOTER_NAV_ITEMS.map((item) => (
            <a
              key={item.href}
              href={item.href}
              onClick={
                item.route && onNavigate
                  ? (e) => onNavigate(e, item.route!, item.hash)
                  : undefined
              }
            >
              {item.label}
            </a>
          ))}
        </div>
      </div>
    </footer>
  );
}

interface PageHeaderProps {
  id: string;
  title: string;
  className?: string;
  children: ReactNode;
}

export function PageHeader({ id, title, className, children }: PageHeaderProps) {
  return (
    <div className={`benchmarks-page-head${className ? ` ${className}` : ""}`}>
      <h1 id={id}>{title}</h1>
      <p>{children}</p>
    </div>
  );
}
