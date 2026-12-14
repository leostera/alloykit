//! Oxc AST detector, soundness analyzer, and optimization planner for Svelte 5 Runes
//! (`svelte/internal/server` and `svelte/internal/client`).
//!
//! Combines SourceMap V3 provenance with structural AST fingerprinting so all optimizations
//! work on BOTH unbundled ESM and Vite/Rollup/esbuild minified bundles with zero source maps.

use crate::codegen::escape_template_quasi;
use crate::ir::{
    ByteSpan, ClsxInput, DomWriteIr, FallbackRecord, FoldedDerived, FoldedExprKind, FoldedExprSite,
    FusedPayloadSite, ImportPruneEdit, LoweredTemplateEffect, SsrPayloadOp, SsrPushArg,
    SvelteFallbackError, SvelteOptPlan, SveltePrim, SvelteSymbol, TemplateDedupGroup, TemplateKey,
    eval_attr, eval_attr_class, eval_clsx, eval_escape, eval_stringify,
};
use alloyc_adapter::AdapterContext;
use alloyc_mir::{
    ScopeStack, get_static_string, get_static_uint_index, is_pure_constant_literal,
    push_binding_names, push_stmt_decl_names, unwrap_parens,
};
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, AssignmentExpression, AssignmentOperator,
    AssignmentTarget, BinaryOperator, BindingPattern, BlockStatement, CallExpression, CatchClause,
    Expression, ForInStatement, ForOfStatement, ForStatement, ForStatementInit, ForStatementLeft,
    Function, IdentifierReference, ImportDeclarationSpecifier, LogicalOperator, ModuleExportName,
    ObjectPropertyKind, Program, PropertyKey, SequenceExpression, SimpleAssignmentTarget,
    Statement, TemplateLiteral, UnaryOperator, UpdateExpression, VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::ScopeFlags;
use rustc_hash::{FxHashMap, FxHashSet};

/// Tracked ESM import declaration from `svelte/internal/server` or `svelte/internal/client`.
#[derive(Debug, Clone)]
pub struct TrackedSvelteImport {
    pub span: ByteSpan,
    pub specifier: String,
    pub is_namespace: bool,
    pub namespace_local: Option<String>,
    /// `(imported_name, local_name)` pairs for named imports.
    pub named: Vec<(String, String)>,
}

/// All detected Svelte 5 runtime bindings and library statement spans in the bundle.
#[derive(Debug, Default, Clone)]
pub struct DetectedSvelteBindings {
    /// Namespace bindings pointing to `svelte/internal/server` (e.g. `$`).
    pub server_namespaces: FxHashSet<String>,
    /// Namespace bindings pointing to `svelte/internal/client` (e.g. `$`).
    pub client_namespaces: FxHashSet<String>,
    /// Direct or aliased local identifier -> canonical `SvelteSymbol`.
    pub symbols: FxHashMap<String, SvelteSymbol>,
    /// Top-level statement spans belonging to bundled Svelte runtime internals (never rewritten).
    pub lib_stmt_spans: FxHashSet<(u32, u32)>,
    /// Tracked ESM imports eligible for unused-import pruning.
    pub imports: Vec<TrackedSvelteImport>,
    pub has_server_mode: bool,
    pub has_client_mode: bool,
    pub has_payload_param: bool,
}

impl DetectedSvelteBindings {
    pub fn is_empty(&self) -> bool {
        self.server_namespaces.is_empty()
            && self.client_namespaces.is_empty()
            && self.symbols.is_empty()
            && !self.has_payload_param
    }

    pub fn is_svelte_namespace(&self, name: &str) -> bool {
        self.server_namespaces.contains(name) || self.client_namespaces.contains(name)
    }

    pub fn is_any_svelte_binding(&self, name: &str) -> bool {
        self.symbols.contains_key(name) || self.is_svelte_namespace(name)
    }

    fn is_lib_stmt(&self, span: Span) -> bool {
        self.lib_stmt_spans.contains(&(span.start, span.end))
    }

    fn record_symbol(&mut self, local: String, sym: SvelteSymbol) {
        if sym.is_server_only() {
            self.has_server_mode = true;
        }
        if sym.is_client_only() {
            self.has_client_mode = true;
        }
        self.symbols.insert(local, sym);
    }
}

#[inline]
fn span_to_byte_span(span: Span) -> ByteSpan {
    ByteSpan::new(span.start as usize, span.end as usize)
}

#[inline]
fn span_slice(source: &str, span: Span) -> &str {
    &source[span.start as usize..span.end as usize]
}

fn export_name_str<'a>(name: &'a ModuleExportName<'a>) -> Option<&'a str> {
    match name {
        ModuleExportName::IdentifierName(id) => Some(id.name.as_str()),
        ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
        ModuleExportName::StringLiteral(s) => s.value.as_str(),
    }
}

fn property_key_name<'a>(key: &'a PropertyKey<'a>) -> Option<&'a str> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
        PropertyKey::StringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

fn is_svelte_server_specifier(spec: &str) -> bool {
    spec == "svelte/internal/server" || spec.starts_with("svelte/internal/server/")
}

fn is_svelte_client_specifier(spec: &str) -> bool {
    spec == "svelte/internal/client" || spec.starts_with("svelte/internal/client/")
}

/// Resolve whether `callee` calls a known Svelte 5 runtime helper.
/// Supports direct idents (`escape`), namespace calls (`$.escape`, `$["escape"]`),
/// and CJS indirect calls `(0, $.escape)`.
pub fn resolve_svelte_callee(
    callee: &Expression<'_>,
    bindings: &DetectedSvelteBindings,
) -> Option<SvelteSymbol> {
    let mut expr = unwrap_parens(callee);
    // Unwrap esbuild/webpack CJS indirect call `(0, ns.fn)` -> `ns.fn`
    if let Expression::SequenceExpression(seq) = expr
        && seq.expressions.len() == 2
        && matches!(unwrap_parens(&seq.expressions[0]), Expression::NumericLiteral(n) if n.value == 0.0)
    {
        expr = unwrap_parens(&seq.expressions[1]);
    }
    match expr {
        Expression::Identifier(id) => bindings.symbols.get(id.name.as_str()).copied(),
        Expression::StaticMemberExpression(s) => {
            if let Expression::Identifier(obj) = unwrap_parens(&s.object)
                && bindings.is_svelte_namespace(obj.name.as_str())
            {
                return SvelteSymbol::from_export_name(s.property.name.as_str());
            }
            None
        }
        Expression::ComputedMemberExpression(c) => {
            if let Expression::Identifier(obj) = unwrap_parens(&c.object)
                && bindings.is_svelte_namespace(obj.name.as_str())
                && let Some(prop) = get_static_string(&c.expression)
            {
                return SvelteSymbol::from_export_name(&prop);
            }
            None
        }
        _ => None,
    }
}

/// Extract the root identifier referenced by a callee (e.g. `$` in `$.from_html`, or `from_html`).
fn callee_root_ident<'a>(callee: &'a Expression<'a>) -> Option<&'a str> {
    let mut expr = unwrap_parens(callee);
    if let Expression::SequenceExpression(seq) = expr
        && seq.expressions.len() == 2
    {
        expr = unwrap_parens(&seq.expressions[1]);
    }
    match expr {
        Expression::Identifier(id) => Some(id.name.as_str()),
        Expression::StaticMemberExpression(s) => match unwrap_parens(&s.object) {
            Expression::Identifier(id) => Some(id.name.as_str()),
            _ => None,
        },
        Expression::ComputedMemberExpression(c) => match unwrap_parens(&c.object) {
            Expression::Identifier(id) => Some(id.name.as_str()),
            _ => None,
        },
        _ => None,
    }
}

/// Check if an expression is `require("<spec>")` or `__toESM(require("<spec>"))`.
fn extract_require_specifier<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
    let u = unwrap_parens(expr);
    let Expression::CallExpression(call) = u else {
        return None;
    };
    if let Expression::Identifier(id) = unwrap_parens(&call.callee) {
        if id.name.as_str() == "require" && call.arguments.len() == 1 {
            return match call.arguments[0].as_expression().map(unwrap_parens) {
                Some(Expression::StringLiteral(s)) => s.value.as_str(),
                _ => None,
            };
        }
        if (id.name.as_str() == "__toESM" || id.name.as_str() == "_interopRequireWildcard")
            && !call.arguments.is_empty()
            && let Some(arg0) = call.arguments[0].as_expression()
        {
            return extract_require_specifier(arg0);
        }
    }
    None
}

/// Structural AST fingerprinting for a single Svelte 5 runtime function body.
fn fingerprint_svelte_function(
    name: &str,
    param_count: usize,
    body_text: &str,
    from_svelte_prov: bool,
    known_symbols: &FxHashMap<String, SvelteSymbol>,
    clsx_helpers: &FxHashSet<String>,
) -> Option<SvelteSymbol> {
    // 1. Exact Svelte 5 escape(value, is_attr = false): `&amp;` + `&lt;` + (`&quot;` or regex)
    //    and MUST NOT escape `>` or `'` (unlike `escape-html` / React / Lodash / `he`!).
    if (1..=2).contains(&param_count)
        && body_text.contains("&amp;")
        && body_text.contains("&lt;")
        && !body_text.contains("&gt;")
        && !body_text.contains("&#39;")
        && !body_text.contains("&#x27;")
        && !body_text.contains("&apos;")
        && (body_text.contains("&quot;")
            || body_text.contains("[&\"<]")
            || body_text.contains("[&<]"))
    {
        return Some(SvelteSymbol::Escape);
    }

    // 2. stringify(value): short pure helper with `typeof` + `"string"` + `== null` / `""`
    if param_count == 1
        && body_text.len() <= 240
        && body_text.contains("typeof")
        && (body_text.contains("\"string\"") || body_text.contains("'string'"))
        && (body_text.contains("==null") || body_text.contains("== null"))
    {
        return Some(SvelteSymbol::Stringify);
    }

    // 3. attr(name, value, is_boolean = false)
    if (2..=3).contains(&param_count)
        && (body_text.contains("== null") || body_text.contains("==null"))
        && (body_text.contains("=\"") || body_text.contains("=\\\"") || body_text.contains("=`"))
    {
        let calls_escape = known_symbols
            .iter()
            .any(|(k, &sym)| sym == SvelteSymbol::Escape && body_text.contains(&format!("{k}(")));
        if calls_escape || body_text.contains("until-found") || from_svelte_prov {
            return Some(SvelteSymbol::Attr);
        }
    }

    // 4. attr_class(value, hash, directives)
    if (1..=3).contains(&param_count)
        && (body_text.contains(" class=\"")
            || body_text.contains(" class=\\\"")
            || body_text.contains(" class=`"))
    {
        let calls_clsx = known_symbols
            .iter()
            .any(|(k, &sym)| sym == SvelteSymbol::Clsx && body_text.contains(&format!("{k}(")));
        if calls_clsx || body_text.contains("to_class") || from_svelte_prov {
            return Some(SvelteSymbol::AttrClass);
        }
    }

    // 5. clsx (either standalone or delegating to a fingerprinted `toVal` helper)
    if body_text.contains("Array.isArray")
        && (body_text.contains("\"string\"") || body_text.contains("'string'"))
        && (body_text.contains("\"number\"") || body_text.contains("'number'"))
        && body_text.contains(" in ")
        && (name == "clsx"
            || body_text.contains("arguments")
            || body_text.contains("...")
            || from_svelte_prov)
    {
        return Some(SvelteSymbol::Clsx);
    }
    if !clsx_helpers.is_empty()
        && clsx_helpers
            .iter()
            .any(|h| body_text.contains(&format!("{h}(")))
        && (body_text.contains("arguments")
            || body_text.contains("...")
            || body_text.contains("typeof"))
    {
        return Some(SvelteSymbol::Clsx);
    }

    // 6. from_html / template / from_svg / from_mathml
    if (1..=2).contains(&param_count)
        && (body_text.contains("cloneNode") || body_text.contains("importNode"))
        && (body_text.contains("<!>")
            || body_text.contains("create_fragment_from_html")
            || body_text.contains("innerHTML")
            || body_text.contains("\"template\"")
            || body_text.contains("'template'"))
    {
        if body_text.contains("http://www.w3.org/2000/svg") || name == "from_svg" {
            return Some(SvelteSymbol::FromSvg);
        }
        if body_text.contains("http://www.w3.org/1998/Math/MathML") || name == "from_mathml" {
            return Some(SvelteSymbol::FromMathml);
        }
        if name == "template" {
            return Some(SvelteSymbol::Template);
        }
        return Some(SvelteSymbol::FromHtml);
    }

    // 7. set_text(text, value): `.__t` + `.nodeValue`
    if param_count == 2 && body_text.contains(".__t") && body_text.contains(".nodeValue") {
        return Some(SvelteSymbol::SetText);
    }

    // 8. set_attribute(element, attribute, value, skip_warning): `.__attributes` + `removeAttribute` + `setAttribute`
    if (2..=4).contains(&param_count)
        && body_text.contains(".__attributes")
        && body_text.contains("removeAttribute")
        && body_text.contains("setAttribute")
    {
        return Some(SvelteSymbol::SetAttribute);
    }

    // 9. set_class(dom, is_html, value, ...): `.__className` or `.className` + `setAttribute("class"`
    if (2..=6).contains(&param_count)
        && (body_text.contains(".__className") || body_text.contains(".className"))
        && (body_text.contains("setAttribute(\"class\"")
            || body_text.contains("setAttribute('class'")
            || body_text.contains("removeAttribute(\"class\"")
            || body_text.contains("removeAttribute('class'"))
    {
        return Some(SvelteSymbol::SetClass);
    }

    // 10. template_effect(fn, deps?)
    if (1..=2).contains(&param_count)
        && (name == "template_effect"
            || (from_svelte_prov && body_text.contains("RENDER_EFFECT"))
            || (body_text.contains("render_effect") && body_text.contains("deps")))
    {
        return Some(SvelteSymbol::TemplateEffect);
    }

    // 11. derived / derived_by (Svelte 5 Derived signal object shape)
    if param_count == 1
        && body_text.contains("reactions")
        && body_text.contains("deps")
        && (body_text.contains("fn:") || body_text.contains("fn,") || body_text.contains("fn "))
    {
        if name == "derived_by" {
            return Some(SvelteSymbol::DerivedBy);
        }
        return Some(SvelteSymbol::Derived);
    }

    // 12. get(signal) (Svelte 5 signal read)
    if param_count == 1
        && body_text.contains(".reactions")
        && body_text.contains(".v")
        && (body_text.contains("active_reaction") || body_text.contains("update_derived"))
    {
        return Some(SvelteSymbol::Get);
    }

    // 13. set(source, value) (Svelte 5 signal write)
    if (2..=3).contains(&param_count)
        && (body_text.contains(".v =") || body_text.contains(".v="))
        && (body_text.contains("mark_reactions") || body_text.contains(".reactions"))
    {
        return Some(SvelteSymbol::Set);
    }

    // 14. state / source(v)
    if (1..=2).contains(&param_count)
        && body_text.contains("reactions:")
        && body_text.contains("wv:")
        && body_text.contains("rv:")
    {
        return Some(SvelteSymbol::State);
    }

    // Fallback: if statement provenance is `"svelte"`, match exact canonical name!
    if from_svelte_prov {
        return SvelteSymbol::from_export_name(name);
    }

    None
}

