//! Oxc AST detection, SourceMap V3 provenance, escape analysis, and IR lowering for Next.js.

use crate::ir::{
    parse_matcher_pattern, validate_redirect_status, ByteSpan, CompiledMatcherIr,
    DestructuredNextUrlProp, MatcherPatternIr, MatcherRunnerSiteIr, NextBindingOrigin,
    NextBindings, NextResponseKind, NextResponseSiteIr, NextServerImportStmt, NextUrlScalarProp,
    PathnameArmIr, PathnameDispatchIr, PathnameHoistIr, RequestScalarKind, RequestScalarSiteIr,
    ResponseInitIr, StaticHeaderEntry, StaticMetadataFoldIr,
};
use alloyc_adapter::{AdapterContext, Diagnostic};
use alloyc_mir::{
    analyze_binding_in_stmts, get_static_string, push_binding_names, push_stmt_decl_names,
    try_eval_static_json, unwrap_parens, unwrap_parens_and_ts, verify_closed_pure_fn, AccessKey,
    EscapeOptions, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, AssignmentExpression, AssignmentTarget, BinaryOperator,
    BindingPattern, CallExpression, Class, Declaration, ExportDefaultDeclarationKind, Expression,
    ForStatementInit, ForStatementLeft, Function, FunctionBody, ImportDeclarationSpecifier,
    ObjectPropertyKind, PropertyKey, SimpleAssignmentTarget, Statement, UpdateExpression,
    VariableDeclaration, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const ROUTE_HANDLER_EXPORTS: &[&str] = &[
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS",
];

const SAFE_RESPONSE_PROPS: &[&str] = &[
    "headers",
    "status",
    "statusText",
    "ok",
    "url",
    "type",
    "redirected",
    "body",
    "bodyUsed",
];

const SAFE_RESPONSE_METHODS: &[&str] = &["clone", "json", "text", "arrayBuffer", "blob", "bytes"];

const NEXTURL_I18N_PROPS: &[&str] = &[
    "basePath",
    "locale",
    "defaultLocale",
    "domainLocale",
    "buildId",
];

/// Complete analysis output for one JS/MJS bundle processed by `NextjsAdapter`.
#[derive(Debug, Default)]
pub struct NextjsAnalysis {
    pub response_sites: Vec<NextResponseSiteIr>,
    pub request_scalars: Vec<RequestScalarSiteIr>,
    pub pathname_hoists: Vec<PathnameHoistIr>,
    pub pathname_dispatches: Vec<PathnameDispatchIr>,
    pub compiled_matcher: Option<CompiledMatcherIr>,
    pub matcher_runner_sites: Vec<MatcherRunnerSiteIr>,
    pub metadata_folds: Vec<StaticMetadataFoldIr>,
    pub diagnostics: Vec<Diagnostic>,
    pub can_erase_next_server: bool,
}

/// Split top-level multi-declarator `var`/`let`/`const` statements when one declarator is a
/// bundled `NextResponse`/`NextRequest` class so dead-library erasure can drop it cleanly.
pub fn pre_normalize_nextjs(ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
    if !has_nextjs_signal(ctx) {
        return Vec::new();
    }
    let mut edits = Vec::new();
    for stmt in &ctx.program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if vd.declarations.len() < 2 {
            continue;
        }
        let has_next_decl = vd.declarations.iter().any(|d| {
            let Some(init) = &d.init else {
                return false;
            };
            let sp = d.span;
            let text = &ctx.source[sp.start as usize..sp.end as usize];
            looks_like_next_response_expr(init, text)
                || looks_like_next_request_expr(init, text)
                || is_next_provenance(ctx, sp.start as usize)
        });
        if !has_next_decl {
            continue;
        }
        let kw = vd.kind.as_str();
        let parts: Vec<String> = vd
            .declarations
            .iter()
            .map(|d| {
                let s = &ctx.source[d.span.start as usize..d.span.end as usize];
                format!("{kw} {s};")
            })
            .collect();
        edits.push(TextEdit::new(
            vd.span.start as usize,
            vd.span.end as usize,
            parts.join("\n"),
        ));
    }
    edits
}

fn is_next_server_specifier(spec: &str) -> bool {
    spec == "next/server"
        || spec == "next/server.js"
        || spec.starts_with("next/dist/server/web/spec-extension/response")
        || spec.starts_with("next/dist/server/web/spec-extension/request")
        || spec.starts_with("next/dist/esm/server/web/exports/next-response")
        || spec.starts_with("next/dist/esm/server/web/exports/next-request")
}

fn is_next_headers_specifier(spec: &str) -> bool {
    spec == "next/headers" || spec == "next/headers.js"
}

fn is_next_navigation_specifier(spec: &str) -> bool {
    spec == "next/navigation" || spec == "next/navigation.js"
}

fn is_next_cache_specifier(spec: &str) -> bool {
    spec == "next/cache" || spec == "next/cache.js"
}

fn is_next_provenance(ctx: &AdapterContext<'_>, offset: usize) -> bool {
    ctx.provenance
        .is_some_and(|p| p.pkg_at(offset) == "next")
}

fn prop_key_str<'a>(key: &'a PropertyKey<'a>) -> Option<&'a str> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
        PropertyKey::StringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

fn looks_like_next_response_class(class: &Class<'_>, text: &str) -> bool {
    let has_static_json = class.body.body.iter().any(|el| {
        matches!(
            el,
            oxc_ast::ast::ClassElement::MethodDefinition(m)
                if m.r#static && prop_key_str(&m.key) == Some("json")
        )
    });
    let has_static_mw = class.body.body.iter().any(|el| {
        matches!(
            el,
            oxc_ast::ast::ClassElement::MethodDefinition(m)
                if m.r#static
                    && matches!(prop_key_str(&m.key), Some("next" | "rewrite" | "redirect"))
        )
    });
    if !(has_static_json && has_static_mw) {
        return false;
    }
    text.contains("x-middleware-next")
        || text.contains("x-middleware-rewrite")
        || text.contains("ResponseCookies")
        || text.contains("x-middleware-override-headers")
        || text.contains("internal response")
}

fn looks_like_next_response_expr(expr: &Expression<'_>, text: &str) -> bool {
    match unwrap_parens_and_ts(expr) {
        Expression::ClassExpression(c) => looks_like_next_response_class(c, text),
        _ => false,
    }
}

fn looks_like_next_request_class(class: &Class<'_>, text: &str) -> bool {
    let has_next_url = class.body.body.iter().any(|el| match el {
        oxc_ast::ast::ClassElement::MethodDefinition(m) => prop_key_str(&m.key) == Some("nextUrl"),
        oxc_ast::ast::ClassElement::PropertyDefinition(p) => {
            prop_key_str(&p.key) == Some("nextUrl")
        }
        _ => false,
    });
    if !has_next_url {
        return false;
    }
    text.contains("NextURL")
        || text.contains("RequestCookies")
        || text.contains("internal request")
        || text.contains("x-middleware-")
}

fn looks_like_next_request_expr(expr: &Expression<'_>, text: &str) -> bool {
    match unwrap_parens_and_ts(expr) {
        Expression::ClassExpression(c) => looks_like_next_request_class(c, text),
        _ => false,
    }
}

/// Detect all Next.js bindings across ESM imports, CJS requires, SourceMap V3 provenance,
/// and zero-provenance AST fingerprinting.
fn has_nextjs_signal(ctx: &AdapterContext<'_>) -> bool {
    if ctx
        .provenance
        .is_some_and(|p| p.has_any_package(|pkg| pkg == "next" || pkg.starts_with("next/")))
    {
        return true;
    }
    let s = ctx.source;
    s.contains("next/server")
        || s.contains("next/headers")
        || s.contains("next/navigation")
        || s.contains("next/cache")
        || s.contains("NextResponse")
        || s.contains("NextRequest")
        || s.contains("nextUrl")
        || s.contains("x-middleware-")
        || s.contains("next.response")
        || s.contains("next.request")
        || s.contains("generateMetadata")
        || s.contains("export const metadata")
        || s.contains("export const viewport")
        || s.contains("matcher")
}

pub fn detect_nextjs_bindings(ctx: &AdapterContext<'_>) -> NextBindings {
    let mut bindings = NextBindings::default();
    if !has_nextjs_signal(ctx) {
        return bindings;
    }

    for stmt in &ctx.program.body {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                collect_import_bindings(imp, &mut bindings);
            }
            Statement::ClassDeclaration(cls) => {
                collect_class_decl_bindings(ctx, cls, &mut bindings);
            }
            Statement::VariableDeclaration(vd) => {
                collect_var_decl_bindings(ctx, vd, &mut bindings);
            }
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    if is_next_export_name(spec.exported.name().as_str()) {
                        bindings.has_route_or_middleware_exports = true;
                    }
                }
            }
            Statement::ExportDeclaration(exp) => {
                collect_export_decl_signals(ctx, &exp.declaration, &mut bindings);
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if matches!(
                    &exp.declaration,
                    ExportDefaultDeclarationKind::FunctionDeclaration(f)
                        if f.id.as_ref().is_some_and(|id| id.name.as_str() == "middleware")
                ) {
                    bindings.has_route_or_middleware_exports = true;
                }
            }
            _ => {}
        }
    }

    // Second pass over top-level vars to resolve aliases (`const NR = NextResponse;`, `var x = ns.NextResponse;`)
    collect_alias_bindings(&ctx.program.body, &mut bindings);

    // Check top-level mutability of tracked `next/server` bindings
    let mut tracked: FxHashSet<String> = FxHashSet::default();
    tracked.extend(bindings.next_response_vars.iter().cloned());
    tracked.extend(bindings.next_request_vars.iter().cloned());
    tracked.extend(bindings.next_server_namespaces.iter().cloned());
    if !tracked.is_empty() {
        let mut mut_finder = MutabilityFinder {
            tracked: &tracked,
            scope: ScopeStack::new(),
            mutated: FxHashSet::default(),
        };
        mut_finder.visit_program(ctx.program);
        bindings.mutable_bindings = mut_finder.mutated;
    }

    bindings
}

fn collect_import_bindings(
    imp: &oxc_ast::ast::ImportDeclaration<'_>,
    bindings: &mut NextBindings,
) {
    let Some(spec) = imp.source.value.as_str() else {
        return;
    };
    let Some(specifiers) = &imp.specifiers else {
        return;
    };

    if is_next_server_specifier(spec) {
        let mut info = NextServerImportStmt {
            span: ByteSpan::new(imp.span.start as usize, imp.span.end as usize),
            has_non_erasable_specifiers: false,
            has_default_or_namespace: false,
            kept_named_specifiers: Vec::new(),
            source_specifier: spec.to_string(),
        };
        for sp in specifiers {
            match sp {
                ImportDeclarationSpecifier::ImportSpecifier(named) => {
                    let imported = named.imported.name().as_str();
                    let local = named.local.name.as_str().to_string();
                    match imported {
                        "NextResponse" => {
                            bindings.next_response_vars.insert(local);
                        }
                        "NextRequest" => {
                            bindings.next_request_vars.insert(local);
                        }
                        _ => {
                            info.has_non_erasable_specifiers = true;
                            if imported == local {
                                info.kept_named_specifiers.push(local);
                            } else {
                                info.kept_named_specifiers
                                    .push(format!("{imported} as {local}"));
                            }
                        }
                    }
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                    info.has_default_or_namespace = true;
                    bindings
                        .next_server_namespaces
                        .insert(ns.local.name.as_str().to_string());
                }
                ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                    info.has_default_or_namespace = true;
                    bindings
                        .next_server_namespaces
                        .insert(def.local.name.as_str().to_string());
                }
            }
        }
        bindings.next_server_imports.push(info);
        bindings.origins.push(NextBindingOrigin::EsmImport);
        return;
    }

    if is_next_headers_specifier(spec) {
        for sp in specifiers {
            bindings
                .next_headers_vars
                .insert(sp.local().name.as_str().to_string());
        }
        bindings.origins.push(NextBindingOrigin::EsmImport);
    } else if is_next_navigation_specifier(spec) {
        for sp in specifiers {
            bindings
                .next_navigation_vars
                .insert(sp.local().name.as_str().to_string());
        }
        bindings.origins.push(NextBindingOrigin::EsmImport);
    } else if is_next_cache_specifier(spec) {
        for sp in specifiers {
            bindings
                .next_cache_vars
                .insert(sp.local().name.as_str().to_string());
        }
        bindings.origins.push(NextBindingOrigin::EsmImport);
    }
}

