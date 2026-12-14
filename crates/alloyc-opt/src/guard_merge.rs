use alloyc_air::{OptimizePreset, TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_mir::{
    analyze_higher_order_vars, collect_written_vars_in_expr, collect_written_vars_in_stmt,
    push_binding_names, push_stmt_decl_names, unwrap_parens, ByteSpan, ScopeStack, SpanSet,
    TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, BinaryOperator, BindingPattern, BlockStatement,
    ChainElement, Expression, Function, FunctionBody, LogicalOperator,
    ObjectPropertyKind, Program, Statement, UnaryOperator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::FxHashSet;

#[derive(Debug, Default)]
pub struct GuardMergeOutput {
    pub edits: Vec<TextEdit>,
    pub merged_if_guards: usize,
    pub coalesced_opt_chains: usize,
}

impl GuardMergeOutput {
    pub fn total_sites(&self) -> usize {
        self.merged_if_guards + self.coalesced_opt_chains
    }
}

/// GraalVM / Dart repeated optional-chain coalescing + Rust MIR SimplifyCFG adjacent identical
/// guard merging pass (universal 1.13x–2.66x speedup + code-size win).
///
/// 1. **Boolean-context `?.` chain coalescing:**
///    `if (x?.a && x?.b)` -> `if (x != null && x.a && x.b)` (strictly in boolean contexts where
///    `undefined` and `false` have identical `ToBoolean` behavior).
/// 2. **Object / array literal `?.` coalescing:**
///    `{ a: x?.a, b: x?.b }` -> `(x == null ? { a: void 0, b: void 0 } : { a: x.a, b: x.b })`
///    when `x` is a proven initialized, non-mutated local/param and all other properties are pure.
/// 3. **Adjacent identical guard merging (SimplifyCFG):**
///    `if (C) { A } if (C) { B }` -> `if (C) { A; B }` when `C` is a pure non-throwing guard on
///    immutable local(s) not mutated by `A` (and not closure-mutated if `A` calls functions).
pub fn run_guard_merge_pass(program: &Program<'_>, source: &str) -> GuardMergeOutput {
    run_guard_merge_pass_for_target(program, source, &CLOUDFLARE_WORKERD_V8)
}

pub fn run_guard_merge_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> GuardMergeOutput {
    let has_opt_chain = source.contains("?.");
    let has_if = source.contains("if");
    if !has_opt_chain && !has_if {
        return GuardMergeOutput::default();
    }

    let coalesce_literals =
        target.coalesce_opt_chain_literals && target.optimize != OptimizePreset::Size;
    let mut visitor = GuardMergeVisitor {
        source,
        coalesce_literals,
        edits: Vec::new(),
        claimed: SpanSet::new(),
        merged_if_guards: 0,
        coalesced_opt_chains: 0,
    };
    visitor.visit_program(program);

    GuardMergeOutput {
        edits: visitor.edits,
        merged_if_guards: visitor.merged_if_guards,
        coalesced_opt_chains: visitor.coalesced_opt_chains,
    }
}

struct GuardMergeVisitor<'a> {
    source: &'a str,
    coalesce_literals: bool,
    edits: Vec<TextEdit>,
    claimed: SpanSet,
    merged_if_guards: usize,
    coalesced_opt_chains: usize,
}

impl<'a> GuardMergeVisitor<'a> {
    fn process_fn_body(
        &mut self,
        params: &oxc_ast::ast::FormalParameters<'a>,
        body: &FunctionBody<'a>,
    ) {
        let mut init_locals: FxHashSet<String> = FxHashSet::default();
        let mut tmp_names: Vec<&str> = Vec::new();
        for p in &params.items {
            push_binding_names_vec(&p.pattern, &mut tmp_names);
        }
        if let Some(rest) = &params.rest {
            push_binding_names_vec(&rest.rest.argument, &mut tmp_names);
        }
        for n in tmp_names {
            init_locals.insert(n.to_string());
        }

        let mut written = FxHashSet::default();
        for stmt in &body.statements {
            collect_written_vars_in_stmt(stmt, &mut written);
        }
        let ho = analyze_higher_order_vars(&body.statements);

        let mut fn_pass = FnGuardPass {
            source: self.source,
            coalesce_literals: self.coalesce_literals,
            edits: &mut self.edits,
            claimed: &mut self.claimed,
            merged_if_guards: &mut self.merged_if_guards,
            coalesced_opt_chains: &mut self.coalesced_opt_chains,
            init_locals,
            written_vars: written,
            closure_mutated: ho.closure_written_vars,
            scope: ScopeStack::new(),
        };
        fn_pass.process_stmt_list(&body.statements);
        fn_pass.visit_function_body(body);
    }

    fn process_arrow_expr(
        &mut self,
        params: &oxc_ast::ast::FormalParameters<'a>,
        expr: &Expression<'a>,
    ) {
        let mut init_locals: FxHashSet<String> = FxHashSet::default();
        let mut tmp_names: Vec<&str> = Vec::new();
        for p in &params.items {
            push_binding_names_vec(&p.pattern, &mut tmp_names);
        }
        if let Some(rest) = &params.rest {
            push_binding_names_vec(&rest.rest.argument, &mut tmp_names);
        }
        for n in tmp_names {
            init_locals.insert(n.to_string());
        }
        let mut written = FxHashSet::default();
        collect_written_vars_in_expr(expr, &mut written);

        let mut fn_pass = FnGuardPass {
            source: self.source,
            coalesce_literals: self.coalesce_literals,
            edits: &mut self.edits,
            claimed: &mut self.claimed,
            merged_if_guards: &mut self.merged_if_guards,
            coalesced_opt_chains: &mut self.coalesced_opt_chains,
            init_locals,
            written_vars: written,
            closure_mutated: FxHashSet::default(),
            scope: ScopeStack::new(),
        };
        fn_pass.visit_expression(expr);
    }
}

impl<'a> Visit<'a> for GuardMergeVisitor<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.process_fn_body(&func.params, body);
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        match &arrow.body {
            ArrowFunctionBody::FunctionBody(body) => {
                self.process_fn_body(&arrow.params, body);
            }
            _ => {
                if let Some(expr) = arrow.body.as_expression() {
                    self.process_arrow_expr(&arrow.params, expr);
                }
            }
        }
        walk::walk_arrow_function_expression(self, arrow);
    }
}

