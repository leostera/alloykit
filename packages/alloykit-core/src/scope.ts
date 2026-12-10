/**
 * TypeScript AST import and lexical shadowing helpers shared across AlloyKit frontends.
 */

import ts from "typescript";

export interface ImportBinding {
  readonly localName: string;
  readonly importedName: string; // "*" for namespace import, "default" for default import
  readonly moduleSpecifier: string;
  readonly decl: ts.ImportDeclaration;
  readonly specifierNode: ts.ImportSpecifier | ts.NamespaceImport | ts.Identifier;
}

/** Collect all value import bindings in a SourceFile (ignoring `import type`). */
export function collectImportBindings(sf: ts.SourceFile): Map<string, ImportBinding> {
  const out = new Map<string, ImportBinding>();

  for (const stmt of sf.statements) {
    if (!ts.isImportDeclaration(stmt)) continue;
    const clause = stmt.importClause;
    if (!clause || clause.isTypeOnly) continue;
    if (!ts.isStringLiteral(stmt.moduleSpecifier)) continue;
    const mod = stmt.moduleSpecifier.text;

    if (clause.name) {
      out.set(clause.name.text, {
        localName: clause.name.text,
        importedName: "default",
        moduleSpecifier: mod,
        decl: stmt,
        specifierNode: clause.name,
      });
    }

    const nb = clause.namedBindings;
    if (!nb) continue;
    if (ts.isNamespaceImport(nb)) {
      out.set(nb.name.text, {
        localName: nb.name.text,
        importedName: "*",
        moduleSpecifier: mod,
        decl: stmt,
        specifierNode: nb,
      });
    } else if (ts.isNamedImports(nb)) {
      for (const el of nb.elements) {
        if (el.isTypeOnly) continue;
        out.set(el.name.text, {
          localName: el.name.text,
          importedName: el.propertyName ? el.propertyName.text : el.name.text,
          moduleSpecifier: mod,
          decl: stmt,
          specifierNode: el,
        });
      }
    }
  }

  return out;
}

/** Collect all identifier names bound by a BindingName (identifier, object, or array pattern). */
export function collectBindingNames(name: ts.BindingName, out: Set<string>): void {
  if (ts.isIdentifier(name)) {
    out.add(name.text);
  } else if (ts.isObjectBindingPattern(name) || ts.isArrayBindingPattern(name)) {
    for (const el of name.elements) {
      if (ts.isBindingElement(el)) {
        collectBindingNames(el.name, out);
      }
    }
  }
}

/**
 * Extend a lexical shadowing set when descending into a scope-introducing AST node.
 * Returns the original set unchanged when `node` introduces no new bindings.
 */
export function extendShadowedScope(node: ts.Node, shadowed: ReadonlySet<string>): ReadonlySet<string> {
  const added = new Set<string>();

  if (
    ts.isFunctionDeclaration(node) ||
    ts.isFunctionExpression(node) ||
    ts.isArrowFunction(node) ||
    ts.isMethodDeclaration(node)
  ) {
    if ("name" in node && node.name && ts.isIdentifier(node.name)) {
      added.add(node.name.text);
    }
    for (const p of node.parameters) {
      collectBindingNames(p.name, added);
    }
  } else if (ts.isBlock(node)) {
    for (const s of node.statements) {
      if (ts.isVariableStatement(s)) {
        for (const d of s.declarationList.declarations) {
          collectBindingNames(d.name, added);
        }
      } else if (ts.isFunctionDeclaration(s) && s.name) {
        added.add(s.name.text);
      } else if (ts.isClassDeclaration(s) && s.name) {
        added.add(s.name.text);
      }
    }
  } else if (ts.isCatchClause(node) && node.variableDeclaration) {
    collectBindingNames(node.variableDeclaration.name, added);
  } else if (ts.isForStatement(node) && node.initializer && ts.isVariableDeclarationList(node.initializer)) {
    for (const d of node.initializer.declarations) {
      collectBindingNames(d.name, added);
    }
  } else if (
    (ts.isForOfStatement(node) || ts.isForInStatement(node)) &&
    ts.isVariableDeclarationList(node.initializer)
  ) {
    for (const d of node.initializer.declarations) {
      collectBindingNames(d.name, added);
    }
  }

  if (added.size === 0) return shadowed;
  const next = new Set(shadowed);
  for (const name of added) next.add(name);
  return next;
}

/**
 * Check if an AST Identifier is in a value-reference position (not a property name,
 * declaration name, label, or type reference).
 */
export function isValueIdentifierReference(id: ts.Identifier): boolean {
  const parent = id.parent;
  if (!parent) return true;

  if (ts.isPropertyAccessExpression(parent) && parent.name === id) return false;
  if (ts.isPropertyAssignment(parent) && parent.name === id) return false;
  if (ts.isMethodDeclaration(parent) && parent.name === id) return false;
  if (ts.isPropertyDeclaration(parent) && parent.name === id) return false;
  if (ts.isGetAccessorDeclaration(parent) && parent.name === id) return false;
  if (ts.isSetAccessorDeclaration(parent) && parent.name === id) return false;
  if (ts.isVariableDeclaration(parent) && parent.name === id) return false;
  if (ts.isParameter(parent) && parent.name === id) return false;
  if (ts.isBindingElement(parent) && (parent.name === id || parent.propertyName === id)) return false;
  if (ts.isFunctionDeclaration(parent) && parent.name === id) return false;
  if (ts.isClassDeclaration(parent) && parent.name === id) return false;
  if (ts.isImportSpecifier(parent) || ts.isImportClause(parent) || ts.isNamespaceImport(parent)) return false;
  if (ts.isExportSpecifier(parent)) return false;
  if (ts.isLabeledStatement(parent) && parent.label === id) return false;
  if (ts.isBreakOrContinueStatement(parent) && parent.label === id) return false;
  if (ts.isTypeReferenceNode(parent) || ts.isTypeParameterDeclaration(parent) || ts.isInterfaceDeclaration(parent) || ts.isTypeAliasDeclaration(parent)) {
    return false;
  }

  return true;
}

/** Return true if a top-level statement has an `export` modifier. */
export function isExportedStatement(stmt: ts.Statement): boolean {
  if (!ts.canHaveModifiers(stmt)) return false;
  const mods = ts.getModifiers(stmt);
  return Boolean(mods?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
}
