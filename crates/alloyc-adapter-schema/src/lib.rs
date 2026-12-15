pub mod closed_fn;
pub mod codegen;
pub mod ir;
mod static_valibot;
mod static_zod;

use crate::codegen::{
    emit_alloykit_compiled_parser, emit_arktype_parser, emit_json_parser, emit_json_schema_expr,
    emit_stringify, emit_valibot_parser, emit_valibot_parser_shared, emit_yup_parser,
    emit_zod_parser, emit_zod_parser_shared, VALIBOT_SHARED_HELPERS, ZOD_PRETTIFY_HELPER,
    ZOD_SHARED_HELPERS,
};
use crate::ir::SchemaIr;
use alloyc_adapter::{
    AdapterContext, AdapterResult, BundleAdapter, Diagnostic, DiscoveredSymbol, ExportOrigin,
};
use alloyc_mir::{push_binding_names_filtered, push_one_stmt_decl_names_filtered as push_stmt_decl_names_filtered, unwrap_parens, ScopeStack, TextEdit};
use oxc_ast::ast::{
    BinaryExpression, BindingPattern, CallExpression, Expression, Program, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use oxc_syntax::operator::BinaryOperator;
#[cfg(feature = "quickjs")]
use rquickjs::{Context, Runtime};
use rustc_hash::{FxHashMap, FxHashSet};
#[cfg(feature = "quickjs")]
use std::cell::RefCell;
#[cfg(feature = "quickjs")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "quickjs")]
use std::sync::{Arc, OnceLock};
#[cfg(feature = "quickjs")]
use std::time::Instant;
use thiserror::Error;

/// Typed errors emitted while sandboxing and decoding schema definitions inside QuickJS.
#[derive(Debug, Error)]
pub enum SchemaEvalError {
    #[cfg(feature = "quickjs")]
    #[error("quickjs runtime init failed: {0}")]
    RuntimeInit(#[source] rquickjs::Error),
    #[cfg(feature = "quickjs")]
    #[error("quickjs context init failed: {0}")]
    ContextInit(#[source] rquickjs::Error),
    #[cfg(feature = "quickjs")]
    #[error("quickjs inspector bootstrap failed: {0}")]
    Bootstrap(#[source] rquickjs::Error),
    #[cfg(feature = "quickjs")]
    #[error("quickjs eval failed: {0}")]
    Eval(#[source] rquickjs::Error),
    #[cfg(not(feature = "quickjs"))]
    #[error("quickjs sandbox unavailable in this build (pure-Rust static extractors active)")]
    Unavailable,
    #[error("schema IR decode failed: {0}")]
    IrDecode(#[from] serde_json::Error),
}

#[derive(Debug)]
pub struct SchemaAdapter;

pub type ZodAdapter = SchemaAdapter;

const SCHEMA_INSPECTOR_JS: &str = r#"
function __ak_is_identity_fn(fn) {
  if (typeof fn !== "function") return false;
  const src = String(fn).replace(/\/\*[\s\S]*?\*\//g, "").replace(/\/\/[^\n]*/g, "").trim();
  const arrow = src.match(/^(?:\(\s*([A-Za-z_$][\w$]*)\s*\)|([A-Za-z_$][\w$]*))\s*=>\s*(?:\{\s*return\s+([A-Za-z_$][\w$]*)\s*;?\s*\}|\(?\s*([A-Za-z_$][\w$]*)\s*\)?)$/);
  if (arrow) {
    const p = arrow[1] || arrow[2];
    const r = arrow[3] || arrow[4];
    return p === r;
  }
  const fnExpr = src.match(/^function(?:\s+[A-Za-z_$][\w$]*)?\s*\(\s*([A-Za-z_$][\w$]*)\s*\)\s*\{\s*return\s+([A-Za-z_$][\w$]*)\s*;?\s*\}$/);
  if (fnExpr) return fnExpr[1] === fnExpr[2];
  return false;
}

function __ak_classify_str_tx(fn) {
  if (typeof fn !== "function") return null;
  const src = String(fn).replace(/\s+/g, "");
  if (src.includes(".trim()")) return "trim";
  if (src.includes(".trimStart()")) return "trim_start";
  if (src.includes(".trimEnd()")) return "trim_end";
  if (src.includes(".toLowerCase()")) return "to_lower";
  if (src.includes(".toUpperCase()")) return "to_upper";
  return null;
}

function __ak_make_literal(val, msg) {
  if (typeof val === "number") {
    if (val === Infinity) return { kind: "literal", value: null, special: "Infinity", msg: msg ?? null };
    if (val === -Infinity) return { kind: "literal", value: null, special: "-Infinity", msg: msg ?? null };
    if (Number.isNaN(val)) return null;
    return { kind: "literal", value: val, msg: msg ?? null };
  }
  if (typeof val === "string" || typeof val === "boolean" || val === null) {
    return { kind: "literal", value: val, msg: msg ?? null };
  }
  return null;
}

function __ak_is_json_const(v) {
  if (v === null || typeof v === "string" || typeof v === "boolean") return true;
  if (typeof v === "number") return Number.isFinite(v);
  if (Array.isArray(v)) return v.every(__ak_is_json_const);
  if (typeof v === "object") {
    const proto = Object.getPrototypeOf(v);
    if (proto !== Object.prototype && proto !== null) return false;
    return Object.keys(v).every(k => __ak_is_json_const(v[k]));
  }
  return false;
}

function __ak_deep_eq(a, b) {
  if (Object.is(a, b)) return true;
  if (typeof a !== typeof b || a === null || b === null) return false;
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) if (!__ak_deep_eq(a[i], b[i])) return false;
    return true;
  }
  if (typeof a === "object") {
    if (Array.isArray(b)) return false;
    const ka = Object.keys(a), kb = Object.keys(b);
    if (ka.length !== kb.length) return false;
    for (const k of ka) {
      if (!Object.prototype.hasOwnProperty.call(b, k) || !__ak_deep_eq(a[k], b[k])) return false;
    }
    return true;
  }
  return false;
}

function __ak_extract_static_const(fn) {
  const trap = new Proxy({}, {
    get() { throw new Error("__ak_dynamic_ctx"); },
    has() { throw new Error("__ak_dynamic_ctx"); },
    ownKeys() { throw new Error("__ak_dynamic_ctx"); }
  });
  let v1, v2;
  try {
    v1 = fn(trap);
    v2 = fn(trap);
  } catch (_) {
    return { ok: false, reason: "dynamic_default" };
  }
  if (!__ak_is_json_const(v1) || !__ak_is_json_const(v2)) return { ok: false, reason: "non_json_default" };
  if (!__ak_deep_eq(v1, v2)) return { ok: false, reason: "impure_default" };
  return { ok: true, value: v1 };
}

function __ak_has_checks(def) {
  return Array.isArray(def.checks) && def.checks.length > 0;
}

function __ak_is_zod_obj(s) {
  if (!s || typeof s !== "object") return false;
  const def = (s._zod && s._zod.def) || s._def || s.def;
  return !!(def && typeof def === "object" && (typeof def.type === "string" || typeof def.typeName === "string"));
}

function __ak_is_valibot_obj(s) {
  return !!(s && typeof s === "object" && s.kind === "schema" && typeof s.type === "string");
}

function __ak_inspect_zod(s, seen, ctx) {
  if (!s || typeof s !== "object") return null;
  const def = (s._zod && s._zod.def) || s._def || s.def;
  if (!def || typeof def !== "object") return null;
  const t = def.type || def.typeName;
  const setReason = (r) => { if (ctx && !ctx.reason) ctx.reason = r; };

  if (t === "lazy" || t === "ZodLazy") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    if (seen.has(s)) {
      const entry = seen.get(s);
      entry.used = true;
      return { kind: "rec_ref", id: entry.id };
    }
    const getter = def.getter;
    if (typeof getter !== "function") { setReason("lazy"); return null; }
    const id = seen.size;
    const entry = { id, used: false };
    seen.set(s, entry);
    let target;
    try { target = getter(); } catch (_) { seen.delete(s); setReason("lazy"); return null; }
    const body = __ak_inspect_zod(target, seen, ctx);
    seen.delete(s);
    if (!body) { setReason("lazy"); return null; }
    return entry.used ? { kind: "rec", id, body } : body;
  }

  if (t === "string" || t === "ZodString") {
    const steps = [];
    const pushStrFormat = (fmt, cd) => {
      if (fmt === "email") { steps.push({ op: "email" }); return true; }
      if (fmt === "url") { steps.push({ op: "url" }); return true; }
      if (fmt === "uuid" || fmt === "guid") { steps.push({ op: "uuid" }); return true; }
      if (fmt === "starts_with" && typeof cd.prefix === "string") { steps.push({ op: "starts_with", prefix: cd.prefix }); return true; }
      if (fmt === "ends_with" && typeof cd.suffix === "string") { steps.push({ op: "ends_with", suffix: cd.suffix }); return true; }
      if (fmt === "includes" && typeof cd.includes === "string") { steps.push({ op: "includes", needle: cd.includes }); return true; }
      if (cd.pattern instanceof RegExp) {
        steps.push({ op: "regex", pattern: cd.pattern.source, flags: cd.pattern.flags || "" });
        return true;
      }
      return false;
    };
    if (def.format) {
      if (!pushStrFormat(def.format, def)) { setReason("string_format"); return null; }
    }
    const checks = def.checks || [];
    for (const c of checks) {
      const cd = (c && c._zod && c._zod.def) || c;
      if (!cd) continue;
      if (cd.check === "min_length" || cd.kind === "min") {
        const n = cd.minimum ?? cd.value;
        if (typeof n !== "number") { setReason("string_check"); return null; }
        steps.push({ op: "min", n });
      } else if (cd.check === "max_length" || cd.kind === "max") {
        const n = cd.maximum ?? cd.value;
        if (typeof n !== "number") { setReason("string_check"); return null; }
        steps.push({ op: "max", n });
      } else if (cd.check === "length_equals" || cd.kind === "length") {
        const n = cd.length ?? cd.value;
        if (typeof n !== "number") { setReason("string_check"); return null; }
        steps.push({ op: "length", n });
      } else if (cd.check === "string_format") {
        if (!pushStrFormat(cd.format, cd)) { setReason("string_format"); return null; }
      } else if (cd.check === "overwrite") {
        const op = __ak_classify_str_tx(cd.tx);
        if (!op) { setReason("overwrite"); return null; }
        steps.push({ op });
      } else if (cd.kind === "email") steps.push({ op: "email" });
      else if (cd.kind === "url") steps.push({ op: "url" });
      else if (cd.kind === "uuid") steps.push({ op: "uuid" });
      else if (cd.kind === "startsWith" && typeof cd.value === "string") steps.push({ op: "starts_with", prefix: cd.value });
      else if (cd.kind === "endsWith" && typeof cd.value === "string") steps.push({ op: "ends_with", suffix: cd.value });
      else if (cd.kind === "includes" && typeof cd.value === "string") steps.push({ op: "includes", needle: cd.value });
      else if (cd.kind === "regex" && cd.regex instanceof RegExp) steps.push({ op: "regex", pattern: cd.regex.source, flags: cd.regex.flags || "" });
      else if (cd.kind === "trim") steps.push({ op: "trim" });
      else if (cd.kind === "toLowerCase") steps.push({ op: "to_lower" });
      else if (cd.kind === "toUpperCase") steps.push({ op: "to_upper" });
      else if (cd.check === "custom" || cd.check === "super_refine") { setReason("refine"); return null; }
      else { setReason("string_check"); return null; }
    }
    return { kind: "string", coerce: !!def.coerce, steps };
  }
  if (t === "number" || t === "ZodNumber" || t === "int") {
    let isInt = false;
    let min = null, min_exclusive = false, max = null, max_exclusive = false, multiple_of = null;
    const clampMin = (v, excl) => {
      if (min === null || v > min || (v === min && excl)) { min = v; min_exclusive = !!excl; }
    };
    const clampMax = (v, excl) => {
      if (max === null || v < max || (v === max && excl)) { max = v; max_exclusive = !!excl; }
    };
    const applyNumFmt = (fmt) => {
      if (fmt === "safeint") { isInt = true; clampMin(-9007199254740991, false); clampMax(9007199254740991, false); return true; }
      if (fmt === "int32") { isInt = true; clampMin(-2147483648, false); clampMax(2147483647, false); return true; }
      if (fmt === "uint32") { isInt = true; clampMin(0, false); clampMax(4294967295, false); return true; }
      if (fmt === "float32") { clampMin(-3.4028234663852886e+38, false); clampMax(3.4028234663852886e+38, false); return true; }
      if (fmt === "float64") { return true; }
      return false;
    };
    if (t === "int") {
      if (def.format) { if (!applyNumFmt(def.format)) { setReason("number_format"); return null; } }
      else { applyNumFmt("safeint"); }
    } else if (def.format) {
      if (!applyNumFmt(def.format)) { setReason("number_format"); return null; }
    }
    const checks = def.checks || [];
    for (const c of checks) {
      const cd = (c && c._zod && c._zod.def) || c;
      if (!cd) continue;
      if (cd.check === "number_format") {
        if (!applyNumFmt(cd.format)) { setReason("number_format"); return null; }
      } else if (cd.kind === "int") { isInt = true; }
      else if (cd.kind === "finite") { /* already enforced */ }
      else if (cd.check === "greater_than") clampMin(cd.value, cd.inclusive === false);
      else if (cd.check === "less_than") clampMax(cd.value, cd.inclusive === false);
      else if (cd.kind === "min") clampMin(cd.value, cd.inclusive === false);
      else if (cd.kind === "max") clampMax(cd.value, cd.inclusive === false);
      else if (cd.check === "multiple_of" || cd.kind === "multipleOf") {
        if (multiple_of !== null || typeof cd.value !== "number" || cd.value <= 0) { setReason("multiple_of"); return null; }
        multiple_of = cd.value;
      } else if (cd.check === "custom" || cd.check === "super_refine") { setReason("refine"); return null; }
      else { setReason("number_check"); return null; }
    }
    const multiple_of_mode = s._zod ? "zod_v4" : "zod_v3";
    return { kind: "number", coerce: !!def.coerce, int: isInt, finite: true, min, min_exclusive, max, max_exclusive, multiple_of, multiple_of_mode };
  }
  if (t === "boolean" || t === "ZodBoolean") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    return { kind: "boolean", coerce: !!def.coerce };
  }
  if (t === "date" || t === "ZodDate") {
    let min_ms = null, max_ms = null;
    for (const c of (def.checks || [])) {
      const cd = (c && c._zod && c._zod.def) || c;
      if (!cd) continue;
      if (cd.check === "greater_than" && cd.inclusive !== false && (cd.value instanceof Date || typeof cd.value === "number")) {
        const ms = cd.value instanceof Date ? cd.value.getTime() : cd.value;
        min_ms = min_ms === null ? ms : Math.max(min_ms, ms);
      } else if (cd.check === "less_than" && cd.inclusive !== false && (cd.value instanceof Date || typeof cd.value === "number")) {
        const ms = cd.value instanceof Date ? cd.value.getTime() : cd.value;
        max_ms = max_ms === null ? ms : Math.min(max_ms, ms);
      } else { setReason("date_check"); return null; }
    }
    return { kind: "date", coerce: !!def.coerce, min_ms, max_ms };
  }
  if (t === "null" || t === "ZodNull") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    return { kind: "null" };
  }
  if (t === "undefined" || t === "ZodUndefined") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    return { kind: "undefined" };
  }
  if (t === "never" || t === "ZodNever") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    return { kind: "never" };
  }
  if (t === "enum" || t === "ZodEnum" || t === "ZodNativeEnum") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const vals = Array.isArray(def.values) ? def.values : (def.entries ? Object.values(def.entries) : null);
    if (!vals || !vals.every(v => typeof v === "string")) { setReason("enum"); return null; }
    return { kind: "enum", values: vals };
  }
  if (t === "literal" || t === "ZodLiteral") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    if (Array.isArray(def.values) && def.values.length > 1) {
      if (def.values.every(v => typeof v === "string")) return { kind: "enum", values: def.values };
      const opts = [];
      for (const v of def.values) {
        const lit = __ak_make_literal(v, null);
        if (lit) { opts.push(lit); }
        else { setReason("literal"); return null; }
      }
      return { kind: "union", options: opts, discriminator: null, msg: s._zod ? "Invalid input" : null };
    }
    const val = "value" in def ? def.value : (Array.isArray(def.values) && def.values.length === 1 ? def.values[0] : undefined);
    const lit = __ak_make_literal(val, null);
    if (lit) return lit;
    setReason("literal");
    return null;
  }
  if (t === "optional" || t === "ZodOptional") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    if (!inner) return null;
    const traits = s._zod && s._zod.traits;
    const isExact = !!(
      (traits && typeof traits.has === "function" && (traits.has("$ZodExactOptional") || traits.has("ZodExactOptional")))
      || (s._zod && s._zod.constr && s._zod.constr.name === "ZodExactOptional")
    );
    return isExact ? { kind: "exact_optional", inner } : { kind: "optional", inner };
  }
  if (t === "nullable" || t === "ZodNullable") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    return inner ? { kind: "nullable", inner } : null;
  }
  if (t === "nonoptional") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    return inner ? { kind: "non_optional", inner } : null;
  }
  if (t === "readonly" || t === "ZodReadonly") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    return inner ? { kind: "readonly", inner } : null;
  }
  if (t === "ZodBranded") {
    return __ak_inspect_zod(def.type, seen, ctx);
  }
  if (t === "default" || t === "ZodDefault") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    if (!inner) return null;
    const extracted = __ak_extract_static_const(
      typeof def.defaultValue === "function" ? def.defaultValue : () => def.defaultValue
    );
    if (!extracted.ok) { setReason(extracted.reason); return null; }
    return { kind: "default", inner, default_value: extracted.value };
  }
  if (t === "prefault") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    if (!inner) return null;
    const extracted = __ak_extract_static_const(
      typeof def.defaultValue === "function" ? def.defaultValue : () => def.defaultValue
    );
    if (!extracted.ok) { setReason(extracted.reason); return null; }
    return { kind: "prefault", inner, default_value: extracted.value };
  }
  if (t === "catch" || t === "ZodCatch") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    if (!inner) return null;
    if (typeof def.catchValue !== "function") { setReason("catch"); return null; }
    const extracted = __ak_extract_static_const(def.catchValue);
    if (!extracted.ok) { setReason(extracted.reason); return null; }
    return { kind: "catch", inner, fallback_value: extracted.value };
  }
  if (t === "pipe" || t === "ZodPipeline") {
    if (__ak_has_checks(def) || def.reverseTransform) { setReason(def.reverseTransform ? "codec" : "refine"); return null; }
    const outDef = def.out && ((def.out._zod && def.out._zod.def) || def.out._def || def.out.def);
    if (outDef && outDef.type === "transform") {
      if (!__ak_has_checks(outDef) && __ak_is_identity_fn(outDef.transform)) {
        return __ak_inspect_zod(def.in, seen, ctx);
      }
      setReason("transform");
      return null;
    }
    const inIr = __ak_inspect_zod(def.in, seen, ctx);
    const outIr = __ak_inspect_zod(def.out, seen, ctx);
    return (inIr && outIr) ? { kind: "pipe", input: inIr, output: outIr } : null;
  }
  if (t === "ZodEffects") {
    if (def.effect && def.effect.type === "transform" && __ak_is_identity_fn(def.effect.transform)) {
      return __ak_inspect_zod(def.schema, seen, ctx);
    }
    setReason(def.effect && def.effect.type === "refinement" ? "refine" : "transform");
    return null;
  }
  if (t === "array" || t === "ZodArray") {
    let min = null, max = null, exact_len = null;
    if (def.minLength && typeof def.minLength.value === "number") min = def.minLength.value;
    if (def.maxLength && typeof def.maxLength.value === "number") max = def.maxLength.value;
    if (def.exactLength && typeof def.exactLength.value === "number") exact_len = def.exactLength.value;
    for (const c of (def.checks || [])) {
      const cd = (c && c._zod && c._zod.def) || c;
      if (!cd) continue;
      if (cd.check === "min_length" && typeof cd.minimum === "number") min = min === null ? cd.minimum : Math.max(min, cd.minimum);
      else if (cd.check === "max_length" && typeof cd.maximum === "number") max = max === null ? cd.maximum : Math.min(max, cd.maximum);
      else if (cd.check === "length_equals" && typeof cd.length === "number") exact_len = cd.length;
      else if (cd.check === "custom" || cd.check === "super_refine") { setReason("refine"); return null; }
      else { setReason("array_check"); return null; }
    }
    const el = __ak_inspect_zod(def.element || def.type, seen, ctx);
    return el ? { kind: "array", element: el, min, max, exact_len } : null;
  }
  if (t === "tuple" || t === "ZodTuple") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const items = [];
    for (const it of (def.items || [])) {
      const sub = __ak_inspect_zod(it, seen, ctx);
      if (!sub) return null;
      items.push(sub);
    }
    let rest = null;
    if (def.rest) {
      rest = __ak_inspect_zod(def.rest, seen, ctx);
      if (!rest) return null;
    }
    return { kind: "tuple", items, rest };
  }
  if (t === "object" || t === "ZodObject") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const shape = typeof def.shape === "function" ? def.shape() : def.shape;
    if (!shape || typeof shape !== "object") { setReason("object"); return null; }
    const catchallDef = def.catchall && ((def.catchall._zod && def.catchall._zod.def) || def.catchall._def);
    let mode = "strip";
    let catchall = null;
    if (def.unknownKeys === "strict" || (catchallDef && (catchallDef.type === "never" || catchallDef.typeName === "ZodNever"))) {
      mode = "strict";
    } else if (def.unknownKeys === "passthrough" || (catchallDef && (catchallDef.type === "unknown" || catchallDef.type === "any" || catchallDef.typeName === "ZodUnknown" || catchallDef.typeName === "ZodAny"))) {
      mode = "passthrough";
    } else if (catchallDef) {
      catchall = __ak_inspect_zod(def.catchall, seen, ctx);
      if (!catchall) return null;
    }
    const fields = [];
    for (const k of Object.keys(shape)) {
      const sub = __ak_inspect_zod(shape[k], seen, ctx);
      if (!sub) return null;
      fields.push({ key: k, schema: sub });
    }
    return { kind: "object", fields, strict: mode === "strict", mode, catchall };
  }
  if (t === "record" || t === "ZodRecord") {
    if (__ak_has_checks(def) || def.mode === "loose" || def.partial) {
      setReason(__ak_has_checks(def) ? "refine" : "record_mode");
      return null;
    }
    let keyIr = null;
    if (def.keyType) {
      const k = __ak_inspect_zod(def.keyType, seen, ctx);
      if (!k) return null;
      if (k.kind === "string" && !k.coerce && (!k.steps || k.steps.length === 0)) {
        keyIr = null;
      } else if (k.kind === "string" || k.kind === "enum") {
        keyIr = k;
      } else {
        setReason("record_key");
        return null;
      }
    }
    const hasEnumerableKeys = !!(s._zod && !def.partial && def.keyType && def.keyType._zod && def.keyType._zod.values);
    if (hasEnumerableKeys && (!keyIr || keyIr.kind !== "enum")) {
      setReason("record_key");
      return null;
    }
    const vIr = __ak_inspect_zod(def.valueType, seen, ctx);
    return vIr ? { kind: "record", value: vIr, key: keyIr, exhaustive: hasEnumerableKeys } : null;
  }
  if (t === "union" || t === "ZodUnion" || t === "ZodDiscriminatedUnion") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const traits = s._zod && s._zod.traits;
    if (
      (traits && typeof traits.has === "function" && (traits.has("$ZodXor") || traits.has("ZodXor")))
      || (def.inclusive === false && !def.discriminator)
    ) {
      setReason("xor");
      return null;
    }
    const opts = [];
    const list = def.options || [];
    for (const o of list) {
      const sub = __ak_inspect_zod(o, seen, ctx);
      if (!sub) return null;
      opts.push(sub);
    }
    return opts.length ? { kind: "union", options: opts, discriminator: typeof def.discriminator === "string" ? def.discriminator : null, msg: s._zod ? "Invalid input" : null } : null;
  }
  if (t === "intersection" || t === "ZodIntersection") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const left = __ak_inspect_zod(def.left, seen, ctx);
    const right = __ak_inspect_zod(def.right, seen, ctx);
    return (left && right) ? { kind: "intersection", left, right, allow_peer_keys: true } : null;
  }
  if (t === "any" || t === "unknown" || t === "ZodAny" || t === "ZodUnknown") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    return { kind: "any" };
  }
  setReason(String(t || "unsupported"));
  return null;
}

function __ak_apply_valibot_trailing(base, actions, seen, ctx) {
  let cur = base;
  for (let i = 0; i < actions.length; i++) {
    const act = actions[i];
    if (!act || typeof act !== "object") { if (ctx && !ctx.reason) ctx.reason = "pipe"; return null; }
    if (act.kind === "metadata") continue;
    if (act.kind === "schema") {
      const next = __ak_inspect_valibot(act, seen, ctx, false);
      if (!next) return null;
      cur = { kind: "pipe", input: cur, output: next };
      continue;
    }
    if (act.kind === "transformation" || !act.kind) {
      if (act.type === "brand" || act.type === "flavor") continue;
      if (act.type === "readonly") { cur = { kind: "readonly", inner: cur }; continue; }
      if (act.type === "to_number") {
        cur = { kind: "pipe", input: cur, output: { kind: "number", coerce: true, int: false, finite: false, min: null, min_exclusive: false, max: null, max_exclusive: false, multiple_of: null, multiple_of_mode: "exact_mod" } };
        continue;
      }
      if (act.type === "to_string") {
        cur = { kind: "pipe", input: cur, output: { kind: "string", coerce: true, steps: [] } };
        continue;
      }
      if (act.type === "to_boolean") {
        cur = { kind: "pipe", input: cur, output: { kind: "boolean", coerce: true } };
        continue;
      }
      if (act.type === "transform" && typeof act.operation === "function") {
        if (__ak_is_identity_fn(act.operation)) continue;
        cur = { kind: "custom_transform", inner: cur, transform_js: Function.prototype.toString.call(act.operation) };
        continue;
      }
      if (cur.kind === "string") {
        if (act.type === "trim") { cur.steps.push({ op: "trim" }); continue; }
        if (act.type === "trim_start") { cur.steps.push({ op: "trim_start" }); continue; }
        if (act.type === "trim_end") { cur.steps.push({ op: "trim_end" }); continue; }
        if (act.type === "to_lower_case") { cur.steps.push({ op: "to_lower" }); continue; }
        if (act.type === "to_upper_case") { cur.steps.push({ op: "to_upper" }); continue; }
      }
      if (act.kind === "transformation") {
        if (ctx && !ctx.reason) ctx.reason = String(act.type || "transform");
        return null;
      }
    }
    if (act.kind === "validation" || !act.kind) {
      const actMsg = act.message === undefined ? null : (typeof act.message === "string" ? act.message : undefined);
      if (actMsg === undefined) { if (ctx && !ctx.reason) ctx.reason = "dynamic_message"; return null; }
      if (act.type === "check" && typeof act.requirement === "function") {
        cur = { kind: "custom_check", inner: cur, predicate_js: Function.prototype.toString.call(act.requirement), msg: actMsg };
        continue;
      }
      if (cur.kind === "string") {
        if (act.type === "min_length" && typeof act.requirement === "number") { cur.steps.push({ op: "min", n: act.requirement, msg: actMsg }); continue; }
        if (act.type === "max_length" && typeof act.requirement === "number") { cur.steps.push({ op: "max", n: act.requirement, msg: actMsg }); continue; }
        if (act.type === "length" && typeof act.requirement === "number") { cur.steps.push({ op: "length", n: act.requirement, msg: actMsg }); continue; }
        if (act.type === "non_empty") { cur.steps.push({ op: "min", n: 1, msg: actMsg }); continue; }
        if (act.type === "starts_with" && typeof act.requirement === "string") { cur.steps.push({ op: "starts_with", prefix: act.requirement, msg: actMsg }); continue; }
        if (act.type === "ends_with" && typeof act.requirement === "string") { cur.steps.push({ op: "ends_with", suffix: act.requirement, msg: actMsg }); continue; }
        if (act.type === "includes" && typeof act.requirement === "string") { cur.steps.push({ op: "includes", needle: act.requirement, msg: actMsg }); continue; }
        if (act.type === "email") { cur.steps.push({ op: "email", msg: actMsg }); continue; }
        if (act.type === "url") { cur.steps.push({ op: "url", msg: actMsg }); continue; }
        if (act.type === "uuid") { cur.steps.push({ op: "uuid", msg: actMsg }); continue; }
        if (act.requirement instanceof RegExp) {
          cur.steps.push({ op: "regex", pattern: act.requirement.source, flags: act.requirement.flags || "", msg: actMsg });
          continue;
        }
      }
      if (actMsg !== null) { if (ctx && !ctx.reason) ctx.reason = "custom_message"; return null; }
      const numTarget = cur.kind === "number" ? cur : (cur.kind === "pipe" && cur.output && cur.output.kind === "number" ? cur.output : null);
      if (act.type === "integer" || act.type === "finite" || act.type === "min_value" || act.type === "max_value" || act.type === "gt_value" || act.type === "lt_value" || act.type === "multiple_of") {
        const nt = numTarget || { kind: "number", coerce: false, int: false, finite: false, min: null, min_exclusive: false, max: null, max_exclusive: false, multiple_of: null, multiple_of_mode: "exact_mod" };
        let ok = false;
        if (act.type === "integer") { nt.int = true; ok = true; }
        else if (act.type === "finite") { nt.finite = true; ok = true; }
        else if (act.type === "min_value" && typeof act.requirement === "number") {
          if (nt.min === null || act.requirement > nt.min) { nt.min = act.requirement; nt.min_exclusive = false; }
          ok = true;
        } else if (act.type === "max_value" && typeof act.requirement === "number") {
          if (nt.max === null || act.requirement < nt.max) { nt.max = act.requirement; nt.max_exclusive = false; }
          ok = true;
        } else if (act.type === "gt_value" && typeof act.requirement === "number") {
          if (nt.min === null || act.requirement >= nt.min) { nt.min = act.requirement; nt.min_exclusive = true; }
          ok = true;
        } else if (act.type === "lt_value" && typeof act.requirement === "number") {
          if (nt.max === null || act.requirement <= nt.max) { nt.max = act.requirement; nt.max_exclusive = true; }
          ok = true;
        } else if (act.type === "multiple_of" && typeof act.requirement === "number" && act.requirement > 0 && nt.multiple_of === null) {
          nt.multiple_of = act.requirement;
          nt.multiple_of_mode = "exact_mod";
          ok = true;
        }
        if (ok) {
          if (!numTarget) cur = { kind: "pipe", input: cur, output: nt };
          continue;
        }
      }
      if (cur.kind === "array") {
        if (act.type === "min_length" && typeof act.requirement === "number") { cur.min = cur.min === null ? act.requirement : Math.max(cur.min, act.requirement); continue; }
        if (act.type === "max_length" && typeof act.requirement === "number") { cur.max = cur.max === null ? act.requirement : Math.min(cur.max, act.requirement); continue; }
        if (act.type === "length" && typeof act.requirement === "number") { cur.exact_len = act.requirement; continue; }
        if (act.type === "non_empty") { cur.min = cur.min === null ? 1 : Math.max(cur.min, 1); continue; }
      }
      if (ctx && !ctx.reason) ctx.reason = String(act.type || "validation");
      return null;
    }
    if (ctx && !ctx.reason) ctx.reason = String(act.type || "pipe");
    return null;
  }
  return cur;
}

function __ak_collect_variant_opts(options, key, out) {
  for (const opt of (options || [])) {
    if (!opt || typeof opt !== "object" || opt.kind !== "schema") return false;
    if (opt.type === "variant" && opt.key === key && Array.isArray(opt.options)) {
      if (!__ak_collect_variant_opts(opt.options, key, out)) return false;
    } else {
      out.push(opt);
    }
  }
  return true;
}

function __ak_inspect_valibot(s, seen, ctx, skipFallback) {
  if (!s || typeof s !== "object" || s.kind !== "schema") return null;
  const setReason = (r) => { if (ctx && !ctx.reason) ctx.reason = r; };
  if (s.async) { setReason("async"); return null; }

  if (!skipFallback && Object.prototype.hasOwnProperty.call(s, "fallback")) {
    let fbVal;
    if (typeof s.fallback === "function") {
      const extracted = __ak_extract_static_const(s.fallback);
      if (!extracted.ok) { setReason(extracted.reason); return null; }
      fbVal = extracted.value;
    } else if (__ak_is_json_const(s.fallback)) {
      fbVal = s.fallback;
    } else {
      setReason("fallback");
      return null;
    }
    const inner = __ak_inspect_valibot(s, seen, ctx, true);
    return inner ? { kind: "catch", inner, fallback_value: fbVal } : null;
  }

  if (Array.isArray(s.pipe) && s.pipe.length > 0) {
    const base = __ak_inspect_valibot(s.pipe[0], seen, ctx, false);
    if (!base) return null;
    return __ak_apply_valibot_trailing(base, s.pipe.slice(1), seen, ctx);
  }
  switch (s.type) {
    case "lazy": {
      if (seen.has(s)) {
        const entry = seen.get(s);
        entry.used = true;
        return { kind: "rec_ref", id: entry.id };
      }
      if (typeof s.getter !== "function") { setReason("lazy"); return null; }
      const id = seen.size;
      const entry = { id, used: false };
      seen.set(s, entry);
      let target;
      try { target = s.getter(); } catch (_) { seen.delete(s); setReason("lazy"); return null; }
      const body = __ak_inspect_valibot(target, seen, ctx, false);
      seen.delete(s);
      if (!body) { setReason("lazy"); return null; }
      return entry.used ? { kind: "rec", id, body } : body;
    }
    case "string": {
      const m = s.message === undefined ? null : (typeof s.message === "string" ? s.message : undefined);
      if (m === undefined) { setReason("dynamic_message"); return null; }
      return { kind: "string", coerce: false, steps: [], msg: m };
    }
    case "number": {
      const m = s.message === undefined ? null : (typeof s.message === "string" ? s.message : undefined);
      if (m === undefined) { setReason("dynamic_message"); return null; }
      return { kind: "number", coerce: false, int: false, finite: false, min: null, min_exclusive: false, max: null, max_exclusive: false, multiple_of: null, multiple_of_mode: "exact_mod", msg: m };
    }
    case "boolean": {
      const m = s.message === undefined ? null : (typeof s.message === "string" ? s.message : undefined);
      if (m === undefined) { setReason("dynamic_message"); return null; }
      return { kind: "boolean", coerce: false, msg: m };
    }
    case "date": return { kind: "date", coerce: false, min_ms: null, max_ms: null };
    case "null": return { kind: "null" };
    case "undefined": return { kind: "undefined" };
    case "never": return { kind: "never" };
    case "any":
    case "unknown": return { kind: "any" };
    case "custom": {
      if (typeof s.check !== "function") { setReason("custom"); return null; }
      const m = s.message === undefined ? null : (typeof s.message === "string" ? s.message : undefined);
      if (m === undefined) { setReason("dynamic_message"); return null; }
      return { kind: "custom_check", inner: { kind: "any" }, predicate_js: Function.prototype.toString.call(s.check), msg: m };
    }
    case "literal": {
      const m = s.message === undefined ? null : (typeof s.message === "string" ? s.message : undefined);
      if (m === undefined) { setReason("dynamic_message"); return null; }
      const lit = __ak_make_literal(s.literal, m);
      if (lit) return lit;
      setReason("literal");
      return null;
    }
    case "picklist": {
      const m = s.message === undefined ? null : (typeof s.message === "string" ? s.message : undefined);
      if (m === undefined) { setReason("dynamic_message"); return null; }
      if (Array.isArray(s.options) && s.options.every(v => typeof v === "string")) {
        return { kind: "enum", values: s.options, msg: m };
      }
      setReason("picklist");
      return null;
    }
    case "optional":
    case "exact_optional": {
      const inner = __ak_inspect_valibot(s.wrapped, seen, ctx, false);
      if (!inner) return null;
      if (Object.prototype.hasOwnProperty.call(s, "default") && s.default !== undefined) {
        if (s.type === "exact_optional") { setReason("exact_optional_default"); return null; }
        if (typeof s.default === "function") {
          const extracted = __ak_extract_static_const(s.default);
          if (!extracted.ok) { setReason(extracted.reason); return null; }
          return { kind: "default", inner, default_value: extracted.value };
        }
        if (__ak_is_json_const(s.default)) {
          return { kind: "default", inner, default_value: s.default };
        }
        setReason("default");
        return null;
      }
      return s.type === "exact_optional" ? { kind: "exact_optional", inner } : { kind: "optional", inner };
    }
    case "nullable": {
      if (Object.prototype.hasOwnProperty.call(s, "default") && s.default !== undefined) { setReason("nullable_default"); return null; }
      const inner = __ak_inspect_valibot(s.wrapped, seen, ctx, false);
      return inner ? { kind: "nullable", inner } : null;
    }
    case "nullish": {
      if (Object.prototype.hasOwnProperty.call(s, "default") && s.default !== undefined) { setReason("nullish_default"); return null; }
      const inner = __ak_inspect_valibot(s.wrapped, seen, ctx, false);
      return inner ? { kind: "optional", inner: { kind: "nullable", inner } } : null;
    }
    case "array": {
      const el = __ak_inspect_valibot(s.item, seen, ctx, false);
      return el ? { kind: "array", element: el, min: null, max: null, exact_len: null } : null;
    }
    case "tuple":
    case "tuple_with_rest": {
      const items = [];
      for (const it of (s.items || [])) {
        const sub = __ak_inspect_valibot(it, seen, ctx, false);
        if (!sub) return null;
        items.push(sub);
      }
      let rest = null;
      if (s.rest) {
        rest = __ak_inspect_valibot(s.rest, seen, ctx, false);
        if (!rest) return null;
      }
      return { kind: "tuple", items, rest };
    }
    case "object":
    case "strict_object":
    case "loose_object":
    case "object_with_rest": {
      if (!s.entries || typeof s.entries !== "object") { setReason("object"); return null; }
      const fields = [];
      for (const k of Object.keys(s.entries)) {
        const sub = __ak_inspect_valibot(s.entries[k], seen, ctx, false);
        if (!sub) return null;
        fields.push({ key: k, schema: sub });
      }
      const mode = s.type === "strict_object" ? "strict" : (s.type === "loose_object" ? "passthrough" : "strip");
      let catchall = null;
      if (s.type === "object_with_rest" && s.rest) {
        catchall = __ak_inspect_valibot(s.rest, seen, ctx, false);
        if (!catchall) return null;
      }
      return { kind: "object", fields, strict: mode === "strict", mode, catchall };
    }
    case "record": {
      let keyIr = null;
      if (s.key) {
        const k = __ak_inspect_valibot(s.key, seen, ctx, false);
        if (!k) return null;
        if (k.kind === "string" && !k.coerce && (!k.steps || k.steps.length === 0)) {
          keyIr = null;
        } else if (k.kind === "string" || k.kind === "enum") {
          keyIr = k;
        } else {
          setReason("record_key");
          return null;
        }
      }
      const vIr = __ak_inspect_valibot(s.value, seen, ctx, false);
      return vIr ? { kind: "record", value: vIr, key: keyIr, exhaustive: false } : null;
    }
    case "union": {
      const opts = [];
      for (const o of (s.options || [])) {
        const sub = __ak_inspect_valibot(o, seen, ctx, false);
        if (!sub) return null;
        opts.push(sub);
      }
      return opts.length ? { kind: "union", options: opts, discriminator: null } : null;
    }
    case "variant": {
      if (typeof s.key !== "string") { setReason("variant"); return null; }
      const flat = [];
      if (!__ak_collect_variant_opts(s.options, s.key, flat)) { setReason("variant"); return null; }
      const opts = [];
      for (const o of flat) {
        const sub = __ak_inspect_valibot(o, seen, ctx, false);
        if (!sub) return null;
        opts.push(sub);
      }
      return opts.length ? { kind: "union", options: opts, discriminator: s.key } : null;
    }
    case "intersect": {
      const list = s.options || [];
      if (!list.length) { setReason("intersect"); return null; }
      let acc = __ak_inspect_valibot(list[0], seen, ctx, false);
      if (!acc) return null;
      for (let i = 1; i < list.length; i++) {
        const right = __ak_inspect_valibot(list[i], seen, ctx, false);
        if (!right) return null;
        acc = { kind: "intersection", left: acc, right, allow_peer_keys: false };
      }
      return acc;
    }
    default:
      setReason(String(s.type || "unsupported"));
      return null;
  }
}

