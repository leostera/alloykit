/**
 * HTML renderer for `/changelog` (index) and `/changelog/:slug` (clean editorial release posts).
 * Mirrors spock.leostera.dev's editorial changelog grammar in AlloyKit's warm-paper,
 * obsidian, and copper design language.
 */
import {
  FOOTER_NAV_ITEMS,
  GITHUB_SVG_PATH,
  PRIMARY_NAV_ITEMS,
  SITE_REPO_URL,
} from "../siteNav.ts";
import type { PostBlock, PostSection, ReleasePost } from "./types.ts";

export const REPO = SITE_REPO_URL;
const SITE_ORIGIN = "https://alloykit.leostera.dev";
const CHANGELOG_IMAGE = `${SITE_ORIGIN}/og-v2/changelog.png`;
const CHANGELOG_IMAGE_ALT =
  "A smiling rainbow triangle and little stars above Changelog — What’s new in AlloyKit. alloykit.leostera.dev/changelog";

function esc(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

/** Inline markdown subset matching Spock's `inline()`: **bold**, `code`, and [text](href). */
function inline(text: string): string {
  const tokens: string[] = [];
  // Replace inline code spans with placeholders first so **bold with `code`** parses cleanly
  const withPlaceholders = text.replace(/`([^`]+)`/g, (_m, code: string) => {
    const slot = tokens.length;
    tokens.push(`<code>${esc(code)}</code>`);
    return `\u0000${slot}\u0000`;
  });
  const formatted = formatTextRun(withPlaceholders);
  return formatted.replace(/\u0000(\d+)\u0000/g, (_m, n) => tokens[Number(n)] ?? "");
}

function formatTextRun(raw: string): string {
  let s = esc(raw);
  // Links: [label](href)
  s = s.replace(
    /\[([^\]]+)\]\(([^)]+)\)/g,
    (_m, label: string, href: string) =>
      `<a class="inline-link" href="${href}">${label}</a>`,
  );
  // Bold: **text**
  s = s.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  return s;
}

const TS_KEYWORDS = new Set([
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
  "while",
  "for",
  "continue",
  "break",
  "null",
  "undefined",
  "true",
  "false",
]);

function highlightCode(code: string, lang: "ts" | "js" | "json" | "terminal"): string {
  if (lang === "terminal") {
    return code
      .split("\n")
      .map((line) => {
        if (line.startsWith("$ ")) {
          return `<span class="p">$</span> <span class="cmd">${esc(line.slice(2))}</span>`;
        }
        if (line.startsWith("#") || line.startsWith("//")) {
          return `<span class="d">${esc(line)}</span>`;
        }
        if (/^\s*(pass|ok|✓)/i.test(line)) {
          return `<span class="ok">${esc(line)}</span>`;
        }
        return esc(line);
      })
      .join("\n");
  }

  const re =
    /(\/\/[^\n]*|\/\*[\s\S]*?\*\/|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\b\d+(?:\.\d+)?\b|\b[A-Za-z_$][A-Za-z0-9_$]*\b)/g;
  let res = "";
  let last = 0;
  for (const m of code.matchAll(re)) {
    const idx = m.index ?? 0;
    if (idx > last) res += esc(code.slice(last, idx));
    const tok = m[0];
    if (tok.startsWith("//") || tok.startsWith("/*")) {
      res += `<span class="c">${esc(tok)}</span>`;
    } else if (tok.startsWith('"') || tok.startsWith("'")) {
      res += `<span class="s">${esc(tok)}</span>`;
    } else if (/^\d/.test(tok)) {
      res += `<span class="n">${esc(tok)}</span>`;
    } else if (lang !== "json" && TS_KEYWORDS.has(tok)) {
      res += `<span class="k">${esc(tok)}</span>`;
    } else if (tok.startsWith("__ak_")) {
      res += `<span class="ak">${esc(tok)}</span>`;
    } else {
      res += esc(tok);
    }
    last = idx + tok.length;
  }
  if (last < code.length) res += esc(code.slice(last));
  return res;
}

function renderBlock(block: PostBlock): string {
  switch (block.kind) {
    case "p":
      return `<p class="cl-p">${inline(block.text)}</p>`;
    case "bullets":
      return `<ul class="cl-items">
        ${block.items.map((item) => `<li>${inline(item)}</li>`).join("\n        ")}
      </ul>`;
    case "code": {
      const isTerm = block.lang === "terminal";
      const bar =
        block.caption || block.lang
          ? `<div class="cl-code-bar">
        <span>${block.caption ? inline(block.caption) : ""}</span>
        <span class="cl-code-lang">${esc(block.lang)}</span>
      </div>`
          : "";
      return `<figure class="cl-code${isTerm ? " cl-code-term" : ""}">
      ${bar}
      <pre><code>${highlightCode(block.code, block.lang)}</code></pre>
    </figure>`;
    }
    case "table": {
      const numSet = new Set(block.numericCols ?? []);
      const head = block.headers
        .map((h, i) => `<th scope="col"${numSet.has(i) ? ' class="cl-num"' : ""}>${esc(h)}</th>`)
        .join("");
      const body = block.rows
        .map((row) => {
          const cells = row
            .map((cell, i) => {
              const cls = numSet.has(i) ? ' class="cl-num"' : "";
              if (i === 0) return `<th scope="row"${cls}>${inline(cell)}</th>`;
              return `<td${cls}>${inline(cell)}</td>`;
            })
            .join("");
          return `<tr>${cells}</tr>`;
        })
        .join("\n          ");
      return `<figure class="cl-table-fig">
      <div class="cl-table-card">
        <div class="cl-table-wrap">
          <table class="cl-table">
            <thead><tr>${head}</tr></thead>
            <tbody>
              ${body}
            </tbody>
          </table>
        </div>
      </div>
      ${block.caption ? `<figcaption class="cl-table-cap">${esc(block.caption)}</figcaption>` : ""}
    </figure>`;
    }
    case "callout":
      return `<aside class="cl-callout">
      <p class="cl-callout-title">${esc(block.title)}</p>
      <p class="cl-callout-body">${inline(block.text)}</p>
    </aside>`;
    case "links":
      return `<p class="cl-group-links">${block.items
        .map((l) => `<a class="inline-link" href="${esc(l.href)}">${esc(l.label)}</a>`)
        .join(" · ")}</p>`;
  }
}

function renderSection(sec: PostSection): string {
  return `<section class="cl-post-sec" id="${esc(sec.id)}" aria-labelledby="sec-${esc(sec.id)}">
    <h2 id="sec-${esc(sec.id)}">${esc(sec.heading)}</h2>
    ${sec.blocks.map(renderBlock).join("\n    ")}
  </section>`;
}

function byline(parts: readonly string[]): string {
  return `<p class="cl-byline">${parts.join('<span class="cl-sep" aria-hidden="true">·</span>')}</p>`;
}

function dateEl(iso: string, label: string): string {
  return `<time datetime="${esc(iso)}">${esc(label)}</time>`;
}

function versionEl(tag: string): string {
  return `<span class="cl-ver">${esc(tag)}</span>`;
}

const STYLES = `
:root {
  --bg: #f7f6f1;
  --surface: #ffffff;
  --surface-tint: #f2efe7;
  --ink: #141a1d;
  --ink-2: #3b464c;
  --ink-3: #647178;
  --hair: rgba(20, 26, 29, 0.11);
  --hair-strong: rgba(20, 26, 29, 0.2);
  --copper: #a84216;
  --copper-fill: #c9521e;
  --copper-soft: rgba(201, 82, 30, 0.1);
  --teal: #176878;
  --code-bg: #11181c;
  --code-head: #182228;
  --code-border: rgba(255, 255, 255, 0.09);
  --code-ink: #e7eef2;
  --code-dim: #7f94a0;
  --code-kw: #8fd3e8;
  --code-str: #8fe3b8;
  --code-num: #f4b17a;
  --code-ak: #ff9c66;
  --term-bg: #0f1519;
  --term-chrome: #162026;
  --term-prompt: #ff9c66;
  --term-pass: #7ee3b3;
  --font-display: "Bricolage Grotesque", ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
  --font-sans: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  --font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
}

*, *::before, *::after { box-sizing: border-box; }
html { background: var(--bg); color: var(--ink); -webkit-font-smoothing: antialiased; overflow-x: clip; }
body {
  margin: 0; min-height: 100vh; display: flex; flex-direction: column;
  font-family: var(--font-sans); line-height: 1.58; background: var(--bg); color: var(--ink); overflow-x: clip;
}
main { flex: 1 0 auto; }

.container { width: 100%; max-width: 1200px; margin: 0 auto; padding: 0 28px; }
.prose-col { width: 100%; max-width: 740px; margin: 0 auto; padding: 0 24px; }

.topbar {
  position: sticky; top: 0; z-index: 30;
  background: rgba(247, 246, 241, 0.88);
  backdrop-filter: blur(12px);
  border-bottom: 1px solid var(--hair);
}
.topbar-inner {
  display: flex; align-items: center; justify-content: space-between;
  gap: 24px; padding: 10px 0;
}
.wordmark {
  display: inline-flex; align-items: center; gap: 11px;
  text-decoration: none; color: var(--ink);
  font-family: var(--font-display); font-size: 20px; font-weight: 800; letter-spacing: -0.03em;
}
.wordmark img { width: 38px; height: 38px; display: block; }
.topnav { display: flex; align-items: center; gap: 24px; flex-wrap: nowrap; }
.topnav a {
  text-decoration: none; color: var(--ink-2);
  font-size: 14.5px; font-weight: 500; transition: color 0.14s ease;
  white-space: nowrap;
}
.topnav a:hover, .topnav a[aria-current="page"] { color: var(--ink); font-weight: 700; }
.topnav-gh { display: inline-flex; align-items: center; color: var(--ink-2); }
.topnav-gh:hover { color: var(--ink); }

.mobile-bar-actions { display: none; align-items: center; gap: 10px; }
.hamburger-btn {
  display: inline-flex; align-items: center; justify-content: center;
  width: 38px; height: 38px; padding: 0;
  border: 1px solid transparent; border-radius: 9px;
  background: transparent; color: var(--ink); cursor: pointer;
}
.hamburger-btn.is-open, .hamburger-btn:hover {
  background: rgba(22, 29, 33, 0.05); border-color: var(--hair);
}
.mobile-nav {
  display: none; border-top: 1px solid var(--hair);
  background: rgba(247, 246, 241, 0.98); backdrop-filter: blur(12px);
}
.mobile-nav[hidden] { display: none !important; }
.mobile-nav-inner { display: flex; flex-direction: column; padding: 10px 20px 16px; }
.mobile-nav-inner a {
  display: block; padding: 11px 2px;
  font-size: 15.5px; font-weight: 500; color: var(--ink-2);
  text-decoration: none; border-bottom: 1px solid var(--hair);
}
.mobile-nav-inner a:last-child { border-bottom: 0; }
.mobile-nav-inner a[aria-current="page"], .mobile-nav-inner a:hover {
  color: var(--ink); font-weight: 700;
}

.page-hero {
  padding: clamp(44px, 6vw, 68px) 0 32px;
  border-bottom: 1px solid var(--hair);
}
.page-hero.is-borderless { border-bottom: 0; padding-bottom: 20px; }
.page-hero h1 {
  margin: 8px 0 12px;
  font-family: var(--font-display);
  font-size: clamp(30px, 4.4vw, 44px);
  font-weight: 800;
  line-height: 1.1;
  letter-spacing: -0.032em;
  color: var(--ink);
}
.page-lede {
  margin: 0; max-width: 64ch; font-size: 16.5px; line-height: 1.62; color: var(--ink-2);
}

.cl-byline {
  display: flex; align-items: center; gap: 9px; flex-wrap: wrap;
  margin: 0; font-family: var(--font-mono); font-size: 12.5px; color: var(--ink-3);
}
.cl-sep { opacity: 0.45; }
.cl-ver {
  padding: 2px 8px; border-radius: 999px;
  background: var(--copper-soft); color: var(--copper);
  font-weight: 700; font-size: 12px;
}

.inline-link {
  color: var(--copper); text-decoration: underline;
  text-underline-offset: 3px; text-decoration-color: rgba(168, 66, 22, 0.35);
}
.inline-link:hover { color: var(--ink); text-decoration-color: var(--ink); }

.cl-index-band { padding: 20px 0 72px; }
.cl-index-list { display: flex; flex-direction: column; }
.cl-index-row { padding: 26px 0; border-bottom: 1px solid var(--hair); }
.cl-index-row:first-child { padding-top: 8px; }
.cl-index-row:last-child { border-bottom: 0; }
.cl-index-row h2 {
  margin: 8px 0 8px;
  font-family: var(--font-display);
  font-size: clamp(22px, 2.6vw, 27px);
  font-weight: 800; line-height: 1.18; letter-spacing: -0.024em;
}
.cl-index-row h2 a { color: var(--ink); text-decoration: none; }
.cl-index-row h2 a:hover { color: var(--copper); text-decoration: underline; text-underline-offset: 3px; }
.cl-summary { margin: 0; max-width: 68ch; font-size: 15.5px; line-height: 1.64; color: var(--ink-2); }

.cl-post-content { padding: 0 0 76px; }
.cl-p { margin: 0 0 15px; max-width: 68ch; font-size: 16px; line-height: 1.72; color: var(--ink-2); }
.cl-p strong, .cl-items strong { color: var(--ink); }
.cl-p code, .cl-items code, .cl-callout-body code, .cl-table code, .page-lede code {
  font-family: var(--font-mono); font-size: 0.86em;
  padding: 1px 5px; border-radius: 5px;
  background: var(--surface-tint); color: var(--ink);
}

.cl-upgrade {
  display: flex; align-items: center; justify-content: space-between; gap: 12px;
  margin: 20px 0 22px; padding: 11px 14px;
  border: 1px solid var(--hair-strong); border-radius: 10px;
  background: var(--surface);
}
.cl-upgrade code {
  font-family: var(--font-mono); font-size: 13.5px; font-weight: 600;
  color: var(--ink); overflow-x: auto; white-space: nowrap;
}
.paper-btn {
  flex: none; padding: 6px 12px; border: 1px solid var(--hair-strong);
  border-radius: 7px; background: var(--surface-tint); color: var(--ink);
  font: 600 12.5px/1 var(--font-sans); cursor: pointer;
}
.paper-btn:hover { background: var(--ink); border-color: var(--ink); color: #fff; }

.cl-toc { margin: 28px 0 32px; padding-top: 24px; border-top: 1px solid var(--hair); }
.cl-toc h2 {
  margin: 0 0 12px; font-family: var(--font-display);
  font-size: 20px; font-weight: 800; letter-spacing: -0.02em;
}
.cl-toc ul { margin: 0; padding-left: 20px; display: flex; flex-direction: column; gap: 7px; }
.cl-toc li { font-size: 15px; }

.cl-post-body { display: flex; flex-direction: column; gap: 36px; }
.cl-post-sec { padding-top: 28px; border-top: 1px solid var(--hair); scroll-margin-top: 80px; }
.cl-post-sec h2 {
  margin: 0 0 14px; font-family: var(--font-display);
  font-size: clamp(22px, 2.6vw, 27px); font-weight: 800;
  line-height: 1.2; letter-spacing: -0.024em; color: var(--ink);
}

.cl-items {
  margin: 4px 0 18px; padding-left: 20px; max-width: 68ch;
  display: flex; flex-direction: column; gap: 9px;
  font-size: 15.5px; line-height: 1.66; color: var(--ink-2);
}

.cl-code {
  margin: 20px 0; border: 1px solid var(--code-border);
  border-radius: 12px; background: var(--code-bg); overflow: hidden;
}
.cl-code-term { background: var(--term-bg); }
.cl-code-bar {
  display: flex; align-items: center; justify-content: space-between; gap: 12px;
  padding: 9px 14px; border-bottom: 1px solid var(--code-border);
  background: var(--code-head); font: 600 12px/1.3 var(--font-mono); color: var(--code-dim);
}
.cl-code-term .cl-code-bar { background: var(--term-chrome); }
.cl-code-bar code { background: rgba(255, 255, 255, 0.08); color: var(--code-ink); padding: 1px 5px; border-radius: 4px; }
.cl-code-lang { flex: none; text-transform: uppercase; font-size: 10.5px; letter-spacing: 0.06em; opacity: 0.8; }
.cl-code pre { margin: 0; padding: 15px 16px; overflow-x: auto; font: 13px/1.62 var(--font-mono); color: var(--code-ink); }
.cl-code .k { color: var(--code-kw); }
.cl-code .c { color: var(--code-dim); font-style: italic; }
.cl-code .s { color: var(--code-str); }
.cl-code .n { color: var(--code-num); }
.cl-code .ak { color: var(--code-ak); font-weight: 600; }
.cl-code-term .p { color: var(--term-prompt); font-weight: 700; }
.cl-code-term .cmd { color: #ffffff; font-weight: 600; }
.cl-code-term .ok { color: var(--term-pass); }
.cl-code-term .d { color: var(--code-dim); }

.cl-table-fig { margin: 22px 0; }
.cl-table-card { border: 1px solid var(--hair); border-radius: 12px; background: var(--surface); overflow: hidden; }
.cl-table-wrap { overflow-x: auto; -webkit-overflow-scrolling: touch; }
.cl-table { width: 100%; border-collapse: collapse; font-size: 13.5px; }
.cl-table th, .cl-table td {
  padding: 10px 13px; text-align: left; border-bottom: 1px solid var(--hair); vertical-align: top;
}
.cl-table thead th {
  font: 700 11px/1.2 var(--font-mono); letter-spacing: 0.05em;
  text-transform: uppercase; color: var(--ink-3); background: var(--surface-tint);
  white-space: nowrap;
}
.cl-table tbody th { font-weight: 650; color: var(--ink); }
.cl-table tbody td { color: var(--ink-2); }
.cl-table .cl-num { text-align: right; font-family: var(--font-mono); font-variant-numeric: tabular-nums; white-space: nowrap; }
.cl-table tbody tr:last-child th, .cl-table tbody tr:last-child td { border-bottom: 0; }
.cl-table-cap { margin-top: 8px; font-size: 12.5px; color: var(--ink-3); }

.cl-footer-links {
  margin: 34px 0 0; padding-top: 22px; border-top: 1px solid var(--hair);
  list-style: none; padding-left: 0; display: flex; flex-direction: column; gap: 8px;
  font-size: 15px;
}

.cl-callout {
  margin: 20px 0; padding: 14px 16px;
  border-left: 3px solid var(--copper-fill); border-radius: 0 10px 10px 0;
  background: var(--surface-tint);
}
.cl-callout-title {
  margin: 0 0 4px; font-family: var(--font-display);
  font-size: 15px; font-weight: 750; color: var(--ink);
}
.cl-callout-body { margin: 0; font-size: 14.5px; line-height: 1.62; color: var(--ink-2); }

.cl-group-links { margin: 14px 0 0; font-size: 14.5px; color: var(--ink-2); }

.cl-post-nav {
  display: flex; justify-content: space-between; align-items: center; gap: 16px;
  margin-top: 44px; padding-top: 22px; border-top: 1px solid var(--hair);
  font-size: 14px;
}

.site-footer { border-top: 1px solid var(--hair); padding: 26px 0; font-size: 13.5px; color: var(--ink-3); }
.footer-inner { display: flex; align-items: center; justify-content: space-between; gap: 16px; flex-wrap: wrap; }
.footer-inner a { color: var(--ink-2); text-decoration: none; }
.footer-inner a:hover { color: var(--ink); text-decoration: underline; }
.footer-links { display: flex; align-items: center; gap: 18px; flex-wrap: wrap; }

@media (max-width: 720px) {
  .container { padding: 0 20px; }
  .topbar-inner { padding: 10px 0; }
  .prose-col { padding: 0 18px; }
  .topnav { display: none; }
  .mobile-bar-actions { display: inline-flex; }
  .mobile-nav { display: block; }
  .cl-upgrade { max-width: 100%; overflow-x: auto; }
  .cl-code { max-width: 100%; overflow-x: auto; }
  .cl-table-card, .cl-table-wrap { max-width: 100%; overflow-x: auto; }
}
`;

const GITHUB_SVG = `<svg width="20" height="20" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="${GITHUB_SVG_PATH}"/></svg>`;
const HAMBURGER_SVG = `<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" aria-hidden="true"><path d="M4 7h16M4 12h16M4 17h16"/></svg>`;
const CLOSE_SVG = `<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" aria-hidden="true"><path d="M18 6L6 18M6 6l12 12"/></svg>`;

function pageShell(opts: {
  title: string;
  description: string;
  ogTitle?: string;
  ogType?: "website" | "article";
  ogUrl: string;
  body: string;
}): string {
  const primaryLinks = PRIMARY_NAV_ITEMS.map(
    (item) =>
      `<a href="${esc(item.href)}"${item.activeRoute === "changelog" ? ' aria-current="page"' : ""}>${esc(item.label)}</a>`,
  ).join("\n        ");

  const footerLinks = FOOTER_NAV_ITEMS.map(
    (item) => `<a href="${esc(item.href)}">${esc(item.label)}</a>`,
  ).join("\n        ");

  return `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>${esc(opts.title)}</title>
  <meta name="description" content="${esc(opts.description)}" />
  <meta property="og:title" content="${esc(opts.ogTitle ?? opts.title)}" />
  <meta property="og:description" content="${esc(opts.description)}" />
  <meta property="og:type" content="${opts.ogType ?? "website"}" />
  <meta property="og:url" content="${esc(opts.ogUrl)}" />
  <meta property="og:image" content="${CHANGELOG_IMAGE}" />
  <meta property="og:image:alt" content="${CHANGELOG_IMAGE_ALT}" />
  <meta property="og:image:width" content="1200" />
  <meta property="og:image:height" content="630" />
  <meta name="twitter:card" content="summary_large_image" />
  <meta name="twitter:title" content="${esc(opts.ogTitle ?? opts.title)}" />
  <meta name="twitter:description" content="${esc(opts.description)}" />
  <meta name="twitter:image" content="${CHANGELOG_IMAGE}" />
  <meta name="twitter:image:alt" content="${CHANGELOG_IMAGE_ALT}" />
  <link rel="icon" type="image/svg+xml" href="/alloykit.svg" />
  <style>${STYLES}</style>
</head>
<body>
  <header class="topbar">
    <div class="container topbar-inner">
      <a class="wordmark" href="/">
        <img src="/alloykit.svg" alt="" width="38" height="38" />
        <span>alloykit</span>
      </a>
      <nav class="topnav" aria-label="Primary">
        ${primaryLinks}
        <a class="topnav-gh" href="${REPO}" aria-label="AlloyKit on GitHub" title="AlloyKit on GitHub">${GITHUB_SVG}</a>
      </nav>
      <div class="mobile-bar-actions">
        <a class="topnav-gh" href="${REPO}" aria-label="AlloyKit on GitHub" title="AlloyKit on GitHub">${GITHUB_SVG}</a>
        <button type="button" class="hamburger-btn" id="mobile-nav-toggle" aria-expanded="false" aria-controls="mobile-primary-nav" aria-label="Open menu">
          <span data-icon-open>${HAMBURGER_SVG}</span>
          <span data-icon-close hidden>${CLOSE_SVG}</span>
        </button>
      </div>
    </div>
    <nav id="mobile-primary-nav" class="mobile-nav" aria-label="Mobile navigation" hidden>
      <div class="container mobile-nav-inner">
        ${primaryLinks}
      </div>
    </nav>
  </header>

  <main>
    ${opts.body}
  </main>

  <footer class="site-footer">
    <div class="container footer-inner">
      <p>made with &lt;3 by <a href="https://github.com/leostera">@leostera</a> at <a href="https://cloudflare.com">@cloudflare</a></p>
      <div class="footer-links">
        ${footerLinks}
      </div>
    </div>
  </footer>

  <script>
    (() => {
      const btn = document.getElementById("mobile-nav-toggle");
      const nav = document.getElementById("mobile-primary-nav");
      if (btn && nav) {
        const iconOpen = btn.querySelector("[data-icon-open]");
        const iconClose = btn.querySelector("[data-icon-close]");
        const setOpen = (open) => {
          nav.hidden = !open;
          btn.classList.toggle("is-open", open);
          btn.setAttribute("aria-expanded", String(open));
          btn.setAttribute("aria-label", open ? "Close menu" : "Open menu");
          if (iconOpen) iconOpen.hidden = open;
          if (iconClose) iconClose.hidden = !open;
        };
        btn.addEventListener("click", () => setOpen(nav.hidden));
        window.addEventListener("keydown", (e) => { if (e.key === "Escape" && !nav.hidden) setOpen(false); });
      }
      document.querySelectorAll("[data-copy]").forEach((el) => {
        el.addEventListener("click", async () => {
          const text = el.getAttribute("data-copy") || "";
          try {
            await navigator.clipboard.writeText(text);
            const orig = el.textContent;
            el.textContent = "copied";
            setTimeout(() => { el.textContent = orig; }, 1400);
          } catch {}
        });
      });
    })();
  </script>
</body>
</html>`;
}

export function changelogIndex(posts: readonly ReleasePost[]): string {
  const rows = posts
    .map(
      (p) => `<article class="cl-index-row" id="${esc(p.slug)}" aria-labelledby="idx-${esc(p.slug)}">
        ${byline([dateEl(p.date, p.dateLabel), versionEl(p.tag)])}
        <h2 id="idx-${esc(p.slug)}"><a href="/changelog/${esc(p.slug)}">${esc(p.title)}</a></h2>
        <p class="cl-summary">${esc(p.summary)}</p>
      </article>`,
    )
    .join("\n\n");

  return pageShell({
    title: "Changelog — AlloyKit",
    ogUrl: `${SITE_ORIGIN}/changelog`,
    description: "Release announcements for AlloyKit.",
    body: `
    <section class="page-hero" aria-labelledby="changelog-title">
      <div class="prose-col">
        <h1 id="changelog-title">Changelog</h1>
        <p class="page-lede">
          Release announcements for AlloyKit. Full commit history and package tarballs live on
          <a class="inline-link" href="${REPO}/releases">GitHub Releases</a>.
        </p>
      </div>
    </section>

    <section class="cl-index-band" aria-label="Release posts">
      <div class="prose-col">
        <div class="cl-index-list">
          ${rows}
        </div>
      </div>
    </section>`,
  });
}

export function changelogPost(
  post: ReleasePost,
  older: ReleasePost | undefined,
  newer: ReleasePost | undefined,
): string {
  const introHtml = post.intro.map((p) => `<p class="cl-p">${inline(p)}</p>`).join("\n      ");

  const installHtml = post.installCmd
    ? `<div class="cl-upgrade">
        <code>$ ${esc(post.installCmd)}</code>
        <button type="button" class="paper-btn" data-copy="${esc(post.installCmd)}">copy</button>
      </div>`
    : "";

  const releaseNotesLine = post.prevTag
    ? `<p class="cl-p">You can also read the full commit list in the <a class="inline-link" href="${REPO}/compare/${esc(post.prevTag)}...${esc(post.tag)}">${esc(post.tag)} diff</a> or browse the <a class="inline-link" href="${REPO}/releases/tag/${esc(post.tag)}">GitHub release</a>.</p>`
    : `<p class="cl-p">Or hand <a class="inline-link" href="/setup.md">/setup.md</a> to your coding agent, try passes live in the <a class="inline-link" href="/play">browser playground</a>, or browse <a class="inline-link" href="${REPO}/releases/tag/${esc(post.tag)}">${esc(post.tag)} on GitHub</a>.</p>`;

  const footerLinksHtml =
    post.footerLinks && post.footerLinks.length > 0
      ? `<ul class="cl-footer-links">
          ${post.footerLinks.map((l) => `<li><a class="inline-link" href="${esc(l.href)}">${esc(l.label)}</a></li>`).join("\n          ")}
        </ul>`
      : "";

  const toc =
    post.sections.length > 1
      ? `<section class="cl-toc" aria-labelledby="toc-heading">
        <h2 id="toc-heading">What’s in ${esc(post.version)}</h2>
        <ul>
          ${post.sections.map((s) => `<li><a class="inline-link" href="#${esc(s.id)}">${esc(s.heading)}</a></li>`).join("\n          ")}
        </ul>
      </section>`
      : "";

  const navLinks = `<nav class="cl-post-nav" aria-label="Release navigation">
      <span>${older ? `<a class="inline-link" href="/changelog/${esc(older.slug)}">← ${esc(older.tag)}</a>` : `<a class="inline-link" href="/changelog">← All releases</a>`}</span>
      <span>${newer ? `<a class="inline-link" href="/changelog/${esc(newer.slug)}">${esc(newer.tag)} →</a>` : `<a class="inline-link" href="/play">Try in Playground →</a>`}</span>
    </nav>`;

  return pageShell({
    title: `${post.title} — AlloyKit`,
    ogTitle: post.title,
    ogType: "article",
    ogUrl: `${SITE_ORIGIN}/changelog/${post.slug}`,
    description: post.summary,
    body: `<article class="cl-post" aria-labelledby="post-title">
      <section class="page-hero is-borderless">
        <div class="prose-col">
          ${byline([dateEl(post.date, post.dateLabel), `AlloyKit ${esc(post.version)}`])}
          <h1 id="post-title">${esc(post.title)}</h1>
        </div>
      </section>

      <div class="cl-post-content">
        <div class="prose-col">
          ${introHtml}
          ${installHtml}
          ${releaseNotesLine}
          ${toc}
          <div class="cl-post-body">
            ${post.sections.map(renderSection).join("\n\n")}
          </div>
          ${footerLinksHtml}
          ${navLinks}
        </div>
      </div>
    </article>`,
  });
}

export function changelogNotFound(pathname: string): string {
  return pageShell({
    title: "Release not found — AlloyKit",
    ogUrl: `${SITE_ORIGIN}${pathname}`,
    description: "That AlloyKit release post does not exist.",
    body: `<section class="page-hero is-borderless" aria-labelledby="not-found-title">
      <div class="prose-col">
        <h1 id="not-found-title">Release not found</h1>
        <p class="page-lede">
          There is no release post at <code>${esc(pathname)}</code>.
          Browse published releases on the <a class="inline-link" href="/changelog">changelog</a>.
        </p>
      </div>
    </section>`,
  });
}
