use alloyc_air::{ObjectEntriesLoop, TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_mir::{pick_safe_prefix, push_binding_names_filtered, unwrap_parens, ScopeStack, TextEdit};
use oxc_ast::ast::{
    Argument, ArrowFunctionExpression, BinaryOperator, BindingPattern, CallExpression, Declaration,
    Expression, ForStatementInit, ForStatementLeft, Function, ObjectPropertyKind, Program,
    Statement, UnaryOperator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use std::fmt::Write;
use crate::sourcemap::EditOrigins;

#[derive(Debug)]
pub struct DeforestOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
}

/// Framework-agnostic deforestation / loop-fusion pass:
///   1. Array pipeline fusion: `.map()` / `.filter()` / `.flatMap()` chains ending in `.map()`,
///      `.filter()`, `.flatMap()`, `.reduce(fn, init)`, `.some()`, `.every()`, `.find()`,
///      `.findIndex()`, `.forEach()`, `.length`, `.slice(0, K)`, or (on V8 targets) `.join(sep)` —
///      plus standalone `.reduce(fn, init)`.
///   2. Zero-tuple `Object.entries(obj)` pipelines (`.filter(([k, v]) => ...).map(...)`, `.reduce`,
///      `.length`, `Object.fromEntries(Object.entries(obj)...)`), strictly obeying
///      `specs/ts_object_entries_fusion.spock` (`typeof o === "object" && o !== null` +
///      `Object.prototype.hasOwnProperty.call(o, k)`).
///   3. `Math.max(...xs)` / `Math.min(...xs)` and `Math.max(...xs.filter/map(...))` loop fusion
///      with exact `NaN`, `-0`/`+0`, and sparse-hole semantics.
pub fn run_deforest_pass(program: &Program<'_>, source: &str) -> DeforestOutput {
    run_deforest_pass_for_target(program, source, &CLOUDFLARE_WORKERD_V8)
}

pub fn run_deforest_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> DeforestOutput {
    run_deforest_mapped(program, source, target, &mut Default::default())
}

pub(crate) fn run_deforest_mapped(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
    origins: &mut EditOrigins,
) -> DeforestOutput {
    // Fast-path bailout: every deforest pattern requires `.map`, `.filter`, `.flatMap`, `.entries`, `.split`, or `Math`.
    if !source.contains(".map")
        && !source.contains(".filter")
        && !source.contains(".flatMap")
        && !source.contains(".entries")
        && !source.contains(".split")
        && !source.contains("Math")
    {
        return DeforestOutput {
            edits: Vec::new(),
            compiled_sites: 0,
        };
    }
    let prefix = pick_safe_prefix(source, "__ak_df");
    // TTI-calibrated flags (measured across V8, workerd, and JSC):
    // - `fuse_join`: 1.26x-3.66x win on V8, 0.86x regression on JSC.
    // - `prefer_new_array_collect`: 1.61x-8.80x win on V8 and 1.30x-3.07x win on JSC for
    //   known-length map-only pipelines (`new Array(n)` + `o[i]=v` instead of `[]` + `.push(v)`).
    let fuse_join = target.fuse_join;
    let prealloc_map = target.prefer_new_array_collect;
    let entries_loop = target.object_entries_loop;
    let mut visitor = DeforestVisitor {
        source,
        origins,
        prefix,
        fuse_join,
        prealloc_map,
        entries_loop,
        has_proxy: source.contains("Proxy"),
        scope: ScopeStack::new(),
        edits: Vec::new(),
        compiled_sites: 0,
        uid: 0,
        in_labeled_stmt: false,
    };
    visitor.visit_program(program);
    DeforestOutput {
        edits: visitor.edits,
        compiled_sites: visitor.compiled_sites,
    }
}



fn span_text(source: &str, span: oxc_span::Span) -> &str {
    &source[span.start as usize..span.end as usize]
}

#[inline]
fn is_deforest_tracked_global(name: &str) -> bool {
    matches!(
        name,
        "Array"
            | "Object"
            | "Math"
            | "Boolean"
            | "Number"
            | "String"
            | "Map"
            | "TypeError"
            | "Symbol"
    )
}

/// True when `expr` is a plain `{ k: v, ... }` literal with no getters/setters/methods or spreads.
fn is_plain_getter_free_obj_literal(expr: &Expression<'_>) -> bool {
    let Expression::ObjectExpression(obj) = unwrap_parens(expr) else {
        return false;
    };
    obj.properties.iter().all(|p| match p {
        ObjectPropertyKind::ObjectProperty(_) => true,
        ObjectPropertyKind::MethodProperty(_) | ObjectPropertyKind::SpreadProperty(_) => false,
    })
}

fn push_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    push_binding_names_filtered(pat, scope, &is_deforest_tracked_global);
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
                    scope.push_if(id.name.as_str(), is_deforest_tracked_global);
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push_if(id.name.as_str(), is_deforest_tracked_global);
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
                        scope.push_if(id.name.as_str(), is_deforest_tracked_global);
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        scope.push_if(id.name.as_str(), is_deforest_tracked_global);
                    }
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(ed) => match &ed.declaration {
                oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        scope.push_if(id.name.as_str(), is_deforest_tracked_global);
                    }
                }
                oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        scope.push_if(id.name.as_str(), is_deforest_tracked_global);
                    }
                }
                _ => {}
            },
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                scope.push_if(sp.local.name.as_str(), is_deforest_tracked_global);
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                scope.push_if(d.local.name.as_str(), is_deforest_tracked_global);
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(
                                n,
                            ) => {
                                scope.push_if(n.local.name.as_str(), is_deforest_tracked_global);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Audit #17 Round 3 (`deforest`): Stricter than `is_statically_pure_cb_expr` — also forbids
/// implicit `ToNumber`/`ToPrimitive`/`ToString` coercions (`+v`, `-v`, `~v`, `v + 1`, `v * 2`,
/// `v < 0`, `v == 0`, `${v}`) that invoke `valueOf()` / `toString()` on object elements!
fn is_coercion_free_cb_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_) => true,
        Expression::Identifier(id) => !matches!(id.name.as_str(), "arguments" | "eval"),
        Expression::UnaryExpression(u) => {
            matches!(
                u.operator,
                UnaryOperator::LogicalNot | UnaryOperator::Typeof | UnaryOperator::Void
            ) && is_coercion_free_cb_expr(&u.argument)
        }
        Expression::BinaryExpression(b) => {
            matches!(
                b.operator,
                BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
            ) && is_coercion_free_cb_expr(&b.left)
                && is_coercion_free_cb_expr(&b.right)
        }
        Expression::LogicalExpression(l) => {
            is_coercion_free_cb_expr(&l.left) && is_coercion_free_cb_expr(&l.right)
        }
        Expression::ConditionalExpression(c) => {
            is_coercion_free_cb_expr(&c.test)
                && is_coercion_free_cb_expr(&c.consequent)
                && is_coercion_free_cb_expr(&c.alternate)
        }
        Expression::SequenceExpression(s) => {
            s.expressions.iter().all(is_coercion_free_cb_expr)
        }
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_some_and(is_coercion_free_cb_expr)),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| match prop {
            ObjectPropertyKind::ObjectProperty(op) => {
                !op.key.is_expression() && is_coercion_free_cb_expr(&op.value)
            }
            ObjectPropertyKind::SpreadProperty(_) | ObjectPropertyKind::MethodProperty(_) => false,
        }),
        _ => false,
    }
}

/// True when an array literal's elements are all statically proven JS primitives (never objects
/// with `valueOf()` / `toString()` / `[Symbol.toPrimitive]`).
fn base_elements_are_proven_primitives(expr: &Expression<'_>) -> bool {
    let Expression::ArrayExpression(arr) = unwrap_parens(expr) else {
        return false;
    };
    arr.elements.iter().all(|el| {
        matches!(
            el,
            oxc_ast::ast::ArrayExpressionElement::Elision(_)
                | oxc_ast::ast::ArrayExpressionElement::NumericLiteral(_)
                | oxc_ast::ast::ArrayExpressionElement::StringLiteral(_)
                | oxc_ast::ast::ArrayExpressionElement::BooleanLiteral(_)
                | oxc_ast::ast::ArrayExpressionElement::NullLiteral(_)
                | oxc_ast::ast::ArrayExpressionElement::BigIntLiteral(_)
        )
    })
}

/// R12-12: Statically prove an expression has no observable side effects (no calls,
/// assignments, updates, member accesses/getters, `new`, `delete`, `in`, `instanceof`,
/// `await`, `yield`, or nested functions/classes).
fn is_statically_pure_cb_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_) => true,
        Expression::Identifier(id) => !matches!(id.name.as_str(), "arguments" | "eval"),
        Expression::UnaryExpression(u) => {
            !matches!(u.operator, UnaryOperator::Delete)
                && is_statically_pure_cb_expr(&u.argument)
        }
        Expression::BinaryExpression(b) => {
            !matches!(
                b.operator,
                BinaryOperator::In | BinaryOperator::Instanceof
            ) && is_statically_pure_cb_expr(&b.left)
                && is_statically_pure_cb_expr(&b.right)
        }
        Expression::LogicalExpression(l) => {
            is_statically_pure_cb_expr(&l.left) && is_statically_pure_cb_expr(&l.right)
        }
        Expression::ConditionalExpression(c) => {
            is_statically_pure_cb_expr(&c.test)
                && is_statically_pure_cb_expr(&c.consequent)
                && is_statically_pure_cb_expr(&c.alternate)
        }
        Expression::TemplateLiteral(t) => {
            t.expressions.iter().all(is_statically_pure_cb_expr)
        }
        Expression::SequenceExpression(s) => {
            s.expressions.iter().all(is_statically_pure_cb_expr)
        }
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_some_and(is_statically_pure_cb_expr)),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| match prop {
            ObjectPropertyKind::ObjectProperty(op) => {
                (!op.key.is_expression()
                    || op
                        .key
                        .as_expression()
                        .is_some_and(is_statically_pure_cb_expr))
                    && is_statically_pure_cb_expr(&op.value)
            }
            ObjectPropertyKind::SpreadProperty(_) | ObjectPropertyKind::MethodProperty(_) => false,
        }),
        _ => false,
    }
}

/// Verify an arrow expression body contains no `this`, `super`, `await`, `yield`, `arguments`,
/// or `return`/`break`/`continue` hazards (expression arrows only!).
struct SafeCallbackCheck {
    safe: bool,
}

impl<'a> Visit<'a> for SafeCallbackCheck {
    fn visit_this_expression(&mut self, _it: &oxc_ast::ast::ThisExpression) {
        self.safe = false;
    }
    fn visit_super(&mut self, _it: &oxc_ast::ast::Super) {
        self.safe = false;
    }
    fn visit_await_expression(&mut self, _it: &oxc_ast::ast::AwaitExpression<'a>) {
        self.safe = false;
    }
    fn visit_yield_expression(&mut self, _it: &oxc_ast::ast::YieldExpression<'a>) {
        self.safe = false;
    }
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if it.name.as_str() == "arguments" {
            self.safe = false;
        }
    }
    fn visit_function(&mut self, _f: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        // Inner `function` rebinds `this`/`arguments` cleanly; still disallow nested `await`/`yield` outside.
    }
}

fn is_safe_inline_expr(expr: &Expression<'_>) -> bool {
    let mut chk = SafeCallbackCheck { safe: true };
    chk.visit_expression(expr);
    chk.safe
}

