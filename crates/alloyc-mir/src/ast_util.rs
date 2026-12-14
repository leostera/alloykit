use crate::ScopeStack;
use oxc_ast::ast::{
    BindingPattern, Expression, ObjectPropertyKind, Program, PropertyKey, Statement, UnaryOperator,
};
use rustc_hash::FxHashSet;

/// Compute the safe byte offset for inserting module-scoped hoisted declarations:
/// immediately after all directive prologues (`"use strict"`, `"use client"`, etc.)
/// and all *leading* static `import` declarations — stopping at the first non-import
/// executable statement so mid-file `import` declarations (e.g. from bundled external
/// modules) never push hoisted `const` declarations past top-level initializers into TDZ.
pub fn compute_hoist_insert_pos(program: &Program<'_>) -> usize {
    let mut pos = 0usize;
    if let Some(hb) = &program.hashbang {
        pos = pos.max(hb.span.end as usize);
    }
    for dir in &program.directives {
        pos = pos.max(dir.span.end as usize);
    }
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                pos = pos.max(imp.span.end as usize);
            }
            Statement::ExpressionStatement(es)
                if matches!(unwrap_parens(&es.expression), Expression::StringLiteral(_)) =>
            {
                pos = pos.max(es.span.end as usize);
            }
            _ => break,
        }
    }
    pos
}

/// Strip any number of enclosing parenthesized expressions.
#[inline]
pub fn unwrap_parens<'b, 'a>(mut expr: &'b Expression<'a>) -> &'b Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

/// Strip enclosing parentheses and TypeScript assertion wrappers (`as`, `satisfies`, `!`).
#[inline]
pub fn unwrap_parens_and_ts<'b, 'a>(mut expr: &'b Expression<'a>) -> &'b Expression<'a> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(a) => expr = &a.expression,
            Expression::TSSatisfiesExpression(s) => expr = &s.expression,
            Expression::TSNonNullExpression(n) => expr = &n.expression,
            _ => return expr,
        }
    }
}

/// Push all bound identifier names in a `BindingPattern` onto a `ScopeStack`.
pub fn push_binding_names<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                push_binding_names(&prop.value, scope);
            }
            if let Some(rest) = &obj.rest {
                push_binding_names(&rest.argument, scope);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    push_binding_names(bp, scope);
                }
            }
            if let Some(rest) = &arr.rest {
                push_binding_names(&rest.argument, scope);
            }
        }
        BindingPattern::AssignmentPattern(assign) => push_binding_names(&assign.left, scope),
    }
}

/// Push bound identifier names matching `predicate` onto a `ScopeStack`.
pub fn push_binding_names_filtered<'a, F: Fn(&str) -> bool>(
    pat: &BindingPattern<'a>,
    scope: &mut ScopeStack<'a>,
    predicate: &F,
) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            scope.push_if(id.name.as_str(), predicate);
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                push_binding_names_filtered(&prop.value, scope, predicate);
            }
            if let Some(rest) = &obj.rest {
                push_binding_names_filtered(&rest.argument, scope, predicate);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    push_binding_names_filtered(bp, scope, predicate);
                }
            }
            if let Some(rest) = &arr.rest {
                push_binding_names_filtered(&rest.argument, scope, predicate);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            push_binding_names_filtered(&assign.left, scope, predicate);
        }
    }
}

/// Push all top-level lexical/function/class declaration names in a statement list.
pub fn push_stmt_decl_names<'a>(stmts: &[Statement<'a>], scope: &mut ScopeStack<'a>) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    push_binding_names(&d.id, scope);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    scope.push(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push(id.name.as_str());
                }
            }
            _ => {}
        }
    }
}

/// Push declaration names matching `predicate` from a single statement.
pub fn push_one_stmt_decl_names_filtered<'a, F: Fn(&str) -> bool>(
    stmt: &Statement<'a>,
    scope: &mut ScopeStack<'a>,
    predicate: &F,
) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                push_binding_names_filtered(&d.id, scope, predicate);
            }
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                scope.push_if(id.name.as_str(), predicate);
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                scope.push_if(id.name.as_str(), predicate);
            }
        }
        _ => {}
    }
}

/// Push declaration names matching `predicate` in a statement list.
pub fn push_stmt_decl_names_filtered<'a, F: Fn(&str) -> bool>(
    stmts: &[Statement<'a>],
    scope: &mut ScopeStack<'a>,
    predicate: &F,
) {
    for stmt in stmts {
        push_one_stmt_decl_names_filtered(stmt, scope, predicate);
    }
}

/// Extract a compile-time static string from a string literal or expression-free template literal.
pub fn get_static_string(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            t.quasis[0]
                .value
                .cooked
                .as_ref()
                .and_then(|c| c.as_str())
                .map(str::to_string)
        }
        _ => None,
    }
}

/// Extract a static non-negative integer index from a numeric literal (`0`, `1`, `2`, ...).
pub fn get_static_uint_index(expr: &Expression<'_>) -> Option<usize> {
    let Expression::NumericLiteral(n) = unwrap_parens(expr) else {
        return None;
    };
    if n.value.is_finite()
        && n.value >= 0.0
        && n.value.fract() == 0.0
        && n.value <= (usize::MAX as f64)
        && n.value <= 9_007_199_254_740_991.0
    {
        Some(n.value as usize)
    } else {
        None
    }
}

fn f64_to_json_number(v: f64) -> Option<serde_json::Value> {
    if !v.is_finite() {
        return None;
    }
    if v == 0.0 {
        return Some(serde_json::Value::Number(serde_json::Number::from(0)));
    }
    if v.fract() == 0.0 && v >= (i64::MIN as f64) && v <= (i64::MAX as f64) {
        return Some(serde_json::Value::Number(serde_json::Number::from(
            v as i64,
        )));
    }
    serde_json::Number::from_f64(v).map(serde_json::Value::Number)
}

/// Evaluate a pure compile-time JSON literal expression (`{ ok: true, count: 42 }`, `[1, "a"]`, etc.)
/// into a `serde_json::Value` so callers can pre-serialize it at compile time with zero runtime
/// `JSON.stringify` or object allocation. Returns `None` on any dynamic or non-JSON syntax.
pub fn try_eval_static_json(expr: &Expression<'_>) -> Option<serde_json::Value> {
    match unwrap_parens(expr) {
        Expression::NullLiteral(_) => Some(serde_json::Value::Null),
        Expression::BooleanLiteral(b) => Some(serde_json::Value::Bool(b.value)),
        Expression::StringLiteral(s) => Some(serde_json::Value::String(s.value.as_str()?.to_string())),
        Expression::NumericLiteral(n) => f64_to_json_number(n.value),
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::UnaryNegation => {
                let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) else {
                    return None;
                };
                f64_to_json_number(-n.value)
            }
            UnaryOperator::UnaryPlus => {
                let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) else {
                    return None;
                };
                f64_to_json_number(n.value)
            }
            _ => None,
        },
        Expression::ArrayExpression(arr) => {
            let mut out = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                let e = el.as_expression()?;
                out.push(try_eval_static_json(e)?);
            }
            Some(serde_json::Value::Array(out))
        }
        Expression::ObjectExpression(obj) => {
            let mut map = serde_json::Map::with_capacity(obj.properties.len());
            let mut seen = FxHashSet::default();
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                if p.shorthand {
                    return None;
                }
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
                    PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                    _ => return None,
                };
                if key == "__proto__" || !seen.insert(key.clone()) {
                    return None;
                }
                let val = try_eval_static_json(&p.value)?;
                map.insert(key, val);
            }
            Some(serde_json::Value::Object(map))
        }
        _ => None,
    }
}
