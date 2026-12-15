use crate::error::{CompileError, CompileStage};
use crate::sourcemap::{compose_source_maps, ChainedSourceContext};
use alloyc_mir::{apply_text_edits, pick_safe_prefix, TextEdit};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionBody, BinaryOperator, BindingPattern, Expression, ForStatementInit,
    ForStatementLeft, ImportDeclarationSpecifier, ObjectProperty, Program, Statement,
    VariableDeclarationKind,
};
use oxc_ast::builder::AstBuilder;
use oxc_ast_visit::{walk, Visit};
use oxc_codegen::{Codegen, CodegenOptions, CommentOptions, LegalComment};
use oxc_minifier::{CompressOptions, MangleOptions, Minifier, MinifierOptions};
use oxc_parser::Parser;
use oxc_semantic::Scoping;
use oxc_sourcemap::OwnedSourceMap;
use oxc_span::{GetSpan, SourceType};
use oxc_syntax::label::LabelId;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::PathBuf;

/// Output of the Oxc minifier / codegen stage.
#[derive(Debug, Clone)]
pub struct MinifyOutput {
    pub code: String,
    pub source_map: Option<String>,
}

/// Options for running Oxc codegen + optional minification + chained Source Map V3 emission.
#[derive(Debug, Clone, Copy)]
pub struct MinifyOptions<'a> {
    pub file_path: &'a str,
    pub mangle: bool,
    pub input_map_json: Option<&'a str>,
}

/// Run Oxc's native in-process dead-code elimination, syntax compression,
/// identifier mangling, and codegen (ZERO `esbuild`, ZERO Node/Bun!).
pub fn minify_js(source: &str, mangle: bool) -> Result<String, CompileError> {
    let out = minify_js_with_chain(
        source,
        &MinifyOptions {
            file_path: "bundle.mjs",
            mangle,
            input_map_json: None,
        },
        None,
    )?;
    Ok(out.code)
}

/// Run Oxc codegen (+ optional minification) and emit a chained Source Map V3 JSON when
/// `input_map_json` is provided.
pub fn minify_js_with_map(
    source: &str,
    file_path: &str,
    mangle: bool,
    input_map_json: Option<&str>,
) -> Result<MinifyOutput, CompileError> {
    minify_js_with_chain(
        source,
        &MinifyOptions {
            file_path,
            mangle,
            input_map_json,
        },
        None,
    )
}

/// Run Oxc codegen (+ optional minification) and compose a multi-pass Source Map V3 JSON
/// translating post-edit spans back through `chain_ctx` to the original input bundle.
pub fn minify_js_with_chain(
    source: &str,
    options: &MinifyOptions<'_>,
    chain_ctx: Option<&ChainedSourceContext<'_>>,
) -> Result<MinifyOutput, CompileError> {
    minify_js_with_parsed_chain(source, options, None, chain_ctx)
}

/// Parse `source` once and run Oxc minification/codegen, reusing an already-parsed
/// `OwnedSourceMap` when available and only re-parsing if TDZ hazard guarding edits `source`.
pub fn minify_js_with_parsed_chain(
    source: &str,
    options: &MinifyOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
    chain_ctx: Option<&ChainedSourceContext<'_>>,
) -> Result<MinifyOutput, CompileError> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    if let Some(diag) = parsed.diagnostics.into_iter().next() {
        return Err(CompileError::Parse {
            stage: CompileStage::Minify,
            source: Box::new(diag),
        });
    }
    minify_program_with_chain(
        &allocator,
        parsed.program,
        source,
        options,
        parsed_input_map,
        chain_ctx,
    )
}

/// Run Oxc minification/codegen directly on an already-parsed `Program` (zero re-parse on the
/// common no-TDZ-hazard path!) and compose with an already-parsed `OwnedSourceMap` (zero
/// source-map JSON re-parse!).
pub fn minify_program_with_chain<'a>(
    allocator: &'a Allocator,
    program: Program<'a>,
    source: &str,
    options: &MinifyOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
    chain_ctx: Option<&ChainedSourceContext<'_>>,
) -> Result<MinifyOutput, CompileError> {
    let mut origins = crate::sourcemap::EditOrigins::new(
        parsed_input_map.is_some() || options.input_map_json.is_some(),
    );
    if options.mangle
        && let Some((guarded_owned, tdz_edits)) = guard_tdz_hazards(source, &program, &mut origins)
    {
        let guarded_alloc = Allocator::default();
        let guarded_parsed = Parser::new(&guarded_alloc, &guarded_owned, SourceType::mjs()).parse();
        if let Some(diag) = guarded_parsed.diagnostics.into_iter().next() {
            return Err(CompileError::Parse {
                stage: CompileStage::TdzGuard,
                source: Box::new(diag),
            });
        }
        // R11-7: Record the TDZ-guard edits into the EditOffsetChain so SourceMap V3
        // line/column mappings never shift by the prepended TDZ helper newlines.
        let mut extended_chain = chain_ctx
            .map(|ctx| ctx.chain.clone())
            .unwrap_or_default();
        extended_chain.record_with_origins(source, &tdz_edits, &mut origins);
        let extended_ctx = ChainedSourceContext {
            original_bundle: chain_ctx.map_or(source, |ctx| ctx.original_bundle),
            post_edit_code: &guarded_owned,
            chain: &extended_chain,
        };
        return finish_minify_program(
            &guarded_alloc,
            guarded_parsed.program,
            &guarded_owned,
            options,
            parsed_input_map,
            Some(&extended_ctx),
        );
    }

    finish_minify_program(
        allocator,
        program,
        source,
        options,
        parsed_input_map,
        chain_ctx,
    )
}

