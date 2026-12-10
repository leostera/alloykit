/**
 * TypeScript AST analyzer for @alloykit/xstate.
 *
 * Extracts static XState v5 `setup({...}).createMachine({...})`,
 * `createMachine(config, impls?)`, and `createActor(machine, opts?)` sites into
 * pure `MachineIR`, rejecting dynamic / unsupported patterns with
 * `AlloyXStateUnsupportedError` so the transformer can fall back cleanly.
 */

import ts from "typescript";
import {
  collectImportBindings,
  extendShadowedScope,
  isExportedStatement,
  isValueIdentifierReference,
} from "@alloykit/core";
import {
  AlloyXStateUnsupportedError,
  type ActionIR,
  type AssignEntryIR,
  type CompiledFnExpr,
  type ContextInitIR,
  type EventTransitionGroupIR,
  type GuardIR,
  type MachineIR,
  type OutputSpecIR,
  type ParamsMode,
  type RawTransitionIR,
  type StateNodeIR,
  type StateNodeKind,
} from "./ir.js";

const XSTATE_MODULES = new Set(["xstate"]);

export function isXStateModuleSpecifier(spec: string): boolean {
  return XSTATE_MODULES.has(spec);
}

const UNSUPPORTED_XSTATE_HELPERS = new Set([
  "fromPromise",
  "fromCallback",
  "fromObservable",
  "fromTransition",
  "spawnChild",
  "stopChild",
  "sendTo",
  "sendParent",
  "forwardTo",
  "raise",
  "enqueueActions",
  "cancel",
  "emit",
  "log",
  "pure",
  "choose",
]);

const UNSUPPORTED_STATE_PROPS = new Set([
  "invoke",
  "after",
  "history",
  "onError",
]);

const UNSUPPORTED_DESTRUCTURED_ACTOR_KEYS = new Set([
  "self",
  "system",
  "spawn",
  "enqueue",
]);

const UNSUPPORTED_MACHINE_METHODS = new Set([
  "provide",
  "transition",
  "getInitialSnapshot",
  "resolveState",
  "microstep",
  "withConfig",
  "withContext",
]);

export interface XStateImportInfo {
  readonly namespaces: Set<string>;
  readonly byOriginal: Map<string, Set<string>>;
  readonly allLocalNames: Set<string>;
}

export function collectXStateImports(
  sf: ts.SourceFile,
  matchSpec: (spec: string) => boolean = isXStateModuleSpecifier,
): XStateImportInfo {
  const namespaces = new Set<string>();
  const byOriginal = new Map<string, Set<string>>();
  const allLocalNames = new Set<string>();

  const bindings = collectImportBindings(sf);
  for (const b of bindings.values()) {
    if (!matchSpec(b.moduleSpecifier)) continue;
    allLocalNames.add(b.localName);
    if (b.importedName === "*") {
      namespaces.add(b.localName);
    } else {
      let set = byOriginal.get(b.importedName);
      if (!set) {
        set = new Set();
        byOriginal.set(b.importedName, set);
      }
      set.add(b.localName);
    }
  }

  return { namespaces, byOriginal, allLocalNames };
}

function unwrapExpr(node: ts.Expression): ts.Expression {
  let cur = node;
  while (
    ts.isParenthesizedExpression(cur) ||
    ts.isAsExpression(cur) ||
    ts.isSatisfiesExpression(cur) ||
    ts.isNonNullExpression(cur)
  ) {
    cur = cur.expression;
  }
  return cur;
}

function getPropName(name: ts.PropertyName): string | null {
  if (ts.isIdentifier(name) || ts.isStringLiteral(name) || ts.isNumericLiteral(name)) {
    return name.text;
  }
  if (ts.isNoSubstitutionTemplateLiteral(name)) {
    return name.text;
  }
  return null;
}

function getStaticString(node: ts.Expression): string | null {
  const u = unwrapExpr(node);
  if (ts.isStringLiteral(u) || ts.isNoSubstitutionTemplateLiteral(u)) {
    return u.text;
  }
  return null;
}

function getStaticBool(node: ts.Expression): boolean | null {
  const u = unwrapExpr(node);
  if (u.kind === ts.SyntaxKind.TrueKeyword) return true;
  if (u.kind === ts.SyntaxKind.FalseKeyword) return false;
  return null;
}

function isUndefinedExpr(node: ts.Expression): boolean {
  const u = unwrapExpr(node);
  if (u.kind === ts.SyntaxKind.UndefinedKeyword) return true;
  if (ts.isIdentifier(u) && u.text === "undefined") return true;
  if (ts.isVoidExpression(u)) return true;
  return false;
}

/** True iff `node` is guaranteed at compile time to evaluate to a non-function JS value. */
function isDefinitelyNonCallable(node: ts.Expression): boolean {
  const u = unwrapExpr(node);
  if (
    ts.isNumericLiteral(u) ||
    ts.isStringLiteral(u) ||
    ts.isNoSubstitutionTemplateLiteral(u) ||
    ts.isTemplateExpression(u) ||
    ts.isBigIntLiteral(u) ||
    ts.isRegularExpressionLiteral(u) ||
    ts.isObjectLiteralExpression(u) ||
    ts.isArrayLiteralExpression(u) ||
    u.kind === ts.SyntaxKind.TrueKeyword ||
    u.kind === ts.SyntaxKind.FalseKeyword ||
    u.kind === ts.SyntaxKind.NullKeyword ||
    isUndefinedExpr(u)
  ) {
    return true;
  }
  if (ts.isPrefixUnaryExpression(u) || ts.isTypeOfExpression(u)) {
    return true;
  }
  if (ts.isBinaryExpression(u)) {
    const op = u.operatorToken.kind;
    if (
      op !== ts.SyntaxKind.AmpersandAmpersandToken &&
      op !== ts.SyntaxKind.BarBarToken &&
      op !== ts.SyntaxKind.QuestionQuestionToken &&
      op !== ts.SyntaxKind.CommaToken &&
      op !== ts.SyntaxKind.EqualsToken
    ) {
      return true;
    }
  }
  return false;
}

function isXStateCall(
  expr: ts.Expression,
  originalName: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): boolean {
  const u = unwrapExpr(expr);
  if (ts.isIdentifier(u)) {
    if (shadowed.has(u.text)) return false;
    return imports.byOriginal.get(originalName)?.has(u.text) ?? false;
  }
  if (ts.isPropertyAccessExpression(u) && ts.isIdentifier(u.expression)) {
    if (shadowed.has(u.expression.text)) return false;
    return imports.namespaces.has(u.expression.text) && u.name.text === originalName;
  }
  return false;
}

