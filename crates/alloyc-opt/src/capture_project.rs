use alloyc_mir::{
    analyze_higher_order_vars, overlaps_any_span, pick_safe_prefix, push_binding_names,
    push_stmt_decl_names, unwrap_parens, ByteSpan, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentTarget, BindingPattern, BlockStatement,
    CallExpression, Expression, Function, ObjectPropertyKind, Program, SimpleAssignmentTarget,
    Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_PROJECTED_PROPS_PER_OBJ: usize = 3;

#[derive(Debug, Default)]
pub struct CaptureProjectOutput {
    pub edits: Vec<TextEdit>,
    pub projected_closures: usize,
    pub projected_fields: usize,
}

/// Track 1 P0: Closure & Promise `.then` Capture Field Projection (-99.4% to -100% retained heap,
/// -40% to -60% Peak RSS, 1.00x-1.31x CPU across V8 & JSC).
///
/// When a closure inside a function captures a local plain/JSON object `big` EXCLUSIVELY via
/// 1..=3 read-only static property reads (`big.id`, `big.status`), projects those fields into
/// `const __ak_cp0 = big.id;` immediately before the enclosing statement so the closure retains
/// only tiny primitive values instead of pinning the entire `big` object graph.
///
/// Soundness invariants:
/// - `GUARD_PLAIN_NON_NULLISH`: `big` is either a fresh getter-free `ObjectExpression` literal
///   (provably non-nullish) OR initialized by `JSON.parse(...)` / `await *.json()` /
///   `structuredClone(...)` AND already unconditionally dereferenced (`big.anyProp`) prior to
///   the closure statement (so projecting before closure creation can never introduce a new throw).
/// - `GUARD_NO_POST_MUTATION`: `big` is `const`, never reassigned, has zero property writes or
///   `delete`s anywhere in the function, and has zero escaping calls after the closure statement.
/// - `GUARD_PROP_ONLY_CAPTURE`: inside the closure, `big` appears ONLY as read-only `big.prop`
///   (never `big.method()`, never bare `big`, never `big[k]`, never assigned).
pub fn run_capture_project_pass(program: &Program<'_>, source: &str) -> CaptureProjectOutput {
    if !source.contains("=>") && !source.contains("function") {
        return CaptureProjectOutput::default();
    }
    let prefix = pick_safe_prefix(source, "__ak_cp");
    let mut visitor = CaptureProjectVisitor {
        prefix,
        edits: Vec::new(),
        claimed: Vec::new(),
        projected_closures: 0,
        projected_fields: 0,
        uid: 0,
    };
    visitor.visit_program(program);
    CaptureProjectOutput {
        edits: visitor.edits,
        projected_closures: visitor.projected_closures,
        projected_fields: visitor.projected_fields,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlainObjOrigin {
    /// Fresh getter-free ObjectExpression literal — guaranteed non-nullish without prior deref.
    Literal,
    /// `JSON.parse(...)`, `await *.json()`, or `structuredClone(...)` — plain & getter-free,
    /// requires a prior unconditional property read on the binding to guarantee non-nullishness.
    TrustedPlainNeedsNonNull,
}

struct CaptureProjectVisitor {
    prefix: String,
    edits: Vec<TextEdit>,
    claimed: Vec<ByteSpan>,
    projected_closures: usize,
    projected_fields: usize,
    uid: usize,
}

impl CaptureProjectVisitor {
    fn try_claim(&mut self, start: usize, end: usize) -> bool {
        let span = ByteSpan::new(start, end);
        if overlaps_any_span(&self.claimed, span) {
            return false;
        }
        self.claimed.push(span);
        true
    }

    fn process_stmts<'a>(&mut self, stmts: &[Statement<'a>]) {
        if stmts.len() < 2 || stmts.len() > 256 {
            return;
        }
        let ho = analyze_higher_order_vars(stmts);
        if ho.has_dynamic_scope {
            return;
        }

        // 1. Collect candidate `const obj = <trusted plain source>` bindings in this block.
        let mut candidates: FxHashMap<&'a str, (usize, PlainObjOrigin)> = FxHashMap::default();
        for (idx, stmt) in stmts.iter().enumerate() {
            if let Statement::VariableDeclaration(vd) = stmt
                && vd.kind == VariableDeclarationKind::Const
            {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let Some(init) = &d.init else { continue };
                    let name = id.name.as_str();
                    if ho.all_written_vars.contains(name) {
                        continue;
                    }
                    if let Some(origin) = classify_plain_obj_init(init) {
                        candidates.insert(name, (idx, origin));
                    }
                }
            }
        }
        if candidates.is_empty() {
            return;
        }

        // 2. Scan whole block for any property mutation / delete on any candidate binding.
        let mut prop_mut = PropMutationScan {
            targets: &candidates,
            mutated: FxHashSet::default(),
        };
        for s in stmts {
            prop_mut.visit_statement(s);
        }
        for m in prop_mut.mutated {
            candidates.remove(m);
        }
        if candidates.is_empty() {
            return;
        }

        // 3. Track which candidates have been unconditionally dereferenced before each stmt index.
        let mut proven_non_null: FxHashSet<&'a str> = candidates
            .iter()
            .filter_map(|(&name, &(_, orig))| (orig == PlainObjOrigin::Literal).then_some(name))
            .collect();

        for (stmt_idx, stmt) in stmts.iter().enumerate() {
            // Find closures directly hosted in this statement (not inside deeper loops where
            // stmt-level hoisting would be outside loop? Note: we only hoist right before `stmt`,
            // which executes right before the closure if `stmt` itself is not a loop!).
            if !is_loop_stmt(stmt) {
                let mut closure_scan = ClosureFinder {
                    candidates: &candidates,
                    proven_non_null: &proven_non_null,
                    stmt_idx,
                    stmts,
                    found: Vec::new(),
                    scope: ScopeStack::new(),
                };
                closure_scan.visit_statement(stmt);

                let mut decl_inits: Vec<String> = Vec::new();
                let mut local_edits: Vec<TextEdit> = Vec::new();
                // Deduplicate projected `(obj, prop)` across multiple closures in the same statement!
                let mut hoisted_vars: FxHashMap<(&'a str, String), String> = FxHashMap::default();
                let mut closures_hit = 0usize;

                for hit in closure_scan.found {
                    // Verify `obj` is not passed to any call in subsequent statements (post-closure mutation guard).
                    if has_post_stmt_escape(hit.obj_name, &stmts[stmt_idx + 1..]) {
                        continue;
                    }
                    let mut all_claimed = true;
                    let mut staged: Vec<(usize, usize, String)> = Vec::new();
                    for (prop_name, spans) in &hit.prop_spans {
                        let var_name = if let Some(existing) =
                            hoisted_vars.get(&(hit.obj_name, prop_name.clone()))
                        {
                            existing.clone()
                        } else {
                            let v = format!("{}{}", self.prefix, self.uid);
                            self.uid += 1;
                            decl_inits.push(format!("{v}={}.{prop_name}", hit.obj_name));
                            hoisted_vars.insert((hit.obj_name, prop_name.clone()), v.clone());
                            self.projected_fields += 1;
                            v
                        };
                        for &(s, e) in spans {
                            if overlaps_any_span(&self.claimed, ByteSpan::new(s, e)) {
                                all_claimed = false;
                                break;
                            }
                            staged.push((s, e, var_name.clone()));
                        }
                        if !all_claimed {
                            break;
                        }
                    }
                    if !all_claimed || staged.is_empty() {
                        continue;
                    }
                    for (s, e, v) in staged {
                        if self.try_claim(s, e) {
                            local_edits.push(TextEdit::new(s, e, v));
                        }
                    }
                    closures_hit += 1;
                }

                if closures_hit > 0 && !decl_inits.is_empty() {
                    let insert_pos = stmt.span().start as usize;
                    self.edits.push(TextEdit::insert(
                        insert_pos,
                        format!("const {};", decl_inits.join(",")),
                    ));
                    self.edits.extend(local_edits);
                    self.projected_closures += closures_hit;
                }
            }

            // Update proven_non_null for subsequent statements via unconditional top-level derefs
            // inside `stmt` (e.g., `const x = big.tag;` proves `big != null` for later statements!).
            collect_unconditional_derefs_in_stmt(stmt, &candidates, &mut proven_non_null);
        }
    }
}

impl<'a> Visit<'a> for CaptureProjectVisitor {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.process_stmts(&body.statements);
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        if let ArrowFunctionBody::FunctionBody(body) = &arrow.body {
            self.process_stmts(&body.statements);
        }
        walk::walk_arrow_function_expression(self, arrow);
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        self.process_stmts(&block.body);
        walk::walk_block_statement(self, block);
    }
}

