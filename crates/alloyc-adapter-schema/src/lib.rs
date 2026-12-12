pub mod codegen;
pub mod ir;
mod static_zod;

use crate::codegen::{emit_alloykit_compiled_parser, emit_valibot_parser, emit_zod_parser};
use crate::ir::SchemaIr;
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter, Diagnostic};
use alloyc_mir::{ScopeStack, TextEdit};
use oxc_ast::ast::{BindingPattern, CallExpression, Expression, Program, Statement};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rquickjs::{Context, Runtime};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use thiserror::Error;

/// Typed errors emitted while sandboxing and decoding schema definitions inside QuickJS.
#[derive(Debug, Error)]
pub enum SchemaEvalError {
    #[error("quickjs runtime init failed: {0}")]
    RuntimeInit(#[source] rquickjs::Error),
    #[error("quickjs context init failed: {0}")]
    ContextInit(#[source] rquickjs::Error),
    #[error("quickjs inspector bootstrap failed: {0}")]
    Bootstrap(#[source] rquickjs::Error),
    #[error("quickjs eval failed: {0}")]
    Eval(#[source] rquickjs::Error),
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
    if (def.coerce) { setReason("coerce"); return null; }
    let min = null, max = null, email = false, url = false, uuid = false, trim = false, to_lower = false, to_upper = false, regex = null;
    const checks = def.checks || [];
    for (const c of checks) {
      const cd = (c && c._zod && c._zod.def) || c;
      if (!cd) continue;
      if (cd.check === "min_length" || cd.kind === "min") min = cd.minimum ?? cd.value ?? min;
      else if (cd.check === "max_length" || cd.kind === "max") max = cd.maximum ?? cd.value ?? max;
      else if (cd.check === "string_format") {
        if (cd.format === "email") email = true;
        else if (cd.format === "url") url = true;
        else if (cd.format === "uuid") uuid = true;
        else if (cd.format === "regex" && cd.pattern instanceof RegExp && !cd.pattern.flags) regex = cd.pattern.source;
        else { setReason("string_format"); return null; }
      } else if (cd.kind === "email") email = true;
      else if (cd.kind === "url") url = true;
      else if (cd.kind === "uuid") uuid = true;
      else if (cd.kind === "regex" && cd.regex instanceof RegExp && !cd.regex.flags) regex = cd.regex.source;
      else if (cd.kind === "trim") trim = true;
      else if (cd.kind === "toLowerCase") to_lower = true;
      else if (cd.kind === "toUpperCase") to_upper = true;
      else if (cd.check === "custom" || cd.check === "super_refine") { setReason("refine"); return null; }
      else { setReason("string_check"); return null; }
    }
    return { kind: "string", min, max, email, url, uuid, trim, to_lower, to_upper, regex };
  }
  if (t === "number" || t === "ZodNumber" || t === "int") {
    if (def.coerce) { setReason("coerce"); return null; }
    let isInt = false;
    let min = null, max = null;
    const clampMin = (v) => { min = min === null ? v : Math.max(min, v); };
    const clampMax = (v) => { max = max === null ? v : Math.min(max, v); };
    const applyNumFmt = (fmt) => {
      if (fmt === "safeint") { isInt = true; clampMin(-9007199254740991); clampMax(9007199254740991); return true; }
      if (fmt === "int32") { isInt = true; clampMin(-2147483648); clampMax(2147483647); return true; }
      if (fmt === "uint32") { isInt = true; clampMin(0); clampMax(4294967295); return true; }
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
      else if (cd.check === "greater_than" && cd.inclusive !== false) clampMin(cd.value);
      else if (cd.check === "less_than" && cd.inclusive !== false) clampMax(cd.value);
      else if (cd.kind === "min" && cd.inclusive !== false) clampMin(cd.value);
      else if (cd.kind === "max" && cd.inclusive !== false) clampMax(cd.value);
      else if (cd.check === "custom" || cd.check === "super_refine") { setReason("refine"); return null; }
      else { setReason("number_check"); return null; }
    }
    return { kind: "number", int: isInt, min, max };
  }
  if (t === "boolean" || t === "ZodBoolean") {
    if (def.coerce || __ak_has_checks(def)) { setReason(__ak_has_checks(def) ? "refine" : "coerce"); return null; }
    return { kind: "boolean" };
  }
  if (t === "null" || t === "ZodNull") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    return { kind: "null" };
  }
  if (t === "enum" || t === "ZodEnum") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const vals = Array.isArray(def.values) ? def.values : (def.entries ? Object.values(def.entries) : null);
    if (!vals || !vals.every(v => typeof v === "string")) { setReason("enum"); return null; }
    return { kind: "enum", values: vals };
  }
  if (t === "literal" || t === "ZodLiteral") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const val = "value" in def ? def.value : (Array.isArray(def.values) && def.values.length === 1 ? def.values[0] : undefined);
    if (typeof val === "string" || typeof val === "number" || typeof val === "boolean" || val === null) {
      return { kind: "literal", value: val };
    }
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
  if (t === "readonly" || t === "ZodReadonly") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    return inner ? { kind: "readonly", inner } : null;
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
  if (t === "catch" || t === "ZodCatch") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const inner = __ak_inspect_zod(def.innerType, seen, ctx);
    if (!inner) return null;
    if (typeof def.catchValue !== "function") { setReason("catch"); return null; }
    const extracted = __ak_extract_static_const(def.catchValue);
    if (!extracted.ok) { setReason(extracted.reason); return null; }
    return { kind: "catch", inner, fallback_value: extracted.value };
  }
  if (t === "pipe") {
    if (__ak_has_checks(def) || def.reverseTransform) { setReason(def.reverseTransform ? "codec" : "refine"); return null; }
    const outDef = def.out && ((def.out._zod && def.out._zod.def) || def.out._def || def.out.def);
    if (outDef && outDef.type === "transform" && !__ak_has_checks(outDef) && __ak_is_identity_fn(outDef.transform)) {
      return __ak_inspect_zod(def.in, seen, ctx);
    }
    setReason(outDef && outDef.type === "transform" ? "transform" : "pipe");
    return null;
  }
  if (t === "ZodEffects") {
    if (def.effect && def.effect.type === "transform" && __ak_is_identity_fn(def.effect.transform)) {
      return __ak_inspect_zod(def.schema, seen, ctx);
    }
    setReason(def.effect && def.effect.type === "refinement" ? "refine" : "transform");
    return null;
  }
  if (t === "array" || t === "ZodArray") {
    if (__ak_has_checks(def) || def.minLength || def.maxLength || def.exactLength) { setReason("array_check"); return null; }
    const el = __ak_inspect_zod(def.element || def.type, seen, ctx);
    return el ? { kind: "array", element: el } : null;
  }
  if (t === "tuple" || t === "ZodTuple") {
    if (__ak_has_checks(def) || def.rest) { setReason(__ak_has_checks(def) ? "refine" : "tuple_rest"); return null; }
    const items = [];
    for (const it of (def.items || [])) {
      const sub = __ak_inspect_zod(it, seen, ctx);
      if (!sub) return null;
      items.push(sub);
    }
    return { kind: "tuple", items };
  }
  if (t === "object" || t === "ZodObject") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    const shape = typeof def.shape === "function" ? def.shape() : def.shape;
    if (!shape || typeof shape !== "object") { setReason("object"); return null; }
    const catchallDef = def.catchall && ((def.catchall._zod && def.catchall._zod.def) || def.catchall._def);
    const strict = def.unknownKeys === "strict" || (catchallDef && (catchallDef.type === "never" || catchallDef.typeName === "ZodNever"));
    if (def.unknownKeys === "passthrough" || (catchallDef && !strict)) { setReason("object_mode"); return null; }
    const fields = [];
    for (const k of Object.keys(shape)) {
      const sub = __ak_inspect_zod(shape[k], seen, ctx);
      if (!sub) return null;
      fields.push({ key: k, schema: sub });
    }
    return { kind: "object", fields, strict: !!strict };
  }
  if (t === "record" || t === "ZodRecord") {
    if (__ak_has_checks(def) || def.mode === "loose" || def.partial) {
      setReason(__ak_has_checks(def) ? "refine" : "record_mode");
      return null;
    }
    const kIr = def.keyType ? __ak_inspect_zod(def.keyType, seen, ctx) : { kind: "string" };
    if (!kIr || kIr.kind !== "string" || kIr.min != null || kIr.max != null || kIr.email || kIr.url || kIr.uuid || kIr.regex) {
      setReason("record_key");
      return null;
    }
    const vIr = __ak_inspect_zod(def.valueType, seen, ctx);
    return vIr ? { kind: "record", value: vIr } : null;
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
    return opts.length ? { kind: "union", options: opts } : null;
  }
  if (t === "any" || t === "unknown" || t === "ZodAny" || t === "ZodUnknown") {
    if (__ak_has_checks(def)) { setReason("refine"); return null; }
    return { kind: "any" };
  }
  setReason(String(t || "unsupported"));
  return null;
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
    if (s.pipe[0] && Object.prototype.hasOwnProperty.call(s.pipe[0], "fallback")) {
      setReason("fallback_pipe");
      return null;
    }
    const base = __ak_inspect_valibot(s.pipe[0], seen, ctx, false);
    if (!base) return null;
    if (base.kind === "string") {
      // R10-10b: Reject Valibot pipe if a transform (trim/to_lower/to_upper) appears AFTER any check!
      let seenCheck = false;
      for (let i = 1; i < s.pipe.length; i++) {
        const act = s.pipe[i];
        if (!act || typeof act !== "object") { setReason("pipe"); return null; }
        if (act.type === "min_length") { base.min = act.requirement; seenCheck = true; }
        else if (act.type === "max_length") { base.max = act.requirement; seenCheck = true; }
        else if (act.type === "non_empty") { base.min = base.min == null ? 1 : Math.max(base.min, 1); seenCheck = true; }
        else if (act.type === "email") { base.email = true; seenCheck = true; }
        else if (act.type === "url") { base.url = true; seenCheck = true; }
        else if (act.type === "uuid") { base.uuid = true; seenCheck = true; }
        else if (act.type === "trim") { if (seenCheck) { setReason("pipe_order"); return null; } base.trim = true; }
        else if (act.type === "to_lower_case") { if (seenCheck) { setReason("pipe_order"); return null; } base.to_lower = true; }
        else if (act.type === "to_upper_case") { if (seenCheck) { setReason("pipe_order"); return null; } base.to_upper = true; }
        else if (act.type === "regex" && act.requirement instanceof RegExp && !act.requirement.flags) { base.regex = act.requirement.source; seenCheck = true; }
        else { setReason(String(act.type || "pipe")); return null; }
      }
      return base;
    }
    if (base.kind === "number") {
      for (let i = 1; i < s.pipe.length; i++) {
        const act = s.pipe[i];
        if (!act || typeof act !== "object") { setReason("pipe"); return null; }
        if (act.type === "integer") base.int = true;
        else if (act.type === "finite") { /* already enforced by Number.isFinite */ }
        else if (act.type === "min_value") base.min = base.min == null ? act.requirement : Math.max(base.min, act.requirement);
        else if (act.type === "max_value") base.max = base.max == null ? act.requirement : Math.min(base.max, act.requirement);
        else { setReason(String(act.type || "pipe")); return null; }
      }
      return base;
    }
    setReason("pipe");
    return null;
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
      const body = __ak_inspect_valibot(target, seen, ctx);
      seen.delete(s);
      if (!body) { setReason("lazy"); return null; }
      return entry.used ? { kind: "rec", id, body } : body;
    }
    case "string": return { kind: "string" };
    case "number": return { kind: "number" };
    case "boolean": return { kind: "boolean" };
    case "null": return { kind: "null" };
    case "any":
    case "unknown": return { kind: "any" };
    case "literal":
      if (typeof s.literal === "string" || typeof s.literal === "number" || typeof s.literal === "boolean" || s.literal === null) {
        return { kind: "literal", value: s.literal };
      }
      setReason("literal");
      return null;
    case "picklist":
      if (Array.isArray(s.options) && s.options.every(v => typeof v === "string")) {
        return { kind: "enum", values: s.options };
      }
      setReason("picklist");
      return null;
    case "optional":
    case "exact_optional": {
      const inner = __ak_inspect_valibot(s.wrapped, seen, ctx);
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
      if (s.default !== undefined) { setReason("nullable_default"); return null; }
      const inner = __ak_inspect_valibot(s.wrapped, seen, ctx);
      return inner ? { kind: "nullable", inner } : null;
    }
    case "array": {
      const el = __ak_inspect_valibot(s.item, seen, ctx);
      return el ? { kind: "array", element: el } : null;
    }
    case "tuple": {
      const items = [];
      for (const it of (s.items || [])) {
        const sub = __ak_inspect_valibot(it, seen, ctx);
        if (!sub) return null;
        items.push(sub);
      }
      return { kind: "tuple", items };
    }
    case "object":
    case "strict_object": {
      if (!s.entries || typeof s.entries !== "object") { setReason("object"); return null; }
      const fields = [];
      for (const k of Object.keys(s.entries)) {
        const sub = __ak_inspect_valibot(s.entries[k], seen, ctx);
        if (!sub) return null;
        fields.push({ key: k, schema: sub });
      }
      return { kind: "object", fields, strict: s.type === "strict_object" };
    }
    case "record": {
      const kIr = s.key ? __ak_inspect_valibot(s.key, seen, ctx) : { kind: "string" };
      if (!kIr || kIr.kind !== "string" || kIr.min != null || kIr.max != null || kIr.email || kIr.url || kIr.uuid || kIr.regex) {
        setReason("record_key");
        return null;
      }
      const vIr = __ak_inspect_valibot(s.value, seen, ctx);
      return vIr ? { kind: "record", value: vIr } : null;
    }
    case "union": {
      const opts = [];
      for (const o of (s.options || [])) {
        const sub = __ak_inspect_valibot(o, seen, ctx);
        if (!sub) return null;
        opts.push(sub);
      }
      return opts.length ? { kind: "union", options: opts } : null;
    }
    default:
      setReason(String(s.type || "unsupported"));
      return null;
  }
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
    const v = __ak_inspect_valibot(s, new Map(), ctx);
    if (v) return { vendor: "valibot", ir: v };
    return { vendor: "valibot", fallback: ctx.reason || "unsupported" };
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompileSiteKind {
    InlineValidator,
    ZodCompile,
    AlloykitCompile,
}

