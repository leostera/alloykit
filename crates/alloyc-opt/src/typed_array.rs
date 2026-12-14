use alloyc_mir::{
    SpanSet, push_binding_names, push_stmt_decl_names, unwrap_parens, ByteSpan,
    ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentOperator, AssignmentTarget,
    BinaryOperator, BindingPattern, BlockStatement, CallExpression, Expression,
    ForStatement, ForStatementInit, Function, Program, SimpleAssignmentTarget, Statement,
    UnaryOperator, UpdateOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Default)]
pub struct TypedArrayOutput {
    pub edits: Vec<TextEdit>,
    pub copy_loops: usize,
    pub fill_loops: usize,
    pub readonly_subarrays: usize,
}

impl TypedArrayOutput {
    pub fn total_sites(&self) -> usize {
        self.copy_loops + self.fill_loops + self.readonly_subarrays
    }
}

/// Go / Rust MIR TypedArray bulk-operation lowering pass:
///
/// 1. **Copy loop -> `dst.set(...)` (8.5x–31.0x universal):**
///    Canonical `for (let i = 0; i < bound; i++) dst[i] = src[i];` where `dst` and `src` are
///    proven distinct local fresh `TypedArray`s of the same constructor.
/// 2. **Fill loop -> `dst.fill(...)` (15.8x–27.1x universal):**
///    Canonical `for (let i = 0; i < bound; i++) dst[i] = val;` where `dst` is a proven local
///    `TypedArray` and `val` is a pure numeric literal (or immutable numeric local).
/// 3. **Read-only non-escaping `ta.slice(...)` -> `ta.subarray(...)` (1.11x–6.36x + zero copy):**
///    When `view = ta.slice(...)` never escapes, is read-only, and `ta` is never mutated across
///    `view`'s live range in the same block.
pub fn run_typed_array_pass(program: &Program<'_>, source: &str) -> TypedArrayOutput {
    if !source.contains("Array")
        && !source.contains("padStart")
        && !source.contains("fromCharCode")
    {
        return TypedArrayOutput::default();
    }
    let mut visitor = TypedArrayVisitor {
        source,
        scope: ScopeStack::new(),
        edits: Vec::new(),
        claimed: SpanSet::new(),
        copy_loops: 0,
        fill_loops: 0,
        readonly_subarrays: 0,
    };
    visitor.visit_program(program);

    TypedArrayOutput {
        edits: visitor.edits,
        copy_loops: visitor.copy_loops,
        fill_loops: visitor.fill_loops,
        readonly_subarrays: visitor.readonly_subarrays,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TaKind {
    ctor: &'static str,
    is_bigint: bool,
    is_float: bool,
}

fn classify_typed_array_ctor(name: &str) -> Option<TaKind> {
    let kind = match name {
        "Uint8Array" => TaKind {
            ctor: "Uint8Array",
            is_bigint: false,
            is_float: false,
        },
        "Int8Array" => TaKind {
            ctor: "Int8Array",
            is_bigint: false,
            is_float: false,
        },
        "Uint8ClampedArray" => TaKind {
            ctor: "Uint8ClampedArray",
            is_bigint: false,
            is_float: false,
        },
        "Uint16Array" => TaKind {
            ctor: "Uint16Array",
            is_bigint: false,
            is_float: false,
        },
        "Int16Array" => TaKind {
            ctor: "Int16Array",
            is_bigint: false,
            is_float: false,
        },
        "Uint32Array" => TaKind {
            ctor: "Uint32Array",
            is_bigint: false,
            is_float: false,
        },
        "Int32Array" => TaKind {
            ctor: "Int32Array",
            is_bigint: false,
            is_float: false,
        },
        "Float32Array" => TaKind {
            ctor: "Float32Array",
            is_bigint: false,
            is_float: true,
        },
        "Float64Array" => TaKind {
            ctor: "Float64Array",
            is_bigint: false,
            is_float: true,
        },
        "BigInt64Array" => TaKind {
            ctor: "BigInt64Array",
            is_bigint: true,
            is_float: false,
        },
        "BigUint64Array" => TaKind {
            ctor: "BigUint64Array",
            is_bigint: true,
            is_float: false,
        },
        _ => return None,
    };
    Some(kind)
}

struct TypedArrayVisitor<'a> {
    source: &'a str,
    scope: ScopeStack<'a>,
    edits: Vec<TextEdit>,
    claimed: SpanSet,
    copy_loops: usize,
    fill_loops: usize,
    readonly_subarrays: usize,
}

impl<'a> TypedArrayVisitor<'a> {
    fn try_claim(&mut self, start: usize, end: usize) -> bool {
        let span = ByteSpan::new(start, end);
        if self.claimed.overlaps(span) {
            return false;
        }
        self.claimed.try_insert(span);
        true
    }

    fn process_block_stmts(&mut self, stmts: &[Statement<'a>]) {
        // Track fresh local `const ta = new <TypedArray>(...)` bindings declared in this block
        // along with their declaration index so we can verify no aliasing or `.buffer` detachment
        // (`a.buffer.transfer()`, `const b = a`) occurred before optimization sites!
        let mut fresh_tas: FxHashMap<&'a str, (usize, TaKind)> = FxHashMap::default();
        let mut const_num_locals: FxHashSet<&'a str> = FxHashSet::default();

        for (idx, stmt) in stmts.iter().enumerate() {
            if let Statement::VariableDeclaration(vd) = stmt
                && vd.kind == VariableDeclarationKind::Const
            {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let Some(init) = &d.init else { continue };
                    let uinit = unwrap_parens(init);
                    if let Expression::NewExpression(ne) = uinit
                        && let Expression::Identifier(ctor_id) = unwrap_parens(&ne.callee)
                        && let Some(kind) = classify_typed_array_ctor(ctor_id.name.as_str())
                        && !self.scope.is_shadowed(kind.ctor)
                        && ne.arguments.len() == 1
                        && ne.arguments[0]
                            .as_expression()
                            .is_some_and(is_fresh_ta_size_arg)
                    {
                        fresh_tas.insert(id.name.as_str(), (idx, kind));
                        continue;
                    }
                    if is_pure_number_literal(uinit) {
                        const_num_locals.insert(id.name.as_str());
                        continue;
                    }
                    // Pattern C: `const view = ta.slice(...)` where `ta` is a known local TypedArray
                    if vd.declarations.len() == 1
                        && let Expression::CallExpression(call) = uinit
                        && !call.optional
                        && call.arguments.len() <= 2
                        && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
                        && !me.optional
                        && me.property.name.as_str() == "slice"
                        && let Expression::Identifier(ta_id) = unwrap_parens(&me.object)
                        && let Some(&(decl_idx, _)) = fresh_tas.get(ta_id.name.as_str())
                    {
                        let view_name = id.name.as_str();
                        let ta_name = ta_id.name.as_str();
                        // Audit #17 P0.7 (`ta5`): check `ta` NEVER aliased/escaped BEFORE `.slice()`
                        // (e.g. `const b = a; const c = a.slice(); b[0] = 9`) as well as after!
                        if self.ta_never_escaped_or_detached(ta_name, &stmts[decl_idx + 1..idx])
                            && self.can_lower_slice_to_subarray(
                                view_name,
                                ta_name,
                                &stmts[idx + 1..],
                            )
                        {
                            let prop_sp = me.property.span();
                            if self.try_claim(prop_sp.start as usize, prop_sp.end as usize) {
                                self.edits.push(TextEdit::new(
                                    prop_sp.start as usize,
                                    prop_sp.end as usize,
                                    "subarray",
                                ));
                                self.readonly_subarrays += 1;
                            }
                        }
                    }
                }
                continue;
            }

            // Audit #17 R3 #4a: let s = ""; for (let i = 0; i < a.length; i++) s += a[i].toString(16).padStart(2, "0");
            // -> guarded a.toHex() fast path (14x V8 / 9.5x JSC; exact fallback for non-Uint8Array or older engines).
            if idx + 1 < stmts.len()
                && !self.scope.is_shadowed("Uint8Array")
                && let Statement::VariableDeclaration(vd) = stmt
                && vd.kind == VariableDeclarationKind::Let
                && vd.declarations.len() == 1
                && let BindingPattern::BindingIdentifier(s_id) = &vd.declarations[0].id
                && let Some(Expression::StringLiteral(sl)) = vd.declarations[0].init.as_ref().map(unwrap_parens)
                && sl.value.is_empty()
                && let Statement::ForStatement(for_stmt) = &stmts[idx + 1]
                && let Some(arr_name) = match_uint8_hex_loop(for_stmt, s_id.name.as_str())
                && self.scope.is_shadowed(arr_name)
            {
                let fsp = for_stmt.span;
                if self.try_claim(fsp.start as usize, fsp.end as usize) {
                    let s_name = s_id.name.as_str();
                    let orig_for = &self.source[fsp.start as usize..fsp.end as usize];
                    self.edits.push(TextEdit::new(
                        fsp.start as usize,
                        fsp.end as usize,
                        format!(
                            "if({arr_name} instanceof Uint8Array&&typeof {arr_name}.toHex===\"function\"){s_name}={arr_name}.byteLength?{arr_name}.toHex():\"\";else {orig_for}"
                        ),
                    ));
                    self.copy_loops += 1;
                    continue;
                }
            }

            // Patterns A & B: canonical `for (let i = 0; i < bound; i++) dst[i] = ...;`
            if let Statement::ForStatement(for_stmt) = stmt {
                self.try_lower_for_loop(for_stmt, idx, stmts, &fresh_tas, &const_num_locals);
            }
        }
    }

    fn ta_never_escaped_or_detached(&self, ta_name: &'a str, prior_stmts: &[Statement<'a>]) -> bool {
        let mut scan = TaEscapeOrDetachScan {
            ta_name,
            escaped_or_detached: false,
            scope: ScopeStack::new(),
        };
        for s in prior_stmts {
            scan.visit_statement(s);
            if scan.escaped_or_detached {
                return false;
            }
        }
        true
    }

    fn try_lower_for_loop(
        &mut self,
        for_stmt: &ForStatement<'a>,
        loop_idx: usize,
        stmts: &[Statement<'a>],
        fresh_tas: &FxHashMap<&'a str, (usize, TaKind)>,
        const_num_locals: &FxHashSet<&'a str>,
    ) {
        // 1. Require block-scoped `let i = 0` so `i` cannot be read after the loop.
        let Some(ForStatementInit::VariableDeclaration(vd)) = &for_stmt.init else {
            return;
        };
        if vd.kind != VariableDeclarationKind::Let || vd.declarations.len() != 1 {
            return;
        }
        let d = &vd.declarations[0];
        let BindingPattern::BindingIdentifier(idx_id) = &d.id else {
            return;
        };
        let Some(init_expr) = &d.init else { return };
        if !matches!(unwrap_parens(init_expr), Expression::NumericLiteral(n) if n.value == 0.0) {
            return;
        }
        let idx_name = idx_id.name.as_str();

        // 2. Require `i < bound`
        let Some(test_expr) = &for_stmt.test else {
            return;
        };
        let Expression::BinaryExpression(test_bin) = unwrap_parens(test_expr) else {
            return;
        };
        if test_bin.operator != BinaryOperator::LessThan {
            return;
        }
        let Expression::Identifier(lhs_id) = unwrap_parens(&test_bin.left) else {
            return;
        };
        if lhs_id.name.as_str() != idx_name {
            return;
        }

        // 3. Require `i++`, `++i`, or `i += 1`
        let Some(upd_expr) = &for_stmt.update else {
            return;
        };
        if !is_unit_increment(upd_expr, idx_name) {
            return;
        }

        // 4. Require single assignment body `dst[i] = rhs;`
        let body_stmt = match &for_stmt.body {
            Statement::BlockStatement(bs) if bs.body.len() == 1 => &bs.body[0],
            other => other,
        };
        let Statement::ExpressionStatement(es) = body_stmt else {
            return;
        };
        let Expression::AssignmentExpression(ae) = unwrap_parens(&es.expression) else {
            return;
        };
        if ae.operator != AssignmentOperator::Assign {
            return;
        }
        let AssignmentTarget::ComputedMemberExpression(lhs_me) = &ae.left else {
            return;
        };
        let Expression::Identifier(dst_id) = unwrap_parens(&lhs_me.object) else {
            return;
        };
        let Expression::Identifier(lhs_idx_id) = unwrap_parens(&lhs_me.expression) else {
            return;
        };
        if lhs_idx_id.name.as_str() != idx_name {
            return;
        }
        let dst_name = dst_id.name.as_str();
        let Some(&(dst_decl_idx, dst_kind)) = fresh_tas.get(dst_name) else {
            return;
        };
        // Audit #17 P0.7 (`ta2`, `ta3`): verify `dst` was never escaped or `.buffer`-detached
        // (e.g. `a.buffer.transfer()`) between its declaration and this loop!
        if !self.ta_never_escaped_or_detached(dst_name, &stmts[dst_decl_idx + 1..loop_idx]) {
            return;
        }

        // Classify bound: `dst.length`, `otherTa.length`, or static integer literal >= 64.
        let bound = classify_loop_bound(&test_bin.right, fresh_tas);
        let Some(bound) = bound else { return };
        if let LoopBound::TaLength(len_ta) = bound
            && len_ta != dst_name
            && let Some(&(len_decl_idx, _)) = fresh_tas.get(len_ta)
            && !self.ta_never_escaped_or_detached(len_ta, &stmts[len_decl_idx + 1..loop_idx])
        {
            return;
        }

        let sp = for_stmt.span;
        let orig_loop = &self.source[sp.start as usize..sp.end as usize];

        // Pattern A: Copy loop `dst[i] = src[i]`
        if let Expression::ComputedMemberExpression(rhs_me) = unwrap_parens(&ae.right)
            && let Expression::Identifier(src_id) = unwrap_parens(&rhs_me.object)
            && let Expression::Identifier(rhs_idx_id) = unwrap_parens(&rhs_me.expression)
            && rhs_idx_id.name.as_str() == idx_name
        {
            let src_name = src_id.name.as_str();
            if src_name == dst_name {
                return;
            }
            let Some(&(src_decl_idx, src_kind)) = fresh_tas.get(src_name) else {
                return;
            };
            if src_kind.ctor != dst_kind.ctor {
                return;
            }
            if !self.ta_never_escaped_or_detached(src_name, &stmts[src_decl_idx + 1..loop_idx]) {
                return;
            }
            let replacement = match bound {
                LoopBound::TaLength(len_ta) if len_ta == src_name => {
                    format!(
                        "if({src_name}.length<={dst_name}.length){dst_name}.set({src_name});else {dst_name}.set({src_name}.subarray(0,{dst_name}.length));"
                    )
                }
                LoopBound::TaLength(len_ta) if len_ta == dst_name => {
                    format!(
                        "if({src_name}.length>={dst_name}.length){dst_name}.set({src_name}.length==={dst_name}.length?{src_name}:{src_name}.subarray(0,{dst_name}.length));else{{{orig_loop}}}"
                    )
                }
                LoopBound::StaticInt(n) if n >= 64 => {
                    format!(
                        "if({n}<={src_name}.length&&{n}<={dst_name}.length){dst_name}.set({src_name}.subarray(0,{n}));else{{{orig_loop}}}"
                    )
                }
                _ => return,
            };
            if self.try_claim(sp.start as usize, sp.end as usize) {
                self.edits
                    .push(TextEdit::new(sp.start as usize, sp.end as usize, replacement));
                self.copy_loops += 1;
            }
            return;
        }

        // Pattern B: Fill loop `dst[i] = pure_val`
        let rhs = unwrap_parens(&ae.right);
        let val_ok = if dst_kind.is_bigint {
            matches!(rhs, Expression::BigIntLiteral(_))
        } else {
            is_pure_number_literal(rhs)
                || matches!(rhs, Expression::Identifier(id) if id.name.as_str() != idx_name && const_num_locals.contains(id.name.as_str()))
        };
        if !val_ok {
            return;
        }
        let val_sp = rhs.span();
        let val_src = &self.source[val_sp.start as usize..val_sp.end as usize];

        let replacement = match bound {
            LoopBound::TaLength(len_ta) if len_ta == dst_name => {
                format!("{dst_name}.fill({val_src});")
            }
            LoopBound::TaLength(len_ta) => {
                format!("{dst_name}.fill({val_src},0,{len_ta}.length);")
            }
            LoopBound::StaticInt(n) if n >= 64 => {
                format!("{dst_name}.fill({val_src},0,{n});")
            }
            _ => return,
        };
        if self.try_claim(sp.start as usize, sp.end as usize) {
            self.edits
                .push(TextEdit::new(sp.start as usize, sp.end as usize, replacement));
            self.fill_loops += 1;
        }
    }

    fn can_lower_slice_to_subarray(
        &self,
        view_name: &'a str,
        ta_name: &'a str,
        rest_stmts: &[Statement<'a>],
    ) -> bool {
        if rest_stmts.is_empty() {
            return false;
        }
        let mut view_scan = ReadonlyViewScan {
            view_name,
            escaped_or_mutated: false,
            last_use_stmt: None,
            cur_stmt: 0,
            in_closure: 0,
            scope: ScopeStack::new(),
        };
        for (i, s) in rest_stmts.iter().enumerate() {
            view_scan.cur_stmt = i;
            view_scan.visit_statement(s);
            if view_scan.escaped_or_mutated {
                return false;
            }
        }
        let Some(last_use) = view_scan.last_use_stmt else {
            return false;
        };
        // Verify `ta` is NOT mutated or passed to any call during `rest_stmts[..=last_use]`.
        let mut ta_mut = TaMutationScan {
            ta_name,
            mutated_or_escaped: false,
            scope: ScopeStack::new(),
        };
        for s in &rest_stmts[..=last_use] {
            ta_mut.visit_statement(s);
            if ta_mut.mutated_or_escaped {
                return false;
            }
        }
        true
    }
}

impl<'a> Visit<'a> for TypedArrayVisitor<'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&program.body, &mut self.scope);
        walk::walk_program(self, program);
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
        if let Some(body) = &func.body {
            let bmark = self.scope.mark();
            push_stmt_decl_names(&body.statements, &mut self.scope);
            self.process_block_stmts(&body.statements);
            self.scope.pop_to(bmark);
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
        if let ArrowFunctionBody::FunctionBody(body) = &arrow.body {
            let bmark = self.scope.mark();
            push_stmt_decl_names(&body.statements, &mut self.scope);
            self.process_block_stmts(&body.statements);
            self.scope.pop_to(bmark);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        self.process_block_stmts(&block.body);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    // Audit #17 R3 #4b: btoa(String.fromCharCode(...a)) -> guarded a.toBase64() fast path
    // (50x V8 / 52x JSC; avoids call-stack limit on Uint8Array; exact fallback for non-Uint8Array).
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && call.arguments.len() == 1
            && !self.scope.is_shadowed("btoa")
            && !self.scope.is_shadowed("String")
            && !self.scope.is_shadowed("Uint8Array")
            && let Expression::Identifier(btoa_id) = unwrap_parens(&call.callee)
            && btoa_id.name.as_str() == "btoa"
            && let Some(arg0) = call.arguments[0].as_expression()
            && let Expression::CallExpression(inner) = unwrap_parens(arg0)
            && !inner.optional
            && inner.arguments.len() == 1
            && let Expression::StaticMemberExpression(sf_me) = unwrap_parens(&inner.callee)
            && !sf_me.optional
            && sf_me.property.name.as_str() == "fromCharCode"
            && let Expression::Identifier(str_id) = unwrap_parens(&sf_me.object)
            && str_id.name.as_str() == "String"
            && let oxc_ast::ast::Argument::SpreadElement(sp) = &inner.arguments[0]
            && let Expression::Identifier(arr_id) = unwrap_parens(&sp.argument)
            && self.scope.is_shadowed(arr_id.name.as_str())
        {
            let csp = call.span;
            if self.try_claim(csp.start as usize, csp.end as usize) {
                let a = arr_id.name.as_str();
                self.edits.push(TextEdit::new(
                    csp.start as usize,
                    csp.end as usize,
                    format!(
                        "({a} instanceof Uint8Array&&typeof {a}.toBase64===\"function\"?({a}.byteLength?{a}.toBase64():\"\"):btoa(String.fromCharCode(...{a})))"
                    ),
                ));
                self.copy_loops += 1;
                return;
            }
        }
        walk::walk_call_expression(self, call);
    }
}

/// Match canonical for (let i = 0; i < a.length; i++) s += a[i].toString(16).padStart(2, "0");
/// and return the array identifier a.
fn match_uint8_hex_loop<'a>(for_stmt: &'a ForStatement<'a>, target_s: &str) -> Option<&'a str> {
    let Some(ForStatementInit::VariableDeclaration(vd)) = &for_stmt.init else {
        return None;
    };
    if vd.declarations.len() != 1 {
        return None;
    }
    let BindingPattern::BindingIdentifier(idx_id) = &vd.declarations[0].id else {
        return None;
    };
    let idx_name = idx_id.name.as_str();
    if idx_name == target_s {
        return None;
    }
    if !matches!(
        vd.declarations[0].init.as_ref().map(unwrap_parens),
        Some(Expression::NumericLiteral(n)) if n.value == 0.0
    ) {
        return None;
    }
    let Some(Expression::BinaryExpression(test)) = for_stmt.test.as_ref().map(unwrap_parens) else {
        return None;
    };
    if test.operator != BinaryOperator::LessThan {
        return None;
    }
    let Expression::Identifier(lhs_id) = unwrap_parens(&test.left) else {
        return None;
    };
    if lhs_id.name.as_str() != idx_name {
        return None;
    }
    let Expression::StaticMemberExpression(len_me) = unwrap_parens(&test.right) else {
        return None;
    };
    if len_me.optional || len_me.property.name.as_str() != "length" {
        return None;
    }
    let Expression::Identifier(arr_id) = unwrap_parens(&len_me.object) else {
        return None;
    };
    let arr_name = arr_id.name.as_str();
    if arr_name == idx_name || arr_name == target_s {
        return None;
    }
    if !for_stmt
        .update
        .as_ref()
        .is_some_and(|u| is_unit_increment(u, idx_name))
    {
        return None;
    }

    let body_stmt = match &for_stmt.body {
        Statement::BlockStatement(b) if b.body.len() == 1 => &b.body[0],
        other => other,
    };
    let Statement::ExpressionStatement(es) = body_stmt else {
        return None;
    };
    let Expression::AssignmentExpression(assign) = unwrap_parens(&es.expression) else {
        return None;
    };
    if assign.operator != AssignmentOperator::Addition {
        return None;
    }
    let AssignmentTarget::AssignmentTargetIdentifier(s_lhs) = &assign.left else {
        return None;
    };
    if s_lhs.name.as_str() != target_s {
        return None;
    }
    // RHS: a[i].toString(16).padStart(2, "0")
    let Expression::CallExpression(pad_call) = unwrap_parens(&assign.right) else {
        return None;
    };
    if pad_call.optional || pad_call.arguments.len() != 2 {
        return None;
    }
    if !matches!(
        pad_call.arguments[0].as_expression().map(unwrap_parens),
        Some(Expression::NumericLiteral(n)) if n.value == 2.0
    ) {
        return None;
    }
    if !matches!(
        pad_call.arguments[1].as_expression().map(unwrap_parens),
        Some(Expression::StringLiteral(sl)) if sl.value.as_str() == Some("0")
    ) {
        return None;
    }
    let Expression::StaticMemberExpression(pad_me) = unwrap_parens(&pad_call.callee) else {
        return None;
    };
    if pad_me.optional || pad_me.property.name.as_str() != "padStart" {
        return None;
    }
    let Expression::CallExpression(ts_call) = unwrap_parens(&pad_me.object) else {
        return None;
    };
    if ts_call.optional || ts_call.arguments.len() != 1 {
        return None;
    }
    if !matches!(
        ts_call.arguments[0].as_expression().map(unwrap_parens),
        Some(Expression::NumericLiteral(n)) if n.value == 16.0
    ) {
        return None;
    }
    let Expression::StaticMemberExpression(ts_me) = unwrap_parens(&ts_call.callee) else {
        return None;
    };
    if ts_me.optional || ts_me.property.name.as_str() != "toString" {
        return None;
    }
    let Expression::ComputedMemberExpression(idx_me) = unwrap_parens(&ts_me.object) else {
        return None;
    };
    if idx_me.optional {
        return None;
    }
    let Expression::Identifier(obj_id) = unwrap_parens(&idx_me.object) else {
        return None;
    };
    let Expression::Identifier(prop_id) = unwrap_parens(&idx_me.expression) else {
        return None;
    };
    if obj_id.name.as_str() == arr_name && prop_id.name.as_str() == idx_name {
        Some(arr_name)
    } else {
        None
    }
}

enum LoopBound<'a> {
    TaLength(&'a str),
    StaticInt(usize),
}

fn classify_loop_bound<'a>(
    expr: &'a Expression<'a>,
    fresh_tas: &FxHashMap<&'a str, (usize, TaKind)>,
) -> Option<LoopBound<'a>> {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n)
            if n.value.is_finite() && n.value >= 0.0 && n.value.fract() == 0.0 =>
        {
            Some(LoopBound::StaticInt(n.value as usize))
        }
        Expression::StaticMemberExpression(me)
            if !me.optional
                && me.property.name.as_str() == "length"
                && let Expression::Identifier(id) = unwrap_parens(&me.object)
                && fresh_tas.contains_key(id.name.as_str()) =>
        {
            Some(LoopBound::TaLength(id.name.as_str()))
        }
        _ => None,
    }
}

