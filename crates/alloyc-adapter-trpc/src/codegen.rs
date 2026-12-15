//! Pure JavaScript code generator and inline zero-dependency runtime for `alloyc-adapter-trpc`.
//! Zero dependency on Oxc, `@trpc/server`, or any bundler.

use crate::ir::{IsDevSetting, ProcedureIr, ProcedureStageIr, TrpcRouterIr, TrpcRuntimeRefs};
use alloyc_air::{StringDispatchMode, TargetProfile};
use alloyc_codegen_js::js_string_literal;
use std::collections::BTreeSet;

/// Runtime helper capability tags for tree-shaken inline runtime emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TrpcRuntimeFeature {
    TrpcError,
    MethodError,
    NotFoundError,
    ParseInput,
    ParseOutput,
    RunStages,
    HandleFetch,
    MakeCallerFactory,
}

/// Output of emitting a single tRPC router dispatcher.
#[derive(Debug, Clone)]
pub struct EmittedTrpcDispatch {
    pub dispatch_fn_decl: String,
    pub used_runtime: BTreeSet<TrpcRuntimeFeature>,
}

struct CaseEmitCtx<'a> {
    refs: &'a TrpcRuntimeRefs,
    prefix: &'a str,
    used: &'a mut BTreeSet<TrpcRuntimeFeature>,
    hoisted_stage_decls: &'a mut Vec<String>,
}

fn emit_fast_no_input_case(
    proc_ir: &ProcedureIr,
    output_stages: &[&str],
    ctx: &mut CaseEmitCtx<'_>,
    lines: &mut Vec<String>,
) {
    let path_lit = js_string_literal(&proc_ir.path);
    let kind_lit = js_string_literal(proc_ir.kind.as_str());
    let v_ctx = format!("{}_ctx", ctx.prefix);
    let v_out = format!("{}_out", ctx.prefix);

    if output_stages.is_empty() {
        lines.push(format!(
            "      return await ({})({{ ctx: {v_ctx}, input: undefined, path: {path_lit}, type: {kind_lit} }});",
            proc_ir.resolver_expr_src
        ));
    } else {
        ctx.used.insert(TrpcRuntimeFeature::ParseOutput);
        lines.push(format!(
            "      let {v_out} = await ({})({{ ctx: {v_ctx}, input: undefined, path: {path_lit}, type: {kind_lit} }});",
            proc_ir.resolver_expr_src
        ));
        for schema_src in output_stages {
            lines.push(format!(
                "      {v_out} = await {}(({schema_src}), {v_out});",
                ctx.refs.parse_output
            ));
        }
        lines.push(format!("      return {v_out};"));
    }
}

fn emit_fast_with_input_case(
    proc_ir: &ProcedureIr,
    input_stages: &[&str],
    output_stages: &[&str],
    ctx: &mut CaseEmitCtx<'_>,
    lines: &mut Vec<String>,
) {
    let path_lit = js_string_literal(&proc_ir.path);
    let kind_lit = js_string_literal(proc_ir.kind.as_str());
    let p = ctx.prefix;
    let v_ctx = format!("{p}_ctx");
    let v_get_raw = format!("{p}_getRaw");
    let v_raw = format!("{p}_raw");
    let v_in = format!("{p}_in");
    let v_out = format!("{p}_out");
    let v_r0 = format!("{p}_r0");
    let v_i0 = format!("{p}_i0");

    ctx.used.insert(TrpcRuntimeFeature::ParseInput);
    lines.push(format!("      const {v_r0} = {v_get_raw}();"));
    lines.push(format!(
        "      const {v_raw} = {v_r0} && typeof {v_r0}.then === \"function\" ? await {v_r0} : {v_r0};"
    ));
    lines.push(format!(
        "      const {v_i0} = {}(({}), {v_raw});",
        ctx.refs.parse_input, input_stages[0]
    ));
    lines.push(format!(
        "      let {v_in} = {v_i0} && typeof {v_i0}.then === \"function\" ? await {v_i0} : {v_i0};"
    ));

    for (idx, schema_src) in input_stages.iter().enumerate().skip(1) {
        let v_ik = format!("{p}_i{idx}");
        lines.push(format!(
            "      const {v_ik} = {}(({schema_src}), {v_raw}, {v_in});",
            ctx.refs.parse_input
        ));
        lines.push(format!(
            "      {v_in} = {v_ik} && typeof {v_ik}.then === \"function\" ? await {v_ik} : {v_ik};"
        ));
    }

    if output_stages.is_empty() {
        lines.push(format!(
            "      return ({})({{ ctx: {v_ctx}, input: {v_in}, path: {path_lit}, type: {kind_lit} }});",
            proc_ir.resolver_expr_src
        ));
    } else {
        ctx.used.insert(TrpcRuntimeFeature::ParseOutput);
        let v_o0 = format!("{p}_o0");
        lines.push(format!(
            "      const {v_o0} = ({})({{ ctx: {v_ctx}, input: {v_in}, path: {path_lit}, type: {kind_lit} }});",
            proc_ir.resolver_expr_src
        ));
        lines.push(format!(
            "      let {v_out} = {v_o0} && typeof {v_o0}.then === \"function\" ? await {v_o0} : {v_o0};"
        ));
        for (oi, schema_src) in output_stages.iter().enumerate() {
            let v_ok = format!("{p}_os{oi}");
            lines.push(format!(
                "      const {v_ok} = {}(({schema_src}), {v_out});",
                ctx.refs.parse_output
            ));
            lines.push(format!(
                "      {v_out} = {v_ok} && typeof {v_ok}.then === \"function\" ? await {v_ok} : {v_ok};"
            ));
        }
        lines.push(format!("      return {v_out};"));
    }
}

