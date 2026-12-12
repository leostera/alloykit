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

  // 1. Method-style schemas (Zod / Yup / ArkType) + top-level schemas passed to zValidator/sValidator/vValidator
  for (const varName of allMethodVars) {
    const outcome = outcomes[`var:${varName}`];
    if (!outcome || !outcome.ok) continue;
    const extracted = extractIRFromLiveValue(outcome.value);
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
    const outcome = outcomes[`hval:${idx}`];
    if (!outcome || !outcome.ok) return;
    const extracted = extractIRFromLiveValue(outcome.value);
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
