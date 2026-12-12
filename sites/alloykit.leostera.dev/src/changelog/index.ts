/**
 * Route dispatcher for `/changelog` and `/changelog/:slug` (e.g. `/changelog/v0.1`).
 *
 * Adding a future release (e.g. v0.2):
 *   1. Add `src/changelog/posts/v0.2.ts`.
 *   2. Prepend it to `RELEASES` below.
 * Index cards, `/changelog/v0.2`, `/changelog/v0.2.0` -> 301, and prev/next pagination
 * are all derived automatically.
 */
import { V0_1 } from "./posts/v0.1.ts";
import { changelogIndex, changelogNotFound, changelogPost } from "./render.ts";
import type { ReleasePost } from "./types.ts";

export const RELEASES: readonly ReleasePost[] = [V0_1];

export interface ChangelogPage {
  readonly status: number;
  readonly html?: string;
  readonly redirect?: string;
}

export function resolveChangelog(pathname: string): ChangelogPage | null {
  if (pathname === "/changelog") {
    return { status: 200, html: changelogIndex(RELEASES) };
  }
  if (pathname === "/changelog/") {
    return { status: 301, redirect: "/changelog" };
  }
  if (!pathname.startsWith("/changelog/")) {
    return null;
  }
  const rest = pathname.slice("/changelog/".length);
  if (rest.endsWith("/") && rest.length > 1) {
    return { status: 301, redirect: `/changelog/${rest.slice(0, -1)}` };
  }
  const idx = RELEASES.findIndex((r) => r.slug === rest);
  if (idx !== -1) {
    const post = RELEASES[idx]!;
    const newer = idx > 0 ? RELEASES[idx - 1] : undefined;
    const older = idx + 1 < RELEASES.length ? RELEASES[idx + 1] : undefined;
    return { status: 200, html: changelogPost(post, older, newer) };
  }
  // Canonicalize tag/version aliases like /changelog/v0.1.0 or /changelog/0.1 -> /changelog/v0.1.
  const normalized = rest.replace(/^v/, "").replace(/\.0$/, "");
  const alias = RELEASES.find((r) => r.slug === `v${normalized}`);
  if (alias) {
    return { status: 301, redirect: `/changelog/${alias.slug}` };
  }
  return { status: 404, html: changelogNotFound(pathname) };
}