fn emit_procedure_case(
    proc_ir: &ProcedureIr,
    proc_idx: usize,
    case_label: &str,
    ctx: &mut CaseEmitCtx<'_>,
) -> String {
    let path_lit = js_string_literal(&proc_ir.path);
    let kind_lit = js_string_literal(proc_ir.kind.as_str());
    let expected_method = proc_ir.kind.expected_http_method();
    let v_ctx = format!("{}_ctx", ctx.prefix);
    let v_get_raw = format!("{}_getRaw", ctx.prefix);
    let v_method = format!("{}_method", ctx.prefix);

    ctx.used.insert(TrpcRuntimeFeature::MethodError);
    let mut lines = vec![
        format!("    case {case_label}: {{"),
        format!(
            "      if ({v_method} !== null && {v_method} !== \"{expected_method}\") throw {}({v_method}, {kind_lit}, {path_lit});",
            ctx.refs.method_error
        ),
    ];

    if !proc_ir.has_middleware {
        let input_stages: Vec<&str> = proc_ir
            .stages
            .iter()
            .filter_map(|s| match s {
                ProcedureStageIr::Input { schema_expr_src } => Some(schema_expr_src.as_str()),
                ProcedureStageIr::Middleware { .. } | ProcedureStageIr::Output { .. } => None,
            })
            .collect();
        let output_stages: Vec<&str> = proc_ir
            .stages
            .iter()
            .filter_map(|s| match s {
                ProcedureStageIr::Output { schema_expr_src } => Some(schema_expr_src.as_str()),
                ProcedureStageIr::Middleware { .. } | ProcedureStageIr::Input { .. } => None,
            })
            .collect();

        if input_stages.is_empty() {
            emit_fast_no_input_case(proc_ir, &output_stages, ctx, &mut lines);
        } else {
            emit_fast_with_input_case(proc_ir, &input_stages, &output_stages, ctx, &mut lines);
        }
    } else {
        ctx.used.insert(TrpcRuntimeFeature::RunStages);
        let stage_exprs: Vec<String> = proc_ir
            .stages
            .iter()
            .map(|stage| match stage {
                ProcedureStageIr::Middleware { fn_expr_src } => format!("[\"m\", ({fn_expr_src})]"),
                ProcedureStageIr::Input { schema_expr_src } => {
                    format!("[\"i\", ({schema_expr_src})]")
                }
                ProcedureStageIr::Output { schema_expr_src } => {
                    format!("[\"o\", ({schema_expr_src})]")
                }
            })
            .collect();
        let st_var = format!("{}_st{proc_idx}", ctx.prefix);
        ctx.hoisted_stage_decls.push(format!("var {st_var};"));
        lines.push(format!(
            "      return await {}({st_var} ?? ({st_var} = [{}]), ({}), {v_ctx}, {v_get_raw}, {path_lit}, {kind_lit});",
            ctx.refs.run_stages,
            stage_exprs.join(", "),
            proc_ir.resolver_expr_src
        ));
    }

    lines.push("    }".to_string());
    lines.join("\n")
}

/// Emit a target-specialized O(1) procedure dispatcher for a statically analyzed tRPC router.
pub fn emit_trpc_dispatch(
    ir: &TrpcRouterIr,
    fn_name: &str,
    refs: &TrpcRuntimeRefs,
    safe_prefix: &str,
    target: &TargetProfile,
) -> EmittedTrpcDispatch {
    let mut used = BTreeSet::new();
    used.insert(TrpcRuntimeFeature::NotFoundError);

    let v_path = format!("{safe_prefix}_path");
    let v_ctx = format!("{safe_prefix}_ctx");
    let v_get_raw = format!("{safe_prefix}_getRaw");
    let v_method = format!("{safe_prefix}_method");

    let mut hoisted_stage_decls: Vec<String> = Vec::new();
    let use_int_table = !matches!(target.string_dispatch_mode, StringDispatchMode::Native)
        && ir.procedures.len() >= target.string_dispatch_threshold;

    let switch_expr = if use_int_table {
        let tbl_var = format!("{fn_name}_pt");
        hoisted_stage_decls.push(format!("var {tbl_var};"));
        match target.string_dispatch_mode {
            StringDispatchMode::Native => v_path.clone(),
            StringDispatchMode::MapIntSwitch => {
                let pairs: Vec<String> = ir
                    .procedures
                    .iter()
                    .enumerate()
                    .map(|(idx, p)| format!("[{}, {idx}]", js_string_literal(&p.path)))
                    .collect();
                format!(
                    "({tbl_var} ?? ({tbl_var} = new Map([{}]))).get({v_path})",
                    pairs.join(", ")
                )
            }
            StringDispatchMode::NullProtoIntSwitch => {
                let props: Vec<String> = ir
                    .procedures
                    .iter()
                    .enumerate()
                    .map(|(idx, p)| {
                        let key = if p.path == "__proto__" {
                            "[\"__proto__\"]".to_string()
                        } else {
                            js_string_literal(&p.path)
                        };
                        format!("{key}: {idx}")
                    })
                    .collect();
                format!(
                    "({tbl_var} ?? ({tbl_var} = Object.assign(Object.create(null), {{ {} }})))[{v_path}]",
                    props.join(", ")
                )
            }
        }
    } else {
        v_path.clone()
    };

    let mut cases = Vec::with_capacity(ir.procedures.len());
    {
        let mut case_ctx = CaseEmitCtx {
            refs,
            prefix: safe_prefix,
            used: &mut used,
            hoisted_stage_decls: &mut hoisted_stage_decls,
        };
        for (idx, proc_ir) in ir.procedures.iter().enumerate() {
            let label = if use_int_table {
                idx.to_string()
            } else {
                js_string_literal(&proc_ir.path)
            };
            cases.push(emit_procedure_case(proc_ir, idx, &label, &mut case_ctx));
        }
    }

    let mut decl_lines = hoisted_stage_decls;
    decl_lines.push(format!(
        "async function {fn_name}({v_path}, {v_ctx}, {v_get_raw}, {v_method}) {{"
    ));
    decl_lines.push(format!("  switch ({switch_expr}) {{"));
    decl_lines.extend(cases);
    decl_lines.push("    default:".to_string());
    decl_lines.push(format!("      throw {}({v_path});", refs.not_found_error));
    decl_lines.push("  }".to_string());
    decl_lines.push("}".to_string());
    let type_props: Vec<String> = ir
        .procedures
        .iter()
        .map(|p| {
            let key = if p.path == "__proto__" {
                "[\"__proto__\"]".to_string()
            } else {
                js_string_literal(&p.path)
            };
            format!("{key}: {}", js_string_literal(p.kind.as_str()))
        })
        .collect();
    decl_lines.push(format!(
        "{fn_name}._t = Object.assign(Object.create(null), {{ {} }});",
        type_props.join(", ")
    ));

    EmittedTrpcDispatch {
        dispatch_fn_decl: decl_lines.join("\n"),
        used_runtime: used,
    }
}

