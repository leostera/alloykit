/**
 * Pure IR & static emitters for @alloykit/ts (default general-purpose TypeScript optimizer).
 * Zero dependency on TypeScript, esbuild, or any runtime library.
 */

import { GENERIC_ES_ANY, type TargetProfile } from "@alloykit/core";

export class AlloyTsUnsupportedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AlloyTsUnsupportedError";
  }
}

export type PipelineStage =
  | { readonly kind: "map"; readonly param: string; readonly bodyExpr: string; readonly prelude?: ReadonlyArray<string> }
  | { readonly kind: "filter"; readonly param: string; readonly bodyExpr: string; readonly prelude?: ReadonlyArray<string> }
  | { readonly kind: "flatMap"; readonly param: string; readonly bodyExpr: string; readonly prelude?: ReadonlyArray<string> };

export type PipelineTerminal =
  | { readonly kind: "collect" }
  | {
      readonly kind: "reduce";
      readonly accParam: string;
      readonly itemParam: string;
      readonly bodyExpr: string;
      readonly initExpr: string;
    }
  | { readonly kind: "some"; readonly param: string; readonly bodyExpr: string; readonly prelude?: ReadonlyArray<string> }
  | { readonly kind: "every"; readonly param: string; readonly bodyExpr: string; readonly prelude?: ReadonlyArray<string> }
  | { readonly kind: "find"; readonly param: string; readonly bodyExpr: string; readonly prelude?: ReadonlyArray<string> }
  | { readonly kind: "findIndex"; readonly param: string; readonly bodyExpr: string; readonly prelude?: ReadonlyArray<string> }
  | { readonly kind: "join"; readonly sepExpr: string }
  | { readonly kind: "count" }
  | { readonly kind: "first" }
  | { readonly kind: "take"; readonly limit: number }
  | { readonly kind: "mathExtreme"; readonly op: "max" | "min" }
  | { readonly kind: "toSet" }
  | {
      readonly kind: "toMap";
      readonly keyExpr?: string;
      readonly valExpr?: string;
    }
  | {
      readonly kind: "toObject";
      readonly keyExpr?: string;
      readonly valExpr?: string;
    };

export interface ArrayPipelineIR {
  readonly receiverExpr: string;
  readonly receiverIsKnownArray: boolean;
  readonly originalExpr: string;
  readonly stages: ReadonlyArray<PipelineStage>;
  readonly terminal: PipelineTerminal;
}

/**
 * Emit a single fused, zero-intermediate-allocation loop for a pure array/container
 * pipeline (`.map/.filter/.flatMap` -> collect/reduce/some/every/find/findIndex/join/Set/Map/Object.fromEntries).
 *
 * Soundness invariants:
 *   1. Non-Array receivers (e.g. Effect Chunk, Option, RxJS) hit the `!Array.isArray`
 *      guard and execute the original expression untouched.
 *   2. Sparse-array holes are skipped via the zero-cost dense fast-path check
 *      `if (v === undefined && !(i in arr)) continue;` for hole-skipping operations.
 *   3. `findIndex` after `.filter`/`.flatMap` tracks a dedicated post-stage counter
 *      `__ak_k` rather than the pre-filter index `__ak_i`.
 *   4. `new Map(xs.map(x => [k, v]))` and `Object.fromEntries(xs.map(x => [k, v]))`
 *      scalarize the `[k, v]` pair completely (zero intermediate array AND zero N tuple allocations!).
 */