function __ak_is_arktype_obj(s) {
  if (!s || (typeof s !== "function" && typeof s !== "object")) return false;
  const node = (s.internal && typeof s.internal === "object" && typeof s.internal.kind === "string") ? s.internal : s;
  if (!node || typeof node.kind !== "string" || !node.inner || typeof node.inner !== "object") return false;
  if (node[" arkKind"] === "root" || s[" arkKind"] === "root") return true;
  return typeof s === "function" && typeof s.allows === "function" && typeof s.assert === "function";
}

function __ak_unwrap_ark_node(s) {
  if (!s || (typeof s !== "function" && typeof s !== "object")) return null;
  if (s.internal && typeof s.internal === "object" && typeof s.internal.kind === "string" && s.internal.inner) return s.internal;
  if (typeof s.kind === "string" && s.inner && typeof s.inner === "object") return s;
  return null;
}

function __ak_inspect_arktype(s, seen, ctx) {
  const setReason = (r) => { if (ctx && !ctx.reason) ctx.reason = r; };
  const node = __ak_unwrap_ark_node(s);
  if (!node) { setReason("arktype_node"); return null; }
  if (ctx && ctx.isArkV3 === undefined) {
    ctx.isArkV3 = typeof node.tApply === "function" && typeof node.traverseApply !== "function";
  }
  if (seen.has(node)) { setReason("arktype_recursive"); return null; }
  seen.add(node);
  try {
    const inner = node.inner;
    switch (node.kind) {
      case "domain": {
        const d = inner.domain;
        if (d === "string") return { kind: "string", coerce: false, steps: [] };
        if (d === "number") return { kind: "number", coerce: false, int: false, finite: true, min: null, min_exclusive: false, max: null, max_exclusive: false, multiple_of: null, multiple_of_mode: "exact_mod" };
        if (d === "boolean") return { kind: "boolean", coerce: false };
        if (d === "null") return { kind: "null" };
        if (d === "undefined") return { kind: "undefined" };
        if (d === "object") return { kind: "object", fields: [], strict: false, mode: "passthrough", catchall: null, preserve_descriptors: true };
        setReason("ark_domain_" + String(d));
        return null;
      }
      case "unit": {
        const u = inner.unit;
        if (u === undefined) return { kind: "undefined" };
        const lit = __ak_make_literal(u, null);
        if (lit) return lit;
        setReason("ark_unit");
        return null;
      }
      case "proto": {
        if (inner.proto === Array) return { kind: "array", element: { kind: "any" }, min: null, max: null, exact_len: null };
        if (inner.proto === Date) return { kind: "date", coerce: false, min_ms: null, max_ms: null };
        setReason("ark_proto");
        return null;
      }
      case "union": {
        const branches = inner.branches;
        if (!Array.isArray(branches) || !branches.length) { setReason("ark_union"); return null; }
        const opts = [];
        for (const b of branches) {
          const sub = __ak_inspect_arktype(b, seen, ctx);
          if (!sub) return null;
          opts.push(sub);
        }
        // Auto-detect discriminator if all branches are objects with a common unique string literal key
        let disc = null;
        if (opts.length >= 2 && opts.every(o => o.kind === "object" && Array.isArray(o.fields))) {
          const firstLitKeys = opts[0].fields
            .filter(f => f.schema && f.schema.kind === "literal" && typeof f.schema.value === "string")
            .map(f => f.key);
          for (const k of firstLitKeys) {
            const vals = new Set();
            let allMatch = true;
            for (const o of opts) {
              const f = o.fields.find(ff => ff.key === k);
              if (!f || !f.schema || f.schema.kind !== "literal" || typeof f.schema.value !== "string" || vals.has(f.schema.value)) {
                allMatch = false;
                break;
              }
              vals.add(f.schema.value);
            }
            if (allMatch) { disc = k; break; }
          }
        }
        return { kind: "union", options: opts, discriminator: disc };
      }
      case "morph": {
        const inNode = node.in || inner.in;
        let cur = __ak_inspect_arktype(inNode, seen, ctx);
        if (!cur) { setReason("ark_morph_in"); return null; }
        const morphs = Array.isArray(inner.morphs) ? inner.morphs : [];
        for (const m of morphs) {
          if (__ak_unwrap_ark_node(m)) {
            const nextIr = __ak_inspect_arktype(m, seen, ctx);
            if (!nextIr) return null;
            if (!(nextIr.kind === cur.kind && cur.kind === "string" && (!nextIr.steps || nextIr.steps.length === 0))) {
              cur = { kind: "pipe", input: cur, output: nextIr };
            }
            continue;
          }
          if (typeof m === "function") {
            const src = Function.prototype.toString.call(m).replace(/\s+/g, " ").trim();
            if (/^\(?\s*([A-Za-z_$][\w$]*)\s*\)?\s*=>\s*\1\.trim\(\)$/.test(src) && cur.kind === "string") {
              cur.steps.push({ op: "trim" });
            } else if (/^\(?\s*([A-Za-z_$][\w$]*)\s*\)?\s*=>\s*\1\.toLowerCase\(\)$/.test(src) && cur.kind === "string") {
              cur.steps.push({ op: "to_lower" });
            } else if (/^\(?\s*([A-Za-z_$][\w$]*)\s*\)?\s*=>\s*\1\.toUpperCase\(\)$/.test(src) && cur.kind === "string") {
              cur.steps.push({ op: "to_upper" });
            } else {
              setReason("ark_custom_morph");
              return null;
            }
          } else {
            setReason("ark_morph");
            return null;
          }
        }
        return cur;
      }
      case "intersection": {
        const knownKeys = new Set(["domain", "proto", "min", "max", "minLength", "maxLength", "exactLength", "divisor", "pattern", "structure"]);
        for (const k of Object.keys(inner)) {
          if (!knownKeys.has(k)) { setReason("ark_inter_" + k); return null; }
        }
        const dom = inner.domain && inner.domain.inner ? inner.domain.inner.domain : inner.domain;
        const proto = inner.proto && inner.proto.inner ? inner.proto.inner.proto : inner.proto;
        if (dom === "string") {
          const steps = [];
          if (inner.minLength) {
            const r = inner.minLength.inner ? inner.minLength.inner : inner.minLength;
            const n = r.exclusive ? r.rule + 1 : r.rule;
            steps.push({ op: "min", n });
          }
          if (inner.maxLength) {
            const r = inner.maxLength.inner ? inner.maxLength.inner : inner.maxLength;
            const n = r.exclusive ? r.rule - 1 : r.rule;
            steps.push({ op: "max", n });
          }
          if (inner.exactLength) {
            const r = inner.exactLength.inner ? inner.exactLength.inner : inner.exactLength;
            steps.push({ op: "length", n: r.rule });
          }
          if (inner.pattern) {
            const pats = Array.isArray(inner.pattern) ? inner.pattern : [inner.pattern];
            for (const p of pats) {
              const pr = p.inner ? p.inner : p;
              const rule = pr.rule;
              if (typeof rule === "string") {
                steps.push({ op: "regex", pattern: rule, flags: pr.flags || "" });
              } else if (rule instanceof RegExp) {
                steps.push({ op: "regex", pattern: rule.source, flags: rule.flags || "" });
              } else {
                setReason("ark_pattern");
                return null;
              }
            }
          }
          return { kind: "string", coerce: false, steps };
        }
        if (dom === "number") {
          let int = false, min = null, min_exclusive = false, max = null, max_exclusive = false, multiple_of = null;
          if (inner.divisor) {
            const d = (inner.divisor.inner ? inner.divisor.inner : inner.divisor).rule;
            if (d === 1) int = true;
            else if (typeof d === "number" && d > 0) multiple_of = d;
            else { setReason("ark_divisor"); return null; }
          }
          if (inner.min) {
            const r = inner.min.inner ? inner.min.inner : inner.min;
            min = r.rule;
            min_exclusive = !!r.exclusive;
          }
          if (inner.max) {
            const r = inner.max.inner ? inner.max.inner : inner.max;
            max = r.rule;
            max_exclusive = !!r.exclusive;
          }
          return { kind: "number", coerce: false, int, finite: true, min, min_exclusive, max, max_exclusive, multiple_of, multiple_of_mode: "exact_mod" };
        }
        if (proto === Array) {
          let min = null, max = null, exact_len = null;
          if (inner.minLength) {
            const r = inner.minLength.inner ? inner.minLength.inner : inner.minLength;
            min = r.exclusive ? r.rule + 1 : r.rule;
          }
          if (inner.maxLength) {
            const r = inner.maxLength.inner ? inner.maxLength.inner : inner.maxLength;
            max = r.exclusive ? r.rule - 1 : r.rule;
          }
          if (inner.exactLength) {
            const r = inner.exactLength.inner ? inner.exactLength.inner : inner.exactLength;
            exact_len = r.rule;
          }
          const st = inner.structure && inner.structure.inner ? inner.structure.inner : inner.structure;
          if (!st || !st.sequence) {
            return { kind: "array", element: { kind: "any" }, min, max, exact_len };
          }
          const seq = st.sequence.inner ? st.sequence.inner : st.sequence;
          if (seq.prefix && seq.prefix.length > 0 && !seq.optional) {
            const items = [];
            for (const p of seq.prefix) {
              const sub = __ak_inspect_arktype(p, seen, ctx);
              if (!sub) return null;
              items.push(sub);
            }
            let rest = null;
            if (seq.variadic) {
              rest = __ak_inspect_arktype(seq.variadic, seen, ctx);
              if (!rest) return null;
            }
            return { kind: "tuple", items, rest };
          }
          if (seq.variadic && !seq.prefix && !seq.optional) {
            const el = __ak_inspect_arktype(seq.variadic, seen, ctx);
            if (!el) return null;
            return { kind: "array", element: el, min, max, exact_len };
          }
          setReason("ark_sequence");
          return null;
        }
        if (dom === "object" && inner.structure) {
          const st = inner.structure.inner ? inner.structure.inner : inner.structure;
          if (st.index && st.index.length > 0) { setReason("ark_index"); return null; }
          const undeclared = st.undeclared;
          let mode = ctx && ctx.isArkV3 ? "ark_passthrough_v3" : "passthrough";
          let strict = false;
          if (undeclared === "reject") { mode = ctx && ctx.isArkV3 ? "ark_strict_v3" : "strict"; strict = true; }
          else if (undeclared === "delete") { mode = ctx && ctx.isArkV3 ? "ark_delete_v3" : "ark_delete"; }
          else if (undeclared && undeclared !== "ignore") { setReason("ark_undeclared"); return null; }
          const fields = [];
          for (const req of (st.required || [])) {
            const ri = req.inner ? req.inner : req;
            if (typeof ri.key !== "string") { setReason("ark_sym_key"); return null; }
            const sub = __ak_inspect_arktype(ri.value, seen, ctx);
            if (!sub) return null;
            fields.push({ key: ri.key, schema: sub });
          }
          for (const opt of (st.optional || [])) {
            const oi = opt.inner ? opt.inner : opt;
            if (typeof oi.key !== "string") { setReason("ark_sym_key"); return null; }
            const sub = __ak_inspect_arktype(oi.value, seen, ctx);
            if (!sub) return null;
            if (Object.prototype.hasOwnProperty.call(oi, "default")) {
              let defVal;
              if (typeof oi.default === "function") {
                const ex = __ak_extract_static_const(oi.default);
                if (!ex.ok) { setReason(ex.reason); return null; }
                defVal = ex.value;
              } else if (__ak_is_json_const(oi.default)) {
                defVal = oi.default;
              } else {
                setReason("ark_default");
                return null;
              }
              fields.push({ key: oi.key, schema: { kind: "default", inner: sub, default_value: defVal } });
            } else {
              fields.push({ key: oi.key, schema: { kind: "exact_optional", inner: sub } });
            }
          }
          return { kind: "object", fields, strict, mode, catchall: null, preserve_descriptors: true };
        }
        setReason("ark_inter_unsupported");
        return null;
      }
      default:
        setReason("ark_" + node.kind);
        return null;
    }
  } finally {
    seen.delete(node);
  }
}

function __ak_is_yup_obj(s) {
  return !!(s && typeof s === "object" && s.__isYupSchema__ === true && typeof s.type === "string");
}

function __ak_yup_norm_fn(fn) {
  if (typeof fn !== "function") return "";
  return Function.prototype.toString.call(fn).replace(/\s+/g, " ").trim();
}

function __ak_inspect_yup(s, ctx, parentStrict) {
  const setReason = (r) => { if (ctx && !ctx.reason) ctx.reason = r; };
  if (!__ak_is_yup_obj(s)) return null;
  if (Array.isArray(s.conditions) && s.conditions.length > 0) { setReason("yup_when"); return null; }
  if (Array.isArray(s.deps) && s.deps.length > 0) { setReason("yup_deps"); return null; }
  const spec = s.spec || {};
  const isStrict = !!(spec.strict || parentStrict);
  const isOptional = spec.optional !== false;
  const isNullable = !!spec.nullable;
  const hasDefault = Object.prototype.hasOwnProperty.call(spec, "default") && spec.default !== undefined;
  let defaultVal = undefined;
  if (hasDefault) {
    if (typeof spec.default === "function") {
      const ex = __ak_extract_static_const(spec.default);
      if (!ex.ok) { setReason(ex.reason); return null; }
      defaultVal = ex.value;
    } else if (__ak_is_json_const(spec.default)) {
      defaultVal = spec.default;
    } else {
      setReason("yup_default");
      return null;
    }
  }

  let ir = null;
  if (s.type === "string") {
    const steps = [];
    // Transforms (skip first default coerce transform; recognize trim / lowercase / uppercase)
    const transforms = Array.isArray(s.transforms) ? s.transforms : [];
    for (let i = 0; i < transforms.length; i++) {
      const src = __ak_yup_norm_fn(transforms[i]);
      if (i === 0 && src.includes("spec.coerce")) continue;
      if (src.includes(".trim()")) steps.push({ op: "trim" });
      else if (src.includes(".toLowerCase()")) steps.push({ op: "to_lower" });
      else if (src.includes(".toUpperCase()")) steps.push({ op: "to_upper" });
      else { setReason("yup_custom_transform"); return null; }
    }
    for (const t of (s.tests || [])) {
      const opt = t && t.OPTIONS;
      if (!opt) { setReason("yup_test"); return null; }
      const nm = opt.name;
      const params = opt.params || {};
      if (nm === "required") {
        steps.push({ op: "min", n: 1 });
      } else if (nm === "min" && typeof params.min === "number") {
        steps.push({ op: "min", n: params.min });
      } else if (nm === "max" && typeof params.max === "number") {
        steps.push({ op: "max", n: params.max });
      } else if (nm === "length" && typeof params.length === "number") {
        steps.push({ op: "length", n: params.length });
      } else if (nm === "email") {
        steps.push({ op: "email" });
      } else if (nm === "url") {
        steps.push({ op: "url" });
      } else if (nm === "uuid") {
        steps.push({ op: "uuid" });
      } else if (nm === "matches" && params.regex instanceof RegExp) {
        steps.push({ op: "regex", pattern: params.regex.source, flags: params.regex.flags || "" });
      } else if (nm === "trim") {
        if (isStrict) steps.push({ op: "regex", pattern: "^(?:|\\S|\\S[\\s\\S]*\\S)$", flags: "" });
      } else if (nm === "string_case" || nm === "lowercase" || nm === "uppercase") {
        if (isStrict) {
          const tsrc = __ak_yup_norm_fn(opt.test);
          if (tsrc.includes(".toLowerCase()")) steps.push({ op: "regex", pattern: "^[^A-Z]*$", flags: "" });
          else if (tsrc.includes(".toUpperCase()")) steps.push({ op: "regex", pattern: "^[^a-z]*$", flags: "" });
          else { setReason("yup_" + nm + "_test"); return null; }
        }
      } else {
        setReason("yup_test_" + String(nm));
        return null;
      }
    }
    ir = { kind: "string", coerce: false, steps };
  } else if (s.type === "number") {
    const transforms = Array.isArray(s.transforms) ? s.transforms : [];
    for (let i = 0; i < transforms.length; i++) {
      const src = __ak_yup_norm_fn(transforms[i]);
      if (i === 0 && (src.includes("spec.coerce") || src.includes("parseFloat") || src.includes("Number("))) continue;
      setReason("yup_num_transform");
      return null;
    }
    let int = false, min = null, min_exclusive = false, max = null, max_exclusive = false;
    for (const t of (s.tests || [])) {
      const opt = t && t.OPTIONS;
      if (!opt) { setReason("yup_test"); return null; }
      const nm = opt.name;
      const params = opt.params || {};
      if (nm === "integer") int = true;
      else if (nm === "min" && typeof params.min === "number") { min = params.min; min_exclusive = false; }
      else if (nm === "more" && typeof params.more === "number") { min = params.more; min_exclusive = true; }
      else if (nm === "max" && typeof params.max === "number") { max = params.max; max_exclusive = false; }
      else if (nm === "less" && typeof params.less === "number") { max = params.less; max_exclusive = true; }
      else if (nm === "required") { /* handled by optional: false */ }
      else { setReason("yup_num_test_" + String(nm)); return null; }
    }
    ir = { kind: "number", coerce: false, int, finite: false, min, min_exclusive, max, max_exclusive, multiple_of: null };
  } else if (s.type === "boolean") {
    const transforms = Array.isArray(s.transforms) ? s.transforms : [];
    for (let i = 0; i < transforms.length; i++) {
      const src = __ak_yup_norm_fn(transforms[i]);
      if (i === 0 && (src.includes("spec.coerce") || src.includes("isType"))) continue;
      setReason("yup_bool_transform");
      return null;
    }
    for (const t of (s.tests || [])) {
      const nm = t && t.OPTIONS && t.OPTIONS.name;
      if (nm !== "required") { setReason("yup_bool_test_" + String(nm)); return null; }
    }
    ir = { kind: "boolean", coerce: false };
  } else if (s.type === "array") {
    if (!s.innerType) { setReason("yup_array_untyped"); return null; }
    const el = __ak_inspect_yup(s.innerType, ctx, isStrict);
    if (!el) return null;
    let min = null, max = null, exact_len = null;
    for (const t of (s.tests || [])) {
      const opt = t && t.OPTIONS;
      if (!opt) { setReason("yup_arr_test"); return null; }
      const nm = opt.name;
      const params = opt.params || {};
      if (nm === "min" && typeof params.min === "number") min = params.min;
      else if (nm === "max" && typeof params.max === "number") max = params.max;
      else if (nm === "length" && typeof params.length === "number") exact_len = params.length;
      else if (nm === "required") {}
      else { setReason("yup_arr_test_" + String(nm)); return null; }
    }
    ir = { kind: "array", element: el, min, max, exact_len };
  } else if (s.type === "object") {
    const fields = [];
    const rawFields = s.fields || {};
    for (const k of Object.keys(rawFields)) {
      const fIr = __ak_inspect_yup(rawFields[k], ctx, isStrict);
      if (!fIr) return null;
      fields.push({ key: k, schema: fIr });
    }
    let hasNoUnknown = !!spec.noUnknown;
    for (const t of (s.tests || [])) {
      const nm = t && t.OPTIONS && t.OPTIONS.name;
      if (nm === "noUnknown") hasNoUnknown = true;
      else if (nm === "required") {}
      else { setReason("yup_obj_test_" + String(nm)); return null; }
    }
    // In Yup: strict + noUnknown rejects unknown keys; non-strict + noUnknown strips unknown keys; otherwise passthrough!
    const mode = hasNoUnknown ? (isStrict ? "strict" : "strip") : "passthrough";
    ir = { kind: "object", fields, strict: mode === "strict", mode, catchall: null, preserve_descriptors: false };
  } else {
    setReason("yup_type_" + s.type);
    return null;
  }

  // Apply oneOf (_whitelist) & notOneOf (_blacklist)
  const wl = s._whitelist && s._whitelist.size > 0 ? Array.from(s._whitelist) : null;
  if (wl) {
    if (wl.every(v => typeof v === "string") && s.type === "string") {
      ir = { kind: "pipe", input: ir, output: { kind: "enum", values: wl } };
    } else {
      const opts = wl.map(v => __ak_make_literal(v, null));
      if (opts.every(Boolean)) {
        ir = { kind: "pipe", input: ir, output: { kind: "union", options: opts, discriminator: null } };
      } else {
        setReason("yup_whitelist");
        return null;
      }
    }
  }
  const bl = s._blacklist && s._blacklist.size > 0 ? Array.from(s._blacklist) : null;
  if (bl) {
    if (!bl.every(v => v === null || typeof v === "string" || (typeof v === "number" && Number.isFinite(v)) || typeof v === "boolean")) {
      setReason("yup_blacklist");
      return null;
    }
    ir = { kind: "not_one_of", inner: ir, forbidden: bl };
  }

  // Wrap non-strict Yup coercion for primitives BEFORE optional/nullable/default
  if (!isStrict && spec.coerce !== false && (s.type === "string" || s.type === "number" || s.type === "boolean")) {
    ir = { kind: "yup_coerce", target: s.type, inner: ir };
  }

  // Wrap nullable, then optional / default (Yup: undefined -> default or allowed if optional; null -> allowed if nullable)
  if (isNullable) {
    ir = { kind: "nullable", inner: ir };
  }
  if (hasDefault) {
    ir = { kind: "default", inner: ir, default_value: defaultVal };
  } else if (isOptional) {
    ir = { kind: "optional", inner: ir };
  }
  return ir;
}

function __ak_inspect_any(s) {
  if (__ak_is_zod_obj(s)) {
    const ctx = { reason: null };
    const z = __ak_inspect_zod(s, new Map(), ctx);
    if (z) return { vendor: "zod", ir: z };
    return { vendor: "zod", fallback: ctx.reason || "unsupported" };
  }
  if (__ak_is_valibot_obj(s)) {
    const ctx = { reason: null };
    const v = __ak_inspect_valibot(s, new Map(), ctx, false);
    if (v) return { vendor: "valibot", ir: v };
    return { vendor: "valibot", fallback: ctx.reason || "unsupported" };
  }
  if (__ak_is_arktype_obj(s)) {
    const ctx = { reason: null };
    const a = __ak_inspect_arktype(s, new Set(), ctx);
    if (a) return { vendor: "arktype", ir: a };
    return { vendor: "arktype", fallback: ctx.reason || "unsupported" };
  }
  if (__ak_is_yup_obj(s)) {
    const ctx = { reason: null };
    const y = __ak_inspect_yup(s, ctx, false);
    if (y) return { vendor: "yup", ir: y };
    return { vendor: "yup", fallback: ctx.reason || "unsupported" };
  }
  return null;
}
"#;

#[derive(Debug)]
struct InspectedSchema {
    vendor: String,
    ir: SchemaIr,
}

#[derive(Debug)]
struct FallbackSchema {
    vendor: String,
    reason: String,
}

#[derive(Debug)]
struct QuickJsInspection {
    compiled: FxHashMap<String, InspectedSchema>,
    fallbacks: FxHashMap<String, FallbackSchema>,
    json_schemas: FxHashMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompileSiteKind {
    InlineValidator,
    ZodCompile,
    AlloykitCompile,
    AlloykitCompileJson,
    AlloykitCompileStringify,
}

struct InlineTarget {
    tmp: String,
    start: usize,
    end: usize,
    arg_start: usize,
    arg_end: usize,
    pure_opts: bool,
    kind: CompileSiteKind,
}

struct CompileSite {
    call_start: usize,
    call_end: usize,
    arg_start: usize,
    arg_end: usize,
    pure_opts: bool,
    refs: Vec<String>,
    kind: CompileSiteKind,
}

struct JsonSchemaSite {
    call_start: usize,
    call_end: usize,
    refs: Vec<String>,
}

struct ValibotCallSite {
    call_start: usize,
    call_end: usize,
    schema_var: String,
    method: &'static str,
    arg_start: usize,
    arg_end: usize,
}

struct ValibotInlineSite {
    call_start: usize,
    call_end: usize,
    schema_start: usize,
    schema_end: usize,
    method: &'static str,
    val_start: usize,
    val_end: usize,
    refs: Vec<String>,
}

/// Fingerprint Valibot runner functions (`parse`, `safeParse`, `parseAsync`, `safeParseAsync`, `is`)
/// by body structure so detection works with or without SourceMap provenance and even after minification.
fn classify_valibot_runner(stmt_text: &str) -> Option<&'static str> {
    if !stmt_text.contains("~run") || !stmt_text.contains(".issues") {
        return None;
    }
    // Exclude Valibot schema factories & `pipe` (`object`, `strictObject`, `pipe`, etc.)
    if stmt_text.contains("kind:")
        || stmt_text.contains("_standardSchema")
        || stmt_text.contains("pipe:")
        || stmt_text.contains("\"~run\"(")
        || stmt_text.contains("'~run'(")
    {
        return None;
    }
    let is_async = stmt_text.contains("async ") || stmt_text.contains("await ");
    if stmt_text.contains("success:") {
        Some(if is_async {
            "safeParseAsync"
        } else {
            "safeParse"
        })
    } else if stmt_text.contains("throw new") || stmt_text.contains("ValiError") {
        Some(if is_async { "parseAsync" } else { "parse" })
    } else if stmt_text.contains("return !") || stmt_text.contains("return!") {
        Some("is")
    } else {
        None
    }
}

fn is_fn_init_expr(expr: &Expression<'_>) -> bool {
    matches!(
        unwrap_parens(expr),
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
    )
}

/// Extract single-assignment top-level bindings inside esbuild/Rolldown `__esm(() => { S = expr; })`
/// lazy-init thunks so `StaticZodEnv` and `StaticValibotEnv` can resolve split-module schemas.
fn collect_esm_thunk_assignments<'a>(
    program: &'a Program<'a>,
    out: &mut FxHashMap<&'a str, &'a Expression<'a>>,
) {
    let mut uninit_top_vars: FxHashSet<&'a str> = FxHashSet::default();
    let mut assign_counts: FxHashMap<&'a str, usize> = FxHashMap::default();
    let mut assign_exprs: FxHashMap<&'a str, &'a Expression<'a>> = FxHashMap::default();

    for stmt in &program.body {
        if let Statement::VariableDeclaration(vd) = stmt {
            for d in &vd.declarations {
                if d.init.is_none()
                    && let BindingPattern::BindingIdentifier(id) = &d.id
                {
                    uninit_top_vars.insert(id.name.as_str());
                }
            }
        }
    }
    if uninit_top_vars.is_empty() {
        return;
    }

    let mut scan_stmts = |stmts: &'a [Statement<'a>]| {
        for s in stmts {
            let Statement::ExpressionStatement(es) = s else {
                continue;
            };
            fn visit_assign<'a>(
                e: &'a Expression<'a>,
                uninit: &FxHashSet<&'a str>,
                counts: &mut FxHashMap<&'a str, usize>,
                exprs: &mut FxHashMap<&'a str, &'a Expression<'a>>,
            ) {
                match unwrap_parens(e) {
                    Expression::SequenceExpression(seq) => {
                        for item in &seq.expressions {
                            visit_assign(item, uninit, counts, exprs);
                        }
                    }
                    Expression::AssignmentExpression(a)
                        if a.operator == oxc_ast::ast::AssignmentOperator::Assign =>
                    {
                        if let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) =
                            &a.left
                            && uninit.contains(id.name.as_str())
                        {
                            *counts.entry(id.name.as_str()).or_default() += 1;
                            exprs.insert(id.name.as_str(), &a.right);
                        }
                    }
                    _ => {}
                }
            }
            visit_assign(&es.expression, &uninit_top_vars, &mut assign_counts, &mut assign_exprs);
        }
    };

    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        for d in &vd.declarations {
            let Some(init) = &d.init else {
                continue;
            };
            let Expression::CallExpression(call) = unwrap_parens(init) else {
                continue;
            };
            if call.arguments.len() != 1 {
                continue;
            }
            let Some(arg0) = call.arguments[0].as_expression().map(unwrap_parens) else {
                continue;
            };
            match arg0 {
                Expression::ArrowFunctionExpression(arrow)
                    if arrow.params.items.is_empty() && !arrow.r#async =>
                {
                    if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
                        scan_stmts(&fb.statements);
                    }
                }
                Expression::FunctionExpression(f)
                    if f.params.items.is_empty() && !f.r#async && !f.generator =>
                {
                    if let Some(fb) = &f.body {
                        scan_stmts(&fb.statements);
                    }
                }
                _ => {}
            }
        }
    }

    for (name, expr) in assign_exprs {
        if assign_counts.get(name).copied().unwrap_or(0) == 1 {
            out.entry(name).or_insert(expr);
        }
    }
}

use alloyc_mir::compute_hoist_insert_pos;

