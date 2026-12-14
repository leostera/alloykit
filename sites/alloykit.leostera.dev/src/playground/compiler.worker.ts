export type AlloyKitTarget =
  | "cloudflare-workerd-v8"
  | "oven-bun-jsc"
  | "nodejs-node-v8"
  | "google-chromium-v8"
  | "apple-safari-jsc"
  | "mozilla-firefox-spidermonkey"
  | "fastly-compute-spidermonkey"
  | "oracle-graalvm-graaljs"
  | "generic-es-any";

export type OptimizePreset = "balanced" | "size" | "speed";

export interface AdapterToggles {
  readonly effect: boolean;
  readonly schema: boolean;
  readonly drizzle: boolean;
  readonly xstate: boolean;
  readonly trpc: boolean;
  readonly hono: boolean;
  readonly react: boolean;
  readonly nextjs: boolean;
  readonly vue: boolean;
  readonly svelte: boolean;
  readonly solid: boolean;
  readonly angular: boolean;
}

export interface PlayOptimizationSettings {
  readonly preset: OptimizePreset;
  readonly wholeProgram: boolean;
  readonly minify: boolean;
  readonly enablePlugins: boolean;
}

export interface PlayDiagnostic {
  readonly adapter: string;
  readonly kind: "compiled" | "fallback" | "warning";
  readonly site: string;
  readonly reason?: string;
}

export interface CompileRequest {
  readonly id: number;
  readonly code: string;
  readonly fileName: string;
  readonly target: AlloyKitTarget;
  readonly adapters: AdapterToggles;
  readonly optimizations: PlayOptimizationSettings;
}

export interface CompileResponse {
  readonly id: number;
  readonly ok: boolean;
  readonly output: string;
  readonly pretty: string;
  readonly sourcemapJson: string | null;
  readonly recoveredExact: boolean;
  readonly changed: boolean;
  readonly elapsedMs: number;
  readonly fired: readonly string[];
  readonly diagnostics: readonly PlayDiagnostic[];
  readonly error?: string;
}

interface WasmExports {
  memory: WebAssembly.Memory;
  alloc(len: number): number;
  dealloc(ptr: number, len: number): void;
  compile_bundle_json(reqPtr: number, reqLen: number): bigint;
}

interface WasmDiagnostic {
  source: string;
  kind: "compiled" | "fallback" | "warning";
  code: string;
  message: string;
  line: number | null;
  col: number | null;
}

interface WasmCompileStats {
  file: string;
  target: string;
  inputBytes: number;
  outputBytes: number;
  adapterSites: number;
  erasedPackages: string[];
  deletedLibraryStatements: number;
  constFoldSites: number;
}

interface WasmCompileResponse {
  ok: boolean;
  code: string;
  pretty: string;
  changed: boolean;
  sourceMap: string | null;
  stats: WasmCompileStats | null;
  diagnostics: WasmDiagnostic[];
  error: string | null;
}

let wasmExportsPromise: Promise<WasmExports> | null = null;

async function loadAlloycWasm(): Promise<WasmExports> {
  if (!wasmExportsPromise) {
    wasmExportsPromise = (async () => {
      const wasmUrl = new URL("/alloyc.wasm", self.location.origin);
      const resp = await fetch(wasmUrl);
      if (!resp.ok) {
        throw new Error(`Failed to fetch /alloyc.wasm (HTTP ${resp.status})`);
      }
      const bytes = await resp.arrayBuffer();
      const mod = await WebAssembly.compile(bytes);
      const imports: Record<string, Record<string, () => number>> = {};
      for (const imp of WebAssembly.Module.imports(mod)) {
        imports[imp.module] ??= {};
        imports[imp.module]![imp.name] = () => 0;
      }
      const inst = await WebAssembly.instantiate(mod, imports);
      return inst.exports as unknown as WasmExports;
    })();
  }
  return wasmExportsPromise;
}

