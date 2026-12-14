//! Closure / V8 / JSC AOT Object Spread & `Object.assign` Specialization.
//!
//! Eliminates runtime `CopyDataProperties` / `Object.assign` overhead across 4 patterns:
//! - **3A Fresh literal spread fusion**: `{ ...{ x: a }, y: b }` -> `{ x: a, y: b }`
//! - **3B Conditional empty spread lifting**: `{ a, ...(c ? { b } : {}) }` and
//!   `{ a, ...(c && { b }) }` -> `((c) ? { a, b } : { a })` (100% ECMA-262 exact)
//! - **3C `Object.assign({}, a, { b: 1 })` -> `({ ...a, b: 1 })`** (respects V8's single-leading
//!   `CloneObjectIC` fast path; allows 2+ dynamic sources on JSC)
//! - **3D Known-shape local spread copy**: `{ ...localObj, b: 1 }` -> `{ x: localObj.x, ..., b: 1 }`
//!   for unmutated, unescaped local `const localObj = { ... }`.

use alloyc_air::{TargetEngine, TargetProfile};
use alloyc_mir::{
    is_valid_js_ident, overlaps_any_span, push_binding_names, push_stmt_decl_names, unwrap_parens,
    ByteSpan, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, Expression, Function,
    IdentifierReference, LogicalOperator, ObjectExpression, ObjectPropertyKind, Program,
    PropertyKey, SimpleAssignmentTarget, Statement, UnaryExpression, UnaryOperator,
    UpdateExpression, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Default)]
pub struct ObjectSpreadOutput {
    pub edits: Vec<TextEdit>,
    pub fused_fresh_spreads: usize,
    pub lifted_cond_spreads: usize,
    pub lowered_object_assigns: usize,
    pub expanded_known_shapes: usize,
}

impl ObjectSpreadOutput {
    pub fn total_sites(&self) -> usize {
        self.fused_fresh_spreads
            + self.lifted_cond_spreads
            + self.lowered_object_assigns
            + self.expanded_known_shapes
    }
}

pub fn run_object_spread_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> ObjectSpreadOutput {
    let object_shadowed_top = top_level_declares_ident(program, "Object");
    let mut visitor = ObjectSpreadVisitor {
        source,
        target,
        object_shadowed_top,
        scope: ScopeStack::new(),
        block_shadowed: ScopeStack::new(),
        known_shapes: Vec::new(),
        occupied: Vec::new(),
        out: ObjectSpreadOutput::default(),
    };
    visitor.visit_program(program);
    visitor.out
}

struct ObjectSpreadVisitor<'a, 's, 't> {
    source: &'s str,
    target: &'t TargetProfile,
    object_shadowed_top: bool,
    scope: ScopeStack<'a>,
    /// Block-level shadowing inside the current function (reset/marked at function boundaries).
    block_shadowed: ScopeStack<'a>,
    /// Stack of function-level known-shape local object literals (`name -> ordered keys`).
    known_shapes: Vec<FxHashMap<String, Vec<String>>>,
    occupied: Vec<ByteSpan>,
    out: ObjectSpreadOutput,
}

impl<'a> ObjectSpreadVisitor<'a, '_, '_> {
    fn slice(&self, span: oxc_span::Span) -> &str {
        &self.source[span.start as usize..span.end as usize]
    }

    fn record_edit(&mut self, span: oxc_span::Span, replacement: String) -> bool {
        let bs = ByteSpan {
            start: span.start as usize,
            end: span.end as usize,
        };
        if overlaps_any_span(&self.occupied, bs) {
            return false;
        }
        if self.source[bs.start..bs.end] == replacement {
            return false;
        }
        self.occupied.push(bs);
        self.out.edits.push(TextEdit {
            start: bs.start,
            end: bs.end,
            replacement,
        });
        true
    }

    fn lookup_known_shape(&self, name: &str) -> Option<&[String]> {
        // Audit #17 (`object_spread.rs:692`): ONLY look in the innermost function's known_shapes
        // (never across function boundaries where parameters/locals shadow outer names!).
        self.known_shapes
            .last()
            .and_then(|frame| frame.get(name))
            .map(Vec::as_slice)
    }

