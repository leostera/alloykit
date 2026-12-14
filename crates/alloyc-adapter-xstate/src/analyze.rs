//! Oxc AST detector and analyzer for post-bundle XState v5 statecharts.
//!
//! Combines SourceMap V3 provenance with structural AST fingerprinting (works with
//! zero source maps even on minified CJS and ESM bundles) to extract static
//! `setup({...}).createMachine(...)`, `createMachine(config, impls?)`, and
//! lexically-resolved `createActor(machine, { input? })` sites into pure `MachineIr`.

use crate::ir::{
    ActionIr, AssignEntryIr, AssignValueIr, CompiledFnExpr, ContextInitIr, EventTransitionGroupIr,
    GuardIr, MachineIr, OutputSpecIr, ParamsMode, RawTransitionIr, StateNodeIr, StateNodeKind,
    XStateUnsupportedError,
};
use alloyc_adapter::AdapterContext;
use alloyc_mir::{push_binding_names, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrayAssignmentTargetElement, ArrowFunctionBody, AssignmentTarget, AssignmentTargetProperty,
    BindingPattern, BlockStatement, CallExpression, CatchClause, Declaration, Expression,
    ForInStatement, ForOfStatement, ForStatement, ForStatementInit, ForStatementLeft, Function,
    FunctionBody, ImportDeclarationSpecifier, ObjectExpression, ObjectPropertyKind, Program,
    PropertyKey, SimpleAssignmentTarget, Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::ScopeFlags;
use rustc_hash::{FxHashMap, FxHashSet};

const UNSUPPORTED_XSTATE_HELPERS: &[&str] = &[
    "fromPromise",
    "fromCallback",
    "fromObservable",
    "fromTransition",
    "spawnChild",
    "stopChild",
    "sendTo",
    "sendParent",
    "forwardTo",
    "raise",
    "enqueueActions",
    "cancel",
    "emit",
    "log",
    "pure",
    "choose",
];

const UNSUPPORTED_STATE_PROPS: &[&str] = &["invoke", "after", "history", "onError"];

const UNSUPPORTED_DESTRUCTURED_ACTOR_KEYS: &[&str] = &["self", "system", "spawn", "enqueue"];

const UNSUPPORTED_MACHINE_METHODS: &[&str] = &[
    "provide",
    "transition",
    "getInitialSnapshot",
    "resolveState",
    "microstep",
    "withConfig",
    "withContext",
];

/// Detected XState v5 bindings in a bundled or source module.
#[derive(Debug, Default, Clone)]
pub struct DetectedXStateBindings {
    /// CJS / ESM namespace identifiers (e.g. `import_xstate_cjs`, minified `p`, `XS`).
    pub namespaces: FxHashSet<String>,
    /// Canonical XState export name (e.g. `"setup"`, `"createMachine"`, `"assign"`) -> local bundled identifiers.
    pub by_original: FxHashMap<String, FxHashSet<String>>,
    /// Statement spans known to belong to bundled `xstate` library internals (skipped during user analysis).
    pub lib_stmt_spans: FxHashSet<(u32, u32)>,
}

impl DetectedXStateBindings {
    pub fn is_empty(&self) -> bool {
        self.namespaces.is_empty() && self.by_original.is_empty()
    }

    fn add_original(&mut self, orig: &str, local: String) {
        self.by_original
            .entry(orig.to_string())
            .or_default()
            .insert(local);
    }
}

#[derive(Debug, Clone)]
pub struct AnalyzedMachine {
    pub id: usize,
    pub call_span: Span,
    pub var_name: Option<String>,
    pub decl_span: Option<Span>,
    pub setup_var_name: Option<String>,
    pub ir: MachineIr,
}

#[derive(Debug, Clone)]
pub struct AnalyzedActorCall {
    pub call_span: Span,
    pub callee_span: Span,
    pub machine_id: usize,
}

#[derive(Debug, Clone)]
pub struct RejectedSite {
    pub site: String,
    pub reason: String,
    pub span: Option<(usize, usize)>,
}

#[derive(Debug)]
pub struct AnalyzedXStateModule {
    pub machines: Vec<AnalyzedMachine>,
    pub actor_calls: Vec<AnalyzedActorCall>,
    pub rejected: Vec<RejectedSite>,
    /// Initializer spans of dead non-exported `setup(...)` bindings that can safely become `void 0`.
    pub dead_setup_init_spans: Vec<Span>,
}

fn unwrap_expr<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(a) => expr = &a.expression,
            Expression::TSSatisfiesExpression(s) => expr = &s.expression,
            Expression::TSNonNullExpression(n) => expr = &n.expression,
            Expression::TSTypeAssertion(t) => expr = &t.expression,
            _ => return expr,
        }
    }
}

fn span_slice(source: &str, span: Span) -> &str {
    &source[span.start as usize..span.end as usize]
}

fn get_prop_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => {
            s.value.as_str().map(str::to_string)
        }
        PropertyKey::StaticNumericLiteral(n) | PropertyKey::NumericLiteral(n) => {
            Some(n.value.to_string())
        }
        PropertyKey::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(str::to_string),
        _ => None,
    }
}

fn get_static_string(expr: &Expression<'_>) -> Option<String> {
    match unwrap_expr(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(str::to_string),
        _ => None,
    }
}

fn get_static_bool(expr: &Expression<'_>) -> Option<bool> {
    match unwrap_expr(expr) {
        Expression::BooleanLiteral(b) => Some(b.value),
        // Minified esbuild/oxc booleans: `!0` -> true, `!1` -> false
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            if let Expression::NumericLiteral(n) = unwrap_expr(&u.argument) {
                if n.value == 0.0 {
                    return Some(true);
                }
                if n.value == 1.0 {
                    return Some(false);
                }
            }
            None
        }
        _ => None,
    }
}

fn is_undefined_expr(expr: &Expression<'_>) -> bool {
    match unwrap_expr(expr) {
        Expression::Identifier(id) => id.name.as_str() == "undefined",
        Expression::UnaryExpression(u) => u.operator == UnaryOperator::Void,
        _ => false,
    }
}

/// True iff `expr` is guaranteed at compile time to evaluate to a non-function JS value.
fn is_definitely_non_callable(expr: &Expression<'_>) -> bool {
    let u = unwrap_expr(expr);
    match u {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::TemplateLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::ObjectExpression(_)
        | Expression::ArrayExpression(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::UnaryExpression(_) => true,
        Expression::Identifier(id) => id.name.as_str() == "undefined",
        Expression::BinaryExpression(_) => true,
        _ => false,
    }
}

fn is_xstate_call(
    callee: &Expression<'_>,
    original_name: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'_>,
) -> bool {
    let mut u = unwrap_expr(callee);
    // Defense-in-depth: also recognize un-normalized `(0, ns.fn)` CJS indirect calls.
    if let Expression::SequenceExpression(seq) = u
        && let Some(last) = seq.expressions.last() {
            u = unwrap_expr(last);
        }
    match u {
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if scope.is_shadowed(name) {
                return false;
            }
            bindings
                .by_original
                .get(original_name)
                .is_some_and(|set| set.contains(name))
        }
        Expression::StaticMemberExpression(me) if !me.optional => {
            if let Expression::Identifier(ns) = unwrap_expr(&me.object) {
                let ns_name = ns.name.as_str();
                if scope.is_shadowed(ns_name) {
                    return false;
                }
                bindings.namespaces.contains(ns_name) && me.property.name.as_str() == original_name
            } else {
                false
            }
        }
        _ => false,
    }
}



