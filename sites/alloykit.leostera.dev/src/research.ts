export interface ResearchPaper {
  readonly id: string;
  readonly title: string;
  readonly date: string;
  readonly author: string;
  readonly company: string;
  readonly description: string;
  readonly pdfUrl: string;
  readonly bibtex: string;
}

export const RESEARCH_PAPERS: readonly ResearchPaper[] = [
  {
    id: "alloykit-technical-report",
    title: "AlloyKit: Capability-Guided Bundle-Time Staging for TypeScript",
    date: "December 2026",
    author: "Leandro Ostera",
    company: "Cloudflare",
    description:
      "The complete overview of AlloyKit: how a post-bundle compiler erases framework overhead across 12 popular TypeScript libraries and tunes output for Cloudflare workerd, Node, Bun, and browsers. Covers the compiler architecture, real-world benchmarks, and how every rewrite is verified safe.",
    pdfUrl: "/papers/alloykit-technical-report.pdf",
    bibtex: `@techreport{ostera2026alloykit,
  title       = {AlloyKit: Capability-Guided Bundle-Time Staging for TypeScript},
  author      = {Ostera, Leandro},
  institution = {Cloudflare},
  year        = {2026},
  month       = dec,
  url         = {https://alloykit.leostera.dev/papers/alloykit-technical-report.pdf}
}`,
  },
  {
    id: "capability-guided-effect-lowering",
    title: "Capability-Guided Bundle-Time Lowering of Algebraic Effects in TypeScript",
    date: "December 2026",
    author: "Leandro Ostera",
    company: "Cloudflare",
    description:
      "Shows how AlloyKit compiles unmodified Effect v4 programs into fast, straight-line JavaScript without shipping the Effect fiber runtime. Static analysis finds which features your code actually uses and compiles away the rest, cutting bundle size, memory, and latency by orders of magnitude.",
    pdfUrl: "/papers/capability-guided-effect-lowering.pdf",
    bibtex: `@techreport{ostera2026effectlowering,
  title       = {Capability-Guided Bundle-Time Lowering of Algebraic Effects in TypeScript},
  author      = {Ostera, Leandro},
  institution = {Cloudflare},
  year        = {2026},
  month       = dec,
  url         = {https://alloykit.leostera.dev/papers/capability-guided-effect-lowering.pdf}
}`,
  },
  {
    id: "zero-eval-schema-partial-evaluation",
    title: "Zero-eval Schema Partial Evaluation and Yieldability-Safe Pruning for CSP-Locked Edge Isolates",
    date: "December 2026",
    author: "Leandro Ostera",
    company: "Cloudflare",
    description:
      "Explains how AlloyKit compiles runtime schema validators into plain inline checks at build time without using eval or new Function. Keeps bundles strictly CSP-safe for edge Workers while making validation dramatically smaller and faster.",
    pdfUrl: "/papers/zero-eval-schema-partial-evaluation.pdf",
    bibtex: `@techreport{ostera2026zeroevalschema,
  title       = {Zero-eval Schema Partial Evaluation and Yieldability-Safe Pruning for CSP-Locked Edge Isolates},
  author      = {Ostera, Leandro},
  institution = {Cloudflare},
  year        = {2026},
  month       = dec,
  url         = {https://alloykit.leostera.dev/papers/zero-eval-schema-partial-evaluation.pdf}
}`,
  },
  {
    id: "cross-library-bundle-time-staging",
    title: "Cross-Library Bundle-Time Staging in TypeScript: Composing Effect, Schema, and HTTP-Router Partial Evaluators",
    date: "December 2026",
    author: "Leandro Ostera",
    company: "Cloudflare",
    description:
      "Demonstrates how separate library compilers compose across boundaries — fusing Hono routes, middleware, schemas, and Effect handlers into a single flat fetch function. Instead of keeping multiple runtimes alive just to talk to each other, AlloyKit erases all of them together.",
    pdfUrl: "/papers/cross-library-bundle-time-staging.pdf",
    bibtex: `@techreport{ostera2026crosslibrarystaging,
  title       = {Cross-Library Bundle-Time Staging in TypeScript: Composing Effect, Schema, and HTTP-Router Partial Evaluators},
  author      = {Ostera, Leandro},
  institution = {Cloudflare},
  year        = {2026},
  month       = dec,
  url         = {https://alloykit.leostera.dev/papers/cross-library-bundle-time-staging.pdf}
}`,
  },
  {
    id: "optimising-the-ml-out-of-typescript",
    title: "Optimising the ML out of TypeScript: Sound Deforestation, Flambda Unboxing, Tail Recursion Modulo Cons, and Region Reclamation under ECMAScript Semantics",
    date: "December 2026",
    author: "Leandro Ostera",
    company: "Cloudflare",
    description:
      "Adapts classic functional-language compiler passes — like array pipeline fusion, uncurrying, and tail-recursion lowering — to plain TypeScript while preserving every quirk of JavaScript semantics. Delivers big speedups on everyday code with zero changes to how you write it.",
    pdfUrl: "/papers/optimising-the-ml-out-of-typescript.pdf",
    bibtex: `@techreport{ostera2026optimisingmlts,
  title       = {Optimising the ML out of TypeScript: Sound Deforestation, Flambda Unboxing, Tail Recursion Modulo Cons, and Region Reclamation under ECMAScript Semantics},
  author      = {Ostera, Leandro},
  institution = {Cloudflare},
  year        = {2026},
  month       = dec,
  url         = {https://alloykit.leostera.dev/papers/optimising-the-ml-out-of-typescript.pdf}
}`,
  },
  {
    id: "memory-aware-js-aot-compilation",
    title: "Engine-Calibrated Memory-Reduction AOT Compilation for JavaScript Bundles",
    date: "December 2026",
    author: "Leandro Ostera",
    company: "Cloudflare",
    description:
      "Focuses on cutting live heap and memory footprint in JavaScript bundles, not just CPU time or file size. Shrinks closure captures, prevents string and buffer retention traps, and tunes memory optimizations specifically for V8 and JavaScriptCore.",
    pdfUrl: "/papers/memory-aware-js-aot-compilation.pdf",
    bibtex: `@techreport{ostera2026memory,
  title       = {Engine-Calibrated Memory-Reduction AOT Compilation for JavaScript Bundles},
  author      = {Ostera, Leandro},
  institution = {Cloudflare},
  year        = {2026},
  month       = dec,
  url         = {https://alloykit.leostera.dev/papers/memory-aware-js-aot-compilation.pdf}
}`,
  },
];
