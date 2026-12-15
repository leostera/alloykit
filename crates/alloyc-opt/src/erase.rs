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

/// Recognize pure standard builtin method references commonly emitted as esbuild CJS helpers
/// (`var __create = Object.create; var __defProp = Object.defineProperty; var __hasOwnProp = Object.prototype.hasOwnProperty;`)
/// so dead esbuild helper declarations vanish after their library consumers are erased.
fn is_pure_esbuild_builtin_ref(me: &oxc_ast::ast::StaticMemberExpression<'_>) -> bool {
    if me.optional {
        return false;
    }
    match me.object.without_parentheses() {
        Expression::Identifier(obj) if obj.name.as_str() == "Object" => matches!(
            me.property.name.as_str(),
            "create"
                | "defineProperty"
                | "getOwnPropertyDescriptor"
                | "getOwnPropertyNames"
                | "getPrototypeOf"
                | "keys"
                | "assign"
                | "freeze"
                | "hasOwn"
        ),
        Expression::StaticMemberExpression(inner)
            if !inner.optional
                && inner.property.name.as_str() == "prototype"
                && matches!(
                    inner.object.without_parentheses(),
                    Expression::Identifier(obj) if obj.name.as_str() == "Object"
                ) =>
        {
            matches!(me.property.name.as_str(), "hasOwnProperty" | "toString")
        }
        _ => false,
    }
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
        Expression::StaticMemberExpression(me) => is_pure_esbuild_builtin_ref(me),
        Expression::TemplateLiteral(t) => t.expressions.iter().all(is_pure_initializer_expr),
        Expression::ClassExpression(c) => {
            c.heritage
                .as_ref()
                .is_none_or(|h| matches!(&h.expression, Expression::Identifier(_)))
                && is_pure_class_elements(&c.body.body)
        }
        Expression::ArrayExpression(arr) => arr.elements.iter().all(|el| match el {
            // Audit #17 (`erase.rs:549`): `SpreadElement` (`[...register("spread")]`) returns
            // `None` from `as_expression()`! It MUST be treated as impure, never elided!
            oxc_ast::ast::ArrayExpressionElement::Elision(_) => true,
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(_) => false,
            other => other.as_expression().is_some_and(is_pure_initializer_expr),
        }),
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
        Statement::VariableDeclaration(vd) => vd.declarations.iter().all(|d| {
            // Audit #17 (`erase.rs:606`): destructuring patterns may have side-effectful defaults
            // or computed keys (`const { a = register() } = {}`) — only plain identifiers are pure!
            matches!(d.id, BindingPattern::BindingIdentifier(_))
                && d.init.as_ref().is_none_or(is_pure_initializer_expr)
        }),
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

/// Identify esbuild lazy module wrappers (`__commonJS`/`__esm`, including minified forms like
/// `var yl=(n,e)=>()=>(e||n((e={exports:{}}).exports,e),e.exports)`) and `__toESM` wrappers
/// (including minified `var qi=(n,e,l)=>(l=n!=null?ih(ch(n)):{},oh(e||!n||!n.__esModule?...))`).
fn collect_esbuild_runtime_helpers<'a>(
    program: &'a Program<'a>,
    source: &str,
) -> (FxHashSet<&'a str>, FxHashSet<&'a str>) {
    let mut lazy_helpers = FxHashSet::default();
    lazy_helpers.insert("__commonJS");
    lazy_helpers.insert("__esm");
    let mut to_esm_helpers = FxHashSet::default();
    to_esm_helpers.insert("__toESM");
    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        for d in &vd.declarations {
            let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) else {
                continue;
            };
            let Expression::ArrowFunctionExpression(af) = init.without_parentheses() else {
                continue;
            };
            let sp = init.span();
            if sp.end - sp.start > 512 {
                continue;
            }
            let t = &source[sp.start as usize..sp.end as usize];
            if af.params.items.len() == 2
                && (t.contains("exports:{}")
                    || t.contains("exports: {}")
                    || (t.contains("&&(") && t.contains("=0))")))
            {
                lazy_helpers.insert(id.name.as_str());
            } else if af.params.items.len() == 3
                && t.contains(".__esModule")
                && t.contains("\"default\"")
            {
                to_esm_helpers.insert(id.name.as_str());
            }
        }
    }
    (lazy_helpers, to_esm_helpers)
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

/// Extract root identifier `X` from top-level property/prototype assignment `X.prop = ...`
/// or `X.prototype.prop = ...` or `X.prototype = ...`.
fn extract_prop_assign_root<'a>(stmt: &'a Statement<'a>) -> Option<&'a str> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let Expression::AssignmentExpression(ae) = &es.expression else {
        return None;
    };
    if ae.operator != oxc_ast::ast::AssignmentOperator::Assign {
        return None;
    }
    extract_member_assign_root(&ae.left)
}

