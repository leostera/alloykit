/**
 * Cross-file Effect module specialization.
 *
 * Resolves relative ES imports (`./users.js`, `../layers/live.ts`) on disk and extracts
 * exported `Context.Service` tags and self-contained `Layer` declarations so multi-file
 * Effect applications compile across module boundaries with full diamond Layer memoization
 * and zero runtime overhead.
 */

import * as fs from "node:fs";
import * as path from "node:path";
import ts from "typescript";
import { extendShadowedScope, isExportedStatement } from "@alloykit/core";
import {
  analyzeLayerExpr,
  collectEffectImports,
  matchServiceClass,
  type ModuleAnalysisContext,
} from "./analyze.js";
import type { EffectIR, LayerIR } from "./ir.js";

export interface ExportedModuleEffects {
  readonly services: ReadonlyMap<string, string>; // exportName -> service tag
  readonly layers: ReadonlyMap<string, LayerIR>;  // exportName -> self-contained LayerIR
  readonly serviceMethods: ModuleAnalysisContext["serviceMethods"];
}

interface CacheEntry {
  readonly mtimeMs: number;
  readonly exports: ExportedModuleEffects;
}

const moduleCache = new Map<string, CacheEntry>();

const JS_GLOBALS = new Set([
  "undefined", "null", "true", "false", "NaN", "Infinity",
  "Object", "Array", "String", "Number", "Boolean", "BigInt", "Symbol", "Map", "Set", "WeakMap", "WeakSet",
  "Promise", "Error", "TypeError", "RangeError", "SyntaxError", "Date", "RegExp", "JSON", "Math",
  "URL", "URLSearchParams", "Headers", "Request", "Response", "fetch", "console", "crypto",
  "Uint8Array", "Int32Array", "ArrayBuffer", "DataView", "TextEncoder", "TextDecoder",
  "parseInt", "parseFloat", "isNaN", "isFinite", "encodeURIComponent", "decodeURIComponent",
  "setTimeout", "clearTimeout", "queueMicrotask", "structuredClone", "globalThis",
]);

/** Resolve a relative import specifier (incl. TS ESM `.js` -> `.ts`) to an existing file on disk. */
export function resolveRelativeModulePath(fromFilePath: string, specifier: string): string | null {
  if (!specifier.startsWith(".")) return null;
  const baseDir = path.dirname(fromFilePath);
  const raw = path.resolve(baseDir, specifier);
  const candidates: string[] = [];

  if (/\.m?jsx?$/.test(raw)) {
    const stem = raw.replace(/\.m?jsx?$/, "");
    candidates.push(`${stem}.ts`, `${stem}.tsx`, `${stem}.mts`, raw);
  } else if (/\.m?tsx?$/.test(raw)) {
    candidates.push(raw);
  } else {
    candidates.push(
      `${raw}.ts`,
      `${raw}.tsx`,
      `${raw}.mts`,
      path.join(raw, "index.ts"),
      path.join(raw, "index.tsx"),
      `${raw}.js`,
    );
  }

  for (const c of candidates) {
    try {
      if (fs.existsSync(c) && fs.statSync(c).isFile()) return c;
    } catch {
      // ignore fs errors
    }
  }
  return null;
}

/**
 * Collect free value-identifier references inside an AST expression that are NOT
 * bound locally inside the expression or listed in `allowed`.
 */
function hasUnsafeFreeRefs(node: ts.Node, allowed: ReadonlySet<string>): boolean {
  let unsafe = false;
  const walk = (n: ts.Node, bound: ReadonlySet<string>): void => {
    if (unsafe) return;
    if (ts.isTypeNode(n) || ts.isTypeParameterDeclaration(n)) return;
    if (ts.isPropertyAssignment(n)) {
      if (ts.isComputedPropertyName(n.name)) walk(n.name.expression, bound);
      walk(n.initializer, bound);
      return;
    }
    if (ts.isPropertyAccessExpression(n)) {
      walk(n.expression, bound);
      return;
    }
    if (ts.isFunctionLike(n)) {
      const next = extendShadowedScope(n, bound);
      if ("body" in n && n.body) walk(n.body, next);
      return;
    }
    if (ts.isBlock(n)) {
      const next = extendShadowedScope(n, bound);
      for (const s of n.statements) walk(s, next);
      return;
    }
    if (ts.isVariableDeclaration(n)) {
      if (n.initializer) walk(n.initializer, bound);
      return;
    }
    if (ts.isIdentifier(n)) {
      const name = n.text;
      if (!bound.has(name) && !allowed.has(name) && !JS_GLOBALS.has(name)) {
        unsafe = true;
      }
      return;
    }
    ts.forEachChild(n, (c) => walk(c, bound));
  };
  walk(node, new Set());
  return unsafe;
}

/**
 * Analyze a relative TypeScript module to extract its exported Context.Service tags
 * and self-contained Layer declarations (cached by mtime).
 */
