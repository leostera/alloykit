//! Oxc AST fingerprinting, pre-normalization, and static analyzer for `alloyc-adapter-trpc`.

use crate::ir::{
    collect_top_level_router_keys, compose_procedure_stages, flatten_router_tree, ByteSpan,
    IsDevSetting, ProcedureKind, ProcedureStageIr, RouterEntry, RouterTreeNode, TrpcRouterIr,
    TrpcUnsupportedError,
};
use alloyc_adapter::AdapterContext;
use alloyc_mir::{push_binding_names, ScopeStack, TextEdit};
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, AssignmentTargetMaybeDefault, AssignmentTargetProperty,
    BindingPattern, CallExpression, Declaration, ExportDefaultDeclarationKind, Expression,
    ForStatementInit, ForStatementLeft, ImportDeclarationSpecifier, ModuleExportName,
    ObjectExpression, ObjectMethodKind, ObjectMethodProperty, ObjectProperty, ObjectPropertyKind,
    PropertyKey, Statement, UnaryOperator, UpdateExpression, VariableDeclaration,
    VariableDeclarationKind, VariableDeclarator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

/// Detected `@trpc/server` bindings recovered from ESM imports, SourceMap V3 provenance,
/// or zero-provenance structural AST fingerprinting.
#[derive(Debug, Default, Clone)]
pub struct TrpcImports {
    pub init_trpc_names: FxHashSet<String>,
    pub trpc_error_names: FxHashSet<String>,
    pub fetch_handler_names: FxHashSet<String>,
    pub trpc_namespaces: FxHashSet<String>,
    pub import_stmt_spans: Vec<ByteSpan>,
    pub lib_stmt_spans: FxHashSet<ByteSpan>,
}

impl TrpcImports {
    pub fn is_empty(&self) -> bool {
        self.init_trpc_names.is_empty()
            && self.fetch_handler_names.is_empty()
            && self.trpc_namespaces.is_empty()
    }
}

/// A hoisted module-init binding preserving once-only evaluation and zero TDZ.
#[derive(Debug, Clone)]
pub struct HoistedTrpcDecl {
    pub var_name: String,
    pub expr_src: String,
    pub insert_at: usize,
}

/// A compiled `fetchRequestHandler(...)` call site.
#[derive(Debug, Clone)]
pub struct CompiledFetchConsumer {
    pub call_span: ByteSpan,
    pub router_var_name: String,
    pub router_ir: TrpcRouterIr,
    pub opts_without_router_src: String,
}

/// A compiled `createCallerFactory(router)` call site.
#[derive(Debug, Clone)]
pub struct CompiledCallerConsumer {
    pub call_span: ByteSpan,
    pub router_var_name: String,
    pub router_ir: TrpcRouterIr,
}

/// A compiled tRPC consumer site (`fetchRequestHandler` or `createCallerFactory`).
#[derive(Debug, Clone)]
pub enum CompiledTrpcConsumer {
    Fetch(CompiledFetchConsumer),
    Caller(CompiledCallerConsumer),
}

impl CompiledTrpcConsumer {
    pub fn router_var_name(&self) -> &str {
        match self {
            Self::Fetch(f) => &f.router_var_name,
            Self::Caller(c) => &c.router_var_name,
        }
    }
}

/// A compiled router entry in deterministic order.
#[derive(Debug, Clone)]
pub struct CompiledRouterEntry {
    pub var_name: String,
    pub ir: TrpcRouterIr,
    pub span: Option<ByteSpan>,
}

/// Full static analysis output for a bundle/module.
#[derive(Debug, Default)]
pub struct AnalyzedTrpcModule {
    pub routers: Vec<CompiledRouterEntry>,
    pub consumers: Vec<CompiledTrpcConsumer>,
    pub hoisted_decls: Vec<HoistedTrpcDecl>,
    pub t_stmt_spans: Vec<ByteSpan>,
    pub import_stmt_spans: Vec<ByteSpan>,
    pub trpc_error_ref_ranges: Vec<ByteSpan>,
    pub can_strip_trpc: bool,
    pub unsupported: Option<TrpcUnsupportedError>,
}

/// Quick check for whether a module specifier belongs to `@trpc/server`.
pub fn is_trpc_module_specifier(spec: &str) -> bool {
    spec == "@trpc/server" || spec.starts_with("@trpc/server/")
}

/// Quick pre-scan to avoid AST work on bundles with zero tRPC signals.
pub fn has_trpc_signal(source: &str) -> bool {
    source.contains("@trpc/server")
        || source.contains("initTRPC")
        || source.contains("fetchRequestHandler")
        || (source.contains("TRPCError")
            && (source.contains(".procedure") || source.contains("isBatchCall")))
}

/// Split top-level multi-declarator `var`/`const`/`let` statements touching tRPC constructs
/// into individual top-level statements so minified bundles preserve exact evaluation order
/// and clean per-statement dead-code deletion.
pub fn compute_pre_normalize_edits(ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
    if !has_trpc_signal(ctx.source) {
        return Vec::new();
    }
    let mut edits = Vec::new();
    for stmt in &ctx.program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if vd.declarations.len() <= 1 {
            continue;
        }
        let sp = vd.span;
        let text = &ctx.source[sp.start as usize..sp.end as usize];
        if !stmt_has_trpc_hint(text) {
            continue;
        }
        let kw = match vd.kind {
            VariableDeclarationKind::Const => "const",
            VariableDeclarationKind::Let => "let",
            VariableDeclarationKind::Var => "var",
            VariableDeclarationKind::Using => "using",
            VariableDeclarationKind::AwaitUsing => "await using",
        };
        let mut split_stmts = Vec::with_capacity(vd.declarations.len());
        for d in &vd.declarations {
            let dsp = d.span;
            let dtext = &ctx.source[dsp.start as usize..dsp.end as usize];
            split_stmts.push(format!("{kw} {dtext};"));
        }
        edits.push(TextEdit::new(
            sp.start as usize,
            sp.end as usize,
            split_stmts.join("\n"),
        ));
    }
    edits
}

fn stmt_has_trpc_hint(text: &str) -> bool {
    text.contains("initTRPC")
        || text.contains("TRPCError")
        || text.contains("fetchRequestHandler")
        || text.contains("@trpc/server")
        || text.contains(".router(")
        || text.contains(".procedure")
        || text.contains(".mergeRouters(")
        || text.contains(".middleware(")
        || text.contains("createCallerFactory")
        || text.contains(".create(")
        || text.contains(".query(")
        || text.contains(".mutation(")
        || text.contains("endpoint:")
}

/// Detect `@trpc/server` bindings via ESM imports, SourceMap V3 provenance, and AST fingerprinting.
pub fn detect_trpc_bindings(ctx: &AdapterContext<'_>) -> TrpcImports {
    let mut imports = TrpcImports::default();
    let has_cross_chunk_trpc = ctx
        .provenance
        .is_some_and(|p| p.imports_package("@trpc/server"));
    if !has_cross_chunk_trpc && !has_trpc_signal(ctx.source) {
        return imports;
    }
    if let Some(prov) = ctx.provenance {
        for (local, origin) in &prov.cross_chunk_imports().symbols {
            if !is_trpc_module_specifier(&origin.package) {
                continue;
            }
            if origin.is_namespace {
                imports.trpc_namespaces.insert(local.clone());
            } else {
                match origin.original_name.as_deref() {
                    Some("initTRPC") => { imports.init_trpc_names.insert(local.clone()); }
                    Some("TRPCError") => { imports.trpc_error_names.insert(local.clone()); }
                    Some("fetchRequestHandler") => {
                        imports.fetch_handler_names.insert(local.clone());
                    }
                    _ => {}
                }
            }
        }
        for (ns_name, ns) in &prov.cross_chunk_imports().namespaces {
            if ns.sole_package.as_deref().is_some_and(is_trpc_module_specifier) {
                imports.trpc_namespaces.insert(ns_name.clone());
            }
        }
    }

    let mut top_level_inits: FxHashMap<&str, &Expression<'_>> = FxHashMap::default();

    for stmt in &ctx.program.body {
        let sp = stmt.span();
        let stmt_span = ByteSpan::new(sp.start as usize, sp.end as usize);
        let stmt_text = &ctx.source[stmt_span.start..stmt_span.end];

        if let Some(prov) = ctx.provenance {
            let pkg = prov.pkg_at(stmt_span.start);
            if is_trpc_module_specifier(pkg) {
                imports.lib_stmt_spans.insert(stmt_span);
            }
        }

        if is_bundler_export_helper_stmt(stmt_text) {
            imports.lib_stmt_spans.insert(stmt_span);
        }

        match stmt {
            Statement::ImportDeclaration(imp) => {
                if let Some(spec) = imp.source.value.as_str()
                    && is_trpc_module_specifier(spec) {
                        imports.import_stmt_spans.push(stmt_span);
                        if let Some(specs) = &imp.specifiers {
                            collect_esm_trpc_specifiers(specs, &mut imports);
                        }
                    }
            }
            Statement::VariableDeclaration(vd) => {
                inspect_top_level_var_decl(vd, stmt_span, ctx, &mut imports, &mut top_level_inits);
            }
            Statement::FunctionDeclaration(func) => {
                if let Some(id) = &func.id {
                    let name = id.name.as_str();
                    check_provenance_symbol(ctx, id.span.start as usize, name, &mut imports);
                    if looks_like_fetch_handler_decl(stmt_text) {
                        imports.fetch_handler_names.insert(name.to_string());
                        imports.lib_stmt_spans.insert(stmt_span);
                    }
                }
            }
            Statement::ClassDeclaration(cls) => {
                if let Some(id) = &cls.id {
                    let name = id.name.as_str();
                    check_provenance_symbol(ctx, id.span.start as usize, name, &mut imports);
                    if looks_like_trpc_error_class(stmt_text) {
                        imports.trpc_error_names.insert(name.to_string());
                        imports.lib_stmt_spans.insert(stmt_span);
                    }
                }
            }
            _ => {}
        }
    }

    // Usage-based structural fingerprinting (catches minified/unmapped initTRPC & fetchRequestHandler)
    let mut usage = UsageFingerprintVisitor {
        source: ctx.source,
        scope: ScopeStack::new(),
        t_instance_candidates: FxHashSet::default(),
        fetch_candidates: FxHashSet::default(),
    };
    usage.visit_program(ctx.program);

    for fn_name in usage.fetch_candidates {
        imports.fetch_handler_names.insert(fn_name);
    }
    for t_var in usage.t_instance_candidates {
        if let Some(init_expr) = top_level_inits.get(t_var.as_str())
            && let Some(root_ident) = root_callee_chain_ident(init_expr) {
                imports.init_trpc_names.insert(root_ident.to_string());
            }
    }

    imports
}

