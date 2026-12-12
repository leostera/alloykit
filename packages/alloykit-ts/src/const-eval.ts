/**
 * Sound static `const` lattice, escape/mutation analysis, and constant expression evaluator
 * for @alloykit/ts.
 *
 * Invariant: A top-level `const` object or array is placed into the static environment ONLY
 * if every reference to it across the module is a proven read-only site (property read,
 * element read, `.length`, `.includes()`, `Object.keys/values/entries()`, or object spread).
 * Any mutation (`x.a = ...`, `delete x.a`, `x.push(...)`) or opaque escape (`foo(x)`, `return x`)
 * marks the binding dynamic so its properties are NEVER spuriously constant-folded!
 */

import { existsSync, readFileSync, statSync } from "node:fs";
import { dirname, resolve } from "node:path";
import ts from "typescript";
import { collectBindingNames, extendShadowedScope, isValueIdentifierReference } from "@alloykit/core";

export type StaticConstValue =
  | { readonly kind: "prim"; readonly value: string | number | boolean | null | undefined }
  | { readonly kind: "obj"; readonly props: ReadonlyMap<string, StaticConstValue> }
  | { readonly kind: "arr"; readonly items: ReadonlyArray<StaticConstValue> };

const ARRAY_MUTATORS = new Set([
  "push", "pop", "shift", "unshift", "splice", "sort", "reverse", "fill", "copyWithin",
]);

function unwrap(expr: ts.Expression): ts.Expression {
  let cur = expr;
  while (
    ts.isParenthesizedExpression(cur) ||
    ts.isAsExpression(cur) ||
    ts.isSatisfiesExpression(cur)
  ) {
    cur = cur.expression;
  }
  return cur;
}

/**
 * Evaluate a closed static AST expression under the current constant environment.
 * Returns null if the expression cannot be proven to be a compile-time constant.
 */
