/**
 * Valibot v1 -> CompiledIR extractor.
 *
 * Pure object-graph inspection: zero dependency on `valibot`.
 * Hard-fails with AlloySchemaCompileError on custom closures (`v.custom`, `v.check`,
 * `v.rawCheck`, non-identity `v.transform`, dynamic defaults/fallbacks, async schemas).
 */

import {
  AlloySchemaCompileError,
  extractStaticFnConst,
  finalizeIR,
  isIdentityTransform,
  serializeConstValue,
  toRegexSpec,
  tryBuildDiscriminator,
  type BigIntCheckIR,
  type CompiledIR,
  type ConstExprIR,
  type DateCheckIR,
  type IRNode,
  type LengthCheckIR,
  type NodeId,
  type NumberCheckIR,
  type ObjectModeIR,
  type ObjectPropertyIR,
  type PrimitiveLiteral,
  type SizeCheckIR,
  type StringCheckIR,
} from "./ir.js";
import { extractClosedPureFn } from "./closed-fn.js";

interface RawValibotItem {
  readonly kind: string;
  readonly type: string;
  readonly async?: boolean;
  readonly pipe?: ReadonlyArray<RawValibotItem>;
  readonly literal?: unknown;
  readonly options?: ReadonlyArray<unknown>;
  readonly entries?: Record<string, unknown>;
  readonly rest?: unknown;
  readonly item?: unknown;
  readonly items?: ReadonlyArray<unknown>;
  readonly key?: unknown;
  readonly value?: unknown;
  readonly wrapped?: unknown;
  readonly default?: unknown;
  readonly fallback?: unknown;
  readonly getter?: (dataset?: unknown) => unknown;
  readonly check?: unknown;
  readonly message?: unknown;
  readonly requirement?: unknown;
  readonly operation?: unknown;
  readonly config?: unknown;
  readonly [k: string]: unknown;
}

function isRawValibotItem(val: unknown): val is RawValibotItem {
  if (typeof val !== "object" || val === null) return false;
  if (!("kind" in val) || !("type" in val)) return false;
  return typeof val.kind === "string" && typeof val.type === "string";
}

export function isValibotSchema(val: unknown): boolean {
  return isRawValibotItem(val) && val.kind === "schema";
}

function fail(path: string, message: string): never {
  throw new AlloySchemaCompileError(path, message, "alloykit/valibot");
}

function isPrimitiveLiteral(v: unknown): v is PrimitiveLiteral {
  return (
    v === null ||
    v === undefined ||
    typeof v === "string" ||
    typeof v === "number" ||
    typeof v === "boolean" ||
    typeof v === "bigint"
  );
}

function collectVariantOptions(
  options: ReadonlyArray<unknown>,
  key: string,
  path: string,
  out: RawValibotItem[],
): void {
  for (const [i, opt] of options.entries()) {
    if (!isRawValibotItem(opt) || opt.kind !== "schema") {
      fail(`${path}|[${i}]`, "variant option is not a Valibot schema");
    }
    if (opt.type === "variant" && opt.key === key && Array.isArray(opt.options)) {
      collectVariantOptions(opt.options, key, `${path}|[${i}]`, out);
    } else {
      out.push(opt);
    }
  }
}

