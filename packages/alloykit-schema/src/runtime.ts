/**
 * Zero-dependency production runtime for @alloykit/schema.
 *
 * Invariant: ZERO imports (enforced by `.semguard/rules/runtime-zero-deps.dl`).
 * Every export is tree-shakeable: compiled Worker bundles include ONLY the helpers
 * actually referenced by compiled schemas.
 */

export type ParseOk<T> = { readonly ok: true; readonly value: T };

export type ParseErr = {
  readonly ok: false;
  readonly path: string;
  readonly message: string;
  readonly cause?: unknown;
};

export type ParseResult<T> = ParseOk<T> | ParseErr;

export interface StandardSchemaV1Issue {
  readonly message: string;
  readonly path?: ReadonlyArray<PropertyKey | { readonly key: PropertyKey }>;
}

export type StandardSchemaV1Result<Output> =
  | { readonly value: Output; readonly issues?: undefined }
  | { readonly issues: ReadonlyArray<StandardSchemaV1Issue> };

export interface StandardSchemaV1Props<Input = unknown, Output = Input> {
  readonly version: 1;
  readonly vendor: string;
  readonly validate: (value: unknown) => StandardSchemaV1Result<Output>;
  readonly types?: { readonly input: Input; readonly output: Output } | undefined;
}

export interface StandardSchemaV1<Input = unknown, Output = Input> {
  readonly "~standard": StandardSchemaV1Props<Input, Output>;
}

export interface CompiledParser<T> extends StandardSchemaV1<unknown, T> {
  parse(input: unknown): T;
  safeParse(input: unknown): ParseResult<T>;
  is(input: unknown): input is T;
}

export interface CompiledJsonParser<T> {
  parse(json: string): T;
  safeParse(json: string): ParseResult<T>;
}

export interface AlloySchemaIssue {
  readonly path: string;
  readonly message: string;
}

/**
 * Schema validation error thrown by throwing parse paths (`parse`, `assert`, `validateSync`).
 */
export class AlloySchemaError extends Error {
  readonly path: string;
  readonly reason: string;
  readonly issues: readonly AlloySchemaIssue[];

  constructor(path: string, reason: string, options?: ErrorOptions) {
    super(`${path}: ${reason}`, options);
    this.name = "AlloySchemaError";
    this.path = path;
    this.reason = reason;
    this.issues = [{ path, message: reason }];
  }
}

let _SafeErrorCtor: (new (p: string, r: string) => AlloySchemaError) | null = null;

function getSafeErrorCtor(): new (p: string, r: string) => AlloySchemaError {
  if (_SafeErrorCtor !== null) return _SafeErrorCtor;
  const proto: object = Object.create(AlloySchemaError.prototype);
  Object.defineProperty(proto, "stack", {
    configurable: true,
    enumerable: false,
    get(this: { name: string; message: string }) {
      return `${this.name}: ${this.message}`;
    },
  });
  function SafeErr(this: Record<string, unknown>, path: string, reason: string): void {
    this.name = "AlloySchemaError";
    this.message = `${path}: ${reason}`;
    this.path = path;
    this.reason = reason;
    this.issues = [{ path, message: reason }];
  }
  SafeErr.prototype = proto;
  _SafeErrorCtor = SafeErr as unknown as new (p: string, r: string) => AlloySchemaError;
  return _SafeErrorCtor;
}

/**
 * Lazy-stack AlloySchemaError constructor for non-throwing `safeParse()` paths:
 * preserves `instanceof AlloySchemaError` and `instanceof Error` while skipping V8's
 * ~2 us eager stack-trace capture and remaining 100% tree-shakeable when unused.
 */
export function _safeError(path: string, reason: string): AlloySchemaError {
  const Ctor = getSafeErrorCtor();
  return new Ctor(path, reason);
}

function parsePathSegments(path: string): Array<string | number> {
  if (path === "$" || path === "") return [];
  const raw = path.startsWith("$") ? path.slice(1) : path;
  const out: Array<string | number> = [];
  let i = 0;
  while (i < raw.length) {
    if (raw[i] === ".") {
      i++;
      let end = i;
      while (end < raw.length && raw[end] !== "." && raw[end] !== "[") end++;
      if (end > i) out.push(raw.slice(i, end));
      i = end;
    } else if (raw[i] === "[") {
      const close = raw.indexOf("]", i + 1);
      if (close === -1) break;
      const seg = raw.slice(i + 1, close);
      const num = Number(seg);
      out.push(Number.isInteger(num) && String(num) === seg ? num : seg);
      i = close + 1;
    } else {
      i++;
    }
  }
  return out;
}