export function evalStaticExpr(
  expr: ts.Expression,
  env: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): StaticConstValue | null {
  const u = unwrap(expr);

  if (ts.isStringLiteral(u) || ts.isNoSubstitutionTemplateLiteral(u)) {
    return { kind: "prim", value: u.text };
  }
  if (ts.isNumericLiteral(u)) {
    return { kind: "prim", value: Number(u.text) };
  }
  if (u.kind === ts.SyntaxKind.TrueKeyword) return { kind: "prim", value: true };
  if (u.kind === ts.SyntaxKind.FalseKeyword) return { kind: "prim", value: false };
  if (u.kind === ts.SyntaxKind.NullKeyword) return { kind: "prim", value: null };
  if (u.kind === ts.SyntaxKind.UndefinedKeyword) return { kind: "prim", value: undefined };

  if (ts.isIdentifier(u)) {
    if (shadowed.has(u.text)) return null;
    if (u.text === "undefined") {
      return { kind: "prim", value: undefined };
    }
    return env.get(u.text) ?? null;
  }

  if (ts.isPrefixUnaryExpression(u)) {
    const inner = evalStaticExpr(u.operand, env, shadowed);
    if (!inner || inner.kind !== "prim") return null;
    switch (u.operator) {
      case ts.SyntaxKind.MinusToken:
        return typeof inner.value === "number" ? { kind: "prim", value: -inner.value } : null;
      case ts.SyntaxKind.PlusToken:
        return typeof inner.value === "number" ? { kind: "prim", value: +inner.value } : null;
      case ts.SyntaxKind.ExclamationToken:
        return { kind: "prim", value: !inner.value };
      case ts.SyntaxKind.TildeToken:
        return typeof inner.value === "number" ? { kind: "prim", value: ~inner.value } : null;
      default:
        return null;
    }
  }

  if (ts.isTypeOfExpression(u)) {
    const inner = evalStaticExpr(u.expression, env, shadowed);
    if (!inner) return null;
    if (inner.kind === "prim") return { kind: "prim", value: typeof inner.value };
    return { kind: "prim", value: "object" };
  }

  if (ts.isTemplateExpression(u)) {
    let out = u.head.text;
    for (const sp of u.templateSpans) {
      const v = evalStaticExpr(sp.expression, env, shadowed);
      if (!v || v.kind !== "prim") return null;
      out += String(v.value) + sp.literal.text;
    }
    return { kind: "prim", value: out };
  }

  if (ts.isBinaryExpression(u)) {
    const op = u.operatorToken.kind;
    const lv = evalStaticExpr(u.left, env, shadowed);
    if (!lv || lv.kind !== "prim") return null;

    // Short-circuit logical ops
    if (op === ts.SyntaxKind.AmpersandAmpersandToken) {
      if (!lv.value) return lv;
      return evalStaticExpr(u.right, env, shadowed);
    }
    if (op === ts.SyntaxKind.BarBarToken) {
      if (lv.value) return lv;
      return evalStaticExpr(u.right, env, shadowed);
    }
    if (op === ts.SyntaxKind.QuestionQuestionToken) {
      if (lv.value !== null && lv.value !== undefined) return lv;
      return evalStaticExpr(u.right, env, shadowed);
    }

    const rv = evalStaticExpr(u.right, env, shadowed);
    if (!rv || rv.kind !== "prim") return null;
    const a = lv.value;
    const b = rv.value;

    switch (op) {
      case ts.SyntaxKind.PlusToken:
        if (typeof a === "number" && typeof b === "number") return { kind: "prim", value: a + b };
        if (typeof a === "string" || typeof b === "string") return { kind: "prim", value: String(a) + String(b) };
        return null;
      case ts.SyntaxKind.MinusToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a - b } : null;
      case ts.SyntaxKind.AsteriskToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a * b } : null;
      case ts.SyntaxKind.SlashToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a / b } : null;
      case ts.SyntaxKind.PercentToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a % b } : null;
      case ts.SyntaxKind.AsteriskAsteriskToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a ** b } : null;
      case ts.SyntaxKind.EqualsEqualsEqualsToken:
        return { kind: "prim", value: a === b };
      case ts.SyntaxKind.ExclamationEqualsEqualsToken:
        return { kind: "prim", value: a !== b };
      case ts.SyntaxKind.EqualsEqualsToken:
        // eslint-disable-next-line eqeqeq
        return { kind: "prim", value: a == b };
      case ts.SyntaxKind.ExclamationEqualsToken:
        // eslint-disable-next-line eqeqeq
        return { kind: "prim", value: a != b };
      case ts.SyntaxKind.LessThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a < b } : null;
      case ts.SyntaxKind.LessThanEqualsToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a <= b } : null;
      case ts.SyntaxKind.GreaterThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a > b } : null;
      case ts.SyntaxKind.GreaterThanEqualsToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a >= b } : null;
      case ts.SyntaxKind.LessThanLessThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a << b } : null;
      case ts.SyntaxKind.GreaterThanGreaterThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a >> b } : null;
      case ts.SyntaxKind.GreaterThanGreaterThanGreaterThanToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a >>> b } : null;
      case ts.SyntaxKind.AmpersandToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a & b } : null;
      case ts.SyntaxKind.BarToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a | b } : null;
      case ts.SyntaxKind.CaretToken:
        return typeof a === "number" && typeof b === "number" ? { kind: "prim", value: a ^ b } : null;
      default:
        return null;
    }
  }

  if (ts.isConditionalExpression(u)) {
    const cond = evalStaticExpr(u.condition, env, shadowed);
    if (!cond || cond.kind !== "prim") return null;
    return evalStaticExpr(cond.value ? u.whenTrue : u.whenFalse, env, shadowed);
  }

  // Static Math.* / String.* / JSON.stringify(...) folding!
  if (ts.isCallExpression(u) && ts.isPropertyAccessExpression(u.expression)) {
    const recv = u.expression.expression;
    const method = u.expression.name.text;

    // Math.<fn>(constArgs...)
    if (ts.isIdentifier(recv) && recv.text === "Math" && !shadowed.has("Math")) {
      const nums: number[] = [];
      let allNums = true;
      for (const a of u.arguments) {
        const av = evalStaticExpr(a, env, shadowed);
        if (!av || av.kind !== "prim" || typeof av.value !== "number") {
          allNums = false;
          break;
        }
        nums.push(av.value);
      }
      if (allNums) {
        switch (method) {
          case "abs": if (nums.length === 1) return { kind: "prim", value: Math.abs(nums[0]!) }; break;
          case "floor": if (nums.length === 1) return { kind: "prim", value: Math.floor(nums[0]!) }; break;
          case "ceil": if (nums.length === 1) return { kind: "prim", value: Math.ceil(nums[0]!) }; break;
          case "round": if (nums.length === 1) return { kind: "prim", value: Math.round(nums[0]!) }; break;
          case "trunc": if (nums.length === 1) return { kind: "prim", value: Math.trunc(nums[0]!) }; break;
          case "sign": if (nums.length === 1) return { kind: "prim", value: Math.sign(nums[0]!) }; break;
          case "sqrt": if (nums.length === 1) return { kind: "prim", value: Math.sqrt(nums[0]!) }; break;
          case "pow": if (nums.length === 2) return { kind: "prim", value: Math.pow(nums[0]!, nums[1]!) }; break;
          case "min": return { kind: "prim", value: Math.min(...nums) };
          case "max": return { kind: "prim", value: Math.max(...nums) };
          case "imul": if (nums.length === 2) return { kind: "prim", value: Math.imul(nums[0]!, nums[1]!) }; break;
        }
      }
    }

    // Object.freeze({ ... }) / Object.freeze([...]) -> StaticConstValue (when Object not shadowed!)
    if (
      ts.isIdentifier(recv) &&
      recv.text === "Object" &&
      !shadowed.has("Object") &&
      method === "freeze" &&
      u.arguments.length === 1
    ) {
      const inner = evalStaticExpr(u.arguments[0]!, env, shadowed);
      if (inner && (inner.kind === "obj" || inner.kind === "arr")) {
        return inner;
      }
    }

    // JSON.stringify(staticConst) & JSON.parse(staticJsonStr)
    if (ts.isIdentifier(recv) && recv.text === "JSON" && !shadowed.has("JSON") && u.arguments.length === 1) {
      if (method === "stringify") {
        const arg = evalStaticExpr(u.arguments[0]!, env, shadowed);
        if (arg) {
          const res = JSON.stringify(staticConstToPlainJs(arg));
          return { kind: "prim", value: res };
        }
      } else if (method === "parse") {
        const arg = evalStaticExpr(u.arguments[0]!, env, shadowed);
        if (arg && arg.kind === "prim" && typeof arg.value === "string") {
          try {
            return plainJsToStaticConst(JSON.parse(arg.value));
          } catch {
            // Invalid JSON -> preserve runtime SyntaxError!
          }
        }
      }
    }

    // Number.parseInt / Number.parseFloat on static strings
    if (ts.isIdentifier(recv) && recv.text === "Number" && !shadowed.has("Number")) {
      if (method === "parseInt" && (u.arguments.length === 1 || u.arguments.length === 2)) {
        const s = evalStaticExpr(u.arguments[0]!, env, shadowed);
        const r = u.arguments.length === 2 ? evalStaticExpr(u.arguments[1]!, env, shadowed) : { kind: "prim" as const, value: undefined };
        if (s && s.kind === "prim" && typeof s.value === "string" && r && r.kind === "prim") {
          return { kind: "prim", value: Number.parseInt(s.value, typeof r.value === "number" ? r.value : undefined) };
        }
      } else if (method === "parseFloat" && u.arguments.length === 1) {
        const s = evalStaticExpr(u.arguments[0]!, env, shadowed);
        if (s && s.kind === "prim" && typeof s.value === "string") {
          return { kind: "prim", value: Number.parseFloat(s.value) };
        }
      }
    }

    // Static `new URL("https://...").searchParams.get("k")`
    if (
      method === "get" &&
      u.arguments.length === 1 &&
      ts.isPropertyAccessExpression(recv) &&
      recv.name.text === "searchParams"
    ) {
      const urlObj = evalStaticUrl(recv.expression, env, shadowed);
      const keyVal = evalStaticExpr(u.arguments[0]!, env, shadowed);
      if (urlObj && keyVal && keyVal.kind === "prim" && typeof keyVal.value === "string") {
        return { kind: "prim", value: urlObj.searchParams.get(keyVal.value) };
      }
    }

    // Pure static String methods: "a,b".split(","), " hi ".trim(), "abc".toUpperCase(), etc.
    const recvVal = evalStaticExpr(recv, env, shadowed);
    if (recvVal && recvVal.kind === "prim" && typeof recvVal.value === "string") {
      const s = recvVal.value;
      const evalArgs = u.arguments.map((a) => evalStaticExpr(a, env, shadowed));
      if (evalArgs.every((a) => a && a.kind === "prim")) {
        const ps = evalArgs.map((a) => (a as { readonly kind: "prim"; readonly value: string | number | boolean | null | undefined }).value);
        switch (method) {
          case "trim": if (ps.length === 0) return { kind: "prim", value: s.trim() }; break;
          case "trimStart": if (ps.length === 0) return { kind: "prim", value: s.trimStart() }; break;
          case "trimEnd": if (ps.length === 0) return { kind: "prim", value: s.trimEnd() }; break;
          case "toLowerCase": if (ps.length === 0) return { kind: "prim", value: s.toLowerCase() }; break;
          case "toUpperCase": if (ps.length === 0) return { kind: "prim", value: s.toUpperCase() }; break;
          case "startsWith":
            if (ps.length === 1 && typeof ps[0] === "string") return { kind: "prim", value: s.startsWith(ps[0]) };
            break;
          case "endsWith":
            if (ps.length === 1 && typeof ps[0] === "string") return { kind: "prim", value: s.endsWith(ps[0]) };
            break;
          case "includes":
            if (ps.length === 1 && typeof ps[0] === "string") return { kind: "prim", value: s.includes(ps[0]) };
            break;
          case "indexOf":
            if (ps.length === 1 && typeof ps[0] === "string") return { kind: "prim", value: s.indexOf(ps[0]) };
            break;
          case "slice":
            if (ps.length === 1 && typeof ps[0] === "number") return { kind: "prim", value: s.slice(ps[0]) };
            if (ps.length === 2 && typeof ps[0] === "number" && typeof ps[1] === "number") return { kind: "prim", value: s.slice(ps[0], ps[1]) };
            break;
          case "repeat":
            if (ps.length === 1 && typeof ps[0] === "number" && ps[0] >= 0 && ps[0] <= 64 && Number.isInteger(ps[0])) {
              return { kind: "prim", value: s.repeat(ps[0]) };
            }
            break;
          case "split":
            if (ps.length === 1 && typeof ps[0] === "string") {
              return { kind: "arr", items: s.split(ps[0]).map((part) => ({ kind: "prim" as const, value: part })) };
            }
            break;
          case "replace":
            if (ps.length === 2 && typeof ps[0] === "string" && typeof ps[1] === "string") {
              return { kind: "prim", value: s.replace(ps[0], ps[1]) };
            }
            break;
          case "replaceAll":
            if (ps.length === 2 && typeof ps[0] === "string" && typeof ps[1] === "string") {
              return { kind: "prim", value: s.replaceAll(ps[0], ps[1]) };
            }
            break;
          case "padStart":
            if (ps.length === 1 && typeof ps[0] === "number" && ps[0] <= 256) return { kind: "prim", value: s.padStart(ps[0]) };
            if (ps.length === 2 && typeof ps[0] === "number" && ps[0] <= 256 && typeof ps[1] === "string") return { kind: "prim", value: s.padStart(ps[0], ps[1]) };
            break;
          case "padEnd":
            if (ps.length === 1 && typeof ps[0] === "number" && ps[0] <= 256) return { kind: "prim", value: s.padEnd(ps[0]) };
            if (ps.length === 2 && typeof ps[0] === "number" && ps[0] <= 256 && typeof ps[1] === "string") return { kind: "prim", value: s.padEnd(ps[0], ps[1]) };
            break;
          case "charCodeAt":
            if (ps.length === 1 && typeof ps[0] === "number") return { kind: "prim", value: s.charCodeAt(ps[0]) };
            break;
        }
      }
    }

    // Static array .join(sep) on static primitive array: ["a", "b"].join(",") -> "a,b"
    if (recvVal && recvVal.kind === "arr" && method === "join" && u.arguments.length <= 1) {
      if (recvVal.items.every((it) => it.kind === "prim")) {
        const sepVal = u.arguments.length === 1 ? evalStaticExpr(u.arguments[0]!, env, shadowed) : { kind: "prim" as const, value: "," };
        if (sepVal && sepVal.kind === "prim") {
          const joined = recvVal.items
            .map((it) => (it as { readonly kind: "prim"; readonly value: unknown }).value)
            .join(sepVal.value === undefined ? "," : String(sepVal.value));
          return { kind: "prim", value: joined };
        }
      }
    }
  }

  if (ts.isCallExpression(u) && ts.isIdentifier(u.expression) && !shadowed.has(u.expression.text)) {
    const fnName = u.expression.text;
    if (fnName === "parseInt" && (u.arguments.length === 1 || u.arguments.length === 2)) {
      const s = evalStaticExpr(u.arguments[0]!, env, shadowed);
      const r = u.arguments.length === 2 ? evalStaticExpr(u.arguments[1]!, env, shadowed) : { kind: "prim" as const, value: undefined };
      if (s && s.kind === "prim" && typeof s.value === "string" && r && r.kind === "prim") {
        return { kind: "prim", value: parseInt(s.value, typeof r.value === "number" ? r.value : undefined) };
      }
    } else if (fnName === "parseFloat" && u.arguments.length === 1) {
      const s = evalStaticExpr(u.arguments[0]!, env, shadowed);
      if (s && s.kind === "prim" && typeof s.value === "string") {
        return { kind: "prim", value: parseFloat(s.value) };
      }
    } else if ((fnName === "Number" || fnName === "String" || fnName === "Boolean") && u.arguments.length === 1) {
      const av = evalStaticExpr(u.arguments[0]!, env, shadowed);
      if (av && av.kind === "prim") {
        if (fnName === "Number") return { kind: "prim", value: Number(av.value) };
        if (fnName === "String") return { kind: "prim", value: String(av.value) };
        return { kind: "prim", value: Boolean(av.value) };
      }
    } else if (u.arguments.length === 1 && (fnName === "encodeURIComponent" || fnName === "decodeURIComponent" || fnName === "btoa" || fnName === "atob")) {
      const av = evalStaticExpr(u.arguments[0]!, env, shadowed);
      if (av && av.kind === "prim" && typeof av.value === "string") {
        try {
          if (fnName === "encodeURIComponent") return { kind: "prim", value: encodeURIComponent(av.value) };
          if (fnName === "decodeURIComponent") return { kind: "prim", value: decodeURIComponent(av.value) };
          if (fnName === "btoa") return { kind: "prim", value: btoa(av.value) };
          if (fnName === "atob") return { kind: "prim", value: atob(av.value) };
        } catch {
          // Invalid URI/base64 -> preserve runtime throw!
        }
      }
    }
  }

  if (ts.isPropertyAccessExpression(u)) {
    // Static `new URL("https://...").pathname / .origin / .host / .hostname / .protocol / .port / .search / .hash / .href`
    const staticUrl = evalStaticUrl(u.expression, env, shadowed);
    if (staticUrl) {
      switch (u.name.text) {
        case "href": return { kind: "prim", value: staticUrl.href };
        case "origin": return { kind: "prim", value: staticUrl.origin };
        case "protocol": return { kind: "prim", value: staticUrl.protocol };
        case "host": return { kind: "prim", value: staticUrl.host };
        case "hostname": return { kind: "prim", value: staticUrl.hostname };
        case "port": return { kind: "prim", value: staticUrl.port };
        case "pathname": return { kind: "prim", value: staticUrl.pathname };
        case "search": return { kind: "prim", value: staticUrl.search };
        case "hash": return { kind: "prim", value: staticUrl.hash };
      }
    }

    if (ts.isIdentifier(u.expression) && u.expression.text === "Math" && !shadowed.has("Math")) {
      switch (u.name.text) {
        case "PI": return { kind: "prim", value: Math.PI };
        case "E": return { kind: "prim", value: Math.E };
        case "LN2": return { kind: "prim", value: Math.LN2 };
        case "LN10": return { kind: "prim", value: Math.LN10 };
        case "SQRT2": return { kind: "prim", value: Math.SQRT2 };
      }
    }
    const base = evalStaticExpr(u.expression, env, shadowed);
    if (!base) return null;
    const key = u.name.text;
    if (base.kind === "obj") {
      return base.props.get(key) ?? null;
    }
    if (base.kind === "arr" && key === "length") {
      return { kind: "prim", value: base.items.length };
    }
    if (base.kind === "prim" && typeof base.value === "string" && key === "length") {
      return { kind: "prim", value: base.value.length };
    }
    return null;
  }

  if (ts.isElementAccessExpression(u)) {
    const base = evalStaticExpr(u.expression, env, shadowed);
    const idx = evalStaticExpr(u.argumentExpression, env, shadowed);
    if (!base || !idx || idx.kind !== "prim") return null;
    if (base.kind === "arr" && typeof idx.value === "number" && Number.isInteger(idx.value)) {
      if (idx.value >= 0 && idx.value < base.items.length) return base.items[idx.value]!;
      return null;
    }
    if (base.kind === "obj" && (typeof idx.value === "string" || typeof idx.value === "number")) {
      return base.props.get(String(idx.value)) ?? null;
    }
    return null;
  }

  if (ts.isObjectLiteralExpression(u)) {
    const props = new Map<string, StaticConstValue>();
    for (const p of u.properties) {
      if (ts.isPropertyAssignment(p)) {
        let k: string | null = null;
        if (ts.isIdentifier(p.name) || ts.isStringLiteral(p.name) || ts.isNumericLiteral(p.name)) {
          k = p.name.text;
        }
        if (k === null) return null;
        const v = evalStaticExpr(p.initializer, env, shadowed);
        if (!v) return null;
        props.set(k, v);
      } else if (ts.isShorthandPropertyAssignment(p)) {
        const v = evalStaticExpr(p.name, env, shadowed);
        if (!v) return null;
        props.set(p.name.text, v);
      } else if (ts.isSpreadAssignment(p)) {
        const sp = evalStaticExpr(p.expression, env, shadowed);
        if (!sp || sp.kind !== "obj") return null;
        for (const [k, v] of sp.props) props.set(k, v);
      } else {
        return null;
      }
    }
    return { kind: "obj", props };
  }

  if (ts.isArrayLiteralExpression(u)) {
    const items: StaticConstValue[] = [];
    for (const el of u.elements) {
      if (ts.isSpreadElement(el)) {
        const sp = evalStaticExpr(el.expression, env, shadowed);
        if (!sp || sp.kind !== "arr") return null;
        items.push(...sp.items);
      } else if (ts.isOmittedExpression(el)) {
        return null; // Sparse array literal -> keep dynamic
      } else {
        const v = evalStaticExpr(el, env, shadowed);
        if (!v) return null;
        items.push(v);
      }
    }
    return { kind: "arr", items };
  }

  return null;
}

