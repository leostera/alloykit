use alloyc_mir::{
    pick_safe_prefix, push_binding_names, push_stmt_decl_names, unwrap_parens, ByteSpan,
    ScopeStack, SpanSet, TextEdit,
};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, ArrowFunctionExpression, AssignmentTarget, BindingPattern,
    BlockStatement, CallExpression, Expression, Function, FunctionBody, ObjectPropertyKind,
    Program, PropertyKey, SimpleAssignmentTarget, Statement, VariableDeclaration,
    VariableDeclarator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MIN_LAZY_CJS_TRANSITIVE_BYTES: usize = 1024;

#[derive(Debug, Default)]
pub struct CjsShakeOutput {
    pub edits: Vec<TextEdit>,
    pub pruned_exports: usize,
    pub deleted_modules: usize,
}

impl CjsShakeOutput {
    pub fn total_sites(&self) -> usize {
        self.pruned_exports + self.deleted_modules
    }
}

#[derive(Debug, Default)]
pub struct LazyCjsOutput {
    pub edits: Vec<TextEdit>,
    pub deferred_modules: usize,
    pub rewritten_reads: usize,
}

struct CjsModule<'a> {
    stmt_idx: usize,
    decl_idx: usize,
    exports_param: Option<&'a str>,
    module_param: Option<&'a str>,
    body: &'a FunctionBody<'a>,
    body_bytes: usize,
}

struct CjsEnv<'a> {
    to_esm_helper: Option<&'a str>,
    name_helper: Option<&'a str>,
    modules: FxHashMap<&'a str, CjsModule<'a>>,
    exported_names: FxHashSet<&'a str>,
    top_decl_counts: FxHashMap<&'a str, usize>,
    reassigned_top: FxHashSet<&'a str>,
}

fn collect_binding_names_vec<'a>(pat: &'a BindingPattern<'a>, out: &mut Vec<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_names_vec(&p.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names_vec(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_names_vec(bp, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names_vec(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(ap) => collect_binding_names_vec(&ap.left, out),
    }
}

fn push_decl_names_vec<'a>(decl: &'a oxc_ast::ast::Declaration<'a>, out: &mut Vec<&'a str>) {
    match decl {
        oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_binding_names_vec(&d.id, out);
            }
        }
        oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.push(id.name.as_str());
            }
        }
        oxc_ast::ast::Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.push(id.name.as_str());
            }
        }
        _ => {}
    }
}

fn push_fn_params<'a>(params: &oxc_ast::ast::FormalParameters<'a>, scopes: &mut ScopeStack<'a>) {
    for p in &params.items {
        push_binding_names(&p.pattern, scopes);
    }
    if let Some(rest) = &params.rest {
        push_binding_names(&rest.rest.argument, scopes);
    }
}

/// Push all function-scoped `var` and direct declaration names inside a function body,
/// descending into blocks, `if`, loops, `switch`, and `try/catch` without crossing nested functions.
fn push_hoisted_var_names<'a>(stmts: &[Statement<'a>], scopes: &mut ScopeStack<'a>) {
    push_stmt_decl_names(stmts, scopes);
    fn walk_stmt<'a>(stmt: &Statement<'a>, scopes: &mut ScopeStack<'a>) {
        match stmt {
            Statement::VariableDeclaration(vd)
                if vd.kind == oxc_ast::ast::VariableDeclarationKind::Var =>
            {
                for d in &vd.declarations {
                    push_binding_names(&d.id, scopes);
                }
            }
            Statement::BlockStatement(b) => {
                for s in &b.body {
                    walk_stmt(s, scopes);
                }
            }
            Statement::IfStatement(ifs) => {
                walk_stmt(&ifs.consequent, scopes);
                if let Some(a) = &ifs.alternate {
                    walk_stmt(a, scopes);
                }
            }
            Statement::ForStatement(f) => {
                if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &f.init
                    && vd.kind == oxc_ast::ast::VariableDeclarationKind::Var
                {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, scopes);
                    }
                }
                walk_stmt(&f.body, scopes);
            }
            Statement::ForInStatement(f) => {
                if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left
                    && vd.kind == oxc_ast::ast::VariableDeclarationKind::Var
                {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, scopes);
                    }
                }
                walk_stmt(&f.body, scopes);
            }
            Statement::ForOfStatement(f) => {
                if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left
                    && vd.kind == oxc_ast::ast::VariableDeclarationKind::Var
                {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, scopes);
                    }
                }
                walk_stmt(&f.body, scopes);
            }
            Statement::WhileStatement(w) => walk_stmt(&w.body, scopes),
            Statement::DoWhileStatement(w) => walk_stmt(&w.body, scopes),
            Statement::LabeledStatement(l) => walk_stmt(&l.body, scopes),
            Statement::TryStatement(t) => {
                for s in &t.block.body {
                    walk_stmt(s, scopes);
                }
                if let Some(h) = &t.handler {
                    for s in &h.body.body {
                        walk_stmt(s, scopes);
                    }
                }
                if let Some(f) = &t.finalizer {
                    for s in &f.body {
                        walk_stmt(s, scopes);
                    }
                }
            }
            Statement::SwitchStatement(sw) => {
                for c in &sw.cases {
                    for s in &c.consequent {
                        walk_stmt(s, scopes);
                    }
                }
            }
            _ => {}
        }
    }
    for s in stmts {
        walk_stmt(s, scopes);
    }
}

/// Detect esbuild/Bun `__commonJS` and `__toESM` helpers and collect all top-level CJS module thunks.
fn analyze_cjs_env<'a>(program: &'a Program<'a>, source: &'a str) -> Option<CjsEnv<'a>> {
    let mut exported_names: FxHashSet<&'a str> = FxHashSet::default();
    let mut top_decl_counts: FxHashMap<&'a str, usize> = FxHashMap::default();

    for stmt in &program.body {
        match stmt {
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    if let oxc_ast::ast::ModuleExportName::IdentifierReference(id) = &spec.local {
                        exported_names.insert(id.name.as_str());
                    }
                }
            }
            Statement::ExportDeclaration(exp) => {
                let mut names = Vec::new();
                push_decl_names_vec(&exp.declaration, &mut names);
                for n in names {
                    exported_names.insert(n);
                    *top_decl_counts.entry(n).or_default() += 1;
                }
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) =
                    &exp.declaration
                {
                    exported_names.insert(id.name.as_str());
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    let mut names = Vec::new();
                    collect_binding_names_vec(&d.id, &mut names);
                    for n in names {
                        *top_decl_counts.entry(n).or_default() += 1;
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    *top_decl_counts.entry(id.name.as_str()).or_default() += 1;
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    *top_decl_counts.entry(id.name.as_str()).or_default() += 1;
                }
            }
            _ => {}
        }
    }

    let mut cjs_helper: Option<&'a str> = None;
    let mut to_esm_helper: Option<&'a str> = None;
    let mut name_helper: Option<&'a str> = None;

    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        for d in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            let Some(init) = &d.init else { continue };
            let name = id.name.as_str();
            if top_decl_counts.get(name).copied().unwrap_or(0) != 1 {
                continue;
            }
            let sp = init.span();
            let text = &source[sp.start as usize..sp.end as usize];
            if cjs_helper.is_none() && is_cjs_helper_init(init, text) {
                cjs_helper = Some(name);
            } else if to_esm_helper.is_none() && is_to_esm_helper_init(init, text) {
                to_esm_helper = Some(name);
            } else if name_helper.is_none() && is_name_helper_init(init, text) {
                name_helper = Some(name);
            }
        }
    }

    let cjs_helper = cjs_helper?;

    let mut modules: FxHashMap<&'a str, CjsModule<'a>> = FxHashMap::default();
    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        for (decl_idx, d) in vd.declarations.iter().enumerate() {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            let name = id.name.as_str();
            if exported_names.contains(name)
                || top_decl_counts.get(name).copied().unwrap_or(0) != 1
            {
                continue;
            }
            let Some(init) = &d.init else { continue };
            let Some((exports_param, module_param, body)) = extract_cjs_factory(init, cjs_helper)
            else {
                continue;
            };
            let bsp = body.span;
            modules.insert(
                name,
                CjsModule {
                    stmt_idx,
                    decl_idx,
                    exports_param,
                    module_param,
                    body,
                    body_bytes: (bsp.end - bsp.start) as usize,
                },
            );
        }
    }

    if modules.is_empty() {
        return None;
    }

    let mut reassign = ReassignScanner {
        scopes: ScopeStack::new(),
        reassigned: FxHashSet::default(),
    };
    reassign.visit_program(program);
    modules.retain(|k, _| !reassign.reassigned.contains(k));
    if modules.is_empty() {
        return None;
    }

    Some(CjsEnv {
        to_esm_helper,
        name_helper,
        modules,
        exported_names,
        top_decl_counts,
        reassigned_top: reassign.reassigned,
    })
}

fn is_cjs_helper_init(init: &Expression<'_>, text: &str) -> bool {
    if text.len() > 260 || (!text.contains("exports:{}") && !text.contains("exports: {}")) {
        return false;
    }
    if !text.contains(".exports") {
        return false;
    }
    match unwrap_parens(init) {
        Expression::ArrowFunctionExpression(arr) => arr.params.items.len() == 2,
        Expression::FunctionExpression(f) => f.params.items.len() == 2,
        _ => false,
    }
}

fn is_to_esm_helper_init(init: &Expression<'_>, text: &str) -> bool {
    if text.len() > 360 || !text.contains("\"default\"") || !text.contains("__esModule") {
        return false;
    }
    match unwrap_parens(init) {
        Expression::ArrowFunctionExpression(arr) => (2..=3).contains(&arr.params.items.len()),
        Expression::FunctionExpression(f) => (2..=3).contains(&f.params.items.len()),
        _ => false,
    }
}

