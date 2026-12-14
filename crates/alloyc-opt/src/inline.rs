use alloyc_air::{OptimizePreset, TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_mir::{has_hoisted_decl_in_stmt, pick_safe_prefix, push_binding_names, push_binding_names_filtered, push_stmt_decl_names as push_stmt_decls, push_stmt_decl_names_filtered as push_stmt_decls_filtered, unwrap_parens, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, AssignmentTargetMaybeDefault,
    AssignmentTargetProperty, BindingPattern, CallExpression, Declaration, Expression,
    ForStatementInit, ForStatementLeft, Function, Program, SimpleAssignmentTarget, Statement,
    UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_SINGLE_INLINE_CHARS: usize = 180;
const MAX_SPEED_SINGLE_INLINE_CHARS: usize = 320;
const MAX_MULTI_INLINE_CHARS: usize = 64;
const MAX_MULTI_TOTAL_CHARS: usize = 280;
const MAX_SPEED_MULTI_INLINE_CHARS: usize = 128;
const MAX_SPEED_MULTI_TOTAL_CHARS: usize = 560;
// Browser & `--optimize size` targets prioritize wire/parse size: keep single-use
// inlining (which DCEs the callee) and restrict multi-call inlining to tiny expressions.
const MAX_BROWSER_MULTI_INLINE_CHARS: usize = 24;
const MAX_BROWSER_MULTI_TOTAL_CHARS: usize = 96;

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
    param_first_use_pos: Vec<Option<usize>>,
    param_inner_bindings: Vec<FxHashSet<String>>,
    param_in_closure: Vec<bool>,
    param_in_non_arrow_fn: Vec<bool>,
    param_in_conditional: Vec<bool>,
    param_has_prior_effect: Vec<bool>,
    free_vars: FxHashSet<String>,
}

/// Pure small-function inlining pass with strict CBV single-evaluation and lexical hygiene:
///   - Rejects recursive, async, generator, `this`/`super`/`arguments`-using functions.
///   - Rejects inlining whenever ANY free identifier of the callee is shadowed at the call site,
///     or whenever ANY free identifier of an argument would be captured by an inner scope on the
///     substitution path (R12-1).
///   - Rejects substituting non-pure/non-const arguments into closures (R12-4) or across prior
///     effects / out-of-order / conditional / multiple uses (R12-2, R12-3).
///   - Tracks reassignments through all destructuring & `for-in`/`for-of` targets (R12-5).
pub fn run_inline_pass(program: &Program<'_>, source: &str) -> InlineOutput {
    run_inline_pass_for_target(program, source, &CLOUDFLARE_WORKERD_V8)
}

/// Target-aware pure small-function inlining pass.
/// On browser targets (`google-chromium-v8`, `apple-webkit-jsc`), tightens multi-call
/// budgets to avoid bloating cold UI chunks while preserving single-use & tiny-helper inlining.
pub fn run_inline_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> InlineOutput {
    run_inline_mapped(program, source, target, &mut Default::default())
}

pub(crate) fn run_inline_mapped(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
    origins: &mut crate::sourcemap::EditOrigins,
) -> InlineOutput {
    let reassigned = collect_reassigned(program);
    let candidates = collect_inline_candidates(program, source, &reassigned);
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

    let is_browser_target =
        matches!(target.triple, "google-chromium-v8" | "apple-webkit-jsc");
    let (max_single, max_multi, max_multi_total) = match target.optimize {
        OptimizePreset::Size => (
            MAX_SINGLE_INLINE_CHARS,
            MAX_BROWSER_MULTI_INLINE_CHARS,
            MAX_BROWSER_MULTI_TOTAL_CHARS,
        ),
        OptimizePreset::Speed => (
            MAX_SPEED_SINGLE_INLINE_CHARS,
            MAX_SPEED_MULTI_INLINE_CHARS,
            MAX_SPEED_MULTI_TOTAL_CHARS,
        ),
        OptimizePreset::Balanced => {
            if is_browser_target {
                (
                    MAX_SINGLE_INLINE_CHARS,
                    MAX_BROWSER_MULTI_INLINE_CHARS,
                    MAX_BROWSER_MULTI_TOTAL_CHARS,
                )
            } else {
                (
                    MAX_SINGLE_INLINE_CHARS,
                    MAX_MULTI_INLINE_CHARS,
                    MAX_MULTI_TOTAL_CHARS,
                )
            }
        }
    };

    let mut allowed: FxHashSet<String> = FxHashSet::default();
    for (name, cand) in &candidates {
        let count = call_counts.get(name).copied().unwrap_or(0);
        if count == 0 {
            continue;
        }
        let body_len = cand.body_src.len();
        let fits = if count == 1 {
            body_len <= max_single
        } else {
            body_len <= max_multi && body_len * count <= max_multi_total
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
        origins,
        source,
        candidates: &candidates,
        allowed: &allowed,
        reassigned: &reassigned,
        scope: ScopeStack::new(),
        const_stack: Vec::new(),
        fn_depth: 0,
        in_hoisted_fn_decl: false,
        edits: Vec::new(),
        compiled_sites: 0,
    };
    inliner.visit_program(program);

    InlineOutput {
        edits: inliner.edits,
        compiled_sites: inliner.compiled_sites,
    }
}



fn collect_binding_names_into<'a>(pat: &BindingPattern<'a>, out: &mut Vec<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_names_into(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_binding_names_into(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_names_into(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_names_into(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_names_into(&a.left, out),
    }
}

fn collect_stmt_decls_into<'a>(stmts: &[Statement<'a>], out: &mut Vec<&'a str>) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_binding_names_into(&d.id, out);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out.push(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    out.push(id.name.as_str());
                }
            }
            Statement::ExportDeclaration(ed) => match &ed.declaration {
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        collect_binding_names_into(&d.id, out);
                    }
                }
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        out.push(id.name.as_str());
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        out.push(id.name.as_str());
                    }
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(ed) => match &ed.declaration {
                oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        out.push(id.name.as_str());
                    }
                }
                oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        out.push(id.name.as_str());
                    }
                }
                _ => {}
            },
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                out.push(sp.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                out.push(d.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(
                                n,
                            ) => {
                                out.push(n.local.name.as_str());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// R12-5: Recursively collect ALL identifier targets from any `AssignmentTarget`,
/// including `ArrayAssignmentTarget`, `ObjectAssignmentTarget`, rest, and default targets.
fn collect_assignment_target_maybe_default_idents<'a>(
    target: &AssignmentTargetMaybeDefault<'a>,
    out: &mut FxHashSet<&'a str>,
) {
    match target {
        AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(def) => {
            collect_assignment_target_idents(&def.binding, out);
        }
        _ => {
            if let Some(at) = target.as_assignment_target() {
                collect_assignment_target_idents(at, out);
            }
        }
    }
}

fn collect_assignment_target_idents<'a>(
    target: &AssignmentTarget<'a>,
    out: &mut FxHashSet<&'a str>,
) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => {
            out.insert(id.name.as_str());
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for el in &arr.elements {
                if let Some(t) = el.as_assignment_target_maybe_default() {
                    collect_assignment_target_maybe_default_idents(t, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_assignment_target_idents(&r.target, out);
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id) => {
                        out.insert(id.binding.name.as_str());
                    }
                    AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        collect_assignment_target_maybe_default_idents(&p.binding, out);
                    }
                }
            }
            if let Some(r) = &obj.rest {
                collect_assignment_target_idents(&r.target, out);
            }
        }
        _ => {}
    }
}

