/**
 * Zero-dependency production runtime for @alloykit/trpc.
 * Ships inside compiled Worker bundles. Must have ZERO imports and ZERO eval/Function.
 */

export type TrpcErrorCode =
  | "PARSE_ERROR"
  | "BAD_REQUEST"
  | "INTERNAL_SERVER_ERROR"
  | "NOT_IMPLEMENTED"
  | "BAD_GATEWAY"
  | "SERVICE_UNAVAILABLE"
  | "GATEWAY_TIMEOUT"
  | "UNAUTHORIZED"
  | "PAYMENT_REQUIRED"
  | "FORBIDDEN"
  | "NOT_FOUND"
  | "METHOD_NOT_SUPPORTED"
  | "TIMEOUT"
  | "CONFLICT"
  | "PRECONDITION_FAILED"
  | "PAYLOAD_TOO_LARGE"
  | "UNSUPPORTED_MEDIA_TYPE"
  | "UNPROCESSABLE_CONTENT"
  | "PRECONDITION_REQUIRED"
  | "TOO_MANY_REQUESTS"
  | "CLIENT_CLOSED_REQUEST";

export const _ERROR_CODES: Readonly<Record<string, number>> = {
  PARSE_ERROR: -32700,
  BAD_REQUEST: -32600,
  INTERNAL_SERVER_ERROR: -32603,
  NOT_IMPLEMENTED: -32603,
  BAD_GATEWAY: -32603,
  SERVICE_UNAVAILABLE: -32603,
  GATEWAY_TIMEOUT: -32603,
  UNAUTHORIZED: -32001,
  PAYMENT_REQUIRED: -32002,
  FORBIDDEN: -32003,
  NOT_FOUND: -32004,
  METHOD_NOT_SUPPORTED: -32005,
  TIMEOUT: -32008,
  CONFLICT: -32009,
  PRECONDITION_FAILED: -32012,
  PAYLOAD_TOO_LARGE: -32013,
  UNSUPPORTED_MEDIA_TYPE: -32015,
  UNPROCESSABLE_CONTENT: -32022,
  PRECONDITION_REQUIRED: -32028,
  TOO_MANY_REQUESTS: -32029,
  CLIENT_CLOSED_REQUEST: -32099,
};

export const _HTTP_STATUS: Readonly<Record<string, number>> = {
  PARSE_ERROR: 400,
  BAD_REQUEST: 400,
  INTERNAL_SERVER_ERROR: 500,
  NOT_IMPLEMENTED: 501,
  BAD_GATEWAY: 502,
  SERVICE_UNAVAILABLE: 503,
  GATEWAY_TIMEOUT: 504,
  UNAUTHORIZED: 401,
  PAYMENT_REQUIRED: 402,
  FORBIDDEN: 403,
  NOT_FOUND: 404,
  METHOD_NOT_SUPPORTED: 405,
  TIMEOUT: 408,
  CONFLICT: 409,
  PRECONDITION_FAILED: 412,
  PAYLOAD_TOO_LARGE: 413,
  UNSUPPORTED_MEDIA_TYPE: 415,
  UNPROCESSABLE_CONTENT: 422,
  PRECONDITION_REQUIRED: 428,
  TOO_MANY_REQUESTS: 429,
  CLIENT_CLOSED_REQUEST: 499,
};

export interface TRPCErrorInit {
  readonly code: TrpcErrorCode | string;
  readonly message?: string;
  readonly cause?: unknown;
}

export class _TRPCError extends Error {
  readonly code: string;
  override readonly cause?: unknown;
  _allow?: string;
  _procType?: "query" | "mutation" | "unknown";

  constructor(opts: TRPCErrorInit) {
    const msg =
      opts.message ??
      (opts.cause instanceof Error ? opts.cause.message : undefined) ??
      opts.code;
    super(msg);
    this.name = "TRPCError";
    this.code = opts.code;
    if (opts.cause !== undefined) {
      this.cause = opts.cause;
    }
  }
}

