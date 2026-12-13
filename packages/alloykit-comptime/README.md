# `@alloykit/comptime`

Zig-style compile-time evaluation for TypeScript.

```ts
import { comptime } from "@alloykit/comptime";

const LOOKUP = comptime(() =>
  Object.fromEntries(Array.from({ length: 26 }, (_, i) => [String.fromCharCode(97 + i), i]))
);

const BUILD_BYTES = comptime(() => new TextEncoder().encode("alloykit-v1"));
```

When bundled with `@alloykit/vite`, `@alloykit/esbuild`, `@alloykit/bun`, `@alloykit/rolldown`, `@alloykit/wrangler`, or `@alloykit/alloyc`:

- Evaluates the thunk once at bundle time via `alloyc-opt`'s bounded `fuel_eval` pass and inlines the serialized JS literal.
- Supports primitives, plain objects, arrays, `Uint8Array`, `Map`, `Set`, `Date`, and `RegExp`.
- Prunes the `@alloykit/comptime` import and any helper functions used only inside `comptime(...)`.
- Zero dependencies — in dev mode or plain tests without the plugin, `comptime(fn)` simply calls `fn()`.

## Setup

```bash
npm install @alloykit/comptime
npm install -D @alloykit/vite # or @alloykit/esbuild, @alloykit/bun, @alloykit/rolldown, @alloykit/wrangler
```

```ts
// vite.config.ts
import { defineConfig } from "vite";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [alloykit()],
});
```

See [alloykit.leostera.dev](https://alloykit.leostera.dev) for full docs.