struct InlineTarget {
    tmp: String,
    start: usize,
    end: usize,
    kind: CompileSiteKind,
}

struct CompileSite {
    call_start: usize,
    call_end: usize,
    arg_start: usize,
    arg_end: usize,
    refs: Vec<String>,
    kind: CompileSiteKind,
}

impl BundleAdapter for SchemaAdapter {
    fn name(&self) -> &'static str {
        "schema"
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        if !(ctx.source.contains(".safeParse(")
            || ctx.source.contains(".parse(")
            || ctx.source.contains(".safeParseAsync(")
            || ctx.source.contains(".parseAsync(")
            || ctx.source.contains(".compile(")
            || ctx.source.contains("addValidatedData")
            || ctx.source.contains("~run")
            || ctx.source.contains("~standard")
            || ctx.source.contains("zValidator")
            || ctx.source.contains("sValidator")
            || ctx.source.contains("vValidator"))
        {
            return AdapterResult::default();
        }

        // 1. Collect all top-level const/let/var declarations with initializers (plus provenance pkg)
        let mut decl_inits: FxHashMap<String, (usize, usize, usize)> = FxHashMap::default();
        let mut valibot_call_fns: FxHashSet<String> = FxHashSet::default();
        let mut hono_validator_fns: FxHashSet<String> = FxHashSet::default();
        let mut hono_wrapper_fns: FxHashSet<String> = FxHashSet::default();
        let mut zod_compile_fns: FxHashSet<String> = FxHashSet::default();
        let mut alloykit_compile_fns: FxHashSet<String> = FxHashSet::default();
        let mut zod_namespaces: FxHashSet<String> = FxHashSet::default();

