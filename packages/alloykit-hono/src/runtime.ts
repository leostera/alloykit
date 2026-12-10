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
    readonly raw: Request;
    readonly url: string;
    readonly method: string;
    readonly path: string;
    param: (key?: string) => unknown;
    query: (key?: string) => unknown;
    header: (name?: string) => unknown;
    json: () => Promise<unknown>;
    text: () => Promise<string>;
    arrayBuffer: () => Promise<ArrayBuffer>;
    blob: () => Promise<Blob>;
    formData: () => Promise<FormData>;
  };
  readonly env: unknown;
  readonly executionCtx: unknown;
  private _status = 200;
  private _headers: Headers | null = null;
  private _res: Response | undefined = undefined;
  private _vars: Map<string, unknown> | null = null;
  readonly var: Record<string, unknown>;

  constructor(
    raw: Request,
    path: string,
    params: Record<string, string>,
    env: unknown,
    executionCtx: unknown,
  ) {
    this.env = env;
    this.executionCtx = executionCtx;
    const url = raw.url;
    this.req = {
      raw,
      url,
      method: raw.method,
      path,
      param: (key?: string) => (key === undefined ? params : params[key]),
      query: (key?: string) => _query(url, key),
      header: (name?: string) => {
        if (name !== undefined) return raw.headers.get(name) ?? undefined;
        const out: Record<string, string> = {};
        raw.headers.forEach((v, k) => {
          out[k.toLowerCase()] = v;
        });
        return out;
      },
      json: () => raw.json(),
      text: () => raw.text(),
      arrayBuffer: () => raw.arrayBuffer(),
      blob: () => raw.blob(),
      formData: () => raw.formData(),
    };
    const self = this;
    this.var = new Proxy(
      {},
      {
        get(_t, prop) {
          return typeof prop === "string" ? self._vars?.get(prop) : undefined;
        },
      },
    );
  }

  get res(): Response {
    if (!this._res) this._res = _notFound();
    return this._res;
  }

  set res(r: Response) {
    if (this._headers && r) {
      const merged = new Headers(r.headers);
      this._headers.forEach((v, k) => {
        if (!merged.has(k)) merged.set(k, v);
      });
      this._res = new Response(r.body, { status: r.status, statusText: r.statusText, headers: merged });
      return;
    }
    this._res = r;
  }

  status(code: number): void {
    this._status = code;
  }

  header(name: string, value: string | undefined, opts?: { append?: boolean }): void {
    if (this._res) {
      const h = new Headers(this._res.headers);
      if (value === undefined) h.delete(name);
      else if (opts?.append) h.append(name, value);
      else h.set(name, value);
      this._res = new Response(this._res.body, {
        status: this._res.status,
        statusText: this._res.statusText,
        headers: h,
      });
      return;
    }
    if (!this._headers) this._headers = new Headers();
    if (value === undefined) this._headers.delete(name);
    else if (opts?.append) this._headers.append(name, value);
    else this._headers.set(name, value);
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
    if (!this._headers && !extraHdr) {
      finalHdr = defHdr ?? undefined;
    } else {
      const h = new Headers(defHdr ?? undefined);
      if (this._headers) this._headers.forEach((v, k) => h.set(k, v));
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
    this._res = r;
    return r;
  }

  text(data: string, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this._build(data, null, status, headers);
  }

  json(data: unknown, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this._build(JSON.stringify(data), JSON_HDR, status, headers);
  }

  html(data: string, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this._build(data, HTML_HDR, status, headers);
  }

  body(data: BodyInit | null, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this._build(data, null, status, headers);
  }

  newResponse(data: BodyInit | null, status?: number | ResponseInit, headers?: HeadersInit): Response {
    return this._build(data, null, status, headers);
  }

  redirect(location: string | URL, status = 302): Response {
    const r = _redirect(location, status);
    this._res = r;
    return r;
  }

  notFound(): Response {
    return _notFound();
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

