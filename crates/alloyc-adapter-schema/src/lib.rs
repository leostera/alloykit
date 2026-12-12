pub mod codegen;
pub mod ir;
mod static_zod;

use crate::codegen::{emit_valibot_parser, emit_zod_parser};
use crate::ir::SchemaIr;
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter};
use alloyc_mir::{ScopeStack, TextEdit};
use oxc_ast::ast::{BindingPattern, CallExpression, Expression, Program, Statement};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rquickjs::{Context, Runtime};
use rustc_hash::{FxHashMap, FxHashSet};
use std::time::{Duration, Instant};

pub struct SchemaAdapter;

/// Backwards-compatible alias for `SchemaAdapter`.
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

function __ak_inspect_zod(s) {
  if (!s || typeof s !== "object") return null;
  const def = (s._zod && s._zod.def) || s._def || s.def;
  if (!def || typeof def !== "object") return null;
  const t = def.type || def.typeName;
  if (t === "string" || t === "ZodString") {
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
        else return null;
      } else if (cd.kind === "email") email = true;
      else if (cd.kind === "url") url = true;
      else if (cd.kind === "uuid") uuid = true;
      else if (cd.kind === "regex" && cd.regex instanceof RegExp && !cd.regex.flags) regex = cd.regex.source;
      else if (cd.kind === "trim") trim = true;
      else if (cd.kind === "toLowerCase") to_lower = true;
      else if (cd.kind === "toUpperCase") to_upper = true;
      else return null;
    }
    return { kind: "string", min, max, email, url, uuid, trim, to_lower, to_upper, regex };
  }
  if (t === "number" || t === "ZodNumber" || t === "int") {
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
      if (def.format) { if (!applyNumFmt(def.format)) return null; }
      else { applyNumFmt("safeint"); }
    } else if (def.format) {
      if (!applyNumFmt(def.format)) return null;
    }
    const checks = def.checks || [];
    for (const c of checks) {
      const cd = (c && c._zod && c._zod.def) || c;
      if (!cd) continue;
      if (cd.check === "number_format") {
        if (!applyNumFmt(cd.format)) return null;
      } else if (cd.kind === "int") { isInt = true; }
      else if (cd.check === "greater_than" && cd.inclusive !== false) clampMin(cd.value);
      else if (cd.check === "less_than" && cd.inclusive !== false) clampMax(cd.value);
      else if (cd.kind === "min" && cd.inclusive !== false) clampMin(cd.value);
      else if (cd.kind === "max" && cd.inclusive !== false) clampMax(cd.value);
      else return null;
    }
    return { kind: "number", int: isInt, min, max };
  }
  if (t === "boolean" || t === "ZodBoolean") return { kind: "boolean" };
  if (t === "null" || t === "ZodNull") return { kind: "null" };
  if (t === "enum" || t === "ZodEnum") {
    const vals = Array.isArray(def.values) ? def.values : (def.entries ? Object.values(def.entries) : null);
    if (!vals || !vals.every(v => typeof v === "string")) return null;
    return { kind: "enum", values: vals };
  }
  if (t === "literal" || t === "ZodLiteral") {
    const val = "value" in def ? def.value : (Array.isArray(def.values) && def.values.length === 1 ? def.values[0] : undefined);
    if (typeof val === "string" || typeof val === "number" || typeof val === "boolean" || val === null) {
      return { kind: "literal", value: val };
    }
    return null;
  }
  if (t === "optional" || t === "ZodOptional") {
    const inner = __ak_inspect_zod(def.innerType);
    return inner ? { kind: "optional", inner } : null;
  }
  if (t === "nullable" || t === "ZodNullable") {
    const inner = __ak_inspect_zod(def.innerType);
    return inner ? { kind: "nullable", inner } : null;
  }
  if (t === "readonly" || t === "ZodReadonly") {
    const inner = __ak_inspect_zod(def.innerType);
    return inner ? { kind: "readonly", inner } : null;
  }
  if (t === "default" || t === "ZodDefault") {
    const inner = __ak_inspect_zod(def.innerType);
    if (!inner) return null;
    const dv = typeof def.defaultValue === "function" ? def.defaultValue() : def.defaultValue;
    if (typeof dv === "string" || typeof dv === "number" || typeof dv === "boolean" || dv === null) {
      return { kind: "default", inner, default_value: dv };
    }
    return null;
  }
  if (t === "pipe") {
    const outDef = def.out && ((def.out._zod && def.out._zod.def) || def.out._def || def.out.def);
    if (outDef && outDef.type === "transform" && __ak_is_identity_fn(outDef.transform)) {
      return __ak_inspect_zod(def.in);
    }
    return null;
  }
  if (t === "ZodEffects") {
    if (def.effect && def.effect.type === "transform" && __ak_is_identity_fn(def.effect.transform)) {
      return __ak_inspect_zod(def.schema);
    }
    return null;
  }
  if (t === "array" || t === "ZodArray") {
    const el = __ak_inspect_zod(def.element || def.type);
    return el ? { kind: "array", element: el } : null;
  }
  if (t === "tuple" || t === "ZodTuple") {
    if (def.rest) return null;
    const items = [];
    for (const it of (def.items || [])) {
      const sub = __ak_inspect_zod(it);
      if (!sub) return null;
      items.push(sub);
    }
    return { kind: "tuple", items };
  }
  if (t === "object" || t === "ZodObject") {
    const shape = typeof def.shape === "function" ? def.shape() : def.shape;
    if (!shape || typeof shape !== "object") return null;
    const catchallDef = def.catchall && ((def.catchall._zod && def.catchall._zod.def) || def.catchall._def);
    const strict = def.unknownKeys === "strict" || (catchallDef && (catchallDef.type === "never" || catchallDef.typeName === "ZodNever"));
    if (def.unknownKeys === "passthrough" || (catchallDef && !strict)) return null;
    const fields = [];
    for (const k of Object.keys(shape)) {
      const sub = __ak_inspect_zod(shape[k]);
      if (!sub) return null;
      fields.push({ key: k, schema: sub });
    }
    return { kind: "object", fields, strict: !!strict };
  }
  if (t === "record" || t === "ZodRecord") {
    const kIr = def.keyType ? __ak_inspect_zod(def.keyType) : { kind: "string" };
    if (!kIr || kIr.kind !== "string" || kIr.min != null || kIr.max != null || kIr.email || kIr.regex) return null;
    const vIr = __ak_inspect_zod(def.valueType);
    return vIr ? { kind: "record", value: vIr } : null;
  }
  if (t === "union" || t === "ZodUnion" || t === "ZodDiscriminatedUnion") {
    const opts = [];
    const list = def.options || [];
    for (const o of list) {
      const sub = __ak_inspect_zod(o);
      if (!sub) return null;
      opts.push(sub);
    }
    return opts.length ? { kind: "union", options: opts } : null;
  }
  if (t === "any" || t === "unknown" || t === "ZodAny" || t === "ZodUnknown") return { kind: "any" };
  return null;
}

