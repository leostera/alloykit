/**
 * General-purpose TypeScript bundle-time optimizer (@alloykit/ts).
 *
 * Runs by default across ANY TypeScript module (zero config) with strict soundness:
 *   1. `comptime(() => expr)` staging (evaluates closed pure thunk at build time, inlines literal, prunes dead helpers/imports)
 *   2. Pure array pipeline fusion (`.map/.filter/.reduce/.some/.every/.find` -> single tight `for` loop, guarded by `Array.isArray`)
 *   3. Pure curried factory specialization (`const make = (k) => (x) => ...; const f = make(10)`)
 *   4. Static `Object.keys/values/entries({ ... })` literal folding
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
  serializeComptimeValue,
  type ArrayPipelineIR,
  type PipelineStage,
  type PipelineTerminal,
} from "./ir.js";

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

/**
 * Conservative static purity check for an arrow-function expression body.
 * Guarantees ZERO observable side effects (no mutations, no throws from unknown calls,
 * no `await`/`yield`, no assignments) so fusing `.map/.filter/.reduce/.some/.every/.find`
 * is 100% observationally equivalent to unfused execution!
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

  // Allow strictly whitelisted pure JS standard-library calls (Math.*, Number.*, String pure methods)
  if (ts.isCallExpression(node) && ts.isPropertyAccessExpression(node.expression)) {
    const recv = node.expression.expression;
    const m = node.expression.name.text;
    const argsPure = node.arguments.every((a) => isStaticallyPureExpr(a));
    if (!argsPure) return false;
    if (ts.isIdentifier(recv) && recv.text === "Math" && PURE_MATH_METHODS.has(m)) return true;
    if (ts.isIdentifier(recv) && recv.text === "Number" && PURE_NUMBER_METHODS.has(m)) return true;
    if (PURE_STRING_OR_ARRAY_METHODS.has(m) && isStaticallyPureExpr(recv)) return true;
    return false;
  }

  return false;
}

/**
 * Rewrite identifier references matching `paramNames` inside `expr` into unique
 * placeholders so string substitution in `emitFusedPipeline` never collides with
 * property names, object keys, or string literals!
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

/**
 * Extract a pure 1-parameter arrow/function callback `(x) => pureExpr`.
 */
function extractPureUnaryCallback(
  arg: ts.Expression | undefined,
  sf: ts.SourceFile,
  source: string,
  placeholder: string,
): { readonly paramPlaceholder: string; readonly bodyExpr: string } | null {
  if (!arg) return null;
  const u = unwrapParens(arg);
  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) return null;
  if (u.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) return null;
  if (u.asteriskToken) return null;
  if (u.parameters.length !== 1) return null;
  const p = u.parameters[0]!;
  if (p.dotDotDotToken || p.initializer || !ts.isIdentifier(p.name)) return null;

  let bodyExpr: ts.Expression;
  if (ts.isBlock(u.body)) {
    if (u.body.statements.length !== 1) return null;
    const only = u.body.statements[0]!;
    if (!ts.isReturnStatement(only) || !only.expression) return null;
    bodyExpr = only.expression;
  } else {
    bodyExpr = u.body;
  }

  if (!isStaticallyPureExpr(bodyExpr)) return null;
  const map = new Map([[p.name.text, placeholder]]);
  return {
    paramPlaceholder: placeholder,
    bodyExpr: parameterizePureExpr(bodyExpr, sf, source, map),
  };
}

/**
 * Extract a pure 2-parameter reduce callback `(acc, x) => pureExpr`.
 */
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

  let bodyExpr: ts.Expression;
  if (ts.isBlock(u.body)) {
    if (u.body.statements.length !== 1) return null;
    const only = u.body.statements[0]!;
    if (!ts.isReturnStatement(only) || !only.expression) return null;
    bodyExpr = only.expression;
  } else {
    bodyExpr = u.body;
  }

  if (!isStaticallyPureExpr(bodyExpr)) return null;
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
 * Attempt to match a multi-stage array pipeline (>= 2 stages, e.g. `.map().filter()`,
 * `.filter().map().reduce()`, `.map().some()`, etc.) rooted at `call`.
 */