/// Emit a compiled `fetchRequestHandler(...)` call expression targeting the compiled dispatcher.
pub fn emit_trpc_fetch_call(
    opts_expr_src: &str,
    dispatch_fn_name: &str,
    is_dev: IsDevSetting,
    refs: &TrpcRuntimeRefs,
) -> String {
    let is_dev_lit = match is_dev {
        IsDevSetting::Env => "\"env\"",
        IsDevSetting::Bool(true) => "true",
        IsDevSetting::Bool(false) => "false",
    };
    format!(
        "{}({opts_expr_src}, {dispatch_fn_name}, {is_dev_lit})",
        refs.handle_fetch
    )
}

/// Emit a compiled `createCallerFactory(router)` expression targeting the compiled dispatcher.
pub fn emit_trpc_caller_factory(
    ir: &TrpcRouterIr,
    dispatch_fn_name: &str,
    refs: &TrpcRuntimeRefs,
) -> String {
    let segs: Vec<&Vec<String>> = ir.procedures.iter().map(|p| &p.path_segments).collect();
    let path_list_lit = serde_json::to_string(&segs).unwrap_or_else(|_| "[]".to_string());
    format!(
        "{}({dispatch_fn_name}, {path_list_lit})",
        refs.make_caller_factory
    )
}

/// Emit the exact tree-shaken inline zero-dependency tRPC runtime helpers required by `used`.
pub fn emit_trpc_runtime(
    refs: &TrpcRuntimeRefs,
    prefix: &str,
    used: &BTreeSet<TrpcRuntimeFeature>,
) -> String {
    if used.is_empty() {
        return String::new();
    }

    let need_error_class = used.contains(&TrpcRuntimeFeature::TrpcError)
        || used.contains(&TrpcRuntimeFeature::MethodError)
        || used.contains(&TrpcRuntimeFeature::NotFoundError)
        || used.contains(&TrpcRuntimeFeature::ParseInput)
        || used.contains(&TrpcRuntimeFeature::ParseOutput)
        || used.contains(&TrpcRuntimeFeature::RunStages)
        || used.contains(&TrpcRuntimeFeature::HandleFetch)
        || used.contains(&TrpcRuntimeFeature::MakeCallerFactory);

    let need_to_err = used.contains(&TrpcRuntimeFeature::RunStages)
        || used.contains(&TrpcRuntimeFeature::HandleFetch)
        || used.contains(&TrpcRuntimeFeature::MakeCallerFactory);

    let need_parse_input = used.contains(&TrpcRuntimeFeature::ParseInput)
        || used.contains(&TrpcRuntimeFeature::RunStages);
    let need_parse_output = used.contains(&TrpcRuntimeFeature::ParseOutput)
        || used.contains(&TrpcRuntimeFeature::RunStages);
    let need_schema_helpers = need_parse_input || need_parse_output;
    let need_thenable = need_schema_helpers || used.contains(&TrpcRuntimeFeature::HandleFetch);

    let mut parts: Vec<String> = Vec::new();

    if need_error_class {
        emit_error_class(&mut parts, refs);
    }
    if need_to_err {
        emit_to_trpc_error(&mut parts, refs);
    }
    if used.contains(&TrpcRuntimeFeature::MethodError) {
        parts.push(format!(
            "function {m}(t,k,p){{const e=new {err}({{code:\"METHOD_NOT_SUPPORTED\",message:`Unsupported ${{t}}-request to ${{k}} procedure at path \"${{p}}\"`}});e._allow=k===\"query\"?\"GET\":\"POST\";e._procType=k;return e}}",
            m = refs.method_error,
            err = refs.trpc_error
        ));
    }
    if used.contains(&TrpcRuntimeFeature::NotFoundError) {
        parts.push(format!(
            "function {nf}(p){{const e=new {err}({{code:\"NOT_FOUND\",message:`No procedure found on path \"${{p}}\"`}});e._procType=\"unknown\";return e}}",
            nf = refs.not_found_error,
            err = refs.trpc_error
        ));
    }
    if need_thenable {
        parts.push(format!(
            "function {prefix}_isThen(v){{return v!==null&&(typeof v===\"object\"||typeof v===\"function\")&&typeof v.then===\"function\"}}"
        ));
    }
    if need_schema_helpers {
        emit_schema_runtime(&mut parts, refs, prefix, need_parse_input, need_parse_output);
    }
    if used.contains(&TrpcRuntimeFeature::RunStages) {
        emit_run_stages_runtime(&mut parts, refs, prefix);
    }
    if used.contains(&TrpcRuntimeFeature::HandleFetch) {
        emit_handle_fetch_runtime(&mut parts, refs, prefix);
    }
    if used.contains(&TrpcRuntimeFeature::MakeCallerFactory) {
        emit_caller_factory_runtime(&mut parts, refs);
    }

    parts.join("\n")
}

