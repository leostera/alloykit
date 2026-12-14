//! Oxc AST detection, provenance analysis, static VNode hoisting, `normalizeClass`/`normalizeStyle`
//! partial evaluation, and Vue SSR AOT analyzer for `alloyc-adapter-vue`.

use crate::codegen::{
    emit_escaped_normalized_class, emit_normalized_class, emit_normalized_style,
    emit_ssr_attrs_chunks, emit_ssr_attrs_expr, emit_ssr_chunks_expr, VueRuntimeFeature,
    VueRuntimeRefs,
};
use crate::ir::{
    compact_push_chunks, escape_html, is_boolean_attr, is_ignored_ssr_prop, is_on_prop,
    is_ssr_safe_attr_name, js_number_to_string, js_string_literal, parse_string_style,
    props_to_attr_name, render_static_prop_html, stringify_style, ByteSpan, ClassSegmentIr,
    HtmlRenderMode, NormalizedClassIr, NormalizedStyleIr, SsrAttrPart, SsrAttrsIr, SsrPushChunk,
    StaticPropVal, StaticScalar, StaticStyleScalar, StaticStyleVal, StaticVNodeIr, StyleEntryExpr,
    VueFallbackError, VueSymbolKind,
};
use alloyc_adapter::{AdapterContext, Diagnostic};
use alloyc_mir::{
    get_static_string, is_pure_constant_literal, push_binding_names, push_stmt_decl_names,
    unwrap_parens_and_ts as unwrap_parens, ScopeStack,
};
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, BindingPattern, CallExpression,
    Declaration, ExportDefaultDeclarationKind, Expression, Function, FunctionBody,
    ImportDeclarationSpecifier, LogicalOperator, ModuleExportName, ObjectExpression,
    ObjectMethodKind, ObjectMethodProperty, ObjectPropertyKind, PropertyKey, Statement,
    UnaryOperator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use oxc_syntax::scope::ScopeFlags;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;

/// Vue package classification for imports, provenance, and erasure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VuePackageKind {
    Vue,
    RuntimeCore,
    RuntimeDom,
    Shared,
    ServerRenderer,
}

impl VuePackageKind {
    pub fn from_specifier(spec: &str) -> Option<Self> {
        match spec {
            "vue" => Some(Self::Vue),
            "@vue/runtime-core" => Some(Self::RuntimeCore),
            "@vue/runtime-dom" => Some(Self::RuntimeDom),
            "@vue/shared" => Some(Self::Shared),
            "@vue/server-renderer" | "vue/server-renderer" => Some(Self::ServerRenderer),
            _ => None,
        }
    }

    pub fn package_name(self) -> &'static str {
        match self {
            Self::Vue => "vue",
            Self::RuntimeCore => "@vue/runtime-core",
            Self::RuntimeDom => "@vue/runtime-dom",
            Self::Shared => "@vue/shared",
            Self::ServerRenderer => "@vue/server-renderer",
        }
    }
}

/// Information about an ESM import statement from a Vue package.
#[derive(Debug, Clone)]
pub struct VueImportDecl {
    pub span: ByteSpan,
    pub specifier: String,
    pub pkg: VuePackageKind,
    pub local_names: Vec<String>,
}

/// Discovered Vue 3 bindings across ESM imports, SourceMap V3 provenance,
/// and zero-provenance structural AST fingerprinting.
#[derive(Debug, Default)]
pub struct VueSymbols {
    pub bindings: FxHashMap<String, VueSymbolKind>,
    pub namespaces: FxHashMap<String, VuePackageKind>,
    pub lib_stmt_indices: FxHashSet<usize>,
    pub import_decls: Vec<VueImportDecl>,
    /// Local callable expression for `createStaticVNode` if already present in bundle.
    pub create_static_vnode_expr: Option<String>,
    /// Unbundled ESM specifier (`"vue"` or `"@vue/runtime-core"`) we can import
    /// `createStaticVNode` from if not already imported.
    pub esm_static_vnode_specifier: Option<String>,
    pub has_ssr_pkg: bool,
    pub has_shared_pkg: bool,
    pub has_core_pkg: bool,
    /// Identifiers belonging to bundled Vue library definitions (for erasure accounting).
    pub ssr_binding_names: FxHashSet<String>,
    pub shared_binding_names: FxHashSet<String>,
    pub core_binding_names: FxHashSet<String>,
}

impl VueSymbols {
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty() && self.namespaces.is_empty()
    }

    fn record_binding(&mut self, name: String, kind: VueSymbolKind) {
        if kind.is_server_renderer() {
            self.has_ssr_pkg = true;
            self.ssr_binding_names.insert(name.clone());
        } else if matches!(
            kind,
            VueSymbolKind::NormalizeClass
                | VueSymbolKind::NormalizeStyle
                | VueSymbolKind::ToDisplayString
                | VueSymbolKind::EscapeHtml
        ) {
            self.has_shared_pkg = true;
            self.shared_binding_names.insert(name.clone());
        } else {
            self.has_core_pkg = true;
            self.core_binding_names.insert(name.clone());
        }
        if kind == VueSymbolKind::CreateStaticVNode && self.create_static_vnode_expr.is_none() {
            self.create_static_vnode_expr = Some(name.clone());
        }
        self.bindings.insert(name, kind);
    }
}

/// Quick O(1) pre-scan to skip non-Vue bundles with zero AST traversal.
pub fn has_vue_signal(source: &str) -> bool {
    source.contains("\"vue\"")
        || source.contains("'vue'")
        || source.contains("@vue/")
        || source.contains("vue/server-renderer")
        || source.contains("__v_isVNode")
        || source.contains("createElementVNode")
        || source.contains("createBaseVNode")
        || source.contains("createElementBlock")
        || source.contains("createStaticVNode")
        || source.contains("createVNode")
        || source.contains("normalizeClass")
        || source.contains("normalizeStyle")
        || source.contains("toDisplayString")
        || source.contains("ssrRenderAttrs")
        || source.contains("ssrInterpolate")
        || source.contains("ssrRenderClass")
        || source.contains("ssrRenderStyle")
        || source.contains("renderToString")
        || (source.contains("staticCount") && source.contains("shapeFlag"))
        || (source.contains("innerHTML") && source.contains("textContent") && source.contains("ref_key"))
        || (source.contains("&quot;") && source.contains("&#39;") && source.contains("JSON.stringify"))
}

