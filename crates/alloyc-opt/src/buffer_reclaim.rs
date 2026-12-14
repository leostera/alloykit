use alloyc_air::TargetProfile;
use alloyc_mir::{pick_safe_prefix, push_binding_names, unwrap_parens, ScopeStack, TextEdit};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, AssignmentTargetMaybeDefault,
    AssignmentTargetProperty, BinaryOperator, BindingPattern, CallExpression, Declaration,
    Expression, ForStatementInit, ForStatementLeft, Function, FunctionBody, Program,
    SimpleAssignmentTarget, Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct BufferReclaimOutput {
    pub edits: Vec<TextEdit>,
    pub auto_free_sites: usize,
    pub pre_await_drop_sites: usize,
}

/// Framework-agnostic linear `ArrayBuffer`/`TypedArray` reclamation + `pre_await_drop` pass,
/// parameterized by `TargetProfile` (`auto_free_min_bytes` and `pre_await_drop`):
///   1. `auto_free_buffer`: Deterministically reclaims provably non-escaping fresh `ArrayBuffer`
///      and `TypedArray` backing stores (`>= target.auto_free_min_bytes`) via ES2024
///      `ArrayBuffer.prototype.transfer(0)` in a `try { ... } finally { ... }` region right
///      after the buffer's last use. Enforces Audit #8 A8-1 (numeric-only bracket indexing) and
///      A8-2 (syntactically guaranteed numeric allocation size).
///   2. `pre_await_drop`: When `target.pre_await_drop` is true (V8 targets), inserts `x = void 0;`
///      before an `await` for heap locals whose last use precedes the `await`, strictly obeying
///      all 3 `specs/ts_pre_await_drop.spock` invariants (`GUARD_CONST_MUT` / Audit #9 A9-5,
///      `GUARD_CLOSURE`, `GUARD_LIVENESS`).
pub fn run_buffer_reclaim_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> BufferReclaimOutput {
    // Fast-path bailout: neither auto_free_buffer (ArrayBuffer / TypedArray) nor pre_await_drop
    // (async + await) can fire if none of their syntactic triggers appear in source.
    let can_auto_free =
        target.auto_free_min_bytes > 0 && (source.contains("ArrayBuffer") || source.contains("Array"));
    let can_pre_await =
        (target.pre_await_drop || target.pre_await_drop_params) && source.contains("await");
    if !can_auto_free && !can_pre_await {
        return BufferReclaimOutput {
            edits: Vec::new(),
            auto_free_sites: 0,
            pre_await_drop_sites: 0,
        };
    }
    let prefix = pick_safe_prefix(source, "__ak_br");
    let mut visitor = BufferReclaimVisitor {
        source,
        target: *target,
        prefix,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        auto_free_sites: 0,
        pre_await_drop_sites: 0,
        uid: 0,
        in_async_fn: false,
        loop_depth: 0,
        covered_ranges: Vec::new(),
        active_numeric_vars: FxHashSet::default(),
        active_async_params: Vec::new(),
        dropped_async_params: FxHashSet::default(),
        fn_closure_refs: FxHashSet::default(),
        outer_live_refs: FxHashSet::default(),
        processed_blocks: FxHashSet::default(),
    };
    visitor.visit_program(program);
    BufferReclaimOutput {
        edits: visitor.edits,
        auto_free_sites: visitor.auto_free_sites,
        pre_await_drop_sites: visitor.pre_await_drop_sites,
    }
}

fn typed_array_elem_bytes(ctor: &str) -> Option<usize> {
    match ctor {
        "Uint8Array" | "Int8Array" | "Uint8ClampedArray" => Some(1),
        "Uint16Array" | "Int16Array" => Some(2),
        "Uint32Array" | "Int32Array" | "Float32Array" => Some(4),
        "Float64Array" | "BigInt64Array" | "BigUint64Array" => Some(8),
        _ => None,
    }
}

fn is_safe_scalar_prop(prop: &str) -> bool {
    matches!(
        prop,
        "length"
            | "byteLength"
            | "byteOffset"
            | "BYTES_PER_ELEMENT"
            | "detached"
            | "resizable"
            | "maxByteLength"
    )
}

/// TypedArray methods whose return value never aliases `this` or `this.buffer`.
fn is_safe_typed_array_value_method(m: &str) -> bool {
    matches!(
        m,
        "set"
            | "slice"
            | "indexOf"
            | "lastIndexOf"
            | "includes"
            | "at"
            | "join"
            | "toString"
            | "toLocaleString"
            | "toReversed"
            | "toSorted"
            | "with"
    )
}

/// TypedArray methods that return `this` — safe ONLY when their return value is
/// completely discarded (bare `ExpressionStatement`), NEVER when assigned/returned/passed!
fn is_self_returning_typed_array_method(m: &str) -> bool {
    matches!(m, "fill" | "copyWithin" | "reverse" | "sort")
}

fn is_safe_callback_method(m: &str) -> bool {
    matches!(
        m,
        "every" | "some" | "find" | "findIndex" | "findLast" | "findLastIndex" | "forEach"
    )
}

fn is_safe_reduce_method(m: &str) -> bool {
    matches!(m, "reduce" | "reduceRight")
}



#[inline]
fn is_buffer_reclaim_tracked_global(name: &str) -> bool {
    name == "ArrayBuffer" || typed_array_elem_bytes(name).is_some()
}

fn push_tracked_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            scope.push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
        }
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_tracked_binding_names(&p.value, scope);
            }
            if let Some(r) = &obj.rest {
                push_tracked_binding_names(&r.argument, scope);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_tracked_binding_names(bp, scope);
                }
            }
            if let Some(r) = &arr.rest {
                push_tracked_binding_names(&r.argument, scope);
            }
        }
        BindingPattern::AssignmentPattern(a) => push_tracked_binding_names(&a.left, scope),
    }
}

