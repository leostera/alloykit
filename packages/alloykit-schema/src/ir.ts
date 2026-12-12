/**
 * Pure, library-agnostic Intermediate Representation (IR) for @alloykit/schema.
 *
 * Invariant: ZERO imports from TypeScript, esbuild, or any schema library
 * (enforced by `.semguard/rules/compiler-pure.dl`).
 */

export type NodeId = number;

export interface RegexSpec {
  readonly source: string;
  readonly flags: string;
}

export type StringCheckIR =
  | { readonly kind: "min_length"; readonly min: number }
  | { readonly kind: "max_length"; readonly max: number }
  | { readonly kind: "length_equals"; readonly length: number }
  | { readonly kind: "regex"; readonly pattern: RegexSpec; readonly format: string; readonly allowEmpty?: boolean }
  | { readonly kind: "is_normalized"; readonly op: "trim" | "toLowerCase" | "toUpperCase" }
  | { readonly kind: "starts_with"; readonly prefix: string }
  | { readonly kind: "ends_with"; readonly suffix: string }
  | { readonly kind: "includes"; readonly needle: string; readonly position: number | undefined }
  | {
      readonly kind: "url";
      readonly protocol: RegexSpec | undefined;
      readonly hostname: RegexSpec | undefined;
      readonly normalize: boolean;
      readonly preserveRaw?: boolean;
    }
  | { readonly kind: "jwt"; readonly alg: string | undefined }
  | { readonly kind: "ipv6" }
  | { readonly kind: "cidrv6" }
  | { readonly kind: "base64" }
  | { readonly kind: "base64url" }
  | { readonly kind: "credit_card" }
  | { readonly kind: "iban" }
  | {
      readonly kind: "overwrite";
      readonly op: "trim" | "trimStart" | "trimEnd" | "toLowerCase" | "toUpperCase";
    };

export type NumberFormatIR = "integer" | "safeint" | "int32" | "uint32" | "float32" | "float64";

export type NumberCheckIR =
  | { readonly kind: "format"; readonly format: NumberFormatIR }
  | { readonly kind: "gt"; readonly value: number; readonly inclusive: boolean }
  | { readonly kind: "lt"; readonly value: number; readonly inclusive: boolean }
  | { readonly kind: "multiple_of"; readonly value: number; readonly exact?: boolean };

export type BigIntFormatIR = "int64" | "uint64";

export type BigIntCheckIR =
  | { readonly kind: "format"; readonly format: BigIntFormatIR }
  | { readonly kind: "gt"; readonly value: bigint; readonly inclusive: boolean }
  | { readonly kind: "lt"; readonly value: bigint; readonly inclusive: boolean }
  | { readonly kind: "multiple_of"; readonly value: bigint };

export type DateCheckIR =
  | { readonly kind: "gt"; readonly valueMs: number; readonly inclusive: boolean }
  | { readonly kind: "lt"; readonly valueMs: number; readonly inclusive: boolean };

export type LengthCheckIR =
  | { readonly kind: "min_length"; readonly min: number }
  | { readonly kind: "max_length"; readonly max: number }
  | { readonly kind: "length_equals"; readonly length: number };

export type SizeCheckIR =
  | { readonly kind: "min_size"; readonly min: number }
  | { readonly kind: "max_size"; readonly max: number }
  | { readonly kind: "size_equals"; readonly size: number };

export type PrimitiveLiteral = string | number | bigint | boolean | null | undefined;

export type ObjectModeIR =
  | { readonly kind: "strip" }
  | { readonly kind: "strict" }
  | { readonly kind: "loose" }
  | { readonly kind: "catchall"; readonly schema: NodeId; readonly validateDeclaredProps?: boolean };

export interface ObjectPropertyIR {
  readonly key: string;
  readonly schema: NodeId;
}

export interface DiscriminatorCaseIR {
  readonly value: string | number | boolean | null;
  readonly target: NodeId;
}