function extractPipeStringChecks(actions: ReadonlyArray<RawValibotItem>, path: string): StringCheckIR[] {
  const checks: StringCheckIR[] = [];
  for (const action of actions) {
    if (action.kind === "metadata") continue;
    if (action.kind === "transformation") {
      switch (action.type) {
        case "brand":
        case "flavor":
        case "readonly":
          continue;
        case "trim":
          checks.push({ kind: "overwrite", op: "trim" });
          continue;
        case "trim_start":
          checks.push({ kind: "overwrite", op: "trimStart" });
          continue;
        case "trim_end":
          checks.push({ kind: "overwrite", op: "trimEnd" });
          continue;
        case "to_lower_case":
          checks.push({ kind: "overwrite", op: "toLowerCase" });
          continue;
        case "to_upper_case":
          checks.push({ kind: "overwrite", op: "toUpperCase" });
          continue;
        case "transform":
          if (isIdentityTransform(action.operation)) continue;
          fail(path, "v.transform() closures cannot be compiled AOT");
        default:
          fail(path, `unsupported Valibot string transformation '${action.type}'`);
      }
    }
    if (action.kind !== "validation") {
      fail(path, `unsupported Valibot pipe item '${action.kind}' (${action.type})`);
    }
    switch (action.type) {
      case "min_length":
        if (typeof action.requirement !== "number") fail(path, "malformed minLength");
        checks.push({ kind: "min_length", min: action.requirement });
        break;
      case "max_length":
        if (typeof action.requirement !== "number") fail(path, "malformed maxLength");
        checks.push({ kind: "max_length", max: action.requirement });
        break;
      case "length":
        if (typeof action.requirement !== "number") fail(path, "malformed length");
        checks.push({ kind: "length_equals", length: action.requirement });
        break;
      case "non_empty":
        checks.push({ kind: "min_length", min: 1 });
        break;
      case "starts_with":
        if (typeof action.requirement !== "string") fail(path, "malformed startsWith");
        checks.push({ kind: "starts_with", prefix: action.requirement });
        break;
      case "ends_with":
        if (typeof action.requirement !== "string") fail(path, "malformed endsWith");
        checks.push({ kind: "ends_with", suffix: action.requirement });
        break;
      case "includes":
        if (typeof action.requirement !== "string") fail(path, "malformed includes");
        checks.push({ kind: "includes", needle: action.requirement, position: undefined });
        break;
      case "url":
        checks.push({ kind: "url", protocol: undefined, hostname: undefined, normalize: false, preserveRaw: true });
        break;
      case "ipv6":
        if (action.requirement instanceof RegExp) {
          checks.push({ kind: "regex", pattern: toRegexSpec(action.requirement, path), format: "ipv6" });
        } else {
          checks.push({ kind: "ipv6" });
        }
        break;
      case "base64":
        if (action.requirement instanceof RegExp) {
          checks.push({ kind: "regex", pattern: toRegexSpec(action.requirement, path), format: "base64" });
        } else {
          checks.push({ kind: "base64" });
        }
        break;
      case "regex":
        if (!(action.requirement instanceof RegExp)) fail(path, "malformed regex requirement");
        checks.push({ kind: "regex", pattern: toRegexSpec(action.requirement, path), format: "regex" });
        break;
      case "value":
        if (typeof action.requirement !== "string") fail(path, "malformed value requirement");
        checks.push({ kind: "starts_with", prefix: action.requirement });
        checks.push({ kind: "length_equals", length: action.requirement.length });
        break;
      default:
        if (action.requirement instanceof RegExp) {
          checks.push({ kind: "regex", pattern: toRegexSpec(action.requirement, path), format: action.type });
        } else {
          fail(path, `unsupported Valibot string validation '${action.type}'`);
        }
        break;
    }
  }
  return checks;
}

function extractPipeNumberChecks(
  actions: ReadonlyArray<RawValibotItem>,
  path: string,
): { checks: NumberCheckIR[]; allowInfinity: boolean } {
  const checks: NumberCheckIR[] = [];
  let allowInfinity = true;
  for (const action of actions) {
    if (action.kind === "metadata") continue;
    if (action.kind === "transformation") {
      if (action.type === "brand" || action.type === "flavor" || action.type === "readonly") continue;
      if (action.type === "transform" && isIdentityTransform(action.operation)) continue;
      fail(path, `unsupported Valibot number transformation '${action.type}'`);
    }
    if (action.kind !== "validation") fail(path, `unsupported Valibot pipe item '${action.type}'`);
    switch (action.type) {
      case "finite":
        allowInfinity = false;
        break;
      case "integer":
        allowInfinity = false;
        checks.push({ kind: "format", format: "integer" });
        break;
      case "safe_integer":
        allowInfinity = false;
        checks.push({ kind: "format", format: "safeint" });
        break;
      case "min_value":
        if (typeof action.requirement !== "number") fail(path, "malformed minValue");
        checks.push({ kind: "gt", value: action.requirement, inclusive: true });
        break;
      case "max_value":
        if (typeof action.requirement !== "number") fail(path, "malformed maxValue");
        checks.push({ kind: "lt", value: action.requirement, inclusive: true });
        break;
      case "gt_value":
        if (typeof action.requirement !== "number") fail(path, "malformed gtValue");
        checks.push({ kind: "gt", value: action.requirement, inclusive: false });
        break;
      case "lt_value":
        if (typeof action.requirement !== "number") fail(path, "malformed ltValue");
        checks.push({ kind: "lt", value: action.requirement, inclusive: false });
        break;
      case "value":
        if (typeof action.requirement !== "number") fail(path, "malformed value");
        checks.push({ kind: "gt", value: action.requirement, inclusive: true });
        checks.push({ kind: "lt", value: action.requirement, inclusive: true });
        break;
      case "multiple_of":
        if (typeof action.requirement !== "number") fail(path, "malformed multipleOf");
        checks.push({ kind: "multiple_of", value: action.requirement, exact: true });
        break;
      default:
        fail(path, `unsupported Valibot number validation '${action.type}'`);
    }
  }
  return { checks, allowInfinity };
}