    fn collect_known_shapes_in_stmts(&self, stmts: &[Statement<'a>]) -> FxHashMap<String, Vec<String>> {
        // Audit #17 Round 3 Perf: pre-index direct identifiers appearing in spread properties
        // ({ ...id }) AND Object.assign(..., id, ...) arguments, then run ONE O(N) batch
        // read-only/non-escaping scan across all demanded candidates (handles both 0-spread and
        // 2,048-all-spread in strict linear time!).
        let demanded = collect_spread_or_assign_idents(stmts);
        if demanded.is_empty() {
            return FxHashMap::default();
        }
        let mut candidates: FxHashMap<&'a str, (u32, Vec<String>, bool)> = FxHashMap::default();
        let mut duplicate_names: FxHashSet<&'a str> = FxHashSet::default();
        for stmt in stmts {
            let Statement::VariableDeclaration(vd) = stmt else {
                continue;
            };
            if vd.kind != VariableDeclarationKind::Const {
                continue;
            }
            for decl in &vd.declarations {
                let BindingPattern::BindingIdentifier(id) = &decl.id else {
                    continue;
                };
                let name = id.name.as_str();
                if !demanded.contains(name) {
                    continue;
                }
                let Some(init) = &decl.init else {
                    continue;
                };
                let Expression::ObjectExpression(obj) = unwrap_parens(init) else {
                    continue;
                };
                if obj.properties.is_empty() || obj.properties.len() > 8 {
                    continue;
                }
                let Some(keys) = extract_plain_static_keys(obj) else {
                    continue;
                };
                if candidates.contains_key(name) {
                    duplicate_names.insert(name);
                } else {
                    candidates.insert(name, (decl.span.end, keys, false));
                }
            }
        }
        for dup in duplicate_names {
            candidates.remove(dup);
        }
        if candidates.is_empty() {
            return FxHashMap::default();
        }
        batch_check_readonly_non_escaping_objects(stmts, &mut candidates);
        let mut map = FxHashMap::default();
        for (name, (_, keys, disqualified)) in candidates {
            if !disqualified {
                map.insert(name.to_string(), keys);
            }
        }
        map
    }

    fn try_rewrite_object_expr(&mut self, obj: &ObjectExpression<'a>) -> bool {
        if obj.properties.is_empty() {
            return false;
        }
        let has_spread = obj
            .properties
            .iter()
            .any(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_)));
        if !has_spread {
            return false;
        }

        // Sub-pass 3A: Fresh literal spread fusion `{ ...{ x: a }, y: b }` -> `{ x: a, y: b }`
        if self.try_fuse_fresh_spread(obj) {
            return true;
        }

        // Sub-pass 3B: Conditional empty spread lifting
        // `{ a, ...(c ? { b } : {}) }` / `{ a, ...(c && { b }) }` -> `((c) ? { a, b } : { a })`
        if self.try_lift_conditional_spread(obj) {
            return true;
        }

        // Sub-pass 3D: Known-shape local spread copy `{ ...localObj, b: 1 }` -> `{ x: localObj.x, ..., b: 1 }`
        if self.try_expand_known_shape_spread(obj) {
            return true;
        }

