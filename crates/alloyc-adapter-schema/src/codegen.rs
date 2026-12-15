use crate::ir::{MultipleOfMode, ObjectMode, SchemaIr, SpecialLiteral, StringStep};
use alloyc_mir::is_valid_js_ident;
use rustc_hash::{FxHashMap, FxHashSet};

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Audit #11 R11-4: True when an absent object key is accepted and must be omitted
/// from the parsed output object (including `z.string().optional().nullable()`).
fn is_optional_like(schema: &SchemaIr) -> bool {
    match schema {
        SchemaIr::Optional { .. } | SchemaIr::ExactOptional { .. } => true,
        SchemaIr::Nullable { inner } => is_optional_like(inner),
        _ => false,
    }
}

/// Audit #17 P0.9 (`z15`, `v5`): True when a required object field's validator would accept
/// `undefined`, so we MUST explicitly enforce `key in v` (otherwise missing `{}` passes!).
fn schema_can_accept_undefined(schema: &SchemaIr) -> bool {
    match schema {
        SchemaIr::Any | SchemaIr::Undefined => true,
        SchemaIr::Optional { .. } | SchemaIr::ExactOptional { .. } | SchemaIr::Default { .. } => {
            true
        }
        SchemaIr::Nullable { inner }
        | SchemaIr::Readonly { inner }
        | SchemaIr::NonOptional { inner }
        | SchemaIr::CustomCheck { inner, .. }
        | SchemaIr::SuperRefine { inner, .. }
        | SchemaIr::CustomTransform { inner, .. }
        | SchemaIr::NotOneOf { inner, .. }
        | SchemaIr::YupCoerce { inner, .. } => schema_can_accept_undefined(inner),
        SchemaIr::Pipe { input, .. } => schema_can_accept_undefined(input),
        SchemaIr::Union { options, .. } => options.iter().any(schema_can_accept_undefined),
        SchemaIr::Rec { body, .. } => schema_can_accept_undefined(body),
        _ => false,
    }
}

fn type_err_code(vendor: &str, valibot_type: &'static str) -> &'static str {
    if vendor == "valibot" {
        valibot_type
    } else if vendor == "zod" {
        "invalid_type"
    } else {
        "custom"
    }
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

struct RegexBinding {
    var: String,
    pattern: String,
    flags: String,
}

#[derive(Default)]
struct EmitState {
    counter: usize,
    uses_email: bool,
    uses_uuid: bool,
    regexes: Vec<RegexBinding>,
    hoisted_fns: Vec<(String, String)>,
    rec_fns: FxHashMap<usize, String>,
    /// Bottom-up DAG hash-consing cache: identical generated validator bodies share one function
    /// (collapses repeated `z.string()`, `z.string().optional()`, shared sub-schemas like
    /// `descriptorSchema` referenced N times across unions/arrays into a single monomorphic fn).
    body_cache: FxHashMap<String, String>,
    decls: String,
}

struct EmitCtx<'a> {
    prefix: &'a str,
    vendor: &'a str,
    err_sym: &'a str,
    fail_fn: &'a str,
    err_path: &'a str,
    err_issues: &'a str,
    ref_issues: &'a str,
    has_super_refine: bool,
    pre_fn: &'a str,
    collect_all_issues: bool,
    email_re_var: &'a str,
    uuid_re_var: &'a str,
}

/// Shared Valibot issue/path helpers hoisted once per bundle when >= 2 Valibot schemas compile AOT.
pub const VALIBOT_SHARED_HELPERS: &str = "\nfunction __ak_vpath(p){if(!p||!p.length)return undefined;return p.map(k=>({type:typeof k===\"number\"?\"array\":\"object\",origin:\"value\",key:k}))}\nfunction __ak_vfiss(v,a,m,p){if(!a||!a.length)return[{kind:\"validation\",type:\"custom\",input:v,expected:\"valid\",received:typeof v,message:m,path:__ak_vpath(p)}];for(let i=0;i<a.length;i++){a[i].input=v;a[i].received=typeof v;a[i].path=__ak_vpath(a[i].path)}return a}\n";

/// Shared Zod error constructor hoisted once per bundle when >= 2 Zod schemas compile AOT.
/// Uses a lazily-initialized shared prototype extending `Error.prototype` with lazy `message`
/// and `stack` getters and prototype `.flatten()`/`.format()` methods (Audit #17 P5: ~6 ns/op
/// on invalid `safeParse` vs ~1845 ns/op eager `new Error(JSON.stringify(iss))`).
pub const ZOD_SHARED_HELPERS: &str = "\nfunction __ak_zt(v){if(v===null)return\"null\";if(Array.isArray(v))return\"array\";const t=typeof v;if(t===\"number\"&&Number.isNaN(v))return\"NaN\";if(t===\"object\"&&v.constructor&&v.constructor.name&&v.constructor.name!==\"Object\")return v.constructor.name;return t}\nfunction __ak_ZodError(a){if(!__ak_zerr._p)__ak_zerr([]);const e=Object.create(__ak_ZodError.prototype);e.issues=Array.isArray(a)?a:[];return e}\nfunction __ak_zerr(a,m,p){let z=__ak_zerr._p;if(!z){z=Object.create(Error.prototype);Object.defineProperties(z,{constructor:{value:__ak_ZodError,writable:true,configurable:true},name:{value:\"ZodError\",writable:true,configurable:true},message:{get(){return JSON.stringify(this.issues,null,2)},set(v){Object.defineProperty(this,\"message\",{value:v,writable:true,enumerable:true,configurable:true})},enumerable:true,configurable:true},stack:{get(){const s=new Error(this.message).stack;Object.defineProperty(this,\"stack\",{value:s,writable:true,configurable:true});return s},set(v){Object.defineProperty(this,\"stack\",{value:v,writable:true,configurable:true})},configurable:true},toJSON:{value(){return{name:this.name,message:this.message}},writable:true,configurable:true},flatten:{value(mp){const fe=[],fl={},iss=this.issues;for(let i=0;i<iss.length;i++){const x=iss[i],v=mp?mp(x):x.message;if(x.path&&x.path.length){const k=x.path[0];(fl[k]||(fl[k]=[])).push(v)}else fe.push(v)}return{formErrors:fe,fieldErrors:fl}},writable:true,configurable:true},format:{value(mp){const f={_errors:[]},iss=this.issues;for(let i=0;i<iss.length;i++){const x=iss[i],v=mp?mp(x):x.message;let cur=f;const pt=x.path||[];for(let j=0;j<pt.length;j++){const k=pt[j];if(!cur[k])cur[k]={_errors:[]};cur=cur[k]}cur._errors.push(v)}return f},writable:true,configurable:true}});__ak_ZodError.prototype=z;__ak_zerr._p=z}const e=Object.create(z);e.issues=(a&&a.length)?a:[{code:\"custom\",path:p||[],message:m}];return e}\n";

/// Lightweight Zod v4 `prettifyError` helper emitted only when user code invokes `prettifyError`
/// alongside 100% AOT-compiled Zod schemas. Matches Zod v4.4+ formatting character-for-character.
pub const ZOD_PRETTIFY_HELPER: &str = "\nfunction __ak_zpretty(e){const t=[],r=[...(e&&e.issues||[])].sort((n,o)=>(n.path??[]).length-(o.path??[]).length);for(let i=0;i<r.length;i++){const n=r[i];t.push(\"\\u2716 \"+n.message);if(n.path&&n.path.length){const p=[];for(let j=0;j<n.path.length;j++){const raw=n.path[j],k=typeof raw===\"object\"&&raw!==null?raw.key:raw;if(typeof k===\"number\")p.push(\"[\"+k+\"]\");else if(typeof k===\"symbol\")p.push(\"[\"+JSON.stringify(String(k))+\"]\");else if(/[^\\w$]/.test(k))p.push(\"[\"+JSON.stringify(k)+\"]\");else{if(p.length)p.push(\".\");p.push(k)}}t.push(\"  \\u2192 at \"+p.join(\"\"))}}return t.join(\"\\n\")}\n";

/// Emit a zero-eval, monomorphic, V8/JSC-optimized Zod-compatible parser object expression
/// supporting `.parse`, `.safeParse`, `.parseAsync`, `.safeParseAsync`, `.is`, and Standard Schema v1 (`~standard`).
pub fn emit_zod_parser(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "zod", false, false)
}

/// Emit a Zod-compatible parser calling the module-hoisted `__ak_zerr` helper (`ZOD_SHARED_HELPERS`).
pub fn emit_zod_parser_shared(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "zod", false, true)
}

/// Emit a zero-eval compiled validator function for `z.compile(S, opts?)` declaration sites.
pub fn emit_zod_compile_fn(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "zod", true, false)
}

/// Emit a zero-eval Valibot-compatible parser object (with structured `PathItem[]` issues!).
pub fn emit_valibot_parser(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "valibot", false, false)
}

/// Emit a Valibot-compatible parser calling the module-hoisted `__ak_vfiss` helper (`VALIBOT_SHARED_HELPERS`).
pub fn emit_valibot_parser_shared(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "valibot", false, true)
}

/// Emit a zero-eval ArkType v2-compatible callable schema function (`T(v)`, `.assert(v)`, `.allows(v)`, `~standard`).
pub fn emit_arktype_parser(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "arktype", false, false)
}

/// Emit a zero-eval Yup v1-compatible validator object (`validateSync`, `isValidSync`, `validate`, `isValid`, `cast`, `~standard`).
pub fn emit_yup_parser(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "yup", false, false)
}

/// Emit a zero-eval `@alloykit/schema` `CompiledParser` object for `compile(schema)` sites
/// (`parse`, `safeParse` returning `{ ok, value } | { ok: false, path, message }`, `is`, `~standard`).
pub fn emit_alloykit_compiled_parser(ir: &SchemaIr, prefix: &str, vendor: &str) -> String {
    let tag = match vendor {
        "valibot" => "alloykit-valibot",
        "arktype" => "alloykit-arktype",
        "yup" => "alloykit-yup",
        _ => "alloykit-zod",
    };
    emit_parser_core(ir, prefix, tag, false, false)
}

/// Emit a zero-eval `@alloykit/schema` `compileJson(schema)` parser function
/// (`(json: string) => { ok: true, value } | { ok: false, path, message }`).
pub fn emit_json_parser(ir: &SchemaIr, prefix: &str) -> String {
    emit_parser_core(ir, prefix, "alloykit-json", false, false)
}

/// Emit a zero-eval schema-specialized JSON stringifier for `compileStringify(schema)`.
pub fn emit_stringify(ir: &SchemaIr, prefix: &str) -> String {
    let mut counter = 0usize;
    let mut decls = String::new();
    let root_fn = emit_stringify_node(ir, prefix, &mut counter, &mut decls);
    format!("(() => {{\n{decls}return {root_fn};\n}})()")
}

/// Emit a static JSON Schema expression for `z.toJSONSchema(S)` folding.
/// Uses an inline literal for small schemas (<= 2 KB) and hoisted `JSON.parse(...)`
/// for larger schemas (> 2 KB) so every call allocates a fresh mutable object!
pub fn emit_json_schema_expr(json_str: &str) -> String {
    if json_str.len() > 2048 {
        format!("JSON.parse({})", js_str(json_str))
    } else {
        format!("({json_str})")
    }
}