export interface ArkTypeErrorItem {
  readonly path: readonly (string | number)[];
  readonly message: string;
}

/**
 * Lightweight zero-dependency ArkType-compatible error container returned by
 * AOT-compiled `Schema(input)` auto-mode calls.
 */
export class ArkTypeErrors {
  readonly path: string;
  readonly message: string;
  readonly summary: string;
  readonly count: number;
  readonly issues: readonly AlloySchemaIssue[];

  constructor(path: string, message: string) {
    this.path = path;
    this.message = message;
    this.summary = path === "$" ? message : `${path}: ${message}`;
    this.count = 1;
    this.issues = [{ path, message }];
  }

  toString(): string {
    return this.summary;
  }

  toJSON(): readonly AlloySchemaIssue[] {
    return this.issues;
  }

  throw(): never {
    throw new AlloySchemaError(this.path, this.message);
  }

  *[Symbol.iterator](): IterableIterator<ArkTypeErrorItem> {
    yield {
      path: parsePathSegments(this.path),
      message: this.message,
    };
  }
}

/**
 * Shared failure sentinel and last-error slot for synchronous compiled parsers.
 * Happy paths allocate zero wrapper objects and zero path strings; the failure
 * path is assembled lazily while unwinding the call stack on error.
 */
export const _ERR: unique symbol = Symbol("alloykit.schema.err");
export let _errPath = "";
export let _errMsg = "";

export function _fail(message: string): typeof _ERR {
  _errPath = "";
  _errMsg = message;
  return _ERR;
}

export function _prop(segment: string): typeof _ERR {
  _errPath = segment + _errPath;
  return _ERR;
}

/** Single-call leaf failure with property path segment. */
export function _fp(message: string, segment: string): typeof _ERR {
  _errPath = segment;
  _errMsg = message;
  return _ERR;
}

type RawFn = (v: unknown) => unknown;

/** Parse internal path string (`.users[0].name` / `["a.b"]`) into Standard Schema v1 path segments. */
function _parseStdPath(raw: string): ReadonlyArray<string | number> | undefined {
  if (!raw) return undefined;
  const out: Array<string | number> = [];
  let i = 0;
  const n = raw.length;
  while (i < n) {
    const ch = raw[i];
    if (ch === ".") {
      i++;
      const start = i;
      while (i < n && raw[i] !== "." && raw[i] !== "[") i++;
      if (i > start) out.push(raw.slice(start, i));
    } else if (ch === "[") {
      i++;
      if (raw[i] === '"') {
        let j = i + 1;
        while (j < n && raw[j] !== '"') {
          if (raw[j] === "\\") j++;
          j++;
        }
        const rawStr = raw.slice(i, j + 1);
        try { out.push(JSON.parse(rawStr) as string); } catch { out.push(rawStr.slice(1, -1)); }
        i = j + 2; // skip closing '"' and ']'
      } else {
        const start = i;
        while (i < n && raw[i] !== "]") i++;
        const seg = raw.slice(start, i);
        const num = Number(seg);
        out.push(seg !== "" && Number.isInteger(num) ? num : seg);
        i++; // skip ']'
      }
    } else {
      i++;
    }
  }
  return out.length > 0 ? out : undefined;
}

/** Parse internal path string (`.users[0].name`) into Valibot `PathItem[] | undefined`. */
function _parseValibotPath(
  raw: string,
): ReadonlyArray<{ readonly type: "object" | "array"; readonly origin: "value"; readonly key: string | number }> | undefined {
  const segs = _parseStdPath(raw);
  if (!segs) return undefined;
  return segs.map((k) => ({
    type: typeof k === "number" ? "array" : "object",
    origin: "value",
    key: k,
  }));
}

function _makeStandard<T = unknown>(fn: RawFn): StandardSchemaV1Props<unknown, T> {
  return {
    version: 1,
    vendor: "alloykit",
    validate(v: unknown): StandardSchemaV1Result<T> {
      const r = fn(v);
      if (r === _ERR) {
        const path = _parseStdPath(_errPath);
        return { issues: [path ? { message: _errMsg, path } : { message: _errMsg }] };
      }
      return { value: r as T };
    },
  };
}