        // First pass: detect hono/validator + @hono/*-validator + valibot safeParse/parse + Zod z.compile helpers
        for stmt in &ctx.program.body {
            let s_span = stmt.span();
            let s_text = &ctx.source[s_span.start as usize..s_span.end as usize];
            let pkg = ctx.provenance.map(|p| p.pkg_at(s_span.start as usize));

            // Structural fingerprint of hono/validator: contains ".addValidatedData(" and "instanceof Response"
            if s_text.contains(".addValidatedData(") && s_text.contains("instanceof Response") {
                collect_top_level_decl_names(stmt, &mut hono_validator_fns);
            }
            // Structural fingerprint of @alloykit/schema runtime compile(schema) helper
            if s_text.contains("compile() fallback requires a Zod, Valibot, ArkType, Yup, or Standard Schema v1 object") {
                collect_top_level_decl_names(stmt, &mut alloykit_compile_fns);
            }
            if let Some(p) = pkg {
                if matches!(
                    p,
                    "@hono/zod-validator" | "@hono/standard-validator" | "@hono/valibot-validator"
                ) {
                    collect_top_level_decl_names(stmt, &mut hono_wrapper_fns);
                }
                if p == "valibot" && (s_text.contains("~run") && s_text.contains(".issues")) {
                    collect_top_level_decl_names(stmt, &mut valibot_call_fns);
                }
                if p == "zod" {
                    if s_text.contains("new Function") {
                        collect_top_level_decl_names(stmt, &mut zod_compile_fns);
                    }
                    if s_text.contains("compile") || s_text.contains("ZodObject") || s_text.contains("__export") {
                        collect_top_level_decl_names(stmt, &mut zod_namespaces);
                    }
                }
            } else {
                // Without provenance: ONLY recognize exact Zod compile/namespace markers (R10-10a: never arbitrary userObj.compile!)
                if s_text.contains("new Function")
                    && (s_text.contains("_zod") || s_text.contains("ZodError") || s_text.contains("safeParse"))
                {
                    collect_top_level_decl_names(stmt, &mut zod_compile_fns);
                }
                if s_text.contains("compile") && (s_text.contains("new Function") || s_text.contains("ZodObject")) {
                    collect_top_level_decl_names(stmt, &mut zod_namespaces);
                }
            }
        }

