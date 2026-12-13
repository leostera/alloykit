# `alloyc-adapter-schema`

Schema compiler adapter for `alloyc` that inspects static **Zod v3/v4**, **Valibot v1**, **ArkType v2**, **Yup v1**, and **Standard Schema v1 (`~standard`)** graphs at build time and emits zero-`eval`, monomorphic, V8/JSC-optimized validators directly into the bundle.

## Supported Libraries & Entry Points

- **Zod v3 & v4:**
  - `S.parse`, `S.safeParse`, `S.parseAsync`, `S.safeParseAsync`, `S.is`, `S["~standard"].validate`
  - `z.compile(S, opts?)` & Zod v4.5.4 `compile(schema, { strict: true })` wrapper detection with transitive escape pruning (preserves runtime schemas composed downstream via `.extend()`/`.omit()`/`.pick()`)
  - Static JSON Schema folding for `z.toJSONSchema(S, opts?)` and `S["~standard"].jsonSchema.input/output(...)` (inline literal `<= 2 KB`, fresh `JSON.parse(...)` `> 2 KB`)
  - Hono `@hono/zod-validator` (`zValidator`), `@hono/standard-validator` (`sValidator`), `@hono/valibot-validator` (`vValidator`), and 2-hop `hono-openapi` `validator(...)`
- **Valibot v1:**
  - Standalone `v.parse(S, x)`, `v.safeParse(S, x)`, `v.parseAsync(S, x)`, `v.safeParseAsync(S, x)`, `v.is(S, x)` (both namespace and direct/minified tree-shaken calls without SourceMap provenance; 2-arg calls rewritten directly to `S.<method>(x)` and inline `v.parse(v.object(...), x)` hoisted AOT)
  - Structured `PathItem[]` (`{ type, origin, key }`) issue paths (`undefined` at root), static custom error messages (clean fallback on dynamic message functions), and full multi-field object/array/tuple/record issue collection with zero allocation on the valid fast path
  - `v.strictObject`, `v.object`, `v.looseObject`, `v.objectWithRest`, `v.pipe`, `v.variant`, `v.union`, `v.intersect`, `v.tuple`, `v.tupleWithRest`, `v.record`, `v.optional`, `v.exactOptional`, `v.nullable`, `v.nullish`, `v.fallback`, `v.lazy`, `v.toNumber`/`v.toString`/`v.toBoolean`, `v.readonly`, `v.brand`/`v.flavor`
  - Pure closed `v.custom(fn)`, `v.check(fn)`, and `v.transform(fn)` verified by Oxc AST lexical-scope analysis (`closed_fn.rs`) and hoisted AOT
- **ArkType v2:**
  - Direct callable `T(x)` (returns output or `ArkErrors`-compatible `{ summary, count, throw() }`), `T.assert(x)`, `T.allows(x)`, and `T["~standard"]`
  - Strict (`"+": "reject"`), delete (`"+": "delete"`), and passthrough objects with full prototype, symbol, and non-enumerable own property descriptor preservation (zero prototype setter invocations)
  - Required/optional (`exactOptional`) keys, deterministic defaults, discriminated & general unions, tuples, arrays, regex/length/numeric constraints, and built-in string morphs (`string.trim`, `string.lower`, `string.upper`)
- **Yup v1:**
  - `S.validateSync(x)`, `S.isValidSync(x)`, `S.validate(x)`, `S.isValid(x)`, `S.cast(x)`, and `S["~standard"]`
  - Strict and non-strict coercion (`string`, `number`, `boolean`), `.noUnknown()`, `.required()`, `.optional()`, `.nullable()`, `.default(...)`, `.oneOf(...)`, `.notOneOf(...)`, `.trim()`/`.lowercase()`/`.uppercase()`, `.min()`/`.max()`/`.more()`/`.less()`/`.integer()`/`.length()`/`.email()`/`.url()`/`.uuid()`/`.matches()`
- **`@alloykit/schema` Macros:**
  - `compile(S)` -> `{ parse, safeParse, is, "~standard" }`
  - `compileJson(S)` -> `(json: string) => { ok: true, value } | { ok: false, path, message }`
  - `compileStringify(S)` -> schema-specialized JSON stringifier

