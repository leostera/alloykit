/**
 * Iterative dead declaration and dead import pruner.
 *
 * After AlloyKit rewrites call sites in a module, declarations that were only used
 * as inputs to compiled sites (e.g. pure Effect thunks, Layers, Service tags,
 * Schemas, and their `effect` imports) become dead. Pruning them deterministically
 * guarantees bundlers tree-shake the original library 100% out of production.
 */

import ts from "typescript";
import { applyTextEdits, type TextEdit } from "./edits.js";
import { collectBindingNames, isExportedStatement, isValueIdentifierReference } from "./scope.js";

/** Collect all identifier names referenced in value positions anywhere inside `sf` excluding `excludedStmts`. */
function collectReferencedIdentifiers(
  sf: ts.SourceFile,
  excludedStmts: ReadonlySet<ts.Statement>,
): Set<string> {
  const refs = new Set<string>();
  for (const stmt of sf.statements) {
    if (excludedStmts.has(stmt)) continue;
    const visit = (n: ts.Node) => {
      // ExpressionWithTypeArguments (e.g. `class X extends Data.TaggedError("A")<{}>`) is a TypeNode
      // in TS's AST, but its `.expression` IS a live runtime value reference!
      if (ts.isExpressionWithTypeArguments(n)) {
        visit(n.expression);
        return;
      }
      if (ts.isTypeNode(n)) return;
      if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
        refs.add(n.text);
        return;
      }
      // Track shorthand property assignments like `{ foo }`
      if (ts.isShorthandPropertyAssignment(n)) {
        refs.add(n.name.text);
        return;
      }
      // Track export specifiers like `export { foo }`
      if (ts.isExportDeclaration(n) && n.exportClause && ts.isNamedExports(n.exportClause)) {
        for (const el of n.exportClause.elements) {
          if (!el.isTypeOnly) {
            refs.add((el.propertyName ?? el.name).text);
          }
        }
        return;
      }
      ts.forEachChild(n, visit);
    };
    visit(stmt);
  }
  return refs;
}

export interface PruneOptions {
  /** Module specifiers eligible for unused-import stripping (e.g. `"effect"`, `"effect/*"`). */
  readonly prunableModules: (specifier: string) => boolean;
  /** Non-exported top-level binding names known to be pure and safe to delete when unreferenced. */
  readonly prunableBindings: ReadonlySet<string>;
}

/**
 * Iteratively delete unreferenced pure declarations and unused imports from
 * `prunableModules` until fixpoint.
 */
export function pruneDeadCode(source: string, fileName: string, options: PruneOptions): string {
  let current = source;

  for (let pass = 0; pass < 16; pass++) {
    const sf = ts.createSourceFile(fileName, current, ts.ScriptTarget.ESNext, true);
    const deadStmts = new Set<ts.Statement>();
    const edits: TextEdit[] = [];

    // 1. Find unreferenced non-exported pure variable / class / function declarations
    for (const stmt of sf.statements) {
      if (isExportedStatement(stmt)) continue;

      const declared = new Set<string>();
      if (ts.isVariableStatement(stmt)) {
        for (const d of stmt.declarationList.declarations) {
          collectBindingNames(d.name, declared);
        }
      } else if ((ts.isClassDeclaration(stmt) || ts.isFunctionDeclaration(stmt)) && stmt.name) {
        declared.add(stmt.name.text);
      } else {
        continue;
      }

      if (declared.size === 0) continue;
      let allPrunable = true;
      for (const name of declared) {
        if (!options.prunableBindings.has(name)) {
          allPrunable = false;
          break;
        }
      }
      if (!allPrunable) continue;

      const refsOutside = collectReferencedIdentifiers(sf, new Set([stmt]));
      let anyUsed = false;
      for (const name of declared) {
        if (refsOutside.has(name)) {
          anyUsed = true;
          break;
        }
      }
      if (!anyUsed) {
        deadStmts.add(stmt);
        edits.push({ start: stmt.getFullStart(), end: stmt.getEnd(), replacement: "" });
      }
    }

    // 2. Prune unused value imports from prunableModules
    const liveRefs = collectReferencedIdentifiers(sf, deadStmts);
    for (const stmt of sf.statements) {
      if (!ts.isImportDeclaration(stmt)) continue;
      if (!ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      if (!options.prunableModules(stmt.moduleSpecifier.text)) continue;

      const clause = stmt.importClause;
      if (!clause || clause.isTypeOnly) continue;

      const defaultUsed = clause.name ? liveRefs.has(clause.name.text) : false;
      const nb = clause.namedBindings;

      if (!nb) {
        if (!defaultUsed) {
          edits.push({ start: stmt.getFullStart(), end: stmt.getEnd(), replacement: "" });
        }
        continue;
      }

      if (ts.isNamespaceImport(nb)) {
        if (!defaultUsed && !liveRefs.has(nb.name.text)) {
          edits.push({ start: stmt.getFullStart(), end: stmt.getEnd(), replacement: "" });
        }
        continue;
      }

      if (ts.isNamedImports(nb)) {
        const kept = nb.elements.filter((el) => el.isTypeOnly || liveRefs.has(el.name.text));
        if (kept.length === nb.elements.length) continue;

        if (!defaultUsed && kept.length === 0) {
          edits.push({ start: stmt.getFullStart(), end: stmt.getEnd(), replacement: "" });
        } else if (kept.length < nb.elements.length) {
          const keptText = kept.map((el) => current.slice(el.getStart(sf), el.getEnd())).join(", ");
          const defPart = defaultUsed && clause.name ? clause.name.text : "";
          const namedPart = kept.length > 0 ? `{ ${keptText} }` : "";
          const combined = [defPart, namedPart].filter(Boolean).join(", ");
          const modText = current.slice(stmt.moduleSpecifier.getStart(sf), stmt.moduleSpecifier.getEnd());
          edits.push({
            start: stmt.getStart(sf),
            end: stmt.getEnd(),
            replacement: `import ${combined} from ${modText};`,
          });
        }
      }
    }

    if (edits.length === 0) break;
    current = applyTextEdits(current, edits);
  }

  return current;
}