fn collect_esm_trpc_specifiers(
    specs: &[ImportDeclarationSpecifier<'_>],
    imports: &mut TrpcImports,
) {
    for spec in specs {
        match spec {
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                imports.trpc_namespaces.insert(ns.local.name.as_str().to_string());
            }
            ImportDeclarationSpecifier::ImportSpecifier(named) => {
                let imported = match &named.imported {
                    ModuleExportName::IdentifierName(id) => Some(id.name.as_str()),
                    ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
                    ModuleExportName::StringLiteral(s) => s.value.as_str(),
                };
                let local = named.local.name.as_str().to_string();
                match imported {
                    Some("initTRPC") => {
                        imports.init_trpc_names.insert(local);
                    }
                    Some("TRPCError") => {
                        imports.trpc_error_names.insert(local);
                    }
                    Some("fetchRequestHandler") => {
                        imports.fetch_handler_names.insert(local);
                    }
                    _ => {}
                }
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {}
        }
    }
}

fn inspect_top_level_var_decl<'a>(
    vd: &'a VariableDeclaration<'a>,
    stmt_span: ByteSpan,
    ctx: &AdapterContext<'a>,
    imports: &mut TrpcImports,
    top_level_inits: &mut FxHashMap<&'a str, &'a Expression<'a>>,
) {
    for decl in &vd.declarations {
        let BindingPattern::BindingIdentifier(id) = &decl.id else {
            continue;
        };
        let name = id.name.as_str();
        check_provenance_symbol(ctx, id.span.start as usize, name, imports);
        let Some(init) = &decl.init else {
            continue;
        };
        top_level_inits.insert(name, init);
        let dsp = decl.span;
        let dtext = &ctx.source[dsp.start as usize..dsp.end as usize];

        if looks_like_init_trpc_decl(dtext) {
            imports.init_trpc_names.insert(name.to_string());
            imports.lib_stmt_spans.insert(stmt_span);
        } else if looks_like_trpc_error_class(dtext) {
            imports.trpc_error_names.insert(name.to_string());
            imports.lib_stmt_spans.insert(stmt_span);
        } else if looks_like_fetch_handler_decl(dtext) {
            imports.fetch_handler_names.insert(name.to_string());
            imports.lib_stmt_spans.insert(stmt_span);
        }
    }
}

fn check_provenance_symbol(
    ctx: &AdapterContext<'_>,
    offset: usize,
    local_name: &str,
    imports: &mut TrpcImports,
) {
    let Some(prov) = ctx.provenance else {
        return;
    };
    let Some((pkg, orig_opt)) = prov.lookup_symbol(offset) else {
        return;
    };
    if !is_trpc_module_specifier(pkg) {
        return;
    }
    let sym = orig_opt.unwrap_or(local_name);
    match sym {
        "initTRPC" => {
            imports.init_trpc_names.insert(local_name.to_string());
        }
        "TRPCError" => {
            imports.trpc_error_names.insert(local_name.to_string());
        }
        "fetchRequestHandler" => {
            imports.fetch_handler_names.insert(local_name.to_string());
        }
        _ => {}
    }
}

fn looks_like_init_trpc_decl(text: &str) -> bool {
    text.contains("You're trying to use @trpc/server")
        && (text.contains("mergeRouters")
            || text.contains("createCallerFactory")
            || text.contains("procedure:"))
}

fn looks_like_trpc_error_class(text: &str) -> bool {
    (text.contains("\"TRPCError\"")
        || text.contains("'TRPCError'")
        || text.contains("`TRPCError`"))
        && text.contains("this.code")
        && text.contains("extends")
}

fn looks_like_fetch_handler_decl(text: &str) -> bool {
    text.contains("new Headers")
        && text.contains("createContext")
        && text.contains("responseMeta")
        && text.contains(".endpoint")
}

fn is_bundler_export_helper_stmt(text: &str) -> bool {
    let t = text.trim();
    t.contains("__export(") || (t.starts_with("init_") && t.ends_with("();"))
}

fn root_callee_chain_ident<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
    let mut cur = unwrap_wrappers(expr);
    loop {
        match cur {
            Expression::CallExpression(call) => cur = unwrap_wrappers(&call.callee),
            Expression::StaticMemberExpression(me) => cur = unwrap_wrappers(&me.object),
            Expression::Identifier(id) => return Some(id.name.as_str()),
            _ => return None,
        }
    }
}

struct UsageFingerprintVisitor<'a> {
    source: &'a str,
    scope: ScopeStack<'a>,
    t_instance_candidates: FxHashSet<String>,
    fetch_candidates: FxHashSet<String>,
}

impl<'a> Visit<'a> for UsageFingerprintVisitor<'a> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        push_function_params(&func.params, &mut self.scope);
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        push_function_params(&arrow.params, &mut self.scope);
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_block_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let callee = unwrap_wrappers(&call.callee);

        // Pattern A: `t.router({ ... .procedure ... })` or `t.createCallerFactory(...)`
        if let Expression::StaticMemberExpression(me) = callee
            && let Expression::Identifier(obj_id) = unwrap_wrappers(&me.object) {
                let obj_name = obj_id.name.as_str();
                if !self.scope.is_shadowed(obj_name) {
                    let prop = me.property.name.as_str();
                    if prop == "router" && call.arguments.len() == 1 {
                        if let Some(Expression::ObjectExpression(obj)) =
                            call.arguments[0].as_expression().map(unwrap_wrappers)
                        {
                            let sp = obj.span;
                            let arg_text = &self.source[sp.start as usize..sp.end as usize];
                            if arg_text.contains(".procedure") {
                                self.t_instance_candidates.insert(obj_name.to_string());
                            }
                        }
                    } else if prop == "createCallerFactory" && call.arguments.len() == 1 {
                        self.t_instance_candidates.insert(obj_name.to_string());
                    }
                }
            }

        // Pattern B: `fetchRequestHandler({ endpoint, req, router, ... })`
        if let Expression::Identifier(fn_id) = callee {
            let fn_name = fn_id.name.as_str();
            if !self.scope.is_shadowed(fn_name) && call.arguments.len() == 1
                && let Some(Expression::ObjectExpression(obj)) =
                    call.arguments[0].as_expression().map(unwrap_wrappers)
                    && has_fetch_handler_keys(obj) {
                        self.fetch_candidates.insert(fn_name.to_string());
                    }
        }

        walk::walk_call_expression(self, call);
    }
}

fn has_fetch_handler_keys(obj: &ObjectExpression<'_>) -> bool {
    let mut has_endpoint = false;
    let mut has_req = false;
    let mut has_router = false;
    for prop in &obj.properties {
        if let ObjectPropertyKind::ObjectProperty(p) = prop
            && let Some(key) = get_property_key_name(&p.key) {
                match key.as_str() {
                    "endpoint" => has_endpoint = true,
                    "req" => has_req = true,
                    "router" => has_router = true,
                    _ => {}
                }
            }
    }
    has_endpoint && has_req && has_router
}

/// Collect top-level declaration counts and mutated identifiers across the entire program.
struct ImmutabilityInfo {
    decl_counts: FxHashMap<String, usize>,
    mutated: FxHashSet<String>,
}

impl ImmutabilityInfo {
    fn collect(program: &oxc_ast::ast::Program<'_>) -> Self {
        let mut decl_counts: FxHashMap<String, usize> = FxHashMap::default();
        for stmt in &program.body {
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        count_binding_names(&d.id, &mut decl_counts);
                    }
                }
                Statement::ExportDeclaration(exp) => {
                    if let Declaration::VariableDeclaration(vd) = &exp.declaration {
                        for d in &vd.declarations {
                            count_binding_names(&d.id, &mut decl_counts);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut mv = MutationCollector {
            mutated: FxHashSet::default(),
        };
        mv.visit_program(program);
        Self {
            decl_counts,
            mutated: mv.mutated,
        }
    }

    fn is_immutable(&self, kind: VariableDeclarationKind, name: &str) -> bool {
        match kind {
            VariableDeclarationKind::Const => true,
            VariableDeclarationKind::Var => {
                self.decl_counts.get(name).copied().unwrap_or(0) == 1
                    && !self.mutated.contains(name)
            }
            VariableDeclarationKind::Let
            | VariableDeclarationKind::Using
            | VariableDeclarationKind::AwaitUsing => false,
        }
    }
}

fn count_binding_names(pat: &BindingPattern<'_>, counts: &mut FxHashMap<String, usize>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            *counts.entry(id.name.as_str().to_string()).or_insert(0) += 1;
        }
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                count_binding_names(&p.value, counts);
            }
            if let Some(r) = &obj.rest {
                count_binding_names(&r.argument, counts);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    count_binding_names(bp, counts);
                }
            }
            if let Some(r) = &arr.rest {
                count_binding_names(&r.argument, counts);
            }
        }
        BindingPattern::AssignmentPattern(a) => count_binding_names(&a.left, counts),
    }
}

