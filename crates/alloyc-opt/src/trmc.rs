use alloyc_mir::{apply_text_edits, pick_safe_prefix, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrayExpressionElement, BinaryOperator, BindingPattern, CallExpression, Expression, Function,
    LogicalOperator, ObjectPropertyKind, Program, PropertyKey, ReturnStatement, Statement,
    UnaryOperator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct TrmcOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrmcMode {
    ConstIntAdd,
    BitOr,
    BitAnd,
    BitXor,
    ArrayCons,
    ObjectSpread,
}

/// Self-tail-call elimination + OCaml-style `[@tail_mod_cons]` (TRMC) pass:
/// lowers self-tail-recursive and JS-exact TRMC `FunctionDeclaration`s into
/// labeled `while (true)` loops with parallel temp-variable parameter swaps:
///   - Direct self-tail calls: `return f(args)` & nested ternary `return c ? base : f(args)`
///   - Short-circuit logical tail calls: `return lhs && f(args)` / `||` / `??`
///   - Array cons TRMC: `return [h0, ..., ...f(args)]`
///   - Object-spread TRMC: `return { [k]: v, a: b, ...f(args) }` (O(n^2) -> O(n), O(1) stack,
///     ECMA-262 §7.3.24 CopyDataProperties & §13.2.5.5 ToPropertyKey, Audit #6b OS-1..OS-3 safe)
///   - Constant-integer addition TRMC: `return K + f(args)` / `return f(args) + K`
///     (bit-exact safe-int fast path + iterative unwind fallback for floats/strings/NaN/-0)
///   - Guaranteed primitive-number bitwise TRMC: `return expr | f(args)` / `&` / `^`
pub fn run_trmc_pass(program: &Program<'_>, source: &str) -> TrmcOutput {
    let mut runner = TrmcProgramWalk {
        source,
        prefix: None,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        compiled_sites: 0,
        uid: 0,
    };
    runner.visit_program(program);

    TrmcOutput {
        edits: runner.edits,
        compiled_sites: runner.compiled_sites,
    }
}

#[inline]
fn is_trmc_tracked_global(name: &str) -> bool {
    matches!(name, "Object" | "Reflect")
}

fn push_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            scope.push_if(id.name.as_str(), is_trmc_tracked_global);
        }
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
                    scope.push_if(id.name.as_str(), is_trmc_tracked_global);
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push_if(id.name.as_str(), is_trmc_tracked_global);
                }
            }
            Statement::ExportDeclaration(ed) => match &ed.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, scope);
                    }
                }
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        scope.push_if(id.name.as_str(), is_trmc_tracked_global);
                    }
                }
                oxc_ast::ast::Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        scope.push_if(id.name.as_str(), is_trmc_tracked_global);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

struct TrmcProgramWalk<'s, 'a> {
    source: &'s str,
    prefix: Option<String>,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    compiled_sites: usize,
    uid: usize,
}

impl<'s, 'a> Visit<'a> for TrmcProgramWalk<'s, 'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&program.body, &mut self.scope);
        walk::walk_program(self, program);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if func.is_declaration()
            && let Some(id) = &func.id
            && let Some(body) = &func.body
        {
            // Fast O(body) filter: self-recursion requires the function's own name inside its body.
            let body_src = &self.source[body.span.start as usize..body.span.end as usize];
            if body_src.contains(id.name.as_str()) {
                let obj_or_reflect_shadowed =
                    self.scope.is_shadowed("Object") || self.scope.is_shadowed("Reflect");
                let pfx = self
                    .prefix
                    .get_or_insert_with(|| pick_safe_prefix(self.source, "__ak_tc"));
                if let Some(rewritten_body) = try_lower_self_tail_call(
                    func,
                    self.source,
                    pfx,
                    self.uid,
                    obj_or_reflect_shadowed,
                ) {
                    self.edits.push(TextEdit::new(
                        body.span.start as usize,
                        body.span.end as usize,
                        rewritten_body,
                    ));
                    self.compiled_sites += 1;
                    self.uid += 1;
                    // Do not descend into an already-rewritten body (avoids overlapping edits!)
                    return;
                }
            }
        }
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), is_trmc_tracked_global);
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let Some(body) = &func.body {
            push_stmt_decls(&body.statements, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decls(&fb.statements, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }
}

fn unwrap_parens<'p, 'a>(mut expr: &'p Expression<'a>) -> &'p Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn extract_small_int_literal(expr: &Expression<'_>) -> Option<i64> {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => {
            let v = n.value;
            if v.is_finite() && v.fract() == 0.0 && v.abs() <= 1_000_000.0 {
                Some(v as i64)
            } else {
                None
            }
        }
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::UnaryNegation => extract_small_int_literal(&u.argument).map(|x| -x),
            UnaryOperator::UnaryPlus => extract_small_int_literal(&u.argument),
            _ => None,
        },
        _ => None,
    }
}

