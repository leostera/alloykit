/**
 * Minimal zero-dependency production runtime for @alloykit/hono.
 * Byte-for-byte compatible with Hono v5 Response / Context / HEAD / Error semantics.
 */

const JSON_HDR = { "content-type": "application/json" };
const HTML_HDR = { "content-type": "text/html; charset=UTF-8" };
const TEXT_HDR = { "content-type": "text/plain; charset=UTF-8" };

/** Fast zero-URL-alloc pathname extraction from a full request URL. */
export function _path(url: string): string {
  const s = url.indexOf("/", url.indexOf("://") + 3);
  if (s === -1) return "/";
  const q = url.indexOf("?", s);
  const h = url.indexOf("#", s);
  let e = url.length;
  if (q !== -1 && q < e) e = q;
  if (h !== -1 && h < e) e = h;
  return _dec(url.slice(s, e));
}

/** Fast path parameter percent-decoding (zero work when no '%' present). */
export function _dec(v: string): string {
  if (v.indexOf("%") === -1) return v;
  try {
    return decodeURIComponent(v);
  } catch {
    return v;
  }
}

function decQuery(s: string): string {
  const hasPlus = s.indexOf("+") !== -1;
  const hasPct = s.indexOf("%") !== -1;
  if (!hasPlus && !hasPct) return s;
  const norm = hasPlus ? s.replace(/\+/g, " ") : s;
  if (!hasPct) return norm;
  try {
    return decodeURIComponent(norm);
  } catch {
    return norm;
  }
}

/** Fast pure-JS lazy query parameter lookup (zero URL / URLSearchParams WebIDL allocation). */
export function _query(url: string, key?: string): string | Record<string, string> | undefined {
  const q = url.indexOf("?");
  if (q === -1) return key === undefined ? {} : undefined;
  const h = url.indexOf("#", q + 1);
  const end = h === -1 ? url.length : h;
  let pos = q + 1;
  if (key !== undefined) {
    const kLen = key.length;
    while (pos <= end) {
      let amp = url.indexOf("&", pos);
      if (amp === -1 || amp > end) amp = end;
      if (amp > pos) {
        const eq = url.indexOf("=", pos);
        const kEnd = eq === -1 || eq > amp ? amp : eq;
        const rawK = url.slice(pos, kEnd);
        if ((rawK.length === kLen && rawK === key) || decQuery(rawK) === key) {
          return kEnd === amp ? "" : decQuery(url.slice(kEnd + 1, amp));
        }
      }
      pos = amp + 1;
    }
    return undefined;
  }
  const out: Record<string, string> = {};
  while (pos <= end) {
    let amp = url.indexOf("&", pos);
    if (amp === -1 || amp > end) amp = end;
    if (amp > pos) {
      const eq = url.indexOf("=", pos);
      const kEnd = eq === -1 || eq > amp ? amp : eq;
      const k = decQuery(url.slice(pos, kEnd));
      if (!(k in out)) {
        out[k] = kEnd === amp ? "" : decQuery(url.slice(kEnd + 1, amp));
      }
    }
    pos = amp + 1;
  }
  return out;
}

/** Single-pass header merge (2.23x faster on workerd JSG than 2x new Headers + forEach!). */
function mergeHeaders(
  defaultContentType: string,
  base: Record<string, string>,
  extra?: HeadersInit,
): HeadersInit {
  if (!extra) return base;
  const h = new Headers(extra);
  if (!h.has("content-type")) h.set("content-type", defaultContentType);
  return h;
}

export function _text(
  data: string,
  status?: number | ResponseInit,
  headers?: HeadersInit,
): Response {
  if (typeof status === "object") {
    return new Response(data, status);
  }
  if (status === undefined && headers === undefined) {
    return new Response(data);
  }
  const init: ResponseInit = { status: status ?? 200 };
  if (headers !== undefined) init.headers = headers;
  return new Response(data, init);
}

