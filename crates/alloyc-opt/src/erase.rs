use alloyc_adapter::ProvenanceIndex;
use alloyc_mir::{ReachabilityGraph, StmtNode, TextEdit};
use oxc_ast::ast::{
    BindingPattern, ClassElement, Expression, ObjectPropertyKind, Program, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

/// Lexically scope-aware free-identifier reference collector so minified function
/// parameters (`e`, `t`, `n`, `r`, `i`) never falsely pin top-level minified library vars!
struct RefCollector {
    refs: FxHashSet<String>,
    shadowed: FxHashSet<String>,
}

impl<'a> Visit<'a> for RefCollector {
    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let prev = self.shadowed.clone();
        if let Some(id) = &func.id {
            self.shadowed.insert(id.name.as_str().to_string());
        }
        for p in &func.params.items {
            let mut names = Vec::new();
            collect_binding_names(&p.pattern, &mut names);
            self.shadowed.extend(names);
        }
        if let Some(rest) = &func.params.rest {
            let mut names = Vec::new();
            collect_binding_names(&rest.rest.argument, &mut names);
            self.shadowed.extend(names);
        }
        walk::walk_function(self, func, flags);
        self.shadowed = prev;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let prev = self.shadowed.clone();
        for p in &arrow.params.items {
            let mut names = Vec::new();
            collect_binding_names(&p.pattern, &mut names);
            self.shadowed.extend(names);
        }
        if let Some(rest) = &arrow.params.rest {
            let mut names = Vec::new();
            collect_binding_names(&rest.rest.argument, &mut names);
            self.shadowed.extend(names);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed = prev;
    }

    fn visit_function_body(&mut self, body: &oxc_ast::ast::FunctionBody<'a>) {
        let prev = self.shadowed.clone();
        for s in &body.statements {
            match s {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        let mut names = Vec::new();
                        collect_binding_names(&d.id, &mut names);
                        self.shadowed.extend(names);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.shadowed.insert(id.name.as_str().to_string());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.shadowed.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            }
        }
        walk::walk_function_body(self, body);
        self.shadowed = prev;
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let prev = self.shadowed.clone();
        for s in &block.body {
            match s {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        let mut names = Vec::new();
                        collect_binding_names(&d.id, &mut names);
                        self.shadowed.extend(names);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.shadowed.insert(id.name.as_str().to_string());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.shadowed.insert(id.name.as_str().to_string());
                    }
                }
                _ => {}
            }
        }
        walk::walk_block_statement(self, block);
        self.shadowed = prev;
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let prev = self.shadowed.clone();
        if let Some(param) = &clause.param {
            let mut names = Vec::new();
            collect_binding_names(&param.pattern, &mut names);
            self.shadowed.extend(names);
        }
        walk::walk_catch_clause(self, clause);
        self.shadowed = prev;
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let prev = self.shadowed.clone();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                let mut names = Vec::new();
                collect_binding_names(&d.id, &mut names);
                self.shadowed.extend(names);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.shadowed = prev;
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let prev = self.shadowed.clone();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                let mut names = Vec::new();
                collect_binding_names(&d.id, &mut names);
                self.shadowed.extend(names);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.shadowed = prev;
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let prev = self.shadowed.clone();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                let mut names = Vec::new();
                collect_binding_names(&d.id, &mut names);
                self.shadowed.extend(names);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.shadowed = prev;
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if !self.shadowed.contains(name) {
            self.refs.insert(name.to_string());
        }
    }
}

fn collect_refs_stmt(stmt: &Statement<'_>) -> FxHashSet<String> {
    let mut c = RefCollector {
        refs: FxHashSet::default(),
        shadowed: FxHashSet::default(),
    };
    c.visit_statement(stmt);
    c.refs
}

fn collect_refs_expr(expr: &oxc_ast::ast::Expression<'_>) -> FxHashSet<String> {
    let mut c = RefCollector {
        refs: FxHashSet::default(),
        shadowed: FxHashSet::default(),
    };
    c.visit_expression(expr);
    c.refs
}

fn collect_binding_names(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str().to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    collect_binding_names(bp, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => collect_binding_names(&assign.left, out),
    }
}

