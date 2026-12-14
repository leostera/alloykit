use alloyc_mir::{push_binding_names_filtered, unwrap_parens, ByteSpan, ScopeStack, SpanSet, TextEdit};
use oxc_syntax::number::ToJsString;
use oxc_ast::ast::{
    AssignmentTarget, BindingPattern, CallExpression, Expression, ForStatementInit,
    ForStatementLeft, ObjectPropertyKind, Program, PropertyKey, SimpleAssignmentTarget, Statement,
    UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone, PartialEq)]
enum ConstPrim {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Undef,
}

#[derive(Debug, Clone, PartialEq)]
enum ConstValue {
    Prim(ConstPrim),
    Obj(FxHashMap<String, ConstValue>),
    Arr(Vec<ConstValue>),
}

impl ConstPrim {
    fn to_js_literal(&self) -> String {
        match self {
            ConstPrim::Str(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
            ConstPrim::Num(n) => {
                if n.is_nan() {
                    "NaN".to_string()
                } else if n.is_infinite() {
                    if n.is_sign_positive() {
                        "Infinity".to_string()
                    } else {
                        "-Infinity".to_string()
                    }
                } else if *n == 0.0 && n.is_sign_negative() {
                    "-0".to_string()
                } else if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{}", *n as i64)
                } else {
                    format!("{n}")
                }
            }
            ConstPrim::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            ConstPrim::Null => "null".to_string(),
            ConstPrim::Undef => "void 0".to_string(),
        }
    }

    fn is_truthy(&self) -> bool {
        match self {
            ConstPrim::Str(s) => !s.is_empty(),
            ConstPrim::Num(n) => *n != 0.0 && !n.is_nan(),
            ConstPrim::Bool(b) => *b,
            ConstPrim::Null | ConstPrim::Undef => false,
        }
    }

    fn strict_eq(&self, other: &ConstPrim) -> bool {
        match (self, other) {
            (ConstPrim::Str(a), ConstPrim::Str(b)) => a == b,
            (ConstPrim::Num(a), ConstPrim::Num(b)) => a == b,
            (ConstPrim::Bool(a), ConstPrim::Bool(b)) => a == b,
            (ConstPrim::Null, ConstPrim::Null) | (ConstPrim::Undef, ConstPrim::Undef) => true,
            _ => false,
        }
    }

    fn js_typeof(&self) -> &'static str {
        match self {
            ConstPrim::Str(_) => "string",
            ConstPrim::Num(_) => "number",
            ConstPrim::Bool(_) => "boolean",
            ConstPrim::Null => "object",
            ConstPrim::Undef => "undefined",
        }
    }

    fn to_js_string(&self) -> String {
        match self {
            ConstPrim::Str(s) => s.clone(),
            // Audit #17 C1: exact ECMA-262 Number::toString (1e21 -> "1e+21", 1e-7 -> "1e-7").
            ConstPrim::Num(n) => n.to_js_string(),
            ConstPrim::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            ConstPrim::Null => "null".to_string(),
            ConstPrim::Undef => "undefined".to_string(),
        }
    }
}



/// Fast O(1)-depth pre-filter to decide whether a top-level `const`/`let`/`var` initializer
/// can possibly evaluate to a `ConstValue`. Filters out functions, classes, `new` calls,
/// arbitrary calls, etc. so megabyte library bundles don't bloat `candidates`.
fn is_potentially_const_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::Identifier(_)
        | Expression::TemplateLiteral(_)
        | Expression::UnaryExpression(_)
        | Expression::BinaryExpression(_)
        | Expression::LogicalExpression(_)
        | Expression::ConditionalExpression(_)
        | Expression::StaticMemberExpression(_)
        | Expression::ComputedMemberExpression(_)
        | Expression::ObjectExpression(_)
        | Expression::ArrayExpression(_) => true,
        Expression::CallExpression(call) => {
            matches!(
                unwrap_parens(&call.callee),
                Expression::StaticMemberExpression(me)
                    if matches!(unwrap_parens(&me.object), Expression::Identifier(id) if id.name.as_str() == "Object")
                        && me.property.name.as_str() == "freeze"
            )
        }
        _ => false,
    }
}

fn collect_assignment_target_names<'a>(
    target: &AssignmentTarget<'a>,
    mutated: &mut FxHashSet<&'a str>,
    container_escaped: &mut FxHashSet<&'a str>,
) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => {
            mutated.insert(id.name.as_str());
        }
        AssignmentTarget::StaticMemberExpression(me) => {
            mark_root_escaped(&me.object, container_escaped);
        }
        AssignmentTarget::ComputedMemberExpression(me) => {
            mark_root_escaped(&me.object, container_escaped);
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(
                        id,
                    ) => {
                        mutated.insert(id.binding.name.as_str());
                    }
                    oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        collect_assignment_target_maybe_default(
                            &p.binding,
                            mutated,
                            container_escaped,
                        );
                    }
                }
            }
            if let Some(rest) = &obj.rest {
                collect_assignment_target_names(&rest.target, mutated, container_escaped);
            }
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for el in &arr.elements {
                if let Some(el) = el.as_assignment_target_maybe_default() {
                    collect_assignment_target_maybe_default(el, mutated, container_escaped);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_assignment_target_names(&rest.target, mutated, container_escaped);
            }
        }
        _ => {}
    }
}

fn collect_assignment_target_maybe_default<'a>(
    t: &oxc_ast::ast::AssignmentTargetMaybeDefault<'a>,
    mutated: &mut FxHashSet<&'a str>,
    container_escaped: &mut FxHashSet<&'a str>,
) {
    match t {
        oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
            collect_assignment_target_names(&d.binding, mutated, container_escaped);
        }
        other => {
            if let Some(at) = other.as_assignment_target() {
                collect_assignment_target_names(at, mutated, container_escaped);
            }
        }
    }
}