        // Structural fingerprint of @hono/*-validator wrapper functions (call a hono/validator fn,
        // plus minified esbuild aliases like `var zo = nv;`!)
        if !hono_validator_fns.is_empty() {
            for stmt in &ctx.program.body {
                let mut finder = ContainsAnyIdent {
                    targets: &hono_validator_fns,
                    found: false,
                };
                finder.visit_statement(stmt);
                if finder.found {
                    collect_top_level_decl_names(stmt, &mut hono_wrapper_fns);
                }
            }
            // Propagate top-level aliases (`var zo = nv;`)
            for _ in 0..3 {
                let prev = hono_wrapper_fns.len();
                for stmt in &ctx.program.body {
                    if let Statement::VariableDeclaration(vd) = stmt {
                        for d in &vd.declarations {
                            if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init) {
                                if let Expression::Identifier(rhs) = unwrap_parens(init) {
                                    if hono_wrapper_fns.contains(rhs.name.as_str()) {
                                        hono_wrapper_fns.insert(lhs.name.as_str().to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                if hono_wrapper_fns.len() == prev {
                    break;
                }
            }
        }

        for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
            if let Statement::VariableDeclaration(decl) = stmt {
                for d in &decl.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        let span = init.span();
                        decl_inits.insert(
                            id.name.as_str().to_string(),
                            (stmt_idx, span.start as usize, span.end as usize),
                        );
                    }
                }
            }
        }

        // 2. Scan AST for:
        //    - schemaVar.safeParse/parse/safeParseAsync/parseAsync(...)
        //    - zValidator("json", schemaVar) or zValidator("json", <inline schema expr>)
        //    - z.compile(schemaVar | <inline expr>, opts?)
        //    - valibot safeParse(schemaVar, val) / parse(schemaVar, val)
        let mut scanner = SchemaCallScanner {
            decl_inits: &decl_inits,
            hono_wrapper_fns: &hono_wrapper_fns,
            valibot_call_fns: &valibot_call_fns,
            zod_compile_fns: &zod_compile_fns,
            alloykit_compile_fns: &alloykit_compile_fns,
            zod_namespaces: &zod_namespaces,
            candidates: FxHashSet::default(),
            inline_exprs: Vec::new(),
            compile_sites: Vec::new(),
        };
        scanner.visit_program(ctx.program);

        if scanner.candidates.is_empty()
            && scanner.inline_exprs.is_empty()
            && scanner.compile_sites.is_empty()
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
                kind: site.kind,
            });
        }

        root_vars.sort();
        root_vars.dedup();