/// Detect all Vue 3 runtime/shared/SSR bindings in `ctx`.
pub fn detect_vue_symbols(ctx: &AdapterContext<'_>) -> VueSymbols {
    let mut syms = VueSymbols::default();
    let has_prov = ctx.provenance.is_some_and(|p| {
        p.has_any_package(|pkg| pkg == "vue" || pkg.starts_with("@vue/"))
    });
    if !has_prov && !has_vue_signal(ctx.source) {
        return syms;
    }

    // Pass 1: ESM imports
    for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        let Some(spec) = imp.source.value.as_str() else {
            continue;
        };
        let Some(pkg) = VuePackageKind::from_specifier(spec) else {
            continue;
        };
        let mut local_names = Vec::new();
        if let Some(specifiers) = &imp.specifiers {
            for s in specifiers {
                match s {
                    ImportDeclarationSpecifier::ImportSpecifier(named) => {
                        let imported = match &named.imported {
                            ModuleExportName::IdentifierName(id) => id.name.as_str(),
                            ModuleExportName::IdentifierReference(id) => id.name.as_str(),
                            ModuleExportName::StringLiteral(sl) => {
                                sl.value.as_str().unwrap_or("")
                            }
                        };
                        let local = named.local.name.as_str().to_string();
                        local_names.push(local.clone());
                        if let Some(kind) = VueSymbolKind::from_export_name(imported) {
                            syms.record_binding(local, kind);
                        } else {
                            // Still track unknown imports from the package so erasure stays sound
                            match pkg {
                                VuePackageKind::ServerRenderer => {
                                    syms.has_ssr_pkg = true;
                                    syms.ssr_binding_names.insert(local);
                                }
                                VuePackageKind::Shared => {
                                    syms.has_shared_pkg = true;
                                    syms.shared_binding_names.insert(local);
                                }
                                _ => {
                                    syms.has_core_pkg = true;
                                    syms.core_binding_names.insert(local);
                                }
                            }
                        }
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                        let local = ns.local.name.as_str().to_string();
                        local_names.push(local.clone());
                        syms.namespaces.insert(local.clone(), pkg);
                        if matches!(pkg, VuePackageKind::Vue | VuePackageKind::RuntimeCore)
                            && syms.create_static_vnode_expr.is_none()
                        {
                            syms.create_static_vnode_expr =
                                Some(format!("{local}.createStaticVNode"));
                        }
                        match pkg {
                            VuePackageKind::ServerRenderer => {
                                syms.has_ssr_pkg = true;
                                syms.ssr_binding_names.insert(local);
                            }
                            VuePackageKind::Shared => {
                                syms.has_shared_pkg = true;
                                syms.shared_binding_names.insert(local);
                            }
                            _ => {
                                syms.has_core_pkg = true;
                                syms.core_binding_names.insert(local);
                            }
                        }
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                        let local = def.local.name.as_str().to_string();
                        local_names.push(local.clone());
                        syms.namespaces.insert(local.clone(), pkg);
                    }
                }
            }
        }
        if matches!(pkg, VuePackageKind::Vue | VuePackageKind::RuntimeCore)
            && syms.esm_static_vnode_specifier.is_none()
        {
            syms.esm_static_vnode_specifier = Some(spec.to_string());
        }
        syms.import_decls.push(VueImportDecl {
            span: ByteSpan::new(imp.span.start as usize, imp.span.end as usize),
            specifier: spec.to_string(),
            pkg,
            local_names,
        });
        syms.lib_stmt_indices.insert(stmt_idx);
    }

    // Pass 2: SourceMap V3 provenance for bundled/minified Vue declarations
    if let Some(prov) = ctx.provenance {
        for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
            let sp = stmt.span();
            let stmt_pkg = VuePackageKind::from_specifier(prov.pkg_at(sp.start as usize));
            if stmt_pkg.is_some() {
                syms.lib_stmt_indices.insert(stmt_idx);
            }
            match stmt {
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        let lookup = prov.lookup_symbol(id.span.start as usize);
                        let pkg = lookup
                            .and_then(|(p, _)| VuePackageKind::from_specifier(p))
                            .or(stmt_pkg);
                        if pkg.is_some() {
                            syms.lib_stmt_indices.insert(stmt_idx);
                            if let Some((_, Some(orig))) = lookup
                                && let Some(kind) = VueSymbolKind::from_export_name(orig)
                            {
                                syms.record_binding(id.name.as_str().to_string(), kind);
                            }
                        }
                    }
                }
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        let BindingPattern::BindingIdentifier(id) = &d.id else {
                            continue;
                        };
                        let lookup = prov.lookup_symbol(id.span.start as usize);
                        let pkg = lookup
                            .and_then(|(p, _)| VuePackageKind::from_specifier(p))
                            .or(stmt_pkg);
                        if pkg.is_some() {
                            if vd.declarations.len() == 1 {
                                syms.lib_stmt_indices.insert(stmt_idx);
                            }
                            if let Some((_, Some(orig))) = lookup
                                && let Some(kind) = VueSymbolKind::from_export_name(orig)
                            {
                                syms.record_binding(id.name.as_str().to_string(), kind);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Pass 3: Zero-provenance structural AST fingerprinting (2 rounds for dependency chains like
    // escapeHtml + toDisplayString -> ssrInterpolate, and createBaseVNode -> createElementBlock).
    for _round in 0..2 {
        for (stmt_idx, stmt) in ctx.program.body.iter().enumerate() {
            match stmt {
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        let name = id.name.as_str();
                        let fn_src = &ctx.source[f.span.start as usize..f.span.end as usize];
                        if let Some(kind) =
                            fingerprint_vue_function(name, f.params.items.len(), fn_src, &syms)
                        {
                            syms.record_binding(name.to_string(), kind);
                            syms.lib_stmt_indices.insert(stmt_idx);
                        }
                    }
                }
                Statement::VariableDeclaration(vd) => {
                    let single = vd.declarations.len() == 1;
                    for d in &vd.declarations {
                        let BindingPattern::BindingIdentifier(id) = &d.id else {
                            continue;
                        };
                        let Some(init) = &d.init else {
                            continue;
                        };
                        let name = id.name.as_str();
                        let init_unwrapped = unwrap_parens(init);
                        let init_sp = init_unwrapped.span();
                        let init_src =
                            &ctx.source[init_sp.start as usize..init_sp.end as usize];
                        let detected = match init_unwrapped {
                            Expression::FunctionExpression(f) => fingerprint_vue_function(
                                name,
                                f.params.items.len(),
                                init_src,
                                &syms,
                            ),
                            Expression::ArrowFunctionExpression(a) => fingerprint_vue_function(
                                name,
                                a.params.items.len(),
                                init_src,
                                &syms,
                            ),
                            _ => fingerprint_vue_value(name, init_src),
                        };
                        if let Some(kind) = detected {
                            syms.record_binding(name.to_string(), kind);
                            if single {
                                syms.lib_stmt_indices.insert(stmt_idx);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Pass 4: Alias propagation (`const _c = createElementVNode`, `const { normalizeClass: nc } = Vue`)
    for _round in 0..4 {
        let mut changed = false;
        for stmt in &ctx.program.body {
            let Statement::VariableDeclaration(vd) = stmt else {
                continue;
            };
            for d in &vd.declarations {
                let Some(init) = &d.init else {
                    continue;
                };
                let init_u = unwrap_parens(init);
                match (&d.id, init_u) {
                    (BindingPattern::BindingIdentifier(id), Expression::Identifier(rhs)) => {
                        let lhs = id.name.as_str();
                        if !syms.bindings.contains_key(lhs)
                            && let Some(&kind) = syms.bindings.get(rhs.name.as_str())
                        {
                            syms.record_binding(lhs.to_string(), kind);
                            changed = true;
                        }
                    }
                    (
                        BindingPattern::BindingIdentifier(id),
                        Expression::StaticMemberExpression(mem),
                    ) => {
                        let lhs = id.name.as_str();
                        if !syms.bindings.contains_key(lhs)
                            && let Expression::Identifier(ns) = unwrap_parens(&mem.object)
                            && syms.namespaces.contains_key(ns.name.as_str())
                            && let Some(kind) =
                                VueSymbolKind::from_export_name(mem.property.name.as_str())
                        {
                            syms.record_binding(lhs.to_string(), kind);
                            changed = true;
                        }
                    }
                    (BindingPattern::ObjectPattern(obj), Expression::Identifier(ns))
                        if syms.namespaces.contains_key(ns.name.as_str()) =>
                    {
                        for prop in &obj.properties {
                            if let Some(key) = get_property_key_name(&prop.key)
                                && let BindingPattern::BindingIdentifier(local) = &prop.value
                                && !syms.bindings.contains_key(local.name.as_str())
                                && let Some(kind) = VueSymbolKind::from_export_name(&key)
                            {
                                syms.record_binding(local.name.as_str().to_string(), kind);
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Pass 5: Transitive internal library helper closure.
    // In bundled/minified `@vue/server-renderer` and `vue` without sourcemaps, internal helpers
    // (e.g. `renderComponentVNode`, `renderElementVNode`, `setupBlock`, `stringifyStyle`) are
    // called exclusively by fingerprinted library functions and never exported or called by user code.
    expand_transitive_lib_stmts(ctx, &mut syms);

    syms
}

fn collect_stmt_declared_names(stmt: &Statement<'_>) -> Vec<String> {
    let mut names = Vec::new();
    match stmt {
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                names.push(id.name.as_str().to_string());
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                names.push(id.name.as_str().to_string());
            }
        }
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id {
                    names.push(id.name.as_str().to_string());
                }
            }
        }
        _ => {}
    }
    names
}

fn stmt_free_ident_refs<'a>(stmt: &Statement<'a>, tracked: &FxHashSet<String>) -> FxHashSet<String> {
    struct StmtRefCollector<'a, 'b> {
        tracked: &'b FxHashSet<String>,
        scope: ScopeStack<'a>,
        refs: FxHashSet<String>,
    }
    impl<'a> Visit<'a> for StmtRefCollector<'a, '_> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let n = id.name.as_str();
            if self.tracked.contains(n) && !self.scope.is_shadowed(n) {
                self.refs.insert(n.to_string());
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
        fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decl_names(&block.body, &mut self.scope);
            walk::walk_block_statement(self, block);
            self.scope.pop_to(mark);
        }
    }
    let mut c = StmtRefCollector {
        tracked,
        scope: ScopeStack::new(),
        refs: FxHashSet::default(),
    };
    c.visit_statement(stmt);
    c.refs
}

fn expand_transitive_lib_stmts(ctx: &AdapterContext<'_>, syms: &mut VueSymbols) {
    if syms.lib_stmt_indices.is_empty() {
        return;
    }
    // Collect non-exported top-level declarations and their names
    let mut decl_names_by_stmt: Vec<Vec<String>> = Vec::with_capacity(ctx.program.body.len());
    let mut all_decl_names: FxHashSet<String> = FxHashSet::default();
    let mut exported_names: FxHashSet<String> = FxHashSet::default();

    for stmt in &ctx.program.body {
        match stmt {
            Statement::ExportNamedDeclaration(exp) => {
                for s in &exp.specifiers {
                    let local = match &s.local {
                        ModuleExportName::IdentifierName(id) => id.name.as_str(),
                        ModuleExportName::IdentifierReference(id) => id.name.as_str(),
                        ModuleExportName::StringLiteral(sl) => sl.value.as_str().unwrap_or(""),
                    };
                    exported_names.insert(local.to_string());
                }
                decl_names_by_stmt.push(Vec::new());
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if let ExportDefaultDeclarationKind::Identifier(id) = &exp.declaration {
                    exported_names.insert(id.name.as_str().to_string());
                }
                decl_names_by_stmt.push(Vec::new());
            }
            Statement::ExportDeclaration(_) => {
                decl_names_by_stmt.push(Vec::new());
            }
            _ => {
                let names = collect_stmt_declared_names(stmt);
                for n in &names {
                    all_decl_names.insert(n.clone());
                }
                decl_names_by_stmt.push(names);
            }
        }
    }

    if all_decl_names.is_empty() {
        return;
    }

    let refs_by_stmt: Vec<FxHashSet<String>> = ctx
        .program
        .body
        .iter()
        .map(|stmt| stmt_free_ident_refs(stmt, &all_decl_names))
        .collect();

    loop {
        let mut changed = false;
        for (idx, names) in decl_names_by_stmt.iter().enumerate() {
            if names.is_empty() || syms.lib_stmt_indices.contains(&idx) {
                continue;
            }
            if names.iter().any(|n| exported_names.contains(n)) {
                continue;
            }
            // Check if at least one name is referenced by a lib stmt and ZERO are referenced by any non-lib stmt
            let mut ref_by_lib = false;
            let mut ref_by_non_lib = false;
            for (other_idx, other_refs) in refs_by_stmt.iter().enumerate() {
                if other_idx == idx {
                    continue;
                }
                if names.iter().any(|n| other_refs.contains(n)) {
                    if syms.lib_stmt_indices.contains(&other_idx) {
                        ref_by_lib = true;
                    } else {
                        ref_by_non_lib = true;
                        break;
                    }
                }
            }
            if ref_by_lib && !ref_by_non_lib {
                syms.lib_stmt_indices.insert(idx);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

fn fingerprint_vue_value(name: &str, src: &str) -> Option<VueSymbolKind> {
    if src.contains("__isTeleport") {
        return Some(VueSymbolKind::Teleport);
    }
    if src.contains("__isSuspense") {
        return Some(VueSymbolKind::Suspense);
    }
    if src.contains("__isKeepAlive") {
        return Some(VueSymbolKind::KeepAlive);
    }
    if src.contains("v-fgt") && src.contains("Symbol") {
        return Some(VueSymbolKind::Fragment);
    }
    if (src.contains("onCompositionStart") || src.contains("composing"))
        && (src.contains("_assign") || src.contains("addEventListener"))
    {
        return Some(VueSymbolKind::VModelDirective);
    }
    if matches!(
        name,
        "vModelText" | "vModelCheckbox" | "vModelRadio" | "vModelSelect" | "vModelDynamic"
    ) && src.contains('{')
    {
        return Some(VueSymbolKind::VModelDirective);
    }
    None
}

fn fingerprint_vue_function(
    name: &str,
    param_count: usize,
    src: &str,
    known: &VueSymbols,
) -> Option<VueSymbolKind> {
    // 1. escapeHtml (exact 5 HTML entities)
    if param_count == 1
        && src.contains("&quot;")
        && src.contains("&amp;")
        && src.contains("&#39;")
        && src.contains("&lt;")
        && src.contains("&gt;")
    {
        return Some(VueSymbolKind::EscapeHtml);
    }

    // 2. normalizeClass
    if param_count == 1
        && src.contains(".trim()")
        && (src.contains("+\" \"") || src.contains("+ \" \"") || src.contains("+' '") || src.contains("+ ' '"))
        && !src.contains("&quot;")
        && (src.contains("for(") || src.contains("for ("))
    {
        return Some(VueSymbolKind::NormalizeClass);
    }

    // 3. normalizeStyle
    if param_count == 1
        && !src.contains(".trim()")
        && !src.contains("&quot;")
        && (src.contains("isArray") || src.contains("Array.isArray"))
        && (src.contains("for(") || src.contains("for ("))
        && (src.contains("parseStringStyle")
            || (src.contains("in ") && (src.contains("]=") || src.contains("] ="))))
        && (name == "normalizeStyle"
            || src.contains(&format!("{name}("))
            || src.contains("parseStringStyle"))
    {
        return Some(VueSymbolKind::NormalizeStyle);
    }

    // 4. toDisplayString
    if param_count == 1
        && src.contains("JSON.stringify")
        && src.contains("String(")
        && (src.contains("== null")
            || src.contains("==null")
            || src.contains("null ==")
            || src.contains("null=="))
    {
        return Some(VueSymbolKind::ToDisplayString);
    }

    // 5. createStaticVNode
    if param_count == 2 && (src.contains(".staticCount=") || src.contains(".staticCount =")) {
        return Some(VueSymbolKind::CreateStaticVNode);
    }

    // 6. openBlock
    if param_count <= 1
        && src.contains(".push(")
        && (src.contains("? null : []")
            || src.contains("?null:[]")
            || src.contains("? null: []")
            || src.contains("?null : []"))
    {
        return Some(VueSymbolKind::OpenBlock);
    }

    // 7. createBaseVNode / createElementVNode
    if src.contains("__v_isVNode")
        && src.contains("shapeFlag")
        && src.contains("patchFlag")
        && src.contains("dynamicChildren")
    {
        if name == "createVNode" {
            return Some(VueSymbolKind::CreateVNode);
        }
        return Some(VueSymbolKind::CreateElementVNode);
    }

    // 8. createElementBlock / createBlock (calls known createElementVNode / createVNode + block setup)
    if name == "createElementBlock"
        && (src.contains("setupBlock") || src.contains("createBaseVNode") || src.contains("!0") || src.contains("true"))
    {
        return Some(VueSymbolKind::CreateElementBlock);
    }
    if ((src.contains("setupBlock") || (src.contains("currentBlock") && src.contains("dynamicChildren")))
        || (param_count == 6 && (src.contains(",!0)") || src.contains(", !0)") || src.contains(",true)") || src.contains(", true)"))))
        && known.bindings.iter().any(|(b, k)| {
            *k == VueSymbolKind::CreateElementVNode && src.contains(&format!("{b}("))
        })
    {
        return Some(VueSymbolKind::CreateElementBlock);
    }
    if name == "createBlock" && (src.contains("setupBlock") || src.contains("createVNode")) {
        return Some(VueSymbolKind::CreateBlock);
    }

    // 9. createVNode wrapper
    if name == "createVNode"
        && (src.contains("__v_isVNode")
            || src.contains("createBaseVNode")
            || known.bindings.iter().any(|(b, k)| {
                *k == VueSymbolKind::CreateElementVNode && src.contains(&format!("{b}("))
            }))
    {
        return Some(VueSymbolKind::CreateVNode);
    }

    // 10. createTextVNode / createCommentVNode
    if name == "createTextVNode"
        && (src.contains("Text")
            || known.bindings.iter().any(|(b, k)| {
                matches!(
                    k,
                    VueSymbolKind::CreateVNode | VueSymbolKind::CreateElementVNode
                ) && src.contains(&format!("{b}("))
            }))
    {
        return Some(VueSymbolKind::CreateTextVNode);
    }
    if name == "createCommentVNode"
        && (src.contains("Comment")
            || known.bindings.iter().any(|(b, k)| {
                matches!(
                    k,
                    VueSymbolKind::CreateVNode | VueSymbolKind::CreateElementVNode
                ) && src.contains(&format!("{b}("))
            }))
    {
        return Some(VueSymbolKind::CreateCommentVNode);
    }

    // 11. ssrRenderAttrs (both inline-ignore and real @vue/server-renderer `makeMap` form)
    if (src.contains("\"innerHTML\"")
        && src.contains("\"textContent\"")
        && (src.contains("class=\"") || src.contains("style=\"") || src.contains("ref_key")))
        || (param_count == 2
            && (src.contains("for(") || src.contains("for ("))
            && (src.contains("\"textarea\"") || src.contains("'textarea'"))
            && (src.contains("\"value\"") || src.contains("'value'"))
            && (src.contains("class=\"") || src.contains("style=\"")))
    {
        return Some(VueSymbolKind::SsrRenderAttrs);
    }

    // 12. ssrInterpolate (calls escapeHtml(toDisplayString(x)))
    if param_count == 1 {
        let calls_esc = known
            .bindings
            .iter()
            .any(|(b, k)| *k == VueSymbolKind::EscapeHtml && src.contains(&format!("{b}(")));
        let calls_tds = known
            .bindings
            .iter()
            .any(|(b, k)| *k == VueSymbolKind::ToDisplayString && src.contains(&format!("{b}(")));
        let calls_nc = known
            .bindings
            .iter()
            .any(|(b, k)| *k == VueSymbolKind::NormalizeClass && src.contains(&format!("{b}(")));
        let calls_ns = known
            .bindings
            .iter()
            .any(|(b, k)| *k == VueSymbolKind::NormalizeStyle && src.contains(&format!("{b}(")));
        if calls_esc && calls_tds && src.len() < 160 {
            return Some(VueSymbolKind::SsrInterpolate);
        }
        if calls_esc && calls_nc && src.len() < 160 {
            return Some(VueSymbolKind::SsrRenderClass);
        }
        if calls_esc && (calls_ns || src.contains("stringifyStyle")) && src.len() < 320 {
            return Some(VueSymbolKind::SsrRenderStyle);
        }
    }

    // 13. Named SSR helpers when accompanied by known SSR internals
    if name == "ssrInterpolate" && (src.contains("escapeHtml") || src.contains("toDisplayString")) {
        return Some(VueSymbolKind::SsrInterpolate);
    }
    if name == "ssrRenderClass" && (src.contains("escapeHtml") || src.contains("normalizeClass")) {
        return Some(VueSymbolKind::SsrRenderClass);
    }
    if name == "ssrRenderStyle" && (src.contains("escapeHtml") || src.contains("stringifyStyle")) {
        return Some(VueSymbolKind::SsrRenderStyle);
    }
    if name == "ssrRenderAttr"
        && (src.contains("isRenderableAttrValue")
            || src.contains("isSSRSafeAttrName")
            || src.contains("escapeHtml"))
    {
        return Some(VueSymbolKind::SsrRenderAttr);
    }
    if src.contains("unrollBuffer")
        || (name == "renderToString"
            && (src.contains("renderComponentVNode")
                || src.contains("createBuffer")
                || src.contains("ssrRender")))
    {
        return Some(VueSymbolKind::RenderToString);
    }
    if name == "createSSRApp" || src.contains("ensureHydrationRenderer") {
        return Some(VueSymbolKind::CreateSsrApp);
    }

    // 14. Soundness-guard primitives (withDirectives, ssrRenderSlot, ssrRenderComponent)
    if (name == "withDirectives" || src.contains("currentRenderingInstance"))
        && (src.contains(".dirs") || src.contains("vnode.dirs"))
    {
        return Some(VueSymbolKind::WithDirectives);
    }
    if name == "ssrRenderSlot" || (src.contains("<!--[-->") && src.contains("<!--]-->") && param_count >= 4)
    {
        return Some(VueSymbolKind::SsrRenderSlot);
    }
    if name == "ssrRenderComponent" && src.contains("renderComponentVNode") {
        return Some(VueSymbolKind::SsrRenderComponent);
    }
    if name == "resolveDirective" && src.contains("directives") {
        return Some(VueSymbolKind::ResolveDirective);
    }
    if name == "renderSlot" && src.contains("slots") {
        return Some(VueSymbolKind::RenderSlot);
    }

    None
}

/// Resolution result for a callee expression against `VueSymbols` and `ScopeStack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedCallee<'a> {
    Matched(VueSymbolKind),
    Shadowed(&'a str, VueSymbolKind),
    NotVue,
}

fn resolve_callee<'a>(
    callee: &Expression<'a>,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> ResolvedCallee<'a> {
    let mut expr = unwrap_parens(callee);
    // Handle indirect sequence calls `(0, vue.normalizeClass)(...)`
    if let Expression::SequenceExpression(seq) = expr
        && seq.expressions.len() == 2
        && matches!(unwrap_parens(&seq.expressions[0]), Expression::NumericLiteral(_))
    {
        expr = unwrap_parens(&seq.expressions[1]);
    }
    match expr {
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            let Some(&kind) = symbols.bindings.get(name) else {
                return ResolvedCallee::NotVue;
            };
            if scope.is_shadowed(name) {
                ResolvedCallee::Shadowed(name, kind)
            } else {
                ResolvedCallee::Matched(kind)
            }
        }
        Expression::StaticMemberExpression(mem) => {
            let Expression::Identifier(obj_id) = unwrap_parens(&mem.object) else {
                return ResolvedCallee::NotVue;
            };
            let ns = obj_id.name.as_str();
            if !symbols.namespaces.contains_key(ns) {
                return ResolvedCallee::NotVue;
            }
            let Some(kind) = VueSymbolKind::from_export_name(mem.property.name.as_str()) else {
                return ResolvedCallee::NotVue;
            };
            if scope.is_shadowed(ns) {
                ResolvedCallee::Shadowed(ns, kind)
            } else {
                ResolvedCallee::Matched(kind)
            }
        }
        _ => ResolvedCallee::NotVue,
    }
}

fn resolve_ident_symbol<'a>(
    expr: &Expression<'a>,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> ResolvedCallee<'a> {
    resolve_callee(expr, symbols, scope)
}

fn get_property_key_name(key: &PropertyKey<'_>) -> Option<String> {
    if !key.is_expression() {
        return match key {
            PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
            PropertyKey::StringLiteral(s) => s.value.as_str().map(str::to_string),
            PropertyKey::NumericLiteral(n) => Some(js_number_to_string(n.value)),
            _ => None,
        };
    }
    key.as_expression().and_then(get_static_string)
}

fn eval_static_scalar(expr: &Expression<'_>, scope: &ScopeStack<'_>) -> Option<StaticScalar> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(|v| StaticScalar::String(v.to_string())),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => t
            .quasis[0]
            .value
            .cooked
            .as_ref()
            .and_then(|c| c.as_str())
            .map(|v| StaticScalar::String(v.to_string())),
        Expression::NumericLiteral(n) if n.value.is_finite() => Some(StaticScalar::Number(n.value)),
        Expression::BooleanLiteral(b) => Some(StaticScalar::Bool(b.value)),
        Expression::NullLiteral(_) => Some(StaticScalar::Null),
        Expression::Identifier(id) if id.name.as_str() == "undefined" && !scope.is_shadowed("undefined") => {
            Some(StaticScalar::Undefined)
        }
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::UnaryNegation => {
                if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) {
                    Some(StaticScalar::Number(-n.value))
                } else {
                    None
                }
            }
            UnaryOperator::UnaryPlus => {
                if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) {
                    Some(StaticScalar::Number(n.value))
                } else {
                    None
                }
            }
            UnaryOperator::LogicalNot => {
                let inner = eval_static_scalar(&u.argument, scope)?;
                Some(StaticScalar::Bool(!inner.is_truthy()))
            }
            UnaryOperator::Void => {
                if is_pure_constant_literal(&u.argument) {
                    Some(StaticScalar::Undefined)
                } else {
                    None
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn eval_static_int(expr: &Expression<'_>, scope: &ScopeStack<'_>) -> Option<i64> {
    match eval_static_scalar(expr, scope)? {
        StaticScalar::Number(n) if n.is_finite() && n.fract() == 0.0 => Some(n as i64),
        _ => None,
    }
}

fn expr_src<'a>(expr: &Expression<'_>, source: &'a str) -> &'a str {
    let sp = expr.span();
    &source[sp.start as usize..sp.end as usize]
}

// ---------------------------------------------------------------------------
// normalizeClass partial evaluator (exact @vue/shared parity)
// ---------------------------------------------------------------------------

pub fn eval_normalize_class_expr<'a>(
    expr: &Expression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<NormalizedClassIr, VueFallbackError> {
    let expr = unwrap_parens(expr);

    // 1. Static scalar
    if let Some(sc) = eval_static_scalar(expr, scope) {
        return Ok(match sc {
            StaticScalar::String(s) => NormalizedClassIr::Static(s.trim().to_string()),
            _ => NormalizedClassIr::Static(String::new()),
        });
    }

    // 2. Nested normalizeClass(...)
    if let Expression::CallExpression(call) = expr {
        match resolve_callee(&call.callee, symbols, scope) {
            ResolvedCallee::Matched(VueSymbolKind::NormalizeClass) => {
                if call.arguments.len() == 1
                    && let Some(arg) = call.arguments[0].as_expression()
                {
                    return eval_normalize_class_expr(arg, source, symbols, scope);
                }
                return Err(VueFallbackError::DynamicNormalizeClass);
            }
            ResolvedCallee::Shadowed(name, _) => {
                return Err(VueFallbackError::ShadowedBinding {
                    name: name.to_string(),
                });
            }
            _ => return Err(VueFallbackError::DynamicNormalizeClass),
        }
    }

    // 3. ArrayExpression: each element is normalized (and trimmed!) independently, then space-joined
    if let Expression::ArrayExpression(arr) = expr {
        let mut segments: Vec<ClassSegmentIr> = Vec::new();
        let mut needs_outer_trim = false;
        for elem in &arr.elements {
            match elem {
                ArrayExpressionElement::SpreadElement(_) => {
                    return Err(VueFallbackError::DynamicNormalizeClass);
                }
                ArrayExpressionElement::Elision(_) => continue,
                _ => {
                    let Some(item_expr) = elem.as_expression() else {
                        continue;
                    };
                    let sub = eval_normalize_class_expr(item_expr, source, symbols, scope)?;
                    match sub {
                        NormalizedClassIr::Static(s) => {
                            if !s.is_empty() {
                                push_class_static(&mut segments, s);
                            }
                        }
                        NormalizedClassIr::SemiStatic {
                            segments: sub_segs,
                            needs_outer_trim: sub_trim,
                        } => {
                            needs_outer_trim |= sub_trim;
                            for seg in sub_segs {
                                match seg {
                                    ClassSegmentIr::Static(s) if !s.is_empty() => {
                                        push_class_static(&mut segments, s);
                                    }
                                    ClassSegmentIr::Static(_) => {}
                                    other => segments.push(other),
                                }
                            }
                        }
                    }
                }
            }
        }
        return Ok(finalize_class_segments(segments, needs_outer_trim));
    }

    // 4. ObjectExpression: truthy keys joined with " ", trimmed once at the end
    if let Expression::ObjectExpression(obj) = expr {
        let mut raw_static = String::new();
        let mut has_dynamic = false;
        let mut segments: Vec<ClassSegmentIr> = Vec::new();
        let mut needs_outer_trim = false;

        // Audit #17 P0.9 (`vue2`): JS object literals use last-definition-wins for duplicate keys
        // (`{ a: true, a: false, b: true }` -> `"b"`). Deduplicate keys while keeping first-seen
        // property order; bail out if an overwritten earlier duplicate has a non-static value
        // (preserving side effects).
        let mut dedup_props: Vec<(String, &Expression<'_>)> = Vec::with_capacity(obj.properties.len());
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return Err(VueFallbackError::DynamicPropsSpread);
            };
            let Some(key) = get_property_key_name(&p.key) else {
                return Err(VueFallbackError::DynamicPropsSpread);
            };
            if let Some(existing) = dedup_props.iter_mut().find(|(k, _)| k == &key) {
                if eval_static_scalar(existing.1, scope).is_none() {
                    return Err(VueFallbackError::DynamicPropsSpread);
                }
                existing.1 = &p.value;
            } else {
                dedup_props.push((key, &p.value));
            }
        }

        for (key, value_expr) in dedup_props {
            if let Some(sc) = eval_static_scalar(value_expr, scope) {
                if sc.is_truthy() {
                    if !has_dynamic {
                        raw_static.push_str(&key);
                        raw_static.push(' ');
                    } else {
                        if key.trim() != key {
                            needs_outer_trim = true;
                        }
                        push_class_static(&mut segments, key);
                    }
                }
            } else {
                if !has_dynamic {
                    has_dynamic = true;
                    let flushed = raw_static.trim_start().trim_end_matches(' ');
                    if !flushed.is_empty() {
                        if flushed.trim() != flushed {
                            needs_outer_trim = true;
                        }
                        segments.push(ClassSegmentIr::Static(flushed.to_string()));
                    }
                    raw_static.clear();
                }
                if key.trim() != key {
                    needs_outer_trim = true;
                }
                segments.push(ClassSegmentIr::CondFlag {
                    cond_src: expr_src(value_expr, source).to_string(),
                    class_name: key,
                });
            }
        }
        if !has_dynamic {
            return Ok(NormalizedClassIr::Static(raw_static.trim().to_string()));
        }
        return Ok(finalize_class_segments(segments, needs_outer_trim));
    }

    // 5. ConditionalExpression (`cond ? a : b`)
    if let Expression::ConditionalExpression(cond) = expr {
        let then_ir = eval_normalize_class_expr(&cond.consequent, source, symbols, scope)?;
        let else_ir = eval_normalize_class_expr(&cond.alternate, source, symbols, scope)?;
        if let (NormalizedClassIr::Static(t), NormalizedClassIr::Static(e)) = (then_ir, else_ir) {
            if t == e && is_pure_constant_literal(&cond.test) {
                return Ok(NormalizedClassIr::Static(t));
            }
            if t.is_empty() && e.is_empty() && is_pure_constant_literal(&cond.test) {
                return Ok(NormalizedClassIr::Static(String::new()));
            }
            let needs_trim = t.trim() != t || e.trim() != e;
            return Ok(NormalizedClassIr::SemiStatic {
                segments: vec![ClassSegmentIr::CondTernary {
                    cond_src: expr_src(&cond.test, source).to_string(),
                    then_class: t,
                    else_class: e,
                }],
                needs_outer_trim: needs_trim,
            });
        }
        return Err(VueFallbackError::DynamicNormalizeClass);
    }

    // 6. LogicalExpression (`cond && "active"`)
    if let Expression::LogicalExpression(log) = expr
        && log.operator == LogicalOperator::And
    {
        let right_ir = eval_normalize_class_expr(&log.right, source, symbols, scope)?;
        if let NormalizedClassIr::Static(cls) = right_ir {
            if cls.is_empty() && is_pure_constant_literal(&log.left) {
                return Ok(NormalizedClassIr::Static(String::new()));
            }
            let needs_trim = cls.trim() != cls;
            return Ok(NormalizedClassIr::SemiStatic {
                segments: vec![ClassSegmentIr::CondFlag {
                    cond_src: expr_src(&log.left, source).to_string(),
                    class_name: cls,
                }],
                needs_outer_trim: needs_trim,
            });
        }
    }

    Err(VueFallbackError::DynamicNormalizeClass)
}

fn push_class_static(segments: &mut Vec<ClassSegmentIr>, s: String) {
    if let Some(ClassSegmentIr::Static(prev)) = segments.last_mut() {
        prev.push(' ');
        prev.push_str(&s);
    } else {
        segments.push(ClassSegmentIr::Static(s));
    }
}

fn finalize_class_segments(
    segments: Vec<ClassSegmentIr>,
    needs_outer_trim: bool,
) -> NormalizedClassIr {
    if segments.is_empty() {
        return NormalizedClassIr::Static(String::new());
    }
    if segments.len() == 1
        && let ClassSegmentIr::Static(s) = &segments[0]
    {
        return NormalizedClassIr::Static(s.trim().to_string());
    }
    NormalizedClassIr::SemiStatic {
        segments,
        needs_outer_trim,
    }
}

// ---------------------------------------------------------------------------
// normalizeStyle partial evaluator (exact @vue/shared parity)
// ---------------------------------------------------------------------------

fn eval_static_style_val(expr: &Expression<'_>, scope: &ScopeStack<'_>) -> Option<StaticStyleVal> {
    let expr = unwrap_parens(expr);
    if let Some(sc) = eval_static_scalar(expr, scope) {
        return Some(match sc {
            StaticScalar::String(s) => StaticStyleVal::String(s),
            StaticScalar::Number(n) => StaticStyleVal::Number(n),
            StaticScalar::Bool(_) | StaticScalar::Null | StaticScalar::Undefined => {
                StaticStyleVal::NullOrBool
            }
        });
    }
    if let Expression::ArrayExpression(arr) = expr {
        let mut items = Vec::with_capacity(arr.elements.len());
        for el in &arr.elements {
            let e = el.as_expression()?;
            match eval_static_scalar(e, scope)? {
                StaticScalar::String(s) => items.push(StaticStyleScalar::String(s)),
                StaticScalar::Number(n) => items.push(StaticStyleScalar::Number(n)),
                _ => return None,
            }
        }
        return Some(StaticStyleVal::Array(items));
    }
    None
}

fn insert_style_entry(
    entries: &mut Vec<(String, StyleEntryExpr)>,
    key: String,
    val: StyleEntryExpr,
) -> Result<(), VueFallbackError> {
    if let Some(existing) = entries.iter_mut().find(|(k, _)| *k == key) {
        // Avoid dropping a prior dynamic expression that may have side effects
        if matches!(existing.1, StyleEntryExpr::DynamicExpr(_)) {
            return Err(VueFallbackError::DynamicNormalizeStyle);
        }
        existing.1 = val;
    } else {
        entries.push((key, val));
    }
    Ok(())
}

fn eval_style_object_literal<'a>(
    obj: &ObjectExpression<'a>,
    source: &str,
    scope: &ScopeStack<'a>,
) -> Result<Vec<(String, StyleEntryExpr)>, VueFallbackError> {
    let mut entries = Vec::with_capacity(obj.properties.len());
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return Err(VueFallbackError::DynamicPropsSpread);
        };
        let Some(key) = get_property_key_name(&p.key) else {
            return Err(VueFallbackError::DynamicPropsSpread);
        };
        let val = if let Some(sv) = eval_static_style_val(&p.value, scope) {
            StyleEntryExpr::Static(sv)
        } else {
            StyleEntryExpr::DynamicExpr(expr_src(&p.value, source).to_string())
        };
        insert_style_entry(&mut entries, key, val)?;
    }
    Ok(entries)
}

fn eval_style_branch_entries<'a>(
    expr: &Expression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<Vec<(String, StyleEntryExpr)>, VueFallbackError> {
    let expr = unwrap_parens(expr);
    if let Some(sc) = eval_static_scalar(expr, scope) {
        return match sc {
            StaticScalar::String(s) => Ok(parse_string_style(&s)
                .into_iter()
                .map(|(k, v)| (k, StyleEntryExpr::Static(StaticStyleVal::String(v))))
                .collect()),
            _ => Ok(Vec::new()),
        };
    }
    if let Expression::ObjectExpression(obj) = expr {
        return eval_style_object_literal(obj, source, scope);
    }
    if let Expression::CallExpression(call) = expr
        && matches!(
            resolve_callee(&call.callee, symbols, scope),
            ResolvedCallee::Matched(VueSymbolKind::NormalizeStyle)
        )
        && call.arguments.len() == 1
        && let Some(arg) = call.arguments[0].as_expression()
    {
        return eval_style_branch_entries(arg, source, symbols, scope);
    }
    Err(VueFallbackError::DynamicNormalizeStyle)
}

pub fn eval_normalize_style_expr<'a>(
    expr: &Expression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<NormalizedStyleIr, VueFallbackError> {
    let expr = unwrap_parens(expr);

    if let Some(sc) = eval_static_scalar(expr, scope) {
        return Ok(match sc {
            StaticScalar::String(_) => NormalizedStyleIr::Passthrough {
                expr_src: expr_src(expr, source).to_string(),
            },
            _ => NormalizedStyleIr::Undefined,
        });
    }

    if let Expression::ObjectExpression(obj) = expr {
        // Guard against spread / dynamic computed props for strict fallback parity
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return Err(VueFallbackError::DynamicPropsSpread);
            };
            if get_property_key_name(&p.key).is_none() {
                return Err(VueFallbackError::DynamicPropsSpread);
            }
        }
        return Ok(NormalizedStyleIr::Passthrough {
            expr_src: expr_src(expr, source).to_string(),
        });
    }

    if let Expression::CallExpression(call) = expr {
        match resolve_callee(&call.callee, symbols, scope) {
            ResolvedCallee::Matched(VueSymbolKind::NormalizeStyle) => {
                if call.arguments.len() == 1
                    && let Some(arg) = call.arguments[0].as_expression()
                {
                    return eval_normalize_style_expr(arg, source, symbols, scope);
                }
                return Err(VueFallbackError::DynamicNormalizeStyle);
            }
            ResolvedCallee::Shadowed(name, _) => {
                return Err(VueFallbackError::ShadowedBinding {
                    name: name.to_string(),
                });
            }
            _ => return Err(VueFallbackError::DynamicNormalizeStyle),
        }
    }

    if let Expression::ArrayExpression(arr) = expr {
        struct StyleCondSplit {
            cond_src: String,
            then_entries: Vec<(String, StyleEntryExpr)>,
            else_entries: Vec<(String, StyleEntryExpr)>,
        }
        let mut entries: Vec<(String, StyleEntryExpr)> = Vec::new();
        let mut cond_split: Option<StyleCondSplit> = None;

        for elem in &arr.elements {
            match elem {
                ArrayExpressionElement::SpreadElement(_) => {
                    return Err(VueFallbackError::DynamicNormalizeStyle);
                }
                ArrayExpressionElement::Elision(_) => continue,
                _ => {
                    let Some(item_expr) = elem.as_expression() else {
                        continue;
                    };
                    let item_u = unwrap_parens(item_expr);
                    if let Expression::ConditionalExpression(cond) = item_u {
                        if cond_split.is_some() {
                            return Err(VueFallbackError::DynamicNormalizeStyle);
                        }
                        let then_add =
                            eval_style_branch_entries(&cond.consequent, source, symbols, scope)?;
                        let else_add =
                            eval_style_branch_entries(&cond.alternate, source, symbols, scope)?;
                        // Only split when existing entries are all static (avoid duplicating dynamic exprs)
                        if entries
                            .iter()
                            .any(|(_, v)| matches!(v, StyleEntryExpr::DynamicExpr(_)))
                        {
                            return Err(VueFallbackError::DynamicNormalizeStyle);
                        }
                        let mut then_entries = entries.clone();
                        for (k, v) in then_add {
                            insert_style_entry(&mut then_entries, k, v)?;
                        }
                        let mut else_entries = entries.clone();
                        for (k, v) in else_add {
                            insert_style_entry(&mut else_entries, k, v)?;
                        }
                        cond_split = Some(StyleCondSplit {
                            cond_src: expr_src(&cond.test, source).to_string(),
                            then_entries,
                            else_entries,
                        });
                    } else {
                        let sub = eval_style_branch_entries(item_u, source, symbols, scope)?;
                        if let Some(ref mut split) = cond_split {
                            if sub
                                .iter()
                                .any(|(_, v)| matches!(v, StyleEntryExpr::DynamicExpr(_)))
                            {
                                return Err(VueFallbackError::DynamicNormalizeStyle);
                            }
                            for (k, v) in sub {
                                insert_style_entry(&mut split.then_entries, k.clone(), v.clone())?;
                                insert_style_entry(&mut split.else_entries, k, v)?;
                            }
                        } else {
                            for (k, v) in sub {
                                insert_style_entry(&mut entries, k, v)?;
                            }
                        }
                    }
                }
            }
        }

        if let Some(StyleCondSplit { cond_src, then_entries, else_entries }) = cond_split {
            return Ok(NormalizedStyleIr::Conditional {
                cond_src,
                then_entries,
                else_entries,
            });
        }

        let all_static = entries
            .iter()
            .all(|(_, v)| matches!(v, StyleEntryExpr::Static(_)));
        if all_static {
            let static_entries = entries
                .into_iter()
                .filter_map(|(k, v)| match v {
                    StyleEntryExpr::Static(sv) => Some((k, sv)),
                    StyleEntryExpr::DynamicExpr(_) => None,
                })
                .collect();
            return Ok(NormalizedStyleIr::StaticObject(static_entries));
        }
        return Ok(NormalizedStyleIr::SemiStaticObject(entries));
    }

    Err(VueFallbackError::DynamicNormalizeStyle)
}

/// Evaluate a style prop expression to a fully static CSS string (for `createStaticVNode` / static SSR).
fn eval_static_style_css<'a>(
    expr: &Expression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Option<String> {
    let expr = unwrap_parens(expr);
    if let Some(sc) = eval_static_scalar(expr, scope) {
        return Some(match sc {
            StaticScalar::String(s) => s,
            _ => String::new(),
        });
    }
    if let Expression::ObjectExpression(obj) = expr {
        let entries = eval_style_object_literal(obj, source, scope).ok()?;
        let mut static_entries = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            match v {
                StyleEntryExpr::Static(sv) => static_entries.push((k, sv)),
                StyleEntryExpr::DynamicExpr(_) => return None,
            }
        }
        return Some(stringify_style(&static_entries));
    }
    if let Expression::ArrayExpression(_) = expr {
        let ir = eval_normalize_style_expr(expr, source, symbols, scope).ok()?;
        if let NormalizedStyleIr::StaticObject(entries) = ir {
            return Some(stringify_style(&entries));
        }
        return None;
    }
    if let Expression::CallExpression(call) = expr
        && matches!(
            resolve_callee(&call.callee, symbols, scope),
            ResolvedCallee::Matched(VueSymbolKind::NormalizeStyle)
        )
        && call.arguments.len() == 1
        && let Some(arg) = call.arguments[0].as_expression()
    {
        return eval_static_style_css(arg, source, symbols, scope);
    }
    None
}

// ---------------------------------------------------------------------------
// Static VNode tree evaluator
// ---------------------------------------------------------------------------

pub fn eval_static_vnode<'a>(
    expr: &Expression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<StaticVNodeIr, VueFallbackError> {
    let expr = unwrap_parens(expr);

    if let Some(sc) = eval_static_scalar(expr, scope) {
        return match sc {
            StaticScalar::String(s) => Ok(StaticVNodeIr::Text(s)),
            StaticScalar::Number(n) => Ok(StaticVNodeIr::Text(js_number_to_string(n))),
            _ => Err(VueFallbackError::UnsupportedVNode {
                reason: "non-text scalar VNode".to_string(),
            }),
        };
    }

    let Expression::CallExpression(call) = expr else {
        return Err(VueFallbackError::UnsupportedVNode {
            reason: "dynamic expression".to_string(),
        });
    };

    let kind = match resolve_callee(&call.callee, symbols, scope) {
        ResolvedCallee::Matched(k) => k,
        ResolvedCallee::Shadowed(name, _) => {
            return Err(VueFallbackError::ShadowedBinding {
                name: name.to_string(),
            });
        }
        ResolvedCallee::NotVue => {
            return Err(VueFallbackError::UnsupportedVNode {
                reason: "non-Vue call expression".to_string(),
            });
        }
    };

    match kind {
        VueSymbolKind::WithDirectives | VueSymbolKind::ResolveDirective => {
            Err(VueFallbackError::DynamicDirective)
        }
        VueSymbolKind::RenderSlot | VueSymbolKind::CreateSlots | VueSymbolKind::SsrRenderSlot => {
            Err(VueFallbackError::Slots)
        }
        VueSymbolKind::CreateElementBlock | VueSymbolKind::CreateBlock | VueSymbolKind::OpenBlock => {
            Err(VueFallbackError::UnsupportedVNode {
                reason: "block boundary".to_string(),
            })
        }
        VueSymbolKind::CreateTextVNode => {
            // createTextVNode(text = " ", flag = 0)
            if let Some(flag_arg) = call.arguments.get(1).and_then(Argument::as_expression) {
                match eval_static_scalar(flag_arg, scope) {
                    Some(StaticScalar::Null | StaticScalar::Undefined) => {}
                    Some(StaticScalar::Number(n)) if n == 0.0 || n == -1.0 => {}
                    Some(StaticScalar::Number(n)) => {
                        return Err(VueFallbackError::DynamicPatchFlag { flag: n as i64 });
                    }
                    _ => {
                        return Err(VueFallbackError::DynamicPatchFlag { flag: 1 });
                    }
                }
            }
            let text = match call.arguments.first() {
                None => " ".to_string(),
                Some(arg) => {
                    let Some(e) = arg.as_expression() else {
                        return Err(VueFallbackError::UnsupportedVNode {
                            reason: "spread in createTextVNode".to_string(),
                        });
                    };
                    match eval_static_scalar(e, scope) {
                        Some(StaticScalar::String(s)) => s,
                        Some(StaticScalar::Number(n)) => js_number_to_string(n),
                        Some(StaticScalar::Undefined) => " ".to_string(),
                        _ => {
                            return Err(VueFallbackError::UnsupportedVNode {
                                reason: "dynamic text in createTextVNode".to_string(),
                            });
                        }
                    }
                }
            };
            Ok(StaticVNodeIr::Text(text))
        }
        VueSymbolKind::CreateCommentVNode => {
            if let Some(as_block) = call.arguments.get(1).and_then(Argument::as_expression)
                && !matches!(
                    eval_static_scalar(as_block, scope),
                    Some(StaticScalar::Bool(false) | StaticScalar::Undefined | StaticScalar::Null)
                )
            {
                return Err(VueFallbackError::UnsupportedVNode {
                    reason: "block comment VNode".to_string(),
                });
            }
            let text = match call.arguments.first() {
                None => String::new(),
                Some(arg) => {
                    let Some(e) = arg.as_expression() else {
                        return Err(VueFallbackError::UnsupportedVNode {
                            reason: "spread in createCommentVNode".to_string(),
                        });
                    };
                    match eval_static_scalar(e, scope) {
                        Some(StaticScalar::String(s)) => s,
                        Some(StaticScalar::Undefined) => String::new(),
                        _ => {
                            return Err(VueFallbackError::UnsupportedVNode {
                                reason: "dynamic comment text".to_string(),
                            });
                        }
                    }
                }
            };
            Ok(StaticVNodeIr::Comment(text))
        }
        VueSymbolKind::CreateElementVNode | VueSymbolKind::CreateVNode | VueSymbolKind::H => {
            let Some(type_arg) = call.arguments.first().and_then(Argument::as_expression) else {
                return Err(VueFallbackError::UnsupportedVNode {
                    reason: "missing tag argument".to_string(),
                });
            };

            // Check for built-in structural components (Teleport, Suspense, KeepAlive, Transition)
            if let ResolvedCallee::Matched(tk) = resolve_ident_symbol(type_arg, symbols, scope)
                && let Some(bname) = tk.builtin_name()
            {
                return Err(VueFallbackError::BuiltinComponent {
                    name: bname.to_string(),
                });
            }

            let Some(tag) = get_static_string(type_arg) else {
                return Err(VueFallbackError::UnsupportedVNode {
                    reason: "dynamic tag or component".to_string(),
                });
            };

            // 4th arg: patchFlag (must be absent / null / undefined / 0 / -1)
            if let Some(flag_arg) = call.arguments.get(3).and_then(Argument::as_expression) {
                match eval_static_scalar(flag_arg, scope) {
                    Some(StaticScalar::Null | StaticScalar::Undefined) => {}
                    Some(StaticScalar::Number(n)) if n == 0.0 || n == -1.0 => {}
                    Some(StaticScalar::Number(n)) => {
                        return Err(VueFallbackError::DynamicPatchFlag { flag: n as i64 });
                    }
                    _ => return Err(VueFallbackError::DynamicPatchFlag { flag: 1 }),
                }
            }

            // 5th arg: dynamicProps (must be absent / null / undefined)
            if let Some(dp_arg) = call.arguments.get(4).and_then(Argument::as_expression)
                && !matches!(
                    eval_static_scalar(dp_arg, scope),
                    Some(StaticScalar::Null | StaticScalar::Undefined)
                )
            {
                return Err(VueFallbackError::DynamicPropsSpread);
            }

            // 2nd arg: props (or children shorthand for `h("div", "text")` / `h("div", [...])`)
            let mut props: Vec<(String, StaticPropVal)> = Vec::new();
            let mut children_arg_idx = 2usize;
            if let Some(arg1) = call.arguments.get(1) {
                let Some(e1) = arg1.as_expression() else {
                    return Err(VueFallbackError::DynamicPropsSpread);
                };
                let e1_u = unwrap_parens(e1);
                if kind == VueSymbolKind::H
                    && call.arguments.len() == 2
                    && !matches!(
                        e1_u,
                        Expression::ObjectExpression(_) | Expression::NullLiteral(_)
                    )
                    && !matches!(eval_static_scalar(e1_u, scope), Some(StaticScalar::Undefined))
                {
                    children_arg_idx = 1;
                } else {
                    match e1_u {
                        Expression::NullLiteral(_) => {}
                        _ if matches!(
                            eval_static_scalar(e1_u, scope),
                            Some(StaticScalar::Undefined)
                        ) => {}
                        Expression::ObjectExpression(obj) => {
                            props = eval_static_vnode_props(obj, source, symbols, scope)?;
                        }
                        _ => return Err(VueFallbackError::DynamicPropsSpread),
                    }
                }
            }

            // 3rd arg: children
            let mut children: Vec<StaticVNodeIr> = Vec::new();
            if let Some(carg) = call.arguments.get(children_arg_idx) {
                let Some(ce) = carg.as_expression() else {
                    return Err(VueFallbackError::UnsupportedVNode {
                        reason: "spread children".to_string(),
                    });
                };
                let ce_u = unwrap_parens(ce);
                match ce_u {
                    Expression::NullLiteral(_) => {}
                    _ if matches!(eval_static_scalar(ce_u, scope), Some(StaticScalar::Undefined)) => {}
                    Expression::ObjectExpression(_) => {
                        return Err(VueFallbackError::Slots);
                    }
                    Expression::ArrayExpression(arr) => {
                        for el in &arr.elements {
                            match el {
                                ArrayExpressionElement::SpreadElement(_) => {
                                    return Err(VueFallbackError::UnsupportedVNode {
                                        reason: "spread child".to_string(),
                                    });
                                }
                                ArrayExpressionElement::Elision(_) => continue,
                                _ => {
                                    let Some(item_e) = el.as_expression() else {
                                        continue;
                                    };
                                    children.push(eval_static_vnode(item_e, source, symbols, scope)?);
                                }
                            }
                        }
                    }
                    _ => {
                        children.push(eval_static_vnode(ce_u, source, symbols, scope)?);
                    }
                }
            }

            Ok(StaticVNodeIr::Element {
                tag,
                props,
                children,
            })
        }
        _ => Err(VueFallbackError::UnsupportedVNode {
            reason: "unsupported Vue helper in VNode tree".to_string(),
        }),
    }
}

fn eval_static_vnode_props<'a>(
    obj: &ObjectExpression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<Vec<(String, StaticPropVal)>, VueFallbackError> {
    let mut props = Vec::with_capacity(obj.properties.len());
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return Err(VueFallbackError::DynamicPropsSpread);
        };
        let Some(key) = get_property_key_name(&p.key) else {
            return Err(VueFallbackError::DynamicPropsSpread);
        };
        if key == "modelValue" || key == "modelModifiers" || key.starts_with("onUpdate:") {
            return Err(VueFallbackError::VModel);
        }
        if is_on_prop(&key)
            || matches!(
                key.as_str(),
                "key" | "ref" | "ref_key" | "ref_for" | "innerHTML" | "textContent"
            )
        {
            return Err(VueFallbackError::UnsupportedVNode {
                reason: format!("dynamic/special prop `{key}`"),
            });
        }
        if key == "class" {
            let cls = eval_normalize_class_expr(&p.value, source, symbols, scope)?;
            let NormalizedClassIr::Static(s) = cls else {
                return Err(VueFallbackError::UnsupportedVNode {
                    reason: "dynamic class prop".to_string(),
                });
            };
            props.push((key, StaticPropVal::Class(s)));
        } else if key == "style" {
            let Some(css) = eval_static_style_css(&p.value, source, symbols, scope) else {
                return Err(VueFallbackError::UnsupportedVNode {
                    reason: "dynamic style prop".to_string(),
                });
            };
            props.push((key, StaticPropVal::Style(css)));
        } else {
            let Some(sc) = eval_static_scalar(&p.value, scope) else {
                return Err(VueFallbackError::UnsupportedVNode {
                    reason: format!("dynamic value for prop `{key}`"),
                });
            };
            props.push((key, StaticPropVal::Scalar(sc)));
        }
    }
    Ok(props)
}

// ---------------------------------------------------------------------------
// SSR attrs & _push folding evaluator
// ---------------------------------------------------------------------------

pub fn eval_ssr_attrs_call<'a>(
    call: &CallExpression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<SsrAttrsIr, VueFallbackError> {
    let Some(arg0) = call.arguments.first().and_then(Argument::as_expression) else {
        return Err(VueFallbackError::DynamicSsrAttrs);
    };
    let Expression::ObjectExpression(obj) = unwrap_parens(arg0) else {
        return Err(VueFallbackError::DynamicSsrAttrs);
    };
    let tag: Option<String> = match call.arguments.get(1) {
        None => None,
        Some(a1) => {
            let Some(e1) = a1.as_expression() else {
                return Err(VueFallbackError::DynamicSsrAttrs);
            };
            match eval_static_scalar(e1, scope) {
                Some(StaticScalar::String(s)) => Some(s),
                Some(StaticScalar::Null | StaticScalar::Undefined) => None,
                _ => return Err(VueFallbackError::DynamicSsrAttrs),
            }
        }
    };

    let mut parts: Vec<SsrAttrPart> = Vec::new();
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return Err(VueFallbackError::DynamicPropsSpread);
        };
        let Some(key) = get_property_key_name(&p.key) else {
            return Err(VueFallbackError::DynamicPropsSpread);
        };
        if is_ignored_ssr_prop(&key)
            || is_on_prop(&key)
            || (tag.as_deref() == Some("textarea") && key == "value")
        {
            // Keep pure skipped props omitted; bail if skipped prop has side effects
            if !is_pure_constant_literal(&p.value) {
                return Err(VueFallbackError::DynamicSsrAttrs);
            }
            continue;
        }
        if key == "class" {
            let cls = eval_normalize_class_expr(&p.value, source, symbols, scope)?;
            match cls {
                NormalizedClassIr::Static(s) => {
                    parts.push(SsrAttrPart::StaticHtml(format!(
                        " class=\"{}\"",
                        escape_html(&s)
                    )));
                }
                semi => parts.push(SsrAttrPart::DynamicClass(semi)),
            }
        } else if key == "style" {
            if let Some(css) = eval_static_style_css(&p.value, source, symbols, scope) {
                parts.push(SsrAttrPart::StaticHtml(format!(
                    " style=\"{}\"",
                    escape_html(&css)
                )));
            } else {
                parts.push(SsrAttrPart::DynamicStyleExpr {
                    expr_src: expr_src(&p.value, source).to_string(),
                });
            }
        } else {
            let attr_name = props_to_attr_name(&key, tag.as_deref());
            if !is_ssr_safe_attr_name(&attr_name) {
                if !is_pure_constant_literal(&p.value) {
                    return Err(VueFallbackError::DynamicSsrAttrs);
                }
                continue;
            }
            if let Some(sc) = eval_static_scalar(&p.value, scope) {
                let html = render_static_prop_html(
                    &key,
                    &StaticPropVal::Scalar(sc),
                    tag.as_deref(),
                    HtmlRenderMode::Ssr,
                );
                if !html.is_empty() {
                    parts.push(SsrAttrPart::StaticHtml(html));
                }
            } else {
                parts.push(SsrAttrPart::DynamicAttr {
                    is_boolean: is_boolean_attr(&attr_name),
                    attr_name,
                    value_expr_src: expr_src(&p.value, source).to_string(),
                });
            }
        }
    }

    Ok(SsrAttrsIr { parts })
}