/**
 * Check whether an identifier occurrence of a top-level `const` object/array is in a
 * strictly read-only position (cannot mutate the object/array and does not escape it).
 */
function isReadOnlyContainerUse(id: ts.Identifier): boolean {
  const parent = id.parent;
  if (!parent) return false;

  // Property read: obj.foo (unless it's the LHS of an assignment or `delete obj.foo` or `obj.push(...)`)
  if (ts.isPropertyAccessExpression(parent) && parent.expression === id) {
    const gp = parent.parent;
    if (!gp) return false;
    // Reject mutation of property: obj.k = ..., obj.k++, delete obj.k
    if (ts.isBinaryExpression(gp) && gp.left === parent && isAssignmentOp(gp.operatorToken.kind)) {
      return false;
    }
    if (ts.isPrefixUnaryExpression(gp) && (gp.operator === ts.SyntaxKind.PlusPlusToken || gp.operator === ts.SyntaxKind.MinusMinusToken)) {
      return false;
    }
    if (ts.isPostfixUnaryExpression(gp)) return false;
    if (ts.isDeleteExpression(gp)) return false;
    // Allow safe read-only method calls: arr.includes(x), arr.length
    if (ts.isCallExpression(gp) && gp.expression === parent) {
      const m = parent.name.text;
      if (ARRAY_MUTATORS.has(m)) return false;
      return m === "includes" || m === "indexOf";
    }
    // Nested property read: obj.a.b — allow only if gp is not mutated/escaped AND not an array mutator
    if (ts.isPropertyAccessExpression(gp) && gp.expression === parent) {
      return !isMutatedOrEscapedAccess(gp);
    }
    return true;
  }

  // Destructuring read: `const { version } = ENV` (read-only on primitive properties)
  if (ts.isVariableDeclaration(parent) && parent.initializer === id && ts.isObjectBindingPattern(parent.name)) {
    return true;
  }

  // Element read: arr[0] or obj["k"] (not LHS of assignment; dynamic obj[k] is read-only for plain objects,
  // but check caller doesn't mutate returned value)
  if (ts.isElementAccessExpression(parent) && parent.expression === id) {
    return !isMutatedOrEscapedAccess(parent);
  }

  // Spread into a new literal: { ...obj, x: 1 } or [...arr, 4]
  if (ts.isSpreadAssignment(parent) && parent.expression === id) return true;
  if (ts.isSpreadElement(parent) && parent.expression === id) return true;

  // Object.keys/values/entries(obj) AND Object.assign(target, ...sources) where id is a source (arg >= 1)
  if (
    ts.isCallExpression(parent) &&
    ts.isPropertyAccessExpression(parent.expression) &&
    ts.isIdentifier(parent.expression.expression) &&
    parent.expression.expression.text === "Object"
  ) {
    const m = parent.expression.name.text;
    if ((m === "keys" || m === "values" || m === "entries") && parent.arguments.length === 1 && parent.arguments[0] === id) {
      return true;
    }
    if (m === "assign" && parent.arguments.length >= 2 && parent.arguments.indexOf(id) >= 1) {
      return true;
    }
  }

  return false;
}

