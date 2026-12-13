/**
 * Browser-safe replacement for packages/alloykit-core/src/eval-slice.ts used
 * ONLY inside the Playground Web Worker.
 */

import * as effectPkg from "effect";
import ts from "typescript";
import * as valibotPkg from "valibot";
import * as yupPkg from "yup";
import * as zodPkg from "zod";
function collectBindingNames(name: ts.BindingName, out: Set<string>): void {
  if (ts.isIdentifier(name)) {
    out.add(name.text);
    return;
  }
  for (const el of name.elements) {
    if (ts.isBindingElement(el)) {
      collectBindingNames(el.name, out);
    }
  }
}

function isValueIdentifierReference(id: ts.Identifier): boolean {
  const parent = id.parent;
  if (!parent) return true;
  if (ts.isPropertyAccessExpression(parent) && parent.name === id) return false;
  if (ts.isPropertyAssignment(parent) && parent.name === id) return false;
  if (ts.isMethodDeclaration(parent) && parent.name === id) return false;
  if (ts.isPropertyDeclaration(parent) && parent.name === id) return false;
  if (ts.isBindingElement(parent) && parent.propertyName === id) return false;
  if (ts.isImportSpecifier(parent) || ts.isImportClause(parent) || ts.isNamespaceImport(parent)) {
    return false;
  }
  if (ts.isTypeReferenceNode(parent) || ts.isTypeQueryNode(parent)) return false;
  if (ts.isLabeledStatement(parent) && parent.label === id) return false;
  if ((ts.isBreakStatement(parent) || ts.isContinueStatement(parent)) && parent.label === id) {
    return false;
  }
  return true;
}

function collectFreeIdentifiers(node: ts.Node, out: Set<string>): void {
  const visit = (n: ts.Node) => {
    if (ts.isExpressionWithTypeArguments(n)) {
      visit(n.expression);
      return;
    }
    if (ts.isTypeNode(n)) return;
    if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
      out.add(n.text);
      return;
    }
    ts.forEachChild(n, visit);
  };
  visit(node);
}

interface TopLevelDef {
  readonly stmt: ts.Statement;
  readonly index: number;
  readonly names: ReadonlySet<string>;
}

function indexTopLevelDefs(sf: ts.SourceFile): Map<string, TopLevelDef> {
  const map = new Map<string, TopLevelDef>();
  sf.statements.forEach((stmt, index) => {
    const names = new Set<string>();
    if (ts.isImportDeclaration(stmt) && stmt.importClause && !stmt.importClause.isTypeOnly) {
      if (stmt.importClause.name) names.add(stmt.importClause.name.text);
      const nb = stmt.importClause.namedBindings;
      if (nb && ts.isNamespaceImport(nb)) names.add(nb.name.text);
      if (nb && ts.isNamedImports(nb)) {
        for (const el of nb.elements) {
          if (!el.isTypeOnly) names.add(el.name.text);
        }
      }
    } else if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        collectBindingNames(d.name, names);
      }
    } else if ((ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) && stmt.name) {
      names.add(stmt.name.text);
    } else if (ts.isEnumDeclaration(stmt)) {
      names.add(stmt.name.text);
    }

    if (names.size > 0) {
      const def: TopLevelDef = { stmt, index, names };
      for (const n of names) map.set(n, def);
    }
  });
  return map;
}

