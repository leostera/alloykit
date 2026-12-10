/**
 * Top-level module transformer and AlloyKitAdapter for @alloykit/xstate.
 */

import ts from "typescript";
import {
  applyTextEdits,
  pickSafePrefix,
  pruneDeadCode,
  type AlloyKitAdapter,
  type AlloyKitAdapterContext,
  type TextEdit,
} from "@alloykit/core";
import {
  analyzeXStateModule,
  collectXStateImports,
  isXStateModuleSpecifier,
  type AnalyzedMachine,
} from "./analyze.js";
import { emitFlatFsm, type XStateRuntimeRefs } from "./codegen.js";
import { AlloyXStateUnsupportedError, lowerMachineToFlatFsm, type FlatFsmIR } from "./ir.js";

export interface XStateTransformOptions {
  readonly runtimeModule?: string;
  readonly isXStateModule?: (specifier: string) => boolean;
  readonly onUnsupported?: "fallback" | "warn" | "error";
  readonly onDiagnostic?: (diag: {
    readonly filePath: string;
    readonly kind: "compiled" | "fallback";
    readonly site: string;
    readonly reason?: string;
  }) => void;
}

export interface XStateTransformResult {
  readonly code: string;
  readonly compiledMachines: number;
  readonly compiledActors: number;
}

const RUNTIME_EXPORT_NAME: Record<keyof XStateRuntimeRefs, string> = {
  makeMachine: "_makeMachine",
  createActor: "_createActor",
};

export function transformXStateSource(
  source: string,
  filePath: string,
  options: XStateTransformOptions = {},
): XStateTransformResult | null {
  const customMatcher = options.isXStateModule;
  const matchSpec = customMatcher
    ? (s: string) => isXStateModuleSpecifier(s) || customMatcher(s)
    : isXStateModuleSpecifier;

  if (!options.isXStateModule && !source.includes("xstate")) {
    return null;
  }

  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.Latest, true);
  const imports = collectXStateImports(sf, matchSpec);
  if (imports.allLocalNames.size === 0) return null;

  const analyzed = analyzeXStateModule(sf, source, imports);
  const rejected = [...analyzed.rejected];

  const loweredMachines: Array<{ readonly machine: AnalyzedMachine; readonly fsm: FlatFsmIR }> = [];
  const loweredVars = new Set<string>();
  const loweredCalls = new Set<ts.CallExpression>();

  for (const m of analyzed.machines) {
    try {
      const fsm = lowerMachineToFlatFsm(m.ir);
      loweredMachines.push({ machine: m, fsm });
      if (m.varName) loweredVars.add(m.varName);
      loweredCalls.add(m.callExpr);
    } catch (err) {
      if (err instanceof AlloyXStateUnsupportedError) {
        rejected.push({
          site: m.varName ? `machine:${m.varName}` : `machine#${m.id}`,
          reason: err.message,
        });
      } else {
        throw err;
      }
    }
  }

  for (const rej of rejected) {
    options.onDiagnostic?.({
      filePath,
      kind: "fallback",
      site: rej.site,
      reason: rej.reason,
    });
    if (options.onUnsupported === "error") {
      throw new AlloyXStateUnsupportedError(
        `[@alloykit/xstate] ${filePath} (${rej.site}): ${rej.reason}`,
      );
    }
    if (options.onUnsupported === "warn") {
      console.warn(`[@alloykit/xstate] Fallback in ${filePath} (${rej.site}): ${rej.reason}`);
    }
  }

  if (loweredMachines.length === 0) return null;

  const prefix = pickSafePrefix(source, "__ak_x");
  const rtRefs: XStateRuntimeRefs = {
    makeMachine: `${prefix}makeMachine`,
    createActor: `${prefix}createActor`,
  };

  const usedRuntime = new Set<keyof XStateRuntimeRefs>();
  const edits: TextEdit[] = [];

  for (const { machine, fsm } of loweredMachines) {
    const emitted = emitFlatFsm(fsm, `${prefix}m${machine.id}`, rtRefs);
    for (const r of emitted.usedRuntime) usedRuntime.add(r);

    const replacement = `(() => {\n${emitted.helperDecls}\nreturn ${emitted.machineExpr};\n})()`;
    edits.push({
      start: machine.callExpr.getStart(sf),
      end: machine.callExpr.getEnd(),
      replacement,
    });

    options.onDiagnostic?.({
      filePath,
      kind: "compiled",
      site: machine.varName ? `machine:${machine.varName}` : `machine:${fsm.id}`,
    });
  }

  let compiledActors = 0;
  for (const ac of analyzed.actorCalls) {
    const isCompiled =
      (ac.machineVarName !== undefined && loweredVars.has(ac.machineVarName)) ||
      (ac.inlineMachineCall !== undefined && loweredCalls.has(ac.inlineMachineCall));
    if (!isCompiled) continue;

    usedRuntime.add("createActor");
    edits.push({
      start: ac.calleeExpr.getStart(sf),
      end: ac.calleeExpr.getEnd(),
      replacement: rtRefs.createActor,
    });
    compiledActors++;
  }

  let transformed = applyTextEdits(source, edits);

  const runtimeMod = options.runtimeModule ?? "@alloykit/xstate/runtime";
  const specifiers = [...usedRuntime]
    .sort((a, b) => a.localeCompare(b))
    .map((k) => `${RUNTIME_EXPORT_NAME[k]} as ${rtRefs[k]}`)
    .join(", ");
  const importLine = `import { ${specifiers} } from ${JSON.stringify(runtimeMod)};\n`;
  transformed = `${importLine}${transformed}`;

  transformed = pruneDeadCode(transformed, filePath, {
    prunableModules: matchSpec,
    prunableBindings: analyzed.prunableSetupVars,
  });

  return {
    code: transformed,
    compiledMachines: loweredMachines.length,
    compiledActors,
  };
}

/**
 * Create an `AlloyKitAdapter` for `@alloykit/xstate` that composes cleanly with
 * `@alloykit/esbuild`, `@alloykit/vite`, `@alloykit/bun`, and `runAlloyKitAdapters`.
 */
export function xstateAdapter(
  options: Omit<XStateTransformOptions, "onUnsupported" | "onDiagnostic"> = {},
): AlloyKitAdapter {
  return {
    name: "@alloykit/xstate",
    transform(source: string, filePath: string, ctx: AlloyKitAdapterContext): string | null {
      const onDiag = ctx.onDiagnostic;
      const res = transformXStateSource(source, filePath, {
        ...options,
        ...(ctx.onUnsupported !== undefined ? { onUnsupported: ctx.onUnsupported } : {}),
        ...(onDiag !== undefined
          ? {
              onDiagnostic: (d) =>
                onDiag({
                  adapter: "@alloykit/xstate",
                  ...d,
                }),
            }
          : {}),
      });
      return res ? res.code : null;
    },
  };
}
