/**
 * Effect v4 Schema AST compiler.
 *
 * Inspects a live Effect v4 `schema.ast` object (zero runtime dependency on `effect`)
 * and emits a standalone, zero-eval JS validator function returning `v | _fail(_ParseError)`
 * (for `Schema.decodeUnknownEffect`) or returning `v` / throwing `_ParseError`
 * (for `Schema.decodeUnknownSync`), or boolean (for `Schema.is`).
 */

import { AlloyEffectUnsupportedError } from "./ir.js";

interface RawCheck {
  readonly _tag?: string;
  readonly annotations?: {
    readonly representation?: {
      readonly id?: string;
      readonly payload?: Record<string, unknown>;
    };
  };
}

interface RawPropertySignature {
  readonly name: PropertyKey;
  readonly type: RawAst;
}

interface RawAst {
  readonly _tag: string;
  readonly literal?: unknown;
  readonly elements?: ReadonlyArray<RawAst>;
  readonly rest?: ReadonlyArray<RawAst>;
  readonly types?: ReadonlyArray<RawAst>;
  readonly propertySignatures?: ReadonlyArray<RawPropertySignature>;
  readonly indexSignatures?: ReadonlyArray<{ readonly parameter: RawAst; readonly type: RawAst }>;
  readonly checks?: ReadonlyArray<RawCheck>;
  readonly encoding?: unknown;
  readonly context?: { readonly isOptional?: boolean; readonly defaultValue?: unknown };
  readonly thunk?: () => RawAst;
}

export interface CompiledSchemaHelpers {
  readonly failExpr: (pathExpr: string, msgLiteral: string) => string;
  readonly isFailExpr: (varName: string) => string;
  /** True for Schema.is() predicates: validate in-place with zero struct/array clone allocations! */
  readonly validateOnly?: boolean;
}

interface EmitCtx {
  readonly helpers: CompiledSchemaHelpers;
  idCounter: number;
}

function nextVar(ctx: EmitCtx, prefix: string): string {
  return `${prefix}${ctx.idCounter++}`;
}

function failStmt(ctx: EmitCtx, pathExpr: string, msg: string): string {
  return `return ${ctx.helpers.failExpr(pathExpr, JSON.stringify(msg))};`;
}

