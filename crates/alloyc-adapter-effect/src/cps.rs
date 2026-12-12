//! Tier-2 CPS Generator Erasure for Effect v4 `Effect.gen` and `Effect.fnUntraced`.
//!
//! When a standalone `Effect.gen` or `Effect.fnUntraced` yields arbitrary external Effects
//! (services, imported functions, async I/O, fibers, etc.) so it cannot erase the Effect
//! runtime completely, we erase the JS generator (`function*`), `IteratorImpl`, and
//! per-`yield*` `{ value, done }` allocations by compiling straight-line + guard-clause
//! generator bodies directly into Effect's native `suspend` / `flatMap` / `map` / `asVoid`
//! combinators.
//!
//! Soundness invariants (formally verified in `specs/cps_generator_erasure.spock`):
//! - Always wraps the outermost body in `Effect.suspend(() => ...)` for lazy re-evaluation.
//! - Early `return` inside an `if` branch short-circuits the join continuation completely.
//! - Never transforms blocks containing `this`, `arguments`, non-delegating `yield`,
//!   or `yield*` inside loops / `try` / `switch`.
//! - Preserves `let` mutability by binding `let x = __ak_cvN;` inside the continuation.
//! - Tail `return yield* e` emits `return (e);` with zero extra continuation frame.

use oxc_ast::ast::{Expression, Statement, VariableDeclarationKind};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;

fn unwrap_parens<'b, 'a>(mut expr: &'b Expression<'a>) -> &'b Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

struct SameFnScanner {
    found_yield: bool,
    found_return: bool,
    found_forbidden: bool,
    arrow_depth: usize,
}

impl SameFnScanner {
    fn scan_stmts(stmts: &[Statement<'_>]) -> Self {
        let mut s = Self {
            found_yield: false,
            found_return: false,
            found_forbidden: false,
            arrow_depth: 0,
        };
        for stmt in stmts {
            s.visit_statement(stmt);
        }
        s
    }

    fn scan_stmt(stmt: &Statement<'_>) -> Self {
        let mut s = Self {
            found_yield: false,
            found_return: false,
            found_forbidden: false,
            arrow_depth: 0,
        };
        s.visit_statement(stmt);
        s
    }

    fn scan_expr(expr: &Expression<'_>) -> Self {
        let mut s = Self {
            found_yield: false,
            found_return: false,
            found_forbidden: false,
            arrow_depth: 0,
        };
        s.visit_expression(expr);
        s
    }
}

impl<'a> Visit<'a> for SameFnScanner {
    fn visit_function(
        &mut self,
        _func: &oxc_ast::ast::Function<'a>,
        _flags: oxc_syntax::scope::ScopeFlags,
    ) {
        // Do not cross nested non-arrow function boundaries (they bind their own `this`/`arguments`).
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        // Formal Audit #12 R12-20: Arrow functions inherit lexical `this`, `arguments`, and
        // `new.target` from the enclosing generator function*, so we MUST descend into them
        // while keeping `return` scoped to the arrow (`arrow_depth > 0`).
        self.arrow_depth += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.arrow_depth -= 1;
    }

    fn visit_yield_expression(&mut self, y: &oxc_ast::ast::YieldExpression<'a>) {
        if self.arrow_depth == 0 {
            self.found_yield = true;
            if !y.delegate {
                self.found_forbidden = true;
            }
        }
        walk::walk_yield_expression(self, y);
    }

    fn visit_return_statement(&mut self, r: &oxc_ast::ast::ReturnStatement<'a>) {
        if self.arrow_depth == 0 {
            self.found_return = true;
        }
        walk::walk_return_statement(self, r);
    }

    fn visit_this_expression(&mut self, _t: &oxc_ast::ast::ThisExpression) {
        self.found_forbidden = true;
    }

    fn visit_super(&mut self, _s: &oxc_ast::ast::Super) {
        self.found_forbidden = true;
    }

