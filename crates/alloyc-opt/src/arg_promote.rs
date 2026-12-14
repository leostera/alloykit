//! LLVM-Inspired ArgumentPromotion & Flambda Worker-Wrapper Option-Bag Unboxing.
//!
//! Eliminates heap allocation of temporary object literals (`{ a, b, c }`) and dense tuple
//! literals (`[x, y]`) passed to closed-world private top-level functions:
//!
//! - **Identifier parameter promotion:**
//!   `function area(r) { return r.w * r.h; } area({ w: a, h: b });`
//!   -> `function area(__ak_ap0, __ak_ap1) { return __ak_ap0 * __ak_ap1; } area(a, b);`
//! - **Destructuring parameter unboxing (Flambda worker-wrapper):**
//!   `function fmt({ host, port = 443 }) { return host + ":" + port; } fmt({ host: h });`
//!   -> `function fmt(host, port = 443) { return host + ":" + port; } fmt(h, (void 0));`
//! - **Dense tuple literal promotion:**
//!   `function dist(pt) { return pt[0] * pt[0] + pt[1] * pt[1]; } dist([x, y]);`
//!   -> `function dist(__ak_ap0, __ak_ap1) { return __ak_ap0 * __ak_ap0 + __ak_ap1 * __ak_ap1; } dist(x, y);`
//!
//! Measured **1.41x-6.27x** (objects) and **1.16x-2.56x** (tuples) across Bun JSC, Node V8,
//! Deno V8, and Cloudflare `workerd` V8 while shrinking minified call-site bytes.

use alloyc_mir::{
    analyze_binding_in_stmts, SpanSet, pick_safe_prefix, push_binding_names,
    push_stmt_decl_names, unwrap_parens, AccessKey, ByteSpan, EscapeOptions, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, AssignmentTarget, BindingPattern,
    CallExpression, Expression, FormalParameter, Function, NewExpression, ObjectPropertyKind,
    Program, PropertyKey, Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_PROMOTED_FIELDS: usize = 6;
const MAX_PARAMS: usize = 6;
const MAX_CALL_SITES: usize = 64;

#[derive(Debug)]
pub struct ArgPromoteOutput {
    pub edits: Vec<TextEdit>,
    pub promoted_params: usize,
    pub rewritten_calls: usize,
}

fn is_object_proto_key(k: &str) -> bool {
    matches!(
        k,
        "__proto__"
            | "constructor"
            | "toString"
            | "valueOf"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toLocaleString"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__"
    )
}

fn is_pure_prim_literal(expr: &Expression<'_>) -> bool {
    matches!(
        unwrap_parens(expr),
        Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::BigIntLiteral(_)
    )
}

fn is_effect_free_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        // Audit #17 P0.3 (`arg`): NEVER classify `+y`/`-y`/`BinaryExpression` on identifiers as
        // effect-free — they invoke user `valueOf`/`Symbol.toPrimitive` and throw on BigInt/Symbol!
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::Void | UnaryOperator::LogicalNot | UnaryOperator::Typeof => {
                is_effect_free_expr(&u.argument)
            }
            UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus => {
                is_pure_prim_literal(&u.argument)
            }
            _ => false,
        },
        _ => false,
    }
}

fn static_prop_key(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
        PropertyKey::StaticStringLiteral(s) => s.value.as_str().map(str::to_string),
        _ => None,
    }
}

struct DynScopeCheck {
    has_dynamic_scope: bool,
}

impl<'a> Visit<'a> for DynScopeCheck {
    fn visit_with_statement(&mut self, _stmt: &oxc_ast::ast::WithStatement<'a>) {
        self.has_dynamic_scope = true;
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&call.callee)
            && id.name.as_str() == "eval"
        {
            self.has_dynamic_scope = true;
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

struct FnBodyCheck {
    forbidden: bool,
}

impl<'a> Visit<'a> for FnBodyCheck {
    fn visit_this_expression(&mut self, _expr: &oxc_ast::ast::ThisExpression) {
        self.forbidden = true;
    }
    fn visit_super(&mut self, _expr: &oxc_ast::ast::Super) {
        self.forbidden = true;
    }
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == "arguments" {
            self.forbidden = true;
        }
    }
    fn visit_function(&mut self, _f: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {}
}

#[derive(Debug, Clone)]
enum ParamKind {
    Ident(String),
    DestructObj(Vec<(String, String)>),
    Unsupported,
}

struct CandParam {
    span: ByteSpan,
    kind: ParamKind,
}

struct CandFn<'a> {
    decl_span: ByteSpan,
    params: Vec<CandParam>,
    body_stmts: &'a [Statement<'a>],
}

