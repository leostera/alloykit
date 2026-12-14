use crate::const_fold::collect_immutable_const_env;
use alloyc_mir::{push_binding_names_filtered, unwrap_parens, ConstPrim, ConstValue, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrayExpressionElement, ArrowFunctionBody, AssignmentOperator, AssignmentTarget,
    AssignmentTargetMaybeDefault, AssignmentTargetProperty, BinaryOperator, BindingPattern,
    CallExpression, Expression, ForStatementInit, ForStatementLeft, FormalParameters, Function,
    LogicalOperator, ObjectPropertyKind, Program, PropertyKey, SimpleAssignmentTarget, Statement,
    UnaryOperator, UpdateOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use oxc_syntax::number::ToJsString;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cmp::Ordering;
use std::fmt::Write as _;

const MAX_FUEL_STEPS: usize = 4096;
const MAX_COMPTIME_FUEL_STEPS: usize = 16_384;
const MAX_CALL_DEPTH: usize = 48;
const MAX_COLLECTION_LEN: usize = 256;
pub const MAX_FUEL_OUTPUT_CHARS: usize = 512;
const MAX_COMPTIME_OUTPUT_CHARS: usize = 4096;

#[derive(Debug)]
pub struct FuelEvalOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
    pub comptime_sites: usize,
}

#[derive(Clone, Copy, Debug)]
enum PureFnNode<'p, 'a> {
    Func(&'p Function<'a>),
    Arrow(&'p oxc_ast::ast::ArrowFunctionExpression<'a>),
}

impl<'p, 'a> PureFnNode<'p, 'a> {
    fn params(self) -> &'p FormalParameters<'a> {
        match self {
            Self::Func(f) => &f.params,
            Self::Arrow(a) => &a.params,
        }
    }

    fn is_generator(self) -> bool {
        match self {
            Self::Func(f) => f.generator,
            Self::Arrow(_) => false,
        }
    }
}

struct PureFnTable<'p, 'a> {
    fns: FxHashMap<&'a str, PureFnNode<'p, 'a>>,
    top_level_declared: FxHashSet<&'a str>,
    comptime_names: FxHashSet<&'a str>,
    comptime_import_spans: Vec<(usize, usize)>,
}

/// Run the fuel-bounded pure AST partial evaluator + `@alloykit/comptime` pass.
pub fn run_fuel_eval_pass(program: &Program<'_>, source: &str) -> FuelEvalOutput {
    let fn_table = collect_pure_fn_table(program);
    if fn_table.fns.is_empty() && fn_table.comptime_names.is_empty() {
        return FuelEvalOutput {
            edits: Vec::new(),
            compiled_sites: 0,
            comptime_sites: 0,
        };
    }

    let const_env = collect_immutable_const_env(program);
    let mut visitor = FuelPassVisitor {
        source,
        fn_table: &fn_table,
        const_env: &const_env,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        compiled_sites: 0,
        comptime_sites: 0,
        comptime_failed: false,
    };
    visitor.visit_program(program);

    // If all comptime() calls compiled cleanly, remove pure `@alloykit/comptime` imports.
    if visitor.comptime_sites > 0 && !visitor.comptime_failed {
        for &(start, end) in &fn_table.comptime_import_spans {
            visitor.edits.push(TextEdit::delete(start, end));
        }
    }

    FuelEvalOutput {
        edits: visitor.edits,
        compiled_sites: visitor.compiled_sites,
        comptime_sites: visitor.comptime_sites,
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



fn push_stmt_decls_filtered<'a, F: Fn(&str) -> bool>(
    stmts: &[Statement<'a>],
    scope: &mut ScopeStack<'a>,
    pred: &F,
) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    push_binding_names_filtered(&d.id, scope, pred);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    scope.push_if(id.name.as_str(), pred);
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push_if(id.name.as_str(), pred);
                }
            }
            _ => {}
        }
    }
}

/// Detect bundled `function comptime(fn) { return fn(); }` or `(fn) => fn()` identity wrapper.
fn is_comptime_wrapper_func(func: &Function<'_>) -> bool {
    if func.r#async || func.generator || func.params.items.len() != 1 || func.params.rest.is_some()
    {
        return false;
    }
    let BindingPattern::BindingIdentifier(param_id) = &func.params.items[0].pattern else {
        return false;
    };
    let Some(body) = &func.body else {
        return false;
    };
    if body.statements.len() != 1 {
        return false;
    }
    let Statement::ReturnStatement(ret) = &body.statements[0] else {
        return false;
    };
    let Some(arg) = &ret.argument else {
        return false;
    };
    is_zero_arg_call_to(arg, param_id.name.as_str())
}

fn is_comptime_wrapper_arrow(arrow: &oxc_ast::ast::ArrowFunctionExpression<'_>) -> bool {
    if arrow.r#async || arrow.params.items.len() != 1 || arrow.params.rest.is_some() {
        return false;
    }
    let BindingPattern::BindingIdentifier(param_id) = &arrow.params.items[0].pattern else {
        return false;
    };
    if let Some(e) = arrow.body.as_expression() {
        is_zero_arg_call_to(e, param_id.name.as_str())
    } else if let ArrowFunctionBody::FunctionBody(body) = &arrow.body {
        if body.statements.len() != 1 {
            return false;
        }
        if let Statement::ReturnStatement(ret) = &body.statements[0] {
            ret.argument
                .as_ref()
                .is_some_and(|e| is_zero_arg_call_to(e, param_id.name.as_str()))
        } else {
            false
        }
    } else {
        false
    }
}

fn is_zero_arg_call_to(expr: &Expression<'_>, callee_name: &str) -> bool {
    if let Expression::CallExpression(call) = unwrap_parens(expr)
        && let Expression::Identifier(id) = unwrap_parens(&call.callee) {
            return id.name.as_str() == callee_name && call.arguments.is_empty();
        }
    false
}

fn looks_like_comptime_name(name: &str) -> bool {
    name == "comptime" || name.starts_with("comptime$") || name.starts_with("comptime_")
}

struct PureBodyCheck {
    safe: bool,
    allow_pure_constructors: bool,
}

impl<'a> Visit<'a> for PureBodyCheck {
    fn visit_this_expression(&mut self, _it: &oxc_ast::ast::ThisExpression) {
        self.safe = false;
    }
    fn visit_super(&mut self, _it: &oxc_ast::ast::Super) {
        self.safe = false;
    }
    fn visit_await_expression(&mut self, _it: &oxc_ast::ast::AwaitExpression<'a>) {
        self.safe = false;
    }
    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        if self.allow_pure_constructors
            && let Expression::Identifier(id) = unwrap_parens(&it.callee)
                && matches!(id.name.as_str(), "Uint8Array" | "RegExp" | "Set" | "Map") {
                    walk::walk_new_expression(self, it);
                    return;
                }
        self.safe = false;
    }
    fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
        if it.operator == UnaryOperator::Delete {
            self.safe = false;
            return;
        }
        walk::walk_unary_expression(self, it);
    }
    fn visit_try_statement(&mut self, _it: &oxc_ast::ast::TryStatement<'a>) {
        self.safe = false;
    }
    fn visit_throw_statement(&mut self, _it: &oxc_ast::ast::ThrowStatement<'a>) {
        self.safe = false;
    }
    fn visit_with_statement(&mut self, _it: &oxc_ast::ast::WithStatement<'a>) {
        self.safe = false;
    }
    fn visit_debugger_statement(&mut self, _it: &oxc_ast::ast::DebuggerStatement) {
        self.safe = false;
    }
    fn visit_class(&mut self, _it: &oxc_ast::ast::Class<'a>) {
        self.safe = false;
    }
    fn visit_import_meta(&mut self, _it: &oxc_ast::ast::ImportMeta) {
        self.safe = false;
    }
    fn visit_new_target(&mut self, _it: &oxc_ast::ast::NewTarget) {
        self.safe = false;
    }
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if matches!(
            it.name.as_str(),
            "arguments" | "eval" | "globalThis" | "window" | "process" | "console" | "Date"
        ) {
            self.safe = false;
        }
    }
}

fn is_safe_pure_fn(node: PureFnNode<'_, '_>, allow_pure_constructors: bool) -> bool {
    let mut checker = PureBodyCheck {
        safe: true,
        allow_pure_constructors,
    };
    match node {
        PureFnNode::Func(f) => {
            if f.r#async {
                return false;
            }
            let Some(body) = &f.body else {
                return false;
            };
            checker.visit_function_body(body);
        }
        PureFnNode::Arrow(a) => {
            if a.r#async {
                return false;
            }
            checker.visit_arrow_function_body(&a.body);
        }
    }
    checker.safe
}

fn collect_pure_fn_table<'p, 'a>(program: &'p Program<'a>) -> PureFnTable<'p, 'a> {
    let mut fns: FxHashMap<&'a str, PureFnNode<'p, 'a>> = FxHashMap::default();
    let mut decl_counts: FxHashMap<&'a str, usize> = FxHashMap::default();
    let mut top_level_declared: FxHashSet<&'a str> = FxHashSet::default();
    let mut comptime_names: FxHashSet<&'a str> = FxHashSet::default();
    let mut comptime_import_spans: Vec<(usize, usize)> = Vec::new();

    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                let spec = imp.source.value.as_str();
                let is_comptime_pkg =
                    matches!(spec, Some("@alloykit/comptime" | "@alloykit/ts"));
                let mut all_comptime_only = is_comptime_pkg;
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                let local = sp.local.name.as_str();
                                top_level_declared.insert(local);
                                if is_comptime_pkg && sp.imported.name().as_str() == "comptime" {
                                    comptime_names.insert(local);
                                } else {
                                    all_comptime_only = false;
                                }
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                top_level_declared.insert(d.local.name.as_str());
                                all_comptime_only = false;
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                                top_level_declared.insert(n.local.name.as_str());
                                all_comptime_only = false;
                            }
                        }
                    }
                    if all_comptime_only && !specs.is_empty() {
                        comptime_import_spans.push((imp.span.start as usize, imp.span.end as usize));
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    let name = id.name.as_str();
                    top_level_declared.insert(name);
                    *decl_counts.entry(name).or_insert(0) += 1;
                    if looks_like_comptime_name(name) && is_comptime_wrapper_func(f) {
                        comptime_names.insert(name);
                    } else if is_safe_pure_fn(PureFnNode::Func(f), false) {
                        fns.insert(name, PureFnNode::Func(f));
                    }
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    top_level_declared.insert(id.name.as_str());
                }
            }
            Statement::VariableDeclaration(vd) => {
                let is_const_or_var =
                    matches!(vd.kind, VariableDeclarationKind::Const | VariableDeclarationKind::Var);
                for d in &vd.declarations {
                    collect_binding_str(&d.id, &mut top_level_declared);
                    if !is_const_or_var {
                        continue;
                    }
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let name = id.name.as_str();
                    *decl_counts.entry(name).or_insert(0) += 1;
                    let Some(init) = &d.init else { continue };
                    match unwrap_parens(init) {
                        Expression::ArrowFunctionExpression(a) => {
                            if looks_like_comptime_name(name) && is_comptime_wrapper_arrow(a) {
                                comptime_names.insert(name);
                            } else if is_safe_pure_fn(PureFnNode::Arrow(a), false) {
                                fns.insert(name, PureFnNode::Arrow(a));
                            }
                        }
                        Expression::FunctionExpression(f) => {
                            if looks_like_comptime_name(name) && is_comptime_wrapper_func(f) {
                                comptime_names.insert(name);
                            } else if is_safe_pure_fn(PureFnNode::Func(f), false) {
                                fns.insert(name, PureFnNode::Func(f));
                            }
                        }
                        _ => {}
                    }
                }
            }
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        let name = id.name.as_str();
                        top_level_declared.insert(name);
                        *decl_counts.entry(name).or_insert(0) += 1;
                        if is_safe_pure_fn(PureFnNode::Func(f), false) {
                            fns.insert(name, PureFnNode::Func(f));
                        }
                    }
                }
                oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                    let is_const = vd.kind == VariableDeclarationKind::Const;
                    for d in &vd.declarations {
                        collect_binding_str(&d.id, &mut top_level_declared);
                        if !is_const {
                            continue;
                        }
                        if let (BindingPattern::BindingIdentifier(id), Some(init)) =
                            (&d.id, &d.init)
                        {
                            let name = id.name.as_str();
                            *decl_counts.entry(name).or_insert(0) += 1;
                            match unwrap_parens(init) {
                                Expression::ArrowFunctionExpression(a)
                                    if is_safe_pure_fn(PureFnNode::Arrow(a), false) =>
                                {
                                    fns.insert(name, PureFnNode::Arrow(a));
                                }
                                Expression::FunctionExpression(f)
                                    if is_safe_pure_fn(PureFnNode::Func(f), false) =>
                                {
                                    fns.insert(name, PureFnNode::Func(f));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                oxc_ast::ast::Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        top_level_declared.insert(id.name.as_str());
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    // Reject any reassigned top-level function identifier!
    let reassigned = collect_top_level_reassignments(program);
    for (name, cnt) in decl_counts {
        if cnt > 1 || reassigned.contains(name) {
            fns.remove(name);
            comptime_names.remove(name);
        }
    }

    PureFnTable {
        fns,
        top_level_declared,
        comptime_names,
        comptime_import_spans,
    }
}

fn collect_reassign_maybe_default<'a>(
    target: &AssignmentTargetMaybeDefault<'a>,
    out: &mut FxHashSet<&'a str>,
) {
    match target {
        AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(def) => {
            collect_reassign_target(&def.binding, out);
        }
        _ => {
            if let Some(at) = target.as_assignment_target() {
                collect_reassign_target(at, out);
            }
        }
    }
}

fn collect_reassign_target<'a>(target: &AssignmentTarget<'a>, out: &mut FxHashSet<&'a str>) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => {
            out.insert(id.name.as_str());
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for el in &arr.elements {
                if let Some(t) = el.as_assignment_target_maybe_default() {
                    collect_reassign_maybe_default(t, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_reassign_target(&r.target, out);
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id) => {
                        out.insert(id.binding.name.as_str());
                    }
                    AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        collect_reassign_maybe_default(&p.binding, out);
                    }
                }
            }
            if let Some(r) = &obj.rest {
                collect_reassign_target(&r.target, out);
            }
        }
        _ => {}
    }
}

struct ReassignCollector<'a> {
    reassigned: FxHashSet<&'a str>,
}

impl<'a> Visit<'a> for ReassignCollector<'a> {
    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        collect_reassign_target(&it.left, &mut self.reassigned);
        walk::walk_assignment_expression(self, it);
    }
    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &it.argument {
            self.reassigned.insert(id.name.as_str());
        }
        walk::walk_update_expression(self, it);
    }
    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        if let Some(at) = it.left.as_assignment_target() {
            collect_reassign_target(at, &mut self.reassigned);
        }
        walk::walk_for_in_statement(self, it);
    }
    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        if let Some(at) = it.left.as_assignment_target() {
            collect_reassign_target(at, &mut self.reassigned);
        }
        walk::walk_for_of_statement(self, it);
    }
}

fn collect_top_level_reassignments<'a>(program: &Program<'a>) -> FxHashSet<&'a str> {
    let mut rc = ReassignCollector {
        reassigned: FxHashSet::default(),
    };
    rc.visit_program(program);
    rc.reassigned
}

// --- Runtime values & arena heap for fuel-bounded interpreter ---

#[derive(Clone, Debug, PartialEq, Eq)]
enum JsStr {
    Utf8(String),
    Utf16(Vec<u16>),
}

impl JsStr {
    fn from_utf8(s: String) -> Self {
        Self::Utf8(s)
    }

    fn from_utf16(units: &[u16]) -> Self {
        match String::from_utf16(units) {
            Ok(s) => Self::Utf8(s),
            Err(_) => Self::Utf16(units.to_vec()),
        }
    }

    fn as_utf8(&self) -> Option<&str> {
        match self {
            Self::Utf8(s) => Some(s.as_str()),
            Self::Utf16(_) => None,
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Utf8(s) => s.is_empty(),
            Self::Utf16(u) => u.is_empty(),
        }
    }

    fn utf16_len(&self) -> usize {
        match self {
            Self::Utf8(s) => s.encode_utf16().count(),
            Self::Utf16(u) => u.len(),
        }
    }

    fn utf16_units(&self) -> Vec<u16> {
        match self {
            Self::Utf8(s) => s.encode_utf16().collect(),
            Self::Utf16(u) => u.clone(),
        }
    }

    fn concat(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Utf8(a), Self::Utf8(b)) => Self::Utf8(format!("{a}{b}")),
            _ => {
                let mut units = self.utf16_units();
                units.extend(other.utf16_units());
                Self::from_utf16(&units)
            }
        }
    }

    fn cmp_utf16(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Utf8(a), Self::Utf8(b)) => a.encode_utf16().cmp(b.encode_utf16()),
            (Self::Utf8(a), Self::Utf16(b)) => a.encode_utf16().cmp(b.iter().copied()),
            (Self::Utf16(a), Self::Utf8(b)) => a.iter().copied().cmp(b.encode_utf16()),
            (Self::Utf16(a), Self::Utf16(b)) => a.cmp(b),
        }
    }

    fn serialize_js(&self) -> EvalResult<String> {
        match self {
            Self::Utf8(s) => serde_json::to_string(s).map_err(|_| FuelAbort),
            Self::Utf16(units) => Ok(serialize_utf16_js_string(units)),
        }
    }
}

fn serialize_utf16_js_string(units: &[u16]) -> String {
    let mut out = String::with_capacity(units.len() + 2);
    out.push('"');
    for decoded in char::decode_utf16(units.iter().copied()) {
        match decoded {
            Ok('"') => out.push_str("\\\""),
            Ok('\\') => out.push_str("\\\\"),
            Ok('\u{0008}') => out.push_str("\\b"),
            Ok('\u{000C}') => out.push_str("\\f"),
            Ok('\n') => out.push_str("\\n"),
            Ok('\r') => out.push_str("\\r"),
            Ok('\t') => out.push_str("\\t"),
            Ok(c) if (c as u32) < 0x20 || matches!(c, '\u{2028}' | '\u{2029}') => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            Ok(c) => out.push(c),
            Err(e) => {
                let _ = write!(out, "\\u{:04x}", e.unpaired_surrogate());
            }
        }
    }
    out.push('"');
    out
}

#[derive(Clone, Debug)]
enum JsVal<'p, 'a> {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(JsStr),
    Heap(usize),
    Closure {
        id: usize,
        node: PureFnNode<'p, 'a>,
        env_id: usize,
    },
}

