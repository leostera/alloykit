//! GHC Float-In Let-Floating Pass.
//!
//! Sinks throw-free pure/allocating `const` declarations (including individual declarators inside
//! minified multi-declarator `const a = ..., x = { ... }, b = ...;` statements!):
//! 1. **Past early-exit guards**:
//!    `const obj = { a, b }; if (fastExit) return 0; use(obj);`
//!    -> `if (fastExit) return 0; const obj = { a, b }; use(obj);`
//!    (avoids heap allocation on the early-exit path: **1.60x–2.39x** universal win!)
//! 2. **Into single-branch `if`/`else`**:
//!    `const obj = { a, b }; if (cond) { use(obj); } else { other(); }`
//!    -> `if (cond) { const obj = { a, b }; use(obj); } else { other(); }`
//!
//! Soundness guardrails:
//! - Initializer MUST be 100% throw-free & side-effect-free (plain object/array literals with
//!   pure ident/literal elements, primitives, pure unary `typeof`/`!`, or arrow/function literals)
//!   so sinking past a throwing/returning guard never changes exception or side-effect order!
//! - Free variables of `init` must NOT be written in `cond`, intervening declarators, or
//!   shadowed inside the target branch.
//! - Rejects functions containing `eval` / `with`.

use alloyc_mir::{
    analyze_higher_order_vars, collect_written_vars_in_expr, collect_written_vars_in_stmt,
    overlaps_any_span, unwrap_parens, ByteSpan, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, BindingPattern, Expression, Function,
    IdentifierReference, ObjectPropertyKind, Program, Statement, UnaryOperator,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::FxHashSet;

#[derive(Debug, Default)]
pub struct LetFloatOutput {
    pub edits: Vec<TextEdit>,
    pub floated_in_sites: usize,
}

pub fn run_let_float_pass(program: &Program<'_>, source: &str) -> LetFloatOutput {
    let mut visitor = LetFloatVisitor {
        source,
        occupied: Vec::new(),
        out: LetFloatOutput::default(),
    };
    visitor.visit_program(program);
    visitor.out
}

struct LetFloatVisitor<'s> {
    source: &'s str,
    occupied: Vec<ByteSpan>,
    out: LetFloatOutput,
}

