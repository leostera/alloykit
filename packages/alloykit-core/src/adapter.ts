/**
 * Unified staged-adapter contract for AlloyKit.
 * Every library adapter (@alloykit/effect, @alloykit/hono, @alloykit/ts, or user DSLs)
 * implements this narrow interface so bundler plugins compose them cleanly.
 */

export interface AlloyKitDiagnostic {
  readonly adapter: string;
  readonly filePath: string;
  readonly kind: "compiled" | "fallback" | "warning";
  readonly site: string;
  readonly reason?: string;
  readonly code?: string;
  readonly line?: number;
  readonly col?: number;
  readonly spanStart?: number;
  readonly spanEnd?: number;
}

export interface AlloyKitAdapterContext {
  readonly onUnsupported?: "fallback" | "warn" | "error";
  readonly onDiagnostic?: (diag: AlloyKitDiagnostic) => void;
}

export interface AlloyKitAdapter {
  readonly name: string;
  transform(
    source: string,
    filePath: string,
    ctx: AlloyKitAdapterContext,
  ): Promise<string | null> | string | null;
}

/** Run an ordered pipeline of AlloyKit adapters over a single module. */
export async function runAlloyKitAdapters(
  source: string,
  filePath: string,
  adapters: ReadonlyArray<AlloyKitAdapter>,
  ctx: AlloyKitAdapterContext = {},
): Promise<string | null> {
  let current = source;
  let changed = false;
  for (const adapter of adapters) {
    const next = await adapter.transform(current, filePath, ctx);
    if (next !== null && next !== current) {
      current = next;
      changed = true;
    }
  }
  return changed ? current : null;
}
