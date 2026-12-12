use alloyc_mir::{apply_text_edits, pick_safe_prefix, TextEdit};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Expression, ForStatementInit, ForStatementLeft, ObjectProperty, Program,
    Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_minifier::{CompressOptions, MangleOptions, Minifier, MinifierOptions};
use oxc_parser::Parser;
use oxc_sourcemap::{OwnedSourceMap, SourceMapBuilder};
use oxc_span::{GetSpan, SourceType};
use rustc_hash::FxHashMap;
use std::path::PathBuf;

/// Run Oxc's native in-process dead-code elimination, syntax compression,
/// identifier mangling, and codegen (ZERO `esbuild`, ZERO Node/Bun!).
pub fn minify_js(source: &str, mangle: bool) -> Result<String, String> {
    let (code, _) = minify_js_with_map(source, "bundle.mjs", mangle, None)?;
    Ok(code)
}

/// Run Oxc codegen (+ optional minification) and emit a chained Source Map V3 JSON when
/// `input_map_json` is provided.
pub fn minify_js_with_map(
    source: &str,
    file_path: &str,
    mangle: bool,
    input_map_json: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let source_type = SourceType::mjs();
    let guarded_owned = if mangle {
        let scan_alloc = Allocator::default();
        let scan_parsed = Parser::new(&scan_alloc, source, source_type).parse();
        if !scan_parsed.diagnostics.is_empty() {
            return Err(format!(
                "oxc parse error during minify: {}",
                scan_parsed.diagnostics[0]
            ));
        }
        guard_tdz_hazards(source, &scan_parsed.program)
    } else {
        None
    };

    let active_source = guarded_owned.as_deref().unwrap_or(source);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, active_source, source_type).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(format!(
            "oxc parse error during minify: {}",
            parsed.diagnostics[0]
        ));
    }
    let mut program = parsed.program;

    let scoping = if mangle {
        let min_opts = MinifierOptions {
            mangle: Some(MangleOptions::default()),
            compress: Some(CompressOptions::smallest()),
            ..MinifierOptions::default()
        };
        Some(Minifier::new(min_opts).minify(&allocator, &mut program).scoping)
    } else {
        None
    };

    let emit_map = input_map_json.is_some();
    let codegen_opts = CodegenOptions {
        minify: mangle,
        source_map_path: emit_map.then(|| PathBuf::from(file_path)),
        ..CodegenOptions::default()
    };
    let mut cg = Codegen::new().with_options(codegen_opts);
    if let Some(sc) = scoping {
        cg = cg.with_scoping(sc);
    }
    let printed = cg.build(&program);

    let out_map = match (printed.map, input_map_json) {
        (Some(gen_map), Some(in_json)) => {
            if let Ok(in_map) = OwnedSourceMap::from_json_string(in_json) {
                Some(compose_source_maps(&in_map, &gen_map, file_path))
            } else {
                Some(gen_map.to_json_string())
            }
        }
        (Some(gen_map), None) => Some(gen_map.to_json_string()),
        (None, Some(in_json)) => Some(in_json.to_string()),
        (None, None) => None,
    };

    Ok((printed.code, out_map))
}

/// Compose `in_map` (orig TS -> bundle JS) with `gen_map` (bundle JS -> optimized JS),
/// preserving original `sources`, `sourcesContent`, and `names`!
fn compose_source_maps(
    in_map: &OwnedSourceMap,
    gen_map: &oxc_sourcemap::SourceMap,
    file_path: &str,
) -> String {
    let lookup = in_map.generate_lookup_table();
    let mut builder = SourceMapBuilder::default();
    builder.set_file(file_path);

    let mut source_id_map: Vec<Option<u32>> = Vec::new();
    for (idx, src_opt) in in_map.get_sources().enumerate() {
        let mapped = src_opt.map(|src_name| {
            let content = in_map.get_source_content(idx as u32);
            builder.add_source_and_content(src_name, content.unwrap_or(""))
        });
        source_id_map.push(mapped);
    }
    let mut name_id_map: Vec<u32> = Vec::new();
    for name in in_map.get_names() {
        name_id_map.push(builder.add_name(name));
    }

    for tok in gen_map.get_tokens() {
        let dst_line = tok.get_dst_line();
        let dst_col = tok.get_dst_col();
        let src_line = tok.get_src_line();
        let src_col = tok.get_src_col();
        if let Some(orig) = in_map.lookup_token(&lookup, src_line, src_col) {
            let mapped_src = orig
                .get_source_id()
                .and_then(|sid| source_id_map.get(sid as usize).copied().flatten());
            let mapped_name = orig
                .get_name_id()
                .and_then(|nid| name_id_map.get(nid as usize).copied());
            builder.add_token(
                dst_line,
                dst_col,
                orig.get_src_line(),
                orig.get_src_col(),
                mapped_src,
                mapped_name,
            );
        }
    }

    builder.into_sourcemap().to_json_string()
}

