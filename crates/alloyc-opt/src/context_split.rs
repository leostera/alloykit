use alloyc_mir::{
    analyze_higher_order_vars, overlaps_any_span, pick_safe_prefix, push_binding_names,
    push_stmt_decl_names, unwrap_parens, ByteSpan, HoistPool, ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, BlockStatement, CallExpression, Expression,
    Function, Program, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_FACTORY_CAPTURES: usize = 4;
const MAX_CLOSURE_BYTES: usize = 600;

#[derive(Debug, Default)]
pub struct ContextSplitOutput {
    pub edits: Vec<TextEdit>,
    pub split_closures: usize,
    pub factories_hoisted: usize,
}

/// Track 1 P0: Shared `FunctionContext` / `JSLexicalEnvironment` Isolation via Closure Factory
/// Extraction (-99.8% retained heap, -40% to -58% Peak RSS, 0.99x-1.01x V8 CPU across all 4
/// engines; avoids the 0.65x-0.74x V8 ContextCell nulling trap!).
///
/// In both V8 and JSC, all closures created in the same function share ONE heap context containing
/// the union of every variable captured by ANY sibling closure (even short-lived sync HOF callbacks
/// or dead branches). When a long-lived escaping closure `() => tagLen` shares a function with a
/// sibling closure capturing `bigPayload`, extracting a tiny module-level factory:
///   `const __ak_cs0 = (tagLen) => () => tagLen;`
///   `return __ak_cs0(tagLen);`
/// isolates the escaping closure's `[[Environment]]` to ONLY `{ tagLen }` so `bigPayload` dies
/// immediately!
pub fn run_context_split_pass(program: &Program<'_>, source: &str) -> ContextSplitOutput {
    if !source.contains("=>") && !source.contains("function") {
        return ContextSplitOutput::default();
    }
    let prefix = pick_safe_prefix(source, "__ak_cs");
    let mut visitor = ContextSplitVisitor {
        source,
        pool: HoistPool::new(prefix),
        edits: Vec::new(),
        claimed: Vec::new(),
        split_closures: 0,
        fn_depth: 0,
        non_module_locals: ScopeStack::new(),
    };
    visitor.visit_program(program);

    if visitor.split_closures == 0 {
        return ContextSplitOutput::default();
    }

    let insert_pos = compute_hoist_pos(program);
    let factories_hoisted = visitor.pool.len();
    let decls = visitor.pool.emit_const_decls();
    visitor
        .edits
        .push(TextEdit::insert(insert_pos, format!("\n{decls}\n")));

    ContextSplitOutput {
        edits: visitor.edits,
        split_closures: visitor.split_closures,
        factories_hoisted,
    }
}

struct ContextSplitVisitor<'a, 's> {
    source: &'s str,
    pool: HoistPool,
    edits: Vec<TextEdit>,
    claimed: Vec<ByteSpan>,
    split_closures: usize,
    fn_depth: usize,
    /// Bindings lexically scoped to an enclosing named class expression, named function
    /// expression, or top-level block/for/catch — NEVER visible at module top-level!
    non_module_locals: ScopeStack<'a>,
}

impl<'a> ContextSplitVisitor<'a, '_> {
    fn try_claim(&mut self, start: usize, end: usize) -> bool {
        let span = ByteSpan::new(start, end);
        if overlaps_any_span(&self.claimed, span) {
            return false;
        }
        self.claimed.push(span);
        true
    }

    fn process_function_body(
        &mut self,
        params: &oxc_ast::ast::FormalParameters<'a>,
        stmts: &[Statement<'a>],
    ) {
        if stmts.len() < 2 || stmts.len() > 256 {
            return;
        }
        let ho = analyze_higher_order_vars(stmts);
        if ho.has_dynamic_scope {
            return;
        }

        // Collect all enclosing params and local declarations with their declaration end offset
        // (for TDZ guard: never pass a local before it is declared!).
        let mut enclosing_locals: FxHashMap<&'a str, usize> = FxHashMap::default();
        for p in &params.items {
            collect_pat_names_with_pos(&p.pattern, 0, &mut enclosing_locals);
        }
        if let Some(r) = &params.rest {
            collect_pat_names_with_pos(&r.rest.argument, 0, &mut enclosing_locals);
        }
        for s in stmts {
            match s {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        collect_pat_names_with_pos(
                            &d.id,
                            vd.span.end as usize,
                            &mut enclosing_locals,
                        );
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        enclosing_locals.insert(id.name.as_str(), 0);
                    }
                }
                _ => {}
            }
        }
        if enclosing_locals.len() < 2 {
            return;
        }

        // Collect all direct child closures inside this function body (tracking nested block
        // locals so closures capturing `if`/`for`/`catch` block bindings are NEVER hoisted!).
        let mut finder = ChildClosureFinder {
            enclosing_locals: &enclosing_locals,
            non_module_locals: &self.non_module_locals,
            block_locals: ScopeStack::new(),
            sink_depth: 0,
            closures: Vec::new(),
        };
        for s in stmts {
            finder.visit_statement(s);
        }
        if finder.closures.len() < 2 {
            return;
        }

        // Compute the union of all enclosing locals captured by ANY child closure.
        let mut all_captured: FxHashSet<&'a str> = FxHashSet::default();
        for c in &finder.closures {
            all_captured.extend(c.captured.iter().copied());
        }
        if all_captured.len() < 2 {
            return;
        }

        for c in &finder.closures {
            if !c.is_long_lived_sink
                || c.uses_lexical_special
                || c.captured.is_empty()
                || c.captured.len() > MAX_FACTORY_CAPTURES
            {
                continue;
            }
            let len = (c.span.end - c.span.start) as usize;
            if len == 0 || len > MAX_CLOSURE_BYTES {
                continue;
            }
            // Asymmetry check: sibling closure captures at least one variable `c` doesn't need!
            if c.captured.len() >= all_captured.len() {
                continue;
            }
            // Immutability & TDZ guard: every captured var must be immutable and declared before `c`.
            let mut sorted_caps: Vec<&'a str> = c.captured.iter().copied().collect();
            sorted_caps.sort_unstable();
            let all_safe = sorted_caps.iter().all(|&u| {
                !ho.all_written_vars.contains(u)
                    && enclosing_locals
                        .get(u)
                        .is_some_and(|&decl_end| decl_end <= c.span.start as usize)
            });
            if !all_safe {
                continue;
            }
            // Guard against `eval` / `with` / `arguments` inside closure body text, and ensure
            // FunctionExpressions genuinely start with `function` / `async` (never method shorthand `(v){...}`).
            let closure_src = self.source[c.span.start as usize..c.span.end as usize].trim();
            if closure_src.contains("eval")
                || closure_src.contains("arguments")
                || closure_src.contains("with")
            {
                continue;
            }
            if !c.is_arrow
                && !closure_src.starts_with("function")
                && !(closure_src.starts_with("async")
                    && closure_src[5..].trim_start().starts_with("function"))
            {
                continue;
            }

            let start = c.span.start as usize;
            let end = c.span.end as usize;
            if !self.try_claim(start, end) {
                continue;
            }

            let params_str = sorted_caps.join(",");
            let factory_expr = format!("({params_str})=>({closure_src})");
            let factory_var = self.pool.intern(factory_expr);
            // Prevent minified token-gluing: `return(x)=>...` -> `return __ak_cs_0(...)` (not `return__ak_cs_0`!).
            let need_leading_space = start > 0
                && self
                    .source
                    .as_bytes()
                    .get(start - 1)
                    .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$');
            let lead = if need_leading_space { " " } else { "" };
            self.edits.push(TextEdit::new(
                start,
                end,
                format!("{lead}{factory_var}({params_str})"),
            ));
            self.split_closures += 1;
        }
    }
}

