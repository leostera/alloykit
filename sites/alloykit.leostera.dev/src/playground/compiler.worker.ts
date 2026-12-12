import { recoverOriginalSource, SourceMapPipeline, type AlloyKitTarget } from "@alloykit/core";
import { transformDrizzleSource } from "@alloykit/drizzle";
import { transformEffectSource } from "@alloykit/effect";
import { transformHonoSource } from "@alloykit/hono";
import { transformSchemaSource } from "@alloykit/schema";
import { transformTrpcSource } from "@alloykit/trpc";
import { transformTsSource } from "@alloykit/ts/compiler";
import { transformXStateSource } from "@alloykit/xstate";
import ts from "typescript";

function formatCompiledJs(source: string): string {
  try {
    const transpiled = ts.transpileModule(source, {
      compilerOptions: {
        target: ts.ScriptTarget.ES2022,
        module: ts.ModuleKind.ESNext,
        removeComments: false,
      },
    }).outputText;
    const sf = ts.createSourceFile(
      "compiled.js",
      transpiled,
      ts.ScriptTarget.ES2022,
      true,
      ts.ScriptKind.JS,
    );
    const printed = ts
      .createPrinter({ newLine: ts.NewLineKind.LineFeed })
      .printFile(sf);
    return printed
      .replace(/^( +)/gm, (spaces) => " ".repeat(Math.ceil(spaces.length / 2)))
      .replace(/^\s*\n+/, "")
      .trimEnd();
  } catch {
    return source.replace(/^\s*\n+/, "").trimEnd();
  }
}

export interface AdapterToggles {
  readonly effect: boolean;
  readonly schema: boolean;
  readonly drizzle: boolean;
  readonly xstate: boolean;
  readonly trpc: boolean;
  readonly hono: boolean;
  readonly ts: boolean;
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

async function compileInPlayground(req: CompileRequest): Promise<CompileResponse> {
  const started = performance.now();
  const diagnostics: PlayDiagnostic[] = [];
  const fired: string[] = [];
  let current = req.code;
  const filePath = `/playground/${req.fileName || "index.ts"}`;
  const smPipeline = new SourceMapPipeline(filePath);

  const pushDiag =
    (adapter: string) =>
    (d: { kind: "compiled" | "fallback" | "warning"; site: string; reason?: string }) => {
      diagnostics.push({
        adapter,
        kind: d.kind,
        site: d.site,
        ...(d.reason ? { reason: d.reason } : {}),
      });
    };

  try {
    if (req.adapters.effect) {
      const res = await transformEffectSource(current, filePath, {
        onUnsupported: "fallback",
        onDiagnostic: pushDiag("@alloykit/effect"),
      });
      if (res && res.code !== current) {
        smPipeline.recordStage(current, res.code);
        current = res.code;
        fired.push("@alloykit/effect");
      }
    }

    if (req.adapters.schema) {
      const res = await transformSchemaSource(current, filePath, {
        onUnsupported: "fallback",
        target: req.target,
        onDiagnostic: pushDiag("@alloykit/schema"),
      });
      if (res && res.code !== current) {
        smPipeline.recordStage(current, res.code);
        current = res.code;
        fired.push("@alloykit/schema");
      }
    }

    if (req.adapters.drizzle) {
      const res = transformDrizzleSource(current, filePath, {
        onUnsupported: "fallback",
        onDiagnostic: pushDiag("@alloykit/drizzle"),
      });
      if (res && res.code !== current) {
        smPipeline.recordStage(current, res.code);
        current = res.code;
        fired.push("@alloykit/drizzle");
      }
    }

    if (req.adapters.xstate) {
      const res = transformXStateSource(current, filePath, {
        onUnsupported: "fallback",
        onDiagnostic: pushDiag("@alloykit/xstate"),
      });
      if (res && res.code !== current) {
        smPipeline.recordStage(current, res.code);
        current = res.code;
        fired.push("@alloykit/xstate");
      }
    }

    if (req.adapters.trpc) {
      const res = transformTrpcSource(current, filePath, {
        onUnsupported: "fallback",
        target: req.target,
        onDiagnostic: pushDiag("@alloykit/trpc"),
      });
      if (res && res.code !== current) {
        smPipeline.recordStage(current, res.code);
        current = res.code;
        fired.push("@alloykit/trpc");
      }
    }

    if (req.adapters.hono) {
      const res = transformHonoSource(current, filePath, {
        onUnsupported: "fallback",
        target: req.target,
        onDiagnostic: pushDiag("@alloykit/hono"),
      });
      if (res && res.code !== current) {
        smPipeline.recordStage(current, res.code);
        current = res.code;
        fired.push("@alloykit/hono");
      }
    }

    if (req.adapters.ts) {
      const res = await transformTsSource(current, filePath, {
        onUnsupported: "fallback",
        target: req.target,
        sourcemap: true,
        onDiagnostic: pushDiag("@alloykit/ts"),
      });
      if (res && res.code !== current) {
        smPipeline.recordStage(current, res.code, res.map);
        current = res.code;
        fired.push("@alloykit/ts");
      }
    }

    const elapsedMs = performance.now() - started;
    const map = smPipeline.getMap();
    const sourcemapJson = map ? JSON.stringify(map, null, 2) : null;
    const recoveredExact =
      sourcemapJson !== null && recoverOriginalSource(sourcemapJson) === req.code;

    return {
      id: req.id,
      ok: true,
      output: current.replace(/^\s*\n+/, "").trimEnd(),
      pretty: formatCompiledJs(current),
      sourcemapJson,
      recoveredExact,
      changed: current !== req.code,
      elapsedMs,
      fired,
      diagnostics,
    };
  } catch (err) {
    return {
      id: req.id,
      ok: false,
      output: current,
      pretty: current,
      sourcemapJson: null,
      recoveredExact: false,
      changed: false,
      elapsedMs: performance.now() - started,
      fired,
      diagnostics,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

self.addEventListener("message", async (ev: MessageEvent<CompileRequest>) => {
  const res = await compileInPlayground(ev.data);
  self.postMessage(res);
});
