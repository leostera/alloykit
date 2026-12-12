use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SchemaIr {
    String {
        min: Option<usize>,
        max: Option<usize>,
        email: bool,
    },
    Number {
        int: bool,
        min: Option<f64>,
        max: Option<f64>,
    },
    Boolean,
    Enum {
        values: Vec<String>,
    },
    Literal {
        value: serde_json::Value,
    },
    Default {
        inner: Box<SchemaIr>,
        default_value: serde_json::Value,
    },
    Optional {
        inner: Box<SchemaIr>,
    },
    Nullable {
        inner: Box<SchemaIr>,
    },
    Array {
        element: Box<SchemaIr>,
    },
    Object {
        fields: Vec<ObjectFieldIr>,
    },
    Any,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ObjectFieldIr {
    pub key: String,
    pub schema: SchemaIr,
}

pub struct EmittedSchemaParser {
    pub helper_decls: String,
    pub expr: String,
}

const EMAIL_RE: &str = r"/^(?!\.)(?!.*\.\.)([A-Za-z0-9_'+\-\.]*)[A-Za-z0-9_+-]@([A-Za-z0-9][A-Za-z0-9\-]*\.)+[A-Za-z]{2,}$/";

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

fn is_simple_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if s == "__proto__" {
        return false;
    }
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn prop_access(obj: &str, key: &str) -> String {
    if is_simple_ident(key) {
        format!("{obj}.{key}")
    } else {
        format!("{obj}[{}]", js_str(key))
    }
}

fn prop_key(key: &str) -> String {
    if is_simple_ident(key) {
        key.to_string()
    } else {
        js_str(key)
    }
}

/// Emit a zero-eval, zero-dependency, monomorphic-literal Zod-compatible validator object
/// (`{ parse, safeParse, "~standard": { version: 1, vendor: "alloykit", validate } }`).
pub fn emit_zod_parser(ir: &SchemaIr, prefix: &str) -> EmittedSchemaParser {
    let mut decls = String::new();
    let mut uses_email = false;
    let err_sym = format!("{prefix}_ERR");
    let fail_fn = format!("{prefix}_fail");
    let email_re_var = format!("{prefix}_EMAIL_RE");

    let mut fn_counter = 0usize;
    let root_fn = emit_node_fn(
        ir,
        prefix,
        &err_sym,
        &fail_fn,
        &email_re_var,
        &mut fn_counter,
        &mut uses_email,
        &mut decls,
    );

    let mut header = format!(
        "const {err_sym}=Symbol();\nlet {prefix}_e=null;\nfunction {fail_fn}(m,p){{{prefix}_e={{message:m,path:p||[]}};return {err_sym}}}\n"
    );
    if uses_email {
        header.push_str(&format!("const {email_re_var}={EMAIL_RE};\n"));
    }
    header.push_str(&decls);

    let expr = format!(
        "({{safeParse(v){{const r={root_fn}(v);if(r==={err_sym})return{{success:false,error:{{issues:[{prefix}_e]}}}};return{{success:true,data:r}}}},parse(v){{const r={root_fn}(v);if(r==={err_sym})throw new Error({prefix}_e.message);return r}},\"~standard\":{{version:1,vendor:\"alloykit\",validate(v){{const r={root_fn}(v);return r==={err_sym}?{{issues:[{prefix}_e]}}:{{value:r}}}}}}}})"
    );

    EmittedSchemaParser {
        helper_decls: header,
        expr,
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_node_fn(
    ir: &SchemaIr,
    prefix: &str,
    err_sym: &str,
    fail_fn: &str,
    email_re_var: &str,
    counter: &mut usize,
    uses_email: &mut bool,
    decls: &mut String,
) -> String {
    let id = *counter;
    *counter += 1;
    let fn_name = format!("{prefix}_p{id}");

    let body = match ir {
        SchemaIr::String { min, max, email } => {
            let mut b = format!(
                "if(typeof v!==\"string\")return {fail_fn}(\"Expected string\");"
            );
            if let Some(m) = min {
                b.push_str(&format!("if(v.length<{m})return {fail_fn}(\"Too small\");"));
            }
            if let Some(m) = max {
                b.push_str(&format!("if(v.length>{m})return {fail_fn}(\"Too big\");"));
            }
            if *email {
                *uses_email = true;
                b.push_str(&format!(
                    "if(!{email_re_var}.test(v))return {fail_fn}(\"Invalid email\");"
                ));
            }
            b.push_str("return v;");
            b
        }
        SchemaIr::Number { int, min, max } => {
            let mut b = format!(
                "if(typeof v!==\"number\"||Number.isNaN(v))return {fail_fn}(\"Expected number\");"
            );
            if *int {
                b.push_str(&format!(
                    "if(!Number.isInteger(v))return {fail_fn}(\"Expected integer\");"
                ));
            }
            if let Some(m) = min {
                b.push_str(&format!("if(v<{m})return {fail_fn}(\"Too small\");"));
            }
            if let Some(m) = max {
                b.push_str(&format!("if(v>{m})return {fail_fn}(\"Too big\");"));
            }
            b.push_str("return v;");
            b
        }
        SchemaIr::Boolean => {
            format!("if(typeof v!==\"boolean\")return {fail_fn}(\"Expected boolean\");return v;")
        }
        SchemaIr::Enum { values } => {
            let checks: Vec<String> = values.iter().map(|s| format!("v==={}", js_str(s))).collect();
            if checks.is_empty() {
                format!("return {fail_fn}(\"Invalid enum\");")
            } else {
                format!(
                    "if(!({}))return {fail_fn}(\"Invalid enum value\");return v;",
                    checks.join("||")
                )
            }
        }
        SchemaIr::Literal { value } => {
            let lit = serde_json::to_string(value).unwrap();
            format!("if(v!=={lit})return {fail_fn}(\"Invalid literal\");return v;")
        }
        SchemaIr::Default {
            inner,
            default_value,
        } => {
            let inner_fn = emit_node_fn(inner, prefix, err_sym, fail_fn, email_re_var, counter, uses_email, decls);
            let def_lit = serde_json::to_string(default_value).unwrap();
            format!("if(v===undefined)return {def_lit};return {inner_fn}(v);")
        }
        SchemaIr::Optional { inner } => {
            let inner_fn = emit_node_fn(inner, prefix, err_sym, fail_fn, email_re_var, counter, uses_email, decls);
            format!("if(v===undefined)return undefined;return {inner_fn}(v);")
        }
        SchemaIr::Nullable { inner } => {
            let inner_fn = emit_node_fn(inner, prefix, err_sym, fail_fn, email_re_var, counter, uses_email, decls);
            format!("if(v===null)return null;return {inner_fn}(v);")
        }
        SchemaIr::Array { element } => {
            let elem_fn = emit_node_fn(element, prefix, err_sym, fail_fn, email_re_var, counter, uses_email, decls);
            format!(
                "if(!Array.isArray(v))return {fail_fn}(\"Expected array\");const o=new Array(v.length);for(let i=0;i<v.length;i++){{const r={elem_fn}(v[i]);if(r==={err_sym})return {err_sym};o[i]=r}}return o;"
            )
        }
        SchemaIr::Object { fields } => {
            let mut b = format!(
                "if(typeof v!==\"object\"||v===null||Array.isArray(v))return {fail_fn}(\"Expected object\");"
            );
            let mut literal_entries = Vec::with_capacity(fields.len());
            for (fi, f) in fields.iter().enumerate() {
                let f_fn = emit_node_fn(
                    &f.schema,
                    prefix,
                    err_sym,
                    fail_fn,
                    email_re_var,
                    counter,
                    uses_email,
                    decls,
                );
                let fv = format!("_f{fi}");
                let read = prop_access("v", &f.key);
                b.push_str(&format!(
                    "const {fv}={f_fn}({read});if({fv}==={err_sym})return {err_sym};"
                ));
                literal_entries.push(format!("{}:{fv}", prop_key(&f.key)));
            }
            // Monomorphic fixed-shape object literal (zero allocation on failure, single V8 hidden class!)
            b.push_str(&format!("return{{{}}};", literal_entries.join(",")));
            b
        }
        SchemaIr::Any => "return v;".to_string(),
    };

    decls.push_str(&format!("function {fn_name}(v){{{body}}}\n"));
    fn_name
}