struct MutationCollector {
    mutated: FxHashSet<String>,
}

impl<'a> Visit<'a> for MutationCollector {
    fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
        collect_assignment_target_idents(&expr.left, &mut self.mutated);
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) =
            &expr.argument
        {
            self.mutated.insert(id.name.as_str().to_string());
        }
        walk::walk_update_expression(self, expr);
    }
}

fn collect_assignment_target_idents(target: &AssignmentTarget<'_>, out: &mut FxHashSet<String>) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for el in &arr.elements {
                if let Some(t) = el.as_assignment_target_maybe_default() {
                    collect_maybe_default_target(t, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_assignment_target_idents(&r.target, out);
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id) => {
                        out.insert(id.binding.name.as_str().to_string());
                    }
                    AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        collect_maybe_default_target(&p.binding, out);
                    }
                }
            }
            if let Some(r) = &obj.rest {
                collect_assignment_target_idents(&r.target, out);
            }
        }
        _ => {}
    }
}

fn collect_maybe_default_target(
    t: &AssignmentTargetMaybeDefault<'_>,
    out: &mut FxHashSet<String>,
) {
    match t {
        AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
            collect_assignment_target_idents(&d.binding, out);
        }
        other => {
            if let Some(at) = other.as_assignment_target() {
                collect_assignment_target_idents(at, out);
            }
        }
    }
}

// Core static analyzer state and types

#[derive(Debug, Clone)]
struct TrpcInstanceInfo {
    is_dev: IsDevSetting,
}

#[derive(Debug, Clone)]
struct ProcedureBuilderInfo {
    t_instance: String,
    stages: Vec<ProcedureStageIr>,
}

#[derive(Debug, Clone)]
struct BoundProcedureInfo {
    node: RouterTreeNode,
}

#[derive(Debug, Clone)]
struct RouterBindingInfo {
    var_name: String,
    t_instance: String,
    tree: RouterTreeNode,
    ir: TrpcRouterIr,
    span: ByteSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TMethod {
    Router,
    MergeRouters,
    Middleware,
    CreateCallerFactory,
}

impl TMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Router => "router",
            Self::MergeRouters => "mergeRouters",
            Self::Middleware => "middleware",
            Self::CreateCallerFactory => "createCallerFactory",
        }
    }
}

struct PassOutput {
    routers: Vec<CompiledRouterEntry>,
    consumers: Vec<CompiledTrpcConsumer>,
    hoisted_decls: Vec<HoistedTrpcDecl>,
    t_stmt_spans: Vec<ByteSpan>,
    exported_t_stmt: bool,
    consumer_call_spans: FxHashSet<ByteSpan>,
    has_non_hoisted_factory_expr: bool,
    tracked_names: FxHashSet<String>,
}

struct AnalyzerState<'a> {
    ctx: &'a AdapterContext<'a>,
    imports: &'a TrpcImports,
    immut: &'a ImmutabilityInfo,
    trpc_error_ref_name: &'a str,
    safe_prefix: &'a str,
    rewrite_trpc_error: bool,
    hoist_top_level: bool,

    t_instances: FxHashMap<String, TrpcInstanceInfo>,
    router_fn_to_t: FxHashMap<String, String>,
    merge_fn_to_t: FxHashMap<String, String>,
    middleware_fn_to_t: FxHashMap<String, String>,
    caller_factory_fn_to_t: FxHashMap<String, String>,
    procedure_builders: FxHashMap<String, ProcedureBuilderInfo>,
    middleware_bindings: FxHashMap<String, String>,
    bound_procedures: FxHashMap<String, BoundProcedureInfo>,
    router_bindings: FxHashMap<String, RouterBindingInfo>,

    hoisted_decls: Vec<HoistedTrpcDecl>,
    hoist_counter: usize,
    inline_router_counter: usize,
    has_non_hoisted_factory_expr: bool,
    t_stmt_spans: Vec<ByteSpan>,
    exported_t_stmt: bool,
}

impl<'a> AnalyzerState<'a> {
    fn new(
        ctx: &'a AdapterContext<'a>,
        imports: &'a TrpcImports,
        immut: &'a ImmutabilityInfo,
        trpc_error_ref_name: &'a str,
        safe_prefix: &'a str,
        rewrite_trpc_error: bool,
        hoist_top_level: bool,
    ) -> Self {
        Self {
            ctx,
            imports,
            immut,
            trpc_error_ref_name,
            safe_prefix,
            rewrite_trpc_error,
            hoist_top_level,
            t_instances: FxHashMap::default(),
            router_fn_to_t: FxHashMap::default(),
            merge_fn_to_t: FxHashMap::default(),
            middleware_fn_to_t: FxHashMap::default(),
            caller_factory_fn_to_t: FxHashMap::default(),
            procedure_builders: FxHashMap::default(),
            middleware_bindings: FxHashMap::default(),
            bound_procedures: FxHashMap::default(),
            router_bindings: FxHashMap::default(),
            hoisted_decls: Vec::new(),
            hoist_counter: 0,
            inline_router_counter: 0,
            has_non_hoisted_factory_expr: false,
            t_stmt_spans: Vec::new(),
            exported_t_stmt: false,
        }
    }

