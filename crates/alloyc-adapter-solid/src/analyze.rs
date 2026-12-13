//! Oxc AST detection, provenance analysis, pre-normalization, and static optimization
//! analyzer for `alloyc-adapter-solid`.
//!
//! Works on BOTH unbundled ESM AND minified Vite/esbuild/Rolldown SolidJS bundles
//! (with or without SourceMap V3 provenance).

use crate::codegen::{emit_object_literal, emit_static_value};
use crate::ir::{
    eval_solid_escape, eval_ssr_attribute, eval_ssr_element, fold_ssr_chunks,
    format_js_number, format_static_css_text, merge_static_props, split_static_props, ByteSpan,
    ClassListLowering, ComponentDevirtLowering, ComponentScalarizationPlan, InsertLowering,
    MergePropsLowering, SolidFallback, SolidOptKind, SolidOptSite, SolidPrimitive,
    SplitPropsLowering, SsrArgIr, SsrFoldOutcome, SsrLowering, StaticPropEntry,
    StaticTemplateArg, StaticValue, StyleLowering, TemplateDedupPlan, TemplateKey,
};
use alloyc_adapter::AdapterContext;
use alloyc_mir::{
    analyze_binding_in_stmts, get_static_string, is_pure_constant_literal, pick_safe_prefix,
    push_binding_names, push_stmt_decl_names, unwrap_parens, AccessKey, EscapeOptions, ScopeStack,
    TextEdit,
};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, AssignmentExpression, AssignmentTarget, BindingPattern,
    CallExpression, Declaration, ExportDefaultDeclarationKind, Expression, ForStatementInit,
    ForStatementLeft, Function, FunctionBody, ImportDeclarationSpecifier, ModuleExportName,
    ObjectMethodKind, ObjectPropertyKind, PropertyKey, Statement, UnaryOperator,
    UpdateExpression, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::ScopeFlags;
use rustc_hash::{FxHashMap, FxHashSet};

/// Detected `solid-js` / `solid-js/web` import statement metadata for safe dead-import removal.
#[derive(Debug, Clone)]
pub struct SolidImportInfo {
    pub span: ByteSpan,
    pub specifier: String,
    pub local_names: Vec<String>,
}

/// Detected SolidJS bindings recovered from ESM imports, SourceMap V3 provenance,
/// and structural Oxc AST fingerprinting.
#[derive(Debug, Default, Clone)]
pub struct SolidBindings {
    /// Canonical `SolidPrimitive` -> local bundled identifier names.
    pub by_primitive: FxHashMap<SolidPrimitive, FxHashSet<String>>,
    /// Reverse index: local identifier -> canonical `SolidPrimitive`.
    pub local_to_primitive: FxHashMap<String, SolidPrimitive>,
    /// Namespace bindings (`import * as Solid from "solid-js"`, CJS namespace vars).
    pub namespaces: FxHashSet<String>,
    /// Top-level `import ... from "solid-js..."` statements.
    pub import_stmts: Vec<SolidImportInfo>,
    /// Top-level statements belonging to bundled `solid-js` / `dom-expressions` internals.
    pub lib_stmt_spans: FxHashSet<ByteSpan>,
}

impl SolidBindings {
    pub fn is_empty(&self) -> bool {
        self.by_primitive.is_empty() && self.namespaces.is_empty()
    }

    pub fn add(&mut self, prim: SolidPrimitive, local: String) {
        self.local_to_primitive.insert(local.clone(), prim);
        self.by_primitive.entry(prim).or_default().insert(local);
    }

    pub fn first_local(&self, prim: SolidPrimitive) -> Option<&str> {
        let set = self.by_primitive.get(&prim)?;
        // Deterministic selection: pick lexicographically smallest identifier.
        set.iter().map(String::as_str).min()
    }

    pub fn is_solid_binding(&self, name: &str) -> bool {
        self.local_to_primitive.contains_key(name) || self.namespaces.contains(name)
    }
}

/// Full static analysis output for a SolidJS module or bundle.
#[derive(Debug, Default)]
pub struct AnalyzedSolidModule {
    pub opt_sites: Vec<SolidOptSite>,
    pub template_dedups: Vec<TemplateDedupPlan>,
    pub scalarizations: Vec<ComponentScalarizationPlan>,
    pub dead_comp_spans: Vec<ByteSpan>,
    pub dead_import_spans: Vec<ByteSpan>,
    pub fallbacks: Vec<SolidFallback>,
    pub can_erase_solid: bool,
}

/// Quick check whether a module specifier or provenance package belongs to SolidJS.
pub fn is_solid_specifier(spec: &str) -> bool {
    spec == "solid-js"
        || spec.starts_with("solid-js/")
        || spec == "dom-expressions"
        || spec.starts_with("dom-expressions/")
}

/// Fast substring pre-scan to avoid AST work on non-Solid bundles.
pub fn has_solid_signal(source: &str) -> bool {
    source.contains("solid-js")
        || source.contains("dom-expressions")
        || source.contains("_$template")
        || source.contains("_$insert")
        || source.contains("_$createComponent")
        || source.contains("_$ssr")
        || source.contains("_$escape")
        || source.contains("_$classList")
        || source.contains("_$style")
        || source.contains("resolveSSRNode")
        || source.contains("sharedConfig")
        || source.contains("data-hk")
        || source.contains("ssrAttribute")
        || source.contains("ssrElement")
        || source.contains("propTraps")
        || source.contains("ssrHydrationKey")
        || (source.contains("createComponent") && source.contains("untrack"))
        || (source.contains("mergeProps") && source.contains("Proxy"))
        || (source.contains("splitProps") && source.contains("Proxy"))
        || (source.contains("createSignal") && source.contains("createMemo"))
        || (source.contains("innerHTML")
            && source.contains("cloneNode")
            && (source.contains("createElement(\"template\")")
                || source.contains("createElement('template')")
                || source.contains("createElement(`template`)")))
        || (source.contains("classList.toggle") && source.contains("createRenderEffect"))
        || (source.contains("style.cssText")
            && source.contains("setProperty")
            && source.contains("createRenderEffect"))
}

#[inline]
fn span_to_byte(span: Span) -> ByteSpan {
    ByteSpan::new(span.start as usize, span.end as usize)
}

#[inline]
fn slice_span(source: &str, span: Span) -> &str {
    &source[span.start as usize..span.end as usize]
}

fn stmt_decl_has_solid_hint(text: &str, bindings: &SolidBindings) -> bool {
    if text.contains("template(")
        || text.contains("_$template")
        || text.contains("createComponent")
        || text.contains("mergeProps")
        || text.contains("splitProps")
        || text.contains("renderToString")
        || text.contains("ssr(")
        || text.contains("ssrAttribute")
        || text.contains("ssrElement")
        || text.contains("escape(")
        || text.contains("classList(")
    {
        return true;
    }
    for name in bindings.local_to_primitive.keys() {
        let call_pat = format!("{name}(");
        if text.contains(&call_pat) {
            return true;
        }
    }
    for ns in &bindings.namespaces {
        let dot_pat = format!("{ns}.");
        if text.contains(&dot_pat) {
            return true;
        }
    }
    false
}

/// Pre-normalization pass:
/// 1. Splits top-level multi-declarator `var`/`const`/`let` statements touching Solid
///    templates or helpers so minified Vite/esbuild/Rolldown bundles preserve exact order
///    and clean template deduplication.
/// 2. Unwraps CJS indirect calls `(0, ns.fn)(...)` -> `ns.fn(...)` for detected Solid namespaces.
pub fn compute_pre_normalize_edits(ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
    let has_prov = ctx
        .provenance
        .is_some_and(|p| p.has_any_package(|pkg| pkg == "solid-js" || pkg.starts_with("solid-js/")));
    if !has_prov && !has_solid_signal(ctx.source) {
        return Vec::new();
    }
    let bindings = detect_solid_bindings(ctx);
    if bindings.is_empty() {
        return Vec::new();
    }

    let mut edits = Vec::new();
    let mut split_stmt_spans: Vec<ByteSpan> = Vec::new();

    // 1. Split multi-declarator top-level var/const/let statements touching Solid constructs.
    for stmt in &ctx.program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if vd.declarations.len() <= 1 {
            continue;
        }
        let sp = span_to_byte(vd.span);
        if bindings.lib_stmt_spans.contains(&sp) {
            continue;
        }
        let text = &ctx.source[sp.start..sp.end];
        if !stmt_decl_has_solid_hint(text, &bindings) {
            continue;
        }
        let kw = match vd.kind {
            VariableDeclarationKind::Const => "const",
            VariableDeclarationKind::Let => "let",
            VariableDeclarationKind::Var => "var",
            VariableDeclarationKind::Using => "using",
            VariableDeclarationKind::AwaitUsing => "await using",
        };
        let mut parts = Vec::with_capacity(vd.declarations.len());
        for d in &vd.declarations {
            let dtext = slice_span(ctx.source, d.span);
            parts.push(format!("{kw} {dtext};"));
        }
        edits.push(TextEdit::new(sp.start, sp.end, parts.join("\n")));
        split_stmt_spans.push(sp);
    }

    // 2. Unwrap CJS indirect calls `(0, ns.fn)` outside already-split statements.
    if !bindings.namespaces.is_empty() {
        let mut unwrapper = CjsIndirectCallUnwrapper {
            source: ctx.source,
            namespaces: &bindings.namespaces,
            blocked_spans: &split_stmt_spans,
            edits: &mut edits,
        };
        unwrapper.visit_program(ctx.program);
    }

    edits
}

struct CjsIndirectCallUnwrapper<'a, 'b> {
    source: &'a str,
    namespaces: &'b FxHashSet<String>,
    blocked_spans: &'b [ByteSpan],
    edits: &'b mut Vec<TextEdit>,
}

impl<'a> Visit<'a> for CjsIndirectCallUnwrapper<'a, '_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::ParenthesizedExpression(paren) = &call.callee
            && let Expression::SequenceExpression(seq) = &paren.expression
            && seq.expressions.len() == 2
            && matches!(&seq.expressions[0], Expression::NumericLiteral(n) if n.value == 0.0)
            && let Expression::StaticMemberExpression(mem) = &seq.expressions[1]
            && let Expression::Identifier(obj_id) = unwrap_parens(&mem.object)
            && self.namespaces.contains(obj_id.name.as_str())
        {
            let sp = span_to_byte(paren.span);
            let blocked = self
                .blocked_spans
                .iter()
                .any(|b| sp.start < b.end && b.start < sp.end);
            if !blocked {
                let replacement = slice_span(self.source, mem.span).to_string();
                self.edits.push(TextEdit::new(sp.start, sp.end, replacement));
            }
        }
        walk::walk_call_expression(self, call);
    }
}

