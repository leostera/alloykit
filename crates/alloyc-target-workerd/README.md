# `alloyc-target-workerd`

Cloudflare Workers (`cloudflare-workerd-v8`) target lowering hooks, runtime constraints, and benchmarks.

## Boundaries (Enforced by `semguard`)
- Depends only on `alloyc-air` and `alloyc-codegen-js`.
- Zero framework-specific code (no Hono/Zod/tRPC/XState/Drizzle/Effect).
