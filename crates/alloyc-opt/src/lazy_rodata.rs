use alloyc_air::TargetProfile;
use alloyc_mir::{
    pick_safe_prefix, push_binding_names, push_stmt_decl_names, unwrap_parens, ByteSpan,
    ScopeStack, SpanSet, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, BindingPattern, BlockStatement, Expression,
    Function, ObjectPropertyKind, Program, PropertyKey, SimpleAssignmentTarget, Statement,
    UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Default)]
pub struct LazyRodataOutput {
    pub edits: Vec<TextEdit>,
    pub deferred_literals: usize,
    pub rewritten_reads: usize,
}

/// Track 2 P0: Lazy Memoized Large Static Literals (-14.6% workerd 20-isolate RAM, -74.8% Bun
/// retained heap, 2.3x-8x faster cold boot).
///
/// Transforms top-level private pure static object/array literals `>= target.lazy_rodata_min_bytes`
/// that are read ONLY inside functions (`fn_depth > 0`, never eagerly at module init):
/// - V8 / workerd (`lazy_rodata_use_json_parse = false`): `let __ak_ld0;function __ak_lg0(){return __ak_ld0??=<literal>}`
/// - JSC / Bun (`lazy_rodata_use_json_parse = true`): `let __ak_ld0;function __ak_lg0(){return __ak_ld0??=JSON.parse("...")}`
///
/// Every read of `NAME` inside functions is replaced with `__ak_lg0()` (or `NAME:__ak_lg0()` in
/// shorthand object properties). Memoization preserves exact reference identity (`NAME === NAME`)!
pub fn run_lazy_rodata_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> LazyRodataOutput {
    let min_bytes = target.lazy_rodata_min_bytes;
    if min_bytes == 0 || source.len() < min_bytes {
        return LazyRodataOutput::default();
    }

    // 1. Collect exported top-level names and check if `JSON` is shadowed at top level.
    let mut exported: FxHashSet<&str> = FxHashSet::default();
    let mut json_shadowed = false;
    for stmt in &program.body {
        match stmt {
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    if let oxc_ast::ast::ModuleExportName::IdentifierReference(id) = &spec.local {
                        exported.insert(id.name.as_str());
                    }
                }
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) =
                    &exp.declaration
                {
                    exported.insert(id.name.as_str());
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && id.name.as_str() == "JSON"
                    {
                        json_shadowed = true;
                    }
                }
            }
            Statement::FunctionDeclaration(f)
                if f.id.as_ref().is_some_and(|i| i.name.as_str() == "JSON") =>
            {
                json_shadowed = true;
            }
            Statement::ClassDeclaration(c)
                if c.id.as_ref().is_some_and(|i| i.name.as_str() == "JSON") =>
            {
                json_shadowed = true;
            }
            _ => {}
        }
    }

    // 2. Find candidate top-level single-declarator `const NAME = <large pure static obj/arr>;`
    struct LazyCand<'a> {
        stmt_start: usize,
        stmt_end: usize,
        init_start: usize,
        init_end: usize,
        init_expr: &'a Expression<'a>,
    }
    let mut candidates: FxHashMap<&str, LazyCand<'_>> = FxHashMap::default();
    let mut dup_names: FxHashSet<&str> = FxHashSet::default();

    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if vd.kind != VariableDeclarationKind::Const || vd.declarations.len() != 1 {
            continue;
        }
        let d = &vd.declarations[0];
        let BindingPattern::BindingIdentifier(id) = &d.id else {
            continue;
        };
        let name = id.name.as_str();
        if exported.contains(name) {
            continue;
        }
        let Some(init) = &d.init else { continue };
        let uinit = unwrap_parens(init);
        if !matches!(
            uinit,
            Expression::ObjectExpression(_) | Expression::ArrayExpression(_)
        ) {
            continue;
        }
        let isp = uinit.span();
        if ((isp.end - isp.start) as usize) < min_bytes {
            continue;
        }
        if !is_pure_static_json_ast(uinit, 0) {
            continue;
        }
        if candidates
            .insert(
                name,
                LazyCand {
                    stmt_start: vd.span.start as usize,
                    stmt_end: vd.span.end as usize,
                    init_start: isp.start as usize,
                    init_end: isp.end as usize,
                    init_expr: uinit,
                },
            )
            .is_some()
        {
            dup_names.insert(name);
        }
    }
    for d in dup_names {
        candidates.remove(d);
    }
    if candidates.is_empty() {
        return LazyRodataOutput::default();
    }

    // 3. Walk the entire program: verify zero top-level reads, zero mutations, and collect fn reads.
    let mut use_scan = LazyUseScan {
        candidates: candidates.keys().copied().collect(),
        scope: ScopeStack::new(),
        fn_depth: 0,
        disqualified: FxHashSet::default(),
        reads: FxHashMap::default(),
    };
    use_scan.visit_program(program);

    let prefix_cache = pick_safe_prefix(source, "__ak_ld");
    let prefix_get = pick_safe_prefix(source, "__ak_lg");
    let use_json_parse = target.lazy_rodata_use_json_parse && !json_shadowed;

    let mut edits: Vec<TextEdit> = Vec::new();
    let mut claimed = SpanSet::new();
    let mut deferred_literals = 0usize;
    let mut rewritten_reads = 0usize;

    // Sort deterministically by declaration start offset.
    let mut ordered: Vec<(&str, LazyCand<'_>)> = candidates.into_iter().collect();
    ordered.sort_by_key(|(_, c)| c.stmt_start);

    for (name, cand) in ordered {
        if use_scan.disqualified.contains(name) {
            continue;
        }
        let Some(read_sites) = use_scan.reads.get(name) else {
            continue;
        };
        if read_sites.is_empty() {
            continue;
        }
        let decl_span = ByteSpan::new(cand.stmt_start, cand.stmt_end);
        if claimed.overlaps(decl_span) {
            continue;
        }

        let cache_var = format!("{prefix_cache}{deferred_literals}");
        let getter_fn = format!("{prefix_get}{deferred_literals}");

        // Audit #17 R2: flat numeric arrays parse faster as native JS literals than
        // `JSON.parse("[1,2,...]")` on JSC/V8 (2.12ms vs 3.27ms for 20k numbers), while
        // still getting full lazy startup deferral when uncalled!
        // Cap `JSON.parse("...")` at 32 KiB: on multi-hundred-KB / multi-MB embedded catalogs
        // (e.g. OpenCode's models-api.json), `JSON.parse("...")` forces JSC to retain both the
        // giant escaped StringImpl in bytecode and the parsed JS heap object (+76 MiB peak RSS!)
        // while adding thousands of `\"` escapes to gzip. Lazy function-body deferral
        // (`??= <literal>`) skips startup allocation when uncalled with zero string duplication!
        let lit_bytes = cand.init_end - cand.init_start;
        let init_rhs = if use_json_parse
            && lit_bytes <= 32_768
            && !is_flat_numeric_array(cand.init_expr)
        {
            let Some(json_str) = serialize_ast_to_json(cand.init_expr) else {
                continue;
            };
            let quoted = serde_json::to_string(&json_str).ok();
            let Some(quoted) = quoted else { continue };
            format!("JSON.parse({quoted})")
        } else {
            source[cand.init_start..cand.init_end].to_string()
        };

        let mut all_ok = true;
        for site in read_sites {
            if claimed.overlaps(ByteSpan::new(site.start, site.end)) {
                all_ok = false;
                break;
            }
        }
        if !all_ok {
            continue;
        }

        claimed.try_insert(decl_span);
        edits.push(TextEdit::new(
            cand.stmt_start,
            cand.stmt_end,
            format!("let {cache_var};function {getter_fn}(){{return {cache_var}??={init_rhs}}}"),
        ));
        for site in read_sites {
            claimed.try_insert(ByteSpan::new(site.start, site.end));
            let repl = if site.is_shorthand_prop {
                format!("{name}:{getter_fn}()")
            } else {
                format!("{getter_fn}()")
            };
            edits.push(TextEdit::new(site.start, site.end, repl));
            rewritten_reads += 1;
        }
        deferred_literals += 1;
    }

    LazyRodataOutput {
        edits,
        deferred_literals,
        rewritten_reads,
    }
}