/// Detect `solid-js` and `solid-js/web` bindings via ESM imports, SourceMap V3 provenance,
/// and multi-pass structural Oxc AST fingerprinting.
pub fn detect_solid_bindings(ctx: &AdapterContext<'_>) -> SolidBindings {
    let mut bindings = SolidBindings::default();
    let has_prov = ctx
        .provenance
        .is_some_and(|p| p.has_any_package(|pkg| pkg == "solid-js" || pkg.starts_with("solid-js/")));
    if !has_prov && !has_solid_signal(ctx.source) {
        return bindings;
    }

    // Collect top-level function-like declarations for multi-pass fingerprinting.
    struct TopLevelFn<'a> {
        name: String,
        id_start: usize,
        stmt_span: ByteSpan,
        body_text: &'a str,
        param_count: usize,
        has_rest: bool,
    }
    let mut top_fns: Vec<TopLevelFn<'_>> = Vec::new();
    let mut top_var_inits: Vec<(&str, &Expression<'_>, ByteSpan)> = Vec::new();

    // Pass 1: ESM imports, provenance lib-statement tagging, and top-level declaration inventory.
    for stmt in &ctx.program.body {
        let stmt_span = span_to_byte(stmt.span());
        if let Some(prov) = ctx.provenance {
            let pkg = prov.pkg_at(stmt_span.start);
            if is_solid_specifier(pkg) {
                bindings.lib_stmt_spans.insert(stmt_span);
            }
        }

        match stmt {
            Statement::ImportDeclaration(imp) => {
                if let Some(spec) = imp.source.value.as_str()
                    && is_solid_specifier(spec)
                {
                    let mut local_names = Vec::new();
                    if let Some(specs) = &imp.specifiers {
                        for s in specs {
                            match s {
                                ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                    let local = named.local.name.as_str().to_string();
                                    let imported = match &named.imported {
                                        ModuleExportName::IdentifierName(id) => {
                                            Some(id.name.as_str())
                                        }
                                        ModuleExportName::IdentifierReference(id) => {
                                            Some(id.name.as_str())
                                        }
                                        ModuleExportName::StringLiteral(st) => st.value.as_str(),
                                    };
                                    if let Some(orig) = imported
                                        && let Some(prim) = SolidPrimitive::from_export_name(orig)
                                    {
                                        bindings.add(prim, local.clone());
                                    }
                                    local_names.push(local);
                                }
                                ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                                    let local = ns.local.name.as_str().to_string();
                                    bindings.namespaces.insert(local.clone());
                                    local_names.push(local);
                                }
                                ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                                    local_names.push(def.local.name.as_str().to_string());
                                }
                            }
                        }
                    }
                    bindings.import_stmts.push(SolidImportInfo {
                        span: stmt_span,
                        specifier: spec.to_string(),
                        local_names,
                    });
                }
            }
            Statement::FunctionDeclaration(func) => {
                if let Some(id) = &func.id {
                    let name = id.name.as_str().to_string();
                    check_provenance_symbol(ctx, id.span.start as usize, &name, &mut bindings);
                    let body_text = func
                        .body
                        .as_ref()
                        .map(|b| slice_span(ctx.source, b.span))
                        .unwrap_or("");
                    top_fns.push(TopLevelFn {
                        name,
                        id_start: id.span.start as usize,
                        stmt_span,
                        body_text,
                        param_count: func.params.items.len(),
                        has_rest: func.params.rest.is_some(),
                    });
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                        let name = id.name.as_str();
                        check_provenance_symbol(ctx, id.span.start as usize, name, &mut bindings);
                        if let Some(init) = &d.init {
                            let u = unwrap_parens(init);
                            top_var_inits.push((name, u, stmt_span));
                            match u {
                                Expression::FunctionExpression(f) => {
                                    let body_text = f
                                        .body
                                        .as_ref()
                                        .map(|b| slice_span(ctx.source, b.span))
                                        .unwrap_or("");
                                    top_fns.push(TopLevelFn {
                                        name: name.to_string(),
                                        id_start: id.span.start as usize,
                                        stmt_span,
                                        body_text,
                                        param_count: f.params.items.len(),
                                        has_rest: f.params.rest.is_some(),
                                    });
                                }
                                Expression::ArrowFunctionExpression(a) => {
                                    let body_text = slice_span(ctx.source, a.body.span());
                                    top_fns.push(TopLevelFn {
                                        name: name.to_string(),
                                        id_start: id.span.start as usize,
                                        stmt_span,
                                        body_text,
                                        param_count: a.params.items.len(),
                                        has_rest: a.params.rest.is_some(),
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Pass 2: Structural AST fingerprinting for primary SolidJS primitives (works with zero
    // sourcemaps even when Vite/esbuild/Rolldown minifies identifiers to 1-2 characters).
    let mut insert_expr_helpers: Vec<String> = Vec::new();
    for f in &top_fns {
        if (3..=5).contains(&f.param_count)
            && f.body_text.contains("textContent")
            && (f.body_text.contains("insertBefore") || f.body_text.contains("appendChild"))
            && (f.body_text.contains("\"string\"") || f.body_text.contains("'string'"))
        {
            insert_expr_helpers.push(f.name.clone());
            bindings.lib_stmt_spans.insert(f.stmt_span);
        }
        if bindings.local_to_primitive.contains_key(&f.name) {
            continue;
        }
        if let Some(prim) = fingerprint_primary_solid_fn(
            &f.name,
            f.body_text,
            f.param_count,
            f.has_rest,
            ctx.provenance
                .is_some_and(|p| is_solid_specifier(p.pkg_at(f.id_start))),
        ) {
            bindings.add(prim, f.name.clone());
            bindings.lib_stmt_spans.insert(f.stmt_span);
        }
    }

    // Pass 3: Dependent structural fingerprints (`createComponent` calling detected `untrack`,
    // `ssrAttribute` calling detected `escape`, `insert` calling detected `insertExpression`).
    let untrack_names: Vec<String> = bindings
        .by_primitive
        .get(&SolidPrimitive::Untrack)
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    let escape_names: Vec<String> = bindings
        .by_primitive
        .get(&SolidPrimitive::Escape)
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();

    for f in &top_fns {
        if bindings.local_to_primitive.contains_key(&f.name) {
            continue;
        }
        if f.param_count == 2
            && !f.has_rest
            && !untrack_names.is_empty()
            && looks_like_create_component_body(f.body_text, &untrack_names)
        {
            bindings.add(SolidPrimitive::CreateComponent, f.name.clone());
            bindings.lib_stmt_spans.insert(f.stmt_span);
            continue;
        }
        if f.param_count == 3
            && !f.has_rest
            && !escape_names.is_empty()
            && looks_like_ssr_attribute_body(f.body_text, &escape_names)
        {
            bindings.add(SolidPrimitive::SsrAttribute, f.name.clone());
            bindings.lib_stmt_spans.insert(f.stmt_span);
            continue;
        }
        if (2..=4).contains(&f.param_count)
            && !insert_expr_helpers.is_empty()
            && f.body_text.contains("\"function\"")
            && insert_expr_helpers
                .iter()
                .any(|h| f.body_text.contains(&format!("{h}(")))
        {
            bindings.add(SolidPrimitive::Insert, f.name.clone());
            bindings.lib_stmt_spans.insert(f.stmt_span);
            continue;
        }
    }

    // Pass 4: Alias propagation (`const _$template = template;`, destructuring from Solid namespace,
    // CJS `require("solid-js")` / `require("solid-js/web")`).
    for (name, init, stmt_span) in &top_var_inits {
        if let Expression::CallExpression(call) = init
            && let Expression::Identifier(callee) = unwrap_parens(&call.callee)
            && callee.name.as_str() == "require"
            && call.arguments.len() == 1
            && let Some(arg_expr) = call.arguments[0].as_expression()
            && let Some(spec) = get_static_string(arg_expr)
            && is_solid_specifier(&spec)
        {
            bindings.namespaces.insert((*name).to_string());
            bindings.lib_stmt_spans.insert(*stmt_span);
        }
    }

    for stmt in &ctx.program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        for d in &vd.declarations {
            let Some(init) = &d.init else {
                continue;
            };
            let u = unwrap_parens(init);
            match (&d.id, u) {
                (BindingPattern::BindingIdentifier(id), Expression::Identifier(rhs)) => {
                    let lhs = id.name.as_str();
                    if let Some(&prim) = bindings.local_to_primitive.get(rhs.name.as_str()) {
                        bindings.add(prim, lhs.to_string());
                    } else if bindings.namespaces.contains(rhs.name.as_str()) {
                        bindings.namespaces.insert(lhs.to_string());
                    }
                }
                (BindingPattern::BindingIdentifier(id), Expression::StaticMemberExpression(mem)) => {
                    if let Expression::Identifier(obj) = unwrap_parens(&mem.object)
                        && bindings.namespaces.contains(obj.name.as_str())
                        && let Some(prim) = SolidPrimitive::from_export_name(mem.property.name.as_str())
                    {
                        bindings.add(prim, id.name.as_str().to_string());
                    }
                }
                (BindingPattern::ObjectPattern(pat), Expression::Identifier(rhs))
                    if bindings.namespaces.contains(rhs.name.as_str()) =>
                {
                    for prop in &pat.properties {
                        if let Some(orig) = get_prop_key_name(&prop.key)
                            && let Some(prim) = SolidPrimitive::from_export_name(&orig)
                            && let BindingPattern::BindingIdentifier(local) = &prop.value
                        {
                            bindings.add(prim, local.name.as_str().to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    bindings
}

fn check_provenance_symbol(
    ctx: &AdapterContext<'_>,
    offset: usize,
    local_name: &str,
    bindings: &mut SolidBindings,
) {
    let Some(prov) = ctx.provenance else {
        return;
    };
    let Some((pkg, orig)) = prov.lookup_symbol(offset) else {
        return;
    };
    if !is_solid_specifier(pkg) {
        return;
    }
    if let Some(orig_name) = orig
        && let Some(prim) = SolidPrimitive::from_export_name(orig_name)
    {
        bindings.add(prim, local_name.to_string());
    } else if let Some(prim) = SolidPrimitive::from_export_name(local_name) {
        bindings.add(prim, local_name.to_string());
    }
}

fn fingerprint_primary_solid_fn(
    name: &str,
    body: &str,
    param_count: usize,
    has_rest: bool,
    from_solid_prov: bool,
) -> Option<SolidPrimitive> {
    // 1. `template(html, isCE, isSVG, isMathML)`
    if (1..=4).contains(&param_count)
        && body.contains("template")
        && body.contains("innerHTML")
        && (body.contains("cloneNode") || body.contains("importNode"))
        && (body.contains("firstChild") || body.contains("content"))
    {
        return Some(SolidPrimitive::Template);
    }

    // 2. `escape(s, attr)`
    if (1..=2).contains(&param_count)
        && body.contains("&amp;")
        && (body.contains("&lt;") || body.contains("&quot;"))
    {
        return Some(SolidPrimitive::Escape);
    }

    // 3. `classList(node, value, prev)`
    if (2..=3).contains(&param_count)
        && body.contains(".classList.toggle(")
        && (body.contains("Object.keys") || body.contains(" in ") || body.contains("split("))
    {
        return Some(SolidPrimitive::ClassList);
    }

    // 4. `style(node, value, prev)`
    if (2..=3).contains(&param_count)
        && body.contains(".style")
        && body.contains(".cssText")
        && (body.contains(".setProperty(") || body.contains(".removeProperty("))
    {
        return Some(SolidPrimitive::Style);
    }

    // 5. `untrack(fn)`
    if param_count == 1
        && !has_rest
        && body.contains("try")
        && body.contains("finally")
        && (body.contains("null") || from_solid_prov || name == "untrack")
        && body.len() < 260
    {
        return Some(SolidPrimitive::Untrack);
    }

    // 6. `ssr(t, ...nodes)`
    if (has_rest || body.contains("arguments"))
        && (1..=2).contains(&param_count)
        && (body.contains("return{t") || body.contains("return { t") || body.contains("return{t:"))
        && (body.contains("length") || body.contains("t["))
    {
        return Some(SolidPrimitive::Ssr);
    }

    // 7. `ssrElement(tag, props, children, needsId)`
    if (3..=4).contains(&param_count)
        && body.contains("</")
        && (body.contains("return{t") || body.contains("return { t") || body.contains("t:"))
        && (body.contains("VoidElements") || body.contains("input") || name == "ssrElement")
    {
        return Some(SolidPrimitive::SsrElement);
    }

    // 8. `renderToString(fn, options)`
    if (1..=2).contains(&param_count)
        && ((body.contains("resolveSSRNode") && (body.contains("sharedConfig") || body.contains("createRoot") || name == "renderToString"))
            || (name == "renderToString" && (body.contains(".t") || body.contains("sharedConfig"))))
    {
        return Some(SolidPrimitive::RenderToString);
    }

    // 9. `insert(parent, accessor, marker, initial)`
    if (2..=4).contains(&param_count)
        && body.contains("function")
        && ((body.contains("insertExpression")
            || (body.contains("textContent") && body.contains("insertBefore")))
            || (from_solid_prov && name == "insert"))
    {
        return Some(SolidPrimitive::Insert);
    }

    // 10. `mergeProps(...sources)`
    if (has_rest || body.contains("arguments"))
        && body.contains("Proxy")
        && (body.contains("getOwnPropertyDescriptor") || body.contains("propTraps") || name == "mergeProps")
    {
        return Some(SolidPrimitive::MergeProps);
    }

    // 11. `splitProps(props, ...keys)` — require Solid's Proxy/descriptor trap signature (or
    //     explicit `solid-js` provenance) so unrelated helper functions using `Set` + `keys`/`other`
    //     in non-Solid server bundles never false-positive as Solid `splitProps`.
    if (has_rest || param_count >= 2)
        && ((from_solid_prov && name == "splitProps")
            || (body.contains("Proxy")
                && (body.contains("blocked")
                    || body.contains("propTraps")
                    || body.contains("getOwnPropertyDescriptor")
                    || (has_rest && param_count == 1 && body.contains("new Set("))
                    || name == "splitProps"))
            || (has_rest
                && param_count == 1
                && body.contains("new Set(")
                && body.contains("Object.defineProperty")
                && body.contains("getOwnPropertyDescriptor")))
    {
        return Some(SolidPrimitive::SplitProps);
    }

    // 12. `createSignal` / `createContext` structural fingerprints
    if (0..=2).contains(&param_count)
        && body.contains("observers")
        && body.contains("comparator")
    {
        return Some(SolidPrimitive::CreateSignal);
    }
    if (0..=2).contains(&param_count) && body.contains("Symbol(") && body.contains("Provider") {
        return Some(SolidPrimitive::CreateContext);
    }

    // 13. Canonical unminified Solid names when inside a proven Solid module or prefixed with `_$`
    if from_solid_prov || name.starts_with("_$") {
        return SolidPrimitive::from_export_name(name);
    }

    None
}

fn looks_like_create_component_body(body: &str, untrack_names: &[String]) -> bool {
    if body.len() > 360 {
        return false;
    }
    untrack_names.iter().any(|u| {
        let call = format!("{u}(");
        body.contains(&call) && (body.contains("||{}") || body.contains("|| {}") || body.contains("=>"))
    })
}

fn looks_like_ssr_attribute_body(body: &str, escape_names: &[String]) -> bool {
    if body.len() > 360 {
        return false;
    }
    let has_attr_fmt = (body.contains("\" \"") || body.contains("` ${"))
        && (body.contains("=\"") || body.contains("=\\\"") || body.contains("=\"${"));
    has_attr_fmt
        && escape_names.iter().any(|esc| {
            let call = format!("{esc}(");
            body.contains(&call)
        })
}

/// Match a callee expression against a detected `SolidPrimitive`, respecting lexical shadowing
/// and CJS `(0, ns.fn)` calls.
fn match_solid_callee(
    callee: &Expression<'_>,
    bindings: &SolidBindings,
    scope: &ScopeStack<'_>,
) -> Option<SolidPrimitive> {
    let mut u = unwrap_parens(callee);
    // Unwrap un-normalized CJS indirect call `(0, ns.fn)`
    if let Expression::SequenceExpression(seq) = u
        && seq.expressions.len() == 2
        && matches!(&seq.expressions[0], Expression::NumericLiteral(n) if n.value == 0.0)
    {
        u = unwrap_parens(&seq.expressions[1]);
    }

    match u {
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if scope.is_shadowed(name) {
                return None;
            }
            bindings.local_to_primitive.get(name).copied()
        }
        Expression::StaticMemberExpression(mem) => {
            let Expression::Identifier(obj) = unwrap_parens(&mem.object) else {
                return None;
            };
            let ns = obj.name.as_str();
            if scope.is_shadowed(ns) || !bindings.namespaces.contains(ns) {
                return None;
            }
            SolidPrimitive::from_export_name(mem.property.name.as_str())
        }
        _ => None,
    }
}

fn get_prop_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StaticStringLiteral(s) => s.value.as_str().map(str::to_string),
        PropertyKey::StaticNumericLiteral(n) => format_js_number(n.value),
        _ => None,
    }
}

fn try_extract_static_value(expr: &Expression<'_>) -> Option<StaticValue> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(|v| StaticValue::String(v.to_string())),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => t
            .quasis[0]
            .value
            .cooked
            .as_ref()
            .and_then(|c| c.as_str())
            .map(|v| StaticValue::String(v.to_string())),
        Expression::NumericLiteral(n) if n.value.is_finite() => Some(StaticValue::Number(n.value)),
        Expression::BooleanLiteral(b) => Some(StaticValue::Bool(b.value)),
        Expression::NullLiteral(_) => Some(StaticValue::Null),
        Expression::Identifier(id) if id.name.as_str() == "undefined" => {
            Some(StaticValue::Undefined)
        }
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::Void if is_pure_constant_literal(&u.argument) => {
                Some(StaticValue::Undefined)
            }
            UnaryOperator::LogicalNot => {
                let inner = try_extract_static_value(&u.argument)?;
                Some(StaticValue::Bool(!inner.is_truthy()))
            }
            UnaryOperator::UnaryNegation => {
                if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument)
                    && n.value.is_finite()
                {
                    Some(StaticValue::Number(-n.value))
                } else {
                    None
                }
            }
            UnaryOperator::UnaryPlus => {
                if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument)
                    && n.value.is_finite()
                {
                    Some(StaticValue::Number(n.value))
                } else {
                    None
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn is_undefined_expr(expr: &Expression<'_>) -> bool {
    matches!(try_extract_static_value(expr), Some(StaticValue::Undefined))
}

fn is_null_expr(expr: &Expression<'_>) -> bool {
    matches!(unwrap_parens(expr), Expression::NullLiteral(_))
}

/// Classification of why an object literal failed static plain-prop extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropExtractReject {
    ReactiveGetter,
    SpreadProp,
    DynamicProp,
}

fn try_extract_static_prop_entries(
    expr: &Expression<'_>,
    source: &str,
    bindings: &SolidBindings,
    scope: &ScopeStack<'_>,
) -> Result<Vec<StaticPropEntry>, PropExtractReject> {
    let u = unwrap_parens(expr);
    // Support nested static `mergeProps(...)` inside props!
    if let Expression::CallExpression(call) = u
        && match_solid_callee(&call.callee, bindings, scope) == Some(SolidPrimitive::MergeProps)
    {
        return try_eval_merge_props_call(call, source, bindings, scope);
    }

    let Expression::ObjectExpression(obj) = u else {
        return Err(PropExtractReject::DynamicProp);
    };
    let mut entries = Vec::with_capacity(obj.properties.len());
    for prop in &obj.properties {
        match prop {
            ObjectPropertyKind::SpreadProperty(_) => return Err(PropExtractReject::SpreadProp),
            ObjectPropertyKind::MethodProperty(m) => {
                if matches!(m.kind, ObjectMethodKind::Get | ObjectMethodKind::Set) {
                    return Err(PropExtractReject::ReactiveGetter);
                }
                return Err(PropExtractReject::DynamicProp);
            }
            ObjectPropertyKind::ObjectProperty(p) => {
                if p.shorthand {
                    return Err(PropExtractReject::DynamicProp);
                }
                let Some(key) = get_prop_key_name(&p.key) else {
                    return Err(PropExtractReject::DynamicProp);
                };
                if key == "__proto__" {
                    return Err(PropExtractReject::DynamicProp);
                }
                if !is_pure_constant_literal(&p.value) {
                    return Err(PropExtractReject::DynamicProp);
                }
                let static_value = try_extract_static_value(&p.value);
                let is_undefined = matches!(static_value, Some(StaticValue::Undefined));
                let value_src = slice_span(source, p.value.span()).trim().to_string();
                entries.push(StaticPropEntry {
                    key,
                    value_src,
                    is_undefined,
                    static_value,
                });
            }
        }
    }
    Ok(entries)
}

fn try_eval_merge_props_call(
    call: &CallExpression<'_>,
    source: &str,
    bindings: &SolidBindings,
    scope: &ScopeStack<'_>,
) -> Result<Vec<StaticPropEntry>, PropExtractReject> {
    if call.arguments.is_empty() {
        return Ok(Vec::new());
    }
    let mut sources = Vec::with_capacity(call.arguments.len());
    for arg in &call.arguments {
        let Some(expr) = arg.as_expression() else {
            return Err(PropExtractReject::SpreadProp);
        };
        if is_undefined_expr(expr) || is_null_expr(expr) {
            sources.push(Vec::new());
            continue;
        }
        sources.push(try_extract_static_prop_entries(expr, source, bindings, scope)?);
    }
    Ok(merge_static_props(&sources))
}

/// Metadata for a local top-level function component candidate.
#[derive(Debug, Clone)]
struct LocalComponentInfo<'a> {
    decl_span: ByteSpan,
    is_exported: bool,
    param_count: usize,
    params_span: Option<ByteSpan>,
    /// Single `props` identifier param name + static non-escaping property read spans.
    scalar_props: Option<ScalarPropsInfo>,
    /// True if the component body has been proven 100% non-tracking (no signal/reactive/unknown calls).
    is_proven_non_tracking: bool,
    /// Single-return expression for pure SSR inlining (`function Badge(p) { return ssr(...); }`).
    single_return_expr: Option<&'a Expression<'a>>,
}

#[derive(Debug, Clone)]
struct ScalarPropsInfo {
    param_name: String,
    /// Ordered unique accessed prop keys.
    keys: Vec<String>,
    /// All `(member_expr_span, key_index)` reads inside the component body.
    reads: Vec<(ByteSpan, usize)>,
}

/// Analyze a top-level `template(...)` declaration for deduplication.
#[derive(Debug, Clone)]
struct TopLevelTemplateDecl {
    name: String,
    key: TemplateKey,
    decl_span: ByteSpan,
    init_span: ByteSpan,
    is_exported: bool,
}

fn extract_template_key(call: &CallExpression<'_>) -> Option<TemplateKey> {
    if call.arguments.is_empty() || call.arguments.len() > 4 {
        return None;
    }
    let first = call.arguments[0].as_expression()?;
    let html = get_static_string(first)?;
    let mut extra_args = Vec::with_capacity(call.arguments.len() - 1);
    for arg in &call.arguments[1..] {
        let e = arg.as_expression()?;
        let val = try_extract_static_value(e)?;
        match val {
            StaticValue::Bool(b) => extra_args.push(StaticTemplateArg::Bool(b)),
            StaticValue::Number(n) if n.fract() == 0.0 && (-1e9..=1e9).contains(&n) => {
                extra_args.push(StaticTemplateArg::Int(n as i64))
            }
            StaticValue::Undefined => extra_args.push(StaticTemplateArg::Undefined),
            _ => return None,
        }
    }
    // Trim trailing explicit `undefined` args for canonical key normalization.
    while matches!(extra_args.last(), Some(StaticTemplateArg::Undefined)) {
        extra_args.pop();
    }
    Some(TemplateKey { html, extra_args })
}

/// Collect all non-shadowed identifier references to `target` in `stmts` (after `ignore_before`),
/// returning `None` if `target` is mutated, updated, or has member writes.
fn collect_safe_ident_refs(
    target: &str,
    stmts: &[Statement<'_>],
    ignore_before: usize,
) -> Option<Vec<ByteSpan>> {
    struct IdentRefCollector<'a> {
        target: &'a str,
        ignore_before: usize,
        scope: ScopeStack<'a>,
        refs: Vec<ByteSpan>,
        unsafe_mutation: bool,
    }
    impl<'a> Visit<'a> for IdentRefCollector<'a> {
        fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
            let m = self.scope.mark();
            push_stmt_decl_names(&block.body, &mut self.scope);
            walk::walk_block_statement(self, block);
            self.scope.pop_to(m);
        }
        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
            let m = self.scope.mark();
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
            }
            walk::walk_function(self, func, flags);
            self.scope.pop_to(m);
        }
        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            let m = self.scope.mark();
            for p in &arrow.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(r) = &arrow.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
            }
            if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
                push_stmt_decl_names(&fb.statements, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.scope.pop_to(m);
        }
        fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
            let m = self.scope.mark();
            if let Some(p) = &clause.param {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_catch_clause(self, clause);
            self.scope.pop_to(m);
        }
        fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
            let m = self.scope.mark();
            if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scope);
                }
            }
            walk::walk_for_statement(self, stmt);
            self.scope.pop_to(m);
        }
        fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
            let m = self.scope.mark();
            if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scope);
                }
            }
            walk::walk_for_in_statement(self, stmt);
            self.scope.pop_to(m);
        }
        fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
            let m = self.scope.mark();
            if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.scope);
                }
            }
            walk::walk_for_of_statement(self, stmt);
            self.scope.pop_to(m);
        }
        fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
            match &expr.left {
                AssignmentTarget::AssignmentTargetIdentifier(id)
                    if id.name.as_str() == self.target && !self.scope.is_shadowed(self.target) =>
                {
                    self.unsafe_mutation = true;
                }
                AssignmentTarget::StaticMemberExpression(s) => {
                    if let Expression::Identifier(id) = unwrap_parens(&s.object)
                        && id.name.as_str() == self.target
                        && !self.scope.is_shadowed(self.target)
                    {
                        self.unsafe_mutation = true;
                    }
                }
                AssignmentTarget::ComputedMemberExpression(c) => {
                    if let Expression::Identifier(id) = unwrap_parens(&c.object)
                        && id.name.as_str() == self.target
                        && !self.scope.is_shadowed(self.target)
                    {
                        self.unsafe_mutation = true;
                    }
                }
                _ => {}
            }
            walk::walk_assignment_expression(self, expr);
        }
        fn visit_update_expression(&mut self, expr: &UpdateExpression<'a>) {
            if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) =
                &expr.argument
                && id.name.as_str() == self.target
                && !self.scope.is_shadowed(self.target)
            {
                self.unsafe_mutation = true;
            }
            walk::walk_update_expression(self, expr);
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let start = id.span.start as usize;
            if id.name.as_str() == self.target
                && !self.scope.is_shadowed(self.target)
                && start >= self.ignore_before
            {
                self.refs.push(span_to_byte(id.span));
            }
        }
    }

    let mut v = IdentRefCollector {
        target,
        ignore_before,
        scope: ScopeStack::new(),
        refs: Vec::new(),
        unsafe_mutation: false,
    };
    for s in stmts {
        v.visit_statement(s);
    }
    if v.unsafe_mutation {
        None
    } else {
        Some(v.refs)
    }
}

