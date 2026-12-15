use crate::closed_fn::verify_closed_pure_fn;
use alloyc_mir::unwrap_parens;
use crate::ir::{MultipleOfMode, ObjectFieldIr, ObjectMode, SchemaIr, SpecialLiteral, StringStep};
use oxc_ast::ast::{
    ArrowFunctionBody, BindingPattern, Expression, ObjectPropertyKind, Program, PropertyKey,
    Statement, UnaryOperator,
};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};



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

fn eval_json_const(expr: &Expression<'_>) -> Option<serde_json::Value> {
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
        Expression::ArrayExpression(arr) => {
            let mut out = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                out.push(eval_json_const(el.as_expression()?)?);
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
                map.insert(k, eval_json_const(&op.value)?);
            }
            Some(serde_json::Value::Object(map))
        }
        // Pure 0-arg thunk returning a constant JSON value: `() => ({})`, `() => []`, `() => null`
        Expression::ArrowFunctionExpression(arrow)
            if arrow.params.items.is_empty() && !arrow.r#async =>
        {
            if let Some(body_expr) = arrow.body.as_expression() {
                return eval_json_const(body_expr);
            }
            if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body
                && fb.statements.len() == 1
                && let Statement::ReturnStatement(ret) = &fb.statements[0]
            {
                return ret.argument.as_ref().and_then(eval_json_const);
            }
            None
        }
        _ => None,
    }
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

fn extract_thunk_body<'a>(expr: &'a Expression<'a>) -> Option<&'a Expression<'a>> {
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(arrow)
            if arrow.params.items.is_empty() && !arrow.r#async =>
        {
            if let Some(e) = arrow.body.as_expression() {
                return Some(e);
            }
            if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body
                && fb.statements.len() == 1
                && let Statement::ReturnStatement(ret) = &fb.statements[0]
            {
                return ret.argument.as_ref();
            }
            None
        }
        Expression::FunctionExpression(f)
            if f.params.items.is_empty() && !f.r#async && !f.generator =>
        {
            let body = f.body.as_ref()?;
            if body.statements.len() == 1
                && let Statement::ReturnStatement(ret) = &body.statements[0]
            {
                return ret.argument.as_ref();
            }
            None
        }
        _ => None,
    }
}

fn extract_getter_ident(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::Identifier(id) => Some(id.name.as_str().to_string()),
        Expression::ArrowFunctionExpression(arrow) if arrow.params.items.is_empty() => {
            if let Some(expr) = arrow.body.as_expression()
                && let Expression::Identifier(id) = unwrap_parens(expr)
            {
                return Some(id.name.as_str().to_string());
            } else if let ArrowFunctionBody::FunctionBody(fb) = &arrow.body
                && fb.statements.len() == 1
                && let Statement::ReturnStatement(ret) = &fb.statements[0]
                && let Some(Expression::Identifier(id)) = ret.argument.as_ref().map(unwrap_parens)
            {
                return Some(id.name.as_str().to_string());
            }
            None
        }
        _ => None,
    }
}

fn canonical_valibot_fn(name: &str) -> Option<&'static str> {
    match name {
        "string" => Some("string"),
        "number" => Some("number"),
        "boolean" => Some("boolean"),
        "null_" | "null" => Some("null_"),
        "undefined_" | "undefined" => Some("undefined_"),
        "never" => Some("never"),
        "any" => Some("any"),
        "unknown" => Some("unknown"),
        "literal" => Some("literal"),
        "picklist" => Some("picklist"),
        "optional" => Some("optional"),
        "exactOptional" => Some("exactOptional"),
        "nullable" => Some("nullable"),
        "nullish" => Some("nullish"),
        "fallback" => Some("fallback"),
        "array" => Some("array"),
        "tuple" => Some("tuple"),
        "tupleWithRest" => Some("tupleWithRest"),
        "object" => Some("object"),
        "strictObject" => Some("strictObject"),
        "looseObject" => Some("looseObject"),
        "objectWithRest" => Some("objectWithRest"),
        "record" => Some("record"),
        "union" => Some("union"),
        "variant" => Some("variant"),
        "intersect" => Some("intersect"),
        "lazy" => Some("lazy"),
        "pipe" => Some("pipe"),
        "custom" => Some("custom"),
        // Pipe validations & transformations
        "minLength" => Some("minLength"),
        "maxLength" => Some("maxLength"),
        "length" => Some("length"),
        "nonEmpty" => Some("nonEmpty"),
        "startsWith" => Some("startsWith"),
        "endsWith" => Some("endsWith"),
        "includes" => Some("includes"),
        "email" => Some("email"),
        "url" => Some("url"),
        "uuid" => Some("uuid"),
        "regex" => Some("regex"),
        "trim" => Some("trim"),
        "trimStart" => Some("trimStart"),
        "trimEnd" => Some("trimEnd"),
        "toLowerCase" => Some("toLowerCase"),
        "toUpperCase" => Some("toUpperCase"),
        "integer" => Some("integer"),
        "finite" => Some("finite"),
        "minValue" => Some("minValue"),
        "maxValue" => Some("maxValue"),
        "gtValue" => Some("gtValue"),
        "ltValue" => Some("ltValue"),
        "multipleOf" => Some("multipleOf"),
        "toNumber" => Some("toNumber"),
        "toString" => Some("toString"),
        "toBoolean" => Some("toBoolean"),
        "readonly" => Some("readonly"),
        "brand" => Some("brand"),
        "flavor" => Some("flavor"),
        "check" => Some("check"),
        "transform" => Some("transform"),
        _ => None,
    }
}

