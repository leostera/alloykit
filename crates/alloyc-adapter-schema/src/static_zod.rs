use crate::ir::{MultipleOfMode, ObjectFieldIr, ObjectMode, SchemaIr, SpecialLiteral, StringStep};
use alloyc_mir::unwrap_parens;
use oxc_ast::ast::{
    ArrowFunctionBody, BinaryOperator, BindingPattern, CallExpression, Expression,
    ObjectPropertyKind, Program, PropertyKey, Statement, UnaryOperator,
};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

fn eval_num_inner(expr: &Expression<'_>, const_numbers: Option<&FxHashMap<String, f64>>) -> Option<f64> {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => Some(n.value),
        Expression::Identifier(id) => const_numbers.and_then(|m| m.get(id.name.as_str()).copied()),
        Expression::UnaryExpression(u) => {
            let v = eval_num_inner(&u.argument, const_numbers)?;
            match u.operator {
                UnaryOperator::UnaryNegation => Some(-v),
                UnaryOperator::UnaryPlus => Some(v),
                _ => None,
            }
        }
        Expression::BinaryExpression(b) => {
            let l = eval_num_inner(&b.left, const_numbers)?;
            let r = eval_num_inner(&b.right, const_numbers)?;
            let res = match b.operator {
                BinaryOperator::Addition => l + r,
                BinaryOperator::Subtraction => l - r,
                BinaryOperator::Multiplication => l * r,
                BinaryOperator::Division if r != 0.0 => l / r,
                BinaryOperator::Exponential => l.powf(r),
                _ => return None,
            };
            if res.is_finite() { Some(res) } else { None }
        }
        _ => None,
    }
}

fn eval_num_with_env(expr: &Expression<'_>, env: &StaticZodEnv) -> Option<f64> {
    eval_num_inner(expr, Some(&env.const_numbers))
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

fn eval_str_with_env(expr: &Expression<'_>, env: &StaticZodEnv) -> Option<String> {
    if let Some(s) = eval_str(expr) {
        return Some(s);
    }
    if let Expression::Identifier(id) = unwrap_parens(expr) {
        return env.const_strings.get(id.name.as_str()).cloned();
    }
    None
}

fn eval_special_literal(expr: &Expression<'_>) -> Option<SpecialLiteral> {
    match unwrap_parens(expr) {
        Expression::Identifier(id) if id.name.as_str() == "Infinity" => Some(SpecialLiteral::PosInf),
        Expression::UnaryExpression(u) => match u.operator {
            oxc_ast::ast::UnaryOperator::UnaryNegation => match eval_special_literal(&u.argument) {
                Some(SpecialLiteral::PosInf) => Some(SpecialLiteral::NegInf),
                Some(SpecialLiteral::NegInf) => Some(SpecialLiteral::PosInf),
                None => None,
            },
            oxc_ast::ast::UnaryOperator::UnaryPlus => eval_special_literal(&u.argument),
            _ => None,
        },
        Expression::StaticMemberExpression(me)
            if matches!(unwrap_parens(&me.object), Expression::Identifier(id) if id.name.as_str() == "Number") =>
        {
            match me.property.name.as_str() {
                "POSITIVE_INFINITY" => Some(SpecialLiteral::PosInf),
                "NEGATIVE_INFINITY" => Some(SpecialLiteral::NegInf),
                _ => None,
            }
        }
        _ => None,
    }
}

fn eval_literal_with_env(
    expr: &Expression<'_>,
    env: Option<&StaticZodEnv>,
) -> Option<serde_json::Value> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s
            .value
            .as_str()
            .map(|v| serde_json::Value::String(v.to_string())),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(|v| serde_json::Value::String(v.to_string())),
        Expression::Identifier(id) => {
            let env = env?;
            if let Some(s) = env.const_strings.get(id.name.as_str()) {
                return Some(serde_json::Value::String(s.clone()));
            }
            if let Some(&n) = env.const_numbers.get(id.name.as_str()) {
                return serde_json::Number::from_f64(n).map(serde_json::Value::Number);
            }
            None
        }
        Expression::NumericLiteral(n) => {
            serde_json::Number::from_f64(n.value).map(serde_json::Value::Number)
        }
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) {
                return Some(serde_json::Value::Bool(n.value == 0.0));
            }
            None
        }
        Expression::UnaryExpression(_) | Expression::BinaryExpression(_) => {
            eval_num_inner(expr, env.map(|e| &e.const_numbers))
                .and_then(serde_json::Number::from_f64)
                .map(serde_json::Value::Number)
        }
        Expression::BooleanLiteral(b) => Some(serde_json::Value::Bool(b.value)),
        Expression::NullLiteral(_) => Some(serde_json::Value::Null),
        _ => None,
    }
}

fn eval_json_const_with_env(
    expr: &Expression<'_>,
    env: &StaticZodEnv,
) -> Option<serde_json::Value> {
    let u = unwrap_parens(expr);
    if let Some(v) = eval_literal_with_env(u, Some(env)) {
        return Some(v);
    }
    match u {
        Expression::ArrayExpression(arr) => {
            let mut out = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                out.push(eval_json_const_with_env(el.as_expression()?, env)?);
            }
            Some(serde_json::Value::Array(out))
        }
        Expression::ObjectExpression(obj) => {
            let mut map = serde_json::Map::with_capacity(obj.properties.len());
            for p in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(op) = p else {
                    return None;
                };
                let k = prop_key_name(&op.key)?;
                map.insert(k, eval_json_const_with_env(&op.value, env)?);
            }
            Some(serde_json::Value::Object(map))
        }
        Expression::CallExpression(call)
            if call.arguments.len() == 1
                && matches!(
                    unwrap_parens(&call.callee),
                    Expression::StaticMemberExpression(me)
                        if me.property.name.as_str() == "freeze"
                        && matches!(unwrap_parens(&me.object), Expression::Identifier(id) if id.name.as_str() == "Object")
                ) =>
        {
            eval_json_const_with_env(call.arguments[0].as_expression()?, env)
        }
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => {
            let body = extract_thunk_body(u)?;
            eval_json_const_with_env(body, env)
        }
        _ => None,
    }
}

fn eval_bool(expr: &Expression<'_>) -> Option<bool> {
    match unwrap_parens(expr) {
        Expression::BooleanLiteral(b) => Some(b.value),
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) {
                return Some(n.value == 0.0);
            }
            None
        }
        _ => None,
    }
}

fn eval_key_mask(expr: &Expression<'_>) -> Option<FxHashSet<String>> {
    let Expression::ObjectExpression(obj) = unwrap_parens(expr) else {
        return None;
    };
    let mut keys = FxHashSet::default();
    for p in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = p else {
            return None;
        };
        let k = prop_key_name(&op.key)?;
        if eval_bool(&op.value)? {
            keys.insert(k);
        }
    }
    Some(keys)
}

fn prop_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => {
            s.value.as_str().map(str::to_string)
        }
        PropertyKey::NumericLiteral(n) => Some(n.value.to_string()),
        _ => None,
    }
}

fn is_static_zod_msg_arg(expr: &Expression<'_>) -> bool {
    let u = unwrap_parens(expr);
    if eval_str(u).is_some() {
        return true;
    }
    if let Expression::ObjectExpression(obj) = u {
        if obj.properties.is_empty() {
            return true;
        }
        return obj.properties.iter().all(|p| {
            let ObjectPropertyKind::ObjectProperty(prop) = p else {
                return false;
            };
            let Some(k) = prop_key_name(&prop.key) else {
                return false;
            };
            matches!(k.as_str(), "message" | "error") && eval_str(&prop.value).is_some()
        });
    }
    false
}

fn eval_regex_expr(expr: &Expression<'_>) -> Option<(String, String)> {
    match unwrap_parens(expr) {
        Expression::RegExpLiteral(re) => Some((
            re.regex.pattern.text.as_str().to_string(),
            re.regex.flags.to_string(),
        )),
        Expression::NewExpression(ne) => {
            let Expression::Identifier(id) = unwrap_parens(&ne.callee) else {
                return None;
            };
            if id.name.as_str() != "RegExp" || !(1..=2).contains(&ne.arguments.len()) {
                return None;
            }
            let pat = eval_str(ne.arguments[0].as_expression()?)?;
            let flags = if ne.arguments.len() == 2 {
                eval_str(ne.arguments[1].as_expression()?)?
            } else {
                String::new()
            };
            Some((pat, flags))
        }
        _ => None,
    }
}

fn eval_string_array_expr(expr: &Expression<'_>) -> Option<Vec<String>> {
    let u = unwrap_parens(expr);
    let inner = if let Expression::CallExpression(call) = u
        && call.arguments.len() == 1
        && let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee)
        && me.property.name.as_str() == "freeze"
        && let Expression::Identifier(obj) = unwrap_parens(&me.object)
        && obj.name.as_str() == "Object"
    {
        unwrap_parens(call.arguments[0].as_expression()?)
    } else {
        u
    };
    match inner {
        Expression::ArrayExpression(arr) => {
            let mut values = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                values.push(eval_str(el.as_expression()?)?);
            }
            Some(values)
        }
        Expression::ObjectExpression(obj) if !obj.properties.is_empty() => {
            let mut values = Vec::with_capacity(obj.properties.len());
            for p in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(prop) = p else {
                    return None;
                };
                values.push(eval_str(&prop.value)?);
            }
            Some(values)
        }
        _ => None,
    }
}

