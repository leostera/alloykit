/**
 * Static Region-Based ArrayBuffer / TypedArray Reclamation (`ts:autoFreeBuffer`):
 * Perceus / FBIP-inspired deterministic backing-store reclamation for V8 / Cloudflare Workers.
 *
 * V8 allocates ArrayBuffer backing stores in external memory outside the young-gen heap,
 * where dead buffers linger in RSS until a major GC cycle runs. ES2024 `ArrayBuffer.prototype.transfer(0)`
 * synchronously releases the backing store back to the OS allocator in O(1).
 *
 * This pass performs lexical escape + liveness analysis inside function blocks:
 *   1. Detects fresh, owned `const buf = new ArrayBuffer(n)` or `const u = new Uint8Array(n)` (etc.)
 *   2. Proves `buf` NEVER escapes (never returned, assigned, captured by a closure, `.subarray()`-aliased,
 *      or passed to an unknown function; only consumed by known non-retaining operations).
 *   3. Finds the exact last-use statement in the enclosing block (so buffers used BEFORE an `await fetch(...)`
 *      are freed BEFORE the Worker suspends!).
 *   4. Wraps the lifetime region in `try { ... } finally { if (!ab.detached && typeof ab.transfer === "function") ab.transfer(0); }`
 *      (preserving block-scoped `const` bindings referenced after the region via safe hoisting!).
 *   5. Emits `ts:bufferMayLeak` diagnostic warnings when a local buffer escapes without manual `.transfer(0)`.
 */

import ts from "typescript";
import { extendShadowedScope, isValueIdentifierReference, type TextEdit } from "@alloykit/core";

export const TYPED_ARRAY_CTORS = new Set([
  "Uint8Array",
  "Int8Array",
  "Uint8ClampedArray",
  "Uint16Array",
  "Int16Array",
  "Uint32Array",
  "Int32Array",
  "Float32Array",
  "Float64Array",
  "BigInt64Array",
  "BigUint64Array",
]);

/** TypedArray methods guaranteed NOT to retain a reference to the receiver or its backing ArrayBuffer. */
const SAFE_TYPED_ARRAY_METHODS = new Set([
  "fill",
  "set",
  "copyWithin",
  "reverse",
  "sort",
  "slice", // always copies into a NEW ArrayBuffer
  "indexOf",
  "lastIndexOf",
  "includes",
  "at",
  "join",
  "toString",
  "toLocaleString",
]);

/** Callback-taking TypedArray methods safe ONLY when callback takes <= 2 params (3rd param is `thisArg` array!) & no `arguments`. */
const SAFE_CALLBACK_METHODS = new Set([
  "every",
  "some",
  "find",
  "findIndex",
  "findLast",
  "findLastIndex",
  "forEach",
]);

/** Reduce methods: 4th param is the array! Safe when callback takes <= 3 params & no `arguments`. */
const SAFE_REDUCE_METHODS = new Set(["reduce", "reduceRight"]);

/** Scalar properties safe to read on TypedArray or ArrayBuffer. */
const SAFE_SCALAR_PROPS = new Set([
  "length",
  "byteLength",
  "byteOffset",
  "BYTES_PER_ELEMENT",
  "detached",
  "resizable",
  "maxByteLength",
]);