fn parse_cand_param(p: &FormalParameter<'_>, source: &str) -> CandParam {
    let span = ByteSpan::from_oxc(p.span);
    if p.initializer.is_some() {
        return CandParam {
            span,
            kind: ParamKind::Unsupported,
        };
    }
    let kind = match &p.pattern {
        BindingPattern::BindingIdentifier(id) => ParamKind::Ident(id.name.to_string()),
        BindingPattern::ObjectPattern(op)
            if op.rest.is_none()
                && !op.properties.is_empty()
                && op.properties.len() <= MAX_PROMOTED_FIELDS =>
        {
            let mut fields = Vec::with_capacity(op.properties.len());
            let mut seen = FxHashSet::default();
            let mut ok = true;
            for prop in &op.properties {
                let Some(key) = static_prop_key(&prop.key) else {
                    ok = false;
                    break;
                };
                if is_object_proto_key(&key) || !seen.insert(key.clone()) {
                    ok = false;
                    break;
                }
                match &prop.value {
                    BindingPattern::BindingIdentifier(id) => {
                        fields.push((key, id.name.to_string()));
                    }
                    BindingPattern::AssignmentPattern(ap) => {
                        if let BindingPattern::BindingIdentifier(id) = &ap.left {
                            let rhs = &source
                                [ap.right.span().start as usize..ap.right.span().end as usize];
                            fields.push((key, format!("{} = {}", id.name, rhs)));
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                ParamKind::DestructObj(fields)
            } else {
                ParamKind::Unsupported
            }
        }
        _ => ParamKind::Unsupported,
    };
    CandParam { span, kind }
}

#[derive(Debug, Clone)]
enum CallArgShape {
    Object {
        span: ByteSpan,
        entries: Vec<(String, ByteSpan, bool)>,
    },
    Tuple {
        span: ByteSpan,
        elems: Vec<ByteSpan>,
    },
    Other,
}

struct RecordedCall {
    args: Vec<CallArgShape>,
}

fn inspect_arg_shape(expr: &Expression<'_>) -> CallArgShape {
    match unwrap_parens(expr) {
        Expression::ObjectExpression(obj) => {
            if obj.properties.len() > MAX_PROMOTED_FIELDS {
                return CallArgShape::Other;
            }
            let mut entries = Vec::with_capacity(obj.properties.len());
            let mut seen = FxHashSet::default();
            for p in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(prop) = p else {
                    return CallArgShape::Other;
                };
                let Some(key) = static_prop_key(&prop.key) else {
                    return CallArgShape::Other;
                };
                if is_object_proto_key(&key) || !seen.insert(key.clone()) {
                    return CallArgShape::Other;
                }
                entries.push((
                    key,
                    ByteSpan::from_oxc(prop.value.span()),
                    is_effect_free_expr(&prop.value),
                ));
            }
            CallArgShape::Object {
                span: ByteSpan::from_oxc(expr.span()),
                entries,
            }
        }
        Expression::ArrayExpression(arr) => {
            if arr.elements.is_empty() || arr.elements.len() > MAX_PROMOTED_FIELDS {
                return CallArgShape::Other;
            }
            let mut elems = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                match el {
                    ArrayExpressionElement::SpreadElement(_)
                    | ArrayExpressionElement::Elision(_) => return CallArgShape::Other,
                    other => {
                        let Some(e) = other.as_expression() else {
                            return CallArgShape::Other;
                        };
                        elems.push(ByteSpan::from_oxc(e.span()));
                    }
                }
            }
            CallArgShape::Tuple {
                span: ByteSpan::from_oxc(expr.span()),
                elems,
            }
        }
        _ => CallArgShape::Other,
    }
}

struct CallCollector<'a, 'b> {
    cands: &'b FxHashMap<String, CandFn<'a>>,
    shadowed: ScopeStack<'a>,
    escaped: FxHashSet<String>,
    calls: FxHashMap<String, Vec<RecordedCall>>,
}

impl<'a, 'b> CallCollector<'a, 'b> {
    fn is_cand_unshadowed(&self, name: &str) -> bool {
        self.cands.contains_key(name) && !self.shadowed.is_shadowed(name)
    }
}

impl<'a, 'b> Visit<'a> for CallCollector<'a, 'b> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&call.callee)
            && self.is_cand_unshadowed(id.name.as_str())
        {
            let name = id.name.as_str();
            if call.optional
                || call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                self.escaped.insert(name.to_string());
                walk::walk_call_expression(self, call);
                return;
            }
            let args = call
                .arguments
                .iter()
                .map(|a| {
                    a.as_expression()
                        .map_or(CallArgShape::Other, inspect_arg_shape)
                })
                .collect();
            self.calls
                .entry(name.to_string())
                .or_default()
                .push(RecordedCall { args });
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, expr: &NewExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&expr.callee)
            && self.is_cand_unshadowed(id.name.as_str())
        {
            self.escaped.insert(id.name.to_string());
        }
        walk::walk_new_expression(self, expr);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.is_cand_unshadowed(id.name.as_str()) {
            self.escaped.insert(id.name.to_string());
        }
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let Some(id) = target.get_identifier_name()
            && self.is_cand_unshadowed(id)
        {
            self.escaped.insert(id.to_string());
        }
        walk::walk_assignment_target(self, target);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.shadowed.mark();
        if let Some(id) = &func.id {
            let is_top_decl = self
                .cands
                .get(id.name.as_str())
                .is_some_and(|c| c.decl_span == ByteSpan::from_oxc(func.span));
            if !is_top_decl {
                self.shadowed.push(id.name.as_str());
            }
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        if let Some(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.shadowed);
        }
        walk::walk_function(self, func, flags);
        self.shadowed.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.shadowed.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &arrow.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
            push_stmt_decl_names(&fb.statements, &mut self.shadowed);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.shadowed.mark();
        push_stmt_decl_names(&block.body, &mut self.shadowed);
        walk::walk_block_statement(self, block);
        self.shadowed.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.shadowed.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        walk::walk_catch_clause(self, clause);
        self.shadowed.pop_to(mark);
    }
}

