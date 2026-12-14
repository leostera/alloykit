//! Static Effect Schema v4 AST analyzer and standalone zero-eval JS validator codegen.
//!
//! Analyzes bundled `Schema.*` expressions purely via Oxc AST (zero QuickJS/eval) and emits
//! monomorphic, zero-dependency JS validators matching `packages/alloykit-effect/src/schema-v4.ts`.

use crate::ir::UnsupportedEffect;
use alloyc_mir::unwrap_parens;
use oxc_ast::ast::{Expression, ObjectPropertyKind, PropertyKey, UnaryOperator};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone, PartialEq)]
pub enum SchemaLiteral {
    Str(String),
    Num(f64),
    Bool(bool),
}

impl SchemaLiteral {
    fn to_js(&self) -> String {
        match self {
            Self::Str(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
            Self::Num(n) => format_js_number(*n),
            Self::Bool(b) => {
                if *b {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
        }
    }

    fn key_string(&self) -> String {
        match self {
            Self::Str(s) => format!("s:{s}"),
            Self::Num(n) => format!("n:{n}"),
            Self::Bool(b) => format!("b:{b}"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum SchemaCheck {
    MinLength(f64),
    MaxLength(f64),
    Length(f64),
    NonEmpty,
    Pattern { source: String, flags: String },
    StartsWith(String),
    EndsWith(String),
    Includes(String),
    Trimmed,
    /// Optional UUID version (1..=8). None matches RFC versions 1..=8 plus nil/max UUIDs,
    /// matching effect@4.2.1 getUUIDRegExp.
    Uuid(Option<u8>),
    Int,
    Finite,
    GreaterThan(f64),
    GreaterThanOrEqualTo(f64),
    LessThan(f64),
    LessThanOrEqualTo(f64),
    Between {
        min: f64,
        max: f64,
        exclusive_min: bool,
        exclusive_max: bool,
    },
    MultipleOf(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionalKind {
    Required,
    /// `Schema.optional(S)`: absent key OR explicit `undefined` allowed.
    Optional,
    /// `Schema.optionalKey(S)`: absent key allowed; explicit `undefined` must satisfy `S`.
    OptionalKey,
}

#[derive(Debug, Clone)]
pub struct SchemaProp {
    pub name: String,
    pub schema: SchemaAst,
    pub optional: OptionalKind,
}

#[derive(Debug, Clone)]
pub enum SchemaAst {
    String(Vec<SchemaCheck>),
    Number(Vec<SchemaCheck>),
    Boolean(Vec<SchemaCheck>),
    BigInt(Vec<SchemaCheck>),
    Null,
    Undefined,
    Void,
    Unknown(Vec<SchemaCheck>),
    Any(Vec<SchemaCheck>),
    Literal(SchemaLiteral),
    Array {
        element: Box<SchemaAst>,
        checks: Vec<SchemaCheck>,
    },
    Tuple {
        elements: Vec<SchemaAst>,
        checks: Vec<SchemaCheck>,
    },
    Struct {
        props: Vec<SchemaProp>,
        checks: Vec<SchemaCheck>,
    },
    Union(Vec<SchemaAst>),
}

impl SchemaAst {
    fn push_checks(&mut self, extra: Vec<SchemaCheck>) -> Result<(), UnsupportedEffect> {
        match self {
            Self::String(c)
            | Self::Number(c)
            | Self::Boolean(c)
            | Self::BigInt(c)
            | Self::Unknown(c)
            | Self::Any(c)
            | Self::Array { checks: c, .. }
            | Self::Tuple { checks: c, .. }
            | Self::Struct { checks: c, .. } => {
                c.extend(extra);
                Ok(())
            }
            _ => Err(UnsupportedEffect::new(
                "Effect Schema v4 .check() on unsupported node",
            )),
        }
    }

    fn checks(&self) -> &[SchemaCheck] {
        match self {
            Self::String(c)
            | Self::Number(c)
            | Self::Boolean(c)
            | Self::BigInt(c)
            | Self::Unknown(c)
            | Self::Any(c)
            | Self::Array { checks: c, .. }
            | Self::Tuple { checks: c, .. }
            | Self::Struct { checks: c, .. } => c,
            _ => &[],
        }
    }

    fn rejects_undefined(&self) -> bool {
        match self {
            Self::String(_)
            | Self::Number(_)
            | Self::Boolean(_)
            | Self::BigInt(_)
            | Self::Null
            | Self::Literal(_)
            | Self::Array { .. }
            | Self::Tuple { .. }
            | Self::Struct { .. } => true,
            Self::Union(branches) => {
                !branches.is_empty() && branches.iter().all(Self::rejects_undefined)
            }
            Self::Undefined | Self::Void | Self::Unknown(_) | Self::Any(_) => false,
        }
    }
}

/// Resolution environment for statically analyzing Effect Schema v4 expressions.
pub struct SchemaParseEnv<'a> {
    pub schema_namespaces: &'a FxHashSet<String>,
    pub bindings: &'a FxHashMap<String, &'a Expression<'a>>,
    pub resolving: FxHashSet<String>,
}

impl<'a> SchemaParseEnv<'a> {
    pub fn new(
        schema_namespaces: &'a FxHashSet<String>,
        bindings: &'a FxHashMap<String, &'a Expression<'a>>,
    ) -> Self {
        Self {
            schema_namespaces,
            bindings,
            resolving: FxHashSet::default(),
        }
    }

    fn schema_member<'b>(&self, expr: &'b Expression<'b>) -> Option<&'b str> {
        let Expression::StaticMemberExpression(me) = unwrap_parens(expr) else {
            return None;
        };
        let Expression::Identifier(id) = unwrap_parens(&me.object) else {
            return None;
        };
        if self.schema_namespaces.contains(id.name.as_str()) {
            Some(me.property.name.as_str())
        } else {
            None
        }
    }

    pub fn parse_schema<'b>(&mut self, expr: &'b Expression<'a>) -> Result<SchemaAst, UnsupportedEffect> {
        let u = unwrap_parens(expr);

        // Variable reference to a previously defined top-level/local Schema binding
        if let Expression::Identifier(id) = u {
            let name = id.name.as_str();
            if self.resolving.contains(name) {
                return Err(UnsupportedEffect::new(format!(
                    "Recursive Effect Schema reference: {name}"
                )));
            }
            let init = self.bindings.get(name).copied().ok_or_else(|| {
                UnsupportedEffect::new(format!("Unknown Effect Schema identifier: {name}"))
            })?;
            self.resolving.insert(name.to_string());
            let parsed = self.parse_schema(init);
            self.resolving.remove(name);
            return parsed;
        }

        // Static primitive member: Schema.String, Schema.Number, Schema.Int, ...
        if let Some(member) = self.schema_member(u) {
            return parse_schema_primitive(member);
        }

        // Call expressions: Schema.Struct(...), Schema.Union(...), s.check(...), s.pipe(...)
        if let Expression::CallExpression(call) = u {
            return self.parse_schema_call(call);
        }

        Err(UnsupportedEffect::new(
            "Unsupported Effect Schema v4 expression",
        ))
    }

    fn parse_schema_call<'b>(
        &mut self,
        call: &'b oxc_ast::ast::CallExpression<'a>,
    ) -> Result<SchemaAst, UnsupportedEffect> {
        // Method call on an existing schema: `schema.check(...)` or `schema.pipe(...)`
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
            let method = me.property.name.as_str();
            if self.schema_member(&call.callee).is_none() && (method == "check" || method == "pipe")
            {
                let mut base = self.parse_schema(&me.object)?;
                for arg in &call.arguments {
                    let arg_expr = arg.as_expression().ok_or_else(|| {
                        UnsupportedEffect::new("Spread argument unsupported in Schema.check/pipe")
                    })?;
                    if method == "pipe" {
                        if let Expression::CallExpression(chk_call) = unwrap_parens(arg_expr) {
                            if self.schema_member(&chk_call.callee) == Some("check") {
                                let mut checks = Vec::with_capacity(chk_call.arguments.len());
                                for ca in &chk_call.arguments {
                                    let ce = ca.as_expression().ok_or_else(|| {
                                        UnsupportedEffect::new(
                                            "Spread argument unsupported in Schema.check",
                                        )
                                    })?;
                                    checks.push(self.parse_check(ce)?);
                                }
                                base.push_checks(checks)?;
                                continue;
                            }
                        }
                    }
                    let check = self.parse_check(arg_expr)?;
                    base.push_checks(vec![check])?;
                }
                return Ok(base);
            }
        }

        let Some(member) = self.schema_member(&call.callee) else {
            return Err(UnsupportedEffect::new(
                "Unsupported non-Schema call inside Effect Schema expression",
            ));
        };

        match member {
            "Literal" => self.parse_literal_call(call),
            "Literals" => self.parse_literals_call(call),
            "Struct" => self.parse_struct_call(call),
            "Array" => self.parse_array_call(call),
            "Tuple" => self.parse_tuple_call(call),
            "Union" => self.parse_union_call(call),
            "NullOr" => self.parse_nullish_call(call, true, false),
            "UndefinedOr" => self.parse_nullish_call(call, false, true),
            "NullishOr" => self.parse_nullish_call(call, true, true),
            other => Err(UnsupportedEffect::new(format!(
                "Unsupported Effect Schema v4 combinator: Schema.{other}"
            ))),
        }
    }

    fn parse_literal_call(
        &self,
        call: &oxc_ast::ast::CallExpression<'a>,
    ) -> Result<SchemaAst, UnsupportedEffect> {
        if call.arguments.len() == 1 {
            let arg = call.arguments[0]
                .as_expression()
                .ok_or_else(|| UnsupportedEffect::new("Schema.Literal expects expression"))?;
            return Ok(SchemaAst::Literal(eval_schema_literal(arg)?));
        }
        if call.arguments.len() > 1 {
            let mut branches = Vec::with_capacity(call.arguments.len());
            for arg in &call.arguments {
                let expr = arg
                    .as_expression()
                    .ok_or_else(|| UnsupportedEffect::new("Schema.Literal expects expression"))?;
                branches.push(SchemaAst::Literal(eval_schema_literal(expr)?));
            }
            return Ok(SchemaAst::Union(branches));
        }
        Err(UnsupportedEffect::new(
            "Schema.Literal expects at least 1 argument",
        ))
    }

    fn parse_literals_call(
        &self,
        call: &oxc_ast::ast::CallExpression<'a>,
    ) -> Result<SchemaAst, UnsupportedEffect> {
        if call.arguments.len() != 1 {
            return Err(UnsupportedEffect::new("Schema.Literals expects 1 array arg"));
        }
        let arg = call.arguments[0]
            .as_expression()
            .ok_or_else(|| UnsupportedEffect::new("Schema.Literals expects array"))?;
        let Expression::ArrayExpression(arr) = unwrap_parens(arg) else {
            return Err(UnsupportedEffect::new("Schema.Literals expects array literal"));
        };
        let mut branches = Vec::with_capacity(arr.elements.len());
        for el in &arr.elements {
            let expr = el
                .as_expression()
                .ok_or_else(|| UnsupportedEffect::new("Schema.Literals unsupported element"))?;
            branches.push(SchemaAst::Literal(eval_schema_literal(expr)?));
        }
        Ok(SchemaAst::Union(branches))
    }

    fn parse_struct_call<'b>(
        &mut self,
        call: &'b oxc_ast::ast::CallExpression<'a>,
    ) -> Result<SchemaAst, UnsupportedEffect> {
        if call.arguments.len() != 1 {
            return Err(UnsupportedEffect::new("Schema.Struct expects 1 object arg"));
        }
        let arg = call.arguments[0]
            .as_expression()
            .ok_or_else(|| UnsupportedEffect::new("Schema.Struct expects object"))?;
        let Expression::ObjectExpression(obj) = unwrap_parens(arg) else {
            return Err(UnsupportedEffect::new("Schema.Struct expects object literal"));
        };
        let mut props = Vec::with_capacity(obj.properties.len());
        for prop_kind in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(prop) = prop_kind else {
                return Err(UnsupportedEffect::new(
                    "Schema.Struct spread/method unsupported",
                ));
            };
            let name = prop_key_name(&prop.key).ok_or_else(|| {
                UnsupportedEffect::new("Schema.Struct requires static string property keys")
            })?;
            let (schema, optional) = self.parse_struct_field(&prop.value)?;
            props.push(SchemaProp {
                name,
                schema,
                optional,
            });
        }
        Ok(SchemaAst::Struct {
            props,
            checks: Vec::new(),
        })
    }

    fn parse_struct_field<'b>(
        &mut self,
        expr: &'b Expression<'a>,
    ) -> Result<(SchemaAst, OptionalKind), UnsupportedEffect> {
        let u = unwrap_parens(expr);
        if let Expression::CallExpression(call) = u {
            if call.arguments.len() == 1 {
                let kind = match self.schema_member(&call.callee) {
                    Some("optional") => Some(OptionalKind::Optional),
                    Some("optionalKey") => Some(OptionalKind::OptionalKey),
                    _ => None,
                };
                if let Some(opt_kind) = kind {
                    let inner_expr = call.arguments[0].as_expression().ok_or_else(|| {
                        UnsupportedEffect::new("Schema.optional expects expression")
                    })?;
                    return Ok((self.parse_schema(inner_expr)?, opt_kind));
                }
            }
        }
        Ok((self.parse_schema(u)?, OptionalKind::Required))
    }

    fn parse_array_call<'b>(
        &mut self,
        call: &'b oxc_ast::ast::CallExpression<'a>,
    ) -> Result<SchemaAst, UnsupportedEffect> {
        if call.arguments.len() != 1 {
            return Err(UnsupportedEffect::new("Schema.Array expects 1 arg"));
        }
        let arg = call.arguments[0]
            .as_expression()
            .ok_or_else(|| UnsupportedEffect::new("Schema.Array expects expression"))?;
        let elem = self.parse_schema(arg)?;
        Ok(SchemaAst::Array {
            element: Box::new(elem),
            checks: Vec::new(),
        })
    }

    fn parse_tuple_call<'b>(
        &mut self,
        call: &'b oxc_ast::ast::CallExpression<'a>,
    ) -> Result<SchemaAst, UnsupportedEffect> {
        if call.arguments.len() == 1 {
            if let Some(Expression::ArrayExpression(arr)) =
                call.arguments[0].as_expression().map(unwrap_parens)
            {
                let mut elements = Vec::with_capacity(arr.elements.len());
                for el in &arr.elements {
                    let expr = el.as_expression().ok_or_else(|| {
                        UnsupportedEffect::new("Schema.Tuple unsupported element")
                    })?;
                    elements.push(self.parse_schema(expr)?);
                }
                return Ok(SchemaAst::Tuple {
                    elements,
                    checks: Vec::new(),
                });
            }
        }
        let mut elements = Vec::with_capacity(call.arguments.len());
        for arg in &call.arguments {
            let expr = arg
                .as_expression()
                .ok_or_else(|| UnsupportedEffect::new("Schema.Tuple expects expressions"))?;
            elements.push(self.parse_schema(expr)?);
        }
        Ok(SchemaAst::Tuple {
            elements,
            checks: Vec::new(),
        })
    }

