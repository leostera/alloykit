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

type TrmcMode = "constIntAdd" | "bitOr" | "bitAnd" | "bitXor" | "arrayCons" | "objectSpread";

/**
 * Extract an exact small safe-integer literal (e.g. `1`, `-1`, `2`) — ZERO reliance on erased TS types!
 * Audit #6 (T1/T3): Never reassociate arbitrary float64 `+` / `*` or trust `: number` annotations!
 */
function extractSmallIntLiteral(expr: ts.Expression): number | null {
  const u = unwrapParens(expr);
  if (ts.isNumericLiteral(u)) {
    const n = Number(u.text);
    return Number.isSafeInteger(n) && Math.abs(n) <= 1_000_000 ? n : null;
  }
  if (ts.isPrefixUnaryExpression(u) && (u.operator === ts.SyntaxKind.MinusToken || u.operator === ts.SyntaxKind.PlusToken)) {
    const inner = extractSmallIntLiteral(u.operand);
    if (inner === null) return null;
    return u.operator === ts.SyntaxKind.MinusToken ? -inner : inner;
  }
  return null;
}

/**
 * Audit #6 (T7): True ONLY when `expr` is syntactically guaranteed to produce a primitive JS `number`
 * (NOT an object with a custom `valueOf()` whose coercion order could flip from LIFO to FIFO!).
 */
function isGuaranteedPrimitiveNumberExpr(expr: ts.Expression): boolean {
  const u = unwrapParens(expr);
  if (ts.isNumericLiteral(u)) return true;
  if (ts.isPrefixUnaryExpression(u)) {
    // Unary `+` ALWAYS coerces to primitive number (throws TypeError on BigInt/Symbol)!
    if (u.operator === ts.SyntaxKind.PlusToken) return true;
    // Audit #12 R12-17: Unary `-` and `~` return BigInt when given a runtime BigInt!
    if (u.operator === ts.SyntaxKind.MinusToken || u.operator === ts.SyntaxKind.TildeToken) {
      return isGuaranteedPrimitiveNumberExpr(u.operand);
    }
  }
  if (ts.isBinaryExpression(u)) {
    const op = u.operatorToken.kind;
    // `>>>` is undefined on BigInt in ECMA-262 — ALWAYS throws on BigInt and produces a Uint32 number!
    if (op === ts.SyntaxKind.GreaterThanGreaterThanGreaterThanToken) {
      return true;
    }
    // Audit #12 R12-17: `-`, `*`, `/`, `%`, `<<`, `>>`, `|`, `&`, `^` all produce BigInt when both
    // operands are runtime BigInt! Require at least one operand to be provably a primitive number
    // so mixed BigInt throws TypeError and the result is guaranteed to be a primitive `number`.
    if (
      op === ts.SyntaxKind.LessThanLessThanToken ||
      op === ts.SyntaxKind.GreaterThanGreaterThanToken ||
      op === ts.SyntaxKind.BarToken ||
      op === ts.SyntaxKind.AmpersandToken ||
      op === ts.SyntaxKind.CaretToken ||
      op === ts.SyntaxKind.MinusToken ||
      op === ts.SyntaxKind.AsteriskToken ||
      op === ts.SyntaxKind.SlashToken ||
      op === ts.SyntaxKind.PercentToken
    ) {
      return isGuaranteedPrimitiveNumberExpr(u.left) || isGuaranteedPrimitiveNumberExpr(u.right);
    }
  }
  return false;
}

/**
 * Pass 1 (ReScript `js_pass_tailcall_inline` + OCaml `[@tail_mod_cons]` TRMC):
 * Lower self-tail-recursive AND 100% JS-exact TRMC `FunctionDeclaration`s into a labeled
 * `while (true)` loop with parallel temp-variable parameter swaps:
 *   - Direct tail calls: `return f(args)` & ternary `return c ? base : f(args)`
 *   - Short-circuit logical tail calls: `return expr && f(args)` / `||` / `??`
 *   - Array cons TRMC (OCaml `x :: f(xs)`): `return [h0, ..., ...f(args)]` (100% exact for all JS types)
 *   - Constant-integer addition TRMC: `return 1 + sumDown(n - 1, acc + n)` / `return f(args) + 1`
 *     using O(1) iteration counter + safe-integer O(1) fast path + exact iterative unwind fallback
 *     (100% bit-exact for ALL JS values: safe ints, float64 `0.1`/`1e16`, `NaN`, `-0`, AND runtime strings!)
 *   - Primitive-number bitwise TRMC: `return (1 << (n % 20)) | orBits(n - 1)` (`|`, `&`, `^`)
 */
