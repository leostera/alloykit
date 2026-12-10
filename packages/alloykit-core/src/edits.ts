/**
 * Non-overlapping source text edits with explicit invariant enforcement.
 */

export interface TextEdit {
  readonly start: number;
  readonly end: number;
  readonly replacement: string;
}

/**
 * Apply non-overlapping text edits to `source`.
 * Throws immediately if any edit has invalid bounds or overlaps another edit.
 */
export function applyTextEdits(source: string, edits: ReadonlyArray<TextEdit>): string {
  if (edits.length === 0) return source;

  const sorted = [...edits].sort((a, b) => a.start - b.start || a.end - b.end);

  for (let i = 0; i < sorted.length; i++) {
    const cur = sorted[i]!;
    if (cur.start < 0 || cur.end < cur.start || cur.end > source.length) {
      throw new Error(
        `[alloykit] Invalid TextEdit range [${cur.start}, ${cur.end}) for source of length ${source.length}`,
      );
    }
    if (i > 0) {
      const prev = sorted[i - 1]!;
      if (cur.start < prev.end) {
        throw new Error(
          `[alloykit] Overlapping TextEdits: [${prev.start}, ${prev.end}) and [${cur.start}, ${cur.end})`,
        );
      }
    }
  }

  let out = "";
  let cursor = 0;
  for (const edit of sorted) {
    out += source.slice(cursor, edit.start);
    out += edit.replacement;
    cursor = edit.end;
  }
  out += source.slice(cursor);
  return out;
}

/** Pick an identifier prefix that does not collide with any substring in `source`. */
export function pickSafePrefix(source: string, base = "__ak_"): string {
  let prefix = base;
  let n = 0;
  while (source.includes(prefix)) {
    n++;
    prefix = `${base}${n}_`;
  }
  return prefix;
}