    fn run_pass(mut self) -> Result<PassOutput, TrpcUnsupportedError> {
        // Pass 1: Top-level declarations
        for stmt in &self.ctx.program.body {
            let sp = stmt.span();
            let stmt_span = ByteSpan::new(sp.start as usize, sp.end as usize);
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    self.analyze_var_stmt(vd, stmt_span, false)?;
                }
                Statement::ExportDeclaration(exp) => {
                    if let Declaration::VariableDeclaration(vd) = &exp.declaration {
                        self.analyze_var_stmt(vd, stmt_span, true)?;
                    }
                }
                _ => {}
            }
        }

        // Pass 2: Find all `fetchRequestHandler(...)` and `createCallerFactory(...)` consumers
        let mut consumers = Vec::new();
        let mut router_map: FxHashMap<String, usize> = FxHashMap::default();
        let mut routers: Vec<CompiledRouterEntry> = Vec::new();
        let mut consumer_call_spans: FxHashSet<ByteSpan> = FxHashSet::default();
        let mut error: Option<TrpcUnsupportedError> = None;

        {
            let mut visitor = ConsumerVisitor {
                state: &mut self,
                scope: ScopeStack::new(),
                consumers: &mut consumers,
                router_map: &mut router_map,
                routers: &mut routers,
                consumer_call_spans: &mut consumer_call_spans,
                error: &mut error,
            };
            visitor.visit_program(visitor.state.ctx.program);
        }

        if let Some(err) = error {
            return Err(err);
        }

        let tracked_names = self.collect_tracked_names();

        Ok(PassOutput {
            routers,
            consumers,
            hoisted_decls: self.hoisted_decls,
            t_stmt_spans: self.t_stmt_spans,
            exported_t_stmt: self.exported_t_stmt,
            consumer_call_spans,
            has_non_hoisted_factory_expr: self.has_non_hoisted_factory_expr,
            tracked_names,
        })
    }

    fn collect_tracked_names(&self) -> FxHashSet<String> {
        let mut names = FxHashSet::default();
        names.extend(self.t_instances.keys().cloned());
        names.extend(self.router_fn_to_t.keys().cloned());
        names.extend(self.merge_fn_to_t.keys().cloned());
        names.extend(self.middleware_fn_to_t.keys().cloned());
        names.extend(self.caller_factory_fn_to_t.keys().cloned());
        names.extend(self.procedure_builders.keys().cloned());
        names.extend(self.middleware_bindings.keys().cloned());
        names.extend(self.bound_procedures.keys().cloned());
        names.extend(self.router_bindings.keys().cloned());
        names.extend(self.imports.init_trpc_names.iter().cloned());
        names.extend(self.imports.fetch_handler_names.iter().cloned());
        names.extend(self.imports.trpc_namespaces.iter().cloned());
        names
    }

    fn analyze_var_stmt(
        &mut self,
        vd: &VariableDeclaration<'a>,
        stmt_span: ByteSpan,
        exported: bool,
    ) -> Result<(), TrpcUnsupportedError> {
        let mut matched_any = false;
        for decl in &vd.declarations {
            if self.analyze_declarator(decl, vd.kind, stmt_span)? {
                matched_any = true;
            }
        }
        if matched_any {
            self.t_stmt_spans.push(stmt_span);
            if exported {
                self.exported_t_stmt = true;
            }
        }
        Ok(())
    }

    fn analyze_declarator(
        &mut self,
        decl: &VariableDeclarator<'a>,
        kind: VariableDeclarationKind,
        stmt_span: ByteSpan,
    ) -> Result<bool, TrpcUnsupportedError> {
        let Some(raw_init) = &decl.init else {
            return Ok(false);
        };
        let init = unwrap_wrappers(raw_init);
        let empty_scope = ScopeStack::new();

        // 1. Destructuring `const { router, procedure, ... } = t;`
        if let BindingPattern::ObjectPattern(obj_pat) = &decl.id {
            if let Expression::Identifier(init_id) = init
                && self.t_instances.contains_key(init_id.name.as_str()) {
                    return self.bind_destructured_t(obj_pat, init_id.name.as_str(), kind, stmt_span);
                }
            return Ok(false);
        }

        let BindingPattern::BindingIdentifier(id) = &decl.id else {
            return Ok(false);
        };
        let name = id.name.as_str();

        // 2. `const t = initTRPC.context().create(opts?)`
        if let Some(is_dev) = parse_init_trpc_create(init, self.imports, &empty_scope)? {
            self.require_immutable(kind, name, "tRPC instance", stmt_span)?;
            self.t_instances
                .insert(name.to_string(), TrpcInstanceInfo { is_dev });
            return Ok(true);
        }

        // 3. Aliased `t.router`, `t.mergeRouters`, `t.middleware`, `t.createCallerFactory`
        if let Expression::StaticMemberExpression(me) = init
            && let Expression::Identifier(obj_id) = unwrap_wrappers(&me.object) {
                let t_name = obj_id.name.as_str();
                if self.t_instances.contains_key(t_name) {
                    let prop = me.property.name.as_str();
                    if matches!(
                        prop,
                        "router" | "mergeRouters" | "middleware" | "createCallerFactory"
                    ) {
                        self.require_immutable(kind, name, "tRPC helper", stmt_span)?;
                        self.bind_t_method_alias(prop, name, t_name);
                        return Ok(true);
                    }
                }
            }

        // 4. `const mw = t.middleware(fn)`
        if let Expression::CallExpression(call) = init
            && self
                .is_method_of_t(&call.callee, TMethod::Middleware, &empty_scope)
                .is_some()
            {
                self.require_immutable(kind, name, "middleware", stmt_span)?;
                if call.arguments.len() != 1 {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.middleware_arity",
                        "t.middleware() expects exactly 1 argument",
                        Some(stmt_span),
                    ));
                }
                let arg0 = call.arguments[0].as_expression().ok_or_else(|| {
                    TrpcUnsupportedError::new(
                        "trpc.middleware_spread",
                        "Spread argument in t.middleware() is not supported",
                        Some(stmt_span),
                    )
                })?;
                let fn_expr_src =
                    self.capture_stage_expr(arg0, Some(stmt_span.start), &empty_scope);
                self.middleware_bindings.insert(name.to_string(), fn_expr_src);
                return Ok(true);
            }

        // 5. `const procBuilder = t.procedure.use(...).input(...)`
        if let Some(builder) =
            self.parse_procedure_builder(init, Some(stmt_span.start), &empty_scope)?
        {
            self.require_immutable(kind, name, "procedure builder", stmt_span)?;
            self.procedure_builders.insert(name.to_string(), builder);
            return Ok(true);
        }

        // 6. `const myProc = t.procedure.query(...)`
        if let Some(completed) =
            self.parse_completed_procedure(init, Some(stmt_span.start), &empty_scope)?
        {
            self.require_immutable(kind, name, "procedure", stmt_span)?;
            self.bound_procedures.insert(name.to_string(), completed);
            return Ok(true);
        }

        // 7. `const appRouter = t.router(...)` or `t.mergeRouters(...)`
        if let Some((t_instance, tree)) =
            self.parse_router_expr(init, Some(stmt_span.start), &empty_scope)?
        {
            self.require_immutable(kind, name, "tRPC router", stmt_span)?;
            let is_dev = self
                .t_instances
                .get(&t_instance)
                .map(|i| i.is_dev)
                .unwrap_or(IsDevSetting::Env);
            let procedures = flatten_router_tree(&tree)?;
            let ir = TrpcRouterIr {
                var_name: name.to_string(),
                is_dev,
                procedures,
            };
            self.router_bindings.insert(
                name.to_string(),
                RouterBindingInfo {
                    var_name: name.to_string(),
                    t_instance,
                    tree,
                    ir,
                    span: stmt_span,
                },
            );
            return Ok(true);
        }

        Ok(false)
    }

    fn require_immutable(
        &self,
        kind: VariableDeclarationKind,
        name: &str,
        label: &str,
        span: ByteSpan,
    ) -> Result<(), TrpcUnsupportedError> {
        if self.immut.is_immutable(kind, name) {
            return Ok(());
        }
        Err(TrpcUnsupportedError::new(
            "trpc.mutable_binding",
            format!("Mutable let/var {label} \"{name}\" is not statically supported"),
            Some(span),
        ))
    }

    fn bind_t_method_alias(&mut self, prop: &str, local_name: &str, t_name: &str) {
        match prop {
            "router" => {
                self.router_fn_to_t
                    .insert(local_name.to_string(), t_name.to_string());
            }
            "mergeRouters" => {
                self.merge_fn_to_t
                    .insert(local_name.to_string(), t_name.to_string());
            }
            "middleware" => {
                self.middleware_fn_to_t
                    .insert(local_name.to_string(), t_name.to_string());
            }
            "createCallerFactory" => {
                self.caller_factory_fn_to_t
                    .insert(local_name.to_string(), t_name.to_string());
            }
            _ => {}
        }
    }

    fn bind_destructured_t(
        &mut self,
        obj_pat: &oxc_ast::ast::ObjectPattern<'a>,
        t_name: &str,
        kind: VariableDeclarationKind,
        stmt_span: ByteSpan,
    ) -> Result<bool, TrpcUnsupportedError> {
        if obj_pat.rest.is_some() {
            return Ok(false);
        }
        let mut all_known = true;
        for prop in &obj_pat.properties {
            let BindingPattern::BindingIdentifier(local_id) = &prop.value else {
                all_known = false;
                continue;
            };
            let local_name = local_id.name.as_str();
            if !self.immut.is_immutable(kind, local_name) {
                return Err(TrpcUnsupportedError::new(
                    "trpc.mutable_destructure",
                    "Mutable let/var destructuring of tRPC instance is not statically supported",
                    Some(stmt_span),
                ));
            }
            let Some(prop_name) = get_property_key_name(&prop.key) else {
                all_known = false;
                continue;
            };
            match prop_name.as_str() {
                "router" | "mergeRouters" | "middleware" | "createCallerFactory" => {
                    self.bind_t_method_alias(&prop_name, local_name, t_name);
                }
                "procedure" => {
                    self.procedure_builders.insert(
                        local_name.to_string(),
                        ProcedureBuilderInfo {
                            t_instance: t_name.to_string(),
                            stages: Vec::new(),
                        },
                    );
                }
                _ => {
                    all_known = false;
                }
            }
        }
        Ok(all_known)
    }

    fn is_method_of_t(
        &self,
        expr: &Expression<'_>,
        method: TMethod,
        scope: &ScopeStack<'_>,
    ) -> Option<String> {
        let u = unwrap_wrappers(expr);
        if let Expression::StaticMemberExpression(me) = u
            && let Expression::Identifier(obj_id) = unwrap_wrappers(&me.object) {
                let obj_name = obj_id.name.as_str();
                if me.property.name.as_str() == method.as_str()
                    && !scope.is_shadowed(obj_name)
                    && self.t_instances.contains_key(obj_name)
                {
                    return Some(obj_name.to_string());
                }
            }
        if let Expression::Identifier(id) = u {
            let name = id.name.as_str();
            if !scope.is_shadowed(name) {
                return match method {
                    TMethod::Router => self.router_fn_to_t.get(name).cloned(),
                    TMethod::MergeRouters => self.merge_fn_to_t.get(name).cloned(),
                    TMethod::Middleware => self.middleware_fn_to_t.get(name).cloned(),
                    TMethod::CreateCallerFactory => self.caller_factory_fn_to_t.get(name).cloned(),
                };
            }
        }
        None
    }

    fn is_base_procedure(
        &self,
        expr: &Expression<'_>,
        scope: &ScopeStack<'_>,
    ) -> Option<ProcedureBuilderInfo> {
        let u = unwrap_wrappers(expr);
        if let Expression::StaticMemberExpression(me) = u
            && let Expression::Identifier(obj_id) = unwrap_wrappers(&me.object) {
                let obj_name = obj_id.name.as_str();
                if me.property.name.as_str() == "procedure"
                    && !scope.is_shadowed(obj_name)
                    && self.t_instances.contains_key(obj_name)
                {
                    return Some(ProcedureBuilderInfo {
                        t_instance: obj_name.to_string(),
                        stages: Vec::new(),
                    });
                }
            }
        if let Expression::Identifier(id) = u {
            let name = id.name.as_str();
            if !scope.is_shadowed(name) {
                return self.procedure_builders.get(name).cloned();
            }
        }
        None
    }

    fn capture_stage_expr(
        &mut self,
        expr: &Expression<'a>,
        top_level_insert_at: Option<usize>,
        scope: &ScopeStack<'_>,
    ) -> String {
        let u = unwrap_wrappers(expr);
        let sliced = slice_expr_with_rewrites(
            u,
            self.ctx.source,
            &self.imports.trpc_error_names,
            self.rewrite_trpc_error.then_some(self.trpc_error_ref_name),
            scope,
        );
        if matches!(u, Expression::Identifier(_)) {
            return sliced;
        }
        if let Some(insert_at) = top_level_insert_at {
            if self.hoist_top_level {
                let var_name = format!("{}_h_{}", self.safe_prefix, self.hoist_counter);
                self.hoist_counter += 1;
                self.hoisted_decls.push(HoistedTrpcDecl {
                    var_name: var_name.clone(),
                    expr_src: sliced,
                    insert_at,
                });
                return var_name;
            }
            if matches!(u, Expression::CallExpression(_) | Expression::NewExpression(_)) {
                self.has_non_hoisted_factory_expr = true;
            }
        }
        sliced
    }

    fn extract_middleware_fn_src(
        &mut self,
        arg: &Expression<'a>,
        top_level_insert_at: Option<usize>,
        scope: &ScopeStack<'_>,
    ) -> Result<String, TrpcUnsupportedError> {
        let u = unwrap_wrappers(arg);
        if let Expression::Identifier(id) = u {
            let name = id.name.as_str();
            if !scope.is_shadowed(name)
                && let Some(bound) = self.middleware_bindings.get(name) {
                    return Ok(bound.clone());
                }
        }
        if let Expression::CallExpression(call) = u {
            if self
                .is_method_of_t(&call.callee, TMethod::Middleware, scope)
                .is_some()
            {
                if call.arguments.len() != 1 {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.middleware_arity",
                        "t.middleware() expects exactly 1 argument",
                        Some(span_of(call.span)),
                    ));
                }
                let inner = call.arguments[0].as_expression().ok_or_else(|| {
                    TrpcUnsupportedError::new(
                        "trpc.middleware_spread",
                        "Spread argument in t.middleware() is not supported",
                        Some(span_of(call.span)),
                    )
                })?;
                return Ok(self.capture_stage_expr(inner, top_level_insert_at, scope));
            }
            if let Expression::StaticMemberExpression(me) = unwrap_wrappers(&call.callee) {
                let prop = me.property.name.as_str();
                if prop == "unstable_pipe" || prop == "pipe" {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.middleware_pipe",
                        format!("Middleware .{prop}() is not statically supported"),
                        Some(span_of(call.span)),
                    ));
                }
            }
        }
        Ok(self.capture_stage_expr(u, top_level_insert_at, scope))
    }

    fn parse_procedure_builder(
        &mut self,
        expr: &Expression<'a>,
        top_level_insert_at: Option<usize>,
        scope: &ScopeStack<'_>,
    ) -> Result<Option<ProcedureBuilderInfo>, TrpcUnsupportedError> {
        if let Some(base) = self.is_base_procedure(expr, scope) {
            return Ok(Some(base));
        }
        let u = unwrap_wrappers(expr);
        let Expression::CallExpression(call) = u else {
            return Ok(None);
        };
        let Expression::StaticMemberExpression(me) = unwrap_wrappers(&call.callee) else {
            return Ok(None);
        };
        let method = me.property.name.as_str();
        let Some(recv) = self.parse_procedure_builder(&me.object, top_level_insert_at, scope)?
        else {
            return Ok(None);
        };

        let call_span = span_of(call.span);
        match method {
            "use" => {
                let arg0 = require_single_arg(call, "Procedure .use()", call_span)?;
                let fn_expr_src =
                    self.extract_middleware_fn_src(arg0, top_level_insert_at, scope)?;
                Ok(Some(ProcedureBuilderInfo {
                    t_instance: recv.t_instance,
                    stages: compose_procedure_stages(
                        &recv.stages,
                        &[ProcedureStageIr::Middleware { fn_expr_src }],
                    ),
                }))
            }
            "input" => {
                let arg0 = require_single_arg(call, "Procedure .input()", call_span)?;
                let schema_expr_src = self.capture_stage_expr(arg0, top_level_insert_at, scope);
                Ok(Some(ProcedureBuilderInfo {
                    t_instance: recv.t_instance,
                    stages: compose_procedure_stages(
                        &recv.stages,
                        &[ProcedureStageIr::Input { schema_expr_src }],
                    ),
                }))
            }
            "output" => {
                let arg0 = require_single_arg(call, "Procedure .output()", call_span)?;
                let schema_expr_src = self.capture_stage_expr(arg0, top_level_insert_at, scope);
                Ok(Some(ProcedureBuilderInfo {
                    t_instance: recv.t_instance,
                    stages: compose_procedure_stages(
                        &recv.stages,
                        &[ProcedureStageIr::Output { schema_expr_src }],
                    ),
                }))
            }
            "query" | "mutation" => Ok(None),
            "subscription" => Err(TrpcUnsupportedError::new(
                "trpc.unsupported_subscription",
                "tRPC subscriptions/SSE are not statically supported",
                Some(call_span),
            )),
            other => Err(TrpcUnsupportedError::new(
                "trpc.unsupported_procedure_method",
                format!("Unsupported tRPC procedure builder method \".{other}()\""),
                Some(call_span),
            )),
        }
    }

    fn parse_completed_procedure(
        &mut self,
        expr: &Expression<'a>,
        top_level_insert_at: Option<usize>,
        scope: &ScopeStack<'_>,
    ) -> Result<Option<BoundProcedureInfo>, TrpcUnsupportedError> {
        let u = unwrap_wrappers(expr);
        if let Expression::Identifier(id) = u {
            let name = id.name.as_str();
            if !scope.is_shadowed(name) {
                return Ok(self.bound_procedures.get(name).cloned());
            }
        }
        let Expression::CallExpression(call) = u else {
            return Ok(None);
        };
        let Expression::StaticMemberExpression(me) = unwrap_wrappers(&call.callee) else {
            return Ok(None);
        };
        let method = me.property.name.as_str();
        let call_span = span_of(call.span);

        if method == "subscription" {
            if self
                .parse_procedure_builder(&me.object, top_level_insert_at, scope)?
                .is_some()
            {
                return Err(TrpcUnsupportedError::new(
                    "trpc.unsupported_subscription",
                    "tRPC subscriptions/SSE are not statically supported",
                    Some(call_span),
                ));
            }
            return Ok(None);
        }
        let proc_kind = match method {
            "query" => ProcedureKind::Query,
            "mutation" => ProcedureKind::Mutation,
            _ => return Ok(None),
        };
        let Some(builder) = self.parse_procedure_builder(&me.object, top_level_insert_at, scope)?
        else {
            return Ok(None);
        };
        let arg0 = require_single_arg(call, &format!("Procedure .{method}()"), call_span)?;
        let resolver_expr_src = self.capture_stage_expr(arg0, top_level_insert_at, scope);
        Ok(Some(BoundProcedureInfo {
            node: RouterTreeNode::Procedure {
                proc_kind,
                stages: builder.stages,
                resolver_expr_src,
            },
        }))
    }

    fn parse_router_expr(
        &mut self,
        expr: &Expression<'a>,
        top_level_insert_at: Option<usize>,
        scope: &ScopeStack<'_>,
    ) -> Result<Option<(String, RouterTreeNode)>, TrpcUnsupportedError> {
        let u = unwrap_wrappers(expr);
        if let Expression::Identifier(id) = u {
            let name = id.name.as_str();
            if !scope.is_shadowed(name)
                && let Some(existing) = self.router_bindings.get(name) {
                    return Ok(Some((existing.t_instance.clone(), existing.tree.clone())));
                }
            return Ok(None);
        }

        let Expression::CallExpression(call) = u else {
            return Ok(None);
        };
        let call_span = span_of(call.span);

        if let Some(t_router) = self.is_method_of_t(&call.callee, TMethod::Router, scope) {
            let arg0 = require_single_arg(call, "t.router()", call_span)?;
            let Expression::ObjectExpression(obj) = unwrap_wrappers(arg0) else {
                return Err(TrpcUnsupportedError::new(
                    "trpc.dynamic_router",
                    "Dynamic t.router(expr) is not statically supported",
                    Some(call_span),
                ));
            };
            let tree = self.parse_router_record(obj, top_level_insert_at, scope)?;
            return Ok(Some((t_router, tree)));
        }

        if let Some(t_merge) = self.is_method_of_t(&call.callee, TMethod::MergeRouters, scope) {
            if call.arguments.is_empty() {
                return Err(TrpcUnsupportedError::new(
                    "trpc.empty_merge_routers",
                    "t.mergeRouters() with zero arguments is not supported",
                    Some(call_span),
                ));
            }
            let mut children = Vec::with_capacity(call.arguments.len());
            let mut seen_top_keys = FxHashSet::default();
            for arg in &call.arguments {
                let Some(arg_expr) = arg.as_expression() else {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.spread_merge_routers",
                        "Spread arguments in t.mergeRouters() are not statically supported",
                        Some(call_span),
                    ));
                };
                let Some((_, tree)) = self.parse_router_expr(arg_expr, top_level_insert_at, scope)?
                else {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.dynamic_merge_routers",
                        "Dynamic router argument in t.mergeRouters() is not statically supported",
                        Some(call_span),
                    ));
                };
                let mut child_keys = FxHashSet::default();
                collect_top_level_router_keys(&tree, &mut child_keys);
                for key in child_keys {
                    if !seen_top_keys.insert(key.clone()) {
                        return Err(TrpcUnsupportedError::new(
                            "trpc.duplicate_merge_key",
                            format!(
                                "Duplicate key \"{key}\" in t.mergeRouters() is not statically supported"
                            ),
                            Some(call_span),
                        ));
                    }
                }
                children.push(tree);
            }
            return Ok(Some((t_merge, RouterTreeNode::Merge { routers: children })));
        }

        Ok(None)
    }

    fn parse_router_record(
        &mut self,
        obj: &ObjectExpression<'a>,
        top_level_insert_at: Option<usize>,
        scope: &ScopeStack<'_>,
    ) -> Result<RouterTreeNode, TrpcUnsupportedError> {
        let mut entries = Vec::with_capacity(obj.properties.len());
        for prop in &obj.properties {
            let prop_span = span_of(prop.span());
            let p = match prop {
                ObjectPropertyKind::ObjectProperty(p) => p,
                ObjectPropertyKind::SpreadProperty(_) => {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.spread_router_prop",
                        "Spread properties in tRPC router are not statically supported",
                        Some(prop_span),
                    ));
                }
                ObjectPropertyKind::MethodProperty(_) => {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.unsupported_router_prop",
                        "Unsupported method/accessor property in tRPC router",
                        Some(prop_span),
                    ));
                }
            };
            let Some(key) = get_property_key_name(&p.key) else {
                return Err(TrpcUnsupportedError::new(
                    "trpc.computed_router_key",
                    "Computed property key in tRPC router is not statically supported",
                    Some(prop_span),
                ));
            };

            let u_val = unwrap_wrappers(&p.value);
            if let Some(proc_info) =
                self.parse_completed_procedure(u_val, top_level_insert_at, scope)?
            {
                entries.push(RouterEntry {
                    key,
                    node: proc_info.node,
                });
                continue;
            }
            if let Some((_, sub_tree)) =
                self.parse_router_expr(u_val, top_level_insert_at, scope)?
            {
                entries.push(RouterEntry {
                    key,
                    node: sub_tree,
                });
                continue;
            }
            if let Expression::ObjectExpression(nested_obj) = u_val {
                let nested_tree = self.parse_router_record(nested_obj, top_level_insert_at, scope)?;
                entries.push(RouterEntry {
                    key,
                    node: nested_tree,
                });
                continue;
            }

            return Err(TrpcUnsupportedError::new(
                "trpc.dynamic_router_entry",
                format!("Dynamic or unsupported procedure/sub-router entry \"{key}\" in tRPC router"),
                Some(prop_span),
            ));
        }
        Ok(RouterTreeNode::Router { entries })
    }

    fn resolve_consumer_router(
        &mut self,
        expr: &Expression<'a>,
        scope: &ScopeStack<'_>,
        consumer_label: &str,
        call_span: ByteSpan,
    ) -> Result<(String, TrpcRouterIr, Option<ByteSpan>), TrpcUnsupportedError> {
        let u = unwrap_wrappers(expr);
        if let Expression::Identifier(id) = u {
            let name = id.name.as_str();
            if !scope.is_shadowed(name)
                && let Some(info) = self.router_bindings.get(name) {
                    return Ok((info.var_name.clone(), info.ir.clone(), Some(info.span)));
                }
        }
        if let Some((t_instance, tree)) = self.parse_router_expr(u, None, scope)? {
            let is_dev = self
                .t_instances
                .get(&t_instance)
                .map(|i| i.is_dev)
                .unwrap_or(IsDevSetting::Env);
            let var_name = format!("inline_{}", self.inline_router_counter);
            self.inline_router_counter += 1;
            let procedures = flatten_router_tree(&tree)?;
            let ir = TrpcRouterIr {
                var_name: var_name.clone(),
                is_dev,
                procedures,
            };
            return Ok((var_name, ir, Some(call_span)));
        }
        Err(TrpcUnsupportedError::new(
            "trpc.dynamic_consumer_router",
            format!("Dynamic or shadowed router in {consumer_label}() is not statically supported"),
            Some(call_span),
        ))
    }
}