export interface DiscriminatorTableIR {
  readonly key: string;
  readonly cases: ReadonlyArray<DiscriminatorCaseIR>;
}

export type ConstExprIR =
  | { readonly kind: "primitive"; readonly value: PrimitiveLiteral }
  | { readonly kind: "date"; readonly ms: number }
  | { readonly kind: "array"; readonly items: ReadonlyArray<ConstExprIR> }
  | { readonly kind: "object"; readonly entries: ReadonlyArray<readonly [string, ConstExprIR]> };

export type CoerceModeIR = "zod" | "yup";

export type IRNode =
  | {
      readonly kind: "string";
      readonly coerce: boolean;
      readonly coerceMode?: CoerceModeIR;
      readonly checks: ReadonlyArray<StringCheckIR>;
      readonly lengthUnit?: "codepoint" | "utf16";
    }
  | {
      readonly kind: "number";
      readonly coerce: boolean;
      readonly coerceMode?: CoerceModeIR;
      readonly checks: ReadonlyArray<NumberCheckIR>;
      readonly allowInfinity?: boolean;
    }
  | { readonly kind: "bigint"; readonly coerce: boolean; readonly checks: ReadonlyArray<BigIntCheckIR> }
  | { readonly kind: "boolean"; readonly coerce: boolean; readonly coerceMode?: CoerceModeIR }
  | {
      readonly kind: "date";
      readonly coerce: boolean;
      readonly coerceMode?: CoerceModeIR;
      readonly checks: ReadonlyArray<DateCheckIR>;
    }
  | { readonly kind: "null" }
  | { readonly kind: "undefined" }
  | { readonly kind: "void" }
  | { readonly kind: "nan" }
  | { readonly kind: "any" }
  | { readonly kind: "unknown" }
  | { readonly kind: "never" }
  | { readonly kind: "function" }
  | { readonly kind: "literal"; readonly values: ReadonlyArray<PrimitiveLiteral> }
  | { readonly kind: "enum"; readonly values: ReadonlyArray<string | number> }
  | {
      readonly kind: "object";
      readonly mode: ObjectModeIR;
      readonly properties: ReadonlyArray<ObjectPropertyIR>;
      readonly acceptsArray?: boolean;
      readonly ownExtraKeys?: boolean;
      readonly acceptsFunction?: boolean;
      readonly ownKeysOnly?: boolean;
      readonly plainObjectOnly?: boolean;
      readonly omitUndefinedProps?: boolean;
      readonly preserveObjectIdentity?: boolean;
      readonly arkStripV3?: boolean;
      readonly yupObject?: "strict" | "validate" | "cast";
      readonly yupFnDefaultKeys?: ReadonlyArray<string>;
      readonly yupStrictFieldKeys?: ReadonlyArray<string>;
      readonly yupProtoRejectKeys?: ReadonlyArray<string>;
    }
  | {
      readonly kind: "array";
      readonly element: NodeId;
      readonly checks: ReadonlyArray<LengthCheckIR>;
      readonly preserveHoles?: boolean;
      readonly preserveSparseHoles?: "skip" | "reject";
    }
  | {
      readonly kind: "tuple";
      readonly items: ReadonlyArray<NodeId>;
      readonly rest: NodeId | null;
      readonly stripExtra?: boolean;
      readonly checks?: ReadonlyArray<LengthCheckIR>;
      readonly exactLength?: boolean;
      readonly preserveHoles?: boolean;
    }
  | {
      readonly kind: "record";
      readonly key: NodeId;
      readonly value: NodeId;
      readonly partial: boolean;
      readonly requiredKeys: ReadonlyArray<string | number> | null;
      readonly skipProtoKeys?: boolean;
    }
  | {
      readonly kind: "set";
      readonly value: NodeId;
      readonly checks: ReadonlyArray<SizeCheckIR>;
      readonly checkSizeAfterTransform?: boolean;
    }
  | {
      readonly kind: "map";
      readonly key: NodeId;
      readonly value: NodeId;
      readonly checks: ReadonlyArray<SizeCheckIR>;
      readonly checkSizeAfterTransform?: boolean;
    }
  | {
      readonly kind: "optional";
      readonly inner: NodeId;
      readonly exact?: boolean;
      readonly shallow?: boolean;
    }
  | {
      readonly kind: "nullable";
      readonly inner: NodeId;
      readonly shallow?: boolean;
    }
  | { readonly kind: "nonoptional"; readonly inner: NodeId }
  | { readonly kind: "readonly"; readonly inner: NodeId }
  | {
      readonly kind: "default";
      readonly inner: NodeId;
      readonly value: ConstExprIR;
      readonly exact?: boolean;
      readonly parseDefault?: boolean;
    }
  | {
      readonly kind: "prefault";
      readonly inner: NodeId;
      readonly value: ConstExprIR;
      readonly requiredKey?: boolean;
      readonly trigger?: "undefined" | "null" | "nullish";
    }
  | {
      readonly kind: "catch";
      readonly inner: NodeId;
      readonly value: ConstExprIR;
      readonly fallbackOnMissing?: boolean;
      readonly inheritOptionality?: boolean;
    }
  | { readonly kind: "exclude"; readonly inner: NodeId; readonly values: ReadonlyArray<PrimitiveLiteral> }
  | {
      readonly kind: "union";
      readonly options: ReadonlyArray<NodeId>;
      readonly discriminator: DiscriminatorTableIR | null;
      readonly shallow?: boolean;
    }
  | {
      readonly kind: "intersection";
      readonly left: NodeId;
      readonly right: NodeId;
      readonly preserveStrict?: boolean;
    }
  | { readonly kind: "pipe"; readonly in: NodeId; readonly out: NodeId }
  | {
      readonly kind: "builtin_transform";
      readonly op: "parse_json" | "to_number";
    }
  | {
      readonly kind: "custom_check";
      readonly fnSource: string;
      readonly message: string;
    }
  | {
      readonly kind: "custom_transform";
      readonly fnSource: string;
    };

