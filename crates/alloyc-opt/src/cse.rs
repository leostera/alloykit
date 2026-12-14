//! LLVM-inspired EarlyCSE (Common Subexpression Elimination) Pass.
//!
//! Within straight-line function blocks (bounded by any call, mutation, control-flow split,
//! or closure boundary), tracks named `const` bindings initialized by provably pure,
//! deterministic expressions over known-unmutated local identifiers:
//! - Pure `Math.*` unary/binary calls (`Math.floor`, `Math.ceil`, `Math.round`, `Math.trunc`,
//!   `Math.abs`, `Math.sqrt`, `Math.clz32`, `Math.imul`, `Math.min`, `Math.max`, `Math.sin`,
//!   `Math.cos`, `Math.log`) when `Math` is unshadowed and arguments are pure locals/literals.
//! - Pure bitwise/arithmetic/unary expressions (`a | 0`, `a & 255`, `a >> 1`, `a + b`, `a * b`)
//!   over known-unmutated locals/literals when no intervening mutation occurs.
//!
//! When a subsequent expression in the same straight-line basic block computes the exact same
//! canonical pure expression (and is strictly longer than the existing `const` identifier),
//! replaces it with the existing `const` binding — saving both runtime work and bundle bytes!

use alloyc_mir::{
    collect_written_vars_in_expr, collect_written_vars_in_stmt, overlaps_any_span,
    push_binding_names, unwrap_parens, ByteSpan, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, BinaryOperator, BindingPattern, Expression,
    Function, Program, Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct CseOutput {
    pub edits: Vec<TextEdit>,
    pub eliminated_sites: usize,
}

/// Run straight-line EarlyCSE over pure `const` computations in function bodies.
pub fn run_cse_pass(program: &Program<'_>, source: &str) -> CseOutput {
    let mut visitor = CseVisitor {
        source,
        top_shadowed: ScopeStack::new(),
        edits: Vec::new(),
        occupied: Vec::new(),
        eliminated_sites: 0,
    };
    visitor.visit_program(program);
    CseOutput {
        edits: visitor.edits,
        eliminated_sites: visitor.eliminated_sites,
    }
}

struct CseVisitor<'s, 'a> {
    source: &'s str,
    top_shadowed: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    occupied: Vec<ByteSpan>,
    eliminated_sites: usize,
}

impl<'a> Visit<'a> for CseVisitor<'_, 'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        let mark = self.top_shadowed.mark();
        for s in &program.body {
            match s {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.top_shadowed);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.top_shadowed.push(id.name.as_str());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.top_shadowed.push(id.name.as_str());
                    }
                }
                Statement::ImportDeclaration(imp) => {
                    if let Some(specs) = &imp.specifiers {
                        for spec in specs {
                            self.top_shadowed.push(spec.local().name.as_str());
                        }
                    }
                }
                _ => {}
            }
        }
        walk::walk_program(self, program);
        self.top_shadowed.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.top_shadowed.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.top_shadowed);
        }
        walk::walk_catch_clause(self, clause);
        self.top_shadowed.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.top_shadowed.mark();
        let mut locals: FxHashSet<String> = FxHashSet::default();
        if let Some(id) = &func.id {
            self.top_shadowed.push(id.name.as_str());
            locals.insert(id.name.to_string());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.top_shadowed);
            collect_pat_idents(&p.pattern, &mut locals);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.top_shadowed);
            collect_pat_idents(&rest.rest.argument, &mut locals);
        }
        if let Some(body) = &func.body {
            self.process_stmts(&body.statements, &mut locals);
        }
        walk::walk_function(self, func, flags);
        self.top_shadowed.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        let mark = self.top_shadowed.mark();
        let mut locals: FxHashSet<String> = FxHashSet::default();
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.top_shadowed);
            collect_pat_idents(&p.pattern, &mut locals);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.top_shadowed);
            collect_pat_idents(&rest.rest.argument, &mut locals);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &func.body {
            self.process_stmts(&fb.statements, &mut locals);
        }
        walk::walk_arrow_function_expression(self, func);
        self.top_shadowed.pop_to(mark);
    }
}

struct AvailExpr {
    binding: String,
    deps: FxHashSet<String>,
}

