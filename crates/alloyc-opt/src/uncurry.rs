//! PureScript-inspired Arity-Driven Uncurrying Pass.
//!
//! Detects module-private (non-exported) curried functions:
//! ```js
//! const add = (a) => (b) => a + b;
//! // or: function add(a) { return (b) => a + b; }
//! ```
//! when EVERY reference to `add` in the entire module is a fully saturated call
//! `add(x)(y)` (2-stage or 3-stage currying, zero partial application, zero escaping
//! reference, no `this`/`arguments`/`super`, no parameter name collisions across stages),
//! and rewrites:
//! - declaration: `const add = (a, b) => a + b;`
//! - every call:  `add(x, y)`
//!
//! Eliminates 100% of intermediate closure allocations per call across V8, workerd, and JSC.

use alloyc_air::{TargetProfile, OVEN_BUN_JSC};
use alloyc_mir::{
    overlaps_any_span, push_binding_names, push_stmt_decl_names, unwrap_parens, ByteSpan,
    ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentTarget, BindingPattern, CallExpression,
    CatchClause, Expression, ForInStatement, ForOfStatement, ForStatement, ForStatementInit,
    ForStatementLeft, FormalParameters, Function, FunctionBody, Program, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct UncurryOutput {
    pub edits: Vec<TextEdit>,
    pub uncurried_functions: usize,
    pub rewritten_calls: usize,
}

/// Uncurry non-exported curried functions whose every call site is fully saturated.
pub fn run_uncurry_pass(program: &Program<'_>, source: &str) -> UncurryOutput {
    run_uncurry_pass_for_target(program, source, &OVEN_BUN_JSC)
}

/// Target-aware uncurrying: medium curried functions (`body > 100 B`) are a 1.82x-4.06x
/// universal win across V8 and JSC; tiny direct curried functions (`<= 100 B`) win 2.45x-3.15x
/// on JSC but are ~0.95x on V8, so they are gated on `target.uncurry_small_direct`.
pub fn run_uncurry_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> UncurryOutput {
    // Fast-path bailout: curried calls always contain `)(` (or `) (`).
    if !source.contains("=>") && !source.contains("function") {
        return UncurryOutput {
            edits: Vec::new(),
            uncurried_functions: 0,
            rewritten_calls: 0,
        };
    }

    // Bail on direct `eval` or `with` anywhere in module.
    let mut dyn_check = ModuleDynCheck::default();
    dyn_check.visit_program(program);
    if dyn_check.has_dynamic_scope {
        return UncurryOutput {
            edits: Vec::new(),
            uncurried_functions: 0,
            rewritten_calls: 0,
        };
    }

    // Collect exported binding names so we never change an exported function's arity!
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
                if let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) = &ed.declaration {
                    exported.insert(id.name.to_string());
                }
            }
            _ => {}
        }
    }

    // Track top-level declaration counts so duplicate `var` bindings are rejected.
    fn count_binding_names(
        pat: &BindingPattern<'_>,
        counts: &mut rustc_hash::FxHashMap<String, usize>,
    ) {
        match pat {
            BindingPattern::BindingIdentifier(id) => {
                *counts.entry(id.name.to_string()).or_default() += 1;
            }
            BindingPattern::ObjectPattern(obj) => {
                for prop in &obj.properties {
                    count_binding_names(&prop.value, counts);
                }
                if let Some(rest) = &obj.rest {
                    count_binding_names(&rest.argument, counts);
                }
            }
            BindingPattern::ArrayPattern(arr) => {
                for elem in &arr.elements {
                    if let Some(bp) = elem.as_binding_pattern() {
                        count_binding_names(bp, counts);
                    }
                }
                if let Some(rest) = &arr.rest {
                    count_binding_names(&rest.argument, counts);
                }
            }
            BindingPattern::AssignmentPattern(assign) => count_binding_names(&assign.left, counts),
        }
    }
    let mut top_decl_counts: FxHashMap<String, usize> = FxHashMap::default();
    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    *top_decl_counts.entry(id.name.to_string()).or_default() += 1;
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    *top_decl_counts.entry(id.name.to_string()).or_default() += 1;
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    count_binding_names(&d.id, &mut top_decl_counts);
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        *top_decl_counts
                            .entry(s.local().name.to_string())
                            .or_default() += 1;
                    }
                }
            }
            _ => {}
        }
    }

    // Collect top-level non-exported curried candidates (`const`, never-reassigned `var`, or `function`).
    let mut cands: Vec<CurriedCand> = Vec::new();
    let mut top_names: FxHashSet<String> = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd)
                if matches!(
                    vd.kind,
                    VariableDeclarationKind::Const | VariableDeclarationKind::Var
                ) && vd.declarations.len() == 1 =>
            {
                let d = &vd.declarations[0];
                let BindingPattern::BindingIdentifier(id) = &d.id else {
                    continue;
                };
                let name = id.name.as_str();
                if !top_names.insert(name.to_string())
                    || exported.contains(name)
                    || top_decl_counts.get(name).copied().unwrap_or(0) != 1
                {
                    continue;
                }
                let Some(init) = &d.init else { continue };
                if let Some(cand) = extract_curried_expr(name, init, source)
                    && (target.uncurry_small_direct || cand.body_len > 100)
                {
                    cands.push(cand);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if f.r#async || f.generator {
                    continue;
                }
                let Some(id) = &f.id else { continue };
                let name = id.name.as_str();
                if !top_names.insert(name.to_string())
                    || exported.contains(name)
                    || top_decl_counts.get(name).copied().unwrap_or(0) != 1
                {
                    continue;
                }
                if let Some(cand) = extract_curried_fn_decl(name, f, source)
                    && (target.uncurry_small_direct || cand.body_len > 100)
                {
                    cands.push(cand);
                }
            }
            _ => {}
        }
    }

    if cands.is_empty() {
        return UncurryOutput {
            edits: Vec::new(),
            uncurried_functions: 0,
            rewritten_calls: 0,
        };
    }

    // Audit #17 Round 3 Perf + Soundness: build ONE name -> candidate index and run ONE
    // single O(N) AST walk across the program, then commit non-overlapping edits in declaration order.
    let (mut all_call_edits, unsafe_cands) = {
        let cand_by_name: FxHashMap<&str, usize> = cands
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.as_str(), i))
            .collect();
        let mut analyzer = BatchSaturatedUseAnalyzer {
            source,
            cands: &cands,
            cand_by_name: &cand_by_name,
            shadowed: ScopeStack::new(),
            call_edits: vec![Vec::new(); cands.len()],
            unsafe_cands: vec![false; cands.len()],
        };
        for stmt in &program.body {
            analyzer.visit_statement(stmt);
        }
        (analyzer.call_edits, analyzer.unsafe_cands)
    };

    let mut edits = Vec::new();
    let mut occupied = Vec::new();
    let mut uncurried_functions = 0usize;
    let mut rewritten_calls = 0usize;

    for (idx, cand) in cands.into_iter().enumerate() {
        if unsafe_cands[idx] || all_call_edits[idx].is_empty() {
            continue;
        }
        if overlaps_any_span(&occupied, cand.decl_replace_span) {
            continue;
        }
        let call_edits = std::mem::take(&mut all_call_edits[idx]);
        // Reject overlapping call spans.
        let mut ok = true;
        for (cspan, _) in &call_edits {
            if overlaps_any_span(&occupied, *cspan) {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        for i in 0..call_edits.len() {
            for j in (i + 1)..call_edits.len() {
                let a = call_edits[i].0;
                let b = call_edits[j].0;
                if a.start < b.end && b.start < a.end {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }

        occupied.push(cand.decl_replace_span);
        edits.push(TextEdit {
            start: cand.decl_replace_span.start,
            end: cand.decl_replace_span.end,
            replacement: cand.new_decl_src,
        });
        for (cspan, repl) in call_edits {
            occupied.push(cspan);
            edits.push(TextEdit {
                start: cspan.start,
                end: cspan.end,
                replacement: repl,
            });
            rewritten_calls += 1;
        }
        uncurried_functions += 1;
    }

    UncurryOutput {
        edits,
        uncurried_functions,
        rewritten_calls,
    }
}

struct CurriedCand {
    name: String,
    stage_arities: Vec<usize>, // e.g. [1, 1] for (a)=>(b)=>... or [1, 1, 1]
    body_len: usize,
    decl_replace_span: ByteSpan,
    new_decl_src: String,
}

fn collect_simple_params(
    params: &FormalParameters<'_>,
    seen: &mut FxHashSet<String>,
    out: &mut Vec<String>,
) -> Option<usize> {
    if params.rest.is_some() {
        return None;
    }
    let mut count = 0usize;
    for p in &params.items {
        // Audit #17 Round 3 (`uncurry`): default initializers `(a = 1) => (b = a) => ...`
        // change evaluation timing and parameter scope when stages are merged!
        if p.initializer.is_some() {
            return None;
        }
        let BindingPattern::BindingIdentifier(id) = &p.pattern else {
            return None;
        };
        let n = id.name.as_str();
        if !seen.insert(n.to_string()) {
            return None;
        }
        out.push(n.to_string());
        count += 1;
    }
    Some(count)
}

fn extract_curried_expr(name: &str, init: &Expression<'_>, source: &str) -> Option<CurriedCand> {
    let Expression::ArrowFunctionExpression(outer) = unwrap_parens(init) else {
        return None;
    };
    if outer.r#async {
        return None;
    }
    let mut all_params = Vec::new();
    let mut seen_params = FxHashSet::default();
    seen_params.insert(name.to_string());
    let mut stage_arities = Vec::new();

    let a0 = collect_simple_params(&outer.params, &mut seen_params, &mut all_params)?;
    stage_arities.push(a0);

    let mut cur_body = &outer.body;
    let mut final_is_block = false;

    for _ in 0..2 {
        let next_arrow = match cur_body {
            ArrowFunctionBody::FunctionBody(fb) if fb.statements.len() == 1 => {
                if let Statement::ReturnStatement(r) = &fb.statements[0]
                    && let Some(arg) = &r.argument
                    && let Expression::ArrowFunctionExpression(inner) = unwrap_parens(arg)
                {
                    Some(inner)
                } else {
                    None
                }
            }
            _ => cur_body
                .as_expression()
                .and_then(|e| match unwrap_parens(e) {
                    Expression::ArrowFunctionExpression(inner) => Some(inner),
                    _ => None,
                }),
        };
        let Some(inner) = next_arrow else {
            break;
        };
        if inner.r#async {
            return None;
        }
        let ak = collect_simple_params(&inner.params, &mut seen_params, &mut all_params)?;
        stage_arities.push(ak);
        cur_body = &inner.body;
    }

    if stage_arities.len() < 2 {
        return None;
    }

    // Verify innermost body has no `this`/`arguments`/`super`/`new.target`,
    // no recursive self-reference to `name`, and no local/hoisted `let`/`const`/`var`/`function`/`class`
    // declaration colliding with any outer stage parameter!
    let mut safety = UncurryBodyCheck {
        fn_name: name,
        unsafe_body: false,
    };
    let body_src = match cur_body {
        ArrowFunctionBody::FunctionBody(fb) => {
            if body_has_conflicting_binding(fb, &seen_params) {
                return None;
            }
            safety.visit_function_body(fb);
            final_is_block = true;
            source[fb.span.start as usize..fb.span.end as usize].to_string()
        }
        _ => {
            let e = cur_body.as_expression()?;
            safety.visit_expression(e);
            source[e.span().start as usize..e.span().end as usize].to_string()
        }
    };
    if safety.unsafe_body {
        return None;
    }
    let body_len = body_src.len();
    let new_decl_src = if final_is_block {
        format!("({})=>{}", all_params.join(","), body_src)
    } else {
        format!("({})=>({})", all_params.join(","), body_src)
    };

    Some(CurriedCand {
        name: name.to_string(),
        stage_arities,
        body_len,
        decl_replace_span: ByteSpan {
            start: init.span().start as usize,
            end: init.span().end as usize,
        },
        new_decl_src,
    })
}

fn extract_curried_fn_decl(name: &str, f: &Function<'_>, source: &str) -> Option<CurriedCand> {
    let body = f.body.as_ref()?;
    if body.statements.len() != 1 {
        return None;
    }
    let Statement::ReturnStatement(ret) = &body.statements[0] else {
        return None;
    };
    let arg = ret.argument.as_ref()?;
    let Expression::ArrowFunctionExpression(inner) = unwrap_parens(arg) else {
        return None;
    };
    if inner.r#async {
        return None;
    }
    let mut all_params = Vec::new();
    let mut seen_params = FxHashSet::default();
    seen_params.insert(name.to_string());
    let a0 = collect_simple_params(&f.params, &mut seen_params, &mut all_params)?;
    let a1 = collect_simple_params(&inner.params, &mut seen_params, &mut all_params)?;

    let mut safety = UncurryBodyCheck {
        fn_name: name,
        unsafe_body: false,
    };
    let body_src = match &inner.body {
        ArrowFunctionBody::FunctionBody(fb) => {
            if body_has_conflicting_binding(fb, &seen_params) {
                return None;
            }
            safety.visit_function_body(fb);
            source[fb.span.start as usize..fb.span.end as usize].to_string()
        }
        _ => {
            let e = inner.body.as_expression()?;
            safety.visit_expression(e);
            format!("{{return ({});}}", &source[e.span().start as usize..e.span().end as usize])
        }
    };
    if safety.unsafe_body {
        return None;
    }
    let body_len = body_src.len();
    Some(CurriedCand {
        name: name.to_string(),
        stage_arities: vec![a0, a1],
        body_len,
        decl_replace_span: ByteSpan {
            start: f.span.start as usize,
            end: f.span.end as usize,
        },
        new_decl_src: format!("function {name}({}){body_src}", all_params.join(",")),
    })
}