fn push_tracked_stmt_decls<'a>(stmts: &[Statement<'a>], scope: &mut ScopeStack<'a>) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    push_tracked_binding_names(&d.id, scope);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    scope.push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
                }
            }
            Statement::ExportDeclaration(ed) => match &ed.declaration {
                Declaration::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        push_tracked_binding_names(&d.id, scope);
                    }
                }
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        scope.push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        scope.push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
                    }
                }
                _ => {}
            },
            Statement::ExportDefaultDeclaration(ed) => match &ed.declaration {
                oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        scope.push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
                    }
                }
                oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        scope.push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
                    }
                }
                _ => {}
            },
            Statement::ImportDeclaration(imp) => {
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                scope.push_if(
                                    sp.local.name.as_str(),
                                    is_buffer_reclaim_tracked_global,
                                );
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                scope.push_if(
                                    d.local.name.as_str(),
                                    is_buffer_reclaim_tracked_global,
                                );
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(
                                n,
                            ) => {
                                scope.push_if(
                                    n.local.name.as_str(),
                                    is_buffer_reclaim_tracked_global,
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn collect_stmt_decl_names_vec(stmts: &[Statement<'_>], out: &mut Vec<String>) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_binding_names_vec(&d.id, out);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out.push(id.name.as_str().to_string());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    out.push(id.name.as_str().to_string());
                }
            }
            _ => {}
        }
    }
}



fn collect_binding_names_vec(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str().to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_binding_names_vec(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_binding_names_vec(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_binding_names_vec(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_binding_names_vec(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_binding_names_vec(&a.left, out),
    }
}

/// Audit #8 A8-2: Syntactically guaranteed numeric expression (never an ArrayBuffer or object!).
fn is_guaranteed_numeric_expr(expr: &Expression<'_>, numeric_vars: &FxHashSet<String>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_) => true,
        Expression::Identifier(id) => numeric_vars.contains(id.name.as_str()),
        Expression::UnaryExpression(u) => {
            matches!(
                u.operator,
                UnaryOperator::UnaryPlus | UnaryOperator::UnaryNegation | UnaryOperator::BitwiseNot
            ) && !matches!(unwrap_parens(&u.argument), Expression::BigIntLiteral(_))
        }
        Expression::BinaryExpression(b) => match b.operator {
            BinaryOperator::Subtraction
            | BinaryOperator::Multiplication
            | BinaryOperator::Division
            | BinaryOperator::Remainder
            | BinaryOperator::ShiftLeft
            | BinaryOperator::ShiftRight
            | BinaryOperator::ShiftRightZeroFill
            | BinaryOperator::BitwiseOR
            | BinaryOperator::BitwiseAnd
            | BinaryOperator::BitwiseXOR => {
                !matches!(unwrap_parens(&b.left), Expression::BigIntLiteral(_))
                    && !matches!(unwrap_parens(&b.right), Expression::BigIntLiteral(_))
            }
            BinaryOperator::Addition => {
                is_guaranteed_numeric_expr(&b.left, numeric_vars)
                    && is_guaranteed_numeric_expr(&b.right, numeric_vars)
            }
            _ => false,
        },
        _ => false,
    }
}

fn eval_static_uint(expr: &Expression<'_>) -> Option<usize> {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => {
            if n.value.is_finite() && n.value >= 0.0 && n.value.fract() == 0.0 {
                Some(n.value as usize)
            } else {
                None
            }
        }
        Expression::BinaryExpression(b) => {
            let l = eval_static_uint(&b.left)?;
            let r = eval_static_uint(&b.right)?;
            match b.operator {
                BinaryOperator::Multiplication => l.checked_mul(r),
                BinaryOperator::Addition => l.checked_add(r),
                BinaryOperator::ShiftLeft => l.checked_shl(r as u32),
                _ => None,
            }
        }
        _ => None,
    }
}

struct ArgumentsCheck {
    found: bool,
}
impl<'a> Visit<'a> for ArgumentsCheck {
    fn visit_function(&mut self, _f: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {}
    fn visit_with_statement(&mut self, _w: &oxc_ast::ast::WithStatement<'a>) {
        self.found = true;
    }
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        // Audit #17 P0.7 (`br7`): `eval("arguments[2]")` inside a TypedArray callback accesses
        // the TypedArray via `arguments[2]` and escapes it! Reject `eval` alongside `arguments`.
        if matches!(it.name.as_str(), "arguments" | "eval") {
            self.found = true;
        }
    }
}

fn is_safe_callback_arg(expr: &Expression<'_>, max_params: usize) -> bool {
    let mut chk = ArgumentsCheck { found: false };
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(a) => {
            if a.params.rest.is_some() || a.params.items.len() > max_params {
                return false;
            }
            chk.visit_arrow_function_body(&a.body);
            !chk.found
        }
        Expression::FunctionExpression(f) => {
            if f.params.rest.is_some() || f.params.items.len() > max_params {
                return false;
            }
            if let Some(body) = &f.body {
                chk.visit_function_body(body);
            }
            !chk.found
        }
        _ => false,
    }
}

struct BufferCandidate {
    name: String,
    is_array_buffer: bool,
    is_dynamic_size: bool,
}

fn detect_fresh_buffer_decl(
    stmt: &Statement<'_>,
    scope: &ScopeStack<'_>,
    min_bytes: usize,
    numeric_vars: &FxHashSet<String>,
) -> Option<BufferCandidate> {
    let Statement::VariableDeclaration(vd) = stmt else {
        return None;
    };
    if !matches!(
        vd.kind,
        VariableDeclarationKind::Const | VariableDeclarationKind::Let
    ) || vd.declarations.len() != 1
    {
        return None;
    }
    let d = &vd.declarations[0];
    let BindingPattern::BindingIdentifier(id) = &d.id else {
        return None;
    };
    let init = d.init.as_ref()?;
    let Expression::NewExpression(ne) = unwrap_parens(init) else {
        return None;
    };
    if ne.arguments.len() != 1 {
        return None;
    }
    let Expression::Identifier(ctor_id) = unwrap_parens(&ne.callee) else {
        return None;
    };
    let ctor = ctor_id.name.as_str();
    if scope.is_shadowed(ctor) {
        return None;
    }
    let arg = ne.arguments[0].as_expression()?;
    let is_array_buffer = if ctor == "ArrayBuffer" {
        true
    } else {
        typed_array_elem_bytes(ctor)?;
        false
    };

    // Audit #8 A8-2: Either a statically known numeric byte size >= min_bytes, OR a
    // syntactically guaranteed numeric arithmetic expression (never an ArrayBuffer/object/cfg.length!),
    // guarded at runtime by `byteLength >= min_bytes` (Grain dynamic buffer reclamation).
    if let Some(count) = eval_static_uint(arg) {
        let byte_len = if is_array_buffer {
            count
        } else {
            count.checked_mul(typed_array_elem_bytes(ctor)?)?
        };
        if byte_len < min_bytes {
            return None;
        }
        return Some(BufferCandidate {
            name: id.name.as_str().to_string(),
            is_array_buffer,
            is_dynamic_size: false,
        });
    }

    if !is_guaranteed_numeric_expr(arg, numeric_vars) {
        return None;
    }

    Some(BufferCandidate {
        name: id.name.as_str().to_string(),
        is_array_buffer,
        is_dynamic_size: true,
    })
}

