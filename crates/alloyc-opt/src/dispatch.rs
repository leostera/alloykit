use alloyc_air::{StringDispatchMode, TargetProfile};
use alloyc_mir::{
    get_static_string, overlaps_any_span, pick_safe_prefix, unwrap_parens, ByteSpan, TextEdit,
};
use oxc_ast::ast::{
    BinaryOperator, Declaration, Expression, IfStatement, Program, Statement, SwitchStatement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::FxHashSet;

#[derive(Debug)]
pub struct DispatchOutput {
    pub edits: Vec<TextEdit>,
    pub lowered_sites: usize,
}

/// Framework-agnostic TargetProfile-tuned string `switch` dispatch lowering:
/// Converts string-keyed `switch (disc)` statements with `>= target.string_dispatch_threshold`
/// distinct string literal cases inside functions into an O(1) hoisted lookup table + integer
/// `switch` (compiling to a native machine-code jump table in V8 and JSC):
///   - `NullProtoIntSwitch` (V8 / workerd / Chromium / Node):
///     `const __ak_dt0 = /* @__PURE__ */ Object.assign(Object.create(null), { "a": 0, ... });`
///     `let __ak_dk0 = disc; switch (typeof __ak_dk0 === "string" ? __ak_dt0[__ak_dk0] : -1) { case 0: ... }`
///   - `MapIntSwitch` (JSC / Bun / Safari):
///     `const __ak_dt0 = /* @__PURE__ */ new Map([["a", 0], ...]);`
///     `switch (__ak_dt0.get(disc)) { case 0: ... }`
///
/// Soundness invariants:
/// - Only transforms `switch` statements inside functions (amortizing the module-hoisted table).
/// - Requires every non-default case test to be a static string literal with zero duplicates.
/// - Preserves exact single evaluation of `disc`, exact `===` non-coercing semantics (`typeof === "string"`
///   for null-proto objects; `Map.prototype.get` uses SameValueZero with zero coercion), exact
///   prototype-pollution safety (`Object.create(null)` + computed `["__proto__"]` key), and exact
///   case body / fallthrough / `break` / `continue` / `return` / `await` / `yield` semantics
///   because case bodies are never rewritten.
/// - Bails if `Object` (for `NullProtoIntSwitch`) or `Map` (for `MapIntSwitch`) is shadowed at
///   module top-level, or if the `switch` is directly attached to a label when a `let` binding
///   must be prepended.
pub fn run_dispatch_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> DispatchOutput {
    if !source.contains("switch") && !source.contains("else") {
        return DispatchOutput {
            edits: Vec::new(),
            lowered_sites: 0,
        };
    }

    let top_decls = collect_top_level_decls(program);
    match target.string_dispatch_mode {
        StringDispatchMode::Native => {
            // JSC's native C++ `op_switch_string` beats lookup tables up to 48+ arms!
            // Still allow Gleam `if/else if` -> native `switch` lowering when `else` exists.
            if !source.contains("else") {
                return DispatchOutput {
                    edits: Vec::new(),
                    lowered_sites: 0,
                };
            }
        }
        StringDispatchMode::NullProtoIntSwitch if top_decls.contains("Object") => {
            return DispatchOutput {
                edits: Vec::new(),
                lowered_sites: 0,
            };
        }
        StringDispatchMode::MapIntSwitch if top_decls.contains("Map") => {
            return DispatchOutput {
                edits: Vec::new(),
                lowered_sites: 0,
            };
        }
        _ => {}
    }

    let table_prefix = pick_safe_prefix(source, "__ak_dt");
    let key_prefix = pick_safe_prefix(source, "__ak_dk");
    // Browser targets pay cold-load parse + module-eval allocation cost for every hoisted table;
    // only lower large string switches (>= 24 arms) on browsers, while server/worker runtimes
    // amortize startup tables across many requests at `target.string_dispatch_threshold`.
    let is_browser = matches!(target.triple, "google-chromium-v8" | "apple-webkit-jsc");
    let min_arms = if is_browser {
        target.string_dispatch_threshold.max(24)
    } else {
        target.string_dispatch_threshold.max(8)
    };

    let mut visitor = DispatchVisitor {
        source,
        target,
        min_arms,
        table_prefix,
        key_prefix,
        fn_depth: 0,
        next_id: 0,
        hoisted_decls: Vec::new(),
        edits: Vec::new(),
        occupied: Vec::new(),
        lowered_sites: 0,
    };
    visitor.visit_program(program);

    if visitor.edits.is_empty() {
        return DispatchOutput {
            edits: Vec::new(),
            lowered_sites: 0,
        };
    }

    // Insert hoisted dispatch tables after directives & top-level `import` declarations.
    let mut insert_at = program
        .directives
        .last()
        .map_or(0usize, |d| d.span.end as usize);
    for stmt in &program.body {
        if let Statement::ImportDeclaration(imp) = stmt {
            insert_at = insert_at.max(imp.span.end as usize);
        }
    }

    let mut decl_block = String::from("\n");
    for decl in &visitor.hoisted_decls {
        decl_block.push_str(decl);
        decl_block.push('\n');
    }
    visitor.edits.push(TextEdit::insert(insert_at, decl_block));

    DispatchOutput {
        edits: visitor.edits,
        lowered_sites: visitor.lowered_sites,
    }
}

fn collect_top_level_decls<'a>(program: &Program<'a>) -> FxHashSet<&'a str> {
    let mut out = FxHashSet::default();
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_pat_names(&d.id, &mut out);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out.insert(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    out.insert(id.name.as_str());
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        out.insert(s.local().name.as_str());
                    }
                }
            }
            Statement::ExportDeclaration(ed) => match &ed.declaration {
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        collect_pat_names(&d.id, &mut out);
                    }
                }
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        out.insert(id.name.as_str());
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        out.insert(id.name.as_str());
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    out
}