// Pass 2: Consumer discovery visitor

struct ConsumerVisitor<'a, 'b> {
    state: &'b mut AnalyzerState<'a>,
    scope: ScopeStack<'a>,
    consumers: &'b mut Vec<CompiledTrpcConsumer>,
    router_map: &'b mut FxHashMap<String, usize>,
    routers: &'b mut Vec<CompiledRouterEntry>,
    consumer_call_spans: &'b mut FxHashSet<ByteSpan>,
    error: &'b mut Option<TrpcUnsupportedError>,
}

impl<'a> ConsumerVisitor<'a, '_> {
    fn register_router(&mut self, var_name: &str, ir: &TrpcRouterIr, span: Option<ByteSpan>) {
        if !self.router_map.contains_key(var_name) {
            let idx = self.routers.len();
            self.router_map.insert(var_name.to_string(), idx);
            self.routers.push(CompiledRouterEntry {
                var_name: var_name.to_string(),
                ir: ir.clone(),
                span,
            });
        }
    }

    fn handle_fetch_call(
        &mut self,
        call: &CallExpression<'a>,
    ) -> Result<(), TrpcUnsupportedError> {
        let call_span = span_of(call.span);
        let arg0 = require_single_arg(call, "fetchRequestHandler()", call_span)?;
        let Expression::ObjectExpression(obj) = unwrap_wrappers(arg0) else {
            return Err(TrpcUnsupportedError::new(
                "trpc.dynamic_fetch_opts",
                "Dynamic fetchRequestHandler(opts) is not statically supported",
                Some(call_span),
            ));
        };

        let mut router_expr: Option<&Expression<'a>> = None;
        let mut kept_props: Vec<String> = Vec::new();
        let err_ref = self
            .state
            .rewrite_trpc_error
            .then_some(self.state.trpc_error_ref_name);

        for prop in &obj.properties {
            let prop_span = span_of(prop.span());
            match prop {
                ObjectPropertyKind::SpreadProperty(_) => {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.spread_fetch_opts",
                        "Spread options in fetchRequestHandler() are not statically supported",
                        Some(prop_span),
                    ));
                }
                ObjectPropertyKind::ObjectProperty(p) => {
                    let Some(key) = get_property_key_name(&p.key) else {
                        return Err(TrpcUnsupportedError::new(
                            "trpc.unsupported_fetch_option",
                            "Unsupported fetchRequestHandler() option \"<computed>\"",
                            Some(prop_span),
                        ));
                    };
                    if !matches!(
                        key.as_str(),
                        "endpoint" | "req" | "router" | "createContext" | "onError" | "batching"
                    ) {
                        return Err(TrpcUnsupportedError::new(
                            "trpc.unsupported_fetch_option",
                            format!("Unsupported fetchRequestHandler() option \"{key}\""),
                            Some(prop_span),
                        ));
                    }
                    if key == "router" {
                        router_expr = Some(&p.value);
                    } else {
                        kept_props.push(slice_object_prop_with_rewrites(
                            p,
                            self.state.ctx.source,
                            &self.state.imports.trpc_error_names,
                            err_ref,
                            &self.scope,
                        ));
                    }
                }
                ObjectPropertyKind::MethodProperty(m) => {
                    if m.kind != ObjectMethodKind::Method {
                        return Err(TrpcUnsupportedError::new(
                            "trpc.unsupported_fetch_prop",
                            "Unsupported accessor property in fetchRequestHandler() options",
                            Some(prop_span),
                        ));
                    }
                    let Some(key) = get_property_key_name(&m.key) else {
                        return Err(TrpcUnsupportedError::new(
                            "trpc.unsupported_fetch_option",
                            "Unsupported fetchRequestHandler() option \"<computed>\"",
                            Some(prop_span),
                        ));
                    };
                    if !matches!(
                        key.as_str(),
                        "endpoint" | "req" | "router" | "createContext" | "onError" | "batching"
                    ) {
                        return Err(TrpcUnsupportedError::new(
                            "trpc.unsupported_fetch_option",
                            format!("Unsupported fetchRequestHandler() option \"{key}\""),
                            Some(prop_span),
                        ));
                    }
                    if key == "router" {
                        return Err(TrpcUnsupportedError::new(
                            "trpc.method_router_option",
                            "Method declaration for router in fetchRequestHandler() is not supported",
                            Some(prop_span),
                        ));
                    }
                    kept_props.push(slice_method_prop_with_rewrites(
                        m,
                        self.state.ctx.source,
                        &self.state.imports.trpc_error_names,
                        err_ref,
                        &self.scope,
                    ));
                }
            }
        }

        let Some(r_expr) = router_expr else {
            return Err(TrpcUnsupportedError::new(
                "trpc.missing_router",
                "fetchRequestHandler() is missing router option",
                Some(call_span),
            ));
        };

        let (router_var_name, router_ir, r_span) = self.state.resolve_consumer_router(
            r_expr,
            &self.scope,
            "fetchRequestHandler",
            call_span,
        )?;
        self.register_router(&router_var_name, &router_ir, r_span);
        self.consumer_call_spans.insert(call_span);
        self.consumers
            .push(CompiledTrpcConsumer::Fetch(CompiledFetchConsumer {
                call_span,
                router_var_name,
                router_ir,
                opts_without_router_src: format!("{{ {} }}", kept_props.join(", ")),
            }));
        Ok(())
    }

    fn handle_caller_call(
        &mut self,
        call: &CallExpression<'a>,
    ) -> Result<(), TrpcUnsupportedError> {
        let call_span = span_of(call.span);
        let arg0 = require_single_arg(call, "createCallerFactory()", call_span)?;
        let (router_var_name, router_ir, r_span) = self.state.resolve_consumer_router(
            arg0,
            &self.scope,
            "createCallerFactory",
            call_span,
        )?;
        self.register_router(&router_var_name, &router_ir, r_span);
        self.consumer_call_spans.insert(call_span);
        self.consumers
            .push(CompiledTrpcConsumer::Caller(CompiledCallerConsumer {
                call_span,
                router_var_name,
                router_ir,
            }));
        Ok(())
    }
}

