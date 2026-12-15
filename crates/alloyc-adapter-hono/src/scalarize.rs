use crate::ir::{CompiledHandlerIr, HonoRuntimeRefs};
use crate::jsx_ssr::{try_compile_hono_html_arg, HonoJsxEnv};
use crate::{
    get_static_string, push_binding_names_filtered, push_stmt_decl_names_filtered, unwrap_parens,
};
use alloyc_mir::{apply_text_edits, try_eval_static_json, ScopeStack, TextEdit};
use oxc_ast::ast::{Argument, ArrowFunctionBody, BindingPattern, CallExpression, Expression};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;

/// Evaluate a static JSON-serializable AST literal to its exact `JSON.stringify` output string,
/// preserving ECMA-262 `OrdinaryOwnPropertyKeys` order (ascending canonical uint32 array indices
/// followed by string keys in declaration order) rather than `serde_json::Map` alphabetical order.
fn try_eval_static_json_text(expr: &Expression<'_>) -> Option<String> {
    use oxc_ast::ast::{ObjectPropertyKind, PropertyKey};
    use rustc_hash::FxHashSet;

    match unwrap_parens(expr) {
        Expression::ObjectExpression(obj) => {
            let mut idx_props: Vec<(u32, String, String)> = Vec::new();
            let mut str_props: Vec<(String, String)> = Vec::new();
            let mut seen = FxHashSet::default();
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                if p.shorthand {
                    return None;
                }
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
                    PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                    PropertyKey::NumericLiteral(n) => {
                        let val = try_eval_static_json(&p.value)?;
                        let _ = val;
                        if n.value.is_finite() && n.value.fract() == 0.0 && n.value >= 0.0 {
                            format!("{}", n.value as u64)
                        } else {
                            return None;
                        }
                    }
                    _ => return None,
                };
                if key == "__proto__" || !seen.insert(key.clone()) {
                    return None;
                }
                let val_json = try_eval_static_json_text(&p.value)?;
                if let Ok(idx) = key.parse::<u32>()
                    && idx < u32::MAX
                    && idx.to_string() == key
                {
                    idx_props.push((idx, key, val_json));
                } else {
                    str_props.push((key, val_json));
                }
            }
            idx_props.sort_by_key(|(idx, _, _)| *idx);
            let mut out = String::from("{");
            let mut first = true;
            for (_, k, v) in idx_props
                .into_iter()
                .map(|(i, k, v)| (Some(i), k, v))
                .chain(str_props.into_iter().map(|(k, v)| (None, k, v)))
            {
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&serde_json::to_string(&k).ok()?);
                out.push(':');
                out.push_str(&v);
            }
            out.push('}');
            Some(out)
        }
        Expression::ArrayExpression(arr) => {
            let mut out = String::from("[");
            for (i, el) in arr.elements.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let e = el.as_expression()?;
                out.push_str(&try_eval_static_json_text(e)?);
            }
            out.push(']');
            Some(out)
        }
        other => {
            let val = try_eval_static_json(other)?;
            serde_json::to_string(&val).ok()
        }
    }
}

fn try_eval_static_http_status(expr: &Expression<'_>) -> Option<u16> {
    let Expression::NumericLiteral(n) = unwrap_parens(expr) else {
        return None;
    };
    if n.value.is_finite() && n.value.fract() == 0.0 && (200.0..=599.0).contains(&n.value) {
        Some(n.value as u16)
    } else {
        None
    }
}

