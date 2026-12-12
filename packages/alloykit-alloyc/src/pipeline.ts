/**
 * End-to-end post-bundle optimizing compiler pipeline for `@alloykit/alloyc`.
 *
 * Accepts an already-bundled JS artifact (unminified or minified, with optional
 * Source Map V3) and runs:
 *   1. Provenance & AST Fingerprinting
 *   2. In-Bundle Framework AOT Compilation (Schema, Hono, tRPC, XState) — zero `node_modules`
 *   3. Reachability-Based Dead Library Erasure + esbuild Tree-Shaking
 *   4. Whole-Program Plain-JS Optimization (`@alloykit/ts`) on the compact remainder
 *   5. Final Minify + Column-Exact Source Map V3 Chaining
 */

import { gzipSync } from "node:zlib";
import ts from "typescript";
import * as esbuild from "esbuild";
import {
  applyTextEdits,
  composeSourceMaps,
  generateSourceMapFromEdits,
  isValueIdentifierReference,
  resolveTargetProfile,
  type AlloyKitTargetInput,
  type OptimizePreset,
  type SourceMapV3,
  type TargetProfile,
  type TextEdit,
} from "@alloykit/core";
import { transformTsSource } from "@alloykit/ts/compiler";
import { BundleProvenanceIndex, shiftSourceMapByEdits } from "./provenance.js";
import { fingerprintBundle } from "./fingerprint.js";
import { compileBundledSchemas } from "./compile-schema.js";
import { compileBundledHono, computeUnfoldHonoEdits } from "./compile-hono.js";
import { compileBundledTrpc } from "./compile-trpc.js";
import { compileBundledXState, computeNormalizeXStateCjsEdits } from "./compile-xstate.js";
import { computeDeadLibraryEraseEdits } from "./erase.js";
import { createEmbeddedRuntimePlugin } from "./runtimes.js";

export interface CompileBundleOptions {
  /** Logical filename for diagnostics and source map attribution (default: `"bundle.js"`). */
  readonly filePath?: string;
  /** Optional input Source Map V3 (parsed object or raw JSON string) from the upstream bundler. */
  readonly sourceMap?: SourceMapV3 | string | null;
  /** Emit a chained output Source Map V3 preserving original `sources` & `sourcesContent` (default: `Boolean(sourceMap)`). */
  readonly emitSourceMap?: boolean;
  /** Enable framework AOT compilation & erasure: Schema, Hono, tRPC, XState (default: `true`). */
  readonly frameworks?: boolean;
  /** Enable whole-program `@alloykit/ts` optimization pass (default: `true`). */
  readonly tsOptimize?: boolean;
  /** Enable deterministic `ts:autoFreeBuffer` reclamation in `@alloykit/ts` (default: `true`). */
  readonly autoFreeBuffers?: boolean;
  /** Minimum buffer byteLength for automatic `transfer(0)` reclamation (default: `4096`). */
  readonly autoFreeMinBytes?: number;
  /** Optimization preset forwarded to `@alloykit/ts` (default: `"balanced"`). */
  readonly optimize?: OptimizePreset;
  /** AIR Target Triple or short alias (e.g. `"cloudflare-workerd-v8"`, `"oven-bun-jsc"`, `"mozilla-firefox-spidermonkey"`, `"generic-es-any"`). */
  readonly target?: AlloyKitTargetInput;
  /** Minify final output with esbuild (default: `true`). */
  readonly minify?: boolean;
  /** JS syntax target for esbuild passes (default: `"es2022"`). */
  readonly esTarget?: string;
}

export interface CompileBundleTimings {
  readonly detectMs: number;
  readonly schemaAotMs: number;
  readonly honoAotMs: number;
  readonly trpcAotMs: number;
  readonly xstateAotMs: number;
  readonly libEraseMs: number;
  readonly treeShakeMs: number;
  readonly tsOptMs: number;
  readonly finalMinifyMs: number;
  readonly totalMs: number;
}

export interface CompileBundleStats {
  readonly inputBytes: number;
  readonly outputBytes: number;
  readonly inputGzipBytes: number;
  readonly outputGzipBytes: number;
  readonly schemasCompiled: number;
  readonly honoAppsCompiled: number;
  readonly trpcRoutersCompiled: number;
  readonly xstateMachinesCompiled: number;
  readonly xstateActorsCompiled: number;
  readonly erasedPackages: ReadonlyArray<string>;
  readonly deletedLibraryStatements: number;
  readonly tsSitesCompiled: number;
}

