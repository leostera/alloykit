/**
 * Zero-dependency Source Map V3 (ECMA-426) generator, composer, lookup, and
 * lossless original-source recovery for AlloyKit's staged AOT compiler pipeline.
 *
 * Every AlloyKit compiled bundle can emit a standard `.js.map` file mapping
 * compiled lines & columns back to the original TypeScript source AND embedding
 * `sourcesContent` so the original source is 100% recoverable from the map.
 */

import type { TextEdit } from "./edits.js";

export interface SourceMapV3 {
  readonly version: 3;
  readonly file?: string;
  readonly sourceRoot?: string;
  readonly sources: ReadonlyArray<string>;
  readonly sourcesContent: ReadonlyArray<string | null>;
  readonly names: ReadonlyArray<string>;
  readonly mappings: string;
}

export interface DecodedSegment {
  readonly genCol: number;
  readonly sourceIdx: number;
  readonly origLine: number; // 0-based
  readonly origCol: number; // 0-based
  readonly nameIdx?: number;
}

export interface OriginalPosition {
  readonly source: string;
  readonly line: number; // 1-based (standard SourceMap consumer convention)
  readonly column: number; // 0-based
  readonly name?: string;
}

const BASE64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const BASE64_LOOKUP = new Int8Array(128).fill(-1);
for (let i = 0; i < BASE64_CHARS.length; i++) {
  BASE64_LOOKUP[BASE64_CHARS.charCodeAt(i)] = i;
}

export function encodeVlq(value: number): string {
  let vlq = value < 0 ? ((-value) << 1) + 1 : value << 1;
  let out = "";
  do {
    let digit = vlq & 0x1f;
    vlq >>>= 5;
    if (vlq > 0) digit |= 0x20;
    out += BASE64_CHARS[digit]!;
  } while (vlq > 0);
  return out;
}

function decodeVlqAt(str: string, pos: number): { readonly value: number; readonly nextPos: number } {
  let result = 0;
  let shift = 0;
  let i = pos;
  while (i < str.length) {
    const code = str.charCodeAt(i++);
    const digit = code < 128 ? BASE64_LOOKUP[code]! : -1;
    if (digit < 0) break;
    result += (digit & 0x1f) << shift;
    shift += 5;
    if ((digit & 0x20) === 0) break;
  }
  const neg = (result & 1) === 1;
  const val = result >>> 1;
  return { value: neg ? -val : val, nextPos: i };
}

/** Encode a line-indexed array of segments into a standard Source Map V3 `mappings` string. */
export function encodeMappings(lines: ReadonlyArray<ReadonlyArray<DecodedSegment>>): string {
  let prevSource = 0;
  let prevOrigLine = 0;
  let prevOrigCol = 0;
  let prevName = 0;
  const encodedLines: string[] = [];

  for (const segs of lines) {
    let prevGenCol = 0;
    const parts: string[] = [];
    for (const seg of segs) {
      let chunk =
        encodeVlq(seg.genCol - prevGenCol) +
        encodeVlq(seg.sourceIdx - prevSource) +
        encodeVlq(seg.origLine - prevOrigLine) +
        encodeVlq(seg.origCol - prevOrigCol);
      prevGenCol = seg.genCol;
      prevSource = seg.sourceIdx;
      prevOrigLine = seg.origLine;
      prevOrigCol = seg.origCol;
      if (seg.nameIdx !== undefined) {
        chunk += encodeVlq(seg.nameIdx - prevName);
        prevName = seg.nameIdx;
      }
      parts.push(chunk);
    }
    encodedLines.push(parts.join(","));
  }
  return encodedLines.join(";");
}