struct BigIntCheck {
    found: bool,
}
impl<'a> Visit<'a> for BigIntCheck {
    fn visit_big_int_literal(&mut self, _it: &oxc_ast::ast::BigIntLiteral<'a>) {
        self.found = true;
    }
}

fn contains_bigint(expr: &Expression<'_>) -> bool {
    let mut c = BigIntCheck { found: false };
    c.visit_expression(expr);
    c.found
}

/// Audit #6 T7: True ONLY when `expr` is syntactically guaranteed to produce a primitive JS number
/// (no custom `valueOf()` whose coercion order could flip from LIFO to FIFO!).
fn is_guaranteed_prim_number(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_) => true,
        Expression::UnaryExpression(u) => matches!(
            u.operator,
            UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus | UnaryOperator::BitwiseNot
        ),
        Expression::BinaryExpression(b) => {
            matches!(
                b.operator,
                BinaryOperator::ShiftLeft
                    | BinaryOperator::ShiftRight
                    | BinaryOperator::ShiftRightZeroFill
                    | BinaryOperator::BitwiseOR
                    | BinaryOperator::BitwiseAnd
                    | BinaryOperator::BitwiseXOR
                    | BinaryOperator::Subtraction
                    | BinaryOperator::Multiplication
                    | BinaryOperator::Division
                    | BinaryOperator::Remainder
            ) && !contains_bigint(expr)
        }
        _ => false,
    }
}

#[derive(Clone)]
enum ObjSpreadEntry {
    Static {
        key: String,
        value_span: (usize, usize),
    },
    Computed {
        key_span: (usize, usize),
        value_span: (usize, usize),
    },
}

#[derive(Clone)]
enum ReturnPlan {
    Direct {
        arg_spans: Vec<(usize, usize)>,
    },
    Logical {
        op: &'static str,
        lhs_span: (usize, usize),
        arg_spans: Vec<(usize, usize)>,
    },
    TrmcConstAdd {
        arg_spans: Vec<(usize, usize)>,
    },
    TrmcBit {
        op: &'static str,
        operand_span: (usize, usize),
        arg_spans: Vec<(usize, usize)>,
    },
    TrmcCons {
        prefix_spans: Vec<(usize, usize)>,
        arg_spans: Vec<(usize, usize)>,
    },
    TrmcObjSpread {
        entries: Vec<ObjSpreadEntry>,
        arg_spans: Vec<(usize, usize)>,
    },
    Ternary {
        cond_span: (usize, usize),
        when_true: Box<ReturnPlan>,
        when_false: Box<ReturnPlan>,
    },
    Base {
        expr_span: Option<(usize, usize)>,
        is_empty_object_lit: bool,
    },
}

struct TrmcAnalyzer<'a> {
    fn_name: &'a str,
    param_count: usize,
    params_set: FxHashSet<&'a str>,
    obj_or_reflect_shadowed: bool,
    in_try: usize,
    in_nested_fn: usize,
    plans: FxHashMap<(usize, usize), ReturnPlan>,
    tail_call_spans: FxHashSet<(usize, usize)>,
    trmc_mode: Option<TrmcMode>,
    const_add_k: Option<i64>,
    const_add_side_left: Option<bool>,
    has_tail_call: bool,
    unsafe_fn: bool,
}

impl<'a> TrmcAnalyzer<'a> {
    fn set_mode(&mut self, mode: TrmcMode) -> bool {
        if let Some(prev) = self.trmc_mode {
            return prev == mode;
        }
        self.trmc_mode = Some(mode);
        true
    }

