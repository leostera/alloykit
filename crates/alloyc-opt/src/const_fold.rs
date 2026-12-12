use alloyc_mir::{ConstPrim, ConstValue, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrayExpressionElement, AssignmentTarget, AssignmentTargetMaybeDefault,
    AssignmentTargetProperty, BindingPattern, CallExpression, ConditionalExpression, Expression,
    ForStatementInit, ForStatementLeft, IfStatement, ObjectPropertyKind, Program, PropertyKey,
    SimpleAssignmentTarget, Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct ConstFoldOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
}

/// Whole-program immutable `const` + unmutated single-decl top-level `var` lattice pass:
///   - Property/index folding (`APP_CONFIG.version` -> `"2.4.0"`)
///   - Dead `if` / ternary branch elimination (guarding hoisted `var`/`function` in untaken branches!)
///   - Static array `.includes(x)` unrolling (rejecting spread arguments!)
///   - Static object spread scalarization
pub fn run_const_fold_pass(program: &Program<'_>, source: &str) -> ConstFoldOutput {
    // 1. Collect all top-level decl counts, decl positions, and mutated / escaped identifiers
    let mut decl_counts: FxHashMap<String, usize> = FxHashMap::default();
    let mut var_decl_stmt_idx: FxHashMap<String, usize> = FxHashMap::default();
    let mut top_level_candidates: FxHashSet<String> = FxHashSet::default();

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        if let Statement::VariableDeclaration(vd) = stmt {
            let is_const_or_var =
                matches!(vd.kind, VariableDeclarationKind::Const | VariableDeclarationKind::Var);
            for d in &vd.declarations {
                let mut names = Vec::new();
                collect_binding_names(&d.id, &mut names);
                for n in names {
                    *decl_counts.entry(n.clone()).or_insert(0) += 1;
                    if is_const_or_var && matches!(&d.id, BindingPattern::BindingIdentifier(_)) {
                        top_level_candidates.insert(n.clone());
                        if vd.kind == VariableDeclarationKind::Var {
                            var_decl_stmt_idx.insert(n, stmt_idx);
                        }
                    }
                }
            }
        }
    }

    let mut mut_scan = MutationAndEscapeScan {
        candidates: &top_level_candidates,
        mutated: FxHashSet::default(),
        container_escaped: FxHashSet::default(),
        spread_roots: FxHashSet::default(),
        read_paths: FxHashMap::default(),
        includes_paths: FxHashMap::default(),
        scope: ScopeStack::new(),
        in_function: false,
        var_read_in_hoisted_fn: FxHashSet::default(),
        var_read_before_decl: FxHashSet::default(),
        var_decl_stmt_idx: &var_decl_stmt_idx,
        cur_stmt_idx: 0,
        first_call_stmt_idx: None,
    };

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        mut_scan.cur_stmt_idx = stmt_idx;
        mut_scan.visit_statement(stmt);
    }

    // 2. Build immutable static environment from top-level `const` and single-decl unmutated `var`
    let mut env: FxHashMap<String, ConstValue> = FxHashMap::default();
    let empty_shadow = ScopeStack::new();

    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if !matches!(vd.kind, VariableDeclarationKind::Const | VariableDeclarationKind::Var) {
            continue;
        }
        for d in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            let name = id.name.as_str();
            if decl_counts.get(name).copied().unwrap_or(0) != 1 {
                continue;
            }
            if mut_scan.mutated.contains(name) {
                continue;
            }
            // R10-7: Hoisted `var` read before its initializer (directly or via hoisted function called earlier)
            if vd.kind == VariableDeclarationKind::Var {
                let decl_idx = var_decl_stmt_idx.get(name).copied().unwrap_or(usize::MAX);
                let saw_call_before = mut_scan
                    .first_call_stmt_idx
                    .is_some_and(|first| first < decl_idx);
                if mut_scan.var_read_before_decl.contains(name)
                    || (mut_scan.var_read_in_hoisted_fn.contains(name) && saw_call_before)
                {
                    continue;
                }
            }
            let Some(init) = &d.init else { continue };
            if let Some(val) = eval_const_expr(init, &env, &empty_shadow) {
                if !matches!(val, ConstValue::Prim(_))
                    && is_container_escaped_or_aliased(name, &val, &mut_scan)
                {
                    continue;
                }
                env.insert(name.to_string(), val);
            }
        }
    }

    if env.is_empty() {
        return ConstFoldOutput {
            edits: Vec::new(),
            compiled_sites: 0,
        };
    }

    // 3. Fold property reads, dead branches, static .includes(), and object spreads
    let mut folder = Folder {
        source,
        env: &env,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        sites: 0,
        uid: 0,
    };
    folder.visit_program(program);

    ConstFoldOutput {
        edits: folder.edits,
        compiled_sites: folder.sites,
    }
}

