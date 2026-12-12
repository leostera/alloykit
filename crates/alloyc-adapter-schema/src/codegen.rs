use crate::ir::SchemaIr;
use rustc_hash::FxHashMap;

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn is_valid_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn prop_access(obj: &str, key: &str) -> String {
    if is_valid_js_ident(key) {
        format!("{obj}.{key}")
    } else {
        format!("{obj}[{}]", js_str(key))
    }
}

fn prop_key(key: &str) -> String {
    if is_valid_js_ident(key) {
        key.to_string()
    } else {
        js_str(key)
    }
}

#[derive(Default)]
struct EmitState {
    counter: usize,
    uses_email: bool,
    uses_uuid: bool,
    regexes: Vec<(String, String)>,
    rec_fns: FxHashMap<usize, String>,
    decls: String,
}

/// Emit a zero-eval, monomorphic, V8/JSC-optimized Zod-compatible parser object expression
/// supporting `.parse`, `.safeParse`, `.parseAsync`, `.safeParseAsync`, `.is`, and Standard Schema v1 (`~standard`).
pub fn emit_zod_parser(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "zod", false)
}

/// Emit a zero-eval compiled validator function for `z.compile(S, opts?)` declaration sites.
pub fn emit_zod_compile_fn(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "zod", true)
}

/// Emit a zero-eval Valibot-compatible parser object (with structured `PathItem[]` issues!).
pub fn emit_valibot_parser(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "valibot", false)
}

/// Emit a zero-eval `@alloykit/schema` `CompiledParser` object for `compile(schema)` sites
/// (`parse`, `safeParse` returning `{ ok, value } | { ok: false, path, message }`, `is`, `~standard`).
pub fn emit_alloykit_compiled_parser(ir: &SchemaIr, prefix: &str, vendor: &str) -> String {
    emit_parser_core(ir, prefix, if vendor == "valibot" { "alloykit-valibot" } else { "alloykit-zod" }, false)
}