fn emit_stringify_node(
    ir: &SchemaIr,
    prefix: &str,
    counter: &mut usize,
    decls: &mut String,
) -> String {
    let id = *counter;
    *counter += 1;
    let fn_name = format!("{prefix}_s{id}");
    let body = match ir {
        SchemaIr::String { .. } | SchemaIr::Enum { .. } => "return JSON.stringify(v);".to_string(),
        SchemaIr::Number { .. } => {
            "return Number.isFinite(v)?\"\"+v:\"null\";".to_string()
        }
        SchemaIr::Boolean { .. } => "return v?\"true\":\"false\";".to_string(),
        SchemaIr::Null => "return \"null\";".to_string(),
        SchemaIr::Literal { value, special, .. } => {
            let lit = if special.is_some() {
                "null".to_string()
            } else {
                serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
            };
            format!("return {};", js_str(&lit))
        }
        SchemaIr::Nullable { inner } => {
            let inner_fn = emit_stringify_node(inner, prefix, counter, decls);
            format!("return v===null?\"null\":{inner_fn}(v);")
        }
        SchemaIr::Optional { inner }
        | SchemaIr::ExactOptional { inner }
        | SchemaIr::Default { inner, .. }
        | SchemaIr::Prefault { inner, .. }
        | SchemaIr::Catch { inner, .. }
        | SchemaIr::NonOptional { inner }
        | SchemaIr::Readonly { inner } => {
            let inner_fn = emit_stringify_node(inner, prefix, counter, decls);
            format!("return v===undefined?undefined:{inner_fn}(v);")
        }
        SchemaIr::Array { element, .. } => {
            let el_fn = emit_stringify_node(element, prefix, counter, decls);
            format!(
                "let o=\"[\";for(let i=0;i<v.length;i++){{if(i>0)o+=\",\";const s={el_fn}(v[i]);o+=s===undefined?\"null\":s}}return o+\"]\";"
            )
        }
        SchemaIr::Object {
            fields,
            mode: ObjectMode::Strip | ObjectMode::Strict,
            catchall: None,
            ..
        } => {
            let mut b = String::from("let o=\"{\",f=0;");
            for f in fields {
                let f_fn = emit_stringify_node(&f.schema, prefix, counter, decls);
                let read = prop_access("v", &f.key);
                let k_json = js_str(&format!("{}:", js_str(&f.key)));
                if matches!(
                    f.schema,
                    SchemaIr::Optional { .. } | SchemaIr::ExactOptional { .. }
                ) {
                    b.push_str(&format!(
                        "if({read}!==undefined){{const s={f_fn}({read});if(s!==undefined){{if(f)o+=\",\";f=1;o+={k_json}+s}}}}"
                    ));
                } else {
                    b.push_str(&format!(
                        "{{const s={f_fn}({read});if(s!==undefined){{if(f)o+=\",\";f=1;o+={k_json}+s}}}}"
                    ));
                }
            }
            b.push_str("return o+\"}\";");
            b
        }
        _ => "return JSON.stringify(v);".to_string(),
    };
    decls.push_str(&format!("function {fn_name}(v){{{body}}}\n"));
    fn_name
}

fn ir_has_super_refine(ir: &SchemaIr) -> bool {
    match ir {
        SchemaIr::SuperRefine { .. } => true,
        SchemaIr::Optional { inner }
        | SchemaIr::ExactOptional { inner }
        | SchemaIr::Nullable { inner }
        | SchemaIr::NonOptional { inner }
        | SchemaIr::Readonly { inner }
        | SchemaIr::Default { inner, .. }
        | SchemaIr::Prefault { inner, .. }
        | SchemaIr::Catch { inner, .. }
        | SchemaIr::CustomCheck { inner, .. }
        | SchemaIr::CustomTransform { inner, .. }
        | SchemaIr::NotOneOf { inner, .. }
        | SchemaIr::YupCoerce { inner, .. } => ir_has_super_refine(inner),
        SchemaIr::Array { element, .. } => ir_has_super_refine(element),
        SchemaIr::Tuple { items, rest } => {
            items.iter().any(ir_has_super_refine) || rest.as_deref().is_some_and(ir_has_super_refine)
        }
        SchemaIr::Object {
            fields, catchall, ..
        } => {
            fields.iter().any(|f| ir_has_super_refine(&f.schema))
                || catchall.as_deref().is_some_and(ir_has_super_refine)
        }
        SchemaIr::Record { value, key, .. } => {
            ir_has_super_refine(value) || key.as_deref().is_some_and(ir_has_super_refine)
        }
        SchemaIr::Union { options, .. } => options.iter().any(ir_has_super_refine),
        SchemaIr::Intersection { left, right, .. } => {
            ir_has_super_refine(left) || ir_has_super_refine(right)
        }
        SchemaIr::Pipe { input, output } => {
            ir_has_super_refine(input) || ir_has_super_refine(output)
        }
        SchemaIr::Rec { body, .. } => ir_has_super_refine(body),
        _ => false,
    }
}