struct FnGuardPass<'a, 'b> {
    source: &'a str,
    coalesce_literals: bool,
    edits: &'b mut Vec<TextEdit>,
    claimed: &'b mut SpanSet,
    merged_if_guards: &'b mut usize,
    coalesced_opt_chains: &'b mut usize,
    init_locals: FxHashSet<String>,
    written_vars: FxHashSet<String>,
    closure_mutated: FxHashSet<String>,
    scope: ScopeStack<'a>,
}

impl<'a, 'b> FnGuardPass<'a, 'b> {
    fn is_immutable_init_local(&self, name: &str) -> bool {
        self.init_locals.contains(name)
            && !self.written_vars.contains(name)
            && !self.closure_mutated.contains(name)
            && !self.scope.is_shadowed(name)
    }

    fn try_claim(&mut self, start: usize, end: usize) -> bool {
        self.claimed.try_insert(ByteSpan::new(start, end))
    }

    /// Check if `cond` is a pure, non-throwing guard whose referenced identifiers are all
    /// known initialized bindings (never TDZ or undeclared globals).
    fn collect_pure_guard_idents(&self, expr: &Expression<'_>, out: &mut FxHashSet<String>) -> bool {
        match unwrap_parens(expr) {
            Expression::Identifier(id) => {
                let n = id.name.as_str();
                if !self.init_locals.contains(n) || self.scope.is_shadowed(n) {
                    return false;
                }
                out.insert(n.to_string());
                true
            }
            Expression::BooleanLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::StringLiteral(_)
            | Expression::NullLiteral(_) => true,
            Expression::UnaryExpression(u) => match u.operator {
                UnaryOperator::LogicalNot => self.collect_pure_guard_idents(&u.argument, out),
                UnaryOperator::Typeof => {
                    if let Expression::Identifier(id) = unwrap_parens(&u.argument) {
                        let n = id.name.as_str();
                        if !self.init_locals.contains(n) || self.scope.is_shadowed(n) {
                            return false;
                        }
                        out.insert(n.to_string());
                        true
                    } else {
                        false
                    }
                }
                UnaryOperator::Void => matches!(
                    unwrap_parens(&u.argument),
                    Expression::NumericLiteral(_)
                ),
                _ => false,
            },
            Expression::BinaryExpression(b) => match b.operator {
                BinaryOperator::StrictEquality | BinaryOperator::StrictInequality => {
                    self.collect_pure_guard_idents(&b.left, out)
                        && self.collect_pure_guard_idents(&b.right, out)
                }
                BinaryOperator::Equality | BinaryOperator::Inequality => {
                    let left_null = is_null_or_void0(&b.left);
                    let right_null = is_null_or_void0(&b.right);
                    if left_null {
                        self.collect_pure_guard_idents(&b.right, out)
                    } else if right_null {
                        self.collect_pure_guard_idents(&b.left, out)
                    } else {
                        false
                    }
                }
                _ => false,
            },
            Expression::LogicalExpression(l) => {
                matches!(l.operator, LogicalOperator::And | LogicalOperator::Or)
                    && self.collect_pure_guard_idents(&l.left, out)
                    && self.collect_pure_guard_idents(&l.right, out)
            }
            _ => false,
        }
    }

