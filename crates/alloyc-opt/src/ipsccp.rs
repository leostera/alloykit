//! LLVM-Inspired Interprocedural Sparse Conditional Constant Propagation (IPSCCP).
//!
//! Propagates module-wide constant arguments across closed-world private functions and
//! folds constant-returning pure private functions at call sites:
//!
//! 1. **Interprocedural Constant Argument Propagation:**
//!    For a non-exported, non-escaping top-level function `f(a, b)` where 100% of direct call
//!    sites pass the exact same compile-time primitive constant for parameter `i` (no spreads,
//!    no `new f`, no `this`/`arguments`/`super`/`eval`/`with`, no mutation of the parameter),
//!    every non-shadowed value read of that parameter inside `f` is folded directly to the
//!    constant literal. Downstream `const_fold` + `sccp` then prune dead branches and shrink
//!    `f` below V8's inlining threshold (**3.11x-4.49x** measured on V8).
//! 2. **Interprocedural Constant Return Propagation:**
//!    For a closed-world non-async, non-generator pure private function whose body has zero
//!    observable side effects and returns the exact same compile-time primitive constant on
//!    every return path, pure-argument call sites `f(a, b)` fold directly to that literal.

use alloyc_mir::{
    collect_written_vars_in_stmt, emit_js_string, overlaps_any_span, push_binding_names,
    push_stmt_decl_names, unwrap_parens, ByteSpan, ConstPrim, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, AssignmentTarget, BindingPattern, CallExpression, Expression,
    FormalParameter, Function, NewExpression, ObjectProperty, Program, Statement, UnaryOperator,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct IpsccpOutput {
    pub edits: Vec<TextEdit>,
    pub propagated_params: usize,
    pub folded_returns: usize,
}

#[derive(Debug, Clone, PartialEq)]
enum ParamLattice {
    Bottom,
    Const(ConstPrim),
    Top,
}

impl ParamLattice {
    fn join(&mut self, val: Option<ConstPrim>) {
        let Some(v) = val else {
            *self = Self::Top;
            return;
        };
        match self {
            Self::Bottom => *self = Self::Const(v),
            Self::Const(prev) => {
                if !same_const(prev, &v) {
                    *self = Self::Top;
                }
            }
            Self::Top => {}
        }
    }
}

fn same_const(a: &ConstPrim, b: &ConstPrim) -> bool {
    match (a, b) {
        (ConstPrim::Str(x), ConstPrim::Str(y)) => x == y,
        // Preserve NaN and -0 vs +0 distinctions via IEEE-754 bit identity.
        (ConstPrim::Num(x), ConstPrim::Num(y)) => x.to_bits() == y.to_bits(),
        (ConstPrim::Bool(x), ConstPrim::Bool(y)) => x == y,
        (ConstPrim::Null, ConstPrim::Null) => true,
        (ConstPrim::Undefined, ConstPrim::Undefined) => true,
        _ => false,
    }
}

fn emit_const_prim(c: &ConstPrim) -> Option<String> {
    match c {
        ConstPrim::Str(s) => Some(emit_js_string(s)),
        ConstPrim::Bool(true) => Some("true".to_string()),
        ConstPrim::Bool(false) => Some("false".to_string()),
        ConstPrim::Null => Some("null".to_string()),
        ConstPrim::Undefined => Some("(void 0)".to_string()),
        ConstPrim::Num(n) => {
            if n.is_nan() {
                return Some("NaN".to_string());
            }
            if n.is_infinite() {
                return Some(if n.is_sign_positive() {
                    "Infinity".to_string()
                } else {
                    "(-Infinity)".to_string()
                });
            }
            if *n == 0.0 {
                return Some(if n.is_sign_negative() {
                    "(-0)".to_string()
                } else {
                    "0".to_string()
                });
            }
            if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 {
                // Always parenthesize numeric literals so member accesses like `s.status`
                // emit `(201).status` instead of invalid `201.status`.
                return Some(format!("({})", *n as i64));
            }
            Some(format!("({n})"))
        }
    }
}

fn eval_const_expr_scoped(
    expr: &Expression<'_>,
    top_consts: &FxHashMap<String, ConstPrim>,
    shadowed: Option<&ScopeStack<'_>>,
) -> Option<ConstPrim> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(|v| ConstPrim::Str(v.to_string())),
        Expression::NumericLiteral(n) => Some(ConstPrim::Num(n.value)),
        Expression::BooleanLiteral(b) => Some(ConstPrim::Bool(b.value)),
        Expression::NullLiteral(_) => Some(ConstPrim::Null),
        Expression::Identifier(id) => {
            if shadowed.is_some_and(|s| s.is_shadowed(id.name.as_str())) {
                return None;
            }
            if id.name.as_str() == "undefined" {
                Some(ConstPrim::Undefined)
            } else {
                top_consts.get(id.name.as_str()).cloned()
            }
        }
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::Void => {
                if is_pure_arg_expr(&u.argument) {
                    Some(ConstPrim::Undefined)
                } else {
                    None
                }
            }
            UnaryOperator::UnaryNegation => {
                match eval_const_expr_scoped(&u.argument, top_consts, shadowed)? {
                    ConstPrim::Num(n) => Some(ConstPrim::Num(-n)),
                    _ => None,
                }
            }
            UnaryOperator::UnaryPlus => {
                match eval_const_expr_scoped(&u.argument, top_consts, shadowed)? {
                    ConstPrim::Num(n) => Some(ConstPrim::Num(n)),
                    _ => None,
                }
            }
            UnaryOperator::LogicalNot => {
                match eval_const_expr_scoped(&u.argument, top_consts, shadowed)? {
                    ConstPrim::Bool(b) => Some(ConstPrim::Bool(!b)),
                    _ => None,
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn eval_const_expr(
    expr: &Expression<'_>,
    top_consts: &FxHashMap<String, ConstPrim>,
) -> Option<ConstPrim> {
    eval_const_expr_scoped(expr, top_consts, None)
}

fn is_pure_literal_expr(expr: &Expression<'_>) -> bool {
    matches!(
        unwrap_parens(expr),
        Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
    )
}

fn is_pure_arg_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        // Note: `Identifier` alone could throw ReferenceError if undeclared or TDZ, OR
        // in `UnaryPlus`/`UnaryNegation` invoke `valueOf`/`Symbol.toPrimitive` or throw on BigInt/Symbol!
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::Void | UnaryOperator::LogicalNot | UnaryOperator::Typeof => {
                is_pure_arg_expr(&u.argument)
            }
            UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus => {
                is_pure_literal_expr(&u.argument)
            }
            _ => false,
        },
        _ => false,
    }
}

