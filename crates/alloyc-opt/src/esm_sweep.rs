use alloyc_adapter::module_export_name_str;
use alloyc_mir::{push_binding_names_filtered, ScopeStack, TextEdit};
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, ImportDeclarationSpecifier, Program,
    Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::FxHashSet;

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

struct TrackedRefVisitor<'a, 'b> {
    tracked: &'b FxHashSet<&'a str>,
    used: FxHashSet<&'a str>,
    scope: ScopeStack<'a>,
}

impl<'a> TrackedRefVisitor<'a, '_> {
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
            let pred = |n: &str| tracked.contains(n);
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(rest) = &params.rest {
            self.visit_binding_pattern_refs(&rest.rest.argument);
            let pred = |n: &str| tracked.contains(n);
            push_binding_names_filtered(&rest.rest.argument, &mut self.scope, &pred);
        }
    }
}

impl<'a> Visit<'a> for TrackedRefVisitor<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        _flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            let tracked = self.tracked;
            self.scope
                .push_if(id.name.as_str(), |n| tracked.contains(n));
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
        let pred = |n: &str| tracked.contains(n);
        push_block_decls_filtered(&body.statements, &mut self.scope, &pred);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let tracked = self.tracked;
        let pred = |n: &str| tracked.contains(n);
        push_block_decls_filtered(&block.body, &mut self.scope, &pred);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            self.visit_binding_pattern_refs(&param.pattern);
            let tracked = self.tracked;
            let pred = |n: &str| tracked.contains(n);
            push_binding_names_filtered(&param.pattern, &mut self.scope, &pred);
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
                let pred = |n: &str| tracked.contains(n);
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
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
                let pred = |n: &str| tracked.contains(n);
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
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
                let pred = |n: &str| tracked.contains(n);
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        } else {
            self.visit_for_statement_left(&stmt.left);
        }
        self.visit_statement(&stmt.body);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.tracked.contains(name) && !self.scope.is_shadowed(name) {
            self.used.insert(name);
        }
    }
}

/// Collect which top-level `tracked` identifiers are still referenced anywhere in `program`
/// (outside `ImportDeclaration` statements), respecting lexical shadowing and `export { x }`.
pub fn collect_live_top_level_refs<'a>(
    program: &'a Program<'a>,
    tracked: &FxHashSet<&'a str>,
) -> FxHashSet<&'a str> {
    if tracked.is_empty() {
        return FxHashSet::default();
    }
    let mut visitor = TrackedRefVisitor {
        tracked,
        used: FxHashSet::default(),
        scope: ScopeStack::new(),
    };
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(_) => {}
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    if let Some(local) = module_export_name_str(&spec.local)
                        && let Some(&key) = tracked.get(local)
                    {
                        visitor.used.insert(key);
                    }
                }
            }
            _ => visitor.visit_statement(stmt),
        }
    }
    visitor.used
}