    fn visit_new_target(&mut self, _nt: &oxc_ast::ast::NewTarget) {
        self.found_forbidden = true;
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == "arguments" {
            self.found_forbidden = true;
        }
    }
}

fn has_yield_stmt(stmt: &Statement<'_>) -> bool {
    SameFnScanner::scan_stmt(stmt).found_yield
}

fn has_yield_expr(expr: &Expression<'_>) -> bool {
    SameFnScanner::scan_expr(expr).found_yield
}

fn has_return_stmt(stmt: &Statement<'_>) -> bool {
    SameFnScanner::scan_stmt(stmt).found_return
}

fn is_pure_tail(stmts: &[Statement<'_>]) -> bool {
    stmts.iter().all(|s| !has_yield_stmt(s))
}

/// True if every exit path from `stmts` returns or throws.
fn definitely_terminates(stmts: &[Statement<'_>]) -> bool {
    let Some(last) = stmts.last() else {
        return false;
    };
    match last {
        Statement::ReturnStatement(_) | Statement::ThrowStatement(_) => true,
        Statement::BlockStatement(b) => definitely_terminates(&b.body),
        Statement::IfStatement(ifs) => {
            let Some(alt) = &ifs.alternate else {
                return false;
            };
            let then_stmts = stmt_slice(&ifs.consequent);
            let else_stmts = stmt_slice(alt);
            definitely_terminates(then_stmts) && definitely_terminates(else_stmts)
        }
        _ => false,
    }
}

fn stmt_slice<'b, 'a>(stmt: &'b Statement<'a>) -> &'b [Statement<'a>] {
    match stmt {
        Statement::BlockStatement(b) => &b.body,
        other => std::slice::from_ref(other),
    }
}

struct CpsEmitter<'a> {
    source: &'a str,
    effect_ns: &'a str,
    counter: usize,
}

impl<'a> CpsEmitter<'a> {
    fn fresh(&mut self, prefix: &str) -> String {
        let id = self.counter;
        self.counter += 1;
        format!("__ak_c{prefix}{id}")
    }

    fn slice_span(&self, span: oxc_span::Span) -> &'a str {
        &self.source[span.start as usize..span.end as usize]
    }

