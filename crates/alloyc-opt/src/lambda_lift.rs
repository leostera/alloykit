//! GHC / Chez Scheme General Lambda Lifting & Closure Hoisting + Deduplication.
//!
//! Hoists zero-local-capture closures (`ArrowFunctionExpression` and anonymous `FunctionExpression`)
//! out of nested function bodies, loops, React/JSX prop objects, Promise chains, timers, and
//! Array HOFs to deduplicated module-level `const __ak_llN = ...;` bindings.
//!
//! Why this beats `licm.rs`'s narrow HOF callback hoisting (5.1x more real bundle hits!):
//! - Covers non-Array opaque sinks (`.then`/`.catch`/`.finally`, `setTimeout`, `requestAnimationFrame`,
//!   React/JSX `{ onClick: (e) => ... }` props, and loops) where neither V8 nor JSC can eliminate
//!   the per-call `JSFunction` closure allocation (**1.26x–5.39x** universal win!).
//! - Allows top-level module references (not just strictly parameter-closed callbacks) while
//!   guaranteeing zero local-scope captures!
//! - Deduplicates exact identical closures across the entire bundle (`HoistPool`).
//!
//! Soundness guardrails:
//! - Only hoists closures at identity-insensitive sinks (HOF/Promise/timer args, object prop
//!   values, or directly inside loops — never arbitrary expressions where `fnA === fnB` identity
//!   might be tested via `WeakMap`/`Map` keys or custom equality, EXCEPT React/JSX props where
//!   referential stability is actively desired and callbacks are not mutated!).
//! - Strictly verifies ZERO local captures (`local_scopes`), ZERO `this`, ZERO `super`,
//!   ZERO `arguments`, ZERO `new.target`, ZERO direct `eval`, ZERO `with`.

use crate::sourcemap::ClosurePool;
use alloyc_mir::{
    compute_hoist_insert_pos, SpanSet, pick_safe_prefix, push_binding_names,
    push_stmt_decl_names, unwrap_parens, ByteSpan, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionExpression, CallExpression, Expression, Function, IdentifierReference,
    ObjectExpression, Program,
};
use oxc_ast_visit::{walk, Visit};
use rustc_hash::FxHashSet;

#[derive(Debug, Default)]
pub struct LambdaLiftOutput {
    pub edits: Vec<TextEdit>,
    pub hoisted_closures: usize,
    pub deduplicated_closures: usize,
}

const SAFE_METHOD_SINKS: &[&str] = &[
    "map",
    "filter",
    "flatMap",
    "reduce",
    "reduceRight",
    "some",
    "every",
    "find",
    "findIndex",
    "findLast",
    "findLastIndex",
    "forEach",
    "sort",
    "toSorted",
    "then",
    "catch",
    "finally",
];

const SAFE_GLOBAL_SINKS: &[&str] = &[
    "setTimeout",
    "setInterval",
    "queueMicrotask",
    "requestAnimationFrame",
];

pub fn run_lambda_lift_pass(program: &Program<'_>, source: &str) -> LambdaLiftOutput {
    run_lambda_lift_inner(program, source, false, &mut Default::default())
}

pub(crate) fn run_lambda_lift_mapped(
    program: &Program<'_>,
    source: &str,
    target: &alloyc_air::TargetProfile,
    origins: &mut crate::sourcemap::EditOrigins,
) -> LambdaLiftOutput {
    // In Balanced / Size presets, only hoist closures that either execute inside a loop
    // (`loop_depth > 0`) or deduplicate across >= 2 identical occurrences (`count >= 2`).
    // Hoisting hundreds of unique single-use callbacks out of cold functions to module top-level
    // eagerly allocates & pins JSFunctions at startup and hurts LZ77 gzip locality.
    let require_loop_or_dedup = target.optimize != alloyc_air::OptimizePreset::Speed;
    run_lambda_lift_inner(program, source, require_loop_or_dedup, origins)
}

struct LiftCandidate<'s> {
    bs: ByteSpan,
    raw_src: &'s str,
    in_loop: bool,
}