/// Remove unused ESM import specifiers whose local names are in `removable_locals` (and drop
/// side-effect-only imports whose specifier is in `empty_import_targets`).
///
/// When all specifiers of an `import` are removed and the target module is not in
/// `empty_import_targets`, the statement is rewritten to a bare side-effect import
/// (`import "./mod.js";`) so module evaluation order and top-level side effects are preserved.
pub fn compute_dead_import_edits(
    program: &Program<'_>,
    source: &str,
    removable_locals: &FxHashSet<String>,
    empty_import_targets: &FxHashSet<String>,
) -> Vec<TextEdit> {
    if removable_locals.is_empty() && empty_import_targets.is_empty() {
        return Vec::new();
    }

    // Only track removable locals that actually appear in this chunk's ImportDeclarations.
    let mut candidate_locals: FxHashSet<&str> = FxHashSet::default();
    for stmt in &program.body {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        if let Some(specs) = &imp.specifiers {
            for spec in specs {
                let local = match spec {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => s.local.name.as_str(),
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => s.local.name.as_str(),
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                        s.local.name.as_str()
                    }
                };
                if removable_locals.contains(local) {
                    candidate_locals.insert(local);
                }
            }
        }
    }

    let live_refs = collect_live_top_level_refs(program, &candidate_locals);
    let mut edits = Vec::new();

    for stmt in &program.body {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        if imp.with_clause.is_some() {
            continue;
        }
        let sp = imp.span;
        let spec_raw = &source[imp.source.span.start as usize..imp.source.span.end as usize];
        let is_empty_target = imp
            .source
            .value
            .as_str()
            .is_some_and(|s| empty_import_targets.contains(s));

        let Some(specs) = &imp.specifiers else {
            if is_empty_target {
                edits.push(TextEdit::delete(sp.start as usize, sp.end as usize));
            }
            continue;
        };
        if specs.is_empty() {
            if is_empty_target {
                edits.push(TextEdit::delete(sp.start as usize, sp.end as usize));
            }
            continue;
        }

        let mut kept_default: Option<&str> = None;
        let mut kept_namespace: Option<&str> = None;
        let mut kept_named: Vec<&str> = Vec::new();
        let mut dropped_any = false;

        for spec in specs {
            match spec {
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    let local = s.local.name.as_str();
                    if candidate_locals.contains(local) && !live_refs.contains(local) {
                        dropped_any = true;
                    } else {
                        kept_default = Some(local);
                    }
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                    let local = s.local.name.as_str();
                    if candidate_locals.contains(local) && !live_refs.contains(local) {
                        dropped_any = true;
                    } else {
                        kept_namespace = Some(local);
                    }
                }
                ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    let local = s.local.name.as_str();
                    if candidate_locals.contains(local) && !live_refs.contains(local) {
                        dropped_any = true;
                    } else {
                        let ss = s.span;
                        kept_named.push(&source[ss.start as usize..ss.end as usize]);
                    }
                }
            }
        }

        if !dropped_any {
            continue;
        }

        let replacement = format_import_statement(
            kept_default,
            kept_namespace,
            &kept_named,
            spec_raw,
            is_empty_target,
        );
        edits.push(TextEdit::new(sp.start as usize, sp.end as usize, replacement));
    }

    edits
}

fn format_import_statement(
    default_ident: Option<&str>,
    ns_ident: Option<&str>,
    named_specs: &[&str],
    spec_raw: &str,
    is_empty_target: bool,
) -> String {
    match (default_ident, ns_ident, named_specs.is_empty()) {
        (None, None, true) => {
            if is_empty_target {
                String::new()
            } else {
                format!("import {spec_raw};")
            }
        }
        (Some(def), None, true) => format!("import {def} from {spec_raw};"),
        (None, Some(ns), true) => format!("import * as {ns} from {spec_raw};"),
        (None, None, false) => format!("import{{{}}}from{spec_raw};", named_specs.join(",")),
        (Some(def), Some(ns), true) => format!("import {def}, * as {ns} from {spec_raw};"),
        (Some(def), None, false) => {
            format!("import {def},{{{}}}from{spec_raw};", named_specs.join(","))
        }
        _ => format!("import {spec_raw};"),
    }
}

fn collect_pattern_names(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str().to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_pattern_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    collect_pattern_names(bp, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => collect_pattern_names(&assign.left, out),
    }
}