/// Collect all exported local binding names from top-level `export` declarations.
fn collect_exported_names(stmts: &[Statement<'_>]) -> FxHashSet<String> {
    let mut exported = FxHashSet::default();
    for stmt in stmts {
        match stmt {
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        exported.insert(id.name.as_str().to_string());
                    }
                }
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &d.id {
                            exported.insert(id.name.as_str().to_string());
                        }
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        exported.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            },
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    match &spec.local {
                        ModuleExportName::IdentifierName(id) => {
                            exported.insert(id.name.as_str().to_string());
                        }
                        ModuleExportName::IdentifierReference(id) => {
                            exported.insert(id.name.as_str().to_string());
                        }
                        ModuleExportName::StringLiteral(_) => {}
                    }
                }
            }
            Statement::ExportDefaultDeclaration(exp) => match &exp.declaration {
                ExportDefaultDeclarationKind::Identifier(id) => {
                    exported.insert(id.name.as_str().to_string());
                }
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        exported.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    exported
}

/// Collect top-level `template(...)` declarations, verify non-mutation, and plan deduplication.
fn collect_templates_and_dedup(
    ctx: &AdapterContext<'_>,
    bindings: &SolidBindings,
    exported_names: &FxHashSet<String>,
    fallbacks: &mut Vec<SolidFallback>,
) -> (FxHashSet<String>, Vec<TemplateDedupPlan>) {
    let empty_scope = ScopeStack::new();
    let mut decls: Vec<TopLevelTemplateDecl> = Vec::new();
    let mut all_template_names = FxHashSet::default();

    for stmt in &ctx.program.body {
        let stmt_span = span_to_byte(stmt.span());
        if bindings.lib_stmt_spans.contains(&stmt_span) {
            continue;
        }
        let (vd, is_export_decl) = match stmt {
            Statement::VariableDeclaration(vd) => (vd.as_ref(), false),
            Statement::ExportDeclaration(exp) => {
                if let Declaration::VariableDeclaration(vd) = &exp.declaration {
                    (vd.as_ref(), true)
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        if vd.declarations.len() != 1 {
            continue;
        }
        let d = &vd.declarations[0];
        let BindingPattern::BindingIdentifier(id) = &d.id else {
            continue;
        };
        let Some(init) = &d.init else {
            continue;
        };
        let Expression::CallExpression(call) = unwrap_parens(init) else {
            continue;
        };
        if match_solid_callee(&call.callee, bindings, &empty_scope) != Some(SolidPrimitive::Template)
        {
            continue;
        }
        let name = id.name.as_str().to_string();
        all_template_names.insert(name.clone());
        match extract_template_key(call) {
            Some(key) => {
                let is_exported = is_export_decl || exported_names.contains(&name);
                decls.push(TopLevelTemplateDecl {
                    name,
                    key,
                    decl_span: stmt_span,
                    init_span: span_to_byte(call.span),
                    is_exported,
                });
            }
            None => {
                fallbacks.push(SolidFallback {
                    span: span_to_byte(call.span),
                    code: "solid.template.dynamic_arg",
                    message: "Cannot deduplicate `template(...)` with dynamic arguments".to_string(),
                });
            }
        }
    }

    let mut canonical_by_key: FxHashMap<TemplateKey, String> = FxHashMap::default();
    let mut plans = Vec::new();

    for decl in decls {
        // Verify binding is never mutated anywhere in the module.
        let Some(refs) = collect_safe_ident_refs(&decl.name, &ctx.program.body, 0) else {
            continue;
        };
        if let Some(canonical_name) = canonical_by_key.get(&decl.key) {
            // Filter out any reference inside the duplicate's own declaration span.
            let external_refs: Vec<ByteSpan> = refs
                .into_iter()
                .filter(|r| r.end <= decl.decl_span.start || r.start >= decl.decl_span.end)
                .collect();
            plans.push(TemplateDedupPlan {
                key: decl.key,
                canonical_name: canonical_name.clone(),
                duplicate_name: decl.name,
                duplicate_decl_span: decl.decl_span,
                duplicate_init_span: decl.init_span,
                duplicate_is_exported: decl.is_exported,
                ref_spans: external_refs,
            });
        } else {
            canonical_by_key.insert(decl.key, decl.name);
        }
    }

    (all_template_names, plans)
}

/// Inspect a function/arrow body to verify it is safe to devirtualize as a local component
/// and classify whether it is proven non-tracking.
struct ComponentBodyChecker<'a, 'b> {
    bindings: &'b SolidBindings,
    template_names: &'b FxHashSet<String>,
    scope: ScopeStack<'a>,
    nested_fn_depth: usize,
    disqualified: bool,
    proven_non_tracking: bool,
}

impl<'a> Visit<'a> for ComponentBodyChecker<'a, '_> {
    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        self.disqualified = true;
    }
    fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
        self.disqualified = true;
    }
    fn visit_with_statement(&mut self, _: &oxc_ast::ast::WithStatement<'a>) {
        self.disqualified = true;
    }
    fn visit_import_expression(&mut self, _: &oxc_ast::ast::ImportExpression<'a>) {
        self.disqualified = true;
    }
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if matches!(name, "eval" | "Function" | "arguments") {
            self.disqualified = true;
            return;
        }
        if !self.scope.is_shadowed(name)
            && let Some(&prim) = self.bindings.local_to_primitive.get(name)
        {
            if prim.is_boundary_or_context() {
                self.disqualified = true;
            } else if prim.is_reactive_primitive() {
                self.proven_non_tracking = false;
            }
        }
    }
    fn visit_static_member_expression(&mut self, mem: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if mem.property.name.as_str() == "Provider" {
            self.disqualified = true;
        }
        walk::walk_static_member_expression(self, mem);
    }
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let m = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(m);
    }
    fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
        self.nested_fn_depth += 1;
        let m = self.scope.mark();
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
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(m);
        self.nested_fn_depth -= 1;
    }
    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.nested_fn_depth += 1;
        let m = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(m);
        self.nested_fn_depth -= 1;
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.nested_fn_depth == 0 {
            if let Some(prim) = match_solid_callee(&call.callee, self.bindings, &self.scope) {
                if prim.is_boundary_or_context() {
                    self.disqualified = true;
                } else if !is_non_tracking_solid_call(prim, call) {
                    self.proven_non_tracking = false;
                }
            } else if !is_known_non_tracking_call(&call.callee, self.template_names, &self.scope) {
                self.proven_non_tracking = false;
            }
        }
        walk::walk_call_expression(self, call);
    }
    fn visit_new_expression(&mut self, expr: &oxc_ast::ast::NewExpression<'a>) {
        if self.nested_fn_depth == 0 {
            self.proven_non_tracking = false;
        }
        walk::walk_new_expression(self, expr);
    }
}