fn collect_class_decl_bindings(
    ctx: &AdapterContext<'_>,
    cls: &Class<'_>,
    bindings: &mut NextBindings,
) {
    let Some(id) = &cls.id else {
        return;
    };
    let name = id.name.as_str();
    let sp = ByteSpan::new(cls.span.start as usize, cls.span.end as usize);
    let text = &ctx.source[sp.start..sp.end];

    let prov_sym = ctx
        .provenance
        .and_then(|p| p.lookup_symbol(id.span.start as usize))
        .filter(|(pkg, _)| *pkg == "next");

    if prov_sym.is_some_and(|(_, sym)| sym == Some("NextResponse")) {
        bindings.next_response_vars.insert(name.to_string());
        bindings.fingerprinted_decl_spans.push(sp);
        bindings
            .origins
            .push(NextBindingOrigin::SourceMapProvenance);
    } else if prov_sym.is_some_and(|(_, sym)| sym == Some("NextRequest")) {
        bindings.next_request_vars.insert(name.to_string());
        bindings.fingerprinted_decl_spans.push(sp);
        bindings
            .origins
            .push(NextBindingOrigin::SourceMapProvenance);
    } else if looks_like_next_response_class(cls, text) {
        bindings.next_response_vars.insert(name.to_string());
        bindings.fingerprinted_decl_spans.push(sp);
        bindings.origins.push(if prov_sym.is_some() {
            NextBindingOrigin::SourceMapProvenance
        } else {
            NextBindingOrigin::AstFingerprint
        });
    } else if looks_like_next_request_class(cls, text) {
        bindings.next_request_vars.insert(name.to_string());
        bindings.fingerprinted_decl_spans.push(sp);
        bindings.origins.push(if prov_sym.is_some() {
            NextBindingOrigin::SourceMapProvenance
        } else {
            NextBindingOrigin::AstFingerprint
        });
    }
}

fn collect_var_decl_bindings(
    ctx: &AdapterContext<'_>,
    vd: &VariableDeclaration<'_>,
    bindings: &mut NextBindings,
) {
    for decl in &vd.declarations {
        let Some(init) = &decl.init else {
            continue;
        };
        let sp = ByteSpan::new(decl.span.start as usize, decl.span.end as usize);
        let text = &ctx.source[sp.start..sp.end];

        // Check CJS `require("next/server")` / `require("next/headers")` / etc.
        if let Some(req_spec) = extract_require_specifier(init) {
            collect_cjs_require_binding(&decl.id, &req_spec, bindings);
            continue;
        }

        // Check provenance or structural AST fingerprint on `var t = class extends Response { ... }`
        let BindingPattern::BindingIdentifier(id) = &decl.id else {
            continue;
        };
        let name = id.name.as_str();
        let prov_sym = ctx
            .provenance
            .and_then(|p| p.lookup_symbol(id.span.start as usize))
            .filter(|(pkg, _)| *pkg == "next");

        if prov_sym.is_some_and(|(_, sym)| sym == Some("NextResponse"))
            || looks_like_next_response_expr(init, text)
        {
            bindings.next_response_vars.insert(name.to_string());
            bindings.fingerprinted_decl_spans.push(ByteSpan::new(
                vd.span.start as usize,
                vd.span.end as usize,
            ));
            bindings.origins.push(if prov_sym.is_some() {
                NextBindingOrigin::SourceMapProvenance
            } else {
                NextBindingOrigin::AstFingerprint
            });
        } else if prov_sym.is_some_and(|(_, sym)| sym == Some("NextRequest"))
            || looks_like_next_request_expr(init, text)
        {
            bindings.next_request_vars.insert(name.to_string());
            bindings.fingerprinted_decl_spans.push(ByteSpan::new(
                vd.span.start as usize,
                vd.span.end as usize,
            ));
            bindings.origins.push(if prov_sym.is_some() {
                NextBindingOrigin::SourceMapProvenance
            } else {
                NextBindingOrigin::AstFingerprint
            });
        }
    }
}

fn extract_require_specifier(expr: &Expression<'_>) -> Option<String> {
    let Expression::CallExpression(call) = unwrap_parens_and_ts(expr) else {
        return None;
    };
    let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
        return None;
    };
    if callee.name.as_str() != "require" || call.arguments.len() != 1 {
        return None;
    }
    let arg_expr = call.arguments[0].as_expression()?;
    get_static_string(arg_expr)
}

fn collect_cjs_require_binding(
    pat: &BindingPattern<'_>,
    spec: &str,
    bindings: &mut NextBindings,
) {
    if is_next_server_specifier(spec) {
        match pat {
            BindingPattern::BindingIdentifier(id) => {
                bindings
                    .next_server_namespaces
                    .insert(id.name.as_str().to_string());
                bindings.origins.push(NextBindingOrigin::CjsRequire);
            }
            BindingPattern::ObjectPattern(obj) => {
                for prop in &obj.properties {
                    let Some(key_name) = prop_key_str(&prop.key) else {
                        continue;
                    };
                    let BindingPattern::BindingIdentifier(local) = &prop.value else {
                        continue;
                    };
                    match key_name {
                        "NextResponse" => {
                            bindings
                                .next_response_vars
                                .insert(local.name.as_str().to_string());
                        }
                        "NextRequest" => {
                            bindings
                                .next_request_vars
                                .insert(local.name.as_str().to_string());
                        }
                        _ => {}
                    }
                }
                bindings.origins.push(NextBindingOrigin::CjsRequire);
            }
            _ => {}
        }
    } else if is_next_headers_specifier(spec) {
        collect_pat_names_into(pat, &mut bindings.next_headers_vars);
        bindings.origins.push(NextBindingOrigin::CjsRequire);
    } else if is_next_navigation_specifier(spec) {
        collect_pat_names_into(pat, &mut bindings.next_navigation_vars);
        bindings.origins.push(NextBindingOrigin::CjsRequire);
    } else if is_next_cache_specifier(spec) {
        collect_pat_names_into(pat, &mut bindings.next_cache_vars);
        bindings.origins.push(NextBindingOrigin::CjsRequire);
    }
}

fn collect_pat_names_into(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_pat_names_into(&prop.value, out);
            }
        }
        _ => {}
    }
}

fn is_next_export_name(name: &str) -> bool {
    ROUTE_HANDLER_EXPORTS.contains(&name)
        || matches!(
            name,
            "middleware" | "config" | "metadata" | "viewport" | "generateMetadata"
        )
}

fn collect_export_decl_signals(
    ctx: &AdapterContext<'_>,
    decl: &Declaration<'_>,
    bindings: &mut NextBindings,
) {
    match decl {
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id
                && is_next_export_name(id.name.as_str())
            {
                bindings.has_route_or_middleware_exports = true;
            }
        }
        Declaration::VariableDeclaration(vd) => {
            collect_var_decl_bindings(ctx, vd, bindings);
            for d in &vd.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id
                    && is_next_export_name(id.name.as_str())
                {
                    bindings.has_route_or_middleware_exports = true;
                }
            }
        }
        Declaration::ClassDeclaration(cls) => {
            collect_class_decl_bindings(ctx, cls, bindings);
        }
        _ => {}
    }
}

fn collect_alias_bindings(stmts: &[Statement<'_>], bindings: &mut NextBindings) {
    for stmt in stmts {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        let is_single = vd.declarations.len() == 1;
        for decl in &vd.declarations {
            let Some(init) = &decl.init else {
                continue;
            };
            let BindingPattern::BindingIdentifier(id) = &decl.id else {
                continue;
            };
            let local = id.name.as_str().to_string();
            let mut matched = false;
            match unwrap_parens_and_ts(init) {
                Expression::Identifier(rhs) => {
                    if bindings.next_response_vars.contains(rhs.name.as_str()) {
                        bindings.next_response_vars.insert(local);
                        matched = true;
                    } else if bindings.next_request_vars.contains(rhs.name.as_str()) {
                        bindings.next_request_vars.insert(local);
                        matched = true;
                    }
                }
                Expression::StaticMemberExpression(me) => {
                    if let Expression::Identifier(obj) = unwrap_parens(&me.object)
                        && bindings.next_server_namespaces.contains(obj.name.as_str())
                    {
                        match me.property.name.as_str() {
                            "NextResponse" => {
                                bindings.next_response_vars.insert(local);
                                matched = true;
                            }
                            "NextRequest" => {
                                bindings.next_request_vars.insert(local);
                                matched = true;
                            }
                            _ => {}
                        }
                    }
                }
                Expression::ObjectExpression(obj) => {
                    let wraps_next_server = obj.properties.iter().any(|p| {
                        let ObjectPropertyKind::ObjectProperty(prop) = p else {
                            return false;
                        };
                        let key = prop_key_str(&prop.key);
                        if !matches!(key, Some("NextResponse" | "NextRequest")) {
                            return false;
                        }
                        matches!(
                            unwrap_parens_and_ts(&prop.value),
                            Expression::Identifier(r)
                                if bindings.next_response_vars.contains(r.name.as_str())
                                    || bindings.next_request_vars.contains(r.name.as_str())
                        )
                    });
                    if wraps_next_server {
                        bindings.next_server_namespaces.insert(local);
                        matched = true;
                    }
                }
                _ => {}
            }
            if matched && is_single {
                bindings.alias_decl_spans.push(ByteSpan::new(
                    vd.span.start as usize,
                    vd.span.end as usize,
                ));
            }
        }
    }
}

struct MutabilityFinder<'a> {
    tracked: &'a FxHashSet<String>,
    scope: ScopeStack<'a>,
    mutated: FxHashSet<String>,
}

impl<'a> Visit<'a> for MutabilityFinder<'a> {
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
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

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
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

    fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &expr.left {
            let name = id.name.as_str();
            if self.tracked.contains(name) && !self.scope.is_shadowed(name) {
                self.mutated.insert(name.to_string());
            }
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument {
            let name = id.name.as_str();
            if self.tracked.contains(name) && !self.scope.is_shadowed(name) {
                self.mutated.insert(name.to_string());
            }
        }
        walk::walk_update_expression(self, expr);
    }
}

// ---------------------------------------------------------------------------
// Module-level static JSON constant environment (built on `alloyc_mir::try_eval_static_json`)
// ---------------------------------------------------------------------------

type ConstJsonEnv = FxHashMap<String, serde_json::Value>;

fn build_const_json_env(stmts: &[Statement<'_>]) -> ConstJsonEnv {
    let mut env = ConstJsonEnv::default();
    for stmt in stmts {
        let vd = match stmt {
            Statement::VariableDeclaration(vd) => Some(vd.as_ref()),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::VariableDeclaration(vd) => Some(vd.as_ref()),
                _ => None,
            },
            _ => None,
        };
        let Some(vd) = vd else {
            continue;
        };
        if vd.kind != VariableDeclarationKind::Const {
            continue;
        }
        for d in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            let Some(init) = &d.init else {
                continue;
            };
            if let Some((val, _)) = eval_static_json_with_env(init, &env) {
                env.insert(id.name.as_str().to_string(), val);
            }
        }
    }
    env
}