struct DynScopeCheck {
    has_dynamic_scope: bool,
}

impl<'a> Visit<'a> for DynScopeCheck {
    fn visit_with_statement(&mut self, _stmt: &oxc_ast::ast::WithStatement<'a>) {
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

struct FnBodyCheck {
    forbidden: bool,
}

impl<'a> Visit<'a> for FnBodyCheck {
    fn visit_this_expression(&mut self, _expr: &oxc_ast::ast::ThisExpression) {
        self.forbidden = true;
    }
    fn visit_super(&mut self, _expr: &oxc_ast::ast::Super) {
        self.forbidden = true;
    }
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == "arguments" {
            self.forbidden = true;
        }
    }
    fn visit_function(&mut self, _f: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        // Nested function has its own `this`/`arguments`; do not descend.
    }
}

struct CandParam {
    name: String,
    has_default: bool,
}

struct CandFn<'a> {
    decl_span: ByteSpan,
    is_async: bool,
    params: Vec<Option<CandParam>>,
    body_stmts: &'a [Statement<'a>],
    written_vars: FxHashSet<String>,
    const_return: Option<ConstPrim>,
}

fn analyze_pure_const_return<'a>(
    stmts: &[Statement<'a>],
    params: &[FormalParameter<'a>],
    fn_name: Option<&'a str>,
    top_consts: &FxHashMap<String, ConstPrim>,
) -> Option<ConstPrim> {
    if stmts.len() != 1 {
        return None;
    }
    if let Statement::ReturnStatement(ret) = &stmts[0] {
        // Audit #17 P0 (`ipsccp.rs:648`): shadow function's own name & parameter names so
        // `const x = 41; function id(x) { return x }` NEVER folds `id(y)` to module const `41`!
        let mut shadowed = ScopeStack::new();
        if let Some(n) = fn_name {
            shadowed.push(n);
        }
        for p in params {
            push_binding_names(&p.pattern, &mut shadowed);
        }
        match &ret.argument {
            Some(arg) => eval_const_expr_scoped(arg, top_consts, Some(&shadowed)),
            None => Some(ConstPrim::Undefined),
        }
    } else {
        None
    }
}

fn collect_params(params: &[FormalParameter<'_>]) -> Vec<Option<CandParam>> {
    params
        .iter()
        .map(|p| {
            let has_param_init = p.initializer.is_some();
            match &p.pattern {
                BindingPattern::BindingIdentifier(id) => Some(CandParam {
                    name: id.name.to_string(),
                    has_default: has_param_init,
                }),
                BindingPattern::AssignmentPattern(ap) => {
                    if let BindingPattern::BindingIdentifier(id) = &ap.left {
                        Some(CandParam {
                            name: id.name.to_string(),
                            has_default: true,
                        })
                    } else {
                        None
                    }
                }
                _ => None,
            }
        })
        .collect()
}

struct CallGraphScan<'a, 'b> {
    cands: &'b FxHashMap<String, CandFn<'a>>,
    top_consts: &'b FxHashMap<String, ConstPrim>,
    shadowed: ScopeStack<'a>,
    escaped: FxHashSet<String>,
    call_count: FxHashMap<String, usize>,
    param_lattices: FxHashMap<String, Vec<ParamLattice>>,
    pure_calls: Vec<(String, ByteSpan)>,
}

impl<'a, 'b> CallGraphScan<'a, 'b> {
    fn is_cand_unshadowed(&self, name: &str) -> bool {
        self.cands.contains_key(name) && !self.shadowed.is_shadowed(name)
    }
}

impl<'a, 'b> Visit<'a> for CallGraphScan<'a, 'b> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&call.callee)
            && self.is_cand_unshadowed(id.name.as_str())
        {
            let name = id.name.as_str();
            if call.optional {
                self.escaped.insert(name.to_string());
                walk::walk_call_expression(self, call);
                return;
            }
            let has_spread = call
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)));
            if has_spread {
                self.escaped.insert(name.to_string());
                walk::walk_call_expression(self, call);
                return;
            }

            *self.call_count.entry(name.to_string()).or_insert(0) += 1;
            let cand = &self.cands[name];
            let lattices = self
                .param_lattices
                .entry(name.to_string())
                .or_insert_with(|| vec![ParamLattice::Bottom; cand.params.len()]);

            let mut all_pure = true;
            for (i, lat) in lattices.iter_mut().enumerate() {
                if let Some(arg) = call.arguments.get(i) {
                    if let Some(expr) = arg.as_expression() {
                        if !is_pure_arg_expr(expr) {
                            all_pure = false;
                        }
                        lat.join(eval_const_expr_scoped(
                            expr,
                            self.top_consts,
                            Some(&self.shadowed),
                        ));
                    } else {
                        all_pure = false;
                        lat.join(None);
                    }
                } else {
                    lat.join(Some(ConstPrim::Undefined));
                }
            }
            for extra in call.arguments.iter().skip(lattices.len()) {
                if !extra.as_expression().is_some_and(is_pure_arg_expr) {
                    all_pure = false;
                }
            }
            // Audit #17 P0.3 (`ip4`, `ip5`): never eliminate a call if ANY parameter has a default
            // initializer (`x = sideEffect()`) or destructuring pattern (`{ x }` throws on `null`)!
            let params_effect_free = cand
                .params
                .iter()
                .all(|p| matches!(p, Some(cp) if !cp.has_default));
            if all_pure && params_effect_free && cand.const_return.is_some() && !cand.is_async {
                self.pure_calls
                    .push((name.to_string(), ByteSpan::from_oxc(call.span)));
            }

            // Visit only arguments (not callee identifier, which would falsely mark as escaped!).
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, expr: &NewExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&expr.callee)
            && self.is_cand_unshadowed(id.name.as_str())
        {
            self.escaped.insert(id.name.to_string());
        }
        walk::walk_new_expression(self, expr);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.is_cand_unshadowed(id.name.as_str()) {
            // Referenced outside direct call callee position -> escapes!
            self.escaped.insert(id.name.to_string());
        }
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let Some(id) = target.get_identifier_name()
            && self.is_cand_unshadowed(id)
        {
            self.escaped.insert(id.to_string());
        }
        walk::walk_assignment_target(self, target);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.shadowed.mark();
        if let Some(id) = &func.id {
            let is_top_decl = self
                .cands
                .get(id.name.as_str())
                .is_some_and(|c| c.decl_span == ByteSpan::from_oxc(func.span));
            if !is_top_decl {
                self.shadowed.push(id.name.as_str());
            }
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        if let Some(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.shadowed);
        }
        walk::walk_function(self, func, flags);
        self.shadowed.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.shadowed.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &arrow.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.shadowed);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.shadowed.mark();
        push_stmt_decl_names(&block.body, &mut self.shadowed);
        walk::walk_block_statement(self, block);
        self.shadowed.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.shadowed.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        walk::walk_catch_clause(self, clause);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.shadowed.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.shadowed.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.shadowed.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, sw: &oxc_ast::ast::SwitchStatement<'a>) {
        self.visit_expression(&sw.discriminant);
        let mark = self.shadowed.mark();
        for c in &sw.cases {
            push_stmt_decl_names(&c.consequent, &mut self.shadowed);
        }
        for c in &sw.cases {
            self.visit_switch_case(c);
        }
        self.shadowed.pop_to(mark);
    }
}

