# @alloykit/bun

Drop-in Bun.build plugin for AlloyKit — keep the library, delete the runtime.

Part of [AlloyKit](https://alloykit.leostera.dev) — keep the library, delete the runtime.

## Install

```bash
npm install -D @alloykit/bun
```

## Usage

```ts
import { alloykitBun } from "@alloykit/bun";

await Bun.build({
  entrypoints: ["src/index.ts"],
  plugins: [alloykitBun()],
});
```

## Links

- Website & playground: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
