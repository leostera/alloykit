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

import ts from "typescript";
import {
  applyTextEdits,
  evaluateExpressionSlice,
  extendShadowedScope,
  isExportedStatement,
  isValueIdentifierReference,
  pruneDeadCode,
  type AlloyKitAdapter,
  type TextEdit,
} from "@alloykit/core";
import {
  AlloyTsUnsupportedError,
  emitFusedPipeline,
  emitStaticIncludesUnroll,
  serializeComptimeValue,
  type ArrayPipelineIR,
  type PipelineStage,
  type PipelineTerminal,
} from "./ir.js";
import {
  collectImmutableConsts,
  evalStaticExpr,
  staticConstToLiteral,
  type StaticConstValue,
} from "./const-eval.js";

export interface TsTransformOptions {
  readonly onUnsupported?: "fallback" | "warn" | "error";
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
    const op = node.operatorToken.kind;
    if (
      op === ts.SyntaxKind.EqualsToken ||
      op === ts.SyntaxKind.PlusEqualsToken ||
      op === ts.SyntaxKind.MinusEqualsToken ||
      op === ts.SyntaxKind.AsteriskEqualsToken ||
      op === ts.SyntaxKind.SlashEqualsToken ||
      op === ts.SyntaxKind.PercentEqualsToken ||
      op === ts.SyntaxKind.AmpersandEqualsToken ||
      op === ts.SyntaxKind.BarEqualsToken ||
      op === ts.SyntaxKind.CaretEqualsToken ||
      op === ts.SyntaxKind.QuestionQuestionEqualsToken ||
      op === ts.SyntaxKind.AmpersandAmpersandEqualsToken ||
      op === ts.SyntaxKind.BarBarEqualsToken
    ) {
      return false;
    }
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
      return false;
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
): { readonly paramPlaceholder: string; readonly bodyExpr: string; readonly rawBody: ts.Expression; readonly paramName: string } | null {
  if (!arg) return null;
  const u = unwrapParens(arg);
  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) return null;
  if (u.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return null;
  if (u.asteriskToken) return null;
  if (u.parameters.length !== 1) return null;
  const p = u.parameters[0]!;
  if (p.dotDotDotToken || p.initializer || !ts.isIdentifier(p.name)) return null;

  const bodyExpr = extractSingleReturnBody(u);
  if (!bodyExpr || !isStaticallyPureExpr(bodyExpr)) return null;
  const map = new Map([[p.name.text, placeholder]]);
  return {
    paramPlaceholder: placeholder,
    bodyExpr: parameterizePureExpr(bodyExpr, sf, source, map),
    rawBody: bodyExpr,
    paramName: p.name.text,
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
  containerKind?: "toSet" | "toMap" | "toObject",
  outerWrapExpr?: { readonly prefix: string; readonly suffix: string },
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
  let terminal: PipelineTerminal = containerKind ? { kind: containerKind } : { kind: "collect" };

  for (let i = 0; i < chain.length; i++) {
    const step = chain[i]!;
    const isLast = i === chain.length - 1;
    const args = step.call.arguments;

    if (step.method === "map" || step.method === "filter" || step.method === "flatMap") {
      if (args.length !== 1) return null;
      const cb = extractPureUnaryCallback(args[0], sf, source, `__AK_P${i}__`);
      if (!cb) return null;

      // Tuple scalarization for `new Map(xs.map(x => [k, v]))` and `Object.fromEntries(xs.map(x => [k, v]))`!
      if (isLast && (containerKind === "toMap" || containerKind === "toObject") && step.method === "map") {
        const raw = unwrapParens(cb.rawBody);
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
      if (step.method === "map") {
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
      stages.push({ kind: step.method, param: cb.paramPlaceholder, bodyExpr: cb.bodyExpr });
      continue;
    }

    if (!isLast || containerKind) return null;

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
      terminal = { kind: step.method, param: cb.paramPlaceholder, bodyExpr: cb.bodyExpr };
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

  const recvStart = cur.getStart(sf);
  const recvEnd = cur.getEnd();
  const receiverExpr = source.slice(recvStart, recvEnd);
  const receiverIsKnownArray = ts.isArrayLiteralExpression(unwrapParens(cur));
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

  const arg = unwrapParens(call.arguments[0]!);
  if (ts.isIdentifier(arg) && !shadowed.has(arg.text)) {
    const cv = constEnv.get(arg.text);
    if (cv && cv.kind === "obj") {
      const keys = [...cv.props.keys()].map((k) => JSON.stringify(k));
      const vals = [...cv.props.values()].map((v) => staticConstToLiteral(v));
      if (method === "keys") return `[${keys.join(", ")}]`;
      if (method === "values") return `[${vals.join(", ")}]`;
      return `[${keys.map((k, i) => `[${k}, ${vals[i]}]`).join(", ")}]`;
    }
  }

  if (!ts.isObjectLiteralExpression(arg)) return null;
  const keys: string[] = [];
  const vals: string[] = [];
  for (const prop of arg.properties) {
    if (ts.isPropertyAssignment(prop)) {
      let keyStr: string | null = null;
      if (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name) || ts.isNumericLiteral(prop.name)) {
        keyStr = prop.name.text;
      }
      if (keyStr === null || !isStaticallyPureExpr(prop.initializer)) return null;
      keys.push(JSON.stringify(keyStr));
      vals.push(source.slice(prop.initializer.getStart(sf), prop.initializer.getEnd()));
    } else if (ts.isShorthandPropertyAssignment(prop)) {
      keys.push(JSON.stringify(prop.name.text));
      vals.push(prop.name.text);
    } else {
      return null;
    }
  }
  if (method === "keys") return `[${keys.join(", ")}]`;
  if (method === "values") return `[${vals.join(", ")}]`;
  return `[${keys.map((k, i) => `[${k}, ${vals[i]}]`).join(", ")}]`;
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
}

interface PureInlineHelper {
  readonly name: string;
  readonly params: ReadonlyArray<string>;
  readonly bodyExpr: ts.Expression;
  readonly paramUses: ReadonlyMap<string, number>;
}

/**
 * Collect top-level non-exported pure curried factories AND pure small inlineable helpers.
 */
function collectPureHelpers(sf: ts.SourceFile, source: string): {
  readonly factories: Map<string, PureCurriedFactory>;
  readonly inlinables: Map<string, PureInlineHelper>;
} {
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
          factories.set(name, { name, outerParams: params, innerFn: body });
          return;
        }
      }
    }

    // Check pure small expression helper (non-recursive, <= 180 chars)
    const bodyExpr = extractSingleReturnBody(fn);
    if (!bodyExpr || !isStaticallyPureExpr(bodyExpr)) return;
    const len = bodyExpr.getEnd() - bodyExpr.getStart(sf);
    if (len > 180) return;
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
      paramUses: countParamUses(bodyExpr, params),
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
  void source;
  return { factories, inlinables };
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
): Promise<{ readonly code: string; readonly sites: number } | null> {
  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.Latest, true);

  // Detect `import { comptime } from "@alloykit/ts"`
  const comptimeNames = new Set<string>();
  const prunableBindings = new Set<string>();
  for (const stmt of sf.statements) {
    if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
    if (stmt.moduleSpecifier.text !== "@alloykit/ts") continue;
    const clause = stmt.importClause;
    if (!clause || clause.isTypeOnly || !clause.namedBindings || !ts.isNamedImports(clause.namedBindings)) continue;
    for (const el of clause.namedBindings.elements) {
      if (el.isTypeOnly) continue;
      const orig = el.propertyName ? el.propertyName.text : el.name.text;
      if (orig === "comptime") comptimeNames.add(el.name.text);
    }
  }

  const { env: constEnv, importedModules: constImportedModules } = collectImmutableConsts(sf, filePath);
  const { factories, inlinables } = collectPureHelpers(sf, source);

  const edits: TextEdit[] = [];
  const hoistedDecls: string[] = [];
  const comptimeCalls: Array<{ readonly node: ts.CallExpression; readonly fnArg: ts.Expression }> = [];
  let uid = passIndex * 1000;
  let sites = 0;

  const visit = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (ts.isTypeNode(node)) return;

    // 1. Dead `if (staticConst)` branch elimination (guarded against var/function hoisting!)
    if (ts.isIfStatement(node)) {
      const condVal = evalStaticExpr(node.expression, constEnv, shadowed);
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
    }

    // 2. `for (const x of arr.filter(p).map(f)) { body }` loop fusion!
    if (ts.isForOfStatement(node) && !node.awaitModifier) {
      const init = node.initializer;
      const expr = unwrapParens(node.expression);
      if (
        ts.isVariableDeclarationList(init) &&
        init.declarations.length === 1 &&
        ts.isIdentifier(init.declarations[0]!.name) &&
        ts.isCallExpression(expr)
      ) {
        const pipeIr = matchArrayPipeline(expr, sf, source, 1);
        if (pipeIr && pipeIr.terminal.kind === "collect" && !pipeIr.stages.some((s) => s.kind === "flatMap")) {
          const id = uid++;
          const arrVar = `__ak_fa${id}`;
          const idxVar = `__ak_fi${id}`;
          const lenVar = `__ak_fn${id}`;
          const loopVar = init.declarations[0]!.name.text;
          const declKw = (init.flags & ts.NodeFlags.Const) !== 0 ? "const" : "let";
          const bodySrc = source.slice(node.statement.getStart(sf), node.statement.getEnd());

          // Build stage prelude inside loop body
          let curVar = `__ak_fv${id}`;
          const stageLines: string[] = [
            `const ${curVar} = ${arrVar}[${idxVar}];`,
            `if (${curVar} === undefined && !(${idxVar} in ${arrVar})) continue;`,
          ];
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

    // 3. Static ternary `staticConst ? a : b` elimination
    if (ts.isConditionalExpression(node)) {
      const condVal = evalStaticExpr(node.condition, constEnv, shadowed);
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
    }

    // 4. Container-fused `new Set(xs.filter/map(...))` & `new Map(xs.filter/map(x => [k, v]))`
    //    AND static `new RegExp("lit", "flags")` -> regex literal!
    if (ts.isNewExpression(node) && ts.isIdentifier(node.expression) && !shadowed.has(node.expression.text)) {
      const ctor = node.expression.text;
      const args = node.arguments ?? [];

      if ((ctor === "Set" || ctor === "Map") && args.length === 1) {
        const inner = unwrapParens(args[0]!);
        if (ts.isCallExpression(inner)) {
          const pipeIr = matchArrayPipeline(
            inner,
            sf,
            source,
            1,
            ctor === "Set" ? "toSet" : "toMap",
            { prefix: `new ${ctor}(`, suffix: ")" },
          );
          if (pipeIr) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++) });
            sites++;
            options.onDiagnostic?.({ filePath, kind: "compiled", site: `ts:fusedNew${ctor}` });
            return;
          }
        }
      }

      // `new RegExp("^[a-z]+$", "i")` -> /^[a-z]+$/i (stateless validated literal!)
      if (ctor === "RegExp" && (args.length === 1 || args.length === 2)) {
        const pat = evalStaticExpr(args[0]!, constEnv, shadowed);
        const flg = args.length === 2 ? evalStaticExpr(args[1]!, constEnv, shadowed) : { kind: "prim" as const, value: "" };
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

    // 5. Monomorphic object spread scalarization: `{ ...STATIC_OBJ, x: 1 }`
    if (ts.isObjectLiteralExpression(node) && node.properties.some((p) => ts.isSpreadAssignment(p))) {
      let hasStaticSpread = false;
      const expanded: string[] = [];
      let allOk = true;
      for (const p of node.properties) {
        if (ts.isSpreadAssignment(p)) {
          const sp = evalStaticExpr(p.expression, constEnv, shadowed);
          if (sp && sp.kind === "obj") {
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
      !(ts.isBinaryExpression(node.parent) && node.parent.left === node && node.parent.operatorToken.kind === ts.SyntaxKind.EqualsToken)
    ) {
      const folded = evalStaticExpr(node, constEnv, shadowed);
      if (folded && folded.kind === "prim") {
        // Only fold if it actually simplifies (not a plain literal)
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
        const v = evalStaticExpr(sp.expression, constEnv, shadowed);
        const litRaw = sp.literal.rawText ?? sp.literal.text;
        if (v && v.kind === "prim") {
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

    const nextShadow =
      ts.isFunctionLike(node) || ts.isBlock(node) ? extendShadowedScope(node, shadowed) : shadowed;

    if (ts.isCallExpression(node)) {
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

      // 8. Container-fused `Object.fromEntries(xs.filter/map(x => [k, v]))`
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
          const pipeIr = matchArrayPipeline(inner, sf, source, 1, "toObject", {
            prefix: "Object.fromEntries(",
            suffix: ")",
          });
          if (pipeIr) {
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++) });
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

        if (method === "includes") {
          staticItems = extractStaticPrimitiveList(recv, constEnv, shadowed);
        } else if (
          method === "has" &&
          ts.isNewExpression(recv) &&
          ts.isIdentifier(recv.expression) &&
          recv.expression.text === "Set" &&
          !shadowed.has("Set") &&
          recv.arguments?.length === 1
        ) {
          staticItems = extractStaticPrimitiveList(recv.arguments[0]!, constEnv, shadowed);
        }

        if (staticItems) {
          const targetArg = node.arguments[0]!;
          const targetSrc = source.slice(targetArg.getStart(sf), targetArg.getEnd());
          const id = uid++;
          if (staticItems.length <= 8) {
            const replacement = emitStaticIncludesUnroll(
              staticItems,
              targetSrc,
              ts.isIdentifier(unwrapParens(targetArg)),
              id,
            );
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement });
          } else {
            const setVar = `__ak_set${id}`;
            hoistedDecls.push(`const ${setVar} = new Set([${staticItems.join(", ")}]);`);
            edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: `${setVar}.has(${targetSrc})` });
          }
          sites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:staticMembership" });
          return;
        }
      }

      // 10. Multi-stage pure array pipeline fusion (.map/.filter/.flatMap/.reduce/.some/.every/.find/.findIndex/.join)
      const pipeIr = matchArrayPipeline(node, sf, source, 2);
      if (pipeIr) {
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: emitFusedPipeline(pipeIr, uid++) });
        sites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:arrayPipeline" });
        return;
      }

      // 11. Static Object.keys/values/entries(...) folding
      if (!shadowed.has("Object")) {
        const objFold = matchStaticObjectFold(node, sf, source, constEnv, shadowed);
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
        if (node.arguments.length === f.outerParams.length && node.arguments.every((a) => isSimpleLiteralExpr(a))) {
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
        if (node.arguments.length === h.params.length && !node.arguments.some((a) => ts.isSpreadElement(a))) {
          const map = new Map<string, string>();
          const tempParams: string[] = [];
          const tempArgs: string[] = [];
          const sideEffectPre: string[] = [];
          const id = uid++;

          for (let i = 0; i < h.params.length; i++) {
            const pName = h.params[i]!;
            const arg = node.arguments[i]!;
            const foldedArg = evalStaticExpr(arg, constEnv, shadowed);
            const argSrc = foldedArg && foldedArg.kind === "prim"
              ? staticConstToLiteral(foldedArg)
              : source.slice(arg.getStart(sf), arg.getEnd());
            const uses = h.paramUses.get(pName) ?? 0;

            if (uses === 0) {
              if (!foldedArg && !isStaticallyPureExpr(arg)) sideEffectPre.push(`(${argSrc})`);
            } else if (uses === 1 || (foldedArg && foldedArg.kind === "prim") || isSimpleIdentOrLiteral(arg)) {
              map.set(pName, `(${argSrc})`);
            } else {
              // Argument is non-trivial & referenced > 1 time -> bind strictly once (CBV soundness!)
              const tmp = `__ak_p${id}_${i}`;
              tempParams.push(tmp);
              tempArgs.push(argSrc);
              map.set(pName, tmp);
            }
          }

          let inlined = parameterizePureExpr(h.bodyExpr, sf, source, map);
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

    ts.forEachChild(node, (child) => visit(child, nextShadow));
  };

  visit(sf, new Set());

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

  if (edits.length === 0) return null;

  let transformed = applyTextEdits(source, edits);
  if (hoistedDecls.length > 0) {
    // Insert hoisted module-level Sets right after the last import declaration
    const sf2 = ts.createSourceFile(filePath, transformed, ts.ScriptTarget.Latest, true);
    let insertPos = 0;
    for (const stmt of sf2.statements) {
      if (ts.isImportDeclaration(stmt)) insertPos = stmt.getEnd();
      else break;
    }
    const hoistBlock = `\n${hoistedDecls.join("\n")}\n`;
    transformed = transformed.slice(0, insertPos) + hoistBlock + transformed.slice(insertPos);
  }

  // Mark immutable non-exported consts prunable if all reads were folded away
  for (const name of constEnv.keys()) {
    prunableBindings.add(name);
  }

  if (comptimeNames.size > 0 || prunableBindings.size > 0 || constImportedModules.size > 0) {
    transformed = pruneDeadCode(transformed, filePath, {
      prunableModules: (spec) => spec === "@alloykit/ts" || constImportedModules.has(spec),
      prunableBindings,
    });
  }

  return { code: transformed, sites };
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

  for (let pass = 0; pass < 3; pass++) {
    const res = await runTsPass(current, filePath, options, pass);
    if (!res || res.code === current) break;
    current = res.code;
    totalSites += res.sites;
  }

  if (totalSites === 0) return null;
  return { code: current, compiledSites: totalSites };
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