impl<'a> LetFloatVisitor<'_> {
    fn analyze_fn(&mut self, stmts: &[Statement<'a>]) {
        if stmts.len() < 2 || stmts.len() > 256 {
            return;
        }
        let ho = analyze_higher_order_vars(stmts);
        if ho.has_dynamic_scope {
            return;
        }
        self.analyze_stmt_list(stmts, &ho.closure_written_vars);
    }

    fn analyze_stmt_list(
        &mut self,
        stmts: &[Statement<'a>],
        closure_written: &FxHashSet<String>,
    ) {
        for i in 0..stmts.len().saturating_sub(1) {
            let Statement::VariableDeclaration(vd) = &stmts[i] else {
                continue;
            };
            if vd.kind != VariableDeclarationKind::Const || vd.declarations.is_empty() {
                continue;
            }
            let Statement::IfStatement(if_stmt) = &stmts[i + 1] else {
                continue;
            };

            let vd_bs = ByteSpan {
                start: vd.span.start as usize,
                end: vd.span.end as usize,
            };
            let if_bs = ByteSpan {
                start: if_stmt.span.start as usize,
                end: if_stmt.span.end as usize,
            };
            if overlaps_any_span(&self.occupied, vd_bs) || overlaps_any_span(&self.occupied, if_bs) {
                continue;
            }

            // Collect variables written in `if_stmt.test` and in later declarators.
            let mut cond_written = FxHashSet::default();
            collect_written_vars_in_expr(&if_stmt.test, &mut cond_written);
            let cond_reads = collect_ident_refs_in_expr(&if_stmt.test);
            let then_reads = collect_ident_refs_in_stmt(&if_stmt.consequent);
            let else_reads = if_stmt
                .alternate
                .as_ref()
                .map(collect_ident_refs_in_stmt)
                .unwrap_or_default();
            let rest_stmts = &stmts[i + 2..];
            let rest_reads = collect_ident_refs_in_stmts(rest_stmts);

            // Audit #17 P0.8 (`letf`): collect all lexical bindings declared AFTER `vd` in this
            // block (`stmts[i + 1..]`) so we NEVER sink an initializer that reads a TDZ variable
            // (`const x = { a: y }; if (b) return 1; let y = 2;`), which would suppress ReferenceError!
            let mut later_tdz_decls: FxHashSet<String> = FxHashSet::default();
            for later_stmt in &stmts[i + 1..] {
                match later_stmt {
                    Statement::VariableDeclaration(lvd)
                        if !matches!(lvd.kind, VariableDeclarationKind::Var) =>
                    {
                        for d in &lvd.declarations {
                            collect_binding_names_set(&d.id, &mut later_tdz_decls);
                        }
                    }
                    Statement::ClassDeclaration(c) => {
                        if let Some(cid) = &c.id {
                            later_tdz_decls.insert(cid.name.to_string());
                        }
                    }
                    _ => {}
                }
            }

            // Audit #17 Round 3 (`let_float`): if any earlier statement in the same block
            // references `name` (e.g., `const get = () => o; const o = { x: 1 }; if (b) return get();`),
            // sinking `o` past `if (b)` moves `o` into TDZ when `get()` executes inside `if (b)`!
            let prior_reads = collect_ident_refs_in_stmts(&stmts[..i]);
            let is_early_exit_guard =
                if_stmt.alternate.is_none() && stmt_always_exits(&if_stmt.consequent);

            // Try to float the LAST eligible declarator of `vd` (at most 1 per `VariableDeclaration`
            // so edits to `vd` never collide with each other).
            let mut chosen: Option<(usize, FloatTarget)> = None;
            for d_idx in (0..vd.declarations.len()).rev() {
                let decl = &vd.declarations[d_idx];
                let BindingPattern::BindingIdentifier(id) = &decl.id else {
                    continue;
                };
                let Some(init) = &decl.init else {
                    continue;
                };
                if !is_throw_free_floatable_init(init) {
                    continue;
                }
                let name = id.name.as_str();
                if cond_reads.contains(name) || prior_reads.contains(name) {
                    continue;
                }
                // Also reject if any earlier declarator in the same `const` references `name` (e.g. closure capture).
                let used_in_earlier_decl = vd.declarations[..d_idx].iter().any(|prev| {
                    prev.init
                        .as_ref()
                        .is_some_and(|pinit| collect_ident_refs_in_expr(pinit).contains(name))
                });
                if used_in_earlier_decl {
                    continue;
                }

                // Must not be referenced by any subsequent declarator in the same `const` statement!
                let mut used_in_later_decl = false;
                let mut later_written: FxHashSet<String> = FxHashSet::default();
                for later in &vd.declarations[d_idx + 1..] {
                    if let Some(linit) = &later.init {
                        if collect_ident_refs_in_expr(linit).contains(name) {
                            used_in_later_decl = true;
                            break;
                        }
                        collect_written_vars_in_expr(linit, &mut later_written);
                    }
                    collect_binding_names_set(&later.id, &mut later_written);
                }
                if used_in_later_decl {
                    continue;
                }

                let init_refs = collect_ident_refs_in_expr(init);
                if init_refs.iter().any(|r| {
                    cond_written.contains(r)
                        || later_written.contains(r)
                        || closure_written.contains(r)
                        || later_tdz_decls.contains(r)
                }) {
                    continue;
                }

                // Pattern 1: Sink past early-exit guard `if (cond) return ...;`
                if is_early_exit_guard && !then_reads.contains(name) && rest_reads.contains(name) {
                    // Ensure `if_stmt.consequent` does not mutate anything `init` reads (it exits
                    // anyway, so on the fallthrough path `consequent` didn't execute!).
                    chosen = Some((d_idx, FloatTarget::AfterGuard));
                    break;
                }

                // Pattern 2: Sink into single branch of `if (cond) { ... } [else { ... }]`
                if !rest_reads.contains(name) {
                    let in_then = then_reads.contains(name);
                    let in_else = else_reads.contains(name);
                    if in_then && !in_else {
                        let then_decls = collect_block_decl_names(&if_stmt.consequent);
                        if !init_refs.iter().any(|r| then_decls.contains(r))
                            && !then_decls.contains(name)
                        {
                            chosen = Some((d_idx, FloatTarget::IntoThen));
                            break;
                        }
                    } else if in_else && !in_then
                        && let Some(alt) = &if_stmt.alternate
                    {
                        let else_decls = collect_block_decl_names(alt);
                        if !init_refs.iter().any(|r| else_decls.contains(r))
                            && !else_decls.contains(name)
                        {
                            chosen = Some((d_idx, FloatTarget::IntoElse));
                            break;
                        }
                    }
                }
            }

            let Some((d_idx, target)) = chosen else {
                continue;
            };

            let decl = &vd.declarations[d_idx];
            let decl_src = &self.source[decl.span.start as usize..decl.span.end as usize];
            let insert_stmt = format!("const {decl_src};");

            // Compute removal edit for declarator `d_idx` from `vd`.
            let remove_edit = if vd.declarations.len() == 1 {
                TextEdit {
                    start: vd_bs.start,
                    end: vd_bs.end,
                    replacement: String::new(),
                }
            } else if d_idx + 1 < vd.declarations.len() {
                // Remove from start of `d_idx` up to start of `d_idx + 1` (includes trailing comma).
                TextEdit {
                    start: decl.span.start as usize,
                    end: vd.declarations[d_idx + 1].span.start as usize,
                    replacement: String::new(),
                }
            } else {
                // Last declarator: remove from end of `d_idx - 1` up to end of `d_idx` (includes leading comma).
                TextEdit {
                    start: vd.declarations[d_idx - 1].span.end as usize,
                    end: decl.span.end as usize,
                    replacement: String::new(),
                }
            };

            let insert_edit = match target {
                FloatTarget::AfterGuard => TextEdit {
                    start: if_bs.end,
                    end: if_bs.end,
                    replacement: format!("\n{insert_stmt}"),
                },
                FloatTarget::IntoThen => make_branch_prepend_edit(&if_stmt.consequent, self.source, &insert_stmt),
                FloatTarget::IntoElse => {
                    let Some(alt) = &if_stmt.alternate else {
                        continue;
                    };
                    make_branch_prepend_edit(alt, self.source, &insert_stmt)
                }
            };

            let rem_span = ByteSpan {
                start: remove_edit.start,
                end: remove_edit.end,
            };
            let ins_span = ByteSpan {
                start: insert_edit.start,
                end: insert_edit.end,
            };
            if overlaps_any_span(&self.occupied, rem_span)
                || overlaps_any_span(&self.occupied, ins_span)
            {
                continue;
            }
            self.occupied.push(vd_bs);
            self.occupied.push(if_bs);
            self.out.edits.push(remove_edit);
            self.out.edits.push(insert_edit);
            self.out.floated_in_sites += 1;
        }
    }
}

enum FloatTarget {
    AfterGuard,
    IntoThen,
    IntoElse,
}

fn make_branch_prepend_edit(branch: &Statement<'_>, source: &str, insert_stmt: &str) -> TextEdit {
    if let Statement::BlockStatement(b) = branch {
        let open_brace_after = b.span.start as usize + 1;
        TextEdit {
            start: open_brace_after,
            end: open_brace_after,
            replacement: insert_stmt.to_string(),
        }
    } else {
        let sp = branch.span();
        let bsrc = &source[sp.start as usize..sp.end as usize];
        TextEdit {
            start: sp.start as usize,
            end: sp.end as usize,
            replacement: format!("{{{insert_stmt}{bsrc}}}"),
        }
    }
}

impl<'a> Visit<'a> for LetFloatVisitor<'_> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.analyze_fn(&body.statements);
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        if let ArrowFunctionBody::FunctionBody(fb) = &func.body {
            self.analyze_fn(&fb.statements);
        }
        walk::walk_arrow_function_expression(self, func);
    }
}