## Architecture

- **`src/ir.rs`:** Canonical `SchemaIr` (ordered `StringStep` with optional custom messages, `Number` with exclusive/inclusive bounds & `multipleOf` & `finite`, `Boolean`, `Date`, `Null`, `Undefined`, `Never`, `Literal` including typed `SpecialLiteral` for `Infinity`/`-Infinity`, `Enum`, `NotOneOf`, `YupCoerce`, `Optional`, `ExactOptional`, `NonOptional`, `Nullable`, `Default`, `Prefault`, `Catch`, `Readonly`, `Array`, `Tuple` with `rest`, `Object` with `Strip`/`Strict`/`Passthrough`/`ArkDelete`/`catchall`/`preserve_descriptors`, `Record` with constrained keys, `Union` with O(1) `switch` `discriminator`, `Intersection` with Zod peer-key strict merging, `Pipe`, `CustomCheck`, `CustomTransform`, `Rec`/`RecRef`, `Any`).
- **`src/static_zod.rs`:** Pure-Rust Oxc AST fixpoint extractor (`StaticZodEnv`) across top-level and `__esm` bindings, combinators/spreads, `const` regexes/string arrays, identity `.transform`, and `Infinity`/`-Infinity` literals — resolves Zod v3/v4 schemas directly from the AST with **zero QuickJS startup**.
- **`src/static_valibot.rs`:** Pure-Rust Oxc AST fixpoint extractor for Valibot v1.6+ (namespace, direct tree-shaken, and minified structural fingerprinting without SourceMaps), preserving static custom messages and `Infinity`/`-Infinity` literals with **zero QuickJS startup**.
- **`src/closed_fn.rs`:** Pure-Rust Oxc AST lexical-scope verifier (`verify_closed_pure_fn`) for zero-capture synchronous JS functions used in `v.custom` / `v.check` / `v.transform` (rejects free non-builtin variables, `this`, `super`, `with`, `eval`, `Function`, `import()`, `import.meta`, `new.target`, `async`, and generators).
- **`src/codegen.rs`:** Zero-`eval` JS validator, JSON parser, Yup `.cast()`, specialized stringifier, and JSON Schema expression emitters.
- **`src/lib.rs`:** `SchemaAdapter` (`BundleAdapter` implementation) with declarator-level `BundleSliceIndex` splitting, external-import pre-filtering, thread-local pooled QuickJS sandbox fallback (pre-evaluated inspector with `__ak_make_literal` rejecting `NaN`/`BigInt`, `globalThis` isolation, 64 MB RAM / 1.5s file / 250ms per-item budgets), transitive fixed-point escape pruning, structured `Diagnostic::compiled` / `Diagnostic::fallback` reporting, and vendor-scoped erasure marker emission.

## Soundness Invariants

1. **Zero silent check dropping:** Unhandled `.refine()`, `.superRefine()`, `.transform()` (non-identity), `z.xor`, `z.codec`, `z.looseRecord`, dynamic `.when()`, or custom predicates/morphs emit `Diagnostic::fallback` and preserve the runtime schema intact.
2. **No partial library erasure:** Vendor erasure markers are withheld for any vendor that had at least one schema fall back or escape to uncompiled runtime code.
3. **Deterministic defaults/fallbacks only:** Function defaults and `v.fallback` / `.catch` thunks are verified via double invocation + Proxy side-effect traps before constant extraction; stateful/impure functions (e.g., `() => ++counter`) fall back cleanly.
4. **`exactOptional` parity:** Distinct from `.optional()` — accepts absent keys, rejects explicit `{ key: undefined }` and standalone `undefined`.
5. **Standard Schema v1 root path parity:** `~standard.validate` emits `path: undefined` at root and `PropertyKey[]` only for nested failures.
6. **Prototype-pollution safety:** `__proto__` keys are skipped in records/passthrough objects and defined safely via `Object.defineProperty` on declared fields.

## Boundaries (Enforced by `semguard`)
- Only crate permitted to depend on `rquickjs`.
- Must not depend on `alloyc-opt` or sibling adapters (`alloyc-adapter-hono`, etc.).
