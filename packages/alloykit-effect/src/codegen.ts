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
  readonly unknownError: string;
  readonly makeStandardSchema: string;
}

export interface CodegenContext {
  readonly rt: RuntimeNames;
  readonly envVar: string;
  readonly usedRuntime: Set<keyof RuntimeNames>;
  /** When set (hybrid/bridge mode), ExitWrap constructs native Exit.succeed/fail/die. */
  readonly nativeExitNs?: string | null;
  /** Active lexical scope finalizer stack variable inside `Effect.scoped`. */
  readonly scopeVar?: string | null;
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
    nativeExitNs: ctx.nativeExitNs ?? null,
    scopeVar: ctx.scopeVar ?? null,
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
        : `${useRt(ctx, "fail")}(${useRt(ctx, "unknownError")}(${errVar}, "An error occurred in Effect.try"))`;
      return (
        `let ${outVar};\n` +
        `try { ${outVar} = (${ir.tryExpr})(); } catch (${errVar}) { ${outVar} = ${catchVal}; }`
      );
    }

    case "TryPromise": {
      const errVar = freshVar(ctx, "_e");
      const catchVal = ir.catchExpr
        ? `${useRt(ctx, "fail")}((${ir.catchExpr})(${errVar}))`
        : `${useRt(ctx, "fail")}(${useRt(ctx, "unknownError")}(${errVar}, "An error occurred in Effect.tryPromise"))`;
      return (
        `let ${outVar};\n` +
        `try { ${outVar} = await (${ir.tryExpr})(); } catch (${errVar}) { ${outVar} = ${catchVal}; }`
      );
    }

    case "Suspend":
      return emitEvalInto(ir.body, outVar, ctx);

    case "Map": {
      const innerVar = freshVar(ctx, "_m");
      const evalInner = emitEvalInto(ir.inner, innerVar, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nconst ${outVar} = (${ir.fnExpr})(${innerVar});`;
      }
      return `${evalInner}\nconst ${outVar} = ${isFail()}(${innerVar}) ? ${innerVar} : (${ir.fnExpr})(${innerVar});`;
    }

    case "CatchTags": {
      const innerVar = freshVar(ctx, "_ct");
      const evalInner = emitEvalInto(ir.inner, innerVar, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nconst ${outVar} = ${innerVar};`;
      }
      const cases = ir.cases.map((c) => {
        const bindLine = c.param !== null ? `const ${c.param} = ${innerVar}.e;\n` : "";
        const hVar = freshVar(ctx, "_ch");
        const evalH = emitEvalInto(c.handler, hVar, ctx);
        return `  case ${JSON.stringify(c.tag)}: {\n${bindLine}${evalH}\n${outVar} = ${hVar};\nbreak;\n  }`;
      });
      return (
        `let ${outVar};\n${evalInner}\n` +
        `if (${isFail()}(${innerVar}) && ${innerVar}.e !== null && typeof ${innerVar}.e === "object") {\n` +
        `  switch (${innerVar}.e._tag) {\n${cases.join("\n")}\n  default: ${outVar} = ${innerVar};\n  }\n` +
        `} else { ${outVar} = ${innerVar}; }`
      );
    }

    case "CatchTag": {
      const innerVar = freshVar(ctx, "_ct");
      const evalInner = emitEvalInto(ir.inner, innerVar, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nconst ${outVar} = ${innerVar};`;
      }
      const bindLine = ir.param !== null ? `const ${ir.param} = ${innerVar}.e;\n` : "";
      const hVar = freshVar(ctx, "_ch");
      const evalH = emitEvalInto(ir.handler, hVar, ctx);
      return (
        `let ${outVar};\n${evalInner}\n` +
        `if (${isFail()}(${innerVar}) && ${innerVar}.e !== null && typeof ${innerVar}.e === "object" && ${innerVar}.e._tag === ${JSON.stringify(ir.tag)}) {\n` +
        `${bindLine}${evalH}\n${outVar} = ${hVar};\n} else { ${outVar} = ${innerVar}; }`
      );
    }

    case "CatchAll": {
      const innerVar = freshVar(ctx, "_ca");
      const evalInner = emitEvalInto(ir.inner, innerVar, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nconst ${outVar} = ${innerVar};`;
      }
      const bindLine = ir.param !== null ? `const ${ir.param} = ${innerVar}.e;\n` : "";
      const hVar = freshVar(ctx, "_ch");
      const evalH = emitEvalInto(ir.handler, hVar, ctx);
      return (
        `let ${outVar};\n${evalInner}\n` +
        `if (${isFail()}(${innerVar})) {\n${bindLine}${evalH}\n${outVar} = ${hVar};\n} else { ${outVar} = ${innerVar}; }`
      );
    }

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
        : `${useRt(ctx, "fail")}(${useRt(ctx, "unknownError")}(${errVar}, "An error occurred in Effect.try"))`;
      return `try { return (${ir.tryExpr})(); } catch (${errVar}) { return ${catchVal}; }`;
    }

    case "TryPromise": {
      const errVar = freshVar(ctx, "_e");
      const catchVal = ir.catchExpr
        ? `${useRt(ctx, "fail")}((${ir.catchExpr})(${errVar}))`
        : `${useRt(ctx, "fail")}(${useRt(ctx, "unknownError")}(${errVar}, "An error occurred in Effect.tryPromise"))`;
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
      const innerBody = emitReturn(ir.inner, ctx);
      const bindLine = ir.param !== null ? `const ${ir.param} = ${useRt(ctx, "unwrapDie")}(${errVar});\n` : "";
      const handlerCode = emitReturn(ir.handler, ctx);
      // #7 Cross-Engine JIT Fix: flatten synchronous CatchDefect without an IIFE closure (10.9x smaller V8 bytecode, unlocks JSC FTL!)
      if (!ir.inner.caps.isAsync) {
        return `try {\n${innerBody}\n} catch (${errVar}) {\n${bindLine}${handlerCode}\n}`;
      }
      return (
        `try {\n  return await (async () => {\n${innerBody}\n  })();\n} catch (${errVar}) {\n` +
        `${bindLine}${handlerCode}\n}`
      );
    }

    case "CatchIf": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn ${tmp};`;
      }
      const bindLine = ir.param !== null ? `const ${ir.param} = ${tmp}.e;\n` : "";
      const handlerCode = emitReturn(ir.handler, ctx);
      return (
        `${evalInner}\n` +
        `if (${isFail()}(${tmp}) && (${ir.predExpr})(${tmp}.e)) {\n${bindLine}${handlerCode}\n}\nreturn ${tmp};`
      );
    }

    case "Ensuring": {
      const resVar = freshVar(ctx, "_r");
      const threwVar = freshVar(ctx, "_th");
      const errVar = freshVar(ctx, "_err");
      const finVar = freshVar(ctx, "_fin");
      const finEval = emitEvalInto(ir.finalizer, finVar, ctx);
      if (!ir.inner.caps.isAsync) {
        const innerTmp = freshVar(ctx, "_er");
        const flatEval = emitEvalInto(ir.inner, innerTmp, ctx);
        if (!/\breturn\b/.test(flatEval)) {
          return (
            `let ${resVar}, ${threwVar} = false, ${errVar};\n` +
            `try {\n${flatEval}\n  ${resVar} = ${innerTmp};\n} catch (_e) { ${threwVar} = true; ${errVar} = _e; }\n` +
            `${finEval}\n` +
            `if (${threwVar}) throw ${errVar};\n` +
            `return ${resVar};`
          );
        }
      }
      const innerAsync = ir.inner.caps.isAsync ? "async " : "";
      const innerAwait = ir.inner.caps.isAsync ? "await " : "";
      const innerBody = emitReturn(ir.inner, ctx);
      return (
        `let ${resVar}, ${threwVar} = false, ${errVar};\n` +
        `try {\n  ${resVar} = ${innerAwait}(${innerAsync}() => {\n${innerBody}\n  })();\n} catch (_e) { ${threwVar} = true; ${errVar} = _e; }\n` +
        `${finEval}\n` +
        `if (${threwVar}) throw ${errVar};\n` +
        `return ${resVar};`
      );
    }

    case "ExitWrap": {
      const awaitKw = ir.inner.caps.isAsync ? "await " : "";
      const asyncKw = ir.inner.caps.isAsync ? "async " : "";
      if (ctx.nativeExitNs) {
        const resVar = freshVar(ctx, "_exr");
        const errVar = freshVar(ctx, "_exe");
        if (!ir.inner.caps.isAsync) {
          const flatEval = emitEvalInto(ir.inner, resVar, ctx);
          if (!/\breturn\b/.test(flatEval)) {
            return (
              `try {\n${flatEval}\n` +
              `  return ${isFail()}(${resVar}) ? ${ctx.nativeExitNs}.fail(${resVar}.e) : ${ctx.nativeExitNs}.succeed(${resVar});\n` +
              `} catch (${errVar}) {\n  return ${ctx.nativeExitNs}.die(${useRt(ctx, "unwrapDie")}(${errVar}));\n}`
            );
          }
        }
        const innerBody = emitReturn(ir.inner, ctx);
        return (
          `try {\n  const ${resVar} = ${awaitKw}(${asyncKw}() => {\n${innerBody}\n  })();\n` +
          `  return ${isFail()}(${resVar}) ? ${ctx.nativeExitNs}.fail(${resVar}.e) : ${ctx.nativeExitNs}.succeed(${resVar});\n` +
          `} catch (${errVar}) {\n  return ${ctx.nativeExitNs}.die(${useRt(ctx, "unwrapDie")}(${errVar}));\n}`
        );
      }
      const innerBody = emitReturn(ir.inner, ctx);
      const runner = ir.inner.caps.isAsync ? useRt(ctx, "runPromiseExit") : useRt(ctx, "runSyncExit");
      return `return ${awaitKw}${runner}(${asyncKw}() => {\n${innerBody}\n});`;
    }

    case "Flip": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      return `${evalInner}\nif (${isFail()}(${tmp})) return ${tmp}.e;\nreturn ${useRt(ctx, "fail")}(${tmp});`;
    }

    case "OrDie": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn ${tmp};`;
      }
      const dieArg = ir.mapFnExpr ? `(${ir.mapFnExpr})(${tmp}.e)` : `${tmp}.e`;
      return `${evalInner}\nif (${isFail()}(${tmp})) ${useRt(ctx, "die")}(${dieArg});\nreturn ${tmp};`;
    }

    case "Ignore": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      return `${evalInner}\nreturn undefined;`;
    }

    case "As": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn (${ir.valueExpr});`;
      }
      return `${evalInner}\nif (${isFail()}(${tmp})) return ${tmp};\nreturn (${ir.valueExpr});`;
    }

    case "TapError": {
      const tmp = freshVar(ctx, "_r");
      const tapRes = freshVar(ctx, "_te");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn ${tmp};`;
      }
      const cond = ir.tag !== null
        ? `${isFail()}(${tmp}) && ${tmp}.e !== null && typeof ${tmp}.e === "object" && ${tmp}.e._tag === ${JSON.stringify(ir.tag)}`
        : `${isFail()}(${tmp})`;
      const bindLine = ir.param !== null ? `const ${ir.param} = ${tmp}.e;\n` : "";
      const evalTap = emitEvalInto(ir.body, tapRes, ctx);
      const failTap = ir.body.caps.canFail ? `if (${isFail()}(${tapRes})) return ${tapRes};\n` : "";
      return `${evalInner}\nif (${cond}) {\n${bindLine}${evalTap}\n${failTap}}\nreturn ${tmp};`;
    }

    case "MapBoth": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn (${ir.onSuccessExpr})(${tmp});`;
      }
      return `${evalInner}\nif (${isFail()}(${tmp})) return ${useRt(ctx, "fail")}((${ir.onFailureExpr})(${tmp}.e));\nreturn (${ir.onSuccessExpr})(${tmp});`;
    }

    case "Match": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\nreturn (${ir.onSuccessExpr})(${tmp});`;
      }
      return `${evalInner}\nif (${isFail()}(${tmp})) return (${ir.onFailureExpr})(${tmp}.e);\nreturn (${ir.onSuccessExpr})(${tmp});`;
    }

    case "MatchEffect": {
      const tmp = freshVar(ctx, "_r");
      const evalInner = emitEvalInto(ir.inner, tmp, ctx);
      const okBind = ir.okParam !== null ? `const ${ir.okParam} = ${tmp};\n` : "";
      const okCode = emitReturn(ir.okBody, ctx);
      if (!ir.inner.caps.canFail) {
        return `${evalInner}\n${okBind}${okCode}`;
      }
      const errBind = ir.errParam !== null ? `const ${ir.errParam} = ${tmp}.e;\n` : "";
      const errCode = emitReturn(ir.errBody, ctx);
      return `${evalInner}\nif (${isFail()}(${tmp})) {\n${errBind}${errCode}\n}\n${okBind}${okCode}`;
    }

    case "Zip": {
      const lv = freshVar(ctx, "_zl");
      const rv = freshVar(ctx, "_zr");
      const evalL = emitEvalInto(ir.left, lv, ctx);
      const failL = ir.left.caps.canFail ? `if (${isFail()}(${lv})) return ${lv};\n` : "";
      const evalR = emitEvalInto(ir.right, rv, ctx);
      const failR = ir.right.caps.canFail ? `if (${isFail()}(${rv})) return ${rv};\n` : "";
      const ret = ir.mode === "both" ? `[${lv}, ${rv}]` : ir.mode === "left" ? lv : rv;
      return `${evalL}\n${failL}${evalR}\n${failR}return ${ret};`;
    }

    case "ForEach": {
      const idxVar = freshVar(ctx, "_fi");
      const itVar = freshVar(ctx, "_fe");
      const outVar = freshVar(ctx, "_fo");
      const resVar = freshVar(ctx, "_fr");
      const itemBind = ir.itemParam !== null ? `const ${ir.itemParam} = ${itVar};\n` : "";
      const idxBind = ir.indexParam !== null ? `const ${ir.indexParam} = ${idxVar};\n` : "";

      if (ir.concurrent && ir.caps.isAsync) {
        const asyncKw = ir.body.caps.isAsync ? "async " : "";
        const bodyCode = emitReturn(ir.body, ctx);
        const arrVar = freshVar(ctx, "_fa");
        const scanVar = freshVar(ctx, "_fs");
        return (
          `const ${arrVar} = await Promise.all(Array.from(${ir.itemsExpr}, ${asyncKw}(${itVar}, ${idxVar}) => {\n${itemBind}${idxBind}${bodyCode}\n}));\n` +
          `for (let ${scanVar} = 0; ${scanVar} < ${arrVar}.length; ${scanVar}++) {\n  if (${isFail()}(${arrVar}[${scanVar}])) return ${arrVar}[${scanVar}];\n}\n` +
          (ir.discard ? "return undefined;" : `return ${arrVar};`)
        );
      }

      const evalBody = emitEvalInto(ir.body, resVar, ctx);
      const failCheck = ir.body.caps.canFail ? `  if (${isFail()}(${resVar})) return ${resVar};\n` : "";
      const initOut = ir.discard ? "" : `const ${outVar} = [];\n`;
      const pushOut = ir.discard ? "" : `  ${outVar}.push(${resVar});\n`;
      const retOut = ir.discard ? "return undefined;" : `return ${outVar};`;
      return (
        `${initOut}let ${idxVar} = 0;\n` +
        `for (const ${itVar} of (${ir.itemsExpr})) {\n` +
        `${itemBind}${idxBind}  ${evalBody}\n${failCheck}${pushOut}  ${idxVar}++;\n}\n${retOut}`
      );
    }

    case "AcquireUseRelease": {
      const resVar = freshVar(ctx, "_acq");
      const outVar = freshVar(ctx, "_use");
      const threwVar = freshVar(ctx, "_ath");
      const errVar = freshVar(ctx, "_aerr");
      const exitVar = freshVar(ctx, "_aex");
      const relVar = freshVar(ctx, "_arel");

      const evalAcq = emitEvalInto(ir.acquire, resVar, ctx);
      const failAcq = ir.acquire.caps.canFail ? `if (${isFail()}(${resVar})) return ${resVar};\n` : "";

      const useAsync = ir.useBody.caps.isAsync ? "async " : "";
      const useAwait = ir.useBody.caps.isAsync ? "await " : "";
      const useBind = ir.useParam !== null ? `const ${ir.useParam} = ${resVar};\n` : "";
      const useCode = emitReturn(ir.useBody, ctx);

      const relResBind = ir.releaseResParam !== null ? `const ${ir.releaseResParam} = ${resVar};\n` : "";
      const relExitBind = ir.releaseExitParam !== null
        ? `const ${ir.releaseExitParam} = ${threwVar} ? { _tag: "Failure", cause: { _tag: "Die", defect: ${useRt(ctx, "unwrapDie")}(${errVar}), reasons: [{ _tag: "Die", defect: ${useRt(ctx, "unwrapDie")}(${errVar}) }] } } : ${isFail()}(${outVar}) ? { _tag: "Failure", cause: { _tag: "Fail", error: ${outVar}.e, reasons: [{ _tag: "Fail", error: ${outVar}.e }] } } : { _tag: "Success", value: ${outVar} };\n`
        : "";
      const evalRel = emitEvalInto(ir.releaseBody, relVar, ctx);

      const relFailProp = ir.releaseBody.caps.canFail
        ? `  if (${isFail()}(${relVar})) return ${relVar};\n`
        : "";
      return (
        `${evalAcq}\n${failAcq}` +
        `let ${outVar}, ${threwVar} = false, ${errVar};\n` +
        `try {\n  ${outVar} = ${useAwait}(${useAsync}() => {\n${useBind}${useCode}\n  })();\n} catch (${exitVar}) { ${threwVar} = true; ${errVar} = ${exitVar}; }\n` +
        `{\n${relResBind}${relExitBind}${evalRel}\n${relFailProp}}\n` +
        `if (${threwVar}) throw ${errVar};\n` +
        `return ${outVar};`
      );
    }

    case "AllRecord": {
      if (ir.entries.length === 0) return "return {};";
      if (ir.concurrent && ir.caps.isAsync) {
        const arrVar = freshVar(ctx, "_ar");
        const scanVar = freshVar(ctx, "_as");
        const thunks = ir.entries.map((ent) => {
          const a = ent.effect.caps.isAsync ? "async " : "";
          return `(${a}() => {\n${emitReturn(ent.effect, ctx)}\n})()`;
        });
        const fields = ir.entries.map((ent, idx) => `[${JSON.stringify(ent.key)}]: ${arrVar}[${idx}]`).join(", ");
        return (
          `const ${arrVar} = await Promise.all([${thunks.join(", ")}]);\n` +
          `for (let ${scanVar} = 0; ${scanVar} < ${arrVar}.length; ${scanVar}++) {\n  if (${isFail()}(${arrVar}[${scanVar}])) return ${arrVar}[${scanVar}];\n}\n` +
          `return { ${fields} };`
        );
      }
      const lines: string[] = [];
      const fields: string[] = [];
      for (const ent of ir.entries) {
        const v = freshVar(ctx, "_ak");
        lines.push(emitEvalInto(ent.effect, v, ctx));
        if (ent.effect.caps.canFail) lines.push(`if (${isFail()}(${v})) return ${v};`);
        fields.push(`[${JSON.stringify(ent.key)}]: ${v}`);
      }
      lines.push(`return { ${fields.join(", ")} };`);
      return lines.join("\n");
    }

    case "Filter": {
      const idxVar = freshVar(ctx, "_fi");
      const itVar = freshVar(ctx, "_fe");
      const outVar = freshVar(ctx, "_fo");
      const okVar = freshVar(ctx, "_fp");
      const itemBind = ir.itemParam !== null ? `const ${ir.itemParam} = ${itVar};\n` : "";
      const idxBind = ir.indexParam !== null ? `const ${ir.indexParam} = ${idxVar};\n` : "";
      const evalPred = emitEvalInto(ir.pred, okVar, ctx);
      const failCheck = ir.pred.caps.canFail ? `  if (${isFail()}(${okVar})) return ${okVar};\n` : "";
      return (
        `const ${outVar} = [];\nlet ${idxVar} = 0;\n` +
        `for (const ${itVar} of (${ir.itemsExpr})) {\n` +
        `${itemBind}${idxBind}  ${evalPred}\n${failCheck}  if (${okVar}) ${outVar}.push(${itVar});\n  ${idxVar}++;\n}\nreturn ${outVar};`
      );
    }

    case "Partition": {
      const idxVar = freshVar(ctx, "_pi");
      const itVar = freshVar(ctx, "_pe");
      const leftVar = freshVar(ctx, "_pl");
      const rightVar = freshVar(ctx, "_pr");
      const resVar = freshVar(ctx, "_pv");
      const itemBind = ir.itemParam !== null ? `const ${ir.itemParam} = ${itVar};\n` : "";
      const idxBind = ir.indexParam !== null ? `const ${ir.indexParam} = ${idxVar};\n` : "";
      const evalBody = emitEvalInto(ir.body, resVar, ctx);
      return (
        `const ${leftVar} = [], ${rightVar} = [];\nlet ${idxVar} = 0;\n` +
        `for (const ${itVar} of (${ir.itemsExpr})) {\n` +
        `${itemBind}${idxBind}  ${evalBody}\n  if (${isFail()}(${resVar})) ${rightVar}.push(${resVar}.e); else ${leftVar}.push(${resVar});\n  ${idxVar}++;\n}\nreturn [${leftVar}, ${rightVar}];`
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

    case "Scoped": {
      const scVar = freshVar(ctx, "_sc");
      const resVar = freshVar(ctx, "_sr");
      const threwVar = freshVar(ctx, "_st");
      const errVar = freshVar(ctx, "_se");
      const exitVar = freshVar(ctx, "_sx");
      const idxVar = freshVar(ctx, "_si");
      const scCtx: CodegenContext = {
        rt: ctx.rt,
        envVar: ctx.envVar,
        usedRuntime: ctx.usedRuntime,
        nativeExitNs: ctx.nativeExitNs ?? null,
        scopeVar: scVar,
        get varCounter() { return ctx.varCounter; },
        set varCounter(v: number) { ctx.varCounter = v; },
      };
      const isAsync = ir.caps.isAsync;
      const asyncKw = isAsync ? "async " : "";
      const awaitKw = isAsync ? "await " : "";
      const bodyCode = emitReturn(ir.body, scCtx);
      const mkExit = ctx.nativeExitNs
        ? `${threwVar} ? ${ctx.nativeExitNs}.die(${useRt(ctx, "unwrapDie")}(${errVar})) : ${isFail()}(${resVar}) ? ${ctx.nativeExitNs}.fail(${resVar}.e) : ${ctx.nativeExitNs}.succeed(${resVar})`
        : `${threwVar} ? { _tag: "Failure", cause: { _tag: "Die", defect: ${useRt(ctx, "unwrapDie")}(${errVar}), reasons: [{ _tag: "Die", defect: ${useRt(ctx, "unwrapDie")}(${errVar}) }] } } : ${isFail()}(${resVar}) ? { _tag: "Failure", cause: { _tag: "Fail", error: ${resVar}.e, reasons: [{ _tag: "Fail", error: ${resVar}.e }] } } : { _tag: "Success", value: ${resVar} }`;
      return (
        `const ${scVar} = [];\nlet ${resVar}, ${threwVar} = false, ${errVar};\n` +
        `try {\n  ${resVar} = ${awaitKw}(${asyncKw}() => {\n${bodyCode}\n  })();\n} catch (_e) { ${threwVar} = true; ${errVar} = _e; }\n` +
        `if (${scVar}.length > 0) {\n  const ${exitVar} = ${mkExit};\n  for (let ${idxVar} = ${scVar}.length - 1; ${idxVar} >= 0; ${idxVar}--) {\n    ${awaitKw}${scVar}[${idxVar}](${exitVar});\n  }\n}\n` +
        `if (${threwVar}) throw ${errVar};\nreturn ${resVar};`
      );
    }

    case "AcquireRelease": {
      const scVar = ctx.scopeVar;
      if (!scVar) throw new Error("AcquireRelease emitted outside Scoped context");
      const resVar = freshVar(ctx, "_ar");
      const evalAcq = emitEvalInto(ir.acquire, resVar, ctx);
      const failCheck = ir.acquire.caps.canFail ? `if (${isFail()}(${resVar})) return ${resVar};\n` : "";
      const relAsync = ir.release.caps.isAsync ? "async " : "";
      const exitParam = ir.releaseExitParam ?? "_ex";
      const resBind = ir.releaseParam !== null ? `const ${ir.releaseParam} = ${resVar};\n` : "";
      const relBody = emitReturn(ir.release, ctx);
      return (
        `${evalAcq}\n${failCheck}` +
        `${scVar}.push(${relAsync}(${exitParam}) => {\n${resBind}${relBody}\n});\n` +
        `return ${resVar};`
      );
    }

    case "AddFinalizer": {
      const scVar = ctx.scopeVar;
      if (!scVar) throw new Error("AddFinalizer emitted outside Scoped context");
      const finAsync = ir.finalizer.caps.isAsync ? "async " : "";
      const exitParam = ir.exitParam ?? "_ex";
      const finBody = emitReturn(ir.finalizer, ctx);
      return `${scVar}.push(${finAsync}(${exitParam}) => {\n${finBody}\n});\nreturn undefined;`;
    }

    case "ProvideService": {
      const nextEnv = freshVar(ctx, "_env");
      const base = ctx.envVar ? `...${ctx.envVar}, ` : "";
      const innerBody = emitEffectBody(ir.inner, ctx, nextEnv);
      return `const ${nextEnv} = { ${base}[${JSON.stringify(ir.tag)}]: (${ir.implExpr}) };\n${innerBody}`;
    }

    case "ProvideLayer": {
      const memo = new Map<string, string>(); // layer.id -> built env object var
      const singleTags = new Map<string, { readonly tag: string; readonly expr: string }>();
      const lines: string[] = [];
      const layerEnvVar = emitLayerBuild(ir.layer, ctx, ctx.envVar, memo, singleTags, lines);
      if (!ctx.envVar) {
        lines.push(emitEffectBody(ir.inner, ctx, layerEnvVar));
      } else {
        const nextEnv = freshVar(ctx, "_env");
        lines.push(`const ${nextEnv} = { ...${ctx.envVar}, ...${layerEnvVar} };`);
        lines.push(emitEffectBody(ir.inner, ctx, nextEnv));
      }
      return lines.join("\n");
    }
  }
}

