//! Elixir-inspired Closed-World Polymorphic Devirtualization (`Protocol.Consolidate`).
//!
//! In a closed post-bundle JS module, detects non-exported static dispatch tables:
//! ```js
//! const codec = { encode: encodeUtf8, decode: decodeUtf8 };
//! export const run = (x) => codec.encode(x);
//! ```
//! (or `Object.freeze({ ... })` with identifier or closed-pure arrow properties) where:
//! - `codec` is never exported, never mutated, and never escapes (all references are direct
//!   static member calls `codec.prop(args...)`),
//! - the target method never references `this` (preserving receiver semantics!), and
//! - target bindings are immutable top-level `const`/`function` declarations.
//!
//! Consolidates `codec.encode(x)` directly into `encodeUtf8(x)`, eliminating dynamic
//! property lookup and unlocking downstream `inline`, `specialize`, and `erase` passes!

use alloyc_air::{StringDispatchMode, TargetProfile, OVEN_BUN_JSC};
use alloyc_mir::{
    compute_hoist_insert_pos, emit_js_string, overlaps_any_span, pick_safe_prefix,
    push_binding_names, unwrap_parens, ByteSpan, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, BindingPattern, CallExpression, Expression,
    Function, ObjectExpression, ObjectPropertyKind, Program, PropertyKey, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct DevirtOutput {
    pub edits: Vec<TextEdit>,
    pub devirtualized_calls: usize,
}

/// Consolidate closed-world static dispatch-table calls into direct function calls.
pub fn run_devirt_pass(program: &Program<'_>, source: &str) -> DevirtOutput {
    run_devirt_pass_for_target(program, source, &OVEN_BUN_JSC)
}

/// Target-aware closed-world devirtualization:
/// - Static `M.foo(...args) -> foo(...args)` is a universal win across all JS engines.
/// - Dynamic `M[key](...args) -> switch(key)` (`Protocol.Consolidate`) wins 1.58x on JSC
///   (`op_switch_string` is O(1)), but regresses 0.63x-0.76x on V8 non-interned strings vs
///   V8's O(1) hidden-class property lookup, so it is gated on `StringDispatchMode::Native`.
pub fn run_devirt_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> DevirtOutput {
    if !source.contains('{') || (!source.contains('.') && !source.contains('[')) {
        return DevirtOutput {
            edits: Vec::new(),
            devirtualized_calls: 0,
        };
    }

    let mut dyn_check = DevirtDynCheck::default();
    dyn_check.visit_program(program);
    if dyn_check.has_dynamic_scope {
        return DevirtOutput {
            edits: Vec::new(),
            devirtualized_calls: 0,
        };
    }

    // Track top-level declaration counts so duplicate `var` bindings are never treated as closed.
    fn count_binding_names(pat: &BindingPattern<'_>, counts: &mut FxHashMap<String, usize>) {
        match pat {
            BindingPattern::BindingIdentifier(id) => {
                *counts.entry(id.name.to_string()).or_default() += 1;
            }
            BindingPattern::ObjectPattern(obj) => {
                for prop in &obj.properties {
                    count_binding_names(&prop.value, counts);
                }
                if let Some(rest) = &obj.rest {
                    count_binding_names(&rest.argument, counts);
                }
            }
            BindingPattern::ArrayPattern(arr) => {
                for elem in &arr.elements {
                    if let Some(bp) = elem.as_binding_pattern() {
                        count_binding_names(bp, counts);
                    }
                }
                if let Some(rest) = &arr.rest {
                    count_binding_names(&rest.argument, counts);
                }
            }
            BindingPattern::AssignmentPattern(assign) => count_binding_names(&assign.left, counts),
        }
    }
    let mut top_decl_counts: FxHashMap<String, usize> = FxHashMap::default();
    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    *top_decl_counts.entry(id.name.to_string()).or_default() += 1;
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    count_binding_names(&d.id, &mut top_decl_counts);
                }
            }
            _ => {}
        }
    }

    // Collect exported names and immutable top-level function bindings that don't use `this`.
    let mut exported: FxHashSet<String> = FxHashSet::default();
    let mut safe_top_fns: FxHashSet<String> = FxHashSet::default();

    for stmt in &program.body {
        match stmt {
            Statement::ExportNamedDeclaration(ed) => {
                for spec in &ed.specifiers {
                    if let oxc_ast::ast::ModuleExportName::IdentifierName(id) = &spec.local {
                        exported.insert(id.name.to_string());
                    }
                }
            }
            Statement::ExportDefaultDeclaration(ed) => {
                if let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) = &ed.declaration {
                    exported.insert(id.name.to_string());
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id
                    && top_decl_counts.get(id.name.as_str()).copied().unwrap_or(0) == 1
                    && f.body.is_some()
                    && !fn_uses_this_or_super(f)
                {
                    safe_top_fns.insert(id.name.to_string());
                }
            }
            Statement::VariableDeclaration(vd)
                if matches!(
                    vd.kind,
                    VariableDeclarationKind::Const | VariableDeclarationKind::Var
                ) =>
            {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && top_decl_counts.get(id.name.as_str()).copied().unwrap_or(0) == 1
                        && let Some(init) = &d.init
                        && matches!(unwrap_parens(init), Expression::ArrowFunctionExpression(_))
                    {
                        // Arrow functions have lexical `this` (never bound by receiver `table.m()`).
                        safe_top_fns.insert(id.name.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    // Collect non-exported `const`/`var table = { m1: fn1, ... }` candidates (preserve key order!).
    // Bundlers like esbuild lower top-level `const` bindings to `var`; `DevirtAnalyzer` verifies
    // that no binding or table is ever reassigned or escaped across the module.
    let mut tables: FxHashMap<String, Vec<(String, String)>> = FxHashMap::default();
    let mut table_maps: FxHashMap<String, FxHashMap<String, String>> = FxHashMap::default();
    for stmt in &program.body {
        if let Statement::VariableDeclaration(vd) = stmt
            && matches!(
                vd.kind,
                VariableDeclarationKind::Const | VariableDeclarationKind::Var
            )
            && vd.declarations.len() == 1
        {
            let d = &vd.declarations[0];
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            let tname = id.name.as_str();
            if exported.contains(tname)
                || tables.contains_key(tname)
                || top_decl_counts.get(tname).copied().unwrap_or(0) != 1
            {
                continue;
            }
            let Some(init) = &d.init else { continue };
            if let Some(obj) = unwrap_const_obj_literal(init)
                && let Some(entries) = extract_static_method_entries(obj, &safe_top_fns)
            {
                let map: FxHashMap<String, String> = entries.iter().cloned().collect();
                tables.insert(tname.to_string(), entries);
                table_maps.insert(tname.to_string(), map);
            }
        }
    }

    if tables.is_empty() {
        return DevirtOutput {
            edits: Vec::new(),
            devirtualized_calls: 0,
        };
    }

    // Verify every table is closed (no mutation, no escape outside `table.m(...)` or `table[k](...)`).
    let mut analyzer = DevirtAnalyzer {
        source,
        table_maps: &table_maps,
        shadowed: ScopeStack::new(),
        escaped_tables: FxHashSet::default(),
        reassigned_fns: FxHashSet::default(),
        safe_top_fns: &safe_top_fns,
        static_calls: Vec::new(),
        dynamic_calls: Vec::new(),
    };
    for stmt in &program.body {
        if let Statement::VariableDeclaration(vd) = stmt
            && matches!(
                vd.kind,
                VariableDeclarationKind::Const | VariableDeclarationKind::Var
            )
            && vd.declarations.len() == 1
            && let BindingPattern::BindingIdentifier(id) = &vd.declarations[0].id
            && tables.contains_key(id.name.as_str())
        {
            continue;
        }
        analyzer.visit_statement(stmt);
    }

    let mut edits = Vec::new();
    let mut occupied = Vec::new();
    let mut devirtualized_calls = 0usize;

    for (tname, callee_span, target_fn) in analyzer.static_calls {
        if analyzer.escaped_tables.contains(&tname) || analyzer.reassigned_fns.contains(&target_fn) {
            continue;
        }
        if overlaps_any_span(&occupied, callee_span) {
            continue;
        }
        occupied.push(callee_span);
        edits.push(TextEdit {
            start: callee_span.start,
            end: callee_span.end,
            replacement: target_fn,
        });
        devirtualized_calls += 1;
    }

    // Elixir `Protocol.Consolidate`: consolidate dynamic `M[key](a0, a1...)` on closed
    // static handler maps (2..=24 entries) into a hoisted monomorphic `switch(key)` dispatcher
    // ONLY on engines with native O(1) string switches (`StringDispatchMode::Native`, i.e., JSC).
    let allow_dynamic_switch = matches!(target.string_dispatch_mode, StringDispatchMode::Native);
    let prefix = pick_safe_prefix(source, "__ak_pd");
    let mut helper_map: FxHashMap<(String, usize), (String, String)> = FxHashMap::default();
    let mut helper_order: Vec<(String, usize)> = Vec::new();

    for dcall in analyzer.dynamic_calls {
        if !allow_dynamic_switch {
            break;
        }
        if analyzer.escaped_tables.contains(&dcall.tname) {
            continue;
        }
        let Some(entries) = tables.get(&dcall.tname) else {
            continue;
        };
        if !(2..=24).contains(&entries.len()) {
            continue;
        }
        if entries
            .iter()
            .any(|(_, f)| analyzer.reassigned_fns.contains(f))
        {
            continue;
        }
        if overlaps_any_span(&occupied, dcall.call_span) {
            continue;
        }
        let hkey = (dcall.tname.clone(), dcall.arg_srcs.len());
        let hname = if let Some((existing, _)) = helper_map.get(&hkey) {
            existing.clone()
        } else {
            let hn = format!("{prefix}{}", helper_order.len());
            let params: Vec<String> = (0..dcall.arg_srcs.len())
                .map(|i| format!("__a{i}"))
                .collect();
            let param_list = params.join(",");
            let sig = if param_list.is_empty() {
                "__k".to_string()
            } else {
                format!("__k,{param_list}")
            };
            let mut body = String::from("switch(__k){");
            for (k, fn_name) in entries {
                body.push_str(&format!(
                    "case {}:return {fn_name}({param_list});",
                    emit_js_string(k)
                ));
            }
            body.push_str(&format!(
                "default:return {}[__k]({param_list});}}",
                dcall.tname
            ));
            let hcode = format!("function {hn}({sig}){{{body}}}");
            helper_order.push(hkey.clone());
            helper_map.insert(hkey, (hn.clone(), hcode));
            hn
        };

        let call_args = if dcall.arg_srcs.is_empty() {
            dcall.key_src
        } else {
            format!("{},{}", dcall.key_src, dcall.arg_srcs.join(","))
        };
        occupied.push(dcall.call_span);
        edits.push(TextEdit {
            start: dcall.call_span.start,
            end: dcall.call_span.end,
            replacement: format!("{hname}({call_args})"),
        });
        devirtualized_calls += 1;
    }

    if !helper_order.is_empty() {
        let insert_pos = compute_hoist_insert_pos(program);
        let mut decls = String::new();
        for k in &helper_order {
            if let Some((_, code)) = helper_map.get(k) {
                decls.push_str(code);
                decls.push('\n');
            }
        }
        edits.push(TextEdit::insert(insert_pos, decls));
    }

    DevirtOutput {
        edits,
        devirtualized_calls,
    }
}

fn unwrap_const_obj_literal<'a>(expr: &'a Expression<'a>) -> Option<&'a ObjectExpression<'a>> {
    match unwrap_parens(expr) {
        Expression::ObjectExpression(obj) => Some(obj),
        Expression::CallExpression(call) if !call.optional && call.arguments.len() == 1 => {
            if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && !me.optional
                && let Expression::Identifier(o) = unwrap_parens(&me.object)
                && o.name.as_str() == "Object"
                && me.property.name.as_str() == "freeze"
                && let Some(arg) = call.arguments[0].as_expression()
                && let Expression::ObjectExpression(obj) = unwrap_parens(arg)
            {
                Some(obj)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_static_method_entries(
    obj: &ObjectExpression<'_>,
    safe_top_fns: &FxHashSet<String>,
) -> Option<Vec<(String, String)>> {
    if obj.properties.is_empty() {
        return None;
    }
    let mut entries = Vec::new();
    let mut seen = FxHashSet::default();
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.to_string(),
            PropertyKey::StaticStringLiteral(s) => s.value.as_str()?.to_string(),
            _ => return None,
        };
        if key == "__proto__" || !seen.insert(key.clone()) {
            return None;
        }
        let Expression::Identifier(target_id) = unwrap_parens(&p.value) else {
            return None;
        };
        let tname = target_id.name.as_str();
        if !safe_top_fns.contains(tname) {
            return None;
        }
        entries.push((key, tname.to_string()));
    }
    Some(entries)
}

fn fn_uses_this_or_super(func: &Function<'_>) -> bool {
    #[derive(Default)]
    struct ThisFinder(bool);
    impl<'a> Visit<'a> for ThisFinder {
        fn visit_function(&mut self, _: &Function<'a>, _: oxc_syntax::scope::ScopeFlags) {}
        fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
            self.0 = true;
        }
        fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
            self.0 = true;
        }
    }
    let mut f = ThisFinder::default();
    // Audit #17 P0.3 (`dv`): inspect BOTH parameter default initializers (`x = this`) AND body!
    f.visit_formal_parameters(&func.params);
    if let Some(body) = &func.body {
        f.visit_function_body(body);
    }
    f.0
}

struct DynamicDispatchCall {
    tname: String,
    call_span: ByteSpan,
    key_src: String,
    arg_srcs: Vec<String>,
}

struct DevirtAnalyzer<'s, 't, 'a> {
    source: &'s str,
    table_maps: &'t FxHashMap<String, FxHashMap<String, String>>,
    safe_top_fns: &'t FxHashSet<String>,
    shadowed: ScopeStack<'a>,
    escaped_tables: FxHashSet<String>,
    reassigned_fns: FxHashSet<String>,
    static_calls: Vec<(String, ByteSpan, String)>,
    dynamic_calls: Vec<DynamicDispatchCall>,
}

impl<'a> Visit<'a> for DevirtAnalyzer<'_, '_, 'a> {
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.shadowed.mark();
        for s in &block.body {
            if let Statement::VariableDeclaration(vd) = s {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.shadowed);
                }
            }
        }
        walk::walk_block_statement(self, block);
        self.shadowed.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.shadowed.mark();
        if let Some(id) = &func.id {
            self.shadowed.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        // Audit #17 P0.3 (`dv3`): push function-body local declarations so shadowed target/table
        // bindings inside `func.body` are never devirtualized to outer top-level functions!
        if let Some(body) = &func.body {
            push_body_decl_names(&body.statements, &mut self.shadowed);
        }
        walk::walk_function(self, func, flags);
        self.shadowed.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        let mark = self.shadowed.mark();
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &func.body {
            push_body_decl_names(&body.statements, &mut self.shadowed);
        }
        walk::walk_arrow_function_expression(self, func);
        self.shadowed.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.shadowed.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        walk::walk_catch_clause(self, clause);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.shadowed.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.shadowed.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.shadowed.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target {
            let n = id.name.as_str();
            if !self.shadowed.is_shadowed(n) {
                if self.table_maps.contains_key(n) {
                    self.escaped_tables.insert(n.to_string());
                }
                if self.safe_top_fns.contains(n) {
                    self.reassigned_fns.insert(n.to_string());
                }
            }
        }
        walk::walk_assignment_target(self, target);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional {
            match unwrap_parens(&call.callee) {
                Expression::StaticMemberExpression(me)
                    if !me.optional
                        && let Expression::Identifier(obj) = unwrap_parens(&me.object) =>
                {
                    let tname = obj.name.as_str();
                    if !self.shadowed.is_shadowed(tname)
                        && let Some(methods) = self.table_maps.get(tname)
                    {
                        let prop = me.property.name.as_str();
                        if let Some(target_fn) = methods.get(prop)
                            && !self.shadowed.is_shadowed(target_fn)
                        {
                            self.static_calls.push((
                                tname.to_string(),
                                ByteSpan {
                                    start: call.callee.span().start as usize,
                                    end: call.callee.span().end as usize,
                                },
                                target_fn.clone(),
                            ));
                            for arg in &call.arguments {
                                self.visit_argument(arg);
                            }
                            return;
                        }
                        self.escaped_tables.insert(tname.to_string());
                    }
                }
                Expression::ComputedMemberExpression(me)
                    if !me.optional
                        && call.arguments.len() <= 6
                        && let Expression::Identifier(obj) = unwrap_parens(&me.object) =>
                {
                    let tname = obj.name.as_str();
                    if !self.shadowed.is_shadowed(tname)
                        && let Some(methods) = self.table_maps.get(tname)
                    {
                        let all_non_spread = call.arguments.iter().all(|a| a.as_expression().is_some());
                        let no_target_shadowed = methods
                            .values()
                            .all(|f| !self.shadowed.is_shadowed(f.as_str()));
                        if all_non_spread && no_target_shadowed {
                            let ksp = me.expression.span();
                            let key_src =
                                self.source[ksp.start as usize..ksp.end as usize].to_string();
                            let arg_srcs: Vec<String> = call
                                .arguments
                                .iter()
                                .map(|a| {
                                    let sp = a.as_expression().expect("checked").span();
                                    self.source[sp.start as usize..sp.end as usize].to_string()
                                })
                                .collect();
                            self.dynamic_calls.push(DynamicDispatchCall {
                                tname: tname.to_string(),
                                call_span: ByteSpan {
                                    start: call.span.start as usize,
                                    end: call.span.end as usize,
                                },
                                key_src,
                                arg_srcs,
                            });
                            // Visit key and arguments (not `me.object`) so nested escapes are still caught!
                            self.visit_expression(&me.expression);
                            for arg in &call.arguments {
                                self.visit_argument(arg);
                            }
                            return;
                        }
                        self.escaped_tables.insert(tname.to_string());
                    }
                }
                _ => {}
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let n = id.name.as_str();
        if self.table_maps.contains_key(n) && !self.shadowed.is_shadowed(n) {
            self.escaped_tables.insert(n.to_string());
        }
    }
}

fn push_body_decl_names<'a>(stmts: &[Statement<'a>], scope: &mut ScopeStack<'a>) {
    for s in stmts {
        match s {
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

#[derive(Default)]
struct DevirtDynCheck {
    has_dynamic_scope: bool,
}

impl<'a> Visit<'a> for DevirtDynCheck {
    fn visit_with_statement(&mut self, _: &oxc_ast::ast::WithStatement<'a>) {
        self.has_dynamic_scope = true;
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&call.callee)
            && id.name.as_str() == "eval"
        {
            self.has_dynamic_scope = true;
            return;
        }
        walk::walk_call_expression(self, call);
    }
}