// ---------------------------------------------------------------------------
// Planned edits & full module analysis
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PlannedReplacement {
    pub span: ByteSpan,
    pub replacement: String,
    pub diag_code: &'static str,
    pub diag_message: String,
    /// True if this replacement eliminates a `@vue/server-renderer` call site.
    pub eliminated_ssr: bool,
}

#[derive(Debug, Clone)]
pub struct HoistedStaticVNodeDecl {
    pub var_name: String,
    pub init_expr: String,
    pub uses_create_static_vnode: bool,
}

#[derive(Debug, Default)]
pub struct VueAnalysisResult {
    pub symbols: VueSymbols,
    pub replacements: Vec<PlannedReplacement>,
    pub hoisted_decls: Vec<HoistedStaticVNodeDecl>,
    pub hoist_insert_offset: usize,
    pub used_runtime: BTreeSet<VueRuntimeFeature>,
    pub diagnostics: Vec<Diagnostic>,
    pub needs_esm_static_vnode_import: Option<(String, String)>,
    pub can_erase_ssr: bool,
    pub can_erase_shared: bool,
    pub can_erase_core: bool,
}

/// Static SSR component table built from top-level component declarations.
#[derive(Debug, Clone)]
enum StaticSsrComponentInfo {
    StaticHtml(String),
    Dynamic(String),
}

