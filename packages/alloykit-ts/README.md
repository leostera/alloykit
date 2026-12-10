# @alloykit/ts

Default plain-TypeScript partial evaluator and optimizer for AlloyKit (comptime, deforestation, const lattice, inlining).

Part of [AlloyKit](https://alloykit.leostera.dev) — keep the library, delete the runtime.

## Install

```bash
npm install -D @alloykit/ts
```

## Usage

```ts
import { comptime } from "@alloykit/ts";
const table = comptime(() => Array.from({ length: 16 }, (_, i) => i * i));
```

## Links

- Website & playground: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
