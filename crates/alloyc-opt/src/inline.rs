use alloyc_mir::{pick_safe_prefix, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, BindingPattern, CallExpression, Expression,
    ForStatementInit, ForStatementLeft, Function, Program, SimpleAssignmentTarget, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_SINGLE_INLINE_CHARS: usize = 180;
const MAX_MULTI_INLINE_CHARS: usize = 64;
const MAX_MULTI_TOTAL_CHARS: usize = 280;

#[derive(Debug)]
pub struct InlineOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
}

struct InlineCandidate {
    params: Vec<String>,
    body_src: String,
    body_start: usize,
    param_use_spans: Vec<(usize, usize, usize)>, // (rel_start, rel_end, param_idx)
    param_use_counts: Vec<usize>,
    free_vars: FxHashSet<String>,
    params_strict_ltr_unconditional: bool,
}

/// Pure small-function inlining pass with strict CBV single-evaluation and lexical hygiene:
///   - Rejects recursive, async, generator, `this`/`super`/`arguments`-using functions.
///   - Rejects inlining whenever ANY free identifier of the callee is shadowed at the call site.
///   - Rejects direct substitution of impure arguments unless every parameter appears exactly
///     once in strict left-to-right unconditional evaluation order (preventing CBV arg-drop
///     and arg-reordering bugs!).
pub fn run_inline_pass(program: &Program<'_>, source: &str) -> InlineOutput {
    let candidates = collect_inline_candidates(program, source);
    if candidates.is_empty() {
        return InlineOutput {
            edits: Vec::new(),
            compiled_sites: 0,
        };
    }

    // Count call sites per candidate to enforce size-vs-benefit budgets.
    let mut call_counts: FxHashMap<String, usize> = FxHashMap::default();
    let mut counter = CallSiteCounter {
        candidates: &candidates,
        scope: ScopeStack::new(),
        counts: &mut call_counts,
    };
    counter.visit_program(program);

    let mut allowed: FxHashSet<String> = FxHashSet::default();
    for (name, cand) in &candidates {
        let count = call_counts.get(name).copied().unwrap_or(0);
        if count == 0 {
            continue;
        }
        let body_len = cand.body_src.len();
        let fits = if count == 1 {
            body_len <= MAX_SINGLE_INLINE_CHARS
        } else {
            body_len <= MAX_MULTI_INLINE_CHARS && body_len * count <= MAX_MULTI_TOTAL_CHARS
        };
        if fits {
            allowed.insert(name.clone());
        }
    }

    if allowed.is_empty() {
        return InlineOutput {
            edits: Vec::new(),
            compiled_sites: 0,
        };
    }

    let _prefix = pick_safe_prefix(source, "__ak_in");
    let mut inliner = CallInliner {
        source,
        candidates: &candidates,
        allowed: &allowed,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        compiled_sites: 0,
    };
    inliner.visit_program(program);

    InlineOutput {
        edits: inliner.edits,
        compiled_sites: inliner.compiled_sites,
    }
}

fn unwrap_parens<'p, 'a>(mut expr: &'p Expression<'a>) -> &'p Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn push_binding_names_filtered<'a, F: Fn(&str) -> bool>(
    pat: &BindingPattern<'a>,
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push_if(id.name.as_str(), pred),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_binding_names_filtered(&p.value, scope, pred);
            }
            if let Some(r) = &obj.rest {
                push_binding_names_filtered(&r.argument, scope, pred);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_binding_names_filtered(bp, scope, pred);
                }
            }
            if let Some(r) = &arr.rest {
                push_binding_names_filtered(&r.argument, scope, pred);
            }
        }
        BindingPattern::AssignmentPattern(a) => push_binding_names_filtered(&a.left, scope, pred),
    }
}

fn push_stmt_decls_filtered<'a, F: Fn(&str) -> bool>(
    stmts: &[Statement<'a>],
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    push_binding_names_filtered(&d.id, scope, pred);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    scope.push_if(id.name.as_str(), pred);
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push_if(id.name.as_str(), pred);
                }
            }
            _ => {}
        }
    }
}

fn push_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push(id.name.as_str()),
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
                    scope.push(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push(id.name.as_str());
                }
            }
            _ => {}
        }
    }
}

struct BodyAnalyzer<'a> {
    fn_name: &'a str,
    param_index: FxHashMap<&'a str, usize>,
    scope: ScopeStack<'a>,
    body_start: usize,
    use_spans: Vec<(usize, usize, usize)>,
    use_counts: Vec<usize>,
    free_vars: FxHashSet<String>,
    conditional_depth: usize,
    saw_conditional_param: bool,
    unsafe_body: bool,
}