struct BodyAnalyzer<'a> {
    fn_name: &'a str,
    param_index: FxHashMap<&'a str, usize>,
    scope: ScopeStack<'a>,
    inner_bound_stack: Vec<&'a str>,
    body_start: usize,
    use_spans: Vec<(usize, usize, usize)>,
    use_counts: Vec<usize>,
    param_first_use_pos: Vec<Option<usize>>,
    param_inner_bindings: Vec<FxHashSet<String>>,
    param_in_closure: Vec<bool>,
    param_in_non_arrow_fn: Vec<bool>,
    param_in_conditional: Vec<bool>,
    param_has_prior_effect: Vec<bool>,
    free_vars: FxHashSet<String>,
    conditional_depth: usize,
    closure_depth: usize,
    non_arrow_fn_depth: usize,
    saw_effect_or_read: bool,
    unsafe_body: bool,
}

impl<'a> BodyAnalyzer<'a> {
    fn push_inner_name(&mut self, name: &'a str) {
        self.scope.push(name);
        self.inner_bound_stack.push(name);
    }

    fn push_inner_pat(&mut self, pat: &BindingPattern<'a>) {
        let mut names = Vec::new();
        collect_binding_names_into(pat, &mut names);
        for n in names {
            self.push_inner_name(n);
        }
    }