impl<'a> Visit<'a> for ConsumerVisitor<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if self.error.is_some() {
            return;
        }
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        push_function_params(&func.params, &mut self.scope);
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if self.error.is_some() {
            return;
        }
        let mark = self.scope.mark();
        push_function_params(&arrow.params, &mut self.scope);
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        if self.error.is_some() {
            return;
        }
        let mark = self.scope.mark();
        push_block_decls(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        if self.error.is_some() {
            return;
        }
        let mark = self.scope.mark();
        push_block_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        if self.error.is_some() {
            return;
        }
        let mark = self.scope.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        if self.error.is_some() {
            return;
        }
        let mark = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        if self.error.is_some() {
            return;
        }
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        if self.error.is_some() {
            return;
        }
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.error.is_some() {
            return;
        }
        if is_fetch_request_handler_call(call, self.state.imports, &self.scope) {
            if let Err(e) = self.handle_fetch_call(call) {
                *self.error = Some(e);
            }
            return;
        }
        if self
            .state
            .is_method_of_t(&call.callee, TMethod::CreateCallerFactory, &self.scope)
            .is_some()
        {
            if let Err(e) = self.handle_caller_call(call) {
                *self.error = Some(e);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

// Pass 3: Escape analysis and remaining TRPCError reference collection

struct EscapeVisitor<'a, 'b> {
    tracked: &'b FxHashSet<String>,
    skip_stmts: &'b FxHashSet<ByteSpan>,
    skip_calls: &'b FxHashSet<ByteSpan>,
    scope: ScopeStack<'a>,
    has_escape: bool,
}

impl<'a> Visit<'a> for EscapeVisitor<'a, '_> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if self.has_escape {
            return;
        }
        if matches!(stmt, Statement::ImportDeclaration(_)) {
            return;
        }
        let sp = span_of(stmt.span());
        if self.skip_stmts.contains(&sp) {
            return;
        }
        match stmt {
            Statement::ExportNamedDeclaration(exp) => {
                if exp.export_kind.is_type() {
                    return;
                }
                for spec in &exp.specifiers {
                    if spec.export_kind.is_type() {
                        continue;
                    }
                    if let ModuleExportName::IdentifierReference(id) = &spec.local
                        && self.tracked.contains(id.name.as_str()) {
                            self.has_escape = true;
                            return;
                        }
                }
                return;
            }
            Statement::ExportDeclaration(exp) => {
                self.visit_declaration(&exp.declaration);
                return;
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if let ExportDefaultDeclarationKind::Identifier(id) = &exp.declaration
                    && self.tracked.contains(id.name.as_str()) {
                        self.has_escape = true;
                        return;
                    }
            }
            _ => {}
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.has_escape {
            return;
        }
        if self.skip_calls.contains(&span_of(call.span)) {
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if self.has_escape {
            return;
        }
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        push_function_params(&func.params, &mut self.scope);
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if self.has_escape {
            return;
        }
        let mark = self.scope.mark();
        push_function_params(&arrow.params, &mut self.scope);
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        if self.has_escape {
            return;
        }
        let mark = self.scope.mark();
        push_block_decls(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        if self.has_escape {
            return;
        }
        let mark = self.scope.mark();
        push_block_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        if self.has_escape {
            return;
        }
        let mark = self.scope.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        if self.has_escape {
            return;
        }
        let mark = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        if self.has_escape {
            return;
        }
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        if self.has_escape {
            return;
        }
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.tracked.contains(name) && !self.scope.is_shadowed(name) {
            self.has_escape = true;
        }
    }
}

struct TrpcErrorRefCollector<'a, 'b> {
    trpc_error_names: &'b FxHashSet<String>,
    skip_stmts: &'b FxHashSet<ByteSpan>,
    skip_calls: &'b FxHashSet<ByteSpan>,
    scope: ScopeStack<'a>,
    ranges: Vec<ByteSpan>,
}

impl<'a> Visit<'a> for TrpcErrorRefCollector<'a, '_> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if matches!(stmt, Statement::ImportDeclaration(_)) {
            return;
        }
        if self.skip_stmts.contains(&span_of(stmt.span())) {
            return;
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.skip_calls.contains(&span_of(call.span)) {
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        push_function_params(&func.params, &mut self.scope);
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        push_function_params(&arrow.params, &mut self.scope);
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        push_block_decls(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_block_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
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

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.trpc_error_names.contains(name) && !self.scope.is_shadowed(name) {
            self.ranges.push(span_of(it.span));
        }
    }
}

/// Analyze a parsed Oxc `Program` for compilable tRPC routers and consumers.
pub fn analyze_trpc_module(
    ctx: &AdapterContext<'_>,
    imports: &TrpcImports,
    trpc_error_ref_name: &str,
    safe_prefix: &str,
) -> AnalyzedTrpcModule {
    if imports.is_empty() {
        return AnalyzedTrpcModule::default();
    }

    let immut = ImmutabilityInfo::collect(ctx.program);

    let pass1 = match AnalyzerState::new(
        ctx,
        imports,
        &immut,
        trpc_error_ref_name,
        safe_prefix,
        true,
        true,
    )
    .run_pass()
    {
        Ok(res) => res,
        Err(err) => {
            return AnalyzedTrpcModule {
                unsupported: Some(err),
                ..AnalyzedTrpcModule::default()
            };
        }
    };

    if pass1.consumers.is_empty() {
        return AnalyzedTrpcModule::default();
    }

    // Pass 3: Escape analysis
    let mut skip_stmts: FxHashSet<ByteSpan> = imports.lib_stmt_spans.clone();
    for sp in &pass1.t_stmt_spans {
        skip_stmts.insert(*sp);
    }

    let mut has_escape = pass1.exported_t_stmt;
    if !has_escape {
        let mut esc = EscapeVisitor {
            tracked: &pass1.tracked_names,
            skip_stmts: &skip_stmts,
            skip_calls: &pass1.consumer_call_spans,
            scope: ScopeStack::new(),
            has_escape: false,
        };
        esc.visit_program(ctx.program);
        has_escape = esc.has_escape;
    }

    let can_strip_trpc = !has_escape;
    let final_pass = if can_strip_trpc {
        pass1
    } else {
        match AnalyzerState::new(
            ctx,
            imports,
            &immut,
            trpc_error_ref_name,
            safe_prefix,
            false,
            false,
        )
        .run_pass()
        {
            Ok(res) => {
                if res.has_non_hoisted_factory_expr {
                    return AnalyzedTrpcModule {
                        unsupported: Some(TrpcUnsupportedError::new(
                            "trpc.escaped_factory",
                            "Runtime-escaped tRPC router uses factory expressions; falling back to avoid double initialization",
                            None,
                        )),
                        ..AnalyzedTrpcModule::default()
                    };
                }
                res
            }
            Err(err) => {
                return AnalyzedTrpcModule {
                    unsupported: Some(err),
                    ..AnalyzedTrpcModule::default()
                };
            }
        }
    };

    // Collect remaining non-shadowed `TRPCError` references outside tStatements & consumerCalls
    let mut trpc_error_ref_ranges = Vec::new();
    if can_strip_trpc && !imports.trpc_error_names.is_empty() {
        let mut collector = TrpcErrorRefCollector {
            trpc_error_names: &imports.trpc_error_names,
            skip_stmts: &skip_stmts,
            skip_calls: &final_pass.consumer_call_spans,
            scope: ScopeStack::new(),
            ranges: Vec::new(),
        };
        collector.visit_program(ctx.program);
        trpc_error_ref_ranges = collector.ranges;
    }

    AnalyzedTrpcModule {
        routers: final_pass.routers,
        consumers: final_pass.consumers,
        hoisted_decls: final_pass.hoisted_decls,
        t_stmt_spans: final_pass.t_stmt_spans,
        import_stmt_spans: imports.import_stmt_spans.clone(),
        trpc_error_ref_ranges,
        can_strip_trpc,
        unsupported: None,
    }
}

// AST helper utilities

fn span_of(sp: oxc_span::Span) -> ByteSpan {
    ByteSpan::new(sp.start as usize, sp.end as usize)
}

fn unwrap_wrappers<'b, 'a>(mut expr: &'b Expression<'a>) -> &'b Expression<'a> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(a) => expr = &a.expression,
            Expression::TSSatisfiesExpression(s) => expr = &s.expression,
            Expression::TSNonNullExpression(n) => expr = &n.expression,
            _ => return expr,
        }
    }
}

fn unwrap_comma_callee<'b, 'a>(expr: &'b Expression<'a>) -> &'b Expression<'a> {
    let u = unwrap_wrappers(expr);
    if let Expression::SequenceExpression(seq) = u
        && let Some(last) = seq.expressions.last() {
            return unwrap_wrappers(last);
        }
    u
}

fn get_property_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StaticStringLiteral(s) => s.value.as_str().map(str::to_string),
        PropertyKey::StaticNumericLiteral(n) => Some(
            n.raw
                .as_ref()
                .map(|r| r.as_str().to_string())
                .unwrap_or_else(|| n.value.to_string()),
        ),
        _ => None,
    }
}