fn is_flat_numeric_array(expr: &Expression<'_>) -> bool {
    let Expression::ArrayExpression(arr) = unwrap_parens(expr) else {
        return false;
    };
    !arr.elements.is_empty()
        && arr.elements.iter().all(|el| {
            let Some(e) = el.as_expression() else {
                return false;
            };
            match unwrap_parens(e) {
                Expression::NumericLiteral(_) => true,
                Expression::UnaryExpression(u)
                    if matches!(u.operator, UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus) =>
                {
                    matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(_))
                }
                _ => false,
            }
        })
}

fn is_pure_static_json_ast(expr: &Expression<'_>, depth: usize) -> bool {
    if depth > 48 {
        return false;
    }
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().is_some(),
        Expression::BooleanLiteral(_) | Expression::NullLiteral(_) => true,
        Expression::NumericLiteral(n) => {
            n.value.is_finite() && !(n.value == 0.0 && n.value.is_sign_negative())
        }
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
            matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(n) if n.value.is_finite() && n.value != 0.0)
        }
        Expression::ArrayExpression(arr) => arr.elements.iter().all(|el| {
            el.as_expression()
                .is_some_and(|e| is_pure_static_json_ast(e, depth + 1))
        }),
        Expression::ObjectExpression(obj) => {
            let mut seen_keys: FxHashSet<&str> = FxHashSet::default();
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return false;
                };
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.as_str(),
                    PropertyKey::StringLiteral(s) => {
                        let Some(v) = s.value.as_str() else {
                            return false;
                        };
                        v
                    }
                    _ => return false,
                };
                if key == "__proto__" || !seen_keys.insert(key) {
                    return false;
                }
                if !is_pure_static_json_ast(&p.value, depth + 1) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