/// Evaluate an expression to a static JSON value using `alloyc_mir::try_eval_static_json`
/// plus module-level `const` bindings, static template strings, static spreads, and string `+`.
/// Returns `(value, simplified)` where `simplified` is true if evaluating resolved at least
/// Audit #17 P0.9 (`nextj0`): serialize static JSON preserving exact ECMA-262 own-property
/// order (ascending array-index keys first, then string keys in insertion order with
/// last-definition-wins) instead of `serde_json::Map`'s alphabetical `BTreeMap` sort!
fn eval_static_json_preserving_order(
    expr: &Expression<'_>,
    env: &ConstJsonEnv,
) -> Option<String> {
    let u = unwrap_parens_and_ts(expr);
    match u {
        Expression::ObjectExpression(obj) => {
            let mut entries: Vec<(String, String)> = Vec::with_capacity(obj.properties.len());
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                if p.key.is_expression() {
                    return None;
                }
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
                    PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                    PropertyKey::NumericLiteral(n) => {
                        if !n.value.is_finite() {
                            return None;
                        }
                        if n.value == 0.0 {
                            "0".to_string()
                        } else if n.value.fract() == 0.0
                            && n.value >= 0.0
                            && n.value <= u32::MAX as f64
                        {
                            (n.value as u32).to_string()
                        } else {
                            return None;
                        }
                    }
                    _ => return None,
                };
                if key == "__proto__" {
                    return None;
                }
                let val_json = eval_static_json_preserving_order(&p.value, env)?;
                if let Some(slot) = entries.iter_mut().find(|(k, _)| k == &key) {
                    slot.1 = val_json;
                } else {
                    entries.push((key, val_json));
                }
            }
            // ECMA-262 OrdinaryOwnPropertyKeys: ascending canonical uint32 array indices first,
            // followed by remaining string keys in insertion order.
            let mut idx_entries: Vec<(u32, String, String)> = Vec::new();
            let mut str_entries: Vec<(String, String)> = Vec::new();
            for (k, v) in entries {
                if let Ok(idx) = k.parse::<u32>()
                    && idx < u32::MAX
                    && idx.to_string() == k
                {
                    idx_entries.push((idx, k, v));
                } else {
                    str_entries.push((k, v));
                }
            }
            idx_entries.sort_by_key(|(idx, _, _)| *idx);
            let mut out = String::from("{");
            let mut first = true;
            for (_, k, v) in idx_entries {
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&serde_json::to_string(&k).ok()?);
                out.push(':');
                out.push_str(&v);
            }
            for (k, v) in str_entries {
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&serde_json::to_string(&k).ok()?);
                out.push(':');
                out.push_str(&v);
            }
            out.push('}');
            Some(out)
        }
        Expression::ArrayExpression(arr) => {
            let mut out = String::from("[");
            for (i, el) in arr.elements.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let e = el.as_expression()?;
                out.push_str(&eval_static_json_preserving_order(e, env)?);
            }
            out.push(']');
            Some(out)
        }
        _ => {
            // Non-object/array leaf (string, number, bool, null, const ref, template, etc.):
            // only fall back to `eval_static_json_with_env` when the result is NOT an Object
            // (since `serde_json::Value::Object` sorts keys alphabetically!).
            let (val, _) = eval_static_json_with_env(u, env)?;
            if value_contains_multi_key_object(&val) {
                return None;
            }
            serde_json::to_string(&val).ok()
        }
    }
}

fn value_contains_multi_key_object(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::Object(m) => {
            m.len() > 1 || m.values().any(value_contains_multi_key_object)
        }
        serde_json::Value::Array(a) => a.iter().any(value_contains_multi_key_object),
        _ => false,
    }
}

