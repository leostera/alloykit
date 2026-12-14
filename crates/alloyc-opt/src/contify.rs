//! MoonBit-inspired Contification / Local Closure Elimination Pass.
//!
//! Eliminates local helper closures (`const f = (a, b) => expr;` or
//! `function f(a, b) { return expr; }`) inside functions and loops when:
//! - `f` is never escaped (only referenced in direct call position `f(args...)`),
//! - `f` is never reassigned, recursive, or uses `this`/`arguments`/`super`/`new.target`,
//! - every call matches `f`'s exact arity with no spread arguments and CBV-safe argument
//!   substitution (arguments are either pure locals/literals or each parameter is referenced
//!   at most once in strict left-to-right evaluation order), and
//! - none of `f`'s free variables are shadowed at any call site.
//!
//! Replacing calls inline and erasing the `const f = ...` binding eliminates per-invocation
//! and per-loop-iteration closure object allocations across V8, workerd, and JSC.

use alloyc_air::{TargetProfile, OVEN_BUN_JSC};
use alloyc_mir::{
    overlaps_any_span, push_binding_names, unwrap_parens, ByteSpan, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentTarget, BindingPattern, CallExpression,
    Expression, FormalParameters, Function, Program, Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_BODY_SRC_LEN: usize = 160;
const MAX_PARAMS: usize = 4;
const MAX_CALLS_PER_CLOSURE: usize = 6;

#[derive(Debug)]
pub struct ContifyOutput {
    pub edits: Vec<TextEdit>,
    pub eliminated_closures: usize,
    pub inlined_calls: usize,
}

/// Eliminate non-escaping local helper closures inside function bodies.
pub fn run_contify_pass(program: &Program<'_>, source: &str) -> ContifyOutput {
    run_contify_pass_for_target(program, source, &OVEN_BUN_JSC)
}

/// Target-aware contification: non-recursive single-caller closure flattening is a 1.55x-2.00x
/// win on JSC (Bun/Safari) but neutral/negative on V8 (0.63x-1.18x), so it is gated on
/// `target.contify_non_recursive_closures`.
pub fn run_contify_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> ContifyOutput {
    if !target.contify_non_recursive_closures {
        return ContifyOutput {
            edits: Vec::new(),
            eliminated_closures: 0,
            inlined_calls: 0,
        };
    }
    let mut visitor = ContifyProgramVisitor {
        source,
        edits: Vec::new(),
        occupied: Vec::new(),
        eliminated_closures: 0,
        inlined_calls: 0,
    };
    visitor.visit_program(program);
    ContifyOutput {
        edits: visitor.edits,
        eliminated_closures: visitor.eliminated_closures,
        inlined_calls: visitor.inlined_calls,
    }
}

struct ContifyProgramVisitor<'s> {
    source: &'s str,
    edits: Vec<TextEdit>,
    occupied: Vec<ByteSpan>,
    eliminated_closures: usize,
    inlined_calls: usize,
}

impl<'a> Visit<'a> for ContifyProgramVisitor<'_> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.process_stmts(&body.statements);
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        if let ArrowFunctionBody::FunctionBody(fb) = &func.body {
            self.process_stmts(&fb.statements);
        }
        walk::walk_arrow_function_expression(self, func);
    }
}

struct LocalClosureCand {
    name: String,
    decl_span: ByteSpan,
    decl_stmt_only: bool,
    params: Vec<String>,
    body_src: String,
    param_use_spans: Vec<(usize, usize, usize)>, // (rel_start, rel_end, param_idx) sorted by rel_start
    param_counts: Vec<usize>,
    free_vars: FxHashSet<String>,
}