fn detect_static_ssr_components<'a>(
    ctx: &AdapterContext<'a>,
    symbols: &VueSymbols,
) -> FxHashMap<String, StaticSsrComponentInfo> {
    let mut map: FxHashMap<String, StaticSsrComponentInfo> = FxHashMap::default();
    let scope = ScopeStack::new();

    for (idx, stmt) in ctx.program.body.iter().enumerate() {
        if symbols.lib_stmt_indices.contains(&idx) {
            continue;
        }
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let Some(init) = &d.init else {
                        continue;
                    };
                    if let Some(info) =
                        analyze_component_expr(init, ctx.source, symbols, &scope)
                    {
                        map.insert(id.name.as_str().to_string(), info);
                    }
                }
            }
            Statement::ExportDeclaration(exp) => {
                if let Declaration::VariableDeclaration(vd) = &exp.declaration {
                    for d in &vd.declarations {
                        let BindingPattern::BindingIdentifier(id) = &d.id else {
                            continue;
                        };
                        let Some(init) = &d.init else {
                            continue;
                        };
                        if let Some(info) =
                            analyze_component_expr(init, ctx.source, symbols, &scope)
                        {
                            map.insert(id.name.as_str().to_string(), info);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    map
}

fn analyze_component_expr<'a>(
    expr: &Expression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Option<StaticSsrComponentInfo> {
    let mut u = unwrap_parens(expr);
    // Unwrap `defineComponent({ ... })`
    if let Expression::CallExpression(call) = u
        && let Expression::Identifier(id) = unwrap_parens(&call.callee)
        && id.name.as_str() == "defineComponent"
        && call.arguments.len() == 1
        && let Some(arg0) = call.arguments[0].as_expression()
    {
        u = unwrap_parens(arg0);
    }

    let Expression::ObjectExpression(obj) = u else {
        return None;
    };

    let mut ssr_render_fn: Option<&Function<'a>> = None;
    let mut ssr_render_method: Option<&ObjectMethodProperty<'a>> = None;
    let mut render_fn: Option<&Function<'a>> = None;
    let mut render_method: Option<&ObjectMethodProperty<'a>> = None;
    let mut render_arrow: Option<&oxc_ast::ast::ArrowFunctionExpression<'a>> = None;
    let mut has_disqualifying_option: Option<String> = None;

    for prop in &obj.properties {
        match prop {
            ObjectPropertyKind::SpreadProperty(_) => {
                return Some(StaticSsrComponentInfo::Dynamic(
                    "component options spread".to_string(),
                ));
            }
            ObjectPropertyKind::MethodProperty(m) => {
                let Some(key) = get_property_key_name(&m.key) else {
                    return Some(StaticSsrComponentInfo::Dynamic(
                        "computed component method key".to_string(),
                    ));
                };
                if m.kind != ObjectMethodKind::Method {
                    has_disqualifying_option = Some(format!("accessor method `{key}`"));
                    continue;
                }
                match key.as_str() {
                    "ssrRender" => ssr_render_method = Some(m),
                    "render" => render_method = Some(m),
                    other => {
                        has_disqualifying_option = Some(format!("component method `{other}`"));
                    }
                }
            }
            ObjectPropertyKind::ObjectProperty(p) => {
                let Some(key) = get_property_key_name(&p.key) else {
                    return Some(StaticSsrComponentInfo::Dynamic(
                        "computed component option key".to_string(),
                    ));
                };
                match key.as_str() {
                    "ssrRender" => {
                        if let Expression::FunctionExpression(f) = unwrap_parens(&p.value) {
                            ssr_render_fn = Some(f);
                        } else {
                            has_disqualifying_option = Some("non-function ssrRender".to_string());
                        }
                    }
                    "render" => match unwrap_parens(&p.value) {
                        Expression::FunctionExpression(f) => render_fn = Some(f),
                        Expression::ArrowFunctionExpression(a) => render_arrow = Some(a),
                        _ => has_disqualifying_option = Some("non-function render".to_string()),
                    },
                    "name" | "__file" | "__hmrId" | "inheritAttrs" => {}
                    "directives" => {
                        has_disqualifying_option = Some("component directives".to_string());
                    }
                    other => {
                        has_disqualifying_option = Some(format!("component option `{other}`"));
                    }
                }
            }
        }
    }

    if ssr_render_fn.is_none()
        && ssr_render_method.is_none()
        && render_fn.is_none()
        && render_method.is_none()
        && render_arrow.is_none()
    {
        return None;
    }

    if let Some(reason) = has_disqualifying_option {
        return Some(StaticSsrComponentInfo::Dynamic(reason));
    }

    if let Some(f) = ssr_render_fn {
        return Some(match eval_static_ssr_render_parts(f.r#async, f.generator, &f.params, f.body.as_deref(), source, symbols) {
            Ok(html) => StaticSsrComponentInfo::StaticHtml(html),
            Err(err) => StaticSsrComponentInfo::Dynamic(err.to_string()),
        });
    }

    if let Some(m) = ssr_render_method {
        return Some(match eval_static_ssr_render_parts(
            m.value.r#async,
            m.value.generator,
            &m.value.params,
            m.value.body.as_deref(),
            source,
            symbols,
        ) {
            Ok(html) => StaticSsrComponentInfo::StaticHtml(html),
            Err(err) => StaticSsrComponentInfo::Dynamic(err.to_string()),
        });
    }

    if let Some(f) = render_fn {
        return Some(match eval_static_render_parts(
            f.r#async,
            f.generator,
            &f.params,
            f.body.as_deref(),
            source,
            symbols,
        ) {
            Ok(html) => StaticSsrComponentInfo::StaticHtml(html),
            Err(err) => StaticSsrComponentInfo::Dynamic(err.to_string()),
        });
    }

    if let Some(m) = render_method {
        return Some(match eval_static_render_parts(
            m.value.r#async,
            m.value.generator,
            &m.value.params,
            m.value.body.as_deref(),
            source,
            symbols,
        ) {
            Ok(html) => StaticSsrComponentInfo::StaticHtml(html),
            Err(err) => StaticSsrComponentInfo::Dynamic(err.to_string()),
        });
    }

    if let Some(a) = render_arrow {
        return Some(match eval_static_render_arrow(a, source, symbols, scope) {
            Ok(html) => StaticSsrComponentInfo::StaticHtml(html),
            Err(err) => StaticSsrComponentInfo::Dynamic(err.to_string()),
        });
    }

    None
}

fn eval_static_render_parts<'a>(
    is_async: bool,
    is_generator: bool,
    params: &oxc_ast::ast::FormalParameters<'a>,
    body: Option<&FunctionBody<'a>>,
    source: &str,
    symbols: &VueSymbols,
) -> Result<String, VueFallbackError> {
    if is_async || is_generator {
        return Err(VueFallbackError::DynamicSsrComponent {
            reason: "async/generator render function".to_string(),
        });
    }
    let Some(body) = body else {
        return Err(VueFallbackError::DynamicSsrComponent {
            reason: "empty render body".to_string(),
        });
    };
    let mut scope = ScopeStack::new();
    for p in &params.items {
        push_binding_names(&p.pattern, &mut scope);
    }
    eval_static_return_stmts(&body.statements, source, symbols, &scope)
}

fn eval_static_render_arrow<'a>(
    a: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    source: &str,
    symbols: &VueSymbols,
    _outer_scope: &ScopeStack<'a>,
) -> Result<String, VueFallbackError> {
    if a.r#async {
        return Err(VueFallbackError::DynamicSsrComponent {
            reason: "async arrow render function".to_string(),
        });
    }
    let mut scope = ScopeStack::new();
    for p in &a.params.items {
        push_binding_names(&p.pattern, &mut scope);
    }
    match &a.body {
        ArrowFunctionBody::FunctionBody(fb) => {
            eval_static_return_stmts(&fb.statements, source, symbols, &scope)
        }
        other => {
            let Some(expr) = other.as_expression() else {
                return Err(VueFallbackError::DynamicSsrComponent {
                    reason: "unsupported arrow render body".to_string(),
                });
            };
            eval_root_vnode_to_ssr_html(expr, source, symbols, &scope)
        }
    }
}