function unwrapParens(e: ts.Expression): ts.Expression {
  let cur = e;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

/**
 * Syntactically guaranteed to evaluate to a JS number (never an ArrayBuffer / SharedArrayBuffer / string key!).
 * Audit #8 A8-2: NEVER trust `.length`/`.byteLength` on arbitrary objects — a hostile `{ length: callerAb }`
 * would bypass the `typeof === "number"` ownership guard!
 */
function isGuaranteedNumericExpr(expr: ts.Expression, numericVars: ReadonlySet<string> = new Set()): boolean {
  const u = unwrapParens(expr);
  if (ts.isNumericLiteral(u)) return true;
  if (ts.isIdentifier(u) && numericVars.has(u.text)) return true;
  if (
    ts.isPrefixUnaryExpression(u) &&
    (u.operator === ts.SyntaxKind.PlusToken || u.operator === ts.SyntaxKind.MinusToken || u.operator === ts.SyntaxKind.TildeToken)
  ) {
    // Reject BigInt literals (e.g. -1n)
    return !ts.isBigIntLiteral(unwrapParens(u.operand));
  }
  if (ts.isBinaryExpression(u)) {
    const op = u.operatorToken.kind;
    if (
      op === ts.SyntaxKind.MinusToken ||
      op === ts.SyntaxKind.AsteriskToken ||
      op === ts.SyntaxKind.SlashToken ||
      op === ts.SyntaxKind.PercentToken ||
      op === ts.SyntaxKind.LessThanLessThanToken ||
      op === ts.SyntaxKind.GreaterThanGreaterThanToken ||
      op === ts.SyntaxKind.GreaterThanGreaterThanGreaterThanToken ||
      op === ts.SyntaxKind.BarToken ||
      op === ts.SyntaxKind.AmpersandToken ||
      op === ts.SyntaxKind.CaretToken
    ) {
      return !ts.isBigIntLiteral(unwrapParens(u.left)) && !ts.isBigIntLiteral(unwrapParens(u.right));
    }
    if (op === ts.SyntaxKind.PlusToken) {
      return isGuaranteedNumericExpr(u.left, numericVars) && isGuaranteedNumericExpr(u.right, numericVars);
    }
  }
  return false;
}

/** Check if `for (let i = <num>; ...; i++/--/+=<num>)` guarantees `i` is always a JS number inside its body. */
function getNumericForLoopVar(forStmt: ts.ForStatement, outerNumeric: ReadonlySet<string>): string | null {
  const init = forStmt.initializer;
  if (!init || !ts.isVariableDeclarationList(init)) return null;
  if (init.declarations.length !== 1) return null;
  const d = init.declarations[0]!;
  if (!ts.isIdentifier(d.name) || !d.initializer || !isGuaranteedNumericExpr(d.initializer, outerNumeric)) return null;
  const name = d.name.text;
  // Ensure `name` is never assigned a non-numeric value inside the condition, incrementor, or body
  let unsafeAssign = false;
  const checkDestructTarget = (lhs: ts.Expression): void => {
    if (unsafeAssign) return;
    const u = unwrapParens(lhs);
    if (ts.isIdentifier(u)) {
      if (u.text === name) unsafeAssign = true;
      return;
    }
    if (ts.isArrayLiteralExpression(u)) {
      for (const el of u.elements) {
        if (ts.isSpreadElement(el)) checkDestructTarget(el.expression);
        else if (ts.isBinaryExpression(el) && el.operatorToken.kind === ts.SyntaxKind.EqualsToken) {
          checkDestructTarget(el.left);
        } else {
          checkDestructTarget(el);
        }
      }
      return;
    }
    if (ts.isObjectLiteralExpression(u)) {
      for (const prop of u.properties) {
        if (ts.isShorthandPropertyAssignment(prop)) {
          if (prop.name.text === name) unsafeAssign = true;
        } else if (ts.isPropertyAssignment(prop)) {
          const init = prop.initializer;
          if (ts.isBinaryExpression(init) && init.operatorToken.kind === ts.SyntaxKind.EqualsToken) {
            checkDestructTarget(init.left);
          } else {
            checkDestructTarget(init);
          }
        } else if (ts.isSpreadAssignment(prop)) {
          checkDestructTarget(prop.expression);
        }
      }
    }
  };
  const checkAssign = (n: ts.Node): void => {
    if (unsafeAssign) return;
    if (ts.isForOfStatement(n) || ts.isForInStatement(n)) {
      if (!ts.isVariableDeclarationList(n.initializer)) {
        checkDestructTarget(n.initializer);
      }
    }
    if (ts.isBinaryExpression(n)) {
      const k = n.operatorToken.kind;
      if (k === ts.SyntaxKind.EqualsToken && (ts.isArrayLiteralExpression(unwrapParens(n.left)) || ts.isObjectLiteralExpression(unwrapParens(n.left)))) {
        checkDestructTarget(n.left);
      } else if (ts.isIdentifier(n.left) && n.left.text === name) {
        if (k === ts.SyntaxKind.EqualsToken || k === ts.SyntaxKind.PlusEqualsToken) {
          if (!isGuaranteedNumericExpr(n.right, outerNumeric)) unsafeAssign = true;
        } else if (
          k === ts.SyntaxKind.MinusEqualsToken ||
          k === ts.SyntaxKind.AsteriskEqualsToken ||
          k === ts.SyntaxKind.SlashEqualsToken ||
          k === ts.SyntaxKind.PercentEqualsToken ||
          k === ts.SyntaxKind.LessThanLessThanEqualsToken ||
          k === ts.SyntaxKind.GreaterThanGreaterThanEqualsToken ||
          k === ts.SyntaxKind.GreaterThanGreaterThanGreaterThanEqualsToken ||
          k === ts.SyntaxKind.BarEqualsToken ||
          k === ts.SyntaxKind.AmpersandEqualsToken ||
          k === ts.SyntaxKind.CaretEqualsToken
        ) {
          // Always numeric
        } else if (
          k === ts.SyntaxKind.BarBarEqualsToken ||
          k === ts.SyntaxKind.AmpersandAmpersandEqualsToken ||
          k === ts.SyntaxKind.QuestionQuestionEqualsToken
        ) {
          unsafeAssign = true;
        }
      }
    }
    ts.forEachChild(n, checkAssign);
  };
  if (forStmt.condition) checkAssign(forStmt.condition);
  if (forStmt.incrementor) checkAssign(forStmt.incrementor);
  checkAssign(forStmt.statement);
  return unsafeAssign ? null : name;
}

function isSafeCallbackArg(cb: ts.Expression, maxParams: number): boolean {
  const u = unwrapParens(cb);
  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) return false;
  if (u.parameters.length > maxParams) return false;
  if (u.parameters.some((p) => p.dotDotDotToken)) return false;
  let hasArguments = false;
  const check = (n: ts.Node): void => {
    if (hasArguments) return;
    if (n !== u && ts.isFunctionLike(n)) return;
    if (ts.isIdentifier(n) && n.text === "arguments") {
      hasArguments = true;
      return;
    }
    ts.forEachChild(n, check);
  };
  check(u.body);
  return !hasArguments;
}

/**
 * Determine whether a specific value reference `id` to buffer variable `varName`
 * is in a provably non-escaping consumer position.
 */
