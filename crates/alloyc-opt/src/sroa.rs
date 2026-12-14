use alloyc_mir::{
    analyze_binding_in_stmts, pick_safe_prefix, unwrap_parens, AccessKey, EscapeOptions, TextEdit,
};
use oxc_ast::ast::{
    BindingPattern, Expression, ObjectPropertyKind, Program, PropertyKey, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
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
        claimed_ranges: Vec::new(),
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
    claimed_ranges: Vec<(usize, usize)>,
    scalarized_sites: usize,
}

impl<'a> SroaVisitor<'a> {
    fn range_overlaps(&self, start: usize, end: usize) -> bool {
        self.claimed_ranges
            .iter()
            .any(|&(s, e)| start < e && s < end)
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

            if report.escaped || report.mutated || !report.method_calls.is_empty() {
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
                        self.claimed_ranges.push((s, e));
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
                        self.claimed_ranges.push((s, e));
                        self.edits.push(TextEdit::new(s, e, repl));
                    }
                    self.scalarized_sites += 1;
                }
            }
        }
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