/// Match esbuild's `--keep-names` helper:
/// `var __name = (target, value) => __defProp(target, "name", { value, configurable: true });`
fn is_name_helper_init(init: &Expression<'_>, text: &str) -> bool {
    if text.len() > 160
        || !text.contains("\"name\"")
        || !text.contains("configurable")
        || !text.contains("value")
    {
        return false;
    }
    match unwrap_parens(init) {
        Expression::ArrowFunctionExpression(arr) => arr.params.items.len() == 2,
        Expression::FunctionExpression(f) => f.params.items.len() == 2,
        _ => false,
    }
}

fn extract_cjs_factory<'a>(
    init: &'a Expression<'a>,
    cjs_helper: &str,
) -> Option<(Option<&'a str>, Option<&'a str>, &'a FunctionBody<'a>)> {
    let Expression::CallExpression(call) = unwrap_parens(init) else {
        return None;
    };
    if call.optional || call.arguments.len() != 1 {
        return None;
    }
    let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
        return None;
    };
    if callee.name.as_str() != cjs_helper {
        return None;
    }
    let arg = call.arguments[0].as_expression()?;
    match unwrap_parens(arg) {
        Expression::ArrowFunctionExpression(arr) if !arr.r#async => {
            let ArrowFunctionBody::FunctionBody(body) = &arr.body else {
                return None;
            };
            let p0 = arr.params.items.first().and_then(|p| match &p.pattern {
                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                _ => None,
            });
            let p1 = arr.params.items.get(1).and_then(|p| match &p.pattern {
                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                _ => None,
            });
            Some((p0, p1, body))
        }
        Expression::FunctionExpression(f) if !f.r#async && !f.generator => {
            let body = f.body.as_deref()?;
            let p0 = f.params.items.first().and_then(|p| match &p.pattern {
                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                _ => None,
            });
            let p1 = f.params.items.get(1).and_then(|p| match &p.pattern {
                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                _ => None,
            });
            Some((p0, p1, body))
        }
        Expression::ObjectExpression(obj) if obj.properties.len() == 1 => {
            let ObjectPropertyKind::ObjectProperty(prop) = &obj.properties[0] else {
                return None;
            };
            let Expression::FunctionExpression(f) = unwrap_parens(&prop.value) else {
                return None;
            };
            if f.r#async || f.generator {
                return None;
            }
            let body = f.body.as_deref()?;
            let p0 = f.params.items.first().and_then(|p| match &p.pattern {
                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                _ => None,
            });
            let p1 = f.params.items.get(1).and_then(|p| match &p.pattern {
                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                _ => None,
            });
            Some((p0, p1, body))
        }
        _ => None,
    }
}

struct ReassignScanner<'a> {
    scopes: ScopeStack<'a>,
    reassigned: FxHashSet<&'a str>,
}

impl<'a> Visit<'a> for ReassignScanner<'a> {
    fn visit_block_statement(&mut self, b: &BlockStatement<'a>) {
        let mark = self.scopes.mark();
        push_stmt_decl_names(&b.body, &mut self.scopes);
        walk::walk_block_statement(self, b);
        self.scopes.pop_to(mark);
    }
    fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scopes.mark();
        if let Some(id) = &f.id {
            self.scopes.push(id.name.as_str());
        }
        push_fn_params(&f.params, &mut self.scopes);
        if let Some(body) = &f.body {
            push_hoisted_var_names(&body.statements, &mut self.scopes);
        }
        walk::walk_function(self, f, flags);
        self.scopes.pop_to(mark);
    }
    fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
        let mark = self.scopes.mark();
        push_fn_params(&f.params, &mut self.scopes);
        if let ArrowFunctionBody::FunctionBody(fb) = &f.body {
            push_hoisted_var_names(&fb.statements, &mut self.scopes);
        }
        walk::walk_arrow_function_expression(self, f);
        self.scopes.pop_to(mark);
    }
    fn visit_for_statement(&mut self, f: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scopes.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &f.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scopes);
            }
        }
        walk::walk_for_statement(self, f);
        self.scopes.pop_to(mark);
    }
    fn visit_for_in_statement(&mut self, f: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scopes.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scopes);
            }
        }
        walk::walk_for_in_statement(self, f);
        self.scopes.pop_to(mark);
    }
    fn visit_for_of_statement(&mut self, f: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scopes.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scopes);
            }
        }
        walk::walk_for_of_statement(self, f);
        self.scopes.pop_to(mark);
    }
    fn visit_catch_clause(&mut self, c: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scopes.mark();
        if let Some(param) = &c.param {
            push_binding_names(&param.pattern, &mut self.scopes);
        }
        push_stmt_decl_names(&c.body.body, &mut self.scopes);
        walk::walk_catch_clause(self, c);
        self.scopes.pop_to(mark);
    }
    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &expr.left
            && !self.scopes.is_shadowed(id.name.as_str())
        {
            self.reassigned.insert(id.name.as_str());
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument
            && !self.scopes.is_shadowed(id.name.as_str())
        {
            self.reassigned.insert(id.name.as_str());
        }
        walk::walk_update_expression(self, expr);
    }
}

fn count_cjs_calls<'a>(
    program: &'a Program<'a>,
    modules: &FxHashMap<&'a str, CjsModule<'a>>,
) -> FxHashMap<&'a str, usize> {
    struct Counter<'a, 'b> {
        modules: &'b FxHashMap<&'a str, CjsModule<'a>>,
        counts: FxHashMap<&'a str, usize>,
        scopes: ScopeStack<'a>,
    }
    impl<'a> Visit<'a> for Counter<'a, '_> {
        fn visit_block_statement(&mut self, b: &BlockStatement<'a>) {
            let mark = self.scopes.mark();
            push_stmt_decl_names(&b.body, &mut self.scopes);
            walk::walk_block_statement(self, b);
            self.scopes.pop_to(mark);
        }
        fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            let mark = self.scopes.mark();
            if let Some(id) = &f.id {
                self.scopes.push(id.name.as_str());
            }
            push_fn_params(&f.params, &mut self.scopes);
            if let Some(body) = &f.body {
                push_stmt_decl_names(&body.statements, &mut self.scopes);
            }
            walk::walk_function(self, f, flags);
            self.scopes.pop_to(mark);
        }
        fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
            let mark = self.scopes.mark();
            push_fn_params(&f.params, &mut self.scopes);
            if let ArrowFunctionBody::FunctionBody(fb) = &f.body {
                push_stmt_decl_names(&fb.statements, &mut self.scopes);
            }
            walk::walk_arrow_function_expression(self, f);
            self.scopes.pop_to(mark);
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let name = id.name.as_str();
            if !self.scopes.is_shadowed(name) && self.modules.contains_key(name) {
                *self.counts.entry(name).or_default() += 1;
            }
        }
    }
    let mut c = Counter {
        modules,
        counts: FxHashMap::default(),
        scopes: ScopeStack::new(),
    };
    c.visit_program(program);
    c.counts
}

fn has_zero_free_writes<'a>(m: &CjsModule<'a>) -> bool {
    struct FreeWriteCheck<'a> {
        scopes: ScopeStack<'a>,
        ok: bool,
    }
    impl<'a> FreeWriteCheck<'a> {
        fn check_target(&mut self, t: &AssignmentTarget<'a>) {
            match t {
                AssignmentTarget::AssignmentTargetIdentifier(id) => {
                    if !self.scopes.is_shadowed(id.name.as_str()) {
                        self.ok = false;
                    }
                }
                AssignmentTarget::StaticMemberExpression(me) => self.check_root_local(&me.object),
                AssignmentTarget::ComputedMemberExpression(me) => self.check_root_local(&me.object),
                AssignmentTarget::ArrayAssignmentTarget(_)
                | AssignmentTarget::ObjectAssignmentTarget(_) => {}
                _ => self.ok = false,
            }
        }
        fn check_root_local(&mut self, expr: &Expression<'a>) {
            match unwrap_parens(expr) {
                Expression::Identifier(id) => {
                    if !self.scopes.is_shadowed(id.name.as_str()) {
                        self.ok = false;
                    }
                }
                Expression::ThisExpression(_) => {}
                Expression::StaticMemberExpression(me) => self.check_root_local(&me.object),
                Expression::ComputedMemberExpression(me) => self.check_root_local(&me.object),
                _ => self.ok = false,
            }
        }
    }
    impl<'a> Visit<'a> for FreeWriteCheck<'a> {
        fn visit_block_statement(&mut self, b: &BlockStatement<'a>) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            push_stmt_decl_names(&b.body, &mut self.scopes);
            walk::walk_block_statement(self, b);
            self.scopes.pop_to(mark);
        }
        fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            if let Some(id) = &f.id {
                self.scopes.push(id.name.as_str());
            }
            push_fn_params(&f.params, &mut self.scopes);
            if let Some(body) = &f.body {
                push_hoisted_var_names(&body.statements, &mut self.scopes);
            }
            walk::walk_function(self, f, flags);
            self.scopes.pop_to(mark);
        }
        fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            push_fn_params(&f.params, &mut self.scopes);
            if let ArrowFunctionBody::FunctionBody(fb) = &f.body {
                push_hoisted_var_names(&fb.statements, &mut self.scopes);
            }
            walk::walk_arrow_function_expression(self, f);
            self.scopes.pop_to(mark);
        }
        fn visit_class(&mut self, c: &oxc_ast::ast::Class<'a>) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            if let Some(id) = &c.id {
                self.scopes.push(id.name.as_str());
            }
            walk::walk_class(self, c);
            self.scopes.pop_to(mark);
        }
        fn visit_switch_statement(&mut self, sw: &oxc_ast::ast::SwitchStatement<'a>) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            for case in &sw.cases {
                push_stmt_decl_names(&case.consequent, &mut self.scopes);
            }
            walk::walk_switch_statement(self, sw);
            self.scopes.pop_to(mark);
        }
        fn visit_for_statement(&mut self, f: &oxc_ast::ast::ForStatement<'a>) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &f.init {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scopes);
                }
            }
            walk::walk_for_statement(self, f);
            self.scopes.pop_to(mark);
        }
        fn visit_for_in_statement(&mut self, f: &oxc_ast::ast::ForInStatement<'a>) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scopes);
                }
            }
            walk::walk_for_in_statement(self, f);
            self.scopes.pop_to(mark);
        }
        fn visit_for_of_statement(&mut self, f: &oxc_ast::ast::ForOfStatement<'a>) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scopes);
                }
            }
            walk::walk_for_of_statement(self, f);
            self.scopes.pop_to(mark);
        }
        fn visit_catch_clause(&mut self, c: &oxc_ast::ast::CatchClause<'a>) {
            if !self.ok {
                return;
            }
            let mark = self.scopes.mark();
            if let Some(param) = &c.param {
                push_binding_names(&param.pattern, &mut self.scopes);
            }
            push_stmt_decl_names(&c.body.body, &mut self.scopes);
            walk::walk_catch_clause(self, c);
            self.scopes.pop_to(mark);
        }
        fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
            if !self.ok {
                return;
            }
            self.check_target(&expr.left);
            walk::walk_assignment_expression(self, expr);
        }
        fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
            if !self.ok {
                return;
            }
            match &expr.argument {
                SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                    if !self.scopes.is_shadowed(id.name.as_str()) {
                        self.ok = false;
                    }
                }
                SimpleAssignmentTarget::StaticMemberExpression(me) => {
                    self.check_root_local(&me.object);
                }
                SimpleAssignmentTarget::ComputedMemberExpression(me) => {
                    self.check_root_local(&me.object);
                }
                _ => self.ok = false,
            }
            walk::walk_update_expression(self, expr);
        }
    }

    let mut chk = FreeWriteCheck {
        scopes: ScopeStack::new(),
        ok: true,
    };
    if let Some(p) = m.exports_param {
        chk.scopes.push(p);
    }
    if let Some(p) = m.module_param {
        chk.scopes.push(p);
    }
    push_hoisted_var_names(&m.body.statements, &mut chk.scopes);
    for s in &m.body.statements {
        chk.visit_statement(s);
        if !chk.ok {
            return false;
        }
    }
    chk.ok
}

