/**
 * Minimal zero-dependency production runtime for @alloykit/effect.
 *
 * Calling convention (Zero-Allocation Happy Path):
 *  - Success:        raw JS value `v` (zero wrapper allocation)
 *  - Typed Failure:  `new _Fail(e)` (returned, never thrown — no stack trace tax)
 *  - Defect:         `throw new _Die(d)` (or any uncaught JS throw — bypasses catch/catchTag)
 */

export class _Fail {
  readonly e: unknown;
  constructor(e: unknown) {
    this.e = e;
  }
}

export class _Die {
  readonly d: unknown;
  constructor(d: unknown) {
    this.d = d;
  }
}

export function _fail(e: unknown): _Fail {
  return new _Fail(e);
}

export function _die(d: unknown): never {
  throw new _Die(d);
}

export function _isFail(v: unknown): v is _Fail {
  return v instanceof _Fail;
}

export function _unwrapDie(err: unknown): unknown {
  return err instanceof _Die ? err.d : err;
}

export interface CompiledExitSuccess<A> {
  readonly _tag: "Success";
  readonly value: A;
}

export interface CompiledCauseFail<E> {
  readonly _tag: "Fail";
  readonly error: E;
  readonly reasons: ReadonlyArray<{ readonly _tag: "Fail"; readonly error: E }>;
}

export interface CompiledCauseDie {
  readonly _tag: "Die";
  readonly defect: unknown;
  readonly reasons: ReadonlyArray<{ readonly _tag: "Die"; readonly defect: unknown }>;
}

export interface CompiledExitFailure<E> {
  readonly _tag: "Failure";
  readonly cause: CompiledCauseFail<E> | CompiledCauseDie;
}

export type CompiledExit<A, E = unknown> = CompiledExitSuccess<A> | CompiledExitFailure<E>;

export function _runSync<A>(thunk: () => A | _Fail): A {
  let r: A | _Fail;
  try {
    r = thunk();
  } catch (err) {
    throw err instanceof _Die ? err.d : err;
  }
  if (r instanceof _Fail) throw r.e;
  return r;
}

export function _runSyncExit<A, E = unknown>(thunk: () => A | _Fail): CompiledExit<A, E> {
  let r: A | _Fail;
  try {
    r = thunk();
  } catch (err) {
    const defect = err instanceof _Die ? err.d : err;
    return { _tag: "Failure", cause: { _tag: "Die", defect, reasons: [{ _tag: "Die", defect }] } };
  }
  if (r instanceof _Fail) {
    const error = r.e as E;
    return { _tag: "Failure", cause: { _tag: "Fail", error, reasons: [{ _tag: "Fail", error }] } };
  }
  return { _tag: "Success", value: r };
}

export async function _runPromise<A>(thunk: () => A | _Fail | Promise<A | _Fail>): Promise<A> {
  let r: A | _Fail;
  try {
    r = await thunk();
  } catch (err) {
    throw err instanceof _Die ? err.d : err;
  }
  if (r instanceof _Fail) throw r.e;
  return r;
}

export async function _runPromiseExit<A, E = unknown>(
  thunk: () => A | _Fail | Promise<A | _Fail>,
): Promise<CompiledExit<A, E>> {
  let r: A | _Fail;
  try {
    r = await thunk();
  } catch (err) {
    const defect = err instanceof _Die ? err.d : err;
    return { _tag: "Failure", cause: { _tag: "Die", defect, reasons: [{ _tag: "Die", defect }] } };
  }
  if (r instanceof _Fail) {
    const error = r.e as E;
    return { _tag: "Failure", cause: { _tag: "Fail", error, reasons: [{ _tag: "Fail", error }] } };
  }
  return { _tag: "Success", value: r };
}

export function _taggedError<Tag extends string>(
  tag: Tag,
): new (props?: Record<string, unknown>) => Error & { readonly _tag: Tag } {
  function Tagged(this: unknown, props?: Record<string, unknown>) {
    const self = Object.create(new.target.prototype);
    self._tag = tag;
    self.name = tag;
    self.message = props && typeof props.message === "string" ? props.message : "";
    if (props) Object.assign(self, props);
    return self;
  }
  Tagged.prototype = Object.create(Error.prototype, {
    constructor: { value: Tagged, writable: true, configurable: true },
    stack: {
      get(this: { message?: string }) {
        return new Error(this.message).stack;
      },
      configurable: true,
    },
  });
  return Tagged as unknown as new (props?: Record<string, unknown>) => Error & { readonly _tag: Tag };
}

export interface _ParseErrorShape extends Error {
  readonly _tag: "SchemaError";
  readonly path: string;
}

const _ParseErrorProto = Object.create(Error.prototype, {
  name: { value: "SchemaError", enumerable: false, configurable: true },
  stack: {
    get(this: { message?: string }) {
      return new Error(this.message).stack;
    },
    configurable: true,
  },
});

export function _makeParseError(path: string, message: string): _ParseErrorShape {
  const err = Object.create(_ParseErrorProto);
  err._tag = "SchemaError";
  err.path = path;
  err.message = path === "$" ? message : `${path}: ${message}`;
  return err;
}

export function _schemaFail(path: string, message: string): _Fail {
  return new _Fail(_makeParseError(path, message));
}

export function _schemaThrow(path: string, message: string): never {
  throw _makeParseError(path, message);
}

const _UnknownErrorProto = Object.create(Error.prototype, {
  name: { value: "UnknownError", enumerable: false, configurable: true },
  stack: {
    get(this: { message?: string }) {
      return new Error(this.message).stack;
    },
    configurable: true,
  },
});

export function _unknownError(cause: unknown, message: string): Error & { readonly _tag: "UnknownError"; readonly cause: unknown } {
  const err = Object.create(_UnknownErrorProto);
  err._tag = "UnknownError";
  err["~effect/Cause/UnknownError"] = "~effect/Cause/UnknownError";
  err.cause = cause;
  err.message = message;
  return err;
}

export function _exitIsSuccess<A, E>(exit: CompiledExit<A, E>): exit is CompiledExitSuccess<A> {
  return exit._tag === "Success";
}

export function _exitIsFailure<A, E>(exit: CompiledExit<A, E>): exit is CompiledExitFailure<E> {
  return exit._tag === "Failure";
}
