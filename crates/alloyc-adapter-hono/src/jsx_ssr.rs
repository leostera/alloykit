//! Algebraic AOT SSR partial evaluator for `hono/jsx` (`jsx`/`jsxs`/`Fragment`) and `hono/html` (`html` tagged template).
//!
//! Compiles pure, synchronous, non-recursive component trees passed to `c.html(<JSX>)` directly
//! into zero-allocation UTF-8 HTML string expressions, fusing adjacent static HTML chunks at
//! compile time and enabling `erase` to strip 100% of `hono/jsx` and `hono/html` when unused elsewhere.

use crate::{get_static_string, push_binding_names_filtered, push_stmt_decl_names_filtered, unwrap_parens};
use alloyc_adapter::AdapterContext;
use alloyc_codegen_js::js_string_literal;
use alloyc_mir::{apply_text_edits, is_valid_js_ident, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrowFunctionBody, AssignmentTarget, BindingPattern, CallExpression, Declaration, Expression,
    FormalParameters, FunctionBody, ImportDeclarationSpecifier, ObjectPropertyKind, Program,
    PropertyKey, SimpleAssignmentTarget, Statement, TemplateLiteral,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "keygen", "link", "meta", "param",
    "source", "track", "wbr",
];

/// Hono JSX intrinsic elements with head-hoisting, context-provider, or form-action side effects
/// (`intrinsicElements` in `hono/jsx/intrinsic-element/components.ts`). Bail out to native runtime.
const SPECIAL_HONO_TAGS: &[&str] = &[
    "svg", "head", "title", "script", "style", "link", "meta", "form", "input", "button",
];

const BOOLEAN_ATTRS: &[&str] = &[
    "allowfullscreen",
    "async",
    "autofocus",
    "autoplay",
    "checked",
    "controls",
    "default",
    "defer",
    "disabled",
    "download",
    "formnovalidate",
    "hidden",
    "inert",
    "ismap",
    "itemscope",
    "loop",
    "multiple",
    "muted",
    "nomodule",
    "novalidate",
    "open",
    "playsinline",
    "readonly",
    "required",
    "reversed",
    "selected",
];

/// Escape a static string matching `hono/utils/html.ts` (`escapeToBuffer`) character-for-character
/// (notably `'` -> `&#39;`).
pub(crate) fn escape_hono_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn normalize_jsx_attr_name(name: &str) -> &str {
    match name {
        "className" => "class",
        "htmlFor" => "for",
        "crossOrigin" => "crossorigin",
        "httpEquiv" => "http-equiv",
        "itemProp" => "itemprop",
        "fetchPriority" => "fetchpriority",
        "noModule" => "nomodule",
        "formAction" => "formaction",
        other => other,
    }
}

fn is_safe_html_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !SPECIAL_HONO_TAGS.contains(&tag)
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_safe_html_attr(attr: &str) -> bool {
    !attr.is_empty()
        && attr != "ref"
        && attr != "key"
        && attr != "children"
        && attr != "dangerouslySetInnerHTML"
        && attr != "style"
        && !attr.starts_with("on")
        && attr
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

#[derive(Clone, Copy)]
pub(crate) struct PureComponent<'a> {
    pub param: Option<&'a str>,
    pub body: &'a Expression<'a>,
}

#[derive(Default)]
pub(crate) struct HonoJsxEnv<'a> {
    pub jsx_fns: FxHashSet<&'a str>,
    pub fragment_syms: FxHashSet<&'a str>,
    pub html_tag_fns: FxHashSet<&'a str>,
    pub components: FxHashMap<&'a str, PureComponent<'a>>,
}

impl<'a> HonoJsxEnv<'a> {
    pub fn is_empty(&self) -> bool {
        self.jsx_fns.is_empty() && self.html_tag_fns.is_empty()
    }