export function emitFusedPipeline(ir: ArrayPipelineIR, id: number, _target: TargetProfile = GENERIC_ES_ANY): string {
  // Audit #9 A9-6: Always emit exact ECMA-262 HasProperty (idx in arr) — preserves
  // inherited sparse-array indices AND cannot crash when Object is shadowed in scope!
  const hasIdx = (arr: string, idx: string): string => `(${idx} in ${arr})`;
  const arrVar = `__ak_a${id}`;
  const idxVar = `__ak_i${id}`;
  const lenVar = `__ak_n${id}`;
  const valVar = `__ak_v${id}`;
  const outVar = `__ak_o${id}`;
  const cntVar = `__ak_k${id}`;
  const firstVar = `__ak_f${id}`;

  // Does the pipeline preserve sparse holes (pure map-only collect)?
  // Pure filter/flatMap/reduce/some/every/find/findIndex/Set/Map/Object skip holes per ECMAScript spec.
  const hasFilterOrFlatMap = ir.stages.some((s) => s.kind === "filter" || s.kind === "flatMap");
  const isMapOnlyCollect = ir.terminal.kind === "collect" && !hasFilterOrFlatMap;

  // Build nested stage body recursively so flatMap naturally nests a tight inner loop!
  function buildStageBody(stageIdx: number, curVar: string, emitLeaf: (v: string) => string[]): string[] {
    if (stageIdx >= ir.stages.length) {
      return emitLeaf(curVar);
    }
    const st = ir.stages[stageIdx]!;
    const blPrefix = `__ak_bl${id}_${stageIdx}_`;
    const subst = (s: string) => s.replaceAll(st.param, curVar).replaceAll("__AK_BL__", blPrefix);
    const pre = (st.prelude ?? []).map(subst);
    if (st.kind === "filter") {
      const cond = subst(st.bodyExpr);
      return [
        ...pre,
        `if (${cond}) {`,
        ...buildStageBody(stageIdx + 1, curVar, emitLeaf),
        `}`,
      ];
    }
    if (st.kind === "map") {
      const nextVar = `__ak_s${id}_${stageIdx}`;
      const mapped = subst(st.bodyExpr);
      return [
        ...pre,
        `const ${nextVar} = ${mapped};`,
        ...buildStageBody(stageIdx + 1, nextVar, emitLeaf),
      ];
    }
    // flatMap: iterate returned array (or single non-array item, matching Array.prototype.flatMap!)
    const subVar = `__ak_sub${id}_${stageIdx}`;
    const subIdx = `__ak_si${id}_${stageIdx}`;
    const subLen = `__ak_sn${id}_${stageIdx}`;
    const subEl = `__ak_se${id}_${stageIdx}`;
    const expr = subst(st.bodyExpr);
    return [
      ...pre,
      `const ${subVar} = ${expr};`,
      `if (Array.isArray(${subVar})) {`,
      `const ${subLen} = ${subVar}.length;`,
      `for (let ${subIdx} = 0; ${subIdx} < ${subLen}; ${subIdx}++) {`,
      `const ${subEl} = ${subVar}[${subIdx}];`,
      `if (${subEl} === undefined && !${hasIdx(subVar, subIdx)}) continue;`,
      ...buildStageBody(stageIdx + 1, subEl, emitLeaf),
      `}`,
      `} else {`,
      ...buildStageBody(stageIdx + 1, subVar, emitLeaf),
      `}`,
    ];
  }

  const prologue: string[] = [`const ${lenVar} = ${arrVar}.length;`];
  const epilogue: string[] = [];
  let leafEmitter: (v: string) => string[];

  switch (ir.terminal.kind) {
    case "collect":
      if (isMapOnlyCollect) {
        prologue.push(`const ${outVar} = new Array(${lenVar});`);
        leafEmitter = (v) => [`${outVar}[${idxVar}] = ${v};`];
      } else {
        prologue.push(`const ${outVar} = [];`);
        leafEmitter = (v) => [`${outVar}.push(${v});`];
      }
      epilogue.push(`return ${outVar};`);
      break;

    case "reduce": {
      const t = ir.terminal;
      prologue.push(`let ${outVar} = ${t.initExpr};`);
      leafEmitter = (v) => {
        const step = t.bodyExpr.replaceAll(t.accParam, outVar).replaceAll(t.itemParam, v);
        return [`${outVar} = ${step};`];
      };
      epilogue.push(`return ${outVar};`);
      break;
    }

    case "some": {
      const t = ir.terminal;
      const blPrefix = `__ak_blt${id}_`;
      leafEmitter = (v) => {
        const subst = (s: string) => s.replaceAll(t.param, v).replaceAll("__AK_BL__", blPrefix);
        const pre = (t.prelude ?? []).map(subst);
        const cond = subst(t.bodyExpr);
        return [...pre, `if (${cond}) return true;`];
      };
      epilogue.push(`return false;`);
      break;
    }

    case "every": {
      const t = ir.terminal;
      const blPrefix = `__ak_blt${id}_`;
      leafEmitter = (v) => {
        const subst = (s: string) => s.replaceAll(t.param, v).replaceAll("__AK_BL__", blPrefix);
        const pre = (t.prelude ?? []).map(subst);
        const cond = subst(t.bodyExpr);
        return [...pre, `if (!(${cond})) return false;`];
      };
      epilogue.push(`return true;`);
      break;
    }

    case "find": {
      const t = ir.terminal;
      const blPrefix = `__ak_blt${id}_`;
      leafEmitter = (v) => {
        const subst = (s: string) => s.replaceAll(t.param, v).replaceAll("__AK_BL__", blPrefix);
        const pre = (t.prelude ?? []).map(subst);
        const cond = subst(t.bodyExpr);
        return [...pre, `if (${cond}) return ${v};`];
      };
      epilogue.push(`return undefined;`);
      break;
    }

    case "findIndex": {
      const t = ir.terminal;
      const blPrefix = `__ak_blt${id}_`;
      prologue.push(`let ${cntVar} = 0;`);
      leafEmitter = (v) => {
        const subst = (s: string) => s.replaceAll(t.param, v).replaceAll("__AK_BL__", blPrefix);
        const pre = (t.prelude ?? []).map(subst);
        const cond = subst(t.bodyExpr);
        return [...pre, `if (${cond}) return ${cntVar};`, `${cntVar}++;`];
      };
      epilogue.push(`return -1;`);
      break;
    }

    case "join": {
      const sepVar = `__ak_sep${id}`;
      const sepTrim = ir.terminal.sepExpr.trim();
      const isStrLit = (sepTrim.startsWith('"') && sepTrim.endsWith('"')) || (sepTrim.startsWith("'") && sepTrim.endsWith("'"));
      if (isStrLit) {
        prologue.push(`const ${sepVar} = ${sepTrim};`);
      } else if (sepTrim === "undefined") {
        prologue.push(`const ${sepVar} = ",";`);
      } else {
        const sepRaw = `__ak_sr${id}`;
        prologue.push(`const ${sepRaw} = ${ir.terminal.sepExpr};`);
        prologue.push(`const ${sepVar} = ${sepRaw} === undefined ? "," : String(${sepRaw});`);
      }
      prologue.push(`let ${outVar} = "";`);
      prologue.push(`let ${firstVar} = true;`);
      leafEmitter = (v) => [
        `if (${firstVar}) { ${firstVar} = false; } else { ${outVar} += ${sepVar}; }`,
        `if (${v} !== null && ${v} !== undefined) ${outVar} += ${v};`,
      ];
      epilogue.push(`return ${outVar};`);
      break;
    }

    case "count":
      prologue.push(`let ${outVar} = 0;`);
      leafEmitter = () => [`${outVar}++;`];
      epilogue.push(`return ${outVar};`);
      break;

    case "first":
      leafEmitter = (v) => [`return ${v};`];
      epilogue.push(`return undefined;`);
      break;

    case "take": {
      const lim = ir.terminal.limit;
      if (lim === 0) {
        // Still validate Array.isArray via wrapper, then immediately return []
        prologue.push(`return [];`);
        leafEmitter = () => [];
      } else {
        prologue.push(`const ${outVar} = [];`);
        leafEmitter = (v) => [`${outVar}.push(${v}); if (${outVar}.length >= ${lim}) return ${outVar};`];
        epilogue.push(`return ${outVar};`);
      }
      break;
    }

    case "mathExtreme": {
      const isMax = ir.terminal.op === "max";
      const numVar = `__ak_num${id}`;
      prologue.push(`let ${outVar} = ${isMax ? "-Infinity" : "Infinity"};`);
      const cmp = isMax
        ? `${numVar} > ${outVar} || (${numVar} === 0 && ${outVar} === 0 && Object.is(${numVar}, 0))`
        : `${numVar} < ${outVar} || (${numVar} === 0 && ${outVar} === 0 && Object.is(${numVar}, -0))`;
      leafEmitter = (v) => [
        `const ${numVar} = +${v};`,
        `if (Number.isNaN(${numVar})) return NaN;`,
        `if (${cmp}) ${outVar} = ${numVar};`,
      ];
      epilogue.push(`return ${outVar};`);
      break;
    }

    case "toSet":
      prologue.push(`const ${outVar} = new Set();`);
      leafEmitter = (v) => [`${outVar}.add(${v});`];
      epilogue.push(`return ${outVar};`);
      break;

    case "toMap": {
      const t = ir.terminal;
      prologue.push(`const ${outVar} = new Map();`);
      if (t.keyExpr !== undefined && t.valExpr !== undefined) {
        leafEmitter = (v) => [
          `${outVar}.set(${t.keyExpr!.replaceAll("__AK_PAIR_ITEM__", v)}, ${t.valExpr!.replaceAll("__AK_PAIR_ITEM__", v)});`,
        ];
      } else {
        leafEmitter = (v) => [`${outVar}.set(${v}[0], ${v}[1]);`];
      }
      epilogue.push(`return ${outVar};`);
      break;
    }

    case "toObject": {
      const t = ir.terminal;
      const pk = `__ak_ok${id}`;
      const pv = `__ak_ov${id}`;
      prologue.push(`const ${outVar} = {};`);
      if (t.keyExpr !== undefined && t.valExpr !== undefined) {
        leafEmitter = (v) => [
          `const ${pk} = ${t.keyExpr!.replaceAll("__AK_PAIR_ITEM__", v)}, ${pv} = ${t.valExpr!.replaceAll("__AK_PAIR_ITEM__", v)};`,
          `if (${pk} === "__proto__") Object.defineProperty(${outVar}, "__proto__", { value: ${pv}, enumerable: true, writable: true, configurable: true }); else ${outVar}[${pk}] = ${pv};`,
        ];
      } else {
        leafEmitter = (v) => [
          `const ${pk} = ${v}[0], ${pv} = ${v}[1];`,
          `if (${pk} === "__proto__") Object.defineProperty(${outVar}, "__proto__", { value: ${pv}, enumerable: true, writable: true, configurable: true }); else ${outVar}[${pk}] = ${pv};`,
        ];
      }
      epilogue.push(`return ${outVar};`);
      break;
    }
  }

  const innerLoop = buildStageBody(0, valVar, leafEmitter);
  const lines: string[] = [
    ...prologue,
    `for (let ${idxVar} = 0; ${idxVar} < ${lenVar}; ${idxVar}++) {`,
    `const ${valVar} = ${arrVar}[${idxVar}];`,
    ...(ir.terminal.kind === "join" && !hasFilterOrFlatMap
      ? [`if (${valVar} === undefined && !${hasIdx(arrVar, idxVar)}) { if (${firstVar}) { ${firstVar} = false; } else { ${outVar} += __ak_sep${id}; } continue; }`]
      : ir.terminal.kind === "mathExtreme" && !hasFilterOrFlatMap
        ? [`if (${valVar} === undefined && !${hasIdx(arrVar, idxVar)}) return NaN;`]
        : (ir.terminal.kind === "find" || ir.terminal.kind === "findIndex") && !hasFilterOrFlatMap
          ? [`if (${valVar} === undefined && !${hasIdx(arrVar, idxVar)}) { ${leafEmitter("undefined").join(" ")} continue; }`]
          : [`if (${valVar} === undefined && !${hasIdx(arrVar, idxVar)}) continue;`]),
    ...innerLoop,
    `}`,
    ...epilogue,
  ];

  const fastBody = lines.join(" ");
  if (ir.receiverIsKnownArray) {
    return `(((${arrVar}) => { ${fastBody} })(${ir.receiverExpr}))`;
  }
  const fallbackExpr = ir.originalExpr.replace("__AK_RECV__", arrVar);
  return `(((${arrVar}) => { if (!Array.isArray(${arrVar})) return ${fallbackExpr}; ${fastBody} })(${ir.receiverExpr}))`;
}

