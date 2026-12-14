import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const SITE_ROOT = resolve(import.meta.dirname, "..");
const PUBLIC_DIR = resolve(SITE_ROOT, "public");
const CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

const fontBold = readFileSync(
  resolve(
    SITE_ROOT,
    "node_modules/@fontsource/bricolage-grotesque/files/bricolage-grotesque-latin-800-normal.woff2",
  ),
).toString("base64");
const fontSemi = readFileSync(
  resolve(
    SITE_ROOT,
    "node_modules/@fontsource/bricolage-grotesque/files/bricolage-grotesque-latin-600-normal.woff2",
  ),
).toString("base64");
const logoSvg = readFileSync(resolve(PUBLIC_DIR, "alloykit.svg"), "utf8");

const PAGES = [
  {
    file: "og.png",
    headline: `Make your bundles<br />154× smaller<br />for free.`,
    subtitle: "",
    pills: [],
  },
  {
    file: "og-benchmarks.png",
    headline: `Benchmarks`,
    subtitle: `Real speedups with zero code changes.`,
    pills: [
      { value: "154×", label: "smaller" },
      { value: "209×", label: "faster" },
      { value: "82×", label: "boot" },
    ],
  },
  {
    file: "og-correctness.png",
    headline: `Correctness`,
    subtitle: `Every test suite, fuzzer &amp; parity check.`,
    pills: [
      { value: "25,653", label: "passing" },
      { value: "0", label: "regressions" },
    ],
  },
  {
    file: "og-play.png",
    headline: `Live Playground`,
    subtitle: `Try AlloyKit on your TypeScript.`,
    pills: [],
  },
  {
    file: "og-research.png",
    headline: `Research &amp; Proofs`,
    subtitle: `How we prove every rewrite safe.`,
    pills: [],
  },
  {
    file: "og-changelog.png",
    headline: `Changelog`,
    subtitle: `What's new in AlloyKit.`,
    pills: [],
  },
];

function renderHtml(page) {
  const subtitleHtml = page.subtitle ? `<p class="sub">${page.subtitle}</p>` : "";
  const pillsHtml = page.pills.length
    ? `<div class="pills">${page.pills
        .map(
          (p) =>
            `<div class="pill"><span class="pill-v">${p.value}</span><span class="pill-k">${p.label}</span></div>`,
        )
        .join("")}</div>`
    : "";

  return `<!doctype html>
<html>
<head>
<meta charset="utf-8" />
<style>
  @font-face {
    font-family: "Bricolage";
    font-weight: 800;
    font-style: normal;
    src: url("data:font/woff2;base64,${fontBold}") format("woff2");
  }
  @font-face {
    font-family: "Bricolage";
    font-weight: 600;
    font-style: normal;
    src: url("data:font/woff2;base64,${fontSemi}") format("woff2");
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: 1200px;
    height: 630px;
    overflow: hidden;
    background: #f7f6f1;
    color: #161d21;
    font-family: "Bricolage", -apple-system, BlinkMacSystemFont, sans-serif;
  }
  .frame {
    position: relative;
    width: 1200px;
    height: 630px;
    padding: 64px 76px 68px;
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    background:
      radial-gradient(660px 460px at 95% 12%, rgba(220, 104, 32, 0.14), transparent 72%),
      radial-gradient(580px 440px at 88% 92%, rgba(23, 104, 120, 0.13), transparent 72%),
      #f7f6f1;
  }
  .top-stripe {
    position: absolute;
    top: 0;
    left: 0;
    right: 0;
    height: 12px;
    background: linear-gradient(90deg, #dc6820 0%, #ef8e38 48%, #176878 100%);
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 20px;
  }
  .brand svg {
    width: 78px;
    height: 78px;
    display: block;
  }
  .brand-name {
    font-size: 46px;
    font-weight: 800;
    letter-spacing: -0.03em;
    color: #161d21;
  }
  .center {
    display: flex;
    flex-direction: column;
    gap: 24px;
    margin-bottom: 12px;
  }
  h1 {
    font-size: ${page.pills.length ? "92px" : page.subtitle ? "102px" : "104px"};
    font-weight: 800;
    line-height: 1.02;
    letter-spacing: -0.04em;
    color: #161d21;
  }
  .sub {
    font-size: 46px;
    font-weight: 600;
    line-height: 1.2;
    letter-spacing: -0.02em;
    color: #425058;
  }
  .pills {
    display: flex;
    gap: 20px;
    flex-wrap: nowrap;
    margin-top: 8px;
  }
  .pill {
    display: flex;
    align-items: baseline;
    gap: 12px;
    background: #ffffff;
    border: 2.5px solid #d7d5cb;
    border-radius: 20px;
    padding: 16px 30px;
    box-shadow: 0 8px 24px rgba(22, 29, 33, 0.05);
  }
  .pill-v {
    font-size: 48px;
    font-weight: 800;
    letter-spacing: -0.03em;
    color: #dc6820;
  }
  .pill-k {
    font-size: 36px;
    font-weight: 600;
    color: #161d21;
  }
</style>
</head>
<body>
  <div class="frame">
    <div class="top-stripe"></div>
    <div class="brand">
      ${logoSvg}
      <span class="brand-name">AlloyKit</span>
    </div>
    <div class="center">
      <h1>${page.headline}</h1>
      ${subtitleHtml}
      ${pillsHtml}
    </div>
  </div>
</body>
</html>`;
}

const workDir = join(tmpdir(), `alloykit-og-${Date.now()}`);
mkdirSync(workDir, { recursive: true });
try {
  for (const page of PAGES) {
    const htmlPath = join(workDir, `${page.file}.html`);
    const outPath = resolve(PUBLIC_DIR, page.file);
    writeFileSync(htmlPath, renderHtml(page));
    execFileSync(
      CHROME,
      [
        "--headless=new",
        "--disable-gpu",
        "--hide-scrollbars",
        "--force-device-scale-factor=1",
        "--window-size=1200,630",
        `--screenshot=${outPath}`,
        `file://${htmlPath}`,
      ],
      { stdio: "ignore" },
    );
    console.log(`Generated ${outPath}`);
  }
} finally {
  rmSync(workDir, { recursive: true, force: true });
}