function detectUnsupportedHelperCall(
  node: ts.Node,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): string | null {
  let found: string | null = null;
  const visit = (n: ts.Node, sh: ReadonlySet<string>) => {
    if (found) return;
    const nextSh = extendShadowedScope(n, sh);
    if (ts.isCallExpression(n)) {
      for (const bad of UNSUPPORTED_XSTATE_HELPERS) {
        if (isXStateCall(n.expression, bad, imports, sh)) {
          found = bad;
          return;
        }
      }
    }
    ts.forEachChild(n, (c) => visit(c, nextSh));
  };
  visit(node, shadowed);
  return found;
}

/**
 * Compile a function expression (guard, action, assign entry, output) into a
 * scalarized `CompiledFnExpr` when safe, or a raw `CompiledFnExpr` otherwise.
 * Rejects functions destructuring unsupported actor APIs (`self`, `system`, `spawn`, `enqueue`).
 */
function parseFnExpr(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): CompiledFnExpr {
  const u = unwrapExpr(expr);
  const badHelper = detectUnsupportedHelperCall(u, imports, shadowed);
  if (badHelper) {
    throw new AlloyXStateUnsupportedError(`Unsupported XState helper "${badHelper}" inside function`);
  }

  const rawText = source.slice(u.getStart(sf), u.getEnd());

  if (!ts.isArrowFunction(u) && !ts.isFunctionExpression(u)) {
    return { kind: "raw", fnJs: rawText };
  }

  // Reject async functions or generators in synchronous FSM actions/guards
  if (u.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) {
    throw new AlloyXStateUnsupportedError("Async guard/action is not statically lowerable");
  }
  if (ts.isFunctionExpression(u) && u.asteriskToken) {
    throw new AlloyXStateUnsupportedError("Generator guard/action is not statically lowerable");
  }

  // Inspect first parameter for unsupported destructured keys (`self`, `system`, `spawn`, `enqueue`)
  const p0 = u.parameters[0];
  if (p0 && ts.isObjectBindingPattern(p0.name)) {
    for (const el of p0.name.elements) {
      if (el.dotDotDotToken) {
        return { kind: "raw", fnJs: rawText };
      }
      const key = el.propertyName
        ? ts.isIdentifier(el.propertyName) || ts.isStringLiteral(el.propertyName)
          ? el.propertyName.text
          : null
        : ts.isIdentifier(el.name)
          ? el.name.text
          : null;
      if (key && UNSUPPORTED_DESTRUCTURED_ACTOR_KEYS.has(key)) {
        throw new AlloyXStateUnsupportedError(
          `Unsupported actor arg "${key}" in guard/action`,
        );
      }
    }
  }

  // Can we scalarize `(ctx, ev, params?) => body` with zero `{ context, event }` allocation?
  if (u.parameters.length > 2) {
    return { kind: "raw", fnJs: rawText };
  }
  // Function expressions using `this` or `arguments` should remain raw
  if (ts.isFunctionExpression(u)) {
    return { kind: "raw", fnJs: rawText };
  }

  let ctxParam: string | undefined;
  let evParam: string | undefined;
  let paramsParam: string | undefined;

  if (p0) {
    if (p0.dotDotDotToken || p0.initializer) {
      return { kind: "raw", fnJs: rawText };
    }
    if (!ts.isObjectBindingPattern(p0.name)) {
      return { kind: "raw", fnJs: rawText };
    }
    for (const el of p0.name.elements) {
      if (el.dotDotDotToken || el.initializer || !ts.isIdentifier(el.name)) {
        return { kind: "raw", fnJs: rawText };
      }
      const prop = el.propertyName
        ? ts.isIdentifier(el.propertyName) || ts.isStringLiteral(el.propertyName)
          ? el.propertyName.text
          : null
        : el.name.text;
      if (prop === "context") {
        ctxParam = el.name.text;
      } else if (prop === "event") {
        evParam = el.name.text;
      } else {
        return { kind: "raw", fnJs: rawText };
      }
    }
  }

  const p1 = u.parameters[1];
  if (p1) {
    if (p1.dotDotDotToken || p1.initializer || !ts.isIdentifier(p1.name)) {
      return { kind: "raw", fnJs: rawText };
    }
    paramsParam = p1.name.text;
  }

  // Ensure parameter names don't collide with unused placeholders
  if (ctxParam === "__u1" || evParam === "__u0" || paramsParam === "__u0" || paramsParam === "__u1") {
    return { kind: "raw", fnJs: rawText };
  }

  const isBlock = ts.isBlock(u.body);
  const bodyJs = source.slice(u.body.getStart(sf), u.body.getEnd());

  if (bodyJs.includes("__u0") || bodyJs.includes("__u1")) {
    return { kind: "raw", fnJs: rawText };
  }

  return {
    kind: "scalar",
    ...(ctxParam !== undefined ? { ctxParam } : {}),
    ...(evParam !== undefined ? { evParam } : {}),
    ...(paramsParam !== undefined ? { paramsParam } : {}),
    bodyJs,
    isBlock,
  };
}

function parseParamsProp(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
): { readonly paramsJs: string; readonly paramsMode: ParamsMode } {
  const u = unwrapExpr(expr);
  const paramsJs = source.slice(u.getStart(sf), u.getEnd());
  if (ts.isArrowFunction(u) || ts.isFunctionExpression(u)) {
    return { paramsJs, paramsMode: "fn" };
  }
  if (isDefinitelyNonCallable(u)) {
    return { paramsJs, paramsMode: "expr" };
  }
  return { paramsJs, paramsMode: "dynamic" };
}

