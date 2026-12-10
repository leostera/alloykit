/**
 * Zero-dependency production runtime for @alloykit/drizzle.
 * Ships inside compiled bundles; must have ZERO imports and ZERO eval/new Function.
 */

interface BunSqliteStmt {
  values(...params: unknown[]): unknown[][];
  run(...params: unknown[]): unknown;
  all(...params: unknown[]): unknown[];
  get(...params: unknown[]): unknown;
}

interface BunSqliteDb {
  prepare(sql: string): BunSqliteStmt;
}

interface D1BoundStmt {
  raw?: () => Promise<unknown[][]>;
  all: () => Promise<{ results: Record<string, unknown>[] }>;
  first: () => Promise<Record<string, unknown> | null>;
  run: () => Promise<unknown>;
}

interface D1Stmt extends D1BoundStmt {
  bind(...params: unknown[]): D1BoundStmt;
}

interface D1Client {
  prepare(sql: string): D1Stmt;
}

interface PgClient {
  unsafe?: (sql: string, params: unknown[]) => Promise<Record<string, unknown>[]>;
  query?: (sql: string, params: unknown[]) => Promise<{ rows: Record<string, unknown>[] }>;
  (sql: string, params: unknown[]): Promise<Record<string, unknown>[]>;
}

// Per-Database prepared statement cache for synchronous SQLite drivers (bun:sqlite / better-sqlite3).
const _stmtCache = new WeakMap<object, Map<string, BunSqliteStmt>>();

function _prepBun(db: BunSqliteDb, sql: string): BunSqliteStmt {
  let map = _stmtCache.get(db);
  if (!map) {
    map = new Map<string, BunSqliteStmt>();
    _stmtCache.set(db, map);
  }
  let stmt = map.get(sql);
  if (!stmt) {
    stmt = db.prepare(sql);
    map.set(sql, stmt);
  }
  return stmt;
}

export function _bunAll<T>(
  db: BunSqliteDb,
  sql: string,
  params: unknown[],
  hydrate: (row: unknown[]) => T,
): T[] {
  const rows = _prepBun(db, sql).values(...params);
  const len = rows.length;
  const out = new Array<T>(len);
  for (let i = 0; i < len; i++) {
    out[i] = hydrate(rows[i]!);
  }
  return out;
}

export function _bunGet<T>(
  db: BunSqliteDb,
  sql: string,
  params: unknown[],
  hydrate: (row: unknown[]) => T,
): T | undefined {
  const rows = _prepBun(db, sql).values(...params);
  const first = rows[0];
  return first !== undefined ? hydrate(first) : undefined;
}

export function _bunRun(db: BunSqliteDb, sql: string, params: unknown[]): unknown {
  return _prepBun(db, sql).run(...params);
}

export function _bunValues(db: BunSqliteDb, sql: string, params: unknown[]): unknown[][] {
  return _prepBun(db, sql).values(...params);
}

function _bindD1(d1: D1Client, sql: string, params: unknown[]): D1BoundStmt {
  const stmt = d1.prepare(sql);
  return params.length > 0 ? stmt.bind(...params) : stmt;
}

export async function _d1All<T>(
  d1: D1Client,
  sql: string,
  params: unknown[],
  hydratePos: (row: unknown[]) => T,
  hydrateObj: (row: Record<string, unknown>) => T,
): Promise<T[]> {
  const bound = _bindD1(d1, sql, params);
  if (typeof bound.raw === "function") {
    const rows = await bound.raw();
    const len = rows.length;
    const out = new Array<T>(len);
    for (let i = 0; i < len; i++) {
      out[i] = hydratePos(rows[i]!);
    }
    return out;
  }
  const res = await bound.all();
  const rows = res.results;
  const len = rows.length;
  const out = new Array<T>(len);
  for (let i = 0; i < len; i++) {
    out[i] = hydrateObj(rows[i]!);
  }
  return out;
}

export async function _d1Get<T>(
  d1: D1Client,
  sql: string,
  params: unknown[],
  hydratePos: (row: unknown[]) => T,
  hydrateObj: (row: Record<string, unknown>) => T,
): Promise<T | undefined> {
  const bound = _bindD1(d1, sql, params);
  if (typeof bound.raw === "function") {
    const rows = await bound.raw();
    const first = rows[0];
    return first !== undefined ? hydratePos(first) : undefined;
  }
  const row = await bound.first();
  return row != null ? hydrateObj(row) : undefined;
}

export function _d1Run(d1: D1Client, sql: string, params: unknown[]): Promise<unknown> {
  return _bindD1(d1, sql, params).run();
}

export async function _d1Values(d1: D1Client, sql: string, params: unknown[]): Promise<unknown[][]> {
  const bound = _bindD1(d1, sql, params);
  if (typeof bound.raw === "function") {
    return bound.raw();
  }
  const res = await bound.all();
  return res.results.map((r) => Object.values(r));
}

async function _execPgRows(client: PgClient, sql: string, params: unknown[]): Promise<Record<string, unknown>[]> {
  if (typeof client.unsafe === "function") {
    return client.unsafe(sql, params);
  }
  if (typeof client.query === "function") {
    const res = await client.query(sql, params);
    return res.rows;
  }
  return client(sql, params);
}

export async function _pgAll<T>(
  client: PgClient,
  sql: string,
  params: unknown[],
  hydrateObj: (row: Record<string, unknown>) => T,
): Promise<T[]> {
  const rows = await _execPgRows(client, sql, params);
  const len = rows.length;
  const out = new Array<T>(len);
  for (let i = 0; i < len; i++) {
    out[i] = hydrateObj(rows[i]!);
  }
  return out;
}

export async function _pgRun(client: PgClient, sql: string, params: unknown[]): Promise<unknown> {
  if (typeof client.unsafe === "function") {
    return client.unsafe(sql, params);
  }
  if (typeof client.query === "function") {
    return client.query(sql, params);
  }
  return client(sql, params);
}

export function _encBool(v: unknown): number | null {
  return v == null ? null : v ? 1 : 0;
}

export function _decBool(v: unknown): boolean | null {
  return v == null ? null : Boolean(v);
}

export function _encTs(v: unknown): number | null {
  if (v == null) return null;
  if (v instanceof Date) return Math.floor(v.getTime() / 1000);
  throw new TypeError("Expected Date for sqlite timestamp column");
}

export function _decTs(v: unknown): Date | null {
  if (v == null) return null;
  if (typeof v === "number") return new Date(v * 1000);
  return new Date(Number(v) * 1000);
}

export function _encTsMs(v: unknown): number | null {
  if (v == null) return null;
  if (v instanceof Date) return v.getTime();
  throw new TypeError("Expected Date for sqlite timestamp_ms column");
}

export function _decTsMs(v: unknown): Date | null {
  if (v == null) return null;
  if (typeof v === "number") return new Date(v);
  return new Date(Number(v));
}

export function _encJson(v: unknown): string | null {
  return v == null ? null : JSON.stringify(v);
}

export function _decJson(v: unknown): unknown {
  if (v == null) return null;
  return typeof v === "string" ? JSON.parse(v) : v;
}

export function _encPgTs(v: unknown): string | null {
  if (v == null) return null;
  if (v instanceof Date) return v.toISOString();
  return String(v);
}

export function _decPgTs(v: unknown): Date | null {
  if (v == null) return null;
  if (v instanceof Date) return v;
  return new Date(String(v));
}

export function _def<T>(v: T | undefined, fallback: T): T {
  return v === undefined ? fallback : v;
}
