/**
 * Zod v4 (`_zod.def`) and Zod v3 (`_def.typeName`) -> CompiledIR extractor.
 *
 * Pure object-graph inspection: zero dependency on `zod`.
 * Hard-fails with AlloySchemaCompileError on unsupported constructs (e.g. `.refine()`,
 * `.superRefine()`, `.transform()` closures, dynamic defaults) so `onUnsupported: "fallback"`
 * can gracefully retain native Zod for those specific sites.
 */

import {
  AlloySchemaCompileError,
  finalizeIR,
  getFiniteRecordKeys,
  isIdentityTransform,
  serializeConstValue,
  toRegexSpec,
  tryBuildDiscriminator,
  type BigIntCheckIR,
  type BigIntFormatIR,
  type CompiledIR,
  type ConstExprIR,
  type DateCheckIR,
  type IRNode,
  type LengthCheckIR,
  type NodeId,
  type NumberCheckIR,
  type NumberFormatIR,
  type ObjectModeIR,
  type ObjectPropertyIR,
  type PrimitiveLiteral,
  type SizeCheckIR,
  type StringCheckIR,
} from "./ir.js";

// ---------------------------------------------------------------------------
// Zod v4 raw shapes (`_zod.def`)
// ---------------------------------------------------------------------------

interface RawV4CheckDef {
  check?: string;
  format?: string;
  pattern?: RegExp;
  minimum?: number;
  maximum?: number;
  length?: number;
  size?: number;
  value?: unknown;
  inclusive?: boolean;
  prefix?: string;
  suffix?: string;
  includes?: string;
  position?: number;
  protocol?: RegExp;
  hostname?: RegExp;
  normalize?: boolean;
  alg?: string;
  tx?: (v: unknown) => unknown;
  [k: string]: unknown;
}

interface RawV4Check {
  _zod?: { def?: RawV4CheckDef };
}

interface RawV4Def {
  type: string;
  coerce?: boolean;
  checks?: ReadonlyArray<RawV4Check>;
  check?: string;
  format?: string;
  pattern?: RegExp;
  protocol?: RegExp;
  hostname?: RegExp;
  normalize?: boolean;
  alg?: string;
  values?: ReadonlyArray<unknown>;
  entries?: Record<string, string | number>;
  shape?: Record<string, unknown>;
  catchall?: unknown;
  element?: unknown;
  items?: ReadonlyArray<unknown>;
  rest?: unknown;
  keyType?: unknown;
  valueType?: unknown;
  partial?: boolean;
  mode?: string;
  innerType?: unknown;
  defaultValue?: unknown;
  catchValue?: (ctx: unknown) => unknown;
  options?: ReadonlyArray<unknown>;
  discriminator?: string;
  inclusive?: boolean;
  left?: unknown;
  right?: unknown;
  in?: unknown;
  out?: unknown;
  getter?: () => unknown;
  transform?: unknown;
  reverseTransform?: unknown;
  [k: string]: unknown;
}

// ---------------------------------------------------------------------------
// Zod v3 raw shapes (`_def.typeName`)
// ---------------------------------------------------------------------------

interface RawV3Check {
  kind: string;
  value?: unknown;
  inclusive?: boolean;
  regex?: RegExp;
  position?: number;
  precision?: number | null;
  offset?: boolean;
  local?: boolean;
  version?: string;
  [k: string]: unknown;
}

interface RawV3Def {
  typeName: string;
  coerce?: boolean;
  checks?: ReadonlyArray<RawV3Check>;
  value?: unknown;
  values?: ReadonlyArray<unknown> | Record<string, string | number>;
  shape?: (() => Record<string, unknown>) | Record<string, unknown>;
  unknownKeys?: "strip" | "strict" | "passthrough";
  catchall?: unknown;
  type?: unknown;
  minLength?: { value: number } | null;
  maxLength?: { value: number } | null;
  exactLength?: { value: number } | null;
  minSize?: { value: number } | null;
  maxSize?: { value: number } | null;
  items?: ReadonlyArray<unknown>;
  rest?: unknown;
  keyType?: unknown;
  valueType?: unknown;
  innerType?: unknown;
  defaultValue?: () => unknown;
  catchValue?: (ctx: unknown) => unknown;
  options?: ReadonlyArray<unknown>;
  discriminator?: string;
  left?: unknown;
  right?: unknown;
  in?: unknown;
  out?: unknown;
  getter?: () => unknown;
  schema?: unknown;
  effect?: { type?: string; transform?: unknown };
  [k: string]: unknown;
}

function getV4Def(value: unknown): RawV4Def | null {
  if (typeof value !== "object" || value === null || !("_zod" in value)) return null;
  const zod = (value as { _zod?: unknown })._zod;
  if (typeof zod !== "object" || zod === null || !("def" in zod)) return null;
  const def = (zod as { def?: unknown }).def;
  if (typeof def !== "object" || def === null || !("type" in def)) return null;
  return typeof (def as { type?: unknown }).type === "string" ? (def as RawV4Def) : null;
}

