use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, AssignmentTargetMaybeDefault,
    AssignmentTargetProperty, BindingPattern, CallExpression, Class, Expression, ForStatementLeft,
    Function, SimpleAssignmentTarget, Statement, UpdateExpression, WithStatement,
};
use oxc_ast_visit::{walk, Visit};
use rustc_hash::FxHashSet;

use crate::ast_util::push_binding_names;
use crate::scope::ScopeStack;

/// Summary of higher-order free-variable effects inside a function body or statement slice,
/// inspired by *SSA without Dominance for Higher-Order Programs* (Leißa & Griebler, arXiv:2604.09961).
///
/// For any local binding `x` declared in a function `F`:
/// - If `F` has no direct `eval` or `with`, AND `x` is NOT in `closure_written_vars`,
///   then NO function call or nested closure can mutate `x` behind `F`'s back.
/// - Therefore, flow-sensitive dataflow analyses in `F` can track `x` across arbitrary
///   assignments, branches, and opaque calls without dominance-tree fragility.
#[derive(Debug, Default)]
pub struct HigherOrderVarSummary {
    /// Identifiers mutated inside any nested function / arrow / class body.
    pub closure_written_vars: FxHashSet<String>,
    /// Identifiers mutated anywhere in the analyzed statements (including nested closures).
    pub all_written_vars: FxHashSet<String>,
    /// Identifiers declared with `var` anywhere in the analyzed statements (function-hoisted).
    pub hoisted_var_decls: FxHashSet<String>,
    /// True if direct `eval(...)` or `with (...)` appears anywhere inside the scope.
    pub has_dynamic_scope: bool,
}

/// Analyze higher-order free-variable writes and dynamic scope hazards over `stmts`.
pub fn analyze_higher_order_vars<'a>(stmts: &[Statement<'a>]) -> HigherOrderVarSummary {
    let mut visitor = FreeVarVisitor {
        closure_depth: 0,
        func_bindings: ScopeStack::new(),
        block_bindings: ScopeStack::new(),
        summary: HigherOrderVarSummary::default(),
    };
    for stmt in stmts {
        visitor.visit_statement(stmt);
    }
    visitor.summary
}

/// Collect all identifier names written anywhere inside `stmt` (useful for sound loop/try widening).
pub fn collect_written_vars_in_stmt<'a>(stmt: &Statement<'a>, out: &mut FxHashSet<String>) {
    let mut v = WriteCollector { out };
    v.visit_statement(stmt);
}

/// Collect all identifier names written anywhere inside `expr` (useful for loop condition/update).
pub fn collect_written_vars_in_expr<'a>(expr: &Expression<'a>, out: &mut FxHashSet<String>) {
    let mut v = WriteCollector { out };
    v.visit_expression(expr);
}

/// Collect all identifier names written by an assignment target (including destructuring patterns).
pub fn collect_written_vars_in_target<'a>(
    target: &AssignmentTarget<'a>,
    out: &mut FxHashSet<String>,
) {
    let mut v = WriteCollector { out };
    v.record_target(target);
}

/// Collect all `var` or `function` declarations hoisted inside a statement subtree
/// (used to ensure dead-branch elimination never drops hoisted declarations).
pub fn has_hoisted_decl_in_stmt<'a>(stmt: &Statement<'a>) -> bool {
    let mut v = HoistedDeclFinder { found: false };
    v.visit_statement(stmt);
    v.found
}

struct FreeVarVisitor<'a> {
    closure_depth: usize,
    /// Function/class-scoped bindings inside closures (params, named fn/class ids, `var`).
    func_bindings: ScopeStack<'a>,
    /// Block-scoped bindings inside closures (`let`, `const`, `class`, `catch`, `for` headers).
    block_bindings: ScopeStack<'a>,
    summary: HigherOrderVarSummary,
}

impl<'a> FreeVarVisitor<'a> {
    fn is_nested_shadowed(&self, name: &str) -> bool {
        self.func_bindings.is_shadowed(name) || self.block_bindings.is_shadowed(name)
    }

    fn record_write(&mut self, name: &str) {
        if self.closure_depth == 0 {
            self.summary.all_written_vars.insert(name.to_string());
        } else if !self.is_nested_shadowed(name) {
            self.summary.closure_written_vars.insert(name.to_string());
            self.summary.all_written_vars.insert(name.to_string());
        }
    }

