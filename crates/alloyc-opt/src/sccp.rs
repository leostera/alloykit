//! Flow-sensitive Region-SSA Sparse/Dense Conditional Dataflow Pass (SCCP).
//!
//! Combines two 2026 compiler research designs:
//! - *JSIR: A Reversible Intermediate Representation for JavaScript Analysis and Transformation*
//!   (Tan et al., arXiv:2612.14022): region-based dense+sparse conditional dataflow over
//!   structured JS control flow, preserving AST reversibility and explicit L-value vs R-value
//!   separation.
//! - *SSA without Dominance for Higher-Order Programs*
//!   (Leißa & Griebler, arXiv:2604.09961): free-variable closure-write tracking so local
//!   mutable `let` bindings never written by nested closures can be soundly tracked across
//!   opaque calls, branches, early-return guards, and reassignments.

use alloyc_mir::{
    analyze_higher_order_vars, collect_written_vars_in_expr, collect_written_vars_in_stmt,
    collect_written_vars_in_target, emit_js_string, has_hoisted_decl_in_stmt, unwrap_parens,
    ByteSpan, TextEdit,
};
use oxc_ast::ast::{
    AssignmentExpression, AssignmentOperator, AssignmentTarget, BinaryExpression, BinaryOperator,
    BindingPattern, Expression, Function, LogicalExpression, LogicalOperator, ObjectPropertyKind,
    Program, SimpleAssignmentTarget, Statement, UnaryExpression, UnaryOperator,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct SccpOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
}

/// Run flow-sensitive region-based SCCP over all function bodies in `program`.
pub fn run_sccp_pass(program: &Program<'_>, source: &str) -> SccpOutput {
    let mut shadowed_globals = FxHashSet::default();
    for g in ["Array", "Number", "String", "Boolean", "Math", "Object"] {
        if top_level_declares_ident(program, g) {
            shadowed_globals.insert(g);
        }
    }
    let mut visitor = SccpProgramVisitor {
        source,
        shadowed_globals,
        edits: Vec::new(),
        occupied: Vec::new(),
        compiled_sites: 0,
    };
    visitor.visit_program(program);
    SccpOutput {
        edits: visitor.edits,
        compiled_sites: visitor.compiled_sites,
    }
}