fn eval_static_return_stmts<'a>(
    stmts: &[Statement<'a>],
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<String, VueFallbackError> {
    if stmts.len() != 1 {
        return Err(VueFallbackError::DynamicSsrComponent {
            reason: "multi-statement render body".to_string(),
        });
    }
    let Statement::ReturnStatement(ret) = &stmts[0] else {
        return Err(VueFallbackError::DynamicSsrComponent {
            reason: "non-return render statement".to_string(),
        });
    };
    let Some(arg) = &ret.argument else {
        return Err(VueFallbackError::DynamicSsrComponent {
            reason: "empty return".to_string(),
        });
    };
    eval_root_vnode_to_ssr_html(arg, source, symbols, scope)
}

fn eval_root_vnode_to_ssr_html<'a>(
    expr: &Expression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<String, VueFallbackError> {
    let mut target = unwrap_parens(expr);
    // Unwrap `(openBlock(), createElementBlock(...))` ONLY for SSR static rendering
    // (on the server, `openBlock()`/`createElementBlock` renders identical HTML to `createElementVNode`!).
    if let Expression::SequenceExpression(seq) = target
        && seq.expressions.len() == 2
        && let Expression::CallExpression(c0) = unwrap_parens(&seq.expressions[0])
        && matches!(
            resolve_callee(&c0.callee, symbols, scope),
            ResolvedCallee::Matched(VueSymbolKind::OpenBlock)
        )
    {
        target = unwrap_parens(&seq.expressions[1]);
    }

    // If `target` is `createElementBlock(...)` with static tag/props/children, evaluate it directly
    if let Expression::CallExpression(call) = target
        && matches!(
            resolve_callee(&call.callee, symbols, scope),
            ResolvedCallee::Matched(VueSymbolKind::CreateElementBlock | VueSymbolKind::CreateBlock)
        )
    {
        let vnode = eval_block_as_static_vnode(call, source, symbols, scope)?;
        return Ok(vnode.render_html(HtmlRenderMode::Ssr));
    }

    let vnode = eval_static_vnode(target, source, symbols, scope)?;
    Ok(vnode.render_html(HtmlRenderMode::Ssr))
}

fn eval_block_as_static_vnode<'a>(
    call: &CallExpression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Result<StaticVNodeIr, VueFallbackError> {
    let Some(type_arg) = call.arguments.first().and_then(Argument::as_expression) else {
        return Err(VueFallbackError::UnsupportedVNode {
            reason: "missing block tag".to_string(),
        });
    };
    if let ResolvedCallee::Matched(tk) = resolve_ident_symbol(type_arg, symbols, scope)
        && let Some(bname) = tk.builtin_name()
    {
        return Err(VueFallbackError::BuiltinComponent {
            name: bname.to_string(),
        });
    }
    let Some(tag) = get_static_string(type_arg) else {
        return Err(VueFallbackError::UnsupportedVNode {
            reason: "dynamic block tag".to_string(),
        });
    };
    if let Some(flag_arg) = call.arguments.get(3).and_then(Argument::as_expression) {
        match eval_static_scalar(flag_arg, scope) {
            Some(StaticScalar::Null | StaticScalar::Undefined) => {}
            Some(StaticScalar::Number(n)) if n == 0.0 || n == -1.0 => {}
            Some(StaticScalar::Number(n)) => {
                return Err(VueFallbackError::DynamicPatchFlag { flag: n as i64 });
            }
            _ => return Err(VueFallbackError::DynamicPatchFlag { flag: 1 }),
        }
    }
    let props = match call.arguments.get(1).and_then(Argument::as_expression) {
        None => Vec::new(),
        Some(e) => match unwrap_parens(e) {
            Expression::NullLiteral(_) => Vec::new(),
            u if matches!(eval_static_scalar(u, scope), Some(StaticScalar::Undefined)) => {
                Vec::new()
            }
            Expression::ObjectExpression(obj) => {
                eval_static_vnode_props(obj, source, symbols, scope)?
            }
            _ => return Err(VueFallbackError::DynamicPropsSpread),
        },
    };
    let mut children = Vec::new();
    if let Some(ce) = call.arguments.get(2).and_then(Argument::as_expression) {
        match unwrap_parens(ce) {
            Expression::NullLiteral(_) => {}
            u if matches!(eval_static_scalar(u, scope), Some(StaticScalar::Undefined)) => {}
            Expression::ObjectExpression(_) => return Err(VueFallbackError::Slots),
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    let Some(ie) = el.as_expression() else {
                        return Err(VueFallbackError::UnsupportedVNode {
                            reason: "spread child in block".to_string(),
                        });
                    };
                    children.push(eval_static_vnode(ie, source, symbols, scope)?);
                }
            }
            other => children.push(eval_static_vnode(other, source, symbols, scope)?),
        }
    }
    Ok(StaticVNodeIr::Element {
        tag,
        props,
        children,
    })
}

fn eval_static_ssr_render_parts<'a>(
    is_async: bool,
    is_generator: bool,
    params: &oxc_ast::ast::FormalParameters<'a>,
    body: Option<&FunctionBody<'a>>,
    source: &str,
    symbols: &VueSymbols,
) -> Result<String, VueFallbackError> {
    let dyn_err = |reason: &str| VueFallbackError::DynamicSsrComponent {
        reason: reason.to_string(),
    };
    if is_async || is_generator {
        return Err(dyn_err("async/generator ssrRender"));
    }
    let Some(body) = body else {
        return Err(dyn_err("empty ssrRender body"));
    };
    // 2nd param is `_push`
    let Some(push_param) = params.items.get(1) else {
        return Err(dyn_err("missing _push parameter"));
    };
    let BindingPattern::BindingIdentifier(push_id) = &push_param.pattern else {
        return Err(dyn_err("destructured _push parameter"));
    };
    let push_name = push_id.name.as_str();

    let mut scope = ScopeStack::new();
    for p in &params.items {
        push_binding_names(&p.pattern, &mut scope);
    }

    let mut html = String::new();
    for stmt in &body.statements {
        let Statement::ExpressionStatement(es) = stmt else {
            return Err(dyn_err("non-push statement in ssrRender"));
        };
        let Expression::CallExpression(call) = unwrap_parens(&es.expression) else {
            return Err(dyn_err("non-call statement in ssrRender"));
        };
        let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
            return Err(dyn_err("non-push call in ssrRender"));
        };
        if callee.name.as_str() != push_name || call.arguments.len() != 1 {
            return Err(VueFallbackError::DynamicSsrComponent {
                reason: format!("call to `{}` in ssrRender", callee.name.as_str()),
            });
        }
        let Some(arg) = call.arguments[0].as_expression() else {
            return Err(dyn_err("spread in _push"));
        };
        let Some(static_chunk) = eval_fully_static_ssr_string(arg, source, symbols, &scope) else {
            return Err(dyn_err("dynamic expression in _push"));
        };
        html.push_str(&static_chunk);
    }
    Ok(html)
}