fn parse_static_bool(expr: &Expression<'_>) -> Option<bool> {
    match unwrap_wrappers(expr) {
        Expression::BooleanLiteral(b) => Some(b.value),
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            if let Expression::NumericLiteral(n) = unwrap_wrappers(&u.argument) {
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

fn require_single_arg<'b, 'a>(
    call: &'b CallExpression<'a>,
    label: &str,
    span: ByteSpan,
) -> Result<&'b Expression<'a>, TrpcUnsupportedError> {
    if call.arguments.len() != 1 {
        return Err(TrpcUnsupportedError::new(
            "trpc.invalid_arity",
            format!("{label} expects exactly 1 argument"),
            Some(span),
        ));
    }
    call.arguments[0].as_expression().ok_or_else(|| {
        TrpcUnsupportedError::new(
            "trpc.spread_argument",
            format!("Spread argument in {label} is not supported"),
            Some(span),
        )
    })
}

fn is_init_trpc_ref(expr: &Expression<'_>, imports: &TrpcImports, scope: &ScopeStack<'_>) -> bool {
    let u = unwrap_comma_callee(expr);
    if let Expression::Identifier(id) = u {
        let name = id.name.as_str();
        if imports.init_trpc_names.contains(name) && !scope.is_shadowed(name) {
            return true;
        }
    }
    if let Expression::StaticMemberExpression(me) = u
        && let Expression::Identifier(obj_id) = unwrap_wrappers(&me.object) {
            let name = obj_id.name.as_str();
            if imports.trpc_namespaces.contains(name)
                && !scope.is_shadowed(name)
                && me.property.name.as_str() == "initTRPC"
            {
                return true;
            }
        }
    false
}

fn parse_init_trpc_create(
    expr: &Expression<'_>,
    imports: &TrpcImports,
    scope: &ScopeStack<'_>,
) -> Result<Option<IsDevSetting>, TrpcUnsupportedError> {
    let u = unwrap_wrappers(expr);
    let Expression::CallExpression(call) = u else {
        return Ok(None);
    };
    let Expression::StaticMemberExpression(me) = unwrap_wrappers(&call.callee) else {
        return Ok(None);
    };
    if me.property.name.as_str() != "create" {
        return Ok(None);
    }

    // Walk receiver chain: must terminate at `initTRPC` with only `.context()` / `.meta()` calls.
    let mut cur = unwrap_wrappers(&me.object);
    while !is_init_trpc_ref(cur, imports, scope) {
        let Expression::CallExpression(inner_call) = cur else {
            return Ok(None);
        };
        let Expression::StaticMemberExpression(inner_me) = unwrap_wrappers(&inner_call.callee)
        else {
            return Ok(None);
        };
        let m = inner_me.property.name.as_str();
        if m != "context" && m != "meta" {
            return Ok(None);
        }
        cur = unwrap_wrappers(&inner_me.object);
    }

    let call_span = span_of(call.span);
    if call.arguments.is_empty() {
        return Ok(Some(IsDevSetting::Env));
    }
    if call.arguments.len() > 1 {
        return Err(TrpcUnsupportedError::new(
            "trpc.create_arity",
            "initTRPC.create() with multiple arguments is not supported",
            Some(call_span),
        ));
    }
    let Some(arg0) = call.arguments[0].as_expression() else {
        return Err(TrpcUnsupportedError::new(
            "trpc.create_dynamic_opts",
            "Dynamic initTRPC.create(opts) options object is not statically supported",
            Some(call_span),
        ));
    };
    let Expression::ObjectExpression(obj) = unwrap_wrappers(arg0) else {
        return Err(TrpcUnsupportedError::new(
            "trpc.create_dynamic_opts",
            "Dynamic initTRPC.create(opts) options object is not statically supported",
            Some(call_span),
        ));
    };

    let mut is_dev = IsDevSetting::Env;
    for prop in &obj.properties {
        let prop_span = span_of(prop.span());
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return Err(TrpcUnsupportedError::new(
                "trpc.create_unsupported_prop",
                "Unsupported shorthand/spread property in initTRPC.create() options",
                Some(prop_span),
            ));
        };
        if p.shorthand {
            return Err(TrpcUnsupportedError::new(
                "trpc.create_unsupported_prop",
                "Unsupported shorthand/spread property in initTRPC.create() options",
                Some(prop_span),
            ));
        }
        let key = get_property_key_name(&p.key);
        match key.as_deref() {
            Some("transformer") => {
                return Err(TrpcUnsupportedError::new(
                    "trpc.unsupported_transformer",
                    "Custom tRPC transformer (e.g. superjson) is not statically supported",
                    Some(prop_span),
                ));
            }
            Some("errorFormatter") => {
                return Err(TrpcUnsupportedError::new(
                    "trpc.unsupported_error_formatter",
                    "Custom tRPC errorFormatter is not statically supported",
                    Some(prop_span),
                ));
            }
            Some("isDev") => {
                if let Some(b) = parse_static_bool(&p.value) {
                    is_dev = IsDevSetting::Bool(b);
                } else {
                    return Err(TrpcUnsupportedError::new(
                        "trpc.dynamic_is_dev",
                        "Non-literal isDev option in initTRPC.create() is not supported",
                        Some(prop_span),
                    ));
                }
            }
            Some("allowOutsideOfServer" | "isServer") => {}
            other => {
                return Err(TrpcUnsupportedError::new(
                    "trpc.unsupported_create_option",
                    format!(
                        "Unsupported initTRPC.create() option \"{}\"",
                        other.unwrap_or("<computed>")
                    ),
                    Some(prop_span),
                ));
            }
        }
    }

    Ok(Some(is_dev))
}

fn is_fetch_request_handler_call(
    call: &CallExpression<'_>,
    imports: &TrpcImports,
    scope: &ScopeStack<'_>,
) -> bool {
    let callee = unwrap_comma_callee(&call.callee);
    if let Expression::Identifier(id) = callee {
        let name = id.name.as_str();
        if imports.fetch_handler_names.contains(name) && !scope.is_shadowed(name) {
            return true;
        }
    }
    if let Expression::StaticMemberExpression(me) = callee
        && let Expression::Identifier(obj_id) = unwrap_wrappers(&me.object) {
            let name = obj_id.name.as_str();
            if imports.trpc_namespaces.contains(name)
                && !scope.is_shadowed(name)
                && me.property.name.as_str() == "fetchRequestHandler"
            {
                return true;
            }
        }
    false
}

/// Slice an expression from `source`, rewriting non-shadowed `TRPCError` references when requested.
fn slice_expr_with_rewrites<'a>(
    expr: &Expression<'a>,
    source: &str,
    trpc_error_names: &FxHashSet<String>,
    trpc_error_ref_name: Option<&str>,
    outer_scope: &ScopeStack<'_>,
) -> String {
    let sp = expr.span();
    let base_start = sp.start as usize;
    let base_end = sp.end as usize;
    let raw = &source[base_start..base_end];
    let Some(replacement) = trpc_error_ref_name else {
        return raw.to_string();
    };
    if trpc_error_names.is_empty() {
        return raw.to_string();
    }

    let mut rewriter = LocalErrRefCollector {
        trpc_error_names,
        outer_scope,
        inner_scope: ScopeStack::new(),
        spans: Vec::new(),
    };
    rewriter.visit_expression(expr);
    apply_local_rewrites(raw, base_start, &rewriter.spans, replacement)
}

fn slice_object_prop_with_rewrites<'a>(
    prop: &ObjectProperty<'a>,
    source: &str,
    trpc_error_names: &FxHashSet<String>,
    trpc_error_ref_name: Option<&str>,
    outer_scope: &ScopeStack<'_>,
) -> String {
    let sp = prop.span;
    let base_start = sp.start as usize;
    let base_end = sp.end as usize;
    let raw = &source[base_start..base_end];
    let Some(replacement) = trpc_error_ref_name else {
        return raw.to_string();
    };
    if trpc_error_names.is_empty() {
        return raw.to_string();
    }

    let mut rewriter = LocalErrRefCollector {
        trpc_error_names,
        outer_scope,
        inner_scope: ScopeStack::new(),
        spans: Vec::new(),
    };
    rewriter.visit_object_property(prop);
    apply_local_rewrites(raw, base_start, &rewriter.spans, replacement)
}

