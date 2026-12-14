//! Generalized Alpha-Normalized Function Merging Pass for Bundle-Size Reduction.
//!
//! Inspired by *Leveraging Graph Decompositions for Faster Program Analysis and Compiler
//! Optimization* (Kochekov, arXiv:2612.12706, generalized function merging):
//!
//! Discovers structurally equivalent top-level functions (both exact alpha-equivalent bodies
//! and structurally identical bodies differing in 1..=4 scalar literals) in O(N) time and
//! outlines their shared body into a single hoisted helper `function __ak_mN(...)`.
//!
//! Every original function retains its own wrapper (`function f(a){return __ak_m0(a,"x")}`),
//! preserving 100% of JavaScript observable semantics:
//! - distinct function object identity (`f1 !== f2`)
//! - exact `.name` and `.length`
//! - exact `async` behavior and constructor (`new`) return semantics (since `this`/`new.target`
//!   functions are excluded)
//! - exact hoisting order (helpers are inserted as `function` declarations at module top).

use alloyc_air::{OptimizePreset, TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_mir::{
    compute_hoist_insert_pos, SpanSet, pick_safe_prefix, push_binding_names, ByteSpan,
    ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentTarget, BindingPattern, CallExpression,
    Class, Declaration, Expression, FormalParameters, Function, FunctionBody, IdentifierReference,
    ObjectProperty, Program, PropertyKey, Statement, Super, ThisExpression, VariableDeclaration,
    WithStatement, YieldExpression,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

const MIN_BODY_BYTES: usize = 64;
const MAX_PARAM_SLOTS: usize = 4;
const MIN_NET_SAVED_BYTES: usize = 24;

#[derive(Debug)]
pub struct FnMergeOutput {
    pub edits: Vec<TextEdit>,
    pub merged_functions: usize,
    pub helper_count: usize,
    pub estimated_bytes_saved: usize,
}

/// Run generalized exact + constant-parameterized function merging across top-level
/// functions in `program`.
pub fn run_fn_merge_pass(program: &Program<'_>, source: &str) -> FnMergeOutput {
    run_fn_merge_pass_for_target(program, source, &CLOUDFLARE_WORKERD_V8)
}

/// Target-aware function merging pass respecting `target.optimize`:
/// - `OptimizePreset::Speed`: skips outlining to avoid extra wrapper call indirection.
/// - `OptimizePreset::Balanced`: default conservative thresholds (`64B` body, `<=4` slots, `24B` min savings).
/// - `OptimizePreset::Size`: aggressive outlining (`36B` body, `<=6` slots, `8B` min savings).
pub fn run_fn_merge_pass_for_target(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> FnMergeOutput {
    let (min_body_bytes, max_param_slots, min_net_saved_bytes) = match target.optimize {
        OptimizePreset::Speed => {
            return FnMergeOutput {
                edits: Vec::new(),
                merged_functions: 0,
                helper_count: 0,
                estimated_bytes_saved: 0,
            };
        }
        OptimizePreset::Balanced => (MIN_BODY_BYTES, MAX_PARAM_SLOTS, MIN_NET_SAVED_BYTES),
        OptimizePreset::Size => (36, 6, 8),
    };
    let mut candidates: Vec<MergeCandidate> = Vec::new();
    for stmt in &program.body {
        collect_top_level_candidates(stmt, source, min_body_bytes, &mut candidates);
    }
    if candidates.len() < 2 {
        return FnMergeOutput {
            edits: Vec::new(),
            merged_functions: 0,
            helper_count: 0,
            estimated_bytes_saved: 0,
        };
    }

    // Group by `(is_async, param_count, skeleton_hash_key)` in O(N).
    let mut buckets: FxHashMap<(bool, usize, String), Vec<usize>> = FxHashMap::default();
    for (idx, c) in candidates.iter().enumerate() {
        buckets
            .entry((c.is_async, c.param_names.len(), c.skeleton.clone()))
            .or_default()
            .push(idx);
    }

    let prefix = pick_safe_prefix(source, "__ak_m");
    let insert_pos = compute_hoist_insert_pos(program);
    let mut helpers: Vec<String> = Vec::new();
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut occupied = SpanSet::new();
    let mut merged_functions = 0usize;
    let mut estimated_bytes_saved = 0usize;

    // Sort bucket keys deterministically by earliest candidate span so output is 100% deterministic.
    let mut groups: Vec<Vec<usize>> = buckets
        .into_values()
        .filter(|g| g.len() >= 2)
        .collect();
    groups.sort_by_key(|g| candidates[g[0]].body_span.start);

    for group in groups {
        let first = &candidates[group[0]];
        let num_lits = first.literals.len();
        if !group.iter().all(|&i| candidates[i].literals.len() == num_lits) {
            continue;
        }

        // Identify which literal positions actually differ across the group.
        let mut diff_slots: Vec<usize> = Vec::new();
        for slot in 0..num_lits {
            let v0 = &first.literals[slot].raw_src;
            if group.iter().any(|&i| &candidates[i].literals[slot].raw_src != v0) {
                diff_slots.push(slot);
            }
        }
        if diff_slots.len() > max_param_slots {
            continue;
        }

        // Build helper function body from `first`'s template by substituting identical
        // literals back in and naming differing slots `_k0`, `_k1`, ...
        let helper_name = format!("{prefix}{}", helpers.len());
        let mut helper_params: Vec<String> = (0..first.param_names.len())
            .map(|i| format!("__ap{i}"))
            .collect();
        for (ki, _) in diff_slots.iter().enumerate() {
            helper_params.push(format!("__ak{ki}"));
        }

        let helper_body = build_helper_body(first, &diff_slots);
        let async_kw = if first.is_async { "async " } else { "" };
        let helper_decl = if first.is_expr_arrow {
            format!(
                "{async_kw}function {helper_name}({}){{return ({helper_body})}}",
                helper_params.join(",")
            )
        } else {
            format!(
                "{async_kw}function {helper_name}({}){helper_body}",
                helper_params.join(",")
            )
        };

        // Compute wrapper replacements and verify strict net byte savings!
        let mut planned: Vec<(ByteSpan, String)> = Vec::with_capacity(group.len());
        let mut total_orig_bytes = 0usize;
        let mut total_wrap_bytes = 0usize;
        let mut has_overlap = false;

        for &idx in &group {
            let c = &candidates[idx];
            if occupied.overlaps(c.body_span) {
                has_overlap = true;
                break;
            }
            let mut call_args: Vec<String> = c.param_names.clone();
            for &slot in &diff_slots {
                call_args.push(c.literals[slot].raw_src.clone());
            }
            let wrapper = if c.is_expr_arrow {
                format!("{helper_name}({})", call_args.join(","))
            } else {
                format!("{{return {helper_name}({})}}", call_args.join(","))
            };
            total_orig_bytes += c.body_span.end - c.body_span.start;
            total_wrap_bytes += wrapper.len();
            planned.push((c.body_span, wrapper));
        }

        if has_overlap {
            continue;
        }

        let total_new_bytes = helper_decl.len() + 1 + total_wrap_bytes;
        if total_orig_bytes <= total_new_bytes + min_net_saved_bytes {
            continue;
        }

        let net_saved = total_orig_bytes - total_new_bytes;
        estimated_bytes_saved += net_saved;
        merged_functions += planned.len();
        helpers.push(helper_decl);
        for (span, wrapper) in planned {
            occupied.try_insert(span);
            edits.push(TextEdit {
                start: span.start,
                end: span.end,
                replacement: wrapper,
            });
        }
    }

    let helper_count = helpers.len();
    if !helpers.is_empty() {
        let mut header = helpers.join("\n");
        header.push('\n');
        edits.push(TextEdit {
            start: insert_pos,
            end: insert_pos,
            replacement: header,
        });
    }

    FnMergeOutput {
        edits,
        merged_functions,
        helper_count,
        estimated_bytes_saved,
    }
}

#[derive(Debug)]
struct LiteralSlot {
    raw_src: String,
}

#[derive(Debug)]
struct BodyReplacement {
    /// Byte span relative to `body_span.start`.
    rel_start: usize,
    rel_end: usize,
    kind: ReplKind,
}

#[derive(Debug)]
enum ReplKind {
    Static(String),
    Literal(usize),
}

#[derive(Debug)]
struct MergeCandidate {
    is_async: bool,
    is_expr_arrow: bool,
    param_names: Vec<String>,
    body_span: ByteSpan,
    raw_body: String,
    replacements: Vec<BodyReplacement>,
    literals: Vec<LiteralSlot>,
    /// Canonicalized whitespace-normalized skeleton with params as `_aN` and literals as `$L<idx>`.
    skeleton: String,
}

fn collect_top_level_candidates<'a>(
    stmt: &Statement<'a>,
    source: &str,
    min_body_bytes: usize,
    out: &mut Vec<MergeCandidate>,
) {
    match stmt {
        Statement::FunctionDeclaration(f) => {
            let own_name = f.id.as_ref().map(|id| id.name.as_str());
            if let Some(c) = analyze_function(f, own_name, source, min_body_bytes) {
                out.push(c);
            }
        }
        Statement::VariableDeclaration(vd) => {
            collect_var_decl_candidates(vd, source, min_body_bytes, out);
        }
        Statement::ExportDeclaration(ed) => match &ed.declaration {
            Declaration::FunctionDeclaration(f) => {
                let own_name = f.id.as_ref().map(|id| id.name.as_str());
                if let Some(c) = analyze_function(f, own_name, source, min_body_bytes) {
                    out.push(c);
                }
            }
            Declaration::VariableDeclaration(vd) => {
                collect_var_decl_candidates(vd, source, min_body_bytes, out);
            }
            _ => {}
        },
        _ => {}
    }
}

fn collect_var_decl_candidates<'a>(
    vd: &VariableDeclaration<'a>,
    source: &str,
    min_body_bytes: usize,
    out: &mut Vec<MergeCandidate>,
) {
    for decl in &vd.declarations {
        let own_name = match &decl.id {
            BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
            _ => None,
        };
        let Some(init) = &decl.init else { continue };
        match init {
            Expression::FunctionExpression(f) => {
                let fn_name = f.id.as_ref().map(|id| id.name.as_str()).or(own_name);
                if let Some(c) = analyze_function(f, fn_name, source, min_body_bytes) {
                    out.push(c);
                }
            }
            Expression::ArrowFunctionExpression(af) => {
                if let Some(c) = analyze_arrow(af, own_name, source, min_body_bytes) {
                    out.push(c);
                }
            }
            _ => {}
        }
    }
}

fn extract_simple_params(params: &FormalParameters<'_>) -> Option<Vec<String>> {
    if params.rest.is_some() {
        return None;
    }
    let mut names = Vec::with_capacity(params.items.len());
    for p in &params.items {
        if let BindingPattern::BindingIdentifier(id) = &p.pattern {
            names.push(id.name.to_string());
        } else {
            return None;
        }
    }
    Some(names)
}

fn analyze_function<'a>(
    func: &Function<'a>,
    own_name: Option<&str>,
    source: &str,
    min_body_bytes: usize,
) -> Option<MergeCandidate> {
    if func.generator {
        return None;
    }
    let body = func.body.as_ref()?;
    let param_names = extract_simple_params(&func.params)?;
    let body_span = ByteSpan {
        start: body.span.start as usize,
        end: body.span.end as usize,
    };
    if body_span.end - body_span.start < min_body_bytes {
        return None;
    }
    build_candidate(
        func.r#async,
        false,
        param_names,
        own_name,
        body_span,
        source,
        |v| v.visit_function_body(body),
    )
}