fn push_stmt_decls<'a>(stmts: &[Statement<'a>], scope: &mut ScopeStack<'a>) {
    for stmt in stmts {
        match stmt {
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

fn strip_esbuild_suffix(name: &str) -> &str {
    name.trim_end_matches(|c: char| c.is_ascii_digit())
}

fn is_known_xstate_symbol(sym: &str) -> bool {
    matches!(
        sym,
        "setup"
            | "createMachine"
            | "createActor"
            | "assign"
            | "and"
            | "or"
            | "not"
            | "stateIn"
    ) || UNSUPPORTED_XSTATE_HELPERS.contains(&sym)
}

/// Detect bundled or imported XState v5 bindings via SourceMap V3 provenance and
/// structural AST fingerprinting (works even on source-map-free minified bundles).
pub fn detect_xstate_bindings(ctx: &AdapterContext<'_>) -> DetectedXStateBindings {
    let mut bindings = DetectedXStateBindings::default();
    let src = ctx.source;

    let has_cross_chunk_xstate = ctx.provenance.is_some_and(|p| p.imports_package("xstate"));
    if !has_cross_chunk_xstate
        && !src.contains("xstate")
        && !src.contains("createMachine")
        && !src.contains("__xstatenode")
    {
        return bindings;
    }

    // 0. Cross-chunk ESM imports resolved in Pass 2
    if let Some(prov) = ctx.provenance {
        for (local, origin) in &prov.cross_chunk_imports().symbols {
            if origin.package != "xstate" {
                continue;
            }
            if origin.is_namespace {
                bindings.namespaces.insert(local.clone());
            } else if let Some(orig) = origin.original_name.as_deref() {
                bindings.add_original(orig, local.clone());
            }
        }
        for (ns_name, ns) in &prov.cross_chunk_imports().namespaces {
            if ns.sole_package.as_deref() == Some("xstate") {
                bindings.namespaces.insert(ns_name.clone());
            }
        }
    }

    // 1. Direct ESM imports (`import { ... } from "xstate"` or `import * as XS from "xstate"`)
    for stmt in &ctx.program.body {
        if let Statement::ImportDeclaration(imp) = stmt
            && imp.source.value.as_str() == Some("xstate")
                && let Some(specs) = &imp.specifiers {
                    for spec in specs {
                        match spec {
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                                bindings.namespaces.insert(ns.local.name.as_str().to_string());
                            }
                            ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                let imported = match &named.imported {
                                    oxc_ast::ast::ModuleExportName::IdentifierName(id) => {
                                        Some(id.name.as_str())
                                    }
                                    oxc_ast::ast::ModuleExportName::IdentifierReference(id) => {
                                        Some(id.name.as_str())
                                    }
                                    oxc_ast::ast::ModuleExportName::StringLiteral(s) => {
                                        s.value.as_str()
                                    }
                                };
                                if let Some(orig) = imported {
                                    bindings.add_original(orig, named.local.name.as_str().to_string());
                                }
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {}
                        }
                    }
                }
    }

    // 2. Collect top-level declarations for provenance & structural fingerprinting
    let mut top_decls: FxHashMap<String, (Span, Span)> = FxHashMap::default();
    let mut state_machine_classes: FxHashSet<String> = FxHashSet::default();
    let mut actor_classes: FxHashSet<String> = FxHashSet::default();

    for stmt in &ctx.program.body {
        let stmt_span = stmt.span();
        let stmt_text = span_slice(src, stmt_span);

        let prov_is_xstate = ctx
            .provenance
            .is_some_and(|p| p.pkg_at(stmt_span.start as usize) == "xstate");

        // Mark bundled xstate CJS wrappers and internal declarations so user machine analysis skips them
        let looks_like_xstate_lib = prov_is_xstate
            || stmt_text.contains("__commonJS(") && stmt_text.contains("xstate")
            || stmt_text.contains("\"xstate.init\"") && stmt_text.contains("StateMachine")
            || stmt_text.contains("__xstatenode")
            || stmt_text.contains("xstate$$type")
            || stmt_text.contains("findLeastCommonAncestor")
            || stmt_text.contains("createStateConfig") && stmt_text.contains("createMachine")
            || stmt_text.contains("\"xstate.assign\"")
            || stmt_text.contains("\"xstate.raise\"")
            || stmt_text.contains("\"xstate.sendTo\"")
            || stmt_text.contains("\"xstate.cancel\"")
            || stmt_text.contains("\"xstate.spawnChild\"")
            || stmt_text.contains("\"xstate.stopChild\"")
            || stmt_text.contains("\"xstate.enqueueActions\"")
            || stmt_text.contains("\"xstate.emit\"")
            || stmt_text.contains("\"xstate.log\"")
            || stmt_text.contains("\"xstate.promise\"")
            || stmt_text.contains("\"xstate.callback\"")
            || stmt_text.contains("\"xstate.observable\"")
            || stmt_text.contains("\"xstate.transition\"")
            || stmt_text.contains("\"xstate.choose\"")
            || stmt_text.contains("\"xstate.pure\"")
            || stmt_text.contains("\"xstate.forwardTo\"")
            || stmt_text.contains("__xstate__");

        if looks_like_xstate_lib {
            bindings
                .lib_stmt_spans
                .insert((stmt_span.start, stmt_span.end));
        }

        let mut register_decl = |name: &str, name_span: Span, body_span: Span| {
            top_decls.insert(name.to_string(), (body_span, stmt_span));

            // SourceMap V3 provenance lookup
            if let Some(prov) = ctx.provenance
                && let Some((pkg, orig_opt)) = prov.lookup_symbol(name_span.start as usize)
                    && pkg == "xstate" {
                        bindings
                            .lib_stmt_spans
                            .insert((stmt_span.start, stmt_span.end));
                        if let Some(orig) = orig_opt {
                            if is_known_xstate_symbol(orig) {
                                bindings.add_original(orig, name.to_string());
                            }
                        } else {
                            let stripped = strip_esbuild_suffix(name);
                            if is_known_xstate_symbol(stripped) {
                                bindings.add_original(stripped, name.to_string());
                            }
                        }
                    }

            // Structural AST fingerprinting for direct/minified ESM xstate functions & classes
            let body_text = span_slice(src, body_span);
            if body_text.contains("createMachine")
                && body_text.contains("extend")
                && (body_text.contains("createStateConfig") || body_text.contains("createAction"))
            {
                bindings.add_original("setup", name.to_string());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            }
            if body_text.contains("\"xstate.assign\"") || body_text.contains("'xstate.assign'") {
                bindings.add_original("assign", name.to_string());
            }
            for &(marker, helper) in &[
                ("xstate.raise", "raise"),
                ("xstate.sendTo", "sendTo"),
                ("xstate.cancel", "cancel"),
                ("xstate.spawnChild", "spawnChild"),
                ("xstate.stopChild", "stopChild"),
                ("xstate.enqueueActions", "enqueueActions"),
                ("xstate.emit", "emit"),
                ("xstate.log", "log"),
                ("xstate.promise", "fromPromise"),
                ("xstate.callback", "fromCallback"),
                ("xstate.observable", "fromObservable"),
                ("xstate.transition", "fromTransition"),
                ("xstate.choose", "choose"),
                ("xstate.pure", "pure"),
                ("xstate.forwardTo", "forwardTo"),
            ] {
                if body_text.contains(marker) && body_text.len() < 1200 {
                    bindings.add_original(helper, name.to_string());
                }
            }
            if body_text.contains("__xstatenode")
                || (body_text.contains("getInitialSnapshot") && body_text.contains("resolveState"))
            {
                state_machine_classes.insert(name.to_string());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            }
            if body_text.contains("getPersistedSnapshot")
                && body_text.contains("getSnapshot")
                && (body_text.contains("xstate$$type")
                    || body_text.contains("_processingStatus")
                    || body_text.contains("this.logic.getPersistedSnapshot"))
            {
                actor_classes.insert(name.to_string());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            }
        };

        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        register_decl(id.name.as_str(), id.span, init.span());
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    register_decl(id.name.as_str(), id.span, f.span);
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    register_decl(id.name.as_str(), id.span, c.span);
                }
            }
            _ => {}
        }
    }

    // 3. Identify `createMachine`, `createActor`, and guard combinators (`not`, `and`, `or`)
    if !state_machine_classes.is_empty() || !actor_classes.is_empty() {
        for (name, &(body_span, stmt_span)) in &top_decls {
            let body_text = span_slice(src, body_span);
            if body_text.len() > 400 {
                continue;
            }
            for sm in &state_machine_classes {
                let needle = format!("new {sm}(");
                if body_text.contains(&needle) {
                    bindings.add_original("createMachine", name.clone());
                    bindings
                        .lib_stmt_spans
                        .insert((stmt_span.start, stmt_span.end));
                }
            }
            for ac in &actor_classes {
                let needle = format!("new {ac}(");
                if body_text.contains(&needle) {
                    bindings.add_original("createActor", name.clone());
                    bindings
                        .lib_stmt_spans
                        .insert((stmt_span.start, stmt_span.end));
                }
            }
        }
    }

    // 3b. Identify `and`, `or`, `not` guard combinators via `evaluateGuard` -> `check{Not,And,Or}`
    let mut eval_guard_fns: Vec<String> = Vec::new();
    for (name, &(body_span, stmt_span)) in &top_decls {
        let body_text = span_slice(src, body_span);
        if body_text.contains("implementations.guards") && body_text.contains("is not implemented")
        {
            eval_guard_fns.push(name.clone());
            bindings
                .lib_stmt_spans
                .insert((stmt_span.start, stmt_span.end));
        }
    }
    if !eval_guard_fns.is_empty() {
        let mut check_not_fns: Vec<String> = Vec::new();
        let mut check_and_fns: Vec<String> = Vec::new();
        let mut check_or_fns: Vec<String> = Vec::new();
        for (name, &(body_span, stmt_span)) in &top_decls {
            let body_text = span_slice(src, body_span);
            if body_text.len() > 300 {
                continue;
            }
            let calls_eval = eval_guard_fns
                .iter()
                .any(|eg| body_text.contains(&format!("{eg}(")));
            if !calls_eval {
                continue;
            }
            if body_text.contains(".every(") {
                check_and_fns.push(name.clone());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            } else if body_text.contains(".some(") {
                check_or_fns.push(name.clone());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            } else if body_text.contains("[0]") && body_text.contains('!') {
                check_not_fns.push(name.clone());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            }
        }
        for (name, &(body_span, stmt_span)) in &top_decls {
            let body_text = span_slice(src, body_span);
            if body_text.len() > 300 || !body_text.contains(".guards") {
                continue;
            }
            let matches_check = |checks: &[String]| -> bool {
                checks.iter().any(|c| {
                    body_text.contains(&format!(".check={c}"))
                        || body_text.contains(&format!(".check = {c}"))
                })
            };
            if matches_check(&check_not_fns) {
                bindings.add_original("not", name.clone());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            } else if matches_check(&check_and_fns) {
                bindings.add_original("and", name.clone());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            } else if matches_check(&check_or_fns) {
                bindings.add_original("or", name.clone());
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            }
        }
    }

    // 4. Structural CJS/ESM namespace detection: `(0, ns.setup)(...)`, `ns.createMachine(...)`, etc.
    //    Exclude top-level `const s = setup(...)` variables so they aren't misclassified as XState namespaces.
    struct NsScanner<'a> {
        source: &'a str,
        top_decls: &'a FxHashMap<String, (Span, Span)>,
        lib_stmt_spans: &'a FxHashSet<(u32, u32)>,
        namespaces: FxHashSet<String>,
    }

    impl<'a> Visit<'a> for NsScanner<'_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            let mut callee = unwrap_expr(&call.callee);
            if let Expression::SequenceExpression(seq) = callee
                && let Some(last) = seq.expressions.last() {
                    callee = unwrap_expr(last);
                }
            if let Expression::StaticMemberExpression(me) = callee
                && let Expression::Identifier(ns_id) = unwrap_expr(&me.object) {
                    let prop = me.property.name.as_str();
                    if matches!(prop, "setup" | "createMachine" | "createActor" | "assign")
                        && let Some(&(body_span, _)) = self.top_decls.get(ns_id.name.as_str()) {
                            let init_txt = span_slice(self.source, body_span);
                            let is_setup_instance = prop == "createMachine"
                                && (init_txt.contains(".setup)(")
                                    || init_txt.contains(".setup(")
                                    || init_txt.starts_with("setup("));
                            if !is_setup_instance {
                                self.namespaces.insert(ns_id.name.as_str().to_string());
                            }
                        }
                }
            walk::walk_call_expression(self, call);
        }
    }

    let mut scanner = NsScanner {
        source: src,
        top_decls: &top_decls,
        lib_stmt_spans: &bindings.lib_stmt_spans,
        namespaces: FxHashSet::default(),
    };
    for stmt in &ctx.program.body {
        let sp = stmt.span();
        if scanner.lib_stmt_spans.contains(&(sp.start, sp.end)) {
            continue;
        }
        scanner.visit_statement(stmt);
    }
    bindings.namespaces.extend(scanner.namespaces);

    bindings
}

/// Unwrap CJS indirect calls `(0, ns.fn)(...)` -> `ns.fn(...)` for detected XState namespaces.
pub fn compute_normalize_xstate_cjs_edits(
    ctx: &AdapterContext<'_>,
    namespaces: &FxHashSet<String>,
) -> Vec<TextEdit> {
    if namespaces.is_empty() {
        return Vec::new();
    }
    struct CjsNormalizer<'a> {
        source: &'a str,
        namespaces: &'a FxHashSet<String>,
        edits: Vec<TextEdit>,
    }
    impl<'a> Visit<'a> for CjsNormalizer<'a> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if let Expression::ParenthesizedExpression(paren) = &call.callee
                && let Expression::SequenceExpression(seq) = &paren.expression
                    && seq.expressions.len() == 2 {
                        let is_zero = matches!(
                            &seq.expressions[0],
                            Expression::NumericLiteral(n) if n.value == 0.0
                        );
                        if is_zero
                            && let Expression::StaticMemberExpression(me) = &seq.expressions[1]
                                && let Expression::Identifier(ns_id) = &me.object
                                    && self.namespaces.contains(ns_id.name.as_str()) {
                                        let repl = span_slice(self.source, me.span).to_string();
                                        self.edits.push(TextEdit::new(
                                            paren.span.start as usize,
                                            paren.span.end as usize,
                                            repl,
                                        ));
                                    }
                    }
            walk::walk_call_expression(self, call);
        }
    }
    let mut norm = CjsNormalizer {
        source: ctx.source,
        namespaces,
        edits: Vec::new(),
    };
    norm.visit_program(ctx.program);
    norm.edits
}

fn detect_unsupported_helper_call<'a>(
    expr: &Expression<'a>,
    bindings: &DetectedXStateBindings,
    outer_scope: &ScopeStack<'a>,
) -> Option<&'static str> {
    struct HelperDetector<'b, 'a> {
        bindings: &'b DetectedXStateBindings,
        outer_scope: &'b ScopeStack<'a>,
        local_scope: ScopeStack<'a>,
        found: Option<&'static str>,
    }
    impl<'a> HelperDetector<'_, 'a> {
        fn is_shadowed(&self, name: &str) -> bool {
            self.local_scope.is_shadowed(name) || self.outer_scope.is_shadowed(name)
        }
    }
    impl<'a> Visit<'a> for HelperDetector<'_, 'a> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if self.found.is_some() {
                return;
            }
            let mut u = unwrap_expr(&call.callee);
            if let Expression::SequenceExpression(seq) = u
                && let Some(last) = seq.expressions.last() {
                    u = unwrap_expr(last);
                }
            for &bad in UNSUPPORTED_XSTATE_HELPERS {
                let matched = match u {
                    Expression::Identifier(id) => {
                        !self.is_shadowed(id.name.as_str())
                            && self
                                .bindings
                                .by_original
                                .get(bad)
                                .is_some_and(|s| s.contains(id.name.as_str()))
                    }
                    Expression::StaticMemberExpression(me) if !me.optional => {
                        if let Expression::Identifier(ns) = unwrap_expr(&me.object) {
                            !self.is_shadowed(ns.name.as_str())
                                && self.bindings.namespaces.contains(ns.name.as_str())
                                && me.property.name.as_str() == bad
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                if matched {
                    self.found = Some(bad);
                    return;
                }
            }
            walk::walk_call_expression(self, call);
        }

        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
            let mark = self.local_scope.mark();
            if let Some(id) = &func.id {
                self.local_scope.push(id.name.as_str());
            }
            for p in &func.params.items {
                push_binding_names(&p.pattern, &mut self.local_scope);
            }
            if let Some(rest) = &func.params.rest {
                push_binding_names(&rest.rest.argument, &mut self.local_scope);
            }
            walk::walk_function(self, func, flags);
            self.local_scope.pop_to(mark);
        }

        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            let mark = self.local_scope.mark();
            for p in &arrow.params.items {
                push_binding_names(&p.pattern, &mut self.local_scope);
            }
            if let Some(rest) = &arrow.params.rest {
                push_binding_names(&rest.rest.argument, &mut self.local_scope);
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.local_scope.pop_to(mark);
        }

        fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
            let mark = self.local_scope.mark();
            push_stmt_decls(&block.body, &mut self.local_scope);
            walk::walk_block_statement(self, block);
            self.local_scope.pop_to(mark);
        }

        fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
            let mark = self.local_scope.mark();
            push_stmt_decls(&body.statements, &mut self.local_scope);
            walk::walk_function_body(self, body);
            self.local_scope.pop_to(mark);
        }
    }

    let mut det = HelperDetector {
        bindings,
        outer_scope,
        local_scope: ScopeStack::new(),
        found: None,
    };
    det.visit_expression(expr);
    det.found
}