fn eval_fully_static_ssr_string<'a>(
    expr: &Expression<'a>,
    source: &str,
    symbols: &VueSymbols,
    scope: &ScopeStack<'a>,
) -> Option<String> {
    let expr = unwrap_parens(expr);
    if let Some(s) = get_static_string(expr) {
        return Some(s);
    }
    if let Expression::TemplateLiteral(t) = expr {
        let mut out = String::new();
        for (i, q) in t.quasis.iter().enumerate() {
            out.push_str(q.value.cooked.as_ref()?.as_str()?);
            if let Some(sub) = t.expressions.get(i) {
                out.push_str(&eval_fully_static_ssr_string(sub, source, symbols, scope)?);
            }
        }
        return Some(out);
    }
    if let Expression::BinaryExpression(bin) = expr
        && bin.operator == oxc_syntax::operator::BinaryOperator::Addition
    {
        let l = eval_fully_static_ssr_string(&bin.left, source, symbols, scope)?;
        let r = eval_fully_static_ssr_string(&bin.right, source, symbols, scope)?;
        return Some(format!("{l}{r}"));
    }
    if let Expression::CallExpression(call) = expr {
        let ResolvedCallee::Matched(kind) = resolve_callee(&call.callee, symbols, scope) else {
            return None;
        };
        match kind {
            VueSymbolKind::SsrRenderAttrs => {
                let ir = eval_ssr_attrs_call(call, source, symbols, scope).ok()?;
                let mut out = String::new();
                for p in ir.parts {
                    match p {
                        SsrAttrPart::StaticHtml(s) => out.push_str(&s),
                        _ => return None,
                    }
                }
                return Some(out);
            }
            VueSymbolKind::SsrInterpolate => {
                let arg = call.arguments.first()?.as_expression()?;
                let sc = eval_static_scalar(arg, scope)?;
                return Some(escape_html(&sc.to_display_string()));
            }
            VueSymbolKind::SsrRenderClass => {
                let arg = call.arguments.first()?.as_expression()?;
                let NormalizedClassIr::Static(s) =
                    eval_normalize_class_expr(arg, source, symbols, scope).ok()?
                else {
                    return None;
                };
                return Some(escape_html(&s));
            }
            VueSymbolKind::SsrRenderStyle => {
                let arg = call.arguments.first()?.as_expression()?;
                let css = eval_static_style_css(arg, source, symbols, scope)?;
                return Some(escape_html(&css));
            }
            VueSymbolKind::SsrRenderAttr => {
                let key = get_static_string(call.arguments.first()?.as_expression()?)?;
                let sc = eval_static_scalar(call.arguments.get(1)?.as_expression()?, scope)?;
                return Some(render_static_prop_html(
                    &key,
                    &StaticPropVal::Scalar(sc),
                    None,
                    HtmlRenderMode::Ssr,
                ));
            }
            VueSymbolKind::NormalizeClass => {
                let arg = call.arguments.first()?.as_expression()?;
                let NormalizedClassIr::Static(s) =
                    eval_normalize_class_expr(arg, source, symbols, scope).ok()?
                else {
                    return None;
                };
                return Some(s);
            }
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Main AST Analyzer Visitor
// ---------------------------------------------------------------------------

struct VueProgramAnalyzer<'a, 'b> {
    source: &'a str,
    symbols: &'b VueSymbols,
    refs: &'b VueRuntimeRefs,
    prefix: &'b str,
    static_components: &'b FxHashMap<String, StaticSsrComponentInfo>,
    scope: ScopeStack<'a>,
    fn_depth: usize,
    ssr_push_param_stack: Vec<Option<&'a str>>,
    next_hoist_id: usize,
    replacements: Vec<PlannedReplacement>,
    hoisted_decls: Vec<HoistedStaticVNodeDecl>,
    used_runtime: BTreeSet<VueRuntimeFeature>,
    diagnostics: Vec<Diagnostic>,
    reported_fallback_spans: FxHashSet<(usize, usize)>,
    needs_esm_static_vnode_import: Option<(String, String)>,
    /// Counts uncompiled / fallback references per package category to gate erasure soundly.
    uncompiled_ssr_refs: usize,
    uncompiled_shared_refs: usize,
    uncompiled_core_refs: usize,
    /// Spans already covered by an accepted outer replacement (skip descending into them!).
    covered_spans: Vec<ByteSpan>,
}

impl<'a, 'b> VueProgramAnalyzer<'a, 'b> {
    fn is_covered(&self, start: usize, end: usize) -> bool {
        self.covered_spans
            .iter()
            .any(|sp| start >= sp.start && end <= sp.end)
    }

    fn record_fallback(&mut self, err: &VueFallbackError, span: ByteSpan) {
        if self.reported_fallback_spans.insert(span.as_tuple()) {
            self.diagnostics.push(Diagnostic::fallback(
                "vue",
                err.code(),
                err.to_string(),
                Some(span.as_tuple()),
            ));
        }
    }

    fn static_vnode_callee(&mut self) -> Option<String> {
        if let Some(existing) = &self.symbols.create_static_vnode_expr {
            return Some(existing.clone());
        }
        if let Some(spec) = &self.symbols.esm_static_vnode_specifier {
            let alias = format!("{}_csv", self.prefix);
            self.needs_esm_static_vnode_import = Some((spec.clone(), alias.clone()));
            return Some(alias);
        }
        None
    }

    /// Lower an SSR string expression into compacted `SsrPushChunk`s if guaranteed to evaluate
    /// to a JS string. Returns `(chunks, simplified_any_ssr_call)`.
    fn lower_ssr_string_expr(
        &mut self,
        expr: &Expression<'a>,
    ) -> Option<(Vec<SsrPushChunk>, bool)> {
        let expr_u = unwrap_parens(expr);
        if let Some(s) = get_static_string(expr_u) {
            return Some((vec![SsrPushChunk::Static(s)], false));
        }

        if let Expression::TemplateLiteral(t) = expr_u {
            let mut chunks: Vec<SsrPushChunk> = Vec::new();
            let mut simplified = false;
            for (i, q) in t.quasis.iter().enumerate() {
                let cooked = q.value.cooked.as_ref()?.as_str()?;
                if !cooked.is_empty() {
                    chunks.push(SsrPushChunk::Static(cooked.to_string()));
                }
                if let Some(sub) = t.expressions.get(i) {
                    if let Some((sub_chunks, sub_simp)) = self.lower_ssr_string_expr(sub) {
                        chunks.extend(sub_chunks);
                        simplified |= sub_simp;
                    } else {
                        // Still valid inside template literal; report fallback & track any surviving Vue refs
                        if let Expression::CallExpression(call) = unwrap_parens(sub) {
                            self.note_uncompiled_ssr_call(call);
                        }
                        self.account_raw_expr_vue_refs(sub);
                        chunks.push(SsrPushChunk::DynamicExpr(expr_src(sub, self.source).to_string()));
                    }
                }
            }
            return Some((compact_push_chunks(chunks), simplified));
        }

        if let Expression::BinaryExpression(bin) = expr_u
            && bin.operator == oxc_syntax::operator::BinaryOperator::Addition
            && let Some((l_chunks, l_simp)) = self.lower_ssr_string_expr(&bin.left)
            && let Some((r_chunks, r_simp)) = self.lower_ssr_string_expr(&bin.right)
        {
            let mut combined = l_chunks;
            combined.extend(r_chunks);
            return Some((compact_push_chunks(combined), l_simp || r_simp));
        }

        if let Expression::ConditionalExpression(cond) = expr_u
            && let Some((t_chunks, t_simp)) = self.lower_ssr_string_expr(&cond.consequent)
            && let Some((e_chunks, e_simp)) = self.lower_ssr_string_expr(&cond.alternate)
        {
            self.account_raw_expr_vue_refs(&cond.test);
            let t_expr = emit_ssr_chunks_expr(&t_chunks);
            let e_expr = emit_ssr_chunks_expr(&e_chunks);
            return Some((
                vec![SsrPushChunk::DynamicExpr(format!(
                    "({} ? {t_expr} : {e_expr})",
                    expr_src(&cond.test, self.source)
                ))],
                t_simp || e_simp,
            ));
        }

        if let Expression::CallExpression(call) = expr_u {
            let sp = ByteSpan::new(call.span.start as usize, call.span.end as usize);
            match resolve_callee(&call.callee, self.symbols, &self.scope) {
                ResolvedCallee::Shadowed(name, kind) => {
                    self.record_fallback(
                        &VueFallbackError::ShadowedBinding {
                            name: name.to_string(),
                        },
                        sp,
                    );
                    if kind.is_server_renderer() {
                        self.uncompiled_ssr_refs += 1;
                    }
                    return None;
                }
                ResolvedCallee::Matched(VueSymbolKind::SsrRenderAttrs) => {
                    match eval_ssr_attrs_call(call, self.source, self.symbols, &self.scope) {
                        Ok(ir) => {
                            let chunks =
                                emit_ssr_attrs_chunks(&ir, self.refs, &mut self.used_runtime);
                            return Some((chunks, true));
                        }
                        Err(err) => {
                            self.record_fallback(&err, sp);
                            self.uncompiled_ssr_refs += 1;
                            return None;
                        }
                    }
                }
                ResolvedCallee::Matched(VueSymbolKind::SsrInterpolate) => {
                    if let Some(arg) = call.arguments.first().and_then(Argument::as_expression) {
                        if let Some(sc) = eval_static_scalar(arg, &self.scope) {
                            let escaped = escape_html(&sc.to_display_string());
                            return Some((vec![SsrPushChunk::Static(escaped)], true));
                        }
                        self.used_runtime.insert(VueRuntimeFeature::EscapeHtml);
                        self.used_runtime.insert(VueRuntimeFeature::SsrInterpolate);
                        return Some((
                            vec![SsrPushChunk::DynamicExpr(format!(
                                "{}({})",
                                self.refs.ssr_interpolate,
                                expr_src(arg, self.source)
                            ))],
                            true,
                        ));
                    }
                    self.uncompiled_ssr_refs += 1;
                    return None;
                }
                ResolvedCallee::Matched(VueSymbolKind::SsrRenderClass) => {
                    if let Some(arg) = call.arguments.first().and_then(Argument::as_expression) {
                        match eval_normalize_class_expr(arg, self.source, self.symbols, &self.scope)
                        {
                            Ok(NormalizedClassIr::Static(s)) => {
                                return Some((vec![SsrPushChunk::Static(escape_html(&s))], true));
                            }
                            Ok(semi) => {
                                return Some((
                                    vec![SsrPushChunk::DynamicExpr(emit_escaped_normalized_class(
                                        &semi,
                                    ))],
                                    true,
                                ));
                            }
                            Err(err) => {
                                self.record_fallback(&err, sp);
                                self.uncompiled_ssr_refs += 1;
                                return None;
                            }
                        }
                    }
                    self.uncompiled_ssr_refs += 1;
                    return None;
                }
                ResolvedCallee::Matched(VueSymbolKind::SsrRenderStyle) => {
                    if let Some(arg) = call.arguments.first().and_then(Argument::as_expression) {
                        if let Some(css) =
                            eval_static_style_css(arg, self.source, self.symbols, &self.scope)
                        {
                            return Some((vec![SsrPushChunk::Static(escape_html(&css))], true));
                        }
                        self.used_runtime.insert(VueRuntimeFeature::EscapeHtml);
                        self.used_runtime.insert(VueRuntimeFeature::SsrStyle);
                        return Some((
                            vec![SsrPushChunk::DynamicExpr(format!(
                                "{}({})",
                                self.refs.ssr_style,
                                expr_src(arg, self.source)
                            ))],
                            true,
                        ));
                    }
                    self.uncompiled_ssr_refs += 1;
                    return None;
                }
                ResolvedCallee::Matched(VueSymbolKind::SsrRenderAttr) => {
                    if call.arguments.len() == 2
                        && let Some(k_expr) = call.arguments[0].as_expression()
                        && let Some(v_expr) = call.arguments[1].as_expression()
                        && let Some(key) = get_static_string(k_expr)
                    {
                        if !is_ssr_safe_attr_name(&key) {
                            return Some((vec![], true));
                        }
                        if let Some(sc) = eval_static_scalar(v_expr, &self.scope) {
                            let html = render_static_prop_html(
                                &key,
                                &StaticPropVal::Scalar(sc),
                                None,
                                HtmlRenderMode::Ssr,
                            );
                            return Some((vec![SsrPushChunk::Static(html)], true));
                        }
                        self.used_runtime.insert(VueRuntimeFeature::EscapeHtml);
                        self.used_runtime.insert(VueRuntimeFeature::SsrAttr);
                        return Some((
                            vec![SsrPushChunk::DynamicExpr(format!(
                                "{}({}, {})",
                                self.refs.ssr_attr,
                                js_string_literal(&key),
                                expr_src(v_expr, self.source)
                            ))],
                            true,
                        ));
                    }
                    self.uncompiled_ssr_refs += 1;
                    return None;
                }
                ResolvedCallee::Matched(VueSymbolKind::NormalizeClass) => {
                    if let Some(arg) = call.arguments.first().and_then(Argument::as_expression)
                        && let Ok(ir) =
                            eval_normalize_class_expr(arg, self.source, self.symbols, &self.scope)
                    {
                        return Some((
                            match ir {
                                NormalizedClassIr::Static(s) => vec![SsrPushChunk::Static(s)],
                                semi => {
                                    vec![SsrPushChunk::DynamicExpr(emit_normalized_class(&semi))]
                                }
                            },
                            true,
                        ));
                    }
                    return None;
                }
                _ => return None,
            }
        }

        None
    }

    fn account_raw_expr_vue_refs(&mut self, expr: &Expression<'a>) {
        struct RawExprRefScanner<'a, 'b> {
            symbols: &'b VueSymbols,
            scope: &'b ScopeStack<'a>,
            ssr_hits: usize,
            shared_hits: usize,
            core_hits: usize,
        }
        impl<'a> Visit<'a> for RawExprRefScanner<'a, '_> {
            fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
                let name = id.name.as_str();
                if self.scope.is_shadowed(name) {
                    return;
                }
                if self.symbols.ssr_binding_names.contains(name) {
                    self.ssr_hits += 1;
                }
                if self.symbols.shared_binding_names.contains(name) {
                    self.shared_hits += 1;
                }
                if self.symbols.core_binding_names.contains(name) {
                    self.core_hits += 1;
                }
            }
        }
        let mut scanner = RawExprRefScanner {
            symbols: self.symbols,
            scope: &self.scope,
            ssr_hits: 0,
            shared_hits: 0,
            core_hits: 0,
        };
        scanner.visit_expression(expr);
        self.uncompiled_ssr_refs += scanner.ssr_hits;
        self.uncompiled_shared_refs += scanner.shared_hits;
        self.uncompiled_core_refs += scanner.core_hits;
    }

    fn note_uncompiled_ssr_call(&mut self, call: &CallExpression<'a>) {
        let sp = ByteSpan::new(call.span.start as usize, call.span.end as usize);
        match resolve_callee(&call.callee, self.symbols, &self.scope) {
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderAttrs) => {
                self.record_fallback(&VueFallbackError::DynamicSsrAttrs, sp);
                self.uncompiled_ssr_refs += 1;
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderSlot) => {
                self.record_fallback(&VueFallbackError::Slots, sp);
                self.uncompiled_ssr_refs += 1;
            }
            ResolvedCallee::Matched(k) if k.is_server_renderer() => {
                self.uncompiled_ssr_refs += 1;
            }
            _ => {}
        }
    }

    /// Fold consecutive `_push(stringExpr);` statements in a block inside an SSR render function.
    fn fold_push_runs_in_stmts(&mut self, stmts: &[Statement<'a>]) {
        let Some(Some(push_name)) = self.ssr_push_param_stack.last().copied() else {
            return;
        };

        let mut i = 0usize;
        while i < stmts.len() {
            let run_start = i;
            let mut run_chunks: Vec<SsrPushChunk> = Vec::new();
            let mut run_simplified = false;

            while i < stmts.len() {
                let Statement::ExpressionStatement(es) = &stmts[i] else {
                    break;
                };
                let sp = es.span;
                if self.is_covered(sp.start as usize, sp.end as usize) {
                    break;
                }
                let Expression::CallExpression(call) = unwrap_parens(&es.expression) else {
                    break;
                };
                let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
                    break;
                };
                if callee.name.as_str() != push_name || call.arguments.len() != 1 {
                    break;
                }
                let Some(arg) = call.arguments[0].as_expression() else {
                    break;
                };
                let Some((chunks, simp)) = self.lower_ssr_string_expr(arg) else {
                    break;
                };
                run_chunks.extend(chunks);
                run_simplified |= simp;
                i += 1;
            }

            let run_len = i - run_start;
            if run_len >= 2 || (run_len == 1 && run_simplified) {
                let compacted = compact_push_chunks(run_chunks);
                let span = ByteSpan::new(
                    stmts[run_start].span().start as usize,
                    stmts[i - 1].span().end as usize,
                );
                let arg_expr = emit_ssr_chunks_expr(&compacted);
                let replacement = format!("{push_name}({arg_expr});");
                self.covered_spans.push(span);
                self.replacements.push(PlannedReplacement {
                    span,
                    replacement,
                    diag_code: if run_len >= 2 {
                        "vue.ssr_push.folded"
                    } else {
                        "vue.ssr_expr.compiled"
                    },
                    diag_message: if run_len >= 2 {
                        format!("Folded {run_len} adjacent SSR `{push_name}(...)` buffer writes")
                    } else {
                        format!("Compiled SSR helper inside `{push_name}(...)`")
                    },
                    eliminated_ssr: run_simplified,
                });
            }

            if run_len == 0 {
                i += 1;
            }
        }
    }

    /// Analyze a parent VNode's `children` array for hoistable static VNodes & contiguous
    /// `createStaticVNode` fusion runs.
    fn try_hoist_static_children_array(
        &mut self,
        parent_call: &CallExpression<'a>,
        parent_kind: VueSymbolKind,
    ) {
        if self.fn_depth == 0 {
            return;
        }
        // Parent must be an HTML element (never Fragment, Teleport, Suspense, KeepAlive, or component!)
        let Some(tag_arg) = parent_call.arguments.first().and_then(Argument::as_expression) else {
            return;
        };
        if let ResolvedCallee::Matched(tk) = resolve_ident_symbol(tag_arg, self.symbols, &self.scope)
            && let Some(bname) = tk.builtin_name()
        {
            self.record_fallback(
                &VueFallbackError::BuiltinComponent {
                    name: bname.to_string(),
                },
                ByteSpan::new(parent_call.span.start as usize, parent_call.span.end as usize),
            );
            return;
        }
        let Some(_parent_tag) = get_static_string(tag_arg) else {
            return;
        };

        // Do NOT fuse sibling runs inside keyed/unkeyed dynamic fragments (flags 128 | 256)
        let allow_sibling_fusion = !matches!(
            parent_call
                .arguments
                .get(3)
                .and_then(Argument::as_expression)
                .and_then(|e| eval_static_int(e, &self.scope)),
            Some(flag) if (flag & 128) != 0 || (flag & 256) != 0
        );

        // Determine children arg index (handle `h("div", [...])` 2-arg shorthand)
        let children_idx = if parent_kind == VueSymbolKind::H
            && parent_call.arguments.len() == 2
            && parent_call.arguments[1]
                .as_expression()
                .is_some_and(|e| matches!(unwrap_parens(e), Expression::ArrayExpression(_)))
        {
            1
        } else {
            2
        };

        let Some(children_arg) = parent_call
            .arguments
            .get(children_idx)
            .and_then(Argument::as_expression)
        else {
            return;
        };

        if let Expression::ObjectExpression(_) = unwrap_parens(children_arg) {
            self.record_fallback(
                &VueFallbackError::Slots,
                ByteSpan::new(
                    children_arg.span().start as usize,
                    children_arg.span().end as usize,
                ),
            );
            return;
        }

        let Expression::ArrayExpression(arr) = unwrap_parens(children_arg) else {
            return;
        };
        if arr
            .elements
            .iter()
            .any(|el| matches!(el, ArrayExpressionElement::SpreadElement(_)))
        {
            return;
        }

        // Evaluate each array element as static VNode or dynamic
        let mut evaluated: Vec<Option<(ByteSpan, StaticVNodeIr, bool)>> =
            Vec::with_capacity(arr.elements.len());
        for el in &arr.elements {
            let Some(e) = el.as_expression() else {
                evaluated.push(None);
                continue;
            };
            let sp = ByteSpan::new(e.span().start as usize, e.span().end as usize);
            if self.is_covered(sp.start, sp.end) {
                evaluated.push(None);
                continue;
            }
            let is_vnode_call = matches!(
                unwrap_parens(e),
                Expression::CallExpression(c)
                    if matches!(
                        resolve_callee(&c.callee, self.symbols, &self.scope),
                        ResolvedCallee::Matched(
                            VueSymbolKind::CreateElementVNode
                                | VueSymbolKind::CreateTextVNode
                                | VueSymbolKind::CreateCommentVNode
                        )
                    )
            );
            if !is_vnode_call {
                // Report explicit soundness fallbacks on dynamic directives/slots/builtins/v-model
                if let Expression::CallExpression(c) = unwrap_parens(e) {
                    self.check_vnode_fallback_diagnostics(c);
                }
                evaluated.push(None);
                continue;
            }
            match eval_static_vnode(e, self.source, self.symbols, &self.scope) {
                Ok(ir) => {
                    let is_elem = matches!(ir, StaticVNodeIr::Element { .. });
                    evaluated.push(Some((sp, ir, is_elem)));
                }
                Err(err) => {
                    // Emit fallback diagnostic for explicit soundness bail-out reasons
                    if matches!(
                        err,
                        VueFallbackError::DynamicDirective
                            | VueFallbackError::Slots
                            | VueFallbackError::VModel
                            | VueFallbackError::BuiltinComponent { .. }
                            | VueFallbackError::ShadowedBinding { .. }
                            | VueFallbackError::DynamicPropsSpread
                    ) {
                        self.record_fallback(&err, sp);
                    }
                    evaluated.push(None);
                }
            }
        }

        // Partition into maximal contiguous static runs
        let mut idx = 0usize;
        while idx < evaluated.len() {
            if evaluated[idx].is_none() {
                idx += 1;
                continue;
            }
            let run_start = idx;
            while idx < evaluated.len() && evaluated[idx].is_some() {
                idx += 1;
            }
            let run_end = idx;
            let run_len = run_end - run_start;
            let total_elements: usize = evaluated[run_start..run_end]
                .iter()
                .filter_map(Option::as_ref)
                .map(|(_, ir, _)| ir.element_count())
                .sum();
            let all_fusable = evaluated[run_start..run_end]
                .iter()
                .filter_map(Option::as_ref)
                .all(|(_, ir, _)| ir.can_fuse_to_static_vnode(true));

            // Attempt `createStaticVNode(staticHtml, rootCount)` fusion when multi-node HTML-safe subtree
            let wants_fusion = total_elements >= 2 || (allow_sibling_fusion && run_len >= 2 && total_elements >= 1);
            if wants_fusion
                && all_fusable
                && (run_len == 1 || allow_sibling_fusion)
                && let Some(csv_callee) = self.static_vnode_callee()
            {
                let mut html = String::new();
                for item in evaluated[run_start..run_end].iter().flatten() {
                    html.push_str(&item.1.render_html(HtmlRenderMode::ClientStaticVNode));
                }
                let first_sp = evaluated[run_start].as_ref().map(|x| x.0).unwrap();
                let last_sp = evaluated[run_end - 1].as_ref().map(|x| x.0).unwrap();
                let span = ByteSpan::new(first_sp.start, last_sp.end);
                let var_name = format!("{}_h{}", self.prefix, self.next_hoist_id);
                self.next_hoist_id += 1;
                let init_expr = format!(
                    "/*#__PURE__*/ {csv_callee}({}, {run_len})",
                    js_string_literal(&html)
                );
                self.hoisted_decls.push(HoistedStaticVNodeDecl {
                    var_name: var_name.clone(),
                    init_expr,
                    uses_create_static_vnode: true,
                });
                self.covered_spans.push(span);
                self.replacements.push(PlannedReplacement {
                    span,
                    replacement: var_name,
                    diag_code: "vue.static_vnode.fused",
                    diag_message: format!(
                        "Hoisted & fused {total_elements} static element(s) ({run_len} root(s)) into createStaticVNode"
                    ),
                    eliminated_ssr: false,
                });
                continue;
            }

            // Otherwise hoist each individual static element VNode as a module-scope constant
            for item in evaluated[run_start..run_end].iter().flatten() {
                if !item.2 {
                    continue;
                }
                let sp = item.0;
                let raw_src = &self.source[sp.start..sp.end];
                let var_name = format!("{}_h{}", self.prefix, self.next_hoist_id);
                self.next_hoist_id += 1;
                self.hoisted_decls.push(HoistedStaticVNodeDecl {
                    var_name: var_name.clone(),
                    init_expr: format!("/*#__PURE__*/ {raw_src}"),
                    uses_create_static_vnode: false,
                });
                self.covered_spans.push(sp);
                self.replacements.push(PlannedReplacement {
                    span: sp,
                    replacement: var_name,
                    diag_code: "vue.vnode.hoisted",
                    diag_message: "Hoisted pure static VNode to module scope".to_string(),
                    eliminated_ssr: false,
                });
            }
        }
    }

    fn check_vnode_fallback_diagnostics(&mut self, call: &CallExpression<'a>) {
        let sp = ByteSpan::new(call.span.start as usize, call.span.end as usize);
        match resolve_callee(&call.callee, self.symbols, &self.scope) {
            ResolvedCallee::Matched(
                VueSymbolKind::WithDirectives | VueSymbolKind::ResolveDirective,
            ) => {
                self.record_fallback(&VueFallbackError::DynamicDirective, sp);
            }
            ResolvedCallee::Matched(
                VueSymbolKind::RenderSlot | VueSymbolKind::CreateSlots | VueSymbolKind::SsrRenderSlot,
            ) => {
                self.record_fallback(&VueFallbackError::Slots, sp);
            }
            ResolvedCallee::Shadowed(name, _) => {
                self.record_fallback(
                    &VueFallbackError::ShadowedBinding {
                        name: name.to_string(),
                    },
                    sp,
                );
            }
            ResolvedCallee::Matched(
                VueSymbolKind::CreateVNode
                | VueSymbolKind::CreateElementVNode
                | VueSymbolKind::CreateBlock
                | VueSymbolKind::CreateElementBlock
                | VueSymbolKind::H,
            ) => {
                if let Some(t) = call.arguments.first().and_then(Argument::as_expression)
                    && let ResolvedCallee::Matched(tk) =
                        resolve_ident_symbol(t, self.symbols, &self.scope)
                    && let Some(bname) = tk.builtin_name()
                {
                    self.record_fallback(
                        &VueFallbackError::BuiltinComponent {
                            name: bname.to_string(),
                        },
                        sp,
                    );
                }
            }
            _ => {}
        }
    }

    fn try_compile_render_to_string(&mut self, call: &CallExpression<'a>) -> bool {
        let sp = ByteSpan::new(call.span.start as usize, call.span.end as usize);
        // Only compile when 2nd arg (`context`) is absent or empty `{}` (avoid skipping context mutations)
        if let Some(ctx_arg) = call.arguments.get(1) {
            let is_empty_obj = ctx_arg.as_expression().is_some_and(|e| {
                matches!(unwrap_parens(e), Expression::ObjectExpression(o) if o.properties.is_empty())
                    || matches!(
                        eval_static_scalar(e, &self.scope),
                        Some(StaticScalar::Undefined)
                    )
            });
            if !is_empty_obj {
                self.record_fallback(
                    &VueFallbackError::DynamicSsrComponent {
                        reason: "non-empty SSR context argument".to_string(),
                    },
                    sp,
                );
                self.uncompiled_ssr_refs += 1;
                return false;
            }
        }
        let Some(arg0) = call.arguments.first().and_then(Argument::as_expression) else {
            self.uncompiled_ssr_refs += 1;
            return false;
        };
        let arg0_u = unwrap_parens(arg0);

        // Case 1: renderToString(createSSRApp(Comp)) or renderToString(createVNode(Comp)) / h(Comp)
        if let Expression::CallExpression(inner) = arg0_u {
            match resolve_callee(&inner.callee, self.symbols, &self.scope) {
                ResolvedCallee::Matched(
                    VueSymbolKind::CreateSsrApp | VueSymbolKind::CreateVNode | VueSymbolKind::H,
                ) if inner.arguments.len() == 1 => {
                    if let Some(comp_arg) = inner.arguments[0].as_expression() {
                        let comp_u = unwrap_parens(comp_arg);
                        // Check inline component object OR top-level component binding
                        let info = match comp_u {
                            Expression::Identifier(id) if !self.scope.is_shadowed(id.name.as_str()) => {
                                self.static_components.get(id.name.as_str()).cloned()
                            }
                            Expression::ObjectExpression(_) | Expression::CallExpression(_) => {
                                analyze_component_expr(comp_u, self.source, self.symbols, &self.scope)
                            }
                            _ => None,
                        };
                        match info {
                            Some(StaticSsrComponentInfo::StaticHtml(html)) => {
                                let replacement =
                                    format!("Promise.resolve({})", js_string_literal(&html));
                                self.covered_spans.push(sp);
                                self.replacements.push(PlannedReplacement {
                                    span: sp,
                                    replacement,
                                    diag_code: "vue.ssr_component.compiled",
                                    diag_message:
                                        "Compiled pure static SSR component to direct Promise.resolve HTML emitter"
                                            .to_string(),
                                    eliminated_ssr: true,
                                });
                                return true;
                            }
                            Some(StaticSsrComponentInfo::Dynamic(reason)) => {
                                self.record_fallback(
                                    &VueFallbackError::DynamicSsrComponent { reason },
                                    sp,
                                );
                                self.uncompiled_ssr_refs += 1;
                                return false;
                            }
                            None => {}
                        }
                    }
                }
                _ => {}
            }
        }

        // Case 2: renderToString(createElementVNode("div", ...)) / direct static VNode
        match eval_root_vnode_to_ssr_html(arg0_u, self.source, self.symbols, &self.scope) {
            Ok(html) => {
                let replacement = format!("Promise.resolve({})", js_string_literal(&html));
                self.covered_spans.push(sp);
                self.replacements.push(PlannedReplacement {
                    span: sp,
                    replacement,
                    diag_code: "vue.ssr_vnode.compiled",
                    diag_message:
                        "Compiled static VNode renderToString call to Promise.resolve HTML"
                            .to_string(),
                    eliminated_ssr: true,
                });
                true
            }
            Err(err) => {
                self.record_fallback(&err, sp);
                self.uncompiled_ssr_refs += 1;
                false
            }
        }
    }
}

fn detect_ssr_push_param_from_parts<'a>(
    fn_name: Option<&str>,
    params: &oxc_ast::ast::FormalParameters<'a>,
    body: Option<&FunctionBody<'a>>,
    source: &str,
) -> Option<&'a str> {
    let p1 = params.items.get(1)?;
    let BindingPattern::BindingIdentifier(id) = &p1.pattern else {
        return None;
    };
    let push_name = id.name.as_str();
    let is_named_push = push_name == "_push" || push_name == "push";
    let fn_name_hint = fn_name.is_some_and(|n| n.contains("ssrRender"));
    if is_named_push || fn_name_hint {
        return Some(push_name);
    }
    let body = body?;
    let bsp = body.span;
    let body_src = &source[bsp.start as usize..bsp.end as usize];
    if (body_src.contains(&format!("{push_name}(`"))
        || body_src.contains(&format!("{push_name}(\"<")))
        && (body_src.contains("</") || body_src.contains("${"))
    {
        return Some(push_name);
    }
    None
}