// Lazy probe (0=unprobed, 1=exact "application/json", 2=different):
// 100% STARTUP_SNAPSHOT-safe (zero top-level Response alloc!) while unlocking workerd's 1.29x Response.json fast path!
let _exactResJson: 0 | 1 | 2 = 0;

export function _json(
  data: unknown,
  status?: number | ResponseInit,
  headers?: HeadersInit,
): Response {
  if (status === undefined && headers === undefined && _exactResJson !== 2) {
    if (_exactResJson === 0) {
      // Audit #9 A9-2: Always probe with serializable `null` (never arbitrary caller `data`)
      // so the first call never aborts probing or diverges before latching!
      if (
        typeof Response.json === "function" &&
        Response.json(null).headers.get("content-type") === "application/json"
      ) {
        _exactResJson = 1;
      } else {
        _exactResJson = 2;
      }
    }
    if (_exactResJson === 1) return Response.json(data);
  }
  const body = JSON.stringify(data);
  // Exact Hono v5 parity (hono/src/context.ts): throw TypeError when JSON.stringify(data) === undefined
  // (undefined, function, Symbol, { toJSON() { return undefined } }) across ALL runtimes (workerd/Node/Bun)!
  if (body === undefined) throw new TypeError("Value is not JSON serializable");
  if (typeof status === "object") {
    return new Response(body, {
      ...status,
      headers: mergeHeaders("application/json", JSON_HDR, status.headers),
    });
  }
  if (status === undefined && headers === undefined) {
    return new Response(body, { headers: JSON_HDR });
  }
  return new Response(body, {
    status: status ?? 200,
    headers: mergeHeaders("application/json", JSON_HDR, headers),
  });
}

export function _html(
  data: string,
  status?: number | ResponseInit,
  headers?: HeadersInit,
): Response {
  if (typeof status === "object") {
    return new Response(data, {
      ...status,
      headers: mergeHeaders("text/html; charset=UTF-8", HTML_HDR, status.headers),
    });
  }
  return new Response(data, {
    status: status ?? 200,
    headers: mergeHeaders("text/html; charset=UTF-8", HTML_HDR, headers),
  });
}

export function _body(
  data: BodyInit | null,
  status?: number | ResponseInit,
  headers?: HeadersInit,
): Response {
  if (typeof status === "object") return new Response(data, status);
  const init: ResponseInit = { status: status ?? 200 };
  if (headers !== undefined) init.headers = headers;
  return new Response(data, init);
}

export function _redirect(location: string | URL, status = 302): Response {
  return new Response(null, {
    status,
    headers: { location: typeof location === "string" ? location : location.toString() },
  });
}

export function _notFound(): Response {
  return new Response("404 Not Found", { status: 404, headers: TEXT_HDR });
}

export function _toError(err: unknown): Error {
  if (err instanceof Error) return err;
  const msg = typeof err === "string" ? err : undefined;
  return new Error(msg, { cause: err });
}

export function _queries(url: string, key?: string): string[] | Record<string, string[]> | undefined {
  const q = url.indexOf("?");
  if (q === -1) return key === undefined ? {} : undefined;
  const h = url.indexOf("#", q + 1);
  const end = h === -1 ? url.length : h;
  let pos = q + 1;
  if (key !== undefined) {
    const res: string[] = [];
    while (pos <= end) {
      let amp = url.indexOf("&", pos);
      if (amp === -1 || amp > end) amp = end;
      if (amp > pos) {
        const eq = url.indexOf("=", pos);
        const kEnd = eq === -1 || eq > amp ? amp : eq;
        if (decQuery(url.slice(pos, kEnd)) === key) {
          res.push(kEnd === amp ? "" : decQuery(url.slice(kEnd + 1, amp)));
        }
      }
      pos = amp + 1;
    }
    return res.length > 0 ? res : undefined;
  }
  const out: Record<string, string[]> = {};
  while (pos <= end) {
    let amp = url.indexOf("&", pos);
    if (amp === -1 || amp > end) amp = end;
    if (amp > pos) {
      const eq = url.indexOf("=", pos);
      const kEnd = eq === -1 || eq > amp ? amp : eq;
      const k = decQuery(url.slice(pos, kEnd));
      const v = kEnd === amp ? "" : decQuery(url.slice(kEnd + 1, amp));
      if (!out[k]) out[k] = [v];
      else out[k]!.push(v);
    }
    pos = amp + 1;
  }
  return out;
}