fn canonical_valibot_kind_type(kind: &str, ty: &str) -> Option<&'static str> {
    match (kind, ty) {
        ("schema", "string") => Some("string"),
        ("schema", "number") => Some("number"),
        ("schema", "boolean") => Some("boolean"),
        ("schema", "null") => Some("null_"),
        ("schema", "undefined") => Some("undefined_"),
        ("schema", "never") => Some("never"),
        ("schema", "any") => Some("any"),
        ("schema", "unknown") => Some("unknown"),
        ("schema", "date") => Some("date"),
        ("schema", "literal") => Some("literal"),
        ("schema", "picklist") => Some("picklist"),
        ("schema", "enum") => Some("enum_"),
        ("schema", "array") => Some("array"),
        ("schema", "tuple") => Some("tuple"),
        ("schema", "tuple_with_rest") => Some("tupleWithRest"),
        ("schema", "object") => Some("object"),
        ("schema", "strict_object") => Some("strictObject"),
        ("schema", "loose_object") => Some("looseObject"),
        ("schema", "object_with_rest") => Some("objectWithRest"),
        ("schema", "record") => Some("record"),
        ("schema", "union") => Some("union"),
        ("schema", "variant") => Some("variant"),
        ("schema", "intersect") => Some("intersect"),
        ("schema", "optional") => Some("optional"),
        ("schema", "exact_optional") => Some("exactOptional"),
        ("schema", "nullable") => Some("nullable"),
        ("schema", "nullish") => Some("nullish"),
        ("schema", "non_optional") => Some("nonOptional"),
        ("schema", "fallback") => Some("fallback"),
        ("schema", "lazy") => Some("lazy"),
        ("schema", "custom") => Some("custom"),
        ("validation", "min_length") => Some("minLength"),
        ("validation", "max_length") => Some("maxLength"),
        ("validation", "length") => Some("length"),
        ("validation", "non_empty") => Some("nonEmpty"),
        ("validation", "email") => Some("email"),
        ("validation", "url") => Some("url"),
        ("validation", "uuid") => Some("uuid"),
        ("validation", "regex") => Some("regex"),
        ("validation", "starts_with") => Some("startsWith"),
        ("validation", "ends_with") => Some("endsWith"),
        ("validation", "includes") => Some("includes"),
        ("validation", "integer") => Some("integer"),
        ("validation", "finite") => Some("finite"),
        ("validation", "min_value") => Some("minValue"),
        ("validation", "max_value") => Some("maxValue"),
        ("validation", "gt_value") => Some("gtValue"),
        ("validation", "lt_value") => Some("ltValue"),
        ("validation", "multiple_of") => Some("multipleOf"),
        ("validation", "check") => Some("check"),
        ("transformation", "trim") => Some("trim"),
        ("transformation", "to_lower_case") => Some("toLowerCase"),
        ("transformation", "to_upper_case") => Some("toUpperCase"),
        ("transformation", "to_number") => Some("toNumber"),
        ("transformation", "to_string") => Some("toString"),
        ("transformation", "to_boolean") => Some("toBoolean"),
        ("transformation", "readonly") => Some("readonly"),
        ("transformation", "brand") => Some("brand"),
        ("transformation", "flavor") => Some("flavor"),
        ("transformation", "transform") => Some("transform"),
        _ => None,
    }
}

fn is_falsy_bool_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::BooleanLiteral(b) => !b.value,
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(n) if n.value != 0.0)
        }
        _ => false,
    }
}

fn is_truthy_bool_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::BooleanLiteral(b) => b.value,
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            matches!(unwrap_parens(&u.argument), Expression::NumericLiteral(n) if n.value == 0.0)
        }
        _ => false,
    }
}