function getV4Traits(value: unknown): ReadonlySet<string> | null {
  if (typeof value !== "object" || value === null || !("_zod" in value)) return null;
  const zod = (value as { _zod?: unknown })._zod;
  if (typeof zod !== "object" || zod === null || !("traits" in zod)) return null;
  const traits = (zod as { traits?: unknown }).traits;
  return traits instanceof Set ? (traits as ReadonlySet<string>) : null;
}

function getV3Def(value: unknown): RawV3Def | null {
  if (typeof value !== "object" || value === null || !("_def" in value)) return null;
  if ("_zod" in value) return null;
  const def = (value as { _def?: unknown })._def;
  if (typeof def !== "object" || def === null || !("typeName" in def)) return null;
  return typeof (def as { typeName?: unknown }).typeName === "string" ? (def as RawV3Def) : null;
}

export function isZodSchema(value: unknown): boolean {
  return getV4Def(value) !== null || getV3Def(value) !== null;
}

function fail(path: string, message: string): never {
  throw new AlloySchemaCompileError(path, message, "alloykit/zod");
}

function parseNumberFormat(format: unknown): NumberFormatIR | null {
  switch (format) {
    case "safeint":
    case "int32":
    case "uint32":
    case "float32":
    case "float64":
      return format;
    default:
      return null;
  }
}

function parseBigIntFormat(format: unknown): BigIntFormatIR | null {
  switch (format) {
    case "int64":
    case "uint64":
      return format;
    default:
      return null;
  }
}

function getZodEnumValues(entries: Record<string, string | number>): Array<string | number> {
  const numericValues = Object.values(entries).filter((v): v is number => typeof v === "number");
  return Object.entries(entries)
    .filter(([k]) => !numericValues.includes(+k))
    .map(([, v]) => v);
}

function isDeepEqualConst(a: ConstExprIR, b: ConstExprIR): boolean {
  if (a.kind === "primitive" && b.kind === "primitive") return Object.is(a.value, b.value);
  if (a.kind === "date" && b.kind === "date") return Object.is(a.ms, b.ms);
  if (a.kind === "array" && b.kind === "array") {
    return a.items.length === b.items.length && a.items.every((item, i) => isDeepEqualConst(item, b.items[i]!));
  }
  if (a.kind === "object" && b.kind === "object") {
    return (
      a.entries.length === b.entries.length &&
      a.entries.every(([k, v], i) => b.entries[i]![0] === k && isDeepEqualConst(v, b.entries[i]![1]))
    );
  }
  return false;
}

function extractStaticFnConst(
  fn: (ctx: unknown) => unknown,
  path: string,
  label: string,
): ConstExprIR {
  const trap = new Proxy(
    {},
    {
      get(_target, prop) {
        fail(path, `dynamic ${label} callback accesses context property '${String(prop)}'`);
      },
    },
  );
  let v1: unknown;
  let v2: unknown;
  try {
    v1 = fn(trap);
    v2 = fn(trap);
  } catch (err) {
    if (err instanceof AlloySchemaCompileError) throw err;
    fail(path, `dynamic ${label} callback threw during AOT evaluation`);
  }
  const c1 = serializeConstValue(v1, path);
  const c2 = serializeConstValue(v2, path);
  if (!isDeepEqualConst(c1, c2)) {
    fail(path, `non-deterministic ${label} callback cannot be compiled AOT`);
  }
  return c1;
}

function recognizeStringOverwrite(
  tx: (v: unknown) => unknown,
): "trim" | "toLowerCase" | "toUpperCase" | null {
  const src = tx.toString().replace(/\s+/g, " ").trim();
  if (/^\(?\s*(\w+)\s*\)?\s*=>\s*\1\.trim\(\)$/.test(src)) return "trim";
  if (/^\(?\s*(\w+)\s*\)?\s*=>\s*\1\.toLowerCase\(\)$/.test(src)) return "toLowerCase";
  if (/^\(?\s*(\w+)\s*\)?\s*=>\s*\1\.toUpperCase\(\)$/.test(src)) return "toUpperCase";
  return null;
}

// ---------------------------------------------------------------------------
// Zod v4 extractor
// ---------------------------------------------------------------------------

function assertNoUnsupportedV4Checks(def: RawV4Def, path: string): void {
  if (def.checks && def.checks.length > 0) {
    const names = def.checks.map((c) => c._zod?.def?.check ?? "unknown").join(", ");
    fail(path, `unsupported checks [${names}] on '${def.type}'`);
  }
}