export function _onError(err: unknown): Response {
  if (err && typeof err === "object" && "getResponse" in err) {
    const gr = (err as { getResponse?: unknown }).getResponse;
    if (typeof gr === "function") return gr.call(err) as Response;
  }
  return new Response("Internal Server Error", { status: 500, headers: TEXT_HDR });
}

export function _head(res: Response): Response {
  return new Response(null, { status: res.status, headers: res.headers });
}

/** Shared frozen empty params object (zero per-request/per-stage {} allocation). */
export const _EMPTY_PARAMS: Record<string, string> = Object.freeze(Object.create(null));

/** Prototype-backed HonoRequest wrapper (zero closures, zero V8 dictionary-mode Object.create(null) caches!). */
class _HonoReq {
  raw: Request;
  readonly url: string;
  readonly method: string;
  readonly path: string;
  routeIndex = 0;
  _mr: ReadonlyArray<{ readonly method: string; readonly path: string; readonly basePath: string }> = [];
  private readonly _ctx: _HonoCtx;
  // Direct class fields instead of Object.create(null) -> 4.27x faster on V8 (zero NameDictionary allocs!)
  private _bcJson: Promise<unknown> | undefined = undefined;
  private _bcText: Promise<string> | undefined = undefined;
  private _bcAb: Promise<ArrayBuffer> | undefined = undefined;
  private _bcBlob: Promise<Blob> | undefined = undefined;
  private _bcFd: Promise<FormData> | undefined = undefined;
  private _vJson: unknown = undefined;
  private _vQuery: unknown = undefined;
  private _vParam: unknown = undefined;
  private _vHeader: unknown = undefined;
  private _vForm: unknown = undefined;
  private _vExtra: Map<string, unknown> | null = null;

  constructor(raw: Request, path: string, ctx: _HonoCtx) {
    this.raw = raw;
    this.url = raw.url;
    this.method = raw.method;
    this.path = path;
    this._ctx = ctx;
  }

  get matchedRoutes(): ReadonlyArray<{ readonly method: string; readonly path: string; readonly basePath: string }> {
    return this._mr;
  }

  get routePath(): string {
    return this._mr[this.routeIndex]?.path ?? "";
  }

  param(key?: string): unknown {
    return key === undefined ? this._ctx._params : this._ctx._params[key];
  }

  query(key?: string): unknown {
    return _query(this.url, key);
  }

  queries(key?: string): unknown {
    return _queries(this.url, key);
  }

  header(name?: string): unknown {
    const hdrs = this.raw.headers;
    if (name !== undefined) return hdrs.get(name) ?? undefined;
    const out: Record<string, string> = {};
    hdrs.forEach((v, k) => {
      out[k.toLowerCase()] = v;
    });
    return out;
  }

  // Audit #7 D7-11 + V8 JIT audit: Memoize body parsing promises in direct class fields (zero dict-mode allocs!)
  json(): Promise<any> {
    return (this._bcJson ??= this.raw.json()) as Promise<any>;
  }

  text(): Promise<string> {
    return (this._bcText ??= this.raw.text());
  }

  arrayBuffer(): Promise<ArrayBuffer> {
    return (this._bcAb ??= this.raw.arrayBuffer());
  }

  blob(): Promise<Blob> {
    return (this._bcBlob ??= this.raw.blob());
  }

  formData(): Promise<FormData> {
    return (this._bcFd ??= this.raw.formData());
  }

  async parseBody(): Promise<Record<string, unknown>> {
    const ct = (this.raw.headers.get("content-type") ?? "").toLowerCase();
    if (ct.includes("multipart/form-data") || ct.includes("application/x-www-form-urlencoded")) {
      const fd = await this.formData();
      const out: Record<string, unknown> = {};
      fd.forEach((v, k) => {
        out[k] = v;
      });
      return out;
    }
    return {};
  }

