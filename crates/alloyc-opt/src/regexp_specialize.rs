//! Static Pure RegExp Specialization (`oxc_regular_expression` -> String Primitives).
//!
//! Specializes pure, flagless regular expressions into native V8/JSC string operations:
//! - `/^exact$/.test(s)` -> `s === "exact"` (1.2x–22x faster across V8 & JSC)
//! - `/^prefix/.test(s)` -> `s.startsWith("prefix")` (1.3x–1.9x)
//! - `/suffix$/.test(s)` -> `s.endsWith("suffix")` (1.6x–4.7x)
//! - `/literal/.test(s)` -> `s.includes("literal")` (1.2x–3.0x)
//! - `/^(a|b|c)$/.test(s)` -> `s === "a" || s === "b" || s === "c"` (up to 4 V8 / 8 JSC)
//! - `str.replace(/literal/, rep)` -> `str.replace("literal", rep)` (non-global only, 1.6x–1.8x)
//!
//! Soundness guardrails:
//! - Rejects any regex with flags (`/g`, `/y`, `/i`, `/m`, `/s`, `/u`, `/v`, `/d`).
//! - Guards non-proven-string arguments with `typeof x === "string" ? <fast> : <orig>` so
//!   `ToString(obj)` / `Symbol` throws and `null` -> `"null"` coercions remain 100% ECMA-262 exact!
//! - Never evaluates non-pure arguments twice (only guards simple `Identifier` arguments or
//!   syntactically proven string expressions).
//! - Never rewrites global `/lit/g` `.replace` (regresses JSC and is flat on V8).

use alloyc_air::{TargetEngine, TargetProfile};
use alloyc_mir::{
    emit_js_string, push_binding_names, push_stmt_decl_names, unwrap_parens, ByteSpan, ScopeStack,
    SpanSet, TextEdit,
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BinaryOperator, BindingPattern, CallExpression, Expression, Program, Statement, UnaryOperator,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_regular_expression::{
    ast::{Alternative, BoundaryAssertionKind, Pattern, Term},
    LiteralParser, Options,
};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Default)]
pub struct RegExpSpecializeOutput {
    pub edits: Vec<TextEdit>,
    pub specialized_tests: usize,
    pub specialized_replaces: usize,
}

impl RegExpSpecializeOutput {
    pub fn total_sites(&self) -> usize {
        self.specialized_tests + self.specialized_replaces
    }
}

#[derive(Debug, Clone)]
enum SimpleRegex {
    Exact(String),
    Prefix(String),
    Suffix(String),
    Substring(String),
    ExactAlt(Vec<String>),
}

pub fn run_regexp_specialize_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> RegExpSpecializeOutput {
    let max_alt = if target.engine == TargetEngine::Jsc {
        8
    } else {
        4
    };
    let string_shadowed = top_level_declares_ident(program, "String");
    let const_regexes = collect_const_regex_bindings(program, max_alt);

    let mut visitor = RegExpVisitor {
        source,
        max_alt,
        string_shadowed,
        const_regexes,
        scope: ScopeStack::new(),
        occupied: SpanSet::new(),
        out: RegExpSpecializeOutput::default(),
    };
    visitor.visit_program(program);
    visitor.out
}

fn collect_const_regex_bindings(
    program: &Program<'_>,
    max_alt: usize,
) -> FxHashMap<String, SimpleRegex> {
    // Collect top-level `const RE = /.../` with empty flags and verify no writes/mutations.
    let mut candidates: FxHashMap<String, SimpleRegex> = FxHashMap::default();
    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if vd.kind != VariableDeclarationKind::Const {
            continue;
        }
        for decl in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &decl.id else {
                continue;
            };
            let Some(init) = &decl.init else {
                continue;
            };
            if let Expression::RegExpLiteral(re) = unwrap_parens(init)
                && re.regex.flags.is_empty()
                && let Some(kind) = classify_pattern(re.regex.pattern.text.as_str(), max_alt)
            {
                candidates.insert(id.name.as_str().to_string(), kind);
            }
        }
    }
    if candidates.is_empty() {
        return candidates;
    }
    // Reject any candidate that has property writes (e.g. `RE.lastIndex = ...` or `RE.exec = ...`).
    let mut mutated: FxHashSet<String> = FxHashSet::default();
    struct MutScan<'c> {
        candidates: &'c FxHashMap<String, SimpleRegex>,
        mutated: &'c mut FxHashSet<String>,
    }
    impl<'a> Visit<'a> for MutScan<'_> {
        fn visit_assignment_expression(&mut self, a: &oxc_ast::ast::AssignmentExpression<'a>) {
            match &a.left {
                oxc_ast::ast::AssignmentTarget::StaticMemberExpression(me) => {
                    if let Expression::Identifier(id) = unwrap_parens(&me.object)
                        && self.candidates.contains_key(id.name.as_str())
                    {
                        self.mutated.insert(id.name.as_str().to_string());
                    }
                }
                oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(me) => {
                    if let Expression::Identifier(id) = unwrap_parens(&me.object)
                        && self.candidates.contains_key(id.name.as_str())
                    {
                        self.mutated.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            }
            walk::walk_assignment_expression(self, a);
        }
    }
    let mut scan = MutScan {
        candidates: &candidates,
        mutated: &mut mutated,
    };
    scan.visit_program(program);
    candidates.retain(|k, _| !mutated.contains(k));
    candidates
}

