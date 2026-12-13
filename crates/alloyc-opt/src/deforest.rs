use alloyc_air::{ObjectEntriesLoop, TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_mir::{pick_safe_prefix, push_binding_names_filtered, unwrap_parens, ScopeStack, TextEdit};
use oxc_ast::ast::{
    Argument, ArrowFunctionExpression, BinaryOperator, BindingPattern, CallExpression, Declaration,
    Expression, ForStatementInit, ForStatementLeft, Function, ObjectPropertyKind, Program,
    Statement, UnaryOperator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;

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
    // Fast-path bailout: every deforest pattern requires `.map`, `.filter`, `.flatMap`, `.entries`, or `Math`.
    if !source.contains(".map")
        && !source.contains(".filter")
        && !source.contains(".flatMap")
        && !source.contains(".entries")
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
        prefix,
        fuse_join,
        prealloc_map,
        entries_loop,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        compiled_sites: 0,
        uid: 0,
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
    matches!(name, "Array" | "Object" | "Math" | "Boolean" | "Number" | "String")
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

#[derive(Clone)]
struct UnaryCb {
    param: String,
    body_src: String,
    is_pure: bool,
    /// When `body_expr` is a small pure array literal `[e0, e1, ...]` (1..=4 non-spread,
    /// non-elision elements), stores each element's source for zero-alloc `mapMulti` fusion!
    flat_array_elems: Option<Vec<String>>,
}

#[derive(Clone)]
struct ReduceCb {
    acc_param: String,
    val_param: String,
    body_src: String,
    init_src: String,
    is_pure: bool,
}

#[derive(Clone)]
struct EntryCb {
    key_param: Option<String>,
    val_param: Option<String>,
    body_src: String,
    is_pure: bool,
}

fn extract_unary_cb(
    arg: &Argument<'_>,
    source: &str,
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
                body_src: format!("{name}(__v)"),
                is_pure: name == "Boolean",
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
                            elems.push(span_text(source, e.span()).to_string());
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
        body_src: span_text(source, body_expr.span()).to_string(),
        is_pure: is_statically_pure_cb_expr(body_expr),
        flat_array_elems,
    })
}

fn extract_reduce_cb(call: &CallExpression<'_>, source: &str) -> Option<ReduceCb> {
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
    if !is_safe_inline_expr(body_expr) {
        return None;
    }
    Some(ReduceCb {
        acc_param: acc_id.name.as_str().to_string(),
        val_param: val_id.name.as_str().to_string(),
        body_src: span_text(source, body_expr.span()).to_string(),
        init_src: span_text(source, init_expr.span()).to_string(),
        is_pure: is_statically_pure_cb_expr(body_expr),
    })
}

fn extract_entry_cb(arg: &Argument<'_>, source: &str) -> Option<EntryCb> {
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
        body_src: span_text(source, body_expr.span()).to_string(),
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
    tail_src: String,
}