impl BundleAdapter for SchemaAdapter {
    fn name(&self) -> &'static str {
        "schema"
    }

    fn discover_exports(&self, ctx: &AdapterContext<'_>) -> Vec<DiscoveredSymbol> {
        let mut out = Vec::new();
        let empty_ns = FxHashSet::default();
        let zod_env =
            static_zod::StaticZodEnv::detect(ctx.program, ctx.source, &empty_ns, ctx.provenance);
        for (local, canon) in zod_env.direct_factories {
            out.push(DiscoveredSymbol {
                local_name: local,
                origin: ExportOrigin {
                    package: "zod".to_string(),
                    original_name: Some(canon.to_string()),
                    source_path: None,
                    is_namespace: false,
                },
            });
        }
        for ns in zod_env.namespaces {
            out.push(DiscoveredSymbol {
                local_name: ns,
                origin: ExportOrigin {
                    package: "zod".to_string(),
                    original_name: Some("z".to_string()),
                    source_path: None,
                    is_namespace: true,
                },
            });
        }
        let val_env = static_valibot::StaticValibotEnv::detect(ctx.program, ctx.source, ctx.provenance);
        for (local, canon) in val_env.direct_fns {
            out.push(DiscoveredSymbol {
                local_name: local,
                origin: ExportOrigin {
                    package: "valibot".to_string(),
                    original_name: Some(canon.to_string()),
                    source_path: None,
                    is_namespace: false,
                },
            });
        }
        for ns in val_env.namespaces {
            out.push(DiscoveredSymbol {
                local_name: ns,
                origin: ExportOrigin {
                    package: "valibot".to_string(),
                    original_name: None,
                    source_path: None,
                    is_namespace: true,
                },
            });
        }
        out
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        if !(ctx.source.contains(".safeParse(")
            || ctx.source.contains(".parse(")
            || ctx.source.contains(".safeParseAsync(")
            || ctx.source.contains(".parseAsync(")
            || ctx.source.contains(".compile(")
            || ctx.source.contains("compile() fallback requires a Zod")
            || ctx.source.contains("fallbackRun")
            || ctx.source.contains("toJSONSchema")
            || ctx.source.contains("jsonSchema")
            || ctx.source.contains("compileJson")
            || ctx.source.contains("compileStringify")
            || ctx.source.contains("addValidatedData")
            || ctx.source.contains("~run")
            || ctx.source.contains("~standard")
            || ctx.source.contains("arkKind")
            || ctx.source.contains("ArkErrors")
            || ctx.source.contains("__isYupSchema__")
            || ctx.source.contains(".validateSync(")
            || ctx.source.contains(".isValidSync(")
            || ctx.source.contains("zValidator")
            || ctx.source.contains("sValidator")
            || ctx.source.contains("vValidator")
            || ctx.source.contains("_zod")
            || ctx.source.contains("$Zod")
            || ctx.provenance.is_some_and(|p| {
                p.imports_package("zod")
                    || p.imports_package("valibot")
                    || p.imports_package("@alloykit/schema")
            }))
        {
            return AdapterResult::default();
        }

        // 1. Collect all top-level const/let/var declarations with initializers (plus provenance pkg)
        let mut decl_inits: FxHashMap<String, (usize, usize, usize)> = FxHashMap::default();
        let mut valibot_call_fns: FxHashMap<String, &'static str> = FxHashMap::default();
        let mut hono_validator_fns: FxHashSet<String> = FxHashSet::default();
        let mut hono_wrapper_fns: FxHashSet<String> = FxHashSet::default();
        let mut openapi_pkg_fns: FxHashSet<String> = FxHashSet::default();
        let mut zod_compile_fns: FxHashSet<String> = FxHashSet::default();
        let mut alloykit_compile_fns: FxHashSet<String> = FxHashSet::default();
        let mut alloykit_compile_json_fns: FxHashSet<String> = FxHashSet::default();
        let mut alloykit_compile_stringify_fns: FxHashSet<String> = FxHashSet::default();
        let mut zod_namespaces: FxHashSet<String> = FxHashSet::default();
        let has_openapi_spec_gen = detect_openapi_spec_gen(ctx);
        // Precompute whole-source marker presence ONCE so non-matching bundles avoid 8+ substring scans per statement.
        let has_add_validated_data = ctx.source.contains(".addValidatedData(");
        let has_tilde_run = ctx.source.contains("~run");
        let has_ak_compile_marker = ctx.source.contains(
            "compile() fallback requires a Zod, Valibot, ArkType, Yup, or Standard Schema v1 object",
        );
        let has_create_json_parser = ctx.source.contains("createJsonParser(");
        let has_json_stringify = ctx.source.contains("JSON.stringify(");
        let has_new_function = ctx.source.contains("new Function");
        let has_zod_compile_wrapper =
            ctx.source.contains("__originalRun") && ctx.source.contains("fallbackRun");
        let has_compile_or_json_schema =
            ctx.source.contains("compile") || ctx.source.contains("toJSONSchema");

        // Seed cross-chunk imported library symbols (Pass 2 provenance)
        if let Some(prov) = ctx.provenance {
            for (local, origin) in &prov.cross_chunk_imports().symbols {
                let orig = origin.original_name.as_deref();
                match origin.package.as_str() {
                    "@hono/zod-validator" | "@hono/standard-validator" | "@hono/valibot-validator" => {
                        hono_wrapper_fns.insert(local.clone());
                    }
                    "hono-openapi" => {
                        openapi_pkg_fns.insert(local.clone());
                        if !has_openapi_spec_gen {
                            hono_wrapper_fns.insert(local.clone());
                        }
                    }
                    "zod" => {
                        if origin.is_namespace || orig == Some("z") {
                            zod_namespaces.insert(local.clone());
                        } else if orig == Some("compile") {
                            zod_compile_fns.insert(local.clone());
                        }
                    }
                    "valibot" => {
                        let method: Option<&'static str> = match orig {
                            Some("parse") => Some("parse"),
                            Some("safeParse") => Some("safeParse"),
                            Some("parseAsync") => Some("parseAsync"),
                            Some("safeParseAsync") => Some("safeParseAsync"),
                            Some("is") => Some("is"),
                            _ => None,
                        };
                        if let Some(m) = method {
                            valibot_call_fns.insert(local.clone(), m);
                        }
                    }
                    "@alloykit/schema" => match orig {
                        Some("compile") => { alloykit_compile_fns.insert(local.clone()); }
                        Some("compileJson") => { alloykit_compile_json_fns.insert(local.clone()); }
                        Some("compileStringify") => { alloykit_compile_stringify_fns.insert(local.clone()); }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }

        // First pass: detect hono/validator + @hono/*-validator + hono-openapi + valibot runners + Zod/AlloyKit helpers.
        // Inspect per-declarator for multi-declarator `var a=...,b=...;` statements emitted by esbuild `--minify`!
        let mut inspect_decl_unit = |names: Vec<String>, span_start: usize, s_text: &str| {
            let pkg = ctx
                .provenance
                .filter(|p| p.has_sourcemap())
                .map(|p| p.pkg_at(span_start));

            // Structural fingerprint of hono/validator: contains ".addValidatedData(" and "instanceof Response"
            if has_add_validated_data
                && s_text.contains(".addValidatedData(")
                && s_text.contains("instanceof Response")
            {
                hono_validator_fns.extend(names.iter().cloned());
            }
            // Structural fingerprint of Valibot runner functions (`parse`, `safeParse`, `is`, `parseAsync`, `safeParseAsync`)
            if has_tilde_run
                && let Some(method) = classify_valibot_runner(s_text)
            {
                for n in &names {
                    valibot_call_fns.insert(n.clone(), method);
                }
            }
            // Structural fingerprints of @alloykit/schema runtime macro helpers
            if has_ak_compile_marker
                && s_text.contains("compile() fallback requires a Zod, Valibot, ArkType, Yup, or Standard Schema v1 object")
            {
                alloykit_compile_fns.extend(names.iter().cloned());
            }
            if has_create_json_parser && s_text.len() < 400 && s_text.contains("createJsonParser(") {
                alloykit_compile_json_fns.extend(names.iter().cloned());
            }
            if has_json_stringify
                && s_text.contains("JSON.stringify(")
                && (s_text.contains("compileStringify")
                    || (!alloykit_compile_fns.is_empty() && s_text.len() < 120))
            {
                alloykit_compile_stringify_fns.extend(names.iter().cloned());
            }
            if let Some(p) = pkg {
                if p == "hono-openapi" {
                    openapi_pkg_fns.extend(names.iter().cloned());
                }
                if matches!(
                    p,
                    "@hono/zod-validator" | "@hono/standard-validator" | "@hono/valibot-validator"
                ) || (!has_openapi_spec_gen && p == "hono-openapi")
                {
                    hono_wrapper_fns.extend(names.iter().cloned());
                }
                if p == "zod" {
                    if (has_new_function && s_text.contains("new Function"))
                        || (has_zod_compile_wrapper
                            && s_text.contains("__originalRun")
                            && s_text.contains("fallbackRun"))
                    {
                        zod_compile_fns.extend(names.iter().cloned());
                    }
                    if s_text.contains("compile")
                        || s_text.contains("ZodObject")
                        || s_text.contains("__export")
                        || s_text.contains("toJSONSchema")
                    {
                        zod_namespaces.extend(names.iter().cloned());
                    }
                }
            } else {
                // Without provenance: exact Zod compile/namespace markers (R10-10a: never arbitrary userObj.compile!)
                if (has_new_function
                    && s_text.contains("new Function")
                    && (s_text.contains("_zod")
                        || s_text.contains("ZodError")
                        || s_text.contains("safeParse")))
                    || (has_zod_compile_wrapper
                        && s_text.contains("__originalRun")
                        && s_text.contains("fallbackRun"))
                {
                    zod_compile_fns.extend(names.iter().cloned());
                }
                if has_compile_or_json_schema
                    && (s_text.contains("compile") || s_text.contains("toJSONSchema"))
                    && (s_text.contains("new Function")
                        || s_text.contains("ZodObject")
                        || s_text.contains("$Zod"))
                {
                    zod_namespaces.extend(names.iter().cloned());
                }
            }
        };

        for stmt in &ctx.program.body {
            if let Statement::VariableDeclaration(vd) = stmt
                && vd.declarations.len() > 1
            {
                for d in &vd.declarations {
                    let mut names = Vec::new();
                    collect_binding_names_owned(&d.id, &mut names);
                    let d_span = d.span();
                    let d_text = &ctx.source[d_span.start as usize..d_span.end as usize];
                    inspect_decl_unit(names, d_span.start as usize, d_text);
                }
            } else {
                let s_span = stmt.span();
                let s_text = &ctx.source[s_span.start as usize..s_span.end as usize];
                let mut names_set = FxHashSet::default();
                collect_top_level_decl_names(stmt, &mut names_set);
                inspect_decl_unit(
                    names_set.into_iter().collect(),
                    s_span.start as usize,
                    s_text,
                );
            }
        }

        // Propagate 1-hop Zod compile wrappers (Zod v4.5+ `compile(schema, opts)` delegates
        // to internal `compileFn(schema)` containing `new Function`) and top-level aliases (`var c = compile;`).
        if !zod_compile_fns.is_empty() {
            let base_compile_fns = zod_compile_fns.clone();
            for stmt in &ctx.program.body {
                match stmt {
                    Statement::FunctionDeclaration(_) => {
                        let sp = stmt.span();
                        let txt = &ctx.source[sp.start as usize..sp.end as usize];
                        if txt.contains("_zod.run") || txt.contains("fallbackRun") {
                            let mut finder = ContainsAnyIdent {
                                targets: &base_compile_fns,
                                found: false,
                            };
                            finder.visit_statement(stmt);
                            if finder.found {
                                collect_top_level_decl_names(stmt, &mut zod_compile_fns);
                            }
                        }
                    }
                    Statement::VariableDeclaration(vd) => {
                        for d in &vd.declarations {
                            let Some(init) = &d.init else { continue };
                            if !is_fn_init_expr(init) {
                                continue;
                            }
                            let sp = d.span();
                            let txt = &ctx.source[sp.start as usize..sp.end as usize];
                            if txt.contains("_zod.run") || txt.contains("fallbackRun") {
                                let mut finder = ContainsAnyIdent {
                                    targets: &base_compile_fns,
                                    found: false,
                                };
                                finder.visit_expression(init);
                                if finder.found {
                                    let mut names = Vec::new();
                                    collect_binding_names_owned(&d.id, &mut names);
                                    zod_compile_fns.extend(names);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            for _ in 0..3 {
                let prev = zod_compile_fns.len();
                for stmt in &ctx.program.body {
                    if let Statement::VariableDeclaration(vd) = stmt {
                        for d in &vd.declarations {
                            if let (BindingPattern::BindingIdentifier(lhs), Some(init)) =
                                (&d.id, &d.init)
                                && let Expression::Identifier(rhs) = unwrap_parens(init)
                                && zod_compile_fns.contains(rhs.name.as_str())
                            {
                                zod_compile_fns.insert(lhs.name.as_str().to_string());
                            }
                        }
                    }
                }
                if zod_compile_fns.len() == prev {
                    break;
                }
            }
        }

        // Propagate top-level Valibot runner aliases (`var p = parse;`)
        if !valibot_call_fns.is_empty() {
            for _ in 0..3 {
                let prev = valibot_call_fns.len();
                for stmt in &ctx.program.body {
                    if let Statement::VariableDeclaration(vd) = stmt {
                        for d in &vd.declarations {
                            if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init)
                                && let Expression::Identifier(rhs) = unwrap_parens(init)
                                && let Some(&m) = valibot_call_fns.get(rhs.name.as_str())
                            {
                                valibot_call_fns.insert(lhs.name.as_str().to_string(), m);
                            }
                        }
                    }
                }
                if valibot_call_fns.len() == prev {
                    break;
                }
            }
        }

        // Structural fingerprint of @hono/*-validator and hono-openapi wrapper functions
        // (1-hop from hono/validator -> sValidator/zValidator/vValidator, and 2-hop -> hono-openapi's validator,
        // inspecting per-declarator so esbuild `--minify` multi-var declarations stay isolated!)
        if !hono_validator_fns.is_empty() {
            for stmt in &ctx.program.body {
                if let Statement::VariableDeclaration(vd) = stmt
                    && vd.declarations.len() > 1
                {
                    for d in &vd.declarations {
                        let Some(init) = &d.init else { continue };
                        let dsp = d.span();
                        let d_pkg = ctx
                            .provenance
                            .filter(|p| p.has_sourcemap())
                            .map(|p| p.pkg_at(dsp.start as usize));
                        let d_src = &ctx.source[dsp.start as usize..dsp.end as usize];
                        if has_openapi_spec_gen
                            && (d_pkg == Some("hono-openapi")
                                || is_openapi_validator_wrapper_src(d_src))
                        {
                            continue;
                        }
                        let mut finder = ContainsAnyIdent {
                            targets: &hono_validator_fns,
                            found: false,
                        };
                        finder.visit_expression(init);
                        if finder.found {
                            let mut names = Vec::new();
                            collect_binding_names_owned(&d.id, &mut names);
                            hono_wrapper_fns.extend(names);
                        }
                    }
                } else {
                    let sp = stmt.span();
                    let s_pkg = ctx
                        .provenance
                        .filter(|p| p.has_sourcemap())
                        .map(|p| p.pkg_at(sp.start as usize));
                    let s_src = &ctx.source[sp.start as usize..sp.end as usize];
                    if has_openapi_spec_gen
                        && (s_pkg == Some("hono-openapi")
                            || is_openapi_validator_wrapper_src(s_src))
                    {
                        continue;
                    }
                    let mut finder = ContainsAnyIdent {
                        targets: &hono_validator_fns,
                        found: false,
                    };
                    finder.visit_statement(stmt);
                    if finder.found {
                        collect_top_level_decl_names(stmt, &mut hono_wrapper_fns);
                    }
                }
            }
            // 2-hop: hono-openapi's `validator(target, schema, hook?)` wraps `sValidator` (unless runtime generateSpecs is active)
            if !has_openapi_spec_gen && !hono_wrapper_fns.is_empty() {
                let hop1 = hono_wrapper_fns.clone();
                for stmt in &ctx.program.body {
                    match stmt {
                        Statement::FunctionDeclaration(_) => {
                            let mut finder = ContainsAnyIdent {
                                targets: &hop1,
                                found: false,
                            };
                            finder.visit_statement(stmt);
                            if finder.found {
                                collect_top_level_decl_names(stmt, &mut hono_wrapper_fns);
                            }
                        }
                        Statement::VariableDeclaration(vd) => {
                            for d in &vd.declarations {
                                let Some(init) = &d.init else { continue };
                                if !is_fn_init_expr(init) {
                                    continue;
                                }
                                let mut finder = ContainsAnyIdent {
                                    targets: &hop1,
                                    found: false,
                                };
                                finder.visit_expression(init);
                                if finder.found {
                                    let mut names = Vec::new();
                                    collect_binding_names_owned(&d.id, &mut names);
                                    hono_wrapper_fns.extend(names);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            // Propagate top-level aliases (`var zo = nv;`)
            for _ in 0..3 {
                let prev = hono_wrapper_fns.len();
                for stmt in &ctx.program.body {
                    if let Statement::VariableDeclaration(vd) = stmt {
                        for d in &vd.declarations {
                            if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init)
                                && let Expression::Identifier(rhs) = unwrap_parens(init)
                                    && hono_wrapper_fns.contains(rhs.name.as_str()) {
                                        hono_wrapper_fns.insert(lhs.name.as_str().to_string());
                                    }
                        }
                    }
                }
                if hono_wrapper_fns.len() == prev {
                    break;
                }
            }
        }

        // Propagate top-level aliases of `hono-openapi` symbols and exclude them from
        // `hono_wrapper_fns` whenever runtime OpenAPI spec generation is active.
        if has_openapi_spec_gen && !openapi_pkg_fns.is_empty() {
            for _ in 0..3 {
                let prev = openapi_pkg_fns.len();
                for stmt in &ctx.program.body {
                    if let Statement::VariableDeclaration(vd) = stmt {
                        for d in &vd.declarations {
                            if let (BindingPattern::BindingIdentifier(lhs), Some(init)) =
                                (&d.id, &d.init)
                                && let Expression::Identifier(rhs) = unwrap_parens(init)
                                && openapi_pkg_fns.contains(rhs.name.as_str())
                            {
                                openapi_pkg_fns.insert(lhs.name.as_str().to_string());
                            }
                        }
                    }
                }
                if openapi_pkg_fns.len() == prev {
                    break;
                }
            }
            for name in &openapi_pkg_fns {
                hono_wrapper_fns.remove(name);
            }
        }
        let blocked_openapi_wrappers: FxHashSet<String> = if has_openapi_spec_gen {
            openapi_pkg_fns
        } else {
            FxHashSet::default()
        };

        for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
            let vd = match stmt {
                Statement::VariableDeclaration(decl) => Some(decl.as_ref()),
                Statement::ExportDeclaration(exp) => match &exp.declaration {
                    oxc_ast::ast::Declaration::VariableDeclaration(decl) => Some(decl.as_ref()),
                    _ => None,
                },
                _ => None,
            };
            if let Some(decl) = vd {
                for d in &decl.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        let span = unwrap_parens(init).span();
                        decl_inits.insert(
                            id.name.as_str().to_string(),
                            (stmt_idx, span.start as usize, span.end as usize),
                        );
                    }
                }
            }
        }

        // Detect verified Zod namespaces & direct factories BEFORE scanning call sites
        // so esbuild namespace objects (`external_exports.toJSONSchema(...)`, `external_exports.compile(...)`)
        // are recognized reliably.
        let mut all_compile_fns = zod_compile_fns.clone();
        all_compile_fns.extend(alloykit_compile_fns.iter().cloned());
        let static_env = static_zod::StaticZodEnv::detect(
            ctx.program,
            ctx.source,
            &zod_namespaces,
            ctx.provenance,
        )
        .with_compile_fns(all_compile_fns);
        zod_namespaces.extend(static_env.namespaces.iter().cloned());
        let static_valibot_env =
            static_valibot::StaticValibotEnv::detect(ctx.program, ctx.source, ctx.provenance);
        let has_arktype = ctx.source.contains("arkKind")
            || ctx.source.contains("ArkErrors")
            || ctx.source.contains("arktype");
        let has_yup = ctx.source.contains("__isYupSchema__")
            || ctx.source.contains(".validateSync(")
            || ctx.source.contains(".isValidSync(")
            || ctx.source.contains("yup");
        let has_valibot = has_tilde_run
            || !static_valibot_env.is_empty()
            || !valibot_call_fns.is_empty()
            || (ctx.source.contains("kind:") && ctx.source.contains("\"schema\""));

        // 2. Scan AST for:
        //    - schemaVar.safeParse/parse/safeParseAsync/parseAsync(...), schemaVar["~standard"]
        //    - ArkType: T(x), T.assert(x), T.allows(x)
        //    - Yup: S.validateSync(x), S.isValidSync(x), S.validate(x), S.isValid(x), S.cast(x)
        //    - zValidator("json", schemaVar) or zValidator("json", <inline schema expr>)
        //    - z.compile(schemaVar | <inline expr>, opts?) / compile / compileJson / compileStringify
        //    - z.toJSONSchema(S, opts?) / S["~standard"].jsonSchema.input/output(opts)
        //    - valibot safeParse(schemaVar, val) / parse(schemaVar, val)
        let mut scanner = SchemaCallScanner {
            decl_inits: &decl_inits,
            hono_wrapper_fns: &hono_wrapper_fns,
            blocked_openapi_wrappers: &blocked_openapi_wrappers,
            valibot_call_fns: &valibot_call_fns,
            zod_compile_fns: &zod_compile_fns,
            alloykit_compile_fns: &alloykit_compile_fns,
            alloykit_compile_json_fns: &alloykit_compile_json_fns,
            alloykit_compile_stringify_fns: &alloykit_compile_stringify_fns,
            zod_namespaces: &zod_namespaces,
            static_zod_env: &static_env,
            static_valibot_env: &static_valibot_env,
            has_arktype,
            has_yup,
            has_valibot,
            has_hono_validator: !hono_validator_fns.is_empty() && !has_openapi_spec_gen,
            scope: ScopeStack::new(),
            candidates: FxHashSet::default(),
            inline_exprs: Vec::new(),
            compile_sites: Vec::new(),
            json_schema_sites: Vec::new(),
            valibot_call_sites: Vec::new(),
            valibot_inline_sites: Vec::new(),
        };
        scanner.visit_program(ctx.program);

        if scanner.candidates.is_empty()
            && scanner.inline_exprs.is_empty()
            && scanner.compile_sites.is_empty()
            && scanner.json_schema_sites.is_empty()
            && scanner.valibot_inline_sites.is_empty()
        {
            return AdapterResult::default();
        }

        // 3. Build pure-Rust transitive slice including all candidate vars + any refs from inline/compile expressions
        let mut root_vars: Vec<String> = scanner.candidates.into_iter().collect();
        let mut extra_eval_vars: Vec<(String, String)> = Vec::new();
        let mut inline_targets: Vec<InlineTarget> = Vec::new();

        for (i, (start, end, refs)) in scanner.inline_exprs.iter().enumerate() {
            for r in refs {
                if decl_inits.contains_key(r) {
                    root_vars.push(r.clone());
                }
            }
            let tmp = format!("__ak_inl_{i}");
            extra_eval_vars.push((tmp.clone(), ctx.source[*start..*end].to_string()));
            inline_targets.push(InlineTarget {
                tmp,
                start: *start,
                end: *end,
                arg_start: *start,
                arg_end: *end,
                pure_opts: true,
                kind: CompileSiteKind::InlineValidator,
            });
        }

        for (i, site) in scanner.compile_sites.iter().enumerate() {
            for r in &site.refs {
                if decl_inits.contains_key(r) {
                    root_vars.push(r.clone());
                }
            }
            let tmp = format!("__ak_cmp_{i}");
            extra_eval_vars.push((tmp.clone(), ctx.source[site.arg_start..site.arg_end].to_string()));
            inline_targets.push(InlineTarget {
                tmp,
                start: site.call_start,
                end: site.call_end,
                arg_start: site.arg_start,
                arg_end: site.arg_end,
                pure_opts: site.pure_opts,
                kind: site.kind,
            });
        }

        for (i, site) in scanner.valibot_inline_sites.iter().enumerate() {
            for r in &site.refs {
                if decl_inits.contains_key(r) {
                    root_vars.push(r.clone());
                }
            }
            let tmp = format!("__ak_vi_{i}");
            extra_eval_vars.push((
                tmp.clone(),
                ctx.source[site.schema_start..site.schema_end].to_string(),
            ));
        }

        root_vars.sort();
        root_vars.dedup();

        // 3a. Pure-Rust static Zod & Valibot AST fast-paths: resolve straightforward schemas
        //     directly from the Oxc AST with ZERO QuickJS startup!
        //     Run the fixpoint over ALL top-level schema bindings (including transitive helper
        //     schemas and esbuild/Rolldown `__esm` single-assignment bindings) so composed schemas
        //     like `const Base = z.string(); const Req = z.object({ id: Base }); compile(Req)`
        //     resolve 100% statically without touching QuickJS.
        let mut inspected_map: FxHashMap<String, InspectedSchema> = FxHashMap::default();
        let mut pure_static_schema_vars: FxHashSet<String> = FxHashSet::default();
        if !static_env.is_empty() || !static_valibot_env.is_empty() {
            let root_var_set: FxHashSet<&str> = root_vars.iter().map(String::as_str).collect();
            // Collect initializer AST expressions by var name (preserving source order for fast convergence)
            let mut decl_exprs: FxHashMap<&str, &Expression<'_>> = FxHashMap::default();
            let mut decl_order: Vec<&str> = Vec::new();
            for stmt in &ctx.program.body {
                let vd = match stmt {
                    Statement::VariableDeclaration(vd) => Some(vd.as_ref()),
                    Statement::ExportDeclaration(exp) => match &exp.declaration {
                        oxc_ast::ast::Declaration::VariableDeclaration(vd) => Some(vd.as_ref()),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(vd) = vd {
                    for d in &vd.declarations {
                        if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                        {
                            let name = id.name.as_str();
                            if decl_exprs.insert(name, init).is_none() {
                                decl_order.push(name);
                            }
                        }
                    }
                }
            }
            let prev_decl_len = decl_exprs.len();
            collect_esm_thunk_assignments(ctx.program, &mut decl_exprs);
            if decl_exprs.len() > prev_decl_len {
                let mut extra: Vec<&str> = decl_exprs
                    .keys()
                    .copied()
                    .filter(|k| !decl_order.contains(k))
                    .collect();
                extra.sort_unstable();
                decl_order.extend(extra);
            }

            if !static_env.is_empty() {
                // Fixpoint extract across ALL top-level declarations so transitive helper schemas
                // (`const Id = z.string(); const User = z.object({ id: Id }); compile(User)`)
                // converge cleanly without QuickJS.
                let mut resolved_ir: FxHashMap<String, SchemaIr> = FxHashMap::default();
                for _ in 0..10 {
                    let prev = resolved_ir.len();
                    for &v in &decl_order {
                        if resolved_ir.contains_key(v) {
                            continue;
                        }
                        if let Some(&init_expr) = decl_exprs.get(v)
                            && let Some(ir) =
                                static_zod::try_extract_zod_expr_for_binding_with_source(
                                    Some(v),
                                    init_expr,
                                    Some(ctx.source),
                                    &static_env,
                                    &resolved_ir,
                                )
                        {
                                resolved_ir.insert(v.to_string(), ir);
                            }
                    }
                    if resolved_ir.len() == prev {
                        break;
                    }
                }
                for (v, ir) in &resolved_ir {
                    pure_static_schema_vars.insert(v.clone());
                    if root_var_set.contains(v.as_str()) {
                        inspected_map.insert(
                            v.clone(),
                            InspectedSchema {
                                vendor: "zod".to_string(),
                                ir: ir.clone(),
                            },
                        );
                    }
                }

                // Extract inline / compile-arg expressions in-place during a single AST walk
                let mut span_to_tmp: FxHashMap<(usize, usize), String> = FxHashMap::default();
                for (i, &(s, e, _)) in scanner.inline_exprs.iter().enumerate() {
                    span_to_tmp.insert((s, e), format!("__ak_inl_{i}"));
                }
                for (i, site) in scanner.compile_sites.iter().enumerate() {
                    span_to_tmp.insert((site.arg_start, site.arg_end), format!("__ak_cmp_{i}"));
                }
                if !span_to_tmp.is_empty() {
                    struct InlineStaticExtractor<'b> {
                        span_to_tmp: &'b FxHashMap<(usize, usize), String>,
                        source: &'b str,
                        env: &'b static_zod::StaticZodEnv,
                        resolved: &'b FxHashMap<String, SchemaIr>,
                        out: &'b mut FxHashMap<String, InspectedSchema>,
                    }
                    impl<'a> Visit<'a> for InlineStaticExtractor<'_> {
                        fn visit_expression(&mut self, expr: &Expression<'a>) {
                            let sp = expr.span();
                            if let Some(tmp) =
                                self.span_to_tmp.get(&(sp.start as usize, sp.end as usize))
                                && let Some(ir) = static_zod::try_extract_zod_expr_with_source(
                                    expr,
                                    self.source,
                                    self.env,
                                    self.resolved,
                                )
                            {
                                self.out.insert(
                                    tmp.clone(),
                                    InspectedSchema {
                                        vendor: "zod".to_string(),
                                        ir,
                                    },
                                );
                            }
                            walk::walk_expression(self, expr);
                        }
                    }
                    let mut ext = InlineStaticExtractor {
                        span_to_tmp: &span_to_tmp,
                        source: ctx.source,
                        env: &static_env,
                        resolved: &resolved_ir,
                        out: &mut inspected_map,
                    };
                    ext.visit_program(ctx.program);
                }
            }

            if !static_valibot_env.is_empty() {
                let mut resolved_val_ir: FxHashMap<String, SchemaIr> = FxHashMap::default();
                for _ in 0..10 {
                    let prev = resolved_val_ir.len();
                    for &v in &decl_order {
                        if inspected_map.contains_key(v) || resolved_val_ir.contains_key(v) {
                            continue;
                        }
                        if let Some(&init_expr) = decl_exprs.get(v)
                            && let Some(ir) = static_valibot::try_extract_valibot_expr_for_binding(
                                Some(v),
                                init_expr,
                                ctx.source,
                                &static_valibot_env,
                                &resolved_val_ir,
                            ) {
                                resolved_val_ir.insert(v.to_string(), ir);
                            }
                    }
                    if resolved_val_ir.len() == prev {
                        break;
                    }
                }
                for (v, ir) in &resolved_val_ir {
                    pure_static_schema_vars.insert(v.clone());
                    if root_var_set.contains(v.as_str()) {
                        inspected_map.insert(
                            v.clone(),
                            InspectedSchema {
                                vendor: "valibot".to_string(),
                                ir: ir.clone(),
                            },
                        );
                    }
                }

                let mut span_to_tmp: FxHashMap<(usize, usize), String> = FxHashMap::default();
                for (i, &(s, e, _)) in scanner.inline_exprs.iter().enumerate() {
                    let tmp = format!("__ak_inl_{i}");
                    if !inspected_map.contains_key(&tmp) {
                        span_to_tmp.insert((s, e), tmp);
                    }
                }
                for (i, site) in scanner.compile_sites.iter().enumerate() {
                    let tmp = format!("__ak_cmp_{i}");
                    if !inspected_map.contains_key(&tmp) {
                        span_to_tmp.insert((site.arg_start, site.arg_end), tmp);
                    }
                }
                for (i, site) in scanner.valibot_inline_sites.iter().enumerate() {
                    let tmp = format!("__ak_vi_{i}");
                    if !inspected_map.contains_key(&tmp) {
                        span_to_tmp.insert((site.schema_start, site.schema_end), tmp);
                    }
                }
                if !span_to_tmp.is_empty() {
                    struct InlineValibotExtractor<'b> {
                        span_to_tmp: &'b FxHashMap<(usize, usize), String>,
                        source: &'b str,
                        env: &'b static_valibot::StaticValibotEnv,
                        resolved: &'b FxHashMap<String, SchemaIr>,
                        out: &'b mut FxHashMap<String, InspectedSchema>,
                    }
                    impl<'a> Visit<'a> for InlineValibotExtractor<'_> {
                        fn visit_expression(&mut self, expr: &Expression<'a>) {
                            let sp = expr.span();
                            if let Some(tmp) =
                                self.span_to_tmp.get(&(sp.start as usize, sp.end as usize))
                                && let Some(ir) =
                                    static_valibot::try_extract_valibot_expr_for_binding(
                                        None,
                                        expr,
                                        self.source,
                                        self.env,
                                        self.resolved,
                                    )
                                {
                                    self.out.insert(
                                        tmp.clone(),
                                        InspectedSchema {
                                            vendor: "valibot".to_string(),
                                            ir,
                                        },
                                    );
                                }
                            walk::walk_expression(self, expr);
                        }
                    }
                    let mut ext = InlineValibotExtractor {
                        span_to_tmp: &span_to_tmp,
                        source: ctx.source,
                        env: &static_valibot_env,
                        resolved: &resolved_val_ir,
                        out: &mut inspected_map,
                    };
                    ext.visit_program(ctx.program);
                }
            }
        }

        // 3b. QuickJS sandbox fallback ONLY for targets not resolved statically above!
        // Isolate per-root slices, pre-filter roots that pull in external runtime imports
        // (e.g. `cloudflare:workers`, `node:*`) or exceed slice byte caps, wrap each extra
        // expression in its own `try/catch`, and fall back per-item under a strict file budget
        // so one un-evaluable schema NEVER kills sibling schemas or stalls compile time.
        struct FallbackItem {
            target: String,
            roots: Vec<String>,
            all_refs: Vec<String>,
            extra_expr: Option<String>,
            is_json_schema: bool,
        }

        let mut fallback_items: Vec<FallbackItem> = Vec::new();
        let mut fallback_reasons: FxHashMap<String, FallbackSchema> = FxHashMap::default();

        for v in &root_vars {
            if !inspected_map.contains_key(v) {
                fallback_items.push(FallbackItem {
                    target: v.clone(),
                    roots: vec![v.clone()],
                    all_refs: vec![v.clone()],
                    extra_expr: None,
                    is_json_schema: false,
                });
            }
        }
        for (i, (tmp, expr_src)) in extra_eval_vars.iter().enumerate() {
            if !inspected_map.contains_key(tmp) {
                let inline_end = scanner.inline_exprs.len();
                let compile_end = inline_end + scanner.compile_sites.len();
                let refs: &[String] = if i < inline_end {
                    &scanner.inline_exprs[i].2
                } else if i < compile_end {
                    &scanner.compile_sites[i - inline_end].refs
                } else {
                    &scanner.valibot_inline_sites[i - compile_end].refs
                };
                let roots: Vec<String> = refs
                    .iter()
                    .filter(|r| decl_inits.contains_key(*r))
                    .cloned()
                    .collect();
                fallback_items.push(FallbackItem {
                    target: tmp.clone(),
                    roots,
                    all_refs: refs.to_vec(),
                    extra_expr: Some(expr_src.clone()),
                    is_json_schema: false,
                });
            }
        }

        for (i, site) in scanner.json_schema_sites.iter().enumerate() {
            let roots: Vec<String> = site
                .refs
                .iter()
                .filter(|r| decl_inits.contains_key(*r))
                .cloned()
                .collect();
            let tmp = format!("__ak_js_{i}");
            fallback_items.push(FallbackItem {
                target: tmp,
                roots,
                all_refs: site.refs.clone(),
                extra_expr: Some(ctx.source[site.call_start..site.call_end].to_string()),
                is_json_schema: true,
            });
        }

        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        let mut folded_json_schemas: FxHashMap<String, String> = FxHashMap::default();
        if !fallback_items.is_empty() {
            const MAX_QJS_ITEM_SLICE_BYTES: usize = 1_000_000;
            const MAX_QJS_BATCH_SLICE_BYTES: usize = 1_400_000;
            const QJS_TOTAL_FILE_BUDGET_NS: u64 = 1_500_000_000;

            let slice_index = BundleSliceIndex::build(ctx.program, ctx.source);
            let mut eligible: Vec<(&FallbackItem, SlicePlan)> = Vec::new();
            let mut skipped_external = 0usize;
            let mut skipped_oversized = 0usize;

            for item in &fallback_items {
                let plan = slice_index.plan_for_roots(&item.roots, &item.all_refs);
                if plan.uses_external_import {
                    skipped_external += 1;
                    continue;
                }
                if plan.slice_bytes > MAX_QJS_ITEM_SLICE_BYTES {
                    skipped_oversized += 1;
                    continue;
                }
                eligible.push((item, plan));
            }

            if skipped_external > 0 || skipped_oversized > 0 {
                diagnostics.push(Diagnostic::warning(
                    "schema",
                    "schema.quickjs.skipped_unevaluable",
                    format!(
                        "Skipped QuickJS fallback for {skipped_external} external-import and {skipped_oversized} oversized schema root(s)"
                    ),
                    None,
                ));
            }

            if !eligible.is_empty() {
                let file_deadline = monotonic_nanos().saturating_add(QJS_TOTAL_FILE_BUDGET_NS);

                // Compute union of eligible slices for a single fast batch attempt.
                let mut combined_roots: Vec<String> = Vec::new();
                let mut combined_refs: Vec<String> = Vec::new();
                for (item, _) in &eligible {
                    combined_roots.extend(item.roots.iter().cloned());
                    combined_refs.extend(item.all_refs.iter().cloned());
                }
                combined_roots.sort();
                combined_roots.dedup();
                let batch_plan = slice_index.plan_for_roots(&combined_roots, &combined_refs);

                let mut batch_succeeded = false;
                if batch_plan.slice_bytes <= MAX_QJS_BATCH_SLICE_BYTES {
                    let mut full_slice = slice_index.render(&batch_plan.included);
                    let mut batch_targets: Vec<String> = Vec::new();
                    let mut batch_json_evals: Vec<(String, String)> = Vec::new();
                    for (item, _) in &eligible {
                        if item.is_json_schema {
                            if let Some(expr) = &item.extra_expr {
                                batch_json_evals.push((item.target.clone(), expr.clone()));
                            }
                        } else {
                            if let Some(expr) = &item.extra_expr {
                                // Isolate each extra expression so one throwing schema never
                                // aborts the rest of the batch.
                                full_slice.push_str(&format!(
                                    "var {}; try {{ {} = ({expr}); }} catch (_) {{}}\n",
                                    item.target, item.target
                                ));
                            }
                            batch_targets.push(item.target.clone());
                        }
                    }

                    let batch_timeout = QJS_EVAL_TIMEOUT_NS.min(
                        file_deadline.saturating_sub(monotonic_nanos()).max(1),
                    );
                    if let Ok(qjs_res) = eval_schemas_in_quickjs_with_timeout(
                        &full_slice,
                        &batch_targets,
                        &batch_json_evals,
                        batch_timeout,
                    ) {
                        for (k, v) in qjs_res.compiled {
                            inspected_map.entry(k).or_insert(v);
                        }
                        for (k, fb) in qjs_res.fallbacks {
                            fallback_reasons.entry(k).or_insert(fb);
                        }
                        for (k, js) in qjs_res.json_schemas {
                            folded_json_schemas.insert(k, js);
                        }
                        batch_succeeded = true;
                    }
                }

                // If the combined batch failed (e.g. a shared top-level decl threw) or exceeded
                // the batch byte cap, isolate per item within the remaining file wall-clock budget.
                if !batch_succeeded {
                    let mut last_err: Option<String> = None;
                    for (item, plan) in &eligible {
                        let now = monotonic_nanos();
                        if now >= file_deadline {
                            diagnostics.push(Diagnostic::warning(
                                "schema",
                                "schema.quickjs.budget_exceeded",
                                "QuickJS per-file evaluation budget reached; remaining schemas kept at runtime",
                                None,
                            ));
                            break;
                        }
                        let mut item_slice = slice_index.render(&plan.included);
                        let mut item_targets: Vec<String> = Vec::new();
                        let mut item_json_evals: Vec<(String, String)> = Vec::new();
                        if item.is_json_schema {
                            if let Some(expr) = &item.extra_expr {
                                item_json_evals.push((item.target.clone(), expr.clone()));
                            }
                        } else {
                            if let Some(expr) = &item.extra_expr {
                                item_slice.push_str(&format!(
                                    "var {}; try {{ {} = ({expr}); }} catch (_) {{}}\n",
                                    item.target, item.target
                                ));
                            }
                            item_targets.push(item.target.clone());
                        }
                        let per_item_timeout = QJS_PER_ITEM_TIMEOUT_NS
                            .min(file_deadline.saturating_sub(now).max(1));
                        match eval_schemas_in_quickjs_with_timeout(
                            &item_slice,
                            &item_targets,
                            &item_json_evals,
                            per_item_timeout,
                        ) {
                            Ok(qjs_res) => {
                                for (k, v) in qjs_res.compiled {
                                    inspected_map.entry(k).or_insert(v);
                                }
                                for (k, fb) in qjs_res.fallbacks {
                                    fallback_reasons.entry(k).or_insert(fb);
                                }
                                for (k, js) in qjs_res.json_schemas {
                                    folded_json_schemas.insert(k, js);
                                }
                            }
                            Err(err) => {
                                last_err = Some(err.to_string());
                            }
                        }
                    }
                    if let Some(err_msg) = last_err
                        && inspected_map.is_empty()
                        && folded_json_schemas.is_empty()
                    {
                        diagnostics.push(Diagnostic::warning(
                            "schema",
                            "schema.quickjs.eval_error",
                            err_msg,
                            None,
                        ));
                    }
                }
            }
        }

        let mut fallback_vendors: FxHashSet<String> = FxHashSet::default();
        for (k, fb) in &fallback_reasons {
            fallback_vendors.insert(fb.vendor.clone());
            let span = decl_inits
                .get(k)
                .map(|&(_, s, e)| (s, e))
                .or_else(|| {
                    inline_targets
                        .iter()
                        .find(|t| &t.tmp == k)
                        .map(|t| (t.start, t.end))
                });
            diagnostics.push(Diagnostic::fallback(
                "schema",
                format!("schema.{}.fallback", fb.reason),
                format!(
                    "Schema `{k}` ({}) fell back to runtime library ({})",
                    fb.vendor, fb.reason
                ),
                span,
            ));
        }

        for (i, site) in scanner.json_schema_sites.iter().enumerate() {
            let tmp = format!("__ak_js_{i}");
            if !folded_json_schemas.contains_key(&tmp) {
                fallback_vendors.insert("zod".to_string());
                diagnostics.push(Diagnostic::fallback(
                    "schema",
                    "schema.json_schema.fallback",
                    "toJSONSchema() call could not be folded statically; retained runtime call",
                    Some((site.call_start, site.call_end)),
                ));
            }
        }

        if inspected_map.is_empty() && folded_json_schemas.is_empty() {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        // 4. Fixed-point escape pruning: never replace a top-level schema binding `S` if an
        //    uncompiled combinator (e.g. `S.extend(...)`, `z.object({ id: S })`, `S.optional()`)
        //    still requires `S`'s full runtime schema object!
        let mut safe_root_vars: FxHashSet<String> = root_vars
            .iter()
            .filter(|v| inspected_map.contains_key(*v) && decl_inits.contains_key(*v))
            .cloned()
            .collect();

        // Map every `compile(...)` call span `(start, end)` to its owning binding (if any),
        // including top-level `const`/`export const` declarations, `__esm` top-level assignments
        // (`S = compile(...)`), local `const local = compile(...)` bindings, and chained member
        // calls (`compile(...).extend(...)`) so NO compiled site can ever break downstream
        // schema combinator calls.
        let compile_span_set: FxHashSet<(usize, usize)> = inline_targets
            .iter()
            .filter(|t| t.kind == CompileSiteKind::ZodCompile)
            .map(|t| (t.start, t.end))
            .collect();
        let compile_parents = if compile_span_set.is_empty() {
            CompileSiteParents::default()
        } else {
            collect_compile_site_parents(ctx.program, &compile_span_set)
        };

        let mut compile_decl_vars: FxHashSet<String> = FxHashSet::default();
        // Owner variable (if any) for each inline_target index (ZodCompile only: `@alloykit/schema`'s
        // `compile()` already returns a compiled validator object and is safely passed to Standard Schema consumers).
        let mut inline_target_owner: Vec<Option<String>> = vec![None; inline_targets.len()];
        // Inline ZodCompile targets that are unsafe to replace directly (e.g. `compile(...).extend(...)`
        // or bound to a local non-top-level variable whose references are not tracked).
        let mut unsafe_inline_targets: FxHashSet<usize> = FxHashSet::default();

        for (idx, target) in inline_targets.iter().enumerate() {
            if target.kind != CompileSiteKind::ZodCompile
                || !inspected_map.contains_key(&target.tmp)
            {
                continue;
            }
            let key = (target.start, target.end);
            if compile_parents.unsafe_direct_use.contains(&key)
                || compile_parents.local_bound.contains(&key)
            {
                unsafe_inline_targets.insert(idx);
                continue;
            }
            let owner = decl_inits
                .iter()
                .find_map(|(vn, &(_, ds, de))| {
                    (ds == target.start && de == target.end).then(|| vn.clone())
                })
                .or_else(|| compile_parents.top_level_assign_owner.get(&key).cloned());
            if let Some(vn) = owner {
                safe_root_vars.insert(vn.clone());
                compile_decl_vars.insert(vn.clone());
                inline_target_owner[idx] = Some(vn);
            }
        }

        let mut static_non_compile_inline_spans: Vec<(usize, usize)> = Vec::new();
        for (i, site) in scanner.json_schema_sites.iter().enumerate() {
            if folded_json_schemas.contains_key(&format!("__ak_js_{i}")) {
                static_non_compile_inline_spans.push((site.call_start, site.call_end));
            }
        }
        for (i, site) in scanner.valibot_inline_sites.iter().enumerate() {
            if inspected_map.contains_key(&format!("__ak_vi_{i}")) {
                static_non_compile_inline_spans.push((site.schema_start, site.schema_end));
            }
        }

        let arktype_vars: FxHashSet<String> = inspected_map
            .iter()
            .filter(|(_, insp)| insp.vendor == "arktype")
            .map(|(k, _)| k.clone())
            .collect();
        let yup_vars: FxHashSet<String> = inspected_map
            .iter()
            .filter(|(_, insp)| insp.vendor == "yup")
            .map(|(k, _)| k.clone())
            .collect();

        // Audit #12 R12-21(a): If user code checks `out instanceof type.errors` (or
        // `instanceof ArkErrors`), compiled plain-Array ArkErrors would break `instanceof`.
        // Retain runtime ArkType cleanly when user code inspects ArkErrors via `instanceof`.
        if !arktype_vars.is_empty() && user_code_uses_arktype_errors_instanceof(ctx) {
            fallback_vendors.insert("arktype".to_string());
            for v in &arktype_vars {
                if safe_root_vars.remove(v) {
                    let span = decl_inits.get(v).map(|&(_, s, e)| (s, e));
                    diagnostics.push(Diagnostic::fallback(
                        "schema",
                        "schema.arktype.errors_instanceof",
                        format!(
                            "ArkType schema `{v}` retained because user code checks `instanceof type.errors` / `ArkErrors`"
                        ),
                        span,
                    ));
                }
            }
        }

        loop {
            // Recompute `skip_spans` on EVERY iteration so if a compiled binding `Extended`
            // escapes and is removed from `safe_root_vars`, its `compile(Base.extend(...))`
            // initializer is NO LONGER skipped on the next iteration — allowing `Base` to
            // transitively escape and stay a real Zod schema!
            let mut skip_spans: Vec<(usize, usize)> = static_non_compile_inline_spans.clone();
            for (idx, t) in inline_targets.iter().enumerate() {
                if !inspected_map.contains_key(&t.tmp) || unsafe_inline_targets.contains(&idx) {
                    continue;
                }
                if inline_target_owner[idx]
                    .as_ref()
                    .is_none_or(|vn| safe_root_vars.contains(vn))
                {
                    skip_spans.push((t.start, t.end));
                }
            }
            for v in &safe_root_vars {
                if let Some(&(_, s, e)) = decl_inits.get(v) {
                    skip_spans.push((s, e));
                }
            }
            let mut esc = SchemaEscapeVisitor {
                safe_vars: &safe_root_vars,
                compile_decl_vars: &compile_decl_vars,
                arktype_vars: &arktype_vars,
                yup_vars: &yup_vars,
                hono_wrapper_fns: &hono_wrapper_fns,
                blocked_openapi_wrappers: &blocked_openapi_wrappers,
                has_hono_validator: !hono_validator_fns.is_empty() && !has_openapi_spec_gen,
                valibot_call_fns: &valibot_call_fns,
                skip_spans: &skip_spans,
                scope: ScopeStack::new(),
                escaped: FxHashSet::default(),
            };
            esc.visit_program(ctx.program);
            if esc.escaped.is_empty() {
                break;
            }
            for v in esc.escaped {
                if let Some(insp) = inspected_map.get(&v) {
                    fallback_vendors.insert(insp.vendor.clone());
                } else if compile_decl_vars.contains(&v) {
                    fallback_vendors.insert("zod".to_string());
                }
                let span = decl_inits.get(&v).map(|&(_, s, e)| (s, e));
                diagnostics.push(Diagnostic::fallback(
                    "schema",
                    "schema.escape.fallback",
                    format!("Schema `{v}` escaped to uncompiled combinator; retained runtime object"),
                    span,
                ));
                safe_root_vars.remove(&v);
            }
        }

        // 4b. Dead pure helper schema pruning (e.g. `const Desc = z.object(...); const Manifest = z.object({ config: Desc });`):
        //     Once `Manifest` (or inline `Base.array()`) compiles AOT, intermediate helper schemas
        //     in `pure_static_schema_vars` with ZERO remaining live references or exports are dead
        //     pure allocations whose initializers still pin runtime `zod`/`valibot` constructors
        //     in `erase.rs`. Replace their dead initializers with `void 0` so full library erasure succeeds.
        let mut dead_helper_schema_vars: FxHashSet<String> = FxHashSet::default();
        if !pure_static_schema_vars.is_empty() && (!safe_root_vars.is_empty() || !inline_targets.is_empty()) {
            let mut exported_names: FxHashSet<String> = FxHashSet::default();
            for stmt in &ctx.program.body {
                if let Statement::ExportDeclaration(exp) = stmt {
                    if let oxc_ast::ast::Declaration::VariableDeclaration(vd) = &exp.declaration {
                        for d in &vd.declarations {
                            let mut names = Vec::new();
                            collect_binding_names_owned(&d.id, &mut names);
                            exported_names.extend(names);
                        }
                    }
                } else if let Statement::ExportNamedDeclaration(exp) = stmt {
                    for s in &exp.specifiers {
                        exported_names.insert(s.local.name().as_str().to_string());
                    }
                } else if let Statement::ExportDefaultDeclaration(exp) = stmt
                    && let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) =
                        &exp.declaration
                {
                    exported_names.insert(id.name.as_str().to_string());
                }
            }

            // Build the final replaced-span set (compiled root vars + compiled inline targets + json schemas).
            let mut replaced_spans: Vec<(usize, usize)> = static_non_compile_inline_spans.clone();
            for (idx, t) in inline_targets.iter().enumerate() {
                if !inspected_map.contains_key(&t.tmp) || unsafe_inline_targets.contains(&idx) {
                    continue;
                }
                if inline_target_owner[idx]
                    .as_ref()
                    .is_none_or(|vn| safe_root_vars.contains(vn))
                {
                    replaced_spans.push((t.start, t.end));
                }
            }
            for v in &safe_root_vars {
                if let Some(&(_, s, e)) = decl_inits.get(v) {
                    replaced_spans.push((s, e));
                }
            }

            // Candidates: all pure static schema vars that are not exported and have a known init span.
            let mut candidate_dead: FxHashSet<String> = pure_static_schema_vars
                .iter()
                .filter(|v| !exported_names.contains(*v) && decl_inits.contains_key(*v))
                .cloned()
                .collect();

            // Fixpoint: keep removing any candidate referenced outside (replaced_spans U candidate_dead init spans).
            loop {
                let mut skip = replaced_spans.clone();
                for v in &candidate_dead {
                    if let Some(&(_, s, e)) = decl_inits.get(v) {
                        skip.push((s, e));
                    }
                }
                struct LiveSchemaRefScan<'a> {
                    tracked: &'a FxHashSet<String>,
                    skip: &'a [(usize, usize)],
                    scope: ScopeStack<'a>,
                    live: FxHashSet<String>,
                }
                impl<'a> Visit<'a> for LiveSchemaRefScan<'a> {
                    fn visit_expression(&mut self, expr: &Expression<'a>) {
                        let sp = expr.span();
                        let s = sp.start as usize;
                        let e = sp.end as usize;
                        if self.skip.iter().any(|&(ss, se)| s >= ss && e <= se) {
                            return;
                        }
                        walk::walk_expression(self, expr);
                    }
                    fn visit_function(
                        &mut self,
                        func: &oxc_ast::ast::Function<'a>,
                        flags: oxc_syntax::scope::ScopeFlags,
                    ) {
                        let mark = self.scope.mark();
                        let pred = |n: &str| self.tracked.contains(n);
                        if let Some(id) = &func.id {
                            self.scope.push_if(id.name.as_str(), pred);
                        }
                        for p in &func.params.items {
                            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
                        }
                        if let Some(r) = &func.params.rest {
                            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
                        }
                        walk::walk_function(self, func, flags);
                        self.scope.pop_to(mark);
                    }
                    fn visit_arrow_function_expression(
                        &mut self,
                        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
                    ) {
                        let mark = self.scope.mark();
                        let pred = |n: &str| self.tracked.contains(n);
                        for p in &arrow.params.items {
                            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
                        }
                        if let Some(r) = &arrow.params.rest {
                            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
                        }
                        walk::walk_arrow_function_expression(self, arrow);
                        self.scope.pop_to(mark);
                    }
                    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
                        let mark = self.scope.mark();
                        let pred = |n: &str| self.tracked.contains(n);
                        for st in &block.body {
                            push_stmt_decl_names_filtered(st, &mut self.scope, &pred);
                        }
                        walk::walk_block_statement(self, block);
                        self.scope.pop_to(mark);
                    }
                    fn visit_identifier_reference(
                        &mut self,
                        it: &oxc_ast::ast::IdentifierReference<'a>,
                    ) {
                        let name = it.name.as_str();
                        if !self.scope.is_shadowed(name) && self.tracked.contains(name) {
                            self.live.insert(name.to_string());
                        }
                    }
                }
                let mut scan = LiveSchemaRefScan {
                    tracked: &candidate_dead,
                    skip: &skip,
                    scope: ScopeStack::new(),
                    live: FxHashSet::default(),
                };
                scan.visit_program(ctx.program);
                if scan.live.is_empty() {
                    break;
                }
                for v in scan.live {
                    candidate_dead.remove(&v);
                }
            }

            for v in candidate_dead {
                // If a compiled root var (e.g. `bc` only used via compiled `bc.array().parse()`)
                // has zero live references left, drop it from `safe_root_vars` too so we emit `void 0`
                // instead of a dead duplicate parser.
                safe_root_vars.remove(&v);
                dead_helper_schema_vars.insert(v);
            }
        }

        // 5. Emit monomorphic parsers for every safe compiled schema var, inline zValidator schema, and compile() site.
        // Pre-count Valibot & Zod parsers to decide whether to hoist shared module-level helpers
        // (`__ak_vpath` + `__ak_vfiss` for Valibot, `__ak_zerr` for Zod) once per bundle (>= 2 schemas).
        let mut valibot_emit_count = 0usize;
        let mut zod_emit_count = 0usize;
        for var_name in &root_vars {
            if !safe_root_vars.contains(var_name) || compile_decl_vars.contains(var_name) {
                continue;
            }
            if let Some(insp) = inspected_map.get(var_name) {
                if insp.vendor == "valibot" {
                    valibot_emit_count += 1;
                } else if insp.vendor == "zod" {
                    zod_emit_count += 1;
                }
            }
        }
        for (idx, target) in inline_targets.iter().enumerate() {
            let Some(insp) = inspected_map.get(&target.tmp) else {
                continue;
            };
            let is_escaped_zod = target.kind == CompileSiteKind::ZodCompile
                && (unsafe_inline_targets.contains(&idx)
                    || inline_target_owner[idx]
                        .as_ref()
                        .is_some_and(|vn| !safe_root_vars.contains(vn)));
            if is_escaped_zod {
                continue;
            }
            if unsafe_inline_targets.contains(&idx) {
                continue;
            }
            match target.kind {
                CompileSiteKind::ZodCompile => zod_emit_count += 1,
                CompileSiteKind::InlineValidator => {
                    if insp.vendor == "valibot" {
                        valibot_emit_count += 1;
                    } else if insp.vendor == "zod" {
                        zod_emit_count += 1;
                    }
                }
                _ => {}
            }
        }
        for (i, _) in scanner.valibot_inline_sites.iter().enumerate() {
            let tmp = format!("__ak_vi_{i}");
            if inspected_map
                .get(&tmp)
                .is_some_and(|insp| insp.vendor == "valibot")
            {
                valibot_emit_count += 1;
            }
        }
        // Detect user-code references to ZodError (err instanceof ZodError / new ZodError(...))
        // and prettifyError(err) when 100% of Zod schemas compile AOT with zero fallbacks, so we
        // can lower them to __ak_ZodError / __ak_zpretty and unlock full zod package erasure.
        let mut zod_error_edits: Vec<TextEdit> = Vec::new();
        let mut zod_prettify_edits: Vec<TextEdit> = Vec::new();
        let mut force_shared_zod = false;
        let mut emit_zod_prettify = false;
        if zod_emit_count > 0
            && !fallback_vendors.contains("zod")
            && !has_openapi_spec_gen
            && !ctx.source.contains("__ak_zerr")
            && !ctx.source.contains("__ak_ZodError")
            && !ctx.source.contains("__ak_zpretty")
        {
            let mut zod_error_vars: FxHashSet<String> = FxHashSet::default();
            let mut prettify_error_vars: FxHashSet<String> = FxHashSet::default();
            for stmt in &ctx.program.body {
                if let Statement::ImportDeclaration(imp) = stmt
                    && imp
                        .source
                        .value
                        .as_str()
                        .is_some_and(|s| s == "zod" || s.starts_with("zod/"))
                    && let Some(specs) = &imp.specifiers
                {
                    for spec in specs {
                        if let oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(s) = spec {
                            let orig = s.imported.name().as_str();
                            if orig == "ZodError" || orig == "$ZodError" {
                                zod_error_vars.insert(s.local.name.as_str().to_string());
                            } else if orig == "prettifyError" {
                                prettify_error_vars.insert(s.local.name.as_str().to_string());
                            }
                        }
                    }
                }
                let sp = stmt.span();
                match stmt {
                    Statement::VariableDeclaration(vd) => {
                        for d in &vd.declarations {
                            if let (
                                BindingPattern::BindingIdentifier(id),
                                Some(init),
                            ) = (&d.id, &d.init)
                            {
                                let d_sp = d.span();
                                let d_pkg = ctx
                                    .provenance
                                    .map(|p| p.pkg_at(d_sp.start as usize))
                                    .unwrap_or("");
                                if d_pkg != "zod" {
                                    continue;
                                }
                                if let Expression::CallExpression(call) = unwrap_parens(init)
                                    && call.arguments.len() >= 2
                                    && let Some(Expression::StringLiteral(lit)) = call
                                        .arguments
                                        .first()
                                        .and_then(|a| a.as_expression())
                                        .map(unwrap_parens)
                                    && matches!(
                                        lit.value.as_str(),
                                        Some("ZodError") | Some("$ZodError")
                                    )
                                {
                                    zod_error_vars.insert(id.name.as_str().to_string());
                                }
                            }
                        }
                    }
                    Statement::FunctionDeclaration(f) => {
                        if ctx
                            .provenance
                            .is_some_and(|p| p.pkg_at(sp.start as usize) == "zod")
                            && let Some(id) = &f.id
                        {
                            let f_text = &ctx.source[sp.start as usize..sp.end as usize];
                            if f_text.contains("✖ ")
                                && f_text.contains("→ at ")
                                && f_text.contains(".issues")
                            {
                                prettify_error_vars.insert(id.name.as_str().to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(prov) = ctx.provenance {
                for (local, origin) in &prov.cross_chunk_imports().symbols {
                    if origin.package == "zod" {
                        match origin.original_name.as_deref() {
                            Some("ZodError") | Some("$ZodError") => {
                                zod_error_vars.insert(local.clone());
                            }
                            Some("prettifyError") => {
                                prettify_error_vars.insert(local.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }
            if !zod_error_vars.is_empty() || !prettify_error_vars.is_empty() {
                struct ZodUtilRefCollector<'s> {
                    zod_error_vars: &'s FxHashSet<String>,
                    prettify_error_vars: &'s FxHashSet<String>,
                    scope: ScopeStack<'s>,
                    safe_zod_error_spans: Vec<(usize, usize)>,
                    unsafe_zod_error_ref: bool,
                    prettify_spans: Vec<(usize, usize)>,
                    in_safe_zod_error_pos: bool,
                }
                impl<'a> Visit<'a> for ZodUtilRefCollector<'a> {
                    fn visit_function(
                        &mut self,
                        func: &oxc_ast::ast::Function<'a>,
                        flags: oxc_syntax::scope::ScopeFlags,
                    ) {
                        let mark = self.scope.mark();
                        let pred = |n: &str| {
                            self.zod_error_vars.contains(n) || self.prettify_error_vars.contains(n)
                        };
                        if let Some(id) = &func.id {
                            self.scope.push_if(id.name.as_str(), pred);
                        }
                        for p in &func.params.items {
                            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
                        }
                        if let Some(r) = &func.params.rest {
                            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
                        }
                        walk::walk_function(self, func, flags);
                        self.scope.pop_to(mark);
                    }
                    fn visit_arrow_function_expression(
                        &mut self,
                        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
                    ) {
                        let mark = self.scope.mark();
                        let pred = |n: &str| {
                            self.zod_error_vars.contains(n) || self.prettify_error_vars.contains(n)
                        };
                        for p in &arrow.params.items {
                            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
                        }
                        if let Some(r) = &arrow.params.rest {
                            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
                        }
                        walk::walk_arrow_function_expression(self, arrow);
                        self.scope.pop_to(mark);
                    }
                    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
                        let mark = self.scope.mark();
                        let pred = |n: &str| {
                            self.zod_error_vars.contains(n) || self.prettify_error_vars.contains(n)
                        };
                        for s in &block.body {
                            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
                        }
                        walk::walk_block_statement(self, block);
                        self.scope.pop_to(mark);
                    }
                    fn visit_binary_expression(&mut self, bin: &BinaryExpression<'a>) {
                        self.visit_expression(&bin.left);
                        if bin.operator == BinaryOperator::Instanceof
                            && matches!(
                                unwrap_parens(&bin.right),
                                Expression::Identifier(id)
                                    if self.zod_error_vars.contains(id.name.as_str())
                            )
                        {
                            let prev = self.in_safe_zod_error_pos;
                            self.in_safe_zod_error_pos = true;
                            self.visit_expression(&bin.right);
                            self.in_safe_zod_error_pos = prev;
                        } else {
                            self.visit_expression(&bin.right);
                        }
                    }
                    fn visit_new_expression(&mut self, ne: &oxc_ast::ast::NewExpression<'a>) {
                        if matches!(
                            unwrap_parens(&ne.callee),
                            Expression::Identifier(id)
                                if self.zod_error_vars.contains(id.name.as_str())
                        ) {
                            let prev = self.in_safe_zod_error_pos;
                            self.in_safe_zod_error_pos = true;
                            self.visit_expression(&ne.callee);
                            self.in_safe_zod_error_pos = prev;
                        } else {
                            self.visit_expression(&ne.callee);
                        }
                        for arg in &ne.arguments {
                            self.visit_argument(arg);
                        }
                    }
                    fn visit_identifier_reference(
                        &mut self,
                        it: &oxc_ast::ast::IdentifierReference<'a>,
                    ) {
                        let name = it.name.as_str();
                        if self.scope.is_shadowed(name) {
                            return;
                        }
                        let sp = it.span();
                        if self.zod_error_vars.contains(name) {
                            if self.in_safe_zod_error_pos {
                                self.safe_zod_error_spans
                                    .push((sp.start as usize, sp.end as usize));
                            } else {
                                self.unsafe_zod_error_ref = true;
                            }
                        } else if self.prettify_error_vars.contains(name) {
                            self.prettify_spans
                                .push((sp.start as usize, sp.end as usize));
                        }
                    }
                }
                let mut collector = ZodUtilRefCollector {
                    zod_error_vars: &zod_error_vars,
                    prettify_error_vars: &prettify_error_vars,
                    scope: ScopeStack::new(),
                    safe_zod_error_spans: Vec::new(),
                    unsafe_zod_error_ref: false,
                    prettify_spans: Vec::new(),
                    in_safe_zod_error_pos: false,
                };
                for stmt in &ctx.program.body {
                    if let Statement::VariableDeclaration(vd) = stmt
                        && vd.declarations.len() > 1
                    {
                        for d in &vd.declarations {
                            let sp = d.span();
                            if ctx
                                .provenance
                                .is_some_and(|p| p.pkg_at(sp.start as usize) == "zod")
                            {
                                continue;
                            }
                            if let Some(init) = &d.init {
                                collector.visit_expression(init);
                            }
                        }
                        continue;
                    }
                    let sp = stmt.span();
                    if ctx
                        .provenance
                        .is_some_and(|p| p.pkg_at(sp.start as usize) == "zod")
                    {
                        continue;
                    }
                    collector.visit_statement(stmt);
                }
                if !collector.unsafe_zod_error_ref && !collector.safe_zod_error_spans.is_empty() {
                    force_shared_zod = true;
                    for (s, e) in collector.safe_zod_error_spans {
                        zod_error_edits.push(TextEdit::new(s, e, "__ak_ZodError"));
                    }
                }
                if !collector.prettify_spans.is_empty() {
                    emit_zod_prettify = true;
                    for (s, e) in collector.prettify_spans {
                        zod_prettify_edits.push(TextEdit::new(s, e, "__ak_zpretty"));
                    }
                }
            }
        }

        let use_shared_valibot = valibot_emit_count >= 2
            && !ctx.source.contains("__ak_vpath")
            && !ctx.source.contains("__ak_vfiss");
        let use_shared_zod =
            (zod_emit_count >= 2 || force_shared_zod) && !ctx.source.contains("__ak_zerr");
        let mut used_shared_valibot = false;
        let mut used_shared_zod = force_shared_zod;

        let mut edits = Vec::new();
        let mut hoisted_decls = String::new();
        let mut compiled_sites = 0usize;
        let mut compiled_vendors: FxHashSet<String> = FxHashSet::default();
        edits.extend(zod_error_edits);
        edits.extend(zod_prettify_edits);
        for v in &dead_helper_schema_vars {
            if let Some(&(_, init_start, init_end)) = decl_inits.get(v) {
                edits.push(TextEdit::new(init_start, init_end, "void 0"));
            }
        }

        for (idx, var_name) in root_vars.iter().enumerate() {
            if !safe_root_vars.contains(var_name) || compile_decl_vars.contains(var_name) {
                continue;
            }
            let Some(insp) = inspected_map.get(var_name) else {
                continue;
            };
            let Some(&(_, init_start, init_end)) = decl_inits.get(var_name) else {
                continue;
            };
            let prefix = format!("__ak_z{idx}");
            let parser_expr = match insp.vendor.as_str() {
                "valibot" => {
                    compiled_vendors.insert("valibot".to_string());
                    if use_shared_valibot {
                        used_shared_valibot = true;
                        emit_valibot_parser_shared(&insp.ir, &prefix)
                    } else {
                        emit_valibot_parser(&insp.ir, &prefix)
                    }
                }
                "arktype" => {
                    compiled_vendors.insert("arktype".to_string());
                    emit_arktype_parser(&insp.ir, &prefix)
                }
                "yup" => {
                    compiled_vendors.insert("yup".to_string());
                    emit_yup_parser(&insp.ir, &prefix)
                }
                _ => {
                    compiled_vendors.insert("zod".to_string());
                    if use_shared_zod {
                        used_shared_zod = true;
                        emit_zod_parser_shared(&insp.ir, &prefix)
                    } else {
                        emit_zod_parser(&insp.ir, &prefix)
                    }
                }
            };
            edits.push(TextEdit::new(init_start, init_end, parser_expr));
            diagnostics.push(Diagnostic::compiled(
                "schema",
                "schema.compiled",
                format!("Compiled {} schema `{var_name}` AOT", insp.vendor),
                Some((init_start, init_end)),
            ));
            compiled_sites += 1;
        }

        // Escaped Zod v4 `compile(S, opts?)` owners eligible for direct `.parse`/`.safeParse`
        // call-site AOT rewriting while `S` stays a raw uncompiled Zod schema for `.extend()`.
        let mut unwrapped_zod_owners: FxHashMap<String, (usize, &InspectedSchema)> =
            FxHashMap::default();

        for (idx, target) in inline_targets.iter().enumerate() {
            let Some(insp) = inspected_map.get(&target.tmp) else {
                continue;
            };
            let is_unsafe_direct = unsafe_inline_targets.contains(&idx);
            let is_escaped_owner = target.kind == CompileSiteKind::ZodCompile
                && inline_target_owner[idx]
                    .as_ref()
                    .is_some_and(|vn| !safe_root_vars.contains(vn));
            if is_unsafe_direct || is_escaped_owner {
                fallback_vendors.insert(insp.vendor.clone());
                // For escaped Zod v4 `compile(S, pureOpts?)`, strip ONLY the `compile(..., opts?)`
                // wrapper so the schema stays a genuine Zod schema (`.extend()`, `.pick()`, etc.
                // work natively) with ZERO runtime `new Function()` JIT overhead!
                if target.kind == CompileSiteKind::ZodCompile
                    && target.pure_opts
                    && target.arg_start > target.start
                    && target.arg_end > target.arg_start
                    && target.end > target.arg_end
                {
                    edits.push(TextEdit::new(target.start, target.arg_start, "("));
                    edits.push(TextEdit::new(target.arg_end, target.end, ")"));
                    diagnostics.push(Diagnostic::compiled(
                        "schema",
                        "schema.zod.compile_unwrapped",
                        "Unwrapped escaped Zod compile() wrapper to raw schema",
                        Some((target.start, target.end)),
                    ));
                    compiled_sites += 1;
                    if is_escaped_owner
                        && let Some(vn) = &inline_target_owner[idx]
                        && !ctx.source.contains(&format!("__ak_zu{idx}"))
                    {
                        unwrapped_zod_owners.insert(vn.clone(), (idx, insp));
                    }
                }
                continue;
            }
            let prefix = format!("__ak_zi{idx}");
            let replacement = match target.kind {
                CompileSiteKind::AlloykitCompile => {
                    compiled_vendors.insert(insp.vendor.clone());
                    emit_alloykit_compiled_parser(&insp.ir, &prefix, &insp.vendor)
                }
                CompileSiteKind::AlloykitCompileJson => {
                    compiled_vendors.insert(insp.vendor.clone());
                    emit_json_parser(&insp.ir, &prefix)
                }
                CompileSiteKind::AlloykitCompileStringify => {
                    compiled_vendors.insert(insp.vendor.clone());
                    emit_stringify(&insp.ir, &prefix)
                }
                CompileSiteKind::ZodCompile => {
                    compiled_vendors.insert("zod".to_string());
                    // Zod v4 z.compile(S) returns a schema object ({ parse, safeParse, ... })!
                    if use_shared_zod {
                        used_shared_zod = true;
                        emit_zod_parser_shared(&insp.ir, &prefix)
                    } else {
                        emit_zod_parser(&insp.ir, &prefix)
                    }
                }
                CompileSiteKind::InlineValidator => match insp.vendor.as_str() {
                    "valibot" => {
                        compiled_vendors.insert("valibot".to_string());
                        if use_shared_valibot {
                            used_shared_valibot = true;
                            emit_valibot_parser_shared(&insp.ir, &prefix)
                        } else {
                            emit_valibot_parser(&insp.ir, &prefix)
                        }
                    }
                    "arktype" => {
                        compiled_vendors.insert("arktype".to_string());
                        emit_arktype_parser(&insp.ir, &prefix)
                    }
                    "yup" => {
                        compiled_vendors.insert("yup".to_string());
                        emit_yup_parser(&insp.ir, &prefix)
                    }
                    _ => {
                        compiled_vendors.insert("zod".to_string());
                        if use_shared_zod {
                            used_shared_zod = true;
                            emit_zod_parser_shared(&insp.ir, &prefix)
                        } else {
                            emit_zod_parser(&insp.ir, &prefix)
                        }
                    }
                },
            };
            if target.kind == CompileSiteKind::InlineValidator
                && insp.vendor == "zod"
                && !ctx.source.contains(&prefix)
            {
                hoisted_decls.push_str(&format!("\nconst {prefix} = {replacement};\n"));
                edits.push(TextEdit::new(target.start, target.end, prefix));
            } else {
                edits.push(TextEdit::new(target.start, target.end, replacement));
            }
            diagnostics.push(Diagnostic::compiled(
                "schema",
                "schema.compiled",
                format!("Compiled {} inline/compile site AOT", insp.vendor),
                Some((target.start, target.end)),
            ));
            compiled_sites += 1;
        }

        // Rewrite safe direct `.parse` / `.safeParse` / `.parseAsync` / `.safeParseAsync` calls
        // on unwrapped escaped Zod v4 `compile()` bindings to a hoisted AOT validator while
        // keeping the binding itself as a raw Zod schema for `.extend()` / `.pick()` / etc.
        if !unwrapped_zod_owners.is_empty() {
            let mut uw_vis = UnwrappedZodCallCollector {
                tracked: unwrapped_zod_owners.keys().cloned().collect(),
                scope: ScopeStack::new(),
                write_counts: FxHashMap::default(),
                call_sites: FxHashMap::default(),
            };
            uw_vis.visit_program(ctx.program);
            let mut ordered: Vec<(&String, &(usize, &InspectedSchema))> =
                unwrapped_zod_owners.iter().collect();
            ordered.sort_by_key(|(_, (idx, _))| *idx);
            for (vn, &(idx, insp)) in ordered {
                if uw_vis.write_counts.get(vn).copied().unwrap_or(0) != 1 {
                    continue;
                }
                let Some(sites) = uw_vis.call_sites.get(vn) else {
                    continue;
                };
                if sites.is_empty() {
                    continue;
                }
                let helper_name = format!("__ak_zu{idx}");
                let parser_expr = if use_shared_zod {
                    used_shared_zod = true;
                    emit_zod_parser_shared(&insp.ir, &helper_name)
                } else {
                    emit_zod_parser(&insp.ir, &helper_name)
                };
                hoisted_decls.push_str(&format!("\nconst {helper_name} = {parser_expr};\n"));
                for &(obj_start, obj_end) in sites {
                    edits.push(TextEdit::new(obj_start, obj_end, helper_name.clone()));
                }
                diagnostics.push(Diagnostic::compiled(
                    "schema",
                    "schema.zod.escaped_call_compiled",
                    format!(
                        "Compiled {} direct parse call(s) on escaped Zod schema `{vn}` AOT",
                        sites.len()
                    ),
                    sites.first().copied(),
                ));
                compiled_sites += sites.len();
            }
        }

        for (i, site) in scanner.json_schema_sites.iter().enumerate() {
            let tmp = format!("__ak_js_{i}");
            let Some(json_str) = folded_json_schemas.get(&tmp) else {
                continue;
            };
            compiled_vendors.insert("zod".to_string());
            edits.push(TextEdit::new(
                site.call_start,
                site.call_end,
                emit_json_schema_expr(json_str),
            ));
            diagnostics.push(Diagnostic::compiled(
                "schema",
                "schema.json_schema.folded",
                "Folded static JSON Schema expression AOT",
                Some((site.call_start, site.call_end)),
            ));
            compiled_sites += 1;
        }

        // Rewrite 2-arg Valibot calls `v.safeParse(S, x)` / `safeParse(S, x)` -> `S.safeParse(x)`
        // when `S` was compiled AOT so Valibot's runtime wrapper functions become 100% dead!
        for site in &scanner.valibot_call_sites {
            if safe_root_vars.contains(&site.schema_var)
                && inspected_map
                    .get(&site.schema_var)
                    .is_some_and(|insp| insp.vendor == "valibot")
            {
                let arg_src = &ctx.source[site.arg_start..site.arg_end];
                edits.push(TextEdit::new(
                    site.call_start,
                    site.call_end,
                    format!("{}.{}({arg_src})", site.schema_var, site.method),
                ));
            }
        }

        // Hoist & rewrite inline 2-arg Valibot calls `v.parse(v.object(...), x)` / `parse(object(...), x)`
        for (i, site) in scanner.valibot_inline_sites.iter().enumerate() {
            let tmp = format!("__ak_vi_{i}");
            let Some(insp) = inspected_map.get(&tmp) else {
                continue;
            };
            if insp.vendor != "valibot" {
                continue;
            }
            compiled_vendors.insert("valibot".to_string());
            let parser_expr = if use_shared_valibot {
                used_shared_valibot = true;
                emit_valibot_parser_shared(&insp.ir, &tmp)
            } else {
                emit_valibot_parser(&insp.ir, &tmp)
            };
            hoisted_decls.push_str(&format!("\nconst {tmp} = {parser_expr};\n"));
            let val_src = &ctx.source[site.val_start..site.val_end];
            edits.push(TextEdit::new(
                site.call_start,
                site.call_end,
                format!("{tmp}.{}({val_src})", site.method),
            ));
            diagnostics.push(Diagnostic::compiled(
                "schema",
                "schema.compiled",
                format!("Compiled inline valibot `{}` site AOT", site.method),
                Some((site.call_start, site.call_end)),
            ));
            compiled_sites += 1;
        }
        let mut preamble = String::new();
        if used_shared_valibot {
            preamble.push_str(VALIBOT_SHARED_HELPERS);
        }
        if used_shared_zod {
            preamble.push_str(ZOD_SHARED_HELPERS);
        }
        if emit_zod_prettify {
            preamble.push_str(ZOD_PRETTIFY_HELPER);
        }
        preamble.push_str(&hoisted_decls);
        if !preamble.is_empty() {
            let hoist_pos = compute_hoist_insert_pos(ctx.program);
            edits.push(TextEdit::new(hoist_pos, hoist_pos, preamble));
        }

        // Filter any overlapping edits (e.g. an inline expr inside a replaced top-level var)
        edits.sort_by_key(|e| (e.start, std::cmp::Reverse(e.end)));
        let mut non_overlapping: Vec<TextEdit> = Vec::with_capacity(edits.len());
        let mut last_end = 0usize;
        for e in edits {
            if e.start >= last_end {
                last_end = e.end;
                non_overlapping.push(e);
            }
        }

        // Soundness invariant: NEVER partially strip a runtime library if any schema from that
        // vendor fell back or escaped to uncompiled runtime code (or when runtime OpenAPI spec
        // generation is active, since `hono-openapi` introspects native schema metadata at runtime!).
        let mut erased_pkgs: FxHashSet<String> = FxHashSet::default();
        if !has_openapi_spec_gen {
            for vendor in &compiled_vendors {
                if !fallback_vendors.contains(vendor) {
                    erased_pkgs.insert(vendor.clone());
                }
            }
        }

        let mut erasure_init_markers: Vec<&'static str> = Vec::new();
        let mut erasure_decl_markers: Vec<&'static str> = Vec::new();
        if erased_pkgs.contains("zod") {
            erasure_init_markers.push("__zod_global");
            erasure_decl_markers.extend_from_slice(&[
                "$Zod",
                "ZodError",
                "ZodType",
                "ZodString",
                "ZodObject",
                "_zod",
                "new WeakSet([Object.prototype",
            ]);
        }
        if erased_pkgs.contains("valibot") {
            erasure_decl_markers.push("~run");
        }
        if erased_pkgs.contains("arktype") {
            erased_pkgs.insert("@ark/schema".to_string());
            erased_pkgs.insert("@ark/util".to_string());
            erased_pkgs.insert("arkregex".to_string());
            erasure_init_markers.extend_from_slice(&[
                "ArkErrors",
                "StampedFirst.prototype",
                "isArkError",
                "_registryName",
                "registryName",
                "$ark.",
                "registerBuilderCompiler",
                "flagBits",
                "describeDiscriminant",
                "rootKinds",
                "bootstrapOnRead",
                "resolveAmbient",
                "setEngine",
                "keywordPhrases",
                "$arkTypeRegistry",
                "arkExports",
                "typeAttachments",
                "rootSchemaScope",
                "intrinsicBases",
                "intrinsicRoots",
                "Object.assign(regex,",
                "Object.defineProperty(type, \"Record\"",
            ]);
            erasure_decl_markers.extend_from_slice(&[
                "arkKind",
                "ArkErrors",
                "InternalArktypeError",
                "$arkTypeRegistry",
                "arkExports",
                "nodeImplementationsByKind",
                "rootSchemaScope",
            ]);
        }
        if erased_pkgs.contains("yup") {
            erasure_init_markers.extend_from_slice(&[
                "__isYupRef",
                "__isYupSchema__",
                "Schema.prototype",
                "MixedSchema.prototype",
                "BooleanSchema.prototype",
                "StringSchema.prototype",
                "NumberSchema.prototype",
                "DateSchema.prototype",
                "DateSchema.INVALID_DATE",
                "INVALID_DATE",
                "ObjectSchema.prototype",
                "ArraySchema.prototype",
                "TupleSchema.prototype",
            ]);
            erasure_decl_markers.extend_from_slice(&[
                "__isYupSchema__",
                "__isYupRef",
                "ValidationError",
                "MixedSchema",
                "ObjectSchema",
                "StringSchema",
                "NumberSchema",
                "BooleanSchema",
                "ArraySchema",
                "DateSchema",
                "TupleSchema",
            ]);
        }

        AdapterResult {
            edits: non_overlapping,
            compiled_sites,
            erased_packages: erased_pkgs,
            erasure_init_markers,
            erasure_decl_markers,
            diagnostics,
        }
    }
}

fn collect_top_level_decl_names(stmt: &Statement<'_>, out: &mut FxHashSet<String>) {
    let mut names = Vec::new();
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_binding_names(&d.id, &mut names);
            }
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                names.push(id.name.as_str().to_string());
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                names.push(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
    for n in names {
        out.insert(n);
    }
}



fn is_valid_hono_target_str(expr: &Expression<'_>) -> bool {
    if let Expression::StringLiteral(s) = unwrap_parens(expr) {
        return matches!(
            s.value.as_str(),
            Some("json" | "query" | "param" | "header" | "cookie" | "form")
        );
    }
    false
}

fn push_scanner_binding_filtered<'a, F: Fn(&str) -> bool>(
    pat: &BindingPattern<'a>,
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push_if(id.name.as_str(), pred),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_scanner_binding_filtered(&p.value, scope, pred);
            }
            if let Some(r) = &obj.rest {
                push_scanner_binding_filtered(&r.argument, scope, pred);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_scanner_binding_filtered(bp, scope, pred);
                }
            }
            if let Some(r) = &arr.rest {
                push_scanner_binding_filtered(&r.argument, scope, pred);
            }
        }
        BindingPattern::AssignmentPattern(a) => {
            push_scanner_binding_filtered(&a.left, scope, pred)
        }
    }
}

fn push_scanner_stmt_decls<'a, F: Fn(&str) -> bool>(
    stmts: &[Statement<'a>],
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    push_scanner_binding_filtered(&d.id, scope, pred);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    scope.push_if(id.name.as_str(), pred);
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push_if(id.name.as_str(), pred);
                }
            }
            _ => {}
        }
    }
}

/// Detect whether runtime OpenAPI specification generation (`hono-openapi` `generateSpecs`,
/// `openAPISpecs`, `openAPIRouteHandler`, or minified equivalent) is active in this bundle.
/// When active, `hono-openapi`'s `validator(target, schema)` introspects schema metadata at
/// runtime (e.g., `minLength`, `maxLength`, `pattern` via Zod `_zod` / `~standard.jsonSchema`),
/// so schemas passed to `hono-openapi`'s `validator(...)` MUST remain native schema objects.
fn detect_openapi_spec_gen(ctx: &AdapterContext<'_>) -> bool {
    if ctx.source.contains("generateSpecs(")
        || ctx.source.contains("openAPISpecs(")
        || ctx.source.contains("openAPIRouteHandler(")
    {
        return true;
    }
    if let Some(prov) = ctx.provenance {
        for origin in prov.cross_chunk_imports().symbols.values() {
            if origin.package == "hono-openapi"
                && matches!(
                    origin.original_name.as_deref(),
                    Some("generateSpecs" | "openAPISpecs" | "openAPIRouteHandler")
                )
            {
                return true;
            }
        }
    }
    // Minified structural fingerprint: OpenAPI 3.0/3.1 document generation survives esbuild --minify!
    let has_openapi_version = ctx.source.contains("\"3.1.0\"")
        || ctx.source.contains("'3.1.0'")
        || ctx.source.contains("\"3.0.3\"")
        || ctx.source.contains("'3.0.3'")
        || ctx.source.contains("\"3.0.0\"")
        || ctx.source.contains("'3.0.0'");
    if has_openapi_version
        && ctx.source.contains("openapi")
        && ctx.source.contains("paths")
        && (ctx.source.contains("components")
            || ctx.source.contains("requestBody")
            || ctx.source.contains("operationId"))
    {
        return true;
    }
    // SourceMap provenance check: any `hono-openapi` statement/declarator inspecting `.routes`
    // or assembling an `openapi` + `paths` document indicates active runtime spec generation.
    if let Some(prov) = ctx.provenance.filter(|p| p.has_sourcemap()) {
        for stmt in &ctx.program.body {
            let sp = stmt.span();
            if prov.pkg_at(sp.start as usize) == "hono-openapi" {
                let s_text = &ctx.source[sp.start as usize..sp.end as usize];
                if s_text.contains(".routes")
                    || (s_text.contains("openapi") && s_text.contains("paths"))
                {
                    return true;
                }
            }
            if let Statement::VariableDeclaration(vd) = stmt
                && vd.declarations.len() > 1
            {
                for d in &vd.declarations {
                    let dsp = d.span();
                    if prov.pkg_at(dsp.start as usize) == "hono-openapi" {
                        let d_text = &ctx.source[dsp.start as usize..dsp.end as usize];
                        if d_text.contains(".routes")
                            || (d_text.contains("openapi") && d_text.contains("paths"))
                        {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Returns `true` when a 1-hop Hono validator wrapper body attaches OpenAPI metadata
/// (e.g. `hono-openapi`'s `validator(target, schema)` attaching `mw[uniqueSymbol] = ...`
/// or calling `toJsonSchema` / `loadVendor` / `Object.assign(mw, ...)`).
fn is_openapi_validator_wrapper_src(src: &str) -> bool {
    src.contains("uniqueSymbol")
        || src.contains("toJsonSchema")
        || src.contains("jsonSchema")
        || src.contains("loadVendor")
        || src.contains("describeRoute")
        || src.contains("openAPIRouteHandler")
        || src.contains("generateSpecs")
        || src.contains("openAPISpecs")
        || src.contains("standard-openapi")
        || src.contains("Object.assign(")
        || src.contains("]=")
        || src.contains("] =")
}

struct SchemaCallScanner<'a, 's> {
    decl_inits: &'s FxHashMap<String, (usize, usize, usize)>,
    hono_wrapper_fns: &'s FxHashSet<String>,
    blocked_openapi_wrappers: &'s FxHashSet<String>,
    valibot_call_fns: &'s FxHashMap<String, &'static str>,
    zod_compile_fns: &'s FxHashSet<String>,
    alloykit_compile_fns: &'s FxHashSet<String>,
    alloykit_compile_json_fns: &'s FxHashSet<String>,
    alloykit_compile_stringify_fns: &'s FxHashSet<String>,
    zod_namespaces: &'s FxHashSet<String>,
    static_zod_env: &'s static_zod::StaticZodEnv,
    static_valibot_env: &'s static_valibot::StaticValibotEnv,
    has_arktype: bool,
    has_yup: bool,
    has_valibot: bool,
    has_hono_validator: bool,
    scope: ScopeStack<'a>,
    candidates: FxHashSet<String>,
    inline_exprs: Vec<(usize, usize, Vec<String>)>,
    compile_sites: Vec<CompileSite>,
    json_schema_sites: Vec<JsonSchemaSite>,
    valibot_call_sites: Vec<ValibotCallSite>,
    valibot_inline_sites: Vec<ValibotInlineSite>,
}

impl<'a> Visit<'a> for SchemaCallScanner<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        let decls = self.decl_inits;
        let pred = |n: &str| decls.contains_key(n);
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), pred);
        }
        for p in &func.params.items {
            push_scanner_binding_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &func.params.rest {
            push_scanner_binding_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        let decls = self.decl_inits;
        let pred = |n: &str| decls.contains_key(n);
        for p in &arrow.params.items {
            push_scanner_binding_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &arrow.params.rest {
            push_scanner_binding_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let decls = self.decl_inits;
        let pred = |n: &str| decls.contains_key(n);
        push_scanner_stmt_decls(&body.statements, &mut self.scope, &pred);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let decls = self.decl_inits;
        let pred = |n: &str| decls.contains_key(n);
        push_scanner_stmt_decls(&block.body, &mut self.scope, &pred);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let decls = self.decl_inits;
        let pred = |n: &str| decls.contains_key(n);
        if let Some(param) = &clause.param {
            push_scanner_binding_filtered(&param.pattern, &mut self.scope, &pred);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        let decls = self.decl_inits;
        let pred = |n: &str| decls.contains_key(n);
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_scanner_binding_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        let decls = self.decl_inits;
        let pred = |n: &str| decls.contains_key(n);
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_scanner_binding_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        let decls = self.decl_inits;
        let pred = |n: &str| decls.contains_key(n);
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_scanner_binding_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_computed_member_expression(
        &mut self,
        me: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if let Expression::StringLiteral(lit) = unwrap_parens(&me.expression)
            && lit.value.as_str() == Some("~standard")
                && let Expression::Identifier(id) = unwrap_parens(&me.object) {
                    let name = id.name.as_str();
                    if self.decl_inits.contains_key(name) && !self.scope.is_shadowed(name) {
                        self.candidates.insert(name.to_string());
                    }
                }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let callee = unwrap_parens(&call.callee);

        // 1. schemaVar.safeParse / .parse / .assert / .allows / .validateSync / .isValidSync / .cast ...
        if let Expression::StaticMemberExpression(me) = callee {
            let prop = me.property.name.as_str();
            let is_schema_method = matches!(
                prop,
                "safeParse" | "parse" | "safeParseAsync" | "parseAsync"
            ) || (self.has_valibot && prop == "is")
                || (self.has_arktype && matches!(prop, "assert" | "allows"))
                || (self.has_yup
                    && matches!(
                        prop,
                        "validateSync" | "isValidSync" | "validate" | "isValid" | "cast"
                    ));
            if is_schema_method {
                let obj_u = unwrap_parens(&me.object);
                if let Expression::Identifier(id) = obj_u {
                    let name = id.name.as_str();
                    if self.decl_inits.contains_key(name) && !self.scope.is_shadowed(name) {
                        self.candidates.insert(name.to_string());
                    }
                } else if matches!(prop, "safeParse" | "parse" | "safeParseAsync" | "parseAsync")
                    && matches!(obj_u, Expression::CallExpression(_))
                {
                    let mut rc = RefCollector {
                        refs: FxHashSet::default(),
                    };
                    rc.visit_expression(obj_u);
                    let any_shadowed = rc.refs.iter().any(|r| self.scope.is_shadowed(r));
                    let has_zod_root = rc.refs.iter().any(|r| {
                        self.decl_inits.contains_key(r)
                            || self.zod_namespaces.contains(r)
                            || self.static_zod_env.direct_factories.contains_key(r)
                    });
                    if !any_shadowed && has_zod_root {
                        let o_sp = me.object.span();
                        self.inline_exprs.push((
                            o_sp.start as usize,
                            o_sp.end as usize,
                            rc.refs.into_iter().collect(),
                        ));
                    }
                }
                // Also handle v.safeParse(Schema, input) / v.parse(Schema, input) / v.is(Schema, input)
                // (both identifier schemas AND inline expressions like `v.parse(v.object(...), x)`)
                if self.has_valibot
                    && let Some(v_method) = match prop {
                        "safeParse" => Some("safeParse"),
                        "parse" => Some("parse"),
                        "safeParseAsync" => Some("safeParseAsync"),
                        "parseAsync" => Some("parseAsync"),
                        "is" => Some("is"),
                        _ => None,
                    }
                    && call.arguments.len() >= 2
                    && let Some(arg0) = call.arguments[0].as_expression() {
                        let a0u = unwrap_parens(arg0);
                        if let Expression::Identifier(id) = a0u {
                            if self.decl_inits.contains_key(id.name.as_str())
                                && !self.scope.is_shadowed(id.name.as_str())
                            {
                                self.candidates.insert(id.name.as_str().to_string());
                                if call.arguments.len() == 2
                                    && let Some(arg1) = call.arguments[1].as_expression()
                                {
                                    let cs = call.span();
                                    let a1 = arg1.span();
                                    self.valibot_call_sites.push(ValibotCallSite {
                                        call_start: cs.start as usize,
                                        call_end: cs.end as usize,
                                        schema_var: id.name.as_str().to_string(),
                                        method: v_method,
                                        arg_start: a1.start as usize,
                                        arg_end: a1.end as usize,
                                    });
                                }
                            }
                        } else if matches!(a0u, Expression::CallExpression(_)) {
                            let mut rc = RefCollector {
                                refs: FxHashSet::default(),
                            };
                            rc.visit_expression(a0u);
                            let s_sp = arg0.span();
                            if call.arguments.len() == 2
                                && let Some(arg1) = call.arguments[1].as_expression()
                            {
                                let cs = call.span();
                                let a1 = arg1.span();
                                self.valibot_inline_sites.push(ValibotInlineSite {
                                    call_start: cs.start as usize,
                                    call_end: cs.end as usize,
                                    schema_start: s_sp.start as usize,
                                    schema_end: s_sp.end as usize,
                                    method: v_method,
                                    val_start: a1.start as usize,
                                    val_end: a1.end as usize,
                                    refs: rc.refs.into_iter().collect(),
                                });
                            } else {
                                self.inline_exprs.push((
                                    s_sp.start as usize,
                                    s_sp.end as usize,
                                    rc.refs.into_iter().collect(),
                                ));
                            }
                        }
                    }
            }
            // Handle namespace Hono validator calls (`ns.validator("json", schema)` / `ns.sValidator(...)`)
            if (matches!(prop, "zValidator" | "sValidator" | "vValidator")
                || (prop == "validator" && self.has_hono_validator))
                && call.arguments.len() >= 2
                && let (Some(a0), Some(a1)) = (
                    call.arguments[0].as_expression(),
                    call.arguments[1].as_expression(),
                )
                && is_valid_hono_target_str(a0)
            {
                let a1u = unwrap_parens(a1);
                if let Expression::Identifier(sid) = a1u {
                    if self.decl_inits.contains_key(sid.name.as_str()) {
                        self.candidates.insert(sid.name.as_str().to_string());
                    }
                } else if !matches!(
                    a1u,
                    Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
                ) {
                    let mut rc = RefCollector {
                        refs: FxHashSet::default(),
                    };
                    rc.visit_expression(a1u);
                    let sp = a1.span();
                    self.inline_exprs.push((
                        sp.start as usize,
                        sp.end as usize,
                        rc.refs.into_iter().collect(),
                    ));
                }
            }
            // Static JSON Schema folding: `z.toJSONSchema(S, opts?)` or `S["~standard"].jsonSchema.input/output(opts)`
            let is_to_json_schema = prop == "toJSONSchema"
                && !call.arguments.is_empty()
                && call.arguments.len() <= 2
                && matches!(
                    unwrap_parens(&me.object),
                    Expression::Identifier(obj_id) if self.zod_namespaces.contains(obj_id.name.as_str())
                );
            let is_std_json_schema = matches!(prop, "input" | "output")
                && call.arguments.len() <= 1
                && matches!(
                    unwrap_parens(&me.object),
                    Expression::StaticMemberExpression(inner_me)
                        if inner_me.property.name.as_str() == "jsonSchema"
                        && matches!(
                            unwrap_parens(&inner_me.object),
                            Expression::ComputedMemberExpression(cme)
                                if matches!(
                                    unwrap_parens(&cme.expression),
                                    Expression::StringLiteral(s) if s.value.as_str() == Some("~standard")
                                )
                        )
                );
            if is_to_json_schema || is_std_json_schema {
                let mut rc = RefCollector {
                    refs: FxHashSet::default(),
                };
                rc.visit_call_expression(call);
                // Only fold if every free identifier inside the call expression is a top-level decl
                // (prevents folding dynamic parameters like `z.toJSONSchema(S, { target })`!)
                let all_top_level = rc.refs.iter().all(|r| self.decl_inits.contains_key(r));
                if all_top_level {
                    let cs = call.span();
                    self.json_schema_sites.push(JsonSchemaSite {
                        call_start: cs.start as usize,
                        call_end: cs.end as usize,
                        refs: rc.refs.into_iter().collect(),
                    });
                    return;
                }
            }
            // Handle Standard Schema RPC builder hooks: `.input(Schema)` / `.output(Schema)`
            // (both named top-level schema identifiers and inline factory expressions like
            // `publicProcedure.input(z.object({ title: z.string() }))` or tree-shaken direct factories).
            if matches!(prop, "input" | "output")
                && call.arguments.len() == 1
                && let Some(arg0) = call.arguments[0].as_expression()
            {
                let arg0_u = unwrap_parens(arg0);
                if let Expression::Identifier(id) = arg0_u {
                    if self.decl_inits.contains_key(id.name.as_str()) {
                        self.candidates.insert(id.name.as_str().to_string());
                    }
                } else if matches!(arg0_u, Expression::CallExpression(_)) {
                    let mut rc = RefCollector {
                        refs: FxHashSet::default(),
                    };
                    rc.visit_expression(arg0_u);
                    let has_shadowed_local = rc.refs.iter().any(|r| self.scope.is_shadowed(r));
                    let has_verified_schema_ctor = !has_shadowed_local
                        && rc.refs.iter().any(|r| {
                            self.zod_namespaces.contains(r)
                                || self.static_zod_env.namespaces.contains(r)
                                || self.static_zod_env.direct_factories.contains_key(r)
                                || self.static_valibot_env.namespaces.contains(r)
                                || self.static_valibot_env.direct_fns.contains_key(r)
                        });
                    if has_verified_schema_ctor {
                        let sp = arg0.span();
                        self.inline_exprs.push((
                            sp.start as usize,
                            sp.end as usize,
                            rc.refs.into_iter().collect(),
                        ));
                    }
                }
            }
            // R10-10a: ONLY rewrite `obj.compile(Schema, opts?)` if `obj` is a verified Zod namespace!
            if prop == "compile" && !call.arguments.is_empty() && call.arguments.len() <= 2
                && let Expression::Identifier(obj_id) = unwrap_parens(&me.object)
                    && self.zod_namespaces.contains(obj_id.name.as_str())
                        && let Some(arg0) = call.arguments[0].as_expression() {
                            let mut rc = RefCollector {
                                refs: FxHashSet::default(),
                            };
                            rc.visit_expression(arg0);
                            let cs = call.span();
                            let aspan = arg0.span();
                            self.compile_sites.push(CompileSite {
                                call_start: cs.start as usize,
                                call_end: cs.end as usize,
                                arg_start: aspan.start as usize,
                                arg_end: aspan.end as usize,
                                pure_opts: is_pure_zod_compile_opts_arg(call.arguments.get(1)),
                                refs: rc.refs.into_iter().collect(),
                                kind: CompileSiteKind::ZodCompile,
                            });
                        }
        }

        // 2. Direct call: zValidator("json", schema) / sValidator / vValidator / hono-openapi validator / compile / valibot parse/safeParse/is
        if let Expression::Identifier(fn_id) = callee {
            let fn_name = fn_id.name.as_str();
            let is_hono_validator_call = !self.blocked_openapi_wrappers.contains(fn_name)
                && (self.hono_wrapper_fns.contains(fn_name)
                    || matches!(fn_name, "zValidator" | "sValidator" | "vValidator")
                    || (self.has_hono_validator
                        && fn_name.trim_end_matches(|c: char| c.is_ascii_digit()) == "validator"));
            if is_hono_validator_call {
                if call.arguments.len() >= 2
                    && let (Some(a0), Some(a1)) = (
                        call.arguments[0].as_expression(),
                        call.arguments[1].as_expression(),
                    )
                        && is_valid_hono_target_str(a0) {
                            let a1u = unwrap_parens(a1);
                            if let Expression::Identifier(sid) = a1u {
                                if self.decl_inits.contains_key(sid.name.as_str()) {
                                    self.candidates.insert(sid.name.as_str().to_string());
                                }
                            } else if !matches!(
                                a1u,
                                Expression::ArrowFunctionExpression(_)
                                    | Expression::FunctionExpression(_)
                            ) {
                                let mut rc = RefCollector {
                                    refs: FxHashSet::default(),
                                };
                                rc.visit_expression(a1u);
                                let sp = a1.span();
                                self.inline_exprs.push((
                                    sp.start as usize,
                                    sp.end as usize,
                                    rc.refs.into_iter().collect(),
                                ));
                            }
                        }
            } else if let Some(&v_method) = self.valibot_call_fns.get(fn_name)
                && call.arguments.len() >= 2
            {
                if let Some(arg0) = call.arguments[0].as_expression() {
                    let a0u = unwrap_parens(arg0);
                    if let Expression::Identifier(sid) = a0u {
                        if self.decl_inits.contains_key(sid.name.as_str()) {
                            self.candidates.insert(sid.name.as_str().to_string());
                            if call.arguments.len() == 2
                                && let Some(arg1) = call.arguments[1].as_expression()
                            {
                                let cs = call.span();
                                let a1 = arg1.span();
                                self.valibot_call_sites.push(ValibotCallSite {
                                    call_start: cs.start as usize,
                                    call_end: cs.end as usize,
                                    schema_var: sid.name.as_str().to_string(),
                                    method: v_method,
                                    arg_start: a1.start as usize,
                                    arg_end: a1.end as usize,
                                });
                            }
                        }
                    } else if matches!(a0u, Expression::CallExpression(_)) {
                        let mut rc = RefCollector {
                            refs: FxHashSet::default(),
                        };
                        rc.visit_expression(a0u);
                        let s_sp = arg0.span();
                        if call.arguments.len() == 2
                            && let Some(arg1) = call.arguments[1].as_expression()
                        {
                            let cs = call.span();
                            let a1 = arg1.span();
                            self.valibot_inline_sites.push(ValibotInlineSite {
                                call_start: cs.start as usize,
                                call_end: cs.end as usize,
                                schema_start: s_sp.start as usize,
                                schema_end: s_sp.end as usize,
                                method: v_method,
                                val_start: a1.start as usize,
                                val_end: a1.end as usize,
                                refs: rc.refs.into_iter().collect(),
                            });
                        } else {
                            self.inline_exprs.push((
                                s_sp.start as usize,
                                s_sp.end as usize,
                                rc.refs.into_iter().collect(),
                            ));
                        }
                    }
                }
            } else if self.alloykit_compile_fns.contains(fn_name)
                && (1..=2).contains(&call.arguments.len())
            {
                if let Some(arg0) = call.arguments[0].as_expression() {
                    let mut rc = RefCollector {
                        refs: FxHashSet::default(),
                    };
                    rc.visit_expression(arg0);
                    let cs = call.span();
                    let aspan = arg0.span();
                    self.compile_sites.push(CompileSite {
                        call_start: cs.start as usize,
                        call_end: cs.end as usize,
                        arg_start: aspan.start as usize,
                        arg_end: aspan.end as usize,
                        pure_opts: true,
                        refs: rc.refs.into_iter().collect(),
                        kind: CompileSiteKind::AlloykitCompile,
                    });
                }
            } else if self.alloykit_compile_json_fns.contains(fn_name) && call.arguments.len() == 1 {
                if let Some(arg0) = call.arguments[0].as_expression() {
                    let mut rc = RefCollector {
                        refs: FxHashSet::default(),
                    };
                    rc.visit_expression(arg0);
                    let cs = call.span();
                    let aspan = arg0.span();
                    self.compile_sites.push(CompileSite {
                        call_start: cs.start as usize,
                        call_end: cs.end as usize,
                        arg_start: aspan.start as usize,
                        arg_end: aspan.end as usize,
                        pure_opts: true,
                        refs: rc.refs.into_iter().collect(),
                        kind: CompileSiteKind::AlloykitCompileJson,
                    });
                }
            } else if self.alloykit_compile_stringify_fns.contains(fn_name)
                && call.arguments.len() == 1
            {
                if let Some(arg0) = call.arguments[0].as_expression() {
                    let mut rc = RefCollector {
                        refs: FxHashSet::default(),
                    };
                    rc.visit_expression(arg0);
                    let cs = call.span();
                    let aspan = arg0.span();
                    self.compile_sites.push(CompileSite {
                        call_start: cs.start as usize,
                        call_end: cs.end as usize,
                        arg_start: aspan.start as usize,
                        arg_end: aspan.end as usize,
                        pure_opts: true,
                        refs: rc.refs.into_iter().collect(),
                        kind: CompileSiteKind::AlloykitCompileStringify,
                    });
                }
            } else if self.zod_compile_fns.contains(fn_name)
                && !call.arguments.is_empty()
                && call.arguments.len() <= 2
            {
                if let Some(arg0) = call.arguments[0].as_expression() {
                    let mut rc = RefCollector {
                        refs: FxHashSet::default(),
                    };
                    rc.visit_expression(arg0);
                    let cs = call.span();
                    let aspan = arg0.span();
                    self.compile_sites.push(CompileSite {
                        call_start: cs.start as usize,
                        call_end: cs.end as usize,
                        arg_start: aspan.start as usize,
                        arg_end: aspan.end as usize,
                        pure_opts: is_pure_zod_compile_opts_arg(call.arguments.get(1)),
                        refs: rc.refs.into_iter().collect(),
                        kind: CompileSiteKind::ZodCompile,
                    });
                }
            } else if self.has_arktype
                && call.arguments.len() == 1
                && self.decl_inits.contains_key(fn_name)
            {
                self.candidates.insert(fn_name.to_string());
            }
        }

        walk::walk_call_expression(self, call);
    }
}

fn is_pure_zod_compile_opts_arg(arg: Option<&oxc_ast::ast::Argument<'_>>) -> bool {
    let Some(arg) = arg else {
        return true;
    };
    arg.as_expression().is_some_and(is_pure_zod_opts_expr)
}

fn is_pure_zod_opts_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::BooleanLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::Identifier(id) => id.name.as_str() == "undefined",
        Expression::UnaryExpression(u) => matches!(
            u.operator,
            oxc_syntax::operator::UnaryOperator::Void
                | oxc_syntax::operator::UnaryOperator::LogicalNot
        ) && matches!(
            unwrap_parens(&u.argument),
            Expression::NumericLiteral(_) | Expression::BooleanLiteral(_)
        ),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| match prop {
            oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) => {
                !p.key.is_expression() && is_pure_zod_opts_expr(&p.value)
            }
            _ => false,
        }),
        _ => false,
    }
}

struct UnwrappedZodCallCollector<'a> {
    tracked: FxHashSet<String>,
    scope: ScopeStack<'a>,
    write_counts: FxHashMap<String, usize>,
    call_sites: FxHashMap<String, Vec<(usize, usize)>>,
}

impl<'a> Visit<'a> for UnwrappedZodCallCollector<'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        for stmt in &program.body {
            let vd = match stmt {
                Statement::VariableDeclaration(decl) => Some(decl.as_ref()),
                Statement::ExportDeclaration(exp) => match &exp.declaration {
                    oxc_ast::ast::Declaration::VariableDeclaration(decl) => Some(decl.as_ref()),
                    _ => None,
                },
                _ => None,
            };
            if let Some(vd) = vd {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && d.init.is_some()
                        && self.tracked.contains(id.name.as_str())
                    {
                        *self
                            .write_counts
                            .entry(id.name.as_str().to_string())
                            .or_insert(0) += 1;
                    }
                }
            }
        }
        walk::walk_program(self, program);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let tracked = &self.tracked;
        for stmt in &block.body {
            push_stmt_decl_names_filtered(stmt, &mut self.scope, &|n| tracked.contains(n));
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        let tracked = &self.tracked;
        if let Some(id) = &func.id
            && tracked.contains(id.name.as_str())
        {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &|n| tracked.contains(n));
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &|n| {
                tracked.contains(n)
            });
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, func: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        let tracked = &self.tracked;
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &|n| tracked.contains(n));
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &|n| {
                tracked.contains(n)
            });
        }
        walk::walk_arrow_function_expression(self, func);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let tracked = &self.tracked;
        if let Some(param) = &clause.param {
            push_binding_names_filtered(&param.pattern, &mut self.scope, &|n| tracked.contains(n));
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        let tracked = &self.tracked;
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &|n| tracked.contains(n));
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        let tracked = &self.tracked;
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &|n| tracked.contains(n));
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        let tracked = &self.tracked;
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &|n| tracked.contains(n));
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) = &expr.left
            && self.tracked.contains(id.name.as_str())
            && !self.scope.is_shadowed(id.name.as_str())
        {
            let inc = if expr.operator == oxc_ast::ast::AssignmentOperator::Assign {
                1
            } else {
                2
            };
            *self
                .write_counts
                .entry(id.name.as_str().to_string())
                .or_insert(0) += inc;
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) =
            &expr.argument
            && self.tracked.contains(id.name.as_str())
            && !self.scope.is_shadowed(id.name.as_str())
        {
            *self
                .write_counts
                .entry(id.name.as_str().to_string())
                .or_insert(0) += 2;
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && call.arguments.len() == 1
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && !me.optional
            && matches!(
                me.property.name.as_str(),
                "parse" | "safeParse" | "parseAsync" | "safeParseAsync"
            )
            && let Expression::Identifier(id) = unwrap_parens(&me.object)
            && self.tracked.contains(id.name.as_str())
            && !self.scope.is_shadowed(id.name.as_str())
        {
            let sp = id.span();
            self.call_sites
                .entry(id.name.as_str().to_string())
                .or_default()
                .push((sp.start as usize, sp.end as usize));
        }
        walk::walk_call_expression(self, call);
    }
}