fn compute_pure_on_init<'a>(
    env: &CjsEnv<'a>,
    call_counts: &FxHashMap<&'a str, usize>,
) -> FxHashSet<&'a str> {
    let mut zero_free_write: FxHashSet<&'a str> = FxHashSet::default();
    for (&name, m) in &env.modules {
        if has_zero_free_writes(m) {
            zero_free_write.insert(name);
        }
    }

    // Greatest fixed point over zero-free-write modules so mutually recursive pure CJS
    // module pairs (e.g. semver's `Range <-> Comparator`) are soundly proven pure-on-init.
    let mut pure: FxHashSet<&'a str> = zero_free_write.clone();
    loop {
        let prev_len = pure.len();
        let snapshot: Vec<&'a str> = pure.iter().copied().collect();
        for name in snapshot {
            let Some(m) = env.modules.get(name) else {
                pure.remove(name);
                continue;
            };
            if !is_module_init_pure(m, env, &pure, &zero_free_write, call_counts) {
                pure.remove(name);
            }
        }
        if pure.len() == prev_len {
            break;
        }
    }
    pure
}

fn is_module_init_pure<'a>(
    m: &CjsModule<'a>,
    env: &CjsEnv<'a>,
    pure: &FxHashSet<&'a str>,
    zero_free_write: &FxHashSet<&'a str>,
    call_counts: &FxHashMap<&'a str, usize>,
) -> bool {
    let mut locals: FxHashSet<&'a str> = FxHashSet::default();
    let mut local_fns: FxHashSet<&'a str> = FxHashSet::default();
    let mut excl_mod_locals: FxHashSet<&'a str> = FxHashSet::default();

    if let Some(p) = m.exports_param {
        locals.insert(p);
    }
    if let Some(p) = m.module_param {
        locals.insert(p);
    }
    for s in &m.body.statements {
        match s {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    let mut ns = Vec::new();
                    collect_binding_names_vec(&d.id, &mut ns);
                    for n in ns {
                        locals.insert(n);
                    }
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        match unwrap_parens(init) {
                            Expression::FunctionExpression(_)
                            | Expression::ArrowFunctionExpression(_) => {
                                local_fns.insert(id.name.as_str());
                            }
                            Expression::CallExpression(call)
                                if !call.optional && call.arguments.len() == 2 =>
                            {
                                if let Expression::Identifier(cid) = unwrap_parens(&call.callee)
                                    && env.name_helper == Some(cid.name.as_str())
                                    && call
                                        .arguments
                                        .first()
                                        .and_then(Argument::as_expression)
                                        .is_some_and(|e| {
                                            matches!(
                                                unwrap_parens(e),
                                                Expression::FunctionExpression(_)
                                                    | Expression::ArrowFunctionExpression(_)
                                            )
                                        })
                                {
                                    local_fns.insert(id.name.as_str());
                                }
                            }
                            Expression::CallExpression(call)
                                if !call.optional && call.arguments.is_empty() =>
                            {
                                if let Expression::Identifier(cid) = unwrap_parens(&call.callee) {
                                    let cname = cid.name.as_str();
                                    if pure.contains(cname)
                                        && zero_free_write.contains(cname)
                                        && call_counts.get(cname).copied().unwrap_or(0) == 1
                                    {
                                        excl_mod_locals.insert(id.name.as_str());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    locals.insert(id.name.as_str());
                    local_fns.insert(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    locals.insert(id.name.as_str());
                }
            }
            _ => {}
        }
    }

    for s in &m.body.statements {
        if !stmt_is_init_pure(s, &locals, &local_fns, &excl_mod_locals, env, pure) {
            return false;
        }
    }
    true
}

fn is_pure_class_static_block(
    sb: &oxc_ast::ast::StaticBlock<'_>,
    env: &CjsEnv<'_>,
) -> bool {
    let Some(name_helper) = env.name_helper else {
        return false;
    };
    !sb.body.is_empty()
        && sb.body.iter().all(|st| {
            let Statement::ExpressionStatement(es) = st else {
                return false;
            };
            let Expression::CallExpression(call) = unwrap_parens(&es.expression) else {
                return false;
            };
            !call.optional
                && call.arguments.len() == 2
                && matches!(unwrap_parens(&call.callee), Expression::Identifier(id) if id.name.as_str() == name_helper)
                && call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .is_some_and(|e| matches!(unwrap_parens(e), Expression::ThisExpression(_)))
                && call
                    .arguments
                    .get(1)
                    .and_then(Argument::as_expression)
                    .is_some_and(|e| matches!(unwrap_parens(e), Expression::StringLiteral(_)))
        })
}

fn stmt_is_init_pure<'a>(
    stmt: &'a Statement<'a>,
    locals: &FxHashSet<&'a str>,
    local_fns: &FxHashSet<&'a str>,
    excl_mod_locals: &FxHashSet<&'a str>,
    env: &CjsEnv<'a>,
    pure: &FxHashSet<&'a str>,
) -> bool {
    match stmt {
        Statement::EmptyStatement(_) | Statement::FunctionDeclaration(_) => true,
        Statement::ClassDeclaration(c) => {
            c.heritage.as_ref().is_none_or(|h| {
                expr_is_init_pure(&h.expression, locals, local_fns, excl_mod_locals, env, pure)
            }) && c.body.body.iter().all(|el| match el {
                oxc_ast::ast::ClassElement::StaticBlock(sb) => is_pure_class_static_block(sb, env),
                oxc_ast::ast::ClassElement::PropertyDefinition(p) if p.r#static => {
                    p.value.as_ref().is_none_or(|v| {
                        expr_is_init_pure(v, locals, local_fns, excl_mod_locals, env, pure)
                    })
                }
                _ => true,
            })
        }
        Statement::VariableDeclaration(vd) => vd.declarations.iter().all(|d| {
            d.init.as_ref().is_none_or(|init| {
                expr_is_init_pure(init, locals, local_fns, excl_mod_locals, env, pure)
            })
        }),
        Statement::ExpressionStatement(es) => {
            expr_is_init_pure(&es.expression, locals, local_fns, excl_mod_locals, env, pure)
        }
        Statement::BlockStatement(b) => b
            .body
            .iter()
            .all(|s| stmt_is_init_pure(s, locals, local_fns, excl_mod_locals, env, pure)),
        Statement::IfStatement(ifs) => {
            expr_is_init_pure(&ifs.test, locals, local_fns, excl_mod_locals, env, pure)
                && stmt_is_init_pure(
                    &ifs.consequent,
                    locals,
                    local_fns,
                    excl_mod_locals,
                    env,
                    pure,
                )
                && ifs.alternate.as_ref().is_none_or(|a| {
                    stmt_is_init_pure(a, locals, local_fns, excl_mod_locals, env, pure)
                })
        }
        Statement::ForStatement(f) => {
            let mut ext_locals = locals.clone();
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &f.init {
                for d in &vd.declarations {
                    let mut ns = Vec::new();
                    collect_binding_names_vec(&d.id, &mut ns);
                    for n in ns {
                        ext_locals.insert(n);
                    }
                    if let Some(init) = &d.init
                        && !expr_is_init_pure(
                            init,
                            &ext_locals,
                            local_fns,
                            excl_mod_locals,
                            env,
                            pure,
                        )
                    {
                        return false;
                    }
                }
            } else if let Some(init) = &f.init
                && let Some(e) = init.as_expression()
                && !expr_is_init_pure(e, &ext_locals, local_fns, excl_mod_locals, env, pure)
            {
                return false;
            }
            f.test.as_ref().is_none_or(|t| {
                expr_is_init_pure(t, &ext_locals, local_fns, excl_mod_locals, env, pure)
            }) && f.update.as_ref().is_none_or(|u| {
                expr_is_init_pure(u, &ext_locals, local_fns, excl_mod_locals, env, pure)
            }) && stmt_is_init_pure(&f.body, &ext_locals, local_fns, excl_mod_locals, env, pure)
        }
        Statement::ForInStatement(f) => {
            let mut ext_locals = locals.clone();
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
                for d in &vd.declarations {
                    let mut ns = Vec::new();
                    collect_binding_names_vec(&d.id, &mut ns);
                    for n in ns {
                        ext_locals.insert(n);
                    }
                }
            }
            expr_is_init_pure(&f.right, &ext_locals, local_fns, excl_mod_locals, env, pure)
                && stmt_is_init_pure(&f.body, &ext_locals, local_fns, excl_mod_locals, env, pure)
        }
        Statement::ForOfStatement(f) if !f.r#await => {
            let mut ext_locals = locals.clone();
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
                for d in &vd.declarations {
                    let mut ns = Vec::new();
                    collect_binding_names_vec(&d.id, &mut ns);
                    for n in ns {
                        ext_locals.insert(n);
                    }
                }
            }
            expr_is_init_pure(&f.right, &ext_locals, local_fns, excl_mod_locals, env, pure)
                && stmt_is_init_pure(&f.body, &ext_locals, local_fns, excl_mod_locals, env, pure)
        }
        Statement::ReturnStatement(r) => r.argument.as_ref().is_none_or(|a| {
            expr_is_init_pure(a, locals, local_fns, excl_mod_locals, env, pure)
        }),
        _ => false,
    }
}