/// Detect pure identity transform callbacks: `(v) => v` or `function(v) { return v; }`
/// (the standard TypeScript branded-type pattern in Zod v4: `z.string().transform((v) => v)`).
fn is_identity_transform_fn(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(arrow)
            if !arrow.r#async
                && arrow.params.rest.is_none()
                && arrow.params.items.len() == 1 =>
        {
            let BindingPattern::BindingIdentifier(param) = &arrow.params.items[0].pattern else {
                return false;
            };
            let ret_expr = if let Some(e) = arrow.body.as_expression() {
                Some(e)
            } else if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body
                && fb.statements.len() == 1
                && let Statement::ReturnStatement(ret) = &fb.statements[0]
            {
                ret.argument.as_ref()
            } else {
                None
            };
            matches!(
                ret_expr.map(unwrap_parens),
                Some(Expression::Identifier(id)) if id.name.as_str() == param.name.as_str()
            )
        }
        Expression::FunctionExpression(f)
            if !f.r#async
                && !f.generator
                && f.params.rest.is_none()
                && f.params.items.len() == 1 =>
        {
            let BindingPattern::BindingIdentifier(param) = &f.params.items[0].pattern else {
                return false;
            };
            let Some(body) = &f.body else {
                return false;
            };
            if body.statements.len() != 1 {
                return false;
            }
            let Statement::ReturnStatement(ret) = &body.statements[0] else {
                return false;
            };
            matches!(
                ret.argument.as_ref().map(unwrap_parens),
                Some(Expression::Identifier(id)) if id.name.as_str() == param.name.as_str()
            )
        }
        _ => false,
    }
}

/// Detected Zod major version in the bundle (used for Zod v4 vs v3 semantic differences
/// like exhaustive enum-keyed `z.record` and `multipleOf` floating-point remainder).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZodMajorVersion {
    V4,
    V3,
    Unknown,
}

/// Detect verified Zod namespace objects (`z`, minified `l`, etc.) and verified direct Zod
/// constructor functions (when bundlers tree-shake `import { z } from "zod"` or `zod/v4-mini`).
pub struct StaticZodEnv {
    pub namespaces: FxHashSet<String>,
    /// Direct top-level factory identifier -> canonical Zod method name (e.g. `object`, `string`)
    pub direct_factories: FxHashMap<String, &'static str>,
    /// Cross-chunk namespace member mapping: `(ns_ident, exported_prop_name) -> canonical_ctor`
    /// (handles minified `import * as v from "./vendor.js"; v.y({ id: v.b() })`).
    pub namespace_members: FxHashMap<(String, String), &'static str>,
    /// Immutable top-level `RegExp` bindings (`const SAFE_ID = /^[a-z0-9-]+$/;` or `new RegExp(...)`).
    pub const_regexes: FxHashMap<String, (String, String)>,
    /// Immutable top-level string array / string-enum object bindings (`const REGIONS = ["us", "eu"];`).
    pub const_string_arrays: FxHashMap<String, Vec<String>>,
    /// Immutable top-level numeric bindings (`const MAX_LEN = 256;`).
    pub const_numbers: FxHashMap<String, f64>,
    /// Immutable top-level string bindings (`const PREFIX = "ak_";`).
    pub const_strings: FxHashMap<String, String>,
    /// Verified compile wrapper functions (`z.compile`, `@alloykit/schema`'s `compile`) whose
    /// first argument is a schema with identical semantics when composed into other schemas.
    pub compile_fns: FxHashSet<String>,
    pub version: ZodMajorVersion,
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
        let mut namespace_members: FxHashMap<(String, String), &'static str> = FxHashMap::default();
        let mut zod_decls: FxHashSet<String> = FxHashSet::default();
        // Verified Zod v4 class identifier -> canonical Zod class name (e.g. `ps` -> `"ZodString"`).
        let mut zod_classes: FxHashMap<&str, &'static str> = FxHashMap::default();
        // Verified Zod v4 internal core helper -> canonical ctor (e.g. `ia` -> `"string"`).
        let mut zod_core_helpers: FxHashMap<&str, &'static str> = FxHashMap::default();
        let mut cross_chunk_v4 = false;