fn mark_root_escaped<'a>(expr: &Expression<'a>, container_escaped: &mut FxHashSet<&'a str>) {
    let mut cur = unwrap_parens(expr);
    loop {
        match cur {
            Expression::Identifier(id) => {
                container_escaped.insert(id.name.as_str());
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
    me: &oxc_ast::ast::StaticMemberExpression<'a>,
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

fn extract_member_root_and_path<'a>(expr: &Expression<'a>) -> Option<(&'a str, Vec<&'a str>)> {
    match unwrap_parens(expr) {
        Expression::Identifier(id) => Some((id.name.as_str(), Vec::new())),
        Expression::StaticMemberExpression(me) => extract_static_member_chain(me),
        _ => None,
    }
}

enum PathLookup<'v> {
    Ref(&'v ConstValue),
    ArrLength,
    Missing,
}

fn resolve_const_path_ref<'v>(val: &'v ConstValue, path: &[&str]) -> PathLookup<'v> {
    let mut cur = val;
    for (i, &seg) in path.iter().enumerate() {
        match cur {
            ConstValue::Obj(map) => {
                let Some(next) = map.get(seg) else {
                    return PathLookup::Missing;
                };
                cur = next;
            }
            ConstValue::Arr(_) if seg == "length" && i + 1 == path.len() => {
                return PathLookup::ArrLength;
            }
            _ => return PathLookup::Missing,
        }
    }
    PathLookup::Ref(cur)
}

fn val_contains_nested_container(val: &ConstValue) -> bool {
    match val {
        ConstValue::Prim(_) => false,
        ConstValue::Obj(map) => map.values().any(|v| !matches!(v, ConstValue::Prim(_))),
        ConstValue::Arr(items) => items.iter().any(|v| !matches!(v, ConstValue::Prim(_))),
    }
}

fn is_container_escaped_or_aliased(
    name: &str,
    val: &ConstValue,
    scan: &MutationAndEscapeScan<'_, '_>,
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
                .any(|&seg| matches!(seg, "__proto__" | "prototype" | "constructor"))
            {
                return true;
            }
            if matches!(
                resolve_const_path_ref(val, path),
                PathLookup::Ref(ConstValue::Obj(_) | ConstValue::Arr(_))
            ) {
                return true;
            }
        }
    }
    if let Some(paths) = scan.includes_paths.get(name) {
        for path in paths {
            let safe_includes = match resolve_const_path_ref(val, path) {
                PathLookup::Ref(ConstValue::Arr(items)) => {
                    items.iter().all(|v| matches!(v, ConstValue::Prim(_)))
                }
                PathLookup::Ref(ConstValue::Prim(ConstPrim::Str(_))) => true,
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

struct MutationAndEscapeScan<'a, 'b> {
    candidates: &'b FxHashSet<&'a str>,
    top_decls: &'b FxHashSet<&'a str>,
    mutated: FxHashSet<&'a str>,
    container_escaped: FxHashSet<&'a str>,
    spread_roots: FxHashSet<&'a str>,
    read_paths: FxHashMap<&'a str, Vec<Vec<&'a str>>>,
    includes_paths: FxHashMap<&'a str, Vec<Vec<&'a str>>>,
    /// Candidates referenced at a fold-eligible site (member read, `.includes()`, or bare read).
    fold_used_candidates: FxHashSet<&'a str>,
    /// True if the program contains an `if` / `?:` / `===` / `!==` / `==` / `!=` / `typeof`
    /// expression that might fold from literals even without any `env` entries.
    saw_literal_fold_site: bool,
    scope: ScopeStack<'a>,
    in_function: bool,
    var_read_in_hoisted_fn: FxHashSet<&'a str>,
    var_read_before_decl: FxHashSet<&'a str>,
    var_decl_stmt_idx: &'b FxHashMap<&'a str, usize>,
    cur_stmt_idx: usize,
    first_call_stmt_idx: Option<usize>,
}

impl<'a> Visit<'a> for MutationAndEscapeScan<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        let prev_fn = self.in_function;
        self.in_function = true;
        let pred = |n: &str| self.candidates.contains(n);
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), pred);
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

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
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
                self.container_escaped.insert(name);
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
                self.mutated.insert(id.name.as_str());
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

    fn visit_if_statement(&mut self, stmt: &oxc_ast::ast::IfStatement<'a>) {
        if !self.saw_literal_fold_site && is_literal_like(&stmt.test) {
            self.saw_literal_fold_site = true;
        }
        walk::walk_if_statement(self, stmt);
    }

    fn visit_conditional_expression(&mut self, it: &oxc_ast::ast::ConditionalExpression<'a>) {
        if !self.saw_literal_fold_site && is_literal_like(&it.test) {
            self.saw_literal_fold_site = true;
        }
        walk::walk_conditional_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        // Fast leaf path: `ident.prop`
        if let Expression::Identifier(id) = unwrap_parens(&me.object) {
            let root = id.name.as_str();
            if self.candidates.contains(root) && !self.scope.is_shadowed(root) {
                self.record_var_read(root);
                self.fold_used_candidates.insert(root);
                self.read_paths
                    .entry(root)
                    .or_default()
                    .push(vec![me.property.name.as_str()]);
                return;
            }
            return;
        }
        // Record full static property chain `root.a.b` so we can verify during env construction
        // that ONLY primitive leaves (never mutable nested objects/arrays like `NESTED.inner`) are read!
        if let Some((root, path)) = extract_static_member_chain(me)
            && self.candidates.contains(root)
            && !self.scope.is_shadowed(root)
        {
            self.record_var_read(root);
            self.fold_used_candidates.insert(root);
            self.read_paths.entry(root).or_default().push(path);
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if !self.in_function
            && self.first_call_stmt_idx.is_none()
            && !is_pure_top_level_builtin_call(it, self.top_decls)
        {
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
                            self.fold_used_candidates.insert(root);
                            self.includes_paths.entry(root).or_default().push(path);
                            self.visit_argument(&it.arguments[0]);
                            return;
                        }
                        // Any other method call on container or nested property (e.g. `obj.items.push(3)`) escapes!
                        self.container_escaped.insert(root);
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
        if !self.in_function
            && self.first_call_stmt_idx.is_none()
            && !is_pure_top_level_builtin_new(it, self.top_decls)
        {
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
                self.spread_roots.insert(name);
                return;
            }
        }
        walk::walk_spread_element(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.candidates.contains(name) && !self.scope.is_shadowed(name) {
            self.record_var_read(name);
            self.fold_used_candidates.insert(name);
            // R10-7: ANY bare reference (const alias = cfg, return cfg, [cfg], fn(cfg)) escapes container!
            self.container_escaped.insert(name);
        }
    }
}

#[inline]
fn is_literal_like(expr: &Expression<'_>) -> bool {
    matches!(
        unwrap_parens(expr),
        Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::UnaryExpression(_)
            | Expression::BinaryExpression(_)
            | Expression::LogicalExpression(_)
            | Expression::ConditionalExpression(_)
            | Expression::TemplateLiteral(_)
    )
}

impl<'a> MutationAndEscapeScan<'a, '_> {
    fn record_var_read(&mut self, name: &'a str) {
        if let Some(&decl_idx) = self.var_decl_stmt_idx.get(name) {
            if self.in_function {
                self.var_read_in_hoisted_fn.insert(name);
            } else if self.cur_stmt_idx <= decl_idx {
                self.var_read_before_decl.insert(name);
            }
        }
    }
}