export function _wrapParser(fn: RawFn) {
  return {
    "~standard": _makeStandard(fn),
    parse(v: unknown) {
      const r = fn(v);
      if (r === _ERR) throw new AlloySchemaError("$" + _errPath, _errMsg);
      return r;
    },
    safeParse(v: unknown) {
      const r = fn(v);
      return r === _ERR
        ? { ok: false as const, path: "$" + _errPath, message: _errMsg }
        : { ok: true as const, value: r };
    },
    is(v: unknown): boolean {
      return fn(v) !== _ERR;
    },
  };
}

export function _wrapZod(fn: RawFn) {
  return {
    "~standard": _makeStandard(fn),
    parse(v: unknown) {
      const r = fn(v);
      if (r === _ERR) throw new AlloySchemaError("$" + _errPath, _errMsg);
      return r;
    },
    parseAsync(v: unknown) {
      try {
        return Promise.resolve(this.parse(v));
      } catch (err) {
        return Promise.reject(err);
      }
    },
    safeParse(v: unknown) {
      const r = fn(v);
      return r === _ERR
        ? { success: false as const, error: _safeError("$" + _errPath, _errMsg) }
        : { success: true as const, data: r };
    },
    safeParseAsync(v: unknown) {
      return Promise.resolve(this.safeParse(v));
    },
    is(v: unknown): boolean {
      return fn(v) !== _ERR;
    },
  };
}

export function _wrapValibot(fn: RawFn) {
  return {
    "~standard": _makeStandard(fn),
    parse(v: unknown) {
      const r = fn(v);
      if (r === _ERR) throw new AlloySchemaError("$" + _errPath, _errMsg);
      return r;
    },
    safeParse(v: unknown) {
      const r = fn(v);
      return r === _ERR
        ? { typed: false as const, success: false as const, output: v, issues: [{ path: _parseValibotPath(_errPath), message: _errMsg }] }
        : { typed: true as const, success: true as const, output: r, issues: undefined };
    },
    is(v: unknown): boolean {
      return fn(v) !== _ERR;
    },
  };
}

export function _wrapArktype(fn: RawFn) {
  return {
    "~standard": _makeStandard(fn),
    parse(v: unknown) {
      const r = fn(v);
      if (r === _ERR) throw new AlloySchemaError("$" + _errPath, _errMsg);
      return r;
    },
    apply(v: unknown) {
      const r = fn(v);
      return r === _ERR ? new ArkTypeErrors("$" + _errPath, _errMsg) : r;
    },
    safeParse(v: unknown) {
      const r = fn(v);
      return r === _ERR
        ? { ok: false as const, path: "$" + _errPath, message: _errMsg }
        : { ok: true as const, value: r };
    },
    is(v: unknown): boolean {
      return fn(v) !== _ERR;
    },
  };
}

export function _wrapYup(fn: RawFn) {
  return {
    "~standard": _makeStandard(fn),
    parse(v: unknown) {
      const r = fn(v);
      if (r === _ERR) throw new AlloySchemaError("$" + _errPath, _errMsg);
      return r;
    },
    safeParse(v: unknown) {
      const r = fn(v);
      return r === _ERR
        ? { ok: false as const, path: "$" + _errPath, message: _errMsg }
        : { ok: true as const, value: r };
    },
    is(v: unknown): boolean {
      return fn(v) !== _ERR;
    },
  };
}

export function _wrapJson(fn: RawFn) {
  return {
    parse(json: string) {
      let parsed: unknown;
      try {
        parsed = JSON.parse(json);
      } catch (err) {
        throw new AlloySchemaError(
          "$",
          err instanceof Error ? "invalid JSON: " + err.message : "invalid JSON",
          { cause: err },
        );
      }
      const r = fn(parsed);
      if (r === _ERR) throw new AlloySchemaError("$" + _errPath, _errMsg);
      return r;
    },
    safeParse(json: string) {
      let parsed: unknown;
      try {
        parsed = JSON.parse(json);
      } catch (err) {
        return {
          ok: false as const,
          path: "$",
          message: err instanceof Error ? "invalid JSON: " + err.message : "invalid JSON",
        };
      }
      const r = fn(parsed);
      return r === _ERR
        ? { ok: false as const, path: "$" + _errPath, message: _errMsg }
        : { ok: true as const, value: r };
    },
  };
}

export function createJsonParser<T>(parser: CompiledParser<T>): CompiledJsonParser<T> {
  return {
    parse(json: string): T {
      let parsed: unknown;
      try {
        parsed = JSON.parse(json);
      } catch (err) {
        throw new AlloySchemaError(
          "$",
          err instanceof Error ? `invalid JSON: ${err.message}` : "invalid JSON",
          { cause: err },
        );
      }
      return parser.parse(parsed);
    },
    safeParse(json: string): ParseResult<T> {
      let parsed: unknown;
      try {
        parsed = JSON.parse(json);
      } catch (err) {
        return {
          ok: false,
          path: "$",
          message: err instanceof Error ? `invalid JSON: ${err.message}` : "invalid JSON",
        };
      }
      return parser.safeParse(parsed);
    },
  };
}

