use alloyc_air::{OptimizePreset, TargetProfile, GENERIC_ES_ANY};
use alloyc_mir::{
    analyze_binding_in_stmts, pick_safe_prefix, push_binding_names_filtered, unwrap_parens,
    AccessKey, EscapeOptions, ScopeStack, TextEdit,
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingPattern, CallExpression, Declaration, Expression,
    ForStatementInit, ForStatementLeft, Function, NewExpression, ObjectExpression,
    ObjectPropertyKind, Program, PropertyKey, Statement, TryStatement, UnaryOperator,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_regular_expression::{ConstructorParser, Options as RegexOptions};
use oxc_span::{GetSpan, Span};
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
    run_licm_mapped(program, source, target, &mut Default::default())
}

pub(crate) fn run_licm_mapped(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
    origins: &mut crate::sourcemap::EditOrigins,
) -> LicmOutput {
    let enable_web_jsg =
        target.prefer_native_web_fast_paths && target.omit_transfer_feature_check;
    let allow_url_helpers = enable_web_jsg && target.optimize != OptimizePreset::Size;
    let allow_split_first = target.optimize != OptimizePreset::Size;
    let prefer_buffer_byte_length = target.prefer_buffer_byte_length;
    // Fast-path O(1) bailout when none of the hoistable constructors / Web JSG triggers exist.
    let has_base_trigger = source.contains("TextEncoder")
        || source.contains("RegExp")
        || source.contains("Intl")
        || source.contains("Set")
        || source.contains("Map")
        || source.contains("=>")
        || (allow_split_first && source.contains(".split("));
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
        allow_url_helpers,
        allow_split_first,
        prefer_buffer_byte_length,
        scope: ScopeStack::new(),
        depth: 0,
        in_try: 0,
        hoisted_by_expr: FxHashMap::default(),
        insert_at: alloyc_mir::compute_hoist_insert_pos(program),
        decl_block: String::new(),
        origins,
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

    if !visitor.decl_block.is_empty() {
        visitor.edits.push(TextEdit::insert(visitor.insert_at, visitor.decl_block));
    }

    LicmOutput {
        edits: visitor.edits,
        hoisted_sites: visitor.hoisted_sites,
    }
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
            Statement::ExportDeclaration(ed) => match &ed.declaration {
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        collect_binding_str(&d.id, &mut out);
                    }
                }
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        out.insert(id.name.as_str());
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        out.insert(id.name.as_str());
                    }
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(ed) => match &ed.declaration {
                oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        out.insert(id.name.as_str());
                    }
                }
                oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        out.insert(id.name.as_str());
                    }
                }
                _ => {}
            },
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
        "TextEncoder"
            | "TextDecoder"
            | "RegExp"
            | "Intl"
            | "Set"
            | "Map"
            | "Response"
            | "Headers"
            | "URL"
            | "undefined"
    )
}

fn push_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    push_binding_names_filtered(pat, scope, &is_licm_tracked_global);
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
            Statement::ExportDeclaration(ed) => match &ed.declaration {
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, scope);
                    }
                }
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        scope.push_if(id.name.as_str(), is_licm_tracked_global);
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        scope.push_if(id.name.as_str(), is_licm_tracked_global);
                    }
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(ed) => match &ed.declaration {
                oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        scope.push_if(id.name.as_str(), is_licm_tracked_global);
                    }
                }
                oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        scope.push_if(id.name.as_str(), is_licm_tracked_global);
                    }
                }
                _ => {}
            },
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                scope.push_if(sp.local.name.as_str(), is_licm_tracked_global);
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                scope.push_if(d.local.name.as_str(), is_licm_tracked_global);
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(
                                n,
                            ) => {
                                scope.push_if(n.local.name.as_str(), is_licm_tracked_global);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// R12-6: Validate that `flags` contains only valid, unique, stateless JS RegExp flags
/// (no `g`/`y`, no duplicates, no invalid letters, no `u`+`v` conflict).
fn is_valid_stateless_regexp_flags(flags: &str) -> bool {
    let mut seen: u8 = 0;
    for b in flags.bytes() {
        let bit = match b {
            b'd' => 1 << 0,
            b'i' => 1 << 1,
            b'm' => 1 << 2,
            b's' => 1 << 3,
            b'u' => 1 << 4,
            b'v' => 1 << 5,
            _ => return false, // Rejects `g`, `y`, and any invalid flag like `z`
        };
        if (seen & bit) != 0 {
            return false; // Duplicate flag -> SyntaxError in JS
        }
        seen |= bit;
    }
    // `u` and `v` flags are mutually exclusive -> SyntaxError in JS
    !((seen & (1 << 4)) != 0 && (seen & (1 << 5)) != 0)
}

/// R12-6: Validate `new RegExp(patternLit, flagsLit?)` syntax using `oxc_regular_expression`
/// so hoisting to module top-level can NEVER throw `SyntaxError` on module import.
fn is_valid_stateless_regexp_ctor(ne: &NewExpression<'_>, source: &str) -> bool {
    if ne.arguments.is_empty() || ne.arguments.len() > 2 {
        return false;
    }
    let Some(Expression::StringLiteral(pat_lit)) =
        ne.arguments[0].as_expression().map(unwrap_parens)
    else {
        return false;
    };
    if pat_lit.value.as_str().is_none() {
        return false;
    }
    let pat_src = &source[pat_lit.span.start as usize..pat_lit.span.end as usize];

    let flags_src = if let Some(flag_arg) = ne.arguments.get(1) {
        let Some(Expression::StringLiteral(fl_lit)) =
            flag_arg.as_expression().map(unwrap_parens)
        else {
            return false;
        };
        let Some(flags) = fl_lit.value.as_str() else {
            return false;
        };
        if !is_valid_stateless_regexp_flags(flags) {
            return false;
        }
        Some(&source[fl_lit.span.start as usize..fl_lit.span.end as usize])
    } else {
        None
    };

    let alloc = Allocator::default();
    ConstructorParser::new(&alloc, pat_src, flags_src, RegexOptions::default())
        .parse()
        .is_ok()
}

/// R12-7: Strict BCP-47 base locale tag validation (`lang[-Script][-Region]`, ASCII-only).
/// Rejects malformed tags, Unicode extensions, private tags, or anything that could throw
/// `RangeError` in `new Intl.NumberFormat(locale)` / `new Intl.DateTimeFormat(locale)`.
fn is_valid_bcp47_locale(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let Some(lang) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let Some(second) = parts.next() else {
        return true;
    };
    let is_script = second.len() == 4 && second.bytes().all(|b| b.is_ascii_alphabetic());
    let is_region = |s: &str| {
        (s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic()))
            || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
    };
    if is_script {
        match parts.next() {
            None => true,
            Some(third) => is_region(third) && parts.next().is_none(),
        }
    } else {
        is_region(second) && parts.next().is_none()
    }
}