fn check_unsupported_actor_keys(pat: &BindingPattern<'_>) -> Result<(), XStateUnsupportedError> {
    if let BindingPattern::ObjectPattern(obj) = pat {
        for prop in &obj.properties {
            if prop.key.is_expression() {
                continue;
            }
            if let Some(key) = get_prop_key_name(&prop.key)
                && UNSUPPORTED_DESTRUCTURED_ACTOR_KEYS.contains(&key.as_str()) {
                    return Err(XStateUnsupportedError::new(format!(
                        "Unsupported actor arg \"{key}\" in guard/action"
                    )));
                }
        }
    }
    Ok(())
}

/// Compile a function expression (guard, action, assign entry, output) into a
/// scalarized `CompiledFnExpr::Scalar` when safe, or `CompiledFnExpr::Raw` otherwise.
fn parse_fn_expr<'a>(
    expr: &Expression<'a>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<CompiledFnExpr, XStateUnsupportedError> {
    let u = unwrap_expr(expr);
    if let Some(bad) = detect_unsupported_helper_call(u, bindings, scope) {
        return Err(XStateUnsupportedError::new(format!(
            "Unsupported XState helper \"{bad}\" inside function"
        )));
    }
    let raw_text = span_slice(source, u.span()).to_string();

    match u {
        Expression::FunctionExpression(func) => {
            if func.r#async {
                return Err(XStateUnsupportedError::new(
                    "Async guard/action is not statically lowerable",
                ));
            }
            if func.generator {
                return Err(XStateUnsupportedError::new(
                    "Generator guard/action is not statically lowerable",
                ));
            }
            if let Some(p0) = func.params.items.first() {
                check_unsupported_actor_keys(&p0.pattern)?;
            }
            Ok(CompiledFnExpr::Raw { fn_js: raw_text })
        }
        Expression::ArrowFunctionExpression(arrow) => {
            if arrow.r#async {
                return Err(XStateUnsupportedError::new(
                    "Async guard/action is not statically lowerable",
                ));
            }
            if let Some(p0) = arrow.params.items.first() {
                check_unsupported_actor_keys(&p0.pattern)?;
            }

            // Can we scalarize `(ctx, ev, params?) => body`?
            if arrow.params.rest.is_some() || arrow.params.items.len() > 2 {
                return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
            }

            let mut ctx_param: Option<String> = None;
            let mut ev_param: Option<String> = None;
            let mut params_param: Option<String> = None;

            if let Some(p0) = arrow.params.items.first() {
                let BindingPattern::ObjectPattern(obj) = &p0.pattern else {
                    return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
                };
                if obj.rest.is_some() {
                    return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
                }
                for prop in &obj.properties {
                    if prop.key.is_expression() {
                        return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
                    }
                    let BindingPattern::BindingIdentifier(local_id) = &prop.value else {
                        return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
                    };
                    let Some(prop_name) = get_prop_key_name(&prop.key) else {
                        return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
                    };
                    match prop_name.as_str() {
                        "context" => ctx_param = Some(local_id.name.as_str().to_string()),
                        "event" => ev_param = Some(local_id.name.as_str().to_string()),
                        _ => return Ok(CompiledFnExpr::Raw { fn_js: raw_text }),
                    }
                }
            }

            if let Some(p1) = arrow.params.items.get(1) {
                let BindingPattern::BindingIdentifier(id) = &p1.pattern else {
                    return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
                };
                params_param = Some(id.name.as_str().to_string());
            }

            if ctx_param.as_deref() == Some("__u1")
                || ev_param.as_deref() == Some("__u0")
                || matches!(params_param.as_deref(), Some("__u0" | "__u1"))
            {
                return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
            }

            let (is_block, body_js) = match &arrow.body {
                ArrowFunctionBody::FunctionBody(fb) => (true, span_slice(source, fb.span).to_string()),
                other => {
                    let Some(body_expr) = other.as_expression() else {
                        return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
                    };
                    (false, span_slice(source, body_expr.span()).to_string())
                }
            };

            if body_js.contains("__u0") || body_js.contains("__u1") {
                return Ok(CompiledFnExpr::Raw { fn_js: raw_text });
            }

            Ok(CompiledFnExpr::Scalar {
                ctx_param,
                ev_param,
                params_param,
                body_js,
                is_block,
            })
        }
        _ => Ok(CompiledFnExpr::Raw { fn_js: raw_text }),
    }
}

fn parse_params_prop(expr: &Expression<'_>, source: &str) -> (String, ParamsMode) {
    let u = unwrap_expr(expr);
    let params_js = span_slice(source, u.span()).to_string();
    let mode = match u {
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => {
            ParamsMode::Fn
        }
        _ if is_definitely_non_callable(u) => ParamsMode::Expr,
        _ => ParamsMode::Dynamic,
    };
    (params_js, mode)
}

fn parse_guard<'a>(
    expr: &Expression<'a>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<GuardIr, XStateUnsupportedError> {
    let u = unwrap_expr(expr);

    if let Some(s) = get_static_string(u) {
        return Ok(GuardIr::Named {
            name: s,
            params_js: None,
            params_mode: None,
        });
    }

    if let Expression::CallExpression(call) = u {
        if is_xstate_call(&call.callee, "not", bindings, scope) {
            if call.arguments.len() != 1 {
                return Err(XStateUnsupportedError::new("not() guard expects 1 argument"));
            }
            let arg0 = call.arguments[0]
                .as_expression()
                .ok_or_else(|| XStateUnsupportedError::new("Spread in not() guard is unsupported"))?;
            return Ok(GuardIr::Not(Box::new(parse_guard(
                arg0, source, bindings, scope,
            )?)));
        }
        if is_xstate_call(&call.callee, "and", bindings, scope) {
            if call.arguments.len() != 1 {
                return Err(XStateUnsupportedError::new(
                    "and() guard expects 1 array argument",
                ));
            }
            let arg0 = call.arguments[0]
                .as_expression()
                .ok_or_else(|| XStateUnsupportedError::new("Spread in and() guard is unsupported"))?;
            let Expression::ArrayExpression(arr) = unwrap_expr(arg0) else {
                return Err(XStateUnsupportedError::new(
                    "and() guard requires static array literal",
                ));
            };
            let mut guards = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                let el_expr = el.as_expression().ok_or_else(|| {
                    XStateUnsupportedError::new("Spread/hole in and() guard is unsupported")
                })?;
                guards.push(parse_guard(el_expr, source, bindings, scope)?);
            }
            return Ok(GuardIr::And(guards));
        }
        if is_xstate_call(&call.callee, "or", bindings, scope) {
            if call.arguments.len() != 1 {
                return Err(XStateUnsupportedError::new(
                    "or() guard expects 1 array argument",
                ));
            }
            let arg0 = call.arguments[0]
                .as_expression()
                .ok_or_else(|| XStateUnsupportedError::new("Spread in or() guard is unsupported"))?;
            let Expression::ArrayExpression(arr) = unwrap_expr(arg0) else {
                return Err(XStateUnsupportedError::new(
                    "or() guard requires static array literal",
                ));
            };
            let mut guards = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                let el_expr = el.as_expression().ok_or_else(|| {
                    XStateUnsupportedError::new("Spread/hole in or() guard is unsupported")
                })?;
                guards.push(parse_guard(el_expr, source, bindings, scope)?);
            }
            return Ok(GuardIr::Or(guards));
        }
    }

    if let Expression::ObjectExpression(obj) = u {
        let mut type_name: Option<String> = None;
        let mut params_info: Option<(String, ParamsMode)> = None;
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(op) = prop else {
                return Err(XStateUnsupportedError::new(
                    "Dynamic property in guard object is unsupported",
                ));
            };
            if op.key.is_expression() {
                return Err(XStateUnsupportedError::new(
                    "Dynamic property in guard object is unsupported",
                ));
            }
            let key = get_prop_key_name(&op.key).ok_or_else(|| {
                XStateUnsupportedError::new("Dynamic property in guard object is unsupported")
            })?;
            match key.as_str() {
                "type" => type_name = get_static_string(&op.value),
                "params" => params_info = Some(parse_params_prop(&op.value, source)),
                other => {
                    return Err(XStateUnsupportedError::new(format!(
                        "Unsupported guard object key \"{other}\""
                    )));
                }
            }
        }
        let name = type_name.ok_or_else(|| {
            XStateUnsupportedError::new("Guard object missing static string `type`")
        })?;
        return Ok(GuardIr::Named {
            name,
            params_js: params_info.as_ref().map(|(s, _)| s.clone()),
            params_mode: params_info.map(|(_, m)| m),
        });
    }

    Ok(GuardIr::Fn {
        fn_expr: parse_fn_expr(u, source, bindings, scope)?,
        params_js: None,
        params_mode: None,
    })
}

fn parse_single_action<'a>(
    expr: &Expression<'a>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<ActionIr, XStateUnsupportedError> {
    let u = unwrap_expr(expr);

    if let Some(s) = get_static_string(u) {
        return Ok(ActionIr::NamedAction {
            name: s,
            params_js: None,
            params_mode: None,
        });
    }

    if let Expression::CallExpression(call) = u {
        for &bad in UNSUPPORTED_XSTATE_HELPERS {
            if is_xstate_call(&call.callee, bad, bindings, scope) {
                return Err(XStateUnsupportedError::new(format!(
                    "Unsupported XState action \"{bad}\""
                )));
            }
        }
        if is_xstate_call(&call.callee, "assign", bindings, scope) {
            if call.arguments.len() != 1 {
                return Err(XStateUnsupportedError::new("assign() expects 1 argument"));
            }
            let arg0 = call.arguments[0]
                .as_expression()
                .ok_or_else(|| XStateUnsupportedError::new("Spread in assign() is unsupported"))?;
            let arg = unwrap_expr(arg0);
            if let Expression::ObjectExpression(obj) = arg {
                let mut entries = Vec::with_capacity(obj.properties.len());
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(op) => {
                            if op.key.is_expression() {
                                return Err(XStateUnsupportedError::new(
                                    "Computed key in assign({...}) is unsupported",
                                ));
                            }
                            let key = get_prop_key_name(&op.key).ok_or_else(|| {
                                XStateUnsupportedError::new(
                                    "Computed key in assign({...}) is unsupported",
                                )
                            })?;
                            if op.shorthand {
                                entries.push(AssignEntryIr {
                                    key: key.clone(),
                                    value: AssignValueIr::Dynamic(key),
                                });
                            } else {
                                let val = unwrap_expr(&op.value);
                                if matches!(
                                    val,
                                    Expression::ArrowFunctionExpression(_)
                                        | Expression::FunctionExpression(_)
                                ) {
                                    entries.push(AssignEntryIr {
                                        key,
                                        value: AssignValueIr::Fn(parse_fn_expr(
                                            val, source, bindings, scope,
                                        )?),
                                    });
                                } else if is_definitely_non_callable(val) {
                                    entries.push(AssignEntryIr {
                                        key,
                                        value: AssignValueIr::Expr(
                                            span_slice(source, val.span()).to_string(),
                                        ),
                                    });
                                } else {
                                    entries.push(AssignEntryIr {
                                        key,
                                        value: AssignValueIr::Dynamic(
                                            span_slice(source, val.span()).to_string(),
                                        ),
                                    });
                                }
                            }
                        }
                        ObjectPropertyKind::MethodProperty(mp) => {
                            if mp.key.is_expression() {
                                return Err(XStateUnsupportedError::new(
                                    "Computed method in assign({...}) is unsupported",
                                ));
                            }
                            let key = get_prop_key_name(&mp.key).ok_or_else(|| {
                                XStateUnsupportedError::new(
                                    "Computed method in assign({...}) is unsupported",
                                )
                            })?;
                            let m_src = span_slice(source, mp.span);
                            let fn_js = match m_src.find('(') {
                                Some(idx) => format!("function{}", &m_src[idx..]),
                                None => m_src.to_string(),
                            };
                            entries.push(AssignEntryIr {
                                key,
                                value: AssignValueIr::Fn(CompiledFnExpr::Raw { fn_js }),
                            });
                        }
                        ObjectPropertyKind::SpreadProperty(_) => {
                            return Err(XStateUnsupportedError::new(
                                "Spread in assign({...}) is unsupported",
                            ));
                        }
                    }
                }
                return Ok(ActionIr::AssignObject {
                    entries,
                    params_js: None,
                    params_mode: None,
                });
            }
            return Ok(ActionIr::AssignFn {
                fn_expr: parse_fn_expr(arg, source, bindings, scope)?,
                params_js: None,
                params_mode: None,
            });
        }
    }

    if let Expression::ObjectExpression(obj) = u {
        let mut type_name: Option<String> = None;
        let mut params_info: Option<(String, ParamsMode)> = None;
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(op) = prop else {
                return Err(XStateUnsupportedError::new(
                    "Dynamic property in action object is unsupported",
                ));
            };
            if op.key.is_expression() {
                return Err(XStateUnsupportedError::new(
                    "Dynamic property in action object is unsupported",
                ));
            }
            let key = get_prop_key_name(&op.key).ok_or_else(|| {
                XStateUnsupportedError::new("Dynamic property in action object is unsupported")
            })?;
            match key.as_str() {
                "type" => type_name = get_static_string(&op.value),
                "params" => params_info = Some(parse_params_prop(&op.value, source)),
                other => {
                    return Err(XStateUnsupportedError::new(format!(
                        "Unsupported action object key \"{other}\""
                    )));
                }
            }
        }
        let name = type_name.ok_or_else(|| {
            XStateUnsupportedError::new("Action object missing static string `type`")
        })?;
        return Ok(ActionIr::NamedAction {
            name,
            params_js: params_info.as_ref().map(|(s, _)| s.clone()),
            params_mode: params_info.map(|(_, m)| m),
        });
    }

    if matches!(
        u,
        Expression::ArrowFunctionExpression(_)
            | Expression::FunctionExpression(_)
            | Expression::Identifier(_)
            | Expression::StaticMemberExpression(_)
    ) {
        return Ok(ActionIr::EffectFn {
            fn_expr: parse_fn_expr(u, source, bindings, scope)?,
            params_js: None,
            params_mode: None,
        });
    }

    let snippet: String = span_slice(source, u.span()).chars().take(60).collect();
    Err(XStateUnsupportedError::new(format!(
        "Unsupported action expression: {snippet}"
    )))
}