fn collect_pat_names<'a>(
    pat: &oxc_ast::ast::BindingPattern<'a>,
    out: &mut FxHashSet<&'a str>,
) {
    match pat {
        oxc_ast::ast::BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str());
        }
        oxc_ast::ast::BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_pat_names(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_pat_names(&r.argument, out);
            }
        }
        oxc_ast::ast::BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_pat_names(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_pat_names(&r.argument, out);
            }
        }
        oxc_ast::ast::BindingPattern::AssignmentPattern(a) => collect_pat_names(&a.left, out),
    }
}

struct DispatchVisitor<'a> {
    source: &'a str,
    target: &'a TargetProfile,
    min_arms: usize,
    table_prefix: String,
    key_prefix: String,
    fn_depth: usize,
    next_id: usize,
    hoisted_decls: Vec<String>,
    edits: Vec<TextEdit>,
    occupied: Vec<ByteSpan>,
    lowered_sites: usize,
}

impl<'a> DispatchVisitor<'a> {
    fn try_lower_switch(&mut self, sw: &SwitchStatement<'a>, in_stmt_list: bool) {
        if self.fn_depth == 0
            || matches!(self.target.string_dispatch_mode, StringDispatchMode::Native)
            || sw.cases.len() < self.min_arms
        {
            return;
        }
        let sw_span = ByteSpan {
            start: sw.span.start as usize,
            end: sw.span.end as usize,
        };
        if overlaps_any_span(&self.occupied, sw_span) {
            return;
        }

        // Collect all static string cases; bail on any non-string or duplicate case test.
        let mut entries: Vec<(String, usize, usize, usize)> = Vec::new(); // (key, test_start, test_end, id)
        let mut seen: FxHashSet<String> = FxHashSet::default();
        for case in &sw.cases {
            let Some(test) = &case.test else {
                continue;
            };
            let Some(key) = get_static_string(test) else {
                return;
            };
            if !seen.insert(key.clone()) {
                return;
            }
            let span = test.span();
            let arm_id = entries.len();
            entries.push((key, span.start as usize, span.end as usize, arm_id));
        }

        if entries.len() < self.min_arms {
            return;
        }

        let disc_span = sw.discriminant.span();
        let disc_start = disc_span.start as usize;
        let disc_end = disc_span.end as usize;
        let disc_src = &self.source[disc_start..disc_end];

        let id = self.next_id;
        let table_var = format!("{}{id}", self.table_prefix);

        match self.target.string_dispatch_mode {
            StringDispatchMode::Native => return,
            StringDispatchMode::NullProtoIntSwitch => {
                // Prepending `let __ak_dkN = <disc>;` requires statement-list position (not bare
                // `if (c) switch (...)` or `lbl: switch (...)`).
                if !in_stmt_list {
                    return;
                }
                let key_var = format!("{}{id}", self.key_prefix);
                let mut props = Vec::with_capacity(entries.len());
                for (key, _, _, arm_id) in &entries {
                    let quoted = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
                    if key == "__proto__" {
                        props.push(format!("[{quoted}]:{arm_id}"));
                    } else {
                        props.push(format!("{quoted}:{arm_id}"));
                    }
                }
                self.hoisted_decls.push(format!(
                    "const {table_var}=/* @__PURE__ */Object.assign(Object.create(null),{{{}}});",
                    props.join(",")
                ));

                self.edits.push(TextEdit::insert(
                    sw.span.start as usize,
                    format!("let {key_var}=({disc_src});"),
                ));
                self.edits.push(TextEdit::new(
                    disc_start,
                    disc_end,
                    format!("typeof {key_var}===\"string\"?{table_var}[{key_var}]:-1"),
                ));
            }
            StringDispatchMode::MapIntSwitch => {
                // `Map.get(disc)` evaluates `disc` exactly once with SameValueZero (zero coercion!).
                let mut pairs = Vec::with_capacity(entries.len());
                for (key, _, _, arm_id) in &entries {
                    let quoted = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
                    pairs.push(format!("[{quoted},{arm_id}]"));
                }
                self.hoisted_decls.push(format!(
                    "const {table_var}=/* @__PURE__ */new Map([{}]);",
                    pairs.join(",")
                ));
                let arg = match &sw.discriminant {
                    Expression::SequenceExpression(_) => format!("({disc_src})"),
                    _ => disc_src.to_string(),
                };
                self.edits.push(TextEdit::new(
                    disc_start,
                    disc_end,
                    format!("{table_var}.get({arg})"),
                ));
            }
        }

        for (_, test_start, test_end, arm_id) in entries {
            // Leading space prevents `case"foo":` / `case`foo`:` from gluing into `case0:`!
            self.edits
                .push(TextEdit::new(test_start, test_end, format!(" {arm_id}")));
        }

        self.occupied.push(sw_span);
        self.next_id += 1;
        self.lowered_sites += 1;
    }

