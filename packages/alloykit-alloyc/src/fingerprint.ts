/**
 * Post-bundle framework detector combining Source Map V3 provenance (when available)
 * with structural AST fingerprinting (works with ZERO source maps even on minified JS).
 */

import ts from "typescript";
import type { BundleProvenanceIndex } from "./provenance.js";

export interface TopLevelDeclInfo {
  readonly stmt: ts.Statement;
  readonly decl: ts.VariableDeclaration;
  readonly init: ts.Expression;
}

export interface DetectedValibotBinding {
  readonly safeParseFns: Set<string>;
  readonly parseFns: Set<string>;
  readonly isFns: Set<string>;
  readonly namespaces: Set<string>;
}

export interface DetectedTrpcBinding {
  readonly initTRPCNames: Set<string>;
  readonly trpcErrorNames: Set<string>;
  readonly fetchHandlerNames: Set<string>;
  readonly trpcNamespaces: Set<string>;
}

export interface DetectedXStateBinding {
  readonly namespaces: Set<string>;
  readonly byOriginal: Map<string, Set<string>>;
}

export interface BundleFingerprint {
  /** Bundled Hono / HonoBase constructor identifier names (e.g. `Hono3`, `Io`, `ze`). */
  readonly honoClasses: Set<string>;
  /** Bundled `@hono/*-validator` helpers (`zValidator`, `sValidator`, `vValidator`) -> style. */
  readonly honoValidators: Map<string, "standard" | "zod" | "valibot">;
  /** Top-level variable names initialized to candidate Zod/Yup/ArkType schemas. */
  readonly schemaMethodVars: Set<string>;
  /** Candidate Valibot `safeParse` / `parse` / `is` bindings. */
  readonly valibot: DetectedValibotBinding;
  /** Detected `@trpc/server` bindings (`initTRPC`, `TRPCError`, `fetchRequestHandler`). */
  readonly trpc: DetectedTrpcBinding;
  /** Detected `xstate` bindings (`setup`, `createMachine`, `createActor`, `assign`, or CJS namespace). */
  readonly xstate: DetectedXStateBinding;
  /** Index of top-level variable initializers by identifier name. */
  readonly declInits: Map<string, TopLevelDeclInfo>;
}

function addToSetMap(map: Map<string, Set<string>>, key: string, val: string): void {
  let s = map.get(key);
  if (!s) {
    s = new Set();
    map.set(key, s);
  }
  s.add(val);
}

/**
 * Inspect an already-bundled JS AST and detect all bundled AlloyKit-supported
 * framework bindings. Uses `provenance` when available and always runs structural
 * AST fingerprinting so source-map-free minified bundles work identically.
 */