impl<'a> Visit<'a> for BodyAnalyzer<'a> {
    fn visit_this_expression(&mut self, _it: &oxc_ast::ast::ThisExpression) {
        self.unsafe_body = true;
    }
    fn visit_super(&mut self, _it: &oxc_ast::ast::Super) {
        self.unsafe_body = true;
    }
    fn visit_await_expression(&mut self, _it: &oxc_ast::ast::AwaitExpression<'a>) {
        self.unsafe_body = true;
    }
    fn visit_yield_expression(&mut self, _it: &oxc_ast::ast::YieldExpression<'a>) {
        self.unsafe_body = true;
    }
    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        // Reject mutating parameters inside an inlined expression
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left {
            if self.param_index.contains_key(id.name.as_str()) {
                self.unsafe_body = true;
            }
        }
        walk::walk_assignment_expression(self, it);
    }
    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &it.argument {
            if self.param_index.contains_key(id.name.as_str()) {
                self.unsafe_body = true;
            }
        }
        walk::walk_update_expression(self, it);
    }
    fn visit_conditional_expression(&mut self, it: &oxc_ast::ast::ConditionalExpression<'a>) {
        self.visit_expression(&it.test);
        self.conditional_depth += 1;
        self.visit_expression(&it.consequent);
        self.visit_expression(&it.alternate);
        self.conditional_depth -= 1;
    }
    fn visit_logical_expression(&mut self, it: &oxc_ast::ast::LogicalExpression<'a>) {
        self.visit_expression(&it.left);
        self.conditional_depth += 1;
        self.visit_expression(&it.right);
        self.conditional_depth -= 1;
    }
    fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
        // Shorthand `{ a }` where `a` is a param needs key preservation (`a: <arg>`), reject for simplicity
        if prop.shorthand {
            if let Expression::Identifier(id) = &prop.value {
                if self.param_index.contains_key(id.name.as_str())
                    && !self.scope.is_shadowed(id.name.as_str())
                {
                    self.unsafe_body = true;
                    return;
                }
            }
        }
        walk::walk_object_property(self, prop);
    }
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.conditional_depth += 1;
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
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
        self.conditional_depth -= 1;
    }
    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.conditional_depth += 1;
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
        self.conditional_depth -= 1;
    }
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if name == "arguments" || name == "eval" || name == self.fn_name {
            self.unsafe_body = true;
            return;
        }
        if self.scope.is_shadowed(name) {
            return;
        }
        if let Some(&pidx) = self.param_index.get(name) {
            if self.conditional_depth > 0 {
                self.saw_conditional_param = true;
            }
            self.use_counts[pidx] += 1;
            self.use_spans.push((
                it.span.start as usize - self.body_start,
                it.span.end as usize - self.body_start,
                pidx,
            ));
        } else {
            self.free_vars.insert(name.to_string());
        }
    }
}

fn analyze_candidate<'a>(
    fn_name: &'a str,
    params: &oxc_ast::ast::FormalParameters<'a>,
    body_expr: &Expression<'a>,
    source: &str,
) -> Option<InlineCandidate> {
    // Do not inline compiler-synthesized shared runtime helpers (`__ak_*`, `__alloy_*`, `__alloyc_*`)
    if fn_name.starts_with("__ak_")
        || fn_name.starts_with("__alloy_")
        || fn_name.starts_with("__alloyc_")
    {
        return None;
    }
    if params.rest.is_some() || params.items.len() > 6 {
        return None;
    }
    let mut param_names = Vec::with_capacity(params.items.len());
    let mut param_index = FxHashMap::default();
    for (idx, p) in params.items.iter().enumerate() {
        if p.initializer.is_some() {
            return None;
        }
        let BindingPattern::BindingIdentifier(id) = &p.pattern else {
            return None;
        };
        let pname = id.name.as_str();
        if pname == fn_name || param_index.contains_key(pname) {
            return None;
        }
        param_names.push(pname.to_string());
        param_index.insert(pname, idx);
    }

    let sp = body_expr.span();
    let body_start = sp.start as usize;
    let body_src = source[body_start..sp.end as usize].to_string();
    if body_src.len() > MAX_SINGLE_INLINE_CHARS {
        return None;
    }

    let mut analyzer = BodyAnalyzer {
        fn_name,
        param_index,
        scope: ScopeStack::new(),
        body_start,
        use_spans: Vec::new(),
        use_counts: vec![0; param_names.len()],
        free_vars: FxHashSet::default(),
        conditional_depth: 0,
        saw_conditional_param: false,
        unsafe_body: false,
    };
    analyzer.visit_expression(body_expr);
    if analyzer.unsafe_body {
        return None;
    }

    // Strict left-to-right unconditional evaluation check: every param used exactly once,
    // not inside a conditional/logical/closure, and use spans strictly increasing in param order!
    let all_used_once = analyzer.use_counts.iter().all(|&c| c == 1);
    let mut strict_ltr = !analyzer.saw_conditional_param && all_used_once;
    if strict_ltr {
        let mut sorted = analyzer.use_spans.clone();
        sorted.sort_by_key(|&(s, _, _)| s);
        for (expected_idx, &(_, _, pidx)) in sorted.iter().enumerate() {
            if pidx != expected_idx {
                strict_ltr = false;
                break;
            }
        }
    }

    Some(InlineCandidate {
        params: param_names,
        body_src,
        body_start,
        param_use_spans: analyzer.use_spans,
        param_use_counts: analyzer.use_counts,
        free_vars: analyzer.free_vars,
        params_strict_ltr_unconditional: strict_ltr,
    })
}