    /// Gleam-inspired decision-tree lowering for chained discriminated-union `if/else if`
    /// chains on a single pure discriminant (`x === "a"`):
    /// lowers `>= min_arms` distinct string-equality arms into an O(1) hoisted lookup table
    /// + integer `switch` (preserving `else` as `default:`, and bailing if any arm contains
    ///   an unlabeled `break` that would target an enclosing loop!).
    fn try_lower_if_chain<'b>(&mut self, ifs: &'b IfStatement<'a>, in_stmt_list: bool) {
        if self.fn_depth == 0 || !in_stmt_list {
            return;
        }
        let if_span = ByteSpan {
            start: ifs.span.start as usize,
            end: ifs.span.end as usize,
        };
        if overlaps_any_span(&self.occupied, if_span) {
            return;
        }
        let mut disc_src: Option<&'a str> = None;
        let mut arms: Vec<(String, &'b Statement<'a>)> = Vec::new();
        let mut seen: FxHashSet<String> = FxHashSet::default();
        let mut fallback: Option<&'b Statement<'a>> = None;

        let mut cur: Option<&'b IfStatement<'a>> = Some(ifs);
        while let Some(node) = cur {
            let Some((d_src, lit)) = match_pure_disc_str_eq(&node.test, self.source) else {
                return;
            };
            if let Some(expected) = disc_src {
                if expected != d_src {
                    return;
                }
            } else {
                disc_src = Some(d_src);
            }
            if !seen.insert(lit.clone()) {
                return;
            }
            if stmt_has_unlabeled_break(&node.consequent) {
                return;
            }
            arms.push((lit, &node.consequent));
            match &node.alternate {
                Some(Statement::IfStatement(next_if)) => cur = Some(next_if),
                Some(other) => {
                    if stmt_has_unlabeled_break(other) {
                        return;
                    }
                    fallback = Some(other);
                    cur = None;
                }
                None => cur = None,
            }
        }

