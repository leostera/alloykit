# `alloyc-adapter-drizzle`

Post-bundle **Drizzle ORM** AOT compiler adapter (`DrizzleAdapter`) for `alloyc`.

## Responsibilities
- **Bundled & unbundled discovery (`src/analyze.rs`):** Identifies Drizzle driver constructors (`drizzle`), table factories (`sqliteTable`, `pgTable`, `mysqlTable`), column builders, filter/order operators (`eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `like`, `notLike`, `ilike`, `notIlike`, `and`, `or`, `not`, `isNull`, `isNotNull`, `inArray`, `notInArray`, `between`, `notBetween`, `asc`, `desc`), and `sql` tags from both ESM imports and bundled JS AST fingerprints (resilient to bundler renaming and minification).
- **Static SQL partial evaluation (`src/ir.rs`):** Compiles static `select`/`selectDistinct`, `insert` (single & batch, `onConflictDoNothing`, dialect-specific default handling), `update` (`$onUpdate` guarded), and `delete` chains (with `innerJoin`/`leftJoin`/`rightJoin`/`fullJoin`, `where`, `orderBy`, `limit`, `offset`, `returning`) into constant parameterized SQL strings (`?` for SQLite/D1/MySQL, `$1..$N` for Postgres) with zero runtime SQL string interpolation.
- **Direct driver lowering & hydration (`src/codegen.rs`):** Emits minimal inline runtime helpers (per-DB `WeakMap` statement cache for sync SQLite, `.raw()` positional + object fallback for Cloudflare D1, Postgres and MySQL client adapters, null-preserving column codecs, outer-join all-null group collapsing, runtime `undefined` coercion for SQLite/D1 inserts, and `__proto__`-safe hydration).
- **Sound fallback & erasure (`src/lib.rs`):** Gracefully falls back on dynamic `sql`` fragments, dynamic `inArray`, conditional/escaping query builders, shadowed bindings, URL/complex `drizzle()` constructors, `$onUpdate` hooks, dynamic defaults, and duplicate Postgres/MySQL object-mode column names. Emits structured `Diagnostic`s and declares `drizzle-orm` erasure markers only when every Drizzle binding in the bundle is safely eliminated.

## Boundaries (Enforced by `semguard`)
- All Drizzle IR, AST analysis, and JS lowering lives strictly inside `crates/alloyc-adapter-drizzle/`.
- Must not depend on `alloyc-opt` in `[dependencies]`, `rquickjs`, or sibling adapters (`alloyc-adapter-hono`, `alloyc-adapter-schema`, etc.).