        // Recognize direct ESM imports (`import { z } from "zod"`, `import * as z from "zod/v4"`, etc.)
        for stmt in &program.body {
            if let Statement::ImportDeclaration(imp) = stmt {
                let Some(src) = imp.source.value.as_str() else {
                    continue;
                };
                if src == "zod" || src.starts_with("zod/") {
                    if src.contains("/v4") {
                        cross_chunk_v4 = true;
                    }
                    if let Some(specs) = &imp.specifiers {
                        for spec in specs {
                            match spec {
                                oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                    namespaces.insert(d.local.name.as_str().to_string());
                                }
                                oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                                    namespaces.insert(n.local.name.as_str().to_string());
                                }
                                oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(s) => {
                                    let orig = s.imported.name().as_str();
                                    let local = s.local.name.as_str();
                                    if orig == "z" || orig == "default" {
                                        namespaces.insert(local.to_string());
                                    } else if let Some(canon) = canonical_zod_ctor(orig) {
                                        direct_factories.insert(local.to_string(), canon);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(prov) = provenance {
            let imports = prov.cross_chunk_imports();
            for (local, origin) in &imports.symbols {
                if origin.package != "zod" {
                    continue;
                }
                if origin
                    .source_path
                    .as_deref()
                    .is_some_and(|s| s.contains("/v4") || s.contains("zod/v4"))
                {
                    cross_chunk_v4 = true;
                }
                if origin.is_namespace || origin.original_name.as_deref() == Some("z") {
                    namespaces.insert(local.clone());
                } else if let Some(orig) = origin.original_name.as_deref()
                    && let Some(canon) = canonical_zod_ctor(orig)
                {
                    direct_factories.insert(local.clone(), canon);
                }
            }
            for (ns_name, ns) in &imports.namespaces {
                if ns.sole_package.as_deref() == Some("zod") {
                    namespaces.insert(ns_name.clone());
                }
                for (member_name, origin) in ns.members.iter() {
                    if origin.package != "zod" {
                        continue;
                    }
                    if let Some(orig) = origin.original_name.as_deref()
                        && let Some(canon) = canonical_zod_ctor(orig)
                    {
                        namespace_members.insert((ns_name.clone(), member_name.clone()), canon);
                    }
                }
            }
        }

        let has_zod_marker = source.contains("Zod") || source.contains("_zod");
        if !has_zod_marker
            && provenance.is_none_or(|p| !p.has_sourcemap())
            && namespaces.is_empty()
            && direct_factories.is_empty()
            && namespace_members.is_empty()
        {
            return Self {
                namespaces,
                direct_factories,
                namespace_members,
                const_regexes: FxHashMap::default(),
                const_string_arrays: FxHashMap::default(),
                const_numbers: FxHashMap::default(),
                const_strings: FxHashMap::default(),
                compile_fns: FxHashSet::default(),
                version: ZodMajorVersion::Unknown,
            };
        }

        for stmt in &program.body {
            let sp = stmt.span();
            let text = &source[sp.start as usize..sp.end as usize];
            let is_zod_pkg = provenance.is_some_and(|p| p.pkg_at(sp.start as usize) == "zod");
            let looks_zod = is_zod_pkg
                || (has_zod_marker
                    && (text.contains("$Zod")
                        || text.contains("ZodObject")
                        || text.contains("ZodString")
                        || text.contains("ZodNumber")
                        || text.contains("ZodEnum")
                        || text.contains("_zod")));

            // Detect verified Zod v4 class bindings (`const ps = $constructor("ZodString", ...)`)
            if has_zod_marker
                && let Statement::VariableDeclaration(vd) = stmt
            {
                for d in &vd.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                        && let Some(cls) = extract_zod_class_ctor_name(init) {
                            zod_classes.insert(id.name.as_str(), cls);
                        }
                }
            }

            // Detect verified Zod v4 internal core helpers (`function _string(Cls, p) { return new Cls(...{ type: "string" }...); }`)
            if has_zod_marker
                && let Statement::FunctionDeclaration(f) = stmt
                && let (Some(id), Some(body)) = (&f.id, &f.body)
                    && let Some(core_kind) = detect_zod_core_helper(f, body) {
                        zod_core_helpers.insert(id.name.as_str(), core_kind);
                    }

            if looks_zod {
                // Namespace object literal / __export(ns, { string: () => ..., object: () => ... })
                if text.contains("string") && text.contains("object") && text.contains("number") {
                    collect_stmt_var_names(stmt, &mut namespaces);
                }
                if let Statement::ExpressionStatement(es) = stmt
                    && let Expression::CallExpression(call) = unwrap_parens(&es.expression)
                        && call.arguments.len() == 2
                            && let (
                                Some(Expression::Identifier(ns_id)),
                                Some(Expression::ObjectExpression(obj)),
                            ) = (
                                call.arguments[0].as_expression().map(unwrap_parens),
                                call.arguments[1].as_expression().map(unwrap_parens),
                            ) {
                                let mut has_str = false;
                                let mut has_obj = false;
                                for p in &obj.properties {
                                    if let ObjectPropertyKind::ObjectProperty(op) = p
                                        && let Some(k) = prop_key_name(&op.key) {
                                            if k == "string" {
                                                has_str = true;
                                            } else if k == "object" {
                                                has_obj = true;
                                            }
                                        }
                                }
                                if has_str && has_obj {
                                    namespaces.insert(ns_id.name.as_str().to_string());
                                    // Map exported getters `{ string: () => fnName }` to direct factories!
                                    for p in &obj.properties {
                                        if let ObjectPropertyKind::ObjectProperty(op) = p
                                            && let Some(k) = prop_key_name(&op.key)
                                                && let Some(canon) = canonical_zod_ctor(&k)
                                                    && let Some(fn_name) =
                                                        extract_getter_ident(&op.value)
                                                    {
                                                        direct_factories.insert(fn_name, canon);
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
                                    if let ObjectPropertyKind::ObjectProperty(op) = p
                                        && let Some(k) = prop_key_name(&op.key) {
                                            if k == "string" {
                                                has_str = true;
                                            } else if k == "object" {
                                                has_obj = true;
                                            }
                                            if let Expression::Identifier(vid) =
                                                unwrap_parens(&op.value)
                                                && zod_decls.contains(vid.name.as_str()) {
                                                    zod_member = true;
                                                }
                                        }
                                }
                                if has_str && has_obj && zod_member {
                                    namespaces.insert(lhs.name.as_str().to_string());
                                    for p in &obj.properties {
                                        if let ObjectPropertyKind::ObjectProperty(op) = p
                                            && let Some(k) = prop_key_name(&op.key)
                                                && let Some(canon) = canonical_zod_ctor(&k)
                                                    && let Expression::Identifier(vid) =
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
                            _ => {}
                        }
                    }
                }
            }
            if namespaces.len() == prev {
                break;
            }
        }

        // Detect direct tree-shaken Zod v4 factory functions (Rolldown, Bun, Vite):
        // e.g. `function ms(e) { return ia(ps, e); }` or `function Ys(e, t) { ... return new Js(n); }`
        if !zod_classes.is_empty() {
            for stmt in &program.body {
                let Statement::FunctionDeclaration(f) = stmt else {
                    continue;
                };
                let (Some(id), Some(body)) = (&f.id, &f.body) else {
                    continue;
                };
                let fn_name = id.name.as_str();
                if direct_factories.contains_key(fn_name) {
                    continue;
                }
                if let Some(canon) =
                    detect_direct_zod_factory(f, body, source, &zod_classes, &zod_core_helpers)
                {
                    direct_factories.insert(fn_name.to_string(), canon);
                }
            }
            // Propagate simple factory aliases (`var stringAlias = string2;`)
            for stmt in &program.body {
                if let Statement::VariableDeclaration(vd) = stmt {
                    for d in &vd.declarations {
                        if let (BindingPattern::BindingIdentifier(lhs), Some(init)) =
                            (&d.id, &d.init)
                            && let Expression::Identifier(rhs) = unwrap_parens(init)
                                && let Some(&canon) = direct_factories.get(rhs.name.as_str()) {
                                    direct_factories.insert(lhs.name.as_str().to_string(), canon);
                                }
                    }
                }
            }
        }

        // Also propagate aliases for cross-chunk direct factories (`var objAlias = F;`).
        if !direct_factories.is_empty() && zod_classes.is_empty() {
            for stmt in &program.body {
                if let Statement::VariableDeclaration(vd) = stmt {
                    for d in &vd.declarations {
                        if let (BindingPattern::BindingIdentifier(lhs), Some(init)) =
                            (&d.id, &d.init)
                            && let Expression::Identifier(rhs) = unwrap_parens(init)
                            && let Some(&canon) = direct_factories.get(rhs.name.as_str())
                        {
                            direct_factories.insert(lhs.name.as_str().to_string(), canon);
                        }
                    }
                }
            }
        }

        let has_v4 = cross_chunk_v4
            || source.contains("_zod")
            || source.contains("$Zod")
            || !zod_classes.is_empty();
        // Zod v4 ships an empty `var ZodFirstPartyTypeKind = {}` stub in `zod/v4/classic/compat.js`
        // for zod-to-json-schema compatibility, AND uses `"ZodString"` in `$constructor("ZodString", ...)`.
        // Only treat a bundle as containing Zod v3 when v3-specific enum/runtime signatures are present,
        // or when `ZodFirstPartyTypeKind` appears without any Zod v4 signatures.
        let has_v3 = source.contains("ZodParsedType")
            || source.contains(".ZodString=\"ZodString\"")
            || source.contains(".ZodString = \"ZodString\"")
            || source.contains("ZodFirstPartyTypeKind.ZodString")
            || (source.contains("ZodFirstPartyTypeKind") && !has_v4);
        let version = match (has_v4, has_v3) {
            (true, false) => ZodMajorVersion::V4,
            (false, true) => ZodMajorVersion::V3,
            _ => ZodMajorVersion::Unknown,
        };

        // Collect immutable single-decl top-level RegExp, string-array, numeric, and string constants
        // for `.regex(CONST_RE, msg?)`, `z.enum(CONST_ARR)`, `.max(MAX_LEN)`, `z.literal(TAG)`, etc.
        let mut const_regexes: FxHashMap<String, (String, String)> = FxHashMap::default();
        let mut const_string_arrays: FxHashMap<String, Vec<String>> = FxHashMap::default();
        let mut const_numbers: FxHashMap<String, f64> = FxHashMap::default();
        let mut const_strings: FxHashMap<String, String> = FxHashMap::default();
        if !namespaces.is_empty() || !direct_factories.is_empty() || !namespace_members.is_empty() {
            let mut decl_counts: FxHashMap<&str, usize> = FxHashMap::default();
            for stmt in &program.body {
                if let Statement::VariableDeclaration(vd) = stmt {
                    for d in &vd.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &d.id {
                            *decl_counts.entry(id.name.as_str()).or_default() += 1;
                        }
                    }
                }
            }
            let mut written: FxHashSet<String> = FxHashSet::default();
            for stmt in &program.body {
                alloyc_mir::collect_written_vars_in_stmt(stmt, &mut written);
            }
            for stmt in &program.body {
                let Statement::VariableDeclaration(vd) = stmt else {
                    continue;
                };
                if !matches!(
                    vd.kind,
                    oxc_ast::ast::VariableDeclarationKind::Const
                        | oxc_ast::ast::VariableDeclarationKind::Var
                ) {
                    continue;
                }
                for d in &vd.declarations {
                    let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                    else {
                        continue;
                    };
                    let name = id.name.as_str();
                    if decl_counts.get(name).copied().unwrap_or(0) != 1 || written.contains(name) {
                        continue;
                    }
                    if let Some(re) = eval_regex_expr(init) {
                        const_regexes.insert(name.to_string(), re);
                    } else if let Some(arr) = eval_string_array_expr(init) {
                        const_string_arrays.insert(name.to_string(), arr);
                    } else if let Some(n) = eval_num_inner(init, Some(&const_numbers)) {
                        const_numbers.insert(name.to_string(), n);
                    } else if let Some(s) = eval_str(init) {
                        const_strings.insert(name.to_string(), s);
                    }
                }
            }
        }

        Self {
            namespaces,
            direct_factories,
            namespace_members,
            const_regexes,
            const_string_arrays,
            const_numbers,
            const_strings,
            compile_fns: FxHashSet::default(),
            version,
        }
    }

    pub fn with_compile_fns(mut self, compile_fns: FxHashSet<String>) -> Self {
        self.compile_fns = compile_fns;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.namespaces.is_empty()
            && self.direct_factories.is_empty()
            && self.namespace_members.is_empty()
    }
}

fn canonical_zod_ctor(name: &str) -> Option<&'static str> {
    match name {
        "string" => Some("string"),
        "email" => Some("email"),
        "url" => Some("url"),
        "uuid" => Some("uuid"),
        "number" => Some("number"),
        "int" => Some("int"),
        "int32" => Some("int32"),
        "uint32" => Some("uint32"),
        "boolean" => Some("boolean"),
        "date" => Some("date"),
        "null" => Some("null"),
        "undefined" => Some("undefined"),
        "never" => Some("never"),
        "any" => Some("any"),
        "unknown" => Some("unknown"),
        "enum" => Some("enum"),
        "literal" => Some("literal"),
        "array" => Some("array"),
        "tuple" => Some("tuple"),
        "object" => Some("object"),
        "strictObject" => Some("strictObject"),
        "looseObject" => Some("looseObject"),
        "union" => Some("union"),
        "discriminatedUnion" => Some("discriminatedUnion"),
        "intersection" => Some("intersection"),
        "record" => Some("record"),
        "optional" => Some("optional"),
        "exactOptional" => Some("exactOptional"),
        "nullable" => Some("nullable"),
        "lazy" => Some("lazy"),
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
            } else if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body
                && fb.statements.len() == 1
                    && let Statement::ReturnStatement(ret) = &fb.statements[0]
                        && let Some(Expression::Identifier(id)) =
                            ret.argument.as_ref().map(unwrap_parens)
                        {
                            return Some(id.name.as_str().to_string());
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

#[derive(Default)]
struct RecExtractState {
    next_id: usize,
    active: FxHashMap<String, (usize, bool)>,
    source: Option<String>,
}

fn extract_thunk_body<'a>(expr: &'a Expression<'a>) -> Option<&'a Expression<'a>> {
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(arrow) if arrow.params.items.is_empty() && !arrow.r#async => {
            if let Some(e) = arrow.body.as_expression() {
                return Some(e);
            }
            if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body
                && fb.statements.len() == 1
                    && let Statement::ReturnStatement(ret) = &fb.statements[0] {
                        return ret.argument.as_ref();
                    }
            None
        }
        Expression::FunctionExpression(f) if f.params.items.is_empty() && !f.r#async && !f.generator => {
            let body = f.body.as_ref()?;
            if body.statements.len() == 1
                && let Statement::ReturnStatement(ret) = &body.statements[0] {
                    return ret.argument.as_ref();
                }
            None
        }
        _ => None,
    }
}

/// Pure-Rust static Zod AST extractor. Returns `Some(SchemaIr)` ONLY when the expression is a
/// 100% statically known Zod schema with identical semantics to QuickJS inspection; otherwise
/// returns `None` so the caller seamlessly falls back to QuickJS.
#[cfg(test)]
pub fn try_extract_zod_expr(
    expr: &Expression<'_>,
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
) -> Option<SchemaIr> {
    try_extract_zod_expr_for_binding_with_source(None, expr, None, env, resolved)
}

pub fn try_extract_zod_expr_with_source(
    expr: &Expression<'_>,
    source: &str,
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
) -> Option<SchemaIr> {
    try_extract_zod_expr_for_binding_with_source(None, expr, Some(source), env, resolved)
}

pub fn try_extract_zod_expr_for_binding_with_source(
    binding_name: Option<&str>,
    expr: &Expression<'_>,
    source: Option<&str>,
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
) -> Option<SchemaIr> {
    let mut rec = RecExtractState {
        source: source.map(str::to_string),
        ..Default::default()
    };
    try_extract_zod_inner(binding_name, expr, env, resolved, &mut rec)
}

fn try_extract_zod_inner(
    binding_name: Option<&str>,
    expr: &Expression<'_>,
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
    rec: &mut RecExtractState,
) -> Option<SchemaIr> {
    let expr = unwrap_parens(expr);
    if let Expression::Identifier(id) = expr {
        let name = id.name.as_str();
        if let Some(ir) = resolved.get(name) {
            return Some(ir.clone());
        }
        if let Some((rec_id, used)) = rec.active.get_mut(name) {
            *used = true;
            return Some(SchemaIr::RecRef { id: *rec_id });
        }
        return None;
    }
    let Expression::CallExpression(call) = expr else {
        return None;
    };

    // Case 1: Direct factory call `z_string(...)` / `object(...)` or `compile(S, opts?)`
    if let Expression::Identifier(fn_id) = unwrap_parens(&call.callee) {
        if let Some(&ctor) = env.direct_factories.get(fn_id.name.as_str()) {
            return extract_zod_ctor(binding_name, ctor, call, env, resolved, rec);
        }
        if env.compile_fns.contains(fn_id.name.as_str())
            && (1..=2).contains(&call.arguments.len())
        {
            let inner = call.arguments[0].as_expression()?;
            return try_extract_zod_inner(binding_name, inner, env, resolved, rec);
        }
        return None;
    }

    // Case 2: Namespace constructor `z.object(...)` OR chained modifier `base.min(1)`
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return None;
    };
    let method = me.property.name.as_str();

    // 2a: Verified Zod namespace call `z.<ctor>(...)` or cross-chunk `vendor.<minified>(...)`
    if let Expression::Identifier(obj_id) = unwrap_parens(&me.object) {
        if let Some(&canon) = env
            .namespace_members
            .get(&(obj_id.name.as_str().to_string(), method.to_string()))
        {
            return extract_zod_ctor(binding_name, canon, call, env, resolved, rec);
        }
        if env.namespaces.contains(obj_id.name.as_str()) {
            return extract_zod_ctor(binding_name, method, call, env, resolved, rec);
        }
    }

    // 2a-coerce: `z.coerce.string()` / `z.coerce.number()` / `z.coerce.boolean()` / `z.coerce.date()`
    if let Expression::StaticMemberExpression(outer_me) = unwrap_parens(&me.object)
        && outer_me.property.name.as_str() == "coerce"
        && let Expression::Identifier(obj_id) = unwrap_parens(&outer_me.object)
        && env.namespaces.contains(obj_id.name.as_str())
        && call.arguments.is_empty()
    {
        return match method {
            "string" => {
                let mut s = SchemaIr::plain_string();
                if let SchemaIr::String { ref mut coerce, .. } = s {
                    *coerce = true;
                }
                Some(s)
            }
            "number" => {
                let mut n = SchemaIr::plain_number();
                if let SchemaIr::Number { ref mut coerce, .. } = n {
                    *coerce = true;
                }
                Some(n)
            }
            "boolean" => Some(SchemaIr::Boolean { coerce: true, msg: None }),
            "date" => Some(SchemaIr::Date {
                coerce: true,
                min_ms: None,
                max_ms: None,
            }),
            _ => None,
        };
    }

    // 2b: Chained modifier on an already-extractable Zod schema `<base>.<modifier>(...)`
    let base = try_extract_zod_inner(None, &me.object, env, resolved, rec)?;
    apply_zod_modifier(base, method, call, env, resolved, rec)
}

fn extract_zod_ctor(
    binding_name: Option<&str>,
    ctor: &str,
    call: &CallExpression<'_>,
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
    rec: &mut RecExtractState,
) -> Option<SchemaIr> {
    let opt_msg_ok = |idx: usize| {
        call.arguments.len() <= idx
            || call
                .arguments
                .get(idx)
                .and_then(|a| a.as_expression())
                .is_some_and(is_static_zod_msg_arg)
    };
    match ctor {
        "string" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::plain_string()),
        "coerced_string" if call.arguments.len() <= 1 && opt_msg_ok(0) => {
            let mut s = SchemaIr::plain_string();
            if let SchemaIr::String { ref mut coerce, .. } = s {
                *coerce = true;
            }
            Some(s)
        }
        "email" if call.arguments.len() <= 1 && opt_msg_ok(0) => {
            let mut s = SchemaIr::plain_string();
            if let SchemaIr::String { ref mut steps, .. } = s {
                steps.push(StringStep::Email { msg: None });
            }
            Some(s)
        }
        "url" if call.arguments.len() <= 1 && opt_msg_ok(0) => {
            let mut s = SchemaIr::plain_string();
            if let SchemaIr::String { ref mut steps, .. } = s {
                steps.push(StringStep::Url { msg: None });
            }
            Some(s)
        }
        "uuid" if call.arguments.len() <= 1 && opt_msg_ok(0) => {
            let mut s = SchemaIr::plain_string();
            if let SchemaIr::String { ref mut steps, .. } = s {
                steps.push(StringStep::Uuid { msg: None });
            }
            Some(s)
        }
        "number" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::plain_number()),
        "coerced_number" if call.arguments.len() <= 1 && opt_msg_ok(0) => {
            let mut n = SchemaIr::plain_number();
            if let SchemaIr::Number { ref mut coerce, .. } = n {
                *coerce = true;
            }
            Some(n)
        }
        "int" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::Number {
            coerce: false,
            int: true,
            finite: true,
            min: Some(-9007199254740991.0),
            min_exclusive: false,
            max: Some(9007199254740991.0),
            max_exclusive: false,
            multiple_of: None,
            multiple_of_mode: MultipleOfMode::ZodV4,
            msg: None,
        }),
        "int32" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::Number {
            coerce: false,
            int: true,
            finite: true,
            min: Some(-2147483648.0),
            min_exclusive: false,
            max: Some(2147483647.0),
            max_exclusive: false,
            multiple_of: None,
            multiple_of_mode: MultipleOfMode::ZodV4,
            msg: None,
        }),
        "uint32" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::Number {
            coerce: false,
            int: true,
            finite: true,
            min: Some(0.0),
            min_exclusive: false,
            max: Some(4294967295.0),
            max_exclusive: false,
            multiple_of: None,
            multiple_of_mode: MultipleOfMode::ZodV4,
            msg: None,
        }),
        "boolean" if call.arguments.len() <= 1 && opt_msg_ok(0) => {
            Some(SchemaIr::Boolean { coerce: false, msg: None })
        }
        "coerced_boolean" if call.arguments.len() <= 1 && opt_msg_ok(0) => {
            Some(SchemaIr::Boolean { coerce: true, msg: None })
        }
        "date" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::Date {
            coerce: false,
            min_ms: None,
            max_ms: None,
        }),
        "coerced_date" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::Date {
            coerce: true,
            min_ms: None,
            max_ms: None,
        }),
        "null" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::Null),
        "undefined" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::Undefined),
        "never" if call.arguments.len() <= 1 && opt_msg_ok(0) => Some(SchemaIr::Never),
        "any" | "unknown" if call.arguments.is_empty() => Some(SchemaIr::Any),
        "compile" if (1..=2).contains(&call.arguments.len()) => {
            let inner = call.arguments[0].as_expression()?;
            try_extract_zod_inner(binding_name, inner, env, resolved, rec)
        }
        "literal" if (1..=2).contains(&call.arguments.len()) && opt_msg_ok(1) => {
            let arg = unwrap_parens(call.arguments[0].as_expression()?);
            let extract_one = |e: &Expression<'_>| -> Option<SchemaIr> {
                if let Some(sp) = eval_special_literal(e) {
                    return Some(SchemaIr::Literal {
                        value: serde_json::Value::Null,
                        special: Some(sp),
                        msg: None,
                    });
                }
                Some(SchemaIr::Literal {
                    value: eval_literal_with_env(e, Some(env))?,
                    special: None,
                    msg: None,
                })
            };
            if let Expression::ArrayExpression(arr) = arg {
                if arr.elements.is_empty() {
                    return None;
                }
                let mut options = Vec::with_capacity(arr.elements.len());
                for el in &arr.elements {
                    options.push(extract_one(el.as_expression()?)?);
                }
                if options.len() == 1 {
                    return options.into_iter().next();
                }
                return Some(SchemaIr::Union {
                    options,
                    discriminator: None,
                    msg: matches!(env.version, ZodMajorVersion::V4).then(|| "Invalid input".to_string()),
                });
            }
            extract_one(arg)
        }
        "enum" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            let arg0 = unwrap_parens(call.arguments[0].as_expression()?);
            let values = if let Some(vals) = eval_string_array_expr(arg0) {
                vals
            } else if let Expression::Identifier(id) = arg0
                && let Some(vals) = env.const_string_arrays.get(id.name.as_str())
            {
                vals.clone()
            } else {
                return None;
            };
            Some(SchemaIr::Enum { values, msg: None })
        }
        "lazy" if call.arguments.len() == 1 => {
            let body_expr = extract_thunk_body(call.arguments[0].as_expression()?)?;
            let registered = if let Some(bname) = binding_name {
                if !rec.active.contains_key(bname) {
                    let id = rec.next_id;
                    rec.next_id += 1;
                    rec.active.insert(bname.to_string(), (id, false));
                    Some((bname.to_string(), id))
                } else {
                    None
                }
            } else {
                None
            };
            let body = try_extract_zod_inner(None, body_expr, env, resolved, rec);
            let used = registered
                .as_ref()
                .and_then(|(bname, _)| rec.active.remove(bname))
                .is_some_and(|(_, u)| u);
            let body = body?;
            if let Some((_, id)) = registered
                && used
            {
                Some(SchemaIr::Rec {
                    id,
                    body: Box::new(body),
                })
            } else {
                Some(body)
            }
        }
        "array" if (1..=2).contains(&call.arguments.len()) && opt_msg_ok(1) => {
            let el = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
            Some(SchemaIr::Array {
                element: Box::new(el),
                min: None,
                max: None,
                exact_len: None,
            })
        }
        "tuple" if (1..=2).contains(&call.arguments.len()) && opt_msg_ok(1) => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            let mut items = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                items.push(try_extract_zod_inner(None, el.as_expression()?, env, resolved, rec)?);
            }
            Some(SchemaIr::Tuple { items, rest: None })
        }
        "object" | "strictObject" | "looseObject"
            if (1..=2).contains(&call.arguments.len()) && opt_msg_ok(1) =>
        {
            let fields = extract_object_shape_fields(
                call.arguments[0].as_expression()?,
                env,
                resolved,
                rec,
            )?;
            let mode = match ctor {
                "strictObject" => ObjectMode::Strict,
                "looseObject" => ObjectMode::Passthrough,
                _ => ObjectMode::Strip,
            };
            Some(SchemaIr::Object {
                fields,
                strict: mode == ObjectMode::Strict,
                mode,
                catchall: None,
                preserve_descriptors: false,
            })
        }
        "union" if (1..=2).contains(&call.arguments.len()) && opt_msg_ok(1) => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            if arr.elements.is_empty() {
                return None;
            }
            let mut options = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                options.push(try_extract_zod_inner(None, el.as_expression()?, env, resolved, rec)?);
            }
            Some(SchemaIr::Union {
                options,
                discriminator: None,
                msg: matches!(env.version, ZodMajorVersion::V4).then(|| "Invalid input".to_string()),
            })
        }
        "discriminatedUnion" if (2..=3).contains(&call.arguments.len()) && opt_msg_ok(2) => {
            let disc = eval_str_with_env(call.arguments[0].as_expression()?, env)?;
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[1].as_expression()?)
            else {
                return None;
            };
            if arr.elements.is_empty() {
                return None;
            }
            let mut options = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                options.push(try_extract_zod_inner(None, el.as_expression()?, env, resolved, rec)?);
            }
            Some(SchemaIr::Union {
                options,
                discriminator: Some(disc),
                msg: matches!(env.version, ZodMajorVersion::V4).then(|| "Invalid input".to_string()),
            })
        }
        "intersection" if call.arguments.len() == 2 => {
            let left = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
            let right = try_extract_zod_inner(None, call.arguments[1].as_expression()?, env, resolved, rec)?;
            Some(SchemaIr::Intersection {
                left: Box::new(left),
                right: Box::new(right),
                allow_peer_keys: true,
            })
        }
        "record" if (1..=3).contains(&call.arguments.len()) => {
            let (key_schema, val_arg) = if call.arguments.len() == 1 {
                (None, call.arguments[0].as_expression()?)
            } else {
                if call.arguments.len() == 3 && !opt_msg_ok(2) {
                    return None;
                }
                let key_ir = try_extract_zod_inner(
                    None,
                    call.arguments[0].as_expression()?,
                    env,
                    resolved,
                    rec,
                )?;
                let k = match &key_ir {
                    SchemaIr::String { steps, coerce: false, .. } if steps.is_empty() => None,
                    SchemaIr::String { .. } | SchemaIr::Enum { .. } => Some(Box::new(key_ir)),
                    _ => return None,
                };
                (k, call.arguments[1].as_expression()?)
            };
            let exhaustive = match &key_schema {
                Some(k) if matches!(k.as_ref(), SchemaIr::Enum { .. }) => match env.version {
                    ZodMajorVersion::V4 => true,
                    ZodMajorVersion::V3 => false,
                    ZodMajorVersion::Unknown => return None,
                },
                _ => false,
            };
            let value = try_extract_zod_inner(None, val_arg, env, resolved, rec)?;
            Some(SchemaIr::Record {
                value: Box::new(value),
                key: key_schema,
                exhaustive,
            })
        }
        "optional" if call.arguments.len() == 1 => {
            let inner = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
            Some(SchemaIr::Optional {
                inner: Box::new(inner),
            })
        }
        "exactOptional" if call.arguments.len() == 1 => {
            let inner = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
            Some(SchemaIr::ExactOptional {
                inner: Box::new(inner),
            })
        }
        "nullable" if call.arguments.len() == 1 => {
            let inner = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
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
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
    rec: &mut RecExtractState,
) -> Option<SchemaIr> {
    match method {
        "optional" if call.arguments.is_empty() => Some(SchemaIr::Optional {
            inner: Box::new(base),
        }),
        "exactOptional" if call.arguments.is_empty() => Some(SchemaIr::ExactOptional {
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
        "nonoptional" if call.arguments.is_empty() => Some(SchemaIr::NonOptional {
            inner: Box::new(base),
        }),
        "readonly" if call.arguments.is_empty() => Some(SchemaIr::Readonly {
            inner: Box::new(base),
        }),
        "brand" | "describe" | "meta" | "compile" => Some(base),
        "default" if call.arguments.len() == 1 => {
            let default_value = eval_json_const_with_env(call.arguments[0].as_expression()?, env)?;
            Some(SchemaIr::Default {
                inner: Box::new(base),
                default_value,
            })
        }
        "prefault" if call.arguments.len() == 1 => {
            let default_value = eval_json_const_with_env(call.arguments[0].as_expression()?, env)?;
            Some(SchemaIr::Prefault {
                inner: Box::new(base),
                default_value,
            })
        }
        "catch" if call.arguments.len() == 1 => {
            let fallback_value = eval_json_const_with_env(call.arguments[0].as_expression()?, env)?;
            Some(SchemaIr::Catch {
                inner: Box::new(base),
                fallback_value,
            })
        }
        "strip" if call.arguments.is_empty() => match base {
            SchemaIr::Object { fields, .. } => Some(SchemaIr::Object {
                fields,
                strict: false,
                mode: ObjectMode::Strip,
                catchall: None,
                preserve_descriptors: false,
            }),
            _ => None,
        },
        "extend" if call.arguments.len() == 1 => match base {
            SchemaIr::Object {
                mut fields,
                strict,
                mode,
                catchall,
                preserve_descriptors,
            } => {
                let arg = call.arguments[0].as_expression()?;
                let extra = if let Some(f) =
                    extract_object_shape_fields(arg, env, resolved, rec)
                {
                    f
                } else if let Some(SchemaIr::Object { fields: f, .. }) =
                    try_extract_zod_inner(None, arg, env, resolved, rec)
                {
                    f
                } else {
                    return None;
                };
                merge_object_fields(&mut fields, extra);
                Some(SchemaIr::Object {
                    fields,
                    strict,
                    mode,
                    catchall,
                    preserve_descriptors,
                })
            }
            _ => None,
        },
        "merge" if call.arguments.len() == 1 => match base {
            SchemaIr::Object { mut fields, .. } => {
                let SchemaIr::Object {
                    fields: extra,
                    strict,
                    mode,
                    catchall,
                    preserve_descriptors,
                } = try_extract_zod_inner(
                    None,
                    call.arguments[0].as_expression()?,
                    env,
                    resolved,
                    rec,
                )?
                else {
                    return None;
                };
                merge_object_fields(&mut fields, extra);
                Some(SchemaIr::Object {
                    fields,
                    strict,
                    mode,
                    catchall,
                    preserve_descriptors,
                })
            }
            _ => None,
        },
        "pick" if call.arguments.len() == 1 => match base {
            SchemaIr::Object {
                fields,
                strict,
                mode,
                catchall,
                preserve_descriptors,
            } => {
                let mask = eval_key_mask(call.arguments[0].as_expression()?)?;
                let fields = fields
                    .into_iter()
                    .filter(|f| mask.contains(&f.key))
                    .collect();
                Some(SchemaIr::Object {
                    fields,
                    strict,
                    mode,
                    catchall,
                    preserve_descriptors,
                })
            }
            _ => None,
        },
        "omit" if call.arguments.len() == 1 => match base {
            SchemaIr::Object {
                fields,
                strict,
                mode,
                catchall,
                preserve_descriptors,
            } => {
                let mask = eval_key_mask(call.arguments[0].as_expression()?)?;
                let fields = fields
                    .into_iter()
                    .filter(|f| !mask.contains(&f.key))
                    .collect();
                Some(SchemaIr::Object {
                    fields,
                    strict,
                    mode,
                    catchall,
                    preserve_descriptors,
                })
            }
            _ => None,
        },
        "partial" if call.arguments.len() <= 1 => match base {
            SchemaIr::Object {
                fields,
                strict,
                mode,
                catchall,
                preserve_descriptors,
            } => {
                let mask = if call.arguments.len() == 1 {
                    Some(eval_key_mask(call.arguments[0].as_expression()?)?)
                } else {
                    None
                };
                let fields = fields
                    .into_iter()
                    .map(|f| {
                        let wrap = mask.as_ref().is_none_or(|m| m.contains(&f.key));
                        if wrap && !matches!(f.schema, SchemaIr::Optional { .. }) {
                            ObjectFieldIr {
                                key: f.key,
                                schema: SchemaIr::Optional {
                                    inner: Box::new(f.schema),
                                },
                            }
                        } else {
                            f
                        }
                    })
                    .collect();
                Some(SchemaIr::Object {
                    fields,
                    strict,
                    mode,
                    catchall,
                    preserve_descriptors,
                })
            }
            _ => None,
        },
        "required" if call.arguments.len() <= 1 => match base {
            SchemaIr::Object {
                fields,
                strict,
                mode,
                catchall,
                preserve_descriptors,
            } => {
                let mask = if call.arguments.len() == 1 {
                    Some(eval_key_mask(call.arguments[0].as_expression()?)?)
                } else {
                    None
                };
                let fields = fields
                    .into_iter()
                    .map(|f| {
                        let unwrap = mask.as_ref().is_none_or(|m| m.contains(&f.key));
                        if unwrap {
                            match f.schema {
                                SchemaIr::Optional { inner }
                                | SchemaIr::ExactOptional { inner } => ObjectFieldIr {
                                    key: f.key,
                                    schema: *inner,
                                },
                                other => ObjectFieldIr {
                                    key: f.key,
                                    schema: other,
                                },
                            }
                        } else {
                            f
                        }
                    })
                    .collect();
                Some(SchemaIr::Object {
                    fields,
                    strict,
                    mode,
                    catchall,
                    preserve_descriptors,
                })
            }
            _ => None,
        },
        "and" if call.arguments.len() == 1 => {
            let right = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
            Some(SchemaIr::Intersection {
                left: Box::new(base),
                right: Box::new(right),
                allow_peer_keys: true,
            })
        }
        "or" if call.arguments.len() == 1 => {
            let right = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
            Some(SchemaIr::Union {
                options: vec![base, right],
                discriminator: None,
                msg: matches!(env.version, ZodMajorVersion::V4).then(|| "Invalid input".to_string()),
            })
        }
        "pipe" if call.arguments.len() == 1 => {
            let out = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
            Some(SchemaIr::Pipe {
                input: Box::new(base),
                output: Box::new(out),
            })
        }
        "array" if call.arguments.is_empty() => Some(SchemaIr::Array {
            element: Box::new(base),
            min: None,
            max: None,
            exact_len: None,
        }),
        "strict" if call.arguments.is_empty() => match base {
            SchemaIr::Object { fields, .. } => Some(SchemaIr::Object {
                fields,
                strict: true,
                mode: ObjectMode::Strict,
                catchall: None,
                preserve_descriptors: false,
            }),
            _ => None,
        },
        "passthrough" | "loose" if call.arguments.is_empty() => match base {
            SchemaIr::Object { fields, .. } => Some(SchemaIr::Object {
                fields,
                strict: false,
                mode: ObjectMode::Passthrough,
                catchall: None,
                preserve_descriptors: false,
            }),
            _ => None,
        },
        "catchall" if call.arguments.len() == 1 => match base {
            SchemaIr::Object { fields, .. } => {
                let ca = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
                Some(SchemaIr::Object {
                    fields,
                    strict: false,
                    mode: ObjectMode::Strip,
                    catchall: Some(Box::new(ca)),
                    preserve_descriptors: false,
                })
            }
            _ => None,
        },
        "rest" if call.arguments.len() == 1 => match base {
            SchemaIr::Tuple { items, rest: None } => {
                let r = try_extract_zod_inner(None, call.arguments[0].as_expression()?, env, resolved, rec)?;
                Some(SchemaIr::Tuple {
                    items,
                    rest: Some(Box::new(r)),
                })
            }
            _ => None,
        },
        "min" | "gte" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            let v = eval_num_with_env(call.arguments[0].as_expression()?, env)?;
            match base {
                SchemaIr::String { mut steps, coerce, .. } if method == "min" => {
                    if v < 0.0 || v.fract() != 0.0 {
                        return None;
                    }
                    steps.push(StringStep::Min { n: v as usize, msg: None });
                    let mut s = SchemaIr::plain_string();
                    if let SchemaIr::String { steps: ref mut st, coerce: ref mut c, .. } = s {
                        *st = steps;
                        *c = coerce;
                    }
                    Some(s)
                }
                SchemaIr::Number {
                    coerce,
                    int,
                    finite,
                    mut min,
                    mut min_exclusive,
                    max,
                    max_exclusive,
                    multiple_of,
                    multiple_of_mode,
                    msg,
                } => {
                    if min.is_none_or(|m| v > m) {
                        min = Some(v);
                        min_exclusive = false;
                    }
                    Some(SchemaIr::Number {
                        coerce,
                        int,
                        finite,
                        min,
                        min_exclusive,
                        max,
                        max_exclusive,
                        multiple_of,
                        multiple_of_mode,
                        msg,
                    })
                }
                SchemaIr::Array {
                    element,
                    mut min,
                    max,
                    exact_len,
                } if method == "min" => {
                    if v < 0.0 || v.fract() != 0.0 {
                        return None;
                    }
                    let u = v as usize;
                    min = Some(min.map_or(u, |m| m.max(u)));
                    Some(SchemaIr::Array {
                        element,
                        min,
                        max,
                        exact_len,
                    })
                }
                _ => None,
            }
        }
        "max" | "lte" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            let v = eval_num_with_env(call.arguments[0].as_expression()?, env)?;
            match base {
                SchemaIr::String { mut steps, coerce, .. } if method == "max" => {
                    if v < 0.0 || v.fract() != 0.0 {
                        return None;
                    }
                    steps.push(StringStep::Max { n: v as usize, msg: None });
                    let mut s = SchemaIr::plain_string();
                    if let SchemaIr::String { steps: ref mut st, coerce: ref mut c, .. } = s {
                        *st = steps;
                        *c = coerce;
                    }
                    Some(s)
                }
                SchemaIr::Number {
                    coerce,
                    int,
                    finite,
                    min,
                    min_exclusive,
                    mut max,
                    mut max_exclusive,
                    multiple_of,
                    multiple_of_mode,
                    msg,
                } => {
                    if max.is_none_or(|m| v < m) {
                        max = Some(v);
                        max_exclusive = false;
                    }
                    Some(SchemaIr::Number {
                        coerce,
                        int,
                        finite,
                        min,
                        min_exclusive,
                        max,
                        max_exclusive,
                        multiple_of,
                        multiple_of_mode,
                        msg,
                    })
                }
                SchemaIr::Array {
                    element,
                    min,
                    mut max,
                    exact_len,
                } if method == "max" => {
                    if v < 0.0 || v.fract() != 0.0 {
                        return None;
                    }
                    let u = v as usize;
                    max = Some(max.map_or(u, |m| m.min(u)));
                    Some(SchemaIr::Array {
                        element,
                        min,
                        max,
                        exact_len,
                    })
                }
                _ => None,
            }
        }
        "gt" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            let v = eval_num_with_env(call.arguments[0].as_expression()?, env)?;
            match base {
                SchemaIr::Number {
                    coerce,
                    int,
                    finite,
                    mut min,
                    mut min_exclusive,
                    max,
                    max_exclusive,
                    multiple_of,
                    multiple_of_mode,
                    msg,
                } => {
                    if min.is_none_or(|m| v >= m) {
                        min = Some(v);
                        min_exclusive = true;
                    }
                    Some(SchemaIr::Number {
                        coerce,
                        int,
                        finite,
                        min,
                        min_exclusive,
                        max,
                        max_exclusive,
                        multiple_of,
                        multiple_of_mode,
                        msg,
                    })
                }
                _ => None,
            }
        }
        "lt" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            let v = eval_num_with_env(call.arguments[0].as_expression()?, env)?;
            match base {
                SchemaIr::Number {
                    coerce,
                    int,
                    finite,
                    min,
                    min_exclusive,
                    mut max,
                    mut max_exclusive,
                    multiple_of,
                    multiple_of_mode,
                    msg,
                } => {
                    if max.is_none_or(|m| v <= m) {
                        max = Some(v);
                        max_exclusive = true;
                    }
                    Some(SchemaIr::Number {
                        coerce,
                        int,
                        finite,
                        min,
                        min_exclusive,
                        max,
                        max_exclusive,
                        multiple_of,
                        multiple_of_mode,
                        msg,
                    })
                }
                _ => None,
            }
        }
        "positive" | "nonnegative" | "negative" | "nonpositive" | "finite" | "int"
            if call.arguments.len() <= 1 =>
        {
            if call.arguments.len() == 1
                && !call.arguments[0]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            match base {
                SchemaIr::Number {
                    coerce,
                    mut int,
                    mut finite,
                    mut min,
                    mut min_exclusive,
                    mut max,
                    mut max_exclusive,
                    multiple_of,
                    multiple_of_mode,
                    msg,
                } => {
                    match method {
                        "positive" => {
                            if min.is_none_or(|m| 0.0 >= m) {
                                min = Some(0.0);
                                min_exclusive = true;
                            }
                        }
                        "nonnegative" => {
                            if min.is_none_or(|m| 0.0 > m) {
                                min = Some(0.0);
                                min_exclusive = false;
                            }
                        }
                        "negative" => {
                            if max.is_none_or(|m| 0.0 <= m) {
                                max = Some(0.0);
                                max_exclusive = true;
                            }
                        }
                        "nonpositive" => {
                            if max.is_none_or(|m| 0.0 < m) {
                                max = Some(0.0);
                                max_exclusive = false;
                            }
                        }
                        "finite" => finite = true,
                        "int" => int = true,
                        _ => {}
                    }
                    Some(SchemaIr::Number {
                        coerce,
                        int,
                        finite,
                        min,
                        min_exclusive,
                        max,
                        max_exclusive,
                        multiple_of,
                        multiple_of_mode,
                        msg,
                    })
                }
                _ => None,
            }
        }
        "multipleOf" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            let v = eval_num_with_env(call.arguments[0].as_expression()?, env)?;
            if v <= 0.0 || !v.is_finite() {
                return None;
            }
            let mode = match env.version {
                ZodMajorVersion::V4 => MultipleOfMode::ZodV4,
                ZodMajorVersion::V3 => MultipleOfMode::ZodV3,
                ZodMajorVersion::Unknown => return None,
            };
            match base {
                SchemaIr::Number {
                    coerce,
                    int,
                    finite,
                    min,
                    min_exclusive,
                    max,
                    max_exclusive,
                    multiple_of: None,
                    msg,
                    ..
                } => Some(SchemaIr::Number {
                    coerce,
                    int,
                    finite,
                    min,
                    min_exclusive,
                    max,
                    max_exclusive,
                    multiple_of: Some(v),
                    multiple_of_mode: mode,
                    msg,
                }),
                _ => None,
            }
        }
        "length" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            let v = eval_num_with_env(call.arguments[0].as_expression()?, env)?;
            if v < 0.0 || v.fract() != 0.0 {
                return None;
            }
            let n = v as usize;
            match base {
                SchemaIr::String { mut steps, coerce, .. } => {
                    steps.push(StringStep::Length { n, msg: None });
                    let mut s = SchemaIr::plain_string();
                    if let SchemaIr::String { steps: ref mut st, coerce: ref mut c, .. } = s {
                        *st = steps;
                        *c = coerce;
                    }
                    Some(s)
                }
                SchemaIr::Array { element, min, max, .. } => Some(SchemaIr::Array {
                    element,
                    min,
                    max,
                    exact_len: Some(n),
                }),
                _ => None,
            }
        }
        "nonempty" if call.arguments.len() <= 1 => {
            if call.arguments.len() == 1
                && !call.arguments[0]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            match base {
                SchemaIr::String { mut steps, coerce, .. } => {
                    steps.push(StringStep::Min { n: 1, msg: None });
                    let mut s = SchemaIr::plain_string();
                    if let SchemaIr::String { steps: ref mut st, coerce: ref mut c, .. } = s {
                        *st = steps;
                        *c = coerce;
                    }
                    Some(s)
                }
                SchemaIr::Array { element, min, max, exact_len } => Some(SchemaIr::Array {
                    element,
                    min: Some(min.map_or(1, |m| m.max(1))),
                    max,
                    exact_len,
                }),
                _ => None,
            }
        }
        "startsWith" | "endsWith" | "includes" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            let arg = eval_str_with_env(call.arguments[0].as_expression()?, env)?;
            match base {
                SchemaIr::String { mut steps, coerce, .. } => {
                    steps.push(match method {
                        "startsWith" => StringStep::StartsWith { prefix: arg, msg: None },
                        "endsWith" => StringStep::EndsWith { suffix: arg, msg: None },
                        _ => StringStep::Includes { needle: arg, msg: None },
                    });
                    let mut s = SchemaIr::plain_string();
                    if let SchemaIr::String { steps: ref mut st, coerce: ref mut c, .. } = s {
                        *st = steps;
                        *c = coerce;
                    }
                    Some(s)
                }
                _ => None,
            }
        }
        "email" | "url" | "uuid" if call.arguments.len() <= 1 => {
            if call.arguments.len() == 1
                && !call.arguments[0]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            match base {
                SchemaIr::String { mut steps, coerce, .. } => {
                    steps.push(match method {
                        "email" => StringStep::Email { msg: None },
                        "url" => StringStep::Url { msg: None },
                        _ => StringStep::Uuid { msg: None },
                    });
                    let mut s = SchemaIr::plain_string();
                    if let SchemaIr::String { steps: ref mut st, coerce: ref mut c, .. } = s {
                        *st = steps;
                        *c = coerce;
                    }
                    Some(s)
                }
                _ => None,
            }
        }
        "trim" | "toLowerCase" | "toUpperCase" if call.arguments.is_empty() => {
            match base {
                SchemaIr::String { mut steps, coerce, .. } => {
                    steps.push(match method {
                        "trim" => StringStep::Trim,
                        "toLowerCase" => StringStep::ToLower,
                        _ => StringStep::ToUpper,
                    });
                    let mut s = SchemaIr::plain_string();
                    if let SchemaIr::String { steps: ref mut st, coerce: ref mut c, .. } = s {
                        *st = steps;
                        *c = coerce;
                    }
                    Some(s)
                }
                _ => None,
            }
        }
        "regex" if (1..=2).contains(&call.arguments.len()) => {
            if call.arguments.len() == 2
                && !call.arguments[1]
                    .as_expression()
                    .is_some_and(is_static_zod_msg_arg)
            {
                return None;
            }
            match base {
                SchemaIr::String { mut steps, coerce, .. } => {
                    let arg0 = unwrap_parens(call.arguments[0].as_expression()?);
                    let (pattern, flags) = if let Some(re) = eval_regex_expr(arg0) {
                        re
                    } else if let Expression::Identifier(id) = arg0
                        && let Some(re) = env.const_regexes.get(id.name.as_str())
                    {
                        re.clone()
                    } else {
                        return None;
                    };
                    steps.push(StringStep::Regex { pattern, flags, msg: None });
                    let mut s = SchemaIr::plain_string();
                    if let SchemaIr::String { steps: ref mut st, coerce: ref mut c, .. } = s {
                        *st = steps;
                        *c = coerce;
                    }
                    Some(s)
                }
                _ => None,
            }
        }
        "transform" if call.arguments.len() == 1 => {
            let fn_arg = call.arguments[0].as_expression()?;
            if is_identity_transform_fn(fn_arg) {
                Some(base)
            } else {
                None
            }
        }
        "superRefine" if call.arguments.len() == 1 => {
            let fn_arg = unwrap_parens(call.arguments[0].as_expression()?);
            let source = rec.source.as_deref()?;
            let sp = fn_arg.span();
            let raw_fn = source.get(sp.start as usize..sp.end as usize)?;
            let clean_fn = crate::closed_fn::verify_closed_pure_fn_with_consts(
                raw_fn,
                &env.const_strings,
                &env.const_numbers,
            )?;
            Some(SchemaIr::SuperRefine {
                inner: Box::new(base),
                refine_js: clean_fn,
            })
        }
        _ => None,
    }
}