function emitChecks(ctx: EmitCtx, v: string, pathExpr: string, checks: ReadonlyArray<RawCheck> | undefined): string {
  if (!checks || checks.length === 0) return "";
  let out = "";
  for (const chk of checks) {
    const rep = chk.annotations?.representation;
    const id = rep?.id;
    const p = rep?.payload ?? {};
    switch (id) {
      case "effect/schema/isMinLength":
        out += `if (${v}.length < ${JSON.stringify(p.minLength)}) ${failStmt(ctx, pathExpr, `expected length >= ${p.minLength}`)}\n`;
        break;
      case "effect/schema/isMaxLength":
        out += `if (${v}.length > ${JSON.stringify(p.maxLength)}) ${failStmt(ctx, pathExpr, `expected length <= ${p.maxLength}`)}\n`;
        break;
      case "effect/schema/isLength":
        out += `if (${v}.length !== ${JSON.stringify(p.length)}) ${failStmt(ctx, pathExpr, `expected length ${p.length}`)}\n`;
        break;
      case "effect/schema/isNonEmpty":
        out += `if (${v}.length === 0) ${failStmt(ctx, pathExpr, "expected non-empty")}\n`;
        break;
      case "effect/schema/isPattern": {
        const reg = p.regExp;
        if (!(reg instanceof RegExp)) {
          throw new AlloyEffectUnsupportedError("Effect Schema v4 isPattern check missing RegExp payload");
        }
        out += `if (!/${reg.source}/${reg.flags}.test(${v})) ${failStmt(ctx, pathExpr, "pattern mismatch")}\n`;
        break;
      }
      case "effect/schema/isStartsWith":
        out += `if (!${v}.startsWith(${JSON.stringify(p.startsWith)})) ${failStmt(ctx, pathExpr, "startsWith mismatch")}\n`;
        break;
      case "effect/schema/isEndsWith":
        out += `if (!${v}.endsWith(${JSON.stringify(p.endsWith)})) ${failStmt(ctx, pathExpr, "endsWith mismatch")}\n`;
        break;
      case "effect/schema/isIncludes":
        out += `if (!${v}.includes(${JSON.stringify(p.includes)})) ${failStmt(ctx, pathExpr, "includes mismatch")}\n`;
        break;
      case "effect/schema/isTrimmed":
        out += `if (${v}.trim() !== ${v}) ${failStmt(ctx, pathExpr, "expected trimmed string")}\n`;
        break;
      case "effect/schema/isUUID":
        out += `if (!/^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/.test(${v})) ${failStmt(ctx, pathExpr, "expected UUID")}\n`;
        break;
      case "effect/schema/isInt":
        out += `if (!Number.isSafeInteger(${v})) ${failStmt(ctx, pathExpr, "expected integer")}\n`;
        break;
      case "effect/schema/isFinite":
        out += `if (!Number.isFinite(${v})) ${failStmt(ctx, pathExpr, "expected finite number")}\n`;
        break;
      case "effect/schema/isGreaterThan":
        out += `if (!(${v} > ${JSON.stringify(p.exclusiveMinimum)})) ${failStmt(ctx, pathExpr, `expected > ${p.exclusiveMinimum}`)}\n`;
        break;
      case "effect/schema/isGreaterThanOrEqualTo":
        out += `if (!(${v} >= ${JSON.stringify(p.minimum)})) ${failStmt(ctx, pathExpr, `expected >= ${p.minimum}`)}\n`;
        break;
      case "effect/schema/isLessThan":
        out += `if (!(${v} < ${JSON.stringify(p.exclusiveMaximum)})) ${failStmt(ctx, pathExpr, `expected < ${p.exclusiveMaximum}`)}\n`;
        break;
      case "effect/schema/isLessThanOrEqualTo":
        out += `if (!(${v} <= ${JSON.stringify(p.maximum)})) ${failStmt(ctx, pathExpr, `expected <= ${p.maximum}`)}\n`;
        break;
      case "effect/schema/isBetween": {
        const min = p.minimum;
        const max = p.maximum;
        out += `if (!(${v} >= ${JSON.stringify(min)} && ${v} <= ${JSON.stringify(max)})) ${failStmt(ctx, pathExpr, `expected between ${min} and ${max}`)}\n`;
        break;
      }
      case "effect/schema/isMultipleOf": {
        const div = Number(p.divisor);
        if (!Number.isFinite(div) || div === 0) {
          throw new AlloyEffectUnsupportedError(`Invalid Effect Schema v4 isMultipleOf divisor: ${String(p.divisor)}`);
        }
        const absDiv = Math.abs(div);
        if (Number.isInteger(absDiv)) {
          out += `if (!Number.isInteger(${v}) || ${v} % ${JSON.stringify(absDiv)} !== 0) ${failStmt(ctx, pathExpr, `expected multiple of ${absDiv}`)}\n`;
        } else {
          // Exact BigInt scientific-integer remainder matching Effect v4 Number.remainder
          const sci = absDiv.toExponential();
          const eIdx = sci.indexOf("e");
          const digits = sci.slice(0, eIdx).replace(".", "");
          const dCoeff = BigInt(digits);
          const dExp = Number(sci.slice(eIdx + 1)) - digits.length + 1;
          out += `if (!Number.isFinite(${v}) || (() => { const _s = Number.isInteger(${v}) ? [BigInt(${v}), 0] : (() => { const _e = Math.abs(${v}).toExponential(); const _i = _e.indexOf("e"); const _d = _e.slice(0, _i).replace(".", ""); return [BigInt(_d) * (${v} < 0 ? -1n : 1n), Number(_e.slice(_i + 1)) - _d.length + 1]; })(); const _m = _s[1] < ${dExp} ? _s[1] : ${dExp}; return (_s[0] * 10n ** BigInt(_s[1] - _m)) % (${dCoeff}n * 10n ** BigInt(${dExp} - _m)) !== 0n; })()) ${failStmt(ctx, pathExpr, `expected multiple of ${absDiv}`)}\n`;
        }
        break;
      }
      default:
        throw new AlloyEffectUnsupportedError(`Unsupported Effect Schema v4 check: ${id ?? chk._tag ?? "unknown"}`);
    }
  }
  return out;
}

function isSimpleLiteral(ast: RawAst): boolean {
  return ast._tag === "Literal" && (typeof ast.literal === "string" || typeof ast.literal === "number" || typeof ast.literal === "boolean");
}

/** True if validating `undefined` against `ast` is guaranteed to fail (so `key in obj` is redundant). */
function rejectsUndefined(ast: RawAst): boolean {
  switch (ast._tag) {
    case "String":
    case "Number":
    case "Boolean":
    case "BigInt":
    case "Null":
    case "Arrays":
    case "Objects":
      return true;
    case "Literal":
      return ast.literal !== undefined;
    case "Union":
      return (ast.types?.length ?? 0) > 0 && ast.types!.every(rejectsUndefined);
    default:
      return false;
  }
}