impl<'p, 'a> JsVal<'p, 'a> {
    fn is_truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(b) => *b,
            Self::Num(n) => *n != 0.0 && !n.is_nan(),
            Self::Str(s) => !s.is_empty(),
            Self::Heap(_) | Self::Closure { .. } => true,
        }
    }

    fn to_number(&self) -> Option<f64> {
        match self {
            Self::Num(n) => Some(*n),
            Self::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Self::Null => Some(0.0),
            Self::Undefined => Some(f64::NAN),
            Self::Str(JsStr::Utf8(s)) => Some(ecma_string_to_number(s)),
            Self::Str(JsStr::Utf16(_)) => Some(f64::NAN),
            Self::Heap(_) | Self::Closure { .. } => None,
        }
    }

    fn to_js_str(&self) -> Option<JsStr> {
        match self {
            Self::Str(s) => Some(s.clone()),
            Self::Num(n) => Some(JsStr::from_utf8(format_js_number(*n))),
            Self::Bool(b) => Some(JsStr::from_utf8(
                if *b { "true" } else { "false" }.to_string(),
            )),
            Self::Null => Some(JsStr::from_utf8("null".to_string())),
            Self::Undefined => Some(JsStr::from_utf8("undefined".to_string())),
            Self::Heap(_) | Self::Closure { .. } => None,
        }
    }

    fn to_js_string(&self) -> Option<String> {
        match self {
            Self::Str(s) => s.as_utf8().map(str::to_string),
            Self::Num(n) => Some(format_js_number(*n)),
            Self::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
            Self::Null => Some("null".to_string()),
            Self::Undefined => Some("undefined".to_string()),
            Self::Heap(_) | Self::Closure { .. } => None,
        }
    }

    fn strict_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) | (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Num(a), Self::Num(b)) => a == b,
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::Heap(a), Self::Heap(b)) => a == b,
            (Self::Closure { id: a, .. }, Self::Closure { id: b, .. }) => a == b,
            _ => false,
        }
    }
}

fn format_js_number(n: f64) -> String {
    n.to_js_string()
}

fn format_js_number_literal(n: f64) -> String {
    if n == 0.0 && n.is_sign_negative() {
        "-0".to_string()
    } else {
        n.to_js_string()
    }
}

enum HeapObj<'p, 'a> {
    Arr {
        items: Vec<Option<JsVal<'p, 'a>>>,
        owned: bool,
    },
    Obj {
        props: Vec<(String, JsVal<'p, 'a>)>,
        null_proto: bool,
        owned: bool,
    },
    Uint8Arr(Vec<u8>),
    RegExp {
        pattern: String,
        flags: String,
        last_index: usize,
    },
    Set(Vec<JsVal<'p, 'a>>),
    Map(Vec<(JsVal<'p, 'a>, JsVal<'p, 'a>)>),
    Iter {
        items: Vec<JsVal<'p, 'a>>,
        cursor: usize,
        return_value: Box<JsVal<'p, 'a>>,
    },
    /// Lazy `it.take(n)` wrapper — advances `source` only when actually consumed!
    TakeIter {
        source: usize,
        remaining: usize,
    },
    /// Lazy `it.drop(n)` wrapper — skips `to_drop` items from `source` only when consumed!
    DropIter {
        source: usize,
        to_drop: usize,
    },
}

struct EnvFrame<'p, 'a> {
    parent: Option<usize>,
    is_fn_scope: bool,
    vars: FxHashMap<String, (JsVal<'p, 'a>, bool)>,
}

enum StmtSignal<'p, 'a> {
    Normal,
    Return(JsVal<'p, 'a>),
    Break,
    Continue,
}

struct FuelAbort;
type EvalResult<T> = Result<T, FuelAbort>;

struct FuelEvaluator<'p, 'a, 's> {
    fuel: usize,
    depth: usize,
    allow_comptime_builtins: bool,
    fn_table: &'s PureFnTable<'p, 'a>,
    const_env: &'s FxHashMap<String, ConstValue>,
    shadowed: &'s ScopeStack<'a>,
    envs: Vec<EnvFrame<'p, 'a>>,
    heap: Vec<HeapObj<'p, 'a>>,
    next_closure_id: usize,
    /// When eagerly evaluating a generator body, forbid mutating any env frame `< min_mutable_env`
    /// or heap object `< min_mutable_heap` so suspended generators never leak observable side effects.
    min_mutable_env: usize,
    min_mutable_heap: usize,
}

impl<'p, 'a, 's> FuelEvaluator<'p, 'a, 's> {
    fn new(
        fn_table: &'s PureFnTable<'p, 'a>,
        const_env: &'s FxHashMap<String, ConstValue>,
        shadowed: &'s ScopeStack<'a>,
        fuel_budget: usize,
        allow_comptime_builtins: bool,
    ) -> Self {
        // Lazy O(1) root environment: NEVER copy `const_env` or `fn_table.fns` per call site!
        // `lookup` resolves immutable root bindings on demand from `fn_table` / `const_env`.
        let mut envs = Vec::with_capacity(4);
        envs.push(EnvFrame {
            parent: None,
            is_fn_scope: true,
            vars: FxHashMap::default(),
        });
        Self {
            fuel: fuel_budget,
            depth: 0,
            allow_comptime_builtins,
            fn_table,
            const_env,
            shadowed,
            envs,
            heap: Vec::new(),
            next_closure_id: 1,
            min_mutable_env: 0,
            min_mutable_heap: 0,
        }
    }

    fn alloc_closure_id(&mut self) -> usize {
        let id = self.next_closure_id;
        self.next_closure_id += 1;
        id
    }

    fn tick(&mut self, cost: usize) -> EvalResult<()> {
        if self.fuel <= cost {
            return Err(FuelAbort);
        }
        self.fuel -= cost;
        Ok(())
    }

    fn alloc_heap(&mut self, obj: HeapObj<'p, 'a>) -> EvalResult<usize> {
        if self.heap.len() >= 1024 {
            return Err(FuelAbort);
        }
        let id = self.heap.len();
        self.heap.push(obj);
        Ok(id)
    }

