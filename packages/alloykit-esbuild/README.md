# `@alloykit/esbuild`

Drop-in esbuild post-bundle plugin for AlloyKit powered by native Rust `alloyc` — keep the library, delete the runtime.

## Install

```bash
npm install -D @alloykit/esbuild
```

## Usage

```ts
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

await esbuild.build({
  entryPoints: ["src/index.ts"],
  bundle: true,
  plugins: [
    alloykitEsbuild({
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