fn looks_like_clsx_to_val(param_count: usize, body_text: &str) -> bool {
    param_count == 1
        && body_text.contains("Array.isArray")
        && (body_text.contains("\"string\"") || body_text.contains("'string'"))
        && (body_text.contains("\"number\"") || body_text.contains("'number'"))
        && body_text.contains(" in ")
}

struct NamespaceObjectMatch {
    is_server: bool,
    is_client: bool,
    targets: Vec<(SvelteSymbol, String)>,
}

/// Inspect an object expression to see if it is a bundled Svelte namespace object
/// (containing >= 2 canonical Svelte internal helper properties).
fn inspect_namespace_object(
    obj: &oxc_ast::ast::ObjectExpression<'_>,
) -> Option<NamespaceObjectMatch> {
    let mut server_hits = 0usize;
    let mut client_hits = 0usize;
    let mut targets = Vec::new();
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            continue;
        };
        let Some(key) = property_key_name(&p.key) else {
            continue;
        };
        if let Some(sym) = SvelteSymbol::from_export_name(key) {
            if sym.is_server_only() {
                server_hits += 1;
            } else if sym.is_client_only() {
                client_hits += 1;
            } else {
                server_hits += 1;
                client_hits += 1;
            }
            // Extract target identifier from `{ escape: xe }` or `{ escape: () => xe }`
            let val = unwrap_parens(&p.value);
            if let Expression::Identifier(id) = val {
                targets.push((sym, id.name.as_str().to_string()));
            } else if let Expression::ArrowFunctionExpression(arrow) = val
                && let Some(body) = arrow.body.as_expression()
                && let Expression::Identifier(id) = unwrap_parens(body)
            {
                targets.push((sym, id.name.as_str().to_string()));
            }
        }
    }
    // Require at least one Svelte-unique export key so generic `{ get, set }` or
    // `{ escape, stringify }` objects in non-Svelte bundles NEVER match!
    let has_unique_svelte_key = targets.iter().any(|(sym, _)| {
        matches!(
            sym,
            SvelteSymbol::AttrClass
                | SvelteSymbol::FromHtml
                | SvelteSymbol::FromSvg
                | SvelteSymbol::FromMathml
                | SvelteSymbol::TemplateEffect
                | SvelteSymbol::SetText
                | SvelteSymbol::SetAttribute
                | SvelteSymbol::SetClass
                | SvelteSymbol::DerivedBy
        )
    });
    if server_hits + client_hits >= 2 && has_unique_svelte_key {
        Some(NamespaceObjectMatch {
            is_server: server_hits > 0,
            is_client: client_hits > 0,
            targets,
        })
    } else {
        None
    }
}

/// Detect whether any function in the module uses a `$$payload` or `$$renderer` parameter.
struct PayloadParamScanner {
    found: bool,
}

impl<'a> Visit<'a> for PayloadParamScanner {
    fn visit_formal_parameter(&mut self, param: &oxc_ast::ast::FormalParameter<'a>) {
        if self.found {
            return;
        }
        if let BindingPattern::BindingIdentifier(id) = &param.pattern
            && matches!(id.name.as_str(), "$$payload" | "$$renderer")
        {
            self.found = true;
            return;
        }
        walk::walk_formal_parameter(self, param);
    }
}

fn has_svelte_signal(ctx: &AdapterContext<'_>) -> bool {
    if let Some(p) = ctx.provenance {
        if p.has_any_package(|pkg| pkg == "svelte" || pkg.starts_with("svelte/")) {
            return true;
        }
        // Provenance exclusivity: if the bundle carries a real SourceMap V3 with packages
        // and NONE of them is `svelte`, bail immediately (zero false positives on React/Node!).
        if p.has_sourcemap()
            && p.has_any_package(|pkg| !pkg.is_empty() && pkg != "user")
            && !ctx.source.contains("svelte/internal")
        {
            return false;
        }
    }
    let s = ctx.source;
    s.contains("svelte/internal")
        || s.contains("$$payload")
        || s.contains("$$renderer")
        || s.contains("create_fragment_from_html")
        || s.contains("template_effect")
        || s.contains("disclose-version")
        || s.contains("__svelte")
        || (s.contains("<!--[-->") && s.contains("<!--]-->"))
        || s.contains(".__attributes")
        || s.contains("active_reaction")
        || s.contains("mark_reactions")
        || s.contains("update_derived")
        || (s.contains("<!>") && s.contains("cloneNode") && s.contains("template"))
}