    fn import_const_val(&mut self, v: &ConstValue) -> EvalResult<JsVal<'p, 'a>> {
        match v {
            ConstValue::Prim(p) => Ok(match p {
                ConstPrim::Str(s) => JsVal::Str(JsStr::from_utf8(s.clone())),
                ConstPrim::Num(n) => JsVal::Num(*n),
                ConstPrim::Bool(b) => JsVal::Bool(*b),
                ConstPrim::Null => JsVal::Null,
                ConstPrim::Undefined => JsVal::Undefined,
            }),
            ConstValue::Arr(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(Some(self.import_const_val(it)?));
                }
                let id = self.alloc_heap(HeapObj::Arr {
                    items: out,
                    owned: false,
                })?;
                Ok(JsVal::Heap(id))
            }
            ConstValue::Obj(map) => {
                let mut props = Vec::with_capacity(map.len());
                for (k, val) in map {
                    if k == "__proto__" {
                        return Err(FuelAbort);
                    }
                    props.push((k.clone(), self.import_const_val(val)?));
                }
                let id = self.alloc_heap(HeapObj::Obj {
                    props,
                    null_proto: false,
                    owned: false,
                })?;
                Ok(JsVal::Heap(id))
            }
        }
    }

    fn push_env(&mut self, parent: usize) -> usize {
        self.push_env_kind(parent, false)
    }

    fn push_fn_env(&mut self, parent: usize) -> usize {
        self.push_env_kind(parent, true)
    }

    fn push_env_kind(&mut self, parent: usize, is_fn_scope: bool) -> usize {
        let id = self.envs.len();
        self.envs.push(EnvFrame {
            parent: Some(parent),
            is_fn_scope,
            vars: FxHashMap::default(),
        });
        id
    }

    fn fn_scope_of(&self, mut env_id: usize) -> usize {
        while !self.envs[env_id].is_fn_scope {
            match self.envs[env_id].parent {
                Some(p) => env_id = p,
                None => break,
            }
        }
        env_id
    }

    fn lookup(&mut self, mut env_id: usize, name: &str) -> Option<JsVal<'p, 'a>> {
        loop {
            if let Some((val, _)) = self.envs[env_id].vars.get(name) {
                return Some(val.clone());
            }
            match self.envs[env_id].parent {
                Some(p) => env_id = p,
                None => break,
            }
        }
        // Lazy root-frame resolution (env_id == 0): cache stable Closure identity so `fn === fn` is true!
        if let Some(&node) = self.fn_table.fns.get(name) {
            let id = self.alloc_closure_id();
            let jv = JsVal::Closure { id, node, env_id: 0 };
            self.envs[0].vars.insert(name.to_string(), (jv.clone(), true));
            return Some(jv);
        }
        if let Some(cv) = self.const_env.get(name) {
            if let Ok(jv) = self.import_const_val(cv) {
                self.envs[0].vars.insert(name.to_string(), (jv.clone(), true));
                return Some(jv);
            }
            return None;
        }
        match name {
            "undefined"
                if !self.shadowed.is_shadowed("undefined")
                    && !self.fn_table.top_level_declared.contains("undefined") =>
            {
                Some(JsVal::Undefined)
            }
            "NaN"
                if !self.shadowed.is_shadowed("NaN")
                    && !self.fn_table.top_level_declared.contains("NaN") =>
            {
                Some(JsVal::Num(f64::NAN))
            }
            "Infinity"
                if !self.shadowed.is_shadowed("Infinity")
                    && !self.fn_table.top_level_declared.contains("Infinity") =>
            {
                Some(JsVal::Num(f64::INFINITY))
            }
            _ => None,
        }
    }

    fn assign_var(&mut self, mut env_id: usize, name: &str, val: JsVal<'p, 'a>) -> EvalResult<()> {
        loop {
            if self.envs[env_id].vars.contains_key(name) {
                if env_id < self.min_mutable_env {
                    return Err(FuelAbort);
                }
                let (slot, is_const) = self.envs[env_id].vars.get_mut(name).ok_or(FuelAbort)?;
                if *is_const {
                    return Err(FuelAbort);
                }
                *slot = val;
                return Ok(());
            }
            env_id = self.envs[env_id].parent.ok_or(FuelAbort)?;
        }
    }

    fn define_var(&mut self, env_id: usize, name: String, val: JsVal<'p, 'a>, is_const: bool) {
        self.envs[env_id].vars.insert(name, (val, is_const));
    }

    fn bind_pattern(
        &mut self,
        pat: &'p BindingPattern<'a>,
        val: JsVal<'p, 'a>,
        env_id: usize,
        is_const: bool,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<()> {
        match pat {
            BindingPattern::BindingIdentifier(id) => {
                self.define_var(env_id, id.name.as_str().to_string(), val, is_const);
                Ok(())
            }
            BindingPattern::AssignmentPattern(ap) => {
                let effective = if matches!(val, JsVal::Undefined) {
                    self.eval_expr(&ap.right, env_id, yielded)?
                } else {
                    val
                };
                self.bind_pattern(&ap.left, effective, env_id, is_const, yielded)
            }
            BindingPattern::ArrayPattern(arr) => {
                let items = self.drain_iterable(&val)?;
                for (i, el) in arr.elements.iter().enumerate() {
                    if let Some(bp) = el.as_binding_pattern() {
                        let elem_val = items.get(i).cloned().unwrap_or(JsVal::Undefined);
                        self.bind_pattern(bp, elem_val, env_id, is_const, yielded)?;
                    }
                }
                if let Some(rest) = &arr.rest {
                    let tail: Vec<Option<JsVal<'p, 'a>>> = items
                        .into_iter()
                        .skip(arr.elements.len())
                        .map(Some)
                        .collect();
                    let hid = self.alloc_heap(HeapObj::Arr {
                        items: tail,
                        owned: true,
                    })?;
                    self.bind_pattern(&rest.argument, JsVal::Heap(hid), env_id, is_const, yielded)?;
                }
                Ok(())
            }
            BindingPattern::ObjectPattern(obj) => {
                let JsVal::Heap(hid) = val else {
                    return Err(FuelAbort);
                };
                let mut used_keys: FxHashSet<String> = FxHashSet::default();
                for prop in &obj.properties {
                    let key = self.eval_property_key(&prop.key, env_id, yielded)?;
                    used_keys.insert(key.clone());
                    let pval = self.get_obj_prop(hid, &key)?;
                    self.bind_pattern(&prop.value, pval, env_id, is_const, yielded)?;
                }
                if let Some(rest) = &obj.rest {
                    let rest_props = match &self.heap[hid] {
                        HeapObj::Obj { props, .. } => props
                            .iter()
                            .filter(|(k, _)| !used_keys.contains(k))
                            .cloned()
                            .collect(),
                        _ => return Err(FuelAbort),
                    };
                    let rid = self.alloc_heap(HeapObj::Obj {
                        props: rest_props,
                        null_proto: false,
                        owned: true,
                    })?;
                    self.bind_pattern(&rest.argument, JsVal::Heap(rid), env_id, is_const, yielded)?;
                }
                Ok(())
            }
        }
    }

    fn drain_iterable(&mut self, val: &JsVal<'p, 'a>) -> EvalResult<Vec<JsVal<'p, 'a>>> {
        Ok(self.drain_iterable_with_ret(val)?.0)
    }

    /// Pull a single item from an iterator heap object (`Iter`, `TakeIter`, or `DropIter`),
    /// returning `Ok(Some(v))` on yield or `Ok(None)` when exhausted.
    fn iter_next_item(&mut self, hid: usize) -> EvalResult<Option<JsVal<'p, 'a>>> {
        if hid < self.min_mutable_heap {
            return Err(FuelAbort);
        }
        self.tick(1)?;
        enum IterStep<'p, 'a> {
            Done,
            Yield(JsVal<'p, 'a>),
            TakeFrom(usize),
            DropFrom(usize, usize),
        }
        let step = match &mut self.heap[hid] {
            HeapObj::Iter { items, cursor, .. } => {
                if *cursor < items.len() {
                    let v = items[*cursor].clone();
                    *cursor += 1;
                    IterStep::Yield(v)
                } else {
                    IterStep::Done
                }
            }
            HeapObj::TakeIter { source, remaining } => {
                if *remaining == 0 {
                    IterStep::Done
                } else {
                    *remaining -= 1;
                    IterStep::TakeFrom(*source)
                }
            }
            HeapObj::DropIter { source, to_drop } => {
                let n = *to_drop;
                *to_drop = 0;
                IterStep::DropFrom(*source, n)
            }
            _ => return Err(FuelAbort),
        };
        match step {
            IterStep::Done => Ok(None),
            IterStep::Yield(v) => Ok(Some(v)),
            IterStep::TakeFrom(src) => self.iter_next_item(src),
            IterStep::DropFrom(src, n) => {
                for _ in 0..n {
                    if self.iter_next_item(src)?.is_none() {
                        return Ok(None);
                    }
                }
                self.iter_next_item(src)
            }
        }
    }

    fn drain_iterable_with_ret(
        &mut self,
        val: &JsVal<'p, 'a>,
    ) -> EvalResult<(Vec<JsVal<'p, 'a>>, JsVal<'p, 'a>)> {
        match val {
            JsVal::Str(JsStr::Utf8(s)) => Ok((
                s.chars()
                    .map(|c| JsVal::Str(JsStr::from_utf8(c.to_string())))
                    .collect(),
                JsVal::Undefined,
            )),
            JsVal::Str(JsStr::Utf16(units)) => Ok((
                char::decode_utf16(units.iter().copied())
                    .map(|res| match res {
                        Ok(c) => JsVal::Str(JsStr::from_utf8(c.to_string())),
                        Err(e) => JsVal::Str(JsStr::Utf16(vec![e.unpaired_surrogate()])),
                    })
                    .collect(),
                JsVal::Undefined,
            )),
            JsVal::Heap(hid) => match &mut self.heap[*hid] {
                HeapObj::Arr { items, .. } => Ok((
                    items
                        .iter()
                        .map(|el| el.clone().unwrap_or(JsVal::Undefined))
                        .collect(),
                    JsVal::Undefined,
                )),
                HeapObj::Iter {
                    items,
                    cursor,
                    return_value,
                } => {
                    if *hid < self.min_mutable_heap {
                        return Err(FuelAbort);
                    }
                    let rest = items[*cursor..].to_vec();
                    *cursor = items.len();
                    Ok((rest, (**return_value).clone()))
                }
                HeapObj::TakeIter { .. } | HeapObj::DropIter { .. } => {
                    let mut out = Vec::new();
                    while let Some(item) = self.iter_next_item(*hid)? {
                        if out.len() >= MAX_COLLECTION_LEN {
                            return Err(FuelAbort);
                        }
                        out.push(item);
                    }
                    Ok((out, JsVal::Undefined))
                }
                HeapObj::Set(items) => Ok((items.clone(), JsVal::Undefined)),
                HeapObj::Uint8Arr(bytes) => Ok((
                    bytes.iter().map(|&b| JsVal::Num(f64::from(b))).collect(),
                    JsVal::Undefined,
                )),
                _ => Err(FuelAbort),
            },
            _ => Err(FuelAbort),
        }
    }

    fn eval_property_key(
        &mut self,
        key: &'p PropertyKey<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<String> {
        match key {
            PropertyKey::StaticIdentifier(id) => Ok(id.name.as_str().to_string()),
            PropertyKey::StringLiteral(s) => s.value.as_str().map(str::to_string).ok_or(FuelAbort),
            PropertyKey::NumericLiteral(n) => Ok(format_js_number(n.value)),
            other => {
                let expr = other.as_expression().ok_or(FuelAbort)?;
                let v = self.eval_expr(expr, env_id, yielded)?;
                v.to_js_string().ok_or(FuelAbort)
            }
        }
    }

    fn get_obj_prop(&self, hid: usize, key: &str) -> EvalResult<JsVal<'p, 'a>> {
        match &self.heap[hid] {
            HeapObj::Obj { props, .. } => {
                if let Some((_, v)) = props.iter().rfind(|(k, _)| k == key) {
                    return Ok(v.clone());
                }
                if is_object_proto_key(key) {
                    return Err(FuelAbort);
                }
                Ok(JsVal::Undefined)
            }
            HeapObj::Arr { items, .. } => {
                if key == "length" {
                    return Ok(JsVal::Num(items.len() as f64));
                }
                if let Some(idx) = parse_canonical_array_index(key) {
                    return Ok(items
                        .get(idx)
                        .and_then(|o| o.clone())
                        .unwrap_or(JsVal::Undefined));
                }
                if is_non_canonical_numeric_key(key) {
                    return Ok(JsVal::Undefined);
                }
                Err(FuelAbort)
            }
            HeapObj::Uint8Arr(bytes) => {
                if key == "length" || key == "byteLength" {
                    return Ok(JsVal::Num(bytes.len() as f64));
                }
                if key == "byteOffset" {
                    return Ok(JsVal::Num(0.0));
                }
                if key == "BYTES_PER_ELEMENT" {
                    return Ok(JsVal::Num(1.0));
                }
                if let Some(idx) = parse_canonical_array_index(key) {
                    return Ok(bytes
                        .get(idx)
                        .map_or(JsVal::Undefined, |&b| JsVal::Num(f64::from(b))));
                }
                if is_non_canonical_numeric_key(key) {
                    return Ok(JsVal::Undefined);
                }
                Err(FuelAbort)
            }
            HeapObj::Set(items) if key == "size" => Ok(JsVal::Num(items.len() as f64)),
            HeapObj::Map(entries) if key == "size" => Ok(JsVal::Num(entries.len() as f64)),
            HeapObj::RegExp {
                pattern,
                flags,
                last_index,
            } => match key {
                "source" => Ok(JsVal::Str(JsStr::from_utf8(pattern.clone()))),
                "flags" => Ok(JsVal::Str(JsStr::from_utf8(flags.clone()))),
                "lastIndex" => Ok(JsVal::Num(*last_index as f64)),
                _ => Err(FuelAbort),
            },
            _ => Err(FuelAbort),
        }
    }

    fn set_obj_prop(&mut self, hid: usize, key: String, val: JsVal<'p, 'a>) -> EvalResult<()> {
        if hid < self.min_mutable_heap || key == "__proto__" {
            return Err(FuelAbort);
        }
        match &mut self.heap[hid] {
            HeapObj::Obj { props, owned, .. } => {
                if !*owned {
                    return Err(FuelAbort);
                }
                if let Some(slot) = props.iter_mut().rfind(|(k, _)| k == &key) {
                    slot.1 = val;
                } else {
                    if props.len() >= MAX_COLLECTION_LEN {
                        return Err(FuelAbort);
                    }
                    props.push((key, val));
                }
                Ok(())
            }
            HeapObj::Arr { items, owned } => {
                if !*owned {
                    return Err(FuelAbort);
                }
                let idx = parse_canonical_array_index(&key).ok_or(FuelAbort)?;
                if idx >= MAX_COLLECTION_LEN {
                    return Err(FuelAbort);
                }
                if idx >= items.len() {
                    items.resize(idx + 1, None);
                }
                items[idx] = Some(val);
                Ok(())
            }
            HeapObj::Uint8Arr(bytes) => {
                let idx = parse_canonical_array_index(&key).ok_or(FuelAbort)?;
                let n = val.to_number().ok_or(FuelAbort)?;
                if idx < bytes.len() {
                    bytes[idx] = js_to_uint8(n);
                }
                Ok(())
            }
            _ => Err(FuelAbort),
        }
    }

    fn call_closure(
        &mut self,
        node: PureFnNode<'p, 'a>,
        closure_env: usize,
        args: Vec<JsVal<'p, 'a>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        self.tick(2)?;
        if self.depth >= MAX_CALL_DEPTH {
            return Err(FuelAbort);
        }
        self.depth += 1;
        let call_env = self.push_fn_env(closure_env);

        let params = node.params();
        let mut no_yield = None;
        for (i, p) in params.items.iter().enumerate() {
            let arg_val = args.get(i).cloned().unwrap_or(JsVal::Undefined);
            let effective = if matches!(arg_val, JsVal::Undefined) {
                if let Some(init) = &p.initializer {
                    self.eval_expr(init, call_env, &mut no_yield)?
                } else {
                    arg_val
                }
            } else {
                arg_val
            };
            self.bind_pattern(&p.pattern, effective, call_env, false, &mut no_yield)?;
        }
        if let Some(rest) = &params.rest {
            let tail: Vec<Option<JsVal<'p, 'a>>> = args
                .into_iter()
                .skip(params.items.len())
                .map(Some)
                .collect();
            let rid = self.alloc_heap(HeapObj::Arr {
                items: tail,
                owned: true,
            })?;
            self.bind_pattern(&rest.rest.argument, JsVal::Heap(rid), call_env, false, &mut no_yield)?;
        }

        let result = if node.is_generator() {
            // Audit #17 Round 3 (`fuel_eval`): generators are lazy until first `.next()`.
            // Guard eager materialization by prohibiting any mutation to outer env frames or
            // outer heap objects during body evaluation — if the generator has observable side
            // effects before iteration, bail out soundly!
            let prev_min_env = self.min_mutable_env;
            let prev_min_heap = self.min_mutable_heap;
            self.min_mutable_env = self.min_mutable_env.max(call_env);
            self.min_mutable_heap = self.min_mutable_heap.max(self.heap.len());
            let gen_res = (|| {
                let mut yielded = Some(Vec::new());
                let mut ret_val = JsVal::Undefined;
                if let PureFnNode::Func(f) = node
                    && let Some(body) = &f.body
                    && let StmtSignal::Return(v) =
                        self.eval_stmts(&body.statements, call_env, &mut yielded)?
                {
                    ret_val = v;
                }
                let items = yielded.unwrap_or_default();
                let iid = self.alloc_heap(HeapObj::Iter {
                    items,
                    cursor: 0,
                    return_value: Box::new(ret_val),
                })?;
                Ok(JsVal::Heap(iid))
            })();
            self.min_mutable_env = prev_min_env;
            self.min_mutable_heap = prev_min_heap;
            gen_res
        } else {
            match node {
                PureFnNode::Func(f) => {
                    let Some(body) = &f.body else {
                        self.depth -= 1;
                        return Err(FuelAbort);
                    };
                    match self.eval_stmts(&body.statements, call_env, &mut None)? {
                        StmtSignal::Return(v) => Ok(v),
                        StmtSignal::Normal => Ok(JsVal::Undefined),
                        StmtSignal::Break | StmtSignal::Continue => Err(FuelAbort),
                    }
                }
                PureFnNode::Arrow(a) => {
                    if let Some(e) = a.body.as_expression() {
                        self.eval_expr(e, call_env, &mut None)
                    } else if let ArrowFunctionBody::FunctionBody(body) = &a.body {
                        match self.eval_stmts(&body.statements, call_env, &mut None)? {
                            StmtSignal::Return(v) => Ok(v),
                            StmtSignal::Normal => Ok(JsVal::Undefined),
                            StmtSignal::Break | StmtSignal::Continue => Err(FuelAbort),
                        }
                    } else {
                        Err(FuelAbort)
                    }
                }
            }
        };

        self.depth -= 1;
        result
    }

    fn eval_stmts(
        &mut self,
        stmts: &'p [Statement<'a>],
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<StmtSignal<'p, 'a>> {
        // Hoist nested function declarations
        for stmt in stmts {
            if let Statement::FunctionDeclaration(f) = stmt
                && let Some(id) = &f.id
            {
                let cid = self.alloc_closure_id();
                self.define_var(
                    env_id,
                    id.name.as_str().to_string(),
                    JsVal::Closure {
                        id: cid,
                        node: PureFnNode::Func(f),
                        env_id,
                    },
                    false,
                );
            }
        }
        for stmt in stmts {
            let sig = self.eval_stmt(stmt, env_id, yielded)?;
            if !matches!(sig, StmtSignal::Normal) {
                return Ok(sig);
            }
        }
        Ok(StmtSignal::Normal)
    }

    fn eval_stmt(
        &mut self,
        stmt: &'p Statement<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<StmtSignal<'p, 'a>> {
        self.tick(1)?;
        match stmt {
            Statement::EmptyStatement(_) | Statement::FunctionDeclaration(_) => {
                Ok(StmtSignal::Normal)
            }
            Statement::BlockStatement(b) => {
                let inner = self.push_env(env_id);
                self.eval_stmts(&b.body, inner, yielded)
            }
            Statement::ExpressionStatement(es) => {
                self.eval_expr(&es.expression, env_id, yielded)?;
                Ok(StmtSignal::Normal)
            }
            Statement::VariableDeclaration(vd) => {
                let is_const = vd.kind == VariableDeclarationKind::Const;
                let target_env = if vd.kind == VariableDeclarationKind::Var {
                    let fe = self.fn_scope_of(env_id);
                    if fe < self.min_mutable_env {
                        return Err(FuelAbort);
                    }
                    fe
                } else {
                    env_id
                };
                for d in &vd.declarations {
                    let val = match &d.init {
                        Some(init) => self.eval_expr(init, env_id, yielded)?,
                        None => {
                            // `var x;` without initializer must NOT overwrite an existing `var x`!
                            if vd.kind == VariableDeclarationKind::Var
                                && let BindingPattern::BindingIdentifier(id) = &d.id
                                && self.envs[target_env].vars.contains_key(id.name.as_str())
                            {
                                continue;
                            }
                            JsVal::Undefined
                        }
                    };
                    self.bind_pattern(&d.id, val, target_env, is_const, yielded)?;
                }
                Ok(StmtSignal::Normal)
            }
            Statement::ReturnStatement(ret) => {
                let v = match &ret.argument {
                    Some(e) => self.eval_expr(e, env_id, yielded)?,
                    None => JsVal::Undefined,
                };
                Ok(StmtSignal::Return(v))
            }
            Statement::BreakStatement(b) => {
                if b.label.is_some() {
                    return Err(FuelAbort);
                }
                Ok(StmtSignal::Break)
            }
            Statement::ContinueStatement(c) => {
                if c.label.is_some() {
                    return Err(FuelAbort);
                }
                Ok(StmtSignal::Continue)
            }
            Statement::IfStatement(ifs) => {
                let test = self.eval_expr(&ifs.test, env_id, yielded)?;
                if test.is_truthy() {
                    self.eval_stmt(&ifs.consequent, env_id, yielded)
                } else if let Some(alt) = &ifs.alternate {
                    self.eval_stmt(alt, env_id, yielded)
                } else {
                    Ok(StmtSignal::Normal)
                }
            }
            Statement::WhileStatement(w) => {
                loop {
                    self.tick(1)?;
                    if !self.eval_expr(&w.test, env_id, yielded)?.is_truthy() {
                        break;
                    }
                    match self.eval_stmt(&w.body, env_id, yielded)? {
                        StmtSignal::Normal | StmtSignal::Continue => {}
                        StmtSignal::Break => break,
                        StmtSignal::Return(v) => return Ok(StmtSignal::Return(v)),
                    }
                }
                Ok(StmtSignal::Normal)
            }
            Statement::DoWhileStatement(d) => {
                loop {
                    self.tick(1)?;
                    match self.eval_stmt(&d.body, env_id, yielded)? {
                        StmtSignal::Normal | StmtSignal::Continue => {}
                        StmtSignal::Break => break,
                        StmtSignal::Return(v) => return Ok(StmtSignal::Return(v)),
                    }
                    if !self.eval_expr(&d.test, env_id, yielded)?.is_truthy() {
                        break;
                    }
                }
                Ok(StmtSignal::Normal)
            }
            Statement::ForStatement(f) => {
                let mut loop_env = self.push_env(env_id);
                let mut is_lexical_let = false;
                if let Some(init) = &f.init {
                    match init {
                        ForStatementInit::VariableDeclaration(vd) => {
                            let is_const = vd.kind == VariableDeclarationKind::Const;
                            is_lexical_let = vd.kind == VariableDeclarationKind::Let;
                            for d in &vd.declarations {
                                let v = match &d.init {
                                    Some(e) => self.eval_expr(e, loop_env, yielded)?,
                                    None => JsVal::Undefined,
                                };
                                self.bind_pattern(&d.id, v, loop_env, is_const, yielded)?;
                            }
                        }
                        other => {
                            let e = other.as_expression().ok_or(FuelAbort)?;
                            self.eval_expr(e, loop_env, yielded)?;
                        }
                    }
                }
                loop {
                    self.tick(1)?;
                    if let Some(test) = &f.test
                        && !self.eval_expr(test, loop_env, yielded)?.is_truthy() {
                            break;
                        }
                    // ES6 per-iteration `let` binding environment so closures created in the
                    // loop body capture each iteration's own value (Audit #3 B7)!
                    if is_lexical_let {
                        let cloned_vars = self.envs[loop_env].vars.clone();
                        let next_env = self.envs.len();
                        self.envs.push(EnvFrame {
                            parent: self.envs[loop_env].parent,
                            is_fn_scope: false,
                            vars: cloned_vars,
                        });
                        loop_env = next_env;
                    }
                    match self.eval_stmt(&f.body, loop_env, yielded)? {
                        StmtSignal::Normal | StmtSignal::Continue => {}
                        StmtSignal::Break => break,
                        StmtSignal::Return(v) => return Ok(StmtSignal::Return(v)),
                    }
                    if let Some(upd) = &f.update {
                        if is_lexical_let {
                            let cloned_vars = self.envs[loop_env].vars.clone();
                            let next_env = self.envs.len();
                            self.envs.push(EnvFrame {
                                parent: self.envs[loop_env].parent,
                                is_fn_scope: false,
                                vars: cloned_vars,
                            });
                            loop_env = next_env;
                        }
                        self.eval_expr(upd, loop_env, yielded)?;
                    }
                }
                Ok(StmtSignal::Normal)
            }
            Statement::ForOfStatement(fo) => {
                if fo.r#await {
                    return Err(FuelAbort);
                }
                let rhs = self.eval_expr(&fo.right, env_id, yielded)?;
                // Audit #17 Round 3 (`fuel_eval`): iterate live `HeapObj::Arr` dynamically by index
                // so `arr.push(x)` inside `for (const v of arr)` visits newly pushed items per ECMA-262!
                if let JsVal::Heap(hid) = rhs
                    && matches!(self.heap[hid], HeapObj::Arr { .. })
                {
                    let mut idx = 0usize;
                    loop {
                        let item = match &self.heap[hid] {
                            HeapObj::Arr { items, .. } => {
                                if idx >= items.len() {
                                    break;
                                }
                                items[idx].clone().unwrap_or(JsVal::Undefined)
                            }
                            _ => return Err(FuelAbort),
                        };
                        idx += 1;
                        self.tick(1)?;
                        let iter_env = self.push_env(env_id);
                        match &fo.left {
                            ForStatementLeft::VariableDeclaration(vd) => {
                                let is_const = vd.kind == VariableDeclarationKind::Const;
                                let target_env = if vd.kind == VariableDeclarationKind::Var {
                                    self.fn_scope_of(env_id)
                                } else {
                                    iter_env
                                };
                                if vd.declarations.len() != 1 {
                                    return Err(FuelAbort);
                                }
                                self.bind_pattern(
                                    &vd.declarations[0].id,
                                    item,
                                    target_env,
                                    is_const,
                                    yielded,
                                )?;
                            }
                            other => {
                                let target = other.as_assignment_target().ok_or(FuelAbort)?;
                                self.assign_target(target, item, iter_env, yielded)?;
                            }
                        }
                        match self.eval_stmt(&fo.body, iter_env, yielded)? {
                            StmtSignal::Normal | StmtSignal::Continue => {}
                            StmtSignal::Break => break,
                            StmtSignal::Return(v) => return Ok(StmtSignal::Return(v)),
                        }
                    }
                    return Ok(StmtSignal::Normal);
                }
                let items = self.drain_iterable(&rhs)?;
                for item in items {
                    self.tick(1)?;
                    let iter_env = self.push_env(env_id);
                    match &fo.left {
                        ForStatementLeft::VariableDeclaration(vd) => {
                            let is_const = vd.kind == VariableDeclarationKind::Const;
                            let target_env = if vd.kind == VariableDeclarationKind::Var {
                                self.fn_scope_of(env_id)
                            } else {
                                iter_env
                            };
                            if vd.declarations.len() != 1 {
                                return Err(FuelAbort);
                            }
                            self.bind_pattern(
                                &vd.declarations[0].id,
                                item,
                                target_env,
                                is_const,
                                yielded,
                            )?;
                        }
                        other => {
                            let target = other.as_assignment_target().ok_or(FuelAbort)?;
                            self.assign_target(target, item, iter_env, yielded)?;
                        }
                    }
                    match self.eval_stmt(&fo.body, iter_env, yielded)? {
                        StmtSignal::Normal | StmtSignal::Continue => {}
                        StmtSignal::Break => break,
                        StmtSignal::Return(v) => return Ok(StmtSignal::Return(v)),
                    }
                }
                Ok(StmtSignal::Normal)
            }
            Statement::SwitchStatement(sw) => {
                let disc = self.eval_expr(&sw.discriminant, env_id, yielded)?;
                let sw_env = self.push_env(env_id);
                let mut matched = false;
                let mut default_idx = None;
                for (i, case) in sw.cases.iter().enumerate() {
                    if let Some(test) = &case.test {
                        if !matched {
                            let tv = self.eval_expr(test, sw_env, yielded)?;
                            if disc.strict_eq(&tv) {
                                matched = true;
                            }
                        }
                    } else {
                        default_idx = Some(i);
                    }
                    if matched {
                        match self.eval_stmts(&case.consequent, sw_env, yielded)? {
                            StmtSignal::Normal => {}
                            StmtSignal::Break => return Ok(StmtSignal::Normal),
                            sig => return Ok(sig),
                        }
                    }
                }
                if !matched
                    && let Some(di) = default_idx {
                        for case in &sw.cases[di..] {
                            match self.eval_stmts(&case.consequent, sw_env, yielded)? {
                                StmtSignal::Normal => {}
                                StmtSignal::Break => return Ok(StmtSignal::Normal),
                                sig => return Ok(sig),
                            }
                        }
                    }
                Ok(StmtSignal::Normal)
            }
            _ => Err(FuelAbort),
        }
    }

    fn assign_member_prop(
        &mut self,
        obj: &JsVal<'p, 'a>,
        key: &str,
        val: JsVal<'p, 'a>,
    ) -> EvalResult<()> {
        let JsVal::Heap(hid) = *obj else {
            return Err(FuelAbort);
        };
        self.set_obj_prop(hid, key.to_string(), val)
    }

    fn assign_target(
        &mut self,
        target: &'p AssignmentTarget<'a>,
        val: JsVal<'p, 'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<()> {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                self.assign_var(env_id, id.name.as_str(), val)
            }
            AssignmentTarget::StaticMemberExpression(me) => {
                let JsVal::Heap(hid) = self.eval_expr(&me.object, env_id, yielded)? else {
                    return Err(FuelAbort);
                };
                self.set_obj_prop(hid, me.property.name.as_str().to_string(), val)
            }
            AssignmentTarget::ComputedMemberExpression(me) => {
                let JsVal::Heap(hid) = self.eval_expr(&me.object, env_id, yielded)? else {
                    return Err(FuelAbort);
                };
                let key = self
                    .eval_expr(&me.expression, env_id, yielded)?
                    .to_js_string()
                    .ok_or(FuelAbort)?;
                self.set_obj_prop(hid, key, val)
            }
            _ => Err(FuelAbort),
        }
    }

    fn eval_expr(
        &mut self,
        expr: &'p Expression<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        self.tick(1)?;
        match unwrap_parens(expr) {
            Expression::StringLiteral(s) => s
                .value
                .as_str()
                .map(|v| JsVal::Str(JsStr::from_utf8(v.to_string())))
                .ok_or(FuelAbort),
            Expression::NumericLiteral(n) => Ok(JsVal::Num(n.value)),
            Expression::BooleanLiteral(b) => Ok(JsVal::Bool(b.value)),
            Expression::NullLiteral(_) => Ok(JsVal::Null),
            Expression::RegExpLiteral(re) => {
                let id = self.alloc_heap(HeapObj::RegExp {
                    pattern: re.regex.pattern.text.as_str().to_string(),
                    flags: re.regex.flags.to_string(),
                    last_index: 0,
                })?;
                Ok(JsVal::Heap(id))
            }
            Expression::TemplateLiteral(t) => {
                let mut out = JsStr::from_utf8(String::new());
                for (i, q) in t.quasis.iter().enumerate() {
                    let cooked = q.value.cooked.as_ref().and_then(|c| c.as_str()).ok_or(FuelAbort)?;
                    out = out.concat(&JsStr::from_utf8(cooked.to_string()));
                    if let Some(e) = t.expressions.get(i) {
                        let v = self.eval_expr(e, env_id, yielded)?;
                        let part = v.to_js_str().ok_or(FuelAbort)?;
                        out = out.concat(&part);
                    }
                }
                Ok(JsVal::Str(out))
            }
            Expression::Identifier(id) => self.lookup(env_id, id.name.as_str()).ok_or(FuelAbort),
            Expression::ArrowFunctionExpression(a) => {
                if a.r#async {
                    return Err(FuelAbort);
                }
                let id = self.alloc_closure_id();
                Ok(JsVal::Closure {
                    id,
                    node: PureFnNode::Arrow(a),
                    env_id,
                })
            }
            Expression::FunctionExpression(f) => {
                if f.r#async {
                    return Err(FuelAbort);
                }
                let id = self.alloc_closure_id();
                Ok(JsVal::Closure {
                    id,
                    node: PureFnNode::Func(f),
                    env_id,
                })
            }
            Expression::ArrayExpression(arr) => {
                let mut items: Vec<Option<JsVal<'p, 'a>>> = Vec::with_capacity(arr.elements.len());
                for el in &arr.elements {
                    match el {
                        ArrayExpressionElement::Elision(_) => {
                            if items.len() >= MAX_COLLECTION_LEN {
                                return Err(FuelAbort);
                            }
                            items.push(None);
                        }
                        ArrayExpressionElement::SpreadElement(sp) => {
                            let sv = self.eval_expr(&sp.argument, env_id, yielded)?;
                            let drained = self.drain_iterable(&sv)?;
                            if items.len() + drained.len() > MAX_COLLECTION_LEN {
                                return Err(FuelAbort);
                            }
                            for it in drained {
                                items.push(Some(it));
                            }
                        }
                        other => {
                            let e = other.as_expression().ok_or(FuelAbort)?;
                            if items.len() >= MAX_COLLECTION_LEN {
                                return Err(FuelAbort);
                            }
                            let v = self.eval_expr(e, env_id, yielded)?;
                            items.push(Some(v));
                        }
                    }
                }
                let id = self.alloc_heap(HeapObj::Arr { items, owned: true })?;
                Ok(JsVal::Heap(id))
            }
            Expression::ObjectExpression(obj) => {
                let mut props: Vec<(String, JsVal<'p, 'a>)> = Vec::with_capacity(obj.properties.len());
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(op) => {
                            let k = self.eval_property_key(&op.key, env_id, yielded)?;
                            if k == "__proto__" {
                                return Err(FuelAbort);
                            }
                            let v = self.eval_expr(&op.value, env_id, yielded)?;
                            if let Some(slot) = props.iter_mut().rfind(|(ek, _)| ek == &k) {
                                slot.1 = v;
                            } else {
                                if props.len() >= MAX_COLLECTION_LEN {
                                    return Err(FuelAbort);
                                }
                                props.push((k, v));
                            }
                        }
                        ObjectPropertyKind::SpreadProperty(sp) => {
                            let JsVal::Heap(hid) =
                                self.eval_expr(&sp.argument, env_id, yielded)?
                            else {
                                return Err(FuelAbort);
                            };
                            let extra = match &self.heap[hid] {
                                HeapObj::Obj { props: ep, .. } => ep.clone(),
                                _ => return Err(FuelAbort),
                            };
                            for (k, v) in extra {
                                if k == "__proto__" {
                                    return Err(FuelAbort);
                                }
                                if let Some(slot) = props.iter_mut().rfind(|(ek, _)| ek == &k) {
                                    slot.1 = v;
                                } else {
                                    if props.len() >= MAX_COLLECTION_LEN {
                                        return Err(FuelAbort);
                                    }
                                    props.push((k, v));
                                }
                            }
                        }
                        ObjectPropertyKind::MethodProperty(_) => return Err(FuelAbort),
                    }
                }
                let id = self.alloc_heap(HeapObj::Obj {
                    props,
                    null_proto: false,
                    owned: true,
                })?;
                Ok(JsVal::Heap(id))
            }
            Expression::UnaryExpression(u) => self.eval_unary(u, env_id, yielded),
            Expression::BinaryExpression(b) => self.eval_binary(b, env_id, yielded),
            Expression::LogicalExpression(l) => {
                let lv = self.eval_expr(&l.left, env_id, yielded)?;
                match l.operator {
                    LogicalOperator::And => {
                        if !lv.is_truthy() {
                            Ok(lv)
                        } else {
                            self.eval_expr(&l.right, env_id, yielded)
                        }
                    }
                    LogicalOperator::Or => {
                        if lv.is_truthy() {
                            Ok(lv)
                        } else {
                            self.eval_expr(&l.right, env_id, yielded)
                        }
                    }
                    LogicalOperator::Coalesce => {
                        if !matches!(lv, JsVal::Null | JsVal::Undefined) {
                            Ok(lv)
                        } else {
                            self.eval_expr(&l.right, env_id, yielded)
                        }
                    }
                }
            }
            Expression::ConditionalExpression(c) => {
                if self.eval_expr(&c.test, env_id, yielded)?.is_truthy() {
                    self.eval_expr(&c.consequent, env_id, yielded)
                } else {
                    self.eval_expr(&c.alternate, env_id, yielded)
                }
            }
            Expression::SequenceExpression(seq) => {
                let mut last = JsVal::Undefined;
                for e in &seq.expressions {
                    last = self.eval_expr(e, env_id, yielded)?;
                }
                Ok(last)
            }
            Expression::AssignmentExpression(a) => self.eval_assignment(a, env_id, yielded),
            Expression::UpdateExpression(u) => self.eval_update(u, env_id, yielded),
            Expression::StaticMemberExpression(me) => {
                let obj = self.eval_expr(&me.object, env_id, yielded)?;
                if me.optional && matches!(obj, JsVal::Null | JsVal::Undefined) {
                    return Ok(JsVal::Undefined);
                }
                let prop = me.property.name.as_str();
                self.eval_member_read(&obj, prop)
            }
            Expression::ComputedMemberExpression(me) => {
                let obj = self.eval_expr(&me.object, env_id, yielded)?;
                if me.optional && matches!(obj, JsVal::Null | JsVal::Undefined) {
                    return Ok(JsVal::Undefined);
                }
                let key = self
                    .eval_expr(&me.expression, env_id, yielded)?
                    .to_js_string()
                    .ok_or(FuelAbort)?;
                self.eval_member_read(&obj, &key)
            }
            Expression::CallExpression(call) => self.eval_call(call, env_id, yielded),
            Expression::NewExpression(ne) => self.eval_new(ne, env_id, yielded),
            Expression::YieldExpression(y) => {
                if yielded.is_none() {
                    return Err(FuelAbort);
                }
                if y.delegate {
                    let arg = y.argument.as_ref().ok_or(FuelAbort)?;
                    let mut tmp = None;
                    let val = self.eval_expr(arg, env_id, &mut tmp)?;
                    let (items, ret_val) = self.drain_iterable_with_ret(&val)?;
                    let buf = yielded.as_mut().ok_or(FuelAbort)?;
                    if buf.len() + items.len() > MAX_COLLECTION_LEN {
                        return Err(FuelAbort);
                    }
                    buf.extend(items);
                    Ok(ret_val)
                } else {
                    let val = match &y.argument {
                        Some(arg) => {
                            let mut tmp = None;
                            self.eval_expr(arg, env_id, &mut tmp)?
                        }
                        None => JsVal::Undefined,
                    };
                    let buf = yielded.as_mut().ok_or(FuelAbort)?;
                    if buf.len() >= MAX_COLLECTION_LEN {
                        return Err(FuelAbort);
                    }
                    buf.push(val);
                    Ok(JsVal::Undefined)
                }
            }
            _ => Err(FuelAbort),
        }
    }

    fn eval_member_read(&self, obj: &JsVal<'p, 'a>, key: &str) -> EvalResult<JsVal<'p, 'a>> {
        match obj {
            JsVal::Str(s) => {
                if key == "length" {
                    return Ok(JsVal::Num(s.utf16_len() as f64));
                }
                if let Some(idx) = parse_canonical_array_index(key) {
                    let unit = match s {
                        JsStr::Utf8(st) => st.encode_utf16().nth(idx),
                        JsStr::Utf16(u) => u.get(idx).copied(),
                    };
                    return Ok(unit.map_or(JsVal::Undefined, |u| JsVal::Str(JsStr::from_utf16(&[u]))));
                }
                if is_non_canonical_numeric_key(key) {
                    return Ok(JsVal::Undefined);
                }
                Err(FuelAbort)
            }
            JsVal::Heap(hid) => self.get_obj_prop(*hid, key),
            _ => Err(FuelAbort),
        }
    }

    fn eval_unary(
        &mut self,
        u: &'p oxc_ast::ast::UnaryExpression<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        let v = self.eval_expr(&u.argument, env_id, yielded)?;
        match u.operator {
            UnaryOperator::LogicalNot => Ok(JsVal::Bool(!v.is_truthy())),
            UnaryOperator::UnaryNegation => Ok(JsVal::Num(-v.to_number().ok_or(FuelAbort)?)),
            UnaryOperator::UnaryPlus => Ok(JsVal::Num(v.to_number().ok_or(FuelAbort)?)),
            UnaryOperator::BitwiseNot => {
                let n = js_to_int32(v.to_number().ok_or(FuelAbort)?);
                Ok(JsVal::Num(f64::from(!n)))
            }
            UnaryOperator::Void => Ok(JsVal::Undefined),
            UnaryOperator::Typeof => {
                let t = match v {
                    JsVal::Undefined => "undefined",
                    JsVal::Null | JsVal::Heap(_) => "object",
                    JsVal::Bool(_) => "boolean",
                    JsVal::Num(_) => "number",
                    JsVal::Str(_) => "string",
                    JsVal::Closure { .. } => "function",
                };
                Ok(JsVal::Str(JsStr::from_utf8(t.to_string())))
            }
            UnaryOperator::Delete => Err(FuelAbort),
        }
    }

    fn eval_binary(
        &mut self,
        b: &'p oxc_ast::ast::BinaryExpression<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        let lv = self.eval_expr(&b.left, env_id, yielded)?;
        let rv = self.eval_expr(&b.right, env_id, yielded)?;
        match b.operator {
            BinaryOperator::StrictEquality => Ok(JsVal::Bool(lv.strict_eq(&rv))),
            BinaryOperator::StrictInequality => Ok(JsVal::Bool(!lv.strict_eq(&rv))),
            BinaryOperator::Equality => Ok(JsVal::Bool(loose_eq(&lv, &rv)?)),
            BinaryOperator::Inequality => Ok(JsVal::Bool(!loose_eq(&lv, &rv)?)),
            BinaryOperator::Addition => match (&lv, &rv) {
                (JsVal::Str(a), _) => {
                    let b_str = rv.to_js_str().ok_or(FuelAbort)?;
                    Ok(JsVal::Str(a.concat(&b_str)))
                }
                (_, JsVal::Str(b_str)) => {
                    let a_str = lv.to_js_str().ok_or(FuelAbort)?;
                    Ok(JsVal::Str(a_str.concat(b_str)))
                }
                _ => Ok(JsVal::Num(
                    lv.to_number().ok_or(FuelAbort)? + rv.to_number().ok_or(FuelAbort)?,
                )),
            },
            BinaryOperator::Subtraction => Ok(JsVal::Num(
                lv.to_number().ok_or(FuelAbort)? - rv.to_number().ok_or(FuelAbort)?,
            )),
            BinaryOperator::Multiplication => Ok(JsVal::Num(
                lv.to_number().ok_or(FuelAbort)? * rv.to_number().ok_or(FuelAbort)?,
            )),
            BinaryOperator::Division => Ok(JsVal::Num(
                lv.to_number().ok_or(FuelAbort)? / rv.to_number().ok_or(FuelAbort)?,
            )),
            BinaryOperator::Remainder => Ok(JsVal::Num(
                lv.to_number().ok_or(FuelAbort)? % rv.to_number().ok_or(FuelAbort)?,
            )),
            BinaryOperator::Exponential => Ok(JsVal::Num(js_pow(
                lv.to_number().ok_or(FuelAbort)?,
                rv.to_number().ok_or(FuelAbort)?,
            )?)),
            BinaryOperator::LessThan => match (&lv, &rv) {
                (JsVal::Str(a), JsVal::Str(b_str)) => {
                    Ok(JsVal::Bool(a.cmp_utf16(b_str) == Ordering::Less))
                }
                _ => Ok(JsVal::Bool(
                    lv.to_number().ok_or(FuelAbort)? < rv.to_number().ok_or(FuelAbort)?,
                )),
            },
            BinaryOperator::LessEqualThan => match (&lv, &rv) {
                (JsVal::Str(a), JsVal::Str(b_str)) => {
                    Ok(JsVal::Bool(a.cmp_utf16(b_str) != Ordering::Greater))
                }
                _ => Ok(JsVal::Bool(
                    lv.to_number().ok_or(FuelAbort)? <= rv.to_number().ok_or(FuelAbort)?,
                )),
            },
            BinaryOperator::GreaterThan => match (&lv, &rv) {
                (JsVal::Str(a), JsVal::Str(b_str)) => {
                    Ok(JsVal::Bool(a.cmp_utf16(b_str) == Ordering::Greater))
                }
                _ => Ok(JsVal::Bool(
                    lv.to_number().ok_or(FuelAbort)? > rv.to_number().ok_or(FuelAbort)?,
                )),
            },
            BinaryOperator::GreaterEqualThan => match (&lv, &rv) {
                (JsVal::Str(a), JsVal::Str(b_str)) => {
                    Ok(JsVal::Bool(a.cmp_utf16(b_str) != Ordering::Less))
                }
                _ => Ok(JsVal::Bool(
                    lv.to_number().ok_or(FuelAbort)? >= rv.to_number().ok_or(FuelAbort)?,
                )),
            },
            BinaryOperator::ShiftLeft => {
                let a = js_to_int32(lv.to_number().ok_or(FuelAbort)?);
                let s = js_to_uint32(rv.to_number().ok_or(FuelAbort)?) & 0x1f;
                Ok(JsVal::Num(f64::from(a.wrapping_shl(s))))
            }
            BinaryOperator::ShiftRight => {
                let a = js_to_int32(lv.to_number().ok_or(FuelAbort)?);
                let s = js_to_uint32(rv.to_number().ok_or(FuelAbort)?) & 0x1f;
                Ok(JsVal::Num(f64::from(a.wrapping_shr(s))))
            }
            BinaryOperator::ShiftRightZeroFill => {
                let a = js_to_uint32(lv.to_number().ok_or(FuelAbort)?);
                let s = js_to_uint32(rv.to_number().ok_or(FuelAbort)?) & 0x1f;
                Ok(JsVal::Num(f64::from(a.wrapping_shr(s))))
            }
            BinaryOperator::BitwiseAnd => {
                let a = js_to_int32(lv.to_number().ok_or(FuelAbort)?);
                let b_int = js_to_int32(rv.to_number().ok_or(FuelAbort)?);
                Ok(JsVal::Num(f64::from(a & b_int)))
            }
            BinaryOperator::BitwiseOR => {
                let a = js_to_int32(lv.to_number().ok_or(FuelAbort)?);
                let b_int = js_to_int32(rv.to_number().ok_or(FuelAbort)?);
                Ok(JsVal::Num(f64::from(a | b_int)))
            }
            BinaryOperator::BitwiseXOR => {
                let a = js_to_int32(lv.to_number().ok_or(FuelAbort)?);
                let b_int = js_to_int32(rv.to_number().ok_or(FuelAbort)?);
                Ok(JsVal::Num(f64::from(a ^ b_int)))
            }
            BinaryOperator::In => {
                let key = lv.to_js_string().ok_or(FuelAbort)?;
                let JsVal::Heap(hid) = rv else {
                    return Err(FuelAbort);
                };
                match &self.heap[hid] {
                    HeapObj::Obj { props, .. } => {
                        if props.iter().any(|(k, _)| k == &key) {
                            Ok(JsVal::Bool(true))
                        } else if is_object_proto_key(&key) {
                            Err(FuelAbort)
                        } else {
                            Ok(JsVal::Bool(false))
                        }
                    }
                    HeapObj::Arr { items, .. } => {
                        if let Some(idx) = parse_canonical_array_index(&key) {
                            Ok(JsVal::Bool(items.get(idx).is_some_and(Option::is_some)))
                        } else if key == "length" {
                            Ok(JsVal::Bool(true))
                        } else if is_non_canonical_numeric_key(&key) {
                            Ok(JsVal::Bool(false))
                        } else {
                            Err(FuelAbort)
                        }
                    }
                    _ => Err(FuelAbort),
                }
            }
            BinaryOperator::Instanceof => Err(FuelAbort),
        }
    }

    fn eval_assignment(
        &mut self,
        a: &'p oxc_ast::ast::AssignmentExpression<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        // Audit #17 (`fuel_eval.rs:2089`): resolve LHS target reference ONCE BEFORE evaluating RHS,
        // so `a[i++] += 5` and `a[i++] = v` evaluate `i++` exactly ONCE in strict ECMA-262 order!
        enum ResolvedTarget<'p, 'a> {
            Var(&'a str),
            Member(JsVal<'p, 'a>, String),
        }
        let resolved: Option<ResolvedTarget<'p, 'a>> = match &a.left {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                Some(ResolvedTarget::Var(id.name.as_str()))
            }
            AssignmentTarget::StaticMemberExpression(me) => {
                let obj = self.eval_expr(&me.object, env_id, yielded)?;
                Some(ResolvedTarget::Member(obj, me.property.name.as_str().to_string()))
            }
            AssignmentTarget::ComputedMemberExpression(me) => {
                let obj = self.eval_expr(&me.object, env_id, yielded)?;
                let k = self
                    .eval_expr(&me.expression, env_id, yielded)?
                    .to_js_string()
                    .ok_or(FuelAbort)?;
                Some(ResolvedTarget::Member(obj, k))
            }
            _ => None,
        };

        if a.operator == AssignmentOperator::Assign {
            let val = self.eval_expr(&a.right, env_id, yielded)?;
            match resolved {
                Some(ResolvedTarget::Var(name)) => self.assign_var(env_id, name, val.clone())?,
                Some(ResolvedTarget::Member(obj, k)) => {
                    self.assign_member_prop(&obj, &k, val.clone())?
                }
                None => self.assign_target(&a.left, val.clone(), env_id, yielded)?,
            }
            return Ok(val);
        }

        let target = resolved.ok_or(FuelAbort)?;
        let cur = match &target {
            ResolvedTarget::Var(name) => self.lookup(env_id, name).ok_or(FuelAbort)?,
            ResolvedTarget::Member(obj, k) => self.eval_member_read(obj, k)?,
        };
        let rhs = self.eval_expr(&a.right, env_id, yielded)?;
        let next = match a.operator {
            AssignmentOperator::Addition => match (&cur, &rhs) {
                (JsVal::Str(s), _) => {
                    let r = rhs.to_js_str().ok_or(FuelAbort)?;
                    JsVal::Str(s.concat(&r))
                }
                (_, JsVal::Str(s)) => {
                    let l = cur.to_js_str().ok_or(FuelAbort)?;
                    JsVal::Str(l.concat(s))
                }
                _ => JsVal::Num(
                    cur.to_number().ok_or(FuelAbort)? + rhs.to_number().ok_or(FuelAbort)?,
                ),
            },
            AssignmentOperator::Subtraction => {
                JsVal::Num(cur.to_number().ok_or(FuelAbort)? - rhs.to_number().ok_or(FuelAbort)?)
            }
            AssignmentOperator::Multiplication => {
                JsVal::Num(cur.to_number().ok_or(FuelAbort)? * rhs.to_number().ok_or(FuelAbort)?)
            }
            AssignmentOperator::Division => {
                JsVal::Num(cur.to_number().ok_or(FuelAbort)? / rhs.to_number().ok_or(FuelAbort)?)
            }
            AssignmentOperator::Remainder => {
                JsVal::Num(cur.to_number().ok_or(FuelAbort)? % rhs.to_number().ok_or(FuelAbort)?)
            }
            AssignmentOperator::Exponential => JsVal::Num(js_pow(
                cur.to_number().ok_or(FuelAbort)?,
                rhs.to_number().ok_or(FuelAbort)?,
            )?),
            AssignmentOperator::BitwiseOR => JsVal::Num(f64::from(
                js_to_int32(cur.to_number().ok_or(FuelAbort)?)
                    | js_to_int32(rhs.to_number().ok_or(FuelAbort)?),
            )),
            AssignmentOperator::BitwiseAnd => JsVal::Num(f64::from(
                js_to_int32(cur.to_number().ok_or(FuelAbort)?)
                    & js_to_int32(rhs.to_number().ok_or(FuelAbort)?),
            )),
            AssignmentOperator::BitwiseXOR => JsVal::Num(f64::from(
                js_to_int32(cur.to_number().ok_or(FuelAbort)?)
                    ^ js_to_int32(rhs.to_number().ok_or(FuelAbort)?),
            )),
            AssignmentOperator::ShiftLeft => {
                let s = js_to_uint32(rhs.to_number().ok_or(FuelAbort)?) & 0x1f;
                JsVal::Num(f64::from(
                    js_to_int32(cur.to_number().ok_or(FuelAbort)?).wrapping_shl(s),
                ))
            }
            AssignmentOperator::ShiftRight => {
                let s = js_to_uint32(rhs.to_number().ok_or(FuelAbort)?) & 0x1f;
                JsVal::Num(f64::from(
                    js_to_int32(cur.to_number().ok_or(FuelAbort)?).wrapping_shr(s),
                ))
            }
            AssignmentOperator::ShiftRightZeroFill => {
                let s = js_to_uint32(rhs.to_number().ok_or(FuelAbort)?) & 0x1f;
                JsVal::Num(f64::from(
                    js_to_uint32(cur.to_number().ok_or(FuelAbort)?).wrapping_shr(s),
                ))
            }
            _ => return Err(FuelAbort),
        };
        match target {
            ResolvedTarget::Var(name) => self.assign_var(env_id, name, next.clone())?,
            ResolvedTarget::Member(obj, k) => self.assign_member_prop(&obj, &k, next.clone())?,
        }
        Ok(next)
    }

    fn eval_update(
        &mut self,
        u: &'p oxc_ast::ast::UpdateExpression<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        let delta = match u.operator {
            UpdateOperator::Increment => 1.0,
            UpdateOperator::Decrement => -1.0,
        };
        match &u.argument {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                let cur = self
                    .lookup(env_id, id.name.as_str())
                    .ok_or(FuelAbort)?
                    .to_number()
                    .ok_or(FuelAbort)?;
                let next = cur + delta;
                self.assign_var(env_id, id.name.as_str(), JsVal::Num(next))?;
                Ok(JsVal::Num(if u.prefix { next } else { cur }))
            }
            SimpleAssignmentTarget::StaticMemberExpression(me) => {
                let JsVal::Heap(hid) = self.eval_expr(&me.object, env_id, yielded)? else {
                    return Err(FuelAbort);
                };
                let key = me.property.name.as_str();
                let cur = self.get_obj_prop(hid, key)?.to_number().ok_or(FuelAbort)?;
                let next = cur + delta;
                self.set_obj_prop(hid, key.to_string(), JsVal::Num(next))?;
                Ok(JsVal::Num(if u.prefix { next } else { cur }))
            }
            SimpleAssignmentTarget::ComputedMemberExpression(me) => {
                let JsVal::Heap(hid) = self.eval_expr(&me.object, env_id, yielded)? else {
                    return Err(FuelAbort);
                };
                let key = self
                    .eval_expr(&me.expression, env_id, yielded)?
                    .to_js_string()
                    .ok_or(FuelAbort)?;
                let cur = self.get_obj_prop(hid, &key)?.to_number().ok_or(FuelAbort)?;
                let next = cur + delta;
                self.set_obj_prop(hid, key, JsVal::Num(next))?;
                Ok(JsVal::Num(if u.prefix { next } else { cur }))
            }
            _ => Err(FuelAbort),
        }
    }

    fn eval_args(
        &mut self,
        args: &'p [oxc_ast::ast::Argument<'a>],
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<Vec<JsVal<'p, 'a>>> {
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            match a {
                oxc_ast::ast::Argument::SpreadElement(sp) => {
                    let sv = self.eval_expr(&sp.argument, env_id, yielded)?;
                    let items = self.drain_iterable(&sv)?;
                    if out.len() + items.len() > MAX_COLLECTION_LEN {
                        return Err(FuelAbort);
                    }
                    out.extend(items);
                }
                other => {
                    let e = other.as_expression().ok_or(FuelAbort)?;
                    out.push(self.eval_expr(e, env_id, yielded)?);
                }
            }
        }
        Ok(out)
    }

    fn eval_new(
        &mut self,
        ne: &'p oxc_ast::ast::NewExpression<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        if !self.allow_comptime_builtins {
            return Err(FuelAbort);
        }
        let Expression::Identifier(id) = unwrap_parens(&ne.callee) else {
            return Err(FuelAbort);
        };
        let name = id.name.as_str();
        if self.lookup(env_id, name).is_some()
            || self.shadowed.is_shadowed(name)
            || self.fn_table.top_level_declared.contains(name)
        {
            return Err(FuelAbort);
        }
        let args = self.eval_args(&ne.arguments, env_id, yielded)?;
        match name {
            "Uint8Array" => {
                let bytes = match args.first() {
                    None | Some(JsVal::Undefined) => Vec::new(),
                    Some(JsVal::Num(n)) => {
                        if !n.is_finite() || *n < 0.0 || n.trunc() > MAX_COLLECTION_LEN as f64 {
                            return Err(FuelAbort);
                        }
                        vec![0u8; n.trunc() as usize]
                    }
                    Some(iter_val @ JsVal::Heap(_)) => {
                        let items = self.drain_iterable(iter_val)?;
                        if items.len() > MAX_COLLECTION_LEN {
                            return Err(FuelAbort);
                        }
                        let mut b = Vec::with_capacity(items.len());
                        for it in items {
                            let n = it.to_number().ok_or(FuelAbort)?;
                            b.push(js_to_uint8(n));
                        }
                        b
                    }
                    _ => return Err(FuelAbort),
                };
                let hid = self.alloc_heap(HeapObj::Uint8Arr(bytes))?;
                Ok(JsVal::Heap(hid))
            }
            "RegExp" => {
                let pattern = match args.first() {
                    Some(JsVal::Str(s)) => s.as_utf8().ok_or(FuelAbort)?.to_string(),
                    None | Some(JsVal::Undefined) => "(?:)".to_string(),
                    _ => return Err(FuelAbort),
                };
                let flags = match args.get(1) {
                    Some(JsVal::Str(s)) => s.as_utf8().ok_or(FuelAbort)?.to_string(),
                    None | Some(JsVal::Undefined) => String::new(),
                    _ => return Err(FuelAbort),
                };
                // Validate flags contain only valid JS regex flags without duplicates
                let mut seen_flags = FxHashSet::default();
                for ch in flags.chars() {
                    if !matches!(ch, 'd' | 'g' | 'i' | 'm' | 's' | 'u' | 'v' | 'y')
                        || !seen_flags.insert(ch)
                    {
                        return Err(FuelAbort);
                    }
                }
                let hid = self.alloc_heap(HeapObj::RegExp {
                    pattern,
                    flags,
                    last_index: 0,
                })?;
                Ok(JsVal::Heap(hid))
            }
            "Set" => {
                let mut items = Vec::new();
                if let Some(arg) = args.first()
                    && !matches!(arg, JsVal::Undefined | JsVal::Null) {
                        for it in self.drain_iterable(arg)? {
                            if !items.iter().any(|x: &JsVal<'p, 'a>| same_value_zero(x, &it)) {
                                if items.len() >= MAX_COLLECTION_LEN {
                                    return Err(FuelAbort);
                                }
                                items.push(it);
                            }
                        }
                    }
                let hid = self.alloc_heap(HeapObj::Set(items))?;
                Ok(JsVal::Heap(hid))
            }
            "Map" => {
                let mut entries: Vec<(JsVal<'p, 'a>, JsVal<'p, 'a>)> = Vec::new();
                if let Some(arg) = args.first()
                    && !matches!(arg, JsVal::Undefined | JsVal::Null) {
                        for pair in self.drain_iterable(arg)? {
                            let kv = self.drain_iterable(&pair)?;
                            if kv.len() < 2 {
                                return Err(FuelAbort);
                            }
                            let k = kv[0].clone();
                            let v = kv[1].clone();
                            if let Some(slot) = entries.iter_mut().find(|(ek, _)| same_value_zero(ek, &k))
                            {
                                slot.1 = v;
                            } else {
                                if entries.len() >= MAX_COLLECTION_LEN {
                                    return Err(FuelAbort);
                                }
                                entries.push((k, v));
                            }
                        }
                    }
                let hid = self.alloc_heap(HeapObj::Map(entries))?;
                Ok(JsVal::Heap(hid))
            }
            _ => Err(FuelAbort),
        }
    }

    fn eval_call(
        &mut self,
        call: &'p CallExpression<'a>,
        env_id: usize,
        yielded: &mut Option<Vec<JsVal<'p, 'a>>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        let callee = unwrap_parens(&call.callee);

        // 1. Static global namespace calls: Math.*, Number.*, Array.from/isArray, Object.*, String.fromCharCode, JSON.stringify
        if let Expression::StaticMemberExpression(me) = callee
            && let Expression::Identifier(ns_id) = unwrap_parens(&me.object) {
                let ns = ns_id.name.as_str();
                if self.lookup(env_id, ns).is_none() {
                    if self.shadowed.is_shadowed(ns)
                        || self.fn_table.top_level_declared.contains(ns)
                    {
                        return Err(FuelAbort);
                    }
                    let args = self.eval_args(&call.arguments, env_id, yielded)?;
                    return self.eval_global_method(ns, me.property.name.as_str(), args);
                }
            }

        // 2. Method call on evaluated receiver (Array / Iterator / String / Set / Map)
        if let Expression::StaticMemberExpression(me) = callee {
            let recv = self.eval_expr(&me.object, env_id, yielded)?;
            let method = me.property.name.as_str();
            let args = self.eval_args(&call.arguments, env_id, yielded)?;
            return self.eval_receiver_method(recv, method, args);
        }

        // 2.5 Global primitive conversion calls: Number(x), String(x), Boolean(x)
        if let Expression::Identifier(id) = callee {
            let name = id.name.as_str();
            if matches!(name, "Number" | "String" | "Boolean")
                && self.lookup(env_id, name).is_none()
            {
                if self.shadowed.is_shadowed(name)
                    || self.fn_table.top_level_declared.contains(name)
                {
                    return Err(FuelAbort);
                }
                let args = self.eval_args(&call.arguments, env_id, yielded)?;
                return match name {
                    "Number" => Ok(JsVal::Num(match args.first() {
                        None => 0.0,
                        Some(v) => v.to_number().ok_or(FuelAbort)?,
                    })),
                    "String" => Ok(JsVal::Str(match args.first() {
                        None => JsStr::from_utf8(String::new()),
                        Some(v) => v.to_js_str().ok_or(FuelAbort)?,
                    })),
                    "Boolean" => Ok(JsVal::Bool(args.first().is_some_and(JsVal::is_truthy))),
                    _ => Err(FuelAbort),
                };
            }
        }

        // 3. Direct closure call
        let fn_val = self.eval_expr(callee, env_id, yielded)?;
        let JsVal::Closure {
            node,
            env_id: closure_env,
            ..
        } = fn_val
        else {
            return Err(FuelAbort);
        };
        let args = self.eval_args(&call.arguments, env_id, yielded)?;
        self.call_closure(node, closure_env, args)
    }

    fn eval_global_method(
        &mut self,
        ns: &str,
        method: &str,
        args: Vec<JsVal<'p, 'a>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        match ns {
            "Math" => eval_math_method(method, &args),
            "Number" => match method {
                "isFinite" => Ok(JsVal::Bool(
                    matches!(args.first(), Some(JsVal::Num(n)) if n.is_finite()),
                )),
                "isNaN" => Ok(JsVal::Bool(
                    matches!(args.first(), Some(JsVal::Num(n)) if n.is_nan()),
                )),
                "isInteger" => Ok(JsVal::Bool(
                    matches!(args.first(), Some(JsVal::Num(n)) if n.is_finite() && n.fract() == 0.0),
                )),
                _ => Err(FuelAbort),
            },
            "Array" => match method {
                "isArray" => Ok(JsVal::Bool(matches!(
                    args.first(),
                    Some(JsVal::Heap(hid)) if matches!(self.heap[*hid], HeapObj::Arr { .. })
                ))),
                "from" if args.len() == 1 => {
                    let items = self.drain_iterable(&args[0])?;
                    if items.len() > MAX_COLLECTION_LEN {
                        return Err(FuelAbort);
                    }
                    let hid = self.alloc_heap(HeapObj::Arr {
                        items: items.into_iter().map(Some).collect(),
                        owned: true,
                    })?;
                    Ok(JsVal::Heap(hid))
                }
                _ => Err(FuelAbort),
            },
            "String" => match method {
                "fromCharCode" => {
                    let mut u16s = Vec::with_capacity(args.len());
                    for a in args {
                        let n = js_to_uint32(a.to_number().ok_or(FuelAbort)?) as u16;
                        u16s.push(n);
                    }
                    Ok(JsVal::Str(JsStr::from_utf16(&u16s)))
                }
                "fromCodePoint" => {
                    let mut s = String::with_capacity(args.len());
                    for a in args {
                        let n = a.to_number().ok_or(FuelAbort)?;
                        if !n.is_finite() || n.fract() != 0.0 || n < 0.0 || n > 0x10_FFFF as f64 {
                            return Err(FuelAbort);
                        }
                        let ch = char::from_u32(n as u32).ok_or(FuelAbort)?;
                        s.push(ch);
                    }
                    Ok(JsVal::Str(JsStr::from_utf8(s)))
                }
                _ => Err(FuelAbort),
            },
            "Object" => match method {
                "create" if args.len() == 1 && matches!(args[0], JsVal::Null) => {
                    let hid = self.alloc_heap(HeapObj::Obj {
                        props: Vec::new(),
                        null_proto: true,
                        owned: true,
                    })?;
                    Ok(JsVal::Heap(hid))
                }
                "keys" if args.len() == 1 => {
                    let JsVal::Heap(hid) = args[0] else {
                        return Err(FuelAbort);
                    };
                    let keys: Vec<Option<JsVal<'p, 'a>>> = match &self.heap[hid] {
                        HeapObj::Obj { props, .. } => ordinary_own_props(props)
                            .into_iter()
                            .map(|(k, _)| Some(JsVal::Str(JsStr::from_utf8(k))))
                            .collect(),
                        _ => return Err(FuelAbort),
                    };
                    let id = self.alloc_heap(HeapObj::Arr {
                        items: keys,
                        owned: true,
                    })?;
                    Ok(JsVal::Heap(id))
                }
                "values" if args.len() == 1 => {
                    let JsVal::Heap(hid) = args[0] else {
                        return Err(FuelAbort);
                    };
                    let vals: Vec<Option<JsVal<'p, 'a>>> = match &self.heap[hid] {
                        HeapObj::Obj { props, .. } => ordinary_own_props(props)
                            .into_iter()
                            .map(|(_, v)| Some(v))
                            .collect(),
                        _ => return Err(FuelAbort),
                    };
                    let id = self.alloc_heap(HeapObj::Arr {
                        items: vals,
                        owned: true,
                    })?;
                    Ok(JsVal::Heap(id))
                }
                "entries" if args.len() == 1 => {
                    let JsVal::Heap(hid) = args[0] else {
                        return Err(FuelAbort);
                    };
                    let pairs: Vec<(String, JsVal<'p, 'a>)> = match &self.heap[hid] {
                        HeapObj::Obj { props, .. } => ordinary_own_props(props),
                        _ => return Err(FuelAbort),
                    };
                    let mut out = Vec::with_capacity(pairs.len());
                    for (k, v) in pairs {
                        let pid = self.alloc_heap(HeapObj::Arr {
                            items: vec![Some(JsVal::Str(JsStr::from_utf8(k))), Some(v)],
                            owned: true,
                        })?;
                        out.push(Some(JsVal::Heap(pid)));
                    }
                    let id = self.alloc_heap(HeapObj::Arr {
                        items: out,
                        owned: true,
                    })?;
                    Ok(JsVal::Heap(id))
                }
                "fromEntries" if args.len() == 1 => {
                    let entries = self.drain_iterable(&args[0])?;
                    let mut props: Vec<(String, JsVal<'p, 'a>)> = Vec::with_capacity(entries.len());
                    for entry in entries {
                        let kv = self.drain_iterable(&entry)?;
                        if kv.len() < 2 {
                            return Err(FuelAbort);
                        }
                        let k = kv[0].to_js_string().ok_or(FuelAbort)?;
                        if k == "__proto__" {
                            return Err(FuelAbort);
                        }
                        if let Some(slot) = props.iter_mut().rfind(|(ek, _)| ek == &k) {
                            slot.1 = kv[1].clone();
                        } else {
                            if props.len() >= MAX_COLLECTION_LEN {
                                return Err(FuelAbort);
                            }
                            props.push((k, kv[1].clone()));
                        }
                    }
                    let id = self.alloc_heap(HeapObj::Obj {
                        props,
                        null_proto: false,
                        owned: true,
                    })?;
                    Ok(JsVal::Heap(id))
                }
                _ => Err(FuelAbort),
            },
            _ => Err(FuelAbort),
        }
    }

    fn eval_receiver_method(
        &mut self,
        recv: JsVal<'p, 'a>,
        method: &str,
        args: Vec<JsVal<'p, 'a>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        match recv {
            JsVal::Str(s) => self.eval_string_method(&s, method, &args),
            JsVal::Heap(hid) => match &self.heap[hid] {
                HeapObj::Iter { .. } | HeapObj::TakeIter { .. } | HeapObj::DropIter { .. } => {
                    self.eval_iter_method(hid, method, &args)
                }
                HeapObj::Arr { .. } => self.eval_array_method(hid, method, args),
                HeapObj::Set(_) => match method {
                    "has" if args.len() == 1 => {
                        let HeapObj::Set(items) = &self.heap[hid] else {
                            return Err(FuelAbort);
                        };
                        Ok(JsVal::Bool(
                            items.iter().any(|x| same_value_zero(x, &args[0])),
                        ))
                    }
                    "add" if args.len() == 1 => {
                        let HeapObj::Set(items) = &mut self.heap[hid] else {
                            return Err(FuelAbort);
                        };
                        if !items.iter().any(|x| same_value_zero(x, &args[0])) {
                            if items.len() >= MAX_COLLECTION_LEN {
                                return Err(FuelAbort);
                            }
                            items.push(args[0].clone());
                        }
                        Ok(JsVal::Heap(hid))
                    }
                    _ => Err(FuelAbort),
                },
                HeapObj::Map(_) => match method {
                    "get" if args.len() == 1 => {
                        let HeapObj::Map(entries) = &self.heap[hid] else {
                            return Err(FuelAbort);
                        };
                        Ok(entries
                            .iter()
                            .find(|(k, _)| same_value_zero(k, &args[0]))
                            .map_or(JsVal::Undefined, |(_, v)| v.clone()))
                    }
                    "has" if args.len() == 1 => {
                        let HeapObj::Map(entries) = &self.heap[hid] else {
                            return Err(FuelAbort);
                        };
                        Ok(JsVal::Bool(
                            entries.iter().any(|(k, _)| same_value_zero(k, &args[0])),
                        ))
                    }
                    "set" if args.len() == 2 => {
                        let HeapObj::Map(entries) = &mut self.heap[hid] else {
                            return Err(FuelAbort);
                        };
                        if let Some(slot) = entries
                            .iter_mut()
                            .find(|(k, _)| same_value_zero(k, &args[0]))
                        {
                            slot.1 = args[1].clone();
                        } else {
                            if entries.len() >= MAX_COLLECTION_LEN {
                                return Err(FuelAbort);
                            }
                            entries.push((args[0].clone(), args[1].clone()));
                        }
                        Ok(JsVal::Heap(hid))
                    }
                    _ => Err(FuelAbort),
                },
                _ => Err(FuelAbort),
            },
            _ => Err(FuelAbort),
        }
    }

    fn eval_iter_method(
        &mut self,
        hid: usize,
        method: &str,
        args: &[JsVal<'p, 'a>],
    ) -> EvalResult<JsVal<'p, 'a>> {
        match method {
            "take" if args.len() == 1 => {
                let JsVal::Num(n) = args[0] else {
                    return Err(FuelAbort);
                };
                if !n.is_finite() || n < 0.0 {
                    return Err(FuelAbort);
                }
                let take_n = n.trunc() as usize;
                // Audit #17 Round 3 (`fuel_eval`): `it.take(n)` is LAZY — do NOT advance `hid`
                // until the returned iterator is actually pulled via `.next()`, `.toArray()`, or `for-of`!
                let nid = self.alloc_heap(HeapObj::TakeIter {
                    source: hid,
                    remaining: take_n,
                })?;
                Ok(JsVal::Heap(nid))
            }
            "drop" if args.len() == 1 => {
                let JsVal::Num(n) = args[0] else {
                    return Err(FuelAbort);
                };
                if !n.is_finite() || n < 0.0 {
                    return Err(FuelAbort);
                }
                let drop_n = n.trunc() as usize;
                let nid = self.alloc_heap(HeapObj::DropIter {
                    source: hid,
                    to_drop: drop_n,
                })?;
                Ok(JsVal::Heap(nid))
            }
            "next" if args.is_empty() => {
                let next_val = self.iter_next_item(hid)?;
                let (val, done) = match next_val {
                    Some(v) => (v, false),
                    None => (JsVal::Undefined, true),
                };
                let oid = self.alloc_heap(HeapObj::Obj {
                    props: vec![
                        ("value".to_string(), val),
                        ("done".to_string(), JsVal::Bool(done)),
                    ],
                    null_proto: false,
                    owned: true,
                })?;
                Ok(JsVal::Heap(oid))
            }
            "toArray" if args.is_empty() => {
                let mut rest = Vec::new();
                while let Some(item) = self.iter_next_item(hid)? {
                    if rest.len() >= MAX_COLLECTION_LEN {
                        return Err(FuelAbort);
                    }
                    rest.push(Some(item));
                }
                let aid = self.alloc_heap(HeapObj::Arr {
                    items: rest,
                    owned: true,
                })?;
                Ok(JsVal::Heap(aid))
            }
            _ => Err(FuelAbort),
        }
    }

    fn eval_array_method(
        &mut self,
        hid: usize,
        method: &str,
        args: Vec<JsVal<'p, 'a>>,
    ) -> EvalResult<JsVal<'p, 'a>> {
        let len = match &self.heap[hid] {
            HeapObj::Arr { items, .. } => items.len(),
            _ => return Err(FuelAbort),
        };
        self.tick(len + 1)?;
        match method {
            "filter" => {
                let Some(JsVal::Closure { node, env_id, .. }) = args.first().cloned() else {
                    return Err(FuelAbort);
                };
                let mut out = Vec::new();
                for i in 0..len {
                    let slot = self.read_live_array_slot(hid, i)?;
                    if let Some(el) = slot {
                        let keep = self.call_closure(
                            node,
                            env_id,
                            vec![el.clone(), JsVal::Num(i as f64), JsVal::Heap(hid)],
                        )?;
                        if keep.is_truthy() {
                            out.push(Some(el));
                        }
                    }
                }
                let aid = self.alloc_heap(HeapObj::Arr {
                    items: out,
                    owned: true,
                })?;
                Ok(JsVal::Heap(aid))
            }
            "map" => {
                let Some(JsVal::Closure { node, env_id, .. }) = args.first().cloned() else {
                    return Err(FuelAbort);
                };
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    let slot = self.read_live_array_slot(hid, i)?;
                    match slot {
                        Some(el) => {
                            let mapped = self.call_closure(
                                node,
                                env_id,
                                vec![el, JsVal::Num(i as f64), JsVal::Heap(hid)],
                            )?;
                            out.push(Some(mapped));
                        }
                        None => out.push(None),
                    }
                }
                let aid = self.alloc_heap(HeapObj::Arr {
                    items: out,
                    owned: true,
                })?;
                Ok(JsVal::Heap(aid))
            }
            "reduce" => {
                let Some(JsVal::Closure { node, env_id, .. }) = args.first().cloned() else {
                    return Err(FuelAbort);
                };
                let (mut acc, mut k) = if let Some(init) = args.get(1) {
                    (init.clone(), 0usize)
                } else {
                    let mut found = None;
                    for i in 0..len {
                        if let Some(el) = self.read_live_array_slot(hid, i)? {
                            found = Some((el, i + 1));
                            break;
                        }
                    }
                    found.ok_or(FuelAbort)?
                };
                while k < len {
                    if let Some(el) = self.read_live_array_slot(hid, k)? {
                        acc = self.call_closure(
                            node,
                            env_id,
                            vec![acc, el, JsVal::Num(k as f64), JsVal::Heap(hid)],
                        )?;
                    }
                    k += 1;
                }
                Ok(acc)
            }
            "slice" => {
                let snapshot = match &self.heap[hid] {
                    HeapObj::Arr { items, .. } => items.clone(),
                    _ => return Err(FuelAbort),
                };
                let start = js_slice_index(args.first(), snapshot.len(), 0)?;
                let end = js_slice_index(args.get(1), snapshot.len(), snapshot.len())?;
                let sliced = if start < end {
                    snapshot[start..end].to_vec()
                } else {
                    Vec::new()
                };
                let aid = self.alloc_heap(HeapObj::Arr {
                    items: sliced,
                    owned: true,
                })?;
                Ok(JsVal::Heap(aid))
            }
            "concat" => {
                let mut out = match &self.heap[hid] {
                    HeapObj::Arr { items, .. } => items.clone(),
                    _ => return Err(FuelAbort),
                };
                for a in args {
                    match a {
                        JsVal::Heap(ah) => match &self.heap[ah] {
                            HeapObj::Arr { items, .. } => {
                                if out.len() + items.len() > MAX_COLLECTION_LEN {
                                    return Err(FuelAbort);
                                }
                                out.extend(items.iter().cloned());
                            }
                            _ => {
                                if out.len() >= MAX_COLLECTION_LEN {
                                    return Err(FuelAbort);
                                }
                                out.push(Some(JsVal::Heap(ah)));
                            }
                        },
                        other => {
                            if out.len() >= MAX_COLLECTION_LEN {
                                return Err(FuelAbort);
                            }
                            out.push(Some(other));
                        }
                    }
                }
                let aid = self.alloc_heap(HeapObj::Arr {
                    items: out,
                    owned: true,
                })?;
                Ok(JsVal::Heap(aid))
            }
            "join" => {
                let sep = match args.first() {
                    None | Some(JsVal::Undefined) => JsStr::from_utf8(",".to_string()),
                    Some(v) => v.to_js_str().ok_or(FuelAbort)?,
                };
                let HeapObj::Arr { items, .. } = &self.heap[hid] else {
                    return Err(FuelAbort);
                };
                let mut out = JsStr::from_utf8(String::new());
                for (i, slot) in items.iter().enumerate() {
                    if i > 0 {
                        out = out.concat(&sep);
                    }
                    match slot {
                        None | Some(JsVal::Null) | Some(JsVal::Undefined) => {}
                        Some(v) => {
                            let part = v.to_js_str().ok_or(FuelAbort)?;
                            out = out.concat(&part);
                        }
                    }
                }
                Ok(JsVal::Str(out))
            }
            "includes" => {
                let needle = args.first().cloned().unwrap_or(JsVal::Undefined);
                let n = js_to_integer_or_infinity(args.get(1))?;
                let HeapObj::Arr { items, .. } = &self.heap[hid] else {
                    return Err(FuelAbort);
                };
                let Some(start) = array_forward_from_index(n, items.len()) else {
                    return Ok(JsVal::Bool(false));
                };
                let found = items[start..].iter().any(|slot| {
                    let v = slot.as_ref().unwrap_or(&JsVal::Undefined);
                    same_value_zero(v, &needle)
                });
                Ok(JsVal::Bool(found))
            }
            "indexOf" => {
                let needle = args.first().cloned().unwrap_or(JsVal::Undefined);
                if len == 0 {
                    return Ok(JsVal::Num(-1.0));
                }
                let n = js_to_integer_or_infinity(args.get(1))?;
                let HeapObj::Arr { items, .. } = &self.heap[hid] else {
                    return Err(FuelAbort);
                };
                let Some(start) = array_forward_from_index(n, items.len()) else {
                    return Ok(JsVal::Num(-1.0));
                };
                let pos = items[start..]
                    .iter()
                    .enumerate()
                    .find_map(|(offset, slot)| {
                        slot.as_ref()
                            .is_some_and(|v| v.strict_eq(&needle))
                            .then_some((start + offset) as f64)
                    })
                    .unwrap_or(-1.0);
                Ok(JsVal::Num(pos))
            }
            "lastIndexOf" => {
                let needle = args.first().cloned().unwrap_or(JsVal::Undefined);
                if len == 0 {
                    return Ok(JsVal::Num(-1.0));
                }
                let n = if args.len() >= 2 {
                    js_to_integer_or_infinity(args.get(1))?
                } else {
                    (len - 1) as f64
                };
                let HeapObj::Arr { items, .. } = &self.heap[hid] else {
                    return Err(FuelAbort);
                };
                let Some(start) = array_backward_from_index(n, items.len()) else {
                    return Ok(JsVal::Num(-1.0));
                };
                let pos = (0..=start)
                    .rev()
                    .find(|&i| items[i].as_ref().is_some_and(|v| v.strict_eq(&needle)))
                    .map_or(-1.0, |i| i as f64);
                Ok(JsVal::Num(pos))
            }
            "push" => {
                let HeapObj::Arr { items, owned } = &mut self.heap[hid] else {
                    return Err(FuelAbort);
                };
                if !*owned || items.len() + args.len() > MAX_COLLECTION_LEN {
                    return Err(FuelAbort);
                }
                for a in args {
                    items.push(Some(a));
                }
                Ok(JsVal::Num(items.len() as f64))
            }
            "pop" => {
                let HeapObj::Arr { items, owned } = &mut self.heap[hid] else {
                    return Err(FuelAbort);
                };
                if !*owned {
                    return Err(FuelAbort);
                }
                Ok(items.pop().flatten().unwrap_or(JsVal::Undefined))
            }
            _ => Err(FuelAbort),
        }
    }

    fn read_live_array_slot(&self, hid: usize, index: usize) -> EvalResult<Option<JsVal<'p, 'a>>> {
        match &self.heap[hid] {
            HeapObj::Arr { items, .. } => Ok(items.get(index).and_then(|s| s.clone())),
            _ => Err(FuelAbort),
        }
    }

    fn eval_string_method(
        &mut self,
        s: &JsStr,
        method: &str,
        args: &[JsVal<'p, 'a>],
    ) -> EvalResult<JsVal<'p, 'a>> {
        self.tick(1)?;
        match method {
            "toLowerCase" => {
                let utf8 = s.as_utf8().ok_or(FuelAbort)?;
                Ok(JsVal::Str(JsStr::from_utf8(utf8.to_lowercase())))
            }
            "toUpperCase" => {
                let utf8 = s.as_utf8().ok_or(FuelAbort)?;
                Ok(JsVal::Str(JsStr::from_utf8(utf8.to_uppercase())))
            }
            "trim" => Ok(JsVal::Str(trim_js_str(s, true, true))),
            "trimStart" | "trimLeft" => Ok(JsVal::Str(trim_js_str(s, true, false))),
            "trimEnd" | "trimRight" => Ok(JsVal::Str(trim_js_str(s, false, true))),
            "slice" => {
                let units = s.utf16_units();
                let start = js_slice_index(args.first(), units.len(), 0)?;
                let end = js_slice_index(args.get(1), units.len(), units.len())?;
                let out = if start < end {
                    JsStr::from_utf16(&units[start..end])
                } else {
                    JsStr::from_utf8(String::new())
                };
                Ok(JsVal::Str(out))
            }
            "substring" => {
                let units = s.utf16_units();
                let len = units.len();
                let start = clamp_u16_pos(js_to_integer_or_infinity(args.first())?, len);
                let end = match args.get(1) {
                    None | Some(JsVal::Undefined) => len,
                    Some(_) => clamp_u16_pos(js_to_integer_or_infinity(args.get(1))?, len),
                };
                let (from, to) = if start <= end { (start, end) } else { (end, start) };
                Ok(JsVal::Str(JsStr::from_utf16(&units[from..to])))
            }
            "charAt" => {
                let units = s.utf16_units();
                let pos = js_to_integer_or_infinity(args.first())?;
                if pos < 0.0 || pos >= units.len() as f64 {
                    return Ok(JsVal::Str(JsStr::from_utf8(String::new())));
                }
                let idx = pos as usize;
                Ok(JsVal::Str(JsStr::from_utf16(&units[idx..=idx])))
            }
            "charCodeAt" => {
                let units = s.utf16_units();
                let pos = js_to_integer_or_infinity(args.first())?;
                if pos < 0.0 || !pos.is_finite() || pos >= units.len() as f64 {
                    return Ok(JsVal::Num(f64::NAN));
                }
                Ok(JsVal::Num(f64::from(units[pos as usize])))
            }
            "startsWith" | "endsWith" | "includes" | "indexOf" | "lastIndexOf" => {
                eval_string_search_method(s, method, args)
            }
            "split" => self.eval_string_split(s, args),
            "repeat" => {
                let count = js_to_integer_or_infinity(args.first())?;
                if count < 0.0 || count.is_infinite() {
                    return Err(FuelAbort);
                }
                if count == 0.0 || s.is_empty() {
                    return Ok(JsVal::Str(JsStr::from_utf8(String::new())));
                }
                if count > MAX_COMPTIME_OUTPUT_CHARS as f64 {
                    return Err(FuelAbort);
                }
                let n = count as usize;
                let units = s.utf16_units();
                if n.saturating_mul(units.len()) > MAX_COMPTIME_OUTPUT_CHARS {
                    return Err(FuelAbort);
                }
                let mut repeated = Vec::with_capacity(n * units.len());
                for _ in 0..n {
                    repeated.extend_from_slice(&units);
                }
                Ok(JsVal::Str(JsStr::from_utf16(&repeated)))
            }
            _ => Err(FuelAbort),
        }
    }

    fn eval_string_split(
        &mut self,
        s: &JsStr,
        args: &[JsVal<'p, 'a>],
    ) -> EvalResult<JsVal<'p, 'a>> {
        let limit = match args.get(1) {
            None | Some(JsVal::Undefined) => u32::MAX as usize,
            Some(v) => js_to_uint32(v.to_number().ok_or(FuelAbort)?) as usize,
        };
        let sep_val = args.first();
        if matches!(sep_val, Some(JsVal::Heap(_) | JsVal::Closure { .. })) {
            return Err(FuelAbort);
        }
        let parts: Vec<Option<JsVal<'p, 'a>>> = match sep_val {
            None | Some(JsVal::Undefined) => {
                if limit == 0 {
                    Vec::new()
                } else {
                    vec![Some(JsVal::Str(s.clone()))]
                }
            }
            Some(v) => {
                let sep = v.to_js_str().ok_or(FuelAbort)?;
                if limit == 0 {
                    Vec::new()
                } else {
                    split_utf16(&s.utf16_units(), &sep.utf16_units(), limit)?
                        .into_iter()
                        .map(|p| Some(JsVal::Str(p)))
                        .collect()
                }
            }
        };
        if parts.len() > MAX_COLLECTION_LEN {
            return Err(FuelAbort);
        }
        let aid = self.alloc_heap(HeapObj::Arr {
            items: parts,
            owned: true,
        })?;
        Ok(JsVal::Heap(aid))
    }

    /// Serialize an evaluated `JsVal` to a JS literal expression.
    /// Enforces Audit #7 D7-4..D7-8 invariants:
    /// - Rejects shared DAG aliases & cycles (`visited` set tracks EVERY heap object seen!)
    /// - Rejects `__proto__` own data keys
    /// - Preserves `Object.create(null)` prototype
    /// - Rejects stateful `RegExp` with `lastIndex != 0`
    /// - Preserves sparse array trailing holes (`[1, ,]` -> `[1,,]`)
    fn serialize_val(
        &self,
        val: &JsVal<'p, 'a>,
        visited: &mut FxHashSet<usize>,
        depth: usize,
        allow_extended: bool,
    ) -> EvalResult<String> {
        if depth > 16 {
            return Err(FuelAbort);
        }
        match val {
            JsVal::Undefined => Ok("(void 0)".to_string()),
            JsVal::Null => Ok("null".to_string()),
            JsVal::Bool(b) => Ok(if *b { "true" } else { "false" }.to_string()),
            JsVal::Num(n) => Ok(format_js_number_literal(*n)),
            JsVal::Str(s) => s.serialize_js(),
            JsVal::Closure { .. } => Err(FuelAbort),
            JsVal::Heap(hid) => {
                // D7-6: Reject shared DAG aliases & cycles so reference identity is never broken!
                if !visited.insert(*hid) {
                    return Err(FuelAbort);
                }
                match &self.heap[*hid] {
                    HeapObj::Arr { items, .. } => {
                        let mut out = String::from("[");
                        for (i, slot) in items.iter().enumerate() {
                            match slot {
                                Some(el) => {
                                    out.push_str(&self.serialize_val(
                                        el,
                                        visited,
                                        depth + 1,
                                        allow_extended,
                                    )?);
                                    if i + 1 < items.len() {
                                        out.push(',');
                                    }
                                }
                                None => {
                                    // D7-8: Trailing hole MUST emit comma to preserve `.length`!
                                    out.push(',');
                                }
                            }
                        }
                        out.push(']');
                        Ok(out)
                    }
                    HeapObj::Obj {
                        props, null_proto, ..
                    } => {
                        let mut inner = String::from("{");
                        for (i, (k, v)) in props.iter().enumerate() {
                            if k == "__proto__" {
                                return Err(FuelAbort);
                            }
                            if i > 0 {
                                inner.push(',');
                            }
                            let key_lit = serde_json::to_string(k).map_err(|_| FuelAbort)?;
                            let val_lit =
                                self.serialize_val(v, visited, depth + 1, allow_extended)?;
                            inner.push_str(&key_lit);
                            inner.push(':');
                            inner.push_str(&val_lit);
                        }
                        inner.push('}');
                        if *null_proto {
                            // D7-5: Preserve null prototype!
                            Ok(format!("Object.assign(Object.create(null),{inner})"))
                        } else {
                            Ok(format!("({inner})"))
                        }
                    }
                    HeapObj::Uint8Arr(bytes) if allow_extended => {
                        let nums: Vec<String> = bytes.iter().map(|b| b.to_string()).collect();
                        Ok(format!("new Uint8Array([{}])", nums.join(",")))
                    }
                    HeapObj::RegExp {
                        pattern,
                        flags,
                        last_index,
                    } if allow_extended => {
                        // D7-7: Reject stateful RegExp with non-zero lastIndex!
                        if *last_index != 0 {
                            return Err(FuelAbort);
                        }
                        let pat_lit = serde_json::to_string(pattern).map_err(|_| FuelAbort)?;
                        if flags.is_empty() {
                            Ok(format!("new RegExp({pat_lit})"))
                        } else {
                            let fl_lit = serde_json::to_string(flags).map_err(|_| FuelAbort)?;
                            Ok(format!("new RegExp({pat_lit},{fl_lit})"))
                        }
                    }
                    HeapObj::Set(items) if allow_extended => {
                        let mut parts = Vec::with_capacity(items.len());
                        for el in items {
                            parts.push(self.serialize_val(el, visited, depth + 1, allow_extended)?);
                        }
                        Ok(format!("new Set([{}])", parts.join(",")))
                    }
                    HeapObj::Map(entries) if allow_extended => {
                        let mut parts = Vec::with_capacity(entries.len());
                        for (k, v) in entries {
                            let ks = self.serialize_val(k, visited, depth + 1, allow_extended)?;
                            let vs = self.serialize_val(v, visited, depth + 1, allow_extended)?;
                            parts.push(format!("[{ks},{vs}]"));
                        }
                        Ok(format!("new Map([{}])", parts.join(",")))
                    }
                    _ => Err(FuelAbort),
                }
            }
        }
    }
}

