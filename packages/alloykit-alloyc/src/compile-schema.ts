/**
 * Post-bundle AOT Schema compiler pass (Zod v3/v4, Valibot v1, ArkType v2/v3, Yup v1).
 *
 * Slices candidate schema expressions directly out of the bundle itself (zero `node_modules`),
 * verifies them with `@alloykit/schema`'s runtime duck-type guards, extracts `CompiledIR`,
 * and replaces schema initializers / Valibot calls with zero-eval inline parsers.
 */

import ts from "typescript";
import { GENERIC_ES_ANY, pickSafePrefix, type TargetProfile, type TextEdit } from "@alloykit/core";
import {
  createSharedEmitRegistry,
  emitInlineParser,
  extractArkTypeIR,
  extractValibotIR,
  extractYupIR,
  extractZodIR,
  isArkTypeSchema,
  isValibotSchema,
  isYupSchema,
  isZodSchema,
  type CompiledIR,
  type ParserResultStyle,
} from "@alloykit/schema";
import type { BundleFingerprint } from "./fingerprint.js";
import { evaluateInBundleTargets } from "./slice.js";
import { VIRTUAL_RUNTIME_SPECIFIERS } from "./runtimes.js";

export interface PostBundleSchemaResult {
  readonly edits: TextEdit[];
  readonly compiledCount: number;
  readonly erasedPackages: ReadonlySet<string>;
}

interface ValibotCallSite {
  readonly callNode: ts.CallExpression;
  readonly schemaExpr: ts.Expression;
  readonly inputExpr: ts.Expression;
  readonly method: "safeParse" | "parse" | "is";
}