function callAlloycWasm(
  exports: WasmExports,
  payload: Record<string, unknown>,
): WasmCompileResponse {
  const enc = new TextEncoder();
  const dec = new TextDecoder();
  const reqBytes = enc.encode(JSON.stringify(payload));
  const reqPtr = exports.alloc(reqBytes.length);
  if (reqPtr === 0) {
    throw new Error("alloyc.wasm failed to allocate request buffer");
  }
  new Uint8Array(exports.memory.buffer, reqPtr, reqBytes.length).set(reqBytes);
  const packed = exports.compile_bundle_json(reqPtr, reqBytes.length);
  exports.dealloc(reqPtr, reqBytes.length);
  if (packed === 0n) {
    throw new Error("alloyc.wasm returned empty response buffer");
  }
  const outPtr = Number(packed >> 32n);
  const outLen = Number(packed & 0xffffffffn);
  const outJson = dec.decode(new Uint8Array(exports.memory.buffer, outPtr, outLen));
  exports.dealloc(outPtr, outLen);
  return JSON.parse(outJson) as WasmCompileResponse;
}

async function compileInPlayground(req: CompileRequest): Promise<CompileResponse> {
  const started = performance.now();
  const fileName = req.fileName || "index.ts";
  const filePath = `/playground/${fileName}`;

  try {
    const wasm = await loadAlloycWasm();

    const adapterKeys = Object.keys(req.adapters) as (keyof AdapterToggles)[];
    const enabledAdapters = req.optimizations.enablePlugins
      ? adapterKeys.filter((k) => req.adapters[k])
      : [];

    const wasmRes = callAlloycWasm(wasm, {
      code: req.code,
      filePath,
      target: req.target,
      optimize: req.optimizations.preset,
      enableAdapters: req.optimizations.enablePlugins && enabledAdapters.length > 0,
      enableConstFold: req.optimizations.wholeProgram,
      minify: req.optimizations.minify,
      computeGzipStats: false,
      adapters: enabledAdapters,
    });

    const elapsedMs = performance.now() - started;

    if (!wasmRes.ok) {
      return {
        id: req.id,
        ok: false,
        output: req.code,
        pretty: req.code,
        sourcemapJson: null,
        recoveredExact: false,
        changed: false,
        elapsedMs,
        fired: [],
        diagnostics: [],
        error: wasmRes.error ?? "alloyc.wasm compile failed",
      };
    }

    const diagnostics: PlayDiagnostic[] = wasmRes.diagnostics.map((d) => ({
      adapter: d.source.startsWith("@alloykit/") ? d.source : `alloyc/${d.source}`,
      kind: d.kind,
      site: d.line != null ? `${d.code} (L${d.line}:${d.col ?? 1})` : d.code,
      reason: d.message,
    }));

    const firedSet = new Set<string>();
    for (const d of wasmRes.diagnostics) {
      if (d.kind === "compiled") {
        firedSet.add(d.source === "const_fold" ? "alloyc/mir" : `alloyc/${d.source}`);
      }
    }
    for (const pkg of wasmRes.stats?.erasedPackages ?? []) {
      firedSet.add(`erased:${pkg}`);
    }

    let formattedMap: string | null = null;
    let recoveredExact = false;
    if (wasmRes.sourceMap) {
      try {
        const parsedMap = JSON.parse(wasmRes.sourceMap) as { sourcesContent?: unknown[] };
        formattedMap = JSON.stringify(parsedMap, null, 2);
        recoveredExact =
          Array.isArray(parsedMap.sourcesContent) &&
          typeof parsedMap.sourcesContent[0] === "string" &&
          parsedMap.sourcesContent[0] === req.code;
      } catch {
        formattedMap = wasmRes.sourceMap;
      }
    }

    const cleanOutput = wasmRes.code.replace(/^\s*\n+/, "").trimEnd();
    return {
      id: req.id,
      ok: true,
      output: cleanOutput,
      pretty: req.optimizations.minify ? cleanOutput : wasmRes.pretty || cleanOutput,
      sourcemapJson: formattedMap,
      recoveredExact,
      changed: wasmRes.changed,
      elapsedMs,
      fired: [...firedSet],
      diagnostics,
    };
  } catch (err) {
    return {
      id: req.id,
      ok: false,
      output: req.code,
      pretty: req.code,
      sourcemapJson: null,
      recoveredExact: false,
      changed: false,
      elapsedMs: performance.now() - started,
      fired: [],
      diagnostics: [],
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

self.addEventListener("message", async (ev: MessageEvent<CompileRequest>) => {
  const res = await compileInPlayground(ev.data);
  self.postMessage(res);
});