/// ECMAScript `OrdinaryOwnPropertyKeys` ordering (Audit #3 B12):
/// Canonical uint32 array indices (`0..2^32 - 2`) ascending numerically FIRST,
/// followed by remaining string keys in insertion order.
fn ordinary_own_props<'p, 'a>(props: &[(String, JsVal<'p, 'a>)]) -> Vec<(String, JsVal<'p, 'a>)> {
    let mut indices: Vec<(u32, String, JsVal<'p, 'a>)> = Vec::new();
    let mut strings: Vec<(String, JsVal<'p, 'a>)> = Vec::new();
    for (k, v) in props {
        if let Some(idx) = parse_canonical_array_index(k) {
            indices.push((idx as u32, k.clone(), v.clone()));
            continue;
        }
        strings.push((k.clone(), v.clone()));
    }
    indices.sort_by_key(|(i, _, _)| *i);
    let mut out = Vec::with_capacity(props.len());
    for (_, k, v) in indices {
        out.push((k, v));
    }
    out.extend(strings);
    out
}

fn parse_canonical_array_index(key: &str) -> Option<usize> {
    if key == "0" {
        return Some(0);
    }
    let bytes = key.as_bytes();
    if bytes.is_empty()
        || !matches!(bytes[0], b'1'..=b'9')
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let idx = key.parse::<u32>().ok()?;
    (idx < u32::MAX).then_some(idx as usize)
}

