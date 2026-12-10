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
  evaluateExpressionSlice,
  extendShadowedScope,
  pickSafePrefix,
  pruneDeadCode,
  type AlloyKitAdapter,
  type AlloyKitAdapterContext,
  type TextEdit,
} from "@alloykit/core";
import {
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

export function isSchemaLibrarySpecifier(spec: string): boolean {
  return (
    ZOD_SPECIFIERS.has(spec) ||
    spec.startsWith("zod/") ||
    VALIBOT_SPECIFIERS.has(spec) ||
    ARKTYPE_SPECIFIERS.has(spec) ||
    YUP_SPECIFIERS.has(spec) ||
    MACRO_SPECIFIERS.has(spec)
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
  readonly kind: "macro_compile" | "macro_json" | "macro_stringify" | "auto";
  readonly autoStyle?: ParserResultStyle;
  readonly autoMethod?: "parse" | "safeParse" | "is" | "apply";
  readonly extractVariant: "default" | "allows" | "cast";
  readonly label: string;
}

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

/**
 * Collect top-level `const` bindings transitively initialized using a given library's
 * imported identifiers (e.g. `const User = z.object(...)`, `const Order = z.object({ user: User })`).
 */
function collectLibraryDerivedBindings(
  sf: ts.SourceFile,
  seedNames: ReadonlySet<string>,
  macroNames: ReadonlySet<string>,
): { readonly allNames: Set<string>; readonly prunableNames: Set<string> } {
  const allNames = new Set<string>(seedNames);
  const prunableNames = new Set<string>();
  if (seedNames.size === 0) return { allNames, prunableNames };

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
        const bound = new Set<string>();
        collectBindingNames(decl.name, bound);
        for (const b of bound) {
          if (!allNames.has(b)) {
            allNames.add(b);
            prunableNames.add(b);
            changed = true;
          }
        }
      }
    }
  }
  return { allNames, prunableNames };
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
      m === "is"
    ) {
      return true;
    }
  }
  return false;
}

