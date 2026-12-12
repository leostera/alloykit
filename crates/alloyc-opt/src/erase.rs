use crate::sourcemap::EditOffsetChain;
use alloyc_adapter::provenance::classify_source_path;
use alloyc_adapter::ProvenanceIndex;
use alloyc_mir::{push_binding_names_filtered, ScopeStack, TextEdit};
use oxc_ast::ast::{
    BindingPattern, ClassElement, Expression, ObjectPropertyKind, Program, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

/// Framework-supplied marker substrings declaring which top-level init statements and
/// unmapped library declarations belong to erased packages. Passed in from `BundleAdapter`
/// results so `alloyc-opt` remains 100% framework-agnostic.
#[derive(Debug, Default)]
pub struct ErasureMarkers<'a> {
    pub init_markers: &'a [&'static str],
    pub decl_markers: &'a [&'static str],
}



fn push_block_decls_filtered<'a, F: Fn(&str) -> bool>(
    stmts: &[Statement<'a>],
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    for s in stmts {
        match s {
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

/// Lexically scope-aware free-identifier reference collector that ONLY tracks identifiers
/// declared in `tracked` and reuses a single `ScopeStack` + scratch `FxHashSet` across
/// statements: ZERO `String` allocations and ZERO per-statement hash table allocations.
/// Preserves Day-1 soundness fix: walks parameter/catch/destructuring default initializers
/// and computed property keys BEFORE binding their own identifiers into `self.scope`.
struct FilteredRefCollector<'a, 'b, V> {
    tracked: &'b FxHashMap<&'a str, V>,
    refs: &'b mut FxHashSet<&'a str>,
    scope: &'b mut ScopeStack<'a>,
}

impl<'a, V> FilteredRefCollector<'a, '_, V> {
    fn visit_binding_pattern_refs(&mut self, pat: &BindingPattern<'a>) {
        match pat {
            BindingPattern::BindingIdentifier(_) => {}
            BindingPattern::ObjectPattern(obj) => {
                for prop in &obj.properties {
                    if prop.key.is_expression() {
                        self.visit_property_key(&prop.key);
                    }
                    self.visit_binding_pattern_refs(&prop.value);
                }
                if let Some(rest) = &obj.rest {
                    self.visit_binding_pattern_refs(&rest.argument);
                }
            }
            BindingPattern::ArrayPattern(arr) => {
                for elem in &arr.elements {
                    if let Some(bp) = elem.as_binding_pattern() {
                        self.visit_binding_pattern_refs(bp);
                    }
                }
                if let Some(rest) = &arr.rest {
                    self.visit_binding_pattern_refs(&rest.argument);
                }
            }
            BindingPattern::AssignmentPattern(assign) => {
                self.visit_expression(&assign.right);
                self.visit_binding_pattern_refs(&assign.left);
            }
        }
    }

    fn visit_formal_params_and_bind(&mut self, params: &oxc_ast::ast::FormalParameters<'a>) {
        let tracked = self.tracked;
        for p in &params.items {
            self.visit_binding_pattern_refs(&p.pattern);
            if let Some(init) = &p.initializer {
                self.visit_expression(init);
            }
            let pred = |n: &str| tracked.contains_key(n);
            push_binding_names_filtered(&p.pattern, self.scope, &pred);
        }
        if let Some(rest) = &params.rest {
            self.visit_binding_pattern_refs(&rest.rest.argument);
            let pred = |n: &str| tracked.contains_key(n);
            push_binding_names_filtered(&rest.rest.argument, self.scope, &pred);
        }
    }
}

impl<'a, V> Visit<'a> for FilteredRefCollector<'a, '_, V> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        _flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            let tracked = self.tracked;
            self.scope.push_if(id.name.as_str(), |n| tracked.contains_key(n));
        }
        self.visit_formal_params_and_bind(&func.params);
        if let Some(body) = &func.body {
            self.visit_function_body(body);
        }
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        self.visit_formal_params_and_bind(&arrow.params);
        self.visit_arrow_function_body(&arrow.body);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let tracked = self.tracked;
        let pred = |n: &str| tracked.contains_key(n);
        push_block_decls_filtered(&body.statements, self.scope, &pred);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let tracked = self.tracked;
        let pred = |n: &str| tracked.contains_key(n);
        push_block_decls_filtered(&block.body, self.scope, &pred);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            self.visit_binding_pattern_refs(&param.pattern);
            let tracked = self.tracked;
            let pred = |n: &str| tracked.contains_key(n);
            push_binding_names_filtered(&param.pattern, self.scope, &pred);
        }
        self.visit_block_statement(&clause.body);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            let tracked = self.tracked;
            for d in &vd.declarations {
                self.visit_binding_pattern_refs(&d.id);
                if let Some(init) = &d.init {
                    self.visit_expression(init);
                }
                let pred = |n: &str| tracked.contains_key(n);
                push_binding_names_filtered(&d.id, self.scope, &pred);
            }
        } else if let Some(init) = &stmt.init {
            self.visit_for_statement_init(init);
        }
        if let Some(test) = &stmt.test {
            self.visit_expression(test);
        }
        if let Some(update) = &stmt.update {
            self.visit_expression(update);
        }
        self.visit_statement(&stmt.body);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        self.visit_expression(&stmt.right);
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            let tracked = self.tracked;
            for d in &vd.declarations {
                self.visit_binding_pattern_refs(&d.id);
                if let Some(init) = &d.init {
                    self.visit_expression(init);
                }
                let pred = |n: &str| tracked.contains_key(n);
                push_binding_names_filtered(&d.id, self.scope, &pred);
            }
        } else {
            self.visit_for_statement_left(&stmt.left);
        }
        self.visit_statement(&stmt.body);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        self.visit_expression(&stmt.right);
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            let tracked = self.tracked;
            for d in &vd.declarations {
                self.visit_binding_pattern_refs(&d.id);
                if let Some(init) = &d.init {
                    self.visit_expression(init);
                }
                let pred = |n: &str| tracked.contains_key(n);
                push_binding_names_filtered(&d.id, self.scope, &pred);
            }
        } else {
            self.visit_for_statement_left(&stmt.left);
        }
        self.visit_statement(&stmt.body);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.tracked.contains_key(name) && !self.scope.is_shadowed(name) {
            self.refs.insert(name);
        }
    }
}

