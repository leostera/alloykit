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

/**
 * Collect free (non-shadowed) top-level value identifier references inside `node`.
 * Lexically tracks function/catch/block parameters and local `var`/`let`/`const`/
 * `function`/`class` bindings so minified local variables (`e`, `r`, `i`, `o`, `t`, `n`)
 * inside user handlers NEVER collide with top-level minified library bindings!
 */
/**
 * Collect value identifier references inside destructuring binding patterns:
 * default initializers (`{ cb = defaultCb }`, `[x = defaultX]`) and computed
 * property keys (`{ [KEY]: v }`).
 */
function collectBindingPatternRefs(
  pat: ts.BindingName,
  out: Set<string>,
  shadowed?: ReadonlySet<string>,
): void {
  if (ts.isIdentifier(pat)) return;
  for (const el of pat.elements) {
    if (ts.isOmittedExpression(el)) continue;
    if (el.propertyName && ts.isComputedPropertyName(el.propertyName)) {
      collectRefs(el.propertyName.expression, out, shadowed);
    }
    if (el.initializer) {
      collectRefs(el.initializer, out, shadowed);
    }
    collectBindingPatternRefs(el.name, out, shadowed);
  }
}

function collectRefs(node: ts.Node, out: Set<string>, shadowed?: ReadonlySet<string>): void {
  if (ts.isIdentifier(node) && isValueIdentifierReference(node)) {
    if (!shadowed?.has(node.text)) out.add(node.text);
    return;
  }
  if (ts.isShorthandPropertyAssignment(node)) {
    if (!shadowed?.has(node.name.text)) out.add(node.name.text);
    return;
  }
  if (ts.isExportDeclaration(node) && node.exportClause && ts.isNamedExports(node.exportClause)) {
    for (const el of node.exportClause.elements) {
      const name = (el.propertyName ?? el.name).text;
      if (!shadowed?.has(name)) out.add(name);
    }
    return;
  }
  if (
    ts.isArrowFunction(node) ||
    ts.isFunctionExpression(node) ||
    ts.isFunctionDeclaration(node) ||
    ts.isMethodDeclaration(node) ||
    ts.isGetAccessorDeclaration(node) ||
    ts.isSetAccessorDeclaration(node) ||
    ts.isConstructorDeclaration(node)
  ) {
    const inner = new Set(shadowed);
    if ((ts.isFunctionExpression(node) || ts.isFunctionDeclaration(node)) && node.name) {
      inner.add(node.name.text);
    }
    for (const p of node.parameters) {
      // Collect default/computed refs in destructured parameter patterns (`{ cb = defaultCb }`)
      // BEFORE adding this parameter's own bindings to `inner` (JS parameter default scoping).
      collectBindingPatternRefs(p.name, out, inner);
      if (p.initializer) collectRefs(p.initializer, out, inner);
      collectBindingNames(p.name, inner);
    }
    if (node.body) collectRefs(node.body, out, inner);
    return;
  }
  if (ts.isCatchClause(node)) {
    const inner = new Set(shadowed);
    if (node.variableDeclaration) {
      collectBindingPatternRefs(node.variableDeclaration.name, out, inner);
      collectBindingNames(node.variableDeclaration.name, inner);
    }
    collectRefs(node.block, out, inner);
    return;
  }
  if (ts.isBlock(node)) {
    const inner = new Set(shadowed);
    for (const st of node.statements) {
      if (ts.isVariableStatement(st)) {
        for (const d of st.declarationList.declarations) collectBindingNames(d.name, inner);
      } else if ((ts.isFunctionDeclaration(st) || ts.isClassDeclaration(st)) && st.name) {
        inner.add(st.name.text);
      }
    }
    for (const st of node.statements) collectRefs(st, out, inner);
    return;
  }
  if (ts.isForStatement(node) || ts.isForOfStatement(node) || ts.isForInStatement(node)) {
    const inner = new Set(shadowed);
    if (node.initializer && ts.isVariableDeclarationList(node.initializer)) {
      for (const d of node.initializer.declarations) collectBindingNames(d.name, inner);
    }
    ts.forEachChild(node, (c) => collectRefs(c, out, inner));
    return;
  }
  ts.forEachChild(node, (c) => collectRefs(c, out, shadowed));
}

