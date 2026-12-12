/**
 * Fuel-bounded pure AST partial evaluator for @alloykit/ts
 * (inspired by Bun's `src/aot/load/known_evaluations/evaluator.rs`).
 *
 * Safely evaluates calls to closed, pure local functions — including
 * multi-statement helpers, loops, recursive functions, and corecursive
 * `function*` generators (e.g. `[...quicksort([9,3,7,1,8,2,5,4,6])]`) —
 * with guaranteed termination via strict step & recursion-depth budgets
 * and zero `eval` / `new Function`.
 */

import ts from "typescript";
import type { StaticConstValue } from "./const-eval.js";
import { serializeComptimeValue } from "./ir.js";

const MAX_FUEL_STEPS = 4096;
const MAX_CALL_DEPTH = 48;
const MAX_COLLECTION_LEN = 256;
export const MAX_FUEL_OUTPUT_CHARS = 512;

const FUEL_ABORT = Symbol("fuel-abort");

interface ClosureVal {
  readonly __ak_closure: true;
  readonly fn: ts.FunctionLikeDeclarationBase;
  readonly isGenerator: boolean;
  readonly env: EvalEnv;
}

interface IterVal {
  readonly __ak_iter: true;
  readonly items: unknown[];
  cursor: number;
  readonly returnValue: unknown;
}

interface EvalEnv {
  readonly parent: EvalEnv | null;
  readonly vars: Map<string, { value: unknown; isConst: boolean }>;
}

type StmtSignal =
  | { readonly kind: "normal" }
  | { readonly kind: "return"; readonly value: unknown }
  | { readonly kind: "break" }
  | { readonly kind: "continue" };

export interface PureFnTable {
  readonly fns: ReadonlyMap<string, ts.FunctionLikeDeclarationBase>;
  readonly topLevelDeclared: ReadonlySet<string>;
}

function isClosure(v: unknown): v is ClosureVal {
  return typeof v === "object" && v !== null && "__ak_closure" in v;
}

function isIter(v: unknown): v is IterVal {
  return typeof v === "object" && v !== null && "__ak_iter" in v;
}

function isPlainObj(v: unknown): v is Record<string, unknown> {
  if (typeof v !== "object" || v === null || Array.isArray(v) || isClosure(v) || isIter(v)) return false;
  const proto = Object.getPrototypeOf(v);
  return proto === Object.prototype || proto === null;
}

function unwrapExpr(e: ts.Expression): ts.Expression {
  let cur = e;
  while (
    ts.isParenthesizedExpression(cur) ||
    ts.isAsExpression(cur) ||
    ts.isSatisfiesExpression(cur) ||
    ts.isNonNullExpression(cur) ||
    ts.isTypeAssertionExpression(cur)
  ) {
    cur = cur.expression;
  }
  return cur;
}

const PURE_MATH_FNS = new Set([
  "abs", "ceil", "floor", "round", "trunc", "sign", "max", "min",
  "pow", "sqrt", "cbrt", "imul", "clz32", "fround", "hypot",
]);

