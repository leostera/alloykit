# `alloyc-cli`

Native CLI frontend (`alloyc`) over `alloyc-opt` and all enabled Rust adapters (`SchemaAdapter`, `HonoAdapter`).

## Usage
```bash
alloyc dist/index.mjs -o dist/index.opt.mjs --target cloudflare-workerd-v8 --sourcemap
```

## Boundaries
- Thin CLI wrapper: argument parsing, file I/O, target profile resolution, adapter registration, and stats reporting. Contains no optimization logic.
