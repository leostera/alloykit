use alloyc_mir::{ConstPrim, ConstValue, TextEdit};
use oxc_ast::ast::{
    ArrayExpressionElement, AssignmentTarget, AssignmentTargetMaybeDefault,
    AssignmentTargetProperty, BindingPattern, CallExpression, ConditionalExpression, Expression,
    ForStatementInit, ForStatementLeft, IfStatement, ObjectPropertyKind, Program, PropertyKey,
    SimpleAssignmentTarget, Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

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
        shadowed: FxHashSet::default(),
        in_function: false,
        var_read_in_hoisted_fn: FxHashSet::default(),
        var_read_before_decl: FxHashSet::default(),
        var_decl_stmt_idx: &var_decl_stmt_idx,
        cur_stmt_idx: 0,
        saw_call_before_stmt: FxHashSet::default(),
        saw_any_call: false,
    };

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        mut_scan.cur_stmt_idx = stmt_idx;
        if mut_scan.saw_any_call {
            // Any `var` declared at or after this stmt has a prior call that could observe it as `undefined`
            for (vname, &didx) in &var_decl_stmt_idx {
                if didx >= stmt_idx {
                    mut_scan.saw_call_before_stmt.insert(vname.clone());
                }
            }
        }
        mut_scan.visit_statement(stmt);
    }

    // 2. Build immutable static environment from top-level `const` and single-decl unmutated `var`
    let mut env: FxHashMap<String, ConstValue> = FxHashMap::default();
    let empty_shadow = FxHashSet::default();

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
            if vd.kind == VariableDeclarationKind::Var
                && (mut_scan.var_read_before_decl.contains(name)
                    || (mut_scan.var_read_in_hoisted_fn.contains(name)
                        && mut_scan.saw_call_before_stmt.contains(name)))
            {
                continue;
            }
            let Some(init) = &d.init else { continue };
            if let Some(val) = eval_const_expr(init, &env, &empty_shadow) {
                if !matches!(val, ConstValue::Prim(_)) && mut_scan.container_escaped.contains(name) {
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
        shadowed: FxHashSet::default(),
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
            _ => return,
        }
    }
}

fn collect_stmt_local_names(stmt: &Statement<'_>, out: &mut FxHashSet<String>) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                let mut ns = Vec::new();
                collect_binding_names(&d.id, &mut ns);
                out.extend(ns);
            }
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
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

struct MutationAndEscapeScan<'a> {
    candidates: &'a FxHashSet<String>,
    mutated: FxHashSet<String>,
    container_escaped: FxHashSet<String>,
    shadowed: FxHashSet<String>,
    in_function: bool,
    var_read_in_hoisted_fn: FxHashSet<String>,
    var_read_before_decl: FxHashSet<String>,
    var_decl_stmt_idx: &'a FxHashMap<String, usize>,
    cur_stmt_idx: usize,
    saw_call_before_stmt: FxHashSet<String>,
    saw_any_call: bool,
}