        // 3a. Pure-Rust static Zod AST fast-path: resolve straightforward `z.object(...)` /
        //     `z.string().email()` / etc. schemas directly from the Oxc AST with ZERO QuickJS startup!
        //     Only unresolved targets fall back to the QuickJS sandbox.
        let mut inspected_map: FxHashMap<String, InspectedSchema> = FxHashMap::default();
        let static_env = static_zod::StaticZodEnv::detect(
            ctx.program,
            ctx.source,
            &zod_namespaces,
            ctx.provenance,
        );
        if !static_env.is_empty() {
            // Collect initializer AST expressions by var name
            let mut decl_exprs: FxHashMap<&str, &Expression<'_>> = FxHashMap::default();
            for stmt in &ctx.program.body {
                if let Statement::VariableDeclaration(vd) = stmt {
                    for d in &vd.declarations {
                        if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                        {
                            decl_exprs.insert(id.name.as_str(), init);
                        }
                    }
                }
            }

            // Fixpoint extract root_vars (handles `const A = z.string(); const B = z.object({ a: A })`)
            let mut resolved_ir: FxHashMap<String, SchemaIr> = FxHashMap::default();
            for _ in 0..8 {
                let prev = resolved_ir.len();
                for v in &root_vars {
                    if resolved_ir.contains_key(v) {
                        continue;
                    }
                    if let Some(&init_expr) = decl_exprs.get(v.as_str()) {
                        if let Some(ir) = static_zod::try_extract_zod_expr_for_binding(
                            Some(v.as_str()),
                            init_expr,
                            &static_env,
                            &resolved_ir,
                        ) {
                            resolved_ir.insert(v.clone(), ir);
                        }
                    }
                }
                if resolved_ir.len() == prev {
                    break;
                }
            }
            for (v, ir) in &resolved_ir {
                inspected_map.insert(
                    v.clone(),
                    InspectedSchema {
                        vendor: "zod".to_string(),
                        ir: ir.clone(),
                    },
                );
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
                    env: &'b static_zod::StaticZodEnv,
                    resolved: &'b FxHashMap<String, SchemaIr>,
                    out: &'b mut FxHashMap<String, InspectedSchema>,
                }
                impl<'a> Visit<'a> for InlineStaticExtractor<'_> {
                    fn visit_expression(&mut self, expr: &Expression<'a>) {
                        let sp = expr.span();
                        if let Some(tmp) = self.span_to_tmp.get(&(sp.start as usize, sp.end as usize))
                        {
                            if let Some(ir) =
                                static_zod::try_extract_zod_expr(expr, self.env, self.resolved)
                            {
                                self.out.insert(
                                    tmp.clone(),
                                    InspectedSchema {
                                        vendor: "zod".to_string(),
                                        ir,
                                    },
                                );
                            }
                        }
                        walk::walk_expression(self, expr);
                    }
                }
                let mut ext = InlineStaticExtractor {
                    span_to_tmp: &span_to_tmp,
                    env: &static_env,
                    resolved: &resolved_ir,
                    out: &mut inspected_map,
                };
                ext.visit_program(ctx.program);
            }
        }

        // 3b. QuickJS sandbox fallback ONLY for targets not resolved statically above!
        let mut fallback_roots: Vec<String> = Vec::new();
        let mut fallback_extras: Vec<(String, String)> = Vec::new();
        let mut fallback_targets: Vec<String> = Vec::new();
        let mut fallback_reasons: FxHashMap<String, FallbackSchema> = FxHashMap::default();

        for v in &root_vars {
            if !inspected_map.contains_key(v) {
                fallback_roots.push(v.clone());
                fallback_targets.push(v.clone());
            }
        }
        for (i, (tmp, expr_src)) in extra_eval_vars.iter().enumerate() {
            if !inspected_map.contains_key(tmp) {
                if i < scanner.inline_exprs.len() {
                    for r in &scanner.inline_exprs[i].2 {
                        if decl_inits.contains_key(r) {
                            fallback_roots.push(r.clone());
                        }
                    }
                } else {
                    let ci = i - scanner.inline_exprs.len();
                    for r in &scanner.compile_sites[ci].refs {
                        if decl_inits.contains_key(r) {
                            fallback_roots.push(r.clone());
                        }
                    }
                }
                fallback_extras.push((tmp.clone(), expr_src.clone()));
                fallback_targets.push(tmp.clone());
            }
        }

        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        if !fallback_targets.is_empty() {
            fallback_roots.sort();
            fallback_roots.dedup();
            let slice_js = slice_in_bundle_vars(ctx.program, ctx.source, &fallback_roots);
            let mut full_slice = slice_js;
            for (tmp, expr_src) in &fallback_extras {
                full_slice.push_str(&format!("const {tmp} = ({expr_src});\n"));
            }
            match eval_schemas_in_quickjs(&full_slice, &fallback_targets) {
                Ok(qjs_res) => {
                    for (k, v) in qjs_res.compiled {
                        inspected_map.entry(k).or_insert(v);
                    }
                    for (k, fb) in qjs_res.fallbacks {
                        fallback_reasons.entry(k).or_insert(fb);
                    }
                }
                Err(err) => {
                    diagnostics.push(Diagnostic::warning(
                        "schema",
                        "schema.quickjs.eval_error",
                        err.to_string(),
                        None,
                    ));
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

        if inspected_map.is_empty() {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        // 4. Fixed-point escape pruning: never replace a top-level schema binding `S` if an
        //    uncompiled combinator (e.g. `z.object({ id: S })` on an uncompiled schema with
        //    custom `.transform(v, ctx)`) still requires `S._zod` metadata!
        let mut safe_root_vars: FxHashSet<String> = root_vars
            .iter()
            .filter(|v| inspected_map.contains_key(*v) && decl_inits.contains_key(*v))
            .cloned()
            .collect();
        let mut compile_decl_vars: FxHashSet<String> = FxHashSet::default();
        for target in &inline_targets {
            if target.kind == CompileSiteKind::ZodCompile && inspected_map.contains_key(&target.tmp)
            {
                for (vn, &(_, ds, de)) in &decl_inits {
                    if ds == target.start && de == target.end {
                        safe_root_vars.insert(vn.clone());
                        compile_decl_vars.insert(vn.clone());
                    }
                }
            }
        }
        let compiled_inline_spans: Vec<(usize, usize)> = inline_targets
            .iter()
            .filter(|t| inspected_map.contains_key(&t.tmp))
            .map(|t| (t.start, t.end))
            .collect();

        loop {
            let mut skip_spans: Vec<(usize, usize)> = compiled_inline_spans.clone();
            for v in &safe_root_vars {
                if let Some(&(_, s, e)) = decl_inits.get(v) {
                    skip_spans.push((s, e));
                }
            }
            let mut esc = SchemaEscapeVisitor {
                safe_vars: &safe_root_vars,
                hono_wrapper_fns: &hono_wrapper_fns,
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

        // 5. Emit monomorphic parsers for every safe compiled schema var, inline zValidator schema, and compile() site
        let mut edits = Vec::new();
        let mut compiled_sites = 0usize;
        let mut compiled_vendors: FxHashSet<String> = FxHashSet::default();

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
            let parser_expr = if insp.vendor == "valibot" {
                compiled_vendors.insert("valibot".to_string());
                emit_valibot_parser(&insp.ir, &prefix)
            } else {
                compiled_vendors.insert("zod".to_string());
                emit_zod_parser(&insp.ir, &prefix)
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

        for (idx, target) in inline_targets.iter().enumerate() {
            let Some(insp) = inspected_map.get(&target.tmp) else {
                continue;
            };
            // If this z.compile(...) is the initializer of an escaped top-level var, skip replacing it!
            if target.kind == CompileSiteKind::ZodCompile {
                let is_escaped_decl = decl_inits.iter().any(|(vn, &(_, ds, de))| {
                    ds == target.start && de == target.end && !safe_root_vars.contains(vn)
                });
                if is_escaped_decl {
                    fallback_vendors.insert("zod".to_string());
                    continue;
                }
            }
            let prefix = format!("__ak_zi{idx}");
            let replacement = match target.kind {
                CompileSiteKind::AlloykitCompile => {
                    compiled_vendors.insert(insp.vendor.clone());
                    emit_alloykit_compiled_parser(&insp.ir, &prefix, &insp.vendor)
                }
                CompileSiteKind::ZodCompile => {
                    compiled_vendors.insert("zod".to_string());
                    // Zod v4 z.compile(S) returns a schema object ({ parse, safeParse, ... })!
                    emit_zod_parser(&insp.ir, &prefix)
                }
                CompileSiteKind::InlineValidator => {
                    if insp.vendor == "valibot" {
                        compiled_vendors.insert("valibot".to_string());
                        emit_valibot_parser(&insp.ir, &prefix)
                    } else {
                        compiled_vendors.insert("zod".to_string());
                        emit_zod_parser(&insp.ir, &prefix)
                    }
                }
            };
            edits.push(TextEdit::new(target.start, target.end, replacement));
            diagnostics.push(Diagnostic::compiled(
                "schema",
                "schema.compiled",
                format!("Compiled {} inline/compile site AOT", insp.vendor),
                Some((target.start, target.end)),
            ));
            compiled_sites += 1;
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
        // vendor fell back or escaped to uncompiled runtime code!
        let mut erased_pkgs: FxHashSet<String> = FxHashSet::default();
        for vendor in &compiled_vendors {
            if !fallback_vendors.contains(vendor) {
                erased_pkgs.insert(vendor.clone());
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

fn unwrap_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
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

struct SchemaCallScanner<'a> {
    decl_inits: &'a FxHashMap<String, (usize, usize, usize)>,
    hono_wrapper_fns: &'a FxHashSet<String>,
    valibot_call_fns: &'a FxHashSet<String>,
    zod_compile_fns: &'a FxHashSet<String>,
    alloykit_compile_fns: &'a FxHashSet<String>,
    zod_namespaces: &'a FxHashSet<String>,
    candidates: FxHashSet<String>,
    inline_exprs: Vec<(usize, usize, Vec<String>)>,
    compile_sites: Vec<CompileSite>,
}

impl<'a> Visit<'a> for SchemaCallScanner<'_> {
    fn visit_computed_member_expression(
        &mut self,
        me: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if let Expression::StringLiteral(lit) = unwrap_parens(&me.expression) {
            if lit.value.as_str() == Some("~standard") {
                if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                    let name = id.name.as_str();
                    if self.decl_inits.contains_key(name) {
                        self.candidates.insert(name.to_string());
                    }
                }
            }
        }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let callee = unwrap_parens(&call.callee);

        // 1. schemaVar.safeParse / .parse / .safeParseAsync / .parseAsync(...)
        if let Expression::StaticMemberExpression(me) = callee {
            let prop = me.property.name.as_str();
            if matches!(prop, "safeParse" | "parse" | "safeParseAsync" | "parseAsync") {
                if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                    let name = id.name.as_str();
                    if self.decl_inits.contains_key(name) {
                        self.candidates.insert(name.to_string());
                    }
                }
                // Also handle v.safeParse(Schema, input) / v.parse(Schema, input)
                if call.arguments.len() >= 2 {
                    if let Some(arg0) = call.arguments[0].as_expression() {
                        if let Expression::Identifier(id) = unwrap_parens(arg0) {
                            if self.decl_inits.contains_key(id.name.as_str()) {
                                self.candidates.insert(id.name.as_str().to_string());
                            }
                        }
                    }
                }
            }
            // Handle Standard Schema RPC builder hooks: `.input(Schema)` / `.output(Schema)`
            if matches!(prop, "input" | "output") && call.arguments.len() == 1 {
                if let Some(arg0) = call.arguments[0].as_expression() {
                    if let Expression::Identifier(id) = unwrap_parens(arg0) {
                        if self.decl_inits.contains_key(id.name.as_str()) {
                            self.candidates.insert(id.name.as_str().to_string());
                        }
                    }
                }
            }
            // R10-10a: ONLY rewrite `obj.compile(Schema, opts?)` if `obj` is a verified Zod namespace!
            if prop == "compile" && !call.arguments.is_empty() && call.arguments.len() <= 2 {
                if let Expression::Identifier(obj_id) = unwrap_parens(&me.object) {
                    if self.zod_namespaces.contains(obj_id.name.as_str()) {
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
                                refs: rc.refs.into_iter().collect(),
                                kind: CompileSiteKind::ZodCompile,
                            });
                        }
                    }
                }
            }
        }

        // 2. Direct call: zValidator("json", schema) / sValidator / vValidator / compile(S) / safeParse(S, x)
        if let Expression::Identifier(fn_id) = callee {
            let fn_name = fn_id.name.as_str();
            if self.hono_wrapper_fns.contains(fn_name)
                || matches!(fn_name, "zValidator" | "sValidator" | "vValidator")
            {
                if call.arguments.len() >= 2 {
                    if let (Some(a0), Some(a1)) = (
                        call.arguments[0].as_expression(),
                        call.arguments[1].as_expression(),
                    ) {
                        if is_valid_hono_target_str(a0) {
                            let a1u = unwrap_parens(a1);
                            if let Expression::Identifier(sid) = a1u {
                                if self.decl_inits.contains_key(sid.name.as_str()) {
                                    self.candidates.insert(sid.name.as_str().to_string());
                                }
                            } else {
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
                    }
                }
            } else if self.valibot_call_fns.contains(fn_name) && call.arguments.len() >= 2 {
                if let Some(arg0) = call.arguments[0].as_expression() {
                    if let Expression::Identifier(sid) = unwrap_parens(arg0) {
                        if self.decl_inits.contains_key(sid.name.as_str()) {
                            self.candidates.insert(sid.name.as_str().to_string());
                        }
                    }
                }
            } else if self.alloykit_compile_fns.contains(fn_name) && call.arguments.len() == 1 {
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
                        refs: rc.refs.into_iter().collect(),
                        kind: CompileSiteKind::AlloykitCompile,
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
                        refs: rc.refs.into_iter().collect(),
                        kind: CompileSiteKind::ZodCompile,
                    });
                }
            }
        }

        walk::walk_call_expression(self, call);
    }
}

fn push_binding_names_filtered<'a, F: Fn(&str) -> bool>(
    pat: &BindingPattern<'a>,
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push_if(id.name.as_str(), pred),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_binding_names_filtered(&p.value, scope, pred);
            }
            if let Some(r) = &obj.rest {
                push_binding_names_filtered(&r.argument, scope, pred);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_binding_names_filtered(bp, scope, pred);
                }
            }
            if let Some(r) = &arr.rest {
                push_binding_names_filtered(&r.argument, scope, pred);
            }
        }
        BindingPattern::AssignmentPattern(a) => push_binding_names_filtered(&a.left, scope, pred),
    }
}

