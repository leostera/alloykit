/**
 * General-purpose TypeScript bundle-time optimizer (@alloykit/ts).
 *
 * Runs by default across ANY TypeScript module (zero config, zero `eval`,
 * bounded fixpoint up to 3 passes) with strict soundness:
 *   1. `comptime(() => expr)` staging (evaluates closed pure thunk at build time, inlines literal, prunes dead helpers/imports)
 *   2. Extended array & container pipeline deforestation:
 *      - `.map/.filter/.flatMap` -> collect / `.reduce` / `.some` / `.every` / `.find` / `.findIndex` / `.join`
 *      - `new Set(xs.filter/map(...))`, `new Map(xs.filter/map(x => [k, v]))`, `Object.fromEntries(xs.filter/map(x => [k, v]))`
 *        (with full `[k, v]` pair scalarization!)
 *      - `for (const x of xs.filter(...).map(...)) { ... }` loop fusion
 *      - Guarded by `Array.isArray` (custom `.map()` classes safe) + zero-cost sparse-hole check
 *   3. Immutable `const` lattice (mutation & escape-analyzed):
 *      - Property/index folding, template-literal folding, static arithmetic/boolean folding
 *      - Dead `if` / ternary branch elimination (guarded against `var`/function hoisting)
 *      - Monomorphic object-spread scalarization (`{ ...STATIC_DEFAULTS, port: 8080 }`)
 *   4. Static membership & allocation hoisting:
 *      - `["a", "b", "c"].includes(x)` / `STATIC_ARR.includes(x)` / `new Set(["a", "b"]).has(x)`
 *        -> unrolled `===` (<= 8 items) or hoisted module-level `Set.has` (> 8 items)
 *      - `new RegExp("lit", "i")` -> static RegExp literal (validated at compile time)
 *      - `Object.keys/values/entries({ ... })` -> static literal array
 *   5. Pure small-function partial evaluation / inlining (strict CBV single-eval guard)
 *      + pure curried factory specialization
 */

import { readFileSync, statSync } from "node:fs";
import ts from "typescript";
import {
  applyTextEdits,
  composeSourceMaps,
  evaluateExpressionSlice,
  extendShadowedScope,
  generateSourceMapFromEdits,
  generateSourceMapFromStrings,
  getSharedSourceFile,
  isExportedStatement,
  isValueIdentifierReference,
  pruneDeadCode,
  resolveTargetProfile,
  type AlloyKitAdapter,
  type AlloyKitTargetInput,
  type OptimizePreset,
  type SourceMapV3,
  type TextEdit,
} from "@alloykit/core";
import {
  collectUncurryPlan,
  isHoistableNewTextEncoder,
  tryEliminateSelfTailCall,
  tryFlattenReturnIife,
} from "./flambda-rescript.js";
import {
  collectMutatedIdentifiers,
  collectOptionBagUnboxPlan,
  extractConditionFacts,
  getPresetBudgets,
  tryFlowNarrowExpr,
  type FlowEnv,
  type FlowFact,
  type PresetBudgets,
} from "./flambda-phase2.js";
import {
  AlloyTsUnsupportedError,
  emitFusedObjectEntries,
  emitFusedPipeline,
  emitStaticIncludesUnroll,
  emitStaticMapGetUnroll,
  emitStaticObjLookupFastPath,
  serializeComptimeValue,
  type ArrayPipelineIR,
  type ObjectEntriesFusionIR,
  type PipelineStage,
  type PipelineTerminal,
} from "./ir.js";
import { collectFuelPureFunctions, tryFuelEvaluateExpr } from "./fuel-eval.js";
import {
  collectDeadPrivateMemberEdits,
  collectSwitchMergeEdits,
  collectUnreachableAfterTermEdits,
  tryFoldArrayConcat,
  tryFoldArrayOf,
  tryFoldOptionalChain,
  tryFoldPartialArrayJoin,
  tryInlineIife,
  tryLowerLargeJsonLiteral,
  trySimplifyBooleanContext,
  tryStripUnusedRestParam,
} from "./wave6.js";
import { collectBufferReclaimPlan, collectPreAwaitDropPlan, TYPED_ARRAY_CTORS } from "./buffer-reclaim.js";
import {
  collectImmutableConsts,
  evalStaticExpr,
  isAssignmentOp,
  isFlatPrimitiveContainer,
  resolveRelativeTsModule,
  staticConstToLiteral,
  type StaticConstValue,
} from "./const-eval.js";

export interface TsTransformOptions {
  readonly onUnsupported?: "fallback" | "warn" | "error";
  readonly optimize?: OptimizePreset;
  /** Target triple or short alias (e.g. "cloudflare-workerd-v8", "oven-bun-jsc", "mozilla-firefox-spidermonkey"). */
  readonly target?: AlloyKitTargetInput;
  /** Drop dead heap locals (x = undefined) immediately before await in async functions (default: target-driven). */
  readonly preAwaitDrop?: boolean;
  /** Generate a Source Map V3 (`result.map`) mapping compiled output back to original source. */
  readonly sourcemap?: boolean;
  /**
   * Automatically inject deterministic ES2024 `ArrayBuffer.prototype.transfer(0)` reclamation
   * (wrapped in `try/finally` ending right after last use) for provably non-escaping local
   * `ArrayBuffer` / `TypedArray` allocations, and warn on escaping buffers without manual free.
   * Defaults to `true`.
   */
  readonly autoFreeBuffers?: boolean;
  /** Minimum buffer byteLength for automatic `transfer(0)` reclamation (default: 4096 to avoid V8/JSC/SM small-buffer cliffs). */
  readonly autoFreeMinBytes?: number;
  readonly onDiagnostic?: (diag: {
    readonly filePath: string;
    readonly kind: "compiled" | "fallback";
    readonly site: string;
    readonly reason?: string;
  }) => void;
}

export interface TsTransformResult {
  readonly code: string;
  readonly compiledSites: number;
  /** Standard Source Map V3 (with lossless `sourcesContent`) when `options.sourcemap` is enabled. */
  readonly map?: SourceMapV3;
}

const PURE_MATH_METHODS = new Set([
  "abs", "acos", "asin", "atan", "atan2", "cbrt", "ceil", "clz32", "cos", "exp",
  "floor", "fround", "hypot", "imul", "log", "log10", "log2", "max", "min", "pow",
  "round", "sign", "sin", "sqrt", "tan", "trunc",
]);

const PURE_NUMBER_METHODS = new Set(["isFinite", "isInteger", "isNaN", "isSafeInteger"]);

const PURE_STRING_OR_ARRAY_METHODS = new Set([
  "trim", "trimStart", "trimEnd", "toLowerCase", "toUpperCase", "slice", "substring",
  "startsWith", "endsWith", "includes", "indexOf", "lastIndexOf", "charAt", "charCodeAt",
  "padStart", "padEnd", "repeat", "split", "join", "toFixed", "toString",
]);

function unwrapParens(node: ts.Expression): ts.Expression {
  let cur = node;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

function isSimpleLiteralExpr(node: ts.Expression): boolean {
  const u = unwrapParens(node);
  if (
    ts.isNumericLiteral(u) ||
    ts.isStringLiteral(u) ||
    ts.isNoSubstitutionTemplateLiteral(u) ||
    u.kind === ts.SyntaxKind.TrueKeyword ||
    u.kind === ts.SyntaxKind.FalseKeyword ||
    u.kind === ts.SyntaxKind.NullKeyword
  ) {
    return true;
  }
  if (ts.isPrefixUnaryExpression(u) && (u.operator === ts.SyntaxKind.MinusToken || u.operator === ts.SyntaxKind.PlusToken)) {
    return ts.isNumericLiteral(u.operand);
  }
  return false;
}

function isSimpleIdentOrLiteral(node: ts.Expression): boolean {
  const u = unwrapParens(node);
  return ts.isIdentifier(u) || isSimpleLiteralExpr(u);
}

/**
 * Conservative static purity check for an expression.
 * Guarantees ZERO observable side effects (no mutations, no unknown calls, no await/yield).
 */
function isStaticallyPureExpr(node: ts.Node): boolean {
  if (
    ts.isNumericLiteral(node) ||
    ts.isStringLiteral(node) ||
    ts.isNoSubstitutionTemplateLiteral(node) ||
    ts.isBigIntLiteral(node) ||
    ts.isRegularExpressionLiteral(node) ||
    ts.isIdentifier(node) ||
    node.kind === ts.SyntaxKind.TrueKeyword ||
    node.kind === ts.SyntaxKind.FalseKeyword ||
    node.kind === ts.SyntaxKind.NullKeyword ||
    node.kind === ts.SyntaxKind.UndefinedKeyword
  ) {
    return true;
  }

  if (ts.isParenthesizedExpression(node) || ts.isAsExpression(node) || ts.isSatisfiesExpression(node) || ts.isNonNullExpression(node)) {
    return isStaticallyPureExpr(node.expression);
  }

  if (ts.isTemplateExpression(node)) {
    return node.templateSpans.every((sp) => isStaticallyPureExpr(sp.expression));
  }

  if (ts.isPrefixUnaryExpression(node)) {
    if (node.operator === ts.SyntaxKind.PlusPlusToken || node.operator === ts.SyntaxKind.MinusMinusToken) return false;
    return isStaticallyPureExpr(node.operand);
  }

  if (ts.isTypeOfExpression(node)) {
    return isStaticallyPureExpr(node.expression);
  }

  if (ts.isBinaryExpression(node)) {
    if (isAssignmentOp(node.operatorToken.kind)) return false;
    return isStaticallyPureExpr(node.left) && isStaticallyPureExpr(node.right);
  }

  if (ts.isConditionalExpression(node)) {
    return isStaticallyPureExpr(node.condition) && isStaticallyPureExpr(node.whenTrue) && isStaticallyPureExpr(node.whenFalse);
  }

  if (ts.isPropertyAccessExpression(node)) {
    return isStaticallyPureExpr(node.expression);
  }

  if (ts.isElementAccessExpression(node)) {
    return isStaticallyPureExpr(node.expression) && isStaticallyPureExpr(node.argumentExpression);
  }

  if (ts.isObjectLiteralExpression(node)) {
    return node.properties.every((p) => {
      if (ts.isPropertyAssignment(p)) {
        const keyOk = !ts.isComputedPropertyName(p.name) || isStaticallyPureExpr(p.name.expression);
        return keyOk && isStaticallyPureExpr(p.initializer);
      }
      if (ts.isShorthandPropertyAssignment(p)) return true;
      if (ts.isSpreadAssignment(p)) return isStaticallyPureExpr(p.expression);
      return false;
    });
  }

  if (ts.isArrayLiteralExpression(node)) {
    return node.elements.every((el) => {
      if (ts.isSpreadElement(el)) return isStaticallyPureExpr(el.expression);
      return isStaticallyPureExpr(el);
    });
  }

  if (ts.isCallExpression(node)) {
    if (ts.isPropertyAccessExpression(node.expression)) {
      const recv = node.expression.expression;
      const m = node.expression.name.text;
      const argsPure = node.arguments.every((a) => isStaticallyPureExpr(a));
      if (!argsPure) return false;
      if (ts.isIdentifier(recv) && recv.text === "Math" && PURE_MATH_METHODS.has(m)) return true;
      if (ts.isIdentifier(recv) && recv.text === "Number" && PURE_NUMBER_METHODS.has(m)) return true;
      if (PURE_STRING_OR_ARRAY_METHODS.has(m) && isStaticallyPureExpr(recv)) return true;
      // Stateless RegExp literal `.test(arg)` (no `g` or `y` flags -> zero `lastIndex` mutation!)
      if (m === "test" && node.arguments.length === 1) {
        const uRecv = unwrapParens(recv);
        if (ts.isRegularExpressionLiteral(uRecv)) {
          const lastSlash = uRecv.text.lastIndexOf("/");
          const flags = lastSlash >= 0 ? uRecv.text.slice(lastSlash + 1) : "";
          if (!flags.includes("g") && !flags.includes("y")) return true;
        }
      }
      return false;
    }
    // Pure primitive casts: Number(x), String(x), Boolean(x)
    if (
      ts.isIdentifier(node.expression) &&
      (node.expression.text === "Number" || node.expression.text === "String" || node.expression.text === "Boolean") &&
      node.arguments.length === 1 &&
      isStaticallyPureExpr(node.arguments[0]!)
    ) {
      return true;
    }
    // Pure single-expression IIFE: ((p1, p2) => pureBody)(pureArg1, pureArg2)
    const callee = unwrapParens(node.expression);
    if (
      ts.isArrowFunction(callee) &&
      !callee.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword) &&
      !callee.asteriskToken &&
      !ts.isBlock(callee.body) &&
      node.arguments.every((a) => isStaticallyPureExpr(a)) &&
      isStaticallyPureExpr(callee.body)
    ) {
      return true;
    }
    return false;
  }

  return false;
}

/**
 * Rewrite value identifier references matching `paramMap` inside `expr` into unique
 * placeholders (never clobbering property names, object keys, type nodes, or strings!).
 */
function parameterizePureExpr(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  paramMap: ReadonlyMap<string, string>,
): string {
  const baseStart = expr.getStart(sf);
  const baseEnd = expr.getEnd();
  const edits: TextEdit[] = [];

  const walk = (n: ts.Node): void => {
    if (ts.isTypeNode(n)) return;
    if (ts.isShorthandPropertyAssignment(n)) {
      const repl = paramMap.get(n.name.text);
      if (repl) {
        edits.push({
          start: n.getStart(sf) - baseStart,
          end: n.getEnd() - baseStart,
          replacement: `${n.name.text}: ${repl}`,
        });
      }
      return;
    }
    if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
      const repl = paramMap.get(n.text);
      if (repl) {
        edits.push({
          start: n.getStart(sf) - baseStart,
          end: n.getEnd() - baseStart,
          replacement: repl,
        });
      }
      return;
    }
    ts.forEachChild(n, walk);
  };
  walk(expr);
  return applyTextEdits(source.slice(baseStart, baseEnd), edits);
}

/** Count value references to each parameter name inside an expression. */
function countParamUses(expr: ts.Expression, params: ReadonlyArray<string>): Map<string, number> {
  const counts = new Map<string, number>();
  for (const p of params) counts.set(p, 0);
  const walk = (n: ts.Node): void => {
    if (ts.isTypeNode(n)) return;
    if (ts.isShorthandPropertyAssignment(n)) {
      const c = counts.get(n.name.text);
      if (c !== undefined) counts.set(n.name.text, c + 1);
      return;
    }
    if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
      const c = counts.get(n.text);
      if (c !== undefined) counts.set(n.text, c + 1);
      return;
    }
    ts.forEachChild(n, walk);
  };
  walk(expr);
  return counts;
}

function extractSingleReturnBody(fn: ts.ArrowFunction | ts.FunctionExpression | ts.FunctionDeclaration): ts.Expression | null {
  if (!fn.body) return null;
  if (ts.isBlock(fn.body)) {
    if (fn.body.statements.length !== 1) return null;
    const only = fn.body.statements[0]!;
    if (!ts.isReturnStatement(only) || !only.expression) return null;
    return only.expression;
  }
  return fn.body;
}