/// Detect all Svelte 5 server & client bindings via ESM imports, CJS requires,
/// SourceMap V3 provenance, and structural Oxc AST fingerprinting.
pub fn detect_svelte_bindings(ctx: &AdapterContext<'_>) -> DetectedSvelteBindings {
    let mut bindings = DetectedSvelteBindings::default();
    if !has_svelte_signal(ctx) {
        return bindings;
    }

    // Check SourceMap V3 source list for svelte internal paths.
    if let Some(prov) = ctx.provenance
        && let Some(sm) = prov.source_map()
    {
        for src in sm.get_sources().flatten() {
            if src.contains("svelte") && src.contains("internal/server") {
                bindings.has_server_mode = true;
            }
            if src.contains("svelte") && src.contains("internal/client") {
                bindings.has_client_mode = true;
            }
        }
    }

    // 1. Direct ESM imports (`svelte/internal/server`, `svelte/internal/client`)
    for stmt in &ctx.program.body {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        let Some(spec) = imp.source.value.as_str() else {
            continue;
        };
        let is_server = is_svelte_server_specifier(spec);
        let is_client = is_svelte_client_specifier(spec);
        if !is_server && !is_client {
            continue;
        }
        if is_server {
            bindings.has_server_mode = true;
        }
        if is_client {
            bindings.has_client_mode = true;
        }
        let mut tracked = TrackedSvelteImport {
            span: span_to_byte_span(imp.span),
            specifier: spec.to_string(),
            is_namespace: false,
            namespace_local: None,
            named: Vec::new(),
        };
        if let Some(specifiers) = &imp.specifiers {
            for s in specifiers {
                match s {
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                        let local = ns.local.name.as_str().to_string();
                        if is_server {
                            bindings.server_namespaces.insert(local.clone());
                        }
                        if is_client {
                            bindings.client_namespaces.insert(local.clone());
                        }
                        tracked.is_namespace = true;
                        tracked.namespace_local = Some(local);
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(named) => {
                        if let Some(orig) = export_name_str(&named.imported) {
                            let local = named.local.name.as_str().to_string();
                            if let Some(sym) = SvelteSymbol::from_export_name(orig) {
                                bindings.record_symbol(local.clone(), sym);
                            }
                            tracked.named.push((orig.to_string(), local));
                        }
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {}
                }
            }
        }
        if tracked.is_namespace || !tracked.named.is_empty() {
            bindings.imports.push(tracked);
        }
    }

    // 2. CJS require bindings (`var $ = require("svelte/internal/server")` or destructured)
    for stmt in &ctx.program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        for decl in &vd.declarations {
            let Some(init) = &decl.init else {
                continue;
            };
            let Some(spec) = extract_require_specifier(init) else {
                continue;
            };
            let is_server = is_svelte_server_specifier(spec);
            let is_client = is_svelte_client_specifier(spec);
            if !is_server && !is_client {
                continue;
            }
            if is_server {
                bindings.has_server_mode = true;
            }
            if is_client {
                bindings.has_client_mode = true;
            }
            match &decl.id {
                BindingPattern::BindingIdentifier(id) => {
                    let local = id.name.as_str().to_string();
                    if is_server {
                        bindings.server_namespaces.insert(local.clone());
                    }
                    if is_client {
                        bindings.client_namespaces.insert(local);
                    }
                }
                BindingPattern::ObjectPattern(obj) => {
                    for prop in &obj.properties {
                        if let Some(orig) = property_key_name(&prop.key)
                            && let BindingPattern::BindingIdentifier(local) = &prop.value
                            && let Some(sym) = SvelteSymbol::from_export_name(orig)
                        {
                            bindings.record_symbol(local.name.as_str().to_string(), sym);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 3. Provenance + structural AST fingerprinting over top-level declarations (2 rounds so
    //    `attr` / `attr_class` / `clsx` can recognize calls to already-detected `escape` / `toVal`).
    let mut clsx_helpers: FxHashSet<String> = FxHashSet::default();
    for _round in 0..2 {
        for stmt in &ctx.program.body {
            let stmt_span = stmt.span();
            let stmt_pkg = ctx.provenance.map(|p| p.pkg_at(stmt_span.start as usize));
            let from_svelte_prov = stmt_pkg == Some("svelte");
            // Never fingerprint a declaration proven by SourceMap V3 to belong to another npm package!
            if let Some(pkg) = stmt_pkg
                && !pkg.is_empty()
                && pkg != "user"
                && pkg != "svelte"
            {
                continue;
            }
            if from_svelte_prov {
                bindings
                    .lib_stmt_spans
                    .insert((stmt_span.start, stmt_span.end));
            }

            match stmt {
                Statement::FunctionDeclaration(func) => {
                    let Some(id) = &func.id else {
                        continue;
                    };
                    let local = id.name.as_str();
                    // Provenance original symbol lookup
                    if from_svelte_prov
                        && let Some(prov) = ctx.provenance
                        && let Some(("svelte", Some(orig))) =
                            prov.lookup_symbol(id.span.start as usize)
                        && let Some(sym) = SvelteSymbol::from_export_name(orig)
                    {
                        bindings.record_symbol(local.to_string(), sym);
                        continue;
                    }
                    let body_text = span_slice(ctx.source, func.span);
                    let param_count = func.params.items.len();
                    if looks_like_clsx_to_val(param_count, body_text) {
                        clsx_helpers.insert(local.to_string());
                    }
                    if let Some(sym) = fingerprint_svelte_function(
                        local,
                        param_count,
                        body_text,
                        from_svelte_prov,
                        &bindings.symbols,
                        &clsx_helpers,
                    ) {
                        bindings.record_symbol(local.to_string(), sym);
                        bindings
                            .lib_stmt_spans
                            .insert((stmt_span.start, stmt_span.end));
                    }
                }
                Statement::VariableDeclaration(vd) => {
                    for decl in &vd.declarations {
                        let BindingPattern::BindingIdentifier(id) = &decl.id else {
                            continue;
                        };
                        let local = id.name.as_str();
                        let Some(init) = &decl.init else {
                            continue;
                        };
                        let decl_from_prov = from_svelte_prov
                            || ctx
                                .provenance
                                .is_some_and(|p| p.pkg_at(id.span.start as usize) == "svelte");
                        if decl_from_prov
                            && let Some(prov) = ctx.provenance
                            && let Some(("svelte", Some(orig))) =
                                prov.lookup_symbol(id.span.start as usize)
                            && let Some(sym) = SvelteSymbol::from_export_name(orig)
                        {
                            bindings.record_symbol(local.to_string(), sym);
                            bindings
                                .lib_stmt_spans
                                .insert((stmt_span.start, stmt_span.end));
                            continue;
                        }
                        let u = unwrap_parens(init);
                        match u {
                            Expression::FunctionExpression(func) => {
                                let body_text = span_slice(ctx.source, func.span);
                                if looks_like_clsx_to_val(func.params.items.len(), body_text) {
                                    clsx_helpers.insert(local.to_string());
                                }
                                if let Some(sym) = fingerprint_svelte_function(
                                    local,
                                    func.params.items.len(),
                                    body_text,
                                    decl_from_prov,
                                    &bindings.symbols,
                                    &clsx_helpers,
                                ) {
                                    bindings.record_symbol(local.to_string(), sym);
                                    if vd.declarations.len() == 1 {
                                        bindings
                                            .lib_stmt_spans
                                            .insert((stmt_span.start, stmt_span.end));
                                    }
                                }
                            }
                            Expression::ArrowFunctionExpression(arrow) => {
                                let body_text = span_slice(ctx.source, arrow.span);
                                if looks_like_clsx_to_val(arrow.params.items.len(), body_text) {
                                    clsx_helpers.insert(local.to_string());
                                }
                                if let Some(sym) = fingerprint_svelte_function(
                                    local,
                                    arrow.params.items.len(),
                                    body_text,
                                    decl_from_prov,
                                    &bindings.symbols,
                                    &clsx_helpers,
                                ) {
                                    bindings.record_symbol(local.to_string(), sym);
                                    if vd.declarations.len() == 1 {
                                        bindings
                                            .lib_stmt_spans
                                            .insert((stmt_span.start, stmt_span.end));
                                    }
                                }
                            }
                            Expression::ObjectExpression(obj) => {
                                if let Some(ns_match) = inspect_namespace_object(obj) {
                                    if ns_match.is_server {
                                        bindings.has_server_mode = true;
                                        bindings.server_namespaces.insert(local.to_string());
                                    }
                                    if ns_match.is_client {
                                        bindings.has_client_mode = true;
                                        bindings.client_namespaces.insert(local.to_string());
                                    }
                                    for (sym, tgt) in ns_match.targets {
                                        bindings.record_symbol(tgt, sym);
                                    }
                                    if vd.declarations.len() == 1 {
                                        bindings
                                            .lib_stmt_spans
                                            .insert((stmt_span.start, stmt_span.end));
                                    }
                                }
                            }
                            Expression::CallExpression(call) => {
                                // `Object.freeze({ __proto__: null, escape: xe, ... })`
                                if call.arguments.len() == 1
                                    && let Some(Expression::ObjectExpression(obj)) =
                                        call.arguments[0].as_expression().map(unwrap_parens)
                                    && let Some(ns_match) = inspect_namespace_object(obj)
                                {
                                    if ns_match.is_server {
                                        bindings.has_server_mode = true;
                                        bindings.server_namespaces.insert(local.to_string());
                                    }
                                    if ns_match.is_client {
                                        bindings.has_client_mode = true;
                                        bindings.client_namespaces.insert(local.to_string());
                                    }
                                    for (sym, tgt) in ns_match.targets {
                                        bindings.record_symbol(tgt, sym);
                                    }
                                    if vd.declarations.len() == 1 {
                                        bindings
                                            .lib_stmt_spans
                                            .insert((stmt_span.start, stmt_span.end));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Statement::ExpressionStatement(es) => {
                    // `__export(server_exports, { escape: () => escape, attr: () => attr })`
                    if let Expression::CallExpression(call) = unwrap_parens(&es.expression)
                        && call.arguments.len() == 2
                        && let Some(Expression::Identifier(ns)) =
                            call.arguments[0].as_expression().map(unwrap_parens)
                        && let Some(Expression::ObjectExpression(obj)) =
                            call.arguments[1].as_expression().map(unwrap_parens)
                        && let Some(ns_match) = inspect_namespace_object(obj)
                    {
                        if ns_match.is_server {
                            bindings.has_server_mode = true;
                            bindings.server_namespaces.insert(ns.name.as_str().to_string());
                        }
                        if ns_match.is_client {
                            bindings.has_client_mode = true;
                            bindings.client_namespaces.insert(ns.name.as_str().to_string());
                        }
                        for (sym, tgt) in ns_match.targets {
                            bindings.record_symbol(tgt, sym);
                        }
                        bindings
                            .lib_stmt_spans
                            .insert((stmt_span.start, stmt_span.end));
                    }
                }
                _ => {}
            }
        }
    }

    // 4. Propagate top-level aliases (`var e = $.escape;`, `const { attr: a } = $;`, `var f = e;`)
    for _ in 0..3 {
        let prev_count = bindings.symbols.len()
            + bindings.server_namespaces.len()
            + bindings.client_namespaces.len();
        for stmt in &ctx.program.body {
            let Statement::VariableDeclaration(vd) = stmt else {
                continue;
            };
            for decl in &vd.declarations {
                let Some(init) = &decl.init else {
                    continue;
                };
                let u = unwrap_parens(init);
                match &decl.id {
                    BindingPattern::BindingIdentifier(lhs) => {
                        let lhs_name = lhs.name.as_str().to_string();
                        if let Some(sym) = resolve_svelte_callee(u, &bindings) {
                            bindings.record_symbol(lhs_name, sym);
                        } else if let Expression::Identifier(rhs) = u {
                            let rhs_name = rhs.name.as_str();
                            if bindings.server_namespaces.contains(rhs_name) {
                                bindings.server_namespaces.insert(lhs_name.clone());
                            }
                            if bindings.client_namespaces.contains(rhs_name) {
                                bindings.client_namespaces.insert(lhs_name);
                            }
                        }
                    }
                    BindingPattern::ObjectPattern(obj) => {
                        if let Expression::Identifier(rhs) = u
                            && bindings.is_svelte_namespace(rhs.name.as_str())
                        {
                            for prop in &obj.properties {
                                if let Some(orig) = property_key_name(&prop.key)
                                    && let BindingPattern::BindingIdentifier(local) = &prop.value
                                    && let Some(sym) = SvelteSymbol::from_export_name(orig)
                                {
                                    bindings.record_symbol(local.name.as_str().to_string(), sym);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let next_count = bindings.symbols.len()
            + bindings.server_namespaces.len()
            + bindings.client_namespaces.len();
        if next_count == prev_count {
            break;
        }
    }

    // 5. Check for explicit `$$payload` / `$$renderer` parameters even if no runtime import exists.
    if ctx.source.contains("$$payload") || ctx.source.contains("$$renderer") {
        let mut scanner = PayloadParamScanner { found: false };
        scanner.visit_program(ctx.program);
        if scanner.found {
            bindings.has_payload_param = true;
            bindings.has_server_mode = true;
        }
    }

    // 6. Final Svelte-anchor gate: when there is NO Svelte provenance, NO Svelte ESM/CJS import,
    //    NO `$$payload`/`$$renderer`, and NO Svelte-unique runtime symbol (only generic helpers
    //    like `escape`/`clsx`/`stringify`/`attr`/`get`/`set`), return empty so unrelated React,
    //    Tailwind, or Node/Workers bundles NEVER suffer false-positive rewrites or diagnostics!
    let has_svelte_prov = ctx
        .provenance
        .is_some_and(|p| p.has_any_package(|pkg| pkg == "svelte" || pkg.starts_with("svelte/")));
    let has_svelte_unique_sym = bindings.symbols.values().any(|sym| {
        matches!(
            sym,
            SvelteSymbol::AttrClass
                | SvelteSymbol::FromHtml
                | SvelteSymbol::FromSvg
                | SvelteSymbol::FromMathml
                | SvelteSymbol::TemplateEffect
                | SvelteSymbol::SetText
                | SvelteSymbol::SetAttribute
                | SvelteSymbol::SetClass
                | SvelteSymbol::DerivedBy
        )
    });
    let has_svelte_hydration_pair =
        ctx.source.contains("<!--[-->") && ctx.source.contains("<!--]-->");
    if !has_svelte_prov
        && bindings.imports.is_empty()
        && bindings.server_namespaces.is_empty()
        && bindings.client_namespaces.is_empty()
        && !bindings.has_payload_param
        && !has_svelte_unique_sym
        && !has_svelte_hydration_pair
    {
        return DetectedSvelteBindings::default();
    }

    bindings
}

// Lexical constant environment and compile-time expression evaluator

/// Entry in the scoped constant environment.
#[derive(Debug, Clone)]
enum ConstEntry {
    /// A proven non-mutated `const` primitive binding.
    ConstPrim(SveltePrim),
    /// A proven non-mutated, non-escaping constant `$.derived` binding.
    ConstDerived(SveltePrim),
    /// Explicitly shadowed / dynamic / mutable binding (blocks outer const lookup).
    Dynamic,
}

/// Scoped constant environment with mark/pop lexical shadowing.
#[derive(Debug, Default)]
struct ConstEnv {
    stack: Vec<(String, ConstEntry)>,
}

impl ConstEnv {
    fn mark(&self) -> usize {
        self.stack.len()
    }

    fn pop_to(&mut self, mark: usize) {
        self.stack.truncate(mark);
    }

    fn push_const(&mut self, name: &str, val: SveltePrim) {
        self.stack.push((name.to_string(), ConstEntry::ConstPrim(val)));
    }

    fn push_derived(&mut self, name: &str, val: SveltePrim) {
        self.stack
            .push((name.to_string(), ConstEntry::ConstDerived(val)));
    }

    fn push_dynamic(&mut self, name: &str) {
        self.stack.push((name.to_string(), ConstEntry::Dynamic));
    }

    fn lookup_const(&self, name: &str) -> Option<&SveltePrim> {
        for (k, entry) in self.stack.iter().rev() {
            if k == name {
                return match entry {
                    ConstEntry::ConstPrim(p) => Some(p),
                    ConstEntry::ConstDerived(_) | ConstEntry::Dynamic => None,
                };
            }
        }
        None
    }

    fn lookup_derived(&self, name: &str) -> Option<&SveltePrim> {
        for (k, entry) in self.stack.iter().rev() {
            if k == name {
                return match entry {
                    ConstEntry::ConstDerived(p) => Some(p),
                    ConstEntry::ConstPrim(_) | ConstEntry::Dynamic => None,
                };
            }
        }
        None
    }

    fn push_pattern_dynamic(&mut self, pat: &BindingPattern<'_>) {
        match pat {
            BindingPattern::BindingIdentifier(id) => self.push_dynamic(id.name.as_str()),
            BindingPattern::ObjectPattern(obj) => {
                for p in &obj.properties {
                    self.push_pattern_dynamic(&p.value);
                }
                if let Some(rest) = &obj.rest {
                    self.push_pattern_dynamic(&rest.argument);
                }
            }
            BindingPattern::ArrayPattern(arr) => {
                for el in &arr.elements {
                    if let Some(bp) = el.as_binding_pattern() {
                        self.push_pattern_dynamic(bp);
                    }
                }
                if let Some(rest) = &arr.rest {
                    self.push_pattern_dynamic(&rest.argument);
                }
            }
            BindingPattern::AssignmentPattern(a) => self.push_pattern_dynamic(&a.left),
        }
    }

    /// Pre-push all declarations in a statement list as `Dynamic` first so hoisted/later
    /// bindings shadow outer constants; then sequential traversal updates pure `const`s.
    fn push_stmts_shadow(&mut self, stmts: &[Statement<'_>]) {
        for stmt in stmts {
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        self.push_pattern_dynamic(&d.id);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.push_dynamic(id.name.as_str());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.push_dynamic(id.name.as_str());
                    }
                }
                _ => {}
            }
        }
    }
}

/// Evaluate a pure compile-time `ClsxInput` argument tree (primitives, nested arrays, plain objects).
fn eval_clsx_input(
    expr: &Expression<'_>,
    bindings: &DetectedSvelteBindings,
    env: &ConstEnv,
) -> Option<ClsxInput> {
    let u = unwrap_parens(expr);
    if let Some(p) = eval_static_prim(u, bindings, env) {
        return Some(ClsxInput::Prim(p));
    }
    match u {
        Expression::ArrayExpression(arr) => {
            let mut elems = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                match el {
                    ArrayExpressionElement::Elision(_) => {
                        elems.push(ClsxInput::Prim(SveltePrim::Undefined));
                    }
                    ArrayExpressionElement::SpreadElement(_) => return None,
                    _ => {
                        let e = el.as_expression()?;
                        elems.push(eval_clsx_input(e, bindings, env)?);
                    }
                }
            }
            Some(ClsxInput::Array(elems))
        }
        Expression::ObjectExpression(obj) => {
            let mut entries = Vec::with_capacity(obj.properties.len());
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
                    PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                    PropertyKey::NumericLiteral(n) => {
                        crate::ir::format_js_number(n.value).ok()?
                    }
                    _ => {
                        let key_expr = p.key.as_expression()?;
                        match eval_static_prim(key_expr, bindings, env)? {
                            SveltePrim::Str(s) => s,
                            prim => prim.to_js_string().ok()?,
                        }
                    }
                };
                if key == "__proto__" {
                    return None;
                }
                let val = eval_static_prim(&p.value, bindings, env)?;
                // Audit #17 P0.9 (`sve`): JS object literals use last-definition-wins for duplicate keys!
                if let Some(slot) = entries.iter_mut().find(|(k, _)| k == &key) {
                    slot.1 = val;
                } else {
                    entries.push((key, val));
                }
            }
            Some(ClsxInput::Object(entries))
        }
        _ => None,
    }
}

/// Evaluate a Svelte helper call (`escape`, `attr`, `attr_class`, `clsx`, `stringify`, `get(const_derived)`).
fn eval_svelte_call_prim(
    call: &CallExpression<'_>,
    sym: SvelteSymbol,
    bindings: &DetectedSvelteBindings,
    env: &ConstEnv,
) -> Option<SveltePrim> {
    // Reject spread arguments in helper calls.
    if call
        .arguments
        .iter()
        .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return None;
    }

    match sym {
        SvelteSymbol::Escape => {
            if call.arguments.len() > 2 {
                return None;
            }
            let val = match call.arguments.first() {
                Some(a) => eval_static_prim(a.as_expression()?, bindings, env)?,
                None => SveltePrim::Undefined,
            };
            let is_attr = match call.arguments.get(1) {
                Some(a) => eval_static_prim(a.as_expression()?, bindings, env)?.is_truthy(),
                None => false,
            };
            eval_escape(&val, is_attr).ok().map(SveltePrim::Str)
        }
        SvelteSymbol::Stringify => {
            if call.arguments.len() > 1 {
                return None;
            }
            let val = match call.arguments.first() {
                Some(a) => eval_static_prim(a.as_expression()?, bindings, env)?,
                None => SveltePrim::Undefined,
            };
            eval_stringify(&val).ok().map(SveltePrim::Str)
        }
        SvelteSymbol::Attr => {
            if call.arguments.len() < 2 || call.arguments.len() > 3 {
                return None;
            }
            let name = match eval_static_prim(call.arguments[0].as_expression()?, bindings, env)? {
                SveltePrim::Str(s) => s,
                _ => return None,
            };
            let val = eval_static_prim(call.arguments[1].as_expression()?, bindings, env)?;
            let is_bool = match call.arguments.get(2) {
                Some(a) => eval_static_prim(a.as_expression()?, bindings, env)?.is_truthy(),
                None => false,
            };
            eval_attr(&name, &val, is_bool).ok().map(SveltePrim::Str)
        }
        SvelteSymbol::AttrClass => {
            if call.arguments.is_empty() || call.arguments.len() > 3 {
                return None;
            }
            let val = eval_clsx_input(call.arguments[0].as_expression()?, bindings, env)?;
            let hash = match call.arguments.get(1) {
                Some(a) => {
                    let p = eval_static_prim(a.as_expression()?, bindings, env)?;
                    if p.is_nullish() {
                        None
                    } else if let SveltePrim::Str(s) = p {
                        Some(s)
                    } else {
                        return None;
                    }
                }
                None => None,
            };
            let dirs = match call.arguments.get(2) {
                Some(a) => match eval_clsx_input(a.as_expression()?, bindings, env)? {
                    ClsxInput::Object(entries) => Some(entries),
                    ClsxInput::Prim(p) if p.is_nullish() => None,
                    _ => return None,
                },
                None => None,
            };
            eval_attr_class(&val, hash.as_deref(), dirs.as_deref())
                .ok()
                .map(SveltePrim::Str)
        }
        SvelteSymbol::Clsx => {
            let mut inputs = Vec::with_capacity(call.arguments.len());
            for arg in &call.arguments {
                inputs.push(eval_clsx_input(arg.as_expression()?, bindings, env)?);
            }
            eval_clsx(&inputs).ok().map(SveltePrim::Str)
        }
        SvelteSymbol::Get => {
            if call.arguments.len() != 1 {
                return None;
            }
            let Expression::Identifier(id) =
                unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            env.lookup_derived(id.name.as_str()).cloned()
        }
        _ => None,
    }
}

/// Strictly pure compile-time primitive evaluator.
/// NEVER evaluates member accesses (such as `$$props.x`), arbitrary calls, or non-const identifiers.
fn eval_static_prim(
    expr: &Expression<'_>,
    bindings: &DetectedSvelteBindings,
    env: &ConstEnv,
) -> Option<SveltePrim> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(|v| SveltePrim::Str(v.to_string())),
        Expression::NumericLiteral(n) => Some(SveltePrim::Number(n.value)),
        Expression::BooleanLiteral(b) => Some(SveltePrim::Bool(b.value)),
        Expression::NullLiteral(_) => Some(SveltePrim::Null),
        Expression::Identifier(id) => match id.name.as_str() {
            "undefined" => Some(SveltePrim::Undefined),
            "NaN" => Some(SveltePrim::Number(f64::NAN)),
            "Infinity" => Some(SveltePrim::Number(f64::INFINITY)),
            name => env.lookup_const(name).cloned(),
        },
        Expression::TemplateLiteral(tpl) => {
            let mut out = String::new();
            for (idx, quasi) in tpl.quasis.iter().enumerate() {
                let cooked = quasi.value.cooked.as_ref()?.as_str()?;
                out.push_str(cooked);
                if let Some(sub) = tpl.expressions.get(idx) {
                    let p = eval_static_prim(sub, bindings, env)?;
                    out.push_str(&p.to_js_string().ok()?);
                }
            }
            Some(SveltePrim::Str(out))
        }
        Expression::UnaryExpression(u) => {
            if u.operator == UnaryOperator::Void {
                // Only fold `void <pure>` so we never drop side effects!
                if is_pure_constant_literal(&u.argument)
                    || eval_static_prim(&u.argument, bindings, env).is_some()
                {
                    return Some(SveltePrim::Undefined);
                }
                return None;
            }
            let arg = eval_static_prim(&u.argument, bindings, env)?;
            match u.operator {
                UnaryOperator::LogicalNot => Some(SveltePrim::Bool(!arg.is_truthy())),
                UnaryOperator::UnaryNegation => Some(SveltePrim::Number(-arg.to_js_number()?)),
                UnaryOperator::UnaryPlus => Some(SveltePrim::Number(arg.to_js_number()?)),
                UnaryOperator::BitwiseNot => {
                    let n = arg.to_js_number()?;
                    let i = if n.is_finite() { (n as i64) as i32 } else { 0 };
                    Some(SveltePrim::Number((!i) as f64))
                }
                UnaryOperator::Typeof => Some(SveltePrim::Str(arg.js_typeof().to_string())),
                _ => None,
            }
        }
        Expression::BinaryExpression(bin) => {
            let lhs = eval_static_prim(&bin.left, bindings, env)?;
            let rhs = eval_static_prim(&bin.right, bindings, env)?;
            match bin.operator {
                BinaryOperator::Addition => {
                    if matches!(lhs, SveltePrim::Str(_)) || matches!(rhs, SveltePrim::Str(_)) {
                        let ls = lhs.to_js_string().ok()?;
                        let rs = rhs.to_js_string().ok()?;
                        Some(SveltePrim::Str(format!("{ls}{rs}")))
                    } else {
                        Some(SveltePrim::Number(lhs.to_js_number()? + rhs.to_js_number()?))
                    }
                }
                BinaryOperator::Subtraction => {
                    Some(SveltePrim::Number(lhs.to_js_number()? - rhs.to_js_number()?))
                }
                BinaryOperator::Multiplication => {
                    Some(SveltePrim::Number(lhs.to_js_number()? * rhs.to_js_number()?))
                }
                BinaryOperator::Division => {
                    Some(SveltePrim::Number(lhs.to_js_number()? / rhs.to_js_number()?))
                }
                BinaryOperator::Remainder => {
                    Some(SveltePrim::Number(lhs.to_js_number()? % rhs.to_js_number()?))
                }
                BinaryOperator::Exponential => Some(SveltePrim::Number(
                    lhs.to_js_number()?.powf(rhs.to_js_number()?),
                )),
                BinaryOperator::StrictEquality => Some(SveltePrim::Bool(strict_eq(&lhs, &rhs))),
                BinaryOperator::StrictInequality => {
                    Some(SveltePrim::Bool(!strict_eq(&lhs, &rhs)))
                }
                BinaryOperator::LessThan => eval_relational(
                    &lhs,
                    &rhs,
                    |a, b| a.encode_utf16().cmp(b.encode_utf16()).is_lt(),
                    |a, b| a < b,
                ),
                BinaryOperator::LessEqualThan => eval_relational(
                    &lhs,
                    &rhs,
                    |a, b| a.encode_utf16().cmp(b.encode_utf16()).is_le(),
                    |a, b| a <= b,
                ),
                BinaryOperator::GreaterThan => eval_relational(
                    &lhs,
                    &rhs,
                    |a, b| a.encode_utf16().cmp(b.encode_utf16()).is_gt(),
                    |a, b| a > b,
                ),
                BinaryOperator::GreaterEqualThan => eval_relational(
                    &lhs,
                    &rhs,
                    |a, b| a.encode_utf16().cmp(b.encode_utf16()).is_ge(),
                    |a, b| a >= b,
                ),
                _ => None,
            }
        }
        Expression::LogicalExpression(log) => {
            let lhs = eval_static_prim(&log.left, bindings, env)?;
            match log.operator {
                LogicalOperator::And => {
                    if !lhs.is_truthy() {
                        Some(lhs)
                    } else {
                        eval_static_prim(&log.right, bindings, env)
                    }
                }
                LogicalOperator::Or => {
                    if lhs.is_truthy() {
                        Some(lhs)
                    } else {
                        eval_static_prim(&log.right, bindings, env)
                    }
                }
                LogicalOperator::Coalesce => {
                    if !lhs.is_nullish() {
                        Some(lhs)
                    } else {
                        eval_static_prim(&log.right, bindings, env)
                    }
                }
            }
        }
        Expression::ConditionalExpression(cond) => {
            let test = eval_static_prim(&cond.test, bindings, env)?;
            if test.is_truthy() {
                eval_static_prim(&cond.consequent, bindings, env)
            } else {
                eval_static_prim(&cond.alternate, bindings, env)
            }
        }
        Expression::CallExpression(call) => {
            let sym = resolve_svelte_callee(&call.callee, bindings)?;
            eval_svelte_call_prim(call, sym, bindings, env)
        }
        _ => None,
    }
}

fn strict_eq(a: &SveltePrim, b: &SveltePrim) -> bool {
    match (a, b) {
        (SveltePrim::Undefined, SveltePrim::Undefined)
        | (SveltePrim::Null, SveltePrim::Null) => true,
        (SveltePrim::Bool(x), SveltePrim::Bool(y)) => x == y,
        (SveltePrim::Number(x), SveltePrim::Number(y)) => x == y,
        (SveltePrim::Str(x), SveltePrim::Str(y)) => x == y,
        _ => false,
    }
}

fn eval_relational<FStr, FNum>(
    a: &SveltePrim,
    b: &SveltePrim,
    cmp_str: FStr,
    cmp_num: FNum,
) -> Option<SveltePrim>
where
    FStr: FnOnce(&str, &str) -> bool,
    FNum: FnOnce(f64, f64) -> bool,
{
    if let (SveltePrim::Str(sa), SveltePrim::Str(sb)) = (a, b) {
        return Some(SveltePrim::Bool(cmp_str(sa, sb)));
    }
    let na = a.to_js_number()?;
    let nb = b.to_js_number()?;
    if na.is_nan() || nb.is_nan() {
        return Some(SveltePrim::Bool(false));
    }
    Some(SveltePrim::Bool(cmp_num(na, nb)))
}

/// Check if an expression contains at least one call to a Svelte helper or `$.get(const_derived)`.
struct HasSvelteHelperCall<'b> {
    bindings: &'b DetectedSvelteBindings,
    found: bool,
}

impl<'a> Visit<'a> for HasSvelteHelperCall<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.found {
            return;
        }
        if let Some(sym) = resolve_svelte_callee(&call.callee, self.bindings)
            && matches!(
                sym,
                SvelteSymbol::Escape
                    | SvelteSymbol::Attr
                    | SvelteSymbol::AttrClass
                    | SvelteSymbol::Clsx
                    | SvelteSymbol::Stringify
                    | SvelteSymbol::Get
            )
        {
            self.found = true;
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

fn expr_contains_svelte_helper(expr: &Expression<'_>, bindings: &DetectedSvelteBindings) -> bool {
    let mut v = HasSvelteHelperCall {
        bindings,
        found: false,
    };
    v.visit_expression(expr);
    v.found
}

/// Extract a zero-param synchronous return expression from `() => expr` or `function() { return expr; }`.
fn extract_zero_param_return_expr<'a>(expr: &'a Expression<'a>) -> Option<&'a Expression<'a>> {
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(arrow) => {
            if arrow.r#async || !arrow.params.items.is_empty() || arrow.params.rest.is_some() {
                return None;
            }
            match &arrow.body {
                ArrowFunctionBody::FunctionBody(fb) => {
                    if fb.statements.len() == 1
                        && let Statement::ReturnStatement(ret) = &fb.statements[0]
                    {
                        return ret.argument.as_ref();
                    }
                    None
                }
                _ => arrow.body.as_expression(),
            }
        }
        Expression::FunctionExpression(func) => {
            if func.r#async
                || func.generator
                || !func.params.items.is_empty()
                || func.params.rest.is_some()
            {
                return None;
            }
            let body = func.body.as_ref()?;
            if body.statements.len() == 1
                && let Statement::ReturnStatement(ret) = &body.statements[0]
            {
                return ret.argument.as_ref();
            }
            None
        }
        _ => None,
    }
}

// Derived escape and mutation analyzer

/// Audits every reference to a `$.derived` binding inside its enclosing statement list.
/// Succeeds ONLY when the binding is NEVER mutated and EVERY reference is solely `$.get(target)`.
struct DerivedUseAudit<'a, 'b> {
    target: &'a str,
    decl_id_span: Span,
    bindings: &'b DetectedSvelteBindings,
    scope: ScopeStack<'a>,
    read_spans: Vec<ByteSpan>,
    escaped_or_mutated: bool,
}

impl<'a> DerivedUseAudit<'a, '_> {
    fn is_live_target(&self, id: &IdentifierReference<'a>) -> bool {
        id.name.as_str() == self.target && !self.scope.is_shadowed(self.target)
    }
}

impl<'a> Visit<'a> for DerivedUseAudit<'a, '_> {
    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        if self.escaped_or_mutated {
            return;
        }
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
        if self.escaped_or_mutated {
            return;
        }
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
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if self.escaped_or_mutated {
            return;
        }
        let mark = self.scope.mark();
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
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &CatchClause<'a>) {
        if self.escaped_or_mutated {
            return;
        }
        let mark = self.scope.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &ForStatement<'a>) {
        if self.escaped_or_mutated {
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

    fn visit_for_in_statement(&mut self, stmt: &ForInStatement<'a>) {
        if self.escaped_or_mutated {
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

    fn visit_for_of_statement(&mut self, stmt: &ForOfStatement<'a>) {
        if self.escaped_or_mutated {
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

    fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
        if self.escaped_or_mutated {
            return;
        }
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &expr.left
            && id.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
        {
            self.escaped_or_mutated = true;
            return;
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &UpdateExpression<'a>) {
        if self.escaped_or_mutated {
            return;
        }
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument
            && id.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
        {
            self.escaped_or_mutated = true;
            return;
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_simple_assignment_target(&mut self, target: &SimpleAssignmentTarget<'a>) {
        if self.escaped_or_mutated {
            return;
        }
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = target
            && id.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
        {
            self.escaped_or_mutated = true;
            return;
        }
        walk::walk_simple_assignment_target(self, target);
    }

    fn visit_assignment_target_property_identifier(
        &mut self,
        it: &oxc_ast::ast::AssignmentTargetPropertyIdentifier<'a>,
    ) {
        if self.escaped_or_mutated {
            return;
        }
        if it.binding.name.as_str() == self.target && !self.scope.is_shadowed(self.target) {
            self.escaped_or_mutated = true;
            return;
        }
        walk::walk_assignment_target_property_identifier(self, it);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.escaped_or_mutated {
            return;
        }
        // Only permitted use of `target` is as the sole argument of `$.get(target)`.
        if resolve_svelte_callee(&call.callee, self.bindings) == Some(SvelteSymbol::Get)
            && call.arguments.len() == 1
            && let Some(Expression::Identifier(arg_id)) =
                call.arguments[0].as_expression().map(unwrap_parens)
            && self.is_live_target(arg_id)
        {
            self.read_spans.push(span_to_byte_span(call.span));
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if self.escaped_or_mutated {
            return;
        }
        if id.span == self.decl_id_span {
            return;
        }
        if self.is_live_target(id) {
            // Any reference outside `$.get(target)` means `target` escapes or is mutated!
            self.escaped_or_mutated = true;
        }
    }
}

/// Collect top-level exported identifier names so exported derived bindings are never folded.
fn collect_exported_names(program: &Program<'_>) -> FxHashSet<String> {
    let mut exported = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &d.id {
                            exported.insert(id.name.as_str().to_string());
                        }
                    }
                }
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        exported.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            },
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    if let Some(name) = export_name_str(&spec.local) {
                        exported.insert(name.to_string());
                    }
                }
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if let Some(expr) = exp.declaration.as_expression()
                    && let Expression::Identifier(id) = unwrap_parens(expr)
                {
                    exported.insert(id.name.as_str().to_string());
                }
            }
            _ => {}
        }
    }
    exported
}

// Client template root deduplication

struct RawTemplateOccurrence {
    key: TemplateKey,
    call_span: ByteSpan,
    stmt_span: ByteSpan,
    decl_span: Option<ByteSpan>,
    same_stmt_callee_decl: bool,
    init_expr: String,
}

fn try_extract_template_call(
    call: &CallExpression<'_>,
    source: &str,
    bindings: &DetectedSvelteBindings,
) -> Option<(TemplateKey, String)> {
    let sym = resolve_svelte_callee(&call.callee, bindings)?;
    let kind = sym.as_template_kind()?;
    if call.arguments.is_empty() || call.arguments.len() > 2 {
        return None;
    }
    let html = get_static_string(call.arguments[0].as_expression()?)?;
    let flags = match call.arguments.get(1) {
        Some(arg) => {
            let e = arg.as_expression()?;
            let idx = get_static_uint_index(e)?;
            u32::try_from(idx).ok()?
        }
        None => 0,
    };
    Some((
        TemplateKey { kind, html, flags },
        span_slice(source, call.span).to_string(),
    ))
}

struct TopLevelTemplateFinder<'b> {
    source: &'b str,
    bindings: &'b DetectedSvelteBindings,
    stmt_span: ByteSpan,
    decl_span: Option<ByteSpan>,
    stmt_declared_names: FxHashSet<String>,
    occurrences: Vec<RawTemplateOccurrence>,
}

impl<'a> Visit<'a> for TopLevelTemplateFinder<'_> {
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {
        // Only scan top-level initialization expressions here.
    }

    fn visit_arrow_function_expression(
        &mut self,
        _: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        // Do not descend into function bodies during top-level scan.
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some((key, init_expr)) = try_extract_template_call(call, self.source, self.bindings)
        {
            let same_stmt_callee_decl = callee_root_ident(&call.callee)
                .is_some_and(|root| self.stmt_declared_names.contains(root));
            self.occurrences.push(RawTemplateOccurrence {
                key,
                call_span: span_to_byte_span(call.span),
                stmt_span: self.stmt_span,
                decl_span: self.decl_span,
                same_stmt_callee_decl,
                init_expr,
            });
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

fn analyze_template_dedups(
    ctx: &AdapterContext<'_>,
    bindings: &DetectedSvelteBindings,
    safe_prefix: &str,
) -> Vec<TemplateDedupGroup> {
    let mut raw: Vec<RawTemplateOccurrence> = Vec::new();

    for stmt in &ctx.program.body {
        let sp = stmt.span();
        if bindings.is_lib_stmt(sp) {
            continue;
        }
        if let Statement::VariableDeclaration(vd) = stmt {
            let mut stmt_names: FxHashSet<String> = FxHashSet::default();
            for d in &vd.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id {
                    stmt_names.insert(id.name.as_str().to_string());
                }
            }
            for d in &vd.declarations {
                let Some(init) = &d.init else {
                    continue;
                };
                let mut finder = TopLevelTemplateFinder {
                    source: ctx.source,
                    bindings,
                    stmt_span: span_to_byte_span(sp),
                    decl_span: Some(span_to_byte_span(d.span)),
                    stmt_declared_names: stmt_names.clone(),
                    occurrences: Vec::new(),
                };
                finder.visit_expression(init);
                raw.extend(finder.occurrences);
            }
        } else {
            let mut finder = TopLevelTemplateFinder {
                source: ctx.source,
                bindings,
                stmt_span: span_to_byte_span(sp),
                decl_span: None,
                stmt_declared_names: FxHashSet::default(),
                occurrences: Vec::new(),
            };
            finder.visit_statement(stmt);
            raw.extend(finder.occurrences);
        }
    }

    // Group in deterministic source order.
    let mut order: Vec<TemplateKey> = Vec::new();
    let mut grouped: FxHashMap<TemplateKey, Vec<RawTemplateOccurrence>> = FxHashMap::default();
    for occ in raw {
        if !grouped.contains_key(&occ.key) {
            order.push(occ.key.clone());
        }
        grouped.entry(occ.key.clone()).or_default().push(occ);
    }

    let mut groups = Vec::new();
    let mut next_idx = 0usize;
    for key in order {
        let Some(occs) = grouped.remove(&key) else {
            continue;
        };
        if occs.len() < 2 {
            continue;
        }
        let first = &occs[0];
        let (insert_at, inline_var_decl) = if first.same_stmt_callee_decl {
            match first.decl_span {
                Some(dsp) => (dsp.start, true),
                None => continue,
            }
        } else {
            (first.stmt_span.start, false)
        };
        let shared_var = format!("{safe_prefix}_tpl_{next_idx}");
        next_idx += 1;
        groups.push(TemplateDedupGroup {
            key,
            shared_var,
            insert_at,
            inline_var_decl,
            init_expr: first.init_expr.clone(),
            call_spans: occs.into_iter().map(|o| o.call_span).collect(),
        });
    }

    groups
}

// Scoped analyzer for deriveds, template effects, SSR fusion, and helper folding

/// Payload write target extracted from `payload.out` / `payload.head` / `payload.head.out`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PayloadTarget {
    expr_src: String,
    root_param: String,
}

fn match_payload_target(
    expr: &Expression<'_>,
    payload_params: &FxHashSet<String>,
) -> Option<PayloadTarget> {
    let Expression::StaticMemberExpression(outer) = unwrap_parens(expr) else {
        return None;
    };
    let prop = outer.property.name.as_str();
    match prop {
        "out" => match unwrap_parens(&outer.object) {
            Expression::Identifier(id) if payload_params.contains(id.name.as_str()) => {
                Some(PayloadTarget {
                    expr_src: format!("{}.out", id.name.as_str()),
                    root_param: id.name.as_str().to_string(),
                })
            }
            Expression::StaticMemberExpression(inner)
                if inner.property.name.as_str() == "head" =>
            {
                if let Expression::Identifier(id) = unwrap_parens(&inner.object)
                    && payload_params.contains(id.name.as_str())
                {
                    return Some(PayloadTarget {
                        expr_src: format!("{}.head.out", id.name.as_str()),
                        root_param: id.name.as_str().to_string(),
                    });
                }
                None
            }
            _ => None,
        },
        "head" => match unwrap_parens(&outer.object) {
            Expression::Identifier(id) if payload_params.contains(id.name.as_str()) => {
                Some(PayloadTarget {
                    expr_src: format!("{}.head", id.name.as_str()),
                    root_param: id.name.as_str().to_string(),
                })
            }
            _ => None,
        },
        _ => None,
    }
}

fn match_payload_target_from_assign(
    target: &AssignmentTarget<'_>,
    payload_params: &FxHashSet<String>,
) -> Option<PayloadTarget> {
    let AssignmentTarget::StaticMemberExpression(outer) = target else {
        return None;
    };
    let prop = outer.property.name.as_str();
    match prop {
        "out" => match unwrap_parens(&outer.object) {
            Expression::Identifier(id) if payload_params.contains(id.name.as_str()) => {
                Some(PayloadTarget {
                    expr_src: format!("{}.out", id.name.as_str()),
                    root_param: id.name.as_str().to_string(),
                })
            }
            Expression::StaticMemberExpression(inner)
                if inner.property.name.as_str() == "head" =>
            {
                if let Expression::Identifier(id) = unwrap_parens(&inner.object)
                    && payload_params.contains(id.name.as_str())
                {
                    return Some(PayloadTarget {
                        expr_src: format!("{}.head.out", id.name.as_str()),
                        root_param: id.name.as_str().to_string(),
                    });
                }
                None
            }
            _ => None,
        },
        "head" => match unwrap_parens(&outer.object) {
            Expression::Identifier(id) if payload_params.contains(id.name.as_str()) => {
                Some(PayloadTarget {
                    expr_src: format!("{}.head", id.name.as_str()),
                    root_param: id.name.as_str().to_string(),
                })
            }
            _ => None,
        },
        _ => None,
    }
}

/// Detect payload parameter names for a function body (handles both `$$payload`/`$$renderer`
/// and minified parameters like `t` in server-mode Svelte bundles).
fn detect_fn_payload_params(
    params: &oxc_ast::ast::FormalParameters<'_>,
    body_stmts: Option<&[Statement<'_>]>,
    has_server_mode: bool,
    source: &str,
) -> FxHashSet<String> {
    let mut found = FxHashSet::default();
    let mut param_names: Vec<String> = Vec::new();
    for p in &params.items {
        if let BindingPattern::BindingIdentifier(id) = &p.pattern {
            let name = id.name.as_str();
            if matches!(name, "$$payload" | "$$renderer") {
                found.insert(name.to_string());
            } else if has_server_mode {
                param_names.push(name.to_string());
            }
        }
    }
    if has_server_mode && !param_names.is_empty() && let Some(stmts) = body_stmts {
        for p in &param_names {
            let out_plus = format!("{p}.out+=");
            let out_plus_sp = format!("{p}.out +=");
            let out_push = format!("{p}.out.push(");
            let head_plus = format!("{p}.head+=");
            let head_plus_sp = format!("{p}.head +=");
            let head_out = format!("{p}.head.out");
            for stmt in stmts {
                let txt = span_slice(source, stmt.span());
                if txt.contains(&out_plus)
                    || txt.contains(&out_plus_sp)
                    || txt.contains(&out_push)
                    || txt.contains(&head_plus)
                    || txt.contains(&head_plus_sp)
                    || txt.contains(&head_out)
                {
                    found.insert(p.clone());
                    break;
                }
            }
        }
    }
    found
}

/// Simplify a template literal by folding static interpolations into adjacent quasis.
/// Returns `Some((replacement, is_raw_js, kind, eliminated_sub_spans))` ONLY if at least one
/// interpolation folded.
fn try_simplify_template_literal(
    tpl: &TemplateLiteral<'_>,
    source: &str,
    bindings: &DetectedSvelteBindings,
    env: &ConstEnv,
) -> Option<(String, bool, FoldedExprKind, Vec<ByteSpan>)> {
    if tpl.expressions.is_empty() {
        return None;
    }

    // Only touch templates that actually contain at least one Svelte helper or folded derived call.
    if !tpl
        .expressions
        .iter()
        .any(|e| expr_contains_svelte_helper(e, bindings))
    {
        return None;
    }

    let mut quasis: Vec<String> = Vec::with_capacity(tpl.quasis.len());
    let mut dyn_exprs: Vec<String> = Vec::new();
    let mut eliminated_sub_spans: Vec<ByteSpan> = Vec::new();
    let mut folded_any = false;

    let first_q = tpl.quasis[0].value.cooked.as_ref()?.as_str()?;
    quasis.push(first_q.to_string());

    for (idx, expr) in tpl.expressions.iter().enumerate() {
        let next_q = tpl.quasis[idx + 1].value.cooked.as_ref()?.as_str()?;
        if let Some(prim) = eval_static_prim(expr, bindings, env)
            && let Ok(s) = prim.to_js_string()
        {
            folded_any = true;
            eliminated_sub_spans.push(span_to_byte_span(expr.span()));
            if let Some(last) = quasis.last_mut() {
                last.push_str(&s);
                last.push_str(next_q);
            }
        } else {
            dyn_exprs.push(span_slice(source, expr.span()).to_string());
            quasis.push(next_q.to_string());
        }
    }

    if !folded_any {
        return None;
    }

    if dyn_exprs.is_empty() {
        // 100% folded to a single plain string!
        Some((
            quasis.pop().unwrap_or_default(),
            false,
            FoldedExprKind::TemplateLiteral,
            eliminated_sub_spans,
        ))
    } else {
        // Partially folded: emit compact template literal with merged quasis.
        let mut raw = String::from("`");
        for (idx, q) in quasis.iter().enumerate() {
            raw.push_str(&escape_template_quasi(q));
            if let Some(d) = dyn_exprs.get(idx) {
                raw.push_str("${");
                raw.push_str(d);
                raw.push('}');
            }
        }
        raw.push('`');
        Some((
            raw,
            true,
            FoldedExprKind::TemplateLiteral,
            eliminated_sub_spans,
        ))
    }
}

/// Evaluate a single `$.template_effect` body call (`set_text`, `set_attribute`, `set_class`).
fn lower_template_effect_call(
    expr: &Expression<'_>,
    bindings: &DetectedSvelteBindings,
    env: &ConstEnv,
) -> Result<DomWriteIr, SvelteFallbackError> {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return Err(SvelteFallbackError::NonConstantTemplateEffect {
            detail: "body contains non-call statement".to_string(),
        });
    };
    let Some(sym) = resolve_svelte_callee(&call.callee, bindings) else {
        return Err(SvelteFallbackError::NonConstantTemplateEffect {
            detail: "body calls non-Svelte DOM helper".to_string(),
        });
    };
    if call
        .arguments
        .iter()
        .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return Err(SvelteFallbackError::NonConstantTemplateEffect {
            detail: "spread argument in DOM write".to_string(),
        });
    }

    match sym {
        SvelteSymbol::SetText => {
            if call.arguments.len() != 2 {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "unexpected set_text arity".to_string(),
                });
            }
            let Some(Expression::Identifier(target)) =
                call.arguments[0].as_expression().map(unwrap_parens)
            else {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "set_text target is not a simple local identifier".to_string(),
                });
            };
            let Some(val) = call.arguments[1]
                .as_expression()
                .and_then(|e| eval_static_prim(e, bindings, env))
            else {
                return Err(SvelteFallbackError::ReactiveOrDynamic {
                    site: "template_effect/set_text",
                    detail: "depends on signal, prop getter, or dynamic expression".to_string(),
                });
            };
            let str_val = val.to_svelte_string()?;
            Ok(DomWriteIr::SetText {
                target_ident: target.name.as_str().to_string(),
                value: str_val,
            })
        }
        SvelteSymbol::SetAttribute => {
            if call.arguments.len() < 3 || call.arguments.len() > 4 {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "unexpected set_attribute arity".to_string(),
                });
            }
            let Some(Expression::Identifier(target)) =
                call.arguments[0].as_expression().map(unwrap_parens)
            else {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "set_attribute target is not a simple local identifier".to_string(),
                });
            };
            let Some(SveltePrim::Str(attr_name)) = call.arguments[1]
                .as_expression()
                .and_then(|e| eval_static_prim(e, bindings, env))
            else {
                return Err(SvelteFallbackError::ReactiveOrDynamic {
                    site: "template_effect/set_attribute",
                    detail: "attribute name is dynamic".to_string(),
                });
            };
            let Some(val) = call.arguments[2]
                .as_expression()
                .and_then(|e| eval_static_prim(e, bindings, env))
            else {
                return Err(SvelteFallbackError::ReactiveOrDynamic {
                    site: "template_effect/set_attribute",
                    detail: "depends on signal, prop getter, or dynamic expression".to_string(),
                });
            };

            if val.is_nullish() {
                if attr_name == "style" {
                    return Err(SvelteFallbackError::UnsupportedAttributeSetter { attr_name });
                }
                return Ok(DomWriteIr::SetAttribute {
                    target_ident: target.name.as_str().to_string(),
                    attr_name,
                    value: None,
                });
            }

            match &val {
                SveltePrim::Str(s) => {
                    if attr_name == "style" {
                        return Err(SvelteFallbackError::UnsupportedAttributeSetter { attr_name });
                    }
                    Ok(DomWriteIr::SetAttribute {
                        target_ident: target.name.as_str().to_string(),
                        attr_name,
                        value: Some(s.clone()),
                    })
                }
                SveltePrim::Number(_) | SveltePrim::Bool(_)
                    if attr_name.starts_with("data-") || attr_name.starts_with("aria-") =>
                {
                    let s = val.to_svelte_string()?;
                    Ok(DomWriteIr::SetAttribute {
                        target_ident: target.name.as_str().to_string(),
                        attr_name,
                        value: Some(s),
                    })
                }
                _ => Err(SvelteFallbackError::UnsupportedAttributeSetter { attr_name }),
            }
        }
        SvelteSymbol::SetClass => {
            if call.arguments.len() < 3 || call.arguments.len() > 4 {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "set_class with dynamic class directives falls back".to_string(),
                });
            }
            let Some(Expression::Identifier(target)) =
                call.arguments[0].as_expression().map(unwrap_parens)
            else {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "set_class target is not a simple local identifier".to_string(),
                });
            };
            let Some(is_html_prim) = call.arguments[1]
                .as_expression()
                .and_then(|e| eval_static_prim(e, bindings, env))
            else {
                return Err(SvelteFallbackError::ReactiveOrDynamic {
                    site: "template_effect/set_class",
                    detail: "is_html flag is dynamic".to_string(),
                });
            };
            let Some(cls_input) = call.arguments[2]
                .as_expression()
                .and_then(|e| eval_clsx_input(e, bindings, env))
            else {
                return Err(SvelteFallbackError::ReactiveOrDynamic {
                    site: "template_effect/set_class",
                    detail: "class value depends on signal, prop getter, or dynamic expression"
                        .to_string(),
                });
            };
            let hash = match call.arguments.get(3) {
                Some(a) => {
                    let Some(p) = a
                        .as_expression()
                        .and_then(|e| eval_static_prim(e, bindings, env))
                    else {
                        return Err(SvelteFallbackError::ReactiveOrDynamic {
                            site: "template_effect/set_class",
                            detail: "class hash is dynamic".to_string(),
                        });
                    };
                    if p.is_nullish() {
                        None
                    } else if let SveltePrim::Str(s) = p {
                        Some(s)
                    } else {
                        return Err(SvelteFallbackError::NonConstantTemplateEffect {
                            detail: "non-string class hash".to_string(),
                        });
                    }
                }
                None => None,
            };
            let mut cls = eval_clsx(std::slice::from_ref(&cls_input))?;
            if let Some(h) = hash
                && !h.is_empty()
            {
                if !cls.is_empty() {
                    cls.push(' ');
                }
                cls.push_str(&h);
            }
            Ok(DomWriteIr::SetClass {
                target_ident: target.name.as_str().to_string(),
                is_html: is_html_prim.is_truthy(),
                value: if cls.is_empty() { None } else { Some(cls) },
            })
        }
        _ => Err(SvelteFallbackError::NonConstantTemplateEffect {
            detail: "unsupported Svelte call inside template_effect".to_string(),
        }),
    }
}