    pub fn detect(ctx: &'a AdapterContext<'a>) -> Self {
        let src = ctx.source;
        if !(src.contains("RENDERED_JSX")
            || src.contains("hono/jsx")
            || src.contains("hono/html")
            || src.contains("isEscaped"))
        {
            return Self::default();
        }

        let mut env = Self::default();
        let mutated = collect_mutated_or_dup_top_bindings(ctx.program);

        for stmt in &ctx.program.body {
            match stmt {
                Statement::ImportDeclaration(imp) => {
                    let Some(spec) = imp.source.value.as_str() else {
                        continue;
                    };
                    let Some(specs) = &imp.specifiers else {
                        continue;
                    };
                    if spec == "hono/jsx" || spec.starts_with("hono/jsx/") {
                        for s in specs {
                            if let ImportDeclarationSpecifier::ImportSpecifier(is) = s {
                                let orig = is.imported.name().as_str();
                                let local = is.local.name.as_str();
                                if matches!(orig, "jsx" | "jsxs" | "jsxDEV") {
                                    env.jsx_fns.insert(local);
                                } else if orig == "Fragment" {
                                    env.fragment_syms.insert(local);
                                }
                            }
                        }
                    } else if spec == "hono/html" {
                        for s in specs {
                            if let ImportDeclarationSpecifier::ImportSpecifier(is) = s
                                && is.imported.name().as_str() == "html"
                            {
                                env.html_tag_fns.insert(is.local.name.as_str());
                            }
                        }
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    let Some(id) = &f.id else { continue };
                    let name = id.name.as_str();
                    if mutated.contains(name) {
                        continue;
                    }
                    if let Some(body) = &f.body {
                        if is_bundled_hono_jsx_fn(&f.params, body, src) {
                            env.jsx_fns.insert(name);
                            continue;
                        }
                        if is_bundled_hono_html_tag_fn(&f.params, body.span, src) {
                            env.html_tag_fns.insert(name);
                            continue;
                        }
                        if !f.r#async
                            && !f.generator
                            && let Some((param, ret_expr)) =
                                extract_single_param_fn_expr(&f.params, Some(body), None)
                        {
                            env.components.insert(name, PureComponent { param, body: ret_expr });
                        }
                    }
                }
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                        else {
                            continue;
                        };
                        let name = id.name.as_str();
                        if mutated.contains(name) {
                            continue;
                        }
                        Self::inspect_var_init(&mut env, name, init, src);
                    }
                }
                Statement::ExportNamedDeclaration(exp) => {
                    // Only non-declaration `export { ... }`; exported declarations in Oxc 0.162 are `ExportDeclaration`.
                    let _ = exp;
                }
                Statement::ExportDeclaration(exp) => match &exp.declaration {
                    Declaration::FunctionDeclaration(f) => {
                        if let (Some(id), Some(body)) = (&f.id, &f.body) {
                            let name = id.name.as_str();
                            if !mutated.contains(name)
                                && !f.r#async
                                && !f.generator
                                && let Some((param, ret_expr)) =
                                    extract_single_param_fn_expr(&f.params, Some(body), None)
                            {
                                env.components
                                    .insert(name, PureComponent { param, body: ret_expr });
                            }
                        }
                    }
                    Declaration::VariableDeclaration(vd) => {
                        for d in &vd.declarations {
                            if let (BindingPattern::BindingIdentifier(id), Some(init)) =
                                (&d.id, &d.init)
                            {
                                let name = id.name.as_str();
                                if !mutated.contains(name) {
                                    Self::inspect_var_init(&mut env, name, init, src);
                                }
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        // Propagate simple alias declarations (`const jsx2 = jsx;`).
        for stmt in &ctx.program.body {
            if let Statement::VariableDeclaration(vd) = stmt {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init)
                        && let Expression::Identifier(rhs) = unwrap_parens(init)
                    {
                        let l = lhs.name.as_str();
                        let r = rhs.name.as_str();
                        if !mutated.contains(l) {
                            if env.jsx_fns.contains(r) {
                                env.jsx_fns.insert(l);
                            }
                            if env.html_tag_fns.contains(r) {
                                env.html_tag_fns.insert(l);
                            }
                            if env.fragment_syms.contains(r) {
                                env.fragment_syms.insert(l);
                            }
                        }
                    }
                }
            }
        }

        env
    }

    fn inspect_var_init(&mut self, name: &'a str, init: &'a Expression<'a>, src: &str) {
        match unwrap_parens(init) {
            Expression::ArrowFunctionExpression(af) if !af.r#async => {
                if is_bundled_hono_html_tag_fn(&af.params, af.body.span(), src) {
                    self.html_tag_fns.insert(name);
                    return;
                }
                if let ArrowFunctionBody::FunctionBody(fb) = &af.body
                    && is_bundled_hono_jsx_fn(&af.params, fb, src)
                {
                    self.jsx_fns.insert(name);
                    return;
                }
                let (fb_opt, expr_opt) = match &af.body {
                    ArrowFunctionBody::FunctionBody(fb) => (Some(fb.as_ref()), None),
                    other => (None, other.as_expression()),
                };
                if let Some((param, ret_expr)) =
                    extract_single_param_fn_expr(&af.params, fb_opt, expr_opt)
                {
                    self.components
                        .insert(name, PureComponent { param, body: ret_expr });
                }
            }
            Expression::FunctionExpression(fe) if !fe.r#async && !fe.generator => {
                if let Some(body) = &fe.body {
                    if is_bundled_hono_jsx_fn(&fe.params, body, src) {
                        self.jsx_fns.insert(name);
                        return;
                    }
                    if is_bundled_hono_html_tag_fn(&fe.params, body.span, src) {
                        self.html_tag_fns.insert(name);
                        return;
                    }
                    if let Some((param, ret_expr)) =
                        extract_single_param_fn_expr(&fe.params, Some(body), None)
                    {
                        self.components
                            .insert(name, PureComponent { param, body: ret_expr });
                    }
                }
            }
            _ => {}
        }
    }
}

fn is_bundled_hono_jsx_fn(params: &FormalParameters<'_>, body: &FunctionBody<'_>, src: &str) -> bool {
    if params.rest.is_some() || !(2..=3).contains(&params.items.len()) {
        return false;
    }
    let txt = &src[body.span.start as usize..body.span.end as usize];
    (txt.contains("\"children\"in")
        || txt.contains("\"children\" in")
        || txt.contains("'children'in")
        || txt.contains("'children' in"))
        && txt.contains(".key")
        && txt.contains("Array.isArray")
}

fn is_bundled_hono_html_tag_fn(
    params: &FormalParameters<'_>,
    body_span: oxc_span::Span,
    src: &str,
) -> bool {
    if params.items.len() != 1 || params.rest.is_none() {
        return false;
    }
    let txt = &src[body_span.start as usize..body_span.end as usize];
    txt.contains("callbacks") && (txt.contains(".at(-1)") || txt.contains("isEscaped"))
}

fn extract_single_param_fn_expr<'a, 'e>(
    params: &'e FormalParameters<'a>,
    body_opt: Option<&'e FunctionBody<'a>>,
    expr_opt: Option<&'e Expression<'a>>,
) -> Option<(Option<&'a str>, &'e Expression<'a>)> {
    if params.rest.is_some() || params.items.len() > 1 {
        return None;
    }
    let param = if params.items.len() == 1 {
        let BindingPattern::BindingIdentifier(id) = &params.items[0].pattern else {
            return None;
        };
        Some(id.name.as_str())
    } else {
        None
    };
    if let Some(e) = expr_opt {
        return Some((param, e));
    }
    let fb = body_opt?;
    if fb.statements.len() != 1 {
        return None;
    }
    let Statement::ReturnStatement(ret) = &fb.statements[0] else {
        return None;
    };
    Some((param, ret.argument.as_ref()?))
}

fn collect_mutated_or_dup_top_bindings<'a>(program: &'a Program<'a>) -> FxHashSet<&'a str> {
    let mut seen: FxHashSet<&'a str> = FxHashSet::default();
    let mut bad: FxHashSet<&'a str> = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id
                    && !seen.insert(id.name.as_str())
                {
                    bad.insert(id.name.as_str());
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && !seen.insert(id.name.as_str())
                    {
                        bad.insert(id.name.as_str());
                    }
                }
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id
                        && !seen.insert(id.name.as_str())
                    {
                        bad.insert(id.name.as_str());
                    }
                }
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &d.id
                            && !seen.insert(id.name.as_str())
                        {
                            bad.insert(id.name.as_str());
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    struct MutScan<'a, 'b> {
        top: &'b FxHashSet<&'a str>,
        scope: ScopeStack<'a>,
        bad: &'b mut FxHashSet<&'a str>,
    }
    impl<'a> Visit<'a> for MutScan<'a, '_> {
        fn visit_function(
            &mut self,
            func: &oxc_ast::ast::Function<'a>,
            flags: oxc_syntax::scope::ScopeFlags,
        ) {
            let mark = self.scope.mark();
            let top = self.top;
            let pred = |n: &str| top.contains(n);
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
            let mark = self.scope.mark();
            let top = self.top;
            let pred = |n: &str| top.contains(n);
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
            let mark = self.scope.mark();
            let top = self.top;
            let pred = |n: &str| top.contains(n);
            for s in &block.body {
                push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
            }
            walk::walk_block_statement(self, block);
            self.scope.pop_to(mark);
        }
        fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
            let mark = self.scope.mark();
            let top = self.top;
            let pred = |n: &str| top.contains(n);
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
                for d in &vd.declarations {
                    push_binding_names_filtered(&d.id, &mut self.scope, &pred);
                }
            }
            walk::walk_for_statement(self, stmt);
            self.scope.pop_to(mark);
        }
        fn visit_assignment_target(&mut self, it: &AssignmentTarget<'a>) {
            if let Some(SimpleAssignmentTarget::AssignmentTargetIdentifier(id)) =
                it.as_simple_assignment_target()
            {
                let n = id.name.as_str();
                if self.top.contains(n) && !self.scope.is_shadowed(n) {
                    self.bad.insert(n);
                }
            }
            walk::walk_assignment_target(self, it);
        }
        fn visit_simple_assignment_target(&mut self, it: &SimpleAssignmentTarget<'a>) {
            if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = it {
                let n = id.name.as_str();
                if self.top.contains(n) && !self.scope.is_shadowed(n) {
                    self.bad.insert(n);
                }
            }
            walk::walk_simple_assignment_target(self, it);
        }
    }

    let mut mscan = MutScan {
        top: &seen,
        scope: ScopeStack::new(),
        bad: &mut bad,
    };
    mscan.visit_program(program);
    bad
}

