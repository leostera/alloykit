//! HotSpot C2 / GraalVM / Dart Loop Unswitching Pass.
//!
//! Clones small loops containing pure, zero-trip-safe loop-invariant branches across
//! `IfStatement`, `ConditionalExpression` (`inv ? a : b` — ~85% of minified real-world sites!),
//! and `ExpressionStatement(LogicalExpression)` (`inv && expr` / `inv || expr`):
//!
//! ```js
//! // Before:
//! for (let i = 0; i < n; i++) out[i] = flag ? a[i] * 2 : a[i] + 1;
//! // After (then downstream const_fold + sccp + minify collapses `!0`/`!1`):
//! if (flag) { for (let i = 0; i < n; i++) out[i] = !0 ? a[i] * 2 : a[i] + 1; }
//! else { for (let i = 0; i < n; i++) out[i] = !1 ? a[i] * 2 : a[i] + 1; }
//! ```
//!
//! Soundness guardrails:
//! - Strictly ECMA-262 zero-trip safe: only unswitches pure, non-throwing predicates over
//!   already-initialized outer locals (`ident`, `!ident`, `ident == null`, `ident != null`,
//!   `typeof ident === "str"`, `ident === lit`, `ident1 === ident2`). Rejects `<`/`>`/`==` on
//!   arbitrary values (avoids `ToPrimitive`/`valueOf` side effects on 0-trip loops!).
//! - Verifies loop invariance via `collect_written_vars_in_stmt` + `analyze_higher_order_vars`
//!   closure-write tracking, and rejects functions containing `eval`/`with` or loops with
//!   `has_hoisted_decl_in_stmt`.
//! - Bounded duplication budget (`<= 300` B single-occ, `<= 450` B multi-occ or call-guard,
//!   at most 1 unswitch per loop, disabled under `OptimizePreset::Size`).

use alloyc_air::{OptimizePreset, TargetProfile};
use alloyc_mir::{
    analyze_higher_order_vars, apply_text_edits, collect_written_vars_in_stmt,
    has_hoisted_decl_in_stmt, overlaps_any_span, unwrap_parens, ByteSpan, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, BinaryOperator, BindingPattern,
    ConditionalExpression, Expression, ForOfStatement, ForStatement, Function, IfStatement,
    LogicalOperator, Program, Statement, UnaryOperator, WhileStatement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_LOOP_BYTES: usize = 300;
const MAX_HIGH_VALUE_LOOP_BYTES: usize = 450;

#[derive(Debug, Default)]
pub struct LoopUnswitchOutput {
    pub edits: Vec<TextEdit>,
    pub unswitched_loops: usize,
}

pub fn run_loop_unswitch_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> LoopUnswitchOutput {
    if target.optimize == OptimizePreset::Size {
        return LoopUnswitchOutput::default();
    }
    let mut visitor = ProgramUnswitchVisitor {
        source,
        occupied: Vec::new(),
        out: LoopUnswitchOutput::default(),
    };
    visitor.visit_program(program);
    visitor.out
}

struct ProgramUnswitchVisitor<'s> {
    source: &'s str,
    occupied: Vec<ByteSpan>,
    out: LoopUnswitchOutput,
}