fn extract_member_assign_root<'a>(target: &'a oxc_ast::ast::AssignmentTarget<'a>) -> Option<&'a str> {
    let mut obj = match target {
        oxc_ast::ast::AssignmentTarget::StaticMemberExpression(me) => &me.object,
        oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(me) => &me.object,
        _ => return None,
    };
    loop {
        match obj {
            Expression::Identifier(id) => return Some(id.name.as_str()),
            Expression::StaticMemberExpression(me) => obj = &me.object,
            Expression::ComputedMemberExpression(me) => obj = &me.object,
            _ => return None,
        }
    }
}

/// Match `X = Symbol.<wellKnown>` where `X` is a simple identifier.
fn extract_symbol_assign_target<'a>(stmt: &'a Statement<'a>) -> Option<&'a str> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let Expression::AssignmentExpression(ae) = &es.expression else {
        return None;
    };
    if ae.operator != oxc_ast::ast::AssignmentOperator::Assign {
        return None;
    }
    let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(lhs) = &ae.left else {
        return None;
    };
    let Expression::StaticMemberExpression(rhs) = &ae.right else {
        return None;
    };
    let Expression::Identifier(sym) = &rhs.object else {
        return None;
    };
    (sym.name.as_str() == "Symbol").then_some(lhs.name.as_str())
}

/// Match `X.prototype = Y.prototype` or `X.prototype.<prop> = <pure-expr>` where `X` is an ident.
fn extract_proto_assign_target<'a>(stmt: &'a Statement<'a>) -> Option<&'a str> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let Expression::AssignmentExpression(ae) = &es.expression else {
        return None;
    };
    if ae.operator != oxc_ast::ast::AssignmentOperator::Assign {
        return None;
    }
    let is_proto_rhs_pure = match &ae.right {
        Expression::StaticMemberExpression(me) => {
            matches!(&me.object, Expression::Identifier(_)) && me.property.name.as_str() == "prototype"
        }
        other => is_pure_initializer_expr(other),
    };
    if !is_proto_rhs_pure {
        return None;
    }
    match &ae.left {
        oxc_ast::ast::AssignmentTarget::StaticMemberExpression(me) => {
            if me.property.name.as_str() == "prototype"
                && let Expression::Identifier(id) = &me.object
            {
                return Some(id.name.as_str());
            }
            if let Expression::StaticMemberExpression(inner) = &me.object
                && inner.property.name.as_str() == "prototype"
                && let Expression::Identifier(id) = &inner.object
            {
                return Some(id.name.as_str());
            }
            None
        }
        _ => None,
    }
}

/// Match `for (const/let/var k of ["a", "b"]) X.prototype[...] = <rhs>;` (common minified class
/// prototype method attachment pattern in Yup / schema libraries).
fn extract_proto_loop_target<'a>(stmt: &'a Statement<'a>) -> Option<&'a str> {
    let Statement::ForOfStatement(fo) = stmt else {
        return None;
    };
    let Expression::ArrayExpression(arr) = &fo.right else {
        return None;
    };
    if !arr.elements.iter().all(|el| {
        el.as_expression()
            .is_some_and(|e| matches!(e, Expression::StringLiteral(_)))
    }) {
        return None;
    }
    let body_stmt = match &fo.body {
        Statement::BlockStatement(bs) if bs.body.len() == 1 => &bs.body[0],
        other => other,
    };
    let Statement::ExpressionStatement(es) = body_stmt else {
        return None;
    };
    let Expression::AssignmentExpression(ae) = &es.expression else {
        return None;
    };
    if ae.operator != oxc_ast::ast::AssignmentOperator::Assign {
        return None;
    }
    let oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(me) = &ae.left else {
        return None;
    };
    let Expression::StaticMemberExpression(proto_me) = &me.object else {
        return None;
    };
    if proto_me.property.name.as_str() != "prototype" {
        return None;
    }
    let Expression::Identifier(id) = &proto_me.object else {
        return None;
    };
    Some(id.name.as_str())
}

