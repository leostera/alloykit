/**
 * @alloykit/ts — Zero-dependency runtime helper for AlloyKit's default TypeScript optimizer.
 * Safe to import in Cloudflare Workers, browsers, Bun, and Node with zero compiler overhead.
 */

/**
 * Evaluate a pure expression at bundle time via AlloyKit.
 * When executed without the AlloyKit bundler plugin (e.g. `vite dev` or plain tests),
 * seamlessly falls back to calling `fn()` at runtime.
 */
export function comptime<T>(fn: () => T): T {
  return fn();
}
