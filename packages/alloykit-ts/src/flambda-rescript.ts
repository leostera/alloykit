/**
 * Phase 1 OCaml Flambda & ReScript-inspired compiler passes for @alloykit/ts:
 *   1. Self-tail-call elimination -> labeled `while (true)` (ReScript `js_pass_tailcall_inline`)
 *   2. Uncurried arity specialization (ReScript `lam_arity`: `f(a)(b)` -> `__ak_uc_f(a, b)`)
 *   3. Statement-level IIFE flattening (ReScript `js_pass_flatten`: eliminates wrapper closures)
 *   4. LICM pure hoisting (`new TextEncoder()` -> module-level `/*#__PURE__*\/`) (Flambda `lift_constants`)
 */

import ts from "typescript";
import { extendShadowedScope, isValueIdentifierReference, type TextEdit } from "@alloykit/core";

function unwrapParens(e: ts.Expression): ts.Expression {
  let cur = e;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

/**
 * Pass 1 (ReScript `js_pass_tailcall_inline`):
 * Lower self-tail-recursive `FunctionDeclaration` into a labeled `while (true)` loop
 * with parallel temp-variable parameter swaps (stack-safe on V8/workerd + 3x-10x faster).
 */
export function tryEliminateSelfTailCall(
  fn: ts.FunctionDeclaration,
  sf: ts.SourceFile,
  source: string,
  uid: number,
): string | null {
  if (!fn.name || !fn.body) return null;
  if (fn.asteriskToken) return null;
  if (ts.canHaveModifiers(fn) && ts.getModifiers(fn)?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) {
    return null;
  }
  if (fn.parameters.length === 0) return null;

  const fnName = fn.name.text;
  const params: string[] = [];
  const paramSet = new Set<string>();
  for (const p of fn.parameters) {
    if (p.dotDotDotToken || p.initializer || !ts.isIdentifier(p.name)) return null;
    if (p.name.text === fnName || paramSet.has(p.name.text)) return null;
    params.push(p.name.text);
    paramSet.add(p.name.text);
  }

  const label = `__ak_tco${uid}`;
  const body = fn.body;

  // Map from ReturnStatement -> lowered tail-jump text
  const tailReplacements = new Map<ts.ReturnStatement, string>();
  const tailCallNodes = new Set<ts.CallExpression>();
  let unsafe = false;

  const makeSwap = (call: ts.CallExpression): string | null => {
    if (call.arguments.length !== params.length) return null;
    if (call.arguments.some((a) => ts.isSpreadElement(a))) return null;
    const argSrcs = call.arguments.map((a) => source.slice(a.getStart(sf), a.getEnd()));
    const temps = params.map((_, i) => `__ak_tc${uid}_${i}`);
    const decls = temps.map((t, i) => `${t} = ${argSrcs[i]}`).join(", ");
    const assigns = params.map((p, i) => `${p} = ${temps[i]};`).join(" ");
    return `{ const ${decls}; ${assigns} continue ${label}; }`;
  };

  const isSelfCall = (expr: ts.Expression, sh: ReadonlySet<string>): ts.CallExpression | null => {
    const u = unwrapParens(expr);
    if (ts.isCallExpression(u) && !u.questionDotToken && ts.isIdentifier(u.expression) && u.expression.text === fnName && !sh.has(fnName)) {
      return u;
    }
    return null;
  };

  const scan = (n: ts.Node, sh: ReadonlySet<string>, insideNestedFn: boolean): void => {
    if (unsafe) return;
    if (ts.isTypeNode(n)) return;

    if (
      n.kind === ts.SyntaxKind.ThisKeyword ||
      n.kind === ts.SyntaxKind.SuperKeyword ||
      ts.isTryStatement(n) ||
      ts.isWithStatement(n) ||
      ts.isMetaProperty(n)
    ) {
      unsafe = true;
      return;
    }

    if (ts.isLabeledStatement(n) && n.label.text === label) {
      unsafe = true;
      return;
    }

    if (ts.isIdentifier(n) && (n.text === "arguments" || n.text === "eval")) {
      unsafe = true;
      return;
    }

    // Audit #5 F4: `var` declarations inside TCO body would persist across while (true) iterations
    // instead of resetting to `undefined` on each recursive frame!
    if (
      !insideNestedFn &&
      ts.isVariableDeclarationList(n) &&
      (n.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0
    ) {
      unsafe = true;
      return;
    }

    // Reject any nested closure capturing a mutated TCO parameter!
    if (insideNestedFn && ts.isIdentifier(n) && paramSet.has(n.text) && !sh.has(n.text) && isValueIdentifierReference(n)) {
      unsafe = true;
      return;
    }

    if (n !== fn && ts.isFunctionLike(n)) {
      const fnSh = extendShadowedScope(n, sh);
      ts.forEachChild(n, (c) => scan(c, fnSh, true));
      return;
    }

    if (!insideNestedFn && ts.isReturnStatement(n) && n.expression) {
      const direct = isSelfCall(n.expression, sh);
      if (direct) {
        const swap = makeSwap(direct);
        if (!swap) {
          unsafe = true;
          return;
        }
        tailReplacements.set(n, swap);
        tailCallNodes.add(direct);
        // Still scan call arguments for non-tail self references or unsafe ops!
        for (const a of direct.arguments) scan(a, sh, false);
        return;
      }

      // Ternary tail return: `return cond ? base : f(args)` or `return cond ? f(args) : base`
      const uRet = unwrapParens(n.expression);
      if (ts.isConditionalExpression(uRet)) {
        const tCall = isSelfCall(uRet.whenTrue, sh);
        const fCall = isSelfCall(uRet.whenFalse, sh);
        if (tCall || fCall) {
          const condSrc = source.slice(uRet.condition.getStart(sf), uRet.condition.getEnd());
          const trueBranch = tCall
            ? makeSwap(tCall)
            : `return ${source.slice(uRet.whenTrue.getStart(sf), uRet.whenTrue.getEnd())};`;
          const falseBranch = fCall
            ? makeSwap(fCall)
            : `return ${source.slice(uRet.whenFalse.getStart(sf), uRet.whenFalse.getEnd())};`;
          if (!trueBranch || !falseBranch) {
            unsafe = true;
            return;
          }
          tailReplacements.set(n, `{ if (${condSrc}) ${trueBranch} else ${falseBranch} }`);
          if (tCall) tailCallNodes.add(tCall);
          if (fCall) tailCallNodes.add(fCall);
          scan(uRet.condition, sh, false);
          if (tCall) for (const a of tCall.arguments) scan(a, sh, false);
          else scan(uRet.whenTrue, sh, false);
          if (fCall) for (const a of fCall.arguments) scan(a, sh, false);
          else scan(uRet.whenFalse, sh, false);
          return;
        }
      }
    }

    // Any OTHER value reference to fnName (non-tail recursion or escape) disables TCO!
    if (ts.isIdentifier(n) && n.text === fnName && !sh.has(fnName) && isValueIdentifierReference(n)) {
      if (!(ts.isCallExpression(n.parent) && n.parent.expression === n && tailCallNodes.has(n.parent))) {
        unsafe = true;
        return;
      }
    }

    const nextSh = ts.isBlock(n) ? extendShadowedScope(n, sh) : sh;
    ts.forEachChild(n, (c) => scan(c, nextSh, insideNestedFn));
  };

  scan(body, new Set(), false);
  if (unsafe || tailReplacements.size === 0) return null;

  // Rewrite body statements back-to-front
  const bodyStart = body.getStart(sf) + 1; // right after `{`
  const bodyEnd = body.getEnd() - 1; // right before `}`
  let innerSrc = source.slice(bodyStart, bodyEnd);
  const sorted = [...tailReplacements.entries()].sort((a, b) => b[0].getStart(sf) - a[0].getStart(sf));
  for (const [retStmt, repl] of sorted) {
    const relStart = retStmt.getStart(sf) - bodyStart;
    const relEnd = retStmt.getEnd() - bodyStart;
    innerSrc = `${innerSrc.slice(0, relStart)}${repl}${innerSrc.slice(relEnd)}`;
  }

  const header = source.slice(fn.getStart(sf), body.getStart(sf));
  return `${header}{\n  ${label}: while (true) {\n${innerSrc}\n    return;\n  }\n}`;
}

export interface UncurryPlan {
  readonly edits: ReadonlyArray<TextEdit>;
  readonly hoistedDecls: ReadonlyArray<string>;
  readonly prunableNames: ReadonlyArray<string>;
}

/**
 * Pass 2 (ReScript `lam_arity`):
 * Specialize multi-stage curried arrow functions (`const f = (a) => (b) => body`)
 * into flat uncurried companions (`__ak_uc_f(a, b)`) at saturated call sites `f(x)(y)`,
 * eliminating intermediate closure allocations!
 */
export function collectUncurryPlan(
  sf: ts.SourceFile,
  source: string,
): UncurryPlan {
  interface CurriedSpec {
    readonly name: string;
    readonly uncurriedName: string;
    readonly stageArities: ReadonlyArray<number>;
    readonly allParamsSrc: string;
    readonly bodySrc: string;
    readonly isExported: boolean;
    usedSaturated: number;
  }

  const candidates = new Map<string, CurriedSpec>();
  const declCounts = new Map<string, number>();

  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt) || (stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;
    const isExp =
      ts.canHaveModifiers(stmt) &&
      Boolean(ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
    for (const d of stmt.declarationList.declarations) {
      if (!ts.isIdentifier(d.name) || !d.initializer) continue;
      const name = d.name.text;
      declCounts.set(name, (declCounts.get(name) ?? 0) + 1);

      // Extract 2 or 3 nested non-async arrow functions with plain distinct identifier params
      const stageArities: number[] = [];
      const allParams: string[] = [];
      const seenParams = new Set<string>();
      let cur: ts.Expression = unwrapParens(d.initializer);
      let ok = true;
      let finalBody: ts.ConciseBody | null = null;

      while (ts.isArrowFunction(cur) && stageArities.length < 3) {
        if (ts.canHaveModifiers(cur) && ts.getModifiers(cur)?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) {
          ok = false;
          break;
        }
        if (cur.parameters.length === 0) {
          ok = false;
          break;
        }
        for (const p of cur.parameters) {
          if (p.dotDotDotToken || p.initializer || !ts.isIdentifier(p.name) || seenParams.has(p.name.text)) {
            ok = false;
            break;
          }
          seenParams.add(p.name.text);
          allParams.push(source.slice(p.getStart(sf), p.getEnd()));
        }
        if (!ok) break;
        stageArities.push(cur.parameters.length);

        if (!ts.isBlock(cur.body) && ts.isArrowFunction(unwrapParens(cur.body)) && stageArities.length < 3) {
          cur = unwrapParens(cur.body);
        } else {
          finalBody = cur.body;
          break;
        }
      }

      if (!ok || !finalBody || stageArities.length < 2) continue;

      // Verify finalBody has no `this`, `arguments`, `eval`, `super`
      let unsafe = false;
      const checkBody = (n: ts.Node): void => {
        if (unsafe) return;
        if (n.kind === ts.SyntaxKind.ThisKeyword || n.kind === ts.SyntaxKind.SuperKeyword || ts.isMetaProperty(n)) {
          unsafe = true;
          return;
        }
        if (ts.isIdentifier(n) && (n.text === "arguments" || n.text === "eval")) {
          unsafe = true;
          return;
        }
        ts.forEachChild(n, checkBody);
      };
      checkBody(finalBody);
      if (unsafe) continue;

      candidates.set(name, {
        name,
        uncurriedName: `__ak_uc_${name}`,
        stageArities,
        allParamsSrc: allParams.join(", "),
        bodySrc: source.slice(finalBody.getStart(sf), finalBody.getEnd()),
        isExported: isExp,
        usedSaturated: 0,
      });
    }
  }

  for (const [name, cnt] of declCounts) {
    if (cnt > 1) candidates.delete(name);
  }
  if (candidates.size === 0) return { edits: [], hoistedDecls: [], prunableNames: [] };

  const edits: TextEdit[] = [];
  const visit = (n: ts.Node, sh: ReadonlySet<string>): void => {
    if (ts.isTypeNode(n)) return;
    const nextSh = ts.isFunctionLike(n) || ts.isBlock(n) ? extendShadowedScope(n, sh) : sh;

    // Match outermost saturated chain: f(a)(b) or f(a)(b)(c)
    if (ts.isCallExpression(n) && !n.questionDotToken) {
      const chain: ts.CallExpression[] = [];
      let cur: ts.Expression = n;
      while (ts.isCallExpression(cur) && !cur.questionDotToken) {
        chain.push(cur);
        cur = unwrapParens(cur.expression);
      }
      if (chain.length >= 2 && ts.isIdentifier(cur) && !sh.has(cur.text)) {
        const spec = candidates.get(cur.text);
        if (spec && chain.length === spec.stageArities.length) {
          chain.reverse(); // outer-to-inner call order: f(a), then (b)
          let aritiesMatch = true;
          const allArgs: string[] = [];
          for (let i = 0; i < chain.length; i++) {
            const call = chain[i]!;
            if (call.arguments.length !== spec.stageArities[i] || call.arguments.some((a) => ts.isSpreadElement(a))) {
              aritiesMatch = false;
              break;
            }
            for (const a of call.arguments) {
              allArgs.push(source.slice(a.getStart(sf), a.getEnd()));
            }
          }
          if (aritiesMatch) {
            edits.push({
              start: n.getStart(sf),
              end: n.getEnd(),
              replacement: `${spec.uncurriedName}(${allArgs.join(", ")})`,
            });
            spec.usedSaturated++;
            return;
          }
        }
      }
    }

    ts.forEachChild(n, (c) => visit(c, nextSh));
  };
  visit(sf, new Set());

  const hoistedDecls: string[] = [];
  const prunableNames: string[] = [];
  for (const spec of candidates.values()) {
    if (spec.usedSaturated > 0) {
      hoistedDecls.push(`const ${spec.uncurriedName} = (${spec.allParamsSrc}) => ${spec.bodySrc};`);
      if (!spec.isExported) prunableNames.push(spec.name);
    }
  }

  return { edits, hoistedDecls, prunableNames };
}

/**
 * Pass 3 (ReScript `js_pass_flatten`):
 * Flatten `return ((__ak_a) => { ...; return __ak_o; })(arg);` directly into a
 * block `{ const __ak_a = arg; ...; return __ak_o; }` inside the enclosing function,
 * eliminating per-call wrapper closure allocations & improving V8 TurboFan inlining!
 */
export function tryFlattenReturnIife(
  retStmt: ts.ReturnStatement,
  sf: ts.SourceFile,
  source: string,
  uid = 0,
): string | null {
  if (!retStmt.expression) return null;
  const call = unwrapParens(retStmt.expression);
  if (!ts.isCallExpression(call) || call.questionDotToken) return null;
  if (call.arguments.some((a) => ts.isSpreadElement(a))) return null;

  const callee = unwrapParens(call.expression);
  if (!ts.isArrowFunction(callee) || !ts.isBlock(callee.body)) return null;
  if (ts.canHaveModifiers(callee) && ts.getModifiers(callee)?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) {
    return null;
  }
  if (callee.parameters.length !== call.arguments.length) return null;

  const params: string[] = [];
  for (const p of callee.parameters) {
    if (p.dotDotDotToken || p.initializer || !ts.isIdentifier(p.name)) return null;
    params.push(p.name.text);
  }

  // Reject duplicate parameter names
  if (new Set(params).size !== params.length) return null;

  // Ensure body has no `this`, `super`, `arguments`, `eval`, `var` (incl. for-var!), or `function` decls
  // which could hoist out of `{ ... }` (Audit #5 F3)!
  let unsafe = false;
  const check = (n: ts.Node): void => {
    if (unsafe) return;
    if (n !== callee && ts.isFunctionLike(n)) {
      if (ts.isFunctionDeclaration(n)) unsafe = true;
      return;
    }
    if (
      n.kind === ts.SyntaxKind.ThisKeyword ||
      n.kind === ts.SyntaxKind.SuperKeyword ||
      ts.isMetaProperty(n)
    ) {
      unsafe = true;
      return;
    }
    if (ts.isIdentifier(n) && (n.text === "arguments" || n.text === "eval")) {
      unsafe = true;
      return;
    }
    if (
      ts.isVariableDeclarationList(n) &&
      (n.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0
    ) {
      unsafe = true;
      return;
    }
    ts.forEachChild(n, check);
  };
  check(callee.body);
  if (unsafe) return null;

  // Audit #5 F1 + F2:
  //   1) Evaluate all arguments into fresh parallel temps FIRST so self-shadowing `((x) => ...)(x * 2)`
  //      never hits TDZ and swaps `((a, b) => ...)(b, a)` evaluate in strict parallel!
  //   2) Bind parameters with `let` (NOT `const`!) so parameter reassignments `x = x + 1` work identically!
  //   3) Append trailing `return;` unless the last statement already terminates unconditionally.
  const innerBody = source.slice(callee.body.getStart(sf) + 1, callee.body.getEnd() - 1);
  const lastStmt = callee.body.statements[callee.body.statements.length - 1];
  const endsWithReturn = Boolean(lastStmt && (ts.isReturnStatement(lastStmt) || ts.isThrowStatement(lastStmt)));
  const tailRet = endsWithReturn ? "" : " return;";
  if (params.length === 0) {
    return `{ ${innerBody}${tailRet} }`;
  }
  // Nested block separates outer-scope arg evaluation from inner-scope `let` bindings
  // so `const __ak_fl = x * 2;` reads the OUTER `x` without hitting inner `let x` TDZ!
  const tmpDecls = params
    .map((_, i) => `__ak_fl${uid}_${i} = ${source.slice(call.arguments[i]!.getStart(sf), call.arguments[i]!.getEnd())}`)
    .join(", ");
  const paramDecls = params.map((p, i) => `${p} = __ak_fl${uid}_${i}`).join(", ");
  return `{ const ${tmpDecls}; { let ${paramDecls};${innerBody}${tailRet} } }`;
}

/**
 * Pass 4 (Flambda `lift_constants` / LICM + `/*#__PURE__*\/`):
 * Hoist stateless `new TextEncoder()` out of function bodies & loops to a single
 * module-level `const __ak_te = /*#__PURE__*\/ new TextEncoder();`.
 */
export function isHoistableNewTextEncoder(
  node: ts.NewExpression,
  shadowed: ReadonlySet<string>,
  insideFunction: boolean,
): boolean {
  if (!insideFunction) return false;
  if (shadowed.has("TextEncoder")) return false;
  if (!ts.isIdentifier(node.expression) || node.expression.text !== "TextEncoder") return false;
  if (node.arguments && node.arguments.length > 0) return false;
  // Identity-sound guard: ONLY hoist when directly consumed by `.encode(dyn)` or `.encodeInto(...)`
  // so the encoder instance identity can never escape!
  const p = node.parent;
  if (
    ts.isPropertyAccessExpression(p) &&
    p.expression === node &&
    (p.name.text === "encode" || p.name.text === "encodeInto") &&
    ts.isCallExpression(p.parent) &&
    p.parent.expression === p
  ) {
    return true;
  }
  return false;
}
