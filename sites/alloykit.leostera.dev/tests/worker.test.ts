import { describe, expect, test } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import ts from "typescript";
import rawBench from "../../../bench/results/multi-runtime.json";
import cloudflareConfig from "../cloudflare.config.ts";
import { evaluateExpressionSlice } from "../src/playground/evalSliceBrowser.ts";
import { PLAYGROUND_EXAMPLES } from "../src/playground/examples.ts";
import {
  BENCH_META,
  BUNDLE_METRICS,
  BUNDLER_META,
  BUNDLER_ORDER,
  formatInstallCommand,
  formatRatio,
  formatValue,

  RUNTIME_BENCHMARKS,
  RUNTIME_ORDER,
} from "../src/benchmarks.ts";
import { HERO_CHART_TABS } from "../src/HeroBenchChart.tsx";
import {
  BLINK_MS,
  IDLE_MOVE_DURATION_MS,
  INITIAL_SPIN,
  MAX_OMEGA,
  OUTER_RADIUS,
  SETTLED_MS,
  STILL,
  blink,
  entrance,
  sampleIdleMove,
  stepSpinPhysics,
  triangleVertices,
} from "../src/knot.ts";
import { RESEARCH_PAPERS } from "../src/research.ts";
import app, { llmsTxt, setupGuide } from "../src/worker.ts";