/// Attempt to lower a `$.template_effect(fn)` call into zero-signal direct DOM writes.
fn try_lower_template_effect(
    call: &CallExpression<'_>,
    bindings: &DetectedSvelteBindings,
    env: &ConstEnv,
) -> Result<LoweredTemplateEffect, SvelteFallbackError> {
    if call.arguments.len() != 1 {
        return Err(SvelteFallbackError::NonConstantTemplateEffect {
            detail: "template_effect has reactive dependency array argument".to_string(),
        });
    }
    let Some(cb) = call.arguments[0].as_expression().map(unwrap_parens) else {
        return Err(SvelteFallbackError::NonConstantTemplateEffect {
            detail: "spread argument to template_effect".to_string(),
        });
    };

    let mut exprs: Vec<&Expression<'_>> = Vec::new();
    match cb {
        Expression::ArrowFunctionExpression(arrow) => {
            if arrow.r#async || !arrow.params.items.is_empty() || arrow.params.rest.is_some() {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "callback is async or takes reactive parameters".to_string(),
                });
            }
            match &arrow.body {
                ArrowFunctionBody::FunctionBody(fb) => {
                    for stmt in &fb.statements {
                        let Statement::ExpressionStatement(es) = stmt else {
                            return Err(SvelteFallbackError::NonConstantTemplateEffect {
                                detail: "callback body contains control flow or declarations"
                                    .to_string(),
                            });
                        };
                        collect_sequence_exprs(&es.expression, &mut exprs);
                    }
                }
                _ => {
                    if let Some(e) = arrow.body.as_expression() {
                        collect_sequence_exprs(e, &mut exprs);
                    }
                }
            }
        }
        Expression::FunctionExpression(func) => {
            if func.r#async
                || func.generator
                || !func.params.items.is_empty()
                || func.params.rest.is_some()
            {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "callback is async, generator, or takes parameters".to_string(),
                });
            }
            let Some(fb) = &func.body else {
                return Err(SvelteFallbackError::NonConstantTemplateEffect {
                    detail: "empty callback".to_string(),
                });
            };
            for stmt in &fb.statements {
                let Statement::ExpressionStatement(es) = stmt else {
                    return Err(SvelteFallbackError::NonConstantTemplateEffect {
                        detail: "callback body contains control flow or declarations".to_string(),
                    });
                };
                collect_sequence_exprs(&es.expression, &mut exprs);
            }
        }
        _ => {
            return Err(SvelteFallbackError::NonConstantTemplateEffect {
                detail: "callback is not an inline function expression".to_string(),
            });
        }
    }

    if exprs.is_empty() {
        return Err(SvelteFallbackError::NonConstantTemplateEffect {
            detail: "callback body is empty".to_string(),
        });
    }

    let mut writes = Vec::with_capacity(exprs.len());
    for e in exprs {
        writes.push(lower_template_effect_call(e, bindings, env)?);
    }

    Ok(LoweredTemplateEffect {
        call_span: span_to_byte_span(call.span),
        writes,
    })
}