/// True if `fb` directly declares any binding (`let`/`const`/`var`/`function`/`class`) OR
/// contains a hoisted `var`/`function` declaration anywhere inside this function (not crossing
/// nested function boundaries) that collides with any merged stage parameter in `params`.
fn body_has_conflicting_binding(fb: &FunctionBody<'_>, params: &FxHashSet<String>) -> bool {
    struct ConflictScan<'p> {
        params: &'p FxHashSet<String>,
        top_level: bool,
        conflict: bool,
    }
    impl ConflictScan<'_> {
        fn check_pat(&mut self, pat: &BindingPattern<'_>) {
            match pat {
                BindingPattern::BindingIdentifier(id) => {
                    if self.params.contains(id.name.as_str()) {
                        self.conflict = true;
                    }
                }
                BindingPattern::ObjectPattern(obj) => {
                    for p in &obj.properties {
                        self.check_pat(&p.value);
                    }
                    if let Some(r) = &obj.rest {
                        self.check_pat(&r.argument);
                    }
                }
                BindingPattern::ArrayPattern(arr) => {
                    for el in &arr.elements {
                        if let Some(bp) = el.as_binding_pattern() {
                            self.check_pat(bp);
                        }
                    }
                    if let Some(r) = &arr.rest {
                        self.check_pat(&r.argument);
                    }
                }
                BindingPattern::AssignmentPattern(ap) => self.check_pat(&ap.left),
            }
        }
    }
    impl<'a> Visit<'a> for ConflictScan<'_> {
        fn visit_function(&mut self, f: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
            // Do not descend into nested functions, but check function declaration name at top level
            // (and Annex B hoisted function declarations in blocks).
            if let Some(id) = &f.id && self.params.contains(id.name.as_str()) {
                self.conflict = true;
            }
        }
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
        fn visit_variable_declaration(&mut self, vd: &oxc_ast::ast::VariableDeclaration<'a>) {
            if self.top_level || vd.kind == VariableDeclarationKind::Var {
                for d in &vd.declarations {
                    self.check_pat(&d.id);
                }
            }
            walk::walk_variable_declaration(self, vd);
        }
        fn visit_class(&mut self, c: &oxc_ast::ast::Class<'a>) {
            if self.top_level
                && let Some(id) = &c.id
                && self.params.contains(id.name.as_str())
            {
                self.conflict = true;
            }
        }
        fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
            let prev = self.top_level;
            self.top_level = false;
            walk::walk_block_statement(self, block);
            self.top_level = prev;
        }
    }
    let mut scan = ConflictScan {
        params,
        top_level: true,
        conflict: false,
    };
    for s in &fb.statements {
        scan.visit_statement(s);
        if scan.conflict {
            return true;
        }
    }
    false
}

