/**
 * Pure JavaScript code generator for @alloykit/xstate.
 *
 * Emits a flat integer-tagged `switch (state) { case 0: switch (ev.type) { ... } }`
 * zero-allocation transition function with ZERO `eval` / `new Function`.
 *
 * ZERO dependency on TypeScript, XState, or any bundler (enforced by semguard).
 */

import type {
  CompiledFnExpr,
  FlatFsmIR,
  FlatStateIR,
  FlatTransitionIR,
  OutputSpecIR,
  ParamsMode,
  ResolvedActionIR,
  ResolvedGuardIR,
} from "./ir.js";

export interface XStateRuntimeRefs {
  readonly makeMachine: string;
  readonly createActor: string;
}

export interface EmittedFsm {
  /** Expression creating the compiled machine descriptor via `_makeMachine(...)`. */
  readonly machineExpr: string;
  /** Hoisted helper declarations (scalarized guards/actions/step/init/can/drain). */
  readonly helperDecls: string;
  readonly usedRuntime: ReadonlySet<keyof XStateRuntimeRefs>;
}

function safePropKey(key: string): string {
  return /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(key) ? key : JSON.stringify(key);
}

class FnPool {
  private readonly prefix: string;
  private readonly byKey = new Map<string, string>();
  private readonly decls: string[] = [];

  constructor(prefix: string) {
    this.prefix = prefix;
  }

  intern(fn: CompiledFnExpr): { readonly name: string; readonly isScalar: boolean } {
    const key =
      fn.kind === "scalar"
        ? `S|${fn.ctxParam ?? ""}|${fn.evParam ?? ""}|${fn.paramsParam ?? ""}|${fn.isBlock ? "B" : "E"}|${fn.bodyJs}`
        : `R|${fn.fnJs}`;
    const existing = this.byKey.get(key);
    if (existing !== undefined) {
      return { name: existing, isScalar: fn.kind === "scalar" };
    }
    const name = `${this.prefix}_f${this.decls.length}`;
    this.byKey.set(key, name);

    if (fn.kind === "scalar") {
      const pCtx = fn.ctxParam ?? "__u0";
      const pEv = fn.evParam ?? "__u1";
      const pPar = fn.paramsParam;
      const sig = pPar ? `(${pCtx}, ${pEv}, ${pPar})` : `(${pCtx}, ${pEv})`;
      const body = fn.isBlock ? fn.bodyJs : `(${fn.bodyJs})`;
      this.decls.push(`const ${name} = ${sig} => ${body};`);
    } else {
      this.decls.push(`const ${name} = (${fn.fnJs});`);
    }
    return { name, isScalar: fn.kind === "scalar" };
  }

  emitDecls(): string {
    return this.decls.join("\n");
  }
}

function emitCall(
  pool: FnPool,
  fn: CompiledFnExpr,
  ctxVar: string,
  evVar: string,
  paramsVar?: string,
): string {
  const { name, isScalar } = pool.intern(fn);
  if (isScalar) {
    if (paramsVar !== undefined) {
      return `${name}(${ctxVar}, ${evVar}, ${paramsVar})`;
    }
    return `${name}(${ctxVar}, ${evVar})`;
  }
  if (paramsVar !== undefined) {
    return `${name}({ context: ${ctxVar}, event: ${evVar} }, ${paramsVar})`;
  }
  return `${name}({ context: ${ctxVar}, event: ${evVar} })`;
}

function emitParamsExpr(
  paramsJs: string,
  paramsMode: ParamsMode | undefined,
  ctxVar: string,
  evVar: string,
): string {
  if (paramsMode === "fn") {
    return `(${paramsJs})({ context: ${ctxVar}, event: ${evVar} })`;
  }
  if (paramsMode === "dynamic") {
    return `((__pv) => typeof __pv === "function" ? __pv({ context: ${ctxVar}, event: ${evVar} }) : __pv)(${paramsJs})`;
  }
  return `(${paramsJs})`;
}