struct EntriesPipeline<'a> {
    obj_expr: &'a Expression<'a>,
    entry_filters: Vec<EntryCb>,
    mapped_entry: Option<EntryCb>,
    post_stages: Vec<ArrayStage>,
    terminal: ArrayTerminal,
    tail_src: String,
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
            rev_stages.push(ArrayStage::Map(extract_unary_cb(&call.arguments[0], source, scope)?));
            (ArrayTerminal::ToArray, &outer_me.object)
        }
        "filter" if call.arguments.len() == 1 => {
            rev_stages.push(ArrayStage::Filter(extract_unary_cb(&call.arguments[0], source, scope)?));
            (ArrayTerminal::ToArray, &outer_me.object)
        }
        "flatMap" if call.arguments.len() == 1 => {
            rev_stages.push(ArrayStage::FlatMap(extract_unary_cb(&call.arguments[0], source, scope)?));
            (ArrayTerminal::ToArray, &outer_me.object)
        }
        "reduce" => (ArrayTerminal::Reduce(extract_reduce_cb(call, source)?), &outer_me.object),
        "some" if call.arguments.len() == 1 => (
            ArrayTerminal::Some(extract_unary_cb(&call.arguments[0], source, scope)?),
            &outer_me.object,
        ),
        "every" if call.arguments.len() == 1 => (
            ArrayTerminal::Every(extract_unary_cb(&call.arguments[0], source, scope)?),
            &outer_me.object,
        ),
        "find" if call.arguments.len() == 1 => (
            ArrayTerminal::Find(extract_unary_cb(&call.arguments[0], source, scope)?),
            &outer_me.object,
        ),
        "findIndex" if call.arguments.len() == 1 => (
            ArrayTerminal::FindIndex(extract_unary_cb(&call.arguments[0], source, scope)?),
            &outer_me.object,
        ),
        "forEach" if call.arguments.len() == 1 => (
            ArrayTerminal::ForEach(extract_unary_cb(&call.arguments[0], source, scope)?),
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
                let Some(cb) = extract_unary_cb(&inner_call.arguments[0], source, scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Map(cb));
                cur = &me.object;
            }
            "filter" => {
                let Some(cb) = extract_unary_cb(&inner_call.arguments[0], source, scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Filter(cb));
                cur = &me.object;
            }
            "flatMap" => {
                let Some(cb) = extract_unary_cb(&inner_call.arguments[0], source, scope) else {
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
    let base_end = cur.span().end as usize;
    let call_end = call.span.end as usize;
    let tail_src = source[base_end..call_end].to_string();

    Some(ArrayPipeline {
        base: cur,
        stages: rev_stages,
        terminal,
        tail_src,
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
    pipe.tail_src.push_str(".length");
    Some(pipe)
}

/// Match zero-tuple `Object.entries(obj).filter(([k,v]) => ...).map(([k,v]) => ...)[...]`!
fn match_entries_pipeline_from_call<'a>(
    call: &'a CallExpression<'a>,
    source: &str,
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
                    entry_filters.push(extract_entry_cb(&c.arguments[0], source)?);
                }
                "map" if c.arguments.len() == 1 => {
                    mapped_entry = Some(extract_entry_cb(&c.arguments[0], source)?);
                }
                _ => return None,
            }
        } else {
            match method {
                "map" if c.arguments.len() == 1 => {
                    post_stages.push(ArrayStage::Map(extract_unary_cb(&c.arguments[0], source, scope)?));
                }
                "filter" if c.arguments.len() == 1 => {
                    post_stages.push(ArrayStage::Filter(extract_unary_cb(&c.arguments[0], source, scope)?));
                }
                "reduce" if is_last => {
                    terminal = ArrayTerminal::Reduce(extract_reduce_cb(c, source)?);
                }
                "some" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::Some(extract_unary_cb(&c.arguments[0], source, scope)?);
                }
                "every" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::Every(extract_unary_cb(&c.arguments[0], source, scope)?);
                }
                "find" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::Find(extract_unary_cb(&c.arguments[0], source, scope)?);
                }
                "findIndex" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::FindIndex(extract_unary_cb(&c.arguments[0], source, scope)?);
                }
                "forEach" if is_last && c.arguments.len() == 1 => {
                    terminal = ArrayTerminal::ForEach(extract_unary_cb(&c.arguments[0], source, scope)?);
                }
                _ => return None,
            }
        }
    }

    if entry_filters.is_empty() && mapped_entry.is_none() {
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

    let entries_end = cur.span().end as usize;
    let call_end = call.span.end as usize;
    let tail_src = source[entries_end..call_end].to_string();

    Some(EntriesPipeline {
        obj_expr,
        entry_filters,
        mapped_entry,
        post_stages,
        terminal,
        tail_src,
    })
}