fn is_pure_global_ident(name: &str) -> bool {
    matches!(
        name,
        "undefined"
            | "NaN"
            | "Infinity"
            | "Object"
            | "Array"
            | "String"
            | "Number"
            | "Boolean"
            | "BigInt"
            | "Symbol"
            | "Math"
            | "RegExp"
            | "Map"
            | "Set"
            | "WeakMap"
            | "WeakSet"
            | "Error"
            | "TypeError"
            | "RangeError"
            | "SyntaxError"
            | "JSON"
            | "Uint8Array"
            | "Int32Array"
            | "ArrayBuffer"
            | "TextEncoder"
            | "TextDecoder"
            | "parseInt"
            | "parseFloat"
            | "isNaN"
            | "isFinite"
            | "process"
    )
}

fn expr_is_init_pure<'a>(
    expr: &'a Expression<'a>,
    locals: &FxHashSet<&'a str>,
    local_fns: &FxHashSet<&'a str>,
    excl_mod_locals: &FxHashSet<&'a str>,
    env: &CjsEnv<'a>,
    pure: &FxHashSet<&'a str>,
) -> bool {
    match unwrap_parens(expr) {
        Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::ClassExpression(c) => {
            c.heritage.as_ref().is_none_or(|h| {
                expr_is_init_pure(&h.expression, locals, local_fns, excl_mod_locals, env, pure)
            }) && c.body.body.iter().all(|el| match el {
                oxc_ast::ast::ClassElement::StaticBlock(sb) => is_pure_class_static_block(sb, env),
                oxc_ast::ast::ClassElement::PropertyDefinition(p) if p.r#static => {
                    p.value.as_ref().is_none_or(|v| {
                        expr_is_init_pure(v, locals, local_fns, excl_mod_locals, env, pure)
                    })
                }
                _ => true,
            })
        }
        Expression::Identifier(id) => {
            let n = id.name.as_str();
            locals.contains(n)
                || is_pure_global_ident(n)
                || env.modules.contains_key(n)
                || env.to_esm_helper == Some(n)
                || env.name_helper == Some(n)
        }
        Expression::TemplateLiteral(t) => t
            .expressions
            .iter()
            .all(|e| expr_is_init_pure(e, locals, local_fns, excl_mod_locals, env, pure)),
        Expression::ArrayExpression(arr) => arr.elements.iter().all(|el| match el {
            oxc_ast::ast::ArrayExpressionElement::Elision(_) => true,
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(sp) => {
                expr_is_init_pure(&sp.argument, locals, local_fns, excl_mod_locals, env, pure)
            }
            other => other.as_expression().is_some_and(|e| {
                expr_is_init_pure(e, locals, local_fns, excl_mod_locals, env, pure)
            }),
        }),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(op) => {
                let key_ok = match op.key.as_expression() {
                    Some(e) => expr_is_init_pure(e, locals, local_fns, excl_mod_locals, env, pure),
                    None => true,
                };
                key_ok
                    && expr_is_init_pure(
                        &op.value,
                        locals,
                        local_fns,
                        excl_mod_locals,
                        env,
                        pure,
                    )
            }
            ObjectPropertyKind::SpreadProperty(sp) => {
                expr_is_init_pure(&sp.argument, locals, local_fns, excl_mod_locals, env, pure)
            }
            _ => true,
        }),
        Expression::UnaryExpression(u) => {
            if u.operator == oxc_ast::ast::UnaryOperator::Delete {
                return false;
            }
            if u.operator == oxc_ast::ast::UnaryOperator::Typeof {
                return true;
            }
            expr_is_init_pure(&u.argument, locals, local_fns, excl_mod_locals, env, pure)
        }
        Expression::BinaryExpression(b) => {
            expr_is_init_pure(&b.left, locals, local_fns, excl_mod_locals, env, pure)
                && expr_is_init_pure(&b.right, locals, local_fns, excl_mod_locals, env, pure)
        }
        Expression::LogicalExpression(l) => {
            expr_is_init_pure(&l.left, locals, local_fns, excl_mod_locals, env, pure)
                && expr_is_init_pure(&l.right, locals, local_fns, excl_mod_locals, env, pure)
        }
        Expression::ConditionalExpression(c) => {
            expr_is_init_pure(&c.test, locals, local_fns, excl_mod_locals, env, pure)
                && expr_is_init_pure(&c.consequent, locals, local_fns, excl_mod_locals, env, pure)
                && expr_is_init_pure(&c.alternate, locals, local_fns, excl_mod_locals, env, pure)
        }
        Expression::SequenceExpression(s) => s
            .expressions
            .iter()
            .all(|e| expr_is_init_pure(e, locals, local_fns, excl_mod_locals, env, pure)),
        Expression::StaticMemberExpression(me) => {
            expr_is_init_pure(&me.object, locals, local_fns, excl_mod_locals, env, pure)
        }
        Expression::ComputedMemberExpression(me) => {
            expr_is_init_pure(&me.object, locals, local_fns, excl_mod_locals, env, pure)
                && expr_is_init_pure(
                    &me.expression,
                    locals,
                    local_fns,
                    excl_mod_locals,
                    env,
                    pure,
                )
        }
        Expression::AssignmentExpression(a) => {
            let left_ok = match &a.left {
                AssignmentTarget::ComputedMemberExpression(cme) => {
                    expr_is_init_pure(&cme.object, locals, local_fns, excl_mod_locals, env, pure)
                        && expr_is_init_pure(
                            &cme.expression,
                            locals,
                            local_fns,
                            excl_mod_locals,
                            env,
                            pure,
                        )
                }
                AssignmentTarget::StaticMemberExpression(sme) => {
                    expr_is_init_pure(&sme.object, locals, local_fns, excl_mod_locals, env, pure)
                }
                AssignmentTarget::AssignmentTargetIdentifier(_) => true,
                _ => false,
            };
            left_ok && expr_is_init_pure(&a.right, locals, local_fns, excl_mod_locals, env, pure)
        }
        Expression::UpdateExpression(u) => match &u.argument {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                locals.contains(id.name.as_str())
            }
            _ => false,
        },
        Expression::NewExpression(ne) => {
            let callee_ok = match unwrap_parens(&ne.callee) {
                Expression::Identifier(id) => {
                    matches!(
                        id.name.as_str(),
                        "RegExp"
                            | "Map"
                            | "Set"
                            | "WeakMap"
                            | "WeakSet"
                            | "Array"
                            | "Object"
                            | "Error"
                            | "TypeError"
                            | "RangeError"
                            | "SyntaxError"
                            | "Uint8Array"
                            | "Int32Array"
                            | "TextEncoder"
                            | "TextDecoder"
                    ) || locals.contains(id.name.as_str())
                }
                _ => false,
            };
            callee_ok
                && ne
                    .arguments
                    .iter()
                    .all(|a| arg_is_init_pure(a, locals, local_fns, excl_mod_locals, env, pure))
        }
        Expression::CallExpression(call) => {
            call_is_init_pure(call, locals, local_fns, excl_mod_locals, env, pure)
        }
        _ => false,
    }
}

fn arg_is_init_pure<'a>(
    arg: &'a Argument<'a>,
    locals: &FxHashSet<&'a str>,
    local_fns: &FxHashSet<&'a str>,
    excl_mod_locals: &FxHashSet<&'a str>,
    env: &CjsEnv<'a>,
    pure: &FxHashSet<&'a str>,
) -> bool {
    match arg {
        Argument::SpreadElement(sp) => {
            expr_is_init_pure(&sp.argument, locals, local_fns, excl_mod_locals, env, pure)
        }
        other => other.as_expression().is_some_and(|e| {
            expr_is_init_pure(e, locals, local_fns, excl_mod_locals, env, pure)
        }),
    }
}

