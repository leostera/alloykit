/**
 * Reachability-based dead library eraser for post-bundle JS.
 *
 * When a bundler inlines a third-party library, `package.json`'s `"sideEffects": false`
 * metadata is lost and top-level library initializers (`$constructor(...)`, `__export(ns, ...)`,
 * `globalThis.__zod_globalConfig ??= {}`, CJS module wrappers) prevent standard tree-shakers
 * from deleting the library even after AlloyKit has AOT-compiled all user call sites.
 *
 * This pass computes O(V + E) backwards reachability from `export` roots + non-erased side
 * effects, deleting unreachable statements (and dead declarators inside minified multi-var
 * statements!) belonging to erased packages.
 */

import ts from "typescript";
import {
  collectBindingNames,
  isValueIdentifierReference,
  type TextEdit,
} from "@alloykit/core";
import type { BundleProvenanceIndex } from "./provenance.js";

function collectRefs(node: ts.Node, out: Set<string>): void {
  if (ts.isIdentifier(node) && isValueIdentifierReference(node)) {
    out.add(node.text);
    return;
  }
  if (ts.isShorthandPropertyAssignment(node)) {
    out.add(node.name.text);
    return;
  }
  if (ts.isExportDeclaration(node) && node.exportClause && ts.isNamedExports(node.exportClause)) {
    for (const el of node.exportClause.elements) {
      out.add((el.propertyName ?? el.name).text);
    }
    return;
  }
  ts.forEachChild(node, (c) => collectRefs(c, out));
}

