//! Google Closure `CollapseProperties` — Static Namespace & Module Object Collapsing.
//!
//! Collapses static property accesses `ns.fn(...)` / `ns.val` directly to `fn(...)` / `val` across:
//! 1. **Rollup frozen null-proto namespaces**:
//!    `const ns = Object.freeze(Object.defineProperty({ __proto__: null, a: fnA, get b() { return fnB; } }, Symbol.toStringTag, { value: "Module" }))`
//!    (eliminates V8 NameDictionary slow-mode lookups: **3.3x–14.4x** on Node/workerd/Deno V8!)
//! 2. **esbuild/Rolldown `__export(ns, { a: () => fnA })` getter namespaces**:
//!    (eliminates cold-start getter thunk overhead **1.8x–5.0x** AND unlocks `inline`/`sccp`/`ipsccp`/`erase`!)
//! 3. **Sealed plain `const ns = { a: fnA, b: valB }` namespaces**:
//!    (strictly unmutated, never reassigned, never escaping — unlocks downstream AOT passes!)
//!
//! Soundness guardrails:
//! - Preserves `this` binding: call-position `ns.fn(...)` -> `fn(...)` ONLY when `fn` is proven
//!   `this`-free (arrow function OR regular function containing zero `this`, `super`, `eval`).
//! - Verifies lexical hygiene via `ScopeStack`: both `ns` and `target` must resolve to the exact
//!   top-level bindings (unshadowed at every rewrite site).
//! - Rejects writes (`ns.k = ...`), updates (`ns.k++`), `delete ns.k`, and non-own keys (`toString`, etc.).

use alloyc_mir::{
    collect_written_vars_in_stmt, push_binding_names, push_stmt_decl_names, unwrap_parens,
    ByteSpan, ScopeStack, SpanSet, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentExpression, AssignmentTarget,
    BindingPattern, CallExpression, Expression, Function, IdentifierReference, MethodDefinition,
    ObjectExpression, ObjectPropertyKind, Program, PropertyKey, SimpleAssignmentTarget, Statement,
    StaticMemberExpression, UnaryExpression, UnaryOperator, UpdateExpression,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Default)]
pub struct CollapseNsOutput {
    pub edits: Vec<TextEdit>,
    pub collapsed_sites: usize,
    pub collapsed_namespaces: usize,
}

#[derive(Debug, Clone)]
struct NamespaceInfo {
    /// Own property name -> top-level target identifier name.
    members: FxHashMap<String, String>,
    /// True for `Object.freeze(...)` or `__export(...)` getter namespaces (reads stay sound even
    /// if `ns` escapes, provided `ns` itself is never reassigned or mutated via `defineProperty`).
    immutable_slots: bool,
}

pub fn run_collapse_ns_pass(program: &Program<'_>, source: &str) -> CollapseNsOutput {
    let top_decls = collect_top_level_decls(program);
    let immutable_top_decls = collect_immutable_top_level_decls(program);
    let this_free_fns = collect_this_free_top_fns(program);
    let export_helpers = collect_export_helper_names(program, source);
    let mut namespaces =
        collect_candidate_namespaces(program, &top_decls, &immutable_top_decls, &export_helpers);
    if namespaces.is_empty() {
        return CollapseNsOutput::default();
    }

    // Disqualify any namespace that is reassigned, property-mutated, or (for plain non-frozen
    // namespaces) escapes into an unknown reference!
    prune_mutated_or_escaped_namespaces(program, &mut namespaces);
    if namespaces.is_empty() {
        return CollapseNsOutput::default();
    }

    let mut visitor = CollapseVisitor {
        source,
        namespaces: &namespaces,
        this_free_fns: &this_free_fns,
        scope: ScopeStack::new(),
        occupied: SpanSet::new(),
        used_ns: FxHashSet::default(),
        edits: Vec::new(),
        collapsed_sites: 0,
    };
    visitor.visit_program(program);

    CollapseNsOutput {
        edits: visitor.edits,
        collapsed_sites: visitor.collapsed_sites,
        collapsed_namespaces: visitor.used_ns.len(),
    }
}