function extractPipeBigIntChecks(actions: ReadonlyArray<RawValibotItem>, path: string): BigIntCheckIR[] {
  const checks: BigIntCheckIR[] = [];
  for (const action of actions) {
    if (action.kind === "metadata") continue;
    if (action.kind === "transformation") {
      if (action.type === "brand" || action.type === "flavor" || action.type === "readonly") continue;
      if (action.type === "transform" && isIdentityTransform(action.operation)) continue;
      fail(path, `unsupported Valibot bigint transformation '${action.type}'`);
    }
    if (action.kind !== "validation") fail(path, `unsupported Valibot pipe item '${action.type}'`);
    switch (action.type) {
      case "min_value":
        if (typeof action.requirement !== "bigint") fail(path, "malformed bigint minValue");
        checks.push({ kind: "gt", value: action.requirement, inclusive: true });
        break;
      case "max_value":
        if (typeof action.requirement !== "bigint") fail(path, "malformed bigint maxValue");
        checks.push({ kind: "lt", value: action.requirement, inclusive: true });
        break;
      case "gt_value":
        if (typeof action.requirement !== "bigint") fail(path, "malformed bigint gtValue");
        checks.push({ kind: "gt", value: action.requirement, inclusive: false });
        break;
      case "lt_value":
        if (typeof action.requirement !== "bigint") fail(path, "malformed bigint ltValue");
        checks.push({ kind: "lt", value: action.requirement, inclusive: false });
        break;
      case "multiple_of":
        if (typeof action.requirement !== "bigint") fail(path, "malformed bigint multipleOf");
        checks.push({ kind: "multiple_of", value: action.requirement });
        break;
      default:
        fail(path, `unsupported Valibot bigint validation '${action.type}'`);
    }
  }
  return checks;
}

function extractPipeDateChecks(actions: ReadonlyArray<RawValibotItem>, path: string): DateCheckIR[] {
  const checks: DateCheckIR[] = [];
  for (const action of actions) {
    if (action.kind === "metadata") continue;
    if (action.kind === "transformation") {
      if (action.type === "brand" || action.type === "flavor" || action.type === "readonly") continue;
      if (action.type === "transform" && isIdentityTransform(action.operation)) continue;
      fail(path, `unsupported Valibot date transformation '${action.type}'`);
    }
    if (action.kind !== "validation") fail(path, `unsupported Valibot pipe item '${action.type}'`);
    if (!(action.requirement instanceof Date)) fail(path, `unsupported Valibot date validation '${action.type}'`);
    const ms = action.requirement.getTime();
    switch (action.type) {
      case "min_value":
        checks.push({ kind: "gt", valueMs: ms, inclusive: true });
        break;
      case "max_value":
        checks.push({ kind: "lt", valueMs: ms, inclusive: true });
        break;
      case "gt_value":
        checks.push({ kind: "gt", valueMs: ms, inclusive: false });
        break;
      case "lt_value":
        checks.push({ kind: "lt", valueMs: ms, inclusive: false });
        break;
      default:
        fail(path, `unsupported Valibot date validation '${action.type}'`);
    }
  }
  return checks;
}

function extractPipeLengthChecks(actions: ReadonlyArray<RawValibotItem>, path: string): LengthCheckIR[] {
  const checks: LengthCheckIR[] = [];
  for (const action of actions) {
    if (action.kind === "metadata") continue;
    if (action.kind === "transformation") {
      if (action.type === "brand" || action.type === "flavor" || action.type === "readonly") continue;
      if (action.type === "transform" && isIdentityTransform(action.operation)) continue;
      fail(path, `unsupported Valibot array transformation '${action.type}'`);
    }
    if (action.kind !== "validation") fail(path, `unsupported Valibot pipe item '${action.type}'`);
    switch (action.type) {
      case "min_length":
        if (typeof action.requirement !== "number") fail(path, "malformed minLength");
        checks.push({ kind: "min_length", min: action.requirement });
        break;
      case "max_length":
        if (typeof action.requirement !== "number") fail(path, "malformed maxLength");
        checks.push({ kind: "max_length", max: action.requirement });
        break;
      case "length":
        if (typeof action.requirement !== "number") fail(path, "malformed length");
        checks.push({ kind: "length_equals", length: action.requirement });
        break;
      case "non_empty":
        checks.push({ kind: "min_length", min: 1 });
        break;
      default:
        fail(path, `unsupported Valibot array validation '${action.type}'`);
    }
  }
  return checks;
}

