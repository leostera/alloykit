/**
 * Pure EffectIR -> zero-eval, zero-generator JS code generator.
 *
 * Invariant: ZERO imports from TypeScript, Effect, or any bundler
 * (enforced by `.semguard/rules/compiler-pure.dl`).
 */

import type { EffectIR, GenStep, LayerIR, MatchIR } from "./ir.js";

export interface RuntimeNames {
  readonly fail: string;
  readonly die: string;
  readonly isFail: string;
  readonly unwrapDie: string;
  readonly runSync: string;
  readonly runSyncExit: string;
  readonly runPromise: string;
  readonly runPromiseExit: string;
  readonly taggedError: string;
  readonly schemaFail: string;
  readonly schemaThrow: string;
}

export interface CodegenContext {
  readonly rt: RuntimeNames;
  readonly envVar: string;
  readonly usedRuntime: Set<keyof RuntimeNames>;
  varCounter: number;
}

function useRt(ctx: CodegenContext, key: keyof RuntimeNames): string {
  ctx.usedRuntime.add(key);
  return ctx.rt[key];
}

function freshVar(ctx: CodegenContext, prefix: string): string {
  return `${prefix}${ctx.varCounter++}`;
}

/**
 * Emit a self-contained JS function body (statements ending with `return ...`)
 * that evaluates `ir` in the zero-alloc calling convention:
 *   - Success: raw value `v`
 *   - Typed failure: `_fail(e)`
 *   - Defect: throws `_die(d)` (or raw JS error)
 */
export function emitEffectBody(ir: EffectIR, ctx: CodegenContext, envVar = ctx.envVar): string {
  const localCtx: CodegenContext = {
    rt: ctx.rt,
    envVar,
    usedRuntime: ctx.usedRuntime,
    get varCounter() {
      return ctx.varCounter;
    },
    set varCounter(v: number) {
      ctx.varCounter = v;
    },
  };
  return emitReturn(ir, localCtx);
}

/** Emit a lazy thunk `(env?) => ...` (sync or async based on `ir.caps.isAsync`). */
export function emitEffectThunk(ir: EffectIR, ctx: CodegenContext, includeEnvParam: boolean): string {
  const asyncKw = ir.caps.isAsync ? "async " : "";
  const param = includeEnvParam ? ctx.envVar : "";
  const body = emitEffectBody(ir, ctx, param);
  return `(${asyncKw}(${param}) => {\n${body}\n})`;
}

/** Emit statements that evaluate `ir` and assign the success-or-`_Fail` value to `outVar`. */
function emitEvalInto(ir: EffectIR, outVar: string, ctx: CodegenContext): string {
  const isFail = () => useRt(ctx, "isFail");

  switch (ir.kind) {
    case "Succeed":
      return `const ${outVar} = (${ir.expr});`;

    case "Fail":
      return `const ${outVar} = ${useRt(ctx, "fail")}(${ir.expr});`;

    case "Die":
      return `${useRt(ctx, "die")}(${ir.expr});`;

    case "Sync":
      return `const ${outVar} = (${ir.thunkExpr})();`;

    case "Promise":
      return `const ${outVar} = await (${ir.thunkExpr})();`;

    case "Service":
      return `const ${outVar} = ${ctx.envVar}[${JSON.stringify(ir.tag)}];`;

    case "SchemaDecode":
      return `const ${outVar} = (${ir.validatorCode})(${ir.inputExpr});`;

    case "CallCompiled": {
      const args = ir.passEnv ? [...ir.args, ctx.envVar] : ir.args;
      const awaitKw = ir.caps.isAsync ? "await " : "";
      return `const ${outVar} = ${awaitKw}(${ir.calleeExpr})(${args.join(", ")});`;
    }

    case "CallServiceMethod": {
      const awaitKw = ir.caps.isAsync ? "await " : "";
      return `const ${outVar} = ${awaitKw}(${ir.recvExpr}).${ir.method}(${ir.args.join(", ")});`;
    }

    case "Try": {
      const errVar = freshVar(ctx, "_e");
      const catchVal = ir.catchExpr
        ? `${useRt(ctx, "fail")}((${ir.catchExpr})(${errVar}))`
        : `${useRt(ctx, "fail")}(${errVar})`;
      return (
        `let ${outVar};\n` +
        `try { ${outVar} = (${ir.tryExpr})(); } catch (${errVar}) { ${outVar} = ${catchVal}; }`
      );
    }

    case "TryPromise": {
      const errVar = freshVar(ctx, "_e");
      const catchVal = ir.catchExpr
        ? `${useRt(ctx, "fail")}((${ir.catchExpr})(${errVar}))`
        : `${useRt(ctx, "fail")}(${errVar})`;
      return (
        `let ${outVar};\n` +
        `try { ${outVar} = await (${ir.tryExpr})(); } catch (${errVar}) { ${outVar} = ${catchVal}; }`
      );
    }

    case "Suspend":
      return emitEvalInto(ir.body, outVar, ctx);

    default: {
      // Complex combinator: evaluate in a zero-overhead inline IIFE
      const asyncKw = ir.caps.isAsync ? "async " : "";
      const awaitKw = ir.caps.isAsync ? "await " : "";
      const body = emitReturn(ir, ctx);
      return `const ${outVar} = ${awaitKw}(${asyncKw}() => {\n${body}\n})();`;
    }
  }
}