function isSafeBufferUse(
  id: ts.Identifier,
  isArrayBuffer: boolean,
  shadowed: ReadonlySet<string>,
  numericVars: ReadonlySet<string>,
): boolean {
  const p = id.parent;

  // 1. Indexed element read/write: `u[0]`, `u[i]` (TypedArray only, PROVABLY NUMERIC index!).
  // Audit #8 A8-1: NEVER allow string keys like `u["buffer"]`, `u["subarray"]`, or dynamic `u[k]`!
  if (
    !isArrayBuffer &&
    ts.isElementAccessExpression(p) &&
    p.expression === id &&
    isGuaranteedNumericExpr(p.argumentExpression, numericVars)
  ) {
    return true;
  }

  // 2. Property access: `u.length`, `u.fill(...)`, `ab.slice(...)`, etc.
  if (ts.isPropertyAccessExpression(p) && p.expression === id) {
    const prop = p.name.text;
    if (SAFE_SCALAR_PROPS.has(prop)) {
      // Ensure it is only read, not assigned to
      return !(ts.isBinaryExpression(p.parent) && p.parent.left === p);
    }
    if (ts.isCallExpression(p.parent) && p.parent.expression === p) {
      const call = p.parent;
      if (isArrayBuffer) {
        // `ab.slice(...)` always copies into a fresh ArrayBuffer; `ab.transfer(0)` is manual free
        return prop === "slice";
      }
      if (SAFE_TYPED_ARRAY_METHODS.has(prop)) {
        // `.reverse()`, `.sort()`, `.fill()` return `this` (the TypedArray)! Only safe if return value is discarded!
        if (prop === "fill" || prop === "copyWithin" || prop === "reverse" || prop === "sort") {
          return ts.isExpressionStatement(call.parent);
        }
        return true;
      }
      if (SAFE_CALLBACK_METHODS.has(prop) && call.arguments.length >= 1) {
        return isSafeCallbackArg(call.arguments[0]!, 2);
      }
      if (SAFE_REDUCE_METHODS.has(prop) && call.arguments.length >= 1) {
        return isSafeCallbackArg(call.arguments[0]!, 3);
      }
    }
    return false;
  }

  // 3. Spread into array literal: `[...u]` (TypedArray only — copies numbers!)
  if (!isArrayBuffer && ts.isSpreadElement(p) && p.expression === id && ts.isArrayLiteralExpression(p.parent)) {
    return true;
  }

  // 4. `for (const x of u)` (TypedArray only — iterates primitive numbers!)
  if (!isArrayBuffer && ts.isForOfStatement(p) && p.expression === id) {
    return true;
  }

  // 5. Known synchronous, non-retaining call arguments:
  //    - `Array.from(u)` (TypedArray only!)
  //    - `decoder.decode(u)` / `new TextDecoder().decode(u)`
  //    - `encoder.encodeInto(str, u)`
  //    - `crypto.getRandomValues(u)` (only when return value is discarded!)
  if (ts.isCallExpression(p) && p.arguments.includes(id)) {
    const callee = unwrapParens(p.expression);
    if (ts.isPropertyAccessExpression(callee)) {
      const m = callee.name.text;
      // `Array.from(u)`
      if (
        !isArrayBuffer &&
        !shadowed.has("Array") &&
        ts.isIdentifier(callee.expression) &&
        callee.expression.text === "Array" &&
        m === "from" &&
        p.arguments.length === 1 &&
        p.arguments[0] === id
      ) {
        return true;
      }
      // `new TextDecoder(...).decode(u)` -> returns JS string synchronously, never retains `u`!
      if (
        m === "decode" &&
        p.arguments[0] === id &&
        ts.isNewExpression(unwrapParens(callee.expression)) &&
        ts.isIdentifier((unwrapParens(callee.expression) as ts.NewExpression).expression) &&
        ((unwrapParens(callee.expression) as ts.NewExpression).expression as ts.Identifier).text === "TextDecoder" &&
        !shadowed.has("TextDecoder")
      ) {
        return true;
      }
      // `new TextEncoder().encodeInto(str, u)` -> writes into `u`, returns `{ read, written }`!
      if (
        !isArrayBuffer &&
        m === "encodeInto" &&
        p.arguments[1] === id &&
        ts.isNewExpression(unwrapParens(callee.expression)) &&
        ts.isIdentifier((unwrapParens(callee.expression) as ts.NewExpression).expression) &&
        ((unwrapParens(callee.expression) as ts.NewExpression).expression as ts.Identifier).text === "TextEncoder" &&
        !shadowed.has("TextEncoder")
      ) {
        return true;
      }
      // `crypto.getRandomValues(u)` -> fills `u` synchronously; returns `u`, so safe ONLY as ExpressionStatement!
      if (
        !isArrayBuffer &&
        !shadowed.has("crypto") &&
        ts.isIdentifier(callee.expression) &&
        callee.expression.text === "crypto" &&
        m === "getRandomValues" &&
        p.arguments.length === 1 &&
        p.arguments[0] === id &&
        ts.isExpressionStatement(p.parent)
      ) {
        return true;
      }
    }
  }

  return false;
}

/** Collect all identifier names referenced in `stmts`. */
function collectReferencedIdentifiers(stmts: ReadonlyArray<ts.Statement>): Set<string> {
  const refs = new Set<string>();
  const walk = (n: ts.Node): void => {
    if (ts.isTypeNode(n)) return;
    if (ts.isIdentifier(n) && isValueIdentifierReference(n)) refs.add(n.text);
    ts.forEachChild(n, walk);
  };
  for (const s of stmts) walk(s);
  return refs;
}

export interface BufferReclaimDiagnostic {
  readonly kind: "compiled" | "fallback";
  readonly site: "ts:autoFreeBuffer" | "ts:bufferMayLeak" | "ts:preAwaitDrop";
  readonly reason?: string;
}

export interface BufferReclaimPlan {
  readonly edits: ReadonlyArray<TextEdit>;
  readonly coveredSpans: ReadonlyArray<{ readonly start: number; readonly end: number }>;
  readonly diagnostics: ReadonlyArray<BufferReclaimDiagnostic>;
}