function parseGuard(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): GuardIR {
  const u = unwrapExpr(expr);

  const str = getStaticString(u);
  if (str !== null) {
    return { kind: "named", name: str };
  }

  if (ts.isCallExpression(u)) {
    if (isXStateCall(u.expression, "not", imports, shadowed)) {
      const arg0 = u.arguments[0];
      if (u.arguments.length !== 1 || !arg0) {
        throw new AlloyXStateUnsupportedError("not() guard expects 1 argument");
      }
      return {
        kind: "not",
        guard: parseGuard(arg0, sf, source, imports, shadowed),
      };
    }
    if (isXStateCall(u.expression, "and", imports, shadowed)) {
      const arg0 = u.arguments[0];
      if (u.arguments.length !== 1 || !arg0) {
        throw new AlloyXStateUnsupportedError("and() guard expects 1 array argument");
      }
      const arr = unwrapExpr(arg0);
      if (!ts.isArrayLiteralExpression(arr)) {
        throw new AlloyXStateUnsupportedError("and() guard requires static array literal");
      }
      const guards: GuardIR[] = [];
      for (const el of arr.elements) {
        if (ts.isSpreadElement(el)) {
          throw new AlloyXStateUnsupportedError("Spread in and() guard is unsupported");
        }
        guards.push(parseGuard(el, sf, source, imports, shadowed));
      }
      return { kind: "and", guards };
    }
    if (isXStateCall(u.expression, "or", imports, shadowed)) {
      const arg0 = u.arguments[0];
      if (u.arguments.length !== 1 || !arg0) {
        throw new AlloyXStateUnsupportedError("or() guard expects 1 array argument");
      }
      const arr = unwrapExpr(arg0);
      if (!ts.isArrayLiteralExpression(arr)) {
        throw new AlloyXStateUnsupportedError("or() guard requires static array literal");
      }
      const guards: GuardIR[] = [];
      for (const el of arr.elements) {
        if (ts.isSpreadElement(el)) {
          throw new AlloyXStateUnsupportedError("Spread in or() guard is unsupported");
        }
        guards.push(parseGuard(el, sf, source, imports, shadowed));
      }
      return { kind: "or", guards };
    }
  }

  if (ts.isObjectLiteralExpression(u)) {
    let typeName: string | null = null;
    let paramsInfo: { readonly paramsJs: string; readonly paramsMode: ParamsMode } | undefined;
    for (const prop of u.properties) {
      if (!ts.isPropertyAssignment(prop)) {
        throw new AlloyXStateUnsupportedError("Dynamic property in guard object is unsupported");
      }
      const key = getPropName(prop.name);
      if (key === "type") {
        typeName = getStaticString(prop.initializer);
      } else if (key === "params") {
        paramsInfo = parseParamsProp(prop.initializer, sf, source);
      } else {
        throw new AlloyXStateUnsupportedError(`Unsupported guard object key "${key ?? "?"}"`);
      }
    }
    if (!typeName) {
      throw new AlloyXStateUnsupportedError("Guard object missing static string `type`");
    }
    return {
      kind: "named",
      name: typeName,
      ...(paramsInfo ? { paramsJs: paramsInfo.paramsJs, paramsMode: paramsInfo.paramsMode } : {}),
    };
  }

  return {
    kind: "fn",
    fn: parseFnExpr(u, sf, source, imports, shadowed),
  };
}

function parseSingleAction(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): ActionIR {
  const u = unwrapExpr(expr);

  const str = getStaticString(u);
  if (str !== null) {
    return { kind: "namedAction", name: str };
  }

  if (ts.isCallExpression(u)) {
    for (const bad of UNSUPPORTED_XSTATE_HELPERS) {
      if (isXStateCall(u.expression, bad, imports, shadowed)) {
        throw new AlloyXStateUnsupportedError(`Unsupported XState action "${bad}"`);
      }
    }
    if (isXStateCall(u.expression, "assign", imports, shadowed)) {
      const assignArg0 = u.arguments[0];
      if (u.arguments.length !== 1 || !assignArg0) {
        throw new AlloyXStateUnsupportedError("assign() expects 1 argument");
      }
      const arg = unwrapExpr(assignArg0);
      if (ts.isObjectLiteralExpression(arg)) {
        const entries: AssignEntryIR[] = [];
        for (const prop of arg.properties) {
          if (ts.isPropertyAssignment(prop)) {
            const key = getPropName(prop.name);
            if (key === null) {
              throw new AlloyXStateUnsupportedError("Computed key in assign({...}) is unsupported");
            }
            const val = unwrapExpr(prop.initializer);
            if (ts.isArrowFunction(val) || ts.isFunctionExpression(val)) {
              entries.push({
                key,
                value: { kind: "fn", fn: parseFnExpr(val, sf, source, imports, shadowed) },
              });
            } else if (isDefinitelyNonCallable(val)) {
              entries.push({
                key,
                value: { kind: "expr", exprJs: source.slice(val.getStart(sf), val.getEnd()) },
              });
            } else {
              entries.push({
                key,
                value: { kind: "dynamic", exprJs: source.slice(val.getStart(sf), val.getEnd()) },
              });
            }
          } else if (ts.isShorthandPropertyAssignment(prop)) {
            entries.push({
              key: prop.name.text,
              value: { kind: "dynamic", exprJs: prop.name.text },
            });
          } else if (ts.isMethodDeclaration(prop)) {
            const key = getPropName(prop.name);
            if (key === null) {
              throw new AlloyXStateUnsupportedError("Computed method in assign({...}) is unsupported");
            }
            const methodSrc = source.slice(prop.getStart(sf), prop.getEnd());
            // Wrap method shorthand as function expression
            const parenIdx = methodSrc.indexOf("(");
            const fnJs = `function${methodSrc.slice(parenIdx)}`;
            entries.push({
              key,
              value: { kind: "fn", fn: { kind: "raw", fnJs } },
            });
          } else {
            throw new AlloyXStateUnsupportedError("Spread in assign({...}) is unsupported");
          }
        }
        return { kind: "assignObject", entries };
      }
      return {
        kind: "assignFn",
        fn: parseFnExpr(arg, sf, source, imports, shadowed),
      };
    }
  }

  if (ts.isObjectLiteralExpression(u)) {
    let typeName: string | null = null;
    let paramsInfo: { readonly paramsJs: string; readonly paramsMode: ParamsMode } | undefined;
    for (const prop of u.properties) {
      if (!ts.isPropertyAssignment(prop)) {
        throw new AlloyXStateUnsupportedError("Dynamic property in action object is unsupported");
      }
      const key = getPropName(prop.name);
      if (key === "type") {
        typeName = getStaticString(prop.initializer);
      } else if (key === "params") {
        paramsInfo = parseParamsProp(prop.initializer, sf, source);
      } else {
        throw new AlloyXStateUnsupportedError(`Unsupported action object key "${key ?? "?"}"`);
      }
    }
    if (!typeName) {
      throw new AlloyXStateUnsupportedError("Action object missing static string `type`");
    }
    return {
      kind: "namedAction",
      name: typeName,
      ...(paramsInfo ? { paramsJs: paramsInfo.paramsJs, paramsMode: paramsInfo.paramsMode } : {}),
    };
  }

  if (ts.isArrowFunction(u) || ts.isFunctionExpression(u) || ts.isIdentifier(u) || ts.isPropertyAccessExpression(u)) {
    return {
      kind: "effectFn",
      fn: parseFnExpr(u, sf, source, imports, shadowed),
    };
  }

  throw new AlloyXStateUnsupportedError(
    `Unsupported action expression: ${source.slice(u.getStart(sf), u.getEnd()).slice(0, 60)}`,
  );
}

function parseActionList(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): ReadonlyArray<ActionIR> {
  const u = unwrapExpr(expr);
  if (isUndefinedExpr(u)) return [];
  if (ts.isArrayLiteralExpression(u)) {
    const out: ActionIR[] = [];
    for (const el of u.elements) {
      if (ts.isSpreadElement(el)) {
        throw new AlloyXStateUnsupportedError("Spread in actions array is unsupported");
      }
      if (isUndefinedExpr(el)) continue;
      out.push(parseSingleAction(el, sf, source, imports, shadowed));
    }
    return out;
  }
  return [parseSingleAction(u, sf, source, imports, shadowed)];
}