fn is_non_tracking_solid_call(prim: SolidPrimitive, call: &CallExpression<'_>) -> bool {
    match prim {
        SolidPrimitive::Ssr
        | SolidPrimitive::SsrAttribute
        | SolidPrimitive::SsrElement
        | SolidPrimitive::Escape
        | SolidPrimitive::ClassList
        | SolidPrimitive::Style
        | SolidPrimitive::MergeProps
        | SolidPrimitive::SplitProps => true,
        SolidPrimitive::Insert => {
            // Only non-tracking if the 2nd arg is NOT a function/call/reactive expression.
            call.arguments
                .get(1)
                .and_then(|a| a.as_expression())
                .is_some_and(is_static_or_plain_prop_read)
        }
        _ => false,
    }
}

fn is_static_or_plain_prop_read(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        e if is_pure_constant_literal(e) => true,
        Expression::StaticMemberExpression(mem) => {
            matches!(unwrap_parens(&mem.object), Expression::Identifier(_))
        }
        _ => false,
    }
}

fn is_known_non_tracking_call(
    callee: &Expression<'_>,
    template_names: &FxHashSet<String>,
    scope: &ScopeStack<'_>,
) -> bool {
    match unwrap_parens(callee) {
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if !scope.is_shadowed(name) && template_names.contains(name) {
                return true;
            }
            matches!(name, "String" | "Number" | "Boolean")
        }
        Expression::StaticMemberExpression(mem) => {
            let method = mem.property.name.as_str();
            if let Expression::Identifier(obj) = unwrap_parens(&mem.object) {
                match obj.name.as_str() {
                    "Math" | "JSON" | "Number" | "Object" | "Array" => return true,
                    "document"
                        if matches!(
                            method,
                            "createElement"
                                | "createElementNS"
                                | "createTextNode"
                                | "createComment"
                                | "createDocumentFragment"
                                | "importNode"
                        ) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            matches!(
                method,
                "append"
                    | "appendChild"
                    | "setAttribute"
                    | "removeAttribute"
                    | "cloneNode"
                    | "add"
                    | "remove"
                    | "toggle"
                    | "setProperty"
                    | "removeProperty"
                    | "toString"
                    | "trim"
                    | "toLowerCase"
                    | "toUpperCase"
            )
        }
        _ => false,
    }
}

/// Analyze whether a component's single `props` identifier param only has non-escaping static
/// property reads (`props.title`, `props.count`), reusing `alloyc_mir::analyze_binding_in_stmts`.
fn analyze_scalar_props_in_body<'a>(
    param_name: &'a str,
    body: &'a FunctionBody<'a>,
) -> Option<ScalarPropsInfo> {
    let report = analyze_binding_in_stmts(
        param_name,
        &body.statements,
        EscapeOptions {
            forbid_closure_capture: true,
            ignore_before: 0,
        },
    );
    if report.escaped
        || report.mutated
        || !report.member_writes.is_empty()
        || !report.method_calls.is_empty()
    {
        return None;
    }
    let mut keys: Vec<String> = Vec::new();
    let mut reads: Vec<(ByteSpan, usize)> = Vec::new();
    for access in &report.member_reads {
        if access.optional {
            return None;
        }
        let AccessKey::Prop(k) = &access.key else {
            return None;
        };
        let idx = if let Some(pos) = keys.iter().position(|existing| existing == k) {
            pos
        } else {
            let pos = keys.len();
            keys.push(k.clone());
            pos
        };
        reads.push((span_to_byte(access.span), idx));
    }
    Some(ScalarPropsInfo {
        param_name: param_name.to_string(),
        keys,
        reads,
    })
}

/// Same non-escaping prop-read analysis for an expression-body arrow (`props => ssr(...)`).
fn analyze_scalar_props_in_expr<'a>(
    param_name: &'a str,
    expr: &'a Expression<'a>,
) -> Option<ScalarPropsInfo> {
    struct ExprPropReader<'a> {
        target: &'a str,
        scope: ScopeStack<'a>,
        closure_depth: usize,
        disqualified: bool,
        reads: Vec<(ByteSpan, String)>,
    }
    impl<'a> Visit<'a> for ExprPropReader<'a> {
        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
            self.closure_depth += 1;
            let m = self.scope.mark();
            if let Some(id) = &func.id {
                self.scope.push(id.name.as_str());
            }
            for p in &func.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_function(self, func, flags);
            self.scope.pop_to(m);
            self.closure_depth -= 1;
        }
        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            self.closure_depth += 1;
            let m = self.scope.mark();
            for p in &arrow.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.scope.pop_to(m);
            self.closure_depth -= 1;
        }
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            // Method call `props.foo()` disqualifies scalarization.
            if let Expression::StaticMemberExpression(mem) = unwrap_parens(&call.callee)
                && let Expression::Identifier(obj) = unwrap_parens(&mem.object)
                && obj.name.as_str() == self.target
                && !self.scope.is_shadowed(self.target)
            {
                self.disqualified = true;
                return;
            }
            walk::walk_call_expression(self, call);
        }
        fn visit_static_member_expression(
            &mut self,
            mem: &oxc_ast::ast::StaticMemberExpression<'a>,
        ) {
            if let Expression::Identifier(obj) = unwrap_parens(&mem.object)
                && obj.name.as_str() == self.target
                && !self.scope.is_shadowed(self.target)
            {
                if self.closure_depth > 0 || mem.optional {
                    self.disqualified = true;
                } else {
                    self.reads
                        .push((span_to_byte(mem.span), mem.property.name.as_str().to_string()));
                }
                return;
            }
            walk::walk_static_member_expression(self, mem);
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name.as_str() == self.target && !self.scope.is_shadowed(self.target) {
                self.disqualified = true;
            }
        }
    }

    let mut v = ExprPropReader {
        target: param_name,
        scope: ScopeStack::new(),
        closure_depth: 0,
        disqualified: false,
        reads: Vec::new(),
    };
    v.visit_expression(expr);
    if v.disqualified {
        return None;
    }
    let mut keys: Vec<String> = Vec::new();
    let mut reads: Vec<(ByteSpan, usize)> = Vec::new();
    for (sp, k) in v.reads {
        let idx = if let Some(pos) = keys.iter().position(|existing| existing == &k) {
            pos
        } else {
            let pos = keys.len();
            keys.push(k);
            pos
        };
        reads.push((sp, idx));
    }
    Some(ScalarPropsInfo {
        param_name: param_name.to_string(),
        keys,
        reads,
    })
}

fn extract_fn_single_return<'a>(body: &'a FunctionBody<'a>) -> Option<&'a Expression<'a>> {
    if body.statements.len() == 1
        && let Statement::ReturnStatement(ret) = &body.statements[0]
    {
        return ret.argument.as_ref();
    }
    None
}

fn collect_local_components<'a>(
    ctx: &AdapterContext<'a>,
    bindings: &SolidBindings,
    template_names: &FxHashSet<String>,
    exported_names: &FxHashSet<String>,
) -> FxHashMap<String, LocalComponentInfo<'a>> {
    let mut map = FxHashMap::default();

    for stmt in &ctx.program.body {
        let stmt_span = span_to_byte(stmt.span());
        if bindings.lib_stmt_spans.contains(&stmt_span) {
            continue;
        }
        enum Cand<'a> {
            FnDecl(&'a Function<'a>, bool),
            VarFn(&'a str, &'a Function<'a>, bool),
            VarArrow(&'a str, &'a oxc_ast::ast::ArrowFunctionExpression<'a>, bool),
        }
        let cand = match stmt {
            Statement::FunctionDeclaration(f) => Cand::FnDecl(f.as_ref(), false),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::FunctionDeclaration(f) => Cand::FnDecl(f.as_ref(), true),
                Declaration::VariableDeclaration(vd) if vd.declarations.len() == 1 => {
                    let d = &vd.declarations[0];
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        match unwrap_parens(init) {
                            Expression::FunctionExpression(f) => {
                                Cand::VarFn(id.name.as_str(), f.as_ref(), true)
                            }
                            Expression::ArrowFunctionExpression(a) => {
                                Cand::VarArrow(id.name.as_str(), a.as_ref(), true)
                            }
                            _ => continue,
                        }
                    } else {
                        continue;
                    }
                }
                _ => continue,
            },
            Statement::VariableDeclaration(vd) if vd.declarations.len() == 1 => {
                let d = &vd.declarations[0];
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                    match unwrap_parens(init) {
                        Expression::FunctionExpression(f) => {
                            Cand::VarFn(id.name.as_str(), f.as_ref(), false)
                        }
                        Expression::ArrowFunctionExpression(a) => {
                            Cand::VarArrow(id.name.as_str(), a.as_ref(), false)
                        }
                        _ => continue,
                    }
                } else {
                    continue;
                }
            }
            _ => continue,
        };

        match cand {
            Cand::FnDecl(f, is_exp_decl) => {
                let Some(id) = &f.id else { continue };
                let name = id.name.as_str();
                if f.r#async || f.generator || bindings.is_solid_binding(name) {
                    continue;
                }
                let Some(body) = &f.body else { continue };
                if let Some(info) = build_fn_component_info(
                    name,
                    stmt_span,
                    is_exp_decl || exported_names.contains(name),
                    &f.params,
                    body,
                    ctx,
                    bindings,
                    template_names,
                ) {
                    map.insert(name.to_string(), info);
                }
            }
            Cand::VarFn(name, f, is_exp_decl) => {
                if f.r#async || f.generator || bindings.is_solid_binding(name) {
                    continue;
                }
                let Some(body) = &f.body else { continue };
                if let Some(info) = build_fn_component_info(
                    name,
                    stmt_span,
                    is_exp_decl || exported_names.contains(name),
                    &f.params,
                    body,
                    ctx,
                    bindings,
                    template_names,
                ) {
                    map.insert(name.to_string(), info);
                }
            }
            Cand::VarArrow(name, arrow, is_exp_decl) => {
                if arrow.r#async || bindings.is_solid_binding(name) {
                    continue;
                }
                if let Some(info) = build_arrow_component_info(
                    name,
                    stmt_span,
                    is_exp_decl || exported_names.contains(name),
                    arrow,
                    ctx,
                    bindings,
                    template_names,
                ) {
                    map.insert(name.to_string(), info);
                }
            }
        }
    }

    map
}

