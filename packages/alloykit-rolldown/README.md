# `@alloykit/rolldown`

Drop-in Rolldown post-bundle plugin for AlloyKit powered by native Rust `alloyc` — keep the library, delete the runtime.

Supports single-file and multi-chunk ESM output with cross-chunk provenance and chained ECMA-426 Source Maps V3.

## Install

```bash
npm install -D @alloykit/rolldown
```

## Usage

```ts
import { defineConfig } from "rolldown";
import { alloykitRolldown } from "@alloykit/rolldown";

export default defineConfig({
  input: "src/index.ts",
  plugins: [
    alloykitRolldown({
      target: "nodejs-node-v8", // optional
      optimize: "balanced",     // "size" | "balanced" | "speed"
    }),
  ],
});
```

## Links

- Website: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