struct UncurryBodyCheck<'n> {
    fn_name: &'n str,
    unsafe_body: bool,
}

impl<'a> Visit<'a> for UncurryBodyCheck<'_> {
    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        self.unsafe_body = true;
    }
    fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
        self.unsafe_body = true;
    }
    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if matches!(expr, Expression::NewTarget(_) | Expression::ImportMeta(_)) {
            self.unsafe_body = true;
            return;
        }
        walk::walk_expression(self, expr);
    }
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let n = id.name.as_str();
        if matches!(n, "arguments" | "eval") || n == self.fn_name {
            self.unsafe_body = true;
        }
    }
}

#[derive(Default)]
struct ModuleDynCheck {
    has_dynamic_scope: bool,
}

impl<'a> Visit<'a> for ModuleDynCheck {
    fn visit_with_statement(&mut self, _: &oxc_ast::ast::WithStatement<'a>) {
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

struct BatchSaturatedUseAnalyzer<'s, 'c, 'a> {
    source: &'s str,
    cands: &'c [CurriedCand],
    cand_by_name: &'c FxHashMap<&'c str, usize>,
    shadowed: ScopeStack<'a>,
    call_edits: Vec<Vec<(ByteSpan, String)>>,
    unsafe_cands: Vec<bool>,
}

impl<'a> BatchSaturatedUseAnalyzer<'_, '_, 'a> {
    /// Try to match an exact N-stage nested call `f(a0...)(a1...)...` whose innermost callee is
    /// an unshadowed candidate in `cand_by_name`.
    fn match_saturated_call<'b>(
        &self,
        outer: &'b CallExpression<'a>,
    ) -> Option<(usize, Vec<&'b CallExpression<'a>>)> {
        // Unwind up to 3 call stages to locate the innermost identifier callee.
        let mut stages: Vec<&'b CallExpression<'a>> = Vec::with_capacity(3);
        let mut cur: &'b CallExpression<'a> = outer;
        let cand_idx = loop {
            if cur.optional || cur.arguments.iter().any(|a| a.as_expression().is_none()) {
                return None;
            }
            stages.push(cur);
            if stages.len() > 3 {
                return None;
            }
            match unwrap_parens(&cur.callee) {
                Expression::Identifier(id) => {
                    let name = id.name.as_str();
                    if self.shadowed.is_shadowed(name) {
                        return None;
                    }
                    let &idx = self.cand_by_name.get(name)?;
                    break idx;
                }
                Expression::CallExpression(inner) => {
                    cur = inner;
                }
                _ => return None,
            }
        };
        stages.reverse();
        let arities = &self.cands[cand_idx].stage_arities;
        if stages.len() != arities.len() {
            return None;
        }
        for (st, &arity) in stages.iter().zip(arities.iter()) {
            if st.arguments.len() != arity {
                return None;
            }
        }
        Some((cand_idx, stages))
    }
}

