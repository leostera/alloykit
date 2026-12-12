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
      "The unified AlloyKit technical report presenting the shared compiler kernel (@alloykit/core with .akx cross-module summaries and chained recoverable ECMA-426 Source Maps V3), standalone @alloykit/comptime, default plain-TypeScript optimizer (@alloykit/ts with Wave 7 + Flambda/TRMC/ReScript passes: self-TCO, OCaml [@tail_mod_cons], uncurrying, option-bag unboxing, flow narrowing, return-IIFE flattening, LICM, and cost presets), and six composable library staging adapters (@alloykit/effect, @alloykit/schema for Zod/Valibot/ArkType/Yup/Standard Schema v1 + Effect Schema.toStandardSchemaV1 + static JSON Schema folding, @alloykit/hono with validator fusion, @alloykit/drizzle, @alloykit/xstate, and @alloykit/trpc with .input()/.output() fusion) and the native Rust post-bundle compiler alloyc (17 Cargo crates shipping as @alloykit/alloyc CLI + N-API, 44.1× faster builds across Vite, esbuild, Bun, Rolldown, and Wrangler). Lean 4 (184 proved theorems + 16 counterexample witnesses, 0 sorry across 12 formal audits) and Spock (69/69 dual-semantics specs, 271/271 obs_equiv models verified in 0.19s) run strictly offline in AlloyKit's repo to prove compiler rewrite rules — user builds run only the prebuilt alloyc binary/N-API addon with zero Lean dependency — backed by 176/176 Rust workspace tests, 13/13 Rust oracle suites, 619/619 upstream Hono v5 tests, 0 semguard errors across 154 rules, KeystoneDB Worker (2.26× faster writes, -15.5% gzip), and 2,850+ Cloudflare Workflows workerd tests.",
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
      "Presents capability-guided bundle-time lowering in @alloykit/effect, a zero-eval compiler for unmodified Effect v4 programs. Using static inference over a five-component capability semilattice, fiber-free handlers lower to a zero-allocation three-channel ABI, lazy-stack errors, diamond-memoized Layer records, lexical LIFO scopes, and build-time Schema v4 validators — cutting workerd gzipped bundle size by 78.0× (1.57 KB), OS RSS by 359.1× (16 KB), and latency down to 33.5 ns (up to 225.3× faster).",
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
      "Details AlloyKit's build-time schema slicer, zero-eval Effect Schema v4 compiler, lazy-stack prototype-linked error ABI, and heritage-aware fixpoint pruner. Static rejectsUndefined check elision, single-allocation monomorphic object literals, and discriminated-union switch dispatch cut Cloudflare workerd schema rejection latency by 225.3× (65.6 ns) and typed error construction by 185.5× (87.6 ns), mechanized in Lean 4 (SchemaElision.lean, 0 sorry) and model-checked in Spock.",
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
      "Formulates AlloyKit's multi-adapter bundle-time staging architecture (@alloykit/core + library adapters) and evaluates full Hono ⋈ Effect ⋈ Schema cross-library fusion (@alloykit/hono + @alloykit/effect). Erases both hono@5.0.0 and effect@4.2.1 into a single flat Worker fetch handler — shrinking minified bundles by 74.2× (385.08 KB to 5.19 KB) and isolate OS RSS by 652.9× (6,529 KB to 10 KB), verified across 619/619 upstream Hono tests and 5 Lean 4 proof modules (0 sorry).",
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
      "Presents ML compiler optimization passes ported to plain TypeScript in @alloykit/ts under exact ECMAScript semantics: sparse-safe stream deforestation, Flambda worker-wrapper option-bag unboxing and flow-sensitive shape narrowing, ReScript uncurrying/TCO/enum folding, OCaml 5 array/int/object-spread TRMC ([@tail_mod_cons]), Perceus-inspired ArrayBuffer region reclamation, AIR Target Triples and ts:preAwaitDrop NLL, fuel-bounded pure evaluation and @alloykit/comptime, and chained recoverable ECMA-426 Source Maps V3. Verified across 57 zero-sorry Lean 4.36.0 theorems (1,712 LOC) and 25 dual-semantics Spock specs (92 models), delivering 1.59×–102.1× speedups on Cloudflare workerd V8 (+390 B gzipped) alongside a candid cost-model analysis.",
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
];