fn emit_parser_core(
    ir: &SchemaIr,
    prefix: &str,
    vendor: &str,
    return_fn_only: bool,
    shared_helpers: bool,
) -> String {
    let mut st = EmitState::default();
    let err_sym = format!("{prefix}_ERR");
    let err_msg = format!("{prefix}_msg");
    let err_path = format!("{prefix}_path");
    let err_issues = format!("{prefix}_iss");
    let ref_issues = format!("{prefix}_ref");
    let has_super_refine = ir_has_super_refine(ir);
    let fail_fn = format!("{prefix}_fail");
    let pre_fn = format!("{prefix}_pre");
    let email_re_var = format!("{prefix}_EMAIL_RE");
    let uuid_re_var = format!("{prefix}_UUID_RE");
    // Audit #17 P0.9 (`z6`, `z7`, `v3`): collect all issues for BOTH Valibot AND Zod!
    let collect_all_issues = vendor == "valibot" || vendor == "zod";

    let ectx = EmitCtx {
        prefix,
        vendor,
        err_sym: &err_sym,
        fail_fn: &fail_fn,
        err_path: &err_path,
        err_issues: &err_issues,
        ref_issues: &ref_issues,
        has_super_refine,
        pre_fn: &pre_fn,
        collect_all_issues,
        email_re_var: &email_re_var,
        uuid_re_var: &uuid_re_var,
    };

    let root_fn = emit_node_fn(ir, &ectx, &mut st);
    let yup_cast_fn = if vendor == "yup" {
        Some(emit_yup_cast_fn(ir, &ectx, &mut st))
    } else {
        None
    };

    let mut out = String::new();
    out.push_str("(() => {\n");
    if collect_all_issues {
        if has_super_refine {
            out.push_str(&format!(
                "const {err_sym}=Symbol();let {err_msg}=\"\",{err_path}=null,{err_issues}=null,{ref_issues}=null;\n"
            ));
        } else {
            out.push_str(&format!(
                "const {err_sym}=Symbol();let {err_msg}=\"\",{err_path}=null,{err_issues}=null;\n"
            ));
        }
        if vendor == "valibot" {
            out.push_str(&format!(
                "function {fail_fn}(m,p,c){{const cp=p?p.slice():[];if(!{err_issues}){{{err_msg}=m;{err_path}=cp.length?cp:null;{err_issues}=[]}}{err_issues}.push({{kind:\"validation\",type:c||\"custom\",input:undefined,expected:\"valid\",received:\"unknown\",message:m,path:cp}});return {err_sym}}}\n"
            ));
        } else {
            let zt_fn = if shared_helpers {
                "__ak_zt"
            } else {
                out.push_str(
                    "function _zType(v){if(v===null)return\"null\";if(Array.isArray(v))return\"array\";const t=typeof v;if(t===\"number\"&&Number.isNaN(v))return\"NaN\";if(t===\"object\"&&v.constructor&&v.constructor.name&&v.constructor.name!==\"Object\")return v.constructor.name;return t}\n",
                );
                "_zType"
            };
            out.push_str(&format!(
                "function {fail_fn}(m,p,c,exp,val){{const cp=p?p.slice():[];const msg=(exp&&!m)?(\"Invalid input: expected \"+exp+\", received \"+{zt_fn}(val)):m;if(!{err_issues}){{{err_msg}=msg;{err_path}=cp.length?cp:null;{err_issues}=[]}}{err_issues}.push(exp?{{expected:exp,code:c||\"invalid_type\",path:cp,message:msg}}:{{code:c||\"custom\",path:cp,message:msg}});return {err_sym}}}\n"
            ));
        }
        out.push_str(&format!(
            "function {pre_fn}(i0,k){{if({err_issues}){{for(let j=i0;j<{err_issues}.length;j++){err_issues}[j].path.unshift(k);{err_path}={err_issues}[0].path}}}}\n"
        ));
    } else {
        out.push_str(&format!(
            "const {err_sym}=Symbol();let {err_msg}=\"\",{err_path}=null;\n"
        ));
        out.push_str(&format!(
            "function {fail_fn}(m,p){{{err_msg}=m;{err_path}=p||null;return {err_sym}}}\n"
        ));
    }
    if st.uses_email {
        // Audit #17 P0.9 (`z9`, `v8`): exact vendor email regexes matching Zod 4.6.7 & Valibot 1.6.0.
        if vendor == "valibot" {
            out.push_str(&format!(
                "const {email_re_var}=/^[\\w+-]+(?:\\.[\\w+-]+)*@[\\da-zA-Z]+(?:[.-][\\da-zA-Z]+)*\\.[a-zA-Z]{{2,}}$/u;\n"
            ));
        } else {
            out.push_str(&format!(
                "const {email_re_var}=/^(?:[A-Za-z0-9_'+\\-]+\\.)*[A-Za-z0-9_'+\\-]*[A-Za-z0-9_+-]@(?:[A-Za-z0-9][A-Za-z0-9\\-]*\\.)+[A-Za-z]{{2,}}$/;\n"
            ));
        }
    }
    if st.uses_uuid {
        // Exact RFC 9562/4122 + nil + max UUID pattern matching Zod v4 & Valibot v1.
        out.push_str(&format!(
            "const {uuid_re_var}=/^([0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-[1-8][0-9a-fA-F]{{3}}-[89abAB][0-9a-fA-F]{{3}}-[0-9a-fA-F]{{12}}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$/;\n"
        ));
    }
    for rb in &st.regexes {
        if rb.flags.is_empty() {
            out.push_str(&format!(
                "const {}=new RegExp({});\n",
                rb.var,
                js_str(&rb.pattern)
            ));
        } else {
            out.push_str(&format!(
                "const {}=new RegExp({},{});\n",
                rb.var,
                js_str(&rb.pattern),
                js_str(&rb.flags)
            ));
        }
    }
    for (fvar, fsrc) in &st.hoisted_fns {
        out.push_str(&format!("const {fvar}=({fsrc});\n"));
    }
    out.push_str(&st.decls);

    if return_fn_only {
        out.push_str(&format!(
            "return function(v){{const r={root_fn}(v);if(r==={err_sym})throw new Error({err_msg});return r}};\n}})()"
        ));
        return out;
    }

    if vendor == "alloykit-json" {
        out.push_str(
            "function _fmtPath(p){if(!p||!p.length)return \"$\";let s=\"$\";for(let i=0;i<p.length;i++){const k=p[i];s+=typeof k===\"number\"?\"[\"+k+\"]\":\".\"+k}return s}\n",
        );
        out.push_str(&format!(
            "return function(s){{let v;try{{v=JSON.parse(s)}}catch(e){{return{{ok:false,path:\"$\",message:e&&e.message?e.message:\"Invalid JSON\"}}}}const r={root_fn}(v);return r==={err_sym}?{{ok:false,path:_fmtPath({err_path}),message:{err_msg}}}:{{ok:true,value:r}}}};\n}})()"
        ));
    } else if let Some(std_vendor) = vendor.strip_prefix("alloykit-") {
        out.push_str(
            "function _fmtPath(p){if(!p||!p.length)return \"$\";let s=\"$\";for(let i=0;i<p.length;i++){const k=p[i];s+=typeof k===\"number\"?\"[\"+k+\"]\":\".\"+k}return s}\n",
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
    } else if vendor == "arktype" {
        out.push_str(
            "function _mkArkErr(m,p){const e=[{message:m,path:p||[]}];e.summary=m;e.count=1;e.throw=function(){throw new Error(m)};return e}\n",
        );
        out.push_str(&format!(
            "function _ark(v){{const r={root_fn}(v);return r==={err_sym}?_mkArkErr({err_msg},{err_path}):r}}\n"
        ));
        out.push_str(&format!(
            "_ark.assert=function(v){{const r={root_fn}(v);if(r==={err_sym})throw new Error({err_msg});return r}};\n"
        ));
        out.push_str(&format!(
            "_ark.allows=function(v){{return {root_fn}(v)!=={err_sym}}};\n"
        ));
        out.push_str(&format!(
            "_ark[\"~standard\"]={{version:1,vendor:\"arktype\",validate(v){{const r={root_fn}(v);return r==={err_sym}?{{issues:[{{message:{err_msg},path:({err_path}&&{err_path}.length)?{err_path}:undefined}}]}}:{{value:r}}}}}};\nreturn _ark;\n}})()"
        ));
    } else if vendor == "yup" {
        let cast_fn = yup_cast_fn.as_deref().unwrap_or(root_fn.as_str());
        out.push_str(&format!(
            "function _mkYupErr(){{const e=new Error({err_msg});e.errors=[{err_msg}];e.path=({err_path}&&{err_path}.length)?{err_path}.join(\".\"):\"\";return e}}\n"
        ));
        out.push_str(&format!(
            "function _vs(v){{const r={root_fn}(v);if(r==={err_sym})throw _mkYupErr();return r}}\n"
        ));
        out.push_str(&format!(
            "return{{\n  validateSync:_vs,\n  isValidSync(v){{return {root_fn}(v)!=={err_sym}}},\n  validate(v){{try{{return Promise.resolve(_vs(v))}}catch(e){{return Promise.reject(e)}}}},\n  isValid(v){{return Promise.resolve({root_fn}(v)!=={err_sym})}},\n  cast(v){{return {cast_fn}(v)}},\n  \"~standard\":{{version:1,vendor:\"yup\",validate(v){{const r={root_fn}(v);return r==={err_sym}?{{issues:[{{message:{err_msg},path:({err_path}&&{err_path}.length)?{err_path}:undefined}}]}}:{{value:r}}}}}}\n}};\n}})()"
        ));
    } else if vendor == "valibot" {
        let fin_call = if shared_helpers {
            format!("__ak_vfiss(v,{err_issues},{err_msg},{err_path})")
        } else {
            out.push_str(
                "function _mkVPath(p){if(!p||!p.length)return undefined;return p.map(k=>({type:typeof k===\"number\"?\"array\":\"object\",origin:\"value\",key:k}))}\n",
            );
            out.push_str(&format!(
                "function _finVIss(v){{const a={err_issues};if(!a||!a.length)return[{{kind:\"validation\",type:\"custom\",input:v,expected:\"valid\",received:typeof v,message:{err_msg},path:_mkVPath({err_path})}}];for(let i=0;i<a.length;i++){{a[i].input=v;a[i].received=typeof v;a[i].path=_mkVPath(a[i].path)}}return a}}\n"
            ));
            "_finVIss(v)".to_string()
        };
        let fin_run_call = if shared_helpers {
            format!("__ak_vfiss(d.value,{err_issues},{err_msg},{err_path})")
        } else {
            "_finVIss(d.value)".to_string()
        };
        out.push_str(&format!(
            "function _sp(v){{{err_issues}=null;const r={root_fn}(v);if(r==={err_sym})return{{typed:false,success:false,output:v,issues:{fin_call}}};return{{typed:true,success:true,output:r,issues:undefined}}}}\n"
        ));
        out.push_str(&format!(
            "function _p(v){{{err_issues}=null;const r={root_fn}(v);if(r==={err_sym})throw new Error({err_msg});return r}}\n"
        ));
        out.push_str(&format!(
            "return{{\n  parse:_p,\n  safeParse:_sp,\n  parseAsync(v){{try{{return Promise.resolve(_p(v))}}catch(e){{return Promise.reject(e)}}}},\n  safeParseAsync(v){{return Promise.resolve(_sp(v))}},\n  is(v){{{err_issues}=null;return {root_fn}(v)!=={err_sym}}},\n  \"~run\"(d){{{err_issues}=null;const r={root_fn}(d.value);if(r==={err_sym}){{d.typed=false;d.issues={fin_run_call};return d}}d.typed=true;d.value=r;return d}},\n  \"~standard\":{{version:1,vendor:\"valibot\",validate(v){{{err_issues}=null;const r={root_fn}(v);if(r==={err_sym}){{const a={err_issues};return{{issues:(a&&a.length)?a.map(x=>({{message:x.message,path:(x.path&&x.path.length)?x.path:undefined}})):[{{message:{err_msg},path:({err_path}&&{err_path}.length)?{err_path}:undefined}}]}}}}return{{value:r}}}}}}\n}};\n}})()"
        ));
    } else {
        let mk_err_call = if shared_helpers {
            format!("__ak_zerr({err_issues},{err_msg},{err_path})")
        } else {
            out.push_str(&format!(
                "function _mkErr(){{let z=_mkErr._p;if(!z){{z=Object.create(Error.prototype);Object.defineProperties(z,{{name:{{value:\"ZodError\",writable:true,configurable:true}},message:{{get(){{return JSON.stringify(this.issues,null,2)}},set(v){{Object.defineProperty(this,\"message\",{{value:v,writable:true,enumerable:true,configurable:true}})}},enumerable:true,configurable:true}},stack:{{get(){{const s=new Error(this.message).stack;Object.defineProperty(this,\"stack\",{{value:s,writable:true,configurable:true}});return s}},set(v){{Object.defineProperty(this,\"stack\",{{value:v,writable:true,configurable:true}})}},configurable:true}},toJSON:{{value(){{return{{name:this.name,message:this.message}}}},writable:true,configurable:true}},flatten:{{value(mp){{const fe=[],fl={{}},iss=this.issues;for(let i=0;i<iss.length;i++){{const x=iss[i],v=mp?mp(x):x.message;if(x.path&&x.path.length){{const k=x.path[0];(fl[k]||(fl[k]=[])).push(v)}}else fe.push(v)}}return{{formErrors:fe,fieldErrors:fl}}}},writable:true,configurable:true}},format:{{value(mp){{const f={{_errors:[]}},iss=this.issues;for(let i=0;i<iss.length;i++){{const x=iss[i],v=mp?mp(x):x.message;let cur=f;const pt=x.path||[];for(let j=0;j<pt.length;j++){{const k=pt[j];if(!cur[k])cur[k]={{_errors:[]}};cur=cur[k]}}cur._errors.push(v)}}return f}},writable:true,configurable:true}}}});_mkErr._p=z}}const e=Object.create(z);e.issues=({err_issues}&&{err_issues}.length)?{err_issues}:[{{code:\"custom\",path:{err_path}||[],message:{err_msg}}}];return e}}\n"
            ));
            "_mkErr()".to_string()
        };
        let reset_ref = if has_super_refine {
            format!("{ref_issues}=null;")
        } else {
            String::new()
        };
        out.push_str(&format!(
            "function _p(v){{{err_issues}=null;{reset_ref}const r={root_fn}(v);if(r==={err_sym})throw {mk_err_call};return r}}\n"
        ));
        out.push_str(&format!(
            "function _sp(v){{{err_issues}=null;{reset_ref}const r={root_fn}(v);return r==={err_sym}?{{success:false,error:{mk_err_call}}}:{{success:true,data:r}}}}\n"
        ));
        out.push_str(&format!(
            "return{{\n  parse:_p,\n  safeParse:_sp,\n  parseAsync(v){{try{{return Promise.resolve(_p(v))}}catch(e){{return Promise.reject(e)}}}},\n  safeParseAsync(v){{return Promise.resolve(_sp(v))}},\n  is(v){{{err_issues}=null;{reset_ref}return {root_fn}(v)!=={err_sym}}},\n  \"~standard\":{{version:1,vendor:\"zod\",validate(v){{{err_issues}=null;{reset_ref}const r={root_fn}(v);if(r==={err_sym}){{const a={err_issues};return{{issues:(a&&a.length)?a.map(x=>x.expected?{{expected:x.expected,code:x.code,path:(x.path&&x.path.length)?x.path:undefined,message:x.message}}:{{code:x.code,path:(x.path&&x.path.length)?x.path:undefined,message:x.message}}):[{{message:{err_msg},path:({err_path}&&{err_path}.length)?{err_path}:undefined}}]}}}}return{{value:r}}}}}}\n}};\n}})()"
        ));
    }
    out
}

fn emit_string_steps(
    steps: &[StringStep],
    ectx: &EmitCtx<'_>,
    st: &mut EmitState,
    b: &mut String,
) {
    let fail_fn = ectx.fail_fn;
    for step in steps {
        match step {
            StringStep::Trim => b.push_str("v=v.trim();"),
            StringStep::TrimStart => b.push_str("v=v.trimStart();"),
            StringStep::TrimEnd => b.push_str("v=v.trimEnd();"),
            StringStep::ToLower => b.push_str("v=v.toLowerCase();"),
            StringStep::ToUpper => b.push_str("v=v.toUpperCase();"),
            StringStep::Min { n, msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Too small"));
                if ectx.vendor == "zod" && *n > 0 {
                    // Audit #17 C13: Zod 4.6+ measures Unicode code points (fast-path: UTF-16 < n always fails,
                    // UTF-16 >= 2*n always passes, surrogate-pair count only in [n, 2*n)!).
                    let n2 = n.saturating_mul(2);
                    b.push_str(&format!(
                        "if(v.length<{n}||(v.length<{n2}&&[...v].length<{n}))return {fail_fn}({m});"
                    ));
                } else {
                    b.push_str(&format!("if(v.length<{n})return {fail_fn}({m});"));
                }
            }
            StringStep::Max { n, msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Too big"));
                if ectx.vendor == "zod" {
                    // Fast-path: UTF-16 <= n guarantees codePointLength <= n!
                    b.push_str(&format!(
                        "if(v.length>{n}&&[...v].length>{n})return {fail_fn}({m});"
                    ));
                } else {
                    b.push_str(&format!("if(v.length>{n})return {fail_fn}({m});"));
                }
            }
            StringStep::Length { n, msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Invalid length"));
                if ectx.vendor == "zod" {
                    let n2 = n.saturating_mul(2);
                    b.push_str(&format!(
                        "if(v.length<{n}||v.length>{n2}||[...v].length!=={n})return {fail_fn}({m});"
                    ));
                } else {
                    b.push_str(&format!("if(v.length!=={n})return {fail_fn}({m});"));
                }
            }
            StringStep::StartsWith { prefix, msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Invalid string"));
                b.push_str(&format!(
                    "if(!v.startsWith({}))return {fail_fn}({m});",
                    js_str(prefix)
                ));
            }
            StringStep::EndsWith { suffix, msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Invalid string"));
                b.push_str(&format!(
                    "if(!v.endsWith({}))return {fail_fn}({m});",
                    js_str(suffix)
                ));
            }
            StringStep::Includes { needle, msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Invalid string"));
                b.push_str(&format!(
                    "if(!v.includes({}))return {fail_fn}({m});",
                    js_str(needle)
                ));
            }
            StringStep::Email { msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Invalid email"));
                st.uses_email = true;
                b.push_str(&format!(
                    "if(!{}.test(v))return {fail_fn}({m});",
                    ectx.email_re_var
                ));
            }
            StringStep::Uuid { msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Invalid uuid"));
                st.uses_uuid = true;
                b.push_str(&format!(
                    "if(!{}.test(v))return {fail_fn}({m});",
                    ectx.uuid_re_var
                ));
            }
            StringStep::Url { msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Invalid url"));
                b.push_str(&format!(
                    "try{{new URL(v)}}catch(_){{return {fail_fn}({m})}}"
                ));
            }
            StringStep::Regex { pattern, flags, msg } => {
                let m = js_str(msg.as_deref().unwrap_or("Invalid string"));
                let ridx = st.regexes.len();
                let rvar = format!("{}_RE{ridx}", ectx.prefix);
                let has_stateful_flag = flags.contains('g') || flags.contains('y');
                st.regexes.push(RegexBinding {
                    var: rvar.clone(),
                    pattern: pattern.clone(),
                    flags: flags.clone(),
                });
                if has_stateful_flag {
                    b.push_str(&format!("{rvar}.lastIndex=0;"));
                }
                b.push_str(&format!(
                    "if(!{rvar}.test(v))return {fail_fn}({m});"
                ));
            }
        }
    }
}

fn try_extract_disc_literal<'a>(opt: &'a SchemaIr, disc_key: &str) -> Option<&'a serde_json::Value> {
    let SchemaIr::Object { fields, .. } = opt else {
        return None;
    };
    for f in fields {
        if f.key == disc_key
            && let SchemaIr::Literal {
                value,
                special: None,
                ..
            } = &f.schema
        {
            return Some(value);
        }
    }
    None
}