fn merge_object_fields(target: &mut Vec<ObjectFieldIr>, extra: Vec<ObjectFieldIr>) {
    for field in extra {
        if let Some(existing) = target.iter_mut().find(|f| f.key == field.key) {
            existing.schema = field.schema;
        } else {
            target.push(field);
        }
    }
}

fn extract_object_shape_fields(
    expr: &Expression<'_>,
    env: &StaticZodEnv,
    resolved: &FxHashMap<String, SchemaIr>,
    rec: &mut RecExtractState,
) -> Option<Vec<ObjectFieldIr>> {
    let Expression::ObjectExpression(obj) = unwrap_parens(expr) else {
        return None;
    };
    let mut fields = Vec::with_capacity(obj.properties.len());
    for p in &obj.properties {
        match p {
            ObjectPropertyKind::ObjectProperty(op) => {
                let key = prop_key_name(&op.key)?;
                let schema = try_extract_zod_inner(None, &op.value, env, resolved, rec)?;
                merge_object_fields(&mut fields, vec![ObjectFieldIr { key, schema }]);
            }
            ObjectPropertyKind::SpreadProperty(sp) => {
                // Support `{ ...BaseSchema.shape, extra: z.string() }` when `BaseSchema` is a resolved object schema.
                let Expression::StaticMemberExpression(me) = unwrap_parens(&sp.argument) else {
                    return None;
                };
                if me.property.name.as_str() != "shape" {
                    return None;
                }
                let SchemaIr::Object {
                    fields: spread_fields,
                    ..
                } = try_extract_zod_inner(None, &me.object, env, resolved, rec)?
                else {
                    return None;
                };
                merge_object_fields(&mut fields, spread_fields);
            }
            ObjectPropertyKind::MethodProperty(_) => return None,
        }
    }
    Some(fields)
}