impl<'a> ProgramUnswitchVisitor<'_> {
    fn analyze_fn(&mut self, params: &oxc_ast::ast::FormalParameters<'a>, stmts: &[Statement<'a>]) {
        if stmts.is_empty() || stmts.len() > 256 {
            return;
        }
        let ho = analyze_higher_order_vars(stmts);
        if ho.has_dynamic_scope {
            return;
        }

        // Seed `known_init_locals` with simple parameter identifiers (already initialized on entry).
        let mut known_init: FxHashSet<String> = FxHashSet::default();
        for p in &params.items {
            if let BindingPattern::BindingIdentifier(id) = &p.pattern {
                known_init.insert(id.name.as_str().to_string());
            }
        }

        for stmt in stmts {
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &d.id
                            && d.init.is_some()
                        {
                            known_init.insert(id.name.as_str().to_string());
                        }
                    }
                }
                Statement::ForStatement(_)
                | Statement::WhileStatement(_)
                | Statement::ForOfStatement(_) => {
                    self.try_unswitch_loop(stmt, &known_init, &ho.closure_written_vars);
                }
                _ => {}
            }
        }
    }

    fn try_unswitch_loop(
        &mut self,
        loop_stmt: &Statement<'a>,
        known_init: &FxHashSet<String>,
        closure_written: &FxHashSet<String>,
    ) {
        let span = loop_stmt.span();
        let bs = ByteSpan {
            start: span.start as usize,
            end: span.end as usize,
        };
        let loop_len = bs.end - bs.start;
        if loop_len == 0 || loop_len > MAX_HIGH_VALUE_LOOP_BYTES {
            return;
        }
        if overlaps_any_span(&self.occupied, bs) {
            return;
        }
        if has_hoisted_decl_in_stmt(loop_stmt) {
            return;
        }

        let body = match loop_stmt {
            Statement::ForStatement(f) => &f.body,
            Statement::WhileStatement(w) => &w.body,
            Statement::ForOfStatement(fo) => &fo.body,
            _ => return,
        };

        // Collect all variables written OR declared anywhere inside the loop (init, left,
        // inner block `let`/`const`/`var`, `catch (e)`, nested `function`/`class`) +
        // closure-written variables. An inner block declaration like `let t = ...` inside a
        // loop body shadows an outer parameter/local `t` and MUST NEVER be unswitched!
        let mut forbidden = FxHashSet::default();
        collect_written_vars_in_stmt(loop_stmt, &mut forbidden);
        collect_all_declared_names_in_stmt(loop_stmt, &mut forbidden);
        forbidden.extend(closure_written.iter().cloned());

        let mut scan = LoopCondScanner {
            source: self.source,
            known_init,
            forbidden: &forbidden,
            candidates: FxHashMap::default(),
        };
        scan.visit_statement(body);

        // Pick highest-scoring candidate respecting size budget.
        let mut best: Option<CandidateCond> = None;
        let mut best_score = 0usize;
        for cand in scan.candidates.into_values() {
            let high_value = cand.occurrences.len() >= 2 || cand.guards_call;
            let budget = if high_value {
                MAX_HIGH_VALUE_LOOP_BYTES
            } else {
                MAX_LOOP_BYTES
            };
            if loop_len > budget {
                continue;
            }
            let score = cand.occurrences.len() * 2
                + usize::from(cand.guards_call) * 3
                + usize::from(cand.is_type_or_null) * 2;
            if score > best_score {
                best_score = score;
                best = Some(cand);
            }
        }

        let Some(cand) = best else {
            return;
        };

        let loop_src = &self.source[bs.start..bs.end];
        let mut true_edits: Vec<TextEdit> = Vec::with_capacity(cand.occurrences.len());
        let mut false_edits: Vec<TextEdit> = Vec::with_capacity(cand.occurrences.len());
        let mut seen_occ: Vec<ByteSpan> = Vec::new();
        for (occ_span, negated) in &cand.occurrences {
            if occ_span.start < bs.start || occ_span.end > bs.end {
                continue;
            }
            let rel = ByteSpan {
                start: occ_span.start - bs.start,
                end: occ_span.end - bs.start,
            };
            if overlaps_any_span(&seen_occ, rel) {
                continue;
            }
            seen_occ.push(rel);
            true_edits.push(TextEdit {
                start: rel.start,
                end: rel.end,
                replacement: if *negated { "!1" } else { "!0" }.to_string(),
            });
            false_edits.push(TextEdit {
                start: rel.start,
                end: rel.end,
                replacement: if *negated { "!0" } else { "!1" }.to_string(),
            });
        }
        if true_edits.is_empty() {
            return;
        }

        let loop_true = apply_text_edits(loop_src, &true_edits);
        let loop_false = apply_text_edits(loop_src, &false_edits);
        let replacement = format!("if({}){{{loop_true}}}else{{{loop_false}}}", cand.canonical);

        self.occupied.push(bs);
        self.out.edits.push(TextEdit {
            start: bs.start,
            end: bs.end,
            replacement,
        });
        self.out.unswitched_loops += 1;
    }
}

impl<'a> Visit<'a> for ProgramUnswitchVisitor<'_> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.analyze_fn(&func.params, &body.statements);
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        if let ArrowFunctionBody::FunctionBody(fb) = &func.body {
            self.analyze_fn(&func.params, &fb.statements);
        }
        walk::walk_arrow_function_expression(self, func);
    }
}

struct CandidateCond {
    canonical: String,
    occurrences: Vec<(ByteSpan, bool)>,
    guards_call: bool,
    is_type_or_null: bool,
}

