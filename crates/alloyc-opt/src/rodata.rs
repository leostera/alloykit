//! Go/Rust RODATA Static Constant Promotion & Target-Aware Small Lookup Specialization.
//!
//! Combines two empirically validated cross-engine optimizations:
//! 1. **Inline `[lit1, lit2, ...].includes(x)` specialization**:
//!    - Small (`N <= 3` V8, `N <= 4` JSC) with pure ident/literal arg: `x === e0 || x === e1 || ...`
//!    - Larger (`N >= 4` V8, `N >= 5` JSC): hoist `const __ak_roN = /* @__PURE__ */ new Set([...])`
//!      at module top level and rewrite to `__ak_roN.has(x)` (1.2x–4.6x universal win!).
//! 2. **Small constant `Set.has(x)` / `Map.get(x)` specialization**:
//!    - Strict `TargetProfile` caps (`small_string_set_inline_max`: 2 on V8, 4 on JSC — avoids
//!      the non-interned dynamic-string V8 regression at N >= 4!; numbers up to 8 universally).
//! 3. **RODATA pure-const object hoisting** (Go `statictmp` / Rust MIR `promote_consts`):
//!    - Hoists inline `({ k: lit, ... })[key]` lookups and non-escaping dynamically-indexed local
//!      `const M = { k: lit, ... }` tables (missed by `sroa.rs`) to module-level RODATA
//!      (`const __ak_roN = { ... }`, NEVER `Object.freeze`!), delivering 1.1x–4.0x universal wins.
//! 4. **JSC-gated RODATA plain array hoisting** (`target.prefer_rodata_array_hoist`):
//!    - Hoists non-escaping read-only pure-const array literals inside loops/functions on JSC
//!      (1.2x–1.6x JSC win; disabled on V8 where nursery cloning is already ~1ns).

use alloyc_air::{TargetEngine, TargetProfile};
use alloyc_mir::{
    compute_hoist_insert_pos, emit_js_string, pick_safe_prefix, push_binding_names,
    push_stmt_decl_names, unwrap_parens, ByteSpan, ScopeStack, SpanSet, TextEdit,
};
use oxc_ast::ast::{
    ArrayExpression, ArrayExpressionElement, AssignmentExpression, AssignmentTarget,
    BindingPattern, CallExpression, ComputedMemberExpression, Expression, ForOfStatement, Function,
    IdentifierReference, ObjectExpression, ObjectPropertyKind, Program, PropertyKey,
    SimpleAssignmentTarget, Statement, UnaryExpression, UnaryOperator, UpdateExpression,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Default)]
pub struct RodataOutput {
    pub edits: Vec<TextEdit>,
    pub specialized_lookups: usize,
    pub hoisted_sets: usize,
    pub hoisted_objects: usize,
    pub hoisted_arrays: usize,
}

impl RodataOutput {
    pub fn total_sites(&self) -> usize {
        self.specialized_lookups + self.hoisted_sets + self.hoisted_objects + self.hoisted_arrays
    }
}

#[derive(Debug, Clone, PartialEq)]
enum ConstLit {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
}

impl ConstLit {
    fn to_js(&self) -> String {
        match self {
            ConstLit::Str(s) => emit_js_string(s),
            ConstLit::Num(n) => {
                if *n == 0.0 {
                    "0".to_string()
                } else if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 {
                    let s = format!("{}", *n as i64);
                    if *n < 0.0 { format!("({s})") } else { s }
                } else {
                    let s = format!("{n}");
                    if *n < 0.0 { format!("({s})") } else { s }
                }
            }
            ConstLit::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            ConstLit::Null => "null".to_string(),
        }
    }

    fn key_tag(&self) -> String {
        match self {
            ConstLit::Str(s) => format!("s:{s}"),
            ConstLit::Num(n) => format!("n:{}", if *n == 0.0 { 0.0 } else { *n }.to_bits()),
            ConstLit::Bool(b) => format!("b:{b}"),
            ConstLit::Null => "null".to_string(),
        }
    }

    fn is_str(&self) -> bool {
        matches!(self, ConstLit::Str(_))
    }

    fn is_num(&self) -> bool {
        matches!(self, ConstLit::Num(_))
    }
}

#[derive(Debug, Clone)]
enum ConstCollection {
    Set(Vec<ConstLit>),
    Map(Vec<(ConstLit, ConstLit)>),
}