fn collect_sequence_exprs<'a>(expr: &'a Expression<'a>, out: &mut Vec<&'a Expression<'a>>) {
    match unwrap_parens(expr) {
        Expression::SequenceExpression(seq) => {
            for e in &seq.expressions {
                collect_sequence_exprs(e, out);
            }
        }
        other => out.push(other),
    }
}

/// Extract a static `target += <static_str>` write if `expr` is one.
fn try_extract_static_payload_plus_assign(
    expr: &Expression<'_>,
    payload_params: &FxHashSet<String>,
    bindings: &DetectedSvelteBindings,
    env: &ConstEnv,
) -> Option<(PayloadTarget, String)> {
    let Expression::AssignmentExpression(assign) = unwrap_parens(expr) else {
        return None;
    };
    if assign.operator != AssignmentOperator::Addition {
        return None;
    }
    let target = match_payload_target_from_assign(&assign.left, payload_params)?;
    let prim = eval_static_prim(&assign.right, bindings, env)?;
    let str_val = prim.to_js_string().ok()?;
    Some((target, str_val))
}

/// Extract a `target.push(...)` call and fold any static arguments inside it.
struct AnalyzedPushCall {
    target: PayloadTarget,
    args: Vec<SsrPushArg>,
    all_static: bool,
    changed: bool,
    eliminated_sub_spans: Vec<ByteSpan>,
}