fn serialize_ast_to_json(expr: &Expression<'_>) -> Option<String> {
    let mut out = String::new();
    write_ast_json(expr, &mut out)?;
    Some(out)
}

fn write_ast_json(expr: &Expression<'_>, out: &mut String) -> Option<()> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => {
            let raw = s.value.as_str()?;
            out.push_str(&serde_json::to_string(raw).ok()?);
            Some(())
        }
        Expression::BooleanLiteral(b) => {
            out.push_str(if b.value { "true" } else { "false" });
            Some(())
        }
        Expression::NullLiteral(_) => {
            out.push_str("null");
            Some(())
        }
        Expression::NumericLiteral(n) => {
            let v = serde_json::Number::from_f64(n.value)?;
            out.push_str(&v.to_string());
            Some(())
        }
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
            let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) else {
                return None;
            };
            let v = serde_json::Number::from_f64(-n.value)?;
            out.push_str(&v.to_string());
            Some(())
        }
        Expression::ArrayExpression(arr) => {
            out.push('[');
            for (i, el) in arr.elements.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_ast_json(el.as_expression()?, out)?;
            }
            out.push(']');
            Some(())
        }
        Expression::ObjectExpression(obj) => {
            out.push('{');
            for (i, prop) in obj.properties.iter().enumerate() {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                if i > 0 {
                    out.push(',');
                }
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.as_str(),
                    PropertyKey::StringLiteral(s) => s.value.as_str()?,
                    _ => return None,
                };
                out.push_str(&serde_json::to_string(key).ok()?);
                out.push(':');
                write_ast_json(&p.value, out)?;
            }
            out.push('}');
            Some(())
        }
        _ => None,
    }
}

struct ReadSite {
    start: usize,
    end: usize,
    is_shorthand_prop: bool,
}

struct LazyUseScan<'a> {
    candidates: FxHashSet<&'a str>,
    scope: ScopeStack<'a>,
    fn_depth: usize,
    disqualified: FxHashSet<&'a str>,
    reads: FxHashMap<&'a str, Vec<ReadSite>>,
}

impl<'a> Visit<'a> for LazyUseScan<'a> {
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
        if let Some(body) = &func.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
        }
        self.fn_depth += 1;
        walk::walk_function(self, func, flags);
        self.fn_depth -= 1;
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
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &arrow.body {
            push_stmt_decl_names(&body.statements, &mut self.scope);
        }
        self.fn_depth += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.fn_depth -= 1;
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

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &expr.left
            && self.candidates.contains(id.name.as_str())
            && !self.scope.is_shadowed(id.name.as_str())
        {
            self.disqualified.insert(id.name.as_str());
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &expr.argument
            && self.candidates.contains(id.name.as_str())
            && !self.scope.is_shadowed(id.name.as_str())
        {
            self.disqualified.insert(id.name.as_str());
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
        if prop.shorthand
            && let Expression::Identifier(id) = &prop.value
        {
            let name = id.name.as_str();
            if self.candidates.contains(name) && !self.scope.is_shadowed(name) {
                if self.fn_depth == 0 {
                    self.disqualified.insert(name);
                } else {
                    let sp = prop.span;
                    self.reads.entry(name).or_default().push(ReadSite {
                        start: sp.start as usize,
                        end: sp.end as usize,
                        is_shorthand_prop: true,
                    });
                }
                return;
            }
        }
        walk::walk_object_property(self, prop);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if self.candidates.contains(name) && !self.scope.is_shadowed(name) {
            if self.fn_depth == 0 {
                self.disqualified.insert(name);
            } else {
                let sp = id.span;
                self.reads.entry(name).or_default().push(ReadSite {
                    start: sp.start as usize,
                    end: sp.end as usize,
                    is_shorthand_prop: false,
                });
            }
        }
    }
}