/**
 * Cold-path materializer for non-mutating strictObject when input has a non-plain
 * prototype or non-enumerable own properties. Preserves own/inherited presence rules.
 */
export function _cloneOwn(
  v: Record<string, unknown>,
  keys: Iterable<string>,
  ownOnly = false,
  skipProto = false,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const k of keys) {
    if (skipProto && k === "__proto__") continue;
    if (ownOnly ? Object.hasOwn(v, k) : k in v) {
      if (k === "__proto__") {
        Object.defineProperty(out, k, {
          value: v[k],
          enumerable: true,
          writable: true,
          configurable: true,
        });
      } else {
        out[k] = v[k];
      }
    }
  }
  return out;
}

const HIGH_SURROGATE_RE = /[\uD800-\uDBFF]/;

/**
 * Counts Unicode code points in a string, matching Zod v4's util.codePointLength().
 * Fast-paths ASCII/BMP strings via a single regex check.
 */
export function _codePointLength(str: string): number {
  const units = str.length;
  if (!HIGH_SURROGATE_RE.test(str)) return units;
  let count = units;
  for (let i = 0; i < units - 1; i++) {
    if ((str.charCodeAt(i) & 0xfc00) === 0xd800 && (str.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
      count--;
      i++;
    }
  }
  return count;
}

/** Matches Zod v4's util.isPlainObject(). */
export function _isPlainObject(o: unknown): boolean {
  if (typeof o !== "object" || o === null || Array.isArray(o)) return false;
  const ctor: unknown = Reflect.get(o, "constructor");
  if (ctor === undefined || typeof ctor !== "function") return true;
  const prot: unknown = Reflect.get(ctor, "prototype");
  if (typeof prot !== "object" || prot === null || Array.isArray(prot)) return false;
  return Object.prototype.hasOwnProperty.call(prot, "isPrototypeOf");
}

/** Freezes a validated value for .readonly() without ever mutating the caller's input. */
export function _freeze(input: unknown, value: unknown): unknown {
  if (typeof value !== "object" || value === null) return value;
  if (Object.isFrozen(value)) return value;
  if (value !== input) return Object.freeze(value);
  if (Array.isArray(value)) return Object.freeze(value.slice());
  if (value instanceof Set) return Object.freeze(new Set(value));
  if (value instanceof Map) return Object.freeze(new Map(value));
  if (value instanceof Date) return Object.freeze(new Date(value.getTime()));
  if (value instanceof RegExp) return Object.freeze(new RegExp(value.source, value.flags));
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(value)) {
    const propVal: unknown = Reflect.get(value, key);
    if (key === "__proto__") {
      Object.defineProperty(out, key, {
        value: propVal,
        enumerable: true,
        configurable: true,
        writable: true,
      });
    } else {
      out[key] = propVal;
    }
  }
  return Object.freeze(out);
}

function copyOwnEnumerableKeys(src: object, dst: object, skipArrayIndices = false): void {
  for (const key of Object.keys(src)) {
    if (skipArrayIndices) {
      const idx = Number(key);
      if (Number.isInteger(idx) && idx >= 0 && String(idx) === key) continue;
    }
    const desc = Object.getOwnPropertyDescriptor(src, key);
    if (desc && "value" in desc) {
      Object.defineProperty(dst, key, {
        value: desc.value,
        enumerable: true,
        configurable: true,
        writable: true,
      });
    }
  }
}

/**
 * Shallow-clones an object while preserving its runtime kind (Array, Date, Map, Set, RegExp,
 * Function, null-proto, custom prototype) and own enumerable keys (including own `"__proto__"`),
 * matching ArkType's copy-on-write mutation semantics without mutating caller input.
 */