fn is_unshadowed_undefined(expr: &Expression<'_>, scope: &ScopeStack<'_>) -> bool {
    matches!(
        unwrap_parens(expr),
        Expression::Identifier(id) if id.name.as_str() == "undefined" && !scope.is_shadowed("undefined")
    )
}

fn extract_const_uint_in_range(expr: &Expression<'_>, min: u64, max: u64) -> Option<u64> {
    let Expression::NumericLiteral(n) = unwrap_parens(expr) else {
        return None;
    };
    let v = n.value;
    if v.is_finite() && v.fract() == 0.0 && v >= min as f64 && v <= max as f64 {
        Some(v as u64)
    } else {
        None
    }
}

fn extract_const_str<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

fn is_valid_intl_number_format_options(obj: &ObjectExpression<'_>) -> bool {
    let mut seen = FxHashSet::default();
    let mut style: Option<&str> = None;
    let mut has_currency = false;
    let mut min_frac: Option<u64> = None;
    let mut max_frac: Option<u64> = None;

    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            return false;
        };
        let Some(key) = static_prop_key_name(&op.key) else {
            return false;
        };
        if !seen.insert(key) {
            return false;
        }
        let val = unwrap_parens(&op.value);
        match key {
            "localeMatcher" => {
                if !matches!(extract_const_str(val), Some("lookup" | "best fit")) {
                    return false;
                }
            }
            "style" => {
                let Some(s) = extract_const_str(val) else {
                    return false;
                };
                if !matches!(s, "decimal" | "percent" | "currency") {
                    return false;
                }
                style = Some(s);
            }
            "currency" => {
                let Some(c) = extract_const_str(val) else {
                    return false;
                };
                if !matches!(
                    c,
                    "USD"
                        | "EUR"
                        | "GBP"
                        | "JPY"
                        | "CAD"
                        | "AUD"
                        | "CHF"
                        | "CNY"
                        | "INR"
                        | "BRL"
                        | "MXN"
                        | "KRW"
                        | "SEK"
                        | "NOK"
                        | "DKK"
                        | "NZD"
                        | "SGD"
                        | "HKD"
                ) {
                    return false;
                }
                has_currency = true;
            }
            "currencyDisplay" => {
                if !matches!(
                    extract_const_str(val),
                    Some("symbol" | "narrowSymbol" | "code" | "name")
                ) {
                    return false;
                }
            }
            "useGrouping" => {
                if !matches!(val, Expression::BooleanLiteral(_)) {
                    return false;
                }
            }
            "minimumIntegerDigits" => {
                if extract_const_uint_in_range(val, 1, 21).is_none() {
                    return false;
                }
            }
            "minimumFractionDigits" => {
                let Some(v) = extract_const_uint_in_range(val, 0, 20) else {
                    return false;
                };
                min_frac = Some(v);
            }
            "maximumFractionDigits" => {
                let Some(v) = extract_const_uint_in_range(val, 0, 20) else {
                    return false;
                };
                max_frac = Some(v);
            }
            "signDisplay" => {
                if !matches!(
                    extract_const_str(val),
                    Some("auto" | "never" | "always" | "exceptZero")
                ) {
                    return false;
                }
            }
            "notation" => {
                if !matches!(
                    extract_const_str(val),
                    Some("standard" | "scientific" | "engineering" | "compact")
                ) {
                    return false;
                }
            }
            "compactDisplay" => {
                if !matches!(extract_const_str(val), Some("short" | "long")) {
                    return false;
                }
            }
            _ => return false,
        }
    }

    if style == Some("currency") && !has_currency {
        return false;
    }
    if let (Some(mn), Some(mx)) = (min_frac, max_frac)
        && mn > mx {
            return false;
        }
    true
}

fn is_valid_intl_datetime_format_options(obj: &ObjectExpression<'_>) -> bool {
    let mut seen = FxHashSet::default();
    let mut has_style = false;
    let mut has_component = false;

    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            return false;
        };
        let Some(key) = static_prop_key_name(&op.key) else {
            return false;
        };
        if !seen.insert(key) {
            return false;
        }
        let val = unwrap_parens(&op.value);
        match key {
            "localeMatcher" => {
                if !matches!(extract_const_str(val), Some("lookup" | "best fit")) {
                    return false;
                }
            }
            "timeZone" => {
                if extract_const_str(val) != Some("UTC") {
                    return false;
                }
            }
            "hour12" => {
                if !matches!(val, Expression::BooleanLiteral(_)) {
                    return false;
                }
            }
            "dateStyle" | "timeStyle" => {
                if !matches!(
                    extract_const_str(val),
                    Some("full" | "long" | "medium" | "short")
                ) {
                    return false;
                }
                has_style = true;
            }
            "weekday" | "era" => {
                if !matches!(extract_const_str(val), Some("long" | "short" | "narrow")) {
                    return false;
                }
                has_component = true;
            }
            "year" | "day" | "hour" | "minute" | "second" => {
                if !matches!(extract_const_str(val), Some("numeric" | "2-digit")) {
                    return false;
                }
                has_component = true;
            }
            "month" => {
                if !matches!(
                    extract_const_str(val),
                    Some("numeric" | "2-digit" | "long" | "short" | "narrow")
                ) {
                    return false;
                }
                has_component = true;
            }
            "timeZoneName" => {
                if !matches!(extract_const_str(val), Some("short" | "long")) {
                    return false;
                }
                has_component = true;
            }
            _ => return false,
        }
    }

    // ECMA-402 forbids combining dateStyle/timeStyle with component options (throws TypeError).
    !(has_style && has_component)
}