    fn push_inner_stmts(&mut self, stmts: &[Statement<'a>]) {
        let mut names = Vec::new();
        collect_stmt_decls_into(stmts, &mut names);
        for n in names {
            self.push_inner_name(n);
        }
    }

    fn mark_scope_and_bound(&self) -> (usize, usize) {
        (self.scope.mark(), self.inner_bound_stack.len())
    }

    fn pop_scope_and_bound(&mut self, mark: (usize, usize)) {
        self.scope.pop_to(mark.0);
        self.inner_bound_stack.truncate(mark.1);
    }

    fn check_assignment_target_mutates_param(&mut self, target: &AssignmentTarget<'a>) {
        let mut lhs = FxHashSet::default();
        collect_assignment_target_idents(target, &mut lhs);
        for name in lhs {
            if self.param_index.contains_key(name) && !self.scope.is_shadowed(name) {
                self.unsafe_body = true;
            }
        }
    }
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
        // Reject mutating parameters inside an inlined expression (including destructuring!)
        self.check_assignment_target_mutates_param(&it.left);
        self.saw_effect_or_read = true;
        walk::walk_assignment_expression(self, it);
    }
    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &it.argument {
            let name = id.name.as_str();
            if self.param_index.contains_key(name) && !self.scope.is_shadowed(name) {
                self.unsafe_body = true;
            }
        }
        self.saw_effect_or_read = true;
        walk::walk_update_expression(self, it);
    }
    fn visit_binary_expression(&mut self, it: &oxc_ast::ast::BinaryExpression<'a>) {
        self.visit_expression(&it.left);
        self.visit_expression(&it.right);
        self.saw_effect_or_read = true;
    }
    fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
        if matches!(it.operator, UnaryOperator::Delete) {
            self.saw_effect_or_read = true;
        }
        self.visit_expression(&it.argument);
        self.saw_effect_or_read = true;
    }
    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        self.visit_expression(&it.object);
        self.saw_effect_or_read = true;
    }
    fn visit_computed_member_expression(
        &mut self,
        it: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        self.visit_expression(&it.object);
        self.visit_expression(&it.expression);
        self.saw_effect_or_read = true;
    }
    fn visit_private_field_expression(&mut self, it: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        self.saw_effect_or_read = true;
        walk::walk_private_field_expression(self, it);
    }
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.visit_expression(&it.callee);
        for arg in &it.arguments {
            self.visit_argument(arg);
        }
        self.saw_effect_or_read = true;
    }
    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        self.visit_expression(&it.callee);
        for arg in &it.arguments {
            self.visit_argument(arg);
        }
        self.saw_effect_or_read = true;
    }
    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        self.saw_effect_or_read = true;
        walk::walk_tagged_template_expression(self, it);
    }
    fn visit_template_literal(&mut self, it: &oxc_ast::ast::TemplateLiteral<'a>) {
        for expr in &it.expressions {
            self.visit_expression(expr);
            self.saw_effect_or_read = true;
        }
    }
    fn visit_sequence_expression(&mut self, it: &oxc_ast::ast::SequenceExpression<'a>) {
        for expr in &it.expressions {
            self.visit_expression(expr);
            self.saw_effect_or_read = true;
        }
    }
    fn visit_array_expression(&mut self, it: &oxc_ast::ast::ArrayExpression<'a>) {
        for el in &it.elements {
            match el {
                oxc_ast::ast::ArrayExpressionElement::SpreadElement(sp) => {
                    self.saw_effect_or_read = true;
                    self.visit_expression(&sp.argument);
                    self.saw_effect_or_read = true;
                }
                _ => {
                    if let Some(expr) = el.as_expression() {
                        self.visit_expression(expr);
                    }
                }
            }
        }
        self.saw_effect_or_read = true;
    }
    fn visit_object_expression(&mut self, it: &oxc_ast::ast::ObjectExpression<'a>) {
        for prop in &it.properties {
            match prop {
                oxc_ast::ast::ObjectPropertyKind::SpreadProperty(sp) => {
                    self.saw_effect_or_read = true;
                    self.visit_expression(&sp.argument);
                    self.saw_effect_or_read = true;
                }
                oxc_ast::ast::ObjectPropertyKind::ObjectProperty(op) => {
                    self.visit_object_property(op);
                }
                oxc_ast::ast::ObjectPropertyKind::MethodProperty(mp) => {
                    self.saw_effect_or_read = true;
                    self.visit_object_method_property(mp);
                }
            }
        }
        self.saw_effect_or_read = true;
    }
    fn visit_conditional_expression(&mut self, it: &oxc_ast::ast::ConditionalExpression<'a>) {
        self.visit_expression(&it.test);
        self.saw_effect_or_read = true;
        self.conditional_depth += 1;
        self.visit_expression(&it.consequent);
        self.visit_expression(&it.alternate);
        self.conditional_depth -= 1;
    }
    fn visit_logical_expression(&mut self, it: &oxc_ast::ast::LogicalExpression<'a>) {
        self.visit_expression(&it.left);
        self.saw_effect_or_read = true;
        self.conditional_depth += 1;
        self.visit_expression(&it.right);
        self.conditional_depth -= 1;
    }
    fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
        // Shorthand `{ a }` where `a` is a param needs key preservation (`a: <arg>`), reject for simplicity
        if prop.shorthand
            && let Expression::Identifier(id) = &prop.value
                && self.param_index.contains_key(id.name.as_str())
                    && !self.scope.is_shadowed(id.name.as_str())
                {
                    self.unsafe_body = true;
                    return;
                }
        if prop.key.is_expression()
            && let Some(ke) = prop.key.as_expression() {
                self.visit_expression(ke);
                self.saw_effect_or_read = true;
            }
        self.visit_expression(&prop.value);
    }
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.saw_effect_or_read = true;
        self.conditional_depth += 1;
        self.closure_depth += 1;
        self.non_arrow_fn_depth += 1;
        let mark = self.mark_scope_and_bound();
        if let Some(id) = &func.id {
            self.push_inner_name(id.name.as_str());
        }
        for p in &func.params.items {
            self.push_inner_pat(&p.pattern);
        }
        if let Some(r) = &func.params.rest {
            self.push_inner_pat(&r.rest.argument);
        }
        walk::walk_function(self, func, flags);
        self.pop_scope_and_bound(mark);
        self.non_arrow_fn_depth -= 1;
        self.closure_depth -= 1;
        self.conditional_depth -= 1;
    }
    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.saw_effect_or_read = true;
        self.conditional_depth += 1;
        self.closure_depth += 1;
        let mark = self.mark_scope_and_bound();
        for p in &arrow.params.items {
            self.push_inner_pat(&p.pattern);
        }
        if let Some(r) = &arrow.params.rest {
            self.push_inner_pat(&r.rest.argument);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.pop_scope_and_bound(mark);
        self.closure_depth -= 1;
        self.conditional_depth -= 1;
    }
    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.mark_scope_and_bound();
        self.push_inner_stmts(&body.statements);
        walk::walk_function_body(self, body);
        self.pop_scope_and_bound(mark);
    }
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.mark_scope_and_bound();
        self.push_inner_stmts(&block.body);
        walk::walk_block_statement(self, block);
        self.pop_scope_and_bound(mark);
    }
    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.mark_scope_and_bound();
        if let Some(param) = &clause.param {
            self.push_inner_pat(&param.pattern);
        }
        walk::walk_catch_clause(self, clause);
        self.pop_scope_and_bound(mark);
    }
    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.mark_scope_and_bound();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                self.push_inner_pat(&d.id);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.pop_scope_and_bound(mark);
    }
    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.mark_scope_and_bound();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                self.push_inner_pat(&d.id);
            }
        } else if let Some(at) = stmt.left.as_assignment_target() {
            self.check_assignment_target_mutates_param(at);
        }
        walk::walk_for_in_statement(self, stmt);
        self.pop_scope_and_bound(mark);
    }
    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.mark_scope_and_bound();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                self.push_inner_pat(&d.id);
            }
        } else if let Some(at) = stmt.left.as_assignment_target() {
            self.check_assignment_target_mutates_param(at);
        }
        walk::walk_for_of_statement(self, stmt);
        self.pop_scope_and_bound(mark);
    }
    fn visit_class(&mut self, cls: &oxc_ast::ast::Class<'a>) {
        self.saw_effect_or_read = true;
        let mark = self.mark_scope_and_bound();
        if let Some(id) = &cls.id {
            self.push_inner_name(id.name.as_str());
        }
        walk::walk_class(self, cls);
        self.pop_scope_and_bound(mark);
    }
    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        let mark = self.mark_scope_and_bound();
        for case in &stmt.cases {
            self.push_inner_stmts(&case.consequent);
        }
        walk::walk_switch_statement(self, stmt);
        self.pop_scope_and_bound(mark);
    }
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if name == "arguments" || name == "eval" || name == self.fn_name {
            self.unsafe_body = true;
            return;
        }
        if self.scope.is_shadowed(name) {
            self.saw_effect_or_read = true;
            return;
        }
        if let Some(&pidx) = self.param_index.get(name) {
            if self.conditional_depth > 0 {
                self.param_in_conditional[pidx] = true;
            }
            if self.closure_depth > 0 {
                self.param_in_closure[pidx] = true;
            }
            if self.non_arrow_fn_depth > 0 {
                self.param_in_non_arrow_fn[pidx] = true;
            }
            if self.saw_effect_or_read {
                self.param_has_prior_effect[pidx] = true;
            }
            for &bound in &self.inner_bound_stack {
                self.param_inner_bindings[pidx].insert(bound.to_string());
            }
            let rel_start = it.span.start as usize - self.body_start;
            let rel_end = it.span.end as usize - self.body_start;
            if self.param_first_use_pos[pidx].is_none() {
                self.param_first_use_pos[pidx] = Some(rel_start);
            }
            self.use_counts[pidx] += 1;
            self.use_spans.push((rel_start, rel_end, pidx));
        } else {
            self.free_vars.insert(name.to_string());
            self.saw_effect_or_read = true;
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

    let nparams = param_names.len();
    let mut analyzer = BodyAnalyzer {
        fn_name,
        param_index,
        scope: ScopeStack::new(),
        inner_bound_stack: Vec::new(),
        body_start,
        use_spans: Vec::new(),
        use_counts: vec![0; nparams],
        param_first_use_pos: vec![None; nparams],
        param_inner_bindings: vec![FxHashSet::default(); nparams],
        param_in_closure: vec![false; nparams],
        param_in_non_arrow_fn: vec![false; nparams],
        param_in_conditional: vec![false; nparams],
        param_has_prior_effect: vec![false; nparams],
        free_vars: FxHashSet::default(),
        conditional_depth: 0,
        closure_depth: 0,
        non_arrow_fn_depth: 0,
        saw_effect_or_read: false,
        unsafe_body: false,
    };
    analyzer.visit_expression(body_expr);
    if analyzer.unsafe_body {
        return None;
    }

    Some(InlineCandidate {
        params: param_names,
        body_src,
        body_start,
        param_use_spans: analyzer.use_spans,
        param_use_counts: analyzer.use_counts,
        param_first_use_pos: analyzer.param_first_use_pos,
        param_inner_bindings: analyzer.param_inner_bindings,
        param_in_closure: analyzer.param_in_closure,
        param_in_non_arrow_fn: analyzer.param_in_non_arrow_fn,
        param_in_conditional: analyzer.param_in_conditional,
        param_has_prior_effect: analyzer.param_has_prior_effect,
        free_vars: analyzer.free_vars,
    })
}