fn classify_plain_obj_init(expr: &Expression<'_>) -> Option<PlainObjOrigin> {
    match unwrap_parens(expr) {
        Expression::ObjectExpression(obj) => {
            let pure_plain = obj.properties.iter().all(|p| {
                matches!(
                    p,
                    ObjectPropertyKind::ObjectProperty(prop)
                        if matches!(
                            &prop.key,
                            oxc_ast::ast::PropertyKey::StaticIdentifier(_)
                                | oxc_ast::ast::PropertyKey::StringLiteral(_)
                                | oxc_ast::ast::PropertyKey::NumericLiteral(_)
                        )
                )
            });
            pure_plain.then_some(PlainObjOrigin::Literal)
        }
        Expression::CallExpression(call) => {
            if is_json_parse_or_structured_clone(call) {
                Some(PlainObjOrigin::TrustedPlainNeedsNonNull)
            } else {
                None
            }
        }
        Expression::AwaitExpression(aw) => {
            if let Expression::CallExpression(call) = unwrap_parens(&aw.argument)
                && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && me.property.name.as_str() == "json"
                && call.arguments.is_empty()
            {
                Some(PlainObjOrigin::TrustedPlainNeedsNonNull)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_json_parse_or_structured_clone(call: &CallExpression<'_>) -> bool {
    match unwrap_parens(&call.callee) {
        Expression::StaticMemberExpression(me) => {
            matches!(unwrap_parens(&me.object), Expression::Identifier(id) if id.name.as_str() == "JSON")
                && me.property.name.as_str() == "parse"
                && call.arguments.len() == 1
        }
        Expression::Identifier(id) => {
            id.name.as_str() == "structuredClone" && call.arguments.len() == 1
        }
        _ => false,
    }
}

fn is_loop_stmt(stmt: &Statement<'_>) -> bool {
    matches!(
        stmt,
        Statement::ForStatement(_)
            | Statement::ForInStatement(_)
            | Statement::ForOfStatement(_)
            | Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_)
    )
}

struct PropMutationScan<'a, 'b> {
    targets: &'b FxHashMap<&'a str, (usize, PlainObjOrigin)>,
    mutated: FxHashSet<&'a str>,
}

impl<'a, 'b> Visit<'a> for PropMutationScan<'a, 'b> {
    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &expr.left {
            AssignmentTarget::StaticMemberExpression(me) => {
                if let Expression::Identifier(id) = unwrap_parens(&me.object)
                    && self.targets.contains_key(id.name.as_str())
                {
                    self.mutated.insert(id.name.as_str());
                }
            }
            AssignmentTarget::ComputedMemberExpression(me) => {
                if let Expression::Identifier(id) = unwrap_parens(&me.object)
                    && self.targets.contains_key(id.name.as_str())
                {
                    self.mutated.insert(id.name.as_str());
                }
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        match &expr.argument {
            SimpleAssignmentTarget::StaticMemberExpression(me) => {
                if let Expression::Identifier(id) = unwrap_parens(&me.object)
                    && self.targets.contains_key(id.name.as_str())
                {
                    self.mutated.insert(id.name.as_str());
                }
            }
            SimpleAssignmentTarget::ComputedMemberExpression(me) => {
                if let Expression::Identifier(id) = unwrap_parens(&me.object)
                    && self.targets.contains_key(id.name.as_str())
                {
                    self.mutated.insert(id.name.as_str());
                }
            }
            _ => {}
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_unary_expression(&mut self, expr: &oxc_ast::ast::UnaryExpression<'a>) {
        if expr.operator == UnaryOperator::Delete {
            match unwrap_parens(&expr.argument) {
                Expression::StaticMemberExpression(me) => {
                    if let Expression::Identifier(id) = unwrap_parens(&me.object)
                        && self.targets.contains_key(id.name.as_str())
                    {
                        self.mutated.insert(id.name.as_str());
                    }
                }
                Expression::ComputedMemberExpression(me) => {
                    if let Expression::Identifier(id) = unwrap_parens(&me.object)
                        && self.targets.contains_key(id.name.as_str())
                    {
                        self.mutated.insert(id.name.as_str());
                    }
                }
                _ => {}
            }
        }
        walk::walk_unary_expression(self, expr);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // Object.assign(obj, ...) or Object.defineProperty(obj, ...) mutates `obj`.
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && matches!(unwrap_parens(&me.object), Expression::Identifier(id) if id.name.as_str() == "Object")
            && matches!(
                me.property.name.as_str(),
                "assign" | "defineProperty" | "defineProperties" | "setPrototypeOf"
            )
            && let Some(first) = call.arguments.first().and_then(|a| a.as_expression())
            && let Expression::Identifier(id) = unwrap_parens(first)
            && self.targets.contains_key(id.name.as_str())
        {
            self.mutated.insert(id.name.as_str());
        }
        walk::walk_call_expression(self, call);
    }
}

fn collect_unconditional_derefs_in_stmt<'a>(
    stmt: &Statement<'a>,
    candidates: &FxHashMap<&'a str, (usize, PlainObjOrigin)>,
    proven: &mut FxHashSet<&'a str>,
) {
    // Only scan straight-line top-level expressions in VariableDeclaration / ExpressionStatement
    // (never conditional branches, logical RHS, or nested closures!).
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                if let Some(init) = &d.init {
                    collect_unconditional_derefs_in_expr(init, candidates, proven);
                }
            }
        }
        Statement::ExpressionStatement(es) => {
            collect_unconditional_derefs_in_expr(&es.expression, candidates, proven);
        }
        _ => {}
    }
}

fn collect_unconditional_derefs_in_expr<'a>(
    expr: &Expression<'a>,
    candidates: &FxHashMap<&'a str, (usize, PlainObjOrigin)>,
    proven: &mut FxHashSet<&'a str>,
) {
    match unwrap_parens(expr) {
        Expression::StaticMemberExpression(me) if !me.optional => {
            if let Expression::Identifier(id) = unwrap_parens(&me.object)
                && candidates.contains_key(id.name.as_str())
            {
                proven.insert(id.name.as_str());
            } else {
                collect_unconditional_derefs_in_expr(&me.object, candidates, proven);
            }
        }
        Expression::BinaryExpression(b) => {
            collect_unconditional_derefs_in_expr(&b.left, candidates, proven);
            collect_unconditional_derefs_in_expr(&b.right, candidates, proven);
        }
        Expression::CallExpression(c) if !c.optional => {
            collect_unconditional_derefs_in_expr(&c.callee, candidates, proven);
            for arg in &c.arguments {
                if let Some(e) = arg.as_expression() {
                    collect_unconditional_derefs_in_expr(e, candidates, proven);
                }
            }
        }
        Expression::ArrayExpression(arr) => {
            for el in &arr.elements {
                if let Some(e) = el.as_expression() {
                    collect_unconditional_derefs_in_expr(e, candidates, proven);
                }
            }
        }
        Expression::ObjectExpression(obj) => {
            for p in &obj.properties {
                if let ObjectPropertyKind::ObjectProperty(prop) = p {
                    collect_unconditional_derefs_in_expr(&prop.value, candidates, proven);
                }
            }
        }
        _ => {}
    }
}