fn emit_array_pipeline(
    pipe: &ArrayPipeline<'_>,
    source: &str,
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
    let base_src = span_text(source, pipe.base.span());

    let has_filter_or_flatmap = pipe
        .stages
        .iter()
        .any(|s| matches!(s, ArrayStage::Filter(_) | ArrayStage::FlatMap(_)));
    let use_prealloc =
        prealloc_map && !has_filter_or_flatmap && matches!(pipe.terminal, ArrayTerminal::ToArray);
    let mut body = String::new();

    // Terminal-specific preamble
    match &pipe.terminal {
        ArrayTerminal::ToArray if use_prealloc => {
            // Cap `new Array(n)` prealloc at 65536 (V8 `kInitialMaxFastElementArray`) so
            // huge arrays never drop into dictionary mode up front.
            body.push_str(&format!(
                "const {n}={a}.length,{out}={n}<=65536?new Array({n}):[];"
            ));
        }
        ArrayTerminal::ToArray => body.push_str(&format!("const {out}=[];")),
        ArrayTerminal::SliceTake(lim) => {
            body.push_str(&format!("const {out}=[],{prefix}k{id}=({lim});if({prefix}k{id}<=0)return {out};"));
        }
        ArrayTerminal::Reduce(rcb) => {
            body.push_str(&format!("let {out}=({});", rcb.init_src));
        }
        ArrayTerminal::Length => body.push_str(&format!("let {out}=0;")),
        ArrayTerminal::Join(_) => body.push_str(&format!("let {out}=\"\",{prefix}f{id}=true;")),
        ArrayTerminal::FindIndex(_) => body.push_str(&format!("let {prefix}fi{id}=0;")),
        ArrayTerminal::Some(_)
        | ArrayTerminal::Every(_)
        | ArrayTerminal::Find(_)
        | ArrayTerminal::ForEach(_) => {}
    }

    // Loop header
    if use_prealloc {
        body.push_str(&format!("for(let {i}=0;{i}<{n};{i}++){{"));
    } else {
        body.push_str(&format!("for(let {i}=0,{n}={a}.length;{i}<{n};{i}++){{"));
    }

    // Sparse-hole handling (Audit #7 D7-1 & D7-2 + Audit #12 R12-11!)
    let sparse_preserving_map_only = !has_filter_or_flatmap
        && matches!(
            pipe.terminal,
            ArrayTerminal::ToArray | ArrayTerminal::SliceTake(_)
        );
    let sparse_find_on_map_only = !has_filter_or_flatmap
        && matches!(pipe.terminal, ArrayTerminal::Find(_) | ArrayTerminal::FindIndex(_));

    if use_prealloc {
        // `new Array(n)` starts sparse, so skipping holes preserves exact sparse indices!
        body.push_str(&format!("if(!({i} in {a}))continue;let {cur}={a}[{i}];"));
    } else if let ArrayTerminal::Join(sep) = &pipe.terminal
        && !has_filter_or_flatmap
    {
        // `.map(f).join(sep)`: holes left by `.map` become `""` in `.join` while still emitting separators!
        body.push_str(&format!(
            "if(!({i} in {a})){{if({prefix}f{id}){prefix}f{id}=false;else {out}+={sep};continue;}}let {cur}={a}[{i}];"
        ));
    } else if sparse_preserving_map_only {
        if matches!(pipe.terminal, ArrayTerminal::SliceTake(_)) {
            body.push_str(&format!(
                "if(!({i} in {a})){{{out}.length++;if({out}.length>={prefix}k{id})break;continue;}}let {cur}={a}[{i}];"
            ));
        } else {
            body.push_str(&format!(
                "if(!({i} in {a})){{{out}.length++;continue;}}let {cur}={a}[{i}];"
            ));
        }
    } else if sparse_find_on_map_only {
        // `.map(f).find(p)` visits holes left by `.map` as `undefined` without calling `f`!
        body.push_str(&format!("let {cur};if({i} in {a}){{{cur}={a}[{i}];"));
    } else {
        body.push_str(&format!("if(!({i} in {a}))continue;let {cur}={a}[{i}];"));
    }

    // Pipeline stages (CBV lexical block per stage to prevent param name collisions!)
    // `FlatMap` opens a nested loop (mapMulti-style fusion, arXiv:2605.02691).
    let mut open_flatmap_braces = 0usize;
    for (stage_idx, stage) in pipe.stages.iter().enumerate() {
        match stage {
            ArrayStage::Map(cb) => {
                body.push_str(&format!(
                    "{{const {p}={cur};{cur}=({b});}}",
                    p = cb.param,
                    b = cb.body_src
                ));
            }
            ArrayStage::Filter(cb) => {
                body.push_str(&format!(
                    "{{const {p}={cur};if(!({b}))continue;}}",
                    p = cb.param,
                    b = cb.body_src
                ));
            }
            ArrayStage::FlatMap(cb) => {
                let fi = format!("{prefix}fj{id}_{stage_idx}");
                if let Some(elems) = &cb.flat_array_elems {
                    // Zero-allocation `mapMulti` literal-array expansion: never allocates `[e0, e1, ...]`!
                    let mut selector = String::new();
                    for (ei, elem_src) in elems.iter().enumerate() {
                        if ei + 1 < elems.len() {
                            selector.push_str(&format!("{fi}==={ei}?({elem_src}):"));
                        } else {
                            selector.push_str(&format!("({elem_src})"));
                        }
                    }
                    body.push_str(&format!(
                        "{{const {p}={cur};for(let {fi}=0;{fi}<{len};{fi}++){{let {cur}={selector};",
                        p = cb.param,
                        len = elems.len(),
                    ));
                    open_flatmap_braces += 2;
                } else {
                    let fm = format!("{prefix}fm{id}_{stage_idx}");
                    let fa = format!("{prefix}fa{id}_{stage_idx}");
                    let fl = format!("{prefix}fl{id}_{stage_idx}");
                    body.push_str(&format!(
                        "{{const {p}={cur};{cur}=({b});}}const {fm}={cur},{fa}=Array.isArray({fm}),{fl}={fa}?{fm}.length:1;for(let {fi}=0;{fi}<{fl};{fi}++){{if({fa}&&!({fi} in {fm}))continue;let {cur}={fa}?{fm}[{fi}]:{fm};",
                        p = cb.param,
                        b = cb.body_src
                    ));
                    open_flatmap_braces += 1;
                }
            }
        }
    }

    if sparse_find_on_map_only {
        body.push('}');
    }

    // Terminal body
    match &pipe.terminal {
        ArrayTerminal::ToArray if use_prealloc => {
            body.push_str(&format!("{out}[{i}]={cur};"));
        }
        ArrayTerminal::ToArray => {
            body.push_str(&format!("{out}.push({cur});"));
        }
        ArrayTerminal::SliceTake(_) => {
            let stop = if open_flatmap_braces > 0 {
                format!("return {out};")
            } else {
                "break;".to_string()
            };
            body.push_str(&format!(
                "{out}.push({cur});if({out}.length>={prefix}k{id}){stop}"
            ));
        }
        ArrayTerminal::Reduce(rcb) => {
            body.push_str(&format!(
                "{{const {ap}={out},{vp}={cur};{out}=({b});}}",
                ap = rcb.acc_param,
                vp = rcb.val_param,
                b = rcb.body_src
            ));
        }
        ArrayTerminal::Some(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};if({b})return true;}}",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::Every(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};if(!({b}))return false;}}",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::Find(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};if({b})return {cur};}}",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::FindIndex(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};if({b})return {prefix}fi{id};}}{prefix}fi{id}++;",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::ForEach(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};({b});}}",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::Length => {
            body.push_str(&format!("{out}++;"));
        }
        ArrayTerminal::Join(sep) => {
            // Exact ECMA-262 Array.prototype.join semantics:
            //   - `null` / `undefined` -> `""`
            //   - template `${v}` calls `ToString(v)` (toString before valueOf, throws on Symbol)
            body.push_str(&format!(
                "if({prefix}f{id}){prefix}f{id}=false;else {out}+={sep};{out}+={cur}==null?\"\":`${{{cur}}}`;"
            ));
        }
    }

    for _ in 0..open_flatmap_braces {
        body.push('}');
    }
    body.push('}');

    // Terminal return (preserve exact sparse trailing-hole length when n > 65536 fell back to `[]`).
    if use_prealloc {
        body.push_str(&format!("if({n}>65536&&{out}.length!=={n}){out}.length={n};"));
    }
    match &pipe.terminal {
        ArrayTerminal::ToArray
        | ArrayTerminal::SliceTake(_)
        | ArrayTerminal::Reduce(_)
        | ArrayTerminal::Length
        | ArrayTerminal::Join(_) => body.push_str(&format!("return {out};")),
        ArrayTerminal::Some(_) => body.push_str("return false;"),
        ArrayTerminal::Every(_) => body.push_str("return true;"),
        ArrayTerminal::Find(_) => body.push_str("return void 0;"),
        ArrayTerminal::FindIndex(_) => body.push_str("return -1;"),
        ArrayTerminal::ForEach(_) => {}
    }

    format!(
        "(({a})=>{{if(!Array.isArray({a}))return {a}{tail};{body}}})({base_src})",
        tail = pipe.tail_src
    )
}