export function fingerprintBundle(
  sf: ts.SourceFile,
  source: string,
  provenance?: BundleProvenanceIndex,
): BundleFingerprint {
  const honoClasses = new Set<string>();
  const honoValidators = new Map<string, "standard" | "zod" | "valibot">();
  const schemaMethodVars = new Set<string>();
  const valibot: DetectedValibotBinding = {
    safeParseFns: new Set(),
    parseFns: new Set(),
    isFns: new Set(),
    namespaces: new Set(),
  };
  const trpc: DetectedTrpcBinding = {
    initTRPCNames: new Set(),
    trpcErrorNames: new Set(),
    fetchHandlerNames: new Set(),
    trpcNamespaces: new Set(),
  };
  const xstate: DetectedXStateBinding = {
    namespaces: new Set(),
    byOriginal: new Map(),
  };

  const declInits = new Map<string, TopLevelDeclInfo>();
  const allDecls = new Map<string, ts.Node>();

  for (const stmt of sf.statements) {
    if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        if (ts.isIdentifier(d.name) && d.initializer) {
          declInits.set(d.name.text, { stmt, decl: d, init: d.initializer });
          allDecls.set(d.name.text, d.initializer);
        }
      }
    } else if ((ts.isClassDeclaration(stmt) || ts.isFunctionDeclaration(stmt)) && stmt.name) {
      allDecls.set(stmt.name.text, stmt);
    }
  }

  // --- 0. Source Map V3 Provenance fast hints (when available) ---
  if (provenance) {
    for (const [name, node] of allDecls) {
      const start = ts.isFunctionDeclaration(node) || ts.isClassDeclaration(node)
        ? (node.name?.getStart(sf) ?? node.getStart(sf))
        : (declInits.get(name)?.decl.name.getStart(sf) ?? node.getStart(sf));
      const loc = provenance.lookupOffset(start);
      if (!loc || loc.pkg === "<user>") continue;
      const orig = loc.name ?? loc.origIdentAtPos;

      if (loc.pkg === "hono" && (orig === "Hono" || orig === "HonoBase")) {
        honoClasses.add(name);
      } else if (loc.pkg === "@hono/zod-validator" && orig === "zValidator") {
        honoValidators.set(name, "zod");
      } else if (loc.pkg === "@hono/standard-validator" && orig === "sValidator") {
        honoValidators.set(name, "standard");
      } else if (loc.pkg === "@hono/valibot-validator" && orig === "vValidator") {
        honoValidators.set(name, "valibot");
      } else if (loc.pkg === "valibot") {
        if (orig === "safeParse") valibot.safeParseFns.add(name);
        else if (orig === "parse") valibot.parseFns.add(name);
        else if (orig === "is") valibot.isFns.add(name);
      } else if (loc.pkg === "@trpc/server") {
        if (orig === "initTRPC") trpc.initTRPCNames.add(name);
        else if (orig === "TRPCError") trpc.trpcErrorNames.add(name);
        else if (orig === "fetchRequestHandler") trpc.fetchHandlerNames.add(name);
      } else if (loc.pkg === "xstate") {
        if (
          orig === "setup" ||
          orig === "createMachine" ||
          orig === "createActor" ||
          orig === "assign" ||
          orig === "and" ||
          orig === "or" ||
          orig === "not" ||
          orig === "stateIn"
        ) {
          addToSetMap(xstate.byOriginal, orig, name);
        }
      }
    }
  }

  // --- 1. HONO structural fingerprinting ---
  if (
    source.includes("SmartRouter") ||
    source.includes("RegExpRouter") ||
    source.includes("TrieRouter") ||
    source.includes("LinearRouter")
  ) {
    const routerNames = new Set<string>();
    const honoBaseNames = new Set<string>();

    for (const [name, node] of allDecls) {
      const text = source.slice(node.getStart(sf), node.getEnd());
      if (
        text.includes('"SmartRouter"') ||
        text.includes("`SmartRouter`") ||
        text.includes("'SmartRouter'")
      ) {
        routerNames.add(name);
      }
      if (text.includes("notFoundHandler") && text.includes("errorHandler") && text.includes("dispatch")) {
        honoBaseNames.add(name);
      }
    }

    for (const [name, node] of allDecls) {
      if (ts.isClassDeclaration(node) || ts.isClassExpression(node)) {
        const text = source.slice(node.getStart(sf), node.getEnd());
        for (const rn of routerNames) {
          if (new RegExp(`new\\s+${rn}\\b`).test(text)) {
            honoClasses.add(name);
            honoBaseNames.add(name);
          }
        }
      }
    }

    // Subclasses extending HonoBase (e.g. `var Hono = class extends HonoBase {}` in Rolldown)
    for (const [name, node] of allDecls) {
      if (ts.isClassDeclaration(node) || ts.isClassExpression(node)) {
        const base = node.heritageClauses?.[0]?.types?.[0]?.expression;
        if (base && ts.isIdentifier(base) && honoBaseNames.has(base.text)) {
          honoClasses.add(name);
        }
      }
    }
  }

  // --- 1b. Hono validator middleware fingerprinting (@hono/zod-validator, @hono/standard-validator, @hono/valibot-validator) ---
  if (source.includes("addValidatedData")) {
    const honoValidatorCoreFns = new Set<string>();
    for (const [name, node] of allDecls) {
      const text = source.slice(node.getStart(sf), node.getEnd());
      if (text.includes(".addValidatedData(") && text.includes("instanceof Response")) {
        honoValidatorCoreFns.add(name);
      }
    }
    if (honoValidatorCoreFns.size > 0) {
      for (const [name, node] of allDecls) {
        if (honoValidators.has(name)) continue;
        const text = source.slice(node.getStart(sf), node.getEnd());
        let callsCore = false;
        for (const coreFn of honoValidatorCoreFns) {
          if (new RegExp(`\\b${coreFn}\\s*\\(`).test(text)) {
            callsCore = true;
            break;
          }
        }
        if (!callsCore) continue;
        if (text.includes("safeParseAsync") || text.includes(".safeParse(")) {
          // Distinguish @hono/valibot-validator (`safeParseAsync(schema, value)`) from @hono/zod-validator (`schema.safeParseAsync(value)`)
          if (/\.\s*safeParse(?:Async)?\s*\(/.test(text)) {
            honoValidators.set(name, "zod");
          } else {
            honoValidators.set(name, "valibot");
          }
        } else if (text.includes("~standard")) {
          honoValidators.set(name, "standard");
        }
      }
    }
  }

  // --- 2. ZOD / YUP / ARKTYPE structural fingerprinting ---
  const hasSchemaMethodLib =
    source.includes("_zod") ||
    source.includes("~standard") ||
    source.includes("safeParse") ||
    source.includes("validateSync") ||
    source.includes("ArkErrors");

  if (hasSchemaMethodLib) {
    // Also detect top-level variables initialized via Zod v4 `z.compile(S, opts?)` / `compile(S, opts?)`
    // (eliminates eager `new Function()` JIT startup compile even when exported with zero local `.parse()` sites!)
    const zodCompileFns = new Set<string>();
    for (const [name, node] of allDecls) {
      const loc = provenance?.lookupOffset(node.getStart(sf));
      if (loc && loc.pkg === "zod" && (loc.name === "compile" || loc.origIdentAtPos === "compile")) {
        zodCompileFns.add(name);
        continue;
      }
      const text = source.slice(node.getStart(sf), node.getEnd());
      if (text.includes("._zod.bag.validator") && text.includes(".strict")) {
        zodCompileFns.add(name);
      }
    }
    for (const [name, info] of declInits) {
      let init = info.init;
      while (ts.isParenthesizedExpression(init)) init = init.expression;
      if (ts.isCallExpression(init) && (init.arguments.length === 1 || init.arguments.length === 2)) {
        const isDirectCompile = ts.isIdentifier(init.expression) && zodCompileFns.has(init.expression.text);
        const isMemberCompile =
          ts.isPropertyAccessExpression(init.expression) && init.expression.name.text === "compile";
        if (isDirectCompile || isMemberCompile) {
          const pkg = provenance?.pkgAt(info.decl.name.getStart(sf));
          if (!pkg || pkg === "<user>" || pkg === "<unmapped>") {
            schemaMethodVars.add(name);
          }
        }
      }
    }

    const scanSchemaCalls = (n: ts.Node): void => {
      if (
        ts.isCallExpression(n) &&
        ts.isPropertyAccessExpression(n.expression) &&
        !n.expression.questionDotToken &&
        ts.isIdentifier(n.expression.expression)
      ) {
        const method = n.expression.name.text;
        if (
          method === "safeParse" ||
          method === "safeParseAsync" ||
          method === "parse" ||
          method === "parseAsync" ||
          method === "validateSync" ||
          method === "isValidSync" ||
          method === "allows"
        ) {
          const target = n.expression.expression.text;
          const info = declInits.get(target);
          if (info && ts.isCallExpression(info.init)) {
            // Skip library-internal declarations when provenance knows they belong to a library
            const pkg = provenance?.pkgAt(info.decl.name.getStart(sf));
            if (!pkg || pkg === "<user>" || pkg === "<unmapped>") {
              schemaMethodVars.add(target);
            }
          }
        }
      }
      ts.forEachChild(n, scanSchemaCalls);
    };
    scanSchemaCalls(sf);
  }

  // --- 3. VALIBOT structural fingerprinting ---
  if (source.includes("valibot") && source.includes("~run")) {
    for (const [name, node] of allDecls) {
      const text = source.slice(node.getStart(sf), node.getEnd());
      const callsRun = text.includes('["~run"]') || text.includes("[`~run`]") || text.includes("['~run']");
      if (!callsRun) continue;
      if (text.includes("typed:") && text.includes("issues:") && text.includes("success:")) {
        valibot.safeParseFns.add(name);
      } else if (text.includes("typed:") && text.includes("ValiError")) {
        valibot.parseFns.add(name);
      } else if (text.includes("typed:") && text.includes("!dataset.issues") || (text.includes("typed:") && /return\s+!\w+\.issues/.test(text))) {
        valibot.isFns.add(name);
      }
    }
  }

  // --- 4. tRPC structural fingerprinting ---
  if (source.includes("TRPCError") && (source.includes("isBatchCall") || source.includes(".procedure"))) {
    // Identify TRPCError class
    for (const [name, node] of allDecls) {
      const text = source.slice(node.getStart(sf), node.getEnd());
      if (
        (ts.isClassDeclaration(node) || ts.isClassExpression(node)) &&
        (text.includes('"TRPCError"') || text.includes("`TRPCError`") || text.includes("'TRPCError'")) &&
        text.includes("this.code")
      ) {
        trpc.trpcErrorNames.add(name);
      }
    }
    // Find `const t = initTRPC.create()` or `initTRPC.context().create()` via `.router({... .procedure ...})`
    const routerInstanceNames = new Set<string>();
    const scanTrpc = (n: ts.Node): void => {
      if (
        ts.isCallExpression(n) &&
        ts.isPropertyAccessExpression(n.expression) &&
        n.expression.name.text === "router" &&
        ts.isIdentifier(n.expression.expression) &&
        n.arguments.length === 1 &&
        ts.isObjectLiteralExpression(n.arguments[0]!)
      ) {
        const argText = source.slice(n.arguments[0]!.getStart(sf), n.arguments[0]!.getEnd());
        if (argText.includes(".procedure")) {
          routerInstanceNames.add(n.expression.expression.text);
        }
      }
      // Find `fetchRequestHandler({ endpoint, req, router, ... })`
      if (
        ts.isCallExpression(n) &&
        ts.isIdentifier(n.expression) &&
        n.arguments.length === 1 &&
        ts.isObjectLiteralExpression(n.arguments[0]!)
      ) {
        const keys = new Set<string>();
        for (const p of n.arguments[0]!.properties) {
          if ((ts.isPropertyAssignment(p) || ts.isShorthandPropertyAssignment(p)) && ts.isIdentifier(p.name)) {
            keys.add(p.name.text);
          }
        }
        if (keys.has("endpoint") && keys.has("req") && keys.has("router")) {
          trpc.fetchHandlerNames.add(n.expression.text);
        }
      }
      ts.forEachChild(n, scanTrpc);
    };
    scanTrpc(sf);

    for (const tVar of routerInstanceNames) {
      const info = declInits.get(tVar);
      if (!info) continue;
      // Walk chain `initTRPC.context().create()` -> root identifier is `initTRPC`
      let cur: ts.Expression = info.init;
      while (ts.isCallExpression(cur) || ts.isPropertyAccessExpression(cur)) {
        cur = ts.isCallExpression(cur) ? cur.expression : cur.expression;
      }
      if (ts.isIdentifier(cur)) {
        trpc.initTRPCNames.add(cur.text);
      }
    }
  }

  // --- 5. XSTATE structural fingerprinting ---
  if (source.includes("xstate.init") || source.includes("xstate.stop") || source.includes("createMachine")) {
    const scanXState = (n: ts.Node): void => {
      if (ts.isCallExpression(n)) {
        // Match `(0, ns.setup)(...)`, `ns.setup(...)`, `(0, ns.createActor)(...)`, `ns.createMachine(...)`
        let callee: ts.Expression = n.expression;
        while (ts.isParenthesizedExpression(callee)) callee = callee.expression;
        if (ts.isBinaryExpression(callee) && callee.operatorToken.kind === ts.SyntaxKind.CommaToken) {
          callee = callee.right;
        }
        if (ts.isPropertyAccessExpression(callee) && ts.isIdentifier(callee.expression)) {
          const prop = callee.name.text;
          if (prop === "setup" || prop === "createMachine" || prop === "createActor" || prop === "assign") {
            const ns = callee.expression.text;
            // Ensure ns is a top-level bundled CJS/ESM namespace declaration (not a local variable)
            if (allDecls.has(ns)) {
              xstate.namespaces.add(ns);
            }
          }
        }
      }
      ts.forEachChild(n, scanXState);
    };
    scanXState(sf);
  }

  return {
    honoClasses,
    honoValidators,
    schemaMethodVars,
    valibot,
    trpc,
    xstate,
    declInits,
  };
}