struct ObjectEmitSpec<'a> {
    fields: &'a [crate::ir::ObjectFieldIr],
    strict: bool,
    mode: ObjectMode,
    catchall: Option<&'a SchemaIr>,
    skip_strict_check: bool,
    preserve_descriptors: bool,
}

fn emit_object_body(spec: ObjectEmitSpec<'_>, ectx: &EmitCtx<'_>, st: &mut EmitState) -> String {
    let ObjectEmitSpec {
        fields,
        strict,
        mode,
        catchall,
        skip_strict_check,
        preserve_descriptors,
    } = spec;
    let err_sym = ectx.err_sym;
    let fail_fn = ectx.fail_fn;
    let err_path = ectx.err_path;
    let effective_mode = if strict && mode != ObjectMode::ArkStrictV3 {
        ObjectMode::Strict
    } else {
        mode
    };

    let obj_err_code = type_err_code(ectx.vendor, "object");
    // Audit #17 P0.9 (`v4`): Valibot `v.object` / `v.strictObject` / `v.looseObject` accept
    // Arrays (checking only `typeof v === "object" && v !== null`), whereas Zod/ArkType/Yup reject Arrays!
    let mut b = if ectx.vendor == "valibot" {
        format!(
            "if(typeof v!==\"object\"||v===null)return {fail_fn}(\"Expected object\",null,\"{obj_err_code}\");"
        )
    } else if ectx.vendor == "zod" {
        format!(
            "if(typeof v!==\"object\"||v===null||Array.isArray(v))return {fail_fn}(null,null,\"{obj_err_code}\",\"object\",v);"
        )
    } else {
        format!(
            "if(typeof v!==\"object\"||v===null||Array.isArray(v))return {fail_fn}(\"Expected object\",null,\"{obj_err_code}\");"
        )
    };

    if preserve_descriptors {
        if matches!(effective_mode, ObjectMode::Strict | ObjectMode::ArkStrictV3) && !skip_strict_check {
            let allowed: Vec<String> = fields
                .iter()
                .map(|f| format!("k!=={}", js_str(&f.key)))
                .collect();
            if allowed.is_empty() {
                b.push_str(&format!(
                    "for(const k of Object.getOwnPropertyNames(v))return {fail_fn}(\"Unrecognized key\",[k]);"
                ));
            } else {
                b.push_str(&format!(
                    "for(const k of Object.getOwnPropertyNames(v))if({})return {fail_fn}(\"Unrecognized key\",[k]);",
                    allowed.join("&&")
                ));
            }
        }
        if matches!(effective_mode, ObjectMode::ArkStrictV3 | ObjectMode::ArkPassthroughV3) {
            b.push_str("let _m=0;");
            for (fi, f) in fields.iter().enumerate() {
                let f_fn = emit_node_fn(&f.schema, ectx, st);
                let fv = format!("_f{fi}");
                let hv = format!("_h{fi}");
                let read = prop_access("v", &f.key);
                let key_js = js_str(&f.key);
                if is_optional_like(&f.schema) {
                    b.push_str(&format!(
                        "const {hv}=Object.prototype.hasOwnProperty.call(v,{key_js});let {fv};if({hv}){{const _r={read};{fv}={f_fn}(_r);if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if({fv}!==_r)_m=1}}"
                    ));
                } else if matches!(f.schema, SchemaIr::Default { .. }) {
                    b.push_str(&format!(
                        "const {hv}=Object.prototype.hasOwnProperty.call(v,{key_js});const _r{fi}={hv}?{read}:undefined;const {fv}={f_fn}(_r{fi});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if(!{hv}||{fv}!==_r{fi})_m=1;"
                    ));
                } else {
                    b.push_str(&format!(
                        "const _r{fi}={read};const {fv}={f_fn}(_r{fi});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if({fv}!==_r{fi})_m=1;"
                    ));
                }
            }
            b.push_str("if(!_m)return v;const _o=Object.create(Object.getPrototypeOf(v));");
            if effective_mode == ObjectMode::ArkStrictV3 {
                b.push_str(
                    "for(const _k of Object.getOwnPropertySymbols(v))if(Object.prototype.propertyIsEnumerable.call(v,_k))Object.defineProperty(_o,_k,{value:v[_k],enumerable:true,writable:true,configurable:true});",
                );
            } else {
                let known: Vec<String> = fields
                    .iter()
                    .map(|f| format!("_k!=={}", js_str(&f.key)))
                    .collect();
                let skip_known = if known.is_empty() {
                    String::new()
                } else {
                    format!("&&({})", known.join("&&"))
                };
                b.push_str(&format!(
                    "for(const _k of Reflect.ownKeys(v))if(Object.prototype.propertyIsEnumerable.call(v,_k){skip_known})Object.defineProperty(_o,_k,{{value:v[_k],enumerable:true,writable:true,configurable:true}});"
                ));
            }
            for (fi, f) in fields.iter().enumerate() {
                let fv = format!("_f{fi}");
                let hv = format!("_h{fi}");
                let key_js = js_str(&f.key);
                if is_optional_like(&f.schema) {
                    b.push_str(&format!(
                        "if({hv})Object.defineProperty(_o,{key_js},{{value:{fv},enumerable:true,writable:true,configurable:true}});"
                    ));
                } else {
                    b.push_str(&format!(
                        "Object.defineProperty(_o,{key_js},{{value:{fv},enumerable:true,writable:true,configurable:true}});"
                    ));
                }
            }
            b.push_str("return _o;");
            return b;
        }
        if matches!(
            effective_mode,
            ObjectMode::Strict | ObjectMode::Passthrough
        ) {
            b.push_str("let _m=0;");
            for (fi, f) in fields.iter().enumerate() {
                let f_fn = emit_node_fn(&f.schema, ectx, st);
                let fv = format!("_f{fi}");
                let hv = format!("_h{fi}");
                let read = prop_access("v", &f.key);
                let key_js = js_str(&f.key);
                if is_optional_like(&f.schema) {
                    b.push_str(&format!(
                        "const {hv}=Object.prototype.hasOwnProperty.call(v,{key_js});let {fv};if({hv}){{const _r={read};{fv}={f_fn}(_r);if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if({fv}!==_r)_m=1}}"
                    ));
                } else if matches!(f.schema, SchemaIr::Default { .. }) {
                    b.push_str(&format!(
                        "const {hv}=Object.prototype.hasOwnProperty.call(v,{key_js});const _r{fi}={hv}?{read}:undefined;const {fv}={f_fn}(_r{fi});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if(!{hv}||{fv}!==_r{fi})_m=1;"
                    ));
                } else {
                    b.push_str(&format!(
                        "const _r{fi}={read};const {fv}={f_fn}(_r{fi});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if({fv}!==_r{fi})_m=1;"
                    ));
                }
            }
            b.push_str(
                "if(!_m)return v;const _o=Object.create(Object.getPrototypeOf(v));for(const _k of Reflect.ownKeys(v)){const _d=Object.getOwnPropertyDescriptor(v,_k);if(_d)Object.defineProperty(_o,_k,_d)}",
            );
            for (fi, f) in fields.iter().enumerate() {
                let fv = format!("_f{fi}");
                let hv = format!("_h{fi}");
                let key_js = js_str(&f.key);
                let define_stmt = format!(
                    "{{const _d=Object.getOwnPropertyDescriptor(_o,{key_js});Object.defineProperty(_o,{key_js},{{value:{fv},enumerable:_d?_d.enumerable:true,writable:_d?_d.writable:true,configurable:_d?_d.configurable:true}})}}"
                );
                if is_optional_like(&f.schema) {
                    b.push_str(&format!("if({hv}){define_stmt}"));
                } else {
                    b.push_str(&define_stmt);
                }
            }
            b.push_str("return _o;");
            return b;
        }
        if effective_mode == ObjectMode::ArkDeleteV3 {
            b.push_str("const _o=Object.create(Object.getPrototypeOf(v));");
            for f in fields {
                let key_js = js_str(&f.key);
                let read = prop_access("v", &f.key);
                b.push_str(&format!(
                    "if(Object.prototype.hasOwnProperty.call(v,{key_js}))Object.defineProperty(_o,{key_js},{{value:{read},enumerable:true,writable:true,configurable:true}});"
                ));
            }
        } else {
            b.push_str(
                "const _o=Object.create(Object.getPrototypeOf(v));for(const _k of Reflect.ownKeys(v)){",
            );
            if effective_mode == ObjectMode::ArkDelete {
                let allowed: Vec<String> = fields
                    .iter()
                    .map(|f| format!("_k!=={}", js_str(&f.key)))
                    .collect();
                if allowed.is_empty() {
                    b.push_str("if(typeof _k===\"string\")continue;");
                } else {
                    b.push_str(&format!(
                        "if(typeof _k===\"string\"&&{})continue;",
                        allowed.join("&&")
                    ));
                }
            }
            b.push_str(
                "const _d=Object.getOwnPropertyDescriptor(v,_k);if(_d)Object.defineProperty(_o,_k,_d)}",
            );
        }
        for (fi, f) in fields.iter().enumerate() {
            let f_fn = emit_node_fn(&f.schema, ectx, st);
            let fv = format!("_f{fi}");
            let read = prop_access("v", &f.key);
            let key_js = js_str(&f.key);
            let define_stmt = format!(
                "{{const _d=Object.getOwnPropertyDescriptor(_o,{key_js});Object.defineProperty(_o,{key_js},{{value:{fv},enumerable:_d?_d.enumerable:true,writable:_d?_d.writable:true,configurable:_d?_d.configurable:true}})}}"
            );
            if is_optional_like(&f.schema) {
                b.push_str(&format!(
                    "if(Object.prototype.hasOwnProperty.call(v,{key_js})){{const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if({fv}!=={read}){define_stmt}}}"
                ));
            } else if matches!(f.schema, SchemaIr::Default { .. }) {
                b.push_str(&format!(
                    "const _h{fi}=Object.prototype.hasOwnProperty.call(v,{key_js});const {fv}={f_fn}(_h{fi}?{read}:undefined);if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if(!_h{fi}||{fv}!=={read}){define_stmt}"
                ));
            } else {
                b.push_str(&format!(
                    "const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}if({fv}!=={read}){define_stmt}"
                ));
            }
        }
        b.push_str("return _o;");
        return b;
    }

    if effective_mode == ObjectMode::Strict && !skip_strict_check {
        let allowed: Vec<String> = fields
            .iter()
            .map(|f| format!("k!=={}", js_str(&f.key)))
            .collect();
        // Audit #17 P0.9 (`z17`): BOTH Zod `z.strictObject` and Valibot `v.strictObject` reject
        // inherited enumerable keys (`for (const k in v)` without `hasOwnProperty` filtering)!
        if allowed.is_empty() {
            b.push_str(&format!(
                "for(const k in v)return {fail_fn}(\"Unrecognized key\",[k],\"unrecognized_keys\");"
            ));
        } else {
            b.push_str(&format!(
                "for(const k in v)if({})return {fail_fn}(\"Unrecognized key\",[k],\"unrecognized_keys\");",
                allowed.join("&&")
            ));
        }
    }

    let has_optional = fields.iter().any(|f| is_optional_like(&f.schema));
    let has_proto_key = fields.iter().any(|f| f.key == "__proto__");
    let needs_dynamic_out =
        has_optional || has_proto_key || effective_mode == ObjectMode::Passthrough || catchall.is_some();

    let err_issues = ectx.err_issues;
    let pre_fn = ectx.pre_fn;
    let collect_all = ectx.collect_all_issues;

    if !needs_dynamic_out {
        if collect_all {
            b.push_str("let _ok=1;");
        }
        let mut literal_entries = Vec::with_capacity(fields.len());
        for (fi, f) in fields.iter().enumerate() {
            let f_fn = emit_node_fn(&f.schema, ectx, st);
            let fv = format!("_f{fi}");
            let read = prop_access("v", &f.key);
            let key_js = js_str(&f.key);
            let needs_key_in_check = !matches!(f.schema, SchemaIr::Default { .. })
                && schema_can_accept_undefined(&f.schema);
            if collect_all {
                if needs_key_in_check {
                    b.push_str(&format!(
                        "let {fv};if(!({key_js} in v)){{_ok=0;{fail_fn}(\"Required\",[{key_js}],\"{obj_err_code}\")}}else{{const _i{fi}={err_issues}?{err_issues}.length:0;{fv}={f_fn}({read});if({fv}==={err_sym}){{_ok=0;{pre_fn}(_i{fi},{key_js})}}}}"
                    ));
                } else {
                    b.push_str(&format!(
                        "const _i{fi}={err_issues}?{err_issues}.length:0;const {fv}={f_fn}({read});if({fv}==={err_sym}){{_ok=0;{pre_fn}(_i{fi},{key_js})}}"
                    ));
                }
            } else if needs_key_in_check {
                b.push_str(&format!(
                    "if(!({key_js} in v))return {fail_fn}(\"Required\",[{key_js}],\"{obj_err_code}\");const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}"
                ));
            } else {
                b.push_str(&format!(
                    "const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}"
                ));
            }
            literal_entries.push(format!("{}:{fv}", prop_key(&f.key)));
        }
        if collect_all {
            b.push_str(&format!("if(!_ok)return {err_sym};"));
        }
        b.push_str(&format!("return{{{}}};", literal_entries.join(",")));
    } else {
        if collect_all {
            b.push_str("let _ok=1;");
        }
        b.push_str("const _o={};");
        for (fi, f) in fields.iter().enumerate() {
            let f_fn = emit_node_fn(&f.schema, ectx, st);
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
            let needs_key_in_check = !is_optional_like(&f.schema)
                && !matches!(f.schema, SchemaIr::Default { .. })
                && schema_can_accept_undefined(&f.schema);
            if is_optional_like(&f.schema) {
                // Audit #17 P0.9 (`z8`): BOTH Zod and Valibot check `key in v` (preserving
                // inherited properties like `Object.create({ x: "a" })`!), NOT `hasOwnProperty`!
                if collect_all {
                    b.push_str(&format!(
                        "if({key_js} in v){{const _i{fi}={err_issues}?{err_issues}.length:0;const {fv}={f_fn}({read});if({fv}==={err_sym}){{_ok=0;{pre_fn}(_i{fi},{key_js})}}else{{{set_expr}}}}}"
                    ));
                } else {
                    b.push_str(&format!(
                        "if({key_js} in v){{const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}{set_expr};}}"
                    ));
                }
            } else if collect_all {
                if needs_key_in_check {
                    b.push_str(&format!(
                        "if(!({key_js} in v)){{_ok=0;{fail_fn}(\"Required\",[{key_js}],\"{obj_err_code}\")}}else{{const _i{fi}={err_issues}?{err_issues}.length:0;const {fv}={f_fn}({read});if({fv}==={err_sym}){{_ok=0;{pre_fn}(_i{fi},{key_js})}}else{{{set_expr}}}}}"
                    ));
                } else {
                    b.push_str(&format!(
                        "const _i{fi}={err_issues}?{err_issues}.length:0;const {fv}={f_fn}({read});if({fv}==={err_sym}){{_ok=0;{pre_fn}(_i{fi},{key_js})}}else{{{set_expr}}}"
                    ));
                }
            } else if needs_key_in_check {
                b.push_str(&format!(
                    "if(!({key_js} in v))return {fail_fn}(\"Required\",[{key_js}],\"{obj_err_code}\");const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}{set_expr};"
                ));
            } else {
                b.push_str(&format!(
                    "const {fv}={f_fn}({read});if({fv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}{set_expr};"
                ));
            }
        }
        if effective_mode == ObjectMode::Passthrough || catchall.is_some() {
            let known_guard: Vec<String> = fields
                .iter()
                .map(|f| format!("k!=={}", js_str(&f.key)))
                .collect();
            let guard = if known_guard.is_empty() {
                "k!==\"__proto__\"".to_string()
            } else {
                format!("k!==\"__proto__\"&&{}", known_guard.join("&&"))
            };
            if let Some(ca) = catchall {
                let ca_fn = emit_node_fn(ca, ectx, st);
                if collect_all {
                    b.push_str(&format!(
                        "for(const k of Object.keys(v))if({guard}){{const _ic={err_issues}?{err_issues}.length:0;const _ca={ca_fn}(v[k]);if(_ca==={err_sym}){{_ok=0;{pre_fn}(_ic,k)}}else _o[k]=_ca}}"
                    ));
                } else {
                    b.push_str(&format!(
                        "for(const k of Object.keys(v))if({guard}){{const _ca={ca_fn}(v[k]);if(_ca==={err_sym}){{{err_path}={err_path}?[k,...{err_path}]:[k];return {err_sym}}}_o[k]=_ca}}"
                    ));
                }
            } else {
                b.push_str(&format!(
                    "for(const k of Object.keys(v))if({guard})_o[k]=v[k];"
                ));
            }
        }
        if collect_all {
            b.push_str(&format!("if(!_ok)return {err_sym};"));
        }
        b.push_str("return _o;");
    }
    b
}