pub(crate) fn has_unshadowed_ref_outside_spans<'a>(
    program: &'a Program<'a>,
    targets: &FxHashSet<&'a str>,
    excluded: &[(u32, u32)],
) -> bool {
    struct LiveScan<'a, 'b> {
        targets: &'b FxHashSet<&'a str>,
        excluded: &'b [(u32, u32)],
        scope: ScopeStack<'a>,
        found: bool,
    }
    impl<'a> LiveScan<'a, '_> {
        fn is_excluded(&self, pos: u32) -> bool {
            self.excluded.iter().any(|&(s, e)| pos >= s && pos < e)
        }
    }
    impl<'a> Visit<'a> for LiveScan<'a, '_> {
        fn visit_function(
            &mut self,
            func: &oxc_ast::ast::Function<'a>,
            flags: oxc_syntax::scope::ScopeFlags,
        ) {
            if self.found {
                return;
            }
            let mark = self.scope.mark();
            let targets = self.targets;
            let pred = |n: &str| targets.contains(n);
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
            if self.found {
                return;
            }
            let mark = self.scope.mark();
            let targets = self.targets;
            let pred = |n: &str| targets.contains(n);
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
            if self.found {
                return;
            }
            let mark = self.scope.mark();
            let targets = self.targets;
            let pred = |n: &str| targets.contains(n);
            for s in &block.body {
                push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
            }
            walk::walk_block_statement(self, block);
            self.scope.pop_to(mark);
        }
        fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
            if self.found {
                return;
            }
            let mark = self.scope.mark();
            let targets = self.targets;
            let pred = |n: &str| targets.contains(n);
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
                for d in &vd.declarations {
                    push_binding_names_filtered(&d.id, &mut self.scope, &pred);
                }
            }
            walk::walk_for_statement(self, stmt);
            self.scope.pop_to(mark);
        }
        fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
            if !self.found
                && self.targets.contains(it.name.as_str())
                && !self.scope.is_shadowed(it.name.as_str())
                && !self.is_excluded(it.span.start)
            {
                self.found = true;
            }
        }
        fn visit_export_specifier(&mut self, it: &oxc_ast::ast::ExportSpecifier<'a>) {
            let n = it.local.name().as_str();
            if !self.found && self.targets.contains(n) && !self.scope.is_shadowed(n) {
                self.found = true;
            }
        }
    }

    let mut scan = LiveScan {
        targets,
        excluded,
        scope: ScopeStack::new(),
        found: false,
    };
    scan.visit_program(program);
    scan.found
}