fn is_non_canonical_numeric_key(key: &str) -> bool {
    matches!(key, "Infinity" | "-Infinity" | "NaN")
        || key
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-'))
}

fn is_ecma_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

fn trim_js_str(s: &JsStr, start: bool, end: bool) -> JsStr {
    match s {
        JsStr::Utf8(st) => {
            let sliced = match (start, end) {
                (true, true) => st.trim_matches(is_ecma_whitespace),
                (true, false) => st.trim_start_matches(is_ecma_whitespace),
                (false, true) => st.trim_end_matches(is_ecma_whitespace),
                (false, false) => st.as_str(),
            };
            JsStr::from_utf8(sliced.to_string())
        }
        JsStr::Utf16(units) => {
            let is_ws = |u: u16| char::from_u32(u32::from(u)).is_some_and(is_ecma_whitespace);
            let mut lo = 0;
            let mut hi = units.len();
            if start {
                while lo < hi && is_ws(units[lo]) {
                    lo += 1;
                }
            }
            if end {
                while hi > lo && is_ws(units[hi - 1]) {
                    hi -= 1;
                }
            }
            JsStr::from_utf16(&units[lo..hi])
        }
    }
}

fn is_valid_ecma_decimal_literal(t: &str) -> bool {
    let bytes = t.as_bytes();
    let mut i = 0;
    if bytes.get(i).is_some_and(|&b| b == b'+' || b == b'-') {
        i += 1;
    }
    let int_start = i;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let has_int_digits = i > int_start;
    let mut has_frac_digits = false;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        has_frac_digits = i > frac_start;
    }
    if !has_int_digits && !has_frac_digits {
        return false;
    }
    if bytes.get(i).is_some_and(|&b| b == b'e' || b == b'E') {
        i += 1;
        if bytes.get(i).is_some_and(|&b| b == b'+' || b == b'-') {
            i += 1;
        }
        let exp_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

fn parse_ecma_radix_int(digits: &str, radix_bits: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    let radix = 1u32 << radix_bits;
    for b in digits.bytes() {
        let valid = match radix {
            2 => matches!(b, b'0' | b'1'),
            8 => matches!(b, b'0'..=b'7'),
            16 => b.is_ascii_hexdigit(),
            _ => false,
        };
        if !valid {
            return f64::NAN;
        }
    }
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return 0.0;
    }
    if trimmed.len() * (radix_bits as usize) <= 128
        && let Ok(v) = u128::from_str_radix(trimmed, radix)
    {
        return v as f64;
    }
    if (trimmed.len() - 1) * (radix_bits as usize) >= 1024 {
        return f64::INFINITY;
    }
    parse_large_radix_pow2(trimmed, radix_bits)
}

