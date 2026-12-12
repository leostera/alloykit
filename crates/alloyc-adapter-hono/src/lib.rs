pub mod codegen;
pub mod ir;

use crate::codegen::emit_hono_fetch;
use crate::ir::{
    join_hono_paths, parse_hono_path, CompiledHandlerIr, HonoAppIr, HonoRuntimeRefs, HttpMethod,
    RouteEntryIr, ValidatorSpecIr,
};
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter};
use alloyc_mir::{apply_text_edits, ScopeStack, TextEdit};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, BindingPattern, CallExpression, ExportDefaultDeclarationKind,
    Expression, FunctionBody, MemberExpression, ObjectPropertyKind, PropertyKey, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;

pub struct HonoAdapter;

impl BundleAdapter for HonoAdapter {
    fn name(&self) -> &'static str {
        "hono"
    }

    fn pre_normalize(&self, ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        let hono_classes = find_hono_classes(ctx);
        if hono_classes.is_empty() {
            return Vec::new();
        }
        compute_unfold_edits(ctx, &hono_classes)
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let hono_classes = find_hono_classes(ctx);
        if hono_classes.is_empty() {
            return AdapterResult::default();
        }

        let (hono_wrapper_fns, validator_pkgs) = detect_hono_validators(ctx);
        let analyzed = analyze_hono_apps(ctx, &hono_classes, &hono_wrapper_fns);
        if analyzed.apps.is_empty() && analyzed.mounted_only_apps.is_empty() {
            return AdapterResult::default();
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_rh");
        let rt = HonoRuntimeRefs::with_prefix(&prefix);

        let matched_routes_edits = find_bundled_matched_routes_edits(ctx);
        let track_route_meta = !matched_routes_edits.is_empty()
            || ctx.source.contains(".routePath")
            || ctx.source.contains(".matchedRoutes");

        let mut edits = matched_routes_edits;
        let mut all_used_runtime: BTreeSet<&'static str> = BTreeSet::new();
        let mut fetch_decls = Vec::new();
        let mut compiled_sites = 0usize;
        let mut used_validator = false;

        for (idx, app) in analyzed.apps.iter().enumerate() {
            let fn_name = format!("{prefix}_fetch_{idx}");
            if app
                .ir
                .routes
                .iter()
                .any(|r| r.handlers.iter().any(|h| h.validator.is_some()))
            {
                used_validator = true;
            }
            let mut app_ir = app.ir.clone();
            app_ir.track_route_meta = track_route_meta;
            let emitted = emit_hono_fetch(&app_ir, &fn_name, &rt, &app.used_runtime, ctx.target);
            all_used_runtime.extend(emitted.used_runtime);
            fetch_decls.push(emitted.fetch_fn_decl);

            // Replace `new Hono(...)` (or chained `new Hono().get(...)`) with `make_app(fn_name)`
            edits.push(TextEdit::new(
                app.init_start,
                app.init_end,
                format!("{}({fn_name})", rt.make_app),
            ));

            // Remove route/middleware registration statements
            for &(s, e) in &app.reg_spans {
                edits.push(TextEdit::new(s, e, String::new()));
            }
            compiled_sites += 1;
        }

        // Erase mounted-only sub-apps (`const sub = new Hono() -> const sub = void 0` + remove regs)
        for sub in &analyzed.mounted_only_apps {
            edits.push(TextEdit::new(sub.init_start, sub.init_end, "void 0".to_string()));
            for &(s, e) in &sub.reg_spans {
                edits.push(TextEdit::new(s, e, String::new()));
            }
        }

        // Emit shared inline runtime + fetch functions once at top of bundle
        if !all_used_runtime.is_empty() {
            let dummy = HonoAppIr {
                var_name: String::new(),
                routes: Vec::new(),
                on_error_handler: None,
                not_found_handler: None,
                strict_trailing_slash: true,
                track_route_meta: false,
            };
            let runtime_only =
                emit_hono_fetch(&dummy, "__unused", &rt, &all_used_runtime, ctx.target);
            let prelude = format!(
                "{}\n{}\n",
                runtime_only.runtime_decls,
                fetch_decls.join("\n")
            );
            edits.push(TextEdit::new(0, 0, prelude));
        }

        let mut erased_packages = FxHashSet::default();
        erased_packages.insert("hono".to_string());
        if used_validator {
            for pkg in validator_pkgs {
                erased_packages.insert(pkg);
            }
            erased_packages.insert("@hono/zod-validator".to_string());
            erased_packages.insert("@hono/standard-validator".to_string());
            erased_packages.insert("@hono/valibot-validator".to_string());
        }

        AdapterResult {
            edits,
            compiled_sites,
            erased_packages,
            erasure_init_markers: vec!["SmartRouter"],
            erasure_decl_markers: vec![
                "SmartRouter",
                "HonoBase",
                "RegExpRouter",
                "LinearRouter",
                "TrieRouter",
            ],
            diagnostics: Vec::new(),
        }
    }
}

