use alloyc_mir::{
    analyze_binding_in_stmts, pick_safe_prefix, push_binding_names, push_stmt_decl_names,
    unwrap_parens, AccessKey, ByteSpan, EscapeOptions, ScopeStack, SpanSet, TextEdit,
};
use oxc_ast::ast::{
    ArrayExpressionElement, AssignmentOperator, AssignmentTarget, BindingPattern, Expression,
    ForStatementInit, ForStatementLeft, ObjectPropertyKind, Program, PropertyKey,
    SimpleAssignmentTarget, Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_SROA_FIELDS: usize = 8;

#[derive(Debug)]
pub struct SroaOutput {
    pub edits: Vec<TextEdit>,
    pub scalarized_sites: usize,
}

/// Framework-agnostic Scalar Replacement of Aggregates (SROA):
/// Eliminates non-escaping local object literals (`const o = { a: e1, b: e2 }`) and
/// tuple/array literals (`const t = [e1, e2]`) inside function/block bodies by replacing
/// them with flat local variables (`let __ak_sr0 = (e1), __ak_sr1 = (e2);`) and rewriting
/// every static member read/write (`o.a`, `t[0]`) to the scalar variable.
///
/// Soundness invariants:
/// - Only targets block-scoped `const`/`let` single-declarator statements inside function
///   or inner block bodies (never top-level exports or hoisted `var`).
/// - Rejects any binding that escapes (passed to call, returned, spread, dynamically indexed,
///   `delete`'d, `in`'d, or captured by any nested closure).
/// - Rejects any binding that is reassigned or has any method calls (`o.m()` preserves `this`).
/// - Rejects any access before the declaration ends (TDZ / self-referential initializers).
/// - Rejects `__proto__`, duplicate keys, getters/setters/methods/spreads, sparse array holes,
///   optional chaining (`o?.a`), and accesses to keys not present in the literal (protects
///   inherited `Object.prototype` / `Array.prototype` properties).
/// - Preserves exact left-to-right initializer evaluation order and compound/update assignments.
pub fn run_sroa_pass(program: &Program<'_>, source: &str) -> SroaOutput {
    let prefix = pick_safe_prefix(source, "__ak_sr");
    let mut visitor = SroaVisitor {
        source,
        prefix,
        fn_depth: 0,
        next_id: 0,
        edits: Vec::new(),
        claimed: SpanSet::new(),
        scalarized_sites: 0,
    };
    visitor.visit_program(program);
    SroaOutput {
        edits: visitor.edits,
        scalarized_sites: visitor.scalarized_sites,
    }
}

enum AggregateKind {
    Object(Vec<(String, (usize, usize))>),
    Tuple(Vec<(usize, usize)>),
}

struct SroaVisitor<'a> {
    source: &'a str,
    prefix: String,
    fn_depth: usize,
    next_id: usize,
    edits: Vec<TextEdit>,
    claimed: SpanSet,
    scalarized_sites: usize,
}

impl<'a> SroaVisitor<'a> {
    fn range_overlaps(&self, start: usize, end: usize) -> bool {
        self.claimed.overlaps(ByteSpan::new(start, end))
    }