/// `oxc_minifier` explicitly assumes JS programs never trigger Temporal Dead Zone (TDZ)
/// `ReferenceError`s (`No TDZ Violation`), which causes it to mark closures like
/// `const read = () => x` as pure and delete `try { read(); } catch ...` before `const x = ...`.
///
/// This O(N) pass detects genuine TDZ-hazardous reads (direct reads before a lexical
/// `let`/`const`/`class` declaration ends, or closure reads when a synchronous call can execute
/// between the closure's creation and the lexical declaration's initialization) and wraps ONLY
/// those reads in an opaque zero-allocation helper (`function __ak_tdz(v){0 in arguments;return v;}`)
/// so `oxc_minifier` preserves exact JS TDZ semantics with zero overhead on normal bundles.
fn guard_tdz_hazards(source: &str, program: &Program<'_>) -> Option<String> {
    let mut scan = TdzHazardScan::new();
    scan.visit_program(program);
    if scan.hazards.is_empty() {
        return None;
    }

    let helper = pick_safe_prefix(source, "__ak_tdz");
    let insert_at = program
        .directives
        .last()
        .map_or(0usize, |d| d.span.end as usize);

    let mut edits = Vec::with_capacity(scan.hazards.len() + 1);
    edits.push(TextEdit::insert(
        insert_at,
        format!("\nfunction {helper}(v){{0 in arguments;return v;}}\n"),
    ));
    for hazard in scan.hazards {
        let repl = if hazard.shorthand {
            format!("{}: {helper}({})", hazard.name, hazard.name)
        } else {
            format!("{helper}({})", hazard.name)
        };
        edits.push(TextEdit::new(hazard.start, hazard.end, repl));
    }
    Some(apply_text_edits(source, &edits))
}

struct TdzHazard {
    start: usize,
    end: usize,
    name: String,
    shorthand: bool,
}

#[derive(Clone, Copy)]
struct TdzBinding {
    fn_depth: usize,
    scope_idx: usize,
    tdz_end: Option<u32>,
}

#[derive(Clone, Copy)]
struct FnFrame {
    start: u32,
    is_hoisted_decl: bool,
}

#[derive(Clone, Copy)]
struct SyncCallSpan {
    start: u32,
    end: u32,
}

struct SyncCallCollector {
    calls: Vec<SyncCallSpan>,
}

impl<'a> Visit<'a> for SyncCallCollector {
    fn visit_function(
        &mut self,
        _func: &oxc_ast::ast::Function<'a>,
        _flags: oxc_syntax::scope::ScopeFlags,
    ) {
        // Do not descend into nested functions: calls inside them are not synchronous here.
    }

    fn visit_arrow_function_expression(
        &mut self,
        _arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        // Do not descend into nested arrow functions.
    }

    fn visit_call_expression(&mut self, it: &oxc_ast::ast::CallExpression<'a>) {
        self.calls.push(SyncCallSpan {
            start: it.span.start,
            end: it.span.end,
        });
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        self.calls.push(SyncCallSpan {
            start: it.span.start,
            end: it.span.end,
        });
        walk::walk_new_expression(self, it);
    }

    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        self.calls.push(SyncCallSpan {
            start: it.span.start,
            end: it.span.end,
        });
        walk::walk_tagged_template_expression(self, it);
    }
}

fn collect_sync_calls_in_stmts(stmts: &[Statement<'_>]) -> Vec<SyncCallSpan> {
    let mut collector = SyncCallCollector { calls: Vec::new() };
    for s in stmts {
        collector.visit_statement(s);
    }
    collector.calls
}

struct TdzHazardScan<'a> {
    bindings: FxHashMap<&'a str, Vec<TdzBinding>>,
    undo: Vec<&'a str>,
    scope_calls: Vec<Vec<SyncCallSpan>>,
    fn_frames: Vec<FnFrame>,
    hazards: Vec<TdzHazard>,
}

