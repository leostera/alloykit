//! Oxc AST + SourceMap V3 provenance analysis for React 18/19 and `react-dom/server`.

use crate::codegen::{can_produce_text, element_prefix, element_suffix};
use crate::ir::{
    format_js_number, format_static_style_number, hyphenate_style_name, is_raw_text_element,
    is_unitless_css_prop, is_valid_html_attr_name, is_void_element, map_react_prop_to_html,
    ByteSpan, FastPathJsxSite, FastPathKeyIr, FastPathRefIr, FastPathTagIr, HoistedPropObj,
    HoistedVNode,
    PropHtmlMapping, ReactError, ReactRuntimeRefs, ReactVersion, SsrAttrIr, SsrCallSite,
    SsrHelperFnIr, SsrMode, SsrNodeIr, StaticAttrVal, StyleEntryIr, StyleValueIr,
};
use alloyc_adapter::{AdapterContext, Diagnostic, ExportOrigin};
use alloyc_mir::{
    apply_text_edits, compute_hoist_insert_pos, get_static_string, is_pure_constant_literal,
    push_binding_names, push_stmt_decl_names, unwrap_parens, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, AssignmentOperator, AssignmentTarget, BindingPattern,
    CallExpression, ClassElement, ComputedMemberExpression, Declaration,
    ExportDefaultDeclarationKind, Expression, ForStatementInit, ForStatementLeft, Function,
    FunctionBody, ImportDeclarationSpecifier, ObjectExpression, ObjectPropertyKind, PropertyKey,
    Statement, StaticMemberExpression, UnaryOperator, UpdateExpression, VariableDeclarationKind,
    VariableDeclarator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use rustc_hash::{FxHashMap, FxHashSet};

/// Classification of a detected React / ReactDOM Server binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReactBindingKind {
    Jsx,
    Jsxs,
    JsxDev,
    CreateElement,
    Fragment,
    ForwardRef,
    Memo,
    RenderToString,
    RenderToStaticMarkup,
    ReactNamespace,
    JsxRuntimeNamespace,
    JsxDevRuntimeNamespace,
    ReactDomServerNamespace,
    UnsupportedReactSpecial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CjsModuleKind {
    React,
    JsxRuntime,
    JsxDevRuntime,
    ReactDomServer,
}

/// Detected React & ReactDOM Server module metadata.
#[derive(Debug, Default)]
pub struct ReactModuleInfo {
    pub version: ReactVersion,
    pub bindings: FxHashMap<String, ReactBindingKind>,
    pub(crate) cjs_modules: FxHashMap<String, CjsModuleKind>,
    pub react_dom_server_import_spans: Vec<ByteSpan>,
    pub library_stmt_spans: Vec<ByteSpan>,
    pub has_react_dom_client: bool,
    pub jsx_probe_callee: Option<String>,
    pub react_init_end_offset: usize,
    pub after_imports_offset: usize,
}

impl ReactModuleInfo {
    pub fn has_any_react(&self) -> bool {
        !self.bindings.is_empty()
    }

    pub fn has_any_react_or_cjs(&self) -> bool {
        !self.bindings.is_empty() || !self.cjs_modules.is_empty()
    }

    pub fn has_ssr_bindings(&self) -> bool {
        self.bindings.values().any(|k| {
            matches!(
                k,
                ReactBindingKind::RenderToString
                    | ReactBindingKind::RenderToStaticMarkup
                    | ReactBindingKind::ReactDomServerNamespace
            )
        })
    }

    fn is_in_library_stmt(&self, span: ByteSpan) -> bool {
        self.library_stmt_spans.iter().any(|s| s.contains(span))
    }
}

/// Complete analysis output for one bundle module.
#[derive(Debug, Default)]
pub struct ReactAnalysis {
    pub info: ReactModuleInfo,
    pub ssr_sites: Vec<SsrCallSite>,
    pub ssr_helpers: Vec<SsrHelperFnIr>,
    pub hoisted_vnodes: Vec<HoistedVNode>,
    pub hoisted_props: Vec<HoistedPropObj>,
    pub fast_path_sites: Vec<FastPathJsxSite>,
    pub diagnostics: Vec<Diagnostic>,
    pub can_erase_react_dom_server: bool,
}

/// Main analysis entry point for `ReactAdapter`.
pub fn analyze_react_module(ctx: &AdapterContext<'_>, refs: &ReactRuntimeRefs) -> ReactAnalysis {
    analyze_with_origins(ctx, refs, None)
}

pub(crate) type VNodeOrigins = FxHashMap<ByteSpan, Vec<(usize, ByteSpan)>>;

pub(crate) fn analyze_with_origins(
    ctx: &AdapterContext<'_>,
    refs: &ReactRuntimeRefs,
    origins: Option<&mut VNodeOrigins>,
) -> ReactAnalysis {
    let info = detect_react_module(ctx);
    if !info.has_any_react() {
        return ReactAnalysis {
            info,
            ..ReactAnalysis::default()
        };
    }

    let mut diagnostics = Vec::new();
    let mut ssr_sites = Vec::new();
    let mut ssr_helpers = Vec::new();
    let mut compiled_ssr_spans = Vec::new();
    let mut has_uncompiled_ssr = false;

    if info.has_ssr_bindings() {
        let components = collect_top_level_components(ctx, &info);
        let mut const_jsx_inits = FxHashMap::default();
        collect_const_jsx_inits_in_stmts(&ctx.program.body, &mut const_jsx_inits);
        let mut ssr_walk = SsrProgramWalker {
            ctx,
            info: &info,
            components: &components,
            const_jsx_inits: &const_jsx_inits,
            scope: ScopeStack::new(),
            local_const_jsx: Vec::new(),
            ssr_sites: &mut ssr_sites,
            ssr_helpers: &mut ssr_helpers,
            helper_cache: FxHashMap::default(),
            compiled_ssr_spans: &mut compiled_ssr_spans,
            diagnostics: &mut diagnostics,
            has_uncompiled_ssr: &mut has_uncompiled_ssr,
        };
        ssr_walk.visit_program(ctx.program);
    }

    let can_erase_react_dom_server = info.has_ssr_bindings()
        && !ssr_sites.is_empty()
        && !has_uncompiled_ssr
        && !info.has_react_dom_client;

    let mut hoisted_vnodes = Vec::new();
    let mut hoisted_props = Vec::new();
    let mut fast_path_sites = Vec::new();

    let mut jsx_walk = JsxOptVisitor {
        origins,
        ctx,
        info: &info,
        refs,
        scope: ScopeStack::new(),
        fn_depth: 0,
        compiled_ssr_spans: &compiled_ssr_spans,
        mutated_spans: FxHashSet::default(),
        hoisted_vnodes: &mut hoisted_vnodes,
        hoisted_props: &mut hoisted_props,
        prop_dedup: FxHashMap::default(),
        fast_path_sites: &mut fast_path_sites,
        diagnostics: &mut diagnostics,
    };
    jsx_walk.visit_program(ctx.program);

    ReactAnalysis {
        info,
        ssr_sites,
        ssr_helpers,
        hoisted_vnodes,
        hoisted_props,
        fast_path_sites,
        diagnostics,
        can_erase_react_dom_server,
    }
}

// ---------------------------------------------------------------------------
// 1. Detection & Provenance (ESM + SourceMap V3 + Structural AST Fingerprint)
// ---------------------------------------------------------------------------

struct SymbolScanResult {
    has_react_19: bool,
    has_react_18: bool,
    element_type_vars: FxHashSet<String>,
    fragment_vars: FxHashSet<String>,
}

struct ReactSymbolScanner {
    res: SymbolScanResult,
}

impl<'a> Visit<'a> for ReactSymbolScanner {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(sym_name) = match_symbol_for_call(call) {
            match sym_name.as_str() {
                "react.transitional.element" => self.res.has_react_19 = true,
                "react.element" => self.res.has_react_18 = true,
                _ => {}
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_variable_declarator(&mut self, decl: &VariableDeclarator<'a>) {
        if let BindingPattern::BindingIdentifier(id) = &decl.id
            && let Some(init) = &decl.init
            && let Some(sym) = extract_symbol_for_in_expr(init)
        {
            match sym.as_str() {
                "react.transitional.element" => {
                    self.res.has_react_19 = true;
                    self.res.element_type_vars.insert(id.name.to_string());
                }
                "react.element" => {
                    self.res.has_react_18 = true;
                    self.res.element_type_vars.insert(id.name.to_string());
                }
                "react.fragment" => {
                    self.res.fragment_vars.insert(id.name.to_string());
                }
                _ => {}
            }
        }
        walk::walk_variable_declarator(self, decl);
    }
}

fn match_symbol_for_call(call: &CallExpression<'_>) -> Option<String> {
    let Expression::StaticMemberExpression(mem) = unwrap_parens(&call.callee) else {
        return None;
    };
    let Expression::Identifier(obj) = unwrap_parens(&mem.object) else {
        return None;
    };
    if obj.name.as_str() != "Symbol" || mem.property.name.as_str() != "for" {
        return None;
    }
    let first = call.arguments.first()?.as_expression()?;
    get_static_string(first)
}

fn extract_symbol_for_in_expr(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::CallExpression(c) => match_symbol_for_call(c),
        Expression::ConditionalExpression(c) => {
            extract_symbol_for_in_expr(&c.consequent).or_else(|| extract_symbol_for_in_expr(&c.alternate))
        }
        Expression::LogicalExpression(l) => {
            extract_symbol_for_in_expr(&l.left).or_else(|| extract_symbol_for_in_expr(&l.right))
        }
        _ => None,
    }
}

pub fn detect_react_module(ctx: &AdapterContext<'_>) -> ReactModuleInfo {
    let mut info = ReactModuleInfo::default();
    let mut scanner = ReactSymbolScanner {
        res: SymbolScanResult {
            has_react_19: false,
            has_react_18: false,
            element_type_vars: FxHashSet::default(),
            fragment_vars: FxHashSet::default(),
        },
    };
    scanner.visit_program(ctx.program);

    info.version = if scanner.res.has_react_19 {
        ReactVersion::React19
    } else if scanner.res.has_react_18 {
        ReactVersion::React18
    } else {
        ReactVersion::Unknown
    };

    info.after_imports_offset = compute_hoist_insert_pos(ctx.program);

    let has_react_runtime_markers = scanner.res.has_react_19
        || scanner.res.has_react_18
        || ctx.source.contains("react-dom/server")
        || ctx.source.contains("react-dom-server")
        || ctx.source.contains("react/jsx-runtime");

    let mut cjs = CjsDetectState::default();

    // Seed React bindings, CJS thunks, and React major version from CrossChunkGraph provenance
    // (critical for multi-chunk Vite/Rollup/Rolldown builds where consumer chunks import
    // minified `jsx`/`jsxs`/`React` or CJS thunks from a shared vendor/entry chunk).
    if let Some(prov) = ctx.provenance {
        seed_from_cross_chunk_imports(prov.cross_chunk_imports(), &mut cjs.modules, &mut info);
    }

    for stmt in &ctx.program.body {
        let stmt_span = span_to_byte(stmt.span());
        if let Statement::ImportDeclaration(imp) = stmt {
            collect_esm_import(imp, stmt_span, &mut info);
            continue;
        }

        // Track provenance-identified library statements so we never rewrite React internals.
        // For multi-declarator `var` statements (common in minified Rollup/Rolldown chunks),
        // track provenance per declarator so user components in the same `var` are not skipped.
        let is_multi_var = matches!(
            stmt,
            Statement::VariableDeclaration(vd) if vd.declarations.len() > 1
        );
        if !is_multi_var
            && let Some(prov) = ctx.provenance
        {
            let pkg = prov.pkg_at(stmt_span.start);
            if pkg == "react" || pkg == "react-dom" {
                info.library_stmt_spans.push(stmt_span);
            }
        }

        match stmt {
            Statement::FunctionDeclaration(func) => {
                detect_top_level_function(
                    ctx,
                    func,
                    stmt_span,
                    &scanner.res.element_type_vars,
                    has_react_runtime_markers,
                    &mut info,
                );
            }
            Statement::VariableDeclaration(vd) => {
                for decl in &vd.declarations {
                    let item_span = if is_multi_var {
                        span_to_byte(decl.span())
                    } else {
                        stmt_span
                    };
                    if is_multi_var
                        && let Some(prov) = ctx.provenance
                    {
                        let pkg = prov.pkg_at(item_span.start);
                        if pkg == "react" || pkg == "react-dom" {
                            info.library_stmt_spans.push(item_span);
                        }
                    }
                    detect_top_level_var(
                        ctx,
                        decl,
                        (item_span, stmt_span),
                        &scanner.res,
                        has_react_runtime_markers,
                        &mut cjs,
                        &mut info,
                    );
                }
            }
            Statement::ExpressionStatement(es) => {
                detect_rollup_cjs_export_expr(
                    &es.expression,
                    stmt_span,
                    has_react_runtime_markers,
                    &mut cjs,
                    &mut info,
                );
            }
            _ => {}
        }
    }

    info.cjs_modules = cjs.modules;
    if info.version == ReactVersion::Unknown {
        info.jsx_probe_callee = pick_jsx_probe_callee(&info);
    }
    info
}

#[derive(Default)]
struct CjsDetectState {
    modules: FxHashMap<String, CjsModuleKind>,
    export_objs: FxHashMap<String, ReactBindingKind>,
    module_holders: FxHashMap<String, ReactBindingKind>,
}

fn seed_from_cross_chunk_imports(
    cc: &alloyc_adapter::ChunkImportProvenance,
    cjs_modules: &mut FxHashMap<String, CjsModuleKind>,
    info: &mut ReactModuleInfo,
) {
    for (local, origin) in &cc.symbols {
        apply_cross_chunk_origin(local, origin, cjs_modules, info);
    }
    for (local_ns, ns_origin) in &cc.namespaces {
        match ns_origin.sole_package.as_deref() {
            Some("react/jsx-runtime") => {
                info.bindings
                    .insert(local_ns.clone(), ReactBindingKind::JsxRuntimeNamespace);
            }
            Some("react/jsx-dev-runtime") => {
                info.bindings
                    .insert(local_ns.clone(), ReactBindingKind::JsxDevRuntimeNamespace);
            }
            Some("react") => {
                info.bindings
                    .insert(local_ns.clone(), ReactBindingKind::ReactNamespace);
            }
            Some("react-dom")
                if ns_origin.members.values().any(|m| {
                    matches!(
                        m.original_name.as_deref(),
                        Some("renderToString" | "renderToStaticMarkup")
                    )
                }) =>
            {
                info.bindings
                    .insert(local_ns.clone(), ReactBindingKind::ReactDomServerNamespace);
            }
            _ => {}
        }
        for member in ns_origin.members.values() {
            apply_version_hint(member, info);
        }
    }
}

fn apply_version_hint(origin: &ExportOrigin, info: &mut ReactModuleInfo) {
    match origin.source_path.as_deref() {
        Some("react@19") => {
            info.version = ReactVersion::React19;
        }
        Some("react@18") if info.version == ReactVersion::Unknown => {
            info.version = ReactVersion::React18;
        }
        _ => {}
    }
}

fn apply_cross_chunk_origin(
    local: &str,
    origin: &ExportOrigin,
    cjs_modules: &mut FxHashMap<String, CjsModuleKind>,
    info: &mut ReactModuleInfo,
) {
    let pkg = origin.package.as_str();
    if !matches!(
        pkg,
        "react" | "react/jsx-runtime" | "react/jsx-dev-runtime" | "react-dom"
    ) {
        return;
    }
    apply_version_hint(origin, info);

    if let Some(orig) = origin.original_name.as_deref() {
        match orig {
            "__cjs_react" => {
                cjs_modules.insert(local.to_string(), CjsModuleKind::React);
                return;
            }
            "__cjs_jsx_runtime" => {
                cjs_modules.insert(local.to_string(), CjsModuleKind::JsxRuntime);
                return;
            }
            "__cjs_jsx_dev_runtime" => {
                cjs_modules.insert(local.to_string(), CjsModuleKind::JsxDevRuntime);
                return;
            }
            "__cjs_react_dom_server" => {
                cjs_modules.insert(local.to_string(), CjsModuleKind::ReactDomServer);
                return;
            }
            "jsx" | "jsxProd" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::Jsx);
                return;
            }
            "jsxs" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::Jsxs);
                return;
            }
            "jsxDEV" | "jsxDEVImpl" | "jsxWithValidation" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::JsxDev);
                return;
            }
            "createElement" | "createElementWithValidation" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::CreateElement);
                return;
            }
            "Fragment" | "REACT_FRAGMENT_TYPE" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::Fragment);
                return;
            }
            "forwardRef" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::ForwardRef);
                return;
            }
            "memo" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::Memo);
                return;
            }
            "renderToString" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::RenderToString);
                return;
            }
            "renderToStaticMarkup" => {
                info.bindings
                    .insert(local.to_string(), ReactBindingKind::RenderToStaticMarkup);
                return;
            }
            "createRoot" | "hydrateRoot" | "createPortal" | "flushSync" => {
                info.has_react_dom_client = true;
                return;
            }
            _ => {}
        }
    }

    if origin.is_namespace {
        let ns_kind = match pkg {
            "react/jsx-runtime" => Some(ReactBindingKind::JsxRuntimeNamespace),
            "react/jsx-dev-runtime" => Some(ReactBindingKind::JsxDevRuntimeNamespace),
            "react" => Some(ReactBindingKind::ReactNamespace),
            "react-dom" => Some(ReactBindingKind::ReactDomServerNamespace),
            _ => None,
        };
        if let Some(k) = ns_kind {
            info.bindings.insert(local.to_string(), k);
        }
    }
}

/// Detect Rollup/Vite CJS export assignment chains such as:
/// `F5.Fragment = vJ; F5.jsx = xP; F5.jsxs = xP; _P.exports = F5;`
/// (including comma-chained `SequenceExpression`s).
fn detect_rollup_cjs_export_expr(
    expr: &Expression<'_>,
    stmt_span: ByteSpan,
    has_react_markers: bool,
    cjs: &mut CjsDetectState,
    info: &mut ReactModuleInfo,
) {
    match unwrap_parens(expr) {
        Expression::SequenceExpression(seq) => {
            for item in &seq.expressions {
                detect_rollup_cjs_export_expr(item, stmt_span, has_react_markers, cjs, info);
            }
        }
        Expression::AssignmentExpression(assign)
            if assign.operator == AssignmentOperator::Assign =>
        {
            let AssignmentTarget::StaticMemberExpression(mem) = &assign.left else {
                return;
            };
            let Expression::Identifier(obj_id) = unwrap_parens(&mem.object) else {
                return;
            };
            let obj_name = obj_id.name.as_str();
            let prop_name = mem.property.name.as_str();
            let rhs = unwrap_parens(&assign.right);

            if prop_name == "exports" {
                if let Expression::Identifier(rhs_id) = rhs
                    && let Some(&ns_kind) = cjs
                        .export_objs
                        .get(rhs_id.name.as_str())
                        .or_else(|| info.bindings.get(rhs_id.name.as_str()))
                    && matches!(
                        ns_kind,
                        ReactBindingKind::ReactNamespace
                            | ReactBindingKind::JsxRuntimeNamespace
                            | ReactBindingKind::JsxDevRuntimeNamespace
                            | ReactBindingKind::ReactDomServerNamespace
                    )
                {
                    cjs.module_holders.insert(obj_name.to_string(), ns_kind);
                    info.library_stmt_spans.push(stmt_span);
                    info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
                }
                return;
            }

            let rhs_kind = match rhs {
                Expression::Identifier(id) => info.bindings.get(id.name.as_str()).copied(),
                _ => None,
            };

            let inferred_ns = match prop_name {
                "jsx" | "jsxs"
                    if matches!(rhs_kind, Some(ReactBindingKind::Jsx | ReactBindingKind::Jsxs))
                        || has_react_markers =>
                {
                    Some(ReactBindingKind::JsxRuntimeNamespace)
                }
                "jsxDEV"
                    if matches!(rhs_kind, Some(ReactBindingKind::JsxDev)) || has_react_markers =>
                {
                    Some(ReactBindingKind::JsxDevRuntimeNamespace)
                }
                "createElement"
                    if matches!(rhs_kind, Some(ReactBindingKind::CreateElement))
                        || has_react_markers =>
                {
                    Some(ReactBindingKind::ReactNamespace)
                }
                "renderToString" | "renderToStaticMarkup"
                    if matches!(
                        rhs_kind,
                        Some(
                            ReactBindingKind::RenderToString
                                | ReactBindingKind::RenderToStaticMarkup
                        )
                    ) || has_react_markers =>
                {
                    Some(ReactBindingKind::ReactDomServerNamespace)
                }
                _ => None,
            };

            if let Some(ns_kind) = inferred_ns {
                cjs.export_objs.insert(obj_name.to_string(), ns_kind);
                info.bindings.insert(obj_name.to_string(), ns_kind);
                info.library_stmt_spans.push(stmt_span);
                info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
            }
        }
        _ => {}
    }
}