/// Zero-clone reference lookup for static member chains (`ident`, `obj.a.b`, etc.).
fn eval_const_ref<'a>(
    expr: &Expression<'_>,
    env: &'a FxHashMap<&str, ConstValue>,
    scope: &ScopeStack<'_>,
) -> Option<&'a ConstValue> {
    match unwrap_parens(expr) {
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if scope.is_shadowed(name) {
                return None;
            }
            env.get(name)
        }
        Expression::StaticMemberExpression(me) => {
            let prop = me.property.name.as_str();
            if prop == "length" {
                return None;
            }
            let ConstValue::Obj(map) = eval_const_ref(&me.object, env, scope)? else {
                return None;
            };
            map.get(prop)
        }
        _ => None,
    }
}

fn eval_const(
    expr: &Expression<'_>,
    env: &FxHashMap<&str, ConstValue>,
    scope: &ScopeStack<'_>,
    depth: u8,
) -> Option<ConstValue> {
    if depth > 16 {
        return None;
    }
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => {
            Some(ConstValue::Prim(ConstPrim::Str(s.value.as_str()?.to_string())))
        }
        Expression::NumericLiteral(n) => Some(ConstValue::Prim(ConstPrim::Num(n.value))),
        Expression::BooleanLiteral(b) => Some(ConstValue::Prim(ConstPrim::Bool(b.value))),
        Expression::NullLiteral(_) => Some(ConstValue::Prim(ConstPrim::Null)),
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if scope.is_shadowed(name) {
                return None;
            }
            if name == "undefined" {
                return Some(ConstValue::Prim(ConstPrim::Undef));
            }
            env.get(name).cloned()
        }
        Expression::TemplateLiteral(t) => {
            let mut out = String::new();
            for (i, q) in t.quasis.iter().enumerate() {
                out.push_str(q.value.cooked.as_ref().and_then(|a| a.as_str())?);
                if i < t.expressions.len() {
                    let ConstValue::Prim(p) = eval_const(&t.expressions[i], env, scope, depth + 1)?
                    else {
                        return None;
                    };
                    out.push_str(&p.to_js_string());
                }
            }
            Some(ConstValue::Prim(ConstPrim::Str(out)))
        }
        Expression::UnaryExpression(u) => {
            let ConstValue::Prim(p) = eval_const(&u.argument, env, scope, depth + 1)? else {
                return None;
            };
            match u.operator {
                UnaryOperator::LogicalNot => Some(ConstValue::Prim(ConstPrim::Bool(!p.is_truthy()))),
                UnaryOperator::Void => Some(ConstValue::Prim(ConstPrim::Undef)),
                UnaryOperator::Typeof => {
                    Some(ConstValue::Prim(ConstPrim::Str(p.js_typeof().to_string())))
                }
                UnaryOperator::UnaryNegation => match p {
                    ConstPrim::Num(n) => Some(ConstValue::Prim(ConstPrim::Num(-n))),
                    _ => None,
                },
                UnaryOperator::UnaryPlus => match p {
                    ConstPrim::Num(n) => Some(ConstValue::Prim(ConstPrim::Num(n))),
                    _ => None,
                },
                _ => None,
            }
        }
        Expression::BinaryExpression(b) => {
            let ConstValue::Prim(l) = eval_const(&b.left, env, scope, depth + 1)? else {
                return None;
            };
            let ConstValue::Prim(r) = eval_const(&b.right, env, scope, depth + 1)? else {
                return None;
            };
            use oxc_ast::ast::BinaryOperator as Op;
            match b.operator {
                Op::StrictEquality => Some(ConstValue::Prim(ConstPrim::Bool(l.strict_eq(&r)))),
                Op::StrictInequality => Some(ConstValue::Prim(ConstPrim::Bool(!l.strict_eq(&r)))),
                Op::Equality => {
                    if matches!(
                        (&l, &r),
                        (ConstPrim::Null, ConstPrim::Undef) | (ConstPrim::Undef, ConstPrim::Null)
                    ) {
                        Some(ConstValue::Prim(ConstPrim::Bool(true)))
                    } else if std::mem::discriminant(&l) == std::mem::discriminant(&r) {
                        Some(ConstValue::Prim(ConstPrim::Bool(l.strict_eq(&r))))
                    } else {
                        None
                    }
                }
                Op::Inequality => {
                    if matches!(
                        (&l, &r),
                        (ConstPrim::Null, ConstPrim::Undef) | (ConstPrim::Undef, ConstPrim::Null)
                    ) {
                        Some(ConstValue::Prim(ConstPrim::Bool(false)))
                    } else if std::mem::discriminant(&l) == std::mem::discriminant(&r) {
                        Some(ConstValue::Prim(ConstPrim::Bool(!l.strict_eq(&r))))
                    } else {
                        None
                    }
                }
                Op::Addition => match (&l, &r) {
                    (ConstPrim::Num(a), ConstPrim::Num(b)) => {
                        Some(ConstValue::Prim(ConstPrim::Num(a + b)))
                    }
                    (ConstPrim::Str(_), _) | (_, ConstPrim::Str(_)) => Some(ConstValue::Prim(
                        ConstPrim::Str(format!("{}{}", l.to_js_string(), r.to_js_string())),
                    )),
                    _ => None,
                },
                Op::Subtraction => match (l, r) {
                    (ConstPrim::Num(a), ConstPrim::Num(b)) => {
                        Some(ConstValue::Prim(ConstPrim::Num(a - b)))
                    }
                    _ => None,
                },
                Op::Multiplication => match (l, r) {
                    (ConstPrim::Num(a), ConstPrim::Num(b)) => {
                        Some(ConstValue::Prim(ConstPrim::Num(a * b)))
                    }
                    _ => None,
                },
                Op::Division => match (l, r) {
                    (ConstPrim::Num(a), ConstPrim::Num(b)) if b != 0.0 => {
                        Some(ConstValue::Prim(ConstPrim::Num(a / b)))
                    }
                    _ => None,
                },
                Op::LessThan => match (l, r) {
                    (ConstPrim::Num(a), ConstPrim::Num(b)) => {
                        Some(ConstValue::Prim(ConstPrim::Bool(a < b)))
                    }
                    _ => None,
                },
                Op::LessEqualThan => match (l, r) {
                    (ConstPrim::Num(a), ConstPrim::Num(b)) => {
                        Some(ConstValue::Prim(ConstPrim::Bool(a <= b)))
                    }
                    _ => None,
                },
                Op::GreaterThan => match (l, r) {
                    (ConstPrim::Num(a), ConstPrim::Num(b)) => {
                        Some(ConstValue::Prim(ConstPrim::Bool(a > b)))
                    }
                    _ => None,
                },
                Op::GreaterEqualThan => match (l, r) {
                    (ConstPrim::Num(a), ConstPrim::Num(b)) => {
                        Some(ConstValue::Prim(ConstPrim::Bool(a >= b)))
                    }
                    _ => None,
                },
                _ => None,
            }
        }
        Expression::LogicalExpression(l) => {
            let ConstValue::Prim(lv) = eval_const(&l.left, env, scope, depth + 1)? else {
                return None;
            };
            use oxc_ast::ast::LogicalOperator as Op;
            match l.operator {
                Op::And => {
                    if !lv.is_truthy() {
                        Some(ConstValue::Prim(lv))
                    } else {
                        eval_const(&l.right, env, scope, depth + 1)
                    }
                }
                Op::Or => {
                    if lv.is_truthy() {
                        Some(ConstValue::Prim(lv))
                    } else {
                        eval_const(&l.right, env, scope, depth + 1)
                    }
                }
                Op::Coalesce => {
                    if !matches!(lv, ConstPrim::Null | ConstPrim::Undef) {
                        Some(ConstValue::Prim(lv))
                    } else {
                        eval_const(&l.right, env, scope, depth + 1)
                    }
                }
            }
        }
        Expression::ConditionalExpression(c) => {
            let ConstValue::Prim(t) = eval_const(&c.test, env, scope, depth + 1)? else {
                return None;
            };
            if t.is_truthy() {
                eval_const(&c.consequent, env, scope, depth + 1)
            } else {
                eval_const(&c.alternate, env, scope, depth + 1)
            }
        }
        Expression::StaticMemberExpression(me) => {
            let prop = me.property.name.as_str();
            if let Some(obj_ref) = eval_const_ref(&me.object, env, scope) {
                return match obj_ref {
                    ConstValue::Obj(map) => map.get(prop).cloned(),
                    ConstValue::Arr(arr) if prop == "length" => {
                        Some(ConstValue::Prim(ConstPrim::Num(arr.len() as f64)))
                    }
                    ConstValue::Prim(ConstPrim::Str(s)) if prop == "length" => Some(
                        ConstValue::Prim(ConstPrim::Num(s.encode_utf16().count() as f64)),
                    ),
                    _ => None,
                };
            }
            let obj = eval_const(&me.object, env, scope, depth + 1)?;
            match obj {
                ConstValue::Obj(map) => map.get(prop).cloned(),
                ConstValue::Arr(arr) if prop == "length" => {
                    Some(ConstValue::Prim(ConstPrim::Num(arr.len() as f64)))
                }
                ConstValue::Prim(ConstPrim::Str(s)) if prop == "length" => Some(
                    ConstValue::Prim(ConstPrim::Num(s.encode_utf16().count() as f64)),
                ),
                _ => None,
            }
        }
        Expression::ComputedMemberExpression(me) => {
            let ConstValue::Prim(key) = eval_const(&me.expression, env, scope, depth + 1)? else {
                return None;
            };
            if let Some(obj_ref) = eval_const_ref(&me.object, env, scope) {
                return match (obj_ref, key) {
                    (ConstValue::Obj(map), ConstPrim::Str(k)) => map.get(&k).cloned(),
                    (ConstValue::Arr(arr), ConstPrim::Num(idx))
                        if idx >= 0.0 && idx.fract() == 0.0 =>
                    {
                        arr.get(idx as usize).cloned()
                    }
                    _ => None,
                };
            }
            let obj = eval_const(&me.object, env, scope, depth + 1)?;
            match (obj, key) {
                (ConstValue::Obj(map), ConstPrim::Str(k)) => map.get(&k).cloned(),
                (ConstValue::Arr(arr), ConstPrim::Num(idx))
                    if idx >= 0.0 && idx.fract() == 0.0 =>
                {
                    arr.get(idx as usize).cloned()
                }
                _ => None,
            }
        }
        Expression::ObjectExpression(obj) => {
            let mut map = FxHashMap::default();
            for prop in &obj.properties {
                match prop {
                    ObjectPropertyKind::ObjectProperty(p) => {
                        let key = match &p.key {
                            PropertyKey::StaticIdentifier(id) => id.name.to_string(),
                            PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                            PropertyKey::NumericLiteral(n) => format!("{}", n.value),
                            _ => return None,
                        };
                        let val = eval_const(&p.value, env, scope, depth + 1)?;
                        map.insert(key, val);
                    }
                    ObjectPropertyKind::SpreadProperty(sp) => {
                        let ConstValue::Obj(spread_map) =
                            eval_const(&sp.argument, env, scope, depth + 1)?
                        else {
                            return None;
                        };
                        for (k, v) in spread_map {
                            map.insert(k, v);
                        }
                    }
                    ObjectPropertyKind::MethodProperty(_) => return None,
                }
            }
            Some(ConstValue::Obj(map))
        }
        Expression::ArrayExpression(arr) => {
            let mut items = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                if let oxc_ast::ast::ArrayExpressionElement::SpreadElement(sp) = el {
                    let ConstValue::Arr(sub) = eval_const(&sp.argument, env, scope, depth + 1)?
                    else {
                        return None;
                    };
                    items.extend(sub);
                } else {
                    let expr = el.as_expression()?;
                    items.push(eval_const(expr, env, scope, depth + 1)?);
                }
            }
            Some(ConstValue::Arr(items))
        }
        Expression::CallExpression(call) => {
            // Unwrap `Object.freeze(...)`
            if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && let Expression::Identifier(id) = unwrap_parens(&me.object)
                && id.name.as_str() == "Object"
                && me.property.name.as_str() == "freeze"
                && call.arguments.len() == 1
                && let Some(arg) = call.arguments[0].as_expression()
            {
                return eval_const(arg, env, scope, depth + 1);
            }
            None
        }
        _ => None,
    }
}