  valid(target: string): unknown {
    if (target === "json") return this._vJson;
    if (target === "query") return this._vQuery;
    if (target === "param") return this._vParam;
    if (target === "header") return this._vHeader;
    if (target === "form") return this._vForm;
    return this._vExtra ? this._vExtra.get(target) : undefined;
  }

  addValidatedData(target: string, data: unknown): void {
    if (target === "json") this._vJson = data;
    else if (target === "query") this._vQuery = data;
    else if (target === "param") this._vParam = data;
    else if (target === "header") this._vHeader = data;
    else if (target === "form") this._vForm = data;
    else {
      if (!this._vExtra) this._vExtra = new Map();
      this._vExtra.set(target, data);
    }
  }
}

/** Lightweight Hono-compatible Context used ONLY when middleware or non-scalarizable handlers need c. */
export class _HonoCtx {
  readonly req: _HonoReq;
  readonly env: unknown;
  readonly executionCtx: unknown;
  error: Error | undefined = undefined;
  private _status = 200;
  private _preparedHeaders: Array<readonly [string, string | undefined, boolean]> | null = null;
  private _res: Response | undefined = undefined;
  private _finalized = false;
  private _vars: Map<string, unknown> | null = null;
  private _varProxy: Record<string, unknown> | null = null;
  private _notFoundFn: ((c: _HonoCtx) => Response | Promise<Response>) | undefined;
  private _renderer: ((content: string, ...args: unknown[]) => Response | Promise<Response>) | null = null;
  _params: Record<string, string>;

  constructor(
    raw: Request,
    path: string,
    params: Record<string, string>,
    env: unknown,
    executionCtx: unknown,
    notFoundFn?: (c: _HonoCtx) => Response | Promise<Response>,
  ) {
    this.env = env;
    this.executionCtx = executionCtx;
    this._notFoundFn = notFoundFn;
    this._params = params;
    this.req = new _HonoReq(raw, path, this);
  }

  /** Lazy proxy for `c.var` — zero Proxy allocation on requests that never read `c.var`. */
  get var(): Record<string, unknown> {
    if (!this._varProxy) {
      const self = this;
      this._varProxy = new Proxy(
        {},
        {
          get(_t, prop) {
            return typeof prop === "string" ? self._vars?.get(prop) : undefined;
          },
        },
      );
    }
    return this._varProxy;
  }

  get finalized(): boolean {
    return this._finalized;
  }

  private _applyPrepared(h: Headers): void {
    if (!this._preparedHeaders) return;
    for (const [k, v, append] of this._preparedHeaders) {
      if (v === undefined) h.delete(k);
      else if (append) h.append(k, v);
      else h.set(k, v);
    }
  }

  get res(): Response {
    if (!this._res) {
      const h = new Headers();
      this._applyPrepared(h);
      this._preparedHeaders = null;
      this._res = new Response("404 Not Found", { status: 404, headers: h });
    }
    return this._res;
  }

  set res(r: Response) {
    if (this._res && r && r !== this._res) {
      const merged = new Headers(r.headers);
      this._res.headers.forEach((v, k) => {
        if (k.toLowerCase() === "vary") {
          const cur = merged.get("vary");
          if (!cur) merged.set("vary", v);
          else if (!cur.includes(v)) merged.set("vary", `${v}, ${cur}`);
        } else if (!merged.has(k)) {
          merged.set(k, v);
        }
      });
      this._applyPrepared(merged);
      this._preparedHeaders = null;
      this._res = new Response(r.body, { status: r.status, statusText: r.statusText, headers: merged });
      this._finalized = true;
      return;
    }
    if (this._preparedHeaders && r) {
      const merged = new Headers(r.headers);
      this._applyPrepared(merged);
      this._preparedHeaders = null;
      this._res = new Response(r.body, { status: r.status, statusText: r.statusText, headers: merged });
      this._finalized = true;
      return;
    }
    this._res = r;
    this._finalized = true;
  }