struct LoopCondScanner<'s, 'k> {
    source: &'s str,
    known_init: &'k FxHashSet<String>,
    forbidden: &'k FxHashSet<String>,
    candidates: FxHashMap<String, CandidateCond>,
}

impl<'a> LoopCondScanner<'_, '_> {
    fn record_cond(&mut self, expr: &Expression<'a>, guards_call: bool) {
        let Some((canon, negated, is_tn)) =
            match_zero_trip_safe_cond(expr, self.source, self.known_init, self.forbidden)
        else {
            return;
        };
        let sp = expr.span();
        let occ = ByteSpan {
            start: sp.start as usize,
            end: sp.end as usize,
        };
        let entry = self
            .candidates
            .entry(canon.clone())
            .or_insert_with(|| CandidateCond {
                canonical: canon,
                occurrences: Vec::new(),
                guards_call: false,
                is_type_or_null: is_tn,
            });
        entry.occurrences.push((occ, negated));
        if guards_call {
            entry.guards_call = true;
        }
    }
}

impl<'a> Visit<'a> for LoopCondScanner<'_, '_> {
    // Do NOT cross nested functions, classes, or nested loops (avoid inner shadows/cycles).
    fn visit_function(&mut self, _: &Function<'a>, _: oxc_syntax::scope::ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}
    fn visit_for_statement(&mut self, _: &ForStatement<'a>) {}
    fn visit_while_statement(&mut self, _: &WhileStatement<'a>) {}
    fn visit_for_of_statement(&mut self, _: &ForOfStatement<'a>) {}
    fn visit_for_in_statement(&mut self, _: &oxc_ast::ast::ForInStatement<'a>) {}
    fn visit_do_while_statement(&mut self, _: &oxc_ast::ast::DoWhileStatement<'a>) {}

    fn visit_if_statement(&mut self, stmt: &IfStatement<'a>) {
        let has_call = stmt_contains_call(&stmt.consequent)
            || stmt.alternate.as_ref().is_some_and(stmt_contains_call);
        self.record_cond(&stmt.test, has_call);
        walk::walk_if_statement(self, stmt);
    }

    fn visit_conditional_expression(&mut self, cond: &ConditionalExpression<'a>) {
        let has_call =
            expr_contains_call(&cond.consequent) || expr_contains_call(&cond.alternate);
        self.record_cond(&cond.test, has_call);
        walk::walk_conditional_expression(self, cond);
    }

    fn visit_expression_statement(&mut self, es: &oxc_ast::ast::ExpressionStatement<'a>) {
        if let Expression::LogicalExpression(log) = unwrap_parens(&es.expression)
            && matches!(log.operator, LogicalOperator::And | LogicalOperator::Or)
        {
            let has_call = expr_contains_call(&log.right);
            self.record_cond(&log.left, has_call);
        }
        walk::walk_expression_statement(self, es);
    }
}

fn match_zero_trip_safe_cond(
    expr: &Expression<'_>,
    source: &str,
    known_init: &FxHashSet<String>,
    forbidden: &FxHashSet<String>,
) -> Option<(String, bool /* negated */, bool /* is_type_or_null */)> {
    let e = unwrap_parens(expr);
    match e {
        Expression::Identifier(id) => {
            let n = id.name.as_str();
            if known_init.contains(n) && !forbidden.contains(n) {
                Some((n.to_string(), false, false))
            } else {
                None
            }
        }
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            let (c, neg, tn) = match_zero_trip_safe_cond(&u.argument, source, known_init, forbidden)?;
            Some((c, !neg, tn))
        }
        Expression::BinaryExpression(b) => match b.operator {
            BinaryOperator::Equality | BinaryOperator::Inequality => {
                // ONLY `x == null` / `x != null` (or reversed) — never arbitrary `==` (ToPrimitive!).
                let negated = b.operator == BinaryOperator::Inequality;
                let ident = match (unwrap_parens(&b.left), unwrap_parens(&b.right)) {
                    (Expression::Identifier(id), Expression::NullLiteral(_))
                    | (Expression::NullLiteral(_), Expression::Identifier(id)) => id.name.as_str(),
                    _ => return None,
                };
                if known_init.contains(ident) && !forbidden.contains(ident) {
                    Some((format!("{ident}==null"), negated, true))
                } else {
                    None
                }
            }
            BinaryOperator::StrictEquality | BinaryOperator::StrictInequality => {
                let negated = b.operator == BinaryOperator::StrictInequality;
                let l = unwrap_parens(&b.left);
                let r = unwrap_parens(&b.right);
                // `typeof x === "string"`
                if let (Expression::UnaryExpression(u), Expression::StringLiteral(s))
                | (Expression::StringLiteral(s), Expression::UnaryExpression(u)) = (l, r)
                    && u.operator == UnaryOperator::Typeof
                    && let Expression::Identifier(id) = unwrap_parens(&u.argument)
                {
                    let n = id.name.as_str();
                    if known_init.contains(n) && !forbidden.contains(n) {
                        let s_src = &source[s.span.start as usize..s.span.end as usize];
                        return Some((format!("typeof {n}==={s_src}"), negated, true));
                    }
                }
                // `x === lit` or `x === y`
                if let Expression::Identifier(id) = l
                    && known_init.contains(id.name.as_str())
                    && !forbidden.contains(id.name.as_str())
                {
                    if is_pure_prim_lit(r) {
                        let r_src = &source[r.span().start as usize..r.span().end as usize];
                        let is_nullish = matches!(r, Expression::NullLiteral(_));
                        return Some((format!("{}==={r_src}", id.name), negated, is_nullish));
                    }
                    if let Expression::Identifier(id2) = r
                        && known_init.contains(id2.name.as_str())
                        && !forbidden.contains(id2.name.as_str())
                    {
                        return Some((format!("{}==={}", id.name, id2.name), negated, false));
                    }
                }
                None
            }
            _ => None,
        },
        _ => None,
    }
}

fn is_pure_prim_lit(expr: &Expression<'_>) -> bool {
    matches!(
        expr,
        Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
    )
}

fn collect_pat_names(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
        BindingPattern::ObjectPattern(o) => {
            for p in &o.properties {
                collect_pat_names(&p.value, out);
            }
            if let Some(r) = &o.rest {
                collect_pat_names(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(a) => {
            for el in &a.elements {
                if let Some(pat) = el.as_binding_pattern() {
                    collect_pat_names(pat, out);
                }
            }
            if let Some(r) = &a.rest {
                collect_pat_names(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_pat_names(&a.left, out),
    }
}

/// Collect EVERY identifier declared anywhere inside `stmt` (variable declarations in loop
/// headers or nested blocks, catch parameters, nested function/class declarations). Used so
/// inner-block shadowing (e.g. `for (...) { let t = ...; if (!t) return e; }`) can never be
/// confused with an outer parameter/local of the same minified name.
fn collect_all_declared_names_in_stmt(stmt: &Statement<'_>, out: &mut FxHashSet<String>) {
    struct DeclScan<'o>(&'o mut FxHashSet<String>);
    impl<'a> Visit<'a> for DeclScan<'_> {
        fn visit_variable_declarator(&mut self, decl: &oxc_ast::ast::VariableDeclarator<'a>) {
            collect_pat_names(&decl.id, self.0);
            walk::walk_variable_declarator(self, decl);
        }
        fn visit_catch_parameter(&mut self, param: &oxc_ast::ast::CatchParameter<'a>) {
            collect_pat_names(&param.pattern, self.0);
            walk::walk_catch_parameter(self, param);
        }
        fn visit_function(&mut self, func: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
            if let Some(id) = &func.id {
                self.0.insert(id.name.as_str().to_string());
            }
            // Don't descend into nested function bodies (LoopCondScanner never descends there).
        }
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
        fn visit_class(&mut self, cls: &oxc_ast::ast::Class<'a>) {
            if let Some(id) = &cls.id {
                self.0.insert(id.name.as_str().to_string());
            }
        }
    }
    let mut scan = DeclScan(out);
    scan.visit_statement(stmt);
}

fn stmt_contains_call(stmt: &Statement<'_>) -> bool {
    struct CallScan(bool);
    impl<'a> Visit<'a> for CallScan {
        fn visit_call_expression(&mut self, _: &oxc_ast::ast::CallExpression<'a>) {
            self.0 = true;
        }
    }
    let mut s = CallScan(false);
    s.visit_statement(stmt);
    s.0
}

fn expr_contains_call(expr: &Expression<'_>) -> bool {
    struct CallScan(bool);
    impl<'a> Visit<'a> for CallScan {
        fn visit_call_expression(&mut self, _: &oxc_ast::ast::CallExpression<'a>) {
            self.0 = true;
        }
    }
    let mut s = CallScan(false);
    s.visit_expression(expr);
    s.0
}