function emitGuardExpr(
  pool: FnPool,
  guard: ResolvedGuardIR,
  ctxVar: string,
  evVar: string,
): string {
  switch (guard.kind) {
    case "fn": {
      const pExpr =
        guard.paramsJs !== undefined
          ? emitParamsExpr(guard.paramsJs, guard.paramsMode, ctxVar, evVar)
          : undefined;
      return `Boolean(${emitCall(pool, guard.fn, ctxVar, evVar, pExpr)})`;
    }
    case "not":
      return `!(${emitGuardExpr(pool, guard.guard, ctxVar, evVar)})`;
    case "and":
      if (guard.guards.length === 0) return "true";
      return `(${guard.guards.map((g) => emitGuardExpr(pool, g, ctxVar, evVar)).join(" && ")})`;
    case "or":
      if (guard.guards.length === 0) return "false";
      return `(${guard.guards.map((g) => emitGuardExpr(pool, g, ctxVar, evVar)).join(" || ")})`;
  }
}

function emitActionStmts(
  pool: FnPool,
  actions: ReadonlyArray<ResolvedActionIR>,
  ctxVar: string,
  evVar: string,
  mode: "direct" | "initDefer" | "maybeDefer",
  tmpCounter: { n: number },
): string[] {
  const out: string[] = [];
  for (const act of actions) {
    let pVar: string | undefined;
    if (act.paramsJs !== undefined) {
      pVar = `__p${tmpCounter.n++}`;
      const pExpr = emitParamsExpr(act.paramsJs, act.paramsMode, ctxVar, evVar);
      out.push(`const ${pVar} = ${pExpr};`);
    }

    if (act.kind === "assignObject") {
      const fields = act.entries.map((entry) => {
        const keyStr = safePropKey(entry.key);
        if (entry.value.kind === "expr") {
          return `${keyStr}: (${entry.value.exprJs})`;
        }
        if (entry.value.kind === "dynamic") {
          const callArgs =
            pVar !== undefined
              ? `{ context: ${ctxVar}, event: ${evVar} }, ${pVar}`
              : `{ context: ${ctxVar}, event: ${evVar} }`;
          return `${keyStr}: ((__av) => typeof __av === "function" ? __av(${callArgs}) : __av)(${entry.value.exprJs})`;
        }
        return `${keyStr}: ${emitCall(pool, entry.value.fn, ctxVar, evVar, pVar)}`;
      });
      out.push(`${ctxVar} = { ...${ctxVar}, ${fields.join(", ")} };`);
    } else if (act.kind === "assignFn") {
      const call = emitCall(pool, act.fn, ctxVar, evVar, pVar);
      out.push(`${ctxVar} = { ...${ctxVar}, ...(${call}) };`);
    } else {
      // effectFn
      if (mode === "direct") {
        out.push(`${emitCall(pool, act.fn, ctxVar, evVar, pVar)};`);
      } else if (mode === "initDefer") {
        const snapC = `__dc${tmpCounter.n++}`;
        const snapE = `__de${tmpCounter.n++}`;
        out.push(`const ${snapC} = ${ctxVar}, ${snapE} = ${evVar};`);
        out.push(`a._defer(() => { ${emitCall(pool, act.fn, snapC, snapE, pVar)}; });`);
      } else {
        const snapC = `__dc${tmpCounter.n++}`;
        const snapE = `__de${tmpCounter.n++}`;
        out.push(`if (a._started) { ${emitCall(pool, act.fn, ctxVar, evVar, pVar)}; }`);
        out.push(
          `else { const ${snapC} = ${ctxVar}, ${snapE} = ${evVar}; a._defer(() => { ${emitCall(pool, act.fn, snapC, snapE, pVar)}; }); }`,
        );
      }
    }
  }
  return out;
}

function emitOutputValueExpr(
  pool: FnPool,
  outSpec: OutputSpecIR | undefined,
  ctxVar: string,
  evVar: string,
): string {
  if (!outSpec) return "undefined";
  if (outSpec.kind === "expr") return `(${outSpec.exprJs})`;
  if (outSpec.kind === "dynamic") {
    return `((__ov) => typeof __ov === "function" ? __ov({ context: ${ctxVar}, event: ${evVar} }) : __ov)(${outSpec.exprJs})`;
  }
  return emitCall(pool, outSpec.fn, ctxVar, evVar);
}

