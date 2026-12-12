# `alloyc-codegen-js`

Dedicated **AIR + `TargetProfile` -> JavaScript** code generator.

## Responsibilities
- `emit_hono_fetch`: Lowers `alloyc_air::hono::HonoAppIr` and `TargetProfile` into zero-overhead, monomorphic dispatch functions and minimal on-demand inline context/middleware/validator runtimes.
- `emit_zod_parser` / `emit_valibot_parser`: Lowers `alloyc_air::schema::SchemaIr` into monomorphic validation closures with Standard Schema v1 (`~standard`) and Zod/Valibot parity.

## Boundaries (Enforced by `semguard`)
- Depends **only** on `alloyc-air` (and `serde_json` for literal escaping).
- Must not depend on `oxc_*`, `rquickjs`, `alloyc-adapter*`, or `alloyc-opt`.