#[allow(clippy::too_many_arguments)]
fn build_fn_component_info<'a>(
    name: &'a str,
    decl_span: ByteSpan,
    is_exported: bool,
    params: &'a oxc_ast::ast::FormalParameters<'a>,
    body: &'a FunctionBody<'a>,
    ctx: &AdapterContext<'a>,
    bindings: &SolidBindings,
    template_names: &FxHashSet<String>,
) -> Option<LocalComponentInfo<'a>> {
    // Reject mutated component bindings via shared `alloyc_mir::analyze_binding_in_stmts`.
    let report = analyze_binding_in_stmts(
        name,
        &ctx.program.body,
        EscapeOptions {
            forbid_closure_capture: false,
            ignore_before: 0,
        },
    );
    if report.mutated {
        return None;
    }

    let mut checker = ComponentBodyChecker {
        bindings,
        template_names,
        scope: ScopeStack::new(),
        nested_fn_depth: 0,
        disqualified: false,
        proven_non_tracking: true,
    };
    for p in &params.items {
        push_binding_names(&p.pattern, &mut checker.scope);
    }
    if let Some(r) = &params.rest {
        push_binding_names(&r.rest.argument, &mut checker.scope);
    }
    push_stmt_decl_names(&body.statements, &mut checker.scope);
    checker.visit_function_body(body);
    if checker.disqualified {
        return None;
    }

    let scalar_props = if params.items.len() == 1
        && params.rest.is_none()
        && let BindingPattern::BindingIdentifier(pid) = &params.items[0].pattern
    {
        analyze_scalar_props_in_body(pid.name.as_str(), body)
    } else {
        None
    };

    Some(LocalComponentInfo {
        decl_span,
        is_exported,
        param_count: params.items.len() + usize::from(params.rest.is_some()),
        params_span: Some(span_to_byte(params.span)),
        scalar_props,
        is_proven_non_tracking: checker.proven_non_tracking,
        single_return_expr: extract_fn_single_return(body),
    })
}

fn build_arrow_component_info<'a>(
    name: &'a str,
    decl_span: ByteSpan,
    is_exported: bool,
    arrow: &'a oxc_ast::ast::ArrowFunctionExpression<'a>,
    ctx: &AdapterContext<'a>,
    bindings: &SolidBindings,
    template_names: &FxHashSet<String>,
) -> Option<LocalComponentInfo<'a>> {
    let report = analyze_binding_in_stmts(
        name,
        &ctx.program.body,
        EscapeOptions {
            forbid_closure_capture: false,
            ignore_before: 0,
        },
    );
    if report.mutated {
        return None;
    }

    let mut checker = ComponentBodyChecker {
        bindings,
        template_names,
        scope: ScopeStack::new(),
        nested_fn_depth: 0,
        disqualified: false,
        proven_non_tracking: true,
    };
    for p in &arrow.params.items {
        push_binding_names(&p.pattern, &mut checker.scope);
    }
    if let Some(r) = &arrow.params.rest {
        push_binding_names(&r.rest.argument, &mut checker.scope);
    }
    match &arrow.body {
        ArrowFunctionBody::FunctionBody(fb) => {
            push_stmt_decl_names(&fb.statements, &mut checker.scope);
            checker.visit_function_body(fb);
        }
        other => {
            if let Some(expr) = other.as_expression() {
                checker.visit_expression(expr);
            }
        }
    }
    if checker.disqualified {
        return None;
    }

    let (scalar_props, single_return_expr) = match &arrow.body {
        ArrowFunctionBody::FunctionBody(fb) => {
            let sp = if arrow.params.items.len() == 1
                && arrow.params.rest.is_none()
                && let BindingPattern::BindingIdentifier(pid) = &arrow.params.items[0].pattern
            {
                analyze_scalar_props_in_body(pid.name.as_str(), fb)
            } else {
                None
            };
            (sp, extract_fn_single_return(fb))
        }
        other => {
            let expr = other.as_expression();
            let sp = if arrow.params.items.len() == 1
                && arrow.params.rest.is_none()
                && let BindingPattern::BindingIdentifier(pid) = &arrow.params.items[0].pattern
                && let Some(e) = expr
            {
                analyze_scalar_props_in_expr(pid.name.as_str(), e)
            } else {
                None
            };
            (sp, expr)
        }
    };

    Some(LocalComponentInfo {
        decl_span,
        is_exported,
        param_count: arrow.params.items.len() + usize::from(arrow.params.rest.is_some()),
        params_span: Some(span_to_byte(arrow.params.span)),
        scalar_props,
        is_proven_non_tracking: checker.proven_non_tracking,
        single_return_expr,
    })
}

/// Static prop substitution environment used when folding single-return pure SSR components.
struct StaticPropEnv<'a> {
    param_name: &'a str,
    values: FxHashMap<String, StaticValue>,
}

/// Evaluate an expression into a compile-time `StaticValue` (supporting `escape(...)`,
/// `ssrAttribute(...)`, and substituted `props.key` reads).
fn try_eval_static_value_with_env(
    expr: &Expression<'_>,
    bindings: &SolidBindings,
    scope: &ScopeStack<'_>,
    prop_env: Option<&StaticPropEnv<'_>>,
) -> Option<StaticValue> {
    let u = unwrap_parens(expr);
    if let Some(v) = try_extract_static_value(u) {
        return Some(v);
    }
    // Substituted `props.foo` inside a pure SSR component body.
    if let Some(env) = prop_env
        && let Expression::StaticMemberExpression(mem) = u
        && !mem.optional
        && let Expression::Identifier(obj) = unwrap_parens(&mem.object)
        && obj.name.as_str() == env.param_name
        && !scope.is_shadowed(env.param_name)
    {
        return Some(
            env.values
                .get(mem.property.name.as_str())
                .cloned()
                .unwrap_or(StaticValue::Undefined),
        );
    }
    if let Expression::CallExpression(call) = u {
        let prim = match_solid_callee(&call.callee, bindings, scope)?;
        match prim {
            SolidPrimitive::Escape => {
                let first = call.arguments.first()?.as_expression()?;
                let val = try_eval_static_value_with_env(first, bindings, scope, prop_env)?;
                let attr = match call.arguments.get(1) {
                    None => false,
                    Some(a) => try_eval_static_value_with_env(
                        a.as_expression()?,
                        bindings,
                        scope,
                        prop_env,
                    )?
                    .is_truthy(),
                };
                return Some(eval_solid_escape(&val, attr));
            }
            SolidPrimitive::SsrAttribute => {
                let key_expr = call.arguments.first()?.as_expression()?;
                let StaticValue::String(key) =
                    try_eval_static_value_with_env(key_expr, bindings, scope, prop_env)?
                else {
                    return None;
                };
                let val_expr = call.arguments.get(1)?.as_expression()?;
                let val = try_eval_static_value_with_env(val_expr, bindings, scope, prop_env)?;
                let is_bool = match call.arguments.get(2) {
                    None => false,
                    Some(a) => try_eval_static_value_with_env(
                        a.as_expression()?,
                        bindings,
                        scope,
                        prop_env,
                    )?
                    .is_truthy(),
                };
                return eval_ssr_attribute(&key, &val, is_bool).map(StaticValue::String);
            }
            _ => {}
        }
    }
    None
}

/// Evaluate a Solid SSR node expression (string, number, null/bool, `escape(...)`,
/// `ssrAttribute(...)`, `ssr(...)`, `ssrElement(...)`, `{ t: "..." }`, pure static
/// `createComponent(Comp, staticProps)`, or static array of SSR nodes) into its exact HTML string.
#[allow(clippy::too_many_arguments)]
fn try_eval_static_ssr_node<'a>(
    expr: &Expression<'a>,
    source: &str,
    bindings: &SolidBindings,
    local_components: &FxHashMap<String, LocalComponentInfo<'a>>,
    scope: &ScopeStack<'_>,
    prop_env: Option<&StaticPropEnv<'_>>,
    depth: u8,
    inlined_comps_out: &mut Vec<String>,
) -> Option<String> {
    if depth == 0 {
        return None;
    }
    let u = unwrap_parens(expr);

    if let Some(val) = try_eval_static_value_with_env(u, bindings, scope, prop_env) {
        return val.to_ssr_string();
    }

    // Plain `{ t: "..." }` SSR node literal.
    if let Expression::ObjectExpression(obj) = u
        && obj.properties.len() == 1
        && let ObjectPropertyKind::ObjectProperty(p) = &obj.properties[0]
        && get_prop_key_name(&p.key).as_deref() == Some("t")
        && let Some(StaticValue::String(s)) =
            try_eval_static_value_with_env(&p.value, bindings, scope, prop_env)
    {
        return Some(s);
    }

    // Static array of SSR nodes: `[node1, node2, ...]`.
    if let Expression::ArrayExpression(arr) = u {
        let mut joined = String::new();
        for el in &arr.elements {
            let e = el.as_expression()?;
            let piece = try_eval_static_ssr_node(
                e,
                source,
                bindings,
                local_components,
                scope,
                prop_env,
                depth - 1,
                inlined_comps_out,
            )?;
            joined.push_str(&piece);
        }
        return Some(joined);
    }

    // Static template literal with static expressions.
    if let Expression::TemplateLiteral(tpl) = u {
        let mut out = String::new();
        for (i, q) in tpl.quasis.iter().enumerate() {
            out.push_str(q.value.cooked.as_ref()?.as_str()?);
            if let Some(e) = tpl.expressions.get(i) {
                let piece = try_eval_static_ssr_node(
                    e,
                    source,
                    bindings,
                    local_components,
                    scope,
                    prop_env,
                    depth - 1,
                    inlined_comps_out,
                )?;
                out.push_str(&piece);
            }
        }
        return Some(out);
    }

    // Nested Solid SSR / component call.
    if let Expression::CallExpression(call) = u {
        let prim = match_solid_callee(&call.callee, bindings, scope)?;
        match prim {
            SolidPrimitive::Ssr => {
                let (chunks, args) = extract_ssr_call_parts(
                    call,
                    source,
                    bindings,
                    local_components,
                    scope,
                    prop_env,
                    depth - 1,
                    inlined_comps_out,
                )?;
                match fold_ssr_chunks(&chunks, &args) {
                    SsrFoldOutcome::FullStatic(html) => return Some(html),
                    _ => return None,
                }
            }
            SolidPrimitive::SsrElement => {
                return try_eval_ssr_element_call(
                    call,
                    source,
                    bindings,
                    local_components,
                    scope,
                    prop_env,
                    depth - 1,
                    inlined_comps_out,
                );
            }
            SolidPrimitive::CreateComponent => {
                let comp_arg = call.arguments.first()?.as_expression()?;
                let Expression::Identifier(comp_id) = unwrap_parens(comp_arg) else {
                    return None;
                };
                let comp_name = comp_id.name.as_str();
                if scope.is_shadowed(comp_name) {
                    return None;
                }
                let comp = local_components.get(comp_name)?;
                if !comp.is_proven_non_tracking {
                    return None;
                }
                let ret_expr = comp.single_return_expr?;
                let entries = match call.arguments.get(1) {
                    None => Vec::new(),
                    Some(a) => {
                        let e = a.as_expression()?;
                        if is_undefined_expr(e) {
                            Vec::new()
                        } else {
                            try_extract_static_prop_entries(e, source, bindings, scope).ok()?
                        }
                    }
                };
                let nested_env = if let Some(sp) = &comp.scalar_props {
                    let mut values = FxHashMap::default();
                    for entry in &entries {
                        let v = entry.static_value.clone()?;
                        values.insert(entry.key.clone(), v);
                    }
                    Some(StaticPropEnv {
                        param_name: &sp.param_name,
                        values,
                    })
                } else if comp.param_count == 0 {
                    None
                } else {
                    return None;
                };
                let comp_scope = ScopeStack::new();
                let html = try_eval_static_ssr_node(
                    ret_expr,
                    source,
                    bindings,
                    local_components,
                    &comp_scope,
                    nested_env.as_ref(),
                    depth - 1,
                    inlined_comps_out,
                )?;
                inlined_comps_out.push(comp_name.to_string());
                return Some(html);
            }
            _ => {}
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn extract_ssr_call_parts<'a>(
    call: &CallExpression<'a>,
    source: &str,
    bindings: &SolidBindings,
    local_components: &FxHashMap<String, LocalComponentInfo<'a>>,
    scope: &ScopeStack<'_>,
    prop_env: Option<&StaticPropEnv<'_>>,
    depth: u8,
    inlined_comps_out: &mut Vec<String>,
) -> Option<(Vec<String>, Vec<SsrArgIr>)> {
    let first = call.arguments.first()?.as_expression()?;
    let chunks: Vec<String> = match unwrap_parens(first) {
        Expression::ArrayExpression(arr) => {
            let mut out = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                let e = el.as_expression()?;
                out.push(get_static_string(e)?);
            }
            out
        }
        other => vec![get_static_string(other)?],
    };

    let mut args = Vec::with_capacity(call.arguments.len().saturating_sub(1));
    for arg in &call.arguments[1..] {
        let expr = arg.as_expression()?;
        if let Some(static_html) = try_eval_static_ssr_node(
            expr,
            source,
            bindings,
            local_components,
            scope,
            prop_env,
            depth,
            inlined_comps_out,
        ) {
            args.push(SsrArgIr::Static(static_html));
        } else {
            args.push(SsrArgIr::Dynamic(slice_span(source, expr.span()).to_string()));
        }
    }
    Some((chunks, args))
}

#[allow(clippy::too_many_arguments)]
fn try_eval_ssr_element_call<'a>(
    call: &CallExpression<'a>,
    source: &str,
    bindings: &SolidBindings,
    local_components: &FxHashMap<String, LocalComponentInfo<'a>>,
    scope: &ScopeStack<'_>,
    prop_env: Option<&StaticPropEnv<'_>>,
    depth: u8,
    inlined_comps_out: &mut Vec<String>,
) -> Option<String> {
    // ssrElement(tag, props, children, needsId)
    let tag_expr = call.arguments.first()?.as_expression()?;
    let StaticValue::String(tag) =
        try_eval_static_value_with_env(tag_expr, bindings, scope, prop_env)?
    else {
        return None;
    };

    // 4th arg `needsId`: must be absent or falsy (hydration keys cannot be folded away!).
    if let Some(needs_id_arg) = call.arguments.get(3) {
        let needs_id = try_eval_static_value_with_env(
            needs_id_arg.as_expression()?,
            bindings,
            scope,
            prop_env,
        )?;
        if needs_id.is_truthy() {
            return None;
        }
    }

    // 2nd arg `props`
    let props_vec: Option<Vec<(String, StaticValue)>> = match call.arguments.get(1) {
        None => None,
        Some(a) => {
            let e = a.as_expression()?;
            if is_null_expr(e) || is_undefined_expr(e) {
                None
            } else {
                let entries = try_extract_static_prop_entries(e, source, bindings, scope).ok()?;
                let mut pairs = Vec::with_capacity(entries.len());
                for entry in entries {
                    let val = entry.static_value?;
                    pairs.push((entry.key, val));
                }
                Some(pairs)
            }
        }
    };

    // 3rd arg `children`
    let children_html: Option<String> = match call.arguments.get(2) {
        None => None,
        Some(a) => {
            let e = a.as_expression()?;
            if is_undefined_expr(e) {
                None
            } else {
                Some(try_eval_static_ssr_node(
                    e,
                    source,
                    bindings,
                    local_components,
                    scope,
                    prop_env,
                    depth,
                    inlined_comps_out,
                )?)
            }
        }
    };

    eval_ssr_element(&tag, props_vec.as_deref(), children_html.as_deref()).ok()
}