fn emit_error_class(parts: &mut Vec<String>, refs: &TrpcRuntimeRefs) {
    parts.push(format!(
        "class {err} extends Error{{\
constructor(o){{\
const m=o.message??(o.cause instanceof Error?o.cause.message:undefined)??o.code;\
super(m);\
this.name=\"TRPCError\";\
this.code=o.code;\
if(o.cause!==undefined)this.cause=o.cause;\
}}\
}}",
        err = refs.trpc_error
    ));
}

fn emit_to_trpc_error(parts: &mut Vec<String>, refs: &TrpcRuntimeRefs) {
    parts.push(format!(
        "function {to}(e){{\
if(e instanceof {err})return e;\
if(e!==null&&typeof e===\"object\"&&e.name===\"TRPCError\"&&typeof e.code===\"string\"){{\
const w=new {err}({{code:e.code,...(e.message!==undefined?{{message:e.message}}:{{}}),...(e.cause!==undefined?{{cause:e.cause}}:{{}})}});\
if(typeof e.stack===\"string\")w.stack=e.stack;\
if(typeof e._allow===\"string\")w._allow=e._allow;\
if(e._procType!==undefined)w._procType=e._procType;\
return w;\
}}\
if(e instanceof Error){{\
const w=new {err}({{code:\"INTERNAL_SERVER_ERROR\",message:e.message,cause:e}});\
if(typeof e.stack===\"string\")w.stack=e.stack;\
return w;\
}}\
return new {err}({{code:\"INTERNAL_SERVER_ERROR\",message:typeof e===\"string\"?e:\"Unknown error\",cause:e}});\
}}",
        to = refs.to_trpc_error,
        err = refs.trpc_error
    ));
}

fn emit_schema_runtime(
    parts: &mut Vec<String>,
    refs: &TrpcRuntimeRefs,
    prefix: &str,
    need_input: bool,
    need_output: bool,
) {
    parts.push(format!(
        "function {prefix}_finStd(r){{\
if(r!==null&&typeof r===\"object\"&&\"issues\" in r&&r.issues){{\
const i=r.issues;\
throw new Error(typeof i===\"string\"?i:JSON.stringify(i,null,2));\
}}\
return r.value;\
}}\
function {prefix}_runSch(s,raw){{\
if(typeof s===\"function\")return s(raw);\
if(s!==null&&typeof s===\"object\"){{\
const st=s[\"~standard\"];\
if(st!==null&&typeof st===\"object\"&&typeof st.validate===\"function\"){{\
if(st.vendor===\"zod\"){{if(typeof s.is===\"function\"&&typeof s.parse===\"function\")return s.parse(raw);if(typeof s.parseAsync===\"function\")return s.parseAsync(raw)}}\
const m=st.validate(raw);\
return {prefix}_isThen(m)?m.then({prefix}_finStd):{prefix}_finStd(m);\
}}\
if(typeof s.parseAsync===\"function\")return s.parseAsync(raw);\
if(typeof s.parse===\"function\")return s.parse(raw);\
if(typeof s.validateSync===\"function\")return s.validateSync(raw);\
if(typeof s.create===\"function\")return s.create(raw);\
if(typeof s.assert===\"function\"){{s.assert(raw);return raw;}}\
}}\
throw new Error(\"Unsupported schema parser\");\
}}"
    ));

    if need_input {
        parts.push(format!(
            "function {prefix}_isPlain(v){{if(v===null||typeof v!==\"object\")return false;const p=Object.getPrototypeOf(v);return p===Object.prototype||p===null}}\
function {prefix}_finIn(p,prev){{return prev!==undefined&&{prefix}_isPlain(prev)&&{prefix}_isPlain(p)?{{...prev,...p}}:p}}\
function {prefix}_wrapIn(e){{if(e instanceof {err}||(e!==null&&typeof e===\"object\"&&e.name===\"TRPCError\"&&typeof e.code===\"string\"))throw e;throw new {err}({{code:\"BAD_REQUEST\",message:e instanceof Error?e.message:String(e),cause:e}})}}\
function {pi}(s,raw,prev){{\
let r;try{{r={prefix}_runSch(s,raw)}}catch(e){{{prefix}_wrapIn(e)}}\
if({prefix}_isThen(r))return r.then(p=>{prefix}_finIn(p,prev),e=>{prefix}_wrapIn(e));\
return {prefix}_finIn(r,prev);\
}}",
            err = refs.trpc_error,
            pi = refs.parse_input
        ));
    }

    if need_output {
        parts.push(format!(
            "function {prefix}_wrapOut(e){{if(e instanceof {err}||(e!==null&&typeof e===\"object\"&&e.name===\"TRPCError\"&&typeof e.code===\"string\"))throw e;throw new {err}({{code:\"INTERNAL_SERVER_ERROR\",message:\"Output validation failed\",cause:e}})}}\
function {po}(s,val){{\
let r;try{{r={prefix}_runSch(s,val)}}catch(e){{{prefix}_wrapOut(e)}}\
if({prefix}_isThen(r))return r.then(undefined,e=>{prefix}_wrapOut(e));\
return r;\
}}",
            err = refs.trpc_error,
            po = refs.parse_output
        ));
    }
}