export async function loadExportedModuleEffects(
  resolvedPath: string,
  emitBodyFn: (ir: EffectIR, envVar: string) => string,
  schemaHelpers: ModuleAnalysisContext["schemaHelpers"],
  visiting: Set<string> = new Set(),
): Promise<ExportedModuleEffects | null> {
  if (visiting.has(resolvedPath)) return null;
  let stat: fs.Stats;
  try {
    stat = fs.statSync(resolvedPath);
  } catch {
    return null;
  }
  const cached = moduleCache.get(resolvedPath);
  if (cached && cached.mtimeMs === stat.mtimeMs) return cached.exports;

  visiting.add(resolvedPath);
  try {
    const src = fs.readFileSync(resolvedPath, "utf8");
    const sf = ts.createSourceFile(resolvedPath, src, ts.ScriptTarget.Latest, true);
    const imports = collectEffectImports(sf);
    if (imports.bindings.size === 0) {
      const empty: ExportedModuleEffects = { services: new Map(), layers: new Map(), serviceMethods: new Map() };
      moduleCache.set(resolvedPath, { mtimeMs: stat.mtimeMs, exports: empty });
      return empty;
    }

    const subCtx: ModuleAnalysisContext = {
      sf,
      source: src,
      filePath: resolvedPath,
      imports,
      services: new Map(),
      layers: new Map(),
      helpers: new Map(),
      serviceMethods: new Map(),
      schemaHelpers,
      prunableBindings: new Set(),
      layerIdCounter: 0,
    };

    // Recursively import services/layers from this file's own relative imports
    await populateCrossFileBindings(sf, resolvedPath, subCtx, emitBodyFn, visiting);

    const exportedServices = new Map<string, string>();
    const exportedLayers = new Map<string, LayerIR>();

    // Allowed identifiers for self-contained Layer analysis: Effect namespace bindings + known services/layers
    const allowedIdents = new Set<string>([
      ...imports.bindings.keys(),
      ...subCtx.services.keys(),
      ...subCtx.layers.keys(),
    ]);

    for (const stmt of sf.statements) {
      if (ts.isClassDeclaration(stmt)) {
        const svc = matchServiceClass(stmt, subCtx);
        if (svc) {
          subCtx.services.set(svc.className, svc.tag);
          allowedIdents.add(svc.className);
          if (isExportedStatement(stmt)) {
            exportedServices.set(svc.className, svc.tag);
          }
        }
        continue;
      }

      if (ts.isVariableStatement(stmt) && stmt.declarationList.declarations.length === 1) {
        const decl = stmt.declarationList.declarations[0]!;
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        const name = decl.name.text;
        // Only specialize Layers whose expressions do not capture module-private state/imports
        if (hasUnsafeFreeRefs(decl.initializer, allowedIdents)) continue;
        try {
          const layerIr = await analyzeLayerExpr(
            decl.initializer,
            subCtx,
            new Set(),
            emitBodyFn,
            new Map(),
            `${resolvedPath}#${name}`,
          );
          subCtx.layers.set(name, layerIr);
          allowedIdents.add(name);
          if (isExportedStatement(stmt)) {
            exportedLayers.set(name, layerIr);
          }
        } catch {
          // Non-Layer or unsupported Layer -> skip cleanly
        }
      }
    }

    const result: ExportedModuleEffects = {
      services: exportedServices,
      layers: exportedLayers,
      serviceMethods: subCtx.serviceMethods,
    };
    moduleCache.set(resolvedPath, { mtimeMs: stat.mtimeMs, exports: result });
    return result;
  } finally {
    visiting.delete(resolvedPath);
  }
}

/**
 * Populate `ctx.services` and `ctx.layers` from all relative ES imports in `sf`.
 * Returns the set of relative module specifiers from which bindings were specialized.
 */
export async function populateCrossFileBindings(
  sf: ts.SourceFile,
  filePath: string,
  ctx: ModuleAnalysisContext,
  emitBodyFn: (ir: EffectIR, envVar: string) => string,
  visiting: Set<string> = new Set(),
): Promise<Set<string>> {
  const specializedSpecifiers = new Set<string>();

  for (const stmt of sf.statements) {
    if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
    const spec = stmt.moduleSpecifier.text;
    if (!spec.startsWith(".")) continue;
    const clause = stmt.importClause;
    if (!clause || clause.isTypeOnly || !clause.namedBindings || !ts.isNamedImports(clause.namedBindings)) {
      continue;
    }

    const resolved = resolveRelativeModulePath(filePath, spec);
    if (!resolved) continue;

    const exported = await loadExportedModuleEffects(resolved, emitBodyFn, ctx.schemaHelpers, visiting);
    if (!exported) continue;

    let usedFromSpec = false;
    for (const el of clause.namedBindings.elements) {
      if (el.isTypeOnly) continue;
      const exportName = el.propertyName ? el.propertyName.text : el.name.text;
      const localName = el.name.text;

      const svcTag = exported.services.get(exportName);
      if (svcTag) {
        ctx.services.set(localName, svcTag);
        ctx.prunableBindings.add(localName);
        usedFromSpec = true;
      }
      const layerIr = exported.layers.get(exportName);
      if (layerIr) {
        ctx.layers.set(localName, layerIr);
        ctx.prunableBindings.add(localName);
        usedFromSpec = true;
      }
    }
    if (usedFromSpec) {
      for (const [tag, methods] of exported.serviceMethods) {
        let dest = ctx.serviceMethods.get(tag);
        if (!dest) {
          dest = new Map();
          ctx.serviceMethods.set(tag, dest);
        }
        for (const [m, caps] of methods) dest.set(m, caps);
      }
      specializedSpecifiers.add(spec);
    }
  }

  return specializedSpecifiers;
}
