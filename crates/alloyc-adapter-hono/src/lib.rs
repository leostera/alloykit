use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter};
use alloyc_air::{
    emit_hono_fetch, parse_hono_path, CompiledHandlerIr, HonoAppIr, HonoRuntimeRefs, HttpMethod,
    RouteEntryIr,
};
use alloyc_mir::{apply_text_edits, pick_safe_prefix, TextEdit};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, BindingPattern, CallExpression, Expression, MemberExpression,
    Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;

/// Pure-Rust post-bundle Hono v4/v5 compiler adapter.
pub struct HonoAdapter;

impl BundleAdapter for HonoAdapter {
    fn name(&self) -> &'static str {
        "hono"
    }

    fn pre_normalize(&self, ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        let hono_classes = detect_hono_classes(ctx);
        if hono_classes.is_empty() {
            return Vec::new();
        }
        compute_unfold_edits(ctx, &hono_classes)
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let hono_classes = detect_hono_classes(ctx);
        if hono_classes.is_empty() {
            return AdapterResult::default();
        }

        let apps = analyze_hono_apps(ctx, &hono_classes);
        if apps.is_empty() {
            return AdapterResult::default();
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_rh");
        let rt_refs = HonoRuntimeRefs::with_prefix(&prefix);

        let mut edits = Vec::new();
        let mut all_used: BTreeSet<&'static str> = BTreeSet::new();
        let mut runtime_decls = String::new();
        let mut compiled = 0usize;

        for (idx, app) in apps.iter().enumerate() {
            let fn_name = format!("{prefix}_fetch_{idx}");
            let emitted = emit_hono_fetch(&app.ir, &fn_name, &rt_refs, &app.used_runtime, ctx.target);
            all_used.extend(emitted.used_runtime.iter().copied());
            runtime_decls = emitted.runtime_decls;

            edits.push(TextEdit::new(
                app.init_start,
                app.init_end,
                format!(
                    "(() => {{\n{}\nreturn {}({});\n}})()",
                    emitted.fetch_fn_decl, rt_refs.make_app, fn_name
                ),
            ));
            for &(s, e) in &app.reg_spans {
                edits.push(TextEdit::delete(s, e));
            }
            compiled += 1;
        }

        if compiled == 0 {
            return AdapterResult::default();
        }

        // Re-emit combined minimal runtime covering all compiled apps once at offset 0
        if apps.len() > 1 {
            let dummy = HonoAppIr {
                var_name: String::new(),
                routes: Vec::new(),
            };
            runtime_decls = emit_hono_fetch(&dummy, "__unused", &rt_refs, &all_used, ctx.target).runtime_decls;
        }
        if !runtime_decls.is_empty() {
            edits.push(TextEdit::insert(0, format!("{runtime_decls}\n")));
        }

        let mut erased = FxHashSet::default();
        erased.insert("hono".to_string());
        AdapterResult {
            edits,
            compiled_sites: compiled,
            erased_packages: erased,
        }
    }
}