fn is_known_lib_init(text: &str) -> bool {
    let t = text.trim();
    if t.contains("__zod_global")
        || t.contains("__export(")
        || t.contains("SmartRouter")
        || t.contains("xstate.init")
        || (t.starts_with("init_") && t.ends_with("();"))
    {
        return true;
    }
    // Minified TypeScript/esbuild namespace guard: `Kl||(Kl={});` or `Kl??(Kl={});`
    // (Handled separately via safe dead-var check; only pure `X||(X={})` with no side effects!)
    let stripped_semi = t.trim_end_matches(';').trim();
    if let Some((lhs, rhs)) = stripped_semi
        .split_once("||")
        .or_else(|| stripped_semi.split_once("??"))
    {
        let lhs = lhs.trim();
        let rhs = rhs.trim();
        if !lhs.is_empty()
            && lhs
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
            && (rhs == format!("({lhs}={{}})") || rhs == format!("({lhs} = {{}})"))
        {
            return true;
        }
    }
    false
}

fn is_pure_class_elements(elements: &[ClassElement<'_>]) -> bool {
    elements.iter().all(|el| match el {
        ClassElement::StaticBlock(_) => false,
        ClassElement::PropertyDefinition(p) => {
            !p.key.is_expression()
                && (!p.r#static
                    || p.value
                        .as_ref()
                        .is_none_or(is_pure_initializer_expr))
        }
        ClassElement::MethodDefinition(m) => !m.key.is_expression(),
        ClassElement::AccessorProperty(a) => {
            !a.key.is_expression()
                && (!a.r#static
                    || a.value
                        .as_ref()
                        .is_none_or(is_pure_initializer_expr))
        }
        ClassElement::TSIndexSignature(_) => true,
    })
}

/// Pure top-level initializer check: safe to drop even in mutual cycles (`HonoRequest <-> parseBody`)
/// when another symbol from the same package survives.
fn is_pure_initializer_expr(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::ParenthesizedExpression(p) => is_pure_initializer_expr(&p.expression),
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::Identifier(id) => matches!(id.name.as_str(), "undefined" | "NaN" | "Infinity"),
        Expression::TemplateLiteral(t) => t.expressions.iter().all(is_pure_initializer_expr),
        Expression::ClassExpression(c) => {
            c.heritage
                .as_ref()
                .is_none_or(|h| matches!(&h.expression, Expression::Identifier(_)))
                && is_pure_class_elements(&c.body.body)
        }
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .all(|el| el.as_expression().is_none_or(is_pure_initializer_expr)),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| match prop {
            ObjectPropertyKind::ObjectProperty(p) => {
                !p.key.is_expression() && is_pure_initializer_expr(&p.value)
            }
            ObjectPropertyKind::MethodProperty(m) => !m.key.is_expression(),
            ObjectPropertyKind::SpreadProperty(_) => false,
        }),
        Expression::UnaryExpression(u) => is_pure_initializer_expr(&u.argument),
        Expression::CallExpression(call) => {
            if let Expression::Identifier(id) = &call.callee {
                if id.name.as_str() == "Symbol" {
                    return call
                        .arguments
                        .iter()
                        .all(|a| a.as_expression().is_some_and(is_pure_initializer_expr));
                }
            }
            if let Expression::StaticMemberExpression(me) = &call.callee {
                if let Expression::Identifier(obj) = &me.object {
                    if obj.name.as_str() == "Object"
                        && matches!(me.property.name.as_str(), "freeze" | "create")
                    {
                        return call
                            .arguments
                            .iter()
                            .all(|a| a.as_expression().is_some_and(is_pure_initializer_expr));
                    }
                }
            }
            false
        }
        Expression::NewExpression(ne) => {
            if let Expression::Identifier(id) = &ne.callee {
                if matches!(id.name.as_str(), "RegExp" | "Set" | "Map" | "WeakMap" | "WeakSet") {
                    return ne
                        .arguments
                        .iter()
                        .all(|a| a.as_expression().is_some_and(is_pure_initializer_expr));
                }
            }
            false
        }
        _ => false,
    }
}

fn is_pure_top_level_decl_stmt(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::FunctionDeclaration(_) => true,
        Statement::ClassDeclaration(c) => {
            c.heritage
                .as_ref()
                .is_none_or(|h| matches!(&h.expression, Expression::Identifier(_)))
                && is_pure_class_elements(&c.body.body)
        }
        Statement::VariableDeclaration(vd) => vd
            .declarations
            .iter()
            .all(|d| d.init.as_ref().is_none_or(is_pure_initializer_expr)),
        _ => false,
    }
}

