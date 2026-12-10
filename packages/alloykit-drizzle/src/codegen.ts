/**
 * Pure JavaScript code generator for @alloykit/drizzle.
 * Zero dependency on TypeScript, Drizzle, or any bundler. Zero eval / new Function.
 */

import {
  AlloyDrizzleUnsupportedError,
  compileQueryToSql,
  type ColumnCodec,
  type CompiledSql,
  type DrizzleQueryIR,
  type ParamExprIR,
  type ProjectionIR,
  type ProjectionNodeIR,
} from "./ir.js";

export interface DrizzleRuntimeRefs {
  readonly bunAll: string;
  readonly bunGet: string;
  readonly bunRun: string;
  readonly bunValues: string;
  readonly d1All: string;
  readonly d1Get: string;
  readonly d1Run: string;
  readonly d1Values: string;
  readonly pgAll: string;
  readonly pgRun: string;
  readonly encBool: string;
  readonly decBool: string;
  readonly encTs: string;
  readonly decTs: string;
  readonly encTsMs: string;
  readonly decTsMs: string;
  readonly encPgTs: string;
  readonly decPgTs: string;
  readonly encJson: string;
  readonly decJson: string;
  readonly def: string;
}

export interface EmittedQuery {
  readonly code: string;
  readonly compiled: CompiledSql;
  readonly usedRuntime: ReadonlySet<keyof DrizzleRuntimeRefs>;
}

const VALID_JS_IDENT = /^[A-Za-z_$][A-Za-z0-9_$]*$/;

function propKey(name: string): string {
  if (name === "__proto__") return '["__proto__"]';
  return VALID_JS_IDENT.test(name) ? name : JSON.stringify(name);
}

function encodeParamExpr(
  param: ParamExprIR,
  refs: DrizzleRuntimeRefs,
  used: Set<keyof DrizzleRuntimeRefs>,
): string {
  let rawExpr = param.exprJs.trim();
  if (param.undefFallbackJs !== undefined) {
    used.add("def");
    rawExpr = `${refs.def}(${rawExpr}, ${param.undefFallbackJs})`;
  }
  switch (param.codec) {
    case "identity":
      return rawExpr;
    case "sqlite_boolean":
      if (rawExpr === "true") return "1";
      if (rawExpr === "false") return "0";
      if (rawExpr === "null") return "null";
      used.add("encBool");
      return `${refs.encBool}(${rawExpr})`;
    case "sqlite_timestamp":
      if (rawExpr === "null") return "null";
      used.add("encTs");
      return `${refs.encTs}(${rawExpr})`;
    case "sqlite_timestamp_ms":
      if (rawExpr === "null") return "null";
      used.add("encTsMs");
      return `${refs.encTsMs}(${rawExpr})`;
    case "pg_timestamp":
      if (rawExpr === "null") return "null";
      used.add("encPgTs");
      return `${refs.encPgTs}(${rawExpr})`;
    case "json":
      if (rawExpr === "null") return "null";
      used.add("encJson");
      return `${refs.encJson}(${rawExpr})`;
  }
}

function decodeColExpr(
  accessJs: string,
  codec: ColumnCodec,
  refs: DrizzleRuntimeRefs,
  used: Set<keyof DrizzleRuntimeRefs>,
): string {
  switch (codec) {
    case "identity":
      return accessJs;
    case "sqlite_boolean":
      used.add("decBool");
      return `${refs.decBool}(${accessJs})`;
    case "sqlite_timestamp":
      used.add("decTs");
      return `${refs.decTs}(${accessJs})`;
    case "sqlite_timestamp_ms":
      used.add("decTsMs");
      return `${refs.decTsMs}(${accessJs})`;
    case "pg_timestamp":
      used.add("decPgTs");
      return `${refs.decPgTs}(${accessJs})`;
    case "json":
      used.add("decJson");
      return `${refs.decJson}(${accessJs})`;
  }
}

function collectLeafAccesses(
  nodes: ReadonlyArray<ProjectionNodeIR>,
  mode: "pos" | "obj",
  rowVar: string,
  out: string[],
): void {
  for (const node of nodes) {
    if (node.kind === "column") {
      out.push(
        mode === "pos"
          ? `${rowVar}[${node.flatIndex}]`
          : `${rowVar}[${JSON.stringify(node.colRef.col.sqlName)}]`,
      );
    } else {
      collectLeafAccesses(node.fields, mode, rowVar, out);
    }
  }
}

function hasDuplicateSqlNames(proj: ProjectionIR): boolean {
  const seen = new Set<string>();
  for (const fc of proj.flatColumns) {
    if (seen.has(fc.colRef.col.sqlName)) return true;
    seen.add(fc.colRef.col.sqlName);
  }
  return false;
}

function emitProjectionObject(
  nodes: ReadonlyArray<ProjectionNodeIR>,
  mode: "pos" | "obj",
  rowVar: string,
  refs: DrizzleRuntimeRefs,
  used: Set<keyof DrizzleRuntimeRefs>,
): string {
  const entries = nodes.map((node) => {
    if (node.kind === "column") {
      const access =
        mode === "pos"
          ? `${rowVar}[${node.flatIndex}]`
          : `${rowVar}[${JSON.stringify(node.colRef.col.sqlName)}]`;
      const decoded = decodeColExpr(access, node.colRef.col.codec, refs, used);
      return `${propKey(node.outKey)}: ${decoded}`;
    }
    const inner = emitProjectionObject(node.fields, mode, rowVar, refs, used);
    if (node.nullableGroup) {
      const leaves: string[] = [];
      collectLeafAccesses(node.fields, mode, rowVar, leaves);
      const allNullCond = leaves.map((a) => `${a} === null`).join(" && ");
      return `${propKey(node.outKey)}: (${allNullCond} ? null : ${inner})`;
    }
    return `${propKey(node.outKey)}: ${inner}`;
  });
  return `{ ${entries.join(", ")} }`;
}

