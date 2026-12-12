use alloyc_air::{TargetProfile, GENERIC_ES_ANY};
use alloyc_mir::{pick_safe_prefix, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingPattern, CallExpression, Expression, ForStatementInit,
    ForStatementLeft, Function, NewExpression, ObjectExpression, ObjectPropertyKind, Program,
    PropertyKey, Statement, TryStatement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct LicmOutput {
    pub edits: Vec<TextEdit>,
    pub hoisted_sites: usize,
}

/// Pure handler-invariant & loop-invariant constant lifting (`flambda-rescript` Pass 4):
/// Hoists stateless, non-escaping allocations inside functions & loops to module top-level
/// `const __ak_lcN = /* @__PURE__ */ ...;` (deduplicated across the entire bundle!):
///   - `new TextEncoder().encode(...)` / `.encodeInto(...)`
///   - `new RegExp("...", "i" /* no g/y! */).test(...)`
///   - `new Intl.NumberFormat(constArgs...).format(...)`
///   - `new Intl.DateTimeFormat(constArgs...).format(...)`
///
/// Use [`run_licm_pass_for_target`] to additionally enable target-gated Web/JSG lowerings
/// (stateless `TextDecoder` hoisting, read-only `Response` `Headers` hoisting, and
/// `URL.canParse` fast-path lowering on native Web runtimes like `cloudflare-workerd-v8`).
pub fn run_licm_pass(program: &Program<'_>, source: &str) -> LicmOutput {
    run_licm_pass_for_target(program, source, &GENERIC_ES_ANY)
}

/// Target-aware LICM & Web/JSG lowering pass (100% framework-agnostic, gated on `TargetProfile`).
///
/// When `target.prefer_native_web_fast_paths && target.omit_transfer_feature_check` (e.g.,
/// `cloudflare-workerd-v8`, `oven-bun-jsc`), additionally performs:
///   - Hoists stateless single-shot `new TextDecoder(constValidArgs?).decode(bytes)` (never
///     hoists `{ stream: true }` or dynamic options).
///   - Hoists read-only constant `new Headers({...})` and constant `ResponseInit` objects passed
///     to `new Response(body, init)` (validating RFC 7230 header names/values and HTTP status
///     ranges so module-scope initialization can never throw).
///   - Lowers `try { new URL(s[, base]); return true; } catch { return false; }` to a
///     type-guarded `URL.canParse(s[, base])` fast path preserving exact fallback semantics for
///     non-string inputs with custom/throwing `toString()`.
pub fn run_licm_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> LicmOutput {
    let enable_web_jsg =
        target.prefer_native_web_fast_paths && target.omit_transfer_feature_check;
    // Fast-path O(1) bailout when none of the hoistable constructors / Web JSG triggers exist.
    let has_base_trigger = source.contains("TextEncoder")
        || source.contains("RegExp")
        || source.contains("Intl");
    let has_web_trigger = enable_web_jsg
        && (source.contains("TextDecoder")
            || source.contains("Response")
            || source.contains("Headers")
            || source.contains("URL"));
    if !has_base_trigger && !has_web_trigger {
        return LicmOutput {
            edits: Vec::new(),
            hoisted_sites: 0,
        };
    }
    let top_decls = collect_top_level_decls(program);
    let prefix = pick_safe_prefix(source, "__ak_lc");

    let mut visitor = LicmVisitor {
        source,
        prefix,
        top_decls: &top_decls,
        enable_web_jsg,
        scope: ScopeStack::new(),
        depth: 0,
        hoisted_by_expr: FxHashMap::default(),
        hoisted_decls: Vec::new(),
        edits: Vec::new(),
        hoisted_sites: 0,
    };
    visitor.visit_program(program);

    if visitor.edits.is_empty() {
        return LicmOutput {
            edits: Vec::new(),
            hoisted_sites: 0,
        };
    }

    if !visitor.hoisted_decls.is_empty() {
        // Insert hoisted declarations AFTER directives & top-level `import` declarations!
        let mut insert_at = program
            .directives
            .last()
            .map_or(0usize, |d| d.span.end as usize);
        for stmt in &program.body {
            if let Statement::ImportDeclaration(imp) = stmt {
                insert_at = insert_at.max(imp.span.end as usize);
            }
        }

        let mut decl_block = String::from("\n");
        for (var_name, expr_src) in &visitor.hoisted_decls {
            decl_block.push_str(&format!("const {var_name}=/* @__PURE__ */{expr_src};\n"));
        }
        visitor.edits.push(TextEdit::insert(insert_at, decl_block));
    }

    LicmOutput {
        edits: visitor.edits,
        hoisted_sites: visitor.hoisted_sites,
    }
}

fn unwrap_parens<'p, 'a>(mut expr: &'p Expression<'a>) -> &'p Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn collect_binding_str<'a>(pat: &BindingPattern<'a>, out: &mut FxHashSet<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str());
        }
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_str(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_binding_str(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_str(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_str(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_str(&a.left, out),
    }
}

fn collect_top_level_decls<'a>(program: &Program<'a>) -> FxHashSet<&'a str> {
    let mut out = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_binding_str(&d.id, &mut out);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out.insert(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    out.insert(id.name.as_str());
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                out.insert(sp.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                out.insert(d.local.name.as_str());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                                out.insert(n.local.name.as_str());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[inline]
fn is_licm_tracked_global(name: &str) -> bool {
    matches!(
        name,
        "TextEncoder" | "TextDecoder" | "RegExp" | "Intl" | "Response" | "Headers" | "URL"
    )
}

fn push_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            scope.push_if(id.name.as_str(), is_licm_tracked_global);
        }
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_binding_names(&p.value, scope);
            }
            if let Some(r) = &obj.rest {
                push_binding_names(&r.argument, scope);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_binding_names(bp, scope);
                }
            }
            if let Some(r) = &arr.rest {
                push_binding_names(&r.argument, scope);
            }
        }
        BindingPattern::AssignmentPattern(a) => push_binding_names(&a.left, scope),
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
                    scope.push_if(id.name.as_str(), is_licm_tracked_global);
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push_if(id.name.as_str(), is_licm_tracked_global);
                }
            }
            _ => {}
        }
    }
}