/**
 * Emit a zero-allocation unrolled equality check for small static literal membership tests:
 * `["GET", "POST", "PUT"].includes(x)` or `new Set(["a", "b"]).has(x)`
 * -> `((__ak_m) => __ak_m === "GET" || __ak_m === "POST" || __ak_m === "PUT")(x)`
 * (or directly `x === "GET" || x === "POST"` when `x` is a simple identifier!).
 */
export function emitStaticIncludesUnroll(
  literalExprs: ReadonlyArray<string>,
  targetExpr: string,
  targetIsSimpleIdent: boolean,
  id: number,
): string {
  if (literalExprs.length === 0) {
    return targetIsSimpleIdent ? "false" : `((${targetExpr}), false)`;
  }
  const v = targetIsSimpleIdent ? targetExpr : `__ak_m${id}`;
  const checks = literalExprs.map((lit) => (lit === "NaN" ? `Number.isNaN(${v})` : `${v} === ${lit}`));
  const cond = checks.join(" || ");
  return targetIsSimpleIdent ? `(${cond})` : `(((${v}) => ${cond})(${targetExpr}))`;
}

/**
 * Serialize a pure JS value produced by build-time `comptime(() => ...)` evaluation
 * or constant folding into a zero-`eval` static JS literal expression.
 */
