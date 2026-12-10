# @alloykit/esbuild

Drop-in esbuild plugin for AlloyKit — keep the library, delete the runtime.

Part of [AlloyKit](https://alloykit.leostera.dev) — keep the library, delete the runtime.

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
  plugins: [alloykitEsbuild()],
});
```

## Links

- Website & playground: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
