use alloyc_mir::{ConstPrim, ConstValue, TextEdit};
use oxc_ast::ast::{
    ArrayExpressionElement, BindingPattern, CallExpression, ConditionalExpression, Expression,
    IfStatement, ObjectPropertyKind, Program, PropertyKey, Statement, UnaryOperator,
    VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

pub struct ConstFoldOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
}

/// Whole-program immutable `const` + unmutated single-decl top-level `var` lattice pass:
///   - Property/index folding (`APP_CONFIG.version` -> `"2.4.0"`)
///   - Dead `if` / ternary branch elimination (`if (APP_CONFIG.enableDebug) { ... }` -> deleted!)
///   - Static array `.includes(x)` unrolling (`["GET","POST"].includes(m)` -> `((__m) => __m === "GET" || __m === "POST")(m)`)
///   - Static object spread scalarization (`{ ...BASE_HEADERS, "x-region": "lhr" }`)
pub fn run_const_fold_pass(program: &Program<'_>, source: &str) -> ConstFoldOutput {
    // 1. Collect all mutated / reassigned / escaped identifiers
    let mut mut_scan = MutationAndEscapeScan {
        mutated: FxHashSet::default(),
        decl_counts: FxHashMap::default(),
        container_escaped: FxHashSet::default(),
    };
    for stmt in &program.body {
        if let Statement::VariableDeclaration(vd) = stmt {
            for d in &vd.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id {
                    *mut_scan.decl_counts.entry(id.name.as_str().to_string()).or_insert(0) += 1;
                }
            }
        }
        mut_scan.visit_statement(stmt);
    }

    // 2. Build immutable static environment from top-level `const` and single-decl unmutated `var`
    let mut env: FxHashMap<String, ConstValue> = FxHashMap::default();
    let empty_shadow = FxHashSet::default();

    for stmt in &program.body {
        let Statement::VariableDeclaration(vd) = stmt else {
            continue;
        };
        if !matches!(vd.kind, VariableDeclarationKind::Const | VariableDeclarationKind::Var) {
            continue;
        }
        for d in &vd.declarations {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                continue;
            };
            let name = id.name.as_str();
            if mut_scan.decl_counts.get(name).copied().unwrap_or(0) != 1 {
                continue;
            }
            if mut_scan.mutated.contains(name) {
                continue;
            }
            let Some(init) = &d.init else { continue };
            if let Some(val) = eval_const_expr(init, &env, &empty_shadow) {
                if !matches!(val, ConstValue::Prim(_)) && mut_scan.container_escaped.contains(name) {
                    continue;
                }
                env.insert(name.to_string(), val);
            }
        }
    }

    if env.is_empty() {
        return ConstFoldOutput {
            edits: Vec::new(),
            compiled_sites: 0,
        };
    }

    // 3. Fold property reads, dead branches, static .includes(), and object spreads
    let mut folder = Folder {
        source,
        env: &env,
        shadowed: FxHashSet::default(),
        edits: Vec::new(),
        sites: 0,
        uid: 0,
    };
    folder.visit_program(program);

    ConstFoldOutput {
        edits: folder.edits,
        compiled_sites: folder.sites,
    }
}

struct MutationAndEscapeScan {
    mutated: FxHashSet<String>,
    decl_counts: FxHashMap<String, usize>,
    container_escaped: FxHashSet<String>,
}

impl<'a> Visit<'a> for MutationAndEscapeScan {
    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &it.left {
            oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) => {
                self.mutated.insert(id.name.as_str().to_string());
            }
            oxc_ast::ast::AssignmentTarget::StaticMemberExpression(me) => {
                if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                    self.container_escaped.insert(id.name.as_str().to_string());
                }
            }
            oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(me) => {
                if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                    self.container_escaped.insert(id.name.as_str().to_string());
                }
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_update_expression(&mut self, it: &oxc_ast::ast::UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &it.argument {
            self.mutated.insert(id.name.as_str().to_string());
        }
        walk::walk_update_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // Check array mutator methods (`x.push(...)`, `x.splice(...)`, etc.)
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&it.callee) {
            if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                if matches!(
                    me.property.name.as_str(),
                    "push" | "pop" | "shift" | "unshift" | "splice" | "sort" | "reverse" | "fill" | "copyWithin"
                ) {
                    self.container_escaped.insert(id.name.as_str().to_string());
                }
            }
        }
        // Conservative: container passed as bare call arg escapes
        for arg in &it.arguments {
            if let Some(Expression::Identifier(id)) = arg.as_expression().map(unwrap_parens) {
                self.container_escaped.insert(id.name.as_str().to_string());
            }
        }
        walk::walk_call_expression(self, it);
    }
}