    fn record_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                self.record_write(id.name.as_str());
            }
            AssignmentTarget::ArrayAssignmentTarget(arr) => {
                for el in &arr.elements {
                    if let Some(m) = el.as_assignment_target_maybe_default() {
                        self.record_maybe_default(m);
                    }
                }
                if let Some(rest) = &arr.rest {
                    self.record_assignment_target(&rest.target);
                }
            }
            AssignmentTarget::ObjectAssignmentTarget(obj) => {
                for prop in &obj.properties {
                    match prop {
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                            self.record_write(p.binding.name.as_str());
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                            self.record_maybe_default(&p.binding);
                        }
                    }
                }
                if let Some(rest) = &obj.rest {
                    self.record_assignment_target(&rest.target);
                }
            }
            _ => {}
        }
    }

    fn record_maybe_default(&mut self, target: &AssignmentTargetMaybeDefault<'a>) {
        match target {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
                self.record_assignment_target(&d.binding);
            }
            _ => {
                if let Some(at) = target.as_assignment_target() {
                    self.record_assignment_target(at);
                }
            }
        }
    }

    fn record_simple_target(&mut self, target: &SimpleAssignmentTarget<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = target {
            self.record_write(id.name.as_str());
        }
    }

    fn push_func_pattern_if_nested(&mut self, pat: &BindingPattern<'a>) {
        if self.closure_depth > 0 {
            push_binding_names(pat, &mut self.func_bindings);
        }
    }

    fn push_block_pattern_if_nested(&mut self, pat: &BindingPattern<'a>) {
        if self.closure_depth > 0 {
            push_binding_names(pat, &mut self.block_bindings);
        }
    }

    fn push_block_stmts_decls(&mut self, stmts: &[Statement<'a>]) {
        if self.closure_depth == 0 {
            return;
        }
        for s in stmts {
            match s {
                Statement::VariableDeclaration(vd)
                    if !matches!(vd.kind, oxc_ast::ast::VariableDeclarationKind::Var) =>
                {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.block_bindings);
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.block_bindings.push(id.name.as_str());
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.block_bindings.push(id.name.as_str());
                    }
                }
                _ => {}
            }
        }
    }
}

impl<'a> Visit<'a> for FreeVarVisitor<'a> {
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.block_bindings.mark();
        self.push_block_stmts_decls(&block.body);
        walk::walk_block_statement(self, block);
        self.block_bindings.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, sw: &oxc_ast::ast::SwitchStatement<'a>) {
        self.visit_expression(&sw.discriminant);
        let mark = self.block_bindings.mark();
        for case in &sw.cases {
            self.push_block_stmts_decls(&case.consequent);
        }
        for case in &sw.cases {
            self.visit_switch_case(case);
        }
        self.block_bindings.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.block_bindings.mark();
        if let Some(param) = &clause.param {
            self.push_block_pattern_if_nested(&param.pattern);
        }
        walk::walk_catch_clause(self, clause);
        self.block_bindings.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.block_bindings.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                if self.closure_depth > 0 {
                    if matches!(vd.kind, oxc_ast::ast::VariableDeclarationKind::Var) {
                        self.push_func_pattern_if_nested(&d.id);
                    } else {
                        self.push_block_pattern_if_nested(&d.id);
                    }
                } else if matches!(vd.kind, oxc_ast::ast::VariableDeclarationKind::Var) {
                    collect_pattern_names(&d.id, &mut self.summary.hoisted_var_decls);
                }
            }
        }
        walk::walk_for_statement(self, stmt);
        self.block_bindings.pop_to(mark);
    }

    fn visit_variable_declaration(&mut self, decl: &oxc_ast::ast::VariableDeclaration<'a>) {
        if self.closure_depth == 0
            && matches!(decl.kind, oxc_ast::ast::VariableDeclarationKind::Var)
        {
            for d in &decl.declarations {
                collect_pattern_names(&d.id, &mut self.summary.hoisted_var_decls);
            }
        }
        if self.closure_depth > 0 {
            for d in &decl.declarations {
                if matches!(decl.kind, oxc_ast::ast::VariableDeclarationKind::Var) {
                    self.push_func_pattern_if_nested(&d.id);
                } else {
                    self.push_block_pattern_if_nested(&d.id);
                }
            }
        }
        walk::walk_variable_declaration(self, decl);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        self.record_assignment_target(&expr.left);
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &UpdateExpression<'a>) {
        self.record_simple_target(&expr.argument);
        walk::walk_update_expression(self, expr);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.block_bindings.mark();
        if let Some(at) = stmt.left.as_assignment_target() {
            self.record_assignment_target(at);
        } else if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                if self.closure_depth > 0 {
                    if matches!(vd.kind, oxc_ast::ast::VariableDeclarationKind::Var) {
                        self.push_func_pattern_if_nested(&d.id);
                    } else {
                        self.push_block_pattern_if_nested(&d.id);
                    }
                } else if matches!(vd.kind, oxc_ast::ast::VariableDeclarationKind::Var) {
                    collect_pattern_names(&d.id, &mut self.summary.hoisted_var_decls);
                }
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.block_bindings.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.block_bindings.mark();
        if let Some(at) = stmt.left.as_assignment_target() {
            self.record_assignment_target(at);
        } else if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                if self.closure_depth > 0 {
                    if matches!(vd.kind, oxc_ast::ast::VariableDeclarationKind::Var) {
                        self.push_func_pattern_if_nested(&d.id);
                    } else {
                        self.push_block_pattern_if_nested(&d.id);
                    }
                } else if matches!(vd.kind, oxc_ast::ast::VariableDeclarationKind::Var) {
                    collect_pattern_names(&d.id, &mut self.summary.hoisted_var_decls);
                }
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.block_bindings.pop_to(mark);
    }

    fn visit_with_statement(&mut self, stmt: &WithStatement<'a>) {
        self.summary.has_dynamic_scope = true;
        walk::walk_with_statement(self, stmt);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // ECMA-262 §13.3.6.1: parenthesized `(eval)(...)` is STILL a direct eval!
        if let Expression::Identifier(id) = crate::unwrap_parens(&call.callee)
            && id.name == "eval"
        {
            self.summary.has_dynamic_scope = true;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if self.closure_depth == 0
            && let Some(id) = &func.id
        {
            self.summary.hoisted_var_decls.insert(id.name.to_string());
        }
        let fmark = self.func_bindings.mark();
        let bmark = self.block_bindings.mark();
        self.closure_depth += 1;
        if let Some(id) = &func.id {
            self.func_bindings.push(id.name.as_str());
        }
        for p in &func.params.items {
            self.push_func_pattern_if_nested(&p.pattern);
        }
        if let Some(rest) = &func.params.rest {
            self.push_func_pattern_if_nested(&rest.rest.argument);
        }
        if let Some(body) = &func.body {
            self.push_block_stmts_decls(&body.statements);
        }
        walk::walk_function(self, func, flags);
        self.closure_depth -= 1;
        self.block_bindings.pop_to(bmark);
        self.func_bindings.pop_to(fmark);
    }

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        let fmark = self.func_bindings.mark();
        let bmark = self.block_bindings.mark();
        self.closure_depth += 1;
        for p in &func.params.items {
            self.push_func_pattern_if_nested(&p.pattern);
        }
        if let Some(rest) = &func.params.rest {
            self.push_func_pattern_if_nested(&rest.rest.argument);
        }
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &func.body {
            self.push_block_stmts_decls(&fb.statements);
        }
        walk::walk_arrow_function_expression(self, func);
        self.closure_depth -= 1;
        self.block_bindings.pop_to(bmark);
        self.func_bindings.pop_to(fmark);
    }

    fn visit_class(&mut self, class: &Class<'a>) {
        let fmark = self.func_bindings.mark();
        let bmark = self.block_bindings.mark();
        self.closure_depth += 1;
        if let Some(id) = &class.id {
            self.func_bindings.push(id.name.as_str());
        }
        walk::walk_class(self, class);
        self.closure_depth -= 1;
        self.block_bindings.pop_to(bmark);
        self.func_bindings.pop_to(fmark);
    }
}