/// Evaluate an expression to a static JSON value using `ConstJsonEnv`, returning `(value, simplified)`
/// where `simplified` is `true` iff evaluation collapsed at least one non-literal construct.
fn eval_static_json_with_env(
    expr: &Expression<'_>,
    env: &ConstJsonEnv,
) -> Option<(serde_json::Value, bool)> {
    let u = unwrap_parens_and_ts(expr);
    if let Some(v) = try_eval_static_json(u) {
        return Some((v, false));
    }
    match u {
        Expression::Identifier(id) => env.get(id.name.as_str()).cloned().map(|v| (v, true)),
        Expression::StaticMemberExpression(s) => {
            let (base, _) = eval_static_json_with_env(&s.object, env)?;
            let serde_json::Value::Object(map) = base else {
                return None;
            };
            map.get(s.property.name.as_str()).cloned().map(|v| (v, true))
        }
        Expression::TemplateLiteral(t) => {
            let mut out = String::new();
            let mut simplified = !t.expressions.is_empty();
            for (idx, quasi) in t.quasis.iter().enumerate() {
                let cooked = quasi.value.cooked.as_ref()?.as_str()?;
                out.push_str(cooked);
                if let Some(e) = t.expressions.get(idx) {
                    let (v, _) = eval_static_json_with_env(e, env)?;
                    match v {
                        serde_json::Value::String(s) => out.push_str(&s),
                        serde_json::Value::Number(n) => out.push_str(&n.to_string()),
                        serde_json::Value::Bool(b) => out.push_str(if b { "true" } else { "false" }),
                        serde_json::Value::Null => out.push_str("null"),
                        _ => return None,
                    }
                    simplified = true;
                }
            }
            Some((serde_json::Value::String(out), simplified))
        }
        Expression::BinaryExpression(b) if b.operator == BinaryOperator::Addition => {
            let (lhs, _) = eval_static_json_with_env(&b.left, env)?;
            let (rhs, _) = eval_static_json_with_env(&b.right, env)?;
            match (lhs, rhs) {
                (serde_json::Value::String(a), serde_json::Value::String(b)) => {
                    Some((serde_json::Value::String(format!("{a}{b}")), true))
                }
                _ => None,
            }
        }
        Expression::ConditionalExpression(c) => {
            let (test, _) = eval_static_json_with_env(&c.test, env)?;
            let serde_json::Value::Bool(flag) = test else {
                return None;
            };
            let branch = if flag { &c.consequent } else { &c.alternate };
            let (val, _) = eval_static_json_with_env(branch, env)?;
            Some((val, true))
        }
        Expression::ArrayExpression(arr) => {
            let mut out = Vec::with_capacity(arr.elements.len());
            let mut simplified = false;
            for el in &arr.elements {
                match el {
                    oxc_ast::ast::ArrayExpressionElement::SpreadElement(sp) => {
                        let (val, _) = eval_static_json_with_env(&sp.argument, env)?;
                        let serde_json::Value::Array(items) = val else {
                            return None;
                        };
                        out.extend(items);
                        simplified = true;
                    }
                    other => {
                        let e = other.as_expression()?;
                        let (val, s) = eval_static_json_with_env(e, env)?;
                        out.push(val);
                        simplified |= s;
                    }
                }
            }
            Some((serde_json::Value::Array(out), simplified))
        }
        Expression::ObjectExpression(obj) => {
            let mut map = serde_json::Map::with_capacity(obj.properties.len());
            let mut simplified = false;
            for prop in &obj.properties {
                match prop {
                    ObjectPropertyKind::SpreadProperty(sp) => {
                        let (val, _) = eval_static_json_with_env(&sp.argument, env)?;
                        let serde_json::Value::Object(spread_map) = val else {
                            return None;
                        };
                        for (k, v) in spread_map {
                            if k == "__proto__" {
                                return None;
                            }
                            map.insert(k, v);
                        }
                        simplified = true;
                    }
                    ObjectPropertyKind::ObjectProperty(p) => {
                        let key = match &p.key {
                            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
                            PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                            _ => return None,
                        };
                        if key == "__proto__" {
                            return None;
                        }
                        let (val, s) = eval_static_json_with_env(&p.value, env)?;
                        map.insert(key, val);
                        simplified |= s || p.shorthand;
                    }
                    ObjectPropertyKind::MethodProperty(_) => return None,
                }
            }
            Some((serde_json::Value::Object(map), simplified))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Top-level module analysis orchestration
// ---------------------------------------------------------------------------

/// Analyze a parsed Next.js module into compiled IR sites, diagnostics, and erasure safety.
pub fn analyze_nextjs_module(
    ctx: &AdapterContext<'_>,
    bindings: &NextBindings,
    prefix: &str,
) -> NextjsAnalysis {
    let mut analysis = NextjsAnalysis::default();
    let const_env = build_const_json_env(&ctx.program.body);

    // 1. Fold pure static metadata / viewport / generateMetadata exports
    analyze_static_metadata(ctx, &const_env, &mut analysis);

    // 2. Analyze Edge Middleware `export const config = { matcher: ... }`
    let config_var = analyze_middleware_config(ctx, &const_env, &mut analysis);

    // 3. Find runtime matcher runner call sites (e.g. `getMiddlewareRouteMatcher(config.matcher)`)
    if analysis.compiled_matcher.is_some()
        && let Some(cfg_name) = config_var.as_deref()
    {
        collect_matcher_runner_sites(ctx, cfg_name, &mut analysis);
    }

    // 4. Analyze handlers & functions for NextRequest scalarization, pathname dispatch, & NextResponse lowering
    let mut analyzer = ModuleSiteAnalyzer {
        ctx,
        bindings,
        const_env: &const_env,
        prefix,
        scope: ScopeStack::new(),
        next_path_hoist_id: 0,
        compiled_response_spans: FxHashSet::default(),
        had_next_server_fallback: false,
        analysis: &mut analysis,
    };
    analyzer.analyze_program();

    let had_fallback = analyzer.had_next_server_fallback;
    let compiled_spans = analyzer.compiled_response_spans;

    // 5. Determine whether 100% of `next/server` usages compiled cleanly for dead-library erasure
    analysis.can_erase_next_server = bindings.has_next_server()
        && !analysis.response_sites.is_empty()
        && !had_fallback
        && bindings.mutable_bindings.is_empty()
        && !has_remaining_next_server_refs(ctx, bindings, &compiled_spans);

    analysis
}

fn analyze_static_metadata(
    ctx: &AdapterContext<'_>,
    const_env: &ConstJsonEnv,
    analysis: &mut NextjsAnalysis,
) {
    for stmt in &ctx.program.body {
        let Statement::ExportDeclaration(exp) = stmt else {
            continue;
        };
        match &exp.declaration {
            Declaration::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let export_name = id.name.as_str();
                    if export_name != "metadata" && export_name != "viewport" {
                        continue;
                    }
                    let Some(init) = &d.init else {
                        continue;
                    };
                    if let Some((val, true)) = eval_static_json_with_env(init, const_env)
                        && let Ok(folded_js) = serde_json::to_string(&val)
                    {
                        let sp = ByteSpan::new(init.span().start as usize, init.span().end as usize);
                        analysis.metadata_folds.push(StaticMetadataFoldIr {
                            span: sp,
                            folded_js,
                            export_name: export_name.to_string(),
                        });
                        analysis.diagnostics.push(Diagnostic::compiled(
                            "nextjs",
                            "nextjs.metadata.folded",
                            format!("Folded static `{export_name}` export to constant JSON literal"),
                            Some(sp.as_tuple()),
                        ));
                    }
                }
            }
            Declaration::FunctionDeclaration(f) => {
                let Some(id) = &f.id else {
                    continue;
                };
                if id.name.as_str() != "generateMetadata"
                    || f.r#async
                    || f.generator
                    || !f.params.items.is_empty()
                    || f.params.rest.is_some()
                {
                    continue;
                }
                let Some(body) = &f.body else {
                    continue;
                };
                if body.statements.len() != 1 {
                    continue;
                }
                let Statement::ReturnStatement(ret) = &body.statements[0] else {
                    continue;
                };
                let Some(arg) = &ret.argument else {
                    continue;
                };
                let fn_src = &ctx.source[f.span.start as usize..f.span.end as usize];
                let is_closed = verify_closed_pure_fn(fn_src).is_some();
                if let Some((val, simplified)) = eval_static_json_with_env(arg, const_env)
                    && (simplified || is_closed)
                    && let Ok(folded_js) = serde_json::to_string(&val)
                {
                    let orig = &ctx.source[arg.span().start as usize..arg.span().end as usize];
                    if orig.trim() != folded_js {
                        let sp = ByteSpan::new(arg.span().start as usize, arg.span().end as usize);
                        analysis.metadata_folds.push(StaticMetadataFoldIr {
                            span: sp,
                            folded_js,
                            export_name: "generateMetadata".to_string(),
                        });
                        analysis.diagnostics.push(Diagnostic::compiled(
                            "nextjs",
                            "nextjs.metadata.folded",
                            "Folded pure static `generateMetadata()` return value to constant JSON literal",
                            Some(sp.as_tuple()),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
}

fn analyze_middleware_config(
    ctx: &AdapterContext<'_>,
    const_env: &ConstJsonEnv,
    analysis: &mut NextjsAnalysis,
) -> Option<String> {
    let mut exported_names: FxHashSet<&str> = FxHashSet::default();
    for stmt in &ctx.program.body {
        if let Statement::ExportNamedDeclaration(exp) = stmt {
            for sp in &exp.specifiers {
                if sp.exported.name().as_str() == "config" {
                    exported_names.insert(sp.local.name().as_str());
                }
            }
        }
    }

    for stmt in &ctx.program.body {
        let vd = match stmt {
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::VariableDeclaration(vd) => Some((vd.as_ref(), true)),
                _ => None,
            },
            Statement::VariableDeclaration(vd) => Some((vd.as_ref(), false)),
            _ => None,
        };
        let Some((vd, is_direct_export)) = vd else {
            continue;
        };
        for decl in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &decl.id else {
                continue;
            };
            let local_name = id.name.as_str();
            let is_config = (is_direct_export && local_name == "config")
                || exported_names.contains(local_name);
            if !is_config {
                continue;
            }
            let Some(init) = &decl.init else {
                continue;
            };
            let Expression::ObjectExpression(obj) = unwrap_parens_and_ts(init) else {
                continue;
            };
            let matcher_expr = obj.properties.iter().find_map(|p| {
                let ObjectPropertyKind::ObjectProperty(prop) = p else {
                    return None;
                };
                if prop_key_str(&prop.key) == Some("matcher") {
                    Some(&prop.value)
                } else {
                    None
                }
            });
            let Some(matcher_expr) = matcher_expr else {
                continue;
            };
            let sp = ByteSpan::new(
                matcher_expr.span().start as usize,
                matcher_expr.span().end as usize,
            );
            match extract_matcher_patterns(matcher_expr, const_env) {
                MatcherExtractOutcome::Compiled(patterns) => {
                    analysis.diagnostics.push(Diagnostic::compiled(
                        "nextjs",
                        "nextjs.matcher.compiled",
                        format!(
                            "Compiled Next.js middleware `config.matcher` ({} static pattern(s))",
                            patterns.len()
                        ),
                        Some(sp.as_tuple()),
                    ));
                    analysis.compiled_matcher = Some(CompiledMatcherIr {
                        patterns,
                        config_span: sp,
                    });
                    return Some(local_name.to_string());
                }
                MatcherExtractOutcome::Fallback { code, message } => {
                    analysis.diagnostics.push(Diagnostic::fallback(
                        "nextjs",
                        code,
                        message,
                        Some(sp.as_tuple()),
                    ));
                    return None;
                }
            }
        }
    }
    None
}

enum MatcherExtractOutcome {
    Compiled(Vec<MatcherPatternIr>),
    Fallback { code: &'static str, message: String },
}

fn extract_matcher_patterns(
    expr: &Expression<'_>,
    const_env: &ConstJsonEnv,
) -> MatcherExtractOutcome {
    let u = unwrap_parens_and_ts(expr);
    if let Some((serde_json::Value::String(s), _)) = eval_static_json_with_env(u, const_env) {
        return match parse_matcher_pattern(&s) {
            Ok(p) => MatcherExtractOutcome::Compiled(vec![p]),
            Err(err) => MatcherExtractOutcome::Fallback {
                code: "nextjs.matcher_complex.fallback",
                message: err.to_string(),
            },
        };
    }

    let Expression::ArrayExpression(arr) = u else {
        return MatcherExtractOutcome::Fallback {
            code: "nextjs.matcher_complex.fallback",
            message: "dynamic `config.matcher` expression cannot be statically compiled".to_string(),
        };
    };

    let mut patterns = Vec::with_capacity(arr.elements.len());
    for el in &arr.elements {
        let Some(item_expr) = el.as_expression() else {
            return MatcherExtractOutcome::Fallback {
                code: "nextjs.matcher_complex.fallback",
                message: "spread or hole in `config.matcher` cannot be statically compiled"
                    .to_string(),
            };
        };
        let item = unwrap_parens_and_ts(item_expr);
        if let Some((serde_json::Value::String(s), _)) = eval_static_json_with_env(item, const_env) {
            match parse_matcher_pattern(&s) {
                Ok(p) => patterns.push(p),
                Err(err) => {
                    return MatcherExtractOutcome::Fallback {
                        code: "nextjs.matcher_complex.fallback",
                        message: err.to_string(),
                    };
                }
            }
            continue;
        }
        if let Expression::ObjectExpression(obj) = item {
            let mut source_str: Option<String> = None;
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return MatcherExtractOutcome::Fallback {
                        code: "nextjs.matcher_complex.fallback",
                        message: "spread in `config.matcher` entry requires runtime evaluation"
                            .to_string(),
                    };
                };
                let Some(key) = prop_key_str(&p.key) else {
                    return MatcherExtractOutcome::Fallback {
                        code: "nextjs.matcher_complex.fallback",
                        message: "computed key in `config.matcher` entry".to_string(),
                    };
                };
                match key {
                    "source" => {
                        if let Some((serde_json::Value::String(s), _)) =
                            eval_static_json_with_env(&p.value, const_env)
                        {
                            source_str = Some(s);
                        } else {
                            return MatcherExtractOutcome::Fallback {
                                code: "nextjs.matcher_complex.fallback",
                                message: "dynamic `config.matcher[].source`".to_string(),
                            };
                        }
                    }
                    "locale" | "basePath" => {
                        return MatcherExtractOutcome::Fallback {
                            code: "nextjs.i18n_basepath.fallback",
                            message: format!(
                                "`config.matcher` uses `{key}` locale/basePath handling; falling back"
                            ),
                        };
                    }
                    "has" | "missing" => {
                        return MatcherExtractOutcome::Fallback {
                            code: "nextjs.matcher_complex.fallback",
                            message: format!(
                                "`config.matcher` uses conditional `{key}` predicates; falling back"
                            ),
                        };
                    }
                    other => {
                        return MatcherExtractOutcome::Fallback {
                            code: "nextjs.matcher_complex.fallback",
                            message: format!("unsupported `config.matcher` option `{other}`"),
                        };
                    }
                }
            }
            let Some(src) = source_str else {
                return MatcherExtractOutcome::Fallback {
                    code: "nextjs.matcher_complex.fallback",
                    message: "`config.matcher` object entry missing static `source`".to_string(),
                };
            };
            match parse_matcher_pattern(&src) {
                Ok(p) => patterns.push(p),
                Err(err) => {
                    return MatcherExtractOutcome::Fallback {
                        code: "nextjs.matcher_complex.fallback",
                        message: err.to_string(),
                    };
                }
            }
        } else {
            return MatcherExtractOutcome::Fallback {
                code: "nextjs.matcher_complex.fallback",
                message: "non-static entry in `config.matcher`".to_string(),
            };
        }
    }

    MatcherExtractOutcome::Compiled(patterns)
}

fn collect_matcher_runner_sites(
    ctx: &AdapterContext<'_>,
    config_var: &str,
    analysis: &mut NextjsAnalysis,
) {
    struct RunnerFinder<'a> {
        config_var: &'a str,
        sites: Vec<MatcherRunnerSiteIr>,
    }

    impl<'a> Visit<'a> for RunnerFinder<'a> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if call.arguments.len() == 1
                && let Expression::Identifier(callee) = unwrap_parens(&call.callee)
                && matches!(
                    callee.name.as_str(),
                    "getMiddlewareRouteMatcher" | "createRouteMatcher"
                )
                && let Some(Expression::StaticMemberExpression(arg)) =
                    call.arguments[0].as_expression().map(unwrap_parens)
                && arg.property.name.as_str() == "matcher"
                && matches!(
                    unwrap_parens(&arg.object),
                    Expression::Identifier(id) if id.name.as_str() == self.config_var
                )
            {
                self.sites.push(MatcherRunnerSiteIr {
                    span: ByteSpan::new(call.span.start as usize, call.span.end as usize),
                });
                return;
            }
            walk::walk_call_expression(self, call);
        }
    }

    let mut finder = RunnerFinder {
        config_var,
        sites: Vec::new(),
    };
    finder.visit_program(ctx.program);
    analysis.matcher_runner_sites = finder.sites;
}

// ---------------------------------------------------------------------------
// Module site analyzer: NextRequest scalarization + pathname dispatch + NextResponse lowering
// ---------------------------------------------------------------------------

struct ModuleSiteAnalyzer<'a, 'b> {
    ctx: &'a AdapterContext<'a>,
    bindings: &'a NextBindings,
    const_env: &'a ConstJsonEnv,
    prefix: &'a str,
    scope: ScopeStack<'a>,
    next_path_hoist_id: usize,
    compiled_response_spans: FxHashSet<ByteSpan>,
    had_next_server_fallback: bool,
    analysis: &'b mut NextjsAnalysis,
}

impl<'a> ModuleSiteAnalyzer<'a, '_> {
    fn analyze_program(&mut self) {
        self.analyze_stmt_list(&self.ctx.program.body);
    }

    fn analyze_stmt_list(&mut self, stmts: &[Statement<'a>]) {
        let mut idx = 0usize;
        while idx < stmts.len() {
            let stmt = &stmts[idx];
            // Check `const res = NextResponse.*(...); res.headers.set(...); return res;`
            if let Statement::VariableDeclaration(vd) = stmt
                && vd.declarations.len() == 1
                && let Some(skip_count) = self.try_analyze_response_var_chain(vd, stmts, idx)
            {
                idx += 1 + skip_count;
                continue;
            }

            // Check static `pathname` if/else-if or switch dispatch statements
            if self.try_analyze_pathname_dispatch_stmt(stmt) {
                // Still walk inside arm bodies so NextResponse calls & NextRequest reads inside arms get lowered!
            }

            self.analyze_stmt(stmt);
            idx += 1;
        }
    }

    fn analyze_stmt(&mut self, stmt: &Statement<'a>) {
        match stmt {
            Statement::BlockStatement(block) => {
                let mark = self.scope.mark();
                push_stmt_decl_names(&block.body, &mut self.scope);
                self.analyze_stmt_list(&block.body);
                self.scope.pop_to(mark);
            }
            Statement::FunctionDeclaration(f) => {
                self.analyze_function_node(f, false);
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::FunctionDeclaration(f) => {
                    let is_handler = f
                        .id
                        .as_ref()
                        .is_some_and(|id| is_next_handler_export(id.name.as_str()));
                    self.analyze_function_node(f, is_handler);
                }
                Declaration::VariableDeclaration(vd) => {
                    self.analyze_var_decl(vd, true);
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(exp) => match &exp.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    self.analyze_function_node(f, true);
                }
                ExportDefaultDeclarationKind::ArrowFunctionExpression(a) => {
                    self.analyze_arrow_node(a, true);
                }
                ExportDefaultDeclarationKind::FunctionExpression(f) => {
                    self.analyze_function_node(f, true);
                }
                other => {
                    if let Some(expr) = other.as_expression() {
                        self.analyze_expr(expr, ExprRole::Other);
                    }
                }
            },
            Statement::VariableDeclaration(vd) => {
                self.analyze_var_decl(vd, false);
            }
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument {
                    self.analyze_expr(arg, ExprRole::SafeReturn);
                }
            }
            Statement::ExpressionStatement(es) => {
                self.analyze_expr(&es.expression, ExprRole::Other);
            }
            Statement::IfStatement(ifs) => {
                self.analyze_expr(&ifs.test, ExprRole::Other);
                self.analyze_stmt(&ifs.consequent);
                if let Some(alt) = &ifs.alternate {
                    self.analyze_stmt(alt);
                }
            }
            Statement::SwitchStatement(sw) => {
                self.analyze_expr(&sw.discriminant, ExprRole::Other);
                let mark = self.scope.mark();
                for case in &sw.cases {
                    push_stmt_decl_names(&case.consequent, &mut self.scope);
                }
                for case in &sw.cases {
                    if let Some(test) = &case.test {
                        self.analyze_expr(test, ExprRole::Other);
                    }
                    self.analyze_stmt_list(&case.consequent);
                }
                self.scope.pop_to(mark);
            }
            Statement::TryStatement(t) => {
                let mark = self.scope.mark();
                push_stmt_decl_names(&t.block.body, &mut self.scope);
                self.analyze_stmt_list(&t.block.body);
                self.scope.pop_to(mark);
                if let Some(handler) = &t.handler {
                    let hmark = self.scope.mark();
                    if let Some(param) = &handler.param {
                        push_binding_names(&param.pattern, &mut self.scope);
                    }
                    push_stmt_decl_names(&handler.body.body, &mut self.scope);
                    self.analyze_stmt_list(&handler.body.body);
                    self.scope.pop_to(hmark);
                }
                if let Some(fin) = &t.finalizer {
                    let fmark = self.scope.mark();
                    push_stmt_decl_names(&fin.body, &mut self.scope);
                    self.analyze_stmt_list(&fin.body);
                    self.scope.pop_to(fmark);
                }
            }
            Statement::ForStatement(f) => {
                let mark = self.scope.mark();
                if let Some(init) = &f.init {
                    match init {
                        ForStatementInit::VariableDeclaration(vd) => {
                            for d in &vd.declarations {
                                push_binding_names(&d.id, &mut self.scope);
                            }
                            self.analyze_var_decl(vd, false);
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.analyze_expr(e, ExprRole::Other);
                            }
                        }
                    }
                }
                if let Some(test) = &f.test {
                    self.analyze_expr(test, ExprRole::Other);
                }
                if let Some(upd) = &f.update {
                    self.analyze_expr(upd, ExprRole::Other);
                }
                self.analyze_stmt(&f.body);
                self.scope.pop_to(mark);
            }
            Statement::ForOfStatement(f) => {
                let mark = self.scope.mark();
                if let ForStatementLeft::VariableDeclaration(vd) = &f.left {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.scope);
                    }
                }
                self.analyze_expr(&f.right, ExprRole::Other);
                self.analyze_stmt(&f.body);
                self.scope.pop_to(mark);
            }
            Statement::ForInStatement(f) => {
                let mark = self.scope.mark();
                if let ForStatementLeft::VariableDeclaration(vd) = &f.left {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.scope);
                    }
                }
                self.analyze_expr(&f.right, ExprRole::Other);
                self.analyze_stmt(&f.body);
                self.scope.pop_to(mark);
            }
            Statement::WhileStatement(w) => {
                self.analyze_expr(&w.test, ExprRole::Other);
                self.analyze_stmt(&w.body);
            }
            Statement::DoWhileStatement(w) => {
                self.analyze_stmt(&w.body);
                self.analyze_expr(&w.test, ExprRole::Other);
            }
            Statement::LabeledStatement(l) => {
                self.analyze_stmt(&l.body);
            }
            _ => {}
        }
    }

    fn analyze_var_decl(&mut self, vd: &VariableDeclaration<'a>, is_exported: bool) {
        for decl in &vd.declarations {
            let Some(init) = &decl.init else {
                continue;
            };
            let is_handler = is_exported
                && matches!(
                    &decl.id,
                    BindingPattern::BindingIdentifier(id) if is_next_handler_export(id.name.as_str())
                );
            match unwrap_parens_and_ts(init) {
                Expression::ArrowFunctionExpression(a) => self.analyze_arrow_node(a, is_handler),
                Expression::FunctionExpression(f) => self.analyze_function_node(f, is_handler),
                _ => self.analyze_expr(init, ExprRole::Other),
            }
        }
    }

    fn analyze_function_node(&mut self, func: &Function<'a>, is_next_handler: bool) {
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
            if let Some(first_param) = func.params.items.first()
                && let BindingPattern::BindingIdentifier(req_id) = &first_param.pattern
            {
                self.try_scalarize_request_in_body(
                    req_id.name.as_str(),
                    body,
                    is_next_handler,
                );
            }
            self.analyze_stmt_list(&body.statements);
        }
        self.scope.pop_to(mark);
    }

    fn analyze_arrow_node(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        is_next_handler: bool,
    ) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        match &arrow.body {
            ArrowFunctionBody::FunctionBody(body) => {
                push_stmt_decl_names(&body.statements, &mut self.scope);
                if let Some(first_param) = arrow.params.items.first()
                    && let BindingPattern::BindingIdentifier(req_id) = &first_param.pattern
                {
                    self.try_scalarize_request_in_body(
                        req_id.name.as_str(),
                        body,
                        is_next_handler,
                    );
                }
                self.analyze_stmt_list(&body.statements);
            }
            other => {
                if let Some(expr) = other.as_expression() {
                    self.analyze_expr(expr, ExprRole::SafeReturn);
                }
            }
        }
        self.scope.pop_to(mark);
    }

    /// Analyze a local `const res = NextResponse.*(...);` declaration and any immediate
    /// consecutive `res.headers.set("k", "v");` mutations.
    fn try_analyze_response_var_chain(
        &mut self,
        vd: &VariableDeclaration<'a>,
        stmts: &[Statement<'a>],
        decl_idx: usize,
    ) -> Option<usize> {
        let decl = &vd.declarations[0];
        let BindingPattern::BindingIdentifier(res_id) = &decl.id else {
            return None;
        };
        let init = decl.init.as_ref()?;
        let Expression::CallExpression(call) = unwrap_parens_and_ts(init) else {
            return None;
        };
        let method = self.classify_next_response_call(call)?;

        let res_name = res_id.name.as_str();
        let after_stmts = &stmts[decl_idx + 1..];
        let report = analyze_binding_in_stmts(
            res_name,
            after_stmts,
            EscapeOptions {
                forbid_closure_capture: true,
                ignore_before: decl.span.end,
            },
        );

        let call_span = ByteSpan::new(call.span.start as usize, call.span.end as usize);

        // Check for `.cookies` access or mutation -> MUST bail out!
        let touches_cookies = report
            .member_reads
            .iter()
            .chain(report.member_writes.iter())
            .any(|m| matches!(&m.key, AccessKey::Prop(p) if p == "cookies"))
            || report.method_calls.iter().any(|m| m.method == "cookies");
        if touches_cookies {
            self.record_next_server_fallback(
                "nextjs.cookies.fallback",
                format!(
                    "`{res_name}.cookies` mutation/read prevents lowering `NextResponse.{method}`"
                ),
                call_span,
            );
            return Some(0);
        }

        // Check for mutation, closure capture, or unsupported property/method accesses
        let unsafe_read = report.member_reads.iter().any(|m| {
            !matches!(&m.key, AccessKey::Prop(p) if SAFE_RESPONSE_PROPS.contains(&p.as_str()))
        });
        let unsafe_write = !report.member_writes.is_empty();
        let unsafe_method = report
            .method_calls
            .iter()
            .any(|m| !SAFE_RESPONSE_METHODS.contains(&m.method.as_str()));

        if report.mutated
            || report.captured_in_closure
            || unsafe_read
            || unsafe_write
            || unsafe_method
            || (report.escaped && !all_bare_uses_are_returns(res_name, after_stmts))
        {
            self.record_next_server_fallback(
                "nextjs.response_escape.fallback",
                format!(
                    "`{res_name}` escapes into non-Response usage; falling back on `NextResponse.{method}`"
                ),
                call_span,
            );
            return Some(0);
        }

        // Collect immediate consecutive static `res.headers.set("k", "v");` statements
        let mut folded_headers: Vec<StaticHeaderEntry> = Vec::new();
        let mut folded_spans: Vec<ByteSpan> = Vec::new();
        let mut skip_count = 0usize;
        for next_stmt in after_stmts {
            let Some((k, v)) = extract_static_header_set_stmt(next_stmt, res_name, self.const_env)
            else {
                break;
            };
            folded_headers.push(StaticHeaderEntry {
                name: k.to_ascii_lowercase(),
                value: v,
            });
            folded_spans.push(ByteSpan::new(
                next_stmt.span().start as usize,
                next_stmt.span().end as usize,
            ));
            skip_count += 1;
        }

        let Some(mut site) = self.lower_next_response_call(call, method) else {
            return Some(0);
        };
        if !folded_headers.is_empty() {
            apply_folded_headers_to_kind(&mut site.kind, folded_headers);
            site.folded_header_stmt_spans = folded_spans;
        }
        self.compiled_response_spans.insert(site.span);
        self.analysis.diagnostics.push(Diagnostic::compiled(
            "nextjs",
            format!("nextjs.response_{method}.compiled"),
            format!(
                "Compiled `NextResponse.{method}(...)` to direct native `Response`{}",
                if site.folded_header_stmt_spans.is_empty() {
                    ""
                } else {
                    " (with folded header chain)"
                }
            ),
            Some(site.span.as_tuple()),
        ));
        self.analysis.response_sites.push(site);
        Some(skip_count)
    }

    fn analyze_expr(&mut self, expr: &Expression<'a>, role: ExprRole) {
        let u = unwrap_parens_and_ts(expr);
        match u {
            Expression::CallExpression(call) => {
                if let Some(method) = self.classify_next_response_call(call) {
                    let call_span = ByteSpan::new(call.span.start as usize, call.span.end as usize);
                    match role {
                        ExprRole::SafeReturn => {
                            if let Some(site) = self.lower_next_response_call(call, method) {
                                self.compiled_response_spans.insert(site.span);
                                self.analysis.diagnostics.push(Diagnostic::compiled(
                                    "nextjs",
                                    format!("nextjs.response_{method}.compiled"),
                                    format!(
                                        "Compiled `NextResponse.{method}(...)` to direct native `Response`"
                                    ),
                                    Some(site.span.as_tuple()),
                                ));
                                self.analysis.response_sites.push(site);
                            }
                        }
                        ExprRole::CookiesChain => {
                            self.record_next_server_fallback(
                                "nextjs.cookies.fallback",
                                format!(
                                    "chained `.cookies` access prevents lowering `NextResponse.{method}`"
                                ),
                                call_span,
                            );
                        }
                        ExprRole::Other => {
                            self.record_next_server_fallback(
                                "nextjs.response_escape.fallback",
                                format!(
                                    "`NextResponse.{method}` escapes into non-return expression; falling back"
                                ),
                                call_span,
                            );
                        }
                    }
                    // Still visit arguments so nested `req.nextUrl.*` inside payload/init get scalarized!
                    for arg in &call.arguments {
                        if let Some(ae) = arg.as_expression() {
                            self.analyze_expr(ae, ExprRole::Other);
                        }
                    }
                    return;
                }
                self.analyze_expr(&call.callee, ExprRole::Other);
                for arg in &call.arguments {
                    if let Some(ae) = arg.as_expression() {
                        self.analyze_expr(ae, ExprRole::Other);
                    }
                }
            }
            Expression::StaticMemberExpression(s) => {
                let obj_role = if s.property.name.as_str() == "cookies" {
                    ExprRole::CookiesChain
                } else {
                    ExprRole::Other
                };
                self.analyze_expr(&s.object, obj_role);
            }
            Expression::ComputedMemberExpression(c) => {
                let obj_role = if get_static_string(&c.expression).as_deref() == Some("cookies") {
                    ExprRole::CookiesChain
                } else {
                    ExprRole::Other
                };
                self.analyze_expr(&c.object, obj_role);
                self.analyze_expr(&c.expression, ExprRole::Other);
            }
            Expression::ConditionalExpression(c) => {
                self.analyze_expr(&c.test, ExprRole::Other);
                self.analyze_expr(&c.consequent, role);
                self.analyze_expr(&c.alternate, role);
            }
            Expression::LogicalExpression(l) => {
                self.analyze_expr(&l.left, ExprRole::Other);
                self.analyze_expr(&l.right, role);
            }
            Expression::AwaitExpression(a) => {
                self.analyze_expr(&a.argument, role);
            }
            Expression::ArrowFunctionExpression(a) => {
                self.analyze_arrow_node(a, false);
            }
            Expression::FunctionExpression(f) => {
                self.analyze_function_node(f, false);
            }
            Expression::BinaryExpression(b) => {
                self.analyze_expr(&b.left, ExprRole::Other);
                self.analyze_expr(&b.right, ExprRole::Other);
            }
            Expression::UnaryExpression(un) => {
                self.analyze_expr(&un.argument, ExprRole::Other);
            }
            Expression::AssignmentExpression(asg) => {
                self.analyze_expr(&asg.right, ExprRole::Other);
            }
            Expression::SequenceExpression(seq) => {
                for (i, e) in seq.expressions.iter().enumerate() {
                    let sub_role = if i + 1 == seq.expressions.len() {
                        role
                    } else {
                        ExprRole::Other
                    };
                    self.analyze_expr(e, sub_role);
                }
            }
            Expression::ObjectExpression(obj) => {
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            self.analyze_expr(&p.value, ExprRole::Other);
                        }
                        ObjectPropertyKind::SpreadProperty(sp) => {
                            self.analyze_expr(&sp.argument, ExprRole::Other);
                        }
                        ObjectPropertyKind::MethodProperty(m) => {
                            self.analyze_function_node(&m.value, false);
                        }
                    }
                }
            }
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    match el {
                        oxc_ast::ast::ArrayExpressionElement::SpreadElement(sp) => {
                            self.analyze_expr(&sp.argument, ExprRole::Other);
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.analyze_expr(e, ExprRole::Other);
                            }
                        }
                    }
                }
            }
            Expression::NewExpression(ne) => {
                self.analyze_expr(&ne.callee, ExprRole::Other);
                for arg in &ne.arguments {
                    if let Some(ae) = arg.as_expression() {
                        self.analyze_expr(ae, ExprRole::Other);
                    }
                }
            }
            Expression::TemplateLiteral(t) => {
                for e in &t.expressions {
                    self.analyze_expr(e, ExprRole::Other);
                }
            }
            _ => {}
        }
    }

    /// Recognize `<NextResponse>.(json|redirect|next|rewrite)(...)` or `<ns>.NextResponse.(...)`.
    /// Checks shadowing & mutability!
    fn classify_next_response_call(&mut self, call: &CallExpression<'a>) -> Option<&'static str> {
        let Expression::StaticMemberExpression(callee) = unwrap_parens(&call.callee) else {
            return None;
        };
        let method = match callee.property.name.as_str() {
            "json" => "json",
            "redirect" => "redirect",
            "next" => "next",
            "rewrite" => "rewrite",
            _ => return None,
        };

        let root_ident: &str = match unwrap_parens(&callee.object) {
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                if !self.bindings.next_response_vars.contains(name) {
                    return None;
                }
                name
            }
            Expression::StaticMemberExpression(inner)
                if inner.property.name.as_str() == "NextResponse" =>
            {
                let Expression::Identifier(ns_id) = unwrap_parens(&inner.object) else {
                    return None;
                };
                let name = ns_id.name.as_str();
                if !self.bindings.next_server_namespaces.contains(name) {
                    return None;
                }
                name
            }
            _ => return None,
        };

        let call_span = ByteSpan::new(call.span.start as usize, call.span.end as usize);

        if self.scope.is_shadowed(root_ident) {
            self.record_next_server_fallback(
                "nextjs.shadowed_binding.fallback",
                format!(
                    "`{root_ident}` is shadowed in local scope; skipping `NextResponse.{method}` lowering"
                ),
                call_span,
            );
            return None;
        }

        if self.bindings.mutable_bindings.contains(root_ident) {
            self.record_next_server_fallback(
                "nextjs.mutable_binding.fallback",
                format!(
                    "`{root_ident}` is reassigned; skipping `NextResponse.{method}` lowering"
                ),
                call_span,
            );
            return None;
        }

        Some(method)
    }

    fn lower_next_response_call(
        &mut self,
        call: &CallExpression<'a>,
        method: &'static str,
    ) -> Option<NextResponseSiteIr> {
        let span = ByteSpan::new(call.span.start as usize, call.span.end as usize);
        if call
            .arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            self.record_next_server_fallback(
                "nextjs.dynamic_init.fallback",
                format!("spread argument in `NextResponse.{method}(...)`; falling back"),
                span,
            );
            return None;
        }

        let (kind, payload_span, url_span) = match method {
            "json" => {
                let ps = call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .map(|e| ByteSpan::new(e.span().start as usize, e.span().end as usize));
                (self.lower_json_call(call, span)?, ps, None)
            }
            "redirect" => {
                let us = call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .map(|e| ByteSpan::new(e.span().start as usize, e.span().end as usize));
                (self.lower_redirect_call(call, span)?, None, us)
            }
            "next" => (self.lower_next_call(call, span)?, None, None),
            "rewrite" => {
                let us = call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .map(|e| ByteSpan::new(e.span().start as usize, e.span().end as usize));
                (self.lower_rewrite_call(call, span)?, None, us)
            }
            _ => return None,
        };

        Some(NextResponseSiteIr {
            span,
            payload_span,
            url_span,
            kind,
            folded_header_stmt_spans: Vec::new(),
        })
    }

    fn lower_json_call(
        &mut self,
        call: &CallExpression<'a>,
        span: ByteSpan,
    ) -> Option<NextResponseKind> {
        let body_expr = call.arguments.first().and_then(Argument::as_expression)?;
        let payload_js = self.ctx.source
            [body_expr.span().start as usize..body_expr.span().end as usize]
            .to_string();

        let static_json = eval_static_json_preserving_order(body_expr, self.const_env);

        let init = if let Some(init_arg) = call.arguments.get(1).and_then(Argument::as_expression) {
            Some(self.parse_response_init(init_arg, false, span)?)
        } else {
            None
        };

        Some(NextResponseKind::Json {
            payload_js,
            static_json,
            init,
        })
    }

    fn lower_redirect_call(
        &mut self,
        call: &CallExpression<'a>,
        span: ByteSpan,
    ) -> Option<NextResponseKind> {
        let url_expr = call.arguments.first().and_then(Argument::as_expression)?;
        let url_u = unwrap_parens_and_ts(url_expr);
        let url_js =
            self.ctx.source[url_expr.span().start as usize..url_expr.span().end as usize].to_string();
        let url_is_new_url_expr = is_new_url_expr(url_u);

        let static_url = if let Some((serde_json::Value::String(s), _)) =
            eval_static_json_with_env(url_u, self.const_env)
        {
            if is_valid_static_http_url(&s) {
                Some(s)
            } else {
                // Relative or invalid static URL: Next.js throws an error at runtime; bail out!
                self.record_next_server_fallback(
                    "nextjs.invalid_redirect_url.fallback",
                    format!("`NextResponse.redirect` URL `{s}` is not a static absolute http(s) URL"),
                    span,
                );
                return None;
            }
        } else {
            None
        };

        let mut init = ResponseInitIr {
            static_status: Some(307),
            ..ResponseInitIr::default()
        };

        if let Some(arg1) = call.arguments.get(1).and_then(Argument::as_expression) {
            let arg1_u = unwrap_parens_and_ts(arg1);
            if let Some(status) = try_eval_static_u16(arg1_u) {
                if let Err(err) = validate_redirect_status(status) {
                    self.record_next_server_fallback(
                        "nextjs.invalid_redirect_status.fallback",
                        err.to_string(),
                        span,
                    );
                    return None;
                }
                init.static_status = Some(status);
            } else if matches!(arg1_u, Expression::ObjectExpression(_)) {
                init = self.parse_response_init(arg1_u, false, span)?;
                if let Some(st) = init.static_status {
                    if let Err(err) = validate_redirect_status(st) {
                        self.record_next_server_fallback(
                            "nextjs.invalid_redirect_status.fallback",
                            err.to_string(),
                            span,
                        );
                        return None;
                    }
                } else if init.dynamic_status_js.is_none() {
                    init.static_status = Some(307);
                }
            } else {
                self.record_next_server_fallback(
                    "nextjs.dynamic_init.fallback",
                    "dynamic `NextResponse.redirect` second argument; falling back",
                    span,
                );
                return None;
            }
        }

        Some(NextResponseKind::Redirect {
            url_js,
            static_url,
            url_is_new_url_expr,
            init,
        })
    }

    fn lower_next_call(
        &mut self,
        call: &CallExpression<'a>,
        span: ByteSpan,
    ) -> Option<NextResponseKind> {
        let init = if let Some(init_arg) = call.arguments.first().and_then(Argument::as_expression) {
            Some(self.parse_response_init(init_arg, true, span)?)
        } else {
            None
        };
        Some(NextResponseKind::Next { init })
    }

    fn lower_rewrite_call(
        &mut self,
        call: &CallExpression<'a>,
        span: ByteSpan,
    ) -> Option<NextResponseKind> {
        let dest_expr = call.arguments.first().and_then(Argument::as_expression)?;
        let dest_u = unwrap_parens_and_ts(dest_expr);
        let dest_js = self.ctx.source
            [dest_expr.span().start as usize..dest_expr.span().end as usize]
            .to_string();
        let dest_is_new_url_expr = is_new_url_expr(dest_u);

        let static_dest = if let Some((serde_json::Value::String(s), _)) =
            eval_static_json_with_env(dest_u, self.const_env)
        {
            if is_valid_static_http_url(&s) {
                Some(s)
            } else {
                self.record_next_server_fallback(
                    "nextjs.invalid_rewrite_url.fallback",
                    format!("`NextResponse.rewrite` URL `{s}` is not a static absolute http(s) URL"),
                    span,
                );
                return None;
            }
        } else {
            None
        };

        let init = if let Some(init_arg) = call.arguments.get(1).and_then(Argument::as_expression) {
            Some(self.parse_response_init(init_arg, true, span)?)
        } else {
            None
        };

        Some(NextResponseKind::Rewrite {
            dest_js,
            static_dest,
            dest_is_new_url_expr,
            init,
        })
    }

    fn parse_response_init(
        &mut self,
        expr: &Expression<'a>,
        allow_request_field: bool,
        call_span: ByteSpan,
    ) -> Option<ResponseInitIr> {
        let Expression::ObjectExpression(obj) = unwrap_parens_and_ts(expr) else {
            self.record_next_server_fallback(
                "nextjs.dynamic_init.fallback",
                "non-literal `ResponseInit` argument; falling back",
                call_span,
            );
            return None;
        };

        let mut init = ResponseInitIr::default();
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                self.record_next_server_fallback(
                    "nextjs.dynamic_init.fallback",
                    "spread property in `ResponseInit`; falling back",
                    call_span,
                );
                return None;
            };
            let Some(key) = prop_key_str(&p.key) else {
                self.record_next_server_fallback(
                    "nextjs.dynamic_init.fallback",
                    "computed property key in `ResponseInit`; falling back",
                    call_span,
                );
                return None;
            };
            match key {
                "nextConfig" | "url" => {
                    self.record_next_server_fallback(
                        "nextjs.next_config.fallback",
                        format!("`ResponseInit.{key}` requires Next.js runtime; falling back"),
                        call_span,
                    );
                    return None;
                }
                "status" => {
                    if let Some(st) = try_eval_static_u16(&p.value) {
                        init.static_status = Some(st);
                    } else {
                        let s = p.value.span();
                        init.dynamic_status_span =
                            Some(ByteSpan::new(s.start as usize, s.end as usize));
                        init.dynamic_status_js =
                            Some(self.ctx.source[s.start as usize..s.end as usize].to_string());
                    }
                }
                "statusText" => {
                    if let Some((serde_json::Value::String(st), _)) =
                        eval_static_json_with_env(&p.value, self.const_env)
                    {
                        init.status_text = Some(st);
                    } else {
                        self.record_next_server_fallback(
                            "nextjs.dynamic_init.fallback",
                            "dynamic `statusText` in `ResponseInit`; falling back",
                            call_span,
                        );
                        return None;
                    }
                }
                "headers" => {
                    if let Some(static_hdrs) =
                        try_extract_static_headers(&p.value, self.const_env)
                    {
                        for (k, v) in static_hdrs {
                            init.upsert_static_header(&k, v);
                        }
                    } else {
                        let s = p.value.span();
                        init.dynamic_headers_span =
                            Some(ByteSpan::new(s.start as usize, s.end as usize));
                        init.dynamic_headers_js =
                            Some(self.ctx.source[s.start as usize..s.end as usize].to_string());
                    }
                }
                "request" if allow_request_field => {
                    let Expression::ObjectExpression(req_obj) = unwrap_parens_and_ts(&p.value) else {
                        self.record_next_server_fallback(
                            "nextjs.dynamic_init.fallback",
                            "non-literal `init.request` in middleware response; falling back",
                            call_span,
                        );
                        return None;
                    };
                    for rp in &req_obj.properties {
                        let ObjectPropertyKind::ObjectProperty(rprop) = rp else {
                            self.record_next_server_fallback(
                                "nextjs.dynamic_init.fallback",
                                "spread in `init.request`; falling back",
                                call_span,
                            );
                            return None;
                        };
                        if prop_key_str(&rprop.key) == Some("headers") {
                            let s = rprop.value.span();
                            init.request_headers_span =
                                Some(ByteSpan::new(s.start as usize, s.end as usize));
                            init.request_headers_js =
                                Some(self.ctx.source[s.start as usize..s.end as usize].to_string());
                        } else {
                            self.record_next_server_fallback(
                                "nextjs.dynamic_init.fallback",
                                "unsupported property in `init.request`; falling back",
                                call_span,
                            );
                            return None;
                        }
                    }
                }
                other => {
                    self.record_next_server_fallback(
                        "nextjs.dynamic_init.fallback",
                        format!("unsupported `ResponseInit` property `{other}`; falling back"),
                        call_span,
                    );
                    return None;
                }
            }
        }
        Some(init)
    }

    fn record_next_server_fallback(
        &mut self,
        code: &'static str,
        message: impl Into<String>,
        span: ByteSpan,
    ) {
        self.had_next_server_fallback = true;
        self.analysis.diagnostics.push(Diagnostic::fallback(
            "nextjs",
            code,
            message,
            Some(span.as_tuple()),
        ));
    }

    /// Analyze a function body for `NextRequest` scalarization (`req.nextUrl.*`).
    fn try_scalarize_request_in_body(
        &mut self,
        req_param: &str,
        body: &FunctionBody<'a>,
        is_next_handler: bool,
    ) {
        let mut scanner = NextRequestScanner {
            source: self.ctx.source,
            req_param,
            scope: ScopeStack::new(),
            sites: Vec::new(),
            pathname_site_indices: Vec::new(),
            fallback: None,
            has_next_url_usage: false,
        };
        scanner.scan_body(body);

        if let Some((code, msg, sp)) = scanner.fallback {
            if is_next_handler || scanner.has_next_url_usage || self.bindings.has_next_server() {
                self.analysis.diagnostics.push(Diagnostic::fallback(
                    "nextjs",
                    code,
                    msg,
                    Some(sp.as_tuple()),
                ));
            }
            return;
        }

        if scanner.sites.is_empty() {
            return;
        }

        // If `req.nextUrl.pathname` is read 2+ times, hoist ONE `const __ak_next_pN = __ak_next_path(req.url);`
        if scanner.pathname_site_indices.len() >= 2 {
            let local_var = format!("{}_p{}", self.prefix, self.next_path_hoist_id);
            self.next_path_hoist_id += 1;
            self.analysis.pathname_hoists.push(PathnameHoistIr {
                insert_offset: body.span.start as usize + 1,
                local_var: local_var.clone(),
                req_var: req_param.to_string(),
            });
            for idx in scanner.pathname_site_indices {
                scanner.sites[idx].kind = RequestScalarKind::PathnameLocal {
                    local_var: local_var.clone(),
                };
            }
        }

        let count = scanner.sites.len();
        self.analysis.request_scalars.extend(scanner.sites);
        self.analysis.diagnostics.push(Diagnostic::compiled(
            "nextjs",
            "nextjs.request.scalarized",
            format!("Scalarized {count} `NextRequest.nextUrl` access(es) on `{req_param}`"),
            Some((body.span.start as usize, body.span.end as usize)),
        ));
    }

    /// Recognize dense `if (pathname === "/a") { ... } else if (pathname === "/b") { ... }`
    /// chains (`>= target.string_dispatch_threshold` arms) for O(1) dispatch compilation.
    fn try_analyze_pathname_dispatch_stmt(&mut self, stmt: &Statement<'a>) -> bool {
        let Statement::IfStatement(ifs) = stmt else {
            return false;
        };
        let mut scrutinee_js: Option<String> = None;
        let mut scrutinee_span: Option<ByteSpan> = None;
        let mut arms: Vec<PathnameArmIr> = Vec::new();
        let mut default_span: Option<ByteSpan> = None;
        let mut default_is_block = false;

        let mut cur: Option<&oxc_ast::ast::IfStatement<'a>> = Some(ifs);
        while let Some(node) = cur {
            let Some((scrut, s_span, path_str)) =
                extract_static_eq_string(&node.test, self.ctx.source)
            else {
                return false;
            };
            match &scrutinee_js {
                None => {
                    // Only compile pathname-like scrutinees (identifier or `*.pathname`)
                    if !looks_like_pathname_scrutinee(&scrut) {
                        return false;
                    }
                    scrutinee_js = Some(scrut);
                    scrutinee_span = Some(s_span);
                }
                Some(prev) if prev != &scrut => return false,
                Some(_) => {}
            }
            let (body_span, is_block) = stmt_body_span(&node.consequent);
            arms.push(PathnameArmIr {
                path: path_str,
                body_span,
                is_block,
            });
            match &node.alternate {
                Some(Statement::IfStatement(next_if)) => cur = Some(next_if),
                Some(other) => {
                    let (sp, blk) = stmt_body_span(other);
                    default_span = Some(sp);
                    default_is_block = blk;
                    cur = None;
                }
                None => cur = None,
            }
        }

        if arms.len() < self.ctx.target.string_dispatch_threshold {
            return false;
        }
        let (Some(scrutinee), Some(s_span)) = (scrutinee_js, scrutinee_span) else {
            return false;
        };
        let stmt_span = ByteSpan::new(ifs.span.start as usize, ifs.span.end as usize);
        self.analysis.diagnostics.push(Diagnostic::compiled(
            "nextjs",
            "nextjs.pathname_dispatch.compiled",
            format!(
                "Compiled {}-arm pathname dispatch chain into O(1) lookup table",
                arms.len()
            ),
            Some(stmt_span.as_tuple()),
        ));
        self.analysis.pathname_dispatches.push(PathnameDispatchIr {
            stmt_span,
            scrutinee_span: s_span,
            scrutinee_js: scrutinee,
            arms,
            default_span,
            default_is_block,
        });
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExprRole {
    SafeReturn,
    CookiesChain,
    Other,
}

fn is_next_handler_export(name: &str) -> bool {
    ROUTE_HANDLER_EXPORTS.contains(&name) || name == "middleware"
}

fn is_new_url_expr(expr: &Expression<'_>) -> bool {
    let Expression::NewExpression(ne) = unwrap_parens_and_ts(expr) else {
        return false;
    };
    matches!(
        unwrap_parens(&ne.callee),
        Expression::Identifier(id) if id.name.as_str() == "URL"
    )
}

fn is_valid_static_http_url(s: &str) -> bool {
    (s.starts_with("http://") || s.starts_with("https://"))
        && !s.contains(char::is_whitespace)
        && s.len() > "http://a".len()
}

fn try_eval_static_u16(expr: &Expression<'_>) -> Option<u16> {
    let Expression::NumericLiteral(n) = unwrap_parens_and_ts(expr) else {
        return None;
    };
    if n.value.is_finite() && n.value.fract() == 0.0 && (100.0..=599.0).contains(&n.value) {
        Some(n.value as u16)
    } else {
        None
    }
}

fn try_extract_static_headers(
    expr: &Expression<'_>,
    const_env: &ConstJsonEnv,
) -> Option<Vec<(String, String)>> {
    let Expression::ObjectExpression(obj) = unwrap_parens_and_ts(expr) else {
        return None;
    };
    let mut out = Vec::with_capacity(obj.properties.len());
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
            PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
            _ => return None,
        };
        let (serde_json::Value::String(val), _) = eval_static_json_with_env(&p.value, const_env)?
        else {
            return None;
        };
        out.push((key, val));
    }
    Some(out)
}