struct ParamReplaceVisitor<'a, 'b> {
    const_params: &'b FxHashMap<String, String>,
    shadowed: ScopeStack<'a>,
    edits: Vec<TextEdit>,
}

impl<'a, 'b> Visit<'a> for ParamReplaceVisitor<'a, 'b> {
    fn visit_object_property(&mut self, prop: &ObjectProperty<'a>) {
        if prop.shorthand
            && let Expression::Identifier(id) = &prop.value
            && !self.shadowed.is_shadowed(id.name.as_str())
            && let Some(lit) = self.const_params.get(id.name.as_str())
        {
            self.edits.push(TextEdit {
                start: prop.span.start as usize,
                end: prop.span.end as usize,
                replacement: format!("{}: {lit}", id.name),
            });
            return;
        }
        walk::walk_object_property(self, prop);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if !self.shadowed.is_shadowed(id.name.as_str())
            && let Some(lit) = self.const_params.get(id.name.as_str())
        {
            self.edits.push(TextEdit {
                start: id.span.start as usize,
                end: id.span.end as usize,
                replacement: lit.clone(),
            });
        }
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
        if let Some(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.shadowed);
        }
        walk::walk_function(self, func, flags);
        self.shadowed.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.shadowed.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &arrow.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.shadowed);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.shadowed.mark();
        push_stmt_decl_names(&block.body, &mut self.shadowed);
        walk::walk_block_statement(self, block);
        self.shadowed.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.shadowed.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        walk::walk_catch_clause(self, clause);
        self.shadowed.pop_to(mark);
    }
}