pub fn run_rodata_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> RodataOutput {
    let set_shadowed = top_level_declares_ident(program, "Set");
    let map_shadowed = top_level_declares_ident(program, "Map");
    let collections = collect_const_collections(program, set_shadowed, map_shadowed);
    let prefix = pick_safe_prefix(source, "__ak_ro");
    let hoist_pos = compute_hoist_insert_pos(program);

    let mut visitor = RodataVisitor {
        source,
        target,
        set_shadowed,
        collections,
        prefix,
        scope: ScopeStack::new(),
        fn_depth: 0,
        loop_depth: 0,
        occupied: SpanSet::new(),
        hoist_decls: Vec::new(),
        hoist_dedup: FxHashMap::default(),
        out: RodataOutput::default(),
    };
    visitor.visit_program(program);

    if !visitor.hoist_decls.is_empty() {
        let mut header = String::new();
        for decl in &visitor.hoist_decls {
            header.push_str(decl);
            header.push('\n');
        }
        visitor.out.edits.push(TextEdit {
            start: hoist_pos,
            end: hoist_pos,
            replacement: header,
        });
    }

    visitor.out
}

fn extract_const_lit(expr: &Expression<'_>) -> Option<ConstLit> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(|v| ConstLit::Str(v.to_string())),
        Expression::NumericLiteral(n) => {
            if n.value.is_finite() {
                Some(ConstLit::Num(n.value))
            } else {
                None
            }
        }
        Expression::BooleanLiteral(b) => Some(ConstLit::Bool(b.value)),
        Expression::NullLiteral(_) => Some(ConstLit::Null),
        Expression::UnaryExpression(u)
            if u.operator == UnaryOperator::UnaryNegation =>
        {
            if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument)
                && n.value.is_finite()
            {
                Some(ConstLit::Num(-n.value))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_const_lit_array(arr: &ArrayExpression<'_>) -> Option<Vec<ConstLit>> {
    if arr.elements.is_empty() || arr.elements.len() > 64 {
        return None;
    }
    let mut out = Vec::with_capacity(arr.elements.len());
    for el in &arr.elements {
        match el {
            ArrayExpressionElement::Elision(_) | ArrayExpressionElement::SpreadElement(_) => {
                return None;
            }
            _ => {
                let expr = el.as_expression()?;
                out.push(extract_const_lit(expr)?);
            }
        }
    }
    Some(out)
}

fn is_pure_const_object(obj: &ObjectExpression<'_>) -> bool {
    if obj.properties.len() < 2 || obj.properties.len() > 64 {
        return false;
    }
    let mut seen = FxHashSet::default();
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return false;
        };
        let key = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
            PropertyKey::StaticStringLiteral(s) => match s.value.as_str() {
                Some(v) => v.to_string(),
                None => return false,
            },
            PropertyKey::StaticNumericLiteral(n) => format!("{}", n.value),
            _ => return false,
        };
        if key == "__proto__" || !seen.insert(key) {
            return false;
        }
        if extract_const_lit(&p.value).is_none() {
            return false;
        }
    }
    true
}