function parseSingleTransition(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): RawTransitionIR {
  const u = unwrapExpr(expr);

  const str = getStaticString(u);
  if (str !== null) {
    return { target: str, reenter: false, actions: [] };
  }

  if (!ts.isObjectLiteralExpression(u)) {
    throw new AlloyXStateUnsupportedError("Transition config must be a string or object literal");
  }

  let target: string | undefined;
  let reenter = false;
  let guard: GuardIR | undefined;
  let actions: ReadonlyArray<ActionIR> = [];

  for (const prop of u.properties) {
    if (!ts.isPropertyAssignment(prop)) {
      throw new AlloyXStateUnsupportedError("Dynamic property in transition config is unsupported");
    }
    const key = getPropName(prop.name);
    if (key === null) {
      throw new AlloyXStateUnsupportedError("Computed key in transition config is unsupported");
    }
    if (key === "target") {
      const val = unwrapExpr(prop.initializer);
      if (isUndefinedExpr(val)) {
        target = undefined;
      } else {
        const tsStr = getStaticString(val);
        if (tsStr !== null) {
          target = tsStr;
        } else if (ts.isArrayLiteralExpression(val) && val.elements.length === 1) {
          const el0 = val.elements[0];
          if (!el0 || ts.isSpreadElement(el0)) {
            throw new AlloyXStateUnsupportedError("Dynamic target in transition array is unsupported");
          }
          const only = getStaticString(el0);
          if (only === null) {
            throw new AlloyXStateUnsupportedError("Dynamic target in transition array is unsupported");
          }
          target = only;
        } else {
          throw new AlloyXStateUnsupportedError("Dynamic or multi-target transition is unsupported");
        }
      }
    } else if (key === "reenter") {
      const b = getStaticBool(prop.initializer);
      if (b === null) {
        throw new AlloyXStateUnsupportedError("Dynamic `reenter` value is unsupported");
      }
      reenter = b;
    } else if (key === "guard") {
      if (isUndefinedExpr(prop.initializer)) {
        guard = undefined;
      } else {
        guard = parseGuard(prop.initializer, sf, source, imports, shadowed);
      }
    } else if (key === "actions") {
      actions = parseActionList(prop.initializer, sf, source, imports, shadowed);
    } else if (key === "description" || key === "meta") {
      // Static metadata; ignored by execution
    } else {
      throw new AlloyXStateUnsupportedError(`Unsupported transition property "${key}"`);
    }
  }

  return {
    ...(target !== undefined ? { target } : {}),
    reenter,
    ...(guard !== undefined ? { guard } : {}),
    actions,
  };
}

function parseTransitionList(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): ReadonlyArray<RawTransitionIR> {
  const u = unwrapExpr(expr);
  if (ts.isArrayLiteralExpression(u)) {
    const out: RawTransitionIR[] = [];
    for (const el of u.elements) {
      if (ts.isSpreadElement(el)) {
        throw new AlloyXStateUnsupportedError("Spread in transitions array is unsupported");
      }
      out.push(parseSingleTransition(el, sf, source, imports, shadowed));
    }
    return out;
  }
  return [parseSingleTransition(u, sf, source, imports, shadowed)];
}

function parseTags(expr: ts.Expression): ReadonlyArray<string> {
  const u = unwrapExpr(expr);
  if (isUndefinedExpr(u)) return [];
  const single = getStaticString(u);
  if (single !== null) return [single];
  if (ts.isArrayLiteralExpression(u)) {
    const out: string[] = [];
    for (const el of u.elements) {
      if (ts.isSpreadElement(el)) {
        throw new AlloyXStateUnsupportedError("Spread in tags array is unsupported");
      }
      const s = getStaticString(el);
      if (s === null) {
        throw new AlloyXStateUnsupportedError("Dynamic tag expression is unsupported");
      }
      out.push(s);
    }
    return out;
  }
  throw new AlloyXStateUnsupportedError("Dynamic `tags` property is unsupported");
}

function parseOutputSpec(
  expr: ts.Expression,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): OutputSpecIR {
  const u = unwrapExpr(expr);
  if (ts.isArrowFunction(u) || ts.isFunctionExpression(u)) {
    return { kind: "fn", fn: parseFnExpr(u, sf, source, imports, shadowed) };
  }
  if (isDefinitelyNonCallable(u)) {
    return { kind: "expr", exprJs: source.slice(u.getStart(sf), u.getEnd()) };
  }
  return { kind: "dynamic", exprJs: source.slice(u.getStart(sf), u.getEnd()) };
}

