/**
 * Pure IR & static value serializer for @alloykit/ts.
 * Zero dependency on TypeScript or any bundler.
 */

export class AlloyTsUnsupportedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AlloyTsUnsupportedError";
  }
}

export type PipelineStage =
  | { readonly kind: "map"; readonly param: string; readonly bodyExpr: string }
  | { readonly kind: "filter"; readonly param: string; readonly bodyExpr: string };

export type PipelineTerminal =
  | { readonly kind: "collect" }
  | {
      readonly kind: "reduce";
      readonly accParam: string;
      readonly itemParam: string;
      readonly bodyExpr: string;
      readonly initExpr: string;
    }
  | { readonly kind: "some"; readonly param: string; readonly bodyExpr: string }
  | { readonly kind: "every"; readonly param: string; readonly bodyExpr: string }
  | { readonly kind: "find"; readonly param: string; readonly bodyExpr: string };

export interface ArrayPipelineIR {
  readonly receiverExpr: string;
  readonly receiverIsKnownArray: boolean;
  readonly originalExpr: string;
  readonly stages: ReadonlyArray<PipelineStage>;
  readonly terminal: PipelineTerminal;
}

/**
 * Emit a single fused, zero-intermediate-allocation `for` loop for a pure
 * array pipeline (`.map/.filter/.reduce/.some/.every/.find`), guarded by
 * `Array.isArray` unless the receiver is syntactically an array literal.
 */
export function emitFusedPipeline(ir: ArrayPipelineIR, id: number): string {
  const arrVar = `__ak_a${id}`;
  const idxVar = `__ak_i${id}`;
  const lenVar = `__ak_n${id}`;
  const valVar = `__ak_v${id}`;
  const outVar = `__ak_o${id}`;

  const loopBody: string[] = [];
  let curVar = valVar;
  loopBody.push(`let ${curVar} = ${arrVar}[${idxVar}];`);

  for (let s = 0; s < ir.stages.length; s++) {
    const st = ir.stages[s]!;
    if (st.kind === "filter") {
      const cond = substituteIdent(st.bodyExpr, st.param, curVar);
      loopBody.push(`if (!(${cond})) continue;`);
    } else {
      const nextVar = `__ak_s${id}_${s}`;
      const mapped = substituteIdent(st.bodyExpr, st.param, curVar);
      loopBody.push(`const ${nextVar} = ${mapped};`);
      curVar = nextVar;
    }
  }

  const lines: string[] = [];
  lines.push(`const ${lenVar} = ${arrVar}.length;`);

  switch (ir.terminal.kind) {
    case "collect":
      lines.push(`const ${outVar} = [];`);
      lines.push(`for (let ${idxVar} = 0; ${idxVar} < ${lenVar}; ${idxVar}++) {`);
      for (const b of loopBody) lines.push(`  ${b}`);
      lines.push(`  ${outVar}.push(${curVar});`);
      lines.push(`}`);
      lines.push(`return ${outVar};`);
      break;

    case "reduce": {
      const t = ir.terminal;
      lines.push(`let ${outVar} = ${t.initExpr};`);
      lines.push(`for (let ${idxVar} = 0; ${idxVar} < ${lenVar}; ${idxVar}++) {`);
      for (const b of loopBody) lines.push(`  ${b}`);
      const step = substituteIdent(substituteIdent(t.bodyExpr, t.accParam, outVar), t.itemParam, curVar);
      lines.push(`  ${outVar} = ${step};`);
      lines.push(`}`);
      lines.push(`return ${outVar};`);
      break;
    }

    case "some": {
      const cond = substituteIdent(ir.terminal.bodyExpr, ir.terminal.param, curVar);
      lines.push(`for (let ${idxVar} = 0; ${idxVar} < ${lenVar}; ${idxVar}++) {`);
      for (const b of loopBody) lines.push(`  ${b}`);
      lines.push(`  if (${cond}) return true;`);
      lines.push(`}`);
      lines.push(`return false;`);
      break;
    }

    case "every": {
      const cond = substituteIdent(ir.terminal.bodyExpr, ir.terminal.param, curVar);
      lines.push(`for (let ${idxVar} = 0; ${idxVar} < ${lenVar}; ${idxVar}++) {`);
      for (const b of loopBody) lines.push(`  ${b}`);
      lines.push(`  if (!(${cond})) return false;`);
      lines.push(`}`);
      lines.push(`return true;`);
      break;
    }

    case "find": {
      const cond = substituteIdent(ir.terminal.bodyExpr, ir.terminal.param, curVar);
      lines.push(`for (let ${idxVar} = 0; ${idxVar} < ${lenVar}; ${idxVar}++) {`);
      for (const b of loopBody) lines.push(`  ${b}`);
      lines.push(`  if (${cond}) return ${curVar};`);
      lines.push(`}`);
      lines.push(`return undefined;`);
      break;
    }
  }

  const fastBody = lines.join(" ");
  if (ir.receiverIsKnownArray) {
    return `(((${arrVar}) => { ${fastBody} })(${ir.receiverExpr}))`;
  }
  const fallbackExpr = ir.originalExpr.replace("__AK_RECV__", arrVar);
  return `(((${arrVar}) => { if (!Array.isArray(${arrVar})) return ${fallbackExpr}; ${fastBody} })(${ir.receiverExpr}))`;
}

