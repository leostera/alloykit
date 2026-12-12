use alloyc_air::schema::{ObjectFieldIr, SchemaIr};
use oxc_ast::ast::{
    ArrowFunctionBody, BindingPattern, CallExpression, Expression, ObjectPropertyKind, Program,
    PropertyKey, Statement, UnaryOperator,
};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

fn unwrap_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn eval_num(expr: &Expression<'_>) -> Option<f64> {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => Some(n.value),
        Expression::UnaryExpression(u) => {
            let v = eval_num(&u.argument)?;
            match u.operator {
                UnaryOperator::UnaryNegation => Some(-v),
                UnaryOperator::UnaryPlus => Some(v),
                _ => None,
            }
        }
        _ => None,
    }
}

fn eval_str(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(str::to_string),
        _ => None,
    }
}

fn eval_literal(expr: &Expression<'_>) -> Option<serde_json::Value> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s
            .value
            .as_str()
            .map(|v| serde_json::Value::String(v.to_string())),
        Expression::NumericLiteral(n) => {
            serde_json::Number::from_f64(n.value).map(serde_json::Value::Number)
        }
        Expression::UnaryExpression(_) => eval_num(expr)
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number),
        Expression::BooleanLiteral(b) => Some(serde_json::Value::Bool(b.value)),
        Expression::NullLiteral(_) => Some(serde_json::Value::Null),
        _ => None,
    }
}

fn prop_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StringLiteral(s) => s.value.as_str().map(str::to_string),
        PropertyKey::NumericLiteral(n) => Some(n.value.to_string()),
        _ => None,
    }
}

/// Detect verified Zod namespace objects (`z`, minified `l`, etc.) and verified direct Zod
/// constructor functions (when bundlers tree-shake `import { z } from "zod"` or `zod/v4-mini`).
pub struct StaticZodEnv {
    pub namespaces: FxHashSet<String>,
    /// Direct top-level factory identifier -> canonical Zod method name (e.g. `object`, `string`)
    pub direct_factories: FxHashMap<String, &'static str>,
}