/// Inspect all uses of `target_name` inside statements `[start_idx..]` of a block to verify:
///   - ZERO escaping uses (no return, alias, closure capture, `.buffer`, `.subarray`, `u["key"]`)
///   - Exact `last_use_stmt_idx`
struct BufferUseScan<'a> {
    target_name: &'a str,
    is_array_buffer: bool,
    escaped: bool,
    last_use_stmt: Option<usize>,
    cur_stmt: usize,
    in_closure: usize,
    scope: ScopeStack<'a>,
    numeric_vars: FxHashSet<String>,
    stmt_expr_call_span: Option<(u32, u32)>,
}

impl<'a> BufferUseScan<'a> {
    fn mark_use(&mut self) {
        self.last_use_stmt = Some(self.cur_stmt);
    }

    fn is_target(&self, expr: &Expression<'_>) -> bool {
        if let Expression::Identifier(id) = unwrap_parens(expr) {
            return id.name.as_str() == self.target_name && !self.scope.is_shadowed(self.target_name);
        }
        false
    }

    /// Temporarily remove any `numeric_vars` shadowed by inner-scope declarations, returning
    /// the removed names so they can be restored on scope exit.
    fn shadow_numeric_vars(&mut self, names: &[String]) -> Vec<String> {
        let mut removed = Vec::new();
        for n in names {
            if self.numeric_vars.remove(n) {
                removed.push(n.clone());
            }
        }
        removed
    }

    fn restore_numeric_vars(&mut self, removed: Vec<String>) {
        for n in removed {
            self.numeric_vars.insert(n);
        }
    }
}

impl<'a> Visit<'a> for BufferUseScan<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.in_closure += 1;
        let mark = self.scope.mark();
        let mut names = Vec::new();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
            names.push(id.name.as_str().to_string());
        }
        for p in &func.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
            collect_binding_names_vec(&p.pattern, &mut names);
        }
        if let Some(r) = &func.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
            collect_binding_names_vec(&r.rest.argument, &mut names);
        }
        let saved_num = self.shadow_numeric_vars(&names);
        walk::walk_function(self, func, flags);
        self.restore_numeric_vars(saved_num);
        self.scope.pop_to(mark);
        self.in_closure -= 1;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.in_closure += 1;
        let mark = self.scope.mark();
        let mut names = Vec::new();
        for p in &arrow.params.items {
            push_binding_names(&p.pattern, &mut self.scope);
            collect_binding_names_vec(&p.pattern, &mut names);
        }
        if let Some(r) = &arrow.params.rest {
            push_binding_names(&r.rest.argument, &mut self.scope);
            collect_binding_names_vec(&r.rest.argument, &mut names);
        }
        let saved_num = self.shadow_numeric_vars(&names);
        walk::walk_arrow_function_expression(self, arrow);
        self.restore_numeric_vars(saved_num);
        self.scope.pop_to(mark);
        self.in_closure -= 1;
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        let mut names = Vec::new();
        collect_stmt_decl_names_vec(&block.body, &mut names);
        for s in &block.body {
            match s {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        push_binding_names(&d.id, &mut self.scope);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.scope.push(id.name.as_str());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.scope.push(id.name.as_str());
                    }
                }
                _ => {}
            }
        }
        let saved_num = self.shadow_numeric_vars(&names);
        walk::walk_block_statement(self, block);
        self.restore_numeric_vars(saved_num);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        let mut names = Vec::new();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
            collect_binding_names_vec(&param.pattern, &mut names);
        }
        let saved_num = self.shadow_numeric_vars(&names);
        walk::walk_catch_clause(self, clause);
        self.restore_numeric_vars(saved_num);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        let mut names = Vec::new();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
                collect_binding_names_vec(&d.id, &mut names);
            }
        }
        let saved_num = self.shadow_numeric_vars(&names);
        walk::walk_for_in_statement(self, stmt);
        self.restore_numeric_vars(saved_num);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        let mut names = Vec::new();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
                collect_binding_names_vec(&d.id, &mut names);
            }
        }
        let saved_num = self.shadow_numeric_vars(&names);
        walk::walk_for_of_statement(self, stmt);
        self.restore_numeric_vars(saved_num);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        let mut init_names = Vec::new();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_binding_names(&d.id, &mut self.scope);
                collect_binding_names_vec(&d.id, &mut init_names);
            }
        }
        let saved_num = self.shadow_numeric_vars(&init_names);
        let mut added_num_var: Option<String> = None;
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init
            && vd.declarations.len() == 1 {
                let d = &vd.declarations[0];
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                    && is_guaranteed_numeric_expr(init, &self.numeric_vars)
                        && !is_non_numeric_assigned(stmt, id.name.as_str(), &self.numeric_vars)
                    {
                        let n = id.name.as_str().to_string();
                        if self.numeric_vars.insert(n.clone()) {
                            added_num_var = Some(n);
                        }
                    }
            }
        walk::walk_for_statement(self, stmt);
        if let Some(n) = added_num_var {
            self.numeric_vars.remove(&n);
        }
        self.restore_numeric_vars(saved_num);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        // Safe element write `u[numIdx] = expr`
        if !self.is_array_buffer && self.in_closure == 0
            && let AssignmentTarget::ComputedMemberExpression(me) = &it.left
                && self.is_target(&me.object)
                    && is_guaranteed_numeric_expr(&me.expression, &self.numeric_vars)
                {
                    self.mark_use();
                    self.visit_expression(&me.expression);
                    self.visit_expression(&it.right);
                    return;
                }
        // Any write to `u.prop = ...` or `u = ...` escapes!
        if let AssignmentTarget::StaticMemberExpression(me) = &it.left
            && self.is_target(&me.object) {
                self.escaped = true;
                return;
            }
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left
            && id.name.as_str() == self.target_name && !self.scope.is_shadowed(self.target_name) {
                self.escaped = true;
                return;
            }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_computed_member_expression(
        &mut self,
        me: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if self.is_target(&me.object) {
            // Audit #8 A8-1: ONLY provably numeric index on TypedArray! Reject u["buffer"], u[k]!
            if self.in_closure == 0
                && !self.is_array_buffer
                && is_guaranteed_numeric_expr(&me.expression, &self.numeric_vars)
            {
                self.mark_use();
                self.visit_expression(&me.expression);
                return;
            }
            self.escaped = true;
            return;
        }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if self.is_target(&me.object) {
            if self.in_closure == 0 && is_safe_scalar_prop(me.property.name.as_str()) {
                self.mark_use();
                return;
            }
            self.escaped = true;
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_expression_statement(&mut self, es: &oxc_ast::ast::ExpressionStatement<'a>) {
        let prev = self.stmt_expr_call_span;
        self.stmt_expr_call_span = match unwrap_parens(&es.expression) {
            Expression::CallExpression(c) => Some((c.span.start, c.span.end)),
            _ => None,
        };
        walk::walk_expression_statement(self, es);
        self.stmt_expr_call_span = prev;
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.in_closure == 0
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                && self.is_target(&me.object) {
                    let method = me.property.name.as_str();
                    let return_discarded =
                        self.stmt_expr_call_span == Some((call.span.start, call.span.end));
                    let safe = if self.is_array_buffer {
                        method == "slice"
                    } else if is_safe_typed_array_value_method(method) {
                        true
                    } else if is_self_returning_typed_array_method(method) {
                        return_discarded
                    } else if is_safe_callback_method(method) {
                        call.arguments.len() == 1
                            && call.arguments[0]
                                .as_expression()
                                .is_some_and(|e| is_safe_callback_arg(e, 2))
                    } else if is_safe_reduce_method(method) {
                        !call.arguments.is_empty()
                            && call.arguments[0]
                                .as_expression()
                                .is_some_and(|e| is_safe_callback_arg(e, 3))
                    } else {
                        false
                    };
                    if safe {
                        self.mark_use();
                        for arg in &call.arguments {
                            self.visit_argument(arg);
                        }
                        return;
                    }
                    self.escaped = true;
                    return;
                }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if it.name.as_str() == self.target_name && !self.scope.is_shadowed(self.target_name) {
            // Any bare reference (return u, foo(u), closure capture, etc.) escapes!
            self.escaped = true;
        }
    }
}

struct NumVarAssignCheck<'a> {
    var_name: &'a str,
    numeric_vars: &'a FxHashSet<String>,
    unsafe_assign: bool,
}