fn collect_binding_names(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str().to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_names(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_binding_names(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_names(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_names(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_names(&a.left, out),
    }
}

fn collect_assignment_target_names(target: &AssignmentTarget<'_>, mutated: &mut FxHashSet<String>, escaped: &mut FxHashSet<String>) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => {
            mutated.insert(id.name.as_str().to_string());
        }
        AssignmentTarget::StaticMemberExpression(me) => {
            mark_root_escaped(&me.object, escaped);
        }
        AssignmentTarget::ComputedMemberExpression(me) => {
            mark_root_escaped(&me.object, escaped);
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for el in &arr.elements {
                if let Some(t) = el.as_assignment_target_maybe_default() {
                    match t {
                        AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
                            collect_assignment_target_names(&d.binding, mutated, escaped);
                        }
                        other => {
                            if let Some(at) = other.as_assignment_target() {
                                collect_assignment_target_names(at, mutated, escaped);
                            }
                        }
                    }
                }
            }
            if let Some(r) = &arr.rest {
                collect_assignment_target_names(&r.target, mutated, escaped);
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id) => {
                        mutated.insert(id.binding.name.as_str().to_string());
                    }
                    AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        match &p.binding {
                            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
                                collect_assignment_target_names(&d.binding, mutated, escaped);
                            }
                            other => {
                                if let Some(at) = other.as_assignment_target() {
                                    collect_assignment_target_names(at, mutated, escaped);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(r) = &obj.rest {
                collect_assignment_target_names(&r.target, mutated, escaped);
            }
        }
        _ => {}
    }
}

fn mark_root_escaped(expr: &Expression<'_>, escaped: &mut FxHashSet<String>) {
    let mut cur = unwrap_parens(expr);
    loop {
        match cur {
            Expression::Identifier(id) => {
                escaped.insert(id.name.as_str().to_string());
                return;
            }
            Expression::StaticMemberExpression(me) => cur = unwrap_parens(&me.object),
            Expression::ComputedMemberExpression(me) => cur = unwrap_parens(&me.object),
            Expression::ChainExpression(ce) => match &ce.expression {
                oxc_ast::ast::ChainElement::StaticMemberExpression(me) => {
                    cur = unwrap_parens(&me.object)
                }
                oxc_ast::ast::ChainElement::ComputedMemberExpression(me) => {
                    cur = unwrap_parens(&me.object)
                }
                oxc_ast::ast::ChainElement::CallExpression(call) => {
                    cur = unwrap_parens(&call.callee)
                }
                _ => return,
            },
            _ => return,
        }
    }
}

fn extract_static_member_chain<'a>(
    me: &'a oxc_ast::ast::StaticMemberExpression<'a>,
) -> Option<(&'a str, Vec<&'a str>)> {
    let mut rev_props = vec![me.property.name.as_str()];
    let mut cur = unwrap_parens(&me.object);
    loop {
        match cur {
            Expression::Identifier(id) => {
                rev_props.reverse();
                return Some((id.name.as_str(), rev_props));
            }
            Expression::StaticMemberExpression(inner) => {
                rev_props.push(inner.property.name.as_str());
                cur = unwrap_parens(&inner.object);
            }
            _ => return None,
        }
    }
}

fn extract_member_root_and_path<'a>(expr: &'a Expression<'a>) -> Option<(&'a str, Vec<&'a str>)> {
    match unwrap_parens(expr) {
        Expression::Identifier(id) => Some((id.name.as_str(), Vec::new())),
        Expression::StaticMemberExpression(me) => extract_static_member_chain(me),
        _ => None,
    }
}