/// Recorded candidate for component prop-object scalarization.
#[derive(Debug, Clone)]
struct ScalarizableCallRecord {
    opt_site_idx: usize,
    comp_name: String,
    entries: Vec<StaticPropEntry>,
}

/// Main AST visitor analyzing SolidJS optimization sites top-down while preventing overlaps.
struct SolidSiteAnalyzer<'a, 'b> {
    source: &'a str,
    bindings: &'b SolidBindings,
    local_components: &'b FxHashMap<String, LocalComponentInfo<'a>>,
    scope: ScopeStack<'a>,
    in_statement_pos: bool,
    needs_object_parens: bool,
    tracking_depth: usize,
    opt_sites: Vec<SolidOptSite>,
    fallbacks: Vec<SolidFallback>,
    scalar_calls: Vec<ScalarizableCallRecord>,
    inlined_comps: FxHashSet<String>,
}

impl<'a> SolidSiteAnalyzer<'a, '_> {
    fn visit_expr_in_ctx(&mut self, expr: &Expression<'a>, in_stmt: bool, needs_obj_parens: bool) {
        let prev_stmt = self.in_statement_pos;
        let prev_parens = self.needs_object_parens;
        self.in_statement_pos = in_stmt;
        self.needs_object_parens = needs_obj_parens;
        self.visit_expression(expr);
        self.in_statement_pos = prev_stmt;
        self.needs_object_parens = prev_parens;
    }

    fn try_optimize_call(&mut self, call: &CallExpression<'a>) -> bool {
        let Some(prim) = match_solid_callee(&call.callee, self.bindings, &self.scope) else {
            return false;
        };
        let call_span = span_to_byte(call.span);
        match prim {
            SolidPrimitive::RenderToString => self.try_opt_render_to_string(call, call_span),
            SolidPrimitive::Ssr => self.try_opt_ssr(call, call_span),
            SolidPrimitive::SsrElement => self.try_opt_ssr_element(call, call_span),
            SolidPrimitive::Escape => self.try_opt_escape(call, call_span),
            SolidPrimitive::SsrAttribute => self.try_opt_ssr_attribute(call, call_span),
            SolidPrimitive::MergeProps => self.try_opt_merge_props(call, call_span),
            SolidPrimitive::SplitProps => self.try_opt_split_props(call, call_span),
            SolidPrimitive::CreateComponent => self.try_opt_create_component(call, call_span),
            SolidPrimitive::Insert => self.try_opt_insert(call, call_span),
            SolidPrimitive::ClassList => self.try_opt_class_list(call, call_span),
            SolidPrimitive::Style => self.try_opt_style(call, call_span),
            _ => false,
        }
    }

    fn try_opt_render_to_string(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        // Must have no options arg (hydration renderId/nonce must stay at runtime).
        if call.arguments.is_empty()
            || call.arguments.len() > 2
            || call
                .arguments
                .get(1)
                .is_some_and(|a| a.as_expression().is_none_or(|e| !is_undefined_expr(e)))
        {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.render_to_string.fallback",
                message: "Cannot statically fold `renderToString` with runtime options".to_string(),
            });
            return false;
        }
        let Some(fn_expr) = call.arguments[0].as_expression() else {
            return false;
        };
        let body_expr = match unwrap_parens(fn_expr) {
            Expression::ArrowFunctionExpression(a) if !a.r#async && a.params.items.is_empty() => {
                match &a.body {
                    ArrowFunctionBody::FunctionBody(fb) => extract_fn_single_return(fb),
                    other => other.as_expression(),
                }
            }
            Expression::FunctionExpression(f)
                if !f.r#async && !f.generator && f.params.items.is_empty() =>
            {
                f.body.as_deref().and_then(extract_fn_single_return)
            }
            _ => None,
        };
        let Some(ret_expr) = body_expr else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.render_to_string.fallback",
                message: "Cannot statically fold `renderToString` with non-pure callback body"
                    .to_string(),
            });
            return false;
        };
        let mut inlined = Vec::new();
        if let Some(html) = try_eval_static_ssr_node(
            ret_expr,
            self.source,
            self.bindings,
            self.local_components,
            &self.scope,
            None,
            8,
            &mut inlined,
        ) {
            self.inlined_comps.extend(inlined);
            self.opt_sites.push(SolidOptSite {
                span,
                kind: SolidOptKind::StaticLiteral(StaticValue::String(html)),
                diag_code: "solid.render_to_string.compiled",
                diag_message: "Statically folded `renderToString(...)` into pre-escaped string literal"
                    .to_string(),
            });
            return true;
        }
        self.fallbacks.push(SolidFallback {
            span,
            code: "solid.render_to_string.fallback",
            message: "Cannot statically fold `renderToString` containing dynamic SSR expressions"
                .to_string(),
        });
        false
    }

    fn try_opt_ssr(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        let mut inlined = Vec::new();
        let Some((chunks, args)) = extract_ssr_call_parts(
            call,
            self.source,
            self.bindings,
            self.local_components,
            &self.scope,
            None,
            8,
            &mut inlined,
        ) else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.ssr.dynamic_template",
                message: "Cannot fold `ssr(...)` with non-static template chunks or spread args"
                    .to_string(),
            });
            return false;
        };

        match fold_ssr_chunks(&chunks, &args) {
            SsrFoldOutcome::FullStatic(html) => {
                self.inlined_comps.extend(inlined);
                self.opt_sites.push(SolidOptSite {
                    span,
                    kind: SolidOptKind::Ssr(SsrLowering::FullStatic {
                        html,
                        needs_parens: self.needs_object_parens,
                    }),
                    diag_code: "solid.ssr.compiled",
                    diag_message: "Statically fused `ssr(...)` into constant SSR chunk".to_string(),
                });
                true
            }
            SsrFoldOutcome::PartialFused {
                chunks: new_chunks,
                dynamic_args,
                fused_count,
            } => {
                self.inlined_comps.extend(inlined);
                let callee_src = slice_span(self.source, call.callee.span()).to_string();
                self.opt_sites.push(SolidOptSite {
                    span,
                    kind: SolidOptKind::Ssr(SsrLowering::PartialFused {
                        callee_src,
                        chunks: new_chunks,
                        dynamic_args_src: dynamic_args,
                    }),
                    diag_code: "solid.ssr.partial_fused",
                    diag_message: format!(
                        "Fused {fused_count} static SSR hole(s) into adjacent template chunks"
                    ),
                });
                true
            }
            SsrFoldOutcome::Unchanged => {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.ssr.dynamic_hole",
                    message: "All `ssr(...)` holes are dynamic; left runtime call intact"
                        .to_string(),
                });
                false
            }
        }
    }

    fn try_opt_ssr_element(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        let mut inlined = Vec::new();
        if let Some(html) = try_eval_ssr_element_call(
            call,
            self.source,
            self.bindings,
            self.local_components,
            &self.scope,
            None,
            8,
            &mut inlined,
        ) {
            self.inlined_comps.extend(inlined);
            self.opt_sites.push(SolidOptSite {
                span,
                kind: SolidOptKind::Ssr(SsrLowering::FullStatic {
                    html,
                    needs_parens: self.needs_object_parens,
                }),
                diag_code: "solid.ssr_element.compiled",
                diag_message: "Statically folded `ssrElement(...)` into constant SSR chunk"
                    .to_string(),
            });
            return true;
        }
        self.fallbacks.push(SolidFallback {
            span,
            code: "solid.ssr_element.fallback",
            message: "Cannot statically fold `ssrElement(...)` with dynamic tag, props, or hydration ID"
                .to_string(),
        });
        false
    }

    fn try_opt_escape(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        if let Some(first) = call.arguments.first().and_then(|a| a.as_expression())
            && let Some(val) =
                try_eval_static_value_with_env(first, self.bindings, &self.scope, None)
        {
            let attr = match call.arguments.get(1) {
                None => Some(false),
                Some(a) => a
                    .as_expression()
                    .and_then(|e| {
                        try_eval_static_value_with_env(e, self.bindings, &self.scope, None)
                    })
                    .map(|v| v.is_truthy()),
            };
            if let Some(is_attr) = attr {
                let escaped = eval_solid_escape(&val, is_attr);
                self.opt_sites.push(SolidOptSite {
                    span,
                    kind: SolidOptKind::StaticLiteral(escaped),
                    diag_code: "solid.escape.compiled",
                    diag_message: "Evaluated constant `escape(...)` at compile time".to_string(),
                });
                return true;
            }
        }
        self.fallbacks.push(SolidFallback {
            span,
            code: "solid.escape.fallback",
            message: "Cannot statically fold `escape(...)` with dynamic argument".to_string(),
        });
        false
    }

    fn try_opt_ssr_attribute(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        if call.arguments.len() >= 2
            && let Some(k_expr) = call.arguments[0].as_expression()
            && let Some(StaticValue::String(key)) =
                try_eval_static_value_with_env(k_expr, self.bindings, &self.scope, None)
            && let Some(v_expr) = call.arguments[1].as_expression()
            && let Some(val) =
                try_eval_static_value_with_env(v_expr, self.bindings, &self.scope, None)
        {
            let is_bool = match call.arguments.get(2) {
                None => Some(false),
                Some(a) => a
                    .as_expression()
                    .and_then(|e| {
                        try_eval_static_value_with_env(e, self.bindings, &self.scope, None)
                    })
                    .map(|v| v.is_truthy()),
            };
            if let Some(b) = is_bool
                && let Some(attr_str) = eval_ssr_attribute(&key, &val, b)
            {
                self.opt_sites.push(SolidOptSite {
                    span,
                    kind: SolidOptKind::StaticLiteral(StaticValue::String(attr_str)),
                    diag_code: "solid.ssr_attribute.compiled",
                    diag_message: format!(
                        "Evaluated constant `ssrAttribute(\"{key}\", ...)` at compile time"
                    ),
                });
                return true;
            }
        }
        self.fallbacks.push(SolidFallback {
            span,
            code: "solid.ssr_attribute.fallback",
            message: "Cannot statically fold `ssrAttribute(...)` with dynamic arguments"
                .to_string(),
        });
        false
    }

    fn try_opt_merge_props(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        match try_eval_merge_props_call(call, self.source, self.bindings, &self.scope) {
            Ok(entries) => {
                self.opt_sites.push(SolidOptSite {
                    span,
                    kind: SolidOptKind::MergeProps(MergePropsLowering {
                        entries,
                        needs_parens: self.needs_object_parens,
                    }),
                    diag_code: "solid.merge_props.compiled",
                    diag_message: "Folded static `mergeProps(...)` into plain object literal"
                        .to_string(),
                });
                true
            }
            Err(reason) => {
                let msg = match reason {
                    PropExtractReject::ReactiveGetter => {
                        "Preserved `mergeProps(...)` containing reactive getter property"
                    }
                    PropExtractReject::SpreadProp => {
                        "Preserved `mergeProps(...)` containing spread argument or property"
                    }
                    PropExtractReject::DynamicProp => {
                        "Preserved `mergeProps(...)` with dynamic source or reactive prop"
                    }
                };
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.merge_props.fallback",
                    message: msg.to_string(),
                });
                false
            }
        }
    }

    fn try_opt_split_props(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        if call.arguments.len() < 2 {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.split_props.fallback",
                message: "Cannot fold `splitProps` without source and key list".to_string(),
            });
            return false;
        }
        let Some(src_expr) = call.arguments[0].as_expression() else {
            return false;
        };
        let Ok(source_entries) =
            try_extract_static_prop_entries(src_expr, self.source, self.bindings, &self.scope)
        else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.split_props.fallback",
                message: "Preserved `splitProps(...)` with dynamic, spread, or reactive source"
                    .to_string(),
            });
            return false;
        };

        let mut key_groups: Vec<Vec<String>> = Vec::with_capacity(call.arguments.len() - 1);
        for arg in &call.arguments[1..] {
            let Some(Expression::ArrayExpression(arr)) = arg.as_expression().map(unwrap_parens)
            else {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.split_props.fallback",
                    message: "Preserved `splitProps(...)` with dynamic key list".to_string(),
                });
                return false;
            };
            let mut group = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                let Some(k) = el.as_expression().and_then(get_static_string) else {
                    self.fallbacks.push(SolidFallback {
                        span,
                        code: "solid.split_props.fallback",
                        message: "Preserved `splitProps(...)` with non-static key entry"
                            .to_string(),
                    });
                    return false;
                };
                group.push(k);
            }
            key_groups.push(group);
        }

        let groups = split_static_props(&source_entries, &key_groups);
        self.opt_sites.push(SolidOptSite {
            span,
            kind: SolidOptKind::SplitProps(SplitPropsLowering { groups }),
            diag_code: "solid.split_props.compiled",
            diag_message: "Folded static `splitProps(...)` into tuple of plain object literals"
                .to_string(),
        });
        true
    }

    fn try_opt_create_component(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        let Some(comp_arg) = call.arguments.first().and_then(|a| a.as_expression()) else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.create_component.dynamic_component",
                message: "Cannot devirtualize `createComponent` with missing or spread callee"
                    .to_string(),
            });
            return false;
        };
        let Expression::Identifier(comp_id) = unwrap_parens(comp_arg) else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.create_component.dynamic_component",
                message: "Cannot devirtualize `createComponent` with dynamic component expression"
                    .to_string(),
            });
            return false;
        };
        let comp_name = comp_id.name.as_str();
        if self.scope.is_shadowed(comp_name) {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.create_component.dynamic_component",
                message: format!(
                    "Cannot devirtualize `createComponent({comp_name}, ...)` because `{comp_name}` is locally shadowed"
                ),
            });
            return false;
        }
        let Some(comp) = self.local_components.get(comp_name) else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.create_component.dynamic_component",
                message: format!(
                    "Cannot devirtualize `createComponent({comp_name}, ...)`: not a pure local function component"
                ),
            });
            return false;
        };

        // Validate props argument: must be absent/undefined or a static plain object without
        // reactive getters or spreads.
        let entries = match call.arguments.get(1) {
            None => Vec::new(),
            Some(arg) => {
                let Some(expr) = arg.as_expression() else {
                    self.fallbacks.push(SolidFallback {
                        span,
                        code: "solid.create_component.spread_props",
                        message: "Cannot devirtualize `createComponent` with spread props argument"
                            .to_string(),
                    });
                    return false;
                };
                if is_undefined_expr(expr) {
                    Vec::new()
                } else {
                    match try_extract_static_prop_entries(
                        expr,
                        self.source,
                        self.bindings,
                        &self.scope,
                    ) {
                        Ok(es) => es,
                        Err(PropExtractReject::ReactiveGetter) => {
                            self.fallbacks.push(SolidFallback {
                                span,
                                code: "solid.create_component.reactive_getter",
                                message: format!(
                                    "Preserved `createComponent({comp_name}, ...)` with reactive getter prop"
                                ),
                            });
                            return false;
                        }
                        Err(PropExtractReject::SpreadProp) => {
                            self.fallbacks.push(SolidFallback {
                                span,
                                code: "solid.create_component.spread_props",
                                message: format!(
                                    "Preserved `createComponent({comp_name}, ...)` with spread props"
                                ),
                            });
                            return false;
                        }
                        Err(PropExtractReject::DynamicProp) => {
                            self.fallbacks.push(SolidFallback {
                                span,
                                code: "solid.create_component.dynamic_props",
                                message: format!(
                                    "Preserved `createComponent({comp_name}, ...)` with dynamic or reactive prop value"
                                ),
                            });
                            return false;
                        }
                    }
                }
            }
        };

        // Tier 1: Proven non-tracking single-return pure SSR component -> inline directly!
        if comp.is_proven_non_tracking
            && let Some(ret_expr) = comp.single_return_expr
        {
            let nested_env = if let Some(sp) = &comp.scalar_props {
                let mut values = FxHashMap::default();
                let mut all_static = true;
                for entry in &entries {
                    if let Some(v) = &entry.static_value {
                        values.insert(entry.key.clone(), v.clone());
                    } else {
                        all_static = false;
                        break;
                    }
                }
                if all_static {
                    Some(StaticPropEnv {
                        param_name: &sp.param_name,
                        values,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            if nested_env.is_some() || comp.param_count == 0 {
                let comp_scope = ScopeStack::new();
                let mut inlined = Vec::new();
                if let Some(html) = try_eval_static_ssr_node(
                    ret_expr,
                    self.source,
                    self.bindings,
                    self.local_components,
                    &comp_scope,
                    nested_env.as_ref(),
                    7,
                    &mut inlined,
                ) {
                    self.inlined_comps.insert(comp_name.to_string());
                    self.inlined_comps.extend(inlined);
                    self.opt_sites.push(SolidOptSite {
                        span,
                        kind: SolidOptKind::CreateComponent(
                            ComponentDevirtLowering::InlinedStaticSsr {
                                html,
                                needs_parens: self.needs_object_parens,
                            },
                        ),
                        diag_code: "solid.create_component.ssr_inlined",
                        diag_message: format!(
                            "Inlined pure SSR component `{comp_name}` directly into static SSR chunk"
                        ),
                    });
                    return true;
                }
            }
        }

        // Tier 2: Proven non-tracking component -> direct call `Comp(...)` (no `untrack` needed!).
        if comp.is_proven_non_tracking {
            let args_src = if comp.param_count == 0 {
                String::new()
            } else {
                emit_object_literal(&entries, false)
            };
            let site_idx = self.opt_sites.len();
            self.opt_sites.push(SolidOptSite {
                span,
                kind: SolidOptKind::CreateComponent(ComponentDevirtLowering::DirectCall {
                    callee_name: comp_name.to_string(),
                    args_src,
                }),
                diag_code: "solid.create_component.devirtualized",
                diag_message: format!(
                    "Devirtualized pure non-tracking `createComponent({comp_name}, ...)` into direct call"
                ),
            });
            if !comp.is_exported
                && comp
                    .scalar_props
                    .as_ref()
                    .is_some_and(|sp| !sp.keys.is_empty())
            {
                self.scalar_calls.push(ScalarizableCallRecord {
                    opt_site_idx: site_idx,
                    comp_name: comp_name.to_string(),
                    entries,
                });
            }
            return true;
        }

        // Tier 3: Component may read signals -> preserve Solid's reactive tracking boundary via
        // `untrack(() => Comp(props))` if `untrack` is in scope, otherwise bail out cleanly!
        if let Some(untrack_name) = self.bindings.first_local(SolidPrimitive::Untrack)
            && !self.scope.is_shadowed(untrack_name)
        {
            let props_src = if comp.param_count == 0 {
                String::new()
            } else {
                emit_object_literal(&entries, false)
            };
            self.opt_sites.push(SolidOptSite {
                span,
                kind: SolidOptKind::CreateComponent(ComponentDevirtLowering::UntrackedCall {
                    untrack_callee: untrack_name.to_string(),
                    callee_name: comp_name.to_string(),
                    props_src,
                }),
                diag_code: "solid.create_component.untracked",
                diag_message: format!(
                    "Devirtualized `createComponent({comp_name}, ...)` into `untrack(() => {comp_name}(...))`"
                ),
            });
            return true;
        }

        self.fallbacks.push(SolidFallback {
            span,
            code: "solid.create_component.tracking_boundary",
            message: format!(
                "Preserved `createComponent({comp_name}, ...)`: component may read signals and `untrack` is not in scope"
            ),
        });
        false
    }

    fn try_opt_insert(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        // `insert(parent, value)` or `insert(parent, value, marker)` (4th arg `initial` bails out).
        if call.arguments.len() < 2 || call.arguments.len() > 3 {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.insert.fallback",
                message: "Preserved `insert(...)` with initial value or unexpected arity"
                    .to_string(),
            });
            return false;
        }
        let (Some(parent_expr), Some(val_expr)) = (
            call.arguments[0].as_expression(),
            call.arguments[1].as_expression(),
        ) else {
            return false;
        };

        // ONLY fold pure static string or finite number primitives — NEVER reactive thunks,
        // signals, arrays, or DOM nodes!
        let static_text = match try_extract_static_value(val_expr) {
            Some(StaticValue::String(s)) => s,
            Some(StaticValue::Number(n)) => match format_js_number(n) {
                Some(s) => s,
                None => {
                    self.fallbacks.push(SolidFallback {
                        span,
                        code: "solid.insert.fallback",
                        message: "Preserved `insert(...)` with non-finite number".to_string(),
                    });
                    return false;
                }
            },
            _ => {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.insert.fallback",
                    message: "Preserved `insert(...)` with reactive thunk, signal, or non-primitive value"
                        .to_string(),
                });
                return false;
            }
        };

        let parent_src = slice_span(self.source, parent_expr.span()).to_string();
        match call.arguments.get(2) {
            None => {
                self.opt_sites.push(SolidOptSite {
                    span,
                    kind: SolidOptKind::Insert(InsertLowering::TextContent {
                        parent_src,
                        value: static_text,
                        in_statement_pos: self.in_statement_pos,
                    }),
                    diag_code: "solid.insert.text_content",
                    diag_message:
                        "Lowered static `insert(parent, primitive)` to direct `parent.textContent = ...`"
                            .to_string(),
                });
                true
            }
            Some(marker_arg) => {
                let Some(marker_expr) = marker_arg.as_expression() else {
                    return false;
                };
                if is_undefined_expr(marker_expr) {
                    self.opt_sites.push(SolidOptSite {
                        span,
                        kind: SolidOptKind::Insert(InsertLowering::TextContent {
                            parent_src,
                            value: static_text,
                            in_statement_pos: self.in_statement_pos,
                        }),
                        diag_code: "solid.insert.text_content",
                        diag_message:
                            "Lowered static `insert(parent, primitive, undefined)` to direct `parent.textContent = ...`"
                                .to_string(),
                    });
                    true
                } else if is_null_expr(marker_expr) && self.in_statement_pos {
                    self.opt_sites.push(SolidOptSite {
                        span,
                        kind: SolidOptKind::Insert(InsertLowering::Append {
                            parent_src,
                            value: static_text,
                        }),
                        diag_code: "solid.insert.append",
                        diag_message:
                            "Lowered static `insert(parent, primitive, null)` to direct `parent.append(...)`"
                                .to_string(),
                    });
                    true
                } else {
                    self.fallbacks.push(SolidFallback {
                        span,
                        code: "solid.insert.fallback",
                        message: "Preserved `insert(...)` with dynamic marker or used return value"
                            .to_string(),
                    });
                    false
                }
            }
        }
    }

    fn try_opt_class_list(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        // Must be 2-arg call (no `prev` diffing) in void/statement position!
        if call.arguments.len() != 2 || !self.in_statement_pos {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.class_list.fallback",
                message: "Preserved `classList(...)` with `prev` state or used return value"
                    .to_string(),
            });
            return false;
        }
        let (Some(el_expr), Some(obj_expr)) = (
            call.arguments[0].as_expression(),
            call.arguments[1].as_expression(),
        ) else {
            return false;
        };
        let Expression::ObjectExpression(obj) = unwrap_parens(obj_expr) else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.class_list.fallback",
                message: "Preserved `classList(...)` with dynamic object expression".to_string(),
            });
            return false;
        };

        let mut states: Vec<(String, bool)> = Vec::new();
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.class_list.fallback",
                    message: "Preserved `classList(...)` with spread or getter property"
                        .to_string(),
                });
                return false;
            };
            if p.shorthand {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.class_list.fallback",
                    message: "Preserved `classList(...)` with computed or dynamic key".to_string(),
                });
                return false;
            }
            let Some(raw_key) = get_prop_key_name(&p.key) else {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.class_list.fallback",
                    message: "Preserved `classList(...)` with computed or dynamic key".to_string(),
                });
                return false;
            };
            let Some(val) = try_extract_static_value(&p.value) else {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.class_list.fallback",
                    message: "Preserved `classList(...)` with reactive or dynamic class toggle"
                        .to_string(),
                });
                return false;
            };
            let enabled = val.is_truthy();
            for cls in raw_key.split_whitespace() {
                if let Some(existing) = states.iter_mut().find(|(k, _)| k == cls) {
                    existing.1 = enabled;
                } else {
                    states.push((cls.to_string(), enabled));
                }
            }
        }

        let mut add_classes = Vec::new();
        let mut remove_classes = Vec::new();
        for (cls, on) in states {
            if on {
                add_classes.push(cls);
            } else {
                remove_classes.push(cls);
            }
        }

        let el_is_simple_ident = matches!(unwrap_parens(el_expr), Expression::Identifier(_));
        let el_src = slice_span(self.source, el_expr.span()).to_string();
        self.opt_sites.push(SolidOptSite {
            span,
            kind: SolidOptKind::ClassList(ClassListLowering {
                el_src,
                el_is_simple_ident,
                add_classes,
                remove_classes,
            }),
            diag_code: "solid.class_list.compiled",
            diag_message: "Folded static `classList(el, { ... })` into direct DOM `el.classList` calls"
                .to_string(),
        });
        true
    }

    fn try_opt_style(&mut self, call: &CallExpression<'a>, span: ByteSpan) -> bool {
        if call.arguments.len() != 2 {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.style.fallback",
                message: "Preserved `style(...)` with `prev` diffing argument".to_string(),
            });
            return false;
        }
        let (Some(el_expr), Some(val_expr)) = (
            call.arguments[0].as_expression(),
            call.arguments[1].as_expression(),
        ) else {
            return false;
        };
        let el_src = slice_span(self.source, el_expr.span()).to_string();

        // String form: `style(el, "color: red")` -> `el.style.cssText = "color: red"`
        if let Some(css) = get_static_string(val_expr) {
            self.opt_sites.push(SolidOptSite {
                span,
                kind: SolidOptKind::Style(StyleLowering {
                    el_src,
                    css_text: css,
                    in_statement_pos: self.in_statement_pos,
                }),
                diag_code: "solid.style.compiled",
                diag_message: "Folded static `style(el, \"...\")` into `el.style.cssText = ...`"
                    .to_string(),
            });
            return true;
        }

        // Object form: `style(el, { color: "red" })` in statement/void position.
        if !self.in_statement_pos {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.style.fallback",
                message: "Preserved `style(el, { ... })` whose return value is used".to_string(),
            });
            return false;
        }
        let Expression::ObjectExpression(obj) = unwrap_parens(val_expr) else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.style.fallback",
                message: "Preserved `style(...)` with dynamic style value".to_string(),
            });
            return false;
        };

        let mut entries = Vec::with_capacity(obj.properties.len());
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.style.fallback",
                    message: "Preserved `style(...)` with spread or getter property".to_string(),
                });
                return false;
            };
            if p.shorthand {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.style.fallback",
                    message: "Preserved `style(...)` with computed or dynamic property".to_string(),
                });
                return false;
            }
            let Some(k) = get_prop_key_name(&p.key) else {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.style.fallback",
                    message: "Preserved `style(...)` with computed or dynamic property".to_string(),
                });
                return false;
            };
            let Some(v) = try_extract_static_value(&p.value) else {
                self.fallbacks.push(SolidFallback {
                    span,
                    code: "solid.style.fallback",
                    message: "Preserved `style(...)` with reactive or dynamic style property"
                        .to_string(),
                });
                return false;
            };
            entries.push((k, v));
        }

        let Ok(css_text) = format_static_css_text(&entries) else {
            self.fallbacks.push(SolidFallback {
                span,
                code: "solid.style.fallback",
                message: "Preserved `style(...)` with unsupported CSS property or value"
                    .to_string(),
            });
            return false;
        };

        self.opt_sites.push(SolidOptSite {
            span,
            kind: SolidOptKind::Style(StyleLowering {
                el_src,
                css_text,
                in_statement_pos: self.in_statement_pos,
            }),
            diag_code: "solid.style.compiled",
            diag_message: "Folded static `style(el, { ... })` into `el.style.cssText = ...`"
                .to_string(),
        });
        true
    }
}