impl<'a> Visit<'a> for VueProgramAnalyzer<'a, '_> {
    fn visit_function(&mut self, func: &Function<'a>, _flags: ScopeFlags) {
        let sp = func.span;
        if self.is_covered(sp.start as usize, sp.end as usize) {
            return;
        }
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
        let push_param = detect_ssr_push_param_from_parts(
            func.id.as_ref().map(|i| i.name.as_str()),
            &func.params,
            func.body.as_deref(),
            self.source,
        );
        self.ssr_push_param_stack.push(push_param);
        self.fn_depth += 1;
        if let Some(body) = &func.body {
            self.visit_function_body(body);
        }
        self.fn_depth -= 1;
        self.ssr_push_param_stack.pop();
        self.scope.pop_to(mark);
    }

    fn visit_object_method_property(&mut self, method: &ObjectMethodProperty<'a>) {
        let sp = method.span;
        if self.is_covered(sp.start as usize, sp.end as usize) {
            return;
        }
        let mark = self.scope.mark();
        for p in &method.value.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &method.value.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        let key_name = get_property_key_name(&method.key);
        let push_param = detect_ssr_push_param_from_parts(
            key_name.as_deref(),
            &method.value.params,
            method.value.body.as_deref(),
            self.source,
        );
        self.ssr_push_param_stack.push(push_param);
        self.fn_depth += 1;
        if let Some(body) = &method.value.body {
            self.visit_function_body(body);
        }
        self.fn_depth -= 1;
        self.ssr_push_param_stack.pop();
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let sp = arrow.span;
        if self.is_covered(sp.start as usize, sp.end as usize) {
            return;
        }
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &arrow.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        self.ssr_push_param_stack.push(None);
        self.fn_depth += 1;
        self.visit_arrow_function_body(&arrow.body);
        self.fn_depth -= 1;
        self.ssr_push_param_stack.pop();
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&body.statements, &mut self.scope);
        self.fold_push_runs_in_stmts(&body.statements);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_body(&mut self, body: &ArrowFunctionBody<'a>) {
        let mark = self.scope.mark();
        if let ArrowFunctionBody::FunctionBody(fb) = body {
            push_stmt_decl_names(&fb.statements, &mut self.scope);
        }
        walk::walk_arrow_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        self.fold_push_runs_in_stmts(&block.body);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        self.visit_block_statement(&clause.body);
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

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let sp = ByteSpan::new(call.span.start as usize, call.span.end as usize);
        if self.is_covered(sp.start, sp.end) {
            return;
        }

        match resolve_callee(&call.callee, self.symbols, &self.scope) {
            ResolvedCallee::Shadowed(name, kind) => {
                self.record_fallback(
                    &VueFallbackError::ShadowedBinding {
                        name: name.to_string(),
                    },
                    sp,
                );
                if kind.is_server_renderer() {
                    self.uncompiled_ssr_refs += 1;
                }
                walk::walk_call_expression(self, call);
                return;
            }
            ResolvedCallee::Matched(VueSymbolKind::NormalizeClass) => {
                if call.arguments.len() == 1
                    && let Some(arg) = call.arguments[0].as_expression()
                {
                    match eval_normalize_class_expr(arg, self.source, self.symbols, &self.scope) {
                        Ok(ir) => {
                            let replacement = emit_normalized_class(&ir);
                            self.covered_spans.push(sp);
                            self.replacements.push(PlannedReplacement {
                                span: sp,
                                replacement,
                                diag_code: "vue.normalize_class.compiled",
                                diag_message:
                                    "Partially evaluated normalizeClass() at compile time"
                                        .to_string(),
                                eliminated_ssr: false,
                            });
                            return;
                        }
                        Err(err) => {
                            self.record_fallback(&err, sp);
                            self.uncompiled_shared_refs += 1;
                        }
                    }
                } else {
                    self.uncompiled_shared_refs += 1;
                }
            }
            ResolvedCallee::Matched(VueSymbolKind::NormalizeStyle) => {
                if call.arguments.len() == 1
                    && let Some(arg) = call.arguments[0].as_expression()
                {
                    match eval_normalize_style_expr(arg, self.source, self.symbols, &self.scope) {
                        Ok(ir) => {
                            let replacement = emit_normalized_style(&ir);
                            self.covered_spans.push(sp);
                            self.replacements.push(PlannedReplacement {
                                span: sp,
                                replacement,
                                diag_code: "vue.normalize_style.compiled",
                                diag_message:
                                    "Partially evaluated normalizeStyle() at compile time"
                                        .to_string(),
                                eliminated_ssr: false,
                            });
                            return;
                        }
                        Err(err) => {
                            self.record_fallback(&err, sp);
                            self.uncompiled_shared_refs += 1;
                        }
                    }
                } else {
                    self.uncompiled_shared_refs += 1;
                }
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderAttrs) => {
                match eval_ssr_attrs_call(call, self.source, self.symbols, &self.scope) {
                    Ok(ir) => {
                        let replacement =
                            emit_ssr_attrs_expr(&ir, self.refs, &mut self.used_runtime);
                        self.covered_spans.push(sp);
                        self.replacements.push(PlannedReplacement {
                            span: sp,
                            replacement,
                            diag_code: "vue.ssr_attrs.compiled",
                            diag_message: "Pre-rendered ssrRenderAttrs() at compile time"
                                .to_string(),
                            eliminated_ssr: true,
                        });
                        return;
                    }
                    Err(err) => {
                        self.record_fallback(&err, sp);
                        self.uncompiled_ssr_refs += 1;
                    }
                }
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrInterpolate) => {
                if let Some(arg) = call.arguments.first().and_then(Argument::as_expression) {
                    if let Some(sc) = eval_static_scalar(arg, &self.scope) {
                        let escaped = escape_html(&sc.to_display_string());
                        self.covered_spans.push(sp);
                        self.replacements.push(PlannedReplacement {
                            span: sp,
                            replacement: js_string_literal(&escaped),
                            diag_code: "vue.ssr_interpolate.compiled",
                            diag_message: "Pre-escaped static ssrInterpolate() at compile time"
                                .to_string(),
                            eliminated_ssr: true,
                        });
                        return;
                    }
                    self.used_runtime.insert(VueRuntimeFeature::EscapeHtml);
                    self.used_runtime.insert(VueRuntimeFeature::SsrInterpolate);
                    let replacement = format!(
                        "{}({})",
                        self.refs.ssr_interpolate,
                        expr_src(arg, self.source)
                    );
                    self.covered_spans.push(sp);
                    self.replacements.push(PlannedReplacement {
                        span: sp,
                        replacement,
                        diag_code: "vue.ssr_interpolate.inlined",
                        diag_message: "Lowered ssrInterpolate() to inline zero-dep escaper"
                            .to_string(),
                        eliminated_ssr: true,
                    });
                    return;
                }
                self.uncompiled_ssr_refs += 1;
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderClass) => {
                if let Some(arg) = call.arguments.first().and_then(Argument::as_expression) {
                    match eval_normalize_class_expr(arg, self.source, self.symbols, &self.scope) {
                        Ok(ir) => {
                            let replacement = emit_escaped_normalized_class(&ir);
                            self.covered_spans.push(sp);
                            self.replacements.push(PlannedReplacement {
                                span: sp,
                                replacement,
                                diag_code: "vue.ssr_class.compiled",
                                diag_message: "Pre-rendered ssrRenderClass() at compile time"
                                    .to_string(),
                                eliminated_ssr: true,
                            });
                            return;
                        }
                        Err(err) => {
                            self.record_fallback(&err, sp);
                            self.uncompiled_ssr_refs += 1;
                        }
                    }
                } else {
                    self.uncompiled_ssr_refs += 1;
                }
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderStyle) => {
                if let Some(arg) = call.arguments.first().and_then(Argument::as_expression) {
                    if let Some(css) =
                        eval_static_style_css(arg, self.source, self.symbols, &self.scope)
                    {
                        self.covered_spans.push(sp);
                        self.replacements.push(PlannedReplacement {
                            span: sp,
                            replacement: js_string_literal(&escape_html(&css)),
                            diag_code: "vue.ssr_style.compiled",
                            diag_message: "Pre-rendered static ssrRenderStyle() at compile time"
                                .to_string(),
                            eliminated_ssr: true,
                        });
                        return;
                    }
                    self.used_runtime.insert(VueRuntimeFeature::EscapeHtml);
                    self.used_runtime.insert(VueRuntimeFeature::SsrStyle);
                    self.covered_spans.push(sp);
                    self.replacements.push(PlannedReplacement {
                        span: sp,
                        replacement: format!(
                            "{}({})",
                            self.refs.ssr_style,
                            expr_src(arg, self.source)
                        ),
                        diag_code: "vue.ssr_style.inlined",
                        diag_message: "Lowered ssrRenderStyle() to inline zero-dep serializer"
                            .to_string(),
                        eliminated_ssr: true,
                    });
                    return;
                }
                self.uncompiled_ssr_refs += 1;
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderAttr) => {
                if call.arguments.len() == 2
                    && let Some(k_expr) = call.arguments[0].as_expression()
                    && let Some(v_expr) = call.arguments[1].as_expression()
                    && let Some(key) = get_static_string(k_expr)
                {
                    if !is_ssr_safe_attr_name(&key) {
                        self.covered_spans.push(sp);
                        self.replacements.push(PlannedReplacement {
                            span: sp,
                            replacement: "\"\"".to_string(),
                            diag_code: "vue.ssr_attr.compiled",
                            diag_message: "Dropped unsafe ssrRenderAttr() at compile time"
                                .to_string(),
                            eliminated_ssr: true,
                        });
                        return;
                    }
                    if let Some(sc) = eval_static_scalar(v_expr, &self.scope) {
                        let html = render_static_prop_html(
                            &key,
                            &StaticPropVal::Scalar(sc),
                            None,
                            HtmlRenderMode::Ssr,
                        );
                        self.covered_spans.push(sp);
                        self.replacements.push(PlannedReplacement {
                            span: sp,
                            replacement: js_string_literal(&html),
                            diag_code: "vue.ssr_attr.compiled",
                            diag_message: "Pre-rendered static ssrRenderAttr() at compile time"
                                .to_string(),
                            eliminated_ssr: true,
                        });
                        return;
                    }
                    self.used_runtime.insert(VueRuntimeFeature::EscapeHtml);
                    self.used_runtime.insert(VueRuntimeFeature::SsrAttr);
                    self.covered_spans.push(sp);
                    self.replacements.push(PlannedReplacement {
                        span: sp,
                        replacement: format!(
                            "{}({}, {})",
                            self.refs.ssr_attr,
                            js_string_literal(&key),
                            expr_src(v_expr, self.source)
                        ),
                        diag_code: "vue.ssr_attr.inlined",
                        diag_message: "Lowered ssrRenderAttr() to inline zero-dep helper"
                            .to_string(),
                        eliminated_ssr: true,
                    });
                    return;
                }
                self.uncompiled_ssr_refs += 1;
            }
            ResolvedCallee::Matched(VueSymbolKind::RenderToString) => {
                if self.try_compile_render_to_string(call) {
                    return;
                }
            }
            ResolvedCallee::Matched(
                kind @ (VueSymbolKind::CreateElementBlock
                | VueSymbolKind::CreateBlock
                | VueSymbolKind::CreateElementVNode),
            ) => {
                self.uncompiled_core_refs += 1;
                self.check_vnode_fallback_diagnostics(call);
                self.try_hoist_static_children_array(call, kind);
            }
            ResolvedCallee::Matched(VueSymbolKind::CreateVNode | VueSymbolKind::H) => {
                // Imperative `h(...)` / `createVNode(...)` calls construct explicit
                // runtime VNodes whose `vnode.type`, `vnode.children`, and per-child
                // hydration mismatch recovery are observable; never fuse them into
                // `createStaticVNode` or hoist them as shared mutable singletons.
                self.uncompiled_core_refs += 1;
                self.check_vnode_fallback_diagnostics(call);
            }
            ResolvedCallee::Matched(
                VueSymbolKind::WithDirectives | VueSymbolKind::ResolveDirective,
            ) => {
                self.uncompiled_core_refs += 1;
                self.record_fallback(&VueFallbackError::DynamicDirective, sp);
            }
            ResolvedCallee::Matched(VueSymbolKind::RenderSlot | VueSymbolKind::CreateSlots) => {
                self.uncompiled_core_refs += 1;
                self.record_fallback(&VueFallbackError::Slots, sp);
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderSlot) => {
                self.uncompiled_ssr_refs += 1;
                self.record_fallback(&VueFallbackError::Slots, sp);
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderTeleport) => {
                self.uncompiled_ssr_refs += 1;
                self.record_fallback(
                    &VueFallbackError::BuiltinComponent {
                        name: "Teleport".to_string(),
                    },
                    sp,
                );
            }
            ResolvedCallee::Matched(VueSymbolKind::SsrRenderSuspense) => {
                self.uncompiled_ssr_refs += 1;
                self.record_fallback(
                    &VueFallbackError::BuiltinComponent {
                        name: "Suspense".to_string(),
                    },
                    sp,
                );
            }
            ResolvedCallee::Matched(k) if k.is_server_renderer() => {
                self.uncompiled_ssr_refs += 1;
            }
            ResolvedCallee::Matched(_) => {
                self.uncompiled_core_refs += 1;
            }
            ResolvedCallee::NotVue => {}
        }

        walk::walk_call_expression(self, call);
    }
}