fn parse_action_list<'a>(
    expr: &Expression<'a>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<Vec<ActionIr>, XStateUnsupportedError> {
    let u = unwrap_expr(expr);
    if is_undefined_expr(u) {
        return Ok(Vec::new());
    }
    if let Expression::ArrayExpression(arr) = u {
        let mut out = Vec::with_capacity(arr.elements.len());
        for el in &arr.elements {
            let el_expr = el.as_expression().ok_or_else(|| {
                XStateUnsupportedError::new("Spread in actions array is unsupported")
            })?;
            if is_undefined_expr(el_expr) {
                continue;
            }
            out.push(parse_single_action(el_expr, source, bindings, scope)?);
        }
        return Ok(out);
    }
    Ok(vec![parse_single_action(u, source, bindings, scope)?])
}

fn parse_single_transition<'a>(
    expr: &Expression<'a>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<RawTransitionIr, XStateUnsupportedError> {
    let u = unwrap_expr(expr);

    if let Some(s) = get_static_string(u) {
        return Ok(RawTransitionIr {
            target: Some(s),
            reenter: false,
            guard: None,
            actions: Vec::new(),
        });
    }

    let Expression::ObjectExpression(obj) = u else {
        return Err(XStateUnsupportedError::new(
            "Transition config must be a string or object literal",
        ));
    };

    let mut target: Option<String> = None;
    let mut reenter = false;
    let mut guard: Option<GuardIr> = None;
    let mut actions: Vec<ActionIr> = Vec::new();

    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            return Err(XStateUnsupportedError::new(
                "Dynamic property in transition config is unsupported",
            ));
        };
        if op.key.is_expression() {
            return Err(XStateUnsupportedError::new(
                "Dynamic property in transition config is unsupported",
            ));
        }
        let key = get_prop_key_name(&op.key).ok_or_else(|| {
            XStateUnsupportedError::new("Computed key in transition config is unsupported")
        })?;
        match key.as_str() {
            "target" => {
                let val = unwrap_expr(&op.value);
                if is_undefined_expr(val) {
                    target = None;
                } else if let Some(s) = get_static_string(val) {
                    target = Some(s);
                } else if let Expression::ArrayExpression(arr) = val {
                    if arr.elements.len() == 1 {
                        let el0 = arr.elements[0].as_expression().ok_or_else(|| {
                            XStateUnsupportedError::new(
                                "Dynamic target in transition array is unsupported",
                            )
                        })?;
                        let only = get_static_string(el0).ok_or_else(|| {
                            XStateUnsupportedError::new(
                                "Dynamic target in transition array is unsupported",
                            )
                        })?;
                        target = Some(only);
                    } else {
                        return Err(XStateUnsupportedError::new(
                            "Dynamic or multi-target transition is unsupported",
                        ));
                    }
                } else {
                    return Err(XStateUnsupportedError::new(
                        "Dynamic or multi-target transition is unsupported",
                    ));
                }
            }
            "reenter" => {
                let b = get_static_bool(&op.value).ok_or_else(|| {
                    XStateUnsupportedError::new("Dynamic `reenter` value is unsupported")
                })?;
                reenter = b;
            }
            "guard" => {
                if is_undefined_expr(&op.value) {
                    guard = None;
                } else {
                    guard = Some(parse_guard(&op.value, source, bindings, scope)?);
                }
            }
            "actions" => {
                actions = parse_action_list(&op.value, source, bindings, scope)?;
            }
            "description" | "meta" => {}
            other => {
                return Err(XStateUnsupportedError::new(format!(
                    "Unsupported transition property \"{other}\""
                )));
            }
        }
    }

    Ok(RawTransitionIr {
        target,
        reenter,
        guard,
        actions,
    })
}

fn parse_transition_list<'a>(
    expr: &Expression<'a>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<Vec<RawTransitionIr>, XStateUnsupportedError> {
    let u = unwrap_expr(expr);
    if let Expression::ArrayExpression(arr) = u {
        let mut out = Vec::with_capacity(arr.elements.len());
        for el in &arr.elements {
            let el_expr = el.as_expression().ok_or_else(|| {
                XStateUnsupportedError::new("Spread in transitions array is unsupported")
            })?;
            out.push(parse_single_transition(el_expr, source, bindings, scope)?);
        }
        return Ok(out);
    }
    Ok(vec![parse_single_transition(u, source, bindings, scope)?])
}

fn parse_tags(expr: &Expression<'_>) -> Result<Vec<String>, XStateUnsupportedError> {
    let u = unwrap_expr(expr);
    if is_undefined_expr(u) {
        return Ok(Vec::new());
    }
    if let Some(single) = get_static_string(u) {
        return Ok(vec![single]);
    }
    if let Expression::ArrayExpression(arr) = u {
        let mut out = Vec::with_capacity(arr.elements.len());
        for el in &arr.elements {
            let el_expr = el.as_expression().ok_or_else(|| {
                XStateUnsupportedError::new("Spread in tags array is unsupported")
            })?;
            let s = get_static_string(el_expr).ok_or_else(|| {
                XStateUnsupportedError::new("Dynamic tag expression is unsupported")
            })?;
            out.push(s);
        }
        return Ok(out);
    }
    Err(XStateUnsupportedError::new(
        "Dynamic `tags` property is unsupported",
    ))
}

fn parse_output_spec<'a>(
    expr: &Expression<'a>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<OutputSpecIr, XStateUnsupportedError> {
    let u = unwrap_expr(expr);
    if matches!(
        u,
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
    ) {
        return Ok(OutputSpecIr::Fn(parse_fn_expr(u, source, bindings, scope)?));
    }
    if is_definitely_non_callable(u) {
        return Ok(OutputSpecIr::Expr(span_slice(source, u.span()).to_string()));
    }
    Ok(OutputSpecIr::Dynamic(
        span_slice(source, u.span()).to_string(),
    ))
}

fn parse_state_node<'a>(
    obj: &ObjectExpression<'a>,
    key: &str,
    path: Vec<String>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<StateNodeIr, XStateUnsupportedError> {
    let mut custom_id: Option<String> = None;
    let mut explicit_type: Option<String> = None;
    let mut initial: Option<String> = None;
    let mut entry: Vec<ActionIr> = Vec::new();
    let mut exit: Vec<ActionIr> = Vec::new();
    let mut on_order: Vec<String> = Vec::new();
    let mut on_by_event: FxHashMap<String, EventTransitionGroupIr> = FxHashMap::default();
    let mut always: Vec<RawTransitionIr> = Vec::new();
    let mut on_done: Vec<RawTransitionIr> = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    let mut output: Option<OutputSpecIr> = None;
    let mut states_order: Vec<String> = Vec::new();
    let mut states_by_key: FxHashMap<String, StateNodeIr> = FxHashMap::default();

    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            return Err(XStateUnsupportedError::new(format!(
                "Dynamic property in state \"{}\" is unsupported",
                path.join(".")
            )));
        };
        if op.key.is_expression() {
            return Err(XStateUnsupportedError::new(format!(
                "Computed key in state \"{}\" is unsupported",
                path.join(".")
            )));
        }
        let p_name = get_prop_key_name(&op.key).ok_or_else(|| {
            XStateUnsupportedError::new(format!(
                "Computed key in state \"{}\" is unsupported",
                path.join(".")
            ))
        })?;
        if UNSUPPORTED_STATE_PROPS.contains(&p_name.as_str()) {
            return Err(XStateUnsupportedError::new(format!(
                "Unsupported state property \"{p_name}\""
            )));
        }

        let val = unwrap_expr(&op.value);
        match p_name.as_str() {
            "id" => {
                let s = get_static_string(val).ok_or_else(|| {
                    XStateUnsupportedError::new("Dynamic state `id` is unsupported")
                })?;
                custom_id = Some(s);
            }
            "type" => {
                let s = get_static_string(val).ok_or_else(|| {
                    XStateUnsupportedError::new("Dynamic state `type` is unsupported")
                })?;
                if !matches!(s.as_str(), "atomic" | "compound" | "final") {
                    return Err(XStateUnsupportedError::new(format!(
                        "Unsupported state type \"{s}\""
                    )));
                }
                explicit_type = Some(s);
            }
            "initial" => {
                let s = get_static_string(val).ok_or_else(|| {
                    XStateUnsupportedError::new("Dynamic `initial` state is unsupported")
                })?;
                initial = Some(s);
            }
            "entry" => entry = parse_action_list(val, source, bindings, scope)?,
            "exit" => exit = parse_action_list(val, source, bindings, scope)?,
            "on" => {
                let Expression::ObjectExpression(on_obj) = val else {
                    return Err(XStateUnsupportedError::new(
                        "Dynamic `on` object is unsupported",
                    ));
                };
                for ev_prop in &on_obj.properties {
                    let ObjectPropertyKind::ObjectProperty(ev_op) = ev_prop else {
                        return Err(XStateUnsupportedError::new(
                            "Dynamic entry in `on` object is unsupported",
                        ));
                    };
                    if ev_op.key.is_expression() {
                        return Err(XStateUnsupportedError::new(
                            "Computed event key in `on` is unsupported",
                        ));
                    }
                    let ev_name = get_prop_key_name(&ev_op.key).ok_or_else(|| {
                        XStateUnsupportedError::new("Computed event key in `on` is unsupported")
                    })?;
                    let transitions =
                        parse_transition_list(&ev_op.value, source, bindings, scope)?;
                    if !on_by_event.contains_key(&ev_name) {
                        on_order.push(ev_name.clone());
                    }
                    on_by_event.insert(
                        ev_name.clone(),
                        EventTransitionGroupIr {
                            event_type: ev_name,
                            transitions,
                        },
                    );
                }
            }
            "always" => {
                always = if is_undefined_expr(val) {
                    Vec::new()
                } else {
                    parse_transition_list(val, source, bindings, scope)?
                };
            }
            "onDone" => {
                on_done = if is_undefined_expr(val) {
                    Vec::new()
                } else {
                    parse_transition_list(val, source, bindings, scope)?
                };
            }
            "tags" => tags = parse_tags(val)?,
            "output" => {
                output = if is_undefined_expr(val) {
                    None
                } else {
                    Some(parse_output_spec(val, source, bindings, scope)?)
                };
            }
            "states" => {
                let Expression::ObjectExpression(st_obj) = val else {
                    return Err(XStateUnsupportedError::new(
                        "Dynamic `states` object is unsupported",
                    ));
                };
                for st_prop in &st_obj.properties {
                    let ObjectPropertyKind::ObjectProperty(st_op) = st_prop else {
                        return Err(XStateUnsupportedError::new(
                            "Dynamic entry in `states` object is unsupported",
                        ));
                    };
                    if st_op.key.is_expression() {
                        return Err(XStateUnsupportedError::new(
                            "Computed state key in `states` is unsupported",
                        ));
                    }
                    let child_key = get_prop_key_name(&st_op.key).ok_or_else(|| {
                        XStateUnsupportedError::new("Computed state key in `states` is unsupported")
                    })?;
                    let Expression::ObjectExpression(child_obj) = unwrap_expr(&st_op.value) else {
                        return Err(XStateUnsupportedError::new(format!(
                            "State \"{child_key}\" config must be an object literal"
                        )));
                    };
                    let mut child_path = path.clone();
                    child_path.push(child_key.clone());
                    let child_node = parse_state_node(
                        child_obj, &child_key, child_path, source, bindings, scope,
                    )?;
                    if !states_by_key.contains_key(&child_key) {
                        states_order.push(child_key.clone());
                    }
                    states_by_key.insert(child_key, child_node);
                }
            }
            // Audit #17 Round 3: `meta` is observable via `snapshot.getMeta()`; do NOT silently drop it!
            "context" | "types" | "description" => {}
            other => {
                return Err(XStateUnsupportedError::new(format!(
                    "Unsupported state property \"{other}\""
                )));
            }
        }
    }

    let on: Vec<EventTransitionGroupIr> = on_order
        .into_iter()
        .filter_map(|k| on_by_event.remove(&k))
        .collect();
    let states: Vec<StateNodeIr> = states_order
        .into_iter()
        .filter_map(|k| states_by_key.remove(&k))
        .collect();

    let kind = if explicit_type.as_deref() == Some("final") {
        StateNodeKind::Final
    } else if explicit_type.as_deref() == Some("compound") || !states.is_empty() {
        StateNodeKind::Compound
    } else {
        StateNodeKind::Atomic
    };

    Ok(StateNodeIr {
        key: key.to_string(),
        path,
        custom_id,
        kind,
        initial,
        entry,
        exit,
        on,
        always,
        on_done,
        tags,
        output,
        states,
    })
}