/**
 * Emit a zero-allocation unrolled lookup for small static primitive-valued
 * `new Map([[k1, v1], [k2, v2]]).get(key)` (last key wins, SameValueZero for NaN).
 */
export function emitStaticMapGetUnroll(
  entries: ReadonlyArray<readonly [string, string]>,
  keyExpr: string,
  keyIsSimpleIdent: boolean,
  id: number,
): string {
  // Deduplicate keeping LAST entry per key (matches JS Map constructor semantics!)
  const dedup = new Map<string, string>();
  for (const [k, v] of entries) dedup.set(k, v);
  if (dedup.size === 0) {
    return keyIsSimpleIdent ? "undefined" : `((${keyExpr}), undefined)`;
  }
  const kv = keyIsSimpleIdent ? keyExpr : `__ak_k${id}`;
  let expr = "undefined";
  const pairs = [...dedup.entries()].reverse();
  for (const [kLit, vLit] of pairs) {
    const cmp = kLit === "NaN" ? `Number.isNaN(${kv})` : `${kv} === ${kLit}`;
    expr = `${cmp} ? ${vLit} : ${expr}`;
  }
  return keyIsSimpleIdent ? `(${expr})` : `(((${kv}) => (${expr}))(${keyExpr}))`;
}

/**
 * Emit an unrolled fast-path for small (<= 8 entries) primitive-valued inline object
 * lookups `({ a: 1, b: 2 })[k]`, falling back to hoisted `tblVar[k]` on miss so
 * prototype keys (`toString`), Symbols, and numeric key coercion remain 100% spec-exact!
 */