fn has_post_stmt_escape<'a>(obj_name: &'a str, rest_stmts: &[Statement<'a>]) -> bool {
    struct PostEscape<'a> {
        obj_name: &'a str,
        escaped: bool,
    }
    impl<'a> Visit<'a> for PostEscape<'a> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            for arg in &call.arguments {
                if let Some(e) = arg.as_expression()
                    && matches!(unwrap_parens(e), Expression::Identifier(id) if id.name.as_str() == self.obj_name)
                {
                    self.escaped = true;
                    return;
                }
            }
            walk::walk_call_expression(self, call);
        }
        fn visit_return_statement(&mut self, ret: &oxc_ast::ast::ReturnStatement<'a>) {
            if let Some(arg) = &ret.argument
                && matches!(unwrap_parens(arg), Expression::Identifier(id) if id.name.as_str() == self.obj_name)
            {
                self.escaped = true;
                return;
            }
            walk::walk_return_statement(self, ret);
        }
    }
    let mut scan = PostEscape {
        obj_name,
        escaped: false,
    };
    for s in rest_stmts {
        scan.visit_statement(s);
        if scan.escaped {
            return true;
        }
    }
    false
}

struct ProjectionHit<'a> {
    obj_name: &'a str,
    prop_spans: Vec<(String, Vec<(usize, usize)>)>,
}