function __ak_inspect_valibot(s) {
  if (!s || typeof s !== "object" || s.kind !== "schema") return null;
  if (Array.isArray(s.pipe) && s.pipe.length > 0) {
    const base = __ak_inspect_valibot(s.pipe[0]);
    if (!base) return null;
    if (base.kind === "string") {
      // R10-10b: Reject Valibot pipe if a transform (trim/to_lower/to_upper) appears AFTER any check!
      let seenCheck = false;
      for (let i = 1; i < s.pipe.length; i++) {
        const act = s.pipe[i];
        if (!act || typeof act !== "object") return null;
        if (act.type === "min_length") { base.min = act.requirement; seenCheck = true; }
        else if (act.type === "max_length") { base.max = act.requirement; seenCheck = true; }
        else if (act.type === "email") { base.email = true; seenCheck = true; }
        else if (act.type === "url") { base.url = true; seenCheck = true; }
        else if (act.type === "uuid") { base.uuid = true; seenCheck = true; }
        else if (act.type === "trim") { if (seenCheck) return null; base.trim = true; }
        else if (act.type === "to_lower_case") { if (seenCheck) return null; base.to_lower = true; }
        else if (act.type === "to_upper_case") { if (seenCheck) return null; base.to_upper = true; }
        else if (act.type === "regex" && act.requirement instanceof RegExp && !act.requirement.flags) { base.regex = act.requirement.source; seenCheck = true; }
        else return null;
      }
      return base;
    }
    if (base.kind === "number") {
      for (let i = 1; i < s.pipe.length; i++) {
        const act = s.pipe[i];
        if (!act || typeof act !== "object") return null;
        if (act.type === "integer") base.int = true;
        else if (act.type === "min_value") base.min = act.requirement;
        else if (act.type === "max_value") base.max = act.requirement;
        else return null;
      }
      return base;
    }
    return null;
  }
  switch (s.type) {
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
      return null;
    case "picklist":
      if (Array.isArray(s.options) && s.options.every(v => typeof v === "string")) {
        return { kind: "enum", values: s.options };
      }
      return null;
    case "optional": {
      const inner = __ak_inspect_valibot(s.wrapped);
      if (!inner) return null;
      if (s.default !== undefined) {
        const dv = typeof s.default === "function" ? s.default() : s.default;
        if (typeof dv === "string" || typeof dv === "number" || typeof dv === "boolean" || dv === null) {
          return { kind: "default", inner, default_value: dv };
        }
        return null;
      }
      return { kind: "optional", inner };
    }
    case "nullable": {
      const inner = __ak_inspect_valibot(s.wrapped);
      return inner ? { kind: "nullable", inner } : null;
    }
    case "array": {
      const el = __ak_inspect_valibot(s.item);
      return el ? { kind: "array", element: el } : null;
    }
    case "tuple": {
      const items = [];
      for (const it of (s.items || [])) {
        const sub = __ak_inspect_valibot(it);
        if (!sub) return null;
        items.push(sub);
      }
      return { kind: "tuple", items };
    }
    case "object":
    case "strict_object": {
      if (!s.entries || typeof s.entries !== "object") return null;
      const fields = [];
      for (const k of Object.keys(s.entries)) {
        const sub = __ak_inspect_valibot(s.entries[k]);
        if (!sub) return null;
        fields.push({ key: k, schema: sub });
      }
      return { kind: "object", fields, strict: s.type === "strict_object" };
    }
    case "union": {
      const opts = [];
      for (const o of (s.options || [])) {
        const sub = __ak_inspect_valibot(o);
        if (!sub) return null;
        opts.push(sub);
      }
      return opts.length ? { kind: "union", options: opts } : null;
    }
    default:
      return null;
  }
}