export type OptInKind = "optional" | "defaulted" | undefined;
export type OptOutKind = "optional" | undefined;

export interface CompiledIR {
  readonly rootId: NodeId;
  readonly nodes: ReadonlyArray<IRNode>;
  readonly mutates: ReadonlyArray<boolean>;
  readonly optin: ReadonlyArray<OptInKind>;
  readonly optout: ReadonlyArray<OptOutKind>;
}

export class AlloySchemaCompileError extends Error {
  readonly schemaPath: string;

  constructor(schemaPath: string, message: string, frontend = "alloykit/schema") {
    super(`[${frontend}] cannot compile schema at ${schemaPath}: ${message}`);
    this.name = "AlloySchemaCompileError";
    this.schemaPath = schemaPath;
  }
}

export function toRegexSpec(re: RegExp, path = "$"): RegexSpec {
  if (re.flags.includes("g") || re.flags.includes("y")) {
    throw new AlloySchemaCompileError(
      path,
      `stateful regex flags ('g'/'y') in /${re.source}/${re.flags} are not supported AOT`,
    );
  }
  return { source: re.source, flags: re.flags };
}

export function isIdentityTransform(fn: unknown): boolean {
  if (typeof fn !== "function") return false;
  const src = Function.prototype.toString.call(fn).trim();
  const arrow =
    /^\(?\s*([A-Za-z_$][\w$]*)\s*\)?\s*=>\s*(?:\{\s*return\s+([A-Za-z_$][\w$]*)\s*;?\s*\}|\(?\s*([A-Za-z_$][\w$]*)\s*\)?)$/.exec(
      src,
    );
  if (arrow) return arrow[1] === (arrow[2] ?? arrow[3]);
  const func =
    /^function(?:\s+[A-Za-z_$][\w$]*)?\s*\(\s*([A-Za-z_$][\w$]*)\s*\)\s*\{\s*return\s+([A-Za-z_$][\w$]*)\s*;?\s*\}$/.exec(
      src,
    );
  if (func) return func[1] === func[2];
  return false;
}