        // On `Native` targets (JSC), lower `if (x === "a") ... else if ...` directly into a
        // native `switch (x)` so JSC's C++ `op_switch_string` jump table fires (zero Map overhead!).
        let min_if_arms = if matches!(self.target.string_dispatch_mode, StringDispatchMode::Native) {
            4
        } else {
            self.min_arms
        };
        if arms.len() < min_if_arms {
            return;
        }
        let Some(disc) = disc_src else { return };

        let id = self.next_id;
        let table_var = format!("{}{id}", self.table_prefix);
        let mut out = String::new();

        match self.target.string_dispatch_mode {
            StringDispatchMode::Native => {
                out.push_str(&format!("switch({disc}){{"));
                for (key, cons) in &arms {
                    let quoted = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
                    let cspan = cons.span();
                    let csrc = &self.source[cspan.start as usize..cspan.end as usize];
                    out.push_str(&format!("case {quoted}:{{{csrc}}}break;"));
                }
                if let Some(fb) = fallback {
                    let fspan = fb.span();
                    let fsrc = &self.source[fspan.start as usize..fspan.end as usize];
                    out.push_str(&format!("default:{{{fsrc}}}"));
                }
                out.push('}');
                self.occupied.push(if_span);
                self.edits.push(TextEdit::new(
                    ifs.span.start as usize,
                    ifs.span.end as usize,
                    out,
                ));
                self.next_id += 1;
                self.lowered_sites += 1;
                return;
            }
            StringDispatchMode::NullProtoIntSwitch => {
                let key_var = format!("{}{id}", self.key_prefix);
                let mut props = Vec::with_capacity(arms.len());
                for (arm_id, (key, _)) in arms.iter().enumerate() {
                    let quoted = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
                    if key == "__proto__" {
                        props.push(format!("[{quoted}]:{arm_id}"));
                    } else {
                        props.push(format!("{quoted}:{arm_id}"));
                    }
                }
                self.hoisted_decls.push(format!(
                    "const {table_var}=/* @__PURE__ */Object.assign(Object.create(null),{{{}}});",
                    props.join(",")
                ));
                out.push_str(&format!(
                    "let {key_var}=({disc});switch(typeof {key_var}===\"string\"?{table_var}[{key_var}]:-1){{"
                ));
            }
            StringDispatchMode::MapIntSwitch => {
                let mut pairs = Vec::with_capacity(arms.len());
                for (arm_id, (key, _)) in arms.iter().enumerate() {
                    let quoted = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
                    pairs.push(format!("[{quoted},{arm_id}]"));
                }
                self.hoisted_decls.push(format!(
                    "const {table_var}=/* @__PURE__ */new Map([{}]);",
                    pairs.join(",")
                ));
                out.push_str(&format!("switch({table_var}.get({disc})){{"));
            }
        }

        for (arm_id, (_, cons)) in arms.iter().enumerate() {
            let cspan = cons.span();
            let csrc = &self.source[cspan.start as usize..cspan.end as usize];
            out.push_str(&format!("case {arm_id}:{{{csrc}}}break;"));
        }
        if let Some(fb) = fallback {
            let fspan = fb.span();
            let fsrc = &self.source[fspan.start as usize..fspan.end as usize];
            out.push_str(&format!("default:{{{fsrc}}}"));
        }
        out.push('}');