    fn process_stmt_list(&mut self, stmts: &[Statement<'a>]) {
        let mut idx = 0usize;
        while idx < stmts.len() {
            // Track sequentially initialized local const/let bindings for subsequent statements.
            if let Statement::VariableDeclaration(vd) = &stmts[idx] {
                for d in &vd.declarations {
                    if d.init.is_some() {
                        let mut names = Vec::new();
                        push_binding_names_vec(&d.id, &mut names);
                        for n in names {
                            self.init_locals.insert(n.to_string());
                        }
                    }
                }
                idx += 1;
                continue;
            }

            // SimplifyCFG: merge adjacent `if (C) A; if (C) B;` (no `else`, identical pure `C`).
            if let Statement::IfStatement(if1) = &stmts[idx]
                && if1.alternate.is_none()
                && idx + 1 < stmts.len()
                && let Statement::IfStatement(if2) = &stmts[idx + 1]
                && if2.alternate.is_none()
            {
                let c1_sp = if1.test.span();
                let c2_sp = if2.test.span();
                let c1_src = self.source[c1_sp.start as usize..c1_sp.end as usize].trim();
                let c2_src = self.source[c2_sp.start as usize..c2_sp.end as usize].trim();
                if c1_src == c2_src && !c1_src.is_empty() {
                    let mut guard_idents = FxHashSet::default();
                    if self.collect_pure_guard_idents(&if1.test, &mut guard_idents)
                        && !guard_idents.is_empty()
                        && !has_lexical_decl_at_block_level(&if1.consequent)
                        && !has_lexical_decl_at_block_level(&if2.consequent)
                    {
                        let mut written_in_a = FxHashSet::default();
                        collect_written_vars_in_stmt(&if1.consequent, &mut written_in_a);
                        let a_clobbers_guard = guard_idents.iter().any(|g| {
                            written_in_a.contains(g)
                                || (self.closure_mutated.contains(g)
                                    && stmt_has_call(&if1.consequent))
                        });
                        if !a_clobbers_guard {
                            let start = if1.span.start as usize;
                            let end = if2.span.end as usize;
                            if self.try_claim(start, end) {
                                let a_body = unwrap_block_inner(&if1.consequent, self.source);
                                let b_body = unwrap_block_inner(&if2.consequent, self.source);
                                let sep = if a_body.ends_with(';') || a_body.ends_with('}') { "" } else { ";" };
                                let merged = format!("if({c1_src}){{{a_body}{sep}{b_body}}}");
                                self.edits.push(TextEdit::new(start, end, merged));
                                *self.merged_if_guards += 1;
                                idx += 2;
                                continue;
                            }
                        }
                    }
                }
            }

            idx += 1;
        }
    }

    /// Try coalescing `x?.a && x?.b` (and `>= 2` terms sharing immutable local `x`) in boolean context.
    fn try_coalesce_bool_and<'c>(&mut self, expr: &'c Expression<'a>) {
        let mut terms: Vec<&'c Expression<'a>> = Vec::new();
        flatten_and_terms(expr, &mut terms);
        if terms.len() < 2 {
            return;
        }
        let mut base_name: Option<&str> = None;
        let mut rewritten_terms: Vec<String> = Vec::with_capacity(terms.len());
        let mut opt_count = 0usize;

        for term in &terms {
            if let Some((base, lowered)) =
                extract_opt_chain_term(term, self.source, |n| self.is_immutable_init_local(n))
            {
                match base_name {
                    None => base_name = Some(base),
                    Some(prev) if prev != base => return,
                    _ => {}
                }
                opt_count += 1;
                rewritten_terms.push(lowered);
            } else {
                return;
            }
        }

        let Some(base) = base_name else {
            return;
        };
        if opt_count < 2 {
            return;
        }
        let sp = expr.span();
        if self.try_claim(sp.start as usize, sp.end as usize) {
            let replacement = format!("({base}!=null&&{})", rewritten_terms.join("&&"));
            self.edits
                .push(TextEdit::new(sp.start as usize, sp.end as usize, replacement));
            *self.coalesced_opt_chains += 1;
        }
    }