/** Decode a Source Map V3 `mappings` string into 0-based line arrays of segments. */
export function decodeSourceMapMappings(mappings: string): DecodedSegment[][] {
  const lines: DecodedSegment[][] = [];
  let prevSource = 0;
  let prevOrigLine = 0;
  let prevOrigCol = 0;
  let prevName = 0;

  for (const lineStr of mappings.split(";")) {
    const segs: DecodedSegment[] = [];
    let prevGenCol = 0;
    if (lineStr.length > 0) {
      let pos = 0;
      while (pos < lineStr.length) {
        const g = decodeVlqAt(lineStr, pos);
        pos = g.nextPos;
        const genCol = prevGenCol + g.value;
        prevGenCol = genCol;

        if (pos >= lineStr.length || lineStr[pos] === ",") {
          if (lineStr[pos] === ",") pos++;
          continue;
        }
        const s = decodeVlqAt(lineStr, pos);
        pos = s.nextPos;
        const sourceIdx = prevSource + s.value;
        prevSource = sourceIdx;

        const ol = decodeVlqAt(lineStr, pos);
        pos = ol.nextPos;
        const origLine = prevOrigLine + ol.value;
        prevOrigLine = origLine;

        const oc = decodeVlqAt(lineStr, pos);
        pos = oc.nextPos;
        const origCol = prevOrigCol + oc.value;
        prevOrigCol = origCol;

        let nameIdx: number | undefined;
        if (pos < lineStr.length && lineStr[pos] !== ",") {
          const n = decodeVlqAt(lineStr, pos);
          pos = n.nextPos;
          nameIdx = prevName + n.value;
          prevName = nameIdx;
        }
        if (lineStr[pos] === ",") pos++;
        segs.push(nameIdx !== undefined ? { genCol, sourceIdx, origLine, origCol, nameIdx } : { genCol, sourceIdx, origLine, origCol });
      }
    }
    lines.push(segs);
  }
  return lines;
}

/** Precompute line-start offsets for O(log L) offset -> (line, col) conversion. */
class LineIndex {
  private readonly starts: number[];

  constructor(text: string) {
    const starts = [0];
    for (let i = 0; i < text.length; i++) {
      if (text.charCodeAt(i) === 10) starts.push(i + 1);
    }
    this.starts = starts;
  }

  locate(offset: number): { readonly line: number; readonly col: number } {
    let lo = 0;
    let hi = this.starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >>> 1;
      if (this.starts[mid]! <= offset) lo = mid;
      else hi = mid - 1;
    }
    return { line: lo, col: offset - this.starts[lo]! };
  }
}

function addSeg(lines: DecodedSegment[][], genLine: number, genCol: number, origLine: number, origCol: number): void {
  while (lines.length <= genLine) lines.push([]);
  const row = lines[genLine]!;
  // Avoid duplicate mapping at the exact same generated column
  const last = row[row.length - 1];
  if (last && last.genCol === genCol) {
    row[row.length - 1] = { genCol, sourceIdx: 0, origLine, origCol };
  } else {
    row.push({ genCol, sourceIdx: 0, origLine, origCol });
  }
}

/**
 * Generate an exact Source Map V3 from `source` and non-overlapping `edits`.
 * Unchanged spans map line-by-line & column-by-column 1:1; replaced spans map
 * every emitted line back to the exact original `(line, col)` of `[edit.start, edit.end)`.
 */
export function generateSourceMapFromEdits(
  source: string,
  edits: ReadonlyArray<TextEdit>,
  filePath: string,
): SourceMapV3 {
  const sorted = [...edits].sort((a, b) => a.start - b.start || a.end - b.end);
  const srcIdx = new LineIndex(source);
  const lines: DecodedSegment[][] = [];

  let genLine = 0;
  let genCol = 0;
  let cursor = 0;

  const advanceUnchanged = (from: number, to: number): void => {
    if (to <= from) return;
    let pos = from;
    while (pos < to) {
      const orig = srcIdx.locate(pos);
      addSeg(lines, genLine, genCol, orig.line, orig.col);
      const nl = source.indexOf("\n", pos);
      if (nl === -1 || nl >= to) {
        genCol += to - pos;
        pos = to;
      } else {
        genLine++;
        genCol = 0;
        pos = nl + 1;
      }
    }
  };

  const advanceReplacement = (origOffset: number, repl: string): void => {
    if (repl.length === 0) return;
    const orig = srcIdx.locate(origOffset);
    let pos = 0;
    while (pos < repl.length) {
      addSeg(lines, genLine, genCol, orig.line, orig.col);
      const nl = repl.indexOf("\n", pos);
      if (nl === -1) {
        genCol += repl.length - pos;
        pos = repl.length;
      } else {
        genLine++;
        genCol = 0;
        pos = nl + 1;
      }
    }
  };

  for (const edit of sorted) {
    advanceUnchanged(cursor, edit.start);
    advanceReplacement(edit.start, edit.replacement);
    cursor = edit.end;
  }
  advanceUnchanged(cursor, source.length);

  return {
    version: 3,
    file: filePath,
    sources: [filePath],
    sourcesContent: [source],
    names: [],
    mappings: encodeMappings(lines),
  };
}