#[derive(Clone)]
enum HtmlChunk {
    Static(String),
    DynamicRaw(String),
}

#[derive(Clone)]
enum PropVal {
    PreRenderedHtml(Vec<HtmlChunk>),
    StaticStr(String),
    JsExpr(String),
}

fn push_static(chunks: &mut Vec<HtmlChunk>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(HtmlChunk::Static(last)) = chunks.last_mut() {
        last.push_str(s);
    } else {
        chunks.push(HtmlChunk::Static(s.to_string()));
    }
}

fn append_chunks(dst: &mut Vec<HtmlChunk>, src: Vec<HtmlChunk>) {
    for c in src {
        match c {
            HtmlChunk::Static(s) => push_static(dst, &s),
            HtmlChunk::DynamicRaw(d) => dst.push(HtmlChunk::DynamicRaw(d)),
        }
    }
}

fn chunks_to_js_expr(chunks: Vec<HtmlChunk>) -> String {
    if chunks.is_empty() {
        return "\"\"".to_string();
    }
    let mut parts: Vec<String> = Vec::with_capacity(chunks.len());
    for (idx, c) in chunks.into_iter().enumerate() {
        match c {
            HtmlChunk::Static(s) => parts.push(js_string_literal(&s)),
            HtmlChunk::DynamicRaw(d) => {
                if idx == 0 {
                    // Ensure `+` performs string concatenation when the leading term is dynamic.
                    parts.push(format!("\"\"+({d})"));
                } else {
                    parts.push(format!("({d})"));
                }
            }
        }
    }
    parts.join("+")
}

struct SsrLowerCtx<'a, 'b> {
    source: &'a str,
    esc_fn: &'b str,
    env: &'b HonoJsxEnv<'a>,
    render_root_expr: &'b mut dyn FnMut(&Expression<'a>) -> Option<String>,
    uid: usize,
}

/// Attempt to compile a `c.html(arg)` root argument expression into a direct synchronous UTF-8 HTML
/// string expression. Returns `None` on any dynamic/async/unsupported construct so `HonoAdapter`
/// falls back cleanly to native `hono/jsx`.
pub(crate) fn try_compile_hono_html_arg<'a>(
    arg: &Expression<'a>,
    source: &'a str,
    esc_fn: &str,
    env: &HonoJsxEnv<'a>,
    render_root_expr: &mut dyn FnMut(&Expression<'a>) -> Option<String>,
) -> Option<String> {
    if env.is_empty() {
        return None;
    }
    let u = unwrap_parens(arg);
    if !is_root_jsx_or_html_call(u, env) {
        return None;
    }
    let mut lctx = SsrLowerCtx {
        source,
        esc_fn,
        env,
        render_root_expr,
        uid: 0,
    };
    let empty_props = FxHashMap::default();
    let mut visiting = FxHashSet::default();
    let mut prelude = Vec::new();
    let chunks = lctx.lower_jsx_or_html_node(u, None, &empty_props, &mut visiting, &mut prelude, 0)?;
    let concat = chunks_to_js_expr(chunks);
    if prelude.is_empty() {
        Some(concat)
    } else {
        Some(format!("(()=>{{{}return {concat}}})()", prelude.join("")))
    }
}

fn is_root_jsx_or_html_call<'a>(expr: &Expression<'a>, env: &HonoJsxEnv<'a>) -> bool {
    match unwrap_parens(expr) {
        Expression::CallExpression(c) => {
            matches!(unwrap_parens(&c.callee), Expression::Identifier(id) if env.jsx_fns.contains(id.name.as_str()) || env.components.contains_key(id.name.as_str()))
        }
        Expression::TaggedTemplateExpression(tt) => {
            matches!(unwrap_parens(&tt.tag), Expression::Identifier(id) if env.html_tag_fns.contains(id.name.as_str()))
        }
        _ => false,
    }
}