export function tryEliminateSelfTailCall(
  fn: ts.FunctionDeclaration,
  sf: ts.SourceFile,
  source: string,
  uid: number,
  outerShadowed: ReadonlySet<string> = new Set(),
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
  const accVar = `__ak_tmc${uid}`;
  const hasVar = `__ak_tmh${uid}`;
  const body = fn.body;

  // Audit #6b OS-3: track any shadowed builtin in outer scope OR anywhere inside the function body
  const fnShadowed = new Set(extendShadowedScope(fn, outerShadowed));
  const collectBodyShadows = (n: ts.Node): void => {
    if (ts.isBlock(n) || ts.isFunctionLike(n) || ts.isCatchClause(n) || ts.isForStatement(n) || ts.isForOfStatement(n) || ts.isForInStatement(n)) {
      for (const nm of extendShadowedScope(n, new Set())) fnShadowed.add(nm);
    }
    ts.forEachChild(n, collectBodyShadows);
  };
  collectBodyShadows(body);

  type ObjectSpreadEntry =
    | { readonly computed: false; readonly staticKey: string; readonly valueExpr: ts.Expression }
    | { readonly computed: true; readonly keyExpr: ts.Expression; readonly valueExpr: ts.Expression };

  type ReturnPlan =
    | { readonly kind: "direct"; readonly call: ts.CallExpression }
    | { readonly kind: "logical"; readonly op: "&&" | "||" | "??"; readonly lhs: ts.Expression; readonly call: ts.CallExpression }
    | { readonly kind: "trmcConstAdd"; readonly k: number; readonly side: "left" | "right"; readonly call: ts.CallExpression }
    | { readonly kind: "trmcBit"; readonly mode: "bitOr" | "bitAnd" | "bitXor"; readonly operand: ts.Expression; readonly call: ts.CallExpression }
    | { readonly kind: "trmcCons"; readonly prefixElems: ReadonlyArray<ts.Expression>; readonly call: ts.CallExpression }
    | { readonly kind: "trmcObjSpread"; readonly entries: ReadonlyArray<ObjectSpreadEntry>; readonly call: ts.CallExpression }
    | { readonly kind: "ternary"; readonly cond: ts.Expression; readonly whenTrue: ReturnPlan; readonly whenFalse: ReturnPlan }
    | { readonly kind: "base"; readonly expr: ts.Expression | null };

  const returnPlans = new Map<ts.ReturnStatement, ReturnPlan>();
  const tailCallNodes = new Set<ts.CallExpression>();
  let trmcMode: TrmcMode | null = null;
  let constAddK: number | null = null;
  let constAddSide: "left" | "right" | null = null;
  let hasAnyTailCall = false;
  let unsafe = false;

  const isSelfCall = (expr: ts.Expression, sh: ReadonlySet<string>): ts.CallExpression | null => {
    const u = unwrapParens(expr);
    if (
      ts.isCallExpression(u) &&
      !u.questionDotToken &&
      ts.isIdentifier(u.expression) &&
      u.expression.text === fnName &&
      !sh.has(fnName) &&
      u.arguments.length === params.length &&
      !u.arguments.some((a) => ts.isSpreadElement(a))
    ) {
      return u;
    }
    return null;
  };

  const setTrmcMode = (m: TrmcMode): boolean => {
    if (trmcMode !== null && trmcMode !== m) return false;
    trmcMode = m;
    return true;
  };

  const classifyReturnExpr = (expr: ts.Expression, sh: ReadonlySet<string>, allowTernary: boolean): ReturnPlan => {
    const u = unwrapParens(expr);

    // 1. Direct self-tail call: `f(args)`
    const direct = isSelfCall(u, sh);
    if (direct) {
      hasAnyTailCall = true;
      tailCallNodes.add(direct);
      return { kind: "direct", call: direct };
    }

    // 2. Short-circuit logical tail call: `lhs && f(args)`, `lhs || f(args)`, `lhs ?? f(args)`
    if (ts.isBinaryExpression(u)) {
      const opKind = u.operatorToken.kind;
      if (
        opKind === ts.SyntaxKind.AmpersandAmpersandToken ||
        opKind === ts.SyntaxKind.BarBarToken ||
        opKind === ts.SyntaxKind.QuestionQuestionToken
      ) {
        const rhsCall = isSelfCall(u.right, sh);
        if (rhsCall) {
          hasAnyTailCall = true;
          tailCallNodes.add(rhsCall);
          const op = opKind === ts.SyntaxKind.AmpersandAmpersandToken ? "&&" : opKind === ts.SyntaxKind.BarBarToken ? "||" : "??";
          return { kind: "logical", op, lhs: u.left, call: rhsCall };
        }
      }

      // 3a. Constant-integer addition TRMC: `K + f(args)` or `f(args) + K` (Audit #6 T1/T2/T3 exact!)
      if (opKind === ts.SyntaxKind.PlusToken) {
        const rightCall = isSelfCall(u.right, sh);
        const leftCall = !rightCall ? isSelfCall(u.left, sh) : null;
        if (rightCall || leftCall) {
          const call = (rightCall ?? leftCall)!;
          const operand = rightCall ? u.left : u.right;
          const side: "left" | "right" = rightCall ? "left" : "right";
          const k = extractSmallIntLiteral(operand);
          if (
            k === null ||
            (constAddK !== null && (constAddK !== k || constAddSide !== side)) ||
            !setTrmcMode("constIntAdd")
          ) {
            unsafe = true;
            return { kind: "base", expr };
          }
          constAddK = k;
          constAddSide = side;
          hasAnyTailCall = true;
          tailCallNodes.add(call);
          return { kind: "trmcConstAdd", k, side, call };
        }
      }

      // 3b. Primitive-number bitwise TRMC: `primNumExpr <op> f(args)` or `f(args) <op> numericLiteral`
      let bitMode: "bitOr" | "bitAnd" | "bitXor" | null = null;
      if (opKind === ts.SyntaxKind.BarToken) bitMode = "bitOr";
      else if (opKind === ts.SyntaxKind.AmpersandToken) bitMode = "bitAnd";
      else if (opKind === ts.SyntaxKind.CaretToken) bitMode = "bitXor";

      if (bitMode) {
        const rightCall = isSelfCall(u.right, sh);
        const leftCall = !rightCall ? isSelfCall(u.left, sh) : null;
        if (rightCall || leftCall) {
          const call = (rightCall ?? leftCall)!;
          const operand = rightCall ? u.left : u.right;
          // Audit #6 T2: For left-call `f(args) | rhs`, require pure numeric literal RHS (zero read of mutated params!)
          // Audit #6 T7: Require guaranteed primitive number (never object with deferred valueOf()!)
          const okOperand = leftCall
            ? extractSmallIntLiteral(operand) !== null
            : isGuaranteedPrimitiveNumberExpr(operand);
          if (!okOperand || !setTrmcMode(bitMode)) {
            unsafe = true;
            return { kind: "base", expr };
          }
          hasAnyTailCall = true;
          tailCallNodes.add(call);
          return { kind: "trmcBit", mode: bitMode, operand, call };
        }
      }
    }

    // 4. Array cons TRMC (OCaml `x :: f(xs)`): `[h0, ..., ...f(args)]`
    if (ts.isArrayLiteralExpression(u) && u.elements.length >= 2) {
      const last = u.elements[u.elements.length - 1]!;
      if (ts.isSpreadElement(last)) {
        const tailCall = isSelfCall(last.expression, sh);
        if (tailCall) {
          const prefixElems = u.elements.slice(0, -1);
          if (prefixElems.every((el) => !ts.isSpreadElement(el) && !ts.isOmittedExpression(el))) {
            if (!setTrmcMode("arrayCons")) {
              unsafe = true;
              return { kind: "base", expr };
            }
            hasAnyTailCall = true;
            tailCallNodes.add(tailCall);
            return { kind: "trmcCons", prefixElems, call: tailCall };
          }
        }
      }
    }

    // 4b. Object-spread TRMC (OCaml `[@tail_mod_cons]` for objects!): `{ [k]: v, a: b, ...f(args) }`
    // Turns O(n^2) recursive object spreading into O(n) time & O(1) stack!
    // Soundness: JS object spread is an associative monoid on BOTH key insertion order (dedupLeft)
    // AND right-biased property values! Uses `Object.defineProperty` (CreateDataPropertyOrThrow)
    // so `["__proto__"]` & `Object.prototype` setters match native object literals 100%.
    if (ts.isObjectLiteralExpression(u) && u.properties.length >= 2) {
      const last = u.properties[u.properties.length - 1]!;
      if (ts.isSpreadAssignment(last)) {
        const tailCall = isSelfCall(last.expression, sh);
        if (tailCall) {
          const entries: ObjectSpreadEntry[] = [];
          let valid = true;
          for (let i = 0; i < u.properties.length - 1; i++) {
            const prop = u.properties[i]!;
            if (ts.isShorthandPropertyAssignment(prop)) {
              entries.push({ computed: false, staticKey: prop.name.text, valueExpr: prop.name });
            } else if (ts.isPropertyAssignment(prop)) {
              if (ts.isComputedPropertyName(prop.name)) {
                entries.push({ computed: true, keyExpr: prop.name.expression, valueExpr: prop.initializer });
              } else if (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name) || ts.isNumericLiteral(prop.name)) {
                // Reject non-computed `__proto__: v` which sets [[Prototype]] instead of creating an own property!
                if (!ts.isNumericLiteral(prop.name) && prop.name.text === "__proto__") {
                  valid = false;
                  break;
                }
                entries.push({ computed: false, staticKey: prop.name.text, valueExpr: prop.initializer });
              } else {
                valid = false;
                break;
              }
            } else {
              valid = false;
              break;
            }
          }
          if (valid && entries.length > 0 && !fnShadowed.has("Object") && !fnShadowed.has("Reflect")) {
            if (!setTrmcMode("objectSpread")) {
              unsafe = true;
              return { kind: "base", expr };
            }
            hasAnyTailCall = true;
            tailCallNodes.add(tailCall);
            return { kind: "trmcObjSpread", entries, call: tailCall };
          }
        }
      }
    }

    // 5. Ternary conditional return: `cond ? branchA : branchB`
    if (allowTernary && ts.isConditionalExpression(u)) {
      const wt = classifyReturnExpr(u.whenTrue, sh, false);
      const wf = classifyReturnExpr(u.whenFalse, sh, false);
      if (wt.kind !== "base" || wf.kind !== "base") {
        return { kind: "ternary", cond: u.condition, whenTrue: wt, whenFalse: wf };
      }
    }

    return { kind: "base", expr };
  };

  const scanPlanSubExprs = (plan: ReturnPlan, sh: ReadonlySet<string>): void => {
    switch (plan.kind) {
      case "direct":
      case "trmcConstAdd":
        for (const a of plan.call.arguments) scan(a, sh, false);
        break;
      case "logical":
        scan(plan.lhs, sh, false);
        for (const a of plan.call.arguments) scan(a, sh, false);
        break;
      case "trmcBit":
        scan(plan.operand, sh, false);
        for (const a of plan.call.arguments) scan(a, sh, false);
        break;
      case "trmcCons":
        for (const el of plan.prefixElems) scan(el, sh, false);
        for (const a of plan.call.arguments) scan(a, sh, false);
        break;
      case "trmcObjSpread":
        for (const ent of plan.entries) {
          if (ent.computed) scan(ent.keyExpr, sh, false);
          scan(ent.valueExpr, sh, false);
        }
        for (const a of plan.call.arguments) scan(a, sh, false);
        break;
      case "ternary":
        scan(plan.cond, sh, false);
        scanPlanSubExprs(plan.whenTrue, sh);
        scanPlanSubExprs(plan.whenFalse, sh);
        break;
      case "base":
        if (plan.expr) scan(plan.expr, sh, false);
        break;
    }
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

    // Audit #5 F4: `var` declarations inside TCO/TRMC body would persist across while (true) iterations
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

    if (!insideNestedFn && ts.isReturnStatement(n)) {
      const plan: ReturnPlan = n.expression
        ? classifyReturnExpr(n.expression, sh, true)
        : { kind: "base", expr: null };
      returnPlans.set(n, plan);
      scanPlanSubExprs(plan, sh);
      return;
    }

    // Any OTHER value reference to fnName (non-tail recursion or escape) disables TCO/TRMC!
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
  if (unsafe || !hasAnyTailCall) return null;

  let localUid = 0;
  const emitSwapStmts = (call: ts.CallExpression): string => {
    const stepId = localUid++;
    const argSrcs = call.arguments.map((a) => source.slice(a.getStart(sf), a.getEnd()));
    const temps = params.map((_, i) => `__ak_tc${uid}_${stepId}_${i}`);
    const decls = temps.map((t, i) => `${t} = ${argSrcs[i]}`).join(", ");
    const assigns = params.map((p, i) => `${p} = ${temps[i]};`).join(" ");
    return `const ${decls}; ${assigns} continue ${label};`;
  };

  const emitBaseReturn = (expr: ts.Expression | null, rawSrc?: string): string => {
    const exprSrc = rawSrc ?? (expr ? source.slice(expr.getStart(sf), expr.getEnd()) : "undefined");
    if (trmcMode === null) {
      return expr || rawSrc !== undefined ? `return ${exprSrc};` : "return;";
    }
    const rVar = `__ak_ret${uid}_${localUid++}`;
    if (trmcMode === "arrayCons") {
      if (expr && ts.isArrayLiteralExpression(unwrapParens(expr)) && (unwrapParens(expr) as ts.ArrayLiteralExpression).elements.length === 0) {
        return `return ${accVar};`;
      }
      const eVar = `__ak_el${uid}_${localUid++}`;
      return `{ const ${rVar} = ${exprSrc}; if (${accVar}.length === 0) return ${rVar}; for (const ${eVar} of ${rVar}) ${accVar}.push(${eVar}); return ${accVar}; }`;
    }
    if (trmcMode === "objectSpread") {
      // Fast path when base return is literally `{}` -> zero copy, return accumulator directly!
      if (expr && ts.isObjectLiteralExpression(unwrapParens(expr)) && (unwrapParens(expr) as ts.ObjectLiteralExpression).properties.length === 0) {
        return `return ${accVar};`;
      }
      // Exact ECMA-262 §7.3.24 CopyDataProperties: single Reflect.ownKeys pass + per-key descriptor check
      // (single Proxy ownKeys trap, exact getter delete/non-enumerable mutation parity, preserves own __proto__ & symbols!)
      const kVar = `__ak_ok${uid}_${localUid++}`;
      const dVar = `__ak_od${uid}_${localUid++}`;
      return `{ const ${rVar} = ${exprSrc}; if (!${hasVar}) return ${rVar}; if (${rVar} != null) { const __ak_ob = Object(${rVar}); for (const ${kVar} of Reflect.ownKeys(__ak_ob)) { const ${dVar} = Object.getOwnPropertyDescriptor(__ak_ob, ${kVar}); if (${dVar} && ${dVar}.enumerable) Object.defineProperty(${accVar}, ${kVar}, { value: __ak_ob[${kVar}], writable: true, enumerable: true, configurable: true }); } } return ${accVar}; }`;
    }
    if (trmcMode === "constIntAdd") {
      const k = constAddK!;
      const kLit = k < 0 ? `(${k})` : String(k);
      const stepExpr = constAddSide === "left" ? `${kLit} + ${rVar}` : `${rVar} + ${kLit}`;
      const dVar = `__ak_dt${uid}_${localUid++}`;
      const iVar = `__ak_ui${uid}_${localUid++}`;
      // O(1) exact safe-integer fast path + exact iterative unwind fallback for floats/strings/NaN/BigInt!
      return `{ let ${rVar} = ${exprSrc}; if (${accVar} === 0) return ${rVar}; const ${dVar} = ${accVar} * ${kLit}; if (typeof ${rVar} === "number" && Number.isSafeInteger(${rVar}) && Number.isSafeInteger(${dVar}) && Number.isSafeInteger(${rVar} + ${dVar})) return ${rVar} + ${dVar}; for (let ${iVar} = 0; ${iVar} < ${accVar}; ${iVar}++) ${rVar} = ${stepExpr}; return ${rVar}; }`;
    }
    const opSym = trmcMode === "bitOr" ? "|" : trmcMode === "bitAnd" ? "&" : "^";
    return `{ const ${rVar} = ${exprSrc}; return ${hasVar} ? (${accVar} ${opSym} ${rVar}) : ${rVar}; }`;
  };

  const emitPlan = (plan: ReturnPlan): string => {
    switch (plan.kind) {
      case "base":
        return emitBaseReturn(plan.expr);
      case "direct":
        return `{ ${emitSwapStmts(plan.call)} }`;
      case "logical": {
        const scVar = `__ak_sc${uid}_${localUid++}`;
        const lhsSrc = source.slice(plan.lhs.getStart(sf), plan.lhs.getEnd());
        const shortCond =
          plan.op === "&&" ? `!${scVar}` :
          plan.op === "||" ? scVar : `${scVar} != null`;
        return `{ const ${scVar} = ${lhsSrc}; if (${shortCond}) ${emitBaseReturn(null, scVar)} ${emitSwapStmts(plan.call)} }`;
      }
      case "trmcConstAdd": {
        return `{ ${accVar}++; ${emitSwapStmts(plan.call)} }`;
      }
      case "trmcBit": {
        const opVar = `__ak_op${uid}_${localUid++}`;
        const opSrc = source.slice(plan.operand.getStart(sf), plan.operand.getEnd());
        const opSym = plan.mode === "bitOr" ? "|" : plan.mode === "bitAnd" ? "&" : "^";
        const stepId = localUid++;
        const argSrcs = plan.call.arguments.map((a) => source.slice(a.getStart(sf), a.getEnd()));
        const temps = params.map((_, i) => `__ak_tc${uid}_${stepId}_${i}`);
        const decls = temps.map((t, i) => `${t} = ${argSrcs[i]}`).join(", ");
        const assigns = params.map((p, i) => `${p} = ${temps[i]};`).join(" ");
        return `{ const ${opVar} = ${opSrc}; const ${decls}; ${accVar} = ${hasVar} ? (${accVar} ${opSym} ${opVar}) : (${opVar} | 0); ${hasVar} = true; ${assigns} continue ${label}; }`;
      }
      case "trmcCons": {
        const stepId = localUid++;
        const headVars = plan.prefixElems.map((_, i) => `__ak_hd${uid}_${stepId}_${i}`);
        const headDecls = plan.prefixElems
          .map((el, i) => `${headVars[i]} = ${source.slice(el.getStart(sf), el.getEnd())}`)
          .join(", ");
        const argSrcs = plan.call.arguments.map((a) => source.slice(a.getStart(sf), a.getEnd()));
        const temps = params.map((_, i) => `__ak_tc${uid}_${stepId}_${i}`);
        const decls = temps.map((t, i) => `${t} = ${argSrcs[i]}`).join(", ");
        const assigns = params.map((p, i) => `${p} = ${temps[i]};`).join(" ");
        return `{ const ${headDecls}; const ${decls}; ${accVar}.push(${headVars.join(", ")}); ${assigns} continue ${label}; }`;
      }
      case "trmcObjSpread": {
        const stepId = localUid++;
        const prepStmts: string[] = [];
        const defStmts: string[] = [];
        for (let i = 0; i < plan.entries.length; i++) {
          const ent = plan.entries[i]!;
          const vVar = `__ak_ov${uid}_${stepId}_${i}`;
          const vSrc = source.slice(ent.valueExpr.getStart(sf), ent.valueExpr.getEnd());
          if (ent.computed) {
            const krVar = `__ak_kr${uid}_${stepId}_${i}`;
            const kVar = `__ak_ok${uid}_${stepId}_${i}`;
            const kSrc = source.slice(ent.keyExpr.getStart(sf), ent.keyExpr.getEnd());
            // ECMA-262 ToPropertyKey runs BEFORE evaluating valueExpr (incl. function keys with [Symbol.toPrimitive]/toString!)
            prepStmts.push(
              `const ${krVar} = ${kSrc}; const ${kVar} = (typeof ${krVar} === "object" && ${krVar} !== null) || typeof ${krVar} === "function" ? Reflect.ownKeys({ [${krVar}]: 0 })[0] : ${krVar}; const ${vVar} = ${vSrc};`,
            );
            defStmts.push(
              `Object.defineProperty(${accVar}, ${kVar}, { value: ${vVar}, writable: true, enumerable: true, configurable: true });`,
            );
          } else {
            prepStmts.push(`const ${vVar} = ${vSrc};`);
            defStmts.push(
              `Object.defineProperty(${accVar}, ${JSON.stringify(ent.staticKey)}, { value: ${vVar}, writable: true, enumerable: true, configurable: true });`,
            );
          }
        }
        const argSrcs = plan.call.arguments.map((a) => source.slice(a.getStart(sf), a.getEnd()));
        const temps = params.map((_, i) => `__ak_tc${uid}_${stepId}_${i}`);
        const decls = temps.map((t, i) => `${t} = ${argSrcs[i]}`).join(", ");
        const assigns = params.map((p, i) => `${p} = ${temps[i]};`).join(" ");
        return `{ ${prepStmts.join(" ")} const ${decls}; ${defStmts.join(" ")} ${hasVar} = true; ${assigns} continue ${label}; }`;
      }
      case "ternary": {
        const condSrc = source.slice(plan.cond.getStart(sf), plan.cond.getEnd());
        return `{ if (${condSrc}) ${emitPlan(plan.whenTrue)} else ${emitPlan(plan.whenFalse)} }`;
      }
    }
  };

  // Rewrite return statements back-to-front (if trmcMode !== null, rewrite ALL returns including base cases!)
  const bodyStart = body.getStart(sf) + 1;
  const bodyEnd = body.getEnd() - 1;
  let innerSrc = source.slice(bodyStart, bodyEnd);
  const sorted = [...returnPlans.entries()]
    .filter(([, p]) => trmcMode !== null || p.kind !== "base")
    .sort((a, b) => b[0].getStart(sf) - a[0].getStart(sf));
  for (const [retStmt, plan] of sorted) {
    const relStart = retStmt.getStart(sf) - bodyStart;
    const relEnd = retStmt.getEnd() - bodyStart;
    innerSrc = `${innerSrc.slice(0, relStart)}${emitPlan(plan)}${innerSrc.slice(relEnd)}`;
  }

  let prologue = "";
  if (trmcMode === "arrayCons") {
    prologue = `  const ${accVar} = [];\n`;
  } else if (trmcMode === "objectSpread") {
    prologue = `  const ${accVar} = {}; let ${hasVar} = false;\n`;
  } else if (trmcMode === "constIntAdd") {
    prologue = `  let ${accVar} = 0;\n`;
  } else if (trmcMode !== null) {
    const initVal = trmcMode === "bitAnd" ? "-1" : "0";
    prologue = `  let ${accVar} = ${initVal}, ${hasVar} = false;\n`;
  }
  const trailingRet = trmcMode !== null ? emitBaseReturn(null, "undefined") : "return;";
  const header = source.slice(fn.getStart(sf), body.getStart(sf));
  return `${header}{\n${prologue}  ${label}: while (true) {\n${innerSrc}\n    ${trailingRet}\n  }\n}`;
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