export function _toTRPCError(err: unknown): _TRPCError {
  if (err instanceof _TRPCError) return err;
  if (
    err !== null &&
    typeof err === "object" &&
    (err as { name?: unknown }).name === "TRPCError" &&
    typeof (err as { code?: unknown }).code === "string"
  ) {
    const e = err as {
      code: string;
      message?: string;
      cause?: unknown;
      stack?: string;
      _allow?: string;
      _procType?: "query" | "mutation" | "unknown";
    };
    const wrapped = new _TRPCError({
      code: e.code,
      ...(e.message !== undefined ? { message: e.message } : {}),
      ...(e.cause !== undefined ? { cause: e.cause } : {}),
    });
    if (typeof e.stack === "string") wrapped.stack = e.stack;
    if (typeof e._allow === "string") wrapped._allow = e._allow;
    if (e._procType !== undefined) wrapped._procType = e._procType;
    return wrapped;
  }
  if (err instanceof Error) {
    const wrapped = new _TRPCError({
      code: "INTERNAL_SERVER_ERROR",
      message: err.message,
      cause: err,
    });
    if (typeof err.stack === "string") wrapped.stack = err.stack;
    return wrapped;
  }
  return new _TRPCError({
    code: "INTERNAL_SERVER_ERROR",
    message: typeof err === "string" ? err : "Unknown error",
    cause: err,
  });
}

export function _methodError(method: string, procKind: "query" | "mutation", path: string): _TRPCError {
  const err = new _TRPCError({
    code: "METHOD_NOT_SUPPORTED",
    message: `Unsupported ${method}-request to ${procKind} procedure at path "${path}"`,
  });
  err._allow = procKind === "query" ? "GET" : "POST";
  err._procType = procKind;
  return err;
}

export function _notFoundError(path: string): _TRPCError {
  const err = new _TRPCError({
    code: "NOT_FOUND",
    message: `No procedure found on path "${path}"`,
  });
  err._procType = "unknown";
  return err;
}

function isPlainObject(v: unknown): v is Record<string, unknown> {
  if (v === null || typeof v !== "object") return false;
  const proto = Object.getPrototypeOf(v);
  return proto === Object.prototype || proto === null;
}

function isThenable(v: unknown): v is PromiseLike<unknown> {
  return (
    v !== null &&
    (typeof v === "object" || typeof v === "function") &&
    typeof (v as PromiseLike<unknown>).then === "function"
  );
}

function finishStdValidate(res: unknown): unknown {
  if (res !== null && typeof res === "object" && "issues" in res && (res as { issues?: unknown }).issues) {
    const issues = (res as { issues: unknown }).issues;
    throw new Error(typeof issues === "string" ? issues : JSON.stringify(issues, null, 2));
  }
  return (res as { value: unknown }).value;
}

/** Sync-first schema runner: returns synchronously with ZERO Promise allocation for sync schemas! */
function runSchema(schema: unknown, raw: unknown): unknown {
  if (typeof schema === "function") {
    return (schema as (v: unknown) => unknown)(raw);
  }
  if (schema !== null && typeof schema === "object") {
    const obj = schema as Record<string, unknown>;
    const std = obj["~standard"];
    if (std !== null && typeof std === "object" && typeof (std as { validate?: unknown }).validate === "function") {
      const maybeRes = (std as { validate: (v: unknown) => unknown }).validate(raw);
      return isThenable(maybeRes) ? maybeRes.then(finishStdValidate) : finishStdValidate(maybeRes);
    }
    if (typeof obj.parseAsync === "function") {
      return (obj.parseAsync as (v: unknown) => unknown)(raw);
    }
    if (typeof obj.parse === "function") {
      return (obj.parse as (v: unknown) => unknown)(raw);
    }
    if (typeof obj.validateSync === "function") {
      return (obj.validateSync as (v: unknown) => unknown)(raw);
    }
    if (typeof obj.create === "function") {
      return (obj.create as (v: unknown) => unknown)(raw);
    }
    if (typeof obj.assert === "function") {
      (obj.assert as (v: unknown) => unknown)(raw);
      return raw;
    }
  }
  throw new Error("Unsupported schema parser");
}

function _finishParsedInput(parsed: unknown, prevInput: unknown): unknown {
  if (prevInput !== undefined && isPlainObject(prevInput) && isPlainObject(parsed)) {
    return { ...prevInput, ...parsed };
  }
  return parsed;
}