fn extract_static_header_set_stmt(
    stmt: &Statement<'_>,
    res_var: &str,
    const_env: &ConstJsonEnv,
) -> Option<(String, String)> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let Expression::CallExpression(call) = unwrap_parens(&es.expression) else {
        return None;
    };
    if call.arguments.len() != 2 {
        return None;
    }
    let Expression::StaticMemberExpression(set_me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if set_me.property.name.as_str() != "set" {
        return None;
    }
    let Expression::StaticMemberExpression(hdr_me) = unwrap_parens(&set_me.object) else {
        return None;
    };
    if hdr_me.property.name.as_str() != "headers" {
        return None;
    }
    let Expression::Identifier(obj_id) = unwrap_parens(&hdr_me.object) else {
        return None;
    };
    if obj_id.name.as_str() != res_var {
        return None;
    }
    let k_expr = call.arguments[0].as_expression()?;
    let v_expr = call.arguments[1].as_expression()?;
    let (serde_json::Value::String(k), _) = eval_static_json_with_env(k_expr, const_env)? else {
        return None;
    };
    let (serde_json::Value::String(v), _) = eval_static_json_with_env(v_expr, const_env)? else {
        return None;
    };
    Some((k, v))
}

fn apply_folded_headers_to_kind(kind: &mut NextResponseKind, folded: Vec<StaticHeaderEntry>) {
    let init = match kind {
        NextResponseKind::Json { init, .. }
        | NextResponseKind::Next { init }
        | NextResponseKind::Rewrite { init, .. } => init.get_or_insert_with(ResponseInitIr::default),
        NextResponseKind::Redirect { init, .. } => init,
    };
    for h in folded {
        init.upsert_static_header(&h.name, h.value);
    }
}

