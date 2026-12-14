use alloyc_mir::{
    analyze_higher_order_vars, pick_safe_prefix, push_stmt_decl_names, unwrap_parens, ByteSpan,
    ScopeStack, SpanSet, TextEdit,
};
use oxc_ast::ast::{
    AssignmentOperator, AssignmentTarget, BinaryOperator, BindingPattern, BlockStatement,
    Expression, Function, Program, Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};

#[derive(Debug, Default)]
pub struct StringBuildOutput {
    pub edits: Vec<TextEdit>,
    pub rewritten_loops: usize,
}

/// Track 3 P0: `ConsString` / `JSRopeString` Loop-to-Join Pass (-73%..-86% retained heap,
/// -25%..-37% OS RSS, 1.23x-2.29x CPU across all 4 engines; 329 sites in Excalidraw + shadcn).
///
/// Rewrites:
/// ```js
/// let s = "";
/// for (...) {
///   ...
///   s += chunk;
/// }
/// ```
/// into:
/// ```js
/// const __ak_sb0 = [];
/// for (...) {
///   ...
///   __ak_sb0.push(chunk); // or "" + (chunk) unless statically proven string!
/// }
/// let s = __ak_sb0.join("");
/// ```
///
/// Soundness invariants:
/// 1. `let s = <string_lit_or_template>` immediately precedes the loop in the same statement list.
/// 2. `s` is write-only via statement-position `s += rhs;` inside the loop (never read in `rhs`,
///    never read in loop header/body, never captured by closures).
/// 3. Exception safety: skipped when `try_depth > 0` so an exception mid-loop cannot leave `s`
///    uninitialized for a `catch`/`finally` handler.
/// 4. Exact ECMA-262 `ToString` coercion: `[null, undefined].join("") === ""` differs from
///    `"" + null + undefined === "nullundefined"`, so non-proven-string `rhs` is wrapped as
///    `"" + (rhs)` (preserving `null`, `undefined`, object `toString`/`valueOf`, and `Symbol`
///    `TypeError`).
pub fn run_string_build_pass(program: &Program<'_>, source: &str) -> StringBuildOutput {
    if !source.contains("+=") {
        return StringBuildOutput::default();
    }
    let prefix = pick_safe_prefix(source, "__ak_sb");
    let mut visitor = StringBuildVisitor {
        source,
        prefix,
        uid: 0,
        try_depth: 0,
        edits: Vec::new(),
        claimed: SpanSet::new(),
        rewritten_loops: 0,
    };
    visitor.visit_program(program);
    StringBuildOutput {
        edits: visitor.edits,
        rewritten_loops: visitor.rewritten_loops,
    }
}

struct StringBuildVisitor<'a> {
    source: &'a str,
    prefix: String,
    uid: usize,
    try_depth: usize,
    edits: Vec<TextEdit>,
    claimed: SpanSet,
    rewritten_loops: usize,
}

impl<'a> StringBuildVisitor<'a> {
    fn try_claim(&mut self, start: usize, end: usize) -> bool {
        self.claimed.try_insert(ByteSpan::new(start, end))
    }

    fn scan_stmt_list(&mut self, stmts: &[Statement<'a>]) {
        if self.try_depth > 0 || stmts.len() < 2 || stmts.len() > 256 {
            return;
        }
        let ho = analyze_higher_order_vars(stmts);
        if ho.has_dynamic_scope {
            return;
        }

        let mut i = 0;
        while i + 1 < stmts.len() {
            if let Some((var_name, decl_span, init_empty, init_src)) =
                match_string_let_decl(&stmts[i], self.source)
                && !ho.closure_written_vars.contains(var_name)
                && is_supported_loop(&stmts[i + 1])
                && !has_small_const_trip_count(&stmts[i + 1])
            {
                let loop_stmt = &stmts[i + 1];
                // Must not be referenced before declaration (e.g. captured by an earlier closure)
                // and must actually be read after the loop (otherwise dead).
                let used_before = stmts[..i]
                    .iter()
                    .any(|s| stmt_mentions_ident(s, var_name));
                let used_after = stmts[i + 2..]
                    .iter()
                    .any(|s| stmt_mentions_ident(s, var_name));
                if !used_before && used_after {
                    let mut scan = LoopAppendScanner {
                        target: var_name,
                        scope: ScopeStack::new(),
                        in_nested_fn: 0,
                        safe: true,
                        appends: Vec::new(),
                    };
                    scan.scan_loop(loop_stmt);
                    if scan.safe && !scan.appends.is_empty() {
                        let loop_span = loop_stmt.span();
                        let combined_start = decl_span.start as usize;
                        let combined_end = loop_span.end as usize;
                        if self.try_claim(combined_start, combined_end) {
                            let arr_var = format!("{}{}", self.prefix, self.uid);
                            self.uid += 1;
                            let init_arr = if init_empty {
                                format!("const {arr_var}=[];")
                            } else {
                                format!("const {arr_var}=[{init_src}];")
                            };
                            self.edits.push(TextEdit::new(
                                decl_span.start as usize,
                                decl_span.end as usize,
                                init_arr,
                            ));
                            for (stmt_span, rhs_span, proven_str) in scan.appends {
                                let rhs_src = &self.source
                                    [rhs_span.start as usize..rhs_span.end as usize];
                                let push_call = if proven_str {
                                    format!("{arr_var}.push({rhs_src});")
                                } else {
                                    format!("{arr_var}.push(\"\"+({rhs_src}));")
                                };
                                self.edits.push(TextEdit::new(
                                    stmt_span.start as usize,
                                    stmt_span.end as usize,
                                    push_call,
                                ));
                            }
                            self.edits.push(TextEdit::insert(
                                loop_span.end as usize,
                                format!("let {var_name}={arr_var}.join(\"\");"),
                            ));
                            self.rewritten_loops += 1;
                            i += 2;
                            continue;
                        }
                    }
                }
            }
            i += 1;
        }
    }
}

impl<'a> Visit<'a> for StringBuildVisitor<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let saved_try = self.try_depth;
        self.try_depth = 0;
        if let Some(body) = &func.body {
            self.scan_stmt_list(&body.statements);
        }
        walk::walk_function(self, func, flags);
        self.try_depth = saved_try;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let saved_try = self.try_depth;
        self.try_depth = 0;
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &arrow.body {
            self.scan_stmt_list(&body.statements);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.try_depth = saved_try;
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        self.scan_stmt_list(&block.body);
        walk::walk_block_statement(self, block);
    }