#[derive(Clone, Copy)]
enum CallbackBody {
    Source(Span),
    Builtin(&'static str),
}

#[derive(Clone)]
struct UnaryCb {
    param: String,
    body: CallbackBody,
    is_pure: bool,
    is_coercion_free: bool,
    /// When `body_expr` is a small pure array literal `[e0, e1, ...]` (1..=4 non-spread,
    /// non-elision elements), stores each element's source for zero-alloc `mapMulti` fusion!
    flat_array_elems: Option<Vec<Span>>,
}

#[derive(Clone)]
struct ReduceCb {
    acc_param: String,
    val_param: String,
    body: Span,
    init: Span,
    is_pure: bool,
}

#[derive(Clone)]
struct EntryCb {
    key_param: Option<String>,
    val_param: Option<String>,
    body: Span,
    is_pure: bool,
}

fn extract_unary_cb(
    arg: &Argument<'_>,
    scope: &ScopeStack<'_>,
) -> Option<UnaryCb> {
    let expr = unwrap_parens(arg.as_expression()?);
    // Point-free builtins: `.filter(Boolean)`, `.map(Number)`, `.map(String)`.
    // Only `Boolean` (ECMA-262 ToBoolean) is guaranteed pure; `Number`/`String` can coerce/throw.
    if let Expression::Identifier(id) = expr {
        let name = id.name.as_str();
        if matches!(name, "Boolean" | "Number" | "String") && !scope.is_shadowed(name) {
            return Some(UnaryCb {
                param: "__v".to_string(),
                body: CallbackBody::Builtin(match name {
                    "Boolean" => "Boolean(__v)",
                    "Number" => "Number(__v)",
                    _ => "String(__v)",
                }),
                is_pure: name == "Boolean",
                is_coercion_free: name == "Boolean",
                flat_array_elems: None,
            });
        }
        return None;
    }
    let Expression::ArrowFunctionExpression(arrow) = expr else {
        return None;
    };
    if arrow.r#async || arrow.params.rest.is_some() || arrow.params.items.len() != 1 {
        return None;
    }
    let p = &arrow.params.items[0];
    if p.initializer.is_some() {
        return None;
    }
    let BindingPattern::BindingIdentifier(id) = &p.pattern else {
        return None;
    };
    let body_expr = arrow.body.as_expression()?;
    if !is_safe_inline_expr(body_expr) {
        return None;
    }
    let flat_array_elems = match unwrap_parens(body_expr) {
        Expression::ArrayExpression(arr) if !arr.elements.is_empty() && arr.elements.len() <= 4 => {
            let mut elems = Vec::with_capacity(arr.elements.len());
            let mut ok = true;
            for el in &arr.elements {
                match el {
                    oxc_ast::ast::ArrayExpressionElement::SpreadElement(_)
                    | oxc_ast::ast::ArrayExpressionElement::Elision(_) => {
                        ok = false;
                        break;
                    }
                    _ => {
                        if let Some(e) = el.as_expression() {
                            elems.push(e.span());
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
            }
            if ok { Some(elems) } else { None }
        }
        _ => None,
    };
    Some(UnaryCb {
        param: id.name.as_str().to_string(),
        body: CallbackBody::Source(body_expr.span()),
        is_pure: is_statically_pure_cb_expr(body_expr),
        is_coercion_free: is_coercion_free_cb_expr(body_expr),
        flat_array_elems,
    })
}

fn extract_reduce_cb(call: &CallExpression<'_>) -> Option<ReduceCb> {
    if call.arguments.len() != 2 {
        return None;
    }
    let cb_expr = unwrap_parens(call.arguments[0].as_expression()?);
    let init_expr = call.arguments[1].as_expression()?;
    let Expression::ArrowFunctionExpression(arrow) = cb_expr else {
        return None;
    };
    if arrow.r#async || arrow.params.rest.is_some() || arrow.params.items.len() != 2 {
        return None;
    }
    let p0 = &arrow.params.items[0];
    let p1 = &arrow.params.items[1];
    if p0.initializer.is_some() || p1.initializer.is_some() {
        return None;
    }
    let (BindingPattern::BindingIdentifier(acc_id), BindingPattern::BindingIdentifier(val_id)) =
        (&p0.pattern, &p1.pattern)
    else {
        return None;
    };
    if acc_id.name.as_str() == val_id.name.as_str() {
        return None;
    }
    let body_expr = arrow.body.as_expression()?;
    // Audit #17 (`deforest.rs:895`): `init_expr` is hoisted into the sync IIFE prologue, so it
    // MUST pass `is_safe_inline_expr` (no `await`/`yield`/`this`/`arguments`)!
    if !is_safe_inline_expr(body_expr) || !is_safe_inline_expr(init_expr) {
        return None;
    }
    Some(ReduceCb {
        acc_param: acc_id.name.as_str().to_string(),
        val_param: val_id.name.as_str().to_string(),
        body: body_expr.span(),
        init: init_expr.span(),
        // `is_pure` requires BOTH callback AND initialValue to be pure (e.g. `xs.pop()` must NOT
        // be hoisted ahead of prior `.map()` stages!).
        is_pure: is_statically_pure_cb_expr(body_expr) && is_statically_pure_cb_expr(init_expr),
    })
}

fn extract_entry_cb(arg: &Argument<'_>) -> Option<EntryCb> {
    let expr = unwrap_parens(arg.as_expression()?);
    let Expression::ArrowFunctionExpression(arrow) = expr else {
        return None;
    };
    if arrow.r#async || arrow.params.rest.is_some() || arrow.params.items.len() != 1 {
        return None;
    }
    let p = &arrow.params.items[0];
    if p.initializer.is_some() {
        return None;
    }
    let BindingPattern::ArrayPattern(arr) = &p.pattern else {
        return None;
    };
    if arr.rest.is_some() || arr.elements.is_empty() || arr.elements.len() > 2 {
        return None;
    }
    let key_param = match arr.elements.first() {
        Some(el) => match el.as_binding_pattern() {
            Some(BindingPattern::BindingIdentifier(id)) => Some(id.name.as_str().to_string()),
            None => None,
            _ => return None,
        },
        None => None,
    };
    let val_param = match arr.elements.get(1) {
        Some(el) => match el.as_binding_pattern() {
            Some(BindingPattern::BindingIdentifier(id)) => Some(id.name.as_str().to_string()),
            None => None,
            _ => return None,
        },
        None => None,
    };
    if key_param.is_some() && key_param == val_param {
        return None;
    }
    let body_expr = arrow.body.as_expression()?;
    if !is_safe_inline_expr(body_expr) {
        return None;
    }
    Some(EntryCb {
        key_param,
        val_param,
        body: body_expr.span(),
        is_pure: is_statically_pure_cb_expr(body_expr),
    })
}

enum ArrayStage {
    Map(UnaryCb),
    Filter(UnaryCb),
    FlatMap(UnaryCb),
}

impl ArrayStage {
    fn is_pure(&self) -> bool {
        match self {
            ArrayStage::Map(cb) | ArrayStage::Filter(cb) | ArrayStage::FlatMap(cb) => cb.is_pure,
        }
    }
    fn is_coercion_free(&self) -> bool {
        match self {
            ArrayStage::Map(cb) | ArrayStage::Filter(cb) | ArrayStage::FlatMap(cb) => {
                cb.is_coercion_free
            }
        }
    }
}

enum ArrayTerminal {
    ToArray,
    Reduce(ReduceCb),
    Some(UnaryCb),
    Every(UnaryCb),
    Find(UnaryCb),
    FindIndex(UnaryCb),
    ForEach(UnaryCb),
    Length,
    SliceTake(String),
    Join(String),
}

impl ArrayTerminal {
    fn is_pure(&self) -> bool {
        match self {
            ArrayTerminal::ToArray
            | ArrayTerminal::Length
            | ArrayTerminal::SliceTake(_)
            | ArrayTerminal::Join(_) => true,
            ArrayTerminal::Reduce(rcb) => rcb.is_pure,
            ArrayTerminal::Some(cb)
            | ArrayTerminal::Every(cb)
            | ArrayTerminal::Find(cb)
            | ArrayTerminal::FindIndex(cb)
            | ArrayTerminal::ForEach(cb) => cb.is_pure,
        }
    }
}

struct ArrayPipeline<'a> {
    base: &'a Expression<'a>,
    stages: Vec<ArrayStage>,
    terminal: ArrayTerminal,
    tail: Span,
}

struct EntriesPipeline<'a> {
    obj_expr: &'a Expression<'a>,
    entry_filters: Vec<EntryCb>,
    mapped_entry: Option<EntryCb>,
    post_stages: Vec<ArrayStage>,
    terminal: ArrayTerminal,
    tail: Span,
}

fn is_object_entries_call<'a>(expr: &'a Expression<'a>, scope: &ScopeStack<'_>) -> Option<&'a Expression<'a>> {
    if scope.is_shadowed("Object") {
        return None;
    }
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return None;
    };
    if call.arguments.len() != 1 {
        return None;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    let Expression::Identifier(id) = unwrap_parens(&me.object) else {
        return None;
    };
    if id.name.as_str() == "Object" && me.property.name.as_str() == "entries" {
        call.arguments[0].as_expression()
    } else {
        None
    }
}

fn is_generated_fallback_ident(expr: &Expression<'_>) -> bool {
    if let Expression::Identifier(id) = unwrap_parens(expr) {
        return id.name.as_str().starts_with("__ak_df");
    }
    false
}