fn push_stmt_decl_names_filtered<'a, F: Fn(&str) -> bool>(
    stmt: &Statement<'a>,
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, scope, pred);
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

struct SchemaEscapeVisitor<'a> {
    safe_vars: &'a FxHashSet<String>,
    hono_wrapper_fns: &'a FxHashSet<String>,
    valibot_call_fns: &'a FxHashSet<String>,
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
            self.scope.push_if(id.name.as_str(), &pred);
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
        if let Expression::StringLiteral(lit) = unwrap_parens(&me.expression) {
            if lit.value.as_str() == Some("~standard") {
                if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                    let name = id.name.as_str();
                    if self.safe_vars.contains(name) && !self.scope.is_shadowed(name) {
                        return;
                    }
                }
            }
        }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&me.object) {
            let name = id.name.as_str();
            if self.safe_vars.contains(name)
                && !self.scope.is_shadowed(name)
                && matches!(
                    me.property.name.as_str(),
                    "parse" | "safeParse" | "parseAsync" | "safeParseAsync" | "is"
                )
            {
                return;
            }
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(fn_id) = unwrap_parens(&call.callee) {
            let fn_name = fn_id.name.as_str();
            if (self.hono_wrapper_fns.contains(fn_name)
                || matches!(fn_name, "zValidator" | "sValidator" | "vValidator"))
                && call.arguments.len() >= 2
            {
                for (ai, arg) in call.arguments.iter().enumerate() {
                    if ai == 1 {
                        if let Some(Expression::Identifier(sid)) =
                            arg.as_expression().map(unwrap_parens)
                        {
                            if self.safe_vars.contains(sid.name.as_str()) {
                                continue;
                            }
                        }
                    }
                    self.visit_argument(arg);
                }
                return;
            }
            if self.valibot_call_fns.contains(fn_name) && call.arguments.len() >= 2 {
                for (ai, arg) in call.arguments.iter().enumerate() {
                    if ai == 0 {
                        if let Some(Expression::Identifier(sid)) =
                            arg.as_expression().map(unwrap_parens)
                        {
                            if self.safe_vars.contains(sid.name.as_str()) {
                                continue;
                            }
                        }
                    }
                    self.visit_argument(arg);
                }
                return;
            }
        }
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
            if matches!(me.property.name.as_str(), "input" | "output") && call.arguments.len() == 1 {
                if let Some(Expression::Identifier(sid)) =
                    call.arguments[0].as_expression().map(unwrap_parens)
                {
                    let sname = sid.name.as_str();
                    if self.safe_vars.contains(sname) && !self.scope.is_shadowed(sname) {
                        self.visit_expression(&call.callee);
                        return;
                    }
                }
            }
        }
        walk::walk_call_expression(self, call);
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
            if let Some(m) = me.static_property_name().and_then(|s| s.as_str()) {
                if matches!(
                    m,
                    "get" | "post" | "put" | "delete" | "patch" | "options" | "all" | "use" | "route"
                ) {
                    return true;
                }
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

/// Pure-Rust zero-copy transitive slicer over Oxc AST (with `globalThis` initialization dependency tracking!).
fn slice_in_bundle_vars<'a>(
    program: &'a Program<'a>,
    source: &'a str,
    target_vars: &[String],
) -> String {
    let stmt_count = program.body.len();
    let mut defs: FxHashMap<&'a str, usize> = FxHashMap::default();
    let mut stmt_names: Vec<Vec<&'a str>> = Vec::with_capacity(stmt_count);
    let mut stmt_refs: Vec<FxHashSet<&'a str>> = Vec::with_capacity(stmt_count);
    let mut mutators_by_name: FxHashMap<&'a str, Vec<usize>> = FxHashMap::default();

    for (idx, stmt) in program.body.iter().enumerate() {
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

        if let Statement::ExpressionStatement(es) = stmt {
            if !looks_like_route_reg(&es.expression) {
                for &r in &rc.refs {
                    mutators_by_name.entry(r).or_default().push(idx);
                }
            }
        }

        for &n in &names {
            defs.insert(n, idx);
        }
        stmt_names.push(names);
        stmt_refs.push(rc.refs);
    }

    let mut included = vec![false; stmt_count];
    let mut visited_names: FxHashSet<&'a str> = FxHashSet::default();
    let mut queue = Vec::new();

    for tv in target_vars {
        if let Some((&k, &idx)) = defs.get_key_value(tv.as_str()) {
            if !included[idx] {
                included[idx] = true;
                queue.push(idx);
            }
            visited_names.insert(k);
        }
    }

    while let Some(cur_idx) = queue.pop() {
        for &dn in &stmt_names[cur_idx] {
            if let Some(muts) = mutators_by_name.get(dn) {
                for &mi in muts {
                    if !included[mi] {
                        included[mi] = true;
                        queue.push(mi);
                    }
                }
            }
        }
        let refs = &stmt_refs[cur_idx];
        if refs.contains("globalThis") {
            if let Some(gmuts) = mutators_by_name.get("globalThis") {
                for &mi in gmuts {
                    if !included[mi] {
                        included[mi] = true;
                        queue.push(mi);
                    }
                }
            }
        }
        for &r in refs {
            if visited_names.insert(r) {
                if let Some(&d_idx) = defs.get(r) {
                    if !included[d_idx] {
                        included[d_idx] = true;
                        queue.push(d_idx);
                    }
                }
            }
        }
    }

    let mut out = String::new();
    for (idx, is_inc) in included.into_iter().enumerate() {
        if !is_inc {
            continue;
        }
        let s = program.body[idx].span();
        let text = source[s.start as usize..s.end as usize]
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

fn monotonic_nanos() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_nanos() as u64
}

const QJS_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const QJS_EVAL_TIMEOUT_NS: u64 = 1_500_000_000;

/// Thread-local pooled QuickJS runtime + context with `SCHEMA_INSPECTOR_JS` pre-evaluated
/// once per thread and automatic `globalThis` key isolation between invocations.
struct PooledQuickJs {
    rt: Runtime,
    ctx: Context,
    deadline_ns: Arc<AtomicU64>,
    evals: u32,
}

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
            "{SCHEMA_INSPECTOR_JS}\n\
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

    fn eval_script(&mut self, script: &str) -> Result<String, SchemaEvalError> {
        let limit = monotonic_nanos().saturating_add(QJS_EVAL_TIMEOUT_NS);
        self.deadline_ns.store(limit, Ordering::Relaxed);
        let result = self
            .ctx
            .with(|c| c.eval::<String, _>(script))
            .map_err(SchemaEvalError::Eval);
        self.deadline_ns.store(u64::MAX, Ordering::Relaxed);

        self.evals = self.evals.wrapping_add(1);
        if self.evals % 16 == 0 {
            self.rt.run_gc();
        }
        result
    }
}

