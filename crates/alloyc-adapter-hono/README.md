# `alloyc-adapter-hono`

Post-bundle **Hono v5** framework adapter (`HonoAdapter`).

## Responsibilities
- Detects bundled `Hono` classes (with or without SourceMap V3 provenance), unfolds chained route registrations (`pre_normalize`), and scalarizes `c.req` / `c.json` / `c.text` / `c.html` / `c.redirect` handlers.
- Compiles route trees, middleware chains, sub-routers (`app.route`), `hono/route` (`matchedRoutes`, `routePath`), `@hono/{zod,standard,valibot}-validator` hooks, `onError`, `notFound`, and `{ fetch }` wrappers (`Sentry.withSentry`, `instrument`) into `alloyc_air::hono::HonoAppIr`, lowered via `alloyc-codegen-js`.
- Declares Hono erasure markers on `AdapterResult` so `alloyc-opt` remains framework-agnostic.

## Boundaries (Enforced by `semguard`)
- Must not depend on `alloyc-opt`, `rquickjs`, or sibling adapters (`alloyc-adapter-schema`, etc.).