impl<'a> Visit<'a> for NumVarAssignCheck<'a> {
    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &it.left {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                if id.name.as_str() == self.var_name {
                    use oxc_ast::ast::AssignmentOperator;
                    match it.operator {
                        AssignmentOperator::Assign | AssignmentOperator::Addition => {
                            if !is_guaranteed_numeric_expr(&it.right, self.numeric_vars) {
                                self.unsafe_assign = true;
                            }
                        }
                        AssignmentOperator::LogicalAnd
                        | AssignmentOperator::LogicalOr
                        | AssignmentOperator::LogicalNullish => {
                            self.unsafe_assign = true;
                        }
                        _ => {}
                    }
                }
            }
            // R12-16: Destructuring assignment (`[i] = ["buffer"]`, `({ i } = ...)` etc.) can
            // assign any non-numeric value (like `"buffer"`) to the loop variable!
            _ => {
                let mut lhs = FxHashSet::default();
                collect_lhs_idents(&it.left, &mut lhs);
                if lhs.contains(self.var_name) {
                    self.unsafe_assign = true;
                }
            }
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        // R12-16: `for (i in obj)` / `for ([i] in obj)` assigns string property keys to `i`!
        if let Some(at) = it.left.as_assignment_target() {
            let mut lhs = FxHashSet::default();
            collect_lhs_idents(at, &mut lhs);
            if lhs.contains(self.var_name) {
                self.unsafe_assign = true;
            }
        }
        walk::walk_for_in_statement(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        // R12-16: `for (i of xs)` / `for ([i] of xs)` can assign strings/objects to `i`!
        if let Some(at) = it.left.as_assignment_target() {
            let mut lhs = FxHashSet::default();
            collect_lhs_idents(at, &mut lhs);
            if lhs.contains(self.var_name) {
                self.unsafe_assign = true;
            }
        }
        walk::walk_for_of_statement(self, it);
    }
}

fn is_non_numeric_assigned(
    stmt: &oxc_ast::ast::ForStatement<'_>,
    name: &str,
    numeric_vars: &FxHashSet<String>,
) -> bool {
    let mut chk = NumVarAssignCheck {
        var_name: name,
        numeric_vars,
        unsafe_assign: false,
    };
    if let Some(t) = &stmt.test {
        chk.visit_expression(t);
    }
    if let Some(u) = &stmt.update {
        chk.visit_expression(u);
    }
    chk.visit_statement(&stmt.body);
    chk.unsafe_assign
}

// --- Pre-await NLL drop analysis (`specs/ts_pre_await_drop.spock`) ---

struct IdentScan<'a> {
    refs: FxHashSet<&'a str>,
    mutated: FxHashSet<&'a str>,
    in_closure_refs: FxHashSet<&'a str>,
    closure_depth: usize,
    has_await: bool,
}

impl<'a> Visit<'a> for IdentScan<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.closure_depth += 1;
        walk::walk_function(self, func, flags);
        self.closure_depth -= 1;
    }
    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.closure_depth += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.closure_depth -= 1;
    }
    fn visit_await_expression(&mut self, it: &oxc_ast::ast::AwaitExpression<'a>) {
        if self.closure_depth == 0 {
            self.has_await = true;
        }
        walk::walk_await_expression(self, it);
    }
    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        collect_lhs_idents(&it.left, &mut self.mutated);
        walk::walk_assignment_expression(self, it);
    }
    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &it.argument {
            self.mutated.insert(id.name.as_str());
        }
        walk::walk_update_expression(self, it);
    }
    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        if let Some(t) = it.left.as_assignment_target() {
            collect_lhs_idents(t, &mut self.mutated);
        }
        walk::walk_for_in_statement(self, it);
    }
    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        if let Some(t) = it.left.as_assignment_target() {
            collect_lhs_idents(t, &mut self.mutated);
        }
        walk::walk_for_of_statement(self, it);
    }
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        self.refs.insert(name);
        if self.closure_depth > 0 {
            self.in_closure_refs.insert(name);
        }
    }
}

fn collect_lhs_maybe_default_idents<'a>(
    target: &AssignmentTargetMaybeDefault<'a>,
    out: &mut FxHashSet<&'a str>,
) {
    match target {
        AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(def) => {
            collect_lhs_idents(&def.binding, out);
        }
        _ => {
            if let Some(at) = target.as_assignment_target() {
                collect_lhs_idents(at, out);
            }
        }
    }
}