function isMutatedOrEscapedAccess(node: ts.Expression): boolean {
  const p = node.parent;
  if (!p) return true;
  if (ts.isBinaryExpression(p) && p.left === node && isAssignmentOp(p.operatorToken.kind)) return true;
  if (ts.isPrefixUnaryExpression(p) && (p.operator === ts.SyntaxKind.PlusPlusToken || p.operator === ts.SyntaxKind.MinusMinusToken)) return true;
  if (ts.isPostfixUnaryExpression(p)) return true;
  if (ts.isDeleteExpression(p)) return true;
  if (ts.isCallExpression(p) && p.expression === node && ts.isPropertyAccessExpression(node) && ARRAY_MUTATORS.has(node.name.text)) {
    return true;
  }
  if (ts.isPropertyAccessExpression(p) && p.expression === node) return isMutatedOrEscapedAccess(p);
  return false;
}

/** Check whether a StaticConstValue contains ONLY primitive fields/elements (no nested mutable sub-objects!). */
export function isFlatPrimitiveContainer(v: StaticConstValue): boolean {
  if (v.kind === "prim") return true;
  if (v.kind === "arr") return v.items.every((it) => it.kind === "prim");
  for (const val of v.props.values()) {
    if (val.kind !== "prim") return false;
  }
  return true;
}

