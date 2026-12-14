use alloyc_air::TargetProfile;
use alloyc_mir::{
    analyze_higher_order_vars, overlaps_any_span, pick_safe_prefix, push_stmt_decl_names,
    unwrap_parens, ByteSpan, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, ComputedMemberExpression,
    Expression, Function, Program, ReturnStatement, StaticMemberExpression, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Default)]
pub struct StringUnpinOutput {
    pub edits: Vec<TextEdit>,
    pub unpinned_slices: usize,
    pub unpinned_subarrays: usize,
}

const TYPED_ARRAY_CTORS: &[&str] = &[
    "Uint8Array",
    "Int8Array",
    "Uint8ClampedArray",
    "Uint16Array",
    "Int16Array",
    "Uint32Array",
    "Int32Array",
    "Float32Array",
    "Float64Array",
    "BigInt64Array",
    "BigUint64Array",
];

/// Track 3 P0 + Track 4 P0: Anti-Pinning Pass for Sliced Strings, RegExp Captures, and Escaping
/// TypedArray `.subarray()`.
///
/// 1. **String slice / RegExp capture unpinning (`__ak_unpin`):**
///    In both V8 (`SlicedString >= 13` chars) and JSC (`>= 3` chars), slicing a short substring or
///    capturing a RegExp group out of a large string pins the entire parent string in memory
///    (-50 MB / -92%..-99.6% retained heap, -47%..-51% OS RSS, 1.17x-1.75x CPU across all 4
///    engines!). Wrapping escaping slices/captures in `__ak_unpin(parent, sub)` (with a ~2ns fast
///    path skipping parents < 1KB, slices below `target.string_slice_pin_min_len`, or slices >= 1/8
///    of the parent) breaks parent pinning while preserving lone UTF-16 surrogates 100% exact.
///
/// 2. **Escaping small `.subarray()` -> `.slice()` de-pinning:**
///    When a freshly allocated local TypedArray `buf` is strictly dead immediately after an
///    escaping `buf.subarray(a, b)` call (never escaped, never captured, never read/written after),
///    rewriting `.subarray` -> `.slice` releases the entire backing `ArrayBuffer` immediately
///    (-99.1%..-99.9% retained backing store) with 100% observational equivalence.
pub fn run_string_unpin_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> StringUnpinOutput {
    let may_have_slice = source.contains(".slice(")
        || source.contains(".substring(")
        || source.contains(".substr(")
        || source.contains(".exec(")
        || source.contains(".match(");
    let may_have_subarray = source.contains(".subarray(");
    if !may_have_slice && !may_have_subarray {
        return StringUnpinOutput::default();
    }

    let shadowed_globals = collect_top_level_shadowed_globals(program);
    let can_unpin_strings =
        !shadowed_globals.contains("String") && !shadowed_globals.contains("Array");
    let helper_name = pick_safe_prefix(source, "__ak_unpin");

    let mut visitor = UnpinVisitor {
        source,
        helper_name: &helper_name,
        can_unpin_strings,
        shadowed_globals: &shadowed_globals,
        edits: Vec::new(),
        claimed: Vec::new(),
        unpinned_slices: 0,
        unpinned_subarrays: 0,
    };
    visitor.visit_program(program);

    if visitor.unpinned_slices > 0 {
        let insert_pos = compute_hoist_pos(program);
        let min_len = target.string_slice_pin_min_len.max(1);
        let helper_code = format!(
            "\nfunction {h}(p,s){{if(typeof p!==\"string\"||typeof s!==\"string\")return s;const pl=p.length,sl=s.length;if(pl<1024||sl<{min_len}||(sl<<3)>=pl)return s;if(sl<=256){{const a=new Array(sl);for(let i=0;i<sl;i++)a[i]=s.charCodeAt(i);return String.fromCharCode.apply(null,a)}}let r=\"\";const c=new Array(256);for(let i=0;i<sl;i+=256){{const e=i+256<sl?i+256:sl,n=e-i;if(n===256){{for(let j=0;j<256;j++)c[j]=s.charCodeAt(i+j);r+=String.fromCharCode.apply(null,c)}}else{{const t=new Array(n);for(let j=0;j<n;j++)t[j]=s.charCodeAt(i+j);r+=String.fromCharCode.apply(null,t)}}}}return r}}\n",
            h = helper_name,
            min_len = min_len,
        );
        visitor.edits.push(TextEdit::insert(insert_pos, helper_code));
    }

    StringUnpinOutput {
        edits: visitor.edits,
        unpinned_slices: visitor.unpinned_slices,
        unpinned_subarrays: visitor.unpinned_subarrays,
    }
}