function parseStateNode(
  obj: ts.ObjectLiteralExpression,
  key: string,
  path: ReadonlyArray<string>,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): StateNodeIR {
  let customId: string | undefined;
  let explicitType: string | undefined;
  let initial: string | undefined;
  let entry: ReadonlyArray<ActionIR> = [];
  let exit: ReadonlyArray<ActionIR> = [];
  const onByEvent = new Map<string, EventTransitionGroupIR>();
  let always: ReadonlyArray<RawTransitionIR> = [];
  let onDone: ReadonlyArray<RawTransitionIR> = [];
  let tags: ReadonlyArray<string> = [];
  let output: StateNodeIR["output"];
  const statesByKey = new Map<string, StateNodeIR>();

  for (const prop of obj.properties) {
    if (!ts.isPropertyAssignment(prop)) {
      throw new AlloyXStateUnsupportedError(`Dynamic property in state "${path.join(".")}" is unsupported`);
    }
    const pName = getPropName(prop.name);
    if (pName === null) {
      throw new AlloyXStateUnsupportedError(`Computed key in state "${path.join(".")}" is unsupported`);
    }
    if (UNSUPPORTED_STATE_PROPS.has(pName)) {
      throw new AlloyXStateUnsupportedError(`Unsupported state property "${pName}"`);
    }

    const val = unwrapExpr(prop.initializer);
    if (pName === "id") {
      const s = getStaticString(val);
      if (s === null) throw new AlloyXStateUnsupportedError("Dynamic state `id` is unsupported");
      customId = s;
    } else if (pName === "type") {
      const s = getStaticString(val);
      if (s === null) throw new AlloyXStateUnsupportedError("Dynamic state `type` is unsupported");
      if (s !== "atomic" && s !== "compound" && s !== "final") {
        throw new AlloyXStateUnsupportedError(`Unsupported state type "${s}"`);
      }
      explicitType = s;
    } else if (pName === "initial") {
      const s = getStaticString(val);
      if (s === null) throw new AlloyXStateUnsupportedError("Dynamic `initial` state is unsupported");
      initial = s;
    } else if (pName === "entry") {
      entry = parseActionList(val, sf, source, imports, shadowed);
    } else if (pName === "exit") {
      exit = parseActionList(val, sf, source, imports, shadowed);
    } else if (pName === "on") {
      if (!ts.isObjectLiteralExpression(val)) {
        throw new AlloyXStateUnsupportedError("Dynamic `on` object is unsupported");
      }
      for (const evProp of val.properties) {
        if (!ts.isPropertyAssignment(evProp)) {
          throw new AlloyXStateUnsupportedError("Dynamic entry in `on` object is unsupported");
        }
        const evName = getPropName(evProp.name);
        if (evName === null) {
          throw new AlloyXStateUnsupportedError("Computed event key in `on` is unsupported");
        }
        onByEvent.set(evName, {
          eventType: evName,
          transitions: parseTransitionList(evProp.initializer, sf, source, imports, shadowed),
        });
      }
    } else if (pName === "always") {
      always = isUndefinedExpr(val) ? [] : parseTransitionList(val, sf, source, imports, shadowed);
    } else if (pName === "onDone") {
      onDone = isUndefinedExpr(val) ? [] : parseTransitionList(val, sf, source, imports, shadowed);
    } else if (pName === "tags") {
      tags = parseTags(val);
    } else if (pName === "output") {
      output = isUndefinedExpr(val)
        ? undefined
        : parseOutputSpec(val, sf, source, imports, shadowed);
    } else if (pName === "states") {
      if (!ts.isObjectLiteralExpression(val)) {
        throw new AlloyXStateUnsupportedError("Dynamic `states` object is unsupported");
      }
      for (const stProp of val.properties) {
        if (!ts.isPropertyAssignment(stProp)) {
          throw new AlloyXStateUnsupportedError("Dynamic entry in `states` object is unsupported");
        }
        const childKey = getPropName(stProp.name);
        if (childKey === null) {
          throw new AlloyXStateUnsupportedError("Computed state key in `states` is unsupported");
        }
        const childObj = unwrapExpr(stProp.initializer);
        if (!ts.isObjectLiteralExpression(childObj)) {
          throw new AlloyXStateUnsupportedError(`State "${childKey}" config must be an object literal`);
        }
        statesByKey.set(
          childKey,
          parseStateNode(childObj, childKey, [...path, childKey], sf, source, imports, shadowed),
        );
      }
    } else if (pName === "context" || pName === "types" || pName === "description" || pName === "meta") {
      // Handled at root or ignored static metadata
    } else {
      throw new AlloyXStateUnsupportedError(`Unsupported state property "${pName}"`);
    }
  }

  const on = [...onByEvent.values()];
  const states = [...statesByKey.values()];

  let kind: StateNodeKind;
  if (explicitType === "final") {
    kind = "final";
  } else if (explicitType === "compound" || states.length > 0) {
    kind = "compound";
  } else {
    kind = "atomic";
  }

  return {
    key,
    path,
    ...(customId !== undefined ? { customId } : {}),
    kind,
    ...(initial !== undefined ? { initial } : {}),
    entry,
    exit,
    on,
    always,
    onDone,
    tags,
    ...(output !== undefined ? { output } : {}),
    states,
  };
}

interface SetupConfig {
  readonly namedGuards: Map<string, CompiledFnExpr>;
  readonly namedActions: Map<string, ActionIR>;
}

function parseSetupOrImplObject(
  obj: ts.ObjectLiteralExpression,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
  target: SetupConfig,
): void {
  for (const prop of obj.properties) {
    if (!ts.isPropertyAssignment(prop)) {
      throw new AlloyXStateUnsupportedError("Dynamic property in setup/implementations is unsupported");
    }
    const key = getPropName(prop.name);
    if (key === null) {
      throw new AlloyXStateUnsupportedError("Computed key in setup/implementations is unsupported");
    }
    const val = unwrapExpr(prop.initializer);
    if (key === "types" || key === "schemas") {
      continue;
    }
    if (key === "actors" || key === "delays") {
      if (ts.isObjectLiteralExpression(val) && val.properties.length === 0) continue;
      throw new AlloyXStateUnsupportedError(`Unsupported setup property "${key}"`);
    }
    if (key === "guards") {
      if (!ts.isObjectLiteralExpression(val)) {
        throw new AlloyXStateUnsupportedError("Dynamic `guards` map is unsupported");
      }
      for (const gp of val.properties) {
        if (ts.isPropertyAssignment(gp)) {
          const gName = getPropName(gp.name);
          if (gName === null) {
            throw new AlloyXStateUnsupportedError("Computed guard key is unsupported");
          }
          target.namedGuards.set(
            gName,
            parseFnExpr(gp.initializer, sf, source, imports, shadowed),
          );
        } else if (ts.isShorthandPropertyAssignment(gp)) {
          target.namedGuards.set(gp.name.text, { kind: "raw", fnJs: gp.name.text });
        } else if (ts.isMethodDeclaration(gp)) {
          const gName = getPropName(gp.name);
          if (gName === null) throw new AlloyXStateUnsupportedError("Computed guard method is unsupported");
          const mSrc = source.slice(gp.getStart(sf), gp.getEnd());
          const pIdx = mSrc.indexOf("(");
          target.namedGuards.set(gName, { kind: "raw", fnJs: `function${mSrc.slice(pIdx)}` });
        } else {
          throw new AlloyXStateUnsupportedError("Spread in `guards` map is unsupported");
        }
      }
    } else if (key === "actions") {
      if (!ts.isObjectLiteralExpression(val)) {
        throw new AlloyXStateUnsupportedError("Dynamic `actions` map is unsupported");
      }
      for (const ap of val.properties) {
        if (ts.isPropertyAssignment(ap)) {
          const aName = getPropName(ap.name);
          if (aName === null) {
            throw new AlloyXStateUnsupportedError("Computed action key is unsupported");
          }
          target.namedActions.set(
            aName,
            parseSingleAction(ap.initializer, sf, source, imports, shadowed),
          );
        } else if (ts.isShorthandPropertyAssignment(ap)) {
          target.namedActions.set(ap.name.text, {
            kind: "effectFn",
            fn: { kind: "raw", fnJs: ap.name.text },
          });
        } else if (ts.isMethodDeclaration(ap)) {
          const aName = getPropName(ap.name);
          if (aName === null) throw new AlloyXStateUnsupportedError("Computed action method is unsupported");
          const mSrc = source.slice(ap.getStart(sf), ap.getEnd());
          const pIdx = mSrc.indexOf("(");
          target.namedActions.set(aName, {
            kind: "effectFn",
            fn: { kind: "raw", fnJs: `function${mSrc.slice(pIdx)}` },
          });
        } else {
          throw new AlloyXStateUnsupportedError("Spread in `actions` map is unsupported");
        }
      }
    } else {
      throw new AlloyXStateUnsupportedError(`Unsupported setup/implementations key "${key}"`);
    }
  }
}