impl<'a> Visit<'a> for SolidSiteAnalyzer<'a, '_> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        match stmt {
            Statement::ExpressionStatement(es) => {
                self.visit_expr_in_ctx(&es.expression, true, true);
            }
            _ => {
                let prev_s = self.in_statement_pos;
                let prev_p = self.needs_object_parens;
                self.in_statement_pos = false;
                self.needs_object_parens = false;
                walk::walk_statement(self, stmt);
                self.in_statement_pos = prev_s;
                self.needs_object_parens = prev_p;
            }
        }
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let m = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(m);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
        let m = self.scope.mark();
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
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(m);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let m = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        match &arrow.body {
            ArrowFunctionBody::FunctionBody(fb) => {
                push_stmt_decl_names(&fb.statements, &mut self.scope);
                walk::walk_arrow_function_expression(self, arrow);
            }
            other => {
                if let Some(expr) = other.as_expression() {
                    self.visit_expr_in_ctx(expr, false, true);
                }
            }
        }
        self.scope.pop_to(m);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let m = self.scope.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(m);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let m = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(m);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let m = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(m);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let m = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(m);
    }

    fn visit_sequence_expression(&mut self, seq: &oxc_ast::ast::SequenceExpression<'a>) {
        let last_idx = seq.expressions.len().saturating_sub(1);
        let outer_stmt = self.in_statement_pos;
        for (i, expr) in seq.expressions.iter().enumerate() {
            let elem_stmt = if i < last_idx { true } else { outer_stmt };
            self.visit_expr_in_ctx(expr, elem_stmt, false);
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.try_optimize_call(call) {
            // Outer call replaced wholesale -> do NOT walk children (zero overlapping edits!).
            return;
        }
        let is_tracking = match_solid_callee(&call.callee, self.bindings, &self.scope)
            .is_some_and(SolidPrimitive::is_tracking_wrapper);
        self.visit_expr_in_ctx(&call.callee, false, false);
        if is_tracking {
            self.tracking_depth += 1;
        }
        for arg in &call.arguments {
            match arg {
                Argument::SpreadElement(sp) => self.visit_expr_in_ctx(&sp.argument, false, false),
                other => {
                    if let Some(expr) = other.as_expression() {
                        self.visit_expr_in_ctx(expr, false, false);
                    }
                }
            }
        }
        if is_tracking {
            self.tracking_depth -= 1;
        }
    }

    fn visit_parenthesized_expression(&mut self, paren: &oxc_ast::ast::ParenthesizedExpression<'a>) {
        // Inside explicit parens, object literals don't need extra parens.
        self.visit_expr_in_ctx(&paren.expression, self.in_statement_pos, false);
    }
}

