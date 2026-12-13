# `@alloykit/vite`

Drop-in Vite plugin for AlloyKit powered by native Rust `alloyc` — keep the library, delete the runtime.

Compatible with Vite 6/7/8, Rollup/Rolldown chunk graphs, and `@cloudflare/vite-plugin`, with chained ECMA-426 Source Maps V3.

## Install

```bash
npm install -D @alloykit/vite
```

## Usage

```ts
import { defineConfig } from "vite";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [
    alloykit({
      target: "cloudflare-workerd-v8", // optional
      optimize: "balanced",            // "size" | "balanced" | "speed"
    }),
  ],
});
```

## Links

- Website: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