fn eval_const_prim(
    expr: &Expression<'_>,
    env: &FxHashMap<&str, ConstValue>,
    scope: &ScopeStack<'_>,
) -> Option<ConstPrim> {
    if let Some(v) = eval_const_ref(expr, env, scope) {
        return match v {
            ConstValue::Prim(p) => Some(p.clone()),
            _ => None,
        };
    }
    match eval_const(expr, env, scope, 0)? {
        ConstValue::Prim(p) => Some(p),
        _ => None,
    }
}

struct Folder<'a, 'b> {
    source: &'a str,
    env: &'b FxHashMap<&'a str, ConstValue>,
    scope: ScopeStack<'a>,
    occupied: SpanSet,
    edits: Vec<TextEdit>,
    uid: usize,
    /// Set to true if any `if` branch or `?:` ternary was simplified, which may expose new
    /// constant folding opportunities on a second pass.
    simplified_branch: bool,
}

impl<'a> Folder<'a, '_> {
    fn emit_edit(&mut self, start: usize, end: usize, mut replacement: String) {
        let bs = ByteSpan::new(start, end);
        if !self.occupied.try_insert(bs) {
            return;
        }
        // Audit #17 C9: parenthesize bare numeric literals before `.` (e.g. `o.n.foo` -> `(5).foo`,
        // never invalid syntax `5.foo`!).
        if !replacement.is_empty()
            && replacement.as_bytes()[0].is_ascii_digit()
            && !replacement.starts_with('(')
            && self.source[end..].trim_start().starts_with('.')
        {
            replacement = format!("({replacement})");
        }
        self.edits.push(TextEdit::new(start, end, replacement));
    }

    /// Walk statements in a function body or block, pruning unreachable statements after an
    /// unconditional `return` or `throw` whenever the dead tail contains no hoisted `var`
    /// or `function` declarations. Unlocks single-return inlining after `ipsccp` + `const_fold`.
    fn walk_stmts_pruning_dead_tail(&mut self, stmts: &[Statement<'a>]) {
        for (idx, stmt) in stmts.iter().enumerate() {
            self.visit_statement(stmt);
            if matches!(
                stmt,
                Statement::ReturnStatement(_) | Statement::ThrowStatement(_)
            ) && idx + 1 < stmts.len()
            {
                let tail = &stmts[idx + 1..];
                if !tail.iter().any(has_hoisted_var_or_func) {
                    let start = tail[0].span().start as usize;
                    let end = tail[tail.len() - 1].span().end as usize;
                    self.emit_edit(start, end, String::new());
                    self.simplified_branch = true;
                    break;
                }
            }
        }
    }
}