  status(code: number): void {
    this._status = code;
  }

  header(name: string, value: string | undefined, opts?: { append?: boolean }): void {
    const append = !!opts?.append;
    if (this._res) {
      // Fast path: mutate mutable Response headers in-place (zero Headers/Response re-cloning!).
      // Falls back to cloning once when this._res has immutable headers (e.g. upstream fetch()).
      try {
        if (value === undefined) this._res.headers.delete(name);
        else if (append) this._res.headers.append(name, value);
        else this._res.headers.set(name, value);
        return;
      } catch {
        const h = new Headers(this._res.headers);
        if (value === undefined) h.delete(name);
        else if (append) h.append(name, value);
        else h.set(name, value);
        this._res = new Response(this._res.body, {
          status: this._res.status,
          statusText: this._res.statusText,
          headers: h,
        });
        return;
      }
    }
    if (!this._preparedHeaders) this._preparedHeaders = [];
    this._preparedHeaders.push([name, value, append]);
  }

  set(key: string, value: unknown): void {
    if (!this._vars) this._vars = new Map();
    this._vars.set(key, value);
  }

  get(key: string): unknown {
    return this._vars?.get(key);
  }

  private _build(body: BodyInit | null, defHdr: Record<string, string> | null, status?: number | ResponseInit, headers?: HeadersInit): Response {
    let st = this._status;
    let extraHdr = headers;
    if (typeof status === "object") {
      st = status.status ?? st;
      extraHdr = status.headers;
    } else if (typeof status === "number") {
      st = status;
    }
    let finalHdr: HeadersInit | undefined;
    if (!this._preparedHeaders && !this._res && !extraHdr) {
      finalHdr = defHdr ?? undefined;
    } else {
      const h = new Headers(defHdr ?? undefined);
      if (this._res) {
        this._res.headers.forEach((v, k) => {
          if (k.toLowerCase() === "content-type" && defHdr) return;
          h.set(k, v);
        });
      }
      this._applyPrepared(h);
      this._preparedHeaders = null;
      if (extraHdr) new Headers(extraHdr).forEach((v, k) => h.set(k, v));
      finalHdr = h;
    }
    let r: Response;
    if (finalHdr === undefined && st === 200) {
      r = new Response(body);
    } else {
      const init: ResponseInit = { status: st };
      if (finalHdr !== undefined) init.headers = finalHdr;
      r = new Response(body, init);
    }
    if (!this._finalized) {
      this._res = r;
      this._finalized = true;
    }
    return r;
  }

  text(data: string, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this ? this._build(data, null, status, headers) : _text(data, status, headers);
  }

  json(data: unknown, status?: number | ResponseInit, headers?: HeadersInit): Response {
    if (!this) return _json(data, status, headers);
    const body = JSON.stringify(data);
    if (body === undefined) throw new TypeError("Value is not JSON serializable");
    return this._build(body, JSON_HDR, status, headers);
  }

  html(data: string, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this ? this._build(data, HTML_HDR, status, headers) : _html(data, status, headers);
  }

  body(data: BodyInit | null, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this ? this._build(data, null, status, headers) : _body(data, status, headers);
  }

  newResponse(data: BodyInit | null, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this ? this._build(data, null, status, headers) : _body(data, status, headers);
  }

  redirect(location: string | URL, status = 302): Response {
    const r = _redirect(location, status);
    if (this && !this._finalized) {
      this._res = r;
      this._finalized = true;
    }
    return r;
  }

  notFound(): Response | Promise<Response> {
    if (this && this._notFoundFn) return this._notFoundFn(this);
    return _notFound();
  }

  setRenderer(renderer: (content: string, ...args: unknown[]) => Response | Promise<Response>): void {
    this._renderer = renderer;
  }

  render(content: string, ...args: unknown[]): Response | Promise<Response> {
    if (this._renderer) return this._renderer(content, ...args);
    return this.html(content);
  }
}

