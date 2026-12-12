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

function mergeHeaders(
  base: Record<string, string>,
  extra?: HeadersInit,
): HeadersInit {
  if (!extra) return base;
  const h = new Headers(base);
  const incoming = new Headers(extra);
  incoming.forEach((v, k) => h.set(k, v));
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

export function _json(
  data: unknown,
  status?: number | ResponseInit,
  headers?: HeadersInit,
): Response {
  const body = JSON.stringify(data);
  if (typeof status === "object") {
    return new Response(body, {
      ...status,
      headers: mergeHeaders(JSON_HDR, status.headers),
    });
  }
  if (status === undefined && headers === undefined) {
    return new Response(body, { status: 200, headers: JSON_HDR });
  }
  return new Response(body, {
    status: status ?? 200,
    headers: mergeHeaders(JSON_HDR, headers),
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
      headers: mergeHeaders(HTML_HDR, status.headers),
    });
  }
  return new Response(data, {
    status: status ?? 200,
    headers: mergeHeaders(HTML_HDR, headers),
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

/** Lightweight Hono-compatible Context used ONLY when middleware or non-scalarizable handlers need c. */
export class _HonoCtx {
  readonly req: {
    raw: Request;
    readonly url: string;
    readonly method: string;
    readonly path: string;
    param: (key?: string) => unknown;
    query: (key?: string) => unknown;
    queries: (key?: string) => unknown;
    header: (name?: string) => unknown;
    json: () => Promise<unknown>;
    text: () => Promise<string>;
    arrayBuffer: () => Promise<ArrayBuffer>;
    blob: () => Promise<Blob>;
    formData: () => Promise<FormData>;
    parseBody: () => Promise<Record<string, unknown>>;
    valid: (target: string) => unknown;
    addValidatedData: (target: string, data: unknown) => void;
  };
  readonly env: unknown;
  readonly executionCtx: unknown;
  error: Error | undefined = undefined;
  private _status = 200;
  private _preparedHeaders: Array<readonly [string, string | undefined, boolean]> | null = null;
  private _res: Response | undefined = undefined;
  private _finalized = false;
  private _vars: Map<string, unknown> | null = null;
  private _valid: Record<string, unknown> | null = null;
  private _bodyCache: Record<string, Promise<unknown>> | null = null;
  private _notFoundFn: ((c: _HonoCtx) => Response | Promise<Response>) | undefined;
  private _renderer: (content: string, ...args: unknown[]) => Response | Promise<Response>;
  _params: Record<string, string>;
  readonly var: Record<string, unknown>;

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
    this._renderer = (content: string) => this.html(content);
    const url = raw.url;
    const self = this;
    this.req = {
      raw,
      url,
      method: raw.method,
      path,
      param: (key?: string) => (key === undefined ? self._params : self._params[key]),
      query: (key?: string) => _query(url, key),
      queries: (key?: string) => _queries(url, key),
      header: (name?: string) => {
        const hdrs = self.req.raw.headers;
        if (name !== undefined) return hdrs.get(name) ?? undefined;
        const out: Record<string, string> = {};
        hdrs.forEach((v, k) => {
          out[k.toLowerCase()] = v;
        });
        return out;
      },
      // Audit #7 D7-11: Memoize body parsing promises identically to HonoRequest.bodyCache
      // so zValidator("json", S) / middleware + handler `await c.req.json()` never throws ERR_BODY_ALREADY_USED!
      json: () => {
        if (!self._bodyCache) self._bodyCache = Object.create(null);
        return (self._bodyCache!["json"] ??= self.req.raw.json()) as Promise<any>;
      },
      text: () => {
        if (!self._bodyCache) self._bodyCache = Object.create(null);
        return (self._bodyCache!["text"] ??= self.req.raw.text()) as Promise<string>;
      },
      arrayBuffer: () => {
        if (!self._bodyCache) self._bodyCache = Object.create(null);
        return (self._bodyCache!["arrayBuffer"] ??= self.req.raw.arrayBuffer()) as Promise<ArrayBuffer>;
      },
      blob: () => {
        if (!self._bodyCache) self._bodyCache = Object.create(null);
        return (self._bodyCache!["blob"] ??= self.req.raw.blob()) as Promise<Blob>;
      },
      formData: () => {
        if (!self._bodyCache) self._bodyCache = Object.create(null);
        return (self._bodyCache!["formData"] ??= self.req.raw.formData()) as Promise<FormData>;
      },
      parseBody: async () => {
        const ct = (self.req.raw.headers.get("content-type") ?? "").toLowerCase();
        if (ct.includes("multipart/form-data") || ct.includes("application/x-www-form-urlencoded")) {
          const fd = await self.req.formData();
          const out: Record<string, unknown> = {};
          fd.forEach((v, k) => {
            out[k] = v;
          });
          return out;
        }
        return {};
      },
      valid: (target: string) => (self._valid ? self._valid[target] : undefined),
      addValidatedData: (target: string, data: unknown) => {
        if (!self._valid) self._valid = Object.create(null) as Record<string, unknown>;
        self._valid[target] = data;
      },
    };
    this.var = new Proxy(
      {},
      {
        get(_t, prop) {
          return typeof prop === "string" ? self._vars?.get(prop) : undefined;
        },
      },
    );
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

  text = (data: string, status?: number | ResponseInit, headers?: HeadersInit): Response => {
    return this._build(data, null, status, headers);
  };

  json = (data: unknown, status?: number | ResponseInit, headers?: HeadersInit): Response => {
    return this._build(JSON.stringify(data), JSON_HDR, status, headers);
  };

  html = (data: string, status?: number | ResponseInit, headers?: HeadersInit): Response => {
    return this._build(data, HTML_HDR, status, headers);
  };

  body = (data: BodyInit | null, status?: number | ResponseInit, headers?: HeadersInit): Response => {
    return this._build(data, null, status, headers);
  };

  newResponse = (data: BodyInit | null, status?: number | ResponseInit, headers?: HeadersInit): Response => {
    return this._build(data, null, status, headers);
  };

  redirect = (location: string | URL, status = 302): Response => {
    const r = _redirect(location, status);
    if (!this._finalized) {
      this._res = r;
      this._finalized = true;
    }
    return r;
  };

  notFound = (): Response | Promise<Response> => {
    if (this._notFoundFn) return this._notFoundFn(this);
    return _notFound();
  };

  setRenderer = (renderer: (content: string, ...args: unknown[]) => Response | Promise<Response>): void => {
    this._renderer = renderer;
  };

  render = (content: string, ...args: unknown[]): Response | Promise<Response> => {
    return this._renderer(content, ...args);
  };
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

    let result: Record<string, unknown>;
    const std =
      (typeof schema === "object" || typeof schema === "function") && schema !== null
        ? (Reflect.get(schema, "~standard") as { version?: number; validate?: (v: unknown) => unknown } | undefined)
        : undefined;

    if (std && std.version === 1 && typeof std.validate === "function") {
      const out = (await std.validate(raw)) as { value?: unknown; issues?: ReadonlyArray<unknown> };
      if (out && out.issues) {
        result =
          style === "zod"
            ? { success: false, error: { issues: out.issues }, data: raw, target }
            : style === "valibot"
              ? { typed: false, success: false, output: raw, issues: out.issues, target }
              : { success: false, error: out.issues, data: raw, target };
      } else {
        const val = out ? out.value : undefined;
        result =
          style === "valibot"
            ? { typed: true, success: true, output: val, issues: undefined, data: val, target }
            : { success: true, data: val, target };
      }
    } else if (typeof schema === "object" && schema !== null && typeof Reflect.get(schema, "safeParse") === "function") {
      const sp = Reflect.apply(Reflect.get(schema, "safeParse") as (...a: unknown[]) => unknown, schema, [raw]) as Record<string, unknown>;
      result = { ...sp, target };
    } else {
      throw new Error("Unsupported validator schema in @alloykit/hono");
    }

    if (hook) {
      const hr = await hook(result, c);
      if (hr instanceof Response) return hr;
    }

    if (!result.success) {
      return c.json(result, 400);
    }

    const validData = "data" in result ? result.data : result.output;
    c.req.addValidatedData(target, validData);
    await next();
  };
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