export interface CompileBundleResult {
  readonly code: string;
  readonly map?: SourceMapV3;
  readonly targetProfile: TargetProfile;
  readonly stats: CompileBundleStats;
  readonly timings: CompileBundleTimings;
}

function applyEditsWithMap(
  code: string,
  edits: ReadonlyArray<TextEdit>,
  _filePath: string,
  currentMap?: SourceMapV3,
): { readonly code: string; readonly map?: SourceMapV3 } {
  if (edits.length === 0) {
    return currentMap ? { code, map: currentMap } : { code };
  }
  const nextCode = applyTextEdits(code, edits);
  if (!currentMap) return { code: nextCode };
  return { code: nextCode, map: shiftSourceMapByEdits(currentMap, code, nextCode, edits) };
}

/**
 * Promote single-declaration, never-reassigned top-level `var` statements to `const`
 * so esbuild-emitted `var CONFIG = {...}` unlocks full `@alloykit/ts` constant folding,
 * dead-branch elimination, object-spread scalarization, and static membership unrolling.
 */
function computePromoteTopLevelVarEdits(sf: ts.SourceFile, source: string): TextEdit[] {
  const declCount = new Map<string, number>();
  const mutated = new Set<string>();
  const firstRefStmtIdx = new Map<string, number>();

  sf.statements.forEach((stmt, stmtIdx) => {
    const walk = (n: ts.Node): void => {
      if (ts.isIdentifier(n)) {
        if (!firstRefStmtIdx.has(n.text)) {
          firstRefStmtIdx.set(n.text, stmtIdx);
        }
      }
      if (ts.isBinaryExpression(n)) {
        const op = n.operatorToken.kind;
        if (
          op >= ts.SyntaxKind.FirstAssignment &&
          op <= ts.SyntaxKind.LastAssignment &&
          ts.isIdentifier(n.left)
        ) {
          mutated.add(n.left.text);
        }
      } else if (
        (ts.isPrefixUnaryExpression(n) || ts.isPostfixUnaryExpression(n)) &&
        (n.operator === ts.SyntaxKind.PlusPlusToken || n.operator === ts.SyntaxKind.MinusMinusToken) &&
        ts.isIdentifier(n.operand)
      ) {
        mutated.add(n.operand.text);
      }
      ts.forEachChild(n, walk);
    };
    walk(stmt);

    if (ts.isVariableStatement(stmt)) {
      for (const d of stmt.declarationList.declarations) {
        if (ts.isIdentifier(d.name)) {
          declCount.set(d.name.text, (declCount.get(d.name.text) ?? 0) + 1);
        }
      }
    }
  });

const FRAMEWORK_VAR_HINT_RE =
  /\b(?:new\s+|initTRPC|createMachine|createActor|setup\s*\(|router\s*\(|procedure|mergeRouters|Hono|zValidator|sValidator|vValidator|z\.|v\.|object\s*\(|strictObject\s*\(|safeParse|parse\s*\(|validate|type\s*\()/;

  const edits: TextEdit[] = [];
  sf.statements.forEach((stmt, stmtIdx) => {
    if (!ts.isVariableStatement(stmt)) return;
    if ((stmt.declarationList.flags & (ts.NodeFlags.Const | ts.NodeFlags.Let)) !== 0) return;
    // Fast skip: on large 2-3 MB bundles, avoid promoting thousands of unrelated library `var`s
    // (which burns source-map shifting time with zero framework-AOT benefit; `@alloykit/ts` handles
    // esbuild `var`-as-`const` natively in Stage 4!).
    const stmtText = source.slice(stmt.getStart(sf), stmt.getEnd());
    if (!FRAMEWORK_VAR_HINT_RE.test(stmtText)) return;
    const decls = stmt.declarationList.declarations;
    const stmtDeclNames = new Map<string, number>();
    for (let di = 0; di < decls.length; di++) {
      const dn = decls[di]!.name;
      if (ts.isIdentifier(dn)) stmtDeclNames.set(dn.text, di);
    }
    const initHasSelfOrForwardRef = (init: ts.Expression, di: number): boolean => {
      let found = false;
      const check = (n: ts.Node): void => {
        if (found) return;
        if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
          const targetIdx = stmtDeclNames.get(n.text);
          if (targetIdx !== undefined && targetIdx >= di) {
            found = true;
            return;
          }
        }
        ts.forEachChild(n, check);
      };
      check(init);
      return found;
    };
    const safe = decls.every(
      (d, di) =>
        ts.isIdentifier(d.name) &&
        d.initializer !== undefined &&
        (declCount.get(d.name.text) ?? 0) === 1 &&
        !mutated.has(d.name.text) &&
        // TDZ guard: never promote a `var` referenced by any earlier statement
        // OR self-referenced / forward-referenced in its own declarator list
        // (e.g. esbuild TS enum IIFE `var A = class {}, B = (e => ...)(B || {});`)!
        (firstRefStmtIdx.get(d.name.text) ?? stmtIdx) >= stmtIdx &&
        !initHasSelfOrForwardRef(d.initializer, di),
    );
    if (safe) {
      const start = stmt.declarationList.getStart(sf);
      if (source.slice(start, start + 3) === "var") {
        edits.push({ start, end: start + 3, replacement: "const" });
      }
    }
  });
  return edits;
}

function roundMs(ms: number): number {
  return Math.round(ms * 10) / 10;
}

/**
 * Compile & optimize an already-bundled JavaScript file through AlloyKit's full
 * post-bundle AOT pipeline with zero `node_modules` required.
 */
export async function compileBundle(
  bundleCode: string,
  options: CompileBundleOptions = {},
): Promise<CompileBundleResult> {
  const tTotal0 = performance.now();
  const filePath = options.filePath ?? "bundle.js";
  const esTarget = options.esTarget ?? "es2022";
  const targetProfile = resolveTargetProfile(options.target);
  const enableFrameworks = options.frameworks !== false;
  const enableTsOpt = options.tsOptimize !== false;
  const enableMinify = options.minify !== false;

  const parsedInputMap: SourceMapV3 | undefined =
    typeof options.sourceMap === "string"
      ? (JSON.parse(options.sourceMap) as SourceMapV3)
      : (options.sourceMap ?? undefined);
  const trackMap = options.emitSourceMap ?? Boolean(parsedInputMap);

  let code = bundleCode.replace(/\n?\/\/# sourceMappingURL=.*$/m, "");
  let currentMap: SourceMapV3 | undefined = parsedInputMap;
  if (trackMap && !currentMap) {
    currentMap = generateSourceMapFromEdits(code, [], filePath);
  }

  let schemasCompiled = 0;
  let honoAppsCompiled = 0;
  let trpcRoutersCompiled = 0;
  let xstateMachinesCompiled = 0;
  let xstateActorsCompiled = 0;
  let deletedLibraryStatements = 0;
  let tsSitesCompiled = 0;
  const erasedPackages = new Set<string>();

  let detectMs = 0;
  let schemaAotMs = 0;
  let honoAotMs = 0;
  let trpcAotMs = 0;
  let xstateAotMs = 0;
  let libEraseMs = 0;
  let treeShakeMs = 0;
  let tsOptMs = 0;
  let finalMinifyMs = 0;

  let needsVirtualRuntimeBundle = false;

  // Reuse parsed SourceFile across stages whenever `code` has not changed (avoids 3-5 redundant
  // multi-MB `ts.createSourceFile` parses on large real-world Worker bundles!).
  let curSf: ts.SourceFile | null = null;
  const getSf = (): ts.SourceFile => {
    if (!curSf) curSf = ts.createSourceFile(filePath, code, ts.ScriptTarget.Latest, true);
    return curSf;
  };
  const applyStageEdits = (edits: ReadonlyArray<TextEdit>): void => {
    const next = applyEditsWithMap(code, edits, filePath, currentMap);
    code = next.code;
    currentMap = next.map;
    curSf = null;
  };

  // --- STAGE 0: Promote unmutated framework-relevant top-level `var` -> `const` ---
  if (enableFrameworks) {
    const prePromEdits = computePromoteTopLevelVarEdits(getSf(), code);
    if (prePromEdits.length > 0) {
      applyStageEdits(prePromEdits);
    }
  }

  // --- STAGE 1 + 2: Framework Detection & AOT Compilation ---
  if (enableFrameworks) {
    const tDetect0 = performance.now();
    const sf0 = getSf();
    const prov0 = currentMap && parsedInputMap ? new BundleProvenanceIndex(code, currentMap) : undefined;
    const fp = fingerprintBundle(sf0, code, prov0);
    detectMs = roundMs(performance.now() - tDetect0);

    // 2a. Schema AOT (Zod, Valibot, ArkType, Yup)
    const tSchema0 = performance.now();
    const schemaRes = await compileBundledSchemas(sf0, code, fp, targetProfile);
    if (schemaRes.edits.length > 0) {
      applyStageEdits(schemaRes.edits);
      schemasCompiled = schemaRes.compiledCount;
      for (const pkg of schemaRes.erasedPackages) erasedPackages.add(pkg);
      needsVirtualRuntimeBundle = true;
    }
    schemaAotMs = roundMs(performance.now() - tSchema0);

    // 2b. Hono AOT
    const tHono0 = performance.now();
    if (fp.honoClasses.size > 0) {
      const unfoldEdits = computeUnfoldHonoEdits(getSf(), code, fp.honoClasses);
      if (unfoldEdits.length > 0) {
        applyStageEdits(unfoldEdits);
      }
      const honoRes = compileBundledHono(getSf(), code, fp.honoClasses, targetProfile, fp.honoValidators);
      if (honoRes.edits.length > 0) {
        applyStageEdits(honoRes.edits);
        honoAppsCompiled = honoRes.compiledApps;
        erasedPackages.add("hono");
        for (const style of fp.honoValidators.values()) {
          if (style === "zod") erasedPackages.add("@hono/zod-validator");
          else if (style === "standard") erasedPackages.add("@hono/standard-validator");
          else if (style === "valibot") erasedPackages.add("@hono/valibot-validator");
        }
        needsVirtualRuntimeBundle = true;
      }
    }
    honoAotMs = roundMs(performance.now() - tHono0);

    // 2c. XState AOT (run before tRPC so compiled machines inside tRPC handlers are lowered cleanly!)
    const tXs0 = performance.now();
    if (fp.xstate.namespaces.size > 0 || fp.xstate.byOriginal.size > 0) {
      const normEdits = computeNormalizeXStateCjsEdits(getSf(), code, fp.xstate.namespaces);
      if (normEdits.length > 0) {
        applyStageEdits(normEdits);
      }
      const xsRes = compileBundledXState(getSf(), code, fp.xstate);
      if (xsRes.edits.length > 0) {
        applyStageEdits(xsRes.edits);
        xstateMachinesCompiled = xsRes.compiledMachines;
        xstateActorsCompiled = xsRes.compiledActors;
        if (xsRes.canEraseLibrary) erasedPackages.add("xstate");
        needsVirtualRuntimeBundle = true;
      }
    }
    xstateAotMs = roundMs(performance.now() - tXs0);

    // 2d. tRPC AOT
    const tTrpc0 = performance.now();
    if (
      fp.trpc.initTRPCNames.size > 0 ||
      fp.trpc.fetchHandlerNames.size > 0 ||
      fp.trpc.trpcNamespaces.size > 0
    ) {
      const trpcRes = compileBundledTrpc(getSf(), code, fp.trpc, targetProfile);
      if (trpcRes.edits.length > 0) {
        applyStageEdits(trpcRes.edits);
        trpcRoutersCompiled = trpcRes.compiledRouters;
        if (trpcRes.canEraseLibrary) erasedPackages.add("@trpc/server");
        needsVirtualRuntimeBundle = true;
      }
    }
    trpcAotMs = roundMs(performance.now() - tTrpc0);
  }

  // --- STAGE 3A: Reachability-Based Dead Library Erasure ---
  const tErase0 = performance.now();
  if (erasedPackages.size > 0) {
    const sfErase = getSf();
    const provCur = currentMap && parsedInputMap ? new BundleProvenanceIndex(code, currentMap) : undefined;
    const eraseRes = computeDeadLibraryEraseEdits(sfErase, code, erasedPackages, provCur);
    if (eraseRes.edits.length > 0) {
      applyStageEdits(eraseRes.edits);
      deletedLibraryStatements = eraseRes.deletedStatements;
    }
  }
  libEraseMs = roundMs(performance.now() - tErase0);

  // --- STAGE 3B: Fast esbuild Tree-Shake + Virtual Runtime Inlining ---
  const tShake0 = performance.now();
  if (needsVirtualRuntimeBundle || deletedLibraryStatements > 0) {
    const shaken = await esbuild.build({
      stdin: { contents: code, loader: "js", sourcefile: filePath },
      bundle: true,
      write: false,
      format: "esm",
      platform: "neutral",
      target: esTarget,
      treeShaking: true,
      minifySyntax: true,
      sourcemap: currentMap ? "external" : false,
      outfile: "alloyc-shaken.mjs",
      plugins: [createEmbeddedRuntimePlugin()],
      logLevel: "silent",
    });
    const outJs = shaken.outputFiles.find((f) => f.path.endsWith(".mjs"));
    if (outJs) {
      code = outJs.text.replace(/\n?\/\/# sourceMappingURL=.*$/m, "");
    }
    const outMap = shaken.outputFiles.find((f) => f.path.endsWith(".map"));
    if (currentMap && outMap) {
      currentMap = composeSourceMaps(currentMap, JSON.parse(outMap.text) as SourceMapV3);
    }
  }
  treeShakeMs = roundMs(performance.now() - tShake0);

  // --- STAGE 4: Whole-Program Plain-JS Optimization (@alloykit/ts) ---
  // (`@alloykit/ts` natively folds single-decl unmutated top-level `var`s + minified multi-decl buffers!)
  const tTs0 = performance.now();
  if (enableTsOpt) {
    const tsRes = await transformTsSource(code, filePath, {
      onUnsupported: "fallback",
      target: targetProfile.triple,
      ...(options.optimize !== undefined ? { optimize: options.optimize } : {}),
      ...(options.autoFreeBuffers !== undefined ? { autoFreeBuffers: options.autoFreeBuffers } : {}),
      ...(options.autoFreeMinBytes !== undefined ? { autoFreeMinBytes: options.autoFreeMinBytes } : {}),
      sourcemap: Boolean(currentMap),
    });
    if (tsRes) {
      code = tsRes.code;
      tsSitesCompiled = tsRes.compiledSites;
      if (currentMap && tsRes.map) {
        currentMap = composeSourceMaps(currentMap, tsRes.map);
      }
    }
  }
  tsOptMs = roundMs(performance.now() - tTs0);

  // --- STAGE 5: Final Minify Pass ---
  const tMin0 = performance.now();
  if (enableMinify) {
    const finalBuild = await esbuild.transform(code, {
      loader: "js",
      minify: true,
      target: esTarget,
      sourcemap: Boolean(currentMap),
      sourcefile: filePath,
    });
    code = finalBuild.code;
    if (currentMap && finalBuild.map) {
      currentMap = composeSourceMaps(currentMap, JSON.parse(finalBuild.map) as SourceMapV3);
    }
  }
  finalMinifyMs = roundMs(performance.now() - tMin0);

  const totalMs = roundMs(performance.now() - tTotal0);

  const stats: CompileBundleStats = {
    inputBytes: Buffer.byteLength(bundleCode, "utf8"),
    outputBytes: Buffer.byteLength(code, "utf8"),
    inputGzipBytes: gzipSync(bundleCode).length,
    outputGzipBytes: gzipSync(code).length,
    schemasCompiled,
    honoAppsCompiled,
    trpcRoutersCompiled,
    xstateMachinesCompiled,
    xstateActorsCompiled,
    erasedPackages: [...erasedPackages].sort(),
    deletedLibraryStatements,
    tsSitesCompiled,
  };

  const timings: CompileBundleTimings = {
    detectMs,
    schemaAotMs,
    honoAotMs,
    trpcAotMs,
    xstateAotMs,
    libEraseMs,
    treeShakeMs,
    tsOptMs,
    finalMinifyMs,
    totalMs,
  };

  return currentMap
    ? { code, map: currentMap, targetProfile, stats, timings }
    : { code, targetProfile, stats, timings };
}