fn is_valid_intl_ctor(
    ne: &NewExpression<'_>,
    ctor_name: &str,
    scope: &ScopeStack<'_>,
) -> bool {
    if ne.arguments.len() > 2 {
        return false;
    }
    if let Some(arg0) = ne.arguments.first() {
        let Some(expr0) = arg0.as_expression() else {
            return false;
        };
        if !is_unshadowed_undefined(expr0, scope) {
            let Some(locale) = extract_const_str(expr0) else {
                return false;
            };
            if !is_valid_bcp47_locale(locale) {
                return false;
            }
        }
    }
    if let Some(arg1) = ne.arguments.get(1) {
        let Some(expr1) = arg1.as_expression() else {
            return false;
        };
        if !is_unshadowed_undefined(expr1, scope) {
            let Expression::ObjectExpression(obj) = unwrap_parens(expr1) else {
                return false;
            };
            let ok = match ctor_name {
                "NumberFormat" => is_valid_intl_number_format_options(obj),
                "DateTimeFormat" => is_valid_intl_datetime_format_options(obj),
                _ => false,
            };
            if !ok {
                return false;
            }
        }
    }
    true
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

/// Returns true iff `arrow` has an expression body with simple params and ZERO free
/// identifier references (not even globals) and ZERO `this`/`super`/`arguments`/`new.target`.
/// Guaranteeing zero free identifiers makes hoisting to module scope 100% immune to
/// local/global shadowing and TDZ hazards.
fn is_strictly_param_closed_arrow(arrow: &ArrowFunctionExpression<'_>) -> bool {
    if arrow.r#async || arrow.params.rest.is_some() {
        return false;
    }
    let Some(body_expr) = arrow.body.as_expression() else {
        return false;
    };
    let mut params = FxHashSet::default();
    for p in &arrow.params.items {
        let BindingPattern::BindingIdentifier(id) = &p.pattern else {
            return false;
        };
        params.insert(id.name.as_str());
    }
    struct ParamOnlyCheck<'a> {
        params: FxHashSet<&'a str>,
        ok: bool,
    }
    impl<'a> Visit<'a> for ParamOnlyCheck<'a> {
        fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
            self.ok = false;
        }
        fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
            self.ok = false;
        }
        fn visit_private_identifier(&mut self, _: &oxc_ast::ast::PrivateIdentifier<'a>) {
            self.ok = false;
        }
        fn visit_private_field_expression(
            &mut self,
            _: &oxc_ast::ast::PrivateFieldExpression<'a>,
        ) {
            self.ok = false;
        }
        fn visit_private_in_expression(&mut self, _: &oxc_ast::ast::PrivateInExpression<'a>) {
            self.ok = false;
        }
        fn visit_expression(&mut self, expr: &Expression<'a>) {
            if matches!(expr, Expression::NewTarget(_) | Expression::ImportMeta(_)) {
                self.ok = false;
                return;
            }
            walk::walk_expression(self, expr);
        }
        fn visit_function(&mut self, _: &Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
            self.ok = false;
        }
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {
            self.ok = false;
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if !self.params.contains(id.name.as_str()) {
                self.ok = false;
            }
        }
    }
    let mut check = ParamOnlyCheck { params, ok: true };
    check.visit_expression(body_expr);
    check.ok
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

fn is_const_prim_literal(expr: &Expression<'_>, scope: &ScopeStack<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::NumericLiteral(n) => n.value.is_finite(),
        Expression::Identifier(id) => {
            id.name.as_str() == "undefined" && !scope.is_shadowed("undefined")
        }
        Expression::UnaryExpression(u) => {
            matches!(
                u.operator,
                UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus
            ) && matches!(
                unwrap_parens(&u.argument),
                Expression::NumericLiteral(n) if n.value.is_finite()
            )
        }
        _ => false,
    }
}

fn is_valid_const_set_ctor(ne: &NewExpression<'_>, scope: &ScopeStack<'_>) -> bool {
    if ne.arguments.len() != 1 {
        return false;
    }
    let Some(Expression::ArrayExpression(arr)) = ne.arguments[0].as_expression().map(unwrap_parens)
    else {
        return false;
    };
    !arr.elements.is_empty()
        && arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_some_and(|e| is_const_prim_literal(e, scope)))
}

fn is_valid_const_map_ctor(ne: &NewExpression<'_>, scope: &ScopeStack<'_>) -> bool {
    if ne.arguments.len() != 1 {
        return false;
    }
    let Some(Expression::ArrayExpression(arr)) = ne.arguments[0].as_expression().map(unwrap_parens)
    else {
        return false;
    };
    !arr.elements.is_empty()
        && arr.elements.iter().all(|el| {
            let Some(Expression::ArrayExpression(pair)) = el.as_expression().map(unwrap_parens)
            else {
                return false;
            };
            pair.elements.len() == 2
                && pair.elements[0]
                    .as_expression()
                    .is_some_and(|e| is_const_prim_literal(e, scope))
                && pair.elements[1]
                    .as_expression()
                    .is_some_and(|e| is_const_prim_literal(e, scope))
        })
}

/// WHATWG-exact zero-alloc fast path for `new URL(u).pathname`.
/// Handles normalized ASCII `http(s)://domain/path` URLs in ~77 ns on workerd (6.1x faster
/// than `new URL()`) and falls back to `new URL(u).pathname` on ports, IPv4/IPv6, userinfo,
/// percent-escapes, dot-segments, non-ASCII, invalid hostnames, or non-string inputs.
const URL_PATHNAME_HELPER_EXPR: &str = "((u)=>{if(typeof u===\"string\"){const i=u.startsWith(\"https://\")?8:u.startsWith(\"http://\")?7:-1;if(i>0){const n=u.length;let s=-1,e=n,ok=1,prev=0;for(let j=i;j<n;j++){const c=u.charCodeAt(j);if(s<0){if(c===47){s=j;break;}if(c===63||c===35){e=j;break;}const a=(c>=65&&c<=90)||(c>=97&&c<=122),d=c>=48&&c<=57;if(!(a||d||c===45||c===46)||(j===i&&!a)||(c===46&&prev===46)||(c===45&&prev===45)){ok=0;break;}prev=c;}else break;}if(ok){const hEnd=s<0?e:s;const lc=hEnd>i?u.charCodeAt(hEnd-1):0;if(hEnd>i&&((lc>=65&&lc<=90)||(lc>=97&&lc<=122))){if(s<0)return \"/\";for(let j=s;j<n;j++){const c=u.charCodeAt(j);if(c===63||c===35){e=j;break;}if(c<=32||c>=127||c===34||c===37||c===60||c===62||c===92||c===94||c===96||c===123||c===124||c===125){ok=0;break;}}if(ok){const p=u.slice(s,e);if(p.indexOf(\"/.\")<0)return p;}}}}}return new URL(u).pathname;})";