/// Count remaining references in user code outside covered replacement spans to verify
/// whether a Vue package is 100% eliminated and safe to erase.
struct RemainingRefCounter<'a, 'b> {
    tracked: &'b FxHashSet<String>,
    covered_spans: &'b [ByteSpan],
    scope: ScopeStack<'a>,
    count: usize,
}

impl<'a> Visit<'a> for RemainingRefCounter<'a, '_> {
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let sp = id.span;
        if self
            .covered_spans
            .iter()
            .any(|c| sp.start as usize >= c.start && sp.end as usize <= c.end)
        {
            return;
        }
        let name = id.name.as_str();
        if self.tracked.contains(name) && !self.scope.is_shadowed(name) {
            self.count += 1;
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

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }
}

fn count_remaining_refs<'a>(
    ctx: &AdapterContext<'a>,
    lib_stmt_indices: &FxHashSet<usize>,
    tracked: &FxHashSet<String>,
    covered_spans: &[ByteSpan],
) -> usize {
    if tracked.is_empty() {
        return 0;
    }
    let mut counter = RemainingRefCounter {
        tracked,
        covered_spans,
        scope: ScopeStack::new(),
        count: 0,
    };
    for (idx, stmt) in ctx.program.body.iter().enumerate() {
        if lib_stmt_indices.contains(&idx) {
            continue;
        }
        // Check if an export re-exports a tracked symbol
        if let Statement::ExportNamedDeclaration(exp) = stmt {
            for s in &exp.specifiers {
                let local = match &s.local {
                    ModuleExportName::IdentifierName(id) => id.name.as_str(),
                    ModuleExportName::IdentifierReference(id) => id.name.as_str(),
                    ModuleExportName::StringLiteral(sl) => sl.value.as_str().unwrap_or(""),
                };
                if tracked.contains(local) {
                    counter.count += 1;
                }
            }
        }
        if let Statement::ExportDefaultDeclaration(exp) = stmt
            && let ExportDefaultDeclarationKind::Identifier(id) = &exp.declaration
            && tracked.contains(id.name.as_str())
        {
            counter.count += 1;
        }
        counter.visit_statement(stmt);
    }
    counter.count
}

/// Analyze a Vue 3 module/bundle and return all planned edits, hoisted VNodes, diagnostics,
/// and package erasure eligibility.
pub fn analyze_vue_module(
    ctx: &AdapterContext<'_>,
    symbols: VueSymbols,
    refs: &VueRuntimeRefs,
    prefix: &str,
) -> VueAnalysisResult {
    if symbols.is_empty() {
        return VueAnalysisResult {
            symbols,
            ..VueAnalysisResult::default()
        };
    }

    let static_components = detect_static_ssr_components(ctx, &symbols);

    let mut analyzer = VueProgramAnalyzer {
        source: ctx.source,
        symbols: &symbols,
        refs,
        prefix,
        static_components: &static_components,
        scope: ScopeStack::new(),
        fn_depth: 0,
        ssr_push_param_stack: Vec::new(),
        next_hoist_id: 0,
        replacements: Vec::new(),
        hoisted_decls: Vec::new(),
        used_runtime: BTreeSet::new(),
        diagnostics: Vec::new(),
        reported_fallback_spans: FxHashSet::default(),
        needs_esm_static_vnode_import: None,
        uncompiled_ssr_refs: 0,
        uncompiled_shared_refs: 0,
        uncompiled_core_refs: 0,
        covered_spans: Vec::new(),
    };

    for (idx, stmt) in ctx.program.body.iter().enumerate() {
        if symbols.lib_stmt_indices.contains(&idx) {
            continue;
        }
        analyzer.visit_statement(stmt);
    }

    let replacements = analyzer.replacements;
    let hoisted_decls = analyzer.hoisted_decls;
    let used_runtime = analyzer.used_runtime;
    let diagnostics = analyzer.diagnostics;
    let needs_esm_static_vnode_import = analyzer.needs_esm_static_vnode_import;
    let covered_spans = analyzer.covered_spans;
    let uncompiled_ssr_refs = analyzer.uncompiled_ssr_refs;
    let uncompiled_shared_refs = analyzer.uncompiled_shared_refs;
    let uncompiled_core_refs = analyzer.uncompiled_core_refs;

    // Check which Vue packages have ZERO remaining uncompiled references in user code!
    let rem_ssr = count_remaining_refs(
        ctx,
        &symbols.lib_stmt_indices,
        &symbols.ssr_binding_names,
        &covered_spans,
    );
    let rem_shared = count_remaining_refs(
        ctx,
        &symbols.lib_stmt_indices,
        &symbols.shared_binding_names,
        &covered_spans,
    );
    let rem_core = count_remaining_refs(
        ctx,
        &symbols.lib_stmt_indices,
        &symbols.core_binding_names,
        &covered_spans,
    );

    let any_compiled = !replacements.is_empty();
    let can_erase_ssr = any_compiled
        && symbols.has_ssr_pkg
        && uncompiled_ssr_refs == 0
        && rem_ssr == 0;
    let can_erase_shared = any_compiled
        && symbols.has_shared_pkg
        && uncompiled_shared_refs == 0
        && rem_shared == 0
        && hoisted_decls.is_empty();
    let can_erase_core = any_compiled
        && symbols.has_core_pkg
        && uncompiled_core_refs == 0
        && rem_core == 0
        && hoisted_decls.is_empty()
        && needs_esm_static_vnode_import.is_none();

    // Compute zero-TDZ insertion offset for hoisted static VNodes: right after all imports
    // and any top-level declaration that defines a Vue runtime binding/alias.
    let mut hoist_insert_offset = 0usize;
    for (idx, stmt) in ctx.program.body.iter().enumerate() {
        let is_vue_decl = matches!(stmt, Statement::ImportDeclaration(_))
            || symbols.lib_stmt_indices.contains(&idx)
            || stmt_declares_vue_binding(stmt, &symbols);
        if is_vue_decl {
            hoist_insert_offset = hoist_insert_offset.max(stmt.span().end as usize);
        }
    }

    VueAnalysisResult {
        symbols,
        replacements,
        hoisted_decls,
        hoist_insert_offset,
        used_runtime,
        diagnostics,
        needs_esm_static_vnode_import,
        can_erase_ssr,
        can_erase_shared,
        can_erase_core,
    }
}

fn stmt_declares_vue_binding(stmt: &Statement<'_>, symbols: &VueSymbols) -> bool {
    match stmt {
        Statement::FunctionDeclaration(f) => f
            .id
            .as_ref()
            .is_some_and(|id| symbols.bindings.contains_key(id.name.as_str())),
        Statement::VariableDeclaration(vd) => vd.declarations.iter().any(|d| match &d.id {
            BindingPattern::BindingIdentifier(id) => {
                symbols.bindings.contains_key(id.name.as_str())
                    || symbols.namespaces.contains_key(id.name.as_str())
            }
            BindingPattern::ObjectPattern(obj) => obj.properties.iter().any(|p| {
                matches!(&p.value, BindingPattern::BindingIdentifier(id)
                    if symbols.bindings.contains_key(id.name.as_str()))
            }),
            _ => false,
        }),
        _ => false,
    }
}