    fn extract_aggregate(&self, expr: &Expression<'a>) -> Option<AggregateKind> {
        match unwrap_parens(expr) {
            Expression::ObjectExpression(obj) => {
                if obj.properties.is_empty() || obj.properties.len() > MAX_SROA_FIELDS {
                    return None;
                }
                let mut fields = Vec::with_capacity(obj.properties.len());
                let mut seen = FxHashSet::default();
                for prop in &obj.properties {
                    let ObjectPropertyKind::ObjectProperty(p) = prop else {
                        return None;
                    };
                    let key = match &p.key {
                        PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
                        PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                        _ => return None,
                    };
                    if key == "__proto__" || !seen.insert(key.clone()) {
                        return None;
                    }
                    // Audit #17 P0.6 (`sro`): anonymous function/arrow/class expressions inside
                    // an object literal infer `.name` from the property key (`o.a.name === "a"`).
                    // Scalarizing into `let __ak_sroa0 = (() => {})` destroys inferred `.name`!
                    if matches!(
                        unwrap_parens(&p.value),
                        Expression::ArrowFunctionExpression(_)
                            | Expression::FunctionExpression(_)
                            | Expression::ClassExpression(_)
                    ) {
                        return None;
                    }
                    let span = p.value.span();
                    fields.push((key, (span.start as usize, span.end as usize)));
                }
                Some(AggregateKind::Object(fields))
            }
            Expression::ArrayExpression(arr) => {
                if arr.elements.is_empty() || arr.elements.len() > MAX_SROA_FIELDS {
                    return None;
                }
                let mut elems = Vec::with_capacity(arr.elements.len());
                for el in &arr.elements {
                    // Reject SpreadElement and Elision (sparse holes).
                    let e = el.as_expression()?;
                    let span = e.span();
                    elems.push((span.start as usize, span.end as usize));
                }
                Some(AggregateKind::Tuple(elems))
            }
            _ => None,
        }
    }

    fn process_stmt_list(&mut self, stmts: &[Statement<'a>]) {
        if self.fn_depth == 0 || stmts.len() < 2 || stmts.len() > 256 {
            return;
        }

        // Collect names declared more than once in the same statement list (e.g. legacy var)
        // to be extra conservative.
        let mut decl_counts: FxHashMap<&'a str, usize> = FxHashMap::default();
        for stmt in stmts {
            if let Statement::VariableDeclaration(vd) = stmt {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                        *decl_counts.entry(id.name.as_str()).or_insert(0) += 1;
                    }
                }
            }
        }

