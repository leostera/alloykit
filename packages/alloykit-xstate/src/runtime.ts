/**
 * Minimal zero-dependency production runtime for @alloykit/xstate.
 *
 * ZERO external or internal imports (enforced by semguard runtime-zero-deps.dl).
 * Ships inside compiled bundles (~1.2 KB minified) so `xstate` is stripped 100%.
 */

export type _XStatus = "active" | "done" | "stopped";

export interface _XEvent {
  readonly type: string;
  readonly [key: string]: unknown;
}

export interface _XObserver {
  readonly next?: (snapshot: _XSnap) => void;
  readonly complete?: () => void;
}

export type _XSubscriber = ((snapshot: _XSnap) => void) | _XObserver;

export interface _XSubscription {
  unsubscribe(): void;
}

export interface _XMachineDesc {
  readonly __ak_fsm: 1;
  readonly id: string;
  readonly values: ReadonlyArray<unknown>;
  readonly matchSets: ReadonlyArray<ReadonlyArray<string>>;
  readonly tagSets: ReadonlyArray<ReadonlyArray<string>>;
  readonly finals: ReadonlyArray<number>;
  readonly init: (actor: _XActor, input: unknown) => void;
  readonly step: (actor: _XActor, ev: _XEvent) => number;
  readonly can: (state: number, ctx: unknown, ev: _XEvent) => boolean;
}

const STATUS_NAMES: readonly [_XStatus, _XStatus, _XStatus] = ["active", "done", "stopped"];

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return v !== null && typeof v === "object";
}

function matchesStruct(val: unknown, query: unknown): boolean {
  if (typeof query === "string") {
    if (typeof val === "string") return val === query;
    if (isPlainObject(val)) return Object.prototype.hasOwnProperty.call(val, query);
    return false;
  }
  if (!isPlainObject(query) || !isPlainObject(val)) return false;
  const keys = Object.keys(query);
  for (const k of keys) {
    if (!Object.prototype.hasOwnProperty.call(val, k)) return false;
    if (!matchesStruct(val[k], query[k])) return false;
  }
  return true;
}

export class _XSnap {
  readonly value: unknown;
  readonly context: unknown;
  readonly status: _XStatus;
  readonly output: unknown;
  private readonly _m: _XMachineDesc;
  private readonly _s: number;
  private _tagsCache: Set<string> | null = null;

  constructor(
    m: _XMachineDesc,
    s: number,
    context: unknown,
    st: number,
    output: unknown,
  ) {
    this._m = m;
    this._s = s;
    this.value = m.values[s];
    this.context = context;
    this.status = STATUS_NAMES[st] ?? "active";
    this.output = output;
  }

  get tags(): Set<string> {
    if (this._tagsCache === null) {
      this._tagsCache = new Set(this._m.tagSets[this._s] ?? []);
    }
    return this._tagsCache;
  }

  matches(stateValue: string | Record<string, unknown>): boolean {
    const paths = this._m.matchSets[this._s];
    if (!paths) return false;
    if (typeof stateValue === "string") {
      return paths.includes(stateValue);
    }
    return matchesStruct(this.value, stateValue);
  }

  can(ev: _XEvent): boolean {
    if (this.status !== "active") return false;
    return this._m.can(this._s, this.context, ev);
  }

  hasTag(tag: string): boolean {
    const tags = this._m.tagSets[this._s];
    return tags !== undefined && tags.includes(tag);
  }
}

export class _XActor {
  readonly __ak_actor = 1;
  readonly _m: _XMachineDesc;
  _s = 0;
  _c: unknown = undefined;
  _st = 0; // 0 = active, 1 = done, 2 = stopped
  _out: unknown = undefined;
  _started = false;
  _pending: Array<() => void> | null = null;
  private _subs: Set<_XSubscriber> | null = null;
  private _busy = false;
  private _q: _XEvent[] | null = null;
  private _snap: _XSnap | null = null;
  private _snapS = -1;
  private _snapC: unknown = undefined;
  private _snapSt = -1;

  constructor(machine: _XMachineDesc, input?: unknown) {
    this._m = machine;
    machine.init(this, input);
  }

  _defer(fn: () => void): void {
    if (this._started) {
      fn();
    } else {
      if (this._pending === null) this._pending = [];
      this._pending.push(fn);
    }
  }

  start(): this {
    if (this._started || this._st === 2) return this;
    this._started = true;
    const pending = this._pending;
    if (pending !== null) {
      this._pending = null;
      for (const fn of pending) {
        fn();
      }
    }
    if (this._subs !== null) {
      this._busy = true;
      try {
        this._notify();
      } finally {
        this._busy = false;
      }
      this._drainQueue();
    }
    return this;
  }

  send(ev: _XEvent): void {
    if (!this._started || this._st !== 0) return;
    if (this._busy) {
      if (this._q === null) this._q = [];
      this._q.push(ev);
      return;
    }
    if (this._subs === null) {
      this._m.step(this, ev);
      return;
    }
    this._busy = true;
    try {
      this._m.step(this, ev);
      this._notify();
    } finally {
      this._busy = false;
    }
    this._drainQueue();
  }

  private _drainQueue(): void {
    while (this._q !== null && this._q.length > 0 && this._st === 0) {
      const nextEv = this._q.shift();
      if (!nextEv) break;
      this._busy = true;
      try {
        this._m.step(this, nextEv);
        if (this._subs !== null) this._notify();
      } finally {
        this._busy = false;
      }
    }
  }

  stop(): this {
    if (this._st === 0) {
      this._st = 2;
      this._snap = null;
    }
    return this;
  }

  getSnapshot(): _XSnap {
    if (
      this._snap !== null &&
      this._snapS === this._s &&
      this._snapC === this._c &&
      this._snapSt === this._st
    ) {
      return this._snap;
    }
    const snap = new _XSnap(this._m, this._s, this._c, this._st, this._out);
    this._snap = snap;
    this._snapS = this._s;
    this._snapC = this._c;
    this._snapSt = this._st;
    return snap;
  }

  subscribe(sub: _XSubscriber): _XSubscription {
    if (this._st === 1) {
      if (typeof sub !== "function") sub.complete?.();
      return { unsubscribe() {} };
    }
    if (this._subs === null) this._subs = new Set();
    this._subs.add(sub);
    return {
      unsubscribe: () => {
        this._subs?.delete(sub);
      },
    };
  }

  private _notify(): void {
    if (this._subs === null || this._subs.size === 0) return;
    const snap = this.getSnapshot();
    const isDone = this._st === 1;
    for (const sub of this._subs) {
      if (typeof sub === "function") {
        sub(snap);
      } else {
        sub.next?.(snap);
        if (isDone) sub.complete?.();
      }
    }
  }
}

export function _makeMachine(desc: Omit<_XMachineDesc, "__ak_fsm">): _XMachineDesc {
  return { __ak_fsm: 1, ...desc };
}

export function _createActor(
  machine: _XMachineDesc,
  options?: { readonly input?: unknown },
): _XActor {
  return new _XActor(machine, options?.input);
}
