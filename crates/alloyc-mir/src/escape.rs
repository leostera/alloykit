use crate::ast_util::{
    get_static_string, get_static_uint_index, push_binding_names, push_stmt_decl_names,
    unwrap_parens,
};
use crate::ScopeStack;
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, CallExpression, ComputedMemberExpression, Expression,
    ForStatementInit, ForStatementLeft, SimpleAssignmentTarget, Statement, StaticMemberExpression,
    UnaryExpression, UnaryOperator, UpdateExpression,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::Span;

/// A static property or integer-index access on a tracked binding (`x.foo` or `x[0]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessKey {
    Prop(String),
    Index(usize),
}

/// A non-escaping read or write of a tracked binding's property/element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberAccess {
    /// Span of the entire `x.foo` / `x[0]` member expression.
    pub span: Span,
    pub key: AccessKey,
    /// True if the access uses optional chaining (`x?.foo`).
    pub optional: bool,
}

/// A method invocation on a tracked binding (`x.has(k)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodCallAccess {
    /// Span of the full `x.method(...)` call expression.
    pub call_span: Span,
    pub method: String,
    pub optional: bool,
}

/// Configuration for lexical escape analysis of a single binding within a statement list.
#[derive(Debug, Clone, Copy, Default)]
pub struct EscapeOptions {
    /// If true, any reference inside a nested function or arrow marks the binding as `escaped`.
    pub forbid_closure_capture: bool,
    /// Optional byte offset before which references are ignored (e.g. the binding's own declarator span).
    pub ignore_before: u32,
}

/// Complete lexical escape & access report for one binding within a scope.
#[derive(Debug, Clone, Default)]
pub struct EscapeReport {
    /// True if the binding value escapes (passed to a call, returned, exported, stored in an
    /// aggregate, spread, dynamically indexed, `delete`'d, `in`'d, or captured when forbidden).
    pub escaped: bool,
    /// True if the binding itself is reassigned/updated (`x = ...`, `x++`, `for (x of ...)`).
    pub mutated: bool,
    /// True if referenced inside a nested function/arrow expression.
    pub captured_in_closure: bool,
    /// Static member reads (`x.a`, `x[0]`).
    pub member_reads: Vec<MemberAccess>,
    /// Static member writes (`x.a = v`, `x[0] = v`, `x.a++`).
    pub member_writes: Vec<MemberAccess>,
    /// Direct method calls (`x.has(k)`). Note: method calls do NOT automatically set `escaped`;
    /// callers decide which method names are read-only/safe vs escaping.
    pub method_calls: Vec<MethodCallAccess>,
}

/// Analyze all uses of lexical binding `target` across `stmts` (respecting nested shadowing).
pub fn analyze_binding_in_stmts<'a>(
    target: &'a str,
    stmts: &[Statement<'a>],
    options: EscapeOptions,
) -> EscapeReport {
    let mut visitor = BindingEscapeVisitor {
        target,
        options,
        scope: ScopeStack::new(),
        closure_depth: 0,
        report: EscapeReport::default(),
    };
    for stmt in stmts {
        visitor.visit_statement(stmt);
    }
    visitor.report
}

struct BindingEscapeVisitor<'a> {
    target: &'a str,
    options: EscapeOptions,
    scope: ScopeStack<'a>,
    closure_depth: usize,
    report: EscapeReport,
}

impl<'a> BindingEscapeVisitor<'a> {
    #[inline]
    fn is_target_ident(&self, expr: &Expression<'a>) -> Option<Span> {
        let Expression::Identifier(id) = unwrap_parens(expr) else {
            return None;
        };
        if id.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
            && id.span.start >= self.options.ignore_before
        {
            Some(id.span)
        } else {
            None
        }
    }

    fn note_closure_use(&mut self) {
        if self.closure_depth > 0 {
            self.report.captured_in_closure = true;
            if self.options.forbid_closure_capture {
                self.report.escaped = true;
            }
        }
    }

    fn extract_static_member(
        &self,
        member: &StaticMemberExpression<'a>,
    ) -> Option<(Span, MemberAccess)> {
        let _ = self.is_target_ident(&member.object)?;
        Some((
            member.span,
            MemberAccess {
                span: member.span,
                key: AccessKey::Prop(member.property.name.as_str().to_string()),
                optional: member.optional,
            },
        ))
    }

    fn extract_computed_member(
        &self,
        member: &ComputedMemberExpression<'a>,
    ) -> Option<(Span, Option<MemberAccess>)> {
        let _ = self.is_target_ident(&member.object)?;
        let key = if let Some(idx) = get_static_uint_index(&member.expression) {
            Some(AccessKey::Index(idx))
        } else {
            get_static_string(&member.expression).map(AccessKey::Prop)
        };
        let access = key.map(|k| MemberAccess {
            span: member.span,
            key: k,
            optional: member.optional,
        });
        Some((member.span, access))
    }
}