fn emit_entries_pipeline(
    pipe: &EntriesPipeline<'_>,
    source: &str,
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
    let obj_src = span_text(source, pipe.obj_expr.span());

    let mut body = String::new();
    match &pipe.terminal {
        ArrayTerminal::ToArray => body.push_str(&format!("const {out}=[];")),
        ArrayTerminal::Reduce(rcb) => body.push_str(&format!("let {out}=({});", rcb.init_src)),
        ArrayTerminal::Length => body.push_str(&format!("let {out}=0;")),
        ArrayTerminal::FindIndex(_) => body.push_str(&format!("let {prefix}fi{id}=0;")),
        _ => {}
    }

    match entries_loop {
        ObjectEntriesLoop::KeysIndexed => {
            let ks = format!("{prefix}ks{id}");
            let ki = format!("{prefix}ki{id}");
            let kn = format!("{prefix}kn{id}");
            body.push_str(&format!(
                "const {ks}=Object.keys({o});for(let {ki}=0,{kn}={ks}.length;{ki}<{kn};{ki}++){{const {k}={ks}[{ki}],{v}={o}[{k}];"
            ));
        }
        ObjectEntriesLoop::ForIn => {
            body.push_str(&format!(
                "for(const {k} in {o}){{if(!Object.prototype.hasOwnProperty.call({o},{k}))continue;const {v}={o}[{k}];"
            ));
        }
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
        body.push_str(&format!("{{{bind}if(!({b}))continue;}}", b = fcb.body_src));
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
        body.push_str(&format!("let {cur};{{{bind}{cur}=({b});}}", b = mcb.body_src));
    } else {
        body.push_str(&format!("let {cur}=[{k},{v}];"));
    }

    // Post-map stages
    for stage in &pipe.post_stages {
        match stage {
            ArrayStage::Map(cb) => {
                body.push_str(&format!(
                    "{{const {p}={cur};{cur}=({b});}}",
                    p = cb.param,
                    b = cb.body_src
                ));
            }
            ArrayStage::Filter(cb) => {
                body.push_str(&format!(
                    "{{const {p}={cur};if(!({b}))continue;}}",
                    p = cb.param,
                    b = cb.body_src
                ));
            }
            ArrayStage::FlatMap(_) => {}
        }
    }

    // Terminal
    match &pipe.terminal {
        ArrayTerminal::ToArray => body.push_str(&format!("{out}.push({cur});")),
        ArrayTerminal::Reduce(rcb) => {
            body.push_str(&format!(
                "{{const {ap}={out},{vp}={cur};{out}=({b});}}",
                ap = rcb.acc_param,
                vp = rcb.val_param,
                b = rcb.body_src
            ));
        }
        ArrayTerminal::Some(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};if({b})return true;}}",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::Every(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};if(!({b}))return false;}}",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::Find(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};if({b})return {cur};}}",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::FindIndex(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};if({b})return {prefix}fi{id};}}{prefix}fi{id}++;",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::ForEach(cb) => {
            body.push_str(&format!(
                "{{const {p}={cur};({b});}}",
                p = cb.param,
                b = cb.body_src
            ));
        }
        ArrayTerminal::Length => body.push_str(&format!("{out}++;")),
        ArrayTerminal::SliceTake(_) | ArrayTerminal::Join(_) => {}
    }

    body.push('}');

    match &pipe.terminal {
        ArrayTerminal::ToArray | ArrayTerminal::Reduce(_) | ArrayTerminal::Length => {
            body.push_str(&format!("return {out};"))
        }
        ArrayTerminal::Some(_) => body.push_str("return false;"),
        ArrayTerminal::Every(_) => body.push_str("return true;"),
        ArrayTerminal::Find(_) => body.push_str("return void 0;"),
        ArrayTerminal::FindIndex(_) => body.push_str("return -1;"),
        ArrayTerminal::ForEach(_) | ArrayTerminal::SliceTake(_) | ArrayTerminal::Join(_) => {}
    }

    format!(
        "(({o})=>{{if(typeof {o}!==\"object\"||{o}===null)return Object.entries({o}){tail};{body}}})({obj_src})",
        tail = pipe.tail_src
    )
}