impl<'a> Visit<'a> for MutationAndEscapeScan<'_> {
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let prev_sh = self.shadowed.clone();
        let prev_fn = self.in_function;
        self.in_function = true;
        if let Some(id) = &func.id {
            self.shadowed.insert(id.name.as_str().to_string());
        }
        for p in &func.params.items {
            let mut ns = Vec::new();
            collect_binding_names(&p.pattern, &mut ns);
            self.shadowed.extend(ns);
        }
        if let Some(r) = &func.params.rest {
            let mut ns = Vec::new();
            collect_binding_names(&r.rest.argument, &mut ns);
            self.shadowed.extend(ns);
        }
        walk::walk_function(self, func, flags);
        self.shadowed = prev_sh;
        self.in_function = prev_fn;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let prev_sh = self.shadowed.clone();
        let prev_fn = self.in_function;
        self.in_function = true;
        for p in &arrow.params.items {
            let mut ns = Vec::new();
            collect_binding_names(&p.pattern, &mut ns);
            self.shadowed.extend(ns);
        }
        if let Some(r) = &arrow.params.rest {
            let mut ns = Vec::new();
            collect_binding_names(&r.rest.argument, &mut ns);
            self.shadowed.extend(ns);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed = prev_sh;
        self.in_function = prev_fn;
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let prev = self.shadowed.clone();
        for s in &body.statements {
            collect_stmt_local_names(s, &mut self.shadowed);
        }
        walk::walk_function_body(self, body);
        self.shadowed = prev;
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let prev = self.shadowed.clone();
        for s in &block.body {
            collect_stmt_local_names(s, &mut self.shadowed);
        }
        walk::walk_block_statement(self, block);
        self.shadowed = prev;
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
        // R10-7: `delete cfg.d` mutates `cfg`!
        if it.operator == UnaryOperator::Delete {
            mark_root_escaped(&it.argument, &mut self.container_escaped);
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        // Safe read-only property access `cfg.env` -> record `var` read timing, do NOT mark escaped!
        if let Expression::Identifier(id) = unwrap_parens(&me.object) {
            let name = id.name.as_str();
            if self.candidates.contains(name) && !self.shadowed.contains(name) {
                self.record_var_read(name);
                return;
            }
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if !self.in_function {
            self.saw_any_call = true;
        }
        // Safe `ARR.includes(x)` (single non-spread arg): allow without marking ARR escaped
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&it.callee) {
            if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                let name = id.name.as_str();
                if self.candidates.contains(name) && !self.shadowed.contains(name) {
                    if me.property.name.as_str() == "includes"
                        && it.arguments.len() == 1
                        && it.arguments[0].as_expression().is_some()
                    {
                        self.record_var_read(name);
                        self.visit_argument(&it.arguments[0]);
                        return;
                    }
                    // Any other method call on container (push, splice, etc.) escapes!
                    self.container_escaped.insert(name.to_string());
                }
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_spread_element(&mut self, it: &oxc_ast::ast::SpreadElement<'a>) {
        // Object/array spread `{ ...BASE }` is read-only — record var read without escaping
        if let Expression::Identifier(id) = unwrap_parens(&it.argument) {
            let name = id.name.as_str();
            if self.candidates.contains(name) && !self.shadowed.contains(name) {
                self.record_var_read(name);
                return;
            }
        }
        walk::walk_spread_element(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.candidates.contains(name) && !self.shadowed.contains(name) {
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
    shadowed: &FxHashSet<String>,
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
            if shadowed.contains(name) {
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
    shadowed: FxHashSet<String>,
    edits: Vec<TextEdit>,
    sites: usize,
    uid: usize,
}

impl<'a> Visit<'a> for Folder<'a> {
    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        if let Some(ConstValue::Prim(p)) = eval_const_expr(&it.test, self.env, &self.shadowed) {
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
        if let Some(ConstValue::Prim(p)) = eval_const_expr(&it.test, self.env, &self.shadowed) {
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
                        eval_const_expr(&me.object, self.env, &self.shadowed)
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
        if let Some(obj) = eval_const_expr(&it.object, self.env, &self.shadowed) {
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

    // R10-6: Full lexical shadowing across ALL JS scopes (destructured/default/rest params,
    // FunctionBody, BlockStatement, CatchClause, For/ForIn/ForOf)!
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let prev = self.shadowed.clone();
        if let Some(id) = &func.id {
            self.shadowed.insert(id.name.as_str().to_string());
        }
        for p in &func.params.items {
            let mut ns = Vec::new();
            collect_binding_names(&p.pattern, &mut ns);
            self.shadowed.extend(ns);
        }
        if let Some(r) = &func.params.rest {
            let mut ns = Vec::new();
            collect_binding_names(&r.rest.argument, &mut ns);
            self.shadowed.extend(ns);
        }
        walk::walk_function(self, func, flags);
        self.shadowed = prev;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let prev = self.shadowed.clone();
        for p in &arrow.params.items {
            let mut ns = Vec::new();
            collect_binding_names(&p.pattern, &mut ns);
            self.shadowed.extend(ns);
        }
        if let Some(r) = &arrow.params.rest {
            let mut ns = Vec::new();
            collect_binding_names(&r.rest.argument, &mut ns);
            self.shadowed.extend(ns);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed = prev;
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let prev = self.shadowed.clone();
        for s in &body.statements {
            collect_stmt_local_names(s, &mut self.shadowed);
        }
        walk::walk_function_body(self, body);
        self.shadowed = prev;
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let prev = self.shadowed.clone();
        for s in &block.body {
            collect_stmt_local_names(s, &mut self.shadowed);
        }
        walk::walk_block_statement(self, block);
        self.shadowed = prev;
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let prev = self.shadowed.clone();
        if let Some(param) = &clause.param {
            let mut ns = Vec::new();
            collect_binding_names(&param.pattern, &mut ns);
            self.shadowed.extend(ns);
        }
        walk::walk_catch_clause(self, clause);
        self.shadowed = prev;
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let prev = self.shadowed.clone();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                let mut ns = Vec::new();
                collect_binding_names(&d.id, &mut ns);
                self.shadowed.extend(ns);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.shadowed = prev;
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let prev = self.shadowed.clone();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                let mut ns = Vec::new();
                collect_binding_names(&d.id, &mut ns);
                self.shadowed.extend(ns);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.shadowed = prev;
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let prev = self.shadowed.clone();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                let mut ns = Vec::new();
                collect_binding_names(&d.id, &mut ns);
                self.shadowed.extend(ns);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.shadowed = prev;
    }
}