fn collect_esm_import(
    imp: &oxc_ast::ast::ImportDeclaration<'_>,
    stmt_span: ByteSpan,
    info: &mut ReactModuleInfo,
) {
    let Some(source) = imp.source.value.as_str() else {
        return;
    };
    let Some(specifiers) = &imp.specifiers else {
        if matches!(source, "react-dom" | "react-dom/client") {
            info.has_react_dom_client = true;
        }
        return;
    };

    match source {
        "react" => {
            for spec in specifiers {
                match spec {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                        info.bindings
                            .insert(d.local.name.to_string(), ReactBindingKind::ReactNamespace);
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                        info.bindings
                            .insert(ns.local.name.to_string(), ReactBindingKind::ReactNamespace);
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let imported = s.imported.name().as_str();
                        let local = s.local.name.to_string();
                        match imported {
                            "createElement" => {
                                info.bindings.insert(local, ReactBindingKind::CreateElement);
                            }
                            "Fragment" => {
                                info.bindings.insert(local, ReactBindingKind::Fragment);
                            }
                            "forwardRef" => {
                                info.bindings.insert(local, ReactBindingKind::ForwardRef);
                            }
                            "memo" => {
                                info.bindings.insert(local, ReactBindingKind::Memo);
                            }
                            "Suspense" | "StrictMode" | "Profiler" | "Component"
                            | "PureComponent" | "createContext" | "lazy" => {
                                info.bindings
                                    .insert(local, ReactBindingKind::UnsupportedReactSpecial);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        "react/jsx-runtime" => {
            for spec in specifiers {
                match spec {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                        info.bindings.insert(
                            d.local.name.to_string(),
                            ReactBindingKind::JsxRuntimeNamespace,
                        );
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                        info.bindings.insert(
                            ns.local.name.to_string(),
                            ReactBindingKind::JsxRuntimeNamespace,
                        );
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let imported = s.imported.name().as_str();
                        let local = s.local.name.to_string();
                        match imported {
                            "jsx" => {
                                info.bindings.insert(local, ReactBindingKind::Jsx);
                            }
                            "jsxs" => {
                                info.bindings.insert(local, ReactBindingKind::Jsxs);
                            }
                            "Fragment" => {
                                info.bindings.insert(local, ReactBindingKind::Fragment);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        "react/jsx-dev-runtime" => {
            for spec in specifiers {
                match spec {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                        info.bindings.insert(
                            d.local.name.to_string(),
                            ReactBindingKind::JsxDevRuntimeNamespace,
                        );
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                        info.bindings.insert(
                            ns.local.name.to_string(),
                            ReactBindingKind::JsxDevRuntimeNamespace,
                        );
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let imported = s.imported.name().as_str();
                        let local = s.local.name.to_string();
                        match imported {
                            "jsxDEV" => {
                                info.bindings.insert(local, ReactBindingKind::JsxDev);
                            }
                            "Fragment" => {
                                info.bindings.insert(local, ReactBindingKind::Fragment);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        s if is_react_dom_server_specifier(s) => {
            info.react_dom_server_import_spans.push(stmt_span);
            for spec in specifiers {
                match spec {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                        info.bindings.insert(
                            d.local.name.to_string(),
                            ReactBindingKind::ReactDomServerNamespace,
                        );
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                        info.bindings.insert(
                            ns.local.name.to_string(),
                            ReactBindingKind::ReactDomServerNamespace,
                        );
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let imported = s.imported.name().as_str();
                        let local = s.local.name.to_string();
                        match imported {
                            "renderToString" => {
                                info.bindings
                                    .insert(local, ReactBindingKind::RenderToString);
                            }
                            "renderToStaticMarkup" => {
                                info.bindings
                                    .insert(local, ReactBindingKind::RenderToStaticMarkup);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        "react-dom" | "react-dom/client" => {
            info.has_react_dom_client = true;
        }
        _ => {}
    }
}

fn is_react_dom_server_specifier(s: &str) -> bool {
    matches!(
        s,
        "react-dom/server"
            | "react-dom/server.browser"
            | "react-dom/server.edge"
            | "react-dom/server.node"
            | "react-dom/server.bun"
    )
}

fn detect_top_level_function(
    ctx: &AdapterContext<'_>,
    func: &Function<'_>,
    stmt_span: ByteSpan,
    el_vars: &FxHashSet<String>,
    has_react_markers: bool,
    info: &mut ReactModuleInfo,
) {
    let Some(id) = &func.id else {
        return;
    };
    let name = id.name.as_str();

    if let Some(prov) = ctx.provenance
        && let Some((pkg, orig)) = prov.lookup_symbol(id.span.start as usize)
        && let Some(kind) = classify_provenance_symbol(pkg, orig, info)
    {
        info.bindings.insert(name.to_string(), kind);
        info.library_stmt_spans.push(stmt_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    if let Some(kind) = fingerprint_jsx_function(func, el_vars) {
        info.bindings.insert(name.to_string(), kind);
        info.library_stmt_spans.push(stmt_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    if has_react_markers {
        if name == "renderToString" || name.starts_with("renderToString") {
            info.bindings
                .insert(name.to_string(), ReactBindingKind::RenderToString);
            info.library_stmt_spans.push(stmt_span);
            info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        } else if name == "renderToStaticMarkup" || name.starts_with("renderToStaticMarkup") {
            info.bindings
                .insert(name.to_string(), ReactBindingKind::RenderToStaticMarkup);
            info.library_stmt_spans.push(stmt_span);
            info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        }
    }
}

fn classify_provenance_symbol(
    pkg: &str,
    orig: Option<&str>,
    info: &mut ReactModuleInfo,
) -> Option<ReactBindingKind> {
    let sym = orig?;
    match pkg {
        "react" => match sym {
            "jsx" | "jsxProd" => Some(ReactBindingKind::Jsx),
            "jsxs" => Some(ReactBindingKind::Jsxs),
            "jsxDEV" | "jsxDEVImpl" | "jsxWithValidation" => Some(ReactBindingKind::JsxDev),
            "createElement" | "createElementWithValidation" => {
                Some(ReactBindingKind::CreateElement)
            }
            "Fragment" | "REACT_FRAGMENT_TYPE" => Some(ReactBindingKind::Fragment),
            _ => None,
        },
        "react-dom" => match sym {
            "renderToString" => Some(ReactBindingKind::RenderToString),
            "renderToStaticMarkup" => Some(ReactBindingKind::RenderToStaticMarkup),
            "createRoot" | "hydrateRoot" | "createPortal" | "flushSync" => {
                info.has_react_dom_client = true;
                None
            }
            _ => None,
        },
        _ => None,
    }
}

fn detect_top_level_var(
    ctx: &AdapterContext<'_>,
    decl: &VariableDeclarator<'_>,
    spans: (ByteSpan, ByteSpan),
    scan: &SymbolScanResult,
    has_react_markers: bool,
    cjs: &mut CjsDetectState,
    info: &mut ReactModuleInfo,
) {
    let (item_span, stmt_span) = spans;
    let Some(init) = &decl.init else {
        return;
    };
    let init_u = unwrap_parens(init);

    // Handle destructuring from a known React namespace: `const { jsx, jsxs, Fragment } = ns;`
    if let BindingPattern::ObjectPattern(obj_pat) = &decl.id {
        if let Expression::Identifier(src_id) = init_u
            && let Some(&ns_kind) = info.bindings.get(src_id.name.as_str())
        {
            bind_destructured_namespace(obj_pat, ns_kind, stmt_span, info);
        }
        return;
    }

    let BindingPattern::BindingIdentifier(id) = &decl.id else {
        return;
    };
    let name = id.name.as_str();

    if scan.fragment_vars.contains(name) {
        info.bindings
            .insert(name.to_string(), ReactBindingKind::Fragment);
        info.library_stmt_spans.push(item_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    if let Some(prov) = ctx.provenance
        && let Some((pkg, orig)) = prov.lookup_symbol(id.span.start as usize)
        && let Some(kind) = classify_provenance_symbol(pkg, orig, info)
    {
        info.bindings.insert(name.to_string(), kind);
        info.library_stmt_spans.push(item_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    // CJS module wrapper: `var require_jsx_runtime = __commonJS({ ... })` or Rolldown `o((e=>{...}))`
    if let Some(cjs_kind) =
        detect_cjs_wrapper_kind(ctx, init_u, &scan.element_type_vars, &cjs.modules)
    {
        cjs.modules.insert(name.to_string(), cjs_kind);
        info.library_stmt_spans.push(item_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    // Namespace materialization: `var import_jsx = __toESM(require_jsx())` or `var x = require_jsx()`
    if let Some(ns_kind) = resolve_cjs_ns_init(init_u, &cjs.modules) {
        info.bindings.insert(name.to_string(), ns_kind);
        info.library_stmt_spans.push(item_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    // Rollup CJS module exports read: `var X4 = _P.exports` or `var T = __toESM(TP.exports)`
    if let Some(ns_kind) = resolve_cjs_exports_read(init_u, &cjs.module_holders) {
        info.bindings.insert(name.to_string(), ns_kind);
        info.library_stmt_spans.push(item_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    // Function/arrow expression JSX helper: `var jsx = function(type, config, maybeKey) { ... }`
    if let Expression::FunctionExpression(fe) = init_u
        && let Some(kind) = fingerprint_jsx_function(fe, &scan.element_type_vars)
    {
        info.bindings.insert(name.to_string(), kind);
        info.library_stmt_spans.push(item_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }
    if let Expression::ArrowFunctionExpression(ae) = init_u
        && let Some(kind) = fingerprint_jsx_arrow(ae, &scan.element_type_vars)
    {
        info.bindings.insert(name.to_string(), kind);
        info.library_stmt_spans.push(item_span);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    // Alias / member access from known React binding: `var _jsx = ns.jsx`, `var j = jsx`
    if let Some(kind) = resolve_binding_alias(init_u, &info.bindings) {
        info.bindings.insert(name.to_string(), kind);
        info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        return;
    }

    if has_react_markers && matches!(init_u, Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)) {
        if name == "renderToString" {
            info.bindings
                .insert(name.to_string(), ReactBindingKind::RenderToString);
            info.library_stmt_spans.push(item_span);
            info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        } else if name == "renderToStaticMarkup" {
            info.bindings
                .insert(name.to_string(), ReactBindingKind::RenderToStaticMarkup);
            info.library_stmt_spans.push(item_span);
            info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        }
    }
}

fn resolve_cjs_exports_read(
    expr: &Expression<'_>,
    cjs_module_holders: &FxHashMap<String, ReactBindingKind>,
) -> Option<ReactBindingKind> {
    if let Expression::StaticMemberExpression(mem) = expr
        && mem.property.name.as_str() == "exports"
        && let Expression::Identifier(obj) = unwrap_parens(&mem.object)
        && let Some(&kind) = cjs_module_holders.get(obj.name.as_str())
    {
        return Some(kind);
    }
    if let Expression::CallExpression(call) = expr
        && let Some(first_arg) = call.arguments.first().and_then(Argument::as_expression)
    {
        return resolve_cjs_exports_read(unwrap_parens(first_arg), cjs_module_holders);
    }
    None
}

fn bind_destructured_namespace(
    obj_pat: &oxc_ast::ast::ObjectPattern<'_>,
    ns_kind: ReactBindingKind,
    stmt_span: ByteSpan,
    info: &mut ReactModuleInfo,
) {
    for prop in &obj_pat.properties {
        let Some(key_name) = static_prop_key_name(&prop.key) else {
            continue;
        };
        let BindingPattern::BindingIdentifier(local) = &prop.value else {
            continue;
        };
        if let Some(kind) = lookup_namespace_member(ns_kind, &key_name) {
            info.bindings.insert(local.name.to_string(), kind);
            info.react_init_end_offset = info.react_init_end_offset.max(stmt_span.end);
        }
    }
}

fn lookup_namespace_member(ns_kind: ReactBindingKind, prop: &str) -> Option<ReactBindingKind> {
    match (ns_kind, prop) {
        (ReactBindingKind::JsxRuntimeNamespace, "jsx") => Some(ReactBindingKind::Jsx),
        (ReactBindingKind::JsxRuntimeNamespace, "jsxs") => Some(ReactBindingKind::Jsxs),
        (ReactBindingKind::JsxRuntimeNamespace, "Fragment") => Some(ReactBindingKind::Fragment),
        (ReactBindingKind::JsxDevRuntimeNamespace, "jsxDEV") => Some(ReactBindingKind::JsxDev),
        (ReactBindingKind::JsxDevRuntimeNamespace, "Fragment") => Some(ReactBindingKind::Fragment),
        (ReactBindingKind::ReactNamespace, "createElement") => {
            Some(ReactBindingKind::CreateElement)
        }
        (ReactBindingKind::ReactNamespace, "Fragment") => Some(ReactBindingKind::Fragment),
        (ReactBindingKind::ReactNamespace, "forwardRef") => Some(ReactBindingKind::ForwardRef),
        (ReactBindingKind::ReactNamespace, "memo") => Some(ReactBindingKind::Memo),
        (ReactBindingKind::ReactDomServerNamespace, "renderToString") => {
            Some(ReactBindingKind::RenderToString)
        }
        (ReactBindingKind::ReactDomServerNamespace, "renderToStaticMarkup") => {
            Some(ReactBindingKind::RenderToStaticMarkup)
        }
        _ => None,
    }
}

fn resolve_binding_alias(
    expr: &Expression<'_>,
    bindings: &FxHashMap<String, ReactBindingKind>,
) -> Option<ReactBindingKind> {
    match expr {
        Expression::Identifier(id) => bindings.get(id.name.as_str()).copied(),
        Expression::StaticMemberExpression(mem) => {
            let Expression::Identifier(obj) = unwrap_parens(&mem.object) else {
                return None;
            };
            let &ns_kind = bindings.get(obj.name.as_str())?;
            lookup_namespace_member(ns_kind, mem.property.name.as_str())
        }
        _ => None,
    }
}

fn has_prop_assign(slice: &str, prop: &str) -> bool {
    let needle = format!(".{prop}");
    let bytes = slice.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = slice[start..].find(&needle) {
        let mut idx = start + rel + needle.len();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len()
            && bytes[idx] == b'='
            && bytes.get(idx + 1).copied() != Some(b'=')
        {
            return true;
        }
        start += rel + needle.len();
    }
    false
}

fn detect_cjs_wrapper_kind(
    ctx: &AdapterContext<'_>,
    init: &Expression<'_>,
    _el_vars: &FxHashSet<String>,
    cjs_modules: &FxHashMap<String, CjsModuleKind>,
) -> Option<CjsModuleKind> {
    let Expression::CallExpression(call) = init else {
        return None;
    };
    let slice = &ctx.source[call.span.start as usize..call.span.end as usize];
    let has_react_el = slice.contains("react.transitional.element")
        || slice.contains("react.element")
        || slice.contains("react-jsx-runtime")
        || slice.contains("react-jsx-dev-runtime");

    if (slice.contains("exports.jsxDEV") || has_prop_assign(slice, "jsxDEV")) && has_react_el {
        return Some(CjsModuleKind::JsxDevRuntime);
    }
    if (slice.contains("exports.jsx")
        || slice.contains("exports.jsxs")
        || has_prop_assign(slice, "jsx")
        || has_prop_assign(slice, "jsxs"))
        && has_react_el
    {
        return Some(CjsModuleKind::JsxRuntime);
    }
    if (slice.contains("exports.renderToString")
        || slice.contains("exports.renderToStaticMarkup")
        || (has_prop_assign(slice, "renderToString")
            && has_prop_assign(slice, "renderToStaticMarkup")))
        && (slice.contains("react-dom")
            || slice.contains("<!-- -->")
            || slice.contains("renderToReadableStream")
            || slice.contains("Suspense")
            || has_react_el)
    {
        return Some(CjsModuleKind::ReactDomServer);
    }
    if (slice.contains("exports.createElement") || has_prop_assign(slice, "createElement"))
        && has_react_el
    {
        return Some(CjsModuleKind::React);
    }
    // Esbuild / Rolldown CJS entry-point wrappers delegate
    // `module.exports = require_react_..._production()` (or minified `t.exports=f()`).
    if slice.contains("module.exports") || has_prop_assign(slice, "exports") {
        let mut matched: Option<CjsModuleKind> = None;
        for (fn_name, &kind) in cjs_modules {
            if contains_ident_call(slice, fn_name) {
                // Prefer the most specific runtime if multiple wrappers appear (e.g. server > jsx > react).
                matched = match (matched, kind) {
                    (None, k) => Some(k),
                    (Some(CjsModuleKind::ReactDomServer), _) => Some(CjsModuleKind::ReactDomServer),
                    (_, CjsModuleKind::ReactDomServer) => Some(CjsModuleKind::ReactDomServer),
                    (Some(CjsModuleKind::JsxDevRuntime), _) => Some(CjsModuleKind::JsxDevRuntime),
                    (_, CjsModuleKind::JsxDevRuntime) => Some(CjsModuleKind::JsxDevRuntime),
                    (Some(CjsModuleKind::JsxRuntime), _) => Some(CjsModuleKind::JsxRuntime),
                    (_, CjsModuleKind::JsxRuntime) => Some(CjsModuleKind::JsxRuntime),
                    (prev, _) => prev,
                };
            }
        }
        if matched.is_some() {
            return matched;
        }
    }
    None
}

fn contains_ident_call(haystack: &str, ident: &str) -> bool {
    if ident.is_empty() {
        return false;
    }
    let pat = format!("{ident}(");
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(&pat) {
        let pos = start + rel;
        let prev_is_ident = pos > 0 && {
            let b = bytes[pos - 1];
            b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'.'
        };
        if !prev_is_ident {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn resolve_cjs_ns_init(
    expr: &Expression<'_>,
    cjs_modules: &FxHashMap<String, CjsModuleKind>,
) -> Option<ReactBindingKind> {
    let Expression::CallExpression(call) = expr else {
        return None;
    };
    // Direct call: `require_jsx()`
    if let Expression::Identifier(callee) = unwrap_parens(&call.callee)
        && let Some(&kind) = cjs_modules.get(callee.name.as_str())
    {
        return Some(cjs_kind_to_ns(kind));
    }
    // Wrapped call: `__toESM(require_jsx())` or `__toESM(require_jsx(), 1)`
    if let Some(first_arg) = call.arguments.first().and_then(Argument::as_expression)
        && let Expression::CallExpression(inner) = unwrap_parens(first_arg)
        && let Expression::Identifier(callee) = unwrap_parens(&inner.callee)
        && let Some(&kind) = cjs_modules.get(callee.name.as_str())
    {
        return Some(cjs_kind_to_ns(kind));
    }
    None
}

const fn cjs_kind_to_ns(kind: CjsModuleKind) -> ReactBindingKind {
    match kind {
        CjsModuleKind::React => ReactBindingKind::ReactNamespace,
        CjsModuleKind::JsxRuntime => ReactBindingKind::JsxRuntimeNamespace,
        CjsModuleKind::JsxDevRuntime => ReactBindingKind::JsxDevRuntimeNamespace,
        CjsModuleKind::ReactDomServer => ReactBindingKind::ReactDomServerNamespace,
    }
}

fn fingerprint_jsx_arrow(
    arrow: &oxc_ast::ast::ArrowFunctionExpression<'_>,
    el_vars: &FxHashSet<String>,
) -> Option<ReactBindingKind> {
    let mut fp = JsxFnFingerprintVisitor {
        el_vars,
        returns_react_element: false,
        uses_arguments: false,
        has_is_static_children: false,
        freezes_element: false,
    };
    match &arrow.body {
        ArrowFunctionBody::FunctionBody(fb) => fp.visit_function_body(fb),
        other => {
            if let Some(expr) = other.as_expression()
                && let Expression::ObjectExpression(obj) = unwrap_parens(expr)
                && object_is_react_element_shape(obj, el_vars)
            {
                fp.returns_react_element = true;
            }
        }
    }
    if !fp.returns_react_element {
        return None;
    }
    if arrow.params.items.len() >= 5 || fp.has_is_static_children || fp.freezes_element {
        return Some(ReactBindingKind::JsxDev);
    }
    if arrow.params.rest.is_some() {
        return Some(ReactBindingKind::CreateElement);
    }
    Some(ReactBindingKind::Jsx)
}

/// Fingerprint a bundled/minified React `jsx` / `jsxDEV` / `createElement` function by its return shape.
fn fingerprint_jsx_function(
    func: &Function<'_>,
    el_vars: &FxHashSet<String>,
) -> Option<ReactBindingKind> {
    let body = func.body.as_ref()?;
    let mut fp = JsxFnFingerprintVisitor {
        el_vars,
        returns_react_element: false,
        uses_arguments: false,
        has_is_static_children: false,
        freezes_element: false,
    };
    fp.visit_function_body(body);
    if !fp.returns_react_element {
        return None;
    }
    // Audit #17 P0.9 (`re2`): React development runtimes freeze returned elements via
    // `Object.freeze(element)` (observable via `Object.isFrozen(jsx(...))`). Keep as JsxDev
    // so fast-path unfrozen literal lowering does not violate dev-mode immutability!
    if func.params.items.len() >= 5 || fp.has_is_static_children || fp.freezes_element {
        return Some(ReactBindingKind::JsxDev);
    }
    if fp.uses_arguments || func.params.rest.is_some() {
        return Some(ReactBindingKind::CreateElement);
    }
    Some(ReactBindingKind::Jsx)
}

struct JsxFnFingerprintVisitor<'a> {
    el_vars: &'a FxHashSet<String>,
    returns_react_element: bool,
    uses_arguments: bool,
    has_is_static_children: bool,
    freezes_element: bool,
}

impl<'a> Visit<'a> for JsxFnFingerprintVisitor<'_> {
    fn visit_return_statement(&mut self, stmt: &oxc_ast::ast::ReturnStatement<'a>) {
        if let Some(arg) = &stmt.argument
            && let Expression::ObjectExpression(obj) = unwrap_parens(arg)
            && object_is_react_element_shape(obj, self.el_vars)
        {
            self.returns_react_element = true;
        }
        walk::walk_return_statement(self, stmt);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&me.object)
            && id.name.as_str() == "Object"
            && me.property.name.as_str() == "freeze"
        {
            self.freezes_element = true;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        match id.name.as_str() {
            "arguments" => self.uses_arguments = true,
            "isStaticChildren" => self.has_is_static_children = true,
            _ => {}
        }
    }
}

fn object_is_react_element_shape(
    obj: &ObjectExpression<'_>,
    el_vars: &FxHashSet<String>,
) -> bool {
    let mut has_typeof = false;
    let mut has_type = false;
    let mut has_key = false;
    let mut has_props = false;

    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            continue;
        };
        let Some(k) = static_prop_key_name(&p.key) else {
            continue;
        };
        match k.as_str() {
            "$$typeof" => {
                if let Expression::Identifier(id) = unwrap_parens(&p.value)
                    && el_vars.contains(id.name.as_str())
                {
                    has_typeof = true;
                } else if extract_symbol_for_in_expr(&p.value).is_some_and(|s| {
                    s == "react.element" || s == "react.transitional.element"
                }) {
                    has_typeof = true;
                }
            }
            "type" => has_type = true,
            "key" => has_key = true,
            "props" => has_props = true,
            _ => {}
        }
    }
    has_typeof && has_type && has_key && has_props
}

fn pick_jsx_probe_callee(info: &ReactModuleInfo) -> Option<String> {
    let mut best: Option<String> = None;
    for (name, &kind) in &info.bindings {
        match kind {
            ReactBindingKind::Jsx => return Some(name.clone()),
            ReactBindingKind::Jsxs => {
                if best.is_none() {
                    best = Some(name.clone());
                }
            }
            ReactBindingKind::JsxRuntimeNamespace if best.is_none() => {
                best = Some(format!("{name}.jsx"));
            }
            _ => {}
        }
    }
    best
}

fn classify_react_call(
    callee: &Expression<'_>,
    info: &ReactModuleInfo,
    scope: &ScopeStack<'_>,
) -> Option<ReactBindingKind> {
    let mut expr = unwrap_parens(callee);
    // Support esbuild's `(0, import_jsx_runtime.jsx)(...)` indirect call sequence.
    if let Expression::SequenceExpression(seq) = expr
        && seq.expressions.len() >= 2
        && seq.expressions[..seq.expressions.len() - 1]
            .iter()
            .all(is_pure_constant_literal)
        && let Some(last) = seq.expressions.last()
    {
        expr = unwrap_parens(last);
    }

    match expr {
        Expression::Identifier(id) => {
            if scope.is_shadowed(id.name.as_str()) {
                return None;
            }
            let &kind = info.bindings.get(id.name.as_str())?;
            matches!(
                kind,
                ReactBindingKind::Jsx
                    | ReactBindingKind::Jsxs
                    | ReactBindingKind::JsxDev
                    | ReactBindingKind::CreateElement
                    | ReactBindingKind::RenderToString
                    | ReactBindingKind::RenderToStaticMarkup
            )
            .then_some(kind)
        }
        Expression::StaticMemberExpression(mem) => {
            let Expression::Identifier(obj) = unwrap_parens(&mem.object) else {
                return None;
            };
            if scope.is_shadowed(obj.name.as_str()) {
                return None;
            }
            let &ns_kind = info.bindings.get(obj.name.as_str())?;
            lookup_namespace_member(ns_kind, mem.property.name.as_str())
        }
        _ => None,
    }
}

fn is_fragment_expr(
    expr: &Expression<'_>,
    info: &ReactModuleInfo,
    scope: &ScopeStack<'_>,
) -> bool {
    match unwrap_parens(expr) {
        Expression::Identifier(id) => {
            !scope.is_shadowed(id.name.as_str())
                && info.bindings.get(id.name.as_str()) == Some(&ReactBindingKind::Fragment)
        }
        Expression::StaticMemberExpression(mem) => {
            let Expression::Identifier(obj) = unwrap_parens(&mem.object) else {
                return false;
            };
            !scope.is_shadowed(obj.name.as_str())
                && mem.property.name.as_str() == "Fragment"
                && matches!(
                    info.bindings.get(obj.name.as_str()),
                    Some(
                        ReactBindingKind::ReactNamespace
                            | ReactBindingKind::JsxRuntimeNamespace
                            | ReactBindingKind::JsxDevRuntimeNamespace
                    )
                )
        }
        Expression::CallExpression(c) => {
            match_symbol_for_call(c).is_some_and(|s| s == "react.fragment")
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// 2. Top-Level Component Classification & SSR Analyzer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum ComponentKind<'a> {
    PureFn(PureFnComp<'a>),
    ClassComponent { has_error_boundary: bool },
    ContextObject,
    UnsupportedWrapper(&'static str),
}

#[derive(Debug, Clone)]
struct PureFnComp<'a> {
    name: String,
    params: &'a oxc_ast::ast::FormalParameters<'a>,
    body: CompBody<'a>,
    is_async_or_gen: bool,
    is_closed: bool,
    has_hooks: bool,
    /// True when wrapped in `React.forwardRef(render)`: SSR strips `ref` from props
    /// and passes `ref` (or `null` if omitted) as the 2nd parameter.
    is_forward_ref: bool,
}

#[derive(Debug, Clone, Copy)]
enum CompBody<'a> {
    Expr(&'a Expression<'a>),
    Block(&'a FunctionBody<'a>),
}

fn collect_top_level_components<'a>(
    ctx: &AdapterContext<'a>,
    info: &ReactModuleInfo,
) -> FxHashMap<String, ComponentKind<'a>> {
    let mut written_top_vars: FxHashSet<String> = FxHashSet::default();
    for s in &ctx.program.body {
        alloyc_mir::collect_written_vars_in_stmt(s, &mut written_top_vars);
    }
    let mut map = FxHashMap::default();
    let mut deferred_wrappers: Vec<(String, &'a CallExpression<'a>)> = Vec::new();
    for stmt in &ctx.program.body {
        let stmt_span = span_to_byte(stmt.span());
        if info.is_in_library_stmt(stmt_span) {
            continue;
        }
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id
                    && let Some(c) = build_fn_component(id.name.as_str(), f, info, false)
                {
                    map.insert(id.name.to_string(), ComponentKind::PureFn(c));
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    map.insert(
                        id.name.to_string(),
                        ComponentKind::ClassComponent {
                            has_error_boundary: class_has_error_boundary(c),
                        },
                    );
                }
            }
            Statement::VariableDeclaration(vd) => {
                collect_var_components(
                    vd,
                    &written_top_vars,
                    info,
                    &mut map,
                    &mut deferred_wrappers,
                );
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id
                        && let Some(c) = build_fn_component(id.name.as_str(), f, info, false)
                    {
                        map.insert(id.name.to_string(), ComponentKind::PureFn(c));
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        map.insert(
                            id.name.to_string(),
                            ComponentKind::ClassComponent {
                                has_error_boundary: class_has_error_boundary(c),
                            },
                        );
                    }
                }
                Declaration::VariableDeclaration(vd) => {
                    collect_var_components(
                        vd,
                        &written_top_vars,
                        info,
                        &mut map,
                        &mut deferred_wrappers,
                    );
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(exp) => match &exp.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id
                        && let Some(c) = build_fn_component(id.name.as_str(), f, info, false)
                    {
                        map.insert(id.name.to_string(), ComponentKind::PureFn(c));
                    }
                }
                ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        map.insert(
                            id.name.to_string(),
                            ComponentKind::ClassComponent {
                                has_error_boundary: class_has_error_boundary(c),
                            },
                        );
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    // Resolve wrapped components (`React.forwardRef(Comp)`, `React.memo(Comp)`, nested
    // `React.memo(React.forwardRef(...))`) up to a small fixpoint so order of declarations
    // never prevents unwrapping.
    for _ in 0..4 {
        let mut resolved_any = false;
        let mut remaining = Vec::new();
        for (name, call) in deferred_wrappers {
            if let Some(kind) = classify_wrapper_call(&name, call, info, &map) {
                if !matches!(kind, ComponentKind::UnsupportedWrapper(_)) {
                    resolved_any = true;
                }
                map.insert(name, kind);
            } else {
                remaining.push((name, call));
            }
        }
        deferred_wrappers = remaining;
        if !resolved_any || deferred_wrappers.is_empty() {
            break;
        }
    }
    for (name, call) in deferred_wrappers {
        if let Some(kind) = classify_wrapper_call(&name, call, info, &map) {
            map.insert(name, kind);
        }
    }

    // Refine `is_closed`: pure components whose only free module references are other pure
    // components are also safe to inline & partially evaluate at compile time!
    let pure_names: FxHashSet<String> = map
        .iter()
        .filter_map(|(k, v)| match v {
            ComponentKind::PureFn(c) if !c.has_hooks && !c.is_async_or_gen => Some(k.clone()),
            _ => None,
        })
        .collect();
    for kind in map.values_mut() {
        if let ComponentKind::PureFn(c) = kind
            && !c.is_closed
            && !c.has_hooks
            && !c.is_async_or_gen
        {
            c.is_closed = check_comp_closed_with_peers(c, info, &pure_names);
        }
    }

    map
}

fn check_comp_closed_with_peers(
    comp: &PureFnComp<'_>,
    info: &ReactModuleInfo,
    peers: &FxHashSet<String>,
) -> bool {
    let mut chk = FnClosedCheck {
        scope: ScopeStack::new(),
        info,
        extra_allowed: Some(peers),
        safe: true,
    };
    let mark = chk.scope.mark();
    chk.scope.push(comp.name.as_str());
    for p in &comp.params.items {
        push_binding_names(&p.pattern, &mut chk.scope);
    }
    match comp.body {
        CompBody::Expr(e) => chk.visit_expression(e),
        CompBody::Block(fb) => {
            push_stmt_decl_names(&fb.statements, &mut chk.scope);
            chk.visit_function_body(fb);
        }
    }
    chk.scope.pop_to(mark);
    chk.safe
}

fn build_arrow_component<'a>(
    name: &str,
    arrow: &'a oxc_ast::ast::ArrowFunctionExpression<'a>,
    arrow_expr: &'a Expression<'a>,
    info: &ReactModuleInfo,
    is_forward_ref: bool,
) -> Option<PureFnComp<'a>> {
    let body = match &arrow.body {
        ArrowFunctionBody::FunctionBody(fb) => CompBody::Block(fb),
        other => CompBody::Expr(other.as_expression()?),
    };
    let is_closed = check_arrow_component_closed(arrow, info);
    let has_hooks = expr_contains_react_hook(arrow_expr);
    Some(PureFnComp {
        name: name.to_string(),
        params: &arrow.params,
        body,
        is_async_or_gen: arrow.r#async,
        is_closed,
        has_hooks,
        is_forward_ref,
    })
}

fn collect_var_components<'a>(
    vd: &'a oxc_ast::ast::VariableDeclaration<'a>,
    written_top_vars: &FxHashSet<String>,
    info: &ReactModuleInfo,
    map: &mut FxHashMap<String, ComponentKind<'a>>,
    deferred_wrappers: &mut Vec<(String, &'a CallExpression<'a>)>,
) {
    for decl in &vd.declarations {
        let BindingPattern::BindingIdentifier(id) = &decl.id else {
            continue;
        };
        let Some(init) = &decl.init else {
            continue;
        };
        if vd.kind != VariableDeclarationKind::Const && written_top_vars.contains(id.name.as_str()) {
            continue;
        }
        let init_u = unwrap_parens(init);
        match init_u {
            Expression::ArrowFunctionExpression(arrow) => {
                if let Some(c) = build_arrow_component(id.name.as_str(), arrow, init_u, info, false)
                {
                    map.insert(id.name.to_string(), ComponentKind::PureFn(c));
                }
            }
            Expression::FunctionExpression(f) => {
                if let Some(c) = build_fn_component(id.name.as_str(), f, info, false) {
                    map.insert(id.name.to_string(), ComponentKind::PureFn(c));
                }
            }
            Expression::ClassExpression(c) => {
                map.insert(
                    id.name.to_string(),
                    ComponentKind::ClassComponent {
                        has_error_boundary: class_has_error_boundary(c),
                    },
                );
            }
            Expression::CallExpression(call) => {
                if let Some(kind) = classify_wrapper_call(id.name.as_str(), call, info, map) {
                    if matches!(kind, ComponentKind::UnsupportedWrapper(_)) {
                        // Retry after all top-level components are collected in case the wrapped
                        // identifier was declared later in the file.
                        deferred_wrappers.push((id.name.to_string(), call));
                    } else {
                        map.insert(id.name.to_string(), kind);
                    }
                }
            }
            _ => {}
        }
    }
}

fn build_fn_component<'a>(
    name: &str,
    func: &'a Function<'a>,
    info: &ReactModuleInfo,
    is_forward_ref: bool,
) -> Option<PureFnComp<'a>> {
    let body = func.body.as_ref()?;
    let mut hook_chk = HookDetector { found: false };
    hook_chk.visit_function_body(body);
    let is_closed = check_function_decl_closed(func, info);
    Some(PureFnComp {
        name: name.to_string(),
        params: &func.params,
        body: CompBody::Block(body),
        is_async_or_gen: func.r#async || func.generator,
        is_closed,
        has_hooks: hook_chk.found,
        is_forward_ref,
    })
}

fn check_function_decl_closed(func: &Function<'_>, info: &ReactModuleInfo) -> bool {
    if func.r#async || func.generator {
        return false;
    }
    let mut chk = FnClosedCheck {
        scope: ScopeStack::new(),
        info,
        extra_allowed: None,
        safe: true,
    };
    let mark = chk.scope.mark();
    if let Some(id) = &func.id {
        chk.scope.push(id.name.as_str());
    }
    for p in &func.params.items {
        push_binding_names(&p.pattern, &mut chk.scope);
    }
    if let Some(body) = &func.body {
        push_stmt_decl_names(&body.statements, &mut chk.scope);
        chk.visit_function_body(body);
    }
    chk.scope.pop_to(mark);
    chk.safe
}

fn check_arrow_component_closed(
    arrow: &oxc_ast::ast::ArrowFunctionExpression<'_>,
    info: &ReactModuleInfo,
) -> bool {
    if arrow.r#async {
        return false;
    }
    let mut chk = FnClosedCheck {
        scope: ScopeStack::new(),
        info,
        extra_allowed: None,
        safe: true,
    };
    let mark = chk.scope.mark();
    for p in &arrow.params.items {
        push_binding_names(&p.pattern, &mut chk.scope);
    }
    match &arrow.body {
        ArrowFunctionBody::FunctionBody(fb) => {
            push_stmt_decl_names(&fb.statements, &mut chk.scope);
            chk.visit_function_body(fb);
        }
        other => {
            if let Some(e) = other.as_expression() {
                chk.visit_expression(e);
            }
        }
    }
    chk.scope.pop_to(mark);
    chk.safe
}

struct FnClosedCheck<'a, 'b> {
    scope: ScopeStack<'a>,
    info: &'b ReactModuleInfo,
    extra_allowed: Option<&'b FxHashSet<String>>,
    safe: bool,
}

impl<'a> Visit<'a> for FnClosedCheck<'a, '_> {
    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        self.safe = false;
    }

    fn visit_function(
        &mut self,
        func: &Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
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
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if !self.scope.is_shadowed(name)
            && !alloyc_mir::is_pure_global(name)
            && !self.info.bindings.contains_key(name)
            && !self.extra_allowed.is_some_and(|p| p.contains(name))
        {
            self.safe = false;
        }
    }
}

fn class_has_error_boundary(cls: &oxc_ast::ast::Class<'_>) -> bool {
    cls.body.body.iter().any(|el| {
        if let ClassElement::MethodDefinition(m) = el
            && let Some(name) = static_prop_key_name(&m.key)
        {
            return matches!(name.as_str(), "componentDidCatch" | "getDerivedStateFromError");
        }
        false
    })
}

fn is_react_namespace_expr(expr: &Expression<'_>, info: &ReactModuleInfo) -> bool {
    match unwrap_parens(expr) {
        Expression::Identifier(obj) => {
            info.bindings.get(obj.name.as_str()) == Some(&ReactBindingKind::ReactNamespace)
        }
        // Esbuild CJS interop: `import_react.default.forwardRef(...)`
        Expression::StaticMemberExpression(inner)
            if inner.property.name.as_str() == "default" =>
        {
            matches!(
                unwrap_parens(&inner.object),
                Expression::Identifier(obj)
                    if info.bindings.get(obj.name.as_str()) == Some(&ReactBindingKind::ReactNamespace)
            )
        }
        _ => false,
    }
}

fn unwrap_wrapper_callee<'a>(
    call: &'a CallExpression<'a>,
    info: &ReactModuleInfo,
) -> Option<&'static str> {
    match unwrap_parens(&call.callee) {
        Expression::Identifier(id) => match info.bindings.get(id.name.as_str()) {
            Some(ReactBindingKind::ForwardRef) => Some("forwardRef"),
            Some(ReactBindingKind::Memo) => Some("memo"),
            _ => match id.name.as_str() {
                "createContext" => Some("createContext"),
                "lazy" => Some("lazy"),
                "forwardRef" => Some("forwardRef"),
                "memo" => Some("memo"),
                _ => None,
            },
        },
        Expression::StaticMemberExpression(m) if is_react_namespace_expr(&m.object, info) => {
            match m.property.name.as_str() {
                "createContext" => Some("createContext"),
                "lazy" => Some("lazy"),
                "forwardRef" => Some("forwardRef"),
                "memo" => Some("memo"),
                _ => None,
            }
        }
        _ => None,
    }
}

fn classify_wrapper_call<'a>(
    name: &str,
    call: &'a CallExpression<'a>,
    info: &ReactModuleInfo,
    existing: &FxHashMap<String, ComponentKind<'a>>,
) -> Option<ComponentKind<'a>> {
    let callee_name = unwrap_wrapper_callee(call, info)?;
    match callee_name {
        "createContext" => Some(ComponentKind::ContextObject),
        "lazy" => Some(ComponentKind::UnsupportedWrapper("React.lazy")),
        "forwardRef" => {
            let arg0 = call.arguments.first().and_then(|a| a.as_expression())?;
            let inner = unwrap_parens(arg0);
            match inner {
                Expression::ArrowFunctionExpression(arrow) => {
                    if let Some(c) = build_arrow_component(name, arrow, inner, info, true) {
                        return Some(ComponentKind::PureFn(c));
                    }
                }
                Expression::FunctionExpression(f) => {
                    if let Some(c) = build_fn_component(name, f, info, true) {
                        return Some(ComponentKind::PureFn(c));
                    }
                }
                Expression::Identifier(id) => {
                    if let Some(ComponentKind::PureFn(c)) = existing.get(id.name.as_str())
                        && !c.is_forward_ref
                    {
                        let mut cloned = c.clone();
                        cloned.name = name.to_string();
                        cloned.is_forward_ref = true;
                        return Some(ComponentKind::PureFn(cloned));
                    }
                }
                _ => {}
            }
            Some(ComponentKind::UnsupportedWrapper("React.forwardRef"))
        }
        "memo" => {
            // On SSR (`renderToString` / `renderToStaticMarkup`), React never invokes `compare`
            // and delegates directly to `type.type`.
            let arg0 = call.arguments.first().and_then(|a| a.as_expression())?;
            let inner = unwrap_parens(arg0);
            match inner {
                Expression::ArrowFunctionExpression(arrow) => {
                    if let Some(c) = build_arrow_component(name, arrow, inner, info, false) {
                        return Some(ComponentKind::PureFn(c));
                    }
                }
                Expression::FunctionExpression(f) => {
                    if let Some(c) = build_fn_component(name, f, info, false) {
                        return Some(ComponentKind::PureFn(c));
                    }
                }
                Expression::CallExpression(nested_call) => {
                    if let Some(kind) = classify_wrapper_call(name, nested_call, info, existing) {
                        return Some(kind);
                    }
                }
                Expression::Identifier(id) => {
                    if let Some(kind) = existing.get(id.name.as_str()) {
                        let mut cloned = kind.clone();
                        if let ComponentKind::PureFn(c) = &mut cloned {
                            c.name = name.to_string();
                        }
                        return Some(cloned);
                    }
                }
                _ => {}
            }
            Some(ComponentKind::UnsupportedWrapper("React.memo"))
        }
        _ => None,
    }
}

fn is_react_hook_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 3 && &bytes[..3] == b"use" && bytes[3].is_ascii_uppercase()
}

struct HookDetector {
    found: bool,
}

impl<'a> Visit<'a> for HookDetector {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.found {
            return;
        }
        let name = match unwrap_parens(&call.callee) {
            Expression::Identifier(id) => Some(id.name.as_str()),
            Expression::StaticMemberExpression(m) => Some(m.property.name.as_str()),
            _ => None,
        };
        if name.is_some_and(|n| is_react_hook_name(n) || n == "use") {
            self.found = true;
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

fn expr_contains_react_hook(expr: &Expression<'_>) -> bool {
    let mut det = HookDetector { found: false };
    det.visit_expression(expr);
    det.found
}

fn call_contains_react_hook(call: &CallExpression<'_>) -> bool {
    let mut det = HookDetector { found: false };
    det.visit_call_expression(call);
    det.found
}

/// Walk the program to discover and compile all `renderToString` / `renderToStaticMarkup` sites.
struct SsrProgramWalker<'a, 'b> {
    ctx: &'b AdapterContext<'a>,
    info: &'b ReactModuleInfo,
    components: &'b FxHashMap<String, ComponentKind<'a>>,
    const_jsx_inits: &'b FxHashMap<ByteSpan, &'a Expression<'a>>,
    scope: ScopeStack<'a>,
    local_const_jsx: Vec<FxHashMap<String, ByteSpan>>,
    ssr_sites: &'b mut Vec<SsrCallSite>,
    ssr_helpers: &'b mut Vec<SsrHelperFnIr>,
    helper_cache: FxHashMap<(String, SsrMode), usize>,
    compiled_ssr_spans: &'b mut Vec<ByteSpan>,
    diagnostics: &'b mut Vec<Diagnostic>,
    has_uncompiled_ssr: &'b mut bool,
}

fn collect_const_jsx_inits_in_stmts<'a>(
    stmts: &'a [Statement<'a>],
    out: &mut FxHashMap<ByteSpan, &'a Expression<'a>>,
) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let Some(init) = &d.init {
                        if vd.kind == VariableDeclarationKind::Const
                            && let BindingPattern::BindingIdentifier(id) = &d.id
                        {
                            out.insert(span_to_byte(id.span), unwrap_parens(init));
                        }
                        collect_const_jsx_inits_in_expr(init, out);
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(body) = &f.body {
                    collect_const_jsx_inits_in_stmts(&body.statements, out);
                }
            }
            Statement::ExportDeclaration(e) => match &e.declaration {
                Declaration::FunctionDeclaration(f) => {
                    if let Some(body) = &f.body {
                        collect_const_jsx_inits_in_stmts(&body.statements, out);
                    }
                }
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let Some(init) = &d.init {
                            if vd.kind == VariableDeclarationKind::Const
                                && let BindingPattern::BindingIdentifier(id) = &d.id
                            {
                                out.insert(span_to_byte(id.span), unwrap_parens(init));
                            }
                            collect_const_jsx_inits_in_expr(init, out);
                        }
                    }
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(e) => match &e.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(body) = &f.body {
                        collect_const_jsx_inits_in_stmts(&body.statements, out);
                    }
                }
                decl => {
                    if let Some(expr) = decl.as_expression() {
                        collect_const_jsx_inits_in_expr(expr, out);
                    }
                }
            },
            Statement::BlockStatement(b) => collect_const_jsx_inits_in_stmts(&b.body, out),
            Statement::IfStatement(ifs) => {
                collect_const_jsx_inits_in_stmts(std::slice::from_ref(&ifs.consequent), out);
                if let Some(alt) = &ifs.alternate {
                    collect_const_jsx_inits_in_stmts(std::slice::from_ref(alt), out);
                }
            }
            Statement::TryStatement(ts) => {
                collect_const_jsx_inits_in_stmts(&ts.block.body, out);
                if let Some(h) = &ts.handler {
                    collect_const_jsx_inits_in_stmts(&h.body.body, out);
                }
                if let Some(f) = &ts.finalizer {
                    collect_const_jsx_inits_in_stmts(&f.body, out);
                }
            }
            Statement::ExpressionStatement(es) => collect_const_jsx_inits_in_expr(&es.expression, out),
            Statement::ReturnStatement(rs) => {
                if let Some(arg) = &rs.argument {
                    collect_const_jsx_inits_in_expr(arg, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_const_jsx_inits_in_expr<'a>(
    expr: &'a Expression<'a>,
    out: &mut FxHashMap<ByteSpan, &'a Expression<'a>>,
) {
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(a) => {
            if let ArrowFunctionBody::FunctionBody(fb) = &a.body {
                collect_const_jsx_inits_in_stmts(&fb.statements, out);
            }
        }
        Expression::FunctionExpression(f) => {
            if let Some(body) = &f.body {
                collect_const_jsx_inits_in_stmts(&body.statements, out);
            }
        }
        Expression::CallExpression(c) => {
            collect_const_jsx_inits_in_expr(&c.callee, out);
            for arg in &c.arguments {
                if let Some(e) = arg.as_expression() {
                    collect_const_jsx_inits_in_expr(e, out);
                }
            }
        }
        Expression::ObjectExpression(obj) => {
            for p in &obj.properties {
                match p {
                    ObjectPropertyKind::ObjectProperty(prop) => {
                        collect_const_jsx_inits_in_expr(&prop.value, out);
                    }
                    ObjectPropertyKind::MethodProperty(m) => {
                        if let Some(body) = &m.value.body {
                            collect_const_jsx_inits_in_stmts(&body.statements, out);
                        }
                    }
                    ObjectPropertyKind::SpreadProperty(sp) => {
                        collect_const_jsx_inits_in_expr(&sp.argument, out);
                    }
                }
            }
        }
        _ => {}
    }
}

impl<'a> SsrProgramWalker<'a, '_> {
    fn lookup_local_const_jsx(&self, name: &str) -> Option<&'a Expression<'a>> {
        for frame in self.local_const_jsx.iter().rev() {
            if let Some(&id_span) = frame.get(name) {
                return self.const_jsx_inits.get(&id_span).copied();
            }
        }
        None
    }

    fn collect_local_const_jsx(&self, stmts: &[Statement<'_>]) -> FxHashMap<String, ByteSpan> {
        let mut map = FxHashMap::default();
        if stmts.len() > 256 {
            return map;
        }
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
                let Some(init) = &decl.init else {
                    continue;
                };
                let u = unwrap_parens(init);
                // Track any local `const` whose initializer is or contains a JSX call
                // (e.g. `const tree = <Page .../>` or `const els = items.map(k => <li/>)`).
                if expr_contains_jsx_call(u, self.info, &self.scope) {
                    map.insert(id.name.to_string(), span_to_byte(id.span));
                }
            }
        }
        map
    }

    fn visible_local_jsx_inits(&self) -> FxHashMap<String, &'a Expression<'a>> {
        let mut out = FxHashMap::default();
        for frame in &self.local_const_jsx {
            for (name, id_span) in frame {
                if let Some(&expr) = self.const_jsx_inits.get(id_span) {
                    out.insert(name.clone(), expr);
                }
            }
        }
        out
    }
}

fn is_side_effect_free_jsx_expr(
    expr: &Expression<'_>,
    info: &ReactModuleInfo,
    scope: &ScopeStack<'_>,
) -> bool {
    match unwrap_parens(expr) {
        Expression::Identifier(_)
        | Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        Expression::TemplateLiteral(t) => t
            .expressions
            .iter()
            .all(|e| is_side_effect_free_jsx_expr(e, info, scope)),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(prop) => {
                matches!(
                    prop.key,
                    PropertyKey::StaticIdentifier(_)
                        | PropertyKey::StringLiteral(_)
                        | PropertyKey::NumericLiteral(_)
                ) && is_side_effect_free_jsx_expr(&prop.value, info, scope)
            }
            ObjectPropertyKind::MethodProperty(_) | ObjectPropertyKind::SpreadProperty(_) => false,
        }),
        Expression::ArrayExpression(arr) => arr.elements.iter().all(|el| {
            el.as_expression()
                .is_some_and(|e| is_side_effect_free_jsx_expr(e, info, scope))
        }),
        Expression::CallExpression(call) => is_side_effect_free_jsx_call(call, info, scope),
        _ => false,
    }
}

fn is_side_effect_free_jsx_call(
    call: &CallExpression<'_>,
    info: &ReactModuleInfo,
    scope: &ScopeStack<'_>,
) -> bool {
    matches!(
        classify_react_call(&call.callee, info, scope),
        Some(
            ReactBindingKind::Jsx | ReactBindingKind::Jsxs | ReactBindingKind::CreateElement
        )
    ) && call.arguments.iter().all(|arg| {
        arg.as_expression()
            .is_some_and(|e| is_side_effect_free_jsx_expr(e, info, scope))
    })
}

impl<'a> Visit<'a> for SsrProgramWalker<'a, '_> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        let sp = span_to_byte(stmt.span());
        if self.info.is_in_library_stmt(sp)
            || matches!(stmt, Statement::ImportDeclaration(_))
        {
            return;
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_function(
        &mut self,
        func: &Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let Some(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
            let frame = self.collect_local_const_jsx(&body.statements);
            self.local_const_jsx.push(frame);
            walk::walk_function(self, func, flags);
            self.local_const_jsx.pop();
        } else {
            walk::walk_function(self, func, flags);
        }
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
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.scope);
            let frame = self.collect_local_const_jsx(&fb.statements);
            self.local_const_jsx.push(frame);
            walk::walk_arrow_function_expression(self, arrow);
            self.local_const_jsx.pop();
        } else {
            walk::walk_arrow_function_expression(self, arrow);
        }
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        let frame = self.collect_local_const_jsx(&block.body);
        self.local_const_jsx.push(frame);
        walk::walk_block_statement(self, block);
        self.local_const_jsx.pop();
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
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

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let ssr_mode = match classify_react_call(&call.callee, self.info, &self.scope) {
            Some(ReactBindingKind::RenderToString) => Some(SsrMode::RenderToString),
            Some(ReactBindingKind::RenderToStaticMarkup) => Some(SsrMode::RenderToStaticMarkup),
            _ => None,
        };

        if let Some(mode) = ssr_mode {
            let call_span = span_to_byte(call.span);
            if call.arguments.len() != 1 {
                *self.has_uncompiled_ssr = true;
                self.diagnostics.push(Diagnostic::fallback(
                    "react",
                    "react.ssr.options_unsupported",
                    "renderToString/renderToStaticMarkup with options or 0 args falls back to runtime",
                    Some(call_span.as_tuple()),
                ));
                return;
            }
            let Some(root_expr) = call.arguments[0].as_expression() else {
                *self.has_uncompiled_ssr = true;
                self.diagnostics.push(Diagnostic::fallback(
                    "react",
                    "react.ssr.spread_arg",
                    "spread argument to renderToString/renderToStaticMarkup falls back to runtime",
                    Some(call_span.as_tuple()),
                ));
                return;
            };

            let resolved_root = match unwrap_parens(root_expr) {
                Expression::Identifier(id) => match self.lookup_local_const_jsx(id.name.as_str()) {
                    Some(init) => match unwrap_parens(init) {
                        Expression::CallExpression(c)
                            if is_side_effect_free_jsx_call(c, self.info, &self.scope) =>
                        {
                            init
                        }
                        _ => root_expr,
                    },
                    None => root_expr,
                },
                _ => root_expr,
            };

            let local_jsx_vars = self.visible_local_jsx_inits();
            let mut lowerer = SsrLowerer {
                ctx: self.ctx,
                info: self.info,
                components: self.components,
                local_jsx_vars: &local_jsx_vars,
                mode,
                scope: &self.scope,
                active_components: FxHashSet::default(),
                prop_subst: FxHashMap::default(),
                rest_prop_subst: FxHashMap::default(),
                ssr_helpers: self.ssr_helpers,
                helper_cache: &mut self.helper_cache,
            };
            match lowerer.lower_expr(resolved_root) {
                Ok(root) if !is_opaque_ssr_root(&root) => {
                    self.ssr_sites.push(SsrCallSite {
                        span: call_span,
                        mode,
                        root,
                    });
                    self.compiled_ssr_spans.push(call_span);
                    let mode_label = match mode {
                        SsrMode::RenderToString => "renderToString",
                        SsrMode::RenderToStaticMarkup => "renderToStaticMarkup",
                    };
                    self.diagnostics.push(Diagnostic::compiled(
                        "react",
                        "react.ssr.compiled",
                        format!("Compiled React SSR `{mode_label}` call to zero-VDOM HTML emitter"),
                        Some(call_span.as_tuple()),
                    ));
                }
                Ok(_) => {
                    *self.has_uncompiled_ssr = true;
                    self.diagnostics.push(Diagnostic::fallback(
                        "react",
                        "react.ssr.opaque_root",
                        "opaque expression passed to renderToString/renderToStaticMarkup may evaluate to a React element; falling back to runtime",
                        Some(call_span.as_tuple()),
                    ));
                }
                Err(err) => {
                    *self.has_uncompiled_ssr = true;
                    self.diagnostics.push(Diagnostic::fallback(
                        "react",
                        err.code(),
                        err.to_string(),
                        err.span().or(Some(call_span)).map(ByteSpan::as_tuple),
                    ));
                }
            }
            return;
        }

        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.scope.is_shadowed(id.name.as_str()) {
            return;
        }
        if let Some(
            ReactBindingKind::RenderToString
            | ReactBindingKind::RenderToStaticMarkup
            | ReactBindingKind::ReactDomServerNamespace,
        ) = self.info.bindings.get(id.name.as_str())
        {
            // Any escaping non-call reference prevents erasing `react-dom/server`.
            *self.has_uncompiled_ssr = true;
        }
    }
}

fn is_opaque_ssr_root(node: &SsrNodeIr) -> bool {
    match node {
        SsrNodeIr::DynamicText { definitely_text, .. } => !definitely_text,
        SsrNodeIr::Fragment(children) => children.iter().any(is_opaque_ssr_root),
        SsrNodeIr::Conditional {
            consequent,
            alternate,
            ..
        } => is_opaque_ssr_root(consequent) || is_opaque_ssr_root(alternate),
        SsrNodeIr::LogicalAnd { right, .. } => is_opaque_ssr_root(right),
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum PropSubstVal<'a> {
    Expr(&'a Expression<'a>),
    Null,
}

#[derive(Clone)]
struct PassedProp<'a> {
    key: String,
    val: PropSubstVal<'a>,
    from_rest: bool,
}

struct SsrLowerer<'a, 'b> {
    ctx: &'b AdapterContext<'a>,
    info: &'b ReactModuleInfo,
    components: &'b FxHashMap<String, ComponentKind<'a>>,
    local_jsx_vars: &'b FxHashMap<String, &'a Expression<'a>>,
    mode: SsrMode,
    scope: &'b ScopeStack<'a>,
    active_components: FxHashSet<String>,
    prop_subst: FxHashMap<String, PropSubstVal<'a>>,
    rest_prop_subst: FxHashMap<String, Vec<(String, PropSubstVal<'a>)>>,
    ssr_helpers: &'b mut Vec<SsrHelperFnIr>,
    helper_cache: &'b mut FxHashMap<(String, SsrMode), usize>,
}

impl<'a> SsrLowerer<'a, '_> {
    fn lower_expr(&mut self, expr: &'a Expression<'a>) -> Result<SsrNodeIr, ReactError> {
        let u = unwrap_parens(expr);
        match u {
            Expression::NullLiteral(_) | Expression::BooleanLiteral(_) => Ok(SsrNodeIr::Empty),
            Expression::Identifier(id) => self.lower_identifier(id),
            Expression::StringLiteral(s) => {
                let text = s.value.as_str().ok_or_else(|| {
                    ReactError::fallback(
                        "react.ssr.lone_surrogate",
                        "lone surrogate string literal falls back to runtime SSR",
                        Some(span_to_byte(s.span)),
                    )
                })?;
                Ok(SsrNodeIr::StaticText(text.to_string()))
            }
            Expression::NumericLiteral(n) => {
                Ok(SsrNodeIr::StaticText(format_js_number(n.value)))
            }
            Expression::UnaryExpression(un) => self.lower_unary(un),
            Expression::TemplateLiteral(tpl) if tpl.expressions.is_empty() => {
                let text = get_static_string(u).ok_or_else(|| {
                    ReactError::fallback(
                        "react.ssr.invalid_template",
                        "non-UTF8 template literal falls back",
                        Some(span_to_byte(tpl.span)),
                    )
                })?;
                Ok(SsrNodeIr::StaticText(text))
            }
            Expression::ArrayExpression(arr) => self.lower_array(arr),
            Expression::ConditionalExpression(cond) => self.lower_conditional(cond),
            Expression::LogicalExpression(log)
                if log.operator == oxc_syntax::operator::LogicalOperator::And =>
            {
                let left_js = self.render_expr_js(&log.left);
                let right = self.lower_expr(&log.right)?;
                Ok(SsrNodeIr::LogicalAnd {
                    left_js,
                    right: Box::new(right),
                })
            }
            Expression::CallExpression(call) => self.lower_call(call),
            _ => {
                if expr_contains_react_hook(u) {
                    return Err(ReactError::fallback(
                        "react.ssr.hooks_unsupported",
                        "React hooks are not supported in AOT SSR compilation",
                        Some(span_to_byte(u.span())),
                    ));
                }
                Ok(SsrNodeIr::DynamicText {
                    expr_js: self.render_expr_js(u),
                    definitely_text: is_definitely_text_expr(u),
                })
            }
        }
    }

    fn lower_identifier(
        &mut self,
        id: &oxc_ast::ast::IdentifierReference<'a>,
    ) -> Result<SsrNodeIr, ReactError> {
        let name = id.name.as_str();
        if name == "undefined" {
            return Ok(SsrNodeIr::Empty);
        }
        if let Some(&subst) = self.prop_subst.get(name) {
            // Evaluate caller's argument expression in the caller's scope (NOT the callee's
            // `prop_subst`), preventing self-referential recursion on `<Page title={title} />`
            // and swapped-prop capture on `<Comp a={b} b={a} />`.
            match subst {
                PropSubstVal::Null => return Ok(SsrNodeIr::Empty),
                PropSubstVal::Expr(e) => {
                    let saved = std::mem::take(&mut self.prop_subst);
                    let saved_rest = std::mem::take(&mut self.rest_prop_subst);
                    let res = self.lower_expr(e);
                    self.prop_subst = saved;
                    self.rest_prop_subst = saved_rest;
                    return res;
                }
            }
        }
        // Never stringify a local `const` whose initializer produces JSX elements or arrays of elements!
        if self.local_jsx_vars.contains_key(name) {
            return Err(ReactError::fallback(
                "react.ssr.local_jsx_binding",
                format!("local JSX variable `{name}` used as SSR child falls back to runtime"),
                Some(span_to_byte(id.span)),
            ));
        }
        Ok(SsrNodeIr::DynamicText {
            expr_js: name.to_string(),
            definitely_text: false,
        })
    }

    fn lower_unary(
        &mut self,
        un: &'a oxc_ast::ast::UnaryExpression<'a>,
    ) -> Result<SsrNodeIr, ReactError> {
        if un.operator == UnaryOperator::Void {
            return Ok(SsrNodeIr::Empty);
        }
        if let Expression::NumericLiteral(n) = unwrap_parens(&un.argument) {
            match un.operator {
                UnaryOperator::UnaryNegation => {
                    return Ok(SsrNodeIr::StaticText(format_js_number(-n.value)));
                }
                UnaryOperator::UnaryPlus => {
                    return Ok(SsrNodeIr::StaticText(format_js_number(n.value)));
                }
                _ => {}
            }
        }
        Ok(SsrNodeIr::DynamicText {
            expr_js: self.render_unary_js(un),
            definitely_text: false,
        })
    }

    fn lower_array(
        &mut self,
        arr: &'a oxc_ast::ast::ArrayExpression<'a>,
    ) -> Result<SsrNodeIr, ReactError> {
        let mut children = Vec::with_capacity(arr.elements.len());
        for el in &arr.elements {
            let Some(e) = el.as_expression() else {
                return Err(ReactError::fallback(
                    "react.ssr.spread_children",
                    "spread/elision in JSX children array falls back to runtime SSR",
                    Some(span_to_byte(arr.span)),
                ));
            };
            children.push(self.lower_expr(e)?);
        }
        Ok(SsrNodeIr::Fragment(children))
    }

    fn lower_conditional(
        &mut self,
        cond: &'a oxc_ast::ast::ConditionalExpression<'a>,
    ) -> Result<SsrNodeIr, ReactError> {
        // Static boolean fold when test resolves to a compile-time constant boolean!
        if let Some(StaticAttrVal::Bool(b)) = self.eval_static_attr_val(&cond.test) {
            return if b {
                self.lower_expr(&cond.consequent)
            } else {
                self.lower_expr(&cond.alternate)
            };
        }
        let test_js = self.render_expr_js(&cond.test);
        let consequent = self.lower_expr(&cond.consequent)?;
        let alternate = self.lower_expr(&cond.alternate)?;
        Ok(SsrNodeIr::Conditional {
            test_js,
            consequent: Box::new(consequent),
            alternate: Box::new(alternate),
        })
    }

    fn lower_call(&mut self, call: &'a CallExpression<'a>) -> Result<SsrNodeIr, ReactError> {
        if let Some(kind) = classify_react_call(&call.callee, self.info, self.scope) {
            return match kind {
                ReactBindingKind::Jsx | ReactBindingKind::Jsxs | ReactBindingKind::JsxDev => {
                    self.lower_jsx_call(call, false)
                }
                ReactBindingKind::CreateElement => self.lower_jsx_call(call, true),
                _ => Err(ReactError::fallback(
                    "react.ssr.nested_ssr_call",
                    "nested renderToString call inside JSX falls back to runtime SSR",
                    Some(span_to_byte(call.span)),
                )),
            };
        }

        // Handle `items.map((item, idx?) => <jsx>)` inside SSR!
        if let Some(mapped) = self.try_lower_map_call(call)? {
            return Ok(mapped);
        }

        if call_contains_react_hook(call) {
            return Err(ReactError::fallback(
                "react.ssr.hooks_unsupported",
                "React hooks are not supported in AOT SSR compilation",
                Some(span_to_byte(call.span)),
            ));
        }

        Ok(SsrNodeIr::DynamicText {
            expr_js: self.render_call_js(call),
            definitely_text: is_definitely_text_call(call),
        })
    }

    fn try_lower_map_call(
        &mut self,
        call: &'a CallExpression<'a>,
    ) -> Result<Option<SsrNodeIr>, ReactError> {
        let Expression::StaticMemberExpression(mem) = unwrap_parens(&call.callee) else {
            return Ok(None);
        };
        if mem.property.name.as_str() != "map" || call.arguments.len() != 1 {
            return Ok(None);
        }
        let Some(cb_arg) = call.arguments[0].as_expression() else {
            return Ok(None);
        };
        let Expression::ArrowFunctionExpression(arrow) = unwrap_parens(cb_arg) else {
            return Ok(None);
        };
        if arrow.r#async || arrow.params.rest.is_some() || arrow.params.items.is_empty() || arrow.params.items.len() > 2 {
            return Ok(None);
        }
        let BindingPattern::BindingIdentifier(item_id) = &arrow.params.items[0].pattern else {
            return Ok(None);
        };
        let index_param = if arrow.params.items.len() == 2 {
            let BindingPattern::BindingIdentifier(idx_id) = &arrow.params.items[1].pattern else {
                return Ok(None);
            };
            Some(idx_id.name.to_string())
        } else {
            None
        };
        let body_expr = match &arrow.body {
            ArrowFunctionBody::FunctionBody(fb) => {
                if fb.statements.len() == 1
                    && let Statement::ReturnStatement(ret) = &fb.statements[0]
                    && let Some(arg) = &ret.argument
                {
                    arg
                } else {
                    return Ok(None);
                }
            }
            other => {
                let Some(e) = other.as_expression() else {
                    return Ok(None);
                };
                e
            }
        };
        // Only lower `.map(...)` as MapList when the callback body actually produces JSX.
        if !expr_contains_jsx_call(body_expr, self.info, self.scope) {
            return Ok(None);
        }
        let iterable_js = self.render_expr_js(&mem.object);
        let saved_item = self.prop_subst.remove(item_id.name.as_str());
        let saved_idx = index_param
            .as_deref()
            .and_then(|n| self.prop_subst.remove(n));
        let body_ir = self.lower_expr(body_expr);
        if let Some(prev) = saved_item {
            self.prop_subst.insert(item_id.name.to_string(), prev);
        }
        if let (Some(idx_name), Some(prev)) = (&index_param, saved_idx) {
            self.prop_subst.insert(idx_name.clone(), prev);
        }
        Ok(Some(SsrNodeIr::MapList {
            iterable_js,
            item_param: item_id.name.to_string(),
            index_param,
            body: Box::new(body_ir?),
        }))
    }

    fn lower_jsx_call(
        &mut self,
        call: &'a CallExpression<'a>,
        is_create_element: bool,
    ) -> Result<SsrNodeIr, ReactError> {
        let call_span = span_to_byte(call.span);
        let Some(tag_expr) = call.arguments.first().and_then(Argument::as_expression) else {
            return Err(ReactError::fallback(
                "react.ssr.missing_tag",
                "JSX call missing tag expression",
                Some(call_span),
            ));
        };
        let props_arg = call.arguments.get(1);
        let props_expr = match props_arg {
            Some(arg) => match arg.as_expression() {
                Some(e) => Some(unwrap_parens(e)),
                None => {
                    return Err(ReactError::fallback(
                        "react.ssr.spread_props",
                        "spread argument in JSX call falls back to runtime SSR",
                        Some(call_span),
                    ));
                }
            },
            None => None,
        };
        let extra_children: Vec<&'a Expression<'a>> = if is_create_element && call.arguments.len() > 2 {
            let mut list = Vec::with_capacity(call.arguments.len() - 2);
            for arg in &call.arguments[2..] {
                let Some(e) = arg.as_expression() else {
                    return Err(ReactError::fallback(
                        "react.ssr.spread_children",
                        "spread child in createElement falls back to runtime SSR",
                        Some(call_span),
                    ));
                };
                list.push(e);
            }
            list
        } else {
            Vec::new()
        };

        // Fragment
        if is_fragment_expr(tag_expr, self.info, self.scope) {
            return self.lower_fragment_children(props_expr, &extra_children, call_span);
        }

        // Static intrinsic HTML/SVG element
        if let Some(tag) = get_static_string(tag_expr) {
            return self.lower_intrinsic_element(&tag, props_expr, &extra_children, call_span);
        }

        // Functional component / unsupported special React component
        self.lower_component_element(tag_expr, props_expr, &extra_children, call_span)
    }

    fn lower_fragment_children(
        &mut self,
        props_expr: Option<&'a Expression<'a>>,
        extra_children: &[&'a Expression<'a>],
        call_span: ByteSpan,
    ) -> Result<SsrNodeIr, ReactError> {
        let mut children = Vec::new();
        if let Some(pe) = props_expr {
            match pe {
                Expression::NullLiteral(_) => {}
                Expression::Identifier(id) if id.name.as_str() == "undefined" => {}
                Expression::ObjectExpression(obj) => {
                    for prop in &obj.properties {
                        let ObjectPropertyKind::ObjectProperty(p) = prop else {
                            return Err(ReactError::fallback(
                                "react.ssr.spread_props",
                                "spread props on Fragment falls back to runtime SSR",
                                Some(call_span),
                            ));
                        };
                        let Some(k) = static_prop_key_name(&p.key) else {
                            return Err(ReactError::fallback(
                                "react.ssr.computed_prop",
                                "computed prop on Fragment falls back to runtime SSR",
                                Some(call_span),
                            ));
                        };
                        if k == "children" && extra_children.is_empty() {
                            children.push(self.lower_expr(&p.value)?);
                        }
                    }
                }
                _ => {
                    return Err(ReactError::fallback(
                        "react.ssr.dynamic_props",
                        "non-literal props object on Fragment falls back to runtime SSR",
                        Some(call_span),
                    ));
                }
            }
        }
        for ch in extra_children {
            children.push(self.lower_expr(ch)?);
        }
        Ok(SsrNodeIr::Fragment(children))
    }

    fn lower_intrinsic_element(
        &mut self,
        tag: &str,
        props_expr: Option<&'a Expression<'a>>,
        extra_children: &[&'a Expression<'a>],
        call_span: ByteSpan,
    ) -> Result<SsrNodeIr, ReactError> {
        if !is_valid_html_attr_name(tag) {
            return Err(ReactError::fallback(
                "react.ssr.invalid_tag",
                format!("invalid HTML tag `{tag}` falls back to runtime SSR"),
                Some(call_span),
            ));
        }
        let is_void = is_void_element(tag);
        let mut attrs = Vec::new();
        let mut children = Vec::new();
        let mut has_dangerous_html = false;
        let mut has_children_prop = false;

        if let Some(pe) = props_expr {
            match pe {
                Expression::NullLiteral(_) => {}
                Expression::Identifier(id) if id.name.as_str() == "undefined" => {}
                Expression::ObjectExpression(obj) => {
                    // Expand static rest-prop spreads (`<a {...props} ref={ref}>`) in exact
                    // left-to-right last-wins property order. Entries from `rest_prop_subst`
                    // evaluate in caller scope (not the callee's `prop_subst`).
                    let mut expanded: Vec<(String, PropSubstVal<'a>, bool)> =
                        Vec::with_capacity(obj.properties.len());
                    for prop in &obj.properties {
                        match prop {
                            ObjectPropertyKind::ObjectProperty(p) => {
                                let Some(prop_name) = static_prop_key_name(&p.key) else {
                                    return Err(ReactError::fallback(
                                        "react.ssr.computed_prop",
                                        "computed property key on JSX element falls back to runtime SSR",
                                        Some(call_span),
                                    ));
                                };
                                expanded.push((prop_name, PropSubstVal::Expr(&p.value), false));
                            }
                            ObjectPropertyKind::SpreadProperty(sp) => {
                                if let Expression::Identifier(id) = unwrap_parens(&sp.argument)
                                    && let Some(rest_entries) =
                                        self.rest_prop_subst.get(id.name.as_str())
                                {
                                    for (rk, rv) in rest_entries {
                                        expanded.push((rk.clone(), *rv, true));
                                    }
                                } else {
                                    return Err(ReactError::fallback(
                                        "react.ssr.spread_props",
                                        "spread props on JSX element falls back to runtime SSR",
                                        Some(call_span),
                                    ));
                                }
                            }
                            ObjectPropertyKind::MethodProperty(_) => {
                                return Err(ReactError::fallback(
                                    "react.ssr.spread_props",
                                    "method property on JSX element falls back to runtime SSR",
                                    Some(call_span),
                                ));
                            }
                        }
                    }

                    // Deduplicate keys preserving JS object-spread property order:
                    // first occurrence determines position, last occurrence determines value.
                    let mut merged: Vec<(String, PropSubstVal<'a>, bool)> =
                        Vec::with_capacity(expanded.len());
                    for (k, v, from_rest) in expanded {
                        if let Some(slot) = merged.iter_mut().find(|(ek, _, _)| *ek == k) {
                            slot.1 = v;
                            slot.2 = from_rest;
                        } else {
                            merged.push((k, v, from_rest));
                        }
                    }

                    for (prop_name, prop_val, from_rest) in merged {
                        let saved_subst = if from_rest {
                            Some((
                                std::mem::take(&mut self.prop_subst),
                                std::mem::take(&mut self.rest_prop_subst),
                            ))
                        } else {
                            None
                        };
                        let step_res: Result<(), ReactError> = (|| {
                            if prop_name == "children" {
                                if extra_children.is_empty() {
                                    has_children_prop = true;
                                    match prop_val {
                                        PropSubstVal::Null => {}
                                        PropSubstVal::Expr(e) => {
                                            children.push(
                                                self.lower_child_for_tag(tag, e, call_span)?,
                                            );
                                        }
                                    }
                                }
                                return Ok(());
                            }
                            if prop_name == "dangerouslySetInnerHTML" {
                                has_dangerous_html = true;
                                if let PropSubstVal::Expr(e) = prop_val {
                                    children.push(self.lower_dangerous_html(e, call_span)?);
                                }
                                return Ok(());
                            }
                            if prop_name == "style" {
                                if let PropSubstVal::Expr(e) = prop_val
                                    && let Some(style_attr) = self.lower_style_prop(e)?
                                {
                                    attrs.push(style_attr);
                                }
                                return Ok(());
                            }
                            match map_react_prop_to_html(tag, &prop_name) {
                                PropHtmlMapping::Ignored => {}
                                PropHtmlMapping::Unsupported { reason } => {
                                    return Err(ReactError::fallback(
                                        "react.ssr.unsupported_prop",
                                        reason,
                                        Some(call_span),
                                    ));
                                }
                                PropHtmlMapping::Mapped { html_name, kind } => {
                                    let attr = match prop_val {
                                        PropSubstVal::Null => SsrAttrIr::Static {
                                            html_name,
                                            kind,
                                            value: StaticAttrVal::Nullish,
                                        },
                                        PropSubstVal::Expr(e) => {
                                            self.lower_attr(html_name, kind, e)
                                        }
                                    };
                                    attrs.push(attr);
                                }
                            }
                            Ok(())
                        })();
                        if let Some((prev_p, prev_r)) = saved_subst {
                            self.prop_subst = prev_p;
                            self.rest_prop_subst = prev_r;
                        }
                        step_res?;
                    }
                }
                _ => {
                    return Err(ReactError::fallback(
                        "react.ssr.dynamic_props",
                        "dynamic non-object props on JSX element falls back to runtime SSR",
                        Some(call_span),
                    ));
                }
            }
        }

        for ch in extra_children {
            has_children_prop = true;
            children.push(self.lower_child_for_tag(tag, ch, call_span)?);
        }

        if has_dangerous_html && has_children_prop {
            return Err(ReactError::fallback(
                "react.ssr.children_and_dangerous_html",
                "element with both children and dangerouslySetInnerHTML falls back to runtime SSR",
                Some(call_span),
            ));
        }
        if is_void && (!children.is_empty()) {
            return Err(ReactError::fallback(
                "react.ssr.void_with_children",
                format!("void element `<{tag}>` with children falls back to runtime SSR"),
                Some(call_span),
            ));
        }

        // React 19 SSR emits `<input>`'s `value`/`defaultValue` and `checked`/`defaultChecked`
        // after all other attributes (order: normal attrs, `checked`, `value`).
        if tag == "input" {
            let mut deferred_checked = Vec::new();
            let mut deferred_value = Vec::new();
            let mut normal = Vec::with_capacity(attrs.len());
            for attr in attrs {
                let name = match &attr {
                    SsrAttrIr::Static { html_name, .. }
                    | SsrAttrIr::Dynamic { html_name, .. } => Some(html_name.as_str()),
                    _ => None,
                };
                match name {
                    Some("checked") => deferred_checked.push(attr),
                    Some("value") => deferred_value.push(attr),
                    _ => normal.push(attr),
                }
            }
            normal.extend(deferred_checked);
            normal.extend(deferred_value);
            attrs = normal;
        }

        Ok(SsrNodeIr::Element {
            tag: tag.to_string(),
            is_void,
            attrs,
            children,
        })
    }

    fn lower_child_for_tag(
        &mut self,
        tag: &str,
        expr: &'a Expression<'a>,
        call_span: ByteSpan,
    ) -> Result<SsrNodeIr, ReactError> {
        if is_raw_text_element(tag) {
            if let Some(s) = get_static_string(expr) {
                return Ok(SsrNodeIr::RawHtml(s));
            }
            return Err(ReactError::fallback(
                "react.ssr.raw_text_dynamic",
                format!("dynamic child inside `<{tag}>` falls back to runtime SSR"),
                Some(call_span),
            ));
        }
        self.lower_expr(expr)
    }

    fn lower_dangerous_html(
        &mut self,
        val: &'a Expression<'a>,
        call_span: ByteSpan,
    ) -> Result<SsrNodeIr, ReactError> {
        let u = unwrap_parens(val);
        let Expression::ObjectExpression(obj) = u else {
            return Err(ReactError::fallback(
                "react.ssr.dynamic_dangerous_html",
                "non-literal dangerouslySetInnerHTML object falls back to runtime SSR",
                Some(call_span),
            ));
        };
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return Err(ReactError::fallback(
                    "react.ssr.dynamic_dangerous_html",
                    "spread in dangerouslySetInnerHTML falls back to runtime SSR",
                    Some(call_span),
                ));
            };
            if static_prop_key_name(&p.key).as_deref() == Some("__html") {
                if let Some(s) = self.eval_static_string_with_subst(&p.value) {
                    return Ok(SsrNodeIr::RawHtml(s));
                }
                return Ok(SsrNodeIr::DynamicRawHtml(self.render_expr_js(&p.value)));
            }
        }
        Ok(SsrNodeIr::Empty)
    }

    fn lower_attr(
        &self,
        html_name: String,
        kind: crate::ir::AttrKind,
        val: &'a Expression<'a>,
    ) -> SsrAttrIr {
        if let Some(static_val) = self.eval_static_attr_val(val) {
            return SsrAttrIr::Static {
                html_name,
                kind,
                value: static_val,
            };
        }
        SsrAttrIr::Dynamic {
            html_name,
            kind,
            expr_js: self.render_expr_js(val),
        }
    }

    fn eval_static_attr_val(&self, expr: &'a Expression<'a>) -> Option<StaticAttrVal> {
        let u = unwrap_parens(expr);
        match u {
            Expression::NullLiteral(_) => Some(StaticAttrVal::Nullish),
            Expression::BooleanLiteral(b) => Some(StaticAttrVal::Bool(b.value)),
            Expression::StringLiteral(s) => Some(StaticAttrVal::Str(s.value.as_str()?.to_string())),
            Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                Some(StaticAttrVal::Str(get_static_string(u)?))
            }
            Expression::NumericLiteral(n) => Some(StaticAttrVal::Num(n.value)),
            Expression::UnaryExpression(un) => match un.operator {
                UnaryOperator::Void => Some(StaticAttrVal::Nullish),
                UnaryOperator::UnaryNegation => {
                    if let Expression::NumericLiteral(n) = unwrap_parens(&un.argument) {
                        Some(StaticAttrVal::Num(-n.value))
                    } else {
                        None
                    }
                }
                UnaryOperator::UnaryPlus => {
                    if let Expression::NumericLiteral(n) = unwrap_parens(&un.argument) {
                        Some(StaticAttrVal::Num(n.value))
                    } else {
                        None
                    }
                }
                _ => None,
            },
            Expression::Identifier(id) => {
                if id.name.as_str() == "undefined" {
                    return Some(StaticAttrVal::Nullish);
                }
                match self.prop_subst.get(id.name.as_str()) {
                    Some(PropSubstVal::Null) => return Some(StaticAttrVal::Nullish),
                    Some(&PropSubstVal::Expr(subst))
                        if !matches!(unwrap_parens(subst), Expression::Identifier(_)) =>
                    {
                        return self.eval_static_attr_val(subst);
                    }
                    _ => {}
                }
                None
            }
            Expression::ConditionalExpression(cond) => {
                if let Some(StaticAttrVal::Bool(b)) = self.eval_static_attr_val(&cond.test) {
                    if b {
                        self.eval_static_attr_val(&cond.consequent)
                    } else {
                        self.eval_static_attr_val(&cond.alternate)
                    }
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn eval_static_string_with_subst(&self, expr: &'a Expression<'a>) -> Option<String> {
        if let Some(s) = get_static_string(expr) {
            return Some(s);
        }
        if let Expression::Identifier(id) = unwrap_parens(expr)
            && let Some(&PropSubstVal::Expr(subst)) = self.prop_subst.get(id.name.as_str())
            && !matches!(unwrap_parens(subst), Expression::Identifier(_))
        {
            return self.eval_static_string_with_subst(subst);
        }
        None
    }

    fn lower_style_prop(
        &self,
        val: &'a Expression<'a>,
    ) -> Result<Option<SsrAttrIr>, ReactError> {
        let u = unwrap_parens(val);
        if matches!(u, Expression::NullLiteral(_))
            || matches!(u, Expression::Identifier(id) if id.name.as_str() == "undefined")
        {
            return Ok(None);
        }
        if let Expression::Identifier(id) = u {
            match self.prop_subst.get(id.name.as_str()) {
                Some(PropSubstVal::Null) => return Ok(None),
                Some(&PropSubstVal::Expr(subst))
                    if !matches!(unwrap_parens(subst), Expression::Identifier(_)) =>
                {
                    return self.lower_style_prop(subst);
                }
                _ => {}
            }
        }
        let Expression::ObjectExpression(obj) = u else {
            return Ok(Some(SsrAttrIr::StyleExpr(self.render_expr_js(u))));
        };

        let mut entries = Vec::with_capacity(obj.properties.len());
        let mut all_static = true;

        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                // Spread inside style object -> delegate to inline `__ak_rx_style(expr)` helper!
                return Ok(Some(SsrAttrIr::StyleExpr(self.render_expr_js(u))));
            };
            let Some(js_name) = static_prop_key_name(&p.key) else {
                return Ok(Some(SsrAttrIr::StyleExpr(self.render_expr_js(u))));
            };
            let css_name = hyphenate_style_name(&js_name);
            let is_custom = js_name.starts_with("--");
            let unitless = is_unitless_css_prop(&js_name);

            if let Some(static_val) = self.eval_static_attr_val(&p.value) {
                match static_val {
                    StaticAttrVal::Nullish | StaticAttrVal::Bool(_) => continue,
                    StaticAttrVal::Str(s) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        entries.push(StyleEntryIr {
                            css_name,
                            value: StyleValueIr::Static(trimmed.to_string()),
                        });
                    }
                    StaticAttrVal::Num(n) => {
                        let Some(formatted) = format_static_style_number(&js_name, n) else {
                            return Err(ReactError::InvalidStyle { property: js_name });
                        };
                        entries.push(StyleEntryIr {
                            css_name,
                            value: StyleValueIr::Static(formatted),
                        });
                    }
                }
            } else {
                all_static = false;
                entries.push(StyleEntryIr {
                    css_name,
                    value: StyleValueIr::Dynamic {
                        expr_js: self.render_expr_js(&p.value),
                        unitless,
                        is_custom_prop: is_custom,
                    },
                });
            }
        }

        if entries.is_empty() {
            return Ok(None);
        }
        if all_static {
            let css: Vec<String> = entries
                .iter()
                .filter_map(|e| match &e.value {
                    StyleValueIr::Static(v) => Some(format!("{}:{v}", e.css_name)),
                    StyleValueIr::Dynamic { .. } => None,
                })
                .collect();
            return Ok(Some(SsrAttrIr::StyleStatic(css.join(";"))));
        }
        Ok(Some(SsrAttrIr::StyleDynamic(entries)))
    }

    fn lower_component_element(
        &mut self,
        tag_expr: &'a Expression<'a>,
        props_expr: Option<&'a Expression<'a>>,
        extra_children: &[&'a Expression<'a>],
        call_span: ByteSpan,
    ) -> Result<SsrNodeIr, ReactError> {
        let u = unwrap_parens(tag_expr);

        // Context.Provider / Context.Consumer / React.Suspense / React.StrictMode
        if let Expression::StaticMemberExpression(mem) = u {
            let prop = mem.property.name.as_str();
            if matches!(prop, "Provider" | "Consumer") {
                return Err(ReactError::fallback(
                    "react.ssr.context_unsupported",
                    "React Context Provider/Consumer falls back to runtime SSR",
                    Some(call_span),
                ));
            }
            if matches!(prop, "Suspense" | "StrictMode" | "Profiler") {
                return Err(ReactError::fallback(
                    "react.ssr.unsupported_component",
                    format!("React.{prop} falls back to runtime SSR"),
                    Some(call_span),
                ));
            }
            return Err(ReactError::fallback(
                "react.ssr.dynamic_tag",
                "member expression component tag falls back to runtime SSR",
                Some(call_span),
            ));
        }

        let Expression::Identifier(comp_id) = u else {
            return Err(ReactError::fallback(
                "react.ssr.dynamic_tag",
                "dynamic JSX tag expression falls back to runtime SSR",
                Some(call_span),
            ));
        };
        let comp_name = comp_id.name.as_str();

        if self.info.bindings.get(comp_name) == Some(&ReactBindingKind::UnsupportedReactSpecial) {
            return Err(ReactError::fallback(
                "react.ssr.unsupported_component",
                format!("React `{comp_name}` falls back to runtime SSR"),
                Some(call_span),
            ));
        }

        let Some(comp_kind) = self.components.get(comp_name) else {
            return Err(ReactError::fallback(
                "react.ssr.dynamic_tag",
                format!("unknown or dynamic component `{comp_name}` falls back to runtime SSR"),
                Some(call_span),
            ));
        };

        match comp_kind {
            ComponentKind::ClassComponent { has_error_boundary } => {
                let code = if *has_error_boundary {
                    "react.ssr.error_boundary"
                } else {
                    "react.ssr.class_component"
                };
                Err(ReactError::fallback(
                    code,
                    format!("class component `{comp_name}` falls back to runtime SSR"),
                    Some(call_span),
                ))
            }
            ComponentKind::ContextObject => Err(ReactError::fallback(
                "react.ssr.context_unsupported",
                format!("React Context `{comp_name}` falls back to runtime SSR"),
                Some(call_span),
            )),
            ComponentKind::UnsupportedWrapper(wrapper) => Err(ReactError::fallback(
                "react.ssr.unsupported_component",
                format!("{wrapper} component `{comp_name}` falls back to runtime SSR"),
                Some(call_span),
            )),
            ComponentKind::PureFn(comp) => {
                self.lower_pure_fn_component(comp, props_expr, extra_children, call_span)
            }
        }
    }

    fn lower_pure_fn_component(
        &mut self,
        comp: &PureFnComp<'a>,
        props_expr: Option<&'a Expression<'a>>,
        extra_children: &[&'a Expression<'a>],
        call_span: ByteSpan,
    ) -> Result<SsrNodeIr, ReactError> {
        if comp.is_async_or_gen {
            return Err(ReactError::fallback(
                "react.ssr.async_component",
                format!("async/generator component `{}` falls back to runtime SSR", comp.name),
                Some(call_span),
            ));
        }
        if comp.has_hooks {
            return Err(ReactError::fallback(
                "react.ssr.hooks_unsupported",
                format!("component `{}` uses React hooks and falls back to runtime SSR", comp.name),
                Some(call_span),
            ));
        }
        if !self.active_components.insert(comp.name.clone()) {
            return Err(ReactError::fallback(
                "react.ssr.recursive_component",
                format!("recursive component `{}` falls back to runtime SSR", comp.name),
                Some(call_span),
            ));
        }

        let res = self.lower_pure_fn_component_inner(comp, props_expr, extra_children, call_span);
        self.active_components.remove(&comp.name);
        res
    }

    fn lower_pure_fn_component_inner(
        &mut self,
        comp: &PureFnComp<'a>,
        props_expr: Option<&'a Expression<'a>>,
        extra_children: &[&'a Expression<'a>],
        call_span: ByteSpan,
    ) -> Result<SsrNodeIr, ReactError> {
        let max_params = if comp.is_forward_ref { 2 } else { 1 };
        if comp.params.rest.is_some() || comp.params.items.len() > max_params {
            return Err(ReactError::fallback(
                "react.ssr.complex_component",
                format!("component `{}` has unsupported parameter signature", comp.name),
                Some(call_span),
            ));
        }

        // Extract ordered static props from the call site (expanding any inlined rest-props).
        let (mut passed_ordered, has_rest_spread) =
            self.extract_passed_props_ordered(props_expr, extra_children, call_span)?;

        // For `React.forwardRef(render)`: React strips `ref` from `props` and passes it as the
        // 2nd argument (`null` when omitted).
        let passed_ref: Option<(PropSubstVal<'a>, bool)> = if comp.is_forward_ref {
            let mut ref_found = None;
            passed_ordered.retain(|p| {
                if p.key == "ref" {
                    ref_found = Some((p.val, p.from_rest));
                    false
                } else {
                    true
                }
            });
            ref_found
        } else {
            None
        };

        // Check if component can be directly inlined & partially evaluated (closed, single return
        // expr, no complex local statements, and every passed dynamic prop is pure/simple).
        if let Some(inlined) =
            self.try_inline_pure_component(comp, &passed_ordered, passed_ref)?
        {
            return Ok(inlined);
        }

        // Otherwise compile into a module-scope SSR helper function preserving exact lexical scope!
        let helper_id = self.compile_component_helper(comp, call_span)?;
        if !extra_children.is_empty() {
            return Err(ReactError::fallback(
                "react.ssr.complex_component",
                format!(
                    "createElement extra children on helper component `{}` falls back",
                    comp.name
                ),
                Some(call_span),
            ));
        }
        let arg_js = if has_rest_spread || (comp.is_forward_ref && passed_ref.is_some()) {
            self.render_props_object_js(&passed_ordered)
        } else {
            match props_expr {
                None | Some(Expression::NullLiteral(_)) => "{}".to_string(),
                Some(Expression::Identifier(id)) if id.name.as_str() == "undefined" => {
                    "{}".to_string()
                }
                Some(pe) => self.render_expr_js(pe),
            }
        };
        let mut args_js = vec![arg_js];
        if comp.is_forward_ref && comp.params.items.len() >= 2 {
            let ref_js = match passed_ref {
                None | Some((PropSubstVal::Null, _)) => "null".to_string(),
                Some((PropSubstVal::Expr(e), from_rest)) => {
                    if from_rest {
                        let sp = e.span();
                        self.ctx.source[sp.start as usize..sp.end as usize].to_string()
                    } else {
                        self.render_expr_js(e)
                    }
                }
            };
            args_js.push(ref_js);
        }
        Ok(SsrNodeIr::HelperCall { helper_id, args_js })
    }

    fn resolve_prop_subst_val(
        &self,
        val: PropSubstVal<'a>,
        from_rest: bool,
    ) -> Option<PropSubstVal<'a>> {
        if from_rest {
            return Some(val);
        }
        match val {
            PropSubstVal::Null => Some(PropSubstVal::Null),
            PropSubstVal::Expr(e) => {
                if !is_safe_inline_subst_expr(e) {
                    return None;
                }
                if self.prop_subst.is_empty() {
                    return Some(PropSubstVal::Expr(e));
                }
                if let Expression::Identifier(id) = unwrap_parens(e) {
                    if let Some(&mapped) = self.prop_subst.get(id.name.as_str()) {
                        return Some(mapped);
                    }
                    return Some(PropSubstVal::Expr(e));
                }
                // Complex expression passed from inside an already-inlined component: only inline
                // if it does not reference any of the outer component's substituted props.
                if expr_references_any_key(e, &self.prop_subst) {
                    return None;
                }
                Some(PropSubstVal::Expr(e))
            }
        }
    }

    fn try_inline_pure_component(
        &mut self,
        comp: &PureFnComp<'a>,
        passed_ordered: &[PassedProp<'a>],
        passed_ref: Option<(PropSubstVal<'a>, bool)>,
    ) -> Result<Option<SsrNodeIr>, ReactError> {
        if !comp.is_closed {
            return Ok(None);
        }
        let ret_expr = match comp.body {
            CompBody::Expr(e) => e,
            CompBody::Block(fb) => {
                if fb.statements.len() == 1
                    && let Statement::ReturnStatement(ret) = &fb.statements[0]
                    && let Some(arg) = &ret.argument
                {
                    arg
                } else {
                    return Ok(None);
                }
            }
        };

        let mut passed_map: FxHashMap<&str, (PropSubstVal<'a>, bool)> = FxHashMap::default();
        for p in passed_ordered {
            passed_map.insert(p.key.as_str(), (p.val, p.from_rest));
        }

        let mut new_subst: FxHashMap<String, PropSubstVal<'a>> = FxHashMap::default();
        let mut new_rest_subst: FxHashMap<String, Vec<(String, PropSubstVal<'a>)>> =
            FxHashMap::default();

        if let Some(param) = comp.params.items.first() {
            match &param.pattern {
                BindingPattern::ObjectPattern(obj_pat) => {
                    let mut consumed_keys: FxHashSet<String> = FxHashSet::default();
                    for prop in &obj_pat.properties {
                        let Some(key_name) = static_prop_key_name(&prop.key) else {
                            return Ok(None);
                        };
                        consumed_keys.insert(key_name.clone());
                        let (bind_name, default_expr) = match &prop.value {
                            BindingPattern::BindingIdentifier(id) => (id.name.as_str(), None),
                            BindingPattern::AssignmentPattern(ap) => {
                                let BindingPattern::BindingIdentifier(id) = &ap.left else {
                                    return Ok(None);
                                };
                                (id.name.as_str(), Some(&ap.right))
                            }
                            _ => return Ok(None),
                        };
                        if let Some(&(val, from_rest)) = passed_map.get(key_name.as_str()) {
                            let Some(resolved) = self.resolve_prop_subst_val(val, from_rest) else {
                                return Ok(None);
                            };
                            new_subst.insert(bind_name.to_string(), resolved);
                        } else if let Some(def) = default_expr {
                            if !is_safe_inline_subst_expr(def) {
                                return Ok(None);
                            }
                            new_subst.insert(bind_name.to_string(), PropSubstVal::Expr(def));
                        } else {
                            // Missing prop without default -> can't safely omit unless handled by helper
                            return Ok(None);
                        }
                    }

                    if let Some(rest_el) = &obj_pat.rest {
                        let BindingPattern::BindingIdentifier(rest_id) = &rest_el.argument else {
                            return Ok(None);
                        };
                        let rest_name = rest_id.name.as_str();
                        if !rest_ident_only_spread_in_jsx_props(ret_expr, rest_name) {
                            return Ok(None);
                        }
                        let mut rest_entries = Vec::new();
                        for p in passed_ordered {
                            if consumed_keys.contains(p.key.as_str()) {
                                continue;
                            }
                            let Some(resolved) = self.resolve_prop_subst_val(p.val, p.from_rest)
                            else {
                                return Ok(None);
                            };
                            rest_entries.push((p.key.clone(), resolved));
                        }
                        new_rest_subst.insert(rest_name.to_string(), rest_entries);
                    }
                }
                BindingPattern::BindingIdentifier(_) => {
                    // `(props)` identifier parameter -> compile as module-scope helper function
                    return Ok(None);
                }
                _ => return Ok(None),
            }
        }

        // Bind 2nd `ref` parameter for `React.forwardRef((props, ref) => ...)`.
        if comp.is_forward_ref
            && let Some(ref_param) = comp.params.items.get(1)
        {
            match &ref_param.pattern {
                BindingPattern::BindingIdentifier(ref_id) => {
                    let ref_val = match passed_ref {
                        None => PropSubstVal::Null,
                        Some((v, from_rest)) => {
                            let Some(resolved) = self.resolve_prop_subst_val(v, from_rest) else {
                                return Ok(None);
                            };
                            resolved
                        }
                    };
                    new_subst.insert(ref_id.name.to_string(), ref_val);
                }
                // Default-initialized `ref = ...` or destructured ref -> compile as helper so JS
                // handles `null` vs `undefined` default semantics identically to React 19.
                _ => return Ok(None),
            }
        }

        let prev_subst = std::mem::replace(&mut self.prop_subst, new_subst);
        let prev_rest = std::mem::replace(&mut self.rest_prop_subst, new_rest_subst);
        let lowered = self.lower_expr(ret_expr);
        self.prop_subst = prev_subst;
        self.rest_prop_subst = prev_rest;
        Ok(Some(lowered?))
    }

    fn render_props_object_js(&self, passed_ordered: &[PassedProp<'a>]) -> String {
        let mut parts = Vec::with_capacity(passed_ordered.len());
        for p in passed_ordered {
            let key_js = alloyc_codegen_js::js_string_literal(&p.key);
            let val_js = match p.val {
                PropSubstVal::Null => "null".to_string(),
                PropSubstVal::Expr(e) => {
                    if p.from_rest {
                        let sp = e.span();
                        self.ctx.source[sp.start as usize..sp.end as usize].to_string()
                    } else {
                        self.render_expr_js(e)
                    }
                }
            };
            parts.push(format!("{key_js}:{val_js}"));
        }
        format!("{{{}}}", parts.join(","))
    }

    fn extract_passed_props_ordered(
        &self,
        props_expr: Option<&'a Expression<'a>>,
        extra_children: &[&'a Expression<'a>],
        call_span: ByteSpan,
    ) -> Result<(Vec<PassedProp<'a>>, bool), ReactError> {
        let mut entries: Vec<PassedProp<'a>> = Vec::new();
        let mut has_rest_spread = false;
        if let Some(pe) = props_expr {
            match pe {
                Expression::NullLiteral(_) => {}
                Expression::Identifier(id) if id.name.as_str() == "undefined" => {}
                Expression::ObjectExpression(obj) => {
                    for prop in &obj.properties {
                        match prop {
                            ObjectPropertyKind::ObjectProperty(p) => {
                                let Some(k) = static_prop_key_name(&p.key) else {
                                    return Err(ReactError::fallback(
                                        "react.ssr.computed_prop",
                                        "computed prop passed to component falls back to runtime SSR",
                                        Some(call_span),
                                    ));
                                };
                                push_or_replace_prop(&mut entries, k, PropSubstVal::Expr(&p.value), false);
                            }
                            ObjectPropertyKind::SpreadProperty(sp) => {
                                if let Expression::Identifier(id) = unwrap_parens(&sp.argument)
                                    && let Some(rest_entries) =
                                        self.rest_prop_subst.get(id.name.as_str())
                                {
                                    has_rest_spread = true;
                                    for (rk, rv) in rest_entries {
                                        push_or_replace_prop(&mut entries, rk.clone(), *rv, true);
                                    }
                                } else {
                                    return Err(ReactError::fallback(
                                        "react.ssr.spread_props",
                                        "spread props passed to component falls back to runtime SSR",
                                        Some(call_span),
                                    ));
                                }
                            }
                            ObjectPropertyKind::MethodProperty(_) => {
                                return Err(ReactError::fallback(
                                    "react.ssr.spread_props",
                                    "method prop passed to component falls back to runtime SSR",
                                    Some(call_span),
                                ));
                            }
                        }
                    }
                }
                _ => {
                    return Err(ReactError::fallback(
                        "react.ssr.dynamic_props",
                        "non-object props passed to component falls back to runtime SSR",
                        Some(call_span),
                    ));
                }
            }
        }
        if extra_children.len() == 1 {
            push_or_replace_prop(
                &mut entries,
                "children".to_string(),
                PropSubstVal::Expr(extra_children[0]),
                false,
            );
        }
        Ok((entries, has_rest_spread))
    }

    fn compile_component_helper(
        &mut self,
        comp: &PureFnComp<'a>,
        call_span: ByteSpan,
    ) -> Result<usize, ReactError> {
        let cache_key = (comp.name.clone(), self.mode);
        if let Some(&id) = self.helper_cache.get(&cache_key) {
            return Ok(id);
        }

        let (preamble_stmts, helper_ret) = extract_helper_body(comp, self.ctx.source, call_span)?;
        let params_js: Vec<String> = comp
            .params
            .items
            .iter()
            .map(|p| self.ctx.source[p.span.start as usize..p.span.end as usize].to_string())
            .collect();

        let prev_subst = std::mem::take(&mut self.prop_subst);
        let prev_rest = std::mem::take(&mut self.rest_prop_subst);
        let body_res = self.lower_helper_return(helper_ret);
        self.prop_subst = prev_subst;
        self.rest_prop_subst = prev_rest;
        let body = body_res?;

        // Ensure helper cannot produce bare text in renderToString (so parent hydration state stays exact).
        if self.mode == SsrMode::RenderToString && can_produce_text(&body) {
            return Err(ReactError::fallback(
                "react.ssr.non_element_helper",
                format!(
                    "component `{}` returning text-capable node falls back in renderToString",
                    comp.name
                ),
                Some(call_span),
            ));
        }

        let id = self.ssr_helpers.len();
        self.ssr_helpers.push(SsrHelperFnIr {
            id,
            original_name: comp.name.clone(),
            params_js,
            preamble_stmts,
            body,
            mode: self.mode,
        });
        self.helper_cache.insert(cache_key, id);
        Ok(id)
    }

    fn lower_helper_return(&mut self, ret: HelperReturn<'a>) -> Result<SsrNodeIr, ReactError> {
        match ret {
            HelperReturn::Expr(e) => self.lower_expr(e),
            HelperReturn::IfGuard {
                test,
                early,
                fallback,
            } => {
                let test_js = self.render_expr_js(test);
                let consequent = self.lower_expr(early)?;
                let alternate = self.lower_helper_return(*fallback)?;
                Ok(SsrNodeIr::Conditional {
                    test_js,
                    consequent: Box::new(consequent),
                    alternate: Box::new(alternate),
                })
            }
        }
    }

    fn render_expr_js(&self, expr: &'a Expression<'a>) -> String {
        let sp = expr.span();
        if self.prop_subst.is_empty() {
            return self.ctx.source[sp.start as usize..sp.end as usize].to_string();
        }
        let mut collector = SubstEditCollector {
            base_offset: sp.start as usize,
            prop_subst: &self.prop_subst,
            source: self.ctx.source,
            scope: ScopeStack::new(),
            edits: Vec::new(),
        };
        collector.visit_expression(expr);
        apply_text_edits(
            &self.ctx.source[sp.start as usize..sp.end as usize],
            &collector.edits,
        )
    }

    fn render_unary_js(&self, un: &'a oxc_ast::ast::UnaryExpression<'a>) -> String {
        let sp = un.span;
        if self.prop_subst.is_empty() {
            return self.ctx.source[sp.start as usize..sp.end as usize].to_string();
        }
        let mut collector = SubstEditCollector {
            base_offset: sp.start as usize,
            prop_subst: &self.prop_subst,
            source: self.ctx.source,
            scope: ScopeStack::new(),
            edits: Vec::new(),
        };
        collector.visit_unary_expression(un);
        apply_text_edits(
            &self.ctx.source[sp.start as usize..sp.end as usize],
            &collector.edits,
        )
    }

    fn render_call_js(&self, call: &'a CallExpression<'a>) -> String {
        let sp = call.span;
        if self.prop_subst.is_empty() {
            return self.ctx.source[sp.start as usize..sp.end as usize].to_string();
        }
        let mut collector = SubstEditCollector {
            base_offset: sp.start as usize,
            prop_subst: &self.prop_subst,
            source: self.ctx.source,
            scope: ScopeStack::new(),
            edits: Vec::new(),
        };
        collector.visit_call_expression(call);
        apply_text_edits(
            &self.ctx.source[sp.start as usize..sp.end as usize],
            &collector.edits,
        )
    }
}

struct SubstEditCollector<'a, 'b> {
    base_offset: usize,
    prop_subst: &'b FxHashMap<String, PropSubstVal<'a>>,
    source: &'b str,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
}

impl<'a> Visit<'a> for SubstEditCollector<'a, '_> {
    fn visit_function(
        &mut self,
        func: &Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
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

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if self.scope.is_shadowed(name) {
            return;
        }
        if let Some(&subst) = self.prop_subst.get(name) {
            let repl = match subst {
                PropSubstVal::Null => "null".to_string(),
                PropSubstVal::Expr(e) => {
                    let sp = e.span();
                    format!("({})", &self.source[sp.start as usize..sp.end as usize])
                }
            };
            let rel_start = (id.span.start as usize).saturating_sub(self.base_offset);
            let rel_end = (id.span.end as usize).saturating_sub(self.base_offset);
            self.edits.push(TextEdit::new(rel_start, rel_end, repl));
        }
    }
}

fn push_or_replace_prop<'a>(
    entries: &mut Vec<PassedProp<'a>>,
    key: String,
    val: PropSubstVal<'a>,
    from_rest: bool,
) {
    if let Some(slot) = entries.iter_mut().find(|p| p.key == key) {
        slot.val = val;
        slot.from_rest = from_rest;
    } else {
        entries.push(PassedProp {
            key,
            val,
            from_rest,
        });
    }
}

/// Verify that `rest_name` is ONLY referenced in object-spread position (`{ ...rest_name }`)
/// within `expr` (respecting inner shadowing scopes), so inlining `{ ...rest_name }` can never
/// leave an unbound `rest_name` reference in any emitted JS expression.
fn rest_ident_only_spread_in_jsx_props(expr: &Expression<'_>, rest_name: &str) -> bool {
    struct RestUseValidator<'a> {
        rest_name: &'a str,
        scope: ScopeStack<'a>,
        valid: bool,
    }
    impl<'a> Visit<'a> for RestUseValidator<'a> {
        fn visit_function(
            &mut self,
            func: &Function<'a>,
            flags: oxc_syntax::scope::ScopeFlags,
        ) {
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
        fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
            for prop in &obj.properties {
                if let ObjectPropertyKind::SpreadProperty(sp) = prop
                    && let Expression::Identifier(id) = unwrap_parens(&sp.argument)
                    && id.name.as_str() == self.rest_name
                    && !self.scope.is_shadowed(self.rest_name)
                {
                    continue;
                }
                self.visit_object_property_kind(prop);
            }
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name.as_str() == self.rest_name && !self.scope.is_shadowed(self.rest_name) {
                self.valid = false;
            }
        }
    }
    let mut v = RestUseValidator {
        rest_name,
        scope: ScopeStack::new(),
        valid: true,
    };
    v.visit_expression(expr);
    v.valid
}

fn expr_references_any_key(
    expr: &Expression<'_>,
    keys: &FxHashMap<String, PropSubstVal<'_>>,
) -> bool {
    struct KeyRefFinder<'a, 'b> {
        keys: &'b FxHashMap<String, PropSubstVal<'a>>,
        scope: ScopeStack<'a>,
        found: bool,
    }
    impl<'a> Visit<'a> for KeyRefFinder<'a, '_> {
        fn visit_function(
            &mut self,
            func: &Function<'a>,
            flags: oxc_syntax::scope::ScopeFlags,
        ) {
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
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let name = id.name.as_str();
            if !self.scope.is_shadowed(name) && self.keys.contains_key(name) {
                self.found = true;
            }
        }
    }
    let mut finder = KeyRefFinder {
        keys,
        scope: ScopeStack::new(),
        found: false,
    };
    finder.visit_expression(expr);
    finder.found
}

enum HelperReturn<'a> {
    Expr(&'a Expression<'a>),
    IfGuard {
        test: &'a Expression<'a>,
        early: &'a Expression<'a>,
        fallback: Box<HelperReturn<'a>>,
    },
}

fn extract_early_return_expr<'a>(stmt: &'a Statement<'a>) -> Option<&'a Expression<'a>> {
    match stmt {
        Statement::ReturnStatement(r) => r.argument.as_ref(),
        Statement::BlockStatement(b) if b.body.len() == 1 => {
            if let Statement::ReturnStatement(r) = &b.body[0] {
                r.argument.as_ref()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_helper_body<'a>(
    comp: &PureFnComp<'a>,
    source: &str,
    call_span: ByteSpan,
) -> Result<(Vec<String>, HelperReturn<'a>), ReactError> {
    match comp.body {
        CompBody::Expr(e) => Ok((Vec::new(), HelperReturn::Expr(e))),
        CompBody::Block(fb) => {
            if fb.statements.is_empty() {
                return Err(ReactError::fallback(
                    "react.ssr.complex_component",
                    format!("component `{}` has empty body", comp.name),
                    Some(call_span),
                ));
            }
            let last_idx = fb.statements.len() - 1;
            let Statement::ReturnStatement(ret) = &fb.statements[last_idx] else {
                return Err(ReactError::fallback(
                    "react.ssr.complex_component",
                    format!("component `{}` does not end with a return statement", comp.name),
                    Some(call_span),
                ));
            };
            let Some(final_arg) = &ret.argument else {
                return Err(ReactError::fallback(
                    "react.ssr.complex_component",
                    format!("component `{}` returns bare undefined", comp.name),
                    Some(call_span),
                ));
            };

            let mut preamble = Vec::new();
            let mut guards: Vec<(&'a Expression<'a>, &'a Expression<'a>)> = Vec::new();
            let mut seen_guard = false;

            for stmt in &fb.statements[..last_idx] {
                match stmt {
                    Statement::VariableDeclaration(vd)
                        if vd.kind == VariableDeclarationKind::Const && !seen_guard =>
                    {
                        let sp = vd.span;
                        preamble.push(source[sp.start as usize..sp.end as usize].to_string());
                    }
                    Statement::IfStatement(ifs) if ifs.alternate.is_none() => {
                        let Some(early) = extract_early_return_expr(&ifs.consequent) else {
                            return Err(ReactError::fallback(
                                "react.ssr.complex_component",
                                format!(
                                    "component `{}` has complex if statement and falls back to runtime SSR",
                                    comp.name
                                ),
                                Some(call_span),
                            ));
                        };
                        seen_guard = true;
                        guards.push((&ifs.test, early));
                    }
                    _ => {
                        return Err(ReactError::fallback(
                            "react.ssr.complex_component",
                            format!(
                                "component `{}` has complex control flow and falls back to runtime SSR",
                                comp.name
                            ),
                            Some(call_span),
                        ));
                    }
                }
            }

            let mut ret_node = HelperReturn::Expr(final_arg);
            for (test, early) in guards.into_iter().rev() {
                ret_node = HelperReturn::IfGuard {
                    test,
                    early,
                    fallback: Box::new(ret_node),
                };
            }
            Ok((preamble, ret_node))
        }
    }
}

fn is_safe_inline_subst_expr(expr: &Expression<'_>) -> bool {
    is_pure_constant_literal(expr) || matches!(unwrap_parens(expr), Expression::Identifier(_))
}

fn is_definitely_text_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::TemplateLiteral(_) => true,
        Expression::BinaryExpression(b) => matches!(
            b.operator,
            oxc_syntax::operator::BinaryOperator::Addition
                | oxc_syntax::operator::BinaryOperator::Subtraction
                | oxc_syntax::operator::BinaryOperator::Multiplication
                | oxc_syntax::operator::BinaryOperator::Division
                | oxc_syntax::operator::BinaryOperator::Remainder
        ),
        Expression::CallExpression(c) => is_definitely_text_call(c),
        _ => false,
    }
}

fn is_definitely_text_call(call: &CallExpression<'_>) -> bool {
    match unwrap_parens(&call.callee) {
        Expression::Identifier(id) => matches!(id.name.as_str(), "String" | "Number"),
        Expression::StaticMemberExpression(m) => {
            matches!(
                m.property.name.as_str(),
                "toFixed" | "toString" | "toUpperCase" | "toLowerCase" | "trim" | "join"
            )
        }
        _ => false,
    }
}

fn expr_contains_jsx_call(
    expr: &Expression<'_>,
    info: &ReactModuleInfo,
    scope: &ScopeStack<'_>,
) -> bool {
    struct Finder<'a, 'b> {
        info: &'b ReactModuleInfo,
        scope: &'b ScopeStack<'a>,
        found: bool,
    }
    impl<'a> Visit<'a> for Finder<'a, '_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if self.found {
                return;
            }
            if matches!(
                classify_react_call(&call.callee, self.info, self.scope),
                Some(
                    ReactBindingKind::Jsx
                        | ReactBindingKind::Jsxs
                        | ReactBindingKind::JsxDev
                        | ReactBindingKind::CreateElement
                )
            ) {
                self.found = true;
                return;
            }
            walk::walk_call_expression(self, call);
        }
    }
    let mut f = Finder {
        info,
        scope,
        found: false,
    };
    f.visit_expression(expr);
    f.found
}

// ---------------------------------------------------------------------------
// 3. Static JSX VNode Hoisting, Static Prop Object Hoisting, & Fast-Path Visitor
// ---------------------------------------------------------------------------

fn extract_single_return_expr_from_arrow<'b, 'a>(
    arrow: &'b oxc_ast::ast::ArrowFunctionExpression<'a>,
) -> Option<&'b Expression<'a>> {
    if let Some(e) = arrow.body.as_expression() {
        return Some(e);
    }
    if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body
        && fb.statements.len() == 1
        && let Statement::ReturnStatement(ret) = &fb.statements[0]
    {
        return ret.argument.as_ref();
    }
    None
}

/// Build the initializer and its copied spans together. Repeated prop
/// values and nested elements retain their own original source locations.
#[derive(Default)]
struct StaticInit {
    js: String,
    copies: Vec<(usize, ByteSpan)>,
}

struct JsxOptVisitor<'a, 'b> {
    origins: Option<&'b mut VNodeOrigins>,
    ctx: &'b AdapterContext<'a>,
    info: &'b ReactModuleInfo,
    refs: &'b ReactRuntimeRefs,
    scope: ScopeStack<'a>,
    fn_depth: usize,
    compiled_ssr_spans: &'b [ByteSpan],
    mutated_spans: FxHashSet<ByteSpan>,
    hoisted_vnodes: &'b mut Vec<HoistedVNode>,
    hoisted_props: &'b mut Vec<HoistedPropObj>,
    prop_dedup: FxHashMap<String, String>,
    fast_path_sites: &'b mut Vec<FastPathJsxSite>,
    diagnostics: &'b mut Vec<Diagnostic>,
}

impl<'a> JsxOptVisitor<'a, '_> {
    fn is_skipped(&self, span: ByteSpan) -> bool {
        self.info.is_in_library_stmt(span)
            || self.compiled_ssr_spans.iter().any(|s| s.contains(span))
    }

    fn scan_block_mutations(&mut self, stmts: &[Statement<'a>]) {
        // Bound scanning on giant bundled runtime bodies (e.g. react-dom-server).
        if stmts.len() > 256 {
            return;
        }
        // Collect local 0-arg JSX factories (`const makeStatic = () => jsx(...)`) and all
        // candidate JSX / object-literal bindings in this block in a single O(S) pass.
        let mut local_jsx_factories: FxHashMap<&str, ByteSpan> = FxHashMap::default();
        let mut targets: FxHashMap<&str, Vec<(u32, ByteSpan)>> = FxHashMap::default();
        let mut has_jsx_or_factory = false;
        for stmt in stmts {
            let Statement::VariableDeclaration(vd) = stmt else {
                continue;
            };
            for decl in &vd.declarations {
                let BindingPattern::BindingIdentifier(id) = &decl.id else {
                    continue;
                };
                let Some(init) = &decl.init else {
                    continue;
                };
                let init_u = unwrap_parens(init);
                if let Expression::CallExpression(call) = init_u
                    && classify_react_call(&call.callee, self.info, &self.scope).is_some()
                {
                    has_jsx_or_factory = true;
                } else if let Expression::ArrowFunctionExpression(arrow) = init_u
                    && let Some(ret_expr) = extract_single_return_expr_from_arrow(arrow)
                    && let Expression::CallExpression(call) = unwrap_parens(ret_expr)
                    && classify_react_call(&call.callee, self.info, &self.scope).is_some()
                {
                    local_jsx_factories.insert(id.name.as_str(), span_to_byte(call.span));
                    has_jsx_or_factory = true;
                }
            }
        }
        if !has_jsx_or_factory {
            return;
        }

        for stmt in stmts {
            let Statement::VariableDeclaration(vd) = stmt else {
                continue;
            };
            for decl in &vd.declarations {
                let BindingPattern::BindingIdentifier(id) = &decl.id else {
                    continue;
                };
                let Some(init) = &decl.init else {
                    continue;
                };
                let init_u = unwrap_parens(init);
                let target_span = match init_u {
                    Expression::CallExpression(call) => {
                        if classify_react_call(&call.callee, self.info, &self.scope).is_some() {
                            Some(span_to_byte(call.span))
                        } else if let Expression::Identifier(fn_id) = unwrap_parens(&call.callee) {
                            local_jsx_factories.get(fn_id.name.as_str()).copied()
                        } else {
                            None
                        }
                    }
                    Expression::ObjectExpression(_) => Some(span_to_byte(init_u.span())),
                    _ => None,
                };
                if let Some(target_span) = target_span {
                    targets
                        .entry(id.name.as_str())
                        .or_default()
                        .push((decl.span.end, target_span));
                }
            }
        }
        if targets.is_empty() {
            return;
        }

        // Single linear O(N) pass over `stmts` to mark any target identifier that is mutated,
        // read via member access (`el.props`), or has a method called on it after declaration.
        struct BlockTargetScanner<'t, 'm> {
            targets: &'t FxHashMap<&'t str, Vec<(u32, ByteSpan)>>,
            mutated: &'m mut FxHashSet<ByteSpan>,
        }
        impl BlockTargetScanner<'_, '_> {
            #[inline]
            fn mark(&mut self, name: &str, pos: u32) {
                if let Some(entries) = self.targets.get(name) {
                    for &(decl_end, sp) in entries {
                        if pos >= decl_end {
                            self.mutated.insert(sp);
                        }
                    }
                }
            }
            fn mark_assign_target(&mut self, t: &AssignmentTarget<'_>, pos: u32) {
                match t {
                    AssignmentTarget::AssignmentTargetIdentifier(id) => {
                        self.mark(id.name.as_str(), pos);
                    }
                    AssignmentTarget::StaticMemberExpression(m) => {
                        if let Expression::Identifier(obj) = unwrap_parens(&m.object) {
                            self.mark(obj.name.as_str(), pos);
                        }
                    }
                    AssignmentTarget::ComputedMemberExpression(m) => {
                        if let Expression::Identifier(obj) = unwrap_parens(&m.object) {
                            self.mark(obj.name.as_str(), pos);
                        }
                    }
                    _ => {}
                }
            }
        }
        impl<'a> Visit<'a> for BlockTargetScanner<'_, '_> {
            fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
                self.mark_assign_target(&expr.left, expr.span.start);
                walk::walk_assignment_expression(self, expr);
            }
            fn visit_update_expression(&mut self, expr: &UpdateExpression<'a>) {
                match &expr.argument {
                    oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                        self.mark(id.name.as_str(), expr.span.start);
                    }
                    oxc_ast::ast::SimpleAssignmentTarget::StaticMemberExpression(m) => {
                        if let Expression::Identifier(obj) = unwrap_parens(&m.object) {
                            self.mark(obj.name.as_str(), expr.span.start);
                        }
                    }
                    oxc_ast::ast::SimpleAssignmentTarget::ComputedMemberExpression(m) => {
                        if let Expression::Identifier(obj) = unwrap_parens(&m.object) {
                            self.mark(obj.name.as_str(), expr.span.start);
                        }
                    }
                    _ => {}
                }
                walk::walk_update_expression(self, expr);
            }
            fn visit_static_member_expression(&mut self, expr: &StaticMemberExpression<'a>) {
                if let Expression::Identifier(obj) = unwrap_parens(&expr.object) {
                    self.mark(obj.name.as_str(), expr.span.start);
                }
                walk::walk_static_member_expression(self, expr);
            }
            fn visit_computed_member_expression(&mut self, expr: &ComputedMemberExpression<'a>) {
                if let Expression::Identifier(obj) = unwrap_parens(&expr.object) {
                    self.mark(obj.name.as_str(), expr.span.start);
                }
                walk::walk_computed_member_expression(self, expr);
            }
        }

        let mut scanner = BlockTargetScanner {
            targets: &targets,
            mutated: &mut self.mutated_spans,
        };
        for stmt in stmts {
            scanner.visit_statement(stmt);
        }
    }

    fn handle_jsx_call(&mut self, call: &CallExpression<'a>, kind: ReactBindingKind) {
        let call_span = span_to_byte(call.span);

        // Audit #17 P0.9 (`re2`): React development bundles (`react-jsx-runtime.development.js` /
        // `react.development.js`) call `Object.freeze(element)` inside `ReactElement`, so
        // `Object.isFrozen(jsx(...))` is `true`! Preserve native calls when dev runtime is detected.
        let is_dev_runtime = kind == ReactBindingKind::JsxDev
            || self.ctx.source.contains("react-jsx-runtime.development")
            || self.ctx.source.contains("react.development.js")
            || self.ctx.source.contains("Object.freeze(element");
        if is_dev_runtime {
            self.diagnostics.push(Diagnostic::fallback(
                "react",
                "react.jsx_dev.skipped",
                "jsxDEV call kept intact for development runtime checks",
                Some(call_span.as_tuple()),
            ));
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            return;
        }

        // 1. Maximal Static JSX VNode Hoisting inside functions (`fn_depth > 0`)
        if self.fn_depth > 0 {
            if self.mutated_spans.contains(&call_span) {
                self.diagnostics.push(Diagnostic::fallback(
                    "react",
                    "react.vnode.mutated",
                    "JSX element assigned to mutated/inspected binding is not hoisted",
                    Some(call_span.as_tuple()),
                ));
            } else if self.is_static_hoistable_jsx(call, kind) {
                let idx = self.hoisted_vnodes.len();
                let var_name = format!("{}_v{idx}", self.refs.prefix);
                let (init_js, uses_el_sym, needs_post_react_init) =
                    self.build_hoisted_vnode_init(call, kind);
                self.hoisted_vnodes.push(HoistedVNode {
                    span: call_span,
                    var_name,
                    init_js,
                    uses_el_sym,
                    needs_post_react_init,
                });
                self.diagnostics.push(Diagnostic::compiled(
                    "react",
                    "react.vnode.hoisted",
                    "Hoisted static JSX VNode subtree to module scope",
                    Some(call_span.as_tuple()),
                ));
                return;
            }
        }

        // 2. JSX Runtime Fast-Path Lowering for `jsx` / `jsxs`
        // Skip inline `{$$typeof,type,key,ref,props}` expansion on browser network-delivery
        // targets unless `--optimize speed` (and under `--optimize size`), where `react/jsx-runtime`
        // remains live and 2-byte `s("div",{...})` calls compress far better (+4-11 KB gzip saved)
        // while V8/JSC already inline the 5-line `jsxProd` helper. Static subtree hoisting
        // (`react.vnode.hoisted`) and static prop hoisting (`react.prop.hoisted`) remain active.
        if self.ctx.target.optimize != alloyc_air::OptimizePreset::Size
            && matches!(kind, ReactBindingKind::Jsx | ReactBindingKind::Jsxs)
        {
            match self.check_fast_path_site(call) {
                Ok(site) => {
                    let msg = match &site.tag {
                        FastPathTagIr::StaticStr(tag) => {
                            format!("Lowered intrinsic `{tag}` JSX call to monomorphic element object")
                        }
                        FastPathTagIr::Expr(_) => {
                            "Lowered React 19 component/dynamic-tag JSX call to monomorphic element factory".to_string()
                        }
                    };
                    self.diagnostics.push(Diagnostic::compiled(
                        "react",
                        "react.jsx_fastpath.lowered",
                        msg,
                        Some(call_span.as_tuple()),
                    ));
                    self.fast_path_sites.push(site);
                }
                Err(err) => {
                    self.diagnostics.push(Diagnostic::fallback(
                        "react",
                        err.code(),
                        err.to_string(),
                        err.span().or(Some(call_span)).map(ByteSpan::as_tuple),
                    ));
                }
            }
        }

        // 3. Visit arguments, hoisting non-mutated constant prop objects (e.g. `style={{ ... }}`)
        if let Some(tag_arg) = call.arguments.first() {
            self.visit_argument(tag_arg);
        }
        if let Some(props_arg) = call.arguments.get(1) {
            if let Some(props_expr) = props_arg.as_expression()
                && let Expression::ObjectExpression(obj) = unwrap_parens(props_expr)
            {
                self.visit_jsx_props_object(obj);
            } else {
                self.visit_argument(props_arg);
            }
        }
        for arg in call.arguments.iter().skip(2) {
            self.visit_argument(arg);
        }
    }

    fn visit_jsx_props_object(&mut self, obj: &ObjectExpression<'a>) {
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                self.visit_object_property_kind(prop);
                continue;
            };
            let key_name = static_prop_key_name(&p.key);
            let is_hoistable_prop_key = key_name
                .as_deref()
                .is_some_and(|k| !matches!(k, "children" | "ref" | "key" | "__proto__"));

            let val_u = unwrap_parens(&p.value);
            let val_span = span_to_byte(val_u.span());
            if self.fn_depth > 0
                && is_hoistable_prop_key
                && let Expression::ObjectExpression(inner_obj) = val_u
                && !inner_obj.properties.is_empty()
                && !self.mutated_spans.contains(&val_span)
                && is_pure_constant_literal(val_u)
            {
                let raw_src =
                    self.ctx.source[val_span.start..val_span.end].to_string();
                let (var_name, emit_decl) = if let Some(existing) = self.prop_dedup.get(&raw_src) {
                    (existing.clone(), false)
                } else {
                    let idx = self.prop_dedup.len();
                    let name = format!("{}_p{idx}", self.refs.prefix);
                    self.prop_dedup.insert(raw_src.clone(), name.clone());
                    (name, true)
                };
                self.hoisted_props.push(HoistedPropObj {
                    span: val_span,
                    var_name,
                    init_js: raw_src,
                    emit_decl,
                });
                self.diagnostics.push(Diagnostic::compiled(
                    "react",
                    "react.prop.hoisted",
                    format!(
                        "Hoisted static `{}` prop object to module scope",
                        key_name.as_deref().unwrap_or("prop")
                    ),
                    Some(val_span.as_tuple()),
                ));
                continue;
            }

            self.visit_object_property(p);
        }
    }

    fn is_static_hoistable_jsx(&self, call: &CallExpression<'a>, kind: ReactBindingKind) -> bool {
        let Some(tag_expr) = call.arguments.first().and_then(Argument::as_expression) else {
            return false;
        };
        let is_static_tag = get_static_string(tag_expr).is_some()
            || is_fragment_expr(tag_expr, self.info, &self.scope);
        if !is_static_tag {
            return false;
        }

        // Check props object (2nd arg)
        if let Some(props_arg) = call.arguments.get(1) {
            let Some(props_expr) = props_arg.as_expression() else {
                return false;
            };
            let props_u = unwrap_parens(props_expr);
            match props_u {
                Expression::NullLiteral(_) => {}
                Expression::Identifier(id) if id.name.as_str() == "undefined" => {}
                Expression::ObjectExpression(obj) => {
                    if !self.is_static_hoistable_props(obj) {
                        return false;
                    }
                }
                _ => return false,
            }
        }

        match kind {
            ReactBindingKind::Jsx | ReactBindingKind::Jsxs => {
                if call.arguments.len() > 3 {
                    return false;
                }
                if let Some(key_arg) = call.arguments.get(2) {
                    let Some(key_expr) = key_arg.as_expression() else {
                        return false;
                    };
                    if !is_pure_constant_literal(key_expr) {
                        return false;
                    }
                }
                true
            }
            ReactBindingKind::CreateElement => call.arguments.iter().skip(2).all(|arg| {
                arg.as_expression()
                    .is_some_and(|e| self.is_static_hoistable_value(e))
            }),
            _ => false,
        }
    }

    fn is_static_hoistable_props(&self, obj: &ObjectExpression<'a>) -> bool {
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return false;
            };
            if p.shorthand {
                return false;
            }
            let Some(key_name) = static_prop_key_name(&p.key) else {
                return false;
            };
            if matches!(key_name.as_str(), "ref" | "__proto__" | "__self" | "__source") {
                return false;
            }
            if !self.is_static_hoistable_value(&p.value) {
                return false;
            }
        }
        true
    }

    fn is_static_hoistable_value(&self, expr: &Expression<'a>) -> bool {
        let u = unwrap_parens(expr);
        if is_pure_constant_literal(u) {
            return true;
        }
        match u {
            Expression::CallExpression(c) => {
                if let Some(k) = classify_react_call(&c.callee, self.info, &self.scope)
                    && matches!(
                        k,
                        ReactBindingKind::Jsx
                            | ReactBindingKind::Jsxs
                            | ReactBindingKind::CreateElement
                    )
                {
                    return self.is_static_hoistable_jsx(c, k);
                }
                false
            }
            Expression::ArrayExpression(arr) => arr
                .elements
                .iter()
                .all(|el| el.as_expression().is_some_and(|e| self.is_static_hoistable_value(e))),
            _ => false,
        }
    }

    /// Build the module-scope initializer for a hoisted static JSX VNode.
    /// If fast-path eligible, lowers the static tree directly into monomorphic element objects!
    fn build_hoisted_vnode_init(
        &mut self,
        call: &CallExpression<'a>,
        kind: ReactBindingKind,
    ) -> (String, bool, bool) {
        let mut init = StaticInit::default();
        let lowered = self.render_element(call, kind, &mut init).is_some();
        if !lowered {
            self.copy_static(&mut init, call.span);
        }
        if let Some(origins) = &mut self.origins {
            origins.insert(span_to_byte(call.span), init.copies);
        }
        let needs_post = !lowered && self.info.react_init_end_offset > self.info.after_imports_offset;
        (init.js, lowered, needs_post)
    }

    fn copy_static(&self, init: &mut StaticInit, span: Span) {
        if self.origins.is_some() {
            init.copies.push((init.js.len(), span_to_byte(span)));
        }
        init.js.push_str(span.source_text(self.ctx.source));
    }

    fn render_element(
        &self,
        call: &CallExpression<'a>,
        kind: ReactBindingKind,
        init: &mut StaticInit,
    ) -> Option<()> {
        if !matches!(kind, ReactBindingKind::Jsx | ReactBindingKind::Jsxs) {
            return None;
        }
        if self.info.version == ReactVersion::Unknown && self.info.jsx_probe_callee.is_none() {
            return None;
        }
        let tag = get_static_string(call.arguments.first()?.as_expression()?)?;
        let props_expr = call.arguments.get(1)?.as_expression()?;
        let Expression::ObjectExpression(obj) = unwrap_parens(props_expr) else {
            return None;
        };
        if object_has_prop_named(obj, "key") || object_has_prop_named(obj, "ref") {
            return None;
        }
        let key = match call.arguments.get(2) {
            None => FastPathKeyIr::Null,
            Some(arg) => eval_static_fast_path_key(arg.as_expression()?)?,
        };

        // If a child cannot be lowered, roll back the partial element
        // before appending the original call, including all of its props.
        let mark = (init.js.len(), init.copies.len());
        init.js.push_str(&element_prefix(&tag, &key, self.refs));
        if self.render_static_props_object(obj, init).is_none() {
            init.js.truncate(mark.0);
            init.copies.truncate(mark.1);
            return None;
        }
        init.js.push_str(element_suffix(self.info.version));
        Some(())
    }

    fn render_static_props_object(
        &self,
        obj: &ObjectExpression<'a>,
        init: &mut StaticInit,
    ) -> Option<()> {
        init.js.push('{');
        for (i, prop) in obj.properties.iter().enumerate() {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return None;
            };
            if i != 0 {
                init.js.push(',');
            }
            self.copy_static(init, p.key.span());
            init.js.push(':');
            self.render_static_value(&p.value, init)?;
        }
        init.js.push('}');
        Some(())
    }

    fn render_static_value(&self, expr: &Expression<'a>, init: &mut StaticInit) -> Option<()> {
        let u = unwrap_parens(expr);
        if is_pure_constant_literal(u) {
            self.copy_static(init, u.span());
            return Some(());
        }
        match u {
            Expression::CallExpression(c) => {
                let k = classify_react_call(&c.callee, self.info, &self.scope)?;
                if self.render_element(c, k, init).is_none() {
                    self.copy_static(init, c.span);
                }
            }
            Expression::ArrayExpression(arr) => {
                init.js.push('[');
                for (i, el) in arr.elements.iter().enumerate() {
                    if i != 0 {
                        init.js.push(',');
                    }
                    self.render_static_value(el.as_expression()?, init)?;
                }
                init.js.push(']');
            }
            _ => return None,
        }
        Some(())
    }

    fn check_fast_path_site(&self, call: &CallExpression<'a>) -> Result<FastPathJsxSite, ReactError> {
        let call_span = span_to_byte(call.span);
        if self.info.version == ReactVersion::Unknown && self.info.jsx_probe_callee.is_none() {
            return Err(ReactError::fallback(
                "react.jsx_fastpath.unknown_version",
                "cannot determine React $$typeof symbol for fast-path lowering",
                Some(call_span),
            ));
        }
        if call.arguments.len() < 2 || call.arguments.len() > 3 {
            return Err(ReactError::fallback(
                "react.jsx_fastpath.arity",
                "jsx/jsxs call with unexpected argument count falls back",
                Some(call_span),
            ));
        }
        let Some(tag_expr) = call.arguments[0].as_expression() else {
            return Err(ReactError::fallback(
                "react.jsx_fastpath.dynamic_tag",
                "spread tag argument falls back",
                Some(call_span),
            ));
        };
        let tag = if let Some(s) = get_static_string(tag_expr) {
            FastPathTagIr::StaticStr(s)
        } else if self.info.version == ReactVersion::React19 {
            // React 19 `jsxProd(type, config, maybeKey)` never accesses `type.defaultProps`
            // (class defaultProps moved to the reconciler), so lowering component/Fragment tags
            // through our monomorphic element factory is 100% semantics-preserving.
            FastPathTagIr::Expr(span_to_byte(call.arguments[0].span()))
        } else {
            return Err(ReactError::fallback(
                "react.jsx_fastpath.dynamic_tag",
                "non-intrinsic component/dynamic tag falls back to jsx runtime",
                Some(call_span),
            ));
        };
        let Some(props_expr) = call.arguments[1].as_expression() else {
            return Err(ReactError::fallback(
                "react.jsx_fastpath.spread_props",
                "spread argument as props falls back to jsx runtime",
                Some(call_span),
            ));
        };
        let Expression::ObjectExpression(obj) = unwrap_parens(props_expr) else {
            return Err(ReactError::fallback(
                "react.jsx_fastpath.non_object_props",
                "non-object-literal props falls back to jsx runtime",
                Some(call_span),
            ));
        };

        let ref_val = self.validate_fast_path_props(obj, call_span)?;
        let key = self.validate_fast_path_key(call.arguments.get(2), obj, call_span)?;
        if matches!(ref_val, FastPathRefIr::React19SimpleIdent(_))
            && matches!(
                key,
                FastPathKeyIr::DynamicExpr(_) | FastPathKeyIr::DynamicExprSpan(_)
            )
        {
            return Err(ReactError::fallback(
                "react.jsx_fastpath.dynamic_ref",
                "complex key with React 19 ref falls back to preserve ref read timing",
                Some(call_span),
            ));
        }

        Ok(FastPathJsxSite {
            call_span,
            props_span: span_to_byte(call.arguments[1].span()),
            tag,
            key,
            ref_val,
            version: self.info.version,
        })
    }

    fn validate_fast_path_props(
        &self,
        obj: &ObjectExpression<'a>,
        call_span: ByteSpan,
    ) -> Result<FastPathRefIr, ReactError> {
        let mut ref_val = FastPathRefIr::Null;
        for prop in &obj.properties {
            let p = match prop {
                ObjectPropertyKind::ObjectProperty(p) => p,
                ObjectPropertyKind::SpreadProperty(_) => {
                    return Err(ReactError::fallback(
                        "react.jsx_fastpath.spread_props",
                        "spread props `{ ...x }` in jsx call falls back to runtime",
                        Some(call_span),
                    ));
                }
                _ => {
                    return Err(ReactError::fallback(
                        "react.jsx_fastpath.accessor_prop",
                        "getter/setter/method in jsx props falls back to runtime",
                        Some(call_span),
                    ));
                }
            };
            let Some(k) = static_prop_key_name(&p.key) else {
                return Err(ReactError::fallback(
                    "react.jsx_fastpath.computed_prop",
                    "computed property key in jsx props falls back to runtime",
                    Some(call_span),
                ));
            };
            match k.as_str() {
                "key" => {
                    return Err(ReactError::fallback(
                        "react.jsx_fastpath.key_in_props",
                        "`key` inside props object requires props cloning and falls back",
                        Some(call_span),
                    ));
                }
                "__proto__" | "__self" | "__source" => {
                    return Err(ReactError::fallback(
                        "react.jsx_fastpath.reserved_prop",
                        format!("reserved prop `{k}` in jsx props falls back"),
                        Some(call_span),
                    ));
                }
                "ref" => {
                    if self.info.version != ReactVersion::React19 {
                        return Err(ReactError::fallback(
                            "react.jsx_fastpath.ref_prop",
                            "`ref` in React 18 props is stripped from props and falls back",
                            Some(call_span),
                        ));
                    }
                    ref_val = match unwrap_parens(&p.value) {
                        Expression::NullLiteral(_) => FastPathRefIr::Null,
                        Expression::Identifier(id) if id.name.as_str() == "undefined" => {
                            FastPathRefIr::Null
                        }
                        Expression::Identifier(id)
                            if !object_mutates_ident(obj, id.name.as_str()) =>
                        {
                            FastPathRefIr::React19SimpleIdent(id.name.to_string())
                        }
                        _ => {
                            return Err(ReactError::fallback(
                                "react.jsx_fastpath.dynamic_ref",
                                "complex `ref` expression in React 19 falls back to avoid double evaluation",
                                Some(call_span),
                            ));
                        }
                    };
                }
                _ => {}
            }
        }
        Ok(ref_val)
    }

    fn validate_fast_path_key(
        &self,
        key_arg: Option<&Argument<'a>>,
        props_obj: &ObjectExpression<'a>,
        call_span: ByteSpan,
    ) -> Result<FastPathKeyIr, ReactError> {
        let Some(arg) = key_arg else {
            return Ok(FastPathKeyIr::Null);
        };
        let Some(key_expr) = arg.as_expression() else {
            return Err(ReactError::fallback(
                "react.jsx_fastpath.dynamic_key",
                "spread key argument falls back",
                Some(call_span),
            ));
        };
        if let Some(static_key) = eval_static_fast_path_key(key_expr) {
            return Ok(static_key);
        }
        let u = unwrap_parens(key_expr);
        if let Expression::Identifier(id) = u
            && !object_mutates_ident(props_obj, id.name.as_str())
        {
            return Ok(FastPathKeyIr::DynamicIdent(id.name.to_string()));
        }
        // Factory-based lowering `_jx(tag, props, _rk(keyExpr))` evaluates `tag`, then `props`,
        // then `keyExpr` in exact left-to-right call order — safe even when `props` has side effects!
        Ok(FastPathKeyIr::DynamicExprSpan(span_to_byte(arg.span())))
    }
}

impl<'a> Visit<'a> for JsxOptVisitor<'a, '_> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if self.is_skipped(span_to_byte(stmt.span())) {
            return;
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_function(
        &mut self,
        func: &Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if self.is_skipped(span_to_byte(func.span)) {
            return;
        }
        self.fn_depth += 1;
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let Some(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
            self.scan_block_mutations(&body.statements);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
        self.fn_depth -= 1;
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if self.is_skipped(span_to_byte(arrow.span)) {
            return;
        }
        self.fn_depth += 1;
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.scope);
            self.scan_block_mutations(&fb.statements);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
        self.fn_depth -= 1;
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        if self.is_skipped(span_to_byte(block.span)) {
            return;
        }
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        self.scan_block_mutations(&block.body);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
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

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        mark_mutated_target(&expr.left, &mut self.mutated_spans);
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let call_span = span_to_byte(call.span);
        if self.is_skipped(call_span) {
            return;
        }

        // Detect direct mutation via `Object.assign(jsx(...), ...)` / `Object.defineProperty(...)`.
        if is_mutating_object_builtin(&call.callee)
            && let Some(first) = call.arguments.first().and_then(Argument::as_expression)
        {
            self.mutated_spans.insert(span_to_byte(unwrap_parens(first).span()));
        }

        if let Some(kind) = classify_react_call(&call.callee, self.info, &self.scope)
            && matches!(
                kind,
                ReactBindingKind::Jsx
                    | ReactBindingKind::Jsxs
                    | ReactBindingKind::JsxDev
                    | ReactBindingKind::CreateElement
            )
        {
            self.handle_jsx_call(call, kind);
            return;
        }

        walk::walk_call_expression(self, call);
    }
}

// ---------------------------------------------------------------------------
// Small AST Utilities
// ---------------------------------------------------------------------------

#[inline]
fn span_to_byte(span: Span) -> ByteSpan {
    ByteSpan::new(span.start as usize, span.end as usize)
}

fn static_prop_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
        PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => {
            s.value.as_str().map(str::to_string)
        }
        PropertyKey::StaticNumericLiteral(n) | PropertyKey::NumericLiteral(n) => {
            Some(format_js_number(n.value))
        }
        _ => None,
    }
}

fn object_has_prop_named(obj: &ObjectExpression<'_>, name: &str) -> bool {
    obj.properties.iter().any(|prop| {
        if let ObjectPropertyKind::ObjectProperty(p) = prop {
            static_prop_key_name(&p.key).as_deref() == Some(name)
        } else {
            false
        }
    })
}

fn eval_static_fast_path_key(expr: &Expression<'_>) -> Option<FastPathKeyIr> {
    let u = unwrap_parens(expr);
    match u {
        Expression::Identifier(id) if id.name.as_str() == "undefined" => Some(FastPathKeyIr::Null),
        Expression::UnaryExpression(un) if un.operator == UnaryOperator::Void => {
            Some(FastPathKeyIr::Null)
        }
        Expression::NullLiteral(_) => Some(FastPathKeyIr::StaticStr("null".to_string())),
        Expression::BooleanLiteral(b) => Some(FastPathKeyIr::StaticStr(b.value.to_string())),
        Expression::NumericLiteral(n) => Some(FastPathKeyIr::StaticStr(format_js_number(n.value))),
        Expression::StringLiteral(s) => {
            Some(FastPathKeyIr::StaticStr(s.value.as_str()?.to_string()))
        }
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
            Some(FastPathKeyIr::StaticStr(get_static_string(u)?))
        }
        _ => None,
    }
}

fn mark_mutated_target(
    target: &oxc_ast::ast::AssignmentTarget<'_>,
    mutated: &mut FxHashSet<ByteSpan>,
) {
    match target {
        oxc_ast::ast::AssignmentTarget::StaticMemberExpression(m) => {
            mark_root_mutated_expr(&m.object, mutated);
        }
        oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(m) => {
            mark_root_mutated_expr(&m.object, mutated);
        }
        _ => {}
    }
}

fn mark_root_mutated_expr(expr: &Expression<'_>, mutated: &mut FxHashSet<ByteSpan>) {
    let u = unwrap_parens(expr);
    match u {
        Expression::CallExpression(c) => {
            mutated.insert(span_to_byte(c.span));
        }
        Expression::StaticMemberExpression(m) => mark_root_mutated_expr(&m.object, mutated),
        Expression::ComputedMemberExpression(m) => mark_root_mutated_expr(&m.object, mutated),
        _ => {}
    }
}

fn is_mutating_object_builtin(callee: &Expression<'_>) -> bool {
    let Expression::StaticMemberExpression(m) = unwrap_parens(callee) else {
        return false;
    };
    let Expression::Identifier(obj) = unwrap_parens(&m.object) else {
        return false;
    };
    matches!(
        (obj.name.as_str(), m.property.name.as_str()),
        ("Object", "assign" | "defineProperty" | "defineProperties" | "setPrototypeOf")
            | ("Reflect", "set" | "defineProperty" | "deleteProperty")
    )
}

fn expr_mutates_ident(expr: &Expression<'_>, name: &str) -> bool {
    struct MutCheck<'b> {
        name: &'b str,
        mutated: bool,
    }
    impl<'a> Visit<'a> for MutCheck<'_> {
        fn visit_assignment_expression(&mut self, e: &oxc_ast::ast::AssignmentExpression<'a>) {
            if let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) = &e.left
                && id.name.as_str() == self.name
            {
                self.mutated = true;
            }
            walk::walk_assignment_expression(self, e);
        }
        fn visit_update_expression(&mut self, e: &oxc_ast::ast::UpdateExpression<'a>) {
            if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) =
                &e.argument
                && id.name.as_str() == self.name
            {
                self.mutated = true;
            }
            walk::walk_update_expression(self, e);
        }
    }
    let mut c = MutCheck {
        name,
        mutated: false,
    };
    c.visit_expression(expr);
    c.mutated
}

fn object_mutates_ident(obj: &ObjectExpression<'_>, name: &str) -> bool {
    obj.properties.iter().any(|prop| {
        if let ObjectPropertyKind::ObjectProperty(p) = prop {
            expr_mutates_ident(&p.value, name)
        } else {
            true
        }
    })
}
