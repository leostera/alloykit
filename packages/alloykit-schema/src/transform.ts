/**
 * Unified AlloyKitAdapter for @alloykit/schema.
 *
 * Compiles Zod (v3/v4), Valibot, ArkType, and Yup schemas ahead-of-time into
 * standalone, zero-eval, zero-schema-library JavaScript validators directly inside
 * transformed modules, reusing `@alloykit/core` for build-time expression slicing,
 * non-overlapping text edits, and fixpoint dead-code/import pruning.
 */

import ts from "typescript";
import {
  applyTextEdits,
  collectBindingNames,
  collectImportBindings,
  evaluateExpressionSlices,
  extendShadowedScope,
  isExportedStatement,
  isValueIdentifierReference,
  pickSafePrefix,
  pruneDeadCode,
  readCachedSourceFile,
  resolveRelativeModulePath,
  resolveTargetProfile,
  type AlloyKitAdapter,
  type AlloyKitTargetInput,
  type AlloyKitAdapterContext,
  type BatchedSliceOutcome,
  type TextEdit,
} from "@alloykit/core";
import {
  createSharedEmitRegistry,
  emitInlineParser,
  emitInlineStringifier,
  type ParserResultStyle,
} from "./codegen.js";
import { AlloySchemaCompileError, type CompiledIR } from "./ir.js";
import { extractArkTypeAllowsIR, extractArkTypeIR, isArkTypeSchema } from "./arktype.js";
import { extractValibotIR, isValibotSchema } from "./valibot.js";
import { extractYupCastIR, extractYupIR, isYupSchema } from "./yup.js";
import { extractZodIR, isZodSchema } from "./zod.js";

export type SchemaFrontendId = "zod" | "valibot" | "arktype" | "yup";

export interface SchemaTransformOptions {
  /** Override the runtime helper import specifier (default: "@alloykit/schema/runtime"). */
  readonly runtimeModule?: string;
  /** Automatically optimize native library call sites with zero code changes (default: true). */
  readonly auto?: boolean;
  /** How to handle uncompilable schemas (default: "fallback"). */
  readonly onUnsupported?: "fallback" | "warn" | "error";
  /** Target triple or short alias (e.g. "cloudflare-workerd-v8", "oven-bun-jsc", "mozilla-firefox-spidermonkey"). */
  readonly target?: AlloyKitTargetInput;
  /** Extra node_modules paths for build-time schema evaluation. */
  readonly nodePaths?: ReadonlyArray<string>;
  /** Diagnostic callback. */
  readonly onDiagnostic?: AlloyKitAdapterContext["onDiagnostic"];
}

export interface SchemaTransformResult {
  readonly code: string;
  readonly compiledSites: number;
  readonly fallbackSites: number;
}

const ZOD_SPECIFIERS = new Set([
  "zod",
  "zod/v4",
  "zod/v3",
  "zod/mini",
  "zod/v4-mini",
  "zod/v4/mini",
  "zod/v4/classic",
]);
const VALIBOT_SPECIFIERS = new Set(["valibot"]);
const ARKTYPE_SPECIFIERS = new Set(["arktype"]);
const YUP_SPECIFIERS = new Set(["yup"]);
const MACRO_SPECIFIERS = new Set(["@alloykit/schema"]);
const JSON_SCHEMA_SPECIFIERS = new Set(["@valibot/to-json-schema", "zod-to-json-schema"]);
const HONO_STANDARD_VALIDATOR_SPEC = "@hono/standard-validator";
const HONO_ZOD_VALIDATOR_SPEC = "@hono/zod-validator";

export function isSchemaLibrarySpecifier(spec: string): boolean {
  return (
    ZOD_SPECIFIERS.has(spec) ||
    spec.startsWith("zod/") ||
    VALIBOT_SPECIFIERS.has(spec) ||
    ARKTYPE_SPECIFIERS.has(spec) ||
    YUP_SPECIFIERS.has(spec) ||
    MACRO_SPECIFIERS.has(spec) ||
    JSON_SCHEMA_SPECIFIERS.has(spec)
  );
}

/** Detect which schema library a live runtime object belongs to and extract its CompiledIR. */
export function extractAnySchemaIR(
  schema: unknown,
  variant: "default" | "allows" | "cast" = "default",
): { readonly frontend: SchemaFrontendId; readonly ir: CompiledIR } {
  if (isZodSchema(schema)) {
    return { frontend: "zod", ir: extractZodIR(schema) };
  }
  if (isValibotSchema(schema)) {
    return { frontend: "valibot", ir: extractValibotIR(schema) };
  }
  if (isYupSchema(schema)) {
    return {
      frontend: "yup",
      ir: variant === "cast" ? extractYupCastIR(schema) : extractYupIR(schema),
    };
  }
  if (isArkTypeSchema(schema)) {
    return {
      frontend: "arktype",
      ir: variant === "allows" ? extractArkTypeAllowsIR(schema) : extractArkTypeIR(schema),
    };
  }
  throw new AlloySchemaCompileError(
    "$",
    "unrecognized schema object (expected a Zod v3/v4, Valibot, ArkType, or Yup schema)",
  );
}

interface CandidateCallSite {
  readonly callNode: ts.CallExpression;
  readonly schemaExpr: ts.Expression;
  readonly argExpr: ts.Expression | null;
  readonly kind:
    | "macro_compile"
    | "zod_compile"
    | "macro_json"
    | "macro_stringify"
    | "auto"
    | "schema_arg"
    | "json_schema_fold";
  readonly autoStyle?: ParserResultStyle;
  readonly autoMethod?: "parse" | "safeParse" | "is" | "apply" | "standardValidate";
  readonly requireFrontend?: SchemaFrontendId;
  readonly extractVariant: "default" | "allows" | "cast";
  readonly label: string;
}

interface SchemaHelperInnerCall {
  readonly callNode: ts.CallExpression;
  readonly argExpr: ts.Expression;
  readonly method: "parse" | "safeParse" | "is";
}

interface SchemaHelperCandidate {
  readonly fnName: string;
  readonly paramName: string;
  readonly paramIdx: number;
  readonly style: "valibot" | "zod" | "yup";
  /** `null` for bare `schema`; otherwise template containing `\0PARAM\0` (e.g. `v.array(\0PARAM\0)`). */
  readonly wrapperTemplate: string | null;
  readonly innerCalls: ReadonlyArray<SchemaHelperInnerCall>;
  readonly callSites: ReadonlyArray<{ readonly callNode: ts.CallExpression; readonly schemaArg: ts.Expression }>;
}

const WRAPPER_PARAM_SENTINEL = "\0PARAM\0";

function referencesAnyIdentifier(node: ts.Node, names: ReadonlySet<string>): boolean {
  let found = false;
  const visit = (n: ts.Node): void => {
    if (found) return;
    if (ts.isTypeNode(n)) return;
    if (ts.isIdentifier(n) && names.has(n.text)) {
      found = true;
      return;
    }
    ts.forEachChild(n, visit);
  };
  visit(node);
  return found;
}

function referencesAnyShadowedIdentifier(
  node: ts.Node,
  shadowed: ReadonlySet<string>,
): boolean {
  if (shadowed.size === 0) return false;
  let found = false;
  const visit = (n: ts.Node, localBound: ReadonlySet<string>): void => {
    if (found || ts.isTypeNode(n)) return;
    if (
      ts.isIdentifier(n) &&
      shadowed.has(n.text) &&
      !localBound.has(n.text) &&
      isValueIdentifierReference(n)
    ) {
      found = true;
      return;
    }
    const nextLocal = extendShadowedScope(n, localBound);
    ts.forEachChild(n, (c) => visit(c, nextLocal));
  };
  visit(node, new Set());
  return found;
}

/**
 * Build a hoistable template for a Valibot schema wrapper expression around `paramName`
 * (e.g. `v.array(row)` -> `v.array(\0PARAM\0)`). Returns `null` if the wrapper references
 * any other shadowed local binding besides `paramName`.
 */
function buildValibotWrapperTemplate(
  arg0: ts.Expression,
  paramName: string,
  enclosingLocals: ReadonlySet<string>,
  sf: ts.SourceFile,
  source: string,
): string | null {
  const spans: Array<{ start: number; end: number }> = [];
  let unsafe = false;

  const walk = (n: ts.Node, localBound: ReadonlySet<string>): void => {
    if (unsafe || ts.isTypeNode(n)) return;
    if (ts.isIdentifier(n) && isValueIdentifierReference(n) && !localBound.has(n.text)) {
      if (n.text === paramName) {
        spans.push({ start: n.getStart(sf), end: n.getEnd() });
        return;
      }
      if (enclosingLocals.has(n.text)) {
        unsafe = true;
        return;
      }
    }
    const nextLocal = extendShadowedScope(n, localBound);
    ts.forEachChild(n, (c) => walk(c, nextLocal));
  };

  walk(arg0, new Set());
  if (unsafe || spans.length === 0) return null;

  const baseStart = arg0.getStart(sf);
  const rawText = source.slice(baseStart, arg0.getEnd());
  spans.sort((a, b) => a.start - b.start);
  let out = "";
  let cursor = 0;
  for (const sp of spans) {
    out += rawText.slice(cursor, sp.start - baseStart) + WRAPPER_PARAM_SENTINEL;
    cursor = sp.end - baseStart;
  }
  out += rawText.slice(cursor);
  return out;
}

function unwrapParens(expr: ts.Expression): ts.Expression {
  let cur = expr;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return cur;
}

function isFunctionOrClassInit(expr: ts.Expression): boolean {
  const inner = unwrapParens(expr);
  return (
    ts.isArrowFunction(inner) ||
    ts.isFunctionExpression(inner) ||
    ts.isClassExpression(inner)
  );
}

/**
 * Collect top-level `const` bindings transitively initialized using a given library's
 * imported identifiers (e.g. `const User = z.object(...)`, `const Order = z.object({ user: User })`).
 */