function extractPureUnaryCallback(
  arg: ts.Expression | undefined,
  sf: ts.SourceFile,
  source: string,
  placeholder: string,
  shadowed?: ReadonlySet<string>,
): {
  readonly paramPlaceholder: string;
  readonly bodyExpr: string;
  readonly prelude?: ReadonlyArray<string>;
  readonly rawBody?: ts.Expression;
  readonly paramName?: string;
} | null {
  if (!arg) return null;
  const u = unwrapParens(arg);

  // Point-free pure constructors: `.filter(Boolean)`, `.map(Number)`, `.map(String)`
  if (ts.isIdentifier(u) && !(shadowed?.has(u.text))) {
    if (u.text === "Boolean") return { paramPlaceholder: placeholder, bodyExpr: `Boolean(${placeholder})` };
    if (u.text === "Number") return { paramPlaceholder: placeholder, bodyExpr: `Number(${placeholder})` };
    if (u.text === "String") return { paramPlaceholder: placeholder, bodyExpr: `String(${placeholder})` };
  }

  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) return null;
  if (u.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return null;
  if (u.asteriskToken) return null;
  if (u.parameters.length !== 1) return null;
  const p = u.parameters[0]!;
  if (p.dotDotDotToken || p.initializer) return null;

  let bodyExpr = extractSingleReturnBody(u);
  // Audit #9 A9-7: Support pure const-only block bodies: (x) => { const a = e1; const b = e2; return ret; }
  // by emitting strict-CBV const prelude statements directly inside the fused loop body (exact
  // left-to-right evaluation order, never drops throwing unused consts, never skips behind short-circuits,
  // and supports multiple references to each local const with zero closures & zero duplicate reads!).
  if (!bodyExpr && ts.isBlock(u.body) && u.body.statements.length >= 2 && u.body.statements.length <= 5 && ts.isIdentifier(p.name)) {
    const stmts = u.body.statements;
    const last = stmts[stmts.length - 1]!;
    if (ts.isReturnStatement(last) && last.expression && isStaticallyPureExpr(last.expression)) {
      const env = new Map<string, string>([[p.name.text, placeholder]]);
      const prelude: string[] = [];
      const paramName = p.name.text;
      let ok = true;
      for (let si = 0; si < stmts.length - 1; si++) {
        const st = stmts[si]!;
        if (
          !ts.isVariableStatement(st) ||
          (st.declarationList.flags & ts.NodeFlags.Const) === 0 ||
          st.declarationList.declarations.length !== 1
        ) {
          ok = false;
          break;
        }
        const d = st.declarationList.declarations[0]!;
        if (!ts.isIdentifier(d.name) || !d.initializer || !isStaticallyPureExpr(d.initializer)) {
          ok = false;
          break;
        }
        const lname = d.name.text;
        if (lname === paramName || env.has(lname)) {
          ok = false;
          break;
        }
        const fresh = `__AK_BL__${si}`;
        const rhsSrc = parameterizePureExpr(d.initializer, sf, source, env);
        prelude.push(`const ${fresh} = ${rhsSrc};`);
        env.set(lname, fresh);
      }
      if (ok) {
        return {
          paramPlaceholder: placeholder,
          bodyExpr: parameterizePureExpr(last.expression, sf, source, env),
          prelude,
        };
      }
    }
  }
  if (!bodyExpr || !isStaticallyPureExpr(bodyExpr)) return null;

  if (ts.isIdentifier(p.name)) {
    const map = new Map([[p.name.text, placeholder]]);
    return {
      paramPlaceholder: placeholder,
      bodyExpr: parameterizePureExpr(bodyExpr, sf, source, map),
      rawBody: bodyExpr,
      paramName: p.name.text,
    };
  }

  // Object-destructured param: `({ active, name: n }) => ...` (no defaults/rest/nested)
  if (ts.isObjectBindingPattern(p.name) && p.name.elements.length > 0) {
    const map = new Map<string, string>();
    for (const el of p.name.elements) {
      if (el.dotDotDotToken || el.initializer || !ts.isIdentifier(el.name)) return null;
      const key = el.propertyName
        ? (ts.isIdentifier(el.propertyName) || ts.isStringLiteral(el.propertyName) || ts.isNumericLiteral(el.propertyName)
            ? el.propertyName.text
            : null)
        : el.name.text;
      if (key === null) return null;
      map.set(el.name.text, `${placeholder}[${JSON.stringify(key)}]`);
    }
    return {
      paramPlaceholder: placeholder,
      bodyExpr: parameterizePureExpr(bodyExpr, sf, source, map),
    };
  }

  // Tuple-destructured param: `([k, v]) => ...` (no defaults/rest/nested)
  if (ts.isArrayBindingPattern(p.name) && p.name.elements.length > 0) {
    const map = new Map<string, string>();
    for (let idx = 0; idx < p.name.elements.length; idx++) {
      const el = p.name.elements[idx]!;
      if (ts.isOmittedExpression(el)) continue;
      if (el.dotDotDotToken || el.initializer || !ts.isIdentifier(el.name)) return null;
      map.set(el.name.text, `${placeholder}[${idx}]`);
    }
    if (map.size === 0) return null;
    return {
      paramPlaceholder: placeholder,
      bodyExpr: parameterizePureExpr(bodyExpr, sf, source, map),
    };
  }

  return null;
}

/**
 * Match a zero-tuple `Object.entries(obj).filter(([k, v]) => ...).map(([k, v]) => ...)` pipeline!
 */
function matchObjectEntriesPipeline(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
  terminal: ObjectEntriesFusionIR["terminal"],
  outerWrapExpr?: { readonly prefix: string; readonly suffix: string },
): ObjectEntriesFusionIR | null {
  const chain: Array<{ readonly method: "filter" | "map"; readonly call: ts.CallExpression }> = [];
  let cur: ts.Expression = call;

  while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
    const m = cur.expression.name.text;
    if (m !== "filter" && m !== "map") break;
    chain.push({ method: m, call: cur });
    cur = cur.expression.expression;
  }

  if (chain.length === 0) return null;
  // Base must be `Object.entries(objExpr)`!
  const base = unwrapParens(cur);
  if (
    !ts.isCallExpression(base) ||
    base.arguments.length !== 1 ||
    !ts.isPropertyAccessExpression(base.expression) ||
    !ts.isIdentifier(base.expression.expression) ||
    base.expression.expression.text !== "Object" ||
    base.expression.name.text !== "entries"
  ) {
    return null;
  }
  const objArg = base.arguments[0]!;
  if (ts.isIdentifier(unwrapParens(objArg)) && (unwrapParens(objArg) as ts.Identifier).text.startsWith("__ak_eo")) {
    return null; // Never re-lower inside generated fallback!
  }

  chain.reverse();
  const stages: Array<
    | { readonly kind: "filter"; readonly keyParam: string; readonly valParam: string; readonly bodyExpr: string }
    | { readonly kind: "map"; readonly keyParam: string; readonly valParam: string; readonly bodyExpr: string }
  > = [];
  let outTerminal = terminal;

  for (let i = 0; i < chain.length; i++) {
    const step = chain[i]!;
    const isLast = i === chain.length - 1;
    if (step.call.arguments.length !== 1) return null;
    const fn = unwrapParens(step.call.arguments[0]!);
    if (!ts.isArrowFunction(fn) && !ts.isFunctionExpression(fn)) return null;
    if (fn.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword) || fn.asteriskToken) return null;
    if (fn.parameters.length !== 1) return null;
    const p = fn.parameters[0]!;
    if (p.dotDotDotToken || p.initializer || !ts.isArrayBindingPattern(p.name)) return null;
    if (p.name.elements.length < 1 || p.name.elements.length > 2) return null;

    const e0 = p.name.elements[0]!;
    const e1 = p.name.elements[1];
    let kName: string | null = null;
    let vName: string | null = null;
    if (!ts.isOmittedExpression(e0)) {
      if (e0.dotDotDotToken || e0.initializer || !ts.isIdentifier(e0.name)) return null;
      kName = e0.name.text;
    }
    if (e1 && !ts.isOmittedExpression(e1)) {
      if (e1.dotDotDotToken || e1.initializer || !ts.isIdentifier(e1.name)) return null;
      vName = e1.name.text;
    }
    const bodyExpr = extractSingleReturnBody(fn);
    if (!bodyExpr || !isStaticallyPureExpr(bodyExpr)) return null;

    // Only pure filter stages may precede a final map stage (once mapped to non-tuple, bail)
    if (stages.some((s) => s.kind === "map")) return null;

    // Tuple scalarization on final map `([k, v]) => [newK, newV]` (incl. `as const` / `satisfies`) into Object.fromEntries / new Map!
    if (isLast && step.method === "map" && (terminal.kind === "toObject" || terminal.kind === "toMap")) {
      let raw = unwrapParens(bodyExpr);
      while (ts.isAsExpression(raw) || ts.isSatisfiesExpression(raw)) raw = unwrapParens(raw.expression);
      if (
        ts.isArrayLiteralExpression(raw) &&
        raw.elements.length === 2 &&
        !ts.isSpreadElement(raw.elements[0]!) &&
        !ts.isSpreadElement(raw.elements[1]!) &&
        !ts.isOmittedExpression(raw.elements[0]!) &&
        !ts.isOmittedExpression(raw.elements[1]!)
      ) {
        const pMap = new Map<string, string>();
        if (kName) pMap.set(kName, "__AK_EK__");
        if (vName) pMap.set(vName, "__AK_EV__");
        outTerminal = {
          kind: terminal.kind,
          keyExpr: parameterizePureExpr(raw.elements[0]!, sf, source, pMap),
          valExpr: parameterizePureExpr(raw.elements[1]!, sf, source, pMap),
        };
        continue;
      }
    }

    const kp = `__AK_EK${i}__`;
    const vp = `__AK_EV${i}__`;
    const pMap = new Map<string, string>();
    if (kName) pMap.set(kName, kp);
    if (vName) pMap.set(vName, vp);
    stages.push({
      kind: step.method,
      keyParam: kp,
      valParam: vp,
      bodyExpr: parameterizePureExpr(bodyExpr, sf, source, pMap),
    });
  }

  const objExpr = source.slice(objArg.getStart(sf), objArg.getEnd());
  const tailSrc = source.slice(base.getEnd(), call.getEnd());
  const coreFallback = `Object.entries(__AK_OBJ__)${tailSrc}`;
  const originalExpr = outerWrapExpr ? `${outerWrapExpr.prefix}${coreFallback}${outerWrapExpr.suffix}` : coreFallback;

  return {
    objExpr,
    originalExpr,
    stages,
    terminal: outTerminal,
  };
}

function extractPureReduceCallback(
  arg: ts.Expression | undefined,
  sf: ts.SourceFile,
  source: string,
  accPlaceholder: string,
  itemPlaceholder: string,
): { readonly accPlaceholder: string; readonly itemPlaceholder: string; readonly bodyExpr: string } | null {
  if (!arg) return null;
  const u = unwrapParens(arg);
  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) return null;
  if (u.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return null;
  if (u.asteriskToken) return null;
  if (u.parameters.length !== 2) return null;
  const p0 = u.parameters[0]!;
  const p1 = u.parameters[1]!;
  if (p0.dotDotDotToken || p0.initializer || !ts.isIdentifier(p0.name)) return null;
  if (p1.dotDotDotToken || p1.initializer || !ts.isIdentifier(p1.name)) return null;
  if (p0.name.text === p1.name.text) return null;

  const bodyExpr = extractSingleReturnBody(u);
  if (!bodyExpr || !isStaticallyPureExpr(bodyExpr)) return null;
  const map = new Map([
    [p0.name.text, accPlaceholder],
    [p1.name.text, itemPlaceholder],
  ]);
  return {
    accPlaceholder,
    itemPlaceholder,
    bodyExpr: parameterizePureExpr(bodyExpr, sf, source, map),
  };
}

/**
 * Extract an array pipeline rooted at `call`.
 * `minStages` = 2 for standalone array chains, or 1 when consumed directly by
 * `new Set(...)`, `new Map(...)`, `Object.fromEntries(...)`, or `for (const x of ...)`.
 */
function matchArrayPipeline(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
  minStages: number,
  customTerminal?: PipelineTerminal,
  outerWrapExpr?: { readonly prefix: string; readonly suffix: string },
  flowEnv?: FlowEnv,
): ArrayPipelineIR | null {
  const chain: Array<{ readonly method: string; readonly call: ts.CallExpression }> = [];
  let cur: ts.Expression = call;

  while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
    const m = cur.expression.name.text;
    if (
      m !== "map" && m !== "filter" && m !== "flatMap" &&
      m !== "reduce" && m !== "some" && m !== "every" &&
      m !== "find" && m !== "findIndex" && m !== "join"
    ) {
      break;
    }
    chain.push({ method: m, call: cur });
    cur = cur.expression.expression;
  }

  if (chain.length < minStages) return null;
  chain.reverse();

  const stages: PipelineStage[] = [];
  let terminal: PipelineTerminal = customTerminal ?? { kind: "collect" };
  const containerKind = customTerminal?.kind;

  for (let i = 0; i < chain.length; i++) {
    const step = chain[i]!;
    const isLast = i === chain.length - 1;
    const args = step.call.arguments;

    if (step.method === "map" || step.method === "filter" || step.method === "flatMap") {
      if (args.length !== 1) return null;
      const cb = extractPureUnaryCallback(args[0], sf, source, `__AK_P${i}__`);
      if (!cb) return null;

      // Tuple scalarization for `new Map(xs.map(x => [k, v]))` and `Object.fromEntries(xs.map(x => [k, v] as const))`!
      if (isLast && (containerKind === "toMap" || containerKind === "toObject") && step.method === "map" && cb.rawBody && cb.paramName) {
        let raw = unwrapParens(cb.rawBody);
        while (ts.isAsExpression(raw) || ts.isSatisfiesExpression(raw)) raw = unwrapParens(raw.expression);
        if (ts.isArrayLiteralExpression(raw) && raw.elements.length === 2 &&
            !ts.isSpreadElement(raw.elements[0]!) && !ts.isSpreadElement(raw.elements[1]!) &&
            !ts.isOmittedExpression(raw.elements[0]!) && !ts.isOmittedExpression(raw.elements[1]!)) {
          const pMap = new Map([[cb.paramName, "__AK_PAIR_ITEM__"]]);
          const keyExpr = parameterizePureExpr(raw.elements[0]!, sf, source, pMap);
          const valExpr = parameterizePureExpr(raw.elements[1]!, sf, source, pMap);
          terminal = { kind: containerKind, keyExpr, valExpr };
          continue; // Don't emit intermediate [k, v] tuple allocation!
        }
      }

      // Unwrap single-arg pure IIFE inside map stages:
      // `map(x => ((p) => clampBody)(arg))` -> `map(x => arg)` + `map(p => clampBody)`
      // Eliminates inner arrow closure call inside fused loops!
      if (step.method === "map" && cb.rawBody && cb.paramName) {
        const raw = unwrapParens(cb.rawBody);
        if (
          ts.isCallExpression(raw) &&
          raw.arguments.length === 1 &&
          isStaticallyPureExpr(raw.arguments[0]!)
        ) {
          const callee = unwrapParens(raw.expression);
          if (
            ts.isArrowFunction(callee) &&
            !callee.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword) &&
            !callee.asteriskToken &&
            !ts.isBlock(callee.body) &&
            callee.parameters.length === 1 &&
            ts.isIdentifier(callee.parameters[0]!.name) &&
            !callee.parameters[0]!.dotDotDotToken &&
            !callee.parameters[0]!.initializer &&
            isStaticallyPureExpr(callee.body)
          ) {
            const p1 = `__AK_P${i}a__`;
            const p2 = `__AK_P${i}b__`;
            const argBody = parameterizePureExpr(raw.arguments[0]!, sf, source, new Map([[cb.paramName, p1]]));
            const innerBody = parameterizePureExpr(
              callee.body,
              sf,
              source,
              new Map([[callee.parameters[0]!.name.text, p2]]),
            );
            stages.push({ kind: "map", param: p1, bodyExpr: argBody });
            stages.push({ kind: "map", param: p2, bodyExpr: innerBody });
            continue;
          }
        }
      }
      stages.push({ kind: step.method, param: cb.paramPlaceholder, bodyExpr: cb.bodyExpr, ...(cb.prelude ? { prelude: cb.prelude } : {}) });
      continue;
    }

    if (!isLast || customTerminal) return null;

    if (step.method === "reduce") {
      if (args.length !== 2) return null;
      if (!isStaticallyPureExpr(args[1]!)) return null;
      const cb = extractPureReduceCallback(args[0], sf, source, "__AK_ACC__", "__AK_ITEM__");
      if (!cb) return null;
      terminal = {
        kind: "reduce",
        accParam: cb.accPlaceholder,
        itemParam: cb.itemPlaceholder,
        bodyExpr: cb.bodyExpr,
        initExpr: source.slice(args[1]!.getStart(sf), args[1]!.getEnd()),
      };
      continue;
    }

    if (step.method === "some" || step.method === "every" || step.method === "find" || step.method === "findIndex") {
      if (args.length !== 1) return null;
      const cb = extractPureUnaryCallback(args[0], sf, source, "__AK_TERM__");
      if (!cb) return null;
      terminal = { kind: step.method, param: cb.paramPlaceholder, bodyExpr: cb.bodyExpr, ...(cb.prelude ? { prelude: cb.prelude } : {}) };
      continue;
    }

    if (step.method === "join") {
      if (args.length > 1) return null;
      if (args.length === 1 && !isStaticallyPureExpr(args[0]!)) return null;
      const sepExpr = args.length === 1 ? source.slice(args[0]!.getStart(sf), args[0]!.getEnd()) : '","';
      terminal = { kind: "join", sepExpr };
      continue;
    }

    return null;
  }

  if (ts.isIdentifier(unwrapParens(cur)) && (unwrapParens(cur) as ts.Identifier).text.startsWith("__ak_a")) {
    return null;
  }
  const recvStart = cur.getStart(sf);
  const recvEnd = cur.getEnd();
  const receiverExpr = source.slice(recvStart, recvEnd);
  const receiverIsKnownArray = isGuaranteedArrayExpr(cur, flowEnv);
  const callEnd = call.getEnd();
  const coreFallback = `__AK_RECV__${source.slice(recvEnd, callEnd)}`;
  const originalExpr = outerWrapExpr ? `${outerWrapExpr.prefix}${coreFallback}${outerWrapExpr.suffix}` : coreFallback;

  return {
    receiverExpr,
    receiverIsKnownArray,
    originalExpr,
    stages,
    terminal,
  };
}