fn unwrap_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn eval_const_expr(
    expr: &Expression<'_>,
    env: &FxHashMap<String, ConstValue>,
    shadowed: &FxHashSet<String>,
) -> Option<ConstValue> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(|v| ConstValue::Prim(ConstPrim::Str(v.to_string()))),
        Expression::NumericLiteral(n) => Some(ConstValue::Prim(ConstPrim::Num(n.value))),
        Expression::BooleanLiteral(b) => Some(ConstValue::Prim(ConstPrim::Bool(b.value))),
        Expression::NullLiteral(_) => Some(ConstValue::Prim(ConstPrim::Null)),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(|v| ConstValue::Prim(ConstPrim::Str(v.to_string()))),
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if shadowed.contains(name) {
                return None;
            }
            if name == "undefined" {
                return Some(ConstValue::Prim(ConstPrim::Undefined));
            }
            env.get(name).cloned()
        }
        Expression::UnaryExpression(u) => {
            if u.operator == UnaryOperator::Void {
                if matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(_)) {
                    return Some(ConstValue::Prim(ConstPrim::Undefined));
                }
                return None;
            }
            let ConstValue::Prim(inner) = eval_const_expr(&u.argument, env, shadowed)? else {
                return None;
            };
            match u.operator {
                UnaryOperator::LogicalNot => Some(ConstValue::Prim(ConstPrim::Bool(!inner.is_truthy()))),
                UnaryOperator::UnaryNegation => match inner {
                    ConstPrim::Num(n) => Some(ConstValue::Prim(ConstPrim::Num(-n))),
                    _ => None,
                },
                UnaryOperator::UnaryPlus => match inner {
                    ConstPrim::Num(n) => Some(ConstValue::Prim(ConstPrim::Num(n))),
                    _ => None,
                },
                _ => None,
            }
        }
        Expression::StaticMemberExpression(me) => {
            let obj = eval_const_expr(&me.object, env, shadowed)?;
            let prop = me.property.name.as_str();
            match obj {
                ConstValue::Obj(map) => map.get(prop).cloned(),
                ConstValue::Arr(arr) if prop == "length" => {
                    Some(ConstValue::Prim(ConstPrim::Num(arr.len() as f64)))
                }
                _ => None,
            }
        }
        Expression::ObjectExpression(obj) => {
            let mut props = FxHashMap::default();
            for p in &obj.properties {
                match p {
                    ObjectPropertyKind::ObjectProperty(op) => {
                        let key = match &op.key {
                            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
                            PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                            _ => return None,
                        };
                        let val = eval_const_expr(&op.value, env, shadowed)?;
                        props.insert(key, val);
                    }
                    ObjectPropertyKind::SpreadProperty(sp) => {
                        let ConstValue::Obj(spread_map) = eval_const_expr(&sp.argument, env, shadowed)? else {
                            return None;
                        };
                        props.extend(spread_map);
                    }
                    ObjectPropertyKind::MethodProperty(_) => return None,
                }
            }
            Some(ConstValue::Obj(props))
        }
        Expression::ArrayExpression(arr) => {
            let mut items = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                let ArrayExpressionElement::SpreadElement(_) = el else {
                    if let Some(e) = el.as_expression() {
                        items.push(eval_const_expr(e, env, shadowed)?);
                        continue;
                    }
                    return None;
                };
                return None;
            }
            Some(ConstValue::Arr(items))
        }
        _ => None,
    }
}