fn collect_decl_names(decl: &Declaration<'_>, out: &mut Vec<String>) {
    match decl {
        Declaration::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_pattern_names(&d.id, out);
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.push(id.name.as_str().to_string());
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.push(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
}

/// Remove or unwrap ESM exports whose exported names are in `dead_exports`.
///
/// For `export function foo() {}` or `export const x = ...`, strips the `export` keyword so
/// downstream dead-library erasure can remove the declaration if it has no remaining internal uses.
/// For `export { a, b } from "./dep.js"`, drops dead specifiers (rewriting to `import "./dep.js";`
/// when all specifiers are dropped and `./dep.js` is not in `empty_import_targets`).
pub fn compute_dead_export_edits(
    program: &Program<'_>,
    source: &str,
    dead_exports: &FxHashSet<String>,
    empty_import_targets: &FxHashSet<String>,
) -> Vec<TextEdit> {
    if dead_exports.is_empty() {
        return Vec::new();
    }
    let mut edits = Vec::new();

    for stmt in &program.body {
        match stmt {
            Statement::ExportNamedDeclaration(exp) => {
                let mut kept = Vec::new();
                let mut dropped_any = false;
                for spec in &exp.specifiers {
                    let is_dead = module_export_name_str(&spec.exported)
                        .is_some_and(|n| dead_exports.contains(n));
                    if is_dead {
                        dropped_any = true;
                    } else {
                        let ss = spec.span;
                        kept.push(&source[ss.start as usize..ss.end as usize]);
                    }
                }
                if dropped_any {
                    let sp = exp.span;
                    if kept.is_empty() {
                        edits.push(TextEdit::delete(sp.start as usize, sp.end as usize));
                    } else {
                        edits.push(TextEdit::new(
                            sp.start as usize,
                            sp.end as usize,
                            format!("export{{{}}};", kept.join(",")),
                        ));
                    }
                }
            }
            Statement::ExportFromDeclaration(exp) => {
                if exp.with_clause.is_some() {
                    continue;
                }
                let mut kept = Vec::new();
                let mut dropped_any = false;
                for spec in &exp.specifiers {
                    let is_dead = module_export_name_str(&spec.exported)
                        .is_some_and(|n| dead_exports.contains(n));
                    if is_dead {
                        dropped_any = true;
                    } else {
                        let ss = spec.span;
                        kept.push(&source[ss.start as usize..ss.end as usize]);
                    }
                }
                if dropped_any {
                    let sp = exp.span;
                    let spec_raw =
                        &source[exp.source.span.start as usize..exp.source.span.end as usize];
                    let is_empty_target = exp
                        .source
                        .value
                        .as_str()
                        .is_some_and(|s| empty_import_targets.contains(s));
                    if kept.is_empty() {
                        if is_empty_target {
                            edits.push(TextEdit::delete(sp.start as usize, sp.end as usize));
                        } else {
                            edits.push(TextEdit::new(
                                sp.start as usize,
                                sp.end as usize,
                                format!("import {spec_raw};"),
                            ));
                        }
                    } else {
                        edits.push(TextEdit::new(
                            sp.start as usize,
                            sp.end as usize,
                            format!("export{{{}}}from{spec_raw};", kept.join(",")),
                        ));
                    }
                }
            }
            Statement::ExportDeclaration(exp) => {
                let mut names = Vec::new();
                collect_decl_names(&exp.declaration, &mut names);
                let any_dead = names.iter().any(|n| dead_exports.contains(n));
                if !any_dead {
                    continue;
                }
                let live: Vec<&str> = names
                    .iter()
                    .filter(|n| !dead_exports.contains(n.as_str()))
                    .map(String::as_str)
                    .collect();
                let decl_sp = exp.declaration.span();
                let decl_src = &source[decl_sp.start as usize..decl_sp.end as usize];
                let sp = exp.span;
                let replacement = if live.is_empty() {
                    decl_src.to_string()
                } else {
                    format!("{decl_src};export{{{}}};", live.join(","))
                };
                edits.push(TextEdit::new(sp.start as usize, sp.end as usize, replacement));
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if !dead_exports.contains("default") {
                    continue;
                }
                let sp = exp.span;
                match &exp.declaration {
                    ExportDefaultDeclarationKind::Identifier(_) => {
                        edits.push(TextEdit::delete(sp.start as usize, sp.end as usize));
                    }
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) if f.id.is_some() => {
                        let fsp = f.span;
                        edits.push(TextEdit::new(
                            sp.start as usize,
                            sp.end as usize,
                            source[fsp.start as usize..fsp.end as usize].to_string(),
                        ));
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(c) if c.id.is_some() => {
                        let csp = c.span;
                        edits.push(TextEdit::new(
                            sp.start as usize,
                            sp.end as usize,
                            source[csp.start as usize..csp.end as usize].to_string(),
                        ));
                    }
                    _ => {}
                }
            }
            Statement::ExportAllDeclaration(exp) => {
                if let Some(exported) = &exp.exported
                    && module_export_name_str(exported).is_some_and(|n| dead_exports.contains(n))
                {
                    let sp = exp.span;
                    let spec_raw =
                        &source[exp.source.span.start as usize..exp.source.span.end as usize];
                    let is_empty_target = exp
                        .source
                        .value
                        .as_str()
                        .is_some_and(|s| empty_import_targets.contains(s));
                    if is_empty_target {
                        edits.push(TextEdit::delete(sp.start as usize, sp.end as usize));
                    } else {
                        edits.push(TextEdit::new(
                            sp.start as usize,
                            sp.end as usize,
                            format!("import {spec_raw};"),
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    edits
}

/// Returns `true` when `program` has no remaining statements (safe to drop bare side-effect imports).
pub fn is_chunk_empty(program: &Program<'_>) -> bool {
    program.body.is_empty()
}