fn collect_lhs_idents<'a>(target: &AssignmentTarget<'a>, out: &mut FxHashSet<&'a str>) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => {
            out.insert(id.name.as_str());
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for el in &arr.elements {
                if let Some(t) = el.as_assignment_target_maybe_default() {
                    collect_lhs_maybe_default_idents(t, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_lhs_idents(&r.target, out);
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id) => {
                        out.insert(id.binding.name.as_str());
                    }
                    AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        collect_lhs_maybe_default_idents(&p.binding, out);
                    }
                }
            }
            if let Some(r) = &obj.rest {
                collect_lhs_idents(&r.target, out);
            }
        }
        _ => {}
    }
}

fn is_heap_like_init(expr: &Expression<'_>) -> bool {
    !matches!(
        unwrap_parens(expr),
        Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::StringLiteral(_)
    )
}

fn collect_refs_in_stmts<'a>(stmts: &[Statement<'a>]) -> FxHashSet<&'a str> {
    let mut scan = IdentScan {
        refs: FxHashSet::default(),
        mutated: FxHashSet::default(),
        in_closure_refs: FxHashSet::default(),
        closure_depth: 0,
        has_await: false,
    };
    for s in stmts {
        scan.visit_statement(s);
    }
    scan.refs
}

struct BufferReclaimVisitor<'a> {
    source: &'a str,
    target: TargetProfile,
    prefix: String,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    auto_free_sites: usize,
    pre_await_drop_sites: usize,
    uid: usize,
    in_async_fn: bool,
    loop_depth: usize,
    covered_ranges: Vec<(usize, usize)>,
    active_numeric_vars: FxHashSet<String>,
    active_async_params: Vec<&'a str>,
    dropped_async_params: FxHashSet<&'a str>,
    fn_closure_refs: FxHashSet<&'a str>,
    outer_live_refs: FxHashSet<&'a str>,
    processed_blocks: FxHashSet<(usize, usize)>,
}

impl<'a> BufferReclaimVisitor<'a> {
    fn overlaps_covered(&self, start: usize, end: usize) -> bool {
        self.covered_ranges
            .iter()
            .any(|&(cs, ce)| start < ce && cs < end)
    }

    fn process_stmt_slice(&mut self, stmts: &[Statement<'a>], is_async: bool) -> FxHashSet<String> {
        let mut block_numeric_vars: FxHashSet<String> = self.active_numeric_vars.clone();
        for s in stmts {
            if let Statement::VariableDeclaration(vd) = s {
                for d in &vd.declarations {
                    let mut names = Vec::new();
                    collect_binding_names_vec(&d.id, &mut names);
                    for n in names {
                        block_numeric_vars.remove(&n);
                    }
                }
            }
        }
        if stmts.len() < 2 {
            for s in stmts {
                if let Statement::VariableDeclaration(vd) = s
                    && vd.kind == VariableDeclarationKind::Const
                {
                    for d in &vd.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &d.id
                            && let Some(init) = &d.init
                            && is_guaranteed_numeric_expr(init, &block_numeric_vars)
                        {
                            block_numeric_vars.insert(id.name.as_str().to_string());
                        }
                    }
                }
            }
            return block_numeric_vars;
        }
        let slice_start = stmts.first().map_or(0, |s| s.span().start as usize);
        let slice_end = stmts.last().map_or(0, |s| s.span().end as usize);
        if self.overlaps_covered(slice_start, slice_end) {
            return block_numeric_vars;
        }
        // Audit #17 P0.7 (`br2`, `br7`): bail out of BOTH `auto_free_buffer` AND `pre_await_drop`
        // if direct `eval(...)` (including `(eval)(...)`) or `with (...)` appears anywhere in the block!
        if alloyc_mir::analyze_higher_order_vars(stmts).has_dynamic_scope {
            return block_numeric_vars;
        }

        let mut covered_stmts: FxHashSet<usize> = FxHashSet::default();

        // 1. Deterministic `auto_free_buffer` for fresh non-escaping `ArrayBuffer`/`TypedArray`
        let mut all_body_mutated: FxHashSet<&'a str> = FxHashSet::default();
        for s in stmts {
            let mut sc = IdentScan {
                refs: FxHashSet::default(),
                mutated: FxHashSet::default(),
                in_closure_refs: FxHashSet::default(),
                closure_depth: 0,
                has_await: false,
            };
            sc.visit_statement(s);
            all_body_mutated.extend(sc.mutated.iter().copied());
        }



        for (idx, stmt) in stmts.iter().enumerate() {
            // Track proven-numeric local `const` bindings (e.g. `const n = rows * cols;`) so
            // dynamic-size `new Uint8Array(n)` can be reclaimed with a runtime byteLength check
            // while remaining strictly Audit #8 A8-2 sound (never accepting arbitrary objects!).
            if let Statement::VariableDeclaration(vd) = stmt
                && vd.kind == VariableDeclarationKind::Const
            {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && let Some(init) = &d.init
                        && is_guaranteed_numeric_expr(init, &block_numeric_vars)
                    {
                        block_numeric_vars.insert(id.name.as_str().to_string());
                    }
                }
            }
            if covered_stmts.contains(&idx) {
                continue;
            }
            let Some(cand) = detect_fresh_buffer_decl(
                stmt,
                &self.scope,
                self.target.auto_free_min_bytes,
                &block_numeric_vars,
            ) else {
                continue;
            };
            let mut use_scan = BufferUseScan {
                target_name: &cand.name,
                is_array_buffer: cand.is_array_buffer,
                escaped: false,
                last_use_stmt: None,
                cur_stmt: idx,
                in_closure: 0,
                scope: ScopeStack::new(),
                numeric_vars: FxHashSet::default(),
                stmt_expr_call_span: None,
            };
            for (j, s) in stmts.iter().enumerate().skip(idx + 1) {
                use_scan.cur_stmt = j;
                use_scan.visit_statement(s);
                if use_scan.escaped {
                    break;
                }
            }
            if use_scan.escaped {
                continue;
            }
            let Some(last_idx) = use_scan.last_use_stmt else {
                continue;
            };
            // Hoist simple single-binding `let`/`const` declarations inside [idx+1..=last_idx]
            // that are referenced after `last_idx` (preserving `const` reassignment TypeError!).
            let after_refs = collect_refs_in_stmts(&stmts[last_idx + 1..]);
            let mut hoist_names: Vec<String> = Vec::new();
            let mut strip_kw_edits: Vec<TextEdit> = Vec::new();
            let mut leaks_unhoistable = false;
            for (rel_i, s) in stmts[idx + 1..=last_idx].iter().enumerate() {
                if let Statement::VariableDeclaration(vd) = s {
                    let mut all_names = Vec::new();
                    for d in &vd.declarations {
                        collect_binding_names_vec(&d.id, &mut all_names);
                    }
                    let needed_after = all_names.iter().any(|n| after_refs.contains(n.as_str()));
                    if !needed_after {
                        continue;
                    }
                    if vd.declarations.len() != 1 {
                        leaks_unhoistable = true;
                        break;
                    }
                    let d = &vd.declarations[0];
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        leaks_unhoistable = true;
                        break;
                    };
                    // Audit #8 A8-3: NEVER hoist a lexical declaration whose name is referenced
                    // BEFORE its declaration in this block (would erase TDZ ReferenceError)!
                    let prior_refs = collect_refs_in_stmts(&stmts[..=idx + 1 + rel_i]);
                    if prior_refs.contains(id.name.as_str()) {
                        leaks_unhoistable = true;
                        break;
                    }
                    if vd.kind == VariableDeclarationKind::Const
                        && all_body_mutated.contains(id.name.as_str())
                    {
                        leaks_unhoistable = true;
                        break;
                    }
                    if d.init.is_none() {
                        leaks_unhoistable = true;
                        break;
                    }
                    let kw_len = match vd.kind {
                        VariableDeclarationKind::Const => 5,
                        VariableDeclarationKind::Let | VariableDeclarationKind::Var => 3,
                        _ => {
                            leaks_unhoistable = true;
                            break;
                        }
                    };
                    let kw_start = vd.span.start as usize;
                    let decl_start = d.span.start as usize;
                    if decl_start <= kw_start + kw_len {
                        leaks_unhoistable = true;
                        break;
                    }
                    hoist_names.push(id.name.as_str().to_string());
                    strip_kw_edits.push(TextEdit::delete(kw_start, decl_start));
                } else if matches!(
                    s,
                    Statement::FunctionDeclaration(_) | Statement::ClassDeclaration(_)
                ) {
                    leaks_unhoistable = true;
                    break;
                }
            }
            if leaks_unhoistable {
                continue;
            }
            // Don't overlap regions in the same block
            if (idx..=last_idx).any(|k| covered_stmts.contains(&k)) {
                continue;
            }
            for k in idx..=last_idx {
                covered_stmts.insert(k);
            }