/**
 * Match `Object.keys/values/entries(obj)` where `obj` is either a static literal or
 * an immutable `const` object in `constEnv`.
 */
function matchStaticObjectFold(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): string | null {
  if (!ts.isPropertyAccessExpression(call.expression)) return null;
  if (!ts.isIdentifier(call.expression.expression) || call.expression.expression.text !== "Object") return null;
  const method = call.expression.name.text;
  if (method !== "keys" && method !== "values" && method !== "entries") return null;
  if (call.arguments.length !== 1) return null;

  // Enforce ECMAScript OrdinaryOwnPropertyKeys ordering (array indices ascending, then string keys in insertion order)
  const formatOrdered = (entries: ReadonlyArray<readonly [string, string]>): string => {
    const ordered: Record<string, string> = Object.create(null) as Record<string, string>;
    for (const [k, v] of entries) ordered[k] = v;
    const finalEntries = Object.entries(ordered);
    const keys = finalEntries.map(([k]) => JSON.stringify(k));
    const vals = finalEntries.map(([, v]) => v);
    if (method === "keys") return `[${keys.join(", ")}]`;
    if (method === "values") return `[${vals.join(", ")}]`;
    return `[${keys.map((k, i) => `[${k}, ${vals[i]}]`).join(", ")}]`;
  };

  const arg = unwrapParens(call.arguments[0]!);
  if (ts.isIdentifier(arg) && !shadowed.has(arg.text)) {
    const cv = constEnv.get(arg.text);
    if (cv && cv.kind === "obj") {
      const pairs: Array<readonly [string, string]> = [];
      for (const [k, v] of cv.props) {
        if (k === "__proto__") return null;
        pairs.push([k, staticConstToLiteral(v)]);
      }
      return formatOrdered(pairs);
    }
  }

  if (!ts.isObjectLiteralExpression(arg)) return null;
  const pairs: Array<readonly [string, string]> = [];
  for (const prop of arg.properties) {
    if (ts.isPropertyAssignment(prop)) {
      let keyStr: string | null = null;
      if (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name)) {
        keyStr = prop.name.text;
      } else if (ts.isNumericLiteral(prop.name)) {
        keyStr = String(Number(prop.name.text));
      }
      if (keyStr === null || keyStr === "__proto__" || !isStaticallyPureExpr(prop.initializer)) return null;
      pairs.push([keyStr, source.slice(prop.initializer.getStart(sf), prop.initializer.getEnd())]);
    } else if (ts.isShorthandPropertyAssignment(prop)) {
      if (prop.name.text === "__proto__") return null;
      pairs.push([prop.name.text, prop.name.text]);
    } else {
      return null;
    }
  }
  return formatOrdered(pairs);
}

/**
 * Extract static primitive items from an array literal or immutable `const` array.
 */
function extractStaticPrimitiveList(
  expr: ts.Expression,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): string[] | null {
  const u = unwrapParens(expr);
  if (ts.isIdentifier(u) && !shadowed.has(u.text)) {
    const cv = constEnv.get(u.text);
    if (cv && cv.kind === "arr" && cv.items.every((it) => it.kind === "prim")) {
      return cv.items.map((it) => staticConstToLiteral(it));
    }
    return null;
  }
  if (!ts.isArrayLiteralExpression(u)) return null;
  const out: string[] = [];
  for (const el of u.elements) {
    if (ts.isSpreadElement(el) || ts.isOmittedExpression(el)) return null;
    const v = evalStaticExpr(el, constEnv, shadowed);
    if (!v || v.kind !== "prim") return null;
    out.push(staticConstToLiteral(v));
  }
  return out;
}

interface PureCurriedFactory {
  readonly name: string;
  readonly outerParams: ReadonlyArray<string>;
  readonly innerFn: ts.ArrowFunction | ts.FunctionExpression;
  readonly freeVars: ReadonlySet<string>;
}

interface PureInlineHelper {
  readonly name: string;
  readonly params: ReadonlyArray<string>;
  readonly bodyExpr: ts.Expression;
  readonly bodySource: string;
  readonly bodySf: ts.SourceFile;
  readonly paramUses: ReadonlyMap<string, number>;
  readonly freeVars: ReadonlySet<string>;
}

const ALLOWED_CLOSED_GLOBALS = new Set(["Math", "Number", "String", "Boolean", "Infinity", "NaN", "undefined"]);

function collectFreeVars(node: ts.Node, bound: ReadonlySet<string>): Set<string> {
  const free = new Set<string>();
  const walk = (n: ts.Node, localBound: ReadonlySet<string>): void => {
    if (ts.isTypeNode(n)) return;
    const next =
      ts.isFunctionLike(n) ||
      ts.isBlock(n) ||
      ts.isCatchClause(n) ||
      ts.isForStatement(n) ||
      ts.isForOfStatement(n) ||
      ts.isForInStatement(n)
        ? extendShadowedScope(n, localBound)
        : localBound;
    if (ts.isIdentifier(n) && isValueIdentifierReference(n) && !localBound.has(n.text)) {
      free.add(n.text);
      return;
    }
    ts.forEachChild(n, (c) => walk(c, next));
  };
  walk(node, bound);
  return free;
}

/**
 * Collect top-level non-exported pure curried factories AND pure small inlineable helpers.
 */
const exportedHelpersCache = new Map<string, { readonly mtimeMs: number; readonly size: number; readonly map: Map<string, PureInlineHelper> }>();