/// Structurally fingerprint a (possibly minified) Valibot v1 factory function from its returned
/// object literal `{ kind: "schema"|"validation"|"transformation", type: "...", "~run"(...) }`
/// or `pipe`'s `{ ...items[0], pipe: ..., "~run"(...) }`.
fn fingerprint_valibot_return_obj(ret_expr: &Expression<'_>) -> Option<&'static str> {
    let u = unwrap_parens(ret_expr);
    let obj = match u {
        Expression::ObjectExpression(o) => o,
        // Valibot 1.2+ wraps schema/pipe return objects in `_standardSchema({ ... })` (minified `Xt({ ... })`).
        Expression::CallExpression(call) if call.arguments.len() == 1 => {
            if let Some(Expression::ObjectExpression(o)) =
                call.arguments[0].as_expression().map(unwrap_parens)
            {
                o
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let mut kind: Option<String> = None;
    let mut ty: Option<String> = None;
    let mut has_tilde_run = false;
    let mut has_reference = false;
    let mut has_pipe = false;
    let mut has_spread = false;
    let mut is_async = false;

    for prop in &obj.properties {
        match prop {
            ObjectPropertyKind::SpreadProperty(_) => {
                has_spread = true;
            }
            ObjectPropertyKind::MethodProperty(mp) => {
                if prop_key_name(&mp.key).as_deref() == Some("~run") {
                    has_tilde_run = true;
                }
            }
            ObjectPropertyKind::ObjectProperty(op) => {
                let Some(k) = prop_key_name(&op.key) else {
                    continue;
                };
                match k.as_str() {
                    "kind" => kind = eval_str(&op.value),
                    "type" => ty = eval_str(&op.value),
                    "~run" => has_tilde_run = true,
                    "reference" => has_reference = true,
                    "pipe" => has_pipe = true,
                    "async" => {
                        if is_truthy_bool_expr(&op.value) {
                            is_async = true;
                        } else if !is_falsy_bool_expr(&op.value) {
                            // Dynamic `async` is allowed on wrappers like `optional`/`object`? No,
                            // Valibot sync wrappers always set `async: false` (`!1`); async variants set `true` (`!0`).
                            is_async = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if is_async {
        return None;
    }

    // `pipe(root, ...items)` returns `{ ...root, pipe: [...], "~run"(...) }`
    if has_spread && has_pipe && has_tilde_run && kind.is_none() {
        return Some("pipe");
    }

    let (Some(k), Some(t)) = (kind.as_deref(), ty.as_deref()) else {
        return None;
    };
    if !has_tilde_run && !has_reference {
        return None;
    }
    canonical_valibot_kind_type(k, t)
}

fn fingerprint_valibot_fn_body(stmts: &[Statement<'_>]) -> Option<&'static str> {
    for stmt in stmts.iter().rev() {
        if let Statement::ReturnStatement(ret) = stmt
            && let Some(arg) = &ret.argument
            && let Some(canon) = fingerprint_valibot_return_obj(arg)
        {
            return Some(canon);
        }
    }
    None
}

fn fingerprint_valibot_init_expr(expr: &Expression<'_>) -> Option<&'static str> {
    match unwrap_parens(expr) {
        Expression::FunctionExpression(f) if !f.r#async && !f.generator => {
            let body = f.body.as_ref()?;
            fingerprint_valibot_fn_body(&body.statements)
        }
        Expression::ArrowFunctionExpression(a) if !a.r#async => {
            if let Some(body_expr) = a.body.as_expression() {
                return fingerprint_valibot_return_obj(body_expr);
            }
            if let ArrowFunctionBody::FunctionBody(fb) = &a.body {
                return fingerprint_valibot_fn_body(&fb.statements);
            }
            None
        }
        _ => None,
    }
}

/// Detect verified Valibot namespace objects (`v`, `valibot_exports`, etc.) and direct tree-shaken
/// Valibot factory functions (including minified 1-2 char names!) so static Valibot schemas bypass
/// QuickJS completely!
pub struct StaticValibotEnv {
    pub namespaces: FxHashSet<String>,
    pub direct_fns: FxHashMap<String, &'static str>,
}

impl StaticValibotEnv {
    pub fn detect(
        program: &Program<'_>,
        source: &str,
        provenance: Option<&alloyc_adapter::ProvenanceIndex>,
    ) -> Self {
        let mut namespaces = FxHashSet::default();
        let mut direct_fns: FxHashMap<String, &'static str> = FxHashMap::default();

        // Recognize direct ESM imports (`import * as v from "valibot"`, `import { object, string } from "valibot"`)
        for stmt in &program.body {
            if let Statement::ImportDeclaration(imp) = stmt {
                let Some(src) = imp.source.value.as_str() else {
                    continue;
                };
                if (src == "valibot" || src.starts_with("valibot/"))
                    && let Some(specs) = &imp.specifiers
                {
                    for spec in specs {
                        match spec {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                                namespaces.insert(n.local.name.as_str().to_string());
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(s) => {
                                let orig = s.imported.name().as_str();
                                let local = s.local.name.as_str();
                                if let Some(canon) = canonical_valibot_fn(orig) {
                                    direct_fns.insert(local.to_string(), canon);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        if let Some(prov) = provenance {
            let imports = prov.cross_chunk_imports();
            for (local, origin) in &imports.symbols {
                if origin.package != "valibot" {
                    continue;
                }
                if origin.is_namespace {
                    namespaces.insert(local.clone());
                } else if let Some(orig) = origin.original_name.as_deref()
                    && let Some(canon) = canonical_valibot_fn(orig)
                {
                    direct_fns.insert(local.clone(), canon);
                }
            }
            for (ns_name, ns) in &imports.namespaces {
                if ns.sole_package.as_deref() == Some("valibot") {
                    namespaces.insert(ns_name.clone());
                }
            }
        }

        // Hoist full-source substring scans ONCE before iterating statements (prevents O(N*M) scans!).
        let has_tilde_run = source.contains("~run");
        if provenance.is_none_or(|p| !p.has_sourcemap())
            && !has_tilde_run
            && !source.contains("kind:")
            && namespaces.is_empty()
            && direct_fns.is_empty()
        {
            return Self {
                namespaces,
                direct_fns,
            };
        }

        for stmt in &program.body {
            match stmt {
                // 1. Direct function declarations inside valibot package (or structurally recognized without provenance,
                //    including minified 1-2 char names like `function Ft(e){return{kind:"schema",type:"string",...}}`).
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        let raw = id.name.as_str();
                        let stripped = raw.trim_end_matches(|c: char| c.is_ascii_digit());
                        let mut matched = None;
                        if let Some(canon) =
                            canonical_valibot_fn(raw).or_else(|| canonical_valibot_fn(stripped))
                        {
                            let sp = stmt.span();
                            let is_valibot_pkg = provenance
                                .is_some_and(|p| p.pkg_at(sp.start as usize) == "valibot");
                            let is_valibot_fn_body = if is_valibot_pkg {
                                true
                            } else {
                                let text = &source[sp.start as usize..sp.end as usize];
                                (has_tilde_run && text.contains("~run"))
                                    || (text.contains("kind:")
                                        && (text.contains("\"schema\"")
                                            || text.contains("\"validation\"")
                                            || text.contains("\"transformation\"")
                                            || text.contains("\"metadata\"")))
                            };
                            if is_valibot_fn_body {
                                matched = Some(canon);
                            }
                        }
                        if matched.is_none()
                            && has_tilde_run
                            && !f.r#async
                            && !f.generator
                            && let Some(body) = &f.body
                        {
                            matched = fingerprint_valibot_fn_body(&body.statements);
                        }
                        if let Some(canon) = matched {
                            direct_fns.insert(raw.to_string(), canon);
                        }
                    }
                }
                // 1b. Minified/bundled `var Ft = e => ({ kind: "schema", type: "string", ... })`
                Statement::VariableDeclaration(vd) if has_tilde_run => {
                    for d in &vd.declarations {
                        if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init)
                            && let Some(canon) = fingerprint_valibot_init_expr(init)
                        {
                            direct_fns.insert(id.name.as_str().to_string(), canon);
                        }
                    }
                }
                // 2. `__export(valibot_exports, { object: () => object, string: () => string, ... })`
                Statement::ExpressionStatement(es) => {
                    if let Expression::CallExpression(call) = unwrap_parens(&es.expression)
                        && call.arguments.len() == 2
                        && let (
                            Some(Expression::Identifier(ns_id)),
                            Some(Expression::ObjectExpression(obj)),
                        ) = (
                            call.arguments[0].as_expression().map(unwrap_parens),
                            call.arguments[1].as_expression().map(unwrap_parens),
                        )
                    {
                        let is_valibot_pkg = provenance
                            .is_some_and(|p| p.pkg_at(stmt.span().start as usize) == "valibot");
                        if is_valibot_pkg || has_tilde_run {
                            let mut matched_valibot_exports = 0usize;
                            for p in &obj.properties {
                                if let ObjectPropertyKind::ObjectProperty(op) = p
                                    && let Some(k) = prop_key_name(&op.key)
                                {
                                    let getter_known = extract_getter_ident(&op.value)
                                        .is_some_and(|fn_name| direct_fns.contains_key(&fn_name));
                                    if getter_known
                                        || matches!(
                                            k.as_str(),
                                            "strictObject"
                                                | "looseObject"
                                                | "objectWithRest"
                                                | "safeParse"
                                                | "parse"
                                                | "minLength"
                                                | "exactOptional"
                                                | "picklist"
                                                | "variant"
                                                | "fallback"
                                                | "nullish"
                                        )
                                    {
                                        matched_valibot_exports += 1;
                                    }
                                }
                            }
                            if matched_valibot_exports >= 2 {
                                namespaces.insert(ns_id.name.as_str().to_string());
                                for p in &obj.properties {
                                    if let ObjectPropertyKind::ObjectProperty(op) = p
                                        && let Some(k) = prop_key_name(&op.key)
                                        && let Some(canon) = canonical_valibot_fn(&k)
                                        && let Some(fn_name) = extract_getter_ident(&op.value)
                                    {
                                        direct_fns.insert(fn_name, canon);
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Propagate simple namespace and direct-function aliases (`var v = valibot_exports; var s = Ft;`)
        if !namespaces.is_empty() || !direct_fns.is_empty() {
            for _ in 0..3 {
                let prev = namespaces.len() + direct_fns.len();
                for stmt in &program.body {
                    if let Statement::VariableDeclaration(vd) = stmt {
                        for d in &vd.declarations {
                            if let (BindingPattern::BindingIdentifier(lhs), Some(init)) =
                                (&d.id, &d.init)
                                && let Expression::Identifier(rhs) = unwrap_parens(init)
                            {
                                if namespaces.contains(rhs.name.as_str()) {
                                    namespaces.insert(lhs.name.as_str().to_string());
                                }
                                if let Some(&canon) = direct_fns.get(rhs.name.as_str()) {
                                    direct_fns.insert(lhs.name.as_str().to_string(), canon);
                                }
                            }
                        }
                    }
                }
                if namespaces.len() + direct_fns.len() == prev {
                    break;
                }
            }
        }

        Self {
            namespaces,
            direct_fns,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.namespaces.is_empty() && self.direct_fns.is_empty()
    }

    fn resolve_call_name(&self, callee: &Expression<'_>) -> Option<&'static str> {
        match unwrap_parens(callee) {
            Expression::Identifier(id) => self.direct_fns.get(id.name.as_str()).copied(),
            Expression::StaticMemberExpression(me) => {
                if let Expression::Identifier(obj_id) = unwrap_parens(&me.object)
                    && self.namespaces.contains(obj_id.name.as_str())
                {
                    return canonical_valibot_fn(me.property.name.as_str());
                }
                None
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct RecExtractState {
    next_id: usize,
    active: FxHashMap<String, (usize, bool)>,
}

/// Pure-Rust static Valibot AST extractor. Returns `Some(SchemaIr)` ONLY when the expression is a
/// 100% statically known Valibot v1 schema with exact parity; otherwise returns `None` to fall back to QuickJS.
pub fn try_extract_valibot_expr_for_binding(
    binding_name: Option<&str>,
    expr: &Expression<'_>,
    source: &str,
    env: &StaticValibotEnv,
    resolved: &FxHashMap<String, SchemaIr>,
) -> Option<SchemaIr> {
    let mut rec = RecExtractState::default();
    try_extract_valibot_inner(binding_name, expr, source, env, resolved, &mut rec)
}

/// Match `Infinity`, `-Infinity`, `Number.POSITIVE_INFINITY`, or `Number.NEGATIVE_INFINITY`.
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

/// Extract an optional static string error message argument (`undefined` or string literal).
/// Returns `None` if an argument is present but NOT a static string (e.g. a dynamic message
/// callback `(issue) => ...`), causing static extraction to bail out cleanly to native Valibot.
fn extract_opt_msg(arg: Option<&oxc_ast::ast::Argument<'_>>) -> Option<Option<String>> {
    let Some(a) = arg else {
        return Some(None);
    };
    let expr = unwrap_parens(a.as_expression()?);
    if matches!(expr, Expression::Identifier(id) if id.name.as_str() == "undefined") {
        return Some(None);
    }
    eval_str(expr).map(Some)
}

fn try_extract_valibot_inner(
    binding_name: Option<&str>,
    expr: &Expression<'_>,
    source: &str,
    env: &StaticValibotEnv,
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
    let name = env.resolve_call_name(&call.callee)?;

    match name {
        "string" if call.arguments.len() <= 1 => {
            let msg = extract_opt_msg(call.arguments.first())?;
            let mut s = SchemaIr::plain_string();
            if let SchemaIr::String { msg: ref mut m, .. } = s {
                *m = msg;
            }
            Some(s)
        }
        "number" if call.arguments.len() <= 1 => {
            let msg = extract_opt_msg(call.arguments.first())?;
            Some(SchemaIr::Number {
                coerce: false,
                int: false,
                finite: false,
                min: None,
                min_exclusive: false,
                max: None,
                max_exclusive: false,
                multiple_of: None,
                multiple_of_mode: MultipleOfMode::ExactMod,
                msg,
            })
        }
        "boolean" if call.arguments.len() <= 1 => {
            let msg = extract_opt_msg(call.arguments.first())?;
            Some(SchemaIr::Boolean { coerce: false, msg })
        }
        "null_" if call.arguments.len() <= 1 => {
            if extract_opt_msg(call.arguments.first())?.is_some() {
                return None;
            }
            Some(SchemaIr::Null)
        }
        "undefined_" if call.arguments.len() <= 1 => {
            if extract_opt_msg(call.arguments.first())?.is_some() {
                return None;
            }
            Some(SchemaIr::Undefined)
        }
        "never" if call.arguments.len() <= 1 => {
            if extract_opt_msg(call.arguments.first())?.is_some() {
                return None;
            }
            Some(SchemaIr::Never)
        }
        "any" | "unknown" if call.arguments.is_empty() => Some(SchemaIr::Any),
        "literal" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let arg0 = call.arguments[0].as_expression()?;
            let msg = extract_opt_msg(call.arguments.get(1))?;
            if let Some(sp) = eval_special_literal(arg0) {
                return Some(SchemaIr::Literal {
                    value: serde_json::Value::Null,
                    special: Some(sp),
                    msg,
                });
            }
            let val = eval_json_const(arg0)?;
            match val {
                serde_json::Value::String(_)
                | serde_json::Value::Number(_)
                | serde_json::Value::Bool(_)
                | serde_json::Value::Null => Some(SchemaIr::Literal {
                    value: val,
                    special: None,
                    msg,
                }),
                _ => None,
            }
        }
        "picklist" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            let msg = extract_opt_msg(call.arguments.get(1))?;
            let mut values = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                values.push(eval_str(el.as_expression()?)?);
            }
            Some(SchemaIr::Enum { values, msg })
        }
        "custom" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let fn_expr = call.arguments[0].as_expression()?;
            let msg = extract_opt_msg(call.arguments.get(1))?;
            let sp = fn_expr.span();
            let clean = verify_closed_pure_fn(&source[sp.start as usize..sp.end as usize])?;
            Some(SchemaIr::CustomCheck {
                inner: Box::new(SchemaIr::Any),
                predicate_js: clean,
                msg,
            })
        }
        "optional" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let inner = try_extract_valibot_inner(
                None,
                call.arguments[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            if call.arguments.len() == 2 {
                let dv = eval_json_const(call.arguments[1].as_expression()?)?;
                Some(SchemaIr::Default {
                    inner: Box::new(inner),
                    default_value: dv,
                })
            } else {
                Some(SchemaIr::Optional {
                    inner: Box::new(inner),
                })
            }
        }
        "exactOptional" if call.arguments.len() == 1 => {
            let inner = try_extract_valibot_inner(
                None,
                call.arguments[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            Some(SchemaIr::ExactOptional {
                inner: Box::new(inner),
            })
        }
        "nullable" if call.arguments.len() == 1 => {
            let inner = try_extract_valibot_inner(
                None,
                call.arguments[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            Some(SchemaIr::Nullable {
                inner: Box::new(inner),
            })
        }
        "nullish" if call.arguments.len() == 1 => {
            let inner = try_extract_valibot_inner(
                None,
                call.arguments[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            Some(SchemaIr::Optional {
                inner: Box::new(SchemaIr::Nullable {
                    inner: Box::new(inner),
                }),
            })
        }
        "fallback" if call.arguments.len() == 2 => {
            let inner = try_extract_valibot_inner(
                None,
                call.arguments[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            let fb = eval_json_const(call.arguments[1].as_expression()?)?;
            Some(SchemaIr::Catch {
                inner: Box::new(inner),
                fallback_value: fb,
            })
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
            let body = try_extract_valibot_inner(None, body_expr, source, env, resolved, rec);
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
        "array" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let el = try_extract_valibot_inner(
                None,
                call.arguments[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            Some(SchemaIr::Array {
                element: Box::new(el),
                min: None,
                max: None,
                exact_len: None,
            })
        }
        "tuple" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            let mut items = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                items.push(try_extract_valibot_inner(
                    None,
                    el.as_expression()?,
                    source,
                    env,
                    resolved,
                    rec,
                )?);
            }
            Some(SchemaIr::Tuple { items, rest: None })
        }
        "tupleWithRest" if call.arguments.len() >= 2 && call.arguments.len() <= 3 => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            let mut items = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                items.push(try_extract_valibot_inner(
                    None,
                    el.as_expression()?,
                    source,
                    env,
                    resolved,
                    rec,
                )?);
            }
            let rest = try_extract_valibot_inner(
                None,
                call.arguments[1].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            Some(SchemaIr::Tuple {
                items,
                rest: Some(Box::new(rest)),
            })
        }
        "object" | "strictObject" | "looseObject" | "objectWithRest"
            if !call.arguments.is_empty() =>
        {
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
                let schema =
                    try_extract_valibot_inner(None, &op.value, source, env, resolved, rec)?;
                fields.push(ObjectFieldIr { key, schema });
            }
            let mode = match name {
                "strictObject" => ObjectMode::Strict,
                "looseObject" => ObjectMode::Passthrough,
                _ => ObjectMode::Strip,
            };
            let catchall = if name == "objectWithRest" {
                let r = try_extract_valibot_inner(
                    None,
                    call.arguments.get(1)?.as_expression()?,
                    source,
                    env,
                    resolved,
                    rec,
                )?;
                Some(Box::new(r))
            } else {
                None
            };
            Some(SchemaIr::Object {
                fields,
                strict: mode == ObjectMode::Strict,
                mode,
                catchall,
                preserve_descriptors: false,
            })
        }
        "record" if call.arguments.len() >= 2 && call.arguments.len() <= 3 => {
            let key_ir = try_extract_valibot_inner(
                None,
                call.arguments[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            let key = match &key_ir {
                SchemaIr::String {
                    steps,
                    coerce: false,
                    ..
                } if steps.is_empty() => None,
                SchemaIr::String { .. } | SchemaIr::Enum { .. } => Some(Box::new(key_ir)),
                _ => return None,
            };
            let value = try_extract_valibot_inner(
                None,
                call.arguments[1].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            Some(SchemaIr::Record {
                value: Box::new(value),
                key,
                exhaustive: false,
            })
        }
        "union" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            if arr.elements.is_empty() {
                return None;
            }
            let mut options = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                options.push(try_extract_valibot_inner(
                    None,
                    el.as_expression()?,
                    source,
                    env,
                    resolved,
                    rec,
                )?);
            }
            Some(SchemaIr::Union {
                options,
                discriminator: None,
                msg: None,
            })
        }
        "variant" if call.arguments.len() >= 2 && call.arguments.len() <= 3 => {
            let disc = eval_str(call.arguments[0].as_expression()?)?;
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[1].as_expression()?)
            else {
                return None;
            };
            if arr.elements.is_empty() {
                return None;
            }
            let mut options = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                options.push(try_extract_valibot_inner(
                    None,
                    el.as_expression()?,
                    source,
                    env,
                    resolved,
                    rec,
                )?);
            }
            Some(SchemaIr::Union {
                options,
                discriminator: Some(disc),
                msg: None,
            })
        }
        "intersect" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let Expression::ArrayExpression(arr) = unwrap_parens(call.arguments[0].as_expression()?)
            else {
                return None;
            };
            if arr.elements.is_empty() {
                return None;
            }
            let mut acc = try_extract_valibot_inner(
                None,
                arr.elements[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            for el in arr.elements.iter().skip(1) {
                let right = try_extract_valibot_inner(
                    None,
                    el.as_expression()?,
                    source,
                    env,
                    resolved,
                    rec,
                )?;
                acc = SchemaIr::Intersection {
                    left: Box::new(acc),
                    right: Box::new(right),
                    allow_peer_keys: false,
                };
            }
            Some(acc)
        }
        "pipe" if !call.arguments.is_empty() => {
            let mut cur = try_extract_valibot_inner(
                None,
                call.arguments[0].as_expression()?,
                source,
                env,
                resolved,
                rec,
            )?;
            for arg in call.arguments.iter().skip(1) {
                let act_expr = unwrap_parens(arg.as_expression()?);
                cur = apply_valibot_pipe_step(cur, act_expr, source, env, resolved, rec)?;
            }
            Some(cur)
        }
        _ => None,
    }
}

fn apply_valibot_pipe_step(
    mut cur: SchemaIr,
    act_expr: &Expression<'_>,
    source: &str,
    env: &StaticValibotEnv,
    resolved: &FxHashMap<String, SchemaIr>,
    rec: &mut RecExtractState,
) -> Option<SchemaIr> {
    let Expression::CallExpression(call) = act_expr else {
        // Could be a schema identifier in pipe (`v.pipe(NotArraySchema, MyObjSchema)`)
        let next = try_extract_valibot_inner(None, act_expr, source, env, resolved, rec)?;
        return Some(SchemaIr::Pipe {
            input: Box::new(cur),
            output: Box::new(next),
        });
    };
    let name = env.resolve_call_name(&call.callee)?;
    match name {
        "brand" | "flavor" => Some(cur),
        "readonly" => Some(SchemaIr::Readonly {
            inner: Box::new(cur),
        }),
        "toNumber" => Some(SchemaIr::Pipe {
            input: Box::new(cur),
            output: Box::new(SchemaIr::Number {
                coerce: true,
                int: false,
                finite: false,
                min: None,
                min_exclusive: false,
                max: None,
                max_exclusive: false,
                multiple_of: None,
                multiple_of_mode: MultipleOfMode::ExactMod,
                msg: None,
            }),
        }),
        "toString" => {
            let mut s = SchemaIr::plain_string();
            if let SchemaIr::String { ref mut coerce, .. } = s {
                *coerce = true;
            }
            Some(SchemaIr::Pipe {
                input: Box::new(cur),
                output: Box::new(s),
            })
        }
        "toBoolean" => Some(SchemaIr::Pipe {
            input: Box::new(cur),
            output: Box::new(SchemaIr::Boolean { coerce: true, msg: None }),
        }),
        "check" if !call.arguments.is_empty() && call.arguments.len() <= 2 => {
            let fn_expr = call.arguments[0].as_expression()?;
            let msg = extract_opt_msg(call.arguments.get(1))?;
            let sp = fn_expr.span();
            let clean = verify_closed_pure_fn(&source[sp.start as usize..sp.end as usize])?;
            Some(SchemaIr::CustomCheck {
                inner: Box::new(cur),
                predicate_js: clean,
                msg,
            })
        }
        "transform" if call.arguments.len() == 1 => {
            let fn_expr = call.arguments[0].as_expression()?;
            let sp = fn_expr.span();
            let clean = verify_closed_pure_fn(&source[sp.start as usize..sp.end as usize])?;
            Some(SchemaIr::CustomTransform {
                inner: Box::new(cur),
                transform_js: clean,
            })
        }
        "trim" | "trimStart" | "trimEnd" | "toLowerCase" | "toUpperCase"
            if call.arguments.is_empty() =>
        {
            if let SchemaIr::String { ref mut steps, .. } = cur {
                steps.push(match name {
                    "trim" => StringStep::Trim,
                    "trimStart" => StringStep::TrimStart,
                    "trimEnd" => StringStep::TrimEnd,
                    "toLowerCase" => StringStep::ToLower,
                    _ => StringStep::ToUpper,
                });
                Some(cur)
            } else {
                None
            }
        }
        "minLength" | "maxLength" | "length" if !call.arguments.is_empty() => {
            let v = eval_num(call.arguments[0].as_expression()?)?;
            if v < 0.0 || v.fract() != 0.0 {
                return None;
            }
            let msg = extract_opt_msg(call.arguments.get(1))?;
            let n = v as usize;
            match &mut cur {
                SchemaIr::String { steps, .. } => {
                    steps.push(match name {
                        "minLength" => StringStep::Min { n, msg },
                        "maxLength" => StringStep::Max { n, msg },
                        _ => StringStep::Length { n, msg },
                    });
                    Some(cur)
                }
                SchemaIr::Array {
                    min,
                    max,
                    exact_len,
                    ..
                } => {
                    if msg.is_some() {
                        return None;
                    }
                    match name {
                        "minLength" => *min = Some(min.map_or(n, |m| m.max(n))),
                        "maxLength" => *max = Some(max.map_or(n, |m| m.min(n))),
                        _ => *exact_len = Some(n),
                    }
                    Some(cur)
                }
                _ => None,
            }
        }
        "nonEmpty" if call.arguments.len() <= 1 => {
            let msg = extract_opt_msg(call.arguments.first())?;
            match &mut cur {
                SchemaIr::String { steps, .. } => {
                    steps.push(StringStep::Min { n: 1, msg });
                    Some(cur)
                }
                SchemaIr::Array { min, .. } => {
                    if msg.is_some() {
                        return None;
                    }
                    *min = Some(min.map_or(1, |m| m.max(1)));
                    Some(cur)
                }
                _ => None,
            }
        }
        "startsWith" | "endsWith" | "includes" if !call.arguments.is_empty() => {
            let arg = eval_str(call.arguments[0].as_expression()?)?;
            let msg = extract_opt_msg(call.arguments.get(1))?;
            if let SchemaIr::String { ref mut steps, .. } = cur {
                steps.push(match name {
                    "startsWith" => StringStep::StartsWith { prefix: arg, msg },
                    "endsWith" => StringStep::EndsWith { suffix: arg, msg },
                    _ => StringStep::Includes { needle: arg, msg },
                });
                Some(cur)
            } else {
                None
            }
        }
        "email" | "url" | "uuid" if call.arguments.len() <= 1 => {
            let msg = extract_opt_msg(call.arguments.first())?;
            if let SchemaIr::String { ref mut steps, .. } = cur {
                steps.push(match name {
                    "email" => StringStep::Email { msg },
                    "url" => StringStep::Url { msg },
                    _ => StringStep::Uuid { msg },
                });
                Some(cur)
            } else {
                None
            }
        }
        "regex" if !call.arguments.is_empty() => {
            let msg = extract_opt_msg(call.arguments.get(1))?;
            if let SchemaIr::String { ref mut steps, .. } = cur
                && let Expression::RegExpLiteral(re) =
                    unwrap_parens(call.arguments[0].as_expression()?)
            {
                steps.push(StringStep::Regex {
                    pattern: re.regex.pattern.text.as_str().to_string(),
                    flags: re.regex.flags.to_string(),
                    msg,
                });
                return Some(cur);
            }
            None
        }
        "integer" | "finite" | "minValue" | "maxValue" | "gtValue" | "ltValue" | "multipleOf" => {
            let (val, msg_arg) = if matches!(name, "integer" | "finite") {
                (None, call.arguments.first())
            } else {
                (
                    Some(eval_num(call.arguments.first()?.as_expression()?)?),
                    call.arguments.get(1),
                )
            };
            if extract_opt_msg(msg_arg)?.is_some() {
                return None;
            }
            let apply_to_num = |num: &mut SchemaIr| -> bool {
                let SchemaIr::Number {
                    int,
                    finite,
                    min,
                    min_exclusive,
                    max,
                    max_exclusive,
                    multiple_of,
                    multiple_of_mode,
                    ..
                } = num
                else {
                    return false;
                };
                match name {
                    "integer" => *int = true,
                    "finite" => *finite = true,
                    "minValue" => {
                        let v = val.unwrap_or(0.0);
                        if min.is_none_or(|m| v > m) {
                            *min = Some(v);
                            *min_exclusive = false;
                        }
                    }
                    "maxValue" => {
                        let v = val.unwrap_or(0.0);
                        if max.is_none_or(|m| v < m) {
                            *max = Some(v);
                            *max_exclusive = false;
                        }
                    }
                    "gtValue" => {
                        let v = val.unwrap_or(0.0);
                        if min.is_none_or(|m| v >= m) {
                            *min = Some(v);
                            *min_exclusive = true;
                        }
                    }
                    "ltValue" => {
                        let v = val.unwrap_or(0.0);
                        if max.is_none_or(|m| v <= m) {
                            *max = Some(v);
                            *max_exclusive = true;
                        }
                    }
                    "multipleOf" => {
                        let v = val.unwrap_or(0.0);
                        if v <= 0.0 || !v.is_finite() || multiple_of.is_some() {
                            return false;
                        }
                        *multiple_of = Some(v);
                        *multiple_of_mode = MultipleOfMode::ExactMod;
                    }
                    _ => return false,
                }
                true
            };
            if matches!(cur, SchemaIr::Number { .. }) {
                if apply_to_num(&mut cur) {
                    return Some(cur);
                }
                return None;
            }
            if let SchemaIr::Pipe { ref mut output, .. } = cur
                && matches!(output.as_ref(), SchemaIr::Number { .. })
            {
                if apply_to_num(output.as_mut()) {
                    return Some(cur);
                }
                return None;
            }
            let mut num = SchemaIr::Number {
                coerce: false,
                int: false,
                finite: false,
                min: None,
                min_exclusive: false,
                max: None,
                max_exclusive: false,
                multiple_of: None,
                multiple_of_mode: MultipleOfMode::ExactMod,
                msg: None,
            };
            if apply_to_num(&mut num) {
                Some(SchemaIr::Pipe {
                    input: Box::new(cur),
                    output: Box::new(num),
                })
            } else {
                None
            }
        }
        // Schema-to-schema pipe (`v.pipe(NotArraySchema, v.object(...))`)
        _ => {
            let next = try_extract_valibot_inner(None, act_expr, source, env, resolved, rec)?;
            Some(SchemaIr::Pipe {
                input: Box::new(cur),
                output: Box::new(next),
            })
        }
    }
}