/**
 * Generate a line-aligned Source Map V3 between any two source strings `original -> compiled`
 * (used for library adapters that emit transformed strings directly without exposing raw edits).
 * Uses anchor matching on identical lines so unchanged lines map 1:1 and transformed blocks map
 * back to their exact enclosing original lines.
 */
export function generateSourceMapFromStrings(
  original: string,
  compiled: string,
  filePath: string,
): SourceMapV3 {
  const origLines = original.split("\n");
  const compLines = compiled.split("\n");

  // Index original line occurrences by trimmed content for fast greedy forward alignment
  const origLinePositions = new Map<string, number[]>();
  for (let i = 0; i < origLines.length; i++) {
    const key = origLines[i]!.trim();
    if (key.length === 0) continue;
    let arr = origLinePositions.get(key);
    if (!arr) {
      arr = [];
      origLinePositions.set(key, arr);
    }
    arr.push(i);
  }

  const lines: DecodedSegment[][] = [];
  let lastOrigLine = 0;

  for (let gi = 0; gi < compLines.length; gi++) {
    const gLine = compLines[gi]!;
    const key = gLine.trim();
    let matchedOrig = lastOrigLine;

    if (key.length > 0) {
      const cands = origLinePositions.get(key);
      if (cands) {
        // Pick first candidate >= lastOrigLine within a reasonable window
        for (const c of cands) {
          if (c >= lastOrigLine) {
            matchedOrig = c;
            lastOrigLine = c;
            break;
          }
        }
      }
    }
    const clampedOrig = Math.min(matchedOrig, Math.max(0, origLines.length - 1));
    const genIndent = gLine.length - gLine.trimStart().length;
    const origIndent = origLines[clampedOrig]
      ? origLines[clampedOrig]!.length - origLines[clampedOrig]!.trimStart().length
      : 0;
    addSeg(lines, gi, genIndent, clampedOrig, origIndent);
  }

  return {
    version: 3,
    file: filePath,
    sources: [filePath],
    sourcesContent: [original],
    names: [],
    mappings: encodeMappings(lines),
  };
}

/**
 * Lookup the original position (1-based line, 0-based column) for a generated
 * position (1-based line, 0-based column) in a Source Map V3.
 */