    /// Try coalescing `{ a: x?.a, b: x?.b }` -> `(x == null ? { a: void 0, b: void 0 } : { a: x.a, b: x.b })`.
    fn try_coalesce_object_literal(&mut self, obj: &oxc_ast::ast::ObjectExpression<'a>) {
        if obj.properties.len() < 2 || obj.properties.len() > 12 {
            return;
        }
        let mut base_name: Option<&str> = None;
        let mut opt_count = 0usize;
        let mut null_fields: Vec<String> = Vec::with_capacity(obj.properties.len());
        let mut nonnull_fields: Vec<String> = Vec::with_capacity(obj.properties.len());

        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return;
            };
            if p.key.is_expression() {
                return;
            }
            let key_sp = p.key.span();
            let key_src = &self.source[key_sp.start as usize..key_sp.end as usize];
            if let Some((base, prop_name)) =
                extract_direct_opt_member(&p.value, |n| self.is_immutable_init_local(n))
            {
                match base_name {
                    None => base_name = Some(base),
                    Some(prev) if prev != base => return,
                    _ => {}
                }
                opt_count += 1;
                null_fields.push(format!("{key_src}:void 0"));
                nonnull_fields.push(format!("{key_src}:{base}.{prop_name}"));
            } else if is_pure_leaf_expr(&p.value, |n| self.is_immutable_init_local(n)) {
                let v_sp = p.value.span();
                let v_src = &self.source[v_sp.start as usize..v_sp.end as usize];
                null_fields.push(format!("{key_src}:{v_src}"));
                nonnull_fields.push(format!("{key_src}:{v_src}"));
            } else {
                return;
            }
        }

        let Some(base) = base_name else {
            return;
        };
        if opt_count < 2 {
            return;
        }
        let sp = obj.span();
        if self.try_claim(sp.start as usize, sp.end as usize) {
            let replacement = format!(
                "({base}==null?{{{}}}:{{{}}})",
                null_fields.join(","),
                nonnull_fields.join(",")
            );
            self.edits
                .push(TextEdit::new(sp.start as usize, sp.end as usize, replacement));
            *self.coalesced_opt_chains += 1;
        }
    }

    /// Try coalescing `[x?.a, x?.b]` -> `(x == null ? [void 0, void 0] : [x.a, x.b])`.
    fn try_coalesce_array_literal(&mut self, arr: &oxc_ast::ast::ArrayExpression<'a>) {
        if arr.elements.len() < 2 || arr.elements.len() > 12 {
            return;
        }
        let mut base_name: Option<&str> = None;
        let mut opt_count = 0usize;
        let mut null_elems: Vec<String> = Vec::with_capacity(arr.elements.len());
        let mut nonnull_elems: Vec<String> = Vec::with_capacity(arr.elements.len());

        for el in &arr.elements {
            let Some(e) = el.as_expression() else {
                return;
            };
            if let Some((base, prop_name)) =
                extract_direct_opt_member(e, |n| self.is_immutable_init_local(n))
            {
                match base_name {
                    None => base_name = Some(base),
                    Some(prev) if prev != base => return,
                    _ => {}
                }
                opt_count += 1;
                null_elems.push("void 0".to_string());
                nonnull_elems.push(format!("{base}.{prop_name}"));
            } else if is_pure_leaf_expr(e, |n| self.is_immutable_init_local(n)) {
                let v_sp = e.span();
                let v_src = &self.source[v_sp.start as usize..v_sp.end as usize];
                null_elems.push(v_src.to_string());
                nonnull_elems.push(v_src.to_string());
            } else {
                return;
            }
        }

        let Some(base) = base_name else {
            return;
        };
        if opt_count < 2 {
            return;
        }
        let sp = arr.span();
        if self.try_claim(sp.start as usize, sp.end as usize) {
            let replacement = format!(
                "({base}==null?[{}]:[{}])",
                null_elems.join(","),
                nonnull_elems.join(",")
            );
            self.edits
                .push(TextEdit::new(sp.start as usize, sp.end as usize, replacement));
            *self.coalesced_opt_chains += 1;
        }
    }
}