impl ContifyProgramVisitor<'_> {
    fn process_stmts<'a>(&mut self, stmts: &[Statement<'a>]) {
        if stmts.len() < 2 || stmts.len() > 256 {
            return;
        }
        // Quick scan for local closure declarations in this statement list.
        let mut cands: Vec<LocalClosureCand> = Vec::new();
        let mut seen_names: FxHashSet<String> = FxHashSet::default();

        for stmt in stmts {
            match stmt {
                Statement::VariableDeclaration(vd)
                    if matches!(vd.kind, VariableDeclarationKind::Const)
                        && vd.declarations.len() == 1 =>
                {
                    let d = &vd.declarations[0];
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let name = id.name.as_str();
                    if !seen_names.insert(name.to_string()) {
                        continue;
                    }
                    let Some(init) = &d.init else { continue };
                    let decl_span = ByteSpan {
                        start: vd.span.start as usize,
                        end: vd.span.end as usize,
                    };
                    if let Some(cand) =
                        extract_closure_cand(name, decl_span, true, unwrap_parens(init), self.source)
                    {
                        cands.push(cand);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if f.r#async || f.generator {
                        continue;
                    }
                    let Some(id) = &f.id else { continue };
                    let name = id.name.as_str();
                    if !seen_names.insert(name.to_string()) {
                        continue;
                    }
                    let Some(body) = &f.body else { continue };
                    let decl_span = ByteSpan {
                        start: f.span.start as usize,
                        end: f.span.end as usize,
                    };
                    if let Some(cand) = extract_fn_body_cand(
                        name,
                        decl_span,
                        true,
                        &f.params,
                        &body.statements,
                        self.source,
                    ) {
                        cands.push(cand);
                    }
                }
                _ => {}
            }
        }

        if cands.is_empty() {
            return;
        }

        // Bail if the block contains direct `eval` or `with`.
        let mut dyn_check = DynamicScopeCheck::default();
        for s in stmts {
            dyn_check.visit_statement(s);
        }
        if dyn_check.has_dynamic_scope {
            return;
        }

        for cand in cands {
            if overlaps_any_span(&self.occupied, cand.decl_span) {
                continue;
            }
            let mut analyzer = ClosureUseAnalyzer {
                source: self.source,
                cand: &cand,
                shadowed: ScopeStack::new(),
                calls: Vec::new(),
                escaped: false,
            };
            for s in stmts {
                let s_span = ByteSpan {
                    start: s.span().start as usize,
                    end: s.span().end as usize,
                };
                if s_span.start == cand.decl_span.start && s_span.end == cand.decl_span.end {
                    continue;
                }
                analyzer.visit_statement(s);
                if analyzer.escaped {
                    break;
                }
            }
            if analyzer.escaped
                || analyzer.calls.is_empty()
                || analyzer.calls.len() > MAX_CALLS_PER_CLOSURE
            {
                continue;
            }
            // Check no overlapping edits among calls or existing occupied spans.
            let mut valid = true;
            for (cspan, _) in &analyzer.calls {
                if overlaps_any_span(&self.occupied, *cspan) {
                    valid = false;
                    break;
                }
            }
            if !valid {
                continue;
            }
            // Also ensure calls don't nest inside each other (e.g. f(f(x))).
            for i in 0..analyzer.calls.len() {
                for j in (i + 1)..analyzer.calls.len() {
                    let a = analyzer.calls[i].0;
                    let b = analyzer.calls[j].0;
                    if a.start < b.end && b.start < a.end {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                continue;
            }

            // Emit call replacements + erase closure declaration.
            for (cspan, repl) in analyzer.calls {
                self.occupied.push(cspan);
                self.edits.push(TextEdit {
                    start: cspan.start,
                    end: cspan.end,
                    replacement: repl,
                });
                self.inlined_calls += 1;
            }
            if cand.decl_stmt_only {
                self.occupied.push(cand.decl_span);
                self.edits.push(TextEdit {
                    start: cand.decl_span.start,
                    end: cand.decl_span.end,
                    replacement: String::new(),
                });
                self.eliminated_closures += 1;
            }
        }
    }
}

fn extract_closure_cand(
    name: &str,
    decl_span: ByteSpan,
    decl_stmt_only: bool,
    expr: &Expression<'_>,
    source: &str,
) -> Option<LocalClosureCand> {
    match expr {
        Expression::ArrowFunctionExpression(arrow) => {
            if arrow.r#async {
                return None;
            }
            match &arrow.body {
                ArrowFunctionBody::FunctionBody(fb) => extract_fn_body_cand(
                    name,
                    decl_span,
                    decl_stmt_only,
                    &arrow.params,
                    &fb.statements,
                    source,
                ),
                _ => {
                    let body_expr = arrow.body.as_expression()?;
                    extract_expr_cand(
                        name,
                        decl_span,
                        decl_stmt_only,
                        &arrow.params,
                        body_expr,
                        source,
                    )
                }
            }
        }
        Expression::FunctionExpression(f) => {
            if f.r#async || f.generator || f.id.is_some() {
                return None;
            }
            let body = f.body.as_ref()?;
            extract_fn_body_cand(
                name,
                decl_span,
                decl_stmt_only,
                &f.params,
                &body.statements,
                source,
            )
        }
        _ => None,
    }
}