impl<'a> Visit<'a> for BatchSaturatedUseAnalyzer<'_, '_, 'a> {
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.shadowed.mark();
        push_stmt_decl_names(&block.body, &mut self.shadowed);
        walk::walk_block_statement(self, block);
        self.shadowed.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &CatchClause<'a>) {
        let mark = self.shadowed.mark();
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        walk::walk_catch_clause(self, clause);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &ForStatement<'a>) {
        let mark = self.shadowed.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &ForInStatement<'a>) {
        let mark = self.shadowed.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &ForOfStatement<'a>) {
        let mark = self.shadowed.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.shadowed);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.shadowed.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.shadowed.mark();
        if let Some(id) = &func.id {
            self.shadowed.push(id.name.as_str());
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

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        let mark = self.shadowed.mark();
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.shadowed);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.shadowed);
        }
        if let ArrowFunctionBody::FunctionBody(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.shadowed);
        }
        walk::walk_arrow_function_expression(self, func);
        self.shadowed.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some((cand_idx, stages)) = self.match_saturated_call(call) {
            // Visit every stage's arguments (catching nested or escaping refs to any candidate!).
            let mut flat_args: Vec<&str> = Vec::new();
            for st in &stages {
                for arg in &st.arguments {
                    self.visit_argument(arg);
                    let expr = arg.as_expression().expect("checked");
                    flat_args.push(
                        &self.source[expr.span().start as usize..expr.span().end as usize],
                    );
                }
            }
            if !self.unsafe_cands[cand_idx] {
                let repl = format!("{}({})", self.cands[cand_idx].name, flat_args.join(","));
                self.call_edits[cand_idx].push((
                    ByteSpan {
                        start: call.span.start as usize,
                        end: call.span.end as usize,
                    },
                    repl,
                ));
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if !self.shadowed.is_shadowed(name)
            && let Some(&cand_idx) = self.cand_by_name.get(name)
        {
            // Any reference outside a saturated call chain means partial application or escape!
            self.unsafe_cands[cand_idx] = true;
        }
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target {
            let name = id.name.as_str();
            if !self.shadowed.is_shadowed(name)
                && let Some(&cand_idx) = self.cand_by_name.get(name)
            {
                self.unsafe_cands[cand_idx] = true;
                return;
            }
        }
        walk::walk_assignment_target(self, target);
    }
}