fn classify_pattern(pattern_text: &str, max_alt: usize) -> Option<SimpleRegex> {
    let alloc = Allocator::default();
    let parsed: Pattern<'_> = LiteralParser::new(&alloc, pattern_text, Some(""), Options::default())
        .parse()
        .ok()?;
    let alts = &parsed.body.body;
    if alts.len() == 1 {
        return classify_single_alt(&alts[0], max_alt);
    }
    None
}

fn classify_single_alt(alt: &Alternative<'_>, max_alt: usize) -> Option<SimpleRegex> {
    let terms = &alt.body;
    if terms.is_empty() {
        return None;
    }

    let has_start = matches!(
        terms.first(),
        Some(Term::BoundaryAssertion(b)) if b.kind == BoundaryAssertionKind::Start
    );
    let has_end = matches!(
        terms.last(),
        Some(Term::BoundaryAssertion(b)) if b.kind == BoundaryAssertionKind::End
    );

    let start_idx = usize::from(has_start);
    let end_idx = if has_end {
        terms.len().saturating_sub(1)
    } else {
        terms.len()
    };
    if start_idx > end_idx {
        return None;
    }
    let middle = &terms[start_idx..end_idx];

    // Check `/^(a|b|c)$/` (or non-capturing `/^(?:a|b|c)$/`)
    if has_start && has_end && middle.len() == 1 {
        let group_alts = match &middle[0] {
            Term::CapturingGroup(g) => Some(&g.body.body),
            Term::IgnoreGroup(g) if g.modifiers.is_none() => Some(&g.body.body),
            _ => None,
        };
        if let Some(galts) = group_alts
            && galts.len() >= 2
            && galts.len() <= max_alt
        {
            let mut out = Vec::with_capacity(galts.len());
            for ga in galts {
                let s = extract_pure_chars(&ga.body)?;
                out.push(s);
            }
            return Some(SimpleRegex::ExactAlt(out));
        }
    }

    let lit = extract_pure_chars(middle)?;
    match (has_start, has_end) {
        (true, true) => Some(SimpleRegex::Exact(lit)),
        (true, false) if !lit.is_empty() => Some(SimpleRegex::Prefix(lit)),
        (false, true) if !lit.is_empty() => Some(SimpleRegex::Suffix(lit)),
        (false, false) if !lit.is_empty() => Some(SimpleRegex::Substring(lit)),
        _ => None,
    }
}