fn extract_fn_body_cand(
    name: &str,
    decl_span: ByteSpan,
    decl_stmt_only: bool,
    params: &FormalParameters<'_>,
    stmts: &[Statement<'_>],
    source: &str,
) -> Option<LocalClosureCand> {
    if stmts.len() != 1 {
        return None;
    }
    let Statement::ReturnStatement(ret) = &stmts[0] else {
        return None;
    };
    let body_expr = ret.argument.as_ref()?;
    extract_expr_cand(name, decl_span, decl_stmt_only, params, body_expr, source)
}

fn extract_expr_cand(
    name: &str,
    decl_span: ByteSpan,
    decl_stmt_only: bool,
    params: &FormalParameters<'_>,
    body_expr: &Expression<'_>,
    source: &str,
) -> Option<LocalClosureCand> {
    if params.rest.is_some() || params.items.len() > MAX_PARAMS {
        return None;
    }
    let mut param_names = Vec::with_capacity(params.items.len());
    let mut param_map: FxHashMap<String, usize> = FxHashMap::default();
    for (idx, p) in params.items.iter().enumerate() {
        let BindingPattern::BindingIdentifier(id) = &p.pattern else {
            return None;
        };
        let pn = id.name.as_str();
        if pn == name || param_map.insert(pn.to_string(), idx).is_some() {
            return None;
        }
        param_names.push(pn.to_string());
    }
    let body_span = ByteSpan {
        start: body_expr.span().start as usize,
        end: body_expr.span().end as usize,
    };
    if body_span.end - body_span.start > MAX_BODY_SRC_LEN {
        return None;
    }

    let mut scanner = BodyScanner {
        fn_name: name,
        body_start: body_span.start,
        param_map: &param_map,
        param_use_spans: Vec::new(),
        param_counts: vec![0; param_names.len()],
        free_vars: FxHashSet::default(),
        unsafe_body: false,
    };
    scanner.visit_expression(body_expr);
    if scanner.unsafe_body {
        return None;
    }
    scanner.param_use_spans.sort_by_key(|x| x.0);

    Some(LocalClosureCand {
        name: name.to_string(),
        decl_span,
        decl_stmt_only,
        params: param_names,
        body_src: source[body_span.start..body_span.end].to_string(),
        param_use_spans: scanner.param_use_spans,
        param_counts: scanner.param_counts,
        free_vars: scanner.free_vars,
    })
}

struct BodyScanner<'a> {
    fn_name: &'a str,
    body_start: usize,
    param_map: &'a FxHashMap<String, usize>,
    param_use_spans: Vec<(usize, usize, usize)>,
    param_counts: Vec<usize>,
    free_vars: FxHashSet<String>,
    unsafe_body: bool,
}