    fn parse_union_call<'b>(
        &mut self,
        call: &'b oxc_ast::ast::CallExpression<'a>,
    ) -> Result<SchemaAst, UnsupportedEffect> {
        if call.arguments.len() == 1 {
            if let Some(Expression::ArrayExpression(arr)) =
                call.arguments[0].as_expression().map(unwrap_parens)
            {
                let mut branches = Vec::with_capacity(arr.elements.len());
                for el in &arr.elements {
                    let expr = el.as_expression().ok_or_else(|| {
                        UnsupportedEffect::new("Schema.Union unsupported element")
                    })?;
                    branches.push(self.parse_schema(expr)?);
                }
                return Ok(SchemaAst::Union(branches));
            }
        }
        let mut branches = Vec::with_capacity(call.arguments.len());
        for arg in &call.arguments {
            let expr = arg
                .as_expression()
                .ok_or_else(|| UnsupportedEffect::new("Schema.Union expects expressions"))?;
            branches.push(self.parse_schema(expr)?);
        }
        Ok(SchemaAst::Union(branches))
    }

    fn parse_nullish_call<'b>(
        &mut self,
        call: &'b oxc_ast::ast::CallExpression<'a>,
        with_null: bool,
        with_undef: bool,
    ) -> Result<SchemaAst, UnsupportedEffect> {
        if call.arguments.len() != 1 {
            return Err(UnsupportedEffect::new(
                "Schema.NullOr/NullishOr expects 1 arg",
            ));
        }
        let arg = call.arguments[0]
            .as_expression()
            .ok_or_else(|| UnsupportedEffect::new("Schema.NullOr expects expression"))?;
        let mut branches = vec![self.parse_schema(arg)?];
        if with_null {
            branches.push(SchemaAst::Null);
        }
        if with_undef {
            branches.push(SchemaAst::Undefined);
        }
        Ok(SchemaAst::Union(branches))
    }

    fn parse_check(&self, expr: &Expression<'a>) -> Result<SchemaCheck, UnsupportedEffect> {
        let u = unwrap_parens(expr);
        if let Some(member) = self.schema_member(u) {
            return match member {
                "isNonEmpty" | "isNonEmptyString" => Ok(SchemaCheck::NonEmpty),
                "isTrimmed" => Ok(SchemaCheck::Trimmed),
                "isUUID" => Ok(SchemaCheck::Uuid(None)),
                "isInt" => Ok(SchemaCheck::Int),
                "isFinite" => Ok(SchemaCheck::Finite),
                _ => Err(UnsupportedEffect::new(format!(
                    "Unsupported Effect Schema v4 check constant: Schema.{member}"
                ))),
            };
        }

        let Expression::CallExpression(call) = u else {
            return Err(UnsupportedEffect::new(
                "Unsupported Effect Schema v4 check expression",
            ));
        };
        let Some(member) = self.schema_member(&call.callee) else {
            return Err(UnsupportedEffect::new(
                "Unsupported non-Schema check inside .check()",
            ));
        };

        parse_schema_check_call(member, call)
    }
}