fn resolve_const_path(val: &ConstValue, path: &[String]) -> Option<ConstValue> {
    let mut cur = val;
    for (i, seg) in path.iter().enumerate() {
        match cur {
            ConstValue::Obj(map) => {
                cur = map.get(seg.as_str())?;
            }
            ConstValue::Arr(arr) if seg == "length" && i + 1 == path.len() => {
                return Some(ConstValue::Prim(ConstPrim::Num(arr.len() as f64)));
            }
            _ => return None,
        }
    }
    Some(cur.clone())
}

fn val_contains_nested_container(val: &ConstValue) -> bool {
    match val {
        ConstValue::Prim(_) => false,
        ConstValue::Obj(map) => map
            .values()
            .any(|v| !matches!(v, ConstValue::Prim(_))),
        ConstValue::Arr(items) => items
            .iter()
            .any(|v| !matches!(v, ConstValue::Prim(_))),
    }
}

fn is_container_escaped_or_aliased(
    name: &str,
    val: &ConstValue,
    scan: &MutationAndEscapeScan<'_>,
) -> bool {
    if scan.container_escaped.contains(name) {
        return true;
    }
    if scan.spread_roots.contains(name) && val_contains_nested_container(val) {
        return true;
    }
    if let Some(paths) = scan.read_paths.get(name) {
        for path in paths {
            if path
                .iter()
                .any(|seg| matches!(seg.as_str(), "__proto__" | "prototype" | "constructor"))
            {
                return true;
            }
            if matches!(
                resolve_const_path(val, path),
                Some(ConstValue::Obj(_) | ConstValue::Arr(_))
            ) {
                return true;
            }
        }
    }
    if let Some(paths) = scan.includes_paths.get(name) {
        for path in paths {
            let safe_includes = match resolve_const_path(val, path) {
                Some(ConstValue::Arr(items)) => {
                    items.iter().all(|v| matches!(v, ConstValue::Prim(_)))
                }
                Some(ConstValue::Prim(ConstPrim::Str(_))) => true,
                _ => false,
            };
            if !safe_includes {
                return true;
            }
        }
    }
    false
}

/// R10-8: Check whether an untaken `if` branch contains any hoisted `var` or `function` declaration.
fn has_hoisted_var_or_func(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::VariableDeclaration(vd) => vd.kind == VariableDeclarationKind::Var,
        Statement::FunctionDeclaration(_) => true,
        Statement::BlockStatement(b) => b.body.iter().any(has_hoisted_var_or_func),
        Statement::IfStatement(i) => {
            has_hoisted_var_or_func(&i.consequent)
                || i.alternate.as_ref().is_some_and(has_hoisted_var_or_func)
        }
        Statement::ForStatement(f) => {
            matches!(&f.init, Some(ForStatementInit::VariableDeclaration(vd)) if vd.kind == VariableDeclarationKind::Var)
                || has_hoisted_var_or_func(&f.body)
        }
        Statement::ForInStatement(f) => {
            matches!(&f.left, ForStatementLeft::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Var)
                || has_hoisted_var_or_func(&f.body)
        }
        Statement::ForOfStatement(f) => {
            matches!(&f.left, ForStatementLeft::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Var)
                || has_hoisted_var_or_func(&f.body)
        }
        Statement::WhileStatement(w) => has_hoisted_var_or_func(&w.body),
        Statement::DoWhileStatement(d) => has_hoisted_var_or_func(&d.body),
        Statement::SwitchStatement(s) => s
            .cases
            .iter()
            .any(|c| c.consequent.iter().any(has_hoisted_var_or_func)),
        Statement::TryStatement(t) => {
            t.block.body.iter().any(has_hoisted_var_or_func)
                || t.handler
                    .as_ref()
                    .is_some_and(|h| h.body.body.iter().any(has_hoisted_var_or_func))
                || t.finalizer
                    .as_ref()
                    .is_some_and(|f| f.body.iter().any(has_hoisted_var_or_func))
        }
        Statement::LabeledStatement(l) => has_hoisted_var_or_func(&l.body),
        Statement::WithStatement(w) => has_hoisted_var_or_func(&w.body),
        _ => false,
    }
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