function isKnownLibraryInitExpr(text: string): boolean {
  const t = text.trim();
  if (
    t.includes("__zod_globalConfig") ||
    t.includes("__export") ||
    t.includes("defineProperty") ||
    t.includes("SmartRouter") ||
    t.includes("xstate.init")
  ) {
    return true;
  }
  // esbuild/rolldown minified `__export(ns, { a: () => b, ... })`
  if (/^[A-Za-z_$][\w$]*\(\s*[A-Za-z_$][\w$]*\s*,\s*\{[\s\S]*=>/.test(t)) {
    return true;
  }
  // esbuild `__esm` / `__commonJS` bare init thunk call `init_foo()`
  if (/^init_[A-Za-z0-9_$]+\(\);?$/.test(t)) {
    return true;
  }
  return false;
}

export interface EraseLibraryResult {
  readonly edits: TextEdit[];
  readonly deletedStatements: number;
}

/**
 * Compute non-overlapping `TextEdit[]` deleting unreachable top-level library
 * statements (and dead declarators inside live multi-declarator `var` statements).
 */
export function computeDeadLibraryEraseEdits(
  sf: ts.SourceFile,
  source: string,
  erasedPkgs: ReadonlySet<string>,
  provenance?: BundleProvenanceIndex,
): EraseLibraryResult {
  if (erasedPkgs.size === 0) {
    return { edits: [], deletedStatements: 0 };
  }

  const defsByName = new Map<string, number>();
  const stmtRefs: Array<Set<string>> = [];
  const liveStmts = new Set<number>();

  sf.statements.forEach((stmt, idx) => {
    const decls = new Set<string>();
    const refs = new Set<string>();
    if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        collectBindingNames(d.name, decls);
      }
    } else if ((ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) && stmt.name) {
      decls.add(stmt.name.text);
    }
    collectRefs(stmt, refs);
    stmtRefs.push(refs);
    for (const d of decls) defsByName.set(d, idx);

    // Roots: exports, imports, and side-effecting statements outside erased packages
    if (
      ts.isExportDeclaration(stmt) ||
      ts.isExportAssignment(stmt) ||
      ts.isImportDeclaration(stmt)
    ) {
      liveStmts.add(idx);
    } else if (
      ts.canHaveModifiers(stmt) &&
      ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword)
    ) {
      liveStmts.add(idx);
    } else if (ts.isExpressionStatement(stmt)) {
      const text = source.slice(stmt.getStart(sf), stmt.getEnd());
      if (provenance) {
        const pkg = provenance.pkgAt(stmt.getStart(sf));
        if (!erasedPkgs.has(pkg) && !isKnownLibraryInitExpr(text)) {
          liveStmts.add(idx);
        }
      } else if (!isKnownLibraryInitExpr(text)) {
        liveStmts.add(idx);
      }
    }
  });

  // Backwards BFS from live roots (O(V + E))
  const runBfs = (roots: Iterable<number>): void => {
    const queue = [...roots];
    while (queue.length > 0) {
      const idx = queue.pop()!;
      for (const r of stmtRefs[idx]!) {
        const defIdx = defsByName.get(r);
        if (defIdx !== undefined && !liveStmts.has(defIdx)) {
          liveStmts.add(defIdx);
          queue.push(defIdx);
        }
      }
    }
  };
  runBfs(liveStmts);

  // Determine which unreachable statements are actually safe to delete.
  // Any unreachable `<user>` variable declaration whose initializer references an erased
  // package (e.g., dead `const TaskInput = object(...)`, `const t = initTRPC.create()`,
  // `const appRouter = t.router(...)`) is a dead framework artifact and must be deleted
  // along with the erased package. Any OTHER unreachable `<user>` statement that we decide
  // to keep MUST be added to `liveStmts` and re-traced so we NEVER delete a symbol
  // referenced by a kept statement (zero ReferenceError invariant!).
  const stmtBelongsToErasedPkg = (idx: number): boolean => {
    if (!provenance) return true;
    const pkg = provenance.pkgAt(sf.statements[idx]!.getStart(sf));
    return erasedPkgs.has(pkg) || pkg === "<unmapped>";
  };

  if (provenance) {
    const keptExtraRoots: number[] = [];
    sf.statements.forEach((stmt, idx) => {
      if (liveStmts.has(idx)) return;
      if (stmtBelongsToErasedPkg(idx)) return;

      // Unreachable `<user>` statement: safe to delete if it is a variable/fn/class decl
      // whose references touch an erased package (dead schema/router/machine binding) or has
      // no side-effecting calls outside erased packages.
      const refsErasedPkg = [...stmtRefs[idx]!].some((r) => {
        const dIdx = defsByName.get(r);
        return dIdx !== undefined && stmtBelongsToErasedPkg(dIdx);
      });
      if (
        (ts.isVariableStatement(stmt) || ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) &&
        refsErasedPkg
      ) {
        return; // Safe to delete dead framework-derived declaration!
      }

      // Otherwise keep this `<user>` statement AND everything it transitively references!
      liveStmts.add(idx);
      keptExtraRoots.push(idx);
    });
    if (keptExtraRoots.length > 0) {
      runBfs(keptExtraRoots);
    }
  }

  // Precompute external refs across all live statements for multi-declarator `var` pruning
  const globalLiveRefCount = new Map<string, number>();
  for (const lIdx of liveStmts) {
    for (const r of stmtRefs[lIdx]!) {
      globalLiveRefCount.set(r, (globalLiveRefCount.get(r) ?? 0) + 1);
    }
  }

  const edits: TextEdit[] = [];
  let deletedStatements = 0;

  sf.statements.forEach((stmt, idx) => {
    if (liveStmts.has(idx)) {
      // Prune dead library declarators inside a live minified multi-declarator `var a=..., b=...;`
      if (ts.isVariableStatement(stmt) && stmt.declarationList.declarations.length > 1) {
        const decls = stmt.declarationList.declarations;
        const localDefs = new Map<string, number>();
        const localRefs: Array<Set<string>> = [];
        const stmtOwnRefs = stmtRefs[idx]!;

        decls.forEach((d, di) => {
          const ns = new Set<string>();
          collectBindingNames(d.name, ns);
          for (const n of ns) localDefs.set(n, di);
          const rs = new Set<string>();
          if (d.initializer) collectRefs(d.initializer, rs);
          localRefs.push(rs);
        });

        const keep = new Set<number>();
        const lq: number[] = [];
        decls.forEach((d, di) => {
          const ns = new Set<string>();
          collectBindingNames(d.name, ns);
          const neededExternally = [...ns].some((n) => {
            const total = globalLiveRefCount.get(n) ?? 0;
            const self = stmtOwnRefs.has(n) ? 1 : 0;
            return total > self;
          });
          if (neededExternally) {
            keep.add(di);
            lq.push(di);
          }
        });

        while (lq.length > 0) {
          const di = lq.pop()!;
          for (const r of localRefs[di]!) {
            const target = localDefs.get(r);
            if (target !== undefined && !keep.has(target)) {
              keep.add(target);
              lq.push(target);
            }
          }
        }

        if (keep.size > 0 && keep.size < decls.length) {
          const flags = stmt.declarationList.flags;
          const kw = (flags & ts.NodeFlags.Const)
            ? "const"
            : (flags & ts.NodeFlags.Let)
              ? "let"
              : "var";
          const keptText = decls
            .filter((_, di) => keep.has(di))
            .map((d) => source.slice(d.getStart(sf), d.getEnd()))
            .join(",");
          edits.push({
            start: stmt.getStart(sf),
            end: stmt.getEnd(),
            replacement: `${kw} ${keptText};`,
          });
          deletedStatements += decls.length - keep.size;
        }
      }
      return;
    }

    // Completely unreachable statement (already filtered by provenance & ref-safety invariant!)
    edits.push({ start: stmt.getStart(sf), end: stmt.getEnd(), replacement: "" });
    deletedStatements++;
  });

  return { edits, deletedStatements };
}
