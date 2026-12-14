import { useEffect, useState, type MouseEvent, type ReactNode } from "react";

interface TransformationTimelineProps {
  onCopy?: (code: string, label: string) => void;
  onOpenPlayground: (e: MouseEvent<HTMLAnchorElement>) => void;
  onOpenBenchmarks?: (e: MouseEvent<HTMLAnchorElement>) => void;
}

const TREEMAP_STAGES = [
  { total: "99.5 KB", badge: null, appSize: "5.9 KB", appName: "app.ts" },
  { total: "53.7 KB", badge: "−46%", appSize: "5.9 KB", appName: "app.ts" },
  { total: "19.8 KB", badge: "−80%", appSize: "5.9 KB", appName: "app.ts" },
  { total: "5.04 KB", badge: "−94.9%", appSize: "5.04 KB", appName: "app.ts (compiled)" },
] as const;

/** Step 1: Animated bundle-analyzer treemap that erases frameworks and shrinks down to app.ts */
function VisualBundledInput() {
  const [stage, setStage] = useState(0);
  const [paused, setPaused] = useState(false);

  useEffect(() => {
    if (
      paused ||
      typeof window === "undefined" ||
      window.matchMedia("(prefers-reduced-motion: reduce)").matches
    ) {
      return;
    }
    const delays = [2000, 1200, 1200, 2800];
    const id = window.setTimeout(() => {
      setStage((s) => (s + 1) % TREEMAP_STAGES.length);
    }, delays[stage]);
    return () => window.clearTimeout(id);
  }, [stage, paused]);

  const cur = TREEMAP_STAGES[stage]!;
  const zodGone = stage >= 1;
  const honoGone = stage >= 2;
  const glueGone = stage >= 3;
  const shrunk = stage >= 3;

  return (
    <div
      className="guide-art art-treemap"
      aria-label="Animated bundle size explorer: zod, hono, and middleware shrink away leaving only compiled app.ts"
      onMouseEnter={() => setPaused(true)}
      onMouseLeave={() => setPaused(false)}
      onClick={() => setStage((s) => (s + 1) % TREEMAP_STAGES.length)}
      title="Click to step through bundle shrinking"
    >
      <div className={`bexp-window is-stage-${stage}`}>
        <div className="bexp-head">
          <div className="bexp-dots" aria-hidden="true">
            <span />
            <span />
            <span />
          </div>
          <span className="bexp-title">dist/worker.js</span>
          <span className={`bexp-total${shrunk ? " is-win" : ""}`}>
            {cur.total}
            {cur.badge && <em className="bexp-badge">{cur.badge}</em>}
          </span>
        </div>

        <div className={`bexp-map is-stage-${stage}`}>
          {/* Left 46%: node_modules/zod */}
          <div
            className={`bexp-group is-zod${zodGone ? " is-erased" : ""}`}
            style={{ flex: zodGone ? 0.0001 : 46 }}
            aria-hidden={zodGone}
          >
            <div className="bexp-group-head">
              <span>node_modules/zod</span>
              <span>45.8 KB</span>
            </div>
            <div className="bexp-sub-col">
              <div className="bexp-tile is-zod-tile" style={{ flex: 53 }}>
                <strong>classic/schemas.js</strong>
                <span>24.2 KB</span>
              </div>
              <div className="bexp-sub-row" style={{ flex: 47 }}>
                <div className="bexp-tile is-zod-tile" style={{ flex: 54 }}>
                  <strong>checks.js</strong>
                  <span>11.4 KB</span>
                </div>
                <div className="bexp-sub-col" style={{ flex: 46 }}>
                  <div className="bexp-tile is-zod-tile" style={{ flex: 65 }}>
                    <strong>errors.js</strong>
                    <span>6.8 KB</span>
                  </div>
                  <div className="bexp-tile is-zod-tile" style={{ flex: 35 }}>
                    <strong>util.js</strong>
                  </div>
                </div>
              </div>
            </div>
          </div>

          {/* Right 54%: hono (34%) over glue (14%) + your app (6%) */}
          <div
            className={`bexp-right-col${honoGone ? " is-hono-gone" : ""}`}
            style={{ flex: zodGone ? 100 : 54 }}
          >
            <div
              className={`bexp-group is-hono${honoGone ? " is-erased" : ""}`}
              style={{ flex: honoGone ? 0.0001 : 63 }}
              aria-hidden={honoGone}
            >
              <div className="bexp-group-head">
                <span>node_modules/hono</span>
                <span>33.9 KB</span>
              </div>
              <div className="bexp-sub-row">
                <div className="bexp-tile is-hono-tile" style={{ flex: 52 }}>
                  <strong>reg-exp-router.js</strong>
                  <span>16.8 KB</span>
                </div>
                <div className="bexp-sub-col" style={{ flex: 48 }}>
                  <div className="bexp-tile is-hono-tile" style={{ flex: 58 }}>
                    <strong>hono-base.js</strong>
                    <span>10.2 KB</span>
                  </div>
                  <div className="bexp-tile is-hono-tile" style={{ flex: 42 }}>
                    <strong>context.js</strong>
                    <span>6.9 KB</span>
                  </div>
                </div>
              </div>
            </div>

            <div
              className={`bexp-bottom-row${glueGone ? " is-glue-gone" : ""}`}
              style={{ flex: honoGone ? 100 : 37 }}
            >
              <div
                className={`bexp-group is-glue${glueGone ? " is-erased" : ""}`}
                style={{ flex: glueGone ? 0.0001 : 68 }}
                aria-hidden={glueGone}
              >
                <div className="bexp-group-head">
                  <span>middleware</span>
                  <span>13.9 KB</span>
                </div>
                <div className="bexp-sub-row">
                  <div className="bexp-tile is-glue-tile" style={{ flex: 60 }}>
                    <strong>zod-validator</strong>
                    <span>8.4 KB</span>
                  </div>
                  <div className="bexp-tile is-glue-tile" style={{ flex: 40 }}>
                    <strong>cors</strong>
                    <span>5.5 KB</span>
                  </div>
                </div>
              </div>

              <div
                className={`bexp-group is-app${shrunk ? " is-solo" : ""}`}
                style={{ flex: glueGone ? 100 : 32 }}
              >
                <div className="bexp-group-head">
                  <span>src/</span>
                </div>
                <div className="bexp-tile is-app-tile" style={{ flex: 1 }}>
                  <strong>{cur.appName}</strong>
                  <span>{cur.appSize}</span>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

/** Step 2: Floating angled provenance & AIR pills */
function VisualProvenanceAir() {
  return (
    <div className="guide-art art-float" aria-label="Oxc parses the bundle and tags statements by package">
      <div className="float-scene">
        <span className="float-caption">oxc parsed 99.5 KB in 1.9 ms · Source Map V3 loaded</span>

        <div className="float-row">
          <div className="float-card is-neutral">
            <code>prov: hono (840 stmts)</code>
          </div>
          <div className="float-card is-accent">
            <code>AIR: HonoApp(2 routes) ⋈ ZodObject</code>
          </div>
        </div>

        <div className="float-row is-offset">
          <div className="float-card is-neutral">
            <code>prov: zod (2,140 stmts)</code>
          </div>
          <div className="float-card is-teal">
            <code>0 dynamic escapes · safe to erase</code>
          </div>
        </div>
      </div>
    </div>
  );
}

interface MorphLine {
  readonly id: string;
  readonly phases: readonly ("show" | "striking" | "new" | "gone")[];
  readonly content: ReactNode;
}

const FUSION_PHASE_LABELS = [
  { tag: "Before · Hono + Zod", meta: "2 runtimes" },
  { tag: "Pass 1 · Inline router", meta: "Hono eliminated" },
  { tag: "Pass 2 · Inline schema", meta: "Zod eliminated" },
  { tag: "After · Straight-line JS", meta: "0 eval · 0 runtime" },
] as const;

const FUSION_LINES: readonly MorphLine[] = [
  {
    id: "imp-hono",
    phases: ["show", "striking", "gone", "gone"],
    content: (
      <>
        <span className="sc-kw">import</span> {"{ Hono }"} <span className="sc-kw">from</span>{" "}
        <span className="sc-str">&quot;hono&quot;</span>;
      </>
    ),
  },
  {
    id: "imp-zod",
    phases: ["show", "show", "striking", "gone"],
    content: (
      <>
        <span className="sc-kw">import</span> {"{ z }"} <span className="sc-kw">from</span>{" "}
        <span className="sc-str">&quot;zod&quot;</span>;
      </>
    ),
  },
  {
    id: "schema-def",
    phases: ["show", "show", "striking", "gone"],
    content: (
      <>
        <span className="sc-kw">const</span> Order = z.object({"{ sku: z.string(), qty: z.number() }"});
      </>
    ),
  },
  {
    id: "hono-new",
    phases: ["show", "striking", "gone", "gone"],
    content: (
      <>
        <span className="sc-kw">const</span> app = <span className="sc-kw">new</span> Hono();
      </>
    ),
  },
  {
    id: "route-before",
    phases: ["show", "striking", "gone", "gone"],
    content: (
      <>
        app.post(<span className="sc-str">&quot;/orders&quot;</span>, zValidator(
        <span className="sc-str">&quot;json&quot;</span>, Order), (c) =&gt; {"{"}
      </>
    ),
  },
  {
    id: "route-after",
    phases: ["gone", "new", "show", "show"],
    content: (
      <>
        <span className="sc-kw">if</span> (m === <span className="sc-str">&quot;POST&quot;</span>{" "}
        &amp;&amp; p === <span className="sc-str">&quot;/orders&quot;</span>) {"{"}
      </>
    ),
  },
  {
    id: "body-before",
    phases: ["show", "show", "striking", "gone"],
    content: (
      <>
        {"  "}
        <span className="sc-kw">const</span> b = c.req.valid(
        <span className="sc-str">&quot;json&quot;</span>);
      </>
    ),
  },
  {
    id: "body-after",
    phases: ["gone", "gone", "new", "show"],
    content: (
      <>
        {"  "}
        <span className="sc-kw">const</span> b = <span className="sc-kw">await</span> req.json();
      </>
    ),
  },
  {
    id: "check-after",
    phases: ["gone", "gone", "new", "show"],
    content: (
      <>
        {"  "}
        <span className="sc-kw">if</span> (<span className="sc-kw">typeof</span> b?.sku !=={" "}
        <span className="sc-str">&quot;string&quot;</span> || !Number.isFinite(b?.qty)){" "}
        <span className="sc-kw">return</span> bad();
      </>
    ),
  },
  {
    id: "ret-before",
    phases: ["show", "striking", "gone", "gone"],
    content: (
      <>
        {"  "}
        <span className="sc-kw">return</span> c.json({"{ total: b.qty * 19 }"}, 201);
      </>
    ),
  },
  {
    id: "ret-after",
    phases: ["gone", "new", "show", "show"],
    content: (
      <>
        {"  "}
        <span className="sc-kw">return</span> Response.json({"{ total: b.qty * 19 }"},{" "}
        {"{ status: 201 }"});
      </>
    ),
  },
  {
    id: "close-before",
    phases: ["show", "striking", "gone", "gone"],
    content: <>{"});"}</>,
  },
  {
    id: "close-after",
    phases: ["gone", "new", "show", "show"],
    content: <>{"}"}</>,
  },
];

/** Step 3: Live line-by-line reorganizing animation eliminating Hono + Zod into straight-line JS */
function VisualFusion() {
  const [phase, setPhase] = useState(0);
  const [paused, setPaused] = useState(false);

  useEffect(() => {
    if (paused) return;
    if (
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-reduced-motion: reduce)").matches
    ) {
      setPhase(3);
      return;
    }
    const delay = phase === 0 ? 1800 : phase === 3 ? 2800 : 1450;
    const id = window.setTimeout(() => {
      setPhase((p) => (p + 1) % 4);
    }, delay);
    return () => window.clearTimeout(id);
  }, [phase, paused]);

  const meta = FUSION_PHASE_LABELS[phase] ?? FUSION_PHASE_LABELS[0];

  return (
    <div
      className="guide-art art-fusion"
      aria-label="Animated line-by-line transformation from Hono and Zod into straight-line JavaScript"
    >
      <div
        className="fusion-sheet"
        onMouseEnter={() => setPaused(true)}
        onMouseLeave={() => setPaused(false)}
        onClick={() => setPhase((p) => (p + 1) % 4)}
        title="Click to step · hover to pause"
      >
        <div className="fusion-sheet-top">
          <span className="sheet-tag">{meta.tag}</span>
          <div className="sheet-phase-dots" aria-hidden="true">
            {[0, 1, 2, 3].map((i) => (
              <span key={i} className={`sheet-dot${i === phase ? " is-on" : ""}`} />
            ))}
          </div>
          <span className="sheet-meta">{meta.meta}</span>
        </div>

        <div className="fusion-morph-body">
          {FUSION_LINES.map((line) => {
            const state = line.phases[phase] ?? "gone";
            return (
              <div key={line.id} className={`morph-line is-${state}`}>
                <code>{line.content}</code>
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
}

/** Step 4: Dual angled activity cards showing framework erasure + MIR passes */
function VisualErasureMir() {
  return (
    <div className="guide-art art-dual" aria-label="Dead framework code is erased and MIR passes optimize your code">
      <div className="dual-cards">
        <div className="dual-card is-top">
          <div className="dual-card-head">
            <span className="dual-badge is-del">Deleted</span>
            <span className="dual-title">Dead runtimes</span>
          </div>
          <ul className="dual-list">
            <li className="is-struck">
              <code>hono/dist/*</code>
              <span>-840 stmts</span>
            </li>
            <li className="is-struck">
              <code>zod/v4/*</code>
              <span>-2,140 stmts</span>
            </li>
            <li className="is-struck">
              <code>@hono/zod-validator</code>
              <span>100% gone</span>
            </li>
          </ul>
        </div>

        <div className="dual-card is-bottom">
          <div className="dual-card-head">
            <span className="dual-badge is-ok">Optimized</span>
            <span className="dual-title">Your code (MIR)</span>
          </div>
          <ul className="dual-list">
            <li>
              <code>deforest + inline</code>
              <span>0 temp arrays</span>
            </li>
            <li>
              <code>licm + const_fold</code>
              <span>hoisted Headers</span>
            </li>
            <li>
              <code>trmc + auto-free</code>
              <span>O(1) stack</span>
            </li>
          </ul>
        </div>
      </div>
    </div>
  );
}

/** Step 5: Final crisp output card with target triple & size drop */
function VisualFinalOutput() {
  return (
    <div className="guide-art art-final" aria-label="Final target-tuned bundle: 5.04 KB minified, 1.95 KB gzipped">
      <div className="final-card">
        <div className="final-card-head">
          <span className="final-file">dist/worker.js</span>
          <span className="final-triple">cloudflare-workerd-v8</span>
        </div>

        <div className="final-metrics">
          <div className="final-metric">
            <span className="final-metric-k">Minified</span>
            <span className="final-metric-v">
              <s>99.5 KB</s> → <strong>5.04 KB</strong>
            </span>
          </div>
          <div className="final-metric">
            <span className="final-metric-k">Gzipped</span>
            <span className="final-metric-v">
              <s>30.7 KB</s> → <strong>1.95 KB</strong>
            </span>
          </div>
          <div className="final-metric">
            <span className="final-metric-k">Source Map V3</span>
            <span className="final-metric-v is-teal">chained to original .ts</span>
          </div>
        </div>

        <div className="final-bar-wrap" aria-hidden="true">
          <div className="final-bar-before">
            <span>before · 99.5 KB</span>
          </div>
          <div className="final-bar-after">
            <span className="final-bar-fill" />
            <span className="final-bar-label">after · 5.04 KB (19.7× smaller)</span>
          </div>
        </div>
      </div>
    </div>
  );
}

export function TransformationTimeline({
  onOpenPlayground,
  onOpenBenchmarks,
}: TransformationTimelineProps) {
  return (
    <div className="guide-timeline">
      {/* Step 1: Copy left, Visual right */}
      <article className="guide-step">
        <div className="guide-copy">
          <h3>Keep your bundler and libraries</h3>
          <p>
            Vite, esbuild, Bun, Rolldown, or Wrangler builds your app as usual. Nothing changes in
            dev or test — your bundle simply carries the full framework runtimes alongside your own
            code.
          </p>
        </div>
        <VisualBundledInput />
      </article>

      {/* Step 2: Visual left, Copy right */}
      <article className="guide-step is-reversed">
        <VisualProvenanceAir />
        <div className="guide-copy">
          <h3>Tag provenance &amp; lift to AIR</h3>
          <p>
            <code>alloyc</code> parses the finished bundle in milliseconds using Oxc and Source Maps
            V3, attributing every statement to its package and lifting routers, schemas, queries,
            and effects into a shared Intermediate Representation.
          </p>
        </div>
      </article>

      {/* Step 3: Copy left, Visual right */}
      <article className="guide-step">
        <div className="guide-copy">
          <h3>Fuse frameworks into straight-line JS</h3>
          <p>
            Hono routes, Zod or Valibot validators, Effect pipelines, Drizzle queries, and XState
            machines compile directly into specialized, zero-<code>eval</code> JavaScript —
            verified against upstream test suites and Lean 4 proofs.
          </p>
          <a href="/play" className="guide-link" onClick={onOpenPlayground}>
            Try it in the playground →
          </a>
        </div>
        <VisualFusion />
      </article>

      {/* Step 4: Visual left, Copy right */}
      <article className="guide-step is-reversed">
        <VisualErasureMir />
        <div className="guide-copy">
          <h3>Delete the dead runtime</h3>
          <p>
            Once call sites are compiled, fixed-point liveness erases the unreferenced framework
            classes completely, then 14 generic MIR passes deforest arrays, fold constants, inline
            helpers, and reclaim buffers in your own code.
          </p>
        </div>
      </article>

      {/* Step 5: Copy left, Visual right */}
      <article className="guide-step">
        <div className="guide-copy">
          <h3>Emit target-tuned output</h3>
          <p>
            The final bundle is calibrated for your exact engine — V8 on <code>workerd</code> and
            Node, or JavaScriptCore on Bun — with chained Source Maps V3 so stack traces still
            point straight to your original TypeScript.
          </p>
          <a href="/benchmarks" className="guide-link" onClick={onOpenBenchmarks}>
            See all benchmarks →
          </a>
        </div>
        <VisualFinalOutput />
      </article>
    </div>
  );
}