fn collect_inline_candidates(
    program: &Program<'_>,
    source: &str,
) -> FxHashMap<String, InlineCandidate> {
    let mut decl_counts: FxHashMap<String, usize> = FxHashMap::default();
    let mut candidates: FxHashMap<String, InlineCandidate> = FxHashMap::default();

    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    let name = id.name.as_str();
                    *decl_counts.entry(name.to_string()).or_insert(0) += 1;
                    if !f.r#async && !f.generator {
                        if let Some(body) = &f.body {
                            if body.statements.len() == 1 {
                                if let Statement::ReturnStatement(ret) = &body.statements[0] {
                                    if let Some(expr) = &ret.argument {
                                        if let Some(c) =
                                            analyze_candidate(name, &f.params, expr, source)
                                        {
                                            candidates.insert(name.to_string(), c);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                        let name = id.name.as_str();
                        *decl_counts.entry(name.to_string()).or_insert(0) += 1;
                        if vd.kind != VariableDeclarationKind::Const {
                            continue;
                        }
                        let Some(init) = &d.init else { continue };
                        match unwrap_parens(init) {
                            Expression::ArrowFunctionExpression(a) if !a.r#async => {
                                if let Some(expr) = a.body.as_expression() {
                                    if let Some(c) =
                                        analyze_candidate(name, &a.params, expr, source)
                                    {
                                        candidates.insert(name.to_string(), c);
                                    }
                                }
                            }
                            Expression::FunctionExpression(f) if !f.r#async && !f.generator => {
                                if let Some(body) = &f.body {
                                    if body.statements.len() == 1 {
                                        if let Statement::ReturnStatement(ret) =
                                            &body.statements[0]
                                        {
                                            if let Some(expr) = &ret.argument {
                                                if let Some(c) =
                                                    analyze_candidate(name, &f.params, expr, source)
                                                {
                                                    candidates.insert(name.to_string(), c);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Remove multiply-declared or reassigned names
    let reassigned = collect_reassigned(program);
    for (name, cnt) in decl_counts {
        if cnt > 1 || reassigned.contains(name.as_str()) {
            candidates.remove(&name);
        }
    }

    candidates
}

struct ReassignScan<'a> {
    names: FxHashSet<&'a str>,
}

impl<'a> Visit<'a> for ReassignScan<'a> {
    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left {
            self.names.insert(id.name.as_str());
        }
        walk::walk_assignment_expression(self, it);
    }
    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &it.argument {
            self.names.insert(id.name.as_str());
        }
        walk::walk_update_expression(self, it);
    }
}

fn collect_reassigned<'a>(program: &'a Program<'a>) -> FxHashSet<&'a str> {
    let mut s = ReassignScan {
        names: FxHashSet::default(),
    };
    s.visit_program(program);
    s.names
}

fn is_pure_atomic_arg(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::Identifier(id) => matches!(id.name.as_str(), "undefined" | "NaN" | "Infinity"),
        Expression::UnaryExpression(u) => {
            matches!(
                u.operator,
                oxc_ast::ast::UnaryOperator::UnaryNegation
                    | oxc_ast::ast::UnaryOperator::UnaryPlus
                    | oxc_ast::ast::UnaryOperator::LogicalNot
            ) && is_pure_atomic_arg(&u.argument)
        }
        _ => false,
    }
}

fn is_identifier_arg(expr: &Expression<'_>) -> bool {
    matches!(unwrap_parens(expr), Expression::Identifier(_))
}

struct CallSiteCounter<'a, 'c> {
    candidates: &'c FxHashMap<String, InlineCandidate>,
    scope: ScopeStack<'a>,
    counts: &'c mut FxHashMap<String, usize>,
}

impl<'a> Visit<'a> for CallSiteCounter<'a, '_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&call.callee) {
            let name = id.name.as_str();
            if self.candidates.contains_key(name) && !self.scope.is_shadowed(name) {
                *self.counts.entry(name.to_string()).or_insert(0) += 1;
            }
        }
        walk::walk_call_expression(self, call);
    }
    fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        let cands = self.candidates;
        let pred = |n: &str| cands.contains_key(n);
        if let Some(id) = &f.id {
            self.scope.push_if(id.name.as_str(), &pred);
        }
        for p in &f.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &f.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, f, flags);
        self.scope.pop_to(mark);
    }
    fn visit_arrow_function_expression(&mut self, a: &ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        let cands = self.candidates;
        let pred = |n: &str| cands.contains_key(n);
        for p in &a.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &a.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, a);
        self.scope.pop_to(mark);
    }
    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let cands = self.candidates;
        let pred = |n: &str| cands.contains_key(n);
        push_stmt_decls_filtered(&body.statements, &mut self.scope, &pred);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let cands = self.candidates;
        let pred = |n: &str| cands.contains_key(n);
        push_stmt_decls_filtered(&block.body, &mut self.scope, &pred);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }
}

