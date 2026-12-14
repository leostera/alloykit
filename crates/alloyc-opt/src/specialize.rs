//! Zig-inspired General Partial Specialization Pass (`comptime` mixed static/dynamic args).
//!
//! Specializes non-exported module-private functions when called with a mix of statically
//! known primitive/closed-pure-arrow arguments and dynamic arguments, provided at least
//! one static parameter controls a branch/comparison/call in the function body:
//! ```js
//! function handle(mode, x) {
//!   if (mode === "fast") return x * 2;
//!   return slowFallback(x);
//! }
//! export const run = (x) => handle("fast", x);
//! ```
//! Lowered to a deduplicated specialized helper:
//! ```js
//! function __ak_sp0(x) { const mode = "fast"; if (mode === "fast") return x * 2; ... }
//! export const run = (x) => __ak_sp0(x);
//! ```
//! Downstream `sccp` + `const_fold` + `minify` then fold `mode === "fast"` and erase the
//! dead branch completely!
//!
//! Strictly bounded (max 6 specializations per module, body <= 480 bytes) so bundle size
//! never bloats, and 100% sound (non-exported, non-recursive, no `this`/`arguments`/`super`,
//! no param reassignment, no `eval`/`with`, no shadowing).

use alloyc_air::{OptimizePreset, TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_mir::{
    overlaps_any_span, pick_safe_prefix, push_binding_names, unwrap_parens, ByteSpan, ScopeStack,
    TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, BindingPattern, CallExpression, Expression,
    Function, Program, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_FN_BODY_BYTES: usize = 480;
const MAX_CLONES_PER_MODULE: usize = 6;
const MAX_PARAMS: usize = 5;

#[derive(Debug)]
pub struct SpecializeOutput {
    pub edits: Vec<TextEdit>,
    pub specialized_clones: usize,
    pub rewritten_calls: usize,
}

/// Run Zig-style mixed static/dynamic partial specialization over private functions.
pub fn run_specialize_pass(program: &Program<'_>, source: &str) -> SpecializeOutput {
    run_specialize_pass_for_target(program, source, &CLOUDFLARE_WORKERD_V8)
}

/// Target-aware partial specialization pass respecting `target.optimize`:
/// - `OptimizePreset::Size`: skips cloning to avoid code-size growth.
/// - `OptimizePreset::Balanced`: default calibrated budgets (`480` bytes, max `6` clones).
/// - `OptimizePreset::Speed`: wider budgets (`960` bytes, max `16` clones).
pub fn run_specialize_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> SpecializeOutput {
    let (max_body_bytes, max_clones) = match target.optimize {
        OptimizePreset::Size => {
            return SpecializeOutput {
                edits: Vec::new(),
                specialized_clones: 0,
                rewritten_calls: 0,
            };
        }
        OptimizePreset::Balanced => (MAX_FN_BODY_BYTES, MAX_CLONES_PER_MODULE),
        OptimizePreset::Speed => (MAX_FN_BODY_BYTES * 2, 16),
    };
    if !source.contains("function ") {
        return SpecializeOutput {
            edits: Vec::new(),
            specialized_clones: 0,
            rewritten_calls: 0,
        };
    }

    // Bail if module has `eval` or `with`.
    let mut dyn_check = SpecDynCheck::default();
    dyn_check.visit_program(program);
    if dyn_check.has_dynamic_scope {
        return SpecializeOutput {
            edits: Vec::new(),
            specialized_clones: 0,
            rewritten_calls: 0,
        };
    }

    // Collect exported names and all top-level function candidates.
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

    let mut cands: FxHashMap<String, SpecFnCand> = FxHashMap::default();
    for stmt in &program.body {
        if let Statement::FunctionDeclaration(f) = stmt
            && !f.r#async
            && !f.generator
            && let Some(id) = &f.id
        {
            let name = id.name.as_str();
            if exported.contains(name) || cands.contains_key(name) {
                continue;
            }
            if let Some(cand) = analyze_spec_candidate(name, f, source, max_body_bytes) {
                cands.insert(name.to_string(), cand);
            }
        }
    }

    if cands.is_empty() {
        return SpecializeOutput {
            edits: Vec::new(),
            specialized_clones: 0,
            rewritten_calls: 0,
        };
    }

    // Find all eligible call sites (and bail out any candidate that is reassigned!).
    let mut collector = SpecCallCollector {
        source,
        cands: &cands,
        shadowed: ScopeStack::new(),
        reassigned: FxHashSet::default(),
        calls: Vec::new(),
    };
    collector.visit_program(program);

    if collector.calls.is_empty() {
        return SpecializeOutput {
            edits: Vec::new(),
            specialized_clones: 0,
            rewritten_calls: 0,
        };
    }

    let prefix = pick_safe_prefix(source, "__ak_sp");
    let mut clone_map: FxHashMap<String, (String, usize, String)> = FxHashMap::default(); // key -> (helper_name, stmt_end, helper_code)
    let mut helper_order: Vec<String> = Vec::new();
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut occupied: Vec<ByteSpan> = Vec::new();
    let mut rewritten_calls = 0usize;

    for call in collector.calls {
        if collector.reassigned.contains(&call.fn_name) {
            continue;
        }
        if overlaps_any_span(&occupied, call.span) {
            continue;
        }
        let Some(cand) = cands.get(&call.fn_name) else {
            continue;
        };

        // Build canonical specialization key: fn_name + static param positions & literal values.
        let mut key = cand.name.clone();
        for (idx, val_opt) in call.static_args.iter().enumerate() {
            key.push('|');
            if let Some(v) = val_opt {
                key.push_str(&idx.to_string());
                key.push('=');
                key.push_str(v);
            }
        }

        let helper_name = if let Some((existing, _, _)) = clone_map.get(&key) {
            existing.clone()
        } else {
            if helper_order.len() >= max_clones {
                continue;
            }
            let hname = format!("{prefix}{}", helper_order.len());
            let mut dyn_params = Vec::new();
            let mut static_decls = Vec::new();
            for (idx, pname) in cand.params.iter().enumerate() {
                if let Some(sv) = &call.static_args[idx] {
                    static_decls.push(format!("const {pname}={sv};"));
                } else {
                    dyn_params.push(pname.as_str());
                }
            }
            let hcode = format!(
                "\nfunction {hname}({}){{{}{}}}",
                dyn_params.join(","),
                static_decls.join(""),
                cand.body_inner_src
            );
            helper_order.push(key.clone());
            clone_map.insert(key.clone(), (hname.clone(), cand.stmt_end, hcode));
            hname
        };

        occupied.push(call.span);
        edits.push(TextEdit {
            start: call.span.start,
            end: call.span.end,
            replacement: format!("{helper_name}({})", call.dyn_arg_srcs.join(",")),
        });
        rewritten_calls += 1;
    }

    if helper_order.is_empty() {
        return SpecializeOutput {
            edits: Vec::new(),
            specialized_clones: 0,
            rewritten_calls: 0,
        };
    }

    // Insert each specialized clone right after its original function's own declaration
    // so it preserves the exact lexical/TDZ position relative to surrounding `class`/`const`s.
    let mut inserts_by_pos: FxHashMap<usize, String> = FxHashMap::default();
    let mut insert_positions: Vec<usize> = Vec::new();
    for k in &helper_order {
        if let Some((_, pos, code)) = clone_map.get(k) {
            let entry = inserts_by_pos.entry(*pos).or_insert_with(|| {
                insert_positions.push(*pos);
                String::new()
            });
            entry.push_str(code);
        }
    }
    for pos in insert_positions {
        if let Some(code) = inserts_by_pos.remove(&pos) {
            edits.push(TextEdit::insert(pos, code));
        }
    }

    SpecializeOutput {
        edits,
        specialized_clones: helper_order.len(),
        rewritten_calls,
    }
}

struct SpecFnCand {
    name: String,
    params: Vec<String>,
    /// Bitmask of params that control an `if`/`switch`/ternary/`===` or direct callee in body.
    control_params: u32,
    stmt_end: usize,
    body_inner_src: String,
}

fn analyze_spec_candidate(
    name: &str,
    f: &Function<'_>,
    source: &str,
    max_body_bytes: usize,
) -> Option<SpecFnCand> {
    if f.params.rest.is_some() || f.params.items.len() < 2 || f.params.items.len() > MAX_PARAMS {
        return None;
    }
    let body = f.body.as_ref()?;
    let bspan = body.span;
    let blen = (bspan.end - bspan.start) as usize;
    if !(20..=max_body_bytes).contains(&blen) {
        return None;
    }
    let raw_body = &source[bspan.start as usize..bspan.end as usize];
    if !raw_body.starts_with('{') || !raw_body.ends_with('}') {
        return None;
    }
    let body_inner_src = raw_body[1..raw_body.len() - 1].to_string();

    let mut params = Vec::with_capacity(f.params.items.len());
    let mut param_map = FxHashMap::default();
    for (idx, p) in f.params.items.iter().enumerate() {
        let BindingPattern::BindingIdentifier(id) = &p.pattern else {
            return None;
        };
        let pn = id.name.as_str();
        if pn == name || param_map.insert(pn.to_string(), idx).is_some() {
            return None;
        }
        params.push(pn.to_string());
    }

    let mut scanner = SpecBodyScanner {
        fn_name: name,
        param_map: &param_map,
        control_params: 0,
        unsafe_body: false,
        in_control_expr: false,
    };
    scanner.visit_function_body(body);
    if scanner.unsafe_body || scanner.control_params == 0 {
        return None;
    }

    Some(SpecFnCand {
        name: name.to_string(),
        params,
        control_params: scanner.control_params,
        stmt_end: f.span.end as usize,
        body_inner_src,
    })
}

struct SpecBodyScanner<'a> {
    fn_name: &'a str,
    param_map: &'a FxHashMap<String, usize>,
    control_params: u32,
    unsafe_body: bool,
    in_control_expr: bool,
}

impl<'a> Visit<'a> for SpecBodyScanner<'_> {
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
    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        // Param reassignment would fail if turned into `const p = <lit>;`!
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target
            && self.param_map.contains_key(id.name.as_str())
        {
            self.unsafe_body = true;
            return;
        }
        walk::walk_assignment_target(self, target);
    }
    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument
            && self.param_map.contains_key(id.name.as_str())
        {
            self.unsafe_body = true;
            return;
        }
        walk::walk_update_expression(self, expr);
    }
    fn visit_if_statement(&mut self, s: &oxc_ast::ast::IfStatement<'a>) {
        let prev = self.in_control_expr;
        self.in_control_expr = true;
        self.visit_expression(&s.test);
        self.in_control_expr = prev;
        self.visit_statement(&s.consequent);
        if let Some(alt) = &s.alternate {
            self.visit_statement(alt);
        }
    }
    fn visit_conditional_expression(&mut self, c: &oxc_ast::ast::ConditionalExpression<'a>) {
        let prev = self.in_control_expr;
        self.in_control_expr = true;
        self.visit_expression(&c.test);
        self.in_control_expr = prev;
        self.visit_expression(&c.consequent);
        self.visit_expression(&c.alternate);
    }
    fn visit_switch_statement(&mut self, s: &oxc_ast::ast::SwitchStatement<'a>) {
        let prev = self.in_control_expr;
        self.in_control_expr = true;
        self.visit_expression(&s.discriminant);
        self.in_control_expr = prev;
        for case in &s.cases {
            self.visit_switch_case(case);
        }
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = unwrap_parens(&call.callee)
            && let Some(&idx) = self.param_map.get(id.name.as_str())
        {
            self.control_params |= 1u32 << idx;
        }
        walk::walk_call_expression(self, call);
    }
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if name == self.fn_name || name == "arguments" || name == "eval" {
            self.unsafe_body = true;
            return;
        }
        if self.in_control_expr
            && let Some(&idx) = self.param_map.get(name)
        {
            self.control_params |= 1u32 << idx;
        }
    }
}