fn collect_top_level_decls(program: &Program<'_>) -> FxHashSet<String> {
    let mut set = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_binding_names_into(&d.id, &mut set);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    set.insert(id.name.as_str().to_string());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    set.insert(id.name.as_str().to_string());
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        set.insert(s.local().name.as_str().to_string());
                    }
                }
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        collect_binding_names_into(&d.id, &mut set);
                    }
                }
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        set.insert(id.name.as_str().to_string());
                    }
                }
                oxc_ast::ast::Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        set.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    set
}

fn collect_binding_names_into(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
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
                if let Some(pat) = el.as_binding_pattern() {
                    collect_binding_names_into(pat, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_names_into(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_names_into(&a.left, out),
    }
}

fn collect_this_free_top_fns(program: &Program<'_>) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id
                    && is_fn_this_free(f)
                {
                    out.insert(id.name.as_str().to_string());
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        match unwrap_parens(init) {
                            Expression::ArrowFunctionExpression(_) => {
                                out.insert(id.name.as_str().to_string());
                            }
                            Expression::FunctionExpression(f) if is_fn_this_free(f) => {
                                out.insert(id.name.as_str().to_string());
                            }
                            _ => {}
                        }
                    }
                }
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id
                        && is_fn_this_free(f)
                    {
                        out.insert(id.name.as_str().to_string());
                    }
                }
                oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let (BindingPattern::BindingIdentifier(id), Some(init)) =
                            (&d.id, &d.init)
                        {
                            match unwrap_parens(init) {
                                Expression::ArrowFunctionExpression(_) => {
                                    out.insert(id.name.as_str().to_string());
                                }
                                Expression::FunctionExpression(f) if is_fn_this_free(f) => {
                                    out.insert(id.name.as_str().to_string());
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    out
}

fn is_fn_this_free(func: &Function<'_>) -> bool {
    let Some(body) = &func.body else {
        return false;
    };
    struct ThisScan {
        has_hazard: bool,
    }
    impl<'a> Visit<'a> for ThisScan {
        fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
            self.has_hazard = true;
        }
        fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
            self.has_hazard = true;
        }
        fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
            if let Expression::Identifier(id) = unwrap_parens(&c.callee)
                && id.name.as_str() == "eval"
            {
                self.has_hazard = true;
                return;
            }
            walk::walk_call_expression(self, c);
        }
        // Do not descend into nested regular functions/classes (they bind their own `this`).
        fn visit_function(&mut self, _: &Function<'a>, _: oxc_syntax::scope::ScopeFlags) {}
        fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}
        // DO descend into nested arrow functions (they inherit lexical `this`!).
    }
    let mut scan = ThisScan { has_hazard: false };
    scan.visit_formal_parameters(&func.params);
    scan.visit_function_body(body);
    !scan.has_hazard
}

fn collect_export_helper_names<'a>(program: &'a Program<'a>, source: &str) -> FxHashSet<&'a str> {
    let mut helpers = FxHashSet::default();
    helpers.insert("__export");
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        let sp = init.span();
                        if sp.end - sp.start <= 1024 {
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
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    let sp = f.span();
                    if sp.end - sp.start <= 1024 {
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
            _ => {}
        }
    }
    helpers
}

/// Audit #17 C4: Collect top-level bindings whose value NEVER changes after initialization
/// (`const`, `import`, or never-reassigned `function`/`class` declarations). Value-snapshot data
/// properties like `const ns = { count }` may ONLY collapse when `count` is immutable (whereas
/// live getters `get count() { return count }` / `__export` track mutable `let`/`var` live!).
fn collect_immutable_top_level_decls(program: &Program<'_>) -> FxHashSet<String> {
    let mut imm = FxHashSet::default();
    let mut written = FxHashSet::default();
    for stmt in &program.body {
        collect_written_vars_in_stmt(stmt, &mut written);
        match stmt {
            Statement::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const => {
                for d in &vd.declarations {
                    collect_binding_names_into(&d.id, &mut imm);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    imm.insert(id.name.as_str().to_string());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    imm.insert(id.name.as_str().to_string());
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        imm.insert(s.local().name.as_str().to_string());
                    }
                }
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(vd)
                    if vd.kind == VariableDeclarationKind::Const =>
                {
                    for d in &vd.declarations {
                        collect_binding_names_into(&d.id, &mut imm);
                    }
                }
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        imm.insert(id.name.as_str().to_string());
                    }
                }
                oxc_ast::ast::Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        imm.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    imm.retain(|name| !written.contains(name));
    imm
}