/// Demand-driven statement reference cache: AST bodies of unreachable dead library
/// declarations (e.g. megabytes of dead framework chunks) are NEVER walked!
struct LazyStmtRefs<'a, 'b> {
    body: &'a [Statement<'a>],
    defs_by_name: &'b FxHashMap<&'a str, Vec<usize>>,
    cache: Vec<Option<Vec<&'a str>>>,
    scope: ScopeStack<'a>,
    scratch: FxHashSet<&'a str>,
}

impl<'a, 'b> LazyStmtRefs<'a, 'b> {
    fn new(body: &'a [Statement<'a>], defs_by_name: &'b FxHashMap<&'a str, Vec<usize>>) -> Self {
        Self {
            body,
            defs_by_name,
            cache: vec![None; body.len()],
            scope: ScopeStack::new(),
            scratch: FxHashSet::default(),
        }
    }

    fn ensure(&mut self, idx: usize) {
        if self.cache[idx].is_some() {
            return;
        }
        self.scratch.clear();
        let mark = self.scope.mark();
        let mut c = FilteredRefCollector {
            tracked: self.defs_by_name,
            refs: &mut self.scratch,
            scope: &mut self.scope,
        };
        c.visit_statement(&self.body[idx]);
        self.scope.pop_to(mark);
        let refs = if self.scratch.is_empty() {
            Vec::new()
        } else {
            self.scratch.iter().copied().collect()
        };
        self.cache[idx] = Some(refs);
    }

    #[inline]
    fn get_or_compute(&mut self, idx: usize) -> &[&'a str] {
        self.ensure(idx);
        self.cache[idx].as_deref().unwrap_or(&[])
    }
}

fn collect_binding_names<'a>(pat: &BindingPattern<'a>, out: &mut Vec<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    collect_binding_names(bp, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => collect_binding_names(&assign.left, out),
    }
}

fn is_namespace_guard_target(text: &str) -> Option<&str> {
    let stripped_semi = text.trim().trim_end_matches(';').trim();
    let (lhs, rhs) = stripped_semi
        .split_once("||")
        .or_else(|| stripped_semi.split_once("??"))?;
    let lhs = lhs.trim();
    let rhs = rhs.trim();
    if lhs.is_empty()
        || !lhs
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
    {
        return None;
    }
    let inner = rhs.strip_prefix('(')?.strip_suffix(')')?;
    let rest = inner.strip_prefix(lhs)?.trim();
    if rest == "={}" || rest == "= {}" {
        Some(lhs)
    } else {
        None
    }
}