/// Detect bundled `hono/route`'s `matchedRoutes` helper:
/// `const matchedRoutes = (c) => c.req[GET_MATCH_RESULT][0].map(([[, route]]) => route);`
/// Rewriting its initializer to `(c) => c?.req?._mr ?? []` makes `matchedRoutes`, `routePath`,
/// `baseRoutePath`, and `basePath` all work while dropping `GET_MATCH_RESULT`!
fn find_bundled_matched_routes_edits(ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
    let mut edits = Vec::new();
    let looks_like_matched_routes = |txt: &str| -> bool {
        txt.contains(".req[") && txt.contains("][0].map(") && txt.contains("[[,")
    };
    for stmt in &ctx.program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let Some(init) = &d.init {
                        let sp = init.span();
                        let txt = &ctx.source[sp.start as usize..sp.end as usize];
                        if looks_like_matched_routes(txt) {
                            edits.push(TextEdit::new(
                                sp.start as usize,
                                sp.end as usize,
                                "(c)=>c?.req?._mr??[]".to_string(),
                            ));
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(body) = &f.body {
                    let sp = body.span;
                    let txt = &ctx.source[sp.start as usize..sp.end as usize];
                    if looks_like_matched_routes(txt) {
                        let pname = f
                            .params
                            .items
                            .first()
                            .and_then(|p| match &p.pattern {
                                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                                _ => None,
                            })
                            .unwrap_or("c");
                        edits.push(TextEdit::new(
                            sp.start as usize,
                            sp.end as usize,
                            format!("{{return {pname}?.req?._mr??[]}}"),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    edits
}

fn pick_safe_prefix(source: &str, base: &str) -> String {
    if !source.contains(base) {
        return base.to_string();
    }
    let mut n = 1;
    loop {
        let cand = format!("{base}{n}");
        if !source.contains(&cand) {
            return cand;
        }
        n += 1;
    }
}

fn unwrap_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn get_static_string(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            t.quasis[0]
                .value
                .cooked
                .as_ref()
                .and_then(|c| c.as_str())
                .map(str::to_string)
        }
        _ => None,
    }
}

/// Detect bundled `Hono` / `HonoBase` class identifiers via Source Map provenance + AST fingerprinting.
fn find_hono_classes(ctx: &AdapterContext<'_>) -> FxHashSet<String> {
    let mut hono_classes = FxHashSet::default();
    let mut hono_base_names = FxHashSet::default();
    let mut router_names = FxHashSet::default();
    let mut class_infos: Vec<(String, String, Option<String>)> = Vec::new();

    for stmt in &ctx.program.body {
        let s_span = stmt.span();
        let pkg = ctx.provenance.map(|p| p.pkg_at(s_span.start as usize));
        let mut inspect_class = |name: &str, text: &str, super_name: Option<String>| {
            if text.contains("\"SmartRouter\"")
                || text.contains("`SmartRouter`")
                || text.contains("'SmartRouter'")
            {
                router_names.insert(name.to_string());
            }
            if (text.contains("notFoundHandler")
                && text.contains("errorHandler")
                && text.contains("dispatch"))
                || (text.contains("this.router") && text.contains("basePath"))
                || (pkg == Some("hono") && matches!(name, "HonoBase" | "Hono"))
            {
                hono_base_names.insert(name.to_string());
                hono_classes.insert(name.to_string());
            }
            class_infos.push((name.to_string(), text.to_string(), super_name));
        };

        match stmt {
            Statement::ClassDeclaration(cls) => {
                if let Some(id) = &cls.id {
                    let span = cls.span;
                    let text = &ctx.source[span.start as usize..span.end as usize];
                    let super_name = cls.heritage.as_ref().and_then(|h| {
                        if let Expression::Identifier(sid) = unwrap_parens(&h.expression) {
                            Some(sid.name.as_str().to_string())
                        } else {
                            None
                        }
                    });
                    inspect_class(id.name.as_str(), text, super_name);
                }
            }
            Statement::VariableDeclaration(decl) => {
                for d in &decl.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        if let Expression::ClassExpression(cls) = unwrap_parens(init) {
                            let span = cls.span;
                            let text = &ctx.source[span.start as usize..span.end as usize];
                            let super_name = cls.heritage.as_ref().and_then(|h| {
                                if let Expression::Identifier(sid) = unwrap_parens(&h.expression) {
                                    Some(sid.name.as_str().to_string())
                                } else {
                                    None
                                }
                            });
                            inspect_class(id.name.as_str(), text, super_name);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    for (name, text, _) in &class_infos {
        for rn in &router_names {
            let needle = format!("new {rn}");
            if text.contains(&needle) {
                hono_classes.insert(name.clone());
                hono_base_names.insert(name.clone());
            }
        }
    }
    for (name, _, super_name) in &class_infos {
        if let Some(sn) = super_name {
            if hono_base_names.contains(sn) || hono_classes.contains(sn) {
                hono_classes.insert(name.clone());
            }
        }
    }

    hono_classes
}

/// Detect bundled `hono/validator` + `@hono/*-validator` (`zValidator`, `sValidator`, `vValidator`) functions.
fn detect_hono_validators(ctx: &AdapterContext<'_>) -> (FxHashSet<String>, Vec<String>) {
    let mut hono_validator_fns = FxHashSet::default();
    let mut wrapper_fns = FxHashSet::default();
    let mut pkgs = FxHashSet::default();

    for stmt in &ctx.program.body {
        let s_span = stmt.span();
        let src = &ctx.source[s_span.start as usize..s_span.end as usize];
        let pkg = ctx.provenance.map(|p| p.pkg_at(s_span.start as usize));

        if src.contains(".addValidatedData(") && src.contains("instanceof Response") {
            collect_stmt_decl_names(stmt, &mut hono_validator_fns);
        }
        if let Some(p) = pkg {
            if matches!(
                p,
                "@hono/zod-validator" | "@hono/standard-validator" | "@hono/valibot-validator"
            ) {
                pkgs.insert(p.to_string());
                collect_stmt_decl_names(stmt, &mut wrapper_fns);
            }
        }
    }

    if !hono_validator_fns.is_empty() {
        for stmt in &ctx.program.body {
            let mut rc = RefCollector::default();
            rc.visit_statement(stmt);
            if rc.refs.iter().any(|r| hono_validator_fns.contains(r)) {
                collect_stmt_decl_names(stmt, &mut wrapper_fns);
            }
        }
        // Propagate top-level aliases (`var zo = nv;`)
        for _ in 0..3 {
            let prev = wrapper_fns.len();
            for stmt in &ctx.program.body {
                if let Statement::VariableDeclaration(vd) = stmt {
                    for d in &vd.declarations {
                        if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init) {
                            if let Expression::Identifier(rhs) = unwrap_parens(init) {
                                if wrapper_fns.contains(rhs.name.as_str()) {
                                    wrapper_fns.insert(lhs.name.as_str().to_string());
                                }
                            }
                        }
                    }
                }
            }
            if wrapper_fns.len() == prev {
                break;
            }
        }
    }

    wrapper_fns.insert("zValidator".to_string());
    wrapper_fns.insert("sValidator".to_string());
    wrapper_fns.insert("vValidator".to_string());

    (wrapper_fns, pkgs.into_iter().collect())
}

fn collect_stmt_decl_names(stmt: &Statement<'_>, out: &mut FxHashSet<String>) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_binding_names(&d.id, out);
            }
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
}

#[derive(Default)]
struct RefCollector {
    refs: FxHashSet<String>,
}

impl<'a> Visit<'a> for RefCollector {
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        self.refs.insert(it.name.as_str().to_string());
    }
}

fn is_new_hono_root<'a>(expr: &'a Expression<'a>, hono_classes: &FxHashSet<String>) -> bool {
    let mut cur = unwrap_parens(expr);
    while let Expression::CallExpression(call) = cur {
        if let Some(me) = call.callee.as_member_expression() {
            cur = unwrap_parens(me.object());
        } else {
            break;
        }
    }
    if let Expression::NewExpression(ne) = cur {
        if let Expression::Identifier(callee) = unwrap_parens(&ne.callee) {
            return hono_classes.contains(callee.name.as_str());
        }
    }
    false
}

/// Unfold minified multi-declarator `var ..., Xr = new Io, ...`, comma-chained
/// `kc.get(...), kc.post(...);` statements, AND factory comma-returns `return s.get(...), s;`.
fn compute_unfold_edits(ctx: &AdapterContext<'_>, hono_classes: &FxHashSet<String>) -> Vec<TextEdit> {
    let mut edits = Vec::new();
    let mut app_names = FxHashSet::default();

    for stmt in &ctx.program.body {
        if let Statement::VariableDeclaration(decl) = stmt {
            let mut has_hono = false;
            for d in &decl.declarations {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    if is_new_hono_root(init, hono_classes) {
                        app_names.insert(id.name.as_str().to_string());
                        has_hono = true;
                    }
                }
            }
            if has_hono && decl.declarations.len() > 1 {
                let kw = match decl.kind {
                    VariableDeclarationKind::Const => "const",
                    VariableDeclarationKind::Let => "let",
                    VariableDeclarationKind::Var => "var",
                    _ => "var",
                };
                let split: Vec<String> = decl
                    .declarations
                    .iter()
                    .map(|d| {
                        let s = d.span();
                        format!("{kw} {};", &ctx.source[s.start as usize..s.end as usize])
                    })
                    .collect();
                edits.push(TextEdit::new(
                    decl.span.start as usize,
                    decl.span.end as usize,
                    split.join("\n"),
                ));
            }
        }
        // Unfold factory functions containing `var s = new Hono(), ...` or `return s.get(...), s;`
        if let Statement::FunctionDeclaration(f) = stmt {
            if let Some(body) = &f.body {
                unfold_function_body(body, ctx.source, hono_classes, &mut edits);
            }
        }
        if let Statement::VariableDeclaration(decl) = stmt {
            for d in &decl.declarations {
                if let Some(init) = &d.init {
                    match unwrap_parens(init) {
                        Expression::FunctionExpression(f) => {
                            if let Some(body) = &f.body {
                                unfold_function_body(body, ctx.source, hono_classes, &mut edits);
                            }
                        }
                        Expression::ArrowFunctionExpression(a) => {
                            if let ArrowFunctionBody::FunctionBody(body) = &a.body {
                                unfold_function_body(body, ctx.source, hono_classes, &mut edits);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    if !app_names.is_empty() {
        for stmt in &ctx.program.body {
            if let Statement::ExpressionStatement(es) = stmt {
                if let Expression::SequenceExpression(seq) = unwrap_parens(&es.expression) {
                    let touches_app = seq.expressions.iter().any(|e| {
                        let mut cur = unwrap_parens(e);
                        while let Expression::CallExpression(call) = cur {
                            if let Some(me) = call.callee.as_member_expression() {
                                cur = unwrap_parens(me.object());
                            } else {
                                break;
                            }
                        }
                        matches!(cur, Expression::Identifier(id) if app_names.contains(id.name.as_str()))
                    });
                    if touches_app {
                        let split: Vec<String> = seq
                            .expressions
                            .iter()
                            .map(|e| {
                                let s = e.span();
                                format!("{};", &ctx.source[s.start as usize..s.end as usize])
                            })
                            .collect();
                        edits.push(TextEdit::new(
                            es.span.start as usize,
                            es.span.end as usize,
                            split.join("\n"),
                        ));
                    }
                }
            }
        }
    }

    // Deduplicate/filter overlapping edits
    edits.sort_by_key(|e| (e.start, std::cmp::Reverse(e.end)));
    let mut out: Vec<TextEdit> = Vec::with_capacity(edits.len());
    let mut last_end = 0usize;
    for e in edits {
        if e.start >= last_end {
            last_end = e.end;
            out.push(e);
        }
    }
    out
}

fn unfold_function_body(
    body: &FunctionBody<'_>,
    source: &str,
    hono_classes: &FxHashSet<String>,
    edits: &mut Vec<TextEdit>,
) {
    let mut local_apps = FxHashSet::default();
    for stmt in &body.statements {
        if let Statement::VariableDeclaration(decl) = stmt {
            let mut has_hono = false;
            for d in &decl.declarations {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    if is_new_hono_root(init, hono_classes) {
                        local_apps.insert(id.name.as_str().to_string());
                        has_hono = true;
                    }
                }
            }
            if has_hono && decl.declarations.len() > 1 {
                let kw = match decl.kind {
                    VariableDeclarationKind::Const => "const",
                    VariableDeclarationKind::Let => "let",
                    VariableDeclarationKind::Var => "var",
                    _ => "var",
                };
                let split: Vec<String> = decl
                    .declarations
                    .iter()
                    .map(|d| {
                        let s = d.span();
                        format!("{kw} {};", &source[s.start as usize..s.end as usize])
                    })
                    .collect();
                edits.push(TextEdit::new(
                    decl.span.start as usize,
                    decl.span.end as usize,
                    split.join("\n"),
                ));
            }
        }
    }
    if local_apps.is_empty() {
        return;
    }
    for stmt in &body.statements {
        if let Statement::ReturnStatement(ret) = stmt {
            if let Some(arg) = &ret.argument {
                if let Expression::SequenceExpression(seq) = unwrap_parens(arg) {
                    if seq.expressions.len() >= 2 {
                        let last = seq.expressions.last().unwrap();
                        if matches!(unwrap_parens(last), Expression::Identifier(id) if local_apps.contains(id.name.as_str()))
                        {
                            let mut parts: Vec<String> = seq.expressions[..seq.expressions.len() - 1]
                                .iter()
                                .map(|e| {
                                    let s = e.span();
                                    format!("{};", &source[s.start as usize..s.end as usize])
                                })
                                .collect();
                            let ls = last.span();
                            parts.push(format!("return {};", &source[ls.start as usize..ls.end as usize]));
                            edits.push(TextEdit::new(
                                ret.span.start as usize,
                                ret.span.end as usize,
                                parts.join("\n"),
                            ));
                        }
                    }
                }
            }
        }
    }
}

struct AnalyzedHonoApp {
    ir: HonoAppIr,
    init_start: usize,
    init_end: usize,
    reg_spans: Vec<(usize, usize)>,
    used_runtime: BTreeSet<&'static str>,
}

struct MountedOnlyApp {
    init_start: usize,
    init_end: usize,
    reg_spans: Vec<(usize, usize)>,
}

struct HonoAnalysisResult {
    apps: Vec<AnalyzedHonoApp>,
    mounted_only_apps: Vec<MountedOnlyApp>,
}

#[derive(Clone)]
struct FactorySubAppIr {
    routes: Vec<RouteEntryIr>,
    on_error_handler: Option<String>,
    used_runtime: BTreeSet<&'static str>,
}

/// Extract `strict: false` from `new Hono({ strict: false })`.
fn extract_strict_option(ne: &oxc_ast::ast::NewExpression<'_>) -> Option<bool> {
    if ne.arguments.is_empty() {
        return Some(true);
    }
    if ne.arguments.len() != 1 {
        return None;
    }
    let Some(Expression::ObjectExpression(obj)) = ne.arguments[0].as_expression().map(unwrap_parens)
    else {
        return None;
    };
    let mut strict = true;
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key_name = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StringLiteral(s) => s.value.as_str().unwrap_or(""),
            _ => return None,
        };
        if key_name == "strict" {
            if let Expression::BooleanLiteral(b) = unwrap_parens(&p.value) {
                strict = b.value;
            } else {
                return None;
            }
        } else {
            // Unknown Hono constructor option (e.g. custom router) -> bail soundly
            return None;
        }
    }
    Some(strict)
}

/// Try to parse a `zValidator("json", schema, hook?)` / `sValidator` / `vValidator` call expression.
fn try_parse_validator(
    expr: &Expression<'_>,
    source: &str,
    hono_wrapper_fns: &FxHashSet<String>,
) -> Option<ValidatorSpecIr> {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return None;
    };
    let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
        return None;
    };
    if !hono_wrapper_fns.contains(callee.name.as_str()) {
        return None;
    }
    if call.arguments.len() < 2 || call.arguments.len() > 3 {
        return None;
    }
    let target = get_static_string(call.arguments[0].as_expression()?)?;
    if !matches!(
        target.as_str(),
        "json" | "query" | "param" | "header" | "cookie" | "form"
    ) {
        return None;
    }
    let schema_span = call.arguments[1].as_expression()?.span();
    let schema_expr = source[schema_span.start as usize..schema_span.end as usize].to_string();
    let hook_expr = if call.arguments.len() == 3 {
        let hs = call.arguments[2].as_expression()?.span();
        Some(source[hs.start as usize..hs.end as usize].to_string())
    } else {
        None
    };
    Some(ValidatorSpecIr {
        target,
        schema_expr,
        hook_expr,
    })
}

fn compile_handler_arg(
    expr: &Expression<'_>,
    source: &str,
    rt: &HonoRuntimeRefs,
    hono_wrapper_fns: &FxHashSet<String>,
    used_runtime: &mut BTreeSet<&'static str>,
    allow_scalarize: bool,
    param_names: &[String],
) -> CompiledHandlerIr {
    if let Some(val) = try_parse_validator(expr, source, hono_wrapper_fns) {
        let s = expr.span();
        return CompiledHandlerIr {
            raw_fn_source: source[s.start as usize..s.end as usize].to_string(),
            scalar_body_js: None,
            scalar_is_async: false,
            scalar_uses_query: false,
            needs_full_ctx: true,
            validator: Some(val),
        };
    }
    if allow_scalarize {
        if let Some(scalar) = scalarize_handler(expr, source, rt, used_runtime, param_names) {
            return scalar;
        }
    }
    let s = expr.span();
    CompiledHandlerIr {
        raw_fn_source: source[s.start as usize..s.end as usize].to_string(),
        scalar_body_js: None,
        scalar_is_async: false,
        scalar_uses_query: false,
        needs_full_ctx: true,
        validator: None,
    }
}

/// Apply a sequence of chained calls (`app.get(...).post(...).route(...)`) to an app's route list.
#[allow(clippy::too_many_arguments)]
fn apply_hono_calls(
    calls: &[&CallExpression<'_>],
    source: &str,
    rt: &HonoRuntimeRefs,
    hono_wrapper_fns: &FxHashSet<String>,
    base_prefix: &str,
    routes: &mut Vec<RouteEntryIr>,
    on_error: &mut Option<String>,
    not_found: &mut Option<String>,
    used_runtime: &mut BTreeSet<&'static str>,
    known_sub_apps: &FxHashMap<String, (Vec<RouteEntryIr>, Option<String>, BTreeSet<&'static str>)>,
    factory_sub_apps: &FxHashMap<String, FactorySubAppIr>,
    mounted_sub_names: &mut FxHashSet<String>,
) -> bool {
    let mut cur_prefix = base_prefix.to_string();

    for call in calls {
        let Some(method_name) = call
            .callee
            .as_member_expression()
            .and_then(MemberExpression::static_property_name)
            .and_then(|s| s.as_str())
        else {
            return false;
        };

        if method_name == "basePath" {
            if call.arguments.len() != 1 {
                return false;
            }
            let Some(p) = call.arguments[0].as_expression().and_then(get_static_string) else {
                return false;
            };
            cur_prefix = join_hono_paths(&cur_prefix, &p);
            continue;
        }

        if method_name == "onError" {
            if call.arguments.len() != 1 {
                return false;
            }
            let Some(e) = call.arguments[0].as_expression() else {
                return false;
            };
            let s = e.span();
            *on_error = Some(source[s.start as usize..s.end as usize].to_string());
            continue;
        }

        if method_name == "notFound" {
            if call.arguments.len() != 1 {
                return false;
            }
            let Some(e) = call.arguments[0].as_expression() else {
                return false;
            };
            let s = e.span();
            *not_found = Some(source[s.start as usize..s.end as usize].to_string());
            continue;
        }

        if method_name == "use" {
            if call.arguments.is_empty() {
                return false;
            }
            let (raw_path, start_idx) = if let Some(p) = call.arguments[0]
                .as_expression()
                .and_then(get_static_string)
            {
                (p, 1)
            } else {
                ("*".to_string(), 0)
            };
            if start_idx >= call.arguments.len() {
                return false;
            }
            let full_path = if raw_path == "*" || raw_path == "/*" {
                if cur_prefix.is_empty() || cur_prefix == "/" {
                    "*".to_string()
                } else {
                    join_hono_paths(&cur_prefix, "*")
                }
            } else {
                join_hono_paths(&cur_prefix, &raw_path)
            };
            let mut handlers = Vec::new();
            for arg in &call.arguments[start_idx..] {
                let Some(e) = arg.as_expression() else {
                    return false;
                };
                handlers.push(compile_handler_arg(
                    e,
                    source,
                    rt,
                    hono_wrapper_fns,
                    used_runtime,
                    false,
                    &[],
                ));
            }
            routes.push(RouteEntryIr {
                method: HttpMethod::All,
                path: parse_hono_path(&full_path),
                handlers,
                is_middleware: true,
                sub_on_error: None,
            });
            continue;
        }

        if method_name == "route" {
            if call.arguments.len() != 2 {
                return false;
            }
            let Some(sub_prefix) = call.arguments[0]
                .as_expression()
                .and_then(get_static_string)
            else {
                return false;
            };
            let Some(sub_arg) = call.arguments[1].as_expression() else {
                return false;
            };
            let joined_prefix = join_hono_paths(&cur_prefix, &sub_prefix);

            // Case 1: `app.route("/prefix", subVar)`
            if let Expression::Identifier(sub_id) = unwrap_parens(sub_arg) {
                let sname = sub_id.name.as_str();
                if let Some((sub_routes, sub_err, sub_rt)) = known_sub_apps.get(sname) {
                    mounted_sub_names.insert(sname.to_string());
                    used_runtime.extend(sub_rt.iter().copied());
                    for r in sub_routes {
                        let mut cloned = r.clone();
                        let np = if cloned.path.raw == "*" || cloned.path.raw == "/*" {
                            if joined_prefix == "/" {
                                "*".to_string()
                            } else {
                                join_hono_paths(&joined_prefix, "*")
                            }
                        } else {
                            join_hono_paths(&joined_prefix, &cloned.path.raw)
                        };
                        cloned.path = parse_hono_path(&np);
                        if cloned.path.param_names != r.path.param_names {
                            for h in &mut cloned.handlers {
                                h.scalar_body_js = None;
                                h.needs_full_ctx = true;
                            }
                        }
                        if cloned.sub_on_error.is_none() {
                            cloned.sub_on_error = sub_err.clone();
                        }
                        routes.push(cloned);
                    }
                    continue;
                }
            }

            // Case 2: `app.route("/prefix", createSub())` (zero-arg factory call!)
            if let Expression::CallExpression(fc) = unwrap_parens(sub_arg) {
                if fc.arguments.is_empty() {
                    if let Expression::Identifier(fid) = unwrap_parens(&fc.callee) {
                        if let Some(fac) = factory_sub_apps.get(fid.name.as_str()) {
                            used_runtime.extend(fac.used_runtime.iter().copied());
                            for r in &fac.routes {
                                let mut cloned = r.clone();
                                let np = if cloned.path.raw == "*" || cloned.path.raw == "/*" {
                                    if joined_prefix == "/" {
                                        "*".to_string()
                                    } else {
                                        join_hono_paths(&joined_prefix, "*")
                                    }
                                } else {
                                    join_hono_paths(&joined_prefix, &cloned.path.raw)
                                };
                                cloned.path = parse_hono_path(&np);
                                if cloned.path.param_names != r.path.param_names {
                                    for h in &mut cloned.handlers {
                                        h.scalar_body_js = None;
                                        h.needs_full_ctx = true;
                                    }
                                }
                                if cloned.sub_on_error.is_none() {
                                    cloned.sub_on_error = fac.on_error_handler.clone();
                                }
                                routes.push(cloned);
                            }
                            continue;
                        }
                    }
                }
            }
            return false;
        }

        if method_name == "on" {
            if call.arguments.len() < 3 {
                return false;
            }
            let Some(m_arg) = call.arguments[0].as_expression() else {
                return false;
            };
            let mut methods = Vec::new();
            if let Some(ms) = get_static_string(m_arg) {
                let Some(hm) = HttpMethod::from_hono_method(&ms) else {
                    return false;
                };
                methods.push(hm);
            } else if let Expression::ArrayExpression(arr) = unwrap_parens(m_arg) {
                for el in &arr.elements {
                    let Some(ms) = el.as_expression().and_then(get_static_string) else {
                        return false;
                    };
                    let Some(hm) = HttpMethod::from_hono_method(&ms) else {
                        return false;
                    };
                    methods.push(hm);
                }
            } else {
                return false;
            }
            let Some(raw_path) = call.arguments[1].as_expression().and_then(get_static_string)
            else {
                return false;
            };
            let full_path = join_hono_paths(&cur_prefix, &raw_path);
            let mut handlers = Vec::new();
            for arg in &call.arguments[2..] {
                let Some(e) = arg.as_expression() else {
                    return false;
                };
                handlers.push(compile_handler_arg(
                    e,
                    source,
                    rt,
                    hono_wrapper_fns,
                    used_runtime,
                    false,
                    &[],
                ));
            }
            for hm in methods {
                routes.push(RouteEntryIr {
                    method: hm,
                    path: parse_hono_path(&full_path),
                    handlers: handlers.clone(),
                    is_middleware: false,
                    sub_on_error: None,
                });
            }
            continue;
        }

        // Standard HTTP methods: get/post/put/delete/patch/options/all
        let Some(http_method) = HttpMethod::from_hono_method(method_name) else {
            return false;
        };
        if call.arguments.len() < 2 {
            return false;
        }
        let Some(raw_path) = call.arguments[0].as_expression().and_then(get_static_string) else {
            return false;
        };
        let full_path = join_hono_paths(&cur_prefix, &raw_path);
        let parsed_path = parse_hono_path(&full_path);
        let single_handler = call.arguments.len() == 2;
        let mut handlers = Vec::new();
        for arg in &call.arguments[1..] {
            let Some(e) = arg.as_expression() else {
                return false;
            };
            handlers.push(compile_handler_arg(
                e,
                source,
                rt,
                hono_wrapper_fns,
                used_runtime,
                single_handler,
                &parsed_path.param_names,
            ));
        }
        routes.push(RouteEntryIr {
            method: http_method,
            path: parsed_path,
            handlers,
            is_middleware: false,
            sub_on_error: None,
        });
    }
    true
}

/// Unwind a chained expression `new Hono(...).get(...).post(...)` into `(NewExpression, calls_in_order)`.
fn unwind_new_hono_chain<'a>(
    expr: &'a Expression<'a>,
    hono_classes: &FxHashSet<String>,
) -> Option<(&'a oxc_ast::ast::NewExpression<'a>, Vec<&'a CallExpression<'a>>)> {
    let mut calls: Vec<&'a CallExpression<'a>> = Vec::new();
    let mut cur = unwrap_parens(expr);
    while let Expression::CallExpression(call) = cur {
        if let Some(me) = call.callee.as_member_expression() {
            calls.push(call.as_ref());
            cur = unwrap_parens(me.object());
        } else {
            return None;
        }
    }
    let Expression::NewExpression(ne) = cur else {
        return None;
    };
    let Expression::Identifier(callee) = unwrap_parens(&ne.callee) else {
        return None;
    };
    if !hono_classes.contains(callee.name.as_str()) {
        return None;
    }
    calls.reverse();
    Some((ne, calls))
}

/// Pass 0: Bottom-up fixpoint extraction of zero-arg factory sub-routers:
/// - `function createSub() { const s = new Hono(); s.get(...); return s; }`
/// - `function createSub() { return new Hono().get(...); }`
/// - `const createSub = () => new Hono().get(...);`
fn extract_factory_sub_apps(
    ctx: &AdapterContext<'_>,
    hono_classes: &FxHashSet<String>,
    hono_wrapper_fns: &FxHashSet<String>,
    rt: &HonoRuntimeRefs,
) -> FxHashMap<String, FactorySubAppIr> {
    let mut factories: FxHashMap<String, FactorySubAppIr> = FxHashMap::default();
    let empty_subs = FxHashMap::default();

    for _round in 0..4 {
        let prev_len = factories.len();
        for stmt in &ctx.program.body {
            let (fname, params_empty, body_opt, expr_opt): (
                Option<&str>,
                bool,
                Option<&FunctionBody<'_>>,
                Option<&Expression<'_>>,
            ) = match stmt {
                Statement::FunctionDeclaration(f) => (
                    f.id.as_ref().map(|i| i.name.as_str()),
                    f.params.items.is_empty() && f.params.rest.is_none(),
                    f.body.as_deref(),
                    None,
                ),
                Statement::VariableDeclaration(vd) if vd.declarations.len() == 1 => {
                    let d = &vd.declarations[0];
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        match unwrap_parens(init) {
                            Expression::FunctionExpression(f) => (
                                Some(id.name.as_str()),
                                f.params.items.is_empty() && f.params.rest.is_none(),
                                f.body.as_deref(),
                                None,
                            ),
                            Expression::ArrowFunctionExpression(a) => match &a.body {
                                ArrowFunctionBody::FunctionBody(fb) => (
                                    Some(id.name.as_str()),
                                    a.params.items.is_empty() && a.params.rest.is_none(),
                                    Some(fb.as_ref()),
                                    None,
                                ),
                                other => (
                                    Some(id.name.as_str()),
                                    a.params.items.is_empty() && a.params.rest.is_none(),
                                    None,
                                    other.as_expression(),
                                ),
                            },
                            _ => (None, false, None, None),
                        }
                    } else {
                        (None, false, None, None)
                    }
                }
                _ => (None, false, None, None),
            };

            let Some(name) = fname else { continue };
            if !params_empty || factories.contains_key(name) {
                continue;
            }

            let mut routes = Vec::new();
            let mut on_error = None;
            let mut not_found = None;
            let mut used_rt = BTreeSet::new();
            let mut mounted = FxHashSet::default();

            // Expression-body arrow: `() => new Hono().get(...)`
            if let Some(expr) = expr_opt {
                if let Some((ne, calls)) = unwind_new_hono_chain(expr, hono_classes) {
                    if extract_strict_option(ne).is_some()
                        && apply_hono_calls(
                            &calls,
                            ctx.source,
                            rt,
                            hono_wrapper_fns,
                            "",
                            &mut routes,
                            &mut on_error,
                            &mut not_found,
                            &mut used_rt,
                            &empty_subs,
                            &factories,
                            &mut mounted,
                        )
                        && not_found.is_none()
                    {
                        factories.insert(
                            name.to_string(),
                            FactorySubAppIr {
                                routes,
                                on_error_handler: on_error,
                                used_runtime: used_rt,
                            },
                        );
                    }
                }
                continue;
            }

            let Some(fb) = body_opt else { continue };
            if fb.statements.is_empty() {
                continue;
            }

            // Single-statement `return new Hono().get(...)`
            if fb.statements.len() == 1 {
                if let Statement::ReturnStatement(ret) = &fb.statements[0] {
                    if let Some(arg) = &ret.argument {
                        if let Some((ne, calls)) = unwind_new_hono_chain(arg, hono_classes) {
                            if extract_strict_option(ne).is_some()
                                && apply_hono_calls(
                                    &calls,
                                    ctx.source,
                                    rt,
                                    hono_wrapper_fns,
                                    "",
                                    &mut routes,
                                    &mut on_error,
                                    &mut not_found,
                                    &mut used_rt,
                                    &empty_subs,
                                    &factories,
                                    &mut mounted,
                                )
                                && not_found.is_none()
                            {
                                factories.insert(
                                    name.to_string(),
                                    FactorySubAppIr {
                                        routes,
                                        on_error_handler: on_error,
                                        used_runtime: used_rt,
                                    },
                                );
                            }
                        }
                    }
                }
                continue;
            }

            // Multi-statement `const s = new Hono(); s.get(...); return s;`
            let Statement::VariableDeclaration(first_vd) = &fb.statements[0] else {
                continue;
            };
            if first_vd.declarations.len() != 1 {
                continue;
            }
            let fd = &first_vd.declarations[0];
            let (BindingPattern::BindingIdentifier(local_id), Some(init)) = (&fd.id, &fd.init)
            else {
                continue;
            };
            let Some((ne, init_calls)) = unwind_new_hono_chain(init, hono_classes) else {
                continue;
            };
            if extract_strict_option(ne).is_none() {
                continue;
            }
            let local_name = local_id.name.as_str();
            let Statement::ReturnStatement(last_ret) = fb.statements.last().unwrap() else {
                continue;
            };
            let Some(ret_arg) = &last_ret.argument else {
                continue;
            };
            if !matches!(unwrap_parens(ret_arg), Expression::Identifier(rid) if rid.name.as_str() == local_name)
            {
                continue;
            }

            let mut ok = apply_hono_calls(
                &init_calls,
                ctx.source,
                rt,
                hono_wrapper_fns,
                "",
                &mut routes,
                &mut on_error,
                &mut not_found,
                &mut used_rt,
                &empty_subs,
                &factories,
                &mut mounted,
            );
            if ok {
                for mid in &fb.statements[1..fb.statements.len() - 1] {
                    let Statement::ExpressionStatement(es) = mid else {
                        ok = false;
                        break;
                    };
                    let mut calls: Vec<&CallExpression<'_>> = Vec::new();
                    let mut cur = unwrap_parens(&es.expression);
                    while let Expression::CallExpression(c) = cur {
                        if let Some(me) = c.callee.as_member_expression() {
                            calls.push(c.as_ref());
                            cur = unwrap_parens(me.object());
                        } else {
                            break;
                        }
                    }
                    if !matches!(cur, Expression::Identifier(id) if id.name.as_str() == local_name)
                        || calls.is_empty()
                    {
                        ok = false;
                        break;
                    }
                    calls.reverse();
                    if !apply_hono_calls(
                        &calls,
                        ctx.source,
                        rt,
                        hono_wrapper_fns,
                        "",
                        &mut routes,
                        &mut on_error,
                        &mut not_found,
                        &mut used_rt,
                        &empty_subs,
                        &factories,
                        &mut mounted,
                    ) {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && not_found.is_none() {
                factories.insert(
                    name.to_string(),
                    FactorySubAppIr {
                        routes,
                        on_error_handler: on_error,
                        used_runtime: used_rt,
                    },
                );
            }
        }
        if factories.len() == prev_len {
            break;
        }
    }

    factories
}

/// Detect top-level functions whose parameter is only accessed via `.fetch` (or `new Proxy(param, ...)`).
fn collect_fetch_only_wrappers(program: &oxc_ast::ast::Program<'_>) -> FxHashSet<String> {
    let mut wrappers = FxHashSet::default();
    wrappers.insert("withSentry".to_string());
    wrappers.insert("instrument".to_string());

    for stmt in &program.body {
        if let Statement::FunctionDeclaration(f) = stmt {
            if let (Some(id), Some(body)) = (&f.id, &f.body) {
                if f.params.items.len() <= 2 && body_uses_param_fetch_only(f, body) {
                    wrappers.insert(id.name.as_str().to_string());
                }
            }
        }
    }
    wrappers
}

fn body_uses_param_fetch_only(f: &oxc_ast::ast::Function<'_>, body: &FunctionBody<'_>) -> bool {
    for p in &f.params.items {
        if let BindingPattern::BindingIdentifier(pid) = &p.pattern {
            let pname = pid.name.as_str();
            let mut v = ParamFetchOnlyVisitor {
                param: pname,
                saw_fetch_or_proxy: false,
                escaped: false,
            };
            v.visit_function_body(body);
            if v.saw_fetch_or_proxy && !v.escaped {
                return true;
            }
        }
    }
    false
}

struct ParamFetchOnlyVisitor<'a> {
    param: &'a str,
    saw_fetch_or_proxy: bool,
    escaped: bool,
}

impl<'a> Visit<'a> for ParamFetchOnlyVisitor<'_> {
    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&me.object) {
            if id.name.as_str() == self.param {
                if matches!(me.property.name.as_str(), "fetch" | "request") {
                    self.saw_fetch_or_proxy = true;
                    return;
                } else {
                    self.escaped = true;
                    return;
                }
            }
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_new_expression(&mut self, ne: &oxc_ast::ast::NewExpression<'a>) {
        if let Expression::Identifier(cid) = unwrap_parens(&ne.callee) {
            if cid.name.as_str() == "Proxy" {
                if let Some(a0) = ne.arguments.first().and_then(|a| a.as_expression()) {
                    if matches!(unwrap_parens(a0), Expression::Identifier(id) if id.name.as_str() == self.param)
                    {
                        self.saw_fetch_or_proxy = true;
                        for arg in ne.arguments.iter().skip(1) {
                            self.visit_argument(arg);
                        }
                        return;
                    }
                }
            }
        }
        walk::walk_new_expression(self, ne);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.param {
            self.escaped = true;
        }
    }
}

fn analyze_hono_apps(
    ctx: &AdapterContext<'_>,
    hono_classes: &FxHashSet<String>,
    hono_wrapper_fns: &FxHashSet<String>,
) -> HonoAnalysisResult {
    let prefix = pick_safe_prefix(ctx.source, "__ak_rh");
    let rt = HonoRuntimeRefs::with_prefix(&prefix);

    // Pass 0: Factory sub-routers
    let factory_sub_apps = extract_factory_sub_apps(ctx, hono_classes, hono_wrapper_fns, &rt);
    let fetch_wrappers = collect_fetch_only_wrappers(ctx.program);

    struct AppState {
        var_name: String,
        decl_stmt_idx: usize,
        init_start: usize,
        init_end: usize,
        strict_trailing_slash: bool,
        routes: Vec<RouteEntryIr>,
        on_error_handler: Option<String>,
        not_found_handler: Option<String>,
        reg_spans: Vec<(usize, usize)>,
        reg_stmt_indices: FxHashSet<usize>,
        used_runtime: BTreeSet<&'static str>,
        unsupported: bool,
        is_factory_alias: bool,
    }

    let mut apps: FxHashMap<String, AppState> = FxHashMap::default();
    let mut order: Vec<String> = Vec::new();
    let mut mounted_sub_names: FxHashSet<String> = FxHashSet::default();
    let mut export_default_aliases: FxHashSet<String> = FxHashSet::default();

    // Detect `export { entry_default as default }` alias variables
    for stmt in &ctx.program.body {
        if let Statement::ExportNamedDeclaration(exp) = stmt {
            for spec in &exp.specifiers {
                if spec.exported.name().as_str() == "default" {
                    export_default_aliases.insert(spec.local.name().as_str().to_string());
                }
            }
        }
    }

    // Pass 1: Collect top-level Hono apps (`new Hono(...)`, chained `new Hono().get(...)`, or `const sub = createSub()`)
    for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
        if let Statement::VariableDeclaration(decl) = stmt {
            if decl.declarations.len() == 1 {
                let d = &decl.declarations[0];
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    let var_name = id.name.as_str().to_string();
                    // Check `const sub = createSub()` (factory alias for multi-mount!)
                    if let Expression::CallExpression(fc) = unwrap_parens(init) {
                        if fc.arguments.is_empty() {
                            if let Expression::Identifier(fid) = unwrap_parens(&fc.callee) {
                                if let Some(fac) = factory_sub_apps.get(fid.name.as_str()) {
                                    let span = init.span();
                                    order.push(var_name.clone());
                                    apps.insert(
                                        var_name.clone(),
                                        AppState {
                                            var_name,
                                            decl_stmt_idx: stmt_idx,
                                            init_start: span.start as usize,
                                            init_end: span.end as usize,
                                            strict_trailing_slash: true,
                                            routes: fac.routes.clone(),
                                            on_error_handler: fac.on_error_handler.clone(),
                                            not_found_handler: None,
                                            reg_spans: Vec::new(),
                                            reg_stmt_indices: FxHashSet::default(),
                                            used_runtime: fac.used_runtime.clone(),
                                            unsupported: false,
                                            is_factory_alias: true,
                                        },
                                    );
                                    continue;
                                }
                            }
                        }
                    }

                    // Check `const app = new Hono(...)` or `const app = new Hono().get(...)`
                    if let Some((ne, init_calls)) = unwind_new_hono_chain(init, hono_classes) {
                        if let Some(strict) = extract_strict_option(ne) {
                            let span = init.span();
                            let mut routes = Vec::new();
                            let mut on_error = None;
                            let mut not_found = None;
                            let mut used_rt = BTreeSet::new();
                            let sub_snapshot: FxHashMap<
                                String,
                                (Vec<RouteEntryIr>, Option<String>, BTreeSet<&'static str>),
                            > = apps
                                .iter()
                                .filter(|(_, a)| !a.unsupported)
                                .map(|(k, a)| {
                                    (
                                        k.clone(),
                                        (
                                            a.routes.clone(),
                                            a.on_error_handler.clone(),
                                            a.used_runtime.clone(),
                                        ),
                                    )
                                })
                                .collect();
                            let ok = if init_calls.is_empty() {
                                true
                            } else {
                                apply_hono_calls(
                                    &init_calls,
                                    ctx.source,
                                    &rt,
                                    hono_wrapper_fns,
                                    "",
                                    &mut routes,
                                    &mut on_error,
                                    &mut not_found,
                                    &mut used_rt,
                                    &sub_snapshot,
                                    &factory_sub_apps,
                                    &mut mounted_sub_names,
                                )
                            };
                            order.push(var_name.clone());
                            apps.insert(
                                var_name.clone(),
                                AppState {
                                    var_name,
                                    decl_stmt_idx: stmt_idx,
                                    init_start: span.start as usize,
                                    init_end: span.end as usize,
                                    strict_trailing_slash: strict,
                                    routes,
                                    on_error_handler: on_error,
                                    not_found_handler: not_found,
                                    reg_spans: Vec::new(),
                                    reg_stmt_indices: FxHashSet::default(),
                                    used_runtime: used_rt,
                                    unsupported: !ok,
                                    is_factory_alias: false,
                                },
                            );
                            continue;
                        }
                    }
                }
            }
        }

        if let Statement::ExpressionStatement(es) = stmt {
            let mut calls: Vec<&CallExpression<'_>> = Vec::new();
            let mut cur = unwrap_parens(&es.expression);
            while let Expression::CallExpression(call) = cur {
                if let Some(me) = call.callee.as_member_expression() {
                    calls.push(call);
                    cur = unwrap_parens(me.object());
                } else {
                    break;
                }
            }
            if !calls.is_empty() {
                if let Expression::Identifier(root_id) = cur {
                    let root_name = root_id.name.as_str();
                    if apps.contains_key(root_name) {
                        let sub_snapshot: FxHashMap<
                            String,
                            (Vec<RouteEntryIr>, Option<String>, BTreeSet<&'static str>),
                        > = apps
                            .iter()
                            .filter(|(k, a)| k.as_str() != root_name && !a.unsupported)
                            .map(|(k, a)| {
                                (
                                    k.clone(),
                                    (
                                        a.routes.clone(),
                                        a.on_error_handler.clone(),
                                        a.used_runtime.clone(),
                                    ),
                                )
                            })
                            .collect();
                        let app = apps.get_mut(root_name).unwrap();
                        if !app.unsupported {
                            calls.reverse();
                            let ok = apply_hono_calls(
                                &calls,
                                ctx.source,
                                &rt,
                                hono_wrapper_fns,
                                "",
                                &mut app.routes,
                                &mut app.on_error_handler,
                                &mut app.not_found_handler,
                                &mut app.used_runtime,
                                &sub_snapshot,
                                &factory_sub_apps,
                                &mut mounted_sub_names,
                            );
                            if ok {
                                app.reg_spans.push((es.span.start as usize, es.span.end as usize));
                                app.reg_stmt_indices.insert(stmt_idx);
                            } else {
                                app.unsupported = true;
                            }
                        }
                    }
                }
            }
        }
    }

    // Pass 2: Lexical-shadowing-aware escape check (allowing `.fetch`, `.request`,
    // `export default app`, `entry_default = app`, `withSentry`/`Sentry.withSentry`, and parent `.route(..., sub)`!)
    let app_names: FxHashSet<String> = apps.keys().cloned().collect();
    let mut non_route_refs: FxHashSet<String> = FxHashSet::default();
    for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
        let mut checker = EscapeChecker {
            app_names: &app_names,
            fetch_wrappers: &fetch_wrappers,
            export_default_aliases: &export_default_aliases,
            scope: ScopeStack::new(),
            escaped: FxHashSet::default(),
            safe_fetch_used: FxHashSet::default(),
            inside_parent_route_arg: false,
        };
        checker.visit_statement(stmt);
        for esc_name in checker.escaped {
            if let Some(app) = apps.get_mut(&esc_name) {
                if app.decl_stmt_idx != stmt_idx && !app.reg_stmt_indices.contains(&stmt_idx) {
                    app.unsupported = true;
                }
            }
        }
        for used_name in checker.safe_fetch_used {
            if let Some(app) = apps.get(&used_name) {
                if app.decl_stmt_idx != stmt_idx && !app.reg_stmt_indices.contains(&stmt_idx) {
                    non_route_refs.insert(used_name);
                }
            }
        }
    }

    let mut compiled_apps = Vec::new();
    let mut mounted_only_apps = Vec::new();
    for name in order {
        if let Some(app) = apps.remove(&name) {
            if app.unsupported {
                continue;
            }
            if mounted_sub_names.contains(&name) && !non_route_refs.contains(&name) {
                mounted_only_apps.push(MountedOnlyApp {
                    init_start: app.init_start,
                    init_end: app.init_end,
                    reg_spans: app.reg_spans,
                });
                continue;
            }
            if !app.routes.is_empty() && !app.is_factory_alias {
                compiled_apps.push(AnalyzedHonoApp {
                    ir: HonoAppIr {
                        var_name: app.var_name,
                        routes: app.routes,
                        on_error_handler: app.on_error_handler,
                        not_found_handler: app.not_found_handler,
                        strict_trailing_slash: app.strict_trailing_slash,
                        track_route_meta: false,
                    },
                    init_start: app.init_start,
                    init_end: app.init_end,
                    reg_spans: app.reg_spans,
                    used_runtime: app.used_runtime,
                });
            }
        }
    }
    HonoAnalysisResult {
        apps: compiled_apps,
        mounted_only_apps,
    }
}

fn is_safe_wrapper_callee(callee: &Expression<'_>, fetch_wrappers: &FxHashSet<String>) -> bool {
    let c = unwrap_parens(callee);
    match c {
        Expression::Identifier(id) => fetch_wrappers.contains(id.name.as_str()),
        Expression::StaticMemberExpression(me) => {
            matches!(me.property.name.as_str(), "withSentry" | "instrument")
        }
        // `(0, Sentry.withSentry)(opts, app)`
        Expression::SequenceExpression(seq) => seq
            .expressions
            .last()
            .is_some_and(|last| is_safe_wrapper_callee(last, fetch_wrappers)),
        _ => false,
    }
}

struct EscapeChecker<'a> {
    app_names: &'a FxHashSet<String>,
    fetch_wrappers: &'a FxHashSet<String>,
    export_default_aliases: &'a FxHashSet<String>,
    scope: ScopeStack<'a>,
    escaped: FxHashSet<String>,
    safe_fetch_used: FxHashSet<String>,
    inside_parent_route_arg: bool,
}

fn push_binding_names_filtered<'a, F: Fn(&str) -> bool>(
    pat: &BindingPattern<'a>,
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push_if(id.name.as_str(), pred),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                push_binding_names_filtered(&prop.value, scope, pred);
            }
            if let Some(rest) = &obj.rest {
                push_binding_names_filtered(&rest.argument, scope, pred);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    push_binding_names_filtered(bp, scope, pred);
                }
            }
            if let Some(rest) = &arr.rest {
                push_binding_names_filtered(&rest.argument, scope, pred);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            push_binding_names_filtered(&assign.left, scope, pred);
        }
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

impl<'a> Visit<'a> for EscapeChecker<'a> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.app_names.contains(n);
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), &pred);
        }
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.app_names.contains(n);
        for p in &arrow.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(rest) = &arrow.params.rest {
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.app_names.contains(n);
        for s in &body.statements {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.app_names.contains(n);
        for s in &block.body {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_export_default_declaration(
        &mut self,
        it: &oxc_ast::ast::ExportDefaultDeclaration<'a>,
    ) {
        if let Some(expr) = it.declaration.as_expression() {
            if let Expression::Identifier(id) = unwrap_parens(expr) {
                let name = id.name.as_str();
                if self.app_names.contains(name) && !self.scope.is_shadowed(name) {
                    self.safe_fetch_used.insert(name.to_string());
                    return;
                }
            }
        }
        if let ExportDefaultDeclarationKind::Identifier(id) = &it.declaration {
            let name = id.name.as_str();
            if self.app_names.contains(name) && !self.scope.is_shadowed(name) {
                self.safe_fetch_used.insert(name.to_string());
                return;
            }
        }
        walk::walk_export_default_declaration(self, it);
    }

    fn visit_variable_declarator(&mut self, it: &oxc_ast::ast::VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&it.id, &it.init) {
            if self.export_default_aliases.contains(lhs.name.as_str()) {
                if let Expression::Identifier(rhs) = unwrap_parens(init) {
                    let name = rhs.name.as_str();
                    if self.app_names.contains(name) && !self.scope.is_shadowed(name) {
                        self.safe_fetch_used.insert(name.to_string());
                        return;
                    }
                }
            }
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // Safe `{ fetch }` wrapper call: `withSentry(opts, app)` / `Sentry.withSentry(opts, app)` / `instrument(app, opts)`
        if is_safe_wrapper_callee(&call.callee, self.fetch_wrappers) {
            for arg in &call.arguments {
                if let Some(e) = arg.as_expression() {
                    if let Expression::Identifier(id) = unwrap_parens(e) {
                        let name = id.name.as_str();
                        if self.app_names.contains(name) && !self.scope.is_shadowed(name) {
                            self.safe_fetch_used.insert(name.to_string());
                            continue;
                        }
                    }
                }
                self.visit_argument(arg);
            }
            return;
        }

        // Safe `parentApp.route("/prefix", subApp)` mount
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
            if me.property.name.as_str() == "route" && call.arguments.len() == 2 {
                if let Expression::Identifier(pid) = unwrap_parens(&me.object) {
                    if self.app_names.contains(pid.name.as_str()) {
                        let prev = self.inside_parent_route_arg;
                        self.inside_parent_route_arg = true;
                        walk::walk_call_expression(self, call);
                        self.inside_parent_route_arg = prev;
                        return;
                    }
                }
            }
        }

        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&it.object) {
            let name = id.name.as_str();
            if self.app_names.contains(name)
                && !self.scope.is_shadowed(name)
                && matches!(it.property.name.as_str(), "fetch" | "request")
            {
                self.safe_fetch_used.insert(name.to_string());
                return;
            }
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.app_names.contains(name) && !self.scope.is_shadowed(name) {
            if self.inside_parent_route_arg {
                return;
            }
            self.escaped.insert(name.to_string());
        }
    }
}

fn collect_binding_names(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    collect_binding_names(bp, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_names(&assign.left, out);
        }
    }
}