export function _arkClone(v: object): object {
  if (typeof v === "function") {
    const fn = function (this: unknown, ...args: unknown[]): unknown {
      return Reflect.apply(v, this, args);
    };
    copyOwnEnumerableKeys(v, fn);
    return fn;
  }
  if (Array.isArray(v)) {
    const out: unknown[] = v.slice();
    copyOwnEnumerableKeys(v, out, true);
    return out;
  }
  if (v instanceof Date) {
    const out = new Date(v.getTime());
    copyOwnEnumerableKeys(v, out);
    return out;
  }
  if (v instanceof Map) {
    const out = new Map<unknown, unknown>(v);
    copyOwnEnumerableKeys(v, out);
    return out;
  }
  if (v instanceof Set) {
    const out = new Set<unknown>(v);
    copyOwnEnumerableKeys(v, out);
    return out;
  }
  if (v instanceof RegExp) {
    const out = new RegExp(v.source, v.flags);
    copyOwnEnumerableKeys(v, out);
    return out;
  }
  const proto: unknown = Object.getPrototypeOf(v);
  const out: Record<PropertyKey, unknown> =
    proto === Object.prototype
      ? {}
      : Object.create(typeof proto === "object" ? proto : null);
  copyOwnEnumerableKeys(v, out);
  return out;
}

/** Matches Zod v4's floatSafeRemainder (4x scaled Number.EPSILON tolerance). */
export function _floatSafeRemainder(val: number, step: number): number {
  const ratio = val / step;
  const roundedRatio = Math.round(ratio);
  const tolerance = 4 * Number.EPSILON * Math.max(Math.abs(ratio), 1);
  if (Math.abs(ratio - roundedRatio) < tolerance) return 0;
  return ratio - roundedRatio;
}

/** Validates a URL string without trimming or mutating it (Valibot / ArkType semantics). */
export function _checkUrlRaw(raw: string): boolean {
  try {
    if (typeof URL.canParse === "function") return URL.canParse(raw);
    new URL(raw);
    return true;
  } catch {
    return false;
  }
}

/** Validates a URL string matching Zod v4's z.url() / z.httpUrl() semantics. */
export function _checkUrl(
  raw: string,
  protocol?: RegExp,
  hostname?: RegExp,
  normalize?: boolean,
): string | null {
  const trimmed = raw.trim();
  if (!normalize && protocol?.source === "^https?$" && !/^https?:\/\//i.test(trimmed)) {
    return null;
  }
  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    return null;
  }
  if (hostname) {
    if (!hostname.test(url.hostname)) return null;
  }
  if (protocol) {
    const p = url.protocol.endsWith(":") ? url.protocol.slice(0, -1) : url.protocol;
    if (!protocol.test(p)) return null;
  }
  if (normalize) return url.href;
  return trimmed.replace(/[\t\n\r]/g, "");
}

/** Validates a JWT string matching Zod v4's isValidJWT(). */
export function _checkJwt(raw: string, alg?: string): boolean {
  try {
    const parts = raw.split(".");
    if (parts.length !== 3) return false;
    const header = parts[0];
    if (!header) return false;
    const parsed: unknown = JSON.parse(atob(header));
    if (typeof parsed !== "object" || parsed === null) return false;
    if ("typ" in parsed && Reflect.get(parsed, "typ") !== "JWT") return false;
    const hdrAlg: unknown = Reflect.get(parsed, "alg");
    if (!hdrAlg) return false;
    if (alg && (!("alg" in parsed) || hdrAlg !== alg)) return false;
    return true;
  } catch {
    return false;
  }
}

const IPV6_ALPHABET_RE = /^[0-9a-fA-F:.]+$/;

export function _checkIPv6(raw: string): boolean {
  if (!IPV6_ALPHABET_RE.test(raw)) return false;
  const candidate = `http://[${raw}]`;
  if (typeof URL.canParse === "function") return URL.canParse(candidate);
  try {
    new URL(candidate);
    return true;
  } catch {
    return false;
  }
}

export function _checkCIDRv6(raw: string): boolean {
  const parts = raw.split("/");
  if (parts.length !== 2) return false;
  const address = parts[0];
  const prefix = parts[1];
  if (!address || !prefix) return false;
  const prefixNum = Number(prefix);
  if (`${prefixNum}` !== prefix || prefixNum < 0 || prefixNum > 128) return false;
  return _checkIPv6(address);
}

export function _checkBase64(raw: string): boolean {
  if (raw === "") return true;
  if (/\s/.test(raw) || raw.length % 4 !== 0) return false;
  try {
    atob(raw);
    return true;
  } catch {
    return false;
  }
}

const B64URL_CHARSET_RE = /^[A-Za-z0-9_-]*$/;

export function _checkBase64URL(raw: string): boolean {
  if (!B64URL_CHARSET_RE.test(raw)) return false;
  const b64 = raw.replace(/[-_]/g, (c) => (c === "-" ? "+" : "/"));
  const padded = b64.padEnd(Math.ceil(b64.length / 4) * 4, "=");
  return _checkBase64(padded);
}

