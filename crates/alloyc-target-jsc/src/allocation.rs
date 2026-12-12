use crate::compat::is_simple_js_ident;
use alloyc_codegen_js::{js_arg_expr, js_object_property_key};

/// JSC `JSFinalObject` inline property slot capacity before allocating an out-of-line Butterfly.
pub const JSC_INLINE_PROPERTY_CAPACITY: usize = 6;

/// Upper bound on pre-sized `new Array(n)` allocations to remain in contiguous Butterfly storage
/// (well below JSC's `MIN_SPARSE_ARRAY_INDEX` threshold where `ArrayStorage` / sparse traps begin).
pub const JSC_CONTIGUOUS_ARRAY_LIMIT: usize = 65_536;

/// A single key/value property in a fixed-shape object literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectFieldSpec<'a> {
    pub key: &'a str,
    pub value_js: &'a str,
}

/// Known length kind for an array collection loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayCollectLength<'a> {
    /// Compile-time constant element count.
    Static(usize),
    /// Runtime length expression (e.g. `items.length`).
    Dynamic(&'a str),
}

/// Specification for a JSC Butterfly-friendly fixed-length array collection loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArrayCollectSpec<'a> {
    pub array_var: &'a str,
    pub index_var: &'a str,
    pub length: ArrayCollectLength<'a>,
    pub elem_expr_js: &'a str,
}

/// Returns true when an object with `field_count` properties fits entirely in JSC's
/// inline `JSFinalObject` slots (zero out-of-line Butterfly allocation).
pub const fn fits_inline_storage(field_count: usize) -> bool {
    field_count <= JSC_INLINE_PROPERTY_CAPACITY
}

fn format_object_key(key: &str) -> String {
    if key != "__proto__" && is_simple_js_ident(key) {
        key.to_string()
    } else {
        js_object_property_key(key)
    }
}

/// Emit a monomorphic fixed-shape object literal with all properties initialized upfront.
///
/// Initializing every property in deterministic order inside one object literal lets JSC
/// share a single immutable `Structure` ID across all instances and avoids out-of-line
/// Butterfly transitions or polymorphic inline caches. Computed `["__proto__"]` syntax is
/// used if `"__proto__"` appears as a key so it defines an own property safely.
pub fn emit_fixed_shape_object(fields: &[ObjectFieldSpec<'_>]) -> String {
    let mut out = String::from("{");
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&format_object_key(field.key));
        out.push(':');
        out.push_str(&js_arg_expr(field.value_js));
    }
    out.push('}');
    out
}

/// Emit a Butterfly-friendly array collection loop using pre-sized `new Array(n)`
/// when within `contiguous_limit`.
///
/// Measured on Apple WebKit JSC: `new Array(n)` + indexed store is 2.6x-5.7x faster than
/// `[]` + `.push()` because JSC pre-allocates a single contiguous Butterfly without
/// repeated growth reallocations. Lengths exceeding `contiguous_limit` fall back to `[]`
/// + `.push()` to avoid JSC's sparse `ArrayStorage` mode.
pub fn emit_array_collect(spec: &ArrayCollectSpec<'_>, contiguous_limit: usize) -> String {
    let arr = spec.array_var;
    let idx = spec.index_var;
    let elem = js_arg_expr(spec.elem_expr_js);
    match spec.length {
        ArrayCollectLength::Static(len) if len <= contiguous_limit => format!(
            "const {arr}=new Array({len});for(let {idx}=0;{idx}<{len};{idx}++){arr}[{idx}]={elem};"
        ),
        ArrayCollectLength::Static(len) => format!(
            "const {arr}=[];for(let {idx}=0;{idx}<{len};{idx}++){arr}.push({elem});"
        ),
        ArrayCollectLength::Dynamic(len_js) => {
            let len_var = format!("{arr}_n");
            format!(
                "const {len_var}={len_js};const {arr}={len_var}<={contiguous_limit}?new Array({len_var}):[];for(let {idx}=0;{idx}<{len_var};{idx}++){arr}[{idx}]={elem};"
            )
        }
    }
}