/// Clean non-allocating array pipeline matcher for method calls (`map`/`filter`/`reduce`/terminals).
fn match_array_pipeline_from_call<'a>(
    call: &'a CallExpression<'a>,
    source: &str,
    scope: &ScopeStack<'_>,
    allow_single_stage: bool,
    fuse_join: bool,
) -> Option<ArrayPipeline<'a>> {
    let Expression::StaticMemberExpression(outer_me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if outer_me.optional || call.optional {
        return None;
    }

    let mut rev_stages: Vec<ArrayStage> = Vec::new();
    let outer_method = outer_me.property.name.as_str();
    let (terminal, mut cur): (ArrayTerminal, &'a Expression<'a>) = match outer_method {
        "map" if call.arguments.len() == 1 => {
            rev_stages.push(ArrayStage::Map(extract_unary_cb(&call.arguments[0], scope)?));
            (ArrayTerminal::ToArray, &outer_me.object)
        }
        "filter" if call.arguments.len() == 1 => {
            rev_stages.push(ArrayStage::Filter(extract_unary_cb(&call.arguments[0], scope)?));
            (ArrayTerminal::ToArray, &outer_me.object)
        }
        "flatMap" if call.arguments.len() == 1 => {
            rev_stages.push(ArrayStage::FlatMap(extract_unary_cb(&call.arguments[0], scope)?));
            (ArrayTerminal::ToArray, &outer_me.object)
        }
        "reduce" => (ArrayTerminal::Reduce(extract_reduce_cb(call)?), &outer_me.object),
        "some" if call.arguments.len() == 1 => (
            ArrayTerminal::Some(extract_unary_cb(&call.arguments[0], scope)?),
            &outer_me.object,
        ),
        "every" if call.arguments.len() == 1 => (
            ArrayTerminal::Every(extract_unary_cb(&call.arguments[0], scope)?),
            &outer_me.object,
        ),
        "find" if call.arguments.len() == 1 => (
            ArrayTerminal::Find(extract_unary_cb(&call.arguments[0], scope)?),
            &outer_me.object,
        ),
        "findIndex" if call.arguments.len() == 1 => (
            ArrayTerminal::FindIndex(extract_unary_cb(&call.arguments[0], scope)?),
            &outer_me.object,
        ),
        "forEach" if call.arguments.len() == 1 => (
            ArrayTerminal::ForEach(extract_unary_cb(&call.arguments[0], scope)?),
            &outer_me.object,
        ),
        "slice" if call.arguments.len() == 2 => {
            let a0 = call.arguments[0].as_expression()?;
            let a1 = call.arguments[1].as_expression()?;
            // R12-10: ECMA-262 Array.prototype.slice applies ToIntegerOrInfinity (truncating
            // non-integers toward zero, e.g. 2.9 -> 2).
            if matches!(unwrap_parens(a0), Expression::NumericLiteral(n) if n.value == 0.0)
                && let Expression::NumericLiteral(k) = unwrap_parens(a1)
                && k.value >= 0.0
                && k.value.is_finite()
                && k.value <= 9_007_199_254_740_991.0
            {
                let truncated = k.value.trunc() as u64;
                (
                    ArrayTerminal::SliceTake(truncated.to_string()),
                    &outer_me.object,
                )
            } else {
                return None;
            }
        }
        "join" if fuse_join && call.arguments.len() <= 1 => {
            let sep_src = if call.arguments.is_empty() {
                "\",\"".to_string()
            } else {
                let arg = call.arguments[0].as_expression()?;
                if let Expression::StringLiteral(s) = unwrap_parens(arg) {
                    span_text(source, s.span).to_string()
                } else {
                    return None;
                }
            };
            (ArrayTerminal::Join(sep_src), &outer_me.object)
        }
        _ => return None,
    };

    while let Expression::CallExpression(inner_call) = unwrap_parens(cur) {
        if inner_call.optional || inner_call.arguments.len() != 1 {
            break;
        }
        let Expression::StaticMemberExpression(me) = unwrap_parens(&inner_call.callee) else {
            break;
        };
        if me.optional {
            break;
        }
        match me.property.name.as_str() {
            "map" => {
                let Some(cb) = extract_unary_cb(&inner_call.arguments[0], scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Map(cb));
                cur = &me.object;
            }
            "filter" => {
                let Some(cb) = extract_unary_cb(&inner_call.arguments[0], scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Filter(cb));
                cur = &me.object;
            }
            "flatMap" => {
                let Some(cb) = extract_unary_cb(&inner_call.arguments[0], scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::FlatMap(cb));
                cur = &me.object;
            }
            _ => break,
        }
    }

    if is_generated_fallback_ident(cur) {
        return None;
    }
    // Require >= 2 total stages for ToArray / SliceTake / terminals, or standalone `.reduce(fn, init)`!
    let total_stages = rev_stages.len() + usize::from(!matches!(terminal, ArrayTerminal::ToArray));
    let worth_fusing = match terminal {
        ArrayTerminal::Reduce(_) => total_stages >= 1,
        _ => total_stages >= if allow_single_stage { 1 } else { 2 },
    };
    if !worth_fusing {
        return None;
    }
    // Don't double-match `Object.entries(obj)...` here if we can zero-tuple fuse it instead.
    if is_object_entries_call(cur, scope).is_some() {
        return None;
    }

    // Audit #17 P0.6 (`df2`): a short-circuiting terminal (`.some`, `.every`, `.find`,
    // `.findIndex`, `.slice(0, k)`) following prior stages (`.map`/`.filter`/`.flatMap`) would
    // skip reading getters on later indices of an arbitrary input array `a` (which native `.map`
    // eagerly reads before `.some` short-circuits!). Only fuse multi-stage short-circuiting
    // pipelines when `base` is a fresh getter-free literal/string-split array!
    let is_short_circuit_terminal = matches!(
        terminal,
        ArrayTerminal::Some(_)
            | ArrayTerminal::Every(_)
            | ArrayTerminal::Find(_)
            | ArrayTerminal::FindIndex(_)
            | ArrayTerminal::SliceTake(_)
    );
    if !rev_stages.is_empty() && is_short_circuit_terminal {
        if !matches!(unwrap_parens(cur), Expression::ArrayExpression(_)) {
            return None;
        }
        // Audit #17 Round 3 (`deforest`): `[x, { valueOf() { n++; return 1; } }].map(v => +v).slice(0, 1)`
        // eagerly calls `+v` (invoking `valueOf()`) on ALL elements before `.slice(0, 1)` truncates!
        // Only fuse short-circuiting terminals after prior stages if elements are proven primitives
        // OR every preceding stage callback is coercion-free.
        if !base_elements_are_proven_primitives(cur)
            && !rev_stages.iter().all(ArrayStage::is_coercion_free)
        {
            return None;
        }
    }

    // R12-12: Only fuse multi-stage pipelines (interleaving or short-circuiting terminals after
    // prior stages) when ALL callbacks are statically proven pure!
    let is_multi_stage_or_short_circuit = rev_stages.len() >= 2
        || (!rev_stages.is_empty()
            && !matches!(terminal, ArrayTerminal::ToArray | ArrayTerminal::Length));
    if is_multi_stage_or_short_circuit
        && (!rev_stages.iter().all(ArrayStage::is_pure) || !terminal.is_pure())
    {
        return None;
    }

    rev_stages.reverse();
    let tail = Span::new(cur.span().end, call.span.end);

    Some(ArrayPipeline {
        base: cur,
        stages: rev_stages,
        terminal,
        tail,
    })
}

/// Match `xs.filter(p)[.map(f)].length` -> zero-alloc count loop!
fn match_filter_length<'a>(
    me: &'a oxc_ast::ast::StaticMemberExpression<'a>,
    source: &str,
    scope: &ScopeStack<'_>,
) -> Option<ArrayPipeline<'a>> {
    if me.optional || me.property.name.as_str() != "length" {
        return None;
    }
    let Expression::CallExpression(inner) = unwrap_parens(&me.object) else {
        return None;
    };
    let mut pipe = match_array_pipeline_from_call(inner, source, scope, true, false)?;
    if !matches!(pipe.terminal, ArrayTerminal::ToArray) {
        return None;
    }
    // Must contain at least one `.filter(...)` (for pure `.map().length`, length is unchanged!).
    if !pipe.stages.iter().any(|s| matches!(s, ArrayStage::Filter(_))) {
        return None;
    }
    pipe.terminal = ArrayTerminal::Length;
    Some(pipe)
}

/// Match zero-tuple `Object.entries(obj).filter(([k,v]) => ...).map(([k,v]) => ...)[...]`!
fn match_entries_pipeline_from_call<'a>(
    call: &'a CallExpression<'a>,
    scope: &ScopeStack<'_>,
) -> Option<EntriesPipeline<'a>> {
    let Expression::StaticMemberExpression(outer_me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if outer_me.optional || call.optional {
        return None;
    }

    // Collect the chain of calls from outer back to `Object.entries(obj)`.
    let mut chain: Vec<(&'a str, &'a CallExpression<'a>)> = Vec::new();
    let mut cur: &'a Expression<'a> = unwrap_parens(&outer_me.object);
    chain.push((outer_me.property.name.as_str(), call));

    while is_object_entries_call(cur, scope).is_none() {
        let Expression::CallExpression(c) = unwrap_parens(cur) else {
            return None;
        };
        if c.optional {
            return None;
        }
        let Expression::StaticMemberExpression(me) = unwrap_parens(&c.callee) else {
            return None;
        };
        if me.optional {
            return None;
        }
        chain.push((me.property.name.as_str(), c));
        cur = &me.object;
    }

    let obj_expr = is_object_entries_call(cur, scope)?;
    if is_generated_fallback_ident(obj_expr) {
        return None;
    }
    chain.reverse(); // Now from `Object.entries(obj)` outward!

    let mut entry_filters: Vec<EntryCb> = Vec::new();
    let mut mapped_entry: Option<EntryCb> = None;
    let mut post_stages: Vec<ArrayStage> = Vec::new();
    let mut terminal = ArrayTerminal::ToArray;

    for (i, &(method, c)) in chain.iter().enumerate() {
        let is_last = i + 1 == chain.len();
        if mapped_entry.is_none() {
            match method {
                "filter" if c.arguments.len() == 1 => {
                    entry_filters.push(extract_entry_cb(&c.arguments[0])?);
                }
                "map" if c.arguments.len() == 1 => {
                    mapped_entry = Some(extract_entry_cb(&c.arguments[0])?);
                }
                _ => return None,
            }
        } else {
            match method {
                "map" if c.arguments.len() == 1 => {
                    post_stages.push(ArrayStage::Map(extract_unary_cb(&c.arguments[0], scope)?));
                }
                "filter" if c.arguments.len() == 1 => {
                    post_stages.push(ArrayStage::Filter(extract_unary_cb(&c.arguments[0], scope)?));
                }
                "reduce" if is_last => {
                    terminal = ArrayTerminal::Reduce(extract_reduce_cb(c)?);
                }
                "some" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::Some(extract_unary_cb(&c.arguments[0], scope)?);
                }
                "every" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::Every(extract_unary_cb(&c.arguments[0], scope)?);
                }
                "find" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::Find(extract_unary_cb(&c.arguments[0], scope)?);
                }
                "findIndex" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::FindIndex(extract_unary_cb(&c.arguments[0], scope)?);
                }
                "forEach" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::ForEach(extract_unary_cb(&c.arguments[0], scope)?);
                }
                _ => return None,
            }
        }
    }

    if entry_filters.is_empty() && mapped_entry.is_none() {
        return None;
    }

    // Audit #17 Round 3 (`957d6b7674faa3a1`): `Object.entries(obj)` eagerly reads EVERY
    // own enumerable property getter BEFORE any consumer (`.every`/`.some`/`.find`/`.findIndex`/
    // `.slice(0, k)`) can short-circuit! Only fuse short-circuiting terminals on `Object.entries`
    // when `obj` is a plain getter-free object literal.
    let is_short_circuit = matches!(
        terminal,
        ArrayTerminal::Some(_)
            | ArrayTerminal::Every(_)
            | ArrayTerminal::Find(_)
            | ArrayTerminal::FindIndex(_)
            | ArrayTerminal::SliceTake(_)
    );
    if is_short_circuit && !is_plain_getter_free_obj_literal(obj_expr) {
        return None;
    }

    // R12-12: Multi-stage or short-circuiting Object.entries pipelines must have pure callbacks!
    let terminal_has_cb = !matches!(
        terminal,
        ArrayTerminal::ToArray | ArrayTerminal::Length | ArrayTerminal::SliceTake(_)
    );
    let total_cbs = entry_filters.len()
        + usize::from(mapped_entry.is_some())
        + post_stages.len()
        + usize::from(terminal_has_cb);
    let needs_pure = total_cbs >= 2
        || matches!(
            terminal,
            ArrayTerminal::Some(_)
                | ArrayTerminal::Every(_)
                | ArrayTerminal::Find(_)
                | ArrayTerminal::FindIndex(_)
                | ArrayTerminal::SliceTake(_)
        );
    if needs_pure {
        let all_pure = entry_filters.iter().all(|f| f.is_pure)
            && mapped_entry.as_ref().is_none_or(|m| m.is_pure)
            && post_stages.iter().all(ArrayStage::is_pure)
            && terminal.is_pure();
        if !all_pure {
            return None;
        }
    }

    let tail = Span::new(cur.span().end, call.span.end);

    Some(EntriesPipeline {
        obj_expr,
        entry_filters,
        mapped_entry,
        post_stages,
        terminal,
        tail,
    })
}

/// Build the replacement in output order. Only ranges appended directly from
/// the input carry origins. In particular, a guard's fallback and the hot
/// loop can both contain the same callback, at distinct generated offsets.
struct Emission<'a> {
    source: &'a str,
    edit: Span,
    origins: &'a mut EditOrigins,
    code: String,
}

impl<'a> Emission<'a> {
    fn new(source: &'a str, edit: Span, origins: &'a mut EditOrigins) -> Self {
        Self { source, edit, origins, code: String::new() }
    }