function findValibotCallSites(
  sf: ts.SourceFile,
  fp: BundleFingerprint,
): ValibotCallSite[] {
  const { safeParseFns, parseFns, isFns } = fp.valibot;
  if (safeParseFns.size === 0 && parseFns.size === 0 && isFns.size === 0) {
    return [];
  }
  const sites: ValibotCallSite[] = [];
  const visit = (n: ts.Node): void => {
    if (ts.isCallExpression(n) && ts.isIdentifier(n.expression) && n.arguments.length >= 2) {
      const fnName = n.expression.text;
      let method: "safeParse" | "parse" | "is" | null = null;
      if (safeParseFns.has(fnName)) method = "safeParse";
      else if (parseFns.has(fnName)) method = "parse";
      else if (isFns.has(fnName)) method = "is";
      if (method && n.arguments.length === 2) {
        sites.push({
          callNode: n,
          schemaExpr: n.arguments[0]!,
          inputExpr: n.arguments[1]!,
          method,
        });
        return;
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(sf);
  return sites;
}

function extractIRFromLiveValue(
  val: unknown,
): { readonly ir: CompiledIR; readonly style: ParserResultStyle; readonly pkg: string } | null {
  try {
    if (isZodSchema(val)) {
      return { ir: extractZodIR(val), style: "zod", pkg: "zod" };
    }
    if (isValibotSchema(val)) {
      return { ir: extractValibotIR(val), style: "valibot", pkg: "valibot" };
    }
    if (isYupSchema(val)) {
      return { ir: extractYupIR(val), style: "yup", pkg: "yup" };
    }
    if (isArkTypeSchema(val)) {
      return { ir: extractArkTypeIR(val), style: "arktype", pkg: "arktype" };
    }
  } catch {
    return null;
  }
  return null;
}

interface HonoValidatorSchemaSite {
  readonly schemaExpr: ts.Expression;
  readonly style: "standard" | "zod" | "valibot";
}

function findHonoValidatorSchemaSites(
  sf: ts.SourceFile,
  fp: BundleFingerprint,
): {
  readonly varNames: Set<string>;
  readonly inlineSites: HonoValidatorSchemaSite[];
} {
  const varNames = new Set<string>();
  const inlineSites: HonoValidatorSchemaSite[] = [];
  if (fp.honoValidators.size === 0) return { varNames, inlineSites };

  const visit = (n: ts.Node): void => {
    if (
      ts.isCallExpression(n) &&
      ts.isIdentifier(n.expression) &&
      n.arguments.length >= 2 &&
      ts.isStringLiteralLike(n.arguments[0]!)
    ) {
      const style = fp.honoValidators.get(n.expression.text);
      if (style) {
        let sExpr = n.arguments[1]!;
        while (ts.isParenthesizedExpression(sExpr)) sExpr = sExpr.expression;
        if (ts.isIdentifier(sExpr) && fp.declInits.has(sExpr.text)) {
          varNames.add(sExpr.text);
        } else {
          inlineSites.push({ schemaExpr: sExpr, style });
        }
        return;
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(sf);
  return { varNames, inlineSites };
}

/**
 * Compile all detected bundled schemas in `sf` and return exact `TextEdit[]`
 * (including prepend edit at offset 0 for hoisted helpers and virtual runtime import).
 */
export async function compileBundledSchemas(
  sf: ts.SourceFile,
  source: string,
  fp: BundleFingerprint,
  target: TargetProfile = GENERIC_ES_ANY,
): Promise<PostBundleSchemaResult> {
  const valibotCalls = findValibotCallSites(sf, fp);
  const honoValSites = findHonoValidatorSchemaSites(sf, fp);
  const allMethodVars = new Set<string>([...fp.schemaMethodVars, ...honoValSites.varNames]);
  const targets: Array<{ readonly key: string; readonly expr: ts.Expression }> = [];

  for (const varName of allMethodVars) {
    const info = fp.declInits.get(varName);
    if (info) {
      targets.push({ key: `var:${varName}`, expr: info.init });
    }
  }
  valibotCalls.forEach((vc, idx) => {
    targets.push({ key: `valibot:${idx}`, expr: vc.schemaExpr });
  });
  honoValSites.inlineSites.forEach((hv, idx) => {
    targets.push({ key: `hval:${idx}`, expr: hv.schemaExpr });
  });

  if (targets.length === 0) {
    return { edits: [], compiledCount: 0, erasedPackages: new Set() };
  }

  let outcomes: Awaited<ReturnType<typeof evaluateInBundleTargets>>;
  try {
    outcomes = await evaluateInBundleTargets(sf, source, targets);
  } catch {
    return { edits: [], compiledCount: 0, erasedPackages: new Set() };
  }

  const basePrefix = pickSafePrefix(source, "__ak_ps");
  const rtPrefix = `${basePrefix}_rt_`;
  const reg = createSharedEmitRegistry(`${basePrefix}_s_`, rtPrefix);
  const allUsedRuntime = new Set<string>();
  const helperDecls: string[] = [];
  const edits: TextEdit[] = [];
  const erasedPackages = new Set<string>();
  let compiledCount = 0;
  let schemaIdx = 0;

/**
 * Bundle-wide fixed-point escape guard for top-level schema initializer replacement.
 *
 * Replacing `const idSchema = z.string().min(1)` (or `z.compile(...)`) with `_wrapZod(...)`
 * strips Zod's internal `._zod` metadata. That is ONLY sound if every bundle-wide reference
 * to `idSchema` is either:
 *   - a parser invocation (`.parse`, `.safeParse`, `.parseAsync`, `.safeParseAsync`, `.is`, `["~standard"]`),
 *   - a Hono validator argument (`zValidator(t, idSchema)` / `sValidator` / `vValidator`), OR
 *   - inside the initializer of another top-level schema variable that is ALSO being replaced
 *     (or an inline Hono validator schema expression that is ALSO being replaced).
 *
 * If an uncompiled schema (e.g. one with a custom `.transform((v, ctx) => ...)`) composes
 * `idSchema` via `z.object({ id: idSchema })`, fixed-point pruning removes `idSchema` from
 * `safeVars` so it retains its real `._zod` metadata at runtime!
 */
function pruneEscapedSchemaVars(
  sf: ts.SourceFile,
  fp: BundleFingerprint,
  compiledVars: ReadonlySet<string>,
  compiledInlineRanges: ReadonlyArray<{ readonly start: number; readonly end: number }>,
): Set<string> {
  const safeVars = new Set<string>(compiledVars);
  if (safeVars.size === 0) return safeVars;

  const isInsideRange = (pos: number, r: { readonly start: number; readonly end: number }): boolean =>
    pos >= r.start && pos < r.end;

  let changed = true;
  while (changed) {
    changed = false;
    // Collect active replaced spans: initializers of surviving `safeVars` + compiled inline validator exprs
    const activeInitNodes = new Set<ts.Node>();
    for (const v of safeVars) {
      const info = fp.declInits.get(v);
      if (info) activeInitNodes.add(info.init);
    }

    const escaped = new Set<string>();

    const visit = (n: ts.Node, shadowed: ReadonlySet<string>): void => {
      // Skip subtrees whose entire expression is being replaced by a compiled parser!
      if (activeInitNodes.has(n)) return;
      const nStart = n.getStart(sf);
      if (compiledInlineRanges.some((r) => isInsideRange(nStart, r))) return;

      // Skip binding name of a variable declaration itself
      if (ts.isVariableDeclaration(n) && ts.isIdentifier(n.name)) {
        if (n.initializer) visit(n.initializer, shadowed);
        return;
      }

      // Compute lexical shadowing for functions/blocks/catch
      let nextSh = shadowed;
      if (ts.isFunctionLike(n)) {
        const s = new Set(shadowed);
        if ("name" in n && n.name && ts.isIdentifier(n.name)) s.add(n.name.text);
        for (const p of n.parameters) {
          if (ts.isIdentifier(p.name)) s.add(p.name.text);
        }
        nextSh = s;
      } else if (ts.isCatchClause(n) && n.variableDeclaration && ts.isIdentifier(n.variableDeclaration.name)) {
        const s = new Set(shadowed);
        s.add(n.variableDeclaration.name.text);
        nextSh = s;
      }

      if (ts.isIdentifier(n) && safeVars.has(n.text) && !shadowed.has(n.text)) {
        const p = n.parent;
        // Skip non-value positions (property name, label, export specifier, etc.)
        if (
          (ts.isPropertyAccessExpression(p) && p.name === n) ||
          (ts.isPropertyAssignment(p) && p.name === n) ||
          (ts.isMethodDeclaration(p) && p.name === n) ||
          (ts.isParameter(p) && p.name === n) ||
          ts.isExportSpecifier(p)
        ) {
          return;
        }
        // Safe: `S.parse(...)`, `S.safeParse(...)`, `S.parseAsync(...)`, `S.safeParseAsync(...)`, `S.is(...)`
        if (
          ts.isPropertyAccessExpression(p) &&
          !p.questionDotToken &&
          p.expression === n &&
          (p.name.text === "parse" ||
            p.name.text === "safeParse" ||
            p.name.text === "parseAsync" ||
            p.name.text === "safeParseAsync" ||
            p.name.text === "is")
        ) {
          return;
        }
        // Safe: `S["~standard"]`
        if (
          ts.isElementAccessExpression(p) &&
          p.expression === n &&
          ts.isStringLiteral(p.argumentExpression) &&
          p.argumentExpression.text === "~standard"
        ) {
          return;
        }
        // Safe: `zValidator("json", S, ...)` / `sValidator` / `vValidator`
        if (
          ts.isCallExpression(p) &&
          p.arguments[1] === n &&
          ts.isIdentifier(p.expression) &&
          fp.honoValidators.has(p.expression.text)
        ) {
          return;
        }
        // Safe: Valibot bare call `safeParse(S, x)` / `parse(S, x)` / `is(S, x)`
        if (
          ts.isCallExpression(p) &&
          p.arguments[0] === n &&
          ts.isIdentifier(p.expression) &&
          (fp.valibot.safeParseFns.has(p.expression.text) ||
            fp.valibot.parseFns.has(p.expression.text) ||
            fp.valibot.isFns.has(p.expression.text))
        ) {
          return;
        }
        // Anything else (e.g. uncompiled `z.object({ id: S })`, `S.optional()`, `export { S }`) escapes!
        escaped.add(n.text);
        return;
      }

      ts.forEachChild(n, (c) => visit(c, nextSh));
    };

    visit(sf, new Set());

    for (const v of escaped) {
      if (safeVars.delete(v)) {
        changed = true;
      }
    }
  }

  return safeVars;
}

  // Pre-filter top-level vars & inline sites that extracted IR cleanly, then run fixed-point escape pruning!
  const extractedVars = new Map<
    string,
    { readonly ir: CompiledIR; readonly style: ParserResultStyle; readonly pkg: string }
  >();
  for (const varName of allMethodVars) {
    const outcome = outcomes[`var:${varName}`];
    if (!outcome || !outcome.ok) continue;
    const extracted = extractIRFromLiveValue(outcome.value);
    if (!extracted) continue;
    if (fp.declInits.has(varName)) {
      extractedVars.set(varName, extracted);
    }
  }

  const compiledInlineRanges: Array<{ readonly start: number; readonly end: number }> = [];
  const extractedInline = new Map<
    number,
    { readonly ir: CompiledIR; readonly style: ParserResultStyle; readonly pkg: string }
  >();
  honoValSites.inlineSites.forEach((hv, idx) => {
    const outcome = outcomes[`hval:${idx}`];
    if (!outcome || !outcome.ok) return;
    const extracted = extractIRFromLiveValue(outcome.value);
    if (!extracted) return;
    extractedInline.set(idx, extracted);
    compiledInlineRanges.push({
      start: hv.schemaExpr.getStart(sf),
      end: hv.schemaExpr.getEnd(),
    });
  });

  const safeVarNames = pruneEscapedSchemaVars(sf, fp, new Set(extractedVars.keys()), compiledInlineRanges);

  // 1. Method-style schemas (Zod / Yup / ArkType) + top-level schemas passed to zValidator/sValidator/vValidator
  for (const varName of safeVarNames) {
    const extracted = extractedVars.get(varName);
    if (!extracted) continue;
    const info = fp.declInits.get(varName);
    if (!info) continue;

    const emitted = emitInlineParser(extracted.ir, {
      prefix: `${basePrefix}_m${schemaIdx++}_`,
      rtPrefix,
      kind: "parser",
      resultStyle: extracted.style,
      sharedRegistry: reg,
      target,
    });
    for (const r of emitted.usedRuntime) allUsedRuntime.add(r);
    if (emitted.decls.trim()) helperDecls.push(emitted.decls);

    edits.push({
      start: info.init.getStart(sf),
      end: info.init.getEnd(),
      replacement: emitted.expr,
    });
    erasedPackages.add(extracted.pkg);
    compiledCount++;
  }

  // 1b. Inline Hono validator schema arguments (`zValidator("json", z.object(...))`, `sValidator`, `vValidator`)
  honoValSites.inlineSites.forEach((hv, idx) => {
    const extracted = extractedInline.get(idx);
    if (!extracted) return;

    const emitted = emitInlineParser(extracted.ir, {
      prefix: `${basePrefix}_hv${schemaIdx++}_`,
      rtPrefix,
      kind: "parser",
      resultStyle: extracted.style,
      sharedRegistry: reg,
      target,
    });
    for (const r of emitted.usedRuntime) allUsedRuntime.add(r);
    if (emitted.decls.trim()) helperDecls.push(emitted.decls);

    edits.push({
      start: hv.schemaExpr.getStart(sf),
      end: hv.schemaExpr.getEnd(),
      replacement: emitted.expr,
    });
    erasedPackages.add(extracted.pkg);
    compiledCount++;
  });

  // 2. Valibot call-site compilation (`safeParse(schema, input)` / `parse` / `is`)
  valibotCalls.forEach((vc, idx) => {
    const outcome = outcomes[`valibot:${idx}`];
    if (!outcome || !outcome.ok) return;
    if (!isValibotSchema(outcome.value)) return;

    let ir: CompiledIR;
    try {
      ir = extractValibotIR(outcome.value);
    } catch {
      return;
    }

    const pName = `${basePrefix}_v${schemaIdx++}_`;
    const emitted = emitInlineParser(ir, {
      prefix: pName,
      rtPrefix,
      kind: "parser",
      resultStyle: "valibot",
      sharedRegistry: reg,
      target,
    });
    for (const r of emitted.usedRuntime) allUsedRuntime.add(r);
    if (emitted.decls.trim()) helperDecls.push(emitted.decls);

    const parserConst = `${pName}val`;
    helperDecls.push(`const ${parserConst} = ${emitted.expr};`);
    const inputSrc = source.slice(vc.inputExpr.getStart(sf), vc.inputExpr.getEnd());
    const callRepl =
      vc.method === "safeParse"
        ? `${parserConst}.safeParse(${inputSrc})`
        : vc.method === "parse"
          ? `${parserConst}.parse(${inputSrc})`
          : `${parserConst}.safeParse(${inputSrc}).success`;

    edits.push({
      start: vc.callNode.getStart(sf),
      end: vc.callNode.getEnd(),
      replacement: callRepl,
    });
    erasedPackages.add("valibot");
    compiledCount++;
  });

  if (edits.length === 0) {
    return { edits: [], compiledCount: 0, erasedPackages };
  }

  for (const r of reg.usedRuntime) allUsedRuntime.add(r);
  const rtImport =
    allUsedRuntime.size > 0
      ? `import { ${[...allUsedRuntime]
          .sort()
          .map((n) => `${n} as ${rtPrefix}${n}`)
          .join(", ")} } from ${JSON.stringify(VIRTUAL_RUNTIME_SPECIFIERS.schema)};\n`
      : "";
  const sharedDecls = reg.flushDecls();
  const hoist = `${rtImport}${sharedDecls ? `${sharedDecls}\n` : ""}${helperDecls.join("\n")}\n`;

  return {
    edits: [{ start: 0, end: 0, replacement: hoist }, ...edits],
    compiledCount,
    erasedPackages,
  };
}
