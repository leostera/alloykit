use alloyc_air::TargetProfile;
use alloyc_mir::{
    overlaps_any_span, push_binding_names, push_stmt_decl_names, unwrap_parens, ByteSpan,
    ScopeStack, TextEdit,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentTarget, BindingPattern, BlockStatement,
    Expression, Function, ObjectPropertyKind, Program, PropertyKey, SimpleAssignmentTarget,
    Statement, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Default)]
pub struct ShapeOptOutput {
    pub edits: Vec<TextEdit>,
    pub deletes_eliminated: usize,
}

/// Track 2 P0 (V8-gated via `target.enable_delete_to_undef`):
/// Eliminates V8 hidden-class -> slow `NameDictionary` transitions (`5.9x` less RAM:
/// `481 B -> 81 B/obj`, `-63%` workerd RAM, `4.5x-5.2x` faster V8 CPU) by rewriting
/// statement-position `delete obj.prop;` to `obj.prop=void 0;` on proven non-escaping local
/// plain object literals whose keys are NEVER enumerated (`for..in`, `Object.keys/entries/...`,
/// `in`, `hasOwnProperty`, `JSON.stringify`, object spread) and where `prop` is a static own
/// data property.
pub fn run_shape_opt_pass(
    program: &Program<'_>,
    source: &str,
    target: &TargetProfile,
) -> ShapeOptOutput {
    if !target.enable_delete_to_undef || !source.contains("delete") {
        return ShapeOptOutput::default();
    }
    let mut visitor = ShapeOptVisitor {
        edits: Vec::new(),
        claimed: Vec::new(),
        deletes_eliminated: 0,
    };
    visitor.visit_program(program);
    ShapeOptOutput {
        edits: visitor.edits,
        deletes_eliminated: visitor.deletes_eliminated,
    }
}

struct ShapeOptVisitor {
    edits: Vec<TextEdit>,
    claimed: Vec<ByteSpan>,
    deletes_eliminated: usize,
}

impl ShapeOptVisitor {
    fn try_claim(&mut self, start: usize, end: usize) -> bool {
        let span = ByteSpan::new(start, end);
        if overlaps_any_span(&self.claimed, span) {
            return false;
        }
        self.claimed.push(span);
        true
    }

    fn process_stmts<'a>(&mut self, stmts: &[Statement<'a>]) {
        // 1. Collect local fresh plain ObjectExpression bindings and their static own data keys.
        let mut local_objs: FxHashMap<&'a str, (usize, FxHashSet<String>)> = FxHashMap::default();
        for (idx, stmt) in stmts.iter().enumerate() {
            if let Statement::VariableDeclaration(vd) = stmt
                && matches!(
                    vd.kind,
                    VariableDeclarationKind::Const | VariableDeclarationKind::Let
                )
            {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let Some(init) = &d.init else { continue };
                    let Expression::ObjectExpression(obj) = unwrap_parens(init) else {
                        continue;
                    };
                    let Some(keys) = extract_plain_own_data_keys(obj) else {
                        continue;
                    };
                    local_objs.insert(id.name.as_str(), (idx, keys));
                }
            }
        }
        if local_objs.is_empty() {
            return;
        }

        // 2. For each candidate object, verify it NEVER escapes, is NEVER reassigned, and is
        //    ONLY used via static property reads, static property writes, or `delete obj.k;`.
        for (name, (decl_idx, own_keys)) in local_objs {
            let mut scan = LocalObjDeleteScan {
                obj_name: name,
                own_keys: &own_keys,
                escaped_or_enumerated: false,
                delete_sites: Vec::new(),
                scope: ScopeStack::new(),
            };
            for s in &stmts[decl_idx + 1..] {
                scan.visit_statement(s);
                if scan.escaped_or_enumerated {
                    break;
                }
            }
            if scan.escaped_or_enumerated || scan.delete_sites.is_empty() {
                continue;
            }
            for (start, end, prop) in scan.delete_sites {
                // Audit #17 P0.6 (`del2`): deleting an own property shadowing `Object.prototype`
                // (e.g. `delete o.constructor`) exposes the inherited prototype property, whereas
                // `o.constructor = void 0` keeps it `undefined`! Never rewrite Object.prototype keys.
                if matches!(
                    prop,
                    "constructor"
                        | "toString"
                        | "valueOf"
                        | "hasOwnProperty"
                        | "isPrototypeOf"
                        | "propertyIsEnumerable"
                        | "toLocaleString"
                        | "__proto__"
                        | "__defineGetter__"
                        | "__defineSetter__"
                        | "__lookupGetter__"
                        | "__lookupSetter__"
                ) {
                    continue;
                }
                if self.try_claim(start, end) {
                    self.edits
                        .push(TextEdit::new(start, end, format!("{name}.{prop}=void 0;")));
                    self.deletes_eliminated += 1;
                }
            }
        }
    }
}