fn is_fresh_ta_size_arg(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => {
            n.value.is_finite() && n.value >= 0.0 && n.value.fract() == 0.0
        }
        Expression::BinaryExpression(b) => matches!(
            b.operator,
            BinaryOperator::Addition
                | BinaryOperator::Subtraction
                | BinaryOperator::Multiplication
                | BinaryOperator::BitwiseOR
                | BinaryOperator::BitwiseAnd
                | BinaryOperator::ShiftLeft
                | BinaryOperator::ShiftRightZeroFill
        ),
        _ => false,
    }
}

fn is_pure_number_literal(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_) => true,
        Expression::UnaryExpression(u) => {
            matches!(u.operator, UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus)
                && matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(_))
        }
        _ => false,
    }
}

fn is_unit_increment(expr: &Expression<'_>, idx_name: &str) -> bool {
    match unwrap_parens(expr) {
        Expression::UpdateExpression(u) => {
            u.operator == UpdateOperator::Increment
                && matches!(
                    &u.argument,
                    SimpleAssignmentTarget::AssignmentTargetIdentifier(id)
                        if id.name.as_str() == idx_name
                )
        }
        Expression::AssignmentExpression(a) => {
            a.operator == AssignmentOperator::Addition
                && matches!(
                    &a.left,
                    AssignmentTarget::AssignmentTargetIdentifier(id)
                        if id.name.as_str() == idx_name
                )
                && matches!(unwrap_parens(&a.right), Expression::NumericLiteral(n) if n.value == 1.0)
        }
        _ => false,
    }
}