export function emitStaticObjLookupFastPath(
  entries: ReadonlyArray<readonly [string, string]>,
  tblVar: string,
  keyExpr: string,
  keyIsSimpleIdent: boolean,
  id: number,
): string {
  const kv = keyIsSimpleIdent ? keyExpr : `__ak_ok${id}`;
  let expr = `${tblVar}[${kv}]`;
  for (let i = entries.length - 1; i >= 0; i--) {
    const [kLit, vLit] = entries[i]!;
    expr = `${kv} === ${kLit} ? ${vLit} : ${expr}`;
  }
  return keyIsSimpleIdent ? `(${expr})` : `(((${kv}) => (${expr}))(${keyExpr}))`;
}

export interface ObjectEntriesFusionIR {
  readonly objExpr: string;
  readonly originalExpr: string;
  readonly stages: ReadonlyArray<
    | { readonly kind: "filter"; readonly keyParam: string; readonly valParam: string; readonly bodyExpr: string }
    | { readonly kind: "map"; readonly keyParam: string; readonly valParam: string; readonly bodyExpr: string }
  >;
  readonly terminal:
    | { readonly kind: "collect" }
    | { readonly kind: "toObject"; readonly keyExpr?: string; readonly valExpr?: string }
    | { readonly kind: "toMap"; readonly keyExpr?: string; readonly valExpr?: string }
    | { readonly kind: "count" };
}