/// Match Zod v4 class constructor calls: `const ps = $constructor("ZodString", (inst, def) => ...)`.
fn extract_zod_class_ctor_name(init: &Expression<'_>) -> Option<&'static str> {
    let Expression::CallExpression(call) = unwrap_parens(init) else {
        return None;
    };
    if call.arguments.len() < 2 {
        return None;
    }
    let arg1 = call.arguments[1].as_expression().map(unwrap_parens)?;
    if !matches!(
        arg1,
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
    ) {
        return None;
    }
    let tag = eval_str(call.arguments[0].as_expression()?)?;
    match tag.as_str() {
        "ZodString" => Some("ZodString"),
        "ZodEmail" => Some("ZodEmail"),
        "ZodURL" => Some("ZodURL"),
        "ZodUUID" => Some("ZodUUID"),
        "ZodDate" => Some("ZodDate"),
        "ZodNumber" => Some("ZodNumber"),
        "ZodNumberFormat" => Some("ZodNumberFormat"),
        "ZodBoolean" => Some("ZodBoolean"),
        "ZodNull" => Some("ZodNull"),
        "ZodUndefined" => Some("ZodUndefined"),
        "ZodAny" => Some("ZodAny"),
        "ZodUnknown" => Some("ZodUnknown"),
        "ZodArray" => Some("ZodArray"),
        "ZodObject" => Some("ZodObject"),
        "ZodEnum" => Some("ZodEnum"),
        "ZodUnion" => Some("ZodUnion"),
        "ZodDiscriminatedUnion" => Some("ZodDiscriminatedUnion"),
        "ZodIntersection" => Some("ZodIntersection"),
        "ZodLiteral" => Some("ZodLiteral"),
        "ZodOptional" => Some("ZodOptional"),
        "ZodExactOptional" => Some("ZodExactOptional"),
        "ZodNullable" => Some("ZodNullable"),
        "ZodTuple" => Some("ZodTuple"),
        "ZodRecord" => Some("ZodRecord"),
        "ZodLazy" => Some("ZodLazy"),
        "ZodNever" => Some("ZodNever"),
        _ => None,
    }
}

/// Classify a Zod v4 constructor descriptor object literal (from `new Class({ ... })` or
/// `new Class(_params({ ... }))`). Uses a strict key allowlist so specialized/future core
/// helpers (e.g. `{ coerce: true }`, `{ version: "v4" }`, `{ pattern: ... }`) can NEVER
/// alias to plain non-coerced factories.
fn classify_zod_core_def_obj(obj: &oxc_ast::ast::ObjectExpression<'_>) -> Option<&'static str> {
    let mut def_type: Option<String> = None;
    let mut format_str: Option<String> = None;
    let mut has_check = false;
    let mut has_coerce = false;
    let mut has_element = false;

    for prop in &obj.properties {
        match prop {
            ObjectPropertyKind::SpreadProperty(_) => continue,
            ObjectPropertyKind::MethodProperty(_) => return None,
            ObjectPropertyKind::ObjectProperty(op) => {
                let k = prop_key_name(&op.key)?;
                match k.as_str() {
                    "type" => def_type = Some(eval_str(&op.value)?),
                    "format" => format_str = Some(eval_str(&op.value)?),
                    "check" => has_check = true,
                    "coerce" => has_coerce = eval_bool(&op.value)?,
                    "checks" => {
                        let Expression::ArrayExpression(arr) = unwrap_parens(&op.value) else {
                            return None;
                        };
                        if !arr.elements.is_empty() {
                            return None;
                        }
                    }
                    "abort" => {
                        if eval_bool(&op.value) != Some(false) {
                            return None;
                        }
                    }
                    "element" => has_element = true,
                    // Bail on any unknown key so specialized core helpers cannot alias.
                    _ => return None,
                }
            }
        }
    }

    match (def_type.as_deref()?, has_coerce) {
        ("string", false) if !has_check && format_str.is_none() && !has_element => Some("string"),
        ("string", true) if !has_check && format_str.is_none() && !has_element => {
            Some("coerced_string")
        }
        ("string", false) if format_str.as_deref() == Some("email") && !has_element => {
            Some("email")
        }
        ("string", false) if format_str.as_deref() == Some("url") && !has_element => Some("url"),
        ("string", false) if format_str.as_deref() == Some("uuid") && !has_element => Some("uuid"),
        ("date", false) if !has_check && format_str.is_none() && !has_element => Some("date"),
        ("date", true) if !has_check && format_str.is_none() && !has_element => {
            Some("coerced_date")
        }
        ("number", false) if !has_check && format_str.is_none() && !has_element => Some("number"),
        ("number", true) if !has_check && format_str.is_none() && !has_element => {
            Some("coerced_number")
        }
        ("number", false) if format_str.as_deref() == Some("safeint") && !has_element => {
            Some("int")
        }
        ("number", false) if format_str.as_deref() == Some("int32") && !has_element => {
            Some("int32")
        }
        ("number", false) if format_str.as_deref() == Some("uint32") && !has_element => {
            Some("uint32")
        }
        ("boolean", false) if !has_check && format_str.is_none() && !has_element => Some("boolean"),
        ("boolean", true) if !has_check && format_str.is_none() && !has_element => {
            Some("coerced_boolean")
        }
        ("null", false) if !has_check && format_str.is_none() && !has_element => Some("null"),
        ("undefined", false) if !has_check && format_str.is_none() && !has_element => {
            Some("undefined")
        }
        ("unknown", false) if !has_check && format_str.is_none() && !has_element => Some("unknown"),
        ("any", false) if !has_check && format_str.is_none() && !has_element => Some("any"),
        ("never", false) if !has_check && format_str.is_none() && !has_element => Some("never"),
        ("array", false) if !has_check && format_str.is_none() => Some("array"),
        _ => None,
    }
}

fn extract_new_def_obj<'a>(
    ne: &'a oxc_ast::ast::NewExpression<'a>,
) -> Option<&'a oxc_ast::ast::ObjectExpression<'a>> {
    if ne.arguments.len() != 1 {
        return None;
    }
    let arg0 = unwrap_parens(ne.arguments[0].as_expression()?);
    match arg0 {
        Expression::ObjectExpression(o) => Some(o),
        Expression::CallExpression(c) if c.arguments.len() == 1 => {
            if let Expression::ObjectExpression(o) = unwrap_parens(c.arguments[0].as_expression()?)
            {
                Some(o)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Match Zod v4 internal core helper functions:
/// `function _string(Class, params) { return new Class(_params({ type: "string", ... })); }`
/// `function _coercedNumber(Class, params) { return new Class(_params({ type: "number", coerce: true, ... })); }`
fn detect_zod_core_helper(
    func: &oxc_ast::ast::Function<'_>,
    body: &oxc_ast::ast::FunctionBody<'_>,
) -> Option<&'static str> {
    if body.statements.len() != 1 || func.params.items.is_empty() {
        return None;
    }
    let BindingPattern::BindingIdentifier(cls_param) = &func.params.items[0].pattern else {
        return None;
    };
    let Statement::ReturnStatement(ret) = &body.statements[0] else {
        return None;
    };
    let Expression::NewExpression(ne) = unwrap_parens(ret.argument.as_ref()?) else {
        return None;
    };
    let Expression::Identifier(callee) = unwrap_parens(&ne.callee) else {
        return None;
    };
    if callee.name.as_str() != cls_param.name.as_str() {
        return None;
    }
    let obj = extract_new_def_obj(ne)?;
    classify_zod_core_def_obj(obj)
}

/// Match tree-shaken direct Zod v4 factory functions emitted by Rolldown, Bun, and Vite:
///   - `function ms(e) { return ia(ps, e); }` -> `"string"`
///   - `function coercedNumber(e) { return _coercedNumber(ZodNumber, e); }` -> `"coerced_number"`
///   - `function Ys(e, t) { let n = { type: "object", shape: e ?? {}, ... }; return new Js(n); }` -> `"object"`
fn detect_direct_zod_factory(
    func: &oxc_ast::ast::Function<'_>,
    body: &oxc_ast::ast::FunctionBody<'_>,
    source: &str,
    zod_classes: &FxHashMap<&str, &'static str>,
    zod_core_helpers: &FxHashMap<&str, &'static str>,
) -> Option<&'static str> {
    let last_stmt = body.statements.last()?;
    let Statement::ReturnStatement(ret) = last_stmt else {
        return None;
    };
    let ret_expr = unwrap_parens(ret.argument.as_ref()?);

    // Case A: Single-statement delegation `return _string(ZodString, params);`
    // or `return _number(ZodNumber, { coerce: true, ...params });`
    if body.statements.len() == 1
        && let Expression::CallExpression(call) = ret_expr
        && let Expression::Identifier(helper_id) = unwrap_parens(&call.callee)
        && let Some(&base_canon) = zod_core_helpers.get(helper_id.name.as_str())
        && let Some(Expression::Identifier(cls_id)) =
            call.arguments.first().and_then(|a| a.as_expression()).map(unwrap_parens)
        && let Some(&cls_name) = zod_classes.get(cls_id.name.as_str())
    {
        let mut canon = base_canon;
        if let Some(arg1) = call.arguments.get(1).and_then(|a| a.as_expression())
            && let Expression::ObjectExpression(opt_obj) = unwrap_parens(arg1)
        {
            let mut inline_coerce: Option<bool> = None;
            for prop in &opt_obj.properties {
                match prop {
                    ObjectPropertyKind::SpreadProperty(_) => continue,
                    ObjectPropertyKind::MethodProperty(_) => return None,
                    ObjectPropertyKind::ObjectProperty(op) => {
                        let k = prop_key_name(&op.key)?;
                        if k == "coerce" {
                            inline_coerce = Some(eval_bool(&op.value)?);
                        } else {
                            // Unknown inline override (e.g. `format`, `checks`, `pattern`) -> bail.
                            return None;
                        }
                    }
                }
            }
            if let Some(c) = inline_coerce {
                canon = match (canon, c) {
                    ("string", true) | ("coerced_string", true) => "coerced_string",
                    ("number", true) | ("coerced_number", true) => "coerced_number",
                    ("boolean", true) | ("coerced_boolean", true) => "coerced_boolean",
                    ("date", true) | ("coerced_date", true) => "coerced_date",
                    ("string" | "number" | "boolean" | "date", false) => canon,
                    _ => return None,
                };
            }
        }
        let valid = matches!(
            (canon, cls_name),
            ("string" | "coerced_string", "ZodString")
                | ("email", "ZodEmail")
                | ("url", "ZodURL")
                | ("uuid", "ZodUUID")
                | ("date" | "coerced_date", "ZodDate")
                | ("number" | "coerced_number", "ZodNumber")
                | ("int" | "int32" | "uint32", "ZodNumberFormat")
                | ("boolean" | "coerced_boolean", "ZodBoolean")
                | ("null", "ZodNull")
                | ("undefined", "ZodUndefined")
                | ("unknown", "ZodUnknown")
                | ("any", "ZodAny")
                | ("never", "ZodNever")
                | ("array", "ZodArray")
        );
        if valid {
            return Some(canon);
        }
    }

    // Case B: Direct `return new <ZodClass>(...)` constructor
    if let Expression::NewExpression(ne) = ret_expr
        && let Expression::Identifier(cls_id) = unwrap_parens(&ne.callee)
        && let Some(&cls_name) = zod_classes.get(cls_id.name.as_str())
    {
        if matches!(cls_name, "ZodString" | "ZodNumber" | "ZodBoolean" | "ZodDate")
            && let Some(obj) = extract_new_def_obj(ne)
            && let Some(canon) = classify_zod_core_def_obj(obj)
        {
            let valid = matches!(
                (canon, cls_name),
                ("string" | "coerced_string", "ZodString")
                    | ("number" | "coerced_number", "ZodNumber")
                    | ("boolean" | "coerced_boolean", "ZodBoolean")
                    | ("date" | "coerced_date", "ZodDate")
            );
            if valid {
                return Some(canon);
            }
        }
        let sp = func.span();
        let fn_text = &source[sp.start as usize..sp.end as usize];
        return match cls_name {
            "ZodObject" => {
                if !fn_text.contains("catchall") {
                    Some("object")
                } else if fn_text.contains("never") {
                    Some("strictObject")
                } else if fn_text.contains("unknown") {
                    Some("looseObject")
                } else {
                    None
                }
            }
            "ZodEnum" if fn_text.contains("entries") => Some("enum"),
            "ZodUnion" if fn_text.contains("options") && !fn_text.contains("discriminator") => {
                Some("union")
            }
            "ZodDiscriminatedUnion" if fn_text.contains("discriminator") => {
                Some("discriminatedUnion")
            }
            "ZodIntersection" if fn_text.contains("left") && fn_text.contains("right") => {
                Some("intersection")
            }
            "ZodLiteral" if fn_text.contains("literal") => Some("literal"),
            "ZodOptional" if fn_text.contains("innerType") => Some("optional"),
            "ZodExactOptional" if fn_text.contains("innerType") => Some("exactOptional"),
            "ZodNullable" if fn_text.contains("innerType") => Some("nullable"),
            "ZodTuple" if fn_text.contains("items") => Some("tuple"),
            "ZodRecord" if fn_text.contains("valueType") => Some("record"),
            "ZodLazy" if fn_text.contains("getter") => Some("lazy"),
            "ZodBoolean" if fn_text.contains("boolean") && !fn_text.contains("coerce") => {
                Some("boolean")
            }
            "ZodNull" if fn_text.contains("null") => Some("null"),
            "ZodUndefined" if fn_text.contains("undefined") => Some("undefined"),
            "ZodAny" if fn_text.contains("any") => Some("any"),
            "ZodUnknown" if fn_text.contains("unknown") => Some("unknown"),
            "ZodNever" if fn_text.contains("never") => Some("never"),
            "ZodArray" if fn_text.contains("element") => Some("array"),
            _ => None,
        };
    }

    None
}