#[derive(Debug, Default, Clone)]
struct SetupConfig {
    named_guards: FxHashMap<String, CompiledFnExpr>,
    named_actions: FxHashMap<String, ActionIr>,
}

fn parse_setup_or_impl_object<'a>(
    obj: &ObjectExpression<'a>,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
    target: &mut SetupConfig,
) -> Result<(), XStateUnsupportedError> {
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            return Err(XStateUnsupportedError::new(
                "Dynamic property in setup/implementations is unsupported",
            ));
        };
        if op.key.is_expression() {
            return Err(XStateUnsupportedError::new(
                "Computed key in setup/implementations is unsupported",
            ));
        }
        let key = get_prop_key_name(&op.key).ok_or_else(|| {
            XStateUnsupportedError::new("Computed key in setup/implementations is unsupported")
        })?;
        let val = unwrap_expr(&op.value);
        match key.as_str() {
            "types" | "schemas" => {}
            "actors" | "delays" => {
                if let Expression::ObjectExpression(o) = val
                    && o.properties.is_empty() {
                        continue;
                    }
                return Err(XStateUnsupportedError::new(format!(
                    "Unsupported setup property \"{key}\""
                )));
            }
            "guards" => {
                let Expression::ObjectExpression(g_obj) = val else {
                    return Err(XStateUnsupportedError::new(
                        "Dynamic `guards` map is unsupported",
                    ));
                };
                for gp in &g_obj.properties {
                    match gp {
                        ObjectPropertyKind::ObjectProperty(gop) => {
                            if gop.key.is_expression() {
                                return Err(XStateUnsupportedError::new(
                                    "Computed guard key is unsupported",
                                ));
                            }
                            let g_name = get_prop_key_name(&gop.key).ok_or_else(|| {
                                XStateUnsupportedError::new("Computed guard key is unsupported")
                            })?;
                            let fn_expr = if gop.shorthand {
                                CompiledFnExpr::Raw {
                                    fn_js: g_name.clone(),
                                }
                            } else {
                                parse_fn_expr(&gop.value, source, bindings, scope)?
                            };
                            target.named_guards.insert(g_name, fn_expr);
                        }
                        ObjectPropertyKind::MethodProperty(mp) => {
                            if mp.key.is_expression() {
                                return Err(XStateUnsupportedError::new(
                                    "Computed guard method is unsupported",
                                ));
                            }
                            let g_name = get_prop_key_name(&mp.key).ok_or_else(|| {
                                XStateUnsupportedError::new("Computed guard method is unsupported")
                            })?;
                            let m_src = span_slice(source, mp.span);
                            let fn_js = match m_src.find('(') {
                                Some(idx) => format!("function{}", &m_src[idx..]),
                                None => m_src.to_string(),
                            };
                            target
                                .named_guards
                                .insert(g_name, CompiledFnExpr::Raw { fn_js });
                        }
                        ObjectPropertyKind::SpreadProperty(_) => {
                            return Err(XStateUnsupportedError::new(
                                "Spread in `guards` map is unsupported",
                            ));
                        }
                    }
                }
            }
            "actions" => {
                let Expression::ObjectExpression(a_obj) = val else {
                    return Err(XStateUnsupportedError::new(
                        "Dynamic `actions` map is unsupported",
                    ));
                };
                for ap in &a_obj.properties {
                    match ap {
                        ObjectPropertyKind::ObjectProperty(aop) => {
                            if aop.key.is_expression() {
                                return Err(XStateUnsupportedError::new(
                                    "Computed action key is unsupported",
                                ));
                            }
                            let a_name = get_prop_key_name(&aop.key).ok_or_else(|| {
                                XStateUnsupportedError::new("Computed action key is unsupported")
                            })?;
                            let act = if aop.shorthand {
                                ActionIr::EffectFn {
                                    fn_expr: CompiledFnExpr::Raw {
                                        fn_js: a_name.clone(),
                                    },
                                    params_js: None,
                                    params_mode: None,
                                }
                            } else {
                                parse_single_action(&aop.value, source, bindings, scope)?
                            };
                            target.named_actions.insert(a_name, act);
                        }
                        ObjectPropertyKind::MethodProperty(mp) => {
                            if mp.key.is_expression() {
                                return Err(XStateUnsupportedError::new(
                                    "Computed action method is unsupported",
                                ));
                            }
                            let a_name = get_prop_key_name(&mp.key).ok_or_else(|| {
                                XStateUnsupportedError::new("Computed action method is unsupported")
                            })?;
                            let m_src = span_slice(source, mp.span);
                            let fn_js = match m_src.find('(') {
                                Some(idx) => format!("function{}", &m_src[idx..]),
                                None => m_src.to_string(),
                            };
                            target.named_actions.insert(
                                a_name,
                                ActionIr::EffectFn {
                                    fn_expr: CompiledFnExpr::Raw { fn_js },
                                    params_js: None,
                                    params_mode: None,
                                },
                            );
                        }
                        ObjectPropertyKind::SpreadProperty(_) => {
                            return Err(XStateUnsupportedError::new(
                                "Spread in `actions` map is unsupported",
                            ));
                        }
                    }
                }
            }
            other => {
                return Err(XStateUnsupportedError::new(format!(
                    "Unsupported setup/implementations key \"{other}\""
                )));
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_machine_config_call<'a>(
    config_arg: &Expression<'a>,
    impl_arg: Option<&Expression<'a>>,
    setup_cfg: Option<&SetupConfig>,
    var_name: String,
    source: &str,
    bindings: &DetectedXStateBindings,
    scope: &ScopeStack<'a>,
) -> Result<MachineIr, XStateUnsupportedError> {
    let Expression::ObjectExpression(cfg_obj) = unwrap_expr(config_arg) else {
        return Err(XStateUnsupportedError::new(
            "Machine config must be a static object literal",
        ));
    };

    let mut combined = setup_cfg.cloned().unwrap_or_default();
    if let Some(ia) = impl_arg {
        let Expression::ObjectExpression(impl_obj) = unwrap_expr(ia) else {
            return Err(XStateUnsupportedError::new(
                "Machine implementations must be a static object literal",
            ));
        };
        parse_setup_or_impl_object(impl_obj, source, bindings, scope, &mut combined)?;
    }

    let mut machine_id = "(machine)".to_string();
    let mut context_init = ContextInitIr::None;
    let mut machine_output: Option<OutputSpecIr> = None;

    for prop in &cfg_obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            continue;
        };
        if op.key.is_expression() {
            continue;
        }
        let Some(key) = get_prop_key_name(&op.key) else {
            continue;
        };
        match key.as_str() {
            "id" => {
                machine_id = get_static_string(&op.value).ok_or_else(|| {
                    XStateUnsupportedError::new("Dynamic machine `id` is unsupported")
                })?;
            }
            "context" => {
                let val = unwrap_expr(&op.value);
                if matches!(
                    val,
                    Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
                ) {
                    // Validate context factory does not use unsupported actor APIs (`spawn`, `self`, `system`)
                    parse_fn_expr(val, source, bindings, scope)?;
                    context_init = ContextInitIr::Factory(span_slice(source, val.span()).to_string());
                } else if is_definitely_non_callable(val) {
                    context_init = ContextInitIr::Expr(span_slice(source, val.span()).to_string());
                } else {
                    if let Some(bad) = detect_unsupported_helper_call(val, bindings, scope) {
                        return Err(XStateUnsupportedError::new(format!(
                            "Unsupported XState helper \"{bad}\" in context"
                        )));
                    }
                    context_init = ContextInitIr::Dynamic(span_slice(source, val.span()).to_string());
                }
            }
            "output" => {
                machine_output = if is_undefined_expr(&op.value) {
                    None
                } else {
                    Some(parse_output_spec(&op.value, source, bindings, scope)?)
                };
            }
            _ => {}
        }
    }

    let root = parse_state_node(cfg_obj, "", Vec::new(), source, bindings, scope)?;
    if root.states.is_empty() {
        return Err(XStateUnsupportedError::new("Machine has no states"));
    }
    if root.initial.is_none() {
        return Err(XStateUnsupportedError::new(
            "Machine missing top-level `initial` state",
        ));
    }

    Ok(MachineIr {
        id: machine_id,
        var_name,
        context_init,
        output: machine_output,
        named_guards: combined.named_guards,
        named_actions: combined.named_actions,
        root,
    })
}