impl StaticZodEnv {
    pub fn detect(
        program: &Program<'_>,
        source: &str,
        extra_namespaces: &FxHashSet<String>,
        provenance: Option<&alloyc_adapter::ProvenanceIndex>,
    ) -> Self {
        let mut namespaces = extra_namespaces.clone();
        let mut direct_factories: FxHashMap<String, &'static str> = FxHashMap::default();
        let mut zod_decls: FxHashSet<String> = FxHashSet::default();

        for stmt in &program.body {
            let sp = stmt.span();
            let text = &source[sp.start as usize..sp.end as usize];
            let is_zod_pkg = provenance.is_some_and(|p| p.pkg_at(sp.start as usize) == "zod");
            let looks_zod = is_zod_pkg
                || text.contains("$Zod")
                || text.contains("ZodObject")
                || text.contains("ZodString")
                || text.contains("_zod");

            if looks_zod {
                // Namespace object literal / __export(ns, { string: () => ..., object: () => ... })
                if text.contains("string") && text.contains("object") && text.contains("number") {
                    collect_stmt_var_names(stmt, &mut namespaces);
                }
                if let Statement::ExpressionStatement(es) = stmt {
                    if let Expression::CallExpression(call) = unwrap_parens(&es.expression) {
                        if call.arguments.len() == 2 {
                            if let (
                                Some(Expression::Identifier(ns_id)),
                                Some(Expression::ObjectExpression(obj)),
                            ) = (
                                call.arguments[0].as_expression().map(unwrap_parens),
                                call.arguments[1].as_expression().map(unwrap_parens),
                            ) {
                                let mut has_str = false;
                                let mut has_obj = false;
                                for p in &obj.properties {
                                    if let ObjectPropertyKind::ObjectProperty(op) = p {
                                        if let Some(k) = prop_key_name(&op.key) {
                                            if k == "string" {
                                                has_str = true;
                                            } else if k == "object" {
                                                has_obj = true;
                                            }
                                        }
                                    }
                                }
                                if has_str && has_obj {
                                    namespaces.insert(ns_id.name.as_str().to_string());
                                    // Map exported getters `{ string: () => fnName }` to direct factories!
                                    for p in &obj.properties {
                                        if let ObjectPropertyKind::ObjectProperty(op) = p {
                                            if let Some(k) = prop_key_name(&op.key) {
                                                if let Some(canon) = canonical_zod_ctor(&k) {
                                                    if let Some(fn_name) =
                                                        extract_getter_ident(&op.value)
                                                    {
                                                        direct_factories.insert(fn_name, canon);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                collect_stmt_var_names(stmt, &mut zod_decls);
            }
        }

        // Propagate simple namespace aliases (`var z = z_exports;` or `const z = Object.freeze({ ... })`)
        for _ in 0..3 {
            let prev = namespaces.len();
            for stmt in &program.body {
                if let Statement::VariableDeclaration(vd) = stmt {
                    for d in &vd.declarations {
                        let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init)
                        else {
                            continue;
                        };
                        match unwrap_parens(init) {
                            Expression::Identifier(rhs) => {
                                if namespaces.contains(rhs.name.as_str()) {
                                    namespaces.insert(lhs.name.as_str().to_string());
                                }
                            }
                            Expression::ObjectExpression(obj) => {
                                let mut has_str = false;
                                let mut has_obj = false;
                                let mut zod_member = false;
                                for p in &obj.properties {
                                    if let ObjectPropertyKind::ObjectProperty(op) = p {
                                        if let Some(k) = prop_key_name(&op.key) {
                                            if k == "string" {
                                                has_str = true;
                                            } else if k == "object" {
                                                has_obj = true;
                                            }
                                            if let Expression::Identifier(vid) =
                                                unwrap_parens(&op.value)
                                            {
                                                if zod_decls.contains(vid.name.as_str()) {
                                                    zod_member = true;
                                                }
                                            }
                                        }
                                    }
                                }
                                if has_str && has_obj && zod_member {
                                    namespaces.insert(lhs.name.as_str().to_string());
                                    for p in &obj.properties {
                                        if let ObjectPropertyKind::ObjectProperty(op) = p {
                                            if let Some(k) = prop_key_name(&op.key) {
                                                if let Some(canon) = canonical_zod_ctor(&k) {
                                                    if let Expression::Identifier(vid) =
                                                        unwrap_parens(&op.value)
                                                    {
                                                        direct_factories.insert(
                                                            vid.name.as_str().to_string(),
                                                            canon,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if namespaces.len() == prev {
                break;
            }
        }

        Self {
            namespaces,
            direct_factories,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.namespaces.is_empty() && self.direct_factories.is_empty()
    }
}

fn canonical_zod_ctor(name: &str) -> Option<&'static str> {
    match name {
        "string" => Some("string"),
        "number" => Some("number"),
        "int" => Some("int"),
        "boolean" => Some("boolean"),
        "null" => Some("null"),
        "enum" => Some("enum"),
        "literal" => Some("literal"),
        "array" => Some("array"),
        "tuple" => Some("tuple"),
        "object" => Some("object"),
        "strictObject" => Some("strictObject"),
        "union" => Some("union"),
        "record" => Some("record"),
        "optional" => Some("optional"),
        "nullable" => Some("nullable"),
        _ => None,
    }
}

fn extract_getter_ident(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::Identifier(id) => Some(id.name.as_str().to_string()),
        Expression::ArrowFunctionExpression(arrow) if arrow.params.items.is_empty() => {
            if let Some(expr) = arrow.body.as_expression() {
                if let Expression::Identifier(id) = unwrap_parens(expr) {
                    return Some(id.name.as_str().to_string());
                }
            } else if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body {
                if fb.statements.len() == 1 {
                    if let Statement::ReturnStatement(ret) = &fb.statements[0] {
                        if let Some(Expression::Identifier(id)) =
                            ret.argument.as_ref().map(unwrap_parens)
                        {
                            return Some(id.name.as_str().to_string());
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn collect_stmt_var_names(stmt: &Statement<'_>, out: &mut FxHashSet<String>) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id {
                    out.insert(id.name.as_str().to_string());
                }
            }
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
}

/// Pure-Rust static Zod AST extractor. Returns `Some(SchemaIr)` ONLY when the expression is a
/// 100% statically known Zod schema with identical semantics to QuickJS inspection; otherwise
/// returns `None` so the caller seamlessly falls back to QuickJS.
pub fn try_extract_zod_expr(
    expr: &Expression<'_>,
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
) -> Option<SchemaIr> {
    let expr = unwrap_parens(expr);
    if let Expression::Identifier(id) = expr {
        return resolved.get(id.name.as_str()).cloned();
    }
    let Expression::CallExpression(call) = expr else {
        return None;
    };

    // Case 1: Direct factory call `z_string(...)` / `object(...)`
    if let Expression::Identifier(fn_id) = unwrap_parens(&call.callee) {
        if let Some(&ctor) = env.direct_factories.get(fn_id.name.as_str()) {
            return extract_zod_ctor(ctor, call, env, resolved);
        }
        return None;
    }

    // Case 2: Namespace constructor `z.object(...)` OR chained modifier `base.min(1)`
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    let method = me.property.name.as_str();

    // 2a: Verified Zod namespace call `z.<ctor>(...)`
    if let Expression::Identifier(obj_id) = unwrap_parens(&me.object) {
        if env.namespaces.contains(obj_id.name.as_str()) {
            return extract_zod_ctor(method, call, env, resolved);
        }
    }

    // 2b: Chained modifier on an already-extractable Zod schema `<base>.<modifier>(...)`
    let base = try_extract_zod_expr(&me.object, env, resolved)?;
    apply_zod_modifier(base, method, call)
}

fn extract_zod_ctor(
    ctor: &str,
    call: &CallExpression<'_>,
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
) -> Option<SchemaIr> {
    match ctor {
        "string" if call.arguments.is_empty() => Some(SchemaIr::String {
            min: None,
            max: None,
            email: false,
            url: false,
            uuid: false,
            trim: false,
            to_lower: false,
            to_upper: false,
            regex: None,
        }),
        "number" if call.arguments.is_empty() => Some(SchemaIr::Number {
            int: false,
            min: None,
            max: None,
        }),
        "int" if call.arguments.is_empty() => Some(SchemaIr::Number {
            int: true,
            min: Some(-9007199254740991.0),
            max: Some(9007199254740991.0),
        }),
        "boolean" if call.arguments.is_empty() => Some(SchemaIr::Boolean),
        "null" if call.arguments.is_empty() => Some(SchemaIr::Null),
        "literal" if call.arguments.len() == 1 => {
            let arg = call.arguments[0].as_expression()?;
            Some(SchemaIr::Literal {
                value: eval_literal(arg)?,
            })
        }
        "enum" if call.arguments.len() == 1 => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            let mut values = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                values.push(eval_str(el.as_expression()?)?);
            }
            Some(SchemaIr::Enum { values })
        }
        "array" if call.arguments.len() == 1 => {
            let el = try_extract_zod_expr(call.arguments[0].as_expression()?, env, resolved)?;
            Some(SchemaIr::Array {
                element: Box::new(el),
            })
        }
        "tuple" if call.arguments.len() == 1 => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            let mut items = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                items.push(try_extract_zod_expr(el.as_expression()?, env, resolved)?);
            }
            Some(SchemaIr::Tuple { items })
        }
        "object" | "strictObject" if call.arguments.len() == 1 => {
            let Expression::ObjectExpression(obj) =
                unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            let mut fields = Vec::with_capacity(obj.properties.len());
            for p in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(op) = p else {
                    return None;
                };
                let key = prop_key_name(&op.key)?;
                let schema = try_extract_zod_expr(&op.value, env, resolved)?;
                fields.push(ObjectFieldIr { key, schema });
            }
            Some(SchemaIr::Object {
                fields,
                strict: ctor == "strictObject",
            })
        }
        "union" if call.arguments.len() == 1 => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            if arr.elements.is_empty() {
                return None;
            }
            let mut options = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                options.push(try_extract_zod_expr(el.as_expression()?, env, resolved)?);
            }
            Some(SchemaIr::Union { options })
        }
        "record" if call.arguments.len() == 1 || call.arguments.len() == 2 => {
            let val_arg = if call.arguments.len() == 1 {
                call.arguments[0].as_expression()?
            } else {
                // Only support string key records (matches QuickJS inspector)
                let key_ir =
                    try_extract_zod_expr(call.arguments[0].as_expression()?, env, resolved)?;
                let SchemaIr::String {
                    min: None,
                    max: None,
                    email: false,
                    url: false,
                    uuid: false,
                    trim: false,
                    to_lower: false,
                    to_upper: false,
                    regex: None,
                } = key_ir
                else {
                    return None;
                };
                call.arguments[1].as_expression()?
            };
            let value = try_extract_zod_expr(val_arg, env, resolved)?;
            Some(SchemaIr::Record {
                value: Box::new(value),
            })
        }
        "optional" if call.arguments.len() == 1 => {
            let inner = try_extract_zod_expr(call.arguments[0].as_expression()?, env, resolved)?;
            Some(SchemaIr::Optional {
                inner: Box::new(inner),
            })
        }
        "nullable" if call.arguments.len() == 1 => {
            let inner = try_extract_zod_expr(call.arguments[0].as_expression()?, env, resolved)?;
            Some(SchemaIr::Nullable {
                inner: Box::new(inner),
            })
        }
        _ => None,
    }
}

fn apply_zod_modifier(
    base: SchemaIr,
    method: &str,
    call: &CallExpression<'_>,
) -> Option<SchemaIr> {
    match method {
        "optional" if call.arguments.is_empty() => Some(SchemaIr::Optional {
            inner: Box::new(base),
        }),
        "nullable" if call.arguments.is_empty() => Some(SchemaIr::Nullable {
            inner: Box::new(base),
        }),
        "nullish" if call.arguments.is_empty() => Some(SchemaIr::Optional {
            inner: Box::new(SchemaIr::Nullable {
                inner: Box::new(base),
            }),
        }),
        "default" if call.arguments.len() == 1 => {
            let default_value = eval_literal(call.arguments[0].as_expression()?)?;
            Some(SchemaIr::Default {
                inner: Box::new(base),
                default_value,
            })
        }
        "strict" if call.arguments.is_empty() => match base {
            SchemaIr::Object { fields, .. } => Some(SchemaIr::Object {
                fields,
                strict: true,
            }),
            _ => None,
        },
        "min" if call.arguments.len() == 1 => {
            let v = eval_num(call.arguments[0].as_expression()?)?;
            match base {
                SchemaIr::String {
                    mut min,
                    max,
                    email,
                    url,
                    uuid,
                    trim,
                    to_lower,
                    to_upper,
                    regex,
                } => {
                    if v < 0.0 || v.fract() != 0.0 {
                        return None;
                    }
                    let u = v as usize;
                    min = Some(min.map_or(u, |m| m.max(u)));
                    Some(SchemaIr::String {
                        min,
                        max,
                        email,
                        url,
                        uuid,
                        trim,
                        to_lower,
                        to_upper,
                        regex,
                    })
                }
                SchemaIr::Number { int, mut min, max } => {
                    min = Some(min.map_or(v, |m| m.max(v)));
                    Some(SchemaIr::Number { int, min, max })
                }
                _ => None,
            }
        }
        "max" if call.arguments.len() == 1 => {
            let v = eval_num(call.arguments[0].as_expression()?)?;
            match base {
                SchemaIr::String {
                    min,
                    mut max,
                    email,
                    url,
                    uuid,
                    trim,
                    to_lower,
                    to_upper,
                    regex,
                } => {
                    if v < 0.0 || v.fract() != 0.0 {
                        return None;
                    }
                    let u = v as usize;
                    max = Some(max.map_or(u, |m| m.min(u)));
                    Some(SchemaIr::String {
                        min,
                        max,
                        email,
                        url,
                        uuid,
                        trim,
                        to_lower,
                        to_upper,
                        regex,
                    })
                }
                SchemaIr::Number { int, min, mut max } => {
                    max = Some(max.map_or(v, |m| m.min(v)));
                    Some(SchemaIr::Number { int, min, max })
                }
                _ => None,
            }
        }
        "email" if call.arguments.is_empty() => match base {
            SchemaIr::String {
                min,
                max,
                url,
                uuid,
                trim,
                to_lower,
                to_upper,
                regex,
                ..
            } => Some(SchemaIr::String {
                min,
                max,
                email: true,
                url,
                uuid,
                trim,
                to_lower,
                to_upper,
                regex,
            }),
            _ => None,
        },
        "url" if call.arguments.is_empty() => match base {
            SchemaIr::String {
                min,
                max,
                email,
                uuid,
                trim,
                to_lower,
                to_upper,
                regex,
                ..
            } => Some(SchemaIr::String {
                min,
                max,
                email,
                url: true,
                uuid,
                trim,
                to_lower,
                to_upper,
                regex,
            }),
            _ => None,
        },
        "uuid" if call.arguments.is_empty() => match base {
            SchemaIr::String {
                min,
                max,
                email,
                url,
                trim,
                to_lower,
                to_upper,
                regex,
                ..
            } => Some(SchemaIr::String {
                min,
                max,
                email,
                url,
                uuid: true,
                trim,
                to_lower,
                to_upper,
                regex,
            }),
            _ => None,
        },
        "trim" if call.arguments.is_empty() => match base {
            SchemaIr::String {
                min,
                max,
                email,
                url,
                uuid,
                to_lower,
                to_upper,
                regex,
                ..
            } => Some(SchemaIr::String {
                min,
                max,
                email,
                url,
                uuid,
                trim: true,
                to_lower,
                to_upper,
                regex,
            }),
            _ => None,
        },
        "toLowerCase" if call.arguments.is_empty() => match base {
            SchemaIr::String {
                min,
                max,
                email,
                url,
                uuid,
                trim,
                to_upper,
                regex,
                ..
            } => Some(SchemaIr::String {
                min,
                max,
                email,
                url,
                uuid,
                trim,
                to_lower: true,
                to_upper,
                regex,
            }),
            _ => None,
        },
        "toUpperCase" if call.arguments.is_empty() => match base {
            SchemaIr::String {
                min,
                max,
                email,
                url,
                uuid,
                trim,
                to_lower,
                regex,
                ..
            } => Some(SchemaIr::String {
                min,
                max,
                email,
                url,
                uuid,
                trim,
                to_lower,
                to_upper: true,
                regex,
            }),
            _ => None,
        },
        "regex" if call.arguments.len() == 1 => match base {
            SchemaIr::String {
                min,
                max,
                email,
                url,
                uuid,
                trim,
                to_lower,
                to_upper,
                regex: None,
            } => {
                if let Expression::RegExpLiteral(re) =
                    unwrap_parens(call.arguments[0].as_expression()?)
                {
                    if re.regex.flags.is_empty() {
                        return Some(SchemaIr::String {
                            min,
                            max,
                            email,
                            url,
                            uuid,
                            trim,
                            to_lower,
                            to_upper,
                            regex: Some(re.regex.pattern.text.as_str().to_string()),
                        });
                    }
                }
                None
            }
            _ => None,
        },
        "int" if call.arguments.is_empty() => match base {
            SchemaIr::Number { min, max, .. } => Some(SchemaIr::Number {
                int: true,
                min,
                max,
            }),
            _ => None,
        },
        _ => None,
    }
}