/**
 * Identify top-level expression statements that are library initialization boilerplate ONLY
 * for packages explicitly in erasedPkgs. Never drops initializers of unrelated or
 * partially-surviving packages (e.g. Zod v4's globalConfig / localeError setup!).
 */
function isErasedPackageInitExpr(text: string, erasedPkgs: ReadonlySet<string>): boolean {
  const t = text.trim();
  if (
    erasedPkgs.has("zod") &&
    (t.includes("__zod_globalConfig") ||
      t.includes("__zod_globalRegistry") ||
      t.includes("ZodFirstPartyTypeKind"))
  ) {
    return true;
  }
  if (erasedPkgs.has("hono") && t.includes("SmartRouter")) return true;
  if (erasedPkgs.has("xstate") && t.includes("xstate.init")) return true;
  return false;
}

function collectExportHelperNames(sf: ts.SourceFile, source: string): Set<string> {
  const helpers = new Set<string>(["__export"]);
  for (const stmt of sf.statements) {
    if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        if (ts.isIdentifier(d.name) && d.initializer) {
          const t = source.slice(d.initializer.getStart(sf), d.initializer.getEnd());
          if (t.includes("enumerable") && t.includes("get:") && (t.includes("for(") || t.includes("for ("))) {
            helpers.add(d.name.text);
          }
        }
      }
    } else if (ts.isFunctionDeclaration(stmt) && stmt.name) {
      const t = source.slice(stmt.getStart(sf), stmt.getEnd());
      if (t.includes("enumerable") && t.includes("get:") && (t.includes("for(") || t.includes("for ("))) {
        helpers.add(stmt.name.text);
      }
    }
  }
  return helpers;
}

/**
 * Extract the target namespace identifier `ns` from bundler export helpers
 * (`__export(ns, { ... })` or minified `be(ns, { ... })`) or namespace guard
 * statements (`Ns || (Ns = {});` / `Ns ?? (Ns = {});`).
 */
function extractNsInitTarget(
  stmt: ts.Statement,
  source: string,
  sf: ts.SourceFile,
  exportHelpers: ReadonlySet<string>,
): string | null {
  if (!ts.isExpressionStatement(stmt)) return null;
  const expr = stmt.expression;
  if (
    ts.isCallExpression(expr) &&
    ts.isIdentifier(expr.expression) &&
    exportHelpers.has(expr.expression.text) &&
    expr.arguments.length >= 2 &&
    ts.isIdentifier(expr.arguments[0]!)
  ) {
    return expr.arguments[0]!.text;
  }
  const t = source.slice(stmt.getStart(sf), stmt.getEnd()).trim();
  const m = /^([A-Za-z_$][\w$]*)\s*(?:\|\||\?\?)\s*\(\s*\1\s*=\s*\{\}\s*\);?$/.exec(t);
  if (m) return m[1]!;
  return null;
}

function isGenericBundlerInitExpr(text: string): boolean {
  const t = text.trim();
  if (t.includes("__export(") || t.includes("Object.defineProperty(exports")) return true;
  if (/^init_[A-Za-z0-9_$]+\(\);?$/.test(t)) return true;
  return false;
}

/**
 * Conservative purity check for top-level library declarations.
 * Allows erasing unreachable pure declarations & mutual cycles (e.g. `HonoRequest <-> parseBody`
 * + `GET_MATCH_RESULT = Symbol()`) even when another export from the same package (like
 * `HTTPException`, `createMiddleware`, or `every`) legitimately survives in user code, while
 * preserving any side-effecting library init calls (like `var _e = config(en())` in Zod).
 */
function isPureClassLike(node: ts.ClassLikeDeclaration): boolean {
  if (node.heritageClauses) {
    for (const hc of node.heritageClauses) {
      for (const t of hc.types) {
        if (!ts.isIdentifier(t.expression)) return false;
      }
    }
  }
  for (const m of node.members) {
    if (ts.isClassStaticBlockDeclaration(m)) return false;
    if (m.name && ts.isComputedPropertyName(m.name) && !isPureInitializerExpr(m.name.expression)) {
      return false;
    }
    if (
      ts.isPropertyDeclaration(m) &&
      ts.getModifiers(m)?.some((mod) => mod.kind === ts.SyntaxKind.StaticKeyword) &&
      m.initializer &&
      !isPureInitializerExpr(m.initializer)
    ) {
      return false;
    }
  }
  return true;
}