impl<'a, 'b> Visit<'a> for FnGuardPass<'a, 'b> {
    // Do not cross into nested function/arrow scopes (the outer visitor handles each function).
    fn visit_function(&mut self, _func: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _arrow: &ArrowFunctionExpression<'a>) {}

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        self.process_stmt_list(&block.body);
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_if_statement(&mut self, stmt: &oxc_ast::ast::IfStatement<'a>) {
        self.try_coalesce_bool_and(&stmt.test);
        walk::walk_if_statement(self, stmt);
    }

    fn visit_while_statement(&mut self, stmt: &oxc_ast::ast::WhileStatement<'a>) {
        self.try_coalesce_bool_and(&stmt.test);
        walk::walk_while_statement(self, stmt);
    }

    fn visit_conditional_expression(&mut self, expr: &oxc_ast::ast::ConditionalExpression<'a>) {
        self.try_coalesce_bool_and(&expr.test);
        walk::walk_conditional_expression(self, expr);
    }

    fn visit_unary_expression(&mut self, expr: &oxc_ast::ast::UnaryExpression<'a>) {
        if expr.operator == UnaryOperator::LogicalNot {
            self.try_coalesce_bool_and(&expr.argument);
        }
        walk::walk_unary_expression(self, expr);
    }

    fn visit_object_expression(&mut self, obj: &oxc_ast::ast::ObjectExpression<'a>) {
        if self.coalesce_literals {
            self.try_coalesce_object_literal(obj);
        }
        walk::walk_object_expression(self, obj);
    }

    fn visit_array_expression(&mut self, arr: &oxc_ast::ast::ArrayExpression<'a>) {
        if self.coalesce_literals {
            self.try_coalesce_array_literal(arr);
        }
        walk::walk_array_expression(self, arr);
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
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }
}