/// WHATWG-exact zero-alloc fast path for `new URL(u).searchParams.get(k)`.
/// Scans ASCII unencoded query strings in ~132 ns on workerd (6.5x faster than `new URL()`)
/// and falls back to `new URL(u).searchParams.get(k)` whenever `u`/`k` is non-string, host
/// is non-standard, or query/key contains `%`, `+`, `&`, `=`, or `#`.
const URL_QGET_HELPER_EXPR: &str = "((u,k)=>{if(typeof u===\"string\"&&typeof k===\"string\"&&k.indexOf(\"%\")<0&&k.indexOf(\"+\")<0&&k.indexOf(\"&\")<0&&k.indexOf(\"=\")<0&&k.indexOf(\"#\")<0){const i=u.startsWith(\"https://\")?8:u.startsWith(\"http://\")?7:-1;if(i>0){const n=u.length;let s=-1,q=-1,h=n,ok=1,prev=0;for(let j=i;j<n;j++){const c=u.charCodeAt(j);if(s<0){if(c===47){s=j;continue;}if(c===63){s=j;q=j;break;}if(c===35){s=j;h=j;break;}const a=(c>=65&&c<=90)||(c>=97&&c<=122),d=c>=48&&c<=57;if(!(a||d||c===45||c===46)||(j===i&&!a)||(c===46&&prev===46)||(c===45&&prev===45)){ok=0;break;}prev=c;}else{if(c===63){q=j;break;}if(c===35){h=j;break;}if(c<=31||c>=127){ok=0;break;}}}const hEnd=s<0?n:s;const lc=hEnd>i?u.charCodeAt(hEnd-1):0;if(ok&&hEnd>i&&((lc>=65&&lc<=90)||(lc>=97&&lc<=122))){if(q<0)return null;for(let j=q+1;j<n;j++){const c=u.charCodeAt(j);if(c===35){h=j;break;}if(c<=32||c>=127||c===34||c===37||c===39||c===43||c===60||c===62){ok=0;break;}}if(ok){const qs=u.slice(q+1,h);let p=0,ql=qs.length,kl=k.length;while(p<=ql){const amp=qs.indexOf(\"&\",p);const end=amp<0?ql:amp;if(end>p){const eq=qs.indexOf(\"=\",p);const kEnd=(eq<0||eq>end)?end:eq;if(kEnd-p===kl&&qs.startsWith(k,p))return (eq<0||eq>end)?\"\":qs.slice(eq+1,end);}if(amp<0)break;p=amp+1;}return null;}}}}return new URL(u).searchParams.get(k);})";

/// Try to lower `new Response(null, { status: 301|302|303|307|308, headers: { location: "http(s)://..." } })`
/// directly to `Response.redirect(location, status)` (1.68x faster on workerd JSG).
fn try_lower_response_redirect(
    ne: &NewExpression<'_>,
    init_obj: &oxc_ast::ast::ObjectExpression<'_>,
) -> Option<String> {
    if !matches!(
        ne.arguments[0].as_expression().map(unwrap_parens),
        Some(Expression::NullLiteral(_))
    ) {
        return None;
    }
    let mut status: Option<u16> = None;
    let mut location: Option<String> = None;
    for prop in &init_obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            return None;
        };
        let key = static_prop_key_name(&op.key)?;
        match key {
            "status" => {
                if status.is_some() {
                    return None;
                }
                let Expression::NumericLiteral(n) = unwrap_parens(&op.value) else {
                    return None;
                };
                let code = n.value as u16;
                if (code as f64) != n.value || !matches!(code, 301 | 302 | 303 | 307 | 308) {
                    return None;
                }
                status = Some(code);
            }
            "headers" => {
                if location.is_some() {
                    return None;
                }
                let Expression::ObjectExpression(hobj) = unwrap_parens(&op.value) else {
                    return None;
                };
                if hobj.properties.len() != 1 {
                    return None;
                }
                let ObjectPropertyKind::ObjectProperty(hop) = &hobj.properties[0] else {
                    return None;
                };
                if !static_prop_key_name(&hop.key)?.eq_ignore_ascii_case("location") {
                    return None;
                }
                let Expression::StringLiteral(sl) = unwrap_parens(&hop.value) else {
                    return None;
                };
                let loc = sl.value.as_str()?;
                if !(loc.starts_with("https://") || loc.starts_with("http://"))
                    || loc.len() <= 10
                    || !loc.bytes().all(|b| b > 32 && b < 127)
                {
                    return None;
                }
                let encoded = serde_json::to_string(loc).ok()?;
                location = Some(encoded);
            }
            _ => return None,
        }
    }
    let st = status?;
    let loc = location?;
    Some(format!("Response.redirect({loc},{st})"))
}

const SPLIT_FIRST_HELPER_EXPR: &str = "(s,d)=>{if(typeof s!==\"string\")return s.split(d)[0];const p=s.indexOf(d);return p<0?s:s.slice(0,p)}";

struct LicmVisitor<'a, 't> {
    source: &'a str,
    prefix: String,
    top_decls: &'t FxHashSet<&'a str>,
    enable_web_jsg: bool,
    allow_url_helpers: bool,
    allow_split_first: bool,
    prefer_buffer_byte_length: bool,
    scope: ScopeStack<'a>,
    depth: usize,
    in_try: usize,
    hoisted_by_expr: FxHashMap<String, String>,
    insert_at: usize,
    decl_block: String,
    origins: &'t mut crate::sourcemap::EditOrigins,
    edits: Vec<TextEdit>,
    hoisted_sites: usize,
}