/// Verify that every bare identifier reference to `target` in `stmts` (ignoring member reads/calls
/// already vetted by `analyze_binding_in_stmts`) is exclusively a direct `return <target>;`.
fn all_bare_uses_are_returns<'a>(target: &'a str, stmts: &[Statement<'a>]) -> bool {
    struct BareReturnChecker<'a> {
        target: &'a str,
        scope: ScopeStack<'a>,
        non_return_bare_use: bool,
    }

    impl<'a> Visit<'a> for BareReturnChecker<'a> {
        fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decl_names(&block.body, &mut self.scope);
            walk::walk_block_statement(self, block);
            self.scope.pop_to(mark);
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

        fn visit_return_statement(&mut self, ret: &oxc_ast::ast::ReturnStatement<'a>) {
            if let Some(arg) = &ret.argument
                && matches!(
                    unwrap_parens(arg),
                    Expression::Identifier(id)
                        if id.name.as_str() == self.target && !self.scope.is_shadowed(self.target)
                )
            {
                return;
            }
            walk::walk_return_statement(self, ret);
        }

        fn visit_static_member_expression(&mut self, expr: &oxc_ast::ast::StaticMemberExpression<'a>) {
            if matches!(
                unwrap_parens(&expr.object),
                Expression::Identifier(id)
                    if id.name.as_str() == self.target && !self.scope.is_shadowed(self.target)
            ) {
                return;
            }
            walk::walk_static_member_expression(self, expr);
        }

        fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
            if it.name.as_str() == self.target && !self.scope.is_shadowed(self.target) {
                self.non_return_bare_use = true;
            }
        }
    }

    let mut checker = BareReturnChecker {
        target,
        scope: ScopeStack::new(),
        non_return_bare_use: false,
    };
    for s in stmts {
        checker.visit_statement(s);
    }
    !checker.non_return_bare_use
}