    fn copy(&mut self, span: Span) {
        if self.origins.enabled() {
            self.origins.copy(
                (self.edit.start as usize, self.edit.end as usize),
                self.code.len(),
                span.start as usize..span.end as usize,
            );
        }
        self.code.push_str(span_text(self.source, span));
    }

    fn callback(&mut self, cb: &UnaryCb) {
        match cb.body {
            CallbackBody::Source(span) => self.copy(span),
            CallbackBody::Builtin(text) => self.code.push_str(text),
        }
    }

    fn stage(&mut self, stage: &ArrayStage, cur: &str) {
        match stage {
            ArrayStage::Map(cb) => {
                write!(self.code, "{{const {}={cur};{cur}=(", cb.param).unwrap();
                self.callback(cb);
                self.code.push_str(");}");
            }
            ArrayStage::Filter(cb) => {
                write!(self.code, "{{const {}={cur};if(!(", cb.param).unwrap();
                self.callback(cb);
                self.code.push_str("))continue;}");
            }
            ArrayStage::FlatMap(_) => unreachable!("flatMap has its own nested loop"),
        }
    }

    fn reduce_init(&mut self, cb: &ReduceCb, out: &str) {
        write!(self.code, "let {out}=(").unwrap();
        self.copy(cb.init);
        self.code.push_str(");");
    }

    fn terminal(&mut self, term: &ArrayTerminal, out: &str, cur: &str, prefix: &str, id: usize) {
        match term {
            ArrayTerminal::Reduce(cb) => {
                write!(self.code, "{{const {}={out},{}={cur};{out}=(", cb.acc_param, cb.val_param).unwrap();
                self.copy(cb.body);
                self.code.push_str(");}");
            }
            ArrayTerminal::Some(cb) | ArrayTerminal::Find(cb) | ArrayTerminal::FindIndex(cb) => {
                write!(self.code, "{{const {}={cur};if(", cb.param).unwrap();
                self.callback(cb);
                match term {
                    ArrayTerminal::Some(_) => self.code.push_str(")return true;}"),
                    ArrayTerminal::Find(_) => write!(self.code, ")return {cur};}}").unwrap(),
                    _ => write!(self.code, ")return {prefix}fi{id};}}{prefix}fi{id}++;").unwrap(),
                }
            }
            ArrayTerminal::Every(cb) => {
                write!(self.code, "{{const {}={cur};if(!(", cb.param).unwrap();
                self.callback(cb);
                self.code.push_str("))return false;}");
            }
            ArrayTerminal::ForEach(cb) => {
                write!(self.code, "{{const {}={cur};(", cb.param).unwrap();
                self.callback(cb);
                self.code.push_str(");}");
            }
            _ => unreachable!("expected a terminal with a callback"),
        }
    }

    fn finish(mut self, base: Span) -> String {
        self.code.push_str("})(");
        self.copy(base);
        self.code.push(')');
        self.code
    }
}

fn emit_array_pipeline(
    pipe: &ArrayPipeline<'_>,
    mut js: Emission<'_>,
    prefix: &str,
    prealloc_map: bool,
    uid: &mut usize,
) -> String {
    let id = *uid;
    *uid += 1;
    let a = format!("{prefix}a{id}");
    let i = format!("{prefix}i{id}");
    let n = format!("{prefix}n{id}");
    let out = format!("{prefix}o{id}");
    let cur = format!("{prefix}v{id}");

    let has_filter_or_flatmap = pipe
        .stages
        .iter()
        .any(|s| matches!(s, ArrayStage::Filter(_) | ArrayStage::FlatMap(_)));
    let use_prealloc =
        prealloc_map && !has_filter_or_flatmap && matches!(pipe.terminal, ArrayTerminal::ToArray);

    // Audit #17 Round 3 (`deforest`): native `.map`/`.filter`/`.flatMap`/`.slice` invoke
    // `ArraySpeciesCreate(a, len)`, which reads `a.constructor` (observable getter!).
    // For non-literal bases, guard with `Object.getOwnPropertyDescriptor(a, "constructor") !== void 0
    // || Object.getPrototypeOf(a) !== Array.prototype` (getter-free inspection!) so any custom
    // `constructor` descriptor or `Array` subclass falls straight back to the native chain.
    let is_literal_base = matches!(unwrap_parens(pipe.base), Expression::ArrayExpression(_));
    let first_method = match pipe.stages.first() {
        Some(ArrayStage::Map(_)) => "map",
        Some(ArrayStage::Filter(_)) => "filter",
        Some(ArrayStage::FlatMap(_)) => "flatMap",
        None => match &pipe.terminal {
            ArrayTerminal::ToArray => "map",
            ArrayTerminal::Reduce(_) => "reduce",
            ArrayTerminal::Some(_) => "some",
            ArrayTerminal::Every(_) => "every",
            ArrayTerminal::Find(_) => "find",
            ArrayTerminal::FindIndex(_) => "findIndex",
            ArrayTerminal::ForEach(_) => "forEach",
            ArrayTerminal::SliceTake(_) => "slice",
            ArrayTerminal::Join(_) => "join",
            ArrayTerminal::Length => "filter",
        },
    };
    let needs_species_guard = !is_literal_base
        && (!pipe.stages.is_empty()
            || matches!(
                pipe.terminal,
                ArrayTerminal::ToArray | ArrayTerminal::SliceTake(_)
            ));
    if needs_species_guard {
        write!(
            js.code,
            "(({a})=>{{if(!Array.isArray({a})||Object.getOwnPropertyDescriptor({a},\"{first_method}\")!==void 0||Object.getOwnPropertyDescriptor({a},\"constructor\")!==void 0||Object.getPrototypeOf({a})!==Array.prototype)return {a}"
        )
        .unwrap();
    } else if !is_literal_base {
        write!(
            js.code,
            "(({a})=>{{if(!Array.isArray({a})||Object.getOwnPropertyDescriptor({a},\"{first_method}\")!==void 0||Object.getPrototypeOf({a})!==Array.prototype)return {a}"
        )
        .unwrap();
    } else {
        write!(js.code, "(({a})=>{{if(!Array.isArray({a}))return {a}").unwrap();
    }
    js.copy(pipe.tail);
    if matches!(pipe.terminal, ArrayTerminal::Length) {
        js.code.push_str(".length");
    }
    js.code.push(';');

    // Terminal-specific preamble
    match &pipe.terminal {
        ArrayTerminal::ToArray if use_prealloc => {
            // Cap `new Array(n)` prealloc at 65536 (V8 `kInitialMaxFastElementArray`) so
            // huge arrays never drop into dictionary mode up front.
            js.code.push_str(&format!(
                "const {n}={a}.length,{out}={n}<=65536?new Array({n}):[];"
            ));
        }
        ArrayTerminal::ToArray => js.code.push_str(&format!("const {out}=[];")),
        ArrayTerminal::SliceTake(lim) => {
            js.code.push_str(&format!("const {out}=[],{prefix}k{id}=({lim});if({prefix}k{id}<=0)return {out};"));
        }
        ArrayTerminal::Reduce(rcb) => js.reduce_init(rcb, &out),
        ArrayTerminal::Length => js.code.push_str(&format!("let {out}=0;")),
        ArrayTerminal::Join(_) => js.code.push_str(&format!("let {out}=\"\",{prefix}f{id}=true;")),
        ArrayTerminal::FindIndex(_) => js.code.push_str(&format!("let {prefix}fi{id}=0;")),
        ArrayTerminal::Some(_)
        | ArrayTerminal::Every(_)
        | ArrayTerminal::Find(_)
        | ArrayTerminal::ForEach(_) => {}
    }

    // Loop header
    if use_prealloc {
        js.code.push_str(&format!("for(let {i}=0;{i}<{n};{i}++){{"));
    } else {
        js.code.push_str(&format!("for(let {i}=0,{n}={a}.length;{i}<{n};{i}++){{"));
    }

    // Sparse-hole handling (Audit #7 D7-1 & D7-2 + Audit #12 R12-11!)
    let sparse_preserving_map_only = !has_filter_or_flatmap
        && matches!(
            pipe.terminal,
            ArrayTerminal::ToArray | ArrayTerminal::SliceTake(_)
        );
    let sparse_find_on_map_only = !has_filter_or_flatmap
        && matches!(pipe.terminal, ArrayTerminal::Find(_) | ArrayTerminal::FindIndex(_));

    // Audit #17 P0.6 (`proxy`): ECMA-262 Array methods check `HasProperty(a, i)` (`i in a`)
    // BEFORE `Get(a, i)` (`a[i]`)! Checking `cur === void 0` first skipped `Proxy.has` traps
    // when `Proxy.has` returns `false` for an element whose `Get` returns non-undefined!
    if use_prealloc {
        js.code.push_str(&format!("if(!({i} in {a}))continue;let {cur}={a}[{i}];"));
    } else if let ArrayTerminal::Join(sep) = &pipe.terminal
        && !has_filter_or_flatmap
    {
        js.code.push_str(&format!(
            "if(!({i} in {a})){{if({prefix}f{id}){prefix}f{id}=false;else {out}+={sep};continue;}}let {cur}={a}[{i}];"
        ));
    } else if sparse_preserving_map_only {
        if matches!(pipe.terminal, ArrayTerminal::SliceTake(_)) {
            js.code.push_str(&format!(
                "if(!({i} in {a})){{{out}.length++;if({out}.length>={prefix}k{id})break;continue;}}let {cur}={a}[{i}];"
            ));
        } else {
            js.code.push_str(&format!(
                "if(!({i} in {a})){{{out}.length++;continue;}}let {cur}={a}[{i}];"
            ));
        }
    } else if sparse_find_on_map_only {
        // `.map(f).find(p)` visits holes left by `.map` as `undefined` without calling `f`!
        js.code.push_str(&format!("let {cur};if({i} in {a}){{{cur}={a}[{i}];"));
    } else {
        js.code.push_str(&format!("if(!({i} in {a}))continue;let {cur}={a}[{i}];"));
    }

    // Pipeline stages (CBV lexical block per stage to prevent param name collisions!)
    // `FlatMap` opens a nested loop (mapMulti-style fusion, arXiv:2605.02691).
    let mut open_flatmap_braces = 0usize;
    for (stage_idx, stage) in pipe.stages.iter().enumerate() {
        match stage {
            ArrayStage::Map(_) | ArrayStage::Filter(_) => js.stage(stage, &cur),
            ArrayStage::FlatMap(cb) => {
                let fi = format!("{prefix}fj{id}_{stage_idx}");
                if let Some(elems) = &cb.flat_array_elems {
                    // Zero-allocation `mapMulti` literal-array expansion: never allocates `[e0, e1, ...]`!
                    write!(
                        js.code,
                        "{{const {p}={cur};for(let {fi}=0;{fi}<{len};{fi}++){{let {cur}=",
                        p = cb.param,
                        len = elems.len(),
                    ).unwrap();
                    for (ei, &elem) in elems.iter().enumerate() {
                        if ei + 1 < elems.len() {
                            write!(js.code, "{fi}==={ei}?").unwrap();
                        }
                        js.code.push('(');
                        js.copy(elem);
                        js.code.push(')');
                        if ei + 1 < elems.len() {
                            js.code.push(':');
                        }
                    }
                    js.code.push(';');
                    open_flatmap_braces += 2;
                } else {
                    let fm = format!("{prefix}fm{id}_{stage_idx}");
                    let fa = format!("{prefix}fa{id}_{stage_idx}");
                    let fl = format!("{prefix}fl{id}_{stage_idx}");
                    write!(js.code, "{{const {}={cur};{cur}=(", cb.param).unwrap();
                    js.callback(cb);
                    write!(js.code, ");}}const {fm}={cur},{fa}=Array.isArray({fm}),{fl}={fa}?{fm}.length:1;for(let {fi}=0;{fi}<{fl};{fi}++){{if({fa}&&!({fi} in {fm}))continue;let {cur}={fa}?{fm}[{fi}]:{fm};").unwrap();
                    open_flatmap_braces += 1;
                }
            }
        }
    }

    if sparse_find_on_map_only {
        js.code.push('}');
    }

    // Terminal body
    match &pipe.terminal {
        ArrayTerminal::ToArray if use_prealloc => {
            js.code.push_str(&format!("{out}[{i}]={cur};"));
        }
        ArrayTerminal::ToArray => {
            js.code.push_str(&format!("{out}.push({cur});"));
        }
        ArrayTerminal::SliceTake(_) => {
            let stop = if open_flatmap_braces > 0 {
                format!("return {out};")
            } else {
                "break;".to_string()
            };
            js.code.push_str(&format!(
                "{out}.push({cur});if({out}.length>={prefix}k{id}){stop}"
            ));
        }
        ArrayTerminal::Reduce(_) | ArrayTerminal::Some(_) | ArrayTerminal::Every(_)
        | ArrayTerminal::Find(_) | ArrayTerminal::FindIndex(_) | ArrayTerminal::ForEach(_) => {
            js.terminal(&pipe.terminal, &out, &cur, prefix, id);
        }
        ArrayTerminal::Length => {
            js.code.push_str(&format!("{out}++;"));
        }
        ArrayTerminal::Join(sep) => {
            // Exact ECMA-262 Array.prototype.join semantics:
            //   - `null` / `undefined` -> `""`
            //   - template `${v}` calls `ToString(v)` (toString before valueOf, throws on Symbol)
            js.code.push_str(&format!(
                "if({prefix}f{id}){prefix}f{id}=false;else {out}+={sep};{out}+={cur}==null?\"\":`${{{cur}}}`;"
            ));
        }
    }

    for _ in 0..open_flatmap_braces {
        js.code.push('}');
    }
    js.code.push('}');

    // Terminal return (preserve exact sparse trailing-hole length when n > 65536 fell back to `[]`).
    if use_prealloc {
        js.code.push_str(&format!("if({n}>65536&&{out}.length!=={n}){out}.length={n};"));
    }
    match &pipe.terminal {
        ArrayTerminal::ToArray
        | ArrayTerminal::SliceTake(_)
        | ArrayTerminal::Reduce(_)
        | ArrayTerminal::Length
        | ArrayTerminal::Join(_) => js.code.push_str(&format!("return {out};")),
        ArrayTerminal::Some(_) => js.code.push_str("return false;"),
        ArrayTerminal::Every(_) => js.code.push_str("return true;"),
        ArrayTerminal::Find(_) => js.code.push_str("return void 0;"),
        ArrayTerminal::FindIndex(_) => js.code.push_str("return -1;"),
        ArrayTerminal::ForEach(_) => {}
    }

    js.finish(pipe.base.span())
}