/// Detect bundled `Hono` / `HonoBase` class identifier names via SourceMap V3 provenance
/// AND structural AST fingerprinting (`SmartRouter` / `HonoBase` inheritance chain).
fn detect_hono_classes(ctx: &AdapterContext<'_>) -> FxHashSet<String> {
    let mut hono_classes = FxHashSet::default();
    let mut router_names = FxHashSet::default();
    let mut hono_base_names = FxHashSet::default();
    let mut class_infos: Vec<(String, String, Option<String>)> = Vec::new();

    for stmt in &ctx.program.body {
        match stmt {
            Statement::VariableDeclaration(decl) => {
                for d in &decl.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let name = id.name.as_str().to_string();
                    if let Some(prov) = ctx.provenance {
                        if let Some((pkg, orig)) = prov.lookup_symbol(id.span.start as usize) {
                            if pkg == "hono" && matches!(orig, Some("Hono" | "HonoBase")) {
                                hono_classes.insert(name.clone());
                            }
                        }
                    }
                    if let Some(init) = &d.init {
                        let span = init.span();
                        let text = &ctx.source[span.start as usize..span.end as usize];
                        if text.contains("\"SmartRouter\"")
                            || text.contains("`SmartRouter`")
                            || text.contains("'SmartRouter'")
                        {
                            router_names.insert(name.clone());
                        }
                        if text.contains("notFoundHandler")
                            && text.contains("errorHandler")
                            && text.contains("dispatch")
                        {
                            hono_base_names.insert(name.clone());
                        }
                        if let Expression::ClassExpression(cls) = unwrap_parens(init) {
                            let super_name = cls.heritage.as_ref().and_then(|h| {
                                if let Expression::Identifier(id) = unwrap_parens(&h.expression) {
                                    Some(id.name.as_str().to_string())
                                } else {
                                    None
                                }
                            });
                            class_infos.push((name, text.to_string(), super_name));
                        }
                    }
                }
            }
            Statement::ClassDeclaration(cls) => {
                if let Some(id) = &cls.id {
                    let name = id.name.as_str().to_string();
                    let span = cls.span;
                    let text = &ctx.source[span.start as usize..span.end as usize];
                    if text.contains("\"SmartRouter\"")
                        || text.contains("`SmartRouter`")
                        || text.contains("'SmartRouter'")
                    {
                        router_names.insert(name.clone());
                    }
                    if text.contains("notFoundHandler")
                        && text.contains("errorHandler")
                        && text.contains("dispatch")
                    {
                        hono_base_names.insert(name.clone());
                    }
                    let super_name = cls.heritage.as_ref().and_then(|h| {
                        if let Expression::Identifier(id) = unwrap_parens(&h.expression) {
                            Some(id.name.as_str().to_string())
                        } else {
                            None
                        }
                    });
                    class_infos.push((name, text.to_string(), super_name));
                }
            }
            _ => {}
        }
    }

    // Any class instantiating `new <SmartRouter>` is a Hono / HonoBase class
    for (name, text, _) in &class_infos {
        for rn in &router_names {
            let needle = format!("new {rn}");
            if text.contains(&needle) {
                hono_classes.insert(name.clone());
                hono_base_names.insert(name.clone());
            }
        }
    }
    // Any class extending a HonoBase class is a Hono class
    for (name, _, super_name) in &class_infos {
        if let Some(sn) = super_name {
            if hono_base_names.contains(sn) || hono_classes.contains(sn) {
                hono_classes.insert(name.clone());
            }
        }
    }

    hono_classes
}

fn unwrap_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn get_static_string(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(ToString::to_string),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(ToString::to_string),
        _ => None,
    }
}