describe("alloykit.leostera.dev worker", () => {
  test("serves /llms.txt with full website plaintext and links", async () => {
    const res = await app.request("https://alloykit.leostera.dev/llms.txt", undefined, {
      ASSETS: { fetch: async () => new Response("asset", { status: 200 }) },
    });
    expect(res.status).toBe(200);
    expect(res.headers.get("cache-control")).toBe("public, max-age=300");
    expect(res.headers.get("x-content-type-options")).toBe("nosniff");
    const body = await res.text();
    expect(body).toBe(llmsTxt);
    expect(body).toContain("https://alloykit.leostera.dev/setup.md");
    expect(body).toContain("https://alloykit.leostera.dev/benchmarks");
    expect(body).toContain("https://alloykit.leostera.dev/correctness");
    expect(body).toContain("https://alloykit.leostera.dev/play");
    expect(body).toContain("https://alloykit.leostera.dev/changelog");
    expect(body).toContain("https://alloykit.leostera.dev/research");
    expect(body).toContain("https://alloykit.leostera.dev/paper.pdf");
    expect(body).toContain(formatValue(BUNDLE_METRICS[1]!.compiled, "kb"));
  });

  test("serves /setup.md with markdown installation instructions for all bundlers", async () => {
    const res = await app.request("https://alloykit.leostera.dev/setup.md", undefined, {
      ASSETS: { fetch: async () => new Response("asset", { status: 200 }) },
    });
    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toBe("text/markdown; charset=utf-8");
    expect(res.headers.get("cache-control")).toBe("public, max-age=300");
    expect(res.headers.get("x-content-type-options")).toBe("nosniff");
    const body = await res.text();
    expect(body).toBe(setupGuide);
    expect(body).toContain("bun add -D @alloykit/vite");
    expect(body).toContain("@alloykit/esbuild");
    expect(body).toContain("@alloykit/bun");
    expect(body).toContain("@alloykit/rolldown");
    expect(body).toContain("@alloykit/wrangler");
    expect(body).toContain("@alloykit/alloyc");
    expect(body).toContain("@alloykit/comptime");
    expect(body).toContain("https://alloykit.leostera.dev/llms.txt");
  });

  test("falls through to ASSETS for / and /paper.pdf", async () => {
    const seen: string[] = [];
    const env = {
      ASSETS: {
        fetch: async (req: Request) => {
          seen.push(new URL(req.url).pathname);
          return new Response("ok", { status: 200 });
        },
      },
    };
    const root = await app.request("https://alloykit.leostera.dev/", undefined, env);
    const pdf = await app.request("https://alloykit.leostera.dev/paper.pdf", undefined, env);
    expect(root.status).toBe(200);
    expect(pdf.status).toBe(200);
    expect(seen).toEqual(["/", "/paper.pdf"]);
  });

  test("ships all research PDFs, alloykit.svg, and per-page OG images under public/", () => {
    const pub = resolve(import.meta.dir, "../public");
    expect(existsSync(resolve(pub, "paper.pdf"))).toBe(true);
    expect(existsSync(resolve(pub, "alloykit.svg"))).toBe(true);
    for (const og of [
      "og.png",
      "og-benchmarks.png",
      "og-correctness.png",
      "og-play.png",
      "og-research.png",
      "og-changelog.png",
    ]) {
      expect(existsSync(resolve(pub, og))).toBe(true);
    }
    for (const paper of RESEARCH_PAPERS) {
      const rel = paper.pdfUrl.replace(/^\//, "");
      expect(existsSync(resolve(pub, rel))).toBe(true);
    }
  });

  test("ships 1200×630 PNGs for all six social cards", () => {
    for (const page of ["home", "benchmarks", "correctness", "play", "research", "changelog"]) {
      const png = readFileSync(resolve(import.meta.dir, `../public/og-v2/${page}.png`));
      expect(png.toString("hex", 0, 8)).toBe("89504e470d0a1a0a");
      expect(png.readUInt32BE(16)).toBe(1200);
      expect(png.readUInt32BE(20)).toBe(630);
    }
  });

  test("routes trailing slashes to the worker before the SPA fallback", () => {
    const { worker } = cloudflareConfig({ isPreview: false, mode: "production" });
    for (const path of ["/play/", "/try/", "/research/"]) {
      expect(worker.assets.runWorkerFirst).toContain(path);
    }
  });

  test("serves matching Open Graph and Twitter images for pages, aliases, and deep links", async () => {
    const indexHtml = await Bun.file(resolve(import.meta.dir, "../index.html")).text();
    const env = {
      ASSETS: {
        fetch: async () =>
          new Response(indexHtml, {
            status: 200,
            headers: { "content-type": "text/html; charset=utf-8" },
          }),
      },
    };
    const cases = [
      ["/", "home", "AlloyKit"],
      ["/benchmarks", "benchmarks", "Benchmarks"],
      ["/benchmarks/hono", "benchmarks", "Benchmarks"],
      ["/correctness", "correctness", "Correctness"],
      ["/correctness/property-fuzzing", "correctness", "Correctness"],
      ["/play", "play", "Playground"],
      ["/play/", "play", "Playground"],
      ["/try", "play", "Playground"],
      ["/try/", "play", "Playground"],
      ["/research", "research", "Research"],
      ["/research/", "research", "Research"],
      ["/changelog", "changelog", "Changelog"],
      ["/changelog/v0.1", "changelog", "Changelog"],
    ] as const;
    for (const [path, image, title] of cases) {
      const canonical = image === "play" ? "/play" : path.replace(/\/$/, "") || "/";
      const expectedImg = `https://alloykit.leostera.dev/og-v2/${image}.png`;
      const res = await app.request(`https://alloykit.leostera.dev${path}`, undefined, env);
      expect(res.status).toBe(200);
      const html = await res.text();
      expect(html).toContain(`property="og:url" content="https://alloykit.leostera.dev${canonical}"`);
      expect(html).toContain(`property="og:image" content="${expectedImg}"`);
      const alt = html.match(/property="og:image:alt"\s+content="([^"]+)"/)?.[1];
      expect(alt).toContain(`above ${title} —`);
      expect(alt).toEndWith(image === "home" ? "alloykit.leostera.dev" : `alloykit.leostera.dev/${image}`);
      expect(html).toContain('property="og:image:width" content="1200"');
      expect(html).toContain('property="og:image:height" content="630"');
      expect(html).toContain('name="twitter:card" content="summary_large_image"');
      expect(html).toContain(`name="twitter:image" content="${expectedImg}"`);
      expect(html.match(/name="twitter:image:alt"\s+content="([^"]+)"/)?.[1]).toBe(alt);
    }
  });

  test("benchmark dataset stays synced with bench/results/multi-runtime.json", () => {
    expect(BENCH_META.effectVersion).toBe(rawBench.effectVersion);
    expect(BENCH_META.hasEval).toBe(false);
    expect(BENCH_META.effectStripped).toBe(true);
    expect(RUNTIME_ORDER).toEqual([
      "workerd",
      "hono",
      "schema",
      "drizzle",
      "xstate",
      "trpc",
      "ts",
      "node",
      "bun",
    ]);

    // Bundle metrics derive directly from raw JSON bytes
    expect(BUNDLE_METRICS[0]!.native).toBeCloseTo(rawBench.bundle.nativeMinBytes / 1024, 5);
    expect(BUNDLE_METRICS[0]!.compiled).toBeCloseTo(rawBench.bundle.compiledMinBytes / 1024, 5);
    expect(BUNDLE_METRICS[0]!.ratio).toBe(rawBench.bundle.minRatio);
    expect(BUNDLE_METRICS[1]!.native).toBeCloseTo(rawBench.bundle.nativeGzBytes / 1024, 5);
    expect(BUNDLE_METRICS[1]!.compiled).toBeCloseTo(rawBench.bundle.compiledGzBytes / 1024, 5);
    expect(BUNDLE_METRICS[1]!.ratio).toBe(rawBench.bundle.gzRatio);

    for (const id of RUNTIME_ORDER) {
      const rt = RUNTIME_BENCHMARKS[id];
      for (const row of [...rt.memory, ...rt.latency]) {
        expect(row.native).toBeGreaterThan(0);
        expect(row.compiled).toBeGreaterThan(0);
        expect(row.compiled).toBeLessThan(row.native);
        expect(row.ratio).toBeGreaterThan(1);
        expect(formatValue(row.native, row.unit)).toMatch(/(KB|ms|ns|µs)$/);
        expect(formatValue(row.compiled, row.unit)).toMatch(/(KB|ms|ns|µs)$/);
        expect(formatRatio(row.ratio, row.verb)).toContain(row.verb);
      }
    }

    expect(RESEARCH_PAPERS).toHaveLength(6);
    for (const paper of RESEARCH_PAPERS) {
      expect(paper.pdfUrl).toMatch(/^\/papers\/.*\.pdf$/);
      expect(paper.bibtex).toContain("@techreport");
    }

    expect(HERO_CHART_TABS).toHaveLength(4);
    const expectedIds = [...HERO_CHART_TABS[0]!.rows.map((r) => r.id)].sort();
    for (const tab of HERO_CHART_TABS) {
      expect([...tab.rows.map((r) => r.id)].sort()).toEqual(expectedIds);
      for (let i = 1; i < tab.rows.length; i++) {
        if (tab.higherIsBetter) {
          expect(tab.rows[i - 1]!.withAlloy).toBeLessThanOrEqual(tab.rows[i]!.withAlloy);
        } else {
          expect(tab.rows[i - 1]!.withoutAlloy).toBeLessThanOrEqual(tab.rows[i]!.withoutAlloy);
        }
      }
      expect(tab.ticks.length).toBeGreaterThanOrEqual(4);
      for (const row of tab.rows) {
        expect(row.withAlloy).toBeGreaterThan(0);
        expect(row.withoutAlloy).toBeGreaterThan(0);
        expect(Math.max(row.withAlloy, row.withoutAlloy)).toBeLessThanOrEqual(tab.axisMax);
        expect(row.ratio).toBeGreaterThan(0);
      }
    }

    expect(BUNDLER_ORDER).toEqual(["vite", "esbuild", "bun", "rolldown", "wrangler"]);
    for (const bundler of BUNDLER_ORDER) {
      expect(formatInstallCommand(bundler)).toBe(`bun add -D ${BUNDLER_META[bundler].pkg}`);
    }

    // Live target-workerd.json Hono+Zod E2E + JSG primitives stay synced
    const hz = RUNTIME_BENCHMARKS.honoZod;
    expect(hz.bundle).toHaveLength(2);
    expect(hz.latency.length).toBeGreaterThanOrEqual(8);
    for (const row of hz.bundle) {
      expect(row.compiled).toBeLessThan(row.native);
      expect(row.ratio).toBeGreaterThan(1);
    }
    for (const row of [...hz.memory, ...hz.latency]) {
      expect(row.compiled).toBeGreaterThan(0);
      expect(row.native).toBeGreaterThan(0);
    }
  });

  test("Color triangle mark ramps up speed while hovering and coasts down slowly on leave", () => {
    const verts = triangleVertices(OUTER_RADIUS, 0);
    expect(verts).toHaveLength(3);
    expect(verts[0][0]).toBeCloseTo(48, 5);
    expect(verts[0][1]).toBeLessThan(verts[1][1]);

    expect(entrance(0).eyeOpen).toBe(0);
    expect(entrance(SETTLED_MS)).toEqual(STILL);

    // Ramp up progressively while hovering (1s -> brisk, 3s -> circle-blur turbine speed)
    let st = INITIAL_SPIN;
    for (let i = 0; i < 60; i++) st = stepSpinPhysics(st, 1 / 60, true);
    const omega1s = st.omega;
    expect(omega1s).toBeGreaterThan(35);
    expect(omega1s).toBeLessThan(MAX_OMEGA);

    for (let i = 0; i < 120; i++) st = stepSpinPhysics(st, 1 / 60, true);
    expect(st.omega).toBeGreaterThan(80);
    expect(st.swirl).toBeGreaterThan(0.95);

    // After hover ends, coasts down slowly (still spinning fast after 1s, settles cleanly by 10s)
    const peakOmega = st.omega;
    for (let i = 0; i < 60; i++) st = stepSpinPhysics(st, 1 / 60, false);
    expect(st.omega).toBeLessThan(peakOmega);
    expect(st.omega).toBeGreaterThan(30);

    for (let i = 0; i < 600; i++) st = stepSpinPhysics(st, 1 / 60, false);
    expect(st.omega).toBe(0);
    expect(st.swirl).toBeLessThan(0.01);

    expect(blink(0)).toBe(0);
    expect(blink(BLINK_MS / 2)).toBeCloseTo(1, 5);
    expect(blink(BLINK_MS)).toBeCloseTo(0, 5);

    // Idle twirl rocks smoothly and settles to 0; idle spin completes a full 2π revolution
    const twirlMid = sampleIdleMove("twirl", IDLE_MOVE_DURATION_MS.twirl * 0.2, 1);
    const twirlEnd = sampleIdleMove("twirl", IDLE_MOVE_DURATION_MS.twirl, 1);
    expect(Math.abs(twirlMid.angleDelta)).toBeGreaterThan(0.1);
    expect(twirlEnd.angleDelta).toBe(0);

    const spinHalf = sampleIdleMove("spin", IDLE_MOVE_DURATION_MS.spin * 0.5, 1);
    expect(spinHalf.angleDelta).toBeCloseTo(Math.PI, 4);
    expect(spinHalf.happyBoost).toBeGreaterThan(0.5);
  });

  test("Playground examples and browser expression evaluator work across all bundled libraries", async () => {
    expect(PLAYGROUND_EXAMPLES.length).toBeGreaterThanOrEqual(8);
    const ids = new Set(PLAYGROUND_EXAMPLES.map((e) => e.id));
    expect(ids.size).toBe(PLAYGROUND_EXAMPLES.length);

    const probeSource = `
      import { z } from "zod";
      import * as v from "valibot";
      import { Schema } from "effect";
      import { comptime } from "@alloykit/ts";
      const zS = z.object({ a: z.string() });
      const vS = v.object({ b: v.number() });
      const eS = Schema.Struct({ c: Schema.String });
      const ct = comptime(() => [1, 2, 3].map((x) => x * 10));
    `;
    const sf = ts.createSourceFile("/playground/probe.ts", probeSource, ts.ScriptTarget.ES2022, true);
    const vars: Record<string, ts.Expression> = {};
    for (const stmt of sf.statements) {
      if (ts.isVariableStatement(stmt)) {
        for (const d of stmt.declarationList.declarations) {
          if (ts.isIdentifier(d.name) && d.initializer) {
            vars[d.name.text] = d.initializer;
          }
        }
      }
    }

    const zVal = await evaluateExpressionSlice(sf, probeSource, "/playground/probe.ts", vars.zS!);
    expect(typeof (zVal as { safeParse?: unknown })?.safeParse).toBe("function");

    const vVal = await evaluateExpressionSlice(sf, probeSource, "/playground/probe.ts", vars.vS!);
    expect((vVal as { type?: unknown })?.type).toBe("object");

    const eVal = await evaluateExpressionSlice(sf, probeSource, "/playground/probe.ts", vars.eS!);
    expect(eVal).toBeTruthy();

    const ctVal = await evaluateExpressionSlice(sf, probeSource, "/playground/probe.ts", vars.ct!);
    expect(ctVal).toEqual([10, 20, 30]);
  });

  test("serves /changelog, /changelog/v0.1, canonical 301 redirects, 404, and 405", async () => {
    const env = {
      ASSETS: {
        fetch: async () => new Response("asset-fallback", { status: 200 }),
      },
    };

    const idxRes = await app.fetch(new Request("https://alloykit.leostera.dev/changelog"), env);
    expect(idxRes.status).toBe(200);
    expect(idxRes.headers.get("content-type")).toContain("text/html");
    const idxHtml = await idxRes.text();
    expect(idxHtml).toContain("Changelog — AlloyKit");
    expect(idxHtml).toContain("/changelog/v0.1");
    expect(idxHtml).toContain("v0.1.0");

    const postRes = await app.fetch(new Request("https://alloykit.leostera.dev/changelog/v0.1"), env);
    expect(postRes.status).toBe(200);
    const postHtml = await postRes.text();
    expect(postHtml).toContain("Keep the library. Delete the runtime.");
    expect(postHtml).toContain("@alloykit/comptime");
    expect(postHtml).toContain("[@tail_mod_cons]");
    expect(postHtml).toContain("Source Map V3");
    expect(postHtml).toContain("Zero Lean or Spock dependency in your builds");
    expect(postHtml).toContain("196 proved theorems");
    expect(postHtml).toContain("304 / 304 passing");
    expect(postHtml).toContain("@alloykit/alloyc");
    expect(postHtml).toContain("23 Cargo crates");
    expect(postHtml).toContain("17,974 / 17,974 passing");
    expect(postHtml).not.toContain("**");

    // Canonical 301 redirects
    for (const [from, to] of [
      ["/changelog/", "/changelog"],
      ["/changelog/v0.1/", "/changelog/v0.1"],
      ["/changelog/v0.1.0", "/changelog/v0.1"],
      ["/changelog/0.1", "/changelog/v0.1"],
      ["/changelog/0.1.0", "/changelog/v0.1"],
    ]) {
      const r = await app.fetch(new Request(`https://alloykit.leostera.dev${from}`), env);
      expect(r.status).toBe(301);
      expect(r.headers.get("location")).toBe(to);
    }

    // 404 for unknown release slug
    const nf = await app.fetch(new Request("https://alloykit.leostera.dev/changelog/v9.9"), env);
    expect(nf.status).toBe(404);
    expect(await nf.text()).toContain("Release not found");

    // 405 for non-GET/HEAD
    const badMethod = await app.fetch(
      new Request("https://alloykit.leostera.dev/changelog", { method: "POST" }),
      env,
    );
    expect(badMethod.status).toBe(405);
    expect(badMethod.headers.get("allow")).toBe("GET, HEAD");
  });
});