const CC_RE = /^\d(?:[ -]?\d){11,18}$/;
const CC_LUHN_DOUBLE = [0, 2, 4, 6, 8, 1, 3, 5, 7, 9];

export function _checkCreditCard(raw: string): boolean {
  if (!CC_RE.test(raw)) return false;
  const digits = raw.replace(/[- ]/g, "");
  let len = digits.length;
  let bit = 1;
  let sum = 0;
  while (len > 0) {
    const val = digits.charCodeAt(--len) - 48;
    bit ^= 1;
    sum += bit ? (CC_LUHN_DOUBLE[val] ?? 0) : val;
  }
  return sum % 10 === 0;
}

const IBAN_RE = /^[A-Z]{2}(?!00|01|99)\d{2}[A-Z0-9]{11,30}$/;

export function _checkIban(raw: string): boolean {
  if (!IBAN_RE.test(raw)) return false;
  let remainder = 0;
  const len = raw.length;
  for (let i = 4; i < len; i++) {
    const code = raw.charCodeAt(i);
    remainder = (code >= 65 ? remainder * 100 + (code - 55) : remainder * 10 + (code - 48)) % 97;
  }
  for (let i = 0; i < 4; i++) {
    const code = raw.charCodeAt(i);
    remainder = (code >= 65 ? remainder * 100 + (code - 55) : remainder * 10 + (code - 48)) % 97;
  }
  return remainder === 1;
}

/** Fast JSON string serializer for compiled stringifiers. */
export function _str(value: string): string {
  const len = value.length;
  if (len > 48) return JSON.stringify(value);
  for (let i = 0; i < len; i++) {
    const c = value.charCodeAt(i);
    if (c < 0x20 || c === 0x22 || c === 0x5c || (c >= 0xd800 && c <= 0xdfff)) {
      return JSON.stringify(value);
    }
  }
  return '"' + value + '"';
}

/** Merges two parsed values for z.intersection() / v.intersect(). */
export function _mergeValues(a: unknown, b: unknown, allowNaN = false): unknown {
  if (a === b) return a;
  if (allowNaN && typeof a === "number" && typeof b === "number" && Number.isNaN(a) && Number.isNaN(b)) {
    return a;
  }
  if (a instanceof Date && b instanceof Date) {
    return a.getTime() === b.getTime() ? a : _ERR;
  }
  if (_isPlainObject(a) && _isPlainObject(b) && typeof a === "object" && a !== null && typeof b === "object" && b !== null) {
    const out: Record<string, unknown> = {};
    for (const [key, av] of Object.entries(a)) {
      if (key === "__proto__") continue;
      out[key] = av;
    }
    for (const [key, bv] of Object.entries(b)) {
      if (key === "__proto__") continue;
      if (Object.hasOwn(out, key)) {
        const m = _mergeValues(out[key], bv, allowNaN);
        if (m === _ERR) return _ERR;
        out[key] = m;
      } else {
        out[key] = bv;
      }
    }
    return out;
  }
  if (Array.isArray(a) && Array.isArray(b)) {
    if (a.length !== b.length) return _ERR;
    const out = new Array<unknown>(a.length);
    for (let i = 0; i < a.length; i++) {
      const m = _mergeValues(a[i], b[i], allowNaN);
      if (m === _ERR) return _ERR;
      out[i] = m;
    }
    return out;
  }
  return _ERR;
}

const YUP_BOOL_TRUE_RE = /^(true|1)$/i;
const YUP_BOOL_FALSE_RE = /^(false|0)$/i;
const YUP_ISO_DATE_RE =
  /^(\d{4}|[+-]\d{6})(?:-?(\d{2})(?:-?(\d{2}))?)?(?:[ T]?(\d{2}):?(\d{2})(?::?(\d{2})(?:[,.](\d{1,}))?)?(?:(Z)|([+-])(\d{2})(?::?(\d{2}))?)?)?$/;

export function _yupCoerceString(v: unknown): unknown {
  if (typeof v === "string") return v;
  if (v instanceof String) return v.valueOf();
  if (v == null || Array.isArray(v)) return v;
  try {
    const obj = typeof v === "object" ? v : Object(v);
    const toStr: unknown = Reflect.get(obj, "toString");
    if (typeof toStr !== "function") return v;
    const str: unknown = Reflect.apply(toStr, v, []);
    if (str === "[object Object]") return v;
    return str;
  } catch {
    return v;
  }
}