fn call_is_init_pure<'a>(
    call: &'a CallExpression<'a>,
    locals: &FxHashSet<&'a str>,
    local_fns: &FxHashSet<&'a str>,
    excl_mod_locals: &FxHashSet<&'a str>,
    env: &CjsEnv<'a>,
    pure: &FxHashSet<&'a str>,
) -> bool {
    if !call
        .arguments
        .iter()
        .all(|a| arg_is_init_pure(a, locals, local_fns, excl_mod_locals, env, pure))
    {
        return false;
    }
    match unwrap_parens(&call.callee) {
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if call.arguments.is_empty() && pure.contains(name) {
                return true;
            }
            if env.to_esm_helper == Some(name) {
                return true;
            }
            // esbuild `--keep-names`: `__name(localFnOrClass, "Name")` only mutates the local
            // function/class object's own `.name` descriptor.
            if env.name_helper == Some(name) && call.arguments.len() == 2 {
                return call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .is_some_and(|e| {
                        matches!(
                            unwrap_parens(e),
                            Expression::FunctionExpression(_)
                                | Expression::ArrowFunctionExpression(_)
                                | Expression::ClassExpression(_)
                        ) || is_local_or_fresh_object(e, locals)
                    });
            }
            if local_fns.contains(name) {
                return true;
            }
            matches!(
                name,
                "Symbol"
                    | "Number"
                    | "String"
                    | "Boolean"
                    | "BigInt"
                    | "Array"
                    | "Object"
                    | "RegExp"
                    | "parseInt"
                    | "parseFloat"
                    | "isNaN"
                    | "isFinite"
            )
        }
        Expression::StaticMemberExpression(me) => {
            let prop = me.property.name.as_str();
            match unwrap_parens(&me.object) {
                Expression::Identifier(obj_id) => {
                    let obj = obj_id.name.as_str();
                    if obj == "Object"
                        && matches!(
                            prop,
                            "freeze"
                                | "seal"
                                | "create"
                                | "keys"
                                | "values"
                                | "entries"
                                | "fromEntries"
                                | "getOwnPropertyNames"
                                | "getOwnPropertyDescriptor"
                                | "getPrototypeOf"
                                | "assign"
                                | "defineProperty"
                                | "defineProperties"
                                | "hasOwn"
                        )
                    {
                        if matches!(prop, "assign" | "defineProperty" | "defineProperties") {
                            return call
                                .arguments
                                .first()
                                .and_then(Argument::as_expression)
                                .is_some_and(|e| is_local_or_fresh_object(e, locals));
                        }
                        return true;
                    }
                    if obj == "Array" && matches!(prop, "from" | "isArray" | "of") {
                        return true;
                    }
                    if obj == "Symbol" && matches!(prop, "for") {
                        return true;
                    }
                    if obj == "Math" || obj == "Number" || obj == "JSON" {
                        return true;
                    }
                    if excl_mod_locals.contains(obj) {
                        return true;
                    }
                    if locals.contains(obj) && is_safe_instance_method(prop) {
                        return true;
                    }
                    false
                }
                other => {
                    expr_is_init_pure(other, locals, local_fns, excl_mod_locals, env, pure)
                        && is_safe_instance_method(prop)
                }
            }
        }
        _ => false,
    }
}

fn is_local_or_fresh_object(expr: &Expression<'_>, locals: &FxHashSet<&str>) -> bool {
    match unwrap_parens(expr) {
        Expression::ObjectExpression(_) | Expression::ArrayExpression(_) => true,
        Expression::Identifier(id) => locals.contains(id.name.as_str()),
        Expression::StaticMemberExpression(me) => is_local_or_fresh_object(&me.object, locals),
        _ => false,
    }
}

fn is_safe_instance_method(prop: &str) -> bool {
    matches!(
        prop,
        "test"
            | "exec"
            | "replace"
            | "replaceAll"
            | "split"
            | "join"
            | "slice"
            | "concat"
            | "trim"
            | "toLowerCase"
            | "toUpperCase"
            | "startsWith"
            | "endsWith"
            | "includes"
            | "indexOf"
            | "map"
            | "filter"
            | "forEach"
            | "reduce"
            | "push"
            | "set"
            | "add"
            | "get"
            | "has"
            | "sort"
            | "reverse"
            | "toString"
            | "valueOf"
            | "bind"
    )
}

fn match_cjs_binding_init<'a>(init: &'a Expression<'a>, env: &CjsEnv<'a>) -> Option<(&'a str, bool)> {
    let Expression::CallExpression(call) = unwrap_parens(init) else {
        return None;
    };
    if call.optional {
        return None;
    }
    let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
        return None;
    };
    let cname = callee.name.as_str();
    if call.arguments.is_empty() && env.modules.contains_key(cname) {
        return Some((cname, false));
    }
    if env.to_esm_helper == Some(cname) && !call.arguments.is_empty() {
        let first = call.arguments[0].as_expression()?;
        let Expression::CallExpression(inner) = unwrap_parens(first) else {
            return None;
        };
        if !inner.optional
            && inner.arguments.is_empty()
            && let Expression::Identifier(req_id) = unwrap_parens(&inner.callee)
            && env.modules.contains_key(req_id.name.as_str())
        {
            return Some((req_id.name.as_str(), true));
        }
    }
    None
}

fn collect_strict_member_reads<'a>(
    program: &'a Program<'a>,
    ns: &str,
) -> Option<FxHashSet<&'a str>> {
    struct MemberScan<'a, 'b> {
        ns: &'b str,
        scopes: ScopeStack<'a>,
        props: FxHashSet<&'a str>,
        escaped: bool,
    }
    impl<'a> Visit<'a> for MemberScan<'a, '_> {
        fn visit_block_statement(&mut self, b: &BlockStatement<'a>) {
            if self.escaped {
                return;
            }
            let mark = self.scopes.mark();
            push_stmt_decl_names(&b.body, &mut self.scopes);
            walk::walk_block_statement(self, b);
            self.scopes.pop_to(mark);
        }
        fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            if self.escaped {
                return;
            }
            let mark = self.scopes.mark();
            if let Some(id) = &f.id {
                self.scopes.push(id.name.as_str());
            }
            push_fn_params(&f.params, &mut self.scopes);
            if let Some(body) = &f.body {
                push_stmt_decl_names(&body.statements, &mut self.scopes);
            }
            walk::walk_function(self, f, flags);
            self.scopes.pop_to(mark);
        }
        fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
            if self.escaped {
                return;
            }
            let mark = self.scopes.mark();
            push_fn_params(&f.params, &mut self.scopes);
            if let ArrowFunctionBody::FunctionBody(fb) = &f.body {
                push_stmt_decl_names(&fb.statements, &mut self.scopes);
            }
            walk::walk_arrow_function_expression(self, f);
            self.scopes.pop_to(mark);
        }
        fn visit_static_member_expression(
            &mut self,
            me: &oxc_ast::ast::StaticMemberExpression<'a>,
        ) {
            if self.escaped {
                return;
            }
            if let Expression::Identifier(id) = unwrap_parens(&me.object)
                && id.name.as_str() == self.ns
                && !self.scopes.is_shadowed(self.ns)
            {
                let prop = me.property.name.as_str();
                if matches!(
                    prop,
                    "default" | "__esModule" | "then" | "toString" | "valueOf"
                ) {
                    self.escaped = true;
                } else {
                    self.props.insert(prop);
                }
                return;
            }
            walk::walk_static_member_expression(self, me);
        }
        fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
            if self.escaped {
                return;
            }
            if let AssignmentTarget::StaticMemberExpression(me) = &expr.left
                && let Expression::Identifier(id) = unwrap_parens(&me.object)
                && id.name.as_str() == self.ns
                && !self.scopes.is_shadowed(self.ns)
            {
                self.escaped = true;
                return;
            }
            walk::walk_assignment_expression(self, expr);
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name.as_str() == self.ns && !self.scopes.is_shadowed(self.ns) {
                self.escaped = true;
            }
        }
    }

    let mut scan = MemberScan {
        ns,
        scopes: ScopeStack::new(),
        props: FxHashSet::default(),
        escaped: false,
    };
    scan.visit_program(program);
    if scan.escaped || scan.props.is_empty() {
        None
    } else {
        Some(scan.props)
    }
}