fn is_const_literal_arg(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|p| match p {
            oxc_ast::ast::ObjectPropertyKind::ObjectProperty(op) => {
                !op.key.is_expression() && is_const_literal_arg(&op.value)
            }
            _ => false,
        }),
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_some_and(is_const_literal_arg)),
        _ => false,
    }
}

fn is_safe_text_decoder_label(label: &str) -> bool {
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "utf-8"
            | "utf8"
            | "unicode-1-1-utf-8"
            | "ascii"
            | "latin1"
            | "iso-8859-1"
            | "windows-1252"
            | "utf-16le"
            | "utf-16be"
    )
}

fn is_safe_text_decoder_ctor_options(expr: &Expression<'_>) -> bool {
    let Expression::ObjectExpression(obj) = unwrap_parens(expr) else {
        return false;
    };
    obj.properties.iter().all(|p| match p {
        ObjectPropertyKind::ObjectProperty(op) => {
            let key = static_prop_key_name(&op.key);
            matches!(key, Some("fatal" | "ignoreBOM"))
                && matches!(unwrap_parens(&op.value), Expression::BooleanLiteral(_))
        }
        _ => false,
    })
}

fn is_stateless_decode_call(call: &CallExpression<'_>) -> bool {
    if call.arguments.len() > 2 {
        return false;
    }
    if call.arguments.iter().any(|a| a.as_expression().is_none()) {
        return false;
    }
    let Some(opts_arg) = call.arguments.get(1) else {
        return true;
    };
    let Some(Expression::ObjectExpression(obj)) = opts_arg.as_expression().map(unwrap_parens)
    else {
        // Dynamic options object might have `{ stream: true }`.
        return false;
    };
    obj.properties.iter().all(|p| match p {
        ObjectPropertyKind::ObjectProperty(op) => match static_prop_key_name(&op.key) {
            Some("stream") => {
                matches!(unwrap_parens(&op.value), Expression::BooleanLiteral(b) if !b.value)
            }
            Some(_) => true,
            None => false,
        },
        _ => false,
    })
}