/// Unfold minified multi-declarator `var ..., Xr = new Io, ...` and comma-chained
/// `kc.get(...), kc.post(...);` statements into individual statements.
fn compute_unfold_edits(ctx: &AdapterContext<'_>, hono_classes: &FxHashSet<String>) -> Vec<TextEdit> {
    let mut edits = Vec::new();
    let mut app_names = FxHashSet::default();

    for stmt in &ctx.program.body {
        if let Statement::VariableDeclaration(decl) = stmt {
            let mut has_hono = false;
            for d in &decl.declarations {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    if let Expression::NewExpression(ne) = unwrap_parens(init) {
                        if let Expression::Identifier(callee) = unwrap_parens(&ne.callee) {
                            if hono_classes.contains(callee.name.as_str()) {
                                app_names.insert(id.name.as_str().to_string());
                                has_hono = true;
                            }
                        }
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
    }

    if app_names.is_empty() {
        return edits;
    }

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

    edits
}

struct AnalyzedHonoApp {
    ir: HonoAppIr,
    init_start: usize,
    init_end: usize,
    reg_spans: Vec<(usize, usize)>,
    used_runtime: BTreeSet<&'static str>,
}

fn analyze_hono_apps(
    ctx: &AdapterContext<'_>,
    hono_classes: &FxHashSet<String>,
) -> Vec<AnalyzedHonoApp> {
    let prefix = pick_safe_prefix(ctx.source, "__ak_rh");
    let rt = HonoRuntimeRefs::with_prefix(&prefix);

    struct AppState {
        var_name: String,
        decl_stmt_idx: usize,
        init_start: usize,
        init_end: usize,
        routes: Vec<RouteEntryIr>,
        reg_spans: Vec<(usize, usize)>,
        reg_stmt_indices: FxHashSet<usize>,
        used_runtime: BTreeSet<&'static str>,
        unsupported: bool,
    }

    let mut apps: FxHashMap<String, AppState> = FxHashMap::default();
    let mut order: Vec<String> = Vec::new();

    // Pass 1: Collect top-level `const/let/var app = new <HonoClass>()` and route registrations
    for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
        if let Statement::VariableDeclaration(decl) = stmt {
            if decl.declarations.len() == 1 {
                let d = &decl.declarations[0];
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    if let Expression::NewExpression(ne) = unwrap_parens(init) {
                        if ne.arguments.is_empty() {
                            if let Expression::Identifier(callee) = unwrap_parens(&ne.callee) {
                                if hono_classes.contains(callee.name.as_str()) {
                                    let var_name = id.name.as_str().to_string();
                                    let span = init.span();
                                    order.push(var_name.clone());
                                    apps.insert(
                                        var_name.clone(),
                                        AppState {
                                            var_name,
                                            decl_stmt_idx: stmt_idx,
                                            init_start: span.start as usize,
                                            init_end: span.end as usize,
                                            routes: Vec::new(),
                                            reg_spans: Vec::new(),
                                            reg_stmt_indices: FxHashSet::default(),
                                            used_runtime: BTreeSet::new(),
                                            unsupported: false,
                                        },
                                    );
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Statement::ExpressionStatement(es) = stmt {
            // Unwind chained `app.get(...).post(...)`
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
                    if let Some(app) = apps.get_mut(root_id.name.as_str()) {
                        if app.unsupported {
                            continue;
                        }
                        calls.reverse();
                        for call in calls {
                            let Some(method_name) = call
                                .callee
                                .as_member_expression()
                                .and_then(MemberExpression::static_property_name)
                                .and_then(|s| s.as_str())
                            else {
                                app.unsupported = true;
                                break;
                            };
                            let Some(http_method) = HttpMethod::from_hono_method(method_name) else {
                                app.unsupported = true;
                                break;
                            };
                            if call.arguments.len() != 2 {
                                app.unsupported = true;
                                break;
                            }
                            let Some(path_expr) = call.arguments[0].as_expression() else {
                                app.unsupported = true;
                                break;
                            };
                            let Some(path_str) = get_static_string(path_expr) else {
                                app.unsupported = true;
                                break;
                            };
                            let Some(handler_expr) = call.arguments[1].as_expression() else {
                                app.unsupported = true;
                                break;
                            };

                            let parsed_path = parse_hono_path(&path_str);
                            let Some(handler_ir) = scalarize_handler(
                                handler_expr,
                                ctx.source,
                                &rt,
                                &mut app.used_runtime,
                            ) else {
                                app.unsupported = true;
                                break;
                            };
                            app.routes.push(RouteEntryIr {
                                method: http_method,
                                path: parsed_path,
                                handler: handler_ir,
                            });
                        }
                        if !app.unsupported {
                            app.reg_spans.push((es.span.start as usize, es.span.end as usize));
                            app.reg_stmt_indices.insert(stmt_idx);
                        }
                    }
                }
            }
        }
    }

    // Pass 2: Lexical-shadowing-aware escape check (only `app.fetch` / `app.request` allowed!)
    let app_names: FxHashSet<String> = apps.keys().cloned().collect();
    for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
        let mut checker = EscapeChecker {
            app_names: &app_names,
            shadowed: FxHashSet::default(),
            escaped: FxHashSet::default(),
        };
        // Skip each app's own decl and registration statements when checking THAT app
        checker.visit_statement(stmt);
        for esc_name in checker.escaped {
            if let Some(app) = apps.get_mut(&esc_name) {
                if app.decl_stmt_idx != stmt_idx && !app.reg_stmt_indices.contains(&stmt_idx) {
                    app.unsupported = true;
                }
            }
        }
    }

    let mut out = Vec::new();
    for name in order {
        if let Some(app) = apps.remove(&name) {
            if !app.unsupported && !app.routes.is_empty() {
                out.push(AnalyzedHonoApp {
                    ir: HonoAppIr {
                        var_name: app.var_name,
                        routes: app.routes,
                    },
                    init_start: app.init_start,
                    init_end: app.init_end,
                    reg_spans: app.reg_spans,
                    used_runtime: app.used_runtime,
                });
            }
        }
    }
    out
}

/// Shadowing-aware escape detector: marks an app escaped if referenced anywhere
/// outside `<app>.fetch` or `<app>.request` (respecting parameter/local shadowing
/// like HonoBase's `route(path, app)`!).
struct EscapeChecker<'a> {
    app_names: &'a FxHashSet<String>,
    shadowed: FxHashSet<String>,
    escaped: FxHashSet<String>,
}

impl<'a> Visit<'a> for EscapeChecker<'_> {
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let prev = self.shadowed.clone();
        if let Some(id) = &func.id {
            self.shadowed.insert(id.name.as_str().to_string());
        }
        for p in &func.params.items {
            collect_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &func.params.rest {
            collect_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        walk::walk_function(self, func, flags);
        self.shadowed = prev;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let prev = self.shadowed.clone();
        for p in &arrow.params.items {
            collect_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &arrow.params.rest {
            collect_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed = prev;
    }

    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&it.object) {
            let name = id.name.as_str();
            if self.app_names.contains(name)
                && !self.shadowed.contains(name)
                && matches!(it.property.name.as_str(), "fetch" | "request")
            {
                return; // Safe `app.fetch` / `app.request` access!
            }
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.app_names.contains(name) && !self.shadowed.contains(name) {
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
            BodyKind::Block(fb) => source[fb.span.start as usize + 1..fb.span.end as usize - 1].to_string(),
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
        });
    }

    let BindingPattern::BindingIdentifier(p0) = &params.items[0].pattern else {
        return None;
    };
    let ctx_param = p0.name.as_str().to_string();

    let mut scalarizer = CtxScalarizer {
        source,
        ctx_param: &ctx_param,
        rt,
        shadowed: FxHashSet::default(),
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
    })
}

struct CtxScalarizer<'a> {
    source: &'a str,
    ctx_param: &'a str,
    rt: &'a HonoRuntimeRefs,
    shadowed: FxHashSet<String>,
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
        matches!(unwrap_parens(expr), Expression::Identifier(id) if id.name.as_str() == self.ctx_param && !self.shadowed.contains(self.ctx_param))
    }

    fn is_ctx_req(&self, expr: &Expression<'_>) -> bool {
        if let Expression::StaticMemberExpression(me) = unwrap_parens(expr) {
            return me.property.name.as_str() == "req" && self.is_ctx_ident(&me.object);
        }
        false
    }
}

impl<'a> Visit<'a> for CtxScalarizer<'a> {
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if self.failed {
            return;
        }
        let prev = self.shadowed.clone();
        for p in &func.params.items {
            collect_binding_names(&p.pattern, &mut self.shadowed);
        }
        walk::walk_function(self, func, flags);
        self.shadowed = prev;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        if self.failed {
            return;
        }
        let prev = self.shadowed.clone();
        for p in &arrow.params.items {
            collect_binding_names(&p.pattern, &mut self.shadowed);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed = prev;
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.failed {
            return;
        }
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
            let method = me.property.name.as_str();
            // 1. c.json(...) / c.text(...) / c.html(...) / c.redirect(...) / c.notFound()
            if self.is_ctx_ident(&me.object) {
                let rendered_args: Vec<String> = call.arguments.iter().map(|a| self.render_arg(a)).collect();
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
                self.edits.push(TextEdit::new(call.span.start as usize, call.span.end as usize, repl));
                return;
            }

            // 2. c.req.param("id") / c.req.query("k") / c.req.json() / c.req.text() / c.req.header("h")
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
                        format!("__ak_param_{pname}")
                    }
                    "query" => {
                        self.used_runtime.insert("query");
                        self.uses_query = true;
                        let rendered: Vec<String> = call.arguments.iter().map(|a| self.render_arg(a)).collect();
                        if rendered.is_empty() {
                            format!("{}(__ak_req.url)", self.rt.query)
                        } else {
                            format!("{}(__ak_req.url, {})", self.rt.query, rendered.join(", "))
                        }
                    }
                    "json" if call.arguments.is_empty() => "__ak_req.json()".to_string(),
                    "text" if call.arguments.is_empty() => "__ak_req.text()".to_string(),
                    "arrayBuffer" if call.arguments.is_empty() => "__ak_req.arrayBuffer()".to_string(),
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
                self.edits.push(TextEdit::new(call.span.start as usize, call.span.end as usize, repl));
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
            self.edits.push(TextEdit::new(me.span.start as usize, me.span.end as usize, repl));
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
            self.edits.push(TextEdit::new(me.span.start as usize, me.span.end as usize, repl));
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.ctx_param && !self.shadowed.contains(self.ctx_param) {
            // Bare `c` escaped to unknown expression -> fall back cleanly!
            self.failed = true;
        }
    }
}