fn try_extract_payload_push(
    expr: &Expression<'_>,
    source: &str,
    payload_params: &FxHashSet<String>,
    bindings: &DetectedSvelteBindings,
    env: &ConstEnv,
) -> Option<AnalyzedPushCall> {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return None;
    };
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if me.property.name.as_str() != "push" {
        return None;
    }
    let target = match_payload_target(&me.object, payload_params)?;
    if call.arguments.is_empty()
        || call
            .arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return None;
    }

    let mut merged: Vec<SsrPushArg> = Vec::with_capacity(call.arguments.len());
    let mut eliminated_sub_spans: Vec<ByteSpan> = Vec::new();
    let mut all_static = true;
    let mut changed = false;

    for arg in &call.arguments {
        let e = arg.as_expression()?;
        if let Some(prim) = eval_static_prim(e, bindings, env)
            && let Ok(s) = prim.to_js_string()
        {
            eliminated_sub_spans.push(span_to_byte_span(e.span()));
            // Mark changed if the expression wasn't already a plain string literal.
            if !matches!(unwrap_parens(e), Expression::StringLiteral(_)) {
                changed = true;
            }
            if let Some(SsrPushArg::Static(prev)) = merged.last_mut() {
                prev.push_str(&s);
                changed = true;
            } else {
                merged.push(SsrPushArg::Static(s));
            }
        } else {
            all_static = false;
            if let Expression::TemplateLiteral(tpl) = unwrap_parens(e)
                && let Some((simplified, is_raw, _, sub_spans)) =
                    try_simplify_template_literal(tpl, source, bindings, env)
            {
                changed = true;
                eliminated_sub_spans.extend(sub_spans);
                if is_raw {
                    merged.push(SsrPushArg::Dynamic(simplified));
                } else if let Some(SsrPushArg::Static(prev)) = merged.last_mut() {
                    prev.push_str(&simplified);
                } else {
                    merged.push(SsrPushArg::Static(simplified));
                }
            } else {
                merged.push(SsrPushArg::Dynamic(span_slice(source, e.span()).to_string()));
            }
        }
    }

    Some(AnalyzedPushCall {
        target,
        args: merged,
        all_static,
        changed,
        eliminated_sub_spans,
    })
}

/// Core scoped analyzer walking statement lists and expressions to produce `SvelteOptPlan`.
struct SvelteModuleAnalyzer<'a> {
    source: &'a str,
    bindings: &'a DetectedSvelteBindings,
    exported_names: FxHashSet<String>,
    env: ConstEnv,
    payload_params: FxHashSet<String>,
    claimed_spans: Vec<ByteSpan>,
    plan: SvelteOptPlan,
}

impl<'a> SvelteModuleAnalyzer<'a> {
    fn is_claimed(&self, span: ByteSpan) -> bool {
        self.claimed_spans.iter().any(|c| c.contains(span))
    }

    fn claim(&mut self, span: ByteSpan) {
        self.claimed_spans.push(span);
    }