impl<'a> LicmVisitor<'a, '_> {
    fn is_hoistable_stateless_receiver(
        &self,
        call: &CallExpression<'_>,
        ne: &NewExpression<'_>,
        method: &str,
    ) -> bool {
        match unwrap_parens(&ne.callee) {
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                if self.scope.is_shadowed(name) || self.top_decls.contains(name) {
                    return false;
                }
                match name {
                    "TextEncoder" => {
                        ne.arguments.is_empty() && matches!(method, "encode" | "encodeInto")
                    }
                    "TextDecoder" if self.enable_web_jsg => {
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
                        if let Some(arg1) = ne.arguments.get(1)
                            && !arg1
                                .as_expression()
                                .is_some_and(is_safe_text_decoder_ctor_options)
                        {
                            return false;
                        }
                        true
                    }
                    "RegExp" => method == "test" && is_valid_stateless_regexp_ctor(ne, self.source),
                    "Set" => method == "has" && is_valid_const_set_ctor(ne, &self.scope),
                    "Map" => {
                        matches!(method, "has" | "get") && is_valid_const_map_ctor(ne, &self.scope)
                    }
                    _ => false,
                }
            }
            Expression::StaticMemberExpression(me) => {
                // R12-7: Never hoist `Intl.*` out of a `try` block or with unvalidated locale/options!
                if self.in_try > 0 {
                    return false;
                }
                if let Expression::Identifier(ns) = unwrap_parens(&me.object) {
                    let ctor = me.property.name.as_str();
                    if ns.name.as_str() == "Intl"
                        && !self.scope.is_shadowed("Intl")
                        && !self.top_decls.contains("Intl")
                        && matches!(ctor, "NumberFormat" | "DateTimeFormat")
                        && method == "format"
                        && is_valid_intl_ctor(ne, ctor, &self.scope)
                    {
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn intern_hoisted(&mut self, expr: String, copies: &[(usize, Span)]) -> String {
        // A shared initializer has one executable definition. Keep the first
        // occurrence's origin, just as we keep its position in the pool.
        if let Some(existing) = self.hoisted_by_expr.get(&expr) {
            return existing.clone();
        }
        let name = format!("{}{}", self.prefix, self.hoisted_by_expr.len());
        if self.decl_block.is_empty() {
            self.decl_block.push('\n');
        }
        self.decl_block.push_str("const ");
        self.decl_block.push_str(&name);
        self.decl_block.push_str("=/* @__PURE__ */");
        if self.origins.enabled() {
            for &(offset, span) in copies {
                self.origins.copy(
                    (self.insert_at, self.insert_at),
                    self.decl_block.len() + offset,
                    span.start as usize..span.end as usize,
                );
            }
        }
        self.decl_block.push_str(&expr);
        self.decl_block.push_str(";\n");
        self.hoisted_by_expr.insert(expr, name.clone());
        name
    }

    fn intern_lazy_hoisted(&mut self, expr: String, copies: &[(usize, Span)]) -> String {
        // Lazy memoized top-level getter for heavy native objects like `Intl.*`:
        // avoids faulting in ~4.5 MiB of ICU locale data tables at cold boot when the
        // formatter is never called, while still caching a single instance across all
        // loop iterations and requests on first use.
        let key = format!("lazy:{expr}");
        if let Some(existing) = self.hoisted_by_expr.get(&key) {
            return format!("{existing}()");
        }
        let idx = self.hoisted_by_expr.len();
        let fn_name = format!("{}{idx}", self.prefix);
        let slot_name = format!("{}{idx}_", self.prefix);
        if self.decl_block.is_empty() {
            self.decl_block.push('\n');
        }
        self.decl_block.push_str("let ");
        self.decl_block.push_str(&slot_name);
        self.decl_block.push_str(";function ");
        self.decl_block.push_str(&fn_name);
        self.decl_block.push_str("(){return ");
        self.decl_block.push_str(&slot_name);
        self.decl_block.push_str("||=/* @__PURE__ */");
        if self.origins.enabled() {
            for &(offset, span) in copies {
                self.origins.copy(
                    (self.insert_at, self.insert_at),
                    self.decl_block.len() + offset,
                    span.start as usize..span.end as usize,
                );
            }
        }
        self.decl_block.push_str(&expr);
        self.decl_block.push_str(";}\n");
        self.hoisted_by_expr.insert(key, fn_name.clone());
        format!("{fn_name}()")
    }

    fn intern_lazy_span(&mut self, span: Span) -> String {
        let expr = self.source[span.start as usize..span.end as usize].trim();
        self.intern_lazy_hoisted(expr.to_owned(), &[(0, span)])
    }

    fn intern_span(&mut self, span: Span) -> String {
        let expr = self.source[span.start as usize..span.end as usize].trim();
        self.intern_hoisted(expr.to_owned(), &[(0, span)])
    }

    /// Hoist a constant ResponseInit. Only the literal header object is
    /// copied when we introduce a new Headers constructor around it.
    fn try_hoist_const_response_init(&mut self, init_obj: &ObjectExpression<'a>) -> Option<String> {
        let mut seen_keys = FxHashSet::default();
        let mut init = String::from("{");
        let mut copies = Vec::new();

        for prop in &init_obj.properties {
            let ObjectPropertyKind::ObjectProperty(op) = prop else {
                return None;
            };
            let key = static_prop_key_name(&op.key)?;
            if !seen_keys.insert(key) {
                return None;
            }
            let val = unwrap_parens(&op.value);
            let wrap_headers = match (key, val) {
                ("status", _) if is_valid_http_status(val) => false,
                ("statusText", Expression::StringLiteral(s))
                    if s.value.as_str().is_some_and(is_valid_http_header_value) => false,
                ("headers", Expression::ObjectExpression(obj))
                    if is_valid_const_headers_object(obj) => true,
                ("headers", Expression::NewExpression(_))
                    if is_valid_const_new_headers(val, &self.scope, self.top_decls) => false,
                _ => return None,
            };

            if seen_keys.len() > 1 {
                init.push(',');
            }
            if self.origins.enabled() && op.key.span().source_text(self.source) == key {
                copies.push((init.len(), op.key.span()));
            }
            init.push_str(key);
            init.push(':');
            if wrap_headers {
                init.push_str("new Headers(");
            }
            let span = val.span();
            if self.origins.enabled() {
                copies.push((init.len(), span));
            }
            init.push_str(span.source_text(self.source).trim());
            if wrap_headers {
                init.push(')');
            }
        }
        if !seen_keys.contains("headers") {
            return None;
        }
        init.push('}');
        Some(self.intern_hoisted(init, &copies))
    }

    /// Hoist local non-escaping, read-only `const s = new Set([constPrims...])` and
    /// `const m = new Map([[constPrim, constPrim], ...])` declarations inside functions/loops
    /// to module scope (deduplicated!).
    fn hoist_readonly_local_collections(&mut self, stmts: &[Statement<'a>]) {
        if self.depth == 0 || stmts.len() < 2 || stmts.len() > 256 {
            return;
        }
        for stmt in stmts {
            let Statement::VariableDeclaration(vd) = stmt else {
                continue;
            };
            if vd.kind == VariableDeclarationKind::Var {
                continue;
            }
            for decl in &vd.declarations {
                let BindingPattern::BindingIdentifier(id) = &decl.id else {
                    continue;
                };
                let Some(init) = &decl.init else {
                    continue;
                };
                let Expression::NewExpression(ne) = unwrap_parens(init) else {
                    continue;
                };
                let Expression::Identifier(ctor_id) = unwrap_parens(&ne.callee) else {
                    continue;
                };
                let ctor_name = ctor_id.name.as_str();
                if !matches!(ctor_name, "Set" | "Map")
                    || self.scope.is_shadowed(ctor_name)
                    || self.top_decls.contains(ctor_name)
                {
                    continue;
                }
                let ctor_ok = match ctor_name {
                    "Set" => is_valid_const_set_ctor(ne, &self.scope),
                    "Map" => is_valid_const_map_ctor(ne, &self.scope),
                    _ => false,
                };
                if !ctor_ok {
                    continue;
                }

                let report = analyze_binding_in_stmts(
                    id.name.as_str(),
                    stmts,
                    EscapeOptions {
                        forbid_closure_capture: false,
                        ignore_before: 0,
                    },
                );
                if report.escaped || report.mutated || !report.member_writes.is_empty() {
                    continue;
                }
                let reads_ok = report
                    .member_reads
                    .iter()
                    .all(|acc| matches!(&acc.key, AccessKey::Prop(p) if p == "size"));
                let methods_ok = report.method_calls.iter().all(|mc| match ctor_name {
                    "Set" => mc.method == "has",
                    "Map" => matches!(mc.method.as_str(), "has" | "get"),
                    _ => false,
                });
                let total_uses = report.member_reads.len() + report.method_calls.len();
                if !reads_ok || !methods_ok || total_uses == 0 {
                    continue;
                }

                let sp = init.span();
                let var_name = self.intern_span(sp);
                self.edits.push(TextEdit::new(
                    sp.start as usize,
                    sp.end as usize,
                    var_name,
                ));
                self.hoisted_sites += 1;
            }
        }
    }
}

impl<'a> Visit<'a> for LicmVisitor<'a, '_> {
    fn visit_program(&mut self, program: &Program<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&program.body, &mut self.scope);
        walk::walk_program(self, program);
        self.scope.pop_to(mark);
    }

    fn visit_expression(&mut self, expr: &Expression<'a>) {
        // Audit #17 R3 #5: new TextEncoder().encode(x).byteLength (or .length)
        // -> Buffer.byteLength(x, "utf8") on Node/Bun (9.0x V8 / 5.8x JSC) or hoisted
        // 4KB encodeInto scratch on web/workerd (1.40x V8, zero temp allocation).
        if self.depth > 0
            && let Expression::StaticMemberExpression(me) = expr
            && !me.optional
            && matches!(me.property.name.as_str(), "byteLength" | "length")
            && !self.scope.is_shadowed("TextEncoder")
            && !self.top_decls.contains("TextEncoder")
            && let Expression::CallExpression(call) = unwrap_parens(&me.object)
            && !call.optional
            && call.arguments.len() == 1
            && let Some(arg0) = call.arguments[0].as_expression()
            && let Expression::StaticMemberExpression(enc_me) = unwrap_parens(&call.callee)
            && !enc_me.optional
            && enc_me.property.name.as_str() == "encode"
            && let Expression::NewExpression(ne) = unwrap_parens(&enc_me.object)
            && ne.arguments.is_empty()
            && let Expression::Identifier(te_id) = unwrap_parens(&ne.callee)
            && te_id.name.as_str() == "TextEncoder"
        {
            let arg_sp = arg0.span();
            let arg_src = self.source[arg_sp.start as usize..arg_sp.end as usize].trim();
            if self.prefer_buffer_byte_length
                && !self.scope.is_shadowed("Buffer")
                && !self.top_decls.contains("Buffer")
            {
                let enc = self.intern_hoisted("new TextEncoder()".to_string(), &[]);
                let helper = self.intern_hoisted(
                    format!(
                        "s=>typeof s===\"string\"?Buffer.byteLength(s,\"utf8\"):{enc}.encode(s).byteLength"
                    ),
                    &[],
                );
                self.edits.push(TextEdit::new(
                    me.span.start as usize,
                    me.span.end as usize,
                    format!("{helper}({arg_src})"),
                ));
                self.hoisted_sites += 1;
                return;
            }
            if !self.scope.is_shadowed("Uint8Array") && !self.top_decls.contains("Uint8Array") {
                let enc = self.intern_hoisted("new TextEncoder()".to_string(), &[]);
                let tmp = self.intern_hoisted("new Uint8Array(4096)".to_string(), &[]);
                let helper = self.intern_hoisted(
                    format!(
                        "s=>typeof s===\"string\"&&s.length<=1365?{enc}.encodeInto(s,{tmp}).written:{enc}.encode(s).byteLength"
                    ),
                    &[],
                );
                self.edits.push(TextEdit::new(
                    me.span.start as usize,
                    me.span.end as usize,
                    format!("{helper}({arg_src})"),
                ));
                self.hoisted_sites += 1;
                return;
            }
        }

        // Audit #17 R3 #3: s.split(nonEmptyLit)[0] -> zero-alloc indexOf + slice
        // (33x V8 / 15x JSC; 591B -> 25B; guarded with typeof s === "string").
        if self.depth > 0
            && self.allow_split_first
            && let Expression::ComputedMemberExpression(cme) = expr
            && !cme.optional
            && let Expression::NumericLiteral(idx_lit) = unwrap_parens(&cme.expression)
            && idx_lit.value == 0.0
            && let Expression::CallExpression(call) = unwrap_parens(&cme.object)
            && !call.optional
            && call.arguments.len() == 1
            && let Some(sep_arg) = call.arguments[0].as_expression()
            && let Expression::StringLiteral(sep_lit) = unwrap_parens(sep_arg)
            && sep_lit.value.as_str().is_some_and(|s| !s.is_empty())
            && let Expression::StaticMemberExpression(sp_me) = unwrap_parens(&call.callee)
            && !sp_me.optional
            && sp_me.property.name.as_str() == "split"
        {
            let helper = self.intern_hoisted(SPLIT_FIRST_HELPER_EXPR.to_string(), &[]);
            let obj_sp = sp_me.object.span();
            let sep_sp = sep_lit.span;
            let obj_src = self.source[obj_sp.start as usize..obj_sp.end as usize].trim();
            let sep_src = &self.source[sep_sp.start as usize..sep_sp.end as usize];
            self.edits.push(TextEdit::new(
                cme.span.start as usize,
                cme.span.end as usize,
                format!("{helper}({obj_src},{sep_src})"),
            ));
            self.hoisted_sites += 1;
            return;
        }

        walk::walk_expression(self, expr);
    }

    fn visit_static_member_expression(
        &mut self,
        me: &oxc_ast::ast::StaticMemberExpression<'a>,
    ) {
        // Track 5 (workerd JSG): `new URL(u).pathname` -> zero-alloc WHATWG-exact helper (6.1x).
        if self.depth > 0
            && self.allow_url_helpers
            && !me.optional
            && me.property.name.as_str() == "pathname"
            && !self.scope.is_shadowed("URL")
            && !self.top_decls.contains("URL")
            && let Expression::NewExpression(ne) = unwrap_parens(&me.object)
            && ne.arguments.len() == 1
            && let Expression::Identifier(id) = unwrap_parens(&ne.callee)
            && id.name.as_str() == "URL"
            && let Some(arg0) = ne.arguments[0].as_expression()
        {
            let helper = self.intern_hoisted(URL_PATHNAME_HELPER_EXPR.to_string(), &[]);
            let arg_sp = arg0.span();
            let arg_src = self.source[arg_sp.start as usize..arg_sp.end as usize].trim();
            self.edits.push(TextEdit::new(
                me.span.start as usize,
                me.span.end as usize,
                format!("{helper}({arg_src})"),
            ));
            self.hoisted_sites += 1;
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.depth > 0 && !call.optional
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && !me.optional
        {
            // Track 5 (workerd JSG): `new URL(u).searchParams.get(k)` -> zero-alloc scanner (6.5x).
            if self.allow_url_helpers
                && me.property.name.as_str() == "get"
                && call.arguments.len() == 1
                && !self.scope.is_shadowed("URL")
                && !self.top_decls.contains("URL")
                && let Expression::StaticMemberExpression(sp_me) = unwrap_parens(&me.object)
                && !sp_me.optional
                && sp_me.property.name.as_str() == "searchParams"
                && let Expression::NewExpression(ne) = unwrap_parens(&sp_me.object)
                && ne.arguments.len() == 1
                && let Expression::Identifier(id) = unwrap_parens(&ne.callee)
                && id.name.as_str() == "URL"
                && let (Some(arg_u), Some(arg_k)) = (
                    ne.arguments[0].as_expression(),
                    call.arguments[0].as_expression(),
                )
            {
                let helper = self.intern_hoisted(URL_QGET_HELPER_EXPR.to_string(), &[]);
                let u_sp = arg_u.span();
                let k_sp = arg_k.span();
                let u_src = self.source[u_sp.start as usize..u_sp.end as usize].trim();
                let k_src = self.source[k_sp.start as usize..k_sp.end as usize].trim();
                self.edits.push(TextEdit::new(
                    call.span.start as usize,
                    call.span.end as usize,
                    format!("{helper}({u_src},{k_src})"),
                ));
                self.hoisted_sites += 1;
                return;
            }
            if let Expression::NewExpression(ne) = unwrap_parens(&me.object)
                && self.is_hoistable_stateless_receiver(call, ne, me.property.name.as_str())
            {
                let sp = ne.span;
                let is_intl = matches!(
                    unwrap_parens(&ne.callee),
                    Expression::StaticMemberExpression(callee_me)
                        if matches!(
                            unwrap_parens(&callee_me.object),
                            Expression::Identifier(ns) if ns.name.as_str() == "Intl"
                        )
                );
                let replacement = if is_intl {
                    self.intern_lazy_span(sp)
                } else {
                    self.intern_span(sp)
                };
                self.edits.push(TextEdit::new(
                    me.object.span().start as usize,
                    me.object.span().end as usize,
                    replacement,
                ));
                self.hoisted_sites += 1;
                // Still walk call arguments for nested hoistable expressions
                for arg in &call.arguments {
                    self.visit_argument(arg);
                }
                return;
            }
            // PureScript-inspired pure let-floating: hoist strictly param-closed inline arrow
            // callbacks (zero free identifiers at all — 100% immune to outer/global shadowing!)
            // passed to standard HOFs (`.sort`, `.map`, `.filter`, `.reduce`, `.some`, `.every`,
            // `.find`, `.findIndex`, `.flatMap`) where callback identity is never observable.
            let method = me.property.name.as_str();
            if matches!(
                method,
                "sort" | "map" | "filter" | "reduce" | "some" | "every" | "find" | "findIndex" | "flatMap"
            ) && !call.arguments.is_empty()
                && let Some(arg0) = call.arguments[0].as_expression()
                && let Expression::ArrowFunctionExpression(arrow) = unwrap_parens(arg0)
                && !arrow.r#async
                && (arrow.span.end - arrow.span.start) >= 12
                && (arrow.span.end - arrow.span.start) <= 128
                && is_strictly_param_closed_arrow(arrow)
            {
                let sp = arg0.span();
                let var_name = self.intern_span(sp);
                self.edits.push(TextEdit::new(
                    sp.start as usize,
                    sp.end as usize,
                    var_name,
                ));
                self.hoisted_sites += 1;
                // Walk receiver and remaining arguments (skip arg0 which was just replaced).
                self.visit_expression(&me.object);
                for arg in &call.arguments[1..] {
                    self.visit_argument(arg);
                }
                return;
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
            && let Expression::Identifier(id) = unwrap_parens(&ne.callee)
                && id.name.as_str() == "Response"
                    && let Some(Expression::ObjectExpression(init_obj)) =
                        ne.arguments[1].as_expression().map(unwrap_parens)
                    {
                        // Sub-case 0: `new Response(null, { status: 301..308, headers: { location: "https://..." } })`
                        // -> `Response.redirect(location, status)` (1.68x faster on workerd JSG).
                        if let Some(redirect_src) = try_lower_response_redirect(ne, init_obj) {
                            self.edits.push(TextEdit::new(
                                ne.span.start as usize,
                                ne.span.end as usize,
                                redirect_src,
                            ));
                            self.hoisted_sites += 1;
                            return;
                        }

                        // Sub-case 1: entire constant `ResponseInit` with `headers` -> hoist as
                        // `{status:...,headers:new Headers({...})}` to hit C++ `Headers::clone()`.
                        if let Some(var_name) = self.try_hoist_const_response_init(init_obj) {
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
                                if let ObjectPropertyKind::ObjectProperty(op) = prop
                                    && static_prop_key_name(&op.key) == Some("headers") {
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
                            if headers_count == 1
                                && let Some(h_idx) = headers_idx
                                    && let ObjectPropertyKind::ObjectProperty(op) =
                                        &init_obj.properties[h_idx]
                                    {
                                        let h_sp = op.value.span();
                                        let var_name = self.intern_span(h_sp);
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
        walk::walk_new_expression(self, ne);
    }

    fn visit_try_statement(&mut self, ts: &TryStatement<'a>) {
        if self.enable_web_jsg
            && ts.finalizer.is_none()
            && !self.scope.is_shadowed("URL")
            && !self.top_decls.contains("URL")
            && ts.block.body.len() == 2
            && let (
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
                if is_ret_true && is_ret_false
                    && let Expression::NewExpression(ne) = unwrap_parens(&es.expression)
                        && let Expression::Identifier(callee) = unwrap_parens(&ne.callee)
                            && callee.name.as_str() == "URL"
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
                                    // R12-8: Keep the `URL.canParse` fast-path INSIDE `try` so
                                    // TDZ `u` or undeclared `b` still throws inside `try` and
                                    // returns `false` instead of throwing uncaught ReferenceError!
                                    let replacement = match b_opt {
                                        None => format!(
                                            "try{{if(typeof {u_ident}===\"string\")return URL.canParse({u_ident});new URL({u_ident});return true;}}catch{{return false;}}"
                                        ),
                                        Some(b_ident) => format!(
                                            "try{{if(typeof {u_ident}===\"string\"&&(typeof {b_ident}===\"string\"||{b_ident}===undefined))return URL.canParse({u_ident},{b_ident});new URL({u_ident},{b_ident});return true;}}catch{{return false;}}"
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
        // R12-7: Track `in_try` inside `ts.block` so `Intl.*` is never hoisted out of a `try`.
        self.in_try += 1;
        self.visit_block_statement(&ts.block);
        self.in_try -= 1;
        if let Some(handler) = &ts.handler {
            self.visit_catch_clause(handler);
        }
        if let Some(finalizer) = &ts.finalizer {
            self.visit_block_statement(finalizer);
        }
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        // R12-9: Track catch-parameter bindings (e.g., `catch (URL)`, `catch (TextEncoder)`).
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_class(&mut self, cls: &oxc_ast::ast::Class<'a>) {
        let mark = self.scope.mark();
        if let Some(id) = &cls.id {
            self.scope.push_if(id.name.as_str(), is_licm_tracked_global);
        }
        walk::walk_class(self, cls);
        self.scope.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        let mark = self.scope.mark();
        for case in &stmt.cases {
            push_stmt_decls(&case.consequent, &mut self.scope);
        }
        walk::walk_switch_statement(self, stmt);
        self.scope.pop_to(mark);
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
        self.hoist_readonly_local_collections(&body.statements);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decls(&block.body, &mut self.scope);
        self.hoist_readonly_local_collections(&block.body);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sourcemap::{EditOffsetChain, EditOrigins};
    use alloyc_air::CLOUDFLARE_WORKERD_V8;
    use alloyc_mir::apply_text_edits;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    #[test]
    fn hoisted_headers_keep_the_first_initializer_origin() {
        let source = r#"import "π";
const unrelated = "GET, HEAD";
function reply(body, status) {
  new Response(body, { status: 200, headers: { /*α*/ "content-type": "text/markdown; charset=utf-8" } });
  new Response(body, { headers: {allow:"GET, HEAD"}, statusText: "Denied", status: 405 });
  new Response(body, { headers: {allow:"GET, HEAD"}, statusText: "Denied", status: 405 });
  return new Response(body, { status, headers: new Headers({vary:"Origin"}) });
}"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        let target = &CLOUDFLARE_WORKERD_V8;
        let mut origins = EditOrigins::new(true);
        let result = run_licm_mapped(&parsed.program, source, target, &mut origins);
        assert_eq!(result.hoisted_sites, 4);
        assert_eq!(result.edits, run_licm_pass_for_target(&parsed.program, source, target).edits);
        let output = apply_text_edits(source, &result.edits);
        assert_eq!(output.matches("new Headers(").count(), 3);

        let mut chain = EditOffsetChain::new();
        chain.record_with_origins(source, &result.edits, &mut origins);
        for text in ["text/markdown; charset=utf-8", "allow:\"GET, HEAD\"", "Denied", "405", "Origin"] {
            let old = source.find(text).unwrap();
            let new = output.find(text).unwrap();
            for i in 0..text.len() {
                assert_eq!(chain.map_to_original(new + i), old + i);
                assert_eq!(chain.map_verbatim_to_original(new + i), None);
            }
        }
        let wrapper = output.find("new Headers(").unwrap();
        assert_eq!(chain.map_verbatim_to_original(wrapper), None);
    }

    #[test]
    fn intl_formatters_hoist_lazily_without_eager_icu_init() {
        let source = r#"export function fmt(n) {
  return new Intl.NumberFormat("en").format(n) + "/" + new Intl.NumberFormat("en").format(n + 1);
}"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        let out = run_licm_pass(&parsed.program, source);
        assert_eq!(out.hoisted_sites, 2);
        let code = apply_text_edits(source, &out.edits);
        assert!(
            !code.contains("const __ak_lc0=/* @__PURE__ */new Intl.NumberFormat"),
            "Intl.NumberFormat must NOT be eagerly constructed at module top level:\n{code}"
        );
        assert!(
            code.contains("function __ak_lc0(){return __ak_lc0_||=/* @__PURE__ */new Intl.NumberFormat(\"en\");}"),
            "Intl.NumberFormat must hoist into a lazy memoized getter:\n{code}"
        );
        assert_eq!(
            code.matches("__ak_lc0().format(").count(),
            2,
            "both sites must share the single lazy memoized getter:\n{code}"
        );
    }
}