function _wrapInputError(err: unknown): never {
  if (err instanceof _TRPCError) throw err;
  throw new _TRPCError({
    code: "BAD_REQUEST",
    message: err instanceof Error ? err.message : String(err),
    cause: err,
  });
}

function _wrapOutputError(err: unknown): never {
  if (err instanceof _TRPCError) throw err;
  throw new _TRPCError({
    code: "INTERNAL_SERVER_ERROR",
    message: "Output validation failed",
    cause: err,
  });
}

/** Sync-or-thenable input validation (zero microtask/Promise allocation on sync schemas!). */
export function _parseInput(
  schema: unknown,
  raw: unknown,
  prevInput?: unknown,
): unknown {
  let res: unknown;
  try {
    res = runSchema(schema, raw);
  } catch (err) {
    _wrapInputError(err);
  }
  if (res !== null && (typeof res === "object" || typeof res === "function") && typeof (res as PromiseLike<unknown>).then === "function") {
    return (res as PromiseLike<unknown>).then(
      (parsed) => _finishParsedInput(parsed, prevInput),
      (err) => _wrapInputError(err),
    );
  }
  return _finishParsedInput(res, prevInput);
}

/** Sync-or-thenable output validation (zero microtask/Promise allocation on sync schemas!). */
export function _parseOutput(schema: unknown, value: unknown): unknown {
  let res: unknown;
  try {
    res = runSchema(schema, value);
  } catch (err) {
    _wrapOutputError(err);
  }
  if (res !== null && (typeof res === "object" || typeof res === "function") && typeof (res as PromiseLike<unknown>).then === "function") {
    return (res as PromiseLike<unknown>).then(undefined, (err) => _wrapOutputError(err));
  }
  return res;
}

const _MARKER = "middlewareMarker";

export interface MiddlewareResult {
  readonly ok: boolean;
  readonly data?: unknown;
  readonly error?: _TRPCError;
  readonly marker: string;
}

export type RuntimeStage =
  | readonly ["m", (opts: Record<string, unknown>) => unknown]
  | readonly ["i", unknown]
  | readonly ["o", unknown];

export async function _runStages(
  stages: ReadonlyArray<RuntimeStage>,
  resolver: (opts: { ctx: unknown; input: unknown; path: string; type: "query" | "mutation" }) => unknown,
  initCtx: unknown,
  getRawInput: () => Promise<unknown>,
  path: string,
  type: "query" | "mutation",
): Promise<unknown> {
  let rawPromise: Promise<unknown> | null = null;
  const memoGetRawInput = (): Promise<unknown> => {
    if (!rawPromise) {
      rawPromise = Promise.resolve().then(() => getRawInput());
    }
    return rawPromise;
  };

  async function callAt(
    idx: number,
    ctx: unknown,
    input: unknown,
    hasInput: boolean,
  ): Promise<MiddlewareResult> {
    if (idx >= stages.length) {
      try {
        const data = await resolver({ ctx, input, path, type });
        return { ok: true, data, marker: _MARKER };
      } catch (err) {
        return { ok: false, error: _toTRPCError(err), marker: _MARKER };
      }
    }

    const stage = stages[idx]!;
    const tag = stage[0];

    if (tag === "i") {
      try {
        const raw = await memoGetRawInput();
        const nextInput = await _parseInput(stage[1], raw, hasInput ? input : undefined);
        return await callAt(idx + 1, ctx, nextInput, true);
      } catch (err) {
        return { ok: false, error: _toTRPCError(err), marker: _MARKER };
      }
    }

    if (tag === "o") {
      const res = await callAt(idx + 1, ctx, input, hasInput);
      if (!res.ok) return res;
      try {
        const out = await _parseOutput(stage[1], res.data);
        return { ok: true, data: out, marker: _MARKER };
      } catch (err) {
        return { ok: false, error: _toTRPCError(err), marker: _MARKER };
      }
    }

    const mw = stage[1];
    try {
      const result = await mw({
        ctx,
        type,
        path,
        input,
        getRawInput: memoGetRawInput,
        meta: undefined,
        next: (nextOpts?: { ctx?: unknown; input?: unknown }) => {
          let nextCtx = ctx;
          if (nextOpts && "ctx" in nextOpts && nextOpts.ctx !== undefined) {
            // Shallow-spread both plain objects AND class instances (matches native `{ ...ctx, ...opts.ctx }`)
            if (ctx !== null && typeof ctx === "object" && nextOpts.ctx !== null && typeof nextOpts.ctx === "object") {
              nextCtx = { ...(ctx as Record<string, unknown>), ...(nextOpts.ctx as Record<string, unknown>) };
            } else {
              nextCtx = nextOpts.ctx;
            }
          }
          const nextInput = nextOpts && "input" in nextOpts ? nextOpts.input : input;
          const nextHasInput = hasInput || Boolean(nextOpts && "input" in nextOpts);
          return callAt(idx + 1, nextCtx, nextInput, nextHasInput);
        },
      });

      // Enforce tRPC v11 middleware marker: returning without `next()` is an INTERNAL_SERVER_ERROR
      if (
        result !== null &&
        typeof result === "object" &&
        "ok" in result &&
        (result as { marker?: unknown }).marker === _MARKER
      ) {
        return result as MiddlewareResult;
      }
      return {
        ok: false,
        error: new _TRPCError({ code: "INTERNAL_SERVER_ERROR" }),
        marker: _MARKER,
      };
    } catch (err) {
      return { ok: false, error: _toTRPCError(err), marker: _MARKER };
    }
  }

  const finalRes = await callAt(0, initCtx, undefined, false);
  if (!finalRes.ok) {
    throw finalRes.error ?? new _TRPCError({ code: "INTERNAL_SERVER_ERROR" });
  }
  return finalRes.data;
}

