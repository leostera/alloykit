//! Oxc AST detector and static analyzer for post-bundle Angular Ivy bundles.
//!
//! Works on BOTH unbundled ESM (`@angular/compiler-cli` / `ngc`) AND minified
//! esbuild/Webpack/Angular-CLI bundles via SourceMap V3 provenance and zero-provenance
//! structural AST fingerprinting.

use crate::ir::{
    optimize_update_items, AngularFallbackError, AngularModuleIr, ByteSpan, CreationTextFoldIr,
    DeadMetadataEditIr, DeadMetadataKind, FoldedPureFnIr, HoistedConstArrayIr, IvyConstPrim,
    IvyInstruction, StaticServiceOptIr, StaticServiceRejectReason, UpdateBlockOptIr,
    UpdateBlockStyle, UpdateItemIr,
};
use alloyc_adapter::AdapterContext;
use alloyc_mir::{
    get_static_string, get_static_uint_index, is_closed_pure_fn_expr, is_pure_constant_literal,
    push_binding_names, push_stmt_decl_names, try_eval_static_json, unwrap_parens,
    unwrap_parens_and_ts, verify_closed_pure_fn, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    Argument, ArrayAssignmentTargetElement, ArrowFunctionBody, AssignmentTarget, BinaryOperator,
    BindingPattern, CallExpression, Class, ClassElement, Declaration, Expression, Function,
    FunctionBody, ImportDeclarationSpecifier, LogicalOperator, MethodDefinitionKind,
    ObjectExpression, ObjectPropertyKind, PropertyKey, SimpleAssignmentTarget, Statement,
    UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::ScopeFlags;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;

/// Detected `@angular/core` Ivy runtime bindings in a module/bundle.
#[derive(Debug, Default, Clone)]
pub struct AngularBindings {
    /// Local identifiers bound to canonical `IvyInstruction`s (from imports, aliases,
    /// SourceMap V3 provenance, or structural AST fingerprinting).
    pub by_local: FxHashMap<String, IvyInstruction>,
    /// Namespace identifiers referring to `@angular/core` (e.g. `i0`, `core`).
    pub namespaces: FxHashSet<String>,
    /// Top-level statement spans belonging to bundled `@angular/core` internals.
    pub lib_stmt_spans: FxHashSet<ByteSpan>,
    /// Whether any Angular Ivy signal was found.
    pub has_any: bool,
}

impl AngularBindings {
    pub fn is_empty(&self) -> bool {
        !self.has_any && self.by_local.is_empty() && self.namespaces.is_empty()
    }
}

/// Fast substring pre-scan to avoid AST work on non-Angular bundles.
pub fn has_angular_signal(source: &str) -> bool {
    source.contains("@angular/core")
        || source.contains("ɵɵ")
        || source.contains("ɵcmp")
        || source.contains("ɵprov")
        || source.contains("ɵpipe")
        || source.contains("ɵsetClass")
        || source.contains("ngDevMode")
}

/// Returns `true` if a package/specifier belongs to `@angular/core`.
pub fn is_angular_core_specifier(spec: &str) -> bool {
    spec == "@angular/core" || spec.starts_with("@angular/core/")
}

#[inline]
fn span_to_byte(span: Span) -> ByteSpan {
    ByteSpan::new(span.start as usize, span.end as usize)
}

#[inline]
fn slice_span(source: &str, span: Span) -> &str {
    &source[span.start as usize..span.end as usize]
}

fn prop_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StringLiteral(s) => s.value.as_str().map(str::to_string),
        PropertyKey::NumericLiteral(n) => Some(n.value.to_string()),
        _ => None,
    }
}

/// Normalize CJS indirect calls `(0, ns.ɵɵ...)(...)` -> `ns.ɵɵ...(...)` and split
/// multi-declarator top-level statements containing Angular Ivy declarations.
pub fn compute_pre_normalize_edits(ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
    if !has_angular_signal(ctx.source) {
        return Vec::new();
    }

    let mut edits = Vec::new();
    let mut split_stmt_spans: Vec<ByteSpan> = Vec::new();

    // 1. Split top-level multi-declarator variable statements touching Angular Ivy markers.
    for stmt in &ctx.program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if vd.declarations.len() <= 1 {
            continue;
        }
        let sp = span_to_byte(vd.span);
        // Never split bundled `@angular/core` library internals (keeps SourceMap V3 provenance intact).
        if is_provenance_angular(ctx, sp.start) || looks_like_bundled_ivy_impl(ctx.source, sp) {
            continue;
        }
        let text = &ctx.source[sp.start..sp.end];
        if !text.contains("ɵcmp")
            && !text.contains("ɵprov")
            && !text.contains("ɵfac")
            && !text.contains("ɵsetClass")
        {
            continue;
        }
        let kw = match vd.kind {
            VariableDeclarationKind::Const => "const",
            VariableDeclarationKind::Let => "let",
            VariableDeclarationKind::Var => "var",
            VariableDeclarationKind::Using => "using",
            VariableDeclarationKind::AwaitUsing => "await using",
        };
        let parts: Vec<String> = vd
            .declarations
            .iter()
            .map(|d| format!("{kw} {};", slice_span(ctx.source, d.span)))
            .collect();
        edits.push(TextEdit::new(sp.start, sp.end, parts.join("\n")));
        split_stmt_spans.push(sp);
    }

    // 2. Unwrap CJS indirect calls `(0, ns.ɵɵ...)(...)` outside already-split statements.
    struct CjsUnwrapVisitor<'a> {
        source: &'a str,
        split_spans: &'a [ByteSpan],
        edits: Vec<TextEdit>,
    }

    impl<'a> Visit<'a> for CjsUnwrapVisitor<'a> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if let Expression::ParenthesizedExpression(paren) = &call.callee
                && let Expression::SequenceExpression(seq) = &paren.expression
                && seq.expressions.len() == 2
                && matches!(
                    unwrap_parens(&seq.expressions[0]),
                    Expression::NumericLiteral(n) if n.value == 0.0
                )
                && let Expression::StaticMemberExpression(me) = unwrap_parens(&seq.expressions[1])
                && IvyInstruction::from_canonical_name(me.property.name.as_str()).is_some()
            {
                let callee_sp = span_to_byte(call.callee.span());
                if !self.split_spans.iter().any(|s| s.contains(callee_sp)) {
                    let me_src = slice_span(self.source, me.span).to_string();
                    self.edits
                        .push(TextEdit::new(callee_sp.start, callee_sp.end, me_src));
                }
            }
            walk::walk_call_expression(self, call);
        }
    }

    let mut unwrapper = CjsUnwrapVisitor {
        source: ctx.source,
        split_spans: &split_stmt_spans,
        edits: Vec::new(),
    };
    unwrapper.visit_program(ctx.program);
    edits.extend(unwrapper.edits);
    edits
}

/// Detect `@angular/core` Ivy runtime bindings via ESM imports, SourceMap V3 provenance,
/// and zero-provenance structural AST fingerprinting.
pub fn detect_angular_bindings(ctx: &AdapterContext<'_>) -> AngularBindings {
    let mut bindings = AngularBindings::default();
    let has_prov = ctx
        .provenance
        .is_some_and(|p| p.has_any_package(is_angular_core_specifier));
    if !has_prov && !has_angular_signal(ctx.source) {
        return bindings;
    }

    // Pass 1: Imports, SourceMap V3 provenance, and top-level bundled Ivy declarations.
    for stmt in &ctx.program.body {
        let sp = span_to_byte(stmt.span());
        if let Some(prov) = ctx.provenance
            && is_angular_core_specifier(prov.pkg_at(sp.start))
        {
            bindings.lib_stmt_spans.insert(sp);
            bindings.has_any = true;
        }

        match stmt {
            Statement::ImportDeclaration(imp) => {
                if let Some(spec) = imp.source.value.as_str()
                    && is_angular_core_specifier(spec)
                {
                    bindings.has_any = true;
                    if let Some(specifiers) = &imp.specifiers {
                        for s in specifiers {
                            match s {
                                ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                                    bindings.namespaces.insert(ns.local.name.as_str().to_string());
                                }
                                ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                    let imported = named.imported.name().as_str();
                                    if let Some(instr) =
                                        IvyInstruction::from_canonical_name(imported)
                                    {
                                        bindings
                                            .by_local
                                            .insert(named.local.name.as_str().to_string(), instr);
                                    }
                                }
                                ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                                    bindings
                                        .namespaces
                                        .insert(def.local.name.as_str().to_string());
                                }
                            }
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(func) => {
                if let Some(id) = &func.id {
                    let local = id.name.as_str();
                    if let Some(instr) =
                        resolve_decl_instruction(ctx, id.span.start as usize, local, stmt, ctx.source)
                    {
                        bindings.by_local.insert(local.to_string(), instr);
                        bindings.has_any = true;
                        if is_provenance_angular(ctx, sp.start)
                            || looks_like_bundled_ivy_impl(ctx.source, sp)
                        {
                            bindings.lib_stmt_spans.insert(sp);
                        }
                    }
                }
            }
            Statement::VariableDeclaration(vd) => {
                for decl in &vd.declarations {
                    collect_var_decl_bindings(ctx, decl, sp, &mut bindings);
                }
            }
            _ => {}
        }
    }

    // Pass 2: Structural call-site fingerprinting (`static ɵcmp = X({...})`, `Foo.ɵprov = Y({...})`,
    // `Foo.ɵpipe = Z({...})`, and canonical `ɵɵ...` / `ɵsetClass...` calls anywhere in the AST).
    struct StructuralDetector<'a, 'b> {
        ctx: &'a AdapterContext<'a>,
        bindings: &'b mut AngularBindings,
    }

    impl<'a> Visit<'a> for StructuralDetector<'a, '_> {
        fn visit_class(&mut self, class: &Class<'a>) {
            for elem in &class.body.body {
                if let ClassElement::PropertyDefinition(prop) = elem
                    && prop.r#static
                    && let Some(key) = prop_key_name(&prop.key)
                    && let Some(val) = &prop.value
                {
                    self.fingerprint_static_ivy_def(&key, val);
                }
            }
            walk::walk_class(self, class);
        }

        fn visit_assignment_expression(&mut self, assign: &oxc_ast::ast::AssignmentExpression<'a>) {
            if let AssignmentTarget::StaticMemberExpression(me) = &assign.left {
                self.fingerprint_static_ivy_def(me.property.name.as_str(), &assign.right);
            }
            walk::walk_assignment_expression(self, assign);
        }

        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            match unwrap_parens(&call.callee) {
                Expression::Identifier(id) => {
                    let name = id.name.as_str();
                    if let Some(instr) = IvyInstruction::from_canonical_name(name) {
                        self.bindings.by_local.insert(name.to_string(), instr);
                        self.bindings.has_any = true;
                    } else if let Some(prov) = self.ctx.provenance
                        && let Some((pkg, Some(orig))) = prov.lookup_symbol(id.span.start as usize)
                        && is_angular_core_specifier(pkg)
                        && let Some(instr) = IvyInstruction::from_canonical_name(orig)
                    {
                        self.bindings.by_local.insert(name.to_string(), instr);
                        self.bindings.has_any = true;
                    }
                }
                Expression::StaticMemberExpression(me)
                    if IvyInstruction::from_canonical_name(me.property.name.as_str()).is_some() =>
                {
                    if let Expression::Identifier(obj) = unwrap_parens(&me.object) {
                        self.bindings.namespaces.insert(obj.name.as_str().to_string());
                    }
                    self.bindings.has_any = true;
                }
                _ => {}
            }
            walk::walk_call_expression(self, call);
        }
    }

    impl<'a> StructuralDetector<'a, '_> {
        fn fingerprint_static_ivy_def(&mut self, prop_name: &str, value: &Expression<'a>) {
            let Expression::CallExpression(call) = unwrap_parens_and_ts(value) else {
                return;
            };
            let Some(Expression::ObjectExpression(obj)) =
                call.arguments.first().and_then(Argument::as_expression).map(unwrap_parens)
            else {
                return;
            };
            let instr = match prop_name {
                "ɵcmp" if obj_has_keys(obj, &["type", "template"]) => {
                    Some(IvyInstruction::DefineComponent)
                }
                "ɵprov" if obj_has_keys(obj, &["token", "factory"]) => {
                    Some(IvyInstruction::DefineInjectable)
                }
                "ɵpipe" if obj_has_keys(obj, &["name", "type"]) => {
                    Some(IvyInstruction::DefinePipe)
                }
                _ => None,
            };
            let Some(instr) = instr else {
                return;
            };
            self.bindings.has_any = true;
            if let Expression::Identifier(id) = unwrap_parens(&call.callee) {
                self.bindings
                    .by_local
                    .entry(id.name.as_str().to_string())
                    .or_insert(instr);
            } else if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && let Expression::Identifier(obj_id) = unwrap_parens(&me.object)
                && IvyInstruction::from_canonical_name(me.property.name.as_str()).is_some()
            {
                self.bindings
                    .namespaces
                    .insert(obj_id.name.as_str().to_string());
            }
        }
    }

    let mut detector = StructuralDetector {
        ctx,
        bindings: &mut bindings,
    };
    detector.visit_program(ctx.program);

    // Also signal presence if `ngDevMode` appears with Angular markers.
    if !bindings.has_any && ctx.source.contains("ngDevMode") && ctx.source.contains("ɵ") {
        bindings.has_any = true;
    }

    bindings
}

fn is_provenance_angular(ctx: &AdapterContext<'_>, offset: usize) -> bool {
    ctx.provenance
        .is_some_and(|p| is_angular_core_specifier(p.pkg_at(offset)))
}

fn resolve_decl_instruction(
    ctx: &AdapterContext<'_>,
    id_offset: usize,
    local_name: &str,
    stmt: &Statement<'_>,
    source: &str,
) -> Option<IvyInstruction> {
    if let Some(instr) = IvyInstruction::from_canonical_name(local_name) {
        return Some(instr);
    }
    if let Some(prov) = ctx.provenance
        && let Some((pkg, Some(orig))) = prov.lookup_symbol(id_offset)
        && is_angular_core_specifier(pkg)
        && let Some(instr) = IvyInstruction::from_canonical_name(orig)
    {
        return Some(instr);
    }
    let sp = stmt.span();
    let text = &source[sp.start as usize..sp.end as usize];
    fingerprint_ivy_impl_body(text)
}

fn looks_like_bundled_ivy_impl(source: &str, sp: ByteSpan) -> bool {
    let text = &source[sp.start..sp.end];
    text.contains("NG_COMP_DEF")
        || text.contains("NG_PROV_DEF")
        || text.contains("getLView")
        || text.contains("getTView")
        || text.contains("getBindingRoot")
        || text.contains("setSelectedIndex")
        || text.contains("ngMetadataName")
        || text.contains("__NG_ELEMENT_ID__")
}