fn collect_inline_candidates<'a>(
    program: &'a Program<'a>,
    source: &str,
    reassigned: &FxHashSet<&'a str>,
) -> FxHashMap<String, InlineCandidate> {
    let mut decl_counts: FxHashMap<String, usize> = FxHashMap::default();
    let mut candidates: FxHashMap<String, InlineCandidate> = FxHashMap::default();

    let mut top_names = Vec::new();
    collect_stmt_decls_into(&program.body, &mut top_names);
    for n in top_names {
        *decl_counts.entry(n.to_string()).or_insert(0) += 1;
    }

    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    let name = id.name.as_str();
                    if !f.r#async && !f.generator
                        && let Some(body) = &f.body
                            && !body.statements.is_empty()
                                && body.statements[1..].iter().all(|s| !has_hoisted_decl_in_stmt(s))
                                && let Statement::ReturnStatement(ret) = &body.statements[0]
                                    && let Some(expr) = &ret.argument
                                        && let Some(c) =
                                            analyze_candidate(name, &f.params, expr, source)
                                        {
                                            candidates.insert(name.to_string(), c);
                                        }
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                        let name = id.name.as_str();
                        if vd.kind != VariableDeclarationKind::Const {
                            continue;
                        }
                        let Some(init) = &d.init else { continue };
                        match unwrap_parens(init) {
                            Expression::ArrowFunctionExpression(a) if !a.r#async => {
                                if let Some(expr) = a.body.as_expression()
                                    && let Some(c) =
                                        analyze_candidate(name, &a.params, expr, source)
                                    {
                                        candidates.insert(name.to_string(), c);
                                    }
                            }
                            Expression::FunctionExpression(f) if !f.r#async && !f.generator => {
                                if let Some(body) = &f.body
                                    && !body.statements.is_empty()
                                        && body.statements[1..].iter().all(|s| !has_hoisted_decl_in_stmt(s))
                                        && let Statement::ReturnStatement(ret) =
                                            &body.statements[0]
                                            && let Some(expr) = &ret.argument
                                                && let Some(c) =
                                                    analyze_candidate(name, &f.params, expr, source)
                                                {
                                                    candidates.insert(name.to_string(), c);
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
        collect_assignment_target_idents(&it.left, &mut self.names);
        walk::walk_assignment_expression(self, it);
    }
    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &it.argument {
            self.names.insert(id.name.as_str());
        }
        walk::walk_update_expression(self, it);
    }
    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        if let Some(at) = it.left.as_assignment_target() {
            collect_assignment_target_idents(at, &mut self.names);
        }
        walk::walk_for_in_statement(self, it);
    }
    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        if let Some(at) = it.left.as_assignment_target() {
            collect_assignment_target_idents(at, &mut self.names);
        }
        walk::walk_for_of_statement(self, it);
    }
}