/** Emit standalone diamond-memoized Layer initialization expression for `ManagedRuntime.make(layer)`. */
export function emitManagedRuntimeInit(layer: LayerIR, ctx: CodegenContext): string {
  const memo = new Map<string, string>();
  const singleTags = new Map<string, { readonly tag: string; readonly expr: string }>();
  const lines: string[] = [];
  const layerEnvVar = emitLayerBuild(layer, ctx, "", memo, singleTags, lines);
  lines.push(`return ${layerEnvVar};`);
  if (layer.caps.isAsync) {
    return `(() => { let _p; return { get: () => (_p ??= (async () => {\n${lines.join("\n")}\n})()) }; })()`;
  }
  return `{ e: undefined, g() { return this.e = (() => {\n${lines.join("\n")}\n})(); } }`;
}

/**
 * Emit diamond-memoized Layer construction.
 * Each unique Layer `id` in a DAG is evaluated AT MOST ONCE per `provide` scope,
 * matching Effect's Layer memoization semantics.
 * Single-tag leaf layers record their tag+var so LayerMerge emits one flat object literal
 * with zero intermediate wrapper objects or object spreads.
 */
function emitLayerBuild(
  layer: LayerIR,
  ctx: CodegenContext,
  parentEnvVar: string,
  memo: Map<string, string>,
  singleTags: Map<string, { readonly tag: string; readonly expr: string }>,
  lines: string[],
): string {
  const existing = memo.get(layer.id);
  if (existing) return existing;

  const envOut = freshVar(ctx, "_L");
  memo.set(layer.id, envOut);

  switch (layer.kind) {
    case "LayerEmpty": {
      lines.push(`const ${envOut} = {};`);
      return envOut;
    }

    case "LayerSucceed": {
      const v = freshVar(ctx, "_ls");
      lines.push(`const ${v} = (${layer.implExpr});`);
      lines.push(`const ${envOut} = { [${JSON.stringify(layer.tag)}]: ${v} };`);
      singleTags.set(envOut, { tag: layer.tag, expr: v });
      return envOut;
    }

    case "LayerSync": {
      const v = freshVar(ctx, "_ls");
      lines.push(`const ${v} = (${layer.thunkExpr})();`);
      lines.push(`const ${envOut} = { [${JSON.stringify(layer.tag)}]: ${v} };`);
      singleTags.set(envOut, { tag: layer.tag, expr: v });
      return envOut;
    }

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
      singleTags.set(envOut, { tag: layer.tag, expr: svcVal });
      return envOut;
    }

    case "LayerMerge": {
      const parts: string[] = [];
      for (const child of layer.layers) {
        const childVar = emitLayerBuild(child, ctx, parentEnvVar, memo, singleTags, lines);
        const st = singleTags.get(childVar);
        if (st) {
          parts.push(`[${JSON.stringify(st.tag)}]: ${st.expr}`);
        } else {
          parts.push(`...${childVar}`);
        }
      }
      lines.push(`const ${envOut} = { ${parts.join(", ")} };`);
      return envOut;
    }

    case "LayerProvide": {
      const depVar = emitLayerBuild(layer.dependency, ctx, parentEnvVar, memo, singleTags, lines);
      let nextParent = depVar;
      if (parentEnvVar) {
        nextParent = freshVar(ctx, "_lp");
        lines.push(`const ${nextParent} = { ...${parentEnvVar}, ...${depVar} };`);
      }
      const targetVar = emitLayerBuild(layer.target, ctx, nextParent, memo, singleTags, lines);
      const st = singleTags.get(targetVar);
      if (st) singleTags.set(envOut, st);
      memo.set(layer.id, targetVar);
      return targetVar;
    }

    case "LayerProvideMerge": {
      const depVar = emitLayerBuild(layer.dependency, ctx, parentEnvVar, memo, singleTags, lines);
      let nextParent = depVar;
      if (parentEnvVar) {
        nextParent = freshVar(ctx, "_lp");
        lines.push(`const ${nextParent} = { ...${parentEnvVar}, ...${depVar} };`);
      }
      const targetVar = emitLayerBuild(layer.target, ctx, nextParent, memo, singleTags, lines);
      const dSt = singleTags.get(depVar);
      const tSt = singleTags.get(targetVar);
      const p1 = dSt ? `[${JSON.stringify(dSt.tag)}]: ${dSt.expr}` : `...${depVar}`;
      const p2 = tSt ? `[${JSON.stringify(tSt.tag)}]: ${tSt.expr}` : `...${targetVar}`;
      lines.push(`const ${envOut} = { ${p1}, ${p2} };`);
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

      case "LocalThunk": {
        const asyncKw = step.effect.caps.isAsync ? "async " : "";
        const bodyJs = emitReturn(step.effect, ctx);
        lines.push(`const ${step.varName} = ${asyncKw}(${step.params.join(", ")}) => {\n${bodyJs}\n};`);
        break;
      }

      case "TryBlock": {
        const tryCode = emitGenSteps(step.trySteps, ctx);
        let code = `try {\n${tryCode}\n}`;
        if (step.catchSteps !== null) {
          const cp = step.catchParam !== null ? ` (${step.catchParam})` : "";
          code += ` catch${cp} {\n${emitGenSteps(step.catchSteps, ctx)}\n}`;
        }
        if (step.finallySteps !== null) {
          code += ` finally {\n${emitGenSteps(step.finallySteps, ctx)}\n}`;
        }
        lines.push(code);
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