fn push_stmt_local_names_filtered<'a, F: Fn(&str) -> bool>(
    stmt: &Statement<'a>,
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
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

struct MutationAndEscapeScan<'a> {
    candidates: &'a FxHashSet<String>,
    mutated: FxHashSet<String>,
    container_escaped: FxHashSet<String>,
    spread_roots: FxHashSet<String>,
    read_paths: FxHashMap<String, Vec<Vec<String>>>,
    includes_paths: FxHashMap<String, Vec<Vec<String>>>,
    scope: ScopeStack<'a>,
    in_function: bool,
    var_read_in_hoisted_fn: FxHashSet<String>,
    var_read_before_decl: FxHashSet<String>,
    var_decl_stmt_idx: &'a FxHashMap<String, usize>,
    cur_stmt_idx: usize,
    first_call_stmt_idx: Option<usize>,
}

impl<'a> Visit<'a> for MutationAndEscapeScan<'a> {
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        let prev_fn = self.in_function;
        self.in_function = true;
        let pred = |n: &str| self.candidates.contains(n);
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), &pred);
        }
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
        self.in_function = prev_fn;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        let prev_fn = self.in_function;
        self.in_function = true;
        let pred = |n: &str| self.candidates.contains(n);
        for p in &arrow.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
        self.in_function = prev_fn;
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.candidates.contains(n);
        for s in &body.statements {
            push_stmt_local_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.candidates.contains(n);
        for s in &block.body {
            push_stmt_local_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_export_named_declaration(
        &mut self,
        decl: &oxc_ast::ast::ExportNamedDeclaration<'a>,
    ) {
        for spec in &decl.specifiers {
            let name = spec.local.name().as_str();
            if self.candidates.contains(name) && !self.scope.is_shadowed(name) {
                self.container_escaped.insert(name.to_string());
            }
        }
        walk::walk_export_named_declaration(self, decl);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        self.visit_expression(&stmt.discriminant);
        let mark = self.scope.mark();
        let pred = |n: &str| self.candidates.contains(n);
        for case in &stmt.cases {
            for s in &case.consequent {
                push_stmt_local_names_filtered(s, &mut self.scope, &pred);
            }
        }
        for case in &stmt.cases {
            self.visit_switch_case(case);
        }
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.candidates.contains(n);
        if let Some(param) = &clause.param {
            push_binding_names_filtered(&param.pattern, &mut self.scope, &pred);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.candidates.contains(n);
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
        let pred = |n: &str| self.candidates.contains(n);
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        } else if let Some(target) = stmt.left.as_assignment_target() {
            collect_assignment_target_names(target, &mut self.mutated, &mut self.container_escaped);
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.candidates.contains(n);
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        } else if let Some(target) = stmt.left.as_assignment_target() {
            collect_assignment_target_names(target, &mut self.mutated, &mut self.container_escaped);
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        collect_assignment_target_names(&it.left, &mut self.mutated, &mut self.container_escaped);
        walk::walk_assignment_expression(self, it);
    }

    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        match &it.argument {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                self.mutated.insert(id.name.as_str().to_string());
            }
            SimpleAssignmentTarget::StaticMemberExpression(me) => {
                mark_root_escaped(&me.object, &mut self.container_escaped);
            }
            SimpleAssignmentTarget::ComputedMemberExpression(me) => {
                mark_root_escaped(&me.object, &mut self.container_escaped);
            }
            _ => {}
        }
        walk::walk_update_expression(self, it);
    }

    fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
        // R10-7: `delete cfg.d` or `delete cfg.inner.x` mutates `cfg`!
        if it.operator == UnaryOperator::Delete {
            mark_root_escaped(&it.argument, &mut self.container_escaped);
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        // Record full static property chain `root.a.b` so we can verify during env construction
        // that ONLY primitive leaves (never mutable nested objects/arrays like `NESTED.inner`) are read!
        if let Some((root, path)) = extract_static_member_chain(me) {
            if self.candidates.contains(root) && !self.scope.is_shadowed(root) {
                self.record_var_read(root);
                self.read_paths
                    .entry(root.to_string())
                    .or_default()
                    .push(path.into_iter().map(str::to_string).collect());
                return;
            }
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if !self.in_function && self.first_call_stmt_idx.is_none() {
            self.first_call_stmt_idx = Some(self.cur_stmt_idx);
        }
        match unwrap_parens(&it.callee) {
            Expression::StaticMemberExpression(me) => {
                if let Some((root, path)) = extract_member_root_and_path(&me.object) {
                    if self.candidates.contains(root) && !self.scope.is_shadowed(root) {
                        self.record_var_read(root);
                        if me.property.name.as_str() == "includes"
                            && it.arguments.len() == 1
                            && it.arguments[0].as_expression().is_some()
                        {
                            self.includes_paths
                                .entry(root.to_string())
                                .or_default()
                                .push(path.into_iter().map(str::to_string).collect());
                            self.visit_argument(&it.arguments[0]);
                            return;
                        }
                        // Any other method call on container or nested property (e.g. `obj.items.push(3)`) escapes!
                        self.container_escaped.insert(root.to_string());
                        for arg in &it.arguments {
                            self.visit_argument(arg);
                        }
                        return;
                    }
                } else {
                    // Handles computed roots like `NESTED["items"].push(3)`
                    mark_root_escaped(&me.object, &mut self.container_escaped);
                }
            }
            Expression::ComputedMemberExpression(me) => {
                // Handles computed method calls like `NESTED.items["push"](3)`
                mark_root_escaped(&me.object, &mut self.container_escaped);
            }
            _ => {}
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        if !self.in_function && self.first_call_stmt_idx.is_none() {
            self.first_call_stmt_idx = Some(self.cur_stmt_idx);
        }
        mark_root_escaped(&it.callee, &mut self.container_escaped);
        walk::walk_new_expression(self, it);
    }

    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        if !self.in_function && self.first_call_stmt_idx.is_none() {
            self.first_call_stmt_idx = Some(self.cur_stmt_idx);
        }
        mark_root_escaped(&it.tag, &mut self.container_escaped);
        walk::walk_tagged_template_expression(self, it);
    }

    fn visit_spread_element(&mut self, it: &oxc_ast::ast::SpreadElement<'a>) {
        // Object/array spread `{ ...BASE }` is read-only ONLY if BASE has no nested mutable objects/arrays!
        if let Expression::Identifier(id) = unwrap_parens(&it.argument) {
            let name = id.name.as_str();
            if self.candidates.contains(name) && !self.scope.is_shadowed(name) {
                self.record_var_read(name);
                self.spread_roots.insert(name.to_string());
                return;
            }
        }
        walk::walk_spread_element(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.candidates.contains(name) && !self.scope.is_shadowed(name) {
            self.record_var_read(name);
            // R10-7: ANY bare reference (const alias = cfg, return cfg, [cfg], fn(cfg)) escapes container!
            self.container_escaped.insert(name.to_string());
        }
    }
}

impl MutationAndEscapeScan<'_> {
    fn record_var_read(&mut self, name: &str) {
        if let Some(&decl_idx) = self.var_decl_stmt_idx.get(name) {
            if self.in_function {
                self.var_read_in_hoisted_fn.insert(name.to_string());
            } else if self.cur_stmt_idx <= decl_idx {
                self.var_read_before_decl.insert(name.to_string());
            }
        }
    }
}

fn unwrap_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn eval_const_expr(
    expr: &Expression<'_>,
    env: &FxHashMap<String, ConstValue>,
    shadowed: &ScopeStack<'_>,
) -> Option<ConstValue> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s
            .value
            .as_str()
            .map(|v| ConstValue::Prim(ConstPrim::Str(v.to_string()))),
        Expression::NumericLiteral(n) => Some(ConstValue::Prim(ConstPrim::Num(n.value))),
        Expression::BooleanLiteral(b) => Some(ConstValue::Prim(ConstPrim::Bool(b.value))),
        Expression::NullLiteral(_) => Some(ConstValue::Prim(ConstPrim::Null)),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(|v| ConstValue::Prim(ConstPrim::Str(v.to_string()))),
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if shadowed.is_shadowed(name) {
                return None;
            }
            if name == "undefined" {
                return Some(ConstValue::Prim(ConstPrim::Undefined));
            }
            env.get(name).cloned()
        }
        Expression::UnaryExpression(u) => {
            if u.operator == UnaryOperator::Void {
                if matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(_)) {
                    return Some(ConstValue::Prim(ConstPrim::Undefined));
                }
                return None;
            }
            let ConstValue::Prim(inner) = eval_const_expr(&u.argument, env, shadowed)? else {
                return None;
            };
            match u.operator {
                UnaryOperator::LogicalNot => {
                    Some(ConstValue::Prim(ConstPrim::Bool(!inner.is_truthy())))
                }
                UnaryOperator::UnaryNegation => match inner {
                    ConstPrim::Num(n) => Some(ConstValue::Prim(ConstPrim::Num(-n))),
                    _ => None,
                },
                UnaryOperator::UnaryPlus => match inner {
                    ConstPrim::Num(n) => Some(ConstValue::Prim(ConstPrim::Num(n))),
                    _ => None,
                },
                _ => None,
            }
        }
        Expression::StaticMemberExpression(me) => {
            let obj = eval_const_expr(&me.object, env, shadowed)?;
            let prop = me.property.name.as_str();
            match obj {
                ConstValue::Obj(map) => map.get(prop).cloned(),
                ConstValue::Arr(arr) if prop == "length" => {
                    Some(ConstValue::Prim(ConstPrim::Num(arr.len() as f64)))
                }
                _ => None,
            }
        }
        Expression::ObjectExpression(obj) => {
            let mut props = FxHashMap::default();
            for p in &obj.properties {
                match p {
                    ObjectPropertyKind::ObjectProperty(op) => {
                        let key = match &op.key {
                            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
                            PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                            _ => return None,
                        };
                        let val = eval_const_expr(&op.value, env, shadowed)?;
                        props.insert(key, val);
                    }
                    ObjectPropertyKind::SpreadProperty(sp) => {
                        let ConstValue::Obj(spread_map) =
                            eval_const_expr(&sp.argument, env, shadowed)?
                        else {
                            return None;
                        };
                        props.extend(spread_map);
                    }
                    ObjectPropertyKind::MethodProperty(_) => return None,
                }
            }
            Some(ConstValue::Obj(props))
        }
        Expression::ArrayExpression(arr) => {
            let mut items = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                let ArrayExpressionElement::SpreadElement(_) = el else {
                    if let Some(e) = el.as_expression() {
                        items.push(eval_const_expr(e, env, shadowed)?);
                        continue;
                    }
                    return None;
                };
                return None;
            }
            Some(ConstValue::Arr(items))
        }
        _ => None,
    }
}