#[derive(Default)]
struct CompileSiteParents {
    /// `(start, end)` of `compile(...)` assigned to a top-level variable inside an `__esm` thunk
    /// or top-level statement (`Base = compile(...)`).
    top_level_assign_owner: FxHashMap<(usize, usize), String>,
    /// `(start, end)` of `compile(...)` bound to a non-top-level local variable.
    local_bound: FxHashSet<(usize, usize)>,
    /// `(start, end)` of `compile(...)` immediately used with a non-parse member access
    /// (e.g. `compile(...).extend(...)`).
    unsafe_direct_use: FxHashSet<(usize, usize)>,
}

fn collect_compile_site_parents(
    program: &Program<'_>,
    spans: &FxHashSet<(usize, usize)>,
) -> CompileSiteParents {
    let mut top_level_vars: FxHashSet<String> = FxHashSet::default();
    for stmt in &program.body {
        let vd = match stmt {
            Statement::VariableDeclaration(d) => Some(d.as_ref()),
            Statement::ExportDeclaration(e) => match &e.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(d) => Some(d.as_ref()),
                _ => None,
            },
            _ => None,
        };
        if let Some(vd) = vd {
            for d in &vd.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id {
                    top_level_vars.insert(id.name.as_str().to_string());
                }
            }
        }
    }

    struct ParentCollector<'a> {
        spans: &'a FxHashSet<(usize, usize)>,
        top_level_vars: &'a FxHashSet<String>,
        fn_depth: usize,
        out: CompileSiteParents,
    }

    impl<'a> Visit<'a> for ParentCollector<'_> {
        fn visit_function(
            &mut self,
            func: &oxc_ast::ast::Function<'a>,
            flags: oxc_syntax::scope::ScopeFlags,
        ) {
            self.fn_depth += 1;
            walk::walk_function(self, func, flags);
            self.fn_depth -= 1;
        }

        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            self.fn_depth += 1;
            walk::walk_arrow_function_expression(self, arrow);
            self.fn_depth -= 1;
        }

        fn visit_variable_declarator(&mut self, decl: &oxc_ast::ast::VariableDeclarator<'a>) {
            if self.fn_depth > 0
                && let Some(init) = &decl.init
            {
                let sp = unwrap_parens(init).span();
                let key = (sp.start as usize, sp.end as usize);
                if self.spans.contains(&key) {
                    self.out.local_bound.insert(key);
                }
            }
            walk::walk_variable_declarator(self, decl);
        }

        fn visit_assignment_expression(&mut self, assign: &oxc_ast::ast::AssignmentExpression<'a>) {
            let sp = unwrap_parens(&assign.right).span();
            let key = (sp.start as usize, sp.end as usize);
            if self.spans.contains(&key) {
                if let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left
                    && self.top_level_vars.contains(id.name.as_str())
                {
                    self.out
                        .top_level_assign_owner
                        .insert(key, id.name.as_str().to_string());
                } else {
                    self.out.local_bound.insert(key);
                }
            }
            walk::walk_assignment_expression(self, assign);
        }

        fn visit_static_member_expression(
            &mut self,
            me: &oxc_ast::ast::StaticMemberExpression<'a>,
        ) {
            let sp = unwrap_parens(&me.object).span();
            let key = (sp.start as usize, sp.end as usize);
            if self.spans.contains(&key)
                && !matches!(
                    me.property.name.as_str(),
                    "parse" | "safeParse" | "parseAsync" | "safeParseAsync" | "is"
                )
            {
                self.out.unsafe_direct_use.insert(key);
            }
            walk::walk_static_member_expression(self, me);
        }
    }

    let mut collector = ParentCollector {
        spans,
        top_level_vars: &top_level_vars,
        fn_depth: 0,
        out: CompileSiteParents::default(),
    };
    collector.visit_program(program);
    collector.out
}