/// General CJS Barrel Export-Property Tree-Shaker & Dead CJS Module Pruning (`cjs_shake`).
pub fn run_cjs_shake_pass(program: &Program<'_>, source: &str) -> CjsShakeOutput {
    let Some(env) = analyze_cjs_env(program, source) else {
        return CjsShakeOutput::default();
    };
    let call_counts = count_cjs_calls(program, &env.modules);
    let pure_on_init = compute_pure_on_init(&env, &call_counts);

    let mut edits: Vec<TextEdit> = Vec::new();
    let mut claimed = SpanSet::new();
    let mut pruned_exports = 0usize;
    let mut deleted_cjs_call_spans: Vec<(usize, usize)> = Vec::new();
    let mut modified_barrel_names: FxHashSet<&str> = FxHashSet::default();

    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        for d in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            let ns = id.name.as_str();
            if env.exported_names.contains(ns)
                || env.top_decl_counts.get(ns).copied().unwrap_or(0) != 1
                || env.reassigned_top.contains(ns)
            {
                continue;
            }
            let Some(init) = &d.init else { continue };
            let Some((req_name, _is_to_esm)) = match_cjs_binding_init(init, &env) else {
                continue;
            };
            if call_counts.get(req_name).copied().unwrap_or(0) != 1 {
                continue;
            }
            let Some(used_props) = collect_strict_member_reads(program, ns) else {
                continue;
            };
            let Some(m) = env.modules.get(req_name) else {
                continue;
            };
            let Some(mod_param) = m.module_param else {
                continue;
            };
            if let Some(BarrelShakeResult {
                edits: barrel_edits,
                dropped_props,
                dropped_spans,
            }) = shake_barrel_module(m, mod_param, &used_props, &pure_on_init, source)
            {
                let mut ok = true;
                for e in &barrel_edits {
                    if !claimed.try_insert(ByteSpan::new(e.start, e.end)) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    edits.extend(barrel_edits);
                    pruned_exports += dropped_props;
                    deleted_cjs_call_spans.extend(dropped_spans);
                    modified_barrel_names.insert(req_name);
                }
            }
        }
    }

    let mut mod_refs: FxHashMap<&str, FxHashSet<&str>> = FxHashMap::default();
    for (&mname, m) in &env.modules {
        let refs = collect_module_refs_excluding(m.body, &env.modules, &deleted_cjs_call_spans);
        mod_refs.insert(mname, refs);
    }

    let mut root_refs: FxHashSet<&str> = FxHashSet::default();
    for stmt in &program.body {
        if let Statement::VariableDeclaration(vd) = stmt {
            let all_cjs = vd.declarations.iter().all(|d| {
                matches!(&d.id, BindingPattern::BindingIdentifier(id) if env.modules.contains_key(id.name.as_str()))
            });
            if all_cjs {
                continue;
            }
            for d in &vd.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id
                    && env.modules.contains_key(id.name.as_str())
                {
                    continue;
                }
                collect_expr_cjs_refs_in_decl(d, &env.modules, &mut root_refs);
            }
            continue;
        }
        collect_stmt_cjs_refs(stmt, &env.modules, &mut root_refs);
    }

    let mut reachable: FxHashSet<&str> = FxHashSet::default();
    let mut worklist: Vec<&str> = root_refs.into_iter().collect();
    while let Some(cur) = worklist.pop() {
        if !reachable.insert(cur) {
            continue;
        }
        if let Some(deps) = mod_refs.get(cur) {
            for &dep in deps {
                if !reachable.contains(dep) {
                    worklist.push(dep);
                }
            }
        }
    }

    let mut dead_by_stmt: FxHashMap<usize, Vec<&CjsModule<'_>>> = FxHashMap::default();
    for (&mname, m) in &env.modules {
        if !reachable.contains(mname) && !modified_barrel_names.contains(mname) {
            dead_by_stmt.entry(m.stmt_idx).or_default().push(m);
        }
    }

    let mut deleted_modules = 0usize;
    for (stmt_idx, mut dead_list) in dead_by_stmt {
        dead_list.sort_by_key(|m| m.decl_idx);
        let Statement::VariableDeclaration(vd) = &program.body[stmt_idx] else {
            continue;
        };
        if dead_list.len() == vd.declarations.len() {
            let sp = ByteSpan::new(vd.span.start as usize, vd.span.end as usize);
            if claimed.try_insert(sp) {
                edits.push(TextEdit::new(sp.start, sp.end, ""));
                deleted_modules += dead_list.len();
            }
        } else {
            let dead_indices: FxHashSet<usize> = dead_list.iter().map(|m| m.decl_idx).collect();
            let kept: Vec<&str> = vd
                .declarations
                .iter()
                .enumerate()
                .filter(|(i, _)| !dead_indices.contains(i))
                .map(|(_, d)| &source[d.span.start as usize..d.span.end as usize])
                .collect();
            if !kept.is_empty() {
                let first_start = vd.declarations[0].span.start as usize;
                let last_end = vd.declarations.last().unwrap().span.end as usize;
                let sp = ByteSpan::new(first_start, last_end);
                if claimed.try_insert(sp) {
                    edits.push(TextEdit::new(sp.start, sp.end, kept.join(",")));
                    deleted_modules += dead_list.len();
                }
            }
        }
    }

    CjsShakeOutput {
        edits,
        pruned_exports,
        deleted_modules,
    }
}

struct BarrelShakeResult {
    edits: Vec<TextEdit>,
    dropped_props: usize,
    dropped_spans: Vec<(usize, usize)>,
}

fn shake_barrel_module<'a>(
    m: &CjsModule<'a>,
    mod_param: &'a str,
    used_props: &FxHashSet<&'a str>,
    pure_on_init: &FxHashSet<&'a str>,
    source: &'a str,
) -> Option<BarrelShakeResult> {
    let stmts = &m.body.statements;
    if stmts.is_empty() {
        return None;
    }
    let last_stmt = stmts.last()?;
    let Statement::ExpressionStatement(es) = last_stmt else {
        return None;
    };
    let Expression::AssignmentExpression(assign) = unwrap_parens(&es.expression) else {
        return None;
    };
    if assign.operator != oxc_ast::ast::AssignmentOperator::Assign {
        return None;
    }
    let AssignmentTarget::StaticMemberExpression(lhs) = &assign.left else {
        return None;
    };
    let Expression::Identifier(lhs_obj) = unwrap_parens(&lhs.object) else {
        return None;
    };
    if lhs_obj.name.as_str() != mod_param || lhs.property.name.as_str() != "exports" {
        return None;
    }
    let Expression::ObjectExpression(obj) = unwrap_parens(&assign.right) else {
        return None;
    };

    for s in &stmts[..stmts.len() - 1] {
        match s {
            Statement::VariableDeclaration(_) | Statement::EmptyStatement(_) => {}
            Statement::ExpressionStatement(e)
                if matches!(&e.expression, Expression::StringLiteral(_)) => {}
            _ => return None,
        }
    }

    let mut kept_props: Vec<&str> = Vec::new();
    let mut dropped_props = 0usize;
    let mut live_locals: FxHashSet<&'a str> = FxHashSet::default();

    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            return None;
        };
        let key_name = match &op.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => {
                s.value.as_str()?
            }
            _ => return None,
        };
        if used_props.contains(key_name) {
            kept_props.push(&source[op.span.start as usize..op.span.end as usize]);
            collect_ident_refs_in_expr(&op.value, &mut live_locals);
        } else {
            if !is_pure_export_prop_value(&op.value) {
                return None;
            }
            dropped_props += 1;
        }
    }

    if dropped_props == 0 {
        return None;
    }

    let mut decl_map: FxHashMap<&'a str, &'a VariableDeclarator<'a>> = FxHashMap::default();
    let mut ordered_vds: Vec<&'a VariableDeclaration<'a>> = Vec::new();
    for s in &stmts[..stmts.len() - 1] {
        if let Statement::VariableDeclaration(vd) = s {
            ordered_vds.push(vd);
            for d in &vd.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id {
                    decl_map.insert(id.name.as_str(), d);
                } else {
                    return None;
                }
            }
        }
    }

    for (&name, d) in &decl_map {
        let removable = d
            .init
            .as_ref()
            .is_none_or(|init| is_removable_barrel_init(init, pure_on_init));
        if !removable {
            live_locals.insert(name);
        }
    }

    loop {
        let prev = live_locals.len();
        let snapshot: Vec<&'a str> = live_locals.iter().copied().collect();
        for name in snapshot {
            if let Some(d) = decl_map.get(name)
                && let Some(init) = &d.init
            {
                collect_ident_refs_in_expr(init, &mut live_locals);
            }
        }
        if live_locals.len() == prev {
            break;
        }
    }

    let mut edits = Vec::new();
    let mut dropped_spans = Vec::new();

    edits.push(TextEdit::new(
        obj.span.start as usize,
        obj.span.end as usize,
        format!("{{{}}}", kept_props.join(",")),
    ));

    for vd in ordered_vds {
        let mut kept_decls: Vec<&str> = Vec::new();
        let mut any_dropped = false;
        for d in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            if live_locals.contains(id.name.as_str()) {
                kept_decls.push(&source[d.span.start as usize..d.span.end as usize]);
            } else {
                any_dropped = true;
                dropped_spans.push((d.span.start as usize, d.span.end as usize));
            }
        }
        if any_dropped {
            if kept_decls.is_empty() {
                edits.push(TextEdit::new(
                    vd.span.start as usize,
                    vd.span.end as usize,
                    "",
                ));
            } else {
                let first_start = vd.declarations[0].span.start as usize;
                let last_end = vd.declarations.last().unwrap().span.end as usize;
                edits.push(TextEdit::new(first_start, last_end, kept_decls.join(",")));
            }
        }
    }

    Some(BarrelShakeResult {
        edits,
        dropped_props,
        dropped_spans,
    })
}

fn is_pure_export_prop_value(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::Identifier(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::StaticMemberExpression(me) => is_pure_export_prop_value(&me.object),
        _ => false,
    }
}

fn is_removable_barrel_init(init: &Expression<'_>, pure_on_init: &FxHashSet<&str>) -> bool {
    match unwrap_parens(init) {
        Expression::CallExpression(call) if !call.optional && call.arguments.is_empty() => {
            matches!(unwrap_parens(&call.callee), Expression::Identifier(id) if pure_on_init.contains(id.name.as_str()))
        }
        other => is_pure_export_prop_value(other),
    }
}

fn collect_ident_refs_in_expr<'a>(expr: &'a Expression<'a>, out: &mut FxHashSet<&'a str>) {
    struct Scan<'a, 'b> {
        out: &'b mut FxHashSet<&'a str>,
    }
    impl<'a> Visit<'a> for Scan<'a, '_> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            self.out.insert(id.name.as_str());
        }
    }
    let mut s = Scan { out };
    s.visit_expression(expr);
}

fn collect_module_refs_excluding<'a>(
    body: &'a FunctionBody<'a>,
    modules: &FxHashMap<&'a str, CjsModule<'a>>,
    excluded_spans: &[(usize, usize)],
) -> FxHashSet<&'a str> {
    struct Scan<'a, 'b> {
        modules: &'b FxHashMap<&'a str, CjsModule<'a>>,
        excluded: &'b [(usize, usize)],
        out: FxHashSet<&'a str>,
    }
    impl<'a> Visit<'a> for Scan<'a, '_> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let s = id.span.start as usize;
            let e = id.span.end as usize;
            if self.excluded.iter().any(|&(es, ee)| s >= es && e <= ee) {
                return;
            }
            let n = id.name.as_str();
            if self.modules.contains_key(n) {
                self.out.insert(n);
            }
        }
    }
    let mut s = Scan {
        modules,
        excluded: excluded_spans,
        out: FxHashSet::default(),
    };
    s.visit_function_body(body);
    s.out
}

fn collect_stmt_cjs_refs<'a>(
    stmt: &'a Statement<'a>,
    modules: &FxHashMap<&'a str, CjsModule<'a>>,
    out: &mut FxHashSet<&'a str>,
) {
    struct Scan<'a, 'b> {
        modules: &'b FxHashMap<&'a str, CjsModule<'a>>,
        out: &'b mut FxHashSet<&'a str>,
    }
    impl<'a> Visit<'a> for Scan<'a, '_> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let n = id.name.as_str();
            if self.modules.contains_key(n) {
                self.out.insert(n);
            }
        }
    }
    let mut s = Scan { modules, out };
    s.visit_statement(stmt);
}