fn parse_large_radix_pow2(trimmed: &str, radix_bits: u32) -> f64 {
    let mut total_bits: usize = 0;
    let mut top: u64 = 0;
    let mut top_bits: u32 = 0;
    let mut round_bit = false;
    let mut sticky = false;
    for b in trimmed.bytes() {
        let d = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'a'..=b'f' => u32::from(b - b'a' + 10),
            b'A'..=b'F' => u32::from(b - b'A' + 10),
            _ => return f64::NAN,
        };
        for shift in (0..radix_bits).rev() {
            let bit = (d >> shift) & 1;
            if total_bits == 0 && bit == 0 {
                continue;
            }
            total_bits += 1;
            if top_bits < 53 {
                top = (top << 1) | u64::from(bit);
                top_bits += 1;
            } else if top_bits == 53 {
                round_bit = bit != 0;
                top_bits += 1;
            } else if bit != 0 {
                sticky = true;
            }
        }
    }
    if total_bits > 1024 {
        return f64::INFINITY;
    }
    let mut mantissa = top;
    if round_bit && (sticky || (mantissa & 1) != 0) {
        mantissa += 1;
    }
    let exp = (total_bits as i32) - 53;
    (mantissa as f64) * 2.0_f64.powi(exp)
}

fn ecma_string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_ecma_whitespace);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if let Some(rest) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return parse_ecma_radix_int(rest, 4);
    }
    if let Some(rest) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return parse_ecma_radix_int(rest, 1);
    }
    if let Some(rest) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return parse_ecma_radix_int(rest, 3);
    }
    if !is_valid_ecma_decimal_literal(t) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn eval_string_search_method<'p, 'a>(
    s: &JsStr,
    method: &str,
    args: &[JsVal<'p, 'a>],
) -> EvalResult<JsVal<'p, 'a>> {
    let search_arg = args.first().unwrap_or(&JsVal::Undefined);
    let search_str = search_arg.to_js_str().ok_or(FuelAbort)?;
    let hay = s.utf16_units();
    let needle = search_str.utf16_units();
    let len = hay.len();
    let nlen = needle.len();
    match method {
        "startsWith" => {
            let start = clamp_u16_pos(js_to_integer_or_infinity(args.get(1))?, len);
            let matched = nlen + start <= len && hay[start..start + nlen] == needle[..];
            Ok(JsVal::Bool(matched))
        }
        "endsWith" => {
            let end = match args.get(1) {
                None | Some(JsVal::Undefined) => len,
                Some(_) => clamp_u16_pos(js_to_integer_or_infinity(args.get(1))?, len),
            };
            let matched = nlen <= end && hay[end - nlen..end] == needle[..];
            Ok(JsVal::Bool(matched))
        }
        "includes" => {
            let start = clamp_u16_pos(js_to_integer_or_infinity(args.get(1))?, len);
            let found = if nlen == 0 {
                true
            } else {
                hay[start..].windows(nlen).any(|w| w == needle.as_slice())
            };
            Ok(JsVal::Bool(found))
        }
        "indexOf" => {
            let start = clamp_u16_pos(js_to_integer_or_infinity(args.get(1))?, len);
            if nlen == 0 {
                return Ok(JsVal::Num(start as f64));
            }
            let pos = hay[start..]
                .windows(nlen)
                .position(|w| w == needle.as_slice())
                .map_or(-1.0, |offset| (start + offset) as f64);
            Ok(JsVal::Num(pos))
        }
        "lastIndexOf" => {
            let num_pos = match args.get(1) {
                None | Some(JsVal::Undefined) => f64::NAN,
                Some(v) => v.to_number().ok_or(FuelAbort)?,
            };
            let start = if num_pos.is_nan() {
                len
            } else {
                let int_pos = if num_pos.is_infinite() {
                    num_pos
                } else {
                    num_pos.trunc()
                };
                clamp_u16_pos(int_pos, len)
            };
            if nlen == 0 {
                return Ok(JsVal::Num(start as f64));
            }
            if nlen > len {
                return Ok(JsVal::Num(-1.0));
            }
            let max_k = start.min(len - nlen);
            let pos = (0..=max_k)
                .rev()
                .find(|&k| hay[k..k + nlen] == needle[..])
                .map_or(-1.0, |k| k as f64);
            Ok(JsVal::Num(pos))
        }
        _ => Err(FuelAbort),
    }
}