fn looks_like_erased_lib_decl(text: &str, erased_pkgs: &FxHashSet<String>) -> bool {
    if text.contains("/* @__PURE__ */")
        || text.contains("/*#__PURE__*/")
        || text.contains("__esm(")
        || text.contains("__commonJS(")
    {
        return true;
    }
    if erased_pkgs.contains("zod")
        && (text.contains("$Zod")
            || text.contains("ZodError")
            || text.contains("ZodType")
            || text.contains("ZodString")
            || text.contains("ZodObject")
            || text.contains("_zod")
            || text.contains("new WeakSet([Object.prototype"))
    {
        return true;
    }
    if erased_pkgs.contains("hono")
        && (text.contains("SmartRouter")
            || text.contains("HonoBase")
            || text.contains("RegExpRouter")
            || text.contains("LinearRouter")
            || text.contains("TrieRouter"))
    {
        return true;
    }
    if erased_pkgs.contains("valibot") && text.contains("~run") {
        return true;
    }
    false
}

/// Identify bundler `__export` runtime helper identifiers (both unminified `__export`
/// and minified esbuild helpers like `be = (e, r) => { for (var i in r) Oe(e, i, { get: r[i], enumerable: !0 }) }`).
/// R10-2 sound: never matches user `register(r, map) { Object.assign(r, map) }`.
fn collect_export_helper_names(program: &Program<'_>, source: &str) -> FxHashSet<String> {
    let mut helpers = FxHashSet::default();
    helpers.insert("__export".to_string());
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                        let sp = init.span();
                        let t = &source[sp.start as usize..sp.end as usize];
                        if t.contains("enumerable")
                            && t.contains("get:")
                            && (t.contains("for(") || t.contains("for ("))
                        {
                            helpers.insert(id.name.as_str().to_string());
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    let sp = f.span();
                    let t = &source[sp.start as usize..sp.end as usize];
                    if t.contains("enumerable")
                        && t.contains("get:")
                        && (t.contains("for(") || t.contains("for ("))
                    {
                        helpers.insert(id.name.as_str().to_string());
                    }
                }
            }
            _ => {}
        }
    }
    helpers
}

/// Extract the target namespace identifier `ns` from `__export(ns, { ... })` or minified `be(ns, { ... })`.
fn extract_export_ns_target_ast(
    stmt: &Statement<'_>,
    export_helpers: &FxHashSet<String>,
) -> Option<String> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let Expression::CallExpression(call) = &es.expression else {
        return None;
    };
    let Expression::Identifier(callee_id) = &call.callee else {
        return None;
    };
    if !export_helpers.contains(callee_id.name.as_str()) || call.arguments.len() < 2 {
        return None;
    }
    let Some(Expression::Identifier(target_id)) = call.arguments[0].as_expression() else {
        return None;
    };
    Some(target_id.name.as_str().to_string())
}

pub struct EraseOutput {
    pub edits: Vec<TextEdit>,
    pub deleted_statements: usize,
}