fn parse_schema_primitive(member: &str) -> Result<SchemaAst, UnsupportedEffect> {
    match member {
        "String" => Ok(SchemaAst::String(Vec::new())),
        "Number" => Ok(SchemaAst::Number(Vec::new())),
        "Boolean" => Ok(SchemaAst::Boolean(Vec::new())),
        "BigInt" => Ok(SchemaAst::BigInt(Vec::new())),
        "Null" => Ok(SchemaAst::Null),
        "Undefined" => Ok(SchemaAst::Undefined),
        "Void" => Ok(SchemaAst::Void),
        "Unknown" => Ok(SchemaAst::Unknown(Vec::new())),
        "Any" => Ok(SchemaAst::Any(Vec::new())),
        "Int" => Ok(SchemaAst::Number(vec![SchemaCheck::Int])),
        "Finite" => Ok(SchemaAst::Number(vec![SchemaCheck::Finite])),
        "NonEmptyString" => Ok(SchemaAst::String(vec![SchemaCheck::NonEmpty])),
        "UUID" => Ok(SchemaAst::String(vec![SchemaCheck::Uuid(None)])),
        other => Err(UnsupportedEffect::new(format!(
            "Unsupported Effect Schema v4 primitive: Schema.{other}"
        ))),
    }
}

fn parse_schema_check_call(
    member: &str,
    call: &oxc_ast::ast::CallExpression<'_>,
) -> Result<SchemaCheck, UnsupportedEffect> {
    let first_expr = || {
        call.arguments
            .first()
            .and_then(|a| a.as_expression())
            .ok_or_else(|| UnsupportedEffect::new(format!("Schema.{member} missing argument")))
    };
    match member {
        "isMinLength" | "minLength" => Ok(SchemaCheck::MinLength(eval_num(first_expr()?)?)),
        "isMaxLength" | "maxLength" => Ok(SchemaCheck::MaxLength(eval_num(first_expr()?)?)),
        "isLength" | "length" => Ok(SchemaCheck::Length(eval_num(first_expr()?)?)),
        "isNonEmpty" | "isNonEmptyString" | "nonEmptyString" => Ok(SchemaCheck::NonEmpty),
        "isTrimmed" | "trimmed" => Ok(SchemaCheck::Trimmed),
        "isUUID" => parse_uuid_check(call),
        "isInt" | "int" => Ok(SchemaCheck::Int),
        "isFinite" | "finite" => Ok(SchemaCheck::Finite),
        "isGreaterThan" | "greaterThan" => Ok(SchemaCheck::GreaterThan(eval_num(first_expr()?)?)),
        "isGreaterThanOrEqualTo" | "greaterThanOrEqualTo" => {
            Ok(SchemaCheck::GreaterThanOrEqualTo(eval_num(first_expr()?)?))
        }
        "isLessThan" | "lessThan" => Ok(SchemaCheck::LessThan(eval_num(first_expr()?)?)),
        "isLessThanOrEqualTo" | "lessThanOrEqualTo" => {
            Ok(SchemaCheck::LessThanOrEqualTo(eval_num(first_expr()?)?))
        }
        "isMultipleOf" | "multipleOf" => {
            let d = eval_num(first_expr()?)?;
            if !d.is_finite() || d == 0.0 {
                return Err(UnsupportedEffect::new(
                    "Schema.isMultipleOf requires finite non-zero divisor",
                ));
            }
            Ok(SchemaCheck::MultipleOf(d.abs()))
        }
        "isPositive" | "positive" => Ok(SchemaCheck::GreaterThan(0.0)),
        "isNonNegative" | "nonNegative" => Ok(SchemaCheck::GreaterThanOrEqualTo(0.0)),
        "isNegative" | "negative" => Ok(SchemaCheck::LessThan(0.0)),
        "isNonPositive" | "nonPositive" => Ok(SchemaCheck::LessThanOrEqualTo(0.0)),
        "isStartsWith" | "startsWith" => Ok(SchemaCheck::StartsWith(eval_str(first_expr()?)?)),
        "isEndsWith" | "endsWith" => Ok(SchemaCheck::EndsWith(eval_str(first_expr()?)?)),
        "isIncludes" | "includes" => Ok(SchemaCheck::Includes(eval_str(first_expr()?)?)),
        "isPattern" | "pattern" => {
            let Expression::RegExpLiteral(re) = unwrap_parens(first_expr()?) else {
                return Err(UnsupportedEffect::new(
                    "Schema.isPattern requires RegExp literal",
                ));
            };
            Ok(SchemaCheck::Pattern {
                source: re.regex.pattern.text.as_str().to_string(),
                flags: re.regex.flags.to_string(),
            })
        }
        "isBetween" | "between" => parse_between_check(call),
        other => Err(UnsupportedEffect::new(format!(
            "Unsupported Effect Schema v4 check: Schema.{other}"
        ))),
    }
}