fn emit_entries_pipeline(
    pipe: &EntriesPipeline<'_>,
    mut js: Emission<'_>,
    prefix: &str,
    entries_loop: ObjectEntriesLoop,
    uid: &mut usize,
) -> String {
    let id = *uid;
    *uid += 1;
    let o = format!("{prefix}e{id}");
    let k = format!("{prefix}k{id}");
    let v = format!("{prefix}v{id}");
    let out = format!("{prefix}o{id}");
    let cur = format!("{prefix}c{id}");

    // Soundness (Audit #17 follow-up): `Object.entries(o)` eagerly snapshots ALL own enumerable
    // property values (invoking every getter in spec order) BEFORE any consumer callback or
    // coercion (`valueOf` / `toString` / `Symbol.toPrimitive`) runs. Streaming `for..in` /
    // `Object.keys` interleaves reads with coercion/side effects (breaking e.g.
    // `{ a: { valueOf() { return scale } }, get b() { scale = 7; return 2 } }`, mutating
    // `valueOf()`, and Proxy traps) AND `Object.getOwnPropertyDescriptor` per key is slower
    // than `Object.entries(o)` on V8.
    // - Proven plain getter-free object literals: zero-tuple loop directly over own data props.
    // - Arbitrary external objects: snapshot once via `Object.entries(o)`, then fuse all
    //   `.filter`/`.map`/`.reduce`/etc. stages into a single zero-intermediate-array loop!
    let is_plain_lit = is_plain_getter_free_obj_literal(pipe.obj_expr);
    if is_plain_lit {
        write!(
            js.code,
            "(({o})=>{{if(typeof {o}!==\"object\"||{o}===null)return Object.entries({o})"
        )
        .unwrap();
        js.copy(pipe.tail);
        js.code.push(';');
    } else {
        write!(js.code, "(({o})=>{{const {prefix}es{id}=Object.entries({o});").unwrap();
    }
    match &pipe.terminal {
        ArrayTerminal::ToArray => js.code.push_str(&format!("const {out}=[];")),
        ArrayTerminal::Reduce(rcb) => js.reduce_init(rcb, &out),
        ArrayTerminal::Length => js.code.push_str(&format!("let {out}=0;")),
        ArrayTerminal::FindIndex(_) => js.code.push_str(&format!("let {prefix}fi{id}=0;")),
        _ => {}
    }

    if is_plain_lit {
        match entries_loop {
            ObjectEntriesLoop::KeysIndexed => {
                let ks = format!("{prefix}ks{id}");
                let ki = format!("{prefix}ki{id}");
                let kn = format!("{prefix}kn{id}");
                js.code.push_str(&format!(
                    "const {ks}=Object.keys({o});for(let {ki}=0,{kn}={ks}.length;{ki}<{kn};{ki}++){{const {k}={ks}[{ki}],{v}={o}[{k}];"
                ));
            }
            ObjectEntriesLoop::ForIn => {
                js.code.push_str(&format!(
                    "for(const {k} in {o}){{if(!Object.prototype.hasOwnProperty.call({o},{k}))continue;const {v}={o}[{k}];"
                ));
            }
        }
    } else {
        let es = format!("{prefix}es{id}");
        let ei = format!("{prefix}ei{id}");
        let en = format!("{prefix}en{id}");
        let ep = format!("{prefix}ep{id}");
        js.code.push_str(&format!(
            "for(let {ei}=0,{en}={es}.length;{ei}<{en};{ei}++){{const {ep}={es}[{ei}],{k}={ep}[0],{v}={ep}[1];"
        ));
    }

    // Entry-level filters (zero tuple allocation!)
    for fcb in &pipe.entry_filters {
        let mut bind = String::new();
        if let Some(kp) = &fcb.key_param {
            bind.push_str(&format!("const {kp}={k};"));
        }
        if let Some(vp) = &fcb.val_param {
            bind.push_str(&format!("const {vp}={v};"));
        }
        write!(js.code, "{{{bind}if(!(").unwrap();
        js.copy(fcb.body);
        js.code.push_str("))continue;}");
    }

    // Entry-level map (or `[k, v]` if filter-only)
    if let Some(mcb) = &pipe.mapped_entry {
        let mut bind = String::new();
        if let Some(kp) = &mcb.key_param {
            bind.push_str(&format!("const {kp}={k};"));
        }
        if let Some(vp) = &mcb.val_param {
            bind.push_str(&format!("const {vp}={v};"));
        }
        write!(js.code, "let {cur};{{{bind}{cur}=(").unwrap();
        js.copy(mcb.body);
        js.code.push_str(");}");
    } else {
        js.code.push_str(&format!("let {cur}=[{k},{v}];"));
    }

    // Post-map stages
    for stage in &pipe.post_stages {
        js.stage(stage, &cur);
    }

    // Terminal
    match &pipe.terminal {
        ArrayTerminal::ToArray => js.code.push_str(&format!("{out}.push({cur});")),
        ArrayTerminal::Reduce(_) | ArrayTerminal::Some(_) | ArrayTerminal::Every(_)
        | ArrayTerminal::Find(_) | ArrayTerminal::FindIndex(_) | ArrayTerminal::ForEach(_) => {
            js.terminal(&pipe.terminal, &out, &cur, prefix, id);
        }
        ArrayTerminal::Length => js.code.push_str(&format!("{out}++;")),
        ArrayTerminal::SliceTake(_) | ArrayTerminal::Join(_) => {}
    }

    js.code.push('}');

    match &pipe.terminal {
        ArrayTerminal::ToArray | ArrayTerminal::Reduce(_) | ArrayTerminal::Length => {
            js.code.push_str(&format!("return {out};"))
        }
        ArrayTerminal::Some(_) => js.code.push_str("return false;"),
        ArrayTerminal::Every(_) => js.code.push_str("return true;"),
        ArrayTerminal::Find(_) => js.code.push_str("return void 0;"),
        ArrayTerminal::FindIndex(_) => js.code.push_str("return -1;"),
        ArrayTerminal::ForEach(_) | ArrayTerminal::SliceTake(_) | ArrayTerminal::Join(_) => {}
    }

    js.finish(pipe.obj_expr.span())
}