function isPureInitializerExpr(expr: ts.Expression): boolean {
  let e = expr;
  while (ts.isParenthesizedExpression(e)) e = e.expression;
  if (
    ts.isArrowFunction(e) ||
    ts.isFunctionExpression(e) ||
    ts.isStringLiteral(e) ||
    ts.isNumericLiteral(e) ||
    ts.isNoSubstitutionTemplateLiteral(e) ||
    ts.isRegularExpressionLiteral(e) ||
    ts.isBigIntLiteral(e) ||
    e.kind === ts.SyntaxKind.TrueKeyword ||
    e.kind === ts.SyntaxKind.FalseKeyword ||
    e.kind === ts.SyntaxKind.NullKeyword
  ) {
    return true;
  }
  if (ts.isIdentifier(e)) return true;
  if (ts.isClassExpression(e)) return isPureClassLike(e);
  if (ts.isVoidExpression(e)) return isPureInitializerExpr(e.expression);
  if (ts.isPrefixUnaryExpression(e)) return isPureInitializerExpr(e.operand);
  if (ts.isArrayLiteralExpression(e)) {
    return e.elements.every((el) => (ts.isOmittedExpression(el) ? true : !ts.isSpreadElement(el) && isPureInitializerExpr(el)));
  }
  if (ts.isObjectLiteralExpression(e)) {
    return e.properties.every((p) => {
      if (ts.isPropertyAssignment(p)) {
        const keyPure = !ts.isComputedPropertyName(p.name) || isPureInitializerExpr(p.name.expression);
        return keyPure && isPureInitializerExpr(p.initializer);
      }
      return ts.isShorthandPropertyAssignment(p) || ts.isMethodDeclaration(p) || ts.isAccessor(p);
    });
  }
  if (ts.isCallExpression(e) && ts.isIdentifier(e.expression) && e.expression.text === "Symbol") {
    return e.arguments.every((a) => isPureInitializerExpr(a));
  }
  if (
    ts.isCallExpression(e) &&
    ts.isPropertyAccessExpression(e.expression) &&
    ts.isIdentifier(e.expression.expression) &&
    e.expression.expression.text === "Object" &&
    (e.expression.name.text === "create" || e.expression.name.text === "freeze")
  ) {
    return e.arguments.every((a) => isPureInitializerExpr(a));
  }
  if (
    ts.isNewExpression(e) &&
    ts.isIdentifier(e.expression) &&
    (e.expression.text === "Set" || e.expression.text === "Map" || e.expression.text === "RegExp")
  ) {
    return !e.arguments || e.arguments.every((a) => isPureInitializerExpr(a));
  }
  return false;
}