fn split_utf16(haystack: &[u16], sep: &[u16], limit: usize) -> EvalResult<Vec<JsStr>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    if sep.is_empty() {
        let count = limit.min(haystack.len());
        if count > MAX_COLLECTION_LEN {
            return Err(FuelAbort);
        }
        return Ok(haystack[..count]
            .iter()
            .map(|&u| JsStr::from_utf16(&[u]))
            .collect());
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i + sep.len() <= haystack.len() {
        if &haystack[i..i + sep.len()] == sep {
            if parts.len() >= MAX_COLLECTION_LEN {
                return Err(FuelAbort);
            }
            parts.push(JsStr::from_utf16(&haystack[start..i]));
            if parts.len() >= limit {
                return Ok(parts);
            }
            i += sep.len();
            start = i;
        } else {
            i += 1;
        }
    }
    if parts.len() >= MAX_COLLECTION_LEN {
        return Err(FuelAbort);
    }
    parts.push(JsStr::from_utf16(&haystack[start..]));
    Ok(parts)
}

fn is_object_proto_key(key: &str) -> bool {
    matches!(
        key,
        "__proto__"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__"
            | "constructor"
            | "toString"
            | "valueOf"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toLocaleString"
    )
}

fn same_value_zero(a: &JsVal<'_, '_>, b: &JsVal<'_, '_>) -> bool {
    match (a, b) {
        (JsVal::Num(x), JsVal::Num(y)) if x.is_nan() && y.is_nan() => true,
        _ => a.strict_eq(b),
    }
}

fn loose_eq(a: &JsVal<'_, '_>, b: &JsVal<'_, '_>) -> EvalResult<bool> {
    match (a, b) {
        (JsVal::Undefined, JsVal::Undefined)
        | (JsVal::Null, JsVal::Null)
        | (JsVal::Null, JsVal::Undefined)
        | (JsVal::Undefined, JsVal::Null) => Ok(true),
        (JsVal::Num(x), JsVal::Num(y)) => Ok(x == y),
        (JsVal::Str(x), JsVal::Str(y)) => Ok(x == y),
        (JsVal::Bool(x), JsVal::Bool(y)) => Ok(x == y),
        (JsVal::Null | JsVal::Undefined, _) | (_, JsVal::Null | JsVal::Undefined) => Ok(false),
        (JsVal::Heap(_) | JsVal::Closure { .. }, _)
        | (_, JsVal::Heap(_) | JsVal::Closure { .. }) => Err(FuelAbort),
        (JsVal::Bool(_), _) => {
            let x = a.to_number().ok_or(FuelAbort)?;
            loose_eq(&JsVal::Num(x), b)
        }
        (_, JsVal::Bool(_)) => {
            let y = b.to_number().ok_or(FuelAbort)?;
            loose_eq(a, &JsVal::Num(y))
        }
        (JsVal::Num(x), JsVal::Str(_)) => Ok(*x == b.to_number().ok_or(FuelAbort)?),
        (JsVal::Str(_), JsVal::Num(y)) => Ok(a.to_number().ok_or(FuelAbort)? == *y),
    }
}

fn js_to_uint32(n: f64) -> u32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    let r = n.trunc() % 4_294_967_296.0;
    let non_neg = if r < 0.0 { r + 4_294_967_296.0 } else { r };
    non_neg as u32
}

fn js_to_int32(n: f64) -> i32 {
    js_to_uint32(n) as i32
}

fn js_to_uint8(n: f64) -> u8 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    let r = n.trunc() % 256.0;
    let non_neg = if r < 0.0 { r + 256.0 } else { r };
    non_neg as u8
}