/** Emit statements that evaluate `ir` and `return` the result (in tail position). */
function emitReturn(ir: EffectIR, ctx: CodegenContext): string {
  const isFail = () => useRt(ctx, "isFail");

  switch (ir.kind) {
    case "Succeed":
      return `return (${ir.expr});`;

    case "Fail":
      return `return ${useRt(ctx, "fail")}(${ir.expr});`;

    case "Die":
      return `${useRt(ctx, "die")}(${ir.expr});`;

    case "Sync":
      return `return (${ir.thunkExpr})();`;

    case "Promise":
      return `return await (${ir.thunkExpr})();`;

    case "Service":
      return `return ${ctx.envVar}[${JSON.stringify(ir.tag)}];`;

    case "SchemaDecode":
      return `return (${ir.validatorCode})(${ir.inputExpr});`;

    case "CallCompiled": {
      const args = ir.passEnv ? [...ir.args, ctx.envVar] : ir.args;
      const awaitKw = ir.caps.isAsync ? "await " : "";
      return `return ${awaitKw}(${ir.calleeExpr})(${args.join(", ")});`;
    }

    case "CallServiceMethod": {
      const awaitKw = ir.caps.isAsync ? "await " : "";
      return `return ${awaitKw}(${ir.recvExpr}).${ir.method}(${ir.args.join(", ")});`;
    }

    case "Try": {
      const errVar = freshVar(ctx, "_e");
      const catchVal = ir.catchExpr
        ? `${useRt(ctx, "fail")}((${ir.catchExpr})(${errVar}))`
        : `${useRt(ctx, "fail")}(${errVar})`;
      return `try { return (${ir.tryExpr})(); } catch (${errVar}) { return ${catchVal}; }`;
    }

    case "TryPromise": {
      const errVar = freshVar(ctx, "_e");
      const catchVal = ir.catchExpr
        ? `${useRt(ctx, "fail")}((${ir.catchExpr})(${errVar}))`
        : `${useRt(ctx, "fail")}(${errVar})`;
      return `try { return await (${ir.tryExpr})(); } catch (${errVar}) { return ${catchVal}; }`;
    }

    case "Suspend":
      return emitReturn(ir.body, ctx);

    case "Map": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn (${ir.fnExpr})(${tmp});`;
      }
      return `${evalInner}\nif (${isFail()}(${tmp})) return ${tmp};\nreturn (${ir.fnExpr})(${tmp});`;
    }

    case "FlatMap": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      const bindLine = ir.param !== null ? `const ${ir.param} = ${tmp};\n` : "";
      const bodyCode = emitReturn(ir.body, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\n${bindLine}${bodyCode}`;
      }
      return `${evalInner}\nif (${isFail()}(${tmp})) return ${tmp};\n${bindLine}${bodyCode}`;
    }

    case "Tap": {
      const tmp = freshVar(ctx, "_r");
      const tapRes = freshVar(ctx, "_t");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      const bindLine = ir.param !== null ? `const ${ir.param} = ${tmp};\n` : "";
      const evalBody = emitEvalInto(ir.body, tapRes, ctx);
      const failInner = ir.inner.caps.canFail ? `if (${isFail()}(${tmp})) return ${tmp};\n` : "";
      const failTap = ir.body.caps.canFail ? `if (${isFail()}(${tapRes})) return ${tapRes};\n` : "";
      return `${evalInner}\n${failInner}${bindLine}${evalBody}\n${failTap}return ${tmp};`;
    }

    case "MapError": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn ${tmp};`;
      }
      return `${evalInner}\nif (${isFail()}(${tmp})) return ${useRt(ctx, "fail")}((${ir.fnExpr})(${tmp}.e));\nreturn ${tmp};`;
    }

    case "CatchAll": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn ${tmp};`;
      }
      const bindLine = ir.param !== null ? `const ${ir.param} = ${tmp}.e;\n` : "";
      const handlerCode = emitReturn(ir.handler, ctx);
      return `${evalInner}\nif (${isFail()}(${tmp})) {\n${bindLine}${handlerCode}\n}\nreturn ${tmp};`;
    }

    case "CatchTag": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn ${tmp};`;
      }
      const bindLine = ir.param !== null ? `const ${ir.param} = ${tmp}.e;\n` : "";
      const handlerCode = emitReturn(ir.handler, ctx);
      return (
        `${evalInner}\n` +
        `if (${isFail()}(${tmp}) && ${tmp}.e !== null && typeof ${tmp}.e === "object" && ${tmp}.e._tag === ${JSON.stringify(ir.tag)}) {\n` +
        `${bindLine}${handlerCode}\n}\nreturn ${tmp};`
      );
    }

    case "CatchTags": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail || ir.cases.length === 0) {
        return `${evalInner}\nreturn ${tmp};`;
      }
      const branches = ir.cases.map((c) => {
        const bindLine = c.param !== null ? `const ${c.param} = ${tmp}.e;\n` : "";
        return `  case ${JSON.stringify(c.tag)}: {\n${bindLine}${emitReturn(c.handler, ctx)}\n  }`;
      }).join("\n");
      return (
        `${evalInner}\n` +
        `if (${isFail()}(${tmp}) && ${tmp}.e !== null && typeof ${tmp}.e === "object") {\n` +
        `  switch (${tmp}.e._tag) {\n${branches}\n  }\n}\nreturn ${tmp};`
      );
    }

    case "CatchDefect": {
      const errVar = freshVar(ctx, "_d");
      const innerAsync = ir.inner.caps.isAsync ? "async " : "";
      const innerAwait = ir.inner.caps.isAsync ? "await " : "";
      const innerBody = emitReturn(ir.inner, ctx);
      const bindLine = ir.param !== null ? `const ${ir.param} = ${useRt(ctx, "unwrapDie")}(${errVar});\n` : "";
      const handlerCode = emitReturn(ir.handler, ctx);
      return (
        `try {\n  return ${innerAwait}(${innerAsync}() => {\n${innerBody}\n  })();\n} catch (${errVar}) {\n` +
        `${bindLine}${handlerCode}\n}`
      );
    }

    case "Ensuring": {
      const resVar = freshVar(ctx, "_r");
      const threwVar = freshVar(ctx, "_th");
      const errVar = freshVar(ctx, "_err");
      const finVar = freshVar(ctx, "_fin");
      const innerAsync = ir.inner.caps.isAsync ? "async " : "";
      const innerAwait = ir.inner.caps.isAsync ? "await " : "";
      const innerBody = emitReturn(ir.inner, ctx);
      const finEval = emitEvalInto(ir.finalizer, finVar, ctx);
      return (
        `let ${resVar}, ${threwVar} = false, ${errVar};\n` +
        `try {\n  ${resVar} = ${innerAwait}(${innerAsync}() => {\n${innerBody}\n  })();\n} catch (_e) { ${threwVar} = true; ${errVar} = _e; }\n` +
        `${finEval}\n` +
        `if (${threwVar}) throw ${errVar};\n` +
        `return ${resVar};`
      );
    }

    case "All": {
      if (ir.items.length === 0) return "return [];";
      if (ir.concurrent && ir.caps.isAsync) {
        const arrVar = freshVar(ctx, "_all");
        const itemThunks = ir.items.map((item) => {
          const a = item.caps.isAsync ? "async " : "";
          return `(${a}() => {\n${emitReturn(item, ctx)}\n})()`;
        });
        const itemVar = freshVar(ctx, "_ai");
        return (
          `const ${arrVar} = await Promise.all([${itemThunks.join(", ")}]);\n` +
          `for (let ${itemVar} = 0; ${itemVar} < ${arrVar}.length; ${itemVar}++) {\n` +
          `  if (${isFail()}(${arrVar}[${itemVar}])) return ${arrVar}[${itemVar}];\n` +
          `}\nreturn ${arrVar};`
        );
      }
      // Sequential Effect.all (exact short-circuit order)
      const outVars: string[] = [];
      const lines: string[] = [];
      for (const item of ir.items) {
        const v = freshVar(ctx, "_a");
        outVars.push(v);
        lines.push(emitEvalInto(item, v, ctx));
        if (item.caps.canFail) {
          lines.push(`if (${isFail()}(${v})) return ${v};`);
        }
      }
      lines.push(`return [${outVars.join(", ")}];`);
      return lines.join("\n");
    }

    case "Gen":
      return emitGenSteps(ir.steps, ctx);

    case "ProvideService": {
      const nextEnv = freshVar(ctx, "_env");
      const base = ctx.envVar ? `...${ctx.envVar}, ` : "";
      const innerBody = emitEffectBody(ir.inner, ctx, nextEnv);
      return `const ${nextEnv} = { ${base}[${JSON.stringify(ir.tag)}]: (${ir.implExpr}) };\n${innerBody}`;
    }

    case "ProvideLayer": {
      const memo = new Map<string, string>(); // layer.id -> built env object var
      const lines: string[] = [];
      const layerEnvVar = emitLayerBuild(ir.layer, ctx, ctx.envVar, memo, lines);
      const nextEnv = freshVar(ctx, "_env");
      const base = ctx.envVar ? `...${ctx.envVar}, ` : "";
      lines.push(`const ${nextEnv} = { ${base}...${layerEnvVar} };`);
      lines.push(emitEffectBody(ir.inner, ctx, nextEnv));
      return lines.join("\n");
    }
  }
}

/**
 * Emit diamond-memoized Layer construction.
 * Each unique Layer `id` in a DAG is evaluated AT MOST ONCE per `provide` scope,
 * matching Effect's Layer memoization semantics.
 */
function emitLayerBuild(
  layer: LayerIR,
  ctx: CodegenContext,
  parentEnvVar: string,
  memo: Map<string, string>,
  lines: string[],
): string {
  const existing = memo.get(layer.id);
  if (existing) return existing;

  const envOut = freshVar(ctx, "_L");
  memo.set(layer.id, envOut);

  switch (layer.kind) {
    case "LayerSucceed":
      lines.push(`const ${envOut} = { [${JSON.stringify(layer.tag)}]: (${layer.implExpr}) };`);
      return envOut;

    case "LayerSync":
      lines.push(`const ${envOut} = { [${JSON.stringify(layer.tag)}]: (${layer.thunkExpr})() };`);
      return envOut;

    case "LayerEffect": {
      const svcVal = freshVar(ctx, "_svc");
      const subCtx: CodegenContext = {
        rt: ctx.rt,
        envVar: parentEnvVar,
        usedRuntime: ctx.usedRuntime,
        get varCounter() {
          return ctx.varCounter;
        },
        set varCounter(v: number) {
          ctx.varCounter = v;
        },
      };
      lines.push(emitEvalInto(layer.effect, svcVal, subCtx));
      if (layer.effect.caps.canFail) {
        lines.push(`if (${useRt(ctx, "isFail")}(${svcVal})) return ${svcVal};`);
      }
      lines.push(`const ${envOut} = { [${JSON.stringify(layer.tag)}]: ${svcVal} };`);
      return envOut;
    }

    case "LayerMerge": {
      const parts: string[] = [];
      for (const child of layer.layers) {
        const childVar = emitLayerBuild(child, ctx, parentEnvVar, memo, lines);
        parts.push(`...${childVar}`);
      }
      lines.push(`const ${envOut} = { ${parts.join(", ")} };`);
      return envOut;
    }

    case "LayerProvide": {
      const depVar = emitLayerBuild(layer.dependency, ctx, parentEnvVar, memo, lines);
      const mergedParent = freshVar(ctx, "_lp");
      const base = parentEnvVar ? `...${parentEnvVar}, ` : "";
      lines.push(`const ${mergedParent} = { ${base}...${depVar} };`);
      const targetVar = emitLayerBuild(layer.target, ctx, mergedParent, memo, lines);
      lines.push(`const ${envOut} = ${targetVar};`);
      return envOut;
    }
  }
}

function emitGenSteps(steps: ReadonlyArray<GenStep>, ctx: CodegenContext): string {
  const isFail = () => useRt(ctx, "isFail");
  const lines: string[] = [];

  for (const step of steps) {
    switch (step.kind) {
      case "YieldBind": {
        const tmp = freshVar(ctx, "_y");
        lines.push(emitEvalInto(step.effect, tmp, ctx));
        if (step.effect.caps.canFail) {
          lines.push(`if (${isFail()}(${tmp})) return ${tmp};`);
        }
        lines.push(`${step.declKind} ${step.pattern} = ${tmp};`);
        break;
      }

      case "YieldAssign": {
        const tmp = freshVar(ctx, "_y");
        lines.push(emitEvalInto(step.effect, tmp, ctx));
        if (step.effect.caps.canFail) {
          lines.push(`if (${isFail()}(${tmp})) return ${tmp};`);
        }
        lines.push(`${step.target} ${step.op} ${tmp};`);
        break;
      }

      case "YieldExpr": {
        const tmp = freshVar(ctx, "_y");
        lines.push(emitEvalInto(step.effect, tmp, ctx));
        if (step.effect.caps.canFail) {
          lines.push(`if (${isFail()}(${tmp})) return ${tmp};`);
        }
        break;
      }

      case "YieldReturn":
        lines.push(emitReturn(step.effect, ctx));
        break;

      case "RawStmt":
        lines.push(step.code);
        break;

      case "ReturnExpr":
        lines.push(step.expr !== null ? `return (${step.expr});` : "return;");
        break;

      case "If": {
        const thenCode = emitGenSteps(step.thenSteps, ctx);
        if (step.elseSteps) {
          const elseCode = emitGenSteps(step.elseSteps, ctx);
          lines.push(`if (${step.cond}) {\n${thenCode}\n} else {\n${elseCode}\n}`);
        } else {
          lines.push(`if (${step.cond}) {\n${thenCode}\n}`);
        }
        break;
      }

      case "Loop": {
        const bodyCode = emitGenSteps(step.bodySteps, ctx);
        lines.push(`${step.header} {\n${bodyCode}\n}`);
        break;
      }
    }
  }

  return lines.join("\n");
}

/** Emit a compiled `Match.value(x).pipe(Match.tag(...), ...)` as a flat `switch` IIFE. */
export function emitMatchExpr(m: MatchIR, ctx: CodegenContext): string {
  const mv = freshVar(ctx, "_m");
  const cases = m.cases.map((c) => {
    const bind = c.param !== null ? `const ${c.param} = ${mv}; ` : "";
    return `case ${JSON.stringify(c.tag)}: { ${bind}return (${c.bodyExpr}); }`;
  }).join("\n  ");
  const defBranch = m.defaultCase
    ? `default: { ${m.defaultCase.param !== null ? `const ${m.defaultCase.param} = ${mv}; ` : ""}return (${m.defaultCase.bodyExpr}); }`
    : `default: throw new Error("Match non-exhaustive: " + String(${mv}?._tag));`;
  return `(() => {\n  const ${mv} = (${m.valueExpr});\n  switch (${mv}._tag) {\n  ${cases}\n  ${defBranch}\n  }\n})()`;
}