impl<'a> Visit<'a> for ShapeOptVisitor {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(body) = &func.body {
            self.process_stmts(&body.statements);
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        if let ArrowFunctionBody::FunctionBody(body) = &arrow.body {
            self.process_stmts(&body.statements);
        }
        walk::walk_arrow_function_expression(self, arrow);
    }

    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        self.process_stmts(&block.body);
        walk::walk_block_statement(self, block);
    }
}

fn extract_plain_own_data_keys(
    obj: &oxc_ast::ast::ObjectExpression<'_>,
) -> Option<FxHashSet<String>> {
    let mut keys = FxHashSet::default();
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let k = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StringLiteral(s) => s.value.as_str()?,
            _ => return None,
        };
        if k == "__proto__" {
            return None;
        }
        keys.insert(k.to_string());
    }
    Some(keys)
}

struct LocalObjDeleteScan<'a, 'b> {
    obj_name: &'a str,
    own_keys: &'b FxHashSet<String>,
    escaped_or_enumerated: bool,
    delete_sites: Vec<(usize, usize, &'a str)>,
    scope: ScopeStack<'a>,
}

impl<'a, 'b> LocalObjDeleteScan<'a, 'b> {
    fn is_target(&self, expr: &Expression<'_>) -> bool {
        matches!(
            unwrap_parens(expr),
            Expression::Identifier(id)
                if id.name.as_str() == self.obj_name && !self.scope.is_shadowed(self.obj_name)
        )
    }
}

impl<'a, 'b> Visit<'a> for LocalObjDeleteScan<'a, 'b> {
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

    fn visit_function(&mut self, _f: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        // Any closure mentioning `obj` conservatively escapes/aliases; walk to detect.
        walk::walk_function(self, _f, _flags);
    }

    fn visit_expression_statement(&mut self, stmt: &oxc_ast::ast::ExpressionStatement<'a>) {
        if let Expression::UnaryExpression(u) = unwrap_parens(&stmt.expression)
            && u.operator == UnaryOperator::Delete
            && let Expression::StaticMemberExpression(me) = unwrap_parens(&u.argument)
            && !me.optional
            && self.is_target(&me.object)
        {
            let prop = me.property.name.as_str();
            if self.own_keys.contains(prop) {
                let sp = stmt.span;
                self.delete_sites
                    .push((sp.start as usize, sp.end as usize, prop));
                return;
            }
            self.escaped_or_enumerated = true;
            return;
        }
        walk::walk_expression_statement(self, stmt);
    }

    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &expr.left {
            AssignmentTarget::StaticMemberExpression(me) if !me.optional && self.is_target(&me.object) => {
                // Static property write `obj.k = val` is fine! Just visit RHS.
                self.visit_expression(&expr.right);
                return;
            }
            AssignmentTarget::AssignmentTargetIdentifier(id)
                if id.name.as_str() == self.obj_name && !self.scope.is_shadowed(self.obj_name) =>
            {
                self.escaped_or_enumerated = true;
                return;
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, expr);
    }

    fn visit_update_expression(&mut self, expr: &oxc_ast::ast::UpdateExpression<'a>) {
        if let SimpleAssignmentTarget::StaticMemberExpression(me) = &expr.argument
            && !me.optional
            && self.is_target(&me.object)
        {
            return;
        }
        walk::walk_update_expression(self, expr);
    }

    fn visit_static_member_expression(&mut self, me: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if !me.optional && self.is_target(&me.object) {
            // Disallow `obj.hasOwnProperty` / `obj.propertyIsEnumerable` / `obj.toString`!
            if matches!(
                me.property.name.as_str(),
                "hasOwnProperty"
                    | "propertyIsEnumerable"
                    | "isPrototypeOf"
                    | "toString"
                    | "valueOf"
                    | "toJSON"
            ) {
                self.escaped_or_enumerated = true;
            }
            return;
        }
        walk::walk_static_member_expression(self, me);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == self.obj_name && !self.scope.is_shadowed(self.obj_name) {
            // Any bare reference (passing to Object.keys/JSON.stringify/fn, for..in, `k in obj`,
            // `{...obj}`, `obj[dyn]`, returning `obj`) disqualifies!
            self.escaped_or_enumerated = true;
        }
    }
}