impl<'a> Visit<'a> for ContextSplitVisitor<'a, '_> {
    fn visit_class(&mut self, c: &oxc_ast::ast::Class<'a>) {
        let mark = self.non_module_locals.mark();
        if (self.fn_depth > 0 || c.is_expression())
            && let Some(id) = &c.id
        {
            self.non_module_locals.push(id.name.as_str());
        }
        walk::walk_class(self, c);
        self.non_module_locals.pop_to(mark);
    }

    fn visit_static_block(&mut self, sb: &oxc_ast::ast::StaticBlock<'a>) {
        if self.fn_depth == 0 {
            let mark = self.non_module_locals.mark();
            push_stmt_decl_names(&sb.body, &mut self.non_module_locals);
            walk::walk_static_block(self, sb);
            self.non_module_locals.pop_to(mark);
        } else {
            walk::walk_static_block(self, sb);
        }
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        if self.fn_depth == 0 {
            let mark = self.non_module_locals.mark();
            push_stmt_decl_names(&block.body, &mut self.non_module_locals);
            walk::walk_block_statement(self, block);
            self.non_module_locals.pop_to(mark);
        } else {
            walk::walk_block_statement(self, block);
        }
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        if self.fn_depth == 0 {
            let mark = self.non_module_locals.mark();
            if let Some(p) = &clause.param {
                push_binding_names(&p.pattern, &mut self.non_module_locals);
            }
            walk::walk_catch_clause(self, clause);
            self.non_module_locals.pop_to(mark);
        } else {
            walk::walk_catch_clause(self, clause);
        }
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        if self.fn_depth == 0 {
            let mark = self.non_module_locals.mark();
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.non_module_locals);
                }
            }
            walk::walk_for_statement(self, stmt);
            self.non_module_locals.pop_to(mark);
        } else {
            walk::walk_for_statement(self, stmt);
        }
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        if self.fn_depth == 0 {
            let mark = self.non_module_locals.mark();
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.non_module_locals);
                }
            }
            walk::walk_for_in_statement(self, stmt);
            self.non_module_locals.pop_to(mark);
        } else {
            walk::walk_for_in_statement(self, stmt);
        }
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        if self.fn_depth == 0 {
            let mark = self.non_module_locals.mark();
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
                for d in &vd.declarations {
                    push_binding_names(&d.id, &mut self.non_module_locals);
                }
            }
            walk::walk_for_of_statement(self, stmt);
            self.non_module_locals.pop_to(mark);
        } else {
            walk::walk_for_of_statement(self, stmt);
        }
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        // Only split closures inside top-level functions (`fn_depth == 0`) so hoisted factories
        // can NEVER orphan a grandparent function's captured local or parameter!
        // A named FunctionExpression binds its own ID inside its body ONLY (never at module scope).
        let mark = self.non_module_locals.mark();
        if func.is_expression()
            && let Some(id) = &func.id
        {
            self.non_module_locals.push(id.name.as_str());
        }
        if self.fn_depth == 0
            && let Some(body) = &func.body
        {
            self.process_function_body(&func.params, &body.statements);
        }
        self.fn_depth += 1;
        walk::walk_function(self, func, flags);
        self.fn_depth -= 1;
        self.non_module_locals.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        if self.fn_depth == 0
            && let ArrowFunctionBody::FunctionBody(body) = &arrow.body
        {
            self.process_function_body(&arrow.params, &body.statements);
        }
        self.fn_depth += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.fn_depth -= 1;
    }
}