impl<'a> SsrLowerCtx<'a, '_> {
    fn fresh_id(&mut self) -> usize {
        let id = self.uid;
        self.uid += 1;
        id
    }

    fn lower_jsx_or_html_node(
        &mut self,
        expr: &Expression<'a>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        prelude: &mut Vec<String>,
        depth: usize,
    ) -> Option<Vec<HtmlChunk>> {
        if depth > 16 {
            return None;
        }
        match unwrap_parens(expr) {
            Expression::TaggedTemplateExpression(tt) => {
                let Expression::Identifier(tag_id) = unwrap_parens(&tt.tag) else {
                    return None;
                };
                if !self.env.html_tag_fns.contains(tag_id.name.as_str()) {
                    return None;
                }
                self.lower_html_template(&tt.quasi, param_name, prop_env, visiting, prelude, depth)
            }
            Expression::CallExpression(call) => {
                let Expression::Identifier(callee_id) = unwrap_parens(&call.callee) else {
                    return None;
                };
                let cname = callee_id.name.as_str();
                if self.env.jsx_fns.contains(cname) {
                    self.lower_jsx_call(call, param_name, prop_env, visiting, prelude, depth)
                } else if self.env.components.contains_key(cname) && call.arguments.len() <= 1 {
                    let props_expr = call.arguments.first().and_then(|a| a.as_expression());
                    self.lower_component_invocation(
                        cname,
                        props_expr,
                        param_name,
                        prop_env,
                        visiting,
                        prelude,
                        depth,
                    )
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn lower_html_template(
        &mut self,
        tpl: &TemplateLiteral<'a>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        prelude: &mut Vec<String>,
        depth: usize,
    ) -> Option<Vec<HtmlChunk>> {
        let mut out = Vec::new();
        for (i, quasi) in tpl.quasis.iter().enumerate() {
            let cooked = quasi.value.cooked.as_ref()?.as_str()?;
            push_static(&mut out, cooked);
            if let Some(expr) = tpl.expressions.get(i) {
                let sub = self.lower_child_expr(
                    expr,
                    param_name,
                    prop_env,
                    visiting,
                    prelude,
                    depth + 1,
                )?;
                append_chunks(&mut out, sub);
            }
        }
        Some(out)
    }

    fn lower_jsx_call(
        &mut self,
        call: &CallExpression<'a>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        prelude: &mut Vec<String>,
        depth: usize,
    ) -> Option<Vec<HtmlChunk>> {
        if !(1..=3).contains(&call.arguments.len()) {
            return None;
        }
        let tag_expr = unwrap_parens(call.arguments[0].as_expression()?);
        let props_expr = call.arguments.get(1).and_then(|a| a.as_expression());

        // 1. Intrinsic HTML tag: `jsx("div", { ... })` or Fragment `jsx("", { children })`
        if let Some(tag_str) = get_static_string(tag_expr) {
            if tag_str.is_empty() {
                return self.lower_fragment_props(
                    props_expr, param_name, prop_env, visiting, prelude, depth,
                );
            }
            return self.lower_intrinsic_tag(
                &tag_str, props_expr, param_name, prop_env, visiting, prelude, depth,
            );
        }

        // 2. Fragment symbol or pure component function: `jsx(Layout, { ... })`
        if let Expression::Identifier(id) = tag_expr {
            let name = id.name.as_str();
            if self.env.fragment_syms.contains(name) {
                return self.lower_fragment_props(
                    props_expr, param_name, prop_env, visiting, prelude, depth,
                );
            }
            if self.env.components.contains_key(name) {
                return self.lower_component_invocation(
                    name, props_expr, param_name, prop_env, visiting, prelude, depth,
                );
            }
        }
        None
    }

    fn lower_fragment_props(
        &mut self,
        props_expr: Option<&Expression<'a>>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        prelude: &mut Vec<String>,
        depth: usize,
    ) -> Option<Vec<HtmlChunk>> {
        let Some(pe) = props_expr else {
            return Some(Vec::new());
        };
        let Expression::ObjectExpression(obj) = unwrap_parens(pe) else {
            return None;
        };
        for pk in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = pk else {
                return None;
            };
            let k = static_prop_key(&p.key)?;
            if k == "children" {
                return self.lower_children_value(
                    &p.value, param_name, prop_env, visiting, prelude, depth + 1,
                );
            }
        }
        Some(Vec::new())
    }

    #[expect(clippy::too_many_arguments)]
    fn lower_intrinsic_tag(
        &mut self,
        tag: &str,
        props_expr: Option<&Expression<'a>>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        prelude: &mut Vec<String>,
        depth: usize,
    ) -> Option<Vec<HtmlChunk>> {
        if !is_safe_html_tag(tag) {
            return None;
        }
        let mut out = Vec::new();
        push_static(&mut out, &format!("<{tag}"));

        let mut children_expr: Option<&Expression<'a>> = None;
        if let Some(pe) = props_expr {
            match unwrap_parens(pe) {
                Expression::NullLiteral(_) => {}
                Expression::Identifier(id) if id.name == "undefined" => {}
                Expression::ObjectExpression(obj) => {
                    for pk in &obj.properties {
                        let ObjectPropertyKind::ObjectProperty(p) = pk else {
                            return None;
                        };
                        let raw_k = static_prop_key(&p.key)?;
                        if raw_k == "children" {
                            children_expr = Some(&p.value);
                            continue;
                        }
                        if raw_k == "key" {
                            continue;
                        }
                        let attr = normalize_jsx_attr_name(raw_k);
                        if !is_safe_html_attr(attr) {
                            return None;
                        }
                        self.lower_attr(attr, &p.value, param_name, prop_env, &mut out)?;
                    }
                }
                _ => return None,
            }
        }

        let is_void = VOID_TAGS.contains(&tag);
        if is_void && children_expr.is_none() {
            push_static(&mut out, "/>");
            return Some(out);
        }

        push_static(&mut out, ">");
        if let Some(ce) = children_expr {
            let child_chunks = self.lower_children_value(
                ce,
                param_name,
                prop_env,
                visiting,
                prelude,
                depth + 1,
            )?;
            append_chunks(&mut out, child_chunks);
        }
        push_static(&mut out, &format!("</{tag}>"));
        Some(out)
    }

    fn lower_attr(
        &mut self,
        attr: &str,
        val_expr: &Expression<'a>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        out: &mut Vec<HtmlChunk>,
    ) -> Option<()> {
        let u = unwrap_parens(val_expr);
        if let Some(s) = get_static_string(u) {
            push_static(out, &format!(" {attr}=\"{}\"", escape_hono_html(&s)));
            return Some(());
        }
        match u {
            Expression::NumericLiteral(n) => {
                push_static(out, &format!(" {attr}=\"{}\"", escape_hono_html(&n.value.to_string())));
                Some(())
            }
            Expression::BooleanLiteral(b) => {
                if BOOLEAN_ATTRS.contains(&attr) {
                    if b.value {
                        push_static(out, &format!(" {attr}=\"\""));
                    }
                    Some(())
                } else {
                    None
                }
            }
            Expression::NullLiteral(_) => Some(()),
            Expression::TemplateLiteral(tpl) => {
                push_static(out, &format!(" {attr}=\""));
                for (i, q) in tpl.quasis.iter().enumerate() {
                    let cooked = q.value.cooked.as_ref()?.as_str()?;
                    push_static(out, &escape_hono_html(cooked));
                    if let Some(e) = tpl.expressions.get(i) {
                        let js = self.render_value_expr(e, param_name, prop_env)?;
                        out.push(HtmlChunk::DynamicRaw(format!("{}({js})", self.esc_fn)));
                    }
                }
                push_static(out, "\"");
                Some(())
            }
            _ => {
                // Direct `param.field` lookup when known static string
                if let Some(PropVal::StaticStr(s)) = lookup_param_prop(u, param_name, prop_env) {
                    push_static(out, &format!(" {attr}=\"{}\"", escape_hono_html(s)));
                    return Some(());
                }
                // For non-boolean string attributes (e.g. `href`, `id`, `class`, `title`, `alt`, `src`),
                // guarded runtime emission handles `null`/`undefined` omission cleanly!
                if !BOOLEAN_ATTRS.contains(&attr) {
                    let js = self.render_value_expr(u, param_name, prop_env)?;
                    let id = self.fresh_id();
                    let av = format!("__ak_av{id}");
                    let attr_prefix = js_string_literal(&format!(" {attr}=\""));
                    out.push(HtmlChunk::DynamicRaw(format!(
                        "(({av})=>{av}==null||typeof {av}===\"boolean\"?\"\":{attr_prefix}+{}({av})+\"\\\"\")({js})",
                        self.esc_fn
                    )));
                    Some(())
                } else {
                    None
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn lower_component_invocation(
        &mut self,
        comp_name: &'a str,
        props_expr: Option<&Expression<'a>>,
        outer_param: Option<&'a str>,
        outer_props: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        prelude: &mut Vec<String>,
        depth: usize,
    ) -> Option<Vec<HtmlChunk>> {
        if !visiting.insert(comp_name) {
            // Recursive component -> bail out cleanly to native `hono/jsx`.
            return None;
        }
        let comp = *self.env.components.get(comp_name)?;
        let mut callee_props: FxHashMap<String, PropVal> = FxHashMap::default();

        if let Some(pe) = props_expr {
            match unwrap_parens(pe) {
                Expression::NullLiteral(_) => {}
                Expression::Identifier(id) if id.name == "undefined" => {}
                Expression::ObjectExpression(obj) => {
                    for pk in &obj.properties {
                        let ObjectPropertyKind::ObjectProperty(p) = pk else {
                            visiting.remove(comp_name);
                            return None;
                        };
                        let Some(k) = static_prop_key(&p.key) else {
                            visiting.remove(comp_name);
                            return None;
                        };
                        if k == "key" {
                            continue;
                        }
                        let val_u = unwrap_parens(&p.value);
                        let pval = if is_jsx_valued_prop_expr(val_u, self.env) {
                            let Some(chunks) = self.lower_children_value(
                                val_u,
                                outer_param,
                                outer_props,
                                visiting,
                                prelude,
                                depth + 1,
                            ) else {
                                visiting.remove(comp_name);
                                return None;
                            };
                            PropVal::PreRenderedHtml(chunks)
                        } else if let Some(s) = get_static_string(val_u) {
                            PropVal::StaticStr(s)
                        } else if let Some(existing) =
                            lookup_param_prop(val_u, outer_param, outer_props)
                        {
                            existing.clone()
                        } else {
                            let Some(js) =
                                self.render_value_expr(val_u, outer_param, outer_props)
                            else {
                                visiting.remove(comp_name);
                                return None;
                            };
                            if js.starts_with("__ak_") && is_valid_js_ident(&js) {
                                PropVal::JsExpr(js)
                            } else {
                                // Bind fresh `__ak_jpN` temp so minified callback params inside
                                // nested `.map((e) => ...)` can never shadow an outer prop ident!
                                let tid = self.fresh_id();
                                let tvar = format!("__ak_jp{tid}");
                                prelude.push(format!("const {tvar}=({js});"));
                                PropVal::JsExpr(tvar)
                            }
                        };
                        callee_props.insert(k.to_string(), pval);
                    }
                }
                _ => {
                    visiting.remove(comp_name);
                    return None;
                }
            }
        }

        let res = self.lower_jsx_or_html_node(
            comp.body,
            comp.param,
            &callee_props,
            visiting,
            prelude,
            depth + 1,
        );
        visiting.remove(comp_name);
        res
    }

    fn lower_children_value(
        &mut self,
        expr: &Expression<'a>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        prelude: &mut Vec<String>,
        depth: usize,
    ) -> Option<Vec<HtmlChunk>> {
        if depth > 20 {
            return None;
        }
        let u = unwrap_parens(expr);
        if let Expression::ArrayExpression(arr) = u {
            let mut out = Vec::new();
            for el in &arr.elements {
                let e = el.as_expression()?;
                let sub = self.lower_child_expr(
                    e,
                    param_name,
                    prop_env,
                    visiting,
                    prelude,
                    depth + 1,
                )?;
                append_chunks(&mut out, sub);
            }
            return Some(out);
        }
        self.lower_child_expr(u, param_name, prop_env, visiting, prelude, depth)
    }

    fn lower_child_expr(
        &mut self,
        expr: &Expression<'a>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        prelude: &mut Vec<String>,
        depth: usize,
    ) -> Option<Vec<HtmlChunk>> {
        let u = unwrap_parens(expr);
        if let Some(s) = get_static_string(u) {
            return Some(vec![HtmlChunk::Static(escape_hono_html(&s))]);
        }
        match u {
            Expression::NullLiteral(_) | Expression::BooleanLiteral(_) => {
                return Some(Vec::new());
            }
            Expression::NumericLiteral(n) => {
                return Some(vec![HtmlChunk::Static(n.value.to_string())]);
            }
            _ => {}
        }

        // Direct `props.field` interpolation (`${t.children}` or `${t.title}`)
        if let Some(pv) = lookup_param_prop(u, param_name, prop_env) {
            return match pv {
                PropVal::PreRenderedHtml(chunks) => Some(chunks.clone()),
                PropVal::StaticStr(s) => Some(vec![HtmlChunk::Static(escape_hono_html(s))]),
                PropVal::JsExpr(js) => Some(vec![HtmlChunk::DynamicRaw(format!(
                    "{}({js})",
                    self.esc_fn
                ))]),
            };
        }

        // Nested JSX / `html` template child
        if is_root_jsx_or_html_call(u, self.env) {
            return self.lower_jsx_or_html_node(
                u, param_name, prop_env, visiting, prelude, depth + 1,
            );
        }

        // Zero-intermediate-array `.map((item) => <JSX>)` loop fusion!
        if let Some(loop_chunk) =
            self.try_lower_array_map_child(u, param_name, prop_env, visiting, depth)
        {
            return Some(vec![loop_chunk]);
        }

        // General dynamic expression child -> runtime HTML escaper
        let js = self.render_value_expr(u, param_name, prop_env)?;
        Some(vec![HtmlChunk::DynamicRaw(format!("{}({js})", self.esc_fn))])
    }

    fn try_lower_array_map_child(
        &mut self,
        expr: &Expression<'a>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
        visiting: &mut FxHashSet<&'a str>,
        depth: usize,
    ) -> Option<HtmlChunk> {
        let Expression::CallExpression(call) = expr else {
            return None;
        };
        if call.optional || call.arguments.len() != 1 {
            return None;
        }
        let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
            return None;
        };
        if me.optional || me.property.name != "map" {
            return None;
        }
        let cb_arg = unwrap_parens(call.arguments[0].as_expression()?);
        let (item_param, cb_body) = match cb_arg {
            Expression::ArrowFunctionExpression(af) if !af.r#async => {
                let (fb_opt, expr_opt) = match &af.body {
                    ArrowFunctionBody::FunctionBody(fb) => (Some(fb.as_ref()), None),
                    other => (None, other.as_expression()),
                };
                extract_single_param_fn_expr(&af.params, fb_opt, expr_opt)?
            }
            Expression::FunctionExpression(fe) if !fe.r#async && !fe.generator => {
                extract_single_param_fn_expr(&fe.params, fe.body.as_deref(), None)?
            }
            _ => return None,
        };
        let item_name = item_param?;
        if Some(item_name) == param_name || !is_root_jsx_or_html_call(cb_body, self.env) {
            return None;
        }
        let arr_js = self.render_value_expr(&me.object, param_name, prop_env)?;
        let mut item_prelude = Vec::new();
        let item_chunks = self.lower_jsx_or_html_node(
            cb_body,
            param_name,
            prop_env,
            visiting,
            &mut item_prelude,
            depth + 1,
        )?;
        let item_html = chunks_to_js_expr(item_chunks);
        let lid = self.fresh_id();
        let a_var = format!("__ak_ja{lid}");
        let s_var = format!("__ak_js{lid}");
        let i_var = format!("__ak_ji{lid}");
        let n_var = format!("__ak_jn{lid}");
        Some(HtmlChunk::DynamicRaw(format!(
            "(()=>{{const {a_var}=({arr_js});let {s_var}=\"\";for(let {i_var}=0,{n_var}={a_var}.length;{i_var}<{n_var};{i_var}++){{const {item_name}={a_var}[{i_var}];{}{s_var}+={item_html}}}return {s_var}}})()",
            item_prelude.join("")
        )))
    }

    fn render_value_expr(
        &mut self,
        expr: &Expression<'a>,
        param_name: Option<&'a str>,
        prop_env: &FxHashMap<String, PropVal>,
    ) -> Option<String> {
        let u = unwrap_parens(expr);
        if expr_has_forbidden_ssr_constructs(u) {
            return None;
        }
        if param_name.is_none() {
            return (self.render_root_expr)(u);
        }
        let pname = param_name?;
        if let Some(pv) = lookup_param_prop(u, Some(pname), prop_env) {
            return match pv {
                PropVal::StaticStr(s) => Some(js_string_literal(s)),
                PropVal::JsExpr(js) => Some(js.clone()),
                PropVal::PreRenderedHtml(_) => None,
            };
        }

        // Substitute `pname.<field>` occurrences inside compound expressions (e.g. `t.post.title`),
        // bailing out if bare `pname` or an unknown/JSX-valued `pname.<field>` is accessed!
        let base_sp = u.span();
        let base_start = base_sp.start as usize;
        let base_end = base_sp.end as usize;
        let mut collector = ParamSubstCollector {
            pname,
            prop_env,
            base_start,
            scope: ScopeStack::new(),
            edits: Vec::new(),
            failed: false,
        };
        collector.visit_expression(u);
        if collector.failed {
            return None;
        }
        let slice = &self.source[base_start..base_end];
        if collector.edits.is_empty() {
            Some(slice.to_string())
        } else {
            Some(apply_text_edits(slice, &collector.edits))
        }
    }
}

fn is_jsx_valued_prop_expr<'a>(expr: &Expression<'a>, env: &HonoJsxEnv<'a>) -> bool {
    match unwrap_parens(expr) {
        Expression::ArrayExpression(arr) => {
            !arr.elements.is_empty()
                && arr
                    .elements
                    .iter()
                    .all(|el| el.as_expression().is_some_and(|e| is_jsx_valued_prop_expr(e, env)))
        }
        other => is_root_jsx_or_html_call(other, env),
    }
}

fn lookup_param_prop<'a, 'b>(
    expr: &Expression<'a>,
    param_name: Option<&'a str>,
    prop_env: &'b FxHashMap<String, PropVal>,
) -> Option<&'b PropVal> {
    let pname = param_name?;
    let Expression::StaticMemberExpression(me) = unwrap_parens(expr) else {
        return None;
    };
    if me.optional {
        return None;
    }
    let Expression::Identifier(obj) = unwrap_parens(&me.object) else {
        return None;
    };
    if obj.name.as_str() == pname {
        prop_env.get(me.property.name.as_str())
    } else {
        None
    }
}

fn static_prop_key<'a>(key: &'a PropertyKey<'a>) -> Option<&'a str> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
        PropertyKey::StringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

fn expr_has_forbidden_ssr_constructs(expr: &Expression<'_>) -> bool {
    struct Check {
        bad: bool,
    }
    impl<'a> Visit<'a> for Check {
        fn visit_await_expression(&mut self, _: &oxc_ast::ast::AwaitExpression<'a>) {
            self.bad = true;
        }
        fn visit_yield_expression(&mut self, _: &oxc_ast::ast::YieldExpression<'a>) {
            self.bad = true;
        }
        fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
            self.bad = true;
        }
        fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
            self.bad = true;
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name == "arguments" {
                self.bad = true;
            }
        }
    }
    let mut chk = Check { bad: false };
    chk.visit_expression(expr);
    chk.bad
}