fn emit_run_stages_runtime(parts: &mut Vec<String>, refs: &TrpcRuntimeRefs, prefix: &str) {
    parts.push(format!(
        "const {prefix}_MK=\"middlewareMarker\";\
async function {rs}(stages,resolver,initCtx,getRawInput,path,type){{\
let rp=null;\
const memoRaw=()=>{{if(!rp)rp=Promise.resolve().then(()=>getRawInput());return rp}};\
async function callAt(idx,ctx,input,hasIn){{\
if(idx>=stages.length){{\
try{{const data=await resolver({{ctx,input,path,type}});return{{ok:true,data,marker:{prefix}_MK}}}}catch(e){{return{{ok:false,error:{to}(e),marker:{prefix}_MK}}}}\
}}\
const st=stages[idx],tag=st[0];\
if(tag===\"i\"){{\
try{{const raw=await memoRaw();const ni=await {pi}(st[1],raw,hasIn?input:undefined);return await callAt(idx+1,ctx,ni,true)}}catch(e){{return{{ok:false,error:{to}(e),marker:{prefix}_MK}}}}\
}}\
if(tag===\"o\"){{\
const res=await callAt(idx+1,ctx,input,hasIn);\
if(!res.ok)return res;\
try{{const out=await {po}(st[1],res.data);return{{ok:true,data:out,marker:{prefix}_MK}}}}catch(e){{return{{ok:false,error:{to}(e),marker:{prefix}_MK}}}}\
}}\
const mw=st[1];\
try{{\
const result=await mw({{\
ctx,type,path,input,getRawInput:memoRaw,meta:undefined,\
next:(no)=>{{\
let nc=ctx;\
if(no&&\"ctx\" in no&&no.ctx!==undefined){{\
if(ctx!==null&&typeof ctx===\"object\"&&no.ctx!==null&&typeof no.ctx===\"object\")nc={{...ctx,...no.ctx}};\
else nc=no.ctx;\
}}\
const ni=no&&\"input\" in no?no.input:input;\
const nh=hasIn||Boolean(no&&\"input\" in no);\
return callAt(idx+1,nc,ni,nh);\
}}\
}});\
if(result!==null&&typeof result===\"object\"&&\"ok\" in result&&result.marker==={prefix}_MK)return result;\
return{{ok:false,error:new {err}({{code:\"INTERNAL_SERVER_ERROR\"}}),marker:{prefix}_MK}};\
}}catch(e){{return{{ok:false,error:{to}(e),marker:{prefix}_MK}}}}\
}}\
const fr=await callAt(0,initCtx,undefined,false);\
if(!fr.ok)throw fr.error??new {err}({{code:\"INTERNAL_SERVER_ERROR\"}});\
return fr.data;\
}}",
        rs = refs.run_stages,
        to = refs.to_trpc_error,
        pi = refs.parse_input,
        po = refs.parse_output,
        err = refs.trpc_error
    ));
}