impl<'a> Visit<'a> for BodyScanner<'_> {
    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        self.unsafe_body = true;
    }
    fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
        self.unsafe_body = true;
    }
    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if matches!(expr, Expression::NewTarget(_) | Expression::ImportMeta(_)) {
            self.unsafe_body = true;
            return;
        }
        walk::walk_expression(self, expr);
    }
    fn visit_await_expression(&mut self, _: &oxc_ast::ast::AwaitExpression<'a>) {
        self.unsafe_body = true;
    }
    fn visit_yield_expression(&mut self, _: &oxc_ast::ast::YieldExpression<'a>) {
        self.unsafe_body = true;
    }
    fn visit_function(&mut self, _: &Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
        // Keep body strictly flat (no nested closures to avoid capture/this confusion).
        self.unsafe_body = true;
    }
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {
        self.unsafe_body = true;
    }
    fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
        if prop.shorthand {
            // Shorthand `{ x }` would break if `x` is substituted with an expression!
            if let Expression::Identifier(id) = &prop.value
                && self.param_map.contains_key(id.name.as_str())
            {
                self.unsafe_body = true;
                return;
            }
        }
        walk::walk_object_property(self, prop);
    }
    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        // Don't inline if any param is mutated inside the closure body.
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target
            && self.param_map.contains_key(id.name.as_str())
        {
            self.unsafe_body = true;
            return;
        }
        walk::walk_assignment_target(self, target);
    }
    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument
            && self.param_map.contains_key(id.name.as_str())
        {
            self.unsafe_body = true;
            return;
        }
        walk::walk_update_expression(self, expr);
    }
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if name == self.fn_name || name == "arguments" || name == "eval" {
            self.unsafe_body = true;
            return;
        }
        if let Some(&idx) = self.param_map.get(name) {
            let rs = id.span.start as usize - self.body_start;
            let re = id.span.end as usize - self.body_start;
            self.param_use_spans.push((rs, re, idx));
            self.param_counts[idx] += 1;
        } else {
            self.free_vars.insert(name.to_string());
        }
    }
}

#[derive(Default)]
struct DynamicScopeCheck {
    has_dynamic_scope: bool,
}

impl<'a> Visit<'a> for DynamicScopeCheck {
    fn visit_with_statement(&mut self, _: &oxc_ast::ast::WithStatement<'a>) {
        self.has_dynamic_scope = true;
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&call.callee)
            && id.name.as_str() == "eval"
        {
            self.has_dynamic_scope = true;
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

struct ClosureUseAnalyzer<'s, 'c, 'a> {
    source: &'s str,
    cand: &'c LocalClosureCand,
    shadowed: ScopeStack<'a>,
    calls: Vec<(ByteSpan, String)>,
    escaped: bool,
}

impl<'a> ClosureUseAnalyzer<'_, '_, 'a> {
    fn is_free_var_shadowed(&self) -> bool {
        self.cand
            .free_vars
            .iter()
            .any(|fv| self.shadowed.is_shadowed(fv.as_str()))
    }