    /// Analyze a statement list in order:
    /// 1. Discover constant `$.derived` bindings (with up to 4 fixpoint rounds for chains).
    /// 2. Coalesce consecutive SSR payload writes (`+=` and `.push(...)`).
    /// 3. Walk remaining statements for `$.template_effect`, `$.escape`/`$.attr`/`$.clsx`/`$.stringify`,
    ///    nested functions, and nested blocks.
    fn analyze_stmt_list(&mut self, stmts: &[Statement<'a>], is_top_level: bool) {
        let mark = self.env.mark();
        self.env.push_stmts_shadow(stmts);

        // Pass A: Discover pure `const` primitive bindings and constant `$.derived` bindings
        // (with up to 4 fixpoint rounds so chained deriveds resolve in order).
        let mut resolved_derived_decls: FxHashSet<(u32, u32)> = FxHashSet::default();
        let mut reported_derived_fallbacks: FxHashSet<(u32, u32)> = FxHashSet::default();

        // First collect pure `const` primitives in this block (only non-lib stmts).
        for stmt in stmts {
            if is_top_level && self.bindings.is_lib_stmt(stmt.span()) {
                continue;
            }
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
                // Skip deriveds here; they're handled in the derived fixpoint loop below.
                if let Expression::CallExpression(call) = unwrap_parens(init)
                    && matches!(
                        resolve_svelte_callee(&call.callee, self.bindings),
                        Some(SvelteSymbol::Derived | SvelteSymbol::DerivedBy)
                    )
                {
                    continue;
                }
                if let Some(prim) = eval_static_prim(init, self.bindings, &self.env) {
                    self.env.push_const(id.name.as_str(), prim);
                }
            }
        }

        // Fixpoint rounds for `$.derived` / `$.derived_by`.
        for round in 0..4 {
            let mut progress = false;
            for stmt in stmts {
                if is_top_level && self.bindings.is_lib_stmt(stmt.span()) {
                    continue;
                }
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
                    let Expression::CallExpression(call) = unwrap_parens(init) else {
                        continue;
                    };
                    let Some(sym) = resolve_svelte_callee(&call.callee, self.bindings) else {
                        continue;
                    };
                    if !matches!(sym, SvelteSymbol::Derived | SvelteSymbol::DerivedBy) {
                        continue;
                    }
                    let key = (call.span.start, call.span.end);
                    if resolved_derived_decls.contains(&key) {
                        continue;
                    }
                    let var_name = id.name.as_str();
                    if is_top_level && self.exported_names.contains(var_name) {
                        if round == 3 && reported_derived_fallbacks.insert(key) {
                            self.plan.fallbacks.push(FallbackRecord {
                                code: "svelte.derived.fallback",
                                message: format!(
                                    "derived binding `{var_name}` is exported and cannot be folded"
                                ),
                                span: span_to_byte_span(call.span),
                            });
                        }
                        continue;
                    }
                    if call.arguments.len() != 1 {
                        if round == 3 && reported_derived_fallbacks.insert(key) {
                            self.plan.fallbacks.push(FallbackRecord {
                                code: "svelte.derived.fallback",
                                message: format!(
                                    "derived `{var_name}` has unexpected argument count"
                                ),
                                span: span_to_byte_span(call.span),
                            });
                        }
                        continue;
                    }
                    let Some(ret_expr) = call.arguments[0]
                        .as_expression()
                        .and_then(extract_zero_param_return_expr)
                    else {
                        if round == 3 && reported_derived_fallbacks.insert(key) {
                            self.plan.fallbacks.push(FallbackRecord {
                                code: "svelte.derived.fallback",
                                message: format!(
                                    "derived `{var_name}` callback is not a pure single-expression thunk"
                                ),
                                span: span_to_byte_span(call.span),
                            });
                        }
                        continue;
                    };

                    let Some(prim) = eval_static_prim(ret_expr, self.bindings, &self.env) else {
                        if round == 3 && reported_derived_fallbacks.insert(key) {
                            self.plan.fallbacks.push(FallbackRecord {
                                code: "svelte.derived.fallback",
                                message: format!(
                                    "derived `{var_name}` depends on reactive signal, prop getter, or dynamic expression"
                                ),
                                span: span_to_byte_span(call.span),
                            });
                        }
                        continue;
                    };

                    // Audit ALL uses of `var_name` in this statement list.
                    let mut audit = DerivedUseAudit {
                        target: var_name,
                        decl_id_span: id.span,
                        bindings: self.bindings,
                        scope: ScopeStack::new(),
                        read_spans: Vec::new(),
                        escaped_or_mutated: false,
                    };
                    for s in stmts {
                        audit.visit_statement(s);
                    }
                    if audit.escaped_or_mutated {
                        if reported_derived_fallbacks.insert(key) {
                            let err = SvelteFallbackError::EscapingOrMutatedDerived {
                                name: var_name.to_string(),
                            };
                            self.plan.fallbacks.push(FallbackRecord {
                                code: "svelte.derived.fallback",
                                message: err.to_string(),
                                span: span_to_byte_span(call.span),
                            });
                        }
                        resolved_derived_decls.insert(key);
                        continue;
                    }

                    // 100% sound constant derived!
                    resolved_derived_decls.insert(key);
                    progress = true;
                    let init_bs = span_to_byte_span(call.span);
                    self.claim(init_bs);
                    // Note: do NOT claim read_spans yet if they're inside a `template_effect`
                    // (template_effect lowering will supersede and emit direct DOM writes;
                    // we'll filter out read_spans subsumed by lowered effects at the end!).
                    self.env.push_derived(var_name, prim.clone());
                    self.plan.folded_deriveds.push(FoldedDerived {
                        var_name: var_name.to_string(),
                        init_span: init_bs,
                        value: prim,
                        read_spans: audit.read_spans,
                    });
                }
            }
            if !progress {
                // On the last non-progressing round, emit any pending dynamic derived fallbacks once.
                if round < 3 {
                    // Run one final diagnostic pass over unresolved deriveds.
                    for stmt in stmts {
                        if is_top_level && self.bindings.is_lib_stmt(stmt.span()) {
                            continue;
                        }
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
                            let Expression::CallExpression(call) = unwrap_parens(init) else {
                                continue;
                            };
                            let Some(sym) = resolve_svelte_callee(&call.callee, self.bindings)
                            else {
                                continue;
                            };
                            if !matches!(sym, SvelteSymbol::Derived | SvelteSymbol::DerivedBy) {
                                continue;
                            }
                            let key = (call.span.start, call.span.end);
                            if resolved_derived_decls.contains(&key)
                                || !reported_derived_fallbacks.insert(key)
                            {
                                continue;
                            }
                            let var_name = id.name.as_str();
                            let msg = if is_top_level && self.exported_names.contains(var_name) {
                                format!(
                                    "derived binding `{var_name}` is exported and cannot be folded"
                                )
                            } else {
                                format!(
                                    "derived `{var_name}` depends on reactive signal, prop getter, or dynamic expression"
                                )
                            };
                            self.plan.fallbacks.push(FallbackRecord {
                                code: "svelte.derived.fallback",
                                message: msg,
                                span: span_to_byte_span(call.span),
                            });
                        }
                    }
                }
                break;
            }
        }

        // Report fallbacks on exported `export const d = $.derived(...)` directly.
        if is_top_level {
            for stmt in stmts {
                if let Statement::ExportDeclaration(exp) = stmt
                    && let oxc_ast::ast::Declaration::VariableDeclaration(vd) = &exp.declaration
                {
                    for decl in &vd.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &decl.id
                            && let Some(init) = &decl.init
                            && let Expression::CallExpression(call) = unwrap_parens(init)
                            && matches!(
                                resolve_svelte_callee(&call.callee, self.bindings),
                                Some(SvelteSymbol::Derived | SvelteSymbol::DerivedBy)
                            )
                        {
                            self.plan.fallbacks.push(FallbackRecord {
                                code: "svelte.derived.fallback",
                                message: format!(
                                    "derived binding `{}` is exported and cannot be folded",
                                    id.name.as_str()
                                ),
                                span: span_to_byte_span(call.span),
                            });
                        }
                    }
                }
            }
        }

        // Pass B: Coalesce consecutive SSR payload writes (`payload.out += ...` & `payload.out.push(...)`).
        let mut i = 0usize;
        while i < stmts.len() {
            let stmt = &stmts[i];
            if is_top_level && self.bindings.is_lib_stmt(stmt.span()) {
                i += 1;
                continue;
            }

            if !self.payload_params.is_empty()
                && let Statement::ExpressionStatement(es) = stmt
            {
                // Case B1: Consecutive `payload.out += <static_str>;`
                if let Some((target, first_str)) = try_extract_static_payload_plus_assign(
                    &es.expression,
                    &self.payload_params,
                    self.bindings,
                    &self.env,
                ) {
                    let mut fused = first_str;
                    let mut end_idx = i;
                    while end_idx + 1 < stmts.len() {
                        let next_stmt = &stmts[end_idx + 1];
                        if let Statement::ExpressionStatement(next_es) = next_stmt
                            && let Some((next_target, next_str)) =
                                try_extract_static_payload_plus_assign(
                                    &next_es.expression,
                                    &self.payload_params,
                                    self.bindings,
                                    &self.env,
                                )
                            && next_target == target
                        {
                            fused.push_str(&next_str);
                            end_idx += 1;
                        } else {
                            break;
                        }
                    }
                    if end_idx > i {
                        let run_span = ByteSpan::new(
                            stmts[i].span().start as usize,
                            stmts[end_idx].span().end as usize,
                        );
                        self.claim(run_span);
                        self.plan.fused_payloads.push(FusedPayloadSite {
                            span: run_span,
                            op: SsrPayloadOp::PlusAssign {
                                target_expr: target.expr_src,
                                fused_string: fused,
                            },
                            merged_count: end_idx - i + 1,
                            is_statement: true,
                            eliminated_sub_spans: Vec::new(),
                        });
                        i = end_idx + 1;
                        continue;
                    }
                }

                // Case B2: `payload.out.push(...)` (intra-call fusion + consecutive static push fusion)
                if let Some(first_push) = try_extract_payload_push(
                    &es.expression,
                    self.source,
                    &self.payload_params,
                    self.bindings,
                    &self.env,
                ) {
                    if first_push.all_static {
                        let mut fused_str = String::new();
                        for arg in &first_push.args {
                            if let SsrPushArg::Static(s) = arg {
                                fused_str.push_str(s);
                            }
                        }
                        let mut end_idx = i;
                        while end_idx + 1 < stmts.len() {
                            if let Statement::ExpressionStatement(next_es) = &stmts[end_idx + 1]
                                && let Some(next_push) = try_extract_payload_push(
                                    &next_es.expression,
                                    self.source,
                                    &self.payload_params,
                                    self.bindings,
                                    &self.env,
                                )
                                && next_push.all_static
                                && next_push.target == first_push.target
                            {
                                for arg in &next_push.args {
                                    if let SsrPushArg::Static(s) = arg {
                                        fused_str.push_str(s);
                                    }
                                }
                                end_idx += 1;
                            } else {
                                break;
                            }
                        }
                        if end_idx > i || first_push.changed {
                            let run_span = ByteSpan::new(
                                stmts[i].span().start as usize,
                                stmts[end_idx].span().end as usize,
                            );
                            self.claim(run_span);
                            self.plan.fused_payloads.push(FusedPayloadSite {
                                span: run_span,
                                op: SsrPayloadOp::Push {
                                    target_expr: first_push.target.expr_src,
                                    args: vec![SsrPushArg::Static(fused_str)],
                                },
                                merged_count: end_idx - i + 1,
                                is_statement: true,
                                eliminated_sub_spans: Vec::new(),
                            });
                            i = end_idx + 1;
                            continue;
                        }
                    } else if first_push.changed {
                        let run_span = span_to_byte_span(stmts[i].span());
                        self.claim(run_span);
                        self.plan.fused_payloads.push(FusedPayloadSite {
                            span: run_span,
                            op: SsrPayloadOp::Push {
                                target_expr: first_push.target.expr_src,
                                args: first_push.args,
                            },
                            merged_count: 1,
                            is_statement: true,
                            eliminated_sub_spans: first_push.eliminated_sub_spans,
                        });
                        i += 1;
                        continue;
                    }
                }
            }

            // Pass C: Walk individual statement
            self.visit_stmt(stmt);
            i += 1;
        }

        self.env.pop_to(mark);
    }

    fn visit_stmt(&mut self, stmt: &Statement<'a>) {
        match stmt {
            Statement::BlockStatement(b) => self.analyze_stmt_list(&b.body, false),
            Statement::ExpressionStatement(es) => self.visit_expr(&es.expression),
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let Some(init) = &d.init {
                        self.visit_expr(init);
                    }
                }
            }
            Statement::FunctionDeclaration(func) => self.visit_fn_node(func),
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument {
                    self.visit_expr(arg);
                }
            }
            Statement::IfStatement(ifs) => {
                self.visit_expr(&ifs.test);
                self.visit_stmt(&ifs.consequent);
                if let Some(alt) = &ifs.alternate {
                    self.visit_stmt(alt);
                }
            }
            Statement::SwitchStatement(sw) => {
                self.visit_expr(&sw.discriminant);
                for case in &sw.cases {
                    if let Some(test) = &case.test {
                        self.visit_expr(test);
                    }
                    self.analyze_stmt_list(&case.consequent, false);
                }
            }
            Statement::ForStatement(f) => {
                let mark = self.env.mark();
                if let Some(init) = &f.init {
                    match init {
                        ForStatementInit::VariableDeclaration(vd) => {
                            for d in &vd.declarations {
                                self.env.push_pattern_dynamic(&d.id);
                                if let Some(e) = &d.init {
                                    self.visit_expr(e);
                                }
                            }
                        }
                        _ => {
                            if let Some(e) = init.as_expression() {
                                self.visit_expr(e);
                            }
                        }
                    }
                }
                if let Some(t) = &f.test {
                    self.visit_expr(t);
                }
                if let Some(u) = &f.update {
                    self.visit_expr(u);
                }
                self.visit_stmt(&f.body);
                self.env.pop_to(mark);
            }
            Statement::ForInStatement(f) => {
                let mark = self.env.mark();
                if let ForStatementLeft::VariableDeclaration(vd) = &f.left {
                    for d in &vd.declarations {
                        self.env.push_pattern_dynamic(&d.id);
                    }
                }
                self.visit_expr(&f.right);
                self.visit_stmt(&f.body);
                self.env.pop_to(mark);
            }
            Statement::ForOfStatement(f) => {
                let mark = self.env.mark();
                if let ForStatementLeft::VariableDeclaration(vd) = &f.left {
                    for d in &vd.declarations {
                        self.env.push_pattern_dynamic(&d.id);
                    }
                }
                self.visit_expr(&f.right);
                self.visit_stmt(&f.body);
                self.env.pop_to(mark);
            }
            Statement::WhileStatement(w) => {
                self.visit_expr(&w.test);
                self.visit_stmt(&w.body);
            }
            Statement::DoWhileStatement(w) => {
                self.visit_stmt(&w.body);
                self.visit_expr(&w.test);
            }
            Statement::TryStatement(t) => {
                self.analyze_stmt_list(&t.block.body, false);
                if let Some(handler) = &t.handler {
                    let mark = self.env.mark();
                    if let Some(p) = &handler.param {
                        self.env.push_pattern_dynamic(&p.pattern);
                    }
                    self.analyze_stmt_list(&handler.body.body, false);
                    self.env.pop_to(mark);
                }
                if let Some(fin) = &t.finalizer {
                    self.analyze_stmt_list(&fin.body, false);
                }
            }
            Statement::ThrowStatement(t) => self.visit_expr(&t.argument),
            Statement::LabeledStatement(l) => self.visit_stmt(&l.body),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if let Some(init) = &d.init {
                            self.visit_expr(init);
                        }
                    }
                }
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => self.visit_fn_node(f),
                _ => {}
            },
            Statement::ExportDefaultDeclaration(exp) => {
                if let Some(e) = exp.declaration.as_expression() {
                    self.visit_expr(e);
                } else if let oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) =
                    &exp.declaration
                {
                    self.visit_fn_node(f);
                }
            }
            _ => {}
        }
    }

    fn visit_fn_node(&mut self, func: &Function<'a>) {
        let mark = self.env.mark();
        if let Some(id) = &func.id {
            self.env.push_dynamic(id.name.as_str());
        }
        for p in &func.params.items {
            self.env.push_pattern_dynamic(&p.pattern);
        }
        if let Some(r) = &func.params.rest {
            self.env.push_pattern_dynamic(&r.rest.argument);
        }
        let body_stmts = func.body.as_ref().map(|b| b.statements.as_slice());
        let added_payloads = detect_fn_payload_params(
            &func.params,
            body_stmts,
            self.bindings.has_server_mode,
            self.source,
        );
        let prev_payloads = self.payload_params.clone();
        self.payload_params.extend(added_payloads);
        if let Some(body) = &func.body {
            self.analyze_stmt_list(&body.statements, false);
        }
        self.payload_params = prev_payloads;
        self.env.pop_to(mark);
    }

    fn visit_arrow_node(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.env.mark();
        for p in &arrow.params.items {
            self.env.push_pattern_dynamic(&p.pattern);
        }
        if let Some(r) = &arrow.params.rest {
            self.env.push_pattern_dynamic(&r.rest.argument);
        }
        let body_stmts = match &arrow.body {
            ArrowFunctionBody::FunctionBody(fb) => Some(fb.statements.as_slice()),
            _ => None,
        };
        let added_payloads = detect_fn_payload_params(
            &arrow.params,
            body_stmts,
            self.bindings.has_server_mode,
            self.source,
        );
        let prev_payloads = self.payload_params.clone();
        self.payload_params.extend(added_payloads);
        match &arrow.body {
            ArrowFunctionBody::FunctionBody(fb) => self.analyze_stmt_list(&fb.statements, false),
            _ => {
                if let Some(e) = arrow.body.as_expression() {
                    self.visit_expr(e);
                }
            }
        }
        self.payload_params = prev_payloads;
        self.env.pop_to(mark);
    }

    /// Coalesce consecutive minified comma-sequence payload writes (`t.out+="a", t.out+="b"`).
    fn visit_sequence_expr(&mut self, seq: &SequenceExpression<'a>) {
        let exprs = &seq.expressions;
        let mut i = 0usize;
        while i < exprs.len() {
            if !self.payload_params.is_empty() {
                if let Some((target, first_str)) = try_extract_static_payload_plus_assign(
                    &exprs[i],
                    &self.payload_params,
                    self.bindings,
                    &self.env,
                ) {
                    let mut fused = first_str;
                    let mut end_idx = i;
                    while end_idx + 1 < exprs.len() {
                        if let Some((next_target, next_str)) =
                            try_extract_static_payload_plus_assign(
                                &exprs[end_idx + 1],
                                &self.payload_params,
                                self.bindings,
                                &self.env,
                            )
                            && next_target == target
                        {
                            fused.push_str(&next_str);
                            end_idx += 1;
                        } else {
                            break;
                        }
                    }
                    if end_idx > i {
                        let run_span = ByteSpan::new(
                            exprs[i].span().start as usize,
                            exprs[end_idx].span().end as usize,
                        );
                        self.claim(run_span);
                        self.plan.fused_payloads.push(FusedPayloadSite {
                            span: run_span,
                            op: SsrPayloadOp::PlusAssign {
                                target_expr: target.expr_src,
                                fused_string: fused,
                            },
                            merged_count: end_idx - i + 1,
                            is_statement: false,
                            eliminated_sub_spans: Vec::new(),
                        });
                        i = end_idx + 1;
                        continue;
                    }
                }

                if let Some(first_push) = try_extract_payload_push(
                    &exprs[i],
                    self.source,
                    &self.payload_params,
                    self.bindings,
                    &self.env,
                ) {
                    if first_push.all_static {
                        let mut fused_str = String::new();
                        for arg in &first_push.args {
                            if let SsrPushArg::Static(s) = arg {
                                fused_str.push_str(s);
                            }
                        }
                        let mut end_idx = i;
                        while end_idx + 1 < exprs.len() {
                            if let Some(next_push) = try_extract_payload_push(
                                &exprs[end_idx + 1],
                                self.source,
                                &self.payload_params,
                                self.bindings,
                                &self.env,
                            ) && next_push.all_static
                                && next_push.target == first_push.target
                            {
                                for arg in &next_push.args {
                                    if let SsrPushArg::Static(s) = arg {
                                        fused_str.push_str(s);
                                    }
                                }
                                end_idx += 1;
                            } else {
                                break;
                            }
                        }
                        if end_idx > i || first_push.changed {
                            let run_span = ByteSpan::new(
                                exprs[i].span().start as usize,
                                exprs[end_idx].span().end as usize,
                            );
                            self.claim(run_span);
                            self.plan.fused_payloads.push(FusedPayloadSite {
                                span: run_span,
                                op: SsrPayloadOp::Push {
                                    target_expr: first_push.target.expr_src,
                                    args: vec![SsrPushArg::Static(fused_str)],
                                },
                                merged_count: end_idx - i + 1,
                                is_statement: false,
                                eliminated_sub_spans: Vec::new(),
                            });
                            i = end_idx + 1;
                            continue;
                        }
                    } else if first_push.changed {
                        let run_span = span_to_byte_span(exprs[i].span());
                        self.claim(run_span);
                        self.plan.fused_payloads.push(FusedPayloadSite {
                            span: run_span,
                            op: SsrPayloadOp::Push {
                                target_expr: first_push.target.expr_src,
                                args: first_push.args,
                            },
                            merged_count: 1,
                            is_statement: false,
                            eliminated_sub_spans: first_push.eliminated_sub_spans,
                        });
                        i += 1;
                        continue;
                    }
                }
            }

            self.visit_expr(&exprs[i]);
            i += 1;
        }
    }

    fn visit_expr(&mut self, expr: &Expression<'a>) {
        let bs = span_to_byte_span(expr.span());
        if self.is_claimed(bs) {
            return;
        }

        match expr {
            Expression::ParenthesizedExpression(p) => self.visit_expr(&p.expression),
            Expression::SequenceExpression(seq) => self.visit_sequence_expr(seq),
            Expression::FunctionExpression(f) => self.visit_fn_node(f),
            Expression::ArrowFunctionExpression(a) => self.visit_arrow_node(a),

            // Template literals containing static Svelte helper interpolations
            Expression::TemplateLiteral(tpl) => {
                if let Some((val, is_raw_js, kind, eliminated_sub_spans)) =
                    try_simplify_template_literal(tpl, self.source, self.bindings, &self.env)
                {
                    self.claim(bs);
                    self.plan.folded_exprs.push(FoldedExprSite {
                        span: bs,
                        kind,
                        value: val,
                        is_raw_js,
                        eliminated_sub_spans,
                    });
                    return;
                }
                for sub in &tpl.expressions {
                    self.visit_expr(sub);
                }
            }

            // String `+` concatenations containing Svelte helpers (`"<p>" + $.escape("a&b") + "</p>"`)
            Expression::BinaryExpression(bin) => {
                if bin.operator == BinaryOperator::Addition
                    && expr_contains_svelte_helper(expr, self.bindings)
                    && let Some(SveltePrim::Str(s)) =
                        eval_static_prim(expr, self.bindings, &self.env)
                {
                    self.claim(bs);
                    self.plan.folded_exprs.push(FoldedExprSite {
                        span: bs,
                        kind: FoldedExprKind::StringConcat,
                        value: s,
                        is_raw_js: false,
                        eliminated_sub_spans: Vec::new(),
                    });
                    return;
                }
                self.visit_expr(&bin.left);
                self.visit_expr(&bin.right);
            }

            // Call expressions: `template_effect`, `escape`, `attr`, `attr_class`, `clsx`, `stringify`, `head`
            Expression::CallExpression(call) => {
                if let Some(sym) = resolve_svelte_callee(&call.callee, self.bindings) {
                    match sym {
                        SvelteSymbol::TemplateEffect => {
                            match try_lower_template_effect(call, self.bindings, &self.env) {
                                Ok(lowered) => {
                                    self.claim(lowered.call_span);
                                    self.plan.lowered_effects.push(lowered);
                                }
                                Err(err) => {
                                    self.plan.fallbacks.push(FallbackRecord {
                                        code: "svelte.template_effect.fallback",
                                        message: err.to_string(),
                                        span: bs,
                                    });
                                    // Still visit inner args so static `$.clsx(...)` inside a
                                    // partially reactive `$.template_effect` can fold!
                                    for arg in &call.arguments {
                                        if let Some(e) = arg.as_expression() {
                                            self.visit_expr(e);
                                        }
                                    }
                                }
                            }
                            return;
                        }
                        SvelteSymbol::Escape
                        | SvelteSymbol::Attr
                        | SvelteSymbol::AttrClass
                        | SvelteSymbol::Clsx
                        | SvelteSymbol::Stringify => {
                            if let Some(SveltePrim::Str(s)) =
                                eval_svelte_call_prim(call, sym, self.bindings, &self.env)
                            {
                                let kind = match sym {
                                    SvelteSymbol::Escape => FoldedExprKind::Escape,
                                    SvelteSymbol::Attr => FoldedExprKind::Attr,
                                    SvelteSymbol::AttrClass => FoldedExprKind::AttrClass,
                                    SvelteSymbol::Clsx => FoldedExprKind::Clsx,
                                    SvelteSymbol::Stringify => FoldedExprKind::Stringify,
                                    _ => FoldedExprKind::Escape,
                                };
                                self.claim(bs);
                                self.plan.folded_exprs.push(FoldedExprSite {
                                    span: bs,
                                    kind,
                                    value: s,
                                    is_raw_js: false,
                                    eliminated_sub_spans: Vec::new(),
                                });
                                return;
                            }
                            let (code, site_name) = match sym {
                                SvelteSymbol::Escape => ("svelte.escape.fallback", "escape"),
                                SvelteSymbol::Attr => ("svelte.attr.fallback", "attr"),
                                SvelteSymbol::AttrClass => {
                                    ("svelte.attr_class.fallback", "attr_class")
                                }
                                SvelteSymbol::Clsx => ("svelte.clsx.fallback", "clsx"),
                                SvelteSymbol::Stringify => {
                                    ("svelte.stringify.fallback", "stringify")
                                }
                                _ => ("svelte.helper.fallback", "helper"),
                            };
                            let err = SvelteFallbackError::ReactiveOrDynamic {
                                site: site_name,
                                detail: "non-constant argument".to_string(),
                            };
                            self.plan.fallbacks.push(FallbackRecord {
                                code,
                                message: err.to_string(),
                                span: bs,
                            });
                            for arg in &call.arguments {
                                if let Some(e) = arg.as_expression() {
                                    self.visit_expr(e);
                                }
                            }
                            return;
                        }
                        SvelteSymbol::Head => {
                            // `$.head($$payload, ($$payload) => { ... })` or `$.head(hash, payload, (p) => { ... })`
                            for arg in &call.arguments {
                                if let Some(e) = arg.as_expression() {
                                    match unwrap_parens(e) {
                                        Expression::ArrowFunctionExpression(arrow) => {
                                            let prev = self.payload_params.clone();
                                            for p in &arrow.params.items {
                                                if let BindingPattern::BindingIdentifier(id) =
                                                    &p.pattern
                                                {
                                                    self.payload_params
                                                        .insert(id.name.as_str().to_string());
                                                }
                                            }
                                            self.visit_arrow_node(arrow);
                                            self.payload_params = prev;
                                        }
                                        Expression::FunctionExpression(func) => {
                                            let prev = self.payload_params.clone();
                                            for p in &func.params.items {
                                                if let BindingPattern::BindingIdentifier(id) =
                                                    &p.pattern
                                                {
                                                    self.payload_params
                                                        .insert(id.name.as_str().to_string());
                                                }
                                            }
                                            self.visit_fn_node(func);
                                            self.payload_params = prev;
                                        }
                                        _ => self.visit_expr(e),
                                    }
                                }
                            }
                            return;
                        }
                        _ => {}
                    }
                }

                // Regular call expression: visit callee & arguments.
                self.visit_expr(&call.callee);
                for arg in &call.arguments {
                    match arg {
                        Argument::SpreadElement(sp) => self.visit_expr(&sp.argument),
                        _ => {
                            if let Some(e) = arg.as_expression() {
                                self.visit_expr(e);
                            }
                        }
                    }
                }
            }

            // Recursive traversal for compound expressions
            Expression::AssignmentExpression(a) => self.visit_expr(&a.right),
            Expression::LogicalExpression(l) => {
                self.visit_expr(&l.left);
                self.visit_expr(&l.right);
            }
            Expression::ConditionalExpression(c) => {
                self.visit_expr(&c.test);
                self.visit_expr(&c.consequent);
                self.visit_expr(&c.alternate);
            }
            Expression::UnaryExpression(u) => self.visit_expr(&u.argument),
            Expression::AwaitExpression(a) => self.visit_expr(&a.argument),
            Expression::YieldExpression(y) => {
                if let Some(arg) = &y.argument {
                    self.visit_expr(arg);
                }
            }
            Expression::NewExpression(ne) => {
                self.visit_expr(&ne.callee);
                for arg in &ne.arguments {
                    if let Some(e) = arg.as_expression() {
                        self.visit_expr(e);
                    }
                }
            }
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    match el {
                        ArrayExpressionElement::SpreadElement(sp) => self.visit_expr(&sp.argument),
                        _ => {
                            if let Some(e) = el.as_expression() {
                                self.visit_expr(e);
                            }
                        }
                    }
                }
            }
            Expression::ObjectExpression(obj) => {
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            if let Some(k) = p.key.as_expression() {
                                self.visit_expr(k);
                            }
                            self.visit_expr(&p.value);
                        }
                        ObjectPropertyKind::SpreadProperty(sp) => self.visit_expr(&sp.argument),
                        _ => {}
                    }
                }
            }
            Expression::StaticMemberExpression(s) => self.visit_expr(&s.object),
            Expression::ComputedMemberExpression(c) => {
                self.visit_expr(&c.object);
                self.visit_expr(&c.expression);
            }
            Expression::ChainExpression(ch) => match &ch.expression {
                oxc_ast::ast::ChainElement::CallExpression(c) => {
                    self.visit_expr(&c.callee);
                    for arg in &c.arguments {
                        if let Some(e) = arg.as_expression() {
                            self.visit_expr(e);
                        }
                    }
                }
                oxc_ast::ast::ChainElement::StaticMemberExpression(s) => self.visit_expr(&s.object),
                oxc_ast::ast::ChainElement::ComputedMemberExpression(c) => {
                    self.visit_expr(&c.object);
                    self.visit_expr(&c.expression);
                }
                _ => {}
            },
            Expression::TaggedTemplateExpression(tt) => {
                self.visit_expr(&tt.tag);
                for sub in &tt.quasi.expressions {
                    self.visit_expr(sub);
                }
            }
            _ => {}
        }
    }
}