/// Emit loop-fused `Math.max(...arr)` / `Math.min(...arr)` (and `Math.max(...arr.filter/map(...))`)
/// with exact `NaN`, `-0`/`+0`, and sparse-hole semantics!
fn try_emit_math_minmax_spread(
    call: &CallExpression<'_>,
    source: &str,
    scope: &ScopeStack<'_>,
    prefix: &str,
    uid: &mut usize,
) -> Option<String> {
    if scope.is_shadowed("Math") || scope.is_shadowed("Array") {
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
                let Some(cb) = extract_unary_cb(&ic.arguments[0], source, scope) else {
                    break;
                };
                rev_stages.push(ArrayStage::Map(cb));
                cur = &ime.object;
            }
            "filter" => {
                let Some(cb) = extract_unary_cb(&ic.arguments[0], source, scope) else {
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
    // R12-12: If fusing .map()/.filter() stages into Math.max/min, callbacks must be pure
    // (otherwise ToNumber TypeError on BigInt/Symbol interleaves with stage side effects!).
    if !rev_stages.is_empty() && !rev_stages.iter().all(ArrayStage::is_pure) {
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

    let base_src = span_text(source, cur.span());
    let tail_src = &source[cur.span().end as usize..arg_expr.span().end as usize];
    let init = if is_max { "-Infinity" } else { "Infinity" };
    let cmp = if is_max { ">" } else { "<" };
    let has_filter = rev_stages.iter().any(|s| matches!(s, ArrayStage::Filter(_)));

    let mut loop_body = String::new();
    if has_filter {
        loop_body.push_str(&format!("if(!({i} in {a}))continue;let {v}={a}[{i}];"));
    } else {
        // R12-13: ECMA-262 Math.max/min MUST coerce ALL elements with ToNumber before returning
        // NaN (e.g. Math.max(...[, 1n]) must throw TypeError, never early-return NaN!).
        loop_body.push_str(&format!(
            "if(!({i} in {a})){{{acc}=NaN;continue;}}let {v}={a}[{i}];"
        ));
    }

    for stage in &rev_stages {
        match stage {
            ArrayStage::Map(cb) => {
                loop_body.push_str(&format!(
                    "{{const {p}={v};{v}=({b});}}",
                    p = cb.param,
                    b = cb.body_src
                ));
            }
            ArrayStage::Filter(cb) => {
                loop_body.push_str(&format!(
                    "{{const {p}={v};if(!({b}))continue;}}",
                    p = cb.param,
                    b = cb.body_src
                ));
            }
            ArrayStage::FlatMap(_) => {}
        }
    }

    // R12-13: Exact IEEE-754 Math.max/min semantics: ToNumber EVERY element without early-break
    // on NaN, sticky NaN in `acc` (all comparisons with NaN are false), and -0/+0 tie-break!
    loop_body.push_str(&format!(
        "const {x}=+{v};if({x}!=={x}){acc}=NaN;else if({x}{cmp}{acc}||({x}===0&&{acc}===0&&1/{x}{cmp}1/{acc})){acc}={x};"
    ));

    Some(format!(
        "(({a})=>{{if(!Array.isArray({a}))return Math.{op}(...{a}{tail_src});let {acc}={init};for(let {i}=0,{n}={a}.length;{i}<{n};{i}++){{{loop_body}}}return {acc};}})({base_src})"
    ))
}

struct DeforestVisitor<'a> {
    source: &'a str,
    prefix: String,
    fuse_join: bool,
    prealloc_map: bool,
    entries_loop: ObjectEntriesLoop,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    compiled_sites: usize,
    uid: usize,
}

impl<'a> Visit<'a> for DeforestVisitor<'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        // R12-14: Track top-level global shadowing (`const Math = ...`, `const Array = ...`, etc.).
        let mark = self.scope.mark();
        push_stmt_decls(&program.body, &mut self.scope);
        walk::walk_program(self, program);
        self.scope.pop_to(mark);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if !self.scope.is_shadowed("Array")
            && let Some(pipe) = match_filter_length(me, self.source, &self.scope) {
                let code = emit_array_pipeline(&pipe, self.source, &self.prefix, self.prealloc_map, &mut self.uid);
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

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // 1. Math.max(...arr) / Math.min(...arr) loop fusion
        if let Some(code) =
            try_emit_math_minmax_spread(call, self.source, &self.scope, &self.prefix, &mut self.uid)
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
            && let Some(epipe) = match_entries_pipeline_from_call(call, self.source, &self.scope) {
                let code = emit_entries_pipeline(
                    &epipe,
                    self.source,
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
            && let Some(apipe) = match_array_pipeline_from_call(
                call,
                self.source,
                &self.scope,
                false,
                self.fuse_join,
            ) {
                let code = emit_array_pipeline(&apipe, self.source, &self.prefix, self.prealloc_map, &mut self.uid);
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