function __ak_inspect_any(s) {
  const z = __ak_inspect_zod(s);
  if (z) return { vendor: "zod", ir: z };
  const v = __ak_inspect_valibot(s);
  if (v) return { vendor: "valibot", ir: v };
  return null;
}
"#;

struct InspectedSchema {
    vendor: String,
    ir: SchemaIr,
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
        let mut zod_namespaces: FxHashSet<String> = FxHashSet::default();

        // First pass: detect hono/validator + @hono/*-validator + valibot safeParse/parse + Zod z.compile helpers
        for stmt in &ctx.program.body {
            let s_span = stmt.span();
            let s_text = &ctx.source[s_span.start as usize..s_span.end as usize];
            let pkg = ctx
                .provenance
                .map(|p| p.pkg_at(s_span.start as usize).to_string());

            // Structural fingerprint of hono/validator: contains ".addValidatedData(" and "instanceof Response"
            if s_text.contains(".addValidatedData(") && s_text.contains("instanceof Response") {
                collect_top_level_decl_names(stmt, &mut hono_validator_fns);
            }
            if let Some(ref p) = pkg {
                if matches!(
                    p.as_str(),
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
                let mut rc = RefCollector {
                    refs: FxHashSet::default(),
                };
                rc.visit_statement(stmt);
                if rc.refs.iter().any(|r| hono_validator_fns.contains(r)) {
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
        let mut inline_targets: Vec<(String, usize, usize, bool)> = Vec::new(); // (tmp_var, start, end, is_compile_site)

        for (i, (start, end, refs)) in scanner.inline_exprs.iter().enumerate() {
            for r in refs {
                if decl_inits.contains_key(r) {
                    root_vars.push(r.clone());
                }
            }
            let tmp = format!("__ak_inl_{i}");
            extra_eval_vars.push((tmp.clone(), ctx.source[*start..*end].to_string()));
            inline_targets.push((tmp, *start, *end, false));
        }

        for (i, (call_start, call_end, arg_start, arg_end, refs)) in
            scanner.compile_sites.iter().enumerate()
        {
            for r in refs {
                if decl_inits.contains_key(r) {
                    root_vars.push(r.clone());
                }
            }
            let tmp = format!("__ak_cmp_{i}");
            extra_eval_vars.push((tmp.clone(), ctx.source[*arg_start..*arg_end].to_string()));
            inline_targets.push((tmp, *call_start, *call_end, true));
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
                        if let Some(ir) =
                            static_zod::try_extract_zod_expr(init_expr, &static_env, &resolved_ir)
                        {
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
            for (i, &(_, _, as_, ae, _)) in scanner.compile_sites.iter().enumerate() {
                span_to_tmp.insert((as_, ae), format!("__ak_cmp_{i}"));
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
                    for r in &scanner.compile_sites[ci].4 {
                        if decl_inits.contains_key(r) {
                            fallback_roots.push(r.clone());
                        }
                    }
                }
                fallback_extras.push((tmp.clone(), expr_src.clone()));
                fallback_targets.push(tmp.clone());
            }
        }

        if !fallback_targets.is_empty() {
            fallback_roots.sort();
            fallback_roots.dedup();
            let slice_js = slice_in_bundle_vars(ctx.program, ctx.source, &fallback_roots);
            let mut full_slice = slice_js;
            for (tmp, expr_src) in &fallback_extras {
                full_slice.push_str(&format!("const {tmp} = ({expr_src});\n"));
            }
            if let Ok(qjs_map) = eval_schemas_in_quickjs(&full_slice, &fallback_targets) {
                for (k, v) in qjs_map {
                    inspected_map.entry(k).or_insert(v);
                }
            }
        }

        if inspected_map.is_empty() {
            return AdapterResult::default();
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
        for (tmp, start, end, is_compile) in &inline_targets {
            if *is_compile && inspected_map.contains_key(tmp) {
                for (vn, &(_, ds, de)) in &decl_inits {
                    if ds == *start && de == *end {
                        safe_root_vars.insert(vn.clone());
                        compile_decl_vars.insert(vn.clone());
                    }
                }
            }
        }
        let compiled_inline_spans: Vec<(usize, usize)> = inline_targets
            .iter()
            .filter(|(tmp, _, _, _)| inspected_map.contains_key(tmp))
            .map(|(_, s, e, _)| (*s, *e))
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
                safe_root_vars.remove(&v);
            }
        }

        // 5. Emit monomorphic parsers for every safe compiled schema var, inline zValidator schema, and z.compile() site
        let mut edits = Vec::new();
        let mut compiled_sites = 0usize;
        let mut erased_pkgs = FxHashSet::default();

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
                erased_pkgs.insert("valibot".to_string());
                emit_valibot_parser(&insp.ir, &prefix)
            } else {
                erased_pkgs.insert("zod".to_string());
                emit_zod_parser(&insp.ir, &prefix)
            };
            edits.push(TextEdit::new(init_start, init_end, parser_expr));
            compiled_sites += 1;
        }

        for (idx, (tmp, start, end, is_compile)) in inline_targets.iter().enumerate() {
            let Some(insp) = inspected_map.get(tmp) else {
                continue;
            };
            // If this z.compile(...) is the initializer of an escaped top-level var, skip replacing it!
            if *is_compile {
                let is_escaped_decl = decl_inits.iter().any(|(vn, &(_, ds, de))| {
                    ds == *start && de == *end && !safe_root_vars.contains(vn)
                });
                if is_escaped_decl {
                    continue;
                }
            }
            let prefix = format!("__ak_zi{idx}");
            let replacement = if *is_compile {
                erased_pkgs.insert("zod".to_string());
                // Zod v4 z.compile(S) returns a schema object ({ parse, safeParse, ... })!
                emit_zod_parser(&insp.ir, &prefix)
            } else if insp.vendor == "valibot" {
                erased_pkgs.insert("valibot".to_string());
                emit_valibot_parser(&insp.ir, &prefix)
            } else {
                erased_pkgs.insert("zod".to_string());
                emit_zod_parser(&insp.ir, &prefix)
            };
            edits.push(TextEdit::new(*start, *end, replacement));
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
            diagnostics: Vec::new(),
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
    zod_namespaces: &'a FxHashSet<String>,
    candidates: FxHashSet<String>,
    inline_exprs: Vec<(usize, usize, Vec<String>)>,
    compile_sites: Vec<(usize, usize, usize, usize, Vec<String>)>,
}

impl<'a> Visit<'a> for SchemaCallScanner<'_> {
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
                            self.compile_sites.push((
                                cs.start as usize,
                                cs.end as usize,
                                aspan.start as usize,
                                aspan.end as usize,
                                rc.refs.into_iter().collect(),
                            ));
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
                    self.compile_sites.push((
                        cs.start as usize,
                        cs.end as usize,
                        aspan.start as usize,
                        aspan.end as usize,
                        rc.refs.into_iter().collect(),
                    ));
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

/// Pure-Rust transitive slicer over Oxc AST (with `globalThis` initialization dependency tracking!).
fn slice_in_bundle_vars(program: &Program<'_>, source: &str, target_vars: &[String]) -> String {
    let mut defs: FxHashMap<String, usize> = FxHashMap::default();
    let mut stmt_names: Vec<Vec<String>> = Vec::with_capacity(program.body.len());
    let mut stmt_refs: Vec<FxHashSet<String>> = Vec::with_capacity(program.body.len());
    let mut mutators_by_name: FxHashMap<String, Vec<usize>> = FxHashMap::default();

    for (idx, stmt) in program.body.iter().enumerate() {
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
        let mut rc = RefCollector {
            refs: FxHashSet::default(),
        };
        rc.visit_statement(stmt);

        if let Statement::ExpressionStatement(es) = stmt {
            if !looks_like_route_reg(&es.expression) {
                for r in &rc.refs {
                    mutators_by_name.entry(r.clone()).or_default().push(idx);
                }
            }
        }

        for n in &names {
            defs.insert(n.clone(), idx);
        }
        stmt_names.push(names);
        stmt_refs.push(rc.refs);
    }

    let mut included = FxHashSet::default();
    let mut visited_names = FxHashSet::default();
    let mut queue = Vec::new();

    for tv in target_vars {
        if let Some(&idx) = defs.get(tv) {
            if included.insert(idx) {
                queue.push(idx);
            }
            visited_names.insert(tv.clone());
        }
    }

    while let Some(cur_idx) = queue.pop() {
        for dn in &stmt_names[cur_idx] {
            if let Some(muts) = mutators_by_name.get(dn) {
                for &mi in muts {
                    if included.insert(mi) {
                        queue.push(mi);
                    }
                }
            }
        }
        let refs = &stmt_refs[cur_idx];
        if refs.contains("globalThis") {
            if let Some(gmuts) = mutators_by_name.get("globalThis") {
                for &mi in gmuts {
                    if included.insert(mi) {
                        queue.push(mi);
                    }
                }
            }
        }
        for r in refs {
            if visited_names.insert(r.clone()) {
                if let Some(&d_idx) = defs.get(r) {
                    if included.insert(d_idx) {
                        queue.push(d_idx);
                    }
                }
            }
        }
    }

    let mut ordered: Vec<usize> = included.into_iter().collect();
    ordered.sort_unstable();

    let mut out = String::new();
    for idx in ordered {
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

/// Execute the sliced bundle JS inside a sandboxed QuickJS runtime (64 MB RAM cap, 250 ms CPU cap)
/// and extract canonical `SchemaIr` + vendor for each target variable.
fn eval_schemas_in_quickjs(
    slice_js: &str,
    target_vars: &[String],
) -> Result<FxHashMap<String, InspectedSchema>, String> {
    let rt = Runtime::new().map_err(|e| format!("quickjs runtime init failed: {e}"))?;
    rt.set_memory_limit(64 * 1024 * 1024);
    let deadline = Instant::now() + Duration::from_millis(250);
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline)));

    let ctx = Context::full(&rt).map_err(|e| format!("quickjs context init failed: {e}"))?;

    let entries: Vec<String> = target_vars
        .iter()
        .map(|v| {
            format!(
                "try {{ const __ir = __ak_inspect_any({v}); if (__ir) __out[{}] = __ir; }} catch (_) {{}}",
                serde_json::to_string(v).unwrap()
            )
        })
        .collect();

    let script = format!(
        "(() => {{\n{slice_js}\n{SCHEMA_INSPECTOR_JS}\nconst __out = {{}};\n{}\nreturn JSON.stringify(__out);\n}})()",
        entries.join("\n")
    );

    let json_str: String = ctx
        .with(|ctx| ctx.eval::<String, _>(script))
        .map_err(|e| format!("quickjs eval failed: {e}"))?;

    let raw_map: FxHashMap<String, serde_json::Value> =
        serde_json::from_str(&json_str).map_err(|e| format!("schema ir decode failed: {e}"))?;
    let mut parsed: FxHashMap<String, InspectedSchema> = FxHashMap::default();
    for (k, v) in raw_map {
        let Some(vendor) = v.get("vendor").and_then(|x| x.as_str()).map(str::to_string) else {
            continue;
        };
        let Some(ir_val) = v.get("ir") else {
            continue;
        };
        if let Ok(ir) = serde_json::from_value::<SchemaIr>(ir_val.clone()) {
            parsed.insert(k, InspectedSchema { vendor, ir });
        }
    }
    Ok(parsed)
}