export function sliceExpressionSource(
  sf: ts.SourceFile,
  source: string,
  targetExpr: ts.Expression,
): string {
  const defs = indexTopLevelDefs(sf);
  const includedIndices = new Set<number>();
  const queue: Array<ts.Node> = [targetExpr];
  const visitedNames = new Set<string>();

  while (queue.length > 0) {
    const cur = queue.pop()!;
    const refs = new Set<string>();
    collectFreeIdentifiers(cur, refs);
    for (const ref of refs) {
      if (visitedNames.has(ref)) continue;
      visitedNames.add(ref);
      const def = defs.get(ref);
      if (def && !includedIndices.has(def.index)) {
        includedIndices.add(def.index);
        queue.push(def.stmt);
      }
    }
  }

  const ordered = [...includedIndices].sort((a, b) => a - b);
  const parts: string[] = [];
  for (const idx of ordered) {
    const stmt = sf.statements[idx]!;
    let text = source.slice(stmt.getStart(sf), stmt.getEnd());
    text = text.replace(/^export\s+(?:default\s+)?/, "");
    parts.push(text);
  }
  const exprText = source.slice(targetExpr.getStart(sf), targetExpr.getEnd());
  parts.push(`export const __alloy_value = (${exprText});`);
  return parts.join("\n");
}

const SANDBOX_MODULES: Record<string, unknown> = {
  zod: { ...zodPkg, default: zodPkg },
  "zod/v4": { ...zodPkg, default: zodPkg },
  valibot: { ...valibotPkg, default: valibotPkg },
  yup: { ...yupPkg, default: yupPkg },
  effect: { ...effectPkg, default: effectPkg },
  "effect/Schema": effectPkg.Schema,
  "@alloykit/ts": { comptime: <T>(fn: () => T) => fn() },
  "@alloykit/comptime": { comptime: <T>(fn: () => T) => fn() },
};

const evalCache = new Map<string, unknown>();

export async function evaluateExpressionSlice(
  sf: ts.SourceFile,
  source: string,
  _filePath: string,
  targetExpr: ts.Expression,
): Promise<unknown> {
  const sliceCode = sliceExpressionSource(sf, source, targetExpr);
  if (evalCache.has(sliceCode)) {
    return evalCache.get(sliceCode);
  }

  const js = ts.transpileModule(sliceCode, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
      esModuleInterop: true,
    },
  }).outputText;

  const exportsObj: Record<string, unknown> = {};
  const moduleObj = { exports: exportsObj };
  const cloudflareStub = new Proxy(
    {},
    {
      get(_target, prop) {
        if (prop === "__esModule") return true;
        return class {};
      },
    },
  );
  const fakeRequire = (spec: string) => {
    if (spec in SANDBOX_MODULES) return SANDBOX_MODULES[spec];
    if (spec.startsWith("cloudflare:")) return cloudflareStub;
    throw new Error(`Module "${spec}" is not bundled in the browser playground sandbox.`);
  };

  const esmWrapper = `export default function __run(require, exports, module) {\n${js}\n}\n`;
  const bytes = new TextEncoder().encode(esmWrapper);
  let bin = "";
  for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]!);
  const dataUrl = `data:text/javascript;base64,${btoa(bin)}`;

  // Executed strictly via ESM module import inside the isolated browser playground Web Worker (zero eval / zero Function)
  const loaded = (await import(/* @vite-ignore */ dataUrl)) as {
    default: (
      req: (spec: string) => unknown,
      exp: Record<string, unknown>,
      mod: { exports: Record<string, unknown> },
    ) => void;
  };
  loaded.default(fakeRequire, exportsObj, moduleObj);

  const val = (moduleObj.exports as Record<string, unknown>).__alloy_value;
  if (evalCache.size > 128) evalCache.clear();
  evalCache.set(sliceCode, val);
  return val;
}

export type BatchedSliceOutcome =
  | { readonly ok: true; readonly value: unknown }
  | { readonly ok: false; readonly error: unknown };

export async function evaluateExpressionSlices(
  sf: ts.SourceFile,
  source: string,
  filePath: string,
  targetExprs: ReadonlyArray<ts.Expression>,
  _nodePaths?: ReadonlyArray<string>,
): Promise<ReadonlyArray<BatchedSliceOutcome>> {
  const outcomes: BatchedSliceOutcome[] = [];
  for (const expr of targetExprs) {
    try {
      const value = await evaluateExpressionSlice(sf, source, filePath, expr);
      outcomes.push({ ok: true, value });
    } catch (error) {
      outcomes.push({ ok: false, error });
    }
  }
  return outcomes;
}