function extractV4StringFormatCheck(raw: RawV4CheckDef, path: string): StringCheckIR {
  const fmt = raw.format ?? "unknown";
  if (fmt === "starts_with" && typeof raw.prefix === "string") return { kind: "starts_with", prefix: raw.prefix };
  if (fmt === "ends_with" && typeof raw.suffix === "string") return { kind: "ends_with", suffix: raw.suffix };
  if (fmt === "includes" && typeof raw.includes === "string") {
    return { kind: "includes", needle: raw.includes, position: raw.position };
  }
  if (fmt === "url") {
    return {
      kind: "url",
      protocol: raw.protocol ? toRegexSpec(raw.protocol, path) : undefined,
      hostname: raw.hostname ? toRegexSpec(raw.hostname, path) : undefined,
      normalize: Boolean(raw.normalize),
    };
  }
  if (fmt === "jwt") return { kind: "jwt", alg: raw.alg };
  if (fmt === "ipv6") return { kind: "ipv6" };
  if (fmt === "cidrv6") return { kind: "cidrv6" };
  if (fmt === "base64") return { kind: "base64" };
  if (fmt === "base64url") return { kind: "base64url" };
  if (fmt === "credit_card") return { kind: "credit_card" };
  if (fmt === "iban") return { kind: "iban" };
  if (raw.pattern instanceof RegExp) {
    return { kind: "regex", pattern: toRegexSpec(raw.pattern, path), format: fmt };
  }
  fail(path, `unsupported Zod string format '${fmt}'`);
}

function extractV4StringChecks(def: RawV4Def, path: string): StringCheckIR[] {
  const checks: StringCheckIR[] = [];
  if (def.check === "string_format" || def.format !== undefined) {
    checks.push(extractV4StringFormatCheck(def, path));
  }
  for (const c of def.checks ?? []) {
    const cd = c._zod?.def;
    if (!cd?.check) fail(path, "malformed check on string schema");
    switch (cd.check) {
      case "min_length":
        if (typeof cd.minimum !== "number") fail(path, "invalid min_length");
        checks.push({ kind: "min_length", min: cd.minimum });
        break;
      case "max_length":
        if (typeof cd.maximum !== "number") fail(path, "invalid max_length");
        checks.push({ kind: "max_length", max: cd.maximum });
        break;
      case "length_equals":
        if (typeof cd.length !== "number") fail(path, "invalid length_equals");
        checks.push({ kind: "length_equals", length: cd.length });
        break;
      case "string_format":
        checks.push(extractV4StringFormatCheck(cd, path));
        break;
      case "overwrite": {
        if (typeof cd.tx !== "function") fail(path, "invalid overwrite check");
        const op = recognizeStringOverwrite(cd.tx);
        if (!op) fail(path, "custom .overwrite() closure cannot be compiled AOT");
        checks.push({ kind: "overwrite", op });
        break;
      }
      default:
        fail(path, `unsupported string check '${cd.check}'`);
    }
  }
  return checks;
}

function extractV4NumberChecks(def: RawV4Def, path: string): NumberCheckIR[] {
  const checks: NumberCheckIR[] = [];
  if (def.check === "number_format" && typeof def.format === "string") {
    const fmt = parseNumberFormat(def.format);
    if (!fmt) fail(path, `unsupported number format '${def.format}'`);
    checks.push({ kind: "format", format: fmt });
  }
  for (const c of def.checks ?? []) {
    const cd = c._zod?.def;
    if (!cd?.check) fail(path, "malformed check on number schema");
    switch (cd.check) {
      case "number_format": {
        const fmt = parseNumberFormat(cd.format);
        if (!fmt) fail(path, `unsupported number format '${String(cd.format)}'`);
        checks.push({ kind: "format", format: fmt });
        break;
      }
      case "greater_than":
        if (typeof cd.value !== "number") fail(path, "non-numeric greater_than check");
        checks.push({ kind: "gt", value: cd.value, inclusive: Boolean(cd.inclusive) });
        break;
      case "less_than":
        if (typeof cd.value !== "number") fail(path, "non-numeric less_than check");
        checks.push({ kind: "lt", value: cd.value, inclusive: Boolean(cd.inclusive) });
        break;
      case "multiple_of":
        if (typeof cd.value !== "number") fail(path, "non-numeric multiple_of check");
        checks.push({ kind: "multiple_of", value: cd.value });
        break;
      default:
        fail(path, `unsupported number check '${cd.check}'`);
    }
  }
  return checks;
}

function extractV4BigIntChecks(def: RawV4Def, path: string): BigIntCheckIR[] {
  const checks: BigIntCheckIR[] = [];
  if (def.check === "bigint_format" && typeof def.format === "string") {
    const fmt = parseBigIntFormat(def.format);
    if (!fmt) fail(path, `unsupported bigint format '${def.format}'`);
    checks.push({ kind: "format", format: fmt });
  }
  for (const c of def.checks ?? []) {
    const cd = c._zod?.def;
    if (!cd?.check) fail(path, "malformed check on bigint schema");
    switch (cd.check) {
      case "bigint_format": {
        const fmt = parseBigIntFormat(cd.format);
        if (!fmt) fail(path, `unsupported bigint format '${String(cd.format)}'`);
        checks.push({ kind: "format", format: fmt });
        break;
      }
      case "greater_than":
        if (typeof cd.value !== "bigint") fail(path, "non-bigint greater_than check");
        checks.push({ kind: "gt", value: cd.value, inclusive: Boolean(cd.inclusive) });
        break;
      case "less_than":
        if (typeof cd.value !== "bigint") fail(path, "non-bigint less_than check");
        checks.push({ kind: "lt", value: cd.value, inclusive: Boolean(cd.inclusive) });
        break;
      case "multiple_of":
        if (typeof cd.value !== "bigint") fail(path, "non-bigint multiple_of check");
        checks.push({ kind: "multiple_of", value: cd.value });
        break;
      default:
        fail(path, `unsupported bigint check '${cd.check}'`);
    }
  }
  return checks;
}