fn static_prop_key_name<'a>(key: &'a PropertyKey<'a>) -> Option<&'a str> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
        PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

fn is_http_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_http_token_byte)
}

fn is_valid_http_header_value(val: &str) -> bool {
    val.bytes()
        .all(|b| b == b'\t' || (0x20..=0x7E).contains(&b))
}

/// Validates a constant `{ "k": "v", ... }` header object so `new Headers(...)` is
/// guaranteed never to throw at module initialization time.
fn is_valid_const_headers_object(obj: &ObjectExpression<'_>) -> bool {
    if obj.properties.is_empty() {
        return false;
    }
    obj.properties.iter().all(|p| match p {
        ObjectPropertyKind::ObjectProperty(op) => {
            let Some(k) = static_prop_key_name(&op.key) else {
                return false;
            };
            let Expression::StringLiteral(v) = unwrap_parens(&op.value) else {
                return false;
            };
            let Some(v_str) = v.value.as_str() else {
                return false;
            };
            is_valid_http_header_name(k) && is_valid_http_header_value(v_str)
        }
        _ => false,
    })
}

/// Validates a constant `new Headers(...)` expression (either const object or `[["k","v"], ...]`)
/// so hoisting it to module scope can never throw.
fn is_valid_const_new_headers(
    expr: &Expression<'_>,
    scope: &ScopeStack<'_>,
    top_decls: &FxHashSet<&str>,
) -> bool {
    let Expression::NewExpression(ne) = unwrap_parens(expr) else {
        return false;
    };
    let Expression::Identifier(id) = unwrap_parens(&ne.callee) else {
        return false;
    };
    if id.name.as_str() != "Headers"
        || scope.is_shadowed("Headers")
        || top_decls.contains("Headers")
    {
        return false;
    }
    if ne.arguments.len() != 1 {
        return false;
    }
    let Some(arg0) = ne.arguments[0].as_expression().map(unwrap_parens) else {
        return false;
    };
    match arg0 {
        Expression::ObjectExpression(obj) => is_valid_const_headers_object(obj),
        Expression::ArrayExpression(arr) => {
            !arr.elements.is_empty()
                && arr.elements.iter().all(|el| {
                    let Some(Expression::ArrayExpression(pair)) =
                        el.as_expression().map(unwrap_parens)
                    else {
                        return false;
                    };
                    if pair.elements.len() != 2 {
                        return false;
                    }
                    let (
                        Some(Expression::StringLiteral(k)),
                        Some(Expression::StringLiteral(v)),
                    ) = (
                        pair.elements[0].as_expression().map(unwrap_parens),
                        pair.elements[1].as_expression().map(unwrap_parens),
                    )
                    else {
                        return false;
                    };
                    k.value.as_str().is_some_and(is_valid_http_header_name)
                        && v.value.as_str().is_some_and(is_valid_http_header_value)
                })
        }
        _ => false,
    }
}

fn is_valid_http_status(expr: &Expression<'_>) -> bool {
    let Expression::NumericLiteral(n) = unwrap_parens(expr) else {
        return false;
    };
    let v = n.value;
    v.is_finite() && v.fract() == 0.0 && (200.0..=599.0).contains(&v)
}