export interface AnalyzedMachine {
  readonly id: number;
  readonly callExpr: ts.CallExpression;
  readonly varName?: string;
  readonly declNode?: ts.VariableDeclaration;
  readonly declScope?: ts.Node;
  readonly isTopLevel: boolean;
  readonly setupVarName?: string;
  readonly ir: MachineIR;
}

export interface AnalyzedActorCall {
  readonly callExpr: ts.CallExpression;
  readonly calleeExpr: ts.Expression;
  readonly machineId: number;
}

export interface RejectedSite {
  readonly site: string;
  readonly reason: string;
}

export interface AnalyzedXStateModule {
  readonly machines: ReadonlyArray<AnalyzedMachine>;
  readonly actorCalls: ReadonlyArray<AnalyzedActorCall>;
  readonly rejected: ReadonlyArray<RejectedSite>;
  readonly prunableSetupVars: ReadonlySet<string>;
}

function parseMachineConfigCall(
  configArg: ts.Expression,
  implArg: ts.Expression | undefined,
  setupCfg: SetupConfig | null,
  varName: string,
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): MachineIR {
  const cfgObj = unwrapExpr(configArg);
  if (!ts.isObjectLiteralExpression(cfgObj)) {
    throw new AlloyXStateUnsupportedError("Machine config must be a static object literal");
  }

  const combined: SetupConfig = {
    namedGuards: new Map(setupCfg?.namedGuards ?? []),
    namedActions: new Map(setupCfg?.namedActions ?? []),
  };

  if (implArg !== undefined) {
    const implObj = unwrapExpr(implArg);
    if (!ts.isObjectLiteralExpression(implObj)) {
      throw new AlloyXStateUnsupportedError("Machine implementations must be a static object literal");
    }
    parseSetupOrImplObject(implObj, sf, source, imports, shadowed, combined);
  }

  let machineId = "(machine)";
  let contextInit: ContextInitIR = { kind: "none" };
  let machineOutput: MachineIR["output"];

  for (const prop of cfgObj.properties) {
    if (!ts.isPropertyAssignment(prop)) continue;
    const key = getPropName(prop.name);
    if (key === "id") {
      const s = getStaticString(prop.initializer);
      if (s === null) throw new AlloyXStateUnsupportedError("Dynamic machine `id` is unsupported");
      machineId = s;
    } else if (key === "context") {
      const val = unwrapExpr(prop.initializer);
      if (ts.isArrowFunction(val) || ts.isFunctionExpression(val)) {
        // Validate context factory does not use unsupported actor APIs (`spawn`, `self`, `system`)
        parseFnExpr(val, sf, source, imports, shadowed);
        contextInit = {
          kind: "factory",
          fnJs: source.slice(val.getStart(sf), val.getEnd()),
        };
      } else if (isDefinitelyNonCallable(val)) {
        contextInit = {
          kind: "expr",
          exprJs: source.slice(val.getStart(sf), val.getEnd()),
        };
      } else {
        const badHelper = detectUnsupportedHelperCall(val, imports, shadowed);
        if (badHelper) {
          throw new AlloyXStateUnsupportedError(`Unsupported XState helper "${badHelper}" in context`);
        }
        contextInit = {
          kind: "dynamic",
          exprJs: source.slice(val.getStart(sf), val.getEnd()),
        };
      }
    } else if (key === "output") {
      machineOutput = isUndefinedExpr(prop.initializer)
        ? undefined
        : parseOutputSpec(prop.initializer, sf, source, imports, shadowed);
    }
  }

  const root = parseStateNode(cfgObj, "", [], sf, source, imports, shadowed);
  if (root.states.length === 0) {
    throw new AlloyXStateUnsupportedError("Machine has no states");
  }
  if (!root.initial) {
    throw new AlloyXStateUnsupportedError("Machine missing top-level `initial` state");
  }

  return {
    id: machineId,
    varName,
    contextInit,
    ...(machineOutput !== undefined ? { output: machineOutput } : {}),
    namedGuards: combined.namedGuards,
    namedActions: combined.namedActions,
    root,
  };
}

/**
 * Strict escape check for a named `const` machine variable.
 *
 * A compiled machine descriptor (`_makeMachine(...)`) is an internal AlloyKit
 * representation and MUST NOT escape to native `xstate.createActor(...)`,
 * external modules (`export const m` / `export { m }`), `.provide(...)`, or
 * arbitrary helper calls. Every value reference to `varName` MUST be either:
 *   - arg0 of an in-module `xstate` `createActor(varName, ...)` call, OR
 *   - a read of `varName.id`.
 */
function checkMachineEscape(
  sf: ts.SourceFile,
  varName: string,
  declNode: ts.VariableDeclaration,
  imports: XStateImportInfo,
): string | null {
  const varList = declNode.parent;
  const varStmt = varList?.parent;
  if (varStmt && ts.isVariableStatement(varStmt) && isExportedStatement(varStmt)) {
    return `Exported machine "${varName}" may escape to native xstate consumers`;
  }
  if (!(varList && ts.isVariableDeclarationList(varList) && (varList.flags & ts.NodeFlags.Const))) {
    return `Non-const machine binding "${varName}" may be reassigned dynamically`;
  }

  // Find the lexical scope block (or SourceFile) that owns `declNode`
  let declScope: ts.Node = sf;
  if (varStmt && varStmt.parent) {
    declScope = varStmt.parent;
  }

  let reason: string | null = null;
  const visit = (n: ts.Node, shadowed: ReadonlySet<string>) => {
    if (reason) return;
    if (n === declNode.name) return;

    // Detect `export { varName }` (only possible at top-level)
    if (declScope === sf && ts.isExportDeclaration(n) && n.exportClause && ts.isNamedExports(n.exportClause)) {
      for (const el of n.exportClause.elements) {
        if (!el.isTypeOnly && (el.propertyName ?? el.name).text === varName) {
          reason = `Re-exported machine "${varName}" may escape to native xstate consumers`;
          return;
        }
      }
    }

    if (ts.isIdentifier(n) && n.text === varName && isValueIdentifierReference(n) && !shadowed.has(varName)) {
      // Unwrap enclosing parens/type assertions
      let cur: ts.Node = n;
      while (
        cur.parent &&
        (ts.isParenthesizedExpression(cur.parent) ||
          ts.isAsExpression(cur.parent) ||
          ts.isSatisfiesExpression(cur.parent) ||
          ts.isNonNullExpression(cur.parent))
      ) {
        cur = cur.parent;
      }
      const p = cur.parent;
      // Allowed 1: `createActor(varName, ...)`
      if (
        p &&
        ts.isCallExpression(p) &&
        p.arguments[0] === cur &&
        isXStateCall(p.expression, "createActor", imports, shadowed)
      ) {
        return;
      }
      // Allowed 2: `varName.id` read (not method call / assignment)
      if (p && ts.isPropertyAccessExpression(p) && p.expression === cur) {
        if (UNSUPPORTED_MACHINE_METHODS.has(p.name.text)) {
          reason = `Dynamic machine method ".${p.name.text}()" on "${varName}"`;
          return;
        }
        if (p.name.text === "id") {
          return;
        }
      }
      reason = `Machine "${varName}" escapes to non-createActor reference`;
      return;
    }

    const nextSh = n === declScope ? shadowed : extendShadowedScope(n, shadowed);
    ts.forEachChild(n, (c) => visit(c, nextSh));
  };
  visit(declScope, new Set());
  return reason;
}

