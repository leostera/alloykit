/**
 * CPS Generator Erasure for Effect v4 `Effect.gen` and `Effect.fnUntraced`.
 *
 * When a standalone `Effect.gen` or `Effect.fnUntraced` yields arbitrary external Effects
 * (services, imported functions, async I/O, fibers, etc.) so it cannot erase the Effect
 * runtime completely, we still erase the JS generator (`function*`), `IteratorImpl`, and
 * per-`yield*` `{ value, done }` allocations by compiling straight-line + guard-clause
 * generator bodies directly into Effect's native `suspend` / `flatMap` / `map` / `asVoid`
 * combinators.
 *
 * Soundness invariants:
 * - Always wraps the outermost body in `Effect.suspend(() => ...)` (matching native
 *   `Effect.gen`'s exact lazy re-evaluation semantics on retry/repeat/reuse).
 * - Never transforms blocks containing `this`, `arguments`, non-delegating `yield`,
 *   or `yield*` inside loops / `try` / `switch` / non-tail non-guard `if` branches.
 * - Preserves `let` mutability by binding `let x = __ak_cN;` inside the continuation.
 * - Tail `return yield* e` emits `return (e);` with zero extra continuation frame.
 */

import ts from "typescript";

function unwrapParens(expr: ts.Expression): ts.Expression {
  let cur = expr;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

function hasYieldInSameFn(node: ts.Node): boolean {
  let found = false;
  const visit = (n: ts.Node): void => {
    if (found) return;
    if (ts.isYieldExpression(n)) {
      found = true;
      return;
    }
    if (n !== node && ts.isFunctionLike(n)) return;
    ts.forEachChild(n, visit);
  };
  visit(node);
  return found;
}

function hasReturnInSameFn(node: ts.Node): boolean {
  let found = false;
  const visit = (n: ts.Node): void => {
    if (found) return;
    if (ts.isReturnStatement(n)) {
      found = true;
      return;
    }
    if (n !== node && ts.isFunctionLike(n)) return;
    ts.forEachChild(n, visit);
  };
  visit(node);
  return found;
}

function hasForbiddenInSameFn(node: ts.Node): boolean {
  let found = false;
  const visit = (n: ts.Node): void => {
    if (found) return;
    if (n.kind === ts.SyntaxKind.ThisKeyword) {
      found = true;
      return;
    }
    if (ts.isIdentifier(n) && n.text === "arguments") {
      found = true;
      return;
    }
    if (ts.isYieldExpression(n) && !n.asteriskToken) {
      found = true;
      return;
    }
    // Arrow functions inherit lexical `this` and `arguments` from the enclosing generator!
    // Only non-arrow function-like nodes (`function`, methods, accessors, constructors) rebind them.
    if (n !== node && ts.isFunctionLike(n) && !ts.isArrowFunction(n)) return;
    ts.forEachChild(n, visit);
  };
  visit(node);
  return found;
}

/**
 * Check if a statement list definitely terminates (returns or throws on every exit path).
 */
function definitelyTerminates(stmts: ReadonlyArray<ts.Statement>): boolean {
  if (stmts.length === 0) return false;
  const last = stmts[stmts.length - 1]!;
  if (ts.isReturnStatement(last) || ts.isThrowStatement(last)) return true;
  if (ts.isBlock(last)) return definitelyTerminates(last.statements);
  if (ts.isIfStatement(last) && last.elseStatement) {
    const thenStmts = ts.isBlock(last.thenStatement) ? last.thenStatement.statements : [last.thenStatement];
    const elseStmts = ts.isBlock(last.elseStatement) ? last.elseStatement.statements : [last.elseStatement];
    return definitelyTerminates(thenStmts) && definitelyTerminates(elseStmts);
  }
  return false;
}

/**
 * True if every statement in `stmts` contains zero `yield*` (so it can run directly
 * inside an `Effect.map` callback returning a raw value instead of `Effect.flatMap`).
 */
function isPureTail(stmts: ReadonlyArray<ts.Statement>): boolean {
  for (const s of stmts) {
    if (hasYieldInSameFn(s)) return false;
  }
  return true;
}

function sliceNode(sf: ts.SourceFile, source: string, node: ts.Node): string {
  return source.slice(node.getStart(sf), node.getEnd());
}

/**
 * Attempt to compile a generator `Block` to a CPS Effect expression (returning an `Effect`).
 * Returns `null` if the block uses control flow that requires a native JS generator.
 */
export function tryEmitCpsGenBody(
  block: ts.Block,
  sf: ts.SourceFile,
  source: string,
  effectNs: string,
): string | null {
  if (hasForbiddenInSameFn(block)) return null;

  // Must contain at least one yield* to be worth CPS-erasing (zero-yield generators are
  // already handled by direct Effect.sync lowering before CPS is attempted).
  if (!hasYieldInSameFn(block)) return null;

  let counter = 0;
  const fresh = (p: string) => `__ak_c${p}${counter++}`;

  function emitStmts(
    stmts: ReadonlyArray<ts.Statement>,
    startIdx: number,
    fallthroughExpr: string = `${effectNs}.void`,
  ): string | null {
    const lines: string[] = [];

    for (let i = startIdx; i < stmts.length; i++) {
      const stmt = stmts[i]!;
      const isLast = i === stmts.length - 1;

      // 1. Return statement
      if (ts.isReturnStatement(stmt)) {
        if (!stmt.expression) {
          lines.push(`return ${effectNs}.void;`);
          return lines.join("\n");
        }
        const u = unwrapParens(stmt.expression);
        if (ts.isYieldExpression(u) && u.asteriskToken && u.expression) {
          if (hasYieldInSameFn(u.expression)) return null;
          lines.push(`return (${sliceNode(sf, source, u.expression)});`);
          return lines.join("\n");
        }
        if (hasYieldInSameFn(u)) return null;
        lines.push(`return ${effectNs}.succeed(${sliceNode(sf, source, u)});`);
        return lines.join("\n");
      }

      // 2. Variable statement: `const/let pat = yield* expr;`
      if (ts.isVariableStatement(stmt)) {
        if (!hasYieldInSameFn(stmt)) {
          lines.push(sliceNode(sf, source, stmt));
          continue;
        }
        if (stmt.declarationList.declarations.length !== 1) return null;
        const decl = stmt.declarationList.declarations[0]!;
        if (!decl.initializer) return null;
        const initU = unwrapParens(decl.initializer);
        if (!(ts.isYieldExpression(initU) && initU.asteriskToken && initU.expression)) return null;
        if (hasYieldInSameFn(initU.expression)) return null;

        const flags = stmt.declarationList.flags;
        const isLet = (flags & ts.NodeFlags.Let) !== 0;
        const isConst = (flags & ts.NodeFlags.Const) !== 0;
        if (!isConst && !isLet) return null;

        const yieldExpr = sliceNode(sf, source, initU.expression);
        const patText = sliceNode(sf, source, decl.name);
        const rest = stmts.slice(i + 1);

        // If nothing remains after this yield, jump to fallthrough or return void
        if (rest.length === 0) {
          if (fallthroughExpr === `${effectNs}.void`) {
            lines.push(`return ${effectNs}.asVoid(${yieldExpr});`);
          } else {
            lines.push(`return ${effectNs}.flatMap(${yieldExpr}, () => ${fallthroughExpr});`);
          }
          return lines.join("\n");
        }

        // Pure tail optimization: use Effect.map instead of Effect.flatMap + Effect.succeed!
        if (fallthroughExpr === `${effectNs}.void` && isPureTail(rest)) {
          const tailBody = rest.map((s) => sliceNode(sf, source, s)).join("\n");
          if (isLet) {
            const tmp = fresh("v");
            lines.push(`return ${effectNs}.map(${yieldExpr}, (${tmp}) => {\nlet ${patText} = ${tmp};\n${tailBody}\n});`);
          } else {
            lines.push(`return ${effectNs}.map(${yieldExpr}, (${patText}) => {\n${tailBody}\n});`);
          }
          return lines.join("\n");
        }

        const restBody = emitStmts(stmts, i + 1, fallthroughExpr);
        if (restBody === null) return null;
        if (isLet) {
          const tmp = fresh("v");
          lines.push(`return ${effectNs}.flatMap(${yieldExpr}, (${tmp}) => {\nlet ${patText} = ${tmp};\n${restBody}\n});`);
        } else {
          lines.push(`return ${effectNs}.flatMap(${yieldExpr}, (${patText}) => {\n${restBody}\n});`);
        }
        return lines.join("\n");
      }

      // 3. Expression statement: bare `yield* expr;`
      if (ts.isExpressionStatement(stmt)) {
        if (!hasYieldInSameFn(stmt)) {
          lines.push(sliceNode(sf, source, stmt));
          continue;
        }
        const u = unwrapParens(stmt.expression);
        if (ts.isYieldExpression(u) && u.asteriskToken && u.expression) {
          if (hasYieldInSameFn(u.expression)) return null;
          const yieldExpr = sliceNode(sf, source, u.expression);
          const rest = stmts.slice(i + 1);
          if (rest.length === 0) {
            if (fallthroughExpr === `${effectNs}.void`) {
              lines.push(`return ${effectNs}.asVoid(${yieldExpr});`);
            } else {
              lines.push(`return ${effectNs}.flatMap(${yieldExpr}, () => ${fallthroughExpr});`);
            }
            return lines.join("\n");
          }
          if (fallthroughExpr === `${effectNs}.void` && isPureTail(rest)) {
            const tailBody = rest.map((s) => sliceNode(sf, source, s)).join("\n");
            lines.push(`return ${effectNs}.map(${yieldExpr}, () => {\n${tailBody}\n});`);
            return lines.join("\n");
          }
          const restBody = emitStmts(stmts, i + 1, fallthroughExpr);
          if (restBody === null) return null;
          lines.push(`return ${effectNs}.flatMap(${yieldExpr}, () => {\n${restBody}\n});`);
          return lines.join("\n");
        }
        return null;
      }

      // 4. If statement: pure (no yield/return), early-exit guard clause, or tail if/else!
      if (ts.isIfStatement(stmt)) {
        if (hasYieldInSameFn(stmt.expression)) return null;
        const condText = sliceNode(sf, source, stmt.expression);
        const thenStmts = ts.isBlock(stmt.thenStatement) ? stmt.thenStatement.statements : [stmt.thenStatement];
        const elseStmts = stmt.elseStatement
          ? ts.isBlock(stmt.elseStatement)
            ? stmt.elseStatement.statements
            : [stmt.elseStatement]
          : null;

        // 4a. Pure if with no yield* and no return -> emit raw
        if (!hasYieldInSameFn(stmt) && !hasReturnInSameFn(stmt)) {
          lines.push(sliceNode(sf, source, stmt));
          continue;
        }

        // 4b. Early-exit guard clause: `if (cond) { ... return/throw; }` with no else
        if (elseStmts === null && definitelyTerminates(thenStmts)) {
          const thenBody = emitStmts(thenStmts, 0);
          if (thenBody === null) return null;
          lines.push(`if (${condText}) {\n${thenBody}\n}`);
          continue;
        }

        // 4c. Tail if / else (last statement in block)
        if (isLast) {
          const thenBody = emitStmts(thenStmts, 0, fallthroughExpr);
          if (thenBody === null) return null;
          if (elseStmts !== null) {
            const elseBody = emitStmts(elseStmts, 0, fallthroughExpr);
            if (elseBody === null) return null;
            lines.push(`if (${condText}) {\n${thenBody}\n} else {\n${elseBody}\n}`);
          } else {
            lines.push(`if (${condText}) {\n${thenBody}\n} else {\nreturn ${fallthroughExpr};\n}`);
          }
          return lines.join("\n");
        }

        // 4d. Non-tail if/else with yield* or early return -> emit join-point continuation!
        const restBody = emitStmts(stmts, i + 1, fallthroughExpr);
        if (restBody === null) return null;
        const joinFn = fresh("k");
        const joinCall = `${joinFn}()`;
        const thenBody = emitStmts(thenStmts, 0, joinCall);
        if (thenBody === null) return null;
        const elseBody = elseStmts !== null ? emitStmts(elseStmts, 0, joinCall) : `return ${joinCall};`;
        if (elseBody === null) return null;
        lines.push(`const ${joinFn} = () => {\n${restBody}\n};`);
        lines.push(`if (${condText}) {\n${thenBody}\n} else {\n${elseBody}\n}`);
        return lines.join("\n");
      }

      // 5. Any other statement: only safe raw if it contains neither yield* nor return
      if (hasYieldInSameFn(stmt) || hasReturnInSameFn(stmt)) {
        return null;
      }
      lines.push(sliceNode(sf, source, stmt));
    }

    lines.push(`return ${fallthroughExpr};`);
    return lines.join("\n");
  }

  const body = emitStmts(block.statements, 0);
  if (body === null) return null;
  return `${effectNs}.suspend(() => {\n${body}\n})`;
}
