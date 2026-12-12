use alloyc_mir::{pick_safe_prefix, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingPattern, CallExpression, Expression, ForStatementInit,
    ForStatementLeft, Function, NewExpression, Program, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct LicmOutput {
    pub edits: Vec<TextEdit>,
    pub hoisted_sites: usize,
}

/// Pure handler-invariant & loop-invariant constant lifting (`flambda-rescript` Pass 4):
/// Hoists stateless, non-escaping allocations inside functions & loops to module top-level
/// `const __ak_lcN = /* @__PURE__ */ ...;` (deduplicated across the entire bundle!):
///   - `new TextEncoder().encode(...)` / `.encodeInto(...)`
///   - `new RegExp("...", "i" /* no g/y! */).test(...)`
///   - `new Intl.NumberFormat(constArgs...).format(...)`
///   - `new Intl.DateTimeFormat(constArgs...).format(...)`
///
/// Soundness invariant: Because the hoisted instance is ONLY ever used as the immediate receiver
/// of a stateless method call, it NEVER escapes, so reference identity (`===`) and expando
/// property mutations are 100% unobservable!
pub fn run_licm_pass(program: &Program<'_>, source: &str) -> LicmOutput {
    let top_decls = collect_top_level_decls(program);
    let prefix = pick_safe_prefix(source, "__ak_lc");

    let mut visitor = LicmVisitor {
        source,
        prefix,
        top_decls: &top_decls,
        scope: ScopeStack::new(),
        depth: 0,
        hoisted_by_expr: FxHashMap::default(),
        hoisted_decls: Vec::new(),
        edits: Vec::new(),
        hoisted_sites: 0,
    };
    visitor.visit_program(program);

    if visitor.hoisted_decls.is_empty() {
        return LicmOutput {
            edits: Vec::new(),
            hoisted_sites: 0,
        };
    }

    // Insert hoisted declarations AFTER directives & top-level `import` declarations!
    let mut insert_at = program
        .directives
        .last()
        .map_or(0usize, |d| d.span.end as usize);
    for stmt in &program.body {
        if let Statement::ImportDeclaration(imp) = stmt {
            insert_at = insert_at.max(imp.span.end as usize);
        }
    }

    let mut decl_block = String::from("\n");
    for (var_name, expr_src) in &visitor.hoisted_decls {
        decl_block.push_str(&format!("const {var_name}=/* @__PURE__ */{expr_src};\n"));
    }
    visitor.edits.push(TextEdit::insert(insert_at, decl_block));

    LicmOutput {
        edits: visitor.edits,
        hoisted_sites: visitor.hoisted_sites,
    }
}

fn unwrap_parens<'p, 'a>(mut expr: &'p Expression<'a>) -> &'p Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn collect_binding_str<'a>(pat: &BindingPattern<'a>, out: &mut FxHashSet<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str());
        }
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_str(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_binding_str(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_str(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_str(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_str(&a.left, out),
    }
}

fn collect_top_level_decls<'a>(program: &Program<'a>) -> FxHashSet<&'a str> {
    let mut out = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_binding_str(&d.id, &mut out);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out.insert(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    out.insert(id.name.as_str());
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                out.insert(sp.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                out.insert(d.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                                out.insert(n.local.name.as_str());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn push_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_binding_names(&p.value, scope);
            }
            if let Some(r) = &obj.rest {
                push_binding_names(&r.argument, scope);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_binding_names(bp, scope);
                }
            }
            if let Some(r) = &arr.rest {
                push_binding_names(&r.argument, scope);
            }
        }
        BindingPattern::AssignmentPattern(a) => push_binding_names(&a.left, scope),
    }
}

fn push_stmt_decls<'a>(stmts: &[Statement<'a>], scope: &mut ScopeStack<'a>) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    push_binding_names(&d.id, scope);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    scope.push(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push(id.name.as_str());
                }
            }
            _ => {}
        }
    }
}

fn is_const_literal_arg(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|p| match p {
            oxc_ast::ast::ObjectPropertyKind::ObjectProperty(op) => {
                !op.key.is_expression() && is_const_literal_arg(&op.value)
            }
            _ => false,
        }),
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_some_and(is_const_literal_arg)),
        _ => false,
    }
}