/// Check if `span` is completely enclosed inside any span in `covered`.
fn is_covered(span: ByteSpan, covered: &[ByteSpan]) -> bool {
    covered
        .iter()
        .any(|c| span.start >= c.start && span.end <= c.end)
}

/// Collect all surviving non-shadowed identifier references to Solid bindings outside `covered`
/// spans and library/import statements.
fn collect_surviving_solid_refs(
    ctx: &AdapterContext<'_>,
    bindings: &SolidBindings,
    covered_spans: &[ByteSpan],
) -> FxHashSet<String> {
    struct SurvivingRefVisitor<'a, 'b> {
        bindings: &'b SolidBindings,
        covered: &'b [ByteSpan],
        scope: ScopeStack<'a>,
        surviving: FxHashSet<String>,
    }
    impl<'a> Visit<'a> for SurvivingRefVisitor<'a, '_> {
        fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
            let m = self.scope.mark();
            push_stmt_decl_names(&block.body, &mut self.scope);
            walk::walk_block_statement(self, block);
            self.scope.pop_to(m);
        }
        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
            let m = self.scope.mark();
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
            }
            walk::walk_function(self, func, flags);
            self.scope.pop_to(m);
        }
        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            let m = self.scope.mark();
            for p in &arrow.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(r) = &arrow.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
            }
            if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
                push_stmt_decl_names(&fb.statements, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.scope.pop_to(m);
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let sp = span_to_byte(id.span);
            if is_covered(sp, self.covered) {
                return;
            }
            let name = id.name.as_str();
            if !self.scope.is_shadowed(name) && self.bindings.is_solid_binding(name) {
                self.surviving.insert(name.to_string());
            }
        }
    }

    let mut v = SurvivingRefVisitor {
        bindings,
        covered: covered_spans,
        scope: ScopeStack::new(),
        surviving: FxHashSet::default(),
    };
    for stmt in &ctx.program.body {
        if matches!(stmt, Statement::ImportDeclaration(_)) {
            continue;
        }
        let sp = span_to_byte(stmt.span());
        if bindings.lib_stmt_spans.contains(&sp) || is_covered(sp, covered_spans) {
            continue;
        }
        v.visit_statement(stmt);
    }
    v.surviving
}

/// Run the full SolidJS static analysis pass over `ctx` using detected `bindings`.
pub fn analyze_solid_module(
    ctx: &AdapterContext<'_>,
    bindings: &SolidBindings,
) -> AnalyzedSolidModule {
    let exported_names = collect_exported_names(&ctx.program.body);
    let mut fallbacks = Vec::new();

    // Step 1: Collect top-level `template(...)` declarations & deduplication plans.
    let (template_names, template_dedups) =
        collect_templates_and_dedup(ctx, bindings, &exported_names, &mut fallbacks);

    // Step 2: Collect and classify local function components (only when `createComponent`
    // or a Solid namespace exists; avoids O(F * N) escape analysis when unused).
    let has_create_component = !bindings.namespaces.is_empty()
        || bindings
            .local_to_primitive
            .values()
            .any(|p| matches!(p, SolidPrimitive::CreateComponent));
    let local_components = if has_create_component {
        collect_local_components(ctx, bindings, &template_names, &exported_names)
    } else {
        FxHashMap::default()
    };

    // Step 3: Walk all user statements top-down to optimize SolidJS call sites.
    let mut analyzer = SolidSiteAnalyzer {
        source: ctx.source,
        bindings,
        local_components: &local_components,
        scope: ScopeStack::new(),
        in_statement_pos: false,
        needs_object_parens: false,
        tracking_depth: 0,
        opt_sites: Vec::new(),
        fallbacks,
        scalar_calls: Vec::new(),
        inlined_comps: FxHashSet::default(),
    };
    for stmt in &ctx.program.body {
        let sp = span_to_byte(stmt.span());
        if bindings.lib_stmt_spans.contains(&sp) {
            continue;
        }
        analyzer.visit_statement(stmt);
    }

    let mut opt_sites = analyzer.opt_sites;
    let mut fallbacks = analyzer.fallbacks;

    // Step 4: Prop-object scalarization for non-exported, non-escaped pure non-tracking components
    // whose EVERY reference in the module is a devirtualized `createComponent(Comp, staticProps)`.
    let mut scalarizations = Vec::new();
    let mut by_comp: FxHashMap<String, Vec<ScalarizableCallRecord>> = FxHashMap::default();
    for rec in analyzer.scalar_calls {
        by_comp.entry(rec.comp_name.clone()).or_default().push(rec);
    }
    let covered_opt_spans: Vec<ByteSpan> = opt_sites.iter().map(|s| s.span).collect();
    let safe_param_prefix = pick_safe_prefix(ctx.source, "__ak_sp");
    let mut param_counter = 0usize;

    let mut comp_names_sorted: Vec<String> = by_comp.keys().cloned().collect();
    comp_names_sorted.sort();
    for comp_name in comp_names_sorted {
        let Some(comp) = local_components.get(&comp_name) else {
            continue;
        };
        let (Some(sp), Some(params_span)) = (&comp.scalar_props, comp.params_span) else {
            continue;
        };
        let calls = &by_comp[&comp_name];
        let Some(all_refs) = collect_safe_ident_refs(&comp_name, &ctx.program.body, 0) else {
            continue;
        };
        // Every reference outside the component's own declaration must lie inside one of our
        // already-covered optimization sites (either these scalarizable calls or SSR-inlined sites).
        let all_calls_covered = all_refs.iter().all(|r| {
            (r.start >= comp.decl_span.start && r.end <= comp.decl_span.end)
                || is_covered(*r, &covered_opt_spans)
        });
        // Ensure none of the component's prop read spans overlap with any opt_site inside the component.
        let no_inner_overlap = sp.reads.iter().all(|(rsp, _)| {
            !opt_sites
                .iter()
                .any(|o| rsp.start < o.span.end && o.span.start < rsp.end)
        });
        if !all_calls_covered || !no_inner_overlap {
            continue;
        }

        let mut new_param_names = Vec::with_capacity(sp.keys.len());
        for _ in 0..sp.keys.len() {
            new_param_names.push(format!("{safe_param_prefix}_{param_counter}"));
            param_counter += 1;
        }
        let prop_read_edits: Vec<(ByteSpan, String)> = sp
            .reads
            .iter()
            .map(|(rsp, ki)| (*rsp, new_param_names[*ki].clone()))
            .collect();

        // Update every scalarizable `DirectCall` site to pass flat positional arguments!
        for rec in calls {
            let mut pos_args: Vec<String> = sp
                .keys
                .iter()
                .map(|k| {
                    rec.entries
                        .iter()
                        .find(|e| &e.key == k)
                        .map(|e| e.value_src.clone())
                        .unwrap_or_else(|| emit_static_value(&StaticValue::Undefined))
                })
                .collect();
            while matches!(pos_args.last().map(String::as_str), Some("void 0")) {
                pos_args.pop();
            }
            if let SolidOptKind::CreateComponent(ComponentDevirtLowering::DirectCall {
                args_src,
                ..
            }) = &mut opt_sites[rec.opt_site_idx].kind
            {
                *args_src = pos_args.join(", ");
                opt_sites[rec.opt_site_idx].diag_message = format!(
                    "Devirtualized & scalarized `{comp_name}` props (eliminated prop object allocation)"
                );
            }
        }

        scalarizations.push(ComponentScalarizationPlan {
            comp_name,
            params_span,
            new_param_names,
            prop_read_edits,
        });
    }

    // Step 5: Detect dead non-exported pure components that were 100% inlined into static SSR.
    let mut dead_comp_spans = Vec::new();
    let mut inlined_sorted: Vec<String> = analyzer.inlined_comps.into_iter().collect();
    inlined_sorted.sort();
    for comp_name in inlined_sorted {
        let Some(comp) = local_components.get(&comp_name) else {
            continue;
        };
        if comp.is_exported {
            continue;
        }
        let Some(all_refs) = collect_safe_ident_refs(&comp_name, &ctx.program.body, 0) else {
            continue;
        };
        let all_gone = all_refs.iter().all(|r| {
            (r.start >= comp.decl_span.start && r.end <= comp.decl_span.end)
                || is_covered(*r, &covered_opt_spans)
        });
        if all_gone {
            dead_comp_spans.push(comp.decl_span);
        }
    }

    // Filter out any opt_sites or fallbacks that fell inside a now-dead component declaration!
    if !dead_comp_spans.is_empty() {
        opt_sites.retain(|s| !is_covered(s.span, &dead_comp_spans));
        fallbacks.retain(|f| !is_covered(f.span, &dead_comp_spans));
    }

    // Step 6: Compute surviving Solid references to determine dead ESM imports & full erasure.
    let mut all_covered: Vec<ByteSpan> = opt_sites.iter().map(|s| s.span).collect();
    all_covered.extend(dead_comp_spans.iter().copied());
    for td in &template_dedups {
        if td.duplicate_is_exported {
            all_covered.push(td.duplicate_init_span);
        } else {
            all_covered.push(td.duplicate_decl_span);
        }
    }

    let mut surviving_refs = collect_surviving_solid_refs(ctx, bindings, &all_covered);
    // Account for Solid bindings still referenced by our own emitted replacements (e.g. `untrack`
    // or partial-fused `ssr(...)` callee).
    for site in &opt_sites {
        match &site.kind {
            SolidOptKind::CreateComponent(ComponentDevirtLowering::UntrackedCall {
                untrack_callee,
                ..
            }) => {
                surviving_refs.insert(untrack_callee.clone());
            }
            SolidOptKind::Ssr(SsrLowering::PartialFused { callee_src, .. }) => {
                let root = callee_src
                    .trim()
                    .split('.')
                    .next()
                    .unwrap_or(callee_src.trim());
                if bindings.is_solid_binding(root) {
                    surviving_refs.insert(root.to_string());
                }
            }
            _ => {}
        }
    }

    let mut dead_import_spans = Vec::new();
    for imp in &bindings.import_stmts {
        if !imp.local_names.is_empty()
            && imp
                .local_names
                .iter()
                .all(|n| !surviving_refs.contains(n.as_str()))
        {
            dead_import_spans.push(imp.span);
        }
    }

    let can_erase_solid = fallbacks.is_empty() && surviving_refs.is_empty();

    AnalyzedSolidModule {
        opt_sites,
        template_dedups,
        scalarizations,
        dead_comp_spans,
        dead_import_spans,
        fallbacks,
        can_erase_solid,
    }
}