impl<'a> Visit<'a> for Folder<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), pred);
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

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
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
        self.walk_stmts_pruning_dead_tail(&body.statements);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let pred = |n: &str| self.env.contains_key(n);
        for s in &block.body {
            push_stmt_local_names_filtered(s, &mut self.scope, &pred);
        }
        self.walk_stmts_pruning_dead_tail(&block.body);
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

    fn visit_if_statement(&mut self, stmt: &oxc_ast::ast::IfStatement<'a>) {
        if let Some(test_val) = eval_const_prim(&stmt.test, self.env, &self.scope) {
            let sp = stmt.span();
            let untaken = if test_val.is_truthy() {
                stmt.alternate.as_ref()
            } else {
                Some(&stmt.consequent)
            };
            // R10-8: Do NOT delete an untaken branch containing hoisted `var`/`function`!
            if untaken.is_none_or(|s| !has_hoisted_var_or_func(s)) {
                let live_opt = if test_val.is_truthy() {
                    Some(&stmt.consequent)
                } else {
                    stmt.alternate.as_ref()
                };
                self.simplified_branch = true;
                if let Some(live) = live_opt {
                    let ls = live.span();
                    let needs_braces =
                        matches!(live, Statement::IfStatement(inner) if inner.alternate.is_none());
                    if needs_braces {
                        let raw = &self.source[ls.start as usize..ls.end as usize];
                        self.emit_edit(sp.start as usize, sp.end as usize, format!("{{{raw}}}"));
                    } else {
                        // Trim only the prefix `if (...) ` and optional trailing ` else ...`,
                        // leaving the surviving branch untouched in-place so SourceMap tokens
                        // remain exact AND inner expressions can fold in the same pass!
                        self.emit_edit(sp.start as usize, ls.start as usize, String::new());
                        if ls.end < sp.end {
                            self.emit_edit(ls.end as usize, sp.end as usize, String::new());
                        }
                        self.visit_statement(live);
                    }
                } else {
                    // Emit `;` (empty statement), never `""`, so `if (x) if (false) foo(); bar();`
                    // becomes `if (x) ; bar();` instead of `if (x) bar();`!
                    self.emit_edit(sp.start as usize, sp.end as usize, ";".to_string());
                }
                return;
            }
        }
        walk::walk_if_statement(self, stmt);
    }

    fn visit_conditional_expression(&mut self, it: &oxc_ast::ast::ConditionalExpression<'a>) {
        if let Some(test_val) = eval_const_prim(&it.test, self.env, &self.scope) {
            let sp = it.span();
            let chosen = if test_val.is_truthy() {
                &it.consequent
            } else {
                &it.alternate
            };
            let cs = chosen.span();
            let raw = &self.source[cs.start as usize..cs.end as usize];
            // ECMA-262: `ConditionalExpression` calls `GetValue` on the chosen branch, stripping
            // any Reference Record! `(true ? o.m : null)()` MUST bind `this = undefined`, NOT `o`,
            // and `(true ? eval : null)(s)` MUST be indirect eval, NOT direct eval.
            let needs_deref = matches!(
                unwrap_parens(chosen),
                Expression::StaticMemberExpression(_)
                    | Expression::ComputedMemberExpression(_)
                    | Expression::PrivateFieldExpression(_)
            ) || matches!(unwrap_parens(chosen), Expression::Identifier(id) if id.name == "eval");
            let repl = if needs_deref {
                format!("(0,{raw})")
            } else {
                format!("({raw})")
            };
            self.simplified_branch = true;
            self.emit_edit(sp.start as usize, sp.end as usize, repl);
            return;
        }
        walk::walk_conditional_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // Static `.includes(x)` unrolling for <= 8 primitive items (R10-9: reject SpreadElement!)
        if !self.env.is_empty()
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&it.callee)
            && me.property.name.as_str() == "includes"
            && it.arguments.len() == 1
            && let Some(arg) = it.arguments[0].as_expression()
            && let Some(ConstValue::Arr(items)) = eval_const_ref(&me.object, self.env, &self.scope)
            && !items.is_empty()
            && items.len() <= 8
            && items.iter().all(|v| matches!(v, ConstValue::Prim(_)))
        {
            let arg_span = arg.span();
            let arg_src = &self.source[arg_span.start as usize..arg_span.end as usize];
            let v = format!("__ak_m{}", self.uid);
            self.uid += 1;
            let checks: Vec<String> = items
                .iter()
                .filter_map(|val| match val {
                    ConstValue::Prim(p) => Some(format!("{v} === {}", p.to_js_literal())),
                    _ => None,
                })
                .collect();
            let sp = it.span();
            self.emit_edit(
                sp.start as usize,
                sp.end as usize,
                format!("((({v}) => {})({arg_src}))", checks.join(" || ")),
            );
            return;
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if self.env.is_empty() {
            return;
        }
        // Fast path: `ident.prop` (99% of static member reads)
        if let Expression::Identifier(id) = unwrap_parens(&me.object) {
            let name = id.name.as_str();
            if let Some(val) = self.env.get(name)
                && !self.scope.is_shadowed(name)
            {
                let prop = me.property.name.as_str();
                let lit = match val {
                    ConstValue::Obj(map) => match map.get(prop) {
                        Some(ConstValue::Prim(p)) => Some(p.to_js_literal()),
                        _ => None,
                    },
                    ConstValue::Arr(arr) if prop == "length" => {
                        Some(ConstPrim::Num(arr.len() as f64).to_js_literal())
                    }
                    _ => None,
                };
                if let Some(rep) = lit {
                    let sp = me.span();
                    self.emit_edit(sp.start as usize, sp.end as usize, rep);
                    return;
                }
            }
            return;
        }
        if let Some(val) = eval_const_ref(&me.object, self.env, &self.scope) {
            let prop = me.property.name.as_str();
            let lit = match val {
                ConstValue::Obj(map) => match map.get(prop) {
                    Some(ConstValue::Prim(p)) => Some(p.to_js_literal()),
                    _ => None,
                },
                ConstValue::Arr(arr) if prop == "length" => {
                    Some(ConstPrim::Num(arr.len() as f64).to_js_literal())
                }
                _ => None,
            };
            if let Some(rep) = lit {
                let sp = me.span();
                self.emit_edit(sp.start as usize, sp.end as usize, rep);
                return;
            }
        }
        walk::walk_static_member_expression(self, me);
    }
}