/**
 * Emit a zero-tuple-allocation `for..in` loop for fused `Object.entries(obj).filter(([k, v]) => ...)`
 * and `Object.fromEntries(Object.entries(obj).filter(([k, v]) => ...))`.
 *
 * Soundness guard: falls back to native `Object.entries(obj)` if `obj` is null/undefined,
 * non-object (e.g. string), or an Array, and checks `Object.prototype.hasOwnProperty.call(obj, k)`!
 */
export function emitFusedObjectEntries(ir: ObjectEntriesFusionIR, id: number): string {
  const objVar = `__ak_eo${id}`;
  const keyVar = `__ak_ek${id}`;
  const valVar = `__ak_ev${id}`;
  const outVar = `__ak_er${id}`;
  const hasOwn = "Object.prototype.hasOwnProperty";

  const bodyLines: string[] = [];
  let curExpr = `[${keyVar}, ${valVar}]`;
  let isTupleDirect = true;

  for (let s = 0; s < ir.stages.length; s++) {
    const st = ir.stages[s]!;
    if (st.kind === "filter") {
      const cond = st.bodyExpr.replaceAll(st.keyParam, keyVar).replaceAll(st.valParam, valVar);
      bodyLines.push(`if (!(${cond})) continue;`);
    } else {
      const nv = `__ak_es${id}_${s}`;
      const mapped = st.bodyExpr.replaceAll(st.keyParam, keyVar).replaceAll(st.valParam, valVar);
      bodyLines.push(`const ${nv} = ${mapped};`);
      curExpr = nv;
      isTupleDirect = false;
    }
  }

  let prologue = "";
  let leaf = "";
  let epilogue = `return ${outVar};`;

  switch (ir.terminal.kind) {
    case "collect":
      prologue = `const ${outVar} = [];`;
      leaf = `${outVar}.push(${curExpr});`;
      break;
    case "count":
      prologue = `let ${outVar} = 0;`;
      leaf = `${outVar}++;`;
      break;
    case "toObject": {
      const pk = `__ak_eok${id}`;
      const pv = `__ak_eov${id}`;
      prologue = `const ${outVar} = {};`;
      const setProp = `if (${pk} === "__proto__") Object.defineProperty(${outVar}, "__proto__", { value: ${pv}, enumerable: true, writable: true, configurable: true }); else ${outVar}[${pk}] = ${pv};`;
      if (ir.terminal.keyExpr !== undefined && ir.terminal.valExpr !== undefined) {
        const ke = ir.terminal.keyExpr.replaceAll("__AK_EK__", keyVar).replaceAll("__AK_EV__", valVar);
        const ve = ir.terminal.valExpr.replaceAll("__AK_EK__", keyVar).replaceAll("__AK_EV__", valVar);
        leaf = `const ${pk} = ${ke}, ${pv} = ${ve}; ${setProp}`;
      } else if (isTupleDirect) {
        leaf = `const ${pk} = ${keyVar}, ${pv} = ${valVar}; ${setProp}`;
      } else {
        leaf = `const ${pk} = ${curExpr}[0], ${pv} = ${curExpr}[1]; ${setProp}`;
      }
      break;
    }
    case "toMap":
      prologue = `const ${outVar} = new Map();`;
      if (ir.terminal.keyExpr !== undefined && ir.terminal.valExpr !== undefined) {
        const ke = ir.terminal.keyExpr.replaceAll("__AK_EK__", keyVar).replaceAll("__AK_EV__", valVar);
        const ve = ir.terminal.valExpr.replaceAll("__AK_EK__", keyVar).replaceAll("__AK_EV__", valVar);
        leaf = `${outVar}.set(${ke}, ${ve});`;
      } else if (isTupleDirect) {
        leaf = `${outVar}.set(${keyVar}, ${valVar});`;
      } else {
        leaf = `${outVar}.set(${curExpr}[0], ${curExpr}[1]);`;
      }
      break;
  }

  const fallback = ir.originalExpr.replace("__AK_OBJ__", objVar);
  return `(((${objVar}) => { if (typeof ${objVar} !== "object" || ${objVar} === null || Array.isArray(${objVar})) return ${fallback}; ${prologue} for (const ${keyVar} in ${objVar}) { if (!${hasOwn}.call(${objVar}, ${keyVar})) continue; const ${valVar} = ${objVar}[${keyVar}]; ${bodyLines.join(" ")} ${leaf} } ${epilogue} })(${ir.objExpr}))`;
}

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
  // Audit #7 D7-6: Track full graph `seen` (never delete!) so shared DAG aliases are NOT silently cloned!
  if (seen.has(obj)) {
    throw new AlloyTsUnsupportedError("comptime() value contains circular or shared aliased object reference");
  }
  seen.add(obj);

  // Audit #7 D7-7: Reject RegExp with non-zero mutable `lastIndex`
  if (obj instanceof RegExp) {
    if (obj.lastIndex !== 0) {
      throw new AlloyTsUnsupportedError("comptime() cannot serialize stateful RegExp with non-zero lastIndex");
    }
    return obj.toString();
  }
  if (obj instanceof Date) return `new Date(${obj.getTime()})`;
  if (obj instanceof Uint8Array) return `new Uint8Array([${Array.from(obj).join(", ")}])`;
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
  // Audit #7 D7-8: Preserve sparse array holes including trailing holes (e.g. `[1, ,]` has length 2!)
  if (Array.isArray(obj)) {
    const parts: string[] = [];
    for (let i = 0; i < obj.length; i++) {
      if (!(i in obj)) parts.push("");
      else parts.push(serializeComptimeValue(obj[i], seen));
    }
    const trailingHole = obj.length > 0 && !(obj.length - 1 in obj);
    return `[${parts.join(", ")}${trailingHole ? "," : ""}]`;
  }
  const proto = Object.getPrototypeOf(obj);
  if (proto !== Object.prototype && proto !== null) {
    throw new AlloyTsUnsupportedError(
      "comptime() only serializes plain objects, arrays, Uint8Array, Map, Set, Date, RegExp",
    );
  }
  // Audit #7 D7-4: Use computed `["__proto__"]` so own `__proto__` data properties never mutate [[Prototype]]!
  const entries = Object.entries(obj).map(
    ([k, v]) => `${k === "__proto__" ? '["__proto__"]' : JSON.stringify(k)}: ${serializeComptimeValue(v, seen)}`,
  );
  // Audit #7 D7-5: Preserve `null` prototype via `Object.create(null)`!
  if (proto === null) {
    return entries.length === 0
      ? "Object.create(null)"
      : `Object.assign(Object.create(null), {${entries.join(", ")}})`;
  }
  return `({${entries.join(", ")}})`;
}
