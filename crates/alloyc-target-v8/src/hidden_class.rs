use crate::dispatch::is_simple_js_ident;
use crate::V8Target;
use alloyc_codegen_js::{js_arg_expr, js_object_property_key, js_string_literal};

/// A single property in a monomorphic V8 object literal.
///
/// Leaving `value_js` as `None` emits an explicit `undefined` initializer so every
/// allocation site shares the exact same V8 Hidden Class (`Map`) with fast in-object
/// properties instead of branching across polymorphic Maps or using `delete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectFieldSpec {
    pub key: String,
    pub value_js: Option<String>,
}

impl ObjectFieldSpec {
    pub fn value(key: impl Into<String>, value_js: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value_js: Some(value_js.into()),
        }
    }

    pub fn undefined(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value_js: None,
        }
    }
}

/// Specification for a monomorphic object literal emitted in fixed canonical field order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonomorphicObjectSpec {
    pub fields: Vec<ObjectFieldSpec>,
}

/// A single instance field initialized unconditionally in a V8-monomorphic class constructor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassFieldSpec {
    pub name: String,
    pub init_js: String,
}

/// Specification for a V8-monomorphic class whose constructor assigns every field in a
/// single deterministic order (guaranteeing one Map transition chain and zero dictionary
/// transitions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonomorphicClassSpec {
    pub class_name: String,
    pub params: Vec<String>,
    pub fields: Vec<ClassFieldSpec>,
    pub methods_js: Vec<String>,
}

/// Specification for clearing an object property without transitioning V8's Hidden Class
/// to slow dictionary mode (emits `obj.k=undefined;` instead of `delete obj.k;`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearPropertySpec {
    pub target_expr: String,
    pub key: String,
}

/// Specification for a V8 packed-elements array collection loop.
///
/// V8 marks `new Array(n)` as `HOLEY_SMI_ELEMENTS` / `HOLEY_ELEMENTS` permanently,
/// adding hole-checks on every indexed load (~1.88x slower on V8 14.6). Using `[]` +
/// `.push(...)` keeps `PACKED_*_ELEMENTS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayCollectSpec {
    pub result_var: String,
    pub item_var: String,
    pub source_js: String,
    pub item_expr_js: String,
}

fn format_member_key(key: &str) -> String {
    if key != "__proto__" && is_simple_js_ident(key) {
        key.to_string()
    } else {
        js_object_property_key(key)
    }
}

impl V8Target {
    /// Emit a monomorphic JS object literal with deterministic property order and explicit
    /// `undefined` placeholders for absent fields (never emits `delete`).
    pub fn emit_monomorphic_object(&self, spec: &MonomorphicObjectSpec) -> String {
        let entries: Vec<String> = spec
            .fields
            .iter()
            .map(|f| {
                let val = f
                    .value_js
                    .as_deref()
                    .map(js_arg_expr)
                    .unwrap_or_else(|| "undefined".to_string());
                format!("{}:{val}", format_member_key(&f.key))
            })
            .collect();
        format!("{{{}}}", entries.join(","))
    }

    /// Emit a monomorphic JS `class` whose constructor initializes all fields in fixed order.
    pub fn emit_monomorphic_class(&self, spec: &MonomorphicClassSpec) -> String {
        let params = spec.params.join(",");
        let inits: Vec<String> = spec
            .fields
            .iter()
            .map(|f| {
                if is_simple_js_ident(&f.name) {
                    format!("this.{}={};", f.name, f.init_js)
                } else {
                    format!("this[{}]={};", js_string_literal(&f.name), f.init_js)
                }
            })
            .collect();
        let mut body = format!("constructor({params}){{{}}}", inits.join(""));
        for method in &spec.methods_js {
            body.push_str(method);
        }
        format!("class {}{{{body}}}", spec.class_name)
    }

    /// Clear a property by assigning `undefined` instead of `delete`, preserving V8's fast
    /// in-object hidden class (`%HasFastProperties === true`).
    pub fn emit_clear_property(&self, spec: &ClearPropertySpec) -> String {
        if spec.key != "__proto__" && is_simple_js_ident(&spec.key) {
            format!("{}.{}=undefined;", spec.target_expr, spec.key)
        } else {
            format!(
                "{}[{}]=undefined;",
                spec.target_expr,
                js_string_literal(&spec.key)
            )
        }
    }

    /// Emit a packed-elements array collect loop (`[]` + `.push`) avoiding V8's `HOLEY` tax.
    pub fn emit_array_collect(&self, spec: &ArrayCollectSpec) -> String {
        let idx_var = format!("{}_i", spec.result_var);
        let src_var = format!("{}_s", spec.result_var);
        format!(
            "const {src_var}={src};const {res}=[];for(let {idx_var}=0;{idx_var}<{src_var}.length;{idx_var}++){{const {item}={src_var}[{idx_var}];{res}.push({expr});}}",
            src = spec.source_js,
            res = spec.result_var,
            item = spec.item_var,
            expr = js_arg_expr(&spec.item_expr_js),
        )
    }
}