// ---------------------------------------------------------------------------
// NextRequest scalarization scanner
// ---------------------------------------------------------------------------

struct NextRequestScanner<'a> {
    source: &'a str,
    req_param: &'a str,
    scope: ScopeStack<'a>,
    sites: Vec<RequestScalarSiteIr>,
    pathname_site_indices: Vec<usize>,
    fallback: Option<(&'static str, String, ByteSpan)>,
    has_next_url_usage: bool,
}

impl<'a> NextRequestScanner<'a> {
    fn scan_body(&mut self, body: &FunctionBody<'a>) {
        // First handle top-level `const { pathname } = req.nextUrl;` destructuring safely
        self.visit_function_body(body);
    }

    fn is_req_ident(&self, expr: &Expression<'a>) -> bool {
        matches!(
            unwrap_parens(expr),
            Expression::Identifier(id)
                if id.name.as_str() == self.req_param && !self.scope.is_shadowed(self.req_param)
        )
    }

    fn is_req_next_url(&self, expr: &Expression<'a>) -> bool {
        matches!(
            unwrap_parens(expr),
            Expression::StaticMemberExpression(me)
                if me.property.name.as_str() == "nextUrl" && self.is_req_ident(&me.object)
        )
    }

    fn is_req_next_url_search_params(&self, expr: &Expression<'a>) -> bool {
        matches!(
            unwrap_parens(expr),
            Expression::StaticMemberExpression(me)
                if me.property.name.as_str() == "searchParams" && self.is_req_next_url(&me.object)
        )
    }

    fn set_fallback(&mut self, code: &'static str, msg: impl Into<String>, span: ByteSpan) {
        if self.fallback.is_none() {
            self.fallback = Some((code, msg.into(), span));
        }
    }
}

