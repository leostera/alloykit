/**
 * @alloykit/comptime — Zero-dependency Zig-style compile-time evaluation for TypeScript.
 *
 * When bundled with @alloykit/vite, @alloykit/esbuild, or @alloykit/bun,
 * `comptime(() => expr)` is evaluated once at bundle time, inlined as a static
 * literal (primitives, arrays, plain objects, Uint8Array, Map, Set, Date, RegExp),
 * and both the import and any dead helper code are pruned from your output bundle.
 *
 * Outside the bundler (plain `bun test`, `vitest`, `vite dev`), `comptime(fn)`
 * simply calls `fn()` directly with zero overhead.
 */
export function comptime<T>(fn: () => T): T {
  return fn();
}