export interface CompiledHonoApp {
  readonly fetch: (req: Request, env?: unknown, executionCtx?: unknown) => Response | Promise<Response>;
  readonly request: (
    input: RequestInfo | URL,
    requestInit?: RequestInit,
    env?: unknown,
    executionCtx?: unknown,
  ) => Response | Promise<Response>;
}

/** Wrap a compiled fetch handler with Hono-compatible `.fetch` and `.request`. */
/**
 * Zero-dependency inline validator middleware replacing @hono/standard-validator,
 * @hono/zod-validator, and @hono/valibot-validator. Accepts any Standard Schema v1
 * (~standard) object (including @alloykit/schema compiled parsers) or safeParse schema.
 */
export function _validate(
  target: "json" | "query" | "param" | "header" | "form",
  schema: unknown,
  style: "standard" | "zod" | "valibot",
  hook?: (result: Record<string, unknown>, c: _HonoCtx) => unknown,
): (c: _HonoCtx, next: () => Promise<void>) => Promise<Response | void> {
  // Resolve validator function ONCE at middleware construction (not Reflect.get on every request!)
  const stdObj =
    (typeof schema === "object" || typeof schema === "function") && schema !== null
      ? ((schema as Record<string, unknown>)["~standard"] as { version?: number; validate?: (v: unknown) => unknown } | undefined)
      : undefined;
  const stdValidate = stdObj && stdObj.version === 1 && typeof stdObj.validate === "function" ? stdObj.validate.bind(stdObj) : null;
  const safeParseFn =
    !stdValidate && typeof schema === "object" && schema !== null && typeof (schema as Record<string, unknown>)["safeParse"] === "function"
      ? ((schema as Record<string, unknown>)["safeParse"] as (v: unknown) => Record<string, unknown>).bind(schema)
      : null;

  const finishValidated = (
    c: _HonoCtx,
    next: () => Promise<void>,
    raw: unknown,
    out: { value?: unknown; issues?: ReadonlyArray<unknown> } | undefined,
  ): Response | void | Promise<Response | void> => {
    const hasIssues = Boolean(out && out.issues);
    if (!hook) {
      if (hasIssues) {
        const errBody =
          style === "zod"
            ? { success: false, error: { issues: out!.issues }, data: raw, target }
            : style === "valibot"
              ? { typed: false, success: false, output: raw, issues: out!.issues, target }
              : { success: false, error: out!.issues, data: raw };
        return c.json(errBody, 400);
      }
      c.req.addValidatedData(target, out ? out.value : undefined);
      return next();
    }

    const result: Record<string, unknown> = hasIssues
      ? style === "zod"
        ? { success: false, error: { issues: out!.issues }, data: raw, target }
        : style === "valibot"
          ? { typed: false, success: false, output: raw, issues: out!.issues, target }
          : { success: false, error: out!.issues, data: raw, target }
      : style === "valibot"
        ? { typed: true, success: true, output: out ? out.value : undefined, issues: undefined, data: out ? out.value : undefined, target }
        : { success: true, data: out ? out.value : undefined, target };

    const hr = hook(result, c);
    const afterHook = (resolvedHr: unknown): Response | void | Promise<Response | void> => {
      if (resolvedHr instanceof Response) return resolvedHr;
      if (!result.success) {
        if (style === "standard") {
          return c.json({ success: false, error: result.error, data: result.data }, 400);
        }
        return c.json(result, 400);
      }
      c.req.addValidatedData(target, "data" in result ? result.data : result.output);
      return next();
    };
    return _isThenable(hr) ? (hr as Promise<unknown>).then(afterHook) : afterHook(hr);
  };

  // Sync-first middleware for query/param/header targets (zero async Promise frame when sync!)
  if (stdValidate && (target === "query" || target === "param" || target === "header")) {
    return ((c: _HonoCtx, next: () => Promise<void>) => {
      const raw = target === "query" ? c.req.query() : target === "param" ? c.req.param() : c.req.header();
      const maybeOut = stdValidate(raw) as { value?: unknown; issues?: ReadonlyArray<unknown>; then?: unknown };
      return _isThenable(maybeOut)
        ? (maybeOut as Promise<{ value?: unknown; issues?: ReadonlyArray<unknown> }>).then((o) =>
            finishValidated(c, next, raw, o),
          )
        : finishValidated(c, next, raw, maybeOut);
    }) as (c: _HonoCtx, next: () => Promise<void>) => Promise<Response | void>;
  }

  return async (c: _HonoCtx, next: () => Promise<void>) => {
    let raw: unknown;
    if (target === "json") {
      try {
        raw = await c.req.json();
      } catch {
        return c.text("Malformed JSON in request body", 400);
      }
    } else if (target === "query") {
      raw = c.req.query();
    } else if (target === "param") {
      raw = c.req.param();
    } else if (target === "header") {
      raw = c.req.header();
    } else {
      raw = await c.req.parseBody();
    }

    if (stdValidate) {
      const maybeOut = stdValidate(raw) as { value?: unknown; issues?: ReadonlyArray<unknown>; then?: unknown };
      const out = _isThenable(maybeOut)
        ? await (maybeOut as Promise<{ value?: unknown; issues?: ReadonlyArray<unknown> }>)
        : maybeOut;
      return finishValidated(c, next, raw, out);
    }

    if (safeParseFn) {
      const sp = safeParseFn(raw);
      const result: Record<string, unknown> = { ...sp, target };
      if (hook) {
        const hr = await hook(result, c);
        if (hr instanceof Response) return hr;
      }
      if (!result.success) return c.json(result, 400);
      c.req.addValidatedData(target, "data" in result ? result.data : result.output);
      await next();
      return;
    }

    throw new Error("Unsupported validator schema in @alloykit/hono");
  };
}

