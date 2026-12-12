/**
 * Post-bundle AOT XState v5 compiler pass.
 *
 * Normalizes bundler CJS-interop indirect calls `(0, ns.setup)(...)` / `(0, ns.createActor)(...)`
 * into clean `ns.setup(...)` / `ns.createActor(...)` calls, then feeds synthetic `XStateImportInfo`
 * directly into `@alloykit/xstate`'s `analyzeXStateModule` + `lowerMachineToFlatFsm` + `emitFlatFsm`.
 */

import ts from "typescript";
import { pickSafePrefix, type TextEdit } from "@alloykit/core";
import {
  AlloyXStateUnsupportedError,
  analyzeXStateModule,
  emitFlatFsm,
  lowerMachineToFlatFsm,
  type AnalyzedMachine,
  type FlatFsmIR,
  type XStateImportInfo,
  type XStateRuntimeRefs,
} from "@alloykit/xstate";
import type { DetectedXStateBinding } from "./fingerprint.js";
import { VIRTUAL_RUNTIME_SPECIFIERS } from "./runtimes.js";

const RUNTIME_EXPORT_NAME: Record<keyof XStateRuntimeRefs, string> = {
  makeMachine: "_makeMachine",
  createActor: "_createActor",
};

/**
 * Unwrap CJS indirect calls `(0, ns.fn)(...)` -> `ns.fn(...)` for detected XState
 * namespaces so `@alloykit/xstate`'s analyzer recognizes them cleanly.
 */
export function computeNormalizeXStateCjsEdits(
  sf: ts.SourceFile,
  source: string,
  namespaces: ReadonlySet<string>,
): TextEdit[] {
  if (namespaces.size === 0) return [];
  const edits: TextEdit[] = [];

  const visit = (n: ts.Node): void => {
    if (ts.isCallExpression(n) && ts.isParenthesizedExpression(n.expression)) {
      const inner = n.expression.expression;
      if (
        ts.isBinaryExpression(inner) &&
        inner.operatorToken.kind === ts.SyntaxKind.CommaToken &&
        ts.isNumericLiteral(inner.left) &&
        inner.left.text === "0" &&
        ts.isPropertyAccessExpression(inner.right) &&
        ts.isIdentifier(inner.right.expression) &&
        namespaces.has(inner.right.expression.text)
      ) {
        edits.push({
          start: n.expression.getStart(sf),
          end: n.expression.getEnd(),
          replacement: source.slice(inner.right.getStart(sf), inner.right.getEnd()),
        });
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(sf);
  return edits;
}

export interface PostBundleXStateResult {
  readonly edits: TextEdit[];
  readonly compiledMachines: number;
  readonly compiledActors: number;
  readonly canEraseLibrary: boolean;
}

/**
 * Compile statically-lowerable bundled XState v5 machines & actors into flat integer FSMs.
 */
export function compileBundledXState(
  sf: ts.SourceFile,
  source: string,
  detected: DetectedXStateBinding,
): PostBundleXStateResult {
  if (detected.namespaces.size === 0 && detected.byOriginal.size === 0) {
    return { edits: [], compiledMachines: 0, compiledActors: 0, canEraseLibrary: false };
  }

  const allLocalNames = new Set<string>(detected.namespaces);
  for (const s of detected.byOriginal.values()) {
    for (const n of s) allLocalNames.add(n);
  }

  const imports: XStateImportInfo = {
    namespaces: new Set(detected.namespaces),
    byOriginal: new Map(
      [...detected.byOriginal.entries()].map(([k, v]) => [k, new Set(v)]),
    ),
    allLocalNames,
  };

  const analyzed = analyzeXStateModule(sf, source, imports);
  const loweredMachines: Array<{ readonly machine: AnalyzedMachine; readonly fsm: FlatFsmIR }> = [];
  const loweredIds = new Set<number>();
  let rejectedCount = analyzed.rejected.length;

  for (const m of analyzed.machines) {
    try {
      const fsm = lowerMachineToFlatFsm(m.ir);
      loweredMachines.push({ machine: m, fsm });
      loweredIds.add(m.id);
    } catch (err) {
      if (err instanceof AlloyXStateUnsupportedError) {
        rejectedCount++;
      } else {
        throw err;
      }
    }
  }

  if (loweredMachines.length === 0) {
    return { edits: [], compiledMachines: 0, compiledActors: 0, canEraseLibrary: false };
  }

  const prefix = pickSafePrefix(source, "__ak_px");
  const rtRefs: XStateRuntimeRefs = {
    makeMachine: `${prefix}makeMachine`,
    createActor: `${prefix}createActor`,
  };
  const usedRuntime = new Set<keyof XStateRuntimeRefs>();
  const edits: TextEdit[] = [];

  for (const { machine, fsm } of loweredMachines) {
    const emitted = emitFlatFsm(fsm, `${prefix}m${machine.id}`, rtRefs);
    for (const r of emitted.usedRuntime) usedRuntime.add(r);
    edits.push({
      start: machine.callExpr.getStart(sf),
      end: machine.callExpr.getEnd(),
      replacement: `(() => {\n${emitted.helperDecls}\nreturn ${emitted.machineExpr};\n})()`,
    });
  }

  let compiledActors = 0;
  for (const ac of analyzed.actorCalls) {
    if (!loweredIds.has(ac.machineId)) continue;
    usedRuntime.add("createActor");
    edits.push({
      start: ac.calleeExpr.getStart(sf),
      end: ac.calleeExpr.getEnd(),
      replacement: rtRefs.createActor,
    });
    compiledActors++;
  }

  const specifiers = [...usedRuntime]
    .sort()
    .map((k) => `${RUNTIME_EXPORT_NAME[k]} as ${rtRefs[k]}`)
    .join(", ");

  const allEdits: TextEdit[] = [
    ...(specifiers.length > 0
      ? [
          {
            start: 0,
            end: 0,
            replacement: `import { ${specifiers} } from ${JSON.stringify(VIRTUAL_RUNTIME_SPECIFIERS.xstate)};\n`,
          },
        ]
      : []),
    ...edits,
  ];

  return {
    edits: allEdits,
    compiledMachines: loweredMachines.length,
    compiledActors,
    canEraseLibrary: rejectedCount === 0,
  };
}