fn collect_reassigned<'a>(program: &'a Program<'a>) -> FxHashSet<&'a str> {
    let mut s = ReassignScan {
        names: FxHashSet::default(),
    };
    s.visit_program(program);
    s.names
}

fn is_pure_literal_arg(expr: &Expression<'_>, scope: &ScopeStack<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            matches!(name, "undefined" | "NaN" | "Infinity") && !scope.is_shadowed(name)
        }
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::UnaryNegation | UnaryOperator::LogicalNot => {
                is_pure_literal_arg(&u.argument, scope)
            }
            UnaryOperator::UnaryPlus => {
                !matches!(unwrap_parens(&u.argument), Expression::BigIntLiteral(_))
                    && is_pure_literal_arg(&u.argument, scope)
            }
            _ => false,
        },
        _ => false,
    }
}

struct ArgFreeIdentScan<'a> {
    scope: ScopeStack<'a>,
    free_idents: FxHashSet<&'a str>,
    has_this_super_args: bool,
    has_await_yield: bool,
}

impl<'a> Visit<'a> for ArgFreeIdentScan<'a> {
    fn visit_this_expression(&mut self, _it: &oxc_ast::ast::ThisExpression) {
        self.has_this_super_args = true;
    }
    fn visit_super(&mut self, _it: &oxc_ast::ast::Super) {
        self.has_this_super_args = true;
    }
    fn visit_await_expression(&mut self, it: &oxc_ast::ast::AwaitExpression<'a>) {
        self.has_await_yield = true;
        walk::walk_await_expression(self, it);
    }
    fn visit_yield_expression(&mut self, it: &oxc_ast::ast::YieldExpression<'a>) {
        self.has_await_yield = true;
        walk::walk_yield_expression(self, it);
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
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if name == "arguments" {
            self.has_this_super_args = true;
        }
        if !self.scope.is_shadowed(name) {
            self.free_idents.insert(name);
        }
    }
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
            self.scope.push_if(id.name.as_str(), pred);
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
    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let cands = self.candidates;
        let pred = |n: &str| cands.contains_key(n);
        if let Some(param) = &clause.param {
            push_binding_names_filtered(&param.pattern, &mut self.scope, &pred);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }
    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        let cands = self.candidates;
        let pred = |n: &str| cands.contains_key(n);
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }
    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        let cands = self.candidates;
        let pred = |n: &str| cands.contains_key(n);
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }
    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        let cands = self.candidates;
        let pred = |n: &str| cands.contains_key(n);
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }
}