/// Audit #17 Round 3 (`fuel_eval`): host `f64::powf` for fractional exponents (e.g.
/// `1.7976931348623157e308 ** 0.5`) can differ by 1 ULP from target V8/JSC libm `pow()`.
/// Only fold exact IEEE-754 special cases and exact small non-negative integer powers whose
/// result is a safe integer (or exact `exp == 1.0` / `exp == 2.0`); abort otherwise!
fn js_pow(base: f64, exp: f64) -> EvalResult<f64> {
    if exp.is_nan() {
        return Ok(f64::NAN);
    }
    if exp == 0.0 {
        return Ok(1.0);
    }
    if base.is_nan() {
        return Ok(f64::NAN);
    }
    if base.abs() == 1.0 && exp.is_infinite() {
        return Ok(f64::NAN);
    }
    if exp == 1.0 {
        return Ok(base);
    }
    if exp == 2.0 {
        return Ok(base * base);
    }
    if base.is_finite()
        && base.fract() == 0.0
        && exp.is_finite()
        && exp.fract() == 0.0
        && (0.0..=53.0).contains(&exp)
    {
        let mut acc = 1.0_f64;
        let mut b = base;
        let mut e = exp as u32;
        while e > 0 {
            if e & 1 == 1 {
                acc *= b;
                if !acc.is_finite() || acc.abs() > 9_007_199_254_740_991.0 {
                    return Err(FuelAbort);
                }
            }
            e >>= 1;
            if e > 0 {
                b *= b;
                if !b.is_finite() || b.abs() > 9_007_199_254_740_991.0 {
                    return Err(FuelAbort);
                }
            }
        }
        return Ok(acc);
    }
    Err(FuelAbort)
}

fn js_to_integer_or_infinity(arg: Option<&JsVal<'_, '_>>) -> EvalResult<f64> {
    let Some(v) = arg else {
        return Ok(0.0);
    };
    if matches!(v, JsVal::Undefined) {
        return Ok(0.0);
    }
    let n = v.to_number().ok_or(FuelAbort)?;
    if n.is_nan() || n == 0.0 {
        return Ok(0.0);
    }
    if n.is_infinite() {
        return Ok(n);
    }
    let t = n.trunc();
    Ok(if t == 0.0 { 0.0 } else { t })
}

fn clamp_u16_pos(pos: f64, len: usize) -> usize {
    if pos <= 0.0 {
        0
    } else if pos >= len as f64 {
        len
    } else {
        pos as usize
    }
}

fn array_forward_from_index(n: f64, len: usize) -> Option<usize> {
    if n == f64::INFINITY {
        return None;
    }
    if n == f64::NEG_INFINITY {
        return Some(0);
    }
    let len_f = len as f64;
    if n >= 0.0 {
        (n < len_f).then_some(n as usize)
    } else {
        Some((len_f + n).max(0.0) as usize)
    }
}

fn array_backward_from_index(n: f64, len: usize) -> Option<usize> {
    if len == 0 || n == f64::NEG_INFINITY {
        return None;
    }
    let len_f = len as f64;
    if n >= 0.0 {
        Some(n.min((len - 1) as f64) as usize)
    } else {
        let k = len_f + n;
        (k >= 0.0).then_some(k as usize)
    }
}

fn js_slice_index(arg: Option<&JsVal<'_, '_>>, len: usize, default: usize) -> EvalResult<usize> {
    let Some(v) = arg else {
        return Ok(default);
    };
    if matches!(v, JsVal::Undefined) {
        return Ok(default);
    }
    let n = js_to_integer_or_infinity(Some(v))?;
    let len_f = len as f64;
    if n < 0.0 {
        if n == f64::NEG_INFINITY || n <= -len_f {
            Ok(0)
        } else {
            Ok((len_f + n) as usize)
        }
    } else if n >= len_f {
        Ok(len)
    } else {
        Ok(n as usize)
    }
}

fn eval_math_method<'p, 'a>(method: &str, args: &[JsVal<'p, 'a>]) -> EvalResult<JsVal<'p, 'a>> {
    let mut nums = Vec::with_capacity(args.len());
    for a in args {
        nums.push(a.to_number().ok_or(FuelAbort)?);
    }
    let res = match method {
        "abs" => nums.first().copied().unwrap_or(f64::NAN).abs(),
        "ceil" => nums.first().copied().unwrap_or(f64::NAN).ceil(),
        "floor" => nums.first().copied().unwrap_or(f64::NAN).floor(),
        "round" => {
            let x = nums.first().copied().unwrap_or(f64::NAN);
            // Audit #17 P0.8 (`rnd`, `rnd2`): exact ECMA-262 §21.3.2.28 Math.round(x):
            // preserves `-0.0` for `[-0.5, -0.0]` and avoids `(x + 0.5)` rounding error at
            // `0.5 - ULP/2` (`0.49999999999999994`) and `|x| >= 2^52`!
            if x.is_nan() || x.is_infinite() || x == 0.0 {
                x
            } else if (-0.5..0.0).contains(&x) {
                -0.0
            } else if x > 0.0 && x < 0.5 {
                0.0
            } else if x.abs() >= 4_503_599_627_370_496.0 {
                x
            } else if x < 0.0 {
                let c = x.ceil();
                if c - x <= 0.5 { c } else { c - 1.0 }
            } else {
                let f = x.floor();
                if x - f >= 0.5 { f + 1.0 } else { f }
            }
        }
        "trunc" => nums.first().copied().unwrap_or(f64::NAN).trunc(),
        "sign" => {
            let x = nums.first().copied().unwrap_or(f64::NAN);
            if x.is_nan() || x == 0.0 {
                x
            } else if x > 0.0 {
                1.0
            } else {
                -1.0
            }
        }
        "sqrt" => nums.first().copied().unwrap_or(f64::NAN).sqrt(),
        "cbrt" => nums.first().copied().unwrap_or(f64::NAN).cbrt(),
        "pow" => {
            let a = nums.first().copied().unwrap_or(f64::NAN);
            let b = nums.get(1).copied().unwrap_or(f64::NAN);
            js_pow(a, b)?
        }
        "max" => {
            if nums.is_empty() {
                f64::NEG_INFINITY
            } else if nums.iter().any(|x| x.is_nan()) {
                f64::NAN
            } else {
                nums.into_iter().fold(f64::NEG_INFINITY, f64::max)
            }
        }
        "min" => {
            if nums.is_empty() {
                f64::INFINITY
            } else if nums.iter().any(|x| x.is_nan()) {
                f64::NAN
            } else {
                nums.into_iter().fold(f64::INFINITY, f64::min)
            }
        }
        "imul" => {
            let a = js_to_int32(nums.first().copied().unwrap_or(0.0));
            let b = js_to_int32(nums.get(1).copied().unwrap_or(0.0));
            f64::from(a.wrapping_mul(b))
        }
        "clz32" => {
            let a = js_to_uint32(nums.first().copied().unwrap_or(0.0));
            f64::from(a.leading_zeros())
        }
        "fround" => f64::from(nums.first().copied().unwrap_or(f64::NAN) as f32),
        _ => return Err(FuelAbort),
    };
    Ok(JsVal::Num(res))
}

// --- AST Visitor finding fuel-evaluable calls & comptime(() => ...) sites ---

struct FuelPassVisitor<'p, 'a> {
    source: &'p str,
    fn_table: &'p PureFnTable<'p, 'a>,
    const_env: &'p FxHashMap<String, ConstValue>,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    compiled_sites: usize,
    comptime_sites: usize,
    comptime_failed: bool,
}

impl<'p, 'a> FuelPassVisitor<'p, 'a> {
    fn try_eval_comptime<'e>(&mut self, call: &'e CallExpression<'a>) -> bool
    where
        'p: 'e,
    {
        let Expression::Identifier(callee) = unwrap_parens(&call.callee) else {
            return false;
        };
        let cname = callee.name.as_str();
        if !self.fn_table.comptime_names.contains(cname) || self.scope.is_shadowed(cname) {
            return false;
        }
        if call.arguments.len() != 1 {
            self.comptime_failed = true;
            return true;
        }
        let Some(thunk_expr) = call.arguments[0].as_expression() else {
            self.comptime_failed = true;
            return true;
        };
        let thunk_node: PureFnNode<'e, 'a> = match unwrap_parens(thunk_expr) {
            Expression::ArrowFunctionExpression(a)
                if a.params.items.is_empty()
                    && a.params.rest.is_none()
                    && is_safe_pure_fn(PureFnNode::Arrow(a), true) =>
            {
                PureFnNode::Arrow(a)
            }
            Expression::FunctionExpression(f)
                if f.params.items.is_empty()
                    && f.params.rest.is_none()
                    && is_safe_pure_fn(PureFnNode::Func(f), true) =>
            {
                PureFnNode::Func(f)
            }
            Expression::Identifier(id) => {
                if let Some(&node) = self.fn_table.fns.get(id.name.as_str()) {
                    node
                } else {
                    self.comptime_failed = true;
                    return true;
                }
            }
            _ => {
                self.comptime_failed = true;
                return true;
            }
        };

        let mut ev = FuelEvaluator::<'e, 'a, '_>::new(
            self.fn_table,
            self.const_env,
            &self.scope,
            MAX_COMPTIME_FUEL_STEPS,
            true,
        );
        let Ok(val) = ev.call_closure(thunk_node, 0, Vec::new()) else {
            self.comptime_failed = true;
            return true;
        };
        let mut visited = FxHashSet::default();
        let Ok(lit) = ev.serialize_val(&val, &mut visited, 0, true) else {
            self.comptime_failed = true;
            return true;
        };
        if lit.len() > MAX_COMPTIME_OUTPUT_CHARS {
            self.comptime_failed = true;
            return true;
        }
        self.edits.push(TextEdit::new(
            call.span.start as usize,
            call.span.end as usize,
            lit,
        ));
        self.compiled_sites += 1;
        self.comptime_sites += 1;
        true
    }

    fn try_eval_pure_expr<'e>(
        &mut self,
        expr: &'e Expression<'a>,
        span_start: usize,
        span_end: usize,
    ) -> bool
    where
        'p: 'e,
    {
        // Fast O(args) rejection for direct calls with an obviously dynamic top-level argument
        // (e.g. `foo(req, ctx)` where `req` is a runtime param not in const_env/fn_table/globals).
        if let Expression::CallExpression(call) = unwrap_parens(expr)
            && matches!(unwrap_parens(&call.callee), Expression::Identifier(_))
        {
            for arg in &call.arguments {
                if let Some(Expression::Identifier(id)) = arg.as_expression().map(unwrap_parens) {
                    let name = id.name.as_str();
                    if self.scope.is_shadowed(name)
                        || (!self.const_env.contains_key(name)
                            && !self.fn_table.fns.contains_key(name)
                            && !matches!(name, "undefined" | "NaN" | "Infinity"))
                    {
                        return false;
                    }
                }
            }
        }
        let mut ev = FuelEvaluator::<'e, 'a, '_>::new(
            self.fn_table,
            self.const_env,
            &self.scope,
            MAX_FUEL_STEPS,
            false,
        );
        let Ok(val) = ev.eval_expr(expr, 0, &mut None) else {
            return false;
        };
        let mut visited = FxHashSet::default();
        let Ok(lit) = ev.serialize_val(&val, &mut visited, 0, false) else {
            return false;
        };
        if lit.len() > MAX_FUEL_OUTPUT_CHARS {
            return false;
        }
        let _ = self.source;
        self.edits.push(TextEdit::new(span_start, span_end, lit));
        self.compiled_sites += 1;
        true
    }

    fn extract_root_pure_fn_callee<'e>(&self, expr: &'e Expression<'a>) -> Option<&'e str> {
        let u = unwrap_parens(expr);
        match u {
            Expression::CallExpression(call) => match unwrap_parens(&call.callee) {
                Expression::Identifier(id) => {
                    let name = id.name.as_str();
                    if self.fn_table.fns.contains_key(name) && !self.scope.is_shadowed(name) {
                        Some(name)
                    } else {
                        None
                    }
                }
                Expression::StaticMemberExpression(me) if me.property.name.as_str() == "toArray" => {
                    // e.g. quicksort([9,3,7,1]).take(3).toArray()
                    let mut cur = unwrap_parens(&me.object);
                    while let Expression::CallExpression(inner_call) = cur {
                        if let Expression::StaticMemberExpression(inner_me) =
                            unwrap_parens(&inner_call.callee)
                        {
                            cur = unwrap_parens(&inner_me.object);
                        } else if let Expression::Identifier(id) = unwrap_parens(&inner_call.callee)
                        {
                            let name = id.name.as_str();
                            return (self.fn_table.fns.contains_key(name)
                                && !self.scope.is_shadowed(name))
                            .then_some(name);
                        } else {
                            return None;
                        }
                    }
                    None
                }
                _ => None,
            },
            Expression::ArrayExpression(arr) if arr.elements.len() == 1 => {
                if let ArrayExpressionElement::SpreadElement(sp) = &arr.elements[0]
                    && let Expression::CallExpression(call) = unwrap_parens(&sp.argument)
                        && let Expression::Identifier(id) = unwrap_parens(&call.callee) {
                            let name = id.name.as_str();
                            if self.fn_table.fns.contains_key(name) && !self.scope.is_shadowed(name)
                            {
                                return Some(name);
                            }
                        }
                None
            }
            _ => None,
        }
    }
}

impl<'p, 'a> Visit<'a> for FuelPassVisitor<'p, 'a> {
    fn visit_expression(&mut self, expr: &Expression<'a>) {
        // 1. Explicit comptime(() => ...)
        if let Expression::CallExpression(call) = unwrap_parens(expr)
            && self.try_eval_comptime(call) {
                return;
            }
        // 2. Fuel-bounded pure function / generator call or `[...gen(...)]` / `gen(...).take(n).toArray()`
        if self.extract_root_pure_fn_callee(expr).is_some() {
            let sp = expr.span();
            if self.try_eval_pure_expr(expr, sp.start as usize, sp.end as usize) {
                return;
            }
        }
        walk::walk_expression(self, expr);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        let fn_table = self.fn_table;
        let const_env = self.const_env;
        let pred = |n: &str| {
            fn_table.fns.contains_key(n)
                || fn_table.comptime_names.contains(n)
                || const_env.contains_key(n)
                || matches!(
                    n,
                    "undefined" | "NaN" | "Infinity" | "Math" | "Object" | "Array" | "Number" | "String" | "Boolean" | "JSON" | "Uint8Array" | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array" | "Float32Array" | "Float64Array" | "TextEncoder" | "TextDecoder" | "Set" | "Map"
                )
        };
        if let Some(id) = &func.id {
            self.scope.push_if(id.name.as_str(), pred);
        }
        for p in &func.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        let fn_table = self.fn_table;
        let const_env = self.const_env;
        let pred = |n: &str| {
            fn_table.fns.contains_key(n)
                || fn_table.comptime_names.contains(n)
                || const_env.contains_key(n)
                || matches!(
                    n,
                    "undefined" | "NaN" | "Infinity" | "Math" | "Object" | "Array" | "Number" | "String" | "Boolean" | "JSON" | "Uint8Array" | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array" | "Float32Array" | "Float64Array" | "TextEncoder" | "TextDecoder" | "Set" | "Map"
                )
        };
        for p in &arrow.params.items {
            push_binding_names_filtered(&p.pattern, &mut self.scope, &pred);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names_filtered(&r.rest.argument, &mut self.scope, &pred);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let mark = self.scope.mark();
        let fn_table = self.fn_table;
        let const_env = self.const_env;
        let pred = |n: &str| {
            fn_table.fns.contains_key(n)
                || fn_table.comptime_names.contains(n)
                || const_env.contains_key(n)
                || matches!(
                    n,
                    "undefined" | "NaN" | "Infinity" | "Math" | "Object" | "Array" | "Number" | "String" | "Boolean" | "JSON" | "Uint8Array" | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array" | "Float32Array" | "Float64Array" | "TextEncoder" | "TextDecoder" | "Set" | "Map"
                )
        };
        push_stmt_decls_filtered(&body.statements, &mut self.scope, &pred);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let fn_table = self.fn_table;
        let const_env = self.const_env;
        let pred = |n: &str| {
            fn_table.fns.contains_key(n)
                || fn_table.comptime_names.contains(n)
                || const_env.contains_key(n)
                || matches!(
                    n,
                    "undefined" | "NaN" | "Infinity" | "Math" | "Object" | "Array" | "Number" | "String" | "Boolean" | "JSON" | "Uint8Array" | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array" | "Float32Array" | "Float64Array" | "TextEncoder" | "TextDecoder" | "Set" | "Map"
                )
        };
        push_stmt_decls_filtered(&block.body, &mut self.scope, &pred);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let fn_table = self.fn_table;
        let const_env = self.const_env;
        let pred = |n: &str| {
            fn_table.fns.contains_key(n)
                || fn_table.comptime_names.contains(n)
                || const_env.contains_key(n)
                || matches!(
                    n,
                    "undefined" | "NaN" | "Infinity" | "Math" | "Object" | "Array" | "Number" | "String" | "Boolean" | "JSON" | "Uint8Array" | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array" | "Float32Array" | "Float64Array" | "TextEncoder" | "TextDecoder" | "Set" | "Map"
                )
        };
        if let Some(param) = &clause.param {
            push_binding_names_filtered(&param.pattern, &mut self.scope, &pred);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        let fn_table = self.fn_table;
        let const_env = self.const_env;
        let pred = |n: &str| {
            fn_table.fns.contains_key(n)
                || fn_table.comptime_names.contains(n)
                || const_env.contains_key(n)
                || matches!(
                    n,
                    "undefined" | "NaN" | "Infinity" | "Math" | "Object" | "Array" | "Number" | "String" | "Boolean" | "JSON" | "Uint8Array" | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array" | "Float32Array" | "Float64Array" | "TextEncoder" | "TextDecoder" | "Set" | "Map"
                )
        };
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        let fn_table = self.fn_table;
        let const_env = self.const_env;
        let pred = |n: &str| {
            fn_table.fns.contains_key(n)
                || fn_table.comptime_names.contains(n)
                || const_env.contains_key(n)
                || matches!(
                    n,
                    "undefined" | "NaN" | "Infinity" | "Math" | "Object" | "Array" | "Number" | "String" | "Boolean" | "JSON" | "Uint8Array" | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array" | "Float32Array" | "Float64Array" | "TextEncoder" | "TextDecoder" | "Set" | "Map"
                )
        };
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        let fn_table = self.fn_table;
        let const_env = self.const_env;
        let pred = |n: &str| {
            fn_table.fns.contains_key(n)
                || fn_table.comptime_names.contains(n)
                || const_env.contains_key(n)
                || matches!(
                    n,
                    "undefined" | "NaN" | "Infinity" | "Math" | "Object" | "Array" | "Number" | "String" | "Boolean" | "JSON" | "Uint8Array" | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array" | "Float32Array" | "Float64Array" | "TextEncoder" | "TextDecoder" | "Set" | "Map"
                )
        };
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, &mut self.scope, &pred);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }
}