thread_local! {
    static QJS_POOL: RefCell<Option<PooledQuickJs>> = const { RefCell::new(None) };
}

/// Execute the sliced bundle JS inside a pooled sandboxed QuickJS runtime (64 MB RAM cap,
/// 1500 ms CPU cap, pre-evaluated inspector, isolated `globalThis`) and extract canonical
/// `SchemaIr` + vendor (or structured fallback reason) for each target variable.
fn eval_schemas_in_quickjs(
    slice_js: &str,
    target_vars: &[String],
) -> Result<QuickJsInspection, SchemaEvalError> {
    let entries: Vec<String> = target_vars
        .iter()
        .map(|v| {
            let quoted = serde_json::to_string(v).unwrap_or_else(|_| "\"\"".to_string());
            format!(
                "try {{ const __ir = __ak_inspect_any({v}); if (__ir) __out[{quoted}] = __ir; }} catch (_) {{}}"
            )
        })
        .collect();

    let script = format!(
        "(() => {{\ntry {{\n{slice_js}\nconst __out = {{}};\n{}\nreturn JSON.stringify(__out);\n}} finally {{\n__ak_reset_globals();\n}}\n}})()",
        entries.join("\n")
    );

    let json_str = QJS_POOL.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(PooledQuickJs::new()?);
        }
        let res = slot.as_mut().unwrap().eval_script(&script);
        if res.is_err() {
            // Drop potentially poisoned runtime (timeout/OOM/corrupted state) so next call starts fresh.
            *slot = None;
        }
        res
    })?;

    let raw_map: FxHashMap<String, serde_json::Value> = serde_json::from_str(&json_str)?;
    let mut compiled: FxHashMap<String, InspectedSchema> = FxHashMap::default();
    let mut fallbacks: FxHashMap<String, FallbackSchema> = FxHashMap::default();
    for (k, v) in raw_map {
        let Some(vendor) = v.get("vendor").and_then(|x| x.as_str()).map(str::to_string) else {
            continue;
        };
        if let Some(ir_val) = v.get("ir") {
            if let Ok(ir) = serde_json::from_value::<SchemaIr>(ir_val.clone()) {
                compiled.insert(k, InspectedSchema { vendor, ir });
            }
        } else if let Some(reason) = v.get("fallback").and_then(|x| x.as_str()) {
            fallbacks.insert(
                k,
                FallbackSchema {
                    vendor,
                    reason: reason.to_string(),
                },
            );
        }
    }
    Ok(QuickJsInspection {
        compiled,
        fallbacks,
    })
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
                    inner: Box::new(SchemaIr::String {
                        min: None,
                        max: None,
                        email: false,
                        url: false,
                        uuid: false,
                        trim: false,
                        to_lower: false,
                        to_upper: false,
                        regex: None,
                    }),
                },
            }],
            strict: false,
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
            inner: Box::new(SchemaIr::String {
                min: None,
                max: None,
                email: false,
                url: false,
                uuid: false,
                trim: false,
                to_lower: false,
                to_upper: false,
                regex: None,
            }),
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
                schema: SchemaIr::Number {
                    int: false,
                    min: None,
                    max: None,
                },
            }],
            strict: false,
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
        let rec_ir = SchemaIr::Rec {
            id: 0,
            body: Box::new(SchemaIr::Object {
                fields: vec![
                    crate::ir::ObjectFieldIr {
                        key: "name".to_string(),
                        schema: SchemaIr::String {
                            min: Some(1),
                            max: None,
                            email: false,
                            url: false,
                            uuid: false,
                            trim: false,
                            to_lower: false,
                            to_upper: false,
                            regex: None,
                        },
                    },
                    crate::ir::ObjectFieldIr {
                        key: "children".to_string(),
                        schema: SchemaIr::Array {
                            element: Box::new(SchemaIr::RecRef { id: 0 }),
                        },
                    },
                ],
                strict: true,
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
        let r1 = eval_schemas_in_quickjs(slice1, &["S1".to_string()]).expect("first eval");
        assert!(r1.compiled.contains_key("S1"));

        let slice2 = r#"
            const S2 = typeof globalThis.__leaked_marker === "undefined"
                ? { kind: "schema", type: "number" }
                : { kind: "schema", type: "boolean" };
        "#;
        let r2 = eval_schemas_in_quickjs(slice2, &["S2".to_string()]).expect("second eval");
        assert!(matches!(
            r2.compiled.get("S2").map(|s| &s.ir),
            Some(SchemaIr::Number { .. })
        ));
    }

    #[test]
    fn quickjs_eval_failure_returns_typed_schema_eval_error() {
        let err = eval_schemas_in_quickjs("const broken = ;", &["broken".to_string()])
            .expect_err("invalid JS slice must return SchemaEvalError::Eval");
        assert!(matches!(err, SchemaEvalError::Eval(_)));
        assert!(std::error::Error::source(&err).is_some());
        assert!(err.to_string().contains("quickjs eval failed"));
    }
}
