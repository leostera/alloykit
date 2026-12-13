# `alloyc-adapter-hono`

Post-bundle **Hono v4/v5** framework adapter (`HonoAdapter`).

## Responsibilities
- Detects bundled `Hono` / `HonoBase` classes (with or without SourceMap V3 provenance), handles minified multi-declarator `var` declarations, comma-chained route registrations, and factory comma-returns directly in `transform` (zero `pre_normalize` full-bundle re-parse), and scalarizes `c.req` / `c.json` / `c.text` / `c.html` / `c.redirect` handlers (`scalarize.rs`).
- Compiles top-level and function-scoped route trees (including `createApp()` factories returning `Sentry.withSentry(opts, app)` or `instrument(app, opts)`), middleware chains, sub-routers (`app.route`), `hono/route` (`matchedRoutes`, `routePath`), `hono/factory` (`createFactory().createHandlers(...)`, `createMiddleware`, `createApp`), `@hono/{zod,standard,valibot}-validator` hooks, `hono-openapi` (`describeRoute` pure-metadata elision, `generateSpecs`/`openAPIRouteHandler` sound bailout), `onError`, and `notFound` into `crate::ir::HonoAppIr`, lowered directly via `crate::codegen::emit_hono_fetch`.
- Emits zero-Promise, zero-IIFE sync-first returns for scalarized routes, coalesced middleware `.push()` chains and module-hoisted readonly `__ak_hs` handler arrays, compile-time pre-serialized static JSON responses, target-parameterized `Response.json(...)` fast paths and hoisted O(1) static route jump tables via `alloyc-codegen-js`, module-hoisted compiled route `RegExp`s, and exact `c.req.routePath` tracking (`_lri`) across middleware unwinds and `app.onError`.
- Enforces fixpoint sub-router bailout via exact `mounted_arg_spans` whenever a sub-router is mounted into an uncompiled parent, emits Hono erasure markers and `erased_packages: ["hono"]` strictly when zero uncompiled Hono instances remain, and reports structured `Diagnostic`s (`hono.app.compiled`, `hono.subapp.inlined`, `hono.app.fallback`, `hono.partial.no_erasure`).

## Boundaries (Enforced by `semguard`)
- All Hono-specific IR, analysis, scalarization, and JS codegen live strictly inside this crate.
- Must not depend on `alloyc-opt`, `rquickjs`, or sibling adapters (`alloyc-adapter-schema`, etc.).