        false
    }

    fn try_fuse_fresh_spread(&mut self, obj: &ObjectExpression<'a>) -> bool {
        // Must have at least one spread of a plain `ObjectExpression`, and zero key collisions
        // among all statically-known keys (preserves exact key order & evaluation semantics).
        let mut any_fresh = false;
        let mut seen_keys: FxHashSet<String> = FxHashSet::default();
        let mut parts: Vec<String> = Vec::with_capacity(obj.properties.len() + 2);

        for prop in &obj.properties {
            match prop {
                ObjectPropertyKind::SpreadProperty(sp) => {
                    if let Expression::ObjectExpression(inner) = unwrap_parens(&sp.argument)
                        && is_plain_data_object(inner)
                    {
                        any_fresh = true;
                        for ip in &inner.properties {
                            let Some(k) = static_prop_key(ip) else {
                                return false;
                            };
                            if !seen_keys.insert(k) {
                                return false;
                            }
                            parts.push(self.slice(ip.span()).to_string());
                        }
                    } else {
                        // Keep other spreads intact, but disallow if we might reorder against them
                        // when keys could collide — actually keeping unknown spreads in place is
                        // 100% order-preserving because inner properties replace `...{...}` in-place!
                        parts.push(self.slice(sp.span()).to_string());
                    }
                }
                ObjectPropertyKind::ObjectProperty(p) => {
                    if let Some(k) = static_prop_key(prop)
                        && !seen_keys.insert(k)
                    {
                        return false;
                    }
                    parts.push(self.slice(p.span()).to_string());
                }
                ObjectPropertyKind::MethodProperty(m) => {
                    if let Some(k) = static_prop_key(prop)
                        && !seen_keys.insert(k)
                    {
                        return false;
                    }
                    parts.push(self.slice(m.span()).to_string());
                }
            }
        }

        if !any_fresh {
            return false;
        }

        let replacement = format!("{{{}}}", parts.join(","));
        if self.record_edit(obj.span, replacement) {
            self.out.fused_fresh_spreads += 1;
            true
        } else {
            false
        }
    }

    fn try_lift_conditional_spread(&mut self, obj: &ObjectExpression<'a>) -> bool {
        if obj.properties.len() > 8 {
            return false;
        }

        // Find the single SpreadProperty in `obj.properties`.
        let mut spread_idx = None;
        for (i, p) in obj.properties.iter().enumerate() {
            if matches!(p, ObjectPropertyKind::SpreadProperty(_)) {
                if spread_idx.is_some() {
                    return false;
                }
                spread_idx = Some(i);
            }
        }
        let Some(sp_idx) = spread_idx else {
            return false;
        };
        let ObjectPropertyKind::SpreadProperty(sp) = &obj.properties[sp_idx] else {
            return false;
        };

        // Match `c ? { ... } : {}`, `c ? {} : { ... }`, or `c && { ... }`.
        let (test_expr, then_obj, else_obj): (&Expression<'a>, &ObjectExpression<'a>, Option<&ObjectExpression<'a>>) =
            match unwrap_parens(&sp.argument) {
                Expression::ConditionalExpression(cond) => {
                    let c_obj = match unwrap_parens(&cond.consequent) {
                        Expression::ObjectExpression(o) if is_plain_data_object(o) => o,
                        _ => return false,
                    };
                    let a_obj = match unwrap_parens(&cond.alternate) {
                        Expression::ObjectExpression(o) if is_plain_data_object(o) => o,
                        _ => return false,
                    };
                    if c_obj.properties.len() > 4 || a_obj.properties.len() > 4 {
                        return false;
                    }
                    // Require at least one side empty OR both very small (<=2 props).
                    if !c_obj.properties.is_empty()
                        && !a_obj.properties.is_empty()
                        && (c_obj.properties.len() > 2 || a_obj.properties.len() > 2)
                    {
                        return false;
                    }
                    (&cond.test, c_obj, Some(a_obj))
                }
                Expression::LogicalExpression(log)
                    if log.operator == LogicalOperator::And =>
                {
                    let r_obj = match unwrap_parens(&log.right) {
                        Expression::ObjectExpression(o)
                            if !o.properties.is_empty()
                                && o.properties.len() <= 4
                                && is_plain_data_object(o) =>
                        {
                            o
                        }
                        _ => return false,
                    };
                    (&log.left, r_obj, None)
                }
                _ => return false,
            };

        // Verify all outer properties are plain static data properties with pure values
        // (guarantees zero evaluation-order change and zero double-evaluation across branches)
        // and zero key collisions with either conditional object.
        let mut outer_keys: FxHashSet<String> = FxHashSet::default();
        let mut pre_props: Vec<&str> = Vec::new();
        let mut post_props: Vec<&str> = Vec::new();

        for (i, p) in obj.properties.iter().enumerate() {
            if i == sp_idx {
                continue;
            }
            let ObjectPropertyKind::ObjectProperty(op) = p else {
                return false;
            };
            let Some(k) = static_prop_key(p) else {
                return false;
            };
            if k == "__proto__" || !outer_keys.insert(k) {
                return false;
            }
            if !is_pure_prop_value(&op.value) {
                return false;
            }
            let src = self.slice(op.span);
            if i < sp_idx {
                pre_props.push(src);
            } else {
                post_props.push(src);
            }
        }

        // Check inner objects for key collisions with outer keys (and each other internally).
        let mut then_props: Vec<&str> = Vec::new();
        let mut then_seen: FxHashSet<String> = FxHashSet::default();
        for p in &then_obj.properties {
            let Some(k) = static_prop_key(p) else {
                return false;
            };
            if outer_keys.contains(&k) || !then_seen.insert(k) {
                return false;
            }
            then_props.push(self.slice(p.span()));
        }

        let mut else_props: Vec<&str> = Vec::new();
        if let Some(eo) = else_obj {
            let mut else_seen: FxHashSet<String> = FxHashSet::default();
            for p in &eo.properties {
                let Some(k) = static_prop_key(p) else {
                    return false;
                };
                if outer_keys.contains(&k) || !else_seen.insert(k) {
                    return false;
                }
                else_props.push(self.slice(p.span()));
            }
        }

        // Audit #17 P0.6 (`cond`): if any `pre_props` precede the conditional spread, lifting
        // `test_expr` before `pre_props` reorders `test_expr` ahead of reading `pre_props`
        // (e.g. `{ x, ...(++x ? {a:1} : {}) }`!). Only lift when `pre_props` is empty OR
        // `test_expr` is strictly pure (no writes, updates, calls, or member getters).
        if !pre_props.is_empty() && !is_pure_cond_test(test_expr) {
            return false;
        }

        // Build both object literals.
        let build_obj = |mid: &[&str]| -> String {
            let mut all: Vec<&str> = Vec::with_capacity(pre_props.len() + mid.len() + post_props.len());
            all.extend_from_slice(&pre_props);
            all.extend_from_slice(mid);
            all.extend_from_slice(&post_props);
            format!("{{{}}}", all.join(","))
        };

        let test_src = self.slice(test_expr.span());
        let then_lit = build_obj(&then_props);
        let else_lit = build_obj(&else_props);
        let replacement = format!("(({test_src})?{then_lit}:{else_lit})");

        if self.record_edit(obj.span, replacement) {
            self.out.lifted_cond_spreads += 1;
            true
        } else {
            false
        }
    }

    fn try_expand_known_shape_spread(&mut self, obj: &ObjectExpression<'a>) -> bool {
        if self.known_shapes.is_empty() {
            return false;
        }
        let mut expanded_any = false;
        let mut seen_keys: FxHashSet<String> = FxHashSet::default();
        let mut parts: Vec<String> = Vec::new();

        for prop in &obj.properties {
            match prop {
                ObjectPropertyKind::SpreadProperty(sp) => {
                    if let Expression::Identifier(id) = unwrap_parens(&sp.argument) {
                        let name = id.name.as_str();
                        if !self.block_shadowed.is_shadowed(name)
                            && let Some(keys) = self.lookup_known_shape(name)
                        {
                            expanded_any = true;
                            for k in keys {
                                if !seen_keys.insert(k.clone()) {
                                    return false;
                                }
                                if is_valid_js_ident(k) {
                                    parts.push(format!("{k}:{name}.{k}"));
                                } else {
                                    let qs = alloyc_mir::emit_js_string(k);
                                    parts.push(format!("{qs}:{name}[{qs}]"));
                                }
                            }
                            continue;
                        }
                    }
                    parts.push(self.slice(sp.span()).to_string());
                }
                _ => {
                    if let Some(k) = static_prop_key(prop)
                        && !seen_keys.insert(k)
                    {
                        return false;
                    }
                    parts.push(self.slice(prop.span()).to_string());
                }
            }
        }

        if !expanded_any {
            return false;
        }

        let replacement = format!("({{{}}})", parts.join(","));
        if self.record_edit(obj.span, replacement) {
            self.out.expanded_known_shapes += 1;
            true
        } else {
            false
        }
    }

    fn try_rewrite_object_assign(&mut self, call: &CallExpression<'a>) -> bool {
        if call.optional || call.arguments.len() < 2 {
            return false;
        }
        if self.object_shadowed_top || self.scope.is_shadowed("Object") {
            return false;
        }
        let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
            return false;
        };
        if me.optional || me.property.name.as_str() != "assign" {
            return false;
        }
        let Expression::Identifier(obj_id) = unwrap_parens(&me.object) else {
            return false;
        };
        if obj_id.name.as_str() != "Object" {
            return false;
        }

        // First argument must be an empty `{}`.
        let Some(arg0) = call.arguments[0].as_expression() else {
            return false;
        };
        let Expression::ObjectExpression(target_obj) = unwrap_parens(arg0) else {
            return false;
        };
        if !target_obj.properties.is_empty() {
            return false;
        }

        // Audit #17 P0.6 (`order`, `assign`):
        // `Object.assign({}, s, { y: expr })` evaluates ALL arguments BEFORE reading properties
        // of `s`, AND assigns via `[[Set]]` (triggering `__proto__` setter on `{}`!).
        // Only lower `Object.assign({}, ...)` to `{ ... }` when EVERY argument is either:
        // - a plain data object literal (no `__proto__`, pure values when preceded by a dynamic source), OR
        // - a proven local known-shape plain object (guaranteed no `__proto__` and no getters!).
        let is_jsc = self.target.engine == TargetEngine::Jsc;
        let mut parts: Vec<String> = Vec::new();
        let mut seen_lit_keys: FxHashSet<String> = FxHashSet::default();
        let mut dynamic_count = 0usize;

        for (idx, arg) in call.arguments.iter().enumerate().skip(1) {
            let Some(expr) = arg.as_expression() else {
                return false;
            };
            if let Expression::ObjectExpression(lit) = unwrap_parens(expr) {
                if !is_plain_data_object(lit) {
                    return false;
                }
                for p in &lit.properties {
                    let Some(k) = static_prop_key(p) else {
                        return false;
                    };
                    if k == "__proto__" || !seen_lit_keys.insert(k) {
                        return false;
                    }
                    if dynamic_count > 0
                        && let ObjectPropertyKind::ObjectProperty(op) = p
                        && !is_pure_prop_value(&op.value)
                    {
                        return false;
                    }
                    parts.push(self.slice(p.span()).to_string());
                }
            } else if let Expression::Identifier(id) = unwrap_parens(expr)
                && !self.block_shadowed.is_shadowed(id.name.as_str())
                && self.lookup_known_shape(id.name.as_str()).is_some()
            {
                dynamic_count += 1;
                if !is_jsc && (dynamic_count > 1 || idx != 1) {
                    return false;
                }
                parts.push(format!("...({})", self.slice(expr.span())));
            } else {
                return false;
            }
        }

        let replacement = format!("({{{}}})", parts.join(","));
        if self.record_edit(call.span, replacement) {
            self.out.lowered_object_assigns += 1;
            true
        } else {
            false
        }
    }
}