/// Zero-provenance structural fingerprint of minified bundled `@angular/core` runtime functions.
fn fingerprint_ivy_impl_body(text: &str) -> Option<IvyInstruction> {
    if text.contains("NG_PROV_DEF")
        || (text.contains("token:") && text.contains("factory:") && text.contains("providedIn:"))
    {
        return Some(IvyInstruction::DefineInjectable);
    }
    if text.contains("NG_COMP_DEF")
        || (text.contains("selectors")
            && text.contains("decls")
            && text.contains("vars")
            && text.contains("encapsulation"))
    {
        return Some(IvyInstruction::DefineComponent);
    }
    if text.contains("setSelectedIndex") && text.contains("getSelectedIndex") {
        return Some(IvyInstruction::Advance);
    }
    if text.contains("forbidOrphanRendering") && text.contains("lineNumber") {
        return Some(IvyInstruction::SetClassDebugInfo);
    }
    if text.contains("ctorParameters") && text.contains("propDecorators") && text.contains("decorators")
    {
        return Some(IvyInstruction::SetClassMetadata);
    }
    None
}

fn collect_var_decl_bindings(
    ctx: &AdapterContext<'_>,
    decl: &oxc_ast::ast::VariableDeclarator<'_>,
    stmt_span: ByteSpan,
    bindings: &mut AngularBindings,
) {
    match &decl.id {
        BindingPattern::BindingIdentifier(id) => {
            let local = id.name.as_str();
            // Provenance lookup on declarator identifier.
            if let Some(prov) = ctx.provenance
                && let Some((pkg, Some(orig))) = prov.lookup_symbol(id.span.start as usize)
                && is_angular_core_specifier(pkg)
                && let Some(instr) = IvyInstruction::from_canonical_name(orig)
            {
                bindings.by_local.insert(local.to_string(), instr);
                bindings.has_any = true;
                return;
            }
            if let Some(instr) = IvyInstruction::from_canonical_name(local) {
                bindings.by_local.insert(local.to_string(), instr);
                bindings.has_any = true;
                if is_provenance_angular(ctx, stmt_span.start)
                    || looks_like_bundled_ivy_impl(ctx.source, stmt_span)
                {
                    bindings.lib_stmt_spans.insert(stmt_span);
                }
                return;
            }
            if let Some(init) = &decl.init {
                match unwrap_parens_and_ts(init) {
                    // `const _t = i0.ɵɵtext;`
                    Expression::StaticMemberExpression(me) => {
                        if let Some(instr) =
                            IvyInstruction::from_canonical_name(me.property.name.as_str())
                        {
                            bindings.by_local.insert(local.to_string(), instr);
                            if let Expression::Identifier(obj) = unwrap_parens(&me.object) {
                                bindings.namespaces.insert(obj.name.as_str().to_string());
                            }
                            bindings.has_any = true;
                        }
                    }
                    // `const a = ɵɵtext;`
                    Expression::Identifier(rhs) => {
                        if let Some(&instr) = bindings.by_local.get(rhs.name.as_str()) {
                            bindings.by_local.insert(local.to_string(), instr);
                        } else if bindings.namespaces.contains(rhs.name.as_str()) {
                            bindings.namespaces.insert(local.to_string());
                        }
                    }
                    // `var core = require("@angular/core");` / `__toESM(require("@angular/core"))`
                    Expression::CallExpression(call) => {
                        if call_is_angular_require(call) {
                            bindings.namespaces.insert(local.to_string());
                            bindings.has_any = true;
                        }
                    }
                    // Minified bundled function expression
                    Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_) => {
                        let text = slice_span(ctx.source, init.span());
                        if let Some(instr) = fingerprint_ivy_impl_body(text) {
                            bindings.by_local.insert(local.to_string(), instr);
                            bindings.has_any = true;
                            if looks_like_bundled_ivy_impl(ctx.source, stmt_span) {
                                bindings.lib_stmt_spans.insert(stmt_span);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // `const { ɵɵelementStart: es, ɵɵtext } = i0;`
        BindingPattern::ObjectPattern(obj_pat) => {
            let Some(init) = &decl.init else {
                return;
            };
            let is_ns_init = match unwrap_parens_and_ts(init) {
                Expression::Identifier(id) => bindings.namespaces.contains(id.name.as_str()),
                Expression::CallExpression(call) => call_is_angular_require(call),
                _ => false,
            };
            for prop in &obj_pat.properties {
                let Some(key) = prop_key_name(&prop.key) else {
                    continue;
                };
                if let Some(instr) = IvyInstruction::from_canonical_name(&key)
                    && (is_ns_init || key.starts_with('ɵ'))
                    && let BindingPattern::BindingIdentifier(local_id) = &prop.value
                {
                    bindings
                        .by_local
                        .insert(local_id.name.as_str().to_string(), instr);
                    bindings.has_any = true;
                }
            }
        }
        _ => {}
    }
}

fn call_is_angular_require(call: &CallExpression<'_>) -> bool {
    if let Expression::Identifier(callee) = unwrap_parens(&call.callee) {
        if callee.name.as_str() == "require"
            && call.arguments.len() == 1
            && let Some(arg) = call.arguments[0].as_expression()
            && let Some(spec) = get_static_string(arg)
            && is_angular_core_specifier(&spec)
        {
            return true;
        }
        if matches!(callee.name.as_str(), "__toESM" | "__importStar")
            && let Some(Expression::CallExpression(inner)) =
                call.arguments.first().and_then(Argument::as_expression).map(unwrap_parens)
        {
            return call_is_angular_require(inner);
        }
    }
    false
}

fn obj_has_keys(obj: &ObjectExpression<'_>, required: &[&str]) -> bool {
    required.iter().all(|req| {
        obj.properties.iter().any(|p| {
            let ObjectPropertyKind::ObjectProperty(op) = p else {
                return false;
            };
            prop_key_name(&op.key).as_deref() == Some(*req)
        })
    })
}

fn obj_get_prop<'a>(obj: &'a ObjectExpression<'a>, name: &str) -> Option<&'a Expression<'a>> {
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            continue;
        };
        if prop_key_name(&op.key).as_deref() == Some(name) {
            return Some(&op.value);
        }
    }
    None
}

/// Resolve a `CallExpression`'s callee to its canonical `IvyInstruction`, if any.
fn resolve_call_instruction(
    call: &CallExpression<'_>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'_>,
) -> Option<IvyInstruction> {
    match unwrap_parens(&call.callee) {
        Expression::Identifier(id) => {
            if let Some(&instr) = bindings.by_local.get(id.name.as_str()) {
                return Some(instr);
            }
            if let Some(instr) = IvyInstruction::from_canonical_name(id.name.as_str()) {
                return Some(instr);
            }
            if let Some(prov) = ctx.provenance
                && let Some((pkg, Some(orig))) = prov.lookup_symbol(id.span.start as usize)
                && is_angular_core_specifier(pkg)
            {
                return IvyInstruction::from_canonical_name(orig);
            }
            None
        }
        Expression::StaticMemberExpression(me) => {
            let prop_name = me.property.name.as_str();
            if let Some(instr) = IvyInstruction::from_canonical_name(prop_name) {
                return Some(instr);
            }
            if let Some(prov) = ctx.provenance
                && let Some((pkg, Some(orig))) = prov.lookup_symbol(me.property.span.start as usize)
                && is_angular_core_specifier(pkg)
            {
                return IvyInstruction::from_canonical_name(orig);
            }
            None
        }
        _ => None,
    }
}

/// Find a valid callee expression for `ɵɵproperty` usable in the same module (e.g. `i0.ɵɵproperty`
/// or local imported identifier for `ɵɵproperty`).
fn resolve_property_callee(
    original_callee: &Expression<'_>,
    bindings: &AngularBindings,
    source: &str,
) -> Option<String> {
    if let Expression::StaticMemberExpression(me) = unwrap_parens(original_callee) {
        let obj_src = slice_span(source, me.object.span());
        return Some(format!("{obj_src}.ɵɵproperty"));
    }
    for (local, &instr) in &bindings.by_local {
        if instr == IvyInstruction::Property {
            return Some(local.clone());
        }
    }
    if let Some(ns) = bindings.namespaces.iter().next() {
        return Some(format!("{ns}.ɵɵproperty"));
    }
    None
}

// ---------------------------------------------------------------------------
// Constant & Pure-Function Evaluation Helpers
// ---------------------------------------------------------------------------

/// Top-level immutable pure constants and pure functions for cross-statement folding.
struct TopLevelPureEnv<'a> {
    /// Immutable top-level closed pure functions: `name -> (expr_or_fn_src, ast_node)`.
    pure_fns: FxHashMap<String, TopLevelPureFn<'a>>,
    /// Immutable top-level primitive constants (`const X = "hello"`).
    pure_prims: FxHashMap<String, (IvyConstPrim, String)>,
    /// Immutable top-level pure constant literals (`const ARR = [1, 2]`).
    pure_const_srcs: FxHashMap<String, String>,
    /// Top-level function declarations / variable function expressions (for `template: MyComp_Template`).
    top_level_fns: FxHashMap<String, TopLevelTemplateFn<'a>>,
}

#[derive(Clone, Copy)]
enum TopLevelPureFn<'a> {
    Expr(&'a Expression<'a>),
    FuncDecl(&'a Function<'a>),
}

#[derive(Clone, Copy)]
enum TopLevelTemplateFn<'a> {
    FuncDecl(&'a Function<'a>),
    FuncExpr(&'a Function<'a>),
    Arrow(&'a oxc_ast::ast::ArrowFunctionExpression<'a>),
}

fn collect_mutated_identifiers(program: &oxc_ast::ast::Program<'_>) -> FxHashSet<String> {
    struct MutCollector {
        mutated: FxHashSet<String>,
        top_decls: FxHashSet<String>,
    }

    impl<'a> Visit<'a> for MutCollector {
        fn visit_assignment_expression(&mut self, assign: &oxc_ast::ast::AssignmentExpression<'a>) {
            collect_assign_target_names(&assign.left, &mut self.mutated);
            walk::walk_assignment_expression(self, assign);
        }

        fn visit_update_expression(&mut self, upd: &oxc_ast::ast::UpdateExpression<'a>) {
            if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &upd.argument {
                self.mutated.insert(id.name.as_str().to_string());
            }
            walk::walk_update_expression(self, upd);
        }
    }

    let mut mc = MutCollector {
        mutated: FxHashSet::default(),
        top_decls: FxHashSet::default(),
    };
    // Mark duplicate top-level bindings as mutated so we never assume immutability.
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                        let name = id.name.as_str().to_string();
                        if !mc.top_decls.insert(name.clone()) {
                            mc.mutated.insert(name);
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    let name = id.name.as_str().to_string();
                    if !mc.top_decls.insert(name.clone()) {
                        mc.mutated.insert(name);
                    }
                }
            }
            _ => {}
        }
    }
    mc.visit_program(program);
    mc.mutated
}

