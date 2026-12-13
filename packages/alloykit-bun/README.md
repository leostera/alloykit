# `@alloykit/bun`

Drop-in `Bun.build` plugin for AlloyKit powered by in-process native Rust `alloyc` (N-API) — keep the library, delete the runtime.

Defaults to the `oven-bun-jsc` JavaScriptCore TTI profile with chained Source Maps V3.

## Install

```bash
bun add -D @alloykit/bun
```

## Usage

```ts
import { alloykitBun } from "@alloykit/bun";

await Bun.build({
  entrypoints: ["src/index.ts"],
  plugins: [
    alloykitBun({
      optimize: "balanced", // "size" | "balanced" | "speed"
    }),
  ],
});
```

## Links

- Website: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