/// Check if an expression in a `<user>` top-level `VariableDeclaration` is pure except for calls
/// rooted exclusively in erased-package bindings (e.g. `const Base = z.object({ a: z.string() })`).
/// R10-1 sound: rejects any call to a `<user>` function, any mutation (`=`, `++`, `delete`),
/// any `await`/`yield`, or any global side effect!
fn is_erased_pkg_constructor_expr<'a>(
    expr: &'a Expression<'a>,
    erased_bindings: &FxHashSet<&'a str>,
    to_esm_helpers: &FxHashSet<&'a str>,
    seen_erased_call: &mut bool,
) -> bool {
    match expr {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::FunctionExpression(_)
        | Expression::Identifier(_) => true,
        Expression::TemplateLiteral(t) => t.expressions.iter().all(|e| {
            is_erased_pkg_constructor_expr(e, erased_bindings, to_esm_helpers, seen_erased_call)
        }),
        Expression::ParenthesizedExpression(p) => is_erased_pkg_constructor_expr(
            &p.expression,
            erased_bindings,
            to_esm_helpers,
            seen_erased_call,
        ),
        Expression::UnaryExpression(u) => {
            u.operator != oxc_ast::ast::UnaryOperator::Delete
                && is_erased_pkg_constructor_expr(
                    &u.argument,
                    erased_bindings,
                    to_esm_helpers,
                    seen_erased_call,
                )
        }
        Expression::BinaryExpression(b) => {
            is_erased_pkg_constructor_expr(
                &b.left,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            ) && is_erased_pkg_constructor_expr(
                &b.right,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            )
        }
        Expression::LogicalExpression(l) => {
            is_erased_pkg_constructor_expr(
                &l.left,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            ) && is_erased_pkg_constructor_expr(
                &l.right,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            )
        }
        Expression::ConditionalExpression(c) => {
            is_erased_pkg_constructor_expr(
                &c.test,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            ) && is_erased_pkg_constructor_expr(
                &c.consequent,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            ) && is_erased_pkg_constructor_expr(
                &c.alternate,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            )
        }
        Expression::ArrayExpression(arr) => arr.elements.iter().all(|el| match el {
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(s) => {
                is_erased_pkg_constructor_expr(
                    &s.argument,
                    erased_bindings,
                    to_esm_helpers,
                    seen_erased_call,
                )
            }
            oxc_ast::ast::ArrayExpressionElement::Elision(_) => true,
            _ => el.as_expression().is_some_and(|e| {
                is_erased_pkg_constructor_expr(e, erased_bindings, to_esm_helpers, seen_erased_call)
            }),
        }),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| match prop {
            ObjectPropertyKind::ObjectProperty(p) => {
                let key_ok = match &p.key {
                    oxc_ast::ast::PropertyKey::StaticIdentifier(_)
                    | oxc_ast::ast::PropertyKey::StringLiteral(_)
                    | oxc_ast::ast::PropertyKey::NumericLiteral(_) => true,
                    _ => p.key.as_expression().is_some_and(|ke| {
                        is_erased_pkg_constructor_expr(
                            ke,
                            erased_bindings,
                            to_esm_helpers,
                            seen_erased_call,
                        )
                    }),
                };
                key_ok
                    && is_erased_pkg_constructor_expr(
                        &p.value,
                        erased_bindings,
                        to_esm_helpers,
                        seen_erased_call,
                    )
            }
            ObjectPropertyKind::MethodProperty(m) => !m.key.is_expression(),
            ObjectPropertyKind::SpreadProperty(s) => is_erased_pkg_constructor_expr(
                &s.argument,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            ),
        }),
        Expression::StaticMemberExpression(me) => is_erased_pkg_constructor_expr(
            &me.object,
            erased_bindings,
            to_esm_helpers,
            seen_erased_call,
        ),
        Expression::ComputedMemberExpression(me) => {
            is_erased_pkg_constructor_expr(
                &me.object,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            ) && is_erased_pkg_constructor_expr(
                &me.expression,
                erased_bindings,
                to_esm_helpers,
                seen_erased_call,
            )
        }
        Expression::CallExpression(call) => {
            let is_to_esm_wrapper = matches!(
                call.callee.without_parentheses(),
                Expression::Identifier(id) if to_esm_helpers.contains(id.name.as_str())
            );
            let callee_is_erased = is_callee_rooted_in_erased(&call.callee, erased_bindings);
            if !callee_is_erased && !is_to_esm_wrapper {
                return false;
            }
            if callee_is_erased {
                *seen_erased_call = true;
            }
            let callee_ok = is_to_esm_wrapper
                || is_erased_pkg_constructor_expr(
                    &call.callee,
                    erased_bindings,
                    to_esm_helpers,
                    seen_erased_call,
                );
            callee_ok
                && call.arguments.iter().all(|a| match a {
                    oxc_ast::ast::Argument::SpreadElement(s) => is_erased_pkg_constructor_expr(
                        &s.argument,
                        erased_bindings,
                        to_esm_helpers,
                        seen_erased_call,
                    ),
                    _ => a.as_expression().is_some_and(|e| {
                        is_erased_pkg_constructor_expr(
                            e,
                            erased_bindings,
                            to_esm_helpers,
                            seen_erased_call,
                        )
                    }),
                })
        }
        Expression::NewExpression(ne) => {
            let pure_builtin = matches!(&ne.callee, Expression::Identifier(id) if matches!(
                id.name.as_str(),
                "RegExp" | "Set" | "Map" | "WeakMap" | "WeakSet"
            ));
            let erased_ctor = is_callee_rooted_in_erased(&ne.callee, erased_bindings);
            if !pure_builtin && !erased_ctor {
                return false;
            }
            if erased_ctor {
                *seen_erased_call = true;
            }
            ne.arguments.iter().all(|a| {
                a.as_expression().is_some_and(|e| {
                    is_erased_pkg_constructor_expr(
                        e,
                        erased_bindings,
                        to_esm_helpers,
                        seen_erased_call,
                    )
                })
            })
        }
        _ => false,
    }
}