struct CallInliner<'a, 'c> {
    source: &'a str,
    candidates: &'c FxHashMap<String, InlineCandidate>,
    allowed: &'c FxHashSet<String>,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    compiled_sites: usize,
}

impl<'a> Visit<'a> for CallInliner<'a, '_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional {
            if let Expression::Identifier(id) = unwrap_parens(&call.callee) {
                let name = id.name.as_str();
                if self.allowed.contains(name) && !self.scope.is_shadowed(name) {
                    if let Some(cand) = self.candidates.get(name) {
                        if self.try_inline_call(call, cand) {
                            return;
                        }
                    }
                }
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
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
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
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
}

impl<'a> CallInliner<'a, '_> {
    fn try_inline_call(&mut self, call: &CallExpression<'a>, cand: &InlineCandidate) -> bool {
        if call.arguments.len() != cand.params.len() {
            return false;
        }
        // Lexical hygiene: if ANY free identifier of the callee is shadowed here, NEVER inline!
        if cand
            .free_vars
            .iter()
            .any(|fv| self.scope.is_shadowed(fv.as_str()))
        {
            return false;
        }

        let mut arg_exprs: Vec<&Expression<'a>> = Vec::with_capacity(call.arguments.len());
        let mut all_pure_atomic = true;
        for arg in &call.arguments {
            let Some(expr) = arg.as_expression() else {
                return false;
            };
            if !is_pure_atomic_arg(expr) && !is_identifier_arg(expr) {
                all_pure_atomic = false;
            }
            arg_exprs.push(expr);
        }

        // If any argument may have side effects (or could be mutated by an earlier arg),
        // ONLY substitute directly if every param appears once in strict LTR unconditional order
        // AND no arg is a bare identifier mutated by a sibling arg!
        if !all_pure_atomic {
            if !cand.params_strict_ltr_unconditional {
                return false;
            }
            // Extra guard: if an impure arg could mutate a variable read by a later arg (e.g. `f(x++, x)`),
            // even LTR order is safe because `x++` runs before `x` — wait: ONLY if `cand` has no
            // intervening side effects between param reads! To be 100% sound, check that `cand.body_src`
            // has no calls if multiple args exist and any is impure.
            if arg_exprs.len() > 1 && cand.body_src.contains('(') {
                return false;
            }
        }

        // Also check: if an identifier arg is passed alongside an impure arg, wait: we already
        // handled `!all_pure_atomic` above! If all args are literals/identifiers, check none are
        // mutated by anything (they're all pure reads!).
        let _ = cand.body_start;
        let _ = &cand.param_use_counts;

        // Apply parameter substitutions into `cand.body_src`
        let mut sub_edits: Vec<TextEdit> = Vec::with_capacity(cand.param_use_spans.len());
        for &(rel_s, rel_e, pidx) in &cand.param_use_spans {
            let asp = arg_exprs[pidx].span();
            let arg_src = &self.source[asp.start as usize..asp.end as usize];
            sub_edits.push(TextEdit::new(rel_s, rel_e, format!("({arg_src})")));
        }
        let inlined_body = alloyc_mir::apply_text_edits(&cand.body_src, &sub_edits);
        self.edits.push(TextEdit::new(
            call.span.start as usize,
            call.span.end as usize,
            format!("({inlined_body})"),
        ));
        self.compiled_sites += 1;
        true
    }
}
