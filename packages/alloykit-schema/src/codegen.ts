/**
 * Pure CompiledIR -> zero-eval, zero-schema-library JS code generator.
 *
 * Invariant: ZERO imports from TypeScript, esbuild, or any schema library
 * (enforced by `.semguard/rules/compiler-pure.dl`).
 *
 * Key optimizations:
 *  1. `rejectsUndefined` key-check elision (soundly omits `k in v` for required fields)
 *  2. Monomorphic object literal emission (validates all fields before allocating a single
 *     fixed-shape `{ k1: _f0, k2: _f1 }` literal -> zero allocation on invalid payloads
 *     and single V8 hidden class on valid payloads)
 *  3. Discriminated-union `switch` with `ObjectEmitHints { skipObjectCheck, knownDisc }`
 *     (eliminates redundant outer object guard and discriminator literal re-checks)
 *  4. Lazy-stack errors via `_ERR` sentinel + `_fail`/`_prop`/`_fp` unwinding
 */

import { GENERIC_ES_ANY, type TargetProfile } from "@alloykit/core";
import {
  canRejectKeys,
  mayAcceptUndefined,
  rejectsUndefined,
  type BigIntCheckIR,
  type CompiledIR,
  type ConstExprIR,
  type DateCheckIR,
  type IRNode,
  type LengthCheckIR,
  type NodeId,
  type NumberCheckIR,
  type ObjectModeIR,
  type PrimitiveLiteral,
  type RegexSpec,
  type SizeCheckIR,
  type StringCheckIR,
} from "./ir.js";

export type ParserResultStyle = "alloy" | "zod" | "valibot" | "arktype" | "yup";
export type CompileTarget = "parser" | "json" | "stringify";

export interface ObjectEmitHints {
  readonly skipObjectCheck?: boolean;
  readonly knownDisc?: {
    readonly key: string;
    readonly value: string | number | boolean | null;
  };
}

export interface InlineEmitResult {
  /** Hoisted helper declarations (regexes, key sets, node parser functions). */
  readonly decls: string;
  /** Expression evaluating to the wrapped parser/json-parser/stringifier object. */
  readonly expr: string;
  /** Exact runtime helper export names imported from `@alloykit/schema/runtime`. */
  readonly usedRuntime: ReadonlySet<string>;
}

/**
 * File-wide deduplication registry shared across multiple `emitInlineParser` calls
 * in the same module. Deduplicates hoisted constants (regexes, sets, closed pure
 * functions) and structurally isomorphic (including cyclic/recursive) sub-validators.
 */
export class SharedEmitRegistry {
  readonly prefix: string;
  readonly rtPrefix: string;
  readonly usedRuntime = new Set<string>();
  usesNumKeyRegex = false;
  readonly regexes = new Map<string, string>();
  readonly customFns = new Map<string, string>();
  readonly valueSets = new Map<string, string>();
  readonly keySets = new Map<string, string>();
  readonly subValidators = new Map<string, string>();
  readonly emittedFns = new Map<string, string>();
  readonly specializedFns = new Map<string, string>();
  readonly emittedSpecialized: string[] = [];

  constructor(prefix: string, rtPrefix: string) {
    this.prefix = prefix;
    this.rtPrefix = rtPrefix;
  }

  /** Number of unique shared sub-validator functions registered so far. */
  get sharedFunctionCount(): number {
    return this.subValidators.size;
  }

  /** Flush all deduplicated module-level declarations in deterministic order. */
  flushDecls(): string {
    const parts: string[] = [];
    if (this.usesNumKeyRegex) {
      parts.push(`const ${this.prefix}NUM_KEY_RE = /^(?:0|[1-9]\\d*)(?:\\.\\d+)?$/;`);
    }
    for (const [lit, name] of this.regexes) {
      parts.push(`const ${name} = ${lit};`);
    }
    for (const [code, name] of this.valueSets) {
      parts.push(`const ${name} = ${code};`);
    }
    for (const [code, name] of this.keySets) {
      parts.push(`const ${name} = ${code};`);
    }
    for (const [fnSrc, name] of this.customFns) {
      parts.push(`const ${name} = (${fnSrc});`);
    }
    for (const decl of this.emittedSpecialized) {
      parts.push(decl);
    }
    for (const fn of this.emittedFns.values()) {
      parts.push(fn);
    }
    return parts.join("\n");
  }
}

/** Create a file-wide deduplication registry for `emitInlineParser`. */
export function createSharedEmitRegistry(prefix: string, rtPrefix = "__ak_sc_"): SharedEmitRegistry {
  return new SharedEmitRegistry(prefix, rtPrefix);
}

const PROTO_KEYS = new Set<string>([
  "__proto__",
  "constructor",
  "toString",
  "valueOf",
  "hasOwnProperty",
  "isPrototypeOf",
  "propertyIsEnumerable",
  "toLocaleString",
]);

function jsString(s: string): string {
  return JSON.stringify(s);
}

function isSimpleIdent(key: string): boolean {
  return /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(key) && key !== "__proto__";
}

function jsPropAccess(objExpr: string, key: string): string {
  return isSimpleIdent(key) ? `${objExpr}.${key}` : `${objExpr}[${jsString(key)}]`;
}

function jsPropKey(key: string): string {
  return isSimpleIdent(key) ? key : jsString(key);
}

function jsPropAssign(objExpr: string, key: string, valExpr: string): string {
  if (key === "__proto__") {
    return `Object.defineProperty(${objExpr}, "__proto__", { value: ${valExpr}, enumerable: true, configurable: true, writable: true });`;
  }
  return `${jsPropAccess(objExpr, key)} = ${valExpr};`;
}

function jsDynamicPropAssign(objExpr: string, keyExpr: string, valExpr: string): string {
  return `if (${keyExpr} !== "__proto__") ${objExpr}[${keyExpr}] = ${valExpr};`;
}

function jsPrimitive(val: PrimitiveLiteral): string {
  if (val === undefined) return "undefined";
  if (val === null) return "null";
  if (typeof val === "string") return jsString(val);
  if (typeof val === "boolean") return val ? "true" : "false";
  if (typeof val === "bigint") return `${val.toString()}n`;
  if (Number.isNaN(val)) return "NaN";
  if (Object.is(val, -0)) return "-0";
  if (val === Infinity) return "Infinity";
  if (val === -Infinity) return "-Infinity";
  return String(val);
}

function jsConstExpr(expr: ConstExprIR): string {
  switch (expr.kind) {
    case "primitive":
      return jsPrimitive(expr.value);
    case "date":
      return `new Date(${expr.ms})`;
    case "array":
      return `[${expr.items.map((item) => jsConstExpr(item)).join(", ")}]`;
    case "object": {
      if (expr.entries.length === 0) return "{}";
      const hasProto = expr.entries.some(([k]) => k === "__proto__");
      if (!hasProto) {
        const props = expr.entries.map(([k, v]) => `${jsPropKey(k)}: ${jsConstExpr(v)}`).join(", ");
        return `{ ${props} }`;
      }
      const stmts = expr.entries.map(([k, v]) => jsPropAssign("_d", k, jsConstExpr(v))).join(" ");
      return `(() => { const _d = {}; ${stmts} return _d; })()`;
    }
  }
}

function jsRegexLiteral(spec: RegexSpec): string {
  let escaped = "";
  let inClass = false;
  for (let i = 0; i < spec.source.length; i++) {
    const ch = spec.source.charAt(i);
    if (ch === "\\" && i + 1 < spec.source.length) {
      escaped += ch + spec.source.charAt(i + 1);
      i++;
      continue;
    }
    if (ch === "\n") {
      escaped += "\\n";
      continue;
    }
    if (ch === "\r") {
      escaped += "\\r";
      continue;
    }
    if (ch === "\u2028") {
      escaped += "\\u2028";
      continue;
    }
    if (ch === "\u2029") {
      escaped += "\\u2029";
      continue;
    }
    if (ch === "[") inClass = true;
    else if (ch === "]") inClass = false;
    else if (ch === "/" && !inClass) {
      escaped += "\\/";
      continue;
    }
    escaped += ch;
  }
  return `/${escaped || "(?:)"}/${spec.flags}`;
}

function canNonMutatingRefChange(nodes: ReadonlyArray<IRNode>, id: NodeId): boolean {
  const n = nodes[id];
  if (!n) return true;
  switch (n.kind) {
    case "string":
    case "number":
    case "bigint":
    case "boolean":
    case "date":
    case "literal":
    case "enum":
    case "null":
    case "undefined":
    case "void":
    case "never":
    case "function":
      return false;
    case "optional":
    case "nullable":
    case "nonoptional":
      return canNonMutatingRefChange(nodes, n.inner);
    case "union":
      return n.options.some((opt) => canNonMutatingRefChange(nodes, opt));
    default:
      return true;
  }
}

function unwrapYupCoreNode(nodes: ReadonlyArray<IRNode>, id: NodeId): IRNode | undefined {
  let cur: IRNode | undefined = nodes[id];
  const seen = new Set<NodeId>();
  while (cur) {
    let nextId: NodeId | undefined;
    if (
      cur.kind === "optional" ||
      cur.kind === "nullable" ||
      cur.kind === "default" ||
      cur.kind === "prefault" ||
      cur.kind === "exclude"
    ) {
      nextId = cur.inner;
    } else if (cur.kind === "pipe") {
      nextId = cur.in;
    } else {
      return cur;
    }
    if (seen.has(nextId)) return undefined;
    seen.add(nextId);
    cur = nodes[nextId];
  }
  return undefined;
}

function canonicalPrimitive(v: unknown): string {
  if (v === undefined) return "U";
  if (v === null) return "N";
  if (typeof v === "boolean") return v ? "T" : "F";
  if (typeof v === "number") {
    if (Number.isNaN(v)) return "DNaN";
    if (Object.is(v, -0)) return "D-0";
    return "D" + String(v);
  }
  if (typeof v === "bigint") return "B" + v.toString();
  if (typeof v === "string") return "S" + JSON.stringify(v);
  return "?" + String(v);
}

function canonicalConstExpr(c: ConstExprIR): string {
  switch (c.kind) {
    case "primitive":
      return "P:" + canonicalPrimitive(c.value);
    case "date":
      return "DT:" + canonicalPrimitive(c.ms);
    case "array":
      return "A:[" + c.items.map(canonicalConstExpr).join(",") + "]";
    case "object":
      return "O:{" + c.entries.map(([k, v]) => JSON.stringify(k) + ":" + canonicalConstExpr(v)).join(",") + "}";
  }
}

function canonicalUnknown(v: unknown): string {
  if (v === null || v === undefined || typeof v !== "object") return canonicalPrimitive(v);
  if (Array.isArray(v)) return "[" + v.map(canonicalUnknown).join(",") + "]";
  const rec = v as Record<string, unknown>;
  const keys = Object.keys(rec).sort();
  return "{" + keys.map((k) => JSON.stringify(k) + ":" + canonicalUnknown(rec[k])).join(",") + "}";
}

/**
 * Compute a sound canonical structural signature for the reachable IR subgraph
 * rooted at `rootId` (handling arbitrary cyclic/recursive graphs via DFS-numbered
 * back-references). Two subgraphs produce the same signature iff they are isomorphic
 * with identical semantics.
 */
function canonicalSubgraphKey(ir: CompiledIR, rootId: NodeId, nonStrict: boolean): string {
  const localIds = new Map<NodeId, number>();

  const ser = (id: NodeId): string => {
    const existing = localIds.get(id);
    if (existing !== undefined) return `@${existing}`;
    const localIdx = localIds.size;
    localIds.set(id, localIdx);
    const n = ir.nodes[id];
    if (!n) return `#${localIdx}:MISSING`;
    const meta = `#${localIdx}:${n.kind}|${ir.mutates[id] ? 1 : 0}|${ir.optin[id] ?? ""}|${ir.optout[id] ?? ""}|`;
    switch (n.kind) {
      case "string":
        return meta + `${n.coerce ? 1 : 0}|${n.coerceMode ?? ""}|${n.lengthUnit ?? ""}|${canonicalUnknown(n.checks)}`;
      case "number":
        return meta + `${n.coerce ? 1 : 0}|${n.coerceMode ?? ""}|${n.allowInfinity ? 1 : 0}|${canonicalUnknown(n.checks)}`;
      case "bigint":
        return meta + `${n.coerce ? 1 : 0}|${canonicalUnknown(n.checks)}`;
      case "boolean":
        return meta + `${n.coerce ? 1 : 0}|${n.coerceMode ?? ""}`;
      case "date":
        return meta + `${n.coerce ? 1 : 0}|${n.coerceMode ?? ""}|${canonicalUnknown(n.checks)}`;
      case "null":
      case "undefined":
      case "void":
      case "nan":
      case "any":
      case "unknown":
      case "never":
      case "function":
        return meta;
      case "literal":
        return meta + n.values.map(canonicalPrimitive).join(",");
      case "enum":
        return meta + n.values.map(canonicalPrimitive).join(",");
      case "object": {
        const modeStr =
          n.mode.kind === "catchall" ? `catchall(${ser(n.mode.schema)})` : n.mode.kind;
        const propsStr = n.properties
          .map((p) => `${JSON.stringify(p.key)}:${ser(p.schema)}`)
          .join(",");
        return (
          meta +
          `${modeStr}|${n.acceptsArray ? 1 : 0}|${n.ownExtraKeys ? 1 : 0}|${n.acceptsFunction ? 1 : 0}|${n.ownKeysOnly ? 1 : 0}|${n.plainObjectOnly ? 1 : 0}|${n.omitUndefinedProps ? 1 : 0}|${n.preserveObjectIdentity ? 1 : 0}|${n.arkStripV3 ? 1 : 0}|${n.yupObject ?? ""}|${canonicalUnknown(n.yupFnDefaultKeys)}|${canonicalUnknown(n.yupStrictFieldKeys)}|${canonicalUnknown(n.yupProtoRejectKeys)}|[${propsStr}]`
        );
      }
      case "array":
        return meta + `${ser(n.element)}|${n.preserveHoles ? 1 : 0}|${n.preserveSparseHoles ?? ""}|${canonicalUnknown(n.checks)}`;
      case "tuple":
        return (
          meta +
          `[${n.items.map(ser).join(",")}]|${n.rest !== null ? ser(n.rest) : "-"}|${n.stripExtra ? 1 : 0}|${n.exactLength ? 1 : 0}|${n.preserveHoles ? 1 : 0}|${canonicalUnknown(n.checks)}`
        );
      case "record":
        return (
          meta +
          `${ser(n.key)}|${ser(n.value)}|${n.partial ? 1 : 0}|${canonicalUnknown(n.requiredKeys)}|${n.skipProtoKeys ? 1 : 0}`
        );
      case "set":
        return meta + `${ser(n.value)}|${n.checkSizeAfterTransform ? 1 : 0}|${canonicalUnknown(n.checks)}`;
      case "map":
        return meta + `${ser(n.key)}|${ser(n.value)}|${n.checkSizeAfterTransform ? 1 : 0}|${canonicalUnknown(n.checks)}`;
      case "optional":
        return meta + `${ser(n.inner)}|${n.exact ? 1 : 0}|${n.shallow ? 1 : 0}`;
      case "nullable":
        return meta + `${ser(n.inner)}|${n.shallow ? 1 : 0}`;
      case "nonoptional":
      case "readonly":
        return meta + ser(n.inner);
      case "default":
        return (
          meta +
          `${ser(n.inner)}|${canonicalConstExpr(n.value)}|${n.exact ? 1 : 0}|${n.parseDefault ? 1 : 0}`
        );
      case "prefault":
        return (
          meta +
          `${ser(n.inner)}|${canonicalConstExpr(n.value)}|${n.trigger ?? ""}|${n.requiredKey ? 1 : 0}`
        );
      case "catch":
        return (
          meta +
          `${ser(n.inner)}|${canonicalConstExpr(n.value)}|${n.fallbackOnMissing ? 1 : 0}|${n.inheritOptionality ? 1 : 0}`
        );
      case "exclude":
        return meta + `${ser(n.inner)}|${n.values.map(canonicalPrimitive).join(",")}`;
      case "union": {
        const discStr = n.discriminator
          ? `${JSON.stringify(n.discriminator.key)}:[${n.discriminator.cases
              .map((c) => `${canonicalPrimitive(c.value)}=>${ser(c.target)}`)
              .join(",")}]`
          : "-";
        return meta + `[${n.options.map(ser).join(",")}]|${discStr}|${n.shallow ? 1 : 0}`;
      }
      case "intersection":
        return meta + `${ser(n.left)}|${ser(n.right)}|${n.preserveStrict ? 1 : 0}`;
      case "pipe":
        return meta + `${ser(n.in)}|${ser(n.out)}`;
      case "builtin_transform":
        return meta + n.op;
      case "custom_check":
        return meta + `${JSON.stringify(n.fnSource)}|${JSON.stringify(n.message)}`;
      case "custom_transform":
        return meta + JSON.stringify(n.fnSource);
    }
  };

  return `${nonStrict ? "NS" : "S"}:${ser(rootId)}`;
}

