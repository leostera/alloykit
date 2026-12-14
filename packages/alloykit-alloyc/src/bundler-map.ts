import { posix as path } from "node:path";
import { compileBundle, type CompileBundleOptions } from "./native.js";
import { decodeInlineSourceMap, inlineSourceMapUrl, splitSourceMapComment } from "./source-map-url.js";
import type { SourceMapV3 } from "./types.js";

// Structural types keep @alloykit/alloyc independent of the bundler version.
interface Chunk {
  code: string;
  map?: unknown;
  sourcemapFileName?: string | null;
  immutable?: boolean;
}

interface OutputFile {
  type: string;
  source?: string | Uint8Array;
  immutable?: boolean;
}

interface OutputOptions {
  sourcemap?: boolean | "inline" | "hidden";
  sourcemapFileNames?: unknown;
  sourcemapPathTransform?: unknown;
}

type BundleMap = SourceMapV3 & { debugId?: string };

const absolute = /^(?:[a-z][a-z\d+.-]*:|[\/\\])/i;

function linkedName(file: string, url: string): string {
  return path.join(path.dirname(file), decodeURIComponent(url.split(/[?#]/, 1)[0]!));
}

function mapUrl(file: string, asset: string, url?: string): string {
  // Keep a configured CDN URL, query, or fragment. Rolldown sometimes links
  // only the basename even when sourcemapFileNames moved the map elsewhere.
  if (url && (absolute.test(url) || linkedName(file, url) === asset)) return url;
  return path.relative(path.dirname(file), asset).split("/").map(encodeURIComponent).join("/");
}

function inputMap(chunk: Chunk, asset: OutputFile | undefined, url?: string): string | undefined {
  if (typeof asset?.source === "string") return asset.source;
  if (asset?.source) return new TextDecoder().decode(asset.source);
  if (typeof chunk.map === "string") return chunk.map;
  if (chunk.map) return JSON.stringify(chunk.map);
  if (url && /^data:/i.test(url)) return decodeInlineSourceMap(url);
  return undefined;
}

function relocate(map: BundleMap, file: string, asset: string): BundleMap {
  // Rolldown resolves input paths relative to the chunk. External consumers
  // resolve them relative to the map. Inline maps always use the chunk.
  const dir = path.dirname(asset);
  const from = path.relative(dir, path.dirname(file));
  if (!from) return map;
  const rebase = (s: string) => !s || absolute.test(s) ? s : path.join(from, s);
  return {
    ...map,
    file: path.relative(dir, file),
    ...(map.sourceRoot ? { sourceRoot: rebase(map.sourceRoot) } : { sources: map.sources.map(rebase) }),
  };
}

/** Compile one Vite/Rolldown output chunk and publish the same map to all consumers. */
export async function compileBundlerChunk(
  file: string,
  chunk: Chunk,
  bundle: Record<string, OutputFile>,
  outputOptions: unknown,
  options: CompileBundleOptions,
) {
  const output = (outputOptions ?? {}) as OutputOptions;
  const { code, url } = splitSourceMapComment(chunk.code);
  const inline = output.sourcemap === "inline" || (url !== undefined && /^data:/i.test(url));
  const linked = url && !absolute.test(url) ? linkedName(file, url) : undefined;
  // Prefer the bundler's asset identity. A renamed output can still carry
  // its previous link, in which case the colocated sidecar is authoritative.
  const name = chunk.sourcemapFileName ?? (linked && bundle[linked] ? linked : file + ".map");
  const candidate = inline || (output.sourcemap === false && !url && !chunk.sourcemapFileName)
    ? undefined : bundle[name];
  const asset = candidate?.type === "asset" ? candidate : undefined;
  const input = inputMap(chunk, asset, url);
  if (url && input === undefined) throw new Error("Missing source map for " + file);
  const original: BundleMap | undefined = input === undefined ? undefined : JSON.parse(input);
  if (input !== undefined && (original?.version !== 3 || typeof original.mappings !== "string")) {
    throw new Error("Unsupported source map for " + file);
  }
  const emit = options.emitSourceMap !== false && output.sourcemap !== false;
  const debug = original?.debugId && /^[a-f\d-]+$/i.test(original.debugId)
    ? "//# debugId=" + original.debugId : undefined;
  const body = debug && code.trimEnd().endsWith(debug) ? code.slice(0, code.lastIndexOf(debug)) : code;
  const result = await compileBundle(body, {
    ...options,
    filePath: file,
    ...(input !== undefined ? { sourceMap: input } : {}),
    emitSourceMap: emit && original !== undefined,
  });

  let js = splitSourceMapComment(result.code).code;
  if (emit && original) {
    if (!result.map) throw new Error("Compiler returned no source map for " + file);
    // Retain source-indexed metadata (ignoreList) and the bundler's debug ID.
    let map: BundleMap = { ...original, ...result.map, file: original.file ?? path.basename(file) };
    if (asset && output.sourcemapFileNames && !output.sourcemapPathTransform) {
      map = relocate(map, file, name);
    }
    if (debug) js += "\n" + debug;
    const json = JSON.stringify(map);
    if (output.sourcemap !== "hidden") {
      const link = inline ? inlineSourceMapUrl(json) : asset ? mapUrl(file, name, url) : url;
      if (link) js += "\n//# sourceMappingURL=" + link + "\n";
    }
    chunk.map = {
      ...map,
      toString() { return JSON.stringify(this); },
      toUrl() { return inlineSourceMapUrl(this.toString()); },
    };
    if (asset) {
      asset.source = typeof asset.source === "string" ? json : new TextEncoder().encode(json);
      if (asset.immutable) asset.immutable = false;
    }
  } else if (original) {
    chunk.map = null;
    if (asset) delete bundle[name];
  }
  chunk.code = js;
  if (chunk.immutable) chunk.immutable = false;
  return result;
}