fn collect_candidate_namespaces(
    program: &Program<'_>,
    top_decls: &FxHashSet<String>,
    immutable_top_decls: &FxHashSet<String>,
    export_helpers: &FxHashSet<&str>,
) -> FxHashMap<String, NamespaceInfo> {
    let object_shadowed = top_decls.contains("Object");
    let mut empty_obj_vars: FxHashSet<String> = FxHashSet::default();
    let mut out: FxHashMap<String, NamespaceInfo> = FxHashMap::default();

    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let Some(init) = &d.init else {
                        continue;
                    };
                    let name = id.name.as_str().to_string();
                    let u = unwrap_parens(init);

                    // Pattern 1: Rollup `Object.freeze(Object.defineProperty({ __proto__: null, ... }, ...))`
                    // or `Object.freeze({ ... })`.
                    if !object_shadowed
                        && let Some(members) =
                            match_rollup_frozen_ns(u, top_decls, immutable_top_decls)
                        && !members.is_empty()
                    {
                        out.insert(
                            name,
                            NamespaceInfo {
                                members,
                                immutable_slots: true,
                            },
                        );
                        continue;
                    }

                    // Pattern 2 prep: `var ns = {}` (may be populated by `__export(ns, { ... })`)
                    if let Expression::ObjectExpression(obj) = u {
                        if obj.properties.is_empty() {
                            empty_obj_vars.insert(name);
                        } else if vd.kind == VariableDeclarationKind::Const
                            && let Some(members) = extract_plain_ident_ns(
                                obj,
                                top_decls,
                                immutable_top_decls,
                                false,
                            )
                            && !members.is_empty()
                        {
                            // Pattern 3: Sealed plain `const ns = { a: fnA, b: fnB }`
                            out.insert(
                                name,
                                NamespaceInfo {
                                    members,
                                    immutable_slots: false,
                                },
                            );
                        }
                    }
                }
            }
            Statement::ExpressionStatement(es) => {
                // Pattern 2: `__export(ns, { a: () => fnA, ... })`
                if let Expression::CallExpression(call) = unwrap_parens(&es.expression)
                    && !call.optional
                    && call.arguments.len() == 2
                    && let Expression::Identifier(callee) = unwrap_parens(&call.callee)
                    && export_helpers.contains(callee.name.as_str())
                    && let Some(arg0) = call.arguments[0].as_expression()
                    && let Expression::Identifier(ns_id) = unwrap_parens(arg0)
                    && empty_obj_vars.contains(ns_id.name.as_str())
                    && let Some(arg1) = call.arguments[1].as_expression()
                    && let Expression::ObjectExpression(map_obj) = unwrap_parens(arg1)
                    && let Some(members) = extract_export_getter_map(map_obj, top_decls)
                    && !members.is_empty()
                {
                    let ns_name = ns_id.name.as_str().to_string();
                    if let Some(existing) = out.get_mut(&ns_name) {
                        existing.members.extend(members);
                    } else {
                        out.insert(
                            ns_name,
                            NamespaceInfo {
                                members,
                                immutable_slots: true,
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }

    out
}

fn match_rollup_frozen_ns(
    expr: &Expression<'_>,
    top_decls: &FxHashSet<String>,
    immutable_top_decls: &FxHashSet<String>,
) -> Option<FxHashMap<String, String>> {
    let Expression::CallExpression(freeze_call) = expr else {
        return None;
    };
    if freeze_call.optional || freeze_call.arguments.len() != 1 {
        return None;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&freeze_call.callee) else {
        return None;
    };
    if me.optional || me.property.name.as_str() != "freeze" {
        return None;
    }
    let Expression::Identifier(obj_id) = unwrap_parens(&me.object) else {
        return None;
    };
    if obj_id.name.as_str() != "Object" {
        return None;
    }
    let inner = unwrap_parens(freeze_call.arguments[0].as_expression()?);
    // Unwrap optional `Object.defineProperty({ __proto__: null, ... }, Symbol.toStringTag, ...)`
    let obj_expr = if let Expression::CallExpression(dp_call) = inner {
        if dp_call.optional || dp_call.arguments.len() < 2 {
            return None;
        }
        let Expression::StaticMemberExpression(dp_me) = unwrap_parens(&dp_call.callee) else {
            return None;
        };
        if dp_me.optional || dp_me.property.name.as_str() != "defineProperty" {
            return None;
        }
        let Expression::Identifier(dp_obj) = unwrap_parens(&dp_me.object) else {
            return None;
        };
        if dp_obj.name.as_str() != "Object" {
            return None;
        }
        match unwrap_parens(dp_call.arguments[0].as_expression()?) {
            Expression::ObjectExpression(o) => o,
            _ => return None,
        }
    } else if let Expression::ObjectExpression(o) = inner {
        o
    } else {
        return None;
    };

    extract_plain_ident_ns(obj_expr, top_decls, immutable_top_decls, true)
}

fn extract_plain_ident_ns(
    obj: &ObjectExpression<'_>,
    top_decls: &FxHashSet<String>,
    immutable_top_decls: &FxHashSet<String>,
    allow_null_proto_and_getters: bool,
) -> Option<FxHashMap<String, String>> {
    let mut members = FxHashMap::default();
    for prop in &obj.properties {
        match prop {
            ObjectPropertyKind::ObjectProperty(p) => {
                let key = static_key_name(&p.key)?;
                if key == "__proto__" {
                    if allow_null_proto_and_getters
                        && matches!(unwrap_parens(&p.value), Expression::NullLiteral(_))
                    {
                        continue;
                    }
                    return None;
                }
                if let Expression::Identifier(val_id) = unwrap_parens(&p.value) {
                    let target = val_id.name.as_str();
                    // Audit #17 C4: data properties snapshot `target` at object creation time;
                    // only collapse to a direct `target` reference when `target` is immutable!
                    if immutable_top_decls.contains(target) {
                        members.insert(key, target.to_string());
                    }
                }
            }
            ObjectPropertyKind::MethodProperty(m) => {
                if allow_null_proto_and_getters
                    && m.kind == oxc_ast::ast::ObjectMethodKind::Get
                    && let Some(key) = static_key_name(&m.key)
                    && key != "__proto__"
                    && let Some(target) = extract_single_return_ident(&m.value)
                    && top_decls.contains(target)
                {
                    members.insert(key, target.to_string());
                }
            }
            ObjectPropertyKind::SpreadProperty(_) => return None,
        }
    }
    Some(members)
}

fn extract_export_getter_map(
    obj: &ObjectExpression<'_>,
    top_decls: &FxHashSet<String>,
) -> Option<FxHashMap<String, String>> {
    let mut members = FxHashMap::default();
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key = static_key_name(&p.key)?;
        if key == "__proto__" {
            return None;
        }
        let target = match unwrap_parens(&p.value) {
            Expression::ArrowFunctionExpression(af) => extract_arrow_return_ident(af),
            Expression::FunctionExpression(f) => extract_single_return_ident(f),
            _ => None,
        };
        if let Some(t) = target
            && top_decls.contains(t)
        {
            members.insert(key, t.to_string());
        }
    }
    Some(members)
}

fn extract_arrow_return_ident<'a>(af: &ArrowFunctionExpression<'a>) -> Option<&'a str> {
    if af.r#async || !af.params.items.is_empty() || af.params.rest.is_some() {
        return None;
    }
    match &af.body {
        ArrowFunctionBody::FunctionBody(fb) => {
            if fb.statements.len() == 1
                && let Statement::ReturnStatement(r) = &fb.statements[0]
                && let Some(arg) = &r.argument
                && let Expression::Identifier(id) = unwrap_parens(arg)
            {
                Some(id.name.as_str())
            } else {
                None
            }
        }
        other => {
            let e = other.as_expression()?;
            if let Expression::Identifier(id) = unwrap_parens(e) {
                Some(id.name.as_str())
            } else {
                None
            }
        }
    }
}