struct ConstBindingEntry<'a> {
    name: &'a str,
    is_const: bool,
    fn_depth: usize,
}

struct CallInliner<'a, 'c> {
    origins: &'c mut crate::sourcemap::EditOrigins,
    source: &'a str,
    candidates: &'c FxHashMap<String, InlineCandidate>,
    allowed: &'c FxHashSet<String>,
    reassigned: &'c FxHashSet<&'a str>,
    scope: ScopeStack<'a>,
    const_stack: Vec<ConstBindingEntry<'a>>,
    fn_depth: usize,
    in_hoisted_fn_decl: bool,
    edits: Vec<TextEdit>,
    compiled_sites: usize,
}

impl<'a> CallInliner<'a, '_> {
    fn push_binding_status(&mut self, name: &'a str, is_const: bool) {
        self.const_stack.push(ConstBindingEntry {
            name,
            is_const,
            fn_depth: self.fn_depth,
        });
    }

    fn push_pat_mutable(&mut self, pat: &BindingPattern<'a>) {
        let mut names = Vec::new();
        collect_binding_names_into(pat, &mut names);
        for n in names {
            self.scope.push(n);
            self.push_binding_status(n, false);
        }
    }

    fn push_stmt_decls_mutable(&mut self, stmts: &[Statement<'a>], push_to_scope: bool) {
        let mut names = Vec::new();
        collect_stmt_decls_into(stmts, &mut names);
        for n in names {
            if push_to_scope {
                self.scope.push(n);
            }
            self.push_binding_status(n, false);
        }
    }

    fn mark_initialized_consts_from_stmt(&mut self, stmt: &Statement<'a>) {
        let vd = match stmt {
            Statement::VariableDeclaration(vd) => Some(vd.as_ref()),
            Statement::ExportDeclaration(ed) => match &ed.declaration {
                Declaration::VariableDeclaration(vd) => Some(vd.as_ref()),
                _ => None,
            },
            _ => None,
        };
        if let Some(vd) = vd
            && vd.kind == VariableDeclarationKind::Const {
                let mut names = Vec::new();
                for d in &vd.declarations {
                    collect_binding_names_into(&d.id, &mut names);
                }
                for n in names {
                    if !self.reassigned.contains(n) {
                        self.push_binding_status(n, true);
                    }
                }
            }
    }

    fn is_proven_immutable_const(&self, name: &str) -> bool {
        if self.reassigned.contains(name) {
            return false;
        }
        for entry in self.const_stack.iter().rev() {
            if entry.name == name {
                if !entry.is_const {
                    return false;
                }
                // Same function/block (declared earlier) is guaranteed initialized.
                // Outer-scope consts are guaranteed initialized when not inside a hoisted
                // FunctionDeclaration (which could have been called before the outer const ran).
                return entry.fn_depth == self.fn_depth || !self.in_hoisted_fn_decl;
            }
        }
        false
    }
}