/**
 * Analyze all function blocks in `sf` for local owned `ArrayBuffer` / `TypedArray`
 * allocations that do not escape, and inject deterministic `try { ... } finally { transfer(0) }`
 * reclamation regions ending right after the buffer's last use!
 */
/** Evaluate static numeric byte length if known at compile time (e.g. `4096`, `1024 * 8`), else null. */
function tryEvalStaticByteCount(expr: ts.Expression, bytesPerElem: number): number | null {
  const u = unwrapParens(expr);
  if (ts.isNumericLiteral(u)) return Number(u.text) * bytesPerElem;
  if (ts.isBinaryExpression(u) && u.operatorToken.kind === ts.SyntaxKind.AsteriskToken) {
    const l = tryEvalStaticByteCount(u.left, 1);
    const r = tryEvalStaticByteCount(u.right, 1);
    if (l !== null && r !== null) return l * r * bytesPerElem;
  }
  return null;
}

const TYPED_ARRAY_BPE: Record<string, number> = {
  ArrayBuffer: 1,
  Uint8Array: 1,
  Int8Array: 1,
  Uint8ClampedArray: 1,
  Uint16Array: 2,
  Int16Array: 2,
  Uint32Array: 4,
  Int32Array: 4,
  Float32Array: 4,
  Float64Array: 8,
  BigInt64Array: 8,
  BigUint64Array: 8,
};