fn collect_const_collections(
    program: &Program<'_>,
    set_shadowed: bool,
    map_shadowed: bool,
) -> FxHashMap<String, ConstCollection> {
    let mut candidates: FxHashMap<String, ConstCollection> = FxHashMap::default();
    for stmt in &program.body {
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
            let Expression::NewExpression(ne) = unwrap_parens(init) else {
                continue;
            };
            let Expression::Identifier(callee) = unwrap_parens(&ne.callee) else {
                continue;
            };
            if ne.arguments.len() != 1 {
                continue;
            }
            let Some(arg0) = ne.arguments[0].as_expression() else {
                continue;
            };
            let Expression::ArrayExpression(arr) = unwrap_parens(arg0) else {
                continue;
            };

            match callee.name.as_str() {
                "Set" if !set_shadowed => {
                    if let Some(elems) = extract_const_lit_array(arr) {
                        candidates.insert(id.name.as_str().to_string(), ConstCollection::Set(elems));
                    }
                }
                "Map" if !map_shadowed => {
                    if let Some(pairs) = extract_const_map_entries(arr) {
                        candidates.insert(id.name.as_str().to_string(), ConstCollection::Map(pairs));
                    }
                }
                _ => {}
            }
        }
    }

    if candidates.is_empty() {
        return candidates;
    }

    // Verify each candidate is never mutated and never escapes (only `.has`/`.get` calls allowed!).
    let mut disqualified: FxHashSet<String> = FxHashSet::default();
    struct EscapeScan<'a, 'c> {
        candidates: &'c FxHashMap<String, ConstCollection>,
        disqualified: &'c mut FxHashSet<String>,
        scope: ScopeStack<'a>,
    }
    impl<'a> Visit<'a> for EscapeScan<'a, '_> {
        fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            let mark = self.scope.mark();
            if let Some(id) = &f.id {
                self.scope.push(id.name.as_str());
            }
            for p in &f.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(rest) = &f.params.rest {
                push_binding_names(&rest.rest.argument, &mut self.scope);
            }
            walk::walk_function(self, f, flags);
            self.scope.pop_to(mark);
        }
        fn visit_arrow_function_expression(
            &mut self,
            f: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            let mark = self.scope.mark();
            for p in &f.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(rest) = &f.params.rest {
                push_binding_names(&rest.rest.argument, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, f);
            self.scope.pop_to(mark);
        }
        fn visit_block_statement(&mut self, b: &oxc_ast::ast::BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decl_names(&b.body, &mut self.scope);
            walk::walk_block_statement(self, b);
            self.scope.pop_to(mark);
        }
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            // Allow `S.has(x)` (for Set) and `M.get(x)` (for Map) without marking as escaped!
            if !call.optional
                && call.arguments.len() == 1
                && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && !me.optional
                && let Expression::Identifier(id) = unwrap_parens(&me.object)
                && !self.scope.is_shadowed(id.name.as_str())
                && let Some(coll) = self.candidates.get(id.name.as_str())
            {
                let allowed = match coll {
                    ConstCollection::Set(_) => me.property.name.as_str() == "has",
                    ConstCollection::Map(_) => me.property.name.as_str() == "get",
                };
                if allowed {
                    for arg in &call.arguments {
                        self.visit_argument(arg);
                    }
                    return;
                }
            }
            walk::walk_call_expression(self, call);
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let name = id.name.as_str();
            if !self.scope.is_shadowed(name) && self.candidates.contains_key(name) {
                self.disqualified.insert(name.to_string());
            }
        }
    }
    let mut scan = EscapeScan {
        candidates: &candidates,
        disqualified: &mut disqualified,
        scope: ScopeStack::new(),
    };
    scan.visit_program(program);
    candidates.retain(|k, _| !disqualified.contains(k));
    candidates
}

fn extract_const_map_entries(arr: &ArrayExpression<'_>) -> Option<Vec<(ConstLit, ConstLit)>> {
    if arr.elements.is_empty() || arr.elements.len() > 16 {
        return None;
    }
    let mut out = Vec::with_capacity(arr.elements.len());
    let mut seen_keys = FxHashSet::default();
    for el in &arr.elements {
        let expr = el.as_expression()?;
        let Expression::ArrayExpression(pair) = unwrap_parens(expr) else {
            return None;
        };
        if pair.elements.len() != 2 {
            return None;
        }
        let k = extract_const_lit(pair.elements[0].as_expression()?)?;
        let v = extract_const_lit(pair.elements[1].as_expression()?)?;
        if !seen_keys.insert(k.key_tag()) {
            return None;
        }
        out.push((k, v));
    }
    Some(out)
}

struct RodataVisitor<'a, 's, 't> {
    source: &'s str,
    target: &'t TargetProfile,
    set_shadowed: bool,
    collections: FxHashMap<String, ConstCollection>,
    prefix: String,
    scope: ScopeStack<'a>,
    fn_depth: usize,
    loop_depth: usize,
    occupied: SpanSet,
    hoist_decls: Vec<String>,
    hoist_dedup: FxHashMap<String, String>,
    out: RodataOutput,
}

impl<'a> RodataVisitor<'a, '_, '_> {
    fn slice(&self, span: oxc_span::Span) -> &str {
        &self.source[span.start as usize..span.end as usize]
    }

    fn record_edit(&mut self, span: oxc_span::Span, mut replacement: String) -> bool {
        let bs = ByteSpan {
            start: span.start as usize,
            end: span.end as usize,
        };
        if self.occupied.overlaps(bs) {
            return false;
        }
        let is_ident_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
        if bs.start > 0
            && is_ident_byte(self.source.as_bytes()[bs.start - 1])
            && replacement
                .as_bytes()
                .first()
                .copied()
                .is_some_and(is_ident_byte)
        {
            replacement.insert(0, ' ');
        }
        if bs.end < self.source.len()
            && is_ident_byte(self.source.as_bytes()[bs.end])
            && replacement
                .as_bytes()
                .last()
                .copied()
                .is_some_and(is_ident_byte)
        {
            replacement.push(' ');
        }
        if self.source[bs.start..bs.end] == replacement || !self.occupied.try_insert(bs) {
            return false;
        }
        self.out.edits.push(TextEdit {
            start: bs.start,
            end: bs.end,
            replacement,
        });
        true
    }