    fn match_self_call<'b>(&self, expr: &'b Expression<'a>) -> Option<&'b CallExpression<'a>> {
        let Expression::CallExpression(call) = unwrap_parens(expr) else {
            return None;
        };
        if call.optional || call.arguments.len() != self.param_count {
            return None;
        }
        if call.arguments.iter().any(|a| a.as_expression().is_none()) {
            return None;
        }
        let Expression::Identifier(id) = unwrap_parens(&call.callee) else {
            return None;
        };
        (id.name.as_str() == self.fn_name).then_some(call)
    }

    fn arg_spans(call: &CallExpression<'_>) -> Vec<(usize, usize)> {
        call.arguments
            .iter()
            .filter_map(|a| a.as_expression().map(|e| {
                let s = e.span();
                (s.start as usize, s.end as usize)
            }))
            .collect()
    }

    fn classify_return(&mut self, expr: &Expression<'a>, allow_ternary: bool) -> ReturnPlan {
        let u = unwrap_parens(expr);

        // 1. Direct self-tail call
        if let Some(call) = self.match_self_call(u) {
            self.has_tail_call = true;
            self.tail_call_spans
                .insert((call.span.start as usize, call.span.end as usize));
            return ReturnPlan::Direct {
                arg_spans: Self::arg_spans(call),
            };
        }

        // 2. Short-circuit logical tail call: `lhs && f(args)` / `||` / `??`
        if let Expression::LogicalExpression(l) = u {
            if let Some(call) = self.match_self_call(&l.right) {
                self.has_tail_call = true;
                self.tail_call_spans
                    .insert((call.span.start as usize, call.span.end as usize));
                let op = match l.operator {
                    LogicalOperator::And => "&&",
                    LogicalOperator::Or => "||",
                    LogicalOperator::Coalesce => "??",
                };
                let ls = l.left.span();
                return ReturnPlan::Logical {
                    op,
                    lhs_span: (ls.start as usize, ls.end as usize),
                    arg_spans: Self::arg_spans(call),
                };
            }
        }

        // 3. Binary TRMC: constant-int `+` or guaranteed-primitive-number `|`/`&`/`^`
        if let Expression::BinaryExpression(b) = u {
            let right_call = self.match_self_call(&b.right);
            let left_call = if right_call.is_none() {
                self.match_self_call(&b.left)
            } else {
                None
            };
            if let Some(call) = right_call.or(left_call) {
                let side_left = right_call.is_some();
                let operand = if side_left { &b.left } else { &b.right };
                match b.operator {
                    BinaryOperator::Addition => {
                        if let Some(k) = extract_small_int_literal(operand) {
                            let ok_k = self.const_add_k.is_none_or(|prev| prev == k);
                            let ok_side =
                                self.const_add_side_left.is_none_or(|prev| prev == side_left);
                            if ok_k && ok_side && self.set_mode(TrmcMode::ConstIntAdd) {
                                self.const_add_k = Some(k);
                                self.const_add_side_left = Some(side_left);
                                self.has_tail_call = true;
                                self.tail_call_spans
                                    .insert((call.span.start as usize, call.span.end as usize));
                                return ReturnPlan::TrmcConstAdd {
                                    arg_spans: Self::arg_spans(call),
                                };
                            }
                        }
                    }
                    BinaryOperator::BitwiseOR
                    | BinaryOperator::BitwiseAnd
                    | BinaryOperator::BitwiseXOR
                        if is_guaranteed_prim_number(operand) =>
                    {
                        let (mode, op) = match b.operator {
                            BinaryOperator::BitwiseOR => (TrmcMode::BitOr, "|"),
                            BinaryOperator::BitwiseAnd => (TrmcMode::BitAnd, "&"),
                            _ => (TrmcMode::BitXor, "^"),
                        };
                        if self.set_mode(mode) {
                            self.has_tail_call = true;
                            self.tail_call_spans
                                .insert((call.span.start as usize, call.span.end as usize));
                            let os = operand.span();
                            return ReturnPlan::TrmcBit {
                                op,
                                operand_span: (os.start as usize, os.end as usize),
                                arg_spans: Self::arg_spans(call),
                            };
                        }
                    }
                    _ => {}
                }
            }
        }

        // 4. Array cons TRMC: `[h0, h1, ...f(args)]`
        if let Expression::ArrayExpression(arr) = u {
            if let Some(ArrayExpressionElement::SpreadElement(last_sp)) = arr.elements.last() {
                if let Some(call) = self.match_self_call(&last_sp.argument) {
                    let prefix_elems: Option<Vec<(usize, usize)>> = arr.elements
                        [..arr.elements.len() - 1]
                        .iter()
                        .map(|el| {
                            el.as_expression().map(|e| {
                                let s = e.span();
                                (s.start as usize, s.end as usize)
                            })
                        })
                        .collect();
                    if let Some(prefix_spans) = prefix_elems {
                        if !prefix_spans.is_empty() && self.set_mode(TrmcMode::ArrayCons) {
                            self.has_tail_call = true;
                            self.tail_call_spans
                                .insert((call.span.start as usize, call.span.end as usize));
                            return ReturnPlan::TrmcCons {
                                prefix_spans,
                                arg_spans: Self::arg_spans(call),
                            };
                        }
                    }
                }
            }
        }

        // 4b. Object-spread TRMC (`[@tail_mod_cons]` for objects): `{ [k]: v, a: b, ...f(args) }`
        // Turns O(n^2) recursive object spreading into O(n) time & O(1) stack!
        if !self.obj_or_reflect_shadowed {
            if let Expression::ObjectExpression(obj) = u {
                if obj.properties.len() >= 2 {
                    if let Some(ObjectPropertyKind::SpreadProperty(last_sp)) = obj.properties.last()
                    {
                        if let Some(call) = self.match_self_call(&last_sp.argument) {
                            let mut entries = Vec::with_capacity(obj.properties.len() - 1);
                            let mut valid = true;
                            for prop in &obj.properties[..obj.properties.len() - 1] {
                                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                                    valid = false;
                                    break;
                                };
                                let vs = p.value.span();
                                let value_span = (vs.start as usize, vs.end as usize);
                                if p.key.is_expression() {
                                    let Some(ke) = p.key.as_expression() else {
                                        valid = false;
                                        break;
                                    };
                                    let ks = ke.span();
                                    entries.push(ObjSpreadEntry::Computed {
                                        key_span: (ks.start as usize, ks.end as usize),
                                        value_span,
                                    });
                                } else {
                                    match &p.key {
                                        PropertyKey::StaticIdentifier(id) => {
                                            if id.name.as_str() == "__proto__" {
                                                // Non-computed `__proto__: v` sets [[Prototype]]!
                                                valid = false;
                                                break;
                                            }
                                            entries.push(ObjSpreadEntry::Static {
                                                key: id.name.as_str().to_string(),
                                                value_span,
                                            });
                                        }
                                        PropertyKey::StaticStringLiteral(s) => {
                                            let Some(sv) = s.value.as_str() else {
                                                valid = false;
                                                break;
                                            };
                                            if sv == "__proto__" {
                                                valid = false;
                                                break;
                                            }
                                            entries.push(ObjSpreadEntry::Static {
                                                key: sv.to_string(),
                                                value_span,
                                            });
                                        }
                                        PropertyKey::StaticNumericLiteral(n) => {
                                            entries.push(ObjSpreadEntry::Static {
                                                key: n.raw.as_ref().map_or_else(
                                                    || n.value.to_string(),
                                                    |r| r.as_str().to_string(),
                                                ),
                                                value_span,
                                            });
                                        }
                                        _ => {
                                            valid = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            if valid && !entries.is_empty() {
                                if !self.set_mode(TrmcMode::ObjectSpread) {
                                    self.unsafe_fn = true;
                                } else {
                                    self.has_tail_call = true;
                                    self.tail_call_spans
                                        .insert((call.span.start as usize, call.span.end as usize));
                                    return ReturnPlan::TrmcObjSpread {
                                        entries,
                                        arg_spans: Self::arg_spans(call),
                                    };
                                }
                            }
                        }
                    }
                }
            }
        }

        // 5. Ternary with tail calls in branch(es)
        if allow_ternary {
            if let Expression::ConditionalExpression(c) = u {
                let wt = self.classify_return(&c.consequent, true);
                let wf = self.classify_return(&c.alternate, true);
                if !matches!(wt, ReturnPlan::Base { .. }) || !matches!(wf, ReturnPlan::Base { .. }) {
                    let cs = c.test.span();
                    return ReturnPlan::Ternary {
                        cond_span: (cs.start as usize, cs.end as usize),
                        when_true: Box::new(wt),
                        when_false: Box::new(wf),
                    };
                }
            }
        }

        let is_empty_object_lit =
            matches!(u, Expression::ObjectExpression(obj) if obj.properties.is_empty());
        let sp = expr.span();
        ReturnPlan::Base {
            expr_span: Some((sp.start as usize, sp.end as usize)),
            is_empty_object_lit,
        }
    }
}

impl<'a> Visit<'a> for TrmcAnalyzer<'a> {
    fn visit_try_statement(&mut self, it: &oxc_ast::ast::TryStatement<'a>) {
        // Tail calls inside try/catch/finally are NOT safe to convert to loop jumps!
        self.in_try += 1;
        walk::walk_try_statement(self, it);
        self.in_try -= 1;
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.in_nested_fn += 1;
        walk::walk_function(self, func, flags);
        self.in_nested_fn -= 1;
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.in_nested_fn += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.in_nested_fn -= 1;
    }

    fn visit_this_expression(&mut self, _it: &oxc_ast::ast::ThisExpression) {
        if self.in_nested_fn == 0 {
            self.unsafe_fn = true;
        }
    }

    fn visit_super(&mut self, _it: &oxc_ast::ast::Super) {
        self.unsafe_fn = true;
    }

    fn visit_with_statement(&mut self, _it: &oxc_ast::ast::WithStatement<'a>) {
        self.unsafe_fn = true;
    }

    fn visit_variable_declaration(&mut self, vd: &oxc_ast::ast::VariableDeclaration<'a>) {
        // Audit #5 F4: Function-scoped `var` resets to `undefined` on each recursive call frame,
        // whereas in a `while (true)` loop it would retain its previous iteration's value!
        if self.in_nested_fn == 0 && vd.kind == oxc_ast::ast::VariableDeclarationKind::Var {
            self.unsafe_fn = true;
            return;
        }
        // Audit #6b OS-3: Any inner declaration shadowing `Object` or `Reflect` disables ObjectSpread TRMC!
        for d in &vd.declarations {
            if pat_binds_name(&d.id, "Object") || pat_binds_name(&d.id, "Reflect") {
                self.obj_or_reflect_shadowed = true;
            }
        }
        walk::walk_variable_declaration(self, vd);
    }

    fn visit_return_statement(&mut self, ret: &ReturnStatement<'a>) {
        if self.in_nested_fn > 0 {
            walk::walk_return_statement(self, ret);
            return;
        }
        if self.in_try > 0 {
            // Check if return contains a self-call inside try -> abort!
            if ret.argument.is_some() {
                self.unsafe_fn = true;
            }
            return;
        }
        let plan = match &ret.argument {
            Some(arg) => self.classify_return(arg, true),
            None => ReturnPlan::Base {
                expr_span: None,
                is_empty_object_lit: false,
            },
        };
        self.plans
            .insert((ret.span.start as usize, ret.span.end as usize), plan);
        walk::walk_return_statement(self, ret);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if name == "arguments" || name == "eval" {
            self.unsafe_fn = true;
            return;
        }
        // If a nested closure captures a loop-mutated parameter, parameter reassignment would alias!
        if self.in_nested_fn > 0 && self.params_set.contains(name) {
            self.unsafe_fn = true;
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // Any non-tail self call aborts TCO/TRMC (e.g. `fib(n-1) + fib(n-2)`)!
        if let Expression::Identifier(id) = unwrap_parens(&call.callee) {
            if id.name.as_str() == self.fn_name {
                let key = (call.span.start as usize, call.span.end as usize);
                if !self.tail_call_spans.contains(&key) {
                    self.unsafe_fn = true;
                }
            }
        }
        walk::walk_call_expression(self, call);
    }
}

fn emit_parallel_swap(
    params: &[&str],
    arg_spans: &[(usize, usize)],
    source: &str,
    prefix: &str,
    uid: usize,
) -> String {
    let mut out = String::new();
    for (idx, &(s, e)) in arg_spans.iter().enumerate() {
        out.push_str(&format!(
            "const {prefix}t{uid}_{idx}=({});",
            &source[s..e]
        ));
    }
    for (idx, p) in params.iter().enumerate() {
        out.push_str(&format!("{p}={prefix}t{uid}_{idx};"));
    }
    out
}

fn pat_binds_name(pat: &BindingPattern<'_>, target: &str) -> bool {
    match pat {
        BindingPattern::BindingIdentifier(id) => id.name.as_str() == target,
        BindingPattern::ObjectPattern(obj) => {
            obj.properties.iter().any(|p| pat_binds_name(&p.value, target))
                || obj
                    .rest
                    .as_ref()
                    .is_some_and(|r| pat_binds_name(&r.argument, target))
        }
        BindingPattern::ArrayPattern(arr) => {
            arr.elements
                .iter()
                .any(|el| el.as_binding_pattern().is_some_and(|bp| pat_binds_name(bp, target)))
                || arr
                    .rest
                    .as_ref()
                    .is_some_and(|r| pat_binds_name(&r.argument, target))
        }
        BindingPattern::AssignmentPattern(a) => pat_binds_name(&a.left, target),
    }
}

fn emit_base_return(
    expr_span: Option<(usize, usize)>,
    is_empty_object_lit: bool,
    trmc_mode: Option<TrmcMode>,
    const_add: Option<(i64, bool)>,
    source: &str,
    prefix: &str,
    uid: usize,
    acc: &str,
    has: &str,
) -> String {
    let base_src = expr_span.map_or("void 0", |(s, e)| &source[s..e]);
    match trmc_mode {
        None => format!("return ({base_src});"),
        Some(TrmcMode::ArrayCons) => format!("return {acc}.concat({base_src});"),
        Some(TrmcMode::ObjectSpread) => {
            if is_empty_object_lit {
                return format!("return {acc};");
            }
            // Exact ECMA-262 §7.3.24 CopyDataProperties (Audit #6b OS-1a/b/c):
            // single Reflect.ownKeys pass + per-key getOwnPropertyDescriptor check,
            // preserves 0-iteration identity (`if (!has) return r`), own __proto__, & Symbols!
            let r = format!("{prefix}r{uid}");
            let ob = format!("{prefix}ob{uid}");
            let k = format!("{prefix}ok{uid}");
            let d = format!("{prefix}od{uid}");
            format!(
                "{{const {r}=({base_src});if(!{has})return {r};if({r}!=null){{const {ob}=Object({r});for(const {k} of Reflect.ownKeys({ob})){{const {d}=Object.getOwnPropertyDescriptor({ob},{k});if({d}&&{d}.enumerable)Object.defineProperty({acc},{k},{{value:{ob}[{k}],writable:true,enumerable:true,configurable:true}});}}}}return {acc};}}"
            )
        }
        Some(TrmcMode::BitOr) => format!("return {has}?({acc}|({base_src})):({base_src});"),
        Some(TrmcMode::BitAnd) => format!("return {has}?({acc}&({base_src})):({base_src});"),
        Some(TrmcMode::BitXor) => format!("return {has}?({acc}^({base_src})):({base_src});"),
        Some(TrmcMode::ConstIntAdd) => {
            let (k, side_left) = const_add.unwrap_or((1, true));
            let step = if side_left {
                format!("__r=({k})+__r")
            } else {
                format!("__r=__r+({k})")
            };
            format!(
                "{{let __r=({base_src});if({acc}===0)return __r;if(typeof __r===\"number\"&&Number.isSafeInteger(__r)&&Number.isSafeInteger(__r+{acc}*({k})))return __r+{acc}*({k});for(let __i=0;__i<{acc};__i++){step};return __r;}}"
            )
        }
    }
}

fn emit_return_plan(
    plan: &ReturnPlan,
    params: &[&str],
    trmc_mode: Option<TrmcMode>,
    const_add: Option<(i64, bool)>,
    source: &str,
    prefix: &str,
    uid: usize,
    label: &str,
    acc: &str,
    has: &str,
) -> String {
    match plan {
        ReturnPlan::Direct { arg_spans } => {
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!("{{{swap}continue {label};}}")
        }
        ReturnPlan::Logical {
            op,
            lhs_span,
            arg_spans,
        } => {
            let lhs = &source[lhs_span.0..lhs_span.1];
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            let lv = format!("{prefix}l{uid}");
            let base_ret = emit_base_return(
                None,
                false,
                trmc_mode,
                const_add,
                source,
                prefix,
                uid,
                acc,
                has,
            )
            .replace("(void 0)", &lv);
            let cond = match *op {
                "&&" => format!("if(!{lv}){base_ret}"),
                "||" => format!("if({lv}){base_ret}"),
                _ => format!("if({lv}!=null){base_ret}"),
            };
            format!("{{const {lv}=({lhs});{cond}{swap}continue {label};}}")
        }
        ReturnPlan::TrmcConstAdd { arg_spans, .. } => {
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!("{{{acc}++;{swap}continue {label};}}")
        }
        ReturnPlan::TrmcBit {
            op,
            operand_span,
            arg_spans,
        } => {
            let op_src = &source[operand_span.0..operand_span.1];
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!(
                "{{{acc}={has}?({acc}{op}({op_src})):(({op_src})|0);{has}=true;{swap}continue {label};}}"
            )
        }
        ReturnPlan::TrmcCons {
            prefix_spans,
            arg_spans,
        } => {
            let elems: Vec<&str> = prefix_spans.iter().map(|&(s, e)| &source[s..e]).collect();
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!("{{{acc}.push({});{swap}continue {label};}}", elems.join(","))
        }
        ReturnPlan::TrmcObjSpread { entries, arg_spans } => {
            // Exact ECMA-262 §13.2.5.5 evaluation order (Audit #6b OS-2):
            // 1. For each property left-to-right: ToPropertyKey(key) BEFORE evaluating valueExpr!
            // 2. Evaluate recursive call arguments before mutating params.
            // 3. Define properties on `acc` via Object.defineProperty (own data property, safe for __proto__).
            let mut prep = String::new();
            let mut defs = String::new();
            for (idx, ent) in entries.iter().enumerate() {
                let v = format!("{prefix}ov{uid}_{idx}");
                match ent {
                    ObjSpreadEntry::Computed {
                        key_span,
                        value_span,
                    } => {
                        let kr = format!("{prefix}kr{uid}_{idx}");
                        let k = format!("{prefix}ok{uid}_{idx}");
                        let k_src = &source[key_span.0..key_span.1];
                        let v_src = &source[value_span.0..value_span.1];
                        prep.push_str(&format!(
                            "const {kr}=({k_src});const {k}=((typeof {kr}===\"object\"&&{kr}!==null)||typeof {kr}===\"function\")?Reflect.ownKeys({{[{kr}]:0}})[0]:{kr};const {v}=({v_src});"
                        ));
                        defs.push_str(&format!(
                            "Object.defineProperty({acc},{k},{{value:{v},writable:true,enumerable:true,configurable:true}});"
                        ));
                    }
                    ObjSpreadEntry::Static { key, value_span } => {
                        let v_src = &source[value_span.0..value_span.1];
                        let k_lit = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
                        prep.push_str(&format!("const {v}=({v_src});"));
                        defs.push_str(&format!(
                            "Object.defineProperty({acc},{k_lit},{{value:{v},writable:true,enumerable:true,configurable:true}});"
                        ));
                    }
                }
            }
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!("{{{prep}{swap}{defs}{has}=true;continue {label};}}")
        }
        ReturnPlan::Ternary {
            cond_span,
            when_true,
            when_false,
        } => {
            let cond = &source[cond_span.0..cond_span.1];
            let t_code = emit_return_plan(
                when_true, params, trmc_mode, const_add, source, prefix, uid, label, acc, has,
            );
            let f_code = emit_return_plan(
                when_false, params, trmc_mode, const_add, source, prefix, uid, label, acc, has,
            );
            format!("if({cond}){t_code}else {f_code}")
        }
        ReturnPlan::Base {
            expr_span,
            is_empty_object_lit,
        } => emit_base_return(
            *expr_span,
            *is_empty_object_lit,
            trmc_mode,
            const_add,
            source,
            prefix,
            uid,
            acc,
            has,
        ),
    }
}

fn try_lower_self_tail_call(
    func: &Function<'_>,
    source: &str,
    prefix: &str,
    uid: usize,
    outer_obj_or_reflect_shadowed: bool,
) -> Option<String> {
    if func.r#async || func.generator {
        return None;
    }
    let fn_name = func.id.as_ref()?.name.as_str();
    let body = func.body.as_ref()?;
    if func.params.rest.is_some() || func.params.items.is_empty() {
        return None;
    }
    let mut params = Vec::with_capacity(func.params.items.len());
    let mut params_set = FxHashSet::default();
    let mut obj_or_reflect_shadowed =
        outer_obj_or_reflect_shadowed || fn_name == "Object" || fn_name == "Reflect";
    for p in &func.params.items {
        if p.initializer.is_some() {
            return None;
        }
        let BindingPattern::BindingIdentifier(id) = &p.pattern else {
            return None;
        };
        let pname = id.name.as_str();
        if pname == fn_name || !params_set.insert(pname) {
            return None;
        }
        if pname == "Object" || pname == "Reflect" {
            obj_or_reflect_shadowed = true;
        }
        params.push(pname);
    }

    let mut analyzer = TrmcAnalyzer {
        fn_name,
        param_count: params.len(),
        params_set,
        obj_or_reflect_shadowed,
        in_try: 0,
        in_nested_fn: 0,
        plans: FxHashMap::default(),
        tail_call_spans: FxHashSet::default(),
        trmc_mode: None,
        const_add_k: None,
        const_add_side_left: None,
        has_tail_call: false,
        unsafe_fn: false,
    };
    analyzer.visit_function_body(body);

    // If the function body itself shadowed `Object`/`Reflect` after we classified an ObjectSpread return, abort!
    if analyzer.unsafe_fn
        || !analyzer.has_tail_call
        || (analyzer.trmc_mode == Some(TrmcMode::ObjectSpread) && analyzer.obj_or_reflect_shadowed)
    {
        return None;
    }

    // Rewrite every `return` statement inside `body` relative to `body.span.start`!
    let body_start = body.span.start as usize;
    let body_end = body.span.end as usize;
    let body_src = &source[body_start..body_end];
    // Strip outer `{` and `}`
    let inner_start = body_start + 1;
    let inner_end = body_end - 1;
    let inner_src = &source[inner_start..inner_end];

    let label = format!("{prefix}L{uid}");
    let acc = format!("{prefix}a{uid}");
    let has = format!("{prefix}h{uid}");
    let const_add = analyzer
        .const_add_k
        .zip(analyzer.const_add_side_left);

    let mut inner_edits = Vec::with_capacity(analyzer.plans.len());
    for ((rs, re), plan) in &analyzer.plans {
        let repl = emit_return_plan(
            plan,
            &params,
            analyzer.trmc_mode,
            const_add,
            source,
            prefix,
            uid,
            &label,
            &acc,
            &has,
        );
        inner_edits.push(TextEdit::new(rs - inner_start, re - inner_start, repl));
    }
    let rewritten_inner = apply_text_edits(inner_src, &inner_edits);

    let preamble = match analyzer.trmc_mode {
        None => String::new(),
        Some(TrmcMode::ArrayCons) => format!("const {acc}=[];"),
        Some(TrmcMode::ObjectSpread) => format!("const {acc}={{}};let {has}=false;"),
        Some(TrmcMode::ConstIntAdd) => format!("let {acc}=0;"),
        Some(TrmcMode::BitOr | TrmcMode::BitAnd | TrmcMode::BitXor) => {
            format!("let {acc}=0,{has}=false;")
        }
    };
    let implicit_fallthrough = match analyzer.trmc_mode {
        None => "return;".to_string(),
        _ => emit_base_return(
            None,
            false,
            analyzer.trmc_mode,
            const_add,
            source,
            prefix,
            uid,
            &acc,
            &has,
        ),
    };
    let _ = body_src;

    Some(format!(
        "{{{preamble}{label}:while(true){{{rewritten_inner};{implicit_fallthrough}}}}}"
    ))
}