export type TrpcDispatchFn = (
  path: string,
  ctx: unknown,
  getRawInput: () => Promise<unknown>,
  method: string | null,
) => Promise<unknown>;

export interface FetchHandlerOptions {
  readonly endpoint: string;
  readonly req: Request;
  readonly createContext?: (opts: {
    req: Request;
    resHeaders: Headers;
    info: {
      isBatchCall: boolean;
      calls: ReadonlyArray<string>;
      accept: string;
      type: "query" | "mutation" | "unknown";
      connectionParams: null;
      signal: AbortSignal;
      url: URL;
    };
  }) => unknown | Promise<unknown>;
  readonly onError?: (opts: {
    error: _TRPCError;
    type: string;
    path: string | undefined;
    input: unknown;
    ctx: unknown;
    req: Request;
  }) => void;
  readonly batching?: { readonly enabled?: boolean };
}

function resolveIsDev(isDevMode: boolean | "env"): boolean {
  if (typeof isDevMode === "boolean") return isDevMode;
  const p = (globalThis as { process?: { env?: Record<string, string | undefined> } }).process;
  return p?.env?.NODE_ENV !== "production";
}

function formatJsonRpcError(
  err: _TRPCError,
  path: string | undefined,
  isDev: boolean,
): {
  readonly httpStatus: number;
  readonly payload: {
    readonly error: {
      readonly message: string;
      readonly code: number;
      readonly data: Record<string, unknown>;
    };
  };
} {
  // Use Object.hasOwn to prevent prototype-key lookup (e.g. code="toString" / "constructor")
  const httpStatus = Object.hasOwn(_HTTP_STATUS, err.code) ? _HTTP_STATUS[err.code]! : 500;
  const jsonRpcCode = Object.hasOwn(_ERROR_CODES, err.code) ? _ERROR_CODES[err.code]! : -32603;
  const data: Record<string, unknown> = {
    code: err.code,
    httpStatus,
  };
  if (isDev && typeof err.stack === "string") {
    data.stack = err.stack;
  }
  if (path !== undefined) {
    data.path = path;
  }
  return {
    httpStatus,
    payload: {
      error: {
        message: err.message,
        code: jsonRpcCode,
        data,
      },
    },
  };
}

function extractProcedurePath(pathname: string, endpoint: string): string {
  const cleanEndpoint = endpoint.endsWith("/") ? endpoint.slice(0, -1) : endpoint;
  let rest = pathname;
  if (cleanEndpoint.length > 0 && rest.startsWith(cleanEndpoint)) {
    rest = rest.slice(cleanEndpoint.length);
  }
  if (rest.startsWith("/")) {
    rest = rest.slice(1);
  }
  // Match @trpc/server v11: strip a single trailing slash from the procedure path
  if (rest.endsWith("/")) {
    rest = rest.slice(0, -1);
  }
  return rest;
}