/// Check whether `var_name` (declared with `decl_id_span` in `stmts`) escapes or is reassigned.
///
/// A compiled machine descriptor (`_makeMachine(...)`) MUST NOT escape to native
/// `xstate.createActor(...)`, exports, reassignment, `.provide(...)`, or arbitrary
/// helper calls. Every unshadowed reference inside its lexical scope MUST be either:
///   - `arg0` of an in-module XState `createActor(varName, ...)` call, OR
///   - a pure read of `varName.id`.
fn check_machine_escape<'a>(
    stmts: &[Statement<'a>],
    is_top_level: bool,
    var_name: &str,
    decl_id_span: Span,
    is_exported: bool,
    bindings: &DetectedXStateBindings,
) -> Option<String> {
    if is_exported {
        return Some(format!(
            "Exported machine \"{var_name}\" may escape to native xstate consumers"
        ));
    }

    struct EscapeChecker<'b, 'a> {
        var_name: &'b str,
        decl_id_span: Span,
        is_top_level: bool,
        bindings: &'b DetectedXStateBindings,
        scope: ScopeStack<'a>,
        allowed_ref_spans: FxHashSet<Span>,
        reason: Option<String>,
        decl_count_in_scope: usize,
        depth: usize,
    }

    impl<'a> EscapeChecker<'_, 'a> {
        fn check_assign_target(&mut self, target: &AssignmentTarget<'a>) {
            if self.reason.is_some() {
                return;
            }
            match target {
                AssignmentTarget::AssignmentTargetIdentifier(id) => {
                    if id.name.as_str() == self.var_name && !self.scope.is_shadowed(self.var_name) {
                        self.reason = Some(format!(
                            "Reassigned machine binding \"{}\" may change dynamically",
                            self.var_name
                        ));
                    }
                }
                AssignmentTarget::StaticMemberExpression(me) => {
                    if let Expression::Identifier(id) = unwrap_expr(&me.object)
                        && id.name.as_str() == self.var_name
                            && !self.scope.is_shadowed(self.var_name)
                        {
                            self.reason = Some(format!(
                                "Mutation of machine \"{}.{}\" is unsupported",
                                self.var_name, me.property.name
                            ));
                        }
                }
                AssignmentTarget::ArrayAssignmentTarget(arr) => {
                    for el in &arr.elements {
                        match el {
                            ArrayAssignmentTargetElement::Elision(_) => {}
                            ArrayAssignmentTargetElement::AssignmentTargetWithDefault(d) => {
                                self.check_assign_target(&d.binding);
                            }
                            other => {
                                if let Some(at) = other.as_assignment_target() {
                                    self.check_assign_target(at);
                                }
                            }
                        }
                    }
                    if let Some(rest) = &arr.rest {
                        self.check_assign_target(&rest.target);
                    }
                }
                AssignmentTarget::ObjectAssignmentTarget(obj) => {
                    for prop in &obj.properties {
                        match prop {
                            AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id) => {
                                if id.binding.name.as_str() == self.var_name
                                    && !self.scope.is_shadowed(self.var_name)
                                {
                                    self.reason = Some(format!(
                                        "Reassigned machine binding \"{}\" may change dynamically",
                                        self.var_name
                                    ));
                                }
                            }
                            AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                                match &p.binding {
                                    oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
                                        self.check_assign_target(&d.binding);
                                    }
                                    other => {
                                        if let Some(at) = other.as_assignment_target() {
                                            self.check_assign_target(at);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(rest) = &obj.rest {
                        self.check_assign_target(&rest.target);
                    }
                }
                _ => {}
            }
        }
    }

    impl<'a> Visit<'a> for EscapeChecker<'_, 'a> {
        fn visit_export_named_declaration(
            &mut self,
            decl: &oxc_ast::ast::ExportNamedDeclaration<'a>,
        ) {
            if self.reason.is_some() {
                return;
            }
            if self.is_top_level && self.depth == 0 {
                for spec in &decl.specifiers {
                    if !spec.export_kind.is_type() {
                        let local_name = match &spec.local {
                            oxc_ast::ast::ModuleExportName::IdentifierName(id) => Some(id.name.as_str()),
                            oxc_ast::ast::ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
                            oxc_ast::ast::ModuleExportName::StringLiteral(s) => s.value.as_str(),
                        };
                        if local_name == Some(self.var_name) {
                            self.reason = Some(format!(
                                "Re-exported machine \"{}\" may escape to native xstate consumers",
                                self.var_name
                            ));
                            return;
                        }
                    }
                }
            }
            walk::walk_export_named_declaration(self, decl);
        }

        fn visit_export_default_declaration(
            &mut self,
            decl: &oxc_ast::ast::ExportDefaultDeclaration<'a>,
        ) {
            if self.reason.is_some() {
                return;
            }
            walk::walk_export_default_declaration(self, decl);
        }

        fn visit_variable_declarator(&mut self, decl: &oxc_ast::ast::VariableDeclarator<'a>) {
            if self.reason.is_some() {
                return;
            }
            if let BindingPattern::BindingIdentifier(id) = &decl.id {
                if self.depth == 0 && id.name.as_str() == self.var_name {
                    self.decl_count_in_scope += 1;
                    if self.decl_count_in_scope > 1 {
                        self.reason = Some(format!(
                            "Redeclared machine binding \"{}\"",
                            self.var_name
                        ));
                        return;
                    }
                }
                if id.span == self.decl_id_span {
                    if let Some(init) = &decl.init {
                        self.visit_expression(init);
                    }
                    return;
                }
            }
            walk::walk_variable_declarator(self, decl);
        }

        fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
            if self.reason.is_some() {
                return;
            }
            self.check_assign_target(&expr.left);
            if self.reason.is_some() {
                return;
            }
            walk::walk_assignment_expression(self, expr);
        }

        fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
            if self.reason.is_some() {
                return;
            }
            if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument
                && id.name.as_str() == self.var_name && !self.scope.is_shadowed(self.var_name) {
                    self.reason = Some(format!(
                        "Reassigned machine binding \"{}\" may change dynamically",
                        self.var_name
                    ));
                    return;
                }
            walk::walk_update_expression(self, expr);
        }

        fn visit_unary_expression(&mut self, expr: &oxc_ast::ast::UnaryExpression<'a>) {
            if self.reason.is_some() {
                return;
            }
            if expr.operator == UnaryOperator::Delete
                && let Expression::StaticMemberExpression(me) = unwrap_expr(&expr.argument)
                    && let Expression::Identifier(id) = unwrap_expr(&me.object)
                        && id.name.as_str() == self.var_name
                            && !self.scope.is_shadowed(self.var_name)
                        {
                            self.reason = Some(format!(
                                "Mutation of machine \"{}.{}\" is unsupported",
                                self.var_name, me.property.name
                            ));
                            return;
                        }
            walk::walk_unary_expression(self, expr);
        }

        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if self.reason.is_some() {
                return;
            }
            // Reject `varName.id()` method call
            if let Expression::StaticMemberExpression(me) = unwrap_expr(&call.callee)
                && let Expression::Identifier(id) = unwrap_expr(&me.object)
                    && id.name.as_str() == self.var_name && !self.scope.is_shadowed(self.var_name) {
                        let prop = me.property.name.as_str();
                        if UNSUPPORTED_MACHINE_METHODS.contains(&prop) {
                            self.reason = Some(format!(
                                "Dynamic machine method \".{prop}()\" on \"{}\"",
                                self.var_name
                            ));
                        } else {
                            self.reason = Some(format!(
                                "Machine \"{}\" escapes via method call \".{prop}()\"",
                                self.var_name
                            ));
                        }
                        return;
                    }

            // Allowed 1: `createActor(varName, ...)`
            if is_xstate_call(&call.callee, "createActor", self.bindings, &self.scope)
                && let Some(arg0) = call.arguments.first().and_then(|a| a.as_expression())
                    && let Expression::Identifier(id) = unwrap_expr(arg0)
                        && id.name.as_str() == self.var_name
                            && !self.scope.is_shadowed(self.var_name)
                        {
                            self.allowed_ref_spans.insert(id.span);
                        }

            walk::walk_call_expression(self, call);
        }

        fn visit_static_member_expression(
            &mut self,
            me: &oxc_ast::ast::StaticMemberExpression<'a>,
        ) {
            if self.reason.is_some() {
                return;
            }
            if let Expression::Identifier(id) = unwrap_expr(&me.object)
                && id.name.as_str() == self.var_name && !self.scope.is_shadowed(self.var_name) {
                    let prop = me.property.name.as_str();
                    if UNSUPPORTED_MACHINE_METHODS.contains(&prop) {
                        self.reason = Some(format!(
                            "Dynamic machine method \".{prop}()\" on \"{}\"",
                            self.var_name
                        ));
                        return;
                    }
                    if prop == "id" {
                        self.allowed_ref_spans.insert(id.span);
                    }
                }
            walk::walk_static_member_expression(self, me);
        }

        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if self.reason.is_some() {
                return;
            }
            if id.name.as_str() == self.var_name
                && !self.scope.is_shadowed(self.var_name)
                && !self.allowed_ref_spans.contains(&id.span)
            {
                self.reason = Some(format!(
                    "Machine \"{}\" escapes to non-createActor reference",
                    self.var_name
                ));
            }
        }

        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
            if self.reason.is_some() {
                return;
            }
            let mark = self.scope.mark();
            self.depth += 1;
            if let Some(id) = &func.id {
                self.scope.push(id.name.as_str());
            }
            for p in &func.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(rest) = &func.params.rest {
                push_binding_names(&rest.rest.argument, &mut self.scope);
            }
            walk::walk_function(self, func, flags);
            self.depth -= 1;
            self.scope.pop_to(mark);
        }

        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            if self.reason.is_some() {
                return;
            }
            let mark = self.scope.mark();
            self.depth += 1;
            for p in &arrow.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(rest) = &arrow.params.rest {
                push_binding_names(&rest.rest.argument, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.depth -= 1;
            self.scope.pop_to(mark);
        }

        fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
            if self.reason.is_some() {
                return;
            }
            let mark = self.scope.mark();
            self.depth += 1;
            push_stmt_decls(&block.body, &mut self.scope);
            walk::walk_block_statement(self, block);
            self.depth -= 1;
            self.scope.pop_to(mark);
        }

        fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
            if self.reason.is_some() {
                return;
            }
            let mark = self.scope.mark();
            self.depth += 1;
            push_stmt_decls(&body.statements, &mut self.scope);
            walk::walk_function_body(self, body);
            self.depth -= 1;
            self.scope.pop_to(mark);
        }

        fn visit_catch_clause(&mut self, clause: &CatchClause<'a>) {
            if self.reason.is_some() {
                return;
            }
            let mark = self.scope.mark();
            self.depth += 1;
            if let Some(p) = &clause.param {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_catch_clause(self, clause);
            self.depth -= 1;
            self.scope.pop_to(mark);
        }

        fn visit_for_statement(&mut self, stmt: &ForStatement<'a>) {
            if self.reason.is_some() {
                return;
            }
            let mark = self.scope.mark();
            self.depth += 1;
            if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scope);
                }
            }
            walk::walk_for_statement(self, stmt);
            self.depth -= 1;
            self.scope.pop_to(mark);
        }

        fn visit_for_in_statement(&mut self, stmt: &ForInStatement<'a>) {
            if self.reason.is_some() {
                return;
            }
            let mark = self.scope.mark();
            self.depth += 1;
            match &stmt.left {
                ForStatementLeft::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.scope);
                    }
                }
                other => {
                    if let Some(at) = other.as_assignment_target() {
                        self.check_assign_target(at);
                    }
                }
            }
            walk::walk_for_in_statement(self, stmt);
            self.depth -= 1;
            self.scope.pop_to(mark);
        }

        fn visit_for_of_statement(&mut self, stmt: &ForOfStatement<'a>) {
            if self.reason.is_some() {
                return;
            }
            let mark = self.scope.mark();
            self.depth += 1;
            match &stmt.left {
                ForStatementLeft::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.scope);
                    }
                }
                other => {
                    if let Some(at) = other.as_assignment_target() {
                        self.check_assign_target(at);
                    }
                }
            }
            walk::walk_for_of_statement(self, stmt);
            self.depth -= 1;
            self.scope.pop_to(mark);
        }
    }

    let mut checker = EscapeChecker {
        var_name,
        decl_id_span,
        is_top_level,
        bindings,
        scope: ScopeStack::new(),
        allowed_ref_spans: FxHashSet::default(),
        reason: None,
        decl_count_in_scope: 0,
        depth: 0,
    };
    for s in stmts {
        if checker.reason.is_some() {
            break;
        }
        checker.visit_statement(s);
    }
    checker.reason
}

struct SetupVarEntry {
    cfg: SetupConfig,
    is_exported: bool,
    init_span: Span,
}

#[derive(Clone)]
struct VarBindingMeta {
    var_name: String,
    decl_span: Span,
    decl_id_span: Span,
    is_exported: bool,
    scope_id: usize,
}