fn top_level_declares_ident(program: &Program<'_>, name: &str) -> bool {
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && id.name.as_str() == name
                    {
                        return true;
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if f.id.as_ref().is_some_and(|id| id.name.as_str() == name) {
                    return true;
                }
            }
            Statement::ClassDeclaration(c) => {
                if c.id.as_ref().is_some_and(|id| id.name.as_str() == name) {
                    return true;
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers
                    && specs.iter().any(|s| s.local().name.as_str() == name)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq)]
enum SccpPrim {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Undef,
}

impl SccpPrim {
    fn js_typeof(&self) -> &'static str {
        match self {
            SccpPrim::Str(_) => "string",
            SccpPrim::Num(_) => "number",
            SccpPrim::Bool(_) => "boolean",
            SccpPrim::Null => "object",
            SccpPrim::Undef => "undefined",
        }
    }

    fn is_truthy(&self) -> bool {
        match self {
            SccpPrim::Str(s) => !s.is_empty(),
            SccpPrim::Num(n) => *n != 0.0 && !n.is_nan(),
            SccpPrim::Bool(b) => *b,
            SccpPrim::Null | SccpPrim::Undef => false,
        }
    }

    /// True if `===` equality with `self` implies `Object.is` identity (no `-0`/`NaN` ambiguity).
    fn exact_strict_eq(&self) -> bool {
        match self {
            SccpPrim::Num(n) => *n != 0.0 && !n.is_nan(),
            _ => true,
        }
    }

    fn strict_eq(&self, other: &SccpPrim) -> bool {
        match (self, other) {
            (SccpPrim::Str(a), SccpPrim::Str(b)) => a == b,
            (SccpPrim::Num(a), SccpPrim::Num(b)) => a == b,
            (SccpPrim::Bool(a), SccpPrim::Bool(b)) => a == b,
            (SccpPrim::Null, SccpPrim::Null) | (SccpPrim::Undef, SccpPrim::Undef) => true,
            _ => false,
        }
    }

    /// True when two primitives represent the exact same JS value (`Object.is` semantics).
    fn same_value(&self, other: &SccpPrim) -> bool {
        match (self, other) {
            (SccpPrim::Num(a), SccpPrim::Num(b)) => {
                if a.is_nan() && b.is_nan() {
                    true
                } else if *a == 0.0 && *b == 0.0 {
                    a.is_sign_positive() == b.is_sign_positive()
                } else {
                    a == b
                }
            }
            _ => self.strict_eq(other),
        }
    }

    fn to_js_literal(&self) -> Option<String> {
        match self {
            SccpPrim::Str(s) => {
                if s.len() > 16 {
                    return None;
                }
                Some(emit_js_string(s))
            }
            SccpPrim::Num(n) => {
                if n.is_nan() {
                    Some("NaN".to_string())
                } else if n.is_infinite() {
                    Some(if n.is_sign_positive() {
                        "Infinity".to_string()
                    } else {
                        "(-Infinity)".to_string()
                    })
                } else if *n == 0.0 && n.is_sign_negative() {
                    Some("(-0)".to_string())
                } else if *n < 0.0 {
                    if n.fract() == 0.0 && n.abs() < 1e15 {
                        Some(format!("({})", *n as i64))
                    } else {
                        Some(format!("({n})"))
                    }
                } else if n.fract() == 0.0 && n.abs() < 1e15 {
                    Some(format!("{}", *n as i64))
                } else {
                    Some(format!("{n}"))
                }
            }
            SccpPrim::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
            SccpPrim::Null => Some("null".to_string()),
            SccpPrim::Undef => Some("(void 0)".to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum DenseVal {
    Const(SccpPrim),
    TypeOf(&'static str),
    /// Proven JS Array (from array literal or `Array.isArray(x)` guard):
    /// `typeof === "object"`, truthy, non-null, `Array.isArray === true`.
    Array,
    /// Proven non-null object (from object literal):
    /// `typeof === "object"`, truthy, non-null.
    NonNullObj,
    /// Proven neither `null` nor `undefined` (from `x != null` / `x !== null && x !== undefined`).
    NonNull,
    Top,
}

impl DenseVal {
    fn is_non_null(&self) -> bool {
        match self {
            DenseVal::Const(SccpPrim::Null | SccpPrim::Undef) => false,
            DenseVal::Const(_) => true,
            DenseVal::TypeOf(t) => !matches!(*t, "undefined" | "object"),
            DenseVal::Array | DenseVal::NonNullObj | DenseVal::NonNull => true,
            DenseVal::Top => false,
        }
    }

    fn join(&self, other: &DenseVal) -> DenseVal {
        if self == other {
            return self.clone();
        }
        match (self, other) {
            (DenseVal::Const(a), DenseVal::Const(b)) => {
                if a.same_value(b) {
                    DenseVal::Const(a.clone())
                } else if a.js_typeof() == b.js_typeof() {
                    DenseVal::TypeOf(a.js_typeof())
                } else if self.is_non_null() && other.is_non_null() {
                    DenseVal::NonNull
                } else {
                    DenseVal::Top
                }
            }
            (DenseVal::Array, DenseVal::NonNullObj) | (DenseVal::NonNullObj, DenseVal::Array) => {
                DenseVal::NonNullObj
            }
            (a, b) => match (a.known_typeof(), b.known_typeof()) {
                (Some(ta), Some(tb)) if ta == tb => DenseVal::TypeOf(ta),
                _ if a.is_non_null() && b.is_non_null() => DenseVal::NonNull,
                _ => DenseVal::Top,
            },
        }
    }

    fn known_typeof(&self) -> Option<&'static str> {
        match self {
            DenseVal::Const(c) => Some(c.js_typeof()),
            DenseVal::TypeOf(t) => Some(*t),
            DenseVal::Array | DenseVal::NonNullObj => Some("object"),
            DenseVal::NonNull | DenseVal::Top => None,
        }
    }

    fn known_truthy(&self) -> Option<bool> {
        match self {
            DenseVal::Const(c) => Some(c.is_truthy()),
            DenseVal::TypeOf("undefined") => Some(false),
            DenseVal::TypeOf("function") | DenseVal::Array | DenseVal::NonNullObj => Some(true),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct RegionState {
    /// Local bindings currently in scope and safe to track (not closure-written, not `var`).
    env: FxHashMap<String, DenseVal>,
    reachable: bool,
}

impl RegionState {
    fn new() -> Self {
        Self {
            env: FxHashMap::default(),
            reachable: true,
        }
    }

    fn join(&self, other: &RegionState) -> RegionState {
        if !self.reachable {
            return other.clone();
        }
        if !other.reachable {
            return self.clone();
        }
        let mut merged = FxHashMap::default();
        for (k, v1) in &self.env {
            if let Some(v2) = other.env.get(k) {
                merged.insert(k.clone(), v1.join(v2));
            }
        }
        RegionState {
            env: merged,
            reachable: true,
        }
    }

    fn widen_names(&mut self, names: &FxHashSet<String>) {
        for n in names {
            if let Some(slot) = self.env.get_mut(n) {
                *slot = DenseVal::Top;
            }
        }
    }
}

struct SccpProgramVisitor<'s> {
    source: &'s str,
    shadowed_globals: FxHashSet<&'static str>,
    edits: Vec<TextEdit>,
    occupied: Vec<ByteSpan>,
    compiled_sites: usize,
}

impl<'a> SccpProgramVisitor<'_> {
    fn analyze_fn_body(
        &mut self,
        params: &oxc_ast::ast::FormalParameters<'a>,
        stmts: &[Statement<'a>],
    ) {
        if stmts.is_empty() || stmts.len() > 256 {
            return;
        }
        // Fast O(stmts.len()) pre-filter: skip trivial functions that declare no lexical
        // `let`/`const` bindings and contain no control-flow/branching guards at top level.
        if !fn_may_benefit_from_sccp(stmts) {
            return;
        }
        let ho = analyze_higher_order_vars(stmts);
        if ho.has_dynamic_scope {
            return;
        }

        let mut initial = RegionState::new();
        for p in &params.items {
            if let BindingPattern::BindingIdentifier(id) = &p.pattern {
                let name = id.name.as_str();
                if !ho.closure_written_vars.contains(name) && !ho.hoisted_var_decls.contains(name) {
                    initial.env.insert(name.to_string(), DenseVal::Top);
                }
            }
        }

        let mut analyzer = FnSccpAnalyzer {
            source: self.source,
            shadowed_globals: &self.shadowed_globals,
            blocked_vars: &ho.closure_written_vars,
            hoisted_vars: &ho.hoisted_var_decls,
            edits: &mut self.edits,
            occupied: &mut self.occupied,
            compiled_sites: &mut self.compiled_sites,
        };
        analyzer.analyze_stmts(stmts, &mut initial);
    }
}

impl<'a> Visit<'a> for SccpProgramVisitor<'_> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.analyze_fn_body(&func.params, &body.statements);
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(
        &mut self,
        func: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &func.body {
            self.analyze_fn_body(&func.params, &fb.statements);
        }
        walk::walk_arrow_function_expression(self, func);
    }
}

struct FnSccpAnalyzer<'s, 'b> {
    source: &'s str,
    shadowed_globals: &'b FxHashSet<&'static str>,
    blocked_vars: &'b FxHashSet<String>,
    hoisted_vars: &'b FxHashSet<String>,
    edits: &'b mut Vec<TextEdit>,
    occupied: &'b mut Vec<ByteSpan>,
    compiled_sites: &'b mut usize,
}

impl<'a> FnSccpAnalyzer<'_, '_> {
    fn global_unshadowed(&self, name: &str, state: &RegionState) -> bool {
        !self.shadowed_globals.contains(name)
            && !state.env.contains_key(name)
            && !self.blocked_vars.contains(name)
            && !self.hoisted_vars.contains(name)
    }
    fn is_trackable(&self, name: &str) -> bool {
        !self.blocked_vars.contains(name)
            && !self.hoisted_vars.contains(name)
            && name != "arguments"
            && name != "eval"
            && name != "undefined"
    }

    fn emit_edit(&mut self, start: u32, end: u32, replacement: String) {
        let span = ByteSpan {
            start: start as usize,
            end: end as usize,
        };
        if self.source[span.start..span.end] == replacement {
            return;
        }
        // If an outer expression/statement folds completely, drop any strictly nested inner
        // edits inside `[span.start, span.end]` so dead branches & folded comparisons vanish in 1 pass!
        let has_partial_or_enclosing = self
            .occupied
            .iter()
            .any(|o| !(o.start >= span.start && o.end <= span.end) && o.start < span.end && span.start < o.end);
        if has_partial_or_enclosing {
            return;
        }
        self.occupied
            .retain(|o| !(o.start >= span.start && o.end <= span.end));
        self.edits
            .retain(|e| !(e.start >= span.start && e.end <= span.end));
        self.occupied.push(span);
        self.edits.push(TextEdit {
            start: span.start,
            end: span.end,
            replacement,
        });
        *self.compiled_sites += 1;
    }

    fn analyze_stmts(&mut self, stmts: &[Statement<'a>], state: &mut RegionState) {
        for stmt in stmts {
            if !state.reachable {
                break;
            }
            self.analyze_stmt(stmt, state);
        }
    }

    fn analyze_block_stmts(&mut self, stmts: &[Statement<'a>], state: &mut RegionState) {
        // Save outer bindings that may be shadowed by block-scoped `let`/`const`.
        let mut shadowed: Vec<(String, Option<DenseVal>)> = Vec::new();
        let mut block_decls: FxHashSet<String> = FxHashSet::default();
        for s in stmts {
            if let Statement::VariableDeclaration(vd) = s
                && matches!(
                    vd.kind,
                    VariableDeclarationKind::Let | VariableDeclarationKind::Const
                )
            {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                        let name = id.name.to_string();
                        if block_decls.insert(name.clone()) {
                            let prev = state.env.remove(&name);
                            shadowed.push((name, prev));
                        }
                    }
                }
            }
        }

        self.analyze_stmts(stmts, state);

        // Restore outer bindings and drop block-local bindings.
        for (name, prev) in shadowed {
            match prev {
                Some(v) => {
                    state.env.insert(name, v);
                }
                None => {
                    state.env.remove(&name);
                }
            }
        }
    }

    fn analyze_stmt(&mut self, stmt: &Statement<'a>, state: &mut RegionState) {
        match stmt {
            Statement::BlockStatement(block) => {
                self.analyze_block_stmts(&block.body, state);
            }
            Statement::VariableDeclaration(vd) => {
                let is_lexical = matches!(
                    vd.kind,
                    VariableDeclarationKind::Let | VariableDeclarationKind::Const
                );
                for decl in &vd.declarations {
                    let val = if let Some(init) = &decl.init {
                        self.eval_and_rewrite_expr(init, state, false)
                    } else if is_lexical {
                        DenseVal::Const(SccpPrim::Undef)
                    } else {
                        DenseVal::Top
                    };
                    if let BindingPattern::BindingIdentifier(id) = &decl.id {
                        let name = id.name.as_str();
                        if is_lexical && self.is_trackable(name) {
                            state.env.insert(name.to_string(), val);
                        } else {
                            state.env.remove(name);
                        }
                    } else {
                        self.invalidate_pattern(&decl.id, state);
                    }
                }
            }
            Statement::ExpressionStatement(es) => {
                self.eval_and_rewrite_expr(&es.expression, state, false);
            }
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument {
                    self.eval_and_rewrite_expr(arg, state, false);
                }
                state.reachable = false;
            }
            Statement::ThrowStatement(th) => {
                self.eval_and_rewrite_expr(&th.argument, state, false);
                state.reachable = false;
            }
            Statement::BreakStatement(_) | Statement::ContinueStatement(_) => {
                state.reachable = false;
            }
            Statement::IfStatement(ifs) => {
                let test_val = self.eval_and_rewrite_expr(&ifs.test, state, false);

                // Conditional executability (JSIR §5.1): if condition is statically known,
                // only traverse the live branch so dead-branch mutations never pollute join!
                if let Some(truthy) = test_val.known_truthy() {
                    let dead_stmt = if truthy {
                        ifs.alternate.as_ref()
                    } else {
                        Some(&ifs.consequent)
                    };
                    let dead_has_hoisted = dead_stmt.is_some_and(has_hoisted_decl_in_stmt);
                    if !dead_has_hoisted && is_pure_local_expr(&ifs.test, &state.env) {
                        if truthy {
                            let cons_src =
                                &self.source[ifs.consequent.span().start as usize
                                    ..ifs.consequent.span().end as usize];
                            self.emit_edit(ifs.span.start, ifs.span.end, cons_src.to_string());
                            self.analyze_stmt(&ifs.consequent, state);
                            return;
                        } else if let Some(alt) = &ifs.alternate {
                            let alt_src =
                                &self.source[alt.span().start as usize..alt.span().end as usize];
                            self.emit_edit(ifs.span.start, ifs.span.end, alt_src.to_string());
                            self.analyze_stmt(alt, state);
                            return;
                        } else {
                            self.emit_edit(ifs.span.start, ifs.span.end, ";".to_string());
                            return;
                        }
                    }
                    // Even if we didn't delete the dead branch syntactically (e.g. side-effecting
                    // test or hoisted var), ONLY flow data through the live branch!
                    if truthy {
                        self.analyze_stmt(&ifs.consequent, state);
                    } else if let Some(alt) = &ifs.alternate {
                        self.analyze_stmt(alt, state);
                    }
                    return;
                }

                // Path-sensitive refinement (`Guard#`) for both branches.
                let mut then_state = state.clone();
                let mut else_state = state.clone();
                self.refine_from_guard(&ifs.test, true, &mut then_state);
                self.refine_from_guard(&ifs.test, false, &mut else_state);

                self.analyze_stmt(&ifs.consequent, &mut then_state);
                if let Some(alt) = &ifs.alternate {
                    self.analyze_stmt(alt, &mut else_state);
                }
                *state = then_state.join(&else_state);
            }
            Statement::WhileStatement(w) => {
                let mut written = FxHashSet::default();
                collect_written_vars_in_expr(&w.test, &mut written);
                collect_written_vars_in_stmt(&w.body, &mut written);
                state.widen_names(&written);
                let mut body_state = state.clone();
                self.eval_and_rewrite_expr(&w.test, &mut body_state, false);
                self.refine_from_guard(&w.test, true, &mut body_state);
                self.analyze_stmt(&w.body, &mut body_state);
                state.widen_names(&written);
            }
            Statement::DoWhileStatement(dw) => {
                let mut written = FxHashSet::default();
                collect_written_vars_in_stmt(&dw.body, &mut written);
                collect_written_vars_in_expr(&dw.test, &mut written);
                state.widen_names(&written);
                let mut body_state = state.clone();
                self.analyze_stmt(&dw.body, &mut body_state);
                self.eval_and_rewrite_expr(&dw.test, &mut body_state, false);
                state.widen_names(&written);
            }
            Statement::ForStatement(f) => {
                let mut written = FxHashSet::default();
                if let Some(t) = &f.test {
                    collect_written_vars_in_expr(t, &mut written);
                }
                if let Some(u) = &f.update {
                    collect_written_vars_in_expr(u, &mut written);
                }
                collect_written_vars_in_stmt(&f.body, &mut written);
                state.widen_names(&written);
                let mut body_state = state.clone();
                if let Some(t) = &f.test {
                    self.eval_and_rewrite_expr(t, &mut body_state, false);
                    self.refine_from_guard(t, true, &mut body_state);
                }
                self.analyze_stmt(&f.body, &mut body_state);
                state.widen_names(&written);
            }
            Statement::ForInStatement(fi) => {
                let mut written = FxHashSet::default();
                collect_written_vars_in_stmt(stmt, &mut written);
                state.widen_names(&written);
                let mut body_state = state.clone();
                self.analyze_stmt(&fi.body, &mut body_state);
                state.widen_names(&written);
            }
            Statement::ForOfStatement(fo) => {
                let mut written = FxHashSet::default();
                collect_written_vars_in_stmt(stmt, &mut written);
                state.widen_names(&written);
                let mut body_state = state.clone();
                self.analyze_stmt(&fo.body, &mut body_state);
                state.widen_names(&written);
            }
            Statement::TryStatement(ts) => {
                let mut written = FxHashSet::default();
                collect_written_vars_in_stmt(stmt, &mut written);
                let mut try_state = state.clone();
                self.analyze_block_stmts(&ts.block.body, &mut try_state);
                state.widen_names(&written);
                if let Some(handler) = &ts.handler {
                    let mut catch_state = state.clone();
                    self.analyze_block_stmts(&handler.body.body, &mut catch_state);
                }
                if let Some(fin) = &ts.finalizer {
                    let mut fin_state = state.clone();
                    self.analyze_block_stmts(&fin.body, &mut fin_state);
                }
                state.widen_names(&written);
            }
            Statement::SwitchStatement(sw) => {
                self.eval_and_rewrite_expr(&sw.discriminant, state, false);
                let mut written = FxHashSet::default();
                collect_written_vars_in_stmt(stmt, &mut written);
                state.widen_names(&written);
                for case in &sw.cases {
                    let mut case_state = state.clone();
                    self.analyze_stmts(&case.consequent, &mut case_state);
                }
                state.widen_names(&written);
            }
            Statement::LabeledStatement(ls) => {
                self.analyze_stmt(&ls.body, state);
            }
            _ => {
                // Any other statement: conservatively widen anything it writes.
                let mut written = FxHashSet::default();
                collect_written_vars_in_stmt(stmt, &mut written);
                state.widen_names(&written);
            }
        }
    }

    fn invalidate_pattern(&self, pat: &BindingPattern<'a>, state: &mut RegionState) {
        match pat {
            BindingPattern::BindingIdentifier(id) => {
                state.env.remove(id.name.as_str());
            }
            BindingPattern::ObjectPattern(obj) => {
                for p in &obj.properties {
                    self.invalidate_pattern(&p.value, state);
                }
                if let Some(r) = &obj.rest {
                    self.invalidate_pattern(&r.argument, state);
                }
            }
            BindingPattern::ArrayPattern(arr) => {
                for el in &arr.elements {
                    if let Some(bp) = el.as_binding_pattern() {
                        self.invalidate_pattern(bp, state);
                    }
                }
                if let Some(r) = &arr.rest {
                    self.invalidate_pattern(&r.argument, state);
                }
            }
            BindingPattern::AssignmentPattern(ap) => {
                self.invalidate_pattern(&ap.left, state);
            }
        }
    }

    /// Refine `state` from a boolean guard `expr` assuming it evaluated to `truthy`.
    fn refine_from_guard(
        &self,
        expr: &Expression<'a>,
        truthy: bool,
        state: &mut RegionState,
    ) {
        let expr = unwrap_parens(expr);
        match expr {
            Expression::UnaryExpression(u) if matches!(u.operator, UnaryOperator::LogicalNot) => {
                self.refine_from_guard(&u.argument, !truthy, state);
            }
            Expression::LogicalExpression(log) => match (log.operator, truthy) {
                (LogicalOperator::And, true) => {
                    self.refine_from_guard(&log.left, true, state);
                    self.refine_from_guard(&log.right, true, state);
                }
                (LogicalOperator::Or, false) => {
                    self.refine_from_guard(&log.left, false, state);
                    self.refine_from_guard(&log.right, false, state);
                }
                _ => {}
            },
            Expression::CallExpression(call) if truthy => {
                // `Array.isArray(x)` refines `x` -> `DenseVal::Array` (when `Array` is not shadowed).
                if self.global_unshadowed("Array", state)
                    && !call.optional
                    && call.arguments.len() == 1
                    && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                    && !me.optional
                    && let Expression::Identifier(obj) = unwrap_parens(&me.object)
                    && obj.name.as_str() == "Array"
                    && me.property.name.as_str() == "isArray"
                    && !state.env.contains_key("Array")
                    && let Some(arg) = call.arguments[0].as_expression()
                    && let Expression::Identifier(id) = unwrap_parens(arg)
                    && state.env.contains_key(id.name.as_str())
                {
                    state.env.insert(id.name.to_string(), DenseVal::Array);
                }
            }
            Expression::BinaryExpression(bin) => {
                // Loose nullish check `x != null` / `x == null` refines `NonNull`!
                if matches!(bin.operator, BinaryOperator::Inequality | BinaryOperator::Equality) {
                    let is_neq = matches!(bin.operator, BinaryOperator::Inequality);
                    let holds_non_null = if truthy { is_neq } else { !is_neq };
                    if holds_non_null {
                        let target = match (unwrap_parens(&bin.left), unwrap_parens(&bin.right)) {
                            (Expression::Identifier(id), Expression::NullLiteral(_))
                            | (Expression::NullLiteral(_), Expression::Identifier(id)) => Some(id.name.as_str()),
                            _ => None,
                        };
                        if let Some(name) = target
                            && let Some(cur) = state.env.get(name)
                            && matches!(cur, DenseVal::Top)
                        {
                            state.env.insert(name.to_string(), DenseVal::NonNull);
                        }
                    }
                    return;
                }
                let is_eq = match bin.operator {
                    BinaryOperator::StrictEquality => Some(true),
                    BinaryOperator::StrictInequality => Some(false),
                    _ => None,
                };
                let Some(op_eq) = is_eq else { return };
                let holds_eq = if truthy { op_eq } else { !op_eq };
                if !holds_eq {
                    return;
                }
                self.refine_strict_eq(&bin.left, &bin.right, state);
                self.refine_strict_eq(&bin.right, &bin.left, state);
            }
            _ => {}
        }
    }

    fn refine_strict_eq(
        &self,
        lhs: &Expression<'a>,
        rhs: &Expression<'a>,
        state: &mut RegionState,
    ) {
        let lhs = unwrap_parens(lhs);
        let rhs = unwrap_parens(rhs);

        // Pattern 1: `x === <exact_const>`
        if let Expression::Identifier(id) = lhs {
            let name = id.name.as_str();
            if state.env.contains_key(name)
                && let Some(prim) = eval_static_prim(rhs)
                && prim.exact_strict_eq()
            {
                state.env.insert(name.to_string(), DenseVal::Const(prim));
            }
        }

        // Pattern 2: `typeof x === "string" | "number" | "boolean" | "undefined" | "function" | "object"`
        if let Expression::UnaryExpression(u) = lhs
            && matches!(u.operator, UnaryOperator::Typeof)
            && let Expression::Identifier(id) = unwrap_parens(&u.argument)
        {
            let name = id.name.as_str();
            if state.env.contains_key(name)
                && let Expression::StringLiteral(s) = rhs
            {
                let ty = match s.value.as_str() {
                    Some("string") => Some("string"),
                    Some("number") => Some("number"),
                    Some("boolean") => Some("boolean"),
                    Some("undefined") => Some("undefined"),
                    Some("function") => Some("function"),
                    Some("object") => Some("object"),
                    Some("symbol") => Some("symbol"),
                    Some("bigint") => Some("bigint"),
                    _ => None,
                };
                if let Some(t) = ty {
                    if t == "undefined" {
                        state
                            .env
                            .insert(name.to_string(), DenseVal::Const(SccpPrim::Undef));
                    } else if !matches!(state.env.get(name), Some(DenseVal::Const(_))) {
                        state.env.insert(name.to_string(), DenseVal::TypeOf(t));
                    }
                }
            }
        }
    }

    /// Evaluate `expr` under `state`, updating `state` for assignments/side effects,
    /// and emitting sound constant-folding / copy-propagation edits.
    ///
    /// `in_shorthand_prop`: true when `expr` is the value of `{ x }` so replacing `x`
    /// with `1` emits `x: 1` instead of invalid `{ 1 }`.
    fn eval_and_rewrite_expr(
        &mut self,
        expr: &Expression<'a>,
        state: &mut RegionState,
        in_shorthand_prop: bool,
    ) -> DenseVal {
        match expr {
            Expression::ParenthesizedExpression(p) => {
                self.eval_and_rewrite_expr(&p.expression, state, false)
            }
            Expression::StringLiteral(s) => s
                .value
                .as_str()
                .map(|v| DenseVal::Const(SccpPrim::Str(v.to_string())))
                .unwrap_or(DenseVal::TypeOf("string")),
            Expression::NumericLiteral(n) => DenseVal::Const(SccpPrim::Num(n.value)),
            Expression::BooleanLiteral(b) => DenseVal::Const(SccpPrim::Bool(b.value)),
            Expression::NullLiteral(_) => DenseVal::Const(SccpPrim::Null),
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                if name == "undefined" && !state.env.contains_key("undefined") {
                    return DenseVal::Const(SccpPrim::Undef);
                }
                if let Some(val) = state.env.get(name).cloned() {
                    if let DenseVal::Const(ref prim) = val
                        && let Some(mut lit) = prim.to_js_literal()
                    {
                        if matches!(prim, SccpPrim::Num(_))
                            && !lit.starts_with('(')
                            && self.source[id.span.end as usize..]
                                .trim_start()
                                .starts_with('.')
                        {
                            lit = format!("({lit})");
                        }
                        let repl = if in_shorthand_prop {
                            format!("{name}:{lit}")
                        } else {
                            lit
                        };
                        // Size-aware substitution: only replace a bare identifier directly when
                        // the literal does not bloat code size; compound expressions (comparisons,
                        // `typeof`, `if`, ternaries, logicals) still fold directly via `DenseVal`!
                        if repl.len() <= name.len() {
                            self.emit_edit(id.span.start, id.span.end, repl);
                        }
                    }
                    val
                } else {
                    DenseVal::Top
                }
            }
            Expression::UnaryExpression(u) => self.eval_unary(u, state),
            Expression::BinaryExpression(bin) => self.eval_binary(bin, state),
            Expression::LogicalExpression(log) => self.eval_logical(log, state),
            Expression::ConditionalExpression(cond) => {
                let test_val = self.eval_and_rewrite_expr(&cond.test, state, false);
                if let Some(truthy) = test_val.known_truthy() {
                    let live = if truthy {
                        &cond.consequent
                    } else {
                        &cond.alternate
                    };
                    let val = self.eval_and_rewrite_expr(live, state, false);
                    if is_pure_local_expr(&cond.test, &state.env) {
                        let live_src =
                            &self.source[live.span().start as usize..live.span().end as usize];
                        self.emit_edit(cond.span.start, cond.span.end, format!("({live_src})"));
                    }
                    return val;
                }
                let mut then_state = state.clone();
                let mut else_state = state.clone();
                self.refine_from_guard(&cond.test, true, &mut then_state);
                self.refine_from_guard(&cond.test, false, &mut else_state);
                let v1 = self.eval_and_rewrite_expr(&cond.consequent, &mut then_state, false);
                let v2 = self.eval_and_rewrite_expr(&cond.alternate, &mut else_state, false);
                *state = then_state.join(&else_state);
                v1.join(&v2)
            }
            Expression::AssignmentExpression(assign) => self.eval_assignment(assign, state),
            Expression::UpdateExpression(upd) => {
                if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &upd.argument
                    && let Some(slot) = state.env.get_mut(id.name.as_str())
                {
                    *slot = DenseVal::TypeOf("number");
                }
                DenseVal::TypeOf("number")
            }
            Expression::SequenceExpression(seq) => {
                let mut last = DenseVal::Top;
                for e in &seq.expressions {
                    last = self.eval_and_rewrite_expr(e, state, false);
                }
                last
            }
            Expression::CallExpression(call) => {
                // Fold redundant `Array.isArray(x)` -> `true` when `x` is proven `DenseVal::Array`!
                if !call.optional
                    && call.arguments.len() == 1
                    && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                    && !me.optional
                    && let Expression::Identifier(obj) = unwrap_parens(&me.object)
                    && obj.name.as_str() == "Array"
                    && me.property.name.as_str() == "isArray"
                    && self.global_unshadowed("Array", state)
                    && let Some(arg) = call.arguments[0].as_expression()
                    && let Expression::Identifier(id) = unwrap_parens(arg)
                    && matches!(state.env.get(id.name.as_str()), Some(DenseVal::Array))
                {
                    self.emit_edit(call.span.start, call.span.end, "true".to_string());
                    return DenseVal::Const(SccpPrim::Bool(true));
                }
                self.eval_and_rewrite_expr(&call.callee, state, false);
                for arg in &call.arguments {
                    if let Some(e) = arg.as_expression() {
                        self.eval_and_rewrite_expr(e, state, false);
                    } else if let oxc_ast::ast::Argument::SpreadElement(sp) = arg {
                        self.eval_and_rewrite_expr(&sp.argument, state, false);
                    }
                }
                // Recognize pure non-nullish standard builtins when unshadowed.
                if !call.optional {
                    match unwrap_parens(&call.callee) {
                        Expression::Identifier(id) => match id.name.as_str() {
                            "Number" if self.global_unshadowed("Number", state) => {
                                return DenseVal::TypeOf("number");
                            }
                            "String" if self.global_unshadowed("String", state) => {
                                return DenseVal::TypeOf("string");
                            }
                            "Boolean" if self.global_unshadowed("Boolean", state) => {
                                return DenseVal::TypeOf("boolean");
                            }
                            _ => {}
                        },
                        Expression::StaticMemberExpression(me) if !me.optional => {
                            if let Expression::Identifier(obj) = unwrap_parens(&me.object) {
                                match (obj.name.as_str(), me.property.name.as_str()) {
                                    ("Math", _) if self.global_unshadowed("Math", state) => {
                                        return DenseVal::TypeOf("number");
                                    }
                                    ("Array", "isArray")
                                        if self.global_unshadowed("Array", state) =>
                                    {
                                        return DenseVal::TypeOf("boolean");
                                    }
                                    ("Object", "keys" | "values" | "entries")
                                        if self.global_unshadowed("Object", state) =>
                                    {
                                        return DenseVal::Array;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                DenseVal::Top
            }
            Expression::NewExpression(ne) => {
                self.eval_and_rewrite_expr(&ne.callee, state, false);
                for arg in &ne.arguments {
                    if let Some(e) = arg.as_expression() {
                        self.eval_and_rewrite_expr(e, state, false);
                    } else if let oxc_ast::ast::Argument::SpreadElement(sp) = arg {
                        self.eval_and_rewrite_expr(&sp.argument, state, false);
                    }
                }
                DenseVal::Top
            }
            Expression::StaticMemberExpression(me) => {
                self.eval_and_rewrite_expr(&me.object, state, false);
                DenseVal::Top
            }
            Expression::ComputedMemberExpression(me) => {
                self.eval_and_rewrite_expr(&me.object, state, false);
                self.eval_and_rewrite_expr(&me.expression, state, false);
                DenseVal::Top
            }
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    match el {
                        oxc_ast::ast::ArrayExpressionElement::SpreadElement(sp) => {
                            self.eval_and_rewrite_expr(&sp.argument, state, false);
                        }
                        oxc_ast::ast::ArrayExpressionElement::Elision(_) => {}
                        _ => {
                            if let Some(e) = el.as_expression() {
                                self.eval_and_rewrite_expr(e, state, false);
                            }
                        }
                    }
                }
                DenseVal::Array
            }
            Expression::ObjectExpression(obj) => {
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            if !matches!(
                                &p.key,
                                oxc_ast::ast::PropertyKey::StaticIdentifier(_)
                                    | oxc_ast::ast::PropertyKey::StaticStringLiteral(_)
                                    | oxc_ast::ast::PropertyKey::StaticNumericLiteral(_)
                                    | oxc_ast::ast::PropertyKey::PrivateIdentifier(_)
                            ) && let Some(ke) = p.key.as_expression()
                            {
                                self.eval_and_rewrite_expr(ke, state, false);
                            }
                            self.eval_and_rewrite_expr(&p.value, state, p.shorthand);
                        }
                        ObjectPropertyKind::MethodProperty(m) => {
                            if !matches!(
                                &m.key,
                                oxc_ast::ast::PropertyKey::StaticIdentifier(_)
                                    | oxc_ast::ast::PropertyKey::StaticStringLiteral(_)
                                    | oxc_ast::ast::PropertyKey::StaticNumericLiteral(_)
                                    | oxc_ast::ast::PropertyKey::PrivateIdentifier(_)
                            ) && let Some(ke) = m.key.as_expression()
                            {
                                self.eval_and_rewrite_expr(ke, state, false);
                            }
                        }
                        ObjectPropertyKind::SpreadProperty(sp) => {
                            self.eval_and_rewrite_expr(&sp.argument, state, false);
                        }
                    }
                }
                DenseVal::NonNullObj
            }
            Expression::TemplateLiteral(tpl) => {
                for e in &tpl.expressions {
                    self.eval_and_rewrite_expr(e, state, false);
                }
                DenseVal::TypeOf("string")
            }
            Expression::AwaitExpression(aw) => {
                self.eval_and_rewrite_expr(&aw.argument, state, false);
                DenseVal::Top
            }
            Expression::ChainExpression(ch) => {
                let mut written = FxHashSet::default();
                collect_written_vars_in_expr(expr, &mut written);
                state.widen_names(&written);
                let _ = ch;
                DenseVal::Top
            }
            Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_) => {
                DenseVal::TypeOf("function")
            }
            _ => {
                let mut written = FxHashSet::default();
                collect_written_vars_in_expr(expr, &mut written);
                state.widen_names(&written);
                DenseVal::Top
            }
        }
    }

    fn eval_unary(&mut self, u: &UnaryExpression<'a>, state: &mut RegionState) -> DenseVal {
        if matches!(u.operator, UnaryOperator::Delete) {
            return DenseVal::TypeOf("boolean");
        }
        if matches!(u.operator, UnaryOperator::Void) {
            self.eval_and_rewrite_expr(&u.argument, state, false);
            return DenseVal::Const(SccpPrim::Undef);
        }
        if matches!(u.operator, UnaryOperator::Typeof) {
            if let Expression::Identifier(id) = unwrap_parens(&u.argument)
                && let Some(val) = state.env.get(id.name.as_str())
                && let Some(ty) = val.known_typeof()
            {
                self.emit_edit(u.span.start, u.span.end, emit_js_string(ty));
                return DenseVal::Const(SccpPrim::Str(ty.to_string()));
            }
            let arg_val = self.eval_and_rewrite_expr(&u.argument, state, false);
            if let Some(ty) = arg_val.known_typeof()
                && is_pure_local_expr(&u.argument, &state.env)
            {
                self.emit_edit(u.span.start, u.span.end, emit_js_string(ty));
                return DenseVal::Const(SccpPrim::Str(ty.to_string()));
            }
            return DenseVal::TypeOf("string");
        }

        let arg_val = self.eval_and_rewrite_expr(&u.argument, state, false);
        match u.operator {
            UnaryOperator::LogicalNot => {
                if let Some(t) = arg_val.known_truthy() {
                    let res = !t;
                    // Skip turning minified `!0`/`!1` back into `true`/`false` (+2/+3 bytes)!
                    let already_minified_bool = matches!(
                        unwrap_parens(&u.argument),
                        Expression::NumericLiteral(n) if n.value == 0.0 || n.value == 1.0
                    );
                    if !already_minified_bool && is_pure_local_expr(&u.argument, &state.env) {
                        self.emit_edit(
                            u.span.start,
                            u.span.end,
                            if res { "true" } else { "false" }.to_string(),
                        );
                    }
                    return DenseVal::Const(SccpPrim::Bool(res));
                }
                DenseVal::TypeOf("boolean")
            }
            UnaryOperator::UnaryNegation => {
                if let DenseVal::Const(SccpPrim::Num(n)) = arg_val {
                    return DenseVal::Const(SccpPrim::Num(-n));
                }
                DenseVal::Top
            }
            UnaryOperator::UnaryPlus => {
                if let DenseVal::Const(SccpPrim::Num(n)) = arg_val {
                    return DenseVal::Const(SccpPrim::Num(n));
                }
                DenseVal::TypeOf("number")
            }
            UnaryOperator::BitwiseNot => {
                if let DenseVal::Const(SccpPrim::Num(n)) = arg_val
                    && n.is_finite()
                {
                    let i = !(n as i64 as i32);
                    return DenseVal::Const(SccpPrim::Num(f64::from(i)));
                }
                DenseVal::TypeOf("number")
            }
            _ => DenseVal::Top,
        }
    }

    fn eval_binary(&mut self, bin: &BinaryExpression<'a>, state: &mut RegionState) -> DenseVal {
        let lv = self.eval_and_rewrite_expr(&bin.left, state, false);
        let rv = self.eval_and_rewrite_expr(&bin.right, state, false);
        let pure_pair =
            is_pure_local_expr(&bin.left, &state.env) && is_pure_local_expr(&bin.right, &state.env);

        match bin.operator {
            BinaryOperator::StrictEquality | BinaryOperator::StrictInequality => {
                let is_eq = matches!(bin.operator, BinaryOperator::StrictEquality);
                // Erlang `bs_match`-style string prefix cursor fusion on proven strings:
                //   `s.slice(0, K) === "lit"` / `s.substring(0, K) === "lit"` (K == lit.utf16_len) -> `s.startsWith("lit")`
                //   `s.indexOf("lit") === 0` -> `s.startsWith("lit")`
                if let Some(rewritten) =
                    try_rewrite_str_prefix_check(&bin.left, &bin.right, is_eq, &state.env, self.source)
                        .or_else(|| {
                            try_rewrite_str_prefix_check(
                                &bin.right,
                                &bin.left,
                                is_eq,
                                &state.env,
                                self.source,
                            )
                        })
                {
                    self.emit_edit(bin.span.start, bin.span.end, rewritten);
                    return DenseVal::TypeOf("boolean");
                }
                let result = match (&lv, &rv) {
                    (DenseVal::Const(a), DenseVal::Const(b)) => Some(a.strict_eq(b)),
                    // Proven non-null cannot strictly equal `null` or `undefined`!
                    (a, DenseVal::Const(SccpPrim::Null | SccpPrim::Undef))
                    | (DenseVal::Const(SccpPrim::Null | SccpPrim::Undef), a)
                        if a.is_non_null() =>
                    {
                        Some(false)
                    }
                    // Disjoint proven `typeof` guarantees `a === b` is `false`!
                    (a, b) => match (a.known_typeof(), b.known_typeof()) {
                        (Some(ta), Some(tb)) if ta != tb => Some(false),
                        _ => None,
                    },
                };
                if let Some(eq) = result {
                    let out = if is_eq { eq } else { !eq };
                    if pure_pair {
                        self.emit_edit(
                            bin.span.start,
                            bin.span.end,
                            if out { "true" } else { "false" }.to_string(),
                        );
                    }
                    return DenseVal::Const(SccpPrim::Bool(out));
                }
                DenseVal::TypeOf("boolean")
            }
            BinaryOperator::Equality | BinaryOperator::Inequality => {
                let is_eq = matches!(bin.operator, BinaryOperator::Equality);
                let non_null_vs_nullish = matches!(
                    (&lv, &rv),
                    (a, DenseVal::Const(SccpPrim::Null | SccpPrim::Undef))
                    | (DenseVal::Const(SccpPrim::Null | SccpPrim::Undef), a)
                        if a.is_non_null()
                );
                if non_null_vs_nullish {
                    let out = !is_eq;
                    if pure_pair {
                        self.emit_edit(
                            bin.span.start,
                            bin.span.end,
                            if out { "true" } else { "false" }.to_string(),
                        );
                    }
                    return DenseVal::Const(SccpPrim::Bool(out));
                }
                DenseVal::TypeOf("boolean")
            }
            BinaryOperator::Addition => match (&lv, &rv) {
                (DenseVal::Const(SccpPrim::Num(a)), DenseVal::Const(SccpPrim::Num(b))) => {
                    let res = SccpPrim::Num(a + b);
                    if pure_pair
                        && let Some(lit) = res.to_js_literal()
                    {
                        self.emit_edit(bin.span.start, bin.span.end, lit);
                    }
                    DenseVal::Const(res)
                }
                (DenseVal::Const(SccpPrim::Str(a)), DenseVal::Const(SccpPrim::Str(b))) => {
                    if a.len() + b.len() <= 16 {
                        let res = SccpPrim::Str(format!("{a}{b}"));
                        if pure_pair
                            && let Some(lit) = res.to_js_literal()
                        {
                            self.emit_edit(bin.span.start, bin.span.end, lit);
                        }
                        DenseVal::Const(res)
                    } else {
                        DenseVal::TypeOf("string")
                    }
                }
                (a, b)
                    if a.known_typeof() == Some("string")
                        || b.known_typeof() == Some("string") =>
                {
                    DenseVal::TypeOf("string")
                }
                // ECMA-262 §13.15.3: `+` returns String, Number, or BigInt (or throws) — never null/undefined.
                _ => DenseVal::NonNull,
            },
            BinaryOperator::Subtraction => match (&lv, &rv) {
                (DenseVal::Const(SccpPrim::Num(a)), DenseVal::Const(SccpPrim::Num(b))) => {
                    let res = SccpPrim::Num(a - b);
                    if pure_pair
                        && let Some(lit) = res.to_js_literal()
                    {
                        self.emit_edit(bin.span.start, bin.span.end, lit);
                    }
                    DenseVal::Const(res)
                }
                _ => DenseVal::NonNull,
            },
            BinaryOperator::Multiplication => match (&lv, &rv) {
                (DenseVal::Const(SccpPrim::Num(a)), DenseVal::Const(SccpPrim::Num(b))) => {
                    let res = SccpPrim::Num(a * b);
                    if pure_pair
                        && let Some(lit) = res.to_js_literal()
                    {
                        self.emit_edit(bin.span.start, bin.span.end, lit);
                    }
                    DenseVal::Const(res)
                }
                _ => DenseVal::NonNull,
            },
            BinaryOperator::Division => match (&lv, &rv) {
                (DenseVal::Const(SccpPrim::Num(a)), DenseVal::Const(SccpPrim::Num(b))) => {
                    let res = SccpPrim::Num(a / b);
                    if pure_pair
                        && let Some(lit) = res.to_js_literal()
                    {
                        self.emit_edit(bin.span.start, bin.span.end, lit);
                    }
                    DenseVal::Const(res)
                }
                _ => DenseVal::NonNull,
            },
            BinaryOperator::Remainder
            | BinaryOperator::Exponential
            | BinaryOperator::BitwiseOR
            | BinaryOperator::BitwiseAnd
            | BinaryOperator::BitwiseXOR
            | BinaryOperator::ShiftLeft
            | BinaryOperator::ShiftRight
            | BinaryOperator::ShiftRightZeroFill => DenseVal::NonNull,
            BinaryOperator::LessThan
            | BinaryOperator::LessEqualThan
            | BinaryOperator::GreaterThan
            | BinaryOperator::GreaterEqualThan
            | BinaryOperator::In
            | BinaryOperator::Instanceof => DenseVal::TypeOf("boolean"),
        }
    }

    fn eval_logical(&mut self, log: &LogicalExpression<'a>, state: &mut RegionState) -> DenseVal {
        let lv = self.eval_and_rewrite_expr(&log.left, state, false);
        match log.operator {
            LogicalOperator::And => {
                if let Some(false) = lv.known_truthy() {
                    if is_pure_local_expr(&log.left, &state.env)
                        && let DenseVal::Const(ref p) = lv
                        && let Some(lit) = p.to_js_literal()
                    {
                        self.emit_edit(log.span.start, log.span.end, lit);
                    }
                    return lv;
                }
                if let Some(true) = lv.known_truthy() {
                    let rv = self.eval_and_rewrite_expr(&log.right, state, false);
                    if is_pure_local_expr(&log.left, &state.env) {
                        let rsrc = &self.source
                            [log.right.span().start as usize..log.right.span().end as usize];
                        self.emit_edit(log.span.start, log.span.end, format!("({rsrc})"));
                    }
                    return rv;
                }
                let mut rhs_state = state.clone();
                self.refine_from_guard(&log.left, true, &mut rhs_state);
                let rv = self.eval_and_rewrite_expr(&log.right, &mut rhs_state, false);
                *state = state.join(&rhs_state);
                lv.join(&rv)
            }
            LogicalOperator::Or => {
                if let Some(true) = lv.known_truthy() {
                    if is_pure_local_expr(&log.left, &state.env)
                        && let DenseVal::Const(ref p) = lv
                        && let Some(lit) = p.to_js_literal()
                    {
                        self.emit_edit(log.span.start, log.span.end, lit);
                    }
                    return lv;
                }
                if let Some(false) = lv.known_truthy() {
                    let rv = self.eval_and_rewrite_expr(&log.right, state, false);
                    if is_pure_local_expr(&log.left, &state.env) {
                        let rsrc = &self.source
                            [log.right.span().start as usize..log.right.span().end as usize];
                        self.emit_edit(log.span.start, log.span.end, format!("({rsrc})"));
                    }
                    return rv;
                }
                let mut rhs_state = state.clone();
                self.refine_from_guard(&log.left, false, &mut rhs_state);
                let rv = self.eval_and_rewrite_expr(&log.right, &mut rhs_state, false);
                *state = state.join(&rhs_state);
                lv.join(&rv)
            }
            LogicalOperator::Coalesce => {
                if matches!(lv, DenseVal::Const(SccpPrim::Null | SccpPrim::Undef)) {
                    let rv = self.eval_and_rewrite_expr(&log.right, state, false);
                    if is_pure_local_expr(&log.left, &state.env) {
                        let rsrc = &self.source
                            [log.right.span().start as usize..log.right.span().end as usize];
                        self.emit_edit(log.span.start, log.span.end, format!("({rsrc})"));
                    }
                    return rv;
                }
                if lv.is_non_null() {
                    // Dead RHS! Preserve LHS evaluation (including any side effects / throws),
                    // or fold to literal if Const + pure.
                    if is_pure_local_expr(&log.left, &state.env)
                        && let DenseVal::Const(ref p) = lv
                        && let Some(lit) = p.to_js_literal()
                    {
                        self.emit_edit(log.span.start, log.span.end, lit);
                    } else {
                        let lsrc = &self.source
                            [log.left.span().start as usize..log.left.span().end as usize];
                        self.emit_edit(log.span.start, log.span.end, format!("({lsrc})"));
                    }
                    return lv;
                }
                let mut rhs_state = state.clone();
                let rv = self.eval_and_rewrite_expr(&log.right, &mut rhs_state, false);
                *state = state.join(&rhs_state);
                // When `rv.is_non_null()`, `lhs ?? rhs` can NEVER evaluate to null or undefined!
                if rv.is_non_null() {
                    let non_null_lv = match lv {
                        DenseVal::Top | DenseVal::TypeOf("object") => DenseVal::NonNull,
                        DenseVal::Const(SccpPrim::Null | SccpPrim::Undef)
                        | DenseVal::TypeOf("undefined") => return rv,
                        other => other,
                    };
                    non_null_lv.join(&rv)
                } else {
                    lv.join(&rv)
                }
            }
        }
    }

    fn eval_assignment(
        &mut self,
        assign: &AssignmentExpression<'a>,
        state: &mut RegionState,
    ) -> DenseVal {
        let rhs_val = self.eval_and_rewrite_expr(&assign.right, state, false);
        match &assign.left {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                let name = id.name.as_str();
                if let Some(slot) = state.env.get_mut(name) {
                    match assign.operator {
                        AssignmentOperator::Assign => {
                            *slot = rhs_val.clone();
                            return rhs_val;
                        }
                        AssignmentOperator::Addition => {
                            let next = match (&*slot, &rhs_val) {
                                (
                                    DenseVal::Const(SccpPrim::Num(a)),
                                    DenseVal::Const(SccpPrim::Num(b)),
                                ) => DenseVal::Const(SccpPrim::Num(a + b)),
                                _ => DenseVal::Top,
                            };
                            *slot = next.clone();
                            return next;
                        }
                        AssignmentOperator::Subtraction => {
                            let next = match (&*slot, &rhs_val) {
                                (
                                    DenseVal::Const(SccpPrim::Num(a)),
                                    DenseVal::Const(SccpPrim::Num(b)),
                                ) => DenseVal::Const(SccpPrim::Num(a - b)),
                                _ => DenseVal::Top,
                            };
                            *slot = next.clone();
                            return next;
                        }
                        _ => {
                            *slot = DenseVal::Top;
                        }
                    }
                }
                DenseVal::Top
            }
            _ => {
                let mut written = FxHashSet::default();
                collect_written_vars_in_target(&assign.left, &mut written);
                collect_written_vars_in_expr(&assign.right, &mut written);
                if let AssignmentTarget::ComputedMemberExpression(me) = &assign.left {
                    self.eval_and_rewrite_expr(&me.object, state, false);
                    self.eval_and_rewrite_expr(&me.expression, state, false);
                } else if let AssignmentTarget::StaticMemberExpression(me) = &assign.left {
                    self.eval_and_rewrite_expr(&me.object, state, false);
                }
                state.widen_names(&written);
                DenseVal::Top
            }
        }
    }
}

fn try_rewrite_str_prefix_check(
    call_side: &Expression<'_>,
    lit_side: &Expression<'_>,
    is_eq: bool,
    env: &FxHashMap<String, DenseVal>,
    source: &str,
) -> Option<String> {
    let Expression::CallExpression(call) = unwrap_parens(call_side) else {
        return None;
    };
    if call.optional {
        return None;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if me.optional {
        return None;
    }
    let Expression::Identifier(recv) = unwrap_parens(&me.object) else {
        return None;
    };
    // Soundness guard: receiver MUST be proven `string` (never an Array or custom object!).
    if env.get(recv.name.as_str()).and_then(DenseVal::known_typeof) != Some("string") {
        return None;
    }
    let method = me.property.name.as_str();
    let recv_name = recv.name.as_str();
    match method {
        "charAt" if call.arguments.len() == 1 => {
            let a0 = call.arguments[0].as_expression()?;
            let Expression::NumericLiteral(idx_n) = unwrap_parens(a0) else {
                return None;
            };
            if idx_n.value.fract() != 0.0 || idx_n.value < 0.0 {
                return None;
            }
            let Expression::StringLiteral(lit) = unwrap_parens(lit_side) else {
                return None;
            };
            let lit_val = lit.value.as_str()?;
            let mut utf16 = lit_val.encode_utf16();
            let cu = match (utf16.next(), utf16.next()) {
                (Some(cu), None) => cu,
                _ => return None,
            };
            let op = if is_eq { "===" } else { "!==" };
            Some(format!("{recv_name}.charCodeAt({}){op}{cu}", idx_n.value as usize))
        }
        "slice" | "substring" if call.arguments.len() == 2 => {
            let a0 = call.arguments[0].as_expression()?;
            let a1 = call.arguments[1].as_expression()?;
            let Expression::NumericLiteral(start_n) = unwrap_parens(a0) else {
                return None;
            };
            let Expression::NumericLiteral(end_n) = unwrap_parens(a1) else {
                return None;
            };
            if start_n.value != 0.0 || end_n.value.fract() != 0.0 || end_n.value < 0.0 {
                return None;
            }
            let Expression::StringLiteral(lit) = unwrap_parens(lit_side) else {
                return None;
            };
            let lit_val = lit.value.as_str()?;
            if lit_val.encode_utf16().count() != end_n.value as usize {
                return None;
            }
            if end_n.value == 1.0
                && let Some(cu) = lit_val.encode_utf16().next()
            {
                let op = if is_eq { "===" } else { "!==" };
                return Some(format!("{recv_name}.charCodeAt(0){op}{cu}"));
            }
            let lit_src = &source[lit.span.start as usize..lit.span.end as usize];
            if is_eq {
                Some(format!("{recv_name}.startsWith({lit_src})"))
            } else {
                Some(format!("!{recv_name}.startsWith({lit_src})"))
            }
        }
        "indexOf" if call.arguments.len() == 1 => {
            let Expression::NumericLiteral(n) = unwrap_parens(lit_side) else {
                return None;
            };
            if n.value != 0.0 {
                return None;
            }
            let arg = call.arguments[0].as_expression()?;
            let Expression::StringLiteral(lit) = unwrap_parens(arg) else {
                return None;
            };
            let lit_src = &source[lit.span.start as usize..lit.span.end as usize];
            if is_eq {
                Some(format!("{recv_name}.startsWith({lit_src})"))
            } else {
                Some(format!("!{recv_name}.startsWith({lit_src})"))
            }
        }
        _ => None,
    }
}

fn eval_static_prim(expr: &Expression<'_>) -> Option<SccpPrim> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s
            .value
            .as_str()
            .map(|v| SccpPrim::Str(v.to_string())),
        Expression::NumericLiteral(n) => Some(SccpPrim::Num(n.value)),
        Expression::BooleanLiteral(b) => Some(SccpPrim::Bool(b.value)),
        Expression::NullLiteral(_) => Some(SccpPrim::Null),
        Expression::UnaryExpression(u) if matches!(u.operator, UnaryOperator::Void) => {
            if matches!(
                unwrap_parens(&u.argument),
                Expression::NumericLiteral(_)
                    | Expression::StringLiteral(_)
                    | Expression::BooleanLiteral(_)
                    | Expression::NullLiteral(_)
            ) {
                Some(SccpPrim::Undef)
            } else {
                None
            }
        }
        Expression::UnaryExpression(u) if matches!(u.operator, UnaryOperator::UnaryNegation) => {
            if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) {
                Some(SccpPrim::Num(-n.value))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn expr_has_guard_op(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::ConditionalExpression(_) | Expression::LogicalExpression(_) => true,
        Expression::BinaryExpression(b) => matches!(
            b.operator,
            BinaryOperator::StrictEquality
                | BinaryOperator::StrictInequality
                | BinaryOperator::Equality
                | BinaryOperator::Inequality
        ),
        _ => false,
    }
}

fn fn_may_benefit_from_sccp(stmts: &[Statement<'_>]) -> bool {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd)
                if matches!(vd.kind, VariableDeclarationKind::Let) =>
            {
                return true;
            }
            Statement::VariableDeclaration(vd) => {
                if vd
                    .declarations
                    .iter()
                    .any(|d| d.init.as_ref().is_some_and(expr_has_guard_op))
                {
                    return true;
                }
            }
            Statement::IfStatement(_)
            | Statement::SwitchStatement(_)
            | Statement::TryStatement(_)
            | Statement::BlockStatement(_) => return true,
            Statement::ReturnStatement(r) => {
                if let Some(arg) = &r.argument
                    && expr_has_guard_op(arg)
                {
                    return true;
                }
            }
            Statement::ExpressionStatement(e) if expr_has_guard_op(&e.expression) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Strictly pure, exception-free, side-effect-free expression test for ALL JS values
/// (including Proxies, Symbols, BigInts, and undeclared globals).
fn is_pure_local_expr(expr: &Expression<'_>, env: &FxHashMap<String, DenseVal>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        Expression::Identifier(id) => env.contains_key(id.name.as_str()),
        Expression::UnaryExpression(u) => match u.operator {
            // `typeof x` never throws even on undeclared identifiers!
            UnaryOperator::Typeof => {
                matches!(unwrap_parens(&u.argument), Expression::Identifier(_))
                    || is_pure_local_expr(&u.argument, env)
            }
            UnaryOperator::LogicalNot | UnaryOperator::Void => {
                is_pure_local_expr(&u.argument, env)
            }
            _ => false,
        },
        Expression::BinaryExpression(b) => {
            matches!(
                b.operator,
                BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
            ) && is_pure_local_expr(&b.left, env)
                && is_pure_local_expr(&b.right, env)
        }
        Expression::LogicalExpression(l) => {
            is_pure_local_expr(&l.left, env) && is_pure_local_expr(&l.right, env)
        }
        Expression::ConditionalExpression(c) => {
            is_pure_local_expr(&c.test, env)
                && is_pure_local_expr(&c.consequent, env)
                && is_pure_local_expr(&c.alternate, env)
        }
        _ => false,
    }
}