        for (idx, stmt) in stmts.iter().enumerate() {
            let Statement::VariableDeclaration(vd) = stmt else {
                continue;
            };
            if vd.kind == VariableDeclarationKind::Var || vd.declarations.len() != 1 {
                continue;
            }
            let decl = &vd.declarations[0];
            let BindingPattern::BindingIdentifier(id) = &decl.id else {
                continue;
            };
            let var_name = id.name.as_str();
            if decl_counts.get(var_name).copied().unwrap_or(0) != 1 {
                continue;
            }
            let Some(init) = &decl.init else {
                continue;
            };
            // Audit #17 R3 #2: Private transient array builder
            // let out = []; for (...) out = [...out, e1, ...]; -> out.push(e1, ...);
            // (52x V8 / 73x JSC; 706KB -> 6.9KB retained heap).
            if vd.kind == VariableDeclarationKind::Let
                && idx + 1 < stmts.len()
                && matches!(unwrap_parens(init), Expression::ArrayExpression(arr) if arr.elements.is_empty())
                && is_supported_builder_loop(&stmts[idx + 1])
                && self.try_lower_array_spread_append(var_name, idx, stmts)
            {
                continue;
            }
            let Some(agg) = self.extract_aggregate(init) else {
                continue;
            };

            let stmt_start = vd.span.start as usize;
            let stmt_end = vd.span.end as usize;
            if self.range_overlaps(stmt_start, stmt_end) {
                continue;
            }

            // Analyze the entire enclosing block so any reference BEFORE this declaration
            // (TDZ / self-reference / earlier closure) is detected and safely rejected.
            let report = analyze_binding_in_stmts(
                var_name,
                stmts,
                EscapeOptions {
                    forbid_closure_capture: true,
                    ignore_before: 0,
                },
            );

            if report.escaped || !report.method_calls.is_empty() {
                continue;
            }
            // Audit #17 R3 #1: Loop-carried object SROA
            // let p = { x: a, y: b }; for (...) { p = { x: e1, y: e2 }; }
            // -> parallel SSA locals with temp staging (7.27x V8 / 2.43x JSC; 0 GC allocs).
            if report.mutated {
                if vd.kind == VariableDeclarationKind::Let
                    && let AggregateKind::Object(fields) = agg
                {
                    self.try_loop_carried_object_sroa(
                        var_name,
                        vd.span,
                        fields,
                        &stmts[idx + 1..],
                        &report,
                    );
                }
                continue;
            }
            let total_uses = report.member_reads.len() + report.member_writes.len();
            if total_uses == 0 {
                continue;
            }

            // Ensure every use occurs strictly AFTER this declaration ends and does not overlap
            // any previously claimed edit range.
            let decl_end_u32 = vd.span.end;
            let all_after_and_unclaimed = report
                .member_reads
                .iter()
                .chain(report.member_writes.iter())
                .all(|acc| {
                    !acc.optional
                        && acc.span.start >= decl_end_u32
                        && !self.range_overlaps(acc.span.start as usize, acc.span.end as usize)
                });
            if !all_after_and_unclaimed {
                continue;
            }

            // Also ensure no earlier statement is a function declaration referencing `var_name`
            // (already caught by `acc.span.start >= decl_end_u32` and `forbid_closure_capture`).
            let _ = idx;

            let kw = if report.member_writes.is_empty() {
                "const"
            } else {
                "let"
            };

            match agg {
                AggregateKind::Object(fields) => {
                    let mut key_to_var: FxHashMap<String, String> = FxHashMap::default();
                    let mut scalar_decls = Vec::with_capacity(fields.len());
                    for (key, (val_start, val_end)) in &fields {
                        let sname = format!("{}{}", self.prefix, self.next_id);
                        self.next_id += 1;
                        let val_src = self.source[*val_start..*val_end].trim();
                        scalar_decls.push(format!("{sname}=({val_src})"));
                        key_to_var.insert(key.clone(), sname);
                    }

                    // Every read and write MUST hit an own literal key.
                    let all_known = report
                        .member_reads
                        .iter()
                        .chain(report.member_writes.iter())
                        .all(|acc| match &acc.key {
                            AccessKey::Prop(k) => key_to_var.contains_key(k),
                            AccessKey::Index(_) => false,
                        });
                    if !all_known {
                        continue;
                    }

                    let decl_repl = format!("{kw} {};", scalar_decls.join(","));
                    let mut pending = Vec::with_capacity(1 + total_uses);
                    pending.push((stmt_start, stmt_end, decl_repl));
                    for acc in report.member_reads.iter().chain(report.member_writes.iter()) {
                        let AccessKey::Prop(k) = &acc.key else {
                            unreachable!();
                        };
                        let sname = key_to_var[k].clone();
                        pending.push((acc.span.start as usize, acc.span.end as usize, sname));
                    }

                    for (s, e, repl) in pending {
                        self.claimed.try_insert(ByteSpan::new(s, e));
                        self.edits.push(TextEdit::new(s, e, repl));
                    }
                    self.scalarized_sites += 1;
                }
                AggregateKind::Tuple(elems) => {
                    let len = elems.len();
                    let mut idx_to_var: Vec<String> = Vec::with_capacity(len);
                    let mut scalar_decls = Vec::with_capacity(len);
                    for (val_start, val_end) in &elems {
                        let sname = format!("{}{}", self.prefix, self.next_id);
                        self.next_id += 1;
                        let val_src = self.source[*val_start..*val_end].trim();
                        scalar_decls.push(format!("{sname}=({val_src})"));
                        idx_to_var.push(sname);
                    }

                    let reads_ok = report.member_reads.iter().all(|acc| match &acc.key {
                        AccessKey::Index(i) => *i < len,
                        AccessKey::Prop(k) => k == "length",
                    });
                    let writes_ok = report.member_writes.iter().all(|acc| match &acc.key {
                        AccessKey::Index(i) => *i < len,
                        AccessKey::Prop(_) => false,
                    });
                    if !reads_ok || !writes_ok {
                        continue;
                    }

                    let decl_repl = format!("{kw} {};", scalar_decls.join(","));
                    let mut pending = Vec::with_capacity(1 + total_uses);
                    pending.push((stmt_start, stmt_end, decl_repl));
                    for acc in &report.member_reads {
                        let repl = match &acc.key {
                            AccessKey::Index(i) => idx_to_var[*i].clone(),
                            AccessKey::Prop(k) if k == "length" => len.to_string(),
                            _ => unreachable!(),
                        };
                        pending.push((acc.span.start as usize, acc.span.end as usize, repl));
                    }
                    for acc in &report.member_writes {
                        let AccessKey::Index(i) = &acc.key else {
                            unreachable!();
                        };
                        pending.push((
                            acc.span.start as usize,
                            acc.span.end as usize,
                            idx_to_var[*i].clone(),
                        ));
                    }

                    for (s, e, repl) in pending {
                        self.claimed.try_insert(ByteSpan::new(s, e));
                        self.edits.push(TextEdit::new(s, e, repl));
                    }
                    self.scalarized_sites += 1;
                }
            }
        }
    }

    fn try_loop_carried_object_sroa(
        &mut self,
        var_name: &'a str,
        decl_span: Span,
        fields: Vec<(String, (usize, usize))>,
        tail_stmts: &[Statement<'a>],
        report: &alloyc_mir::EscapeReport,
    ) {
        if report.member_reads.is_empty() && report.member_writes.is_empty() {
            return;
        }
        let expected_keys: FxHashSet<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        let mut collector = LoopCarriedReassignCollector {
            target: var_name,
            expected_keys: &expected_keys,
            scope: ScopeStack::new(),
            loop_depth: 0,
            saw_loop_reassign: false,
            reassignments: Vec::new(),
            invalid: false,
        };
        for stmt in tail_stmts {
            collector.visit_statement(stmt);
            if collector.invalid {
                return;
            }
        }
        if collector.reassignments.is_empty() || !collector.saw_loop_reassign {
            return;
        }

        let stmt_start = decl_span.start as usize;
        let stmt_end = decl_span.end as usize;
        if self.range_overlaps(stmt_start, stmt_end) {
            return;
        }
        for (r_span, _) in &collector.reassignments {
            if self.range_overlaps(r_span.start as usize, r_span.end as usize) {
                return;
            }
        }

        // Every read & write must hit a known field and occur strictly after the declaration.
        let decl_end_u32 = decl_span.end;
        for acc in report.member_reads.iter().chain(report.member_writes.iter()) {
            if acc.optional || acc.span.start < decl_end_u32 {
                return;
            }
            let AccessKey::Prop(k) = &acc.key else {
                return;
            };
            if !expected_keys.contains(k.as_str()) {
                return;
            }
        }

        // Reject if any member_write occurs inside a reassignment statement (keeps ordering simple).
        for acc in &report.member_writes {
            if collector
                .reassignments
                .iter()
                .any(|(rs, _)| acc.span.start >= rs.start && acc.span.end <= rs.end)
            {
                return;
            }
        }

        // Check all outside member accesses don't overlap claimed spans.
        let mut outside_accesses = Vec::new();
        for acc in report.member_reads.iter().chain(report.member_writes.iter()) {
            let inside_reassign = collector
                .reassignments
                .iter()
                .any(|(rs, _)| acc.span.start >= rs.start && acc.span.end <= rs.end);
            if !inside_reassign {
                if self.range_overlaps(acc.span.start as usize, acc.span.end as usize) {
                    return;
                }
                outside_accesses.push(acc);
            }
        }

        let mut key_to_var: FxHashMap<String, String> = FxHashMap::default();
        let mut scalar_decls = Vec::with_capacity(fields.len());
        for (key, (val_start, val_end)) in &fields {
            let sname = format!("{}{}", self.prefix, self.next_id);
            self.next_id += 1;
            let val_src = self.source[*val_start..*val_end].trim();
            scalar_decls.push(format!("{sname}=({val_src})"));
            key_to_var.insert(key.clone(), sname);
        }

        let mut pending: Vec<(usize, usize, String)> = Vec::new();
        pending.push((stmt_start, stmt_end, format!("let {};", scalar_decls.join(","))));

        for (r_span, r_fields) in &collector.reassignments {
            let mut temp_decls = Vec::with_capacity(r_fields.len());
            let mut assigns = Vec::with_capacity(r_fields.len());
            for (k, (vs, ve)) in r_fields {
                let tname = format!("{}{}", self.prefix, self.next_id);
                self.next_id += 1;
                // Substitute any var_name.prop reads inside this property value slice.
                let mut inner_reads: Vec<(usize, usize, &str)> = report
                    .member_reads
                    .iter()
                    .filter(|acc| (acc.span.start as usize) >= *vs && (acc.span.end as usize) <= *ve)
                    .map(|acc| {
                        let AccessKey::Prop(pk) = &acc.key else {
                            unreachable!();
                        };
                        (
                            acc.span.start as usize - *vs,
                            acc.span.end as usize - *vs,
                            key_to_var[pk].as_str(),
                        )
                    })
                    .collect();
                inner_reads.sort_by_key(|a| std::cmp::Reverse(a.0));
                let mut val_text = self.source[*vs..*ve].to_string();
                for (rel_s, rel_e, repl) in inner_reads {
                    val_text.replace_range(rel_s..rel_e, repl);
                }
                temp_decls.push(format!("{tname}=({})", val_text.trim()));
                assigns.push(format!("{}={tname}", key_to_var[k]));
            }
            let block_repl = format!(
                "{{const {};{};}}",
                temp_decls.join(","),
                assigns.join(";")
            );
            pending.push((r_span.start as usize, r_span.end as usize, block_repl));
        }

        for acc in outside_accesses {
            let AccessKey::Prop(k) = &acc.key else {
                unreachable!();
            };
            pending.push((
                acc.span.start as usize,
                acc.span.end as usize,
                key_to_var[k].clone(),
            ));
        }

        for (s, e, repl) in pending {
            self.claimed.try_insert(ByteSpan::new(s, e));
            self.edits.push(TextEdit::new(s, e, repl));
        }
        self.scalarized_sites += 1;
    }

    fn try_lower_array_spread_append(
        &mut self,
        var_name: &'a str,
        decl_idx: usize,
        stmts: &[Statement<'a>],
    ) -> bool {
        let loop_stmt = &stmts[decl_idx + 1];
        let loop_span = loop_stmt.span();
        if self.range_overlaps(loop_span.start as usize, loop_span.end as usize) {
            return false;
        }
        // Reject if var_name is referenced anywhere before its declaration.
        if stmts[..decl_idx]
            .iter()
            .any(|s| stmt_mentions_ident(s, var_name))
        {
            return false;
        }
        let mut scanner = ArraySpreadAppendScanner {
            target: var_name,
            scope: ScopeStack::new(),
            in_nested_fn: 0,
            safe: true,
            rewrites: Vec::new(),
        };
        scanner.scan_loop(loop_stmt);
        if !scanner.safe || scanner.rewrites.is_empty() {
            return false;
        }
        for &(es_span, _, _) in &scanner.rewrites {
            if self.range_overlaps(es_span.start as usize, es_span.end as usize) {
                return false;
            }
        }
        self.claimed
            .try_insert(ByteSpan::new(loop_span.start as usize, loop_span.end as usize));
        for (es_span, args_start, args_end) in scanner.rewrites {
            let args_src = self.source[args_start..args_end].trim();
            self.edits.push(TextEdit::new(
                es_span.start as usize,
                es_span.end as usize,
                format!("{var_name}.push({args_src});"),
            ));
        }
        self.scalarized_sites += 1;
        true
    }
}

type FieldSlice = (String, (usize, usize));
type ObjectReassignment = (Span, Vec<FieldSlice>);

struct LoopCarriedReassignCollector<'a, 'k> {
    target: &'a str,
    expected_keys: &'k FxHashSet<&'k str>,
    scope: ScopeStack<'a>,
    loop_depth: usize,
    saw_loop_reassign: bool,
    reassignments: Vec<ObjectReassignment>,
    invalid: bool,
}

impl<'a> Visit<'a> for LoopCarriedReassignCollector<'a, '_> {
    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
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

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        self.loop_depth += 1;
        walk::walk_for_statement(self, stmt);
        self.loop_depth -= 1;
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        self.loop_depth += 1;
        walk::walk_for_of_statement(self, stmt);
        self.loop_depth -= 1;
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        self.loop_depth += 1;
        walk::walk_for_in_statement(self, stmt);
        self.loop_depth -= 1;
        self.scope.pop_to(mark);
    }

    fn visit_while_statement(&mut self, stmt: &oxc_ast::ast::WhileStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_while_statement(self, stmt);
        self.loop_depth -= 1;
    }

    fn visit_do_while_statement(&mut self, stmt: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_do_while_statement(self, stmt);
        self.loop_depth -= 1;
    }

    fn visit_expression_statement(&mut self, es: &oxc_ast::ast::ExpressionStatement<'a>) {
        if self.invalid {
            return;
        }
        if !self.scope.is_shadowed(self.target)
            && let Expression::AssignmentExpression(assign) = unwrap_parens(&es.expression)
            && assign.operator == AssignmentOperator::Assign
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left
            && id.name.as_str() == self.target
        {
            if let Expression::ObjectExpression(obj) = unwrap_parens(&assign.right)
                && obj.properties.len() == self.expected_keys.len()
            {
                let mut fields = Vec::with_capacity(obj.properties.len());
                let mut seen = FxHashSet::default();
                let mut ok = true;
                for prop in &obj.properties {
                    let ObjectPropertyKind::ObjectProperty(p) = prop else {
                        ok = false;
                        break;
                    };
                    let key = match &p.key {
                        PropertyKey::StaticIdentifier(kid) => kid.name.as_str(),
                        PropertyKey::StringLiteral(s) => match s.value.as_str() {
                            Some(v) => v,
                            None => {
                                ok = false;
                                break;
                            }
                        },
                        _ => {
                            ok = false;
                            break;
                        }
                    };
                    if !self.expected_keys.contains(key)
                        || !seen.insert(key)
                        || matches!(
                            unwrap_parens(&p.value),
                            Expression::ArrowFunctionExpression(_)
                                | Expression::FunctionExpression(_)
                                | Expression::ClassExpression(_)
                        )
                    {
                        ok = false;
                        break;
                    }
                    let sp = p.value.span();
                    fields.push((key.to_string(), (sp.start as usize, sp.end as usize)));
                }
                if ok && seen.len() == self.expected_keys.len() {
                    // Walk the RHS to reject nested reassignments to target inside the RHS.
                    self.visit_expression(&assign.right);
                    if !self.invalid {
                        if self.loop_depth > 0 {
                            self.saw_loop_reassign = true;
                        }
                        self.reassignments.push((es.span, fields));
                    }
                    return;
                }
            }
            self.invalid = true;
            return;
        }
        walk::walk_expression_statement(self, es);
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if !self.scope.is_shadowed(self.target)
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = target
            && id.name.as_str() == self.target
        {
            self.invalid = true;
            return;
        }
        walk::walk_assignment_target(self, target);
    }

    fn visit_simple_assignment_target(&mut self, target: &SimpleAssignmentTarget<'a>) {
        if !self.scope.is_shadowed(self.target)
            && let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = target
            && id.name.as_str() == self.target
        {
            self.invalid = true;
            return;
        }
        walk::walk_simple_assignment_target(self, target);
    }
}