struct SchemaEscapeVisitor<'a> {
    safe_vars: &'a FxHashSet<String>,
    compile_decl_vars: &'a FxHashSet<String>,
    arktype_vars: &'a FxHashSet<String>,
    yup_vars: &'a FxHashSet<String>,
    hono_wrapper_fns: &'a FxHashSet<String>,
    blocked_openapi_wrappers: &'a FxHashSet<String>,
    has_hono_validator: bool,
    valibot_call_fns: &'a FxHashMap<String, &'static str>,
    skip_spans: &'a [(usize, usize)],
    scope: ScopeStack<'a>,
    escaped: FxHashSet<String>,
}

impl SchemaEscapeVisitor<'_> {
    fn is_skipped(&self, start: usize, end: usize) -> bool {
        self.skip_spans
            .iter()
            .any(|&(s, e)| start >= s && end <= e)
    }
}

impl<'a> Visit<'a> for SchemaEscapeVisitor<'a> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.safe_vars.contains(n);
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), pred);
        }
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.safe_vars.contains(n);
        for p in &arrow.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.safe_vars.contains(n);
        for s in &body.statements {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.safe_vars.contains(n);
        for s in &block.body {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_expression(&mut self, expr: &Expression<'a>) {
        let sp = expr.span();
        if self.is_skipped(sp.start as usize, sp.end as usize) {
            return;
        }
        walk::walk_expression(self, expr);
    }

    fn visit_computed_member_expression(
        &mut self,
        me: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if let Expression::StringLiteral(lit) = unwrap_parens(&me.expression)
            && lit.value.as_str() == Some("~standard")
                && let Expression::Identifier(id) = unwrap_parens(&me.object) {
                    let name = id.name.as_str();
                    if self.safe_vars.contains(name) && !self.scope.is_shadowed(name) {
                        return;
                    }
                }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&me.object) {
            let name = id.name.as_str();
            if self.safe_vars.contains(name) && !self.scope.is_shadowed(name) {
                let prop = me.property.name.as_str();
                let is_safe_prop = matches!(
                    prop,
                    "parse" | "safeParse" | "parseAsync" | "safeParseAsync" | "is"
                ) || (self.arktype_vars.contains(name)
                    && matches!(prop, "assert" | "allows"))
                    || (self.yup_vars.contains(name)
                        && matches!(
                            prop,
                            "validateSync" | "isValidSync" | "validate" | "isValid" | "cast"
                        ));
                if is_safe_prop {
                    return;
                }
            }
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(fn_id) = unwrap_parens(&call.callee) {
            let fn_name = fn_id.name.as_str();
            // ArkType direct invocation: `Order(x)` does NOT escape `Order`!
            if self.arktype_vars.contains(fn_name)
                && self.safe_vars.contains(fn_name)
                && !self.scope.is_shadowed(fn_name)
            {
                for arg in &call.arguments {
                    self.visit_argument(arg);
                }
                return;
            }
            if !self.blocked_openapi_wrappers.contains(fn_name)
                && (self.hono_wrapper_fns.contains(fn_name)
                    || matches!(fn_name, "zValidator" | "sValidator" | "vValidator")
                    || (self.has_hono_validator
                        && fn_name.trim_end_matches(|c: char| c.is_ascii_digit()) == "validator"))
                && call.arguments.len() >= 2
            {
                for (ai, arg) in call.arguments.iter().enumerate() {
                    if ai == 1
                        && let Some(Expression::Identifier(sid)) =
                            arg.as_expression().map(unwrap_parens)
                            && self.safe_vars.contains(sid.name.as_str()) {
                                continue;
                            }
                    self.visit_argument(arg);
                }
                return;
            }
            if self.valibot_call_fns.contains_key(fn_name) && call.arguments.len() >= 2 {
                for (ai, arg) in call.arguments.iter().enumerate() {
                    if ai == 0
                        && let Some(Expression::Identifier(sid)) =
                            arg.as_expression().map(unwrap_parens)
                            && self.safe_vars.contains(sid.name.as_str()) {
                                continue;
                            }
                    self.visit_argument(arg);
                }
                return;
            }
        } else if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
            let prop = me.property.name.as_str();
            if matches!(
                prop,
                "parse" | "safeParse" | "parseAsync" | "safeParseAsync" | "is"
            ) && call.arguments.len() >= 2
            {
                self.visit_expression(&me.object);
                for (ai, arg) in call.arguments.iter().enumerate() {
                    if ai == 0
                        && let Some(Expression::Identifier(sid)) =
                            arg.as_expression().map(unwrap_parens)
                            && self.safe_vars.contains(sid.name.as_str())
                                && !self.scope.is_shadowed(sid.name.as_str())
                            {
                                continue;
                            }
                    self.visit_argument(arg);
                }
                return;
            }
            if (matches!(prop, "zValidator" | "sValidator" | "vValidator")
                || (prop == "validator" && self.has_hono_validator))
                && call.arguments.len() >= 2
            {
                self.visit_expression(&me.object);
                for (ai, arg) in call.arguments.iter().enumerate() {
                    if ai == 1
                        && let Some(Expression::Identifier(sid)) =
                            arg.as_expression().map(unwrap_parens)
                            && self.safe_vars.contains(sid.name.as_str())
                                && !self.scope.is_shadowed(sid.name.as_str())
                            {
                                continue;
                            }
                    self.visit_argument(arg);
                }
                return;
            }
        }
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && matches!(me.property.name.as_str(), "input" | "output") && call.arguments.len() == 1
                && let Some(Expression::Identifier(sid)) =
                    call.arguments[0].as_expression().map(unwrap_parens)
                {
                    let sname = sid.name.as_str();
                    if self.safe_vars.contains(sname) && !self.scope.is_shadowed(sname) {
                        self.visit_expression(&call.callee);
                        return;
                    }
                }
        walk::walk_call_expression(self, call);
    }

    fn visit_export_named_declaration(
        &mut self,
        decl: &oxc_ast::ast::ExportNamedDeclaration<'a>,
    ) {
        // `export { idSchema }` does not escape when `idSchema` was explicitly declared via `z.compile(...)`
        for spec in &decl.specifiers {
            let local_name = spec.local.name();
            if self.compile_decl_vars.contains(local_name.as_str()) {
                continue;
            }
            if self.safe_vars.contains(local_name.as_str())
                && !self.scope.is_shadowed(local_name.as_str())
            {
                self.escaped.insert(local_name.to_string());
            }
        }
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.safe_vars.contains(name) && !self.scope.is_shadowed(name) {
            self.escaped.insert(name.to_string());
        }
    }
}