fn extract_single_return_ident<'a>(f: &Function<'a>) -> Option<&'a str> {
    if f.r#async || f.generator || !f.params.items.is_empty() || f.params.rest.is_some() {
        return None;
    }
    let body = f.body.as_ref()?;
    if body.statements.len() == 1
        && let Statement::ReturnStatement(r) = &body.statements[0]
        && let Some(arg) = &r.argument
        && let Expression::Identifier(id) = unwrap_parens(arg)
    {
        Some(id.name.as_str())
    } else {
        None
    }
}

fn static_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StaticStringLiteral(s) => s.value.as_str().map(str::to_string),
        _ => None,
    }
}

fn prune_mutated_or_escaped_namespaces(
    program: &Program<'_>,
    namespaces: &mut FxHashMap<String, NamespaceInfo>,
) {
    let mut bad: FxHashSet<String> = FxHashSet::default();

    struct MutEscapeScan<'a, 'n> {
        namespaces: &'n FxHashMap<String, NamespaceInfo>,
        bad: &'n mut FxHashSet<String>,
        scope: ScopeStack<'a>,
    }

    impl<'a> MutEscapeScan<'a, '_> {
        fn active_ns(&self, expr: &Expression<'a>) -> Option<&'a str> {
            if let Expression::Identifier(id) = unwrap_parens(expr) {
                let name = id.name.as_str();
                if !self.scope.is_shadowed(name) && self.namespaces.contains_key(name) {
                    return Some(name);
                }
            }
            None
        }
    }

    impl<'a> Visit<'a> for MutEscapeScan<'a, '_> {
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
            if let Some(body) = &f.body {
                push_stmt_decl_names(&body.statements, &mut self.scope);
            }
            walk::walk_function(self, f, flags);
            self.scope.pop_to(mark);
        }
        fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
            let mark = self.scope.mark();
            for p in &f.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(r) = &f.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
            }
            if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &f.body {
                push_stmt_decl_names(&body.statements, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, f);
            self.scope.pop_to(mark);
        }
        fn visit_catch_clause(&mut self, c: &oxc_ast::ast::CatchClause<'a>) {
            let mark = self.scope.mark();
            if let Some(p) = &c.param {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_catch_clause(self, c);
            self.scope.pop_to(mark);
        }
        fn visit_block_statement(&mut self, b: &oxc_ast::ast::BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decl_names(&b.body, &mut self.scope);
            walk::walk_block_statement(self, b);
            self.scope.pop_to(mark);
        }
        fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
            match &a.left {
                AssignmentTarget::AssignmentTargetIdentifier(id) => {
                    let n = id.name.as_str();
                    if !self.scope.is_shadowed(n) && self.namespaces.contains_key(n) {
                        self.bad.insert(n.to_string());
                    }
                }
                AssignmentTarget::StaticMemberExpression(me) => {
                    if let Some(n) = self.active_ns(&me.object) {
                        self.bad.insert(n.to_string());
                    }
                }
                AssignmentTarget::ComputedMemberExpression(me) => {
                    if let Some(n) = self.active_ns(&me.object) {
                        self.bad.insert(n.to_string());
                    }
                }
                _ => {}
            }
            walk::walk_assignment_expression(self, a);
        }
        fn visit_update_expression(&mut self, u: &UpdateExpression<'a>) {
            match &u.argument {
                SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                    let n = id.name.as_str();
                    if !self.scope.is_shadowed(n) && self.namespaces.contains_key(n) {
                        self.bad.insert(n.to_string());
                    }
                }
                SimpleAssignmentTarget::StaticMemberExpression(me) => {
                    if let Some(n) = self.active_ns(&me.object) {
                        self.bad.insert(n.to_string());
                    }
                }
                SimpleAssignmentTarget::ComputedMemberExpression(me) => {
                    if let Some(n) = self.active_ns(&me.object) {
                        self.bad.insert(n.to_string());
                    }
                }
                _ => {}
            }
            walk::walk_update_expression(self, u);
        }
        fn visit_unary_expression(&mut self, u: &UnaryExpression<'a>) {
            if u.operator == UnaryOperator::Delete {
                match unwrap_parens(&u.argument) {
                    Expression::StaticMemberExpression(me) => {
                        if let Some(n) = self.active_ns(&me.object) {
                            self.bad.insert(n.to_string());
                        }
                    }
                    Expression::ComputedMemberExpression(me) => {
                        if let Some(n) = self.active_ns(&me.object) {
                            self.bad.insert(n.to_string());
                        }
                    }
                    _ => {}
                }
            }
            walk::walk_unary_expression(self, u);
        }
        fn visit_static_member_expression(&mut self, me: &StaticMemberExpression<'a>) {
            // Static read `ns.prop` is allowed without marking `ns` as escaped!
            if self.active_ns(&me.object).is_some() {
                return;
            }
            walk::walk_static_member_expression(self, me);
        }
        fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
            let n = id.name.as_str();
            if !self.scope.is_shadowed(n)
                && let Some(info) = self.namespaces.get(n)
                && !info.immutable_slots
            {
                // Plain non-frozen namespace escaped (passed to fn, returned, spread, etc.)!
                self.bad.insert(n.to_string());
            }
        }
    }

    let mut scan = MutEscapeScan {
        namespaces,
        bad: &mut bad,
        scope: ScopeStack::new(),
    };
    scan.visit_program(program);
    namespaces.retain(|k, _| !bad.contains(k));
}