interface ObjectEmitHints {
  readonly skipObjectCheck?: boolean;
  readonly knownDisc?: { readonly key: string; readonly literal: string | number | boolean };
}

function emitNode(ctx: EmitCtx, ast: RawAst, v: string, pathExpr: string, hints?: ObjectEmitHints): string {
  if (ast.encoding) {
    throw new AlloyEffectUnsupportedError(`Unsupported Effect Schema v4 transformation encoding on ${ast._tag}`);
  }

  switch (ast._tag) {
    case "String":
      return `if (typeof ${v} !== "string") ${failStmt(ctx, pathExpr, "expected string")}\n${emitChecks(ctx, v, pathExpr, ast.checks)}`;

    case "Number":
      return `if (typeof ${v} !== "number") ${failStmt(ctx, pathExpr, "expected number")}\n${emitChecks(ctx, v, pathExpr, ast.checks)}`;

    case "Boolean":
      return `if (typeof ${v} !== "boolean") ${failStmt(ctx, pathExpr, "expected boolean")}\n${emitChecks(ctx, v, pathExpr, ast.checks)}`;

    case "BigInt":
      return `if (typeof ${v} !== "bigint") ${failStmt(ctx, pathExpr, "expected bigint")}\n${emitChecks(ctx, v, pathExpr, ast.checks)}`;

    case "Null":
      return `if (${v} !== null) ${failStmt(ctx, pathExpr, "expected null")}\n`;

    case "Undefined":
      return `if (${v} !== undefined) ${failStmt(ctx, pathExpr, "expected undefined")}\n`;

    case "Void":
      return `if (${v} !== undefined) ${failStmt(ctx, pathExpr, "expected void")}\n`;

    case "Unknown":
    case "Any":
      return emitChecks(ctx, v, pathExpr, ast.checks);

    case "Literal": {
      const lit = ast.literal;
      if (typeof lit === "string" || typeof lit === "number" || typeof lit === "boolean") {
        return `if (${v} !== ${JSON.stringify(lit)}) ${failStmt(ctx, pathExpr, `expected ${JSON.stringify(lit)}`)}\n`;
      }
      throw new AlloyEffectUnsupportedError(`Unsupported Effect Schema v4 Literal value: ${typeof lit}`);
    }

    case "Arrays": {
      const elems = ast.elements ?? [];
      const rest = ast.rest ?? [];
      if (elems.length === 0 && rest.length === 1) {
        const elemAst = rest[0]!;
        const idx = nextVar(ctx, "_i");
        const item = nextVar(ctx, "_el");
        const elemPath = `${pathExpr} + "[" + ${idx} + "]"`;
        const elemBody = emitNode(ctx, elemAst, item, elemPath);
        // Only allocate an output array when the element validator rebuilds/strips values (e.g. Objects/Arrays/Union).
        const elemRewritesItem = elemBody.includes(`${item} = `);
        if (elemRewritesItem) {
          const outArr = nextVar(ctx, "_arr");
          return (
            `if (!Array.isArray(${v})) ${failStmt(ctx, pathExpr, "expected array")}\n` +
            emitChecks(ctx, v, pathExpr, ast.checks) +
            `const ${outArr} = new Array(${v}.length);\n` +
            `for (let ${idx} = 0; ${idx} < ${v}.length; ${idx}++) {\n` +
            `  let ${item} = ${v}[${idx}];\n` +
            elemBody +
            `  ${outArr}[${idx}] = ${item};\n` +
            `}\n` +
            `${v} = ${outArr};\n`
          );
        }
        return (
          `if (!Array.isArray(${v})) ${failStmt(ctx, pathExpr, "expected array")}\n` +
          emitChecks(ctx, v, pathExpr, ast.checks) +
          `for (let ${idx} = 0; ${idx} < ${v}.length; ${idx}++) {\n` +
          `  let ${item} = ${v}[${idx}];\n` +
          elemBody +
          `}\n`
        );
      }
      // Fixed-length tuple
      if (rest.length === 0) {
        let code = `if (!Array.isArray(${v}) || ${v}.length !== ${elems.length}) ${failStmt(ctx, pathExpr, `expected tuple of length ${elems.length}`)}\n`;
        for (let i = 0; i < elems.length; i++) {
          const item = nextVar(ctx, "_t");
          code += `let ${item} = ${v}[${i}];\n`;
          code += emitNode(ctx, elems[i]!, item, `${pathExpr} + "[${i}]"`);
        }
        return code;
      }
      throw new AlloyEffectUnsupportedError("Unsupported Effect Schema v4 mixed tuple+rest Arrays AST");
    }

    case "Objects": {
      const props = ast.propertySignatures ?? [];
      const idxSigs = ast.indexSignatures ?? [];
      if (idxSigs.length > 0) {
        throw new AlloyEffectUnsupportedError("Effect Schema v4 indexSignatures not yet supported in vertical slice");
      }
      let code = hints?.skipObjectCheck
        ? ""
        : `if (typeof ${v} !== "object" || ${v} === null || Array.isArray(${v})) ${failStmt(ctx, pathExpr, "expected object")}\n`;

      const hasOptional = props.some((p) => Boolean(p.type.context?.isOptional));
      if (!hasOptional) {
        // Fast path: validate all fields BEFORE allocating a single monomorphic object literal!
        const fields: string[] = [];
        for (const prop of props) {
          if (typeof prop.name !== "string") {
            throw new AlloyEffectUnsupportedError("Symbol property keys not supported");
          }
          const keyLit = JSON.stringify(prop.name);
          // V8/JSC/SM JIT rule: NEVER emit computed `["a"]: v` unless key === "__proto__" —
          // computed keys bypass V8's ObjectBoilerplateDescription and are 4.5x slower!
          const objKey = prop.name === "__proto__" ? '["__proto__"]' : /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(prop.name) ? prop.name : keyLit;
          if (hints?.knownDisc && hints.knownDisc.key === prop.name && (prop.type.checks?.length ?? 0) === 0) {
            fields.push(`${objKey}: ${JSON.stringify(hints.knownDisc.literal)}`);
            continue;
          }
          const propVar = nextVar(ctx, "_p");
          const propPath = `${pathExpr} + "." + ${keyLit}`;
          if (!rejectsUndefined(prop.type) || prop.name in Object.prototype) {
            code += `if (!Object.prototype.hasOwnProperty.call(${v}, ${keyLit})) ${failStmt(ctx, propPath, "missing required property")}\n`;
          }
          code += `let ${propVar} = ${v}[${keyLit}];\n`;
          code += emitNode(ctx, prop.type, propVar, propPath);
          fields.push(`${objKey}: ${propVar}`);
        }
        // In Schema.is() mode with no object-level refinement checks, skip rebuilding the object literal
        // (eliminates 100% of struct & enclosing Schema.Array clones -> zero-allocation type guards!).
        if (!ctx.helpers.validateOnly || (ast.checks?.length ?? 0) > 0) {
          code += `${v} = { ${fields.join(", ")} };\n`;
        }
        code += emitChecks(ctx, v, pathExpr, ast.checks);
        return code;
      }

      const outVar = nextVar(ctx, "_o");
      code += `const ${outVar} = {};\n`;
      for (const prop of props) {
        if (typeof prop.name !== "string") {
          throw new AlloyEffectUnsupportedError("Symbol property keys not supported");
        }
        const keyLit = JSON.stringify(prop.name);
        const isOpt = Boolean(prop.type.context?.isOptional);
        const propVar = nextVar(ctx, "_p");
        const propPath = `${pathExpr} + "." + ${keyLit}`;
        const propCheck = emitNode(ctx, prop.type, propVar, propPath);
        const assignOut =
          prop.name === "__proto__"
            ? `Object.defineProperty(${outVar}, "__proto__", { value: ${propVar}, enumerable: true, writable: true, configurable: true });`
            : `${outVar}[${keyLit}] = ${propVar};`;
        if (isOpt) {
          // Audit #12/13 R12-18/R12-19:
          // - Use own-property check so inherited Object.prototype keys (e.g. `toString`) are never copied.
          // - Run `propCheck` unconditionally when own key is present: `Schema.optional(T)` has `Union(T, Undefined)`
          //   so `{ k: undefined }` passes, while `Schema.optionalKey(T)` has `T` so `{ k: undefined }` is rejected!
          // - Use `Object.defineProperty` for `"__proto__"` to prevent prototype pollution.
          code += `if (Object.prototype.hasOwnProperty.call(${v}, ${keyLit})) {\n`;
          code += `  let ${propVar} = ${v}[${keyLit}];\n`;
          code += propCheck;
          code += `  ${assignOut}\n`;
          code += `}\n`;
        } else {
          if (!rejectsUndefined(prop.type) || prop.name in Object.prototype) {
            code += `if (!Object.prototype.hasOwnProperty.call(${v}, ${keyLit})) ${failStmt(ctx, propPath, "missing required property")}\n`;
          }
          code += `let ${propVar} = ${v}[${keyLit}];\n`;
          code += propCheck;
          code += `${assignOut}\n`;
        }
      }
      code += `${v} = ${outVar};\n`;
      code += emitChecks(ctx, v, pathExpr, ast.checks);
      return code;
    }

    case "Union": {
      const types = ast.types ?? [];
      if (types.length === 0) {
        return failStmt(ctx, pathExpr, "never");
      }
      // Fast path: union of pure literals (e.g. Schema.Literals(["admin", "user"]))
      if (types.every(isSimpleLiteral)) {
        const cond = types.map((t) => `${v} !== ${JSON.stringify(t.literal)}`).join(" && ");
        return `if (${cond}) ${failStmt(ctx, pathExpr, "expected one of literals")}\n`;
      }
      // Discriminated union fast path (shared literal field like `_tag` or `type`)
      if (types.every((t) => t._tag === "Objects" && (t.indexSignatures?.length ?? 0) === 0)) {
        const firstProps = types[0]!.propertySignatures ?? [];
        for (const cand of firstProps) {
          if (typeof cand.name !== "string" || !isSimpleLiteral(cand.type)) continue;
          const discKey = cand.name;
          const seen = new Set<unknown>();
          let validDisc = true;
          for (const branch of types) {
            const matched = branch.propertySignatures?.find((p) => p.name === discKey);
            if (!matched || !isSimpleLiteral(matched.type) || seen.has(matched.type.literal)) {
              validDisc = false;
              break;
            }
            seen.add(matched.type.literal);
          }
          if (validDisc) {
            const keyLit = JSON.stringify(discKey);
            let code = `if (typeof ${v} !== "object" || ${v} === null || Array.isArray(${v})) ${failStmt(ctx, pathExpr, "expected object")}\n`;
            code += `switch (${v}[${keyLit}]) {\n`;
            for (const branch of types) {
              const litVal = branch.propertySignatures!.find((p) => p.name === discKey)!.type.literal as string | number | boolean;
              code += `  case ${JSON.stringify(litVal)}: {\n`;
              code += emitNode(ctx, branch, v, pathExpr, { skipObjectCheck: true, knownDisc: { key: discKey, literal: litVal } });
              code += `    break;\n  }\n`;
            }
            code += `  default: ${failStmt(ctx, `${pathExpr} + "." + ${keyLit}`, "unexpected discriminator")}\n`;
            code += `}\n`;
            return code;
          }
        }
      }
      // General union: try each branch in an isolated IIFE
      const okVar = nextVar(ctx, "_uok");
      const resVar = nextVar(ctx, "_ur");
      let code = `let ${okVar} = false, ${resVar};\n`;
      for (const branch of types) {
        const bv = nextVar(ctx, "_bv");
        const bCode = emitNode(ctx, branch, bv, pathExpr);
        code += `if (!${okVar}) { const _t = ((${bv}) => { ${bCode} return ${bv}; })(${v}); if (!${ctx.helpers.isFailExpr("_t")}) { ${okVar} = true; ${resVar} = _t; } }\n`;
      }
      code += `if (!${okVar}) ${failStmt(ctx, pathExpr, "union mismatch")}\n`;
      code += `${v} = ${resVar};\n`;
      return code;
    }

    default:
      throw new AlloyEffectUnsupportedError(`Unsupported Effect Schema v4 AST node: ${ast._tag}`);
  }
}

/**
 * Compile a live Effect v4 Schema object into a standalone JS arrow function
 * `(raw) => decoded | _Fail(_ParseError)` (or throwing on failure if configured).
 */
export function compileEffectV4Schema(
  schema: unknown,
  helpers: CompiledSchemaHelpers,
): string {
  if ((typeof schema !== "object" && typeof schema !== "function") || schema === null || !("ast" in schema)) {
    throw new AlloyEffectUnsupportedError("Value is not an Effect Schema (missing .ast)");
  }
  const ast = (schema as { ast: RawAst }).ast;
  if (!ast || typeof ast._tag !== "string") {
    throw new AlloyEffectUnsupportedError("Invalid Effect Schema .ast");
  }
  const ctx: EmitCtx = { helpers, idCounter: 0 };
  const body = emitNode(ctx, ast, "_v", '"$"');
  return `((_v) => {\n${body}return _v;\n})`;
}