struct RefCollector {
    refs: FxHashSet<String>,
}

impl<'a> Visit<'a> for RefCollector {
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        self.refs.insert(it.name.as_str().to_string());
    }
}

fn collect_binding_names(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str().to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_names(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_binding_names(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_names(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_names(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_names(&a.left, out),
    }
}

fn looks_like_route_reg(expr: &Expression<'_>) -> bool {
    let mut cur = unwrap_parens(expr);
    while let Expression::CallExpression(call) = cur {
        if let Some(me) = call.callee.as_member_expression() {
            if let Some(m) = me.static_property_name().and_then(|s| s.as_str())
                && matches!(
                    m,
                    "get" | "post" | "put" | "delete" | "patch" | "options" | "all" | "use" | "route"
                ) {
                    return true;
                }
            cur = unwrap_parens(me.object());
        } else {
            break;
        }
    }
    false
}

struct ContainsAnyIdent<'a> {
    targets: &'a FxHashSet<String>,
    found: bool,
}

impl<'a> Visit<'a> for ContainsAnyIdent<'_> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if self.found {
            return;
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if self.found {
            return;
        }
        walk::walk_expression(self, expr);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if !self.found && self.targets.contains(it.name.as_str()) {
            self.found = true;
        }
    }
}

struct BorrowedRefCollector<'a> {
    refs: FxHashSet<&'a str>,
}

impl<'a> Visit<'a> for BorrowedRefCollector<'a> {
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        self.refs.insert(it.name.as_str());
    }
}

fn collect_binding_names_borrowed<'a>(pat: &BindingPattern<'a>, out: &mut Vec<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_names_borrowed(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_binding_names_borrowed(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_names_borrowed(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_names_borrowed(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_names_borrowed(&a.left, out),
    }
}

fn collect_binding_names_owned(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str().to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_names_owned(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_binding_names_owned(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_names_owned(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_names_owned(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_names_owned(&a.left, out),
    }
}

/// Extract root identifier targets actually mutated by a top-level expression statement
/// (assignments `x = ...` / `x.p = ...`, `__export(x, ...)`, `Object.assign(x, ...)`,
/// `Object.defineProperty(x, ...)`, or 0-arg `__esm` init calls `init_x()`).
fn collect_expr_mutation_targets<'a>(expr: &'a Expression<'a>, out: &mut FxHashSet<&'a str>) {
    fn root_ident_of_expr<'a>(e: &'a Expression<'a>) -> Option<&'a str> {
        let mut cur = unwrap_parens(e);
        loop {
            match cur {
                Expression::Identifier(id) => return Some(id.name.as_str()),
                Expression::StaticMemberExpression(m) => cur = unwrap_parens(&m.object),
                Expression::ComputedMemberExpression(m) => cur = unwrap_parens(&m.object),
                _ => return None,
            }
        }
    }
    match unwrap_parens(expr) {
        Expression::SequenceExpression(seq) => {
            for item in &seq.expressions {
                collect_expr_mutation_targets(item, out);
            }
        }
        Expression::AssignmentExpression(a) => {
            match &a.left {
                oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) => {
                    out.insert(id.name.as_str());
                }
                oxc_ast::ast::AssignmentTarget::StaticMemberExpression(m) => {
                    if let Some(r) = root_ident_of_expr(&m.object) {
                        out.insert(r);
                    }
                }
                oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(m) => {
                    if let Some(r) = root_ident_of_expr(&m.object) {
                        out.insert(r);
                    }
                }
                _ => {}
            }
            collect_expr_mutation_targets(&a.right, out);
        }
        Expression::CallExpression(call) => {
            if call.arguments.is_empty()
                && let Expression::Identifier(id) = unwrap_parens(&call.callee)
            {
                out.insert(id.name.as_str());
                return;
            }
            if let Some(first_arg) = call.arguments.first().and_then(|a| a.as_expression()) {
                let mutates_arg0 = match unwrap_parens(&call.callee) {
                    Expression::Identifier(_) => true,
                    Expression::StaticMemberExpression(m) => {
                        matches!(
                            m.property.name.as_str(),
                            "assign" | "defineProperty" | "defineProperties" | "setPrototypeOf"
                        )
                    }
                    _ => false,
                };
                if mutates_arg0 && let Some(r) = root_ident_of_expr(first_arg) {
                    out.insert(r);
                }
            }
        }
        Expression::LogicalExpression(l) => {
            collect_expr_mutation_targets(&l.left, out);
            collect_expr_mutation_targets(&l.right, out);
        }
        Expression::ConditionalExpression(c) => {
            collect_expr_mutation_targets(&c.consequent, out);
            collect_expr_mutation_targets(&c.alternate, out);
        }
        _ => {}
    }
}

struct SliceUnit<'a> {
    span_start: usize,
    span_end: usize,
    var_prefix: Option<&'static str>,
    names: Vec<&'a str>,
    refs: FxHashSet<&'a str>,
    touches_external_import: bool,
}

struct SlicePlan {
    included: Vec<usize>,
    slice_bytes: usize,
    uses_external_import: bool,
}

/// Reusable pure-Rust transitive dependency index over a parsed bundle's top-level units.
/// Splits multi-declarator `var a = ..., b = ...` statements into per-declarator units so
/// unrelated sibling bindings touching `cloudflare:*` / `node:*` never taint Zod schema roots.
struct BundleSliceIndex<'a> {
    source: &'a str,
    units: Vec<SliceUnit<'a>>,
    defs: FxHashMap<&'a str, usize>,
    mutators_by_name: FxHashMap<&'a str, Vec<usize>>,
    external_imports: FxHashSet<&'a str>,
}

impl<'a> BundleSliceIndex<'a> {
    fn build(program: &'a Program<'a>, source: &'a str) -> Self {
        let mut external_imports: FxHashSet<&'a str> = FxHashSet::default();
        for stmt in &program.body {
            if let Statement::ImportDeclaration(imp) = stmt
                && let Some(specs) = &imp.specifiers
            {
                for sp in specs {
                    match sp {
                        oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(s) => {
                            external_imports.insert(s.local.name.as_str());
                        }
                        oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                            external_imports.insert(d.local.name.as_str());
                        }
                        oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                            external_imports.insert(n.local.name.as_str());
                        }
                    }
                }
            }
        }

        let mut units: Vec<SliceUnit<'a>> = Vec::with_capacity(program.body.len());
        let mut defs: FxHashMap<&'a str, usize> = FxHashMap::default();
        let mut mutators_by_name: FxHashMap<&'a str, Vec<usize>> = FxHashMap::default();

        for stmt in &program.body {
            if matches!(stmt, Statement::ImportDeclaration(_)) {
                continue;
            }
            if let Statement::VariableDeclaration(vd) = stmt
                && vd.declarations.len() > 1
            {
                let prefix = match vd.kind {
                    oxc_ast::ast::VariableDeclarationKind::Var => "var ",
                    oxc_ast::ast::VariableDeclarationKind::Let => "let ",
                    oxc_ast::ast::VariableDeclarationKind::Const => "const ",
                    _ => "var ",
                };
                for d in &vd.declarations {
                    let mut names = Vec::new();
                    collect_binding_names_borrowed(&d.id, &mut names);
                    let mut rc = BorrowedRefCollector {
                        refs: FxHashSet::default(),
                    };
                    rc.visit_variable_declarator(d);
                    let touches_external_import =
                        rc.refs.iter().any(|r| external_imports.contains(r));
                    let unit_idx = units.len();
                    for &n in &names {
                        defs.insert(n, unit_idx);
                    }
                    // If this declarator is an `__esm` thunk initializing an outer var, link it as a mutator!
                    if let Some(init) = &d.init
                        && let Expression::CallExpression(call) = unwrap_parens(init)
                        && call.arguments.len() == 1
                        && let Some(arg0) = call.arguments[0].as_expression().map(unwrap_parens)
                    {
                        let body_stmts = match arg0 {
                            Expression::ArrowFunctionExpression(a) => match &a.body {
                                oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) => {
                                    Some(fb.statements.as_slice())
                                }
                                _ => None,
                            },
                            Expression::FunctionExpression(f) => {
                                f.body.as_ref().map(|fb| fb.statements.as_slice())
                            }
                            _ => None,
                        };
                        if let Some(stmts) = body_stmts {
                            let mut targets = FxHashSet::default();
                            for s in stmts {
                                if let Statement::ExpressionStatement(es) = s {
                                    collect_expr_mutation_targets(&es.expression, &mut targets);
                                }
                            }
                            for t in targets {
                                if !names.contains(&t) {
                                    mutators_by_name.entry(t).or_default().push(unit_idx);
                                }
                            }
                        }
                    }
                    let sp = d.span();
                    units.push(SliceUnit {
                        span_start: sp.start as usize,
                        span_end: sp.end as usize,
                        var_prefix: Some(prefix),
                        names,
                        refs: rc.refs,
                        touches_external_import,
                    });
                }
                continue;
            }

            let mut names = Vec::new();
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        collect_binding_names_borrowed(&d.id, &mut names);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        names.push(id.name.as_str());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        names.push(id.name.as_str());
                    }
                }
                _ => {}
            }
            let mut rc = BorrowedRefCollector {
                refs: FxHashSet::default(),
            };
            rc.visit_statement(stmt);
            let touches_external_import = rc.refs.iter().any(|r| external_imports.contains(r));
            let unit_idx = units.len();

            if let Statement::ExpressionStatement(es) = stmt
                && !looks_like_route_reg(&es.expression)
            {
                let mut targets = FxHashSet::default();
                collect_expr_mutation_targets(&es.expression, &mut targets);
                for t in targets {
                    // Never pull in an external-import-tainted `globalThis` polyfill for Zod schemas!
                    if t == "globalThis" && touches_external_import {
                        continue;
                    }
                    mutators_by_name.entry(t).or_default().push(unit_idx);
                }
            }

            for &n in &names {
                defs.insert(n, unit_idx);
            }
            let sp = stmt.span();
            units.push(SliceUnit {
                span_start: sp.start as usize,
                span_end: sp.end as usize,
                var_prefix: None,
                names,
                refs: rc.refs,
                touches_external_import,
            });
        }

        Self {
            source,
            units,
            defs,
            mutators_by_name,
            external_imports,
        }
    }

    fn plan_for_roots(&self, target_vars: &[String], extra_refs: &[String]) -> SlicePlan {
        let unit_count = self.units.len();
        let mut included = vec![false; unit_count];
        let mut visited_names: FxHashSet<&'a str> = FxHashSet::default();
        let mut queue = Vec::new();
        let mut uses_external_import = extra_refs
            .iter()
            .any(|r| self.external_imports.contains(r.as_str()));

        for tv in target_vars {
            if self.external_imports.contains(tv.as_str()) {
                uses_external_import = true;
            }
            if let Some((&k, &idx)) = self.defs.get_key_value(tv.as_str()) {
                if !included[idx] {
                    included[idx] = true;
                    queue.push(idx);
                }
                visited_names.insert(k);
            }
        }

        while let Some(cur_idx) = queue.pop() {
            let unit = &self.units[cur_idx];
            if unit.touches_external_import {
                uses_external_import = true;
            }
            for &dn in &unit.names {
                if let Some(muts) = self.mutators_by_name.get(dn) {
                    for &mi in muts {
                        if !included[mi] {
                            included[mi] = true;
                            queue.push(mi);
                        }
                    }
                }
            }
            if unit.refs.contains("globalThis")
                && let Some(gmuts) = self.mutators_by_name.get("globalThis")
            {
                for &mi in gmuts {
                    if !included[mi] && !self.units[mi].touches_external_import {
                        included[mi] = true;
                        queue.push(mi);
                    }
                }
            }
            for &r in &unit.refs {
                if self.external_imports.contains(r) {
                    uses_external_import = true;
                }
                if visited_names.insert(r)
                    && let Some(&d_idx) = self.defs.get(r)
                    && !included[d_idx]
                {
                    included[d_idx] = true;
                    queue.push(d_idx);
                }
            }
        }

        let mut indices = Vec::new();
        let mut slice_bytes = 0usize;
        for (idx, is_inc) in included.into_iter().enumerate() {
            if is_inc {
                let u = &self.units[idx];
                let prefix_len = u.var_prefix.map_or(0, str::len);
                slice_bytes += (u.span_end - u.span_start) + prefix_len + 2;
                indices.push(idx);
            }
        }
        SlicePlan {
            included: indices,
            slice_bytes,
            uses_external_import,
        }
    }

    fn render(&self, indices: &[usize]) -> String {
        let mut out = String::new();
        for &idx in indices {
            let u = &self.units[idx];
            if let Some(prefix) = u.var_prefix {
                out.push_str(prefix);
            }
            let text = self.source[u.span_start..u.span_end]
                .trim_start_matches("export default ")
                .trim_start_matches("export ");
            out.push_str(text);
            if !text.ends_with(';') && !text.ends_with('}') {
                out.push(';');
            }
            out.push('\n');
        }
        out
    }
}

#[cfg(feature = "quickjs")]
fn monotonic_nanos() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_nanos() as u64
}

#[cfg(not(feature = "quickjs"))]
fn monotonic_nanos() -> u64 {
    0
}

#[cfg(feature = "quickjs")]
const QJS_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const QJS_EVAL_TIMEOUT_NS: u64 = 1_500_000_000;
const QJS_PER_ITEM_TIMEOUT_NS: u64 = 250_000_000;

/// Thread-local pooled QuickJS runtime + context with `SCHEMA_INSPECTOR_JS` pre-evaluated
/// once per thread and automatic `globalThis` key isolation between invocations.
#[cfg(feature = "quickjs")]
struct PooledQuickJs {
    rt: Runtime,
    ctx: Context,
    deadline_ns: Arc<AtomicU64>,
    evals: u32,
}

#[cfg(feature = "quickjs")]
impl PooledQuickJs {
    fn new() -> Result<Self, SchemaEvalError> {
        let rt = Runtime::new().map_err(SchemaEvalError::RuntimeInit)?;
        rt.set_memory_limit(QJS_MEMORY_LIMIT_BYTES);
        let deadline_ns = Arc::new(AtomicU64::new(u64::MAX));
        let deadline_ref = Arc::clone(&deadline_ns);
        rt.set_interrupt_handler(Some(Box::new(move || {
            let limit = deadline_ref.load(Ordering::Relaxed);
            limit != u64::MAX && monotonic_nanos() > limit
        })));

        let ctx = Context::full(&rt).map_err(SchemaEvalError::ContextInit)?;
        let bootstrap = format!(
            "for (const _k of [\"Blob\",\"File\",\"FormData\",\"Headers\",\"URL\",\"URLSearchParams\",\"Request\",\"Response\"]) {{ if (typeof globalThis[_k] === \"undefined\") globalThis[_k] = class {{}}; }}\n\
            {SCHEMA_INSPECTOR_JS}\n\
            const __ak_base_globals = new Set(Object.getOwnPropertyNames(globalThis));\n\
            function __ak_reset_globals() {{\n\
              for (const k of Object.getOwnPropertyNames(globalThis)) {{\n\
                if (!__ak_base_globals.has(k)) {{\n\
                  try {{ delete globalThis[k]; }} catch (_) {{}}\n\
                }}\n\
              }}\n\
            }}\n"
        );
        ctx.with(|c| c.eval::<(), _>(bootstrap))
            .map_err(SchemaEvalError::Bootstrap)?;

        Ok(Self {
            rt,
            ctx,
            deadline_ns,
            evals: 0,
        })
    }

    fn eval_script(&mut self, script: &str, timeout_ns: u64) -> Result<String, SchemaEvalError> {
        let limit = monotonic_nanos().saturating_add(timeout_ns);
        self.deadline_ns.store(limit, Ordering::Relaxed);
        let result = self
            .ctx
            .with(|c| c.eval::<String, _>(script))
            .map_err(SchemaEvalError::Eval);
        self.deadline_ns.store(u64::MAX, Ordering::Relaxed);

        self.evals = self.evals.wrapping_add(1);
        if self.evals.is_multiple_of(16) {
            self.rt.run_gc();
        }
        result
    }
}

#[cfg(feature = "quickjs")]
thread_local! {
    static QJS_POOL: RefCell<Option<PooledQuickJs>> = const { RefCell::new(None) };
}

/// Execute the sliced bundle JS inside a pooled sandboxed QuickJS runtime (64 MB RAM cap,
/// bounded CPU timeout, pre-evaluated inspector, isolated `globalThis`) and extract canonical
/// `SchemaIr` + vendor (or structured fallback reason) + static JSON Schemas.
#[cfg(all(test, feature = "quickjs"))]
fn eval_schemas_in_quickjs(
    slice_js: &str,
    target_vars: &[String],
    json_schema_evals: &[(String, String)],
) -> Result<QuickJsInspection, SchemaEvalError> {
    eval_schemas_in_quickjs_with_timeout(
        slice_js,
        target_vars,
        json_schema_evals,
        QJS_EVAL_TIMEOUT_NS,
    )
}

#[cfg(not(feature = "quickjs"))]
fn eval_schemas_in_quickjs_with_timeout(
    _slice_js: &str,
    _target_vars: &[String],
    _json_schema_evals: &[(String, String)],
    _timeout_ns: u64,
) -> Result<QuickJsInspection, SchemaEvalError> {
    Err(SchemaEvalError::Unavailable)
}

#[cfg(feature = "quickjs")]
fn eval_schemas_in_quickjs_with_timeout(
    slice_js: &str,
    target_vars: &[String],
    json_schema_evals: &[(String, String)],
    timeout_ns: u64,
) -> Result<QuickJsInspection, SchemaEvalError> {
    let mut entries: Vec<String> = target_vars
        .iter()
        .map(|v| {
            let quoted = serde_json::to_string(v).unwrap_or_else(|_| "\"\"".to_string());
            format!(
                "try {{ const __ir = __ak_inspect_any({v}); if (__ir) __out[{quoted}] = __ir; }} catch (_) {{}}"
            )
        })
        .collect();

    for (tmp, expr_src) in json_schema_evals {
        let quoted = serde_json::to_string(tmp).unwrap_or_else(|_| "\"\"".to_string());
        entries.push(format!(
            "try {{ const __js = ({expr_src}); if (__js && typeof __js === \"object\" && !Array.isArray(__js)) {{ const __s = JSON.stringify(__js); if (typeof __s === \"string\") __jsOut[{quoted}] = __s; }} }} catch (_) {{}}"
        ));
    }

    let script = format!(
        "(() => {{\ntry {{\n{slice_js}\nconst __out = {{}}; const __jsOut = {{}};\n{}\nreturn JSON.stringify({{ schemas: __out, jsonSchemas: __jsOut }});\n}} finally {{\n__ak_reset_globals();\n}}\n}})()",
        entries.join("\n")
    );

    let json_str = QJS_POOL.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(PooledQuickJs::new()?);
        }
        let res = slot.as_mut().unwrap().eval_script(&script, timeout_ns);
        if res.is_err() {
            // Drop potentially poisoned runtime (timeout/OOM/corrupted state) so next call starts fresh.
            *slot = None;
        }
        res
    })?;

    let root_val: serde_json::Value = serde_json::from_str(&json_str)?;
    let mut compiled: FxHashMap<String, InspectedSchema> = FxHashMap::default();
    let mut fallbacks: FxHashMap<String, FallbackSchema> = FxHashMap::default();
    let mut json_schemas: FxHashMap<String, String> = FxHashMap::default();

    if let Some(schemas_obj) = root_val.get("schemas").and_then(|v| v.as_object()) {
        for (k, v) in schemas_obj {
            let Some(vendor) = v.get("vendor").and_then(|x| x.as_str()).map(str::to_string) else {
                continue;
            };
            if let Some(ir_val) = v.get("ir") {
                if let Ok(mut ir) = serde_json::from_value::<SchemaIr>(ir_val.clone()) {
                    if ir.verify_closed_fns() {
                        compiled.insert(k.clone(), InspectedSchema { vendor, ir });
                    } else {
                        fallbacks.insert(
                            k.clone(),
                            FallbackSchema {
                                vendor,
                                reason: "closure".to_string(),
                            },
                        );
                    }
                }
            } else if let Some(reason) = v.get("fallback").and_then(|x| x.as_str()) {
                fallbacks.insert(
                    k.clone(),
                    FallbackSchema {
                        vendor,
                        reason: reason.to_string(),
                    },
                );
            }
        }
    }
    if let Some(js_obj) = root_val.get("jsonSchemas").and_then(|v| v.as_object()) {
        for (k, v) in js_obj {
            if let Some(s) = v.as_str() {
                json_schemas.insert(k.clone(), s.to_string());
            }
        }
    }
    Ok(QuickJsInspection {
        compiled,
        fallbacks,
        json_schemas,
    })
}

/// Audit #12 R12-21(a): Detect user-code `x instanceof <ident>.errors` or `x instanceof ArkErrors`
/// so compiled ArkType schemas fall back cleanly rather than returning a plain Array that fails
/// `out instanceof type.errors`.
fn user_code_uses_arktype_errors_instanceof(ctx: &AdapterContext<'_>) -> bool {
    struct InstanceofErrorsScan {
        found: bool,
    }
    impl<'a> Visit<'a> for InstanceofErrorsScan {
        fn visit_binary_expression(&mut self, it: &BinaryExpression<'a>) {
            if self.found {
                return;
            }
            if it.operator == BinaryOperator::Instanceof {
                match it.right.without_parentheses() {
                    Expression::StaticMemberExpression(me)
                        if me.property.name.as_str() == "errors" =>
                    {
                        self.found = true;
                        return;
                    }
                    Expression::Identifier(id) if id.name.as_str() == "ArkErrors" => {
                        self.found = true;
                        return;
                    }
                    _ => {}
                }
            }
            walk::walk_binary_expression(self, it);
        }
    }

    let mut scan = InstanceofErrorsScan { found: false };
    for stmt in &ctx.program.body {
        let sp = stmt.span();
        if let Some(prov) = ctx.provenance.filter(|p| p.has_sourcemap()) {
            let pkg = prov.pkg_at(sp.start as usize);
            if matches!(pkg, "arktype" | "@ark/schema" | "@ark/util" | "arkregex") {
                continue;
            }
        } else {
            let slice = &ctx.source[sp.start as usize..sp.end as usize];
            if slice.contains("arkKind")
                || slice.contains("registerBuilderCompiler")
                || slice.contains("$arkTypeRegistry")
                || slice.contains("class ArkErrors")
            {
                continue;
            }
        }
        scan.visit_statement(stmt);
        if scan.found {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_adapter::DiagnosticKind;
    use alloyc_air::resolve_target_profile;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn run_adapter(source: &str) -> AdapterResult {
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty(), "parse errors: {:?}", parsed.diagnostics);
        let target = resolve_target_profile("cloudflare-workerd-v8").expect("target profile");
        let ctx = AdapterContext {
            source,
            program: &parsed.program,
            provenance: None,
            target: &target,
        };
        SchemaAdapter.transform(&ctx)
    }

    fn eval_js_json(expr: &str) -> serde_json::Value {
        let rt = Runtime::new().expect("quickjs runtime");
        let ctx = Context::full(&rt).expect("quickjs context");
        let json: String = ctx
            .with(|c| c.eval::<String, _>(format!("JSON.stringify(({expr}))")))
            .expect("eval json");
        serde_json::from_str(&json).expect("valid json")
    }

    #[test]
    fn refine_on_object_rejects_cleanly_with_fallback_and_no_partial_zod_erasure() {
        let src = r#"
const z = {
  number() { return { _zod: { def: { type: "number", checks: [] } } }; },
  string() { return { _zod: { def: { type: "string", checks: [] } } }; },
  object(shape) {
    return {
      _zod: { def: { type: "object", shape, checks: [] } },
      refine(fn) {
        return { _zod: { def: { type: "object", shape, checks: [{ _zod: { def: { check: "custom", fn } } }] } } };
      },
    };
  },
};
const StaticUser = z.object({ a: z.number() });
const DynamicUser = z.object({ a: z.number(), b: z.number() }).refine((v) => v.a < v.b);
export function f(x) { return [StaticUser.safeParse(x), DynamicUser.safeParse(x)]; }
"#;
        let res = run_adapter(src);
        assert_eq!(res.compiled_sites, 1, "StaticUser compiles, DynamicUser falls back");
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "schema.refine.fallback"),
            "expected schema.refine.fallback diagnostic, got: {:?}",
            res.diagnostics
        );
        assert!(
            !res.erased_packages.contains("zod"),
            "zod must NEVER be erased when a zod schema falls back"
        );
    }

    #[test]
    fn exact_optional_rejects_explicit_undefined_and_accepts_absent_key() {
        let obj_ir = SchemaIr::Object {
            fields: vec![crate::ir::ObjectFieldIr {
                key: "a".to_string(),
                schema: SchemaIr::ExactOptional {
                    inner: Box::new(SchemaIr::plain_string()),
                },
            }],
            strict: false,
            mode: crate::ir::ObjectMode::Strip,
            catchall: None,
            preserve_descriptors: false,
        };
        let obj_parser = emit_zod_parser(&obj_ir, "__t0");
        let res = eval_js_json(&format!(
            r#"(() => {{
                const p = {obj_parser};
                return {{
                    absent: p.safeParse({{}}).success,
                    present: p.safeParse({{ a: "hi" }}).success,
                    explicitUndef: p.safeParse({{ a: undefined }}).success,
                    wrongType: p.safeParse({{ a: 123 }}).success
                }};
            }})()"#
        ));
        assert_eq!(res["absent"], true);
        assert_eq!(res["present"], true);
        assert_eq!(res["explicitUndef"], false);
        assert_eq!(res["wrongType"], false);

        let single_ir = SchemaIr::ExactOptional {
            inner: Box::new(SchemaIr::plain_string()),
        };
        let single_parser = emit_zod_parser(&single_ir, "__t1");
        let single_res = eval_js_json(&format!(
            r#"(() => {{
                const p = {single_parser};
                return {{ str: p.safeParse("hi").success, undef: p.safeParse(undefined).success }};
            }})()"#
        ));
        assert_eq!(single_res["str"], true);
        assert_eq!(single_res["undef"], false);
    }

    #[test]
    fn valibot_stateful_function_default_falls_back_cleanly() {
        let src = r#"
let counter = 0;
const S = {
  kind: "schema",
  type: "object",
  entries: {
    id: {
      kind: "schema",
      type: "optional",
      wrapped: { kind: "schema", type: "number" },
      default: () => ++counter,
    },
  },
};
const v = { parse(s, x) { return x; } };
export function run(x) { return v.parse(S, x); }
"#;
        let res = run_adapter(src);
        assert_eq!(res.compiled_sites, 0, "stateful function default must NOT compile");
        assert!(
            res.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Fallback
                && d.code == "schema.impure_default.fallback"),
            "expected impure_default fallback diagnostic, got: {:?}",
            res.diagnostics
        );
        assert!(!res.erased_packages.contains("valibot"));
    }

    #[test]
    fn standard_schema_v1_emits_undefined_path_at_root_and_array_when_nested() {
        let ir = SchemaIr::Object {
            fields: vec![crate::ir::ObjectFieldIr {
                key: "a".to_string(),
                schema: SchemaIr::plain_number(),
            }],
            strict: false,
            mode: crate::ir::ObjectMode::Strip,
            catchall: None,
            preserve_descriptors: false,
        };
        let zod_p = emit_zod_parser(&ir, "__s0");
        let val_p = emit_valibot_parser(&ir, "__s1");
        let ak_p = emit_alloykit_compiled_parser(&ir, "__s2", "zod");
        let out = eval_js_json(&format!(
            r#"(() => {{
                const zp = {zod_p};
                const vp = {val_p};
                const ap = {ak_p};
                const check = (p) => {{
                    const root = p["~standard"].validate("bad");
                    const nested = p["~standard"].validate({{ a: "bad" }});
                    return {{
                        rootHasPath: root.issues[0].path !== undefined,
                        nestedPath: nested.issues[0].path
                    }};
                }};
                return {{ zod: check(zp), valibot: check(vp), alloykit: check(ap) }};
            }})()"#
        ));
        for k in ["zod", "valibot", "alloykit"] {
            assert_eq!(out[k]["rootHasPath"], false, "{k} root path must be undefined");
            assert_eq!(out[k]["nestedPath"], serde_json::json!(["a"]));
        }
    }

    #[test]
    fn recursive_lazy_compiles_with_real_error_stack_and_unsupported_lazy_never_strips_zod() {
        let mut name_str = SchemaIr::plain_string();
        if let SchemaIr::String { ref mut steps, .. } = name_str {
            steps.push(crate::ir::StringStep::Min { n: 1, msg: None });
        }
        let rec_ir = SchemaIr::Rec {
            id: 0,
            body: Box::new(SchemaIr::Object {
                fields: vec![
                    crate::ir::ObjectFieldIr {
                        key: "name".to_string(),
                        schema: name_str,
                    },
                    crate::ir::ObjectFieldIr {
                        key: "children".to_string(),
                        schema: SchemaIr::Array {
                            element: Box::new(SchemaIr::RecRef { id: 0 }),
                            min: None,
                            max: None,
                            exact_len: None,
                        },
                    },
                ],
                strict: true,
                mode: crate::ir::ObjectMode::Strict,
                catchall: None,
                preserve_descriptors: false,
            }),
        };
        let parser = emit_zod_parser(&rec_ir, "__rec0");
        let out = eval_js_json(&format!(
            r#"(() => {{
                const p = {parser};
                const ok = p.safeParse({{ name: "root", children: [{{ name: "a", children: [] }}] }});
                const bad = p.safeParse({{ name: "root", children: [{{ name: "", children: [] }}] }});
                return {{
                    ok: ok.success,
                    bad: bad.success,
                    stackType: typeof bad.error.stack,
                    issuePath: bad.error.issues[0].path
                }};
            }})()"#
        ));
        assert_eq!(out["ok"], true);
        assert_eq!(out["bad"], false);
        assert_eq!(out["stackType"], "string");
        assert_eq!(out["issuePath"], serde_json::json!(["children", 0, "name"]));

        // Verify fallback on unsupported z.lazy prunes escaped deps AND never strips zod
        let src = r#"