/// Compute O(V + E) dead library erasure edits using `alloyc_mir::ReachabilityGraph`.
pub fn compute_dead_library_erase(
    program: &Program<'_>,
    source: &str,
    erased_pkgs: &FxHashSet<String>,
    provenance: Option<&ProvenanceIndex>,
    prefix_shift: usize,
) -> EraseOutput {
    if erased_pkgs.is_empty() {
        return EraseOutput {
            edits: Vec::new(),
            deleted_statements: 0,
        };
    }

    let export_helpers = collect_export_helper_names(program, source);

    // Without provenance, transitively identify erased-library declarations so internal Zod/Hono
    // helper vars (e.g. `var X = zodHelper(...)`) are not falsely marked as user side-effect roots,
    // while user side-effecting decls (`var unused = bump()`, `class C { static x = (ran = true) }`)
    // ALWAYS stay roots (R10-1 & R10-3)!
    let mut lib_decl_stmts: FxHashSet<usize> = FxHashSet::default();
    if provenance.is_none() {
        let mut stmt_decl_names: Vec<Vec<String>> = Vec::with_capacity(program.body.len());
        let mut stmt_ref_sets: Vec<FxHashSet<String>> = Vec::with_capacity(program.body.len());
        let mut lib_names: FxHashSet<String> = FxHashSet::default();
        for (idx, stmt) in program.body.iter().enumerate() {
            let mut ds = Vec::new();
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        collect_binding_names(&d.id, &mut ds);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        ds.push(id.name.as_str().to_string());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        ds.push(id.name.as_str().to_string());
                    }
                }
                _ => {}
            }
            let span = stmt.span();
            let text = &source[span.start as usize..span.end as usize];
            if let Some(ns) = extract_export_ns_target_ast(stmt, &export_helpers) {
                lib_decl_stmts.insert(idx);
                lib_names.insert(ns);
            }
            if looks_like_erased_lib_decl(text, erased_pkgs) || is_known_lib_init(text) {
                lib_decl_stmts.insert(idx);
                lib_names.extend(ds.iter().cloned());
            }
            stmt_decl_names.push(ds);
            stmt_ref_sets.push(collect_refs_stmt(stmt));
        }
        // Fixpoint: any decl statement referencing a known erased-library symbol is also library code
        // (excluding statements with our own compiled adapter markers `__ak_`)
        for _ in 0..6 {
            let prev = lib_decl_stmts.len();
            for (idx, stmt) in program.body.iter().enumerate() {
                if lib_decl_stmts.contains(&idx) {
                    continue;
                }
                if matches!(
                    stmt,
                    Statement::VariableDeclaration(_)
                        | Statement::FunctionDeclaration(_)
                        | Statement::ClassDeclaration(_)
                ) {
                    let span = stmt.span();
                    let text = &source[span.start as usize..span.end as usize];
                    if text.contains("__ak_") {
                        continue;
                    }
                    if stmt_ref_sets[idx].iter().any(|r| lib_names.contains(r)) {
                        lib_decl_stmts.insert(idx);
                        lib_names.extend(stmt_decl_names[idx].iter().cloned());
                    }
                }
            }
            if lib_decl_stmts.len() == prev {
                break;
            }
        }
    }

    let mut nodes = Vec::with_capacity(program.body.len());
    // Track `__export(ns, ...)` statements so if `ns` stays live, `__export(ns, ...)` MUST stay live too!
    let mut export_init_for_ns: FxHashMap<String, Vec<usize>> = FxHashMap::default();

    for (idx, stmt) in program.body.iter().enumerate() {
        let span = stmt.span();
        let start = span.start as usize;
        let end = span.end as usize;
        let mut decls = Vec::new();
        let mut is_decl_stmt = false;
        let mut is_root = false;

        match stmt {
            Statement::VariableDeclaration(vd) => {
                is_decl_stmt = true;
                for d in &vd.declarations {
                    collect_binding_names(&d.id, &mut decls);
                }
                // R10-1: Side-effecting user top-level VariableDeclaration MUST remain a root!
                if !is_pure_top_level_decl_stmt(stmt) {
                    if let Some(prov) = provenance {
                        let orig_pos = start.saturating_sub(prefix_shift);
                        if !erased_pkgs.contains(prov.pkg_at(orig_pos)) {
                            is_root = true;
                        }
                    } else if !lib_decl_stmts.contains(&idx) {
                        is_root = true;
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                is_decl_stmt = true;
                if let Some(id) = &f.id {
                    decls.push(id.name.as_str().to_string());
                }
            }
            Statement::ClassDeclaration(c) => {
                is_decl_stmt = true;
                if let Some(id) = &c.id {
                    decls.push(id.name.as_str().to_string());
                }
                // R10-3: Unused class with static field side effect / static block MUST remain a root!
                if !is_pure_top_level_decl_stmt(stmt) {
                    if let Some(prov) = provenance {
                        let orig_pos = start.saturating_sub(prefix_shift);
                        if !erased_pkgs.contains(prov.pkg_at(orig_pos)) {
                            is_root = true;
                        }
                    } else if !lib_decl_stmts.contains(&idx) {
                        is_root = true;
                    }
                }
            }
            Statement::ExportNamedDeclaration(_)
            | Statement::ExportDefaultDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::ImportDeclaration(_) => {
                is_root = true;
            }
            Statement::ExpressionStatement(_) => {
                let text = &source[start..end];
                let is_export_call = if let Some(ns) = extract_export_ns_target_ast(stmt, &export_helpers) {
                    export_init_for_ns.entry(ns).or_default().push(idx);
                    true
                } else {
                    false
                };
                if let Some(prov) = provenance {
                    let orig_pos = start.saturating_sub(prefix_shift);
                    let pkg = prov.pkg_at(orig_pos);
                    // R10-2: With provenance, ONLY statements belonging to an erased package are non-root!
                    if !erased_pkgs.contains(pkg) {
                        is_root = true;
                    }
                } else if !is_export_call && !is_known_lib_init(text) {
                    is_root = true;
                }
            }
            _ => {
                is_root = true;
            }
        }

        let belongs_to_erased_pkg = is_pure_top_level_decl_stmt(stmt)
            || provenance.map_or(true, |prov| {
                let orig_pos = start.saturating_sub(prefix_shift);
                let pkg = prov.pkg_at(orig_pos);
                erased_pkgs.contains(pkg) || pkg == "<unmapped>"
            });

        let refs = collect_refs_stmt(stmt);
        nodes.push(StmtNode {
            index: idx,
            start,
            end,
            decls,
            refs,
            is_root,
            belongs_to_erased_pkg,
            is_decl_stmt,
        });
    }

    let graph = ReachabilityGraph::build(nodes);
    let mut live = graph.compute_live_set(provenance.is_some());

    // Fixed-point: keep `__export(ns, { ... })` alive whenever `ns` itself survived
    // (transitively, so surviving `schemas_exports2` -> `util_exports` keeps `__export(util_exports, ...)` too)!
    if !export_init_for_ns.is_empty() {
        loop {
            let mut extra_q = Vec::new();
            for (ns, init_indices) in &export_init_for_ns {
                if let Some(&def_idx) = graph.defs_by_name.get(ns) {
                    if live.contains(&def_idx) {
                        for &ii in init_indices {
                            if live.insert(ii) {
                                extra_q.push(ii);
                            }
                        }
                    }
                }
            }
            if extra_q.is_empty() {
                break;
            }
            while let Some(idx) = extra_q.pop() {
                for r in &graph.nodes[idx].refs {
                    if let Some(&def_idx) = graph.defs_by_name.get(r) {
                        if live.insert(def_idx) {
                            extra_q.push(def_idx);
                        }
                    }
                }
            }
        }
    }

    // Precompute global reference counts across live statements for multi-declarator `var` pruning
    let mut global_live_refs: FxHashMap<&str, usize> = FxHashMap::default();
    for &l_idx in &live {
        for r in &graph.nodes[l_idx].refs {
            *global_live_refs.entry(r.as_str()).or_insert(0) += 1;
        }
    }

    let mut edits = Vec::new();
    let mut deleted_statements = 0usize;

    for (idx, stmt) in program.body.iter().enumerate() {
        let node = &graph.nodes[idx];
        if live.contains(&idx) {
            // Prune dead library declarators inside a live minified multi-declarator `var a=..., b=...;`
            if let Statement::VariableDeclaration(vd) = stmt {
                if vd.declarations.len() > 1 {
                    let mut local_defs: FxHashMap<String, usize> = FxHashMap::default();
                    let mut local_refs: Vec<FxHashSet<String>> = Vec::with_capacity(vd.declarations.len());
                    let mut decl_names: Vec<Vec<String>> = Vec::with_capacity(vd.declarations.len());

                    for (di, d) in vd.declarations.iter().enumerate() {
                        let mut ns = Vec::new();
                        collect_binding_names(&d.id, &mut ns);
                        for n in &ns {
                            local_defs.insert(n.clone(), di);
                        }
                        decl_names.push(ns);
                        local_refs.push(
                            d.init
                                .as_ref()
                                .map(collect_refs_expr)
                                .unwrap_or_default(),
                        );
                    }

                    let mut keep = FxHashSet::default();
                    let mut lq = Vec::new();
                    for (di, ns) in decl_names.iter().enumerate() {
                        let needed = ns.iter().any(|n| {
                            let total = global_live_refs.get(n.as_str()).copied().unwrap_or(0);
                            let self_cnt = usize::from(node.refs.contains(n));
                            total > self_cnt
                        });
                        // R10-1: NEVER drop a dead declarator with a potentially side-effecting initializer!
                        let has_side_effect = vd.declarations[di]
                            .init
                            .as_ref()
                            .is_some_and(|e| !is_pure_initializer_expr(e));
                        if needed || has_side_effect {
                            keep.insert(di);
                            lq.push(di);
                        }
                    }

                    while let Some(di) = lq.pop() {
                        for r in &local_refs[di] {
                            if let Some(&target) = local_defs.get(r) {
                                if keep.insert(target) {
                                    lq.push(target);
                                }
                            }
                        }
                    }

                    if !keep.is_empty() && keep.len() < vd.declarations.len() {
                        let kw = match vd.kind {
                            VariableDeclarationKind::Const => "const",
                            VariableDeclarationKind::Let => "let",
                            VariableDeclarationKind::Var => "var",
                            _ => "var",
                        };
                        let kept: Vec<&str> = vd
                            .declarations
                            .iter()
                            .enumerate()
                            .filter(|(di, _)| keep.contains(di))
                            .map(|(_, d)| {
                                let s = d.span();
                                &source[s.start as usize..s.end as usize]
                            })
                            .collect();
                        edits.push(TextEdit::new(
                            node.start,
                            node.end,
                            format!("{kw} {};", kept.join(",")),
                        ));
                        deleted_statements += vd.declarations.len() - keep.len();
                    }
                }
            }
            continue;
        }

        edits.push(TextEdit::delete(node.start, node.end));
        deleted_statements += 1;
    }

    EraseOutput {
        edits,
        deleted_statements,
    }
}