struct WriteCollector<'b> {
    out: &'b mut FxHashSet<String>,
}

impl<'a> WriteCollector<'_> {
    fn record_target(&mut self, target: &AssignmentTarget<'a>) {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                self.out.insert(id.name.to_string());
            }
            AssignmentTarget::ArrayAssignmentTarget(arr) => {
                for el in &arr.elements {
                    if let Some(m) = el.as_assignment_target_maybe_default() {
                        self.record_maybe_default(m);
                    }
                }
                if let Some(rest) = &arr.rest {
                    self.record_target(&rest.target);
                }
            }
            AssignmentTarget::ObjectAssignmentTarget(obj) => {
                for prop in &obj.properties {
                    match prop {
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                            self.out.insert(p.binding.name.to_string());
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                            self.record_maybe_default(&p.binding);
                        }
                    }
                }
                if let Some(rest) = &obj.rest {
                    self.record_target(&rest.target);
                }
            }
            _ => {}
        }
    }

    fn record_maybe_default(&mut self, target: &AssignmentTargetMaybeDefault<'a>) {
        match target {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
                self.record_target(&d.binding);
            }
            _ => {
                if let Some(at) = target.as_assignment_target() {
                    self.record_target(at);
                }
            }
        }
    }
}

impl<'a> Visit<'a> for WriteCollector<'_> {
    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        self.record_target(&expr.left);
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument {
            self.out.insert(id.name.to_string());
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        if let Some(at) = stmt.left.as_assignment_target() {
            self.record_target(at);
        }
        walk::walk_for_in_statement(self, stmt);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        if let Some(at) = stmt.left.as_assignment_target() {
            self.record_target(at);
        }
        walk::walk_for_of_statement(self, stmt);
    }
}

struct HoistedDeclFinder {
    found: bool,
}

impl<'a> Visit<'a> for HoistedDeclFinder {
    fn visit_variable_declaration(&mut self, decl: &oxc_ast::ast::VariableDeclaration<'a>) {
        if matches!(decl.kind, oxc_ast::ast::VariableDeclarationKind::Var) {
            self.found = true;
            return;
        }
        walk::walk_variable_declaration(self, decl);
    }

    fn visit_function(&mut self, func: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        // Function declarations in blocks can have Annex-B hoisting; don't recurse into inner fn bodies.
        if func.id.is_some() {
            self.found = true;
        }
    }

    fn visit_arrow_function_expression(&mut self, _func: &ArrowFunctionExpression<'a>) {
        // Declarations inside arrow functions do not hoist outside the arrow.
    }
}

fn collect_pattern_names<'a>(pat: &BindingPattern<'a>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.to_string());
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_pattern_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_pattern_names(bp, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(ap) => {
            collect_pattern_names(&ap.left, out);
        }
    }
}