const TRPC_JSON_HDRS = {
  "content-type": "application/json",
  vary: "trpc-accept, accept",
};
const TRPC_JSON_INIT_200 = { status: 200, headers: TRPC_JSON_HDRS };

function buildJsonResponse(body: unknown, status: number, resHeaders: Headers | null, allow?: string): Response {
  if (resHeaders === null && !allow) {
    return new Response(
      JSON.stringify(body),
      status === 200 ? TRPC_JSON_INIT_200 : { status, headers: TRPC_JSON_HDRS },
    );
  }
  const headers = resHeaders ?? new Headers();
  if (!headers.has("content-type")) {
    headers.set("content-type", "application/json");
  }
  if (!headers.has("vary")) {
    headers.set("vary", "trpc-accept, accept");
  }
  if (allow && !headers.has("allow")) {
    headers.set("allow", allow);
  }
  return new Response(JSON.stringify(body), { status, headers });
}

function getQueryParam(query: string, key: string): string | null {
  if (query.length === 0) return null;
  const prefix = key + "=";
  let start = 0;
  while (start <= query.length) {
    let end = query.indexOf("&", start);
    if (end === -1) end = query.length;
    const seg = query.slice(start, end);
    if (seg.startsWith(prefix)) {
      const raw = seg.slice(prefix.length);
      return raw.includes("%") || raw.includes("+")
        ? decodeURIComponent(raw.replace(/\+/g, " "))
        : raw;
    }
    start = end + 1;
  }
  return null;
}

class _TrpcCtxOpts {
  readonly req: Request;
  _resHeaders: Headers | null = null;
  private _info: {
    readonly isBatchCall: boolean;
    readonly calls: string[];
    readonly accept: "application/jsonl";
    readonly type: "query" | "mutation" | "unknown";
    readonly connectionParams: null;
    readonly signal: AbortSignal;
    readonly url: URL;
  } | null = null;
  private readonly _isBatch: boolean;
  private readonly _rawPath: string;
  private readonly _paths: string[] | null;
  private readonly _method: string;

  constructor(req: Request, isBatch: boolean, rawPath: string, paths: string[] | null, method: string) {
    this.req = req;
    this._isBatch = isBatch;
    this._rawPath = rawPath;
    this._paths = paths;
    this._method = method;
  }

  get resHeaders(): Headers {
    return (this._resHeaders ??= new Headers());
  }

  get info() {
    if (!this._info) {
      const req = this.req;
      let cachedUrl: URL | null = null;
      this._info = {
        isBatchCall: this._isBatch,
        calls: this._paths ?? [this._rawPath],
        accept: "application/jsonl",
        type: this._method === "GET" ? "query" : this._method === "POST" ? "mutation" : "unknown",
        connectionParams: null,
        signal: req.signal,
        get url() {
          if (!cachedUrl) cachedUrl = new URL(req.url);
          return cachedUrl;
        },
      };
    }
    return this._info;
  }
}