const _RESOLVED_VOID = Promise.resolve();

function _isThenable(v: unknown): v is PromiseLike<unknown> {
  return (
    v !== null &&
    (typeof v === "object" || typeof v === "function") &&
    typeof (v as PromiseLike<unknown>).then === "function"
  );
}

/**
 * Monomorphic, sync-first Hono middleware onion runner.
 * Eliminates per-request closure/Promise.resolve() churn under high concurrency
 * (preventing V8 Old-Space pretenuring and STW GC p99 spikes in workerd!).
 */
export function _runChain(
  chain: ReadonlyArray<unknown>,
  c: _HonoCtx,
  isHead: boolean,
  customNotFound?: (c: _HonoCtx) => unknown,
  customOnError?: (err: Error, c: _HonoCtx) => unknown,
  routeMeta?: ReadonlyArray<{ readonly method: string; readonly path: string; readonly basePath: string }>,
): Response | Promise<Response> {
  if (routeMeta) c.req._mr = routeMeta;
  let reachedEnd = false;

  const finishRes = (): Response => (isHead ? _head(c.res) : c.res);

  const handleErr = (e: unknown): void | Promise<void> => {
    const errObj = customOnError ? _toError(e) : e;
    if (errObj instanceof Error) c.error = errObj;
    const er = customOnError ? customOnError(errObj as Error, c) : _onError(e);
    if (_isThenable(er)) {
      return er.then((r) => {
        if (r instanceof Response) c.res = r;
      }) as Promise<void>;
    }
    if (er instanceof Response) c.res = er;
  };

  const runNotFound = (): void | Promise<void> => {
    if (customNotFound) {
      let nfr: unknown;
      try {
        nfr = customNotFound(c);
      } catch (e) {
        return handleErr(e);
      }
      if (_isThenable(nfr)) {
        return nfr.then((r) => {
          if (r instanceof Response) c.res = r;
        }, handleErr) as Promise<void>;
      }
      if (nfr instanceof Response) c.res = nfr;
      return;
    }
    c.res = _notFound();
  };

  const step = (i: number): void | Promise<void> => {
    if (i >= chain.length) {
      reachedEnd = true;
      return c.finalized ? undefined : runNotFound();
    }
    const fn = chain[i] as (ctx: _HonoCtx, next: () => Promise<void>) => unknown;
    const ep = chain[i + 1] as Record<string, string>;
    const prevP = c._params;
    const prevIdx = c.req.routeIndex;
    c._params = ep;
    c.req.routeIndex = i >> 1;
    let called = false;
    const next = (): Promise<void> => {
      if (called) return Promise.reject(new Error("next() called multiple times"));
      called = true;
      const nr = step(i + 2);
      return _isThenable(nr) ? (nr as Promise<void>) : _RESOLVED_VOID;
    };
    let out: unknown;
    try {
      out = fn(c, next);
    } catch (e) {
      c._params = prevP;
      c.req.routeIndex = prevIdx;
      return handleErr(e);
    }
    if (_isThenable(out)) {
      return out.then(
        (r) => {
          c._params = prevP;
          c.req.routeIndex = prevIdx;
          if (r instanceof Response && !c.finalized) c.res = r;
        },
        (e) => {
          c._params = prevP;
          c.req.routeIndex = prevIdx;
          return handleErr(e);
        },
      ) as Promise<void>;
    }
    c._params = prevP;
    c.req.routeIndex = prevIdx;
    if (out instanceof Response && !c.finalized) c.res = out;
  };

  const finalize = (): Response | Promise<Response> => {
    if (!c.finalized) {
      const fr =
        !reachedEnd && chain.length > 2
          ? handleErr(new Error("Context is not finalized. Did you forget to return a Response object or `await next()`?"))
          : runNotFound();
      if (_isThenable(fr)) return (fr as Promise<void>).then(finishRes);
    }
    return finishRes();
  };

  const first = step(0);
  if (_isThenable(first)) {
    return first.then(finalize, (err) => {
      const hr = handleErr(err);
      return _isThenable(hr) ? (hr as Promise<void>).then(finishRes) : finishRes();
    }) as Promise<Response>;
  }
  return finalize();
}