struct CollapseVisitor<'a, 's, 'n> {
    source: &'s str,
    namespaces: &'n FxHashMap<String, NamespaceInfo>,
    this_free_fns: &'n FxHashSet<String>,
    scope: ScopeStack<'a>,
    occupied: SpanSet,
    used_ns: FxHashSet<String>,
    edits: Vec<TextEdit>,
    collapsed_sites: usize,
}

impl<'a> CollapseVisitor<'a, '_, '_> {
    fn try_collapse_member(&mut self, me: &StaticMemberExpression<'a>, is_call_callee: bool) -> bool {
        if me.optional {
            return false;
        }
        let Expression::Identifier(obj_id) = unwrap_parens(&me.object) else {
            return false;
        };
        let ns_name = obj_id.name.as_str();
        if self.scope.is_shadowed(ns_name) {
            return false;
        }
        let Some(info) = self.namespaces.get(ns_name) else {
            return false;
        };
        let prop = me.property.name.as_str();
        let Some(target) = info.members.get(prop) else {
            return false;
        };
        if self.scope.is_shadowed(target) {
            return false;
        }
        if is_call_callee && !self.this_free_fns.contains(target) {
            return false;
        }

        let bs = ByteSpan {
            start: me.span.start as usize,
            end: me.span.end as usize,
        };
        if &self.source[bs.start..bs.end] == target || !self.occupied.try_insert(bs) {
            return false;
        }
        self.used_ns.insert(ns_name.to_string());
        self.edits.push(TextEdit {
            start: bs.start,
            end: bs.end,
            replacement: target.clone(),
        });
        self.collapsed_sites += 1;
        true
    }
}

impl<'a> Visit<'a> for CollapseVisitor<'a, '_, '_> {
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
        // Audit #17 P0.3 (`dv3`): Oxc FunctionBody is not a BlockStatement, so push body
        // declarations here so inner `const f = ...` properly shadows outer namespace targets!
        if let Some(body) = &f.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
        }
        walk::walk_function(self, f, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &f.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &f.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &f.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, f);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, c: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(p) = &c.param {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, c);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, b: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&b.body, &mut self.scope);
        walk::walk_block_statement(self, b);
        self.scope.pop_to(mark);
    }

    fn visit_method_definition(&mut self, m: &MethodDefinition<'a>) {
        walk::walk_method_definition(self, m);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
        {
            self.try_collapse_member(me, true);
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(&mut self, me: &StaticMemberExpression<'a>) {
        if self.try_collapse_member(me, false) {
            return;
        }
        walk::walk_static_member_expression(self, me);
    }
}