impl<'a> Visit<'a> for BindingEscapeVisitor<'a> {
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        self.visit_expression(&stmt.discriminant);
        let mark = self.scope.mark();
        for case in &stmt.cases {
            push_stmt_decl_names(&case.consequent, &mut self.scope);
        }
        for case in &stmt.cases {
            self.visit_switch_case(case);
        }
        self.scope.pop_to(mark);
    }

    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        self.closure_depth += 1;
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
        if let Some(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
        self.closure_depth -= 1;
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.closure_depth += 1;
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
        self.closure_depth -= 1;
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
        match &expr.left {
            AssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.target
                    && !self.scope.is_shadowed(self.target)
                    && id.span.start >= self.options.ignore_before =>
            {
                self.note_closure_use();
                self.report.mutated = true;
                self.visit_expression(&expr.right);
                return;
            }
            AssignmentTarget::StaticMemberExpression(s) => {
                if let Some((_, access)) = self.extract_static_member(s) {
                    self.note_closure_use();
                    self.report.member_writes.push(access);
                    self.visit_expression(&expr.right);
                    return;
                }
            }
            AssignmentTarget::ComputedMemberExpression(c) => {
                if let Some((_, maybe_access)) = self.extract_computed_member(c) {
                    self.note_closure_use();
                    if let Some(access) = maybe_access {
                        self.report.member_writes.push(access);
                    } else {
                        self.report.escaped = true;
                    }
                    self.visit_expression(&c.expression);
                    self.visit_expression(&expr.right);
                    return;
                }
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &UpdateExpression<'a>) {
        match &expr.argument {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.target
                    && !self.scope.is_shadowed(self.target)
                    && id.span.start >= self.options.ignore_before =>
            {
                self.note_closure_use();
                self.report.mutated = true;
                return;
            }
            SimpleAssignmentTarget::StaticMemberExpression(s) => {
                if let Some((_, access)) = self.extract_static_member(s) {
                    self.note_closure_use();
                    self.report.member_writes.push(access);
                    return;
                }
            }
            SimpleAssignmentTarget::ComputedMemberExpression(c) => {
                if let Some((_, maybe_access)) = self.extract_computed_member(c) {
                    self.note_closure_use();
                    if let Some(access) = maybe_access {
                        self.report.member_writes.push(access);
                    } else {
                        self.report.escaped = true;
                    }
                    self.visit_expression(&c.expression);
                    return;
                }
            }
            _ => {}
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_unary_expression(&mut self, expr: &UnaryExpression<'a>) {
        if expr.operator == UnaryOperator::Delete
            && let Some(member) = unwrap_parens(&expr.argument).as_member_expression()
            && self.is_target_ident(member.object()).is_some()
        {
            // `delete x.a` mutates object shape -> treat as escaped.
            self.note_closure_use();
            self.report.escaped = true;
            return;
        }
        walk::walk_unary_expression(self, expr);
    }

    fn visit_with_statement(&mut self, stmt: &oxc_ast::ast::WithStatement<'a>) {
        self.report.escaped = true;
        walk::walk_with_statement(self, stmt);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&call.callee)
            && id.name.as_str() == "eval"
        {
            self.report.escaped = true;
        }
        match unwrap_parens(&call.callee) {
            Expression::StaticMemberExpression(s) if self.is_target_ident(&s.object).is_some() => {
                self.note_closure_use();
                self.report.method_calls.push(MethodCallAccess {
                    call_span: call.span,
                    method: s.property.name.as_str().to_string(),
                    optional: s.optional || call.optional,
                });
                for arg in &call.arguments {
                    self.visit_argument(arg);
                }
                return;
            }
            Expression::ComputedMemberExpression(c)
                if self.is_target_ident(&c.object).is_some() =>
            {
                self.note_closure_use();
                if let Some(name) = get_static_string(&c.expression) {
                    self.report.method_calls.push(MethodCallAccess {
                        call_span: call.span,
                        method: name,
                        optional: c.optional || call.optional,
                    });
                } else {
                    self.report.escaped = true;
                }
                self.visit_expression(&c.expression);
                for arg in &call.arguments {
                    self.visit_argument(arg);
                }
                return;
            }
            _ => {}
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(&mut self, expr: &StaticMemberExpression<'a>) {
        if let Some((_, access)) = self.extract_static_member(expr) {
            self.note_closure_use();
            self.report.member_reads.push(access);
            return;
        }
        walk::walk_static_member_expression(self, expr);
    }

    fn visit_computed_member_expression(&mut self, expr: &ComputedMemberExpression<'a>) {
        if let Some((_, maybe_access)) = self.extract_computed_member(expr) {
            self.note_closure_use();
            if let Some(access) = maybe_access {
                self.report.member_reads.push(access);
            } else {
                self.report.escaped = true;
            }
            self.visit_expression(&expr.expression);
            return;
        }
        walk::walk_computed_member_expression(self, expr);
    }

    fn visit_simple_assignment_target(&mut self, it: &SimpleAssignmentTarget<'a>) {
        match it {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.target
                    && !self.scope.is_shadowed(self.target)
                    && id.span.start >= self.options.ignore_before =>
            {
                self.note_closure_use();
                self.report.mutated = true;
                return;
            }
            SimpleAssignmentTarget::StaticMemberExpression(s) => {
                if let Some((_, access)) = self.extract_static_member(s) {
                    self.note_closure_use();
                    self.report.member_writes.push(access);
                    return;
                }
            }
            SimpleAssignmentTarget::ComputedMemberExpression(c) => {
                if let Some((_, maybe_access)) = self.extract_computed_member(c) {
                    self.note_closure_use();
                    if let Some(access) = maybe_access {
                        self.report.member_writes.push(access);
                    } else {
                        self.report.escaped = true;
                    }
                    self.visit_expression(&c.expression);
                    return;
                }
            }
            _ => {}
        }
        walk::walk_simple_assignment_target(self, it);
    }

    fn visit_assignment_target_property_identifier(
        &mut self,
        it: &oxc_ast::ast::AssignmentTargetPropertyIdentifier<'a>,
    ) {
        if it.binding.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
            && it.binding.span.start >= self.options.ignore_before
        {
            self.note_closure_use();
            self.report.mutated = true;
            if let Some(init) = &it.init {
                self.visit_expression(init);
            }
            return;
        }
        walk::walk_assignment_target_property_identifier(self, it);
    }

    fn visit_tagged_template_expression(
        &mut self,
        expr: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        if let Some(member) = unwrap_parens(&expr.tag).as_member_expression()
            && self.is_target_ident(member.object()).is_some()
        {
            self.note_closure_use();
            self.report.escaped = true;
        }
        walk::walk_tagged_template_expression(self, expr);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if it.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
            && it.span.start >= self.options.ignore_before
        {
            self.note_closure_use();
            self.report.escaped = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn analyze(src: &str, target: &str, opts: EscapeOptions) -> EscapeReport {
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        analyze_binding_in_stmts(target, &parsed.program.body, opts)
    }

    #[test]
    fn tracks_static_reads_and_writes_without_escape() {
        let rep = analyze(
            "const o = { a: 1, b: 2 }; o.a = o.b + 1; console.log(o.a, o['b']);",
            "o",
            EscapeOptions::default(),
        );
        assert!(!rep.escaped);
        assert!(!rep.mutated);
        assert_eq!(rep.member_writes.len(), 1);
        assert_eq!(rep.member_writes[0].key, AccessKey::Prop("a".into()));
        assert_eq!(rep.member_reads.len(), 3);
    }

    #[test]
    fn detects_escape_on_call_arg_spread_and_dynamic_key() {
        let rep1 = analyze("const o = { a: 1 }; foo(o);", "o", EscapeOptions::default());
        assert!(rep1.escaped);

        let rep2 = analyze("const o = { a: 1 }; const c = { ...o };", "o", EscapeOptions::default());
        assert!(rep2.escaped);

        let rep3 = analyze("const o = { a: 1 }; o[k];", "o", EscapeOptions::default());
        assert!(rep3.escaped);

        let rep4 = analyze("const o = { a: 1 }; delete o.a;", "o", EscapeOptions::default());
        assert!(rep4.escaped);
    }

    #[test]
    fn distinguishes_method_calls_and_respects_shadowing() {
        let rep = analyze(
            "const s = new Set(['a']); s.has(x); { const s = 1; foo(s); }",
            "s",
            EscapeOptions::default(),
        );
        assert!(!rep.escaped);
        assert!(!rep.mutated);
        assert_eq!(rep.method_calls.len(), 1);
        assert_eq!(rep.method_calls[0].method, "has");
    }

    #[test]
    fn detects_closure_capture_when_forbidden() {
        let rep = analyze(
            "const o = { a: 1 }; const f = () => o.a;",
            "o",
            EscapeOptions {
                forbid_closure_capture: true,
                ignore_before: 0,
            },
        );
        assert!(rep.captured_in_closure);
        assert!(rep.escaped);
    }
}