impl<'a> Visit<'a> for ObjectSpreadVisitor<'a, '_, '_> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        let bmark = self.block_shadowed.mark();
        let shapes = func
            .body
            .as_ref()
            .map(|b| self.collect_known_shapes_in_stmts(&b.statements))
            .unwrap_or_default();
        self.known_shapes.push(shapes);
        walk::walk_function(self, func, flags);
        self.known_shapes.pop();
        self.block_shadowed.pop_to(bmark);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        func: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        let bmark = self.block_shadowed.mark();
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        let shapes = match &func.body {
            oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) => {
                self.collect_known_shapes_in_stmts(&fb.statements)
            }
            _ => FxHashMap::default(),
        };
        self.known_shapes.push(shapes);
        walk::walk_arrow_function_expression(self, func);
        self.known_shapes.pop();
        self.block_shadowed.pop_to(bmark);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let bmark = self.block_shadowed.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        push_stmt_decl_names(&block.body, &mut self.block_shadowed);
        walk::walk_block_statement(self, block);
        self.block_shadowed.pop_to(bmark);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let bmark = self.block_shadowed.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.scope);
            push_binding_names(&p.pattern, &mut self.block_shadowed);
        }
        walk::walk_catch_clause(self, clause);
        self.block_shadowed.pop_to(bmark);
        self.scope.pop_to(mark);
    }

    fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
        if self.try_rewrite_object_expr(obj) {
            return;
        }
        walk::walk_object_expression(self, obj);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.try_rewrite_object_assign(call) {
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

/// True if every property in `obj` is a plain non-computed data property (`PropertyKind::Init`)
/// with a static key != `"__proto__"`, no getters/setters, no methods, and no spreads.
fn is_plain_data_object(obj: &ObjectExpression<'_>) -> bool {
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(_) = prop else {
            return false;
        };
        let Some(k) = static_prop_key(prop) else {
            return false;
        };
        if k == "__proto__" {
            return false;
        }
    }
    true
}