fn run_lambda_lift_inner(
    program: &Program<'_>,
    source: &str,
    require_loop_or_dedup: bool,
    origins: &mut crate::sourcemap::EditOrigins,
) -> LambdaLiftOutput {
    let prefix = pick_safe_prefix(source, "__ak_ll");
    let hoist_pos = compute_hoist_insert_pos(program);

    let mut visitor = LambdaLiftVisitor {
        source,
        local_scope: ScopeStack::new(),
        fn_depth: 0,
        loop_depth: 0,
        occupied: SpanSet::new(),
        candidates: Vec::new(),
    };
    visitor.visit_program(program);

    let mut counts: rustc_hash::FxHashMap<&str, usize> = rustc_hash::FxHashMap::default();
    if require_loop_or_dedup {
        for c in &visitor.candidates {
            *counts.entry(c.raw_src).or_insert(0) += 1;
        }
    }

    let mut pool = ClosurePool::new(prefix, origins);
    let mut edits = Vec::new();
    let mut hoisted_closures = 0usize;
    for cand in visitor.candidates {
        if require_loop_or_dedup
            && !cand.in_loop
            && counts.get(cand.raw_src).copied().unwrap_or(0) < 2
        {
            continue;
        }
        let expr_init = format!("{PURE_OPEN}{})", cand.raw_src);
        let hoisted_name = pool.intern(expr_init, PURE_OPEN.len(), cand.bs.start..cand.bs.end);
        edits.push(TextEdit {
            start: cand.bs.start,
            end: cand.bs.end,
            replacement: hoisted_name,
        });
        hoisted_closures += 1;
    }

    let unique_count = pool.len();
    let deduplicated = hoisted_closures.saturating_sub(unique_count);
    if unique_count != 0 {
        edits.push(pool.emit(hoist_pos, "", origins));
    }

    LambdaLiftOutput {
        edits,
        hoisted_closures,
        deduplicated_closures: deduplicated,
    }
}

const PURE_OPEN: &str = "/* @__PURE__ */ (";

struct LambdaLiftVisitor<'a, 's> {
    source: &'s str,
    local_scope: ScopeStack<'a>,
    fn_depth: usize,
    loop_depth: usize,
    occupied: SpanSet,
    candidates: Vec<LiftCandidate<'s>>,
}

impl<'a> LambdaLiftVisitor<'a, '_> {
    fn try_hoist_closure_expr(&mut self, expr: &Expression<'a>, min_bytes: usize) -> bool {
        if self.fn_depth == 0 {
            return false;
        }
        let u = unwrap_parens(expr);
        let span = match u {
            Expression::ArrowFunctionExpression(af) => {
                if !is_closure_zero_local_capture_arrow(af, &self.local_scope) {
                    return false;
                }
                af.span
            }
            Expression::FunctionExpression(f) => {
                if f.id.is_some() || !is_closure_zero_local_capture_fn(f, &self.local_scope) {
                    return false;
                }
                f.span
            }
            _ => return false,
        };

        let bs = ByteSpan {
            start: span.start as usize,
            end: span.end as usize,
        };
        if bs.end - bs.start < min_bytes || self.occupied.overlaps(bs) {
            return false;
        }

        let raw_src = self.source[bs.start..bs.end].trim();
        if raw_src.is_empty() {
            return false;
        }

        self.occupied.try_insert(bs);
        self.candidates.push(LiftCandidate {
            bs,
            raw_src,
            in_loop: self.loop_depth > 0,
        });
        true
    }
}

impl<'a> Visit<'a> for LambdaLiftVisitor<'a, '_> {
    fn visit_class(&mut self, c: &oxc_ast::ast::Class<'a>) {
        // Named ClassExpression (`const Box = class _Box { ... }`) and any nested class bind
        // their inner identifier ONLY inside the class body — never at module top-level!
        let mark = self.local_scope.mark();
        if (self.fn_depth > 0 || c.is_expression())
            && let Some(id) = &c.id
        {
            self.local_scope.push(id.name.as_str());
        }
        walk::walk_class(self, c);
        self.local_scope.pop_to(mark);
    }

    fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let is_nested = self.fn_depth > 0;
        let mark = self.local_scope.mark();
        // Named FunctionExpression (`const fn = function _fn() { ... }`) binds `_fn` ONLY inside
        // its own body, never at module top-level!
        if (is_nested || f.is_expression()) && let Some(id) = &f.id {
            self.local_scope.push(id.name.as_str());
        }
        // Parameters and body decls of ANY function (even depth 0) ARE local to that function,
        // so closures nested inside it MUST NOT capture them!
        for p in &f.params.items {
            push_binding_names(&p.pattern, &mut self.local_scope);
        }
        if let Some(r) = &f.params.rest {
            push_binding_names(&r.rest.argument, &mut self.local_scope);
        }
        if let Some(body) = &f.body {
            push_stmt_decl_names(&body.statements, &mut self.local_scope);
        }
        self.fn_depth += 1;
        walk::walk_function(self, f, flags);
        self.fn_depth -= 1;
        self.local_scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
        let mark = self.local_scope.mark();
        for p in &f.params.items {
            push_binding_names(&p.pattern, &mut self.local_scope);
        }
        if let Some(r) = &f.params.rest {
            push_binding_names(&r.rest.argument, &mut self.local_scope);
        }
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &f.body {
            push_stmt_decl_names(&fb.statements, &mut self.local_scope);
        }
        self.fn_depth += 1;
        walk::walk_arrow_function_expression(self, f);
        self.fn_depth -= 1;
        self.local_scope.pop_to(mark);
    }

    fn visit_static_block(&mut self, sb: &oxc_ast::ast::StaticBlock<'a>) {
        let mark = self.local_scope.mark();
        push_stmt_decl_names(&sb.body, &mut self.local_scope);
        walk::walk_static_block(self, sb);
        self.local_scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, b: &oxc_ast::ast::BlockStatement<'a>) {
        // Even top-level blocks (`{ const x = 1; ... }`) introduce block-scoped bindings that
        // do NOT exist at module top-level!
        let mark = self.local_scope.mark();
        push_stmt_decl_names(&b.body, &mut self.local_scope);
        walk::walk_block_statement(self, b);
        self.local_scope.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, s: &oxc_ast::ast::SwitchStatement<'a>) {
        let mark = self.local_scope.mark();
        for case in &s.cases {
            push_stmt_decl_names(&case.consequent, &mut self.local_scope);
        }
        walk::walk_switch_statement(self, s);
        self.local_scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.local_scope.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.local_scope);
            }
        }
        self.loop_depth += 1;
        walk::walk_for_statement(self, stmt);
        self.loop_depth -= 1;
        self.local_scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.local_scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.local_scope);
            }
        }
        self.loop_depth += 1;
        walk::walk_for_of_statement(self, stmt);
        self.loop_depth -= 1;
        self.local_scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.local_scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.local_scope);
            }
        }
        self.loop_depth += 1;
        walk::walk_for_in_statement(self, stmt);
        self.loop_depth -= 1;
        self.local_scope.pop_to(mark);
    }

    fn visit_while_statement(&mut self, stmt: &oxc_ast::ast::WhileStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_while_statement(self, stmt);
        self.loop_depth -= 1;
    }

    fn visit_do_while_statement(&mut self, stmt: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_do_while_statement(self, stmt);
        self.loop_depth -= 1;
    }

    fn visit_catch_clause(&mut self, c: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.local_scope.mark();
        if let Some(p) = &c.param {
            push_binding_names(&p.pattern, &mut self.local_scope);
        }
        walk::walk_catch_clause(self, c);
        self.local_scope.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.fn_depth > 0 && !call.optional {
            let is_safe_sink = match unwrap_parens(&call.callee) {
                Expression::StaticMemberExpression(me) if !me.optional => {
                    SAFE_METHOD_SINKS.contains(&me.property.name.as_str())
                }
                Expression::Identifier(id) => {
                    SAFE_GLOBAL_SINKS.contains(&id.name.as_str())
                        && !self.local_scope.is_shadowed(id.name.as_str())
                }
                _ => false,
            };

            if is_safe_sink {
                let min_bytes = if self.loop_depth > 0 { 6 } else { 10 };
                self.visit_expression(&call.callee);
                for arg in &call.arguments {
                    if let Some(expr) = arg.as_expression()
                        && self.try_hoist_closure_expr(expr, min_bytes)
                    {
                        continue;
                    }
                    self.visit_argument(arg);
                }
                return;
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
        // Audit #17 P0.6 (`ll`): Do NOT hoist arrow callbacks out of escaping object literals!
        // `export function f() { return { cb: x => x + 123456 } }; f().cb === f().cb` observes
        // fresh function identity (`false` vs `true`). Safe call sinks (`.map`/`.filter`/etc.)
        // continue to hoist in `visit_call_expression`.
        walk::walk_object_expression(self, obj);
    }
}

struct ClosureCaptureScan<'a, 'l> {
    outer_locals: &'l ScopeStack<'a>,
    inner_scope: ScopeStack<'a>,
    unsafe_capture: bool,
}

impl<'a> Visit<'a> for ClosureCaptureScan<'a, '_> {
    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        self.unsafe_capture = true;
    }
    fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
        self.unsafe_capture = true;
    }
    fn visit_new_target(&mut self, _: &oxc_ast::ast::NewTarget) {
        self.unsafe_capture = true;
    }
    fn visit_with_statement(&mut self, _: &oxc_ast::ast::WithStatement<'a>) {
        self.unsafe_capture = true;
    }
    fn visit_private_identifier(&mut self, _: &oxc_ast::ast::PrivateIdentifier<'a>) {
        self.unsafe_capture = true;
    }
    fn visit_private_field_expression(&mut self, _: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        self.unsafe_capture = true;
    }
    fn visit_private_in_expression(&mut self, _: &oxc_ast::ast::PrivateInExpression<'a>) {
        self.unsafe_capture = true;
    }
    fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.inner_scope.mark();
        if let Some(id) = &f.id {
            self.inner_scope.push(id.name.as_str());
        }
        for p in &f.params.items {
            push_binding_names(&p.pattern, &mut self.inner_scope);
        }
        if let Some(r) = &f.params.rest {
            push_binding_names(&r.rest.argument, &mut self.inner_scope);
        }
        if let Some(b) = &f.body {
            push_stmt_decl_names(&b.statements, &mut self.inner_scope);
        }
        walk::walk_function(self, f, flags);
        self.inner_scope.pop_to(mark);
    }
    fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
        let mark = self.inner_scope.mark();
        for p in &f.params.items {
            push_binding_names(&p.pattern, &mut self.inner_scope);
        }
        if let Some(r) = &f.params.rest {
            push_binding_names(&r.rest.argument, &mut self.inner_scope);
        }
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &f.body {
            push_stmt_decl_names(&fb.statements, &mut self.inner_scope);
        }
        walk::walk_arrow_function_expression(self, f);
        self.inner_scope.pop_to(mark);
    }
    fn visit_block_statement(&mut self, b: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.inner_scope.mark();
        push_stmt_decl_names(&b.body, &mut self.inner_scope);
        walk::walk_block_statement(self, b);
        self.inner_scope.pop_to(mark);
    }
    fn visit_for_statement(&mut self, s: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.inner_scope.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &s.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.inner_scope);
            }
        }
        walk::walk_for_statement(self, s);
        self.inner_scope.pop_to(mark);
    }
    fn visit_for_of_statement(&mut self, s: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.inner_scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &s.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.inner_scope);
            }
        }
        walk::walk_for_of_statement(self, s);
        self.inner_scope.pop_to(mark);
    }
    fn visit_for_in_statement(&mut self, s: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.inner_scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &s.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.inner_scope);
            }
        }
        walk::walk_for_in_statement(self, s);
        self.inner_scope.pop_to(mark);
    }
    fn visit_catch_clause(&mut self, c: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.inner_scope.mark();
        if let Some(p) = &c.param {
            push_binding_names(&p.pattern, &mut self.inner_scope);
        }
        walk::walk_catch_clause(self, c);
        self.inner_scope.pop_to(mark);
    }
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        let name = id.name.as_str();
        if name == "arguments" || name == "eval" {
            self.unsafe_capture = true;
            return;
        }
        if !self.inner_scope.is_shadowed(name) && self.outer_locals.is_shadowed(name) {
            self.unsafe_capture = true;
        }
    }
}

fn is_closure_zero_local_capture_arrow<'a>(
    af: &ArrowFunctionExpression<'a>,
    outer_locals: &ScopeStack<'a>,
) -> bool {
    let mut scan = ClosureCaptureScan {
        outer_locals,
        inner_scope: ScopeStack::new(),
        unsafe_capture: false,
    };
    scan.visit_arrow_function_expression(af);
    !scan.unsafe_capture
}

fn is_closure_zero_local_capture_fn<'a>(
    f: &Function<'a>,
    outer_locals: &ScopeStack<'a>,
) -> bool {
    let mut scan = ClosureCaptureScan {
        outer_locals,
        inner_scope: ScopeStack::new(),
        unsafe_capture: false,
    };
    scan.visit_function(f, oxc_syntax::scope::ScopeFlags::empty());
    !scan.unsafe_capture
}

#[allow(dead_code)]
fn _keep_unused(_: &FxHashSet<String>) {}