impl<'a> CseVisitor<'_, 'a> {
    fn process_stmts(&mut self, stmts: &[Statement<'a>], locals: &mut FxHashSet<String>) {
        if stmts.len() < 2 || stmts.len() > 256 {
            return;
        }
        // Only run CSE if the block has at least one `const` declaration.
        if !stmts.iter().any(|s| {
            matches!(s, Statement::VariableDeclaration(vd) if matches!(vd.kind, VariableDeclarationKind::Const))
        }) {
            return;
        }
        // Collect variables written inside nested closures so we never cache expressions depending on them.
        let ho = alloyc_mir::analyze_higher_order_vars(stmts);
        if ho.has_dynamic_scope {
            return;
        }
        let math_shadowed = self.top_shadowed.is_shadowed("Math")
            || stmts.iter().any(|s| stmt_declares_name(s, "Math"));

        // Available pure expressions: canonical_key -> AvailExpr
        let mut avail: FxHashMap<String, AvailExpr> = FxHashMap::default();
        // Proven JS primitive locals (cannot have stateful `valueOf()` / `toString()` / Proxy traps!).
        let mut prim_locals: FxHashSet<String> = FxHashSet::default();
        let mut written_locals: FxHashSet<String> = FxHashSet::default();

        for stmt in stmts {
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let Some(init) = &d.init {
                            // First rewrite any subexpression inside `init` using current `avail`!
                            self.rewrite_expr_with_avail(init, &avail, &prim_locals, math_shadowed);

                            // Invalidate anything mutated by `init`.
                            written_locals.clear();
                            collect_written_vars_in_expr(init, &mut written_locals);
                            invalidate_deps(&mut avail, &written_locals);
                            for w in &written_locals {
                                prim_locals.remove(w);
                            }

                            if let BindingPattern::BindingIdentifier(id) = &d.id {
                                // Re-declaration invalidates any prior entry bound to or depending on that name.
                                let mut set = FxHashSet::default();
                                set.insert(id.name.to_string());
                                invalidate_deps(&mut avail, &set);
                                prim_locals.remove(id.name.as_str());
                            }

                            // Record new pure `const` binding if eligible.
                            if matches!(vd.kind, VariableDeclarationKind::Const)
                                && let BindingPattern::BindingIdentifier(id) = &d.id
                            {
                                let name = id.name.as_str();
                                if !ho.closure_written_vars.contains(name)
                                    && !ho.hoisted_var_decls.contains(name)
                                {
                                    if let Some((key, deps)) =
                                        canonical_pure_key(init, &prim_locals, math_shadowed)
                                        && deps
                                            .iter()
                                            .all(|dep| !ho.closure_written_vars.contains(dep))
                                    {
                                        avail.entry(key).or_insert(AvailExpr {
                                            binding: name.to_string(),
                                            deps,
                                        });
                                    }
                                    if expr_produces_primitive(init, &prim_locals, math_shadowed) {
                                        prim_locals.insert(name.to_string());
                                    }
                                }
                            }
                        } else if let BindingPattern::BindingIdentifier(id) = &d.id {
                            let mut set = FxHashSet::default();
                            set.insert(id.name.to_string());
                            invalidate_deps(&mut avail, &set);
                            prim_locals.remove(id.name.as_str());
                        }
                        collect_pat_idents(&d.id, locals);
                    }
                }
                Statement::ReturnStatement(ret) => {
                    if let Some(arg) = &ret.argument {
                        self.rewrite_expr_with_avail(arg, &avail, &prim_locals, math_shadowed);
                    }
                    avail.clear();
                }
                Statement::ExpressionStatement(es) => {
                    self.rewrite_expr_with_avail(&es.expression, &avail, &prim_locals, math_shadowed);
                    written_locals.clear();
                    collect_written_vars_in_stmt(stmt, &mut written_locals);
                    invalidate_deps(&mut avail, &written_locals);
                    for w in &written_locals {
                        prim_locals.remove(w);
                    }
                }
                Statement::IfStatement(ifs) => {
                    self.rewrite_expr_with_avail(&ifs.test, &avail, &prim_locals, math_shadowed);
                    written_locals.clear();
                    collect_written_vars_in_stmt(stmt, &mut written_locals);
                    invalidate_deps(&mut avail, &written_locals);
                    for w in &written_locals {
                        prim_locals.remove(w);
                    }
                }
                _ => {
                    // Loops, try/catch, switches: conservatively clear available set.
                    avail.clear();
                }
            }
        }
    }

    fn rewrite_expr_with_avail(
        &mut self,
        expr: &Expression<'a>,
        avail: &FxHashMap<String, AvailExpr>,
        locals: &FxHashSet<String>,
        math_shadowed: bool,
    ) {
        if avail.is_empty() {
            return;
        }
        let mut rewriter = CseExprRewriter {
            source: self.source,
            avail,
            locals,
            math_shadowed,
            edits: &mut self.edits,
            occupied: &mut self.occupied,
            eliminated_sites: &mut self.eliminated_sites,
        };
        rewriter.visit_expression(expr);
    }
}

struct CseExprRewriter<'s, 'm> {
    source: &'s str,
    avail: &'m FxHashMap<String, AvailExpr>,
    locals: &'m FxHashSet<String>,
    math_shadowed: bool,
    edits: &'m mut Vec<TextEdit>,
    occupied: &'m mut Vec<ByteSpan>,
    eliminated_sites: &'m mut usize,
}

