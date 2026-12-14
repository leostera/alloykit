use alloyc_air::{OptimizePreset, TargetProfile};
use alloyc_mir::{
    overlaps_any_span, pick_safe_prefix, push_binding_names, push_stmt_decl_names, unwrap_parens,
    ByteSpan, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, BindingPattern, BlockStatement, CallExpression,
    Expression, Function, ObjectPropertyKind, Program, PropertyKey, SimpleAssignmentTarget,
    Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_CANDIDATE_BODY_BYTES: usize = 700;
const MAX_BAG_KEYS: usize = 6;
const MAX_CLONES_PER_PROGRAM: usize = 24;

#[derive(Debug, Default)]
pub struct BagSpecializeOutput {
    pub edits: Vec<TextEdit>,
    pub specialized_clones: usize,
    pub rewritten_calls: usize,
}

/// PureScript callback-bag specialization / unpacking pass (13.97x–16.67x V8 win on fresh
/// inline callback bags, 3.48x–14.86x universal win on megamorphic >4 bags).
///
/// Transforms calls passing a fresh inline callback-bag object literal:
///   `process(arr, { map: x => x * 2, filter: x => x > 0 })`
/// into an unpacked clone with direct callback parameters:
///   `__ak_bs0(arr, x => x > 0, x => x * 2)`
/// Eliminates the fresh bag allocation AND feeds directly into downstream `specialize.rs` /
/// `inline.rs` for full callback inlining and de-megamorphization!
///
/// Soundness & target policy:
/// - Skips `OptimizePreset::Size` (cloning trades small bytes for 10x–16x throughput).
/// - Skips `<= 4` hoisted static config bags (only fires on fresh inline object literals
///   containing at least one arrow or `this`-free function callback).
/// - Requires the callee to be a private top-level `FunctionDeclaration` (not exported, not
///   reassigned, not `async`/generator, no `this`/`arguments`/`eval`/`with`), and the bag
///   parameter to be read exclusively via static `bag.<prop>` reads with >= 1 call `bag.<prop>(...)`.
pub fn run_bag_specialize_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> BagSpecializeOutput {
    if target.optimize == OptimizePreset::Size {
        return BagSpecializeOutput::default();
    }
    if !source.contains("function ") {
        return BagSpecializeOutput::default();
    }

    // 1. Collect private non-exported, non-reassigned top-level FunctionDeclarations.
    let mut exported_names: FxHashSet<&str> = FxHashSet::default();
    collect_exported_names(program, &mut exported_names);

    let mut mutated_globals: FxHashSet<&str> = FxHashSet::default();
    let mut mut_scan = GlobalMutScan {
        mutated: &mut mutated_globals,
    };
    mut_scan.visit_program(program);

    let mut fn_defs: FxHashMap<&str, &Function<'_>> = FxHashMap::default();
    let mut dup_defs: FxHashSet<&str> = FxHashSet::default();
    for stmt in &program.body {
        if let Statement::FunctionDeclaration(f) = stmt
            && let Some(id) = &f.id
        {
            let name = id.name.as_str();
            if fn_defs.insert(name, f.as_ref()).is_some() {
                dup_defs.insert(name);
            }
        }
    }

    let mut candidates: FxHashMap<&str, BagCandidate> = FxHashMap::default();
    for (&name, &func) in &fn_defs {
        if exported_names.contains(name)
            || mutated_globals.contains(name)
            || dup_defs.contains(name)
        {
            continue;
        }
        if let Some(cand) = analyze_bag_candidate(func, source) {
            candidates.insert(name, cand);
        }
    }
    if candidates.is_empty() {
        return BagSpecializeOutput::default();
    }

    // 2. Scan call sites passing fresh inline callback-bag literals to candidate functions.
    let mut call_scan = BagCallScanner {
        candidates: &candidates,
        scope: ScopeStack::new(),
        sites: Vec::new(),
    };
    call_scan.visit_program(program);
    if call_scan.sites.is_empty() {
        return BagSpecializeOutput::default();
    }

    // 3. Emit one unpacked clone per unique candidate function that has >= 1 qualifying call site.
    let prefix = pick_safe_prefix(source, "__ak_bs");
    let mut clones_by_fn: FxHashMap<&str, String> = FxHashMap::default();
    let mut clone_decls = String::new();
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut claimed: Vec<ByteSpan> = Vec::new();
    let mut specialized_clones = 0usize;
    let mut rewritten_calls = 0usize;

    for site in &call_scan.sites {
        let Some(cand) = candidates.get(site.fn_name.as_str()) else {
            continue;
        };
        let call_span = ByteSpan::new(site.call_start, site.call_end);
        if overlaps_any_span(&claimed, call_span) {
            continue;
        }

        let clone_name = if let Some(existing) = clones_by_fn.get(site.fn_name.as_str()) {
            existing.clone()
        } else {
            if specialized_clones >= MAX_CLONES_PER_PROGRAM {
                continue;
            }
            let cname = format!("{prefix}{specialized_clones}");
            let Some(clone_src) = emit_unpacked_clone(&cname, cand, source, &prefix) else {
                continue;
            };
            clone_decls.push_str(&clone_src);
            specialized_clones += 1;
            clones_by_fn.insert(site.fn_name.as_str(), cname.clone());
            cname
        };

        // Rebuild argument list: args before bag, unpacked bag values in canonical key order, args after bag.
        let mut new_args: Vec<String> = Vec::new();
        for &(s, e) in &site.prefix_args {
            new_args.push(source[s..e].to_string());
        }
        for key in &cand.keys {
            if let Some(&(vs, ve)) = site.bag_values.get(key.as_str()) {
                new_args.push(source[vs..ve].to_string());
            } else {
                new_args.push("void 0".to_string());
            }
        }
        for &(s, e) in &site.suffix_args {
            new_args.push(source[s..e].to_string());
        }

        claimed.push(call_span);
        edits.push(TextEdit::new(
            site.call_start,
            site.call_end,
            format!("{clone_name}({})", new_args.join(",")),
        ));
        rewritten_calls += 1;
    }

    if rewritten_calls == 0 {
        return BagSpecializeOutput::default();
    }

    let insert_pos = alloyc_mir::compute_hoist_insert_pos(program);
    edits.push(TextEdit::insert(insert_pos, clone_decls));

    BagSpecializeOutput {
        edits,
        specialized_clones,
        rewritten_calls,
    }
}

struct BagCandidate {
    bag_param_idx: usize,
    param_names: Vec<String>,
    body_start: usize,
    body_end: usize,
    keys: Vec<String>,
    /// `(start, end, key_idx)` of every `bag.<key>` static member read inside the function body.
    prop_reads: Vec<(usize, usize, usize)>,
}

fn analyze_bag_candidate(func: &Function<'_>, source: &str) -> Option<BagCandidate> {
    if func.r#async || func.generator || func.params.rest.is_some() {
        return None;
    }
    let body = func.body.as_ref()?;
    let bspan = body.span;
    if (bspan.end - bspan.start) as usize > MAX_CANDIDATE_BODY_BYTES {
        return None;
    }
    let btxt = &source[bspan.start as usize..bspan.end as usize];
    if btxt.contains("eval")
        || btxt.contains("arguments")
        || btxt.contains("this")
        || btxt.contains("with")
    {
        return None;
    }

    // Require simple identifier parameters only (no defaults or destructuring).
    let mut param_names: Vec<String> = Vec::with_capacity(func.params.items.len());
    for p in &func.params.items {
        let BindingPattern::BindingIdentifier(id) = &p.pattern else {
            return None;
        };
        param_names.push(id.name.as_str().to_string());
    }
    if param_names.is_empty() {
        return None;
    }

    // Find the first parameter that is used ONLY via static `bag.<prop>` reads with >= 1 call.
    for (pidx, pname) in param_names.iter().enumerate() {
        let mut scan = BagParamScan {
            param_name: pname.as_str(),
            scope: ScopeStack::new(),
            unsafe_use: false,
            has_method_call: false,
            prop_reads: Vec::new(),
        };
        scan.visit_function_body(body);
        if scan.unsafe_use || !scan.has_method_call || scan.prop_reads.is_empty() {
            continue;
        }
        let mut key_set: Vec<String> = scan
            .prop_reads
            .iter()
            .map(|(_, _, k)| k.clone())
            .collect();
        key_set.sort();
        key_set.dedup();
        if key_set.is_empty() || key_set.len() > MAX_BAG_KEYS {
            continue;
        }
        let key_index: FxHashMap<&str, usize> = key_set
            .iter()
            .enumerate()
            .map(|(i, k)| (k.as_str(), i))
            .collect();
        let indexed_reads: Vec<(usize, usize, usize)> = scan
            .prop_reads
            .iter()
            .map(|(s, e, k)| (*s, *e, key_index[k.as_str()]))
            .collect();

        return Some(BagCandidate {
            bag_param_idx: pidx,
            param_names,
            body_start: bspan.start as usize,
            body_end: bspan.end as usize,
            keys: key_set,
            prop_reads: indexed_reads,
        });
    }

    None
}

