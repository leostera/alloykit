use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter};
use alloyc_air::{emit_zod_parser, SchemaIr};
use alloyc_mir::{pick_safe_prefix, TextEdit};
use oxc_ast::ast::{BindingPattern, CallExpression, Expression, Program, Statement};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rquickjs::{Context, Runtime};
use rustc_hash::{FxHashMap, FxHashSet};
use std::time::{Duration, Instant};

/// Post-bundle Zod v3/v4 AOT adapter backed by an in-process sandboxed QuickJS runtime.
///
/// Slices minimal transitive schema statements directly from the bundle (zero `node_modules`,
/// zero temp files, zero filesystem/network access), evaluates them inside a memory- and
/// time-bounded QuickJS sandbox, inspects live Zod `_zod.def` graphs into canonical AIR
/// `SchemaIr`, and emits zero-eval monomorphic validators.
pub struct ZodAdapter;

/// Embedded JS inspector executed inside the QuickJS sandbox to serialize live
/// Zod v4 (`_zod.def`) and Zod v3 (`_def`) schema objects into canonical `SchemaIr` JSON.
const ZOD_INSPECTOR_JS: &str = r#"
function __ak_inspect_zod(s) {
  if (!s || typeof s !== "object") return null;
  const def = (s._zod && s._zod.def) || s._def;
  if (!def || typeof def !== "object") return null;
  const t = def.type || def.typeName;
  if (t === "string" || t === "ZodString") {
    let min = null, max = null, email = false;
    const checks = def.checks || [];
    for (const c of checks) {
      const cd = (c && c._zod && c._zod.def) || c;
      if (!cd) continue;
      if (cd.check === "min_length" || cd.kind === "min") min = cd.minimum ?? cd.value ?? min;
      else if (cd.check === "max_length" || cd.kind === "max") max = cd.maximum ?? cd.value ?? max;
      else if (cd.format === "email" || cd.kind === "email" || cd.check === "string_format" && cd.format === "email") email = true;
    }
    if (def.format === "email") email = true;
    return { kind: "string", min, max, email };
  }
  if (t === "number" || t === "int" || t === "ZodNumber") {
    let int = (t === "int") || def.format === "safeint" || def.format === "int32";
    let min = null, max = null;
    const checks = def.checks || [];
    for (const c of checks) {
      const cd = (c && c._zod && c._zod.def) || c;
      if (!cd) continue;
      if (cd.check === "number_format" && (cd.format === "safeint" || cd.format === "int32")) int = true;
      else if (cd.kind === "int") int = true;
      else if (cd.check === "greater_than" || cd.kind === "min") min = cd.value ?? min;
      else if (cd.check === "less_than" || cd.kind === "max") max = cd.value ?? max;
    }
    return { kind: "number", int, min, max };
  }
  if (t === "boolean" || t === "ZodBoolean") return { kind: "boolean" };
  if (t === "enum" || t === "ZodEnum") {
    const vals = Array.isArray(def.values)
      ? def.values
      : def.entries ? Object.values(def.entries) : [];
    if (!vals.every((x) => typeof x === "string")) return null;
    return { kind: "enum", values: vals };
  }
  if (t === "literal" || t === "ZodLiteral") {
    const val = Array.isArray(def.values) && def.values.length === 1 ? def.values[0] : def.value;
    return { kind: "literal", value: val };
  }
  if (t === "default" || t === "ZodDefault") {
    const inner = __ak_inspect_zod(def.innerType);
    if (!inner) return null;
    const dv = typeof def.defaultValue === "function" ? def.defaultValue() : def.defaultValue;
    return { kind: "default", inner, default_value: dv };
  }
  if (t === "optional" || t === "ZodOptional") {
    const inner = __ak_inspect_zod(def.innerType);
    return inner ? { kind: "optional", inner } : null;
  }
  if (t === "nullable" || t === "ZodNullable") {
    const inner = __ak_inspect_zod(def.innerType);
    return inner ? { kind: "nullable", inner } : null;
  }
  if (t === "array" || t === "ZodArray") {
    const element = __ak_inspect_zod(def.element || def.type);
    return element ? { kind: "array", element } : null;
  }
  if (t === "object" || t === "ZodObject") {
    const shape = typeof def.shape === "function" ? def.shape() : def.shape;
    if (!shape || typeof shape !== "object") return null;
    const fields = [];
    for (const k of Object.keys(shape)) {
      const f = __ak_inspect_zod(shape[k]);
      if (!f) return null;
      fields.push({ key: k, schema: f });
    }
    return { kind: "object", fields };
  }
  if (t === "any" || t === "unknown" || t === "ZodAny" || t === "ZodUnknown") {
    return { kind: "any" };
  }
  return null;
}
"#;

impl BundleAdapter for ZodAdapter {
    fn name(&self) -> &'static str {
        "zod"
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        if !ctx.source.contains("_zod") && !ctx.source.contains("safeParse") {
            return AdapterResult::default();
        }