fn emit_node_fn(ir: &SchemaIr, ectx: &EmitCtx<'_>, st: &mut EmitState) -> String {
    if let SchemaIr::RecRef { id } = ir
        && let Some(existing) = st.rec_fns.get(id)
    {
        return existing.clone();
    }
    if let SchemaIr::Rec { id: rec_id, body } = ir {
        let id = st.counter;
        st.counter += 1;
        let fn_name = format!("{}_n{id}", ectx.prefix);
        st.rec_fns.insert(*rec_id, fn_name.clone());
        let inner_fn = emit_node_fn(body, ectx, st);
        st.decls
            .push_str(&format!("function {fn_name}(v){{return {inner_fn}(v)}}\n"));
        return fn_name;
    }

    let err_sym = ectx.err_sym;
    let fail_fn = ectx.fail_fn;
    let err_path = ectx.err_path;

    let body = match ir {
        SchemaIr::String {
            coerce,
            steps,
            msg,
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
            let str_code = type_err_code(ectx.vendor, "string");
            let fail_call = if ectx.vendor == "zod" {
                let custom = msg.as_deref().map_or_else(|| "null".to_string(), js_str);
                format!("{fail_fn}({custom},null,\"{str_code}\",\"string\",v)")
            } else {
                let exp_msg = js_str(msg.as_deref().unwrap_or("Expected string"));
                format!("{fail_fn}({exp_msg},null,\"{str_code}\")")
            };
            let mut b = if *coerce {
                format!("if(typeof v!==\"string\"){{try{{v=String(v)}}catch(_){{return {fail_call}}}}}")
            } else {
                format!("if(typeof v!==\"string\")return {fail_call};")
            };
            if !steps.is_empty() {
                emit_string_steps(steps, ectx, st, &mut b);
            } else {
                let mut legacy_steps = Vec::new();
                if *trim {
                    legacy_steps.push(StringStep::Trim);
                }
                if *to_lower {
                    legacy_steps.push(StringStep::ToLower);
                }
                if *to_upper {
                    legacy_steps.push(StringStep::ToUpper);
                }
                if let Some(m) = min {
                    legacy_steps.push(StringStep::Min { n: *m, msg: None });
                }
                if let Some(m) = max {
                    legacy_steps.push(StringStep::Max { n: *m, msg: None });
                }
                if *email {
                    legacy_steps.push(StringStep::Email { msg: None });
                }
                if *uuid {
                    legacy_steps.push(StringStep::Uuid { msg: None });
                }
                if *url {
                    legacy_steps.push(StringStep::Url { msg: None });
                }
                if let Some(pat) = regex {
                    legacy_steps.push(StringStep::Regex {
                        pattern: pat.clone(),
                        flags: String::new(),
                        msg: None,
                    });
                }
                emit_string_steps(&legacy_steps, ectx, st, &mut b);
            }
            b.push_str("return v;");
            b
        }
        SchemaIr::Number {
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
        } => {
            let num_code = type_err_code(ectx.vendor, "number");
            let fail_call = if ectx.vendor == "zod" {
                let custom = msg.as_deref().map_or_else(|| "null".to_string(), js_str);
                format!("{fail_fn}({custom},null,\"{num_code}\",\"number\",v)")
            } else {
                let exp_msg = js_str(msg.as_deref().unwrap_or("Expected number"));
                format!("{fail_fn}({exp_msg},null,\"{num_code}\")")
            };
            let mut b = String::new();
            if *coerce {
                b.push_str(&format!("if(typeof v!==\"number\"){{try{{v=Number(v)}}catch(_){{return {fail_call}}}}}"));
            }
            if *finite {
                b.push_str(&format!(
                    "if(typeof v!==\"number\"||!Number.isFinite(v))return {fail_call};"
                ));
            } else {
                b.push_str(&format!(
                    "if(typeof v!==\"number\"||Number.isNaN(v))return {fail_call};"
                ));
            }
            if *int {
                if ectx.vendor == "zod" {
                    // Audit #11 R11-3: Zod z.number().int() enforces safe-integer bounds (rejects 1e20).
                    b.push_str(&format!(
                        "if(!Number.isSafeInteger(v))return {fail_fn}(\"Expected integer\");"
                    ));
                } else {
                    // Audit #12 R12-21(b): ArkType number.integer / Valibot v.integer() / Yup .integer()
                    // check Number.isInteger(v) (accepts 1e20).
                    b.push_str(&format!(
                        "if(!Number.isInteger(v))return {fail_fn}(\"Expected integer\");"
                    ));
                }
            }
            if let Some(m) = min {
                let cmp = if *min_exclusive { "<=" } else { "<" };
                b.push_str(&format!(
                    "if(v{cmp}{m})return {fail_fn}(\"Number too small\");"
                ));
            }
            if let Some(m) = max {
                let cmp = if *max_exclusive { ">=" } else { ">" };
                b.push_str(&format!(
                    "if(v{cmp}{m})return {fail_fn}(\"Number too large\");"
                ));
            }
            if let Some(step) = multiple_of {
                match multiple_of_mode {
                    MultipleOfMode::ExactMod => {
                        // Audit #13 R13-17: Valibot `v.multipleOf(step)` and ArkType `number % step`
                        // use exact IEEE-754 remainder (`v % step === 0`).
                        b.push_str(&format!(
                            "if(v%{step}!==0)return {fail_fn}(\"Invalid multiple\");"
                        ));
                    }
                    MultipleOfMode::ZodV4 => {
                        // Zod v4 `floatSafeRemainder(v, step) === 0`: scaled 4*EPSILON ratio check.
                        // Use `!(diff < tol)` so NaN (if v/step overflows to Infinity) also fails.
                        b.push_str(&format!(
                            "{{const _q=v/{step},_r=Math.round(_q);if(!(Math.abs(_q-_r)<4*Number.EPSILON*Math.max(Math.abs(_q),1)))return {fail_fn}(\"Invalid multiple\")}}"
                        ));
                    }
                    MultipleOfMode::ZodV3 => {
                        // Zod v3 `floatSafeRemainder(v, step) === 0`: decimal-place integer scaling.
                        b.push_str(&format!(
                            "{{const _vd=(String(v).split(\".\")[1]||\"\").length,_sd=(String({step}).split(\".\")[1]||\"\").length,_dc=_vd>_sd?_vd:_sd,_vi=Number.parseInt(v.toFixed(_dc).replace(\".\",\"\")),_si=Number.parseInt(({step}).toFixed(_dc).replace(\".\",\"\"));if((_vi%_si)/10**_dc!==0)return {fail_fn}(\"Invalid multiple\")}}"
                        ));
                    }
                }
            }
            b.push_str("return v;");
            b
        }
        SchemaIr::Boolean { coerce, msg } => {
            let bool_code = type_err_code(ectx.vendor, "boolean");
            let fail_call = if ectx.vendor == "zod" {
                let custom = msg.as_deref().map_or_else(|| "null".to_string(), js_str);
                format!("{fail_fn}({custom},null,\"{bool_code}\",\"boolean\",v)")
            } else {
                let exp_msg = js_str(msg.as_deref().unwrap_or("Expected boolean"));
                format!("{fail_fn}({exp_msg},null,\"{bool_code}\")")
            };
            if *coerce {
                "return Boolean(v);".to_string()
            } else {
                format!("if(typeof v!==\"boolean\")return {fail_call};return v;")
            }
        }
        SchemaIr::Date {
            coerce,
            min_ms,
            max_ms,
        } => {
            let mut b = if *coerce {
                format!(
                    "if(!(v instanceof Date)){{if(typeof v!==\"string\"&&typeof v!==\"number\")return {fail_fn}(\"Expected date\");v=new Date(v)}}if(Number.isNaN(v.getTime()))return {fail_fn}(\"Invalid date\");"
                )
            } else {
                format!(
                    "if(!(v instanceof Date)||Number.isNaN(v.getTime()))return {fail_fn}(\"Expected date\");"
                )
            };
            if let Some(m) = min_ms {
                b.push_str(&format!(
                    "if(v.getTime()<{m})return {fail_fn}(\"Date too early\");"
                ));
            }
            if let Some(m) = max_ms {
                b.push_str(&format!(
                    "if(v.getTime()>{m})return {fail_fn}(\"Date too late\");"
                ));
            }
            b.push_str("return v;");
            b
        }
        SchemaIr::Null => {
            format!("if(v!==null)return {fail_fn}(\"Expected null\");return null;")
        }
        SchemaIr::Undefined => {
            format!("if(v!==undefined)return {fail_fn}(\"Expected undefined\");return undefined;")
        }
        SchemaIr::Never => format!("return {fail_fn}(\"Expected never\");"),
        SchemaIr::Enum { values, msg } => {
            let checks: Vec<String> = values.iter().map(|s| format!("v==={}", js_str(s))).collect();
            if checks.is_empty() {
                let m = js_str(msg.as_deref().unwrap_or("Invalid enum"));
                format!("return {fail_fn}({m});")
            } else {
                let m = js_str(msg.as_deref().unwrap_or("Invalid enum value"));
                format!(
                    "if(!({}))return {fail_fn}({m});return v;",
                    checks.join("||")
                )
            }
        }
        SchemaIr::Literal { value, special, msg } => {
            let lit = match special {
                Some(SpecialLiteral::PosInf) => "Infinity".to_string(),
                Some(SpecialLiteral::NegInf) => "-Infinity".to_string(),
                None => serde_json::to_string(value).unwrap_or_else(|_| "undefined".to_string()),
            };
            let m = js_str(msg.as_deref().unwrap_or("Invalid literal"));
            format!("if(v!=={lit})return {fail_fn}({m});return v;")
        }
        SchemaIr::Default {
            inner,
            default_value,
        } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            let def_lit =
                serde_json::to_string(default_value).unwrap_or_else(|_| "undefined".to_string());
            format!("if(v===undefined)return {def_lit};return {inner_fn}(v);")
        }
        SchemaIr::Prefault {
            inner,
            default_value,
        } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            let def_lit =
                serde_json::to_string(default_value).unwrap_or_else(|_| "undefined".to_string());
            format!("return {inner_fn}(v===undefined?{def_lit}:v);")
        }
        SchemaIr::Catch {
            inner,
            fallback_value,
        } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            let fb_lit =
                serde_json::to_string(fallback_value).unwrap_or_else(|_| "undefined".to_string());
            if ectx.collect_all_issues {
                let err_issues = ectx.err_issues;
                format!(
                    "const _ci={err_issues}?{err_issues}.length:0;const _c={inner_fn}(v);if(_c==={err_sym}){{if(_ci===0){err_issues}=null;else {err_issues}.length=_ci;return {fb_lit}}}return _c;"
                )
            } else {
                format!("const _c={inner_fn}(v);if(_c==={err_sym})return {fb_lit};return _c;")
            }
        }
        SchemaIr::Optional { inner } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            format!("if(v===undefined)return undefined;return {inner_fn}(v);")
        }
        SchemaIr::ExactOptional { inner } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            format!("return {inner_fn}(v);")
        }
        SchemaIr::Nullable { inner } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            format!("if(v===null)return null;return {inner_fn}(v);")
        }
        SchemaIr::NonOptional { inner } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            format!(
                "if(v===undefined)return {fail_fn}(\"Expected non-undefined\");return {inner_fn}(v);"
            )
        }
        SchemaIr::Readonly { inner } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            format!(
                "const _ro={inner_fn}(v);if(_ro==={err_sym})return {err_sym};return Object.freeze(_ro);"
            )
        }
        SchemaIr::Array {
            element,
            min,
            max,
            exact_len,
        } => {
            let elem_fn = emit_node_fn(element, ectx, st);
            let mut b = if ectx.vendor == "zod" {
                format!("if(!Array.isArray(v))return {fail_fn}(null,null,\"invalid_type\",\"array\",v);")
            } else {
                format!("if(!Array.isArray(v))return {fail_fn}(\"Expected array\");")
            };
            if let Some(n) = exact_len {
                b.push_str(&format!(
                    "if(v.length!=={n})return {fail_fn}(\"Invalid array length\");"
                ));
            }
            if let Some(m) = min {
                b.push_str(&format!(
                    "if(v.length<{m})return {fail_fn}(\"Array too small\");"
                ));
            }
            if let Some(m) = max {
                b.push_str(&format!(
                    "if(v.length>{m})return {fail_fn}(\"Array too large\");"
                ));
            }
            if ectx.collect_all_issues {
                let err_issues = ectx.err_issues;
                let pre_fn = ectx.pre_fn;
                b.push_str(&format!(
                    "let _ok=1;const o=new Array(v.length);for(let i=0;i<v.length;i++){{const _ia={err_issues}?{err_issues}.length:0;const r={elem_fn}(v[i]);if(r==={err_sym}){{_ok=0;{pre_fn}(_ia,i)}}else o[i]=r}}if(!_ok)return {err_sym};return o;"
                ));
            } else if ectx.vendor == "arktype" {
                b.push_str(&format!(
                    "let o=null;for(let i=0;i<v.length;i++){{const _e=v[i];const r={elem_fn}(_e);if(r==={err_sym}){{{err_path}={err_path}?[i,...{err_path}]:[i];return {err_sym}}}if(o)o[i]=r;else if(r!==_e){{o=v.slice();o[i]=r}}}}return o||v;"
                ));
            } else {
                b.push_str(&format!(
                    "const o=new Array(v.length);for(let i=0;i<v.length;i++){{const r={elem_fn}(v[i]);if(r==={err_sym}){{{err_path}={err_path}?[i,...{err_path}]:[i];return {err_sym}}}o[i]=r}}return o;"
                ));
            }
            b
        }
        SchemaIr::Tuple { items, rest } => {
            let len_check = if rest.is_some() {
                format!("v.length<{}", items.len())
            } else {
                format!("v.length!=={}", items.len())
            };
            let mut b = format!(
                "if(!Array.isArray(v)||{len_check})return {fail_fn}(\"Expected tuple\");"
            );
            if ectx.collect_all_issues {
                b.push_str("let _ok=1;");
            }
            let mut elems = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                let f_fn = emit_node_fn(item, ectx, st);
                let tv = format!("_t{i}");
                if ectx.collect_all_issues {
                    let err_issues = ectx.err_issues;
                    let pre_fn = ectx.pre_fn;
                    b.push_str(&format!(
                        "const _it{i}={err_issues}?{err_issues}.length:0;const {tv}={f_fn}(v[{i}]);if({tv}==={err_sym}){{_ok=0;{pre_fn}(_it{i},{i})}}"
                    ));
                } else {
                    b.push_str(&format!(
                        "const {tv}={f_fn}(v[{i}]);if({tv}==={err_sym}){{{err_path}={err_path}?[{i},...{err_path}]:[{i}];return {err_sym}}}"
                    ));
                }
                elems.push(tv);
            }
            if let Some(rest_schema) = rest {
                let r_fn = emit_node_fn(rest_schema, ectx, st);
                let fixed_len = items.len();
                if ectx.collect_all_issues {
                    let err_issues = ectx.err_issues;
                    let pre_fn = ectx.pre_fn;
                    b.push_str(&format!(
                        "const o=[{}];for(let i={fixed_len};i<v.length;i++){{const _ir={err_issues}?{err_issues}.length:0;const r={r_fn}(v[i]);if(r==={err_sym}){{_ok=0;{pre_fn}(_ir,i)}}else o.push(r)}}if(!_ok)return {err_sym};return o;",
                        elems.join(",")
                    ));
                } else {
                    b.push_str(&format!(
                        "const o=[{}];for(let i={fixed_len};i<v.length;i++){{const r={r_fn}(v[i]);if(r==={err_sym}){{{err_path}={err_path}?[i,...{err_path}]:[i];return {err_sym}}}o.push(r)}}return o;",
                        elems.join(",")
                    ));
                }
            } else {
                if ectx.collect_all_issues {
                    b.push_str(&format!("if(!_ok)return {err_sym};"));
                }
                b.push_str(&format!("return[{}];", elems.join(",")));
            }
            b
        }
        SchemaIr::Object {
            fields,
            strict,
            mode,
            catchall,
            preserve_descriptors,
        } => emit_object_body(
            ObjectEmitSpec {
                fields,
                strict: *strict,
                mode: *mode,
                catchall: catchall.as_deref(),
                skip_strict_check: false,
                preserve_descriptors: *preserve_descriptors,
            },
            ectx,
            st,
        ),
        SchemaIr::Record {
            value,
            key,
            exhaustive,
        } => {
            let val_fn = emit_node_fn(value, ectx, st);
            let rec_code = type_err_code(ectx.vendor, "record");
            // Audit #17 P0.9 (`z22`): reject `new Date()`, `new Map()`, `new Set()`, `[]` etc.
            // via `Object.prototype.toString.call(v) !== "[object Object]"`, while accepting
            // plain `{}` / `Object.create(null)` / `Object.create({ a: 1 })`.
            let rec_guard = format!(
                "if(typeof v!==\"object\"||v===null||Object.prototype.toString.call(v)!==\"[object Object]\")return {fail_fn}(\"Expected object\",null,\"{rec_code}\");"
            );
            if *exhaustive
                && let Some(SchemaIr::Enum { values, .. }) = key.as_deref()
            {
                // Audit #13 R13-16: Zod v4 `z.record(z.enum([...]), V)` requires EVERY enum key
                // to be validated against V and rejects any unrecognized own enumerable key.
                // A declared `"__proto__"` key is allowed (not unrecognized) and stripped from output.
                let mut unique_keys: Vec<&str> = Vec::with_capacity(values.len());
                for ev in values {
                    if !unique_keys.contains(&ev.as_str()) {
                        unique_keys.push(ev.as_str());
                    }
                }
                let mut b = rec_guard;
                if unique_keys.is_empty() {
                    b.push_str(&format!(
                        "for(const k of Object.keys(v))return {fail_fn}(\"Unrecognized key\",[k],\"unrecognized_keys\");return{{}};"
                    ));
                } else {
                    let allowed: Vec<String> = unique_keys
                        .iter()
                        .map(|k| format!("k!=={}", js_str(k)))
                        .collect();
                    b.push_str(&format!(
                        "for(const k of Object.keys(v))if({})return {fail_fn}(\"Unrecognized key\",[k],\"unrecognized_keys\");const o={{}};",
                        allowed.join("&&")
                    ));
                    for (ki, ev) in unique_keys.iter().enumerate() {
                        if *ev == "__proto__" {
                            continue;
                        }
                        let read = prop_access("v", ev);
                        let write = prop_access("o", ev);
                        let key_js = js_str(ev);
                        let rv = format!("_r{ki}");
                        b.push_str(&format!(
                            "const {rv}={val_fn}({read});if({rv}==={err_sym}){{{err_path}={err_path}?[{key_js},...{err_path}]:[{key_js}];return {err_sym}}}{write}={rv};"
                        ));
                    }
                    b.push_str("return o;");
                }
                b
            } else if let Some(key_schema) = key {
                let key_fn = emit_node_fn(key_schema, ectx, st);
                // Audit #13 R13-15: Re-check `kr === "__proto__"` AFTER `key_fn(k)` runs so key
                // transforms like `z.string().trim()` on `" __proto__ "` cannot pollute `o`'s prototype.
                if ectx.collect_all_issues {
                    let err_issues = ectx.err_issues;
                    let pre_fn = ectx.pre_fn;
                    format!(
                        "{rec_guard}let _ok=1;const o={{}};for(const k of Object.keys(v)){{if(k===\"__proto__\")continue;const _ik={err_issues}?{err_issues}.length:0;const kr={key_fn}(k);if(kr==={err_sym}){{_ok=0;{pre_fn}(_ik,k);continue}}if(kr===\"__proto__\")continue;const _iv={err_issues}?{err_issues}.length:0;const r={val_fn}(v[k]);if(r==={err_sym}){{_ok=0;{pre_fn}(_iv,k)}}else o[kr]=r}}if(!_ok)return {err_sym};return o;"
                    )
                } else {
                    format!(
                        "{rec_guard}const o={{}};for(const k of Object.keys(v)){{if(k===\"__proto__\")continue;const kr={key_fn}(k);if(kr==={err_sym}){{{err_path}=[k];return {err_sym}}}if(kr===\"__proto__\")continue;const r={val_fn}(v[k]);if(r==={err_sym}){{{err_path}={err_path}?[k,...{err_path}]:[k];return {err_sym}}}o[kr]=r}}return o;"
                    )
                }
            } else if ectx.collect_all_issues {
                let err_issues = ectx.err_issues;
                let pre_fn = ectx.pre_fn;
                format!(
                    "{rec_guard}let _ok=1;const o={{}};for(const k of Object.keys(v)){{if(k===\"__proto__\")continue;const _iv={err_issues}?{err_issues}.length:0;const r={val_fn}(v[k]);if(r==={err_sym}){{_ok=0;{pre_fn}(_iv,k)}}else o[k]=r}}if(!_ok)return {err_sym};return o;"
                )
            } else {
                format!(
                    "{rec_guard}const o={{}};for(const k of Object.keys(v)){{if(k===\"__proto__\")continue;const r={val_fn}(v[k]);if(r==={err_sym}){{{err_path}={err_path}?[k,...{err_path}]:[k];return {err_sym}}}o[k]=r}}return o;"
                )
            }
        }
        SchemaIr::Union {
            options,
            discriminator,
            msg,
        } => {
            // Try O(1) switch dispatch when discriminator is specified and every option has a distinct literal key!
            let disc_cases: Option<(&str, Vec<(&serde_json::Value, &SchemaIr)>)> =
                discriminator.as_deref().and_then(|disc| {
                    let mut cases = Vec::with_capacity(options.len());
                    let mut seen_lits = FxHashSet::default();
                    for opt in options {
                        let lit = try_extract_disc_literal(opt, disc)?;
                        let lit_str = serde_json::to_string(lit).ok()?;
                        if !seen_lits.insert(lit_str) {
                            return None;
                        }
                        cases.push((lit, opt));
                    }
                    Some((disc, cases))
                });

            if let Some((disc, cases)) = disc_cases {
                let disc_read = prop_access("v", disc);
                let mut b = format!(
                    "if(typeof v!==\"object\"||v===null||Array.isArray(v))return {fail_fn}(\"Expected object\");switch({disc_read}){{"
                );
                for (lit, opt) in cases {
                    let o_fn = emit_node_fn(opt, ectx, st);
                    let lit_js =
                        serde_json::to_string(lit).unwrap_or_else(|_| "undefined".to_string());
                    b.push_str(&format!("case {lit_js}:return {o_fn}(v);"));
                }
                b.push_str(&format!(
                    "default:return {fail_fn}(\"Invalid discriminator\",[{}]);}}",
                    js_str(disc)
                ));
                b
            } else {
                let mut b = String::new();
                if ectx.collect_all_issues {
                    let err_issues = ectx.err_issues;
                    let ref_issues = ectx.ref_issues;
                    b.push_str(&format!(
                        "const _ui={err_issues}?{err_issues}.length:0;"
                    ));
                    if ectx.has_super_refine {
                        b.push_str("let _ur=null;");
                    }
                    for (oi, opt) in options.iter().enumerate() {
                        let o_fn = emit_node_fn(opt, ectx, st);
                        if ectx.has_super_refine {
                            b.push_str(&format!(
                                "{ref_issues}=null;const _u{oi}={o_fn}(v);if(_u{oi}!=={err_sym}){{if(_ui===0){err_issues}=null;else {err_issues}.length=_ui;{ref_issues}=null;return _u{oi}}}if(!_ur&&{ref_issues})_ur={ref_issues};if(_ui===0){err_issues}=null;else {err_issues}.length=_ui;"
                            ));
                        } else {
                            b.push_str(&format!(
                                "const _u{oi}={o_fn}(v);if(_u{oi}!=={err_sym}){{if(_ui===0){err_issues}=null;else {err_issues}.length=_ui;return _u{oi}}}if(_ui===0){err_issues}=null;else {err_issues}.length=_ui;"
                            ));
                        }
                    }
                    if ectx.has_super_refine {
                        b.push_str(&format!(
                            "if(_ur){{if(!{err_issues}){err_issues}=[];for(let _k=0;_k<_ur.length;_k++){err_issues}.push(_ur[_k]);{ref_issues}=_ur;return {err_sym}}}"
                        ));
                    }
                } else {
                    for (oi, opt) in options.iter().enumerate() {
                        let o_fn = emit_node_fn(opt, ectx, st);
                        b.push_str(&format!(
                            "const _u{oi}={o_fn}(v);if(_u{oi}!=={err_sym})return _u{oi};"
                        ));
                    }
                }
                let union_msg = msg.as_deref().unwrap_or("Invalid union");
                b.push_str(&format!("return {fail_fn}({});", js_str(union_msg)));
                b
            }
        }
        SchemaIr::Intersection {
            left,
            right,
            allow_peer_keys,
        } => {
            if *allow_peer_keys
                && let (
                    SchemaIr::Object {
                        fields: lf,
                        strict: ls,
                        mode: lm,
                        catchall: lca,
                        ..
                    },
                    SchemaIr::Object {
                        fields: rf,
                        strict: rs,
                        mode: rm,
                        catchall: rca,
                        ..
                    },
                ) = (left.as_ref(), right.as_ref())
            {
                let l_strict = *ls || matches!(*lm, ObjectMode::Strict | ObjectMode::ArkStrictV3);
                let r_strict = *rs || matches!(*rm, ObjectMode::Strict | ObjectMode::ArkStrictV3);
                let mut b = format!(
                    "if(typeof v!==\"object\"||v===null||Array.isArray(v))return {fail_fn}(\"Expected object\");"
                );
                if l_strict || r_strict {
                    let mut all_keys: Vec<String> = Vec::new();
                    for f in lf.iter().chain(rf.iter()) {
                        if !all_keys.contains(&f.key) {
                            all_keys.push(f.key.clone());
                        }
                    }
                    let allowed: Vec<String> = all_keys
                        .iter()
                        .map(|k| format!("k!=={}", js_str(k)))
                        .collect();
                    if allowed.is_empty() {
                        b.push_str(&format!(
                            "for(const k in v)if(Object.prototype.hasOwnProperty.call(v,k))return {fail_fn}(\"Unrecognized key\",[k]);"
                        ));
                    } else {
                        b.push_str(&format!(
                            "for(const k in v)if(Object.prototype.hasOwnProperty.call(v,k)&&{})return {fail_fn}(\"Unrecognized key\",[k]);",
                            allowed.join("&&")
                        ));
                    }
                }
                let l_body = emit_object_body(
                    ObjectEmitSpec {
                        fields: lf,
                        strict: *ls,
                        mode: *lm,
                        catchall: lca.as_deref(),
                        skip_strict_check: true,
                        preserve_descriptors: false,
                    },
                    ectx,
                    st,
                );
                let l_id = st.counter;
                st.counter += 1;
                let l_fn = format!("{}_n{l_id}", ectx.prefix);
                st.decls.push_str(&format!("function {l_fn}(v){{{l_body}}}\n"));

                let r_body = emit_object_body(
                    ObjectEmitSpec {
                        fields: rf,
                        strict: *rs,
                        mode: *rm,
                        catchall: rca.as_deref(),
                        skip_strict_check: true,
                        preserve_descriptors: false,
                    },
                    ectx,
                    st,
                );
                let r_id = st.counter;
                st.counter += 1;
                let r_fn = format!("{}_n{r_id}", ectx.prefix);
                st.decls.push_str(&format!("function {r_fn}(v){{{r_body}}}\n"));

                b.push_str(&format!(
                    "const _l={l_fn}(v);if(_l==={err_sym})return {err_sym};const _r={r_fn}(v);if(_r==={err_sym})return {err_sym};return Object.assign({{}},_l,_r);"
                ));
                b
            } else {
                let l_fn = emit_node_fn(left, ectx, st);
                let r_fn = emit_node_fn(right, ectx, st);
                format!(
                    "const _l={l_fn}(v);if(_l==={err_sym})return {err_sym};const _r={r_fn}(v);if(_r==={err_sym})return {err_sym};if(typeof _l===\"object\"&&_l!==null&&!Array.isArray(_l)&&typeof _r===\"object\"&&_r!==null&&!Array.isArray(_r))return Object.assign({{}},_l,_r);if(_l===_r)return _l;return {fail_fn}(\"Intersection conflict\");"
                )
            }
        }
        SchemaIr::Pipe { input, output } => {
            let in_fn = emit_node_fn(input, ectx, st);
            let out_fn = emit_node_fn(output, ectx, st);
            format!("const _p={in_fn}(v);if(_p==={err_sym})return {err_sym};return {out_fn}(_p);")
        }
        SchemaIr::CustomCheck {
            inner,
            predicate_js,
            msg,
        } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            let fidx = st.hoisted_fns.len();
            let fvar = format!("{}_CF{fidx}", ectx.prefix);
            st.hoisted_fns.push((fvar.clone(), predicate_js.clone()));
            let m = js_str(msg.as_deref().unwrap_or("Invalid value"));
            format!(
                "const _cv={inner_fn}(v);if(_cv==={err_sym})return {err_sym};if(!{fvar}(_cv))return {fail_fn}({m});return _cv;"
            )
        }
        SchemaIr::SuperRefine { inner, refine_js } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            let fidx = st.hoisted_fns.len();
            let fvar = format!("{}_SR{fidx}", ectx.prefix);
            st.hoisted_fns.push((fvar.clone(), refine_js.clone()));
            let err_issues = ectx.err_issues;
            let ref_issues = ectx.ref_issues;
            if ectx.collect_all_issues {
                format!(
                    "const _sv={inner_fn}(v);if(_sv==={err_sym})return {err_sym};const _si=[];{fvar}(_sv,{{addIssue(x){{_si.push(typeof x===\"string\"?{{code:\"custom\",path:[],message:x}}:{{code:x&&x.code||\"custom\",path:x&&Array.isArray(x.path)?x.path:[],message:x&&x.message||\"Invalid input\"}})}}}});if(_si.length){{if(!{err_issues}){err_issues}=[];for(let _k=0;_k<_si.length;_k++){err_issues}.push(_si[_k]);{ref_issues}=_si;return {err_sym}}}return _sv;"
                )
            } else {
                format!(
                    "const _sv={inner_fn}(v);if(_sv==={err_sym})return {err_sym};const _si=[];{fvar}(_sv,{{addIssue(x){{_si.push(typeof x===\"string\"?{{message:x,path:[]}}:{{message:x&&x.message||\"Invalid input\",path:x&&Array.isArray(x.path)?x.path:[]}})}}}});if(_si.length)return {fail_fn}(_si[0].message,_si[0].path);return _sv;"
                )
            }
        }
        SchemaIr::CustomTransform {
            inner,
            transform_js,
        } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            let fidx = st.hoisted_fns.len();
            let fvar = format!("{}_CF{fidx}", ectx.prefix);
            st.hoisted_fns.push((fvar.clone(), transform_js.clone()));
            format!(
                "const _tv={inner_fn}(v);if(_tv==={err_sym})return {err_sym};return {fvar}(_tv);"
            )
        }
        SchemaIr::NotOneOf { inner, forbidden } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            let conds: Vec<String> = forbidden
                .iter()
                .map(|val| {
                    format!(
                        "_r==={}",
                        serde_json::to_string(val).unwrap_or_else(|_| "null".to_string())
                    )
                })
                .collect();
            if conds.is_empty() {
                format!("return {inner_fn}(v);")
            } else {
                format!(
                    "const _r={inner_fn}(v);if(_r==={err_sym})return {err_sym};if({})return {fail_fn}(\"Forbidden value\");return _r;",
                    conds.join("||")
                )
            }
        }
        SchemaIr::YupCoerce { target, inner } => {
            let inner_fn = emit_node_fn(inner, ectx, st);
            match target.as_str() {
                "string" => format!(
                    "if(v!==undefined&&v!==null&&typeof v!==\"string\"&&!Array.isArray(v)&&typeof v.toString===\"function\"){{const _s=v.toString();if(_s!==\"[object Object]\")v=_s}}return {inner_fn}(v);"
                ),
                "number" => format!(
                    "if(typeof v===\"string\"){{const _t=v.trim();v=_t===\"\"?NaN:Number(_t)}}return {inner_fn}(v);"
                ),
                "boolean" => format!(
                    "if(v===\"true\"||v===\"1\"||v===1)v=true;else if(v===\"false\"||v===\"0\"||v===0)v=false;return {inner_fn}(v);"
                ),
                _ => format!("return {inner_fn}(v);"),
            }
        }
        SchemaIr::Rec { .. } | SchemaIr::RecRef { .. } => {
            format!("return {fail_fn}(\"Unresolved recursive schema\");")
        }
        SchemaIr::Any => "return v;".to_string(),
    };

    if let Some(existing) = st.body_cache.get(&body) {
        return existing.clone();
    }
    let id = st.counter;
    st.counter += 1;
    let fn_name = format!("{}_n{id}", ectx.prefix);
    st.decls.push_str(&format!("function {fn_name}(v){{{body}}}\n"));
    st.body_cache.insert(body, fn_name.clone());
    fn_name
}