fn parse_uuid_check(
    call: &oxc_ast::ast::CallExpression<'_>,
) -> Result<SchemaCheck, UnsupportedEffect> {
    if call.arguments.is_empty() {
        return Ok(SchemaCheck::Uuid(None));
    }
    if call.arguments.len() > 1 {
        return Err(UnsupportedEffect::new(
            "Schema.isUUID with annotations/extra arguments unsupported",
        ));
    }
    let arg = call.arguments[0]
        .as_expression()
        .ok_or_else(|| UnsupportedEffect::new("Schema.isUUID spread arg unsupported"))?;
    let u = unwrap_parens(arg);
    if matches!(u, Expression::Identifier(id) if id.name.as_str() == "undefined") {
        return Ok(SchemaCheck::Uuid(None));
    }
    let v = eval_num(u)?;
    if v.is_finite() && v.fract() == 0.0 && (1.0..=8.0).contains(&v) {
        return Ok(SchemaCheck::Uuid(Some(v as u8)));
    }
    Err(UnsupportedEffect::new(
        "Unsupported Schema.isUUID version argument",
    ))
}

fn parse_between_check(
    call: &oxc_ast::ast::CallExpression<'_>,
) -> Result<SchemaCheck, UnsupportedEffect> {
    if call.arguments.len() == 2 {
        let a0 = call.arguments[0]
            .as_expression()
            .ok_or_else(|| UnsupportedEffect::new("isBetween missing min"))?;
        let a1 = call.arguments[1]
            .as_expression()
            .ok_or_else(|| UnsupportedEffect::new("isBetween missing max"))?;
        return Ok(SchemaCheck::Between {
            min: eval_num(a0)?,
            max: eval_num(a1)?,
            exclusive_min: false,
            exclusive_max: false,
        });
    }
    if call.arguments.len() == 1 {
        if let Some(Expression::ObjectExpression(obj)) =
            call.arguments[0].as_expression().map(unwrap_parens)
        {
            let mut min = None;
            let mut max = None;
            let mut exclusive_min = false;
            let mut exclusive_max = false;
            for p in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(prop) = p else {
                    return Err(UnsupportedEffect::new(
                        "Unsupported Schema.isBetween spread/method option",
                    ));
                };
                let Some(k) = prop_key_name(&prop.key) else {
                    return Err(UnsupportedEffect::new(
                        "Unsupported dynamic key in Schema.isBetween",
                    ));
                };
                match k.as_str() {
                    "minimum" => min = Some(eval_num(&prop.value)?),
                    "maximum" => max = Some(eval_num(&prop.value)?),
                    "exclusiveMinimum" => {
                        let Expression::BooleanLiteral(b) = unwrap_parens(&prop.value) else {
                            return Err(UnsupportedEffect::new(
                                "Schema.isBetween exclusiveMinimum must be boolean literal",
                            ));
                        };
                        exclusive_min = b.value;
                    }
                    "exclusiveMaximum" => {
                        let Expression::BooleanLiteral(b) = unwrap_parens(&prop.value) else {
                            return Err(UnsupportedEffect::new(
                                "Schema.isBetween exclusiveMaximum must be boolean literal",
                            ));
                        };
                        exclusive_max = b.value;
                    }
                    _ => {
                        return Err(UnsupportedEffect::new(format!(
                            "Unsupported Schema.isBetween option: {k}"
                        )));
                    }
                }
            }
            if let (Some(min), Some(max)) = (min, max) {
                return Ok(SchemaCheck::Between {
                    min,
                    max,
                    exclusive_min,
                    exclusive_max,
                });
            }
        }
    }
    Err(UnsupportedEffect::new(
        "Unsupported Schema.isBetween arguments",
    ))
}