fn collect_expr_cjs_refs_in_decl<'a>(
    decl: &'a VariableDeclarator<'a>,
    modules: &FxHashMap<&'a str, CjsModule<'a>>,
    out: &mut FxHashSet<&'a str>,
) {
    struct Scan<'a, 'b> {
        modules: &'b FxHashMap<&'a str, CjsModule<'a>>,
        out: &'b mut FxHashSet<&'a str>,
    }
    impl<'a> Visit<'a> for Scan<'a, '_> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let n = id.name.as_str();
            if self.modules.contains_key(n) {
                self.out.insert(n);
            }
        }
    }
    let mut s = Scan { modules, out };
    s.visit_variable_declarator(decl);
}

fn transitive_cjs_bytes<'a>(
    root: &'a str,
    env: &CjsEnv<'a>,
    dep_map: &FxHashMap<&'a str, FxHashSet<&'a str>>,
) -> usize {
    let mut visited: FxHashSet<&'a str> = FxHashSet::default();
    let mut stack = vec![root];
    let mut total = 0usize;
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        if let Some(m) = env.modules.get(cur) {
            total += m.body_bytes;
        }
        if let Some(deps) = dep_map.get(cur) {
            for &d in deps {
                if !visited.contains(d) {
                    stack.push(d);
                }
            }
        }
    }
    total
}

/// General Lazy Pure-CJS Initialization (`lazy_cjs`).
pub fn run_lazy_cjs_pass(program: &Program<'_>, source: &str) -> LazyCjsOutput {
    let Some(env) = analyze_cjs_env(program, source) else {
        return LazyCjsOutput::default();
    };
    let call_counts = count_cjs_calls(program, &env.modules);
    let pure_on_init = compute_pure_on_init(&env, &call_counts);
    if pure_on_init.is_empty() {
        return LazyCjsOutput::default();
    }

    let mut dep_map: FxHashMap<&str, FxHashSet<&str>> = FxHashMap::default();
    for (&mname, m) in &env.modules {
        dep_map.insert(mname, collect_module_refs_excluding(m.body, &env.modules, &[]));
    }

    struct LazyCand<'a> {
        target_var: &'a str,
        ns_stmt_start: usize,
        ns_stmt_end: usize,
        alias_stmt: Option<(usize, usize)>,
        init_code: String,
        always_truthy: bool,
    }

    let mut cands: FxHashMap<&str, LazyCand<'_>> = FxHashMap::default();
    let mut default_aliases: FxHashMap<&str, (&str, usize, usize)> = FxHashMap::default();
    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if vd.declarations.len() != 1 {
            continue;
        }
        let d = &vd.declarations[0];
        let BindingPattern::BindingIdentifier(aid) = &d.id else {
            continue;
        };
        let alias = aid.name.as_str();
        if env.exported_names.contains(alias)
            || env.top_decl_counts.get(alias).copied().unwrap_or(0) != 1
            || env.reassigned_top.contains(alias)
        {
            continue;
        }
        let Some(init) = &d.init else { continue };
        if let Expression::StaticMemberExpression(me) = unwrap_parens(init)
            && !me.optional
            && me.property.name.as_str() == "default"
            && let Expression::Identifier(ns_id) = unwrap_parens(&me.object)
        {
            default_aliases.insert(
                ns_id.name.as_str(),
                (alias, vd.span.start as usize, vd.span.end as usize),
            );
        }
    }

    let mut aliased_ns_set: FxHashSet<&str> = FxHashSet::default();
    let mut ns_to_target: FxHashMap<&str, &str> = FxHashMap::default();

    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if vd.declarations.len() != 1 {
            continue;
        }
        let d = &vd.declarations[0];
        let BindingPattern::BindingIdentifier(id) = &d.id else {
            continue;
        };
        let ns = id.name.as_str();
        if env.exported_names.contains(ns)
            || env.top_decl_counts.get(ns).copied().unwrap_or(0) != 1
            || env.reassigned_top.contains(ns)
        {
            continue;
        }
        let Some(init) = &d.init else { continue };
        let Some((req_name, is_to_esm)) = match_cjs_binding_init(init, &env) else {
            continue;
        };
        if !pure_on_init.contains(req_name)
            || call_counts.get(req_name).copied().unwrap_or(0) != 1
        {
            continue;
        }
        if transitive_cjs_bytes(req_name, &env, &dep_map) < MIN_LAZY_CJS_TRANSITIVE_BYTES {
            continue;
        }
        let init_src = &source[init.span().start as usize..init.span().end as usize];
        if let Some(&(alias, a_start, a_end)) = default_aliases.get(ns) {
            aliased_ns_set.insert(ns);
            ns_to_target.insert(ns, alias);
            cands.insert(
                alias,
                LazyCand {
                    target_var: alias,
                    ns_stmt_start: vd.span.start as usize,
                    ns_stmt_end: vd.span.end as usize,
                    alias_stmt: Some((a_start, a_end)),
                    init_code: format!("({init_src}).default"),
                    always_truthy: false,
                },
            );
        } else {
            cands.insert(
                ns,
                LazyCand {
                    target_var: ns,
                    ns_stmt_start: vd.span.start as usize,
                    ns_stmt_end: vd.span.end as usize,
                    alias_stmt: None,
                    init_code: init_src.to_string(),
                    always_truthy: is_to_esm,
                },
            );
        }
    }

    if cands.is_empty() {
        return LazyCjsOutput::default();
    }

    struct ReadSite {
        start: usize,
        end: usize,
        shorthand_key: Option<String>,
    }

    struct RefScanner<'a, 'b> {
        cands: &'b FxHashMap<&'a str, LazyCand<'a>>,
        aliased_ns: &'b FxHashSet<&'a str>,
        scopes: ScopeStack<'a>,
        fn_depth: usize,
        in_top_iife: bool,
        reads: FxHashMap<&'a str, Vec<ReadSite>>,
        disqualified: FxHashSet<&'a str>,
        ns_ref_counts: FxHashMap<&'a str, usize>,
    }

    impl<'a> Visit<'a> for RefScanner<'a, '_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            let is_top_iife = self.fn_depth == 0
                && matches!(
                    unwrap_parens(&call.callee),
                    Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
                );
            if is_top_iife {
                let prev = self.in_top_iife;
                self.in_top_iife = true;
                walk::walk_call_expression(self, call);
                self.in_top_iife = prev;
                return;
            }
            walk::walk_call_expression(self, call);
        }
        fn visit_block_statement(&mut self, b: &BlockStatement<'a>) {
            let mark = self.scopes.mark();
            push_stmt_decl_names(&b.body, &mut self.scopes);
            walk::walk_block_statement(self, b);
            self.scopes.pop_to(mark);
        }
        fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            let mark = self.scopes.mark();
            if let Some(id) = &f.id {
                self.scopes.push(id.name.as_str());
            }
            push_fn_params(&f.params, &mut self.scopes);
            if let Some(body) = &f.body {
                push_stmt_decl_names(&body.statements, &mut self.scopes);
            }
            self.fn_depth += 1;
            walk::walk_function(self, f, flags);
            self.fn_depth -= 1;
            self.scopes.pop_to(mark);
        }
        fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
            let mark = self.scopes.mark();
            push_fn_params(&f.params, &mut self.scopes);
            if let ArrowFunctionBody::FunctionBody(fb) = &f.body {
                push_stmt_decl_names(&fb.statements, &mut self.scopes);
            }
            self.fn_depth += 1;
            walk::walk_arrow_function_expression(self, f);
            self.fn_depth -= 1;
            self.scopes.pop_to(mark);
        }
        fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
            if prop.shorthand
                && let Expression::Identifier(id) = &prop.value
            {
                let name = id.name.as_str();
                if !self.scopes.is_shadowed(name) {
                    if self.aliased_ns.contains(name) {
                        *self.ns_ref_counts.entry(name).or_default() += 2;
                    }
                    if self.cands.contains_key(name) {
                        if self.fn_depth == 0 || self.in_top_iife {
                            self.disqualified.insert(name);
                        } else {
                            self.reads.entry(name).or_default().push(ReadSite {
                                start: prop.span.start as usize,
                                end: prop.span.end as usize,
                                shorthand_key: Some(name.to_string()),
                            });
                        }
                        return;
                    }
                }
            }
            walk::walk_object_property(self, prop);
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let name = id.name.as_str();
            if self.scopes.is_shadowed(name) {
                return;
            }
            if self.aliased_ns.contains(name) {
                *self.ns_ref_counts.entry(name).or_default() += 1;
            }
            if self.cands.contains_key(name) {
                if self.fn_depth == 0 || self.in_top_iife {
                    self.disqualified.insert(name);
                } else {
                    self.reads.entry(name).or_default().push(ReadSite {
                        start: id.span.start as usize,
                        end: id.span.end as usize,
                        shorthand_key: None,
                    });
                }
            }
        }
    }

    let mut scan = RefScanner {
        cands: &cands,
        aliased_ns: &aliased_ns_set,
        scopes: ScopeStack::new(),
        fn_depth: 0,
        in_top_iife: false,
        reads: FxHashMap::default(),
        disqualified: FxHashSet::default(),
        ns_ref_counts: FxHashMap::default(),
    };
    scan.visit_program(program);

    for (ns, target) in &ns_to_target {
        if scan.ns_ref_counts.get(ns).copied().unwrap_or(0) != 1 {
            scan.disqualified.insert(target);
        }
    }

    let getter_prefix = pick_safe_prefix(source, "__ak_lc");
    let flag_prefix = pick_safe_prefix(source, "__ak_lf");

    let mut ordered: Vec<&LazyCand<'_>> = cands
        .values()
        .filter(|c| !scan.disqualified.contains(c.target_var))
        .filter(|c| scan.reads.get(c.target_var).is_some_and(|r| !r.is_empty()))
        .collect();
    ordered.sort_by_key(|c| c.ns_stmt_start);

    let mut edits = Vec::new();
    let mut claimed = SpanSet::new();
    let mut deferred_modules = 0usize;
    let mut rewritten_reads = 0usize;

    for cand in ordered {
        let reads = &scan.reads[cand.target_var];
        let getter = format!("{getter_prefix}{deferred_modules}");
        let slot = cand.target_var;

        let mut cand_edits: Vec<TextEdit> = Vec::with_capacity(reads.len() + 2);
        let getter_decl = if cand.always_truthy {
            format!(
                "var {slot};function {getter}(){{return {slot}||({slot}={})}}",
                cand.init_code
            )
        } else {
            let flag = format!("{flag_prefix}{deferred_modules}");
            format!(
                "var {slot},{flag};function {getter}(){{return {flag}?{slot}:({flag}=1,{slot}={})}}",
                cand.init_code
            )
        };

        cand_edits.push(TextEdit::new(
            cand.ns_stmt_start,
            cand.ns_stmt_end,
            getter_decl,
        ));
        if let Some((a_start, a_end)) = cand.alias_stmt {
            cand_edits.push(TextEdit::new(a_start, a_end, ""));
        }

        for r in reads {
            let repl = if let Some(k) = &r.shorthand_key {
                format!("{k}:{getter}()")
            } else {
                pad_call(source, r.start, r.end, &format!("{getter}()"))
            };
            cand_edits.push(TextEdit::new(r.start, r.end, repl));
        }

        if cand_edits
            .iter()
            .all(|e| claimed.try_insert(ByteSpan::new(e.start, e.end)))
        {
            edits.extend(cand_edits);
            deferred_modules += 1;
            rewritten_reads += reads.len();
        }
    }

    LazyCjsOutput {
        edits,
        deferred_modules,
        rewritten_reads,
    }
}