function extractV4DateChecks(def: RawV4Def, path: string): DateCheckIR[] {
  const checks: DateCheckIR[] = [];
  for (const c of def.checks ?? []) {
    const cd = c._zod?.def;
    if (!cd?.check) fail(path, "malformed check on date schema");
    const ms = cd.value instanceof Date ? cd.value.getTime() : typeof cd.value === "number" ? cd.value : Number.NaN;
    if (Number.isNaN(ms)) fail(path, `invalid date bound in '${cd.check}'`);
    switch (cd.check) {
      case "greater_than":
        checks.push({ kind: "gt", valueMs: ms, inclusive: Boolean(cd.inclusive) });
        break;
      case "less_than":
        checks.push({ kind: "lt", valueMs: ms, inclusive: Boolean(cd.inclusive) });
        break;
      default:
        fail(path, `unsupported date check '${cd.check}'`);
    }
  }
  return checks;
}

function extractV4LengthChecks(def: RawV4Def, path: string): LengthCheckIR[] {
  const checks: LengthCheckIR[] = [];
  for (const c of def.checks ?? []) {
    const cd = c._zod?.def;
    if (!cd?.check) fail(path, "malformed check on array schema");
    switch (cd.check) {
      case "min_length":
        if (typeof cd.minimum !== "number") fail(path, "invalid min_length");
        checks.push({ kind: "min_length", min: cd.minimum });
        break;
      case "max_length":
        if (typeof cd.maximum !== "number") fail(path, "invalid max_length");
        checks.push({ kind: "max_length", max: cd.maximum });
        break;
      case "length_equals":
        if (typeof cd.length !== "number") fail(path, "invalid length_equals");
        checks.push({ kind: "length_equals", length: cd.length });
        break;
      default:
        fail(path, `unsupported array check '${cd.check}'`);
    }
  }
  return checks;
}

function extractV4SizeChecks(def: RawV4Def, path: string): SizeCheckIR[] {
  const checks: SizeCheckIR[] = [];
  for (const c of def.checks ?? []) {
    const cd = c._zod?.def;
    if (!cd?.check) fail(path, "malformed check on sizable schema");
    switch (cd.check) {
      case "min_size":
        if (typeof cd.minimum !== "number") fail(path, "invalid min_size");
        checks.push({ kind: "min_size", min: cd.minimum });
        break;
      case "max_size":
        if (typeof cd.maximum !== "number") fail(path, "invalid max_size");
        checks.push({ kind: "max_size", max: cd.maximum });
        break;
      case "size_equals":
        if (typeof cd.size !== "number") fail(path, "invalid size_equals");
        checks.push({ kind: "size_equals", size: cd.size });
        break;
      default:
        fail(path, `unsupported size check '${cd.check}'`);
    }
  }
  return checks;
}

// ---------------------------------------------------------------------------
// Zod v3 format regexes (exact Zod v3 defaults)
// ---------------------------------------------------------------------------