class SchemaCodeEmitter {
  private readonly ir: CompiledIR;
  private readonly prefix: string;
  private readonly rtPrefix: string;
  private readonly registry: SharedEmitRegistry | null;
  private readonly target: TargetProfile;
  readonly usedRuntime = new Set<string>();
  private readonly regexes = new Map<string, string>();
  private readonly valueSets = new Map<string, string>();
  private readonly keySets = new Map<string, string>();
  private readonly customFns = new Map<string, string>();
  private readonly calledFns = new Set<NodeId>();
  private readonly emittedFns = new Map<NodeId, string>();
  private readonly calledNonStrictFns = new Set<NodeId>();
  private readonly emittedNonStrictFns = new Map<NodeId, string>();
  private readonly specializedFns = new Map<string, string>();
  private readonly canonicalCache = new Map<string, string>();
  private readonly sharedWorklist: Array<{ readonly id: NodeId; readonly nonStrict: boolean; readonly fnName: string }> = [];
  private usesNumKeyRegex = false;

  constructor(ir: CompiledIR, prefix: string, rtPrefix: string, registry?: SharedEmitRegistry, target: TargetProfile = GENERIC_ES_ANY) {
    this.ir = ir;
    this.prefix = prefix;
    this.rtPrefix = rtPrefix;
    this.registry = registry ?? null;
    this.target = target;
  }

  private arrHasIdx(arrVar: string, idxVar: string): string {
    return this.target.arrayHoleCheck === "in" ? `(${idxVar} in ${arrVar})` : `Object.hasOwn(${arrVar}, ${idxVar})`;
  }

  private rt(name: string): string {
    this.usedRuntime.add(name);
    if (this.registry) this.registry.usedRuntime.add(name);
    return `${this.rtPrefix}${name}`;
  }

  private getCanonicalKey(id: NodeId, nonStrict: boolean): string {
    const k = `${nonStrict ? 1 : 0}:${id}`;
    let cached = this.canonicalCache.get(k);
    if (cached === undefined) {
      cached = canonicalSubgraphKey(this.ir, id, nonStrict);
      this.canonicalCache.set(k, cached);
    }
    return cached;
  }

  private addRegex(spec: RegexSpec): string {
    const lit = jsRegexLiteral(spec);
    const map = this.registry ? this.registry.regexes : this.regexes;
    const pfx = this.registry ? this.registry.prefix : this.prefix;
    const existing = map.get(lit);
    if (existing) return existing;
    const name = `${pfx}R${map.size}`;
    map.set(lit, name);
    return name;
  }

  private addCustomFn(fnSource: string): string {
    const map = this.registry ? this.registry.customFns : this.customFns;
    const pfx = this.registry ? this.registry.prefix : this.prefix;
    const existing = map.get(fnSource);
    if (existing) return existing;
    const name = `${pfx}F${map.size}`;
    map.set(fnSource, name);
    return name;
  }

  private addValueSet(values: ReadonlyArray<PrimitiveLiteral>): string {
    const code = `new Set([${values.map(jsPrimitive).join(", ")}])`;
    const map = this.registry ? this.registry.valueSets : this.valueSets;
    const pfx = this.registry ? this.registry.prefix : this.prefix;
    const existing = map.get(code);
    if (existing) return existing;
    const name = `${pfx}V${map.size}`;
    map.set(code, name);
    return name;
  }

  private addKeySet(keys: ReadonlyArray<string>): string {
    const code = `new Set([${keys.map(jsString).join(", ")}])`;
    const map = this.registry ? this.registry.keySets : this.keySets;
    const pfx = this.registry ? this.registry.prefix : this.prefix;
    const existing = map.get(code);
    if (existing) return existing;
    const name = `${pfx}K${map.size}`;
    map.set(code, name);
    return name;
  }

  private callFn(id: NodeId): string {
    if (this.registry) {
      const sig = this.getCanonicalKey(id, false);
      const existing = this.registry.subValidators.get(sig);
      if (existing) return existing;
      const fnName = `${this.registry.prefix}p${this.registry.subValidators.size}`;
      this.registry.subValidators.set(sig, fnName);
      this.sharedWorklist.push({ id, nonStrict: false, fnName });
      return fnName;
    }
    this.calledFns.add(id);
    return `${this.prefix}p${id}`;
  }

  private callNonStrictFn(id: NodeId): string {
    if (!canRejectKeys(this.ir.nodes, id)) return this.callFn(id);
    if (this.registry) {
      const sig = this.getCanonicalKey(id, true);
      const existing = this.registry.subValidators.get(sig);
      if (existing) return existing;
      const fnName = `${this.registry.prefix}p${this.registry.subValidators.size}`;
      this.registry.subValidators.set(sig, fnName);
      this.sharedWorklist.push({ id, nonStrict: true, fnName });
      return fnName;
    }
    this.calledNonStrictFns.add(id);
    return `${this.prefix}pn${id}`;
  }

  /**
   * Emit or reuse a specialized object branch parser for discriminated union dispatch
   * with `ObjectEmitHints { skipObjectCheck: true, knownDisc }`.
   */
  private callDiscBranch(id: NodeId, discKey: string, discVal: string | number | boolean | null): string {
    const node = this.ir.nodes[id];
    if (!node || node.kind !== "object" || node.preserveObjectIdentity || node.yupObject) {
      return this.callFn(id);
    }
    const specMap = this.registry ? this.registry.specializedFns : this.specializedFns;
    const specList = this.registry ? this.registry.emittedSpecialized : this.emittedSpecialized;
    const pfx = this.registry ? this.registry.prefix : this.prefix;
    const specKey = this.registry
      ? `${this.getCanonicalKey(id, false)}:${discKey}:${jsPrimitive(discVal)}`
      : `${id}:${discKey}:${jsPrimitive(discVal)}`;
    const existing = specMap.get(specKey);
    if (existing) return existing;
    const fnName = `${pfx}d${specMap.size}`;
    specMap.set(specKey, fnName);
    const mut = this.ir.mutates[id] === true;
    const bodyLines = this.emitStandardObjectBody(node, mut, node.mode, {
      skipObjectCheck: true,
      knownDisc: { key: discKey, value: discVal },
    });
    const decl = `function ${fnName}(v) {\n${bodyLines.join("\n")}\n}`;
    specList.push(decl);
    return fnName;
  }

  private readonly emittedSpecialized: string[] = [];

  private failStmt(msgExpr: string, propSegExpr?: string): string {
    if (propSegExpr !== undefined) {
      return `return ${this.rt("_fp")}(${msgExpr}, ${propSegExpr});`;
    }
    return `return ${this.rt("_fail")}(${msgExpr});`;
  }

  private emitStringChecks(checks: ReadonlyArray<StringCheckIR>, utf16: boolean, vVar: string, indent: string, propSegExpr?: string): string[] {
    const lines: string[] = [];
    for (const c of checks) {
      switch (c.kind) {
        case "min_length":
          if (utf16 || c.min <= 1) {
            lines.push(`${indent}if (${vVar}.length < ${c.min}) ${this.failStmt(`"string length < ${c.min}"`, propSegExpr)}`);
          } else {
            const cp = this.rt("_codePointLength");
            lines.push(
              `${indent}if (${vVar}.length < ${c.min} || (${vVar}.length < ${c.min * 2} && ${cp}(${vVar}) < ${c.min})) ${this.failStmt(`"string length < ${c.min}"`, propSegExpr)}`,
            );
          }
          break;
        case "max_length":
          if (utf16) {
            lines.push(`${indent}if (${vVar}.length > ${c.max}) ${this.failStmt(`"string length > ${c.max}"`, propSegExpr)}`);
          } else {
            const cp = this.rt("_codePointLength");
            lines.push(
              `${indent}if (${vVar}.length > ${c.max} && ${cp}(${vVar}) > ${c.max}) ${this.failStmt(`"string length > ${c.max}"`, propSegExpr)}`,
            );
          }
          break;
        case "length_equals":
          if (utf16) {
            lines.push(`${indent}if (${vVar}.length !== ${c.length}) ${this.failStmt(`"string length !== ${c.length}"`, propSegExpr)}`);
          } else {
            const cp = this.rt("_codePointLength");
            lines.push(
              `${indent}if (${vVar}.length < ${c.length} || ${vVar}.length > ${c.length * 2} || ${cp}(${vVar}) !== ${c.length}) ${this.failStmt(`"string length !== ${c.length}"`, propSegExpr)}`,
            );
          }
          break;
        case "starts_with":
          lines.push(`${indent}if (!${vVar}.startsWith(${jsString(c.prefix)})) ${this.failStmt('"expected prefix"', propSegExpr)}`);
          break;
        case "ends_with":
          lines.push(`${indent}if (!${vVar}.endsWith(${jsString(c.suffix)})) ${this.failStmt('"expected suffix"', propSegExpr)}`);
          break;
        case "includes": {
          const pos = c.position !== undefined ? `, ${c.position}` : "";
          lines.push(`${indent}if (!${vVar}.includes(${jsString(c.needle)}${pos})) ${this.failStmt('"missing substring"', propSegExpr)}`);
          break;
        }
        case "regex": {
          const reName = this.addRegex(c.pattern);
          if (c.allowEmpty) {
            lines.push(`${indent}if (${vVar} !== "" && !${reName}.test(${vVar})) ${this.failStmt(jsString(`invalid ${c.format}`), propSegExpr)}`);
          } else {
            lines.push(`${indent}if (!${reName}.test(${vVar})) ${this.failStmt(jsString(`invalid ${c.format}`), propSegExpr)}`);
          }
          break;
        }
        case "is_normalized":
          lines.push(`${indent}if (${vVar} !== ${vVar}.${c.op}()) ${this.failStmt(jsString(`string not ${c.op}`), propSegExpr)}`);
          break;
        case "url": {
          if (c.preserveRaw) {
            lines.push(`${indent}if (!${this.rt("_checkUrlRaw")}(${vVar})) ${this.failStmt('"invalid url"', propSegExpr)}`);
          } else {
            const proto = c.protocol ? this.addRegex(c.protocol) : "undefined";
            const host = c.hostname ? this.addRegex(c.hostname) : "undefined";
            const norm = c.normalize ? "true" : "false";
            lines.push(
              `${indent}{ const _u = ${this.rt("_checkUrl")}(${vVar}, ${proto}, ${host}, ${norm}); if (_u === null) ${this.failStmt('"invalid url"', propSegExpr)} ${vVar} = _u; }`,
            );
          }
          break;
        }
        case "jwt": {
          const alg = c.alg !== undefined ? jsString(c.alg) : "undefined";
          lines.push(`${indent}if (!${this.rt("_checkJwt")}(${vVar}, ${alg})) ${this.failStmt('"invalid jwt"', propSegExpr)}`);
          break;
        }
        case "ipv6":
          lines.push(`${indent}if (!${this.rt("_checkIPv6")}(${vVar})) ${this.failStmt('"invalid ipv6"', propSegExpr)}`);
          break;
        case "cidrv6":
          lines.push(`${indent}if (!${this.rt("_checkCIDRv6")}(${vVar})) ${this.failStmt('"invalid cidrv6"', propSegExpr)}`);
          break;
        case "base64":
          lines.push(`${indent}if (!${this.rt("_checkBase64")}(${vVar})) ${this.failStmt('"invalid base64"', propSegExpr)}`);
          break;
        case "base64url":
          lines.push(`${indent}if (!${this.rt("_checkBase64URL")}(${vVar})) ${this.failStmt('"invalid base64url"', propSegExpr)}`);
          break;
        case "credit_card":
          lines.push(`${indent}if (!${this.rt("_checkCreditCard")}(${vVar})) ${this.failStmt('"invalid credit_card"', propSegExpr)}`);
          break;
        case "iban":
          lines.push(`${indent}if (!${this.rt("_checkIban")}(${vVar})) ${this.failStmt('"invalid iban"', propSegExpr)}`);
          break;
        case "overwrite":
          lines.push(`${indent}${vVar} = ${vVar}.${c.op}();`);
          break;
      }
    }
    return lines;
  }

  private emitNumberChecks(checks: ReadonlyArray<NumberCheckIR>, vVar: string, indent: string, propSegExpr?: string): string[] {
    const lines: string[] = [];
    for (const c of checks) {
      switch (c.kind) {
        case "format":
          switch (c.format) {
            case "integer":
              lines.push(`${indent}if (!Number.isInteger(${vVar})) ${this.failStmt('"expected integer"', propSegExpr)}`);
              break;
            case "safeint":
              lines.push(`${indent}if (!Number.isSafeInteger(${vVar})) ${this.failStmt('"expected safe integer"', propSegExpr)}`);
              break;
            case "int32":
              lines.push(`${indent}if (!Number.isInteger(${vVar}) || ${vVar} < -2147483648 || ${vVar} > 2147483647) ${this.failStmt('"expected int32"', propSegExpr)}`);
              break;
            case "uint32":
              lines.push(`${indent}if (!Number.isInteger(${vVar}) || ${vVar} < 0 || ${vVar} > 4294967295) ${this.failStmt('"expected uint32"', propSegExpr)}`);
              break;
            case "float32":
              lines.push(`${indent}if (${vVar} < -3.4028234663852886e38 || ${vVar} > 3.4028234663852886e38) ${this.failStmt('"expected float32"', propSegExpr)}`);
              break;
            case "float64":
              break;
          }
          break;
        case "gt": {
          const cmp = c.inclusive ? ">=" : ">";
          const op = c.inclusive ? "<" : "<=";
          lines.push(`${indent}if (${vVar} ${op} ${jsPrimitive(c.value)}) ${this.failStmt(`"expected number ${cmp} ${c.value}"`, propSegExpr)}`);
          break;
        }
        case "lt": {
          const cmp = c.inclusive ? "<=" : "<";
          const op = c.inclusive ? ">" : ">=";
          lines.push(`${indent}if (${vVar} ${op} ${jsPrimitive(c.value)}) ${this.failStmt(`"expected number ${cmp} ${c.value}"`, propSegExpr)}`);
          break;
        }
        case "multiple_of":
          if (c.exact) {
            lines.push(`${indent}if (${vVar} % ${jsPrimitive(c.value)} !== 0) ${this.failStmt(`"expected multiple of ${c.value}"`, propSegExpr)}`);
          } else {
            lines.push(`${indent}if (${this.rt("_floatSafeRemainder")}(${vVar}, ${jsPrimitive(c.value)}) !== 0) ${this.failStmt(`"expected multiple of ${c.value}"`, propSegExpr)}`);
          }
          break;
      }
    }
    return lines;
  }

  private emitBigIntChecks(checks: ReadonlyArray<BigIntCheckIR>): string[] {
    const lines: string[] = [];
    for (const c of checks) {
      switch (c.kind) {
        case "format":
          if (c.format === "int64") {
            lines.push(`  if (v < -9223372036854775808n || v > 9223372036854775807n) ${this.failStmt('"expected int64"')}`);
          } else {
            lines.push(`  if (v < 0n || v > 18446744073709551615n) ${this.failStmt('"expected uint64"')}`);
          }
          break;
        case "gt":
          lines.push(`  if (v ${c.inclusive ? "<" : "<="} ${c.value.toString()}n) ${this.failStmt('"bigint too small"')}`);
          break;
        case "lt":
          lines.push(`  if (v ${c.inclusive ? ">" : ">="} ${c.value.toString()}n) ${this.failStmt('"bigint too big"')}`);
          break;
        case "multiple_of":
          if (c.value === 0n) {
            lines.push(`  ${this.failStmt('"cannot be multiple of 0n"')}`);
          } else {
            lines.push(`  if (v % ${c.value.toString()}n !== 0n) ${this.failStmt('"bigint not multiple"')}`);
          }
          break;
      }
    }
    return lines;
  }