function extractPipeSizeChecks(actions: ReadonlyArray<RawValibotItem>, path: string): SizeCheckIR[] {
  const checks: SizeCheckIR[] = [];
  for (const action of actions) {
    if (action.kind === "metadata") continue;
    if (action.kind === "transformation") {
      if (action.type === "brand" || action.type === "flavor" || action.type === "readonly") continue;
      if (action.type === "transform" && isIdentityTransform(action.operation)) continue;
      fail(path, `unsupported Valibot collection transformation '${action.type}'`);
    }
    if (action.kind !== "validation") fail(path, `unsupported Valibot pipe item '${action.type}'`);
    switch (action.type) {
      case "min_size":
        if (typeof action.requirement !== "number") fail(path, "malformed minSize");
        checks.push({ kind: "min_size", min: action.requirement });
        break;
      case "max_size":
        if (typeof action.requirement !== "number") fail(path, "malformed maxSize");
        checks.push({ kind: "max_size", max: action.requirement });
        break;
      case "size":
        if (typeof action.requirement !== "number") fail(path, "malformed size");
        checks.push({ kind: "size_equals", size: action.requirement });
        break;
      case "non_empty":
        checks.push({ kind: "min_size", min: 1 });
        break;
      default:
        fail(path, `unsupported Valibot collection validation '${action.type}'`);
    }
  }
  return checks;
}

function assertOnlyPassthroughPipeActions(
  actions: ReadonlyArray<RawValibotItem>,
  schemaType: string,
  path: string,
): void {
  for (const action of actions) {
    if (action.kind === "metadata") continue;
    if (action.kind === "transformation") {
      if (action.type === "brand" || action.type === "flavor" || action.type === "readonly") continue;
      if (action.type === "transform" && isIdentityTransform(action.operation)) continue;
    }
    fail(path, `unsupported Valibot pipe action '${action.type}' on '${schemaType}'`);
  }
}

function extractValibotDefaultConst(
  rawVal: unknown,
  path: string,
  label: string,
): ConstExprIR {
  if (typeof rawVal !== "function") {
    return serializeConstValue(rawVal, path);
  }
  if (rawVal.length > 0) {
    fail(path, `parameterized ${label} function cannot be compiled AOT`);
  }
  let fnSrc: string;
  try {
    fnSrc = Function.prototype.toString.call(rawVal);
  } catch {
    fail(path, `dynamic ${label} function cannot be compiled AOT`);
  }
  if (/\barguments\b/.test(fnSrc)) {
    fail(path, `dynamic ${label} function accessing arguments cannot be compiled AOT`);
  }
  return extractStaticFnConst(rawVal as () => unknown, path, label);
}

function formatComparableLiteral(req: unknown): string | null {
  if (typeof req === "number") {
    if (Number.isNaN(req)) return null;
    if (Object.is(req, -0)) return "-0";
    if (!Number.isFinite(req)) return req > 0 ? "Infinity" : "-Infinity";
    return String(req);
  }
  if (typeof req === "bigint") return `${req.toString()}n`;
  if (typeof req === "string") return JSON.stringify(req);
  return null;
}

function buildTrailingScalarValidationFn(
  action: RawValibotItem,
): { readonly fnSource: string; readonly message: string } | null {
  const customMsg = typeof action.message === "string" ? action.message : null;
  switch (action.type) {
    case "gt_value": {
      const lit = formatComparableLiteral(action.requirement);
      if (lit === null) return null;
      return { fnSource: `(v) => v > ${lit}`, message: customMsg ?? `expected value > ${lit}` };
    }
    case "lt_value": {
      const lit = formatComparableLiteral(action.requirement);
      if (lit === null) return null;
      return { fnSource: `(v) => v < ${lit}`, message: customMsg ?? `expected value < ${lit}` };
    }
    case "min_value": {
      const lit = formatComparableLiteral(action.requirement);
      if (lit === null) return null;
      return { fnSource: `(v) => v >= ${lit}`, message: customMsg ?? `expected value >= ${lit}` };
    }
    case "max_value": {
      const lit = formatComparableLiteral(action.requirement);
      if (lit === null) return null;
      return { fnSource: `(v) => v <= ${lit}`, message: customMsg ?? `expected value <= ${lit}` };
    }
    case "integer":
      return { fnSource: "(v) => Number.isInteger(v)", message: customMsg ?? "expected integer" };
    case "safe_integer":
      return { fnSource: "(v) => Number.isSafeInteger(v)", message: customMsg ?? "expected safe integer" };
    case "finite":
      return { fnSource: "(v) => Number.isFinite(v)", message: customMsg ?? "expected finite number" };
    case "multiple_of": {
      if (typeof action.requirement !== "number" || !Number.isFinite(action.requirement) || action.requirement === 0) {
        return null;
      }
      return {
        fnSource: `(v) => v % ${action.requirement} === 0`,
        message: customMsg ?? `expected multiple of ${action.requirement}`,
      };
    }
    default:
      return null;
  }
}