/// Collect top-level identifiers assigned inside an esbuild `__esm(...)` wrapper body
/// (e.g. `var init_x = __esm({ "..."() { openapiVendorMap = new Map(); } })`), so if ANY
/// assigned outer variable remains live, both `init_x` and its top-level `init_x();` call
/// stay live too.
fn collect_esm_assigned_outer_vars<'a>(
    stmt: &'a Statement<'a>,
    defs_by_name: &FxHashMap<&'a str, Vec<usize>>,
) -> Vec<&'a str> {
    let Statement::VariableDeclaration(vd) = stmt else {
        return Vec::new();
    };
    let has_esm_call = vd.declarations.iter().any(|d| {
        matches!(
            d.init.as_ref().map(|e| e.without_parentheses()),
            Some(Expression::CallExpression(c))
                if matches!(c.callee.without_parentheses(), Expression::Identifier(id) if id.name.as_str() == "__esm")
        )
    });
    if !has_esm_call {
        return Vec::new();
    }

    struct AssignScan<'a, 'b> {
        defs: &'b FxHashMap<&'a str, Vec<usize>>,
        out: Vec<&'a str>,
        seen: FxHashSet<&'a str>,
    }
    impl<'a> Visit<'a> for AssignScan<'a, '_> {
        fn visit_simple_assignment_target(
            &mut self,
            it: &oxc_ast::ast::SimpleAssignmentTarget<'a>,
        ) {
            if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = it {
                let name = id.name.as_str();
                if self.defs.contains_key(name) && self.seen.insert(name) {
                    self.out.push(name);
                }
            }
            walk::walk_simple_assignment_target(self, it);
        }
        fn visit_assignment_target_property_identifier(
            &mut self,
            it: &oxc_ast::ast::AssignmentTargetPropertyIdentifier<'a>,
        ) {
            let name = it.binding.name.as_str();
            if self.defs.contains_key(name) && self.seen.insert(name) {
                self.out.push(name);
            }
            walk::walk_assignment_target_property_identifier(self, it);
        }
    }

    let mut scan = AssignScan {
        defs: defs_by_name,
        out: Vec::new(),
        seen: FxHashSet::default(),
    };
    scan.visit_statement(stmt);
    scan.out
}

/// Extract the callee identifier of a bare top-level `init_foo();` call statement so that
/// if `init_foo` survives erasure, its top-level invocation `init_foo();` is revived too.
fn extract_zero_arg_init_call<'a>(stmt: &'a Statement<'a>) -> Option<&'a str> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let Expression::CallExpression(call) = es.expression.without_parentheses() else {
        return None;
    };
    if !call.arguments.is_empty() {
        return None;
    }
    let Expression::Identifier(id) = call.callee.without_parentheses() else {
        return None;
    };
    if id.name.as_str().starts_with("init_") {
        Some(id.name.as_str())
    } else {
        None
    }
}

/// If `stmt` is an esbuild `var init_X = __esm({ "<path>"() { ... } })` or
/// `var require_X = __commonJS({ "<path>"(...) { ... } })`, return `(var_name, path_key)`.
fn extract_esm_or_cjs_wrapper_path<'a>(stmt: &'a Statement<'a>) -> Option<(&'a str, &'a str)> {
    let Statement::VariableDeclaration(vd) = stmt else {
        return None;
    };
    if vd.declarations.len() != 1 {
        return None;
    }
    let decl = &vd.declarations[0];
    let BindingPattern::BindingIdentifier(id) = &decl.id else {
        return None;
    };
    let Expression::CallExpression(call) = decl.init.as_ref()?.without_parentheses() else {
        return None;
    };
    let Expression::Identifier(callee) = call.callee.without_parentheses() else {
        return None;
    };
    if !matches!(callee.name.as_str(), "__esm" | "__commonJS") {
        return None;
    }
    let Expression::ObjectExpression(obj) = call.arguments.first()?.as_expression()?.without_parentheses() else {
        return None;
    };
    if obj.properties.len() != 1 {
        return None;
    }
    let key = match &obj.properties[0] {
        ObjectPropertyKind::ObjectProperty(prop) => &prop.key,
        ObjectPropertyKind::MethodProperty(m) => &m.key,
        ObjectPropertyKind::SpreadProperty(_) => return None,
    };
    let (oxc_ast::ast::PropertyKey::StaticStringLiteral(s)
    | oxc_ast::ast::PropertyKey::StringLiteral(s)) = key
    else {
        return None;
    };
    Some((id.name.as_str(), s.value.as_str()?))
}

fn is_known_lib_init(text: &str, markers: &ErasureMarkers<'_>) -> bool {
    let t = text.trim();
    t.contains("__export(")
        || markers.init_markers.iter().any(|m| t.contains(m))
        || is_namespace_guard_target(t).is_some()
}