export function lookupOriginalPosition(
  map: SourceMapV3,
  genLine1Based: number,
  genCol0Based: number,
): OriginalPosition | null {
  const decoded = decodeSourceMapMappings(map.mappings);
  const lineIdx = genLine1Based - 1;
  if (lineIdx < 0 || lineIdx >= decoded.length) return null;
  const segs = decoded[lineIdx]!;
  if (segs.length === 0) return null;
  if (genCol0Based < segs[0]!.genCol) return null;

  // Binary search greatest segment with seg.genCol <= genCol0Based
  let lo = 0;
  let hi = segs.length - 1;
  let best = segs[0]!;
  while (lo <= hi) {
    const mid = (lo + hi) >>> 1;
    const s = segs[mid]!;
    if (s.genCol <= genCol0Based) {
      best = s;
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  const source = map.sources[best.sourceIdx];
  if (source === undefined) return null;
  const name = best.nameIdx !== undefined ? map.names[best.nameIdx] : undefined;
  return {
    source,
    line: best.origLine + 1,
    column: best.origCol,
    ...(name !== undefined ? { name } : {}),
  };
}

/**
 * Compose two sequential Source Map V3 objects:
 *   `prevMap`: original -> intermediate
 *   `nextMap`: intermediate -> final
 * Produces a single Source Map V3 mapping `final -> original` while preserving
 * the original `sources` and lossless `sourcesContent`!
 */
export function composeSourceMaps(prevMap: SourceMapV3, nextMap: SourceMapV3): SourceMapV3 {
  const prevDecoded = decodeSourceMapMappings(prevMap.mappings);
  const nextDecoded = decodeSourceMapMappings(nextMap.mappings);
  const composed: DecodedSegment[][] = [];

  for (let gi = 0; gi < nextDecoded.length; gi++) {
    const segs = nextDecoded[gi]!;
    const outSegs: DecodedSegment[] = [];
    for (const seg of segs) {
      const midLine = prevDecoded[seg.origLine];
      if (!midLine || midLine.length === 0) {
        // Fallback: preserve nearest preceding mapped line in prevMap
        let fallbackLine = Math.min(seg.origLine, Math.max(0, prevDecoded.length - 1));
        while (fallbackLine > 0 && prevDecoded[fallbackLine]!.length === 0) fallbackLine--;
        const fb = prevDecoded[fallbackLine]?.[0];
        if (fb) {
          outSegs.push({
            genCol: seg.genCol,
            sourceIdx: fb.sourceIdx,
            origLine: fb.origLine,
            origCol: fb.origCol,
          });
        }
        continue;
      }
      // Binary search greatest segment in midLine with genCol <= seg.origCol
      let lo = 0;
      let hi = midLine.length - 1;
      let match = midLine[0]!;
      while (lo <= hi) {
        const mid = (lo + hi) >>> 1;
        const m = midLine[mid]!;
        if (m.genCol <= seg.origCol) {
          match = m;
          lo = mid + 1;
        } else {
          hi = mid - 1;
        }
      }
      outSegs.push({
        genCol: seg.genCol,
        sourceIdx: match.sourceIdx,
        origLine: match.origLine,
        origCol: match.origCol,
        ...(match.nameIdx !== undefined ? { nameIdx: match.nameIdx } : {}),
      });
    }
    composed.push(outSegs);
  }

  return {
    version: 3,
    ...(nextMap.file ? { file: nextMap.file } : prevMap.file ? { file: prevMap.file } : {}),
    sources: prevMap.sources,
    sourcesContent: prevMap.sourcesContent,
    names: prevMap.names,
    mappings: encodeMappings(composed),
  };
}

/**
 * Losslessly recover the original source code embedded inside a Source Map V3.
 * Accepts either a parsed `SourceMapV3` object or a raw JSON `.map` file string.
 */
export function recoverOriginalSource(
  mapOrJson: SourceMapV3 | string,
  sourceIndex = 0,
): string | null {
  const map: SourceMapV3 = typeof mapOrJson === "string" ? (JSON.parse(mapOrJson) as SourceMapV3) : mapOrJson;
  const content = map.sourcesContent?.[sourceIndex];
  return typeof content === "string" ? content : null;
}

/** Format a Source Map V3 as an inline base64 `//# sourceMappingURL=...` comment for esbuild/Bun chaining. */
export function toInlineSourceMapComment(map: SourceMapV3): string {
  const json = JSON.stringify(map);
  let b64: string;
  if (typeof Buffer !== "undefined") {
    b64 = Buffer.from(json, "utf8").toString("base64");
  } else {
    const bytes = new TextEncoder().encode(json);
    let bin = "";
    for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]!);
    b64 = btoa(bin);
  }
  return `\n//# sourceMappingURL=data:application/json;charset=utf-8;base64,${b64}`;
}

/**
 * Lightweight multi-stage Source Map pipeline tracker for AlloyKit bundler plugins.
 * Composes every adapter stage (`prev -> next`) into a single V3 map pointing
 * directly back to the unmodified original TypeScript source.
 */
export class SourceMapPipeline {
  private readonly filePath: string;
  private currentMap: SourceMapV3 | null = null;

  constructor(filePath: string) {
    this.filePath = filePath;
  }

  /** Record a stage transition, either with an explicit V3 map or by aligning `before -> after`. */
  recordStage(before: string, after: string, stageMap?: SourceMapV3): void {
    if (before === after) return;
    const nextMap = stageMap ?? generateSourceMapFromStrings(before, after, this.filePath);
    this.currentMap = this.currentMap ? composeSourceMaps(this.currentMap, nextMap) : nextMap;
  }

  getMap(): SourceMapV3 | null {
    return this.currentMap;
  }
}