/// Configuration for emitting a standalone Schema v4 JS validator arrow function.
pub struct SchemaEmitConfig<'a> {
    pub fail_fn: &'a str,
    /// Non-throwing failure constructor (`RuntimeKey::SchemaFail`) used inside union branch
    /// probes so `decodeUnknownSync(Schema.Union([...]))` tries subsequent branches instead of
    /// throwing on the first mismatch.
    pub branch_fail_fn: &'a str,
    pub is_fail_fn: &'a str,
    /// True for `Schema.is()` predicates: validate in-place with zero struct/array clone allocations.
    pub validate_only: bool,
}

struct EmitCtx<'a> {
    cfg: &'a SchemaEmitConfig<'a>,
    id_counter: usize,
    in_union_branch: usize,
}

impl<'a> EmitCtx<'a> {
    fn next_var(&mut self, prefix: &str) -> String {
        let id = self.id_counter;
        self.id_counter += 1;
        format!("{prefix}{id}")
    }

    fn fail_stmt(&self, path_expr: &str, msg: &str) -> String {
        let msg_lit = serde_json::to_string(msg).unwrap_or_else(|_| "\"invalid\"".to_string());
        let f = if self.in_union_branch > 0 {
            self.cfg.branch_fail_fn
        } else {
            self.cfg.fail_fn
        };
        format!("return {f}({path_expr}, {msg_lit});")
    }
}

struct ObjectEmitHints<'a> {
    skip_object_check: bool,
    known_disc: Option<(&'a str, &'a SchemaLiteral)>,
}

/// Compile a parsed Effect v4 `SchemaAst` into a standalone JS arrow function `((_v) => { ... return _v; })`.
pub fn emit_schema_validator(ast: &SchemaAst, cfg: &SchemaEmitConfig<'_>) -> String {
    let mut ctx = EmitCtx {
        cfg,
        id_counter: 0,
        in_union_branch: 0,
    };
    let body = emit_node(&mut ctx, ast, "_v", "\"$\"", None);
    format!("((_v) => {{\n{body}return _v;\n}})")
}

fn emit_checks(ctx: &EmitCtx<'_>, v: &str, path_expr: &str, checks: &[SchemaCheck]) -> String {
    let mut out = String::new();
    for chk in checks {
        let line = match chk {
            SchemaCheck::MinLength(n) => format!(
                "if ({v}.length < {}) {}\n",
                format_js_number(*n),
                ctx.fail_stmt(
                    path_expr,
                    &format!("expected length >= {}", format_js_number(*n))
                )
            ),
            SchemaCheck::MaxLength(n) => format!(
                "if ({v}.length > {}) {}\n",
                format_js_number(*n),
                ctx.fail_stmt(
                    path_expr,
                    &format!("expected length <= {}", format_js_number(*n))
                )
            ),
            SchemaCheck::Length(n) => format!(
                "if ({v}.length !== {}) {}\n",
                format_js_number(*n),
                ctx.fail_stmt(
                    path_expr,
                    &format!("expected length {}", format_js_number(*n))
                )
            ),
            SchemaCheck::NonEmpty => format!(
                "if ({v}.length === 0) {}\n",
                ctx.fail_stmt(path_expr, "expected non-empty")
            ),
            SchemaCheck::Pattern { source, flags } => format!(
                "if (!/{source}/{flags}.test({v})) {}\n",
                ctx.fail_stmt(path_expr, "pattern mismatch")
            ),
            SchemaCheck::StartsWith(s) => format!(
                "if (!{v}.startsWith({})) {}\n",
                js_str(s),
                ctx.fail_stmt(path_expr, "startsWith mismatch")
            ),
            SchemaCheck::EndsWith(s) => format!(
                "if (!{v}.endsWith({})) {}\n",
                js_str(s),
                ctx.fail_stmt(path_expr, "endsWith mismatch")
            ),
            SchemaCheck::Includes(s) => format!(
                "if (!{v}.includes({})) {}\n",
                js_str(s),
                ctx.fail_stmt(path_expr, "includes mismatch")
            ),
            SchemaCheck::Trimmed => format!(
                "if ({v}.trim() !== {v}) {}\n",
                ctx.fail_stmt(path_expr, "expected trimmed string")
            ),
            SchemaCheck::Uuid(version) => match version {
                Some(ver) => format!(
                    "if (!/^[0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-{ver}[0-9a-fA-F]{{3}}-[89abAB][0-9a-fA-F]{{3}}-[0-9a-fA-F]{{12}}$/.test({v})) {}\n",
                    ctx.fail_stmt(path_expr, &format!("expected UUID v{ver}"))
                ),
                None => format!(
                    "if (!/^([0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-[1-8][0-9a-fA-F]{{3}}-[89abAB][0-9a-fA-F]{{3}}-[0-9a-fA-F]{{12}}|00000000-0000-0000-0000-000000000000|[fF]{{8}}-[fF]{{4}}-[fF]{{4}}-[fF]{{4}}-[fF]{{12}})$/.test({v})) {}\n",
                    ctx.fail_stmt(path_expr, "expected UUID")
                ),
            },
            SchemaCheck::Int => format!(
                "if (!Number.isSafeInteger({v})) {}\n",
                ctx.fail_stmt(path_expr, "expected integer")
            ),
            SchemaCheck::Finite => format!(
                "if (!Number.isFinite({v})) {}\n",
                ctx.fail_stmt(path_expr, "expected finite number")
            ),
            SchemaCheck::GreaterThan(n) => format!(
                "if (!({v} > {})) {}\n",
                format_js_number(*n),
                ctx.fail_stmt(path_expr, &format!("expected > {}", format_js_number(*n)))
            ),
            SchemaCheck::GreaterThanOrEqualTo(n) => format!(
                "if (!({v} >= {})) {}\n",
                format_js_number(*n),
                ctx.fail_stmt(path_expr, &format!("expected >= {}", format_js_number(*n)))
            ),
            SchemaCheck::LessThan(n) => format!(
                "if (!({v} < {})) {}\n",
                format_js_number(*n),
                ctx.fail_stmt(path_expr, &format!("expected < {}", format_js_number(*n)))
            ),
            SchemaCheck::LessThanOrEqualTo(n) => format!(
                "if (!({v} <= {})) {}\n",
                format_js_number(*n),
                ctx.fail_stmt(path_expr, &format!("expected <= {}", format_js_number(*n)))
            ),
            SchemaCheck::Between {
                min,
                max,
                exclusive_min,
                exclusive_max,
            } => {
                let lo_op = if *exclusive_min { ">" } else { ">=" };
                let hi_op = if *exclusive_max { "<" } else { "<=" };
                format!(
                    "if (!({v} {lo_op} {} && {v} {hi_op} {})) {}\n",
                    format_js_number(*min),
                    format_js_number(*max),
                    ctx.fail_stmt(
                        path_expr,
                        &format!(
                            "expected between {} and {}",
                            format_js_number(*min),
                            format_js_number(*max)
                        )
                    )
                )
            }
            SchemaCheck::MultipleOf(d) => emit_multiple_of_check(ctx, v, path_expr, *d),
        };
        out.push_str(&line);
    }
    out
}