fn is_pure_class_elements(elements: &[ClassElement<'_>]) -> bool {
    elements.iter().all(|el| match el {
        ClassElement::StaticBlock(_) => false,
        ClassElement::PropertyDefinition(p) => {
            !p.key.is_expression()
                && (!p.r#static
                    || p.value
                        .as_ref()
                        .is_none_or(is_pure_initializer_expr))
        }
        ClassElement::MethodDefinition(m) => !m.key.is_expression(),
        ClassElement::AccessorProperty(a) => {
            !a.key.is_expression()
                && (!a.r#static
                    || a.value
                        .as_ref()
                        .is_none_or(is_pure_initializer_expr))
        }
        ClassElement::TSIndexSignature(_) => true,
    })
}

/// Pure top-level initializer check: safe to drop even in mutual cycles (`HonoRequest <-> parseBody`)
/// when another symbol from the same package survives.
fn is_pure_initializer_expr(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::ParenthesizedExpression(p) => is_pure_initializer_expr(&p.expression),
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::Identifier(id) => matches!(id.name.as_str(), "undefined" | "NaN" | "Infinity"),
        Expression::TemplateLiteral(t) => t.expressions.iter().all(is_pure_initializer_expr),
        Expression::ClassExpression(c) => {
            c.heritage
                .as_ref()
                .is_none_or(|h| matches!(&h.expression, Expression::Identifier(_)))
                && is_pure_class_elements(&c.body.body)
        }
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_none_or(is_pure_initializer_expr)),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| match prop {
            ObjectPropertyKind::ObjectProperty(p) => {
                !p.key.is_expression() && is_pure_initializer_expr(&p.value)
            }
            ObjectPropertyKind::MethodProperty(m) => !m.key.is_expression(),
            ObjectPropertyKind::SpreadProperty(_) => false,
        }),
        Expression::UnaryExpression(u) => is_pure_initializer_expr(&u.argument),
        Expression::CallExpression(call) => {
            if let Expression::Identifier(id) = &call.callee
                && id.name.as_str() == "Symbol"
            {
                return call
                    .arguments
                    .iter()
                    .all(|a| a.as_expression().is_some_and(is_pure_initializer_expr));
            }
            if let Expression::StaticMemberExpression(me) = &call.callee
                && let Expression::Identifier(obj) = &me.object
                && obj.name.as_str() == "Object"
                && matches!(me.property.name.as_str(), "freeze" | "create")
            {
                return call
                    .arguments
                    .iter()
                    .all(|a| a.as_expression().is_some_and(is_pure_initializer_expr));
            }
            false
        }
        Expression::NewExpression(ne) => {
            if let Expression::Identifier(id) = &ne.callee
                && matches!(id.name.as_str(), "RegExp" | "Set" | "Map" | "WeakMap" | "WeakSet")
            {
                return ne
                    .arguments
                    .iter()
                    .all(|a| a.as_expression().is_some_and(is_pure_initializer_expr));
            }
            false
        }
        _ => false,
    }
}

fn is_pure_top_level_decl_stmt(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::FunctionDeclaration(_) => true,
        Statement::ClassDeclaration(c) => {
            c.heritage
                .as_ref()
                .is_none_or(|h| matches!(&h.expression, Expression::Identifier(_)))
                && is_pure_class_elements(&c.body.body)
        }
        Statement::VariableDeclaration(vd) => vd
            .declarations
            .iter()
            .all(|d| d.init.as_ref().is_none_or(is_pure_initializer_expr)),
        _ => false,
    }
}

fn looks_like_erased_lib_decl(text: &str, markers: &ErasureMarkers<'_>) -> bool {
    text.contains("/* @__PURE__ */")
        || text.contains("/*#__PURE__*/")
        || text.contains("__esm(")
        || text.contains("__commonJS(")
        || markers.decl_markers.iter().any(|m| text.contains(m))
}

/// Identify bundler `__export` runtime helper identifiers (both unminified `__export`
/// and minified esbuild helpers like `be = (e, r) => { for (var i in r) Oe(e, i, { get: r[i], enumerable: !0 }) }`).
/// R10-2 sound: never matches user `register(r, map) { Object.assign(r, map) }`.
fn collect_export_helper_names<'a>(
    program: &'a Program<'a>,
    source: &str,
) -> FxHashSet<&'a str> {
    let mut helpers = FxHashSet::default();
    helpers.insert("__export");
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        let sp = init.span();
                        if sp.end - sp.start > 1024 {
                            continue;
                        }
                        let t = &source[sp.start as usize..sp.end as usize];
                        if t.contains("enumerable")
                            && t.contains("get:")
                            && (t.contains("for(") || t.contains("for ("))
                        {
                            helpers.insert(id.name.as_str());
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    let sp = f.span();
                    if sp.end - sp.start > 1024 {
                        continue;
                    }
                    let t = &source[sp.start as usize..sp.end as usize];
                    if t.contains("enumerable")
                        && t.contains("get:")
                        && (t.contains("for(") || t.contains("for ("))
                    {
                        helpers.insert(id.name.as_str());
                    }
                }
            }
            _ => {}
        }
    }
    helpers
}

/// Extract the target namespace identifier `ns` from `__export(ns, { ... })`,
/// minified `be(ns, { ... })`, or namespace guard `Ns || (Ns = {});` / `Ns ?? (Ns = {});`.
fn extract_ns_init_target_ast<'a>(
    stmt: &'a Statement<'a>,
    text: &'a str,
    export_helpers: &FxHashSet<&str>,
) -> Option<&'a str> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    if let Expression::CallExpression(call) = &es.expression
        && let Expression::Identifier(callee_id) = &call.callee
        && export_helpers.contains(callee_id.name.as_str())
        && call.arguments.len() >= 2
        && let Some(Expression::Identifier(target_id)) = call.arguments[0].as_expression()
    {
        return Some(target_id.name.as_str());
    }
    is_namespace_guard_target(text)
}