const Independent = { _zod: { def: { type: "string", checks: [] } } };
const ReferencedByLazy = { _zod: { def: { type: "string", checks: [] } } };
const BadLazy = {
  _zod: {
    def: {
      type: "lazy",
      getter: () => ({ _zod: { def: { type: "object", shape: { a: ReferencedByLazy }, checks: [{ _zod: { def: { check: "custom" } } }] } } }),
    },
  },
};
export function run(x) { return [Independent.safeParse(x), ReferencedByLazy.safeParse(x), BadLazy.safeParse(x)]; }
"#;
        let res = run_adapter(src);
        assert_eq!(res.compiled_sites, 1, "Independent compiles; ReferencedByLazy is pruned because BadLazy fell back");
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "schema.escape.fallback"),
            "ReferencedByLazy should emit escape fallback diagnostic"
        );
        assert!(
            !res.erased_packages.contains("zod"),
            "fallback on z.lazy must NEVER partially strip zod"
        );
    }

    #[test]
    fn pooled_quickjs_isolates_globals_across_calls() {
        let slice1 = r#"
            globalThis.__leaked_marker = "polluted";
            const S1 = { kind: "schema", type: "string" };
        "#;
        let r1 = eval_schemas_in_quickjs(slice1, &["S1".to_string()], &[]).expect("first eval");
        assert!(r1.compiled.contains_key("S1"));

        let slice2 = r#"
            const S2 = typeof globalThis.__leaked_marker === "undefined"
                ? { kind: "schema", type: "number" }
                : { kind: "schema", type: "boolean" };
        "#;
        let r2 = eval_schemas_in_quickjs(slice2, &["S2".to_string()], &[]).expect("second eval");
        assert!(matches!(
            r2.compiled.get("S2").map(|s| &s.ir),
            Some(SchemaIr::Number { .. })
        ));
    }

    #[test]
    fn quickjs_eval_failure_returns_typed_schema_eval_error() {
        let err = eval_schemas_in_quickjs("const broken = ;", &["broken".to_string()], &[])
            .expect_err("invalid JS slice must return SchemaEvalError::Eval");
        assert!(matches!(err, SchemaEvalError::Eval(_)));
        assert!(std::error::Error::source(&err).is_some());
        assert!(err.to_string().contains("quickjs eval failed"));
    }

    #[test]
    fn closed_fn_verifier_accepts_pure_and_rejects_free_vars_and_forbidden_syntax() {
        assert!(closed_fn::verify_closed_pure_fn("(x) => typeof x === \"number\" && Number.isFinite(x)").is_some());
        assert!(closed_fn::verify_closed_pure_fn("({ a, b }) => a <= b && Math.abs(a - b) < 10").is_some());
        assert!(closed_fn::verify_closed_pure_fn("function(v) { const n = Number(v); return n > 0; }").is_some());
        // Rejects free variables, this, eval, Function, async, generators
        assert!(closed_fn::verify_closed_pure_fn("(x) => ALLOWED.has(x)").is_none());
        assert!(closed_fn::verify_closed_pure_fn("(x) => this.check(x)").is_none());
        assert!(closed_fn::verify_closed_pure_fn("(x) => eval(x)").is_none());
        assert!(closed_fn::verify_closed_pure_fn("async (x) => x").is_none());
        assert!(closed_fn::verify_closed_pure_fn("function*(x) { yield x; }").is_none());
    }

    #[test]
    fn discriminated_union_emits_o1_switch_and_intersection_merges_strict_peer_keys() {
        let union_ir = SchemaIr::Union {
            discriminator: Some("kind".to_string()),
            msg: None,
            options: vec![
                SchemaIr::Object {
                    fields: vec![
                        crate::ir::ObjectFieldIr {
                            key: "kind".to_string(),
                            schema: SchemaIr::Literal {
                                value: serde_json::json!("click"),
                                special: None,
                                msg: None,
                            },
                        },
                        crate::ir::ObjectFieldIr {
                            key: "x".to_string(),
                            schema: SchemaIr::plain_number(),
                        },
                    ],
                    strict: true,
                    mode: crate::ir::ObjectMode::Strict,
                    catchall: None,
                    preserve_descriptors: false,
                },
                SchemaIr::Object {
                    fields: vec![
                        crate::ir::ObjectFieldIr {
                            key: "kind".to_string(),
                            schema: SchemaIr::Literal {
                                value: serde_json::json!("text"),
                                special: None,
                                msg: None,
                            },
                        },
                        crate::ir::ObjectFieldIr {
                            key: "msg".to_string(),
                            schema: SchemaIr::plain_string(),
                        },
                    ],
                    strict: true,
                    mode: crate::ir::ObjectMode::Strict,
                    catchall: None,
                    preserve_descriptors: false,
                },
            ],
        };
        let parser = emit_zod_parser(&union_ir, "__du");
        assert!(parser.contains("switch(v.kind)"), "expected O(1) switch dispatch, got: {parser}");
        let res = eval_js_json(&format!(
            r#"(() => {{
                const p = {parser};
                return {{
                    click: p.safeParse({{ kind: "click", x: 5 }}).success,
                    text: p.safeParse({{ kind: "text", msg: "hi" }}).success,
                    bad: p.safeParse({{ kind: "other" }}).success
                }};
            }})()"#
        ));
        assert_eq!(res["click"], true);
        assert_eq!(res["text"], true);
        assert_eq!(res["bad"], false);

        // Zod strict + strict intersection allows merged peer keys { a, b } and rejects { a, b, c }
        let inter_ir = SchemaIr::Intersection {
            allow_peer_keys: true,
            left: Box::new(SchemaIr::Object {
                fields: vec![crate::ir::ObjectFieldIr {
                    key: "a".to_string(),
                    schema: SchemaIr::plain_string(),
                }],
                strict: true,
                mode: crate::ir::ObjectMode::Strict,
                catchall: None,
                preserve_descriptors: false,
            }),
            right: Box::new(SchemaIr::Object {
                fields: vec![crate::ir::ObjectFieldIr {
                    key: "b".to_string(),
                    schema: SchemaIr::plain_number(),
                }],
                strict: true,
                mode: crate::ir::ObjectMode::Strict,
                catchall: None,
                preserve_descriptors: false,
            }),
        };
        let ip = emit_zod_parser(&inter_ir, "__in");
        let ires = eval_js_json(&format!(
            r#"(() => {{
                const p = {ip};
                return {{
                    ok: p.safeParse({{ a: "ok", b: 1 }}),
                    extra: p.safeParse({{ a: "ok", b: 1, c: 2 }}).success
                }};
            }})()"#
        ));
        assert_eq!(ires["ok"]["success"], true);
        assert_eq!(ires["ok"]["data"], serde_json::json!({ "a": "ok", "b": 1 }));
        assert_eq!(ires["extra"], false);
    }

    #[test]
    fn json_parser_stringify_and_json_schema_expr_emit_cleanly() {
        let ir = SchemaIr::Object {
            fields: vec![
                crate::ir::ObjectFieldIr {
                    key: "id".to_string(),
                    schema: SchemaIr::plain_string(),
                },
                crate::ir::ObjectFieldIr {
                    key: "n".to_string(),
                    schema: SchemaIr::plain_number(),
                },
            ],
            strict: false,
            mode: crate::ir::ObjectMode::Strip,
            catchall: None,
            preserve_descriptors: false,
        };
        let jp = emit_json_parser(&ir, "__jp");
        let sf = emit_stringify(&ir, "__sf");
        let out = eval_js_json(&format!(
            r#"(() => {{
                const parseJson = {jp};
                const stringify = {sf};
                return {{
                    ok: parseJson('{{"id":"a","n":7}}'),
                    badJson: parseJson('{{broken'),
                    badSchema: parseJson('{{"id":123,"n":7}}'),
                    str: stringify({{ id: "a", n: 7 }})
                }};
            }})()"#
        ));
        assert_eq!(out["ok"], serde_json::json!({ "ok": true, "value": { "id": "a", "n": 7 } }));
        assert_eq!(out["badJson"]["ok"], false);
        assert_eq!(out["badJson"]["path"], "$");
        assert_eq!(out["badSchema"]["ok"], false);
        assert_eq!(out["badSchema"]["path"], "$.id");
        assert_eq!(out["str"], r#"{"id":"a","n":7}"#);

        // Small JSON Schema -> inline literal; Large (> 2KB) -> JSON.parse(...)
        assert!(!emit_json_schema_expr(r#"{"type":"string"}"#).contains("JSON.parse"));
        let big = format!(r#"{{"description":"{}"}}"#, "x".repeat(2500));
        assert!(emit_json_schema_expr(&big).starts_with("JSON.parse("));
    }

    #[test]
    fn arktype_parser_emits_callable_assert_allows_and_preserves_descriptors() {
        let ir = SchemaIr::Object {
            fields: vec![
                crate::ir::ObjectFieldIr {
                    key: "a".to_string(),
                    schema: SchemaIr::plain_number(),
                },
                crate::ir::ObjectFieldIr {
                    key: "b".to_string(),
                    schema: SchemaIr::ExactOptional {
                        inner: Box::new(SchemaIr::plain_string()),
                    },
                },
                crate::ir::ObjectFieldIr {
                    key: "c".to_string(),
                    schema: SchemaIr::Default {
                        inner: Box::new(SchemaIr::plain_string()),
                        default_value: serde_json::json!("def"),
                    },
                },
            ],
            strict: false,
            mode: crate::ir::ObjectMode::ArkDelete,
            catchall: None,
            preserve_descriptors: true,
        };
        let p = emit_arktype_parser(&ir, "__ark");
        let out = eval_js_json(&format!(
            r#"(() => {{
                const T = {p};
                const obj = {{ extra: 99 }};
                Object.defineProperty(obj, "a", {{ value: 7, enumerable: false, writable: true, configurable: true }});
                const res = T(obj);
                const bad = T({{ a: "nope" }});
                return {{
                    a: res.a,
                    aEnum: Object.getOwnPropertyDescriptor(res, "a").enumerable,
                    c: res.c,
                    hasExtra: "extra" in res,
                    allowsOk: T.allows({{ a: 1 }}),
                    allowsExplicitUndef: T.allows({{ a: 1, b: undefined }}),
                    badCount: bad.count,
                    badSummaryType: typeof bad.summary
                }};
            }})()"#
        ));
        assert_eq!(out["a"], 7);
        assert_eq!(out["aEnum"], false);
        assert_eq!(out["c"], "def");
        assert_eq!(out["hasExtra"], false);
        assert_eq!(out["allowsOk"], true);
        assert_eq!(out["allowsExplicitUndef"], false);
        assert_eq!(out["badCount"], 1);
        assert_eq!(out["badSummaryType"], "string");
    }

    #[test]
    fn yup_parser_supports_coercion_not_one_of_and_cast() {
        let mut label_str = SchemaIr::plain_string();
        if let SchemaIr::String { ref mut steps, .. } = label_str {
            steps.push(crate::ir::StringStep::Trim);
            steps.push(crate::ir::StringStep::ToLower);
            steps.push(crate::ir::StringStep::Min { n: 1, msg: None });
        }
        let ir = SchemaIr::Object {
            fields: vec![
                crate::ir::ObjectFieldIr {
                    key: "count".to_string(),
                    schema: SchemaIr::YupCoerce {
                        target: "number".to_string(),
                        inner: Box::new(SchemaIr::Number {
                            coerce: false,
                            int: true,
                            finite: true,
                            min: Some(1.0),
                            min_exclusive: false,
                            max: None,
                            max_exclusive: false,
                            multiple_of: None,
                            multiple_of_mode: crate::ir::MultipleOfMode::ZodV4,
                            msg: None,
                        }),
                    },
                },
                crate::ir::ObjectFieldIr {
                    key: "active".to_string(),
                    schema: SchemaIr::Default {
                        inner: Box::new(SchemaIr::YupCoerce {
                            target: "boolean".to_string(),
                            inner: Box::new(SchemaIr::Boolean { coerce: false, msg: None }),
                        }),
                        default_value: serde_json::json!(false),
                    },
                },
                crate::ir::ObjectFieldIr {
                    key: "label".to_string(),
                    schema: SchemaIr::NotOneOf {
                        inner: Box::new(SchemaIr::YupCoerce {
                            target: "string".to_string(),
                            inner: Box::new(label_str),
                        }),
                        forbidden: vec![serde_json::json!("root")],
                    },
                },
            ],
            strict: false,
            mode: crate::ir::ObjectMode::Strip,
            catchall: None,
            preserve_descriptors: false,
        };
        let p = emit_yup_parser(&ir, "__yup");
        let out = eval_js_json(&format!(
            r#"(() => {{
                const S = {p};
                return {{
                    valid: S.validateSync({{ count: "7", label: "  Hi  ", extra: 1 }}),
                    castZero: S.cast({{ count: "0", active: "1", label: "  ROOT  ", extra: 1 }}),
                    rejectRoot: S.isValidSync({{ count: 1, label: "  ROOT " }}),
                    rejectEmpty: S.isValidSync({{ count: 1, label: "   " }}),
                    rejectBlankNum: S.isValidSync({{ count: "", label: "ok" }})
                }};
            }})()"#
        ));
        assert_eq!(out["valid"], serde_json::json!({ "count": 7, "active": false, "label": "hi" }));
        assert_eq!(out["castZero"], serde_json::json!({ "count": 0, "active": true, "label": "root" }));
        assert_eq!(out["rejectRoot"], false);
        assert_eq!(out["rejectEmpty"], false);
        assert_eq!(out["rejectBlankNum"], false);
    }

    #[test]
    fn static_valibot_fast_path_extracts_without_quickjs() {
        let src = r#"
var valibot_exports = {};
__export(valibot_exports, {
  object: () => object,
  strictObject: () => strictObject,
  pipe: () => pipe,
  string: () => string,
  minLength: () => minLength,
  trim: () => trim,
  number: () => number,
  integer: () => integer,
  safeParse: () => safeParse
});
const S = valibot_exports.strictObject({
  name: valibot_exports.pipe(valibot_exports.string(), valibot_exports.trim(), valibot_exports.minLength(2)),
  age: valibot_exports.pipe(valibot_exports.number(), valibot_exports.integer())
});
// "~run" marker so static env recognizes valibot bundle
const _m = "~run";
export function run(x) { return valibot_exports.safeParse(S, x); }
"#;
        let res = run_adapter(src);
        assert_eq!(res.compiled_sites, 1, "static valibot fast-path should compile S with zero QuickJS!");
        assert!(res.erased_packages.contains("valibot"));
    }

    #[test]
    fn bundled_valibot_standalone_and_inline_parse_without_provenance() {
        // Simulates tree-shaken & minified esbuild Valibot bundle with NO SourceMap provenance:
        // - standalone direct `p(S, x)` (minified `parse`)
        // - standalone `sp(S, x)` (minified `safeParse`)
        // - standalone `chk(S, x)` (minified `is`)
        // - inline `p(object({ title: string() }), x)`
        // - namespace `v.parse(v.object({ n: v.number() }), x)`
        let src = r#"
function _standardSchema(s) {
  s["~standard"] = { version: 1, vendor: "valibot", validate: (v) => s["~run"]({ value: v }, {}) };
  return s;
}
function string() {
  return _standardSchema({ kind: "schema", type: "string", async: false, "~run"(d) { d.typed = typeof d.value === "string"; if (!d.typed) d.issues = [{ message: "str" }]; return d; } });
}
function number() {
  return _standardSchema({ kind: "schema", type: "number", async: false, "~run"(d) { d.typed = typeof d.value === "number"; if (!d.typed) d.issues = [{ message: "num" }]; return d; } });
}
function object(entries) {
  return _standardSchema({ kind: "schema", type: "object", async: false, entries, "~run"(d) { return d; } });
}
class ValiError extends Error { constructor(issues) { super(issues[0].message); this.issues = issues; } }
function p(schema, input) {
  const dataset = schema["~run"]({ value: input }, {});
  if (dataset.issues) throw new ValiError(dataset.issues);
  return dataset.value;
}
function sp(schema, input) {
  const dataset = schema["~run"]({ value: input }, {});
  return { typed: dataset.typed, success: !dataset.issues, output: dataset.value, issues: dataset.issues };
}
function chk(schema, input) {
  return !schema["~run"]({ value: input }, {}).issues;
}
var v = {};
__export(v, { object: () => object, string: () => string, number: () => number, parse: () => p });
const S = object({ id: string(), count: number() });
export function runParse(x) { return p(S, x); }
export function runSafe(x) { return sp(S, x); }
export function runIs(x) { return chk(S, x); }
export function runInlineDirect(x) { return p(object({ title: string() }), x); }
export function runInlineNs(x) { return v.parse(v.object({ n: v.number() }), x); }
"#;
        let res = run_adapter(src);
        assert_eq!(
            res.compiled_sites, 3,
            "expected S + inline direct + inline ns to compile AOT, diagnostics: {:?}",
            res.diagnostics
        );
        assert!(res.erased_packages.contains("valibot"));
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(transformed.contains("S.parse(x)"), "expected minified p(S, x) -> S.parse(x), got:\n{transformed}");
        assert!(transformed.contains("S.safeParse(x)"), "expected minified sp(S, x) -> S.safeParse(x)");
        assert!(transformed.contains("S.is(x)"), "expected minified chk(S, x) -> S.is(x)");
        assert!(transformed.contains("__ak_vi_0.parse(x)"), "expected inline direct parse hoisted & rewritten");
        assert!(transformed.contains("__ak_vi_1.parse(x)"), "expected inline ns v.parse hoisted & rewritten");

        // Verify runtime behavior of the compiled output in QuickJS
        let runnable = transformed
            .replace("__export(v, { object: () => object, string: () => string, number: () => number, parse: () => p });", "")
            .replace("export function ", "function ");
        let out = eval_js_json(&format!(
            r#"(() => {{
                {runnable}
                return {{
                    ok: runParse({{ id: "a", count: 3 }}),
                    safeBad: runSafe({{ id: 1, count: 3 }}).success,
                    isOk: runIs({{ id: "a", count: 3 }}),
                    isBad: runIs({{ id: "a", count: "bad" }}),
                    inlDirect: runInlineDirect({{ title: "hi" }}),
                    inlNs: runInlineNs({{ n: 42 }})
                }};
            }})()"#
        ));
        assert_eq!(out["ok"], serde_json::json!({ "id": "a", "count": 3 }));
        assert_eq!(out["safeBad"], false);
        assert_eq!(out["isOk"], true);
        assert_eq!(out["isBad"], false);
        assert_eq!(out["inlDirect"], serde_json::json!({ "title": "hi" }));
        assert_eq!(out["inlNs"], serde_json::json!({ "n": 42 }));
    }

    #[test]
    fn hono_openapi_validator_with_valibot_schema_compiles_aot() {
        // Simulates bundled Hono + hono/validator + @hono/standard-validator + hono-openapi's 2-hop
        // `validator("json" | "query", valibotSchema)` with NO SourceMap provenance.
        let src = r#"
function _standardSchema(s) {
  s["~standard"] = { version: 1, vendor: "valibot", validate: (v) => s["~run"]({ value: v }, {}) };
  return s;
}
function string() {
  return _standardSchema({ kind: "schema", type: "string", async: false, "~run"(d) { d.typed = typeof d.value === "string"; if (!d.typed) d.issues = [{ message: "str" }]; return d; } });
}
function object(entries) {
  return _standardSchema({ kind: "schema", type: "object", async: false, entries, "~run"(d) { return d; } });
}
function honoValidator(target, validationFunction) {
  return async (c, next) => {
    const res = await validationFunction({}, c);
    if (res instanceof Response) return res;
    c.req.addValidatedData(target, res);
    await next();
  };
}
function sValidator(target, schema, hook) {
  return honoValidator(target, async (value) => schema["~standard"].validate(value));
}
function validator2(target, schema, hook) {
  return Object.assign(sValidator(target, schema, hook), { meta: target });
}
const BodySchema = object({ name: string() });
export const mw1 = validator2("json", BodySchema);
export const mw2 = validator2("query", object({ q: string() }));
"#;
        let res = run_adapter(src);
        assert_eq!(
            res.compiled_sites, 2,
            "expected both BodySchema and inline query schema in hono-openapi validator() to compile AOT, diagnostics: {:?}",
            res.diagnostics
        );
        assert!(
            res.diagnostics
                .iter()
                .all(|d| d.kind != DiagnosticKind::Fallback),
            "expected zero fallbacks for hono-openapi validator(valibotSchema), got: {:?}",
            res.diagnostics
        );
        assert!(res.erased_packages.contains("valibot"));
    }

    #[test]
    fn r12_21_arktype_integer_1e20_yup_proto_and_ark_errors_instanceof() {
        use crate::ir::{ObjectFieldIr, ObjectMode};

        // 1. R12-21(b) + R11-3: Zod rejects 1e20 (Number.isSafeInteger), ArkType accepts 1e20 (Number.isInteger)
        let int_ir = SchemaIr::Number {
            min: None,
            min_exclusive: false,
            max: None,
            max_exclusive: false,
            int: true,
            finite: true,
            multiple_of: None,
            multiple_of_mode: crate::ir::MultipleOfMode::ZodV4,
            coerce: false,
            msg: None,
        };
        let zod_js = emit_zod_parser(&int_ir, "__ak_z");
        let ark_js = emit_arktype_parser(&int_ir, "__ak_a");
        assert!(zod_js.contains("Number.isSafeInteger(v)"));
        assert!(ark_js.contains("Number.isInteger(v)"));
        assert!(!ark_js.contains("Number.isSafeInteger(v)"));

        // 2. R12-21(c) + R11-1: Required object with ["__proto__"] must NEVER emit literal `{ __proto__: ... }`
        //    or `_o.__proto__ = ...` in either validate or Yup cast!
        let proto_obj = SchemaIr::Object {
            fields: vec![
                ObjectFieldIr {
                    key: "__proto__".to_string(),
                    schema: SchemaIr::Any,
                },
                ObjectFieldIr {
                    key: "a".to_string(),
                    schema: SchemaIr::Any,
                },
            ],
            strict: false,
            mode: ObjectMode::Strip,
            catchall: None,
            preserve_descriptors: false,
        };
        let yup_js = emit_yup_parser(&proto_obj, "__ak_y");
        assert!(
            yup_js.contains("Object.defineProperty(_o,\"__proto__\""),
            "expected defineProperty for __proto__ in Yup validate & cast, got: {yup_js}"
        );
        assert!(
            !yup_js.contains("_o.__proto__="),
            "must never assign _o.__proto__ directly in Yup cast, got: {yup_js}"
        );
        assert!(
            !yup_js.contains("return{__proto__:"),
            "must never emit literal __proto__ setter in object return, got: {yup_js}"
        );

        // 3. R12-21(a): User code checking `instanceof type.errors` must retain runtime ArkType
        let src = r#"
const User = type({ name: "string" });
export function parse(v) {
  const out = User(v);
  if (out instanceof type.errors) return { ok: false, summary: out.summary };
  return { ok: true, out };
}
"#;
        let alloc = oxc_allocator::Allocator::default();
        let parsed = oxc_parser::Parser::new(&alloc, src, oxc_span::SourceType::mjs()).parse();
        let ctx = AdapterContext {
            source: src,
            program: &parsed.program,
            provenance: None,
            target: &alloyc_air::CLOUDFLARE_WORKERD_V8,
        };
        assert!(user_code_uses_arktype_errors_instanceof(&ctx));
    }

    #[test]
    fn r13_15_16_17_record_proto_exhaustive_enum_and_multiple_of_parity() {
        use crate::ir::{MultipleOfMode, ObjectFieldIr, ObjectMode, StringStep};

        // 1. R13-15: Record with key transform (`z.string().trim()`) must guard `kr === "__proto__"`
        //    AFTER running `key_fn(k)` so `" __proto__ "` never pollutes `o`'s prototype.
        let mut trimmed_str = SchemaIr::plain_string();
        if let SchemaIr::String { ref mut steps, .. } = trimmed_str {
            steps.push(StringStep::Trim);
        }
        let rec_proto_ir = SchemaIr::Record {
            key: Some(Box::new(trimmed_str)),
            value: Box::new(SchemaIr::Object {
                fields: vec![ObjectFieldIr {
                    key: "admin".to_string(),
                    schema: SchemaIr::Boolean { coerce: false, msg: None },
                }],
                strict: false,
                mode: ObjectMode::Strip,
                catchall: None,
                preserve_descriptors: false,
            }),
            exhaustive: false,
        };
        let rec_proto_js = emit_zod_parser(&rec_proto_ir, "__ak_r15");

        // 2. R13-16: Zod v4 exhaustive enum-keyed record requires all enum keys & rejects extras,
        //    whereas non-exhaustive (Zod v3 / Valibot) allows partial subsets.
        let enum_rec_exhaustive = SchemaIr::Record {
            key: Some(Box::new(SchemaIr::Enum {
                values: vec!["a".to_string(), "b".to_string()],
                msg: None,
            })),
            value: Box::new(SchemaIr::plain_number()),
            exhaustive: true,
        };
        let enum_rec_partial = SchemaIr::Record {
            key: Some(Box::new(SchemaIr::Enum {
                values: vec!["a".to_string(), "b".to_string()],
                msg: None,
            })),
            value: Box::new(SchemaIr::plain_number()),
            exhaustive: false,
        };
        let enum_ex_js = emit_zod_parser(&enum_rec_exhaustive, "__ak_r16e");
        let enum_part_js = emit_valibot_parser(&enum_rec_partial, "__ak_r16p");

        // 3. R13-17: Valibot multipleOf(0.1) uses exact IEEE-754 `%` (0.3/1.0/2.0 fail, 0.2/0 pass);
        //    Zod v4 multipleOf(0.1) uses floatSafeRemainder (0.3/1.0/2.0 pass, 0.35/0.15 fail).
        let val_mult_ir = SchemaIr::Number {
            coerce: false,
            int: false,
            finite: false,
            min: None,
            min_exclusive: false,
            max: None,
            max_exclusive: false,
            multiple_of: Some(0.1),
            multiple_of_mode: MultipleOfMode::ExactMod,
            msg: None,
        };
        let zod_mult_ir = SchemaIr::Number {
            coerce: false,
            int: false,
            finite: true,
            min: None,
            min_exclusive: false,
            max: None,
            max_exclusive: false,
            multiple_of: Some(0.1),
            multiple_of_mode: MultipleOfMode::ZodV4,
            msg: None,
        };
        let val_mult_js = emit_valibot_parser(&val_mult_ir, "__ak_r17v");
        let zod_mult_js = emit_zod_parser(&zod_mult_ir, "__ak_r17z");

        let rt = Runtime::new().expect("quickjs runtime");
        let ctx = Context::full(&rt).expect("quickjs context");
        let out: String = ctx.with(|c| {
            let script = format!(
                r#"(() => {{
                  const RecProto = {rec_proto_js};
                  const out = RecProto.parse({{ " __proto__ ": {{ admin: true }}, ok: {{ admin: false }} }});
                  const r15 = {{
                    admin: out.admin ?? null,
                    globalAdmin: ({{}}).admin ?? null,
                    okAdmin: out.ok?.admin ?? null,
                    ownProto: Object.prototype.hasOwnProperty.call(out, "__proto__"),
                  }};

                  const EnumEx = {enum_ex_js};
                  const EnumPart = {enum_part_js};
                  const r16 = {{
                    exOnlyA: EnumEx.safeParse({{ a: 1 }}).success,
                    exBoth: EnumEx.safeParse({{ a: 1, b: 2 }}).success,
                    exExtra: EnumEx.safeParse({{ a: 1, b: 2, c: 3 }}).success,
                    partOnlyA: EnumPart.safeParse({{ a: 1 }}).success,
                    partExtra: EnumPart.safeParse({{ a: 1, c: 3 }}).success,
                  }};

                  const ValMult = {val_mult_js};
                  const ZodMult = {zod_mult_js};
                  const r17 = {{
                    val: [0, 0.2, 0.3, 0.35, 1.0, 2.0].map(n => ValMult.safeParse(n).success),
                    zod: [0, 0.2, 0.3, 0.35, 0.15, 1.0, 2.0].map(n => ZodMult.safeParse(n).success),
                  }};
                  return JSON.stringify({{ r15, r16, r17 }});
                }})()"#
            );
            c.eval::<String, _>(script).expect("eval audit13 schema")
        });

        let parsed: serde_json::Value = serde_json::from_str(&out).expect("parse json");
        assert_eq!(
            parsed["r15"],
            serde_json::json!({
                "admin": null,
                "globalAdmin": null,
                "okAdmin": false,
                "ownProto": false,
            })
        );
        assert_eq!(
            parsed["r16"],
            serde_json::json!({
                "exOnlyA": false,
                "exBoth": true,
                "exExtra": false,
                "partOnlyA": true,
                "partExtra": false,
            })
        );
        assert_eq!(
            parsed["r17"],
            serde_json::json!({
                "val": [true, true, false, false, false, false],
                "zod": [true, true, true, false, false, true, true],
            })
        );
    }

    #[test]
    fn static_zod_handles_const_regex_msg_identity_transform_and_const_enum() {
        use oxc_allocator::Allocator;
        use oxc_parser::Parser;
        use oxc_span::SourceType;

        let src = r#"
import { z } from "zod";
const SAFE_ID = /^[a-z0-9-]+$/;
const SAFE_RE_CTOR = new RegExp("^[a-z]+$", "i");
const REGIONS = ["us", "eu"];
const ROLES = Object.freeze(["admin", "member"]);
const STATUS_OBJ = { OK: "ok", ERR: "err" };
const A = z.string().min(2, "too short").max(20, { message: "too long" }).regex(SAFE_ID, "invalid id");
const B = z.string().min(2).transform((v) => v);
const B2 = z.string().transform(function(x) { return x; });
const B_NON_ID = z.string().transform((v) => v.trim());
const C = z.enum(REGIONS);
const C2 = z.enum(ROLES, "bad role");
const C3 = z.enum(STATUS_OBJ);
const D = z.string().regex(SAFE_RE_CTOR);
"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        let mut ns = FxHashSet::default();
        ns.insert("z".to_string());
        let env = static_zod::StaticZodEnv::detect(&parsed.program, src, &ns, None);
        assert_eq!(
            env.const_regexes.get("SAFE_ID"),
            Some(&("^[a-z0-9-]+$".to_string(), String::new()))
        );
        assert_eq!(
            env.const_regexes.get("SAFE_RE_CTOR"),
            Some(&("^[a-z]+$".to_string(), "i".to_string()))
        );
        assert_eq!(
            env.const_string_arrays.get("REGIONS"),
            Some(&vec!["us".to_string(), "eu".to_string()])
        );
        assert_eq!(
            env.const_string_arrays.get("ROLES"),
            Some(&vec!["admin".to_string(), "member".to_string()])
        );
        assert_eq!(
            env.const_string_arrays.get("STATUS_OBJ"),
            Some(&vec!["ok".to_string(), "err".to_string()])
        );

        let resolved = FxHashMap::default();
        let mut extracted: FxHashMap<String, SchemaIr> = FxHashMap::default();
        for stmt in &parsed.program.body {
            if let oxc_ast::ast::Statement::VariableDeclaration(vd) = stmt {
                for d in &vd.declarations {
                    if let (oxc_ast::ast::BindingPattern::BindingIdentifier(id), Some(init)) =
                        (&d.id, &d.init)
                        && let Some(ir) = static_zod::try_extract_zod_expr(init, &env, &resolved)
                    {
                        extracted.insert(id.name.to_string(), ir);
                    }
                }
            }
        }

        assert!(extracted.contains_key("A"), "2-arg .min/.max/.regex(CONST_RE, msg) must extract statically");
        assert!(extracted.contains_key("B"), "arrow identity .transform(v => v) must extract statically");
        assert!(extracted.contains_key("B2"), "fn identity .transform(function(x){{return x;}}) must extract statically");
        assert!(!extracted.contains_key("B_NON_ID"), "non-identity .transform(v => v.trim()) must NOT extract as identity");
        assert!(extracted.contains_key("C"), "z.enum(CONST_ARR) must extract statically");
        assert!(extracted.contains_key("C2"), "z.enum(Object.freeze([...]), msg) must extract statically");
        assert!(extracted.contains_key("C3"), "z.enum(CONST_OBJ) must extract statically");
        assert!(extracted.contains_key("D"), ".regex(new RegExp(...)) const binding must extract statically");
    }

    #[test]
    fn quickjs_fallback_isolates_external_imports_and_failing_roots() {
        // Simulates a bundle where:
        // - S_ext depends on an external `cloudflare:workers` import (must be skipped without poisoning)
        // - S_throw throws inside QuickJS (must NOT kill S_good!)
        // - S_good is a clean Valibot schema that requires QuickJS fallback (custom non-static helper)
        let src = r#"
import { env } from "cloudflare:workers";
function _standardSchema(s) {
  s["~standard"] = { version: 1, vendor: "valibot", validate: (v) => s["~run"]({ value: v }, {}) };
  return s;
}
function string() {
  return _standardSchema({ kind: "schema", type: "string", async: false, "~run"(d) { return d; } });
}
function object(entries) {
  return _standardSchema({ kind: "schema", type: "object", async: false, entries, "~run"(d) { return d; } });
}
function makeGoodSchema() {
  return object({ ok: string() });
}
function makeExternalSchema() {
  return env ? object({ ext: string() }) : object({ ext: string() });
}
function makeThrowingSchema() {
  throw new Error("cannot eval in quickjs");
}
const S_good = makeGoodSchema();
const S_ext = makeExternalSchema();
const S_throw = makeThrowingSchema();
export function runGood(x) { return S_good["~standard"].validate(x); }
export function runExt(x) { return S_ext["~standard"].validate(x); }
export function runThrow(x) { return S_throw["~standard"].validate(x); }
"#;
        let res = run_adapter(src);
        assert!(
            res.compiled_sites >= 1,
            "S_good must still compile even when S_ext (external import) and S_throw (QuickJS error) are in the same bundle; diags={:?}",
            res.diagnostics
        );
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(
            transformed.contains("const S_good = (() =>") && transformed.contains("__ak_z"),
            "S_good should be AOT compiled:\n{transformed}"
        );
        assert!(
            transformed.contains("const S_ext = makeExternalSchema();")
                && transformed.contains("const S_throw = makeThrowingSchema();"),
            "S_ext and S_throw must stay untouched:\n{transformed}"
        );
    }

    #[test]
    fn static_zod_resolves_transitive_helpers_combinators_spread_and_compile_unwrap() {
        let src = r#"
import { WorkerEntrypoint } from "cloudflare:workers";
import { Buffer } from "node:buffer";
globalThis.Buffer = Buffer;
function compile(schema, opts) {
  if (!schema || !schema._zod) throw new Error("compile() fallback requires a Zod, Valibot, ArkType, Yup, or Standard Schema v1 object");
  return schema;
}
const MAX_NAME = 64;
const TAG_PREFIX = "ak_";
const z = {
  _zod: true,
  ZodObject: true,
  string: () => ({}),
  number: () => ({}),
  boolean: () => ({}),
  array: () => ({}),
  object: () => ({}),
  strictObject: () => ({}),
  literal: () => ({}),
  compile,
};
let EsmMeta;
var init_meta = __esm(() => {
  EsmMeta = z.object({ version: z.literal(["v1", "v2"]), createdAt: z.number().int() });
});
init_meta();
const BaseId = z.string().min(1).max(MAX_NAME).startsWith(TAG_PREFIX);
const CompiledId = compile(BaseId, { strict: true });
const BaseEntity = z.object({ id: CompiledId, name: z.string(), secret: z.string() });
const PublicEntity = BaseEntity.omit({ secret: true }).extend({
  tags: z.array(z.string()).default([]),
});
const PatchEntity = PublicEntity.partial().extend({ ...EsmMeta.shape });
export const CompiledPatch = compile(PatchEntity, { strict: true });
export class MyWorker extends WorkerEntrypoint {}
"#;
        let res = run_adapter(src);
        assert!(
            res.compiled_sites >= 1,
            "CompiledPatch (composed via transitive helpers, __esm, .omit/.extend/.partial/spread, and compile unwrap) must compile statically without QuickJS; diags={:?}",
            res.diagnostics
        );
        assert!(
            res.diagnostics
                .iter()
                .all(|d| d.code != "schema.quickjs.skipped_unevaluable"),
            "must NOT fall back to QuickJS or report external-import skip; diags={:?}",
            res.diagnostics
        );
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(
            !transformed.contains("compile(PatchEntity"),
            "CompiledPatch should be replaced by AOT parser:\n{transformed}"
        );
    }

    #[test]
    fn bundle_slice_index_splits_multi_var_and_isolates_globalthis_external_imports() {
        let src = r#"
import { WorkerEntrypoint } from "cloudflare:workers";
import { Buffer } from "node:buffer";
globalThis.Buffer = Buffer;
function _standardSchema(s) {
  if (globalThis.__ak_noop) {}
  s["~standard"] = { version: 1, vendor: "valibot", validate: (v) => s["~run"]({ value: v }, {}) };
  return s;
}
function string() {
  return _standardSchema({ kind: "schema", type: "string", async: false, "~run"(d) { return d; } });
}
function object(entries) {
  return _standardSchema({ kind: "schema", type: "object", async: false, entries, "~run"(d) { return d; } });
}
function makeCustomSchema() { return object({ id: string() }); }
var WorkerCls = class extends WorkerEntrypoint {}, CustomSchema = makeCustomSchema();
export function check(x) { return CustomSchema["~standard"].validate(x); }
"#;
        let res = run_adapter(src);
        assert!(
            res.compiled_sites >= 1,
            "CustomSchema inside merged multi-var with WorkerEntrypoint + globalThis.Buffer polyfill must slice cleanly and compile; diags={:?}",
            res.diagnostics
        );
        assert!(
            res.diagnostics
                .iter()
                .all(|d| d.code != "schema.quickjs.skipped_unevaluable"),
            "merged multi-var + globalThis polyfill must NOT taint CustomSchema; diags={:?}",
            res.diagnostics
        );
    }

    #[test]
    fn minified_valibot_structural_fingerprinting_and_multi_var_detection() {
        // Simulates real esbuild `--minify` output on Valibot 1.6 + Hono validator with 1-2 char names & zero sourcemaps!
        let src = r#"
function Xt(e){return e["~standard"]={version:1,vendor:"valibot",validate:t=>e["~run"]({value:t},{})},e}
function Ft(e){return Xt({kind:"schema",type:"string",reference:Ft,expects:"string",async:!1,message:e,"~run"(t){return typeof t.value=="string"?t.typed=!0:t.issues=[{message:"str"}],t}})}
function Mt(e){return{kind:"validation",type:"min_length",reference:Mt,async:!1,requirement:e,"~run"(t){return t.typed&&t.value.length<this.requirement&&(t.issues=[{message:"min"}]),t}}}
function Ot(e){return Xt({kind:"schema",type:"strict_object",reference:Ot,expects:"Object",async:!1,entries:e,"~run"(t){return t}})}
function Pt(...e){return Xt({...e[0],pipe:e,"~run"(t,n){for(let r of e)t=r["~run"](t,n);return t}})}
var unused=1,sp=(e,t)=>{let r=e["~run"]({value:t},{});return{typed:r.typed,success:!r.issues,output:r.value,issues:r.issues}},hv=(e,t)=>async(n,r)=>{let i=await t(n.req,n);if(i instanceof Response)return i;n.req.addValidatedData(e,i);await r()},vv=(e,t)=>hv(e,(n,r)=>sp(t,n)),S=Ot({name:Pt(Ft(),Mt(3))});
export const mw=vv("json",S);
export function check(x){return sp(S,x);}
"#;
        let res = run_adapter(src);
        assert!(
            res.compiled_sites >= 1,
            "minified Valibot 1.6 (mangled names + multi-var sp/hv/vv/S) must compile statically; diags={:?}",
            res.diagnostics
        );
        assert!(
            res.diagnostics
                .iter()
                .all(|d| d.kind != DiagnosticKind::Fallback),
            "expected zero fallbacks on minified Valibot bundle; diags={:?}",
            res.diagnostics
        );
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(
            transformed.contains("__ak_z")
                && !transformed.contains("sp(S,x)")
                && transformed.contains("S.safeParse(x)"),
            "expected AOT Valibot parser and rewritten sp(S,x):\n{transformed}"
        );
    }

    #[test]
    fn zod_454_compile_wrapper_delegating_to_compile_fn() {
        // Exact upstream Zod v4.5.4 Rolldown-bundled shape where `new Function` lives inside
        // internal `compileFn(schema)` while public `compile(schema, options)` delegates to it.
        let src = r#"
import { WorkerEntrypoint } from "cloudflare:workers";
function $constructor(tag, init) {
  function Cls(def) { this._zod = { def }; init(this, def); }
  return Cls;
}
const ZodString = $constructor("ZodString", (inst, def) => {});
const ZodObject = $constructor("ZodObject", (inst, def) => {});
function _string(Cls, p) { return new Cls({ type: "string", ...p }); }
function z_string(p) { return _string(ZodString, p); }
function z_object(shape) { return new ZodObject({ type: "object", shape: shape ?? {} }); }
function compileFn(schema) {
  const src = "return (v) => v;";
  return new Function("_zod", src)(schema._zod);
}
function compile(schema, options) {
  try {
    const parser = compileFn(schema);
    const clone$1 = { ...schema, _zod: { ...schema._zod, bag: {} } };
    const liveRun = schema._zod.run;
    const originalRun = liveRun.__originalRun ?? liveRun;
    const wrapped = (payload, ctx) => parser(payload, ctx);
    wrapped.__originalRun = originalRun;
    clone$1._zod.bag.fallbackRun = originalRun;
    clone$1._zod.run = wrapped;
    return clone$1;
  } catch (err) {
    if (options?.strict) throw err;
    return schema;
  }
}
const BaseId = z_string().min(1).max(64);
const CompiledId = compile(BaseId, { strict: true });
const ItemSchema = z_object({ id: CompiledId, name: z_string() });
export const CompiledItem = compile(ItemSchema, { strict: true });
export class Worker extends WorkerEntrypoint {}
"#;
        let res = run_adapter(src);
        assert!(
            res.compiled_sites >= 2,
            "both CompiledId and CompiledItem using Zod v4.5.4 compile() wrapper must compile statically; diags={:?}",
            res.diagnostics
        );
        assert!(
            res.diagnostics
                .iter()
                .all(|d| d.code != "schema.quickjs.skipped_unevaluable"),
            "must NOT fall back to QuickJS when Zod v4.5.4 compile() is detected; diags={:?}",
            res.diagnostics
        );
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(
            !transformed.contains("compile(BaseId") && !transformed.contains("compile(ItemSchema"),
            "both compile(...) sites should be replaced by AOT parsers:\n{transformed}"
        );
    }

    #[test]
    fn zod_compile_escape_retains_runtime_schema_when_extended_or_chained() {
        // Repro from 5cce211a (Round 8): a Zod v4.5.4 `compile(schema, { strict: true })` binding
        // composed downstream with `.extend()` (directly, transitively via an escaped schema, via
        // `export const`, or via `__esm` assignment) MUST retain its real Zod runtime schema so
        // `Base.extend(...)` never throws `TypeError: Base.extend is not a function` at boot,
        // while independent `SafeOnly` still compiles AOT!
        let src = r#"
function $constructor(tag, init) {
  function Cls(def) { this._zod = { def }; init(this, def); }
  return Cls;
}
const ZodString = $constructor("ZodString", (inst, def) => {});
const ZodNumber = $constructor("ZodNumber", (inst, def) => {});
const ZodObject = $constructor("ZodObject", (inst, def) => {});
const ZodLiteral = $constructor("ZodLiteral", (inst, def) => {});
function _string(Cls, p) { return new Cls({ type: "string", ...p }); }
function _number(Cls, p) { return new Cls({ type: "number", ...p }); }
function z_string(p) { return _string(ZodString, p); }
function z_number(p) { return _number(ZodNumber, p); }
function z_object(shape) { return new ZodObject({ type: "object", shape: shape ?? {} }); }
function z_literal(v) { return new ZodLiteral({ type: "literal", values: [v] }); }
function compileFn(schema) {
  return new Function("_zod", "return (v) => v;")(schema._zod);
}
function compile(schema, options) {
  try {
    const parser = compileFn(schema);
    const clone$1 = { ...schema, _zod: { ...schema._zod, bag: {} } };
    const liveRun = schema._zod.run;
    const originalRun = liveRun.__originalRun ?? liveRun;
    const wrapped = (payload, ctx) => parser(payload, ctx);
    wrapped.__originalRun = originalRun;
    clone$1._zod.bag.fallbackRun = originalRun;
    clone$1._zod.run = wrapped;
    return clone$1;
  } catch (err) {
    if (options?.strict) throw err;
    return schema;
  }
}

// Case 1: `export const` Base -> Extended -> uncompiled Outer (.refine)
export const ExportedBase = compile(z_object({ id: z_string(), version: z_number() }), { strict: true });
const MidExtended = compile(ExportedBase.extend({ kind: z_literal("v1") }), { strict: true });
export const UncompiledOuter = MidExtended.extend({ extra: z_string() }).refine((x) => Boolean(x));
export function checkBase(x) { return ExportedBase.safeParse(x); }

// Case 2: `__esm` assigned Base used by uncompiled `.extend()`
let EsmBase;
var init_esm = __esm(() => {
  EsmBase = compile(z_object({ a: z_string() }), { strict: true });
});
init_esm();
export const EsmChild = EsmBase.extend({ b: z_number() }).refine((x) => x.b > 0);

// Case 3: Side-effectful compile() options must NOT be unwrapped!
function getOpts() { return { strict: true }; }
export const ImpureOptsBase = compile(z_object({ p: z_string() }), getOpts());
export const ImpureOptsChild = ImpureOptsBase.extend({ q: z_number() }).refine((x) => x.q > 0);

// Case 4: Clean `compile(...)` only used with `.parse()` — MUST still compile AOT!
export const SafeOnly = compile(z_object({ ok: z_string() }), { strict: true });
export function run(x) { return SafeOnly.parse(x); }
"#;
        let res = run_adapter(src);
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(
            transformed.contains("export const ExportedBase = (z_object({ id: z_string(), version: z_number() }));"),
            "ExportedBase must unwrap compile(..., {{ strict: true }}) to raw Zod schema so MidExtended.extend() works without runtime new Function:\n{transformed}"
        );
        assert!(
            transformed.contains("const MidExtended = (ExportedBase.extend({ kind: z_literal(\"v1\") }));"),
            "MidExtended must unwrap compile() to raw Zod schema so UncompiledOuter.extend() works:\n{transformed}"
        );
        assert!(
            transformed.contains("EsmBase = (z_object({ a: z_string() }));"),
            "EsmBase must unwrap compile() to raw Zod schema so EsmChild.extend() works:\n{transformed}"
        );
        assert!(
            transformed.contains("export const ImpureOptsBase = compile(z_object({ p: z_string() }), getOpts());"),
            "Impure compile() options must NEVER be unwrapped:\n{transformed}"
        );
        assert!(
            transformed.contains("const __ak_zu") && transformed.contains(".safeParse(x);") && !transformed.contains("ExportedBase.safeParse(x)"),
            "Direct ExportedBase.safeParse(x) call must be rewritten to hoisted AOT helper while ExportedBase stays a raw Zod schema:\n{transformed}"
        );
        assert!(
            !transformed.contains("SafeOnly = compile(") && transformed.contains("__ak_zi"),
            "SafeOnly has no combinator escapes and MUST still compile AOT:\n{transformed}"
        );
        assert!(
            !res.erased_packages.contains("zod"),
            "zod must NOT be erased when runtime escaped schemas survive"
        );
    }

    #[test]
    fn multi_schema_valibot_and_zod_hoist_shared_helpers_once() {
        let valibot_src = r#"
function _std(o) { return { ...o, "~standard": { version: 1, vendor: "valibot", validate(v) { return o["~run"]({ value: v }); } } }; }
function string(m) { return _std({ kind: "schema", type: "string", async: false, message: m, "~run"(d) { return d; } }); }
function number(m) { return _std({ kind: "schema", type: "number", async: false, message: m, "~run"(d) { return d; } }); }
function object(entries) { return _std({ kind: "schema", type: "object", async: false, entries, "~run"(d) { return d; } }); }
function safeParse(schema, input) {
  const dataset = schema["~run"]({ value: input }, {});
  return { typed: dataset.typed, success: !dataset.issues, output: dataset.value, issues: dataset.issues };
}
const S1 = object({ a: string() });
const S2 = object({ b: number() });
export const f1 = (x) => safeParse(S1, x);
export const f2 = (x) => safeParse(S2, x);
"#;
        let v_res = run_adapter(valibot_src);
        let v_out = alloyc_mir::apply_text_edits(valibot_src, &v_res.edits);
        assert_eq!(
            v_out.matches("function __ak_vpath(").count(),
            1,
            "Valibot __ak_vpath must be hoisted exactly once:\n{v_out}"
        );
        assert_eq!(
            v_out.matches("function __ak_vfiss(").count(),
            1,
            "Valibot __ak_vfiss must be hoisted exactly once:\n{v_out}"
        );
        assert!(
            !v_out.contains("function _mkVPath(") && !v_out.contains("function _finVIss("),
            "Per-schema _mkVPath/_finVIss duplicates must be eliminated:\n{v_out}"
        );

        let zod_src = r#"
function $constructor(tag, init) { function Cls(def) { this._zod = { def }; init(this, def); } return Cls; }
const ZodString = $constructor("ZodString", () => {});
const ZodNumber = $constructor("ZodNumber", () => {});
const ZodObject = $constructor("ZodObject", () => {});
function z_string() { return new ZodString({ type: "string" }); }
function z_number() { return new ZodNumber({ type: "number" }); }
function z_object(shape) { return new ZodObject({ type: "object", shape }); }
const Z1 = z_object({ a: z_string() });
const Z2 = z_object({ b: z_number() });
export const g1 = (x) => Z1.safeParse(x);
export const g2 = (x) => Z2.safeParse(x);
"#;
        let z_res = run_adapter(zod_src);
        let z_out = alloyc_mir::apply_text_edits(zod_src, &z_res.edits);
        assert_eq!(
            z_out.matches("function __ak_zerr(").count(),
            1,
            "Zod __ak_zerr must be hoisted exactly once:\n{z_out}"
        );
        assert!(
            !z_out.contains("function _mkErr("),
            "Per-schema _mkErr duplicates must be eliminated:\n{z_out}"
        );
    }

    #[test]
    fn valibot_custom_messages_and_multi_field_object_issues() {
        // Repro from 7315db7c (Bug 3): Valibot `safeParse` must preserve custom error messages
        // (e.g. `minLength(1, "custom min msg")`) AND collect all failing object field issues
        // instead of short-circuiting on the first field.
        let src = r#"
function _std(o) { return { ...o, "~standard": { version: 1, vendor: "valibot", validate(v) { return o["~run"]({ value: v }); } } }; }
function string(m) { return _std({ kind: "schema", type: "string", async: false, message: m, "~run"(d) { return d; } }); }
function minLength(n, m) { return { kind: "validation", type: "min_length", async: false, requirement: n, message: m, "~run"(d) { return d; } }; }
function picklist(opts, m) { return _std({ kind: "schema", type: "picklist", async: false, options: opts, message: m, "~run"(d) { return d; } }); }
function optional(w) { return _std({ kind: "schema", type: "optional", async: false, wrapped: w, "~run"(d) { return d; } }); }
function object(entries) { return _std({ kind: "schema", type: "object", async: false, entries, "~run"(d) { return d; } }); }
function pipe(s, ...acts) { return _std({ ...s, pipe: [s, ...acts] }); }
function safeParse(schema, input) {
  const dataset = schema["~run"]({ value: input }, {});
  return { typed: dataset.typed, success: !dataset.issues, output: dataset.value, issues: dataset.issues };
}

const S = object({
  a: pipe(string(), minLength(1, "custom min msg")),
  b: optional(picklist(["x", "y"], "custom picklist msg")),
});
export function test1(v) { return safeParse(S, v); }
"#;
        let res = run_adapter(src);
        assert!(res.compiled_sites >= 1, "expected Valibot schema S to compile");
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(
            transformed.contains("custom min msg") && transformed.contains("custom picklist msg"),
            "compiled Valibot validator must preserve custom messages:\n{transformed}"
        );

        let rt = rquickjs::Runtime::new().unwrap();
        let qctx = rquickjs::Context::full(&rt).unwrap();
        let out_json: String = qctx.with(|ctx| {
            let runnable = transformed.replace("export function test1", "function test1");
            ctx.eval::<String, _>(format!(
                r#"(() => {{
                    {runnable}
                    const ok = test1({{ a: "hi", b: "x" }});
                    const r1 = test1({{ a: "" }});
                    const r2 = test1({{ a: "", b: "z" }});
                    return JSON.stringify({{
                      okSuccess: ok.success,
                      okOut: ok.output,
                      r1Success: r1.success,
                      r1Len: r1.issues.length,
                      r1Msg: r1.issues[0].message,
                      r1Path: r1.issues[0].path.map(p => p.key),
                      r2Len: r2.issues.length,
                      r2Msgs: r2.issues.map(i => i.message),
                      r2Paths: r2.issues.map(i => i.path.map(p => p.key)),
                    }});
                }})()"#
            ))
            .expect("compiled Valibot JS should evaluate cleanly")
        });
        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["okSuccess"], true);
        assert_eq!(v["okOut"], serde_json::json!({"a": "hi", "b": "x"}));
        assert_eq!(v["r1Success"], false);
        assert_eq!(v["r1Len"], 1);
        assert_eq!(v["r1Msg"], "custom min msg");
        assert_eq!(v["r1Path"], serde_json::json!(["a"]));
        assert_eq!(v["r2Len"], 2);
        assert_eq!(
            v["r2Msgs"],
            serde_json::json!(["custom min msg", "custom picklist msg"])
        );
        assert_eq!(v["r2Paths"], serde_json::json!([["a"], ["b"]]));
    }

    #[test]
    fn literal_infinity_and_neg_infinity_never_coerce_to_null() {
        // Repro from 7315db7c (Bug 4): `literal(Infinity)` / `literal(-Infinity)` must emit
        // `v !== Infinity` / `v !== -Infinity` (NEVER `v !== null` via JSON.stringify(Infinity)!),
        // and `literal(NaN)` must bail cleanly instead of becoming `v !== null`.
        let src = r#"
function _std(o) { return { ...o, "~standard": { version: 1, vendor: "valibot", validate(v) { return o["~run"]({ value: v }); } } }; }
function number(m) { return _std({ kind: "schema", type: "number", async: false, message: m, "~run"(d) { return d; } }); }
function finite(m) { return { kind: "validation", type: "finite", async: false, message: m, "~run"(d) { return d; } }; }
function literal(v, m) { return _std({ kind: "schema", type: "literal", async: false, literal: v, message: m, "~run"(d) { return d; } }); }
function union(opts) { return _std({ kind: "schema", type: "union", async: false, options: opts, "~run"(d) { return d; } }); }
function pipe(s, ...acts) { return _std({ ...s, pipe: [s, ...acts] }); }
function safeParse(schema, input) {
  const dataset = schema["~run"]({ value: input }, {});
  return { typed: dataset.typed, success: !dataset.issues, output: dataset.value, issues: dataset.issues };
}

const StaticInf = union([pipe(number(), finite()), literal(Infinity), literal(-Infinity)]);
// Dynamic helper forces QuickJS inspection path too:
const makeInf = () => Infinity;
const QjsInf = union([pipe(number(), finite()), literal(makeInf())]);
export function runStatic(v) { return safeParse(StaticInf, v); }
export function runQjs(v) { return safeParse(QjsInf, v); }
"#;
        let res = run_adapter(src);
        assert!(res.compiled_sites >= 2, "both StaticInf and QjsInf should compile");
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(
            transformed.contains("v!==Infinity") && transformed.contains("v!==-Infinity"),
            "compiled literal(Infinity)/literal(-Infinity) must compare against Infinity/-Infinity:\n{transformed}"
        );
        assert!(
            !transformed.contains("v!==null"),
            "literal(Infinity) must NEVER serialize as v!==null:\n{transformed}"
        );

        let rt = rquickjs::Runtime::new().unwrap();
        let qctx = rquickjs::Context::full(&rt).unwrap();
        let out_json: String = qctx.with(|ctx| {
            let runnable = transformed
                .replace("export function runStatic", "function runStatic")
                .replace("export function runQjs", "function runQjs");
            ctx.eval::<String, _>(format!(
                r#"(() => {{
                    {runnable}
                    return JSON.stringify({{
                      sInf: runStatic(Infinity).success,
                      sNegInf: runStatic(-Infinity).success,
                      sNum: runStatic(42).success,
                      sNull: runStatic(null).success,
                      sNaN: runStatic(NaN).success,
                      qInf: runQjs(Infinity).success,
                      qNegInf: runQjs(-Infinity).success,
                      qNull: runQjs(null).success,
                    }});
                }})()"#
            ))
            .expect("compiled Infinity validators should evaluate cleanly")
        });
        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["sInf"], true);
        assert_eq!(v["sNegInf"], true);
        assert_eq!(v["sNum"], true);
        assert_eq!(v["sNull"], false);
        assert_eq!(v["sNaN"], false);
        assert_eq!(v["qInf"], true);
        assert_eq!(v["qNegInf"], false);
        assert_eq!(v["qNull"], false);
    }

    #[test]
    fn zod_v4_direct_factory_coerced_helpers_preserve_coerce_and_reject_unknown_keys() {
        // Tree-shaken Vite/Rollup/Rolldown/Bun Zod v4 bundle shape:
        // direct factories delegating to `_coercedNumber`, `_coercedString`, `_coercedBoolean`,
        // `_coercedDate` (including minified `coerce:!0`), inline `{ coerce: true, ...p }`
        // delegation, and direct `new ZodBoolean({ type: "boolean", coerce: !0 })`.
        let src = r#"
function $constructor(name, init) { return function(def) { this._zod = { def }; }; }
function normalizeParams(p) { return p || {}; }
function snapshotChecks(d) { return d; }
const ZodNumber = /* @__PURE__ */ $constructor("ZodNumber", () => {});
const ZodString = /* @__PURE__ */ $constructor("ZodString", () => {});
const ZodBoolean = /* @__PURE__ */ $constructor("ZodBoolean", () => {});
const ZodDate = /* @__PURE__ */ $constructor("ZodDate", () => {});
const ZodObject = /* @__PURE__ */ $constructor("ZodObject", () => {});
function _number(Cls, p) { return new Cls(snapshotChecks({ type: "number", checks: [], ...normalizeParams(p) })); }
function _coercedNumber(Cls, p) { return new Cls(snapshotChecks({ type: "number", coerce: !0, checks: [], ...normalizeParams(p) })); }
function _coercedString(Cls, p) { return new Cls(snapshotChecks({ type: "string", coerce: true, ...normalizeParams(p) })); }
function _coercedBoolean(Cls, p) { return new Cls({ type: "boolean", coerce: !0, ...normalizeParams(p) }); }
function _coercedDate(Cls, p) { return new Cls({ type: "date", coerce: true, ...normalizeParams(p) }); }
function _mysteryString(Cls, p) { return new Cls({ type: "string", customFormat: "secret", ...normalizeParams(p) }); }
function _dynCoerceNumber(Cls, p, flag) { return new Cls({ type: "number", coerce: flag, ...normalizeParams(p) }); }
function coercedNumber(p) { return _coercedNumber(ZodNumber, p); }
function inlineCoercedNumber(p) { return _number(ZodNumber, { coerce: true, ...p }); }
function coercedString(p) { return _coercedString(ZodString, p); }
function coercedBoolean(p) { return _coercedBoolean(ZodBoolean, p); }
function directCoercedBoolean(p) { return new ZodBoolean({ type: "boolean", coerce: !0, ...p }); }
function coercedDate(p) { return _coercedDate(ZodDate, p); }
function mysteryString(p) { return _mysteryString(ZodString, p); }
function dynCoerceNumber(p) { return _dynCoerceNumber(ZodNumber, p, globalThis.__f); }
function object(shape) { return new ZodObject({ type: "object", shape }); }

const QuerySchema = object({
  limit: coercedNumber().int().positive().max(200).default(50),
  page: inlineCoercedNumber().int().min(1).default(1),
  tag: coercedString(),
  flag: coercedBoolean(),
  flag2: directCoercedBoolean(),
  since: coercedDate(),
});
const MysterySchema = mysteryString();
const DynCoerceSchema = dynCoerceNumber();

export function runQuery(x) { return QuerySchema.safeParse(x); }
export function runMystery(x) { return MysterySchema.safeParse(x); }
export function runDyn(x) { return DynCoerceSchema.safeParse(x); }
"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        let empty_ns = FxHashSet::default();
        let env = crate::static_zod::StaticZodEnv::detect(&parsed.program, src, &empty_ns, None);
        assert_eq!(
            env.direct_factories.get("coercedNumber").copied(),
            Some("coerced_number")
        );
        assert_eq!(
            env.direct_factories.get("inlineCoercedNumber").copied(),
            Some("coerced_number")
        );
        assert_eq!(
            env.direct_factories.get("coercedString").copied(),
            Some("coerced_string")
        );
        assert_eq!(
            env.direct_factories.get("coercedBoolean").copied(),
            Some("coerced_boolean")
        );
        assert_eq!(
            env.direct_factories.get("directCoercedBoolean").copied(),
            Some("coerced_boolean")
        );
        assert_eq!(
            env.direct_factories.get("coercedDate").copied(),
            Some("coerced_date")
        );
        // Unknown core helper keys & non-static `coerce` MUST bail out (never alias to plain factories!).
        assert!(!env.direct_factories.contains_key("mysteryString"));
        assert!(!env.direct_factories.contains_key("dynCoerceNumber"));

        let res = run_adapter(src);
        assert!(res.compiled_sites >= 1, "QuerySchema must compile");
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(transformed.contains("MysterySchema.safeParse(x)"));
        assert!(transformed.contains("DynCoerceSchema.safeParse(x)"));

        let rt = rquickjs::Runtime::new().unwrap();
        let qctx = rquickjs::Context::full(&rt).unwrap();
        let out_json: String = qctx.with(|ctx| {
            let runnable = transformed
                .replace("export function runQuery", "function runQuery")
                .replace("export function runMystery", "function runMystery")
                .replace("export function runDyn", "function runDyn");
            ctx.eval::<String, _>(format!(
                r#"(() => {{
                    {runnable}
                    const ok = runQuery({{ limit: "20", page: "3", tag: 123, flag: 1, flag2: 0, since: "2026-01-02T00:00:00.000Z" }});
                    const def = runQuery({{ tag: "hi", flag: "", flag2: "x", since: 0 }});
                    const bad = runQuery({{ limit: "201", tag: "hi", flag: true, flag2: false, since: 0 }});
                    const badNan = runQuery({{ limit: "abc", tag: "hi", flag: true, flag2: false, since: 0 }});
                    return JSON.stringify({{
                      okSuccess: ok.success,
                      okLimit: ok.data && ok.data.limit,
                      okPage: ok.data && ok.data.page,
                      okTag: ok.data && ok.data.tag,
                      okFlag: ok.data && ok.data.flag,
                      okFlag2: ok.data && ok.data.flag2,
                      okSinceMs: ok.data && ok.data.since instanceof Date ? ok.data.since.getTime() : -1,
                      defSuccess: def.success,
                      defLimit: def.data && def.data.limit,
                      defPage: def.data && def.data.page,
                      badSuccess: bad.success,
                      badNanSuccess: badNan.success,
                    }});
                }})()"#
            ))
            .expect("compiled coerced QuerySchema should evaluate cleanly")
        });
        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["okSuccess"], true);
        assert_eq!(v["okLimit"], 20);
        assert_eq!(v["okPage"], 3);
        assert_eq!(v["okTag"], "123");
        assert_eq!(v["okFlag"], true);
        assert_eq!(v["okFlag2"], false);
        assert_eq!(v["okSinceMs"], 1767312000000_i64);
        assert_eq!(v["defSuccess"], true);
        assert_eq!(v["defLimit"], 50);
        assert_eq!(v["defPage"], 1);
        assert_eq!(v["badSuccess"], false);
        assert_eq!(v["badNanSuccess"], false);
    }

    #[test]
    fn hono_openapi_route_handler_and_minified_spec_gen_preserve_param_schema_introspection() {
        // P2 regression: when `openAPIRouteHandler(app)` (unminified) OR a minified OpenAPI 3.1.0
        // spec generator is active, `hono-openapi`'s `validator("param", ParamSchema)` MUST NOT
        // replace `ParamSchema` with an AOT validator lacking Zod/JSON-Schema constraints
        // (`minLength`, `maxLength`, `pattern`), while non-OpenAPI schemas in the same bundle
        // STILL compile AOT!
        let src_unminified = r#"
function $constructor(name, init) { return function(def) { this._zod = { def }; }; }
const ZodString = /* @__PURE__ */ $constructor("ZodString", () => {});
const ZodObject = /* @__PURE__ */ $constructor("ZodObject", () => {});
function string() {
  const s = new ZodString({ type: "string", checks: [] });
  s.min = (n) => { s._min = n; return s; };
  s.max = (n) => { s._max = n; return s; };
  s.regex = (re) => { s._pattern = re.source; return s; };
  return s;
}
function object(shape) { return new ZodObject({ type: "object", shape }); }
function honoValidator(target, fn) {
  return async (c, next) => {
    const res = await fn({}, c);
    if (res instanceof Response) return res;
    c.req.addValidatedData(target, res);
    await next();
  };
}
function sValidator(target, schema, hook) {
  return honoValidator(target, async (value) => schema["~standard"].validate(value));
}
const uniqueSymbol = Symbol("hono-openapi");
function validator(target, schema, hook) {
  const mw = sValidator(target, schema, hook);
  mw[uniqueSymbol] = { target, schema };
  return mw;
}
function openAPIRouteHandler(app) {
  return (c) => c.json({ openapi: "3.1.0", paths: app.routes });
}
const ParamSchema = object({ id: string().min(1).max(64).regex(/^[a-z0-9-]+$/) });
const InternalSchema = object({ token: string().min(1) });
export const mwParam = validator("param", ParamSchema);
export const mwInline = validator("param", object({ slug: string().min(2).max(32) }));
export const specHandler = openAPIRouteHandler({ routes: [] });
export function checkInternal(x) { return InternalSchema.safeParse(x); }
"#;
        let res = run_adapter(src_unminified);
        let transformed = alloyc_mir::apply_text_edits(src_unminified, &res.edits);
        assert!(
            transformed.contains("const ParamSchema = object({ id: string().min(1).max(64).regex(/^[a-z0-9-]+$/) });"),
            "ParamSchema passed to hono-openapi validator() must remain native Zod object when openAPIRouteHandler() is active:\n{transformed}"
        );
        assert!(
            transformed.contains("validator(\"param\", object({ slug: string().min(2).max(32) }))"),
            "inline schema passed to hono-openapi validator() must remain native Zod object when openAPIRouteHandler() is active:\n{transformed}"
        );
        assert!(
            !res.erased_packages.contains("zod"),
            "zod must NOT be erased when OpenAPI-introspected ParamSchema is retained"
        );
        assert_eq!(
            res.compiled_sites, 1,
            "InternalSchema.safeParse() in the same bundle should still compile AOT (compiled_sites={})",
            res.compiled_sites
        );

        // Minified bundle (1-2 char names, zero sourcemaps, 1-hop inlined `validator` attaching `mw[sym] = ...`):
        let src_minified = r#"
function $c(n,i){return function(d){this._zod={def:d}}}
const Zs=$c("ZodString",()=>{}),Zo=$c("ZodObject",()=>{});
function st(){const s=new Zs({type:"string",checks:[]});s.min=()=>s;s.max=()=>s;s.regex=()=>s;return s}
function ob(sh){return new Zo({type:"object",shape:sh})}
function hv(t,f){return async(c,n)=>{const r=await f({},c);if(r instanceof Response)return r;c.req.addValidatedData(t,r);await n()}}
const sy=Symbol("o");
function oaVal(t,sc){const m=hv(t,async v=>sc["~standard"].validate(v));m[sy]={target:t,schema:sc};return m}
function gen(a){return{openapi:"3.1.0",paths:{},components:{},routes:a.routes}}
const Ps=ob({id:st().min(1).max(64).regex(/^[a-z]+$/)});
const In=ob({ok:st().min(1)});
export const r1=oaVal("param",Ps),r2=gen({routes:[]}),fn=x=>In.safeParse(x);
"#;
        let res_min = run_adapter(src_minified);
        let transformed_min = alloyc_mir::apply_text_edits(src_minified, &res_min.edits);
        assert!(
            transformed_min.contains("const Ps=ob({id:st().min(1).max(64).regex(/^[a-z]+$/)});"),
            "minified 1-hop hono-openapi validator param schema must stay native when OpenAPI 3.1.0 spec generator is active:\n{transformed_min}"
        );
        assert!(
            !res_min.erased_packages.contains("zod"),
            "zod must NOT be erased on minified OpenAPI bundle"
        );
        assert_eq!(
            res_min.compiled_sites, 1,
            "non-OpenAPI schema `In.safeParse(x)` should still compile AOT on minified OpenAPI bundle"
        );
    }

    #[test]
    fn inline_trpc_input_schemas_compile_aot_with_zod4_invalid_type_issues_and_erase_zod() {
        let src = r#"
function $constructor(name, init) {
  function Cls(def) { this._zod = { def }; }
  Cls.prototype.nullish = function() {
    return new ZodOptional({ type: "optional", innerType: new ZodNullable({ type: "nullable", innerType: this }) });
  };
  return Cls;
}
const ZodString = /* @__PURE__ */ $constructor("ZodString", () => {});
const ZodObject = /* @__PURE__ */ $constructor("ZodObject", () => {});
const ZodNullable = /* @__PURE__ */ $constructor("ZodNullable", () => {});
const ZodOptional = /* @__PURE__ */ $constructor("ZodOptional", () => {});
function string() { return new ZodString({ type: "string", checks: [] }); }
function object(shape) { return new ZodObject({ type: "object", shape }); }
const proc = { input(s) { return { s, query(fn) { return { s, fn }; }, mutation(fn) { return { s, fn }; } }; } };
export const hello = proc.input(string().nullish()).query(({ input }) => input);
export const createPost = proc.input(object({ title: string() })).mutation(({ input }) => input);
"#;
        let res = run_adapter(src);
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert_eq!(
            res.compiled_sites, 2,
            "both inline .input(...) Zod v4 schemas must compile AOT:\n{transformed}"
        );
        assert!(
            res.erased_packages.contains("zod"),
            "zod must be marked for erasure when all inline .input(...) schemas compile AOT"
        );
        assert!(
            transformed.contains("Invalid input: expected ") && transformed.contains("received "),
            "compiled Zod schema must emit Zod v4 invalid_type message format:\n{transformed}"
        );
    }

    #[test]
    fn superrefine_quoted_keys_union_refinement_zod_error_prettify_and_dag_dedup() {
        let src = r#"
import { z, ZodError, prettifyError } from "zod";
const LIST_MEDIA = "application/vnd.docker.distribution.manifest.list.v2+json";
const Platform = z.object({
  architecture: z.string(),
  "os.version": z.string().optional(),
});
const Descriptor = z.object({
  mediaType: z.string(),
  digest: z.string(),
  size: z.int(),
});
const IndexDesc = Descriptor.extend({ platform: Platform.optional() });
const Manifest = z.object({
  schemaVersion: z.literal(2),
  config: Descriptor,
  layers: z.array(Descriptor),
  subject: Descriptor.optional(),
}).or(
  z.object({
    schemaVersion: z.literal(2),
    mediaType: z.string(),
    manifests: z.array(IndexDesc),
  }).superRefine((m, ctx) => {
    if (m.mediaType !== LIST_MEDIA) return;
    m.manifests.forEach((d, idx) => {
      if (d.platform !== undefined) return;
      ctx.addIssue({
        code: "custom",
        path: ["manifests", idx, "platform"],
        message: "platform is required for docker manifest lists",
      });
    });
  })
);
const RegItem = z.object({ registry: z.url() }).and(
  z.object({ user: z.string() }).or(z.object({ user: z.undefined().optional() }))
);
export function checkManifest(v) { return Manifest.safeParse(v); }
export function parseRegs(v) {
  try {
    return RegItem.array().parse(v);
  } catch (e) {
    if (e instanceof ZodError) return "zod:" + prettifyError(e);
    return "other";
  }
}
"#;
        let res = run_adapter(src);
        let transformed = alloyc_mir::apply_text_edits(src, &res.edits);
        assert!(
            res.compiled_sites >= 2,
            "Manifest + RegItem.array() must compile AOT:\n{transformed}"
        );
        assert!(
            res.erased_packages.contains("zod"),
            "zod must be eligible for full erasure"
        );
        assert!(
            transformed.contains("__ak_ZodError") && transformed.contains("__ak_zpretty"),
            "ZodError instanceof and prettifyError must lower to lightweight helpers:\n{transformed}"
        );
        // Dead pure helper schemas (`Platform`, `Descriptor`, `IndexDesc`, `RegItem`) must be pruned to `void 0`.
        assert!(
            transformed.contains("const Platform = void 0;")
                && transformed.contains("const Descriptor = void 0;")
                && transformed.contains("const IndexDesc = void 0;")
                && transformed.contains("const RegItem = void 0;"),
            "dead pure helper schemas must be pruned to void 0:\n{transformed}"
        );
        // Bottom-up DAG hash-consing: identical `z.string()` validator body emitted only once inside Manifest
        // (total 3 across bundle: 1 `z.url()` + 1 plain `z.string()` in RegItem + 1 shared `z.string()` across all 8 Manifest fields).
        let str_fn_count = transformed
            .matches("\"invalid_type\",\"string\",v)")
            .count();
        assert_eq!(
            str_fn_count, 3,
            "DAG hash-consing must deduplicate identical string validators across Manifest & RegItem (got {str_fn_count}):\n{transformed}"
        );

        let rt = rquickjs::Runtime::new().unwrap();
        let qctx = rquickjs::Context::full(&rt).unwrap();
        let runnable = transformed
            .lines()
            .filter(|l| !l.trim_start().starts_with("import "))
            .collect::<Vec<_>>()
            .join("\n")
            .replace("export function checkManifest", "function checkManifest")
            .replace("export function parseRegs", "function parseRegs");
        let out_json: String = qctx.with(|ctx| {
            ctx.eval::<String, _>(format!(
                r#"(() => {{
                    if (typeof URL === "undefined") {{
                      globalThis.URL = function URL(s) {{ if (!/^https?:\/\//.test(s)) throw new TypeError("Invalid URL"); }};
                    }}
                    {runnable}
                    const badList = checkManifest({{
                      schemaVersion: 2,
                      mediaType: "application/vnd.docker.distribution.manifest.list.v2+json",
                      manifests: [{{ mediaType: "m", digest: "sha256:1", size: 10 }}]
                    }});
                    const okList = checkManifest({{
                      schemaVersion: 2,
                      mediaType: "application/vnd.docker.distribution.manifest.list.v2+json",
                      manifests: [{{ mediaType: "m", digest: "sha256:1", size: 10, platform: {{ architecture: "amd64", "os.version": "1.0" }} }}]
                    }});
                    const okReg = parseRegs([{{ registry: "https://reg.example.com", user: "alice" }}]);
                    const badReg = parseRegs([{{ registry: "not-a-url" }}]);
                    return JSON.stringify({{
                      badListSuccess: badList.success,
                      badListIssue0: badList.error && badList.error.issues[0],
                      badListIsZodErr: badList.error instanceof __ak_ZodError,
                      badListIsErr: badList.error instanceof Error,
                      okListSuccess: okList.success,
                      okOsVer: okList.data && okList.data.manifests[0].platform["os.version"],
                      okRegLen: Array.isArray(okReg) ? okReg.length : -1,
                      badRegStr: badReg,
                    }});
                }})()"#
            ))
            .unwrap()
        });
        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["badListSuccess"], false);
        assert_eq!(
            v["badListIssue0"]["message"],
            "platform is required for docker manifest lists"
        );
        assert_eq!(
            v["badListIssue0"]["path"],
            serde_json::json!(["manifests", 0, "platform"])
        );
        assert_eq!(v["badListIsZodErr"], true);
        assert_eq!(v["badListIsErr"], true);
        assert_eq!(v["okListSuccess"], true);
        assert_eq!(v["okOsVer"], "1.0");
        assert_eq!(v["okRegLen"], 1);
        let bad_reg_str = v["badRegStr"].as_str().unwrap();
        assert!(
            bad_reg_str.starts_with("zod:\u{2716} ") && bad_reg_str.contains("\u{2192} at [0].registry"),
            "prettifyError must match Zod v4 formatting: {bad_reg_str:?}"
        );
    }

    #[test]
    fn zod_v4_compat_stub_preserves_v4_detection_and_invalid_input_union_message() {
        let code = r#"
const $constructor = (n, i) => { function C(d) { this._zod = { def: d }; } return C; };
const ZodString = /* @__PURE__ */ $constructor("ZodString", () => {});
const ZodNumber = /* @__PURE__ */ $constructor("ZodNumber", () => {});
const ZodUnion = /* @__PURE__ */ $constructor("ZodUnion", () => {});
var ZodFirstPartyTypeKind;
(function(ZodFirstPartyTypeKind2) {})(ZodFirstPartyTypeKind || (ZodFirstPartyTypeKind = {}));
function string(p) { return new ZodString({ type: "string", ...p }); }
function number(p) { return new ZodNumber({ type: "number", ...p }); }
function union(options, p) { return new ZodUnion({ type: "union", options, ...p }); }
const s = union([string(), number()]);
export function check(x) {
  const r = s.safeParse(x);
  return r.success ? r.data : r.error.issues[0].message;
}
"#;
        let res = run_adapter(code);
        let out = alloyc_mir::apply_text_edits(code, &res.edits);
        assert!(
            out.contains("\"Invalid input\""),
            "Zod v4 union with empty ZodFirstPartyTypeKind compat stub must emit 'Invalid input', got:\n{out}"
        );
        assert!(
            !out.contains("\"Invalid union\""),
            "Zod v4 union must not fall back to Zod v3 'Invalid union', got:\n{out}"
        );
    }
}