fn is_supported_builder_loop(stmt: &Statement<'_>) -> bool {
    matches!(
        stmt,
        Statement::ForStatement(_)
            | Statement::ForOfStatement(_)
            | Statement::ForInStatement(_)
            | Statement::WhileStatement(_)
    )
}

fn stmt_mentions_ident(stmt: &Statement<'_>, name: &str) -> bool {
    struct MentionScan<'a> {
        name: &'a str,
        found: bool,
    }
    impl<'a> Visit<'a> for MentionScan<'a> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name.as_str() == self.name {
                self.found = true;
            }
        }
    }
    let mut scan = MentionScan { name, found: false };
    scan.visit_statement(stmt);
    scan.found
}

fn expr_mentions_ident(expr: &Expression<'_>, name: &str) -> bool {
    struct ExprMention<'a> {
        name: &'a str,
        found: bool,
    }
    impl<'a> Visit<'a> for ExprMention<'a> {
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name.as_str() == self.name {
                self.found = true;
            }
        }
    }
    let mut scan = ExprMention { name, found: false };
    scan.visit_expression(expr);
    scan.found
}

struct ArraySpreadAppendScanner<'a> {
    target: &'a str,
    scope: ScopeStack<'a>,
    in_nested_fn: usize,
    safe: bool,
    rewrites: Vec<(Span, usize, usize)>,
}