#[derive(Debug)]
pub struct EraseOutput {
    pub edits: Vec<TextEdit>,
    pub deleted_statements: usize,
}

#[inline]
fn run_bfs<'a>(
    live: &mut [bool],
    queue: &mut Vec<usize>,
    lazy_refs: &mut LazyStmtRefs<'a, '_>,
    defs_by_name: &FxHashMap<&'a str, Vec<usize>>,
) {
    while let Some(idx) = queue.pop() {
        lazy_refs.ensure(idx);
        let refs = lazy_refs.cache[idx].as_deref().unwrap_or(&[]);
        for &r in refs {
            if let Some(def_indices) = defs_by_name.get(r) {
                for &def_idx in def_indices {
                    if !live[def_idx] {
                        live[def_idx] = true;
                        queue.push(def_idx);
                    }
                }
            }
        }
    }
}

/// Check (with bounded depth <= 6 and memoization) whether a top-level declaration statement
/// belongs to an erased library when SourceMap V3 provenance is unavailable. Only inspects
/// statements reachable from impure top-level declarations, never walking dead library chunks.
#[allow(clippy::too_many_arguments)]
fn is_transitively_lib_decl<'a>(
    idx: usize,
    depth: u8,
    body: &'a [Statement<'a>],
    source: &str,
    markers: &ErasureMarkers<'_>,
    export_ns_targets: &FxHashSet<&'a str>,
    stmt_decls: &[Vec<&'a str>],
    defs_by_name: &FxHashMap<&'a str, Vec<usize>>,
    lazy_refs: &mut LazyStmtRefs<'a, '_>,
    memo: &mut [u8], // 0 = unknown, 1 = false, 2 = true, 3 = visiting
) -> bool {
    match memo[idx] {
        1 => return false,
        2 => return true,
        3 => return false,
        _ => {}
    }

    let stmt = &body[idx];
    if !matches!(
        stmt,
        Statement::VariableDeclaration(_)
            | Statement::FunctionDeclaration(_)
            | Statement::ClassDeclaration(_)
    ) {
        memo[idx] = 1;
        return false;
    }

    let span = stmt.span();
    let text = &source[span.start as usize..span.end as usize];
    if looks_like_erased_lib_decl(text, markers)
        || is_known_lib_init(text, markers)
        || stmt_decls[idx]
            .iter()
            .any(|d| export_ns_targets.contains(d))
    {
        memo[idx] = 2;
        return true;
    }

    if depth == 0 || text.contains("__ak_") {
        return false;
    }

    memo[idx] = 3;
    lazy_refs.ensure(idx);
    let mut found = false;
    let ref_len = lazy_refs.cache[idx].as_ref().map_or(0, Vec::len);
    'outer: for ri in 0..ref_len {
        let r = lazy_refs.cache[idx].as_ref().unwrap()[ri];
        if export_ns_targets.contains(r) {
            found = true;
            break;
        }
        if let Some(def_indices) = defs_by_name.get(r) {
            for &def_idx in def_indices {
                if def_idx != idx
                    && is_transitively_lib_decl(
                        def_idx,
                        depth - 1,
                        body,
                        source,
                        markers,
                        export_ns_targets,
                        stmt_decls,
                        defs_by_name,
                        lazy_refs,
                        memo,
                    )
                {
                    found = true;
                    break 'outer;
                }
            }
        }
    }

    if found {
        memo[idx] = 2;
    } else if depth >= 6 {
        memo[idx] = 1;
    } else {
        memo[idx] = 0;
    }
    found
}

/// Compute O(V + E) dead library erasure edits using demand-driven zero-copy reachability analysis.
pub fn compute_dead_library_erase<'a>(
    program: &'a Program<'a>,
    source: &'a str,
    erased_pkgs: &FxHashSet<String>,
    markers: &ErasureMarkers<'_>,
    provenance: Option<&ProvenanceIndex>,
    prefix_shift: usize,
) -> EraseOutput {
    compute_dead_library_erase_with_chain(
        program,
        source,
        erased_pkgs,
        markers,
        provenance,
        prefix_shift,
        None,
    )
}