/// Scalarize a route handler `(c) => ...` or `async (c) => { ... }` by rewriting all
/// `c.json(...)`, `c.text(...)`, `c.req.param(...)`, `c.req.query(...)`, `c.req.json()`, etc.
/// into direct `__ak_req` / `__ak_param_*` / inline runtime expressions (zero `_HonoCtx` allocation!).
fn scalarize_handler(
    expr: &Expression<'_>,
    source: &str,
    rt: &HonoRuntimeRefs,
    used_runtime: &mut BTreeSet<&'static str>,
    param_names: &[String],
) -> Option<CompiledHandlerIr> {
    let u = unwrap_parens(expr);
    let raw_span = u.span();
    let raw_fn_source = source[raw_span.start as usize..raw_span.end as usize].to_string();

    enum BodyKind<'a> {
        Block(&'a oxc_ast::ast::FunctionBody<'a>),
        Expr(&'a Expression<'a>),
    }

    let (is_async, params, body_kind) = match u {
        Expression::ArrowFunctionExpression(arrow) => {
            let bk = match &arrow.body {
                ArrowFunctionBody::FunctionBody(fb) => BodyKind::Block(fb.as_ref()),
                other => BodyKind::Expr(other.as_expression()?),
            };
            (arrow.r#async, &arrow.params, bk)
        }
        Expression::FunctionExpression(func) => {
            let body = func.body.as_deref()?;
            (func.r#async, &func.params, BodyKind::Block(body))
        }
        _ => return None,
    };

    if params.rest.is_some() || params.items.len() > 1 {
        return None;
    }

    if params.items.is_empty() {
        let raw_body = match body_kind {
            BodyKind::Block(fb) => {
                source[fb.span.start as usize + 1..fb.span.end as usize - 1].to_string()
            }
            BodyKind::Expr(e) => {
                let s = e.span();
                format!("return {};", &source[s.start as usize..s.end as usize])
            }
        };
        return Some(CompiledHandlerIr {
            raw_fn_source,
            scalar_body_js: Some(raw_body),
            scalar_is_async: is_async,
            scalar_uses_query: false,
            needs_full_ctx: false,
            validator: None,
        });
    }

    let BindingPattern::BindingIdentifier(p0) = &params.items[0].pattern else {
        return None;
    };
    let ctx_param = p0.name.as_str().to_string();

    let mut param_index: FxHashMap<String, usize> = FxHashMap::default();
    for (pi, pn) in param_names.iter().enumerate() {
        param_index.insert(pn.clone(), pi);
    }

    let mut scalarizer = CtxScalarizer {
        source,
        ctx_param: &ctx_param,
        rt,
        param_index: &param_index,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        used_runtime: BTreeSet::new(),
        uses_query: false,
        failed: false,
    };
    let (slice_start, slice_end, prefix_return) = match body_kind {
        BodyKind::Block(fb) => {
            scalarizer.visit_function_body(fb);
            (fb.span.start as usize + 1, fb.span.end as usize - 1, false)
        }
        BodyKind::Expr(e) => {
            scalarizer.visit_expression(e);
            let s = e.span();
            (s.start as usize, s.end as usize, true)
        }
    };
    if scalarizer.failed {
        return None;
    }

    used_runtime.extend(scalarizer.used_runtime);

    let rel_edits: Vec<TextEdit> = scalarizer
        .edits
        .into_iter()
        .filter(|e| e.start >= slice_start && e.end <= slice_end)
        .map(|e| TextEdit::new(e.start - slice_start, e.end - slice_start, e.replacement))
        .collect();
    let rewritten = apply_text_edits(&source[slice_start..slice_end], &rel_edits);
    let scalar_body = if prefix_return {
        format!("return {rewritten};")
    } else {
        rewritten
    };

    Some(CompiledHandlerIr {
        raw_fn_source,
        scalar_body_js: Some(scalar_body),
        scalar_is_async: is_async,
        scalar_uses_query: scalarizer.uses_query,
        needs_full_ctx: false,
        validator: None,
    })
}

struct CtxScalarizer<'a> {
    source: &'a str,
    ctx_param: &'a str,
    rt: &'a HonoRuntimeRefs,
    param_index: &'a FxHashMap<String, usize>,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    used_runtime: BTreeSet<&'static str>,
    uses_query: bool,
    failed: bool,
}