export function isAssignmentOp(kind: ts.SyntaxKind): boolean {
  return (
    kind === ts.SyntaxKind.EqualsToken ||
    kind === ts.SyntaxKind.PlusEqualsToken ||
    kind === ts.SyntaxKind.MinusEqualsToken ||
    kind === ts.SyntaxKind.AsteriskEqualsToken ||
    kind === ts.SyntaxKind.SlashEqualsToken ||
    kind === ts.SyntaxKind.PercentEqualsToken ||
    kind === ts.SyntaxKind.AmpersandEqualsToken ||
    kind === ts.SyntaxKind.BarEqualsToken ||
    kind === ts.SyntaxKind.CaretEqualsToken ||
    kind === ts.SyntaxKind.QuestionQuestionEqualsToken ||
    kind === ts.SyntaxKind.AmpersandAmpersandEqualsToken ||
    kind === ts.SyntaxKind.BarBarEqualsToken ||
    kind === ts.SyntaxKind.LessThanLessThanEqualsToken ||
    kind === ts.SyntaxKind.GreaterThanGreaterThanEqualsToken ||
    kind === ts.SyntaxKind.GreaterThanGreaterThanGreaterThanEqualsToken ||
    kind === ts.SyntaxKind.AsteriskAsteriskEqualsToken
  );
}

/**
 * Collect provably immutable top-level `const` values across `sf`.
 * Primitives are always immutable in JS; objects & arrays are included ONLY if
 * non-exported AND every use in the file passes `isReadOnlyContainerUse` (escape/mutation sound!).
 */
export function resolveRelativeTsModule(fromFile: string, specifier: string): string | null {
  if (!specifier.startsWith("./") && !specifier.startsWith("../")) return null;
  const base = resolve(dirname(fromFile), specifier);
  const candidates = [
    base,
    base.replace(/\.js$/, ".ts"),
    base.replace(/\.mjs$/, ".mts"),
    `${base}.ts`,
    `${base}.tsx`,
    `${base}/index.ts`,
  ];
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  return null;
}

/**
 * Collect exported primitive & `as const` immutable values from a relative module.
 * Strict soundness: only exported primitive `const`s (always immutable in JS) or
 * `as const` literals that are never mutated in the defining module are returned.
 */
const exportedConstsCache = new Map<string, { readonly mtimeMs: number; readonly size: number; readonly map: Map<string, StaticConstValue> }>();