impl<'a> Visit<'a> for NextRequestScanner<'a> {
    fn visit_variable_declarator(&mut self, decl: &oxc_ast::ast::VariableDeclarator<'a>) {
        if let Some(init) = &decl.init
            && self.is_req_next_url(init)
            && let BindingPattern::ObjectPattern(obj) = &decl.id
        {
            self.has_next_url_usage = true;
            let sp = ByteSpan::new(decl.span.start as usize, decl.span.end as usize);
            if obj.rest.is_some() || obj.properties.is_empty() {
                self.set_fallback(
                    "nextjs.nexturl_escape.fallback",
                    "destructuring `req.nextUrl` with rest/empty pattern requires `NextURL`",
                    sp,
                );
                return;
            }
            let mut bindings = Vec::with_capacity(obj.properties.len());
            for prop in &obj.properties {
                let Some(key_name) = prop_key_str(&prop.key) else {
                    self.set_fallback(
                        "nextjs.nexturl_escape.fallback",
                        "computed property in `req.nextUrl` destructuring",
                        sp,
                    );
                    return;
                };
                if NEXTURL_I18N_PROPS.contains(&key_name) {
                    self.set_fallback(
                        "nextjs.i18n_basepath.fallback",
                        format!("destructured `req.nextUrl.{key_name}` requires Next.js i18n/basePath"),
                        sp,
                    );
                    return;
                }
                let BindingPattern::BindingIdentifier(local) = &prop.value else {
                    self.set_fallback(
                        "nextjs.nexturl_escape.fallback",
                        "nested/default pattern in `req.nextUrl` destructuring",
                        sp,
                    );
                    return;
                };
                let scalar_prop = match key_name {
                    "pathname" => NextUrlScalarProp::Pathname,
                    "search" => NextUrlScalarProp::Search,
                    "href" => NextUrlScalarProp::Href,
                    other => {
                        self.set_fallback(
                            "nextjs.nexturl_escape.fallback",
                            format!("destructured `req.nextUrl.{other}` requires `NextURL`"),
                            sp,
                        );
                        return;
                    }
                };
                bindings.push(DestructuredNextUrlProp {
                    prop: scalar_prop,
                    local_name: local.name.as_str().to_string(),
                });
            }
            self.sites.push(RequestScalarSiteIr {
                span: sp,
                kind: RequestScalarKind::Destructure {
                    req_var: self.req_param.to_string(),
                    bindings,
                },
            });
            return;
        }
        walk::walk_variable_declarator(self, decl);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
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

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let ArrowFunctionBody::FunctionBody(body) = &arrow.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
        if let AssignmentTarget::StaticMemberExpression(s) = &expr.left
            && (self.is_req_next_url(&s.object) || self.is_req_ident(&s.object))
        {
            self.has_next_url_usage = true;
            self.set_fallback(
                "nextjs.nexturl_mutation.fallback",
                "mutation on `NextRequest` / `req.nextUrl` prevents scalarization",
                ByteSpan::new(expr.span.start as usize, expr.span.end as usize),
            );
            return;
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(callee) = unwrap_parens(&call.callee) {
            let prop = callee.property.name.as_str();
            if prop == "waitUntil" {
                self.set_fallback(
                    "nextjs.wait_until.fallback",
                    "`waitUntil(...)` used in middleware/handler; skipping request scalarization",
                    ByteSpan::new(call.span.start as usize, call.span.end as usize),
                );
                return;
            }
            if self.is_req_next_url(&callee.object) {
                self.has_next_url_usage = true;
                if prop == "clone" {
                    self.set_fallback(
                        "nextjs.nexturl_clone.fallback",
                        "`req.nextUrl.clone()` requires `NextURL` object; falling back",
                        ByteSpan::new(call.span.start as usize, call.span.end as usize),
                    );
                } else {
                    self.set_fallback(
                        "nextjs.nexturl_escape.fallback",
                        format!("`req.nextUrl.{prop}()` requires `NextURL` object; falling back"),
                        ByteSpan::new(call.span.start as usize, call.span.end as usize),
                    );
                }
                return;
            }
            if self.is_req_next_url_search_params(&callee.object) {
                self.has_next_url_usage = true;
                let sp = ByteSpan::new(call.span.start as usize, call.span.end as usize);
                if (prop == "get" || prop == "has")
                    && call.arguments.len() == 1
                    && let Some(arg) = call.arguments[0].as_expression()
                {
                    let key_js =
                        self.source[arg.span().start as usize..arg.span().end as usize].to_string();
                    let kind = if prop == "get" {
                        RequestScalarKind::SearchParamGet {
                            req_var: self.req_param.to_string(),
                            key_js,
                        }
                    } else {
                        RequestScalarKind::SearchParamHas {
                            req_var: self.req_param.to_string(),
                            key_js,
                        }
                    };
                    self.sites.push(RequestScalarSiteIr { span: sp, kind });
                    self.visit_expression(arg);
                    return;
                }
                let code = if matches!(prop, "set" | "append" | "delete" | "sort") {
                    "nextjs.nexturl_mutation.fallback"
                } else {
                    "nextjs.nexturl_escape.fallback"
                };
                self.set_fallback(
                    code,
                    format!("`req.nextUrl.searchParams.{prop}(...)` prevents scalarization"),
                    sp,
                );
                return;
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(&mut self, expr: &oxc_ast::ast::StaticMemberExpression<'a>) {
        let prop = expr.property.name.as_str();
        let sp = ByteSpan::new(expr.span.start as usize, expr.span.end as usize);

        if self.is_req_ident(&expr.object) {
            match prop {
                "geo" => {
                    self.set_fallback(
                        "nextjs.request_geo.fallback",
                        "`req.geo` requires `NextRequest`; skipping scalarization",
                        sp,
                    );
                    return;
                }
                "ip" => {
                    self.set_fallback(
                        "nextjs.request_ip.fallback",
                        "`req.ip` requires `NextRequest`; skipping scalarization",
                        sp,
                    );
                    return;
                }
                "cookies" => {
                    self.set_fallback(
                        "nextjs.cookies.fallback",
                        "`req.cookies` requires `NextRequest`; skipping scalarization",
                        sp,
                    );
                    return;
                }
                "nextUrl" => {
                    // Bare `req.nextUrl` escape (not handled by outer `.pathname`/`.search`/etc.)
                    self.has_next_url_usage = true;
                    self.set_fallback(
                        "nextjs.nexturl_escape.fallback",
                        "bare `req.nextUrl` reference escapes; skipping scalarization",
                        sp,
                    );
                    return;
                }
                _ => {}
            }
        }

        if self.is_req_next_url(&expr.object) {
            self.has_next_url_usage = true;
            if NEXTURL_I18N_PROPS.contains(&prop) {
                self.set_fallback(
                    "nextjs.i18n_basepath.fallback",
                    format!("`req.nextUrl.{prop}` requires Next.js basePath/i18n runtime"),
                    sp,
                );
                return;
            }
            match prop {
                "pathname" => {
                    let idx = self.sites.len();
                    self.sites.push(RequestScalarSiteIr {
                        span: sp,
                        kind: RequestScalarKind::Pathname {
                            req_var: self.req_param.to_string(),
                        },
                    });
                    self.pathname_site_indices.push(idx);
                    return;
                }
                "search" => {
                    self.sites.push(RequestScalarSiteIr {
                        span: sp,
                        kind: RequestScalarKind::Search {
                            req_var: self.req_param.to_string(),
                        },
                    });
                    return;
                }
                "href" => {
                    self.sites.push(RequestScalarSiteIr {
                        span: sp,
                        kind: RequestScalarKind::Href {
                            req_var: self.req_param.to_string(),
                        },
                    });
                    return;
                }
                other => {
                    self.set_fallback(
                        "nextjs.nexturl_escape.fallback",
                        format!("`req.nextUrl.{other}` requires `NextURL`; skipping scalarization"),
                        sp,
                    );
                    return;
                }
            }
        }

        walk::walk_static_member_expression(self, expr);
    }
}

fn extract_static_eq_string(
    expr: &Expression<'_>,
    source: &str,
) -> Option<(String, ByteSpan, String)> {
    let Expression::BinaryExpression(bin) = unwrap_parens(expr) else {
        return None;
    };
    if bin.operator != BinaryOperator::StrictEquality {
        return None;
    }
    if let Some(s) = get_static_string(&bin.right) {
        let sp = bin.left.span();
        return Some((
            source[sp.start as usize..sp.end as usize].trim().to_string(),
            ByteSpan::new(sp.start as usize, sp.end as usize),
            s,
        ));
    }
    if let Some(s) = get_static_string(&bin.left) {
        let sp = bin.right.span();
        return Some((
            source[sp.start as usize..sp.end as usize].trim().to_string(),
            ByteSpan::new(sp.start as usize, sp.end as usize),
            s,
        ));
    }
    None
}

fn looks_like_pathname_scrutinee(scrutinee: &str) -> bool {
    scrutinee.ends_with(".pathname")
        || scrutinee == "pathname"
        || scrutinee == "path"
        || scrutinee.ends_with("Pathname")
}

fn stmt_body_span(stmt: &Statement<'_>) -> (ByteSpan, bool) {
    match stmt {
        Statement::BlockStatement(b) => (
            ByteSpan::new(b.span.start as usize + 1, b.span.end as usize - 1),
            true,
        ),
        other => {
            let sp = other.span();
            (ByteSpan::new(sp.start as usize, sp.end as usize), false)
        }
    }
}

// ---------------------------------------------------------------------------
// Remaining `next/server` reference check for sound dead-library erasure
// ---------------------------------------------------------------------------

fn has_remaining_next_server_refs(
    ctx: &AdapterContext<'_>,
    bindings: &NextBindings,
    compiled_spans: &FxHashSet<ByteSpan>,
) -> bool {
    // If an import statement keeps non-erasable specifiers (like `userAgent`, `after`),
    // we still allow stripping `NextResponse` from the import if it's unused,
    // EXCEPT we must not mark `"next"` / `"next/server"` as 100% erased when other specifiers stay.
    if bindings
        .next_server_imports
        .iter()
        .any(|imp| imp.has_non_erasable_specifiers)
    {
        return true;
    }

    let mut tracked: FxHashSet<&str> = FxHashSet::default();
    for v in &bindings.next_response_vars {
        tracked.insert(v.as_str());
    }
    for v in &bindings.next_request_vars {
        tracked.insert(v.as_str());
    }
    for v in &bindings.next_server_namespaces {
        tracked.insert(v.as_str());
    }

    let mut skip_spans: Vec<ByteSpan> = bindings
        .next_server_imports
        .iter()
        .map(|i| i.span)
        .chain(bindings.fingerprinted_decl_spans.iter().copied())
        .chain(bindings.alias_decl_spans.iter().copied())
        .chain(compiled_spans.iter().copied())
        .collect();
    skip_spans.sort();

    struct RemainingRefFinder<'a> {
        tracked: &'a FxHashSet<&'a str>,
        skip_spans: &'a [ByteSpan],
        scope: ScopeStack<'a>,
        found: bool,
    }

    impl<'a> RemainingRefFinder<'a> {
        fn is_skipped(&self, offset: usize) -> bool {
            self.skip_spans
                .iter()
                .any(|sp| offset >= sp.start && offset < sp.end)
        }
    }

    impl<'a> Visit<'a> for RemainingRefFinder<'a> {
        fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decl_names(&block.body, &mut self.scope);
            walk::walk_block_statement(self, block);
            self.scope.pop_to(mark);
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
            if let ArrowFunctionBody::FunctionBody(body) = &arrow.body {
                push_stmt_decl_names(&body.statements, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, arrow);
            self.scope.pop_to(mark);
        }

        fn visit_export_named_declaration(
            &mut self,
            exp: &oxc_ast::ast::ExportNamedDeclaration<'a>,
        ) {
            for sp in &exp.specifiers {
                if self.tracked.contains(sp.local.name().as_str()) {
                    self.found = true;
                }
            }
            walk::walk_export_named_declaration(self, exp);
        }

        fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
            if self.found {
                return;
            }
            let pos = it.span.start as usize;
            if self.is_skipped(pos) {
                return;
            }
            let name = it.name.as_str();
            if self.tracked.contains(name) && !self.scope.is_shadowed(name) {
                self.found = true;
            }
        }
    }

    let mut finder = RemainingRefFinder {
        tracked: &tracked,
        skip_spans: &skip_spans,
        scope: ScopeStack::new(),
        found: false,
    };
    finder.visit_program(ctx.program);
    finder.found
}