function emitFinalCompletionStmts(
  pool: FnPool,
  fsm: FlatFsmIR,
  targetState: FlatStateIR,
  ctxVar: string,
  evVar: string,
  mode: "direct" | "initDefer" | "maybeDefer",
  tmpCounter: { n: number },
): string[] {
  const lines: string[] = [];
  const outSpec = fsm.machineOutput ?? targetState.finalOutput;
  lines.push("a._st = 1;");
  lines.push(`a._out = ${emitOutputValueExpr(pool, outSpec, ctxVar, evVar)};`);
  if (targetState.finalExitActions.length > 0) {
    lines.push(...emitActionStmts(pool, targetState.finalExitActions, ctxVar, evVar, mode, tmpCounter));
    lines.push(`a._c = ${ctxVar};`);
  }
  return lines;
}

function emitTransitionBody(
  pool: FnPool,
  fsm: FlatFsmIR,
  tr: FlatTransitionIR,
  ctxVar: string,
  evVar: string,
  mode: "direct" | "initDefer" | "maybeDefer",
  drainFnName: string | null,
  isInsideDrain: boolean,
  tmpCounter: { n: number },
): string[] {
  const lines: string[] = [];
  // Strict SCXML / XState v5 ordering: exit -> transition actions -> entry
  lines.push(...emitActionStmts(pool, tr.exitActions, ctxVar, evVar, mode, tmpCounter));
  lines.push(...emitActionStmts(pool, tr.transitionActions, ctxVar, evVar, mode, tmpCounter));
  lines.push(...emitActionStmts(pool, tr.entryActions, ctxVar, evVar, mode, tmpCounter));

  const targetState = fsm.states[tr.targetStateId];
  if (!tr.isTargetless) {
    lines.push(`a._s = ${tr.targetStateId};`);
  }
  lines.push(`a._c = ${ctxVar};`);

  if (!tr.isTargetless && targetState && targetState.isTopLevelFinal) {
    lines.push(...emitFinalCompletionStmts(pool, fsm, targetState, ctxVar, evVar, mode, tmpCounter));
  } else if (isInsideDrain) {
    lines.push(`__entered = ${tr.entersTargetLeaf ? 1 : 0};`);
  } else if (drainFnName !== null) {
    lines.push(`${drainFnName}(a, ${evVar}, ${tr.entersTargetLeaf ? 1 : 0});`);
  }
  return lines;
}

function emitBranchList(
  pool: FnPool,
  fsm: FlatFsmIR,
  branches: ReadonlyArray<FlatTransitionIR>,
  ctxVar: string,
  evVar: string,
  mode: "direct" | "initDefer" | "maybeDefer",
  drainFnName: string | null,
  isInsideDrain: boolean,
  retOnMatch: string,
  tmpCounter: { n: number },
  indent: string,
): string {
  const parts: string[] = [];
  for (let i = 0; i < branches.length; i++) {
    const b = branches[i];
    if (!b) continue;
    const bodyLines = emitTransitionBody(
      pool,
      fsm,
      b,
      ctxVar,
      evVar,
      mode,
      drainFnName,
      isInsideDrain,
      tmpCounter,
    );
    bodyLines.push(retOnMatch);
    const body = bodyLines.map((l) => `${indent}  ${l}`).join("\n");

    if (b.guard === undefined) {
      if (i === 0) {
        parts.push(bodyLines.map((l) => `${indent}${l}`).join("\n"));
      } else {
        parts.push(`${indent}else {\n${body}\n${indent}}`);
      }
      break;
    } else {
      const cond = emitGuardExpr(pool, b.guard, ctxVar, evVar);
      const kw = i === 0 ? "if" : "else if";
      parts.push(`${indent}${kw} (${cond}) {\n${body}\n${indent}}`);
    }
  }
  return parts.join("\n");
}

function emitCanExpr(
  pool: FnPool,
  branches: ReadonlyArray<FlatTransitionIR>,
  idx = 0,
): string {
  const b = branches[idx];
  if (!b) return "false";
  const effectful = !b.isTargetless || b.transitionActions.length > 0;
  const matchedStr = effectful ? "true" : "false";
  if (b.guard === undefined) return matchedStr;
  const gExpr = emitGuardExpr(pool, b.guard, "ctx", "ev");
  const restStr = emitCanExpr(pool, branches, idx + 1);
  if (effectful && restStr === "false") return gExpr;
  return `(${gExpr} ? ${matchedStr} : ${restStr})`;
}