export function serializeConstValue(
  val: unknown,
  path: string,
  seenObjs = new Set<object>(),
): ConstExprIR {
  if (
    val === null ||
    val === undefined ||
    typeof val === "string" ||
    typeof val === "number" ||
    typeof val === "boolean" ||
    typeof val === "bigint"
  ) {
    return { kind: "primitive", value: val };
  }
  if (val instanceof Date) {
    return { kind: "date", ms: val.getTime() };
  }
  if (typeof val === "object") {
    if (seenObjs.has(val)) {
      throw new AlloySchemaCompileError(path, "cyclic default/catch value cannot be serialized AOT");
    }
    seenObjs.add(val);
    try {
      if (Array.isArray(val)) {
        return {
          kind: "array",
          items: val.map((item, i) => serializeConstValue(item, `${path}[${i}]`, seenObjs)),
        };
      }
      const proto: unknown = Object.getPrototypeOf(val);
      if (proto !== Object.prototype && proto !== null) {
        const name =
          typeof proto === "object" && proto !== null && "constructor" in proto
            ? String((proto as { constructor?: { name?: string } }).constructor?.name ?? "unknown")
            : "unknown";
        throw new AlloySchemaCompileError(
          path,
          `non-plain object default/catch value (${name}) cannot be serialized AOT`,
        );
      }
      const entries: Array<readonly [string, ConstExprIR]> = [];
      for (const [k, v] of Object.entries(val)) {
        entries.push([k, serializeConstValue(v, `${path}.${k}`, seenObjs)]);
      }
      return { kind: "object", entries };
    } finally {
      seenObjs.delete(val);
    }
  }
  throw new AlloySchemaCompileError(
    path,
    `default/catch value of type '${typeof val}' cannot be serialized AOT`,
  );
}

/**
 * True if node `id` can validly accept `undefined` as input.
 */
export function mayAcceptUndefined(
  nodes: ReadonlyArray<IRNode>,
  id: NodeId,
  visited = new Set<NodeId>(),
): boolean {
  if (visited.has(id)) return true;
  visited.add(id);
  const n = nodes[id];
  if (!n) return true;
  switch (n.kind) {
    case "optional":
      return n.exact ? mayAcceptUndefined(nodes, n.inner, visited) : true;
    case "default":
      return n.exact ? mayAcceptUndefined(nodes, n.inner, visited) : true;
    case "undefined":
    case "void":
    case "any":
    case "unknown":
    case "prefault":
    case "catch":
      return true;
    case "string":
    case "number":
    case "bigint":
    case "boolean":
    case "date":
      return n.coerce && (n.kind === "bigint" || n.coerceMode !== "yup");
    case "exclude":
      return !n.values.includes(undefined) && mayAcceptUndefined(nodes, n.inner, visited);
    case "literal":
      return n.values.includes(undefined);
    case "readonly":
    case "nullable":
    case "nonoptional":
      return mayAcceptUndefined(nodes, n.inner, visited);
    case "pipe":
      return mayAcceptUndefined(nodes, n.in, visited);
    case "union":
      return n.options.some((opt) => mayAcceptUndefined(nodes, opt, visited));
    case "intersection":
      return (
        mayAcceptUndefined(nodes, n.left, visited) &&
        mayAcceptUndefined(nodes, n.right, visited)
      );
    default:
      return false;
  }
}

/**
 * Conservative static predicate proving that validating `undefined` against node `id`
 * is guaranteed to fail, making JavaScript `key in obj` presence checks redundant for
 * required non-prototype object properties (proven in `AlloyKit.SchemaElision`).
 */