/// Scalarize a route handler `(c) => ...` or `async (c) => { ... }` by rewriting all
/// `c.json(...)`, `c.text(...)`, `c.req.param(...)`, `c.req.query(...)`, `c.req.json()`, etc.
/// into direct `__ak_req` / `__ak_pm_*` / inline runtime expressions (zero `_HonoCtx` allocation!).
pub(crate) fn scalarize_handler<'a>(
    expr: &'a Expression<'a>,
    source: &'a str,
    rt: &'a HonoRuntimeRefs,
    jsx_env: &'a HonoJsxEnv<'a>,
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
        let (raw_body, scalar_expr_js) = match body_kind {
            BodyKind::Block(fb) => (
                source[fb.span.start as usize + 1..fb.span.end as usize - 1].to_string(),
                None,
            ),
            BodyKind::Expr(e) => {
                let s = e.span();
                let expr_s = source[s.start as usize..s.end as usize].to_string();
                (
                    format!("return {expr_s};"),
                    if !is_async { Some(expr_s) } else { None },
                )
            }
        };
        return Some(CompiledHandlerIr {
            raw_fn_source,
            scalar_body_js: Some(raw_body),
            scalar_expr_js,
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
        param_index.entry(pn.clone()).or_insert(pi);
    }

    let mut scalarizer = CtxScalarizer {
        source,
        ctx_param: &ctx_param,
        rt,
        jsx_env,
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
    let (scalar_body, scalar_expr_js) = if prefix_return {
        (
            format!("return {rewritten};"),
            if !is_async { Some(rewritten) } else { None },
        )
    } else {
        (rewritten, None)
    };

    Some(CompiledHandlerIr {
        raw_fn_source,
        scalar_body_js: Some(scalar_body),
        scalar_expr_js,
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
    jsx_env: &'a HonoJsxEnv<'a>,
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

    fn render_expr_opt(&mut self, expr: &Expression<'a>) -> Option<String> {
        let s = expr.span();
        let a_start = s.start as usize;
        let a_end = s.end as usize;
        let edit_checkpoint = self.edits.len();
        let prev_failed = self.failed;
        self.visit_expression(expr);
        if self.failed {
            self.edits.truncate(edit_checkpoint);
            self.failed = prev_failed;
            return None;
        }
        let inner: Vec<TextEdit> = self
            .edits
            .drain(edit_checkpoint..)
            .filter(|e| e.start >= a_start && e.end <= a_end)
            .map(|e| TextEdit::new(e.start - a_start, e.end - a_start, e.replacement))
            .collect();
        Some(apply_text_edits(&self.source[a_start..a_end], &inner))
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
                // Fast-path: pre-serialize static JSON literals (`c.json({ ok: true })` / `c.json({ ok: true }, 201)`)
                // at compile time — zero runtime JSON.stringify and zero object literal allocation!
                if method == "json"
                    && matches!(call.arguments.len(), 1 | 2)
                    && let Some(arg0) = call.arguments[0].as_expression()
                    && let Some(json_text) = try_eval_static_json_text(arg0)
                {
                    let status_opt = if call.arguments.len() == 2 {
                        call.arguments[1]
                            .as_expression()
                            .and_then(try_eval_static_http_status)
                    } else {
                        Some(200)
                    };
                    if let Some(st) = status_opt {
                        self.used_runtime.insert("json_hdrs");
                        let lit = serde_json::to_string(&json_text).unwrap();
                        let repl = if st == 200 {
                            format!("new Response({lit},{}_GI())", self.rt.json)
                        } else {
                            format!("new Response({lit},{{status:{st},headers:{}_GH()}})", self.rt.json)
                        };
                        self.edits.push(TextEdit::new(
                            call.span.start as usize,
                            call.span.end as usize,
                            repl,
                        ));
                        return;
                    }
                }

                // Fast-path: 1-arg `c.text(s)` without status/headers returns bare `new Response(s)`
                // matching Hono v5's fast path with zero helper-call overhead!
                if method == "text"
                    && call.arguments.len() == 1
                    && call.arguments[0].as_expression().is_some()
                {
                    let a0 = self.render_arg(&call.arguments[0]);
                    if self.failed {
                        return;
                    }
                    self.edits.push(TextEdit::new(
                        call.span.start as usize,
                        call.span.end as usize,
                        format!("new Response({a0})"),
                    ));
                    return;
                }

                // AOT partial evaluation for `c.html(<JSX / hono/html template>)`:
                if method == "html"
                    && (1..=3).contains(&call.arguments.len())
                    && let Some(arg0_expr) = call.arguments[0].as_expression()
                {
                    let esc_fn = self.rt.html_esc.clone();
                    let jsx_env = self.jsx_env;
                    let src = self.source;
                    let mut compiled_jsx = {
                        let mut render_leaf = |e: &Expression<'a>| self.render_expr_opt(e);
                        try_compile_hono_html_arg(arg0_expr, src, &esc_fn, jsx_env, &mut render_leaf)
                    };
                    if let Some(html_js) = compiled_jsx.take() {
                        let mut rest_args = Vec::with_capacity(call.arguments.len());
                        rest_args.push(html_js);
                        for extra in call.arguments.iter().skip(1) {
                            rest_args.push(self.render_arg(extra));
                        }
                        if self.failed {
                            return;
                        }
                        self.used_runtime.insert("html");
                        self.used_runtime.insert("html_esc");
                        self.edits.push(TextEdit::new(
                            call.span.start as usize,
                            call.span.end as usize,
                            format!("{}({})", self.rt.html, rest_args.join(", ")),
                        ));
                        return;
                    }
                }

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
                "path" => "__ak_p",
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

/// Rewrite direct c.json(<const>) -> c._sj("<preserialized>"), c.html(<JSX>) -> c._html(<ssr>),
/// and c.{json,text,html,header,status,redirect,notFound}(...) -> prototype c._{...}(...)
/// inside full-context handlers/middleware so full-pipeline Hono apps avoid per-request getter
/// closure allocations, constant JSON object allocations + JSON.stringify, and hono/jsx VDOM!
pub(crate) fn specialize_full_ctx_handler_js<'a>(
    expr: &'a Expression<'a>,
    source: &'a str,
    rt: &'a HonoRuntimeRefs,
    jsx_env: &'a HonoJsxEnv<'a>,
    used_runtime: &mut BTreeSet<&'static str>,
    ctx_param_idx: usize,
) -> String {
    let raw_span = expr.span();
    let fallback = || source[raw_span.start as usize..raw_span.end as usize].to_string();
    let u = unwrap_parens(expr);

    enum BodyRef<'a> {
        Block(&'a oxc_ast::ast::FunctionBody<'a>),
        Expr(&'a Expression<'a>),
    }

    let (params, body_ref) = match u {
        Expression::ArrowFunctionExpression(arrow) => {
            let br = match &arrow.body {
                ArrowFunctionBody::FunctionBody(fb) => BodyRef::Block(fb.as_ref()),
                other => {
                    let Some(e) = other.as_expression() else {
                        used_runtime.insert("ctx_bound");
                        return fallback();
                    };
                    BodyRef::Expr(e)
                }
            };
            (&arrow.params, br)
        }
        Expression::FunctionExpression(func) => {
            let Some(fb) = func.body.as_deref() else {
                used_runtime.insert("ctx_bound");
                return fallback();
            };
            (&func.params, BodyRef::Block(fb))
        }
        _ => {
            used_runtime.insert("ctx_bound");
            return fallback();
        }
    };

    if params.rest.is_some() {
        used_runtime.insert("ctx_bound");
    }
    let Some(param) = params.items.get(ctx_param_idx) else {
        return fallback();
    };
    let BindingPattern::BindingIdentifier(ctx_id) = &param.pattern else {
        used_runtime.insert("ctx_bound");
        return fallback();
    };
    let ctx_name = ctx_id.name.as_str();
    if ctx_name.is_empty() {
        return fallback();
    }

    struct FullCtxSpec<'a> {
        source: &'a str,
        ctx_param: &'a str,
        rt: &'a HonoRuntimeRefs,
        jsx_env: &'a HonoJsxEnv<'a>,
        used_html_esc: bool,
        used_sj: bool,
        used_hi: bool,
        needs_bound: bool,
        scope: ScopeStack<'a>,
        edits: Vec<TextEdit>,
        aborted: bool,
    }

    impl<'a> FullCtxSpec<'a> {
        fn is_ctx_ident(&self, expr: &Expression<'a>) -> bool {
            matches!(
                unwrap_parens(expr),
                Expression::Identifier(id)
                    if id.name.as_str() == self.ctx_param && !self.scope.is_shadowed(self.ctx_param)
            )
        }
        fn sub_rewrite(&mut self, expr: &Expression<'a>) -> Option<String> {
            let start_idx = self.edits.len();
            self.visit_expression(expr);
            if self.aborted {
                return None;
            }
            let sp = expr.span();
            let s0 = sp.start as usize;
            let s1 = sp.end as usize;
            let slice = &self.source[s0..s1];
            let sub_edits: Vec<TextEdit> = self
                .edits
                .drain(start_idx..)
                .map(|e| TextEdit::new(e.start - s0, e.end - s0, e.replacement))
                .collect();
            if sub_edits.is_empty() {
                Some(slice.to_string())
            } else {
                Some(apply_text_edits(slice, &sub_edits))
            }
        }
    }

    impl<'a> Visit<'a> for FullCtxSpec<'a> {
        fn visit_function(
            &mut self,
            func: &oxc_ast::ast::Function<'a>,
            flags: oxc_syntax::scope::ScopeFlags,
        ) {
            if self.aborted {
                return;
            }
            let mark = self.scope.mark();
            let cp = self.ctx_param;
            let pred = |n: &str| n == cp;
            if let Some(id) = &func.id {
                self.scope.push_if(id.name.as_str(), pred);
            }
            for p in &func.params.items {
                push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
            }
            if let Some(r) = &func.params.rest {
                push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
            }
            if let Some(body) = &func.body {
                for s in &body.statements {
                    push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
                }
            }
            walk::walk_function(self, func, flags);
            self.scope.pop_to(mark);
        }
        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            if self.aborted {
                return;
            }
            let mark = self.scope.mark();
            let cp = self.ctx_param;
            let pred = |n: &str| n == cp;
            for p in &arrow.params.items {
                push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
            }
            if let Some(r) = &arrow.params.rest {
                push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
            }
            if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
                for s in &fb.statements {
                    push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
                }
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.scope.pop_to(mark);
        }
        fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
            if self.aborted {
                return;
            }
            let mark = self.scope.mark();
            let cp = self.ctx_param;
            let pred = |n: &str| n == cp;
            for s in &block.body {
                push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
            }
            walk::walk_block_statement(self, block);
            self.scope.pop_to(mark);
        }
        fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
            if self.aborted {
                return;
            }
            let mark = self.scope.mark();
            let cp = self.ctx_param;
            let pred = |n: &str| n == cp;
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
                for d in &vd.declarations {
                    push_binding_names_filtered(&d.id, &mut self.scope, &pred);
                }
            }
            walk::walk_for_statement(self, stmt);
            self.scope.pop_to(mark);
        }
        fn visit_simple_assignment_target(
            &mut self,
            it: &oxc_ast::ast::SimpleAssignmentTarget<'a>,
        ) {
            match it {
                oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id)
                    if id.name.as_str() == self.ctx_param
                        && !self.scope.is_shadowed(self.ctx_param) =>
                {
                    self.aborted = true;
                    return;
                }
                oxc_ast::ast::SimpleAssignmentTarget::StaticMemberExpression(me)
                    if self.is_ctx_ident(&me.object)
                        && !matches!(me.property.name.as_str(), "res") =>
                {
                    self.aborted = true;
                    return;
                }
                oxc_ast::ast::SimpleAssignmentTarget::ComputedMemberExpression(me)
                    if self.is_ctx_ident(&me.object) =>
                {
                    self.aborted = true;
                    return;
                }
                _ => {}
            }
            walk::walk_simple_assignment_target(self, it);
        }
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if self.aborted {
                return;
            }
            if !call.optional
                && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && !me.optional
                && self.is_ctx_ident(&me.object)
                && !call.arguments.iter().any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                let m = me.property.name.as_str();
                let nargs = call.arguments.len();
                let target_method: Option<(&'static str, Option<String>)> = match m {
                    "json" if (1..=3).contains(&nargs) => {
                        if let Some(arg0) = call.arguments[0].as_expression()
                            && let Some(json_text) = try_eval_static_json_text(arg0)
                        {
                            let lit = serde_json::to_string(&json_text).unwrap();
                            self.used_sj = true;
                            Some(("_sj", Some(lit)))
                        } else {
                            None
                        }
                    }
                    "html" if (1..=3).contains(&nargs) => {
                        self.used_hi = true;
                        if let Some(arg0) = call.arguments[0].as_expression() {
                            let src = self.source;
                            let esc_fn = self.rt.html_esc.clone();
                            let jsx_env = self.jsx_env;
                            let ssr_opt = {
                                let mut render_leaf = |e: &Expression<'a>| self.sub_rewrite(e);
                                try_compile_hono_html_arg(arg0, src, &esc_fn, jsx_env, &mut render_leaf)
                            };
                            if let Some(ssr_js) = ssr_opt {
                                self.used_html_esc = true;
                                Some(("html", Some(format!("({ssr_js})"))))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                };

                if let Some((fast_m, custom_arg0)) = target_method {
                    let mut rendered_args = Vec::with_capacity(nargs);
                    for (ai, arg) in call.arguments.iter().enumerate() {
                        if ai == 0
                            && let Some(ref c0) = custom_arg0
                        {
                            rendered_args.push(c0.clone());
                            continue;
                        }
                        let Some(ae) = arg.as_expression() else {
                            self.aborted = true;
                            return;
                        };
                        let Some(sub) = self.sub_rewrite(ae) else {
                            return;
                        };
                        rendered_args.push(sub);
                    }
                    self.edits.push(TextEdit::new(
                        call.span.start as usize,
                        call.span.end as usize,
                        format!("{}.{fast_m}({})", self.ctx_param, rendered_args.join(",")),
                    ));
                    return;
                }
                // Direct method call `c.foo(args)` — visit args without treating `c.foo` as unbound!
                for arg in &call.arguments {
                    self.visit_argument(arg);
                }
                return;
            }
            walk::walk_call_expression(self, call);
        }
        fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
            if self.is_ctx_ident(&me.object) {
                if !matches!(
                    me.property.name.as_str(),
                    "req" | "res" | "env" | "var" | "executionCtx" | "finalized" | "error"
                ) {
                    self.needs_bound = true;
                }
                return;
            }
            walk::walk_static_member_expression(self, me);
        }
        fn visit_computed_member_expression(
            &mut self,
            me: &oxc_ast::ast::ComputedMemberExpression<'a>,
        ) {
            if self.is_ctx_ident(&me.object) {
                self.needs_bound = true;
            }
            walk::walk_computed_member_expression(self, me);
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name.as_str() == self.ctx_param && !self.scope.is_shadowed(self.ctx_param) {
                // Bare `c` passed to a helper function or destructured `const { json } = c`!
                self.needs_bound = true;
            }
        }
    }

    let mut spec = FullCtxSpec {
        source,
        ctx_param: ctx_name,
        rt,
        jsx_env,
        used_html_esc: false,
        used_sj: false,
        used_hi: false,
        needs_bound: false,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        aborted: false,
    };
    match body_ref {
        BodyRef::Block(fb) => {
            for s in &fb.statements {
                push_stmt_decl_names_filtered(s, &mut spec.scope, &|n| n == ctx_name);
            }
            for s in &fb.statements {
                spec.visit_statement(s);
                if spec.aborted {
                    used_runtime.insert("ctx_bound");
                    return fallback();
                }
            }
        }
        BodyRef::Expr(e) => {
            spec.visit_expression(e);
            if spec.aborted {
                used_runtime.insert("ctx_bound");
                return fallback();
            }
        }
    }
    if spec.needs_bound {
        used_runtime.insert("ctx_bound");
    }
    if spec.used_hi {
        used_runtime.insert("ctx_hi");
    }
    if spec.edits.is_empty() {
        return fallback();
    }
    if spec.used_sj {
        used_runtime.insert("ctx_sj");
    }
    if spec.used_html_esc {
        used_runtime.insert("html_esc");
    }
    let s0 = raw_span.start as usize;
    let s1 = raw_span.end as usize;
    let rel_edits: Vec<TextEdit> = spec
        .edits
        .into_iter()
        .map(|e| TextEdit::new(e.start - s0, e.end - s0, e.replacement))
        .collect();
    apply_text_edits(&source[s0..s1], &rel_edits)
}