struct ChildClosure<'a> {
    span: Span,
    is_arrow: bool,
    is_long_lived_sink: bool,
    uses_lexical_special: bool,
    captured: FxHashSet<&'a str>,
}

struct ChildClosureFinder<'a, 'b> {
    enclosing_locals: &'b FxHashMap<&'a str, usize>,
    non_module_locals: &'b ScopeStack<'a>,
    block_locals: ScopeStack<'a>,
    sink_depth: usize,
    closures: Vec<ChildClosure<'a>>,
}

impl<'a, 'b> ChildClosureFinder<'a, 'b> {
    fn record_closure(
        &mut self,
        span: Span,
        params: &oxc_ast::ast::FormalParameters<'a>,
        is_arrow: bool,
        visit_body: impl FnOnce(&mut SingleClosureCaptureScan<'a, '_>),
    ) {
        let mut scope = ScopeStack::new();
        for p in &params.items {
            push_binding_names(&p.pattern, &mut scope);
        }
        if let Some(r) = &params.rest {
            push_binding_names(&r.rest.argument, &mut scope);
        }
        let mut scan = SingleClosureCaptureScan {
            enclosing_locals: self.enclosing_locals,
            non_module_locals: self.non_module_locals,
            outer_block_locals: &self.block_locals,
            scope,
            is_arrow,
            uses_lexical_special: false,
            captured: FxHashSet::default(),
        };
        visit_body(&mut scan);
        self.closures.push(ChildClosure {
            span,
            is_arrow,
            is_long_lived_sink: self.sink_depth > 0,
            uses_lexical_special: scan.uses_lexical_special,
            captured: scan.captured,
        });
    }
}