export function rejectsUndefined(nodes: ReadonlyArray<IRNode>, id: NodeId): boolean {
  return !mayAcceptUndefined(nodes, id);
}

/**
 * True if a node can reject unrecognized/invalid object keys (strict objects and records),
 * used for Zod intersection key reconciliation.
 */
export function canRejectKeys(
  nodes: ReadonlyArray<IRNode>,
  id: NodeId,
  visited = new Set<NodeId>(),
): boolean {
  if (visited.has(id)) return false;
  visited.add(id);
  const n = nodes[id];
  if (!n) return false;
  if (n.kind === "object" && n.mode.kind === "strict") return true;
  if (n.kind === "record") return true;
  if (
    n.kind === "readonly" ||
    n.kind === "optional" ||
    n.kind === "nullable" ||
    n.kind === "nonoptional" ||
    n.kind === "default" ||
    n.kind === "prefault"
  ) {
    return canRejectKeys(nodes, n.inner, visited);
  }
  if (n.kind === "pipe") {
    return canRejectKeys(nodes, n.in, visited);
  }
  if (n.kind === "intersection") {
    return (
      !n.preserveStrict &&
      canRejectKeys(nodes, n.left, visited) &&
      canRejectKeys(nodes, n.right, visited)
    );
  }
  return false;
}

function unwrapObjectNode(
  nodes: ReadonlyArray<IRNode | undefined>,
  id: NodeId,
): Extract<IRNode, { kind: "object" }> | null {
  const node = nodes[id];
  if (!node) return null;
  if (node.kind === "object") return node;
  if (node.kind === "readonly") return unwrapObjectNode(nodes, node.inner);
  return null;
}

function extractDiscriminatorValues(
  nodes: ReadonlyArray<IRNode | undefined>,
  nodeId: NodeId,
): Array<string | number | boolean | null> | null {
  const node = nodes[nodeId];
  if (!node) return null;
  if (node.kind === "literal") {
    const out: Array<string | number | boolean | null> = [];
    for (const v of node.values) {
      if (
        typeof v === "string" ||
        typeof v === "number" ||
        typeof v === "boolean" ||
        v === null
      ) {
        if (typeof v === "number" && Number.isNaN(v)) return null;
        out.push(v);
      } else {
        return null;
      }
    }
    return out.length > 0 ? out : null;
  }
  if (node.kind === "enum") {
    return [...node.values];
  }
  if (node.kind === "null") {
    return [null];
  }
  return null;
}