fn emit_node(
    ctx: &mut EmitCtx<'_>,
    ast: &SchemaAst,
    v: &str,
    path_expr: &str,
    hints: Option<ObjectEmitHints<'_>>,
) -> String {
    match ast {
        SchemaAst::String(c) => format!(
            "if (typeof {v} !== \"string\") {}\n{}",
            ctx.fail_stmt(path_expr, "expected string"),
            emit_checks(ctx, v, path_expr, c)
        ),
        SchemaAst::Number(c) => format!(
            "if (typeof {v} !== \"number\") {}\n{}",
            ctx.fail_stmt(path_expr, "expected number"),
            emit_checks(ctx, v, path_expr, c)
        ),
        SchemaAst::Boolean(c) => format!(
            "if (typeof {v} !== \"boolean\") {}\n{}",
            ctx.fail_stmt(path_expr, "expected boolean"),
            emit_checks(ctx, v, path_expr, c)
        ),
        SchemaAst::BigInt(c) => format!(
            "if (typeof {v} !== \"bigint\") {}\n{}",
            ctx.fail_stmt(path_expr, "expected bigint"),
            emit_checks(ctx, v, path_expr, c)
        ),
        SchemaAst::Null => format!(
            "if ({v} !== null) {}\n",
            ctx.fail_stmt(path_expr, "expected null")
        ),
        SchemaAst::Undefined => format!(
            "if ({v} !== undefined) {}\n",
            ctx.fail_stmt(path_expr, "expected undefined")
        ),
        SchemaAst::Void => format!(
            "if ({v} !== undefined) {}\n",
            ctx.fail_stmt(path_expr, "expected void")
        ),
        SchemaAst::Unknown(c) | SchemaAst::Any(c) => emit_checks(ctx, v, path_expr, c),
        SchemaAst::Literal(lit) => {
            let js_lit = lit.to_js();
            format!(
                "if ({v} !== {js_lit}) {}\n",
                ctx.fail_stmt(path_expr, &format!("expected {js_lit}"))
            )
        }
        SchemaAst::Array { element, checks } => emit_array(ctx, element, checks, v, path_expr),
        SchemaAst::Tuple { elements, checks } => emit_tuple(ctx, elements, checks, v, path_expr),
        SchemaAst::Struct { props, checks } => {
            emit_struct(ctx, props, checks, v, path_expr, hints)
        }
        SchemaAst::Union(branches) => emit_union(ctx, branches, v, path_expr),
    }
}

fn emit_array(
    ctx: &mut EmitCtx<'_>,
    element: &SchemaAst,
    checks: &[SchemaCheck],
    v: &str,
    path_expr: &str,
) -> String {
    let idx = ctx.next_var("_i");
    let item = ctx.next_var("_el");
    let elem_path = format!("{path_expr} + \"[\" + {idx} + \"]\"");
    let elem_body = emit_node(ctx, element, &item, &elem_path, None);
    let checks_js = emit_checks(ctx, v, path_expr, checks);
    let rewrites_item = elem_body.contains(&format!("{item} = "));
    if rewrites_item {
        let out_arr = ctx.next_var("_arr");
        format!(
            "if (!Array.isArray({v})) {}\n{checks_js}const {out_arr} = new Array({v}.length);\nfor (let {idx} = 0; {idx} < {v}.length; {idx}++) {{\n  let {item} = {v}[{idx}];\n{elem_body}  {out_arr}[{idx}] = {item};\n}}\n{v} = {out_arr};\n",
            ctx.fail_stmt(path_expr, "expected array"),
        )
    } else {
        format!(
            "if (!Array.isArray({v})) {}\n{checks_js}for (let {idx} = 0; {idx} < {v}.length; {idx}++) {{\n  let {item} = {v}[{idx}];\n{elem_body}}}\n",
            ctx.fail_stmt(path_expr, "expected array"),
        )
    }
}

fn emit_tuple(
    ctx: &mut EmitCtx<'_>,
    elements: &[SchemaAst],
    checks: &[SchemaCheck],
    v: &str,
    path_expr: &str,
) -> String {
    let mut code = format!(
        "if (!Array.isArray({v}) || {v}.length !== {}) {}\n",
        elements.len(),
        ctx.fail_stmt(
            path_expr,
            &format!("expected tuple of length {}", elements.len())
        )
    );
    code.push_str(&emit_checks(ctx, v, path_expr, checks));
    let mut items = Vec::with_capacity(elements.len());
    let mut rewrites_any = false;
    for (i, el) in elements.iter().enumerate() {
        let item = ctx.next_var("_t");
        let elem_code = emit_node(
            ctx,
            el,
            &item,
            &format!("{path_expr} + \"[{i}]\""),
            None,
        );
        if elem_code.contains(&format!("{item} = ")) {
            rewrites_any = true;
        }
        code.push_str(&format!("let {item} = {v}[{i}];\n"));
        code.push_str(&elem_code);
        items.push(item);
    }
    if !ctx.cfg.validate_only && rewrites_any {
        code.push_str(&format!("{v} = [{}];\n", items.join(", ")));
    }
    code
}

fn emit_struct(
    ctx: &mut EmitCtx<'_>,
    props: &[SchemaProp],
    checks: &[SchemaCheck],
    v: &str,
    path_expr: &str,
    hints: Option<ObjectEmitHints<'_>>,
) -> String {
    let skip_obj = hints.as_ref().is_some_and(|h| h.skip_object_check);
    let mut code = if skip_obj {
        String::new()
    } else {
        format!(
            "if (typeof {v} !== \"object\" || {v} === null || Array.isArray({v})) {}\n",
            ctx.fail_stmt(path_expr, "expected object")
        )
    };

    let has_optional = props.iter().any(|p| p.optional != OptionalKind::Required);
    if !has_optional {
        emit_struct_required(ctx, props, checks, v, path_expr, hints.as_ref(), &mut code);
        return code;
    }

    emit_struct_with_optional(ctx, props, checks, v, path_expr, &mut code);
    code
}

/// Matches `effect@4.2.1` `requiresOwnProperty`: `Reflect.ownKeys(Object.prototype)` + `"__proto__"`.
/// Non-Object.prototype keys use `(key in v)` (allowing inherited properties like `Object.create({ x: 1 })`);
/// Object.prototype keys require own properties so `{}` fails `Struct({ toString: Unknown })`.
fn is_object_proto_key(name: &str) -> bool {
    matches!(
        name,
        "__proto__"
            | "constructor"
            | "prototype"
            | "toString"
            | "valueOf"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toLocaleString"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__"
    )
}