#[derive(Debug)]
pub struct ConstFoldOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
    /// True when a branch (`if` / `?:`) was simplified, so a second pass may uncover
    /// further folding opportunities; false when edits are pure value substitutions.
    pub needs_fixpoint: bool,
}

fn to_mir_const_value(val: ConstValue) -> alloyc_mir::ConstValue {
    match val {
        ConstValue::Prim(ConstPrim::Str(s)) => {
            alloyc_mir::ConstValue::Prim(alloyc_mir::ConstPrim::Str(s))
        }
        ConstValue::Prim(ConstPrim::Num(n)) => {
            alloyc_mir::ConstValue::Prim(alloyc_mir::ConstPrim::Num(n))
        }
        ConstValue::Prim(ConstPrim::Bool(b)) => {
            alloyc_mir::ConstValue::Prim(alloyc_mir::ConstPrim::Bool(b))
        }
        ConstValue::Prim(ConstPrim::Null) => {
            alloyc_mir::ConstValue::Prim(alloyc_mir::ConstPrim::Null)
        }
        ConstValue::Prim(ConstPrim::Undef) => {
            alloyc_mir::ConstValue::Prim(alloyc_mir::ConstPrim::Undefined)
        }
        ConstValue::Obj(map) => alloyc_mir::ConstValue::Obj(
            map.into_iter()
                .map(|(k, v)| (k, to_mir_const_value(v)))
                .collect(),
        ),
        ConstValue::Arr(items) => {
            alloyc_mir::ConstValue::Arr(items.into_iter().map(to_mir_const_value).collect())
        }
    }
}