/**
 * Emit a complete flat integer-tagged FSM implementation for `fsm`.
 */
export function emitFlatFsm(
  fsm: FlatFsmIR,
  prefix: string,
  rt: XStateRuntimeRefs,
): EmittedFsm {
  const pool = new FnPool(prefix);
  const tmpCounter = { n: 0 };

  const drainName = fsm.hasAlwaysOrNestedDone ? `${prefix}_drain` : null;
  const initName = `${prefix}_init`;
  const stepName = `${prefix}_step`;
  const canName = `${prefix}_can`;

  // 1. Optional drain loop for eventless `always` and nested `onDone` microsteps
  let drainDecl = "";
  if (drainName !== null) {
    const drainCases: string[] = [];
    for (const st of fsm.states) {
      const od = st.onDone;
      const hasAlways = st.alwaysBranches.length > 0;
      if (!od && !hasAlways) continue;

      const caseLines: string[] = [];
      caseLines.push(`      case ${st.id}: { /* ${st.path.join(".")} */`);

      if (od) {
        const outExpr = emitOutputValueExpr(pool, od.output, "ctx", "ev");
        caseLines.push("        if (__entered) {");
        caseLines.push("          __entered = 0;");
        caseLines.push(
          `          const __doneEv = { type: ${JSON.stringify(od.doneEventType)}, output: ${outExpr} };`,
        );
        caseLines.push(
          emitBranchList(
            pool,
            fsm,
            od.branches,
            "ctx",
            "__doneEv",
            "maybeDefer",
            null,
            true,
            "__prog = 1; break;",
            tmpCounter,
            "          ",
          ),
        );
        caseLines.push("        }");
      }

      if (hasAlways) {
        const alwaysBlock = emitBranchList(
          pool,
          fsm,
          st.alwaysBranches,
          "ctx",
          "ev",
          "maybeDefer",
          null,
          true,
          "__prog = 1; break;",
          tmpCounter,
          "        ",
        );
        if (od) {
          caseLines.push("        if (!__prog) {");
          caseLines.push(alwaysBlock);
          caseLines.push("        }");
        } else {
          caseLines.push(alwaysBlock);
        }
      }

      caseLines.push("        break;");
      caseLines.push("      }");
      drainCases.push(caseLines.join("\n"));
    }

    drainDecl = `function ${drainName}(a, ev, __entered) {
  for (let __iter = 0; __iter < 1000 && a._st === 0; __iter++) {
    const __prevS = a._s;
    const __prevC = a._c;
    let ctx = __prevC;
    let __prog = 0;
    switch (__prevS) {
${drainCases.join("\n")}
    }
    if (!__prog || (a._s === __prevS && a._c === __prevC)) break;
  }
}`;
  }

  // 2. Initial transition function `init(a, input)`
  const initLines: string[] = [];
  initLines.push("  const ev = { type: \"xstate.init\", input };");
  if (fsm.contextInit.kind === "none") {
    initLines.push("  let ctx = undefined;");
  } else if (fsm.contextInit.kind === "expr") {
    initLines.push(`  let ctx = (${fsm.contextInit.exprJs});`);
  } else if (fsm.contextInit.kind === "factory") {
    initLines.push(`  let ctx = (${fsm.contextInit.fnJs})({ input });`);
  } else {
    initLines.push(
      `  const __ci = (${fsm.contextInit.exprJs});\n  let ctx = typeof __ci === "function" ? __ci({ input }) : __ci;`,
    );
  }
  initLines.push(`  a._s = ${fsm.initialStateId};`);
  initLines.push("  a._c = ctx;");
  const initEntryLines = emitActionStmts(
    pool,
    fsm.initialEntryActions,
    "ctx",
    "ev",
    "initDefer",
    tmpCounter,
  );
  for (const l of initEntryLines) initLines.push(`  ${l}`);
  initLines.push("  a._c = ctx;");

  const initState = fsm.states[fsm.initialStateId];
  if (initState && initState.isTopLevelFinal) {
    for (const l of emitFinalCompletionStmts(pool, fsm, initState, "ctx", "ev", "initDefer", tmpCounter)) {
      initLines.push(`  ${l}`);
    }
  } else if (drainName !== null) {
    initLines.push(`  ${drainName}(a, ev, 1);`);
  }

  const initDecl = `function ${initName}(a, input) {\n${initLines.join("\n")}\n}`;

  // 3. Flat integer-tagged transition function `step(a, ev)`
  const stepStateCases: string[] = [];
  for (const st of fsm.states) {
    if (st.eventCases.length === 0 && st.wildcardBranches.length === 0) {
      if (drainName !== null && st.alwaysBranches.length > 0) {
        stepStateCases.push(
          `    case ${st.id}: /* ${st.path.join(".")} */\n      ${drainName}(a, ev, 0);\n      return 0;`,
        );
      }
      continue;
    }

    const evCases: string[] = [];
    for (const ec of st.eventCases) {
      const branchCode = emitBranchList(
        pool,
        fsm,
        ec.branches,
        "ctx",
        "ev",
        "direct",
        drainName,
        false,
        "return 1;",
        tmpCounter,
        "          ",
      );
      evCases.push(`        case ${JSON.stringify(ec.eventType)}: {\n${branchCode}\n          break;\n        }`);
    }

    if (st.wildcardBranches.length > 0) {
      const wildCode = emitBranchList(
        pool,
        fsm,
        st.wildcardBranches,
        "ctx",
        "ev",
        "direct",
        drainName,
        false,
        "return 1;",
        tmpCounter,
        "          ",
      );
      evCases.push(`        default: {\n${wildCode}\n          break;\n        }`);
    }

    const postNoMatch = drainName !== null ? `\n      ${drainName}(a, ev, 0);` : "";
    stepStateCases.push(
      `    case ${st.id}: /* ${st.path.join(".")} */\n      switch (ev.type) {\n${evCases.join("\n")}\n      }${postNoMatch}\n      return 0;`,
    );
  }

  const stepDecl = `function ${stepName}(a, ev) {
  let ctx = a._c;
  switch (a._s) {
${stepStateCases.join("\n")}
  }
  return 0;
}`;

  // 4. Pure side-effect-free `can(s, ctx, ev)`
  const canStateCases: string[] = [];
  for (const st of fsm.states) {
    if (st.eventCases.length === 0 && st.wildcardBranches.length === 0) continue;
    const evCases: string[] = [];
    for (const ec of st.eventCases) {
      evCases.push(
        `        case ${JSON.stringify(ec.eventType)}: return ${emitCanExpr(pool, ec.branches)};`,
      );
    }
    if (st.wildcardBranches.length > 0) {
      evCases.push(`        default: return ${emitCanExpr(pool, st.wildcardBranches)};`);
    }
    canStateCases.push(
      `    case ${st.id}:\n      switch (ev.type) {\n${evCases.join("\n")}\n      }\n      return false;`,
    );
  }

  const canDecl = `function ${canName}(s, ctx, ev) {
  switch (s) {
${canStateCases.join("\n")}
  }
  return false;
}`;

  // 5. Static metadata arrays
  const valuesJson = JSON.stringify(fsm.states.map((s) => s.value));
  const matchSetsJson = JSON.stringify(fsm.states.map((s) => s.matchPaths));
  const tagSetsJson = JSON.stringify(fsm.states.map((s) => s.tags));
  const finalsJson = JSON.stringify(fsm.states.map((s) => (s.isTopLevelFinal ? 1 : 0)));

  const fnDecls = pool.emitDecls();
  const helperDecls = [fnDecls, drainDecl, initDecl, stepDecl, canDecl]
    .filter((s) => s.length > 0)
    .join("\n");

  const machineExpr = `${rt.makeMachine}({
  id: ${JSON.stringify(fsm.id)},
  values: ${valuesJson},
  matchSets: ${matchSetsJson},
  tagSets: ${tagSetsJson},
  finals: ${finalsJson},
  init: ${initName},
  step: ${stepName},
  can: ${canName},
})`;

  return {
    machineExpr,
    helperDecls,
    usedRuntime: new Set<keyof XStateRuntimeRefs>(["makeMachine"]),
  };
}