function isPureTopLevelDeclStmt(stmt: ts.Statement): boolean {
  if (ts.isFunctionDeclaration(stmt)) return true;
  if (ts.isClassDeclaration(stmt)) return isPureClassLike(stmt);
  if (ts.isVariableStatement(stmt)) {
    return stmt.declarationList.declarations.every(
      (d) => d.initializer === undefined || isPureInitializerExpr(d.initializer),
    );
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

  const defsByName = new Map<string, number[]>();
  const stmtRefs: Array<Set<string>> = [];
  const liveStmts = new Set<number>();
  const exportHelpers = collectExportHelperNames(sf, source);
  const nsInitStmts = new Map<string, number[]>();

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
    for (const d of decls) {
      let arr = defsByName.get(d);
      if (!arr) {
        arr = [];
        defsByName.set(d, arr);
      }
      arr.push(idx);
    }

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
      const nsTarget = extractNsInitTarget(stmt, source, sf, exportHelpers);
      if (nsTarget !== null) {
        let arr = nsInitStmts.get(nsTarget);
        if (!arr) {
          arr = [];
          nsInitStmts.set(nsTarget, arr);
        }
        arr.push(idx);
      }
      if (provenance) {
        const pkg = provenance.pkgAt(stmt.getStart(sf));
        // Statements belonging to a concrete NON-erased package (e.g. "zod" when only "hono" is erased,
        // or "<user>") ALWAYS stay live roots! Bundler-synthesized "<unmapped>" init helpers
        // (`__export(ns, ...)`, `be(ns, ...)`, `init_*()`) are skipped as roots so fully-erased packages
        // die to 0 B, and revived via fixed-point below if `ns` or any package they touch survives.
        if (
          !erasedPkgs.has(pkg) &&
          !(pkg === "<unmapped>" && (nsTarget !== null || isGenericBundlerInitExpr(text)))
        ) {
          liveStmts.add(idx);
        }
      } else if (
        nsTarget === null &&
        !isErasedPackageInitExpr(text, erasedPkgs) &&
        !isGenericBundlerInitExpr(text)
      ) {
        liveStmts.add(idx);
      }
    } else if (
      !ts.isVariableStatement(stmt) &&
      !ts.isFunctionDeclaration(stmt) &&
      !ts.isClassDeclaration(stmt) &&
      !ts.isEmptyStatement(stmt)
    ) {
      // Side-effecting top-level control-flow statements (`if`, `for`, `for..of`, `for..in`,
      // `while`, `try`, `switch`, `block`, etc.) are ALWAYS live roots unless provenance maps
      // them to an erased package!
      if (!provenance || !erasedPkgs.has(provenance.pkgAt(stmt.getStart(sf)))) {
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
        const defIndices = defsByName.get(r);
        if (defIndices) {
          for (const defIdx of defIndices) {
            if (!liveStmts.has(defIdx)) {
              liveStmts.add(defIdx);
              queue.push(defIdx);
            }
          }
        }
      }
    }
  };
  const reviveSurvivingNsInits = (): void => {
    if (nsInitStmts.size === 0) return;
    while (true) {
      const extra: number[] = [];
      for (const [ns, initIndices] of nsInitStmts) {
        const defIndices = defsByName.get(ns);
        if (defIndices && defIndices.some((di) => liveStmts.has(di))) {
          for (const ii of initIndices) {
            if (!liveStmts.has(ii)) {
              liveStmts.add(ii);
              extra.push(ii);
            }
          }
        }
      }
      if (extra.length === 0) break;
      runBfs(extra);
    }
  };
  runBfs(liveStmts);
  reviveSurvivingNsInits();

  // Partial-erasure safety guard: if ANY live statement belonging to a non-erased package (or `<user>`
  // code / `export`) still transitively references a binding defined inside an `erasedPkgs` package
  // (e.g. a surviving dynamic `z.enum(...)` or uncompiled schema!), that package is ONLY partially
  // erased! Keep all side-effecting init statements of that surviving package so runtime setup
  // (like Zod v4's `globalConfig` / `localeError`) never breaks!
  const survivingPkgs = new Set<string>();
  const isBundlerRuntimeHelper = (name: string): boolean =>
    name.startsWith("__") &&
    (name === "__defProp" ||
      name === "__export" ||
      name === "__esm" ||
      name === "__commonJS" ||
      name === "__toESM" ||
      name === "__toCommonJS" ||
      name === "__copyProps" ||
      name === "__reExport" ||
      name === "__require" ||
      name === "__getOwnPropNames" ||
      name === "__getOwnPropDesc" ||
      name === "__getProtoOf" ||
      name === "__hasOwnProp");

  if (provenance) {
    // A package in `erasedPkgs` truly survives iff a live statement OUTSIDE `erasedPkgs`
    // reaches a non-helper binding defined inside that package! For merged minified multi-declarator
    // `var` statements, check only the LIVE declarators (avoiding dead schema bindings merged into
    // the same `var` statement as live user exports!).
    const pkgOfStmt = sf.statements.map((s) => provenance.pkgAt(s.getStart(sf)));
    const liveRefCounts = new Map<string, number>();
    for (const lIdx of liveStmts) {
      for (const r of stmtRefs[lIdx]!) liveRefCounts.set(r, (liveRefCounts.get(r) ?? 0) + 1);
    }
    for (const lIdx of liveStmts) {
      const stmt = sf.statements[lIdx]!;
      const p = pkgOfStmt[lIdx]!;
      if (erasedPkgs.has(p)) continue;
      const activeRefs: Iterable<string> =
        ts.isVariableStatement(stmt) && stmt.declarationList.declarations.length > 1
          ? (() => {
              const rs = new Set<string>();
              const ownRefs = stmtRefs[lIdx]!;
              for (const d of stmt.declarationList.declarations) {
                const ns = new Set<string>();
                collectBindingNames(d.name, ns);
                const extUsed = [...ns].some((n) => (liveRefCounts.get(n) ?? 0) > (ownRefs.has(n) ? 1 : 0));
                if (extUsed && d.initializer) collectRefs(d.initializer, rs);
              }
              return rs;
            })()
          : stmtRefs[lIdx]!;
      for (const r of activeRefs) {
        if (isBundlerRuntimeHelper(r)) continue;
        const defIndices = defsByName.get(r);
        if (defIndices) {
          for (const dIdx of defIndices) {
            const dp = pkgOfStmt[dIdx]!;
            if (erasedPkgs.has(dp)) survivingPkgs.add(dp);
          }
        }
      }
    }
    if (survivingPkgs.size > 0) {
      const reviveRoots: number[] = [];
      sf.statements.forEach((stmt, idx) => {
        if (liveStmts.has(idx) || !ts.isExpressionStatement(stmt)) return;
        if (survivingPkgs.has(pkgOfStmt[idx]!)) {
          liveStmts.add(idx);
          reviveRoots.push(idx);
        }
      });
      if (reviveRoots.length > 0) runBfs(reviveRoots);
    }
    // Revive bundler-synthesized `<unmapped>` `__export(ns, ...)` / `init_*()` statements that
    // initialize a surviving or non-erased package (e.g. Zod when only Hono is erased!).
    const unmappedRevive: number[] = [];
    sf.statements.forEach((stmt, idx) => {
      if (liveStmts.has(idx) || !ts.isExpressionStatement(stmt)) return;
      if (pkgOfStmt[idx] !== "<unmapped>") return;
      const touchesKeptPkg = [...stmtRefs[idx]!].some((r) => {
        if (isBundlerRuntimeHelper(r)) return false;
        const defIndices = defsByName.get(r);
        if (!defIndices) return false;
        return defIndices.some((dIdx) => {
          const dp = pkgOfStmt[dIdx]!;
          return survivingPkgs.has(dp) || (!erasedPkgs.has(dp) && dp !== "<unmapped>");
        });
      });
      if (touchesKeptPkg) {
        liveStmts.add(idx);
        unmappedRevive.push(idx);
      }
    });
    if (unmappedRevive.length > 0) runBfs(unmappedRevive);
    reviveSurvivingNsInits();
  } else {
    const textHasZod = (t: string): boolean =>
      t.includes("__zod_globalConfig") || t.includes("._zod") || t.includes("localeError");
    // Per-declarator reachability from true roots (exports + kept expression statements) so
    // dead schema declarators merged into a minified `var` statement never falsely revive Zod,
    // while any truly surviving `z.enum(...)` / dynamic schema DOES revive Zod's init statements!
    const liveHasZod = (() => {
      const declByName = new Map<string, { readonly refs: Set<string>; readonly text: string }>();
      sf.statements.forEach((stmt, idx) => {
        if (ts.isVariableStatement(stmt)) {
          for (const d of stmt.declarationList.declarations) {
            const ns = new Set<string>();
            collectBindingNames(d.name, ns);
            const rs = new Set<string>();
            if (d.initializer) collectRefs(d.initializer, rs);
            const txt = source.slice(d.getStart(sf), d.getEnd());
            for (const n of ns) declByName.set(n, { refs: rs, text: txt });
          }
        } else if ((ts.isFunctionDeclaration(stmt) || ts.isClassDeclaration(stmt)) && stmt.name) {
          declByName.set(stmt.name.text, {
            refs: stmtRefs[idx]!,
            text: source.slice(stmt.getStart(sf), stmt.getEnd()),
          });
        }
      });
      const reached = new Set<string>();
      const q: string[] = [];
      const enqueue = (n: string) => {
        if (!reached.has(n)) {
          reached.add(n);
          q.push(n);
        }
      };
      sf.statements.forEach((stmt, idx) => {
        if (!liveStmts.has(idx)) return;
        if (
          ts.isExportDeclaration(stmt) ||
          ts.isExportAssignment(stmt) ||
          ts.isExpressionStatement(stmt) ||
          (!ts.isVariableStatement(stmt) &&
            !ts.isFunctionDeclaration(stmt) &&
            !ts.isClassDeclaration(stmt)) ||
          (ts.canHaveModifiers(stmt) && ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword))
        ) {
          for (const r of stmtRefs[idx]!) enqueue(r);
        }
      });
      while (q.length > 0) {
        const name = q.pop()!;
        const entry = declByName.get(name);
        if (!entry) continue;
        if (textHasZod(entry.text)) return true;
        for (const r of entry.refs) enqueue(r);
      }
      return false;
    })();
    if (liveHasZod) {
      survivingPkgs.add("zod");
      const reviveRoots: number[] = [];
      sf.statements.forEach((stmt, idx) => {
        if (liveStmts.has(idx) || !ts.isExpressionStatement(stmt)) return;
        const t = source.slice(stmt.getStart(sf), stmt.getEnd());
        if (t.includes("__zod_globalConfig") || t.includes("localeError") || isGenericBundlerInitExpr(t)) {
          liveStmts.add(idx);
          reviveRoots.push(idx);
        }
      });
      if (reviveRoots.length > 0) runBfs(reviveRoots);
    }
  }

  // Determine which unreachable statements are actually safe to delete.
  // Any unreachable `<user>` variable declaration whose initializer references an erased
  // package (e.g., dead `const TaskInput = object(...)`, `const t = initTRPC.create()`,
  // `const appRouter = t.router(...)`) is a dead framework artifact and must be deleted
  // along with the erased package. Any OTHER unreachable `<user>` statement that we decide
  // to keep MUST be added to `liveStmts` and re-traced so we NEVER delete a symbol
  // referenced by a kept statement (zero ReferenceError invariant!).
  const stmtBelongsToErasedPkg = (idx: number): boolean => {
    const stmt = sf.statements[idx]!;
    if (!provenance) {
      return survivingPkgs.size === 0 || isPureTopLevelDeclStmt(stmt);
    }
    const pkg = provenance.pkgAt(stmt.getStart(sf));
    if (survivingPkgs.has(pkg)) {
      // Even when another export from `pkg` survives (e.g. Hono's `HTTPException` / `createMiddleware`),
      // unreachable pure declarations & dead mutual cycles (`HonoRequest <-> parseBody`) are 100% safe to erase!
      return erasedPkgs.has(pkg) && isPureTopLevelDeclStmt(stmt);
    }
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
        const defIndices = defsByName.get(r);
        return defIndices !== undefined && defIndices.some((dIdx) => stmtBelongsToErasedPkg(dIdx));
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
      reviveSurvivingNsInits();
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
      // Per-declarator soundness: keep any declarator that is needed externally OR belongs to a
      // non-erased / surviving package (so side-effecting init declarators like `var _e = config(en())`
      // inside surviving packages are NEVER dropped, while dead declarators from fully-erased
      // packages inside a merged minified `var` statement ARE pruned!).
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
          const declPkg = provenance ? provenance.pkgAt(d.getStart(sf)) : null;
          const declIsPure = d.initializer === undefined || isPureInitializerExpr(d.initializer);
          const declRefsErased = [...localRefs[di]!].some((r) => {
            const defIndices = defsByName.get(r);
            return defIndices !== undefined && defIndices.some((dIdx) => stmtBelongsToErasedPkg(dIdx));
          });
          const mustKeepPkg =
            declPkg !== null
              ? (survivingPkgs.has(declPkg) && !declIsPure) ||
                (!erasedPkgs.has(declPkg) && declPkg !== "<user>" && declPkg !== "<unmapped>") ||
                (declPkg === "<user>" && !declIsPure && !declRefsErased)
              : survivingPkgs.size > 0 && !declIsPure;
          if (neededExternally || mustKeepPkg) {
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