function emitHydrator(
  proj: ProjectionIR,
  mode: "pos" | "obj",
  refs: DrizzleRuntimeRefs,
  used: Set<keyof DrizzleRuntimeRefs>,
): string {
  const body = emitProjectionObject(proj.tree, mode, "r", refs, used);
  return `(r) => (${body})`;
}

function getQueryProjection(query: DrizzleQueryIR): ProjectionIR | undefined {
  if (query.kind === "select") return query.projection;
  return query.returning;
}

/**
 * Emit a zero-overhead, zero-eval JS expression for a statically compiled Drizzle query.
 */
export function emitDrizzleQuery(
  query: DrizzleQueryIR,
  clientExprJs: string,
  refs: DrizzleRuntimeRefs,
): EmittedQuery {
  const compiled = compileQueryToSql(query);
  const used = new Set<keyof DrizzleRuntimeRefs>();

  const sqlLit = JSON.stringify(compiled.sql);
  const encodedParams = compiled.params.map((p) => encodeParamExpr(p, refs, used));
  const paramsArr = `[${encodedParams.join(", ")}]`;

  if (query.terminal === "toSQL") {
    return {
      code: `({ sql: ${sqlLit}, params: ${paramsArr} })`,
      compiled,
      usedRuntime: used,
    };
  }

  const proj = getQueryProjection(query);
  const returnsRows = proj !== undefined;

  // Normalize "await" and "execute" terminals based on whether the query returns rows.
  const effectiveTerminal: "all" | "get" | "run" | "values" =
    query.terminal === "await" || query.terminal === "execute"
      ? returnsRows
        ? "all"
        : "run"
      : query.terminal;

  if (query.driver === "bun-sqlite" || query.driver === "better-sqlite3") {
    if (effectiveTerminal === "run" || !proj) {
      if (effectiveTerminal === "values") {
        used.add("bunValues");
        return {
          code: `${refs.bunValues}(${clientExprJs}, ${sqlLit}, ${paramsArr})`,
          compiled,
          usedRuntime: used,
        };
      }
      used.add("bunRun");
      return {
        code: `${refs.bunRun}(${clientExprJs}, ${sqlLit}, ${paramsArr})`,
        compiled,
        usedRuntime: used,
      };
    }
    if (effectiveTerminal === "values") {
      used.add("bunValues");
      return {
        code: `${refs.bunValues}(${clientExprJs}, ${sqlLit}, ${paramsArr})`,
        compiled,
        usedRuntime: used,
      };
    }
    const hydratePos = emitHydrator(proj, "pos", refs, used);
    if (effectiveTerminal === "get") {
      used.add("bunGet");
      return {
        code: `${refs.bunGet}(${clientExprJs}, ${sqlLit}, ${paramsArr}, ${hydratePos})`,
        compiled,
        usedRuntime: used,
      };
    }
    used.add("bunAll");
    return {
      code: `${refs.bunAll}(${clientExprJs}, ${sqlLit}, ${paramsArr}, ${hydratePos})`,
      compiled,
      usedRuntime: used,
    };
  }

  if (query.driver === "d1") {
    if (effectiveTerminal === "run" || !proj) {
      if (effectiveTerminal === "values") {
        used.add("d1Values");
        return {
          code: `${refs.d1Values}(${clientExprJs}, ${sqlLit}, ${paramsArr})`,
          compiled,
          usedRuntime: used,
        };
      }
      used.add("d1Run");
      return {
        code: `${refs.d1Run}(${clientExprJs}, ${sqlLit}, ${paramsArr})`,
        compiled,
        usedRuntime: used,
      };
    }
    if (effectiveTerminal === "values") {
      used.add("d1Values");
      return {
        code: `${refs.d1Values}(${clientExprJs}, ${sqlLit}, ${paramsArr})`,
        compiled,
        usedRuntime: used,
      };
    }
    const hydratePos = emitHydrator(proj, "pos", refs, used);
    const hydrateObj = emitHydrator(proj, "obj", refs, used);
    if (effectiveTerminal === "get") {
      used.add("d1Get");
      return {
        code: `${refs.d1Get}(${clientExprJs}, ${sqlLit}, ${paramsArr}, ${hydratePos}, ${hydrateObj})`,
        compiled,
        usedRuntime: used,
      };
    }
    used.add("d1All");
    return {
      code: `${refs.d1All}(${clientExprJs}, ${sqlLit}, ${paramsArr}, ${hydratePos}, ${hydrateObj})`,
      compiled,
      usedRuntime: used,
    };
  }

  // Postgres drivers: postgres-js, node-postgres, neon-http, pglite
  if (effectiveTerminal === "run" || !proj) {
    used.add("pgRun");
    return {
      code: `${refs.pgRun}(${clientExprJs}, ${sqlLit}, ${paramsArr})`,
      compiled,
      usedRuntime: used,
    };
  }
  if (hasDuplicateSqlNames(proj)) {
    throw new AlloyDrizzleUnsupportedError(
      "Postgres projection has duplicate SQL column names (object hydration would collide); falling back",
    );
  }
  const hydrateObj = emitHydrator(proj, "obj", refs, used);
  used.add("pgAll");
  return {
    code: `${refs.pgAll}(${clientExprJs}, ${sqlLit}, ${paramsArr}, ${hydrateObj})`,
    compiled,
    usedRuntime: used,
  };
}