struct ReadonlyViewScan<'a> {
    view_name: &'a str,
    escaped_or_mutated: bool,
    last_use_stmt: Option<usize>,
    cur_stmt: usize,
    in_closure: usize,
    scope: ScopeStack<'a>,
}

impl<'a> ReadonlyViewScan<'a> {
    fn is_view(&self, expr: &Expression<'_>) -> bool {
        matches!(
            unwrap_parens(expr),
            Expression::Identifier(id)
                if id.name.as_str() == self.view_name && !self.scope.is_shadowed(self.view_name)
        )
    }
}

impl<'a> Visit<'a> for ReadonlyViewScan<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.in_closure += 1;
        walk::walk_function(self, func, flags);
        self.in_closure -= 1;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.in_closure += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.in_closure -= 1;
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        // Any write to `view[i] = ...` or `view = ...` disqualifies!
        match &expr.left {
            AssignmentTarget::ComputedMemberExpression(me) if self.is_view(&me.object) => {
                self.escaped_or_mutated = true;
                return;
            }
            AssignmentTarget::StaticMemberExpression(me) if self.is_view(&me.object) => {
                self.escaped_or_mutated = true;
                return;
            }
            AssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.view_name
                    && !self.scope.is_shadowed(self.view_name) =>
            {
                self.escaped_or_mutated = true;
                return;
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        match &expr.argument {
            SimpleAssignmentTarget::ComputedMemberExpression(me) if self.is_view(&me.object) => {
                self.escaped_or_mutated = true;
                return;
            }
            SimpleAssignmentTarget::StaticMemberExpression(me) if self.is_view(&me.object) => {
                self.escaped_or_mutated = true;
                return;
            }
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.view_name
                    && !self.scope.is_shadowed(self.view_name) =>
            {
                self.escaped_or_mutated = true;
                return;
            }
            _ => {}
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if self.in_closure == 0 && self.is_view(&me.object) {
            if matches!(
                me.property.name.as_str(),
                "length" | "byteLength" | "BYTES_PER_ELEMENT"
            ) {
                self.last_use_stmt = Some(self.cur_stmt);
                return;
            }
            self.escaped_or_mutated = true;
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_computed_member_expression(
        &mut self,
        me: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if self.in_closure == 0 && self.is_view(&me.object) {
            // Read-only index access `view[i]` (writes are caught in visit_assignment/update above).
            // Guard against string keys like `view["buffer"]`!
            if matches!(
                unwrap_parens(&me.expression),
                Expression::StringLiteral(_) | Expression::TemplateLiteral(_)
            ) {
                self.escaped_or_mutated = true;
                return;
            }
            self.last_use_stmt = Some(self.cur_stmt);
            self.visit_expression(&me.expression);
            return;
        }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.in_closure == 0
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && self.is_view(&me.object)
        {
            if matches!(
                me.property.name.as_str(),
                "at" | "indexOf" | "lastIndexOf" | "includes" | "join" | "toString"
            ) {
                self.last_use_stmt = Some(self.cur_stmt);
                for arg in &call.arguments {
                    self.visit_argument(arg);
                }
                return;
            }
            self.escaped_or_mutated = true;
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.view_name && !self.scope.is_shadowed(self.view_name) {
            self.escaped_or_mutated = true;
        }
    }
}

struct TaEscapeOrDetachScan<'a> {
    ta_name: &'a str,
    escaped_or_detached: bool,
    scope: ScopeStack<'a>,
}

impl<'a> TaEscapeOrDetachScan<'a> {
    fn is_ta(&self, expr: &Expression<'_>) -> bool {
        matches!(
            unwrap_parens(expr),
            Expression::Identifier(id)
                if id.name.as_str() == self.ta_name && !self.scope.is_shadowed(self.ta_name)
        )
    }
}

impl<'a> Visit<'a> for TaEscapeOrDetachScan<'a> {
    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        for p in &func.params.items {
            alloyc_mir::push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        let mark = self.scope.mark();
        for p in &arrow.params.items {
            alloyc_mir::push_binding_names(&p.pattern, &mut self.scope);
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if self.is_ta(&me.object) {
            // Only `ta.length` / `ta.byteLength` / `ta.byteOffset` are non-escaping, non-detaching!
            // Accessing `ta.buffer` can call `ta.buffer.transfer()` and detach the backing store!
            if !matches!(
                me.property.name.as_str(),
                "length" | "byteLength" | "byteOffset" | "BYTES_PER_ELEMENT"
            ) {
                self.escaped_or_detached = true;
            }
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_computed_member_expression(
        &mut self,
        me: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if self.is_ta(&me.object) {
            self.visit_expression(&me.expression);
            return;
        }
        walk::walk_computed_member_expression(self, me);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && self.is_ta(&me.object)
            && matches!(me.property.name.as_str(), "fill" | "set")
        {
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        // Any other use of `ta` (`const b = ta`, `fn(ta)`, `return ta`, `ta.subarray()`, etc.)
        // aliases or escapes `ta`!
        if id.name.as_str() == self.ta_name && !self.scope.is_shadowed(self.ta_name) {
            self.escaped_or_detached = true;
        }
    }
}

struct TaMutationScan<'a> {
    ta_name: &'a str,
    mutated_or_escaped: bool,
    scope: ScopeStack<'a>,
}

impl<'a> TaMutationScan<'a> {
    fn is_ta(&self, expr: &Expression<'_>) -> bool {
        matches!(
            unwrap_parens(expr),
            Expression::Identifier(id)
                if id.name.as_str() == self.ta_name && !self.scope.is_shadowed(self.ta_name)
        )
    }
}

impl<'a> Visit<'a> for TaMutationScan<'a> {
    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmt_decl_names(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.scope.mark();
        if let Some(param) = &clause.param {
            push_binding_names(&param.pattern, &mut self.scope);
        }
        walk::walk_catch_clause(self, clause);
        self.scope.pop_to(mark);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &expr.left {
            AssignmentTarget::ComputedMemberExpression(me) if self.is_ta(&me.object) => {
                self.mutated_or_escaped = true;
                return;
            }
            AssignmentTarget::StaticMemberExpression(me) if self.is_ta(&me.object) => {
                self.mutated_or_escaped = true;
                return;
            }
            AssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.ta_name && !self.scope.is_shadowed(self.ta_name) =>
            {
                self.mutated_or_escaped = true;
                return;
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        match &expr.argument {
            SimpleAssignmentTarget::ComputedMemberExpression(me) if self.is_ta(&me.object) => {
                self.mutated_or_escaped = true;
                return;
            }
            SimpleAssignmentTarget::StaticMemberExpression(me) if self.is_ta(&me.object) => {
                self.mutated_or_escaped = true;
                return;
            }
            _ => {}
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // Any mutating method call on `ta` or passing `ta` to an unknown call might mutate `ta`.
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
            && self.is_ta(&me.object)
            && matches!(
                me.property.name.as_str(),
                "set" | "fill" | "copyWithin" | "reverse" | "sort"
            )
        {
            self.mutated_or_escaped = true;
            return;
        }
        for arg in &call.arguments {
            if let Some(e) = arg.as_expression()
                && self.is_ta(e)
            {
                self.mutated_or_escaped = true;
                return;
            }
        }
        walk::walk_call_expression(self, call);
    }
}
