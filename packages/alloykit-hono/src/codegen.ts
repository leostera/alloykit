/**
 * Pure JavaScript code generator for @alloykit/hono.
 * Compiles HonoAppIR into a flat, zero-eval, zero-router Worker fetch function.
 * Zero dependency on TypeScript, Hono, or any bundler.
 */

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
  readonly makeApp: string;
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
): EmitHonoResult {
  const used = new Set<keyof HonoRuntimeRefs>(["path", "makeApp", "head"]);
  const middlewares = app.entries.filter((e) => e.kind === "middleware");
  const routes = app.entries.filter((e) => e.kind === "route");
  // Check if any two routes overlap or any route handler takes (c, next) / non-scalarizable multi-step
  const hasChainedRoutes =
    routes.some((r) => r.handlers.length > 1 || r.handlers.some((h) => h.needsFullCtx)) ||
    (() => {
      const seen = new Set<string>();
      for (const r of routes) {
        for (const m of r.methods) {
          const k = `${m}:${r.path.raw}`;
          if (seen.has(k)) return true;
          seen.add(k);
        }
      }
      return false;
    })();
  const hasAnyMiddleware = middlewares.length > 0 || hasChainedRoutes || app.onErrorHandler !== undefined || app.notFoundHandler !== undefined;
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
  const hoistedOnError = app.onErrorHandler ? hoistFn(app.onErrorHandler.rawFnSource, app.onErrorHandler.stmtIdx ?? -1) : undefined;
  const hoistedNotFound = app.notFoundHandler ? hoistFn(app.notFoundHandler.rawFnSource, app.notFoundHandler.stmtIdx ?? -1) : undefined;

  const errorCall = (errVar: string): string => {
    if (hasCustomOnError) {
      used.add("HonoCtx");
      used.add("toError");
      return `(() => { const __ak_e2 = ${rt.toError}(${errVar}); const __ak_ec = new ${rt.HonoCtx}(__ak_req, __ak_path, {}, __ak_env, __ak_ctx); __ak_ec.error = __ak_e2; return (${hoistedOnError!})(__ak_e2, __ak_ec); })()`;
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
      return `(${hoistedNotFound!})(new ${rt.HonoCtx}(__ak_req, __ak_path, {}, __ak_env, __ak_ctx))`;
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

    // Check if ALL routes are exact static single-handler routes -> group by method into O(1) switch!
    const allStaticSingle =
      routes.length > 0 &&
      routes.every((r) => r.path.isStatic && r.handlers.length === 1 && r.methods.length === 1 && !r.methods.includes("ALL"));

    if (allStaticSingle) {
      const byMethod = new Map<HttpMethod, RouteEntryIR[]>();
      for (const r of routes) {
        const m = r.methods[0]!;
        let list = byMethod.get(m);
        if (!list) {
          list = [];
          byMethod.set(m, list);
        }
        // Preserve first-registered wins on duplicate method+path
        if (!list.some((x) => x.path.raw === r.path.raw)) {
          list.push(r);
        }
      }

      for (const [method, list] of byMethod) {
        const mCond = method === "GET" ? `__ak_method === "GET" || __ak_isHead` : `__ak_method === ${JSON.stringify(method)}`;
        lines.push(`    if (${mCond}) {`);
        lines.push(`      switch (__ak_path) {`);
        for (const r of list) {
          const h = r.handlers[0]!;
          lines.push(`        case ${JSON.stringify(r.path.raw)}: {`);
          lines.push(emitSingleHandlerReturn(h, new Map(), method === "GET", rt, used, errorCall, "          "));
          lines.push(`        }`);
        }
        lines.push(`      }`);
        lines.push(`    }`);
      }
    } else {
      // General fast path: emit routes in exact registration order,
      // coalescing contiguous same-method exact static routes into switch(__ak_path)!
      let i = 0;
      let matchIdx = 0;
      while (i < routes.length) {
        const r = routes[i]!;
        // Try coalescing >= 2 contiguous static routes with the same single method
        if (r.path.isStatic && r.handlers.length === 1 && r.methods.length === 1 && !r.methods.includes("ALL")) {
          const method = r.methods[0]!;
          const batch: RouteEntryIR[] = [r];
          const seenPaths = new Set<string>([r.path.raw]);
          let j = i + 1;
          while (
            j < routes.length &&
            routes[j]!.path.isStatic &&
            routes[j]!.handlers.length === 1 &&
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
            lines.push(`      switch (__ak_path) {`);
            for (const br of batch) {
              lines.push(`        case ${JSON.stringify(br.path.raw)}: {`);
              lines.push(emitSingleHandlerReturn(br.handlers[0]!, new Map(), method === "GET", rt, used, errorCall, "          "));
              lines.push(`        }`);
            }
            lines.push(`      }`);
            lines.push(`    }`);
            i = j;
            continue;
          }
        }

        // Single route (static, parameterized, wildcard, or multi-handler)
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
        if (r.handlers.length === 1) {
          lines.push(emitSingleHandlerReturn(r.handlers[0]!, matcher.paramVars, canBeHead, rt, used, errorCall, "      "));
        } else {
          used.add("HonoCtx");
          const paramsObj = buildParamsObject(matcher.paramVars);
          lines.push(emitChainDispatch(r.handlers, paramsObj, canBeHead, rt, errorCall, "      "));
        }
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
  used.add("HonoCtx");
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

  let matchIdx = 0;
  for (const entry of app.entries) {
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
    const entryParams = buildParamsObject(matcher.paramVars);
    for (const h of entry.handlers) {
      const hRef = hoistFn(h.rawFnSource, entry.stmtIdx ?? -1);
      lines.push(`      __ak_chain.push([${hRef}, ${entryParams}]);`);
    }
    lines.push(`    }`);
  }

  const nfArg = hasCustomNotFound ? `, ${hoistedNotFound!}` : "";
  lines.push(`    const __ak_c = new ${rt.HonoCtx}(__ak_req, __ak_path, {}, __ak_env, __ak_ctx${nfArg});`);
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
  lines.push(`      const [__ak_fn, __ak_ep] = __ak_chain[i];`);
  lines.push(`      const __ak_prevP = __ak_c._params;`);
  lines.push(`      __ak_c._params = __ak_ep;`);
  lines.push(`      let __ak_called = false;`);
  lines.push(`      const __ak_next = () => {`);
  lines.push(`        if (__ak_called) return Promise.reject(new Error("next() called multiple times"));`);
  lines.push(`        __ak_called = true;`);
  lines.push(`        return __ak_dispatch(i + 1);`);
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
  lines.push(`        if (!__ak_reachedEnd && __ak_chain.length > 1) {`);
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
  indent: string,
): string {
  if (!h.needsFullCtx && h.scalarBodyJs !== undefined) {
    if (h.scalarUsesQuery) used.add("query");
    // Substitute param placeholders __AK_PARAM__<name>__ with extracted local variables!
    let body = h.scalarBodyJs.replace(/__AK_PARAM__([A-Za-z0-9_$]+)__/g, (_m, name: string) => {
      return paramVars.get(name) ?? "undefined";
    });
    body = body.replace(/__AK_ALL_PARAMS__/g, buildParamsObject(paramVars));
    if (h.scalarIsAsync) {
      used.add("notFound");
      const iife = `(async () => {
${body}
})()`;
      const norm = `(__ak_v instanceof Response ? __ak_v : ${rt.notFound}())`;
      return `${indent}return Promise.resolve(${iife}).then((__ak_v) => { const __ak_out = ${norm}; return ${canBeHead ? `__ak_isHead ? ${rt.head}(__ak_out) : __ak_out` : "__ak_out"}; }).catch((__ak_err) => ${errorCall("__ak_err")});`;
    }
    // Direct expression fast path (zero IIFE closure allocation on hot sync routes!)
    const trimmed = body.trim();
    if (trimmed.startsWith("return ") && trimmed.endsWith(";") && trimmed.indexOf("return ", 7) === -1 && !trimmed.includes("\n")) {
      const expr = trimmed.slice(7, -1);
      // Known sync Response helpers (_json/_text/_html/_body/_redirect/_notFound) NEVER return a Promise!
      const isSyncResp =
        expr.startsWith(`${rt.json}(`) ||
        expr.startsWith(`${rt.text}(`) ||
        expr.startsWith(`${rt.html}(`) ||
        expr.startsWith(`${rt.body}(`) ||
        expr.startsWith(`${rt.redirect}(`) ||
        expr.startsWith(`${rt.notFound}(`);
      if (isSyncResp) {
        return `${indent}return ${canBeHead ? `__ak_isHead ? ${rt.head}(${expr}) : ${expr}` : expr};`;
      }
      return [
        `${indent}const __ak_r = ${expr};`,
        `${indent}if (__ak_r && typeof __ak_r.then === "function") return __ak_r.then((__ak_v) => (${canBeHead ? `__ak_isHead ? ${rt.head}(__ak_v) : __ak_v` : "__ak_v"})).catch((__ak_err) => ${errorCall("__ak_err")});`,
        `${indent}return ${canBeHead ? `__ak_isHead ? ${rt.head}(__ak_r) : __ak_r` : "__ak_r"};`,
      ].join("\n");
    }
    used.add("notFound");
    const iife = `(() => {
${body}
})()`;
    return [
      `${indent}const __ak_r = ${iife};`,
      `${indent}if (__ak_r && typeof __ak_r.then === "function") return __ak_r.then((__ak_v) => { const __ak_o = __ak_v instanceof Response ? __ak_v : ${rt.notFound}(); return ${canBeHead ? `__ak_isHead ? ${rt.head}(__ak_o) : __ak_o` : "__ak_o"}; }).catch((__ak_err) => ${errorCall("__ak_err")});`,
      `${indent}const __ak_o = __ak_r instanceof Response ? __ak_r : ${rt.notFound}();`,
      `${indent}return ${canBeHead ? `__ak_isHead ? ${rt.head}(__ak_o) : __ak_o` : "__ak_o"};`,
    ].join("\n");
  }

  used.add("HonoCtx");
  const paramsObj = buildParamsObject(paramVars);
  return [
    `${indent}const __ak_c = new ${rt.HonoCtx}(__ak_req, __ak_path, ${paramsObj}, __ak_env, __ak_ctx);`,
    `${indent}const __ak_r = (${h.rawFnSource})(__ak_c);`,
    `${indent}if (__ak_r && typeof __ak_r.then === "function") return __ak_r.then((__ak_v) => { const __ak_out = __ak_v instanceof Response ? __ak_v : __ak_c.res; return ${canBeHead ? `__ak_isHead ? ${rt.head}(__ak_out) : __ak_out` : "__ak_out"}; }).catch((__ak_err) => ${errorCall("__ak_err")});`,
    `${indent}const __ak_out = __ak_r instanceof Response ? __ak_r : __ak_c.res;`,
    `${indent}return ${canBeHead ? `__ak_isHead ? ${rt.head}(__ak_out) : __ak_out` : "__ak_out"};`,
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
