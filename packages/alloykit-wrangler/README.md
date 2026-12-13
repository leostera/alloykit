# `@alloykit/wrangler`

Drop-in Cloudflare Wrangler custom-build wrapper for AlloyKit powered by native Rust `alloyc` — keep the library, delete the runtime.

Targets `cloudflare-workerd-v8` out of the box with JSG-aware lowering, zero `eval` / `new Function`, and chained Source Maps V3.

## Install

```bash
npm install -D @alloykit/wrangler
```

## Usage

Configure a custom build command in `wrangler.jsonc` (or `wrangler.toml`):

```jsonc
{
  "name": "my-worker",
  "main": "dist/worker.js",
  "build": {
    "command": "alloykit-wrangler"
  }
}
```

Pass `--optimize size|balanced|speed` or `--explain` to inspect compiled adapter sites and dead-library erasure.

## Links

- Website: https://alloykit.leostera.dev
- Source & docs: https://github.com/leostera/alloykit
- License: MIT