impl<'a> ArraySpreadAppendScanner<'a> {
    fn scan_loop(&mut self, stmt: &Statement<'a>) {
        match stmt {
            Statement::ForStatement(f) => {
                let mark = self.scope.mark();
                if let Some(ForStatementInit::VariableDeclaration(vd)) = &f.init {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.scope);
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
                if let ForStatementLeft::VariableDeclaration(vd) = &f.left {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.scope);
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
                if let ForStatementLeft::VariableDeclaration(vd) = &f.left {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.scope);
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
            _ => self.safe = false,
        }
    }
}

impl<'a> Visit<'a> for ArraySpreadAppendScanner<'a> {
    fn visit_with_statement(&mut self, _: &oxc_ast::ast::WithStatement<'a>) {
        self.safe = false;
    }

    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        self.in_nested_fn += 1;
        walk::walk_function(self, func, flags);
        self.in_nested_fn -= 1;
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &arrow.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        self.in_nested_fn += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.in_nested_fn -= 1;
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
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

    fn visit_expression_statement(&mut self, es: &oxc_ast::ast::ExpressionStatement<'a>) {
        if !self.safe {
            return;
        }
        if self.in_nested_fn == 0
            && !self.scope.is_shadowed(self.target)
            && let Expression::AssignmentExpression(assign) = unwrap_parens(&es.expression)
            && assign.operator == AssignmentOperator::Assign
            && let AssignmentTarget::AssignmentTargetIdentifier(lhs_id) = &assign.left
            && lhs_id.name.as_str() == self.target
            && let Expression::ArrayExpression(arr) = unwrap_parens(&assign.right)
            && arr.elements.len() >= 2
            && let ArrayExpressionElement::SpreadElement(sp) = &arr.elements[0]
            && let Expression::Identifier(sp_id) = unwrap_parens(&sp.argument)
            && sp_id.name.as_str() == self.target
        {
            // Verify remaining elements are non-elision expressions that do NOT mention target or eval.
            let rest = &arr.elements[1..];
            let mut ok = true;
            for el in rest {
                match el {
                    ArrayExpressionElement::Elision(_) => {
                        ok = false;
                        break;
                    }
                    ArrayExpressionElement::SpreadElement(s) => {
                        if expr_mentions_ident(&s.argument, self.target)
                            || expr_mentions_ident(&s.argument, "eval")
                        {
                            ok = false;
                            break;
                        }
                    }
                    _ => {
                        if let Some(e) = el.as_expression() {
                            if expr_mentions_ident(e, self.target)
                                || expr_mentions_ident(e, "eval")
                            {
                                ok = false;
                                break;
                            }
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
            }
            if ok {
                let args_start = rest.first().unwrap().span().start as usize;
                let args_end = rest.last().unwrap().span().end as usize;
                self.rewrites.push((es.span, args_start, args_end));
                return;
            }
        }
        walk::walk_expression_statement(self, es);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == "eval"
            || (id.name.as_str() == self.target && !self.scope.is_shadowed(self.target))
        {
            self.safe = false;
        }
    }

    fn visit_assignment_target(&mut self, target: &AssignmentTarget<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = target
            && id.name.as_str() == self.target
            && !self.scope.is_shadowed(self.target)
        {
            self.safe = false;
            return;
        }
        walk::walk_assignment_target(self, target);
    }
}

impl<'a> Visit<'a> for SroaVisitor<'a> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        self.fn_depth += 1;
        walk::walk_function(self, func, flags);
        self.fn_depth -= 1;
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.fn_depth += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.fn_depth -= 1;
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        self.process_stmt_list(&body.statements);
        walk::walk_function_body(self, body);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        self.process_stmt_list(&block.body);
        walk::walk_block_statement(self, block);
    }
}