    fn try_inline_call(&mut self, call: &CallExpression<'a>) -> bool {
        if call.optional || call.arguments.len() != self.cand.params.len() {
            return false;
        }
        if self.is_free_var_shadowed() {
            return false;
        }
        // Validate CBV soundness for every argument:
        // - If a param is referenced 0 times or >1 times, its argument MUST be a pure atom
        //   (literal or simple identifier not mutated in body).
        // - If a param is referenced once and any argument is impure, all params must appear
        //   in strict left-to-right order (0, 1, 2, ...) and outside conditional/short-circuit.
        let mut arg_srcs: Vec<String> = Vec::with_capacity(call.arguments.len());
        let mut all_args_pure_atom = true;
        for (idx, arg) in call.arguments.iter().enumerate() {
            let Some(expr) = arg.as_expression() else {
                return false;
            };
            let pure_atom = is_pure_inline_arg(expr);
            if !pure_atom {
                all_args_pure_atom = false;
                if self.cand.param_counts[idx] != 1 {
                    return false;
                }
            }
            let s = &self.source[expr.span().start as usize..expr.span().end as usize];
            arg_srcs.push(s.to_string());
        }

        if !all_args_pure_atom {
            // Require strictly sequential single-use order (0, 1, ...) and no short-circuit/cond
            // in body (otherwise an impure arg could be skipped or reordered!).
            if self.cand.body_src.contains('?')
                || self.cand.body_src.contains("&&")
                || self.cand.body_src.contains("||")
            {
                return false;
            }
            let mut expected = 0usize;
            for &(_, _, pidx) in &self.cand.param_use_spans {
                if pidx != expected {
                    return false;
                }
                expected += 1;
            }
            if expected != self.cand.params.len() {
                return false;
            }
        }

        // Substitute parameters into `body_src` in one linear sweep.
        let mut out = String::with_capacity(self.cand.body_src.len() + 32);
        out.push('(');
        let mut cursor = 0usize;
        for &(rs, re, pidx) in &self.cand.param_use_spans {
            out.push_str(&self.cand.body_src[cursor..rs]);
            let arg_s = &arg_srcs[pidx];
            if is_simple_token(arg_s) {
                out.push_str(arg_s);
            } else {
                out.push('(');
                out.push_str(arg_s);
                out.push(')');
            }
            cursor = re;
        }
        out.push_str(&self.cand.body_src[cursor..]);
        out.push(')');

        self.calls.push((
            ByteSpan {
                start: call.span.start as usize,
                end: call.span.end as usize,
            },
            out,
        ));
        true
    }
}

impl<'a> Visit<'a> for ClosureUseAnalyzer<'_, '_, 'a> {
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.shadowed.mark();
        for s in &block.body {
            if let Statement::VariableDeclaration(vd) = s {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.shadowed);
                }
            }
        }
        walk::walk_block_statement(self, block);
        self.shadowed.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.shadowed.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.shadowed);
        }
        walk::walk_catch_clause(self, clause);
        self.shadowed.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.shadowed.mark();
        if let Some(id) = &func.id {
            self.shadowed.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        walk::walk_function(self, func, flags);
        self.shadowed.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        let mark = self.shadowed.mark();
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        walk::walk_arrow_function_expression(self, func);
        self.shadowed.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.escaped {
            return;
        }
        if let Expression::Identifier(id) = unwrap_parens(&call.callee)
            && id.name.as_str() == self.cand.name
            && !self.shadowed.is_shadowed(&self.cand.name)
        {
            // Visit arguments first to detect escaping `f(f)`!
            for arg in &call.arguments {
                self.visit_argument(arg);
                if self.escaped {
                    return;
                }
            }
            if !self.try_inline_call(call) {
                self.escaped = true;
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.cand.name && !self.shadowed.is_shadowed(&self.cand.name) {
            self.escaped = true;
        }
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target
            && id.name.as_str() == self.cand.name
            && !self.shadowed.is_shadowed(&self.cand.name)
        {
            self.escaped = true;
            return;
        }
        walk::walk_assignment_target(self, target);
    }
}

fn is_pure_inline_arg(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        Expression::UnaryExpression(u)
            if matches!(
                u.operator,
                oxc_ast::ast::UnaryOperator::UnaryNegation | oxc_ast::ast::UnaryOperator::Void
            ) =>
        {
            is_pure_inline_arg(&u.argument)
        }
        // Note: a bare identifier can only be duplicated safely if we don't care about mutation
        // between uses; since `BodyScanner` forbids nested functions/mutations of params, a pure
        // expression body with no calls/mutations can safely duplicate a local identifier only if
        // the body itself is pure. To stay 100% sound even if the body calls a function that mutates
        // an outer variable, only treat literals as freely duplicable!
        _ => false,
    }
}

fn is_simple_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
}