export function _yupCoerceNumber(v: unknown): unknown {
  if (typeof v === "number") return v;
  if (v instanceof Number) return v.valueOf();
  if (v === null || v === undefined) return v;
  if (typeof v === "string") {
    const stripped = v.replace(/\s/g, "");
    if (stripped === "") return Number.NaN;
    return +stripped;
  }
  if (typeof v === "symbol") return Number.NaN;
  try {
    return Number.parseFloat(String(v));
  } catch {
    return Number.NaN;
  }
}

export function _yupCoerceBoolean(v: unknown): unknown {
  if (typeof v === "boolean") return v;
  if (v instanceof Boolean) return v.valueOf();
  if (v === null || v === undefined) return v;
  let str: string;
  try {
    str = String(v);
  } catch {
    return v;
  }
  if (YUP_BOOL_TRUE_RE.test(str)) return true;
  if (YUP_BOOL_FALSE_RE.test(str)) return false;
  return v;
}

function parseYupIsoDate(str: string): number {
  const m = YUP_ISO_DATE_RE.exec(str);
  if (!m) return Date.parse(str);
  const year = Number(m[1]) || 0;
  const month = (Number(m[2]) || 1) - 1;
  const day = Number(m[3]) || 1;
  const hour = Number(m[4]) || 0;
  const minute = Number(m[5]) || 0;
  const second = Number(m[6]) || 0;
  const msStr = m[7];
  const ms = msStr ? Number(msStr.substring(0, 3)) || 0 : 0;
  const z = m[8];
  const sign = m[9];
  if (!z && !sign) {
    return new Date(year, month, day, hour, minute, second, ms).valueOf();
  }
  let totalMinutesOffset = 0;
  if (z !== "Z" && sign) {
    const hourOffset = Number(m[10]) || 0;
    const minuteOffset = Number(m[11]) || 0;
    totalMinutesOffset = hourOffset * 60 + minuteOffset;
    if (sign === "+") totalMinutesOffset = -totalMinutesOffset;
  }
  return Date.UTC(year, month, day, hour, minute + totalMinutesOffset, second, ms);
}

export function _yupCoerceDate(v: unknown): unknown {
  if (v === null || v === undefined) return v;
  if (v instanceof Date && !Number.isNaN(v.getTime())) return v;
  let str: string;
  if (typeof v === "string") {
    str = v;
  } else {
    try {
      str = String(v);
    } catch {
      return v;
    }
  }
  const ms = parseYupIsoDate(str);
  return new Date(ms);
}

/**
 * Dev/fallback `compile(schema)` macro: when executed without AlloyKit's build-time
 * transform, delegates directly to the runtime schema object (Zod, ArkType, or Yup).
 * In production builds with `schemaAdapter`, replaced AOT with zero-eval standalone JS.
 */
function _attachStandard<T>(
  schema: unknown,
  parser: {
    parse(input: unknown): T;
    safeParse(input: unknown): ParseResult<T>;
    is(input: unknown): input is T;
  },
): CompiledParser<T> {
  const existingStd =
    (typeof schema === "object" || typeof schema === "function") && schema !== null
      ? (Reflect.get(schema, "~standard") as StandardSchemaV1Props<unknown, T> | undefined)
      : undefined;
  const std: StandardSchemaV1Props<unknown, T> =
    existingStd && existingStd.version === 1 && typeof existingStd.validate === "function"
      ? existingStd
      : {
          version: 1,
          vendor: "alloykit",
          validate(value: unknown): StandardSchemaV1Result<T> {
            const r = parser.safeParse(value);
            return r.ok ? { value: r.value } : { issues: [{ message: r.message }] };
          },
        };
  return { "~standard": std, ...parser };
}