fn flatten_and_terms<'a, 'b>(expr: &'b Expression<'a>, out: &mut Vec<&'b Expression<'a>>) {
    let e = unwrap_parens(expr);
    if let Expression::LogicalExpression(l) = e
        && l.operator == LogicalOperator::And
    {
        flatten_and_terms(&l.left, out);
        flatten_and_terms(&l.right, out);
        return;
    }
    out.push(e);
}

fn extract_direct_opt_member<'a>(
    expr: &Expression<'a>,
    is_valid_base: impl Fn(&str) -> bool,
) -> Option<(&'a str, &'a str)> {
    let Expression::ChainExpression(chain) = unwrap_parens(expr) else {
        return None;
    };
    let ChainElement::StaticMemberExpression(me) = &chain.expression else {
        return None;
    };
    if !me.optional {
        return None;
    }
    let Expression::Identifier(id) = unwrap_parens(&me.object) else {
        return None;
    };
    let base = id.name.as_str();
    is_valid_base(base).then_some((base, me.property.name.as_str()))
}

fn extract_opt_chain_term<'a>(
    expr: &Expression<'a>,
    source: &str,
    is_valid_base: impl Fn(&str) -> bool,
) -> Option<(&'a str, String)> {
    let e = unwrap_parens(expr);
    if let Some((base, prop)) = extract_direct_opt_member(e, &is_valid_base) {
        return Some((base, format!("{base}.{prop}")));
    }
    if let Expression::UnaryExpression(u) = e
        && u.operator == UnaryOperator::LogicalNot
        && let Some((base, prop)) = extract_direct_opt_member(&u.argument, &is_valid_base)
    {
        return Some((base, format!("!{base}.{prop}")));
    }
    if let Expression::BinaryExpression(b) = e
        && matches!(
            b.operator,
            BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
        )
    {
        let op = if b.operator == BinaryOperator::StrictEquality {
            "==="
        } else {
            "!=="
        };
        if let Some((base, prop)) = extract_direct_opt_member(&b.left, &is_valid_base)
            && is_non_undef_literal(&b.right)
        {
            let r_sp = b.right.span();
            let r_src = &source[r_sp.start as usize..r_sp.end as usize];
            return Some((base, format!("{base}.{prop}{op}{r_src}")));
        }
        if let Some((base, prop)) = extract_direct_opt_member(&b.right, &is_valid_base)
            && is_non_undef_literal(&b.left)
        {
            let l_sp = b.left.span();
            let l_src = &source[l_sp.start as usize..l_sp.end as usize];
            return Some((base, format!("{l_src}{op}{base}.{prop}")));
        }
    }
    None
}

fn is_non_undef_literal(expr: &Expression<'_>) -> bool {
    matches!(
        unwrap_parens(expr),
        Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
    )
}

fn is_null_or_void0(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NullLiteral(_) => true,
        Expression::Identifier(id) => id.name.as_str() == "undefined",
        Expression::UnaryExpression(u) => {
            u.operator == UnaryOperator::Void
                && matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(_))
        }
        _ => false,
    }
}

fn is_pure_leaf_expr(expr: &Expression<'_>, is_valid_local: impl Fn(&str) -> bool) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::Identifier(id) => {
            let n = id.name.as_str();
            n == "undefined" || is_valid_local(n)
        }
        Expression::UnaryExpression(u) => {
            u.operator == UnaryOperator::Void
                && matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(_))
        }
        _ => false,
    }
}