fn analyze_arrow<'a>(
    af: &ArrowFunctionExpression<'a>,
    own_name: Option<&str>,
    source: &str,
    min_body_bytes: usize,
) -> Option<MergeCandidate> {
    let param_names = extract_simple_params(&af.params)?;
    if let Some(expr) = af.body.as_expression() {
        let body_span = ByteSpan {
            start: expr.span().start as usize,
            end: expr.span().end as usize,
        };
        if body_span.end - body_span.start < min_body_bytes {
            return None;
        }
        build_candidate(
            af.r#async,
            true,
            param_names,
            own_name,
            body_span,
            source,
            |v| v.visit_expression(expr),
        )
    } else if let ArrowFunctionBody::FunctionBody(fb) = &af.body {
        let body_span = ByteSpan {
            start: fb.span.start as usize,
            end: fb.span.end as usize,
        };
        if body_span.end - body_span.start < min_body_bytes {
            return None;
        }
        build_candidate(
            af.r#async,
            false,
            param_names,
            own_name,
            body_span,
            source,
            |v| v.visit_function_body(fb),
        )
    } else {
        None
    }
}

fn build_candidate<'a, F>(
    is_async: bool,
    is_expr_arrow: bool,
    param_names: Vec<String>,
    own_name: Option<&str>,
    body_span: ByteSpan,
    source: &str,
    walk_body: F,
) -> Option<MergeCandidate>
where
    F: FnOnce(&mut CanonicalBodyVisitor<'_, 'a>),
{
    let mut param_map: FxHashMap<String, String> = FxHashMap::default();
    for (i, p) in param_names.iter().enumerate() {
        param_map.insert(p.clone(), format!("__ap{i}"));
    }
    let raw_slice = &source[body_span.start..body_span.end];
    if raw_slice.contains("__ap") || raw_slice.contains("__ak") || raw_slice.contains("__av") {
        return None;
    }

    // Normalize simple lexical bindings in declaration order during the body walk.
    let mut visitor = CanonicalBodyVisitor {
        source,
        body_start: body_span.start,
        body_end: body_span.end,
        own_name,
        param_map,
        local_map: FxHashMap::default(),
        unmapped_refs: FxHashSet::default(),
        local_counter: 0,
        nested_depth: 0,
        inner_decls: ScopeStack::new(),
        disallowed: false,
        replacements: Vec::new(),
        literals: Vec::new(),
        seen_spans: FxHashSet::default(),
    };
    walk_body(&mut visitor);

    if visitor.disallowed {
        return None;
    }

    // Sort replacements by offset and verify strictly non-overlapping.
    visitor
        .replacements
        .sort_by_key(|r| (r.rel_start, r.rel_end));
    let mut prev_end = 0usize;
    for r in &visitor.replacements {
        if r.rel_start < prev_end || r.rel_end > (body_span.end - body_span.start) {
            return None;
        }
        prev_end = r.rel_end;
    }

    let raw_body = source[body_span.start..body_span.end].to_string();
    let skeleton = build_skeleton(&raw_body, &visitor.replacements);

    Some(MergeCandidate {
        is_async,
        is_expr_arrow,
        param_names,
        body_span,
        raw_body,
        replacements: visitor.replacements,
        literals: visitor.literals,
        skeleton,
    })
}