/** Check whether an inline `createMachine(...)` expression is directly arg0 of `createActor(...)`. */
function isDirectCreateActorArg(
  callNode: ts.CallExpression,
  imports: XStateImportInfo,
  shadowed: ReadonlySet<string>,
): boolean {
  let cur: ts.Node = callNode;
  while (
    cur.parent &&
    (ts.isParenthesizedExpression(cur.parent) ||
      ts.isAsExpression(cur.parent) ||
      ts.isSatisfiesExpression(cur.parent) ||
      ts.isNonNullExpression(cur.parent))
  ) {
    cur = cur.parent;
  }
  const p = cur.parent;
  return Boolean(
    p &&
      ts.isCallExpression(p) &&
      p.arguments[0] === cur &&
      isXStateCall(p.expression, "createActor", imports, shadowed),
  );
}

/** Find the lexical VariableDeclaration (or null if non-variable binding) visible for `varName` at `refNode`. */
function findNearestDecl(refNode: ts.Node, varName: string): ts.Node | null {
  let cur: ts.Node | undefined = refNode.parent;
  while (cur) {
    if (ts.isBlock(cur) || ts.isSourceFile(cur)) {
      for (const stmt of cur.statements) {
        if (ts.isVariableStatement(stmt)) {
          for (const d of stmt.declarationList.declarations) {
            if (ts.isIdentifier(d.name) && d.name.text === varName) {
              return d;
            }
          }
        } else if (
          (ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) &&
          stmt.name?.text === varName
        ) {
          return stmt;
        }
      }
    } else if (
      ts.isFunctionDeclaration(cur) ||
      ts.isFunctionExpression(cur) ||
      ts.isArrowFunction(cur) ||
      ts.isMethodDeclaration(cur)
    ) {
      for (const p of cur.parameters) {
        if (ts.isIdentifier(p.name) && p.name.text === varName) {
          return p;
        }
      }
    }
    cur = cur.parent;
  }
  return null;
}

/**
 * Analyze all static XState v5 machines and matching `createActor(...)` call sites in `sf`.
 */