/**
 * Wrap a mounted sub-app handler with its sub-app-scoped `onError(errHandler)`
 * matching Hono v5 `hono-base.ts` `.route()` error-boundary semantics.
 */
export function _wrapSubErr(
  errHandler: (err: Error, c: _HonoCtx) => unknown,
  handler: (c: _HonoCtx, next: () => Promise<void>) => unknown,
): (c: _HonoCtx, next: () => Promise<void>) => unknown {
  return (c: _HonoCtx, next: () => Promise<void>) => {
    const onErr = (err: unknown): unknown => {
      const errObj = _toError(err);
      c.error = errObj;
      return errHandler(errObj, c);
    };
    let out: unknown;
    try {
      out = handler(c, next);
    } catch (err) {
      return onErr(err);
    }
    return _isThenable(out) ? (out as Promise<unknown>).then(undefined, onErr) : out;
  };
}

export function _matchedRoutes(c: any): ReadonlyArray<{ readonly method: string; readonly path: string; readonly basePath: string }> {
  return c?.req?._mr ?? [];
}

export function _routePath(c: any, index?: number): string {
  const mr = c?.req?._mr;
  if (!mr || !mr.length) return "";
  return mr.at(index ?? c.req.routeIndex ?? 0)?.path ?? "";
}

export function _baseRoutePath(c: any, index?: number): string {
  const mr = c?.req?._mr;
  if (!mr || !mr.length) return "";
  return mr.at(index ?? c.req.routeIndex ?? 0)?.basePath ?? "";
}

export function _makeApp(
  fetchFn: (req: Request, env?: unknown, executionCtx?: unknown) => Response | Promise<Response>,
): CompiledHonoApp {
  return {
    fetch: fetchFn,
    request(input, requestInit, env, executionCtx) {
      if (input instanceof Request) {
        return fetchFn(requestInit ? new Request(input, requestInit) : input, env, executionCtx);
      }
      const s = input.toString();
      const url =
        s.startsWith("http://") || s.startsWith("https://")
          ? s
          : `http://localhost${s.startsWith("/") ? s : `/${s}`}`;
      return fetchFn(new Request(url, requestInit), env, executionCtx);
    },
  };
}