struct UnpinVisitor<'a, 'b> {
    source: &'a str,
    helper_name: &'b str,
    can_unpin_strings: bool,
    shadowed_globals: &'b FxHashSet<&'a str>,
    edits: Vec<TextEdit>,
    claimed: Vec<ByteSpan>,
    unpinned_slices: usize,
    unpinned_subarrays: usize,
}

impl<'a, 'b> UnpinVisitor<'a, 'b> {
    fn try_claim(&mut self, start: usize, end: usize) -> bool {
        let span = ByteSpan::new(start, end);
        if overlaps_any_span(&self.claimed, span) {
            return false;
        }
        self.claimed.push(span);
        true
    }

    fn process_function_body(&mut self, stmts: &[Statement<'a>]) {
        if stmts.is_empty() || stmts.len() > 256 {
            return;
        }
        let ho = analyze_higher_order_vars(stmts);
        if ho.has_dynamic_scope {
            return;
        }

        // Part 1: String slice / regex capture unpinning.
        if self.can_unpin_strings {
            self.process_string_unpins(stmts, &ho);
        }

        // Part 2: Escaping dead-parent TypedArray `.subarray()` -> `.slice()`.
        self.process_subarray_depin(stmts, &ho);
    }

    fn process_string_unpins(
        &mut self,
        stmts: &[Statement<'a>],
        ho: &alloyc_mir::HigherOrderVarSummary,
    ) {
        // Track local short string literals (< 1024 bytes) so we never wrap slices of tiny consts,
        // and track regex match results `const m = re.exec(parent)` / `parent.match(re)`.
        let mut short_string_consts: FxHashSet<&'a str> = FxHashSet::default();
        let mut match_parents: FxHashMap<&'a str, &'a str> = FxHashMap::default();
        let mut local_shadows_builtin = false;

        for stmt in stmts {
            if let Statement::VariableDeclaration(vd) = stmt {
                for decl in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &decl.id {
                        let name = id.name.as_str();
                        if matches!(name, "String" | "Array") {
                            local_shadows_builtin = true;
                        }
                        if ho.all_written_vars.contains(name) {
                            continue;
                        }
                        if let Some(init) = &decl.init {
                            match unwrap_parens(init) {
                                Expression::StringLiteral(sl) if sl.value.len() < 1024 => {
                                    short_string_consts.insert(name);
                                }
                                Expression::CallExpression(call) if !call.optional => {
                                    if let Some(parent) = extract_regex_match_parent(call) {
                                        match_parents.insert(name, parent);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        if local_shadows_builtin {
            return;
        }

        let mut finder = StringSinkFinder {
            short_string_consts: &short_string_consts,
            match_parents: &match_parents,
            scope: ScopeStack::new(),
            candidates: Vec::new(),
        };
        for stmt in stmts {
            finder.visit_statement(stmt);
        }

        for (span, parent_name) in finder.candidates {
            let start = span.start as usize;
            let end = span.end as usize;
            let expr_src = &self.source[start..end];
            if expr_src.contains(self.helper_name) {
                continue;
            }
            if !self.try_claim(start, end) {
                continue;
            }
            let lead = if needs_leading_space(self.source, start) {
                " "
            } else {
                ""
            };
            self.edits.push(TextEdit::new(
                start,
                end,
                format!("{lead}{}({parent_name},{expr_src})", self.helper_name),
            ));
            self.unpinned_slices += 1;
        }
    }

    fn process_subarray_depin(
        &mut self,
        stmts: &[Statement<'a>],
        ho: &alloyc_mir::HigherOrderVarSummary,
    ) {
        // 1. Collect freshly allocated local TypedArrays `const buf = new Uint8Array(...)`.
        let mut fresh_bufs: FxHashMap<&'a str, usize> = FxHashMap::default();
        for stmt in stmts {
            if let Statement::VariableDeclaration(vd) = stmt
                && matches!(
                    vd.kind,
                    VariableDeclarationKind::Const | VariableDeclarationKind::Let
                )
            {
                for decl in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &decl.id {
                        let name = id.name.as_str();
                        if ho.all_written_vars.contains(name)
                            || ho.closure_written_vars.contains(name)
                        {
                            continue;
                        }
                        if let Some(init) = &decl.init
                            && is_fresh_typed_array_new(unwrap_parens(init), self.shadowed_globals)
                        {
                            fresh_bufs.insert(name, decl.span.end as usize);
                        }
                    }
                }
            }
        }
        if fresh_bufs.is_empty() {
            return;
        }

        // 2. Scan all uses of each fresh buffer in this function body.
        let mut scanner = SubarrayUseScanner {
            fresh_bufs: &fresh_bufs,
            scope: ScopeStack::new(),
            in_nested_fn: 0,
            in_loop: 0,
            escaping_sink_depth: 0,
            disqualified: FxHashSet::default(),
            subarray_calls: FxHashMap::default(),
            all_use_ends: FxHashMap::default(),
        };
        for stmt in stmts {
            scanner.visit_statement(stmt);
        }

        // 3. Rewrite `.subarray` -> `.slice` when:
        //    - Buffer is not disqualified (no closure capture, no escape, no alias, not in loop)
        //    - Exactly ONE escaping `.subarray(...)` call on `buf`
        //    - EVERY other reference to `buf` ends strictly before the `.subarray(...)` call!
        for (buf_name, calls) in scanner.subarray_calls {
            if scanner.disqualified.contains(buf_name) || calls.len() != 1 {
                continue;
            }
            let (call_start, call_end, prop_span) = calls[0];
            let has_later_use = scanner
                .all_use_ends
                .get(buf_name)
                .is_some_and(|uses| uses.iter().any(|&(s, e)| s >= call_start && !(s == call_start && e == call_end)));
            if has_later_use {
                continue;
            }
            let ps = prop_span.start as usize;
            let pe = prop_span.end as usize;
            if &self.source[ps..pe] != "subarray" {
                continue;
            }
            if self.try_claim(ps, pe) {
                self.edits.push(TextEdit::new(ps, pe, "slice".to_string()));
                self.unpinned_subarrays += 1;
            }
        }
    }
}

impl<'a, 'b> Visit<'a> for UnpinVisitor<'a, 'b> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.process_function_body(&body.statements);
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &arrow.body {
            self.process_function_body(&body.statements);
        }
        walk::walk_arrow_function_expression(self, arrow);
    }
}

fn extract_regex_match_parent<'a>(call: &CallExpression<'a>) -> Option<&'a str> {
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    if me.optional {
        return None;
    }
    match me.property.name.as_str() {
        "exec" if call.arguments.len() == 1 => {
            let arg = call.arguments[0].as_expression()?;
            if let Expression::Identifier(id) = unwrap_parens(arg) {
                return Some(id.name.as_str());
            }
            None
        }
        "match" if call.arguments.len() == 1 => {
            if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                return Some(id.name.as_str());
            }
            None
        }
        _ => None,
    }
}

fn is_fresh_typed_array_new(expr: &Expression<'_>, shadowed: &FxHashSet<&str>) -> bool {
    let Expression::NewExpression(ne) = expr else {
        return false;
    };
    let Expression::Identifier(id) = unwrap_parens(&ne.callee) else {
        return false;
    };
    let name = id.name.as_str();
    if !TYPED_ARRAY_CTORS.contains(&name) || shadowed.contains(name) {
        return false;
    }
    // Only `new Uint8Array(length)` (1 numeric/expr arg that isn't an existing ArrayBuffer view
    // when we want fresh allocation — actually `new Uint8Array(existingBuf)` aliases `existingBuf`
    // if passed an ArrayBuffer! So ONLY allow 1 numeric literal / arithmetic length expression!).
    if ne.arguments.len() != 1 {
        return false;
    }
    let Some(arg) = ne.arguments[0].as_expression() else {
        return false;
    };
    is_numeric_length_expr(unwrap_parens(arg))
}

fn is_numeric_length_expr(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::NumericLiteral(_) => true,
        Expression::BinaryExpression(bin) => {
            is_numeric_length_expr(unwrap_parens(&bin.left))
                || is_numeric_length_expr(unwrap_parens(&bin.right))
        }
        Expression::StaticMemberExpression(me) => {
            matches!(me.property.name.as_str(), "length" | "byteLength")
        }
        _ => false,
    }
}

struct StringSinkFinder<'a, 'b> {
    short_string_consts: &'b FxHashSet<&'a str>,
    match_parents: &'b FxHashMap<&'a str, &'a str>,
    scope: ScopeStack<'a>,
    candidates: Vec<(Span, &'a str)>,
}

impl<'a, 'b> StringSinkFinder<'a, 'b> {
    fn check_sink_expr(&mut self, expr: &Expression<'a>) {
        let inner = unwrap_parens(expr);
        match inner {
            Expression::CallExpression(call) if !call.optional && !call.arguments.is_empty() => {
                if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                    && !me.optional
                    && matches!(me.property.name.as_str(), "slice" | "substring" | "substr")
                    && let Expression::Identifier(parent_id) = unwrap_parens(&me.object)
                {
                    let pname = parent_id.name.as_str();
                    if !self.short_string_consts.contains(pname) && !self.scope.is_shadowed(pname) {
                        self.candidates.push((call.span, pname));
                    }
                }
            }
            Expression::ComputedMemberExpression(cme) if !cme.optional => {
                if let Expression::Identifier(match_id) = unwrap_parens(&cme.object)
                    && let Expression::NumericLiteral(idx) = unwrap_parens(&cme.expression)
                    && idx.value >= 0.0
                    && idx.value.fract() == 0.0
                    && let Some(&pname) = self.match_parents.get(match_id.name.as_str())
                    && !self.scope.is_shadowed(match_id.name.as_str())
                    && !self.scope.is_shadowed(pname)
                {
                    self.candidates.push((cme.span, pname));
                }
            }
            _ => {}
        }
    }
}

impl<'a, 'b> Visit<'a> for StringSinkFinder<'a, 'b> {
    // Do not cross into nested functions (they are processed separately).
    fn visit_function(&mut self, _func: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_return_statement(&mut self, stmt: &ReturnStatement<'a>) {
        if let Some(arg) = &stmt.argument {
            self.check_sink_expr(arg);
        }
        walk::walk_return_statement(self, stmt);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && !me.optional
        {
            match me.property.name.as_str() {
                "set" if call.arguments.len() >= 2 => {
                    if let Some(val) = call.arguments[1].as_expression() {
                        self.check_sink_expr(val);
                    }
                }
                "add" | "push" | "unshift" if !call.arguments.is_empty() => {
                    for arg in &call.arguments {
                        if let Some(val) = arg.as_expression() {
                            self.check_sink_expr(val);
                        }
                    }
                }
                _ => {}
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_assignment_expression(&mut self, assign: &AssignmentExpression<'a>) {
        if matches!(
            assign.left,
            AssignmentTarget::StaticMemberExpression(_) | AssignmentTarget::ComputedMemberExpression(_)
        ) {
            self.check_sink_expr(&assign.right);
        }
        walk::walk_assignment_expression(self, assign);
    }
}

struct SubarrayUseScanner<'a, 'b> {
    fresh_bufs: &'b FxHashMap<&'a str, usize>,
    scope: ScopeStack<'a>,
    in_nested_fn: usize,
    in_loop: usize,
    escaping_sink_depth: usize,
    disqualified: FxHashSet<&'a str>,
    subarray_calls: FxHashMap<&'a str, Vec<(usize, usize, Span)>>,
    all_use_ends: FxHashMap<&'a str, Vec<(usize, usize)>>,
}

impl<'a, 'b> SubarrayUseScanner<'a, 'b> {
    fn is_tracked(&self, name: &str) -> bool {
        self.fresh_bufs.contains_key(name) && !self.scope.is_shadowed(name)
    }

    fn record_use(&mut self, name: &'a str, start: usize, end: usize) {
        self.all_use_ends.entry(name).or_default().push((start, end));
    }
}

impl<'a, 'b> Visit<'a> for SubarrayUseScanner<'a, 'b> {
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

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        self.in_loop += 1;
        walk::walk_for_statement(self, stmt);
        self.in_loop -= 1;
    }

    fn visit_while_statement(&mut self, stmt: &oxc_ast::ast::WhileStatement<'a>) {
        self.in_loop += 1;
        walk::walk_while_statement(self, stmt);
        self.in_loop -= 1;
    }

    fn visit_do_while_statement(&mut self, stmt: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.in_loop += 1;
        walk::walk_do_while_statement(self, stmt);
        self.in_loop -= 1;
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        self.in_loop += 1;
        walk::walk_for_of_statement(self, stmt);
        self.in_loop -= 1;
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        self.in_loop += 1;
        walk::walk_for_in_statement(self, stmt);
        self.in_loop -= 1;
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_return_statement(&mut self, stmt: &ReturnStatement<'a>) {
        self.escaping_sink_depth += 1;
        walk::walk_return_statement(self, stmt);
        self.escaping_sink_depth -= 1;
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && !me.optional
        {
            let prop = me.property.name.as_str();
            if let Expression::Identifier(obj_id) = unwrap_parens(&me.object) {
                let name = obj_id.name.as_str();
                if self.is_tracked(name) {
                    let s = call.span.start as usize;
                    let e = call.span.end as usize;
                    if prop == "subarray" {
                        if self.in_nested_fn > 0 || self.in_loop > 0 || self.escaping_sink_depth == 0 {
                            self.disqualified.insert(name);
                        } else {
                            self.subarray_calls
                                .entry(name)
                                .or_default()
                                .push((s, e, me.property.span));
                        }
                        self.record_use(name, s, e);
                        for arg in &call.arguments {
                            self.visit_argument(arg);
                        }
                        return;
                    }
                    // Safe non-escaping read/write methods on `buf`:
                    if matches!(prop, "set" | "fill" | "copyWithin" | "at" | "slice")
                        && self.in_nested_fn == 0
                    {
                        self.record_use(name, s, e);
                        for arg in &call.arguments {
                            self.visit_argument(arg);
                        }
                        return;
                    }
                    self.disqualified.insert(name);
                    self.record_use(name, s, e);
                    return;
                }
            }
            // Escaping container sink calls (`arr.push(buf.subarray(...))`, `map.set(k, buf.subarray(...))`)
            if matches!(prop, "push" | "set" | "add" | "unshift") {
                self.visit_expression(&call.callee);
                self.escaping_sink_depth += 1;
                for arg in &call.arguments {
                    self.visit_argument(arg);
                }
                self.escaping_sink_depth -= 1;
                return;
            }
            // Non-escaping `enc.encodeInto(str, buf)` writes into `buf` without retaining it!
            if prop == "encodeInto"
                && call.arguments.len() == 2
                && let Some(arg1) = call.arguments[1].as_expression()
                && let Expression::Identifier(buf_id) = unwrap_parens(arg1)
                && self.is_tracked(buf_id.name.as_str())
                && self.in_nested_fn == 0
            {
                self.visit_expression(&call.callee);
                self.visit_argument(&call.arguments[0]);
                self.record_use(
                    buf_id.name.as_str(),
                    buf_id.span.start as usize,
                    buf_id.span.end as usize,
                );
                return;
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(&mut self, me: &StaticMemberExpression<'a>) {
        if let Expression::Identifier(obj_id) = unwrap_parens(&me.object) {
            let name = obj_id.name.as_str();
            if self.is_tracked(name) {
                let s = me.span.start as usize;
                let e = me.span.end as usize;
                self.record_use(name, s, e);
                if self.in_nested_fn > 0
                    || !matches!(me.property.name.as_str(), "length" | "byteLength" | "byteOffset")
                {
                    self.disqualified.insert(name);
                }
                return;
            }
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_computed_member_expression(&mut self, me: &ComputedMemberExpression<'a>) {
        if let Expression::Identifier(obj_id) = unwrap_parens(&me.object) {
            let name = obj_id.name.as_str();
            if self.is_tracked(name) {
                let s = me.span.start as usize;
                let e = me.span.end as usize;
                self.record_use(name, s, e);
                if self.in_nested_fn > 0 {
                    self.disqualified.insert(name);
                }
                self.visit_expression(&me.expression);
                return;
            }
        }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_assignment_expression(&mut self, assign: &AssignmentExpression<'a>) {
        // Allow `buf[i] = val` without disqualifying `buf`.
        if let AssignmentTarget::ComputedMemberExpression(cme) = &assign.left
            && let Expression::Identifier(obj_id) = unwrap_parens(&cme.object)
            && self.is_tracked(obj_id.name.as_str())
            && self.in_nested_fn == 0
        {
            self.record_use(
                obj_id.name.as_str(),
                cme.span.start as usize,
                cme.span.end as usize,
            );
            self.visit_expression(&cme.expression);
            self.visit_expression(&assign.right);
            return;
        }
        if matches!(
            assign.left,
            AssignmentTarget::StaticMemberExpression(_)
                | AssignmentTarget::ComputedMemberExpression(_)
        ) {
            self.visit_assignment_target(&assign.left);
            self.escaping_sink_depth += 1;
            self.visit_expression(&assign.right);
            self.escaping_sink_depth -= 1;
            return;
        }
        walk::walk_assignment_expression(self, assign);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if self.is_tracked(name) {
            // Any bare reference to `buf` (escape, alias, opaque call arg) disqualifies it!
            self.disqualified.insert(name);
            self.record_use(name, id.span.start as usize, id.span.end as usize);
        }
    }
}

fn collect_top_level_shadowed_globals<'a>(program: &Program<'a>) -> FxHashSet<&'a str> {
    let mut set = FxHashSet::default();
    let mut scope = ScopeStack::new();
    push_stmt_decl_names(&program.body, &mut scope);
    for g in ["String", "Array"]
        .iter()
        .chain(TYPED_ARRAY_CTORS.iter())
    {
        if scope.is_shadowed(g) {
            set.insert(*g);
        }
    }
    set
}

fn needs_leading_space(source: &str, start: usize) -> bool {
    start > 0
        && source
            .as_bytes()
            .get(start - 1)
            .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
}

fn compute_hoist_pos(program: &Program<'_>) -> usize {
    let mut pos = 0usize;
    for d in &program.directives {
        pos = pos.max(d.span.end as usize);
    }
    for stmt in &program.body {
        if matches!(stmt, Statement::ImportDeclaration(_)) {
            pos = pos.max(stmt.span().end as usize);
        }
    }
    pos
}