impl<'a> TdzHazardScan<'a> {
    fn new() -> Self {
        Self {
            bindings: FxHashMap::default(),
            undo: Vec::new(),
            scope_calls: Vec::new(),
            fn_frames: Vec::new(),
            hazards: Vec::new(),
        }
    }

    fn mark(&self) -> usize {
        self.undo.len()
    }

    fn push_binding(&mut self, name: &'a str, binding: TdzBinding) {
        self.undo.push(name);
        self.bindings.entry(name).or_default().push(binding);
    }

    fn pop_to(&mut self, mark: usize) {
        while self.undo.len() > mark {
            if let Some(name) = self.undo.pop() {
                if let Some(stack) = self.bindings.get_mut(name) {
                    stack.pop();
                    if stack.is_empty() {
                        self.bindings.remove(name);
                    }
                }
            }
        }
    }

    fn push_pattern_bindings(&mut self, pat: &BindingPattern<'a>, binding: TdzBinding) {
        match pat {
            BindingPattern::BindingIdentifier(id) => self.push_binding(id.name.as_str(), binding),
            BindingPattern::ObjectPattern(obj) => {
                for p in &obj.properties {
                    self.push_pattern_bindings(&p.value, binding);
                }
                if let Some(r) = &obj.rest {
                    self.push_pattern_bindings(&r.argument, binding);
                }
            }
            BindingPattern::ArrayPattern(arr) => {
                for el in &arr.elements {
                    if let Some(bp) = el.as_binding_pattern() {
                        self.push_pattern_bindings(bp, binding);
                    }
                }
                if let Some(r) = &arr.rest {
                    self.push_pattern_bindings(&r.argument, binding);
                }
            }
            BindingPattern::AssignmentPattern(a) => self.push_pattern_bindings(&a.left, binding),
        }
    }

