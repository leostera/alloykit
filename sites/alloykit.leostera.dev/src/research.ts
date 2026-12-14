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
      "The unified AlloyKit technical report presenting the 100% native Rust 2024 post-bundle compiler alloyc (23 Cargo crates shipping as @alloykit/alloyc CLI + N-API across 7 npm packages for Vite, esbuild, Bun, Rolldown, and Wrangler), 12 strictly isolated framework adapters (Effect, Schema [Zod/Valibot/ArkType/Yup], Hono [with route() sub-app aliases & inline mounts], Drizzle, XState, tRPC, React [including React 19 forwardRef/memo/...props SSR], Vue, provenance-gated Svelte, Solid, Angular, Next.js), and a 26-stage / 41-module optimizer with 4-engine LLVM-style CPU & memory TTI calibration across Cloudflare workerd (V8), Node.js v26 (V8), Deno 2.9 (V8), and Bun 1.4.5 (JSC). Verified by 13 Lean 4 modules (6,505 LOC, 223 proved theorems, 0 sorry), 73 Spock specs (313/313 models), 17,974/17,974 upstream frontend oracle tests, 141/141 local JS oracle suites, 170/170 release contract tests, and 0 semguard errors across 154 Datalog rules.",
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
      "Presents ML and multi-compiler optimization passes ported to plain TypeScript in alloyc-opt under exact ECMAScript semantics: sparse-safe stream deforestation (.flatMap() literal fusion, V8-gated .join(), new Array(n) prealloc, V8 KeysIndexed vs. JSC ForIn Object.entries), Flambda unboxing, OCaml 5 TRMC, Perceus/Grain static & dynamic ArrayBuffer reclamation, MoonBit contification, PureScript uncurrying/HOF hoisting, Gleam/V8 MapIntSwitch vs. JSC Native switch, Erlang bs_match charCodeAt/startsWith, Elixir Protocol.Consolidate devirt, Zig lexical specialization, bounded E-graph + Eclear, Region-SSA SCCP, and LLVM EarlyCSE + 4-engine TTI calibration. Verified across 145 zero-sorry Lean 4 theorems (223 repo-wide across 13 modules) and 73 dual-semantics Spock specs (313 models), delivering up to 25.8× on Cloudflare workerd V8, 24.7× on Node v26 V8, and 15.6× on Bun 1.4.5 JSC.",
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
      "Presents AlloyKit's Wave 4a and Wave 4b engine-calibrated memory-reduction AOT passes in alloyc-opt: closure context splitting (context_split), capture field projection (capture_project), universal dead async parameter trimming and dynamic try-guarded buffer reclamation (buffer_reclaim), target-calibrated substring and .subarray() anti-pinning (string_unpin), ConsString/JSRopeString loop-to-join lowering (string_build), V8-gated hidden-class delete-to-undefined (shape_opt), dual-strategy lazy rodata (JSC JSON.parse vs. V8 lazy_lit), stateless RegExp/string pooling (const_pool), and OptimizePreset::Size monotonicity. Cuts retained heap by 81.5%–89.7% on Node v26 (V8) and 89.2%–99.8% on Bun 1.4.5 (JSC), peak physical footprint by 54.5%–86.1% across Node and workerd, and CPU time by 1.40×–2.58× at 100% output parity, alongside 161 real-world chunks (Excalidraw & shadcn-admin) seven empirically disproven memory traps, and adversarial Lean 4.36.0 + Spock formal mechanization (Wave4MemoryAndAdapters.lean: 27 proved theorems + 6 non-vacuity witnesses, Audit #15 Spock: 9/9 models).",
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