fn collect_top_level_decls<'a>(program: &'a Program<'a>) -> FxHashSet<&'a str> {
    let mut top_decls = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    top_decls.insert(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    top_decls.insert(id.name.as_str());
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                top_decls.insert(sp.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                top_decls.insert(d.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(
                                n,
                            ) => {
                                top_decls.insert(n.local.name.as_str());
                            }
                        }
                    }
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                        top_decls.insert(id.name.as_str());
                    }
                }
            }
            _ => {}
        }
    }
    top_decls
}

/// Build the sound top-level immutable constant environment (`const` and unmutated
/// single-declaration `let`/`var` whose container never escapes or aliases).
pub fn collect_immutable_const_env(
    program: &Program<'_>,
) -> FxHashMap<String, alloyc_mir::ConstValue> {
    let mut candidates: FxHashSet<&str> = FxHashSet::default();
    let top_decls = collect_top_level_decls(program);
    let mut decl_counts: FxHashMap<&str, usize> = FxHashMap::default();
    let mut var_decl_stmt_idx: FxHashMap<&str, usize> = FxHashMap::default();
    let mut candidate_stmts: Vec<(usize, &str, VariableDeclarationKind, &Expression<'_>)> =
        Vec::new();

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        for d in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            let name = id.name.as_str();
            *decl_counts.entry(name).or_insert(0) += 1;
            if let Some(init) = &d.init
                && is_potentially_const_expr(init)
            {
                candidates.insert(name);
                if vd.kind == VariableDeclarationKind::Var {
                    var_decl_stmt_idx.insert(name, stmt_idx);
                }
                candidate_stmts.push((stmt_idx, name, vd.kind, init));
            }
        }
    }

    let mut scan = MutationAndEscapeScan {
        candidates: &candidates,
        top_decls: &top_decls,
        mutated: FxHashSet::default(),
        container_escaped: FxHashSet::default(),
        spread_roots: FxHashSet::default(),
        read_paths: FxHashMap::default(),
        includes_paths: FxHashMap::default(),
        fold_used_candidates: FxHashSet::default(),
        saw_literal_fold_site: false,
        scope: ScopeStack::new(),
        in_function: false,
        var_read_in_hoisted_fn: FxHashSet::default(),
        var_read_before_decl: FxHashSet::default(),
        var_decl_stmt_idx: &var_decl_stmt_idx,
        cur_stmt_idx: 0,
        first_call_stmt_idx: None,
    };

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        scan.cur_stmt_idx = stmt_idx;
        scan.visit_statement(stmt);
    }

    let mut env: FxHashMap<&str, ConstValue> = FxHashMap::default();
    let empty_scope = ScopeStack::new();
    for &(stmt_idx, name, kind, init) in &candidate_stmts {
        if decl_counts.get(name).copied().unwrap_or(0) > 1 {
            continue;
        }
        if scan.mutated.contains(name) {
            continue;
        }
        if kind == VariableDeclarationKind::Var {
            if scan.var_read_before_decl.contains(name) {
                continue;
            }
            if scan.var_read_in_hoisted_fn.contains(name)
                && scan
                    .first_call_stmt_idx
                    .is_some_and(|first_call| first_call < stmt_idx)
            {
                continue;
            }
        }
        if let Some(val) = eval_const(init, &env, &empty_scope, 0) {
            let is_container = !matches!(val, ConstValue::Prim(_));
            if is_container && is_container_escaped_or_aliased(name, &val, &scan) {
                continue;
            }
            env.insert(name, val);
        }
    }

    env.into_iter()
        .map(|(k, v)| (k.to_string(), to_mir_const_value(v)))
        .collect()
}

/// Compute whole-program constant folding + dead branch elimination edits on a single pass.
/// Sound against Audit #10 R10-7 (escaped/mutated containers, nested object/array aliases,
/// `delete cfg.k`, `for..in`/`for..of` mutations), R10-8 (hoisted `var`/`function` in untaken
/// branches), and R10-9 (hoisted `var` read before assignment).
fn is_pure_literal_data(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_some_and(is_pure_literal_data)),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(op) => {
                matches!(
                    op.key,
                    PropertyKey::StaticIdentifier(_)
                        | PropertyKey::StaticStringLiteral(_)
                        | PropertyKey::StringLiteral(_)
                        | PropertyKey::NumericLiteral(_)
                ) && is_pure_literal_data(&op.value)
            }
            _ => false,
        }),
        _ => false,
    }
}

/// True when a top-level `new Builtin(pureLiterals...)` cannot invoke user code or observe
/// hoisted `var` bindings (e.g. hoisted `new Headers(...)`, `new RegExp(...)`, `new Map(...)`).
fn is_pure_top_level_builtin_new(
    ne: &oxc_ast::ast::NewExpression<'_>,
    top_decls: &FxHashSet<&str>,
) -> bool {
    let Expression::Identifier(id) = unwrap_parens(&ne.callee) else {
        return false;
    };
    let name = id.name.as_str();
    if top_decls.contains(name) {
        return false;
    }
    if !matches!(
        name,
        "Headers" | "RegExp" | "TextEncoder" | "TextDecoder" | "Map" | "Set"
    ) {
        return false;
    }
    ne.arguments
        .iter()
        .all(|a| a.as_expression().is_some_and(is_pure_literal_data))
}