fn emit_handle_fetch_runtime(parts: &mut Vec<String>, refs: &TrpcRuntimeRefs, prefix: &str) {
    parts.push(format!(
        "const {prefix}_EC={{\
PARSE_ERROR:-32700,BAD_REQUEST:-32600,INTERNAL_SERVER_ERROR:-32603,NOT_IMPLEMENTED:-32603,\
BAD_GATEWAY:-32603,SERVICE_UNAVAILABLE:-32603,GATEWAY_TIMEOUT:-32603,UNAUTHORIZED:-32001,\
PAYMENT_REQUIRED:-32002,FORBIDDEN:-32003,NOT_FOUND:-32004,METHOD_NOT_SUPPORTED:-32005,\
TIMEOUT:-32008,CONFLICT:-32009,PRECONDITION_FAILED:-32012,PAYLOAD_TOO_LARGE:-32013,\
UNSUPPORTED_MEDIA_TYPE:-32015,UNPROCESSABLE_CONTENT:-32022,PRECONDITION_REQUIRED:-32028,\
TOO_MANY_REQUESTS:-32029,CLIENT_CLOSED_REQUEST:-32099}};\
const {prefix}_HS={{\
PARSE_ERROR:400,BAD_REQUEST:400,INTERNAL_SERVER_ERROR:500,NOT_IMPLEMENTED:501,\
BAD_GATEWAY:502,SERVICE_UNAVAILABLE:503,GATEWAY_TIMEOUT:504,UNAUTHORIZED:401,\
PAYMENT_REQUIRED:402,FORBIDDEN:403,NOT_FOUND:404,METHOD_NOT_SUPPORTED:405,\
TIMEOUT:408,CONFLICT:409,PRECONDITION_FAILED:412,PAYLOAD_TOO_LARGE:413,\
UNSUPPORTED_MEDIA_TYPE:415,UNPROCESSABLE_CONTENT:422,PRECONDITION_REQUIRED:428,\
TOO_MANY_REQUESTS:429,CLIENT_CLOSED_REQUEST:499}};\
function {prefix}_isDev(m){{if(typeof m===\"boolean\")return m;const p=globalThis.process;return p?.env?.NODE_ENV!==\"production\"}}\
function {prefix}_fmtErr(e,path,isDev){{\
const hs=Object.hasOwn({prefix}_HS,e.code)?{prefix}_HS[e.code]:500;\
const jc=Object.hasOwn({prefix}_EC,e.code)?{prefix}_EC[e.code]:-32603;\
const data={{code:e.code,httpStatus:hs}};\
if(isDev&&typeof e.stack===\"string\")data.stack=e.stack;\
if(path!==undefined)data.path=path;\
return{{httpStatus:hs,payload:{{error:{{message:e.message,code:jc,data}}}}}};\
}}\
function {prefix}_extPath(pn,ep){{\
const ce=ep.endsWith(\"/\")?ep.slice(0,-1):ep;\
let r=pn;\
if(ce.length>0&&r.startsWith(ce))r=r.slice(ce.length);\
if(r.startsWith(\"/\"))r=r.slice(1);\
if(r.endsWith(\"/\"))r=r.slice(0,-1);\
return r;\
}}\
const {prefix}_JH={{\"content-type\":\"application/json\",vary:\"trpc-accept, accept\"}};\
let {prefix}_JI;\
function {prefix}_rawJsonRes(s,st,rh,allow){{\
if(rh===null&&!allow)return new Response(s,st===200?({prefix}_JI??=({{status:200,headers:new Headers({prefix}_JH)}})):{{status:st,headers:{prefix}_JH}});\
const h=rh??new Headers();\
if(!h.has(\"content-type\"))h.set(\"content-type\",\"application/json\");\
if(!h.has(\"vary\"))h.set(\"vary\",\"trpc-accept, accept\");\
if(allow&&!h.has(\"allow\"))h.set(\"allow\",allow);\
return new Response(s,{{status:st,headers:h}});\
}}\
function {prefix}_jsonRes(body,st,rh,allow){{return {prefix}_rawJsonRes(JSON.stringify(body),st,rh,allow)}}\
function {prefix}_okRes(d,rh){{\
let s;\
if(d===undefined)s='{{\"result\":{{}}}}';\
else if(d===null)s='{{\"result\":{{\"data\":null}}}}';\
else{{const t=typeof d;\
if(t===\"string\")s='{{\"result\":{{\"data\":'+JSON.stringify(d)+'}}}}';\
else if(t===\"number\")s=Number.isFinite(d)?'{{\"result\":{{\"data\":'+d+'}}}}':'{{\"result\":{{\"data\":null}}}}';\
else if(t===\"boolean\")s=d?'{{\"result\":{{\"data\":true}}}}':'{{\"result\":{{\"data\":false}}}}';\
else s=JSON.stringify({{result:{{data:d}}}});}}\
return {prefix}_rawJsonRes(s,200,rh);\
}}\
function {prefix}_parseCp(s,errCls){{\
let p;\
try{{p=JSON.parse(s)}}catch(cause){{throw new errCls({{code:\"PARSE_ERROR\",message:\"Not JSON-parsable query params\",cause}})}}\
if(p===null)return null;\
if(Object.prototype.toString.call(p)!==\"[object Object]\")throw new errCls({{code:\"PARSE_ERROR\",message:\"Invalid connection params shape\"}});\
for(const v of Object.values(p))if(typeof v!==\"string\")throw new errCls({{code:\"PARSE_ERROR\",message:\"Invalid connection params shape\"}});\
return p;\
}}\
function {prefix}_getAc(h){{const ta=h.get(\"trpc-accept\");if(ta!==null)return ta;const a=h.get(\"accept\");return a!==null&&a.split(\",\").some(t=>t.trim()===\"application/jsonl\")?\"application/jsonl\":null}}\
function {prefix}_jsonlStream(items,onErr,fmtErr){{\
let cnt=0,active=0,closed=false,ctrl=null;const enc=new TextEncoder();\
function isPlain(v){{if(typeof v!==\"object\"||v===null)return false;const p=Object.getPrototypeOf(v);return p===null||p===Object.prototype}}\
function isAIter(v){{return typeof v===\"object\"&&v!==null&&Symbol.asyncIterator in v}}\
function maybeClose(){{if(!closed&&active===0){{closed=true;ctrl.close()}}}}\
function emitLine(build){{const pend=[];const s=JSON.stringify(build(pend))+\"\\n\";if(!closed)ctrl.enqueue(enc.encode(s));for(const fn of pend){{active++;fn()}}}}\
function regProm(p,pth,pend){{const id=cnt++;pend.push(async()=>{{try{{const v=await p;emitLine(ch=>[id,0,encode(v,pth,ch)])}}catch(e){{onErr(e,pth);emitLine(()=>[id,1,fmtErr(e,pth)])}}finally{{active--;maybeClose()}}}});return id}}\
function regAIter(itb,pth,pend){{const id=cnt++;pend.push(async()=>{{const it=itb[Symbol.asyncIterator]();try{{while(true){{const n=await it.next();if(n.done){{emitLine(ch=>[id,0,encode(n.value,pth,ch)]);break}}emitLine(ch=>[id,1,encode(n.value,pth,ch)])}}}}catch(e){{onErr(e,pth);emitLine(()=>[id,2,fmtErr(e,pth)])}}finally{{try{{if(it.return)await it.return()}}catch{{}}active--;maybeClose()}}}});return id}}\
function encAsync(v,pth,pend){{if({prefix}_isThen(v))return[0,regProm(v,pth,pend)];if(isAIter(v))return[1,regAIter(v,pth,pend)];return null}}\
function encode(v,pth,pend){{if(v===undefined)return[[]];const r=encAsync(v,pth,pend);if(r)return[[0],[null,...r]];if(!isPlain(v))return[[v]];const o=Object.create(null),av=[];for(const[k,x]of Object.entries(v)){{const tr=encAsync(x,[...pth,k],pend);if(!tr)o[k]=x;else{{o[k]=0;av.push([k,...tr])}}}}return[[o],...av]}}\
return new ReadableStream({{start(c){{ctrl=c;emitLine(ch=>{{const head=Object.create(null);for(let i=0;i<items.length;i++)head[String(i)]=encode(items[i],[i],ch);return head}});maybeClose()}}}});\
}}\
class {prefix}_CtxOpts{{\
constructor(req,ib,rp,ps,rt,ac,cp){{this.req=req;this._resHeaders=null;this._info=null;this._ib=ib;this._rp=rp;this._ps=ps;this._rt=rt;this._ac=ac;this._cp=cp}}\
get resHeaders(){{return this._resHeaders??(this._resHeaders=new Headers())}}\
get info(){{\
if(!this._info){{\
const req=this.req;let cu=null;\
this._info={{isBatchCall:this._ib,calls:this._ps??[this._rp],accept:this._ac,type:this._rt,connectionParams:this._cp,signal:req.signal,get url(){{if(!cu)cu=new URL(req.url);return cu}}}};\
}}\
return this._info;\
}}\
}}"
    ));

    parts.push(format!(
        "async function {hf}(opts,dispatch,isDevMode){{\
const req=opts.req,method=req.method.toUpperCase();\
if(method===\"HEAD\")return new Response(null,{{status:204}});\
const ru=req.url,hi=ru.indexOf(\"#\"),ue=hi===-1?ru.length:hi,pe=ru.indexOf(\"://\"),ps=pe===-1?0:ru.indexOf(\"/\",pe+3);\
let pn=\"/\",q=null;\
if(ps!==-1&&ps<ue){{const qi=ru.indexOf(\"?\",ps);if(qi===-1||qi>=ue)pn=ru.slice(ps,ue);else{{pn=ru.slice(ps,qi);q=new URLSearchParams(ru.slice(qi,ue))}}}}\
const rawRp={prefix}_extPath(pn,opts.endpoint);\
const isDev={prefix}_isDev(isDevMode);\
const ac={prefix}_getAc(req.headers),isStream=ac===\"application/jsonl\";\
const failInfo=(e)=>{{opts.onError?.({{error:e,type:\"unknown\",path:undefined,input:undefined,ctx:undefined,req}});const f={prefix}_fmtErr(e,undefined,isDev);return {prefix}_jsonRes(f.payload,f.httpStatus,null)}};\
let rp=rawRp;\
if(rawRp.includes(\"%\")){{try{{rp=decodeURIComponent(rawRp)}}catch(cause){{return failInfo(new {err}({{code:\"BAD_REQUEST\",message:`Invalid URL-encoding in path \"${{rawRp}}\"`,cause}}))}}}}\
if(method!==\"GET\"){{\
const ct=req.headers.get(\"content-type\");\
if(!ct)return failInfo(new {err}({{code:\"UNSUPPORTED_MEDIA_TYPE\",message:\"Missing content-type header\"}}));\
if(ct.toLowerCase().split(\";\",1)[0].trim()!==\"application/json\")return failInfo(new {err}({{code:\"UNSUPPORTED_MEDIA_TYPE\",message:`Unsupported content-type \"${{ct}}`}}));\
}}\
const ib=q?.get(\"batch\")===\"1\";\
const paths=ib?rp.split(\",\"):null;\
if(ib&&typeof opts.maxBatchSize===\"number\"&&paths.length>opts.maxBatchSize)return failInfo(new {err}({{code:\"BAD_REQUEST\",message:\"Batch call exceeds maximum size\"}}));\
const pt=dispatch._t,calls=paths??[rp];\
let reqType=\"unknown\";\
if(pt){{\
const ts=[];\
for(let i=0;i<calls.length;i++){{const t=pt[calls[i]];if(t&&!ts.includes(t))ts.push(t)}}\
if(ts.length>1)return failInfo(new {err}({{code:\"BAD_REQUEST\",message:`Cannot mix procedure types in call: ${{ts.join(\", \")}}`}}));\
if(ts.length===1)reqType=ts[0];\
}}else{{reqType=method===\"GET\"?\"query\":method===\"POST\"?\"mutation\":\"unknown\"}}\
let connParams=null;\
if(q){{const cps=q.get(\"connectionParams\");if(cps!==null){{try{{connParams={prefix}_parseCp(cps,{err})}}catch(e){{return failInfo({to}(e))}}}}}}\
const allowBatch=opts.allowBatching??opts.batching?.enabled??true;\
if(ib&&allowBatch===false)return failInfo(new {err}({{code:\"BAD_REQUEST\",message:\"Batching is not enabled on the server\"}}));\
if(isStream&&!ib)return failInfo(new {err}({{code:\"BAD_REQUEST\",message:\"Streaming requests must be batched (you can do a batch of 1)\"}}));\
let co=null,ctx={{}};\
if(opts.createContext){{\
co=new {prefix}_CtxOpts(req,ib,rp,paths,reqType,ac,connParams);\
try{{const mc=opts.createContext(co);ctx={prefix}_isThen(mc)?await mc:mc}}catch(e){{\
const te={to}(e);\
opts.onError?.({{error:te,type:\"unknown\",path:undefined,input:undefined,ctx,req}});\
const f={prefix}_fmtErr(te,undefined,isDev);\
return {prefix}_jsonRes(paths?paths.map(()=>f.payload):f.payload,f.httpStatus,co._resHeaders);\
}}\
}}\
const rh=co?co._resHeaders:null;\
let pbl=false,pbp=null,pbs=undefined;\
function loadBody(){{\
if(pbl)return pbs;\
if(method===\"GET\"){{\
try{{const ip=q?.get(\"input\")??null;pbs=ip===null||ip.length===0?undefined:JSON.parse(ip);pbl=true;return pbs}}catch(e){{throw new {err}({{code:\"BAD_REQUEST\",message:e instanceof Error?e.message:\"Unable to parse JSON input\",cause:e}})}}\
}}\
if(!pbp){{\
pbp=req.text().then(t=>{{try{{pbs=t.length===0?undefined:JSON.parse(t);pbl=true;return pbs}}catch(e){{throw new {err}({{code:\"BAD_REQUEST\",message:e instanceof Error?e.message:\"Unable to parse JSON input\",cause:e}})}}}},e=>{{throw new {err}({{code:\"BAD_REQUEST\",message:e instanceof Error?e.message:\"Unable to parse JSON input\",cause:e}})}});\
}}\
return pbp;\
}}\
if(!ib){{\
try{{const md=dispatch(rp,ctx,loadBody,method);const data={prefix}_isThen(md)?await md:md;return {prefix}_okRes(data,rh)}}catch(e){{\
const te={to}(e);\
opts.onError?.({{error:te,type:te._procType??(method===\"GET\"?\"query\":method===\"POST\"?\"mutation\":\"unknown\"),path:rp,input:pbs,ctx,req}});\
const f={prefix}_fmtErr(te,rp,isDev);\
return {prefix}_jsonRes(f.payload,f.httpStatus,rh,te._allow);\
}}\
}}\
const mkGci=(idx)=>async()=>{{\
const c=await loadBody();\
if(c===undefined)return undefined;\
if(c===null||typeof c!==\"object\"||Array.isArray(c))throw new {err}({{code:\"BAD_REQUEST\",message:'\"input\" needs to be an object when doing a batch call'}});\
const k=String(idx);\
return Object.hasOwn(c,k)?c[k]:undefined;\
}};\
if(isStream){{\
const defType=reqType;\
const h=rh?new Headers(rh):new Headers();\
if(pt){{for(let i=0;i<paths.length;i++){{const t=pt[paths[i]];if(t){{const exp=t===\"mutation\"?\"POST\":\"GET\";if(method!==exp&&!h.has(\"allow\"))h.set(\"allow\",exp)}}}}}}\
const items=paths.map(async(pp,idx)=>{{\
try{{const data=await dispatch(pp,ctx,mkGci(idx),method);return{{result:Promise.resolve({{data:Promise.resolve(data)}})}}}}catch(e){{\
const te={to}(e);\
if(te._allow&&!h.has(\"allow\"))h.set(\"allow\",te._allow);\
opts.onError?.({{error:te,type:te._procType??(pt?.[pp]??defType),path:pp,input:undefined,ctx,req}});\
return {prefix}_fmtErr(te,pp,isDev).payload;\
}}\
}});\
const strm={prefix}_jsonlStream(items,(e,pth)=>{{const te={to}(e),pp=paths[pth[0]];opts.onError?.({{error:te,type:te._procType??(pt?.[pp]??defType),path:pp,input:undefined,ctx,req}})}},(e,pth)=>{{const te={to}(e),pp=paths[pth[0]];return {prefix}_fmtErr(te,pp,isDev).payload.error}});\
if(!h.has(\"content-type\"))h.set(\"content-type\",\"application/json\");\
h.set(\"transfer-encoding\",\"chunked\");\
if(!h.has(\"vary\"))h.set(\"vary\",\"trpc-accept, accept\");\
return new Response(strm,{{status:200,headers:h}});\
}}\
let ah=undefined;\
const results=await Promise.all(paths.map(async(pp,idx)=>{{\
try{{const data=await dispatch(pp,ctx,mkGci(idx),method);return{{httpStatus:200,payload:{{result:{{data}}}}}}}}catch(e){{\
const te={to}(e);\
if(te._allow&&!ah)ah=te._allow;\
opts.onError?.({{error:te,type:te._procType??(method===\"GET\"?\"query\":method===\"POST\"?\"mutation\":\"unknown\"),path:pp,input:undefined,ctx,req}});\
return {prefix}_fmtErr(te,pp,isDev);\
}}\
}}));\
const sts=new Set(),pls=[];\
for(const r of results){{sts.add(r.httpStatus);pls.push(r.payload)}}\
const fs=sts.size===1?(results[0]?.httpStatus??200):207;\
return {prefix}_jsonRes(pls,fs,rh,ah);\
}}",
        hf = refs.handle_fetch,
        err = refs.trpc_error,
        to = refs.to_trpc_error
    ));
}