    fn visit_try_statement(&mut self, stmt: &oxc_ast::ast::TryStatement<'a>) {
        self.try_depth += 1;
        self.visit_block_statement(&stmt.block);
        self.try_depth -= 1;
        if let Some(handler) = &stmt.handler {
            self.visit_catch_clause(handler);
        }
        if let Some(finalizer) = &stmt.finalizer {
            self.visit_block_statement(finalizer);
        }
    }
}

fn match_string_let_decl<'a>(
    stmt: &Statement<'a>,
    source: &'a str,
) -> Option<(&'a str, Span, bool, &'a str)> {
    let Statement::VariableDeclaration(vd) = stmt else {
        return None;
    };
    if vd.kind != VariableDeclarationKind::Let || vd.declarations.len() != 1 {
        return None;
    }
    let decl = &vd.declarations[0];
    let BindingPattern::BindingIdentifier(id) = &decl.id else {
        return None;
    };
    let init = unwrap_parens(decl.init.as_ref()?);
    match init {
        Expression::StringLiteral(sl) => Some((
            id.name.as_str(),
            vd.span,
            sl.value.is_empty(),
            &source[init.span().start as usize..init.span().end as usize],
        )),
        Expression::TemplateLiteral(tl) if tl.expressions.is_empty() => Some((
            id.name.as_str(),
            vd.span,
            tl.quasis.iter().all(|q| q.value.raw.is_empty()),
            &source[init.span().start as usize..init.span().end as usize],
        )),
        _ => None,
    }
}

/// Audit #17 R2: For small constant trip counts (`<= 256`), V8 ConsString and JSC
/// JSRopeString beat `[].push + .join("")` by 2.7x-3.2x because they avoid array allocation
/// and polymorphic pushes. Only lower loops with dynamic or large (`> 256`) trip counts.
fn has_small_const_trip_count(stmt: &Statement<'_>) -> bool {
    let Statement::ForStatement(f) = stmt else {
        return false;
    };
    let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &f.init else {
        return false;
    };
    if vd.declarations.len() != 1 {
        return false;
    }
    let decl = &vd.declarations[0];
    let BindingPattern::BindingIdentifier(idx_id) = &decl.id else {
        return false;
    };
    let Some(Expression::NumericLiteral(start_num)) = decl.init.as_ref().map(unwrap_parens) else {
        return false;
    };
    if !start_num.value.is_finite() || start_num.value < 0.0 || start_num.value.fract() != 0.0 {
        return false;
    }
    let Some(Expression::BinaryExpression(test)) = f.test.as_ref().map(unwrap_parens) else {
        return false;
    };
    let inclusive = match test.operator {
        BinaryOperator::LessThan => false,
        BinaryOperator::LessEqualThan => true,
        _ => return false,
    };
    let Expression::Identifier(lhs_id) = unwrap_parens(&test.left) else {
        return false;
    };
    if lhs_id.name.as_str() != idx_id.name.as_str() {
        return false;
    }
    let Expression::NumericLiteral(end_num) = unwrap_parens(&test.right) else {
        return false;
    };
    if !end_num.value.is_finite() || end_num.value.fract() != 0.0 {
        return false;
    }
    let Some(upd) = f.update.as_ref().map(unwrap_parens) else {
        return false;
    };
    let step_is_one = match upd {
        Expression::UpdateExpression(u) => {
            u.operator == oxc_ast::ast::UpdateOperator::Increment
                && matches!(
                    &u.argument,
                    oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id)
                        if id.name.as_str() == idx_id.name.as_str()
                )
        }
        _ => false,
    };
    if !step_is_one {
        return false;
    }
    let trips = if inclusive {
        (end_num.value - start_num.value) + 1.0
    } else {
        end_num.value - start_num.value
    };
    (0.0..=256.0).contains(&trips)
}