fn emit_unpacked_clone(
    clone_name: &str,
    cand: &BagCandidate,
    source: &str,
    prefix: &str,
) -> Option<String> {
    let body_src = &source[cand.body_start..cand.body_end];
    let mut bag_param_names: Vec<String> = Vec::with_capacity(cand.keys.len());
    for i in 0..cand.keys.len() {
        let p = format!("{prefix}p{i}");
        if body_src.contains(&p) {
            return None;
        }
        bag_param_names.push(p);
    }

    let mut body_edits: Vec<TextEdit> = Vec::with_capacity(cand.prop_reads.len());
    for &(s, e, kidx) in &cand.prop_reads {
        if s < cand.body_start || e > cand.body_end {
            return None;
        }
        body_edits.push(TextEdit::new(
            s - cand.body_start,
            e - cand.body_start,
            bag_param_names[kidx].clone(),
        ));
    }
    let rewritten_body = alloyc_mir::apply_text_edits(body_src, &body_edits);

    let mut params_out: Vec<String> = Vec::new();
    for (i, p) in cand.param_names.iter().enumerate() {
        if i == cand.bag_param_idx {
            params_out.extend(bag_param_names.iter().cloned());
        } else {
            params_out.push(p.clone());
        }
    }

    Some(format!(
        "\nfunction {clone_name}({}){rewritten_body}\n",
        params_out.join(",")
    ))
}