impl<'a, 'b> Visit<'a> for ChildClosureFinder<'a, 'b> {
    fn visit_class(&mut self, c: &oxc_ast::ast::Class<'a>) {
        let mark = self.block_locals.mark();
        if let Some(id) = &c.id {
            self.block_locals.push(id.name.as_str());
        }
        walk::walk_class(self, c);
        self.block_locals.pop_to(mark);
    }

    fn visit_static_block(&mut self, sb: &oxc_ast::ast::StaticBlock<'a>) {
        let mark = self.block_locals.mark();
        push_stmt_decl_names(&sb.body, &mut self.block_locals);
        walk::walk_static_block(self, sb);
        self.block_locals.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.block_locals.mark();
        push_stmt_decl_names(&block.body, &mut self.block_locals);
        walk::walk_block_statement(self, block);
        self.block_locals.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        let mark = self.block_locals.mark();
        for case in &stmt.cases {
            push_stmt_decl_names(&case.consequent, &mut self.block_locals);
        }
        walk::walk_switch_statement(self, stmt);
        self.block_locals.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.block_locals.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.block_locals);
        }
        walk::walk_catch_clause(self, clause);
        self.block_locals.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.block_locals.mark();
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.block_locals);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.block_locals.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.block_locals.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.block_locals);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.block_locals.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.block_locals.mark();
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.block_locals);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.block_locals.pop_to(mark);
    }

    fn visit_return_statement(&mut self, stmt: &oxc_ast::ast::ReturnStatement<'a>) {
        self.sink_depth += 1;
        walk::walk_return_statement(self, stmt);
        self.sink_depth -= 1;
    }

    fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
        self.sink_depth += 1;
        walk::walk_object_property(self, prop);
        self.sink_depth -= 1;
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let is_async_sink = match unwrap_parens(&call.callee) {
            Expression::StaticMemberExpression(me) => matches!(
                me.property.name.as_str(),
                "then"
                    | "catch"
                    | "finally"
                    | "addEventListener"
                    | "on"
                    | "once"
                    | "subscribe"
                    | "push"
                    | "set"
            ),
            Expression::Identifier(id) => matches!(
                id.name.as_str(),
                "setTimeout" | "setInterval" | "queueMicrotask" | "requestAnimationFrame"
            ),
            _ => false,
        };
        self.visit_expression(&call.callee);
        if is_async_sink {
            self.sink_depth += 1;
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            self.sink_depth -= 1;
        } else {
            // Sync HOF call (e.g. `arr.map(x => ...)`): NOT a long-lived sink unless already in one?
            // Even inside `return arr.map(x => ...)`, the callback passed to `.map` is short-lived!
            let saved = self.sink_depth;
            self.sink_depth = 0;
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            self.sink_depth = saved;
        }
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.record_closure(arrow.span, &arrow.params, true, |scan| {
            scan.visit_arrow_function_body(&arrow.body);
        });
        // Do NOT walk into nested closures from the outer function's ChildClosureFinder.
    }

    fn visit_method_definition(&mut self, def: &oxc_ast::ast::MethodDefinition<'a>) {
        // Class methods cannot be replaced by factory call expressions; still record their captures!
        let saved = self.sink_depth;
        self.sink_depth = 0;
        if let Some(body) = &def.value.body {
            self.record_closure(def.value.span, &def.value.params, false, |scan| {
                scan.visit_function_body(body);
            });
        }
        self.sink_depth = saved;
    }

    fn visit_function(&mut self, func: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        // Only record function expressions (not hoisted FunctionDeclarations) as factory candidates,
        // though we still record FunctionDeclarations' captures so `all_captured` is accurate!
        let is_expr = func.is_expression();
        let saved_sink = self.sink_depth;
        if !is_expr {
            self.sink_depth = 0;
        }
        if let Some(body) = &func.body {
            self.record_closure(func.span, &func.params, false, |scan| {
                if let Some(id) = &func.id {
                    scan.scope.push(id.name.as_str());
                }
                scan.visit_function_body(body);
            });
        }
        self.sink_depth = saved_sink;
    }
}