/// Emit loop-fused `Math.max(...arr)` / `Math.min(...arr)` (and `Math.max(...arr.filter/map(...))`)
/// with exact `NaN`, `-0`/`+0`, and sparse-hole semantics!
fn try_emit_math_minmax_spread(
    call: &CallExpression<'_>,
    mut js: Emission<'_>,
    scope: &ScopeStack<'_>,
    has_proxy: bool,
    prefix: &str,
    uid: &mut usize,
) -> Option<String> {
    if scope.is_shadowed("Math") || scope.is_shadowed("Array") || scope.is_shadowed("Object") || scope.is_shadowed("Symbol") {
        return None;
    }
    if call.optional || call.arguments.len() != 1 {
        return None;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if me.optional {
        return None;
    }
    let Expression::Identifier(math_id) = unwrap_parens(&me.object) else {
        return None;
    };
    if math_id.name.as_str() != "Math" {
        return None;
    }
    let op = me.property.name.as_str();
    let is_max = match op {
        "max" => true,
        "min" => false,
        _ => return None,
    };
    let Argument::SpreadElement(sp) = &call.arguments[0] else {
        return None;
    };
    let arg_expr = unwrap_parens(&sp.argument);
    if is_generated_fallback_ident(arg_expr) {
        return None;
    }

    // Unwrap optional `.filter`/`.map` stages on the spread argument!
    let mut rev_stages: Vec<ArrayStage> = Vec::new();
    let mut cur = arg_expr;
    while let Expression::CallExpression(ic) = unwrap_parens(cur) {
        if ic.optional || ic.arguments.len() != 1 {
            break;
        }
        let Expression::StaticMemberExpression(ime) = unwrap_parens(&ic.callee) else {
            break;
        };
        if ime.optional {
            break;
        }
        match ime.property.name.as_str() {
            "map" => {
                let Some(cb) = extract_unary_cb(&ic.arguments[0], scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Map(cb));
                cur = &ime.object;
            }
            "filter" => {
                let Some(cb) = extract_unary_cb(&ic.arguments[0], scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Filter(cb));
                cur = &ime.object;
            }
            _ => break,
        }
    }
    if is_generated_fallback_ident(cur) {
        return None;
    }
    // Audit #17 P0.6 (`df4`): ALWAYS use the zero-alloc deferred-ToNumber cold buffer (`fb`)
    // for single-stage `.map(cb)` (even when `cb` is pure!) so `ToNumber`/`valueOf` on non-number
    // elements NEVER runs before subsequent array element getters (`Object.defineProperty(a, 1, {get})`)!
    let all_pure = rev_stages.iter().all(ArrayStage::is_pure);
    let single_map = rev_stages.len() == 1 && matches!(rev_stages[0], ArrayStage::Map(_));
    if !rev_stages.is_empty() && !all_pure && !single_map {
        return None;
    }
    rev_stages.reverse();

    let id = *uid;
    *uid += 1;
    let a = format!("{prefix}a{id}");
    let i = format!("{prefix}i{id}");
    let n = format!("{prefix}n{id}");
    let acc = format!("{prefix}m{id}");
    let v = format!("{prefix}v{id}");
    let x = format!("{prefix}x{id}");


    let init = if is_max { "-Infinity" } else { "Infinity" };
    let cmp = if is_max { ">" } else { "<" };
    let has_filter = rev_stages.iter().any(|s| matches!(s, ArrayStage::Filter(_)));
    let is_literal_base = matches!(unwrap_parens(cur), Expression::ArrayExpression(_));
    // Audit #17 Round 3 (`4f4377b43c2df325`): Proxy arrays pass `Array.isArray` and prototype
    // checks while observing `get:"map"`/`get:"constructor"`/`has` traps. When `Proxy` is present
    // in the module, only fuse inline array literals.
    if has_proxy && !is_literal_base {
        return None;
    }
    let guard = if is_literal_base {
        format!("!Array.isArray({a})")
    } else if rev_stages.is_empty() {
        format!(
            "!Array.isArray({a})||Object.getOwnPropertyDescriptor({a},Symbol.iterator)!==void 0||Object.getPrototypeOf({a})!==Array.prototype"
        )
    } else {
        let first_method = match rev_stages.last() {
            Some(ArrayStage::Map(_)) => "map",
            Some(ArrayStage::Filter(_)) => "filter",
            Some(ArrayStage::FlatMap(_)) => "flatMap",
            None => "map",
        };
        format!(
            "!Array.isArray({a})||Object.getOwnPropertyDescriptor({a},\"{first_method}\")!==void 0||Object.getOwnPropertyDescriptor({a},\"constructor\")!==void 0||Object.getPrototypeOf({a})!==Array.prototype"
        )
    };

    write!(js.code, "(({a})=>{{if({guard})return Math.{op}(...{a}").unwrap();
    js.copy(Span::new(cur.span().end, arg_expr.span().end));
    write!(js.code, ");let {acc}={init}").unwrap();
    if single_map {
        let fb = format!("{prefix}b{id}");
        let j = format!("{prefix}j{id}");
        let ArrayStage::Map(cb) = &rev_stages[0] else {
            return None;
        };
        // Fast path: all mapped values are `number` -> zero array allocation, zero spread!
        // Cold path: first non-number switches to `fb` so remaining `a[i]` getters & `cb` calls
        // run strictly before any `ToNumber` coercion or `BigInt`/`Symbol` TypeError.
        write!(js.code, ",{fb}=null;for(let {i}=0,{n}={a}.length;{i}<{n};{i}++){{if(!({i} in {a})){{if({fb}){fb}.push(void 0);else {acc}=NaN;continue;}}let {v}={a}[{i}];{{const {p}={v};{v}=(", p = cb.param).unwrap();
        js.callback(cb);
        write!(js.code, ");}}if({fb}){{{fb}.push({v});continue;}}if(typeof {v}!==\"number\"){{{fb}=[{v}];continue;}}if({v}!=={v}){acc}=NaN;else if({v}{cmp}{acc}||({v}===0&&{acc}===0&&1/{v}{cmp}1/{acc})){acc}={v};}}if({fb}){{for(let {j}=0;{j}<{fb}.length;{j}++){{const {x}=+{fb}[{j}];if({x}!=={x}){acc}=NaN;else if({x}{cmp}{acc}||({x}===0&&{acc}===0&&1/{x}{cmp}1/{acc})){acc}={x};}}}}return {acc};").unwrap();
        return Some(js.finish(cur.span()));
    }

    write!(js.code, ";for(let {i}=0,{n}={a}.length;{i}<{n};{i}++){{").unwrap();
    if rev_stages.is_empty() {
        // Direct `Math.max(...a)` spread uses `%ArrayIteratorPrototype%.next` (`Get(a, i)` directly,
        // NOT `HasProperty`): sparse holes read `undefined` -> `+undefined === NaN`, and Proxies
        // with a `has` trap still read `a[i]` cleanly!
        js.code.push_str(&format!("let {v}={a}[{i}];"));
    } else if has_filter {
        // Audit #17 (`a4990bf7955577fd`): `.filter()` checks `HasProperty(a, i)` BEFORE `Get(a, i)`,
        // so a Proxy masking index `i` via `has()` skips index `i` even when `a[i] !== undefined`!
        js.code.push_str(&format!("if(!({i} in {a}))continue;let {v}={a}[{i}];"));
    } else {
        // R12-13 + Audit #17: `.map()` checks `HasProperty(a, i)` BEFORE `Get(a, i)`, preserves
        // holes, and spread converts each hole to `undefined` -> `NaN` without early-exiting!
        js.code.push_str(&format!(
            "if(!({i} in {a})){{{acc}=NaN;continue;}}let {v}={a}[{i}];"
        ));
    }

    for stage in &rev_stages {
        js.stage(stage, &v);
    }

    // R12-13: Exact IEEE-754 Math.max/min semantics: ToNumber EVERY element without early-break
    // on NaN, sticky NaN in `acc` (all comparisons with NaN are false), and -0/+0 tie-break!
    js.code.push_str(&format!(
        "const {x}=+{v};if({x}!=={x}){acc}=NaN;else if({x}{cmp}{acc}||({x}===0&&{acc}===0&&1/{x}{cmp}1/{acc})){acc}={x};"
    ));

    write!(js.code, "}}return {acc};").unwrap();
    Some(js.finish(cur.span()))
}

struct DeforestVisitor<'a, 'o> {
    origins: &'o mut EditOrigins,
    source: &'a str,
    prefix: String,
    fuse_join: bool,
    prealloc_map: bool,
    entries_loop: ObjectEntriesLoop,
    has_proxy: bool,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    compiled_sites: usize,
    uid: usize,
    in_labeled_stmt: bool,
}

impl<'a> Visit<'a> for DeforestVisitor<'a, '_> {
    fn visit_program(&mut self, program: &Program<'a>) {
        // R12-14: Track top-level global shadowing (`const Math = ...`, `const Array = ...`, etc.).
        let mark = self.scope.mark();
        push_stmt_decls(&program.body, &mut self.scope);
        walk::walk_program(self, program);
        self.scope.pop_to(mark);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        // 0. `s.split(sep)...length` streaming cursor fusion
        if let Some(code) = try_emit_split_length(me, Emission::new(self.source, me.span, self.origins), &self.scope, &self.prefix, &mut self.uid) {
            self.edits.push(TextEdit::new(
                me.span.start as usize,
                me.span.end as usize,
                code,
            ));
            self.compiled_sites += 1;
            return;
        }
        if !self.scope.is_shadowed("Array")
            && !self.scope.is_shadowed("Object")
            && let Some(pipe) = match_filter_length(me, self.source, &self.scope)
            && (!self.has_proxy || matches!(unwrap_parens(pipe.base), Expression::ArrayExpression(_))) {
                let code = emit_array_pipeline(&pipe, Emission::new(self.source, me.span, self.origins), &self.prefix, self.prealloc_map, &mut self.uid);
                self.edits.push(TextEdit::new(
                    me.span.start as usize,
                    me.span.end as usize,
                    code,
                ));
                self.compiled_sites += 1;
                return;
            }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_new_expression(&mut self, ne: &oxc_ast::ast::NewExpression<'a>) {
        if !self.scope.is_shadowed("Map")
            && !self.scope.is_shadowed("Array")
            && !self.scope.is_shadowed("Object")
            && !self.scope.is_shadowed("TypeError")
            && let Some(code) = try_emit_new_map_from_array_map(
                ne,
                Emission::new(self.source, ne.span, self.origins),
                &self.scope,
                self.has_proxy,
                &self.prefix,
                &mut self.uid,
            )
        {
            self.edits.push(TextEdit::new(
                ne.span.start as usize,
                ne.span.end as usize,
                code,
            ));
            self.compiled_sites += 1;
            return;
        }
        walk::walk_new_expression(self, ne);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // 0a. `Object.fromEntries(xs.map(x => [k, v]))` fusion
        if !self.scope.is_shadowed("Object")
            && !self.scope.is_shadowed("Array")
            && !self.scope.is_shadowed("TypeError")
            && let Some(code) = try_emit_from_entries_from_array_map(
                call,
                Emission::new(self.source, call.span, self.origins),
                &self.scope,
                self.has_proxy,
                &self.prefix,
                &mut self.uid,
            )
        {
            self.edits.push(TextEdit::new(
                call.span.start as usize,
                call.span.end as usize,
                code,
            ));
            self.compiled_sites += 1;
            return;
        }

        // 0b. `s.split(sep).filter(...).map(...).reduce/forEach/some/every` streaming cursor loop
        if let Some(code) =
            try_emit_split_pipeline_from_call(call, Emission::new(self.source, call.span, self.origins), &self.scope, &self.prefix, &mut self.uid)
        {
            self.edits.push(TextEdit::new(
                call.span.start as usize,
                call.span.end as usize,
                code,
            ));
            self.compiled_sites += 1;
            return;
        }

        // 1. Math.max(...arr) / Math.min(...arr) loop fusion
        if let Some(code) = try_emit_math_minmax_spread(
            call,
            Emission::new(self.source, call.span, self.origins),
            &self.scope,
            self.has_proxy,
            &self.prefix,
            &mut self.uid,
        )
        {
            self.edits.push(TextEdit::new(
                call.span.start as usize,
                call.span.end as usize,
                code,
            ));
            self.compiled_sites += 1;
            return;
        }

        // 2. Zero-tuple `Object.entries(obj).filter/map(...)` fusion
        if !self.scope.is_shadowed("Object")
            && let Some(epipe) = match_entries_pipeline_from_call(call, &self.scope) {
                let code = emit_entries_pipeline(
                    &epipe,
                    Emission::new(self.source, call.span, self.origins),
                    &self.prefix,
                    self.entries_loop,
                    &mut self.uid,
                );
                self.edits.push(TextEdit::new(
                    call.span.start as usize,
                    call.span.end as usize,
                    code,
                ));
                self.compiled_sites += 1;
                return;
            }

        // 3. Array pipeline fusion (`.map().filter().reduce()`, `.some()`, `.find()`, V8 `.join()`, etc.)
        if !self.scope.is_shadowed("Array")
            && !self.scope.is_shadowed("Object")
            && let Some(apipe) = match_array_pipeline_from_call(
                call,
                self.source,
                &self.scope,
                false,
                self.fuse_join,
            )
            && (!self.has_proxy || matches!(unwrap_parens(apipe.base), Expression::ArrayExpression(_))) {
                let code = emit_array_pipeline(&apipe, Emission::new(self.source, call.span, self.origins), &self.prefix, self.prealloc_map, &mut self.uid);
                self.edits.push(TextEdit::new(
                    call.span.start as usize,
                    call.span.end as usize,
                    code,
                ));
                self.compiled_sites += 1;
                return;
            }

        walk::walk_call_expression(self, call);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), is_deforest_tracked_global);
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

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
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

    fn visit_labeled_statement(&mut self, stmt: &oxc_ast::ast::LabeledStatement<'a>) {
        let prev = self.in_labeled_stmt;
        self.in_labeled_stmt = true;
        walk::walk_labeled_statement(self, stmt);
        self.in_labeled_stmt = prev;
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        if !self.in_labeled_stmt
            && !stmt.r#await
            && !self.scope.is_shadowed("Object")
            && let Some(code) = try_emit_for_of_object_entries(
                stmt,
                Emission::new(self.source, stmt.span, self.origins),
                &self.scope,
                &self.prefix,
                &mut self.uid,
            )
        {
            self.edits.push(TextEdit::new(
                stmt.span.start as usize,
                stmt.span.end as usize,
                code,
            ));
            self.compiled_sites += 1;
            return;
        }
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        let prev_lbl = self.in_labeled_stmt;
        self.in_labeled_stmt = false;
        walk::walk_for_of_statement(self, stmt);
        self.in_labeled_stmt = prev_lbl;
        self.scope.pop_to(mark);
    }

    fn visit_class(&mut self, cls: &oxc_ast::ast::Class<'a>) {
        let mark = self.scope.mark();
        if let Some(id) = &cls.id {
            self.scope
                .push_if(id.name.as_str(), is_deforest_tracked_global);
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
}

// ============================================================================
// Memory-Saving Loop Fusions (Track 03):
//   1. `for (const/let [k, v] of Object.entries(o))` -> zero-tuple `for..in` + `hasOwnProperty`
//   2. `new Map(xs.map(x => [k, v]))` / `Object.fromEntries(xs.map(x => [k, v]))`
//   3. `s.split(sep).filter(...).map(...).reduce/forEach/some/every/length` streaming cursor
// ============================================================================

fn try_emit_for_of_object_entries(
    stmt: &oxc_ast::ast::ForOfStatement<'_>,
    mut js: Emission<'_>,
    scope: &ScopeStack<'_>,
    prefix: &str,
    uid: &mut usize,
) -> Option<String> {
    let obj_expr = is_object_entries_call(&stmt.right, scope)?;
    if is_generated_fallback_ident(obj_expr) {
        return None;
    }
    let is_plain_lit = is_plain_getter_free_obj_literal(obj_expr);
    let obj_name = match unwrap_parens(obj_expr) {
        Expression::Identifier(obj_id) => Some(obj_id.name.as_str()),
        _ if is_plain_lit => None,
        _ => return None,
    };

    let ForStatementLeft::VariableDeclaration(vd) = &stmt.left else {
        return None;
    };
    if !matches!(
        vd.kind,
        oxc_ast::ast::VariableDeclarationKind::Const | oxc_ast::ast::VariableDeclarationKind::Let
    ) || vd.declarations.len() != 1
    {
        return None;
    }
    let BindingPattern::ArrayPattern(ap) = &vd.declarations[0].id else {
        return None;
    };
    if ap.rest.is_some() || ap.elements.len() != 2 {
        return None;
    }
    let k_name = match ap.elements[0].as_binding_pattern()? {
        BindingPattern::BindingIdentifier(id) => id.name.as_str(),
        _ => return None,
    };
    let v_name = match ap.elements[1].as_binding_pattern()? {
        BindingPattern::BindingIdentifier(id) => id.name.as_str(),
        _ => return None,
    };
    if k_name == v_name || obj_name.is_some_and(|n| k_name == n || v_name == n) {
        return None;
    }

    // Soundness (Audit #17 follow-up): for an external object `row`, `Object.entries(row)`
    // eagerly snapshots ALL own enumerable property values (running every getter before the
    // loop body executes any coercion like `n += v` / `valueOf()` or mutates external state).
    // Interleaving `for..in` + `getOwnPropertyDescriptor` breaks e.g.
    // `f({ a: { valueOf() { return scale } }, get b() { scale = 7; return 2 } })` (native 9
    // vs interleaved 3), breaks `valueOf()` mutating `row`, breaks Proxy traps, and is 2.4x
    // slower on V8 due to per-key descriptor allocation!
    // - Proven plain getter-free object literals: zero-tuple `for..in` + `hasOwnProperty`.
    // - Arbitrary external objects: snapshot via `Object.entries(row)` once and iterate by
    //   index (eliminating ArrayIterator + destructuring iterator while preserving 100% spec
    //   semantics).
    let mut safe_check = ForOfEntriesBodyCheck {
        obj_name: obj_name.unwrap_or(""),
        safe: true,
    };
    safe_check.visit_statement(&stmt.body);
    if !safe_check.safe {
        return None;
    }

    let id = *uid;
    *uid += 1;
    let kind = if vd.kind == oxc_ast::ast::VariableDeclarationKind::Const {
        "const"
    } else {
        "let"
    };
    if is_plain_lit {
        let o = format!("{prefix}o{id}");
        let k = format!("{prefix}k{id}");
        write!(js.code, "{{const {o}=").unwrap();
        js.copy(obj_expr.span());
        write!(
            js.code,
            ";for(const {k} in {o}){{if(!Object.prototype.hasOwnProperty.call({o},{k}))continue;{kind} {k_name}={k},{v_name}={o}[{k}];"
        )
        .unwrap();
        js.copy(stmt.body.span());
        js.code.push_str("}}");
        Some(js.code)
    } else {
        let es = format!("{prefix}es{id}");
        let ei = format!("{prefix}ei{id}");
        let en = format!("{prefix}en{id}");
        let ep = format!("{prefix}ep{id}");
        let obj = obj_name?;
        write!(
            js.code,
            "{{const {es}=Object.entries({obj});for(let {ei}=0,{en}={es}.length;{ei}<{en};{ei}++){{const {ep}={es}[{ei}];{kind} {k_name}={ep}[0],{v_name}={ep}[1];"
        )
        .unwrap();
        js.copy(stmt.body.span());
        js.code.push_str("}}");
        Some(js.code)
    }
}

struct ForOfEntriesBodyCheck<'a> {
    obj_name: &'a str,
    safe: bool,
}

impl<'a> Visit<'a> for ForOfEntriesBodyCheck<'a> {
    fn visit_call_expression(&mut self, _call: &CallExpression<'a>) {
        self.safe = false;
    }
    fn visit_new_expression(&mut self, _ne: &oxc_ast::ast::NewExpression<'a>) {
        self.safe = false;
    }
    fn visit_await_expression(&mut self, _aw: &oxc_ast::ast::AwaitExpression<'a>) {
        self.safe = false;
    }
    fn visit_yield_expression(&mut self, _y: &oxc_ast::ast::YieldExpression<'a>) {
        self.safe = false;
    }
    fn visit_break_statement(&mut self, _b: &oxc_ast::ast::BreakStatement<'a>) {
        self.safe = false;
    }
    fn visit_return_statement(&mut self, _r: &oxc_ast::ast::ReturnStatement<'a>) {
        self.safe = false;
    }
    fn visit_throw_statement(&mut self, _t: &oxc_ast::ast::ThrowStatement<'a>) {
        self.safe = false;
    }
    fn visit_unary_expression(&mut self, u: &oxc_ast::ast::UnaryExpression<'a>) {
        if matches!(u.operator, UnaryOperator::Delete) {
            self.safe = false;
            return;
        }
        walk::walk_unary_expression(self, u);
    }
    fn visit_assignment_expression(&mut self, assign: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &assign.left {
            oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.obj_name =>
            {
                self.safe = false;
                return;
            }
            oxc_ast::ast::AssignmentTarget::StaticMemberExpression(me)
                if matches!(unwrap_parens(&me.object), Expression::Identifier(id) if id.name.as_str() == self.obj_name) =>
            {
                self.safe = false;
                return;
            }
            oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(me)
                if matches!(unwrap_parens(&me.object), Expression::Identifier(id) if id.name.as_str() == self.obj_name) =>
            {
                self.safe = false;
                return;
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, assign);
    }
}

struct PairMapCb {
    param: String,
    key: Span,
    val: Span,
}

fn extract_pair_map_cb(arg: &Argument<'_>) -> Option<PairMapCb> {
    let expr = arg.as_expression()?;
    let Expression::ArrowFunctionExpression(arrow) = unwrap_parens(expr) else {
        return None;
    };
    if arrow.r#async || arrow.params.rest.is_some() || arrow.params.items.len() != 1 {
        return None;
    }
    let BindingPattern::BindingIdentifier(pid) = &arrow.params.items[0].pattern else {
        return None;
    };
    let body_expr = unwrap_parens(arrow.body.as_expression()?);
    let Expression::ArrayExpression(arr) = body_expr else {
        return None;
    };
    if arr.elements.len() != 2 {
        return None;
    }
    let k_expr = arr.elements[0].as_expression()?;
    let v_expr = arr.elements[1].as_expression()?;
    if !is_safe_inline_expr(k_expr) || !is_safe_inline_expr(v_expr) {
        return None;
    }
    Some(PairMapCb {
        param: pid.name.as_str().to_string(),
        key: k_expr.span(),
        val: v_expr.span(),
    })
}

fn match_array_to_pair_pipeline<'a>(
    arg_expr: &'a Expression<'a>,
    scope: &ScopeStack<'_>,
) -> Option<(&'a Expression<'a>, Vec<ArrayStage>, PairMapCb, Span)> {
    let Expression::CallExpression(map_call) = unwrap_parens(arg_expr) else {
        return None;
    };
    if map_call.optional || map_call.arguments.len() != 1 {
        return None;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&map_call.callee) else {
        return None;
    };
    if me.optional || me.property.name.as_str() != "map" {
        return None;
    }
    let pair_cb = extract_pair_map_cb(&map_call.arguments[0])?;

    let mut rev_stages = Vec::new();
    let mut cur: &'a Expression<'a> = &me.object;
    while let Expression::CallExpression(ic) = unwrap_parens(cur) {
        if ic.optional || ic.arguments.len() != 1 {
            break;
        }
        let Expression::StaticMemberExpression(ime) = unwrap_parens(&ic.callee) else {
            break;
        };
        if ime.optional {
            break;
        }
        match ime.property.name.as_str() {
            "map" => {
                let Some(cb) = extract_unary_cb(&ic.arguments[0], scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Map(cb));
                cur = &ime.object;
            }
            "filter" => {
                let Some(cb) = extract_unary_cb(&ic.arguments[0], scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Filter(cb));
                cur = &ime.object;
            }
            _ => break,
        }
    }
    if is_generated_fallback_ident(cur) {
        return None;
    }
    rev_stages.reverse();
    let tail = Span::new(cur.span().end, arg_expr.span().end);
    Some((cur, rev_stages, pair_cb, tail))
}