struct Folder<'a> {
    source: &'a str,
    env: &'a FxHashMap<String, ConstValue>,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    sites: usize,
    uid: usize,
}

impl<'a> Visit<'a> for Folder<'a> {
    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        if let Some(ConstValue::Prim(p)) = eval_const_expr(&it.test, self.env, &self.scope) {
            // R10-8: Never delete an untaken branch that contains hoisted `var` or `function` declarations!
            let untaken_has_hoisted = if p.is_truthy() {
                it.alternate.as_ref().is_some_and(has_hoisted_var_or_func)
            } else {
                has_hoisted_var_or_func(&it.consequent)
            };
            if !untaken_has_hoisted {
                let repl = if p.is_truthy() {
                    let s = it.consequent.span();
                    self.source[s.start as usize..s.end as usize].to_string()
                } else if let Some(alt) = &it.alternate {
                    let s = alt.span();
                    self.source[s.start as usize..s.end as usize].to_string()
                } else {
                    String::new()
                };
                self.edits
                    .push(TextEdit::new(it.span.start as usize, it.span.end as usize, repl));
                self.sites += 1;
                return;
            }
        }
        walk::walk_if_statement(self, it);
    }

    fn visit_conditional_expression(&mut self, it: &ConditionalExpression<'a>) {
        if let Some(ConstValue::Prim(p)) = eval_const_expr(&it.test, self.env, &self.scope) {
            let live = if p.is_truthy() {
                &it.consequent
            } else {
                &it.alternate
            };
            let s = live.span();
            self.edits.push(TextEdit::new(
                it.span.start as usize,
                it.span.end as usize,
                format!("({})", &self.source[s.start as usize..s.end as usize]),
            ));
            self.sites += 1;
            return;
        }
        walk::walk_conditional_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // Static `.includes(x)` unrolling for <= 8 primitive items (R10-9: reject SpreadElement!)
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&it.callee) {
            if me.property.name.as_str() == "includes" && it.arguments.len() == 1 {
                if let Some(arg_expr) = it.arguments[0].as_expression() {
                    if let Some(ConstValue::Arr(items)) =
                        eval_const_expr(&me.object, self.env, &self.scope)
                    {
                        if !items.is_empty() && items.len() <= 8 {
                            let prims: Option<Vec<String>> = items
                                .iter()
                                .map(|v| match v {
                                    ConstValue::Prim(p) => Some(p.to_js_literal()),
                                    _ => None,
                                })
                                .collect();
                            if let Some(lits) = prims {
                                let arg_span = arg_expr.span();
                                let arg_src =
                                    &self.source[arg_span.start as usize..arg_span.end as usize];
                                let v = format!("__ak_m{}", self.uid);
                                self.uid += 1;
                                let checks: Vec<String> =
                                    lits.into_iter().map(|l| format!("{v} === {l}")).collect();
                                self.edits.push(TextEdit::new(
                                    it.span.start as usize,
                                    it.span.end as usize,
                                    format!("((({v}) => {})({arg_src}))", checks.join(" || ")),
                                ));
                                self.sites += 1;
                                return;
                            }
                        }
                    }
                }
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Some(obj) = eval_const_expr(&it.object, self.env, &self.scope) {
            let prop = it.property.name.as_str();
            let folded = match obj {
                ConstValue::Obj(map) => match map.get(prop) {
                    Some(ConstValue::Prim(p)) => Some(p.to_js_literal()),
                    _ => None,
                },
                ConstValue::Arr(arr) if prop == "length" => {
                    Some(ConstPrim::Num(arr.len() as f64).to_js_literal())
                }
                _ => None,
            };
            if let Some(lit) = folded {
                self.edits
                    .push(TextEdit::new(it.span.start as usize, it.span.end as usize, lit));
                self.sites += 1;
                return;
            }
        }
        walk::walk_static_member_expression(self, it);
    }

    // R10-6: Full lexical shadowing across ALL JS scopes using zero-copy ScopeStack!
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), &pred);
        }
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
        for p in &arrow.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
        for s in &body.statements {
            push_stmt_local_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
        for s in &block.body {
            push_stmt_local_names_filtered(s, &mut self.scope, &pred);
        }
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        self.visit_expression(&stmt.discriminant);
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
        for case in &stmt.cases {
            for s in &case.consequent {
                push_stmt_local_names_filtered(s, &mut self.scope, &pred);
            }
        }
        for case in &stmt.cases {
            self.visit_switch_case(case);
        }
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
        if let Some(param) = &clause.param {
            push_binding_names_filtered(&param.pattern, &mut self.scope, &pred);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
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
        let pred = |n: &str| self.env.contains_key(n);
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
        let pred = |n: &str| self.env.contains_key(n);
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }
}