export function analyzeXStateModule(
  sf: ts.SourceFile,
  source: string,
  imports: XStateImportInfo,
): AnalyzedXStateModule {
  const rejected: RejectedSite[] = [];
  const setupVars = new Map<string, { readonly cfg: SetupConfig; readonly isExported: boolean }>();

  // 1. Collect top-level `const s = setup({ ... })` declarations
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    if (!(stmt.declarationList.flags & ts.NodeFlags.Const)) continue;
    const exported = isExportedStatement(stmt);
    for (const decl of stmt.declarationList.declarations) {
      if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
      const init = unwrapExpr(decl.initializer);
      if (
        ts.isCallExpression(init) &&
        isXStateCall(init.expression, "setup", imports, new Set())
      ) {
        const cfg: SetupConfig = { namedGuards: new Map(), namedActions: new Map() };
        try {
          if (init.arguments.length === 1 && init.arguments[0]) {
            const arg0 = unwrapExpr(init.arguments[0]);
            if (!ts.isObjectLiteralExpression(arg0)) {
              throw new AlloyXStateUnsupportedError("setup() argument must be an object literal");
            }
            parseSetupOrImplObject(arg0, sf, source, imports, new Set(), cfg);
          } else if (init.arguments.length > 1) {
            throw new AlloyXStateUnsupportedError("setup() expects at most 1 argument");
          }
          setupVars.set(decl.name.text, { cfg, isExported: exported });
        } catch (err) {
          if (err instanceof AlloyXStateUnsupportedError) {
            rejected.push({ site: `setup:${decl.name.text}`, reason: err.message });
          } else {
            throw err;
          }
        }
      }
    }
  }

  // 2. Walk AST to find `setup({...}).createMachine(...)`, `setupVar.createMachine(...)`, and `createMachine(...)`
  const machines: AnalyzedMachine[] = [];
  const machineByDecl = new Map<ts.Node, AnalyzedMachine>();
  const machineByCall = new Map<ts.CallExpression, AnalyzedMachine>();
  const usedSetupVars = new Set<string>();
  let nextId = 0;

  const visitMachines = (node: ts.Node, shadowed: ReadonlySet<string>, isTopLevel: boolean) => {
    const nextSh = extendShadowedScope(node, shadowed);

    if (ts.isCallExpression(node)) {
      let matched = false;
      let setupCfg: SetupConfig | null = null;
      let setupVarName: string | undefined;
      let configArg: ts.Expression | undefined;
      let implArg: ts.Expression | undefined;

      // Case A: `createMachine(config, impls?)`
      if (isXStateCall(node.expression, "createMachine", imports, shadowed)) {
        matched = true;
        configArg = node.arguments[0];
        implArg = node.arguments[1];
      }
      // Case B: `setup({...}).createMachine(config)` or `setupVar.createMachine(config)`
      else if (
        ts.isPropertyAccessExpression(node.expression) &&
        node.expression.name.text === "createMachine"
      ) {
        const recv = unwrapExpr(node.expression.expression);
        if (
          ts.isCallExpression(recv) &&
          isXStateCall(recv.expression, "setup", imports, shadowed)
        ) {
          matched = true;
          configArg = node.arguments[0];
          const cfg: SetupConfig = { namedGuards: new Map(), namedActions: new Map() };
          try {
            if (recv.arguments.length === 1 && recv.arguments[0]) {
              const sArg = unwrapExpr(recv.arguments[0]);
              if (!ts.isObjectLiteralExpression(sArg)) {
                throw new AlloyXStateUnsupportedError("setup() argument must be an object literal");
              }
              parseSetupOrImplObject(sArg, sf, source, imports, shadowed, cfg);
            } else if (recv.arguments.length > 1) {
              throw new AlloyXStateUnsupportedError("setup() expects at most 1 argument");
            }
            setupCfg = cfg;
          } catch (err) {
            if (err instanceof AlloyXStateUnsupportedError) {
              rejected.push({ site: "setup().createMachine", reason: err.message });
              return;
            }
            throw err;
          }
        } else if (
          ts.isIdentifier(recv) &&
          !shadowed.has(recv.text)
        ) {
          const setupEntry = setupVars.get(recv.text);
          if (setupEntry) {
            matched = true;
            configArg = node.arguments[0];
            setupCfg = setupEntry.cfg;
            setupVarName = recv.text;
          }
        }
      }

      if (matched) {
        // Determine enclosing variable declaration if `const m = createMachine(...)`
        let varName: string | undefined;
        let varDeclNode: ts.VariableDeclaration | undefined;
        let declScope: ts.Node | undefined;
        let declTopLevel = false;
        let curParent: ts.Node | undefined = node.parent;
        while (
          curParent &&
          (ts.isParenthesizedExpression(curParent) ||
            ts.isAsExpression(curParent) ||
            ts.isSatisfiesExpression(curParent))
        ) {
          curParent = curParent.parent;
        }
        if (curParent && ts.isVariableDeclaration(curParent) && ts.isIdentifier(curParent.name)) {
          varName = curParent.name.text;
          varDeclNode = curParent;
          const varList = curParent.parent;
          const varStmt = varList?.parent;
          declScope = varStmt?.parent ?? sf;
          declTopLevel = varStmt?.parent === sf;
        }

        const siteName = varName ? `machine:${varName}` : `machine#${nextId}`;
        try {
          if (!configArg) {
            throw new AlloyXStateUnsupportedError("createMachine() missing config argument");
          }
          if (varName && varDeclNode) {
            const escapeReason = checkMachineEscape(sf, varName, varDeclNode, imports);
            if (escapeReason) {
              throw new AlloyXStateUnsupportedError(escapeReason);
            }
          } else if (!isDirectCreateActorArg(node, imports, shadowed)) {
            throw new AlloyXStateUnsupportedError(
              "Inline machine escapes non-createActor position",
            );
          }
          const ir = parseMachineConfigCall(
            configArg,
            implArg,
            setupCfg,
            varName ?? `__anon_${nextId}`,
            sf,
            source,
            imports,
            shadowed,
          );
          const analyzedM: AnalyzedMachine = {
            id: nextId++,
            callExpr: node,
            ...(varName !== undefined ? { varName } : {}),
            ...(varDeclNode !== undefined ? { declNode: varDeclNode } : {}),
            ...(declScope !== undefined ? { declScope } : {}),
            isTopLevel: declTopLevel || isTopLevel,
            ...(setupVarName !== undefined ? { setupVarName } : {}),
            ir,
          };
          machines.push(analyzedM);
          machineByCall.set(node, analyzedM);
          if (varDeclNode) machineByDecl.set(varDeclNode, analyzedM);
          if (setupVarName) usedSetupVars.add(setupVarName);
        } catch (err) {
          if (err instanceof AlloyXStateUnsupportedError) {
            rejected.push({ site: siteName, reason: err.message });
          } else {
            throw err;
          }
        }
        return;
      }
    }

    const childTopLevel = isTopLevel && (ts.isSourceFile(node) || ts.isVariableStatement(node));
    ts.forEachChild(node, (c) => visitMachines(c, nextSh, childTopLevel));
  };
  visitMachines(sf, new Set(), true);

  // 3. Find `createActor(machine, options?)` calls targeting lexically resolved compiled machines
  const actorCalls: AnalyzedActorCall[] = [];
  const taintedMachineIds = new Set<number>();

  const visitActors = (node: ts.Node, shadowed: ReadonlySet<string>) => {
    const nextSh = extendShadowedScope(node, shadowed);
    if (ts.isCallExpression(node) && isXStateCall(node.expression, "createActor", imports, shadowed)) {
      const arg0 = node.arguments[0] ? unwrapExpr(node.arguments[0]) : undefined;
      const arg1 = node.arguments[1] ? unwrapExpr(node.arguments[1]) : undefined;

      let matchedMachine: AnalyzedMachine | undefined;
      if (arg0 && ts.isIdentifier(arg0)) {
        const nearest = findNearestDecl(arg0, arg0.text);
        if (nearest) {
          matchedMachine = machineByDecl.get(nearest);
        }
      } else if (arg0 && ts.isCallExpression(arg0)) {
        matchedMachine = machineByCall.get(arg0);
      }

      if (matchedMachine !== undefined) {
        // Check actor options for unsupported keys (`snapshot`, `inspect`, `systemId`, `parent`, `id`)
        let optsOk = true;
        let badReason = "";
        if (arg1 !== undefined && !isUndefinedExpr(arg1)) {
          if (!ts.isObjectLiteralExpression(arg1)) {
            optsOk = false;
            badReason = "Dynamic createActor options object is unsupported";
          } else {
            for (const prop of arg1.properties) {
              if (!ts.isPropertyAssignment(prop) && !ts.isShorthandPropertyAssignment(prop)) {
                optsOk = false;
                badReason = "Spread/dynamic property in createActor options is unsupported";
                break;
              }
              const k = getPropName(prop.name);
              if (k !== "input") {
                optsOk = false;
                badReason = `Unsupported createActor option "${k ?? "?"}"`;
                break;
              }
            }
          }
        }

        if (!optsOk) {
          rejected.push({
            site: `createActor:${matchedMachine.varName ?? "inline"}`,
            reason: badReason,
          });
          taintedMachineIds.add(matchedMachine.id);
        } else {
          actorCalls.push({
            callExpr: node,
            calleeExpr: node.expression,
            machineId: matchedMachine.id,
          });
        }
      }
    }
    ts.forEachChild(node, (c) => visitActors(c, nextSh));
  };
  visitActors(sf, new Set());

  // Filter out any machines tainted by unsupported createActor options
  const finalMachines = machines.filter((m) => !taintedMachineIds.has(m.id));
  const finalMachineIds = new Set(finalMachines.map((m) => m.id));
  const finalActors = actorCalls.filter((a) => finalMachineIds.has(a.machineId));

  // Identify prunable non-exported `setup(...)` bindings
  const prunableSetupVars = new Set<string>();
  for (const name of usedSetupVars) {
    const info = setupVars.get(name);
    if (info && !info.isExported) {
      // Ensure `name` is not referenced outside compiled `.createMachine()` calls
      let refsOutside = 0;
      const countRefs = (n: ts.Node) => {
        if (ts.isIdentifier(n) && n.text === name && isValueIdentifierReference(n)) {
          refsOutside++;
        }
        ts.forEachChild(n, countRefs);
      };
      countRefs(sf);
      // After replacing `.createMachine(...)` calls, `pruneDeadCode` will verify 0 live refs!
      if (refsOutside > 0) {
        prunableSetupVars.add(name);
      }
    }
  }

  return {
    machines: finalMachines,
    actorCalls: finalActors,
    rejected,
    prunableSetupVars,
  };
}