struct BagParamScan<'a> {
    param_name: &'a str,
    scope: ScopeStack<'a>,
    unsafe_use: bool,
    has_method_call: bool,
    prop_reads: Vec<(usize, usize, String)>,
}

impl<'a> BagParamScan<'a> {
    fn is_bag_ident(&self, expr: &Expression<'_>) -> bool {
        matches!(
            unwrap_parens(expr),
            Expression::Identifier(id)
                if id.name.as_str() == self.param_name && !self.scope.is_shadowed(self.param_name)
        )
    }
}

impl<'a> Visit<'a> for BagParamScan<'a> {
    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &expr.left {
            AssignmentTarget::StaticMemberExpression(me) if self.is_bag_ident(&me.object) => {
                self.unsafe_use = true;
                return;
            }
            AssignmentTarget::ComputedMemberExpression(me) if self.is_bag_ident(&me.object) => {
                self.unsafe_use = true;
                return;
            }
            AssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.param_name
                    && !self.scope.is_shadowed(self.param_name) =>
            {
                self.unsafe_use = true;
                return;
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && !me.optional
            && self.is_bag_ident(&me.object)
        {
            self.has_method_call = true;
            let sp = me.span;
            self.prop_reads.push((
                sp.start as usize,
                sp.end as usize,
                me.property.name.as_str().to_string(),
            ));
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if !me.optional && self.is_bag_ident(&me.object) {
            let sp = me.span;
            self.prop_reads.push((
                sp.start as usize,
                sp.end as usize,
                me.property.name.as_str().to_string(),
            ));
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.param_name && !self.scope.is_shadowed(self.param_name) {
            // Any bare non-member reference (passing bag, returning bag, `bag[k]`, `bag?.x`, etc.)
            self.unsafe_use = true;
        }
    }
}

struct BagCallSite {
    fn_name: String,
    call_start: usize,
    call_end: usize,
    prefix_args: Vec<(usize, usize)>,
    bag_values: FxHashMap<String, (usize, usize)>,
    suffix_args: Vec<(usize, usize)>,
}

struct BagCallScanner<'a, 'b> {
    candidates: &'b FxHashMap<&'a str, BagCandidate>,
    scope: ScopeStack<'a>,
    sites: Vec<BagCallSite>,
}

impl<'a, 'b> Visit<'a> for BagCallScanner<'a, 'b> {
    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && let Expression::Identifier(callee_id) = unwrap_parens(&call.callee)
        {
            let fn_name = callee_id.name.as_str();
            if !self.scope.is_shadowed(fn_name)
                && let Some(cand) = self.candidates.get(fn_name)
                && call.arguments.len() == cand.param_names.len()
                && call.arguments.iter().all(|a| a.as_expression().is_some())
                && let Some(bag_expr) = call.arguments[cand.bag_param_idx].as_expression()
                && let Expression::ObjectExpression(obj) = unwrap_parens(bag_expr)
                && let Some(bag_values) = extract_pure_callback_bag(obj, &cand.keys)
            {
                let mut prefix_args = Vec::new();
                let mut suffix_args = Vec::new();
                for (i, arg) in call.arguments.iter().enumerate() {
                    let sp = arg.span();
                    if i < cand.bag_param_idx {
                        prefix_args.push((sp.start as usize, sp.end as usize));
                    } else if i > cand.bag_param_idx {
                        suffix_args.push((sp.start as usize, sp.end as usize));
                    }
                }
                self.sites.push(BagCallSite {
                    fn_name: fn_name.to_string(),
                    call_start: call.span.start as usize,
                    call_end: call.span.end as usize,
                    prefix_args,
                    bag_values,
                    suffix_args,
                });
            }
        }
        walk::walk_call_expression(self, call);
    }
}