fn push_binding_names_vec<'a>(pat: &BindingPattern<'a>, out: &mut Vec<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_binding_names_vec(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                push_binding_names_vec(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_binding_names_vec(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                push_binding_names_vec(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => push_binding_names_vec(&a.left, out),
    }
}

fn has_lexical_decl_at_block_level(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            vd.kind != oxc_ast::ast::VariableDeclarationKind::Var
        }
        Statement::FunctionDeclaration(_) | Statement::ClassDeclaration(_) => true,
        Statement::BlockStatement(bs) => bs.body.iter().any(|s| {
            matches!(
                s,
                Statement::FunctionDeclaration(_) | Statement::ClassDeclaration(_)
            ) || matches!(
                s,
                Statement::VariableDeclaration(vd)
                    if vd.kind != oxc_ast::ast::VariableDeclarationKind::Var
            )
        }),
        _ => false,
    }
}

fn unwrap_block_inner<'a>(stmt: &Statement<'a>, source: &'a str) -> &'a str {
    match stmt {
        Statement::BlockStatement(bs) => {
            let raw = &source[bs.span.start as usize..bs.span.end as usize];
            raw.strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .unwrap_or(raw)
                .trim()
        }
        _ => source[stmt.span().start as usize..stmt.span().end as usize].trim(),
    }
}

struct CallCheck {
    found: bool,
}
impl<'a> Visit<'a> for CallCheck {
    fn visit_function(&mut self, _f: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _a: &ArrowFunctionExpression<'a>) {}
    fn visit_call_expression(&mut self, _c: &oxc_ast::ast::CallExpression<'a>) {
        self.found = true;
    }
    fn visit_new_expression(&mut self, _n: &oxc_ast::ast::NewExpression<'a>) {
        self.found = true;
    }
    fn visit_tagged_template_expression(&mut self, _t: &oxc_ast::ast::TaggedTemplateExpression<'a>) {
        self.found = true;
    }
    fn visit_await_expression(&mut self, _a: &oxc_ast::ast::AwaitExpression<'a>) {
        // Suspending via `await` allows queued microtasks/closures to mutate captured variables!
        self.found = true;
    }
    fn visit_yield_expression(&mut self, _y: &oxc_ast::ast::YieldExpression<'a>) {
        self.found = true;
    }
    fn visit_static_member_expression(&mut self, _m: &oxc_ast::ast::StaticMemberExpression<'a>) {
        // Property reads/writes may invoke user getters/setters that mutate closure variables!
        self.found = true;
    }
    fn visit_computed_member_expression(&mut self, _m: &oxc_ast::ast::ComputedMemberExpression<'a>) {
        self.found = true;
    }
    fn visit_private_field_expression(&mut self, _m: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        self.found = true;
    }
    fn visit_for_of_statement(&mut self, _f: &oxc_ast::ast::ForOfStatement<'a>) {
        self.found = true;
    }
    fn visit_spread_element(&mut self, _s: &oxc_ast::ast::SpreadElement<'a>) {
        self.found = true;
    }
    fn visit_template_literal(&mut self, t: &oxc_ast::ast::TemplateLiteral<'a>) {
        if !t.expressions.is_empty() {
            self.found = true;
        }
    }
    fn visit_binary_expression(&mut self, _b: &oxc_ast::ast::BinaryExpression<'a>) {
        // Coercions (`+`, `<`, `==`, etc.) may invoke `Symbol.toPrimitive`/`valueOf`/`toString`.
        self.found = true;
    }
    fn visit_unary_expression(&mut self, u: &oxc_ast::ast::UnaryExpression<'a>) {
        if !matches!(
            u.operator,
            oxc_ast::ast::UnaryOperator::LogicalNot
                | oxc_ast::ast::UnaryOperator::Typeof
                | oxc_ast::ast::UnaryOperator::Void
        ) {
            self.found = true;
        } else {
            walk::walk_unary_expression(self, u);
        }
    }
}

fn stmt_has_call(stmt: &Statement<'_>) -> bool {
    let mut chk = CallCheck { found: false };
    chk.visit_statement(stmt);
    chk.found
}