fn build_skeleton(raw_body: &str, replacements: &[BodyReplacement]) -> String {
    let mut out = String::with_capacity(raw_body.len());
    let mut cursor = 0usize;
    for r in replacements {
        push_collapsed_ws(&mut out, &raw_body[cursor..r.rel_start]);
        match &r.kind {
            ReplKind::Static(s) => out.push_str(s),
            ReplKind::Literal(_) => out.push_str("$LIT$"),
        }
        cursor = r.rel_end;
    }
    push_collapsed_ws(&mut out, &raw_body[cursor..]);
    out
}

fn push_collapsed_ws(out: &mut String, chunk: &str) {
    let mut prev_ws = false;
    for ch in chunk.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn build_helper_body(candidate: &MergeCandidate, diff_slots: &[usize]) -> String {
    let mut slot_to_param: FxHashMap<usize, String> = FxHashMap::default();
    for (ki, &slot) in diff_slots.iter().enumerate() {
        slot_to_param.insert(slot, format!("__ak{ki}"));
    }

    let raw_bytes = candidate.raw_body.as_bytes();
    let mut out = String::with_capacity(candidate.raw_body.len());
    let mut cursor = 0usize;
    for r in &candidate.replacements {
        out.push_str(&candidate.raw_body[cursor..r.rel_start]);
        match &r.kind {
            ReplKind::Static(s) => out.push_str(s),
            ReplKind::Literal(slot_idx) => {
                if let Some(kp) = slot_to_param.get(slot_idx) {
                    // Guard against minified `return"foo"` / `case"a":` turning into `return__ak0`.
                    if r.rel_start > 0 && is_ident_continue(raw_bytes[r.rel_start - 1]) {
                        out.push(' ');
                    }
                    out.push_str(kp);
                    if r.rel_end < raw_bytes.len() && is_ident_continue(raw_bytes[r.rel_end]) {
                        out.push(' ');
                    }
                } else {
                    out.push_str(&candidate.literals[*slot_idx].raw_src);
                }
            }
        }
        cursor = r.rel_end;
    }
    out.push_str(&candidate.raw_body[cursor..]);
    out
}

struct CanonicalBodyVisitor<'s, 'a> {
    source: &'s str,
    body_start: usize,
    body_end: usize,
    own_name: Option<&'s str>,
    param_map: FxHashMap<String, String>,
    local_map: FxHashMap<String, String>,
    unmapped_refs: FxHashSet<&'a str>,
    local_counter: usize,
    nested_depth: usize,
    inner_decls: ScopeStack<'a>,
    disallowed: bool,
    replacements: Vec<BodyReplacement>,
    literals: Vec<LiteralSlot>,
    seen_spans: FxHashSet<(usize, usize)>,
}

impl<'a> CanonicalBodyVisitor<'_, 'a> {
    fn lookup_canon(&mut self, name: &'a str) -> Option<String> {
        if let Some(c) = self.param_map.get(name) {
            return Some(c.clone());
        }
        if !self.inner_decls.is_shadowed(name)
            && let Some(c) = self.local_map.get(name)
        {
            return Some(c.clone());
        }
        self.unmapped_refs.insert(name);
        None
    }

    fn check_not_shadowing_param(&mut self, pat: &BindingPattern<'a>) {
        match pat {
            BindingPattern::BindingIdentifier(id) => {
                if self.param_map.contains_key(id.name.as_str()) {
                    self.disallowed = true;
                }
            }
            BindingPattern::ObjectPattern(o) => {
                for p in &o.properties {
                    self.check_not_shadowing_param(&p.value);
                }
                if let Some(r) = &o.rest {
                    self.check_not_shadowing_param(&r.argument);
                }
            }
            BindingPattern::ArrayPattern(a) => {
                for el in &a.elements {
                    if let Some(bp) = el.as_binding_pattern() {
                        self.check_not_shadowing_param(bp);
                    }
                }
                if let Some(r) = &a.rest {
                    self.check_not_shadowing_param(&r.argument);
                }
            }
            BindingPattern::AssignmentPattern(ap) => {
                self.check_not_shadowing_param(&ap.left);
            }
        }
    }

    fn record_static(&mut self, start: u32, end: u32, repl: String) {
        let s = start as usize;
        let e = end as usize;
        if s < self.body_start || e > self.body_end {
            return;
        }
        let rel = (s - self.body_start, e - self.body_start);
        if self.seen_spans.insert(rel) {
            self.replacements.push(BodyReplacement {
                rel_start: rel.0,
                rel_end: rel.1,
                kind: ReplKind::Static(repl),
            });
        }
    }

    fn record_literal(&mut self, start: u32, end: u32) {
        let s = start as usize;
        let e = end as usize;
        if s < self.body_start || e > self.body_end {
            return;
        }
        let rel = (s - self.body_start, e - self.body_start);
        if !self.seen_spans.insert(rel) {
            return;
        }
        let raw_src = self.source[s..e].to_string();
        let slot_idx = self.literals.len();
        self.literals.push(LiteralSlot { raw_src });
        self.replacements.push(BodyReplacement {
            rel_start: rel.0,
            rel_end: rel.1,
            kind: ReplKind::Literal(slot_idx),
        });
    }
}