  private emitDateChecks(checks: ReadonlyArray<DateCheckIR>): string[] {
    if (checks.length === 0) return [];
    const lines = [`  const _t = v.getTime();`];
    for (const c of checks) {
      if (c.kind === "gt") {
        lines.push(`  if (_t ${c.inclusive ? "<" : "<="} ${c.valueMs}) ${this.failStmt('"date too early"')}`);
      } else {
        lines.push(`  if (_t ${c.inclusive ? ">" : ">="} ${c.valueMs}) ${this.failStmt('"date too late"')}`);
      }
    }
    return lines;
  }

  private emitLengthChecks(checks: ReadonlyArray<LengthCheckIR>): string[] {
    const lines: string[] = [];
    for (const c of checks) {
      switch (c.kind) {
        case "min_length":
          lines.push(`  if (v.length < ${c.min}) ${this.failStmt(`"array length < ${c.min}"`)}`);
          break;
        case "max_length":
          lines.push(`  if (v.length > ${c.max}) ${this.failStmt(`"array length > ${c.max}"`)}`);
          break;
        case "length_equals":
          lines.push(`  if (v.length !== ${c.length}) ${this.failStmt(`"array length !== ${c.length}"`)}`);
          break;
      }
    }
    return lines;
  }

  private emitSizeChecks(checks: ReadonlyArray<SizeCheckIR>, label: string, targetVar = "v"): string[] {
    const lines: string[] = [];
    for (const c of checks) {
      switch (c.kind) {
        case "min_size":
          lines.push(`  if (${targetVar}.size < ${c.min}) ${this.failStmt(`"${label} size < ${c.min}"`)}`);
          break;
        case "max_size":
          lines.push(`  if (${targetVar}.size > ${c.max}) ${this.failStmt(`"${label} size > ${c.max}"`)}`);
          break;
        case "size_equals":
          lines.push(`  if (${targetVar}.size !== ${c.size}) ${this.failStmt(`"${label} size !== ${c.size}"`)}`);
          break;
      }
    }
    return lines;
  }

  /**
   * Inline pure non-mutating leaf validators directly inside object/array loops
   * to avoid per-field function call overhead.
   */
  private tryEmitInlineLeaf(
    id: NodeId,
    vVar: string,
    indent: string,
    propSegExpr?: string,
  ): string[] | null {
    if (this.ir.mutates[id] === true) return null;
    const node = this.ir.nodes[id];
    if (!node) return null;

    switch (node.kind) {
      case "string": {
        if (node.coerce) return null;
        if (node.checks.some((c) => c.kind === "url" && !c.preserveRaw)) return null;
        if (node.checks.some((c) => c.kind === "overwrite")) return null;
        const lines: string[] = [
          `${indent}if (typeof ${vVar} !== "string") ${this.failStmt('"expected string"', propSegExpr)}`,
        ];
        lines.push(...this.emitStringChecks(node.checks, node.lengthUnit === "utf16", vVar, indent, propSegExpr));
        return lines;
      }
      case "number": {
        if (node.coerce) return null;
        const typeGuard = node.allowInfinity
          ? `typeof ${vVar} !== "number" || Number.isNaN(${vVar})`
          : `typeof ${vVar} !== "number" || !Number.isFinite(${vVar})`;
        const lines: string[] = [
          `${indent}if (${typeGuard}) ${this.failStmt('"expected number"', propSegExpr)}`,
        ];
        lines.push(...this.emitNumberChecks(node.checks, vVar, indent, propSegExpr));
        return lines;
      }
      case "boolean":
        if (node.coerce) return null;
        return [`${indent}if (typeof ${vVar} !== "boolean") ${this.failStmt('"expected boolean"', propSegExpr)}`];
      case "null":
        return [`${indent}if (${vVar} !== null) ${this.failStmt('"expected null"', propSegExpr)}`];
      case "literal": {
        if (node.values.length === 0 || node.values.length > 6) return null;
        const cond = node.values
          .map((val) =>
            typeof val === "number" && Number.isNaN(val)
              ? `!(typeof ${vVar} === "number" && Number.isNaN(${vVar}))`
              : `${vVar} !== ${jsPrimitive(val)}`,
          )
          .join(" && ");
        return [`${indent}if (${cond}) ${this.failStmt('"invalid literal"', propSegExpr)}`];
      }
      case "enum": {
        if (node.values.length === 0 || node.values.length > 6) return null;
        const cond = node.values.map((val) => `${vVar} !== ${jsPrimitive(val)}`).join(" && ");
        return [`${indent}if (${cond}) ${this.failStmt('"invalid enum value"', propSegExpr)}`];
      }
      default:
        return null;
    }
  }