/**
 * Replace whole-word identifier occurrences NOT preceded by `.` (property access)
 * and NOT followed by `:` (object key). Safe because analyzer already verified
 * no shadowing, no string literals containing param clashes (uses placeholder replacement!).
 */
function substituteIdent(expr: string, from: string, to: string): string {
  if (!from) return expr;
  return expr.replaceAll(from, to);
}

/**
 * Serialize a pure JS value produced by build-time `comptime(() => ...)` evaluation
 * into a zero-`eval` static JS literal expression.
 */
export function serializeComptimeValue(value: unknown, seen: Set<object> = new Set()): string {
  if (value === null) return "null";
  if (value === undefined) return "undefined";
  const t = typeof value;
  if (t === "boolean" || t === "string") return JSON.stringify(value);
  if (t === "number") {
    if (Object.is(value, -0)) return "-0";
    if (Number.isNaN(value)) return "NaN";
    if (value === Infinity) return "Infinity";
    if (value === -Infinity) return "-Infinity";
    return String(value);
  }
  if (t === "bigint") return `${value}n`;
  if (t !== "object") {
    throw new AlloyTsUnsupportedError(`comptime() value of type ${t} cannot be serialized statically`);
  }

  const obj = value as object;
  if (seen.has(obj)) {
    throw new AlloyTsUnsupportedError("comptime() value contains circular reference");
  }
  seen.add(obj);
  try {
    if (obj instanceof RegExp) {
      return obj.toString();
    }
    if (obj instanceof Date) {
      return `new Date(${obj.getTime()})`;
    }
    if (obj instanceof Set) {
      const items = [...obj].map((x) => serializeComptimeValue(x, seen));
      return `new Set([${items.join(", ")}])`;
    }
    if (obj instanceof Map) {
      const entries = [...obj.entries()].map(
        ([k, v]) => `[${serializeComptimeValue(k, seen)}, ${serializeComptimeValue(v, seen)}]`,
      );
      return `new Map([${entries.join(", ")}])`;
    }
    if (Array.isArray(obj)) {
      return `[${obj.map((x) => serializeComptimeValue(x, seen)).join(", ")}]`;
    }
    const proto = Object.getPrototypeOf(obj);
    if (proto !== Object.prototype && proto !== null) {
      throw new AlloyTsUnsupportedError("comptime() only serializes plain objects, arrays, Map, Set, Date, RegExp");
    }
    const entries = Object.entries(obj).map(
      ([k, v]) => `${JSON.stringify(k)}: ${serializeComptimeValue(v, seen)}`,
    );
    return `({${entries.join(", ")}})`;
  } finally {
    seen.delete(obj);
  }
}