fn pad_call(source: &str, start: usize, end: usize, call_text: &str) -> String {
    let bytes = source.as_bytes();
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let lead = if start > 0 && bytes.get(start - 1).is_some_and(|&b| is_id(b)) {
        " "
    } else {
        ""
    };
    let trail = if bytes.get(end).is_some_and(|&b| is_id(b)) {
        " "
    } else {
        ""
    };
    if lead.is_empty() && trail.is_empty() {
        call_text.to_string()
    } else {
        format!("{lead}{call_text}{trail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_mir::apply_text_edits;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    #[test]
    fn cjs_shake_prunes_unused_barrel_exports_and_dead_modules() {
        let src = r#"var m=(e,t)=>()=>(t||e((t={exports:{}}).exports,t),t.exports);
var Ut=(e,t,r)=>(r=e!=null?Object.create(Object.getPrototypeOf(e)):{},t||!e||!e.__esModule?Object.defineProperty(r,"default",{value:e,enumerable:!0}):r);
var reqUsed=m((e,t)=>{function valid(x){return typeof x==="string"}t.exports=valid});
var reqDead1=m((e,t)=>{function diff(a,b){return a+"-"+b}t.exports=diff});
var reqDead2=m((e,t)=>{var d=reqDead1();t.exports=function(x){return d(x,"1")}});
var reqBarrel=m((e,t)=>{"use strict";var a=reqUsed(),b=reqDead1(),c=reqDead2();t.exports={valid:a,diff:b,inc:c}});
var sv=Ut(reqBarrel(),1);
export function check(x){return (0,sv.valid)(x)}"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        let out = run_cjs_shake_pass(&parsed.program, src);
        let result = apply_text_edits(src, &out.edits);
        assert_eq!(out.pruned_exports, 2, "must prune diff & inc: {result}");
        assert_eq!(
            out.deleted_modules, 2,
            "must delete reqDead1 & reqDead2: {result}"
        );
        assert!(
            !result.contains("reqDead1") && !result.contains("reqDead2"),
            "dead modules must vanish: {result}"
        );
        assert!(
            result.contains("reqUsed") && result.contains("valid:a"),
            "live module must remain: {result}"
        );
    }

    #[test]
    fn lazy_cjs_defers_large_pure_module_and_default_alias_reads() {
        let padding = "x".repeat(1200);
        let src = format!(
            r#"var m=(e,t)=>()=>(t||e((t={{exports:{{}}}}).exports,t),t.exports);
var Ut=(e,t,r)=>(r=e!=null?Object.create(Object.getPrototypeOf(e)):{{}},t||!e||!e.__esModule?Object.defineProperty(r,"default",{{value:e,enumerable:!0}}):r);
var reqBig=m((e,t)=>{{var s="{padding}";t.exports={{run(v){{return s.length+v}}}}}});
var ns=Ut(reqBig(),1);
var def=ns.default;
export function handle(v){{return def.run(v)}}"#
        );
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &src, SourceType::mjs()).parse();
        let out = run_lazy_cjs_pass(&parsed.program, &src);
        let result = apply_text_edits(&src, &out.edits);
        assert_eq!(out.deferred_modules, 1, "must defer reqBig: {result}");
        assert_eq!(out.rewritten_reads, 1, "must rewrite def read: {result}");
        assert!(
            result.contains("__ak_lc0()"),
            "must call lazy getter: {result}"
        );
        assert!(
            !result.contains("var ns="),
            "must remove eager ns init: {result}"
        );
    }

    #[test]
    fn lazy_cjs_refuses_eager_top_level_read_and_impure_init() {
        let padding = "x".repeat(1200);
        let src_eager = format!(
            r#"var m=(e,t)=>()=>(t||e((t={{exports:{{}}}}).exports,t),t.exports);
var Ut=(e,t,r)=>(r=e!=null?Object.create(Object.getPrototypeOf(e)):{{}},t||!e||!e.__esModule?Object.defineProperty(r,"default",{{value:e,enumerable:!0}}):r);
var reqBig=m((e,t)=>{{var s="{padding}";t.exports={{n:s.length}}}});
var ns=Ut(reqBig(),1);
const eager=ns.n;
export function handle(){{return eager+ns.n}}"#
        );
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &src_eager, SourceType::mjs()).parse();
        let out = run_lazy_cjs_pass(&parsed.program, &src_eager);
        assert_eq!(
            out.deferred_modules, 0,
            "top-level read must prevent deferral"
        );

        let src_impure = format!(
            r#"var m=(e,t)=>()=>(t||e((t={{exports:{{}}}}).exports,t),t.exports);
var Ut=(e,t,r)=>(r=e!=null?Object.create(Object.getPrototypeOf(e)):{{}},t||!e||!e.__esModule?Object.defineProperty(r,"default",{{value:e,enumerable:!0}}):r);
var reqImpure=m((e,t)=>{{var s="{padding}";globalThis.BOOTED=1;t.exports={{n:s.length}}}});
var ns=Ut(reqImpure(),1);
export function handle(){{return ns.n}}"#
        );
        let parsed2 = Parser::new(&alloc, &src_impure, SourceType::mjs()).parse();
        let out2 = run_lazy_cjs_pass(&parsed2.program, &src_impure);
        assert_eq!(
            out2.deferred_modules, 0,
            "global mutation on init must prevent deferral"
        );
    }

    #[test]
    fn cjs_shake_handles_mutually_recursive_pure_modules() {
        let src = r#"var m=(e,t)=>()=>(t||e((t={exports:{}}).exports,t),t.exports);
var Ut=(e,t,r)=>(r=e!=null?Object.create(Object.getPrototypeOf(e)):{},t||!e||!e.__esModule?Object.defineProperty(r,"default",{value:e,enumerable:!0}):r);
var reqUsed=m((e,t)=>{t.exports=function(x){return x+1}});
var reqComp=m((e,t)=>{var C=class e{constructor(v){this.v=v}};t.exports=C;var R=reqRange()});
var reqRange=m((e,t)=>{var C=reqComp();var R=class e{constructor(v){this.c=new C(v)}};t.exports=R});
var reqBarrel=m((e,t)=>{var u=reqUsed(),c=reqComp(),r=reqRange();t.exports={used:u,Comp:c,Range:r}});
var sv=Ut(reqBarrel(),1);
export function go(x){return (0,sv.used)(x)}"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        let out = run_cjs_shake_pass(&parsed.program, src);
        let result = apply_text_edits(src, &out.edits);
        assert_eq!(out.pruned_exports, 2, "must prune Comp & Range: {result}");
        assert_eq!(out.deleted_modules, 2, "must delete cyclic reqComp & reqRange: {result}");
    }

    #[test]
    fn cjs_shake_and_lazy_cjs_support_esbuild_keep_names_helper() {
        let padding = "x".repeat(1200);
        let src = format!(
            r#"var dp=Object.defineProperty;
var nm=(t,v)=>dp(t,"name",{{value:v,configurable:!0}});
var m=(e,t)=>()=>(t||e((t={{exports:{{}}}}).exports,t),t.exports);
var Ut=(e,t,r)=>(r=e!=null?Object.create(Object.getPrototypeOf(e)):{{}},t||!e||!e.__esModule?dp(r,"default",{{value:e,enumerable:!0}}):r);
var reqUsed=m((e,t)=>{{var f=nm(x=>x+"{padding}","used");t.exports=f}});
var reqDead=m((e,t)=>{{function d(x){{return x}}nm(d,"dead");t.exports=d}});
var reqBarrel=m((e,t)=>{{var a=reqUsed(),b=reqDead();t.exports={{used:a,dead:b}}}});
var sv=Ut(reqBarrel(),1);
export function go(x){{return (0,sv.used)(x)}}"#
        );
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &src, SourceType::mjs()).parse();
        let sh = run_cjs_shake_pass(&parsed.program, &src);
        assert_eq!(sh.pruned_exports, 1, "must prune dead export under keepNames");
        assert_eq!(sh.deleted_modules, 1, "must delete reqDead under keepNames");
        let after_shake = apply_text_edits(&src, &sh.edits);
        let parsed2 = Parser::new(&alloc, &after_shake, SourceType::mjs()).parse();
        let lz = run_lazy_cjs_pass(&parsed2.program, &after_shake);
        assert_eq!(lz.deferred_modules, 1, "must defer reqBarrel under keepNames");
    }
}