function isSafePureFunctionBody(fn: ts.FunctionLikeDeclarationBase): boolean {
  if (!fn.body) return false;
  if (ts.canHaveModifiers(fn) && ts.getModifiers(fn)?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return false;
  let safe = true;
  const check = (n: ts.Node): void => {
    if (!safe) return;
    if (
      n.kind === ts.SyntaxKind.ThisKeyword ||
      n.kind === ts.SyntaxKind.SuperKeyword ||
      ts.isAwaitExpression(n) ||
      ts.isNewExpression(n) ||
      ts.isDeleteExpression(n) ||
      ts.isTryStatement(n) ||
      ts.isThrowStatement(n) ||
      ts.isWithStatement(n) ||
      ts.isDebuggerStatement(n) ||
      ts.isClassExpression(n) ||
      ts.isClassDeclaration(n) ||
      ts.isMetaProperty(n)
    ) {
      safe = false;
      return;
    }
    if (ts.isIdentifier(n)) {
      const t = n.text;
      if (t === "arguments" || t === "eval" || t === "globalThis" || t === "window" || t === "process" || t === "console" || t === "Date") {
        safe = false;
        return;
      }
    }
    ts.forEachChild(n, check);
  };
  check(fn.body);
  return safe;
}

/** Collect top-level non-reassigned pure functions & generator functions in a file. */
export function collectFuelPureFunctions(sf: ts.SourceFile): PureFnTable {
  const fns = new Map<string, ts.FunctionLikeDeclarationBase>();
  const declCounts = new Map<string, number>();
  const topLevelDeclared = new Set<string>();

  const recordBinding = (b: ts.BindingName): void => {
    if (ts.isIdentifier(b)) topLevelDeclared.add(b.text);
    else for (const el of b.elements) if (ts.isBindingElement(el)) recordBinding(el.name);
  };

  for (const stmt of sf.statements) {
    if (ts.isFunctionDeclaration(stmt) && stmt.name) {
      topLevelDeclared.add(stmt.name.text);
      if (stmt.body) {
        const name = stmt.name.text;
        declCounts.set(name, (declCounts.get(name) ?? 0) + 1);
        if (isSafePureFunctionBody(stmt)) {
          fns.set(name, stmt);
        }
      }
    } else if (ts.isClassDeclaration(stmt) && stmt.name) {
      topLevelDeclared.add(stmt.name.text);
    } else if (ts.isEnumDeclaration(stmt)) {
      topLevelDeclared.add(stmt.name.text);
    } else if (ts.isImportDeclaration(stmt) && stmt.importClause && !stmt.importClause.isTypeOnly) {
      if (stmt.importClause.name) topLevelDeclared.add(stmt.importClause.name.text);
      const nb = stmt.importClause.namedBindings;
      if (nb && ts.isNamespaceImport(nb)) topLevelDeclared.add(nb.name.text);
      else if (nb && ts.isNamedImports(nb)) {
        for (const el of nb.elements) if (!el.isTypeOnly) topLevelDeclared.add(el.name.text);
      }
    } else if (ts.isVariableStatement(stmt)) {
      const isConst = (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0;
      for (const decl of stmt.declarationList.declarations) {
        recordBinding(decl.name);
        if (!isConst || !ts.isIdentifier(decl.name) || !decl.initializer) continue;
        const name = decl.name.text;
        declCounts.set(name, (declCounts.get(name) ?? 0) + 1);
        const init = unwrapExpr(decl.initializer);
        if ((ts.isArrowFunction(init) || ts.isFunctionExpression(init)) && isSafePureFunctionBody(init)) {
          fns.set(name, init);
        }
      }
    }
  }

  for (const [name, cnt] of declCounts) {
    if (cnt > 1) fns.delete(name);
  }
  return { fns, topLevelDeclared };
}

class FuelEvaluator {
  private fuel = MAX_FUEL_STEPS;
  private depth = 0;
  private readonly rootEnv: EvalEnv;
  private readonly localOwned = new WeakSet<object>();

  constructor(
    private readonly fnTable: PureFnTable,
    constEnv: ReadonlyMap<string, StaticConstValue>,
    private readonly shadowedBuiltins: ReadonlySet<string>,
  ) {
    const vars = new Map<string, { value: unknown; isConst: boolean }>();
    if (!shadowedBuiltins.has("undefined") && !fnTable.topLevelDeclared.has("undefined")) {
      vars.set("undefined", { value: undefined, isConst: true });
    }
    if (!shadowedBuiltins.has("NaN") && !fnTable.topLevelDeclared.has("NaN")) {
      vars.set("NaN", { value: Number.NaN, isConst: true });
    }
    if (!shadowedBuiltins.has("Infinity") && !fnTable.topLevelDeclared.has("Infinity")) {
      vars.set("Infinity", { value: Number.POSITIVE_INFINITY, isConst: true });
    }
    for (const [k, v] of constEnv) {
      vars.set(k, { value: this.cloneStatic(v), isConst: true });
    }
    this.rootEnv = { parent: null, vars };
    for (const [name, fn] of fnTable.fns) {
      const isGen = (ts.isFunctionDeclaration(fn) || ts.isFunctionExpression(fn)) && fn.asteriskToken !== undefined;
      vars.set(name, {
        value: { __ak_closure: true, fn, isGenerator: isGen, env: this.rootEnv } satisfies ClosureVal,
        isConst: true,
      });
    }
  }

  private cloneStatic(v: StaticConstValue): unknown {
    if (v.kind === "prim") return v.value;
    if (v.kind === "arr") {
      return v.items.map((el) => this.cloneStatic(el));
    }
    const out: Record<string, unknown> = Object.create(null) as Record<string, unknown>;
    for (const [k, val] of v.props) {
      if (k === "__proto__") this.abort();
      out[k] = this.cloneStatic(val);
    }
    return out;
  }

  private drainIterable(val: unknown): { readonly items: unknown[]; readonly returnValue: unknown } {
    if (isIter(val)) {
      const rest = val.items.slice(val.cursor);
      val.cursor = val.items.length;
      return { items: rest, returnValue: val.returnValue };
    }
    if (Array.isArray(val)) return { items: val, returnValue: undefined };
    if (typeof val === "string") return { items: [...val], returnValue: undefined };
    this.abort();
  }

  private tick(cost = 1): void {
    this.fuel -= cost;
    if (this.fuel <= 0) this.abort();
  }

  private abort(): never {
    throw FUEL_ABORT;
  }

  private lookup(env: EvalEnv, name: string): { value: unknown; isConst: boolean } | null {
    let cur: EvalEnv | null = env;
    while (cur) {
      const slot = cur.vars.get(name);
      if (slot !== undefined) return slot;
      cur = cur.parent;
    }
    return null;
  }

  private bindPattern(pat: ts.BindingName, value: unknown, env: EvalEnv, isConst: boolean): void {
    this.tick();
    if (ts.isIdentifier(pat)) {
      env.vars.set(pat.text, { value, isConst });
      return;
    }
    if (ts.isArrayBindingPattern(pat)) {
      const { items } = this.drainIterable(value);
      for (let i = 0; i < pat.elements.length; i++) {
        const el = pat.elements[i]!;
        if (ts.isOmittedExpression(el)) continue;
        if (el.dotDotDotToken) {
          const rest = items.slice(i);
          this.localOwned.add(rest);
          this.bindPattern(el.name, rest, env, isConst);
        } else {
          let v = items[i];
          if (v === undefined && el.initializer) {
            v = this.evalExpr(el.initializer, env, null);
          }
          this.bindPattern(el.name, v, env, isConst);
        }
      }
      return;
    }
    if (ts.isObjectBindingPattern(pat)) {
      if (!isPlainObj(value)) this.abort();
      const usedKeys = new Set<string>();
      for (const el of pat.elements) {
        if (el.dotDotDotToken) {
          const rest: Record<string, unknown> = Object.create(null) as Record<string, unknown>;
          for (const k of Object.keys(value)) {
            if (!usedKeys.has(k)) rest[k] = value[k];
          }
          this.localOwned.add(rest);
          this.bindPattern(el.name, rest, env, isConst);
        } else {
          let key: string;
          if (!el.propertyName) {
            if (!ts.isIdentifier(el.name)) this.abort();
            key = el.name.text;
          } else if (ts.isIdentifier(el.propertyName) || ts.isStringLiteral(el.propertyName) || ts.isNumericLiteral(el.propertyName)) {
            key = el.propertyName.text;
          } else {
            this.abort();
          }
          if (key === "__proto__") this.abort();
          usedKeys.add(key);
          let v = value[key];
          if (v === undefined && el.initializer) {
            v = this.evalExpr(el.initializer, env, null);
          }
          this.bindPattern(el.name, v, env, isConst);
        }
      }
      return;
    }
    this.abort();
  }

  public callClosure(closure: ClosureVal, args: unknown[]): unknown {
    this.tick(2);
    if (this.depth >= MAX_CALL_DEPTH) this.abort();
    this.depth++;
    try {
      const fn = closure.fn;
      const callEnv: EvalEnv = { parent: closure.env, vars: new Map() };
      for (let i = 0; i < fn.parameters.length; i++) {
        const p = fn.parameters[i]!;
        if (p.dotDotDotToken) {
          const rest = args.slice(i);
          this.localOwned.add(rest);
          this.bindPattern(p.name, rest, callEnv, false);
        } else {
          let v = args[i];
          if (v === undefined && p.initializer) {
            v = this.evalExpr(p.initializer, callEnv, null);
          }
          this.bindPattern(p.name, v, callEnv, false);
        }
      }

      if (closure.isGenerator) {
        if (!fn.body || !ts.isBlock(fn.body)) this.abort();
        const yielded: unknown[] = [];
        this.localOwned.add(yielded);
        const sig = this.evalBlock(fn.body, callEnv, yielded);
        const returnValue = sig.kind === "return" ? sig.value : undefined;
        return { __ak_iter: true, items: yielded, cursor: 0, returnValue } satisfies IterVal;
      }

      if (!fn.body) this.abort();
      if (!ts.isBlock(fn.body)) {
        return this.evalExpr(fn.body, callEnv, null);
      }
      const sig = this.evalBlock(fn.body, callEnv, null);
      return sig.kind === "return" ? sig.value : undefined;
    } finally {
      this.depth--;
    }
  }

  private evalBlock(block: ts.Block, parentEnv: EvalEnv, yielded: unknown[] | null): StmtSignal {
    const env: EvalEnv = { parent: parentEnv, vars: new Map() };
    for (const stmt of block.statements) {
      const sig = this.evalStmt(stmt, env, yielded);
      if (sig.kind !== "normal") return sig;
    }
    return { kind: "normal" };
  }

  private evalStmt(stmt: ts.Statement, env: EvalEnv, yielded: unknown[] | null): StmtSignal {
    this.tick();
    if (ts.isBlock(stmt)) {
      return this.evalBlock(stmt, env, yielded);
    }
    if (ts.isEmptyStatement(stmt)) {
      return { kind: "normal" };
    }
    if (ts.isVariableStatement(stmt)) {
      const isConst = (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0;
      const isLet = (stmt.declarationList.flags & ts.NodeFlags.Let) !== 0;
      if (!isConst && !isLet) this.abort();
      for (const decl of stmt.declarationList.declarations) {
        const val = decl.initializer ? this.evalExpr(decl.initializer, env, yielded) : undefined;
        this.bindPattern(decl.name, val, env, isConst);
      }
      return { kind: "normal" };
    }
    if (ts.isExpressionStatement(stmt)) {
      this.evalExpr(stmt.expression, env, yielded);
      return { kind: "normal" };
    }
    if (ts.isReturnStatement(stmt)) {
      const value = stmt.expression ? this.evalExpr(stmt.expression, env, yielded) : undefined;
      return { kind: "return", value };
    }
    if (ts.isIfStatement(stmt)) {
      const cond = this.evalExpr(stmt.expression, env, yielded);
      if (cond) return this.evalStmt(stmt.thenStatement, env, yielded);
      if (stmt.elseStatement) return this.evalStmt(stmt.elseStatement, env, yielded);
      return { kind: "normal" };
    }
    if (ts.isBreakStatement(stmt) && !stmt.label) {
      return { kind: "break" };
    }
    if (ts.isContinueStatement(stmt) && !stmt.label) {
      return { kind: "continue" };
    }
    if (ts.isWhileStatement(stmt)) {
      while (true) {
        this.tick();
        if (!this.evalExpr(stmt.expression, env, yielded)) break;
        const sig = this.evalStmt(stmt.statement, env, yielded);
        if (sig.kind === "return") return sig;
        if (sig.kind === "break") break;
      }
      return { kind: "normal" };
    }
    if (ts.isForStatement(stmt)) {
      let curEnv: EvalEnv = { parent: env, vars: new Map() };
      let isLetInit = false;
      if (stmt.initializer) {
        if (ts.isVariableDeclarationList(stmt.initializer)) {
          const isConst = (stmt.initializer.flags & ts.NodeFlags.Const) !== 0;
          const isLet = (stmt.initializer.flags & ts.NodeFlags.Let) !== 0;
          if (!isConst && !isLet) this.abort();
          isLetInit = isLet;
          for (const d of stmt.initializer.declarations) {
            const v = d.initializer ? this.evalExpr(d.initializer, curEnv, yielded) : undefined;
            this.bindPattern(d.name, v, curEnv, isConst);
          }
        } else {
          this.evalExpr(stmt.initializer, curEnv, yielded);
        }
      }
      const clonePerIter = (prev: EvalEnv): EvalEnv => {
        const nextVars = new Map<string, { value: unknown; isConst: boolean }>();
        for (const [k, slot] of prev.vars) {
          nextVars.set(k, { value: slot.value, isConst: slot.isConst });
        }
        return { parent: env, vars: nextVars };
      };
      if (isLetInit) curEnv = clonePerIter(curEnv);
      while (true) {
        this.tick();
        if (stmt.condition && !this.evalExpr(stmt.condition, curEnv, yielded)) break;
        const sig = this.evalStmt(stmt.statement, curEnv, yielded);
        if (sig.kind === "return") return sig;
        if (sig.kind === "break") break;
        if (isLetInit) curEnv = clonePerIter(curEnv);
        if (stmt.incrementor) this.evalExpr(stmt.incrementor, curEnv, yielded);
      }
      return { kind: "normal" };
    }
    if (ts.isForOfStatement(stmt) && !stmt.awaitModifier) {
      const iterVal = this.evalExpr(stmt.expression, env, yielded);
      const { items } = this.drainIterable(iterVal);
      for (const item of items) {
        this.tick();
        const iterEnv: EvalEnv = { parent: env, vars: new Map() };
        if (ts.isVariableDeclarationList(stmt.initializer) && stmt.initializer.declarations.length === 1) {
          const d = stmt.initializer.declarations[0]!;
          const isConst = (stmt.initializer.flags & ts.NodeFlags.Const) !== 0;
          this.bindPattern(d.name, item, iterEnv, isConst);
        } else {
          this.abort();
        }
        const sig = this.evalStmt(stmt.statement, iterEnv, yielded);
        if (sig.kind === "return") return sig;
        if (sig.kind === "break") break;
      }
      return { kind: "normal" };
    }
    this.abort();
  }

  public evalExpr(raw: ts.Expression, env: EvalEnv, yielded: unknown[] | null): unknown {
    this.tick();
    const expr = unwrapExpr(raw);

    if (ts.isNumericLiteral(expr)) return Number(expr.text);
    if (ts.isStringLiteral(expr) || ts.isNoSubstitutionTemplateLiteral(expr)) return expr.text;
    if (expr.kind === ts.SyntaxKind.TrueKeyword) return true;
    if (expr.kind === ts.SyntaxKind.FalseKeyword) return false;
    if (expr.kind === ts.SyntaxKind.NullKeyword) return null;

    if (ts.isIdentifier(expr)) {
      const slot = this.lookup(env, expr.text);
      if (!slot) this.abort();
      return slot.value;
    }

    if (ts.isTemplateExpression(expr)) {
      let out = expr.head.text;
      for (const span of expr.templateSpans) {
        const v = this.evalExpr(span.expression, env, yielded);
        if (typeof v !== "string" && typeof v !== "number" && typeof v !== "boolean" && v !== null && v !== undefined) {
          this.abort();
        }
        out += String(v) + span.literal.text;
      }
      return out;
    }

    if (ts.isArrayLiteralExpression(expr)) {
      const arr: unknown[] = [];
      for (const el of expr.elements) {
        if (ts.isOmittedExpression(el)) this.abort();
        if (ts.isSpreadElement(el)) {
          const spreadVal = this.evalExpr(el.expression, env, yielded);
          const { items } = this.drainIterable(spreadVal);
          if (arr.length + items.length > MAX_COLLECTION_LEN) this.abort();
          this.tick(items.length);
          for (const it of items) arr.push(it);
        } else {
          if (arr.length >= MAX_COLLECTION_LEN) this.abort();
          arr.push(this.evalExpr(el, env, yielded));
        }
      }
      this.localOwned.add(arr);
      return arr;
    }

    if (ts.isObjectLiteralExpression(expr)) {
      const obj: Record<string, unknown> = Object.create(null) as Record<string, unknown>;
      for (const prop of expr.properties) {
        if (ts.isPropertyAssignment(prop)) {
          let k: string;
          if (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name) || ts.isNumericLiteral(prop.name)) {
            k = prop.name.text;
          } else if (ts.isComputedPropertyName(prop.name)) {
            const kv = this.evalExpr(prop.name.expression, env, yielded);
            if (typeof kv !== "string" && typeof kv !== "number") this.abort();
            k = String(kv);
          } else {
            this.abort();
          }
          if (k === "__proto__") this.abort();
          obj[k] = this.evalExpr(prop.initializer, env, yielded);
        } else if (ts.isShorthandPropertyAssignment(prop)) {
          const slot = this.lookup(env, prop.name.text);
          if (!slot) this.abort();
          obj[prop.name.text] = slot.value;
        } else if (ts.isSpreadAssignment(prop)) {
          const sv = this.evalExpr(prop.expression, env, yielded);
          if (!isPlainObj(sv)) this.abort();
          for (const k of Object.keys(sv)) {
            if (k === "__proto__") this.abort();
            obj[k] = sv[k];
          }
        } else {
          this.abort();
        }
      }
      this.localOwned.add(obj);
      return obj;
    }

    if (ts.isArrowFunction(expr) || ts.isFunctionExpression(expr)) {
      if (!isSafePureFunctionBody(expr)) this.abort();
      const isGen = ts.isFunctionExpression(expr) && expr.asteriskToken !== undefined;
      return { __ak_closure: true, fn: expr, isGenerator: isGen, env } satisfies ClosureVal;
    }

    if (ts.isYieldExpression(expr)) {
      if (!yielded) this.abort();
      if (expr.asteriskToken) {
        if (!expr.expression) this.abort();
        const sub = this.evalExpr(expr.expression, env, yielded);
        const { items, returnValue } = this.drainIterable(sub);
        if (yielded.length + items.length > MAX_COLLECTION_LEN) this.abort();
        this.tick(items.length);
        for (const it of items) yielded.push(it);
        return returnValue;
      } else {
        if (yielded.length >= MAX_COLLECTION_LEN) this.abort();
        const v = expr.expression ? this.evalExpr(expr.expression, env, yielded) : undefined;
        yielded.push(v);
        return undefined;
      }
    }

    if (ts.isConditionalExpression(expr)) {
      const c = this.evalExpr(expr.condition, env, yielded);
      return c ? this.evalExpr(expr.whenTrue, env, yielded) : this.evalExpr(expr.whenFalse, env, yielded);
    }

    if (ts.isPrefixUnaryExpression(expr)) {
      if (expr.operator === ts.SyntaxKind.PlusPlusToken || expr.operator === ts.SyntaxKind.MinusMinusToken) {
        return this.evalUpdate(expr.operand, expr.operator === ts.SyntaxKind.PlusPlusToken ? 1 : -1, true, env);
      }
      const v = this.evalExpr(expr.operand, env, yielded);
      switch (expr.operator) {
        case ts.SyntaxKind.ExclamationToken: return !v;
        case ts.SyntaxKind.MinusToken: return -(v as number);
        case ts.SyntaxKind.PlusToken: return +(v as number);
        case ts.SyntaxKind.TildeToken: return ~(v as number);
        default: this.abort();
      }
    }

    if (ts.isPostfixUnaryExpression(expr)) {
      return this.evalUpdate(expr.operand, expr.operator === ts.SyntaxKind.PlusPlusToken ? 1 : -1, false, env);
    }

    if (ts.isTypeOfExpression(expr)) {
      const v = this.evalExpr(expr.expression, env, yielded);
      if (isClosure(v)) return "function";
      return typeof v;
    }

    if (ts.isBinaryExpression(expr)) {
      const op = expr.operatorToken.kind;
      // Short-circuit logical ops
      if (op === ts.SyntaxKind.AmpersandAmpersandToken) {
        const l = this.evalExpr(expr.left, env, yielded);
        return l ? this.evalExpr(expr.right, env, yielded) : l;
      }
      if (op === ts.SyntaxKind.BarBarToken) {
        const l = this.evalExpr(expr.left, env, yielded);
        return l ? l : this.evalExpr(expr.right, env, yielded);
      }
      if (op === ts.SyntaxKind.QuestionQuestionToken) {
        const l = this.evalExpr(expr.left, env, yielded);
        return l !== null && l !== undefined ? l : this.evalExpr(expr.right, env, yielded);
      }
      // Assignment to local mutable variable
      if (
        op === ts.SyntaxKind.EqualsToken ||
        op === ts.SyntaxKind.PlusEqualsToken ||
        op === ts.SyntaxKind.MinusEqualsToken ||
        op === ts.SyntaxKind.AsteriskEqualsToken
      ) {
        if (!ts.isIdentifier(expr.left)) this.abort();
        const slot = this.lookup(env, expr.left.text);
        if (!slot || slot.isConst) this.abort();
        const rhs = this.evalExpr(expr.right, env, yielded);
        if (op === ts.SyntaxKind.EqualsToken) slot.value = rhs;
        else if (op === ts.SyntaxKind.PlusEqualsToken) slot.value = (slot.value as number) + (rhs as number);
        else if (op === ts.SyntaxKind.MinusEqualsToken) slot.value = (slot.value as number) - (rhs as number);
        else slot.value = (slot.value as number) * (rhs as number);
        return slot.value;
      }

      const l = this.evalExpr(expr.left, env, yielded);
      const r = this.evalExpr(expr.right, env, yielded);
      switch (op) {
        case ts.SyntaxKind.PlusToken:
          if ((typeof l === "string" || typeof l === "number") && (typeof r === "string" || typeof r === "number")) {
            return (l as number) + (r as number);
          }
          this.abort();
        case ts.SyntaxKind.MinusToken: return (l as number) - (r as number);
        case ts.SyntaxKind.AsteriskToken: return (l as number) * (r as number);
        case ts.SyntaxKind.SlashToken: return (l as number) / (r as number);
        case ts.SyntaxKind.PercentToken: return (l as number) % (r as number);
        case ts.SyntaxKind.AsteriskAsteriskToken: return (l as number) ** (r as number);
        case ts.SyntaxKind.LessThanToken: return (l as number) < (r as number);
        case ts.SyntaxKind.LessThanEqualsToken: return (l as number) <= (r as number);
        case ts.SyntaxKind.GreaterThanToken: return (l as number) > (r as number);
        case ts.SyntaxKind.GreaterThanEqualsToken: return (l as number) >= (r as number);
        case ts.SyntaxKind.EqualsEqualsEqualsToken: return l === r;
        case ts.SyntaxKind.ExclamationEqualsEqualsToken: return l !== r;
        case ts.SyntaxKind.EqualsEqualsToken: return l == r;
        case ts.SyntaxKind.ExclamationEqualsToken: return l != r;
        case ts.SyntaxKind.AmpersandToken: return (l as number) & (r as number);
        case ts.SyntaxKind.BarToken: return (l as number) | (r as number);
        case ts.SyntaxKind.CaretToken: return (l as number) ^ (r as number);
        case ts.SyntaxKind.LessThanLessThanToken: return (l as number) << (r as number);
        case ts.SyntaxKind.GreaterThanGreaterThanToken: return (l as number) >> (r as number);
        case ts.SyntaxKind.GreaterThanGreaterThanGreaterThanToken: return (l as number) >>> (r as number);
        default: this.abort();
      }
    }

    if (ts.isPropertyAccessExpression(expr)) {
      if (expr.questionDotToken) {
        const base = this.evalExpr(expr.expression, env, yielded);
        if (base === null || base === undefined) return undefined;
        return this.readProp(base, expr.name.text);
      }
      const base = this.evalExpr(expr.expression, env, yielded);
      return this.readProp(base, expr.name.text);
    }

    if (ts.isElementAccessExpression(expr)) {
      const base = this.evalExpr(expr.expression, env, yielded);
      if (expr.questionDotToken && (base === null || base === undefined)) return undefined;
      const idx = this.evalExpr(expr.argumentExpression, env, yielded);
      if (Array.isArray(base) && typeof idx === "number") return base[idx];
      if (typeof base === "string" && typeof idx === "number") return base[idx];
      if (isPlainObj(base) && (typeof idx === "string" || typeof idx === "number")) {
        const k = String(idx);
        if (k === "__proto__") this.abort();
        if (!Object.prototype.hasOwnProperty.call(base, k) && k in Object.prototype) this.abort();
        return base[k];
      }
      this.abort();
    }

    if (ts.isCallExpression(expr)) {
      return this.evalCall(expr, env, yielded);
    }

    this.abort();
  }

  private evalUpdate(target: ts.Expression, delta: 1 | -1, prefix: boolean, env: EvalEnv): number {
    if (!ts.isIdentifier(target)) this.abort();
    const slot = this.lookup(env, target.text);
    if (!slot || slot.isConst || typeof slot.value !== "number") this.abort();
    const prev = slot.value;
    const next = prev + delta;
    slot.value = next;
    return prefix ? next : prev;
  }

  private readProp(base: unknown, name: string): unknown {
    if (name === "__proto__" || name === "constructor" || name === "prototype") this.abort();
    if (Array.isArray(base)) {
      if (name === "length") return base.length;
      this.abort();
    }
    if (typeof base === "string") {
      if (name === "length") return base.length;
      this.abort();
    }
    if (isPlainObj(base)) {
      if (!Object.prototype.hasOwnProperty.call(base, name) && name in Object.prototype) this.abort();
      return Object.prototype.hasOwnProperty.call(base, name) ? base[name] : undefined;
    }
    this.abort();
  }

  private evalCall(expr: ts.CallExpression, env: EvalEnv, yielded: unknown[] | null): unknown {
    const callee = unwrapExpr(expr.expression);

    // Static global builtins: Math.*, Number.*, Array.from, Object.keys/values/entries/fromEntries
    if (ts.isPropertyAccessExpression(callee) && ts.isIdentifier(callee.expression)) {
      const ns = callee.expression.text;
      const m = callee.name.text;
      if (!this.lookup(env, ns)) {
        if (this.shadowedBuiltins.has(ns) || this.fnTable.topLevelDeclared.has(ns)) this.abort();
        const args = this.evalArgs(expr.arguments, env, yielded);
        if (ns === "Math" && PURE_MATH_FNS.has(m)) {
          const fn = Reflect.get(Math, m);
          if (typeof fn === "function") return Reflect.apply(fn, Math, args);
        }
        if (ns === "Array" && m === "from" && args.length === 1) {
          const { items } = this.drainIterable(args[0]);
          if (items.length > MAX_COLLECTION_LEN) this.abort();
          const copy = items.slice();
          this.localOwned.add(copy);
          return copy;
        }
        if (ns === "Object" && args.length === 1) {
          const arg = args[0];
          if (m === "keys" && isPlainObj(arg)) { const r = Object.keys(arg); this.localOwned.add(r); return r; }
          if (m === "values" && isPlainObj(arg)) { const r = Object.values(arg); this.localOwned.add(r); return r; }
          if (m === "entries" && isPlainObj(arg)) {
            const r = Object.entries(arg).map(([k, v]) => [k, v]);
            this.localOwned.add(r);
            return r;
          }
          if (m === "fromEntries" && Array.isArray(arg)) {
            const out: Record<string, unknown> = Object.create(null) as Record<string, unknown>;
            for (const pair of arg) {
              if (!Array.isArray(pair) || pair.length < 2) this.abort();
              const k = String(pair[0]);
              if (k === "__proto__") this.abort();
              out[k] = pair[1];
            }
            this.localOwned.add(out);
            return out;
          }
        }
        this.abort();
      }
    }

    // Method calls on evaluated receiver (Array / Iterator / String)
    if (ts.isPropertyAccessExpression(callee)) {
      const recv = this.evalExpr(callee.expression, env, yielded);
      const m = callee.name.text;
      const args = this.evalArgs(expr.arguments, env, yielded);

      if (isIter(recv)) {
        if (m === "take" && args.length === 1 && typeof args[0] === "number" && args[0] >= 0) {
          const n = Math.trunc(args[0]);
          const slice = recv.items.slice(recv.cursor, recv.cursor + n);
          recv.cursor = Math.min(recv.items.length, recv.cursor + n);
          return { __ak_iter: true, items: slice, cursor: 0, returnValue: undefined } satisfies IterVal;
        }
        if (m === "drop" && args.length === 1 && typeof args[0] === "number" && args[0] >= 0) {
          const n = Math.trunc(args[0]);
          recv.cursor = Math.min(recv.items.length, recv.cursor + n);
          return { __ak_iter: true, items: recv.items.slice(recv.cursor), cursor: 0, returnValue: recv.returnValue } satisfies IterVal;
        }
        if (m === "toArray" && args.length === 0) {
          const { items } = this.drainIterable(recv);
          const copy = items.slice();
          this.localOwned.add(copy);
          return copy;
        }
        this.abort();
      }

      if (Array.isArray(recv)) {
        return this.evalArrayMethod(recv, m, args);
      }

      if (typeof recv === "string") {
        return this.evalStringMethod(recv, m, args);
      }

      this.abort();
    }

    // Direct closure/function call
    const fnVal = this.evalExpr(callee, env, yielded);
    if (!isClosure(fnVal)) this.abort();
    const args = this.evalArgs(expr.arguments, env, yielded);
    return this.callClosure(fnVal, args);
  }

  private evalArgs(argNodes: ts.NodeArray<ts.Expression>, env: EvalEnv, yielded: unknown[] | null): unknown[] {
    const out: unknown[] = [];
    for (const a of argNodes) {
      if (ts.isSpreadElement(a)) {
        const sv = this.evalExpr(a.expression, env, yielded);
        const { items } = this.drainIterable(sv);
        for (const it of items) out.push(it);
      } else {
        out.push(this.evalExpr(a, env, yielded));
      }
    }
    return out;
  }

  private evalArrayMethod(arr: unknown[], m: string, args: unknown[]): unknown {
    this.tick(arr.length + 1);
    switch (m) {
      case "filter": {
        const cb = args[0];
        if (!isClosure(cb)) this.abort();
        const out: unknown[] = [];
        for (let i = 0; i < arr.length; i++) {
          if (this.callClosure(cb, [arr[i], i, arr])) out.push(arr[i]);
        }
        this.localOwned.add(out);
        return out;
      }
      case "map": {
        const cb = args[0];
        if (!isClosure(cb)) this.abort();
        const out: unknown[] = [];
        for (let i = 0; i < arr.length; i++) {
          out.push(this.callClosure(cb, [arr[i], i, arr]));
        }
        this.localOwned.add(out);
        return out;
      }
      case "reduce": {
        const cb = args[0];
        if (!isClosure(cb)) this.abort();
        let start = 0;
        let acc: unknown;
        if (args.length >= 2) {
          acc = args[1];
        } else {
          if (arr.length === 0) this.abort();
          acc = arr[0];
          start = 1;
        }
        for (let i = start; i < arr.length; i++) {
          acc = this.callClosure(cb, [acc, arr[i], i, arr]);
        }
        return acc;
      }
      case "slice": {
        const out = arr.slice(args[0] as number | undefined, args[1] as number | undefined);
        this.localOwned.add(out);
        return out;
      }
      case "concat": {
        const out = arr.slice();
        for (const a of args) {
          if (Array.isArray(a)) {
            if (out.length + a.length > MAX_COLLECTION_LEN) this.abort();
            for (const x of a) out.push(x);
          } else {
            if (out.length >= MAX_COLLECTION_LEN) this.abort();
            out.push(a);
          }
        }
        this.localOwned.add(out);
        return out;
      }
      case "join": {
        const sep = args[0] === undefined ? "," : String(args[0]);
        return arr.map((x) => (x === null || x === undefined ? "" : String(x))).join(sep);
      }
      case "includes": {
        if (args.length > 2) this.abort();
        if (args.length === 2 && args[1] !== undefined && typeof args[1] !== "number") this.abort();
        return args.length >= 2 ? arr.includes(args[0], args[1] as number | undefined) : arr.includes(args[0]);
      }
      case "indexOf": {
        if (args.length > 2) this.abort();
        if (args.length === 2 && args[1] !== undefined && typeof args[1] !== "number") this.abort();
        return args.length >= 2 ? arr.indexOf(args[0], args[1] as number | undefined) : arr.indexOf(args[0]);
      }
      case "push": {
        if (!this.localOwned.has(arr)) this.abort();
        if (arr.length + args.length > MAX_COLLECTION_LEN) this.abort();
        for (const a of args) arr.push(a);
        return arr.length;
      }
      default:
        this.abort();
    }
  }

  private evalStringMethod(s: string, m: string, args: unknown[]): unknown {
    this.tick();
    switch (m) {
      case "toLowerCase": return s.toLowerCase();
      case "toUpperCase": return s.toUpperCase();
      case "trim": return s.trim();
      case "slice": return s.slice(args[0] as number | undefined, args[1] as number | undefined);
      case "startsWith": {
        if (typeof args[0] !== "string" || args.length > 2) this.abort();
        if (args.length === 2 && args[1] !== undefined && typeof args[1] !== "number") this.abort();
        return args.length >= 2 ? s.startsWith(args[0], args[1] as number | undefined) : s.startsWith(args[0]);
      }
      case "endsWith": {
        if (typeof args[0] !== "string" || args.length > 2) this.abort();
        if (args.length === 2 && args[1] !== undefined && typeof args[1] !== "number") this.abort();
        return args.length >= 2 ? s.endsWith(args[0], args[1] as number | undefined) : s.endsWith(args[0]);
      }
      case "includes": {
        if (typeof args[0] !== "string" || args.length > 2) this.abort();
        if (args.length === 2 && args[1] !== undefined && typeof args[1] !== "number") this.abort();
        return args.length >= 2 ? s.includes(args[0], args[1] as number | undefined) : s.includes(args[0]);
      }
      case "split": {
        if (typeof args[0] !== "string" || args.length > 2) this.abort();
        if (args.length === 2 && args[1] !== undefined && typeof args[1] !== "number") this.abort();
        const out = args.length >= 2 ? s.split(args[0], args[1] as number | undefined) : s.split(args[0]);
        if (out.length > MAX_COLLECTION_LEN) this.abort();
        this.localOwned.add(out);
        return out;
      }
      default:
        this.abort();
    }
  }
}

/**
 * Attempt fuel-bounded pure evaluation of an expression invoking a closed local
 * pure function or generator (e.g. `fib(10)`, `[...quicksort([9,3,7,1])]`,
 * `quicksort([9,3,7,1]).take(3).toArray()`).
 *
 * Returns a serialized JS literal string if evaluation succeeds within fuel and
 * size limits, or `null` to fall back untouched.
 */
export function tryFuelEvaluateExpr(
  expr: ts.Expression,
  fnTable: PureFnTable,
  topConstEnv: ReadonlyMap<string, StaticConstValue>,
  localConstEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): { readonly literal: string; readonly fnName: string } | null {
  if (fnTable.fns.size === 0) return null;

  // Quick syntactic trigger check: must directly invoke a known pure function
  const u = unwrapExpr(expr);
  let targetFnName: string | null = null;
  if (ts.isCallExpression(u) && ts.isIdentifier(u.expression)) {
    targetFnName = u.expression.text;
  } else if (
    ts.isArrayLiteralExpression(u) &&
    u.elements.length === 1 &&
    ts.isSpreadElement(u.elements[0]!) &&
    ts.isCallExpression(unwrapExpr(u.elements[0]!.expression))
  ) {
    const inner = unwrapExpr(u.elements[0]!.expression) as ts.CallExpression;
    if (ts.isIdentifier(inner.expression)) targetFnName = inner.expression.text;
  } else if (
    ts.isCallExpression(u) &&
    ts.isPropertyAccessExpression(u.expression) &&
    u.expression.name.text === "toArray"
  ) {
    // e.g. quicksort([9,3,7,1]).take(3).toArray()
    let cur: ts.Expression = unwrapExpr(u.expression.expression);
    while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
      cur = unwrapExpr(cur.expression.expression);
    }
    if (ts.isCallExpression(cur) && ts.isIdentifier(cur.expression)) {
      targetFnName = cur.expression.text;
    }
  }

  if (!targetFnName || shadowed.has(targetFnName) || !fnTable.fns.has(targetFnName)) {
    return null;
  }

  try {
    const ev = new FuelEvaluator(fnTable, topConstEnv, shadowed);
    const callSiteVars = new Map<string, { value: unknown; isConst: boolean }>();
    for (const [k, v] of localConstEnv) {
      if (topConstEnv.get(k) !== v) {
        callSiteVars.set(k, { value: ev["cloneStatic"](v), isConst: true });
      }
    }
    const callSiteEnv: EvalEnv = callSiteVars.size > 0 ? { parent: ev["rootEnv"], vars: callSiteVars } : ev["rootEnv"];
    const val = ev.evalExpr(u, callSiteEnv, null);
    if (isClosure(val) || isIter(val)) return null;
    // Normalize null-prototype plain objects to regular plain objects for serializer
    const normalized = normalizeForSerialize(val);
    if (normalized === FUEL_ABORT) return null;
    const serialized = serializeComptimeValue(normalized);
    if (serialized.length > MAX_FUEL_OUTPUT_CHARS) return null;
    return { literal: serialized, fnName: targetFnName };
  } catch {
    return null;
  }
}

function normalizeForSerialize(v: unknown, depth = 0): unknown {
  if (depth > 16) return FUEL_ABORT;
  if (v === null || typeof v === "string" || typeof v === "number" || typeof v === "boolean" || v === undefined) {
    return v;
  }
  if (Array.isArray(v)) {
    const out: unknown[] = [];
    for (const el of v) {
      const n = normalizeForSerialize(el, depth + 1);
      if (n === FUEL_ABORT) return FUEL_ABORT;
      out.push(n);
    }
    return out;
  }
  if (isPlainObj(v)) {
    const out: Record<string, unknown> = {};
    for (const k of Object.keys(v)) {
      if (k === "__proto__") return FUEL_ABORT;
      const n = normalizeForSerialize(v[k], depth + 1);
      if (n === FUEL_ABORT) return FUEL_ABORT;
      out[k] = n;
    }
    return out;
  }
  return FUEL_ABORT;
}
