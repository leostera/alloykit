use alloyc_air::{StringDispatchMode, TargetProfile};
use alloyc_mir::{get_static_string, pick_safe_prefix, TextEdit};
use oxc_ast::ast::{Declaration, Expression, Program, Statement, SwitchStatement};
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
    if !source.contains("switch") {
        return DispatchOutput {
            edits: Vec::new(),
            lowered_sites: 0,
        };
    }

    let top_decls = collect_top_level_decls(program);
    match target.string_dispatch_mode {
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
    lowered_sites: usize,
}

impl<'a> DispatchVisitor<'a> {
    fn try_lower_switch(&mut self, sw: &SwitchStatement<'a>, in_stmt_list: bool) {
        if self.fn_depth == 0 || sw.cases.len() < self.min_arms {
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

        self.next_id += 1;
        self.lowered_sites += 1;
    }

    fn process_stmt_list(&mut self, stmts: &[Statement<'a>]) {
        for stmt in stmts {
            if let Statement::SwitchStatement(sw) = stmt {
                self.try_lower_switch(sw, true);
            }
        }
    }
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
        self.process_stmt_list(&body.statements);
        walk::walk_function_body(self, body);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        self.process_stmt_list(&block.body);
        walk::walk_block_statement(self, block);
    }

    fn visit_switch_case(&mut self, case: &oxc_ast::ast::SwitchCase<'a>) {
        self.process_stmt_list(&case.consequent);
        walk::walk_switch_case(self, case);
    }
}