struct SpecCallSite {
    fn_name: String,
    span: ByteSpan,
    static_args: Vec<Option<String>>,
    dyn_arg_srcs: Vec<String>,
}

struct SpecCallCollector<'s, 'c, 'a> {
    source: &'s str,
    cands: &'c FxHashMap<String, SpecFnCand>,
    shadowed: ScopeStack<'a>,
    reassigned: FxHashSet<String>,
    calls: Vec<SpecCallSite>,
}

impl<'a> Visit<'a> for SpecCallCollector<'_, '_, 'a> {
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

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.shadowed.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.shadowed);
        }
        walk::walk_catch_clause(self, clause);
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

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target
            && self.cands.contains_key(id.name.as_str())
            && !self.shadowed.is_shadowed(id.name.as_str())
        {
            self.reassigned.insert(id.name.to_string());
        }
        walk::walk_assignment_target(self, target);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        walk::walk_call_expression(self, call);
        if call.optional {
            return;
        }
        let Expression::Identifier(id) = unwrap_parens(&call.callee) else {
            return;
        };
        let fname = id.name.as_str();
        if self.shadowed.is_shadowed(fname) {
            return;
        }
        let Some(cand) = self.cands.get(fname) else {
            return;
        };
        if call.arguments.len() != cand.params.len() {
            return;
        }

        let mut static_args: Vec<Option<String>> = Vec::with_capacity(cand.params.len());
        let mut dyn_arg_srcs: Vec<String> = Vec::new();
        let mut specialized_control = false;
        let mut has_dynamic = false;

        for (idx, arg) in call.arguments.iter().enumerate() {
            let Some(expr) = arg.as_expression() else {
                return;
            };
            let is_ctrl = (cand.control_params & (1u32 << idx)) != 0;
            if is_ctrl && let Some(static_src) = extract_specializable_arg(expr, self.source) {
                static_args.push(Some(static_src));
                specialized_control = true;
            } else {
                static_args.push(None);
                has_dynamic = true;
                let sp = expr.span();
                dyn_arg_srcs.push(self.source[sp.start as usize..sp.end as usize].to_string());
            }
        }

        if specialized_control && has_dynamic {
            self.calls.push(SpecCallSite {
                fn_name: fname.to_string(),
                span: ByteSpan {
                    start: call.span.start as usize,
                    end: call.span.end as usize,
                },
                static_args,
                dyn_arg_srcs,
            });
        }
    }
}

fn extract_specializable_arg(expr: &Expression<'_>, source: &str) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => {
            Some(source[s.span.start as usize..s.span.end as usize].to_string())
        }
        Expression::NumericLiteral(n) => {
            Some(source[n.span.start as usize..n.span.end as usize].to_string())
        }
        Expression::BooleanLiteral(b) => Some(if b.value { "true" } else { "false" }.to_string()),
        Expression::NullLiteral(_) => Some("null".to_string()),
        Expression::ArrowFunctionExpression(arrow)
            if !arrow.r#async
                && (arrow.span.end - arrow.span.start) <= 96
                && alloyc_mir::is_closed_pure_fn_expr(expr) =>
        {
            Some(format!(
                "({})",
                &source[arrow.span.start as usize..arrow.span.end as usize]
            ))
        }
        _ => None,
    }
}

#[derive(Default)]
struct SpecDynCheck {
    has_dynamic_scope: bool,
}

impl<'a> Visit<'a> for SpecDynCheck {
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