fn is_callee_rooted_in_erased<'a>(
    callee: &'a Expression<'a>,
    erased_bindings: &FxHashSet<&'a str>,
) -> bool {
    match callee {
        Expression::Identifier(id) => erased_bindings.contains(id.name.as_str()),
        Expression::ParenthesizedExpression(p) => {
            is_callee_rooted_in_erased(&p.expression, erased_bindings)
        }
        Expression::StaticMemberExpression(me) => {
            is_callee_rooted_in_erased(&me.object, erased_bindings)
        }
        Expression::ComputedMemberExpression(me) => {
            is_callee_rooted_in_erased(&me.object, erased_bindings)
        }
        Expression::CallExpression(inner) => {
            is_callee_rooted_in_erased(&inner.callee, erased_bindings)
        }
        Expression::NewExpression(inner) => {
            is_callee_rooted_in_erased(&inner.callee, erased_bindings)
        }
        _ => false,
    }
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
    mixed_erased_binding_refs: &mut FxHashMap<&'a str, Vec<&'a str>>,
) {
    let mut deferred_names: Vec<&'a str> = Vec::new();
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
            if mixed_erased_binding_refs.contains_key(r) {
                deferred_names.push(r);
            }
        }
        while let Some(name) = deferred_names.pop() {
            if let Some(extra_refs) = mixed_erased_binding_refs.remove(name) {
                for r in extra_refs {
                    if let Some(def_indices) = defs_by_name.get(r) {
                        for &def_idx in def_indices {
                            if !live[def_idx] {
                                live[def_idx] = true;
                                queue.push(def_idx);
                            }
                        }
                    }
                    if mixed_erased_binding_refs.contains_key(r) {
                        deferred_names.push(r);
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
    let pkg_at_pos = |pos: usize| -> Option<&str> {
        let prov = provenance?;
        let orig = match offset_chain {
            Some(c) => c.map_verbatim_to_original(pos)?,
            None => pos.saturating_sub(prefix_shift),
        };
        Some(prov.pkg_at(orig))
    };

    let n = program.body.len();
    let export_helpers = collect_export_helper_names(program, source);
    let (lazy_module_helpers, to_esm_helpers) = collect_esbuild_runtime_helpers(program, source);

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
                } else if provenance.is_none()
                    && is_known_lib_init(text, markers)
                    && let Some(root) = extract_prop_assign_root(stmt)
                {
                    // When a known erased-library init mutates `m.prototype.__isYupSchema__ = !0`,
                    // seed `m` as a library target so minified subclasses (`class H extends m`)
                    // and their `fn.prototype = H.prototype` attachments resolve transitively.
                    export_ns_targets.insert(root);
                }
            }
            _ => {}
        }
        for &name in &ds {
            defs_by_name.entry(name).or_default().push(idx);
        }
        stmt_decls.push(ds);
    }

    // Classify esbuild `__esm({ "<path>"() ... })` / `__commonJS` wrappers by their exact embedded
    // module path so:
    //  (a) erased CJS/ESM wrappers (whose `var` keyword sits in `<unmapped>` bundler glue) are
    //      seeded into `erased_pkg_bindings` even when a SourceMap V3 is present, AND
    //  (b) non-erased packages (e.g. `@standard-community/standard-openapi/dist/valibot-*.js`)
    //      are NEVER misclassified as erased `valibot` even when provenance is absent!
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

    // With provenance, precompute top-level bindings belonging to erased packages (and
    // transitively `<user>` schema/table-constructor bindings like `const Base = z.object(...)`
    // or `const users = sqliteTable(...)` that only call into erased-package bindings with zero
    // user side effects). Also seed verbatim declarations matching strict adapter-declared
    // `markers.decl_markers` so packages with broken upstream sourcemaps (e.g. `drizzle-orm`
    // remapping `drizzle-orm/*.js` -> `node_modules/src/*.ts`) still erase cleanly!
    let mut erased_pkg_bindings: FxHashSet<&'a str> = FxHashSet::default();
    let mut lazy_refs = LazyStmtRefs::new(&program.body, &defs_by_name);
    if provenance.is_some() {
        erased_pkg_bindings.extend(erased_esm_inits.iter().copied());
        for (idx, stmt) in program.body.iter().enumerate() {
            let sp = stmt.span();
            let start = sp.start as usize;
            let end = sp.end as usize;
            let pkg = pkg_at_pos(start).unwrap_or("<unmapped>");
            let matched_pkg = erased_pkgs.contains(pkg);
            // Audit #17 (`erase.rs:1388`): NEVER match strict vendor markers against `<user>`
            // expression statements (e.g. `console.log("registered", "ZodError")`)!
            // Only fall back to strict marker matching on declaration statements in non-`<user>`
            // or unmapped chunks (e.g. broken drizzle-orm sourcemaps).
            let is_decl_stmt = matches!(
                stmt,
                Statement::VariableDeclaration(_)
                    | Statement::FunctionDeclaration(_)
                    | Statement::ClassDeclaration(_)
            );
            let matched_strict_marker = !matched_pkg
                && pkg != "<user>"
                && is_decl_stmt
                && (!markers.decl_markers.is_empty() || !markers.init_markers.is_empty())
                && {
                    let txt = &source[start..end];
                    markers.decl_markers.iter().any(|m| txt.contains(m))
                        || markers.init_markers.iter().any(|m| txt.contains(m))
                };
            if matched_pkg || matched_strict_marker {
                for &name in &stmt_decls[idx] {
                    erased_pkg_bindings.insert(name);
                }
            } else if let Statement::VariableDeclaration(vd) = stmt {
                // Bundlers like `bun build --minify` emit `var ` at `<unmapped>` while mapping
                // each declarator identifier (`d.span.start`) to its source package!
                for d in &vd.declarations {
                    if pkg_at_pos(d.span.start as usize).is_some_and(|p| erased_pkgs.contains(p)) {
                        let mut d_names = Vec::new();
                        collect_binding_names(&d.id, &mut d_names);
                        for name in d_names {
                            erased_pkg_bindings.insert(name);
                        }
                    }
                }
                // Minified esbuild lazy CJS/ESM wrappers (`var po = yl(Nt => { ... })`) place
                // `var po = yl(` in `<unmapped>` bundler glue while the callback body maps to
                // the wrapped npm package (e.g. `react-dom`). Check the callback body's provenance!
                for d in &vd.declarations {
                    let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                    else {
                        continue;
                    };
                    let Expression::CallExpression(call) = init.without_parentheses() else {
                        continue;
                    };
                    let Expression::Identifier(callee) = call.callee.without_parentheses() else {
                        continue;
                    };
                    if !lazy_module_helpers.contains(callee.name.as_str()) {
                        continue;
                    }
                    let Some(arg0) = call.arguments.first().and_then(|a| a.as_expression()) else {
                        continue;
                    };
                    let body_pos = match arg0.without_parentheses() {
                        Expression::ArrowFunctionExpression(af) => af.body.span().start as usize,
                        Expression::FunctionExpression(fe) => fe
                            .body
                            .as_ref()
                            .map_or(fe.span.start as usize, |b| b.span.start as usize),
                        _ => continue,
                    };
                    // Sample the first statement inside the body (or body start) so `"use strict"`
                    // / minified opening brace maps into the actual npm module file.
                    let probe_pos = match arg0.without_parentheses() {
                        Expression::ArrowFunctionExpression(af) => match &af.body {
                            oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) => fb
                                .statements
                                .first()
                                .map_or(body_pos, |s| s.span().start as usize),
                            _ => body_pos,
                        },
                        Expression::FunctionExpression(fe) => fe
                            .body
                            .as_ref()
                            .and_then(|b| b.statements.first())
                            .map_or(body_pos, |s| s.span().start as usize),
                        _ => body_pos,
                    };
                    let body_pkg = pkg_at_pos(probe_pos).or_else(|| pkg_at_pos(body_pos));
                    if body_pkg.is_some_and(|p| erased_pkgs.contains(p)) {
                        erased_pkg_bindings.insert(id.name.as_str());
                        erased_esm_inits.insert(id.name.as_str());
                    }
                }
            }
        }
        // Bounded fixpoint (<= 6 rounds) to catch:
        // (a) chained `<user>` constructor bindings (`const Base = z.object(...); const Mid = Base.extend(...);`)
        // (b) minified multi-declarator `var zl=qi(po()),P=qi(Hu());` where `zl` wraps an erased pkg
        // (c) non-`<user>` package declarations referencing an already-identified erased-package binding
        //     (handles broken upstream sourcemaps like `drizzle-orm` -> `node_modules/src/*.ts`).
        for _ in 0..6 {
            let mut added = false;
            for (idx, stmt) in program.body.iter().enumerate() {
                if stmt_decls[idx].is_empty()
                    || stmt_decls[idx]
                        .iter()
                        .all(|n| erased_pkg_bindings.contains(n))
                {
                    continue;
                }
                let start = stmt.span().start as usize;
                let pkg = pkg_at_pos(start).unwrap_or("<unmapped>");
                if let Statement::VariableDeclaration(vd) = stmt {
                    let mut all_erased = true;
                    for d in &vd.declarations {
                        let mut d_names = Vec::new();
                        collect_binding_names(&d.id, &mut d_names);
                        let mut saw_call = false;
                        let d_ok = d.init.as_ref().is_some_and(|e| {
                            is_erased_pkg_constructor_expr(
                                e,
                                &erased_pkg_bindings,
                                &to_esm_helpers,
                                &mut saw_call,
                            )
                        }) && saw_call;
                        if d_ok {
                            for name in d_names {
                                if erased_pkg_bindings.insert(name) {
                                    added = true;
                                }
                            }
                        } else {
                            all_erased = false;
                        }
                    }
                    if !all_erased
                        && pkg != "<user>"
                        && pkg != "<unmapped>"
                        && lazy_refs
                            .get_or_compute(idx)
                            .iter()
                            .any(|r| erased_pkg_bindings.contains(r))
                    {
                        for &name in &stmt_decls[idx] {
                            if erased_pkg_bindings.insert(name) {
                                added = true;
                            }
                        }
                    }
                } else if matches!(
                    stmt,
                    Statement::ClassDeclaration(_) | Statement::FunctionDeclaration(_)
                ) && pkg != "<user>"
                    && pkg != "<unmapped>"
                    && lazy_refs
                        .get_or_compute(idx)
                        .iter()
                        .any(|r| erased_pkg_bindings.contains(r))
                {
                    for &name in &stmt_decls[idx] {
                        if erased_pkg_bindings.insert(name) {
                            added = true;
                        }
                    }
                }
            }
            if !added {
                break;
            }
        }
    }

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

    for (idx, stmt) in program.body.iter().enumerate() {
        let span = stmt.span();
        let start = span.start as usize;
        let end = span.end as usize;
        let mut is_root = false;
        let is_pure_decl = is_pure_top_level_decl_stmt(stmt);

        match stmt {
            Statement::VariableDeclaration(vd) => {
                is_decl_stmt[idx] = true;
                // Keep `var init_X = __esm({ ... outerVar = ... })` alive whenever ANY
                // assigned outer variable stays live!
                for outer_var in collect_esm_assigned_outer_vars(stmt, &defs_by_name) {
                    export_init_for_ns.entry(outer_var).or_default().push(idx);
                }
                // R10-1: Side-effecting user top-level VariableDeclaration MUST remain a root!
                if !is_pure_decl {
                    if provenance.is_some() {
                        let is_erased = pkg_at_pos(start)
                            .is_some_and(|p| erased_pkgs.contains(p))
                            || (!vd.declarations.is_empty()
                                && vd.declarations.iter().all(|d| {
                                    pkg_at_pos(d.span.start as usize)
                                        .is_some_and(|p| erased_pkgs.contains(p))
                                }))
                            || (!stmt_decls[idx].is_empty()
                                && stmt_decls[idx]
                                    .iter()
                                    .all(|n| erased_pkg_bindings.contains(n)));
                        if !is_erased {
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
                    if provenance.is_some() {
                        let is_erased = pkg_at_pos(start)
                            .is_some_and(|p| erased_pkgs.contains(p))
                            || (!stmt_decls[idx].is_empty()
                                && stmt_decls[idx]
                                    .iter()
                                    .all(|n| erased_pkg_bindings.contains(n)));
                        if !is_erased {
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
                } else if provenance.is_some() {
                    // R10-2: With provenance, ONLY statements belonging to an erased package (or
                    // verbatim statements matching strict adapter-supplied init markers, for
                    // packages whose upstream sourcemaps escape `node_modules/<pkg>/`) are non-root!
                    let is_erased = pkg_at_pos(start).is_some_and(|p| {
                        erased_pkgs.contains(p)
                            || (p != "<user>" && is_known_lib_init(text, markers))
                    });
                    if !is_erased {
                        is_root = true;
                    }
                } else if !is_ns_init
                    && !is_erased_esm_call
                    && !is_known_lib_init(text, markers)
                {
                    let is_attached_lib_init = if let Some(sym_var) =
                        extract_symbol_assign_target(stmt)
                        && defs_by_name.contains_key(sym_var)
                    {
                        export_init_for_ns.entry(sym_var).or_default().push(idx);
                        true
                    } else if let Some(proto_target) = extract_proto_assign_target(stmt)
                        && let Some(def_indices) = defs_by_name.get(proto_target)
                        && def_indices.iter().any(|&di| {
                            is_transitively_lib_decl(
                                di,
                                6,
                                &program.body,
                                source,
                                markers,
                                &export_ns_targets,
                                &stmt_decls,
                                &defs_by_name,
                                &mut lazy_refs,
                                &mut lib_memo,
                            )
                        })
                    {
                        export_init_for_ns.entry(proto_target).or_default().push(idx);
                        true
                    } else {
                        false
                    };
                    if !is_attached_lib_init {
                        is_root = true;
                    }
                }
            }
            Statement::ForOfStatement(_)
            | Statement::ForInStatement(_)
            | Statement::WhileStatement(_)
            | Statement::IfStatement(_) => {
                if provenance.is_some() {
                    if !pkg_at_pos(start).is_some_and(|p| erased_pkgs.contains(p)) {
                        is_root = true;
                    }
                } else if !is_known_lib_init(&source[start..end], markers) {
                    let is_attached_proto_loop = if let Some(proto_target) =
                        extract_proto_loop_target(stmt)
                        && let Some(def_indices) = defs_by_name.get(proto_target)
                        && def_indices.iter().any(|&di| {
                            is_transitively_lib_decl(
                                di,
                                6,
                                &program.body,
                                source,
                                markers,
                                &export_ns_targets,
                                &stmt_decls,
                                &defs_by_name,
                                &mut lazy_refs,
                                &mut lib_memo,
                            )
                        })
                    {
                        export_init_for_ns.entry(proto_target).or_default().push(idx);
                        true
                    } else {
                        false
                    };
                    if !is_attached_proto_loop {
                        is_root = true;
                    }
                }
            }
            _ => {
                is_root = true;
            }
        }

        belongs_to_erased_pkg[idx] = is_pure_decl
            || provenance.is_none()
            || (!stmt_decls[idx].is_empty()
                && stmt_decls[idx]
                    .iter()
                    .all(|n| erased_pkg_bindings.contains(n)))
            || pkg_at_pos(start).is_some_and(|pkg| {
                erased_pkgs.contains(pkg)
                    || pkg == "<unmapped>"
                    || (pkg != "<user>" && is_known_lib_init(&source[start..end], markers))
            });

        if is_root {
            live[idx] = true;
            queue.push(idx);
        }
    }

    // For mixed multi-declarator `var zl=qi(po()), P=qi(Hu());` where some declarators belong to
    // erased packages (`zl`) and others are live (`P`), defer tracing the erased declarator's refs
    // (`po`) until something actually references `zl`! Otherwise `P` staying live would keep the
    // entire erased `react-dom/server` bundle (`po`) alive!
    let mut mixed_erased_binding_refs: FxHashMap<&'a str, Vec<&'a str>> = FxHashMap::default();
    if provenance.is_some() && !erased_pkg_bindings.is_empty() {
        for (idx, stmt) in program.body.iter().enumerate() {
            let Statement::VariableDeclaration(vd) = stmt else {
                continue;
            };
            if vd.declarations.len() <= 1 {
                continue;
            }
            let has_erased = stmt_decls[idx]
                .iter()
                .any(|n| erased_pkg_bindings.contains(n));
            let has_non_erased = stmt_decls[idx]
                .iter()
                .any(|n| !erased_pkg_bindings.contains(n));
            if !has_erased || !has_non_erased {
                continue;
            }
            let mut non_erased_refs: Vec<&'a str> = Vec::new();
            for d in &vd.declarations {
                let mut d_names = Vec::new();
                collect_binding_names(&d.id, &mut d_names);
                lazy_refs.scratch.clear();
                let mark = lazy_refs.scope.mark();
                let mut c = FilteredRefCollector {
                    tracked: &defs_by_name,
                    refs: &mut lazy_refs.scratch,
                    scope: &mut lazy_refs.scope,
                };
                c.visit_binding_pattern_refs(&d.id);
                if let Some(init) = &d.init {
                    c.visit_expression(init);
                }
                lazy_refs.scope.pop_to(mark);
                let d_refs: Vec<&'a str> = lazy_refs.scratch.iter().copied().collect();
                if !d_names.is_empty() && d_names.iter().all(|n| erased_pkg_bindings.contains(n)) {
                    for name in d_names {
                        mixed_erased_binding_refs
                            .entry(name)
                            .or_default()
                            .extend(d_refs.iter().copied());
                    }
                } else {
                    non_erased_refs.extend(d_refs);
                }
            }
            non_erased_refs.sort_unstable();
            non_erased_refs.dedup();
            lazy_refs.cache[idx] = Some(non_erased_refs);
        }
    }

    run_bfs(
        &mut live,
        &mut queue,
        &mut lazy_refs,
        &defs_by_name,
        &mut mixed_erased_binding_refs,
    );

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
            run_bfs(
                &mut live,
                &mut extra_roots,
                &mut lazy_refs,
                &defs_by_name,
                &mut mixed_erased_binding_refs,
            );
        }
    }

    // Global property reads have no lexical edge to a separate initialization
    // statement. Group global accesses by adapter marker so a surviving read
    // keeps matching initializers (including bundler temporaries) reachable.
    let mut global_accesses: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
    if !markers.init_markers.is_empty() {
        for (idx, stmt) in program.body.iter().enumerate() {
            let text = stmt.span().source_text(source);
            if text.contains("globalThis") {
                for &marker in markers.init_markers {
                    if text.contains(marker) {
                        global_accesses.entry(marker).or_default().push(idx);
                    }
                }
            }
        }
    }

    // Fixed-point: keep `__export(ns, { ... })` and `ns || (ns = {})` alive whenever `ns`
    // itself survived (transitively across multiple defs of `ns`)!
    if !export_init_for_ns.is_empty() || !global_accesses.is_empty() {
        let mut extra_q = Vec::new();
        loop {
            for accesses in global_accesses.values() {
                if accesses.iter().any(|&idx| live[idx]) {
                    for &idx in accesses {
                        if !live[idx] && matches!(program.body[idx], Statement::ExpressionStatement(_)) {
                            live[idx] = true;
                            extra_q.push(idx);
                        }
                    }
                }
            }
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
            run_bfs(
                &mut live,
                &mut extra_q,
                &mut lazy_refs,
                &defs_by_name,
                &mut mixed_erased_binding_refs,
            );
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
                    let is_erased_lib_decl = if provenance.is_some() {
                        pkg_at_pos(d_span.start as usize).is_some_and(|p| erased_pkgs.contains(p))
                            || (!ns.is_empty()
                                && ns.iter().all(|n| erased_pkg_bindings.contains(n)))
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_mir::apply_text_edits;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    #[test]
    fn sourcemap_less_minified_yup_proto_and_symbol_inits_erase_while_user_proto_survives() {
        let src = r#"
var Me;
Me = Symbol.toStringTag;
var m = class {};
m.prototype.__isYupSchema__ = !0;
for (let n of ["equals", "is"]) m.prototype[n] = m.prototype.oneOf;
var H = class extends m {};
function me() { return new H(); }
me.prototype = H.prototype;
class UserClass {}
UserClass.prototype.keepMe = 1;
export const ok = 42;
"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        let mut erased = FxHashSet::default();
        erased.insert("yup".to_string());
        let markers = ErasureMarkers {
            init_markers: &["__isYupSchema__"],
            decl_markers: &["__isYupSchema__"],
        };
        let out = compute_dead_library_erase(&parsed.program, src, &erased, &markers, None, 0);
        let result = apply_text_edits(src, &out.edits);
        assert!(
            !result.contains("Symbol.toStringTag")
                && !result.contains("__isYupSchema__")
                && !result.contains("me.prototype")
                && !result.contains("for (let n of"),
            "Dead minified yup prototype/symbol/loop inits must be erased:\n{result}"
        );
        assert!(
            result.contains("UserClass.prototype.keepMe = 1;"),
            "User class prototype side effect must NEVER be erased:\n{result}"
        );
        assert!(result.contains("export const ok = 42;"));
    }

    #[test]
    fn global_initializers_follow_live_reads_even_with_erased_package_provenance() {
        let map = r#"{
            "version": 3, "sources": ["node_modules/zod/v4/core.js", "src/app.ts"],
            "names": [], "mappings": "AAAA;AACA;AACA;AACA;AACA;ACJA"
        }"#;
        let mut erased = FxHashSet::default();
        erased.insert("zod".to_owned());
        let markers = ErasureMarkers {
            init_markers: &["__zod_global"],
            decl_markers: &[],
        };
        for (export, keep) in [("cfg.jitless", true), ("42", false)] {
            let src = format!(
                "var ci, ri;\nfunction make() {{return {{}}}}\n\
                 (ci=globalThis).__zod_globalConfig??(ci.__zod_globalConfig={{}});\n\
                 (ri=globalThis).__zod_globalRegistry??(ri.__zod_globalRegistry=make());\n\
                 var cfg=globalThis.__zod_globalConfig;\nexport const result={export};"
            );
            let prov = ProvenanceIndex::from_json_str(&src, map).unwrap();
            let alloc = Allocator::default();
            let parsed = Parser::new(&alloc, &src, SourceType::mjs()).parse();
            let out = compute_dead_library_erase(
                &parsed.program, &src, &erased, &markers, Some(&prov), 0,
            );
            let result = apply_text_edits(&src, &out.edits);
            assert_eq!(result.contains("ci.__zod_globalConfig={}"), keep, "{result}");
            assert_eq!(result.contains("function make"), keep, "{result}");
            assert_eq!(result.contains("var ci"), keep, "{result}");
            assert_eq!(result.contains("var cfg"), keep, "{result}");
        }
    }

    #[test]
    fn offset_chain_preserves_injected_helpers_and_erases_verbatim_lib_for_of() {
        // Original bundle: line 0..1 from node_modules/arktype/index.js, line 2..3 from src/app.ts
        let orig = "var defs = {};\nfor (const k of [\"A\"]) { defs[k] = 1; }\nconst Base = defs.make();\nexport const run = (x) => Base(x);\n";
        let map_json = r#"{
            "version": 3,
            "sources": ["node_modules/arktype/index.js", "src/app.ts"],
            "names": [],
            "mappings": "AAAA;AACA;ACDA;AACA"
        }"#;
        let prov = ProvenanceIndex::from_json_str(orig, map_json).expect("valid sourcemap");

        // Simulate adapter injecting a shared helper at offset 0 and rewriting `defs.make()` -> `((v) => __ak_h(v))`.
        let make_pos = orig.find("defs.make()").expect("defs.make()");
        let adapter_edits = vec![
            TextEdit::new(0, 0, "function __ak_h(v){return v}\n"),
            TextEdit::new(make_pos, make_pos + "defs.make()".len(), "((v) => __ak_h(v))"),
        ];
        let mut chain = EditOffsetChain::new();
        chain.record_pass(orig, &adapter_edits);
        let post_adapter = apply_text_edits(orig, &adapter_edits);

        // Verify map_verbatim_to_original returns None inside offset-0 injected helper and Some inside verbatim lib code.
        assert_eq!(chain.map_verbatim_to_original(0), None);
        let for_pos = post_adapter.find("for (const k").expect("for-of");
        assert!(chain.map_verbatim_to_original(for_pos).is_some());

        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &post_adapter, SourceType::mjs()).parse();
        let mut erased = FxHashSet::default();
        erased.insert("arktype".to_string());
        let markers = ErasureMarkers {
            init_markers: &[],
            decl_markers: &[],
        };
        let out = compute_dead_library_erase_with_chain(
            &parsed.program,
            &post_adapter,
            &erased,
            &markers,
            Some(&prov),
            0,
            Some(&chain),
        );
        let final_code = apply_text_edits(&post_adapter, &out.edits);
        assert!(
            !final_code.contains("for (const k") && !final_code.contains("var defs"),
            "Verbatim arktype top-level for-of must be erased via EditOffsetChain provenance:\n{final_code}"
        );
        assert!(
            final_code.contains("function __ak_h(v)"),
            "Synthesized offset-0 helper must NOT be misclassified as erased library code:\n{final_code}"
        );
    }
}