            let region_start = stmts[idx + 1].span().start as usize;
            let region_end = stmts[last_idx].span().end as usize;
            let id = self.uid;
            self.uid += 1;
            let ab_var = format!("{}ab{id}", self.prefix);
            let min_b = self.target.auto_free_min_bytes;
            let cleanup = if cand.is_array_buffer {
                if cand.is_dynamic_size {
                    format!(
                        "if({n}.byteLength>={min_b}&&!{n}.detached&&typeof {n}.transfer===\"function\"){n}.transfer(0);",
                        n = cand.name
                    )
                } else {
                    format!(
                        "if(!{n}.detached&&typeof {n}.transfer===\"function\"){n}.transfer(0);",
                        n = cand.name
                    )
                }
            } else if cand.is_dynamic_size {
                format!(
                    "const {ab_var}={n}.buffer;if({ab_var}.byteLength>={min_b}&&!{ab_var}.detached&&typeof {ab_var}.transfer===\"function\"){ab_var}.transfer(0);",
                    n = cand.name
                )
            } else {
                format!(
                    "const {ab_var}={n}.buffer;if(!{ab_var}.detached&&typeof {ab_var}.transfer===\"function\"){ab_var}.transfer(0);",
                    n = cand.name
                )
            };

            let hoist_prefix = if hoist_names.is_empty() {
                "try{".to_string()
            } else {
                format!("let {};try{{", hoist_names.join(","))
            };
            self.edits.push(TextEdit::insert(region_start, hoist_prefix));
            self.edits.extend(strip_kw_edits);
            self.edits
                .push(TextEdit::insert(region_end, format!("}}finally{{{cleanup}}}")));
            self.covered_ranges.push((region_start, region_end));
            self.auto_free_sites += 1;
        }

        // 2. Pre-await NLL local + parameter drop (Spock invariants + Track 1 & 4 P0s!)
        let want_locals = is_async && self.target.pre_await_drop;
        let want_params =
            is_async && self.target.pre_await_drop_params && self.loop_depth == 0 && !self.active_async_params.is_empty();
        if want_locals || want_params {
            let mut stmt_scans: Vec<IdentScan<'a>> = Vec::with_capacity(stmts.len());
            let mut all_mutated: FxHashSet<&'a str> = FxHashSet::default();
            let mut all_closure_refs: FxHashSet<&'a str> = FxHashSet::default();
            let mut block_decls: FxHashSet<String> = FxHashSet::default();
            for s in stmts {
                let mut sc = IdentScan {
                    refs: FxHashSet::default(),
                    mutated: FxHashSet::default(),
                    in_closure_refs: FxHashSet::default(),
                    closure_depth: 0,
                    has_await: false,
                };
                sc.visit_statement(s);
                all_mutated.extend(sc.mutated.iter().copied());
                all_closure_refs.extend(sc.in_closure_refs.iter().copied());
                stmt_scans.push(sc);
                if let Statement::VariableDeclaration(vd) = s {
                    for d in &vd.declarations {
                        let mut ns = Vec::new();
                        collect_binding_names_vec(&d.id, &mut ns);
                        for n in ns {
                            block_decls.insert(n);
                        }
                    }
                }
            }

            let mut drops_before: FxHashMap<usize, Vec<String>> = FxHashMap::default();

            // 2a. Universal dead async parameter trimming (both V8 & JSC leak params across await!)
            if want_params {
                let params_snapshot: Vec<&'a str> = self.active_async_params.clone();
                for pname in params_snapshot {
                    if self.dropped_async_params.contains(pname)
                        || self.outer_live_refs.contains(pname)
                        || self.fn_closure_refs.contains(pname)
                        || all_closure_refs.contains(pname)
                        || block_decls.contains(pname)
                    {
                        continue;
                    }
                    let last_ref_idx = stmt_scans
                        .iter()
                        .enumerate()
                        .filter(|(_, sc)| sc.refs.contains(pname))
                        .map(|(j, _)| j)
                        .next_back();
                    let search_start = match last_ref_idx {
                        Some(last) => last + 1,
                        None => 0,
                    };
                    let next_await_idx = stmt_scans
                        .iter()
                        .enumerate()
                        .skip(search_start)
                        .find(|(_, sc)| sc.has_await)
                        .map(|(j, _)| j);
                    let Some(await_idx) = next_await_idx else {
                        continue;
                    };
                    if covered_stmts.contains(&await_idx) {
                        continue;
                    }
                    self.dropped_async_params.insert(pname);
                    drops_before
                        .entry(await_idx)
                        .or_default()
                        .push(pname.to_string());
                    self.pre_await_drop_sites += 1;
                }
            }

            // 2b. V8 local NLL trimming (supports both single- and multi-declarator `const`/`let`!)
            if want_locals {
                for (idx, stmt) in stmts.iter().enumerate() {
                    if covered_stmts.contains(&idx) {
                        continue;
                    }
                    let Statement::VariableDeclaration(vd) = stmt else {
                        continue;
                    };
                    if !matches!(
                        vd.kind,
                        VariableDeclarationKind::Const | VariableDeclarationKind::Let
                    ) || vd.declarations.is_empty()
                    {
                        continue;
                    }
                    // GUARD_MULTI_DECL_CONST_SPLIT / Audit #9 A9-5: NEVER rewrite `const` -> `let`
                    // if ANY declarator in this VariableDeclaration is mutated anywhere in the block!
                    if vd.kind == VariableDeclarationKind::Const {
                        let mut any_decl_mutated = false;
                        for d in &vd.declarations {
                            let mut ns = Vec::new();
                            collect_binding_names_vec(&d.id, &mut ns);
                            if ns.iter().any(|n| all_mutated.contains(n.as_str())) {
                                any_decl_mutated = true;
                                break;
                            }
                        }
                        if any_decl_mutated {
                            continue;
                        }
                    }

                    let mut eligible_for_vd: Vec<(usize, &'a str)> = Vec::new();
                    for d in &vd.declarations {
                        let BindingPattern::BindingIdentifier(id) = &d.id else {
                            continue;
                        };
                        let Some(init) = &d.init else { continue };
                        if !is_heap_like_init(init) {
                            continue;
                        }
                        let name = id.name.as_str();
                        // GUARD_CLOSURE: never drop if captured by any nested closure!
                        if all_closure_refs.contains(name) {
                            continue;
                        }
                        // GUARD_LIVENESS: find last statement referencing `name`, and first `await` strictly after it!
                        let last_ref_idx = stmt_scans
                            .iter()
                            .enumerate()
                            .skip(idx + 1)
                            .filter(|(_, sc)| sc.refs.contains(name))
                            .map(|(j, _)| j)
                            .next_back();
                        let last_live = last_ref_idx.unwrap_or(idx);
                        let next_await_idx = stmt_scans
                            .iter()
                            .enumerate()
                            .skip(last_live + 1)
                            .find(|(_, sc)| sc.has_await)
                            .map(|(j, _)| j);
                        let Some(await_idx) = next_await_idx else {
                            continue;
                        };
                        if covered_stmts.contains(&await_idx) {
                            continue;
                        }
                        eligible_for_vd.push((await_idx, name));
                    }

                    if eligible_for_vd.is_empty() {
                        continue;
                    }
                    // Rewrite `const` keyword -> `let` ONCE per VariableDeclaration!
                    if vd.kind == VariableDeclarationKind::Const {
                        let s = vd.span.start as usize;
                        if self.source.get(s..s + 5) == Some("const") {
                            self.edits.push(TextEdit::new(s, s + 5, "let"));
                        } else {
                            continue;
                        }
                    }
                    for (await_idx, name) in eligible_for_vd {
                        drops_before
                            .entry(await_idx)
                            .or_default()
                            .push(name.to_string());
                        self.pre_await_drop_sites += 1;
                    }
                }
            }

            for (await_idx, names) in drops_before {
                let pos = stmts[await_idx].span().start as usize;
                let mut drop_code = String::new();
                for n in names {
                    drop_code.push_str(&format!("{n}=void 0;"));
                }
                self.edits.push(TextEdit::insert(pos, drop_code));
            }
        }
        block_numeric_vars
    }

    /// Collect simple, un-defaulted async parameter names when `arguments`/`eval`/`with` are absent.
    fn collect_safe_async_params(
        params: &oxc_ast::ast::FormalParameters<'a>,
        stmts: &[Statement<'a>],
    ) -> (Vec<&'a str>, FxHashSet<&'a str>) {
        let mut sc = IdentScan {
            refs: FxHashSet::default(),
            mutated: FxHashSet::default(),
            in_closure_refs: FxHashSet::default(),
            closure_depth: 0,
            has_await: false,
        };
        for s in stmts {
            sc.visit_statement(s);
        }
        if sc.refs.contains("arguments") || sc.refs.contains("eval") {
            return (Vec::new(), sc.in_closure_refs);
        }
        if params.items.iter().any(|p| p.initializer.is_some()) {
            return (Vec::new(), sc.in_closure_refs);
        }
        let mut out = Vec::new();
        for p in &params.items {
            if let BindingPattern::BindingIdentifier(id) = &p.pattern {
                let name = id.name.as_str();
                if !sc.in_closure_refs.contains(name) {
                    out.push(name);
                }
            }
        }
        (out, sc.in_closure_refs)
    }

    fn process_top_level_try_blocks(&mut self, stmts: &[Statement<'a>]) {
        for (i, st) in stmts.iter().enumerate() {
            if let Statement::TryStatement(ts) = st {
                let mut live = collect_refs_in_stmts(&stmts[i + 1..]);
                if let Some(h) = &ts.handler {
                    live.extend(collect_refs_in_stmts(&h.body.body));
                }
                if let Some(f) = &ts.finalizer {
                    live.extend(collect_refs_in_stmts(&f.body));
                }
                let saved_live = std::mem::replace(&mut self.outer_live_refs, live);
                let tmark = self.scope.mark();
                push_tracked_stmt_decls(&ts.block.body, &mut self.scope);
                if self
                    .processed_blocks
                    .insert((ts.block.span.start as usize, ts.block.span.end as usize))
                {
                    let _ = self.process_stmt_slice(&ts.block.body, true);
                }
                self.scope.pop_to(tmark);
                self.outer_live_refs = saved_live;
            }
        }
    }
}

impl<'a> Visit<'a> for BufferReclaimVisitor<'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        // R12-15: Track top-level declarations shadowing `ArrayBuffer` / TypedArrays!
        let mark = self.scope.mark();
        push_tracked_stmt_decls(&program.body, &mut self.scope);
        walk::walk_program(self, program);
        self.scope.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope
                .push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
        }
        for p in &func.params.items {
            push_tracked_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &func.params.rest {
            push_tracked_binding_names(&r.rest.argument, &mut self.scope);
        }
        let prev_async = self.in_async_fn;
        let prev_loop = self.loop_depth;
        let prev_numeric = std::mem::take(&mut self.active_numeric_vars);
        let prev_params = std::mem::take(&mut self.active_async_params);
        let prev_dropped = std::mem::take(&mut self.dropped_async_params);
        let prev_closure_refs = std::mem::take(&mut self.fn_closure_refs);
        let prev_outer_live = std::mem::take(&mut self.outer_live_refs);
        self.in_async_fn = func.r#async;
        self.loop_depth = 0;
        if let Some(body) = &func.body {
            if func.r#async && self.target.pre_await_drop_params {
                let (params, crefs) = Self::collect_safe_async_params(&func.params, &body.statements);
                self.active_async_params = params;
                self.fn_closure_refs = crefs;
            }
            // R12-15: Push function-body decls BEFORE running `process_stmt_slice` so a
            // body-local `class Uint8Array` / `const ArrayBuffer` immediately shadows!
            let body_mark = self.scope.mark();
            push_tracked_stmt_decls(&body.statements, &mut self.scope);
            self.active_numeric_vars = self.process_stmt_slice(&body.statements, func.r#async);
            // Unlock `try { ... await ... } catch/finally` top-level async bodies (48% of real bundles!)
            // with strict GUARD_TRY_CATCH_LIVENESS (refs in handler/finalizer/subsequent stmts stay live!).
            if func.r#async && !self.active_async_params.is_empty() {
                self.process_top_level_try_blocks(&body.statements);
            }
            self.scope.pop_to(body_mark);
        }
        // Clear active_async_params before walking arbitrary nested blocks so `if`/loop blocks
        // cannot drop a param that is still read after the block.
        self.active_async_params.clear();
        walk::walk_function(self, func, flags);
        self.in_async_fn = prev_async;
        self.loop_depth = prev_loop;
        self.active_numeric_vars = prev_numeric;
        self.active_async_params = prev_params;
        self.dropped_async_params = prev_dropped;
        self.fn_closure_refs = prev_closure_refs;
        self.outer_live_refs = prev_outer_live;
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            push_tracked_binding_names(&p.pattern, &mut self.scope);
        }
        if let Some(r) = &arrow.params.rest {
            push_tracked_binding_names(&r.rest.argument, &mut self.scope);
        }
        let prev_async = self.in_async_fn;
        let prev_loop = self.loop_depth;
        let prev_numeric = std::mem::take(&mut self.active_numeric_vars);
        let prev_params = std::mem::take(&mut self.active_async_params);
        let prev_dropped = std::mem::take(&mut self.dropped_async_params);
        let prev_closure_refs = std::mem::take(&mut self.fn_closure_refs);
        let prev_outer_live = std::mem::take(&mut self.outer_live_refs);
        self.in_async_fn = arrow.r#async;
        self.loop_depth = 0;
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &arrow.body {
            if arrow.r#async && self.target.pre_await_drop_params {
                let (params, crefs) =
                    Self::collect_safe_async_params(&arrow.params, &body.statements);
                self.active_async_params = params;
                self.fn_closure_refs = crefs;
            }
            let body_mark = self.scope.mark();
            push_tracked_stmt_decls(&body.statements, &mut self.scope);
            self.active_numeric_vars = self.process_stmt_slice(&body.statements, arrow.r#async);
            if arrow.r#async && !self.active_async_params.is_empty() {
                self.process_top_level_try_blocks(&body.statements);
            }
            self.scope.pop_to(body_mark);
        }
        self.active_async_params.clear();
        walk::walk_arrow_function_expression(self, arrow);
        self.in_async_fn = prev_async;
        self.loop_depth = prev_loop;
        self.active_numeric_vars = prev_numeric;
        self.active_async_params = prev_params;
        self.dropped_async_params = prev_dropped;
        self.fn_closure_refs = prev_closure_refs;
        self.outer_live_refs = prev_outer_live;
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        let mark = self.scope.mark();
        push_tracked_stmt_decls(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_tracked_stmt_decls(&block.body, &mut self.scope);
        // Grain branch-sensitive buffer reclamation & pre-await drop inside nested blocks
        // (`if (...) { const buf = new Uint8Array(n); ... }` and branch-local `await`).
        let prev_numeric = self.active_numeric_vars.clone();
        if self
            .processed_blocks
            .insert((block.span.start as usize, block.span.end as usize))
        {
            self.active_numeric_vars = self.process_stmt_slice(&block.body, self.in_async_fn);
        }
        walk::walk_block_statement(self, block);
        self.active_numeric_vars = prev_numeric;
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_tracked_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_for_statement(&mut self, stmt: &oxc_ast::ast::ForStatement<'a>) {
        let mark = self.scope.mark();
        if let Some(ForStatementInit::VariableDeclaration(vd)) = &stmt.init {
            for d in &vd.declarations {
                push_tracked_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_in_statement(&mut self, stmt: &oxc_ast::ast::ForInStatement<'a>) {
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_tracked_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_in_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_for_of_statement(&mut self, stmt: &oxc_ast::ast::ForOfStatement<'a>) {
        let mark = self.scope.mark();
        if let ForStatementLeft::VariableDeclaration(vd) = &stmt.left {
            for d in &vd.declarations {
                push_tracked_binding_names(&d.id, &mut self.scope);
            }
        }
        walk::walk_for_of_statement(self, stmt);
        self.scope.pop_to(mark);
    }

    fn visit_class(&mut self, cls: &oxc_ast::ast::Class<'a>) {
        let mark = self.scope.mark();
        if let Some(id) = &cls.id {
            self.scope
                .push_if(id.name.as_str(), is_buffer_reclaim_tracked_global);
        }
        walk::walk_class(self, cls);
        self.scope.pop_to(mark);
    }

    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        let mark = self.scope.mark();
        for case in &stmt.cases {
            push_tracked_stmt_decls(&case.consequent, &mut self.scope);
        }
        walk::walk_switch_statement(self, stmt);
        self.scope.pop_to(mark);
    }
}