/// Analyze all static XState v5 machines and matching `createActor(...)` call sites in `ctx.program`.
pub fn analyze_xstate_module(
    ctx: &AdapterContext<'_>,
    bindings: &DetectedXStateBindings,
) -> AnalyzedXStateModule {
    let source = ctx.source;
    let program = ctx.program;
    let mut rejected: Vec<RejectedSite> = Vec::new();
    let mut setup_vars: FxHashMap<String, SetupVarEntry> = FxHashMap::default();
    let empty_scope = ScopeStack::new();

    // 1. Collect top-level `const`/`let`/`var` `s = setup({ ... })` declarations
    for stmt in &program.body {
        let sp = stmt.span();
        if bindings.lib_stmt_spans.contains(&(sp.start, sp.end)) {
            continue;
        }
        let (vd, is_exported) = match stmt {
            Statement::VariableDeclaration(vd) => (vd.as_ref(), false),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::VariableDeclaration(vd) => (vd.as_ref(), true),
                _ => continue,
            },
            _ => continue,
        };
        for decl in &vd.declarations {
            let (BindingPattern::BindingIdentifier(id), Some(init)) = (&decl.id, &decl.init) else {
                continue;
            };
            let u = unwrap_expr(init);
            if let Expression::CallExpression(call) = u
                && is_xstate_call(&call.callee, "setup", bindings, &empty_scope) {
                    let mut cfg = SetupConfig::default();
                    let parse_res = if call.arguments.len() == 1 {
                        match call.arguments[0].as_expression().map(unwrap_expr) {
                            Some(Expression::ObjectExpression(arg0)) => {
                                parse_setup_or_impl_object(
                                    arg0,
                                    source,
                                    bindings,
                                    &empty_scope,
                                    &mut cfg,
                                )
                            }
                            _ => Err(XStateUnsupportedError::new(
                                "setup() argument must be an object literal",
                            )),
                        }
                    } else if call.arguments.len() > 1 {
                        Err(XStateUnsupportedError::new(
                            "setup() expects at most 1 argument",
                        ))
                    } else {
                        Ok(())
                    };
                    match parse_res {
                        Ok(()) => {
                            setup_vars.insert(
                                id.name.as_str().to_string(),
                                SetupVarEntry {
                                    cfg,
                                    is_exported,
                                    init_span: init.span(),
                                },
                            );
                        }
                        Err(err) => {
                            rejected.push(RejectedSite {
                                site: format!("setup:{}", id.name),
                                reason: err.message,
                                span: Some((call.span.start as usize, call.span.end as usize)),
                            });
                        }
                    }
                }
        }
    }

    // 2. Walk AST to find `setup({...}).createMachine(...)`, `setupVar.createMachine(...)`,
    //    and `createMachine(config, impls?)`, running escape checks as each lexical scope closes.
    struct PendingEscapeCheck {
        machine_id: usize,
        var_name: String,
        decl_id_span: Span,
        call_span: Span,
        is_exported: bool,
    }

    struct ScopeEscapeFrame {
        is_top_level: bool,
        is_function_or_top: bool,
        pending: Vec<PendingEscapeCheck>,
    }

    struct MachineFinder<'a, 'b> {
        source: &'a str,
        bindings: &'b DetectedXStateBindings,
        setup_vars: &'b FxHashMap<String, SetupVarEntry>,
        scope: ScopeStack<'a>,
        escape_frames: Vec<ScopeEscapeFrame>,
        /// CallExpression spans directly bound as `var/let/const x = <call>`
        var_binding_by_call: FxHashMap<Span, VarBindingMeta>,
        /// CallExpression spans directly appearing as `arg0` of `createActor(<call>, ...)`
        direct_actor_arg_calls: FxHashSet<Span>,
        /// Track whether current VariableDeclaration is directly exported
        current_vd_exported: bool,
        machines: Vec<AnalyzedMachine>,
        escaped_machine_ids: FxHashSet<usize>,
        machine_by_decl: FxHashMap<Span, usize>,
        machine_by_call: FxHashMap<Span, usize>,
        used_setup_vars: FxHashSet<String>,
        rejected: Vec<RejectedSite>,
        next_id: usize,
    }

    impl<'a> MachineFinder<'a, '_> {
        fn push_escape_frame(&mut self, is_top_level: bool, is_function_or_top: bool) {
            self.escape_frames.push(ScopeEscapeFrame {
                is_top_level,
                is_function_or_top,
                pending: Vec::new(),
            });
        }

        fn pop_and_verify_escape(&mut self, stmts: &[Statement<'a>]) {
            let Some(frame) = self.escape_frames.pop() else {
                return;
            };
            for item in frame.pending {
                if let Some(reason) = check_machine_escape(
                    stmts,
                    frame.is_top_level,
                    &item.var_name,
                    item.decl_id_span,
                    item.is_exported,
                    self.bindings,
                ) {
                    self.escaped_machine_ids.insert(item.machine_id);
                    self.rejected.push(RejectedSite {
                        site: format!("machine:{}", item.var_name),
                        reason,
                        span: Some((item.call_span.start as usize, item.call_span.end as usize)),
                    });
                }
            }
        }

        fn target_frame_idx(&self, kind: VariableDeclarationKind) -> usize {
            if kind == VariableDeclarationKind::Var {
                for (i, f) in self.escape_frames.iter().enumerate().rev() {
                    if f.is_function_or_top {
                        return i;
                    }
                }
                return 0;
            }
            self.escape_frames.len().saturating_sub(1)
        }
    }

    impl<'a> Visit<'a> for MachineFinder<'a, '_> {
        fn visit_export_declaration(&mut self, decl: &oxc_ast::ast::ExportDeclaration<'a>) {
            if let Declaration::VariableDeclaration(vd) = &decl.declaration {
                let prev = self.current_vd_exported;
                self.current_vd_exported = true;
                self.visit_variable_declaration(vd);
                self.current_vd_exported = prev;
                return;
            }
            walk::walk_export_declaration(self, decl);
        }

        fn visit_variable_declaration(&mut self, vd: &oxc_ast::ast::VariableDeclaration<'a>) {
            let scope_id = self.target_frame_idx(vd.kind);
            let is_exported = self.current_vd_exported;
            self.current_vd_exported = false;
            for decl in &vd.declarations {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&decl.id, &decl.init)
                    && let Expression::CallExpression(call) = unwrap_expr(init) {
                        self.var_binding_by_call.insert(
                            call.span,
                            VarBindingMeta {
                                var_name: id.name.as_str().to_string(),
                                decl_span: decl.span,
                                decl_id_span: id.span,
                                is_exported,
                                scope_id,
                            },
                        );
                    }
            }
            walk::walk_variable_declaration(self, vd);
        }

        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            // Record direct `createActor(createMachine(...))` arg0 calls before recursing
            if is_xstate_call(&call.callee, "createActor", self.bindings, &self.scope)
                && let Some(arg0) = call.arguments.first().and_then(|a| a.as_expression())
                    && let Expression::CallExpression(inner_call) = unwrap_expr(arg0) {
                        self.direct_actor_arg_calls.insert(inner_call.span);
                    }

            let mut matched = false;
            let mut setup_cfg: Option<SetupConfig> = None;
            let mut setup_var_name: Option<String> = None;
            let mut config_arg: Option<&Expression<'a>> = None;
            let mut impl_arg: Option<&Expression<'a>> = None;

            // Case A: `setup({...}).createMachine(config)` or `setupVar.createMachine(config)`
            // (Checked BEFORE Case B so a top-level `setup(...)` binding is never shadowed by a namespace check.)
            if let Expression::StaticMemberExpression(me) = unwrap_expr(&call.callee)
                && !me.optional && me.property.name.as_str() == "createMachine" {
                    let recv = unwrap_expr(&me.object);
                    if let Expression::CallExpression(setup_call) = recv {
                        if is_xstate_call(&setup_call.callee, "setup", self.bindings, &self.scope) {
                            matched = true;
                            config_arg = call.arguments.first().and_then(|a| a.as_expression());
                            let mut cfg = SetupConfig::default();
                            let parse_res = if setup_call.arguments.len() == 1 {
                                match setup_call.arguments[0].as_expression().map(unwrap_expr) {
                                    Some(Expression::ObjectExpression(s_arg)) => {
                                        parse_setup_or_impl_object(
                                            s_arg,
                                            self.source,
                                            self.bindings,
                                            &self.scope,
                                            &mut cfg,
                                        )
                                    }
                                    _ => Err(XStateUnsupportedError::new(
                                        "setup() argument must be an object literal",
                                    )),
                                }
                            } else if setup_call.arguments.len() > 1 {
                                Err(XStateUnsupportedError::new(
                                    "setup() expects at most 1 argument",
                                ))
                            } else {
                                Ok(())
                            };
                            match parse_res {
                                Ok(()) => setup_cfg = Some(cfg),
                                Err(err) => {
                                    self.rejected.push(RejectedSite {
                                        site: "setup().createMachine".to_string(),
                                        reason: err.message,
                                        span: Some((
                                            call.span.start as usize,
                                            call.span.end as usize,
                                        )),
                                    });
                                    return;
                                }
                            }
                        }
                    } else if let Expression::Identifier(id) = recv {
                        let name = id.name.as_str();
                        if !self.scope.is_shadowed(name)
                            && let Some(entry) = self.setup_vars.get(name) {
                                matched = true;
                                config_arg = call.arguments.first().and_then(|a| a.as_expression());
                                setup_cfg = Some(entry.cfg.clone());
                                setup_var_name = Some(name.to_string());
                            }
                    }
                }
            // Case B: `createMachine(config, impls?)`
            if !matched && is_xstate_call(&call.callee, "createMachine", self.bindings, &self.scope)
            {
                matched = true;
                config_arg = call.arguments.first().and_then(|a| a.as_expression());
                impl_arg = call.arguments.get(1).and_then(|a| a.as_expression());
            }

            if matched {
                let meta = self.var_binding_by_call.get(&call.span).cloned();
                let site_name = match &meta {
                    Some(m) => format!("machine:{}", m.var_name),
                    None => format!("machine#{}", self.next_id),
                };

                let result: Result<MachineIr, XStateUnsupportedError> = (|| {
                    let cfg_arg = config_arg.ok_or_else(|| {
                        XStateUnsupportedError::new("createMachine() missing config argument")
                    })?;
                    if meta.is_none() && !self.direct_actor_arg_calls.contains(&call.span) {
                        return Err(XStateUnsupportedError::new(
                            "Inline machine escapes non-createActor position",
                        ));
                    }

                    parse_machine_config_call(
                        cfg_arg,
                        impl_arg,
                        setup_cfg.as_ref(),
                        meta.as_ref()
                            .map(|m| m.var_name.clone())
                            .unwrap_or_else(|| format!("__anon_{}", self.next_id)),
                        self.source,
                        self.bindings,
                        &self.scope,
                    )
                })();

                match result {
                    Ok(ir) => {
                        let mid = self.next_id;
                        self.next_id += 1;
                        if let Some(m) = &meta {
                            self.machine_by_decl.insert(m.decl_span, mid);
                            if let Some(frame) = self.escape_frames.get_mut(m.scope_id) {
                                frame.pending.push(PendingEscapeCheck {
                                    machine_id: mid,
                                    var_name: m.var_name.clone(),
                                    decl_id_span: m.decl_id_span,
                                    call_span: call.span,
                                    is_exported: m.is_exported,
                                });
                            }
                        }
                        self.machine_by_call.insert(call.span, mid);
                        if let Some(sv) = &setup_var_name {
                            self.used_setup_vars.insert(sv.clone());
                        }
                        self.machines.push(AnalyzedMachine {
                            id: mid,
                            call_span: call.span,
                            var_name: meta.as_ref().map(|m| m.var_name.clone()),
                            decl_span: meta.as_ref().map(|m| m.decl_span),
                            setup_var_name,
                            ir,
                        });
                    }
                    Err(err) => {
                        self.rejected.push(RejectedSite {
                            site: site_name,
                            reason: err.message,
                            span: Some((call.span.start as usize, call.span.end as usize)),
                        });
                    }
                }
                return;
            }

            walk::walk_call_expression(self, call);
        }

        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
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
            walk::walk_function(self, func, flags);
            self.scope.pop_to(mark);
        }

        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            let mark = self.scope.mark();
            for p in &arrow.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(rest) = &arrow.params.rest {
                push_binding_names(&rest.rest.argument, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.scope.pop_to(mark);
        }

        fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
            let mark = self.scope.mark();
            push_stmt_decls(&body.statements, &mut self.scope);
            self.push_escape_frame(false, true);
            walk::walk_function_body(self, body);
            self.pop_and_verify_escape(&body.statements);
            self.scope.pop_to(mark);
        }

        fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decls(&block.body, &mut self.scope);
            self.push_escape_frame(false, false);
            walk::walk_block_statement(self, block);
            self.pop_and_verify_escape(&block.body);
            self.scope.pop_to(mark);
        }

        fn visit_catch_clause(&mut self, clause: &CatchClause<'a>) {
            let mark = self.scope.mark();
            if let Some(p) = &clause.param {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_catch_clause(self, clause);
            self.scope.pop_to(mark);
        }

        fn visit_for_statement(&mut self, stmt: &ForStatement<'a>) {
            let mark = self.scope.mark();
            if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scope);
                }
            }
            walk::walk_for_statement(self, stmt);
            self.scope.pop_to(mark);
        }

        fn visit_for_in_statement(&mut self, stmt: &ForInStatement<'a>) {
            let mark = self.scope.mark();
            if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scope);
                }
            }
            walk::walk_for_in_statement(self, stmt);
            self.scope.pop_to(mark);
        }

        fn visit_for_of_statement(&mut self, stmt: &ForOfStatement<'a>) {
            let mark = self.scope.mark();
            if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scope);
                }
            }
            walk::walk_for_of_statement(self, stmt);
            self.scope.pop_to(mark);
        }
    }

    let mut finder = MachineFinder {
        source,
        bindings,
        setup_vars: &setup_vars,
        scope: ScopeStack::new(),
        escape_frames: Vec::new(),
        var_binding_by_call: FxHashMap::default(),
        direct_actor_arg_calls: FxHashSet::default(),
        current_vd_exported: false,
        machines: Vec::new(),
        escaped_machine_ids: FxHashSet::default(),
        machine_by_decl: FxHashMap::default(),
        machine_by_call: FxHashMap::default(),
        used_setup_vars: FxHashSet::default(),
        rejected,
        next_id: 0,
    };

    finder.push_escape_frame(true, true);
    for stmt in &program.body {
        let sp = stmt.span();
        if bindings.lib_stmt_spans.contains(&(sp.start, sp.end)) {
            continue;
        }
        finder.visit_statement(stmt);
    }
    finder.pop_and_verify_escape(&program.body);

    let escaped = finder.escaped_machine_ids;
    let machines: Vec<AnalyzedMachine> = finder
        .machines
        .into_iter()
        .filter(|m| !escaped.contains(&m.id))
        .collect();
    let live_ids: FxHashSet<usize> = machines.iter().map(|m| m.id).collect();
    let machine_by_decl: FxHashMap<Span, usize> = finder
        .machine_by_decl
        .into_iter()
        .filter(|(_, id)| live_ids.contains(id))
        .collect();
    let machine_by_call: FxHashMap<Span, usize> = finder
        .machine_by_call
        .into_iter()
        .filter(|(_, id)| live_ids.contains(id))
        .collect();
    let used_setup_vars = finder.used_setup_vars;
    let mut rejected = finder.rejected;

    // 3. Find `createActor(machine, options?)` calls targeting lexically resolved compiled machines
    struct ActorFinder<'a, 'b> {
        bindings: &'b DetectedXStateBindings,
        machines: &'b [AnalyzedMachine],
        machine_by_decl: &'b FxHashMap<Span, usize>,
        machine_by_call: &'b FxHashMap<Span, usize>,
        scope: ScopeStack<'a>,
        /// Stack of lexical binding frames: name -> exact `Span` of the declaring AST node.
        lexical_frames: Vec<FxHashMap<&'a str, Span>>,
        actor_calls: Vec<AnalyzedActorCall>,
        tainted_machine_ids: FxHashSet<usize>,
        rejected: Vec<RejectedSite>,
    }

    impl<'a> ActorFinder<'a, '_> {
        fn push_stmts_frame(&mut self, stmts: &[Statement<'a>]) {
            let mut frame: FxHashMap<&'a str, Span> = FxHashMap::default();
            for s in stmts {
                match s {
                    Statement::VariableDeclaration(vd) => {
                        for d in &vd.declarations {
                            if let BindingPattern::BindingIdentifier(id) = &d.id {
                                frame.insert(id.name.as_str(), d.span);
                            }
                        }
                    }
                    Statement::ExportDeclaration(exp) => match &exp.declaration {
                        Declaration::VariableDeclaration(vd) => {
                            for d in &vd.declarations {
                                if let BindingPattern::BindingIdentifier(id) = &d.id {
                                    frame.insert(id.name.as_str(), d.span);
                                }
                            }
                        }
                        Declaration::FunctionDeclaration(f) => {
                            if let Some(id) = &f.id {
                                frame.insert(id.name.as_str(), f.span);
                            }
                        }
                        Declaration::ClassDeclaration(c) => {
                            if let Some(id) = &c.id {
                                frame.insert(id.name.as_str(), c.span);
                            }
                        }
                        _ => {}
                    },
                    Statement::FunctionDeclaration(f) => {
                        if let Some(id) = &f.id {
                            frame.insert(id.name.as_str(), f.span);
                        }
                    }
                    Statement::ClassDeclaration(c) => {
                        if let Some(id) = &c.id {
                            frame.insert(id.name.as_str(), c.span);
                        }
                    }
                    _ => {}
                }
            }
            self.lexical_frames.push(frame);
        }

        fn push_params_frame(
            &mut self,
            params: &oxc_ast::ast::FormalParameters<'a>,
            fn_id: Option<&oxc_ast::ast::BindingIdentifier<'a>>,
        ) {
            let mut frame: FxHashMap<&'a str, Span> = FxHashMap::default();
            if let Some(id) = fn_id {
                frame.insert(id.name.as_str(), id.span);
            }
            fn add_pat<'a>(pat: &BindingPattern<'a>, frame: &mut FxHashMap<&'a str, Span>) {
                match pat {
                    BindingPattern::BindingIdentifier(id) => {
                        frame.insert(id.name.as_str(), id.span);
                    }
                    BindingPattern::ObjectPattern(obj) => {
                        for p in &obj.properties {
                            add_pat(&p.value, frame);
                        }
                        if let Some(r) = &obj.rest {
                            add_pat(&r.argument, frame);
                        }
                    }
                    BindingPattern::ArrayPattern(arr) => {
                        for el in &arr.elements {
                            if let Some(bp) = el.as_binding_pattern() {
                                add_pat(bp, frame);
                            }
                        }
                        if let Some(r) = &arr.rest {
                            add_pat(&r.argument, frame);
                        }
                    }
                    BindingPattern::AssignmentPattern(a) => add_pat(&a.left, frame),
                }
            }
            for p in &params.items {
                add_pat(&p.pattern, &mut frame);
            }
            if let Some(rest) = &params.rest {
                add_pat(&rest.rest.argument, &mut frame);
            }
            self.lexical_frames.push(frame);
        }

        fn resolve_decl(&self, name: &str) -> Option<Span> {
            for frame in self.lexical_frames.iter().rev() {
                if let Some(&sp) = frame.get(name) {
                    return Some(sp);
                }
            }
            None
        }
    }

    impl<'a> Visit<'a> for ActorFinder<'a, '_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if is_xstate_call(&call.callee, "createActor", self.bindings, &self.scope) {
                let arg0 = call
                    .arguments
                    .first()
                    .and_then(|a| a.as_expression())
                    .map(unwrap_expr);
                let arg1 = call
                    .arguments
                    .get(1)
                    .and_then(|a| a.as_expression())
                    .map(unwrap_expr);

                let matched_id: Option<usize> = match arg0 {
                    Some(Expression::Identifier(id)) => self
                        .resolve_decl(id.name.as_str())
                        .and_then(|decl_sp| self.machine_by_decl.get(&decl_sp).copied()),
                    Some(Expression::CallExpression(inner_call)) => {
                        self.machine_by_call.get(&inner_call.span).copied()
                    }
                    _ => None,
                };

                if let Some(mid) = matched_id {
                    let mut opts_ok = true;
                    let mut bad_reason = String::new();
                    if let Some(a1) = arg1
                        && !is_undefined_expr(a1) {
                            if let Expression::ObjectExpression(obj) = a1 {
                                for prop in &obj.properties {
                                    let ObjectPropertyKind::ObjectProperty(op) = prop else {
                                        opts_ok = false;
                                        bad_reason =
                                            "Spread/dynamic property in createActor options is unsupported"
                                                .to_string();
                                        break;
                                    };
                                    if op.key.is_expression() {
                                        opts_ok = false;
                                        bad_reason =
                                            "Spread/dynamic property in createActor options is unsupported"
                                                .to_string();
                                        break;
                                    }
                                    let k = get_prop_key_name(&op.key);
                                    if k.as_deref() != Some("input") {
                                        opts_ok = false;
                                        bad_reason = format!(
                                            "Unsupported createActor option \"{}\"",
                                            k.as_deref().unwrap_or("?")
                                        );
                                        break;
                                    }
                                }
                            } else {
                                opts_ok = false;
                                bad_reason =
                                    "Dynamic createActor options object is unsupported".to_string();
                            }
                        }

                    if !opts_ok {
                        let m_label = self
                            .machines
                            .get(mid)
                            .and_then(|m| m.var_name.as_deref())
                            .unwrap_or("inline");
                        self.rejected.push(RejectedSite {
                            site: format!("createActor:{m_label}"),
                            reason: bad_reason,
                            span: Some((call.span.start as usize, call.span.end as usize)),
                        });
                        self.tainted_machine_ids.insert(mid);
                    } else {
                        self.actor_calls.push(AnalyzedActorCall {
                            call_span: call.span,
                            callee_span: call.callee.span(),
                            machine_id: mid,
                        });
                    }
                }
            }

            walk::walk_call_expression(self, call);
        }

        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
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
            self.push_params_frame(&func.params, func.id.as_ref());
            walk::walk_function(self, func, flags);
            self.lexical_frames.pop();
            self.scope.pop_to(mark);
        }

        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            let mark = self.scope.mark();
            for p in &arrow.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(rest) = &arrow.params.rest {
                push_binding_names(&rest.rest.argument, &mut self.scope);
            }
            self.push_params_frame(&arrow.params, None);
            walk::walk_arrow_function_expression(self, arrow);
            self.lexical_frames.pop();
            self.scope.pop_to(mark);
        }

        fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
            let mark = self.scope.mark();
            push_stmt_decls(&body.statements, &mut self.scope);
            self.push_stmts_frame(&body.statements);
            walk::walk_function_body(self, body);
            self.lexical_frames.pop();
            self.scope.pop_to(mark);
        }

        fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decls(&block.body, &mut self.scope);
            self.push_stmts_frame(&block.body);
            walk::walk_block_statement(self, block);
            self.lexical_frames.pop();
            self.scope.pop_to(mark);
        }
    }

    let mut actor_finder = ActorFinder {
        bindings,
        machines: &machines,
        machine_by_decl: &machine_by_decl,
        machine_by_call: &machine_by_call,
        scope: ScopeStack::new(),
        lexical_frames: Vec::new(),
        actor_calls: Vec::new(),
        tainted_machine_ids: FxHashSet::default(),
        rejected: Vec::new(),
    };
    actor_finder.push_stmts_frame(&program.body);
    for stmt in &program.body {
        let sp = stmt.span();
        if bindings.lib_stmt_spans.contains(&(sp.start, sp.end)) {
            continue;
        }
        actor_finder.visit_statement(stmt);
    }
    actor_finder.lexical_frames.pop();

    rejected.extend(actor_finder.rejected);
    let tainted = actor_finder.tainted_machine_ids;
    let raw_actors = actor_finder.actor_calls;

    let final_machines: Vec<AnalyzedMachine> = machines
        .into_iter()
        .filter(|m| !tainted.contains(&m.id))
        .collect();
    let final_ids: FxHashSet<usize> = final_machines.iter().map(|m| m.id).collect();
    let final_actors: Vec<AnalyzedActorCall> = raw_actors
        .into_iter()
        .filter(|a| final_ids.contains(&a.machine_id))
        .collect();

    // 4. Identify non-exported `setup(...)` bindings whose ONLY references are inside compiled `.createMachine()` calls
    let compiled_call_spans: Vec<Span> = final_machines.iter().map(|m| m.call_span).collect();
    let mut dead_setup_init_spans = Vec::new();
    for name in &used_setup_vars {
        let Some(entry) = setup_vars.get(name) else {
            continue;
        };
        if entry.is_exported {
            continue;
        }
        if count_outside_refs(program, &bindings.lib_stmt_spans, name, &compiled_call_spans) == 0 {
            dead_setup_init_spans.push(entry.init_span);
        }
    }

    AnalyzedXStateModule {
        machines: final_machines,
        actor_calls: final_actors,
        rejected,
        dead_setup_init_spans,
    }
}