struct PairPipeline<'a> {
    base: &'a Expression<'a>,
    stages: Vec<ArrayStage>,
    pair_cb: PairMapCb,
    tail: Span,
}

fn emit_pair_pipeline(
    pipe: &PairPipeline<'_>,
    is_map: bool,
    mut js: Emission<'_>,
    prefix: &str,
    uid: &mut usize,
) -> String {
    let base = pipe.base;
    let stages = &pipe.stages;
    let pair_cb = &pipe.pair_cb;
    let id = *uid;
    *uid += 1;
    let a = format!("{prefix}a{id}");
    let i = format!("{prefix}i{id}");
    let n = format!("{prefix}n{id}");
    let v = format!("{prefix}v{id}");
    let out = format!("{prefix}o{id}");
    let pk = format!("{prefix}k{id}");
    let pv = format!("{prefix}w{id}");

    let has_filter = stages.iter().any(|s| matches!(s, ArrayStage::Filter(_)));
    let hole_handler = if has_filter {
        "continue;"
    } else {
        "throw new TypeError(\"Iterator value undefined is not an entry object\");"
    };

    let guard = if matches!(unwrap_parens(pipe.base), Expression::ArrayExpression(_)) {
        format!("!Array.isArray({a})")
    } else {
        let first_method = match stages.first() {
            Some(ArrayStage::Map(_)) => "map",
            Some(ArrayStage::Filter(_)) => "filter",
            Some(ArrayStage::FlatMap(_)) => "flatMap",
            None => "map",
        };
        format!(
            "!Array.isArray({a})||Object.getOwnPropertyDescriptor({a},\"{first_method}\")!==void 0||Object.getOwnPropertyDescriptor({a},\"constructor\")!==void 0||Object.getPrototypeOf({a})!==Array.prototype"
        )
    };
    let fallback = if is_map { "new Map" } else { "Object.fromEntries" };
    let init = if is_map { "new Map()" } else { "{}" };
    write!(js.code, "(({a})=>{{if({guard})return {fallback}({a}").unwrap();
    js.copy(pipe.tail);
    write!(js.code, ");const {out}={init};for(let {i}=0,{n}={a}.length;{i}<{n};{i}++){{").unwrap();
    write!(js.code, "let {v}={a}[{i}];if({v}===void 0&&!({i} in {a})){hole_handler}").unwrap();
    for stage in stages {
        js.stage(stage, &v);
    }
    if is_map {
        write!(js.code, "{{const {}={v};{out}.set((", pair_cb.param).unwrap();
        js.copy(pair_cb.key);
        js.code.push_str("),(");
        js.copy(pair_cb.val);
        js.code.push_str("));}");
    } else {
        write!(js.code, "{{const {}={v}, {pk}=(", pair_cb.param).unwrap();
        js.copy(pair_cb.key);
        write!(js.code, "), {pv}=(").unwrap();
        js.copy(pair_cb.val);
        write!(js.code, ");if({pk}===\"__proto__\")Object.defineProperty({out},{pk},{{value:{pv},enumerable:true,writable:true,configurable:true}});else {out}[{pk}]={pv};}}").unwrap();
    }
    write!(js.code, "}}return {out};").unwrap();
    js.finish(base.span())
}