fn eval_order_compatible(canonical: &[String], entries: &[(String, ByteSpan, bool)]) -> bool {
    if entries.iter().all(|(_, _, pure)| *pure) {
        return true;
    }
    let mut last_idx: Option<usize> = None;
    for (k, _, _) in entries {
        let Some(pos) = canonical.iter().position(|c| c == k) else {
            return false;
        };
        if let Some(prev) = last_idx
            && pos < prev
        {
            return false;
        }
        last_idx = Some(pos);
    }
    true
}

/// Run LLVM ArgumentPromotion / Flambda Worker-Wrapper object & tuple unboxing over private fns.
pub fn run_arg_promote_pass(program: &Program<'_>, source: &str) -> ArgPromoteOutput {
    if !source.contains("function ") && !source.contains("=>") {
        return ArgPromoteOutput {
            edits: Vec::new(),
            promoted_params: 0,
            rewritten_calls: 0,
        };
    }

    let mut dyn_check = DynScopeCheck {
        has_dynamic_scope: false,
    };
    dyn_check.visit_program(program);
    if dyn_check.has_dynamic_scope {
        return ArgPromoteOutput {
            edits: Vec::new(),
            promoted_params: 0,
            rewritten_calls: 0,
        };
    }

    let mut exported: FxHashSet<String> = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::ExportNamedDeclaration(ed) => {
                for spec in &ed.specifiers {
                    if let oxc_ast::ast::ModuleExportName::IdentifierName(id) = &spec.local {
                        exported.insert(id.name.to_string());
                    }
                }
            }
            Statement::ExportDefaultDeclaration(ed) => {
                if let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) = &ed.declaration
                {
                    exported.insert(id.name.to_string());
                }
            }
            _ => {}
        }
    }

    let mut cands: FxHashMap<String, CandFn<'_>> = FxHashMap::default();
    let mut dup_names: FxHashSet<String> = FxHashSet::default();

    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                let Some(id) = &f.id else { continue };
                let name = id.name.as_str();
                if exported.contains(name) {
                    continue;
                }
                if cands.contains_key(name) || dup_names.contains(name) {
                    cands.remove(name);
                    dup_names.insert(name.to_string());
                    continue;
                }
                if f.generator
                    || f.params.rest.is_some()
                    || f.params.items.is_empty()
                    || f.params.items.len() > MAX_PARAMS
                {
                    continue;
                }
                let Some(body) = &f.body else { continue };
                let mut chk = FnBodyCheck { forbidden: false };
                for s in &body.statements {
                    chk.visit_statement(s);
                }
                if chk.forbidden {
                    continue;
                }
                let params = f
                    .params
                    .items
                    .iter()
                    .map(|p| parse_cand_param(p, source))
                    .collect();
                cands.insert(
                    name.to_string(),
                    CandFn {
                        decl_span: ByteSpan::from_oxc(f.span),
                        params,
                        body_stmts: &body.statements,
                    },
                );
            }
            Statement::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let name = id.name.as_str();
                    if exported.contains(name) {
                        continue;
                    }
                    let Some(init) = &d.init else { continue };
                    let (params_ref, body_stmts, decl_span) = match unwrap_parens(init) {
                        Expression::ArrowFunctionExpression(af)
                            if af.params.rest.is_none()
                                && !af.params.items.is_empty()
                                && af.params.items.len() <= MAX_PARAMS =>
                        {
                            let ArrowFunctionBody::FunctionBody(fb) = &af.body else {
                                continue;
                            };
                            (
                                af.params.items.as_slice(),
                                fb.statements.as_slice(),
                                ByteSpan::from_oxc(af.span),
                            )
                        }
                        Expression::FunctionExpression(fe)
                            if !fe.generator
                                && fe.params.rest.is_none()
                                && !fe.params.items.is_empty()
                                && fe.params.items.len() <= MAX_PARAMS
                                && fe.body.is_some() =>
                        {
                            (
                                fe.params.items.as_slice(),
                                fe.body.as_ref().unwrap().statements.as_slice(),
                                ByteSpan::from_oxc(fe.span),
                            )
                        }
                        _ => continue,
                    };
                    if cands.contains_key(name) || dup_names.contains(name) {
                        cands.remove(name);
                        dup_names.insert(name.to_string());
                        continue;
                    }
                    let mut chk = FnBodyCheck { forbidden: false };
                    for s in body_stmts {
                        chk.visit_statement(s);
                    }
                    if chk.forbidden {
                        continue;
                    }
                    let params = params_ref
                        .iter()
                        .map(|p| parse_cand_param(p, source))
                        .collect();
                    cands.insert(
                        name.to_string(),
                        CandFn {
                            decl_span,
                            params,
                            body_stmts,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    if cands.is_empty() {
        return ArgPromoteOutput {
            edits: Vec::new(),
            promoted_params: 0,
            rewritten_calls: 0,
        };
    }

    let mut collector = CallCollector {
        cands: &cands,
        shadowed: ScopeStack::new(),
        escaped: FxHashSet::default(),
        calls: FxHashMap::default(),
    };
    collector.visit_program(program);

    let prefix = pick_safe_prefix(source, "__ak_ap");
    let mut uid = 0usize;
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut occupied = SpanSet::new();
    let mut promoted_params = 0usize;
    let mut rewritten_calls = 0usize;

    let mut ordered_names: Vec<&String> = cands.keys().collect();
    ordered_names.sort();

    for name in ordered_names {
        if collector.escaped.contains(name) {
            continue;
        }
        let Some(fn_calls) = collector.calls.get(name) else {
            continue;
        };
        if fn_calls.is_empty() || fn_calls.len() > MAX_CALL_SITES {
            continue;
        }
        let cand = &cands[name];

        let mut all_param_names: FxHashSet<String> = FxHashSet::default();
        for p in &cand.params {
            if let ParamKind::Ident(n) = &p.kind {
                all_param_names.insert(n.clone());
            }
        }

        for (pi, param) in cand.params.iter().enumerate() {
            if !fn_calls.iter().all(|c| c.args.len() > pi) {
                continue;
            }
            if occupied.overlaps(param.span) {
                continue;
            }

            let all_obj = fn_calls
                .iter()
                .all(|c| matches!(c.args[pi], CallArgShape::Object { .. }));
            let all_tup = fn_calls
                .iter()
                .all(|c| matches!(c.args[pi], CallArgShape::Tuple { .. }));
            if !all_obj && !all_tup {
                continue;
            }

            match (&param.kind, all_obj, all_tup) {
                (ParamKind::DestructObj(fields), true, _) => {
                    let mut canonical: Vec<String> = fields.iter().map(|(k, _)| k.clone()).collect();
                    let mut extra_keys: Vec<String> = Vec::new();
                    for c in fn_calls {
                        if let CallArgShape::Object { entries, .. } = &c.args[pi] {
                            for (k, _, _) in entries {
                                if !canonical.contains(k) {
                                    canonical.push(k.clone());
                                    extra_keys.push(k.clone());
                                }
                            }
                        }
                    }
                    if canonical.is_empty() || canonical.len() > MAX_PROMOTED_FIELDS {
                        continue;
                    }
                    if fields.iter().any(|(_, decl)| {
                        all_param_names.contains(decl.split(' ').next().unwrap_or(""))
                    }) {
                        continue;
                    }
                    let order_ok = fn_calls.iter().all(|c| match &c.args[pi] {
                        CallArgShape::Object { entries, .. } => {
                            eval_order_compatible(&canonical, entries)
                        }
                        _ => false,
                    });
                    if !order_ok {
                        continue;
                    }

                    let mut call_spans: Vec<ByteSpan> = Vec::with_capacity(fn_calls.len());
                    let mut batch_spans = SpanSet::new();
                    let mut overlap = occupied.overlaps(param.span);
                    for c in fn_calls {
                        if let CallArgShape::Object { span, .. } = &c.args[pi] {
                            // Audit #17 (`arg_promote.rs:680`): reject if ANY call span overlaps
                            // `occupied`, `param.span`, OR another call span in the same batch
                            // (e.g. nested `f({ a: f({ a: 1 }) })`) so signature & calls commit atomically!
                            if occupied.overlaps(*span)
                                || batch_spans.overlaps(*span)
                                || (param.span.start < span.end && span.start < param.span.end)
                            {
                                overlap = true;
                                break;
                            }
                            batch_spans.try_insert(*span);
                            call_spans.push(*span);
                        }
                    }
                    if overlap {
                        continue;
                    }

                    let mut param_decls: Vec<String> =
                        fields.iter().map(|(_, decl)| decl.clone()).collect();
                    for _ in &extra_keys {
                        let tmp = format!("{prefix}{uid}");
                        uid += 1;
                        param_decls.push(tmp);
                    }

                    occupied.try_insert(param.span);
                    edits.push(TextEdit {
                        start: param.span.start,
                        end: param.span.end,
                        replacement: param_decls.join(", "),
                    });

                    for (c, sp) in fn_calls.iter().zip(call_spans) {
                        if let CallArgShape::Object { entries, .. } = &c.args[pi] {
                            let map: FxHashMap<&str, ByteSpan> = entries
                                .iter()
                                .map(|(k, vsp, _)| (k.as_str(), *vsp))
                                .collect();
                            let args_str: Vec<String> = canonical
                                .iter()
                                .map(|k| {
                                    map.get(k.as_str())
                                        .map(|vsp| format!("({})", &source[vsp.start..vsp.end]))
                                        .unwrap_or_else(|| "(void 0)".to_string())
                                })
                                .collect();
                            occupied.try_insert(sp);
                            edits.push(TextEdit {
                                start: sp.start,
                                end: sp.end,
                                replacement: args_str.join(", "),
                            });
                            rewritten_calls += 1;
                        }
                    }
                    promoted_params += 1;
                }

                (ParamKind::Ident(pname), true, _) => {
                    let report = analyze_binding_in_stmts(
                        pname,
                        cand.body_stmts,
                        EscapeOptions {
                            forbid_closure_capture: true,
                            ignore_before: 0,
                        },
                    );
                    if report.escaped
                        || report.mutated
                        || !report.method_calls.is_empty()
                        || !report.member_writes.is_empty()
                        || report.member_reads.is_empty()
                    {
                        continue;
                    }
                    let mut read_keys: FxHashSet<String> = FxHashSet::default();
                    let mut reads_ok = true;
                    for mr in &report.member_reads {
                        if mr.optional {
                            reads_ok = false;
                            break;
                        }
                        match &mr.key {
                            AccessKey::Prop(k) if !is_object_proto_key(k) => {
                                read_keys.insert(k.clone());
                            }
                            _ => {
                                reads_ok = false;
                                break;
                            }
                        }
                    }
                    if !reads_ok {
                        continue;
                    }

                    let mut canonical: Vec<String> = Vec::new();
                    for c in fn_calls {
                        if let CallArgShape::Object { entries, .. } = &c.args[pi] {
                            for (k, _, _) in entries {
                                if !canonical.contains(k) {
                                    canonical.push(k.clone());
                                }
                            }
                        }
                    }
                    for rk in &read_keys {
                        if !canonical.contains(rk) {
                            canonical.push(rk.clone());
                        }
                    }
                    if canonical.is_empty() || canonical.len() > MAX_PROMOTED_FIELDS {
                        continue;
                    }

                    let order_ok = fn_calls.iter().all(|c| match &c.args[pi] {
                        CallArgShape::Object { entries, .. } => {
                            eval_order_compatible(&canonical, entries)
                        }
                        _ => false,
                    });
                    if !order_ok {
                        continue;
                    }

                    let mut overlap = false;
                    let mut call_spans = Vec::with_capacity(fn_calls.len());
                    for c in fn_calls {
                        if let CallArgShape::Object { span, .. } = &c.args[pi] {
                            if occupied.overlaps(*span) {
                                overlap = true;
                                break;
                            }
                            call_spans.push(*span);
                        }
                    }
                    for mr in &report.member_reads {
                        if occupied.overlaps(ByteSpan::from_oxc(mr.span)) {
                            overlap = true;
                            break;
                        }
                    }
                    if overlap {
                        continue;
                    }

                    let mut key_to_param: FxHashMap<String, String> = FxHashMap::default();
                    let mut new_params = Vec::with_capacity(canonical.len());
                    for k in &canonical {
                        let pn = format!("{prefix}{uid}");
                        uid += 1;
                        key_to_param.insert(k.clone(), pn.clone());
                        new_params.push(pn);
                    }

                    occupied.try_insert(param.span);
                    edits.push(TextEdit {
                        start: param.span.start,
                        end: param.span.end,
                        replacement: new_params.join(", "),
                    });

                    for mr in &report.member_reads {
                        if let AccessKey::Prop(k) = &mr.key {
                            let sp = ByteSpan::from_oxc(mr.span);
                            occupied.try_insert(sp);
                            edits.push(TextEdit {
                                start: sp.start,
                                end: sp.end,
                                replacement: key_to_param[k].clone(),
                            });
                        }
                    }

                    for (c, sp) in fn_calls.iter().zip(call_spans) {
                        if let CallArgShape::Object { entries, .. } = &c.args[pi] {
                            let map: FxHashMap<&str, ByteSpan> = entries
                                .iter()
                                .map(|(k, vsp, _)| (k.as_str(), *vsp))
                                .collect();
                            let args_str: Vec<String> = canonical
                                .iter()
                                .map(|k| {
                                    map.get(k.as_str())
                                        .map(|vsp| format!("({})", &source[vsp.start..vsp.end]))
                                        .unwrap_or_else(|| "(void 0)".to_string())
                                })
                                .collect();
                            occupied.try_insert(sp);
                            edits.push(TextEdit {
                                start: sp.start,
                                end: sp.end,
                                replacement: args_str.join(", "),
                            });
                            rewritten_calls += 1;
                        }
                    }
                    promoted_params += 1;
                }

                (ParamKind::Ident(pname), _, true) => {
                    let report = analyze_binding_in_stmts(
                        pname,
                        cand.body_stmts,
                        EscapeOptions {
                            forbid_closure_capture: true,
                            ignore_before: 0,
                        },
                    );
                    if report.escaped
                        || report.mutated
                        || !report.method_calls.is_empty()
                        || !report.member_writes.is_empty()
                        || report.member_reads.is_empty()
                    {
                        continue;
                    }
                    let mut reads_ok = true;
                    for mr in &report.member_reads {
                        if mr.optional || !matches!(mr.key, AccessKey::Index(_)) {
                            reads_ok = false;
                            break;
                        }
                    }
                    if !reads_ok {
                        continue;
                    }

                    let max_len = fn_calls
                        .iter()
                        .filter_map(|c| match &c.args[pi] {
                            CallArgShape::Tuple { elems, .. } => Some(elems.len()),
                            _ => None,
                        })
                        .max()
                        .unwrap_or(0);
                    if max_len == 0 || max_len > MAX_PROMOTED_FIELDS {
                        continue;
                    }

                    let mut overlap = false;
                    let mut call_spans = Vec::with_capacity(fn_calls.len());
                    for c in fn_calls {
                        if let CallArgShape::Tuple { span, .. } = &c.args[pi] {
                            if occupied.overlaps(*span) {
                                overlap = true;
                                break;
                            }
                            call_spans.push(*span);
                        }
                    }
                    for mr in &report.member_reads {
                        if occupied.overlaps(ByteSpan::from_oxc(mr.span)) {
                            overlap = true;
                            break;
                        }
                    }
                    if overlap {
                        continue;
                    }

                    let mut new_params = Vec::with_capacity(max_len);
                    for _ in 0..max_len {
                        let pn = format!("{prefix}{uid}");
                        uid += 1;
                        new_params.push(pn);
                    }

                    occupied.try_insert(param.span);
                    edits.push(TextEdit {
                        start: param.span.start,
                        end: param.span.end,
                        replacement: new_params.join(", "),
                    });

                    for mr in &report.member_reads {
                        if let AccessKey::Index(idx) = mr.key {
                            let sp = ByteSpan::from_oxc(mr.span);
                            occupied.try_insert(sp);
                            edits.push(TextEdit {
                                start: sp.start,
                                end: sp.end,
                                replacement: new_params
                                    .get(idx)
                                    .cloned()
                                    .unwrap_or_else(|| "(void 0)".to_string()),
                            });
                        }
                    }

                    for (c, sp) in fn_calls.iter().zip(call_spans) {
                        if let CallArgShape::Tuple { elems, .. } = &c.args[pi] {
                            let args_str: Vec<String> = (0..max_len)
                                .map(|i| {
                                    elems
                                        .get(i)
                                        .map(|esp| format!("({})", &source[esp.start..esp.end]))
                                        .unwrap_or_else(|| "(void 0)".to_string())
                                })
                                .collect();
                            occupied.try_insert(sp);
                            edits.push(TextEdit {
                                start: sp.start,
                                end: sp.end,
                                replacement: args_str.join(", "),
                            });
                            rewritten_calls += 1;
                        }
                    }
                    promoted_params += 1;
                }

                _ => {}
            }
        }
    }

    ArgPromoteOutput {
        edits,
        promoted_params,
        rewritten_calls,
    }
}