    fn get_or_hoist(&mut self, init_expr: String, dedup_key: String) -> String {
        if let Some(existing) = self.hoist_dedup.get(&dedup_key) {
            return existing.clone();
        }
        let name = format!("{}{}", self.prefix, self.hoist_decls.len());
        self.hoist_decls.push(format!("const {name}={init_expr};"));
        self.hoist_dedup.insert(dedup_key, name.clone());
        name
    }

    fn hoist_local_const_objects_in_stmts(&mut self, stmts: &[Statement<'a>]) {
        for stmt in stmts {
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
                let Expression::ObjectExpression(obj) = unwrap_parens(init) else {
                    continue;
                };
                if !is_pure_const_object(obj) {
                    continue;
                }
                let name = id.name.as_str();
                if is_readonly_dynamically_indexed_local(stmts, name, decl.span.end) {
                    let obj_src = self.slice(obj.span).to_string();
                    let dedup_key = format!("obj:{obj_src}");
                    let ro_name = self.get_or_hoist(obj_src, dedup_key);
                    if self.record_edit(init.span(), ro_name) {
                        self.out.hoisted_objects += 1;
                    }
                }
            }
        }
    }

    fn try_specialize_call(&mut self, call: &CallExpression<'a>) -> bool {
        if call.optional || call.arguments.len() != 1 {
            return false;
        }
        let Some(arg) = call.arguments[0].as_expression() else {
            return false;
        };
        let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
            return false;
        };
        if me.optional {
            return false;
        }
        let prop = me.property.name.as_str();

        // 1. Inline `[lit1, lit2, ...].includes(x)`
        if prop == "includes"
            && let Expression::ArrayExpression(arr) = unwrap_parens(&me.object)
            && let Some(elems) = extract_const_lit_array(arr)
            && elems.len() >= 2
        {
            let inline_max = if self.target.engine == TargetEngine::Jsc {
                4
            } else {
                3
            };
            let arg_u = unwrap_parens(arg);
            let is_simple_arg = matches!(
                arg_u,
                Expression::Identifier(_)
                    | Expression::StringLiteral(_)
                    | Expression::NumericLiteral(_)
                    | Expression::BooleanLiteral(_)
                    | Expression::NullLiteral(_)
            );
            if elems.len() <= inline_max && is_simple_arg {
                let arg_src = self.slice(arg_u.span());
                let arms: Vec<String> = elems
                    .iter()
                    .map(|e| format!("{arg_src}==={}", e.to_js()))
                    .collect();
                let repl = format!("({})", arms.join("||"));
                if self.record_edit(call.span, repl) {
                    self.out.specialized_lookups += 1;
                    return true;
                }
            } else if elems.len() >= 4
                && self.fn_depth > 0
                && !self.set_shadowed
                && !self.scope.is_shadowed("Set")
            {
                let items: Vec<String> = elems.iter().map(ConstLit::to_js).collect();
                let init = format!("/* @__PURE__ */ new Set([{}])", items.join(","));
                let dedup = format!("set:{}", items.join(","));
                let ro_name = self.get_or_hoist(init, dedup);
                let arg_src = self.slice(arg.span());
                if self.record_edit(call.span, format!("{ro_name}.has({arg_src})")) {
                    self.out.hoisted_sets += 1;
                    return true;
                }
            }
        }