fn count_outside_refs<'a>(
    program: &Program<'a>,
    lib_stmt_spans: &FxHashSet<(u32, u32)>,
    var_name: &str,
    skip_spans: &[Span],
) -> usize {
    struct RefCounter<'b, 'a> {
        var_name: &'b str,
        skip_spans: &'b [Span],
        scope: ScopeStack<'a>,
        count: usize,
    }
    impl<'a> Visit<'a> for RefCounter<'_, 'a> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name.as_str() == self.var_name && !self.scope.is_shadowed(self.var_name) {
                let inside_skip = self
                    .skip_spans
                    .iter()
                    .any(|sp| id.span.start >= sp.start && id.span.end <= sp.end);
                if !inside_skip {
                    self.count += 1;
                }
            }
        }
        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
            let mark = self.scope.mark();
            if let Some(id) = &func.id {
                self.scope.push(id.name.as_str());
            }
            for p in &func.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_function(self, func, flags);
            self.scope.pop_to(mark);
        }
        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            let mark = self.scope.mark();
            for p in &arrow.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.scope.pop_to(mark);
        }
        fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decls(&block.body, &mut self.scope);
            walk::walk_block_statement(self, block);
            self.scope.pop_to(mark);
        }
    }

    let mut counter = RefCounter {
        var_name,
        skip_spans,
        scope: ScopeStack::new(),
        count: 0,
    };
    for stmt in &program.body {
        let sp = stmt.span();
        if lib_stmt_spans.contains(&(sp.start, sp.end)) {
            continue;
        }
        counter.visit_statement(stmt);
    }
    counter.count
}