    fn push_stmts_decls(&mut self, stmts: &[Statement<'a>], scope_idx: usize) {
        let fn_depth = self.fn_frames.len();
        for stmt in stmts {
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    let is_lexical = matches!(
                        vd.kind,
                        VariableDeclarationKind::Let | VariableDeclarationKind::Const
                    );
                    for d in &vd.declarations {
                        let tdz_end = is_lexical.then_some(d.span.end);
                        self.push_pattern_bindings(
                            &d.id,
                            TdzBinding {
                                fn_depth,
                                scope_idx,
                                tdz_end,
                            },
                        );
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.push_binding(
                            id.name.as_str(),
                            TdzBinding {
                                fn_depth,
                                scope_idx,
                                tdz_end: Some(c.span.end),
                            },
                        );
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.push_binding(
                            id.name.as_str(),
                            TdzBinding {
                                fn_depth,
                                scope_idx,
                                tdz_end: None,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn is_tdz_hazard(&self, name: &str, ref_start: u32) -> bool {
        let Some(binding) = self.bindings.get(name).and_then(|s| s.last()).copied() else {
            return false;
        };
        let Some(decl_end) = binding.tdz_end else {
            return false;
        };
        if ref_start >= decl_end {
            return false;
        }
        let cur_depth = self.fn_frames.len();
        if binding.fn_depth == cur_depth {
            // Direct synchronous read before declaration finishes initializing!
            return true;
        }
        // Closure read inside a nested function/arrow: hazardous if any synchronous call in the
        // binding's scope could execute between closure creation and declaration initialization.
        if let Some(frame) = self.fn_frames.get(binding.fn_depth) {
            let earliest = if frame.is_hoisted_decl { 0 } else { frame.start };
            if let Some(calls) = self.scope_calls.get(binding.scope_idx) {
                return calls.iter().any(|c| c.end >= earliest && c.start < decl_end);
            }
        }
        false
    }

    fn visit_scoped_stmts(&mut self, stmts: &[Statement<'a>]) {
        let scope_idx = self.scope_calls.len();
        self.scope_calls.push(collect_sync_calls_in_stmts(stmts));
        let mark = self.mark();
        self.push_stmts_decls(stmts, scope_idx);
        for s in stmts {
            self.visit_statement(s);
        }
        self.pop_to(mark);
    }
}

impl<'a> Visit<'a> for TdzHazardScan<'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        self.visit_scoped_stmts(&program.body);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        self.visit_scoped_stmts(&block.body);
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        self.visit_scoped_stmts(&body.statements);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        self.visit_expression(&stmt.discriminant);
        let scope_idx = self.scope_calls.len();
        let mut calls = Vec::new();
        for case in &stmt.cases {
            calls.extend(collect_sync_calls_in_stmts(&case.consequent));
        }
        self.scope_calls.push(calls);
        let mark = self.mark();
        for case in &stmt.cases {
            self.push_stmts_decls(&case.consequent, scope_idx);
        }
        for case in &stmt.cases {
            self.visit_switch_case(case);
        }
        self.pop_to(mark);
    }

    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let is_hoisted_decl = func.is_declaration();
        self.fn_frames.push(FnFrame {
            start: func.span.start,
            is_hoisted_decl,
        });
        let mark = self.mark();
        let fn_depth = self.fn_frames.len();
        let scope_idx = self.scope_calls.len();
        let param_binding = TdzBinding {
            fn_depth,
            scope_idx,
            tdz_end: None,
        };
        if let Some(id) = &func.id {
            self.push_binding(id.name.as_str(), param_binding);
        }
        for p in &func.params.items {
            self.push_pattern_bindings(&p.pattern, param_binding);
        }
        if let Some(r) = &func.params.rest {
            self.push_pattern_bindings(&r.rest.argument, param_binding);
        }
        walk::walk_function(self, func, flags);
        self.pop_to(mark);
        self.fn_frames.pop();
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.fn_frames.push(FnFrame {
            start: arrow.span.start,
            is_hoisted_decl: false,
        });
        let mark = self.mark();
        let fn_depth = self.fn_frames.len();
        let scope_idx = self.scope_calls.len();
        let param_binding = TdzBinding {
            fn_depth,
            scope_idx,
            tdz_end: None,
        };
        for p in &arrow.params.items {
            self.push_pattern_bindings(&p.pattern, param_binding);
        }
        if let Some(r) = &arrow.params.rest {
            self.push_pattern_bindings(&r.rest.argument, param_binding);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.pop_to(mark);
        self.fn_frames.pop();
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.mark();
        if let Some(param) = &clause.param {
            let binding = TdzBinding {
                fn_depth: self.fn_frames.len(),
                scope_idx: self.scope_calls.len(),
                tdz_end: None,
            };
            self.push_pattern_bindings(&param.pattern, binding);
        }
        walk::walk_catch_clause(self, clause);
        self.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            let is_lexical = matches!(
                vd.kind,
                VariableDeclarationKind::Let | VariableDeclarationKind::Const
            );
            let fn_depth = self.fn_frames.len();
            let scope_idx = self.scope_calls.len();
            for d in &vd.declarations {
                self.push_pattern_bindings(
                    &d.id,
                    TdzBinding {
                        fn_depth,
                        scope_idx,
                        tdz_end: is_lexical.then_some(d.span.end),
                    },
                );
            }
        }
        walk::walk_for_statement(self, stmt);
        self.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            let is_lexical = matches!(
                vd.kind,
                VariableDeclarationKind::Let | VariableDeclarationKind::Const
            );
            let fn_depth = self.fn_frames.len();
            let scope_idx = self.scope_calls.len();
            let tdz_end = is_lexical.then_some(stmt.right.span().end);
            for d in &vd.declarations {
                self.push_pattern_bindings(
                    &d.id,
                    TdzBinding {
                        fn_depth,
                        scope_idx,
                        tdz_end,
                    },
                );
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            let is_lexical = matches!(
                vd.kind,
                VariableDeclarationKind::Let | VariableDeclarationKind::Const
            );
            let fn_depth = self.fn_frames.len();
            let scope_idx = self.scope_calls.len();
            let tdz_end = is_lexical.then_some(stmt.right.span().end);
            for d in &vd.declarations {
                self.push_pattern_bindings(
                    &d.id,
                    TdzBinding {
                        fn_depth,
                        scope_idx,
                        tdz_end,
                    },
                );
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.pop_to(mark);
    }

    fn visit_object_property(&mut self, prop: &ObjectProperty<'a>) {
        if prop.shorthand {
            if let Expression::Identifier(id) = &prop.value {
                if self.is_tdz_hazard(id.name.as_str(), id.span.start) {
                    self.hazards.push(TdzHazard {
                        start: prop.span.start as usize,
                        end: prop.span.end as usize,
                        name: id.name.as_str().to_string(),
                        shorthand: true,
                    });
                    return;
                }
            }
        }
        walk::walk_object_property(self, prop);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.is_tdz_hazard(it.name.as_str(), it.span.start) {
            self.hazards.push(TdzHazard {
                start: it.span.start as usize,
                end: it.span.end as usize,
                name: it.name.as_str().to_string(),
                shorthand: false,
            });
        }
    }
}