// Remaining Svelte reference counter for unused import pruning and erasure

struct RemainingSvelteRefCounter<'a, 'b> {
    bindings: &'b DetectedSvelteBindings,
    eliminated_spans: &'b [ByteSpan],
    scope: ScopeStack<'a>,
    counts: FxHashMap<String, usize>,
}

impl<'a> RemainingSvelteRefCounter<'a, '_> {
    fn is_eliminated(&self, span: Span) -> bool {
        let bs = span_to_byte_span(span);
        self.eliminated_spans.iter().any(|e| e.contains(bs))
    }
}

impl<'a> Visit<'a> for RemainingSvelteRefCounter<'a, '_> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        let sp = stmt.span();
        if self.bindings.is_lib_stmt(sp)
            || matches!(stmt, Statement::ImportDeclaration(_))
            || self.is_eliminated(sp)
        {
            return;
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if self.is_eliminated(expr.span()) {
            return;
        }
        walk::walk_expression(self, expr);
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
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
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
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

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if self.is_eliminated(id.span) {
            return;
        }
        let name = id.name.as_str();
        if !self.scope.is_shadowed(name) && self.bindings.is_any_svelte_binding(name) {
            *self.counts.entry(name.to_string()).or_insert(0) += 1;
        }
    }
}

/// Analyze a Svelte 5 module and build a complete, non-overlapping `SvelteOptPlan`.
pub fn analyze_svelte_module(
    ctx: &AdapterContext<'_>,
    bindings: &DetectedSvelteBindings,
    safe_prefix: &str,
) -> SvelteOptPlan {
    // 1. Client hoisted template deduplication
    let template_dedups = analyze_template_dedups(ctx, bindings, safe_prefix);

    // 2. Scoped analysis (deriveds, template_effect, SSR fusion, helper folding)
    let mut analyzer = SvelteModuleAnalyzer {
        source: ctx.source,
        bindings,
        exported_names: collect_exported_names(ctx.program),
        env: ConstEnv::default(),
        payload_params: FxHashSet::default(),
        claimed_spans: Vec::new(),
        plan: SvelteOptPlan::default(),
    };
    analyzer.plan.template_dedups = template_dedups;
    analyzer.analyze_stmt_list(&ctx.program.body, true);

    let mut plan = analyzer.plan;

    // 3. Remove any folded `$.get(derived)` read spans that are already subsumed by a lowered
    //    `$.template_effect` or fused payload span (prevents overlapping TextEdits!).
    let outer_spans: Vec<ByteSpan> = plan
        .lowered_effects
        .iter()
        .map(|e| e.call_span)
        .chain(plan.fused_payloads.iter().map(|f| f.span))
        .chain(plan.folded_exprs.iter().map(|f| f.span))
        .collect();

    for derived in &mut plan.folded_deriveds {
        derived
            .read_spans
            .retain(|sp| !outer_spans.iter().any(|outer| outer.contains(*sp)));
    }

    // 4. Audit remaining references to Svelte bindings (outside eliminated spans)
    //    for unused ESM import pruning and dead-package erasure eligibility.
    let mut eliminated_spans: Vec<ByteSpan> = Vec::new();
    for eff in &plan.lowered_effects {
        eliminated_spans.push(eff.call_span);
    }
    for d in &plan.folded_deriveds {
        eliminated_spans.push(d.init_span);
        eliminated_spans.extend(d.read_spans.iter().copied());
    }
    for f in &plan.folded_exprs {
        if !f.is_raw_js {
            eliminated_spans.push(f.span);
        } else {
            eliminated_spans.extend(f.eliminated_sub_spans.iter().copied());
        }
    }
    for p in &plan.fused_payloads {
        let all_static = match &p.op {
            SsrPayloadOp::PlusAssign { .. } => true,
            SsrPayloadOp::Push { args, .. } => {
                args.iter().all(|a| matches!(a, SsrPushArg::Static(_)))
            }
        };
        if all_static {
            eliminated_spans.push(p.span);
        } else {
            eliminated_spans.extend(p.eliminated_sub_spans.iter().copied());
        }
    }

    let has_any_opt = !plan.template_dedups.is_empty()
        || !plan.lowered_effects.is_empty()
        || !plan.folded_deriveds.is_empty()
        || !plan.folded_exprs.is_empty()
        || !plan.fused_payloads.is_empty();

    if has_any_opt {
        let mut counter = RemainingSvelteRefCounter {
            bindings,
            eliminated_spans: &eliminated_spans,
            scope: ScopeStack::new(),
            counts: FxHashMap::default(),
        };
        counter.visit_program(ctx.program);

        // Template dedups still call `from_html` / `template` once in the hoisted `const`.
        let mut total_remaining: usize = counter.counts.values().copied().sum();
        if !plan.template_dedups.is_empty() {
            total_remaining += plan.template_dedups.len();
        }

        // Prune unused ESM imports from `svelte/internal/server` or `svelte/internal/client`.
        for imp in &bindings.imports {
            if imp.is_namespace {
                if let Some(ns) = &imp.namespace_local
                    && counter.counts.get(ns).copied().unwrap_or(0) == 0
                {
                    // Ensure no template dedup keeps referencing this namespace.
                    let used_by_dedup = plan
                        .template_dedups
                        .iter()
                        .any(|g| g.init_expr.starts_with(&format!("{ns}.")));
                    if !used_by_dedup {
                        plan.import_prunes.push(ImportPruneEdit {
                            span: imp.span,
                            replacement: String::new(),
                        });
                    }
                }
            } else if !imp.named.is_empty() {
                let kept: Vec<String> = imp
                    .named
                    .iter()
                    .filter(|(_, local)| {
                        counter.counts.get(local).copied().unwrap_or(0) > 0
                            || plan
                                .template_dedups
                                .iter()
                                .any(|g| g.init_expr.starts_with(&format!("{local}(")))
                    })
                    .map(|(orig, local)| {
                        if orig == local {
                            orig.clone()
                        } else {
                            format!("{orig} as {local}")
                        }
                    })
                    .collect();
                if kept.is_empty() {
                    plan.import_prunes.push(ImportPruneEdit {
                        span: imp.span,
                        replacement: String::new(),
                    });
                } else if kept.len() < imp.named.len() {
                    plan.import_prunes.push(ImportPruneEdit {
                        span: imp.span,
                        replacement: format!(
                            "import {{ {} }} from \"{}\";",
                            kept.join(", "),
                            imp.specifier
                        ),
                    });
                }
            }
        }

        // Only signal full `"svelte"` package erasure when ZERO live Svelte refs remain
        // and ZERO fallbacks occurred.
        if total_remaining == 0 && plan.fallbacks.is_empty() {
            plan.can_erase_svelte = true;
        }
    }

    plan
}