fn extract_plain_static_keys(obj: &ObjectExpression<'_>) -> Option<Vec<String>> {
    if !is_plain_data_object(obj) {
        return None;
    }
    let mut keys = Vec::with_capacity(obj.properties.len());
    let mut seen = FxHashSet::default();
    for p in &obj.properties {
        let k = static_prop_key(p)?;
        if !seen.insert(k.clone()) {
            return None;
        }
        keys.push(k);
    }
    Some(keys)
}

fn static_prop_key(prop: &ObjectPropertyKind<'_>) -> Option<String> {
    let key = match prop {
        ObjectPropertyKind::ObjectProperty(p) => &p.key,
        ObjectPropertyKind::MethodProperty(m) => &m.key,
        ObjectPropertyKind::SpreadProperty(_) => return None,
    };
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StaticStringLiteral(s) => s.value.as_str().map(str::to_string),
        PropertyKey::StaticNumericLiteral(n) => Some(format!("{}", n.value)),
        _ => None,
    }
}

/// Pure, cheap value expression safe to duplicate across ternary branches without side effects.
fn is_pure_prop_value(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::Identifier(_)
        | Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        Expression::UnaryExpression(u) => matches!(
            u.operator,
            oxc_ast::ast::UnaryOperator::Void
                | oxc_ast::ast::UnaryOperator::LogicalNot
                | oxc_ast::ast::UnaryOperator::UnaryNegation
                | oxc_ast::ast::UnaryOperator::UnaryPlus
                | oxc_ast::ast::UnaryOperator::Typeof
        ) && is_pure_prop_value(&u.argument),
        _ => false,
    }
}