fn is_supported_loop(stmt: &Statement<'_>) -> bool {
    matches!(
        stmt,
        Statement::ForStatement(_)
            | Statement::ForOfStatement(_)
            | Statement::ForInStatement(_)
            | Statement::WhileStatement(_)
    )
}

fn is_proven_string_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => true,
        Expression::BinaryExpression(bin) if bin.operator == BinaryOperator::Addition => {
            is_proven_string_expr(&bin.left) || is_proven_string_expr(&bin.right)
        }
        _ => false,
    }
}

struct LoopAppendScanner<'a> {
    target: &'a str,
    scope: ScopeStack<'a>,
    in_nested_fn: usize,
    safe: bool,
    appends: Vec<(Span, Span, bool)>,
}

impl<'a> LoopAppendScanner<'a> {
    fn scan_loop(&mut self, stmt: &Statement<'a>) {
        match stmt {
            Statement::ForStatement(f) => {
                let mark = self.scope.mark();
                if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &f.init {
                    for d in &vd.declarations {
                        alloyc_mir::push_binding_names(&d.id, &mut self.scope);
                    }
                    if self.scope.is_shadowed(self.target) {
                        self.safe = false;
                        return;
                    }
                }
                if let Some(init) = &f.init {
                    self.visit_for_statement_init(init);
                }
                if let Some(test) = &f.test {
                    self.visit_expression(test);
                }
                if let Some(update) = &f.update {
                    self.visit_expression(update);
                }
                self.visit_statement(&f.body);
                self.scope.pop_to(mark);
            }
            Statement::ForOfStatement(f) => {
                let mark = self.scope.mark();
                if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
                    for d in &vd.declarations {
                        alloyc_mir::push_binding_names(&d.id, &mut self.scope);
                    }
                    if self.scope.is_shadowed(self.target) {
                        self.safe = false;
                        return;
                    }
                }
                self.visit_expression(&f.right);
                self.visit_statement(&f.body);
                self.scope.pop_to(mark);
            }
            Statement::ForInStatement(f) => {
                let mark = self.scope.mark();
                if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
                    for d in &vd.declarations {
                        alloyc_mir::push_binding_names(&d.id, &mut self.scope);
                    }
                    if self.scope.is_shadowed(self.target) {
                        self.safe = false;
                        return;
                    }
                }
                self.visit_expression(&f.right);
                self.visit_statement(&f.body);
                self.scope.pop_to(mark);
            }
            Statement::WhileStatement(w) => {
                self.visit_expression(&w.test);
                self.visit_statement(&w.body);
            }
            _ => {
                self.safe = false;
            }
        }
    }
}

impl<'a> Visit<'a> for LoopAppendScanner<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.in_nested_fn += 1;
        walk::walk_function(self, func, flags);
        self.in_nested_fn -= 1;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        self.in_nested_fn += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.in_nested_fn -= 1;
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_expression_statement(&mut self, stmt: &oxc_ast::ast::ExpressionStatement<'a>) {
        if self.in_nested_fn == 0
            && !self.scope.is_shadowed(self.target)
            && let Expression::AssignmentExpression(assign) = unwrap_parens(&stmt.expression)
            && assign.operator == AssignmentOperator::Addition
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left
            && id.name.as_str() == self.target
        {
            // Check that `rhs` does NOT mention `target`!
            self.visit_expression(&assign.right);
            if self.safe {
                self.appends.push((
                    stmt.span,
                    assign.right.span(),
                    is_proven_string_expr(&assign.right),
                ));
            }
            return;
        }
        walk::walk_expression_statement(self, stmt);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.target && !self.scope.is_shadowed(self.target) {
            self.safe = false;
        }
    }

    fn visit_assignment_expression(&mut self, assign: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left
            && id.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
        {
            self.safe = false;
            return;
        }
        walk::walk_assignment_expression(self, assign);
    }

    fn visit_update_expression(&mut self, upd: &oxc_ast::ast::UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &upd.argument
            && id.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
        {
            self.safe = false;
            return;
        }
        walk::walk_update_expression(self, upd);
    }
}

fn stmt_mentions_ident<'a>(stmt: &Statement<'a>, name: &'a str) -> bool {
    struct Finder<'a> {
        name: &'a str,
        found: bool,
    }
    impl<'a> Visit<'a> for Finder<'a> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name.as_str() == self.name {
                self.found = true;
            }
        }
    }
    let mut f = Finder { name, found: false };
    f.visit_statement(stmt);
    f.found
}