/// Emit a Yup `.cast(v)` coercion/default/transform function (does NOT throw validation errors).
fn emit_yup_cast_fn(ir: &SchemaIr, ectx: &EmitCtx<'_>, st: &mut EmitState) -> String {
    let id = st.counter;
    st.counter += 1;
    let fn_name = format!("{}_c{id}", ectx.prefix);
    let body = match ir {
        SchemaIr::Default {
            inner,
            default_value,
        } => {
            let in_fn = emit_yup_cast_fn(inner, ectx, st);
            let lit = serde_json::to_string(default_value).unwrap_or_else(|_| "undefined".to_string());
            let def_expr = if default_value.is_object() || default_value.is_array() {
                format!("JSON.parse({})", js_str(&lit))
            } else {
                lit
            };
            format!("if(v===undefined)return {def_expr};return {in_fn}(v);")
        }
        SchemaIr::Optional { inner } | SchemaIr::ExactOptional { inner } => {
            let in_fn = emit_yup_cast_fn(inner, ectx, st);
            format!("if(v===undefined)return undefined;return {in_fn}(v);")
        }
        SchemaIr::Nullable { inner } => {
            let in_fn = emit_yup_cast_fn(inner, ectx, st);
            format!("if(v===null)return null;return {in_fn}(v);")
        }
        SchemaIr::NotOneOf { inner, .. }
        | SchemaIr::Readonly { inner }
        | SchemaIr::NonOptional { inner } => {
            let in_fn = emit_yup_cast_fn(inner, ectx, st);
            format!("return {in_fn}(v);")
        }
        SchemaIr::YupCoerce { target, inner } => {
            let in_fn = emit_yup_cast_fn(inner, ectx, st);
            match target.as_str() {
                "string" => format!(
                    "if(v!==undefined&&v!==null&&typeof v!==\"string\"&&!Array.isArray(v)&&typeof v.toString===\"function\"){{const _s=v.toString();if(_s!==\"[object Object]\")v=_s}}return {in_fn}(v);"
                ),
                "number" => format!(
                    "if(typeof v===\"string\"){{const _t=v.trim();v=_t===\"\"?NaN:Number(_t)}}return {in_fn}(v);"
                ),
                "boolean" => format!(
                    "if(v===\"true\"||v===\"1\"||v===1)v=true;else if(v===\"false\"||v===\"0\"||v===0)v=false;return {in_fn}(v);"
                ),
                _ => format!("return {in_fn}(v);"),
            }
        }
        SchemaIr::String {
            steps,
            trim,
            to_lower,
            to_upper,
            ..
        } => {
            let mut b = String::from("if(typeof v!==\"string\")return v;");
            if !steps.is_empty() {
                for s in steps {
                    match s {
                        StringStep::Trim => b.push_str("v=v.trim();"),
                        StringStep::TrimStart => b.push_str("v=v.trimStart();"),
                        StringStep::TrimEnd => b.push_str("v=v.trimEnd();"),
                        StringStep::ToLower => b.push_str("v=v.toLowerCase();"),
                        StringStep::ToUpper => b.push_str("v=v.toUpperCase();"),
                        _ => {}
                    }
                }
            } else {
                if *trim {
                    b.push_str("v=v.trim();");
                }
                if *to_lower {
                    b.push_str("v=v.toLowerCase();");
                }
                if *to_upper {
                    b.push_str("v=v.toUpperCase();");
                }
            }
            b.push_str("return v;");
            b
        }
        SchemaIr::Array { element, .. } => {
            let el_fn = emit_yup_cast_fn(element, ectx, st);
            format!(
                "if(!Array.isArray(v))return v;const o=new Array(v.length);for(let i=0;i<v.length;i++)o[i]={el_fn}(v[i]);return o;"
            )
        }
        SchemaIr::Object {
            fields,
            strict,
            mode,
            ..
        } => {
            let mut b = String::from(
                "if(typeof v!==\"object\"||v===null||Array.isArray(v))return v;const _o={};",
            );
            for f in fields {
                let f_fn = emit_yup_cast_fn(&f.schema, ectx, st);
                let read = prop_access("v", &f.key);
                let key_js = js_str(&f.key);
                let set_stmt = if f.key == "__proto__" {
                    format!(
                        "Object.defineProperty(_o,\"__proto__\",{{value:{f_fn}({read}),enumerable:true,writable:true,configurable:true}});"
                    )
                } else {
                    format!("{}={f_fn}({read});", prop_access("_o", &f.key))
                };
                if is_optional_like(&f.schema) {
                    b.push_str(&format!(
                        "if(Object.prototype.hasOwnProperty.call(v,{key_js})){{{set_stmt}}}"
                    ));
                } else {
                    b.push_str(&set_stmt);
                }
            }
            if !*strict && matches!(*mode, ObjectMode::Passthrough | ObjectMode::ArkPassthroughV3) {
                let known: Vec<String> = fields
                    .iter()
                    .map(|f| format!("k!=={}", js_str(&f.key)))
                    .collect();
                let guard = if known.is_empty() {
                    "k!==\"__proto__\"".to_string()
                } else {
                    format!("k!==\"__proto__\"&&{}", known.join("&&"))
                };
                b.push_str(&format!(
                    "for(const k of Object.keys(v))if({guard})_o[k]=v[k];"
                ));
            }
            b.push_str("return _o;");
            b
        }
        _ => "return v;".to_string(),
    };
    st.decls
        .push_str(&format!("function {fn_name}(v){{{body}}}\n"));
    fn_name
}