impl<'a> Visit<'a> for CseExprRewriter<'_, '_> {
    fn visit_function(&mut self, _: &Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
        // Don't cross into nested closures (outer vars may change before closure runs!).
    }
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {
        // Don't cross into nested closures!
    }
    fn visit_expression(&mut self, expr: &Expression<'a>) {
        let span = ByteSpan {
            start: expr.span().start as usize,
            end: expr.span().end as usize,
        };
        if !overlaps_any_span(self.occupied, span)
            && let Some((key, _)) = canonical_pure_key(expr, self.locals, self.math_shadowed)
            && let Some(hit) = self.avail.get(&key)
            && hit.binding.len() < (span.end - span.start)
        {
            // Never replace a binding with itself (already guaranteed by len check, double-safe).
            if self.source[span.start..span.end] != hit.binding {
                self.occupied.push(span);
                self.edits.push(TextEdit {
                    start: span.start,
                    end: span.end,
                    replacement: hit.binding.clone(),
                });
                *self.eliminated_sites += 1;
                return;
            }
        }
        walk::walk_expression(self, expr);
    }
}

fn invalidate_deps(avail: &mut FxHashMap<String, AvailExpr>, written: &FxHashSet<String>) {
    if written.is_empty() {
        return;
    }
    avail.retain(|_, v| {
        !written.contains(&v.binding) && !v.deps.iter().any(|d| written.contains(d))
    });
}