        // 2. Small constant `S.has(x)` / `M.get(x)`
        if let Expression::Identifier(id) = unwrap_parens(&me.object)
            && !self.scope.is_shadowed(id.name.as_str())
            && let Some(coll) = self.collections.get(id.name.as_str()).cloned()
        {
            let arg_u = unwrap_parens(arg);
            if !matches!(arg_u, Expression::Identifier(_)) {
                return false;
            }
            let arg_src = self.slice(arg_u.span());
            match (prop, coll) {
                ("has", ConstCollection::Set(elems)) => {
                    let all_str = elems.iter().all(ConstLit::is_str);
                    let all_num = elems.iter().all(ConstLit::is_num);
                    let ok = (all_str && elems.len() <= self.target.small_string_set_inline_max)
                        || (all_num && elems.len() <= self.target.small_number_set_inline_max);
                    if ok && !elems.is_empty() {
                        let arms: Vec<String> = elems
                            .iter()
                            .map(|e| format!("{arg_src}==={}", e.to_js()))
                            .collect();
                        if self.record_edit(call.span, format!("({})", arms.join("||"))) {
                            self.out.specialized_lookups += 1;
                            return true;
                        }
                    }
                }
                ("get", ConstCollection::Map(pairs)) => {
                    let all_str = pairs.iter().all(|(k, _)| k.is_str());
                    let all_num = pairs.iter().all(|(k, _)| k.is_num());
                    let ok = (all_str && pairs.len() <= self.target.small_string_set_inline_max)
                        || (all_num && pairs.len() <= 4);
                    if ok && !pairs.is_empty() {
                        let mut expr = String::from("(");
                        for (k, v) in &pairs {
                            expr.push_str(arg_src);
                            expr.push_str("===");
                            expr.push_str(&k.to_js());
                            expr.push('?');
                            expr.push_str(&v.to_js());
                            expr.push(':');
                        }
                        expr.push_str("void 0)");
                        if self.record_edit(call.span, expr) {
                            self.out.specialized_lookups += 1;
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }

        false
    }
}

impl<'a> Visit<'a> for RodataVisitor<'a, '_, '_> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        self.fn_depth += 1;
        if let Some(body) = &func.body {
            self.hoist_local_const_objects_in_stmts(&body.statements);
        }
        walk::walk_function(self, func, flags);
        self.fn_depth -= 1;
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        func: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        self.fn_depth += 1;
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &func.body {
            self.hoist_local_const_objects_in_stmts(&fb.statements);
        }
        walk::walk_arrow_function_expression(self, func);
        self.fn_depth -= 1;
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_for_statement(self, stmt);
        self.loop_depth -= 1;
    }

    fn visit_while_statement(&mut self, stmt: &oxc_ast::ast::WhileStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_while_statement(self, stmt);
        self.loop_depth -= 1;
    }

    fn visit_for_of_statement(&mut self, stmt: &ForOfStatement<'a>) {
        // JSC-only RODATA plain array hoisting for `for (const x of [1, 2, ...])` inside functions!
        if self.target.prefer_rodata_array_hoist
            && self.fn_depth > 0
            && let Expression::ArrayExpression(arr) = unwrap_parens(&stmt.right)
            && extract_const_lit_array(arr).is_some_and(|v| v.len() >= 2)
        {
            let arr_src = self.slice(arr.span).to_string();
            let dedup = format!("arr:{arr_src}");
            let ro_name = self.get_or_hoist(arr_src, dedup);
            if self.record_edit(stmt.right.span(), ro_name) {
                self.out.hoisted_arrays += 1;
            }
        }
        self.loop_depth += 1;
        walk::walk_for_of_statement(self, stmt);
        self.loop_depth -= 1;
    }

    fn visit_computed_member_expression(&mut self, me: &ComputedMemberExpression<'a>) {
        // Inline RODATA object lookup `({ a: 1, b: 2 })[k]` inside functions/loops!
        if self.fn_depth > 0
            && !me.optional
            && let Expression::ObjectExpression(obj) = unwrap_parens(&me.object)
            && is_pure_const_object(obj)
        {
            let obj_src = self.slice(obj.span).to_string();
            let dedup = format!("obj:{obj_src}");
            let ro_name = self.get_or_hoist(obj_src, dedup);
            if self.record_edit(me.object.span(), ro_name) {
                self.out.hoisted_objects += 1;
                // Still walk the index expression!
                self.visit_expression(&me.expression);
                return;
            }
        }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.try_specialize_call(call) {
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

/// Returns true iff `target` in `stmts` is strictly read-only, non-escaping, and has at least one
/// dynamic index read (`target[k]`) — complementing `sroa.rs` which handles static-key locals.
fn is_readonly_dynamically_indexed_local<'a>(
    stmts: &[Statement<'a>],
    target: &'a str,
    ignore_before: u32,
) -> bool {
    struct Scan<'a> {
        target: &'a str,
        ignore_before: u32,
        scope: ScopeStack<'a>,
        has_dynamic_read: bool,
        disqualified: bool,
    }
    impl<'a> Scan<'a> {
        fn is_target(&self, expr: &Expression<'a>) -> bool {
            if let Expression::Identifier(id) = unwrap_parens(expr) {
                id.name.as_str() == self.target
                    && id.span.start >= self.ignore_before
                    && !self.scope.is_shadowed(self.target)
            } else {
                false
            }
        }
    }
    impl<'a> Visit<'a> for Scan<'a> {
        fn visit_function(&mut self, f: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            let mark = self.scope.mark();
            if let Some(id) = &f.id {
                self.scope.push(id.name.as_str());
            }
            for p in &f.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(r) = &f.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
            }
            walk::walk_function(self, f, flags);
            self.scope.pop_to(mark);
        }
        fn visit_arrow_function_expression(
            &mut self,
            f: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            let mark = self.scope.mark();
            for p in &f.params.items {
                push_binding_names(&p.pattern, &mut self.scope);
            }
            if let Some(r) = &f.params.rest {
                push_binding_names(&r.rest.argument, &mut self.scope);
            }
            walk::walk_arrow_function_expression(self, f);
            self.scope.pop_to(mark);
        }
        fn visit_block_statement(&mut self, b: &oxc_ast::ast::BlockStatement<'a>) {
            let mark = self.scope.mark();
            push_stmt_decl_names(&b.body, &mut self.scope);
            walk::walk_block_statement(self, b);
            self.scope.pop_to(mark);
        }
        fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
            match &a.left {
                AssignmentTarget::AssignmentTargetIdentifier(id)
                    if id.name.as_str() == self.target && !self.scope.is_shadowed(self.target) =>
                {
                    self.disqualified = true;
                }
                AssignmentTarget::StaticMemberExpression(me) if self.is_target(&me.object) => {
                    self.disqualified = true;
                }
                AssignmentTarget::ComputedMemberExpression(me) if self.is_target(&me.object) => {
                    self.disqualified = true;
                }
                _ => {}
            }
            walk::walk_assignment_expression(self, a);
        }
        fn visit_update_expression(&mut self, u: &UpdateExpression<'a>) {
            match &u.argument {
                SimpleAssignmentTarget::AssignmentTargetIdentifier(id)
                    if id.name.as_str() == self.target && !self.scope.is_shadowed(self.target) =>
                {
                    self.disqualified = true;
                }
                SimpleAssignmentTarget::StaticMemberExpression(me)
                    if self.is_target(&me.object) =>
                {
                    self.disqualified = true;
                }
                SimpleAssignmentTarget::ComputedMemberExpression(me)
                    if self.is_target(&me.object) =>
                {
                    self.disqualified = true;
                }
                _ => {}
            }
            walk::walk_update_expression(self, u);
        }
        fn visit_unary_expression(&mut self, u: &UnaryExpression<'a>) {
            if u.operator == UnaryOperator::Delete {
                match unwrap_parens(&u.argument) {
                    Expression::StaticMemberExpression(me) if self.is_target(&me.object) => {
                        self.disqualified = true;
                    }
                    Expression::ComputedMemberExpression(me) if self.is_target(&me.object) => {
                        self.disqualified = true;
                    }
                    _ => {}
                }
            }
            walk::walk_unary_expression(self, u);
        }
        fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
            if self.is_target(&me.object) {
                return;
            }
            walk::walk_static_member_expression(self, me);
        }
        fn visit_computed_member_expression(&mut self, me: &ComputedMemberExpression<'a>) {
            if self.is_target(&me.object) {
                self.has_dynamic_read = true;
                self.visit_expression(&me.expression);
                return;
            }
            walk::walk_computed_member_expression(self, me);
        }
        fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
            if id.name.as_str() == self.target
                && id.span.start >= self.ignore_before
                && !self.scope.is_shadowed(self.target)
            {
                self.disqualified = true;
            }
        }
    }
    let mut scan = Scan {
        target,
        ignore_before,
        scope: ScopeStack::new(),
        has_dynamic_read: false,
        disqualified: false,
    };
    for s in stmts {
        if scan.disqualified {
            return false;
        }
        scan.visit_statement(s);
    }
    !scan.disqualified && scan.has_dynamic_read
}

fn top_level_declares_ident(program: &Program<'_>, name: &str) -> bool {
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && id.name.as_str() == name
                    {
                        return true;
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if f.id.as_ref().is_some_and(|id| id.name.as_str() == name) {
                    return true;
                }
            }
            Statement::ClassDeclaration(c) => {
                if c.id.as_ref().is_some_and(|id| id.name.as_str() == name) {
                    return true;
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers
                    && specs.iter().any(|s| s.local().name.as_str() == name)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}