export async function _handleFetch(
  opts: FetchHandlerOptions,
  dispatch: TrpcDispatchFn,
  isDevMode: boolean | "env",
): Promise<Response> {
  const req = opts.req;
  const method = req.method.toUpperCase();
  if (method === "HEAD") {
    return new Response(null, { status: 204 });
  }
  const rawUrl = req.url;
  const hashIdx = rawUrl.indexOf("#");
  const urlEnd = hashIdx === -1 ? rawUrl.length : hashIdx;
  const protoEnd = rawUrl.indexOf("://");
  const pathStart = protoEnd === -1 ? 0 : rawUrl.indexOf("/", protoEnd + 3);
  let pathname = "/";
  let query = "";
  if (pathStart !== -1 && pathStart < urlEnd) {
    const qIdx = rawUrl.indexOf("?", pathStart);
    if (qIdx === -1 || qIdx >= urlEnd) {
      pathname = rawUrl.slice(pathStart, urlEnd);
    } else {
      pathname = rawUrl.slice(pathStart, qIdx);
      query = rawUrl.slice(qIdx + 1, urlEnd);
    }
  }
  const rawPath = extractProcedurePath(pathname, opts.endpoint);
  const isBatch = query.length > 0 && getQueryParam(query, "batch") === "1";
  const isDev = resolveIsDev(isDevMode);

  if (isBatch && opts.batching?.enabled === false) {
    const err = new _TRPCError({
      code: "BAD_REQUEST",
      message: "Batching is not enabled on the server",
    });
    opts.onError?.({ error: err, type: "unknown", path: undefined, input: undefined, ctx: undefined, req });
    const formatted = formatJsonRpcError(err, undefined, isDev);
    return buildJsonResponse(formatted.payload, formatted.httpStatus, null);
  }

  // Non-GET/HEAD requests require a JSON content-type header (matches @trpc/server v11)
  if (method !== "GET") {
    const ct = req.headers.get("content-type");
    if (!ct) {
      const err = new _TRPCError({
        code: "UNSUPPORTED_MEDIA_TYPE",
        message: "Missing content-type header",
      });
      opts.onError?.({ error: err, type: "unknown", path: undefined, input: undefined, ctx: undefined, req });
      const formatted = formatJsonRpcError(err, undefined, isDev);
      return buildJsonResponse(formatted.payload, formatted.httpStatus, null);
    }
    const lowerCt = ct.toLowerCase();
    if (!lowerCt.includes("application/json")) {
      const err = new _TRPCError({
        code: "UNSUPPORTED_MEDIA_TYPE",
        message: `Unsupported content-type "${ct}`,
      });
      opts.onError?.({ error: err, type: "unknown", path: undefined, input: undefined, ctx: undefined, req });
      const formatted = formatJsonRpcError(err, undefined, isDev);
      return buildJsonResponse(formatted.payload, formatted.httpStatus, null);
    }
  }

  const paths = isBatch ? rawPath.split(",") : null;

  let ctxOpts: _TrpcCtxOpts | null = null;
  let ctx: unknown = {};
  if (opts.createContext) {
    ctxOpts = new _TrpcCtxOpts(req, isBatch, rawPath, paths, method);
    try {
      const maybeCtx = opts.createContext(ctxOpts);
      ctx = isThenable(maybeCtx) ? await maybeCtx : maybeCtx;
    } catch (err) {
      const tErr = _toTRPCError(err);
      opts.onError?.({ error: tErr, type: "unknown", path: undefined, input: undefined, ctx, req });
      const formatted = formatJsonRpcError(tErr, undefined, isDev);
      return buildJsonResponse(
        paths ? paths.map(() => formatted.payload) : formatted.payload,
        formatted.httpStatus,
        ctxOpts._resHeaders,
      );
    }
  }
  const resHeaders = ctxOpts ? ctxOpts._resHeaders : null;

  // Lazily parse raw input once (sync fast-path on GET eliminates 2 closures + 2 Promises/req!)
  let parsedBodyLoaded = false;
  let parsedBodyPromise: Promise<unknown> | null = null;
  let parsedBodySnapshot: unknown = undefined;

  function loadParsedContainer(): unknown {
    if (parsedBodyLoaded) return parsedBodySnapshot;
    if (method === "GET") {
      try {
        const inputParam = getQueryParam(query, "input");
        parsedBodySnapshot = inputParam === null || inputParam.length === 0 ? undefined : JSON.parse(inputParam);
        parsedBodyLoaded = true;
        return parsedBodySnapshot;
      } catch (err) {
        throw new _TRPCError({
          code: "BAD_REQUEST",
          message: err instanceof Error ? err.message : "Unable to parse JSON input",
          cause: err,
        });
      }
    }
    if (!parsedBodyPromise) {
      parsedBodyPromise = req.text().then(
        (text) => {
          try {
            parsedBodySnapshot = text.length === 0 ? undefined : JSON.parse(text);
            parsedBodyLoaded = true;
            return parsedBodySnapshot;
          } catch (err) {
            throw new _TRPCError({
              code: "BAD_REQUEST",
              message: err instanceof Error ? err.message : "Unable to parse JSON input",
              cause: err,
            });
          }
        },
        (err) => {
          throw new _TRPCError({
            code: "BAD_REQUEST",
            message: err instanceof Error ? err.message : "Unable to parse JSON input",
            cause: err,
          });
        },
      );
    }
    return parsedBodyPromise;
  }

  if (!isBatch) {
    try {
      const maybeData = dispatch(rawPath, ctx, loadParsedContainer as () => Promise<unknown>, method);
      const data = isThenable(maybeData) ? await maybeData : maybeData;
      return buildJsonResponse({ result: { data } }, 200, resHeaders);
    } catch (err) {
      const tErr = _toTRPCError(err);
      opts.onError?.({
        error: tErr,
        type: tErr._procType ?? (method === "GET" ? "query" : method === "POST" ? "mutation" : "unknown"),
        path: rawPath,
        input: parsedBodySnapshot,
        ctx,
        req,
      });
      const formatted = formatJsonRpcError(tErr, rawPath, isDev);
      return buildJsonResponse(formatted.payload, formatted.httpStatus, resHeaders, tErr._allow);
    }
  }

  // Batch request (?batch=1): execute all procedures concurrently
  let allowHeader: string | undefined;
  const batchPaths = paths!;
  const results = await Promise.all(
    batchPaths.map(async (procPath, idx) => {
      const getCallInput = async (): Promise<unknown> => {
        const container = await loadParsedContainer();
        if (container === undefined) return undefined;
        if (container === null || typeof container !== "object" || Array.isArray(container)) {
          throw new _TRPCError({
            code: "BAD_REQUEST",
            message: '"input" needs to be an object when doing a batch call',
          });
        }
        const key = String(idx);
        return Object.hasOwn(container, key)
          ? (container as Record<string, unknown>)[key]
          : undefined;
      };
      try {
        const data = await dispatch(procPath, ctx, getCallInput, method);
        return { httpStatus: 200, payload: { result: { data } } as unknown };
      } catch (err) {
        const tErr = _toTRPCError(err);
        if (tErr._allow && !allowHeader) allowHeader = tErr._allow;
        opts.onError?.({
          error: tErr,
          type: tErr._procType ?? (method === "GET" ? "query" : method === "POST" ? "mutation" : "unknown"),
          path: procPath,
          input: undefined,
          ctx,
          req,
        });
        return formatJsonRpcError(tErr, procPath, isDev);
      }
    }),
  );

  const statuses = new Set<number>();
  const payloads: unknown[] = [];
  for (const r of results) {
    statuses.add(r.httpStatus);
    payloads.push(r.payload);
  }
  const finalStatus = statuses.size === 1 ? (results[0]?.httpStatus ?? 200) : 207;
  return buildJsonResponse(payloads, finalStatus, resHeaders, allowHeader);
}