function collectLibraryDerivedBindings(
  sf: ts.SourceFile,
  seedNames: ReadonlySet<string>,
  macroNames: ReadonlySet<string>,
): {
  readonly allNames: Set<string>;
  readonly prunableNames: Set<string>;
  readonly schemaConstNames: Set<string>;
} {
  const allNames = new Set<string>(seedNames);
  const prunableNames = new Set<string>();
  const schemaConstNames = new Set<string>();
  if (seedNames.size === 0) return { allNames, prunableNames, schemaConstNames };

  let changed = true;
  while (changed) {
    changed = false;
    for (const stmt of sf.statements) {
      if (!ts.isVariableStatement(stmt)) continue;
      if ((stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;
      for (const decl of stmt.declarationList.declarations) {
        if (!decl.initializer) continue;
        // Skip declarations that execute a parse/validation/compile call rather than defining a schema
        if (isValidationExecutionExpr(decl.initializer, macroNames)) continue;
        if (!referencesAnyIdentifier(decl.initializer, allNames)) continue;
        const isFnOrClass = isFunctionOrClassInit(decl.initializer);
        const bound = new Set<string>();
        collectBindingNames(decl.name, bound);
        for (const b of bound) {
          if (!allNames.has(b)) {
            allNames.add(b);
            if (!isFnOrClass) {
              prunableNames.add(b);
              schemaConstNames.add(b);
            }
            changed = true;
          }
        }
      }
    }
  }
  return { allNames, prunableNames, schemaConstNames };
}

function isExplicitMacroCall(expr: ts.Expression, macroNames: ReadonlySet<string>): boolean {
  const inner = unwrapParens(expr);
  return (
    ts.isCallExpression(inner) &&
    ts.isIdentifier(inner.expression) &&
    macroNames.has(inner.expression.text)
  );
}

function isPureJsonTree(val: unknown, seen: Set<object>): boolean {
  if (val === null || typeof val === "string" || typeof val === "boolean") return true;
  if (typeof val === "number") return Number.isFinite(val);
  if (typeof val !== "object") return false;
  if (seen.has(val)) return false;
  seen.add(val);
  if (Array.isArray(val)) {
    for (let i = 0; i < val.length; i++) {
      if (!(i in val) || !isPureJsonTree(val[i], seen)) return false;
    }
    seen.delete(val);
    return true;
  }
  const proto: unknown = Object.getPrototypeOf(val);
  if (proto !== Object.prototype && proto !== null) return false;
  for (const key of Object.keys(val)) {
    const propVal = (val as Record<string, unknown>)[key];
    if (propVal === undefined) continue;
    if (!isPureJsonTree(propVal, seen)) return false;
  }
  seen.delete(val);
  return true;
}

function isValidationExecutionExpr(expr: ts.Expression, macroNames: ReadonlySet<string>): boolean {
  if (!ts.isCallExpression(expr)) return false;
  if (ts.isIdentifier(expr.expression) && macroNames.has(expr.expression.text)) return true;
  if (ts.isPropertyAccessExpression(expr.expression)) {
    const m = expr.expression.name.text;
    if (
      m === "parse" ||
      m === "safeParse" ||
      m === "parseAsync" ||
      m === "safeParseAsync" ||
      m === "assert" ||
      m === "allows" ||
      m === "validateSync" ||
      m === "validate" ||
      m === "isValidSync" ||
      m === "isValid" ||
      m === "cast" ||
      m === "is" ||
      m === "toJSONSchema" ||
      m === "toJsonSchema" ||
      m === "zodToJsonSchema" ||
      m === "input" ||
      m === "output" ||
      m === "query" ||
      m === "mutation" ||
      m === "router"
    ) {
      return true;
    }
  }
  return false;
}

/**
 * Collect top-level non-exported helper functions that accept a schema parameter
 * (e.g. `async function parseJsonBody(c, schema) { ... v.safeParse(schema, raw) ... }`)
 * and are only ever called directly with schema arguments.
 */
function collectSchemaHelperCandidates(
  sf: ts.SourceFile,
  source: string,
  valibotNamespaces: ReadonlySet<string>,
  valibotNamedFns: ReadonlyMap<string, "parse" | "safeParse" | "is">,
  zodSeeds: ReadonlySet<string>,
  yupSeeds: ReadonlySet<string>,
  macroNames: ReadonlySet<string>,
): { readonly helpers: SchemaHelperCandidate[]; readonly suppressedInnerCalls: Set<ts.CallExpression> } {
  interface HelperParamInfo {
    readonly name: string;
    readonly hasDefaultOrOptional: boolean;
    readonly initializer?: ts.Expression;
  }
  const fnDefs = new Map<
    string,
    {
      readonly node: ts.FunctionDeclaration | ts.ArrowFunction | ts.FunctionExpression;
      readonly isArrow: boolean;
      readonly params: ReadonlyArray<HelperParamInfo>;
      readonly body: ts.ConciseBody;
    }
  >();

  const extractParams = (
    parameters: ts.NodeArray<ts.ParameterDeclaration>,
  ): HelperParamInfo[] | null => {
    const params: HelperParamInfo[] = [];
    for (const p of parameters) {
      if (p.dotDotDotToken || !ts.isIdentifier(p.name)) return null;
      params.push({
        name: p.name.text,
        hasDefaultOrOptional: Boolean(p.initializer || p.questionToken),
        ...(p.initializer ? { initializer: p.initializer } : {}),
      });
    }
    return params.length > 0 ? params : null;
  };

  for (const stmt of sf.statements) {
    if (isExportedStatement(stmt)) continue;
    if (ts.isFunctionDeclaration(stmt) && stmt.name && stmt.body) {
      const params = extractParams(stmt.parameters);
      if (params) fnDefs.set(stmt.name.text, { node: stmt, isArrow: false, params, body: stmt.body });
    } else if (ts.isVariableStatement(stmt) && (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0) {
      for (const d of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(d.name) || !d.initializer) continue;
        const init = unwrapParens(d.initializer);
        if (!ts.isArrowFunction(init) && !ts.isFunctionExpression(init)) continue;
        const params = extractParams(init.parameters);
        if (params) {
          fnDefs.set(d.name.text, {
            node: init,
            isArrow: ts.isArrowFunction(init),
            params,
            body: init.body,
          });
        }
      }
    }
  }

  if (fnDefs.size === 0) return { helpers: [], suppressedInnerCalls: new Set() };

  // Find (fnName, paramIdx) pairs where param is ONLY used as schema operand of one frontend style
  const rawHelpers: Array<Omit<SchemaHelperCandidate, "callSites">> = [];
  for (const [fnName, def] of fnDefs) {
    for (let paramIdx = 0; paramIdx < def.params.length; paramIdx++) {
      const paramInfo = def.params[paramIdx]!;
      // Never specialize a schema parameter that can receive a default value or be omitted
      if (paramInfo.hasDefaultOrOptional) continue;
      const paramName = paramInfo.name;
      let style: "valibot" | "zod" | "yup" | null = null;
      let wrapperTemplate: string | null | undefined = undefined;
      let valid = true;
      const innerCalls: SchemaHelperInnerCall[] = [];
      const seenInnerCallNodes = new Set<ts.CallExpression>();

      const helperParamLocals = new Set<string>(def.params.map((p) => p.name));
      helperParamLocals.delete(paramName);

      const matchValibotCallMethod = (
        call: ts.CallExpression,
        shadowed: ReadonlySet<string>,
      ): "parse" | "safeParse" | "is" | undefined => {
        if (call.questionDotToken || call.arguments.length !== 2) return undefined;
        if (
          ts.isPropertyAccessExpression(call.expression) &&
          !call.expression.questionDotToken &&
          ts.isIdentifier(call.expression.expression) &&
          valibotNamespaces.has(call.expression.expression.text) &&
          !shadowed.has(call.expression.expression.text)
        ) {
          const m = call.expression.name.text;
          if (m === "parse" || m === "safeParse" || m === "is") return m;
        } else if (ts.isIdentifier(call.expression) && !shadowed.has(call.expression.text)) {
          return valibotNamedFns.get(call.expression.text);
        }
        return undefined;
      };

      const scan = (n: ts.Node, shadowed: ReadonlySet<string>, inNestedNonArrowFn: boolean): void => {
        if (!valid || ts.isTypeNode(n)) return;

        // Function-scoped `var` redeclaring `paramName` inside the helper mutates the schema binding
        if (
          !inNestedNonArrowFn &&
          ts.isVariableDeclarationList(n) &&
          (n.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0
        ) {
          const varBound = new Set<string>();
          for (const d of n.declarations) collectBindingNames(d.name, varBound);
          if (varBound.has(paramName)) {
            valid = false;
            return;
          }
        }

        // Non-arrow helper accessing `arguments` observes the raw schema argument directly
        if (
          !def.isArrow &&
          !inNestedNonArrowFn &&
          ts.isIdentifier(n) &&
          n.text === "arguments" &&
          !shadowed.has("arguments") &&
          isValueIdentifierReference(n)
        ) {
          valid = false;
          return;
        }

        const nextShadow = n !== def.node ? extendShadowedScope(n, shadowed) : shadowed;
        const nextNestedNonArrow =
          inNestedNonArrowFn ||
          (n !== def.node &&
            (ts.isFunctionDeclaration(n) ||
              ts.isFunctionExpression(n) ||
              ts.isMethodDeclaration(n) ||
              ts.isGetAccessorDeclaration(n) ||
              ts.isSetAccessorDeclaration(n) ||
              ts.isConstructorDeclaration(n)));

        if (ts.isIdentifier(n) && n.text === paramName && !shadowed.has(paramName) && isValueIdentifierReference(n)) {
          const p = n.parent;
          // Valibot bare: v.safeParse(schema, raw) / safeParse(schema, raw)
          if (ts.isCallExpression(p) && p.arguments[0] === n) {
            const vMethod = matchValibotCallMethod(p, shadowed);
            if (
              vMethod &&
              (style === null || style === "valibot") &&
              (wrapperTemplate === undefined || wrapperTemplate === null)
            ) {
              style = "valibot";
              wrapperTemplate = null;
              if (!seenInnerCallNodes.has(p)) {
                seenInnerCallNodes.add(p);
                innerCalls.push({ callNode: p, argExpr: p.arguments[1]!, method: vMethod });
              }
              return;
            }
          }
          // Valibot wrapped: e.g. v.safeParse(v.array(row), rows)
          let cur: ts.Node = n;
          while (cur.parent && cur.parent !== def.body && !ts.isFunctionLike(cur.parent)) {
            const parent = cur.parent;
            if (ts.isCallExpression(parent) && parent.arguments[0] === cur) {
              const vMethod = matchValibotCallMethod(parent, shadowed);
              if (vMethod && (style === null || style === "valibot")) {
                const enclosingLocals = new Set<string>(helperParamLocals);
                for (const s of shadowed) enclosingLocals.add(s);
                enclosingLocals.delete(paramName);
                const tmpl = buildValibotWrapperTemplate(
                  parent.arguments[0]!,
                  paramName,
                  enclosingLocals,
                  sf,
                  source,
                );
                if (tmpl !== null && (wrapperTemplate === undefined || wrapperTemplate === tmpl)) {
                  style = "valibot";
                  wrapperTemplate = tmpl;
                  if (!seenInnerCallNodes.has(parent)) {
                    seenInnerCallNodes.add(parent);
                    innerCalls.push({ callNode: parent, argExpr: parent.arguments[1]!, method: vMethod });
                  }
                  return;
                }
              }
            }
            cur = parent;
          }
          // Zod: schema.safeParse(raw) / schema.parse(raw)
          // Yup: schema.validateSync(raw) / schema.isValidSync(raw)
          if (
            ts.isPropertyAccessExpression(p) &&
            !p.questionDotToken &&
            p.expression === n &&
            ts.isCallExpression(p.parent) &&
            !p.parent.questionDotToken &&
            p.parent.expression === p &&
            p.parent.arguments.length === 1 &&
            (wrapperTemplate === undefined || wrapperTemplate === null)
          ) {
            const m = p.name.text;
            if (zodSeeds.size > 0 && (m === "parse" || m === "safeParse") && (style === null || style === "zod")) {
              style = "zod";
              wrapperTemplate = null;
              if (!seenInnerCallNodes.has(p.parent)) {
                seenInnerCallNodes.add(p.parent);
                innerCalls.push({ callNode: p.parent, argExpr: p.parent.arguments[0]!, method: m });
              }
              return;
            }
            if (yupSeeds.size > 0 && (m === "validateSync" || m === "isValidSync") && (style === null || style === "yup")) {
              style = "yup";
              wrapperTemplate = null;
              if (!seenInnerCallNodes.has(p.parent)) {
                seenInnerCallNodes.add(p.parent);
                innerCalls.push({ callNode: p.parent, argExpr: p.parent.arguments[0]!, method: m === "isValidSync" ? "is" : "parse" });
              }
              return;
            }
          }
          // Any other use of schemaParam -> unsafe to specialize!
          valid = false;
          return;
        }
        ts.forEachChild(n, (c) => scan(c, nextShadow, nextNestedNonArrow));
      };

      // Also scan sibling parameter default initializers (e.g. `kind = schema.type`)
      for (let j = 0; j < def.params.length; j++) {
        if (j === paramIdx) continue;
        const siblingInit = def.params[j]!.initializer;
        if (siblingInit) scan(siblingInit, new Set(), false);
        if (!valid) break;
      }
      if (valid) scan(def.body, new Set(), false);
      if (valid && style && innerCalls.length > 0) {
        rawHelpers.push({
          fnName,
          paramName,
          paramIdx,
          style,
          wrapperTemplate: wrapperTemplate ?? null,
          innerCalls,
        });
        break; // At most one schema param per helper
      }
    }
  }

  if (rawHelpers.length === 0) return { helpers: [], suppressedInnerCalls: new Set() };

  // Collect ALL references to each candidate helper across the file; bail if helper escapes!
  const helperByName = new Map(rawHelpers.map((h) => [h.fnName, h]));
  const callsByName = new Map<string, Array<{ readonly callNode: ts.CallExpression; readonly schemaArg: ts.Expression }>>();
  const escapedHelpers = new Set<string>();

  const scanCalls = (n: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (ts.isTypeNode(n)) return;

    // `export { parseBody }` / `export { parseBody as validate }` escapes the helper to external callers
    if (ts.isExportDeclaration(n) && !n.moduleSpecifier && n.exportClause && ts.isNamedExports(n.exportClause)) {
      for (const el of n.exportClause.elements) {
        const localName = (el.propertyName ?? el.name).text;
        if (helperByName.has(localName)) escapedHelpers.add(localName);
      }
      return;
    }

    // Do NOT shadow a helper's own name inside its own FunctionDeclaration so self-recursive calls are tracked!
    let nextShadow: ReadonlySet<string>;
    if (ts.isFunctionDeclaration(n) && n.name && fnDefs.get(n.name.text)?.node === n) {
      const paramNames = new Set<string>();
      for (const p of n.parameters) collectBindingNames(p.name, paramNames);
      if (paramNames.size > 0) {
        const copy = new Set(shadowed);
        for (const pn of paramNames) copy.add(pn);
        nextShadow = copy;
      } else {
        nextShadow = shadowed;
      }
    } else {
      nextShadow = extendShadowedScope(n, shadowed);
    }

    if (ts.isIdentifier(n) && helperByName.has(n.text) && !shadowed.has(n.text) && isValueIdentifierReference(n)) {
      const h = helperByName.get(n.text)!;
      const p = n.parent;
      if (
        ts.isCallExpression(p) &&
        !p.questionDotToken &&
        p.expression === n &&
        !p.arguments.some((a) => ts.isSpreadElement(a)) &&
        p.arguments.length > h.paramIdx
      ) {
        const schemaArg = p.arguments[h.paramIdx]!;
        // If caller passes an explicit macro like `compile(S)`, `schemaArg` is already a compiled parser
        const unwrappedArg = unwrapParens(schemaArg);
        if (
          ts.isCallExpression(unwrappedArg) &&
          ts.isIdentifier(unwrappedArg.expression) &&
          macroNames.has(unwrappedArg.expression.text)
        ) {
          escapedHelpers.add(n.text);
        } else {
          let list = callsByName.get(n.text);
          if (!list) { list = []; callsByName.set(n.text, list); }
          list.push({ callNode: p, schemaArg });
        }
      } else {
        escapedHelpers.add(n.text);
      }
    }
    ts.forEachChild(n, (c) => scanCalls(c, nextShadow));
  };
  scanCalls(sf, new Set());

  const helpers: SchemaHelperCandidate[] = [];
  const suppressedInnerCalls = new Set<ts.CallExpression>();
  for (const h of rawHelpers) {
    if (escapedHelpers.has(h.fnName)) continue;
    const cs = callsByName.get(h.fnName);
    if (!cs || cs.length === 0) continue;
    helpers.push({ ...h, callSites: cs });
    for (const ic of h.innerCalls) suppressedInnerCalls.add(ic.callNode);
  }
  return { helpers, suppressedInnerCalls };
}

/**
 * Cross-file schema provenance: inspect relative TS/JS imports (depth <= 4, cycle-safe)
 * to discover exported bindings derived from Zod, Valibot, ArkType, or Yup (including
 * re-exports like `export { UserSchema } from "./user"`). Unlocks stripping schema
 * libraries in multi-file apps where routes import shared schemas without importing `zod`!
 */
const _crossFileExportCache = new Map<string, { readonly mtimeKey: string; readonly exports: ReadonlyMap<string, SchemaFrontendId> }>();

function collectExportedSchemaKindsFromFile(
  absPath: string,
  depth: number,
  visiting: Set<string>,
): ReadonlyMap<string, SchemaFrontendId> {
  const empty = new Map<string, SchemaFrontendId>();
  if (depth > 4 || visiting.has(absPath)) return empty;
  const cached = readCachedSourceFile(absPath);
  if (!cached) return empty;
  const { sf, source } = cached;
  const mtimeKey = `${source.length}:${source.slice(0, 64)}:${source.slice(-64)}`;
  const hit = _crossFileExportCache.get(absPath);
  if (hit && hit.mtimeKey === mtimeKey) return hit.exports;

  visiting.add(absPath);
  const res = new Map<string, SchemaFrontendId>();
  try {
    const imps = collectImportBindings(sf);
    const zSeeds = new Set<string>();
    const vSeeds = new Set<string>();
    const aSeeds = new Set<string>();
    const ySeeds = new Set<string>();

    for (const imp of imps.values()) {
      if (ZOD_SPECIFIERS.has(imp.moduleSpecifier) || imp.moduleSpecifier.startsWith("zod/")) {
        zSeeds.add(imp.localName);
      } else if (VALIBOT_SPECIFIERS.has(imp.moduleSpecifier)) {
        vSeeds.add(imp.localName);
      } else if (ARKTYPE_SPECIFIERS.has(imp.moduleSpecifier)) {
        aSeeds.add(imp.localName);
      } else if (YUP_SPECIFIERS.has(imp.moduleSpecifier)) {
        ySeeds.add(imp.localName);
      } else if (imp.moduleSpecifier.startsWith(".")) {
        const target = resolveRelativeModulePath(absPath, imp.moduleSpecifier);
        if (target) {
          const depKinds = collectExportedSchemaKindsFromFile(target, depth + 1, visiting);
          const k = depKinds.get(imp.importedName);
          if (k === "zod") zSeeds.add(imp.localName);
          else if (k === "valibot") vSeeds.add(imp.localName);
          else if (k === "arktype") aSeeds.add(imp.localName);
          else if (k === "yup") ySeeds.add(imp.localName);
        }
      }
    }

    const noStop = new Set<string>();
    const zB = collectLibraryDerivedBindings(sf, zSeeds, noStop).schemaConstNames;
    const vB = collectLibraryDerivedBindings(sf, vSeeds, noStop).schemaConstNames;
    const aB = collectLibraryDerivedBindings(sf, aSeeds, noStop).schemaConstNames;
    const yB = collectLibraryDerivedBindings(sf, ySeeds, noStop).schemaConstNames;
    // Also include imported schema names themselves in case this file re-exports them via `export { X }`
    const kindOfLocal = (name: string): SchemaFrontendId | undefined => {
      if (zB.has(name) || zSeeds.has(name)) return "zod";
      if (vB.has(name) || vSeeds.has(name)) return "valibot";
      if (aB.has(name) || aSeeds.has(name)) return "arktype";
      if (yB.has(name) || ySeeds.has(name)) return "yup";
      return undefined;
    };

    for (const stmt of sf.statements) {
      if (ts.isVariableStatement(stmt) && isExportedStatement(stmt)) {
        for (const decl of stmt.declarationList.declarations) {
          if (ts.isIdentifier(decl.name)) {
            const k = kindOfLocal(decl.name.text);
            if (k) res.set(decl.name.text, k);
          }
        }
      } else if (ts.isExportDeclaration(stmt) && !stmt.isTypeOnly) {
        if (stmt.moduleSpecifier && ts.isStringLiteral(stmt.moduleSpecifier) && stmt.moduleSpecifier.text.startsWith(".")) {
          const target = resolveRelativeModulePath(absPath, stmt.moduleSpecifier.text);
          if (target) {
            const depKinds = collectExportedSchemaKindsFromFile(target, depth + 1, visiting);
            if (stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
              for (const el of stmt.exportClause.elements) {
                if (el.isTypeOnly) continue;
                const orig = (el.propertyName ?? el.name).text;
                const k = depKinds.get(orig);
                if (k) res.set(el.name.text, k);
              }
            } else if (!stmt.exportClause) {
              for (const [n, k] of depKinds) res.set(n, k);
            }
          }
        } else if (!stmt.moduleSpecifier && stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
          for (const el of stmt.exportClause.elements) {
            if (el.isTypeOnly) continue;
            const local = (el.propertyName ?? el.name).text;
            const k = kindOfLocal(local);
            if (k) res.set(el.name.text, k);
          }
        }
      } else if (ts.isExportAssignment(stmt) && !stmt.isExportEquals && ts.isIdentifier(stmt.expression)) {
        const k = kindOfLocal(stmt.expression.text);
        if (k) res.set("default", k);
      }
    }
    _crossFileExportCache.set(absPath, { mtimeKey, exports: res });
  } finally {
    visiting.delete(absPath);
  }
  return res;
}

/**
 * Conservative purity check for top-level `export const S = z.object(...)` schema definitions:
 * allows pure schema builder call chains & literals/RegExps/objects/arrays so bundlers (esbuild/
 * Rolldown/Vite/Bun) can tree-shake unused exported schemas via `/*#__PURE__* / (() => (...))()`
 * once all cross-file call sites have been compiled AOT!
 */
function isPureSchemaDefinitionInit(expr: ts.Expression, schemaNames: ReadonlySet<string>): boolean {
  let ok = true;
  const check = (n: ts.Node): void => {
    if (!ok || ts.isTypeNode(n)) return;
    if (
      ts.isAwaitExpression(n) ||
      ts.isYieldExpression(n) ||
      ts.isDeleteExpression(n) ||
      ts.isPostfixUnaryExpression(n) ||
      (ts.isPrefixUnaryExpression(n) &&
        (n.operator === ts.SyntaxKind.PlusPlusToken || n.operator === ts.SyntaxKind.MinusMinusToken)) ||
      (ts.isBinaryExpression(n) &&
        n.operatorToken.kind >= ts.SyntaxKind.FirstAssignment &&
        n.operatorToken.kind <= ts.SyntaxKind.LastAssignment)
    ) {
      ok = false;
      return;
    }
    if (ts.isFunctionLike(n)) return; // lambdas inside .refine()/.transform() are NOT executed at definition time!
    if (ts.isNewExpression(n)) {
      if (!ts.isIdentifier(n.expression) || (n.expression.text !== "RegExp" && n.expression.text !== "Set" && n.expression.text !== "Map")) {
        ok = false;
        return;
      }
    }
    if (ts.isCallExpression(n)) {
      const callee = unwrapParens(n.expression);
      if (ts.isIdentifier(callee)) {
        if (!schemaNames.has(callee.text)) { ok = false; return; }
      } else if (ts.isPropertyAccessExpression(callee)) {
        let root: ts.Expression = callee.expression;
        while (ts.isCallExpression(root) || ts.isPropertyAccessExpression(root) || ts.isParenthesizedExpression(root)) {
          root = ts.isCallExpression(root)
            ? root.expression
            : ts.isPropertyAccessExpression(root)
              ? root.expression
              : root.expression;
        }
        if (!ts.isIdentifier(root) || !schemaNames.has(root.text)) { ok = false; return; }
      } else {
        ok = false;
        return;
      }
    }
    ts.forEachChild(n, check);
  };
  check(expr);
  return ok;
}

function collectPureExportedSchemaEdits(
  sf: ts.SourceFile,
  source: string,
  allSchemaNames: ReadonlySet<string>,
  schemaConstNames: ReadonlySet<string>,
): TextEdit[] {
  const edits: TextEdit[] = [];
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt) || !isExportedStatement(stmt)) continue;
    if ((stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;
    for (const decl of stmt.declarationList.declarations) {
      if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
      if (!schemaConstNames.has(decl.name.text)) continue;
      const initStart = decl.initializer.getStart(sf);
      const before = source.slice(Math.max(0, initStart - 20), initStart);
      if (before.includes("#__PURE__")) continue;
      if (!isPureSchemaDefinitionInit(decl.initializer, allSchemaNames)) continue;
      const initEnd = decl.initializer.getEnd();
      const initSrc = source.slice(initStart, initEnd);
      edits.push({
        start: initStart,
        end: initEnd,
        replacement: `/*#__PURE__*/ (() => (${initSrc}))()`,
      });
    }
  }
  return edits;
}

function collectCallSites(
  sf: ts.SourceFile,
  source: string,
  filePath: string,
  auto: boolean,
): {
  readonly sites: CandidateCallSite[];
  readonly helpers: SchemaHelperCandidate[];
  readonly prunableBindings: Set<string>;
  readonly prunableSchemaModules: Set<string>;
  readonly pureExportEdits: TextEdit[];
  readonly arkTypeErrorChecks: Array<{ readonly binNode: ts.BinaryExpression; readonly rhsNode: ts.Expression }>;
  readonly hasEscapingArkTypeErrorsRef: boolean;
} {
  const imports = collectImportBindings(sf);

  const macroMap = new Map<string, "compile" | "compileJson" | "compileStringify">();
  const zodSeeds = new Set<string>();
  const zodNamespaces = new Set<string>();
  const zodToJsonSchemaNamed = new Set<string>();
  const zodCompileNamed = new Set<string>();
  const valibotNamespaces = new Set<string>();
  const valibotNamedFns = new Map<string, "parse" | "safeParse" | "is">();
  const valibotSeeds = new Set<string>();
  const arkSeeds = new Set<string>();
  const arkTypeBindings = new Set<string>();
  const arkErrorsBindings = new Set<string>();
  const yupSeeds = new Set<string>();
  const jsonSchemaNamedFns = new Set<string>();
  const jsonSchemaNamespaces = new Set<string>();
  const sValidatorFns = new Set<string>();
  const sValidatorNamespaces = new Set<string>();
  const zValidatorFns = new Set<string>();
  const zValidatorNamespaces = new Set<string>();
  let hasTrpcServer = false;
  const prunableSchemaModules = new Set<string>();

  for (const imp of imports.values()) {
    if (MACRO_SPECIFIERS.has(imp.moduleSpecifier)) {
      if (imp.importedName === "compile" || imp.importedName === "compileJson" || imp.importedName === "compileStringify") {
        macroMap.set(imp.localName, imp.importedName);
      }
    } else if (ZOD_SPECIFIERS.has(imp.moduleSpecifier) || imp.moduleSpecifier.startsWith("zod/")) {
      zodSeeds.add(imp.localName);
      if (imp.importedName === "*" || imp.importedName === "z" || imp.importedName === "default") {
        zodNamespaces.add(imp.localName);
      } else if (imp.importedName === "toJSONSchema") {
        zodToJsonSchemaNamed.add(imp.localName);
      } else if (imp.importedName === "compile") {
        zodCompileNamed.add(imp.localName);
      }
    } else if (VALIBOT_SPECIFIERS.has(imp.moduleSpecifier)) {
      valibotSeeds.add(imp.localName);
      if (imp.importedName === "*") {
        valibotNamespaces.add(imp.localName);
      } else if (imp.importedName === "parse" || imp.importedName === "safeParse" || imp.importedName === "is") {
        valibotNamedFns.set(imp.localName, imp.importedName);
      }
    } else if (ARKTYPE_SPECIFIERS.has(imp.moduleSpecifier)) {
      arkSeeds.add(imp.localName);
      if (imp.importedName === "type") arkTypeBindings.add(imp.localName);
      else if (imp.importedName === "ArkErrors") arkErrorsBindings.add(imp.localName);
    } else if (YUP_SPECIFIERS.has(imp.moduleSpecifier)) {
      yupSeeds.add(imp.localName);
    } else if (imp.moduleSpecifier === "@valibot/to-json-schema") {
      if (imp.importedName === "*") jsonSchemaNamespaces.add(imp.localName);
      else if (imp.importedName === "toJsonSchema") jsonSchemaNamedFns.add(imp.localName);
    } else if (imp.moduleSpecifier === "zod-to-json-schema") {
      if (imp.importedName === "*") jsonSchemaNamespaces.add(imp.localName);
      else if (imp.importedName === "zodToJsonSchema" || imp.importedName === "default") {
        jsonSchemaNamedFns.add(imp.localName);
      }
    } else if (imp.moduleSpecifier === HONO_STANDARD_VALIDATOR_SPEC) {
      if (imp.importedName === "*") sValidatorNamespaces.add(imp.localName);
      else if (imp.importedName === "sValidator") sValidatorFns.add(imp.localName);
    } else if (imp.moduleSpecifier === HONO_ZOD_VALIDATOR_SPEC) {
      if (imp.importedName === "*") zValidatorNamespaces.add(imp.localName);
      else if (imp.importedName === "zValidator") zValidatorFns.add(imp.localName);
    } else if (imp.moduleSpecifier === "@trpc/server" || imp.moduleSpecifier.startsWith("@trpc/server/")) {
      hasTrpcServer = true;
    } else if (auto && imp.moduleSpecifier.startsWith(".")) {
      const target = resolveRelativeModulePath(filePath, imp.moduleSpecifier);
      if (target) {
        const depKinds = collectExportedSchemaKindsFromFile(target, 0, new Set([filePath]));
        const k = depKinds.get(imp.importedName);
        if (k === "zod") { zodSeeds.add(imp.localName); prunableSchemaModules.add(imp.moduleSpecifier); }
        else if (k === "valibot") { valibotSeeds.add(imp.localName); prunableSchemaModules.add(imp.moduleSpecifier); }
        else if (k === "arktype") { arkSeeds.add(imp.localName); prunableSchemaModules.add(imp.moduleSpecifier); }
        else if (k === "yup") { yupSeeds.add(imp.localName); prunableSchemaModules.add(imp.moduleSpecifier); }
      }
    }
  }

  const execStopNames = new Set<string>([
    ...macroMap.keys(),
    ...zodToJsonSchemaNamed,
    ...zodCompileNamed,
    ...jsonSchemaNamedFns,
    ...sValidatorFns,
    ...zValidatorFns,
  ]);
  const macroNames = new Set<string>(macroMap.keys());
  const zodBindings = collectLibraryDerivedBindings(sf, zodSeeds, execStopNames);
  const valibotBindings = collectLibraryDerivedBindings(sf, valibotSeeds, execStopNames);
  const arkBindings = collectLibraryDerivedBindings(sf, arkSeeds, execStopNames);
  const yupBindings = collectLibraryDerivedBindings(sf, yupSeeds, execStopNames);
  const allSchemaNames = new Set<string>([
    ...zodBindings.allNames,
    ...valibotBindings.allNames,
    ...arkBindings.allNames,
    ...yupBindings.allNames,
  ]);

  // Track ArkType schema consts (not `type`/`scope` imports or function wrappers!)
  const arkSchemaConsts = new Set<string>(arkBindings.schemaConstNames);

  const prunableBindings = new Set<string>([
    ...zodBindings.prunableNames,
    ...valibotBindings.prunableNames,
    ...arkBindings.prunableNames,
    ...yupBindings.prunableNames,
  ]);

  const { helpers, suppressedInnerCalls } = auto
    ? collectSchemaHelperCandidates(
        sf,
        source,
        valibotNamespaces,
        valibotNamedFns,
        zodSeeds,
        yupSeeds,
        macroNames,
      )
    : { helpers: [], suppressedInnerCalls: new Set<ts.CallExpression>() };

  const sites: CandidateCallSite[] = [];
  const skipSubtree = new Set<ts.Node>(suppressedInnerCalls);

  /**
   * Soundness guard for declaration-site `z.compile(schema, opts?)` replacement in per-file mode:
   * In Zod v4, `z.compile(S)` returns a full Zod schema object (with `._zod` metadata), so callers
   * can compose it inside another `z.object({ id: idSchema })` or `idSchema.optional()`.
   *
   * In per-file mode we only replace `z.compile(...)` at its declaration site when:
   * 1. It initializes a non-exported top-level `const`/`let`/`var` binding `id`, AND
   * 2. Every value reference to `id` in the file is strictly `.parse()` / `.safeParse()` /
   *    `.parseAsync()` / `.safeParseAsync()` / `zValidator(..., id)` / `sValidator(..., id)`.
   * Exported bindings are left intact so cross-file uncompiled combinators (`z.object({ id })`)
   * never crash with `Cannot read properties of undefined (reading 'optin')`; post-bundle `alloyc`
   * handles whole-bundle compilation with full escape visibility.
   */
  const canSafelyReplaceZodCompileDecl = (callNode: ts.CallExpression): boolean => {
    let cur: ts.Node = callNode;
    while (cur.parent && ts.isParenthesizedExpression(cur.parent)) {
      cur = cur.parent;
    }
    const decl = cur.parent;
    if (!decl || !ts.isVariableDeclaration(decl) || decl.initializer !== cur || !ts.isIdentifier(decl.name)) {
      return false;
    }
    const declList = decl.parent;
    if (!declList || !ts.isVariableDeclarationList(declList)) return false;
    const stmt = declList.parent;
    if (!stmt || !ts.isVariableStatement(stmt) || stmt.parent !== sf) return false;

    if (stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword)) {
      return false;
    }

    const varName = decl.name.text;
    let safe = true;

    const scan = (n: ts.Node, sh: ReadonlySet<string>): void => {
      if (!safe) return;
      if (n === decl) return;

      if (ts.isExportSpecifier(n)) {
        const localName = (n.propertyName ?? n.name).text;
        if (localName === varName) {
          safe = false;
          return;
        }
      }

      const nextSh = extendShadowedScope(n, sh);
      if (ts.isIdentifier(n) && n.text === varName && !sh.has(varName) && isValueIdentifierReference(n)) {
        const p = n.parent;
        if (
          ts.isPropertyAccessExpression(p) &&
          !p.questionDotToken &&
          p.expression === n &&
          ts.isCallExpression(p.parent) &&
          !p.parent.questionDotToken &&
          p.parent.expression === p &&
          (p.name.text === "parse" ||
            p.name.text === "safeParse" ||
            p.name.text === "parseAsync" ||
            p.name.text === "safeParseAsync")
        ) {
          return;
        }
        if (
          ts.isCallExpression(p) &&
          p.arguments[1] === n &&
          ts.isIdentifier(p.expression) &&
          (zValidatorFns.has(p.expression.text) || sValidatorFns.has(p.expression.text))
        ) {
          return;
        }
        safe = false;
        return;
      }

      ts.forEachChild(n, (c) => scan(c, nextSh));
    };

    scan(sf, new Set());
    return safe;
  };

  const arkTypeErrorChecks: Array<{ readonly binNode: ts.BinaryExpression; readonly rhsNode: ts.Expression }> = [];
  const handledArkErrorsNodes = new Set<ts.Node>();
  let hasEscapingArkTypeErrorsRef = false;
  const isArkErrorsExpr = (expr: ts.Expression, sh: ReadonlySet<string>): boolean => {
    const u = unwrapParens(expr);
    if (ts.isIdentifier(u) && arkErrorsBindings.has(u.text) && !sh.has(u.text)) return true;
    if (
      ts.isPropertyAccessExpression(u) &&
      !u.questionDotToken &&
      u.name.text === "errors" &&
      ts.isIdentifier(u.expression) &&
      arkTypeBindings.has(u.expression.text) &&
      !sh.has(u.expression.text)
    ) {
      return true;
    }
    return false;
  };

  const visit = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (skipSubtree.has(node)) return;

    if (
      arkSeeds.size > 0 &&
      ts.isBinaryExpression(node) &&
      node.operatorToken.kind === ts.SyntaxKind.InstanceOfKeyword &&
      isArkErrorsExpr(node.right, shadowed)
    ) {
      arkTypeErrorChecks.push({ binNode: node, rhsNode: node.right });
      handledArkErrorsNodes.add(unwrapParens(node.right));
      visit(node.left, shadowed);
      return;
    }
    if (
      arkSeeds.size > 0 &&
      !handledArkErrorsNodes.has(node) &&
      ts.isExpression(node) &&
      isArkErrorsExpr(node, shadowed) &&
      !(ts.isImportSpecifier(node.parent) || ts.isImportClause(node.parent))
    ) {
      hasEscapingArkTypeErrorsRef = true;
    }

    if (ts.isCallExpression(node)) {
      // 1. Explicit macro calls: compile(S), compileJson(S), compileStringify(S)
      if (ts.isIdentifier(node.expression) && !shadowed.has(node.expression.text)) {
        const macroKind = macroMap.get(node.expression.text);
        if (macroKind && node.arguments.length === 1) {
          const schemaExpr = node.arguments[0]!;
          sites.push({
            callNode: node,
            schemaExpr,
            argExpr: null,
            kind:
              macroKind === "compile"
                ? "macro_compile"
                : macroKind === "compileJson"
                  ? "macro_json"
                  : "macro_stringify",
            extractVariant: "default",
            label: `${macroKind}(${source.slice(schemaExpr.getStart(sf), Math.min(schemaExpr.getEnd(), schemaExpr.getStart(sf) + 40))})`,
          });
          skipSubtree.add(schemaExpr);
          return;
        }
      }

      if (auto) {
        // 2. Valibot named calls: parse(schema, x), safeParse(schema, x), is(schema, x)
        if (ts.isIdentifier(node.expression) && !shadowed.has(node.expression.text)) {
          const vFn = valibotNamedFns.get(node.expression.text);
          if (vFn && node.arguments.length === 2) {
            const schemaExpr = node.arguments[0]!;
            const argExpr = node.arguments[1]!;
            if (
              referencesAnyIdentifier(schemaExpr, valibotBindings.allNames) &&
              !referencesAnyShadowedIdentifier(schemaExpr, shadowed)
            ) {
              sites.push({
                callNode: node,
                schemaExpr,
                argExpr,
                kind: "auto",
                autoStyle: "valibot",
                autoMethod: vFn,
                extractVariant: "default",
                label: `valibot.${vFn}`,
              });
              skipSubtree.add(schemaExpr);
              visit(argExpr, shadowed);
              return;
            }
          }

          // 2b. Build-time JSON Schema folding: toJSONSchema(S), toJsonSchema(S), zodToJsonSchema(S)
          if (
            !node.questionDotToken &&
            (zodToJsonSchemaNamed.has(node.expression.text) || jsonSchemaNamedFns.has(node.expression.text)) &&
            (node.arguments.length === 1 || node.arguments.length === 2) &&
            !referencesAnyShadowedIdentifier(node, shadowed)
          ) {
            sites.push({
              callNode: node,
              schemaExpr: node,
              argExpr: null,
              kind: "json_schema_fold",
              extractVariant: "default",
              label: `jsonSchema:${node.expression.text}`,
            });
            return;
          }

          // 2b2. Named Zod v4 compile(schema, opts?) -> AOT zero-eval parser at declaration site
          if (
            !node.questionDotToken &&
            (node.arguments.length === 1 || node.arguments.length === 2) &&
            zodCompileNamed.has(node.expression.text) &&
            !referencesAnyShadowedIdentifier(node.arguments[0]!, shadowed) &&
            canSafelyReplaceZodCompileDecl(node)
          ) {
            const schemaExpr = node.arguments[0]!;
            sites.push({
              callNode: node,
              schemaExpr,
              argExpr: null,
              kind: "zod_compile",
              autoStyle: "zod",
              requireFrontend: "zod",
              extractVariant: "default",
              label: `zod.compile(${node.expression.text})`,
            });
            skipSubtree.add(schemaExpr);
            return;
          }

          // 2c. Hono validator bridges: sValidator("json", S, ...) and zValidator("json", S, ...)
          if (
            !node.questionDotToken &&
            node.arguments.length >= 2 &&
            ts.isStringLiteralLike(node.arguments[0]!)
          ) {
            const isSVal = sValidatorFns.has(node.expression.text);
            const isZVal = zValidatorFns.has(node.expression.text);
            if (isSVal || isZVal) {
              const schemaExpr = node.arguments[1]!;
              const matchesLib = isZVal
                ? zodSeeds.size > 0 && referencesAnyIdentifier(schemaExpr, zodBindings.allNames)
                : referencesAnyIdentifier(schemaExpr, allSchemaNames);
              if (
                matchesLib &&
                !referencesAnyShadowedIdentifier(schemaExpr, shadowed) &&
                !isFunctionOrClassInit(schemaExpr) &&
                !isExplicitMacroCall(schemaExpr, macroNames)
              ) {
                sites.push({
                  callNode: node,
                  schemaExpr,
                  argExpr: null,
                  kind: "schema_arg",
                  autoStyle: isZVal ? "zod" : "alloy",
                  ...(isZVal ? { requireFrontend: "zod" as const } : {}),
                  extractVariant: "default",
                  label: isZVal ? "hono.zValidator" : "hono.sValidator",
                });
                skipSubtree.add(schemaExpr);
                for (let ai = 2; ai < node.arguments.length; ai++) {
                  visit(node.arguments[ai]!, shadowed);
                }
                return;
              }
            }
          }

          // 3. ArkType direct call: Schema(x)
          if (arkSchemaConsts.has(node.expression.text) && node.arguments.length === 1) {
            const schemaExpr = node.expression;
            const argExpr = node.arguments[0]!;
            sites.push({
              callNode: node,
              schemaExpr,
              argExpr,
              kind: "auto",
              autoStyle: "arktype",
              autoMethod: "apply",
              extractVariant: "default",
              label: `arktype:${node.expression.text}()`,
            });
            visit(argExpr, shadowed);
            return;
          }
        }

        // 4. Member calls
        if (ts.isPropertyAccessExpression(node.expression)) {
          const recv = node.expression.expression;
          const method = node.expression.name.text;

          // 4a. Build-time JSON Schema folding: z.toJSONSchema(S, opts?), ns.toJsonSchema(S), ns.zodToJsonSchema(S)
          if (
            !node.questionDotToken &&
            !node.expression.questionDotToken &&
            ts.isIdentifier(recv) &&
            !shadowed.has(recv.text) &&
            (node.arguments.length === 1 || node.arguments.length === 2) &&
            ((zodNamespaces.has(recv.text) && method === "toJSONSchema") ||
              (jsonSchemaNamespaces.has(recv.text) && (method === "toJsonSchema" || method === "zodToJsonSchema"))) &&
            !referencesAnyShadowedIdentifier(node, shadowed)
          ) {
            sites.push({
              callNode: node,
              schemaExpr: node,
              argExpr: null,
              kind: "json_schema_fold",
              extractVariant: "default",
              label: `jsonSchema:${recv.text}.${method}`,
            });
            return;
          }

          // 4a2. Zod v4 declaration-site z.compile(schema, opts?) -> zero-eval AOT parser (eliminates runtime `new Function()`)
          if (
            !node.questionDotToken &&
            !node.expression.questionDotToken &&
            ts.isIdentifier(recv) &&
            !shadowed.has(recv.text) &&
            (node.arguments.length === 1 || node.arguments.length === 2) &&
            zodNamespaces.has(recv.text) &&
            method === "compile" &&
            !referencesAnyShadowedIdentifier(node.arguments[0]!, shadowed) &&
            canSafelyReplaceZodCompileDecl(node)
          ) {
            const schemaExpr = node.arguments[0]!;
            sites.push({
              callNode: node,
              schemaExpr,
              argExpr: null,
              kind: "zod_compile",
              autoStyle: "zod",
              requireFrontend: "zod",
              extractVariant: "default",
              label: `zod.compile:${recv.text}.compile`,
            });
            skipSubtree.add(schemaExpr);
            return;
          }

          // 4b. Standard JSON Schema v1: S["~standard"].jsonSchema.input(opts) / .output(opts)
          if (
            !node.questionDotToken &&
            !node.expression.questionDotToken &&
            (method === "input" || method === "output") &&
            (node.arguments.length === 0 || node.arguments.length === 1) &&
            ts.isPropertyAccessExpression(recv) &&
            recv.name.text === "jsonSchema" &&
            ts.isElementAccessExpression(recv.expression) &&
            ts.isStringLiteral(recv.expression.argumentExpression) &&
            recv.expression.argumentExpression.text === "~standard" &&
            referencesAnyIdentifier(recv.expression.expression, allSchemaNames) &&
            !referencesAnyShadowedIdentifier(node, shadowed)
          ) {
            sites.push({
              callNode: node,
              schemaExpr: node,
              argExpr: null,
              kind: "json_schema_fold",
              extractVariant: "default",
              label: `standard.jsonSchema.${method}`,
            });
            return;
          }

          // 4c. Namespace Hono validator bridges: sv.sValidator("json", S, ...) / zv.zValidator("json", S, ...)
          if (
            !node.questionDotToken &&
            !node.expression.questionDotToken &&
            ts.isIdentifier(recv) &&
            !shadowed.has(recv.text) &&
            node.arguments.length >= 2 &&
            ts.isStringLiteralLike(node.arguments[0]!)
          ) {
            const isSVal = sValidatorNamespaces.has(recv.text) && method === "sValidator";
            const isZVal = zValidatorNamespaces.has(recv.text) && method === "zValidator";
            if (isSVal || isZVal) {
              const schemaExpr = node.arguments[1]!;
              const matchesLib = isZVal
                ? zodSeeds.size > 0 && referencesAnyIdentifier(schemaExpr, zodBindings.allNames)
                : referencesAnyIdentifier(schemaExpr, allSchemaNames);
              if (
                matchesLib &&
                !referencesAnyShadowedIdentifier(schemaExpr, shadowed) &&
                !isFunctionOrClassInit(schemaExpr) &&
                !isExplicitMacroCall(schemaExpr, macroNames)
              ) {
                sites.push({
                  callNode: node,
                  schemaExpr,
                  argExpr: null,
                  kind: "schema_arg",
                  autoStyle: isZVal ? "zod" : "alloy",
                  ...(isZVal ? { requireFrontend: "zod" as const } : {}),
                  extractVariant: "default",
                  label: isZVal ? "hono.zValidator" : "hono.sValidator",
                });
                skipSubtree.add(schemaExpr);
                for (let ai = 2; ai < node.arguments.length; ai++) {
                  visit(node.arguments[ai]!, shadowed);
                }
                return;
              }
            }
          }

          // 4d. tRPC .input(S) / .output(S) auto-compilation (works with @alloykit/trpc AND native @trpc/server!)
          if (
            hasTrpcServer &&
            !node.questionDotToken &&
            !node.expression.questionDotToken &&
            (method === "input" || method === "output") &&
            node.arguments.length === 1
          ) {
            const schemaExpr = node.arguments[0]!;
            if (
              referencesAnyIdentifier(schemaExpr, allSchemaNames) &&
              !referencesAnyShadowedIdentifier(schemaExpr, shadowed) &&
              !isFunctionOrClassInit(schemaExpr) &&
              !isExplicitMacroCall(schemaExpr, macroNames)
            ) {
              sites.push({
                callNode: node,
                schemaExpr,
                argExpr: null,
                kind: "schema_arg",
                extractVariant: "default",
                label: `trpc.${method}`,
              });
              skipSubtree.add(schemaExpr);
              // Still visit receiver so chained `t.procedure.input(In).output(Out)` compiles both!
              visit(recv, shadowed);
              return;
            }
          }

          // Valibot namespace: v.parse(schema, x), v.safeParse(schema, x), v.is(schema, x)
          if (
            ts.isIdentifier(recv) &&
            !shadowed.has(recv.text) &&
            valibotNamespaces.has(recv.text) &&
            (method === "parse" || method === "safeParse" || method === "is") &&
            node.arguments.length === 2
          ) {
            const schemaExpr = node.arguments[0]!;
            const argExpr = node.arguments[1]!;
            if (
              referencesAnyIdentifier(schemaExpr, valibotBindings.allNames) &&
              !referencesAnyShadowedIdentifier(schemaExpr, shadowed)
            ) {
              sites.push({
                callNode: node,
                schemaExpr,
                argExpr,
                kind: "auto",
                autoStyle: "valibot",
                autoMethod: method,
                extractVariant: "default",
                label: `valibot.${method}`,
              });
              skipSubtree.add(schemaExpr);
              visit(argExpr, shadowed);
              return;
            }
          }

          // Standard Schema v1: schema["~standard"].validate(x) (Zod, Valibot, ArkType, Yup!)
          if (
            method === "validate" &&
            node.arguments.length === 1 &&
            ts.isElementAccessExpression(recv) &&
            ts.isStringLiteral(recv.argumentExpression) &&
            recv.argumentExpression.text === "~standard"
          ) {
            const schemaExpr = recv.expression;
            const anySchemaLib =
              (zodSeeds.size > 0 && referencesAnyIdentifier(schemaExpr, zodBindings.allNames)) ||
              (valibotSeeds.size > 0 && referencesAnyIdentifier(schemaExpr, valibotBindings.allNames)) ||
              (arkSeeds.size > 0 && referencesAnyIdentifier(schemaExpr, arkBindings.allNames)) ||
              (yupSeeds.size > 0 && referencesAnyIdentifier(schemaExpr, yupBindings.allNames));
            if (anySchemaLib && !referencesAnyShadowedIdentifier(schemaExpr, shadowed)) {
              sites.push({
                callNode: node,
                schemaExpr,
                argExpr: node.arguments[0]!,
                kind: "auto",
                autoStyle: "alloy",
                autoMethod: "standardValidate",
                extractVariant: "default",
                label: "standard.validate",
              });
              skipSubtree.add(recv);
              visit(node.arguments[0]!, shadowed);
              return;
            }
          }

          // Zod: schema.parse(x), schema.safeParse(x)
          if (
            (method === "parse" || method === "safeParse") &&
            node.arguments.length === 1 &&
            zodSeeds.size > 0 &&
            referencesAnyIdentifier(recv, zodBindings.allNames) &&
            !referencesAnyShadowedIdentifier(recv, shadowed)
          ) {
            sites.push({
              callNode: node,
              schemaExpr: recv,
              argExpr: node.arguments[0]!,
              kind: "auto",
              autoStyle: "zod",
              autoMethod: method,
              extractVariant: "default",
              label: `zod.${method}`,
            });
            skipSubtree.add(recv);
            visit(node.arguments[0]!, shadowed);
            return;
          }

          // ArkType: Schema.assert(x), Schema.allows(x)
          if (
            (method === "assert" || method === "allows") &&
            node.arguments.length === 1 &&
            arkSeeds.size > 0 &&
            referencesAnyIdentifier(recv, arkBindings.allNames) &&
            !referencesAnyShadowedIdentifier(recv, shadowed)
          ) {
            sites.push({
              callNode: node,
              schemaExpr: recv,
              argExpr: node.arguments[0]!,
              kind: "auto",
              autoStyle: "arktype",
              autoMethod: method === "assert" ? "parse" : "is",
              extractVariant: method === "allows" ? "allows" : "default",
              label: `arktype.${method}`,
            });
            skipSubtree.add(recv);
            visit(node.arguments[0]!, shadowed);
            return;
          }

          // Yup: schema.validateSync(x), schema.isValidSync(x), schema.cast(x)
          if (
            (method === "validateSync" || method === "isValidSync" || method === "cast") &&
            node.arguments.length === 1 &&
            yupSeeds.size > 0 &&
            referencesAnyIdentifier(recv, yupBindings.allNames) &&
            !referencesAnyShadowedIdentifier(recv, shadowed)
          ) {
            sites.push({
              callNode: node,
              schemaExpr: recv,
              argExpr: node.arguments[0]!,
              kind: "auto",
              autoStyle: "yup",
              autoMethod: method === "isValidSync" ? "is" : "parse",
              extractVariant: method === "cast" ? "cast" : "default",
              label: `yup.${method}`,
            });
            skipSubtree.add(recv);
            visit(node.arguments[0]!, shadowed);
            return;
          }
        }
      }
    }

    const nextShadowed = extendShadowedScope(node, shadowed);
    ts.forEachChild(node, (child) => visit(child, nextShadowed));
  };

  visit(sf, new Set<string>());
  const filteredSites = hasEscapingArkTypeErrorsRef
    ? sites.filter((s) => !(s.autoStyle === "arktype" && s.autoMethod === "apply"))
    : sites;
  const allSchemaConstNames = new Set<string>([
    ...zodBindings.schemaConstNames,
    ...valibotBindings.schemaConstNames,
    ...arkBindings.schemaConstNames,
    ...yupBindings.schemaConstNames,
  ]);
  const pureExportEdits = auto
    ? collectPureExportedSchemaEdits(sf, source, allSchemaNames, allSchemaConstNames)
    : [];
  return {
    sites: filteredSites,
    helpers,
    prunableBindings,
    prunableSchemaModules,
    pureExportEdits,
    arkTypeErrorChecks,
    hasEscapingArkTypeErrorsRef,
  };
}