struct ParamSubstCollector<'a, 'b> {
    pname: &'a str,
    prop_env: &'b FxHashMap<String, PropVal>,
    base_start: usize,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    failed: bool,
}

impl<'a> Visit<'a> for ParamSubstCollector<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        let target = self.pname;
        let pred = |n: &str| n == target;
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
        let target = self.pname;
        let pred = |n: &str| n == target;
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
        let target = self.pname;
        let pred = |n: &str| n == target;
        for s in &block.body {
            push_stmt_decl_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if !self.scope.is_shadowed(self.pname)
            && !me.optional
            && let Expression::Identifier(obj) = unwrap_parens(&me.object)
            && obj.name.as_str() == self.pname
        {
            let repl = match self.prop_env.get(me.property.name.as_str()) {
                Some(PropVal::StaticStr(s)) => js_string_literal(s),
                Some(PropVal::JsExpr(js)) => format!("({js})"),
                None => "undefined".to_string(),
                Some(PropVal::PreRenderedHtml(_)) => {
                    self.failed = true;
                    return;
                }
            };
            let sp = me.span;
            self.edits.push(TextEdit::new(
                sp.start as usize - self.base_start,
                sp.end as usize - self.base_start,
                repl,
            ));
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if !self.scope.is_shadowed(self.pname) && id.name.as_str() == self.pname {
            // Bare or computed access to `props` -> bail out safely.
            self.failed = true;
        }
    }
}