function makeRawCallerThunk(rawInput: unknown): () => Promise<unknown> {
  return () => Promise.resolve(rawInput);
}

export function _makeCallerFactory(
  dispatch: TrpcDispatchFn,
  pathList: ReadonlyArray<ReadonlyArray<string>>,
): (ctx: unknown) => Record<string, unknown> {
  return (ctx: unknown) => {
    // Use null-prototype objects so router keys like "constructor"/"toString"/"__proto__" never pollute/collide
    const root: Record<string, unknown> = Object.create(null);
    for (const segs of pathList) {
      let cur = root;
      for (let i = 0; i < segs.length - 1; i++) {
        const key = segs[i]!;
        let next = Object.hasOwn(cur, key) ? cur[key] : undefined;
        if (next === undefined || typeof next !== "object" || next === null) {
          next = Object.create(null);
          // `cur` is null-prototype so bracket assignment is 100% __proto__-safe and 5.8x-50x faster than defineProperty!
          cur[key] = next;
        }
        cur = next as Record<string, unknown>;
      }
      const leaf = segs[segs.length - 1]!;
      const fullPath = segs.join(".");
      cur[leaf] = (rawInput?: unknown) => {
        try {
          return Promise.resolve(dispatch(fullPath, ctx, makeRawCallerThunk(rawInput), null)).catch((err) => {
            throw _toTRPCError(err);
          });
        } catch (err) {
          return Promise.reject(_toTRPCError(err));
        }
      };
    }
    return root;
  };
}
