# `alloyc-target-v8`

V8 (`nodejs-node-v8`, `google-chromium-v8`) target lowering hooks, hidden-class / IC tuning, and benchmarks.

## Boundaries (Enforced by `semguard`)
- Depends only on `alloyc-air` and `alloyc-codegen-js`.
- Zero framework-specific code.