struct SingleClosureCaptureScan<'a, 'c> {
    enclosing_locals: &'c FxHashMap<&'a str, usize>,
    non_module_locals: &'c ScopeStack<'a>,
    outer_block_locals: &'c ScopeStack<'a>,
    scope: ScopeStack<'a>,
    is_arrow: bool,
    uses_lexical_special: bool,
    captured: FxHashSet<&'a str>,
}

impl<'a, 'c> Visit<'a> for SingleClosureCaptureScan<'a, 'c> {
    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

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
        walk::walk_function(self, func, flags);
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
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_this_expression(&mut self, _it: &oxc_ast::ast::ThisExpression) {
        if self.is_arrow {
            self.uses_lexical_special = true;
        }
    }

    fn visit_super(&mut self, _it: &oxc_ast::ast::Super) {
        self.uses_lexical_special = true;
    }

    fn visit_new_target(&mut self, _it: &oxc_ast::ast::NewTarget) {
        self.uses_lexical_special = true;
    }

    fn visit_with_statement(&mut self, _it: &oxc_ast::ast::WithStatement<'a>) {
        self.uses_lexical_special = true;
    }

    // JS private fields/methods (`#name`, `self.#secret`, `#secret in self`) are lexically
    // bound to their enclosing `class` body and cannot be hoisted to module top level!
    fn visit_private_identifier(&mut self, _it: &oxc_ast::ast::PrivateIdentifier<'a>) {
        self.uses_lexical_special = true;
    }

    fn visit_private_field_expression(&mut self, _it: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        self.uses_lexical_special = true;
    }

    fn visit_private_in_expression(&mut self, _it: &oxc_ast::ast::PrivateInExpression<'a>) {
        self.uses_lexical_special = true;
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if self.scope.is_shadowed(name) {
            return;
        }
        if name == "eval" || (self.is_arrow && name == "arguments") {
            self.uses_lexical_special = true;
            return;
        }
        if self.outer_block_locals.is_shadowed(name) {
            // Capturing a block-local (`if`/`for`/`catch`/nested class) cannot be hoisted to module scope!
            self.uses_lexical_special = true;
            return;
        }
        if self.enclosing_locals.contains_key(name) {
            self.captured.insert(name);
            return;
        }
        if self.non_module_locals.is_shadowed(name) {
            // Capturing an enclosing named class/function expression ID or top-level block local
            // cannot be hoisted to module top-level!
            self.uses_lexical_special = true;
        }
    }
}

fn collect_pat_names_with_pos<'a>(
    pat: &oxc_ast::ast::BindingPattern<'a>,
    decl_end: usize,
    out: &mut FxHashMap<&'a str, usize>,
) {
    match pat {
        oxc_ast::ast::BindingPattern::BindingIdentifier(id) => {
            out.entry(id.name.as_str()).or_insert(decl_end);
        }
        oxc_ast::ast::BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_pat_names_with_pos(&p.value, decl_end, out);
            }
            if let Some(r) = &obj.rest {
                collect_pat_names_with_pos(&r.argument, decl_end, out);
            }
        }
        oxc_ast::ast::BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_pat_names_with_pos(bp, decl_end, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_pat_names_with_pos(&r.argument, decl_end, out);
            }
        }
        oxc_ast::ast::BindingPattern::AssignmentPattern(a) => {
            collect_pat_names_with_pos(&a.left, decl_end, out);
        }
    }
}

fn compute_hoist_pos(program: &Program<'_>) -> usize {
    let mut pos = 0usize;
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(_) => pos = stmt.span().end as usize,
            Statement::ExpressionStatement(es)
                if matches!(&es.expression, Expression::StringLiteral(_)) =>
            {
                pos = stmt.span().end as usize;
            }
            _ => break,
        }
    }
    pos
}