export function collectBufferReclaimPlan(
  sf: ts.SourceFile,
  source: string,
  existingCoveredSpans: ReadonlyArray<{ readonly start: number; readonly end: number }>,
  uidStart: number,
  mutatedIds: ReadonlySet<string> = new Set(),
  minByteLength = 4096,
  omitFeatureCheck = false,
): BufferReclaimPlan {
  const edits: TextEdit[] = [];
  const coveredSpans: Array<{ readonly start: number; readonly end: number }> = [];
  const diagnostics: BufferReclaimDiagnostic[] = [];
  let uid = uidStart;

  const overlapsAny = (start: number, end: number): boolean =>
    existingCoveredSpans.some((sp) => !(end <= sp.start || start >= sp.end)) ||
    coveredSpans.some((sp) => !(end <= sp.start || start >= sp.end));

  const analyzeBlock = (block: ts.Block, shadowed: ReadonlySet<string>, insideGenerator: boolean): void => {
    if (insideGenerator) return;
    const stmts = block.statements;
    if (stmts.length === 0) return;

    const blockSh = extendShadowedScope(block, shadowed);

    for (let i = 0; i < stmts.length; i++) {
      const stmt = stmts[i]!;
      if (!ts.isVariableStatement(stmt)) continue;
      const isConstStmt = (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0;
      const isLetStmt = (stmt.declarationList.flags & ts.NodeFlags.Let) !== 0;
      if (!isConstStmt && !isLetStmt) continue;
      const declListKw = isConstStmt ? "const" : "let";

      // Support single-declarator AND minified multi-declarator (`let a = 1, buf = new Uint8Array(8192), b = 2;`)!
      const allDecls = stmt.declarationList.declarations;
      let targetDeclIdx = -1;
      for (let di = 0; di < allDecls.length; di++) {
        const cand = allDecls[di]!;
        if (!ts.isIdentifier(cand.name) || !cand.initializer) continue;
        // For `let`, require the binding is NEVER reassigned anywhere in the module
        if (isLetStmt && mutatedIds.has(cand.name.text)) continue;
        const candInit = unwrapParens(cand.initializer);
        if (!ts.isNewExpression(candInit) || !ts.isIdentifier(candInit.expression)) continue;
        const c = candInit.expression.text;
        if (c === "ArrayBuffer" || TYPED_ARRAY_CTORS.has(c)) {
          targetDeclIdx = di;
          break;
        }
      }
      if (targetDeclIdx === -1) continue;

      const decl = allDecls[targetDeclIdx]!;
      const varName = (decl.name as ts.Identifier).text;
      const beforeDecls = allDecls.slice(0, targetDeclIdx);
      const afterDecls = allDecls.slice(targetDeclIdx + 1);
      // If multi-declarator has trailing declarators referencing `varName`, bail cleanly
      if (afterDecls.length > 0) {
        let trailingUsesBuf = false;
        const chk = (n: ts.Node): void => {
          if (trailingUsesBuf || ts.isTypeNode(n)) return;
          if (ts.isIdentifier(n) && n.text === varName && isValueIdentifierReference(n)) {
            trailingUsesBuf = true;
            return;
          }
          ts.forEachChild(n, chk);
        };
        for (const ad of afterDecls) chk(ad);
        if (trailingUsesBuf) continue;
      }

      const init = unwrapParens(decl.initializer!) as ts.NewExpression;
      const ctor = (init.expression as ts.Identifier).text;
      const isArrayBuffer = ctor === "ArrayBuffer";
      if (blockSh.has(ctor)) continue;

      // Require 1-arg constructor (`new ArrayBuffer(n)` or `new Uint8Array(n)`) with no spread
      if (!init.arguments || init.arguments.length !== 1) continue;
      const sizeArg = init.arguments[0]!;
      if (ts.isSpreadElement(sizeArg)) continue;

      // Cross-engine JIT threshold (V8/JSC/SpiderMonkey all materialize lazy ArrayBuffer wrappers on small
      // TypedArrays <= 64B-2KB, causing 5x-23x slowdowns; skip small static buffers < minByteLength!).
      const bpe = TYPED_ARRAY_BPE[ctor] ?? 1;
      const staticBytes = tryEvalStaticByteCount(sizeArg, bpe);
      if (staticBytes !== null && staticBytes < minByteLength) continue;

      // Scan all subsequent statements in this block for references to `varName`!
      // Track `innerSh` separately from `blockSh` because `blockSh` already includes `varName` itself.
      let escaped = false;
      let directlyReturned = false;
      let manualTransferSeen = false;
      let lastUseIdx = -1;

      for (let j = i + 1; j < stmts.length; j++) {
        const s = stmts[j]!;
        let usedHere = false;

        const scanUse = (
          n: ts.Node,
          builtinSh: ReadonlySet<string>,
          innerSh: ReadonlySet<string>,
          numericVars: ReadonlySet<string>,
          inNestedFn: boolean,
        ): void => {
          if (ts.isTypeNode(n)) return;
          if (ts.isFunctionLike(n)) {
            const fnBuilt = extendShadowedScope(n, builtinSh);
            const fnInner = extendShadowedScope(n, innerSh);
            ts.forEachChild(n, (c) => scanUse(c, fnBuilt, fnInner, new Set(), true));
            return;
          }
          const introducesScope =
            ts.isBlock(n) ||
            ts.isForStatement(n) ||
            ts.isForOfStatement(n) ||
            ts.isForInStatement(n) ||
            ts.isCatchClause(n);
          const nextBuilt = introducesScope ? extendShadowedScope(n, builtinSh) : builtinSh;
          const nextInner = introducesScope ? extendShadowedScope(n, innerSh) : innerSh;
          let nextNumeric: ReadonlySet<string> = numericVars;
          if (ts.isForStatement(n)) {
            const loopVar = getNumericForLoopVar(n, numericVars);
            if (loopVar) {
              const s = new Set(numericVars);
              s.add(loopVar);
              nextNumeric = s;
            }
          } else if (introducesScope && numericVars.size > 0) {
            const localDecl = extendShadowedScope(n, new Set());
            let copy: Set<string> | null = null;
            for (const ld of localDecl) {
              if (numericVars.has(ld)) {
                if (!copy) copy = new Set(numericVars);
                copy.delete(ld);
              }
            }
            if (copy) nextNumeric = copy;
          }

          if (ts.isIdentifier(n) && n.text === varName && !innerSh.has(varName) && isValueIdentifierReference(n)) {
            usedHere = true;
            if (inNestedFn) {
              escaped = true;
            } else {
              // Check manual `.transfer(...)` or `.buffer.transfer(...)`
              const p = n.parent;
              if (
                ts.isPropertyAccessExpression(p) &&
                p.expression === n &&
                ((isArrayBuffer && p.name.text === "transfer") ||
                  (!isArrayBuffer &&
                    p.name.text === "buffer" &&
                    ts.isPropertyAccessExpression(p.parent) &&
                    p.parent.name.text === "transfer"))
              ) {
                manualTransferSeen = true;
              } else if (ts.isReturnStatement(p) && p.expression === n) {
                directlyReturned = true;
                escaped = true;
              } else if (!isSafeBufferUse(n, isArrayBuffer, nextBuilt, nextNumeric)) {
                escaped = true;
              }
            }
          }
          ts.forEachChild(n, (c) => scanUse(c, nextBuilt, nextInner, nextNumeric, inNestedFn));
        };
        scanUse(s, blockSh, new Set(), new Set(), false);

        if (usedHere) lastUseIdx = j;
      }

      // Skip if user already manually calls `.transfer(...)`
      if (manualTransferSeen) continue;

      // If buffer escapes (without being directly returned), emit a helpful warning diagnostic!
      if (escaped) {
        if (!directlyReturned) {
          diagnostics.push({
            kind: "fallback",
            site: "ts:bufferMayLeak",
            reason: `Allocated ${ctor} \`${varName}\` escapes or is passed to an unknown consumer without manual \`.transfer(0)\``,
          });
        }
        continue;
      }

      // If buffer is never used at all after declaration, free it immediately right after declaration
      const regionEndIdx = lastUseIdx === -1 ? i : lastUseIdx;
      const spanStart = stmt.getStart(sf);
      const spanEnd = stmts[regionEndIdx]!.getEnd();
      if (overlapsAny(spanStart, spanEnd)) continue;

      // Check whether any declarations inside `stmts[i + 1 .. regionEndIdx]` are referenced in `stmts[regionEndIdx + 1 ..]`!
      const afterStmts = stmts.slice(regionEndIdx + 1);
      const refsAfter = afterStmts.length > 0 ? collectReferencedIdentifiers(afterStmts) : new Set<string>();

      const hoistLets: string[] = [];
      const bodyParts: string[] = [];
      let canWrapCleanly = true;

      for (let j = i + 1; j <= regionEndIdx; j++) {
        const s = stmts[j]!;
        if (ts.isVariableStatement(s)) {
          const isVar = (s.declarationList.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0;
          if (isVar) {
            bodyParts.push(source.slice(s.getStart(sf), s.getEnd()));
            continue;
          }
          const decls = s.declarationList.declarations;
          const anyUsedAfter = decls.some((d) => ts.isIdentifier(d.name) && refsAfter.has(d.name.text));
          const anyComplexUsedAfter = decls.some((d) => {
            if (ts.isIdentifier(d.name)) return false;
            const boundNames = extendShadowedScope(s, new Set());
            for (const bn of boundNames) if (refsAfter.has(bn)) return true;
            return false;
          });
          if (anyComplexUsedAfter) {
            canWrapCleanly = false;
            break;
          }
          if (anyUsedAfter) {
            // Hoist simple single-identifier declarations `const total = expr;` -> `let total;` before `try`, `total = expr;` inside `try`!
            if (decls.length !== 1 || !ts.isIdentifier(decls[0]!.name)) {
              canWrapCleanly = false;
              break;
            }
            const d = decls[0]!;
            const name = (d.name as ts.Identifier).text;
            // Audit #8 A8-3: NEVER hoist `let x;` above `try` if `x` is referenced in any earlier
            // statement `stmts[i+1 .. j-1]` OR in its own initializer — doing so would erase JS TDZ!
            const refsBefore = collectReferencedIdentifiers(stmts.slice(i + 1, j));
            const refsInInit = d.initializer ? collectReferencedIdentifiers([s]) : new Set<string>();
            if (refsBefore.has(name) || refsInInit.has(name)) {
              canWrapCleanly = false;
              break;
            }
            const typeAnn = d.type ? `: ${source.slice(d.type.getStart(sf), d.type.getEnd())}` : "";
            hoistLets.push(`${name}${typeAnn}`);
            if (d.initializer) {
              bodyParts.push(`${name} = (${source.slice(d.initializer.getStart(sf), d.initializer.getEnd())});`);
            }
            continue;
          }
        } else if ((ts.isFunctionDeclaration(s) || ts.isClassDeclaration(s)) && s.name && refsAfter.has(s.name.text)) {
          canWrapCleanly = false;
          break;
        }
        bodyParts.push(source.slice(s.getStart(sf), s.getEnd()));
      }

      if (!canWrapCleanly) {
        diagnostics.push({
          kind: "fallback",
          site: "ts:bufferMayLeak",
          reason: `Allocated ${ctor} \`${varName}\` shares region with complex bindings used later; free manually with \`.transfer(0)\``,
        });
        continue;
      }

      const id = uid++;
      const guaranteedNum = isArrayBuffer || isGuaranteedNumericExpr(sizeArg);
      const abExpr = isArrayBuffer ? varName : `${varName}.buffer`;
      let declSrc: string;
      let freeStmt: string;

      const beforePrefix =
        beforeDecls.length > 0
          ? `${declListKw} ${beforeDecls.map((d) => source.slice(d.getStart(sf), d.getEnd())).join(", ")};\n`
          : "";
      const afterDeclLine =
        afterDecls.length > 0
          ? `\n${declListKw} ${afterDecls.map((d) => source.slice(d.getStart(sf), d.getEnd())).join(", ")};`
          : "";
      const minGuard = staticBytes !== null ? "" : `${varName}.byteLength >= ${minByteLength} && `;
      const singleDeclSrc = `${declListKw} ${source.slice(decl.getStart(sf), decl.getEnd())};`;

      const transferCheck = omitFeatureCheck ? "" : ` && typeof ${abExpr}.transfer === "function"`;
      if (guaranteedNum) {
        declSrc = `${beforePrefix}${singleDeclSrc}${afterDeclLine}`;
        freeStmt = `if (${minGuard}!${abExpr}.detached${transferCheck}) ${abExpr}.transfer(0);`;
      } else {
        // Single-eval size arg & runtime ownership + minByteLength check so small TypedArrays never pay lazy .buffer
        // materialization AND new Uint8Array(callerArrayBuffer) NEVER detaches caller's buffer!
        const szVar = `__ak_bsz${id}`;
        const sizeSrc = source.slice(sizeArg.getStart(sf), sizeArg.getEnd());
        const declTypeAnn = decl.type ? `: ${source.slice(decl.type.getStart(sf), decl.type.getEnd())}` : "";
        declSrc = `${beforePrefix}const ${szVar} = ${sizeSrc}; ${declListKw} ${varName}${declTypeAnn} = new ${ctor}(${szVar});${afterDeclLine}`;
        freeStmt = `if (typeof ${szVar} === "number" && ${minGuard}!${abExpr}.detached${transferCheck}) ${abExpr}.transfer(0);`;
      }

      const hoistPrefix = hoistLets.length > 0 ? hoistLets.map((h) => `let ${h};`).join("\n") + "\n" : "";
      const replacement =
        regionEndIdx === i
          ? `${declSrc} ${freeStmt}`
          : `${declSrc}\n${hoistPrefix}try {\n${bodyParts.join("\n")}\n} finally { ${freeStmt} }`;

      edits.push({ start: spanStart, end: spanEnd, replacement });
      coveredSpans.push({ start: spanStart, end: spanEnd });
      diagnostics.push({ kind: "compiled", site: "ts:autoFreeBuffer" });

      // Skip past the wrapped region in this pass (a subsequent fixpoint pass handles any inner/remaining buffers)
      i = regionEndIdx;
    }
  };

  const walk = (n: ts.Node, sh: ReadonlySet<string>, inFn: boolean, inGen: boolean): void => {
    if (ts.isTypeNode(n)) return;
    if (
      ts.isFunctionDeclaration(n) ||
      ts.isFunctionExpression(n) ||
      ts.isArrowFunction(n) ||
      ts.isMethodDeclaration(n) ||
      ts.isGetAccessorDeclaration(n) ||
      ts.isSetAccessorDeclaration(n) ||
      ts.isConstructorDeclaration(n)
    ) {
      const nextGen = "asteriskToken" in n && Boolean(n.asteriskToken);
      const nextSh = extendShadowedScope(n, sh);
      if (n.body && ts.isBlock(n.body)) {
        analyzeBlock(n.body, nextSh, nextGen);
      }
      ts.forEachChild(n, (c) => walk(c, nextSh, true, nextGen));
      return;
    }
    if (inFn && ts.isBlock(n) && !ts.isFunctionLike(n.parent)) {
      analyzeBlock(n, sh, inGen);
    }
    const nextSh = ts.isBlock(n) ? extendShadowedScope(n, sh) : sh;
    ts.forEachChild(n, (c) => walk(c, nextSh, inFn, inGen));
  };

  walk(sf, new Set(), false, false);
  return { edits, coveredSpans, diagnostics };
}

/**
 * #8: Pre-await Non-Lexical Lifetime (NLL) drop for async functions (ts:preAwaitDrop).
 *
 * In V8 / workerd / SpiderMonkey, SuspendGenerator preserves every lexical register in an
 * async function's frame across await even when a local variable is provably dead after
 * the await. Dropping dead heap payloads (x = undefined) right before the first await
 * after their last use frees pinned payloads before I/O completes.
 */
function containsAwaitOutsideNestedFn(node: ts.Node): boolean {
  let found = false;
  const visit = (n: ts.Node): void => {
    if (found) return;
    if (ts.isAwaitExpression(n) || (ts.isForOfStatement(n) && Boolean(n.awaitModifier))) {
      found = true;
      return;
    }
    if (
      ts.isFunctionDeclaration(n) ||
      ts.isFunctionExpression(n) ||
      ts.isArrowFunction(n) ||
      ts.isMethodDeclaration(n) ||
      ts.isGetAccessorDeclaration(n) ||
      ts.isSetAccessorDeclaration(n) ||
      ts.isConstructorDeclaration(n)
    ) {
      return;
    }
    ts.forEachChild(n, visit);
  };
  visit(node);
  return found;
}

function isLikelyHeapPayloadInit(expr: ts.Expression): boolean {
  let u = expr;
  while (ts.isParenthesizedExpression(u)) u = u.expression;
  if (
    ts.isStringLiteral(u) ||
    ts.isNoSubstitutionTemplateLiteral(u) ||
    ts.isNumericLiteral(u) ||
    ts.isBigIntLiteral(u) ||
    u.kind === ts.SyntaxKind.TrueKeyword ||
    u.kind === ts.SyntaxKind.FalseKeyword ||
    u.kind === ts.SyntaxKind.NullKeyword ||
    (ts.isIdentifier(u) && u.text === "undefined")
  ) {
    return false;
  }
  return (
    ts.isAwaitExpression(u) ||
    ts.isCallExpression(u) ||
    ts.isNewExpression(u) ||
    ts.isArrayLiteralExpression(u) ||
    ts.isObjectLiteralExpression(u)
  );
}

export function collectPreAwaitDropPlan(
  sf: ts.SourceFile,
  source: string,
  existingCoveredSpans: ReadonlyArray<{ readonly start: number; readonly end: number }>,
): BufferReclaimPlan {
  const edits: TextEdit[] = [];
  const coveredSpans: Array<{ readonly start: number; readonly end: number }> = [];
  const diagnostics: BufferReclaimDiagnostic[] = [];

  const overlapsAny = (start: number, end: number): boolean => {
    for (const s of existingCoveredSpans) {
      if (start < s.end && end > s.start) return true;
    }
    for (const s of coveredSpans) {
      if (start < s.end && end > s.start) return true;
    }
    return false;
  };

  const hasEvalOrWith = (node: ts.Node): boolean => {
    let bad = false;
    const scan = (n: ts.Node): void => {
      if (bad) return;
      if (ts.isWithStatement(n)) { bad = true; return; }
      if (ts.isCallExpression(n) && ts.isIdentifier(n.expression) && n.expression.text === "eval") { bad = true; return; }
      ts.forEachChild(n, scan);
    };
    scan(node);
    return bad;
  };

  const analyzeAsyncBlock = (block: ts.Block): void => {
    if (hasEvalOrWith(block)) return;
    const stmts = block.statements;
    if (stmts.length < 2) return;

    const stmtHasAwait: boolean[] = stmts.map((s) => containsAwaitOutsideNestedFn(s));
    if (!stmtHasAwait.some(Boolean)) return;

    const stmtRefs: Array<Set<string>> = stmts.map((s) => collectReferencedIdentifiers([s]));
    // Audit #9 A9-5: Track any variable written anywhere in the block so we NEVER rewrite
    // a mutated const x -> let x (which would erase JS runtime TypeError: Assignment to constant variable)!
    const mutatedInBlock = new Set<string>();
    const recordWriteTarget = (t: ts.Node): void => {
      if (ts.isParenthesizedExpression(t)) { recordWriteTarget(t.expression); return; }
      if (ts.isIdentifier(t)) { mutatedInBlock.add(t.text); return; }
      if (ts.isObjectLiteralExpression(t)) {
        for (const p of t.properties) {
          if (ts.isShorthandPropertyAssignment(p)) mutatedInBlock.add(p.name.text);
          else if (ts.isPropertyAssignment(p)) recordWriteTarget(p.initializer);
          else if (ts.isSpreadAssignment(p)) recordWriteTarget(p.expression);
        }
      } else if (ts.isArrayLiteralExpression(t)) {
        for (const el of t.elements) {
          if (ts.isSpreadElement(el)) recordWriteTarget(el.expression);
          else if (!ts.isOmittedExpression(el)) recordWriteTarget(el);
        }
      } else if (ts.isBinaryExpression(t) && t.operatorToken.kind === ts.SyntaxKind.EqualsToken) {
        recordWriteTarget(t.left);
      }
    };
    const scanWrites = (n: ts.Node): void => {
      if (ts.isTypeNode(n)) return;
      if (
        ts.isBinaryExpression(n) &&
        n.operatorToken.kind >= ts.SyntaxKind.FirstAssignment &&
        n.operatorToken.kind <= ts.SyntaxKind.LastAssignment
      ) {
        recordWriteTarget(n.left);
      } else if (
        (ts.isPrefixUnaryExpression(n) || ts.isPostfixUnaryExpression(n)) &&
        (n.operator === ts.SyntaxKind.PlusPlusToken || n.operator === ts.SyntaxKind.MinusMinusToken)
      ) {
        recordWriteTarget(n.operand);
      } else if ((ts.isForInStatement(n) || ts.isForOfStatement(n)) && !ts.isVariableDeclarationList(n.initializer)) {
        recordWriteTarget(n.initializer);
      }
      ts.forEachChild(n, scanWrites);
    };
    for (const s of stmts) scanWrites(s);

    const capturedInNestedFn = new Set<string>();
    const scanNested = (n: ts.Node, inNested: boolean): void => {
      if (
        ts.isFunctionDeclaration(n) ||
        ts.isFunctionExpression(n) ||
        ts.isArrowFunction(n) ||
        ts.isMethodDeclaration(n) ||
        ts.isGetAccessorDeclaration(n) ||
        ts.isSetAccessorDeclaration(n) ||
        ts.isConstructorDeclaration(n) ||
        ts.isClassDeclaration(n) ||
        ts.isClassExpression(n)
      ) {
        ts.forEachChild(n, (c) => scanNested(c, true));
        return;
      }
      if (inNested && ts.isIdentifier(n) && isValueIdentifierReference(n)) {
        capturedInNestedFn.add(n.text);
      }
      ts.forEachChild(n, (c) => scanNested(c, inNested));
    };
    for (const s of stmts) scanNested(s, false);

    const dropsBeforeStmt = new Map<number, string[]>();
    const constToLetEdits: TextEdit[] = [];

    for (let i = 0; i < stmts.length - 1; i++) {
      const stmt = stmts[i]!;
      if (!ts.isVariableStatement(stmt)) continue;
      const flags = stmt.declarationList.flags;
      const isConst = (flags & ts.NodeFlags.Const) !== 0;
      const isLet = (flags & ts.NodeFlags.Let) !== 0;
      if (!isConst && !isLet) continue;
      if (stmt.declarationList.declarations.length !== 1) continue;

      const decl = stmt.declarationList.declarations[0]!;
      if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
      const varName = decl.name.text;
      if (varName.startsWith("__ak_") || capturedInNestedFn.has(varName)) continue;
      if (isConst && mutatedInBlock.has(varName)) continue;
      if (!isLikelyHeapPayloadInit(decl.initializer)) continue;
      if (ts.isNewExpression(decl.initializer) && ts.isIdentifier(decl.initializer.expression)) {
        const cn = decl.initializer.expression.text;
        if (cn === "ArrayBuffer" || TYPED_ARRAY_CTORS.has(cn)) continue;
      }

      let lastUseIdx = i;
      for (let j = i + 1; j < stmts.length; j++) {
        if (stmtRefs[j]!.has(varName)) lastUseIdx = j;
      }

      let nextAwaitIdx = -1;
      for (let j = lastUseIdx + 1; j < stmts.length; j++) {
        if (stmtHasAwait[j]) {
          nextAwaitIdx = j;
          break;
        }
      }
      if (nextAwaitIdx === -1) continue;
      const declStart = stmt.getStart(sf);
      const awaitStmt = stmts[nextAwaitIdx]!;
      const awaitStart = awaitStmt.getStart(sf);
      if (overlapsAny(declStart, stmt.getEnd()) || overlapsAny(awaitStart, awaitStart + 1)) continue;

      if (isConst) {
        const kwStart = stmt.declarationList.getStart(sf);
        if (source.slice(kwStart, kwStart + 5) !== "const") continue;
        constToLetEdits.push({ start: kwStart, end: kwStart + 5, replacement: "let" });
        coveredSpans.push({ start: kwStart, end: kwStart + 5 });
      }
      const list = dropsBeforeStmt.get(nextAwaitIdx) ?? [];
      list.push(varName);
      dropsBeforeStmt.set(nextAwaitIdx, list);
    }

    if (dropsBeforeStmt.size === 0) return;

    for (const e of constToLetEdits) edits.push(e);
    for (const [awaitIdx, names] of dropsBeforeStmt) {
      const awaitStmt = stmts[awaitIdx]!;
      const pos = awaitStmt.getStart(sf);
      const dropCode = names.map((n) => `${n} = void 0;`).join(" ") + " ";
      edits.push({ start: pos, end: pos, replacement: dropCode });
      coveredSpans.push({ start: pos, end: pos + 1 });
      diagnostics.push({ kind: "compiled", site: "ts:preAwaitDrop" });
    }
  };

  const walk = (n: ts.Node): void => {
    if (ts.isTypeNode(n)) return;
    if (
      (ts.isFunctionDeclaration(n) ||
        ts.isFunctionExpression(n) ||
        ts.isArrowFunction(n) ||
        ts.isMethodDeclaration(n)) &&
      n.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword) &&
      n.body &&
      ts.isBlock(n.body)
    ) {
      analyzeAsyncBlock(n.body);
    }
    ts.forEachChild(n, walk);
  };

  walk(sf);
  return { edits, coveredSpans, diagnostics };
}