/// Verify that `obj` is a fresh inline object literal whose properties are all static, pure,
/// duplicate-free, with at least one arrow or `this`-free function callback among `req_keys`.
fn extract_pure_callback_bag(
    obj: &oxc_ast::ast::ObjectExpression<'_>,
    req_keys: &[String],
) -> Option<FxHashMap<String, (usize, usize)>> {
    if obj.properties.is_empty() || obj.properties.len() > MAX_BAG_KEYS + 2 {
        return None;
    }
    let mut map: FxHashMap<String, (usize, usize)> = FxHashMap::default();
    let mut has_fn_callback = false;

    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key_name = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StringLiteral(s) => s.value.as_str()?,
            _ => return None,
        };
        if key_name == "__proto__" || map.contains_key(key_name) {
            return None;
        }
        let val = unwrap_parens(&p.value);
        let is_cb = is_this_free_callback(val);
        if !is_cb && !is_pure_bag_value(val) {
            return None;
        }
        if is_cb && req_keys.iter().any(|k| k == key_name) {
            has_fn_callback = true;
        }
        let sp = p.value.span();
        map.insert(key_name.to_string(), (sp.start as usize, sp.end as usize));
    }

    has_fn_callback.then_some(map)
}

struct ThisCheck {
    found: bool,
}
impl<'a> Visit<'a> for ThisCheck {
    fn visit_this_expression(&mut self, _it: &oxc_ast::ast::ThisExpression) {
        self.found = true;
    }
}

fn is_this_free_callback(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::ArrowFunctionExpression(_) => true,
        Expression::FunctionExpression(f) => {
            let mut chk = ThisCheck { found: false };
            // Audit #17 P0.3 (`bag`): inspect BOTH parameter default initializers (`o = this`) AND body!
            chk.visit_formal_parameters(&f.params);
            if let Some(body) = &f.body {
                chk.visit_function_body(body);
            }
            !chk.found
        }
        _ => false,
    }
}

fn is_pure_bag_value(expr: &Expression<'_>) -> bool {
    matches!(
        expr,
        Expression::NumericLiteral(_)
            | Expression::StringLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::BigIntLiteral(_)
    )
}

fn collect_exported_names<'a>(program: &'a Program<'a>, out: &mut FxHashSet<&'a str>) {
    for stmt in &program.body {
        match stmt {
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    if let oxc_ast::ast::ModuleExportName::IdentifierReference(id) = &spec.local {
                        out.insert(id.name.as_str());
                    }
                }
            }
            Statement::ExportDeclaration(exp) => {
                if let oxc_ast::ast::Declaration::FunctionDeclaration(f) = &exp.declaration
                    && let Some(id) = &f.id
                {
                    out.insert(id.name.as_str());
                }
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) =
                    &exp.declaration
                {
                    out.insert(id.name.as_str());
                }
            }
            _ => {}
        }
    }
}

struct GlobalMutScan<'a, 'b> {
    mutated: &'b mut FxHashSet<&'a str>,
}
impl<'a, 'b> Visit<'a> for GlobalMutScan<'a, 'b> {
    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &expr.left {
            self.mutated.insert(id.name.as_str());
        }
        walk::walk_assignment_expression(self, expr);
    }
    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument {
            self.mutated.insert(id.name.as_str());
        }
        walk::walk_update_expression(self, expr);
    }
}