/// True when a top-level call is `Object.create(null)` or
/// `Object.assign(Object.create(null), { pureLiterals... })` with unshadowed `Object`.
fn is_pure_top_level_builtin_call(call: &CallExpression<'_>, top_decls: &FxHashSet<&str>) -> bool {
    if call.optional || top_decls.contains("Object") {
        return false;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return false;
    };
    if me.optional {
        return false;
    }
    let Expression::Identifier(obj) = unwrap_parens(&me.object) else {
        return false;
    };
    if obj.name.as_str() != "Object" {
        return false;
    }
    match me.property.name.as_str() {
        "create" => {
            call.arguments.len() == 1
                && matches!(
                    call.arguments[0].as_expression().map(unwrap_parens),
                    Some(Expression::NullLiteral(_))
                )
        }
        "assign" => {
            call.arguments.len() == 2
                && matches!(
                    call.arguments[0].as_expression().map(unwrap_parens),
                    Some(Expression::CallExpression(inner)) if is_pure_top_level_builtin_call(inner, top_decls)
                )
                && call.arguments[1]
                    .as_expression()
                    .is_some_and(is_pure_literal_data)
        }
        _ => false,
    }
}

pub fn run_const_fold_pass(program: &Program<'_>, source: &str) -> ConstFoldOutput {
    // Pass 1: Collect ONLY top-level `const`/`let`/`var` candidates whose initializer can
    // possibly evaluate to a compile-time constant!
    let mut candidates: FxHashSet<&str> = FxHashSet::default();
    let mut top_decls: FxHashSet<&str> = FxHashSet::default();
    let mut decl_counts: FxHashMap<&str, usize> = FxHashMap::default();
    let mut var_decl_stmt_idx: FxHashMap<&str, usize> = FxHashMap::default();
    let mut candidate_stmts: Vec<(usize, &str, VariableDeclarationKind, &Expression<'_>)> =
        Vec::new();

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    top_decls.insert(id.name.as_str());
                }
                continue;
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    top_decls.insert(id.name.as_str());
                }
                continue;
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                top_decls.insert(sp.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                top_decls.insert(d.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(
                                n,
                            ) => {
                                top_decls.insert(n.local.name.as_str());
                            }
                        }
                    }
                }
                continue;
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let name = id.name.as_str();
                    top_decls.insert(name);
                    *decl_counts.entry(name).or_insert(0) += 1;
                    if let Some(init) = &d.init
                        && is_potentially_const_expr(init)
                    {
                        candidates.insert(name);
                        if vd.kind == VariableDeclarationKind::Var {
                            var_decl_stmt_idx.insert(name, stmt_idx);
                        }
                        candidate_stmts.push((stmt_idx, name, vd.kind, init));
                    }
                }
            }
            _ => continue,
        }
    }

    // Pass 2: Scan whole AST for mutations, container escapes, nested reads, and R10-9 hoisted `var` reads!
    let mut scan = MutationAndEscapeScan {
        candidates: &candidates,
        top_decls: &top_decls,
        mutated: FxHashSet::default(),
        container_escaped: FxHashSet::default(),
        spread_roots: FxHashSet::default(),
        read_paths: FxHashMap::default(),
        includes_paths: FxHashMap::default(),
        fold_used_candidates: FxHashSet::default(),
        saw_literal_fold_site: false,
        scope: ScopeStack::new(),
        in_function: false,
        var_read_in_hoisted_fn: FxHashSet::default(),
        var_read_before_decl: FxHashSet::default(),
        var_decl_stmt_idx: &var_decl_stmt_idx,
        cur_stmt_idx: 0,
        first_call_stmt_idx: None,
    };

    for (stmt_idx, stmt) in program.body.iter().enumerate() {
        scan.cur_stmt_idx = stmt_idx;
        scan.visit_statement(stmt);
    }

    // Pass 3: Build immutable constant environment in declaration order.
    let mut env: FxHashMap<&str, ConstValue> = FxHashMap::default();
    let empty_scope = ScopeStack::new();
    for &(stmt_idx, name, kind, init) in &candidate_stmts {
        if decl_counts.get(name).copied().unwrap_or(0) > 1 {
            continue;
        }
        if scan.mutated.contains(name) {
            continue;
        }
        // R10-9: Top-level `var` read before its declaration (or inside a hoisted function
        // invoked before its declaration) can observe `undefined`!
        if kind == VariableDeclarationKind::Var {
            if scan.var_read_before_decl.contains(name) {
                continue;
            }
            if scan.var_read_in_hoisted_fn.contains(name)
                && scan
                    .first_call_stmt_idx
                    .is_some_and(|first_call| first_call < stmt_idx)
            {
                continue;
            }
        }
        if let Some(val) = eval_const(init, &env, &empty_scope, 0) {
            let is_container = !matches!(val, ConstValue::Prim(_));
            if is_container && is_container_escaped_or_aliased(name, &val, &scan) {
                continue;
            }
            env.insert(name, val);
        }
    }

    // Keep only env entries actually referenced at a fold-eligible site so Folder skips
    // dead constant bindings.
    env.retain(|k, _| scan.fold_used_candidates.contains(k));
    if env.is_empty() && !scan.saw_literal_fold_site {
        return ConstFoldOutput {
            edits: Vec::new(),
            compiled_sites: 0,
            needs_fixpoint: false,
        };
    }

    // Pass 4: Fold expressions and dead branches!
    let mut folder = Folder {
        source,
        env: &env,
        scope: ScopeStack::new(),
        occupied: SpanSet::new(),
        edits: Vec::new(),
        uid: 0,
        simplified_branch: false,
    };
    for stmt in &program.body {
        // Don't fold inside the RHS of a constant's own declaration if it's a top-level VariableDeclaration
        // that we already captured in `env`? Actually folding expressions inside non-literal RHS is safe
        // and desirable (e.g. `const X = CFG.a + 1`), so visit all statements.
        folder.visit_statement(stmt);
    }

    let compiled_sites = folder.edits.len();
    ConstFoldOutput {
        edits: folder.edits,
        compiled_sites,
        needs_fixpoint: folder.simplified_branch,
    }
}