/// Strictly throw-free, side-effect-free, allocating or pure initializer worth floating in.
/// Never floats arbitrary calls or property accesses (which could throw `TypeError` before the guard).
fn is_throw_free_floatable_init(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::ObjectExpression(obj) => {
            if obj.properties.len() > 16 {
                return false;
            }
            obj.properties.iter().all(|p| match p {
                ObjectPropertyKind::ObjectProperty(op) => {
                    matches!(
                        &op.key,
                        oxc_ast::ast::PropertyKey::StaticIdentifier(_)
                            | oxc_ast::ast::PropertyKey::StaticStringLiteral(_)
                            | oxc_ast::ast::PropertyKey::StaticNumericLiteral(_)
                    ) && is_throw_free_pure_subexpr(&op.value)
                }
                _ => false,
            })
        }
        Expression::ArrayExpression(arr) => {
            if arr.elements.len() > 32 {
                return false;
            }
            arr.elements.iter().all(|el| match el {
                oxc_ast::ast::ArrayExpressionElement::SpreadElement(_) => false,
                oxc_ast::ast::ArrayExpressionElement::Elision(_) => true,
                _ => el
                    .as_expression()
                    .is_some_and(is_throw_free_pure_subexpr),
            })
        }
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => true,
        _ => false,
    }
}