        self.occupied.push(if_span);
        self.edits.push(TextEdit::new(
            ifs.span.start as usize,
            ifs.span.end as usize,
            out,
        ));
        self.next_id += 1;
        self.lowered_sites += 1;
    }

    fn process_stmt_list_refs(&mut self, stmts: &[Statement<'a>]) {
        for stmt in stmts {
            match stmt {
                Statement::SwitchStatement(sw) => {
                    self.try_lower_switch(sw, true);
                }
                Statement::IfStatement(ifs) => {
                    self.try_lower_if_chain(ifs, true);
                }
                _ => {}
            }
        }
    }
}

/// Match `disc === "str"` or `"str" === disc` where `disc` is a side-effect-free identifier
/// or single static property read (`x` or `x.tag`).
fn match_pure_disc_str_eq<'a>(expr: &Expression<'a>, source: &'a str) -> Option<(&'a str, String)> {
    let Expression::BinaryExpression(b) = unwrap_parens(expr) else {
        return None;
    };
    if !matches!(b.operator, BinaryOperator::StrictEquality) {
        return None;
    }
    let (disc_expr, lit) = if let Some(s) = get_static_string(&b.right) {
        (&b.left, s)
    } else {
        let s = get_static_string(&b.left)?;
        (&b.right, s)
    };
    if !is_pure_simple_disc(disc_expr) {
        return None;
    }
    let sp = disc_expr.span();
    Some((&source[sp.start as usize..sp.end as usize], lit))
}

fn is_pure_simple_disc(expr: &Expression<'_>) -> bool {
    matches!(unwrap_parens(expr), Expression::Identifier(_))
}

#[derive(Default)]
struct UnlabeledBreakFinder {
    found: bool,
    break_target_depth: usize,
}

impl<'a> Visit<'a> for UnlabeledBreakFinder {
    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
    fn visit_while_statement(&mut self, s: &oxc_ast::ast::WhileStatement<'a>) {
        self.break_target_depth += 1;
        walk::walk_while_statement(self, s);
        self.break_target_depth -= 1;
    }
    fn visit_do_while_statement(&mut self, s: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.break_target_depth += 1;
        walk::walk_do_while_statement(self, s);
        self.break_target_depth -= 1;
    }
    fn visit_for_statement(&mut self, s: &oxc_ast::ast::ForStatement<'a>) {
        self.break_target_depth += 1;
        walk::walk_for_statement(self, s);
        self.break_target_depth -= 1;
    }
    fn visit_for_in_statement(&mut self, s: &oxc_ast::ast::ForInStatement<'a>) {
        self.break_target_depth += 1;
        walk::walk_for_in_statement(self, s);
        self.break_target_depth -= 1;
    }
    fn visit_for_of_statement(&mut self, s: &oxc_ast::ast::ForOfStatement<'a>) {
        self.break_target_depth += 1;
        walk::walk_for_of_statement(self, s);
        self.break_target_depth -= 1;
    }
    fn visit_switch_statement(&mut self, s: &SwitchStatement<'a>) {
        self.break_target_depth += 1;
        walk::walk_switch_statement(self, s);
        self.break_target_depth -= 1;
    }
    fn visit_break_statement(&mut self, s: &oxc_ast::ast::BreakStatement<'a>) {
        if self.break_target_depth == 0 && s.label.is_none() {
            self.found = true;
        }
    }
}

fn stmt_has_unlabeled_break(stmt: &Statement<'_>) -> bool {
    let mut finder = UnlabeledBreakFinder::default();
    finder.visit_statement(stmt);
    finder.found
}

impl<'a> Visit<'a> for DispatchVisitor<'a> {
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
        // Note: Visit takes `&FunctionBody<'a>` (not `&'a`), so collect spans via slice borrow.
        self.process_stmt_list_refs(&body.statements);
        walk::walk_function_body(self, body);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        self.process_stmt_list_refs(&block.body);
        walk::walk_block_statement(self, block);
    }

    fn visit_switch_case(&mut self, case: &oxc_ast::ast::SwitchCase<'a>) {
        self.process_stmt_list_refs(&case.consequent);
        walk::walk_switch_case(self, case);
    }
}
