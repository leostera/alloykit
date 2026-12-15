use crate::ast_util::{push_binding_names, push_stmt_decl_names, unwrap_parens};
use crate::edits::{apply_text_edits, TextEdit};
use crate::js_emit::emit_js_string;
use crate::ScopeStack;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionBody, Expression, ObjectPropertyKind, Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use rustc_hash::FxHashMap;

/// Side-effect-free standard ECMAScript / Web globals safe to reference from closed pure functions.
pub const PURE_GLOBALS: &[&str] = &[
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
    "TextEncoder",
    "TextDecoder",
    "Intl",
];

#[inline]
pub fn is_pure_global(name: &str) -> bool {
    PURE_GLOBALS.contains(&name)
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

struct ClosedFnChecker<'a, 'c> {
    scope: ScopeStack<'a>,
    safe: bool,
    const_strings: Option<&'c FxHashMap<String, String>>,
    const_numbers: Option<&'c FxHashMap<String, f64>>,
    const_substs: Vec<TextEdit>,
}

impl<'a> Visit<'a> for ClosedFnChecker<'a, '_> {
    fn visit_simple_assignment_target(
        &mut self,
        target: &oxc_ast::ast::SimpleAssignmentTarget<'a>,
    ) {
        if !self.safe {
            return;
        }
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(it) = target
            && !self.scope.is_shadowed(it.name.as_str())
        {
            self.safe = false;
            return;
        }
        walk::walk_simple_assignment_target(self, target);
    }

    fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
        if !self.safe {
            return;
        }
        if prop.shorthand
            && let Expression::Identifier(id) = &prop.value
            && !self.scope.is_shadowed(id.name.as_str())
            && !is_pure_global(id.name.as_str())
        {
            self.safe = false;
            return;
        }
        walk::walk_object_property(self, prop);
    }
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

    fn visit_private_identifier(&mut self, _: &oxc_ast::ast::PrivateIdentifier<'a>) {
        self.safe = false;
    }

    fn visit_private_field_expression(&mut self, _: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        self.safe = false;
    }

    fn visit_private_in_expression(&mut self, _: &oxc_ast::ast::PrivateInExpression<'a>) {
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
        push_stmt_decl_names(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        if !self.safe {
            return;
        }
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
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
            let sp = it.span();
            if let Some(s) = self.const_strings.and_then(|m| m.get(name)) {
                self.const_substs
                    .push(TextEdit::new(sp.start as usize, sp.end as usize, emit_js_string(s)));
                return;
            } else if let Some(&n) = self.const_numbers.and_then(|m| m.get(name))
                && n.is_finite()
            {
                let lit = if n < 0.0 {
                    format!("({n})")
                } else {
                    format!("{n}")
                };
                self.const_substs
                    .push(TextEdit::new(sp.start as usize, sp.end as usize, lit));
                return;
            }
            self.safe = false;
        }
    }
}

/// Check whether an AST arrow/function expression is 100% closed (synchronous, non-generator,
/// zero free non-builtin variables, no `this`/`super`/`with`/`eval`/`Function`/`import()`).
pub fn is_closed_pure_fn_expr(expr: &Expression<'_>) -> bool {
    let mut checker = ClosedFnChecker {
        scope: ScopeStack::new(),
        safe: true,
        const_strings: None,
        const_numbers: None,
        const_substs: Vec::new(),
    };
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(arrow) => {
            if arrow.r#async {
                return false;
            }
            checker.visit_arrow_function_expression(arrow);
        }
        Expression::FunctionExpression(func) => {
            if func.r#async || func.generator {
                return false;
            }
            checker.visit_function(func, oxc_syntax::scope::ScopeFlags::empty());
        }
        _ => return false,
    }
    checker.safe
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
    if is_closed_pure_fn_expr(&es.expression) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

/// Like `verify_closed_pure_fn`, but also allows unshadowed read-only references to verified
/// immutable top-level primitive constants (`const_strings`, `const_numbers`), inlining them
/// as literals so the returned function source is 100% self-contained and closed.
pub fn verify_closed_pure_fn_with_consts(
    raw_src: &str,
    const_strings: &FxHashMap<String, String>,
    const_numbers: &FxHashMap<String, f64>,
) -> Option<String> {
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
    let mut checker = ClosedFnChecker {
        scope: ScopeStack::new(),
        safe: true,
        const_strings: Some(const_strings),
        const_numbers: Some(const_numbers),
        const_substs: Vec::new(),
    };
    match unwrap_parens(&es.expression) {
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
    if !checker.safe {
        return None;
    }
    if checker.const_substs.is_empty() {
        return Some(trimmed.to_string());
    }
    let mut adjusted = Vec::with_capacity(checker.const_substs.len());
    for e in checker.const_substs {
        if e.start < 1 || e.end > trimmed.len() + 1 {
            return None;
        }
        adjusted.push(TextEdit::new(e.start - 1, e.end - 1, e.replacement));
    }
    let inlined = apply_text_edits(trimmed, &adjusted);
    verify_closed_pure_fn(&inlined)
}

/// Check if an expression is a pure compile-time constant literal tree (primitives, static
/// templates, non-computed plain arrays/objects without getters/spreads/methods, and unary
/// `-`/`+`/`!`/`~`/`void` over pure constants). Safe to hoist to module scope without side effects.
pub fn is_pure_constant_literal(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NullLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        Expression::Identifier(id) => matches!(id.name.as_str(), "undefined" | "NaN" | "Infinity"),
        Expression::TemplateLiteral(t) => t.expressions.iter().all(is_pure_constant_literal),
        Expression::UnaryExpression(u) => {
            matches!(
                u.operator,
                oxc_ast::ast::UnaryOperator::UnaryNegation
                    | oxc_ast::ast::UnaryOperator::UnaryPlus
                    | oxc_ast::ast::UnaryOperator::LogicalNot
                    | oxc_ast::ast::UnaryOperator::BitwiseNot
                    | oxc_ast::ast::UnaryOperator::Void
            ) && is_pure_constant_literal(&u.argument)
        }
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_some_and(is_pure_constant_literal)),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return false;
            };
            let key_ok = match &p.key {
                oxc_ast::ast::PropertyKey::StaticIdentifier(id) => id.name.as_str() != "__proto__",
                oxc_ast::ast::PropertyKey::StaticStringLiteral(s)
                | oxc_ast::ast::PropertyKey::StringLiteral(s) => {
                    s.value.as_str().is_some_and(|v| v != "__proto__")
                }
                oxc_ast::ast::PropertyKey::NumericLiteral(_) => true,
                _ => false,
            };
            key_ok && !p.shorthand && is_pure_constant_literal(&p.value)
        }),
        _ => false,
    }
}