fn extract_pure_chars(terms: &[Term<'_>]) -> Option<String> {
    let mut s = String::with_capacity(terms.len());
    for t in terms {
        let Term::Character(c) = t else {
            return None;
        };
        // Reject UTF-16 surrogates / astral code points so UTF-8 Rust String matches JS UTF-16 100%.
        if c.value > 0xFFFF || (0xD800..=0xDFFF).contains(&c.value) {
            return None;
        }
        let ch = char::from_u32(c.value)?;
        s.push(ch);
    }
    Some(s)
}

struct RegExpVisitor<'a, 's> {
    source: &'s str,
    max_alt: usize,
    string_shadowed: bool,
    const_regexes: FxHashMap<String, SimpleRegex>,
    scope: ScopeStack<'a>,
    occupied: SpanSet,
    out: RegExpSpecializeOutput,
}

impl<'a> RegExpVisitor<'a, '_> {
    fn slice(&self, span: oxc_span::Span) -> &str {
        &self.source[span.start as usize..span.end as usize]
    }

    fn record_edit(&mut self, span: oxc_span::Span, replacement: String) -> bool {
        let bs = ByteSpan {
            start: span.start as usize,
            end: span.end as usize,
        };
        if self.source[bs.start..bs.end] == replacement || !self.occupied.try_insert(bs) {
            return false;
        }
        self.out.edits.push(TextEdit {
            start: bs.start,
            end: bs.end,
            replacement,
        });
        true
    }

    fn is_proven_string(&self, expr: &Expression<'a>) -> bool {
        match unwrap_parens(expr) {
            Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => true,
            Expression::UnaryExpression(u) => u.operator == UnaryOperator::Typeof,
            Expression::BinaryExpression(b) if b.operator == BinaryOperator::Addition => {
                self.is_proven_string(&b.left) || self.is_proven_string(&b.right)
            }
            Expression::CallExpression(c) if !c.optional => {
                if let Expression::Identifier(id) = unwrap_parens(&c.callee)
                    && id.name.as_str() == "String"
                    && !self.string_shadowed
                    && !self.scope.is_shadowed("String")
                {
                    return true;
                }
                if let Expression::StaticMemberExpression(me) = unwrap_parens(&c.callee)
                    && !me.optional
                    && matches!(
                        me.property.name.as_str(),
                        "trim"
                            | "trimStart"
                            | "trimEnd"
                            | "toLowerCase"
                            | "toUpperCase"
                            | "replace"
                            | "replaceAll"
                            | "slice"
                            | "substring"
                    )
                    && self.is_proven_string(&me.object)
                {
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    fn resolve_simple_regex(&self, expr: &Expression<'a>) -> Option<SimpleRegex> {
        match unwrap_parens(expr) {
            Expression::RegExpLiteral(re) if re.regex.flags.is_empty() => {
                classify_pattern(re.regex.pattern.text.as_str(), self.max_alt)
            }
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                if self.scope.is_shadowed(name) {
                    return None;
                }
                self.const_regexes.get(name).cloned()
            }
            _ => None,
        }
    }

    fn try_specialize_call(&mut self, call: &CallExpression<'a>) -> bool {
        if call.optional {
            return false;
        }
        let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
            return false;
        };
        if me.optional {
            return false;
        }

        match me.property.name.as_str() {
            "test" if call.arguments.len() == 1 => self.try_specialize_test(call, &me.object),
            "replace" if call.arguments.len() == 2 => self.try_specialize_replace(call, &me.object),
            _ => false,
        }
    }

    fn try_specialize_test(&mut self, call: &CallExpression<'a>, recv: &Expression<'a>) -> bool {
        let Some(kind) = self.resolve_simple_regex(recv) else {
            return false;
        };
        let Some(arg) = call.arguments[0].as_expression() else {
            return false;
        };
        let arg_unwrapped = unwrap_parens(arg);
        let arg_src = self.slice(arg_unwrapped.span());
        let is_ident = matches!(arg_unwrapped, Expression::Identifier(_));
        let proven_str = self.is_proven_string(arg_unwrapped);

        // If `ExactAlt`, require simple identifier so we never duplicate an expression across `||` arms!
        if matches!(kind, SimpleRegex::ExactAlt(_)) && !is_ident {
            return false;
        }
        // If not proven string, require simple identifier so `typeof x === "string" ? fast : orig`
        // evaluates `x` with zero side effects and zero expression duplication!
        if !proven_str && !is_ident {
            return false;
        }

        let target_expr = if is_ident {
            arg_src.to_string()
        } else {
            format!("({arg_src})")
        };

        let fast = match &kind {
            SimpleRegex::Exact(s) => format!("{target_expr}==={}", emit_js_string(s)),
            SimpleRegex::Prefix(s) => format!("{target_expr}.startsWith({})", emit_js_string(s)),
            SimpleRegex::Suffix(s) => format!("{target_expr}.endsWith({})", emit_js_string(s)),
            SimpleRegex::Substring(s) => format!("{target_expr}.includes({})", emit_js_string(s)),
            SimpleRegex::ExactAlt(alts) => {
                let arms: Vec<String> = alts
                    .iter()
                    .map(|a| format!("{target_expr}==={}", emit_js_string(a)))
                    .collect();
                format!("({})", arms.join("||"))
            }
        };

        let replacement = if proven_str {
            format!("({fast})")
        } else {
            let orig = self.slice(call.span);
            format!("(typeof {arg_src}===\"string\"?{fast}:{orig})")
        };

        if self.record_edit(call.span, replacement) {
            self.out.specialized_tests += 1;
            true
        } else {
            false
        }
    }

    fn try_specialize_replace(&mut self, call: &CallExpression<'a>, recv: &Expression<'a>) -> bool {
        // Only specialize when receiver is syntactically proven to be a string (avoids custom
        // `.replace(rx, rep)` methods on user objects) and arg0 is a flagless pure substring regex.
        if !self.is_proven_string(recv) {
            return false;
        }
        let Some(arg0) = call.arguments[0].as_expression() else {
            return false;
        };
        if call.arguments[1].as_expression().is_none() {
            return false;
        }
        let Some(SimpleRegex::Substring(lit)) = self.resolve_simple_regex(arg0) else {
            return false;
        };
        if self.record_edit(arg0.span(), emit_js_string(&lit)) {
            self.out.specialized_replaces += 1;
            true
        } else {
            false
        }
    }
}

impl<'a> Visit<'a> for RegExpVisitor<'a, '_> {
    fn visit_function(
        &mut self,
        func: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        func: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(rest) = &func.params.rest {
            push_binding_names(&rest.rest.argument, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, func);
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
        if let Some(p) = &clause.param {
            push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.try_specialize_call(call) {
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

fn top_level_declares_ident(program: &Program<'_>, name: &str) -> bool {
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && id.name.as_str() == name
                    {
                        return true;
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if f.id.as_ref().is_some_and(|id| id.name.as_str() == name) {
                    return true;
                }
            }
            Statement::ClassDeclaration(c) => {
                if c.id.as_ref().is_some_and(|id| id.name.as_str() == name) {
                    return true;
                }
            }
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers
                    && specs.iter().any(|s| s.local().name.as_str() == name)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}