fn try_emit_new_map_from_array_map(
    ne: &oxc_ast::ast::NewExpression<'_>,
    js: Emission<'_>,
    scope: &ScopeStack<'_>,
    has_proxy: bool,
    prefix: &str,
    uid: &mut usize,
) -> Option<String> {
    let Expression::Identifier(id) = unwrap_parens(&ne.callee) else {
        return None;
    };
    if id.name.as_str() != "Map" || ne.arguments.len() != 1 {
        return None;
    }
    let arg_expr = ne.arguments[0].as_expression()?;
    let (base, stages, pair_cb, tail) = match_array_to_pair_pipeline(arg_expr, scope)?;
    if has_proxy && !matches!(unwrap_parens(base), Expression::ArrayExpression(_)) {
        return None;
    }
    let pipe = PairPipeline { base, stages, pair_cb, tail };
    Some(emit_pair_pipeline(&pipe, true, js, prefix, uid))
}

fn try_emit_from_entries_from_array_map(
    call: &CallExpression<'_>,
    js: Emission<'_>,
    scope: &ScopeStack<'_>,
    has_proxy: bool,
    prefix: &str,
    uid: &mut usize,
) -> Option<String> {
    if call.optional || call.arguments.len() != 1 {
        return None;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if me.optional || me.property.name.as_str() != "fromEntries" {
        return None;
    }
    let Expression::Identifier(id) = unwrap_parens(&me.object) else {
        return None;
    };
    if id.name.as_str() != "Object" {
        return None;
    }
    let arg_expr = call.arguments[0].as_expression()?;
    let (base, stages, pair_cb, tail) = match_array_to_pair_pipeline(arg_expr, scope)?;
    if has_proxy && !matches!(unwrap_parens(base), Expression::ArrayExpression(_)) {
        return None;
    }
    let pipe = PairPipeline { base, stages, pair_cb, tail };
    Some(emit_pair_pipeline(&pipe, false, js, prefix, uid))
}

struct SplitPipeline<'a> {
    str_expr: &'a Expression<'a>,
    sep_raw: String,
    sep_utf16_len: usize,
    stages: Vec<ArrayStage>,
    terminal: ArrayTerminal,
    tail: Span,
}

fn match_split_base<'a>(
    expr: &'a Expression<'a>,
    source: &str,
) -> Option<(&'a Expression<'a>, String, usize)> {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return None;
    };
    if call.optional || call.arguments.len() != 1 {
        return None;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if me.optional || me.property.name.as_str() != "split" {
        return None;
    }
    let arg = call.arguments[0].as_expression()?;
    let Expression::StringLiteral(sl) = unwrap_parens(arg) else {
        return None;
    };
    let sep = sl.value.as_str()?;
    if sep.is_empty() {
        return None;
    }
    if is_generated_fallback_ident(&me.object) {
        return None;
    }
    let sep_raw = span_text(source, sl.span).to_string();
    let sep_utf16_len = sep.encode_utf16().count();
    Some((&me.object, sep_raw, sep_utf16_len))
}

fn try_emit_split_length(
    me: &oxc_ast::ast::StaticMemberExpression<'_>,
    js: Emission<'_>,
    scope: &ScopeStack<'_>,
    prefix: &str,
    uid: &mut usize,
) -> Option<String> {
    if me.optional || me.property.name.as_str() != "length" {
        return None;
    }
    let mut rev_stages = Vec::new();
    let mut cur = &me.object;
    while let Expression::CallExpression(ic) = unwrap_parens(cur) {
        if ic.optional || ic.arguments.len() != 1 {
            break;
        }
        let Expression::StaticMemberExpression(ime) = unwrap_parens(&ic.callee) else {
            break;
        };
        if ime.optional {
            break;
        }
        match ime.property.name.as_str() {
            "filter" => {
                let cb = extract_unary_cb(&ic.arguments[0], scope)?;
                rev_stages.push(ArrayStage::Filter(cb));
                cur = &ime.object;
            }
            "map" => {
                let cb = extract_unary_cb(&ic.arguments[0], scope)?;
                rev_stages.push(ArrayStage::Map(cb));
                cur = &ime.object;
            }
            _ => break,
        }
    }
    if rev_stages.is_empty() {
        return None;
    }
    let (str_expr, sep_raw, sep_utf16_len) = match_split_base(cur, js.source)?;
    rev_stages.reverse();
    let tail = Span::new(str_expr.span().end, js.edit.end);
    Some(emit_split_pipeline(
        &SplitPipeline {
            str_expr,
            sep_raw,
            sep_utf16_len,
            stages: rev_stages,
            terminal: ArrayTerminal::Length,
            tail,
        },
        js,
        prefix,
        uid,
    ))
}

fn try_emit_split_pipeline_from_call(
    call: &CallExpression<'_>,
    js: Emission<'_>,
    scope: &ScopeStack<'_>,
    prefix: &str,
    uid: &mut usize,
) -> Option<String> {
    if call.optional {
        return None;
    }
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if me.optional {
        return None;
    }

    let mut rev_stages = Vec::new();
    let terminal = match me.property.name.as_str() {
        "reduce" if call.arguments.len() == 2 => {
            let rcb = extract_reduce_cb(call)?;
            ArrayTerminal::Reduce(rcb)
        }
        "some" if call.arguments.len() == 1 => {
            ArrayTerminal::Some(extract_unary_cb(&call.arguments[0], scope)?)
        }
        "every" if call.arguments.len() == 1 => {
            ArrayTerminal::Every(extract_unary_cb(&call.arguments[0], scope)?)
        }
        "forEach" if call.arguments.len() == 1 => {
            ArrayTerminal::ForEach(extract_unary_cb(&call.arguments[0], scope)?)
        }
        "filter" if call.arguments.len() == 1 => {
            rev_stages.push(ArrayStage::Filter(extract_unary_cb(
                &call.arguments[0],
                scope,
            )?));
            ArrayTerminal::ToArray
        }
        "map" if call.arguments.len() == 1 => {
            rev_stages.push(ArrayStage::Map(extract_unary_cb(
                &call.arguments[0],
                scope,
            )?));
            ArrayTerminal::ToArray
        }
        _ => return None,
    };

    let mut cur = &me.object;
    while let Expression::CallExpression(ic) = unwrap_parens(cur) {
        if ic.optional || ic.arguments.len() != 1 {
            break;
        }
        let Expression::StaticMemberExpression(ime) = unwrap_parens(&ic.callee) else {
            break;
        };
        if ime.optional {
            break;
        }
        match ime.property.name.as_str() {
            "filter" => {
                let cb = extract_unary_cb(&ic.arguments[0], scope)?;
                rev_stages.push(ArrayStage::Filter(cb));
                cur = &ime.object;
            }
            "map" => {
                let cb = extract_unary_cb(&ic.arguments[0], scope)?;
                rev_stages.push(ArrayStage::Map(cb));
                cur = &ime.object;
            }
            _ => break,
        }
    }

    let (str_expr, sep_raw, sep_utf16_len) = match_split_base(cur, js.source)?;
    rev_stages.reverse();
    let tail = Span::new(str_expr.span().end, js.edit.end);
    Some(emit_split_pipeline(
        &SplitPipeline {
            str_expr,
            sep_raw,
            sep_utf16_len,
            stages: rev_stages,
            terminal,
            tail,
        },
        js,
        prefix,
        uid,
    ))
}

fn emit_split_pipeline(
    pipe: &SplitPipeline<'_>,
    mut js: Emission<'_>,
    prefix: &str,
    uid: &mut usize,
) -> String {
    let id = *uid;
    *uid += 1;
    let s = format!("{prefix}s{id}");
    let pos = format!("{prefix}p{id}");
    let len = format!("{prefix}l{id}");
    let done = format!("{prefix}d{id}");
    let st = format!("{prefix}t{id}");
    let ix = format!("{prefix}x{id}");
    let en = format!("{prefix}e{id}");
    let v = format!("{prefix}v{id}");
    let out = format!("{prefix}o{id}");

    write!(js.code, "(({s})=>{{if(typeof {s}!==\"string\")return {s}").unwrap();
    js.copy(pipe.tail);
    js.code.push(';');
    match &pipe.terminal {
        ArrayTerminal::ToArray => write!(js.code, "const {out}=[];").unwrap(),
        ArrayTerminal::Length => write!(js.code, "let {out}=0;").unwrap(),
        ArrayTerminal::Reduce(cb) => js.reduce_init(cb, &out),
        _ => {}
    }
    write!(
        js.code,
        "for(let {pos}=0,{len}={s}.length,{done}=false;!{done};){{const {st}={pos},{ix}={s}.indexOf({sep},{st}),{en}={ix}===-1?({done}=true,{len}):({pos}={ix}+{slen},{ix});let {v}={s}.slice({st},{en});",
        sep = pipe.sep_raw,
        slen = pipe.sep_utf16_len,
    ).unwrap();
    for stage in &pipe.stages {
        js.stage(stage, &v);
    }
    match &pipe.terminal {
        ArrayTerminal::ToArray => write!(js.code, "{out}.push({v});").unwrap(),
        ArrayTerminal::Length => write!(js.code, "{out}++;").unwrap(),
        ArrayTerminal::ForEach(cb) => {
            write!(js.code, "{{const {}={v};void(", cb.param).unwrap();
            js.callback(cb);
            js.code.push_str(");}");
        }
        term => js.terminal(term, &out, &v, prefix, id),
    }
    js.code.push('}');
    match pipe.terminal {
        ArrayTerminal::ToArray | ArrayTerminal::Length | ArrayTerminal::Reduce(_) => {
            write!(js.code, "return {out};").unwrap();
        }
        ArrayTerminal::Some(_) => js.code.push_str("return false;"),
        ArrayTerminal::Every(_) => js.code.push_str("return true;"),
        ArrayTerminal::ForEach(_) => {}
        _ => unreachable!(),
    }
    js.finish(pipe.str_expr.span())
}