export function isDeepEqualConst(a: ConstExprIR, b: ConstExprIR): boolean {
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

/**
 * Evaluate a zero-arg or context-ignoring callback twice with a proxy trap and verify
 * deterministic, plain-serializable constant output for AOT inlining.
 */
export function extractStaticFnConst(
  fn: (ctx: unknown) => unknown,
  path: string,
  label: string,
  source = "alloykit/schema",
): ConstExprIR {
  const trap = new Proxy(
    {},
    {
      get(_target, prop) {
        throw new AlloySchemaCompileError(
          path,
          `dynamic ${label} callback accesses context property '${String(prop)}'`,
          source,
        );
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
    throw new AlloySchemaCompileError(path, `dynamic ${label} callback threw during AOT evaluation`, source);
  }
  const c1 = serializeConstValue(v1, path);
  const c2 = serializeConstValue(v2, path);
  if (!isDeepEqualConst(c1, c2)) {
    throw new AlloySchemaCompileError(path, `non-deterministic ${label} callback cannot be compiled AOT`, source);
  }
  return c1;
}

export function tryBuildDiscriminator(
  nodes: ReadonlyArray<IRNode | undefined>,
  optionIds: ReadonlyArray<NodeId>,
  explicitKey?: string,
): DiscriminatorTableIR | null {
  if (optionIds.length < 2) return null;
  const objNodes: Array<{ id: NodeId; obj: Extract<IRNode, { kind: "object" }> }> = [];
  for (const id of optionIds) {
    const obj = unwrapObjectNode(nodes, id);
    if (!obj) return null;
    objNodes.push({ id, obj });
  }

  const firstObj = objNodes[0];
  if (!firstObj) return null;
  const candidateKeys: string[] = explicitKey
    ? [explicitKey]
    : firstObj.obj.properties.map((p) => p.key);

  for (const key of candidateKeys) {
    if (key === "__proto__") continue;
    const seen = new Set<string | number | boolean | null>();
    const cases: DiscriminatorCaseIR[] = [];
    let valid = true;

    for (const { id, obj } of objNodes) {
      const prop = obj.properties.find((p) => p.key === key);
      if (!prop) {
        valid = false;
        break;
      }
      const vals = extractDiscriminatorValues(nodes, prop.schema);
      if (!vals) {
        valid = false;
        break;
      }
      for (const v of vals) {
        if (seen.has(v)) {
          valid = false;
          break;
        }
        seen.add(v);
        cases.push({ value: v, target: id });
      }
      if (!valid) break;
    }

    if (valid && cases.length > 0) {
      return { key, cases };
    }
  }
  return null;
}

export function getFiniteRecordKeys(
  nodes: ReadonlyArray<IRNode | undefined>,
  keyNodeId: NodeId,
): Array<string | number> | null {
  const node = nodes[keyNodeId];
  if (!node) return null;
  if (node.kind === "enum") {
    return [...node.values];
  }
  if (node.kind === "literal") {
    const keys: Array<string | number> = [];
    for (const v of node.values) {
      if (typeof v === "string" || typeof v === "number") {
        keys.push(v);
      }
    }
    return keys.length === node.values.length ? keys : null;
  }
  return null;
}

export function computeOptionality(nodes: ReadonlyArray<IRNode>): {
  optin: OptInKind[];
  optout: OptOutKind[];
} {
  const optin = new Array<OptInKind>(nodes.length).fill(undefined);
  const optout = new Array<OptOutKind>(nodes.length).fill(undefined);

  let changed = true;
  while (changed) {
    changed = false;
    for (const [i, n] of nodes.entries()) {
      let nextIn: OptInKind = optin[i];
      let nextOut: OptOutKind = optout[i];

      switch (n.kind) {
        case "optional":
          nextIn = n.shallow ? "optional" : optin[n.inner] === "defaulted" ? "defaulted" : "optional";
          nextOut = "optional";
          break;
        case "default":
          nextIn = "defaulted";
          nextOut = undefined;
          break;
        case "prefault":
          nextIn = n.requiredKey || n.trigger === "null" ? undefined : "defaulted";
          nextOut = undefined;
          break;
        case "catch":
          if (n.inheritOptionality) {
            nextIn = optin[n.inner];
            nextOut = optout[n.inner];
          } else if (n.fallbackOnMissing) {
            nextIn = "defaulted";
            nextOut = undefined;
          } else {
            nextIn = optin[n.inner] === "defaulted" ? "defaulted" : "optional";
            nextOut = optout[n.inner];
          }
          break;
        case "nullable":
          if (n.shallow) {
            nextIn = undefined;
            nextOut = undefined;
          } else {
            nextIn = optin[n.inner];
            nextOut = optout[n.inner];
          }
          break;
        case "readonly":
          nextIn = optin[n.inner];
          nextOut = optout[n.inner];
          break;
        case "exclude": {
          const rejectsUndef = n.values.includes(undefined);
          nextIn = rejectsUndef ? undefined : optin[n.inner];
          nextOut = rejectsUndef ? undefined : optout[n.inner];
          break;
        }
        case "pipe":
          nextIn = optin[n.in];
          nextOut = optout[n.out];
          break;
        case "union": {
          if (n.shallow) {
            nextIn = undefined;
            nextOut = undefined;
            break;
          }
          let uIn: OptInKind = undefined;
          let uOut: OptOutKind = undefined;
          for (const opt of n.options) {
            const oi = optin[opt];
            if (oi === "defaulted") uIn = "defaulted";
            else if (oi === "optional" && uIn === undefined) uIn = "optional";
            if (optout[opt] === "optional") uOut = "optional";
          }
          nextIn = uIn;
          nextOut = uOut;
          break;
        }
        default:
          nextIn = undefined;
          nextOut = undefined;
          break;
      }

      if (nextIn !== optin[i] || nextOut !== optout[i]) {
        optin[i] = nextIn;
        optout[i] = nextOut;
        changed = true;
      }
    }
  }

  return { optin, optout };
}

export function computeMutates(
  nodes: ReadonlyArray<IRNode>,
  optin: ReadonlyArray<OptInKind>,
): boolean[] {
  const mutates = new Array<boolean>(nodes.length).fill(false);

  for (const [i, n] of nodes.entries()) {
    switch (n.kind) {
      case "string":
        if (
          n.coerce ||
          n.checks.some((c) => c.kind === "overwrite" || (c.kind === "url" && c.normalize))
        ) {
          mutates[i] = true;
        }
        break;
      case "number":
      case "bigint":
      case "boolean":
      case "date":
        if (n.coerce) mutates[i] = true;
        break;
      case "object":
        if (
          n.mode.kind === "strip" ||
          n.omitUndefinedProps === true ||
          (!n.preserveObjectIdentity && n.properties.some((p) => p.key === "__proto__"))
        ) {
          mutates[i] = true;
        }
        break;
      case "tuple": {
        const lastItem = n.items[n.items.length - 1];
        if (
          n.stripExtra ||
          (!n.exactLength && lastItem !== undefined && optin[lastItem] !== undefined)
        ) {
          mutates[i] = true;
        }
        break;
      }
      case "default":
      case "prefault":
      case "catch":
      case "readonly":
      case "intersection":
      case "pipe":
      case "builtin_transform":
      case "custom_transform":
        mutates[i] = true;
        break;
      default:
        break;
    }
  }

  let changed = true;
  while (changed) {
    changed = false;
    for (const [i, n] of nodes.entries()) {
      if (mutates[i]) continue;
      let m = false;
      switch (n.kind) {
        case "object":
          m =
            n.properties.some((p) => mutates[p.schema]) ||
            (n.mode.kind === "catchall" && mutates[n.mode.schema] === true);
          break;
        case "array":
          m = mutates[n.element] === true;
          break;
        case "tuple":
          m =
            n.items.some((id) => mutates[id]) || (n.rest !== null && mutates[n.rest] === true);
          break;
        case "record":
          m = mutates[n.key] === true || mutates[n.value] === true;
          break;
        case "set":
          m = mutates[n.value] === true;
          break;
        case "map":
          m = mutates[n.key] === true || mutates[n.value] === true;
          break;
        case "optional":
        case "nullable":
        case "nonoptional":
        case "exclude":
          m = mutates[n.inner] === true;
          break;
        case "union":
          m = n.options.some((id) => mutates[id]);
          break;
        default:
          break;
      }
      if (m) {
        mutates[i] = true;
        changed = true;
      }
    }
  }

  return mutates;
}

export function finalizeIR(rootId: NodeId, nodes: ReadonlyArray<IRNode | undefined>): CompiledIR {
  const finalized: IRNode[] = nodes.map((n, idx) => {
    if (!n) {
      throw new AlloySchemaCompileError("$", `internal error: unresolved IR node ${idx}`);
    }
    return n;
  });
  const { optin, optout } = computeOptionality(finalized);
  const mutates = computeMutates(finalized, optin);
  return { rootId, nodes: finalized, mutates, optin, optout };
}
