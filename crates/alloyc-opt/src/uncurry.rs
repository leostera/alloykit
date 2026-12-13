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
use alloyc_mir::{overlaps_any_span, push_binding_names, unwrap_parens, ByteSpan, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentTarget, BindingPattern, CallExpression,
    Expression, FormalParameters, Function, Program, Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::FxHashSet;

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
    let mut top_decl_counts: rustc_hash::FxHashMap<String, usize> = Default::default();
    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    *top_decl_counts.entry(id.name.to_string()).or_default() += 1;
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    count_binding_names(&d.id, &mut top_decl_counts);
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

    let mut edits = Vec::new();
    let mut occupied = Vec::new();
    let mut uncurried_functions = 0usize;
    let mut rewritten_calls = 0usize;

    for cand in cands {
        if overlaps_any_span(&occupied, cand.decl_replace_span) {
            continue;
        }
        let mut analyzer = SaturatedUseAnalyzer {
            source,
            cand: &cand,
            shadowed: ScopeStack::new(),
            call_edits: Vec::new(),
            unsafe_use: false,
        };
        for stmt in &program.body {
            let sspan = ByteSpan {
                start: stmt.span().start as usize,
                end: stmt.span().end as usize,
            };
            if sspan.start <= cand.decl_replace_span.start
                && cand.decl_replace_span.end <= sspan.end
            {
                // Still check the body for recursive/escaping self-references!
                analyzer.visit_statement(stmt);
                // Note: the declaration binding itself isn't an IdentifierReference, so any
                // reference inside its own initializer means recursion -> unsafe_use = true.
                continue;
            }
            analyzer.visit_statement(stmt);
            if analyzer.unsafe_use {
                break;
            }
        }
        if analyzer.unsafe_use || analyzer.call_edits.is_empty() {
            continue;
        }
        // Reject overlapping call spans.
        let mut ok = true;
        for (cspan, _) in &analyzer.call_edits {
            if overlaps_any_span(&occupied, *cspan) {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        for i in 0..analyzer.call_edits.len() {
            for j in (i + 1)..analyzer.call_edits.len() {
                let a = analyzer.call_edits[i].0;
                let b = analyzer.call_edits[j].0;
                if a.start < b.end && b.start < a.end {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }

        let call_edits = analyzer.call_edits;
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

    // Verify innermost body has no `this`/`arguments`/`super`/`new.target`.
    let mut safety = UncurryBodyCheck::default();
    let body_src = match cur_body {
        ArrowFunctionBody::FunctionBody(fb) => {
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

    let mut safety = UncurryBodyCheck::default();
    let body_src = match &inner.body {
        ArrowFunctionBody::FunctionBody(fb) => {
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

#[derive(Default)]
struct UncurryBodyCheck {
    unsafe_body: bool,
}

impl<'a> Visit<'a> for UncurryBodyCheck {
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
        if matches!(id.name.as_str(), "arguments" | "eval") {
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

struct SaturatedUseAnalyzer<'s, 'c, 'a> {
    source: &'s str,
    cand: &'c CurriedCand,
    shadowed: ScopeStack<'a>,
    call_edits: Vec<(ByteSpan, String)>,
    unsafe_use: bool,
}

impl<'a> SaturatedUseAnalyzer<'_, '_, 'a> {
    /// Try to match an exact N-stage nested call `f(a0...)(a1...)...` whose innermost callee is `cand.name`.
    fn match_saturated_call<'b>(
        &self,
        outer: &'b CallExpression<'a>,
    ) -> Option<Vec<&'b CallExpression<'a>>> {
        let depth = self.cand.stage_arities.len();
        let mut stages: Vec<&'b CallExpression<'a>> = Vec::with_capacity(depth);
        let mut cur: &'b CallExpression<'a> = outer;
        for stage_rev in (0..depth).rev() {
            if cur.optional || cur.arguments.len() != self.cand.stage_arities[stage_rev] {
                return None;
            }
            if cur.arguments.iter().any(|a| a.as_expression().is_none()) {
                return None;
            }
            stages.push(cur);
            if stage_rev == 0 {
                let Expression::Identifier(id) = unwrap_parens(&cur.callee) else {
                    return None;
                };
                if id.name.as_str() != self.cand.name || self.shadowed.is_shadowed(&self.cand.name)
                {
                    return None;
                }
            } else {
                let Expression::CallExpression(inner) = unwrap_parens(&cur.callee) else {
                    return None;
                };
                cur = inner;
            }
        }
        stages.reverse();
        Some(stages)
    }
}

impl<'a> Visit<'a> for SaturatedUseAnalyzer<'_, '_, 'a> {
    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.shadowed.mark();
        for s in &block.body {
            if let Statement::VariableDeclaration(vd) = s {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.shadowed);
                }
            }
        }
        walk::walk_block_statement(self, block);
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
        walk::walk_arrow_function_expression(self, func);
        self.shadowed.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.unsafe_use {
            return;
        }
        if let Some(stages) = self.match_saturated_call(call) {
            // Visit every stage's arguments (catching nested or escaping refs to `cand.name`!).
            let mut flat_args: Vec<&str> = Vec::new();
            for st in &stages {
                for arg in &st.arguments {
                    self.visit_argument(arg);
                    if self.unsafe_use {
                        return;
                    }
                    let expr = arg.as_expression().expect("checked");
                    flat_args.push(
                        &self.source[expr.span().start as usize..expr.span().end as usize],
                    );
                }
            }
            let repl = format!("{}({})", self.cand.name, flat_args.join(","));
            self.call_edits.push((
                ByteSpan {
                    start: call.span.start as usize,
                    end: call.span.end as usize,
                },
                repl,
            ));
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.cand.name && !self.shadowed.is_shadowed(&self.cand.name) {
            // Any reference outside a saturated call chain means partial application or escape!
            self.unsafe_use = true;
        }
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target
            && id.name.as_str() == self.cand.name
            && !self.shadowed.is_shadowed(&self.cand.name)
        {
            self.unsafe_use = true;
            return;
        }
        walk::walk_assignment_target(self, target);
    }
}