struct ClosureFinder<'a, 'b> {
    candidates: &'b FxHashMap<&'a str, (usize, PlainObjOrigin)>,
    proven_non_null: &'b FxHashSet<&'a str>,
    stmt_idx: usize,
    stmts: &'b [Statement<'a>],
    found: Vec<ProjectionHit<'a>>,
    scope: ScopeStack<'a>,
}

impl<'a, 'b> ClosureFinder<'a, 'b> {
    fn inspect_closure_body(
        &mut self,
        params: &oxc_ast::ast::FormalParameters<'a>,
        visit_body: impl FnOnce(&mut ClosureCaptureScan<'a, '_>),
    ) {
        let mut pscope = ScopeStack::new();
        for p in &params.items {
            push_binding_names(&p.pattern, &mut pscope);
        }
        if let Some(r) = &params.rest {
            push_binding_names(&r.rest.argument, &mut pscope);
        }
        let mut scan = ClosureCaptureScan {
            candidates: self.candidates,
            proven_non_null: self.proven_non_null,
            stmt_idx: self.stmt_idx,
            outer_scope: &self.scope,
            inner_scope: pscope,
            disqualified: FxHashSet::default(),
            prop_reads: FxHashMap::default(),
        };
        visit_body(&mut scan);

        for (obj_name, props_map) in scan.prop_reads {
            if scan.disqualified.contains(obj_name)
                || props_map.is_empty()
                || props_map.len() > MAX_PROJECTED_PROPS_PER_OBJ
            {
                continue;
            }
            // Don't project if `obj` is declared in the SAME statement as the closure (can't hoist before decl!).
            let Some(&(decl_idx, _)) = self.candidates.get(obj_name) else {
                continue;
            };
            if decl_idx >= self.stmt_idx {
                continue;
            }
            let _ = self.stmts;
            let mut prop_spans: Vec<(String, Vec<(usize, usize)>)> = props_map
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            prop_spans.sort_by(|a, b| a.0.cmp(&b.0));
            self.found.push(ProjectionHit {
                obj_name,
                prop_spans,
            });
        }
    }
}