        // 1. Index top-level call-initialized variable declarations
        let mut decl_inits: FxHashMap<String, (usize, usize, usize)> = FxHashMap::default();
        for stmt in &ctx.program.body {
            if let Statement::VariableDeclaration(vd) = stmt {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        if matches!(unwrap_parens(init), Expression::CallExpression(_)) {
                            let ispan = init.span();
                            decl_inits.insert(
                                id.name.as_str().to_string(),
                                (id.span.start as usize, ispan.start as usize, ispan.end as usize),
                            );
                        }
                    }
                }
            }
        }

        // 2. Find candidate schema vars whose `.safeParse(...)` or `.parse(...)` is called
        let mut scanner = ZodCallScanner {
            decl_inits: &decl_inits,
            candidates: FxHashSet::default(),
        };
        scanner.visit_program(ctx.program);

        let mut target_vars: Vec<String> = scanner
            .candidates
            .into_iter()
            .filter(|name| {
                if let (Some(prov), Some(&(name_start, _, _))) = (ctx.provenance, decl_inits.get(name)) {
                    let pkg = prov.pkg_at(name_start);
                    pkg == "<user>" || pkg == "<unmapped>"
                } else {
                    true
                }
            })
            .collect();
        target_vars.sort();

        if target_vars.is_empty() {
            return AdapterResult::default();
        }

        // 3. Slice minimal transitive top-level statements directly from the bundle
        let slice_js = slice_in_bundle_vars(ctx.program, ctx.source, &target_vars);

        // 4. Execute slice inside sandboxed in-process QuickJS (64 MB cap, 200 ms CPU cap!)
        let Ok(inspected_map) = eval_zod_in_quickjs(&slice_js, &target_vars) else {
            return AdapterResult::default();
        };

        if inspected_map.is_empty() {
            return AdapterResult::default();
        }

        // 5. Emit zero-eval monomorphic JS validators from AIR `SchemaIr`
        let base_prefix = pick_safe_prefix(ctx.source, "__ak_rz");
        let mut helper_decls = String::new();
        let mut edits = Vec::new();
        let mut compiled = 0usize;

        for (idx, var_name) in target_vars.iter().enumerate() {
            let Some(ir) = inspected_map.get(var_name) else {
                continue;
            };
            let Some(&(_, init_start, init_end)) = decl_inits.get(var_name) else {
                continue;
            };
            let emitted = emit_zod_parser(ir, &format!("{base_prefix}_{idx}"));
            helper_decls.push_str(&emitted.helper_decls);
            edits.push(TextEdit::new(init_start, init_end, emitted.expr));
            compiled += 1;
        }

        if compiled == 0 {
            return AdapterResult::default();
        }

        edits.push(TextEdit::insert(0, helper_decls));
        let mut erased = FxHashSet::default();
        erased.insert("zod".to_string());

        AdapterResult {
            edits,
            compiled_sites: compiled,
            erased_packages: erased,
        }
    }
}

fn unwrap_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

struct ZodCallScanner<'a> {
    decl_inits: &'a FxHashMap<String, (usize, usize, usize)>,
    candidates: FxHashSet<String>,
}

impl<'a> Visit<'a> for ZodCallScanner<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
            if matches!(me.property.name.as_str(), "safeParse" | "parse") {
                if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                    let name = id.name.as_str();
                    if self.decl_inits.contains_key(name) {
                        self.candidates.insert(name.to_string());
                    }
                }
            }
        }
        walk::walk_call_expression(self, call);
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

/// Execute the sliced bundle JS inside a sandboxed QuickJS runtime (64 MB RAM cap, 200 ms CPU cap)
/// and extract canonical `SchemaIr` for each target variable.
fn eval_zod_in_quickjs(
    slice_js: &str,
    target_vars: &[String],
) -> Result<FxHashMap<String, SchemaIr>, String> {
    let rt = Runtime::new().map_err(|e| format!("quickjs runtime init failed: {e}"))?;
    rt.set_memory_limit(64 * 1024 * 1024);
    let deadline = Instant::now() + Duration::from_millis(250);
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline)));

    let ctx = Context::full(&rt).map_err(|e| format!("quickjs context init failed: {e}"))?;

    let entries: Vec<String> = target_vars
        .iter()
        .map(|v| {
            format!(
                "try {{ const __ir = __ak_inspect_zod({v}); if (__ir) __out[{}] = __ir; }} catch (_) {{}}",
                serde_json::to_string(v).unwrap()
            )
        })
        .collect();

    let script = format!(
        "(() => {{\n{slice_js}\n{ZOD_INSPECTOR_JS}\nconst __out = {{}};\n{}\nreturn JSON.stringify(__out);\n}})()",
        entries.join("\n")
    );

    let json_str: String = ctx
        .with(|ctx| ctx.eval::<String, _>(script))
        .map_err(|e| format!("quickjs eval failed: {e}"))?;

    let parsed: FxHashMap<String, SchemaIr> =
        serde_json::from_str(&json_str).map_err(|e| format!("schema ir decode failed: {e}"))?;
    Ok(parsed)
}