struct Folder<'a> {
    source: &'a str,
    env: &'a FxHashMap<String, ConstValue>,
    shadowed: FxHashSet<String>,
    edits: Vec<TextEdit>,
    sites: usize,
    uid: usize,
}

impl<'a> Visit<'a> for Folder<'a> {
    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        if let Some(ConstValue::Prim(p)) = eval_const_expr(&it.test, self.env, &self.shadowed) {
            let repl = if p.is_truthy() {
                let s = it.consequent.span();
                self.source[s.start as usize..s.end as usize].to_string()
            } else if let Some(alt) = &it.alternate {
                let s = alt.span();
                self.source[s.start as usize..s.end as usize].to_string()
            } else {
                String::new()
            };
            self.edits.push(TextEdit::new(it.span.start as usize, it.span.end as usize, repl));
            self.sites += 1;
            return;
        }
        walk::walk_if_statement(self, it);
    }

    fn visit_conditional_expression(&mut self, it: &ConditionalExpression<'a>) {
        if let Some(ConstValue::Prim(p)) = eval_const_expr(&it.test, self.env, &self.shadowed) {
            let live = if p.is_truthy() { &it.consequent } else { &it.alternate };
            let s = live.span();
            self.edits.push(TextEdit::new(
                it.span.start as usize,
                it.span.end as usize,
                format!("({})", &self.source[s.start as usize..s.end as usize]),
            ));
            self.sites += 1;
            return;
        }
        walk::walk_conditional_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // Static `.includes(x)` unrolling for <= 8 primitive items!
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&it.callee) {
            if me.property.name.as_str() == "includes" && it.arguments.len() == 1 {
                if let Some(ConstValue::Arr(items)) = eval_const_expr(&me.object, self.env, &self.shadowed) {
                    if !items.is_empty() && items.len() <= 8 {
                        let prims: Option<Vec<String>> = items
                            .iter()
                            .map(|v| match v {
                                ConstValue::Prim(p) => Some(p.to_js_literal()),
                                _ => None,
                            })
                            .collect();
                        if let Some(lits) = prims {
                            let arg_span = it.arguments[0].span();
                            let arg_src = &self.source[arg_span.start as usize..arg_span.end as usize];
                            let v = format!("__ak_m{}", self.uid);
                            self.uid += 1;
                            let checks: Vec<String> = lits.into_iter().map(|l| format!("{v} === {l}")).collect();
                            self.edits.push(TextEdit::new(
                                it.span.start as usize,
                                it.span.end as usize,
                                format!("((({v}) => {})({arg_src}))", checks.join(" || ")),
                            ));
                            self.sites += 1;
                            return;
                        }
                    }
                }
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if let Some(obj) = eval_const_expr(&it.object, self.env, &self.shadowed) {
            let prop = it.property.name.as_str();
            let folded = match obj {
                ConstValue::Obj(map) => match map.get(prop) {
                    Some(ConstValue::Prim(p)) => Some(p.to_js_literal()),
                    _ => None,
                },
                ConstValue::Arr(arr) if prop == "length" => {
                    Some(ConstPrim::Num(arr.len() as f64).to_js_literal())
                }
                _ => None,
            };
            if let Some(lit) = folded {
                self.edits.push(TextEdit::new(it.span.start as usize, it.span.end as usize, lit));
                self.sites += 1;
                return;
            }
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let prev = self.shadowed.clone();
        for p in &func.params.items {
            if let BindingPattern::BindingIdentifier(id) = &p.pattern {
                self.shadowed.insert(id.name.as_str().to_string());
            }
        }
        walk::walk_function(self, func, flags);
        self.shadowed = prev;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let prev = self.shadowed.clone();
        for p in &arrow.params.items {
            if let BindingPattern::BindingIdentifier(id) = &p.pattern {
                self.shadowed.insert(id.name.as_str().to_string());
            }
        }
        walk::walk_arrow_function_expression(self, arrow);
        self.shadowed = prev;
    }
}