const ZOD_V3_EMAIL_RE = /^(?!\.)(?!.*\.\.)([A-Z0-9_'+\-\.]*)[A-Z0-9_+-]@([A-Z0-9][A-Z0-9\-]*\.)+[A-Z]{2,}$/i;
const ZOD_V3_UUID_RE = /^[0-9a-fA-F]{8}\b-[0-9a-fA-F]{4}\b-[0-9a-fA-F]{4}\b-[0-9a-fA-F]{4}\b-[0-9a-fA-F]{12}$/i;

function extractV3StringChecks(def: RawV3Def, path: string): StringCheckIR[] {
  const checks: StringCheckIR[] = [];
  for (const c of def.checks ?? []) {
    switch (c.kind) {
      case "min":
        if (typeof c.value !== "number") fail(path, "invalid v3 string min");
        checks.push({ kind: "min_length", min: c.value });
        break;
      case "max":
        if (typeof c.value !== "number") fail(path, "invalid v3 string max");
        checks.push({ kind: "max_length", max: c.value });
        break;
      case "length":
        if (typeof c.value !== "number") fail(path, "invalid v3 string length");
        checks.push({ kind: "length_equals", length: c.value });
        break;
      case "email":
        checks.push({ kind: "regex", pattern: toRegexSpec(ZOD_V3_EMAIL_RE, path), format: "email" });
        break;
      case "uuid":
        checks.push({ kind: "regex", pattern: toRegexSpec(ZOD_V3_UUID_RE, path), format: "uuid" });
        break;
      case "url":
        checks.push({ kind: "url", protocol: undefined, hostname: undefined, normalize: false, preserveRaw: true });
        break;
      case "regex":
        if (!(c.regex instanceof RegExp)) fail(path, "invalid v3 regex");
        checks.push({ kind: "regex", pattern: toRegexSpec(c.regex, path), format: "regex" });
        break;
      case "startsWith":
        if (typeof c.value !== "string") fail(path, "invalid v3 startsWith");
        checks.push({ kind: "starts_with", prefix: c.value });
        break;
      case "endsWith":
        if (typeof c.value !== "string") fail(path, "invalid v3 endsWith");
        checks.push({ kind: "ends_with", suffix: c.value });
        break;
      case "includes":
        if (typeof c.value !== "string") fail(path, "invalid v3 includes");
        checks.push({ kind: "includes", needle: c.value, position: c.position });
        break;
      case "trim":
        checks.push({ kind: "overwrite", op: "trim" });
        break;
      case "toLowerCase":
        checks.push({ kind: "overwrite", op: "toLowerCase" });
        break;
      case "toUpperCase":
        checks.push({ kind: "overwrite", op: "toUpperCase" });
        break;
      default:
        fail(path, `unsupported Zod v3 string check '${c.kind}'`);
    }
  }
  return checks;
}

function extractV3NumberChecks(def: RawV3Def, path: string): NumberCheckIR[] {
  const checks: NumberCheckIR[] = [];
  for (const c of def.checks ?? []) {
    switch (c.kind) {
      case "int":
        checks.push({ kind: "format", format: "integer" });
        break;
      case "finite":
        // Already enforced by default finite number check
        break;
      case "min":
        if (typeof c.value !== "number") fail(path, "invalid v3 number min");
        checks.push({ kind: "gt", value: c.value, inclusive: c.inclusive !== false });
        break;
      case "max":
        if (typeof c.value !== "number") fail(path, "invalid v3 number max");
        checks.push({ kind: "lt", value: c.value, inclusive: c.inclusive !== false });
        break;
      case "multipleOf":
        if (typeof c.value !== "number") fail(path, "invalid v3 multipleOf");
        checks.push({ kind: "multiple_of", value: c.value });
        break;
      default:
        fail(path, `unsupported Zod v3 number check '${c.kind}'`);
    }
  }
  return checks;
}

export function extractZodIR(schema: unknown): CompiledIR {
  const nodes: Array<IRNode | undefined> = [];
  const seen = new Map<object, NodeId>();

  function visit(raw: unknown, path: string): NodeId {
    if (typeof raw !== "object" || raw === null) {
      fail(path, "expected a Zod v3 or v4 schema object");
    }
    const existing = seen.get(raw);
    if (existing !== undefined) return existing;

    const v4 = getV4Def(raw);
    if (v4) return visitV4(raw, v4, path);

    const v3 = getV3Def(raw);
    if (v3) return visitV3(raw, v3, path);

    fail(path, "object is not a recognized Zod v3 or v4 schema");
  }

  function visitV4(raw: object, def: RawV4Def, path: string): NodeId {
    if (def.type === "lazy") {
      assertNoUnsupportedV4Checks(def, path);
      if (typeof def.getter !== "function") fail(path, "malformed z.lazy() schema");
      const id = nodes.length;
      nodes.push(undefined);
      seen.set(raw, id);
      const target = def.getter();
      const targetDef = getV4Def(target);
      if (!target || typeof target !== "object" || !targetDef) {
        fail(path, "z.lazy() getter did not return a Zod v4 schema");
      }
      const existingTargetId = seen.get(target);
      if (existingTargetId === undefined) {
        seen.set(target, id);
        nodes[id] = buildV4Node(target, targetDef, path);
        return id;
      }
      const targetNode = nodes[existingTargetId];
      if (!targetNode) fail(path, "direct cyclic z.lazy(() => self) without container");
      nodes[id] = targetNode;
      return id;
    }

    if (
      def.type === "pipe" &&
      typeof def.transform !== "function" &&
      typeof def.reverseTransform !== "function"
    ) {
      const outDef = getV4Def(def.out);
      if (outDef?.type === "transform" && isIdentityTransform(outDef.transform)) {
        assertNoUnsupportedV4Checks(def, path);
        assertNoUnsupportedV4Checks(outDef, `${path}(out)`);
        const innerId = visit(def.in, path);
        seen.set(raw, innerId);
        return innerId;
      }
    }

    const id = nodes.length;
    nodes.push(undefined);
    seen.set(raw, id);
    nodes[id] = buildV4Node(raw, def, path);
    return id;
  }

  function buildV4Node(raw: object, def: RawV4Def, path: string): IRNode {
    switch (def.type) {
      case "string":
        return { kind: "string", coerce: Boolean(def.coerce), checks: extractV4StringChecks(def, path) };
      case "number":
        return { kind: "number", coerce: Boolean(def.coerce), checks: extractV4NumberChecks(def, path) };
      case "bigint":
        return { kind: "bigint", coerce: Boolean(def.coerce), checks: extractV4BigIntChecks(def, path) };
      case "boolean":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "boolean", coerce: Boolean(def.coerce) };
      case "date":
        return { kind: "date", coerce: Boolean(def.coerce), checks: extractV4DateChecks(def, path) };
      case "null":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "null" };
      case "undefined":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "undefined" };
      case "void":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "void" };
      case "nan":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "nan" };
      case "any":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "any" };
      case "unknown":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "unknown" };
      case "never":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "never" };
      case "literal": {
        assertNoUnsupportedV4Checks(def, path);
        const values: PrimitiveLiteral[] = [];
        for (const v of def.values ?? []) {
          if (
            v === null ||
            v === undefined ||
            typeof v === "string" ||
            typeof v === "number" ||
            typeof v === "bigint" ||
            typeof v === "boolean"
          ) {
            values.push(v);
          } else {
            fail(path, `unsupported literal value of type '${typeof v}'`);
          }
        }
        return { kind: "literal", values };
      }
      case "enum": {
        assertNoUnsupportedV4Checks(def, path);
        if (!def.entries || typeof def.entries !== "object") fail(path, "malformed enum schema");
        return { kind: "enum", values: getZodEnumValues(def.entries) };
      }
      case "object": {
        assertNoUnsupportedV4Checks(def, path);
        const shape = def.shape ?? {};
        const properties: ObjectPropertyIR[] = [];
        for (const [key, propSchema] of Object.entries(shape)) {
          properties.push({ key, schema: visit(propSchema, `${path}.${key}`) });
        }
        let mode: ObjectModeIR = { kind: "strip" };
        if (def.catchall !== undefined && def.catchall !== null) {
          const catchDef = getV4Def(def.catchall);
          if (!catchDef) fail(path, "malformed object catchall schema");
          if (catchDef.type === "never") {
            mode = { kind: "strict" };
          } else if (catchDef.type === "unknown" && (!catchDef.checks || catchDef.checks.length === 0)) {
            mode = { kind: "loose" };
          } else {
            mode = { kind: "catchall", schema: visit(def.catchall, `${path}[*]`) };
          }
        }
        return { kind: "object", mode, properties };
      }
      case "array":
        return { kind: "array", element: visit(def.element, `${path}[]`), checks: extractV4LengthChecks(def, path) };
      case "tuple": {
        assertNoUnsupportedV4Checks(def, path);
        const items = (def.items ?? []).map((item, i) => visit(item, `${path}[${i}]`));
        const rest = def.rest ? visit(def.rest, `${path}[...rest]`) : null;
        return { kind: "tuple", items, rest };
      }
      case "record": {
        assertNoUnsupportedV4Checks(def, path);
        if (def.mode === "loose") {
          fail(path, "z.looseRecord() is not supported AOT");
        }
        const key = visit(def.keyType, `${path}.<key>`);
        const value = visit(def.valueType, `${path}.<value>`);
        const partial = Boolean(def.partial);
        const requiredKeys = partial ? null : getFiniteRecordKeys(nodes, key);
        return { kind: "record", key, value, partial, requiredKeys };
      }
      case "set":
        return { kind: "set", value: visit(def.valueType, `${path}.<set>`), checks: extractV4SizeChecks(def, path) };
      case "map":
        return {
          kind: "map",
          key: visit(def.keyType, `${path}.<mapKey>`),
          value: visit(def.valueType, `${path}.<mapValue>`),
          checks: extractV4SizeChecks(def, path),
        };
      case "optional": {
        assertNoUnsupportedV4Checks(def, path);
        const traits = getV4Traits(raw);
        const isExact = Boolean(traits?.has("$ZodExactOptional") || traits?.has("ZodExactOptional"));
        return isExact
          ? { kind: "optional", inner: visit(def.innerType, path), exact: true }
          : { kind: "optional", inner: visit(def.innerType, path) };
      }
      case "nullable":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "nullable", inner: visit(def.innerType, path) };
      case "nonoptional":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "nonoptional", inner: visit(def.innerType, path) };
      case "readonly":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "readonly", inner: visit(def.innerType, path) };
      case "default": {
        assertNoUnsupportedV4Checks(def, path);
        const val = extractStaticFnConst(() => def.defaultValue, path, ".default()");
        return { kind: "default", inner: visit(def.innerType, path), value: val };
      }
      case "prefault": {
        assertNoUnsupportedV4Checks(def, path);
        const val = extractStaticFnConst(() => def.defaultValue, path, ".prefault()");
        return { kind: "prefault", inner: visit(def.innerType, path), value: val };
      }
      case "catch": {
        assertNoUnsupportedV4Checks(def, path);
        if (typeof def.catchValue !== "function") fail(path, "malformed .catch() schema");
        const val = extractStaticFnConst(def.catchValue, path, ".catch()");
        return { kind: "catch", inner: visit(def.innerType, path), value: val };
      }
      case "union": {
        assertNoUnsupportedV4Checks(def, path);
        const traits = getV4Traits(raw);
        if (
          traits?.has("$ZodXor") ||
          traits?.has("ZodXor") ||
          (def.inclusive === false && !def.discriminator)
        ) {
          fail(path, "z.xor() exclusive union is not supported AOT");
        }
        const optionIds = (def.options ?? []).map((opt, i) => visit(opt, `${path}|[${i}]`));
        const discriminator = tryBuildDiscriminator(nodes, optionIds, def.discriminator);
        return { kind: "union", options: optionIds, discriminator };
      }
      case "intersection":
        assertNoUnsupportedV4Checks(def, path);
        return { kind: "intersection", left: visit(def.left, `${path}&L`), right: visit(def.right, `${path}&R`) };
      case "pipe":
        assertNoUnsupportedV4Checks(def, path);
        if (typeof def.transform === "function" || typeof def.reverseTransform === "function") {
          fail(path, "z.codec() / z.stringbool() transform pipes cannot be compiled AOT");
        }
        return { kind: "pipe", in: visit(def.in, `${path}(in)`), out: visit(def.out, `${path}(out)`) };
      default:
        fail(path, `unsupported Zod v4 schema type '${def.type}'`);
    }
  }

  function visitV3(raw: object, def: RawV3Def, path: string): NodeId {
    if (def.typeName === "ZodBranded") {
      const innerId = visit(def.type, path);
      seen.set(raw, innerId);
      return innerId;
    }
    if (def.typeName === "ZodEffects") {
      if (def.effect?.type === "transform" && isIdentityTransform(def.effect.transform)) {
        const innerId = visit(def.schema, path);
        seen.set(raw, innerId);
        return innerId;
      }
      fail(path, `Zod v3 effect '${def.effect?.type ?? "unknown"}' cannot be compiled AOT`);
    }
    if (def.typeName === "ZodLazy") {
      if (typeof def.getter !== "function") fail(path, "malformed Zod v3 lazy schema");
      const id = nodes.length;
      nodes.push(undefined);
      seen.set(raw, id);
      const target = def.getter();
      const targetDef = getV3Def(target);
      if (!target || typeof target !== "object" || !targetDef) {
        fail(path, "Zod v3 lazy getter did not return a Zod v3 schema");
      }
      const existingTargetId = seen.get(target);
      if (existingTargetId === undefined) {
        seen.set(target, id);
        nodes[id] = buildV3Node(targetDef, path);
        return id;
      }
      const targetNode = nodes[existingTargetId];
      if (!targetNode) fail(path, "direct cyclic Zod v3 lazy schema");
      nodes[id] = targetNode;
      return id;
    }

    const id = nodes.length;
    nodes.push(undefined);
    seen.set(raw, id);
    nodes[id] = buildV3Node(def, path);
    return id;
  }

  function buildV3Node(def: RawV3Def, path: string): IRNode {
    switch (def.typeName) {
      case "ZodString":
        return {
          kind: "string",
          coerce: Boolean(def.coerce),
          checks: extractV3StringChecks(def, path),
          lengthUnit: "utf16",
        };
      case "ZodNumber":
        return { kind: "number", coerce: Boolean(def.coerce), checks: extractV3NumberChecks(def, path) };
      case "ZodBigInt": {
        const checks: BigIntCheckIR[] = [];
        for (const c of def.checks ?? []) {
          if (c.kind === "min" && typeof c.value === "bigint") {
            checks.push({ kind: "gt", value: c.value, inclusive: c.inclusive !== false });
          } else if (c.kind === "max" && typeof c.value === "bigint") {
            checks.push({ kind: "lt", value: c.value, inclusive: c.inclusive !== false });
          } else if (c.kind === "multipleOf" && typeof c.value === "bigint") {
            checks.push({ kind: "multiple_of", value: c.value });
          } else {
            fail(path, `unsupported Zod v3 bigint check '${c.kind}'`);
          }
        }
        return { kind: "bigint", coerce: Boolean(def.coerce), checks };
      }
      case "ZodBoolean":
        return { kind: "boolean", coerce: Boolean(def.coerce) };
      case "ZodDate": {
        const checks: DateCheckIR[] = [];
        for (const c of def.checks ?? []) {
          if (c.kind === "min" && typeof c.value === "number") {
            checks.push({ kind: "gt", valueMs: c.value, inclusive: true });
          } else if (c.kind === "max" && typeof c.value === "number") {
            checks.push({ kind: "lt", valueMs: c.value, inclusive: true });
          } else {
            fail(path, `unsupported Zod v3 date check '${c.kind}'`);
          }
        }
        return { kind: "date", coerce: Boolean(def.coerce), checks };
      }
      case "ZodNull":
        return { kind: "null" };
      case "ZodUndefined":
        return { kind: "undefined" };
      case "ZodVoid":
        return { kind: "void" };
      case "ZodNaN":
        return { kind: "nan" };
      case "ZodAny":
        return { kind: "any" };
      case "ZodUnknown":
        return { kind: "unknown" };
      case "ZodNever":
        return { kind: "never" };
      case "ZodLiteral": {
        const v = def.value;
        if (
          v === null ||
          v === undefined ||
          typeof v === "string" ||
          typeof v === "number" ||
          typeof v === "bigint" ||
          typeof v === "boolean"
        ) {
          return { kind: "literal", values: [v] };
        }
        fail(path, `unsupported Zod v3 literal value of type '${typeof v}'`);
      }
      case "ZodEnum": {
        if (!Array.isArray(def.values)) fail(path, "malformed Zod v3 enum");
        const values = def.values.filter((v): v is string | number => typeof v === "string" || typeof v === "number");
        if (values.length !== def.values.length) fail(path, "non-string/number Zod v3 enum value");
        return { kind: "enum", values };
      }
      case "ZodNativeEnum": {
        if (!def.values || typeof def.values !== "object" || Array.isArray(def.values)) {
          fail(path, "malformed Zod v3 nativeEnum");
        }
        return { kind: "enum", values: getZodEnumValues(def.values as Record<string, string | number>) };
      }
      case "ZodObject": {
        const shapeObj = typeof def.shape === "function" ? def.shape() : def.shape ?? {};
        const properties: ObjectPropertyIR[] = [];
        for (const [key, propSchema] of Object.entries(shapeObj)) {
          properties.push({ key, schema: visit(propSchema, `${path}.${key}`) });
        }
        let mode: ObjectModeIR = { kind: "strip" };
        const catchDef = def.catchall ? getV3Def(def.catchall) : null;
        if (catchDef && catchDef.typeName !== "ZodNever") {
          mode = { kind: "catchall", schema: visit(def.catchall, `${path}[*]`) };
        } else if (def.unknownKeys === "strict") {
          mode = { kind: "strict" };
        } else if (def.unknownKeys === "passthrough") {
          mode = { kind: "loose" };
        }
        return { kind: "object", mode, properties };
      }
      case "ZodArray": {
        const checks: LengthCheckIR[] = [];
        if (def.minLength) checks.push({ kind: "min_length", min: def.minLength.value });
        if (def.maxLength) checks.push({ kind: "max_length", max: def.maxLength.value });
        if (def.exactLength) checks.push({ kind: "length_equals", length: def.exactLength.value });
        return { kind: "array", element: visit(def.type, `${path}[]`), checks };
      }
      case "ZodTuple": {
        const items = (def.items ?? []).map((item, i) => visit(item, `${path}[${i}]`));
        const rest = def.rest ? visit(def.rest, `${path}[...rest]`) : null;
        return { kind: "tuple", items, rest };
      }
      case "ZodRecord": {
        const key = visit(def.keyType, `${path}.<key>`);
        const value = visit(def.valueType, `${path}.<value>`);
        return { kind: "record", key, value, partial: true, requiredKeys: null };
      }
      case "ZodSet": {
        const checks: SizeCheckIR[] = [];
        if (def.minSize) checks.push({ kind: "min_size", min: def.minSize.value });
        if (def.maxSize) checks.push({ kind: "max_size", max: def.maxSize.value });
        return { kind: "set", value: visit(def.valueType, `${path}.<set>`), checks };
      }
      case "ZodMap":
        return {
          kind: "map",
          key: visit(def.keyType, `${path}.<mapKey>`),
          value: visit(def.valueType, `${path}.<mapValue>`),
          checks: [],
        };
      case "ZodOptional":
        return { kind: "optional", inner: visit(def.innerType, path) };
      case "ZodNullable":
        return { kind: "nullable", inner: visit(def.innerType, path) };
      case "ZodReadonly":
        return { kind: "readonly", inner: visit(def.innerType, path) };
      case "ZodDefault": {
        if (typeof def.defaultValue !== "function") fail(path, "malformed Zod v3 default");
        const val = extractStaticFnConst(def.defaultValue, path, ".default()");
        return { kind: "default", inner: visit(def.innerType, path), value: val };
      }
      case "ZodCatch": {
        if (typeof def.catchValue !== "function") fail(path, "malformed Zod v3 catch");
        const val = extractStaticFnConst(def.catchValue, path, ".catch()");
        return { kind: "catch", inner: visit(def.innerType, path), value: val };
      }
      case "ZodUnion":
      case "ZodDiscriminatedUnion": {
        const optionIds = (def.options ?? []).map((opt, i) => visit(opt, `${path}|[${i}]`));
        const discriminator = tryBuildDiscriminator(nodes, optionIds, def.discriminator);
        return { kind: "union", options: optionIds, discriminator };
      }
      case "ZodIntersection":
        return { kind: "intersection", left: visit(def.left, `${path}&L`), right: visit(def.right, `${path}&R`) };
      case "ZodPipeline":
        return { kind: "pipe", in: visit(def.in, `${path}(in)`), out: visit(def.out, `${path}(out)`) };
      default:
        fail(path, `unsupported Zod v3 schema type '${def.typeName}'`);
    }
  }

  const rootId = visit(schema, "$");
  return finalizeIR(rootId, nodes);
}