/// Same as `compute_dead_library_erase`, but maps post-edit byte offsets back through an
/// `EditOffsetChain` when looking up original SourceMap V3 provenance (used after Pass 3
/// dead-export removal on producer chunks).
#[allow(clippy::too_many_arguments)]
pub fn compute_dead_library_erase_with_chain<'a>(
    program: &'a Program<'a>,
    source: &'a str,
    erased_pkgs: &FxHashSet<String>,
    markers: &ErasureMarkers<'_>,
    provenance: Option<&ProvenanceIndex>,
    prefix_shift: usize,
    offset_chain: Option<&EditOffsetChain>,
) -> EraseOutput {
    if erased_pkgs.is_empty() {
        return EraseOutput {
            edits: Vec::new(),
            deleted_statements: 0,
        };
    }
    let provenance = provenance.filter(|p| p.has_sourcemap());
    let map_orig = |pos: usize| -> usize {
        offset_chain.map_or_else(
            || pos.saturating_sub(prefix_shift),
            |c| c.map_to_original(pos),
        )
    };

    let n = program.body.len();
    let export_helpers = collect_export_helper_names(program, source);

    // Pass 1 (O(stmts), no body walk): collect all top-level declared names once.
    let mut stmt_decls: Vec<Vec<&'a str>> = Vec::with_capacity(n);
    let mut defs_by_name: FxHashMap<&'a str, Vec<usize>> =
        FxHashMap::with_capacity_and_hasher(n, Default::default());
    let mut export_ns_targets: FxHashSet<&'a str> = FxHashSet::default();

    for (idx, stmt) in program.body.iter().enumerate() {
        let mut ds = Vec::new();
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_binding_names(&d.id, &mut ds);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    ds.push(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    ds.push(id.name.as_str());
                }
            }
            Statement::ExpressionStatement(_) => {
                let sp = stmt.span();
                let text = &source[sp.start as usize..sp.end as usize];
                if let Some(ns) = extract_ns_init_target_ast(stmt, text, &export_helpers) {
                    export_ns_targets.insert(ns);
                }
            }
            _ => {}
        }
        for &name in &ds {
            defs_by_name.entry(name).or_default().push(idx);
        }
        stmt_decls.push(ds);
    }

    let mut lazy_refs = LazyStmtRefs::new(&program.body, &defs_by_name);
    let mut lib_memo = if provenance.is_none() {
        vec![0u8; n]
    } else {
        Vec::new()
    };

    let mut live = vec![false; n];
    let mut belongs_to_erased_pkg = vec![false; n];
    let mut is_decl_stmt = vec![false; n];
    let mut queue = Vec::with_capacity(n / 4 + 8);
    // Track `__export(ns, ...)` and `ns || (ns = {})` statements so if `ns` stays live, they stay live too!
    let mut export_init_for_ns: FxHashMap<&'a str, Vec<usize>> = FxHashMap::default();
    // Classify esbuild `__esm({ "<path>"() ... })` / `__commonJS` wrappers by their exact embedded
    // module path so non-erased packages (e.g. `@standard-community/standard-openapi/dist/valibot-*.js`)
    // are NEVER misclassified as erased `valibot` even when provenance is absent!
    let mut erased_esm_inits: FxHashSet<&'a str> = FxHashSet::default();
    let mut non_erased_esm_inits: FxHashSet<&'a str> = FxHashSet::default();
    for stmt in &program.body {
        if let Some((var_name, path_key)) = extract_esm_or_cjs_wrapper_path(stmt) {
            let pkg = classify_source_path(path_key);
            if erased_pkgs.contains(&pkg) {
                erased_esm_inits.insert(var_name);
            } else {
                non_erased_esm_inits.insert(var_name);
            }
        }
    }

    for (idx, stmt) in program.body.iter().enumerate() {
        let span = stmt.span();
        let start = span.start as usize;
        let end = span.end as usize;
        let mut is_root = false;
        let is_pure_decl = is_pure_top_level_decl_stmt(stmt);

        match stmt {
            Statement::VariableDeclaration(_) => {
                is_decl_stmt[idx] = true;
                // Keep `var init_X = __esm({ ... outerVar = ... })` alive whenever ANY
                // assigned outer variable stays live!
                for outer_var in collect_esm_assigned_outer_vars(stmt, &defs_by_name) {
                    export_init_for_ns.entry(outer_var).or_default().push(idx);
                }
                // R10-1: Side-effecting user top-level VariableDeclaration MUST remain a root!
                if !is_pure_decl {
                    if let Some(prov) = provenance {
                        let orig_pos = map_orig(start);
                        if !erased_pkgs.contains(prov.pkg_at(orig_pos)) {
                            is_root = true;
                        }
                    } else if !is_transitively_lib_decl(
                        idx,
                        6,
                        &program.body,
                        source,
                        markers,
                        &export_ns_targets,
                        &stmt_decls,
                        &defs_by_name,
                        &mut lazy_refs,
                        &mut lib_memo,
                    ) {
                        is_root = true;
                    }
                }
            }
            Statement::FunctionDeclaration(_) => {
                is_decl_stmt[idx] = true;
            }
            Statement::ClassDeclaration(_) => {
                is_decl_stmt[idx] = true;
                // R10-3: Unused class with static field side effect / static block MUST remain a root!
                if !is_pure_decl {
                    if let Some(prov) = provenance {
                        let orig_pos = map_orig(start);
                        if !erased_pkgs.contains(prov.pkg_at(orig_pos)) {
                            is_root = true;
                        }
                    } else if !is_transitively_lib_decl(
                        idx,
                        6,
                        &program.body,
                        source,
                        markers,
                        &export_ns_targets,
                        &stmt_decls,
                        &defs_by_name,
                        &mut lazy_refs,
                        &mut lib_memo,
                    ) {
                        is_root = true;
                    }
                }
            }
            Statement::ExportNamedDeclaration(_)
            | Statement::ExportDeclaration(_)
            | Statement::ExportFromDeclaration(_)
            | Statement::ExportDefaultDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::ImportDeclaration(_) => {
                is_root = true;
            }
            Statement::ExpressionStatement(_) => {
                let text = &source[start..end];
                let init_callee = extract_zero_arg_init_call(stmt);
                if let Some(callee) = init_callee {
                    export_init_for_ns.entry(callee).or_default().push(idx);
                }
                let is_ns_init =
                    if let Some(ns) = extract_ns_init_target_ast(stmt, text, &export_helpers) {
                        export_init_for_ns.entry(ns).or_default().push(idx);
                        true
                    } else {
                        false
                    };
                let is_non_erased_esm_call =
                    init_callee.is_some_and(|c| non_erased_esm_inits.contains(c));
                let is_erased_esm_call =
                    init_callee.is_some_and(|c| erased_esm_inits.contains(c));
                if is_non_erased_esm_call {
                    is_root = true;
                } else if let Some(prov) = provenance {
                    let orig_pos = map_orig(start);
                    let pkg = prov.pkg_at(orig_pos);
                    // R10-2: With provenance, ONLY statements belonging to an erased package are non-root!
                    if !erased_pkgs.contains(pkg) {
                        is_root = true;
                    }
                } else if !is_ns_init
                    && !is_erased_esm_call
                    && !is_known_lib_init(text, markers)
                {
                    is_root = true;
                }
            }
            Statement::ForOfStatement(_)
            | Statement::ForInStatement(_)
            | Statement::WhileStatement(_)
            | Statement::IfStatement(_) => {
                if let Some(prov) = provenance {
                    let orig_pos = map_orig(start);
                    if !erased_pkgs.contains(prov.pkg_at(orig_pos)) {
                        is_root = true;
                    }
                } else if !is_known_lib_init(&source[start..end], markers) {
                    is_root = true;
                }
            }
            _ => {
                is_root = true;
            }
        }

        belongs_to_erased_pkg[idx] = is_pure_decl
            || provenance.is_none_or(|prov| {
                let orig_pos = map_orig(start);
                let pkg = prov.pkg_at(orig_pos);
                erased_pkgs.contains(pkg) || pkg == "<unmapped>"
            });

        if is_root {
            live[idx] = true;
            queue.push(idx);
        }
    }

    run_bfs(&mut live, &mut queue, &mut lazy_refs, &defs_by_name);

    if provenance.is_some() {
        let mut extra_roots = Vec::new();
        for idx in 0..n {
            if live[idx] || belongs_to_erased_pkg[idx] {
                continue;
            }
            // Dead user declaration referencing an erased package -> safe to delete!
            if is_decl_stmt[idx] {
                let refs = lazy_refs.get_or_compute(idx);
                let refs_erased = refs.iter().any(|r| {
                    defs_by_name.get(r).is_some_and(|def_indices| {
                        def_indices.iter().any(|&di| belongs_to_erased_pkg[di])
                    })
                });
                if refs_erased {
                    continue;
                }
            }
            live[idx] = true;
            extra_roots.push(idx);
        }
        if !extra_roots.is_empty() {
            run_bfs(&mut live, &mut extra_roots, &mut lazy_refs, &defs_by_name);
        }
    }

    // Fixed-point: keep `__export(ns, { ... })` and `ns || (ns = {})` alive whenever `ns`
    // itself survived (transitively across multiple defs of `ns`)!
    if !export_init_for_ns.is_empty() {
        let mut extra_q = Vec::new();
        loop {
            for (ns, init_indices) in &export_init_for_ns {
                if let Some(def_indices) = defs_by_name.get(ns)
                    && def_indices.iter().any(|&di| live[di])
                {
                    for &ii in init_indices {
                        if !live[ii] {
                            live[ii] = true;
                            extra_q.push(ii);
                        }
                    }
                }
            }
            if extra_q.is_empty() {
                break;
            }
            run_bfs(&mut live, &mut extra_q, &mut lazy_refs, &defs_by_name);
        }
    }

    // Only precompute global reference counts across live statements if at least one live
    // statement is a multi-declarator `var`/`let`/`const`!
    let has_live_multi_var = program.body.iter().enumerate().any(|(idx, s)| {
        live[idx] && matches!(s, Statement::VariableDeclaration(vd) if vd.declarations.len() > 1)
    });
    let global_live_refs: FxHashMap<&'a str, usize> = if has_live_multi_var {
        let mut counts: FxHashMap<&'a str, usize> = FxHashMap::default();
        for (l_idx, &is_live) in live.iter().enumerate() {
            if is_live {
                for &r in lazy_refs.get_or_compute(l_idx) {
                    *counts.entry(r).or_insert(0) += 1;
                }
            }
        }
        counts
    } else {
        FxHashMap::default()
    };

    let mut edits = Vec::new();
    let mut deleted_statements = 0usize;

    for (idx, stmt) in program.body.iter().enumerate() {
        let span = stmt.span();
        if live[idx] {
            // Prune dead library declarators inside a live minified multi-declarator `var a=..., b=...;`
            if let Statement::VariableDeclaration(vd) = stmt
                && vd.declarations.len() > 1
            {
                let decl_len = vd.declarations.len();
                let mut local_defs: FxHashMap<&'a str, usize> = FxHashMap::default();
                let mut local_refs: Vec<Vec<&'a str>> = Vec::with_capacity(decl_len);
                let mut decl_names: Vec<Vec<&'a str>> = Vec::with_capacity(decl_len);

                for (di, d) in vd.declarations.iter().enumerate() {
                    let mut ns = Vec::new();
                    collect_binding_names(&d.id, &mut ns);
                    for &name in &ns {
                        local_defs.insert(name, di);
                    }
                    decl_names.push(ns);
                }

                for d in &vd.declarations {
                    lazy_refs.scratch.clear();
                    let mark = lazy_refs.scope.mark();
                    let mut c = FilteredRefCollector {
                        tracked: &local_defs,
                        refs: &mut lazy_refs.scratch,
                        scope: &mut lazy_refs.scope,
                    };
                    c.visit_binding_pattern_refs(&d.id);
                    if let Some(init) = &d.init {
                        c.visit_expression(init);
                    }
                    lazy_refs.scope.pop_to(mark);
                    local_refs.push(lazy_refs.scratch.iter().copied().collect());
                }

                let self_refs = lazy_refs.get_or_compute(idx);
                let mut keep = vec![false; decl_len];
                let mut kept_count = 0usize;
                let mut lq = Vec::new();
                for (di, ns) in decl_names.iter().enumerate() {
                    let needed = ns.iter().any(|&name| {
                        let total = global_live_refs.get(name).copied().unwrap_or(0);
                        let self_cnt = usize::from(self_refs.contains(&name));
                        total > self_cnt
                    });
                    // R10-1: NEVER drop a dead declarator with a potentially side-effecting initializer,
                    // unless provenance or adapter-declared markers prove it belongs to an erased package!
                    let d_span = vd.declarations[di].span();
                    let is_erased_lib_decl = if let Some(prov) = provenance {
                        erased_pkgs.contains(prov.pkg_at(map_orig(d_span.start as usize)))
                    } else {
                        let d_text = &source[d_span.start as usize..d_span.end as usize];
                        looks_like_erased_lib_decl(d_text, markers)
                    };
                    let has_side_effect = !is_erased_lib_decl
                        && vd.declarations[di]
                            .init
                            .as_ref()
                            .is_some_and(|e| !is_pure_initializer_expr(e));
                    if needed || has_side_effect {
                        keep[di] = true;
                        kept_count += 1;
                        lq.push(di);
                    }
                }

                while let Some(di) = lq.pop() {
                    for &r in &local_refs[di] {
                        if let Some(&target) = local_defs.get(r)
                            && !keep[target]
                        {
                            keep[target] = true;
                            kept_count += 1;
                            lq.push(target);
                        }
                    }
                }

                if kept_count == 0 {
                    edits.push(TextEdit::delete(span.start as usize, span.end as usize));
                    deleted_statements += decl_len;
                } else if kept_count < decl_len {
                    let kw = match vd.kind {
                        VariableDeclarationKind::Const => "const",
                        VariableDeclarationKind::Let => "let",
                        VariableDeclarationKind::Var => "var",
                        _ => "var",
                    };
                    let kept: Vec<&str> = vd
                        .declarations
                        .iter()
                        .enumerate()
                        .filter(|(di, _)| keep[*di])
                        .map(|(_, d)| {
                            let s = d.span();
                            &source[s.start as usize..s.end as usize]
                        })
                        .collect();
                    edits.push(TextEdit::new(
                        span.start as usize,
                        span.end as usize,
                        format!("{kw} {};", kept.join(",")),
                    ));
                    deleted_statements += decl_len - kept_count;
                }
            }
            continue;
        }

        edits.push(TextEdit::delete(span.start as usize, span.end as usize));
        deleted_statements += 1;
    }

    EraseOutput {
        edits,
        deleted_statements,
    }
}