fn top_level_declares_ident(program: &Program<'_>, name: &str) -> bool {
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && id.name.as_str() == name
                    {
                        return true;
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if f.id.as_ref().is_some_and(|id| id.name.as_str() == name) {
                    return true;
                }
            }
            Statement::ClassDeclaration(c) => {
                if c.id.as_ref().is_some_and(|id| id.name.as_str() == name) {
                    return true;
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers
                    && specs.iter().any(|s| s.local().name.as_str() == name)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn is_pure_cond_test(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::Identifier(_)
        | Expression::BooleanLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        Expression::UnaryExpression(u) => {
            matches!(
                u.operator,
                UnaryOperator::LogicalNot | UnaryOperator::Typeof | UnaryOperator::Void
            ) && is_pure_cond_test(&u.argument)
        }
        Expression::BinaryExpression(b) => {
            matches!(
                b.operator,
                oxc_ast::ast::BinaryOperator::StrictEquality
                    | oxc_ast::ast::BinaryOperator::StrictInequality
            ) && is_pure_cond_test(&b.left)
                && is_pure_cond_test(&b.right)
        }
        Expression::LogicalExpression(l) => {
            is_pure_cond_test(&l.left) && is_pure_cond_test(&l.right)
        }
        _ => false,
    }
}

/// Pre-index identifiers appearing directly inside object spread properties (`{ ...id }`)
/// or `Object.assign(..., id, ...)` arguments so we skip non-spread locals in O(1).
fn collect_spread_or_assign_idents<'a>(stmts: &[Statement<'a>]) -> FxHashSet<&'a str> {
    struct DemandScan<'a> {
        demanded: FxHashSet<&'a str>,
    }
    impl<'a> Visit<'a> for DemandScan<'a> {
        fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
            for prop in &obj.properties {
                if let ObjectPropertyKind::SpreadProperty(sp) = prop
                    && let Expression::Identifier(id) = unwrap_parens(&sp.argument)
                {
                    self.demanded.insert(id.name.as_str());
                }
            }
            walk::walk_object_expression(self, obj);
        }
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if !call.optional
                && call.arguments.len() >= 2
                && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && !me.optional
                && me.property.name.as_str() == "assign"
            {
                for arg in &call.arguments[1..] {
                    if let Some(expr) = arg.as_expression()
                        && let Expression::Identifier(id) = unwrap_parens(expr)
                    {
                        self.demanded.insert(id.name.as_str());
                    }
                }
            }
            walk::walk_call_expression(self, call);
        }
    }
    let mut scan = DemandScan {
        demanded: FxHashSet::default(),
    };
    for s in stmts {
        scan.visit_statement(s);
    }
    scan.demanded
}