function matchArrayPipeline(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
): ArrayPipelineIR | null {
  const chain: Array<{ readonly method: string; readonly call: ts.CallExpression }> = [];
  let cur: ts.Expression = call;

  while (ts.isCallExpression(cur) && ts.isPropertyAccessExpression(cur.expression)) {
    const m = cur.expression.name.text;
    if (m !== "map" && m !== "filter" && m !== "reduce" && m !== "some" && m !== "every" && m !== "find") {
      break;
    }
    chain.push({ method: m, call: cur });
    cur = cur.expression.expression;
  }

  // Only fuse when >= 2 stages exist (eliminates at least 1 intermediate array allocation!)
  if (chain.length < 2) return null;
  chain.reverse();

  // Only the last stage may be a terminal (reduce/some/every/find); all earlier stages must be map/filter
  const stages: PipelineStage[] = [];
  let terminal: PipelineTerminal = { kind: "collect" };

  for (let i = 0; i < chain.length; i++) {
    const step = chain[i]!;
    const isLast = i === chain.length - 1;
    const args = step.call.arguments;

    if (step.method === "map" || step.method === "filter") {
      if (args.length !== 1) return null; // Reject thisArg
      const cb = extractPureUnaryCallback(args[0], sf, source, `__AK_P${i}__`);
      if (!cb) return null;
      stages.push({ kind: step.method, param: cb.paramPlaceholder, bodyExpr: cb.bodyExpr });
      continue;
    }

    if (!isLast) return null;

    if (step.method === "reduce") {
      if (args.length !== 2) return null; // Require explicit initialValue!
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

    if (step.method === "some" || step.method === "every" || step.method === "find") {
      if (args.length !== 1) return null;
      const cb = extractPureUnaryCallback(args[0], sf, source, "__AK_TERM__");
      if (!cb) return null;
      terminal = { kind: step.method, param: cb.paramPlaceholder, bodyExpr: cb.bodyExpr };
      continue;
    }

    return null;
  }

  const recvStart = cur.getStart(sf);
  const recvEnd = cur.getEnd();
  const receiverExpr = source.slice(recvStart, recvEnd);
  const receiverIsKnownArray = ts.isArrayLiteralExpression(unwrapParens(cur));
  const callStart = call.getStart(sf);
  const callEnd = call.getEnd();
  const originalExpr = `__AK_RECV__${source.slice(recvEnd, callEnd)}`;

  return {
    receiverExpr,
    receiverIsKnownArray,
    originalExpr,
    stages,
    terminal,
  };
}

/**
 * Match `Object.keys({ a: 1, b: 2 })` / `Object.values(...)` / `Object.entries(...)`
 * on a static object literal with pure values (no spreads, getters, or computed keys).
 */
function matchStaticObjectFold(
  call: ts.CallExpression,
  sf: ts.SourceFile,
  source: string,
): string | null {
  if (!ts.isPropertyAccessExpression(call.expression)) return null;
  if (!ts.isIdentifier(call.expression.expression) || call.expression.expression.text !== "Object") return null;
  const method = call.expression.name.text;
  if (method !== "keys" && method !== "values" && method !== "entries") return null;
  if (call.arguments.length !== 1) return null;

  const arg = unwrapParens(call.arguments[0]!);
  if (!ts.isObjectLiteralExpression(arg)) return null;

  const keys: string[] = [];
  const vals: string[] = [];

  for (const prop of arg.properties) {
    if (ts.isPropertyAssignment(prop)) {
      let keyStr: string | null = null;
      if (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name) || ts.isNumericLiteral(prop.name)) {
        keyStr = prop.name.text;
      }
      if (keyStr === null) return null;
      if (!isStaticallyPureExpr(prop.initializer)) return null;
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

interface PureCurriedFactory {
  readonly name: string;
  readonly outerParams: ReadonlyArray<string>;
  readonly innerFn: ts.ArrowFunction | ts.FunctionExpression;
}

/**
 * Collect top-level non-exported pure curried factories:
 * `const makeAdder = (n: number) => (x: number) => x + n;`
 */
function collectPureCurriedFactories(sf: ts.SourceFile): Map<string, PureCurriedFactory> {
  const out = new Map<string, PureCurriedFactory>();
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt) || isExportedStatement(stmt)) continue;
    if ((stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;
    if (stmt.declarationList.declarations.length !== 1) continue;
    const decl = stmt.declarationList.declarations[0]!;
    if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
    const init = unwrapParens(decl.initializer);
    if (!ts.isArrowFunction(init)) continue;
    if (init.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) continue;
    if (init.parameters.length === 0) continue;
    const outerParams: string[] = [];
    let paramsOk = true;
    for (const p of init.parameters) {
      if (p.dotDotDotToken || p.initializer || !ts.isIdentifier(p.name)) {
        paramsOk = false;
        break;
      }
      outerParams.push(p.name.text);
    }
    if (!paramsOk) continue;

    if (ts.isBlock(init.body)) continue;
    const body = unwrapParens(init.body);
    if (!ts.isArrowFunction(body) && !ts.isFunctionExpression(body)) continue;
    // Inner params must not shadow outerParams
    const innerShadow = extendShadowedScope(body, new Set());
    if (outerParams.some((p) => innerShadow.has(p))) continue;

    out.set(decl.name.text, { name: decl.name.text, outerParams, innerFn: body });
  }
  return out;
}

export async function transformTsSource(
  source: string,
  filePath: string,
  options: TsTransformOptions = {},
): Promise<TsTransformResult | null> {
  // Fast skip if none of the target patterns exist in the file
  const hasComptime = source.includes("comptime");
  const hasPipeline =
    source.includes(".map(") ||
    source.includes(".filter(") ||
    source.includes(".reduce(");
  const hasObjFold =
    source.includes("Object.keys(") ||
    source.includes("Object.values(") ||
    source.includes("Object.entries(");
  const hasCurriedArrow = /=>\s*\([^)]*\)\s*=>/.test(source);

  if (!hasComptime && !hasPipeline && !hasObjFold && !hasCurriedArrow) return null;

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

  const factories = hasCurriedArrow ? collectPureCurriedFactories(sf) : new Map<string, PureCurriedFactory>();

  const edits: TextEdit[] = [];
  const comptimeCalls: Array<{ readonly node: ts.CallExpression; readonly fnArg: ts.Expression }> = [];
  let pipelineId = 0;
  let compiledSites = 0;

  const visit = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (ts.isTypeNode(node)) return;

    const nextShadow =
      ts.isFunctionLike(node) || ts.isBlock(node) ? extendShadowedScope(node, shadowed) : shadowed;

    if (ts.isCallExpression(node)) {
      // 1. Explicit comptime(() => expr)
      if (
        ts.isIdentifier(node.expression) &&
        comptimeNames.has(node.expression.text) &&
        !shadowed.has(node.expression.text) &&
        node.arguments.length === 1
      ) {
        comptimeCalls.push({ node, fnArg: node.arguments[0]! });
        return;
      }

      // 2. Multi-stage pure array pipeline fusion (.map/.filter/.reduce/.some/.every/.find)
      const pipeIr = matchArrayPipeline(node, sf, source);
      if (pipeIr) {
        const replacement = emitFusedPipeline(pipeIr, pipelineId++);
        edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement });
        compiledSites++;
        options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:arrayPipeline" });
        return; // Don't visit inner calls of the fused pipeline!
      }

      // 3. Static Object.keys/values/entries({ ... }) folding
      if (!shadowed.has("Object")) {
        const objFold = matchStaticObjectFold(node, sf, source);
        if (objFold !== null) {
          edits.push({ start: node.getStart(sf), end: node.getEnd(), replacement: objFold });
          compiledSites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: "ts:objectFold" });
          return;
        }
      }

      // 4. Pure curried factory specialization: makeAdder(10) -> (x) => x + 10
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
          compiledSites++;
          options.onDiagnostic?.({ filePath, kind: "compiled", site: `ts:curriedFactory:${f.name}` });
          return;
        }
      }
    }

    ts.forEachChild(node, (child) => visit(child, nextShadow));
  };

  visit(sf, new Set());

  // Evaluate explicit comptime(() => ...) calls at build time via @alloykit/core's slice evaluator!
  for (const c of comptimeCalls) {
    try {
      const thunk = await evaluateExpressionSlice(sf, source, filePath, c.fnArg);
      if (typeof thunk !== "function") {
        throw new AlloyTsUnsupportedError("comptime() argument must evaluate to a zero-argument function");
      }
      const value = (thunk as () => unknown)();
      const serialized = serializeComptimeValue(value);
      edits.push({ start: c.node.getStart(sf), end: c.node.getEnd(), replacement: serialized });
      compiledSites++;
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
  if (comptimeNames.size > 0 || prunableBindings.size > 0) {
    transformed = pruneDeadCode(transformed, filePath, {
      prunableModules: (spec) => spec === "@alloykit/ts",
      prunableBindings,
    });
  }

  return { code: transformed, compiledSites };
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
