use alloyc_mir::ScopeStack;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionBody, BindingPattern, Expression, Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::SourceType;

const PURE_GLOBALS: &[&str] = &[
    "undefined",
    "NaN",
    "Infinity",
    "Object",
    "Array",
    "Number",
    "String",
    "Boolean",
    "BigInt",
    "Math",
    "Date",
    "RegExp",
    "JSON",
    "Map",
    "Set",
    "URL",
    "URLSearchParams",
    "Symbol",
    "Error",
    "TypeError",
    "RangeError",
    "isNaN",
    "isFinite",
    "parseInt",
    "parseFloat",
    "encodeURI",
    "decodeURI",
    "encodeURIComponent",
    "decodeURIComponent",
    "atob",
    "btoa",
    "Uint8Array",
    "Int8Array",
    "Uint16Array",
    "Int16Array",
    "Uint32Array",
    "Int32Array",
    "Float32Array",
    "Float64Array",
    "ArrayBuffer",
    "DataView",
];

fn is_pure_global(name: &str) -> bool {
    PURE_GLOBALS.contains(&name)
}

fn push_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                push_binding_names(&prop.value, scope);
            }
            if let Some(rest) = &obj.rest {
                push_binding_names(&rest.argument, scope);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    push_binding_names(bp, scope);
                }
            }
            if let Some(rest) = &arr.rest {
                push_binding_names(&rest.argument, scope);
            }
        }
        BindingPattern::AssignmentPattern(assign) => push_binding_names(&assign.left, scope),
    }
}

fn push_block_decls<'a>(stmts: &[Statement<'a>], scope: &mut ScopeStack<'a>) {
    for s in stmts {
        match s {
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

/// Collect hoisted `var` declarations inside a function body (stopping at nested function boundaries).
struct VarHoistCollector<'a, 'b> {
    scope: &'b mut ScopeStack<'a>,
    is_root: bool,
}

impl<'a> Visit<'a> for VarHoistCollector<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if !self.is_root {
            if let Some(id) = &func.id {
                self.scope.push(id.name.as_str());
            }
            return;
        }
        self.is_root = false;
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if !self.is_root {
            return;
        }
        self.is_root = false;
        walk::walk_arrow_function_expression(self, arrow);
    }

    fn visit_variable_declaration(&mut self, decl: &oxc_ast::ast::VariableDeclaration<'a>) {
        if decl.kind == VariableDeclarationKind::Var {
            for d in &decl.declarations {
                push_binding_names(&d.id, self.scope);
            }
        }
        walk::walk_variable_declaration(self, decl);
    }
}

struct ClosedFnChecker<'a> {
    scope: ScopeStack<'a>,
    safe: bool,
}

impl<'a> Visit<'a> for ClosedFnChecker<'a> {
    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        self.safe = false;
    }

    fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
        self.safe = false;
    }

    fn visit_with_statement(&mut self, _: &oxc_ast::ast::WithStatement<'a>) {
        self.safe = false;
    }

    fn visit_import_expression(&mut self, _: &oxc_ast::ast::ImportExpression<'a>) {
        self.safe = false;
    }

    fn visit_import_meta(&mut self, _: &oxc_ast::ast::ImportMeta) {
        self.safe = false;
    }

    fn visit_new_target(&mut self, _: &oxc_ast::ast::NewTarget) {
        self.safe = false;
    }

    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        self.scope.push("arguments");
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let Some(body) = &func.body {
            let mut hoister = VarHoistCollector {
                scope: &mut self.scope,
                is_root: true,
            };
            hoister.visit_function_body(body);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            let mut hoister = VarHoistCollector {
                scope: &mut self.scope,
                is_root: true,
            };
            hoister.visit_function_body(fb);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        push_block_decls(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        push_block_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if !self.safe {
            return;
        }
        let name = it.name.as_str();
        if name == "eval" || name == "Function" {
            self.safe = false;
            return;
        }
        if !self.scope.is_shadowed(name) && !is_pure_global(name) {
            self.safe = false;
        }
    }
}

/// Verify that a serialized JS function source is 100% closed (synchronous, non-generator,
/// non-native, zero free non-builtin variables, no `this`/`super`/`with`/`eval`/`Function`/`import()`).
/// Returns the trimmed parenthesizable JS source if safe to hoist AOT, or `None` to force fallback.
pub fn verify_closed_pure_fn(raw_src: &str) -> Option<String> {
    let trimmed = raw_src.trim();
    if trimmed.is_empty() || trimmed.contains("[native code]") {
        return None;
    }
    let wrapped = format!("({trimmed});");
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &wrapped, SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() || parsed.program.body.len() != 1 {
        return None;
    }
    let Statement::ExpressionStatement(es) = &parsed.program.body[0] else {
        return None;
    };
    let mut expr = &es.expression;
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }

    let mut checker = ClosedFnChecker {
        scope: ScopeStack::new(),
        safe: true,
    };

    match expr {
        Expression::ArrowFunctionExpression(arrow) => {
            if arrow.r#async {
                return None;
            }
            checker.visit_arrow_function_expression(arrow);
        }
        Expression::FunctionExpression(func) => {
            if func.r#async || func.generator {
                return None;
            }
            checker.visit_function(func, oxc_syntax::scope::ScopeFlags::empty());
        }
        _ => return None,
    }

    if checker.safe {
        Some(trimmed.to_string())
    } else {
        None
    }
}