fn emit_has_key_expr(v: &str, prop_name: &str, key_lit: &str) -> String {
    if is_object_proto_key(prop_name) {
        format!("Object.prototype.hasOwnProperty.call({v}, {key_lit})")
    } else {
        format!("({key_lit} in {v})")
    }
}

fn emit_safe_prop_set(out_var: &str, prop_name: &str, key_lit: &str, val_expr: &str) -> String {
    if prop_name == "__proto__" {
        format!(
            "Object.defineProperty({out_var}, \"__proto__\", {{ value: {val_expr}, enumerable: true, writable: true, configurable: true }});\n"
        )
    } else {
        format!("{out_var}[{key_lit}] = {val_expr};\n")
    }
}

fn emit_struct_required(
    ctx: &mut EmitCtx<'_>,
    props: &[SchemaProp],
    checks: &[SchemaCheck],
    v: &str,
    path_expr: &str,
    hints: Option<&ObjectEmitHints<'_>>,
    code: &mut String,
) {
    let mut fields = Vec::with_capacity(props.len());
    for prop in props {
        let key_lit = js_str(&prop.name);
        let obj_key = format_obj_literal_key(&prop.name, &key_lit);
        if let Some(h) = hints {
            if let Some((dk, dl)) = h.known_disc {
                if dk == prop.name && prop.schema.checks().is_empty() {
                    fields.push(format!("{obj_key}: {}", dl.to_js()));
                    continue;
                }
            }
        }
        let prop_var = ctx.next_var("_p");
        let prop_path = format!("{path_expr} + \".\" + {key_lit}");
        if !prop.schema.rejects_undefined() || is_object_proto_key(&prop.name) {
            let has_key = emit_has_key_expr(v, &prop.name, &key_lit);
            code.push_str(&format!(
                "if (!{has_key}) {}\n",
                ctx.fail_stmt(&prop_path, "missing required property")
            ));
        }
        code.push_str(&format!("let {prop_var} = {v}[{key_lit}];\n"));
        code.push_str(&emit_node(ctx, &prop.schema, &prop_var, &prop_path, None));
        fields.push(format!("{obj_key}: {prop_var}"));
    }
    if !ctx.cfg.validate_only || !checks.is_empty() {
        code.push_str(&format!("{v} = {{ {} }};\n", fields.join(", ")));
    }
    code.push_str(&emit_checks(ctx, v, path_expr, checks));
}

fn emit_struct_with_optional(
    ctx: &mut EmitCtx<'_>,
    props: &[SchemaProp],
    checks: &[SchemaCheck],
    v: &str,
    path_expr: &str,
    code: &mut String,
) {
    let out_var = ctx.next_var("_o");
    let rebuild = !ctx.cfg.validate_only || !checks.is_empty();
    if rebuild {
        code.push_str(&format!("const {out_var} = {{}};\n"));
    }
    for prop in props {
        let key_lit = js_str(&prop.name);
        let prop_var = ctx.next_var("_p");
        let prop_path = format!("{path_expr} + \".\" + {key_lit}");
        let prop_check = emit_node(ctx, &prop.schema, &prop_var, &prop_path, None);
        let has_key = emit_has_key_expr(v, &prop.name, &key_lit);
        match prop.optional {
            OptionalKind::Optional => {
                code.push_str(&format!("if ({has_key}) {{\n"));
                code.push_str(&format!("  let {prop_var} = {v}[{key_lit}];\n"));
                code.push_str(&format!(
                    "  if ({prop_var} !== undefined) {{\n{prop_check}  }}\n"
                ));
                if rebuild {
                    code.push_str("  ");
                    code.push_str(&emit_safe_prop_set(&out_var, &prop.name, &key_lit, &prop_var));
                }
                code.push_str("}\n");
            }
            OptionalKind::OptionalKey => {
                code.push_str(&format!("if ({has_key}) {{\n"));
                code.push_str(&format!("  let {prop_var} = {v}[{key_lit}];\n"));
                code.push_str(&prop_check);
                if rebuild {
                    code.push_str("  ");
                    code.push_str(&emit_safe_prop_set(&out_var, &prop.name, &key_lit, &prop_var));
                }
                code.push_str("}\n");
            }
            OptionalKind::Required => {
                if !prop.schema.rejects_undefined() || is_object_proto_key(&prop.name) {
                    code.push_str(&format!(
                        "if (!{has_key}) {}\n",
                        ctx.fail_stmt(&prop_path, "missing required property")
                    ));
                }
                code.push_str(&format!("let {prop_var} = {v}[{key_lit}];\n{prop_check}"));
                if rebuild {
                    code.push_str(&emit_safe_prop_set(&out_var, &prop.name, &key_lit, &prop_var));
                }
            }
        }
    }
    if rebuild {
        code.push_str(&format!("{v} = {out_var};\n"));
    }
    code.push_str(&emit_checks(ctx, v, path_expr, checks));
}

fn find_discriminator<'a>(branches: &'a [SchemaAst]) -> Option<&'a str> {
    let SchemaAst::Struct {
        props: first_props, ..
    } = branches.first()?
    else {
        return None;
    };
    if !branches
        .iter()
        .all(|b| matches!(b, SchemaAst::Struct { .. }))
    {
        return None;
    }
    for cand in first_props {
        if cand.optional != OptionalKind::Required || !matches!(cand.schema, SchemaAst::Literal(_))
        {
            continue;
        }
        let mut seen = FxHashSet::default();
        let mut valid = true;
        for branch in branches {
            let SchemaAst::Struct { props, .. } = branch else {
                valid = false;
                break;
            };
            let matched = props
                .iter()
                .find(|p| p.name == cand.name && p.optional == OptionalKind::Required);
            let Some(SchemaProp {
                schema: SchemaAst::Literal(lit),
                ..
            }) = matched
            else {
                valid = false;
                break;
            };
            if !seen.insert(lit.key_string()) {
                valid = false;
                break;
            }
        }
        if valid {
            return Some(&cand.name);
        }
    }
    None
}