impl<'a> Visit<'a> for CallInliner<'a, '_> {
    fn visit_program(&mut self, program: &Program<'a>) {
        let const_mark = self.const_stack.len();
        // Do not push top-level bindings onto `self.scope` (so free vars referencing top-level
        // bindings are not treated as shadowed at top-level), but DO track them in `const_stack`.
        self.push_stmt_decls_mutable(&program.body, false);
        for stmt in &program.body {
            self.visit_statement(stmt);
            self.mark_initialized_consts_from_stmt(stmt);
        }
        self.const_stack.truncate(const_mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && let Expression::Identifier(id) = unwrap_parens(&call.callee) {
                let name = id.name.as_str();
                if self.allowed.contains(name) && !self.scope.is_shadowed(name)
                    && let Some(cand) = self.candidates.get(name)
                        && self.try_inline_call(call, cand) {
                            return;
                        }
            }
        walk::walk_call_expression(self, call);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        let prev_hoisted = self.in_hoisted_fn_decl;
        self.fn_depth += 1;
        if func.is_declaration() {
            self.in_hoisted_fn_decl = true;
        }
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
            self.push_binding_status(id.name.as_str(), false);
        }
        for p in &func.params.items {
            self.push_pat_mutable(&p.pattern);
        }
        if let Some(r) = &func.params.rest {
            self.push_pat_mutable(&r.rest.argument);
        }
        walk::walk_function(self, func, flags);
        self.in_hoisted_fn_decl = prev_hoisted;
        self.fn_depth -= 1;
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        self.fn_depth += 1;
        for p in &arrow.params.items {
            self.push_pat_mutable(&p.pattern);
        }
        if let Some(r) = &arrow.params.rest {
            self.push_pat_mutable(&r.rest.argument);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.fn_depth -= 1;
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        self.push_stmt_decls_mutable(&body.statements, true);
        for stmt in &body.statements {
            self.visit_statement(stmt);
            self.mark_initialized_consts_from_stmt(stmt);
        }
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        self.push_stmt_decls_mutable(&block.body, true);
        for stmt in &block.body {
            self.visit_statement(stmt);
            self.mark_initialized_consts_from_stmt(stmt);
        }
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        if let Some(param) = &clause.param {
            self.push_pat_mutable(&param.pattern);
        }
        walk::walk_catch_clause(self, clause);
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                self.push_pat_mutable(&d.id);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                self.push_pat_mutable(&d.id);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                self.push_pat_mutable(&d.id);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        for case in &stmt.cases {
            self.push_stmt_decls_mutable(&case.consequent, true);
        }
        walk::walk_switch_statement(self, stmt);
        self.const_stack.truncate(const_mark);
        self.scope.pop_to(mark);
    }

    fn visit_class(&mut self, cls: &oxc_ast::ast::Class<'a>) {
        let mark = self.scope.mark();
        let const_mark = self.const_stack.len();
        if let Some(id) = &cls.id {
            self.scope.push(id.name.as_str());
            self.push_binding_status(id.name.as_str(), false);
        }
        walk::walk_class(self, cls);
        self.const_stack.truncate(const_mark);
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
        let mut last_non_immune_pos: Option<usize> = None;

        for (i, arg) in call.arguments.iter().enumerate() {
            let Some(expr) = arg.as_expression() else {
                return false;
            };

            // R12-1 (Variable Capture): reject whenever ANY free identifier in the argument
            // expression is bound by an enclosing inner scope on the substitution path, or when
            // `this`/`super`/`arguments`/`await`/`yield` would cross a closure boundary.
            if !cand.param_inner_bindings[i].is_empty() || cand.param_in_closure[i] {
                let mut scan = ArgFreeIdentScan {
                    scope: ScopeStack::new(),
                    free_idents: FxHashSet::default(),
                    has_this_super_args: false,
                    has_await_yield: false,
                };
                scan.visit_expression(expr);
                if scan
                    .free_idents
                    .iter()
                    .any(|&fv| cand.param_inner_bindings[i].contains(fv))
                {
                    return false;
                }
                if cand.param_in_non_arrow_fn[i] && scan.has_this_super_args {
                    return false;
                }
                if cand.param_in_closure[i] && scan.has_await_yield {
                    return false;
                }
            }

            // R12-3: Bare identifiers are NOT pure atomic across calls/effects unless proven
            // to be an initialized immutable `const` binding!
            let is_const_ident = match unwrap_parens(expr) {
                Expression::Identifier(id) => self.is_proven_immutable_const(id.name.as_str()),
                _ => false,
            };
            let is_effect_immune = is_pure_literal_arg(expr, &self.scope) || is_const_ident;

            // R12-4: NEVER substitute a non-`const` identifier or impure expression into a
            // nested closure/arrow/function body!
            if cand.param_in_closure[i] && !is_effect_immune {
                return false;
            }

            // R12-2 & R12-3: Any non-effect-immune arg MUST be evaluated exactly once,
            // unconditionally, with ZERO prior effects/reads before it in body evaluation order,
            // and in strict left-to-right order relative to all other non-effect-immune args!
            if !is_effect_immune {
                if cand.param_use_counts[i] != 1
                    || cand.param_in_conditional[i]
                    || cand.param_has_prior_effect[i]
                {
                    return false;
                }
                let Some(use_pos) = cand.param_first_use_pos[i] else {
                    return false;
                };
                if let Some(prev_pos) = last_non_immune_pos
                    && use_pos <= prev_pos {
                        return false;
                    }
                last_non_immune_pos = Some(use_pos);
            }

            arg_exprs.push(expr);
        }

        // Apply parameter substitutions into `cand.body_src`
        let mut sub_edits: Vec<TextEdit> = Vec::with_capacity(cand.param_use_spans.len());
        let mut arguments = FxHashMap::default();
        for &(rel_s, rel_e, pidx) in &cand.param_use_spans {
            let arg_expr = arg_exprs[pidx];
            let asp = arg_expr.span();
            let arg_src = &self.source[asp.start as usize..asp.end as usize];
            // Audit #17 P0.3 (`inline`): argument evaluation calls `GetValue`, stripping any
            // Reference Record! Substituting `o.x` into `x()` as `(o.x)()` would falsely bind
            // `this = o` instead of `undefined` (and `eval` would become direct eval).
            let needs_deref = matches!(
                unwrap_parens(arg_expr),
                Expression::StaticMemberExpression(_)
                    | Expression::ComputedMemberExpression(_)
                    | Expression::PrivateFieldExpression(_)
            ) || matches!(unwrap_parens(arg_expr), Expression::Identifier(id) if id.name == "eval");
            let repl = if needs_deref {
                format!("(0,{arg_src})")
            } else {
                format!("({arg_src})")
            };
            if self.origins.enabled() {
                let prefix = if needs_deref { "(0," } else { "(" };
                arguments.insert(rel_s, (prefix.len(), asp.start as usize..asp.end as usize));
            }
            sub_edits.push(TextEdit::new(rel_s, rel_e, repl));
        }
        // Keep the callee's spelling and the caller's substituted expressions
        // distinct even when they originate in different TypeScript files.
        let call_site = (call.span.start as usize, call.span.end as usize);
        self.origins.body(
            call_site,
            1, // opening parenthesis
            cand.body_start..cand.body_start + cand.body_src.len(),
            &sub_edits,
            |origins, at, change| {
                let (prefix, span) = &arguments[&change.start];
                origins.copy(call_site, at + prefix, span.clone());
            },
        );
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