fn is_hoistable_stateless_receiver(
    ne: &NewExpression<'_>,
    method: &str,
    scope: &ScopeStack<'_>,
    top_decls: &FxHashSet<&str>,
) -> bool {
    match unwrap_parens(&ne.callee) {
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if scope.is_shadowed(name) || top_decls.contains(name) {
                return false;
            }
            match name {
                "TextEncoder" => {
                    ne.arguments.is_empty() && matches!(method, "encode" | "encodeInto")
                }
                "RegExp" => {
                    if method != "test" || ne.arguments.is_empty() || ne.arguments.len() > 2 {
                        return false;
                    }
                    let Some(Expression::StringLiteral(_)) =
                        ne.arguments[0].as_expression().map(unwrap_parens)
                    else {
                        return false;
                    };
                    if let Some(flag_arg) = ne.arguments.get(1) {
                        let Some(Expression::StringLiteral(fl)) =
                            flag_arg.as_expression().map(unwrap_parens)
                        else {
                            return false;
                        };
                        let Some(flags) = fl.value.as_str() else {
                            return false;
                        };
                        // Reject stateful `g` / `y` flags (`lastIndex` mutates on `.test()`!)
                        if flags.contains('g') || flags.contains('y') {
                            return false;
                        }
                    }
                    true
                }
                _ => false,
            }
        }
        Expression::StaticMemberExpression(me) => {
            if let Expression::Identifier(ns) = unwrap_parens(&me.object) {
                if ns.name.as_str() == "Intl"
                    && !scope.is_shadowed("Intl")
                    && !top_decls.contains("Intl")
                    && matches!(me.property.name.as_str(), "NumberFormat" | "DateTimeFormat")
                    && method == "format"
                    && ne
                        .arguments
                        .iter()
                        .all(|a| a.as_expression().is_some_and(is_const_literal_arg))
                {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

struct LicmVisitor<'a, 't> {
    source: &'a str,
    prefix: String,
    top_decls: &'t FxHashSet<&'a str>,
    scope: ScopeStack<'a>,
    depth: usize,
    hoisted_by_expr: FxHashMap<String, String>,
    hoisted_decls: Vec<(String, String)>,
    edits: Vec<TextEdit>,
    hoisted_sites: usize,
}

impl<'a> Visit<'a> for LicmVisitor<'a, '_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.depth > 0 && !call.optional {
            if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
                if !me.optional {
                    if let Expression::NewExpression(ne) = unwrap_parens(&me.object) {
                        if is_hoistable_stateless_receiver(
                            ne,
                            me.property.name.as_str(),
                            &self.scope,
                            self.top_decls,
                        ) {
                            let sp = ne.span;
                            let expr_src = self.source[sp.start as usize..sp.end as usize]
                                .trim()
                                .to_string();
                            let var_name = if let Some(existing) = self.hoisted_by_expr.get(&expr_src)
                            {
                                existing.clone()
                            } else {
                                let name = format!("{}{}", self.prefix, self.hoisted_decls.len());
                                self.hoisted_by_expr.insert(expr_src.clone(), name.clone());
                                self.hoisted_decls.push((name.clone(), expr_src));
                                name
                            };
                            self.edits.push(TextEdit::new(
                                me.object.span().start as usize,
                                me.object.span().end as usize,
                                var_name,
                            ));
                            self.hoisted_sites += 1;
                            // Still walk call arguments for nested hoistable expressions
                            for arg in &call.arguments {
                                self.visit_argument(arg);
                            }
                            return;
                        }
                    }
                }
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.depth += 1;
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.depth += 1;
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        self.depth += 1;
        let mark = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        self.depth += 1;
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        self.depth += 1;
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_while_statement(&mut self, stmt: &oxc_ast::ast::WhileStatement<'a>) {
        self.depth += 1;
        walk::walk_while_statement(self, stmt);
        self.depth -= 1;
    }

    fn visit_do_while_statement(&mut self, stmt: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.depth += 1;
        walk::walk_do_while_statement(self, stmt);
        self.depth -= 1;
    }
}