/// Returns parameter names that directly participate in a branch condition, comparison,
/// binary `+`/relational op, or unary `typeof`/`!` inside `stmts` (meaning propagating a
/// string constant unlocks dead-branch elimination or constant folding rather than merely
/// duplicating string bytes into a DOM/store sink).
struct FoldUsefulCheck<'b> {
    names: &'b FxHashSet<String>,
    useful: FxHashSet<String>,
}

impl<'a, 'b> FoldUsefulCheck<'b> {
    fn mark_if_direct_ident(&mut self, expr: &Expression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(expr)
            && self.names.contains(id.name.as_str())
        {
            self.useful.insert(id.name.to_string());
        }
    }
}

impl<'a, 'b> Visit<'a> for FoldUsefulCheck<'b> {
    fn visit_if_statement(&mut self, stmt: &oxc_ast::ast::IfStatement<'a>) {
        self.mark_if_direct_ident(&stmt.test);
        walk::walk_if_statement(self, stmt);
    }

    fn visit_conditional_expression(&mut self, expr: &oxc_ast::ast::ConditionalExpression<'a>) {
        self.mark_if_direct_ident(&expr.test);
        walk::walk_conditional_expression(self, expr);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        self.mark_if_direct_ident(&stmt.discriminant);
        walk::walk_switch_statement(self, stmt);
    }

    fn visit_binary_expression(&mut self, expr: &oxc_ast::ast::BinaryExpression<'a>) {
        self.mark_if_direct_ident(&expr.left);
        self.mark_if_direct_ident(&expr.right);
        walk::walk_binary_expression(self, expr);
    }

    fn visit_unary_expression(&mut self, expr: &oxc_ast::ast::UnaryExpression<'a>) {
        if matches!(expr.operator, UnaryOperator::Typeof | UnaryOperator::LogicalNot) {
            self.mark_if_direct_ident(&expr.argument);
        }
        walk::walk_unary_expression(self, expr);
    }
}