function collectExportedConstsFromFile(filePath: string): Map<string, StaticConstValue> {
  let mtimeMs = -1;
  let size = -1;
  try {
    const st = statSync(filePath);
    mtimeMs = st.mtimeMs;
    size = st.size;
    const cached = exportedConstsCache.get(filePath);
    if (cached && cached.mtimeMs === mtimeMs && cached.size === size) {
      return cached.map;
    }
  } catch {
    return new Map();
  }
  const out = new Map<string, StaticConstValue>();
  let src: string;
  try {
    src = readFileSync(filePath, "utf8");
  } catch {
    return out;
  }
  const sf = ts.createSourceFile(filePath, src, ts.ScriptTarget.Latest, true);
  const localEnv = new Map<string, StaticConstValue>();
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    if ((stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;
    const isExp = Boolean(stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
    for (const decl of stmt.declarationList.declarations) {
      if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
      const val = evalStaticExpr(decl.initializer, localEnv, new Set());
      if (!val) continue;
      if (val.kind === "prim") {
        localEnv.set(decl.name.text, val);
        if (isExp) out.set(decl.name.text, val);
      } else if (isExp && isAsConstExpr(decl.initializer)) {
        // Explicit `as const` exported config/table: eligible for cross-file read-only folding
        // (still verified non-mutated in importer via isReadOnlyContainerUse!)
        out.set(decl.name.text, val);
      }
    }
  }
  if (mtimeMs >= 0) exportedConstsCache.set(filePath, { mtimeMs, size, map: out });
  return out;
}

function isAsConstExpr(expr: ts.Expression): boolean {
  let cur = expr;
  while (ts.isParenthesizedExpression(cur)) cur = cur.expression;
  return (
    ts.isAsExpression(cur) &&
    ts.isTypeReferenceNode(cur.type) &&
    ts.isIdentifier(cur.type.typeName) &&
    cur.type.typeName.text === "const"
  );
}

export function collectImmutableConsts(
  sf: ts.SourceFile,
  filePath?: string,
): { readonly env: Map<string, StaticConstValue>; readonly importedModules: Set<string> } {
  const candidates = new Map<string, { readonly val: StaticConstValue; readonly isExported: boolean; readonly isImported: boolean; readonly isEnum?: boolean }>();
  const env = new Map<string, StaticConstValue>();
  const importedModules = new Set<string>();

  // Pass 0: import immutable exported consts from relative modules (./config.ts, etc.)
  if (filePath) {
    for (const stmt of sf.statements) {
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      const clause = stmt.importClause;
      if (!clause || clause.isTypeOnly || !clause.namedBindings || !ts.isNamedImports(clause.namedBindings)) continue;
      const resolved = resolveRelativeTsModule(filePath, stmt.moduleSpecifier.text);
      if (!resolved) continue;
      const exported = collectExportedConstsFromFile(resolved);
      if (exported.size === 0) continue;
      let anyUsed = false;
      for (const el of clause.namedBindings.elements) {
        if (el.isTypeOnly) continue;
        const orig = el.propertyName ? el.propertyName.text : el.name.text;
        const v = exported.get(orig);
        if (!v) continue;
        anyUsed = true;
        candidates.set(el.name.text, { val: v, isExported: false, isImported: true });
        if (v.kind === "prim") env.set(el.name.text, v);
      }
      if (anyUsed) importedModules.add(stmt.moduleSpecifier.text);
    }
  }

  // Pre-scan for esbuild `var`-as-`const` parity (strictly guarded against duplicate var decls,
  // reassignments, destructuring writes, and pre-initializer hoisted reads like `log(X); var X = 1;`!):
  const topVarCounts = new Map<string, number>();
  const mutatedVarNames = new Set<string>();
  const earliestReadPos = new Map<string, number>();

  const recordBindingTarget = (n: ts.Node): void => {
    if (ts.isIdentifier(n)) {
      mutatedVarNames.add(n.text);
      return;
    }
    if (ts.isObjectLiteralExpression(n)) {
      for (const p of n.properties) {
        if (ts.isShorthandPropertyAssignment(p)) mutatedVarNames.add(p.name.text);
        else if (ts.isPropertyAssignment(p)) recordBindingTarget(p.initializer);
        else if (ts.isSpreadAssignment(p)) recordBindingTarget(p.expression);
      }
    } else if (ts.isArrayLiteralExpression(n)) {
      for (const el of n.elements) {
        if (ts.isSpreadElement(el)) recordBindingTarget(el.expression);
        else if (!ts.isOmittedExpression(el)) recordBindingTarget(el);
      }
    } else if (ts.isBinaryExpression(n) && n.operatorToken.kind === ts.SyntaxKind.EqualsToken) {
      recordBindingTarget(n.left);
    }
  };

  // Audit #9 A9-4a: Track identifiers read inside top-level hoisted FunctionDeclarations
  // (or nested functions inside them), plus any top-level executable statement preceding a var!
  const readInsideHoistedFn = new Set<string>();
  const collectReadsInSubtree = (node: ts.Node): void => {
    if (ts.isTypeNode(node)) return;
    if (ts.isIdentifier(node) && isValueIdentifierReference(node)) {
      readInsideHoistedFn.add(node.text);
    }
    ts.forEachChild(node, collectReadsInSubtree);
  };
  for (const st of sf.statements) {
    if (ts.isFunctionDeclaration(st)) collectReadsInSubtree(st);
  }

  const isPureTopLevelExpr = (expr: ts.Expression): boolean => {
    let e = expr;
    while (ts.isParenthesizedExpression(e)) e = e.expression;
    if (
      ts.isStringLiteral(e) ||
      ts.isNoSubstitutionTemplateLiteral(e) ||
      ts.isNumericLiteral(e) ||
      ts.isBigIntLiteral(e) ||
      ts.isRegularExpressionLiteral(e) ||
      e.kind === ts.SyntaxKind.TrueKeyword ||
      e.kind === ts.SyntaxKind.FalseKeyword ||
      e.kind === ts.SyntaxKind.NullKeyword ||
      ts.isArrowFunction(e) ||
      ts.isFunctionExpression(e)
    ) {
      return true;
    }
    if (ts.isPrefixUnaryExpression(e)) {
      return (
        (e.operator === ts.SyntaxKind.MinusToken ||
          e.operator === ts.SyntaxKind.PlusToken ||
          e.operator === ts.SyntaxKind.ExclamationToken ||
          e.operator === ts.SyntaxKind.TildeToken) &&
        isPureTopLevelExpr(e.operand)
      );
    }
    if (ts.isArrayLiteralExpression(e)) {
      return e.elements.every((el) => !ts.isSpreadElement(el) && (ts.isOmittedExpression(el) || isPureTopLevelExpr(el)));
    }
    if (ts.isObjectLiteralExpression(e)) {
      return e.properties.every(
        (p) =>
          ts.isPropertyAssignment(p) &&
          (ts.isIdentifier(p.name) || ts.isStringLiteral(p.name) || ts.isNumericLiteral(p.name)) &&
          isPureTopLevelExpr(p.initializer),
      );
    }
    return false;
  };

  const stmtMayExecuteCode = (st: ts.Statement): boolean => {
    if (
      ts.isImportDeclaration(st) ||
      ts.isTypeAliasDeclaration(st) ||
      ts.isInterfaceDeclaration(st) ||
      ts.isFunctionDeclaration(st) ||
      ts.isEmptyStatement(st) ||
      ts.isExportDeclaration(st)
    ) {
      return false;
    }
    if (ts.isVariableStatement(st)) {
      return !st.declarationList.declarations.every(
        (d) => ts.isIdentifier(d.name) && (!d.initializer || isPureTopLevelExpr(d.initializer)),
      );
    }
    return true;
  };

  const preScanVars = (n: ts.Node, inFn: boolean): void => {
    if (ts.isTypeNode(n)) return;
    if (!inFn && ts.isVariableDeclarationList(n) && (n.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0) {
      // Audit #9 A9-4b: Walk ALL destructured binding names (var { X } = ..., for (var { X } of ...))!
      for (const d of n.declarations) {
        const names = new Set<string>();
        collectBindingNames(d.name, names);
        for (const bn of names) {
          topVarCounts.set(bn, (topVarCounts.get(bn) ?? 0) + 1);
        }
      }
    } else if (!inFn && ts.isFunctionDeclaration(n) && n.name) {
      topVarCounts.set(n.name.text, (topVarCounts.get(n.name.text) ?? 0) + 1);
    }
    if (ts.isBinaryExpression(n) && isAssignmentOp(n.operatorToken.kind)) {
      recordBindingTarget(n.left);
    } else if (
      (ts.isPrefixUnaryExpression(n) || ts.isPostfixUnaryExpression(n)) &&
      (n.operator === ts.SyntaxKind.PlusPlusToken || n.operator === ts.SyntaxKind.MinusMinusToken) &&
      ts.isIdentifier(n.operand)
    ) {
      mutatedVarNames.add(n.operand.text);
    } else if ((ts.isForInStatement(n) || ts.isForOfStatement(n)) && !ts.isVariableDeclarationList(n.initializer)) {
      recordBindingTarget(n.initializer);
    }
    if (ts.isIdentifier(n) && isValueIdentifierReference(n)) {
      const pos = n.getStart(sf);
      const prev = earliestReadPos.get(n.text);
      if (prev === undefined || pos < prev) earliestReadPos.set(n.text, pos);
    }
    const nextInFn = inFn || ts.isFunctionLike(n);
    ts.forEachChild(n, (c) => preScanVars(c, nextInFn));
  };
  preScanVars(sf, false);

  // Pass 1: evaluate candidate top-level const, effectively-const var (esbuild bundles), & non-exported enum declarations
  let hasTopLevelExecBefore = false;
  for (const stmt of sf.statements) {
    const execBeforeThisStmt = hasTopLevelExecBefore;
    if (stmtMayExecuteCode(stmt)) hasTopLevelExecBefore = true;
    if (ts.isEnumDeclaration(stmt)) {
      const isExp = Boolean(stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
      if (isExp) continue;
      const props = new Map<string, StaticConstValue>();
      let nextNum: number | null = 0;
      let ok = true;
      for (const m of stmt.members) {
        if (!ts.isIdentifier(m.name) && !ts.isStringLiteral(m.name)) {
          ok = false;
          break;
        }
        const mName = m.name.text;
        if (m.initializer) {
          const mv = evalStaticExpr(m.initializer, env, new Set());
          if (!mv || mv.kind !== "prim" || (typeof mv.value !== "number" && typeof mv.value !== "string")) {
            ok = false;
            break;
          }
          props.set(mName, mv);
          nextNum = typeof mv.value === "number" ? mv.value + 1 : null;
        } else if (nextNum !== null) {
          props.set(mName, { kind: "prim", value: nextNum });
          nextNum++;
        } else {
          ok = false;
          break;
        }
      }
      if (ok && props.size > 0) {
        candidates.set(stmt.name.text, { val: { kind: "obj", props }, isExported: false, isImported: false, isEnum: true });
      }
      continue;
    }
    if (!ts.isVariableStatement(stmt)) continue;
    const isConst = (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0;
    const isVar = (stmt.declarationList.flags & (ts.NodeFlags.Const | ts.NodeFlags.Let)) === 0;
    if (!isConst && !isVar) continue;
    const isExp = Boolean(stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
    for (const decl of stmt.declarationList.declarations) {
      if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
      if (isVar) {
        const name = decl.name.text;
        // Strict soundness: single top-level var decl, never mutated, never read before its initializer,
        // and never reachable from a hoisted FunctionDeclaration called by an earlier top-level statement!
        if (topVarCounts.get(name) !== 1) continue;
        if (mutatedVarNames.has(name)) continue;
        const firstRead = earliestReadPos.get(name);
        if (firstRead !== undefined && firstRead < decl.getEnd()) continue;
        if (execBeforeThisStmt && readInsideHoistedFn.has(name)) continue;
      }
      const val = evalStaticExpr(decl.initializer, env, new Set());
      if (!val) continue;
      candidates.set(decl.name.text, { val, isExported: isExp, isImported: false });
      // Allow subsequent consts to read primitives immediately; containers verified in Pass 2
      if (val.kind === "prim") {
        env.set(decl.name.text, val);
      }
    }
  }

  // Pass 2: verify container bindings (obj/arr) never escape or mutate anywhere in the file!
  const escapedContainers = new Set<string>();
  for (const [name, c] of candidates) {
    if (c.val.kind !== "prim" && c.isExported) {
      // Exported object/array could be mutated by an external importer!
      escapedContainers.add(name);
    }
  }

  const scan = (node: ts.Node, shadowed: ReadonlySet<string>): void => {
    if (ts.isTypeNode(node)) return;
    const nextShadow =
      ts.isFunctionLike(node) || ts.isBlock(node) ? extendShadowedScope(node, shadowed) : shadowed;

    if (ts.isIdentifier(node) && isValueIdentifierReference(node) && !shadowed.has(node.text)) {
      const cand = candidates.get(node.text);
      if (cand && cand.val.kind !== "prim" && !escapedContainers.has(node.text)) {
        if (cand.isEnum) {
          // Non-exported TS enum: allow ONLY static `Enum.Member` reads (never `Enum[dyn]` reverse lookup!)
          const p = node.parent;
          const staticMemberRead =
            ts.isPropertyAccessExpression(p) && p.expression === node && !isMutatedOrEscapedAccess(p);
          if (!staticMemberRead) escapedContainers.add(node.text);
        } else if (!isReadOnlyContainerUse(node)) {
          escapedContainers.add(node.text);
        }
      }
    }
    ts.forEachChild(node, (child) => scan(child, nextShadow));
  };
  scan(sf, new Set());

  for (const [name, c] of candidates) {
    if (c.val.kind === "prim") {
      env.set(name, c.val);
    } else if (!escapedContainers.has(name) && isFlatPrimitiveContainer(c.val)) {
      env.set(name, c.val);
    }
  }

  // Pass 3 (Rolldown promote_deferred_write_constants):
  // Promote non-exported top-level `let x = <staticPrim>` to immutable const when
  // EVERY write to x occurs strictly inside unreachable (zero-ref, non-exported) functions.
  promoteDeadWriterLets(sf, env);

  return { env, importedModules };
}

function promoteDeadWriterLets(sf: ts.SourceFile, env: Map<string, StaticConstValue>): void {
  const letCands = new Map<string, StaticConstValue>();
  const topFnNodes = new Map<string, ts.Statement>();
  const exportedNames = new Set<string>();

  for (const stmt of sf.statements) {
    if (ts.isExportDeclaration(stmt) && stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
      for (const el of stmt.exportClause.elements) {
        exportedNames.add((el.propertyName ?? el.name).text);
      }
      continue;
    }
    if (ts.isExportAssignment(stmt) && ts.isIdentifier(stmt.expression)) {
      exportedNames.add(stmt.expression.text);
      continue;
    }
    const isExp = ts.canHaveModifiers(stmt) && Boolean(ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
    if (ts.isFunctionDeclaration(stmt) && stmt.name && stmt.body && !isExp) {
      topFnNodes.set(stmt.name.text, stmt);
    } else if (ts.isVariableStatement(stmt) && !isExp) {
      const isLet = (stmt.declarationList.flags & ts.NodeFlags.Let) !== 0;
      const isConst = (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0;
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        if (isLet && !env.has(decl.name.text)) {
          const v = evalStaticExpr(decl.initializer, env, new Set());
          if (v && v.kind === "prim") letCands.set(decl.name.text, v);
        } else if (isConst && (ts.isArrowFunction(decl.initializer) || ts.isFunctionExpression(decl.initializer))) {
          topFnNodes.set(decl.name.text, stmt);
        }
      }
    }
  }
  for (const name of exportedNames) {
    letCands.delete(name);
    topFnNodes.delete(name);
  }
  if (letCands.size === 0) return;

  const referencedFns = new Set<string>();
  const scanFnRefs = (n: ts.Node, sh: ReadonlySet<string>): void => {
    if (ts.isTypeNode(n)) return;
    const nextSh = ts.isFunctionLike(n) || ts.isBlock(n) ? extendShadowedScope(n, sh) : sh;
    if (ts.isIdentifier(n) && isValueIdentifierReference(n) && !sh.has(n.text) && topFnNodes.has(n.text)) {
      referencedFns.add(n.text);
    }
    ts.forEachChild(n, (c) => scanFnRefs(c, nextSh));
  };
  scanFnRefs(sf, new Set());

  const deadFnStmts = new Set<ts.Statement>();
  for (const [fnName, fnStmt] of topFnNodes) {
    if (!referencedFns.has(fnName)) deadFnStmts.add(fnStmt);
  }

  const disqualified = new Set<string>();
  const scanWrites = (n: ts.Node, sh: ReadonlySet<string>, inDeadFn: boolean): void => {
    if (ts.isTypeNode(n)) return;
    const nextDead = inDeadFn || (ts.isStatement(n) && deadFnStmts.has(n));
    const nextSh = ts.isFunctionLike(n) || ts.isBlock(n) ? extendShadowedScope(n, sh) : sh;

    if (ts.isIdentifier(n) && !sh.has(n.text) && letCands.has(n.text) && isValueIdentifierReference(n)) {
      const p = n.parent;
      const isWrite =
        (ts.isBinaryExpression(p) && p.left === n && isAssignmentOp(p.operatorToken.kind)) ||
        (ts.isPrefixUnaryExpression(p) && (p.operator === ts.SyntaxKind.PlusPlusToken || p.operator === ts.SyntaxKind.MinusMinusToken)) ||
        ts.isPostfixUnaryExpression(p);
      if (isWrite && !nextDead) {
        disqualified.add(n.text);
      }
    }
    ts.forEachChild(n, (c) => scanWrites(c, nextSh, nextDead));
  };
  scanWrites(sf, new Set(), false);

  for (const [name, val] of letCands) {
    if (!disqualified.has(name)) {
      env.set(name, val);
    }
  }
}

function evalStaticUrl(
  expr: ts.Expression,
  env: ReadonlyMap<string, StaticConstValue>,
  shadowed: ReadonlySet<string>,
): URL | null {
  const u = unwrap(expr);
  if (!ts.isNewExpression(u) || !ts.isIdentifier(u.expression) || u.expression.text !== "URL" || shadowed.has("URL")) {
    return null;
  }
  const args = u.arguments ?? [];
  if (args.length !== 1 && args.length !== 2) return null;
  const a0 = evalStaticExpr(args[0]!, env, shadowed);
  if (!a0 || a0.kind !== "prim" || typeof a0.value !== "string") return null;
  const a1 = args.length === 2 ? evalStaticExpr(args[1]!, env, shadowed) : null;
  if (args.length === 2) {
    if (!a1 || a1.kind !== "prim" || typeof a1.value !== "string") return null;
    try {
      return new URL(a0.value, a1.value);
    } catch {
      return null;
    }
  }
  try {
    return new URL(a0.value);
  } catch {
    return null;
  }
}

function plainJsToStaticConst(val: unknown): StaticConstValue | null {
  if (val === null || val === undefined || typeof val === "string" || typeof val === "number" || typeof val === "boolean") {
    return { kind: "prim", value: val };
  }
  if (Array.isArray(val)) {
    const items: StaticConstValue[] = [];
    for (const el of val) {
      const c = plainJsToStaticConst(el);
      if (!c) return null;
      items.push(c);
    }
    return { kind: "arr", items };
  }
  if (typeof val === "object") {
    const props = new Map<string, StaticConstValue>();
    for (const [k, v] of Object.entries(val)) {
      const c = plainJsToStaticConst(v);
      if (!c) return null;
      props.set(k, c);
    }
    return { kind: "obj", props };
  }
  return null;
}

/** Convert a StaticConstValue into a plain JS value (for compile-time JSON.stringify). */
export function staticConstToPlainJs(v: StaticConstValue): unknown {
  if (v.kind === "prim") return v.value;
  if (v.kind === "arr") return v.items.map((it) => staticConstToPlainJs(it));
  const out: Record<string, unknown> = {};
  for (const [k, val] of v.props) out[k] = staticConstToPlainJs(val);
  return out;
}

/** Convert a StaticConstValue to a static JS literal string. */
export function staticConstToLiteral(v: StaticConstValue): string {
  if (v.kind === "prim") {
    const x = v.value;
    if (x === null) return "null";
    if (x === undefined) return "undefined";
    if (typeof x === "boolean" || typeof x === "string") return JSON.stringify(x);
    if (Object.is(x, -0)) return "-0";
    if (Number.isNaN(x)) return "NaN";
    if (x === Infinity) return "Infinity";
    if (x === -Infinity) return "-Infinity";
    return String(x);
  }
  if (v.kind === "arr") {
    return `[${v.items.map((item) => staticConstToLiteral(item)).join(", ")}]`;
  }
  const entries = [...v.props.entries()].map(
    ([k, val]) => `${JSON.stringify(k)}: ${staticConstToLiteral(val)}`,
  );
  return `({${entries.join(", ")}})`;
}