fn emit_union(ctx: &mut EmitCtx<'_>, branches: &[SchemaAst], v: &str, path_expr: &str) -> String {
    if branches.is_empty() {
        return format!("{}\n", ctx.fail_stmt(path_expr, "never"));
    }
    if branches.iter().all(|b| matches!(b, SchemaAst::Literal(_))) {
        let cond = branches
            .iter()
            .filter_map(|b| match b {
                SchemaAst::Literal(l) => Some(format!("{v} !== {}", l.to_js())),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" && ");
        return format!(
            "if ({cond}) {}\n",
            ctx.fail_stmt(path_expr, "expected one of literals")
        );
    }
    if let Some(disc_key) = find_discriminator(branches) {
        return emit_discriminated_union(ctx, branches, disc_key, v, path_expr);
    }
    let ok_var = ctx.next_var("_uok");
    let res_var = ctx.next_var("_ur");
    let mut code = format!("let {ok_var} = false, {res_var};\n");
    ctx.in_union_branch += 1;
    for branch in branches {
        let bv = ctx.next_var("_bv");
        let b_code = emit_node(ctx, branch, &bv, path_expr, None);
        code.push_str(&format!(
            "if (!{ok_var}) {{ const _t = (({bv}) => {{ {b_code} return {bv}; }})({v}); if (!{}(_t)) {{ {ok_var} = true; {res_var} = _t; }} }}\n",
            ctx.cfg.is_fail_fn
        ));
    }
    ctx.in_union_branch -= 1;
    code.push_str(&format!(
        "if (!{ok_var}) {}\n{v} = {res_var};\n",
        ctx.fail_stmt(path_expr, "union mismatch")
    ));
    code
}

fn emit_discriminated_union(
    ctx: &mut EmitCtx<'_>,
    branches: &[SchemaAst],
    disc_key: &str,
    v: &str,
    path_expr: &str,
) -> String {
    let key_lit = js_str(disc_key);
    let own_guard = if is_object_proto_key(disc_key) {
        format!(
            "if (!Object.prototype.hasOwnProperty.call({v}, {key_lit})) {}\n",
            ctx.fail_stmt(
                &format!("{path_expr} + \".\" + {key_lit}"),
                "unexpected discriminator"
            )
        )
    } else {
        String::new()
    };
    let mut code = format!(
        "if (typeof {v} !== \"object\" || {v} === null || Array.isArray({v})) {}\n{own_guard}switch ({v}[{key_lit}]) {{\n",
        ctx.fail_stmt(path_expr, "expected object")
    );
    for branch in branches {
        let SchemaAst::Struct { props, .. } = branch else {
            continue;
        };
        let Some(SchemaProp {
            schema: SchemaAst::Literal(lit),
            ..
        }) = props.iter().find(|p| p.name == disc_key)
        else {
            continue;
        };
        code.push_str(&format!("  case {}: {{\n", lit.to_js()));
        code.push_str(&emit_node(
            ctx,
            branch,
            v,
            path_expr,
            Some(ObjectEmitHints {
                skip_object_check: true,
                known_disc: Some((disc_key, lit)),
            }),
        ));
        code.push_str("    break;\n  }\n");
    }
    code.push_str(&format!(
        "  default: {}\n}}\n",
        ctx.fail_stmt(
            &format!("{path_expr} + \".\" + {key_lit}"),
            "unexpected discriminator"
        )
    ));
    code
}



fn eval_num(expr: &Expression<'_>) -> Result<f64, UnsupportedEffect> {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => Ok(n.value),
        Expression::UnaryExpression(u) => {
            let v = eval_num(&u.argument)?;
            match u.operator {
                UnaryOperator::UnaryNegation => Ok(-v),
                UnaryOperator::UnaryPlus => Ok(v),
                _ => Err(UnsupportedEffect::new("Expected numeric literal in Schema")),
            }
        }
        _ => Err(UnsupportedEffect::new("Expected numeric literal in Schema")),
    }
}

fn eval_str(expr: &Expression<'_>) -> Result<String, UnsupportedEffect> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s
            .value
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| UnsupportedEffect::new("Invalid UTF-8 string literal in Schema")),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(str::to_string)
            .ok_or_else(|| UnsupportedEffect::new("Invalid template literal in Schema")),
        _ => Err(UnsupportedEffect::new("Expected string literal in Schema")),
    }
}

fn eval_schema_literal(expr: &Expression<'_>) -> Result<SchemaLiteral, UnsupportedEffect> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s
            .value
            .as_str()
            .map(|v| SchemaLiteral::Str(v.to_string()))
            .ok_or_else(|| UnsupportedEffect::new("Invalid string literal")),
        Expression::NumericLiteral(n) => Ok(SchemaLiteral::Num(n.value)),
        Expression::BooleanLiteral(b) => Ok(SchemaLiteral::Bool(b.value)),
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::LogicalNot => match unwrap_parens(&u.argument) {
                Expression::NumericLiteral(n) => Ok(SchemaLiteral::Bool(n.value == 0.0)),
                _ => Err(UnsupportedEffect::new(
                    "Unsupported unary literal in Schema",
                )),
            },
            UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus => {
                Ok(SchemaLiteral::Num(eval_num(expr)?))
            }
            _ => Err(UnsupportedEffect::new(
                "Unsupported unary literal in Schema",
            )),
        },
        _ => Err(UnsupportedEffect::new(
            "Unsupported Effect Schema v4 Literal value",
        )),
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

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn format_js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

use alloyc_mir::is_valid_js_ident;

fn format_obj_literal_key(name: &str, key_lit: &str) -> String {
    if name == "__proto__" {
        "[\"__proto__\"]".to_string()
    } else if is_valid_js_ident(name) {
        name.to_string()
    } else {
        key_lit.to_string()
    }
}

/// Convert a positive finite float to `(digits_str, base10_exponent)` matching Effect v4's
/// `Number.toScientificInteger(d)` (e.g. `0.1` -> `("1", -1)`, `0.25` -> `("25", -2)`).
fn float_to_scientific_integer(d: f64) -> (String, i32) {
    let sci = format!("{:e}", d.abs());
    let (mant, exp_str) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|&c| c != '.').collect();
    let adjusted_exp = exp - (digits.len() as i32) + 1;
    (digits, adjusted_exp)
}

/// Emit floating-point-safe `Schema.isMultipleOf(d)` check matching Effect v4's `Number.remainder(v, d) === 0`.
fn emit_multiple_of_check(ctx: &EmitCtx<'_>, v: &str, path_expr: &str, d: f64) -> String {
    let d_abs = d.abs();
    let fail = ctx.fail_stmt(
        path_expr,
        &format!("expected multiple of {}", format_js_number(d_abs)),
    );
    if d_abs.fract() == 0.0 && d_abs <= 9_007_199_254_740_991.0 {
        let d_lit = format_js_number(d_abs);
        return format!("if (!Number.isFinite({v}) || {v} % {d_lit} !== 0) {fail}\n");
    }
    let (dc, de) = float_to_scientific_integer(d_abs);
    format!(
        "if (!Number.isFinite({v}) || (() => {{ const _s = Math.abs({v}).toExponential(), _i = _s.indexOf(\"e\"), _dg = _s.slice(0, _i).replace(\".\", \"\"); const _sc = BigInt(_dg), _se = Number(_s.slice(_i + 1)) - _dg.length + 1, _ex = Math.min(_se, {de}); return (_sc * 10n ** BigInt(_se - _ex)) % ({dc}n * 10n ** BigInt({de} - _ex)) !== 0n; }})()) {fail}\n"
    )
}