#[cfg(test)]
mod audit17_codegen_tests {
    use super::*;
    use crate::ir::{ObjectFieldIr, ObjectMode, SchemaIr, StringStep};

    #[test]
    fn zod_string_length_uses_unicode_code_points_and_error_has_format_flatten() {
        let ir = SchemaIr::Object {
            fields: vec![
                ObjectFieldIr {
                    key: "min2".to_string(),
                    schema: SchemaIr::String {
                        coerce: false,
                        steps: vec![StringStep::Min { n: 2, msg: None }],
                        msg: None,
                        min: None,
                        max: None,
                        email: false,
                        url: false,
                        uuid: false,
                        trim: false,
                        to_lower: false,
                        to_upper: false,
                        regex: None,
                    },
                },
                ObjectFieldIr {
                    key: "len2".to_string(),
                    schema: SchemaIr::String {
                        coerce: false,
                        steps: vec![StringStep::Length { n: 2, msg: None }],
                        msg: None,
                        min: None,
                        max: None,
                        email: false,
                        url: false,
                        uuid: false,
                        trim: false,
                        to_lower: false,
                        to_upper: false,
                        regex: None,
                    },
                },
            ],
            strict: false,
            mode: ObjectMode::Strip,
            catchall: None,
            preserve_descriptors: false,
        };
        let js = emit_zod_parser(&ir, "__ak_t");
        assert!(
            js.contains("[...v].length<2") && js.contains("[...v].length!==2"),
            "C13: Zod min/length must check Unicode code-point length:\n{js}"
        );
        assert!(
            js.contains("flatten:{value(mp)") && js.contains("format:{value(mp)"),
            "C15/P5: ZodError prototype must expose .flatten() and .format():\n{js}"
        );

        let script = format!(
            "const s = {js};\n\
             const rEmojiFail = s.safeParse({{ min2: '😀', len2: '😀😀' }});\n\
             const rEmojiOk = s.safeParse({{ min2: '😀😀', len2: '😀😀' }});\n\
             const rMulti = s.safeParse({{ min2: 123, len2: 456 }});\n\
             if (rEmojiFail.success !== false) throw new Error('expected min(2) to reject 1 emoji');\n\
             if (rEmojiOk.success !== true) throw new Error('expected min(2)+length(2) to accept 2 emoji');\n\
             if (!(rMulti.error instanceof Error)) throw new Error('expected Error instance');\n\
             if (rMulti.error.name !== 'ZodError') throw new Error('expected ZodError name');\n\
             if (rMulti.error.issues.length !== 2) throw new Error('expected 2 issues');\n\
             if (JSON.parse(rMulti.error.message).length !== 2) throw new Error('lazy message mismatch');\n\
             const ser = JSON.parse(JSON.stringify(rMulti.error));\n\
             if (Object.keys(ser).sort().join(',') !== 'message,name' || ser.name !== 'ZodError') throw new Error('toJSON mismatch: ' + JSON.stringify(ser));\n\
             if (typeof rMulti.error.stack !== 'string' || !rMulti.error.stack.length) throw new Error('lazy stack missing');\n\
             const fl = rMulti.error.flatten();\n\
             const fm = rMulti.error.format();\n\
             if (!fl.fieldErrors.min2?.length || !fl.fieldErrors.len2?.length) throw new Error('flatten missing fields');\n\
             if (!fm.min2?._errors?.length || !fm.len2?._errors?.length) throw new Error('format missing fields');\n\
             console.log('OK');\n"
        );
        let out = std::process::Command::new("node")
            .args(["-e", &script])
            .output()
            .expect("node");
        assert!(
            out.status.success(),
            "node failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