export function compile<T = unknown>(schema: unknown): CompiledParser<T> {
  if (typeof schema === "function" && "assert" in schema && typeof Reflect.get(schema, "assert") === "function") {
    const assertFn = Reflect.get(schema, "assert") as (v: unknown) => T;
    return _attachStandard<T>(schema, {
      parse(input: unknown): T {
        return assertFn.call(schema, input);
      },
      safeParse(input: unknown): ParseResult<T> {
        try {
          return { ok: true, value: assertFn.call(schema, input) };
        } catch (err) {
          return {
            ok: false,
            path: "$",
            message: err instanceof Error ? err.message : String(err),
            cause: err,
          };
        }
      },
      is(input: unknown): input is T {
        try {
          assertFn.call(schema, input);
          return true;
        } catch {
          return false;
        }
      },
    });
  }
  if (typeof schema === "object" && schema !== null) {
    const parseFn = Reflect.get(schema, "parse");
    const safeParseFn = Reflect.get(schema, "safeParse");
    if (typeof parseFn === "function" && typeof safeParseFn === "function") {
      return _attachStandard<T>(schema, {
        parse: (input: unknown): T => Reflect.apply(parseFn, schema, [input]) as T,
        safeParse(input: unknown): ParseResult<T> {
          const res = Reflect.apply(safeParseFn, schema, [input]) as {
            success: boolean;
            data?: T;
            error?: { message?: string };
          };
          if (res.success) return { ok: true, value: res.data as T };
          return { ok: false, path: "$", message: res.error?.message ?? "validation failed", cause: res.error };
        },
        is(input: unknown): input is T {
          const res = Reflect.apply(safeParseFn, schema, [input]) as { success: boolean };
          return res.success;
        },
      });
    }
    const validateSyncFn = Reflect.get(schema, "validateSync");
    const isValidSyncFn = Reflect.get(schema, "isValidSync");
    if (typeof validateSyncFn === "function" && typeof isValidSyncFn === "function") {
      return _attachStandard<T>(schema, {
        parse: (input: unknown): T => Reflect.apply(validateSyncFn, schema, [input]) as T,
        safeParse(input: unknown): ParseResult<T> {
          try {
            return { ok: true, value: Reflect.apply(validateSyncFn, schema, [input]) as T };
          } catch (err) {
            return {
              ok: false,
              path: "$",
              message: err instanceof Error ? err.message : String(err),
              cause: err,
            };
          }
        },
        is(input: unknown): input is T {
          return Boolean(Reflect.apply(isValidSyncFn, schema, [input]));
        },
      });
    }
    const valibotRun = Reflect.get(schema, "~run");
    if (Reflect.get(schema, "kind") === "schema" && typeof valibotRun === "function") {
      const runValibot = (input: unknown) =>
        Reflect.apply(valibotRun, schema, [{ typed: false, value: input }, {}]) as {
          typed: boolean;
          value: T;
          issues?: ReadonlyArray<{ message?: string }>;
        };
      return _attachStandard<T>(schema, {
        parse(input: unknown): T {
          const ds = runValibot(input);
          if (ds.issues && ds.issues.length > 0) {
            throw new AlloySchemaError("$", ds.issues[0]?.message ?? "validation failed");
          }
          return ds.value;
        },
        safeParse(input: unknown): ParseResult<T> {
          const ds = runValibot(input);
          if (ds.issues && ds.issues.length > 0) {
            return {
              ok: false,
              path: "$",
              message: ds.issues[0]?.message ?? "validation failed",
              cause: ds.issues,
            };
          }
          return { ok: true, value: ds.value };
        },
        is(input: unknown): input is T {
          const ds = runValibot(input);
          return !ds.issues || ds.issues.length === 0;
        },
      });
    }
    const stdProp = Reflect.get(schema, "~standard") as StandardSchemaV1Props<unknown, T> | undefined;
    if (stdProp && stdProp.version === 1 && typeof stdProp.validate === "function") {
      return {
        "~standard": stdProp,
        parse(input: unknown): T {
          const r = stdProp.validate(input);
          if (r.issues && r.issues.length > 0) {
            throw new AlloySchemaError("$", r.issues[0]?.message ?? "validation failed");
          }
          return (r as { value: T }).value;
        },
        safeParse(input: unknown): ParseResult<T> {
          const r = stdProp.validate(input);
          if (r.issues && r.issues.length > 0) {
            return { ok: false, path: "$", message: r.issues[0]?.message ?? "validation failed", cause: r.issues };
          }
          return { ok: true, value: (r as { value: T }).value };
        },
        is(input: unknown): input is T {
          const r = stdProp.validate(input);
          return !r.issues || r.issues.length === 0;
        },
      };
    }
  }
  throw new AlloySchemaError("$", "compile() fallback requires a Zod, Valibot, ArkType, Yup, or Standard Schema v1 object");
}

/** Dev/fallback `compileJson(schema)` macro: JSON.parse + compile(schema). */
export function compileJson<T = unknown>(schema: unknown): CompiledJsonParser<T> {
  return createJsonParser(compile<T>(schema));
}

/** Dev/fallback `compileStringify(schema)` macro: delegates to JSON.stringify. */
export function compileStringify<T = unknown>(_schema: unknown): (value: T) => string {
  return (value: T): string => JSON.stringify(value);
}