/// Single-pass O(N) read-only / non-escaping analysis for all candidate known-shape locals in `stmts`.
fn batch_check_readonly_non_escaping_objects<'a>(
    stmts: &[Statement<'a>],
    candidates: &mut FxHashMap<&'a str, (u32, Vec<String>, bool)>,
) {
    struct BatchScan<'a, 'c> {
        candidates: &'c mut FxHashMap<&'a str, (u32, Vec<String>, bool)>,
        scope: ScopeStack<'a>,
        nested_fn_depth: usize,
    }
    impl<'a> BatchScan<'a, '_> {
        fn match_candidate(&self, expr: &Expression<'a>) -> Option<&'a str> {
            let Expression::Identifier(id) = unwrap_parens(expr) else {
                return None;
            };
            let name = id.name.as_str();
            if self.scope.is_shadowed(name) {
                return None;
            }
            let &(ignore_before, _, _) = self.candidates.get(name)?;
            (id.span.start >= ignore_before).then_some(name)
        }
        fn disqualify(&mut self, name: &str) {
            if let Some(entry) = self.candidates.get_mut(name) {
                entry.2 = true;
            }
        }
        fn disqualify_expr(&mut self, expr: &Expression<'a>) {
            if let Some(name) = self.match_candidate(expr) {
                self.disqualify(name);
            }
        }
    }
    impl<'a> Visit<'a> for BatchScan<'a, '_> {
        fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            let mark = self.scope.mark();
            if let Some(id) = &f.id {
                self.scope.push(id.name.as_str());
            }
            for p in &f.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(r) = &f.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
            }
            self.nested_fn_depth += 1;
            walk::walk_function(self, f, flags);
            self.nested_fn_depth -= 1;
            self.scope.pop_to(mark);
        }
        fn visit_arrow_function_expression(&mut self, f: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
            let mark = self.scope.mark();
            for p in &f.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(r) = &f.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
            }
            self.nested_fn_depth += 1;
            walk::walk_arrow_function_expression(self, f);
            self.nested_fn_depth -= 1;
            self.scope.pop_to(mark);
        }
        fn visit_block_statement(&mut self, b: &oxc_ast::ast::BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decl_names(&b.body, &mut self.scope);
            walk::walk_block_statement(self, b);
            self.scope.pop_to(mark);
        }
        fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
            let mark = self.scope.mark();
            if let Some(p) = &clause.param {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_catch_clause(self, clause);
            self.scope.pop_to(mark);
        }
        fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
            match &a.left {
                AssignmentTarget::AssignmentTargetIdentifier(id)
                    if !self.scope.is_shadowed(id.name.as_str()) =>
                {
                    self.disqualify(id.name.as_str());
                }
                AssignmentTarget::StaticMemberExpression(me) => self.disqualify_expr(&me.object),
                AssignmentTarget::ComputedMemberExpression(me) => self.disqualify_expr(&me.object),
                _ => {}
            }
            walk::walk_assignment_expression(self, a);
        }
        fn visit_update_expression(&mut self, u: &UpdateExpression<'a>) {
            match &u.argument {
                SimpleAssignmentTarget::AssignmentTargetIdentifier(id)
                    if !self.scope.is_shadowed(id.name.as_str()) =>
                {
                    self.disqualify(id.name.as_str());
                }
                SimpleAssignmentTarget::StaticMemberExpression(me) => {
                    self.disqualify_expr(&me.object);
                }
                SimpleAssignmentTarget::ComputedMemberExpression(me) => {
                    self.disqualify_expr(&me.object);
                }
                _ => {}
            }
            walk::walk_update_expression(self, u);
        }
        fn visit_unary_expression(&mut self, u: &UnaryExpression<'a>) {
            if u.operator == UnaryOperator::Delete {
                match unwrap_parens(&u.argument) {
                    Expression::StaticMemberExpression(me) => self.disqualify_expr(&me.object),
                    Expression::ComputedMemberExpression(me) => self.disqualify_expr(&me.object),
                    _ => {}
                }
            }
            walk::walk_unary_expression(self, u);
        }
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if !call.optional
                && call.arguments.len() >= 2
                && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && !me.optional
                && me.property.name.as_str() == "assign"
                && let Expression::Identifier(obj_id) = unwrap_parens(&me.object)
                && obj_id.name.as_str() == "Object"
                && !self.scope.is_shadowed("Object")
                && let Some(first_arg) = call.arguments[0].as_expression()
                && let Expression::ObjectExpression(first_obj) = unwrap_parens(first_arg)
                && first_obj.properties.is_empty()
            {
                for arg in &call.arguments[1..] {
                    if let Some(expr) = arg.as_expression()
                        && let Some(name) = self.match_candidate(expr)
                    {
                        if self.nested_fn_depth > 0 {
                            self.disqualify(name);
                        }
                        continue;
                    }
                    self.visit_argument(arg);
                }
                return;
            }
            match unwrap_parens(&call.callee) {
                Expression::StaticMemberExpression(me) => self.disqualify_expr(&me.object),
                Expression::ComputedMemberExpression(me) => self.disqualify_expr(&me.object),
                _ => {}
            }
            walk::walk_call_expression(self, call);
        }
        fn visit_tagged_template_expression(
            &mut self,
            tpl: &oxc_ast::ast::TaggedTemplateExpression<'a>,
        ) {
            match unwrap_parens(&tpl.tag) {
                Expression::StaticMemberExpression(me) => self.disqualify_expr(&me.object),
                Expression::ComputedMemberExpression(me) => self.disqualify_expr(&me.object),
                _ => {}
            }
            walk::walk_tagged_template_expression(self, tpl);
        }
        fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
            if let Some(name) = self.match_candidate(&me.object) {
                if self.nested_fn_depth > 0 {
                    self.disqualify(name);
                }
                return;
            }
            walk::walk_static_member_expression(self, me);
        }
        fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
            for prop in &obj.properties {
                if let ObjectPropertyKind::SpreadProperty(sp) = prop
                    && let Some(name) = self.match_candidate(&sp.argument)
                {
                    if self.nested_fn_depth > 0 {
                        self.disqualify(name);
                    }
                    continue;
                }
                self.visit_object_property_kind(prop);
            }
        }
        fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
            let name = id.name.as_str();
            if !self.scope.is_shadowed(name)
                && let Some(entry) = self.candidates.get_mut(name)
                && id.span.start >= entry.0
            {
                entry.2 = true;
            }
        }
    }

    let mut scan = BatchScan {
        candidates,
        scope: ScopeStack::new(),
        nested_fn_depth: 0,
    };
    for s in stmts {
        scan.visit_statement(s);
    }
}