function loadExportedPureHelpersCached(resolved: string): Map<string, PureInlineHelper> {
  let mtimeMs = -1;
  let size = -1;
  try {
    const st = statSync(resolved);
    mtimeMs = st.mtimeMs;
    size = st.size;
    const cached = exportedHelpersCache.get(resolved);
    if (cached && cached.mtimeMs === mtimeMs && cached.size === size) {
      return cached.map;
    }
  } catch {
    return new Map();
  }
  const extHelpers = new Map<string, PureInlineHelper>();
  let extSrc: string;
  try {
    extSrc = readFileSync(resolved, "utf8");
  } catch {
    return extHelpers;
  }
  const extSf = ts.createSourceFile(resolved, extSrc, ts.ScriptTarget.Latest, true);
  const registerExported = (expName: string, fn: ts.ArrowFunction | ts.FunctionExpression | ts.FunctionDeclaration) => {
    if (fn.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return;
    if (fn.asteriskToken) return;
    const params: string[] = [];
    for (const p of fn.parameters) {
      if (p.dotDotDotToken || p.initializer || !ts.isIdentifier(p.name)) return;
      params.push(p.name.text);
    }
    const bodyExpr = extractSingleReturnBody(fn);
    if (!bodyExpr || !isStaticallyPureExpr(bodyExpr)) return;
    if (bodyExpr.getEnd() - bodyExpr.getStart(extSf) > 180) return;
    const freeVars = collectFreeVars(bodyExpr, new Set(params));
    for (const fv of freeVars) {
      if (!ALLOWED_CLOSED_GLOBALS.has(fv)) return;
    }
    extHelpers.set(expName, {
      name: expName,
      params,
      bodyExpr,
      bodySource: extSrc,
      bodySf: extSf,
      paramUses: countParamUses(bodyExpr, params),
      freeVars,
    });
  };
  for (const estmt of extSf.statements) {
    if (!isExportedStatement(estmt)) continue;
    if (ts.isFunctionDeclaration(estmt) && estmt.name) {
      registerExported(estmt.name.text, estmt);
    } else if (ts.isVariableStatement(estmt) && (estmt.declarationList.flags & ts.NodeFlags.Const) !== 0) {
      for (const d of estmt.declarationList.declarations) {
        if (!ts.isIdentifier(d.name) || !d.initializer) continue;
        const init = unwrapParens(d.initializer);
        if (ts.isArrowFunction(init) || ts.isFunctionExpression(init)) {
          registerExported(d.name.text, init);
        }
      }
    }
  }
  if (mtimeMs >= 0) exportedHelpersCache.set(resolved, { mtimeMs, size, map: extHelpers });
  return extHelpers;
}

function collectPureHelpers(sf: ts.SourceFile, source: string, filePath: string | undefined, budgets: PresetBudgets): {
  readonly factories: Map<string, PureCurriedFactory>;
  readonly inlinables: Map<string, PureInlineHelper>;
  readonly importedHelperModules: Set<string>;
} {
  const importedHelperModules = new Set<string>();
  const factories = new Map<string, PureCurriedFactory>();
  const inlinables = new Map<string, PureInlineHelper>();

  const tryRegisterFn = (name: string, fn: ts.ArrowFunction | ts.FunctionExpression | ts.FunctionDeclaration) => {
    if (fn.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return;
    if (fn.asteriskToken) return;
    const params: string[] = [];
    for (const p of fn.parameters) {
      if (p.dotDotDotToken || p.initializer || !ts.isIdentifier(p.name)) return;
      params.push(p.name.text);
    }

    // Check curried factory: `(a) => (b) => ...`
    if (ts.isArrowFunction(fn) && !ts.isBlock(fn.body) && params.length > 0) {
      const body = unwrapParens(fn.body);
      if (ts.isArrowFunction(body) || ts.isFunctionExpression(body)) {
        const innerShadow = extendShadowedScope(body, new Set());
        if (!params.some((p) => innerShadow.has(p))) {
          const freeVars = collectFreeVars(body, new Set([...params, ...innerShadow]));
          factories.set(name, { name, outerParams: params, innerFn: body, freeVars });
          return;
        }
      }
    }

    // Check pure small expression helper (non-recursive, <= 180 chars)
    const bodyExpr = extractSingleReturnBody(fn);
    if (!bodyExpr || !isStaticallyPureExpr(bodyExpr)) return;
    const len = bodyExpr.getEnd() - bodyExpr.getStart(sf);
    if (len > budgets.maxSingleInlineChars) return;
    // Reject self-recursion (check if `name` appears free inside bodyExpr)
    let selfRef = false;
    const checkRec = (n: ts.Node): void => {
      if (selfRef || ts.isTypeNode(n)) return;
      if (ts.isIdentifier(n) && isValueIdentifierReference(n) && n.text === name) {
        selfRef = true;
        return;
      }
      ts.forEachChild(n, checkRec);
    };
    checkRec(bodyExpr);
    if (selfRef) return;

    inlinables.set(name, {
      name,
      params,
      bodyExpr,
      bodySource: source,
      bodySf: sf,
      paramUses: countParamUses(bodyExpr, params),
      freeVars: collectFreeVars(bodyExpr, new Set(params)),
    });
  };

  for (const stmt of sf.statements) {
    if (isExportedStatement(stmt)) continue;
    if (ts.isFunctionDeclaration(stmt) && stmt.name) {
      tryRegisterFn(stmt.name.text, stmt);
    } else if (ts.isVariableStatement(stmt) && (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0) {
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        const init = unwrapParens(decl.initializer);
        if (ts.isArrowFunction(init) || ts.isFunctionExpression(init)) {
          tryRegisterFn(decl.name.text, init);
        }
      }
    }
  }
  // Cross-file closed pure small-function inlining from relative imports (./utils.ts, etc.)
  // Strict soundness: ONLY exported helpers whose freeVars are a subset of ALLOWED_CLOSED_GLOBALS!
  if (filePath) {
    for (const stmt of sf.statements) {
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      const clause = stmt.importClause;
      if (!clause || clause.isTypeOnly || !clause.namedBindings || !ts.isNamedImports(clause.namedBindings)) continue;
      const resolved = resolveRelativeTsModule(filePath, stmt.moduleSpecifier.text);
      if (!resolved) continue;
      const extHelpers = loadExportedPureHelpersCached(resolved);
      let anyImported = false;
      for (const el of clause.namedBindings.elements) {
        if (el.isTypeOnly) continue;
        const orig = el.propertyName ? el.propertyName.text : el.name.text;
        const h = extHelpers.get(orig);
        if (!h) continue;
        inlinables.set(el.name.text, { ...h, name: el.name.text });
        anyImported = true;
      }
      if (anyImported) importedHelperModules.add(stmt.moduleSpecifier.text);
    }
  }

  // Code-size budget for pure function inlining (prevents Workers bundle bloat!):
  //   - Single call site (callCount === 1): inline up to 180 chars (zero net code growth; dead decl pruned!)
  //   - Multi call site (callCount >= 2): inline ONLY tiny helpers (bodyLen <= 64 AND bodyLen * callCount <= 280)
  if (inlinables.size > 0) {
    const callCounts = new Map<string, number>();
    const countCalls = (n: ts.Node): void => {
      if (ts.isTypeNode(n)) return;
      if (ts.isCallExpression(n) && ts.isIdentifier(n.expression) && inlinables.has(n.expression.text)) {
        callCounts.set(n.expression.text, (callCounts.get(n.expression.text) ?? 0) + 1);
      }
      ts.forEachChild(n, countCalls);
    };
    countCalls(sf);
    for (const [name, h] of [...inlinables]) {
      const count = callCounts.get(name) ?? 0;
      const bodyLen = h.bodyExpr.getEnd() - h.bodyExpr.getStart(h.bodySf);
      if (count >= 2 && (bodyLen > budgets.maxMultiInlineChars || bodyLen * count > budgets.maxMultiTotalChars)) {
        inlinables.delete(name);
      }
    }
  }

  return { factories, inlinables, importedHelperModules };
}

/** Syntactically guaranteed to return a real JS Array (safe to omit Array.isArray guard & fallback!). */
function isGuaranteedArrayExpr(expr: ts.Expression, flowEnv?: FlowEnv): boolean {
  const u = unwrapParens(expr);
  if (ts.isArrayLiteralExpression(u)) return true;
  if (flowEnv && ts.isIdentifier(u) && flowEnv.get(u.text)?.isArray) return true;
  if (ts.isCallExpression(u) && ts.isPropertyAccessExpression(u.expression)) {
    const recv = u.expression.expression;
    const m = u.expression.name.text;
    if (ts.isIdentifier(recv) && recv.text === "Object" && (m === "keys" || m === "values" || m === "entries")) {
      return true;
    }
    if (ts.isIdentifier(recv) && recv.text === "Array" && (m === "from" || m === "of")) {
      return true;
    }
    if (m === "split" && u.arguments.length >= 1) return true;
  }
  return false;
}

/** Syntactically guaranteed to produce a boolean value. */
function isGuaranteedBooleanExpr(expr: ts.Expression): boolean {
  const u = unwrapParens(expr);
  if (u.kind === ts.SyntaxKind.TrueKeyword || u.kind === ts.SyntaxKind.FalseKeyword) return true;
  if (ts.isPrefixUnaryExpression(u) && u.operator === ts.SyntaxKind.ExclamationToken) return true;
  if (ts.isBinaryExpression(u)) {
    switch (u.operatorToken.kind) {
      case ts.SyntaxKind.EqualsEqualsEqualsToken:
      case ts.SyntaxKind.ExclamationEqualsEqualsToken:
      case ts.SyntaxKind.EqualsEqualsToken:
      case ts.SyntaxKind.ExclamationEqualsToken:
      case ts.SyntaxKind.LessThanToken:
      case ts.SyntaxKind.LessThanEqualsToken:
      case ts.SyntaxKind.GreaterThanToken:
      case ts.SyntaxKind.GreaterThanEqualsToken:
      case ts.SyntaxKind.InKeyword:
      case ts.SyntaxKind.InstanceOfKeyword:
        return true;
    }
  }
  return false;
}

/**
 * Extract static primitive-key / primitive-value pairs from `new Map([[k, v], ...])`.
 * Returns null if any value is non-primitive (prevents cross-call object aliasing!).
 */
function extractStaticPrimitiveMapEntries(
  arg: ts.Expression,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): Array<readonly [string, string]> | null {
  const u = unwrapParens(arg);
  if (!ts.isArrayLiteralExpression(u)) return null;
  const out: Array<readonly [string, string]> = [];
  for (const el of u.elements) {
    if (ts.isSpreadElement(el) || ts.isOmittedExpression(el)) return null;
    const pair = unwrapParens(el);
    if (!ts.isArrayLiteralExpression(pair) || pair.elements.length !== 2) return null;
    const kNode = pair.elements[0]!;
    const vNode = pair.elements[1]!;
    if (ts.isSpreadElement(kNode) || ts.isSpreadElement(vNode) || ts.isOmittedExpression(kNode) || ts.isOmittedExpression(vNode)) {
      return null;
    }
    const kv = evalStaticExpr(kNode, constEnv, shadowed);
    const vv = evalStaticExpr(vNode, constEnv, shadowed);
    if (!kv || kv.kind !== "prim" || !vv || vv.kind !== "prim") return null;
    out.push([staticConstToLiteral(kv), staticConstToLiteral(vv)]);
  }
  return out;
}

/**
 * Check if a static object literal has ONLY primitive values (safe to hoist for indexed lookup
 * `({ a: 1, b: 2 })[k]` with ZERO cross-call object aliasing!).
 */
function extractStaticPrimitiveObject(
  expr: ts.Expression,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): { readonly literal: string; readonly entries: Array<readonly [string, string]> } | null {
  let u = expr;
  while (ts.isParenthesizedExpression(u) || ts.isAsExpression(u) || ts.isSatisfiesExpression(u)) {
    u = u.expression;
  }
  if (!ts.isObjectLiteralExpression(u) || u.properties.length < 2) return null;
  const v = evalStaticExpr(u, constEnv, shadowed);
  if (!v || v.kind !== "obj") return null;
  const entries: Array<readonly [string, string]> = [];
  for (const [k, val] of v.props) {
    if (val.kind !== "prim") return null;
    entries.push([JSON.stringify(k), staticConstToLiteral(val)]);
  }
  return { literal: staticConstToLiteral(v), entries };
}

/**
 * Collapse a static `switch (constDiscriminant)` when ALL cases are static constants
 * and dead cases contain no hoisted `var`/`function` declarations.
 */
function tryCollapseStaticSwitch(
  node: ts.SwitchStatement,
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): string | null {
  const disc = evalStaticExpr(node.expression, constEnv, shadowed);
  if (!disc || disc.kind !== "prim") return null;

  const clauses = node.caseBlock.clauses;
  let matchIdx = -1;
  let defaultIdx = -1;

  for (let i = 0; i < clauses.length; i++) {
    const cl = clauses[i]!;
    if (ts.isDefaultClause(cl)) {
      defaultIdx = i;
    } else {
      const cv = evalStaticExpr(cl.expression, constEnv, shadowed);
      if (!cv || cv.kind !== "prim") return null; // Dynamic case -> bail soundly!
      if (matchIdx === -1 && cv.value === disc.value) {
        matchIdx = i;
      }
    }
  }

  const targetIdx = matchIdx !== -1 ? matchIdx : defaultIdx;

  // Verify no dead clause contains hoisted var/function declarations
  const liveIndices = new Set<number>();
  const collectedStmts: string[] = [];
  if (targetIdx !== -1) {
    outer: for (let i = targetIdx; i < clauses.length; i++) {
      liveIndices.add(i);
      const stmts = clauses[i]!.statements;
      for (const st of stmts) {
        if (ts.isBreakStatement(st)) {
          if (st.label) return null; // Labeled break -> bail soundly
          break outer;
        }
        // Bail if a nested statement contains a break targeting this switch
        if (containsUnlabeledSwitchBreak(st)) return null;
        collectedStmts.push(source.slice(st.getStart(sf), st.getEnd()));
        if (ts.isReturnStatement(st) || ts.isThrowStatement(st)) break outer;
      }
    }
  }

  for (let i = 0; i < clauses.length; i++) {
    if (liveIndices.has(i)) continue;
    for (const st of clauses[i]!.statements) {
      if (containsHoistedDecl(st)) return null;
    }
  }

  return collectedStmts.length === 0 ? "" : `{ ${collectedStmts.join(" ")} }`;
}

function containsUnlabeledSwitchBreak(node: ts.Node): boolean {
  let found = false;
  const walk = (n: ts.Node): void => {
    if (found) return;
    if (ts.isFunctionLike(n) || ts.isSwitchStatement(n) || ts.isIterationStatement(n, false)) return;
    if (ts.isBreakStatement(n) && !n.label) {
      found = true;
      return;
    }
    ts.forEachChild(n, walk);
  };
  ts.forEachChild(node, walk);
  return found;
}

/**
 * Scalarize pure destructuring declarations:
 *   `const { a, b = 10 } = { a: expr1, c: pureExpr }` -> `const a = expr1, b = 10;`
 *   `const [x, y] = [e1, e2]` -> `const x = e1, y = e2;`
 *   `const { host, version } = STATIC_CFG` -> `const host = "api...", version = 2;`
 */
function tryScalarizeDestructuring(
  stmt: ts.VariableStatement,
  sf: ts.SourceFile,
  source: string,
  constEnv: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): string | null {
  if (isExportedStatement(stmt)) return null;
  if (stmt.declarationList.declarations.length !== 1) return null;
  const decl = stmt.declarationList.declarations[0]!;
  if (!decl.initializer) return null;
  const kw =
    (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0
      ? "const"
      : (stmt.declarationList.flags & ts.NodeFlags.Let) !== 0
        ? "let"
        : null;
  if (!kw) return null;

  const init = unwrapParens(decl.initializer);

  // Case A: Object destructuring `const { a, b: alias = 10 } = ...`
  if (ts.isObjectBindingPattern(decl.name)) {
    if (decl.name.elements.length === 0) return null;
    if (decl.name.elements.some((el) => el.dotDotDotToken || !ts.isIdentifier(el.name))) return null;

    // A1: RHS is an object literal
    if (ts.isObjectLiteralExpression(init)) {
      const propExprs = new Map<string, { readonly node: ts.Expression; readonly order: number }>();
      let anyImpureRhs = false;
      for (let idx = 0; idx < init.properties.length; idx++) {
        const p = init.properties[idx]!;
        let k: string;
        let vNode: ts.Expression;
        if (ts.isPropertyAssignment(p)) {
          if (!ts.isIdentifier(p.name) && !ts.isStringLiteral(p.name) && !ts.isNumericLiteral(p.name)) return null;
          k = p.name.text;
          vNode = p.initializer;
        } else if (ts.isShorthandPropertyAssignment(p)) {
          k = p.name.text;
          vNode = p.name;
        } else {
          return null; // Spread/getter -> bail
        }
        if (k === "__proto__") return null;
        // Duplicate key soundness: never drop a side-effecting overwritten property!
        const prev = propExprs.get(k);
        if (prev && !isStaticallyPureExpr(prev.node)) return null;
        if (!isStaticallyPureExpr(vNode)) anyImpureRhs = true;
        propExprs.set(k, { node: vNode, order: idx });
      }
      const usedKeys = new Set<string>();
      const outDecls: string[] = [];
      let lastRhsOrder = -1;
      let sawImpureDefault = false;
      for (const el of decl.name.elements) {
        const key = el.propertyName
          ? (ts.isIdentifier(el.propertyName) || ts.isStringLiteral(el.propertyName) || ts.isNumericLiteral(el.propertyName)
              ? el.propertyName.text
              : null)
          : (el.name as ts.Identifier).text;
        if (key === null) return null;
        usedKeys.add(key);
        const bindName = (el.name as ts.Identifier).text;
        const entry = propExprs.get(key);
        if (!entry) {
          // Prototype key soundness: missing key on Object.prototype (e.g. toString/valueOf) is NOT undefined!
          if (key in Object.prototype) return null;
          if (el.initializer && !isStaticallyPureExpr(el.initializer)) {
            if (anyImpureRhs) return null;
            sawImpureDefault = true;
          }
          outDecls.push(`${bindName} = ${el.initializer ? source.slice(el.initializer.getStart(sf), el.initializer.getEnd()) : "undefined"}`);
        } else {
          // Evaluation order soundness: if RHS has side effects, binding order MUST match RHS order!
          if (anyImpureRhs && entry.order <= lastRhsOrder) return null;
          // Impure default soundness: an impure default on an earlier binding must never run before a later impure RHS!
          if (sawImpureDefault && !isStaticallyPureExpr(entry.node)) return null;
          lastRhsOrder = entry.order;
          const valSrc = source.slice(entry.node.getStart(sf), entry.node.getEnd());
          if (!el.initializer) {
            outDecls.push(`${bindName} = ${valSrc}`);
          } else {
            if (!isStaticallyPureExpr(el.initializer)) {
              if (anyImpureRhs) return null;
              sawImpureDefault = true;
            }
            const defSrc = source.slice(el.initializer.getStart(sf), el.initializer.getEnd());
            outDecls.push(`${bindName} = ((__ak_dv) => __ak_dv === undefined ? (${defSrc}) : __ak_dv)(${valSrc})`);
          }
        }
      }
      // Dropped properties MUST be statically pure so dropping them never loses side effects!
      for (const [k, entry] of propExprs) {
        if (!usedKeys.has(k) && !isStaticallyPureExpr(entry.node)) return null;
      }
      return `${kw} ${outDecls.join(", ")};`;
    }

    // A2: RHS is an immutable static const object (e.g. `const { host, version } = CFG;`)
    if (ts.isIdentifier(init) && !shadowed.has(init.text)) {
      const cv = constEnv.get(init.text);
      if (cv && cv.kind === "obj") {
        const outDecls: string[] = [];
        for (const el of decl.name.elements) {
          const key = el.propertyName
            ? (ts.isIdentifier(el.propertyName) || ts.isStringLiteral(el.propertyName) || ts.isNumericLiteral(el.propertyName)
                ? el.propertyName.text
                : null)
            : (el.name as ts.Identifier).text;
          if (key === null) return null;
          const bindName = (el.name as ts.Identifier).text;
          const val = cv.props.get(key);
          if (!val) {
            if (key in Object.prototype) return null;
            outDecls.push(`${bindName} = ${el.initializer ? source.slice(el.initializer.getStart(sf), el.initializer.getEnd()) : "undefined"}`);
          } else if (val.kind === "prim" && val.value === undefined) {
            outDecls.push(`${bindName} = ${el.initializer ? source.slice(el.initializer.getStart(sf), el.initializer.getEnd()) : "undefined"}`);
          } else if (val.kind === "prim") {
            outDecls.push(`${bindName} = ${staticConstToLiteral(val)}`);
          } else {
            return null; // Don't duplicate non-primitive sub-object
          }
        }
        return `${kw} ${outDecls.join(", ")};`;
      }
    }
  }

  // Case B: Array destructuring `const [x, y = 5] = [e1, e2]`
  if (ts.isArrayBindingPattern(decl.name) && ts.isArrayLiteralExpression(init)) {
    if (decl.name.elements.length === 0) return null;
    if (init.elements.some((el) => ts.isSpreadElement(el) || ts.isOmittedExpression(el))) return null;
    const anyImpureRhs = init.elements.some((el) => !isStaticallyPureExpr(el));
    const outDecls: string[] = [];
    const usedIndices = new Set<number>();
    for (let i = 0; i < decl.name.elements.length; i++) {
      const el = decl.name.elements[i]!;
      if (ts.isOmittedExpression(el)) continue;
      if (el.dotDotDotToken || !ts.isIdentifier(el.name)) return null;
      usedIndices.add(i);
      const bindName = el.name.text;
      const valNode = init.elements[i];
      if (!valNode) {
        if (anyImpureRhs && el.initializer && !isStaticallyPureExpr(el.initializer)) return null;
        outDecls.push(`${bindName} = ${el.initializer ? source.slice(el.initializer.getStart(sf), el.initializer.getEnd()) : "undefined"}`);
      } else {
        const valSrc = source.slice(valNode.getStart(sf), valNode.getEnd());
        if (!el.initializer) {
          outDecls.push(`${bindName} = ${valSrc}`);
        } else {
          // Impure default on earlier element must not run before later impure RHS elements!
          if (anyImpureRhs && !isStaticallyPureExpr(el.initializer)) return null;
          const defSrc = source.slice(el.initializer.getStart(sf), el.initializer.getEnd());
          outDecls.push(`${bindName} = ((__ak_dv) => __ak_dv === undefined ? (${defSrc}) : __ak_dv)(${valSrc})`);
        }
      }
    }
    if (outDecls.length === 0) return null;
    for (let i = 0; i < init.elements.length; i++) {
      if (!usedIndices.has(i) && !isStaticallyPureExpr(init.elements[i]!)) return null;
    }
    return `${kw} ${outDecls.join(", ")};`;
  }

  return null;
}

/** Check whether a statement/block contains hoisted `var` or `function` declarations. */
function containsHoistedDecl(node: ts.Node): boolean {
  let found = false;
  const walk = (n: ts.Node): void => {
    if (found) return;
    if (ts.isFunctionLike(n) && n !== node) return; // Don't cross into nested function scope
    if (ts.isVariableDeclarationList(n) && (n.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0) {
      found = true;
      return;
    }
    if (ts.isFunctionDeclaration(n)) {
      found = true;
      return;
    }
    ts.forEachChild(n, walk);
  };
  walk(node);
  return found;
}

/**
 * Single pass of @alloykit/ts transformations.
 */
async function runTsPass(
  source: string,
  filePath: string,
  options: TsTransformOptions,
  passIndex: number,
): Promise<{ readonly code: string; readonly sites: number; readonly map?: SourceMapV3 } | null> {
  const sf = getSharedSourceFile(filePath, source);

  // Detect `import { comptime } from "@alloykit/comptime"` or `"@alloykit/ts"`
  const comptimeNames = new Set<string>();
  const prunableBindings = new Set<string>();
  for (const stmt of sf.statements) {
    if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
    if (stmt.moduleSpecifier.text !== "@alloykit/comptime" && stmt.moduleSpecifier.text !== "@alloykit/ts") continue;
    const clause = stmt.importClause;
    if (!clause || clause.isTypeOnly || !clause.namedBindings || !ts.isNamedImports(clause.namedBindings)) continue;
    for (const el of clause.namedBindings.elements) {
      if (el.isTypeOnly) continue;
      const orig = el.propertyName ? el.propertyName.text : el.name.text;
      if (orig === "comptime") comptimeNames.add(el.name.text);
    }
  }

  const budgets = getPresetBudgets(options.optimize);
  const { env: constEnv, importedModules: constImportedModules } = collectImmutableConsts(sf, filePath);
  const { factories, inlinables, importedHelperModules } = collectPureHelpers(sf, source, filePath, budgets);
  const fuelFns = collectFuelPureFunctions(sf);
  // Audit #7 D7-3: Track ALL identifiers mutated anywhere in the module so indirect closure/helper
  // mutations (`const clear = () => { x = null; }; if (x != null) { clear(); x?.a; }`) NEVER break flow narrowing!
  const fileMutatedIds = collectMutatedIdentifiers(sf);
  // Collect local TypedArray bindings (`const u = new Uint8Array(...)`) so array-pipeline fusion
  // never bloats TypedArray `.reduce()` with a dead `Array.isArray` guard (always false for TypedArrays!).
  const typedArrayBindings = new Set<string>();
  const collectTypedArrayBindings = (n: ts.Node): void => {
    if (ts.isVariableDeclaration(n) && ts.isIdentifier(n.name) && n.initializer && ts.isNewExpression(n.initializer)) {
      if (ts.isIdentifier(n.initializer.expression) && TYPED_ARRAY_CTORS.has(n.initializer.expression.text)) {
        typedArrayBindings.add(n.name.text);
      }
    }
    ts.forEachChild(n, collectTypedArrayBindings);
  };
  collectTypedArrayBindings(sf);

  const targetProfile = resolveTargetProfile(options.target);
  const edits: TextEdit[] = [];
  const hoistedDecls: string[] = [];
  const comptimeCalls: Array<{ readonly node: ts.CallExpression; readonly fnArg: ts.Expression }> = [];
  let uid = passIndex * 1000;
  let sites = 0;
  let sharedTextEncoderVar: string | null = null;

  // Phase 1 Pass B (ReScript lam_arity): Uncurried arity specialization (runs cleanly before expression walk)
  const uncurryPlan = collectUncurryPlan(sf, source);
  const coveredSpans: Array<{ readonly start: number; readonly end: number }> = [];
  if (uncurryPlan.edits.length > 0) {
    for (const e of uncurryPlan.edits) {
      edits.push(e);
      coveredSpans.push({ start: e.start, end: e.end });
    }
    for (const h of uncurryPlan.hoistedDecls) hoistedDecls.push(h);
    for (const p of uncurryPlan.prunableNames) prunableBindings.add(p);
    sites += uncurryPlan.edits.length;
    options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:uncurry" });
  }

  // Phase 2 Pass B (Flambda unbox_closures): Option-bag worker-wrapper unboxing (all-or-nothing per candidate!)
  const unboxPlan = collectOptionBagUnboxPlan(sf, source, constEnv, coveredSpans);
  if (unboxPlan.edits.length > 0) {
    for (const e of unboxPlan.edits) edits.push(e);
    for (const sp of unboxPlan.coveredSpans) coveredSpans.push(sp);
    sites += unboxPlan.edits.length;
    options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:unboxOptions" });
  }

  const visit = (
    node: ts.Node,
    shadowed: ReadonlySet<string>,
    localConsts: ReadonlyMap<string, StaticConstValue>,
    inFunction = false,
    flowEnv: FlowEnv = new Map(),
  ): void => {
    if (ts.isTypeNode(node)) return;
    const nodeStart = node.getStart(sf);
    const nodeEnd = node.getEnd();
    if (coveredSpans.some((sp) => nodeStart >= sp.start && nodeEnd <= sp.end)) return;
    // If an ancestor expression contains an already-scheduled inner edit (e.g. unboxed call),
    // skip whole-node rewrites on this ancestor and recurse into its children safely!
    if (
      ts.isExpression(node) &&
      coveredSpans.some((sp) => sp.start >= nodeStart && sp.end <= nodeEnd)
    ) {
      const nextInFn = inFunction || ts.isFunctionLike(node);
      ts.forEachChild(node, (child) => visit(child, shadowed, localConsts, nextInFn, flowEnv));
      return;
    }

    // Phase 1 Pass A (ReScript js_pass_tailcall_inline): Self-tail-call elimination -> while (true)
    if (ts.isFunctionDeclaration(node) && node.name && node.body) {
      const tcoRepl = tryEliminateSelfTailCall(node, sf, source, uid++, shadowed);
      if (tcoRepl !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: tcoRepl });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:tailCallElim" });
        return;
      }
    }

    // Phase 1 Pass C (ReScript js_pass_flatten): Statement-level return-IIFE flattening (zero wrapper closure!)
    if (ts.isReturnStatement(node) && inFunction) {
      const flatRepl = tryFlattenReturnIife(node, sf, source, uid++);
      if (flatRepl !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: flatRepl });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:flattenIife" });
        return;
      }
    }

    // Block-level lexical immutable primitive `const` propagation + Wave 7 unreachable-code pruning!
    if (ts.isBlock(node)) {
      const deadTailEdits = collectUnreachableAfterTermEdits(node);
      if (deadTailEdits.length > 0) {
        for (const e of deadTailEdits) edits.push(e);
        sites += deadTailEdits.length;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:deadAfterReturn" });
        return;
      }
      const blockShadow = new Set(extendShadowedScope(node, shadowed));
      const blockLocalNames = extendShadowedScope(node, new Set());
      const blockConsts = new Map(localConsts);
      // Audit #5 F7b: delete ANY binding declared in this block from blockConsts AND blockFlow!
      const blockFlow = new Map(flowEnv);
      for (const name of blockLocalNames) {
        blockConsts.delete(name);
        blockFlow.delete(name);
      }
      for (const stmt of node.statements) {
        visit(stmt, blockShadow, blockConsts, inFunction, blockFlow);
        if (ts.isVariableStatement(stmt) && (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0) {
          for (const d of stmt.declarationList.declarations) {
            if (ts.isIdentifier(d.name) && d.initializer) {
              const v = evalStaticExpr(d.initializer, blockConsts, blockShadow);
              if (v && v.kind === "prim") {
                blockConsts.set(d.name.text, v);
                if (!TOP_LEVEL_BUILTINS.has(d.name.text)) {
                  blockShadow.delete(d.name.text);
                }
              }
            }
          }
        }
      }
      return;
    }

    // 0a. Destructuring scalarization: `const { a, b } = { a: e1, b: e2 }` / `const [x, y] = [e1, e2]` / `const { host } = CFG`
    if (ts.isVariableStatement(node)) {
      const scalarized = tryScalarizeDestructuring(node, sf, source, localConsts, shadowed);
      if (scalarized !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: scalarized });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:destructureScalarize" });
        return;
      }
    }

    // 0a-2. Phase 2 Flow-sensitive shape & tag narrowing (Flambda Simple_value_approx)
    if (flowEnv.size > 0 && ts.isExpression(node)) {
      const narrowed = tryFlowNarrowExpr(node, sf, source, flowEnv, shadowed);
      if (narrowed !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: narrowed });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:flowNarrow" });
        return;
      }
    }

    // 0b. Static `switch (constExpr)` collapsing
    if (ts.isSwitchStatement(node)) {
      const collapsed = tryCollapseStaticSwitch(node, sf, source, localConsts, shadowed);
      if (collapsed !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: collapsed });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:staticSwitch" });
        return;
      }
    }

    // 0c. Boolean & nullish algebra simplification (`!!bool`, `true && x`, `false || x`, `null ?? x`, `c ? true : false`)
    if (
      ts.isPrefixUnaryExpression(node) &&
      node.operator === ts.SyntaxKind.ExclamationToken &&
      ts.isPrefixUnaryExpression(unwrapParens(node.operand)) &&
      (unwrapParens(node.operand) as ts.PrefixUnaryExpression).operator === ts.SyntaxKind.ExclamationToken
    ) {
      const inner = unwrapParens((unwrapParens(node.operand) as ts.PrefixUnaryExpression).operand);
      if (isGuaranteedBooleanExpr(inner)) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `(${source.slice(inner.getStart(sf), inner.getEnd())})` });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:boolAlgebra" });
        return;
      }
    }

    if (ts.isBinaryExpression(node)) {
      const op = node.operatorToken.kind;
      if (
        op === ts.SyntaxKind.AmpersandAmpersandToken ||
        op === ts.SyntaxKind.BarBarToken ||
        op === ts.SyntaxKind.QuestionQuestionToken
      ) {
        const lv = evalStaticExpr(node.left, localConsts, shadowed);
        if (lv && lv.kind === "prim") {
          let repl: string | null = null;
          if (op === ts.SyntaxKind.AmpersandAmpersandToken) {
            repl = lv.value ? `(${source.slice(node.right.getStart(sf), node.right.getEnd())})` : staticConstToLiteral(lv);
          } else if (op === ts.SyntaxKind.BarBarToken) {
            repl = lv.value ? staticConstToLiteral(lv) : `(${source.slice(node.right.getStart(sf), node.right.getEnd())})`;
          } else {
            repl =
              lv.value !== null && lv.value !== undefined
                ? staticConstToLiteral(lv)
                : `(${source.slice(node.right.getStart(sf), node.right.getEnd())})`;
          }
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: repl });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:shortCircuitAlgebra" });
          return;
        }
      }
    }

    // Wave 7 Pass B (Oxc): Boolean-context simplification
    if (ts.isExpression(node)) {
      const boolSimp = trySimplifyBooleanContext(node, sf, source, shadowed);
      if (boolSimp !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: boolSimp });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:boolContext" });
        return;
      }
    }

    // Wave 6 Pass 1 (Oxc chain.rs): Optional-chain folding (incl. full nullish chains)
    if (ts.isPropertyAccessExpression(node) || ts.isElementAccessExpression(node) || ts.isCallExpression(node)) {
      const foldedChain = tryFoldOptionalChain(node, sf, source, localConsts, shadowed);
      if (foldedChain !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: foldedChain });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:optChainFold" });
        return;
      }
    }

    // Wave 6 Pass 4a (Oxc): Dead #private class member removal
    if (ts.isClassDeclaration(node) || ts.isClassExpression(node)) {
      const deadPrivEdits = collectDeadPrivateMemberEdits(node, localConsts, shadowed);
      if (deadPrivEdits.length > 0) {
        for (const e of deadPrivEdits) edits.push(e);
        sites += deadPrivEdits.length;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:deadPrivateMember" });
        return;
      }
    }

    // Wave 6 Pass 4b (SWC): Strip unused trailing ...rest parameter
    if (
      ts.isFunctionDeclaration(node) ||
      ts.isFunctionExpression(node) ||
      ts.isArrowFunction(node) ||
      ts.isMethodDeclaration(node)
    ) {
      const restEdit = tryStripUnusedRestParam(node, sf, source);
      if (restEdit) {
        edits.push(restEdit);
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:unusedRestParam" });
      }
    }

    // Wave 6 Pass 5c (Oxc): Merge identical consecutive terminated switch case bodies
    if (ts.isSwitchStatement(node)) {
      const swMergeEdits = collectSwitchMergeEdits(node, sf, source);
      if (swMergeEdits.length > 0) {
        for (const e of swMergeEdits) edits.push(e);
        sites += swMergeEdits.length;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:switchMergeCases" });
        return;
      }
    }

    // 0d. Fused `Object.entries(obj).filter(...).length` AND `xs.filter(p).length` -> zero-alloc count loop!
    if (
      ts.isPropertyAccessExpression(node) &&
      node.name.text === "length" &&
      ts.isCallExpression(unwrapParens(node.expression))
    ) {
      const innerCall = unwrapParens(node.expression) as ts.CallExpression;
      if (!shadowed.has("Object")) {
        const oeIr = matchObjectEntriesPipeline(innerCall, sf, source, { kind: "count" }, { prefix: "", suffix: ".length" });
        if (oeIr) {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedObjectEntries(oeIr, uid++) });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedEntriesCount" });
          return;
        }
      }
      const pipeIr = matchArrayPipeline(innerCall, sf, source, 1, { kind: "count" }, { prefix: "", suffix: ".length" }, flowEnv);
      if (pipeIr && pipeIr.stages.some((s) => s.kind === "filter" || s.kind === "flatMap")) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++, targetProfile) });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedFilterLength" });
        return;
      }
    }

    // 0e. Fused `xs.filter(p).map(f)[0]` -> short-circuiting first-match loop!
    //     AND static inline lookup object hoisting: `({ a: 1, b: 2 })[k]` -> hoisted module-level table!
    if (
      ts.isElementAccessExpression(node) &&
      !(ts.isBinaryExpression(node.parent) && node.parent.left === node && isAssignmentOp(node.parent.operatorToken.kind))
    ) {
      const idxVal = evalStaticExpr(node.argumentExpression, localConsts, shadowed);
      if (idxVal && idxVal.kind === "prim" && idxVal.value === 0 && ts.isCallExpression(unwrapParens(node.expression))) {
        const innerCall = unwrapParens(node.expression) as ts.CallExpression;
        const pipeIr = matchArrayPipeline(innerCall, sf, source, 1, { kind: "first" }, { prefix: "", suffix: "[0]" }, flowEnv);
        if (pipeIr && pipeIr.stages.some((s) => s.kind === "filter" || s.kind === "flatMap")) {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++, targetProfile) });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedFirst" });
          return;
        }
      }
      const foldedRead = evalStaticExpr(node, localConsts, shadowed);
      if (foldedRead && foldedRead.kind === "prim" && !(typeof foldedRead.value === "string" && foldedRead.value.length > budgets.maxConstStringFoldChars)) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: staticConstToLiteral(foldedRead) });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:constFold" });
        return;
      }
      const primObj = extractStaticPrimitiveObject(node.expression, localConsts, shadowed);
      if (primObj !== null) {
        const id = uid++;
        const tblVar = `__ak_tbl${id}`;
        hoistedDecls.push(`const ${tblVar} = ${primObj.literal};`);
        const keySrc = source.slice(node.argumentExpression.getStart(sf), node.argumentExpression.getEnd());
        const repl =
          primObj.entries.length <= budgets.maxUnrollMembership
            ? emitStaticObjLookupFastPath(primObj.entries, tblVar, keySrc, ts.isIdentifier(unwrapParens(node.argumentExpression)), id)
            : `${tblVar}[${keySrc}]`;
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: repl });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:hoistLookupObj" });
        return;
      }
    }

    // 1. Dead `if (staticConst)` branch elimination (guarded against var/function hoisting!)
    if (ts.isIfStatement(node)) {
      const condVal = evalStaticExpr(node.expression, localConsts, shadowed);
      if (condVal && condVal.kind === "prim") {
        const live = condVal.value ? node.thenStatement : node.elseStatement;
        const dead = condVal.value ? node.elseStatement : node.thenStatement;
        if (!dead || !containsHoistedDecl(dead)) {
          const replacement = live ? source.slice(live.getStart(sf), live.getEnd()) : "";
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:deadBranch" });
          return;
        }
      }
      // Phase 2 Flow-sensitive narrowing: propagate proven facts into `then` and `else` branches!
      // Use whole-file mutated set (Audit #7 D7-3) so bindings mutated via closures/helpers are never narrowed!
      const { thenFacts, elseFacts } = extractConditionFacts(node.expression, shadowed, fileMutatedIds, fileMutatedIds);
      if (thenFacts.size > 0 || elseFacts.size > 0) {
        visit(node.expression, shadowed, localConsts, inFunction, flowEnv);
        const thenFlow = new Map<string, FlowFact>(flowEnv);
        for (const [k, f] of thenFacts) thenFlow.set(k, { ...(thenFlow.get(k) ?? {}), ...f });
        visit(node.thenStatement, shadowed, localConsts, inFunction, thenFlow);
        if (node.elseStatement) {
          const elseFlow = new Map<string, FlowFact>(flowEnv);
          for (const [k, f] of elseFacts) elseFlow.set(k, { ...(elseFlow.get(k) ?? {}), ...f });
          visit(node.elseStatement, shadowed, localConsts, inFunction, elseFlow);
        }
        return;
      }
    }

    // 2. `for (const x of arr.filter(p).map(f)) { body }` loop fusion (never wrap labelled loops!)
    if (ts.isForOfStatement(node) && !node.awaitModifier && !ts.isLabeledStatement(node.parent)) {
      const init = node.initializer;
      const expr = unwrapParens(node.expression);

      // 2b-i. `for (const [k, v] of Object.entries(obj)) { body }` -> own-property for..in loop (zero [[k,v]] allocs!)
      // Guarded against body mutating `obj` (delete/add keys mid-loop would diverge from Object.entries snapshot!)
      if (
        options.optimize !== "size" &&
        !shadowed.has("Object") &&
        ts.isVariableDeclarationList(init) &&
        init.declarations.length === 1 &&
        ts.isArrayBindingPattern(init.declarations[0]!.name) &&
        ts.isCallExpression(expr) &&
        ts.isPropertyAccessExpression(expr.expression) &&
        ts.isIdentifier(expr.expression.expression) &&
        expr.expression.expression.text === "Object" &&
        expr.expression.name.text === "entries" &&
        expr.arguments.length === 1 &&
        !ts.isSpreadElement(expr.arguments[0]!)
      ) {
        const pat = init.declarations[0]!.name;
        const elems = pat.elements;
        if (
          elems.length === 2 &&
          !ts.isOmittedExpression(elems[0]!) &&
          !elems[0]!.dotDotDotToken &&
          !elems[0]!.initializer &&
          ts.isIdentifier(elems[0]!.name) &&
          !ts.isOmittedExpression(elems[1]!) &&
          !elems[1]!.dotDotDotToken &&
          !elems[1]!.initializer &&
          ts.isIdentifier(elems[1]!.name)
        ) {
          const kName = elems[0]!.name.text;
          const vName = elems[1]!.name.text;
          const arg0 = unwrapParens(expr.arguments[0]!);
          let bodyTouchesObjOrMutates = false;
          if (ts.isIdentifier(arg0)) {
            const objIdent = arg0.text;
            const checkBody = (n: ts.Node): void => {
              if (bodyTouchesObjOrMutates) return;
              if (ts.isDeleteExpression(n)) { bodyTouchesObjOrMutates = true; return; }
              if (ts.isIdentifier(n) && n.text === objIdent && isValueIdentifierReference(n)) {
                bodyTouchesObjOrMutates = true;
                return;
              }
              ts.forEachChild(n, checkBody);
            };
            checkBody(node.statement);
          } else if (!ts.isObjectLiteralExpression(arg0)) {
            bodyTouchesObjOrMutates = true;
          }
          if (kName !== vName && !bodyTouchesObjOrMutates) {
            const id = uid++;
            const oVar = `__ak_oe${id}`;
            const kVar = `__ak_ok${id}`;
            const declKw = (init.flags & ts.NodeFlags.Const) !== 0 ? "const" : "let";
            const objSrc = source.slice(expr.arguments[0]!.getStart(sf), expr.arguments[0]!.getEnd());
            const bodySrc = source.slice(node.statement.getStart(sf), node.statement.getEnd());
            const replacement =
              targetProfile.objectEntriesLoop === "keys-indexed"
                ? `{ const ${oVar} = ${objSrc}; const __ak_ks${id} = Object.keys(${oVar}); for (let __ak_ki${id} = 0, __ak_kn${id} = __ak_ks${id}.length; __ak_ki${id} < __ak_kn${id}; __ak_ki${id}++) { const ${kVar} = __ak_ks${id}[__ak_ki${id}]; ${declKw} ${kName} = ${kVar}, ${vName} = ${oVar}[${kVar}]; ${bodySrc} } }`
                : `{ const ${oVar} = ${objSrc}; if (${oVar} == null) Object.entries(${oVar}); for (const ${kVar} in ${oVar}) { if (!Object.prototype.hasOwnProperty.call(${oVar}, ${kVar})) continue; ${declKw} ${kName} = ${kVar}, ${vName} = ${oVar}[${kVar}]; ${bodySrc} } }`;
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement });
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:forOfObjectEntries" });
            return;
          }
        }
      }

      if (
        ts.isVariableDeclarationList(init) &&
        init.declarations.length === 1 &&
        ts.isIdentifier(init.declarations[0]!.name) &&
        ts.isCallExpression(expr)
      ) {
        const pipeIr = matchArrayPipeline(expr, sf, source, 1, undefined, undefined, flowEnv);
        // Never re-lower the generated `else { for (const x of __ak_faN.filter(...)) }` fallback branch across fixpoint passes!
        // Under optimize: "size", only emit for-of fusion when receiver is a known Array (avoids else-fallback bloat).
        if (
          pipeIr &&
          !pipeIr.receiverExpr.startsWith("__ak_fa") &&
          (options.optimize !== "size" || pipeIr.receiverIsKnownArray) &&
          pipeIr.terminal.kind === "collect" &&
          !pipeIr.stages.some((s) => s.kind === "flatMap")
        ) {
          const id = uid++;
          const arrVar = `__ak_fa${id}`;
          const idxVar = `__ak_fi${id}`;
          const lenVar = `__ak_fn${id}`;
          const loopVar = init.declarations[0]!.name.text;
          const declKw = (init.flags & ts.NodeFlags.Const) !== 0 ? "const" : "let";
          const bodySrc = source.slice(node.statement.getStart(sf), node.statement.getEnd());

          // Build stage prelude inside loop body (Audit #7 D7-1: preserve sparse holes on .map-only chains!)
          const hasFilterStage = pipeIr.stages.some((st) => st.kind === "filter");
          let curVar = `__ak_fv${id}`;
          const stageLines: string[] = [`const ${curVar} = ${arrVar}[${idxVar}];`];
          if (hasFilterStage) {
            stageLines.push(`if (${curVar} === undefined && !(${idxVar} in ${arrVar})) continue;`);
            for (let s = 0; s < pipeIr.stages.length; s++) {
              const st = pipeIr.stages[s]!;
              if (st.kind === "filter") {
                stageLines.push(`if (!(${st.bodyExpr.replaceAll(st.param, curVar)})) continue;`);
              } else if (st.kind === "map") {
                const nv = `__ak_fs${id}_${s}`;
                stageLines.push(`const ${nv} = ${st.bodyExpr.replaceAll(st.param, curVar)};`);
                curVar = nv;
              }
            }
            stageLines.push(`${declKw} ${loopVar} = ${curVar};`);
          } else {
            // .map-only: on sparse hole, skip .map callbacks and yield `undefined` to loop body!
            const initVar = curVar;
            const outSlot = `__ak_fo${id}`;
            const mapSteps: string[] = [];
            for (let s = 0; s < pipeIr.stages.length; s++) {
              const st = pipeIr.stages[s]!;
              if (st.kind === "map") {
                const nv = `__ak_fs${id}_${s}`;
                mapSteps.push(`const ${nv} = ${st.bodyExpr.replaceAll(st.param, curVar)};`);
                curVar = nv;
              }
            }
            stageLines.push(
              `let ${outSlot}; if (${initVar} === undefined && !(${idxVar} in ${arrVar})) { ${outSlot} = undefined; } else { ${mapSteps.join(" ")} ${outSlot} = ${curVar}; } ${declKw} ${loopVar} = ${outSlot};`,
            );
          }
          const fastLoop = `for (let ${idxVar} = 0, ${lenVar} = ${arrVar}.length; ${idxVar} < ${lenVar}; ${idxVar}++) { ${stageLines.join(" ")} ${bodySrc} }`;
          const fallbackExpr = pipeIr.originalExpr.replace("__AK_RECV__", arrVar);
          const fallbackLoop = `for (${declKw} ${loopVar} of ${fallbackExpr}) ${bodySrc}`;
          const replacement = pipeIr.receiverIsKnownArray
            ? `{ const ${arrVar} = ${pipeIr.receiverExpr}; ${fastLoop} }`
            : `{ const ${arrVar} = ${pipeIr.receiverExpr}; if (Array.isArray(${arrVar})) { ${fastLoop} } else { ${fallbackLoop} } }`;
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:forOfFusion" });
          return;
        }
      }
    }

    // 3. Static ternary `staticConst ? a : b` elimination & boolean ternary simplification
    if (ts.isConditionalExpression(node)) {
      const condVal = evalStaticExpr(node.condition, localConsts, shadowed);
      if (condVal && condVal.kind === "prim") {
        const live = condVal.value ? node.whenTrue : node.whenFalse;
        edits.push({
          start: node.getStart(sf),
          end: node.getEnd(),
          replacement: `(${source.slice(live.getStart(sf), live.getEnd())})`,
        });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:deadTernary" });
        return;
      }
      const wt = unwrapParens(node.whenTrue);
      const wf = unwrapParens(node.whenFalse);
      if (wt.kind === ts.SyntaxKind.TrueKeyword && wf.kind === ts.SyntaxKind.FalseKeyword && isGuaranteedBooleanExpr(node.condition)) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `(${source.slice(node.condition.getStart(sf), node.condition.getEnd())})` });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:boolTernary" });
        return;
      }
      if (wt.kind === ts.SyntaxKind.FalseKeyword && wf.kind === ts.SyntaxKind.TrueKeyword) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `(!(${source.slice(node.condition.getStart(sf), node.condition.getEnd())}))` });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:boolTernary" });
        return;
      }
    }

    // 4. Container-fused `new Set(xs.filter/map(...))` & `new Map(xs.filter/map(x => [k, v]))`
    //    AND static `new RegExp("lit", "flags")` -> regex literal!
    if (ts.isNewExpression(node) && ts.isIdentifier(node.expression) && !shadowed.has(node.expression.text)) {
      const ctor = node.expression.text;
      const args = node.arguments ?? [];

      if ((ctor === "Set" || ctor === "Map") && args.length === 1) {
        const inner = unwrapParens(args[0]!);
        if (ts.isCallExpression(inner)) {
          if (ctor === "Map" && !shadowed.has("Object")) {
            const oeIr = matchObjectEntriesPipeline(inner, sf, source, { kind: "toMap" }, { prefix: "new Map(", suffix: ")" });
            if (oeIr) {
              edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedObjectEntries(oeIr, uid++) });
              sites++;
              options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedEntriesMap" });
              return;
            }
          }
          const pipeIr = matchArrayPipeline(
            inner,
            sf,
            source,
            1,
            { kind: ctor === "Set" ? "toSet" : "toMap" },
            { prefix: `new ${ctor}(`, suffix: ")" },
          );
          if (pipeIr) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++, targetProfile) });
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: `ts:fusedNew${ctor}` });
            return;
          }
        }
      }

      // Phase 1 Pass D (Flambda LICM + /*#__PURE__*/): hoist stateless `new TextEncoder()` out of handlers/loops
      if (isHoistableNewTextEncoder(node, shadowed, inFunction)) {
        if (!sharedTextEncoderVar) {
          sharedTextEncoderVar = `__ak_te${uid++}`;
          hoistedDecls.push(`const ${sharedTextEncoderVar} = /*#__PURE__*/ new TextEncoder();`);
        }
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: sharedTextEncoderVar });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:licmTextEncoder" });
        return;
      }

      // `new RegExp("^[a-z]+$", "i")` -> /^[a-z]+$/i (stateless validated literal!)
      if (ctor === "RegExp" && (args.length === 1 || args.length === 2)) {
        const pat = evalStaticExpr(args[0]!, localConsts, shadowed);
        const flg = args.length === 2 ? evalStaticExpr(args[1]!, localConsts, shadowed) : { kind: "prim" as const, value: "" };
        if (pat && pat.kind === "prim" && typeof pat.value === "string" && flg && flg.kind === "prim" && typeof flg.value === "string") {
          try {
            const compiled = new RegExp(pat.value, flg.value);
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: compiled.toString() });
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:staticRegExp" });
            return;
          } catch {
            // Invalid regex syntax -> preserve runtime throw behavior!
          }
        }
      }
    }

    // Wave 6 Pass 7 (Bun AOT-inspired): Fuel-bounded pure evaluation of [...gen(staticArgs)]
    if (ts.isArrayLiteralExpression(node) && node.elements.length === 1 && ts.isSpreadElement(node.elements[0]!)) {
      const fuelHit = tryFuelEvaluateExpr(node, fuelFns, constEnv, localConsts, shadowed);
      if (fuelHit !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: fuelHit.literal });
        prunableBindings.add(fuelHit.fnName);
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fuelPureEval" });
        return;
      }
    }

    // Wave 6 Pass 3 (SWC / Bun AOT): Large pure static literal (>= 1 KB) -> JSON.parse(...)
    if (ts.isObjectLiteralExpression(node) || ts.isArrayLiteralExpression(node)) {
      const jsonParseRepl = tryLowerLargeJsonLiteral(node, shadowed);
      if (jsonParseRepl !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: jsonParseRepl });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:jsonParseLiteral" });
        return;
      }
    }

    // 4b. Static array spread scalarization: `[...STATIC_ARR, x]` (flat primitive arrays only!)
    if (ts.isArrayLiteralExpression(node) && node.elements.some((el) => ts.isSpreadElement(el))) {
      let hasStaticSpread = false;
      const expanded: string[] = [];
      for (const el of node.elements) {
        if (ts.isSpreadElement(el)) {
          const sp = evalStaticExpr(el.expression, localConsts, shadowed);
          if (sp && sp.kind === "arr" && isFlatPrimitiveContainer(sp)) {
            hasStaticSpread = true;
            for (const it of sp.items) expanded.push(staticConstToLiteral(it));
          } else {
            expanded.push(source.slice(el.getStart(sf), el.getEnd()));
          }
        } else {
          expanded.push(source.slice(el.getStart(sf), el.getEnd()));
        }
      }
      if (hasStaticSpread) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `[${expanded.join(", ")}]` });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:arraySpreadScalarize" });
        return;
      }
    }

    // 5. Monomorphic object spread scalarization: `{ ...STATIC_OBJ, x: 1 }`
    if (ts.isObjectLiteralExpression(node) && node.properties.some((p) => ts.isSpreadAssignment(p))) {
      let hasStaticSpread = false;
      const expanded: string[] = [];
      let allOk = true;
      for (const p of node.properties) {
        if (ts.isSpreadAssignment(p)) {
          const sp = evalStaticExpr(p.expression, localConsts, shadowed);
          if (sp && sp.kind === "obj" && isFlatPrimitiveContainer(sp)) {
            hasStaticSpread = true;
            for (const [k, v] of sp.props) {
              expanded.push(`${JSON.stringify(k)}: ${staticConstToLiteral(v)}`);
            }
          } else {
            expanded.push(source.slice(p.getStart(sf), p.getEnd()));
          }
        } else {
          expanded.push(source.slice(p.getStart(sf), p.getEnd()));
        }
      }
      if (hasStaticSpread && allOk) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `({ ${expanded.join(", ")} })` });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:spreadScalarize" });
        return;
      }
    }

    // 6. Static property/element reads from immutable consts & template-literal folding
    if (
      (ts.isPropertyAccessExpression(node) ||
        ts.isElementAccessExpression(node) ||
        ts.isTemplateExpression(node) ||
        ts.isBinaryExpression(node)) &&
      // Do NOT rewrite the LHS of an assignment or callee of a method call
      !(ts.isCallExpression(node.parent) && node.parent.expression === node) &&
      !(ts.isBinaryExpression(node.parent) && node.parent.left === node && isAssignmentOp(node.parent.operatorToken.kind))
    ) {
      const folded = evalStaticExpr(node, localConsts, shadowed);
      if (folded && folded.kind === "prim" && !(typeof folded.value === "string" && folded.value.length > budgets.maxConstStringFoldChars)) {
        // Only fold if it actually simplifies (not a plain literal) and avoids duplicating large strings (CSS/HTML/SVG!)
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: staticConstToLiteral(folded) });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:constFold" });
        return;
      }
    }

    // Partial template folding: `https://${HOST}/v${VER}/users/${id}` -> `https://api.example.com/v2/users/${id}`
    if (ts.isTemplateExpression(node)) {
      let anyFolded = false;
      let acc = node.head.rawText ?? node.head.text;
      const parts: string[] = [];
      for (const sp of node.templateSpans) {
        const v = evalStaticExpr(sp.expression, localConsts, shadowed);
        const litRaw = sp.literal.rawText ?? sp.literal.text;
        if (v && v.kind === "prim" && !(typeof v.value === "string" && v.value.length > 128)) {
          anyFolded = true;
          const escaped = String(v.value).replace(/\\/g, "\\\\").replace(/`/g, "\\`").replace(/\$\{/g, "\\${");
          acc += escaped + litRaw;
        } else {
          parts.push(`${acc}${"${"}${source.slice(sp.expression.getStart(sf), sp.expression.getEnd())}${"}"}`);
          acc = litRaw;
        }
      }
      if (anyFolded) {
        const replacement = `\`${parts.join("")}${acc}\``;
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:templatePartialFold" });
        return;
      }
    }

    const isScopeNode =
      ts.isFunctionLike(node) ||
      ts.isBlock(node) ||
      ts.isCatchClause(node) ||
      ts.isForStatement(node) ||
      ts.isForOfStatement(node) ||
      ts.isForInStatement(node);
    const nextShadow = isScopeNode ? extendShadowedScope(node, shadowed) : shadowed;
    let nextConsts = localConsts;
    if (isScopeNode && nextShadow !== shadowed) {
      const fnConsts = new Map(localConsts);
      for (const s of extendShadowedScope(node, new Set())) fnConsts.delete(s);
      nextConsts = fnConsts;
    }

    if (ts.isCallExpression(node)) {
      // Wave 6 Pass 2 (Oxc inline.rs): IIFE parameter specialization & unwrapping
      const iifeRepl = tryInlineIife(node, sf, source, localConsts, shadowed);
      if (iifeRepl !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: iifeRepl });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:iifeInline" });
        return;
      }

      // Wave 6 Pass 5a/5b (Oxc replace_known_methods.rs): Partial array .join() & static .concat()
      const joinRepl = tryFoldPartialArrayJoin(node, sf, source, localConsts, shadowed);
      if (joinRepl !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: joinRepl });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:partialJoinFold" });
        return;
      }
      const concatRepl = tryFoldArrayConcat(node, sf, source, localConsts, shadowed);
      if (concatRepl !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: concatRepl });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:concatFold" });
        return;
      }

      const arrayOfRepl = tryFoldArrayOf(node, sf, source, shadowed);
      if (arrayOfRepl !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: arrayOfRepl });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:arrayOfFold" });
        return;
      }

      // Wave 6 Pass 7 (Bun AOT-inspired): Fuel-bounded pure evaluation of static local calls & iterator chains
      const fuelCallHit = tryFuelEvaluateExpr(node, fuelFns, constEnv, localConsts, shadowed);
      if (fuelCallHit !== null) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: fuelCallHit.literal });
        prunableBindings.add(fuelCallHit.fnName);
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fuelPureEval" });
        return;
      }

      // 7. Explicit comptime(() => expr)
      if (
        ts.isIdentifier(node.expression) &&
        comptimeNames.has(node.expression.text) &&
        !shadowed.has(node.expression.text) &&
        node.arguments.length === 1
      ) {
        comptimeCalls.push({ node, fnArg: node.arguments[0]! });
        return;
      }

      // 7b. Fused `Math.max(...xs.map/filter(...))` & `Math.min(...xs.map/filter(...))`
      if (
        !shadowed.has("Math") &&
        ts.isPropertyAccessExpression(node.expression) &&
        ts.isIdentifier(node.expression.expression) &&
        node.expression.expression.text === "Math" &&
        (node.expression.name.text === "max" || node.expression.name.text === "min") &&
        node.arguments.length === 1 &&
        ts.isSpreadElement(node.arguments[0]!)
      ) {
        const inner = unwrapParens(node.arguments[0]!.expression);
        if (ts.isCallExpression(inner)) {
          const op = node.expression.name.text as "max" | "min";
          const pipeIr = matchArrayPipeline(inner, sf, source, 1, { kind: "mathExtreme", op }, {
            prefix: `Math.${op}(...`,
            suffix: ")",
          });
          if (pipeIr) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++, targetProfile) });
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: `ts:fusedMath${op}` });
            return;
          }
        }
      }

      // 7c. Fused `xs.filter(p).map(f).at(0)` -> short-circuit first; `xs.filter(p).map(f).slice(0, K)` -> early-exit take!
      if (ts.isPropertyAccessExpression(node.expression) && ts.isCallExpression(unwrapParens(node.expression.expression))) {
        const m = node.expression.name.text;
        const innerCall = unwrapParens(node.expression.expression) as ts.CallExpression;
        if (m === "at" && node.arguments.length === 1) {
          const idxVal = evalStaticExpr(node.arguments[0]!, localConsts, shadowed);
          if (idxVal && idxVal.kind === "prim" && idxVal.value === 0) {
            const pipeIr = matchArrayPipeline(innerCall, sf, source, 1, { kind: "first" }, { prefix: "", suffix: ".at(0)" });
            if (pipeIr && pipeIr.stages.some((s) => s.kind === "filter" || s.kind === "flatMap")) {
              edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++, targetProfile) });
              sites++;
              options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedAt0" });
              return;
            }
          }
        } else if (m === "slice" && node.arguments.length === 2) {
          const startVal = evalStaticExpr(node.arguments[0]!, localConsts, shadowed);
          const endVal = evalStaticExpr(node.arguments[1]!, localConsts, shadowed);
          if (
            startVal && startVal.kind === "prim" && startVal.value === 0 &&
            endVal && endVal.kind === "prim" && typeof endVal.value === "number" &&
            Number.isInteger(endVal.value) && endVal.value >= 0
          ) {
            const pipeIr = matchArrayPipeline(
              innerCall,
              sf,
              source,
              1,
              { kind: "take", limit: endVal.value },
              { prefix: "", suffix: `.slice(0, ${endVal.value})` },
            );
            if (pipeIr && pipeIr.stages.some((s) => s.kind === "filter" || s.kind === "flatMap")) {
              edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++, targetProfile) });
              sites++;
              options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedTake" });
              return;
            }
          }
        }
      }

      // 7d. `Object.assign({}, STATIC_A, { x: 1 })` -> single monomorphic object literal!
      if (
        !shadowed.has("Object") &&
        ts.isPropertyAccessExpression(node.expression) &&
        ts.isIdentifier(node.expression.expression) &&
        node.expression.expression.text === "Object" &&
        node.expression.name.text === "assign" &&
        node.arguments.length >= 2 &&
        ts.isObjectLiteralExpression(unwrapParens(node.arguments[0]!)) &&
        (unwrapParens(node.arguments[0]!) as ts.ObjectLiteralExpression).properties.length === 0
      ) {
        const expandedProps: string[] = [];
        let ok = true;
        for (let i = 1; i < node.arguments.length; i++) {
          const arg = unwrapParens(node.arguments[i]!);
          if (ts.isSpreadElement(arg)) { ok = false; break; }
          const sv = evalStaticExpr(arg, localConsts, shadowed);
          if (sv && sv.kind === "obj" && isFlatPrimitiveContainer(sv)) {
            for (const [k, v] of sv.props) expandedProps.push(`${JSON.stringify(k)}: ${staticConstToLiteral(v)}`);
          } else if (ts.isObjectLiteralExpression(arg) && arg.properties.every((p) => ts.isPropertyAssignment(p) || ts.isShorthandPropertyAssignment(p))) {
            for (const p of arg.properties) expandedProps.push(source.slice(p.getStart(sf), p.getEnd()));
          } else {
            ok = false;
            break;
          }
        }
        if (ok && expandedProps.length > 0) {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `({ ${expandedProps.join(", ")} })` });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:objectAssignScalarize" });
          return;
        }
      }

      // 7e. Pure IIFE beta-reduction: `((p1) => expr)(lit)` -> `expr[p1:=lit]` (cleans up cross-pass IIFEs!)
      if (!ts.isPropertyAccessExpression(node.expression) && !ts.isIdentifier(node.expression)) {
        const callee = unwrapParens(node.expression);
        if (
          ts.isArrowFunction(callee) &&
          !callee.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword) &&
          !callee.asteriskToken &&
          !ts.isBlock(callee.body) &&
          callee.parameters.length === node.arguments.length &&
          callee.parameters.length > 0 &&
          callee.parameters.every((p) => !p.dotDotDotToken && !p.initializer && ts.isIdentifier(p.name)) &&
          node.arguments.every((a) => isSimpleLiteralExpr(a)) &&
          isStaticallyPureExpr(callee.body)
        ) {
          const bMap = new Map<string, string>();
          for (let i = 0; i < callee.parameters.length; i++) {
            const pn = (callee.parameters[i]!.name as ts.Identifier).text;
            const a = node.arguments[i]!;
            bMap.set(pn, `(${source.slice(a.getStart(sf), a.getEnd())})`);
          }
          const reduced = parameterizePureExpr(callee.body, sf, source, bMap);
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `(${reduced})` });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:betaReduce" });
          return;
        }
      }

      // 7f. Static `new TextEncoder().encode("static string")` -> `new Uint8Array([...bytes])`!
      if (
        !shadowed.has("TextEncoder") &&
        !shadowed.has("Uint8Array") &&
        ts.isPropertyAccessExpression(node.expression) &&
        node.expression.name.text === "encode" &&
        node.arguments.length === 1
      ) {
        const recv = unwrapParens(node.expression.expression);
        if (
          ts.isNewExpression(recv) &&
          ts.isIdentifier(recv.expression) &&
          recv.expression.text === "TextEncoder" &&
          (!recv.arguments || recv.arguments.length === 0)
        ) {
          const strVal = evalStaticExpr(node.arguments[0]!, localConsts, shadowed);
          if (strVal && strVal.kind === "prim" && typeof strVal.value === "string") {
            const bytes = new TextEncoder().encode(strVal.value);
            // workerd Exp 1: hoisted /*#__PURE__*/ new Uint8Array([...]) + .slice() is 1.38x faster
            // than inline new Uint8Array([...]), returns a fresh mutable buffer, and is STARTUP_SNAPSHOT-safe!
            const u8Var = `__ak_u8_${uid++}`;
            hoistedDecls.push(`const ${u8Var} = /*#__PURE__*/ new Uint8Array([${Array.from(bytes).join(", ")}]);`);
            edits.push({
              start: node.getStart(sf),
              end: node.getEnd(),
              replacement: `${u8Var}.slice()`,
            });
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:staticTextEncoder" });
            return;
          }
        }
      }

      // 8. Container-fused `Object.fromEntries(Object.entries(obj).filter/map(...))` AND `Object.fromEntries(xs.filter/map(x => [k, v]))`
      if (
        !shadowed.has("Object") &&
        ts.isPropertyAccessExpression(node.expression) &&
        ts.isIdentifier(node.expression.expression) &&
        node.expression.expression.text === "Object" &&
        node.expression.name.text === "fromEntries" &&
        node.arguments.length === 1
      ) {
        const inner = unwrapParens(node.arguments[0]!);
        if (ts.isCallExpression(inner)) {
          const oeIr = matchObjectEntriesPipeline(inner, sf, source, { kind: "toObject" }, {
            prefix: "Object.fromEntries(",
            suffix: ")",
          });
          if (oeIr) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedObjectEntries(oeIr, uid++) });
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedEntriesFromEntries" });
            return;
          }
          const pipeIr = matchArrayPipeline(inner, sf, source, 1, { kind: "toObject" }, {
            prefix: "Object.fromEntries(",
            suffix: ")",
          });
          if (pipeIr) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++, targetProfile) });
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedFromEntries" });
            return;
          }
        }
      }

      // 9. Static membership specialization:
      //    `["GET", "POST"].includes(x)`, `STATIC_ROLES.includes(x)`, `new Set(["a", "b"]).has(x)`
      if (ts.isPropertyAccessExpression(node.expression) && node.arguments.length === 1) {
        const method = node.expression.name.text;
        const recv = unwrapParens(node.expression.expression);
        let staticItems: string[] | null = null;

        // 9a. Static `new Map([[k, v], ...]).get(key)` & `.has(key)` (primitive values only!)
        if (
          (method === "get" || method === "has") &&
          ts.isNewExpression(recv) &&
          ts.isIdentifier(recv.expression) &&
          recv.expression.text === "Map" &&
          !shadowed.has("Map") &&
          recv.arguments?.length === 1
        ) {
          const mapEntries = extractStaticPrimitiveMapEntries(recv.arguments[0]!, localConsts, shadowed);
          if (mapEntries) {
            const targetArg = node.arguments[0]!;
            const targetSrc = source.slice(targetArg.getStart(sf), targetArg.getEnd());
            const id = uid++;
            if (method === "has") {
              const keys = mapEntries.map(([k]) => k);
              if (keys.length <= budgets.maxUnrollMembership) {
                edits.push({
                  start: node.getStart(sf),
                  end: node.getEnd(),
                  replacement: emitStaticIncludesUnroll(keys, targetSrc, ts.isIdentifier(unwrapParens(targetArg)), id),
                });
              } else {
                const setVar = `__ak_set${id}`;
                hoistedDecls.push(`const ${setVar} = /*#__PURE__*/ new Set([${keys.join(", ")}]);`);
                edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${setVar}.has(${targetSrc})` });
              }
            } else if (mapEntries.length <= budgets.maxUnrollMembership) {
              edits.push({
                start: node.getStart(sf),
                end: node.getEnd(),
                replacement: emitStaticMapGetUnroll(mapEntries, targetSrc, ts.isIdentifier(unwrapParens(targetArg)), id),
              });
            } else {
              const mapVar = `__ak_map${id}`;
              hoistedDecls.push(`const ${mapVar} = /*#__PURE__*/ new Map([${mapEntries.map(([k, v]) => `[${k}, ${v}]`).join(", ")}]);`);
              edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${mapVar}.get(${targetSrc})` });
            }
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: `ts:staticMap${method}` });
            return;
          }
        }

        if (method === "includes") {
          staticItems = extractStaticPrimitiveList(recv, localConsts, shadowed);
        } else if (
          method === "has" &&
          ts.isNewExpression(recv) &&
          ts.isIdentifier(recv.expression) &&
          recv.expression.text === "Set" &&
          !shadowed.has("Set") &&
          recv.arguments?.length === 1
        ) {
          staticItems = extractStaticPrimitiveList(recv.arguments[0]!, localConsts, shadowed);
        }

        if (staticItems && !ts.isSpreadElement(node.arguments[0]!)) {
          const targetArg = node.arguments[0]!;
          const targetSrc = source.slice(targetArg.getStart(sf), targetArg.getEnd());
          const id = uid++;
          if (staticItems.length <= budgets.maxUnrollMembership) {
            const replacement = emitStaticIncludesUnroll(
              staticItems,
              targetSrc,
              ts.isIdentifier(unwrapParens(targetArg)),
              id,
            );
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement });
          } else {
            const setVar = `__ak_set${id}`;
            hoistedDecls.push(`const ${setVar} = /*#__PURE__*/ new Set([${staticItems.join(", ")}]);`);
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${setVar}.has(${targetSrc})` });
          }
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:staticMembership" });
          return;
        }
      }

      // 9b. Static JSON.stringify(constObj) / Math.*(constArgs) / static String ops / static array.join()
      const staticCallVal = evalStaticExpr(node, localConsts, shadowed);
      if (staticCallVal && (staticCallVal.kind === "prim" || staticCallVal.kind === "arr")) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: staticConstToLiteral(staticCallVal) });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:staticCallFold" });
        return;
      }

      // 9c. Zero-tuple `Object.entries(obj).filter/map(([k, v]) => ...)` fusion!
      if (!shadowed.has("Object")) {
        const oeIr = matchObjectEntriesPipeline(node, sf, source, { kind: "collect" });
        if (oeIr) {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedObjectEntries(oeIr, uid++) });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:fusedObjectEntries" });
          return;
        }
      }

      // 10. Pure array pipeline fusion (>= 2 stages, OR single-stage .reduce() which is ~4.2x faster!)
      // Skip when receiver is a known local TypedArray (Array.isArray is always false for TypedArrays!)
      const isSingleReduce =
        ts.isPropertyAccessExpression(node.expression) && node.expression.name.text === "reduce";
      const pipeIr = matchArrayPipeline(node, sf, source, isSingleReduce ? 1 : 2, undefined, undefined, flowEnv);
      // Never re-lower `ts:forOfFusion`'s dead `else { for (const x of __ak_faN.filter(...)) }` branch!
      // Under optimize: "size", skip code-expanding fallback array pipelines unless receiver is proven Array!
      if (
        pipeIr &&
        !pipeIr.receiverExpr.startsWith("__ak_fa") &&
        !typedArrayBindings.has(pipeIr.receiverExpr) &&
        (options.optimize !== "size" || pipeIr.receiverIsKnownArray)
      ) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++, targetProfile) });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:arrayPipeline" });
        return;
      }

      // 11. Static Object.keys/values/entries(...) folding
      if (!shadowed.has("Object")) {
        const objFold = matchStaticObjectFold(node, sf, source, localConsts, shadowed);
        if (objFold !== null) {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: objFold });
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:objectFold" });
          return;
        }
      }

      // 12. Pure curried factory specialization: makeThreshold(18) -> (x) => x >= 18
      if (
        ts.isIdentifier(node.expression) &&
        !shadowed.has(node.expression.text) &&
        factories.has(node.expression.text)
      ) {
        const f = factories.get(node.expression.text)!;
        const hygieneOk = ![...f.freeVars].some((fv) => shadowed.has(fv));
        if (hygieneOk && node.arguments.length === f.outerParams.length && node.arguments.every((a) => isSimpleLiteralExpr(a))) {
          const map = new Map<string, string>();
          for (let i = 0; i < f.outerParams.length; i++) {
            const a = node.arguments[i]!;
            map.set(f.outerParams[i]!, `(${source.slice(a.getStart(sf), a.getEnd())})`);
          }
          const specialized = parameterizePureExpr(f.innerFn, sf, source, map);
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `(${specialized})` });
          prunableBindings.add(f.name);
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: `ts:curriedFactory:${f.name}` });
          return;
        }
      }

      // 13. Pure small-function inlining & call-site partial evaluation (strict CBV single-eval guard!)
      if (
        ts.isIdentifier(node.expression) &&
        !shadowed.has(node.expression.text) &&
        inlinables.has(node.expression.text)
      ) {
        const h = inlinables.get(node.expression.text)!;
        const hygieneOk = ![...h.freeVars].some((fv) => shadowed.has(fv));
        if (hygieneOk && node.arguments.length === h.params.length && !node.arguments.some((a) => ts.isSpreadElement(a))) {
          const map = new Map<string, string>();
          const tempParams: string[] = [];
          const tempArgs: string[] = [];
          const sideEffectPre: string[] = [];
          const id = uid++;

          // If ANY argument is impure, bind ALL non-literal args eagerly left-to-right
          // (prevents short-circuit drop AND argument evaluation reordering under CBV!).
          const anyImpureArg = node.arguments.some((a) => !isStaticallyPureExpr(a));

          for (let i = 0; i < h.params.length; i++) {
            const pName = h.params[i]!;
            const arg = node.arguments[i]!;
            const foldedArg = evalStaticExpr(arg, localConsts, shadowed);
            const argSrc = foldedArg && foldedArg.kind === "prim"
              ? staticConstToLiteral(foldedArg)
              : source.slice(arg.getStart(sf), arg.getEnd());
            const uses = h.paramUses.get(pName) ?? 0;

            if (uses === 0) {
              if (anyImpureArg && !foldedArg && !isSimpleLiteralExpr(arg)) {
                const tmp = `__ak_p${id}_${i}`;
                tempParams.push(tmp);
                tempArgs.push(argSrc);
              }
            } else if (
              (foldedArg && foldedArg.kind === "prim") ||
              isSimpleLiteralExpr(arg) ||
              (!anyImpureArg && (uses === 1 || isSimpleIdentOrLiteral(arg)))
            ) {
              map.set(pName, `(${argSrc})`);
            } else {
              // Non-trivial or impure arg -> bind strictly once left-to-right (CBV soundness!)
              const tmp = `__ak_p${id}_${i}`;
              tempParams.push(tmp);
              tempArgs.push(argSrc);
              map.set(pName, tmp);
            }
          }

          let inlined = parameterizePureExpr(h.bodyExpr, h.bodySf, h.bodySource, map);
          if (sideEffectPre.length > 0) {
            inlined = `(${sideEffectPre.join(", ")}, (${inlined}))`;
          }
          const replacement =
            tempParams.length > 0
              ? `(((${tempParams.join(", ")}) => (${inlined}))(${tempArgs.join(", ")}))`
              : `(${inlined})`;

          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement });
          prunableBindings.add(h.name);
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: `ts:inline:${h.name}` });
          return;
        }
      }
    }

    // Drop shadowed/mutated identifiers from flowEnv when crossing a new scope
    let nextFlow = flowEnv;
    if (nextFlow.size > 0 && (ts.isFunctionLike(node) || nextShadow !== shadowed)) {
      if (ts.isFunctionLike(node)) {
        nextFlow = new Map();
      } else {
        const filtered = new Map<string, FlowFact>();
        for (const [k, v] of nextFlow) {
          if (!nextShadow.has(k)) filtered.set(k, v);
        }
        nextFlow = filtered;
      }
    }
    const nextInFn = inFunction || ts.isFunctionLike(node);
    ts.forEachChild(node, (child) => visit(child, nextShadow, nextConsts, nextInFn, nextFlow));
  };

  // Seed initial `shadowed` with any top-level declarations/imports that shadow JS/Web global builtins
  // (e.g. `const URL = ...`, `import { URL } from "node:url"`, `const Uint8Array = ...`, `const JSON = ...`)
  const TOP_LEVEL_BUILTINS = new Set([
    "URL", "JSON", "Math", "TextEncoder", "Uint8Array", "Set", "Map", "Object", "Array",
    "Number", "String", "Boolean", "RegExp", "parseInt", "parseFloat",
    "encodeURIComponent", "decodeURIComponent", "btoa", "atob", "Infinity", "NaN", "undefined",
  ]);
  const topLevelShadowedBuiltins = new Set<string>();
  const collectTopNames = (b: ts.BindingName): void => {
    if (ts.isIdentifier(b)) { if (TOP_LEVEL_BUILTINS.has(b.text)) topLevelShadowedBuiltins.add(b.text); }
    else for (const el of b.elements) if (ts.isBindingElement(el)) collectTopNames(el.name);
  };
  for (const stmt of sf.statements) {
    if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) collectTopNames(d.name);
    } else if ((ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) && stmt.name) {
      if (TOP_LEVEL_BUILTINS.has(stmt.name.text)) topLevelShadowedBuiltins.add(stmt.name.text);
    } else if (ts.isImportDeclaration(stmt) && stmt.importClause && !stmt.importClause.isTypeOnly) {
      if (stmt.importClause.name && TOP_LEVEL_BUILTINS.has(stmt.importClause.name.text)) {
        topLevelShadowedBuiltins.add(stmt.importClause.name.text);
      }
      const nb = stmt.importClause.namedBindings;
      if (nb && ts.isNamespaceImport(nb) && TOP_LEVEL_BUILTINS.has(nb.name.text)) {
        topLevelShadowedBuiltins.add(nb.name.text);
      } else if (nb && ts.isNamedImports(nb)) {
        for (const el of nb.elements) {
          if (!el.isTypeOnly && TOP_LEVEL_BUILTINS.has(el.name.text)) topLevelShadowedBuiltins.add(el.name.text);
        }
      }
    }
  }

  visit(sf, topLevelShadowedBuiltins, constEnv);

  // Evaluate explicit comptime(() => ...) calls at build time via @alloykit/core
  for (const c of comptimeCalls) {
    try {
      const thunk = await evaluateExpressionSlice(sf, source, filePath, c.fnArg);
      if (typeof thunk !== "function") {
        throw new AlloyTsUnsupportedError("comptime() argument must evaluate to a zero-argument function");
      }
      const value = (thunk as () => unknown)();
      const serialized = serializeComptimeValue(value);
      edits.push({ start: c.node.getStart(sf), end: c.node.getEnd(), replacement: serialized });
      sites++;
      options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:comptime" });
    } catch (err) {
      if (options.onUnsupported === "error") {
        throw err instanceof AlloyTsUnsupportedError
          ? err
          : new AlloyTsUnsupportedError(`comptime() evaluation failed: ${err instanceof Error ? err.message : String(err)}`);
      }
      options.onDiagnostic?.({
        filePath,
        kind: "fallback",
        site: "ts:comptime",
        reason: err instanceof Error ? err.message : String(err),
      });
    }
  }

  // Static Region-Based ArrayBuffer / TypedArray Reclamation (ts:autoFreeBuffer):
  // Runs after AST/expression edits so non-overlapping buffer regions get deterministic try/finally { transfer(0) }!
  if (options.autoFreeBuffers !== false) {
    const existingSpans = [
      ...coveredSpans,
      ...edits.map((e) => ({ start: e.start, end: e.end })),
    ];
    const bufPlan = collectBufferReclaimPlan(
      sf,
      source,
      existingSpans,
      uid,
      fileMutatedIds,
      options.autoFreeMinBytes ?? targetProfile.autoFreeMinBytes,
      targetProfile.omitTransferFeatureCheck,
    );
    uid += bufPlan.edits.length;
    for (const e of bufPlan.edits) edits.push(e);
    sites += bufPlan.edits.length;
    for (const d of bufPlan.diagnostics) {
      if (d.kind === "compiled" || passIndex === 0) {
        options.onDiagnostic?.(
          d.reason !== undefined
            ? { filePath, kind: d.kind, site: d.site, reason: d.reason }
            : { filePath, kind: d.kind, site: d.site },
        );
      }
    }
  }

  // #8: Pre-await NLL x = undefined drop for dead heap payloads in async functions (pass 0 only)
  if (passIndex === 0 && (options.preAwaitDrop ?? targetProfile.preferNullBeforeAwait)) {
    const existingSpans = [
      ...coveredSpans,
      ...edits.map((e) => ({ start: e.start, end: e.end })),
    ];
    const dropPlan = collectPreAwaitDropPlan(sf, source, existingSpans);
    for (const e of dropPlan.edits) edits.push(e);
    sites += dropPlan.diagnostics.length;
    for (const d of dropPlan.diagnostics) {
      options.onDiagnostic?.({ filePath, kind: d.kind, site: d.site });
    }
  }

  if (edits.length === 0) return null;

  const edited = applyTextEdits(source, edits);
  let passMap: SourceMapV3 | undefined = options.sourcemap
    ? generateSourceMapFromEdits(source, edits, filePath)
    : undefined;
  let transformed = edited;

  if (hoistedDecls.length > 0) {
    // Insert hoisted module-level Sets right after the last import declaration
    const sf2 = ts.createSourceFile(filePath, transformed, ts.ScriptTarget.Latest, true);
    let insertPos = 0;
    for (const stmt of sf2.statements) {
      if (ts.isImportDeclaration(stmt)) insertPos = stmt.getEnd();
      else break;
    }
    const hoistBlock = `\n${hoistedDecls.join("\n")}\n`;
    const beforeHoist = transformed;
    transformed = transformed.slice(0, insertPos) + hoistBlock + transformed.slice(insertPos);
    if (passMap) {
      passMap = composeSourceMaps(
        passMap,
        generateSourceMapFromEdits(beforeHoist, [{ start: insertPos, end: insertPos, replacement: hoistBlock }], filePath),
      );
    }
  }

  // Mark immutable non-exported consts prunable if all reads were folded away
  for (const name of constEnv.keys()) {
    prunableBindings.add(name);
  }

  if (comptimeNames.size > 0 || prunableBindings.size > 0 || constImportedModules.size > 0 || importedHelperModules.size > 0) {
    const beforePrune = transformed;
    transformed = pruneDeadCode(transformed, filePath, {
      prunableModules: (spec) => spec === "@alloykit/comptime" || spec === "@alloykit/ts" || constImportedModules.has(spec) || importedHelperModules.has(spec),
      prunableBindings,
    });
    if (passMap && transformed !== beforePrune) {
      passMap = composeSourceMaps(passMap, generateSourceMapFromStrings(beforePrune, transformed, filePath));
    }
  }

  return passMap ? { code: transformed, sites, map: passMap } : { code: transformed, sites };
}

/**
 * Run @alloykit/ts to a bounded fixpoint (up to 3 passes) so optimizations compose:
 * e.g. comptime / const-fold -> dead-branch elimination -> pipeline fusion & dead-code pruning.
 */
export async function transformTsSource(
  source: string,
  filePath: string,
  options: TsTransformOptions = {},
): Promise<TsTransformResult | null> {
  let current = source;
  let totalSites = 0;
  let composedMap: SourceMapV3 | undefined;

  for (let pass = 0; pass < 3; pass++) {
    const res = await runTsPass(current, filePath, options, pass);
    if (!res || res.code === current) break;
    if (res.map) {
      composedMap = composedMap ? composeSourceMaps(composedMap, res.map) : res.map;
    }
    current = res.code;
    totalSites += res.sites;
  }

  if (totalSites === 0) return null;
  return composedMap
    ? { code: current, compiledSites: totalSites, map: composedMap }
    : { code: current, compiledSites: totalSites };
}

/**
 * Pre-staging lightweight constant & dead-branch fold (OCaml Flambda phase ordering):
 * Runs BEFORE library adapters (Effect / Schema / Drizzle / XState / tRPC / Hono) so
 * feature-flagged dead branches like `if (ENABLE_ADMIN) { app.get(...); }` vanish
 * prior to library analysis, unlocking full AOT compilation of the live branch!
 */
export function runPreStagingConstFold(source: string, filePath: string): string | null {
  if (!source.includes("if") || !source.includes("const")) return null;
  const sf = getSharedSourceFile(filePath, source);
  const { env: constEnv } = collectImmutableConsts(sf, filePath);
  if (constEnv.size === 0) return null;

  const edits: TextEdit[] = [];
  const visit = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (ts.isTypeNode(node)) return;
    if (ts.isIfStatement(node)) {
      const condVal = evalStaticExpr(node.expression, constEnv, shadowed);
      if (condVal && condVal.kind === "prim") {
        const live = condVal.value ? node.thenStatement : node.elseStatement;
        const dead = condVal.value ? node.elseStatement : node.thenStatement;
        if (!dead || !containsHoistedDecl(dead)) {
          edits.push({
            start: node.getStart(sf),
            end: node.getEnd(),
            replacement: live ? source.slice(live.getStart(sf), live.getEnd()) : "",
          });
          return;
        }
      }
    }
    const nextSh =
      ts.isFunctionLike(node) ||
      ts.isBlock(node) ||
      ts.isCatchClause(node) ||
      ts.isForStatement(node) ||
      ts.isForOfStatement(node) ||
      ts.isForInStatement(node)
        ? extendShadowedScope(node, shadowed)
        : shadowed;
    ts.forEachChild(node, (c) => visit(c, nextSh));
  };
  visit(sf, new Set());
  if (edits.length === 0) return null;
  return applyTextEdits(source, edits);
}

/** Built-in default TypeScript optimizer adapter for AlloyKit plugins. */
export function tsAdapter(options: TsTransformOptions = {}): AlloyKitAdapter {
  return {
    name: "@alloykit/ts",
    async transform(source, filePath, ctx) {
      const res = await transformTsSource(source, filePath, {
        ...options,
        ...(ctx.onUnsupported ? { onUnsupported: ctx.onUnsupported } : {}),
        ...(ctx.onDiagnostic
          ? {
              onDiagnostic: (d) => ctx.onDiagnostic!({ adapter: "@alloykit/ts", ...d }),
            }
          : {}),
      });
      return res ? res.code : null;
    },
  };
}