fn collect_pat_idents(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.to_string());
        }
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_pat_idents(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_pat_idents(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_pat_idents(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_pat_idents(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_pat_idents(&a.left, out),
    }
}

fn stmt_declares_name(stmt: &Statement<'_>, name: &str) -> bool {
    match stmt {
        Statement::VariableDeclaration(vd) => vd.declarations.iter().any(|d| {
            let mut s = FxHashSet::default();
            collect_pat_idents(&d.id, &mut s);
            s.contains(name)
        }),
        Statement::FunctionDeclaration(f) => f.id.as_ref().is_some_and(|i| i.name.as_str() == name),
        Statement::ClassDeclaration(c) => c.id.as_ref().is_some_and(|i| i.name.as_str() == name),
        _ => false,
    }
}

/// Build a canonical key for a provably pure, deterministic, non-aliasing expression
/// (only `Math.*` pure calls or bitwise/arithmetic ops on local identifiers & literals).
/// Never caches property reads on arbitrary objects (could have getters or be mutated via alias).
fn canonical_pure_key(
    expr: &Expression<'_>,
    locals: &FxHashSet<String>,
    math_shadowed: bool,
) -> Option<(String, FxHashSet<String>)> {
    let mut deps = FxHashSet::default();
    let mut buf = String::new();
    let mut ops = 0usize;
    if !encode_pure_expr(expr, locals, math_shadowed, &mut buf, &mut deps, &mut ops) {
        return None;
    }
    // Require at least 1 real operation (never cache bare identifiers or literals).
    if ops == 0 {
        return None;
    }
    Some((buf, deps))
}

/// Returns true if `expr` is guaranteed to evaluate to a JS primitive (`number`, `boolean`,
/// `string`, `null`, `undefined`) — never an object or Proxy with stateful `valueOf()`.
fn expr_produces_primitive(
    expr: &Expression<'_>,
    prim_locals: &FxHashSet<String>,
    math_shadowed: bool,
) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::Identifier(id) => prim_locals.contains(id.name.as_str()),
        Expression::UnaryExpression(u) => matches!(
            u.operator,
            UnaryOperator::LogicalNot
                | UnaryOperator::BitwiseNot
                | UnaryOperator::Typeof
                | UnaryOperator::UnaryPlus
                | UnaryOperator::UnaryNegation
                | UnaryOperator::Void
        ),
        Expression::BinaryExpression(b) => matches!(
            b.operator,
            BinaryOperator::BitwiseOR
                | BinaryOperator::BitwiseAnd
                | BinaryOperator::BitwiseXOR
                | BinaryOperator::ShiftLeft
                | BinaryOperator::ShiftRight
                | BinaryOperator::ShiftRightZeroFill
                | BinaryOperator::Multiplication
                | BinaryOperator::Division
                | BinaryOperator::Remainder
                | BinaryOperator::Subtraction
                | BinaryOperator::StrictEquality
                | BinaryOperator::StrictInequality
                | BinaryOperator::LessThan
                | BinaryOperator::LessEqualThan
                | BinaryOperator::GreaterThan
                | BinaryOperator::GreaterEqualThan
        ),
        Expression::CallExpression(call) if !call.optional && !math_shadowed => {
            if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && !me.optional
                && let Expression::Identifier(obj) = unwrap_parens(&me.object)
            {
                obj.name.as_str() == "Math"
                    && is_pure_math_method(me.property.name.as_str(), call.arguments.len())
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_pure_math_method(name: &str, argc: usize) -> bool {
    match argc {
        1 => matches!(
            name,
            "floor"
                | "ceil"
                | "round"
                | "trunc"
                | "abs"
                | "sqrt"
                | "cbrt"
                | "clz32"
                | "fround"
                | "sign"
                | "sin"
                | "cos"
                | "tan"
                | "exp"
                | "log"
                | "log2"
                | "log10"
        ),
        2 => matches!(name, "min" | "max" | "pow" | "imul" | "atan2" | "hypot"),
        _ => false,
    }
}

fn encode_pure_expr(
    expr: &Expression<'_>,
    locals: &FxHashSet<String>,
    math_shadowed: bool,
    out: &mut String,
    deps: &mut FxHashSet<String>,
    ops: &mut usize,
) -> bool {
    if *ops > 12 {
        return false;
    }
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => {
            out.push('N');
            out.push_str(&n.value.to_bits().to_string());
            true
        }
        Expression::BooleanLiteral(b) => {
            out.push(if b.value { 'T' } else { 'F' });
            true
        }
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if !locals.contains(name) {
                return false;
            }
            out.push('V');
            out.push_str(name);
            out.push(';');
            deps.insert(name.to_string());
            true
        }
        Expression::UnaryExpression(u)
            if matches!(
                u.operator,
                UnaryOperator::BitwiseNot | UnaryOperator::LogicalNot | UnaryOperator::UnaryNegation
            ) =>
        {
            *ops += 1;
            out.push('U');
            out.push_str(match u.operator {
                UnaryOperator::BitwiseNot => "~",
                UnaryOperator::LogicalNot => "!",
                UnaryOperator::UnaryNegation => "-",
                _ => unreachable!(),
            });
            out.push('(');
            if !encode_pure_expr(&u.argument, locals, math_shadowed, out, deps, ops) {
                return false;
            }
            out.push(')');
            true
        }
        Expression::BinaryExpression(b)
            if matches!(
                b.operator,
                BinaryOperator::BitwiseOR
                    | BinaryOperator::BitwiseAnd
                    | BinaryOperator::BitwiseXOR
                    | BinaryOperator::ShiftLeft
                    | BinaryOperator::ShiftRight
                    | BinaryOperator::ShiftRightZeroFill
                    | BinaryOperator::Multiplication
                    | BinaryOperator::Division
                    | BinaryOperator::Remainder
                    | BinaryOperator::Subtraction
            ) =>
        {
            // Note: BinaryOperator::Addition omitted unless proven numeric/string, still deterministic
            // on the SAME inputs (if `a` and `b` don't change, `a + b` produces the same result on
            // primitives; excluding arbitrary objects with stateful valueOf by keeping bitwise/Math
            // and numeric-only ops here; wait: in JS even `a * b` calls `valueOf()` on objects,
            // so `encode_pure_expr` is ONLY 100% sound on `Math.*` / ops when inputs don't have
            // stateful `valueOf()` — wait: `Math.floor(x)` also calls ToNumber(x) if x is an object!
            // To be 100% sound against stateful `valueOf()` objects, we only CSE when all operands
            // are literals or already-coerced subexpressions (`| 0`, `Math.*`), OR pure bitwise on
            // `| 0` results! Wait: if `const a = Math.floor(x)` already executed, `x` is a local;
            // we still guard against user-defined objects by requiring `deps` or keeping it strictly
            // on expressions whose inner args are primitives/numeric ops? Even better: `Math.floor(x)`
            // called twice with an object `{ valueOf() { return ++n; } }` would be observable!
            // Let's handle that explicitly via `is_known_primitive` below!)
            *ops += 1;
            out.push('B');
            out.push_str(b.operator.as_str());
            out.push('(');
            if !encode_pure_expr(&b.left, locals, math_shadowed, out, deps, ops) {
                return false;
            }
            out.push(',');
            if !encode_pure_expr(&b.right, locals, math_shadowed, out, deps, ops) {
                return false;
            }
            out.push(')');
            true
        }
        Expression::CallExpression(call) if !call.optional && !math_shadowed => {
            let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
                return false;
            };
            if me.optional {
                return false;
            }
            let Expression::Identifier(obj) = unwrap_parens(&me.object) else {
                return false;
            };
            if obj.name.as_str() != "Math"
                || !is_pure_math_method(me.property.name.as_str(), call.arguments.len())
            {
                return false;
            }
            *ops += 1;
            out.push_str("M.");
            out.push_str(me.property.name.as_str());
            out.push('(');
            for (i, arg) in call.arguments.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let Some(e) = arg.as_expression() else {
                    return false;
                };
                if !encode_pure_expr(e, locals, math_shadowed, out, deps, ops) {
                    return false;
                }
            }
            out.push(')');
            true
        }
        _ => false,
    }
}