fn emit_caller_factory_runtime(parts: &mut Vec<String>, refs: &TrpcRuntimeRefs) {
    // Audit #17 P0.9 (`tr4`): native tRPC v11 `createCaller(ctx)` returns a recursive Proxy
    // where unknown paths (`caller.missing`) are callable functions that reject with NOT_FOUND!
    parts.push(format!(
        "function {mc}(dispatch,pathList){{\
return(ctx)=>{{\
const root=Object.create(null);\
for(const segs of pathList){{\
let cur=root;\
for(let i=0;i<segs.length-1;i++){{\
const k=segs[i];\
let nx=Object.hasOwn(cur,k)?cur[k]:undefined;\
if(nx===undefined||typeof nx!==\"object\"||nx===null){{nx=Object.create(null);cur[k]=nx}}\
cur=nx;\
}}\
const leaf=segs[segs.length-1],fp=segs.join(\".\");\
cur[leaf]=(raw)=>{{try{{return Promise.resolve(dispatch(fp,ctx,()=>Promise.resolve(raw),null)).catch(e=>{{throw {to}(e)}})}}catch(e){{return Promise.reject({to}(e))}}}};\
}}\
const wrap=(node,pfx)=>new Proxy(typeof node===\"function\"?node:Object.assign((raw)=>Promise.reject(new {err}({{code:\"NOT_FOUND\",message:`No procedure found on path \"${{pfx}}\"`}})),node),{{\
get(t,k){{if(k===\"then\"||typeof k===\"symbol\")return undefined;if(Object.hasOwn(t,k)){{const v=t[k];return typeof v===\"object\"&&v!==null?wrap(v,pfx?pfx+\".\"+k:k):v}}return wrap(Object.create(null),pfx?pfx+\".\"+k:k)}}\
}});\
return wrap(root,\"\");\
}};\
}}",
        mc = refs.make_caller_factory,
        to = refs.to_trpc_error,
        err = refs.trpc_error,
    ));
}