fn is_hoistable_stateless_receiver(
    call: &CallExpression<'_>,
    ne: &NewExpression<'_>,
    method: &str,
    enable_web_jsg: bool,
    scope: &ScopeStack<'_>,
    top_decls: &FxHashSet<&str>,
) -> bool {
    match unwrap_parens(&ne.callee) {
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if scope.is_shadowed(name) || top_decls.contains(name) {
                return false;
            }
            match name {
                "TextEncoder" => {
                    ne.arguments.is_empty() && matches!(method, "encode" | "encodeInto")
                }
                "TextDecoder" if enable_web_jsg => {
                    if method != "decode"
                        || ne.arguments.len() > 2
                        || !is_stateless_decode_call(call)
                    {
                        return false;
                    }
                    if let Some(arg0) = ne.arguments.first() {
                        let Some(Expression::StringLiteral(lbl)) =
                            arg0.as_expression().map(unwrap_parens)
                        else {
                            return false;
                        };
                        if !lbl.value.as_str().is_some_and(is_safe_text_decoder_label) {
                            return false;
                        }
                    }
                    if let Some(arg1) = ne.arguments.get(1) {
                        if !arg1
                            .as_expression()
                            .is_some_and(is_safe_text_decoder_ctor_options)
                        {
                            return false;
                        }
                    }
                    true
                }
                "RegExp" => {
                    if method != "test" || ne.arguments.is_empty() || ne.arguments.len() > 2 {
                        return false;
                    }
                    let Some(Expression::StringLiteral(_)) =
                        ne.arguments[0].as_expression().map(unwrap_parens)
                    else {
                        return false;
                    };
                    if let Some(flag_arg) = ne.arguments.get(1) {
                        let Some(Expression::StringLiteral(fl)) =
                            flag_arg.as_expression().map(unwrap_parens)
                        else {
                            return false;
                        };
                        let Some(flags) = fl.value.as_str() else {
                            return false;
                        };
                        // Reject stateful `g` / `y` flags (`lastIndex` mutates on `.test()`!)
                        if flags.contains('g') || flags.contains('y') {
                            return false;
                        }
                    }
                    true
                }
                _ => false,
            }
        }
        Expression::StaticMemberExpression(me) => {
            if let Expression::Identifier(ns) = unwrap_parens(&me.object) {
                if ns.name.as_str() == "Intl"
                    && !scope.is_shadowed("Intl")
                    && !top_decls.contains("Intl")
                    && matches!(me.property.name.as_str(), "NumberFormat" | "DateTimeFormat")
                    && method == "format"
                    && ne
                        .arguments
                        .iter()
                        .all(|a| a.as_expression().is_some_and(is_const_literal_arg))
                {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

struct LicmVisitor<'a, 't> {
    source: &'a str,
    prefix: String,
    top_decls: &'t FxHashSet<&'a str>,
    enable_web_jsg: bool,
    scope: ScopeStack<'a>,
    depth: usize,
    hoisted_by_expr: FxHashMap<String, String>,
    hoisted_decls: Vec<(String, String)>,
    edits: Vec<TextEdit>,
    hoisted_sites: usize,
}

impl<'a> LicmVisitor<'a, '_> {
    fn intern_hoisted(&mut self, expr_src: String) -> String {
        if let Some(existing) = self.hoisted_by_expr.get(&expr_src) {
            existing.clone()
        } else {
            let name = format!("{}{}", self.prefix, self.hoisted_decls.len());
            self.hoisted_by_expr.insert(expr_src.clone(), name.clone());
            self.hoisted_decls.push((name.clone(), expr_src));
            name
        }
    }

    /// Attempts to build a hoisted `ResponseInit` literal with `new Headers(...)` when all
    /// properties of `init_obj` are constant, safe, and include a `headers` entry.
    fn try_build_const_response_init(&self, init_obj: &ObjectExpression<'a>) -> Option<String> {
        let mut has_headers = false;
        let mut seen_keys = FxHashSet::default();
        let mut parts: Vec<String> = Vec::with_capacity(init_obj.properties.len());

        for prop in &init_obj.properties {
            let ObjectPropertyKind::ObjectProperty(op) = prop else {
                return None;
            };
            let key = static_prop_key_name(&op.key)?;
            if !seen_keys.insert(key) {
                return None;
            }
            let val = unwrap_parens(&op.value);
            match key {
                "status" => {
                    if !is_valid_http_status(val) {
                        return None;
                    }
                    let sp = val.span();
                    parts.push(format!(
                        "status:{}",
                        self.source[sp.start as usize..sp.end as usize].trim()
                    ));
                }
                "statusText" => {
                    let Expression::StringLiteral(s) = val else {
                        return None;
                    };
                    if !s.value.as_str().is_some_and(is_valid_http_header_value) {
                        return None;
                    }
                    let sp = val.span();
                    parts.push(format!(
                        "statusText:{}",
                        self.source[sp.start as usize..sp.end as usize].trim()
                    ));
                }
                "headers" => {
                    has_headers = true;
                    match val {
                        Expression::ObjectExpression(h_obj) => {
                            if !is_valid_const_headers_object(h_obj) {
                                return None;
                            }
                            let sp = h_obj.span;
                            let obj_src = self.source[sp.start as usize..sp.end as usize].trim();
                            parts.push(format!("headers:new Headers({obj_src})"));
                        }
                        Expression::NewExpression(_)
                            if is_valid_const_new_headers(val, &self.scope, self.top_decls) =>
                        {
                            let sp = val.span();
                            let h_src = self.source[sp.start as usize..sp.end as usize].trim();
                            parts.push(format!("headers:{h_src}"));
                        }
                        _ => return None,
                    }
                }
                _ => return None,
            }
        }

        if !has_headers {
            return None;
        }
        Some(format!("{{{}}}", parts.join(",")))
    }
}

impl<'a> Visit<'a> for LicmVisitor<'a, '_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.depth > 0 && !call.optional {
            if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
                if !me.optional {
                    if let Expression::NewExpression(ne) = unwrap_parens(&me.object) {
                        if is_hoistable_stateless_receiver(
                            call,
                            ne,
                            me.property.name.as_str(),
                            self.enable_web_jsg,
                            &self.scope,
                            self.top_decls,
                        ) {
                            let sp = ne.span;
                            let expr_src = self.source[sp.start as usize..sp.end as usize]
                                .trim()
                                .to_string();
                            let var_name = self.intern_hoisted(expr_src);
                            self.edits.push(TextEdit::new(
                                me.object.span().start as usize,
                                me.object.span().end as usize,
                                var_name,
                            ));
                            self.hoisted_sites += 1;
                            // Still walk call arguments for nested hoistable expressions
                            for arg in &call.arguments {
                                self.visit_argument(arg);
                            }
                            return;
                        }
                    }
                }
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, ne: &NewExpression<'a>) {
        if self.depth > 0
            && self.enable_web_jsg
            && ne.arguments.len() == 2
            && !self.scope.is_shadowed("Response")
            && !self.top_decls.contains("Response")
            && !self.scope.is_shadowed("Headers")
            && !self.top_decls.contains("Headers")
        {
            if let Expression::Identifier(id) = unwrap_parens(&ne.callee) {
                if id.name.as_str() == "Response" {
                    if let Some(Expression::ObjectExpression(init_obj)) =
                        ne.arguments[1].as_expression().map(unwrap_parens)
                    {
                        // Sub-case 1: entire constant `ResponseInit` with `headers` -> hoist as
                        // `{status:...,headers:new Headers({...})}` to hit C++ `Headers::clone()`.
                        if let Some(hoisted_init_src) = self.try_build_const_response_init(init_obj)
                        {
                            let var_name = self.intern_hoisted(hoisted_init_src);
                            self.edits.push(TextEdit::new(
                                init_obj.span.start as usize,
                                init_obj.span.end as usize,
                                var_name,
                            ));
                            self.hoisted_sites += 1;
                            // Walk body argument only (init_obj has been replaced in full).
                            self.visit_argument(&ne.arguments[0]);
                            return;
                        }

                        // Sub-case 2: dynamic `ResponseInit` (e.g. dynamic `status: st`) with a
                        // read-only constant `headers: new Headers({...})` property.
                        let has_spread = init_obj
                            .properties
                            .iter()
                            .any(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_)));
                        if !has_spread {
                            let mut headers_idx = None;
                            let mut headers_count = 0usize;
                            for (idx, prop) in init_obj.properties.iter().enumerate() {
                                if let ObjectPropertyKind::ObjectProperty(op) = prop {
                                    if static_prop_key_name(&op.key) == Some("headers") {
                                        headers_count += 1;
                                        if is_valid_const_new_headers(
                                            &op.value,
                                            &self.scope,
                                            self.top_decls,
                                        ) {
                                            headers_idx = Some(idx);
                                        }
                                    }
                                }
                            }
                            if headers_count == 1 {
                                if let Some(h_idx) = headers_idx {
                                    if let ObjectPropertyKind::ObjectProperty(op) =
                                        &init_obj.properties[h_idx]
                                    {
                                        let h_sp = op.value.span();
                                        let h_src = self.source
                                            [h_sp.start as usize..h_sp.end as usize]
                                            .trim()
                                            .to_string();
                                        let var_name = self.intern_hoisted(h_src);
                                        self.edits.push(TextEdit::new(
                                            h_sp.start as usize,
                                            h_sp.end as usize,
                                            var_name,
                                        ));
                                        self.hoisted_sites += 1;
                                        self.visit_argument(&ne.arguments[0]);
                                        for (idx, prop) in init_obj.properties.iter().enumerate() {
                                            if idx != h_idx {
                                                self.visit_object_property_kind(prop);
                                            }
                                        }
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        walk::walk_new_expression(self, ne);
    }

    fn visit_try_statement(&mut self, ts: &TryStatement<'a>) {
        if self.enable_web_jsg
            && ts.finalizer.is_none()
            && !self.scope.is_shadowed("URL")
            && !self.top_decls.contains("URL")
            && ts.block.body.len() == 2
        {
            if let (
                Statement::ExpressionStatement(es),
                Statement::ReturnStatement(ret_true),
                Some(catch),
            ) = (&ts.block.body[0], &ts.block.body[1], &ts.handler)
            {
                let is_ret_true = ret_true
                    .argument
                    .as_ref()
                    .is_some_and(|e| matches!(unwrap_parens(e), Expression::BooleanLiteral(b) if b.value));
                let is_ret_false = catch.body.body.len() == 1
                    && matches!(
                        &catch.body.body[0],
                        Statement::ReturnStatement(ret_false)
                            if ret_false.argument.as_ref().is_some_and(|e| matches!(unwrap_parens(e), Expression::BooleanLiteral(b) if !b.value))
                    );
                if is_ret_true && is_ret_false {
                    if let Expression::NewExpression(ne) = unwrap_parens(&es.expression) {
                        if let Expression::Identifier(callee) = unwrap_parens(&ne.callee) {
                            if callee.name.as_str() == "URL"
                                && (1..=2).contains(&ne.arguments.len())
                            {
                                let arg0 = ne.arguments[0]
                                    .as_expression()
                                    .map(unwrap_parens)
                                    .and_then(|e| match e {
                                        Expression::Identifier(id) => Some(id.name.as_str()),
                                        _ => None,
                                    });
                                let arg1 = match ne.arguments.get(1) {
                                    None => Some(None),
                                    Some(a) => a
                                        .as_expression()
                                        .map(unwrap_parens)
                                        .and_then(|e| match e {
                                            Expression::Identifier(id) => {
                                                Some(Some(id.name.as_str()))
                                            }
                                            _ => None,
                                        }),
                                };
                                if let (Some(u_ident), Some(b_opt)) = (arg0, arg1) {
                                    let orig_try =
                                        &self.source[ts.span.start as usize..ts.span.end as usize];
                                    let replacement = match b_opt {
                                        None => format!(
                                            "{{if(typeof {u_ident}===\"string\")return URL.canParse({u_ident});{orig_try}}}"
                                        ),
                                        Some(b_ident) => format!(
                                            "{{if(typeof {u_ident}===\"string\"&&(typeof {b_ident}===\"string\"||{b_ident}===undefined))return URL.canParse({u_ident},{b_ident});{orig_try}}}"
                                        ),
                                    };
                                    self.edits.push(TextEdit::new(
                                        ts.span.start as usize,
                                        ts.span.end as usize,
                                        replacement,
                                    ));
                                    self.hoisted_sites += 1;
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
        walk::walk_try_statement(self, ts);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.depth += 1;
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), is_licm_tracked_global);
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.depth += 1;
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        self.depth += 1;
        let mark = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        self.depth += 1;
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        self.depth += 1;
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
        self.depth -= 1;
    }

    fn visit_while_statement(&mut self, stmt: &oxc_ast::ast::WhileStatement<'a>) {
        self.depth += 1;
        walk::walk_while_statement(self, stmt);
        self.depth -= 1;
    }

    fn visit_do_while_statement(&mut self, stmt: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.depth += 1;
        walk::walk_do_while_statement(self, stmt);
        self.depth -= 1;
    }
}