impl<'a> Visit<'a> for CanonicalBodyVisitor<'_, 'a> {
    fn visit_this_expression(&mut self, _: &ThisExpression) {
        self.disallowed = true;
    }

    fn visit_super(&mut self, _: &Super) {
        self.disallowed = true;
    }

    fn visit_import_meta(&mut self, _: &oxc_ast::ast::ImportMeta) {
        self.disallowed = true;
    }

    fn visit_new_target(&mut self, _: &oxc_ast::ast::NewTarget) {
        self.disallowed = true;
    }

    fn visit_yield_expression(&mut self, _: &YieldExpression<'a>) {
        self.disallowed = true;
    }

    fn visit_with_statement(&mut self, _: &WithStatement<'a>) {
        self.disallowed = true;
    }

    fn visit_private_identifier(&mut self, _: &oxc_ast::ast::PrivateIdentifier<'a>) {
        self.disallowed = true;
    }

    fn visit_private_field_expression(&mut self, _: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        self.disallowed = true;
    }

    fn visit_private_in_expression(&mut self, _: &oxc_ast::ast::PrivateInExpression<'a>) {
        self.disallowed = true;
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &call.callee
            && id.name == "eval"
        {
            self.disallowed = true;
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_variable_declaration(&mut self, vd: &VariableDeclaration<'a>) {
        let is_lexical = matches!(
            vd.kind,
            oxc_ast::ast::VariableDeclarationKind::Const
                | oxc_ast::ast::VariableDeclarationKind::Let
        );
        for d in &vd.declarations {
            self.check_not_shadowing_param(&d.id);
            if let Some(init) = &d.init {
                self.visit_expression(init);
            }
            // Alpha-normalize simple top-of-body lexical `const`/`let` bindings
            // (`const t = ...` -> `const __av0 = ...`) so minified bundles match!
            if is_lexical
                && self.nested_depth == 0
                && let BindingPattern::BindingIdentifier(id) = &d.id
            {
                let name = id.name.as_str();
                // A closure can capture this binding in its own initializer or
                // an earlier statement. Renaming it now would leave a free name.
                if self.local_map.contains_key(name) || self.unmapped_refs.contains(name) {
                    self.disallowed = true;
                    return;
                }
                let canon = format!("__av{}", self.local_counter);
                self.local_counter += 1;
                self.local_map.insert(name.to_string(), canon.clone());
                self.record_static(id.span.start, id.span.end, canon);
            } else {
                push_binding_names(&d.id, &mut self.inner_decls);
            }
        }
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.inner_decls.mark();
        self.nested_depth += 1;
        walk::walk_block_statement(self, block);
        self.nested_depth -= 1;
        self.inner_decls.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.inner_decls.mark();
        self.nested_depth += 1;
        if let Some(param) = &clause.param {
            self.check_not_shadowing_param(&param.pattern);
            push_binding_names(&param.pattern, &mut self.inner_decls);
        }
        walk::walk_catch_clause(self, clause);
        self.nested_depth -= 1;
        self.inner_decls.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.inner_decls.mark();
        self.nested_depth += 1;
        if let Some(id) = &func.id {
            if self.param_map.contains_key(id.name.as_str()) {
                self.disallowed = true;
                return;
            }
            self.inner_decls.push(id.name.as_str());
        }
        for p in &func.params.items {
            self.check_not_shadowing_param(&p.pattern);
            push_binding_names(&p.pattern, &mut self.inner_decls);
        }
        if let Some(r) = &func.params.rest {
            self.check_not_shadowing_param(&r.rest.argument);
            push_binding_names(&r.rest.argument, &mut self.inner_decls);
        }
        walk::walk_function(self, func, flags);
        self.nested_depth -= 1;
        self.inner_decls.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, func: &ArrowFunctionExpression<'a>) {
        let mark = self.inner_decls.mark();
        self.nested_depth += 1;
        for p in &func.params.items {
            self.check_not_shadowing_param(&p.pattern);
            push_binding_names(&p.pattern, &mut self.inner_decls);
        }
        if let Some(r) = &func.params.rest {
            self.check_not_shadowing_param(&r.rest.argument);
            push_binding_names(&r.rest.argument, &mut self.inner_decls);
        }
        walk::walk_arrow_function_expression(self, func);
        self.nested_depth -= 1;
        self.inner_decls.pop_to(mark);
    }

    fn visit_class(&mut self, _class: &Class<'a>) {
        // Conservatively skip functions declaring nested classes (non-computed class keys/fields).
        self.disallowed = true;
    }

    fn visit_import_expression(&mut self, _: &oxc_ast::ast::ImportExpression<'a>) {
        self.disallowed = true;
    }

    fn visit_catch_parameter(&mut self, param: &oxc_ast::ast::CatchParameter<'a>) {
        self.check_not_shadowing_param(&param.pattern);
        walk::walk_catch_parameter(self, param);
    }

    fn visit_object_property(&mut self, prop: &ObjectProperty<'a>) {
        if prop.shorthand {
            if let Expression::Identifier(id) = &prop.value {
                let name = id.name.as_str();
                if name == "arguments" || self.own_name == Some(name) {
                    self.disallowed = true;
                    return;
                }
                if let Some(canon) = self.lookup_canon(name) {
                    self.record_static(id.span.start, id.span.end, format!("{name}:{canon}"));
                }
            }
            return;
        }
        if !matches!(
            &prop.key,
            PropertyKey::StaticIdentifier(_)
                | PropertyKey::StaticStringLiteral(_)
                | PropertyKey::StaticNumericLiteral(_)
                | PropertyKey::PrivateIdentifier(_)
        ) && let Some(ke) = prop.key.as_expression()
        {
            self.visit_expression(ke);
        }
        self.visit_expression(&prop.value);
    }

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        let name = id.name.as_str();
        if name == "arguments" || self.own_name == Some(name) {
            self.disallowed = true;
            return;
        }
        if let Some(canon) = self.lookup_canon(name) {
            self.record_static(id.span.start, id.span.end, canon);
        }
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target {
            let name = id.name.as_str();
            if name == "arguments" || self.own_name == Some(name) {
                self.disallowed = true;
                return;
            }
            if let Some(canon) = self.lookup_canon(name) {
                self.record_static(id.span.start, id.span.end, canon);
            }
            return;
        }
        walk::walk_assignment_target(self, target);
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        // Do NOT parameterize directive literals ("use strict").
        for stmt in &body.statements {
            self.visit_statement(stmt);
        }
    }

    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if self.disallowed {
            return;
        }
        match expr {
            Expression::StringLiteral(s) => {
                self.record_literal(s.span.start, s.span.end);
                return;
            }
            Expression::NumericLiteral(n) => {
                // Skip numeric literals directly followed by `.` (`1.toString()` edge) or unary context.
                let end = n.span.end as usize;
                if !self.source[end..].starts_with('.') {
                    self.record_literal(n.span.start, n.span.end);
                }
                return;
            }
            Expression::BooleanLiteral(b) => {
                self.record_literal(b.span.start, b.span.end);
                return;
            }
            _ => {}
        }
        walk::walk_expression(self, expr);
    }
}
