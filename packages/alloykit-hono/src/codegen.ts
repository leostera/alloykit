/**
 * Pure JavaScript code generator for @alloykit/hono.
 * Compiles HonoAppIR into a flat, zero-eval, zero-router Worker fetch function.
 * Zero dependency on TypeScript, Hono, or any bundler.
 */

import { GENERIC_ES_ANY, type TargetProfile } from "@alloykit/core";
import type { CompiledHandlerIR, HonoAppIR, HttpMethod, ParsedPath, RouteEntryIR } from "./ir.js";

export interface HonoRuntimeRefs {
  readonly path: string;
  readonly dec: string;
  readonly query: string;
  readonly text: string;
  readonly json: string;
  readonly html: string;
  readonly body: string;
  readonly redirect: string;
  readonly notFound: string;
  readonly onError: string;
  readonly toError: string;
  readonly head: string;
  readonly HonoCtx: string;
  readonly EMPTY_PARAMS: string;
  readonly makeApp: string;
  readonly validate: string;
}

export interface EmitHonoResult {
  readonly fetchFnDecl: string;
  readonly fetchFnName: string;
  readonly factoryVars: ReadonlyArray<{ readonly varName: string; readonly exprSrc: string; readonly stmtIdx: number }>;
  readonly usedRuntime: ReadonlySet<keyof HonoRuntimeRefs>;
}

function methodMatches(methods: ReadonlyArray<HttpMethod>, target: HttpMethod): boolean {
  return methods.includes("ALL") || methods.includes(target);
}

/** Conservative static overlap check: could a middleware path match a request matching route path? */
function pathsMayOverlap(mwPath: ParsedPath, routePath: ParsedPath): boolean {
  if (mwPath.wildcardPrefix === "") return true;
  if (mwPath.hasWildcard && mwPath.wildcardPrefix !== undefined) {
    if (routePath.isStatic) {
      return routePath.raw === mwPath.wildcardPrefix || routePath.raw.startsWith(`${mwPath.wildcardPrefix}/`);
    }
    return true;
  }
  if (mwPath.isStatic && routePath.isStatic) {
    return mwPath.raw === routePath.raw;
  }
  return true;
}