function collectCallSites(
  sf: ts.SourceFile,
  source: string,
  auto: boolean,
): {
  readonly sites: CandidateCallSite[];
  readonly prunableBindings: Set<string>;
} {
  const imports = collectImportBindings(sf);

  const macroMap = new Map<string, "compile" | "compileJson" | "compileStringify">();
  const zodSeeds = new Set<string>();
  const valibotNamespaces = new Set<string>();
  const valibotNamedFns = new Map<string, "parse" | "safeParse" | "is">();
  const valibotSeeds = new Set<string>();
  const arkSeeds = new Set<string>();
  const yupSeeds = new Set<string>();

  for (const imp of imports.values()) {
    if (MACRO_SPECIFIERS.has(imp.moduleSpecifier)) {
      if (imp.importedName === "compile" || imp.importedName === "compileJson" || imp.importedName === "compileStringify") {
        macroMap.set(imp.localName, imp.importedName);
      }
    } else if (ZOD_SPECIFIERS.has(imp.moduleSpecifier) || imp.moduleSpecifier.startsWith("zod/")) {
      zodSeeds.add(imp.localName);
    } else if (VALIBOT_SPECIFIERS.has(imp.moduleSpecifier)) {
      valibotSeeds.add(imp.localName);
      if (imp.importedName === "*") {
        valibotNamespaces.add(imp.localName);
      } else if (imp.importedName === "parse" || imp.importedName === "safeParse" || imp.importedName === "is") {
        valibotNamedFns.set(imp.localName, imp.importedName);
      }
    } else if (ARKTYPE_SPECIFIERS.has(imp.moduleSpecifier)) {
      arkSeeds.add(imp.localName);
    } else if (YUP_SPECIFIERS.has(imp.moduleSpecifier)) {
      yupSeeds.add(imp.localName);
    }
  }

  const macroNames = new Set<string>(macroMap.keys());
  const zodBindings = collectLibraryDerivedBindings(sf, zodSeeds, macroNames);
  const valibotBindings = collectLibraryDerivedBindings(sf, valibotSeeds, macroNames);
  const arkBindings = collectLibraryDerivedBindings(sf, arkSeeds, macroNames);
  const yupBindings = collectLibraryDerivedBindings(sf, yupSeeds, macroNames);

  // Track ArkType schema consts (not `type`/`scope` imports themselves!)
  const arkSchemaConsts = new Set<string>();
  for (const name of arkBindings.prunableNames) {
    arkSchemaConsts.add(name);
  }

  const prunableBindings = new Set<string>([
    ...zodBindings.prunableNames,
    ...valibotBindings.prunableNames,
    ...arkBindings.prunableNames,
    ...yupBindings.prunableNames,
  ]);

  const sites: CandidateCallSite[] = [];
  const skipSubtree = new Set<ts.Node>();

  const visit = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (skipSubtree.has(node)) return;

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
            if (referencesAnyIdentifier(schemaExpr, valibotBindings.allNames)) {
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

          // Zod: schema.parse(x), schema.safeParse(x)
          if (
            (method === "parse" || method === "safeParse") &&
            node.arguments.length === 1 &&
            zodSeeds.size > 0 &&
            referencesAnyIdentifier(recv, zodBindings.allNames) &&
            !(ts.isIdentifier(recv) && shadowed.has(recv.text))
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
            !(ts.isIdentifier(recv) && shadowed.has(recv.text))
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
            !(ts.isIdentifier(recv) && shadowed.has(recv.text))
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
  return { sites, prunableBindings };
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
  // Fast pre-check before invoking TS parser
  if (
    !source.includes("zod") &&
    !source.includes("valibot") &&
    !source.includes("arktype") &&
    !source.includes("yup") &&
    !source.includes("@alloykit/schema")
  ) {
    return null;
  }

  const sf = ts.createSourceFile(filePath, source, ts.ScriptTarget.ESNext, true);
  const auto = options.auto ?? true;
  const onUnsupported = options.onUnsupported ?? "fallback";
  const { sites, prunableBindings } = collectCallSites(sf, source, auto);
  if (sites.length === 0) return null;

  const basePrefix = pickSafePrefix(source, "__ak_sc_");
  const rtPrefix = `${basePrefix}rt_`;

  const edits: TextEdit[] = [];
  const helperDecls: string[] = [];
  const allUsedRuntime = new Set<string>();
  const compiledCache = new Map<string, string>();

  let compiledSites = 0;
  let fallbackSites = 0;
  let schemaCounter = 0;

  for (const site of sites) {
    const schemaSrc = source.slice(site.schemaExpr.getStart(sf), site.schemaExpr.getEnd());
    const style: ParserResultStyle = site.kind === "auto" ? (site.autoStyle ?? "alloy") : "alloy";
    const cacheKey = `${site.kind}\0${style}\0${site.extractVariant}\0${schemaSrc}`;

    let parserVar = compiledCache.get(cacheKey);
    if (parserVar === undefined) {
      try {
        const liveSchema = await evaluateExpressionSlice(
          sf,
          source,
          filePath,
          site.schemaExpr,
          options.nodePaths,
        );
        const { ir } = extractAnySchemaIR(liveSchema, site.extractVariant);
        const id = schemaCounter++;
        const localPrefix = `${basePrefix}s${id}_`;
        const emitted =
          site.kind === "macro_stringify"
            ? emitInlineStringifier(ir, { prefix: localPrefix, rtPrefix })
            : emitInlineParser(ir, {
                prefix: localPrefix,
                rtPrefix,
                kind: site.kind === "macro_json" ? "json" : "parser",
                resultStyle: style,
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
        if (site.kind !== "auto" || onUnsupported === "error") {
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
      } else {
        // schema.parse(arg) / Schema(arg) / schema.validateSync(arg) -> replace callee only!
        edits.push({
          start: site.callNode.expression.getStart(sf),
          end: site.callNode.expression.getEnd(),
          replacement: `${parserVar}.${site.autoMethod}`,
        });
      }
    } else {
      edits.push({
        start: site.callNode.getStart(sf),
        end: site.callNode.getEnd(),
        replacement: parserVar,
      });
    }

    compiledSites++;
    options.onDiagnostic?.({
      adapter: "schema",
      filePath,
      kind: "compiled",
      site: site.label,
    });
  }

  if (compiledSites === 0) return null;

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
  let insertOffset = 0;
  for (const stmt of transformedSf.statements) {
    if (ts.isImportDeclaration(stmt)) {
      insertOffset = stmt.getEnd();
    } else {
      break;
    }
  }
  const declBlock = `\n${helperDecls.join("\n\n")}\n`;
  transformed =
    importLine +
    transformed.slice(0, insertOffset) +
    declBlock +
    transformed.slice(insertOffset);

  // Prune dead schema consts and dead zod/valibot/arktype/yup/@alloykit/schema imports
  transformed = pruneDeadCode(transformed, filePath, {
    prunableModules: isSchemaLibrarySpecifier,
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