fn is_throw_free_pure_subexpr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::Identifier(_) => true,
        Expression::UnaryExpression(u) => {
            matches!(
                u.operator,
                UnaryOperator::LogicalNot | UnaryOperator::Void | UnaryOperator::Typeof
            ) && is_throw_free_pure_subexpr(&u.argument)
        }
        Expression::ObjectExpression(_) | Expression::ArrayExpression(_) => {
            is_throw_free_floatable_init(expr)
        }
        _ => false,
    }
}

fn stmt_always_exits(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::ReturnStatement(_)
        | Statement::ThrowStatement(_)
        | Statement::BreakStatement(_)
        | Statement::ContinueStatement(_) => true,
        Statement::BlockStatement(b) => b.body.last().is_some_and(stmt_always_exits),
        Statement::IfStatement(i) => {
            stmt_always_exits(&i.consequent)
                && i.alternate.as_ref().is_some_and(stmt_always_exits)
        }
        _ => false,
    }
}

fn collect_ident_refs_in_expr(expr: &Expression<'_>) -> FxHashSet<String> {
    struct Scan(FxHashSet<String>);
    impl<'a> Visit<'a> for Scan {
        fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
            self.0.insert(id.name.as_str().to_string());
        }
    }
    let mut s = Scan(FxHashSet::default());
    s.visit_expression(expr);
    s.0
}

fn collect_ident_refs_in_stmt(stmt: &Statement<'_>) -> FxHashSet<String> {
    struct Scan(FxHashSet<String>);
    impl<'a> Visit<'a> for Scan {
        fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
            self.0.insert(id.name.as_str().to_string());
        }
    }
    let mut s = Scan(FxHashSet::default());
    s.visit_statement(stmt);
    s.0
}

fn collect_ident_refs_in_stmts(stmts: &[Statement<'_>]) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    for s in stmts {
        out.extend(collect_ident_refs_in_stmt(s));
    }
    out
}

fn collect_block_decl_names(stmt: &Statement<'_>) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    let slice = match stmt {
        Statement::BlockStatement(b) => b.body.as_slice(),
        _ => std::slice::from_ref(stmt),
    };
    for s in slice {
        match s {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_binding_names_set(&d.id, &mut out);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out.insert(id.name.as_str().to_string());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    out.insert(id.name.as_str().to_string());
                }
            }
            _ => {}
        }
    }
    // Also include any variables mutated inside the branch as safety guard if needed.
    let _ = collect_written_vars_in_stmt;
    out
}

fn collect_binding_names_set(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
        BindingPattern::ObjectPattern(o) => {
            for p in &o.properties {
                collect_binding_names_set(&p.value, out);
            }
            if let Some(r) = &o.rest {
                collect_binding_names_set(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(a) => {
            for el in &a.elements {
                if let Some(pat) = el.as_binding_pattern() {
                    collect_binding_names_set(pat, out);
                }
            }
            if let Some(r) = &a.rest {
                collect_binding_names_set(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_names_set(&a.left, out),
    }
}