  private emitStandardObjectBody(
    node: Extract<IRNode, { kind: "object" }>,
    mut: boolean,
    effectiveMode: ObjectModeIR,
    hints?: ObjectEmitHints,
  ): string[] {
    const fail = this.rt("_fail");
    const lines: string[] = [];
    if (!hints?.skipObjectCheck) {
      const objGuard = node.acceptsFunction
        ? `  if ((typeof v !== "object" || v === null) && typeof v !== "function") return ${fail}("expected object");`
        : node.acceptsArray
          ? `  if (typeof v !== "object" || v === null) return ${fail}("expected object");`
          : node.plainObjectOnly
            ? `  if (Object.prototype.toString.call(v) !== "[object Object]") return ${fail}("expected object");`
            : `  if (typeof v !== "object" || v === null || Array.isArray(v)) return ${fail}("expected object");`;
      lines.push(objGuard);
    }

    const validateProto = node.ownExtraKeys === true;
    const activeProps = validateProto
      ? node.properties
      : node.properties.filter((p) => p.key !== "__proto__");

    const propMeta = activeProps.map((prop) => {
      const optin = this.ir.optin[prop.schema];
      const optout = this.ir.optout[prop.schema];
      const protoKey = PROTO_KEYS.has(prop.key);
      const rejectsUndef = rejectsUndefined(this.ir.nodes, prop.schema);
      const isKnownDisc =
        hints?.knownDisc !== undefined &&
        hints.knownDisc.key === prop.key &&
        !this.ir.mutates[prop.schema];
      return { prop, optin, optout, protoKey, rejectsUndef, isKnownDisc };
    });

    const needsOutputObj = mut || effectiveMode.kind === "strip";

    // Monomorphic object literal fast path (AlloyKit optimization):
    // When emitting a new object (strip or mutating) with NO optional-output fields,
    // NO omitUndefinedProps, and NO __proto__ keys, validate EVERY field into local
    // variables first (zero allocation on invalid payloads!) and construct a single
    // monomorphic `{ k1: _f0, k2: _f1, ... }` literal at the end!
    const canEmitMonomorphicLiteral =
      needsOutputObj &&
      !node.omitUndefinedProps &&
      activeProps.every((p) => p.key !== "__proto__") &&
      propMeta.every(
        (m) =>
          (m.optin === undefined || m.optin === "defaulted") &&
          m.optout !== "optional" &&
          !(this.ir.nodes[m.prop.schema]?.kind === "catch" && (this.ir.nodes[m.prop.schema] as Extract<IRNode, { kind: "catch" }>).fallbackOnMissing),
      );

    if (canEmitMonomorphicLiteral) {
      const literalFields: string[] = [];
      for (const [idx, { prop, optin, protoKey, rejectsUndef, isKnownDisc }] of propMeta.entries()) {
        const keyLit = jsString(prop.key);
        const segLit = jsString(`.${prop.key}`);
        const readExpr = jsPropAccess("v", prop.key);
        const fVar = `_f${idx}`;

        if (isKnownDisc && hints?.knownDisc) {
          literalFields.push(`${jsPropKey(prop.key)}: ${jsPrimitive(hints.knownDisc.value)}`);
          continue;
        }

        if (optin === undefined) {
          // Required property — elide `key in v` whenever `rejectsUndefined` holds (proven sound!)
          if (!rejectsUndef || protoKey) {
            lines.push(`  if (!(${keyLit} in v)) ${this.failStmt('"missing required key"', segLit)}`);
          }
          const inlineLines = !protoKey && rejectsUndef
            ? this.tryEmitInlineLeaf(prop.schema, fVar, "  ", segLit)
            : null;
          if (inlineLines) {
            lines.push(`  const ${fVar} = ${readExpr};`);
            lines.push(...inlineLines);
          } else {
            const propFn = this.rt("_prop");
            lines.push(`  const ${fVar} = ${this.callFn(prop.schema)}(${readExpr});`);
            lines.push(`  if (${fVar} === ${this.rt("_ERR")}) return ${propFn}(${segLit});`);
          }
          literalFields.push(`${jsPropKey(prop.key)}: ${fVar}`);
        } else {
          // Defaulted property (required out)
          const propNode = this.ir.nodes[prop.schema];
          const propFn = this.rt("_prop");
          if (propNode?.kind === "default" && propNode.exact) {
            lines.push(`  const ${fVar} = ${keyLit} in v ? ${this.callFn(prop.schema)}(${readExpr}) : ${jsConstExpr(propNode.value)};`);
          } else {
            lines.push(`  const ${fVar} = ${this.callFn(prop.schema)}(${keyLit} in v ? ${readExpr} : undefined);`);
          }
          lines.push(`  if (${fVar} === ${this.rt("_ERR")}) return ${propFn}(${segLit});`);
          literalFields.push(`${jsPropKey(prop.key)}: ${fVar}`);
        }
      }

      const extraKeyLoop = node.ownKeysOnly ? `for (const _k of Object.keys(v))` : `for (const _k in v)`;
      if (effectiveMode.kind === "strip") {
        lines.push(`  return { ${literalFields.join(", ")} };`);
        return lines;
      }
      if (effectiveMode.kind === "strict") {
        if (node.properties.length === 0) {
          lines.push(`  ${extraKeyLoop} return ${fail}("unrecognized keys");`);
        } else if (node.properties.length <= 6) {
          const cond = node.properties.map((p) => `_k !== ${jsString(p.key)}`).join(" && ");
          lines.push(`  ${extraKeyLoop} { if (${cond}) return ${fail}("unrecognized keys"); }`);
        } else {
          const ks = this.addKeySet(node.properties.map((p) => p.key));
          lines.push(`  ${extraKeyLoop} { if (!${ks}.has(_k)) return ${fail}("unrecognized keys"); }`);
        }
        lines.push(`  return { ${literalFields.join(", ")} };`);
        return lines;
      }
      if (effectiveMode.kind === "loose") {
        const ks = this.addKeySet(node.properties.map((p) => p.key));
        lines.push(`  const _o = { ${literalFields.join(", ")} };`);
        const skipCond = node.ownExtraKeys
          ? `Object.hasOwn(v, _k) && !${ks}.has(_k) && _k !== "__proto__" && _k !== "constructor" && _k !== "prototype"`
          : `!${ks}.has(_k) && _k !== "__proto__"`;
        lines.push(`  ${extraKeyLoop} { if (${skipCond}) _o[_k] = v[_k]; }`);
        lines.push(`  return _o;`);
        return lines;
      }
      // catchall
      const ks = this.addKeySet(node.properties.map((p) => p.key));
      const propFn = this.rt("_prop");
      lines.push(`  const _o = { ${literalFields.join(", ")} };`);
      const skipCond = node.ownExtraKeys
        ? `Object.hasOwn(v, _k) && !${ks}.has(_k) && _k !== "__proto__" && _k !== "constructor" && _k !== "prototype"`
        : `!${ks}.has(_k) && _k !== "__proto__"`;
      lines.push(`  ${extraKeyLoop} {`);
      lines.push(`    if (${skipCond}) {`);
      lines.push(`      const _cr = ${this.callFn(effectiveMode.schema)}(v[_k]);`);
      lines.push(`      if (_cr === ${this.rt("_ERR")}) return ${propFn}("." + _k);`);
      lines.push(`      _o[_k] = _cr;`);
      lines.push(`    }`);
      lines.push(`  }`);
      lines.push(`  return _o;`);
      return lines;
    }

    // General path (supports optional fields, zero-copy strict/loose objects, __proto__ edge cases)
    if (needsOutputObj) {
      lines.push(`  const _o = {};`);
    }

    const assignProp = (objVar: string, key: string, valExpr: string): string => {
      if (validateProto && key === "__proto__") return "";
      if (node.omitUndefinedProps) {
        return `if (${valExpr} !== undefined) { ${jsPropAssign(objVar, key, valExpr)} }`;
      }
      return jsPropAssign(objVar, key, valExpr);
    };

    const allRequiredNonProto = propMeta.every((m) => m.optin === undefined && !m.protoKey);
    const useInlineStrictKeyCheck = effectiveMode.kind === "strict" && node.properties.length <= 6;
    const trackPresentCount = !needsOutputObj && effectiveMode.kind === "strict" && !allRequiredNonProto;
    const checkNonEnumProps =
      !needsOutputObj && (effectiveMode.kind === "loose" || effectiveMode.kind === "catchall") && activeProps.length > 0;
    const hasProtoKey = !needsOutputObj && propMeta.some((m) => m.protoKey);
    const needsInhFlag = hasProtoKey || checkNonEnumProps;
    const canUseColdCloneOwn =
      !needsOutputObj &&
      effectiveMode.kind === "strict" &&
      activeProps.length > 0 &&
      !node.omitUndefinedProps &&
      propMeta.every(
        (m) =>
          m.optin !== "defaulted" &&
          !(this.ir.nodes[m.prop.schema]?.kind === "catch") &&
          !canNonMutatingRefChange(this.ir.nodes, m.prop.schema),
      );
    const needsSubValTracking = !needsOutputObj && activeProps.length > 0 && !canUseColdCloneOwn;

    if (trackPresentCount) lines.push(`  let _kn = 0;`);
    if (needsInhFlag) lines.push(`  let _inh = false;`);
    if (needsSubValTracking) lines.push(`  let _ch = false;`);

    const errSym = () => this.rt("_ERR");
    const propFn = () => this.rt("_prop");

    for (const [idx, { prop, optin, optout, protoKey, rejectsUndef, isKnownDisc }] of propMeta.entries()) {
      const keyLit = jsString(prop.key);
      const segLit = jsString(`.${prop.key}`);
      const readExpr = jsPropAccess("v", prop.key);
      const fVar = `_f${idx}`;
      const pVar = `_p${idx}`;
      const propNode = this.ir.nodes[prop.schema];

      if (isKnownDisc && hints?.knownDisc) {
        if (needsSubValTracking) {
          lines.push(`  const ${fVar} = ${jsPrimitive(hints.knownDisc.value)}; const ${pVar} = true;`);
        }
        if (trackPresentCount) lines.push(`  _kn++;`);
        if (checkNonEnumProps) {
          lines.push(`  if (!Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        }
        if (needsOutputObj) {
          const stmt = assignProp("_o", prop.key, jsPrimitive(hints.knownDisc.value));
          if (stmt) lines.push(`  ${stmt}`);
        }
        continue;
      }

      // Valibot v.fallback(schema, definedVal)
      if (propNode?.kind === "catch" && propNode.fallbackOnMissing) {
        if (needsSubValTracking) lines.push(`  let ${fVar}; let ${pVar} = false;`);
        lines.push(`  if (${keyLit} in v) {`);
        if (needsSubValTracking) lines.push(`    ${pVar} = true;`);
        if (trackPresentCount) lines.push(`    _kn++;`);
        if (checkNonEnumProps) lines.push(`    if (!Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        else if (hasProtoKey && protoKey) lines.push(`    if (!Object.hasOwn(v, ${keyLit})) _inh = true;`);
        lines.push(`    const _iv = ${readExpr};`);
        lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (needsSubValTracking) lines.push(`    ${fVar} = _r; if (_r !== _iv) _ch = true;`);
        if (needsOutputObj) {
          const stmt = assignProp("_o", prop.key, "_r");
          if (stmt) lines.push(`    ${stmt}`);
        }
        lines.push(`  } else {`);
        const fbExpr = jsConstExpr(propNode.value);
        if (needsSubValTracking) lines.push(`    ${fVar} = ${fbExpr}; ${pVar} = true; _ch = true;`);
        if (needsOutputObj) {
          const stmt = assignProp("_o", prop.key, fbExpr);
          if (stmt) lines.push(`    ${stmt}`);
        }
        lines.push(`  }`);
        continue;
      }

      // Fast path 1: required non-proto inline leaf rejecting undefined
      const inlineLines =
        optin === undefined && !protoKey && rejectsUndef
          ? this.tryEmitInlineLeaf(prop.schema, fVar, "  ", segLit)
          : null;
      if (inlineLines) {
        lines.push(`  const ${fVar} = ${readExpr};`);
        lines.push(...inlineLines);
        if (trackPresentCount) lines.push(`  _kn++;`);
        if (checkNonEnumProps) lines.push(`  if (!Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        if (needsOutputObj) lines.push(`  ${jsPropAssign("_o", prop.key, fVar)}`);
        continue;
      }

      // Fast path 2: pure optional inline leaf
      const optInlineLines =
        !protoKey &&
        optin === "optional" &&
        optout === "optional" &&
        propNode?.kind === "optional" &&
        !propNode.exact &&
        this.ir.mutates[propNode.inner] !== true
          ? this.tryEmitInlineLeaf(propNode.inner, fVar, "    ", segLit)
          : null;
      if (optInlineLines) {
        if (needsSubValTracking) lines.push(`  let ${fVar}; let ${pVar} = false;`);
        lines.push(`  if (${keyLit} in v) {`);
        if (needsSubValTracking) lines.push(`    ${pVar} = true;`);
        if (trackPresentCount) lines.push(`    _kn++;`);
        if (checkNonEnumProps) lines.push(`    if (!Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        lines.push(`    ${needsSubValTracking ? "" : "const "}${fVar} = ${readExpr};`);
        lines.push(`    if (${fVar} !== undefined) {`);
        lines.push(...optInlineLines.map((l) => `  ${l}`));
        lines.push(`    }`);
        if (needsOutputObj) {
          const stmt = assignProp("_o", prop.key, fVar);
          if (stmt) lines.push(`    ${stmt}`);
        }
        lines.push(`  }`);
        continue;
      }

      // Fast path 3: required non-proto rejecting undefined, calling sub-parser
      if (optin === undefined && !protoKey && rejectsUndef) {
        if (!needsSubValTracking && !needsOutputObj) {
          lines.push(`  if (${this.callFn(prop.schema)}(${readExpr}) === ${errSym()}) return ${propFn()}(${segLit});`);
        } else {
          lines.push(`  const _i${idx} = ${readExpr};`);
          lines.push(`  const ${fVar} = ${this.callFn(prop.schema)}(_i${idx});`);
          lines.push(`  if (${fVar} === ${errSym()}) return ${propFn()}(${segLit});`);
          if (needsSubValTracking) lines.push(`  if (${fVar} !== _i${idx}) _ch = true;`);
          if (needsOutputObj) {
            const stmt = assignProp("_o", prop.key, fVar);
            if (stmt) lines.push(`  ${stmt}`);
          }
        }
        if (trackPresentCount) lines.push(`  _kn++;`);
        if (checkNonEnumProps) lines.push(`  if (!Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        continue;
      }

      if (needsSubValTracking) lines.push(`  let ${fVar}; let ${pVar} = false;`);
      if (optin === undefined) {
        lines.push(`  if (!(${keyLit} in v)) ${this.failStmt('"missing required key"', segLit)}`);
        if (needsSubValTracking) lines.push(`  ${pVar} = true;`);
        if (trackPresentCount) lines.push(`  _kn++;`);
        if (checkNonEnumProps) lines.push(`  if (!Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        else if (hasProtoKey && protoKey) lines.push(`  if (!Object.hasOwn(v, ${keyLit})) _inh = true;`);
        lines.push(
          `  { const _iv = ${readExpr}; const _r = ${this.callFn(prop.schema)}(_iv); if (_r === ${errSym()}) return ${propFn()}(${segLit});${needsSubValTracking ? ` ${fVar} = _r; if (_r !== _iv) _ch = true;` : ""}${needsOutputObj ? ` ${assignProp("_o", prop.key, "_r")}` : ""} }`,
        );
      } else if (optin === "optional" && optout === "optional") {
        lines.push(`  if (${keyLit} in v) {`);
        if (trackPresentCount) lines.push(`    _kn++;`);
        if (checkNonEnumProps) lines.push(`    if (!Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        else if (hasProtoKey && protoKey) lines.push(`    if (!Object.hasOwn(v, ${keyLit})) _inh = true;`);
        lines.push(`    const _iv = ${readExpr};`);
        if (propNode?.kind === "optional" && !propNode.exact && !needsSubValTracking && !needsOutputObj) {
          lines.push(`    if (_iv !== undefined && ${this.callFn(propNode.inner)}(_iv) === ${errSym()}) return ${propFn()}(${segLit});`);
        } else {
          if (needsSubValTracking) lines.push(`    ${pVar} = true;`);
          lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
          lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
          if (needsSubValTracking) lines.push(`    ${fVar} = _r; if (_r !== _iv) _ch = true;`);
          if (needsOutputObj) {
            const stmt = assignProp("_o", prop.key, "_r");
            if (stmt) lines.push(`    ${stmt}`);
          }
        }
        lines.push(`  }`);
      } else if (optin === "defaulted" && optout === "optional") {
        lines.push(`  if (${keyLit} in v) {`);
        if (needsSubValTracking) lines.push(`    ${pVar} = true;`);
        if (trackPresentCount) lines.push(`    _kn++;`);
        if (checkNonEnumProps) lines.push(`    if (!Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        else if (hasProtoKey && protoKey) lines.push(`    if (!Object.hasOwn(v, ${keyLit})) _inh = true;`);
        lines.push(`    const _iv = ${readExpr};`);
        lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (needsSubValTracking) lines.push(`    ${fVar} = _r; if (_r !== _iv) _ch = true;`);
        if (needsOutputObj) {
          const stmt = assignProp("_o", prop.key, "_r");
          if (stmt) lines.push(`    ${stmt}`);
        }
        lines.push(`  } else {`);
        lines.push(`    const _r = ${this.callFn(prop.schema)}(undefined);`);
        if (needsSubValTracking) lines.push(`    if (_r !== ${errSym()} && _r !== undefined) { ${fVar} = _r; ${pVar} = true; _ch = true; }`);
        if (needsOutputObj) {
          const stmt = assignProp("_o", prop.key, "_r");
          if (stmt) lines.push(`    if (_r !== ${errSym()} && _r !== undefined) { ${stmt} }`);
        }
        lines.push(`  }`);
      } else if (optin === "defaulted") {
        const exactDef =
          propNode?.kind === "default" && propNode.exact
            ? { value: propNode.value, postId: null as NodeId | null }
            : propNode?.kind === "pipe" && this.ir.nodes[propNode.in]?.kind === "default" && (this.ir.nodes[propNode.in] as Extract<IRNode, { kind: "default" }>).exact
              ? { value: (this.ir.nodes[propNode.in] as Extract<IRNode, { kind: "default" }>).value, postId: propNode.out }
              : null;
        lines.push(`  {`);
        lines.push(`    const _p = ${keyLit} in v;`);
        if (trackPresentCount) lines.push(`    if (_p) _kn++;`);
        if (checkNonEnumProps) lines.push(`    if (_p && !Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        else if (hasProtoKey && protoKey) lines.push(`    if (_p && !Object.hasOwn(v, ${keyLit})) _inh = true;`);
        if (exactDef) {
          lines.push(`    let _r; let _iv;`);
          lines.push(`    if (_p) { _iv = ${readExpr}; _r = ${this.callFn(prop.schema)}(_iv); }`);
          lines.push(
            exactDef.postId !== null
              ? `    else { _r = ${this.callFn(exactDef.postId)}(${jsConstExpr(exactDef.value)}); }`
              : `    else { _r = ${jsConstExpr(exactDef.value)}; }`,
          );
        } else {
          lines.push(`    const _iv = _p ? ${readExpr} : undefined;`);
          lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
        }
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (needsSubValTracking) lines.push(`    ${fVar} = _r; ${pVar} = true; if (!_p || _r !== _iv) _ch = true;`);
        if (needsOutputObj) {
          const stmt = assignProp("_o", prop.key, "_r");
          if (stmt) lines.push(`    ${stmt}`);
        }
        lines.push(`  }`);
      } else {
        lines.push(`  {`);
        lines.push(`    const _p = ${keyLit} in v;`);
        if (trackPresentCount) lines.push(`    if (_p) _kn++;`);
        if (checkNonEnumProps) lines.push(`    if (_p && !Object.prototype.propertyIsEnumerable.call(v, ${keyLit})) _inh = true;`);
        else if (hasProtoKey && protoKey) lines.push(`    if (_p && !Object.hasOwn(v, ${keyLit})) _inh = true;`);
        lines.push(`    const _iv = _p ? ${readExpr} : undefined;`);
        lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (needsSubValTracking) lines.push(`    if (_r !== undefined || _p) { ${fVar} = _r; ${pVar} = true; if (!_p || _r !== _iv) _ch = true; }`);
        if (needsOutputObj) {
          const stmt = assignProp("_o", prop.key, "_r");
          if (stmt) {
            lines.push(
              node.omitUndefinedProps
                ? `    if (_r !== undefined) { ${jsPropAssign("_o", prop.key, "_r")} }`
                : `    if (_r !== undefined || _p) { ${stmt} }`,
            );
          }
        }
        lines.push(`  }`);
      }
    }

    const ks =
      effectiveMode.kind !== "strip" && !useInlineStrictKeyCheck
        ? this.addKeySet(node.properties.map((pr) => pr.key))
        : null;

    const emitMaterializeProps = (targetVar: string): void => {
      for (const [idx, { prop, optin, protoKey, rejectsUndef, isKnownDisc }] of propMeta.entries()) {
        const fVar = `_f${idx}`;
        const pVar = `_p${idx}`;
        const propNode = this.ir.nodes[prop.schema];
        const alwaysAssigned =
          isKnownDisc ||
          (optin === undefined &&
            !protoKey &&
            rejectsUndef &&
            !(propNode?.kind === "catch" && propNode.fallbackOnMissing));
        if (alwaysAssigned) {
          lines.push(`  ${jsPropAssign(targetVar, prop.key, fVar)}`);
        } else {
          lines.push(`  if (${pVar}) ${jsPropAssign(targetVar, prop.key, fVar)}`);
        }
      }
    };

    const expectedCount = allRequiredNonProto ? String(activeProps.length) : "_kn";
    const zeroCopyGuardParts: string[] = [`(_pr === Object.prototype || _pr === null)`];
    if (needsInhFlag) zeroCopyGuardParts.push(`!_inh`);
    if (needsSubValTracking) zeroCopyGuardParts.push(`!_ch`);

    const extraKeyLoop = node.ownKeysOnly ? `for (const _k of Object.keys(v))` : `for (const _k in v)`;
    const extraKeySkipExpr = (kVar: string): string => {
      if (node.ownExtraKeys) {
        return `Object.hasOwn(v, ${kVar}) && !${ks}.has(${kVar}) && ${kVar} !== "__proto__" && ${kVar} !== "constructor" && ${kVar} !== "prototype"`;
      }
      return `!${ks}.has(${kVar}) && ${kVar} !== "__proto__"`;
    };

    const declaredKeyNames = new Set(node.properties.map((pr) => pr.key));
    const addOwnExtraZeroCopyGuards = (): void => {
      zeroCopyGuardParts.push(`!Object.hasOwn(v, "__proto__")`);
      if (node.ownExtraKeys) {
        if (!declaredKeyNames.has("constructor")) zeroCopyGuardParts.push(`!Object.hasOwn(v, "constructor")`);
        if (!declaredKeyNames.has("prototype")) zeroCopyGuardParts.push(`!Object.hasOwn(v, "prototype")`);
      }
    };

    if (effectiveMode.kind === "strict") {
      if (useInlineStrictKeyCheck) {
        if (node.properties.length === 0) {
          lines.push(`  ${extraKeyLoop} return ${fail}("unrecognized keys");`);
          if (needsOutputObj) {
            lines.push(`  return _o;`);
          } else {
            lines.push(`  const _pr = Object.getPrototypeOf(v);`);
            lines.push(`  if (${zeroCopyGuardParts.join(" && ")}) return v;`);
            lines.push(`  return {};`);
          }
        } else {
          const cond = node.properties.map((pr) => `_k !== ${jsString(pr.key)}`).join(" && ");
          if (needsOutputObj) {
            lines.push(`  ${extraKeyLoop} { if (${cond}) return ${fail}("unrecognized keys"); }`);
            lines.push(`  return _o;`);
          } else {
            lines.push(`  let _kc = 0;`);
            lines.push(`  ${extraKeyLoop} { if (${cond}) return ${fail}("unrecognized keys"); _kc++; }`);
            lines.push(`  const _pr = Object.getPrototypeOf(v);`);
            if (canUseColdCloneOwn) {
              const keysLit = `[${activeProps.map((p) => jsString(p.key)).join(", ")}]`;
              const ownArg = validateProto ? ", false, true" : "";
              lines.push(
                `  return ${zeroCopyGuardParts.join(" && ")} && _kc === ${expectedCount} ? v : ${this.rt("_cloneOwn")}(v, ${keysLit}${ownArg});`,
              );
            } else {
              lines.push(`  if (${zeroCopyGuardParts.join(" && ")} && _kc === ${expectedCount}) return v;`);
              lines.push(`  const _m = {};`);
              emitMaterializeProps("_m");
              lines.push(`  return _m;`);
            }
          }
        }
      } else if (needsOutputObj) {
        lines.push(`  ${extraKeyLoop} { if (!${ks}.has(_k)) return ${fail}("unrecognized keys"); }`);
        lines.push(`  return _o;`);
      } else {
        lines.push(`  let _kc = 0;`);
        lines.push(`  ${extraKeyLoop} { if (!${ks}.has(_k)) return ${fail}("unrecognized keys"); _kc++; }`);
        lines.push(`  const _pr = Object.getPrototypeOf(v);`);
        if (canUseColdCloneOwn) {
          const skipProto = node.properties.some((p) => p.key === "__proto__");
          const cloneArgs = skipProto ? `, false, true` : "";
          lines.push(
            `  return ${zeroCopyGuardParts.join(" && ")} && _kc === ${expectedCount} ? v : ${this.rt("_cloneOwn")}(v, ${ks}${cloneArgs});`,
          );
        } else {
          lines.push(`  if (${zeroCopyGuardParts.join(" && ")} && _kc === ${expectedCount}) return v;`);
          lines.push(`  const _m = {};`);
          emitMaterializeProps("_m");
          lines.push(`  return _m;`);
        }
      }
    } else if (effectiveMode.kind === "loose") {
      if (needsOutputObj) {
        lines.push(`  ${extraKeyLoop} { if (${extraKeySkipExpr("_k")}) _o[_k] = v[_k]; }`);
        lines.push(`  return _o;`);
      } else {
        addOwnExtraZeroCopyGuards();
        lines.push(`  const _pr = Object.getPrototypeOf(v);`);
        lines.push(`  if (${zeroCopyGuardParts.join(" && ")}) return v;`);
        lines.push(`  const _m = {};`);
        emitMaterializeProps("_m");
        lines.push(`  ${extraKeyLoop} { if (${extraKeySkipExpr("_k")}) _m[_k] = v[_k]; }`);
        lines.push(`  return _m;`);
      }
    } else if (effectiveMode.kind === "catchall") {
      if (needsOutputObj) {
        lines.push(`  ${extraKeyLoop} {`);
        lines.push(`    if (${extraKeySkipExpr("_k")}) {`);
        lines.push(`      const _cr = ${this.callFn(effectiveMode.schema)}(v[_k]);`);
        lines.push(`      if (_cr === ${errSym()}) return ${propFn()}("." + _k);`);
        lines.push(`      _o[_k] = _cr;`);
        lines.push(`    }`);
        lines.push(`  }`);
        lines.push(`  return _o;`);
      } else {
        lines.push(`  let _cm = null;`);
        lines.push(`  ${extraKeyLoop} {`);
        lines.push(`    if (${extraKeySkipExpr("_k")}) {`);
        lines.push(`      const _cv = v[_k];`);
        lines.push(`      const _cr = ${this.callFn(effectiveMode.schema)}(_cv);`);
        lines.push(`      if (_cr === ${errSym()}) return ${propFn()}("." + _k);`);
        lines.push(`      if (_cr !== _cv) { if (_cm === null) _cm = new Map(); _cm.set(_k, _cr); }`);
        lines.push(`    }`);
        lines.push(`  }`);
        zeroCopyGuardParts.push(`_cm === null`);
        addOwnExtraZeroCopyGuards();
        lines.push(`  const _pr = Object.getPrototypeOf(v);`);
        lines.push(`  if (${zeroCopyGuardParts.join(" && ")}) return v;`);
        lines.push(`  const _m = {};`);
        emitMaterializeProps("_m");
        lines.push(`  ${extraKeyLoop} { if (${extraKeySkipExpr("_k")}) _m[_k] = _cm !== null && _cm.has(_k) ? _cm.get(_k) : v[_k]; }`);
        lines.push(`  return _m;`);
      }
    } else {
      lines.push(`  return _o;`);
    }

    return lines;
  }

  private emitArkObjectBody(
    node: Extract<IRNode, { kind: "object" }>,
    mut: boolean,
    suppressStrict: boolean,
  ): string[] {
    const fail = this.rt("_fail");
    const errSym = () => this.rt("_ERR");
    const propFn = () => this.rt("_prop");
    const lines: string[] = [
      node.acceptsFunction
        ? `  if ((typeof v !== "object" || v === null) && typeof v !== "function") return ${fail}("expected object");`
        : `  if (typeof v !== "object" || v === null) return ${fail}("expected object");`,
    ];

    const effectiveMode =
      suppressStrict && node.mode.kind === "strict" ? ({ kind: "strip" } as const) : node.mode;
    const mayClone =
      mut ||
      effectiveMode.kind === "strip" ||
      (effectiveMode.kind === "catchall" && this.ir.mutates[effectiveMode.schema] === true);

    const arkClone = () => this.rt("_arkClone");
    if (mayClone) lines.push(`  let _o = v;`);

    const emitEnsureClone = (indent: string) => `${indent}if (_o === v) _o = ${arkClone()}(v);`;
    const emitWriteProp = (indent: string, key: string, valExpr: string) =>
      `${indent}${jsPropAssign("_o", key, valExpr)}`;

    for (const [idx, prop] of node.properties.entries()) {
      const optin = this.ir.optin[prop.schema];
      const protoKey = PROTO_KEYS.has(prop.key);
      const rejectsUndef = rejectsUndefined(this.ir.nodes, prop.schema);
      const keyLit = jsString(prop.key);
      const segLit = jsString(`.${prop.key}`);
      const readExpr = jsPropAccess("v", prop.key);
      const fVar = `_f${idx}`;
      const propNode = this.ir.nodes[prop.schema];

      const inlineLines =
        optin === undefined && !protoKey && rejectsUndef
          ? this.tryEmitInlineLeaf(prop.schema, fVar, "  ", segLit)
          : null;
      if (inlineLines) {
        lines.push(`  const ${fVar} = ${readExpr};`);
        lines.push(...inlineLines);
        continue;
      }

      if (optin === undefined) {
        if (!rejectsUndef || protoKey) {
          lines.push(`  if (!(${keyLit} in v)) ${this.failStmt('"missing required key"', segLit)}`);
        }
        lines.push(`  {`);
        lines.push(`    const _iv = ${readExpr};`);
        lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (mayClone && this.ir.mutates[prop.schema] === true) {
          lines.push(`    if (!Object.is(_r, _iv)) {`);
          lines.push(emitEnsureClone("      "));
          lines.push(emitWriteProp("      ", prop.key, "_r"));
          lines.push(`    }`);
        }
        lines.push(`  }`);
      } else if (optin === "optional") {
        lines.push(`  if (${keyLit} in v) {`);
        lines.push(`    const _iv = ${readExpr};`);
        lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (mayClone && this.ir.mutates[prop.schema] === true) {
          lines.push(`    if (!Object.is(_r, _iv)) {`);
          lines.push(emitEnsureClone("      "));
          lines.push(emitWriteProp("      ", prop.key, "_r"));
          lines.push(`    }`);
        }
        lines.push(`  }`);
      } else {
        let exactDef: { readonly value: ConstExprIR; readonly innerId: NodeId | null; readonly postId: NodeId | null } | null = null;
        if (propNode?.kind === "default" && propNode.exact) {
          exactDef = {
            value: propNode.value,
            innerId: propNode.parseDefault ? propNode.inner : null,
            postId: null,
          };
        } else if (propNode?.kind === "pipe") {
          const pipeIn = this.ir.nodes[propNode.in];
          if (pipeIn?.kind === "default" && pipeIn.exact) {
            exactDef = {
              value: pipeIn.value,
              innerId: pipeIn.parseDefault ? pipeIn.inner : null,
              postId: propNode.out,
            };
          }
        }
        lines.push(`  if (${keyLit} in v) {`);
        lines.push(`    const _iv = ${readExpr};`);
        lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (mayClone) {
          lines.push(`    if (!Object.is(_r, _iv)) {`);
          lines.push(emitEnsureClone("      "));
          lines.push(emitWriteProp("      ", prop.key, "_r"));
          lines.push(`    }`);
        }
        lines.push(`  } else {`);
        if (exactDef) {
          const defLiteral = jsConstExpr(exactDef.value);
          if (exactDef.innerId !== null && exactDef.postId !== null) {
            lines.push(`    const _dv = ${this.callFn(exactDef.innerId)}(${defLiteral});`);
            lines.push(`    const _r = _dv === ${errSym()} ? ${errSym()} : ${this.callFn(exactDef.postId)}(_dv);`);
          } else if (exactDef.innerId !== null) {
            lines.push(`    const _r = ${this.callFn(exactDef.innerId)}(${defLiteral});`);
          } else if (exactDef.postId !== null) {
            lines.push(`    const _r = ${this.callFn(exactDef.postId)}(${defLiteral});`);
          } else {
            lines.push(`    const _r = ${defLiteral};`);
          }
        } else {
          lines.push(`    const _r = ${this.callFn(prop.schema)}(undefined);`);
        }
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (mayClone) {
          lines.push(emitEnsureClone("    "));
          lines.push(emitWriteProp("    ", prop.key, "_r"));
        }
        lines.push(`  }`);
      }
    }

    const useInlineKeyCheck = node.properties.length <= 6;
    const ks =
      (effectiveMode.kind === "strict" || effectiveMode.kind === "strip") && !useInlineKeyCheck
        ? this.addKeySet(node.properties.map((p) => p.key))
        : null;

    const isUndeclaredExpr = (): string => {
      if (node.properties.length === 0) return "true";
      if (useInlineKeyCheck) {
        return node.properties.map((p) => `_k !== ${jsString(p.key)}`).join(" && ");
      }
      return `!${ks}.has(_k)`;
    };

    if (effectiveMode.kind === "strict") {
      if (node.properties.length === 0) {
        lines.push(`  for (const _k of Object.keys(v)) return ${fail}("unrecognized keys");`);
      } else {
        lines.push(`  for (const _k of Object.keys(v)) { if (${isUndeclaredExpr()}) return ${fail}("unrecognized keys"); }`);
      }
    } else if (effectiveMode.kind === "strip") {
      // #5 Cross-Engine JIT Fix: NEVER call delete _o[_k] (triggers 189x SM / 12.1x JSC / V8 dictionary-mode cliff!).
      // Instead detect undeclared keys and build a fresh monomorphic object copying ONLY declared keys!
      lines.push(`  let _hasEx = false;`);
      lines.push(`  for (const _k of Object.keys(v)) {`);
      if (node.properties.length > 0) {
        lines.push(`    if (${isUndeclaredExpr()}) { _hasEx = true; break; }`);
      } else {
        lines.push(`    _hasEx = true; break;`);
      }
      lines.push(`  }`);
      const copyGuard = (keyLit: string) =>
        node.arkStripV3
          ? `Object.hasOwn(_src, ${keyLit})`
          : `Object.prototype.propertyIsEnumerable.call(_src, ${keyLit})`;
      if (node.arkStripV3) {
        lines.push(`  if (_hasEx || (_o === v && Object.getPrototypeOf(v) === Object.prototype)) {`);
      } else {
        lines.push(`  if (_hasEx) {`);
      }
      lines.push(`    const _src = _o;`);
      lines.push(`    const _proto = Object.getPrototypeOf(v);`);
      lines.push(`    if (_proto === Object.prototype) {`);
      lines.push(`      _o = {};`);
      for (const prop of node.properties) {
        const keyLit = jsString(prop.key);
        const readSrc = jsPropAccess("_src", prop.key);
        lines.push(`      if (${copyGuard(keyLit)}) {`);
        lines.push(emitWriteProp("        ", prop.key, readSrc));
        lines.push(`      }`);
      }
      if (!node.arkStripV3) {
        lines.push(`      const _syms = Object.getOwnPropertySymbols(_src);`);
        lines.push(`      for (let _si = 0; _si < _syms.length; _si++) { const _s = _syms[_si]; if (Object.prototype.propertyIsEnumerable.call(_src, _s)) _o[_s] = _src[_s]; }`);
      }
      lines.push(`    } else {`);
      lines.push(`      _o = Object.create(_proto);`);
      for (const prop of node.properties) {
        const keyLit = jsString(prop.key);
        const readSrc = jsPropAccess("_src", prop.key);
        lines.push(
          `      if (${copyGuard(keyLit)}) Object.defineProperty(_o, ${keyLit}, { value: ${readSrc}, enumerable: true, configurable: true, writable: true });`,
        );
      }
      if (!node.arkStripV3) {
        lines.push(`      const _syms = Object.getOwnPropertySymbols(_src);`);
        lines.push(
          `      for (let _si = 0; _si < _syms.length; _si++) { const _s = _syms[_si]; if (Object.prototype.propertyIsEnumerable.call(_src, _s)) Object.defineProperty(_o, _s, { value: _src[_s], enumerable: true, configurable: true, writable: true }); }`,
        );
      }
      lines.push(`    }`);
      if (!node.arkStripV3) {
        lines.push(`  } else if (_o === v && Object.getPrototypeOf(v) === Object.prototype) {`);
        lines.push(`    _o = ${arkClone()}(v);`);
      }
      lines.push(`  }`);
    } else if (effectiveMode.kind === "catchall") {
      lines.push(`  for (const _k of Object.keys(v)) {`);
      lines.push(`    const _cv = v[_k];`);
      lines.push(`    const _cr = ${this.callFn(effectiveMode.schema)}(_cv);`);
      lines.push(`    if (_cr === ${errSym()}) return ${propFn()}("." + _k);`);
      if (mayClone) {
        lines.push(`    if (!Object.is(_cr, _cv)) {`);
        lines.push(emitEnsureClone("      "));
        lines.push(
          `      if (_k === "__proto__") Object.defineProperty(_o, "__proto__", { value: _cr, enumerable: true, configurable: true, writable: true }); else _o[_k] = _cr;`,
        );
        lines.push(`    }`);
      }
      lines.push(`  }`);
    }

    if (mayClone && node.properties.length > 0) {
      lines.push(`  if (_o !== v) {`);
      for (const prop of node.properties) {
        const keyLit = jsString(prop.key);
        if (node.arkStripV3) {
          lines.push(
            `    if (Object.hasOwn(v, ${keyLit}) && !Object.hasOwn(_o, ${keyLit})) Object.defineProperty(_o, ${keyLit}, { value: ${jsPropAccess("v", prop.key)}, enumerable: true, configurable: true, writable: true });`,
          );
        } else {
          lines.push(
            `    if (Object.hasOwn(v, ${keyLit}) && !Object.hasOwn(_o, ${keyLit})) { const _d = Object.getOwnPropertyDescriptor(v, ${keyLit}); if (_d) Object.defineProperty(_o, ${keyLit}, _d); }`,
          );
        }
      }
      lines.push(`  }`);
    }

    lines.push(mayClone ? `  return _o;` : `  return v;`);
    return lines;
  }

  private emitYupFnCastMutatesStmt(propSchemaId: NodeId): string | null {
    const core = unwrapYupCoreNode(this.ir.nodes, propSchemaId);
    if (!core) return null;
    switch (core.kind) {
      case "string": {
        const overwrites = core.checks.filter(
          (c): c is Extract<StringCheckIR, { kind: "overwrite" }> => c.kind === "overwrite",
        );
        if (!core.coerce && overwrites.length === 0) return null;
        const steps: string[] = [];
        if (core.coerce) {
          steps.push(`let _c = ${this.rt("_yupCoerceString")}(_iv);`);
        } else {
          steps.push(`let _c = _iv;`);
        }
        if (overwrites.length > 0) {
          const ops = overwrites.map((o) => `_c = _c.${o.op}();`).join(" ");
          steps.push(`if (typeof _c === "string") { ${ops} }`);
        }
        steps.push(`if (_c !== _iv) _fc = true;`);
        return steps.join(" ");
      }
      case "number":
        return core.coerce ? `if (${this.rt("_yupCoerceNumber")}(_iv) !== _iv) _fc = true;` : null;
      case "boolean":
        return core.coerce ? `if (${this.rt("_yupCoerceBoolean")}(_iv) !== _iv) _fc = true;` : null;
      case "date":
        return core.coerce ? `if (${this.rt("_yupCoerceDate")}(_iv) !== _iv) _fc = true;` : null;
      case "array":
      case "tuple":
        return `if (Array.isArray(_iv)) { const _r = ${this.callFn(propSchemaId)}(_iv); if (_r !== ${this.rt("_ERR")} && _r !== _iv) _fc = true; }`;
      case "object":
        return `if (typeof _iv === "function") { if (${this.callFn(propSchemaId)}(_iv) !== _iv) _fc = true; } else if (Object.prototype.toString.call(_iv) === "[object Object]") { const _r = ${this.callFn(propSchemaId)}(_iv); if (_r !== ${this.rt("_ERR")} && _r !== _iv) _fc = true; }`;
      default:
        return null;
    }
  }

  private emitYupObjectBody(
    node: Extract<IRNode, { kind: "object" }>,
    effectiveMode: ObjectModeIR,
  ): string[] {
    const yupMode = node.yupObject;
    const fail = this.rt("_fail");
    const errSym = () => this.rt("_ERR");
    const propFn = () => this.rt("_prop");
    const activeProps = node.properties.filter((p) => p.key !== "__proto__");

    const lines: string[] = [
      `  if (Object.prototype.toString.call(v) !== "[object Object]" && typeof v !== "function") return ${fail}("expected object");`,
    ];

    const needKeySet =
      effectiveMode.kind === "strict" ||
      effectiveMode.kind === "strip" ||
      effectiveMode.kind === "loose";
    const ks = needKeySet && activeProps.length > 0 ? this.addKeySet(activeProps.map((p) => p.key)) : null;
    const isUnknownCond = ks ? `!${ks}.has(_k)` : "true";

    if (yupMode === "strict") {
      if (effectiveMode.kind === "strict") {
        lines.push(`  for (const _k of Object.keys(v)) { if (${isUnknownCond}) return ${fail}("unrecognized keys"); }`);
      }
      lines.push(`  if (typeof v === "function") return v;`);
      for (const [idx, prop] of activeProps.entries()) {
        const keyLit = jsString(prop.key);
        const segLit = jsString(`.${prop.key}`);
        const readExpr = jsPropAccess("v", prop.key);
        const optin = this.ir.optin[prop.schema];
        const protoKey = PROTO_KEYS.has(prop.key);
        const rejectsUndef = rejectsUndefined(this.ir.nodes, prop.schema);
        const inlineLines =
          optin === undefined && !protoKey && rejectsUndef
            ? this.tryEmitInlineLeaf(prop.schema, `_f${idx}`, "  ", segLit)
            : null;
        if (inlineLines) {
          lines.push(`  const _f${idx} = ${readExpr};`);
          lines.push(...inlineLines);
        } else {
          lines.push(`  { const _r = ${this.callFn(prop.schema)}(${keyLit} in v ? ${readExpr} : undefined); if (_r === ${errSym()}) return ${propFn()}(${segLit}); }`);
        }
      }
      lines.push(`  return v;`);
      return lines;
    }

    if (yupMode === "validate") {
      const defaultKeys = new Set(node.yupFnDefaultKeys ?? []);
      const strictFieldKeys = new Set(node.yupStrictFieldKeys ?? []);
      lines.push(`  if (typeof v === "function") {`);
      if (effectiveMode.kind === "strict") {
        lines.push(`    for (const _k of Object.keys(v)) { if (${isUnknownCond}) return ${fail}("unrecognized keys"); }`);
      }
      lines.push(`    let _fc = false;`);
      if (effectiveMode.kind === "strip") {
        lines.push(`    for (const _k of Object.keys(v)) { if (${isUnknownCond}) { _fc = true; break; } }`);
      }
      for (const prop of activeProps) {
        if (strictFieldKeys.has(prop.key)) continue;
        const keyLit = jsString(prop.key);
        const readExpr = jsPropAccess("v", prop.key);
        const hasDef = defaultKeys.has(prop.key);
        const castStmt = this.emitYupFnCastMutatesStmt(prop.schema);
        if (!hasDef && !castStmt) {
          lines.push(`    if (!_fc && (${keyLit} in v) && ${readExpr} === undefined) _fc = true;`);
        } else {
          lines.push(`    if (!_fc) {`);
          lines.push(`      const _ex = ${keyLit} in v;`);
          lines.push(`      const _iv = _ex ? ${readExpr} : undefined;`);
          if (hasDef) lines.push(`      if (_iv === undefined) { _fc = true; }`);
          else lines.push(`      if (_iv === undefined) { if (_ex) _fc = true; }`);
          if (castStmt) lines.push(`      else { ${castStmt} }`);
          lines.push(`    }`);
        }
      }
      lines.push(`    if (!_fc) return v;`);
      lines.push(`  }`);
    }

    const protoRejectKeys = new Set(node.yupProtoRejectKeys ?? []);
    lines.push(`  const _o = {};`);
    lines.push(`  let _ch = false;`);

    for (const [idx, prop] of activeProps.entries()) {
      const keyLit = jsString(prop.key);
      const segLit = jsString(`.${prop.key}`);
      const readExpr = jsPropAccess("v", prop.key);
      const optin = this.ir.optin[prop.schema];
      const protoKey = PROTO_KEYS.has(prop.key);
      const rejectsUndef = rejectsUndefined(this.ir.nodes, prop.schema);
      const propMut = this.ir.mutates[prop.schema] === true;
      const inlineLines =
        optin === undefined && !protoKey && rejectsUndef && !propMut
          ? this.tryEmitInlineLeaf(prop.schema, `_f${idx}`, "  ", segLit)
          : null;
      if (inlineLines) {
        lines.push(`  const _f${idx} = ${readExpr};`);
        lines.push(...inlineLines);
        lines.push(`  ${jsPropAssign("_o", prop.key, `_f${idx}`)}`);
      } else {
        lines.push(`  {`);
        lines.push(`    const _ex = ${keyLit} in v;`);
        lines.push(`    const _iv = _ex ? ${readExpr} : undefined;`);
        lines.push(`    const _r = ${this.callFn(prop.schema)}(_iv);`);
        lines.push(`    if (_r === ${errSym()}) return ${propFn()}(${segLit});`);
        if (yupMode === "validate" && protoRejectKeys.has(prop.key)) {
          lines.push(`    if (_r !== undefined) { ${jsPropAssign("_o", prop.key, "_r")} if (!_ex || _r !== _iv) _ch = true; } else return ${this.rt("_fp")}("invalid inherited property", ${segLit});`);
        } else if (yupMode === "validate" && protoKey) {
          lines.push(`    if (_r !== undefined) { ${jsPropAssign("_o", prop.key, "_r")} if (!_ex || _r !== _iv) _ch = true; } else { _ch = true; }`);
        } else {
          lines.push(`    if (_r !== undefined) { ${jsPropAssign("_o", prop.key, "_r")} if (!_ex || _r !== _iv) _ch = true; } else if (_ex) { _ch = true; }`);
        }
        lines.push(`  }`);
      }
    }

    if (effectiveMode.kind === "strict") {
      lines.push(`  for (const _k of Object.keys(v)) { if (${isUnknownCond}) return ${fail}("unrecognized keys"); }`);
    } else if (effectiveMode.kind === "strip") {
      lines.push(`  if (!_ch) { for (const _k of Object.keys(v)) { if (${isUnknownCond}) { _ch = true; break; } } }`);
    } else if (effectiveMode.kind === "loose") {
      lines.push(`  for (const _k of Object.keys(v)) { if (${isUnknownCond} && _k !== "__proto__") _o[_k] = v[_k]; }`);
    }

    lines.push(`  return _ch ? _o : v;`);
    return lines;
  }

  private emitRejectsKeyExpr(id: NodeId, kVar: string): string {
    const n = this.ir.nodes[id];
    if (!n) return "false";
    if (n.kind === "object" && n.mode.kind === "strict") {
      const ks = this.addKeySet(n.properties.map((p) => p.key));
      return `!${ks}.has(${kVar})`;
    }
    if (n.kind === "record") {
      if (n.requiredKeys !== null && !n.partial) {
        const ks = this.addKeySet(n.requiredKeys.map((k) => String(k)));
        return `!${ks}.has(${kVar})`;
      }
      return `${this.callFn(n.key)}(${kVar}) === ${this.rt("_ERR")}`;
    }
    if (
      n.kind === "readonly" ||
      n.kind === "optional" ||
      n.kind === "nullable" ||
      n.kind === "nonoptional" ||
      n.kind === "default" ||
      n.kind === "prefault"
    ) {
      return this.emitRejectsKeyExpr(n.inner, kVar);
    }
    if (n.kind === "pipe") return this.emitRejectsKeyExpr(n.in, kVar);
    if (n.kind === "intersection") {
      return `(${this.emitRejectsKeyExpr(n.left, kVar)} && ${this.emitRejectsKeyExpr(n.right, kVar)})`;
    }
    return "false";
  }

  private emitNodeFn(id: NodeId, node: IRNode, nonStrict: boolean, overrideFnName?: string): string {
    const fnName = overrideFnName ?? (nonStrict ? `${this.prefix}pn${id}` : `${this.prefix}p${id}`);
    const mut = this.ir.mutates[id] === true;
    const errSym = () => this.rt("_ERR");
    const fail = () => this.rt("_fail");
    const propFn = () => this.rt("_prop");
    const lines: string[] = [`function ${fnName}(v) {`];

    switch (node.kind) {
      case "string": {
        if (node.coerce) {
          if (node.coerceMode === "yup") {
            lines.push(`  v = ${this.rt("_yupCoerceString")}(v);`);
          } else {
            lines.push(`  try { v = String(v); } catch { return ${fail()}("expected string"); }`);
          }
        }
        lines.push(`  if (typeof v !== "string") return ${fail()}("expected string");`);
        lines.push(...this.emitStringChecks(node.checks, node.lengthUnit === "utf16", "v", "  "));
        lines.push(`  return v;`);
        break;
      }

      case "number": {
        if (node.coerce) {
          if (node.coerceMode === "yup") {
            lines.push(`  v = ${this.rt("_yupCoerceNumber")}(v);`);
          } else {
            lines.push(`  try { v = Number(v); } catch { return ${fail()}("expected number"); }`);
          }
        }
        const guard = node.allowInfinity
          ? `typeof v !== "number" || Number.isNaN(v)`
          : `typeof v !== "number" || !Number.isFinite(v)`;
        lines.push(`  if (${guard}) return ${fail()}("expected number");`);
        lines.push(...this.emitNumberChecks(node.checks, "v", "  "));
        lines.push(`  return v;`);
        break;
      }

      case "bigint": {
        if (node.coerce) {
          lines.push(`  try { v = BigInt(v); } catch { return ${fail()}("expected bigint"); }`);
        }
        lines.push(`  if (typeof v !== "bigint") return ${fail()}("expected bigint");`);
        lines.push(...this.emitBigIntChecks(node.checks));
        lines.push(`  return v;`);
        break;
      }

      case "boolean": {
        if (node.coerce) {
          if (node.coerceMode === "yup") {
            lines.push(`  v = ${this.rt("_yupCoerceBoolean")}(v);`);
          } else {
            lines.push(`  v = Boolean(v);`);
          }
        }
        lines.push(`  if (typeof v !== "boolean") return ${fail()}("expected boolean");`);
        lines.push(`  return v;`);
        break;
      }

      case "date": {
        if (node.coerce) {
          if (node.coerceMode === "yup") {
            lines.push(`  v = ${this.rt("_yupCoerceDate")}(v);`);
          } else {
            lines.push(`  try { v = new Date(v); } catch { return ${fail()}("expected date"); }`);
          }
        }
        lines.push(`  if (!(v instanceof Date) || Number.isNaN(v.getTime())) return ${fail()}("expected valid Date");`);
        lines.push(...this.emitDateChecks(node.checks));
        lines.push(`  return v;`);
        break;
      }

      case "null":
        lines.push(`  if (v !== null) return ${fail()}("expected null");`);
        lines.push(`  return null;`);
        break;

      case "undefined":
        lines.push(`  if (v !== undefined) return ${fail()}("expected undefined");`);
        lines.push(`  return undefined;`);
        break;

      case "void":
        lines.push(`  if (v !== undefined) return ${fail()}("expected void");`);
        lines.push(`  return undefined;`);
        break;

      case "nan":
        lines.push(`  if (typeof v !== "number" || !Number.isNaN(v)) return ${fail()}("expected NaN");`);
        lines.push(`  return v;`);
        break;

      case "any":
      case "unknown":
        lines.push(`  return v;`);
        break;

      case "never":
        lines.push(`  return ${fail()}("expected never");`);
        break;

      case "function":
        lines.push(`  if (typeof v !== "function") return ${fail()}("expected function");`);
        lines.push(`  return v;`);
        break;

      case "literal": {
        if (node.values.length === 0) {
          lines.push(`  return ${fail()}("empty literal");`);
        } else if (node.values.length <= 6) {
          const cond = node.values
            .map((val) =>
              typeof val === "number" && Number.isNaN(val)
                ? `!(typeof v === "number" && Number.isNaN(v))`
                : `v !== ${jsPrimitive(val)}`,
            )
            .join(" && ");
          lines.push(`  if (${cond}) return ${fail()}("invalid literal");`);
          lines.push(`  return v;`);
        } else {
          const setName = this.addValueSet(node.values);
          lines.push(`  if (!${setName}.has(v)) return ${fail()}("invalid literal");`);
          lines.push(`  return v;`);
        }
        break;
      }

      case "enum": {
        if (node.values.length === 0) {
          lines.push(`  return ${fail()}("empty enum");`);
        } else if (node.values.length <= 6) {
          const cond = node.values.map((val) => `v !== ${jsPrimitive(val)}`).join(" && ");
          lines.push(`  if (${cond}) return ${fail()}("invalid enum value");`);
          lines.push(`  return v;`);
        } else {
          const setName = this.addValueSet(node.values);
          lines.push(`  if (!${setName}.has(v)) return ${fail()}("invalid enum value");`);
          lines.push(`  return v;`);
        }
        break;
      }

      case "object": {
        const effectiveMode =
          nonStrict && node.mode.kind === "strict" ? ({ kind: "strip" } as const) : node.mode;
        if (node.yupObject !== undefined) {
          lines.push(...this.emitYupObjectBody(node, effectiveMode));
        } else if (node.preserveObjectIdentity) {
          lines.push(...this.emitArkObjectBody(node, mut, nonStrict));
        } else {
          lines.push(...this.emitStandardObjectBody(node, mut, effectiveMode));
        }
        break;
      }

      case "array": {
        lines.push(`  if (!Array.isArray(v)) return ${fail()}("expected array");`);
        lines.push(...this.emitLengthChecks(node.checks));
        if (node.preserveHoles) {
          lines.push(`  let _out = v;`);
          lines.push(`  for (let _i = 0, _len = v.length; _i < _len; _i++) {`);
          lines.push(`    const _el = v[_i];`);
          lines.push(`    const _r = ${this.callFn(node.element)}(_el);`);
          lines.push(`    if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]");`);
          lines.push(`    if (!Object.is(_r, _el)) { if (_out === v) _out = v.slice(); _out[_i] = _r; }`);
          lines.push(`  }`);
          lines.push(`  return _out;`);
        } else if (node.preserveSparseHoles !== undefined) {
          const elNode = this.ir.nodes[node.element];
          if (elNode?.kind === "unknown") {
            lines.push(`  return v;`);
            break;
          }
          lines.push(`  let _out = null;`);
          lines.push(`  for (let _i = 0, _len = v.length; _i < _len; _i++) {`);
          if (node.preserveSparseHoles === "skip") {
            lines.push(`    if (!${this.arrHasIdx("v", "_i")}) continue;`);
          } else {
            lines.push(`    if (!${this.arrHasIdx("v", "_i")}) return ${this.rt("_fp")}("missing array item", "[" + _i + "]");`);
          }
          lines.push(`    const _el = v[_i];`);
          lines.push(`    const _r = ${this.callFn(node.element)}(_el);`);
          lines.push(`    if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]");`);
          lines.push(`    if (_out !== null) { _out[_i] = _r; } else if (_r !== _el) {`);
          lines.push(`      _out = new Array(_len);`);
          lines.push(`      for (let _j = 0; _j < _i; _j++) { if (${this.arrHasIdx("v", "_j")}) _out[_j] = v[_j]; }`);
          lines.push(`      _out[_i] = _r;`);
          lines.push(`    }`);
          lines.push(`  }`);
          lines.push(`  return _out ?? v;`);
        } else if (mut) {
          lines.push(`  const _len = v.length;`);
          lines.push(`  const _out = new Array(_len);`);
          lines.push(`  for (let _i = 0; _i < _len; _i++) {`);
          lines.push(`    const _r = ${this.callFn(node.element)}(v[_i]);`);
          lines.push(`    if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]");`);
          lines.push(`    _out[_i] = _r;`);
          lines.push(`  }`);
          lines.push(`  return _out;`);
        } else {
          const checkHoles = mayAcceptUndefined(this.ir.nodes, node.element);
          const inlineEl = this.tryEmitInlineLeaf(node.element, "_el", "    ", '"[" + _i + "]"');
          if (inlineEl) {
            if (checkHoles) lines.push(`  let _hole = false;`);
            lines.push(`  for (let _i = 0, _len = v.length; _i < _len; _i++) {`);
            if (checkHoles) lines.push(`    if (!${this.arrHasIdx("v", "_i")}) _hole = true;`);
            lines.push(`    const _el = v[_i];`);
            lines.push(...inlineEl);
            lines.push(`  }`);
            if (checkHoles) {
              lines.push(`  if (_hole) { const _d = new Array(v.length); for (let _i = 0; _i < v.length; _i++) _d[_i] = v[_i]; return _d; }`);
            }
            lines.push(`  return v;`);
          } else {
            lines.push(`  let _out = null;`);
            lines.push(`  for (let _i = 0, _len = v.length; _i < _len; _i++) {`);
            lines.push(`    const _el = v[_i];`);
            lines.push(`    const _r = ${this.callFn(node.element)}(_el);`);
            lines.push(`    if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]");`);
            const cowCond = checkHoles ? `_r !== _el || !${this.arrHasIdx("v", "_i")}` : `_r !== _el`;
            lines.push(`    if (_out !== null) { _out[_i] = _r; } else if (${cowCond}) {`);
            lines.push(`      _out = new Array(_len);`);
            lines.push(`      for (let _j = 0; _j < _i; _j++) _out[_j] = v[_j];`);
            lines.push(`      _out[_i] = _r;`);
            lines.push(`    }`);
            lines.push(`  }`);
            lines.push(`  return _out ?? v;`);
          }
        }
        break;
      }

      case "tuple": {
        lines.push(`  if (!Array.isArray(v)) return ${fail()}("expected tuple");`);
        if (node.checks && node.checks.length > 0) lines.push(...this.emitLengthChecks(node.checks));

        if (node.stripExtra) {
          lines.push(
            node.rest !== null
              ? `  const _out = new Array(v.length > ${node.items.length} ? v.length : ${node.items.length});`
              : `  const _out = new Array(${node.items.length});`,
          );
          for (let i = 0; i < node.items.length; i++) {
            const itemId = node.items[i]!;
            lines.push(`  { const _r = ${this.callFn(itemId)}(v[${i}]); if (_r === ${errSym()}) return ${propFn()}("[${i}]"); _out[${i}] = _r; }`);
          }
          if (node.rest !== null) {
            lines.push(`  for (let _i = ${node.items.length}; _i < v.length; _i++) {`);
            lines.push(`    const _r = ${this.callFn(node.rest)}(v[_i]);`);
            lines.push(`    if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]");`);
            lines.push(`    _out[_i] = _r;`);
            lines.push(`  }`);
          }
          lines.push(`  return _out;`);
          break;
        }

        let optinStart = node.items.length;
        if (!node.exactLength) {
          for (let i = node.items.length - 1; i >= 0; i--) {
            if (this.ir.optin[node.items[i]!] !== undefined) optinStart = i;
            else break;
          }
        }
        let optoutStart = node.items.length;
        if (!node.exactLength) {
          for (let i = node.items.length - 1; i >= 0; i--) {
            if (this.ir.optout[node.items[i]!] === "optional") optoutStart = i;
            else break;
          }
        }

        const restCanShorten =
          !node.preserveHoles &&
          node.rest !== null &&
          node.items.some((itemId) => mayAcceptUndefined(this.ir.nodes, itemId));

        if (node.rest === null) {
          if (optinStart === node.items.length) {
            lines.push(`  if (v.length !== ${node.items.length}) return ${fail()}("expected tuple of length ${node.items.length}");`);
          } else {
            lines.push(`  if (v.length < ${optinStart} || v.length > ${node.items.length}) return ${fail()}("invalid tuple length");`);
          }
        } else if (!restCanShorten && optinStart > 0) {
          lines.push(`  if (v.length < ${optinStart}) return ${fail()}("expected tuple of length >= ${optinStart}");`);
        }

        if (node.preserveHoles) {
          lines.push(`  let _out = v;`);
          for (let i = 0; i < node.items.length; i++) {
            const itemId = node.items[i]!;
            if (i >= optinStart) {
              lines.push(`  if (${i} < v.length) { const _el = v[${i}]; const _r = ${this.callFn(itemId)}(_el); if (_r === ${errSym()}) return ${propFn()}("[${i}]"); if (!Object.is(_r, _el)) { if (_out === v) _out = v.slice(); _out[${i}] = _r; } }`);
            } else {
              lines.push(`  { const _el = v[${i}]; const _r = ${this.callFn(itemId)}(_el); if (_r === ${errSym()}) return ${propFn()}("[${i}]"); if (!Object.is(_r, _el)) { if (_out === v) _out = v.slice(); _out[${i}] = _r; } }`);
            }
          }
          if (node.rest !== null) {
            lines.push(`  for (let _i = ${node.items.length}; _i < v.length; _i++) { const _el = v[_i]; const _r = ${this.callFn(node.rest)}(_el); if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]"); if (!Object.is(_r, _el)) { if (_out === v) _out = v.slice(); _out[_i] = _r; } }`);
          }
          lines.push(`  return _out;`);
        } else if (optinStart < node.items.length || restCanShorten) {
          lines.push(`  const _out = []; let _trunc = false;`);
          for (let i = 0; i < node.items.length; i++) {
            const itemId = node.items[i]!;
            const itemOptIn = this.ir.optin[itemId];
            lines.push(`  if (!_trunc) { const _pres = ${i} < v.length;`);
            if (i >= optoutStart && itemOptIn === "optional") {
              lines.push(`    if (!_pres) { _trunc = true; } else { const _r = ${this.callFn(itemId)}(v[${i}]); if (_r === ${errSym()}) return ${propFn()}("[${i}]"); _out[${i}] = _r; }`);
            } else if (i >= optoutStart) {
              lines.push(`    const _r = ${this.callFn(itemId)}(_pres ? v[${i}] : undefined); if (_r === ${errSym()}) { if (!_pres) _trunc = true; else return ${propFn()}("[${i}]"); } else _out[${i}] = _r;`);
            } else {
              lines.push(`    const _r = ${this.callFn(itemId)}(_pres ? v[${i}] : undefined); if (_r === ${errSym()}) return ${propFn()}("[${i}]"); _out[${i}] = _r;`);
            }
            lines.push(`  }`);
          }
          if (node.rest !== null) {
            lines.push(`  for (let _i = ${node.items.length}; _i < v.length; _i++) { const _r = ${this.callFn(node.rest)}(v[_i]); if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]"); _out[_i] = _r; }`);
          }
          for (let i = node.items.length - 1; i >= optoutStart; i--) {
            lines.push(`  if (_out.length === ${i + 1} && ${i} >= v.length && _out[${i}] === undefined) _out.length = ${i};`);
          }
          lines.push(`  return _out;`);
        } else if (mut) {
          lines.push(`  const _out = new Array(v.length);`);
          if (node.exactLength) lines.push(`  let _ch = false;`);
          for (let i = 0; i < node.items.length; i++) {
            const itemId = node.items[i]!;
            if (node.exactLength) {
              lines.push(`  { const _iv = v[${i}]; const _r = ${this.callFn(itemId)}(_iv); if (_r === ${errSym()}) return ${propFn()}("[${i}]"); _out[${i}] = _r; if (_r !== _iv) _ch = true; }`);
            } else {
              lines.push(`  { const _r = ${this.callFn(itemId)}(v[${i}]); if (_r === ${errSym()}) return ${propFn()}("[${i}]"); _out[${i}] = _r; }`);
            }
          }
          if (node.rest !== null) {
            lines.push(`  for (let _i = ${node.items.length}; _i < v.length; _i++) { const _r = ${this.callFn(node.rest)}(v[_i]); if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]"); _out[_i] = _r; }`);
          }
          lines.push(node.exactLength ? `  return _ch ? _out : v;` : `  return _out;`);
        } else {
          lines.push(`  let _out = null;`);
          for (let i = 0; i < node.items.length; i++) {
            const itemId = node.items[i]!;
            const tVar = `_t${i}`;
            const inlineItem = this.tryEmitInlineLeaf(itemId, tVar, "  ", `"[${i}]"`);
            if (inlineItem) {
              lines.push(`  const ${tVar} = v[${i}];`);
              lines.push(...inlineItem);
              lines.push(`  if (_out !== null) _out[${i}] = ${tVar};`);
            } else {
              lines.push(`  { const _el = v[${i}]; const _r = ${this.callFn(itemId)}(_el); if (_r === ${errSym()}) return ${propFn()}("[${i}]"); if (_out !== null) _out[${i}] = _r; else if (_r !== _el) { _out = v.slice(0, ${i}); _out[${i}] = _r; } }`);
            }
          }
          if (node.rest !== null) {
            lines.push(`  for (let _i = ${node.items.length}; _i < v.length; _i++) { const _el = v[_i]; const _r = ${this.callFn(node.rest)}(_el); if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]"); if (_out !== null) _out[_i] = _r; else if (_r !== _el) { _out = v.slice(0, _i); _out[_i] = _r; } }`);
          }
          lines.push(`  return _out ?? v;`);
        }
        break;
      }

      case "record": {
        if (node.skipProtoKeys) {
          lines.push(`  if (typeof v !== "object" || v === null) return ${fail()}("expected record object");`);
        } else {
          lines.push(`  if (!${this.rt("_isPlainObject")}(v)) return ${fail()}("expected plain record object");`);
        }

        if (node.requiredKeys !== null && !node.partial) {
          const ks = this.addKeySet(node.requiredKeys.map((k) => String(k)));
          const activeKeys = node.requiredKeys.filter((k) => String(k) !== "__proto__");
          lines.push(`  const _o = {};`);
          for (const rk of activeKeys) {
            const sk = String(rk);
            lines.push(`  {`);
            lines.push(`    const _kr = ${this.callFn(node.key)}(${jsPrimitive(rk)});`);
            lines.push(`    if (_kr === ${errSym()}) return ${propFn()}(${jsString(`.${sk}`)});`);
            lines.push(`    const _ok = String(_kr);`);
            lines.push(`    if (_ok !== "__proto__") {`);
            lines.push(`      const _vr = ${this.callFn(node.value)}(${jsPropAccess("v", sk)});`);
            lines.push(`      if (_vr === ${errSym()}) return ${propFn()}(${jsString(`.${sk}`)});`);
            lines.push(`      _o[_ok] = _vr;`);
            lines.push(`    }`);
            lines.push(`  }`);
          }
          if (!nonStrict) {
            lines.push(`  for (const _k in v) { if (!${ks}.has(_k)) return ${fail()}("unrecognized record key"); }`);
          }
          lines.push(`  return _o;`);
        } else {
          const allowNumKeyCoerce = !node.skipProtoKeys;
          if (allowNumKeyCoerce) {
            if (this.registry) this.registry.usesNumKeyRegex = true;
            else this.usesNumKeyRegex = true;
          }
          const isBlocked = (kVar: string) =>
            node.skipProtoKeys
              ? `${kVar} === "__proto__" || ${kVar} === "constructor" || ${kVar} === "prototype"`
              : `${kVar} === "__proto__"`;
          const numRe = `${this.registry ? this.registry.prefix : this.prefix}NUM_KEY_RE`;
          lines.push(`  const _o = {};`);
          lines.push(`  for (const _k of Object.keys(v)) {`);
          lines.push(`    if (${isBlocked("_k")}) continue;`);
          lines.push(`    let _kr = ${this.callFn(node.key)}(_k);`);
          if (allowNumKeyCoerce) {
            lines.push(`    if (_kr === ${errSym()} && ${numRe}.test(_k)) _kr = ${this.callFn(node.key)}(Number(_k));`);
          }
          lines.push(
            nonStrict
              ? `    if (_kr === ${errSym()}) continue;`
              : `    if (_kr === ${errSym()}) return ${propFn()}("." + _k);`,
          );
          lines.push(`    const _ok = String(_kr);`);
          if (!node.skipProtoKeys) lines.push(`    if (${isBlocked("_ok")}) continue;`);
          lines.push(`    const _vr = ${this.callFn(node.value)}(v[_k]);`);
          lines.push(`    if (_vr === ${errSym()}) return ${propFn()}("." + _k);`);
          lines.push(`    ${jsDynamicPropAssign("_o", "_ok", "_vr")}`);
          lines.push(`  }`);
          lines.push(`  return _o;`);
        }
        break;
      }

      case "set": {
        lines.push(`  if (!(v instanceof Set)) return ${fail()}("expected Set");`);
        if (mut) {
          if (!node.checkSizeAfterTransform) {
            lines.push(...this.emitSizeChecks(node.checks.filter((c) => c.kind === "max_size" || c.kind === "size_equals"), "set", "v"));
          }
          lines.push(`  const _out = new Set(); let _i = 0;`);
          lines.push(`  for (const _item of v) { const _r = ${this.callFn(node.value)}(_item); if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]"); _out.add(_r); _i++; }`);
          lines.push(...this.emitSizeChecks(node.checks, "set", "_out"));
          lines.push(`  return _out;`);
        } else {
          lines.push(...this.emitSizeChecks(node.checks, "set", "v"));
          lines.push(`  let _out = null; let _i = 0;`);
          lines.push(`  for (const _item of v) { const _r = ${this.callFn(node.value)}(_item); if (_r === ${errSym()}) return ${propFn()}("[" + _i + "]"); if (_out !== null) _out.add(_r); else if (_r !== _item) { _out = new Set(); let _j = 0; for (const _p of v) { if (_j++ >= _i) break; _out.add(_p); } _out.add(_r); } _i++; }`);
          lines.push(`  return _out ?? v;`);
        }
        break;
      }

      case "map": {
        lines.push(`  if (!(v instanceof Map)) return ${fail()}("expected Map");`);
        if (mut) {
          if (!node.checkSizeAfterTransform) {
            lines.push(...this.emitSizeChecks(node.checks.filter((c) => c.kind === "max_size" || c.kind === "size_equals"), "map", "v"));
          }
          lines.push(`  const _out = new Map();`);
          lines.push(`  for (const [_mk, _mv] of v) { const _kr = ${this.callFn(node.key)}(_mk); if (_kr === ${errSym()}) return ${propFn()}(".<key>"); const _vr = ${this.callFn(node.value)}(_mv); if (_vr === ${errSym()}) return ${propFn()}("[" + String(_mk) + "]"); _out.set(_kr, _vr); }`);
          lines.push(...this.emitSizeChecks(node.checks, "map", "_out"));
          lines.push(`  return _out;`);
        } else {
          lines.push(...this.emitSizeChecks(node.checks, "map", "v"));
          lines.push(`  let _out = null; let _i = 0;`);
          lines.push(`  for (const [_mk, _mv] of v) { const _kr = ${this.callFn(node.key)}(_mk); if (_kr === ${errSym()}) return ${propFn()}(".<key>"); const _vr = ${this.callFn(node.value)}(_mv); if (_vr === ${errSym()}) return ${propFn()}("[" + String(_mk) + "]"); if (_out !== null) _out.set(_kr, _vr); else if (_kr !== _mk || _vr !== _mv) { _out = new Map(); let _j = 0; for (const [_pk, _pv] of v) { if (_j++ >= _i) break; _out.set(_pk, _pv); } _out.set(_kr, _vr); } _i++; }`);
          lines.push(`  return _out ?? v;`);
        }
        break;
      }

      case "optional": {
        const innerCall = nonStrict ? this.callNonStrictFn(node.inner) : this.callFn(node.inner);
        if (node.exact) {
          lines.push(`  return ${innerCall}(v);`);
        } else {
          if (!node.shallow && this.ir.optin[node.inner] === "defaulted") {
            lines.push(`  if (v === undefined) { const _r = ${innerCall}(undefined); return _r === ${errSym()} ? undefined : _r; }`);
          } else {
            lines.push(`  if (v === undefined) return undefined;`);
          }
          lines.push(`  return ${innerCall}(v);`);
        }
        break;
      }

      case "nullable":
        lines.push(`  if (v === null) return null;`);
        lines.push(`  return ${nonStrict ? this.callNonStrictFn(node.inner) : this.callFn(node.inner)}(v);`);
        break;

      case "nonoptional":
        lines.push(`  const _r = ${nonStrict ? this.callNonStrictFn(node.inner) : this.callFn(node.inner)}(v);`);
        lines.push(`  if (_r === ${errSym()}) return ${errSym()};`);
        lines.push(`  if (_r === undefined) return ${fail()}("expected non-undefined");`);
        lines.push(`  return _r;`);
        break;

      case "readonly":
        lines.push(`  const _r = ${nonStrict ? this.callNonStrictFn(node.inner) : this.callFn(node.inner)}(v);`);
        lines.push(`  if (_r === ${errSym()}) return ${errSym()};`);
        lines.push(`  return ${this.rt("_freeze")}(v, _r);`);
        break;

      case "default": {
        const defInner = nonStrict ? this.callNonStrictFn(node.inner) : this.callFn(node.inner);
        const defVal = jsConstExpr(node.value);
        if (node.exact) {
          lines.push(`  return ${defInner}(v);`);
        } else {
          lines.push(`  if (v === undefined) return ${defVal};`);
          lines.push(`  const _r = ${defInner}(v);`);
          lines.push(`  if (_r === ${errSym()}) return ${errSym()};`);
          lines.push(`  return _r === undefined ? ${defVal} : _r;`);
        }
        break;
      }

      case "prefault": {
        const cond =
          node.trigger === "nullish"
            ? "v === undefined || v === null"
            : node.trigger === "null"
              ? "v === null"
              : "v === undefined";
        lines.push(`  if (${cond}) v = ${jsConstExpr(node.value)};`);
        lines.push(`  return ${nonStrict ? this.callNonStrictFn(node.inner) : this.callFn(node.inner)}(v);`);
        break;
      }

      case "catch":
        lines.push(`  const _r = ${this.callFn(node.inner)}(v);`);
        lines.push(`  return _r === ${errSym()} ? ${jsConstExpr(node.value)} : _r;`);
        break;

      case "exclude": {
        lines.push(`  const _r = ${this.callFn(node.inner)}(v);`);
        lines.push(`  if (_r === ${errSym()}) return ${errSym()};`);
        if (node.values.length > 0) {
          if (node.values.length <= 6) {
            const cond = node.values
              .map((val) =>
                typeof val === "number" && Number.isNaN(val)
                  ? `(typeof _r === "number" && Number.isNaN(_r))`
                  : `_r === ${jsPrimitive(val)}`,
              )
              .join(" || ");
            lines.push(`  if (${cond}) return ${fail()}("disallowed value");`);
          } else {
            const setName = this.addValueSet(node.values);
            lines.push(`  if (${setName}.has(_r)) return ${fail()}("disallowed value");`);
          }
        }
        lines.push(`  return _r;`);
        break;
      }

      case "union": {
        if (node.discriminator) {
          const disc = node.discriminator;
          const segLit = jsString(`.${disc.key}`);
          const discAcceptsFunction = node.options.some((optId) => {
            const optNode = this.ir.nodes[optId];
            return optNode?.kind === "object" && optNode.acceptsFunction === true;
          });
          const discAcceptsArray = node.options.some((optId) => {
            const optNode = this.ir.nodes[optId];
            return optNode?.kind === "object" && optNode.acceptsArray === true;
          });
          lines.push(
            discAcceptsFunction
              ? `  if ((typeof v !== "object" || v === null) && typeof v !== "function") return ${fail()}("expected object");`
              : discAcceptsArray
                ? `  if (typeof v !== "object" || v === null) return ${fail()}("expected object");`
                : `  if (typeof v !== "object" || v === null || Array.isArray(v)) return ${fail()}("expected object");`,
          );
          if (disc.cases.some((c) => c.value === null)) {
            lines.push(`  if (!(${jsString(disc.key)} in v)) return ${this.rt("_fp")}("missing discriminator", ${segLit});`);
          }
          lines.push(`  switch (${jsPropAccess("v", disc.key)}) {`);
          for (const c of disc.cases) {
            const targetFn = this.callDiscBranch(c.target, disc.key, c.value);
            lines.push(`    case ${jsPrimitive(c.value)}: return ${targetFn}(v);`);
          }
          lines.push(`    default: return ${this.rt("_fp")}("invalid discriminator", ${segLit});`);
          lines.push(`  }`);
        } else {
          for (const opt of node.options) {
            lines.push(`  { const _r = ${this.callFn(opt)}(v); if (_r !== ${errSym()}) return _r; }`);
          }
          lines.push(`  return ${fail()}("no union variant matched");`);
        }
        break;
      }

      case "intersection": {
        const merge = this.rt("_mergeValues");
        if (node.preserveStrict) {
          lines.push(`  const _l = ${this.callFn(node.left)}(v);`);
          lines.push(`  if (_l === ${errSym()}) return ${errSym()};`);
          lines.push(`  const _r = ${this.callFn(node.right)}(v);`);
          lines.push(`  if (_r === ${errSym()}) return ${errSym()};`);
          lines.push(`  const _m = ${merge}(_l, _r, true);`);
          lines.push(`  if (_m === ${errSym()}) return ${fail()}("intersection values could not be merged");`);
          lines.push(`  return _m;`);
          break;
        }
        const leftRejects = canRejectKeys(this.ir.nodes, node.left);
        const rightRejects = canRejectKeys(this.ir.nodes, node.right);
        const leftCall = leftRejects ? this.callNonStrictFn(node.left) : this.callFn(node.left);
        const rightCall = rightRejects ? this.callNonStrictFn(node.right) : this.callFn(node.right);
        lines.push(`  const _l = ${leftCall}(v);`);
        lines.push(`  if (_l === ${errSym()}) return ${errSym()};`);
        lines.push(`  const _r = ${rightCall}(v);`);
        lines.push(`  if (_r === ${errSym()}) return ${errSym()};`);
        if (!nonStrict && leftRejects && rightRejects) {
          const rejL = this.emitRejectsKeyExpr(node.left, "_k");
          const rejR = this.emitRejectsKeyExpr(node.right, "_k");
          lines.push(`  if (typeof v === "object" && v !== null) {`);
          lines.push(`    for (const _k in v) { if (${rejL} && ${rejR}) return ${fail()}("unrecognized keys"); }`);
          lines.push(`  }`);
        }
        lines.push(`  const _m = ${merge}(_l, _r);`);
        lines.push(`  if (_m === ${errSym()}) return ${fail()}("intersection values could not be merged");`);
        lines.push(`  return _m;`);
        break;
      }

      case "pipe":
        lines.push(`  const _a = ${nonStrict ? this.callNonStrictFn(node.in) : this.callFn(node.in)}(v);`);
        lines.push(`  if (_a === ${errSym()}) return ${errSym()};`);
        lines.push(`  return ${this.callFn(node.out)}(_a);`);
        break;

      case "builtin_transform":
        if (node.op === "to_number") {
          lines.push(`  try { const _n = Number(v); if (Number.isNaN(_n)) return ${fail()}("expected number"); return _n; } catch { return ${fail()}("expected number"); }`);
        } else {
          lines.push(`  if (typeof v !== "string") return ${fail()}("expected string");`);
          lines.push(`  try { return JSON.parse(v); } catch { return ${fail()}("invalid JSON"); }`);
        }
        break;

      case "custom_check": {
        const fnName = this.addCustomFn(node.fnSource);
        lines.push(`  if (!${fnName}(v)) return ${fail()}(${JSON.stringify(node.message)});`);
        lines.push(`  return v;`);
        break;
      }

      case "custom_transform": {
        const fnName = this.addCustomFn(node.fnSource);
        lines.push(`  return ${fnName}(v);`);
        break;
      }
    }

    lines.push(`}`);
    return lines.join("\n");
  }

  emitDeclsAndRoot(): { readonly decls: string; readonly rootFnName: string } {
    if (this.registry) {
      const rootFnName = this.callFn(this.ir.rootId);
      while (this.sharedWorklist.length > 0) {
        const item = this.sharedWorklist.pop()!;
        if (this.registry.emittedFns.has(item.fnName)) continue;
        const node = this.ir.nodes[item.id];
        if (!node) continue;
        const body = this.emitNodeFn(item.id, node, item.nonStrict, item.fnName);
        this.registry.emittedFns.set(item.fnName, body);
      }
      return { decls: "", rootFnName };
    }

    this.calledFns.add(this.ir.rootId);
    const worklist: Array<{ id: NodeId; nonStrict: boolean }> = [{ id: this.ir.rootId, nonStrict: false }];
    while (worklist.length > 0) {
      const item = worklist.pop()!;
      const targetMap = item.nonStrict ? this.emittedNonStrictFns : this.emittedFns;
      if (targetMap.has(item.id)) continue;
      const node = this.ir.nodes[item.id];
      if (!node) continue;
      const beforeNormal = this.calledFns.size;
      const beforeNonStrict = this.calledNonStrictFns.size;
      const body = this.emitNodeFn(item.id, node, item.nonStrict);
      targetMap.set(item.id, body);
      if (this.calledFns.size > beforeNormal) {
        for (const nextId of this.calledFns) {
          if (!this.emittedFns.has(nextId)) worklist.push({ id: nextId, nonStrict: false });
        }
      }
      if (this.calledNonStrictFns.size > beforeNonStrict) {
        for (const nextId of this.calledNonStrictFns) {
          if (!this.emittedNonStrictFns.has(nextId)) worklist.push({ id: nextId, nonStrict: true });
        }
      }
    }

    const parts: string[] = [];
    if (this.usesNumKeyRegex) {
      parts.push(`const ${this.prefix}NUM_KEY_RE = /^(?:0|[1-9]\\d*)(?:\\.\\d+)?$/;`);
    }
    for (const [lit, name] of this.regexes) {
      parts.push(`const ${name} = ${lit};`);
    }
    for (const [code, name] of this.valueSets) {
      parts.push(`const ${name} = ${code};`);
    }
    for (const [code, name] of this.keySets) {
      parts.push(`const ${name} = ${code};`);
    }
    for (const [fnSrc, name] of this.customFns) {
      parts.push(`const ${name} = (${fnSrc});`);
    }
    for (const decl of this.emittedSpecialized) {
      parts.push(decl);
    }
    for (let id = 0; id < this.ir.nodes.length; id++) {
      const fn = this.emittedFns.get(id);
      if (fn) parts.push(fn);
      const nsFn = this.emittedNonStrictFns.get(id);
      if (nsFn) parts.push(nsFn);
    }

    return { decls: parts.join("\n"), rootFnName: `${this.prefix}p${this.ir.rootId}` };
  }
}

/**
 * Emit an inline-embeddable compiled parser/json-parser for a CompiledIR,
 * using `prefix` for local declarations and `rtPrefix` for imported runtime helpers.
 * Pass a `sharedRegistry` to deduplicate hoisted constants and structurally isomorphic
 * (including recursive) sub-validators across all schemas compiled in the same file.
 */
export function emitInlineParser(
  ir: CompiledIR,
  options: {
    readonly prefix: string;
    readonly rtPrefix?: string;
    readonly kind?: "parser" | "json";
    readonly resultStyle?: ParserResultStyle;
    readonly sharedRegistry?: SharedEmitRegistry;
    readonly target?: TargetProfile;
  },
): InlineEmitResult {
  const rtPrefix = options.rtPrefix ?? "__ak_sc_";
  const emitter = new SchemaCodeEmitter(ir, options.prefix, rtPrefix, options.sharedRegistry, options.target);
  const { decls, rootFnName } = emitter.emitDeclsAndRoot();

  const kind = options.kind ?? "parser";
  const style = options.resultStyle ?? "alloy";
  const wrapperName =
    kind === "json"
      ? "_wrapJson"
      : style === "zod"
        ? "_wrapZod"
        : style === "valibot"
          ? "_wrapValibot"
          : style === "arktype"
            ? "_wrapArktype"
            : style === "yup"
              ? "_wrapYup"
              : "_wrapParser";

  emitter.usedRuntime.add(wrapperName);
  const expr = `${rtPrefix}${wrapperName}(${rootFnName})`;
  return { decls, expr, usedRuntime: emitter.usedRuntime };
}

/**
 * Emit a specialized zero-eval JSON stringifier function for a CompiledIR.
 */
export function emitInlineStringifier(
  ir: CompiledIR,
  options: { readonly prefix: string; readonly rtPrefix?: string },
): InlineEmitResult {
  const rtPrefix = options.rtPrefix ?? "__ak_sc_";
  const usedRuntime = new Set<string>();
  const emitted = new Set<NodeId>();
  const fns: string[] = [];

  const strHelper = () => {
    usedRuntime.add("_str");
    return `${rtPrefix}_str`;
  };

  function emitNode(id: NodeId): string {
    const fnName = `${options.prefix}s${id}`;
    if (emitted.has(id)) return fnName;
    emitted.add(id);
    const n = ir.nodes[id];
    if (!n) {
      fns.push(`function ${fnName}(v) { return JSON.stringify(v); }`);
      return fnName;
    }

    switch (n.kind) {
      case "string":
        fns.push(`function ${fnName}(v) { return ${strHelper()}(v); }`);
        break;
      case "number":
        fns.push(`function ${fnName}(v) { return Number.isFinite(v) ? "" + v : "null"; }`);
        break;
      case "boolean":
        fns.push(`function ${fnName}(v) { return v ? "true" : "false"; }`);
        break;
      case "null":
        fns.push(`function ${fnName}() { return "null"; }`);
        break;
      case "date":
        fns.push(`function ${fnName}(v) { return '"' + v.toISOString() + '"'; }`);
        break;
      case "array": {
        const elFn = emitNode(n.element);
        fns.push(
          `function ${fnName}(v) { let s = "["; for (let i = 0; i < v.length; i++) { if (i > 0) s += ","; s += ${elFn}(v[i]); } return s + "]"; }`,
        );
        break;
      }
      case "object": {
        if (n.mode.kind === "loose" || n.mode.kind === "catchall") {
          fns.push(`function ${fnName}(v) { return JSON.stringify(v); }`);
          break;
        }
        const lines = [`function ${fnName}(v) {`, `  let s = "{"; let first = true;`];
        for (const p of n.properties) {
          if (p.key === "__proto__") continue;
          const pFn = emitNode(p.schema);
          const kLit = JSON.stringify(JSON.stringify(p.key) + ":");
          const valExpr = jsPropAccess("v", p.key);
          if (ir.optout[p.schema] === "optional") {
            lines.push(`  if (${valExpr} !== undefined) { if (!first) s += ","; first = false; s += ${kLit} + ${pFn}(${valExpr}); }`);
          } else {
            lines.push(`  if (!first) s += ","; first = false; s += ${kLit} + ${pFn}(${valExpr});`);
          }
        }
        lines.push(`  return s + "}";`, `}`);
        fns.push(lines.join("\n"));
        break;
      }
      case "optional": {
        const innerFn = emitNode(n.inner);
        fns.push(`function ${fnName}(v) { return v === undefined ? "null" : ${innerFn}(v); }`);
        break;
      }
      case "nullable": {
        const innerFn = emitNode(n.inner);
        fns.push(`function ${fnName}(v) { return v === null ? "null" : ${innerFn}(v); }`);
        break;
      }
      case "readonly":
      case "default":
      case "prefault":
      case "catch":
      case "nonoptional": {
        const innerFn = emitNode(n.inner);
        fns.push(`function ${fnName}(v) { return ${innerFn}(v); }`);
        break;
      }
      default:
        fns.push(`function ${fnName}(v) { return JSON.stringify(v); }`);
        break;
    }
    return fnName;
  }

  const rootName = emitNode(ir.rootId);
  return { decls: fns.join("\n"), expr: rootName, usedRuntime };
}

/**
 * Compile a CompiledIR into a standalone ES module string (zero eval, zero schema library).
 */
export function compileIRToModule(
  ir: CompiledIR,
  options: {
    readonly target?: CompileTarget;
    readonly runtimeSpecifier?: string;
    readonly resultStyle?: ParserResultStyle;
  } = {},
): string {
  const target = options.target ?? "parser";
  const runtimeSpecifier = options.runtimeSpecifier ?? "@alloykit/schema/runtime";
  const rtPrefix = "";

  if (target === "stringify") {
    const out = emitInlineStringifier(ir, { prefix: "_", rtPrefix });
    const imp =
      out.usedRuntime.size > 0
        ? `import { ${[...out.usedRuntime].sort().join(", ")} } from ${jsString(runtimeSpecifier)};\n`
        : "";
    return `${imp}${out.decls}\nexport const stringify = ${out.expr};\nexport default stringify;\n`;
  }

  const out = emitInlineParser(ir, {
    prefix: "_",
    rtPrefix,
    kind: target,
    resultStyle: options.resultStyle ?? "alloy",
  });
  const imp =
    out.usedRuntime.size > 0
      ? `import { ${[...out.usedRuntime].sort().join(", ")} } from ${jsString(runtimeSpecifier)};\n`
      : "";
  return `${imp}${out.decls}\nconst _parser = ${out.expr};\nexport const parse = _parser.parse;\nexport const safeParse = _parser.safeParse;\n${target === "parser" ? "export const is = _parser.is;\n" : ""}export default _parser;\n`;
}
