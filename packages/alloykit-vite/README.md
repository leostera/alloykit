# @alloykit/vite

Drop-in Vite plugin for AlloyKit — keep the library, delete the runtime.

Part of [AlloyKit](https://alloykit.leostera.dev) — keep the library, delete the runtime.

## Install

```bash
npm install -D @alloykit/vite
```

## Usage

```ts
import { defineConfig } from "vite";
import { alloykit } from "@alloykit/vite";

export default defineConfig({
  plugins: [alloykit()],
});
```

## Links

- Website & playground: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