fn emit_parser_core(ir: &SchemaIr, prefix: &str, vendor: &str, return_fn_only: bool) -> String {
    let mut st = EmitState::default();
    let err_sym = format!("{prefix}_ERR");
    let err_msg = format!("{prefix}_msg");
    let err_path = format!("{prefix}_path");
    let fail_fn = format!("{prefix}_fail");
    let email_re_var = format!("{prefix}_EMAIL_RE");
    let uuid_re_var = format!("{prefix}_UUID_RE");

    let root_fn = emit_node_fn(
        ir,
        prefix,
        &err_sym,
        &fail_fn,
        &err_path,
        &email_re_var,
        &uuid_re_var,
        &mut st,
    );

    let mut out = String::new();
    out.push_str("(() => {\n");
    out.push_str(&format!(
        "const {err_sym}=Symbol();let {err_msg}=\"\",{err_path}=null;\n"
    ));
    out.push_str(&format!(
        "function {fail_fn}(m,p){{{err_msg}=m;{err_path}=p||null;return {err_sym}}}\n"
    ));
    if st.uses_email {
        out.push_str(&format!(
            "const {email_re_var}=/^[^\\s@]+@[^\\s@]+\\.[^\\s@]+$/;\n"
        ));
    }
    if st.uses_uuid {
        out.push_str(&format!(
            "const {uuid_re_var}=/^[0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{12}}$/;\n"
        ));
    }
    for (rvar, rpat) in &st.regexes {
        out.push_str(&format!("const {rvar}=new RegExp({});\n", js_str(rpat)));
    }
    out.push_str(&st.decls);

    if return_fn_only {
        out.push_str(&format!(
            "return function(v){{const r={root_fn}(v);if(r==={err_sym})throw new Error({err_msg});return r}};\n}})()"
        ));
        return out;
    }

    if vendor == "alloykit-zod" || vendor == "alloykit-valibot" {
        let std_vendor = if vendor == "alloykit-valibot" { "valibot" } else { "zod" };
        out.push_str(
            "function _fmtPath(p){if(!p||!p.length)return \"$\";let s=\"$\";for(let i=0;i<p.length;i++){const k=p[i];s+=typeof k===\"number\"?\"[\"+k+\"]\":\".\"+k}return s}\n"
        );
        out.push_str(&format!(
            "function _p(v){{const r={root_fn}(v);if(r==={err_sym})throw new Error({err_msg});return r}}\n"
        ));
        out.push_str(&format!(
            "function _sp(v){{const r={root_fn}(v);return r==={err_sym}?{{ok:false,path:_fmtPath({err_path}),message:{err_msg}}}:{{ok:true,value:r}}}}\n"
        ));
        out.push_str(&format!(
            "return{{\n  parse:_p,\n  safeParse:_sp,\n  is(v){{return {root_fn}(v)!=={err_sym}}},\n  \"~standard\":{{version:1,vendor:\"{std_vendor}\",validate(v){{const r={root_fn}(v);return r==={err_sym}?{{issues:[{{message:{err_msg},path:({err_path}&&{err_path}.length)?{err_path}:undefined}}]}}:{{value:r}}}}}}\n}};\n}})()"
        ));
    } else if vendor == "valibot" {
        out.push_str(
            "function _mkVPath(p){if(!p||!p.length)return undefined;return p.map(k=>({type:typeof k===\"number\"?\"array\":\"object\",origin:\"value\",key:k}))}\n",
        );
        out.push_str(&format!(
            "function _sp(v){{const r={root_fn}(v);if(r==={err_sym})return{{typed:false,success:false,output:v,issues:[{{kind:\"validation\",type:\"custom\",input:v,expected:\"valid\",received:typeof v,message:{err_msg},path:_mkVPath({err_path})}}]}};return{{typed:true,success:true,output:r,issues:undefined}}}}\n"
        ));
        out.push_str(&format!(
            "function _p(v){{const r={root_fn}(v);if(r==={err_sym})throw new Error({err_msg});return r}}\n"
        ));
        out.push_str(&format!(
            "return{{\n  parse:_p,\n  safeParse:_sp,\n  parseAsync(v){{try{{return Promise.resolve(_p(v))}}catch(e){{return Promise.reject(e)}}}},\n  safeParseAsync(v){{return Promise.resolve(_sp(v))}},\n  is(v){{return {root_fn}(v)!=={err_sym}}},\n  \"~run\"(d){{const r={root_fn}(d.value);if(r==={err_sym}){{d.typed=false;d.issues=[{{kind:\"validation\",type:\"custom\",input:d.value,expected:\"valid\",received:typeof d.value,message:{err_msg},path:_mkVPath({err_path})}}];return d}}d.typed=true;d.value=r;return d}},\n  \"~standard\":{{version:1,vendor:\"valibot\",validate(v){{const r={root_fn}(v);return r==={err_sym}?{{issues:[{{message:{err_msg},path:({err_path}&&{err_path}.length)?{err_path}:undefined}}]}}:{{value:r}}}}}}\n}};\n}})()"
        ));
    } else {
        out.push_str(&format!(
            "function _mkErr(){{const iss=[{{code:\"custom\",path:{err_path}||[],message:{err_msg}}}];const e=new Error(JSON.stringify(iss));e.name=\"ZodError\";e.issues=iss;return e}}\n"
        ));
        out.push_str(&format!(
            "function _p(v){{const r={root_fn}(v);if(r==={err_sym})throw _mkErr();return r}}\n"
        ));
        out.push_str(&format!(
            "function _sp(v){{const r={root_fn}(v);return r==={err_sym}?{{success:false,error:_mkErr()}}:{{success:true,data:r}}}}\n"
        ));
        out.push_str(&format!(
            "return{{\n  parse:_p,\n  safeParse:_sp,\n  parseAsync(v){{try{{return Promise.resolve(_p(v))}}catch(e){{return Promise.reject(e)}}}},\n  safeParseAsync(v){{return Promise.resolve(_sp(v))}},\n  is(v){{return {root_fn}(v)!=={err_sym}}},\n  \"~standard\":{{version:1,vendor:\"zod\",validate(v){{const r={root_fn}(v);return r==={err_sym}?{{issues:[{{message:{err_msg},path:({err_path}&&{err_path}.length)?{err_path}:undefined}}]}}:{{value:r}}}}}}\n}};\n}})()"
        ));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn emit_node_fn(
    ir: &SchemaIr,
    prefix: &str,
    err_sym: &str,
    fail_fn: &str,
    err_path: &str,
    email_re_var: &str,
    uuid_re_var: &str,
    st: &mut EmitState,
) -> String {
    if let SchemaIr::RecRef { id } = ir
        && let Some(existing) = st.rec_fns.get(id)
    {
        return existing.clone();
    }
    let id = st.counter;
    st.counter += 1;
    let fn_name = format!("{prefix}_n{id}");
    if let SchemaIr::Rec { id: rec_id, body } = ir {
        st.rec_fns.insert(*rec_id, fn_name.clone());
        let inner_fn = emit_node_fn(
            body,
            prefix,
            err_sym,
            fail_fn,
            err_path,
            email_re_var,
            uuid_re_var,
            st,
        );
        st.decls
            .push_str(&format!("function {fn_name}(v){{return {inner_fn}(v)}}\n"));
        return fn_name;
    }

    let body = match ir {
        SchemaIr::String {
            min,
            max,
            email,
            url,
            uuid,
            trim,
            to_lower,
            to_upper,
            regex,
        } => {
            let mut b = format!(
                "if(typeof v!==\"string\")return {fail_fn}(\"Expected string\");"
            );
            if *trim {
                b.push_str("v=v.trim();");
            }
            if *to_lower {
                b.push_str("v=v.toLowerCase();");
            }
            if *to_upper {
                b.push_str("v=v.toUpperCase();");
            }
            if let Some(m) = min {
                b.push_str(&format!(
                    "if(v.length<{m})return {fail_fn}(\"Too small\");"
                ));
            }
            if let Some(m) = max {
                b.push_str(&format!(
                    "if(v.length>{m})return {fail_fn}(\"Too big\");"
                ));
            }
            if *email {
                st.uses_email = true;
                b.push_str(&format!(
                    "if(!{email_re_var}.test(v))return {fail_fn}(\"Invalid email\");"
                ));
            }
            if *uuid {
                st.uses_uuid = true;
                b.push_str(&format!(
                    "if(!{uuid_re_var}.test(v))return {fail_fn}(\"Invalid uuid\");"
                ));
            }
            if *url {
                b.push_str(&format!(
                    "try{{new URL(v)}}catch(_){{return {fail_fn}(\"Invalid url\")}}"
                ));
            }
            if let Some(pat) = regex {
                let ridx = st.regexes.len();
                let rvar = format!("{prefix}_RE{ridx}");
                st.regexes.push((rvar.clone(), pat.clone()));
                b.push_str(&format!(
                    "if(!{rvar}.test(v))return {fail_fn}(\"Invalid string\");"
                ));
            }
            b.push_str("return v;");
            b
        }
        SchemaIr::Number { int, min, max } => {
            // R10-5a: Zod v4 z.number() rejects NaN, Infinity, and -Infinity via Number.isFinite(v)!
            let mut b = format!(
                "if(typeof v!==\"number\"||!Number.isFinite(v))return {fail_fn}(\"Expected number\");"
            );
            if *int {
                b.push_str(&format!(
                    "if(!Number.isInteger(v))return {fail_fn}(\"Expected integer\");"
                ));
            }
            if let Some(m) = min {
                b.push_str(&format!("if(v<{m})return {fail_fn}(\"Number too small\");"));
            }
            if let Some(m) = max {
                b.push_str(&format!("if(v>{m})return {fail_fn}(\"Number too large\");"));
            }
            b.push_str("return v;");
            b
        }
        SchemaIr::Boolean => {
            format!("if(typeof v!==\"boolean\")return {fail_fn}(\"Expected boolean\");return v;")
        }
        SchemaIr::Null => {
            format!("if(v!==null)return {fail_fn}(\"Expected null\");return null;")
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
            let inner_fn =
                emit_node_fn(inner, prefix, err_sym, fail_fn, err_path, email_re_var, uuid_re_var, st);
            let def_lit = serde_json::to_string(default_value).unwrap_or_else(|_| "undefined".to_string());
            format!("if(v===undefined)return {def_lit};return {inner_fn}(v);")
        }
        SchemaIr::Catch {
            inner,
            fallback_value,
        } => {
            let inner_fn =
                emit_node_fn(inner, prefix, err_sym, fail_fn, err_path, email_re_var, uuid_re_var, st);
            let fb_lit = serde_json::to_string(fallback_value).unwrap_or_else(|_| "undefined".to_string());
            format!("const _c={inner_fn}(v);if(_c==={err_sym})return {fb_lit};return _c;")
        }
        SchemaIr::Optional { inner } => {
            let inner_fn =
                emit_node_fn(inner, prefix, err_sym, fail_fn, err_path, email_re_var, uuid_re_var, st);
            format!("if(v===undefined)return undefined;return {inner_fn}(v);")
        }
        SchemaIr::ExactOptional { inner } => {
            let inner_fn =
                emit_node_fn(inner, prefix, err_sym, fail_fn, err_path, email_re_var, uuid_re_var, st);
            format!("return {inner_fn}(v);")
        }
        SchemaIr::Nullable { inner } => {
            let inner_fn =
                emit_node_fn(inner, prefix, err_sym, fail_fn, err_path, email_re_var, uuid_re_var, st);
            format!("if(v===null)return null;return {inner_fn}(v);")
        }
        SchemaIr::Readonly { inner } => {
            // R10-15b: Preserve Object.freeze semantics of .readonly()!
            let inner_fn =
                emit_node_fn(inner, prefix, err_sym, fail_fn, err_path, email_re_var, uuid_re_var, st);
            format!("const _ro={inner_fn}(v);if(_ro==={err_sym})return {err_sym};return Object.freeze(_ro);")
        }
        SchemaIr::Array { element } => {
            let elem_fn = emit_node_fn(
                element,
                prefix,
                err_sym,
                fail_fn,
                err_path,
                email_re_var,
                uuid_re_var,
                st,
            );
            format!(
                "if(!Array.isArray(v))return {fail_fn}(\"Expected array\");const o=new Array(v.length);for(let i=0;i<v.length;i++){{const r={elem_fn}(v[i]);if(r==={err_sym}){{{err_path}={err_path}?[i,...{err_path}]:[i];return {err_sym}}}o[i]=r}}return o;"
            )
        }
        SchemaIr::Tuple { items } => {
            let mut b = format!(
                "if(!Array.isArray(v)||v.length!=={})return {fail_fn}(\"Expected tuple\");",
                items.len()
            );
            let mut elems = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                let f_fn = emit_node_fn(
                    item,
                    prefix,
                    err_sym,
                    fail_fn,
                    err_path,
                    email_re_var,
                    uuid_re_var,
                    st,
                );
                let tv = format!("_t{i}");
                b.push_str(&format!(
                    "const {tv}={f_fn}(v[{i}]);if({tv}==={err_sym}){{{err_path}={err_path}?[{i},...{err_path}]:[{i}];return {err_sym}}}"
                ));
                elems.push(tv);
            }
            b.push_str(&format!("return[{}];", elems.join(",")));
            b
        }
        SchemaIr::Object { fields, strict } => {
            let mut b = format!(
                "if(typeof v!==\"object\"||v===null||Array.isArray(v))return {fail_fn}(\"Expected object\");"
            );
            if *strict {
                let allowed: Vec<String> = fields
                    .iter()
                    .map(|f| format!("k!=={}", js_str(&f.key)))
                    .collect();
                if allowed.is_empty() {
                    b.push_str(&format!(
                        "for(const k in v)if(Object.prototype.hasOwnProperty.call(v,k))return {fail_fn}(\"Unrecognized key\");"
                    ));
                } else {
                    b.push_str(&format!(
                        "for(const k in v)if(Object.prototype.hasOwnProperty.call(v,k)&&{})return {fail_fn}(\"Unrecognized key\",[k]);",
                        allowed.join("&&")
                    ));
                }
            }
            let has_optional = fields.iter().any(|f| {
                matches!(
                    f.schema,
                    SchemaIr::Optional { .. } | SchemaIr::ExactOptional { .. }
                )
            });
            if !has_optional {
                let mut literal_entries = Vec::with_capacity(fields.len());
                for (fi, f) in fields.iter().enumerate() {
                    let f_fn = emit_node_fn(
                        &f.schema,
                        prefix,
                        err_sym,
                        fail_fn,
                        err_path,
                        email_re_var,
                        uuid_re_var,
                        st,
                    );
                    let fv = format!("_f{fi}");
                    let read = prop_access("v", &f.key);
                    let key_js = js_str(&f.key);
                    b.push_str(&format!(
                        "const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}"
                    ));
                    literal_entries.push(format!("{}:{fv}", prop_key(&f.key)));
                }
                b.push_str(&format!("return{{{}}};", literal_entries.join(",")));
            } else {
                // R10-5b: Omit absent optional() keys from output object (`"b" in out === false`)!
                b.push_str("const _o={};");
                for (fi, f) in fields.iter().enumerate() {
                    let f_fn = emit_node_fn(
                        &f.schema,
                        prefix,
                        err_sym,
                        fail_fn,
                        err_path,
                        email_re_var,
                        uuid_re_var,
                        st,
                    );
                    let fv = format!("_f{fi}");
                    let read = prop_access("v", &f.key);
                    let key_js = js_str(&f.key);
                    let set_expr = if f.key == "__proto__" {
                        format!(
                            "Object.defineProperty(_o,\"__proto__\",{{value:{fv},enumerable:true,writable:true,configurable:true}})"
                        )
                    } else {
                        format!("{}={fv}", prop_access("_o", &f.key))
                    };
                    if matches!(
                        f.schema,
                        SchemaIr::Optional { .. } | SchemaIr::ExactOptional { .. }
                    ) {
                        b.push_str(&format!(
                            "if(Object.prototype.hasOwnProperty.call(v,{key_js})){{const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}{set_expr};}}"
                        ));
                    } else {
                        b.push_str(&format!(
                            "const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}{set_expr};"
                        ));
                    }
                }
                b.push_str("return _o;");
            }
            b
        }
        SchemaIr::Record { value } => {
            let val_fn = emit_node_fn(
                value,
                prefix,
                err_sym,
                fail_fn,
                err_path,
                email_re_var,
                uuid_re_var,
                st,
            );
            // R10-4b: Skip "__proto__" matching Zod v4 Record (prevents prototype pollution & matches hasOwnProperty)!
            format!(
                "if(typeof v!==\"object\"||v===null||Array.isArray(v))return {fail_fn}(\"Expected object\");const o={{}};for(const k of Object.keys(v)){{if(k===\"__proto__\")continue;const r={val_fn}(v[k]);if(r==={err_sym}){{{err_path}={err_path}?[k,...{err_path}]:[k];return {err_sym}}}o[k]=r}}return o;"
            )
        }
        SchemaIr::Union { options } => {
            let mut b = String::new();
            for (oi, opt) in options.iter().enumerate() {
                let o_fn = emit_node_fn(
                    opt,
                    prefix,
                    err_sym,
                    fail_fn,
                    err_path,
                    email_re_var,
                    uuid_re_var,
                    st,
                );
                b.push_str(&format!(
                    "const _u{oi}={o_fn}(v);if(_u{oi}!=={err_sym})return _u{oi};"
                ));
            }
            b.push_str(&format!("return {fail_fn}(\"Invalid union\");"));
            b
        }
        SchemaIr::Rec { .. } | SchemaIr::RecRef { .. } => {
            format!("return {fail_fn}(\"Unresolved recursive schema\");")
        }
        SchemaIr::Any => "return v;".to_string(),
    };

    st.decls.push_str(&format!("function {fn_name}(v){{{body}}}\n"));
    fn_name
}