impl<'a> CtxScalarizer<'a> {
    fn render_arg(&mut self, arg: &Argument<'a>) -> String {
        let s = arg.span();
        let a_start = s.start as usize;
        let a_end = s.end as usize;
        let edit_checkpoint = self.edits.len();
        self.visit_argument(arg);
        let inner: Vec<TextEdit> = self
            .edits
            .drain(edit_checkpoint..)
            .filter(|e| e.start >= a_start && e.end <= a_end)
            .map(|e| TextEdit::new(e.start - a_start, e.end - a_start, e.replacement))
            .collect();
        apply_text_edits(&self.source[a_start..a_end], &inner)
    }

    fn is_ctx_ident(&self, expr: &Expression<'_>) -> bool {
        matches!(unwrap_parens(expr), Expression::Identifier(id) if id.name.as_str() == self.ctx_param && !self.scope.is_shadowed(self.ctx_param))
    }

    fn is_ctx_req(&self, expr: &Expression<'_>) -> bool {
        if let Expression::StaticMemberExpression(me) = unwrap_parens(expr) {
            return me.property.name.as_str() == "req" && self.is_ctx_ident(&me.object);
        }
        false
    }
}

impl<'a> Visit<'a> for CtxScalarizer<'a> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if self.failed {
            return;
        }
        let mark = self.scope.mark();
        let pred = |n: &str| n == self.ctx_param;
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if self.failed {
            return;
        }
        let mark = self.scope.mark();
        let pred = |n: &str| n == self.ctx_param;
        for p in &arrow.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(rest) = &arrow.params.rest {
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        if self.failed {
            return;
        }
        // R10-18: Track local const/let/var/function/class declarations inside function bodies!
        let mark = self.scope.mark();
        let pred = |n: &str| n == self.ctx_param;
        for s in &body.statements {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        if self.failed {
            return;
        }
        let mark = self.scope.mark();
        let pred = |n: &str| n == self.ctx_param;
        for s in &block.body {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        if self.failed {
            return;
        }
        let mark = self.scope.mark();
        let pred = |n: &str| n == self.ctx_param;
        if let Some(p) = &clause.param {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        if self.failed {
            return;
        }
        let mark = self.scope.mark();
        let pred = |n: &str| n == self.ctx_param;
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        if self.failed {
            return;
        }
        let mark = self.scope.mark();
        let pred = |n: &str| n == self.ctx_param;
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        if self.failed {
            return;
        }
        let mark = self.scope.mark();
        let pred = |n: &str| n == self.ctx_param;
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.failed {
            return;
        }
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
            let method = me.property.name.as_str();
            if self.is_ctx_ident(&me.object) {
                let rendered_args: Vec<String> =
                    call.arguments.iter().map(|a| self.render_arg(a)).collect();
                if self.failed {
                    return;
                }
                let args_s = rendered_args.join(", ");
                let repl = match method {
                    "json" => {
                        self.used_runtime.insert("json");
                        format!("{}({args_s})", self.rt.json)
                    }
                    "text" => {
                        self.used_runtime.insert("text");
                        format!("{}({args_s})", self.rt.text)
                    }
                    "html" => {
                        self.used_runtime.insert("html");
                        format!("{}({args_s})", self.rt.html)
                    }
                    "redirect" => {
                        self.used_runtime.insert("redirect");
                        format!("{}({args_s})", self.rt.redirect)
                    }
                    "notFound" => {
                        self.used_runtime.insert("not_found");
                        format!("{}()", self.rt.not_found)
                    }
                    _ => {
                        self.failed = true;
                        return;
                    }
                };
                self.edits.push(TextEdit::new(
                    call.span.start as usize,
                    call.span.end as usize,
                    repl,
                ));
                return;
            }

            if self.is_ctx_req(&me.object) {
                let repl = match method {
                    "param" if call.arguments.len() == 1 => {
                        let Some(e) = call.arguments[0].as_expression() else {
                            self.failed = true;
                            return;
                        };
                        let Some(pname) = get_static_string(e) else {
                            self.failed = true;
                            return;
                        };
                        // R10-16 & R10-17: Unknown param -> `undefined`; known param -> indexed `__ak_pm_{idx}`!
                        match self.param_index.get(&pname) {
                            Some(&idx) => format!("__ak_pm_{idx}"),
                            None => "undefined".to_string(),
                        }
                    }
                    "query" => {
                        self.used_runtime.insert("query");
                        self.uses_query = true;
                        let rendered: Vec<String> =
                            call.arguments.iter().map(|a| self.render_arg(a)).collect();
                        if rendered.is_empty() {
                            format!("{}(__ak_req.url)", self.rt.query)
                        } else {
                            format!("{}(__ak_req.url, {})", self.rt.query, rendered.join(", "))
                        }
                    }
                    "json" if call.arguments.is_empty() => "__ak_req.json()".to_string(),
                    "text" if call.arguments.is_empty() => "__ak_req.text()".to_string(),
                    "arrayBuffer" if call.arguments.is_empty() => {
                        "__ak_req.arrayBuffer()".to_string()
                    }
                    "blob" if call.arguments.is_empty() => "__ak_req.blob()".to_string(),
                    "header" if call.arguments.len() == 1 => {
                        let a = self.render_arg(&call.arguments[0]);
                        format!("(__ak_req.headers.get({a}) ?? undefined)")
                    }
                    _ => {
                        self.failed = true;
                        return;
                    }
                };
                self.edits.push(TextEdit::new(
                    call.span.start as usize,
                    call.span.end as usize,
                    repl,
                ));
                return;
            }
        }

        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if self.failed {
            return;
        }
        if self.is_ctx_req(&me.object) {
            let repl = match me.property.name.as_str() {
                "url" => "__ak_req.url",
                "method" => "__ak_req.method",
                "raw" => "__ak_req",
                _ => {
                    self.failed = true;
                    return;
                }
            };
            self.edits.push(TextEdit::new(
                me.span.start as usize,
                me.span.end as usize,
                repl,
            ));
            return;
        }
        if self.is_ctx_ident(&me.object) {
            let repl = match me.property.name.as_str() {
                "env" => "__ak_env",
                "executionCtx" => "__ak_ctx",
                _ => {
                    self.failed = true;
                    return;
                }
            };
            self.edits.push(TextEdit::new(
                me.span.start as usize,
                me.span.end as usize,
                repl,
            ));
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.ctx_param && !self.scope.is_shadowed(self.ctx_param) {
            self.failed = true;
        }
    }
}