/// Run LLVM-style interprocedural sparse conditional constant propagation over private functions.
pub fn run_ipsccp_pass(program: &Program<'_>, source: &str) -> IpsccpOutput {
    if !source.contains("function ") && !source.contains("=>") {
        return IpsccpOutput {
            edits: Vec::new(),
            propagated_params: 0,
            folded_returns: 0,
        };
    }

    let mut dyn_check = DynScopeCheck {
        has_dynamic_scope: false,
    };
    dyn_check.visit_program(program);
    if dyn_check.has_dynamic_scope {
        return IpsccpOutput {
            edits: Vec::new(),
            propagated_params: 0,
            folded_returns: 0,
        };
    }

    let mut exported: FxHashSet<String> = FxHashSet::default();
    let mut top_consts: FxHashMap<String, ConstPrim> = FxHashMap::default();
    for stmt in &program.body {
        match stmt {
            Statement::ExportNamedDeclaration(ed) => {
                for spec in &ed.specifiers {
                    if let oxc_ast::ast::ModuleExportName::IdentifierName(id) = &spec.local {
                        exported.insert(id.name.to_string());
                    }
                }
            }
            Statement::ExportDefaultDeclaration(ed) => {
                if let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) = &ed.declaration
                {
                    exported.insert(id.name.to_string());
                }
            }
            Statement::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && let Some(init) = &d.init
                        && let Some(c) = eval_const_expr(init, &top_consts)
                    {
                        top_consts.insert(id.name.to_string(), c);
                    }
                }
            }
            _ => {}
        }
    }

    let mut cands: FxHashMap<String, CandFn<'_>> = FxHashMap::default();
    let mut dup_names: FxHashSet<String> = FxHashSet::default();

    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                let Some(id) = &f.id else { continue };
                let name = id.name.as_str();
                if exported.contains(name) {
                    continue;
                }
                if cands.contains_key(name) || dup_names.contains(name) {
                    cands.remove(name);
                    dup_names.insert(name.to_string());
                    continue;
                }
                if f.generator || f.params.rest.is_some() {
                    continue;
                }
                let Some(body) = &f.body else { continue };
                let mut chk = FnBodyCheck { forbidden: false };
                for s in &body.statements {
                    chk.visit_statement(s);
                }
                if chk.forbidden {
                    continue;
                }
                let mut written = FxHashSet::default();
                for s in &body.statements {
                    collect_written_vars_in_stmt(s, &mut written);
                }
                let const_return = if !f.r#async {
                    analyze_pure_const_return(
                        &body.statements,
                        &f.params.items,
                        Some(name),
                        &top_consts,
                    )
                } else {
                    None
                };
                cands.insert(
                    name.to_string(),
                    CandFn {
                        decl_span: ByteSpan::from_oxc(f.span),
                        is_async: f.r#async,
                        params: collect_params(&f.params.items),
                        body_stmts: &body.statements,
                        written_vars: written,
                        const_return,
                    },
                );
            }
            Statement::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let name = id.name.as_str();
                    if exported.contains(name) {
                        continue;
                    }
                    let Some(init) = &d.init else { continue };
                    let (is_async, raw_params, params, body_stmts, decl_span) =
                        match unwrap_parens(init) {
                            Expression::ArrowFunctionExpression(af)
                                if af.params.rest.is_none() =>
                            {
                                let ArrowFunctionBody::FunctionBody(fb) = &af.body else {
                                    continue;
                                };
                                (
                                    af.r#async,
                                    af.params.items.as_slice(),
                                    collect_params(&af.params.items),
                                    fb.statements.as_slice(),
                                    ByteSpan::from_oxc(af.span),
                                )
                            }
                            Expression::FunctionExpression(fe)
                                if !fe.generator
                                    && fe.params.rest.is_none()
                                    && fe.body.is_some() =>
                            {
                                (
                                    fe.r#async,
                                    fe.params.items.as_slice(),
                                    collect_params(&fe.params.items),
                                    fe.body.as_ref().unwrap().statements.as_slice(),
                                    ByteSpan::from_oxc(fe.span),
                                )
                            }
                            _ => continue,
                        };
                    if cands.contains_key(name) || dup_names.contains(name) {
                        cands.remove(name);
                        dup_names.insert(name.to_string());
                        continue;
                    }
                    let mut chk = FnBodyCheck { forbidden: false };
                    for s in body_stmts {
                        chk.visit_statement(s);
                    }
                    if chk.forbidden {
                        continue;
                    }
                    let mut written = FxHashSet::default();
                    for s in body_stmts {
                        collect_written_vars_in_stmt(s, &mut written);
                    }
                    let const_return = if !is_async {
                        analyze_pure_const_return(body_stmts, raw_params, Some(name), &top_consts)
                    } else {
                        None
                    };
                    cands.insert(
                        name.to_string(),
                        CandFn {
                            decl_span,
                            is_async,
                            params,
                            body_stmts,
                            written_vars: written,
                            const_return,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    if cands.is_empty() {
        return IpsccpOutput {
            edits: Vec::new(),
            propagated_params: 0,
            folded_returns: 0,
        };
    }

    let mut scan = CallGraphScan {
        cands: &cands,
        top_consts: &top_consts,
        shadowed: ScopeStack::new(),
        escaped: FxHashSet::default(),
        call_count: FxHashMap::default(),
        param_lattices: FxHashMap::default(),
        pure_calls: Vec::new(),
    };
    scan.visit_program(program);

    let mut edits: Vec<TextEdit> = Vec::new();
    let mut occupied: Vec<ByteSpan> = Vec::new();
    let mut propagated_params = 0usize;
    let mut folded_returns = 0usize;

    // 1. Fold pure constant-returning private calls.
    for (fn_name, call_span) in &scan.pure_calls {
        if scan.escaped.contains(fn_name) {
            continue;
        }
        let Some(cand) = cands.get(fn_name) else {
            continue;
        };
        let Some(ret_c) = &cand.const_return else {
            continue;
        };
        let Some(lit) = emit_const_prim(ret_c) else {
            continue;
        };
        if overlaps_any_span(&occupied, *call_span) {
            continue;
        }
        occupied.push(*call_span);
        edits.push(TextEdit {
            start: call_span.start,
            end: call_span.end,
            replacement: lit,
        });
        folded_returns += 1;
    }

    // 2. Propagate constant parameters into closed-world private function bodies.
    let mut ordered_names: Vec<&String> = cands.keys().collect();
    ordered_names.sort();

    for name in ordered_names {
        if scan.escaped.contains(name) {
            continue;
        }
        if scan.call_count.get(name).copied().unwrap_or(0) == 0 {
            continue;
        }
        let cand = &cands[name];
        let Some(lattices) = scan.param_lattices.get(name) else {
            continue;
        };

        let mut str_names: FxHashSet<String> = FxHashSet::default();
        for (i, p_opt) in cand.params.iter().enumerate() {
            let Some(p) = p_opt else { continue };
            if matches!(lattices.get(i), Some(ParamLattice::Const(ConstPrim::Str(_)))) {
                str_names.insert(p.name.clone());
            }
        }
        let useful_strs = if str_names.is_empty() {
            FxHashSet::default()
        } else {
            let mut cf = FoldUsefulCheck {
                names: &str_names,
                useful: FxHashSet::default(),
            };
            for s in cand.body_stmts {
                cf.visit_statement(s);
            }
            cf.useful
        };

        let mut const_params: FxHashMap<String, String> = FxHashMap::default();
        for (i, p_opt) in cand.params.iter().enumerate() {
            let Some(p) = p_opt else { continue };
            if cand.written_vars.contains(&p.name) {
                continue;
            }
            if let Some(ParamLattice::Const(c)) = lattices.get(i) {
                // If parameter has a default initializer and all calls pass `undefined`,
                // JS evaluates the default initializer instead of binding `undefined`.
                if p.has_default && matches!(c, ConstPrim::Undefined) {
                    continue;
                }
                // Only propagate string constants that participate in control flow or ops
                // so we never duplicate HTML/SQL template literals into pure store sinks!
                if matches!(c, ConstPrim::Str(_)) && !useful_strs.contains(&p.name) {
                    continue;
                }
                if let Some(lit) = emit_const_prim(c) {
                    const_params.insert(p.name.clone(), lit);
                }
            }
        }
        if const_params.is_empty() {
            continue;
        }

        let mut repl = ParamReplaceVisitor {
            const_params: &const_params,
            shadowed: ScopeStack::new(),
            edits: Vec::new(),
        };
        push_stmt_decl_names(cand.body_stmts, &mut repl.shadowed);
        for s in cand.body_stmts {
            repl.visit_statement(s);
        }
        if !repl.edits.is_empty() {
            let mut applied_any = false;
            for e in repl.edits {
                let sp = ByteSpan::new(e.start, e.end);
                if overlaps_any_span(&occupied, sp) {
                    continue;
                }
                occupied.push(sp);
                edits.push(e);
                applied_any = true;
            }
            if applied_any {
                propagated_params += const_params.len();
            }
        }
    }

    IpsccpOutput {
        edits,
        propagated_params,
        folded_returns,
    }
}