fn collect_assign_target_names(target: &AssignmentTarget<'_>, out: &mut FxHashSet<String>) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for el in &arr.elements {
                match el {
                    ArrayAssignmentTargetElement::Elision(_) => {}
                    ArrayAssignmentTargetElement::AssignmentTargetWithDefault(d) => {
                        collect_assign_target_names(&d.binding, out);
                    }
                    other => {
                        if let Some(at) = other.as_assignment_target() {
                            collect_assign_target_names(at, out);
                        }
                    }
                }
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(
                        p,
                    ) => {
                        out.insert(p.binding.name.as_str().to_string());
                    }
                    oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        if let Some(at) = p.binding.as_assignment_target() {
                            collect_assign_target_names(at, out);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// Returns `true` if the AST subtree contains any `throw` statement.
fn expr_contains_throw(expr: &Expression<'_>) -> bool {
    struct ThrowFinder {
        found: bool,
    }
    impl<'a> Visit<'a> for ThrowFinder {
        fn visit_throw_statement(&mut self, _: &oxc_ast::ast::ThrowStatement<'a>) {
            self.found = true;
        }
    }
    let mut tf = ThrowFinder { found: false };
    tf.visit_expression(expr);
    tf.found
}

fn func_contains_throw(func: &Function<'_>) -> bool {
    struct ThrowFinder {
        found: bool,
    }
    impl<'a> Visit<'a> for ThrowFinder {
        fn visit_throw_statement(&mut self, _: &oxc_ast::ast::ThrowStatement<'a>) {
            self.found = true;
        }
    }
    let mut tf = ThrowFinder { found: false };
    tf.visit_function(func, ScopeFlags::empty());
    tf.found
}

fn build_top_level_pure_env<'a>(
    ctx: &'a AdapterContext<'a>,
    bindings: &AngularBindings,
    mutated: &FxHashSet<String>,
) -> TopLevelPureEnv<'a> {
    let mut env = TopLevelPureEnv {
        pure_fns: FxHashMap::default(),
        pure_prims: FxHashMap::default(),
        pure_const_srcs: FxHashMap::default(),
        top_level_fns: FxHashMap::default(),
    };

    for stmt in &ctx.program.body {
        let sp = span_to_byte(stmt.span());
        if bindings.lib_stmt_spans.contains(&sp) {
            continue;
        }
        match stmt {
            Statement::FunctionDeclaration(func) => {
                let Some(id) = &func.id else {
                    continue;
                };
                let name = id.name.as_str();
                if mutated.contains(name) {
                    continue;
                }
                env.top_level_fns
                    .insert(name.to_string(), TopLevelTemplateFn::FuncDecl(func));
                let fn_src = slice_span(ctx.source, func.span);
                if !func.r#async
                    && !func.generator
                    && !func_contains_throw(func)
                    && verify_closed_pure_fn(fn_src).is_some()
                {
                    env.pure_fns
                        .insert(name.to_string(), TopLevelPureFn::FuncDecl(func));
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let name = id.name.as_str();
                    if mutated.contains(name) {
                        continue;
                    }
                    let Some(init) = &d.init else {
                        continue;
                    };
                    let u = unwrap_parens_and_ts(init);
                    match u {
                        Expression::FunctionExpression(fe) => {
                            env.top_level_fns
                                .insert(name.to_string(), TopLevelTemplateFn::FuncExpr(fe));
                        }
                        Expression::ArrowFunctionExpression(ae) => {
                            env.top_level_fns
                                .insert(name.to_string(), TopLevelTemplateFn::Arrow(ae));
                        }
                        _ => {}
                    }
                    if is_closed_pure_fn_expr(u) && !expr_contains_throw(u) {
                        env.pure_fns
                            .insert(name.to_string(), TopLevelPureFn::Expr(u));
                    } else if is_pure_constant_literal(u) {
                        let raw_src = slice_span(ctx.source, u.span()).to_string();
                        env.pure_const_srcs.insert(name.to_string(), raw_src.clone());
                        if let Some(prim) = eval_const_prim(u, None, None) {
                            env.pure_prims.insert(name.to_string(), (prim, raw_src));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    env
}

/// Evaluate a pure constant expression to an `IvyConstPrim` (optionally with bound parameter
/// values and/or top-level immutable constant bindings and/or folded pure-fn call results).
fn eval_const_prim(
    expr: &Expression<'_>,
    params: Option<&FxHashMap<String, IvyConstPrim>>,
    env_and_folded: Option<(&TopLevelPureEnv<'_>, &FxHashMap<ByteSpan, IvyConstPrim>, &ScopeStack<'_>)>,
) -> Option<IvyConstPrim> {
    let u = unwrap_parens_and_ts(expr);

    // Check if this exact expression was already folded from a `ɵɵpureFunctionN`.
    if let Some((_, folded, _)) = env_and_folded {
        let sp = span_to_byte(expr.span());
        if let Some(prim) = folded.get(&sp) {
            return Some(prim.clone());
        }
        let usp = span_to_byte(u.span());
        if let Some(prim) = folded.get(&usp) {
            return Some(prim.clone());
        }
    }

    match u {
        Expression::StringLiteral(s) => Some(IvyConstPrim::Str(s.value.as_str()?.to_string())),
        Expression::NumericLiteral(n) => Some(IvyConstPrim::Num(n.value)),
        Expression::BooleanLiteral(b) => Some(IvyConstPrim::Bool(b.value)),
        Expression::NullLiteral(_) => Some(IvyConstPrim::Null),
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if let Some(p) = params
                && let Some(val) = p.get(name)
            {
                return Some(val.clone());
            }
            match name {
                "undefined" => Some(IvyConstPrim::Undefined),
                "NaN" => Some(IvyConstPrim::Num(f64::NAN)),
                "Infinity" => Some(IvyConstPrim::Num(f64::INFINITY)),
                _ => {
                    if let Some((env, _, scope)) = env_and_folded
                        && !scope.is_shadowed(name)
                        && let Some((prim, _)) = env.pure_prims.get(name)
                    {
                        return Some(prim.clone());
                    }
                    None
                }
            }
        }
        Expression::TemplateLiteral(t) => {
            let mut out = String::new();
            for (i, q) in t.quasis.iter().enumerate() {
                let cooked = q.value.cooked.as_ref()?.as_str()?;
                out.push_str(cooked);
                if let Some(e) = t.expressions.get(i) {
                    let v = eval_const_prim(e, params, env_and_folded)?;
                    out.push_str(&js_to_string(&v)?);
                }
            }
            Some(IvyConstPrim::Str(out))
        }
        Expression::UnaryExpression(un) => {
            let inner = eval_const_prim(&un.argument, params, env_and_folded)?;
            match un.operator {
                UnaryOperator::Void => Some(IvyConstPrim::Undefined),
                UnaryOperator::LogicalNot => Some(IvyConstPrim::Bool(!js_to_bool(&inner))),
                UnaryOperator::UnaryNegation => {
                    let n = js_to_number(&inner)?;
                    Some(IvyConstPrim::Num(-n))
                }
                UnaryOperator::UnaryPlus => {
                    let n = js_to_number(&inner)?;
                    Some(IvyConstPrim::Num(n))
                }
                _ => None,
            }
        }
        Expression::BinaryExpression(bin) => {
            let lhs = eval_const_prim(&bin.left, params, env_and_folded)?;
            let rhs = eval_const_prim(&bin.right, params, env_and_folded)?;
            match bin.operator {
                BinaryOperator::Addition => {
                    if matches!(lhs, IvyConstPrim::Str(_)) || matches!(rhs, IvyConstPrim::Str(_)) {
                        let ls = js_to_string(&lhs)?;
                        let rs = js_to_string(&rhs)?;
                        Some(IvyConstPrim::Str(format!("{ls}{rs}")))
                    } else {
                        let ln = js_to_number(&lhs)?;
                        let rn = js_to_number(&rhs)?;
                        Some(IvyConstPrim::Num(ln + rn))
                    }
                }
                BinaryOperator::Subtraction => {
                    Some(IvyConstPrim::Num(js_to_number(&lhs)? - js_to_number(&rhs)?))
                }
                BinaryOperator::Multiplication => {
                    Some(IvyConstPrim::Num(js_to_number(&lhs)? * js_to_number(&rhs)?))
                }
                BinaryOperator::Division => {
                    let rn = js_to_number(&rhs)?;
                    if rn == 0.0 {
                        return None;
                    }
                    Some(IvyConstPrim::Num(js_to_number(&lhs)? / rn))
                }
                BinaryOperator::StrictEquality => Some(IvyConstPrim::Bool(js_strict_eq(&lhs, &rhs))),
                BinaryOperator::StrictInequality => {
                    Some(IvyConstPrim::Bool(!js_strict_eq(&lhs, &rhs)))
                }
                _ => None,
            }
        }
        Expression::ConditionalExpression(cond) => {
            let test = eval_const_prim(&cond.test, params, env_and_folded)?;
            if js_to_bool(&test) {
                eval_const_prim(&cond.consequent, params, env_and_folded)
            } else {
                eval_const_prim(&cond.alternate, params, env_and_folded)
            }
        }
        _ => None,
    }
}

fn js_to_string(v: &IvyConstPrim) -> Option<String> {
    match v {
        IvyConstPrim::Str(s) => Some(s.clone()),
        IvyConstPrim::Null => Some("null".to_string()),
        IvyConstPrim::Undefined => Some("undefined".to_string()),
        IvyConstPrim::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
        IvyConstPrim::Num(n) => crate::ir::format_js_number(*n),
    }
}

fn js_to_bool(v: &IvyConstPrim) -> bool {
    match v {
        IvyConstPrim::Str(s) => !s.is_empty(),
        IvyConstPrim::Num(n) => *n != 0.0 && !n.is_nan(),
        IvyConstPrim::Bool(b) => *b,
        IvyConstPrim::Null | IvyConstPrim::Undefined => false,
    }
}

fn js_to_number(v: &IvyConstPrim) -> Option<f64> {
    match v {
        IvyConstPrim::Num(n) => Some(*n),
        IvyConstPrim::Bool(true) => Some(1.0),
        IvyConstPrim::Bool(false) | IvyConstPrim::Null => Some(0.0),
        IvyConstPrim::Undefined => Some(f64::NAN),
        IvyConstPrim::Str(_) => None,
    }
}

fn js_strict_eq(a: &IvyConstPrim, b: &IvyConstPrim) -> bool {
    match (a, b) {
        (IvyConstPrim::Str(x), IvyConstPrim::Str(y)) => x == y,
        (IvyConstPrim::Num(x), IvyConstPrim::Num(y)) => x == y,
        (IvyConstPrim::Bool(x), IvyConstPrim::Bool(y)) => x == y,
        (IvyConstPrim::Null, IvyConstPrim::Null) => true,
        (IvyConstPrim::Undefined, IvyConstPrim::Undefined) => true,
        _ => false,
    }
}

/// Try to statically evaluate a simple closed pure function returning a primitive expression
/// when invoked with compile-time primitive arguments.
fn try_eval_simple_pure_fn(
    pure_fn: TopLevelPureFn<'_>,
    args: &[IvyConstPrim],
) -> Option<IvyConstPrim> {
    let (param_names, ret_expr): (Vec<String>, &Expression<'_>) = match pure_fn {
        TopLevelPureFn::Expr(expr) => match unwrap_parens_and_ts(expr) {
            Expression::ArrowFunctionExpression(arrow) => {
                if arrow.params.rest.is_some() {
                    return None;
                }
                let mut names = Vec::with_capacity(arrow.params.items.len());
                for p in &arrow.params.items {
                    let BindingPattern::BindingIdentifier(id) = &p.pattern else {
                        return None;
                    };
                    names.push(id.name.as_str().to_string());
                }
                let ret = match &arrow.body {
                    ArrowFunctionBody::FunctionBody(fb) => extract_single_return_expr(fb)?,
                    other => other.as_expression()?,
                };
                (names, ret)
            }
            Expression::FunctionExpression(func) => {
                if func.params.rest.is_some() {
                    return None;
                }
                let mut names = Vec::with_capacity(func.params.items.len());
                for p in &func.params.items {
                    let BindingPattern::BindingIdentifier(id) = &p.pattern else {
                        return None;
                    };
                    names.push(id.name.as_str().to_string());
                }
                let ret = extract_single_return_expr(func.body.as_ref()?)?;
                (names, ret)
            }
            _ => return None,
        },
        TopLevelPureFn::FuncDecl(func) => {
            if func.params.rest.is_some() {
                return None;
            }
            let mut names = Vec::with_capacity(func.params.items.len());
            for p in &func.params.items {
                let BindingPattern::BindingIdentifier(id) = &p.pattern else {
                    return None;
                };
                names.push(id.name.as_str().to_string());
            }
            let ret = extract_single_return_expr(func.body.as_ref()?)?;
            (names, ret)
        }
    };

    let mut param_map = FxHashMap::default();
    for (i, name) in param_names.into_iter().enumerate() {
        let val = args.get(i).cloned().unwrap_or(IvyConstPrim::Undefined);
        param_map.insert(name, val);
    }
    eval_const_prim(ret_expr, Some(&param_map), None)
}

fn extract_single_return_expr<'a>(body: &'a FunctionBody<'a>) -> Option<&'a Expression<'a>> {
    if body.statements.len() != 1 {
        return None;
    }
    match &body.statements[0] {
        Statement::ReturnStatement(ret) => ret.argument.as_ref(),
        Statement::ExpressionStatement(es) => Some(&es.expression),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Main Module Analyzer
// ---------------------------------------------------------------------------

/// Analyze a parsed bundle/module with detected Angular Ivy bindings into `AngularModuleIr`.
pub fn analyze_angular_module(
    ctx: &AdapterContext<'_>,
    bindings: &AngularBindings,
    safe_prefix: &str,
) -> AngularModuleIr {
    let mut ir = AngularModuleIr::default();

    // Compute prelude insertion offset right after the last top-level import statement.
    let mut prelude_offset = 0usize;
    for stmt in &ctx.program.body {
        if let Statement::ImportDeclaration(imp) = stmt {
            prelude_offset = imp.span.end as usize;
        }
    }
    ir.prelude_insert_offset = prelude_offset;

    let mutated = collect_mutated_identifiers(ctx.program);
    let pure_env = build_top_level_pure_env(ctx, bindings, &mutated);

    // Pass A: Pure-function memoization folding (`ɵɵpureFunction0..8`).
    let folded_prim_map = analyze_pure_functions(ctx, bindings, &pure_env, safe_prefix, &mut ir);

    // Pass B: Repeated static `consts` / `TAttributes` hoisting.
    analyze_component_consts(ctx, bindings, safe_prefix, &mut ir);

    // Pass C: Dead debug metadata (`ɵsetClassDebugInfo`, `ɵsetClassMetadata`,
    // `ɵsetClassMetadataAsync`) & `ngDevMode`-guarded dev assertions.
    analyze_dead_metadata_and_dev_mode(ctx, bindings, &mut ir);

    // Pass D: Template static interpolation folding, `ɵɵpropertyInterpolate*` simplification,
    // `ɵɵadvance` coalescing, and dead `rf & 2` update block elimination.
    analyze_component_templates(ctx, bindings, &pure_env, &folded_prim_map, &mut ir);

    // Pass E: Static DI (`ɵɵdefineInjectable` / `ɵɵinject` / `ɵɵdirectiveInject`) analysis.
    analyze_static_di(ctx, bindings, safe_prefix, &mut ir);

    ir
}

// ---------------------------------------------------------------------------
// Pass A: `ɵɵpureFunction0..8` Folding
// ---------------------------------------------------------------------------

fn analyze_pure_functions<'a>(
    ctx: &'a AdapterContext<'a>,
    bindings: &AngularBindings,
    pure_env: &TopLevelPureEnv<'a>,
    safe_prefix: &str,
    ir: &mut AngularModuleIr,
) -> FxHashMap<ByteSpan, IvyConstPrim> {
    struct PureFnFinder<'a, 'b> {
        ctx: &'a AdapterContext<'a>,
        bindings: &'b AngularBindings,
        pure_env: &'b TopLevelPureEnv<'a>,
        safe_prefix: &'b str,
        scope: ScopeStack<'a>,
        counter: usize,
        folded: Vec<FoldedPureFnIr>,
        folded_prims: FxHashMap<ByteSpan, IvyConstPrim>,
        fallbacks: Vec<AngularFallbackError>,
    }

    impl<'a> Visit<'a> for PureFnFinder<'a, '_> {
        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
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
            if let Some(r) = &arrow.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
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

        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            // Walk children first so nested pureFunction calls fold bottom-up.
            walk::walk_call_expression(self, call);

            let Some(IvyInstruction::PureFunction(arity)) =
                resolve_call_instruction(call, self.bindings, self.ctx)
            else {
                return;
            };
            let call_sp = span_to_byte(call.span);
            if self
                .bindings
                .lib_stmt_spans
                .iter()
                .any(|s| s.contains(call_sp))
            {
                return;
            }

            let expected_no_this = 2 + arity as usize;
            if call.arguments.len() == expected_no_this + 1 {
                self.fallbacks.push(AngularFallbackError::ImpurePureFunction {
                    site: format!("ɵɵpureFunction{arity}"),
                    reason: "explicit thisArg passed",
                    span: Some(call_sp),
                });
                return;
            }
            if call.arguments.len() != expected_no_this {
                return;
            }

            // Arg 0: static non-negative integer `slotOffset`.
            let Some(slot_expr) = call.arguments[0].as_expression() else {
                return;
            };
            if get_static_uint_index(slot_expr).is_none() {
                return;
            }

            // Arg 2..2+arity: all arguments must be compile-time pure constants.
            let mut arg_srcs = Vec::with_capacity(arity as usize);
            let mut arg_prims: Option<Vec<IvyConstPrim>> = Some(Vec::with_capacity(arity as usize));
            for arg in &call.arguments[2..] {
                let Some(e) = arg.as_expression() else {
                    return;
                };
                let u = unwrap_parens_and_ts(e);
                let sp = span_to_byte(e.span());
                if let Some(prim) = self.folded_prims.get(&sp)
                    && let Some(lit) = prim.to_js_literal()
                {
                    arg_srcs.push(lit);
                    if let Some(ref mut ps) = arg_prims {
                        ps.push(prim.clone());
                    }
                    continue;
                }
                if is_pure_constant_literal(u) {
                    arg_srcs.push(slice_span(self.ctx.source, u.span()).to_string());
                    if let Some(ref mut ps) = arg_prims {
                        if let Some(p) = eval_const_prim(u, None, None) {
                            ps.push(p);
                        } else {
                            arg_prims = None;
                        }
                    }
                } else if let Expression::Identifier(id) = u
                    && !self.scope.is_shadowed(id.name.as_str())
                    && let Some(const_src) = self.pure_env.pure_const_srcs.get(id.name.as_str())
                {
                    arg_srcs.push(const_src.clone());
                    if let Some(ref mut ps) = arg_prims {
                        if let Some((p, _)) = self.pure_env.pure_prims.get(id.name.as_str()) {
                            ps.push(p.clone());
                        } else {
                            arg_prims = None;
                        }
                    }
                } else {
                    // Dynamic argument — leave untouched cleanly (not an error, just dynamic).
                    return;
                }
            }

            // Arg 1: `pureFn` must be closed & pure with zero `throw`.
            let Some(fn_arg) = call.arguments[1].as_expression() else {
                return;
            };
            let fn_u = unwrap_parens_and_ts(fn_arg);
            let (fn_node, fn_src) = if is_closed_pure_fn_expr(fn_u) {
                if expr_contains_throw(fn_u) {
                    self.fallbacks.push(AngularFallbackError::ImpurePureFunction {
                        site: format!("ɵɵpureFunction{arity}"),
                        reason: "function body contains throw statement",
                        span: Some(call_sp),
                    });
                    return;
                }
                (
                    TopLevelPureFn::Expr(fn_u),
                    slice_span(self.ctx.source, fn_u.span()).to_string(),
                )
            } else if let Expression::Identifier(id) = fn_u
                && !self.scope.is_shadowed(id.name.as_str())
                && let Some(&resolved) = self.pure_env.pure_fns.get(id.name.as_str())
            {
                let src = match resolved {
                    TopLevelPureFn::Expr(e) => slice_span(self.ctx.source, e.span()).to_string(),
                    TopLevelPureFn::FuncDecl(f) => slice_span(self.ctx.source, f.span).to_string(),
                };
                (resolved, src)
            } else {
                self.fallbacks.push(AngularFallbackError::ImpurePureFunction {
                    site: format!("ɵɵpureFunction{arity}"),
                    reason: "callee captures free variables or is not statically pure",
                    span: Some(call_sp),
                });
                return;
            };

            let folded_prim = arg_prims
                .as_deref()
                .and_then(|ps| try_eval_simple_pure_fn(fn_node, ps));
            if let Some(ref prim) = folded_prim {
                self.folded_prims.insert(call_sp, prim.clone());
            }

            let var_name = format!("{}_pf_{}", self.safe_prefix, self.counter);
            self.counter += 1;
            self.folded.push(FoldedPureFnIr {
                call_span: call_sp,
                arity,
                folded_prim,
                var_name,
                fn_src,
                arg_srcs,
            });
        }
    }

    let mut finder = PureFnFinder {
        ctx,
        bindings,
        pure_env,
        safe_prefix,
        scope: ScopeStack::new(),
        counter: 0,
        folded: Vec::new(),
        folded_prims: FxHashMap::default(),
        fallbacks: Vec::new(),
    };
    finder.visit_program(ctx.program);

    ir.folded_pure_fns.extend(finder.folded);
    ir.fallbacks.extend(finder.fallbacks);
    finder.folded_prims
}

// ---------------------------------------------------------------------------
// Pass B: Static `consts` / `TAttributes` Hoisting
// ---------------------------------------------------------------------------

fn analyze_component_consts(
    ctx: &AdapterContext<'_>,
    bindings: &AngularBindings,
    safe_prefix: &str,
    ir: &mut AngularModuleIr,
) {
    struct ConstsEntry {
        span: ByteSpan,
        key: String,
        literal_js: String,
    }

    struct ComponentConsts {
        whole: Option<ConstsEntry>,
        elements: Vec<ConstsEntry>,
    }

    struct ConstsCollector<'a, 'b> {
        ctx: &'a AdapterContext<'a>,
        bindings: &'b AngularBindings,
        components: Vec<ComponentConsts>,
    }

    impl<'a> Visit<'a> for ConstsCollector<'a, '_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            let call_sp = span_to_byte(call.span);
            if !self
                .bindings
                .lib_stmt_spans
                .iter()
                .any(|s| s.contains(call_sp))
                && resolve_call_instruction(call, self.bindings, self.ctx)
                    == Some(IvyInstruction::DefineComponent)
                && let Some(Expression::ObjectExpression(obj)) = call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .map(unwrap_parens)
                && let Some(consts_expr) = obj_get_prop(obj, "consts")
                && let Expression::ArrayExpression(arr) = unwrap_parens_and_ts(consts_expr)
            {
                let whole = try_eval_static_json(consts_expr).and_then(|v| {
                    let key = serde_json::to_string(&v).ok()?;
                    Some(ConstsEntry {
                        span: span_to_byte(consts_expr.span()),
                        literal_js: key.clone(),
                        key,
                    })
                });
                let mut elements = Vec::new();
                for el in &arr.elements {
                    let Some(el_expr) = el.as_expression() else {
                        continue;
                    };
                    if let Expression::ArrayExpression(inner) = unwrap_parens_and_ts(el_expr)
                        && !inner.elements.is_empty()
                        && let Some(v) = try_eval_static_json(el_expr)
                        && let Ok(key) = serde_json::to_string(&v)
                    {
                        elements.push(ConstsEntry {
                            span: span_to_byte(el_expr.span()),
                            literal_js: key.clone(),
                            key,
                        });
                    }
                }
                self.components.push(ComponentConsts { whole, elements });
            }
            walk::walk_call_expression(self, call);
        }
    }

    let mut collector = ConstsCollector {
        ctx,
        bindings,
        components: Vec::new(),
    };
    collector.visit_program(ctx.program);

    // 1. Group identical whole `consts` arrays across components (count >= 2).
    let mut whole_groups: BTreeMap<String, (String, Vec<ByteSpan>)> = BTreeMap::new();
    for comp in &collector.components {
        if let Some(w) = &comp.whole {
            let entry = whole_groups
                .entry(w.key.clone())
                .or_insert_with(|| (w.literal_js.clone(), Vec::new()));
            entry.1.push(w.span);
        }
    }

    let mut hoisted_whole_spans: FxHashSet<ByteSpan> = FxHashSet::default();
    let mut const_idx = 0usize;
    for (_, (literal_js, spans)) in whole_groups {
        if spans.len() >= 2 {
            for &sp in &spans {
                hoisted_whole_spans.insert(sp);
            }
            ir.hoisted_consts.push(HoistedConstArrayIr {
                var_name: format!("{safe_prefix}_consts_{const_idx}"),
                literal_js,
                target_spans: spans,
            });
            const_idx += 1;
        }
    }

    // 2. Group repeated individual `consts[i]` attribute arrays not inside an already-hoisted whole `consts`.
    let mut elem_groups: BTreeMap<String, (String, Vec<ByteSpan>)> = BTreeMap::new();
    for comp in &collector.components {
        if comp
            .whole
            .as_ref()
            .is_some_and(|w| hoisted_whole_spans.contains(&w.span))
        {
            continue;
        }
        for el in &comp.elements {
            let entry = elem_groups
                .entry(el.key.clone())
                .or_insert_with(|| (el.literal_js.clone(), Vec::new()));
            entry.1.push(el.span);
        }
    }

    for (_, (literal_js, spans)) in elem_groups {
        if spans.len() >= 2 {
            ir.hoisted_consts.push(HoistedConstArrayIr {
                var_name: format!("{safe_prefix}_c_{const_idx}"),
                literal_js,
                target_spans: spans,
            });
            const_idx += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Pass C: Dead Debug Metadata & `ngDevMode` Guards
// ---------------------------------------------------------------------------

/// Detect if the module explicitly enables `ngDevMode = true` (or `globalThis.ngDevMode = true`).
fn find_explicit_dev_mode_enable(program: &oxc_ast::ast::Program<'_>) -> Option<ByteSpan> {
    struct DevModeAssignFinder {
        found: Option<ByteSpan>,
    }

    impl<'a> Visit<'a> for DevModeAssignFinder {
        fn visit_variable_declarator(&mut self, decl: &oxc_ast::ast::VariableDeclarator<'a>) {
            if self.found.is_none()
                && let BindingPattern::BindingIdentifier(id) = &decl.id
                && id.name.as_str() == "ngDevMode"
                && let Some(init) = &decl.init
                && is_truthy_const_expr(init)
            {
                self.found = Some(span_to_byte(decl.span));
            }
            walk::walk_variable_declarator(self, decl);
        }

        fn visit_assignment_expression(&mut self, assign: &oxc_ast::ast::AssignmentExpression<'a>) {
            if self.found.is_none() {
                let is_dev_target = match &assign.left {
                    AssignmentTarget::AssignmentTargetIdentifier(id) => {
                        id.name.as_str() == "ngDevMode"
                    }
                    AssignmentTarget::StaticMemberExpression(me) => {
                        me.property.name.as_str() == "ngDevMode"
                    }
                    _ => false,
                };
                if is_dev_target && is_truthy_const_expr(&assign.right) {
                    self.found = Some(span_to_byte(assign.span));
                }
            }
            walk::walk_assignment_expression(self, assign);
        }
    }

    let mut f = DevModeAssignFinder { found: None };
    f.visit_program(program);
    f.found
}

/// Detect if the module explicitly disables `ngDevMode = false` (or `globalThis.ngDevMode = false`).
fn has_explicit_dev_mode_disable(program: &oxc_ast::ast::Program<'_>) -> bool {
    struct DevModeDisableFinder {
        found: bool,
    }

    impl<'a> Visit<'a> for DevModeDisableFinder {
        fn visit_variable_declarator(&mut self, decl: &oxc_ast::ast::VariableDeclarator<'a>) {
            if !self.found
                && let BindingPattern::BindingIdentifier(id) = &decl.id
                && id.name.as_str() == "ngDevMode"
                && let Some(init) = &decl.init
                && is_falsy_const_expr(init)
            {
                self.found = true;
            }
            walk::walk_variable_declarator(self, decl);
        }

        fn visit_assignment_expression(&mut self, assign: &oxc_ast::ast::AssignmentExpression<'a>) {
            if !self.found {
                let is_dev_target = match &assign.left {
                    AssignmentTarget::AssignmentTargetIdentifier(id) => {
                        id.name.as_str() == "ngDevMode"
                    }
                    AssignmentTarget::StaticMemberExpression(me) => {
                        me.property.name.as_str() == "ngDevMode"
                    }
                    _ => false,
                };
                if is_dev_target && is_falsy_const_expr(&assign.right) {
                    self.found = true;
                }
            }
            walk::walk_assignment_expression(self, assign);
        }
    }

    let mut f = DevModeDisableFinder { found: false };
    f.visit_program(program);
    f.found
}

fn is_truthy_const_expr(expr: &Expression<'_>) -> bool {
    eval_const_prim(expr, None, None).is_some_and(|v| js_to_bool(&v))
}

fn is_falsy_const_expr(expr: &Expression<'_>) -> bool {
    eval_const_prim(expr, None, None).is_some_and(|v| !js_to_bool(&v))
}

/// Match `typeof ngDevMode === "undefined" || ngDevMode`, `typeof ngDevMode > "u" || ngDevMode`,
/// `typeof ngDevMode !== "undefined" && ngDevMode`, `typeof ngDevMode < "u" && ngDevMode`,
/// or bare `ngDevMode`.
fn is_ng_dev_mode_guard_expr(expr: &Expression<'_>) -> bool {
    let u = unwrap_parens(expr);
    if let Expression::Identifier(id) = u {
        return id.name.as_str() == "ngDevMode";
    }
    if let Expression::LogicalExpression(log) = u {
        let right_is_dev = matches!(
            unwrap_parens(&log.right),
            Expression::Identifier(id) if id.name.as_str() == "ngDevMode"
        );
        let left_is_typeof_dev = is_typeof_ng_dev_mode_cmp(&log.left);
        if right_is_dev && left_is_typeof_dev {
            return matches!(log.operator, LogicalOperator::Or | LogicalOperator::And);
        }
    }
    false
}

fn is_typeof_ng_dev_mode_cmp(expr: &Expression<'_>) -> bool {
    let Expression::BinaryExpression(bin) = unwrap_parens(expr) else {
        return false;
    };
    let is_typeof_dev = |e: &Expression<'_>| {
        matches!(
            unwrap_parens(e),
            Expression::UnaryExpression(u)
                if u.operator == UnaryOperator::Typeof
                    && matches!(unwrap_parens(&u.argument), Expression::Identifier(id) if id.name.as_str() == "ngDevMode")
        )
    };
    let is_undef_or_u = |e: &Expression<'_>| {
        get_static_string(e).is_some_and(|s| s == "undefined" || s == "u")
    };
    (is_typeof_dev(&bin.left) && is_undef_or_u(&bin.right))
        || (is_typeof_dev(&bin.right) && is_undef_or_u(&bin.left))
}

/// Classify a statement or expression as a dead Angular metadata call or `ngDevMode` guard.
fn classify_dead_metadata_expr(
    expr: &Expression<'_>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'_>,
    allow_generic_dev_mode: bool,
) -> Option<DeadMetadataKind> {
    let u = unwrap_parens(expr);
    match u {
        Expression::CallExpression(call) => {
            match resolve_call_instruction(call, bindings, ctx) {
                Some(IvyInstruction::SetClassDebugInfo) => Some(DeadMetadataKind::ClassDebugInfo),
                Some(IvyInstruction::SetClassMetadata | IvyInstruction::SetClassMetadataAsync) => {
                    Some(DeadMetadataKind::ClassMetadata)
                }
                _ => {
                    // Check IIFE wrapper: `(() => { (typeof ngDevMode === "undefined" || ngDevMode) && i0.ɵsetClassMetadata(...); })()`
                    if call.arguments.is_empty() {
                        match unwrap_parens(&call.callee) {
                            Expression::ArrowFunctionExpression(arrow) => match &arrow.body {
                                ArrowFunctionBody::FunctionBody(fb) => {
                                    return classify_dead_iife_body(
                                        fb,
                                        bindings,
                                        ctx,
                                        allow_generic_dev_mode,
                                    );
                                }
                                other => {
                                    if let Some(expr) = other.as_expression() {
                                        return classify_dead_metadata_expr(
                                            expr,
                                            bindings,
                                            ctx,
                                            allow_generic_dev_mode,
                                        );
                                    }
                                }
                            },
                            Expression::FunctionExpression(func) => {
                                if let Some(fb) = &func.body {
                                    return classify_dead_iife_body(
                                        fb,
                                        bindings,
                                        ctx,
                                        allow_generic_dev_mode,
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    None
                }
            }
        }
        Expression::LogicalExpression(log)
            if log.operator == LogicalOperator::And && is_ng_dev_mode_guard_expr(&log.left) =>
        {
            if let Some(inner_kind) =
                classify_dead_metadata_expr(&log.right, bindings, ctx, allow_generic_dev_mode)
            {
                Some(inner_kind)
            } else if allow_generic_dev_mode {
                Some(DeadMetadataKind::NgDevModeGuard)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn classify_dead_iife_body(
    fb: &FunctionBody<'_>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'_>,
    allow_generic_dev_mode: bool,
) -> Option<DeadMetadataKind> {
    if fb.statements.is_empty() {
        return None;
    }
    let mut found_kind = None;
    for stmt in &fb.statements {
        match stmt {
            Statement::ExpressionStatement(es) => {
                let kind = classify_dead_metadata_expr(
                    &es.expression,
                    bindings,
                    ctx,
                    allow_generic_dev_mode,
                )?;
                found_kind = Some(kind);
            }
            Statement::IfStatement(ifs)
                if ifs.alternate.is_none()
                    && is_ng_dev_mode_guard_expr(&ifs.test)
                    && allow_generic_dev_mode =>
            {
                found_kind = Some(DeadMetadataKind::NgDevModeGuard);
            }
            _ => return None,
        }
    }
    found_kind
}

fn analyze_dead_metadata_and_dev_mode(
    ctx: &AdapterContext<'_>,
    bindings: &AngularBindings,
    ir: &mut AngularModuleIr,
) {
    let explicit_dev_enable = find_explicit_dev_mode_enable(ctx.program);
    // In JS/Angular, `typeof ngDevMode === "undefined" || ngDevMode` evaluates to
    // `true` unless `ngDevMode` is explicitly defined as falsy (`false` / `0`).
    // Only strip generic `ngDevMode`-guarded runtime assertions (like
    // `assertInInjectionContext`) when `ngDevMode` is proven falsy in the module;
    // compiler-only debug metadata (`ɵsetClassMetadata` / `ɵsetClassDebugInfo`) is
    // still stripped unconditionally.
    let allow_generic_dev_mode =
        explicit_dev_enable.is_none() && has_explicit_dev_mode_disable(ctx.program);
    if let Some(sp) = explicit_dev_enable {
        ir.fallbacks
            .push(AngularFallbackError::DevModeExplicitlyEnabled { span: Some(sp) });
    }

    struct DeadMetaVisitor<'a, 'b> {
        ctx: &'a AdapterContext<'a>,
        bindings: &'b AngularBindings,
        allow_generic_dev_mode: bool,
        edits: Vec<DeadMetadataEditIr>,
    }

    impl<'a> Visit<'a> for DeadMetaVisitor<'a, '_> {
        fn visit_statement(&mut self, stmt: &Statement<'a>) {
            let sp = span_to_byte(stmt.span());
            if self.bindings.lib_stmt_spans.iter().any(|s| s.contains(sp)) {
                return;
            }
            match stmt {
                Statement::ExpressionStatement(es) => {
                    if let Some(kind) = classify_dead_metadata_expr(
                        &es.expression,
                        self.bindings,
                        self.ctx,
                        self.allow_generic_dev_mode,
                    ) {
                        self.edits.push(DeadMetadataEditIr {
                            span: sp,
                            replacement: String::new(),
                            kind,
                        });
                        return;
                    }
                    if let Expression::SequenceExpression(seq) = unwrap_parens(&es.expression) {
                        let mut kinds = Vec::with_capacity(seq.expressions.len());
                        let mut all_dead = !seq.expressions.is_empty();
                        for expr in &seq.expressions {
                            let k = classify_dead_metadata_expr(
                                expr,
                                self.bindings,
                                self.ctx,
                                self.allow_generic_dev_mode,
                            );
                            if k.is_none() {
                                all_dead = false;
                            }
                            kinds.push(k);
                        }
                        if all_dead {
                            self.edits.push(DeadMetadataEditIr {
                                span: sp,
                                replacement: String::new(),
                                kind: kinds[0].unwrap_or(DeadMetadataKind::NgDevModeGuard),
                            });
                            return;
                        }
                        for (expr, kind_opt) in seq.expressions.iter().zip(kinds) {
                            if let Some(kind) = kind_opt {
                                self.edits.push(DeadMetadataEditIr {
                                    span: span_to_byte(expr.span()),
                                    replacement: "void 0".to_string(),
                                    kind,
                                });
                            }
                        }
                        return;
                    }
                }
                Statement::IfStatement(ifs) if is_ng_dev_mode_guard_expr(&ifs.test) => {
                    // Always strip `if (ngDevMode) { ɵsetClassMetadata(...); }` even if
                    // generic dev mode is disabled, or strip any `ngDevMode` guard in prod.
                    let only_debug_meta =
                        stmt_is_only_debug_metadata(&ifs.consequent, self.bindings, self.ctx);
                    if only_debug_meta || self.allow_generic_dev_mode {
                        let replacement = if let Some(alt) = &ifs.alternate {
                            slice_span(self.ctx.source, alt.span()).to_string()
                        } else {
                            String::new()
                        };
                        self.edits.push(DeadMetadataEditIr {
                            span: sp,
                            replacement,
                            kind: if only_debug_meta {
                                DeadMetadataKind::ClassMetadata
                            } else {
                                DeadMetadataKind::NgDevModeGuard
                            },
                        });
                        return;
                    }
                }
                _ => {}
            }
            walk::walk_statement(self, stmt);
        }
    }

    let mut visitor = DeadMetaVisitor {
        ctx,
        bindings,
        allow_generic_dev_mode,
        edits: Vec::new(),
    };
    visitor.visit_program(ctx.program);
    ir.dead_metadata.extend(visitor.edits);
}

fn stmt_is_only_debug_metadata(
    stmt: &Statement<'_>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'_>,
) -> bool {
    match stmt {
        Statement::BlockStatement(b) => {
            !b.body.is_empty()
                && b.body
                    .iter()
                    .all(|s| stmt_is_only_debug_metadata(s, bindings, ctx))
        }
        Statement::ExpressionStatement(es) => matches!(
            classify_dead_metadata_expr(&es.expression, bindings, ctx, false),
            Some(DeadMetadataKind::ClassDebugInfo | DeadMetadataKind::ClassMetadata)
        ),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Pass D: Template Static Interpolation, Property Simplification, Advance
// Coalescing & Dead `rf & 2` Block Elimination
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CreationTextSlot {
    call_span: ByteSpan,
    callee_src: String,
    initial_is_pure: bool,
}

enum RawGuardBlock<'a> {
    IfStmt {
        guard_span: ByteSpan,
        test_src: String,
        body_span: ByteSpan,
        stmts: Vec<&'a Statement<'a>>,
    },
    LogicalAndStmt {
        guard_span: ByteSpan,
        test_src: String,
        body_span: ByteSpan,
        exprs: Vec<&'a Expression<'a>>,
    },
    LogicalAndSeqExpr {
        /// Span to replace (either `cur.span` or `prev.end..cur.end` when deleting cleanly).
        guard_span: ByteSpan,
        delete_comma_span: Option<ByteSpan>,
        test_src: String,
        body_span: ByteSpan,
        exprs: Vec<&'a Expression<'a>>,
    },
}

fn match_rf_mask(test: &Expression<'_>, rf_name: &str, expected_mask: u32) -> bool {
    let u = unwrap_parens(test);
    match u {
        Expression::BinaryExpression(bin) => match bin.operator {
            BinaryOperator::BitwiseAnd => {
                let lhs_rf =
                    matches!(unwrap_parens(&bin.left), Expression::Identifier(id) if id.name.as_str() == rf_name);
                let rhs_rf =
                    matches!(unwrap_parens(&bin.right), Expression::Identifier(id) if id.name.as_str() == rf_name);
                let lhs_mask = get_static_uint_index(&bin.left) == Some(expected_mask as usize);
                let rhs_mask = get_static_uint_index(&bin.right) == Some(expected_mask as usize);
                (lhs_rf && rhs_mask) || (rhs_rf && lhs_mask)
            }
            BinaryOperator::StrictInequality | BinaryOperator::Inequality => {
                let lhs_zero = get_static_uint_index(&bin.left) == Some(0);
                let rhs_zero = get_static_uint_index(&bin.right) == Some(0);
                (rhs_zero && match_rf_mask(&bin.left, rf_name, expected_mask))
                    || (lhs_zero && match_rf_mask(&bin.right, rf_name, expected_mask))
            }
            _ => false,
        },
        _ => false,
    }
}

fn flatten_expr_list<'a>(expr: &'a Expression<'a>, out: &mut Vec<&'a Expression<'a>>) {
    match unwrap_parens(expr) {
        Expression::SequenceExpression(seq) => {
            for e in &seq.expressions {
                flatten_expr_list(e, out);
            }
        }
        other => out.push(other),
    }
}

fn extract_guard_blocks_from_expr<'a>(
    expr: &'a Expression<'a>,
    _outer_span: ByteSpan,
    rf_name: &str,
    source: &'a str,
) -> (Vec<RawGuardBlock<'a>>, Vec<RawGuardBlock<'a>>) {
    let mut create_blocks = Vec::new();
    let mut update_blocks = Vec::new();
    match unwrap_parens(expr) {
        Expression::LogicalExpression(log) if log.operator == LogicalOperator::And => {
            let is_create = match_rf_mask(&log.left, rf_name, 1);
            let is_update = match_rf_mask(&log.left, rf_name, 2);
            if is_create || is_update {
                let mut exprs = Vec::new();
                flatten_expr_list(&log.right, &mut exprs);
                let block = RawGuardBlock::LogicalAndSeqExpr {
                    guard_span: span_to_byte(expr.span()),
                    delete_comma_span: None,
                    test_src: slice_span(source, log.left.span()).to_string(),
                    body_span: span_to_byte(log.right.span()),
                    exprs,
                };
                if is_create {
                    create_blocks.push(block);
                } else {
                    update_blocks.push(block);
                }
            }
        }
        Expression::SequenceExpression(seq) => {
            for (idx, item) in seq.expressions.iter().enumerate() {
                if let Expression::LogicalExpression(log) = unwrap_parens(item)
                    && log.operator == LogicalOperator::And
                {
                    let is_create = match_rf_mask(&log.left, rf_name, 1);
                    let is_update = match_rf_mask(&log.left, rf_name, 2);
                    if is_create || is_update {
                        let mut exprs = Vec::new();
                        flatten_expr_list(&log.right, &mut exprs);
                        let delete_comma_span = if idx > 0 {
                            let prev_end = seq.expressions[idx - 1].span().end as usize;
                            Some(ByteSpan::new(prev_end, item.span().end as usize))
                        } else {
                            None
                        };
                        let block = RawGuardBlock::LogicalAndSeqExpr {
                            guard_span: span_to_byte(item.span()),
                            delete_comma_span,
                            test_src: slice_span(source, log.left.span()).to_string(),
                            body_span: span_to_byte(log.right.span()),
                            exprs,
                        };
                        if is_create {
                            create_blocks.push(block);
                        } else {
                            update_blocks.push(block);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    (create_blocks, update_blocks)
}

fn extract_guard_blocks<'a>(
    stmts: &'a [Statement<'a>],
    rf_name: &str,
    source: &'a str,
) -> (Vec<RawGuardBlock<'a>>, Vec<RawGuardBlock<'a>>) {
    let mut create_blocks = Vec::new();
    let mut update_blocks = Vec::new();

    for stmt in stmts {
        match stmt {
            Statement::IfStatement(ifs) if ifs.alternate.is_none() => {
                let is_create = match_rf_mask(&ifs.test, rf_name, 1);
                let is_update = match_rf_mask(&ifs.test, rf_name, 2);
                if !is_create && !is_update {
                    continue;
                }
                let inner_stmts: Vec<&'a Statement<'a>> = match &ifs.consequent {
                    Statement::BlockStatement(b) => b.body.iter().collect(),
                    other => vec![other],
                };
                let block = RawGuardBlock::IfStmt {
                    guard_span: span_to_byte(ifs.span),
                    test_src: slice_span(source, ifs.test.span()).to_string(),
                    body_span: span_to_byte(ifs.consequent.span()),
                    stmts: inner_stmts,
                };
                if is_create {
                    create_blocks.push(block);
                } else {
                    update_blocks.push(block);
                }
            }
            Statement::ExpressionStatement(es) => {
                match unwrap_parens(&es.expression) {
                    Expression::LogicalExpression(log) if log.operator == LogicalOperator::And => {
                        let is_create = match_rf_mask(&log.left, rf_name, 1);
                        let is_update = match_rf_mask(&log.left, rf_name, 2);
                        if is_create || is_update {
                            let mut exprs = Vec::new();
                            flatten_expr_list(&log.right, &mut exprs);
                            let block = RawGuardBlock::LogicalAndStmt {
                                guard_span: span_to_byte(es.span),
                                test_src: slice_span(source, log.left.span()).to_string(),
                                body_span: span_to_byte(log.right.span()),
                                exprs,
                            };
                            if is_create {
                                create_blocks.push(block);
                            } else {
                                update_blocks.push(block);
                            }
                        }
                    }
                    Expression::SequenceExpression(seq) => {
                        for (idx, item) in seq.expressions.iter().enumerate() {
                            if let Expression::LogicalExpression(log) = unwrap_parens(item)
                                && log.operator == LogicalOperator::And
                            {
                                let is_create = match_rf_mask(&log.left, rf_name, 1);
                                let is_update = match_rf_mask(&log.left, rf_name, 2);
                                if is_create || is_update {
                                    let mut exprs = Vec::new();
                                    flatten_expr_list(&log.right, &mut exprs);
                                    let delete_comma_span = if idx > 0 {
                                        let prev_end = seq.expressions[idx - 1].span().end as usize;
                                        Some(ByteSpan::new(prev_end, item.span().end as usize))
                                    } else {
                                        None
                                    };
                                    let block = RawGuardBlock::LogicalAndSeqExpr {
                                        guard_span: span_to_byte(item.span()),
                                        delete_comma_span,
                                        test_src: slice_span(source, log.left.span()).to_string(),
                                        body_span: span_to_byte(log.right.span()),
                                        exprs,
                                    };
                                    if is_create {
                                        create_blocks.push(block);
                                    } else {
                                        update_blocks.push(block);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    (create_blocks, update_blocks)
}

fn collect_creation_text_slots<'a>(
    create_blocks: &[RawGuardBlock<'a>],
    bindings: &AngularBindings,
    ctx: &AdapterContext<'a>,
) -> (FxHashMap<usize, CreationTextSlot>, FxHashSet<usize>) {
    let mut slots: FxHashMap<usize, CreationTextSlot> = FxHashMap::default();
    let mut ambiguous: FxHashSet<usize> = FxHashSet::default();

    let mut inspect_expr = |expr: &Expression<'a>| {
        let mut flat = Vec::new();
        flatten_expr_list(expr, &mut flat);
        for e in flat {
            let Expression::CallExpression(call) = unwrap_parens(e) else {
                continue;
            };
            if resolve_call_instruction(call, bindings, ctx) != Some(IvyInstruction::Text) {
                continue;
            }
            let Some(slot_expr) = call.arguments.first().and_then(Argument::as_expression) else {
                continue;
            };
            let Some(slot_idx) = get_static_uint_index(slot_expr) else {
                continue;
            };
            if slots.contains_key(&slot_idx) {
                ambiguous.insert(slot_idx);
                continue;
            }
            let initial_is_pure = match call.arguments.get(1) {
                None => true,
                Some(arg) => arg
                    .as_expression()
                    .is_some_and(is_pure_constant_literal),
            };
            slots.insert(
                slot_idx,
                CreationTextSlot {
                    call_span: span_to_byte(call.span),
                    callee_src: slice_span(ctx.source, call.callee.span()).to_string(),
                    initial_is_pure,
                },
            );
        }
    };

    for block in create_blocks {
        match block {
            RawGuardBlock::IfStmt { stmts, .. } => {
                for s in stmts {
                    if let Statement::ExpressionStatement(es) = s {
                        inspect_expr(&es.expression);
                    }
                }
            }
            RawGuardBlock::LogicalAndStmt { exprs, .. }
            | RawGuardBlock::LogicalAndSeqExpr { exprs, .. } => {
                for e in exprs {
                    inspect_expr(e);
                }
            }
        }
    }

    (slots, ambiguous)
}

/// Evaluate `ɵɵtextInterpolate` / `ɵɵtextInterpolate1..8` / `ɵɵtextInterpolateV` with pure constant args.
fn try_fold_text_interpolate(
    instr: IvyInstruction,
    call: &CallExpression<'_>,
    pure_env: &TopLevelPureEnv<'_>,
    folded_prims: &FxHashMap<ByteSpan, IvyConstPrim>,
    scope: &ScopeStack<'_>,
) -> Option<String> {
    let env_tuple = Some((pure_env, folded_prims, scope));
    match instr {
        IvyInstruction::TextInterpolate(0) => {
            if call.arguments.len() != 1 {
                return None;
            }
            let v = eval_const_prim(call.arguments[0].as_expression()?, None, env_tuple)?;
            v.render_stringify()
        }
        IvyInstruction::TextInterpolate(n) => {
            let n = n as usize;
            let len = call.arguments.len();
            if len != 2 * n && len != 2 * n + 1 {
                return None;
            }
            let mut out = String::new();
            for (i, arg) in call.arguments.iter().enumerate() {
                let expr = arg.as_expression()?;
                if i % 2 == 0 {
                    // Static prefix / infix / suffix string literal
                    let s = get_static_string(expr)?;
                    out.push_str(&s);
                } else {
                    let v = eval_const_prim(expr, None, env_tuple)?;
                    out.push_str(&v.render_stringify()?);
                }
            }
            Some(out)
        }
        IvyInstruction::TextInterpolateV => {
            if call.arguments.len() != 1 {
                return None;
            }
            let Expression::ArrayExpression(arr) =
                unwrap_parens_and_ts(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            let mut out = String::new();
            for (i, el) in arr.elements.iter().enumerate() {
                let expr = el.as_expression()?;
                if i % 2 == 0 {
                    let s = get_static_string(expr)?;
                    out.push_str(&s);
                } else {
                    let v = eval_const_prim(expr, None, env_tuple)?;
                    out.push_str(&v.render_stringify()?);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Evaluate `ɵɵpropertyInterpolate` / `ɵɵpropertyInterpolate1..8` / `ɵɵpropertyInterpolateV`
/// when prop name and all interpolated arguments are compile-time constants.
fn try_fold_property_interpolate(
    instr: IvyInstruction,
    call: &CallExpression<'_>,
    pure_env: &TopLevelPureEnv<'_>,
    folded_prims: &FxHashMap<ByteSpan, IvyConstPrim>,
    scope: &ScopeStack<'_>,
) -> Option<(String, String)> {
    let env_tuple = Some((pure_env, folded_prims, scope));
    let prop_name = get_static_string(call.arguments.first()?.as_expression()?)?;
    match instr {
        IvyInstruction::PropertyInterpolate(0) => {
            if call.arguments.len() != 2 {
                return None;
            }
            let v = eval_const_prim(call.arguments[1].as_expression()?, None, env_tuple)?;
            Some((prop_name, v.render_stringify()?))
        }
        IvyInstruction::PropertyInterpolate(n) => {
            let n = n as usize;
            // (propName, prefix, v0, ..., suffix?) -> 1 + 2*n or 1 + 2*n + 1 args (no sanitizer)
            let len = call.arguments.len();
            if len != 1 + 2 * n && len != 2 + 2 * n {
                return None;
            }
            let mut out = String::new();
            for (i, arg) in call.arguments[1..].iter().enumerate() {
                let expr = arg.as_expression()?;
                if i % 2 == 0 {
                    let s = get_static_string(expr)?;
                    out.push_str(&s);
                } else {
                    let v = eval_const_prim(expr, None, env_tuple)?;
                    out.push_str(&v.render_stringify()?);
                }
            }
            Some((prop_name, out))
        }
        IvyInstruction::PropertyInterpolateV => {
            if call.arguments.len() != 2 {
                return None;
            }
            let Expression::ArrayExpression(arr) =
                unwrap_parens_and_ts(call.arguments[1].as_expression()?)
            else {
                return None;
            };
            let mut out = String::new();
            for (i, el) in arr.elements.iter().enumerate() {
                let expr = el.as_expression()?;
                if i % 2 == 0 {
                    let s = get_static_string(expr)?;
                    out.push_str(&s);
                } else {
                    let v = eval_const_prim(expr, None, env_tuple)?;
                    out.push_str(&v.render_stringify()?);
                }
            }
            Some((prop_name, out))
        }
        _ => None,
    }
}

fn analyze_component_templates<'a>(
    ctx: &'a AdapterContext<'a>,
    bindings: &AngularBindings,
    pure_env: &TopLevelPureEnv<'a>,
    folded_prims: &FxHashMap<ByteSpan, IvyConstPrim>,
    ir: &mut AngularModuleIr,
) {
    struct ComponentFinder<'a, 'b> {
        ctx: &'a AdapterContext<'a>,
        bindings: &'b AngularBindings,
        pure_env: &'b TopLevelPureEnv<'a>,
        folded_prims: &'b FxHashMap<ByteSpan, IvyConstPrim>,
        ir: &'b mut AngularModuleIr,
        seen_fn_spans: FxHashSet<ByteSpan>,
    }

    impl<'a> ComponentFinder<'a, '_> {
        fn process_template_fn(
            &mut self,
            comp_name: &str,
            fn_span: ByteSpan,
            rf_name: &str,
            params_scope: &[String],
            stmts: &[Statement<'_>],
        ) {
            if !self.seen_fn_spans.insert(fn_span) {
                return;
            }
            let (create_blocks, update_blocks) =
                extract_guard_blocks(stmts, rf_name, self.ctx.source);
            if update_blocks.is_empty() {
                return;
            }
            let (creation_text_slots, ambiguous_slots) = if create_blocks.len() == 1 {
                collect_creation_text_slots(&create_blocks, self.bindings, self.ctx)
            } else {
                (FxHashMap::default(), FxHashSet::default())
            };

            let mut scope = ScopeStack::new();
            for p in params_scope {
                scope.push(p.as_str());
            }
            push_stmt_decl_names(stmts, &mut scope);

            let can_track_from_zero = update_blocks.len() == 1;
            for ub in update_blocks {
                analyze_single_update_block(
                    comp_name,
                    ub,
                    can_track_from_zero,
                    &creation_text_slots,
                    &ambiguous_slots,
                    self.bindings,
                    self.ctx,
                    self.pure_env,
                    self.folded_prims,
                    &scope,
                    self.ir,
                );
            }
        }

        fn process_func(&mut self, comp_name: &str, f: &Function<'_>) {
            let Some(first_param) = f.params.items.first() else {
                return;
            };
            let BindingPattern::BindingIdentifier(rf_id) = &first_param.pattern else {
                return;
            };
            let Some(body) = &f.body else {
                return;
            };
            let ps: Vec<String> = f
                .params
                .items
                .iter()
                .filter_map(|p| match &p.pattern {
                    BindingPattern::BindingIdentifier(id) => Some(id.name.as_str().to_string()),
                    _ => None,
                })
                .collect();
            self.process_template_fn(
                comp_name,
                span_to_byte(f.span),
                rf_id.name.as_str(),
                &ps,
                &body.statements,
            );
        }

        fn process_arrow(
            &mut self,
            comp_name: &str,
            a: &oxc_ast::ast::ArrowFunctionExpression<'_>,
        ) {
            let Some(first_param) = a.params.items.first() else {
                return;
            };
            let BindingPattern::BindingIdentifier(rf_id) = &first_param.pattern else {
                return;
            };
            let ps: Vec<String> = a
                .params
                .items
                .iter()
                .filter_map(|p| match &p.pattern {
                    BindingPattern::BindingIdentifier(id) => Some(id.name.as_str().to_string()),
                    _ => None,
                })
                .collect();
            match &a.body {
                ArrowFunctionBody::FunctionBody(body) => {
                    self.process_template_fn(
                        comp_name,
                        span_to_byte(a.span),
                        rf_id.name.as_str(),
                        &ps,
                        &body.statements,
                    );
                }
                other => {
                    let Some(expr) = other.as_expression() else {
                        return;
                    };
                    if !self.seen_fn_spans.insert(span_to_byte(a.span)) {
                        return;
                    }
                    let (create_blocks, update_blocks) = extract_guard_blocks_from_expr(
                        expr,
                        span_to_byte(expr.span()),
                        rf_id.name.as_str(),
                        self.ctx.source,
                    );
                    if update_blocks.is_empty() {
                        return;
                    }
                    let (creation_text_slots, ambiguous_slots) = if create_blocks.len() == 1 {
                        collect_creation_text_slots(&create_blocks, self.bindings, self.ctx)
                    } else {
                        (FxHashMap::default(), FxHashSet::default())
                    };
                    let mut scope = ScopeStack::new();
                    for p in &ps {
                        scope.push(p.as_str());
                    }
                    let can_track_from_zero = update_blocks.len() == 1;
                    for ub in update_blocks {
                        analyze_single_update_block(
                            comp_name,
                            ub,
                            can_track_from_zero,
                            &creation_text_slots,
                            &ambiguous_slots,
                            self.bindings,
                            self.ctx,
                            self.pure_env,
                            self.folded_prims,
                            &scope,
                            self.ir,
                        );
                    }
                }
            }
        }
    }

    impl<'a> Visit<'a> for ComponentFinder<'a, '_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            let call_sp = span_to_byte(call.span);
            if !self
                .bindings
                .lib_stmt_spans
                .iter()
                .any(|s| s.contains(call_sp))
                && resolve_call_instruction(call, self.bindings, self.ctx)
                    == Some(IvyInstruction::DefineComponent)
                && let Some(Expression::ObjectExpression(obj)) = call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .map(unwrap_parens)
                && let Some(tpl_expr) = obj_get_prop(obj, "template")
            {
                let comp_name = obj_get_prop(obj, "type")
                    .and_then(|e| match unwrap_parens(e) {
                        Expression::Identifier(id) => Some(id.name.as_str().to_string()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "<anonymous>".to_string());

                match unwrap_parens_and_ts(tpl_expr) {
                    Expression::FunctionExpression(fe) => self.process_func(&comp_name, fe),
                    Expression::ArrowFunctionExpression(ae) => self.process_arrow(&comp_name, ae),
                    Expression::Identifier(id) => {
                        if let Some(&tfn) = self.pure_env.top_level_fns.get(id.name.as_str()) {
                            match tfn {
                                TopLevelTemplateFn::FuncDecl(f)
                                | TopLevelTemplateFn::FuncExpr(f) => {
                                    self.process_func(&comp_name, f);
                                }
                                TopLevelTemplateFn::Arrow(a) => self.process_arrow(&comp_name, a),
                            }
                        }
                    }
                    _ => {}
                }
            }
            walk::walk_call_expression(self, call);
        }
    }

    let mut comp_finder = ComponentFinder {
        ctx,
        bindings,
        pure_env,
        folded_prims,
        ir,
        seen_fn_spans: FxHashSet::default(),
    };
    comp_finder.visit_program(ctx.program);
}

#[allow(clippy::too_many_arguments)]
fn analyze_single_update_block<'a>(
    component_name: &str,
    ub: RawGuardBlock<'a>,
    can_track_from_zero: bool,
    creation_text_slots: &FxHashMap<usize, CreationTextSlot>,
    ambiguous_slots: &FxHashSet<usize>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'a>,
    pure_env: &TopLevelPureEnv<'a>,
    folded_prims: &FxHashMap<ByteSpan, IvyConstPrim>,
    scope: &ScopeStack<'_>,
    ir: &mut AngularModuleIr,
) {
    let (guard_span, delete_comma_span, guard_test_src, body_span, style, raw_units): (
        ByteSpan,
        Option<ByteSpan>,
        String,
        ByteSpan,
        UpdateBlockStyle,
        Vec<RawUpdateUnit<'a>>,
    ) = match ub {
        RawGuardBlock::IfStmt {
            guard_span,
            test_src,
            body_span,
            stmts,
        } => {
            let mut units = Vec::new();
            for s in stmts {
                if let Statement::ExpressionStatement(es) = s {
                    let mut exprs = Vec::new();
                    flatten_expr_list(&es.expression, &mut exprs);
                    if exprs.len() > 1 {
                        for e in exprs {
                            units.push(RawUpdateUnit::Expr(e));
                        }
                    } else {
                        units.push(RawUpdateUnit::ExprStmt(s, &es.expression));
                    }
                } else {
                    units.push(RawUpdateUnit::OtherStmt(s));
                }
            }
            (
                guard_span,
                None,
                test_src,
                body_span,
                UpdateBlockStyle::IfStatement,
                units,
            )
        }
        RawGuardBlock::LogicalAndStmt {
            guard_span,
            test_src,
            body_span,
            exprs,
        } => (
            guard_span,
            None,
            test_src,
            body_span,
            UpdateBlockStyle::LogicalAndStmt,
            exprs.into_iter().map(RawUpdateUnit::Expr).collect(),
        ),
        RawGuardBlock::LogicalAndSeqExpr {
            guard_span,
            delete_comma_span,
            test_src,
            body_span,
            exprs,
        } => (
            guard_span,
            delete_comma_span,
            test_src,
            body_span,
            UpdateBlockStyle::LogicalAndSeqExpr,
            exprs.into_iter().map(RawUpdateUnit::Expr).collect(),
        ),
    };

    // Pre-scan: count how many `ɵɵtextInterpolate*` target each tracked slot so we never fold a
    // slot written multiple times in the same update pass.
    let mut slot_write_counts: FxHashMap<usize, usize> = FxHashMap::default();
    if can_track_from_zero {
        let mut sim_idx: Option<usize> = Some(0);
        for unit in &raw_units {
            let Some(expr) = unit.as_expr() else {
                sim_idx = None;
                continue;
            };
            let Expression::CallExpression(call) = unwrap_parens(expr) else {
                sim_idx = None;
                continue;
            };
            match resolve_call_instruction(call, bindings, ctx) {
                Some(IvyInstruction::Advance) => {
                    let delta = extract_advance_delta(call);
                    sim_idx = match (sim_idx, delta) {
                        (Some(cur), Some(d)) => cur.checked_add(d),
                        _ => None,
                    };
                }
                Some(IvyInstruction::Select) => {
                    sim_idx = call
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .and_then(get_static_uint_index);
                }
                Some(IvyInstruction::TextInterpolate(_) | IvyInstruction::TextInterpolateV) => {
                    if let Some(slot) = sim_idx {
                        *slot_write_counts.entry(slot).or_insert(0) += 1;
                    }
                }
                Some(instr) if instr.preserves_selected_index() => {}
                _ => {
                    sim_idx = None;
                }
            }
        }
    }

    let mut selected_idx: Option<usize> = if can_track_from_zero { Some(0) } else { None };
    let mut items: Vec<UpdateItemIr> = Vec::with_capacity(raw_units.len());
    let mut folded_interpolations = 0usize;
    let mut simplified_properties = 0usize;
    let mut local_text_folds: Vec<CreationTextFoldIr> = Vec::new();
    let mut reported_dynamic_bailout = false;

    for unit in &raw_units {
        let Some(expr) = unit.as_expr() else {
            selected_idx = None;
            items.push(UpdateItemIr::Preserved {
                span: unit.span(),
                is_expr: false,
            });
            continue;
        };

        let Expression::CallExpression(call) = unwrap_parens(expr) else {
            selected_idx = None;
            items.push(UpdateItemIr::Preserved {
                span: unit.span(),
                is_expr: unit.is_expr_only(),
            });
            continue;
        };

        match resolve_call_instruction(call, bindings, ctx) {
            Some(IvyInstruction::Advance) => {
                if let Some(delta) = extract_advance_delta(call) {
                    selected_idx = selected_idx.and_then(|c| c.checked_add(delta));
                    items.push(UpdateItemIr::StaticAdvance {
                        callee_src: slice_span(ctx.source, call.callee.span()).to_string(),
                        delta,
                        span: span_to_byte(call.span),
                    });
                } else {
                    selected_idx = None;
                    if !reported_dynamic_bailout {
                        reported_dynamic_bailout = true;
                        ir.fallbacks.push(AngularFallbackError::DynamicTemplateUpdate {
                            component: component_name.to_string(),
                            reason: "dynamic ɵɵadvance() argument",
                            span: Some(span_to_byte(call.span)),
                        });
                    }
                    items.push(UpdateItemIr::Preserved {
                        span: unit.span(),
                        is_expr: unit.is_expr_only(),
                    });
                }
            }
            Some(IvyInstruction::Select) => {
                selected_idx = call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .and_then(get_static_uint_index);
                items.push(UpdateItemIr::Preserved {
                    span: unit.span(),
                    is_expr: unit.is_expr_only(),
                });
            }
            Some(instr @ (IvyInstruction::TextInterpolate(_) | IvyInstruction::TextInterpolateV)) => {
                if let Some(folded_str) =
                    try_fold_text_interpolate(instr, call, pure_env, folded_prims, scope)
                {
                    if let Some(slot) = selected_idx {
                        if ambiguous_slots.contains(&slot)
                            || slot_write_counts.get(&slot).copied().unwrap_or(0) != 1
                        {
                            ir.fallbacks.push(AngularFallbackError::UnsafeTextSlot {
                                component: component_name.to_string(),
                                slot,
                                reason: "slot has multiple writes or ambiguous declaration",
                                span: Some(span_to_byte(call.span)),
                            });
                            items.push(UpdateItemIr::Preserved {
                                span: unit.span(),
                                is_expr: unit.is_expr_only(),
                            });
                        } else if let Some(creation_slot) = creation_text_slots.get(&slot) {
                            if creation_slot.initial_is_pure {
                                local_text_folds.push(CreationTextFoldIr {
                                    call_span: creation_slot.call_span,
                                    callee_src: creation_slot.callee_src.clone(),
                                    slot_index: slot,
                                    folded_value: folded_str,
                                });
                                folded_interpolations += 1;
                                // Do NOT push to `items` — this update call is eliminated!
                            } else {
                                ir.fallbacks.push(AngularFallbackError::UnsafeTextSlot {
                                    component: component_name.to_string(),
                                    slot,
                                    reason: "creation-mode ɵɵtext has side-effectful initial value",
                                    span: Some(creation_slot.call_span),
                                });
                                items.push(UpdateItemIr::Preserved {
                                    span: unit.span(),
                                    is_expr: unit.is_expr_only(),
                                });
                            }
                        } else {
                            // Slot isn't a top-level `ɵɵtext(slot)` in `rf & 1` — bail safely!
                            ir.fallbacks.push(AngularFallbackError::UnsafeTextSlot {
                                component: component_name.to_string(),
                                slot,
                                reason: "matching creation-mode ɵɵtext(slot) not found at top level",
                                span: Some(span_to_byte(call.span)),
                            });
                            items.push(UpdateItemIr::Preserved {
                                span: unit.span(),
                                is_expr: unit.is_expr_only(),
                            });
                        }
                    } else {
                        items.push(UpdateItemIr::Preserved {
                            span: unit.span(),
                            is_expr: unit.is_expr_only(),
                        });
                    }
                } else {
                    // Dynamic interpolation — keep as-is!
                    items.push(UpdateItemIr::Preserved {
                        span: unit.span(),
                        is_expr: unit.is_expr_only(),
                    });
                }
            }
            Some(
                instr @ (IvyInstruction::PropertyInterpolate(_)
                | IvyInstruction::PropertyInterpolateV),
            ) => {
                if let Some((prop_name, folded_value)) =
                    try_fold_property_interpolate(instr, call, pure_env, folded_prims, scope)
                    && let Some(prop_callee) =
                        resolve_property_callee(&call.callee, bindings, ctx.source)
                {
                    simplified_properties += 1;
                    items.push(UpdateItemIr::SimplifiedProperty {
                        property_callee_src: prop_callee,
                        prop_name,
                        folded_value,
                        span: span_to_byte(call.span),
                    });
                } else {
                    items.push(UpdateItemIr::Preserved {
                        span: unit.span(),
                        is_expr: unit.is_expr_only(),
                    });
                }
            }
            Some(instr) if instr.preserves_selected_index() => {
                items.push(UpdateItemIr::Preserved {
                    span: unit.span(),
                    is_expr: unit.is_expr_only(),
                });
            }
            _ => {
                selected_idx = None;
                items.push(UpdateItemIr::Preserved {
                    span: unit.span(),
                    is_expr: unit.is_expr_only(),
                });
            }
        }
    }

    let was_originally_empty = raw_units.is_empty();
    let (optimized_items, coalesced_advances) = optimize_update_items(items);

    let changed = folded_interpolations > 0
        || coalesced_advances > 0
        || simplified_properties > 0
        || (was_originally_empty && optimized_items.is_empty());

    if !changed {
        return;
    }

    ir.text_folds.extend(local_text_folds);

    // If an entire `rf & 2 && (...)` trailing element inside a sequence expression became empty,
    // delete `, rf & 2 && (...)` cleanly!
    let (effective_span, effective_style) =
        if optimized_items.is_empty() && style == UpdateBlockStyle::LogicalAndSeqExpr {
            if let Some(comma_sp) = delete_comma_span {
                (comma_sp, UpdateBlockStyle::LogicalAndStmt)
            } else {
                (guard_span, style)
            }
        } else {
            (guard_span, style)
        };

    ir.update_blocks.push(UpdateBlockOptIr {
        component_name: component_name.to_string(),
        guard_span: effective_span,
        guard_test_src,
        body_span,
        style: effective_style,
        items: optimized_items,
        folded_interpolations,
        coalesced_advances,
        simplified_properties,
    });
}

enum RawUpdateUnit<'a> {
    ExprStmt(&'a Statement<'a>, &'a Expression<'a>),
    Expr(&'a Expression<'a>),
    OtherStmt(&'a Statement<'a>),
}

impl<'a> RawUpdateUnit<'a> {
    fn as_expr(&self) -> Option<&'a Expression<'a>> {
        match self {
            Self::ExprStmt(_, e) | Self::Expr(e) => Some(e),
            Self::OtherStmt(_) => None,
        }
    }

    fn span(&self) -> ByteSpan {
        match self {
            Self::ExprStmt(s, _) | Self::OtherStmt(s) => span_to_byte(s.span()),
            Self::Expr(e) => span_to_byte(e.span()),
        }
    }

    fn is_expr_only(&self) -> bool {
        matches!(self, Self::Expr(_))
    }
}

fn extract_advance_delta(call: &CallExpression<'_>) -> Option<usize> {
    if call.arguments.is_empty() {
        return Some(1);
    }
    if call.arguments.len() != 1 {
        return None;
    }
    get_static_uint_index(call.arguments[0].as_expression()?)
}

// ---------------------------------------------------------------------------
// Pass E: Static DI (`ɵɵdefineInjectable` / `ɵɵinject` / `ɵɵdirectiveInject`)
// ---------------------------------------------------------------------------

struct CandidateService<'a> {
    class_name: String,
    class_stmt_span: ByteSpan,
    class_node: &'a Class<'a>,
    is_exported: bool,
    has_root_prov: bool,
    prov_span: Option<ByteSpan>,
    inline_factory_expr: Option<&'a Expression<'a>>,
    external_fac_expr: Option<&'a Expression<'a>>,
    metadata_stmt_spans: Vec<ByteSpan>,
}

fn analyze_static_di<'a>(
    ctx: &'a AdapterContext<'a>,
    bindings: &AngularBindings,
    safe_prefix: &str,
    ir: &mut AngularModuleIr,
) {
    // 1. Collect all top-level classes and their `ɵfac` / `ɵprov` definitions.
    let mut candidates: FxHashMap<String, CandidateService<'a>> = FxHashMap::default();
    let mut class_order: Vec<String> = Vec::new();
    let mut exported_names: FxHashSet<String> = FxHashSet::default();

    for stmt in &ctx.program.body {
        let sp = span_to_byte(stmt.span());
        if bindings.lib_stmt_spans.contains(&sp) {
            continue;
        }
        match stmt {
            Statement::ClassDeclaration(cls) => {
                if let Some(id) = &cls.id {
                    let name = id.name.as_str().to_string();
                    class_order.push(name.clone());
                    let mut cand = CandidateService {
                        class_name: name.clone(),
                        class_stmt_span: sp,
                        class_node: cls,
                        is_exported: false,
                        has_root_prov: false,
                        prov_span: None,
                        inline_factory_expr: None,
                        external_fac_expr: None,
                        metadata_stmt_spans: Vec::new(),
                    };
                    inspect_class_static_di_props(&mut cand, bindings, ctx);
                    candidates.insert(name, cand);
                }
            }
            Statement::VariableDeclaration(vd) if vd.declarations.len() == 1 => {
                let decl = &vd.declarations[0];
                if let BindingPattern::BindingIdentifier(id) = &decl.id
                    && let Some(init) = &decl.init
                    && let Expression::ClassExpression(cls) = unwrap_parens_and_ts(init)
                {
                    let name = id.name.as_str().to_string();
                    class_order.push(name.clone());
                    let mut cand = CandidateService {
                        class_name: name.clone(),
                        class_stmt_span: sp,
                        class_node: cls,
                        is_exported: false,
                        has_root_prov: false,
                        prov_span: None,
                        inline_factory_expr: None,
                        external_fac_expr: None,
                        metadata_stmt_spans: Vec::new(),
                    };
                    inspect_class_static_di_props(&mut cand, bindings, ctx);
                    candidates.insert(name, cand);
                }
            }
            Statement::ExportDeclaration(exp) => {
                if let Declaration::ClassDeclaration(cls) = &exp.declaration
                    && let Some(id) = &cls.id
                {
                    let name = id.name.as_str().to_string();
                    exported_names.insert(name.clone());
                    class_order.push(name.clone());
                    let mut cand = CandidateService {
                        class_name: name.clone(),
                        class_stmt_span: sp,
                        class_node: cls,
                        is_exported: true,
                        has_root_prov: false,
                        prov_span: None,
                        inline_factory_expr: None,
                        external_fac_expr: None,
                        metadata_stmt_spans: Vec::new(),
                    };
                    inspect_class_static_di_props(&mut cand, bindings, ctx);
                    candidates.insert(name, cand);
                }
            }
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    let local = spec.local.name().as_str();
                    exported_names.insert(local.to_string());
                }
            }
            Statement::ExportDefaultDeclaration(exp) => {
                match &exp.declaration {
                    oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(cls) => {
                        if let Some(id) = &cls.id {
                            exported_names.insert(id.name.as_str().to_string());
                        }
                    }
                    other => {
                        if let Some(Expression::Identifier(id)) =
                            other.as_expression().map(unwrap_parens)
                        {
                            exported_names.insert(id.name.as_str().to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // 2. Attach post-class static assignments (`Svc.ɵfac = ...;`, `Svc.ɵprov = ɵɵdefineInjectable(...)`).
    for stmt in &ctx.program.body {
        let sp = span_to_byte(stmt.span());
        if bindings.lib_stmt_spans.contains(&sp) {
            continue;
        }
        let Statement::ExpressionStatement(es) = stmt else {
            continue;
        };
        let Expression::AssignmentExpression(assign) = unwrap_parens(&es.expression) else {
            continue;
        };
        let AssignmentTarget::StaticMemberExpression(me) = &assign.left else {
            continue;
        };
        let Expression::Identifier(cls_id) = unwrap_parens(&me.object) else {
            continue;
        };
        let Some(cand) = candidates.get_mut(cls_id.name.as_str()) else {
            continue;
        };
        match me.property.name.as_str() {
            "ɵfac" => {
                cand.external_fac_expr = Some(&assign.right);
                cand.metadata_stmt_spans.push(sp);
            }
            "ɵprov" => {
                if let Some((is_root, fac)) =
                    parse_define_injectable(&assign.right, &cand.class_name, bindings, ctx)
                {
                    if is_root {
                        cand.has_root_prov = true;
                        cand.prov_span = Some(sp);
                        cand.inline_factory_expr = fac;
                    }
                    cand.metadata_stmt_spans.push(sp);
                }
            }
            _ => {}
        }
    }

    // Filter down to classes that actually have `ɵprov` with `providedIn: "root"`.
    let root_service_names: Vec<String> = class_order
        .into_iter()
        .filter(|name| candidates.get(name).is_some_and(|c| c.has_root_prov))
        .collect();

    if root_service_names.is_empty() {
        return;
    }

    let root_set: FxHashSet<String> = root_service_names.iter().cloned().collect();

    // 3. Scan every reference to each root service across the entire program (with lexical shadowing!).
    let dead_meta_spans: Vec<ByteSpan> = ir.dead_metadata.iter().map(|d| d.span).collect();
    let ref_report = scan_service_references(ctx, bindings, &candidates, &root_set, &dead_meta_spans);

    // 4. Evaluate soundness and emit `DeadService` / `SingletonFastPath` / `Fallback`.
    let mut svc_counter = 0usize;
    for name in root_service_names {
        let Some(cand) = candidates.get(&name) else {
            continue;
        };
        let is_exported = cand.is_exported || exported_names.contains(&name);
        let refs = ref_report.get(&name);
        let direct_injects = refs.map(|r| r.direct_inject_spans.clone()).unwrap_or_default();
        let escapes = refs.map(|r| r.escape_count).unwrap_or(0);

        if let Err(reason) = verify_pure_zero_dep_service(cand, bindings, ctx) {
            if !direct_injects.is_empty() || escapes == 0 {
                ir.fallbacks.push(AngularFallbackError::UnsafeStaticService {
                    service: name,
                    reason: reason.as_str(),
                    span: cand.prov_span.or(Some(cand.class_stmt_span)),
                });
            }
            continue;
        }

        if is_exported {
            if !direct_injects.is_empty() {
                ir.fallbacks.push(AngularFallbackError::UnsafeStaticService {
                    service: name,
                    reason: "service is exported and may be overridden externally",
                    span: Some(cand.class_stmt_span),
                });
            }
            continue;
        }

        if escapes > 0 {
            if !direct_injects.is_empty() {
                ir.fallbacks.push(AngularFallbackError::UnsafeStaticService {
                    service: name,
                    reason: "service escapes to providers/dynamic DI or non-inject reference",
                    span: Some(cand.class_stmt_span),
                });
            }
            continue;
        }

        if direct_injects.is_empty() {
            // Unreferenced non-exported pure root service -> dead service erasure!
            let mut delete_spans = vec![cand.class_stmt_span];
            delete_spans.extend(cand.metadata_stmt_spans.iter().copied());
            ir.static_services.push(StaticServiceOptIr::DeadService {
                class_name: name,
                span: cand.class_stmt_span,
                delete_spans,
            });
        } else {
            // Closed-world pure zero-dep root singleton -> O(1) lazy singleton fast path!
            let cache_var = format!("{safe_prefix}_svc_{svc_counter}");
            let getter_name = format!("{safe_prefix}_get_{svc_counter}");
            svc_counter += 1;
            ir.static_services
                .push(StaticServiceOptIr::SingletonFastPath {
                    class_name: name,
                    span: cand.class_stmt_span,
                    cache_var,
                    getter_name,
                    inject_call_spans: direct_injects,
                });
        }
    }
}

fn inspect_class_static_di_props<'a>(
    cand: &mut CandidateService<'a>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'a>,
) {
    for elem in &cand.class_node.body.body {
        let ClassElement::PropertyDefinition(prop) = elem else {
            continue;
        };
        if !prop.r#static {
            continue;
        }
        let Some(key) = prop_key_name(&prop.key) else {
            continue;
        };
        let Some(val) = &prop.value else {
            continue;
        };
        if key == "ɵfac" {
            cand.external_fac_expr = Some(val);
        } else if key == "ɵprov"
            && let Some((is_root, fac)) =
                parse_define_injectable(val, &cand.class_name, bindings, ctx)
            && is_root
        {
            cand.has_root_prov = true;
            cand.prov_span = Some(span_to_byte(prop.span));
            cand.inline_factory_expr = fac;
        }
    }
}

/// Parse `ɵɵdefineInjectable({ token: Cls, factory: ..., providedIn: "root" })`.
fn parse_define_injectable<'a>(
    expr: &'a Expression<'a>,
    expected_class: &str,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'a>,
) -> Option<(bool, Option<&'a Expression<'a>>)> {
    let Expression::CallExpression(call) = unwrap_parens_and_ts(expr) else {
        return None;
    };
    if resolve_call_instruction(call, bindings, ctx) != Some(IvyInstruction::DefineInjectable) {
        return None;
    }
    let Expression::ObjectExpression(obj) =
        call.arguments.first()?.as_expression().map(unwrap_parens)?
    else {
        return None;
    };
    let token_matches = obj_get_prop(obj, "token").is_some_and(|t| {
        matches!(unwrap_parens(t), Expression::Identifier(id) if id.name.as_str() == expected_class)
    });
    if !token_matches {
        return None;
    }
    let is_root = obj_get_prop(obj, "providedIn")
        .and_then(get_static_string)
        .is_some_and(|s| s == "root");
    let fac = obj_get_prop(obj, "factory");
    Some((is_root, fac))
}

/// Verify that a candidate service has no superclass, no `ngOnDestroy`, zero constructor/field
/// DI dependencies, and a zero-dependency factory.
fn verify_pure_zero_dep_service(
    cand: &CandidateService<'_>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'_>,
) -> Result<(), StaticServiceRejectReason> {
    if cand.class_node.heritage.is_some() {
        return Err(StaticServiceRejectReason::ExtendsSuperclass);
    }

    for elem in &cand.class_node.body.body {
        match elem {
            ClassElement::StaticBlock(_) => {
                return Err(StaticServiceRejectReason::StaticBlock);
            }
            ClassElement::MethodDefinition(method) => {
                if method.kind == MethodDefinitionKind::Constructor {
                    if !method.value.params.items.is_empty() || method.value.params.rest.is_some() {
                        return Err(StaticServiceRejectReason::ConstructorParams);
                    }
                    if let Some(body) = &method.value.body
                        && !is_pure_ctor_body(body, bindings, ctx)
                    {
                        return Err(StaticServiceRejectReason::ImpureConstructor);
                    }
                } else if prop_key_name(&method.key).as_deref() == Some("ngOnDestroy") {
                    return Err(StaticServiceRejectReason::ImplementsNgOnDestroy);
                }
            }
            ClassElement::PropertyDefinition(prop) => {
                let key = prop_key_name(&prop.key);
                if prop.r#static && matches!(key.as_deref(), Some("ɵfac" | "ɵprov")) {
                    continue;
                }
                if let Some(val) = &prop.value {
                    let u = unwrap_parens_and_ts(val);
                    if !is_pure_constant_literal(u) && !is_closed_pure_fn_expr(u) {
                        return Err(StaticServiceRejectReason::ImpureFieldInitializer);
                    }
                }
            }
            _ => {}
        }
    }

    // Check factory (either inline `factory: () => new Svc()` or `Svc.ɵfac`).
    if let Some(fac) = cand.inline_factory_expr {
        let u = unwrap_parens_and_ts(fac);
        let refs_own_fac = matches!(
            u,
            Expression::StaticMemberExpression(me)
                if me.property.name.as_str() == "ɵfac"
                    && matches!(unwrap_parens(&me.object), Expression::Identifier(id) if id.name.as_str() == cand.class_name)
        );
        if refs_own_fac {
            if let Some(ext_fac) = cand.external_fac_expr {
                verify_zero_dep_factory(ext_fac, &cand.class_name, bindings, ctx)?;
            } else {
                return Err(StaticServiceRejectReason::MissingFactory);
            }
        } else {
            verify_zero_dep_factory(u, &cand.class_name, bindings, ctx)?;
        }
    } else if let Some(ext_fac) = cand.external_fac_expr {
        verify_zero_dep_factory(ext_fac, &cand.class_name, bindings, ctx)?;
    }

    Ok(())
}

fn is_pure_ctor_body(
    body: &FunctionBody<'_>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'_>,
) -> bool {
    // Allow empty constructor or simple `this.prop = <pure>;` assignments with zero calls.
    for stmt in &body.statements {
        let Statement::ExpressionStatement(es) = stmt else {
            return false;
        };
        let Expression::AssignmentExpression(assign) = unwrap_parens(&es.expression) else {
            return false;
        };
        let AssignmentTarget::StaticMemberExpression(me) = &assign.left else {
            return false;
        };
        if !matches!(unwrap_parens(&me.object), Expression::ThisExpression(_)) {
            return false;
        }
        let rhs = unwrap_parens_and_ts(&assign.right);
        if !is_pure_constant_literal(rhs) && !is_closed_pure_fn_expr(rhs) {
            return false;
        }
        if expr_calls_di(rhs, bindings, ctx) {
            return false;
        }
    }
    true
}

fn verify_zero_dep_factory(
    fac_expr: &Expression<'_>,
    class_name: &str,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'_>,
) -> Result<(), StaticServiceRejectReason> {
    if expr_calls_di(fac_expr, bindings, ctx) {
        return Err(StaticServiceRejectReason::FactoryInjectsDeps);
    }
    let ret_expr = match unwrap_parens_and_ts(fac_expr) {
        Expression::FunctionExpression(f) => f
            .body
            .as_deref()
            .and_then(extract_single_return_expr),
        Expression::ArrowFunctionExpression(a) => match &a.body {
            ArrowFunctionBody::FunctionBody(fb) => extract_single_return_expr(fb),
            other => other.as_expression(),
        },
        _ => None,
    };
    let Some(ret) = ret_expr else {
        return Err(StaticServiceRejectReason::ComplexFactory);
    };
    let Expression::NewExpression(ne) = unwrap_parens_and_ts(ret) else {
        return Err(StaticServiceRejectReason::NonNewFactory);
    };
    if !ne.arguments.is_empty() {
        return Err(StaticServiceRejectReason::FactoryPassesArgs);
    }
    let callee_ok = match unwrap_parens(&ne.callee) {
        Expression::Identifier(id) => id.name.as_str() == class_name,
        Expression::LogicalExpression(log) if log.operator == LogicalOperator::Or => {
            matches!(unwrap_parens(&log.right), Expression::Identifier(id) if id.name.as_str() == class_name)
        }
        _ => false,
    };
    if !callee_ok {
        return Err(StaticServiceRejectReason::FactoryWrongClass);
    }
    Ok(())
}

fn expr_calls_di(
    expr: &Expression<'_>,
    bindings: &AngularBindings,
    ctx: &AdapterContext<'_>,
) -> bool {
    struct DiCallFinder<'a, 'b> {
        bindings: &'b AngularBindings,
        ctx: &'a AdapterContext<'a>,
        found: bool,
    }
    impl<'a> Visit<'a> for DiCallFinder<'a, '_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if matches!(
                resolve_call_instruction(call, self.bindings, self.ctx),
                Some(IvyInstruction::Inject | IvyInstruction::DirectiveInject)
            ) {
                self.found = true;
                return;
            }
            if let Expression::Identifier(id) = unwrap_parens(&call.callee)
                && id.name.as_str() == "inject"
            {
                self.found = true;
                return;
            }
            walk::walk_call_expression(self, call);
        }
    }
    let mut f = DiCallFinder {
        bindings,
        ctx,
        found: false,
    };
    f.visit_expression(expr);
    f.found
}

#[derive(Default)]
struct ServiceRefInfo {
    direct_inject_spans: Vec<ByteSpan>,
    escape_count: usize,
}

fn scan_service_references<'a>(
    ctx: &'a AdapterContext<'a>,
    bindings: &AngularBindings,
    candidates: &FxHashMap<String, CandidateService<'a>>,
    root_set: &FxHashSet<String>,
    dead_meta_spans: &[ByteSpan],
) -> FxHashMap<String, ServiceRefInfo> {
    struct RefScanner<'a, 'b> {
        ctx: &'a AdapterContext<'a>,
        bindings: &'b AngularBindings,
        candidates: &'b FxHashMap<String, CandidateService<'a>>,
        root_set: &'b FxHashSet<String>,
        dead_meta_spans: &'b [ByteSpan],
        scope: ScopeStack<'a>,
        /// Spans of `IdentifierReference`s that are already accounted for as 1-arg `ɵɵinject(Svc)`.
        accounted_arg_spans: FxHashSet<ByteSpan>,
        /// Active class name when walking inside a candidate's own class declaration.
        current_self_class: Option<String>,
        report: FxHashMap<String, ServiceRefInfo>,
    }

    impl<'a> RefScanner<'a, '_> {
        fn is_self_metadata_span(&self, name: &str, sp: ByteSpan) -> bool {
            if self.dead_meta_spans.iter().any(|d| d.contains(sp)) {
                return true;
            }
            if let Some(cand) = self.candidates.get(name) {
                if cand.class_stmt_span.contains(sp) {
                    return true;
                }
                if cand.metadata_stmt_spans.iter().any(|m| m.contains(sp)) {
                    return true;
                }
            }
            false
        }
    }

    impl<'a> Visit<'a> for RefScanner<'a, '_> {
        fn visit_class(&mut self, class: &Class<'a>) {
            let prev = self.current_self_class.clone();
            if let Some(id) = &class.id
                && self.root_set.contains(id.name.as_str())
            {
                self.current_self_class = Some(id.name.as_str().to_string());
            }
            walk::walk_class(self, class);
            self.current_self_class = prev;
        }

        fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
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
            if let Some(r) = &arrow.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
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

        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            let call_sp = span_to_byte(call.span);
            if !self
                .bindings
                .lib_stmt_spans
                .iter()
                .any(|s| s.contains(call_sp))
                && !self.dead_meta_spans.iter().any(|d| d.contains(call_sp))
                && matches!(
                    resolve_call_instruction(call, self.bindings, self.ctx),
                    Some(IvyInstruction::Inject | IvyInstruction::DirectiveInject)
                )
                && call.arguments.len() == 1
                && let Some(Expression::Identifier(tok_id)) =
                    call.arguments[0].as_expression().map(unwrap_parens)
            {
                let name = tok_id.name.as_str();
                if self.root_set.contains(name) && !self.scope.is_shadowed(name) {
                    self.accounted_arg_spans.insert(span_to_byte(tok_id.span));
                    self.report
                        .entry(name.to_string())
                        .or_default()
                        .direct_inject_spans
                        .push(call_sp);
                }
            }
            walk::walk_call_expression(self, call);
        }

        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let name = id.name.as_str();
            if !self.root_set.contains(name) || self.scope.is_shadowed(name) {
                return;
            }
            let sp = span_to_byte(id.span);
            if self.accounted_arg_spans.contains(&sp) {
                return;
            }
            if self.current_self_class.as_deref() == Some(name) {
                return;
            }
            if self.is_self_metadata_span(name, sp) {
                return;
            }
            self.report.entry(name.to_string()).or_default().escape_count += 1;
        }
    }

    let mut scanner = RefScanner {
        ctx,
        bindings,
        candidates,
        root_set,
        dead_meta_spans,
        scope: ScopeStack::new(),
        accounted_arg_spans: FxHashSet::default(),
        current_self_class: None,
        report: FxHashMap::default(),
    };
    scanner.visit_program(ctx.program);
    scanner.report
}