function isCustomPipeStep(action: RawValibotItem): boolean {
  if (action.kind === "schema") return true;
  if (action.kind === "validation" && action.type === "check") return true;
  if (action.kind === "transformation" && action.type === "to_number") return true;
  if (
    action.kind === "transformation" &&
    action.type === "transform" &&
    !isIdentityTransform(action.operation)
  ) {
    return true;
  }
  return false;
}

function collectPipeActions(raw: RawValibotItem): RawValibotItem[] {
  if (!raw.pipe || raw.pipe.length <= 1) return [];
  const base = raw.pipe[0];
  const inner = base && base !== raw ? collectPipeActions(base) : [];
  return [...inner, ...raw.pipe.slice(1)];
}

export function extractValibotIR(schema: unknown): CompiledIR {
  const nodes: Array<IRNode | undefined> = [];
  const seen = new Map<object, NodeId>();

  function alloc(node: IRNode): NodeId {
    const id = nodes.length;
    nodes.push(node);
    return id;
  }

  function visit(raw: unknown, path: string): NodeId {
    if (!isRawValibotItem(raw) || raw.kind !== "schema") {
      fail(path, "expected a Valibot v1 schema");
    }
    if (raw.async) fail(path, "async Valibot schemas cannot be compiled AOT");

    const existing = seen.get(raw);
    if (existing !== undefined) return existing;

    if (raw.pipe && raw.pipe.length > 1 && raw.pipe[0] && Object.hasOwn(raw.pipe[0], "fallback")) {
      const afterActions = raw.pipe.slice(1);
      const innerId = visit(raw.pipe[0], path);
      const innerNode = nodes[innerId];
      if (!innerNode) fail(path, "internal error in v.fallback() pipe");
      const wrappedNode = applyTrailingActions(innerNode, afterActions, "fallback", path);
      const id = wrappedNode === innerNode ? innerId : alloc(wrappedNode);
      seen.set(raw, id);
      return id;
    }

    if (Object.hasOwn(raw, "fallback")) {
      const fallbackVal = extractValibotDefaultConst(raw.fallback, `${path}(fallback)`, "v.fallback()");
      const isUndef = fallbackVal.kind === "primitive" && fallbackVal.value === undefined;
      const { fallback: _ignored, ...rest } = raw;
      const innerId = visit(rest, path);
      const id = alloc({
        kind: "catch",
        inner: innerId,
        value: fallbackVal,
        fallbackOnMissing: !isUndef,
        inheritOptionality: isUndef,
      });
      seen.set(raw, id);
      return id;
    }

    if (raw.type === "lazy") {
      if (typeof raw.getter !== "function") fail(path, "malformed v.lazy() schema");
      if (raw.pipe && raw.pipe.length > 1) {
        assertOnlyPassthroughPipeActions(collectPipeActions(raw), "lazy", path);
      }
      const id = nodes.length;
      nodes.push(undefined);
      seen.set(raw, id);
      const target = raw.getter(undefined);
      if (!isRawValibotItem(target) || target.kind !== "schema") {
        fail(path, "v.lazy() getter did not return a Valibot schema");
      }
      const existingTarget = seen.get(target);
      if (existingTarget === undefined) {
        seen.set(target, id);
        nodes[id] = buildNodeWithPipe(target, collectPipeActions(target), path);
        return id;
      }
      const targetNode = nodes[existingTarget];
      if (!targetNode) fail(path, "direct cyclic v.lazy(() => self)");
      nodes[id] = targetNode;
      return id;
    }

    const id = nodes.length;
    nodes.push(undefined);
    seen.set(raw, id);
    nodes[id] = buildNodeWithPipe(raw, collectPipeActions(raw), path);
    return id;
  }

  function applyTrailingActions(
    baseNode: IRNode,
    trailing: ReadonlyArray<RawValibotItem>,
    schemaType: string,
    path: string,
  ): IRNode {
    let cur = baseNode;
    for (let i = 0; i < trailing.length; i++) {
      const action = trailing[i]!;
      if (action.kind === "metadata") continue;
      if (action.kind === "schema") {
        const rest = trailing.slice(i + 1);
        if (rest.length > 0 && !Object.hasOwn(action, "fallback") && action.type !== "lazy") {
          const combined = [...collectPipeActions(action), ...rest];
          const nextNode = buildNodeWithPipe(action, combined, `${path}|>${action.type}`);
          return { kind: "pipe", in: alloc(cur), out: alloc(nextNode) };
        }
        const nextId = visit(action, `${path}|>${action.type}`);
        cur = { kind: "pipe", in: alloc(cur), out: nextId };
        continue;
      }
      if (action.kind === "transformation") {
        if (action.type === "brand" || action.type === "flavor") continue;
        if (action.type === "readonly") {
          cur = { kind: "readonly", inner: alloc(cur) };
          continue;
        }
        if (action.type === "to_number") {
          cur = {
            kind: "pipe",
            in: alloc(cur),
            out: alloc({ kind: "builtin_transform", op: "to_number" }),
          };
          continue;
        }
        if (action.type === "transform") {
          if (isIdentityTransform(action.operation)) continue;
          const fnSource = extractClosedPureFn(action.operation);
          if (!fnSource) {
            fail(path, "v.transform() closure with free variables cannot be compiled AOT");
          }
          cur = {
            kind: "pipe",
            in: alloc(cur),
            out: alloc({ kind: "custom_transform", fnSource }),
          };
          continue;
        }
      }
      if (action.kind === "validation") {
        if (action.type === "check") {
          const fnSource = extractClosedPureFn(action.requirement);
          if (!fnSource) {
            fail(path, "v.check() closure with free variables cannot be compiled AOT");
          }
          const message = typeof action.message === "string" ? action.message : "custom check failed";
          cur = {
            kind: "pipe",
            in: alloc(cur),
            out: alloc({ kind: "custom_check", fnSource, message }),
          };
          continue;
        }
        const scalarPred = buildTrailingScalarValidationFn(action);
        if (scalarPred !== null) {
          cur = {
            kind: "pipe",
            in: alloc(cur),
            out: alloc({ kind: "custom_check", fnSource: scalarPred.fnSource, message: scalarPred.message }),
          };
          continue;
        }
      }
      fail(path, `unsupported Valibot pipe action '${action.type}' on '${schemaType}'`);
    }
    return cur;
  }

  function buildNodeWithPipe(
    raw: RawValibotItem,
    actions: ReadonlyArray<RawValibotItem>,
    path: string,
  ): IRNode {
    if (raw.type === "string") {
      const parseJsonIdx = actions.findIndex(
        (a) => a.kind === "transformation" && a.type === "parse_json",
      );
      if (parseJsonIdx !== -1) {
        const pjAction = actions[parseJsonIdx];
        if (
          pjAction &&
          typeof pjAction.config === "object" &&
          pjAction.config !== null &&
          Reflect.get(pjAction.config, "reviver") !== undefined
        ) {
          fail(path, "v.parseJson({ reviver }) cannot be compiled AOT");
        }
        const beforeActions = actions.slice(0, parseJsonIdx);
        const beforeSplit = beforeActions.findIndex(isCustomPipeStep);
        const beforeStrChecks = extractPipeStringChecks(
          beforeSplit === -1 ? beforeActions : beforeActions.slice(0, beforeSplit),
          path,
        );
        let strNode: IRNode = { kind: "string", coerce: false, checks: beforeStrChecks, lengthUnit: "utf16" };
        if (beforeSplit !== -1) {
          strNode = applyTrailingActions(strNode, beforeActions.slice(beforeSplit), "string", path);
        }
        const strId = alloc(strNode);
        const pjId = alloc({ kind: "builtin_transform", op: "parse_json" });
        const parsedNode: IRNode = { kind: "pipe", in: strId, out: pjId };
        const after = actions.slice(parseJsonIdx + 1);
        if (after.length === 0) return parsedNode;
        const firstAfter = after[0];
        if (firstAfter && firstAfter.kind === "schema") {
          const nextActions = [...collectPipeActions(firstAfter), ...after.slice(1)];
          const nextId = alloc(buildNodeWithPipe(firstAfter, nextActions, `${path}|parseJson`));
          return { kind: "pipe", in: alloc(parsedNode), out: nextId };
        }
        return applyTrailingActions(parsedNode, after, "parse_json", path);
      }
    }

    const splitIdx = actions.findIndex(isCustomPipeStep);
    const baseActions = splitIdx === -1 ? actions : actions.slice(0, splitIdx);
    const trailingActions = splitIdx === -1 ? [] : actions.slice(splitIdx);
    const baseNode = buildBaseNode(raw, baseActions, path);
    if (trailingActions.length === 0) return baseNode;
    return applyTrailingActions(baseNode, trailingActions, raw.type, path);
  }

  function buildBaseNode(
    raw: RawValibotItem,
    actions: ReadonlyArray<RawValibotItem>,
    path: string,
  ): IRNode {
    switch (raw.type) {
      case "string":
        return { kind: "string", coerce: false, checks: extractPipeStringChecks(actions, path), lengthUnit: "utf16" };

      case "custom": {
        const fnSource = extractClosedPureFn(raw.check);
        if (!fnSource) {
          fail(path, "v.custom() closure with free variables cannot be compiled AOT");
        }
        const message = typeof raw.message === "string" ? raw.message : "custom validation failed";
        const baseCustom: IRNode = { kind: "custom_check", fnSource, message };
        return actions.length === 0 ? baseCustom : applyTrailingActions(baseCustom, actions, "custom", path);
      }

      case "number": {
        const { checks, allowInfinity } = extractPipeNumberChecks(actions, path);
        return { kind: "number", coerce: false, checks, allowInfinity };
      }

      case "bigint":
        return { kind: "bigint", coerce: false, checks: extractPipeBigIntChecks(actions, path) };

      case "boolean":
        assertOnlyPassthroughPipeActions(actions, "boolean", path);
        return { kind: "boolean", coerce: false };

      case "date":
        return { kind: "date", coerce: false, checks: extractPipeDateChecks(actions, path) };

      case "null":
        assertOnlyPassthroughPipeActions(actions, "null", path);
        return { kind: "null" };

      case "undefined":
        assertOnlyPassthroughPipeActions(actions, "undefined", path);
        return { kind: "undefined" };

      case "void":
        assertOnlyPassthroughPipeActions(actions, "void", path);
        return { kind: "void" };

      case "nan":
        assertOnlyPassthroughPipeActions(actions, "nan", path);
        return { kind: "nan" };

      case "any":
        assertOnlyPassthroughPipeActions(actions, "any", path);
        return { kind: "any" };

      case "unknown":
        assertOnlyPassthroughPipeActions(actions, "unknown", path);
        return { kind: "unknown" };

      case "never":
        assertOnlyPassthroughPipeActions(actions, "never", path);
        return { kind: "never" };

      case "function":
        assertOnlyPassthroughPipeActions(actions, "function", path);
        return { kind: "function" };

      case "literal":
        assertOnlyPassthroughPipeActions(actions, "literal", path);
        if (!isPrimitiveLiteral(raw.literal)) fail(path, `non-primitive literal '${typeof raw.literal}'`);
        return { kind: "literal", values: [raw.literal] };

      case "picklist":
      case "enum": {
        assertOnlyPassthroughPipeActions(actions, raw.type, path);
        const opts = Array.isArray(raw.options) ? raw.options : [];
        const values: Array<string | number> = [];
        for (const opt of opts) {
          if (typeof opt !== "string" && typeof opt !== "number") {
            fail(path, `non-string/number ${raw.type} option`);
          }
          values.push(opt);
        }
        return { kind: "enum", values };
      }

      case "object":
      case "strict_object":
      case "loose_object":
      case "object_with_rest": {
        assertOnlyPassthroughPipeActions(actions, raw.type, path);
        const entries = raw.entries ?? {};
        const properties: ObjectPropertyIR[] = [];
        for (const [k, propSchema] of Object.entries(entries)) {
          properties.push({ key: k, schema: visit(propSchema, `${path}.${k}`) });
        }
        const mode: ObjectModeIR =
          raw.type === "strict_object"
            ? { kind: "strict" }
            : raw.type === "loose_object"
              ? { kind: "loose" }
              : raw.type === "object_with_rest"
                ? { kind: "catchall", schema: visit(raw.rest, `${path}.*`) }
                : { kind: "strip" };
        return { kind: "object", mode, properties, acceptsArray: true, ownExtraKeys: true };
      }

      case "array":
        return { kind: "array", element: visit(raw.item, `${path}[]`), checks: extractPipeLengthChecks(actions, path) };

      case "tuple":
      case "tuple_with_rest": {
        assertOnlyPassthroughPipeActions(actions, raw.type, path);
        const items = (raw.items ?? []).map((item, i) => visit(item, `${path}[${i}]`));
        const rest = raw.type === "tuple_with_rest" ? visit(raw.rest, `${path}[...]`) : null;
        return { kind: "tuple", items, rest, stripExtra: true };
      }

      case "strict_tuple": {
        assertOnlyPassthroughPipeActions(actions, "strict_tuple", path);
        const items = (raw.items ?? []).map((item, i) => visit(item, `${path}[${i}]`));
        const neverId = alloc({ kind: "never" });
        return { kind: "tuple", items, rest: neverId, stripExtra: true };
      }

      case "record": {
        assertOnlyPassthroughPipeActions(actions, "record", path);
        return {
          kind: "record",
          key: visit(raw.key, `${path}.<key>`),
          value: visit(raw.value, `${path}.<value>`),
          partial: true,
          requiredKeys: null,
          skipProtoKeys: true,
        };
      }

      case "set":
        return {
          kind: "set",
          value: visit(raw.value, `${path}<set>`),
          checks: extractPipeSizeChecks(actions, path),
          checkSizeAfterTransform: true,
        };

      case "map":
        return {
          kind: "map",
          key: visit(raw.key, `${path}<key>`),
          value: visit(raw.value, `${path}<value>`),
          checks: extractPipeSizeChecks(actions, path),
          checkSizeAfterTransform: true,
        };

      case "optional": {
        assertOnlyPassthroughPipeActions(actions, "optional", path);
        const inner = visit(raw.wrapped, path);
        if ("default" in raw && raw.default !== undefined) {
          const defVal = extractValibotDefaultConst(raw.default, `${path}(default)`, "v.optional() default");
          return { kind: "prefault", inner, value: defVal };
        }
        return { kind: "optional", inner, shallow: true };
      }

      case "exact_optional":
        assertOnlyPassthroughPipeActions(actions, "exact_optional", path);
        if ("default" in raw && raw.default !== undefined) {
          fail(path, "v.exactOptional() with default value is not supported AOT");
        }
        return { kind: "optional", inner: visit(raw.wrapped, path), exact: true, shallow: true };

      case "nullable": {
        assertOnlyPassthroughPipeActions(actions, "nullable", path);
        const inner = visit(raw.wrapped, path);
        if ("default" in raw && raw.default !== undefined) {
          const defVal = extractValibotDefaultConst(raw.default, `${path}(default)`, "v.nullable() default");
          if (defVal.kind === "primitive" && defVal.value === null) {
            return { kind: "nullable", inner, shallow: true };
          }
          return {
            kind: "prefault",
            inner,
            value: defVal,
            trigger: "null",
            requiredKey: true,
          };
        }
        return { kind: "nullable", inner, shallow: true };
      }

      case "nullish": {
        assertOnlyPassthroughPipeActions(actions, "nullish", path);
        const inner = visit(raw.wrapped, path);
        if ("default" in raw && raw.default !== undefined) {
          const defVal = extractValibotDefaultConst(raw.default, `${path}(default)`, "v.nullish() default");
          if (defVal.kind === "primitive" && defVal.value === null) {
            return {
              kind: "default",
              inner: alloc({ kind: "nullable", inner, shallow: true }),
              value: { kind: "primitive", value: null },
            };
          }
          return {
            kind: "prefault",
            inner,
            value: defVal,
            trigger: "nullish",
          };
        }
        return { kind: "optional", inner: alloc({ kind: "nullable", inner, shallow: true }), shallow: true };
      }

      case "undefinedable": {
        assertOnlyPassthroughPipeActions(actions, "undefinedable", path);
        const inner = visit(raw.wrapped, path);
        if ("default" in raw && raw.default !== undefined) {
          const defVal = extractValibotDefaultConst(raw.default, `${path}(default)`, "v.undefinedable() default");
          return {
            kind: "prefault",
            inner,
            value: defVal,
            requiredKey: true,
          };
        }
        return { kind: "union", options: [alloc({ kind: "undefined" }), inner], discriminator: null, shallow: true };
      }

      case "non_optional":
        assertOnlyPassthroughPipeActions(actions, "non_optional", path);
        return { kind: "nonoptional", inner: visit(raw.wrapped, path) };

      case "union": {
        assertOnlyPassthroughPipeActions(actions, "union", path);
        const optionIds = (raw.options ?? []).map((opt, i) => visit(opt, `${path}|[${i}]`));
        return { kind: "union", options: optionIds, discriminator: tryBuildDiscriminator(nodes, optionIds), shallow: true };
      }

      case "variant": {
        assertOnlyPassthroughPipeActions(actions, "variant", path);
        if (typeof raw.key !== "string") fail(path, "malformed v.variant() discriminator key");
        const flatOpts: RawValibotItem[] = [];
        collectVariantOptions(raw.options ?? [], raw.key, path, flatOpts);
        const optionIds = flatOpts.map((opt, i) => visit(opt, `${path}|[${i}]`));
        return {
          kind: "union",
          options: optionIds,
          discriminator: tryBuildDiscriminator(nodes, optionIds, raw.key),
          shallow: true,
        };
      }

      case "intersect": {
        assertOnlyPassthroughPipeActions(actions, "intersect", path);
        const opts = raw.options ?? [];
        if (opts.length === 0) fail(path, "empty v.intersect() is not supported");
        let acc = visit(opts[0], `${path}&[0]`);
        for (let i = 1; i < opts.length; i++) {
          const right = visit(opts[i], `${path}&[${i}]`);
          if (i === opts.length - 1) return { kind: "intersection", left: acc, right, preserveStrict: true };
          acc = alloc({ kind: "intersection", left: acc, right, preserveStrict: true });
        }
        const single = nodes[acc];
        if (!single) fail(path, "internal error in v.intersect()");
        return single;
      }

      default:
        fail(path, `unsupported Valibot schema type '${raw.type}'`);
    }
  }

  const rootId = visit(schema, "$");
  return finalizeIR(rootId, nodes);
}