/**
 * Transform a TypeScript/JavaScript module containing Zod, Valibot, ArkType, or Yup
 * schemas into standalone zero-eval, zero-schema-library validators.
 */
export async function transformSchemaSource(
  source: string,
  filePath: string,
  options: SchemaTransformOptions = {},
): Promise<SchemaTransformResult | null> {
  // Fast pre-check before invoking TS parser (also admit files with relative imports + schema call patterns!)
  const hasDirectLibHint =
    source.includes("zod") ||
    source.includes("valibot") ||
    source.includes("arktype") ||
    source.includes("yup") ||
    source.includes("@alloykit/schema") ||
    source.includes("to-json-schema");
  const hasCrossFileSchemaHint =
    (source.includes('from ".') || source.includes("from '.")) &&
    (source.includes(".safeParse(") ||
      source.includes(".parse(") ||
      source.includes(".safeParseAsync(") ||
      source.includes(".parseAsync(") ||
      source.includes(".validateSync(") ||
      source.includes(".assert(") ||
      source.includes("~standard") ||
      source.includes("Validator("));
  if (!hasDirectLibHint && !hasCrossFileSchemaHint) {
    return null;
  }

  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.ESNext, true);
  const auto = options.auto ?? true;
  const onUnsupported = options.onUnsupported ?? "fallback";
  const { sites, helpers, prunableBindings, prunableSchemaModules, pureExportEdits, arkTypeErrorChecks } =
    collectCallSites(sf, source, filePath, auto);
  if (sites.length === 0 && helpers.length === 0) {
    if (pureExportEdits.length === 0) return null;
    return { code: applyTextEdits(source, pureExportEdits), compiledSites: 0, fallbackSites: 0 };
  }

  const basePrefix = pickSafePrefix(source, "__ak_sc_");
  const rtPrefix = `${basePrefix}rt_`;
  const sharedRegistry = createSharedEmitRegistry(`${basePrefix}sh_`, rtPrefix);

  const edits: TextEdit[] = [];
  const helperDecls: string[] = [];
  const allUsedRuntime = new Set<string>();
  const compiledCache = new Map<string, string>();

  // Batch-evaluate ALL unique direct & bare-helper schema expressions in ONE esbuild + import() pass!
  const directExprKeys: string[] = [];
  const directExprNodes: ts.Expression[] = [];
  const directExprSeen = new Set<string>();
  const addDirectExpr = (expr: ts.Expression): void => {
    const key = source.slice(expr.getStart(sf), expr.getEnd());
    if (directExprSeen.has(key)) return;
    directExprSeen.add(key);
    directExprKeys.push(key);
    directExprNodes.push(expr);
  };
  for (const site of sites) addDirectExpr(site.schemaExpr);
  for (const h of helpers) {
    if (h.wrapperTemplate !== null) continue;
    for (const cs of h.callSites) addDirectExpr(cs.schemaArg);
  }

  const evalOutcomes = new Map<string, BatchedSliceOutcome>();
  if (directExprNodes.length > 0) {
    const outcomes = await evaluateExpressionSlices(
      sf,
      source,
      filePath,
      directExprNodes,
      options.nodePaths,
    );
    for (let i = 0; i < directExprKeys.length; i++) {
      evalOutcomes.set(directExprKeys[i]!, outcomes[i]!);
    }
  }

  // Batch-evaluate any wrapped helper schema expressions (e.g. `v.array((RowSchema))`) in ONE pass!
  const wrappedExprSources: string[] = [];
  const wrappedExprSeen = new Set<string>();
  for (const h of helpers) {
    if (h.wrapperTemplate === null) continue;
    for (const cs of h.callSites) {
      const schemaSrc = source.slice(cs.schemaArg.getStart(sf), cs.schemaArg.getEnd());
      const effectiveSrc = h.wrapperTemplate.split(WRAPPER_PARAM_SENTINEL).join(`(${schemaSrc})`);
      if (!wrappedExprSeen.has(effectiveSrc)) {
        wrappedExprSeen.add(effectiveSrc);
        wrappedExprSources.push(effectiveSrc);
      }
    }
  }
  const wrappedOutcomes = new Map<string, BatchedSliceOutcome>();
  if (wrappedExprSources.length > 0) {
    const appendedStmts = wrappedExprSources.map((s) => `(${s});`).join("\n");
    const wrappedSource = `${source}\n${appendedStmts}\n`;
    const wrappedSf = ts.createSourceFile(filePath, wrappedSource, ts.ScriptTarget.ESNext, true);
    const tailCount = wrappedExprSources.length;
    const tailStmts = wrappedSf.statements.slice(-tailCount);
    const wrappedExprNodes: ts.Expression[] = [];
    const validKeys: string[] = [];
    for (let i = 0; i < tailCount; i++) {
      const stmt = tailStmts[i];
      if (stmt && ts.isExpressionStatement(stmt)) {
        wrappedExprNodes.push(stmt.expression);
        validKeys.push(wrappedExprSources[i]!);
      } else {
        wrappedOutcomes.set(wrappedExprSources[i]!, {
          ok: false,
          error: new AlloySchemaCompileError("$", "failed to synthesize wrapped helper schema expression"),
        });
      }
    }
    if (wrappedExprNodes.length > 0) {
      const outcomes = await evaluateExpressionSlices(
        wrappedSf,
        wrappedSource,
        filePath,
        wrappedExprNodes,
        options.nodePaths,
      );
      for (let i = 0; i < validKeys.length; i++) {
        wrappedOutcomes.set(validKeys[i]!, outcomes[i]!);
      }
    }
  }

  let compiledSites = 0;
  let fallbackSites = 0;
  let compiledArkApplySites = 0;
  let failedArkApplySites = 0;
  let schemaCounter = 0;
  const jsonStringConsts = new Map<string, string>();

  for (const site of sites) {
    const schemaSrc = source.slice(site.schemaExpr.getStart(sf), site.schemaExpr.getEnd());

    // Bridge #3: Build-time static JSON Schema folding (fresh mutable object per call, zero aliasing!)
    if (site.kind === "json_schema_fold") {
      try {
        const outcome = evalOutcomes.get(schemaSrc);
        if (!outcome || !outcome.ok) {
          throw outcome && !outcome.ok
            ? outcome.error
            : new AlloySchemaCompileError("$", `missing evaluated JSON Schema slice for ${schemaSrc}`);
        }
        const val = outcome.value;
        if (typeof val !== "object" || val === null || Array.isArray(val) || !isPureJsonTree(val, new Set())) {
          throw new AlloySchemaCompileError("$", "JSON Schema fold result is not a pure JSON object");
        }
        const jsonStr = JSON.stringify(val);
        if (typeof jsonStr !== "string" || jsonStr.length === 0) {
          throw new AlloySchemaCompileError("$", "JSON Schema fold failed to serialize");
        }
        const safeAsObjectLiteral =
          jsonStr.length <= 2048 &&
          !jsonStr.includes('"__proto__":') &&
          !jsonStr.includes("\u2028") &&
          !jsonStr.includes("\u2029");
        let replacement: string;
        if (safeAsObjectLiteral) {
          // Fresh object literal evaluated on every call -> zero mutation aliasing!
          replacement = `(${jsonStr})`;
        } else {
          // Hoist immutable JSON string once; parse fresh mutable object on every call!
          let strVar = jsonStringConsts.get(jsonStr);
          if (strVar === undefined) {
            strVar = `${basePrefix}J${jsonStringConsts.size}`;
            jsonStringConsts.set(jsonStr, strVar);
            helperDecls.push(`const ${strVar} = ${JSON.stringify(jsonStr)};`);
          }
          replacement = `JSON.parse(${strVar})`;
        }
        edits.push({
          start: site.callNode.getStart(sf),
          end: site.callNode.getEnd(),
          replacement,
        });
        compiledSites++;
        options.onDiagnostic?.({
          adapter: "schema",
          filePath,
          kind: "compiled",
          site: site.label,
        });
      } catch (err) {
        const reason = err instanceof Error ? err.message : String(err);
        if (onUnsupported === "error") {
          throw err instanceof AlloySchemaCompileError
            ? err
            : new AlloySchemaCompileError("$", reason);
        }
        if (onUnsupported === "warn") {
          console.warn(`[alloykit/schema] fallback at ${filePath} (${site.label}): ${reason}`);
        }
        fallbackSites++;
        options.onDiagnostic?.({
          adapter: "schema",
          filePath,
          kind: "fallback",
          site: site.label,
          reason,
        });
      }
      continue;
    }

    const isAutoLike = site.kind === "auto" || site.kind === "schema_arg" || site.kind === "zod_compile";
    const styleKey: string =
      site.kind === "auto" || site.kind === "schema_arg" || site.kind === "zod_compile"
        ? (site.autoStyle ?? "auto_fe")
        : "alloy";
    const cacheKey = `${site.kind === "schema_arg" || site.kind === "zod_compile" ? "auto" : site.kind}\0${styleKey}\0${site.extractVariant}\0${schemaSrc}`;

    let parserVar = compiledCache.get(cacheKey);
    if (parserVar === undefined) {
      try {
        const outcome = evalOutcomes.get(schemaSrc);
        if (!outcome || !outcome.ok) {
          throw outcome && !outcome.ok
            ? outcome.error
            : new AlloySchemaCompileError("$", `missing evaluated schema slice for ${schemaSrc}`);
        }
        const liveSchema = outcome.value;
        const { frontend, ir } = extractAnySchemaIR(liveSchema, site.extractVariant);
        if (
          (site.kind === "auto" && site.autoStyle && site.autoStyle !== "alloy" && frontend !== site.autoStyle) ||
          (site.requireFrontend && frontend !== site.requireFrontend)
        ) {
          const expected = site.requireFrontend ?? site.autoStyle;
          throw new AlloySchemaCompileError(
            "$",
            `schema frontend mismatch: expected ${expected}, got ${frontend}`,
          );
        }
        const resolvedStyle: ParserResultStyle =
          site.kind === "schema_arg" || site.kind === "zod_compile"
            ? (site.autoStyle ?? frontend)
            : site.kind === "auto"
              ? (site.autoStyle ?? "alloy")
              : "alloy";
        const id = schemaCounter++;
        const localPrefix = `${basePrefix}s${id}_`;
        const emitted =
          site.kind === "macro_stringify"
            ? emitInlineStringifier(ir, { prefix: localPrefix, rtPrefix })
            : emitInlineParser(ir, {
                prefix: localPrefix,
                rtPrefix,
                kind: site.kind === "macro_json" ? "json" : "parser",
                resultStyle: resolvedStyle,
                sharedRegistry,
                target: resolveTargetProfile(options.target),
              });

        for (const rtName of emitted.usedRuntime) {
          allUsedRuntime.add(rtName);
        }
        parserVar = `${basePrefix}P${id}`;
        if (emitted.decls.length > 0) {
          helperDecls.push(emitted.decls);
        }
        helperDecls.push(`const ${parserVar} = ${emitted.expr};`);
        compiledCache.set(cacheKey, parserVar);
      } catch (err) {
        const reason = err instanceof Error ? err.message : String(err);
        if (!isAutoLike || onUnsupported === "error") {
          throw err instanceof AlloySchemaCompileError
            ? err
            : new AlloySchemaCompileError("$", reason);
        }
        if (onUnsupported === "warn") {
          console.warn(`[alloykit/schema] fallback at ${filePath} (${site.label}): ${reason}`);
        }
        fallbackSites++;
        if (site.autoStyle === "arktype" && site.autoMethod === "apply") {
          failedArkApplySites++;
        }
        options.onDiagnostic?.({
          adapter: "schema",
          filePath,
          kind: "fallback",
          site: site.label,
          reason,
        });
        continue;
      }
    }

    if (site.kind === "auto") {
      if (site.autoStyle === "valibot") {
        // v.parse(schema, arg) -> __ak_sc_P0.parse(arg) without touching `arg` (allows nested calls!)
        edits.push({
          start: site.callNode.getStart(sf),
          end: site.argExpr!.getStart(sf),
          replacement: `${parserVar}.${site.autoMethod}(`,
        });
      } else if (site.autoMethod === "standardValidate") {
        edits.push({
          start: site.callNode.expression.getStart(sf),
          end: site.callNode.expression.getEnd(),
          replacement: `${parserVar}["~standard"].validate`,
        });
      } else {
        // schema.parse(arg) / Schema(arg) / schema.validateSync(arg) -> replace callee only!
        edits.push({
          start: site.callNode.expression.getStart(sf),
          end: site.callNode.expression.getEnd(),
          replacement: `${parserVar}.${site.autoMethod}`,
        });
      }
    } else if (site.kind === "schema_arg") {
      // Ecosystem consumer (tRPC .input/.output, Hono sValidator/zValidator) -> replace ONLY the schema argument!
      edits.push({
        start: site.schemaExpr.getStart(sf),
        end: site.schemaExpr.getEnd(),
        replacement: parserVar,
      });
    } else {
      edits.push({
        start: site.callNode.getStart(sf),
        end: site.callNode.getEnd(),
        replacement: parserVar,
      });
    }

    compiledSites++;
    if (site.autoStyle === "arktype" && site.autoMethod === "apply") {
      compiledArkApplySites++;
    }
    options.onDiagnostic?.({
      adapter: "schema",
      filePath,
      kind: "compiled",
      site: site.label,
    });
  }

  // Compile polymorphic schema-parameter helpers (e.g. parseJsonBody(c, putBodySchema))
  // Atomically per helper: extract ALL call-site IRs first; only emit into `sharedRegistry`
  // once EVERY call site succeeds so failing helpers never leave dead shared validators!
  for (const h of helpers) {
    const extracted: Array<
      | { readonly schemaArg: ts.Expression; readonly cachedVar: string }
      | { readonly schemaArg: ts.Expression; readonly cacheKey: string; readonly ir: CompiledIR }
    > = [];
    const localIrByCacheKey = new Map<string, CompiledIR>();
    let allOk = true;

    for (const cs of h.callSites) {
      const schemaSrc = source.slice(cs.schemaArg.getStart(sf), cs.schemaArg.getEnd());
      const effectiveSchemaSrc =
        h.wrapperTemplate !== null
          ? h.wrapperTemplate.split(WRAPPER_PARAM_SENTINEL).join(`(${schemaSrc})`)
          : schemaSrc;
      const cacheKey = `auto\0${h.style}\0default\0${effectiveSchemaSrc}`;
      const existingVar = compiledCache.get(cacheKey);
      if (existingVar !== undefined) {
        extracted.push({ schemaArg: cs.schemaArg, cachedVar: existingVar });
        continue;
      }
      const prevIr = localIrByCacheKey.get(cacheKey);
      if (prevIr !== undefined) {
        extracted.push({ schemaArg: cs.schemaArg, cacheKey, ir: prevIr });
        continue;
      }
      try {
        const outcome =
          h.wrapperTemplate !== null
            ? wrappedOutcomes.get(effectiveSchemaSrc)
            : evalOutcomes.get(schemaSrc);
        if (!outcome || !outcome.ok) {
          throw outcome && !outcome.ok
            ? outcome.error
            : new AlloySchemaCompileError("$", `missing evaluated schema slice for helper ${h.fnName}`);
        }
        const { frontend, ir } = extractAnySchemaIR(outcome.value, "default");
        if (frontend !== h.style) {
          throw new AlloySchemaCompileError(
            "$",
            `helper ${h.fnName} expects ${h.style} schema, got ${frontend}`,
          );
        }
        localIrByCacheKey.set(cacheKey, ir);
        extracted.push({ schemaArg: cs.schemaArg, cacheKey, ir });
      } catch (err) {
        allOk = false;
        const reason = err instanceof Error ? err.message : String(err);
        if (onUnsupported === "warn") {
          console.warn(`[alloykit/schema] fallback at ${filePath} (helper:${h.fnName}): ${reason}`);
        }
        fallbackSites++;
        options.onDiagnostic?.({
          adapter: "schema",
          filePath,
          kind: "fallback",
          site: `helper:${h.fnName}`,
          reason,
        });
        break;
      }
    }

    if (!allOk) continue;

    // All call sites succeeded -> emit atomically into sharedRegistry and commit edits!
    for (const item of extracted) {
      let parserVar: string;
      if ("cachedVar" in item) {
        parserVar = item.cachedVar;
      } else {
        const prev = compiledCache.get(item.cacheKey);
        if (prev !== undefined) {
          parserVar = prev;
        } else {
          const id = schemaCounter++;
          const localPrefix = `${basePrefix}s${id}_`;
          const emitted = emitInlineParser(item.ir, {
            prefix: localPrefix,
            rtPrefix,
            kind: "parser",
            resultStyle: h.style,
            sharedRegistry,
            target: resolveTargetProfile(options.target),
          });
          for (const rtName of emitted.usedRuntime) allUsedRuntime.add(rtName);
          parserVar = `${basePrefix}P${id}`;
          if (emitted.decls.length > 0) helperDecls.push(emitted.decls);
          helperDecls.push(`const ${parserVar} = ${emitted.expr};`);
          compiledCache.set(item.cacheKey, parserVar);
        }
      }
      edits.push({
        start: item.schemaArg.getStart(sf),
        end: item.schemaArg.getEnd(),
        replacement: parserVar,
      });
      compiledSites++;
      options.onDiagnostic?.({
        adapter: "schema",
        filePath,
        kind: "compiled",
        site: `helper:${h.fnName}`,
      });
    }

    for (const ic of h.innerCalls) {
      if (h.style === "valibot") {
        edits.push({
          start: ic.callNode.getStart(sf),
          end: ic.argExpr.getStart(sf),
          replacement: `${h.paramName}.${ic.method}(`,
        });
      } else if (h.style === "yup") {
        // schema.validateSync(x) -> schema.parse(x); schema.isValidSync(x) -> schema.is(x)
        edits.push({
          start: ic.callNode.expression.getStart(sf),
          end: ic.callNode.expression.getEnd(),
          replacement: `${h.paramName}.${ic.method}`,
        });
      }
      // For Zod: `schema.safeParse(x)` / `schema.parse(x)` already matches compiled parser API!
    }
  }

  if (compiledArkApplySites > 0 && arkTypeErrorChecks.length > 0) {
    allUsedRuntime.add("ArkTypeErrors");
    for (const chk of arkTypeErrorChecks) {
      if (failedArkApplySites === 0) {
        edits.push({
          start: chk.rhsNode.getStart(sf),
          end: chk.rhsNode.getEnd(),
          replacement: `${rtPrefix}ArkTypeErrors`,
        });
      } else {
        const lhsSrc = source.slice(chk.binNode.left.getStart(sf), chk.binNode.left.getEnd());
        const rhsSrc = source.slice(chk.rhsNode.getStart(sf), chk.rhsNode.getEnd());
        edits.push({
          start: chk.binNode.getStart(sf),
          end: chk.binNode.getEnd(),
          replacement: `((${lhsSrc}) instanceof (${rhsSrc}) || (${lhsSrc}) instanceof ${rtPrefix}ArkTypeErrors)`,
        });
      }
    }
  }

  if (compiledSites === 0) {
    if (pureExportEdits.length === 0) return null;
    return { code: applyTextEdits(source, pureExportEdits), compiledSites: 0, fallbackSites };
  }
  for (const pe of pureExportEdits) {
    if (!edits.some((e) => pe.start < e.end && pe.end > e.start)) {
      edits.push(pe);
    }
  }

  for (const rtName of sharedRegistry.usedRuntime) {
    allUsedRuntime.add(rtName);
  }
  const sharedDecls = sharedRegistry.flushDecls();
  const allDecls = sharedDecls.length > 0 ? [sharedDecls, ...helperDecls] : helperDecls;

  let transformed = applyTextEdits(source, edits);

  // Prepend minimal tree-shakeable runtime imports and place compiled validator decls
  // immediately after top-level imports so top-level code never hits TDZ.
  const runtimeMod = options.runtimeModule ?? "@alloykit/schema/runtime";
  const importLine =
    allUsedRuntime.size > 0
      ? `import { ${[...allUsedRuntime]
          .sort()
          .map((name) => `${name} as ${rtPrefix}${name}`)
          .join(", ")} } from ${JSON.stringify(runtimeMod)};\n`
      : "";

  const transformedSf = ts.createSourceFile(filePath, transformed, ts.ScriptTarget.ESNext, true);
  // Preserve any leading shebang (`#!...`) and directive prologues (`"use strict";`)
  let prologueEnd = 0;
  if (transformed.startsWith("#!")) {
    const nl = transformed.indexOf("\n");
    prologueEnd = nl === -1 ? transformed.length : nl + 1;
  }
  let declInsertOffset = prologueEnd;
  let seenNonDirective = false;
  for (const stmt of transformedSf.statements) {
    const isDirective =
      !seenNonDirective &&
      ts.isExpressionStatement(stmt) &&
      ts.isStringLiteral(stmt.expression);
    if (isDirective) {
      prologueEnd = stmt.getEnd();
      if (transformed[prologueEnd] === "\n") prologueEnd++;
      declInsertOffset = prologueEnd;
      continue;
    }
    seenNonDirective = true;
    if (ts.isImportDeclaration(stmt)) {
      declInsertOffset = stmt.getEnd();
    } else {
      break;
    }
  }
  const declBlock = `\n${allDecls.join("\n\n")}\n`;
  const prefixSep = prologueEnd > 0 && transformed[prologueEnd - 1] !== "\n" ? "\n" : "";
  transformed =
    transformed.slice(0, prologueEnd) +
    prefixSep +
    importLine +
    transformed.slice(prologueEnd, declInsertOffset) +
    declBlock +
    transformed.slice(declInsertOffset);

  // Prune dead schema consts and dead zod/valibot/arktype/yup/@alloykit/schema imports
  transformed = pruneDeadCode(transformed, filePath, {
    prunableModules: (spec) => isSchemaLibrarySpecifier(spec) || prunableSchemaModules.has(spec),
    prunableBindings,
  });

  return { code: transformed, compiledSites, fallbackSites };
}

/** Create a configured AlloyKitAdapter for `@alloykit/schema`. */
export function createSchemaAdapter(options: SchemaTransformOptions = {}): AlloyKitAdapter {
  return {
    name: "schema",
    async transform(source: string, filePath: string, ctx: AlloyKitAdapterContext): Promise<string | null> {
      const merged: SchemaTransformOptions = {
        ...options,
        onUnsupported: ctx.onUnsupported ?? options.onUnsupported ?? "fallback",
        ...(ctx.onDiagnostic ? { onDiagnostic: ctx.onDiagnostic } : {}),
      };
      const res = await transformSchemaSource(source, filePath, merged);
      return res ? res.code : null;
    },
  };
}

/** Default unified AlloyKitAdapter supporting Zod (v3/v4), Valibot, ArkType, and Yup. */
export const schemaAdapter: AlloyKitAdapter = createSchemaAdapter();