fn finish_minify_program<'a>(
    allocator: &'a Allocator,
    mut program: Program<'a>,
    active_source: &str,
    options: &MinifyOptions<'_>,
    parsed_input_map: Option<&OwnedSourceMap>,
    chain_ctx: Option<&ChainedSourceContext<'_>>,
) -> Result<MinifyOutput, CompileError> {
    let scoping = if options.mangle {
        let min_opts = MinifierOptions {
            mangle: Some(MangleOptions::default()),
            compress: Some(CompressOptions::smallest()),
            ..MinifierOptions::default()
        };
        let mut sc = Minifier::new(min_opts).minify(allocator, &mut program).scoping;
        split_for_init_with_in(allocator, &mut program);
        if let Some(scoping) = sc.as_mut() {
            avoid_label_import_collisions(&program, scoping);
        }
        Some(sc)
    } else {
        None
    };

    let emit_map = parsed_input_map.is_some() || options.input_map_json.is_some();
    let codegen_opts = CodegenOptions {
        minify: options.mangle,
        comments: if options.mangle {
            CommentOptions {
                normal: false,
                jsdoc: false,
                annotation: false,
                legal: LegalComment::Inline,
            }
        } else {
            CommentOptions::default()
        },
        source_map_path: emit_map.then(|| PathBuf::from(options.file_path)),
        ..CodegenOptions::default()
    };
    let mut cg = Codegen::new()
        .with_options(codegen_opts)
        .with_source_text(active_source);
    if let Some(sc) = scoping {
        cg = cg.with_scoping(sc);
    }
    let allow_bun_pragma = !has_non_ascii_tagged_template(&program);
    let orig_src = chain_ctx.map_or(active_source, |ctx| ctx.original_bundle);
    let orig_has_bun_pragma = has_leading_bun_pragma(orig_src);

    let mut printed = cg.build(&program);
    if options.mangle {
        fix_minified_import_backticks(&mut printed.code, printed.map.as_mut());
    }
    if orig_has_bun_pragma || has_leading_bun_pragma(&printed.code) {
        apply_bun_pragma_and_ascii(
            &mut printed.code,
            printed.map.as_mut(),
            orig_has_bun_pragma && allow_bun_pragma,
        );
    }

    let out_map = match (printed.map, parsed_input_map, options.input_map_json) {
        (Some(gen_map), Some(in_map), _) => Some(compose_source_maps(
            in_map,
            &gen_map,
            options.file_path,
            chain_ctx,
        )),
        (Some(gen_map), None, Some(in_json)) => {
            let in_map = OwnedSourceMap::from_json_string(in_json)?;
            Some(compose_source_maps(
                &in_map,
                &gen_map,
                options.file_path,
                chain_ctx,
            ))
        }
        (Some(gen_map), None, None) => Some(gen_map.to_json_string()),
        (None, _, Some(in_json)) => Some(in_json.to_string()),
        (None, Some(in_map), None) => Some(in_map.to_json_string()),
        (None, None, None) => None,
    };

    Ok(MinifyOutput {
        code: printed.code,
        source_map: out_map,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Bun `// @bun` Zero-Copy 8-Bit `JSC::LChar` Pragma & 7-Bit ASCII Preservation
// ─────────────────────────────────────────────────────────────────────────────
//
// `bun build` emits `// @bun\n` at the start of pure-ASCII JS chunks so Bun's
// module loader maps the buffer directly into JavaScriptCore as an 8-bit `LChar`
// source provider without running Bun's Zig JS transpiler (+60 MiB RSS on large
// multi-chunk CLIs) and without misdecoding raw UTF-8 bytes as Latin-1.

pub(crate) fn has_leading_bun_pragma(src: &str) -> bool {
    let rest = if src.starts_with("#!") {
        match src.find('\n') {
            Some(nl) => &src[nl + 1..],
            None => return false,
        }
    } else {
        src
    };
    rest.starts_with("// @bun\n") || rest.starts_with("// @bun\r\n")
}

pub(crate) fn has_non_ascii_tagged_template(program: &Program<'_>) -> bool {
    struct TaggedNonAsciiScan {
        found: bool,
    }
    impl<'a> Visit<'a> for TaggedNonAsciiScan {
        fn visit_tagged_template_expression(
            &mut self,
            it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
        ) {
            if self.found {
                return;
            }
            if it
                .quasi
                .quasis
                .iter()
                .any(|q| !q.value.raw.as_str().is_ascii())
            {
                self.found = true;
                return;
            }
            walk::walk_tagged_template_expression(self, it);
        }
    }
    let mut scan = TaggedNonAsciiScan { found: false };
    scan.visit_program(program);
    scan.found
}

pub(crate) fn apply_bun_pragma_and_ascii(
    code: &mut String,
    map: Option<&mut oxc_sourcemap::SourceMap<'_>>,
    want_pragma: bool,
) {
    let mut edits: Vec<TextEdit> = Vec::new();
    let pragma_body_offset = if code.starts_with("#!") {
        code.find('\n').map_or(code.len(), |nl| nl + 1)
    } else {
        0
    };
    let already_has = has_leading_bun_pragma(code);

    if want_pragma {
        if !already_has {
            edits.push(TextEdit::new(
                pragma_body_offset,
                pragma_body_offset,
                "// @bun\n".to_string(),
            ));
        }
        if !code.is_ascii() {
            let mut u16_buf = [0u16; 2];
            for (byte_idx, ch) in code.char_indices() {
                if (ch as u32) >= 0x80 {
                    let units = ch.encode_utf16(&mut u16_buf);
                    let esc = if units.len() == 1 {
                        format!("\\u{:04x}", units[0])
                    } else {
                        format!("\\u{:04x}\\u{:04x}", units[0], units[1])
                    };
                    edits.push(TextEdit::new(byte_idx, byte_idx + ch.len_utf8(), esc));
                }
            }
        }
    } else if already_has {
        let rest = &code[pragma_body_offset..];
        let len = if rest.starts_with("// @bun\r\n") {
            "// @bun\r\n".len()
        } else {
            "// @bun\n".len()
        };
        edits.push(TextEdit::delete(pragma_body_offset, pragma_body_offset + len));
    }

    if !edits.is_empty() {
        let rewritten = apply_text_edits(code, &edits);
        if let Some(m) = map {
            crate::sourcemap::remap_generated_literals(m, code, &rewritten, &edits);
        }
        *code = rewritten;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Dynamic `import("...")` StringLiteral Preservation (Miniflare / workerd compat)
// ─────────────────────────────────────────────────────────────────────────────
//
// `oxc_codegen` 0.162 prints constant `StringLiteral`s inside `ImportExpression`
// with `allow_backtick: true` when `minify: true`, rewriting `import("cloudflare:sockets")`
// to ``import(`cloudflare:sockets`)``. Miniflare / workerd's ES module loader rejects
// `TemplateLiteral` specifiers inside `ImportExpression` with `ERR_MODULE_DYNAMIC_SPEC`.
// This AST-exact post-codegen pass restores any no-substitution `TemplateLiteral` inside
// `ImportExpression.source` back to a double-quoted `StringLiteral` (1-for-1 byte replace
// for normal specifiers, preserving SourceMap V3 columns).

fn fix_minified_import_backticks(code: &mut String, map: Option<&mut oxc_sourcemap::SourceMap<'_>>) {
    if !code.contains("import(`") {
        return;
    }
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() {
        return;
    }

    struct ImportBacktickCollector {
        edits: Vec<TextEdit>,
    }

    impl<'a> Visit<'a> for ImportBacktickCollector {
        fn visit_import_expression(&mut self, it: &oxc_ast::ast::ImportExpression<'a>) {
            if let Expression::TemplateLiteral(tpl) = &it.source
                && tpl.expressions.is_empty()
                && tpl.quasis.len() == 1
                && let Some(cooked) = &tpl.quasis[0].value.cooked
                && let Some(cooked_str) = cooked.as_str()
                && let Ok(quoted) = serde_json::to_string(cooked_str)
            {
                self.edits.push(TextEdit::new(
                    tpl.span.start as usize,
                    tpl.span.end as usize,
                    quoted,
                ));
            }
            walk::walk_import_expression(self, it);
        }
    }

    let mut collector = ImportBacktickCollector { edits: Vec::new() };
    collector.visit_program(&parsed.program);
    if !collector.edits.is_empty() {
        let rewritten = apply_text_edits(code, &collector.edits);
        // Normal module names change only their quotes. Escaping a newline,
        // quote or backslash can also change generated UTF-16 coordinates.
        if let Some(map) = map
            && collector.edits.iter().any(|e| {
                let raw = &code[e.start..e.end];
                raw.contains(['\\', '\n', '\r', '\u{2028}', '\u{2029}'])
                    || e.replacement.len() != raw.len()
            })
        {
            crate::sourcemap::remap_generated_literals(map, code, &rewritten, &collector.edits);
        }
        *code = rewritten;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// JavaScriptCore / Bun `for (<init-containing-in>; ...)` Parser Bug Workaround
// ─────────────────────────────────────────────────────────────────────────────
//
// `oxc_minifier` (`join_vars`) aggressively merges preceding `var` declarations
// (including arrow/function initializers whose bodies contain `k in obj`) into
// a subsequent `for (var ...; ...)` init header. While valid per ECMAScript,
// JavaScriptCore (Bun 1.4.x) fails to clear its `In`-disallowed parser state
// inside function bodies nested within a `ForStatement` init, throwing:
//   `SyntaxError: Unexpected keyword 'in'. Expected ')' to end an 'if' condition.`
//
// Moving any `var`/expression `ForStatement.init` that contains a `BinaryOperator::In`
// into a statement immediately preceding the `ForStatement` preserves exact
// semantics, `SymbolId` mangling, and SourceMap V3 spans while guaranteeing
// valid syntax across V8, JSC/Bun, and SpiderMonkey.

struct HasInOp(bool);

impl<'a> Visit<'a> for HasInOp {
    fn visit_binary_expression(&mut self, expr: &oxc_ast::ast::BinaryExpression<'a>) {
        if expr.operator == BinaryOperator::In {
            self.0 = true;
            return;
        }
        walk::walk_binary_expression(self, expr);
    }
}

fn for_init_has_in(init: &ForStatementInit<'_>) -> bool {
    let mut scan = HasInOp(false);
    scan.visit_for_statement_init(init);
    scan.0
}

fn extract_hoistable_for_init<'a>(
    alloc: &'a Allocator,
    stmt: &mut Statement<'a>,
) -> Option<Statement<'a>> {
    let Statement::ForStatement(for_stmt) = stmt else {
        return None;
    };
    let should_hoist = match for_stmt.init.as_ref() {
        Some(ForStatementInit::VariableDeclaration(vd)) => {
            vd.kind == VariableDeclarationKind::Var && for_init_has_in(for_stmt.init.as_ref()?)
        }
        Some(init) => init.is_expression() && for_init_has_in(init),
        None => false,
    };
    if !should_hoist {
        return None;
    }
    let init = for_stmt.init.take()?;
    let ast = AstBuilder::new(alloc);
    match init {
        ForStatementInit::VariableDeclaration(vd) => Some(Statement::VariableDeclaration(vd)),
        other => {
            let expr = other.into_expression();
            let span = expr.span();
            Some(Statement::new_expression_statement(span, expr, &ast))
        }
    }
}

fn split_for_init_with_in<'a>(alloc: &'a Allocator, program: &mut Program<'a>) {
    rewrite_stmt_list(alloc, &mut program.body);
}

fn rewrite_stmt_list<'a>(
    alloc: &'a Allocator,
    stmts: &mut oxc_allocator::Vec<'a, Statement<'a>>,
) {
    let mut i = 0;
    while i < stmts.len() {
        rewrite_stmt_children(alloc, &mut stmts[i]);
        if let Some(hoisted) = extract_hoistable_for_init(alloc, &mut stmts[i]) {
            stmts.insert(i, hoisted);
            i += 2;
        } else {
            i += 1;
        }
    }
}

fn rewrite_single_stmt<'a>(alloc: &'a Allocator, stmt: &mut Statement<'a>) {
    rewrite_stmt_children(alloc, stmt);
    if let Some(hoisted) = extract_hoistable_for_init(alloc, stmt) {
        let ast = AstBuilder::new(alloc);
        let span = stmt.span();
        let placeholder = Statement::new_empty_statement(span, &ast);
        let for_stmt = std::mem::replace(stmt, placeholder);
        let mut body = oxc_allocator::Vec::with_capacity_in(2, &ast);
        body.push(hoisted);
        body.push(for_stmt);
        *stmt = Statement::new_block_statement(span, body, &ast);
    }
}

fn rewrite_stmt_children<'a>(alloc: &'a Allocator, stmt: &mut Statement<'a>) {
    match stmt {
        Statement::BlockStatement(b) => rewrite_stmt_list(alloc, &mut b.body),
        Statement::IfStatement(s) => {
            rewrite_single_stmt(alloc, &mut s.consequent);
            if let Some(alt) = &mut s.alternate {
                rewrite_single_stmt(alloc, alt);
            }
        }
        Statement::ForStatement(s) => {
            if let Some(init) = &mut s.init {
                match init {
                    ForStatementInit::VariableDeclaration(vd) => {
                        for d in &mut vd.declarations {
                            if let Some(e) = &mut d.init {
                                rewrite_expr_children(alloc, e);
                            }
                        }
                    }
                    other => {
                        if let Some(e) = other.as_expression_mut() {
                            rewrite_expr_children(alloc, e);
                        }
                    }
                }
            }
            rewrite_single_stmt(alloc, &mut s.body);
        }
        Statement::ForInStatement(s) => rewrite_single_stmt(alloc, &mut s.body),
        Statement::ForOfStatement(s) => rewrite_single_stmt(alloc, &mut s.body),
        Statement::WhileStatement(s) => rewrite_single_stmt(alloc, &mut s.body),
        Statement::DoWhileStatement(s) => rewrite_single_stmt(alloc, &mut s.body),
        Statement::LabeledStatement(s) => rewrite_single_stmt(alloc, &mut s.body),
        Statement::WithStatement(s) => rewrite_single_stmt(alloc, &mut s.body),
        Statement::SwitchStatement(s) => {
            for c in &mut s.cases {
                rewrite_stmt_list(alloc, &mut c.consequent);
            }
        }
        Statement::TryStatement(s) => {
            rewrite_stmt_list(alloc, &mut s.block.body);
            if let Some(h) = &mut s.handler {
                rewrite_stmt_list(alloc, &mut h.body.body);
            }
            if let Some(f) = &mut s.finalizer {
                rewrite_stmt_list(alloc, &mut f.body);
            }
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(body) = &mut f.body {
                rewrite_stmt_list(alloc, &mut body.statements);
            }
        }
        Statement::VariableDeclaration(vd) => {
            for d in &mut vd.declarations {
                if let Some(e) = &mut d.init {
                    rewrite_expr_children(alloc, e);
                }
            }
        }
        Statement::ExpressionStatement(es) => rewrite_expr_children(alloc, &mut es.expression),
        Statement::ReturnStatement(r) => {
            if let Some(arg) = &mut r.argument {
                rewrite_expr_children(alloc, arg);
            }
        }
        Statement::ClassDeclaration(c) => {
            for el in &mut c.body.body {
                match el {
                    oxc_ast::ast::ClassElement::MethodDefinition(m) => {
                        if let Some(body) = &mut m.value.body {
                            rewrite_stmt_list(alloc, &mut body.statements);
                        }
                    }
                    oxc_ast::ast::ClassElement::StaticBlock(sb) => {
                        rewrite_stmt_list(alloc, &mut sb.body);
                    }
                    oxc_ast::ast::ClassElement::PropertyDefinition(p) => {
                        if let Some(v) = &mut p.value {
                            rewrite_expr_children(alloc, v);
                        }
                    }
                    _ => {}
                }
            }
        }
        Statement::ExportDefaultDeclaration(ed) => match &mut ed.declaration {
            oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                if let Some(body) = &mut f.body {
                    rewrite_stmt_list(alloc, &mut body.statements);
                }
            }
            other => {
                if let Some(e) = other.as_expression_mut() {
                    rewrite_expr_children(alloc, e);
                }
            }
        },
        Statement::ExportDeclaration(ed) => match &mut ed.declaration {
            oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                if let Some(body) = &mut f.body {
                    rewrite_stmt_list(alloc, &mut body.statements);
                }
            }
            oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                for d in &mut vd.declarations {
                    if let Some(e) = &mut d.init {
                        rewrite_expr_children(alloc, e);
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }
}

fn rewrite_expr_children<'a>(alloc: &'a Allocator, expr: &mut Expression<'a>) {
    match expr {
        Expression::FunctionExpression(f) => {
            if let Some(body) = &mut f.body {
                rewrite_stmt_list(alloc, &mut body.statements);
            }
        }
        Expression::ArrowFunctionExpression(a) => match &mut a.body {
            ArrowFunctionBody::FunctionBody(fb) => {
                rewrite_stmt_list(alloc, &mut fb.statements);
            }
            other => {
                if let Some(e) = other.as_expression_mut() {
                    rewrite_expr_children(alloc, e);
                }
            }
        },
        Expression::ParenthesizedExpression(p) => rewrite_expr_children(alloc, &mut p.expression),
        Expression::CallExpression(c) => {
            rewrite_expr_children(alloc, &mut c.callee);
            for arg in &mut c.arguments {
                if let Some(e) = arg.as_expression_mut() {
                    rewrite_expr_children(alloc, e);
                }
            }
        }
        Expression::SequenceExpression(s) => {
            for e in &mut s.expressions {
                rewrite_expr_children(alloc, e);
            }
        }
        Expression::AssignmentExpression(a) => rewrite_expr_children(alloc, &mut a.right),
        Expression::LogicalExpression(l) => {
            rewrite_expr_children(alloc, &mut l.left);
            rewrite_expr_children(alloc, &mut l.right);
        }
        Expression::ConditionalExpression(c) => {
            rewrite_expr_children(alloc, &mut c.test);
            rewrite_expr_children(alloc, &mut c.consequent);
            rewrite_expr_children(alloc, &mut c.alternate);
        }
        Expression::ObjectExpression(o) => {
            for prop in &mut o.properties {
                if let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) = prop {
                    rewrite_expr_children(alloc, &mut p.value);
                }
            }
        }
        Expression::ArrayExpression(a) => {
            for el in &mut a.elements {
                if let Some(e) = el.as_expression_mut() {
                    rewrite_expr_children(alloc, e);
                }
            }
        }
        _ => {}
    }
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
fn guard_tdz_hazards(
    source: &str,
    program: &Program<'_>,
    origins: &mut crate::sourcemap::EditOrigins,
) -> Option<(String, Vec<TextEdit>)> {
    let mut scan = TdzHazardScan::new();
    scan.visit_program(program);
    if scan.hazards.is_empty() {
        return None;
    }

    let helper = pick_safe_prefix(source, "__ak_tdz");
    let state = pick_safe_prefix(source, "__ak_tdz_s");
    let insert_at = alloyc_mir::compute_hoist_insert_pos(program);

    // Audit #17 P0.8 (`min`): make the TDZ barrier genuinely opaque to `oxc_minifier` AND wrap
    // the initializer of every TDZ-hazardous `const`/`let` binding so `oxc_minifier` CANNOT
    // constant-fold `const x = 2` directly into hoisted closures (suppressing ReferenceError)!
    let mut edits = Vec::with_capacity(scan.hazards.len() + scan.hazard_inits.len() + 1);
    edits.push(TextEdit::insert(
        insert_at,
        format!("\nlet {state}=0;function {helper}(v){{{state}++;return v;}}\n"),
    ));
    let mut seen_inits: FxHashSet<(usize, usize)> = FxHashSet::default();
    for (start, end) in scan.hazard_inits {
        if seen_inits.insert((start, end)) {
            let init_src = &source[start..end];
            // The barrier wraps the initializer, including any nested closures.
            origins.copy((start, end), helper.len() + 1, start..end);
            edits.push(TextEdit::new(start, end, format!("{helper}({init_src})")));
        }
    }
    for hazard in scan.hazards {
        let repl = if hazard.shorthand {
            format!("{}: {helper}({})", hazard.name, hazard.name)
        } else if hazard.in_new_callee {
            format!("({helper}({}))", hazard.name)
        } else {
            format!("{helper}({})", hazard.name)
        };
        edits.push(TextEdit::new(hazard.start, hazard.end, repl));
    }
    let out = apply_text_edits(source, &edits);
    Some((out, edits))
}

struct TdzHazard {
    start: usize,
    end: usize,
    name: String,
    shorthand: bool,
    in_new_callee: bool,
}

#[derive(Clone, Copy)]
struct TdzBinding {
    fn_depth: usize,
    scope_idx: usize,
    tdz_end: Option<u32>,
    init_span: Option<(usize, usize)>,
}

#[derive(Clone, Copy)]
struct FnFrame {
    start: u32,
    is_hoisted_decl: bool,
    /// Earliest textual offset in the declaring scope at which this hoisted function can
    /// possibly be reached/invoked (0 when exported, `eval` is present, or non-top-of-scope).
    avail_start: u32,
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
        if !self.is_zero_callback_builtin_call(it) {
            self.calls.push(SyncCallSpan {
                start: it.span.start,
                end: it.span.end,
            });
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        if !self.is_zero_callback_builtin_new(it) {
            self.calls.push(SyncCallSpan {
                start: it.span.start,
                end: it.span.end,
            });
        }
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

impl SyncCallCollector {
    fn is_zero_callback_builtin_call(&self, it: &oxc_ast::ast::CallExpression<'_>) -> bool {
        match &it.callee {
            Expression::Identifier(id) if id.name == "Symbol" => {
                it.arguments.len() <= 1
                    && it
                        .arguments
                        .iter()
                        .all(|a| matches!(a.as_expression(), Some(Expression::StringLiteral(_))))
            }
            Expression::StaticMemberExpression(me) => {
                if let Expression::Identifier(obj) = &me.object {
                    if obj.name == "Symbol" && me.property.name == "for" && it.arguments.len() == 1
                    {
                        return matches!(
                            it.arguments[0].as_expression(),
                            Some(Expression::StringLiteral(_))
                        );
                    }
                    if obj.name == "Object"
                        && me.property.name == "create"
                        && it.arguments.len() == 1
                    {
                        return matches!(
                            it.arguments[0].as_expression(),
                            Some(Expression::NullLiteral(_))
                        );
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn is_zero_callback_builtin_new(&self, it: &oxc_ast::ast::NewExpression<'_>) -> bool {
        let Expression::Identifier(id) = &it.callee else {
            return false;
        };
        match id.name.as_str() {
            "Map" | "Set" | "WeakMap" | "WeakSet" | "TextEncoder" | "TextDecoder" => {
                it.arguments.is_empty()
            }
            "RegExp" => {
                it.arguments.len() <= 2
                    && it
                        .arguments
                        .iter()
                        .all(|a| matches!(a.as_expression(), Some(Expression::StringLiteral(_))))
            }
            _ => false,
        }
    }
}

fn collect_sync_calls_in_stmts(stmts: &[Statement<'_>]) -> Vec<SyncCallSpan> {
    let mut collector = SyncCallCollector { calls: Vec::new() };
    for s in stmts {
        collector.visit_statement(s);
    }
    collector.calls
}

/// Precompute the earliest textual offset at which each direct hoisted `FunctionDeclaration`
/// in `stmts` can become reachable during synchronous execution of `stmts`.
///
/// Soundness:
/// - Exported functions (`export function f`, `export default function f`, `export { f }`)
///   or any scope mentioning `eval` receive `avail = 0`.
/// - For private `function f() { ... }`, before any statement or closure at textual offset
///   `pos` mentions the identifier `f` (propagated transitively along `g -> f` call/reference
///   edges between hoisted function bodies in `stmts`), `f` does not exist in any reachable
///   variable, closure, or argument, so it cannot execute before `avail(f)`.
fn compute_hoisted_fn_avail(stmts: &[Statement<'_>]) -> FxHashMap<u32, u32> {
    struct RefCollector<'a> {
        hoisted_names: &'a FxHashMap<&'a str, u32>,
        in_hoisted_fn: Option<u32>,
        outer_closure_start: Option<u32>,
        avail: FxHashMap<u32, u32>,
        edges: Vec<(u32, u32)>,
        saw_eval: bool,
    }

    impl<'a> Visit<'a> for RefCollector<'a> {
        fn visit_function(
            &mut self,
            func: &oxc_ast::ast::Function<'a>,
            flags: oxc_syntax::scope::ScopeFlags,
        ) {
            if self.in_hoisted_fn.is_none() && self.outer_closure_start.is_none() {
                self.outer_closure_start = Some(func.span.start);
                walk::walk_function(self, func, flags);
                self.outer_closure_start = None;
            } else {
                walk::walk_function(self, func, flags);
            }
        }

        fn visit_arrow_function_expression(
            &mut self,
            arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            if self.in_hoisted_fn.is_none() && self.outer_closure_start.is_none() {
                self.outer_closure_start = Some(arrow.span.start);
                walk::walk_arrow_function_expression(self, arrow);
                self.outer_closure_start = None;
            } else {
                walk::walk_arrow_function_expression(self, arrow);
            }
        }

        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            let name = id.name.as_str();
            if name == "eval" {
                self.saw_eval = true;
            }
            if let Some(&target_span) = self.hoisted_names.get(name) {
                if let Some(src_span) = self.in_hoisted_fn {
                    if src_span != target_span {
                        self.edges.push((src_span, target_span));
                    }
                } else {
                    let pos = self
                        .outer_closure_start
                        .map_or(id.span.start, |cs| cs.min(id.span.start));
                    let entry = self.avail.entry(target_span).or_insert(u32::MAX);
                    if pos < *entry {
                        *entry = pos;
                    }
                }
            }
        }
    }

    let mut hoisted_names: FxHashMap<&str, u32> = FxHashMap::default();
    let mut duplicate_names: FxHashSet<&str> = FxHashSet::default();
    for s in stmts {
        if let Statement::FunctionDeclaration(f) = s
            && let Some(id) = &f.id
        {
            let name = id.name.as_str();
            if hoisted_names.insert(name, f.span.start).is_some() {
                duplicate_names.insert(name);
            }
        }
    }
    for dup in duplicate_names {
        hoisted_names.remove(dup);
    }
    if hoisted_names.is_empty() {
        return FxHashMap::default();
    }

    let mut avail: FxHashMap<u32, u32> = hoisted_names.values().map(|&sp| (sp, u32::MAX)).collect();
    for s in stmts {
        if let Statement::ExportNamedDeclaration(exp) = s {
            for spec in &exp.specifiers {
                if let Some(local) = alloyc_adapter::module_export_name_str(&spec.local)
                    && let Some(&sp) = hoisted_names.get(local)
                {
                    avail.insert(sp, 0);
                }
            }
        }
    }

    let mut collector = RefCollector {
        hoisted_names: &hoisted_names,
        in_hoisted_fn: None,
        outer_closure_start: None,
        avail,
        edges: Vec::new(),
        saw_eval: false,
    };

    for s in stmts {
        if let Statement::FunctionDeclaration(f) = s
            && let Some(id) = &f.id
            && let Some(&sp) = hoisted_names.get(id.name.as_str())
        {
            collector.in_hoisted_fn = Some(sp);
            if let Some(body) = &f.body {
                collector.visit_function_body(body);
            }
            collector.in_hoisted_fn = None;
        } else {
            collector.visit_statement(s);
        }
    }

    if collector.saw_eval {
        return FxHashMap::default();
    }

    // Bellman-Ford / fixpoint min-propagation along `src -> dst` call/reference edges.
    loop {
        let mut changed = false;
        for &(src, dst) in &collector.edges {
            let src_av = collector.avail.get(&src).copied().unwrap_or(0);
            let dst_entry = collector.avail.entry(dst).or_insert(u32::MAX);
            if src_av < *dst_entry {
                *dst_entry = src_av;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    collector.avail
}

struct TdzHazardScan<'a> {
    bindings: FxHashMap<&'a str, Vec<TdzBinding>>,
    undo: Vec<&'a str>,
    /// Per-scope sorted sync-call intervals with prefix-max `end` for O(log N) TDZ queries
    /// (eliminates O(N^2) slowdown on large 10-20 MB single-file bundles).
    scope_calls: Vec<ScopeCallIndex>,
    /// Precomputed `func.span.start -> earliest_avail_offset` for direct hoisted function decls.
    hoisted_fn_avail: FxHashMap<u32, u32>,
    fn_frames: Vec<FnFrame>,
    hazards: Vec<TdzHazard>,
    hazard_inits: Vec<(usize, usize)>,
}

struct ScopeCallIndex {
    /// Sorted by `start` ascending.
    starts: Vec<u32>,
    /// `prefix_max_end[i] = max_{j <= i} calls[j].end`.
    prefix_max_end: Vec<u32>,
}

impl ScopeCallIndex {
    fn from_calls(mut calls: Vec<SyncCallSpan>) -> Self {
        calls.sort_unstable_by_key(|c| c.start);
        let mut starts = Vec::with_capacity(calls.len());
        let mut prefix_max_end = Vec::with_capacity(calls.len());
        let mut max_end = 0u32;
        for c in calls {
            starts.push(c.start);
            if c.end > max_end {
                max_end = c.end;
            }
            prefix_max_end.push(max_end);
        }
        Self {
            starts,
            prefix_max_end,
        }
    }

    /// True iff any call satisfies `c.start < decl_end && c.end >= earliest` in O(log N).
    #[inline]
    fn has_overlapping_call(&self, earliest: u32, decl_end: u32) -> bool {
        let k = self.starts.partition_point(|&s| s < decl_end);
        k > 0 && self.prefix_max_end[k - 1] >= earliest
    }
}

impl<'a> TdzHazardScan<'a> {
    fn new() -> Self {
        Self {
            bindings: FxHashMap::default(),
            undo: Vec::new(),
            scope_calls: Vec::new(),
            hoisted_fn_avail: FxHashMap::default(),
            fn_frames: Vec::new(),
            hazards: Vec::new(),
            hazard_inits: Vec::new(),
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
            if let Some(name) = self.undo.pop()
                && let Some(stack) = self.bindings.get_mut(name) {
                    stack.pop();
                    if stack.is_empty() {
                        self.bindings.remove(name);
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
                        let init_span = if is_lexical {
                            d.init.as_ref().map(|e| {
                                let sp = e.span();
                                (sp.start as usize, sp.end as usize)
                            })
                        } else {
                            None
                        };
                        self.push_pattern_bindings(
                            &d.id,
                            TdzBinding {
                                fn_depth,
                                scope_idx,
                                tdz_end,
                                init_span,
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
                                init_span: None,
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
                                init_span: None,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn check_tdz_hazard(&mut self, name: &str, ref_start: u32) -> bool {
        let Some(binding) = self.bindings.get(name).and_then(|s| s.last()).copied() else {
            return false;
        };
        let Some(decl_end) = binding.tdz_end else {
            return false;
        };
        let cur_depth = self.fn_frames.len();
        let is_haz = if binding.fn_depth == cur_depth {
            // Direct synchronous read before declaration finishes initializing!
            ref_start < decl_end
        } else if let Some(frame) = self.fn_frames.get(binding.fn_depth) {
            if !frame.is_hoisted_decl && ref_start >= decl_end {
                false
            } else {
                let earliest = if frame.is_hoisted_decl {
                    frame.avail_start
                } else {
                    frame.start
                };
                earliest < decl_end
                    && self
                        .scope_calls
                        .get(binding.scope_idx)
                        .is_some_and(|calls| calls.has_overlapping_call(earliest, decl_end))
            }
        } else {
            false
        };
        if is_haz && let Some(init_sp) = binding.init_span {
            self.hazard_inits.push(init_sp);
        }
        is_haz
    }

    fn visit_scoped_stmts(&mut self, stmts: &[Statement<'a>]) {
        let scope_idx = self.scope_calls.len();
        self.scope_calls
            .push(ScopeCallIndex::from_calls(collect_sync_calls_in_stmts(stmts)));
        self.hoisted_fn_avail.extend(compute_hoisted_fn_avail(stmts));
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
        self.scope_calls.push(ScopeCallIndex::from_calls(calls));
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
        let avail_start = if is_hoisted_decl {
            self.hoisted_fn_avail
                .get(&func.span.start)
                .copied()
                .unwrap_or(0)
        } else {
            func.span.start
        };
        self.fn_frames.push(FnFrame {
            start: func.span.start,
            is_hoisted_decl,
            avail_start,
        });
        let mark = self.mark();
        let fn_depth = self.fn_frames.len();
        let scope_idx = self.scope_calls.len();
        let param_binding = TdzBinding {
            fn_depth,
            scope_idx,
            tdz_end: None,
            init_span: None,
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
            avail_start: arrow.span.start,
        });
        let mark = self.mark();
        let fn_depth = self.fn_frames.len();
        let scope_idx = self.scope_calls.len();
        let param_binding = TdzBinding {
            fn_depth,
            scope_idx,
            tdz_end: None,
            init_span: None,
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
                init_span: None,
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
                        init_span: None,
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
                        init_span: None,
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
                        init_span: None,
                    },
                );
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.pop_to(mark);
    }

    fn visit_object_property(&mut self, prop: &ObjectProperty<'a>) {
        if prop.shorthand
            && let Expression::Identifier(id) = &prop.value
                && self.check_tdz_hazard(id.name.as_str(), id.span.start) {
                    self.hazards.push(TdzHazard {
                        start: prop.span.start as usize,
                        end: prop.span.end as usize,
                        name: id.name.as_str().to_string(),
                        shorthand: true,
                        in_new_callee: false,
                    });
                    return;
                }
        walk::walk_object_property(self, prop);
    }

    fn visit_simple_assignment_target(
        &mut self,
        it: &oxc_ast::ast::SimpleAssignmentTarget<'a>,
    ) {
        if matches!(
            it,
            oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(_)
        ) {
            return;
        }
        walk::walk_simple_assignment_target(self, it);
    }

    fn visit_assignment_target_property_identifier(
        &mut self,
        it: &oxc_ast::ast::AssignmentTargetPropertyIdentifier<'a>,
    ) {
        if let Some(init) = &it.init {
            self.visit_expression(init);
        }
    }

    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        // In `new Cls(args)`, replacing `Cls` with `helper(Cls)` without parentheses produces
        // `new helper(Cls)(args)` which JS parses as `(new helper(Cls))(args)` — calling the
        // class constructor WITHOUT `new`! Parenthesize `new (helper(Cls))(args)` instead.
        if let Expression::Identifier(id) = &it.callee
            && self.check_tdz_hazard(id.name.as_str(), id.span.start)
        {
            self.hazards.push(TdzHazard {
                start: id.span.start as usize,
                end: id.span.end as usize,
                name: id.name.as_str().to_string(),
                shorthand: false,
                in_new_callee: true,
            });
            for arg in &it.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.check_tdz_hazard(it.name.as_str(), it.span.start) {
            self.hazards.push(TdzHazard {
                start: it.span.start as usize,
                end: it.span.end as usize,
                name: it.name.as_str().to_string(),
                shorthand: false,
                in_new_callee: false,
            });
        }
    }
}

/// Rename any mangled label in `scoping` whose name collides with a top-level
/// `import` local binding.
///
/// While JS puts labels and lexical bindings in separate namespaces, Vite's SSR
/// module runner (`ssrTransform` across Vite 5–8) rewrites every identifier matching
/// an imported binding — including `e:` in `e:for(...)` — turning valid minified JS
/// into `__vite_ssr_import_0__.foo:for(...)` (`SyntaxError: Unexpected token ':'`).
/// Avoiding label/import name collisions costs 0 bytes on non-colliding modules and
/// keeps minified output 100% compatible with both V8/JSC and Vite/Vitest SSR.
fn avoid_label_import_collisions(program: &Program<'_>, scoping: &mut Scoping) {
    let labels_len = scoping.labels_len();
    if labels_len == 0 {
        return;
    }

    let mut import_names: FxHashSet<String> = FxHashSet::default();
    for stmt in &program.body {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        let Some(specs) = &imp.specifiers else {
            continue;
        };
        for spec in specs {
            let local = match spec {
                ImportDeclarationSpecifier::ImportSpecifier(s) => &s.local,
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => &s.local,
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => &s.local,
            };
            let printed = local
                .symbol_id
                .get()
                .map(|id| scoping.symbol_name(id).to_string())
                .unwrap_or_else(|| local.name.as_str().to_string());
            import_names.insert(printed);
        }
    }
    if import_names.is_empty() {
        return;
    }

    let mut used_labels: FxHashSet<String> = FxHashSet::default();
    let mut colliding: Vec<LabelId> = Vec::new();
    for idx in 0..labels_len {
        let label_id = LabelId::from_usize(idx);
        let name = scoping.label_name(label_id).to_string();
        if import_names.contains(&name) {
            colliding.push(label_id);
        }
        used_labels.insert(name);
    }
    if colliding.is_empty() {
        return;
    }

    let mut next_id = 0usize;
    for label_id in colliding {
        let fresh = loop {
            let candidate = format!("_l{next_id}");
            next_id += 1;
            if !import_names.contains(&candidate) && !used_labels.contains(&candidate) {
                used_labels.insert(candidate.clone());
                break candidate;
            }
        };
        scoping.set_label_name(label_id, fresh.as_str().into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avoids_label_collision_with_mangled_import() {
        let src = r#"
import { attr, clsx } from "./attrs.js";
export function render(items) {
  let out = "";
  outer: for (let i = 0; i < items.length; i++) {
    for (let j = 0; j < items[i].length; j++) {
      if (items[i][j] === "skip") continue outer;
      out += attr(clsx(items[i][j]));
    }
  }
  return out;
}
"#;
        let out = minify_js(src, true).expect("minify should succeed");
        // Verify the emitted label does not share a name with any mangled import binding.
        let import_end = out.find("export").expect("export present");
        let import_part = &out[..import_end];
        let body_part = &out[import_end..];
        assert!(
            !body_part.contains("e:for") || !import_part.contains("as e"),
            "label must not collide with mangled import `e`: {out}"
        );
        assert!(
            body_part.contains("continue _l0") || !body_part.contains(":for"),
            "expected renamed label and matching continue: {out}"
        );
    }
}