    fn emit_stmts<'b>(
        &mut self,
        stmts: &'b [Statement<'a>],
        start_idx: usize,
        fallthrough: &str,
    ) -> Option<String> {
        let mut lines = Vec::new();
        let void_expr = format!("{}.void", self.effect_ns);

        for i in start_idx..stmts.len() {
            let stmt = &stmts[i];
            let is_last = i + 1 == stmts.len();
            let rest = &stmts[i + 1..];

            match stmt {
                Statement::ReturnStatement(ret) => {
                    lines.push(self.emit_return_stmt(ret)?);
                    return Some(lines.join("\n"));
                }
                Statement::VariableDeclaration(vd) => {
                    if !has_yield_stmt(stmt) {
                        lines.push(self.slice_span(stmt.span()).to_string());
                        continue;
                    }
                    let cont = self.emit_var_yield(vd, rest, fallthrough, &void_expr)?;
                    lines.push(cont);
                    return Some(lines.join("\n"));
                }
                Statement::ExpressionStatement(es) => {
                    if !has_yield_stmt(stmt) {
                        lines.push(self.slice_span(stmt.span()).to_string());
                        continue;
                    }
                    let cont =
                        self.emit_expr_yield(&es.expression, rest, fallthrough, &void_expr)?;
                    lines.push(cont);
                    return Some(lines.join("\n"));
                }
                Statement::IfStatement(ifs) => {
                    if let Some(done) =
                        self.emit_if_stmt(ifs, is_last, rest, fallthrough, &mut lines)?
                    {
                        lines.push(done);
                        return Some(lines.join("\n"));
                    }
                }
                _ => {
                    if has_yield_stmt(stmt) || has_return_stmt(stmt) {
                        return None;
                    }
                    lines.push(self.slice_span(stmt.span()).to_string());
                }
            }
        }

        lines.push(format!("return {fallthrough};"));
        Some(lines.join("\n"))
    }

    fn emit_return_stmt<'b>(&mut self, ret: &'b oxc_ast::ast::ReturnStatement<'a>) -> Option<String> {
        let Some(arg) = &ret.argument else {
            return Some(format!("return {}.void;", self.effect_ns));
        };
        let u = unwrap_parens(arg);
        if let Expression::YieldExpression(y) = u {
            let inner = y.argument.as_ref()?;
            if !y.delegate || has_yield_expr(inner) {
                return None;
            }
            return Some(format!("return ({});", self.slice_span(inner.span())));
        }
        // Minified esbuild sequence return: `return yield* e1, val;`
        if let Expression::SequenceExpression(seq) = u {
            return self.emit_seq_return(&seq.expressions);
        }
        if has_yield_expr(u) {
            return None;
        }
        Some(format!(
            "return {}.succeed({});",
            self.effect_ns,
            self.slice_span(u.span())
        ))
    }

    fn emit_seq_return<'b>(&mut self, exprs: &'b [Expression<'a>]) -> Option<String> {
        if exprs.is_empty() {
            return Some(format!("return {}.void;", self.effect_ns));
        }
        let mut lines = Vec::new();
        for i in 0..exprs.len() {
            let cur = unwrap_parens(&exprs[i]);
            let is_last = i + 1 == exprs.len();
            if is_last {
                if let Expression::YieldExpression(y) = cur {
                    let inner = y.argument.as_ref()?;
                    if !y.delegate || has_yield_expr(inner) {
                        return None;
                    }
                    lines.push(format!("return ({});", self.slice_span(inner.span())));
                } else if has_yield_expr(cur) {
                    return None;
                } else {
                    lines.push(format!(
                        "return {}.succeed({});",
                        self.effect_ns,
                        self.slice_span(cur.span())
                    ));
                }
                return Some(lines.join("\n"));
            }
            if !has_yield_expr(cur) {
                lines.push(format!("{};", self.slice_span(cur.span())));
                continue;
            }
            let Expression::YieldExpression(y) = cur else {
                return None;
            };
            let inner = y.argument.as_ref()?;
            if !y.delegate || has_yield_expr(inner) {
                return None;
            }
            let tail = self.emit_seq_return(&exprs[i + 1..])?;
            lines.push(format!(
                "return {}.flatMap({}, () => {{\n{tail}\n}});",
                self.effect_ns,
                self.slice_span(inner.span())
            ));
            return Some(lines.join("\n"));
        }
        None
    }

    fn emit_var_yield<'b>(
        &mut self,
        vd: &'b oxc_ast::ast::VariableDeclaration<'a>,
        rest: &'b [Statement<'a>],
        fallthrough: &str,
        void_expr: &str,
    ) -> Option<String> {
        let is_let = vd.kind == VariableDeclarationKind::Let;
        let is_const = vd.kind == VariableDeclarationKind::Const;
        if !is_const && !is_let {
            return None;
        }
        self.emit_var_decls(&vd.declarations, is_let, rest, fallthrough, void_expr)
    }

    fn emit_var_decls<'b>(
        &mut self,
        decls: &'b [oxc_ast::ast::VariableDeclarator<'a>],
        is_let: bool,
        rest: &'b [Statement<'a>],
        fallthrough: &str,
        void_expr: &str,
    ) -> Option<String> {
        let kw = if is_let { "let" } else { "const" };
        let mut prefix_lines = Vec::new();

        for (di, decl) in decls.iter().enumerate() {
            let Some(init) = &decl.init else {
                prefix_lines.push(format!("{kw} {};", self.slice_span(decl.id.span())));
                continue;
            };
            if !has_yield_expr(init) {
                prefix_lines.push(format!(
                    "{kw} {} = {};",
                    self.slice_span(decl.id.span()),
                    self.slice_span(init.span())
                ));
                continue;
            }
            let Expression::YieldExpression(y) = unwrap_parens(init) else {
                return None;
            };
            let inner = y.argument.as_ref()?;
            if !y.delegate || has_yield_expr(inner) {
                return None;
            }
            let yield_expr = self.slice_span(inner.span());
            let pat_text = self.slice_span(decl.id.span());
            let remaining_decls = &decls[di + 1..];

            let cont = if remaining_decls.is_empty() && rest.is_empty() {
                if fallthrough == void_expr {
                    format!("return {}.asVoid({yield_expr});", self.effect_ns)
                } else {
                    format!(
                        "return {}.flatMap({yield_expr}, () => {fallthrough});",
                        self.effect_ns
                    )
                }
            } else if remaining_decls.is_empty() && fallthrough == void_expr && is_pure_tail(rest) {
                let tail_body = rest
                    .iter()
                    .map(|s| self.slice_span(s.span()))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.wrap_comb("map", yield_expr, pat_text, is_let, &tail_body)
            } else {
                let rest_body = if !remaining_decls.is_empty() {
                    self.emit_var_decls(remaining_decls, is_let, rest, fallthrough, void_expr)?
                } else {
                    self.emit_stmts(rest, 0, fallthrough)?
                };
                self.wrap_comb("flatMap", yield_expr, pat_text, is_let, &rest_body)
            };
            prefix_lines.push(cont);
            return Some(prefix_lines.join("\n"));
        }

        let tail = self.emit_stmts(rest, 0, fallthrough)?;
        prefix_lines.push(tail);
        Some(prefix_lines.join("\n"))
    }

    fn wrap_comb(
        &mut self,
        comb: &str,
        yield_expr: &str,
        pat_text: &str,
        is_let: bool,
        body: &str,
    ) -> String {
        if is_let {
            let tmp = self.fresh("v");
            format!(
                "return {}.{comb}({yield_expr}, ({tmp}) => {{\nlet {pat_text} = {tmp};\n{body}\n}});",
                self.effect_ns
            )
        } else {
            format!(
                "return {}.{comb}({yield_expr}, ({pat_text}) => {{\n{body}\n}});",
                self.effect_ns
            )
        }
    }

    fn emit_expr_yield<'b>(
        &mut self,
        expr: &'b Expression<'a>,
        rest: &'b [Statement<'a>],
        fallthrough: &str,
        void_expr: &str,
    ) -> Option<String> {
        let u = unwrap_parens(expr);
        if let Expression::SequenceExpression(seq) = u {
            return self.emit_seq_exprs(&seq.expressions, rest, fallthrough, void_expr);
        }
        let Expression::YieldExpression(y) = u else {
            return None;
        };
        let inner = y.argument.as_ref()?;
        if !y.delegate || has_yield_expr(inner) {
            return None;
        }
        let yield_expr = self.slice_span(inner.span());
        if rest.is_empty() {
            if fallthrough == void_expr {
                return Some(format!("return {}.asVoid({yield_expr});", self.effect_ns));
            }
            return Some(format!(
                "return {}.flatMap({yield_expr}, () => {fallthrough});",
                self.effect_ns
            ));
        }
        if fallthrough == void_expr && is_pure_tail(rest) {
            let tail_body = rest
                .iter()
                .map(|s| self.slice_span(s.span()))
                .collect::<Vec<_>>()
                .join("\n");
            return Some(format!(
                "return {}.map({yield_expr}, () => {{\n{tail_body}\n}});",
                self.effect_ns
            ));
        }
        let rest_body = self.emit_stmts(rest, 0, fallthrough)?;
        Some(format!(
            "return {}.flatMap({yield_expr}, () => {{\n{rest_body}\n}});",
            self.effect_ns
        ))
    }

    fn emit_seq_exprs<'b>(
        &mut self,
        exprs: &'b [Expression<'a>],
        rest: &'b [Statement<'a>],
        fallthrough: &str,
        void_expr: &str,
    ) -> Option<String> {
        let mut lines = Vec::new();
        for i in 0..exprs.len() {
            let cur = unwrap_parens(&exprs[i]);
            if !has_yield_expr(cur) {
                lines.push(format!("{};", self.slice_span(cur.span())));
                continue;
            }
            let Expression::YieldExpression(y) = cur else {
                return None;
            };
            let inner = y.argument.as_ref()?;
            if !y.delegate || has_yield_expr(inner) {
                return None;
            }
            let yield_expr = self.slice_span(inner.span());
            let tail_exprs = &exprs[i + 1..];
            let cont = if tail_exprs.is_empty() && rest.is_empty() {
                if fallthrough == void_expr {
                    format!("return {}.asVoid({yield_expr});", self.effect_ns)
                } else {
                    format!(
                        "return {}.flatMap({yield_expr}, () => {fallthrough});",
                        self.effect_ns
                    )
                }
            } else {
                let body = if !tail_exprs.is_empty() {
                    self.emit_seq_exprs(tail_exprs, rest, fallthrough, void_expr)?
                } else {
                    self.emit_stmts(rest, 0, fallthrough)?
                };
                format!(
                    "return {}.flatMap({yield_expr}, () => {{\n{body}\n}});",
                    self.effect_ns
                )
            };
            lines.push(cont);
            return Some(lines.join("\n"));
        }
        lines.push(self.emit_stmts(rest, 0, fallthrough)?);
        Some(lines.join("\n"))
    }

    /// Returns `Some(Some(terminal_code))` if this `if` closes the block,
    /// `Some(None)` if control continues to the next statement, or `None` on fallback.
    fn emit_if_stmt<'b>(
        &mut self,
        ifs: &'b oxc_ast::ast::IfStatement<'a>,
        is_last: bool,
        rest: &'b [Statement<'a>],
        fallthrough: &str,
        lines: &mut Vec<String>,
    ) -> Option<Option<String>> {
        if has_yield_expr(&ifs.test) {
            return None;
        }
        let cond_text = self.slice_span(ifs.test.span());
        let then_stmts = stmt_slice(&ifs.consequent);
        let else_stmts = ifs.alternate.as_ref().map(stmt_slice);

        // 4a. Pure if with no yield* and no return -> emit raw
        let scan_conseq = SameFnScanner::scan_stmts(then_stmts);
        let scan_alt = else_stmts.map(SameFnScanner::scan_stmts);
        let has_y = scan_conseq.found_yield || scan_alt.as_ref().is_some_and(|s| s.found_yield);
        let has_r = scan_conseq.found_return || scan_alt.as_ref().is_some_and(|s| s.found_return);
        if !has_y && !has_r {
            lines.push(self.slice_span(ifs.span()).to_string());
            return Some(None);
        }

        let void_expr = format!("{}.void", self.effect_ns);

        // 4b. Early-exit guard clause: `if (cond) { ... return/throw; }` with no else
        if else_stmts.is_none() && definitely_terminates(then_stmts) {
            let then_body = self.emit_stmts(then_stmts, 0, &void_expr)?;
            lines.push(format!("if ({cond_text}) {{\n{then_body}\n}}"));
            return Some(None);
        }

        // 4c. Tail if / else
        if is_last {
            let then_body = self.emit_stmts(then_stmts, 0, fallthrough)?;
            let code = if let Some(es) = else_stmts {
                let else_body = self.emit_stmts(es, 0, fallthrough)?;
                format!("if ({cond_text}) {{\n{then_body}\n}} else {{\n{else_body}\n}}")
            } else {
                format!(
                    "if ({cond_text}) {{\n{then_body}\n}} else {{\nreturn {fallthrough};\n}}"
                )
            };
            return Some(Some(code));
        }

        // 4d. Non-tail if/else with yield* or early return -> join-point continuation
        let rest_body = self.emit_stmts(rest, 0, fallthrough)?;
        let join_fn = self.fresh("k");
        let join_call = format!("{join_fn}()");
        let then_body = self.emit_stmts(then_stmts, 0, &join_call)?;
        let else_body = match else_stmts {
            Some(es) => self.emit_stmts(es, 0, &join_call)?,
            None => format!("return {join_call};"),
        };
        lines.push(format!("const {join_fn} = () => {{\n{rest_body}\n}};"));
        Some(Some(format!(
            "if ({cond_text}) {{\n{then_body}\n}} else {{\n{else_body}\n}}"
        )))
    }
}

/// Attempt to compile a generator `FunctionBody` to a CPS Effect expression (returning an `Effect`).
/// Returns `None` if the block uses control flow that requires a native JS generator.
pub fn try_emit_cps_gen_body(
    stmts: &[Statement<'_>],
    source: &str,
    effect_ns: &str,
) -> Option<String> {
    let scan = SameFnScanner::scan_stmts(stmts);
    if scan.found_forbidden || !scan.found_yield {
        return None;
    }

    let mut emitter = CpsEmitter {
        source,
        effect_ns,
        counter: 0,
    };
    let void_expr = format!("{effect_ns}.void");
    let body = emitter.emit_stmts(stmts, 0, &void_expr)?;
    Some(format!("{effect_ns}.suspend(() => {{\n{body}\n}})"))
}