/** Emit a path-matching condition and parameter-extraction statements for a non-static ParsedPath. */
function emitPathMatcher(
  pattern: ParsedPath,
  pathVar: string,
  decFn: string,
  idxPrefix: string,
): { readonly cond: string; readonly setup: string; readonly paramVars: ReadonlyMap<string, string>; readonly declVar?: string } {
  const paramVars = new Map<string, string>();

  if (pattern.wildcardPrefix === "") {
    return { cond: "true", setup: "", paramVars };
  }

  if (pattern.isStatic) {
    return { cond: `${pathVar} === ${JSON.stringify(pattern.raw)}`, setup: "", paramVars };
  }

  // Static prefix wildcard: "/api/*" matches "/api" and "/api/..."
  if (pattern.hasWildcard && pattern.wildcardPrefix !== undefined) {
    const pfx = pattern.wildcardPrefix;
    const pfxSlash = `${pfx}/`;
    return {
      cond: `(${pathVar} === ${JSON.stringify(pfx)} || ${pathVar}.startsWith(${JSON.stringify(pfxSlash)}))`,
      setup: "",
      paramVars,
    };
  }

  // General segment-by-segment index scanner (zero RegExp unless regex-constrained param!)
  const segs = pattern.segments;
  const setupLines: string[] = [];
  const condParts: string[] = [];

  // Fast check for leading static prefix
  let leadingStatic = "";
  let firstDynIdx = 0;
  while (firstDynIdx < segs.length && segs[firstDynIdx]!.kind === "static") {
    const s = segs[firstDynIdx]!;
    if (s.kind === "static") leadingStatic += `/${s.value}`;
    firstDynIdx++;
  }

  if (leadingStatic.length > 0) {
    condParts.push(`${pathVar}.startsWith(${JSON.stringify(leadingStatic + "/")})`);
  }

  // Exact single trailing param fast-path: "/users/:id" (no regex, no wildcard)
  if (
    leadingStatic.length > 0 &&
    firstDynIdx === segs.length - 1 &&
    segs[firstDynIdx]!.kind === "param"
  ) {
    const seg = segs[firstDynIdx]!;
    if (seg.kind === "param") {
      const startOff = leadingStatic.length + 1;
      const rawVar = `${idxPrefix}_r0`;
      const pVar = `${idxPrefix}_p_${seg.name}`;
      paramVars.set(seg.name, pVar);
      const nextSlashCheck = `${pathVar}.indexOf("/", ${startOff}) === -1 && ${pathVar}.length > ${startOff}`;
      if (seg.regex) {
        const re = `/^(?:${seg.regex})$/`;
        const regexSlashCheck = `${pathVar}.indexOf("/", ${startOff}) === -1 && ${pathVar}.length >= ${startOff}`;
        return {
          cond: `${pathVar}.startsWith(${JSON.stringify(leadingStatic + "/")}) && ${regexSlashCheck} && ${re}.test(${pathVar}.slice(${startOff}))`,
          setup: `const ${pVar} = ${decFn}(${pathVar}.slice(${startOff}));`,
          paramVars,
        };
      }
      return {
        cond: `${pathVar}.startsWith(${JSON.stringify(leadingStatic + "/")}) && ${nextSlashCheck}`,
        setup: `const ${pVar} = ${decFn}(${pathVar}.slice(${startOff}));`,
        paramVars,
      };
    }
  }

  // Multi-segment dynamic path -> single compiled static RegExp literal (zero .split("/"), zero IIFE!)
  let reStr = "^";
  let grp = 1;
  for (let i = 0; i < segs.length; i++) {
    const seg = segs[i]!;
    if (seg.kind === "wildcard") {
      reStr += "(?:\\/.*)?";
      break;
    }
    if (seg.kind === "static") {
      const esc = seg.value.replace(/[.*+?^${}()|[\]\\/]/g, "\\$&");
      reStr += `\\/${esc}`;
    } else {
      const pat = seg.regex ? seg.regex.replace(/\//g, "\\/") : "[^\\/]+";
      reStr += `\\/(${pat})`;
      const pVar = `${idxPrefix}_p_${grp}`;
      if (!paramVars.has(seg.name)) paramVars.set(seg.name, pVar);
      setupLines.push(`const ${pVar} = ${decFn}(${idxPrefix}_m[${grp++}]);`);
    }
  }
  reStr += "$";
  const mVar = `${idxPrefix}_m`;
  return {
    cond: `(${mVar} = /${reStr}/.exec(${pathVar})) !== null`,
    setup: setupLines.join("\n"),
    paramVars,
    declVar: mVar,
  };
}

function methodCondExpr(methods: ReadonlyArray<HttpMethod>, methodVar: string): string {
  if (methods.includes("ALL")) return "true";
  const checks: string[] = [];
  for (const m of methods) {
    if (m === "GET") {
      checks.push(`${methodVar} === "GET" || ${methodVar} === "HEAD"`);
    } else {
      checks.push(`${methodVar} === ${JSON.stringify(m)}`);
    }
  }
  return checks.length === 1 ? checks[0]! : `(${checks.join(" || ")})`;
}

function wrapHeadAndError(
  expr: string,
  isAsync: boolean,
  isHeadCheck: boolean,
  headFn: string,
  errExpr: (e: string) => string,
): string {
  if (!isAsync) {
    const ret = isHeadCheck ? `__ak_isHead ? ${headFn}(${expr}) : (${expr})` : expr;
    return `return ${ret};`;
  }
  const headWrap = isHeadCheck ? `.then((__ak_r) => (__ak_isHead ? ${headFn}(__ak_r) : __ak_r))` : "";
  return `return Promise.resolve(${expr})${headWrap}.catch((__ak_err) => ${errExpr("__ak_err")});`;
}

/**
 * Emit the compiled Worker `fetch` function for a single HonoAppIR.
 */
export function emitHonoFetch(
  app: HonoAppIR,
  fnName: string,
  rt: HonoRuntimeRefs,
  target: TargetProfile = GENERIC_ES_ANY,
): EmitHonoResult {
  const used = new Set<keyof HonoRuntimeRefs>(["path", "makeApp", "head"]);
  const middlewares = app.entries.filter((e) => e.kind === "middleware");
  const routes = app.entries.filter((e) => e.kind === "route");
  // Middleware-free fast path: safe whenever there is ZERO middleware, every route has 1 handler,
  // and no handler takes a `next` parameter (first matched route short-circuits immediately, even with
  // custom app.onError / app.notFound / full _HonoCtx handlers!).
  const hasChainedRoutes = routes.some((r) => r.handlers.length > 1 || r.handlers.some((h) => h.usesNext));
  const hasAnyMiddleware = middlewares.length > 0 || hasChainedRoutes;
  const hasCustomOnError = app.onErrorHandler !== undefined;
  const hasCustomNotFound = app.notFoundHandler !== undefined;

  if (!hasCustomOnError) used.add("onError");
  if (!hasCustomNotFound) used.add("notFound");

  const factoryVars: Array<{ readonly varName: string; readonly exprSrc: string; readonly stmtIdx: number }> = [];
  let fnIdx = 0;
  const hoistFn = (src: string, stmtIdx: number): string => {
    const v = `${fnName}_h${fnIdx++}`;
    factoryVars.push({ varName: v, exprSrc: src, stmtIdx });
    return v;
  };
  let tblIdx = 0;
  // #4: Target-driven O(1) string dispatch: Map.get + dense switch(id) on V8/workerd/generic,
  // Object.create(null) + dense switch(id) on JSC/SpiderMonkey, plain switch(str) below threshold!
  const emitStaticDispatch = (
    keys: ReadonlyArray<string>,
    emitCase: (idx: number, caseIndent: string) => string[],
    baseIndent: string,
    guardPrefix = "",
  ): string[] => {
    const out: string[] = [];
    if (keys.length >= target.stringDispatchThreshold) {
      const tblVar = `${fnName}_rt${tblIdx++}`;
      if (target.stringDispatchMode === "map-int-switch") {
        const pairs = keys.map((k, idx) => `[${JSON.stringify(k)}, ${idx}]`).join(", ");
        factoryVars.push({ varName: tblVar, exprSrc: `new Map([${pairs}])`, stmtIdx: -1 });
        out.push(`${baseIndent}${guardPrefix}switch (${tblVar}.get(__ak_path)) {`);
      } else {
        const props = keys
          .map((k, idx) => `${k === "__proto__" ? '["__proto__"]' : JSON.stringify(k)}: ${idx}`)
          .join(", ");
        factoryVars.push({ varName: tblVar, exprSrc: `Object.assign(Object.create(null), { ${props} })`, stmtIdx: -1 });
        out.push(`${baseIndent}${guardPrefix}switch (${tblVar}[__ak_path]) {`);
      }
      for (let idx = 0; idx < keys.length; idx++) {
        out.push(`${baseIndent}  case ${idx}: {`);
        out.push(...emitCase(idx, `${baseIndent}    `));
        out.push(`${baseIndent}  }`);
      }
      out.push(`${baseIndent}}`);
      return out;
    }
    out.push(`${baseIndent}${guardPrefix}switch (__ak_path) {`);
    for (let idx = 0; idx < keys.length; idx++) {
      out.push(`${baseIndent}  case ${JSON.stringify(keys[idx]!)}: {`);
      out.push(...emitCase(idx, `${baseIndent}    `));
      out.push(`${baseIndent}  }`);
    }
    out.push(`${baseIndent}}`);
    return out;
  };

  const hoistedOnError = app.onErrorHandler ? hoistFn(app.onErrorHandler.rawFnSource, app.onErrorHandler.stmtIdx ?? -1) : undefined;
  const hoistedNotFound = app.notFoundHandler ? hoistFn(app.notFoundHandler.rawFnSource, app.notFoundHandler.stmtIdx ?? -1) : undefined;

  const errorCall = (errVar: string): string => {
    if (hasCustomOnError) {
      used.add("HonoCtx");
      used.add("EMPTY_PARAMS");
      used.add("toError");
      return `(() => { const __ak_e2 = ${rt.toError}(${errVar}); const __ak_ec = new ${rt.HonoCtx}(__ak_req, __ak_path, ${rt.EMPTY_PARAMS}, __ak_env, __ak_ctx); __ak_ec.error = __ak_e2; return (${hoistedOnError!})(__ak_e2, __ak_ec); })()`;
    }
    return `${rt.onError}(${errVar})`;
  };

  const notFoundCall = (): string => {
    if (hasCustomNotFound) {
      const nf = app.notFoundHandler!;
      if (!nf.needsFullCtx && nf.scalarBodyJs !== undefined) {
        return `(() => {
${nf.scalarBodyJs}
})()`;
      }
      used.add("HonoCtx");
      used.add("EMPTY_PARAMS");
      return `(${hoistedNotFound!})(new ${rt.HonoCtx}(__ak_req, __ak_path, ${rt.EMPTY_PARAMS}, __ak_env, __ak_ctx))`;
    }
    return `${rt.notFound}()`;
  };

  // ── FAST PATH: Zero middleware in the entire app! ──
  // Emits flat method + O(1) switch(path) for exact static routes and zero-alloc
  // scalarized inline handlers with zero _HonoCtx allocation!
  if (!hasAnyMiddleware) {
    const lines: string[] = [];
    lines.push(`function ${fnName}(__ak_req, __ak_env, __ak_ctx) {`);
    lines.push(`  const __ak_url = __ak_req.url;`);
    lines.push(`  const __ak_path = ${rt.path}(__ak_url);`);
    lines.push(`  const __ak_method = __ak_req.method;`);
    lines.push(`  const __ak_isHead = __ak_method === "HEAD";`);
    lines.push(`  try {`);

    // Helper: emit a list of single-handler routes belonging to the SAME HTTP method
    // in exact registration order, coalescing contiguous static routes into O(1) switch(__ak_path)!
    let matchIdx = 0;
    const nfArg = hasCustomNotFound ? `, ${hoistedNotFound!}` : "";
    const emitMethodRoutes = (list: ReadonlyArray<RouteEntryIR>, canBeHead: boolean, baseIndent: string): void => {
      let i = 0;
      while (i < list.length) {
        const r = list[i]!;
        if (r.path.isStatic) {
          const batch: RouteEntryIR[] = [r];
          const seenPaths = new Set<string>([r.path.raw]);
          let j = i + 1;
          while (j < list.length && list[j]!.path.isStatic) {
            if (!seenPaths.has(list[j]!.path.raw)) {
              seenPaths.add(list[j]!.path.raw);
              batch.push(list[j]!);
            }
            j++;
          }
          if (batch.length >= 2) {
            lines.push(
              ...emitStaticDispatch(
                batch.map((br) => br.path.raw),
                (idx, ci) => [
                  emitSingleHandlerReturn(batch[idx]!.handlers[0]!, new Map(), canBeHead, rt, used, errorCall, notFoundCall, nfArg, ci),
                ],
                baseIndent,
              ),
            );
            i = j;
            continue;
          }
        }
        const id = `__ak_m${matchIdx++}`;
        if (!r.path.isStatic && r.path.paramNames.length > 0) used.add("dec");
        const matcher = emitPathMatcher(r.path, "__ak_path", rt.dec, id);
        if (matcher.declVar) lines.push(`${baseIndent}let ${matcher.declVar};`);
        lines.push(`${baseIndent}if (${matcher.cond}) {`);
        if (matcher.setup) {
          for (const sl of matcher.setup.split("\n")) lines.push(`${baseIndent}  ${sl}`);
        }
        lines.push(emitSingleHandlerReturn(r.handlers[0]!, matcher.paramVars, canBeHead, rt, used, errorCall, notFoundCall, nfArg, `${baseIndent}  `));
        lines.push(`${baseIndent}}`);
        i++;
      }
    };

    // If every route targets a single concrete HTTP method (zero ALL/multi-method routes),
    // partition by HTTP method first! GET /health NEVER touches POST regexes!
    const canPartitionByMethod =
      routes.length > 0 &&
      routes.every((r) => r.methods.length === 1 && !r.methods.includes("ALL"));

    if (canPartitionByMethod) {
      const byMethod = new Map<HttpMethod, RouteEntryIR[]>();
      for (const r of routes) {
        const m = r.methods[0]!;
        let list = byMethod.get(m);
        if (!list) {
          list = [];
          byMethod.set(m, list);
        }
        list.push(r);
      }

      let firstMethod = true;
      for (const [method, list] of byMethod) {
        const mCond = method === "GET" ? `__ak_method === "GET" || __ak_isHead` : `__ak_method === ${JSON.stringify(method)}`;
        lines.push(`    ${firstMethod ? "if" : "else if"} (${mCond}) {`);
        emitMethodRoutes(list, method === "GET", "      ");
        lines.push(`    }`);
        firstMethod = false;
      }
    } else {
      // General registration-order fast path (with ALL / multi-method routes present),
      // still short-circuiting immediately on first match!
      let i = 0;
      while (i < routes.length) {
        const r = routes[i]!;
        if (r.path.isStatic && r.methods.length === 1 && !r.methods.includes("ALL")) {
          const method = r.methods[0]!;
          const batch: RouteEntryIR[] = [r];
          const seenPaths = new Set<string>([r.path.raw]);
          let j = i + 1;
          while (
            j < routes.length &&
            routes[j]!.path.isStatic &&
            routes[j]!.methods.length === 1 &&
            routes[j]!.methods[0] === method
          ) {
            if (!seenPaths.has(routes[j]!.path.raw)) {
              seenPaths.add(routes[j]!.path.raw);
              batch.push(routes[j]!);
            }
            j++;
          }
          if (batch.length >= 2) {
            const mCond = method === "GET" ? `__ak_method === "GET" || __ak_isHead` : `__ak_method === ${JSON.stringify(method)}`;
            lines.push(`    if (${mCond}) {`);
            lines.push(
              ...emitStaticDispatch(
                batch.map((br) => br.path.raw),
                (idx, ci) => [
                  emitSingleHandlerReturn(batch[idx]!.handlers[0]!, new Map(), method === "GET", rt, used, errorCall, notFoundCall, nfArg, ci),
                ],
                "      ",
              ),
            );
            lines.push(`    }`);
            i = j;
            continue;
          }
        }

        const mCond = methodCondExpr(r.methods, "__ak_method");
        const canBeHead = methodMatches(r.methods, "GET");
        const id = `__ak_m${matchIdx++}`;
        if (!r.path.isStatic && r.path.paramNames.length > 0) used.add("dec");
        const matcher = emitPathMatcher(r.path, "__ak_path", rt.dec, id);

        if (matcher.declVar) lines.push(`    let ${matcher.declVar};`);
        const cond = mCond === "true" ? matcher.cond : matcher.cond === "true" ? mCond : `(${mCond}) && (${matcher.cond})`;
        lines.push(`    if (${cond}) {`);
        if (matcher.setup) {
          for (const sl of matcher.setup.split("\n")) lines.push(`      ${sl}`);
        }
        lines.push(emitSingleHandlerReturn(r.handlers[0]!, matcher.paramVars, canBeHead, rt, used, errorCall, notFoundCall, nfArg, "      "));
        lines.push(`    }`);
        i++;
      }
    }

    const nfExpr = notFoundCall();
    lines.push(`    const __ak_nf = ${nfExpr};`);
    lines.push(`    if (__ak_nf && typeof __ak_nf.then === "function") return __ak_nf.then((__ak_r) => (__ak_isHead ? ${rt.head}(__ak_r) : __ak_r)).catch((__ak_err) => ${errorCall("__ak_err")});`);
    lines.push(`    return __ak_isHead ? ${rt.head}(__ak_nf) : __ak_nf;`);
    lines.push(`  } catch (__ak_err) {`);
    lines.push(`    return ${errorCall("__ak_err")};`);
    lines.push(`  }`);
    lines.push(`}`);

    return { fetchFnDecl: lines.join("\n"), fetchFnName: fnName, factoryVars, usedRuntime: used };
  }

  // ── GENERAL PATH (with Middleware onion dispatch — still 100% zero Hono router!) ──
  // Uses flat stride-2 __ak_chain [fn0, params0, fn1, params1, ...] + shared _EMPTY_PARAMS
  // + O(1) switch(__ak_path) coalescing for contiguous static routes (zero tuple/empty-obj allocs!).
  used.add("HonoCtx");
  used.add("EMPTY_PARAMS");
  if (hasCustomOnError) used.add("toError");
  const lines: string[] = [];
  lines.push(`function ${fnName}(__ak_req, __ak_env, __ak_ctx) {`);
  lines.push(`  const __ak_url = __ak_req.url;`);
  lines.push(`  const __ak_path = ${rt.path}(__ak_url);`);
  lines.push(`  const __ak_method = __ak_req.method;`);
  lines.push(`  const __ak_isHead = __ak_method === "HEAD";`);
  lines.push(`  const __ak_chain = [];`);
  lines.push(`  let __ak_reachedEnd = false;`);
  lines.push(`  try {`);

  // Split app.entries into:
  //   - prefixEntries (middlewares, ALL/multi-method routes, or routes whose terminal handler uses next())
  //   - tailRoutes (all trailing single-method terminal routes after the last middleware/usesNext entry!)
  // Tail routes can be partitioned by HTTP method and short-circuited on first match (so GET /health
  // runs ONE O(1) switch and skips ALL POST/DELETE checks and ALL trailing RegExp.exec() calls!).
  let tailStart = app.entries.length;
  for (let idx = app.entries.length - 1; idx >= 0; idx--) {
    const ent = app.entries[idx]!;
    const lastH = ent.handlers[ent.handlers.length - 1];
    const isTerminalSingleMethod =
      ent.kind === "route" &&
      ent.methods.length === 1 &&
      !ent.methods.includes("ALL") &&
      lastH !== undefined &&
      !lastH.usesNext;
    if (isTerminalSingleMethod) {
      tailStart = idx;
    } else {
      break;
    }
  }

  let matchIdx = 0;

  // 1) Emit prefix entries in exact registration order (coalescing contiguous static same-method entries)
  let ei = 0;
  while (ei < tailStart) {
    const entry = app.entries[ei]!;
    if (entry.path.isStatic && entry.methods.length === 1 && !entry.methods.includes("ALL")) {
      const method = entry.methods[0]!;
      const byPathRaw = new Map<string, Array<{ readonly src: string; readonly stmtIdx: number }>>();
      let ej = ei;
      while (
        ej < tailStart &&
        app.entries[ej]!.path.isStatic &&
        app.entries[ej]!.methods.length === 1 &&
        app.entries[ej]!.methods[0] === method
      ) {
        const cur = app.entries[ej]!;
        let list = byPathRaw.get(cur.path.raw);
        if (!list) {
          list = [];
          byPathRaw.set(cur.path.raw, list);
        }
        for (const h of cur.handlers) {
          list.push({ src: h.rawFnSource, stmtIdx: cur.stmtIdx ?? -1 });
        }
        ej++;
      }
      if (byPathRaw.size >= 2) {
        const mCond = method === "GET" ? `__ak_method === "GET" || __ak_isHead` : `__ak_method === ${JSON.stringify(method)}`;
        const entriesArr = [...byPathRaw.entries()];
        lines.push(`    if (${mCond}) {`);
        lines.push(
          ...emitStaticDispatch(
            entriesArr.map(([p]) => p),
            (idx, ci) => {
              const hs = entriesArr[idx]![1];
              const pushArgs = hs.map((x) => `${hoistFn(x.src, x.stmtIdx)}, ${rt.EMPTY_PARAMS}`).join(", ");
              return [`${ci}__ak_chain.push(${pushArgs}); break;`];
            },
            "      ",
          ),
        );
        lines.push(`    }`);
        ei = ej;
        continue;
      }
    }

    const id = `__ak_e${matchIdx++}`;
    const mCond = methodCondExpr(entry.methods, "__ak_method");
    if (!entry.path.isStatic && entry.path.paramNames.length > 0) used.add("dec");
    const matcher = emitPathMatcher(entry.path, "__ak_path", rt.dec, id);
    if (matcher.declVar) lines.push(`    let ${matcher.declVar};`);
    const baseCond = mCond === "true" ? matcher.cond : matcher.cond === "true" ? mCond : `(${mCond}) && (${matcher.cond})`;

    lines.push(`    if (${baseCond}) {`);
    if (matcher.setup) {
      for (const sl of matcher.setup.split("\n")) lines.push(`      ${sl}`);
    }
    const entryParams = matcher.paramVars.size === 0 ? rt.EMPTY_PARAMS : buildParamsObject(matcher.paramVars);
    const pushArgs = entry.handlers
      .map((h) => `${hoistFn(h.rawFnSource, entry.stmtIdx ?? -1)}, ${entryParams}`)
      .join(", ");
    if (pushArgs.length > 0) {
      lines.push(`      __ak_chain.push(${pushArgs});`);
    }
    lines.push(`    }`);
    ei++;
  }

  // 2) Emit tail terminal routes partitioned by HTTP method, with O(1) switch(__ak_path) + short-circuit!
  if (tailStart < app.entries.length) {
    const byMethod = new Map<HttpMethod, RouteEntryIR[]>();
    for (let idx = tailStart; idx < app.entries.length; idx++) {
      const r = app.entries[idx]!;
      const m = r.methods[0]!;
      let list = byMethod.get(m);
      if (!list) {
        list = [];
        byMethod.set(m, list);
      }
      list.push(r);
    }

    let firstMethod = true;
    for (const [method, list] of byMethod) {
      const mCond = method === "GET" ? `__ak_method === "GET" || __ak_isHead` : `__ak_method === ${JSON.stringify(method)}`;
      lines.push(`    ${firstMethod ? "if" : "else if"} (${mCond}) {`);
      firstMethod = false;

      // Group contiguous static routes into O(1) switch(__ak_path), short-circuiting ALL later routes via __ak_hit!
      const needHitFlag = list.length > 1;
      if (needHitFlag) lines.push(`      let __ak_hit = false;`);
      let ri = 0;
      while (ri < list.length) {
        const r = list[ri]!;
        if (r.path.isStatic) {
          const batch: RouteEntryIR[] = [];
          const seenPaths = new Set<string>();
          let rj = ri;
          while (rj < list.length && list[rj]!.path.isStatic) {
            const cur = list[rj]!;
            if (!seenPaths.has(cur.path.raw)) {
              seenPaths.add(cur.path.raw);
              batch.push(cur);
            }
            rj++;
          }
          if (batch.length >= 2) {
            const guardPrefix = needHitFlag && ri > 0 ? "if (!__ak_hit) " : "";
            const setHit = needHitFlag && rj < list.length ? " __ak_hit = true;" : "";
            lines.push(
              ...emitStaticDispatch(
                batch.map((br) => br.path.raw),
                (idx, ci) => {
                  const br = batch[idx]!;
                  const pushArgs = br.handlers
                    .map((h) => `${hoistFn(h.rawFnSource, br.stmtIdx ?? -1)}, ${rt.EMPTY_PARAMS}`)
                    .join(", ");
                  return [`${ci}__ak_chain.push(${pushArgs});${setHit} break;`];
                },
                "      ",
                guardPrefix,
              ),
            );
            ri = rj;
            continue;
          }
        }

        const id = `__ak_e${matchIdx++}`;
        if (!r.path.isStatic && r.path.paramNames.length > 0) used.add("dec");
        const matcher = emitPathMatcher(r.path, "__ak_path", rt.dec, id);
        const entryParams = matcher.paramVars.size === 0 ? rt.EMPTY_PARAMS : buildParamsObject(matcher.paramVars);
        const pushArgs = r.handlers
          .map((h) => `${hoistFn(h.rawFnSource, r.stmtIdx ?? -1)}, ${entryParams}`)
          .join(", ");
        const cond = needHitFlag && ri > 0 ? `!__ak_hit && (${matcher.cond})` : matcher.cond;
        if (matcher.declVar) lines.push(`      let ${matcher.declVar};`);
        lines.push(`      if (${cond}) {`);
        if (matcher.setup) {
          for (const sl of matcher.setup.split("\n")) lines.push(`        ${sl}`);
        }
        if (pushArgs.length > 0) lines.push(`        __ak_chain.push(${pushArgs});`);
        if (needHitFlag && ri < list.length - 1) lines.push(`        __ak_hit = true;`);
        lines.push(`      }`);
        ri++;
      }

      lines.push(`    }`);
    }
  }

  // Graal PEA Allocation Sinking: when zero middlewares/routes matched (404), return immediately
  // without allocating _HonoCtx, _HonoReq, or the 3 dispatch closures!
  if (!hasCustomNotFound) {
    lines.push(`    if (__ak_chain.length === 0) { const __ak_nf0 = ${rt.notFound}(); return __ak_isHead ? ${rt.head}(__ak_nf0) : __ak_nf0; }`);
  }
  const nfArg = hasCustomNotFound ? `, ${hoistedNotFound!}` : "";
  lines.push(`    const __ak_c = new ${rt.HonoCtx}(__ak_req, __ak_path, ${rt.EMPTY_PARAMS}, __ak_env, __ak_ctx${nfArg});`);
  lines.push(`    const __ak_handleErr = (__ak_e) => {`);
  lines.push(`      const __ak_errObj = ${hasCustomOnError ? `${rt.toError}(__ak_e)` : "__ak_e"};`);
  lines.push(`      if (__ak_errObj instanceof Error) __ak_c.error = __ak_errObj;`);
  lines.push(`      const __ak_er = ${hasCustomOnError ? `(${hoistedOnError!})(__ak_errObj, __ak_c)` : `${rt.onError}(__ak_e)`};`);
  lines.push(`      if (__ak_er && typeof __ak_er.then === "function") return __ak_er.then((r) => { if (r instanceof Response) __ak_c.res = r; });`);
  lines.push(`      if (__ak_er instanceof Response) __ak_c.res = __ak_er;`);
  lines.push(`      return Promise.resolve();`);
  lines.push(`    };`);
  lines.push(`    const __ak_runNotFound = () => {`);
  if (hasCustomNotFound) {
    lines.push(`      let __ak_nfr;`);
    lines.push(`      try { __ak_nfr = (${hoistedNotFound!})(__ak_c); } catch (__ak_e) { return __ak_handleErr(__ak_e); }`);
    lines.push(`      if (__ak_nfr && typeof __ak_nfr.then === "function") return __ak_nfr.then((r) => { if (r instanceof Response) __ak_c.res = r; }, __ak_handleErr);`);
    lines.push(`      if (__ak_nfr instanceof Response) __ak_c.res = __ak_nfr;`);
    lines.push(`      return Promise.resolve();`);
  } else {
    lines.push(`      __ak_c.res = ${rt.notFound}();`);
    lines.push(`      return Promise.resolve();`);
  }
  lines.push(`    };`);
  lines.push(`    const __ak_dispatch = (i) => {`);
  lines.push(`      if (i >= __ak_chain.length) {`);
  lines.push(`        __ak_reachedEnd = true;`);
  lines.push(`        return __ak_c.finalized ? Promise.resolve() : __ak_runNotFound();`);
  lines.push(`      }`);
  lines.push(`      const __ak_fn = __ak_chain[i];`);
  lines.push(`      const __ak_ep = __ak_chain[i + 1];`);
  lines.push(`      const __ak_prevP = __ak_c._params;`);
  lines.push(`      __ak_c._params = __ak_ep;`);
  lines.push(`      let __ak_called = false;`);
  lines.push(`      const __ak_next = () => {`);
  lines.push(`        if (__ak_called) return Promise.reject(new Error("next() called multiple times"));`);
  lines.push(`        __ak_called = true;`);
  lines.push(`        return __ak_dispatch(i + 2);`);
  lines.push(`      };`);
  lines.push(`      let __ak_out;`);
  lines.push(`      try { __ak_out = __ak_fn(__ak_c, __ak_next); } catch (__ak_e) { __ak_c._params = __ak_prevP; return __ak_handleErr(__ak_e); }`);
  lines.push(`      if (__ak_out && typeof __ak_out.then === "function") {`);
  lines.push(`        return __ak_out.then((r) => { __ak_c._params = __ak_prevP; if (r instanceof Response && !__ak_c.finalized) __ak_c.res = r; }, (e) => { __ak_c._params = __ak_prevP; return __ak_handleErr(e); });`);
  lines.push(`      }`);
  lines.push(`      __ak_c._params = __ak_prevP;`);
  lines.push(`      if (__ak_out instanceof Response && !__ak_c.finalized) __ak_c.res = __ak_out;`);
  lines.push(`      return Promise.resolve();`);
  lines.push(`    };`);
  lines.push(`    return __ak_dispatch(0).then(() => {`);
  lines.push(`      if (!__ak_c.finalized) {`);
  lines.push(`        if (!__ak_reachedEnd && __ak_chain.length > 2) {`);
  lines.push(`          return __ak_handleErr(new Error("Context is not finalized. Did you forget to return a Response object or await next()?")).then(() => (__ak_isHead ? ${rt.head}(__ak_c.res) : __ak_c.res));`);
  lines.push(`        }`);
  lines.push(`        return __ak_runNotFound().then(() => (__ak_isHead ? ${rt.head}(__ak_c.res) : __ak_c.res));`);
  lines.push(`      }`);
  lines.push(`      const __ak_res = __ak_c.res;`);
  lines.push(`      return __ak_isHead ? ${rt.head}(__ak_res) : __ak_res;`);
  lines.push(`    }).catch((__ak_err) => {`);
  lines.push(`      return __ak_handleErr(__ak_err).then(() => (__ak_isHead ? ${rt.head}(__ak_c.res) : __ak_c.res));`);
  lines.push(`    });`);
  lines.push(`  } catch (__ak_err) {`);
  lines.push(`    return ${errorCall("__ak_err")};`);
  lines.push(`  }`);
  lines.push(`}`);

  return { fetchFnDecl: lines.join("\n"), fetchFnName: fnName, factoryVars, usedRuntime: used };
}

function buildParamsObject(paramVars: ReadonlyMap<string, string>): string {
  if (paramVars.size === 0) return "{}";
  const entries: string[] = [];
  for (const [k, v] of paramVars) {
    entries.push(`${JSON.stringify(k)}: ${v}`);
  }
  return `{ ${entries.join(", ")} }`;
}

function emitSingleHandlerReturn(
  h: CompiledHandlerIR,
  paramVars: ReadonlyMap<string, string>,
  canBeHead: boolean,
  rt: HonoRuntimeRefs,
  used: Set<keyof HonoRuntimeRefs>,
  errorCall: (e: string) => string,
  notFoundCall: () => string,
  nfArg: string,
  indent: string,
): string {
  const headExpr = (v: string) => (canBeHead ? `__ak_isHead ? ${rt.head}(${v}) : ${v}` : v);
  if (!h.needsFullCtx && h.scalarBodyJs !== undefined) {
    if (h.scalarUsesQuery) used.add("query");
    let body = h.scalarBodyJs.replace(/__AK_PARAM__([A-Za-z0-9_$]+)__/g, (_m, name: string) => {
      return paramVars.get(name) ?? "undefined";
    });
    body = body.replace(/__AK_ALL_PARAMS__/g, buildParamsObject(paramVars));
    if (h.scalarIsAsync) {
      const iife = `(async () => {
${body}
})()`;
      const norm = `(__ak_v instanceof Response ? __ak_v : ${notFoundCall()})`;
      return `${indent}return Promise.resolve(${iife}).then((__ak_v) => { const __ak_out = ${norm}; return ${headExpr("__ak_out")}; }).catch((__ak_err) => ${errorCall("__ak_err")});`;
    }
    const trimmed = body.trim();
    if (trimmed.startsWith("return ") && trimmed.endsWith(";") && trimmed.indexOf("return ", 7) === -1 && !trimmed.includes("\n")) {
      const expr = trimmed.slice(7, -1);
      const isSyncResp =
        expr.startsWith(`${rt.json}(`) ||
        expr.startsWith(`${rt.text}(`) ||
        expr.startsWith(`${rt.html}(`) ||
        expr.startsWith(`${rt.body}(`) ||
        expr.startsWith(`${rt.redirect}(`) ||
        expr.startsWith(`${rt.notFound}(`);
      if (isSyncResp) {
        return `${indent}return ${headExpr(expr)};`;
      }
      return [
        `${indent}const __ak_r = ${expr};`,
        `${indent}if (__ak_r && typeof __ak_r.then === "function") return __ak_r.then((__ak_v) => (${headExpr("__ak_v")})).catch((__ak_err) => ${errorCall("__ak_err")});`,
        `${indent}return ${headExpr("__ak_r")};`,
      ].join("\n");
    }
    const iife = `(() => {
${body}
})()`;
    return [
      `${indent}const __ak_r = ${iife};`,
      `${indent}if (__ak_r && typeof __ak_r.then === "function") return __ak_r.then((__ak_v) => { const __ak_o = __ak_v instanceof Response ? __ak_v : ${notFoundCall()}; return ${headExpr("__ak_o")}; }).catch((__ak_err) => ${errorCall("__ak_err")});`,
      `${indent}const __ak_o = __ak_r instanceof Response ? __ak_r : ${notFoundCall()};`,
      `${indent}return ${headExpr("__ak_o")};`,
    ].join("\n");
  }

  used.add("HonoCtx");
  const paramsObj = buildParamsObject(paramVars);
  const resolveResp = (valVar: string) =>
    `if (${valVar} instanceof Response && !__ak_c.finalized) __ak_c.res = ${valVar}; const __ak_out = __ak_c.finalized ? __ak_c.res : ${notFoundCall()}; return __ak_out && typeof __ak_out.then === "function" ? __ak_out.then((__ak_nf2) => ${headExpr("__ak_nf2")}).catch((__ak_err) => ${errorCall("__ak_err")}) : ${headExpr("__ak_out")};`;
  return [
    `${indent}const __ak_c = new ${rt.HonoCtx}(__ak_req, __ak_path, ${paramsObj}, __ak_env, __ak_ctx${nfArg});`,
    `${indent}const __ak_r = (${h.rawFnSource})(__ak_c);`,
    `${indent}if (__ak_r && typeof __ak_r.then === "function") return __ak_r.then((__ak_v) => { ${resolveResp("__ak_v")} }).catch((__ak_err) => ${errorCall("__ak_err")});`,
    `${indent}${resolveResp("__ak_r")}`,
  ].join("\n");
}

function emitChainDispatch(
  handlers: ReadonlyArray<CompiledHandlerIR>,
  paramsObj: string,
  canBeHead: boolean,
  rt: HonoRuntimeRefs,
  errorCall: (e: string) => string,
  indent: string,
): string {
  const arr = `[${handlers.map((h) => h.rawFnSource).join(", ")}]`;
  return [
    `${indent}const __ak_c = new ${rt.HonoCtx}(__ak_req, __ak_path, ${paramsObj}, __ak_env, __ak_ctx);`,
    `${indent}const __ak_hs = ${arr};`,
    `${indent}const __ak_run = (i) => {`,
    `${indent}  if (i >= __ak_hs.length) return Promise.resolve();`,
    `${indent}  let __ak_o;`,
    `${indent}  try { __ak_o = __ak_hs[i](__ak_c, () => __ak_run(i + 1)); } catch (e) { return Promise.reject(e); }`,
    `${indent}  if (__ak_o && typeof __ak_o.then === "function") return __ak_o.then((r) => { if (r instanceof Response) __ak_c.res = r; });`,
    `${indent}  if (__ak_o instanceof Response) __ak_c.res = __ak_o;`,
    `${indent}  return Promise.resolve();`,
    `${indent}};`,
    `${indent}return __ak_run(0).then(() => ${canBeHead ? `__ak_isHead ? ${rt.head}(__ak_c.res) : __ak_c.res` : "__ak_c.res"}).catch((__ak_err) => ${errorCall("__ak_err")});`,
  ].join("\n");
}

export { pathsMayOverlap };
