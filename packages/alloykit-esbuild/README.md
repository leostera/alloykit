# `@alloykit/esbuild`

Drop-in esbuild post-bundle plugin for AlloyKit powered by native Rust `alloyc` — keep the library, delete the runtime.

## Install

```bash
npm install -D @alloykit/esbuild
```

## Usage

```ts
import * as esbuild from "esbuild";
import { alloykit } from "@alloykit/esbuild";

await esbuild.build({
  entryPoints: ["src/index.ts"],
  bundle: true,
  outfile: "dist/index.js",
  sourcemap: "linked",
  plugins: [
    alloykit({
      target: "cloudflare-workerd-v8", // optional
      optimize: "balanced",            // "size" | "balanced" | "speed"
    }),
  ],
});
```

## Source maps

Set `sourcemap` on the esbuild build. The plugin chains the TypeScript positions through optimization and preserves esbuild’s delivery mode for both disk and in-memory builds.

| esbuild setting | JS output | Separate `.map` |
| --- | --- | --- |
| `"linked"` | Relative map URL | Yes |
| `"external"` | No URL | Yes |
| `"inline"` | Embedded map | No |
| `"both"` | Embedded map | Yes |

With `sourcemap: true`, esbuild chooses linked output for an output file and inline output for `write: false` without an output path. Set `alloykit({ sourcemap: false })` to use the input map during compilation and omit the optimized JS maps.

## Links

- Website: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