fn slice_method_prop_with_rewrites<'a>(
    prop: &ObjectMethodProperty<'a>,
    source: &str,
    trpc_error_names: &FxHashSet<String>,
    trpc_error_ref_name: Option<&str>,
    outer_scope: &ScopeStack<'_>,
) -> String {
    let sp = prop.span;
    let base_start = sp.start as usize;
    let base_end = sp.end as usize;
    let raw = &source[base_start..base_end];
    let Some(replacement) = trpc_error_ref_name else {
        return raw.to_string();
    };
    if trpc_error_names.is_empty() {
        return raw.to_string();
    }

    let mut rewriter = LocalErrRefCollector {
        trpc_error_names,
        outer_scope,
        inner_scope: ScopeStack::new(),
        spans: Vec::new(),
    };
    rewriter.visit_object_method_property(prop);
    apply_local_rewrites(raw, base_start, &rewriter.spans, replacement)
}

fn apply_local_rewrites(
    raw: &str,
    base_start: usize,
    spans: &[ByteSpan],
    replacement: &str,
) -> String {
    if spans.is_empty() {
        return raw.to_string();
    }
    let mut sorted = spans.to_vec();
    sorted.sort_by_key(|s| s.start);
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    for sp in sorted {
        let rel_start = sp.start.saturating_sub(base_start);
        let rel_end = sp.end.saturating_sub(base_start);
        if rel_start < cursor || rel_end > raw.len() {
            continue;
        }
        out.push_str(&raw[cursor..rel_start]);
        out.push_str(replacement);
        cursor = rel_end;
    }
    out.push_str(&raw[cursor..]);
    out
}

struct LocalErrRefCollector<'a, 'b> {
    trpc_error_names: &'b FxHashSet<String>,
    outer_scope: &'b ScopeStack<'b>,
    inner_scope: ScopeStack<'a>,
    spans: Vec<ByteSpan>,
}

impl<'a> Visit<'a> for LocalErrRefCollector<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.inner_scope.mark();
        if let Some(id) = &func.id {
            self.inner_scope.push(id.name.as_str());
        }
        push_function_params(&func.params, &mut self.inner_scope);
        walk::walk_function(self, func, flags);
        self.inner_scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.inner_scope.mark();
        push_function_params(&arrow.params, &mut self.inner_scope);
        walk::walk_arrow_function_expression(self, arrow);
        self.inner_scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.inner_scope.mark();
        push_block_decls(&body.statements, &mut self.inner_scope);
        walk::walk_function_body(self, body);
        self.inner_scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.inner_scope.mark();
        push_block_decls(&block.body, &mut self.inner_scope);
        walk::walk_block_statement(self, block);
        self.inner_scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.inner_scope.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.inner_scope);
        }
        walk::walk_catch_clause(self, clause);
        self.inner_scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if self.trpc_error_names.contains(name)
            && !self.outer_scope.is_shadowed(name)
            && !self.inner_scope.is_shadowed(name)
        {
            self.spans.push(span_of(it.span));
        }
    }
}

fn push_function_params<'a>(
    params: &oxc_ast::ast::FormalParameters<'a>,
    scope: &mut ScopeStack<'a>,
) {
    for p in &params.items {
        push_binding_names(&p.pattern, scope);
    }
    if let Some(rest) = &params.rest {
        push_binding_names(&rest.rest.argument, scope);
    }
}



fn push_block_decls<'a>(stmts: &[Statement<'a>], scope: &mut ScopeStack<'a>) {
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