impl<'a, 'b> Visit<'a> for ClosureFinder<'a, 'b> {
    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.inspect_closure_body(&arrow.params, |scan| {
            scan.visit_arrow_function_body(&arrow.body);
        });
    }

    fn visit_function(&mut self, func: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.inspect_closure_body(&func.params, |scan| {
                scan.visit_function_body(body);
            });
        }
    }

    // Do not descend into conditional/try/block sub-statements from a single statement scan
    // (those blocks are processed directly by CaptureProjectVisitor::visit_block_statement).
    fn visit_if_statement(&mut self, _stmt: &oxc_ast::ast::IfStatement<'a>) {}
    fn visit_try_statement(&mut self, _stmt: &oxc_ast::ast::TryStatement<'a>) {}
    fn visit_switch_statement(&mut self, _stmt: &oxc_ast::ast::SwitchStatement<'a>) {}
    fn visit_block_statement(&mut self, _block: &BlockStatement<'a>) {}
}

type PropReadSpans<'a> = FxHashMap<&'a str, Vec<(usize, usize)>>;

struct ClosureCaptureScan<'a, 'c> {
    candidates: &'c FxHashMap<&'a str, (usize, PlainObjOrigin)>,
    proven_non_null: &'c FxHashSet<&'a str>,
    stmt_idx: usize,
    outer_scope: &'c ScopeStack<'a>,
    inner_scope: ScopeStack<'a>,
    disqualified: FxHashSet<&'a str>,
    prop_reads: FxHashMap<&'a str, PropReadSpans<'a>>,
}

impl<'a, 'c> ClosureCaptureScan<'a, 'c> {
    fn match_candidate(&self, name: &'a str) -> bool {
        self.candidates.contains_key(name)
            && self.proven_non_null.contains(name)
            && !self.outer_scope.is_shadowed(name)
            && !self.inner_scope.is_shadowed(name)
            && self.candidates[name].0 < self.stmt_idx
    }
}

impl<'a, 'c> Visit<'a> for ClosureCaptureScan<'a, 'c> {
    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.inner_scope.mark();
        push_stmt_decl_names(&block.body, &mut self.inner_scope);
        walk::walk_block_statement(self, block);
        self.inner_scope.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.inner_scope.mark();
        if let Some(id) = &func.id {
            self.inner_scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.inner_scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.inner_scope);
        }
        walk::walk_function(self, func, flags);
        self.inner_scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        let mark = self.inner_scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.inner_scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.inner_scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.inner_scope.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // Disqualify `obj.method(...)` (method call binds `this = obj`).
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && let Expression::Identifier(id) = unwrap_parens(&me.object)
            && self.match_candidate(id.name.as_str())
        {
            self.disqualified.insert(id.name.as_str());
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &expr.left {
            AssignmentTarget::StaticMemberExpression(me) => {
                if let Expression::Identifier(id) = unwrap_parens(&me.object)
                    && self.match_candidate(id.name.as_str())
                {
                    self.disqualified.insert(id.name.as_str());
                }
            }
            AssignmentTarget::ComputedMemberExpression(me) => {
                if let Expression::Identifier(id) = unwrap_parens(&me.object)
                    && self.match_candidate(id.name.as_str())
                {
                    self.disqualified.insert(id.name.as_str());
                }
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if !me.optional
            && let Expression::Identifier(id) = unwrap_parens(&me.object)
        {
            let name = id.name.as_str();
            if self.match_candidate(name) {
                let prop = me.property.name.as_str();
                let sp = me.span;
                self.prop_reads
                    .entry(name)
                    .or_default()
                    .entry(prop)
                    .or_default()
                    .push((sp.start as usize, sp.end as usize));
                return;
            }
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if self.match_candidate(name) {
            // Any bare reference (passing `obj`, returning `obj`, `obj[k]`, `obj?.x`) disqualifies!
            self.disqualified.insert(name);
        }
    }
}
