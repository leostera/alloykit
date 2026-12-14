//! Pure EffectIR -> zero-eval, zero-generator JS lowering and minimal inline runtime emitter.
//!
//! All Effect JS codegen lives strictly inside `alloyc-adapter-effect` so `alloyc-codegen-js`
//! and `alloyc-air` remain 100% framework-agnostic.

use crate::ir::{
    AllRecordEntry, CatchTagCase, EffectIr, EffectKind, GenStep, LayerIr, MatchIr, RuntimeKey,
    ZipMode,
};
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;

/// Prefixed runtime helper names emitted inline in the compiled bundle.
#[derive(Debug, Clone)]
pub struct RuntimeNames {
    pub fail_cls: String,
    pub die_cls: String,
    pub fail: String,
    pub die: String,
    pub is_fail: String,
    pub unwrap_die: String,
    pub run_sync: String,
    pub run_sync_exit: String,
    pub run_promise: String,
    pub run_promise_exit: String,
    pub tagged_error: String,
    pub parse_err_proto: String,
    pub make_parse_error: String,
    pub schema_fail: String,
    pub schema_throw: String,
    pub unknown_err_proto: String,
    pub unknown_error: String,
    pub parse_std_path: String,
    pub make_standard_schema: String,
    pub exit_is_success: String,
    pub exit_is_failure: String,
}

impl RuntimeNames {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            fail_cls: format!("{prefix}Fail"),
            die_cls: format!("{prefix}Die"),
            fail: format!("{prefix}fail"),
            die: format!("{prefix}die"),
            is_fail: format!("{prefix}isFail"),
            unwrap_die: format!("{prefix}unwrapDie"),
            run_sync: format!("{prefix}runSync"),
            run_sync_exit: format!("{prefix}runSyncExit"),
            run_promise: format!("{prefix}runPromise"),
            run_promise_exit: format!("{prefix}runPromiseExit"),
            tagged_error: format!("{prefix}taggedErr"),
            parse_err_proto: format!("{prefix}ParseErrP"),
            make_parse_error: format!("{prefix}mkParseErr"),
            schema_fail: format!("{prefix}sFail"),
            schema_throw: format!("{prefix}sThrow"),
            unknown_err_proto: format!("{prefix}UnkErrP"),
            unknown_error: format!("{prefix}unkErr"),
            parse_std_path: format!("{prefix}stdPath"),
            make_standard_schema: format!("{prefix}mkStdSchema"),
            exit_is_success: format!("{prefix}exOk"),
            exit_is_failure: format!("{prefix}exFail"),
        }
    }

    pub fn name_for(&self, key: RuntimeKey) -> &str {
        match key {
            RuntimeKey::Fail => &self.fail,
            RuntimeKey::Die => &self.die,
            RuntimeKey::IsFail => &self.is_fail,
            RuntimeKey::UnwrapDie => &self.unwrap_die,
            RuntimeKey::RunSync => &self.run_sync,
            RuntimeKey::RunSyncExit => &self.run_sync_exit,
            RuntimeKey::RunPromise => &self.run_promise,
            RuntimeKey::RunPromiseExit => &self.run_promise_exit,
            RuntimeKey::TaggedError => &self.tagged_error,
            RuntimeKey::SchemaFail => &self.schema_fail,
            RuntimeKey::SchemaThrow => &self.schema_throw,
            RuntimeKey::UnknownError => &self.unknown_error,
            RuntimeKey::MakeStandardSchema => &self.make_standard_schema,
            RuntimeKey::ExitIsSuccess => &self.exit_is_success,
            RuntimeKey::ExitIsFailure => &self.exit_is_failure,
        }
    }
}

/// Mutable state threaded through Effect JS code generation.
pub struct CodegenContext {
    pub rt: RuntimeNames,
    pub env_var: String,
    pub used_runtime: BTreeSet<RuntimeKey>,
    pub native_exit_ns: Option<String>,
    pub scope_var: Option<String>,
    pub var_counter: usize,
}

impl CodegenContext {
    pub fn new(rt: RuntimeNames, env_var: String) -> Self {
        Self {
            rt,
            env_var,
            used_runtime: BTreeSet::new(),
            native_exit_ns: None,
            scope_var: None,
            var_counter: 0,
        }
    }

    pub fn use_rt(&mut self, key: RuntimeKey) -> String {
        self.used_runtime.insert(key);
        self.rt.name_for(key).to_string()
    }

    pub fn fresh_var(&mut self, prefix: &str) -> String {
        let id = self.var_counter;
        self.var_counter += 1;
        format!("{prefix}{id}")
    }
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn contains_return_word(code: &str) -> bool {
    let bytes = code.as_bytes();
    let needle = b"return";
    if bytes.len() < needle.len() {
        return false;
    }
    for i in 0..=bytes.len() - needle.len() {
        if &bytes[i..i + needle.len()] == needle {
            let before_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_' || bytes[i - 1] == b'$');
            let after_idx = i + needle.len();
            let after_ok = after_idx == bytes.len() || !(bytes[after_idx].is_ascii_alphanumeric() || bytes[after_idx] == b'_' || bytes[after_idx] == b'$');
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// Emit a self-contained JS function body ending with `return ...` using the zero-alloc convention.
pub fn emit_effect_body(ir: &EffectIr, ctx: &mut CodegenContext, env_var: &str) -> String {
    let prev_env = std::mem::replace(&mut ctx.env_var, env_var.to_string());
    let out = emit_return(ir, ctx);
    ctx.env_var = prev_env;
    out
}

/// Emit a lazy thunk `(env?) => { ... }` (sync or async based on `ir.caps.is_async`).
pub fn emit_effect_thunk(ir: &EffectIr, ctx: &mut CodegenContext, include_env: bool) -> String {
    let async_kw = if ir.caps.is_async { "async " } else { "" };
    let param = if include_env {
        ctx.env_var.clone()
    } else {
        String::new()
    };
    let body = emit_effect_body(ir, ctx, &param);
    format!("({async_kw}({param}) => {{\n{body}\n}})")
}

fn emit_eval_into(ir: &EffectIr, out_var: &str, ctx: &mut CodegenContext) -> String {
    match &ir.kind {
        EffectKind::Succeed { expr } => format!("const {out_var} = ({expr});"),
        EffectKind::Fail { expr } => {
            let f = ctx.use_rt(RuntimeKey::Fail);
            format!("const {out_var} = {f}({expr});")
        }
        EffectKind::Die { expr } => {
            let d = ctx.use_rt(RuntimeKey::Die);
            format!("{d}({expr});")
        }
        EffectKind::Sync { thunk_expr } => format!("const {out_var} = ({thunk_expr})();"),
        // Audit #17 Round 3: `Effect.promise(fn)` passes an `AbortSignal` as its 1st argument!
        EffectKind::Promise { thunk_expr } => {
            format!("const {out_var} = await ({thunk_expr})(new AbortController().signal);")
        }
        EffectKind::Service { tag } => format!("const {out_var} = {}[{}];", ctx.env_var, js_str(tag)),
        EffectKind::SchemaDecode {
            validator_code,
            input_expr,
        } => format!("const {out_var} = ({validator_code})({input_expr});"),
        EffectKind::CallCompiled {
            callee_expr,
            args,
            pass_env,
        } => {
            let mut all_args = args.clone();
            if *pass_env {
                all_args.push(ctx.env_var.clone());
            }
            let await_kw = if ir.caps.is_async { "await " } else { "" };
            format!(
                "const {out_var} = {await_kw}({callee_expr})({});",
                all_args.join(", ")
            )
        }
        EffectKind::CallServiceMethod {
            recv_expr,
            method,
            args,
        } => {
            let await_kw = if ir.caps.is_async { "await " } else { "" };
            format!(
                "const {out_var} = {await_kw}({recv_expr}).{method}({});",
                args.join(", ")
            )
        }
        EffectKind::Try {
            try_expr,
            catch_expr,
        } => emit_try_into(out_var, try_expr, catch_expr.as_deref(), false, ctx),
        EffectKind::TryPromise {
            try_expr,
            catch_expr,
        } => emit_try_into(out_var, try_expr, catch_expr.as_deref(), true, ctx),
        EffectKind::Suspend { body } => emit_eval_into(body, out_var, ctx),
        EffectKind::Map { inner, fn_expr } => {
            let iv = ctx.fresh_var("_m");
            let eval_inner = emit_eval_into(inner, &iv, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nconst {out_var} = ({fn_expr})({iv});");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            format!("{eval_inner}\nconst {out_var} = {is_fail}({iv}) ? {iv} : ({fn_expr})({iv});")
        }
        EffectKind::CatchTags { inner, cases } => emit_catch_tags_into(inner, cases, out_var, ctx),
        EffectKind::CatchTag {
            inner,
            tag,
            param,
            handler,
        } => emit_catch_tag_into(inner, tag, param.as_deref(), handler, out_var, ctx),
        EffectKind::CatchAll {
            inner,
            param,
            handler,
        } => emit_catch_all_into(inner, param.as_deref(), handler, out_var, ctx),
        _ => {
            let async_kw = if ir.caps.is_async { "async " } else { "" };
            let await_kw = if ir.caps.is_async { "await " } else { "" };
            let body = emit_return(ir, ctx);
            format!("const {out_var} = {await_kw}({async_kw}() => {{\n{body}\n}})();")
        }
    }
}

fn emit_try_into(
    out_var: &str,
    try_expr: &str,
    catch_expr: Option<&str>,
    is_async: bool,
    ctx: &mut CodegenContext,
) -> String {
    let err_var = ctx.fresh_var("_e");
    let fail = ctx.use_rt(RuntimeKey::Fail);
    let await_kw = if is_async { "await " } else { "" };
    let msg = if is_async {
        "An error occurred in Effect.tryPromise"
    } else {
        "An error occurred in Effect.try"
    };
    let catch_val = match catch_expr {
        Some(ce) => format!("{fail}(({ce})({err_var}))"),
        None => {
            let unk = ctx.use_rt(RuntimeKey::UnknownError);
            format!("{fail}({unk}({err_var}, \"{msg}\"))")
        }
    };
    let call_args = if is_async {
        "new AbortController().signal"
    } else {
        ""
    };
    format!(
        "let {out_var};\ntry {{ {out_var} = {await_kw}({try_expr})({call_args}); }} catch ({err_var}) {{ {out_var} = {catch_val}; }}"
    )
}

fn emit_catch_tags_into(
    inner: &EffectIr,
    cases: &[CatchTagCase],
    out_var: &str,
    ctx: &mut CodegenContext,
) -> String {
    let iv = ctx.fresh_var("_ct");
    let eval_inner = emit_eval_into(inner, &iv, ctx);
    if !inner.caps.can_fail {
        return format!("{eval_inner}\nconst {out_var} = {iv};");
    }
    let is_fail = ctx.use_rt(RuntimeKey::IsFail);
    let mut branch_strs = Vec::with_capacity(cases.len());
    for c in cases {
        let bind = c
            .param
            .as_ref()
            .map(|p| format!("const {p} = {iv}.e;\n"))
            .unwrap_or_default();
        let hv = ctx.fresh_var("_ch");
        let eval_h = emit_eval_into(&c.handler, &hv, ctx);
        branch_strs.push(format!(
            "  case {}: {{\n{bind}{eval_h}\n{out_var} = {hv};\nbreak;\n  }}",
            js_str(&c.tag)
        ));
    }
    format!(
        "let {out_var};\n{eval_inner}\nif ({is_fail}({iv}) && {iv}.e !== null && typeof {iv}.e === \"object\") {{\n  switch ({iv}.e._tag) {{\n{}\n  default: {out_var} = {iv};\n  }}\n}} else {{ {out_var} = {iv}; }}",
        branch_strs.join("\n")
    )
}

fn emit_catch_tag_into(
    inner: &EffectIr,
    tag: &str,
    param: Option<&str>,
    handler: &EffectIr,
    out_var: &str,
    ctx: &mut CodegenContext,
) -> String {
    let iv = ctx.fresh_var("_ct");
    let eval_inner = emit_eval_into(inner, &iv, ctx);
    if !inner.caps.can_fail {
        return format!("{eval_inner}\nconst {out_var} = {iv};");
    }
    let is_fail = ctx.use_rt(RuntimeKey::IsFail);
    let bind = param
        .map(|p| format!("const {p} = {iv}.e;\n"))
        .unwrap_or_default();
    let hv = ctx.fresh_var("_ch");
    let eval_h = emit_eval_into(handler, &hv, ctx);
    format!(
        "let {out_var};\n{eval_inner}\nif ({is_fail}({iv}) && {iv}.e !== null && typeof {iv}.e === \"object\" && {iv}.e._tag === {}) {{\n{bind}{eval_h}\n{out_var} = {hv};\n}} else {{ {out_var} = {iv}; }}",
        js_str(tag)
    )
}

fn emit_catch_all_into(
    inner: &EffectIr,
    param: Option<&str>,
    handler: &EffectIr,
    out_var: &str,
    ctx: &mut CodegenContext,
) -> String {
    let iv = ctx.fresh_var("_ca");
    let eval_inner = emit_eval_into(inner, &iv, ctx);
    if !inner.caps.can_fail {
        return format!("{eval_inner}\nconst {out_var} = {iv};");
    }
    let is_fail = ctx.use_rt(RuntimeKey::IsFail);
    let bind = param
        .map(|p| format!("const {p} = {iv}.e;\n"))
        .unwrap_or_default();
    let hv = ctx.fresh_var("_ch");
    let eval_h = emit_eval_into(handler, &hv, ctx);
    format!(
        "let {out_var};\n{eval_inner}\nif ({is_fail}({iv})) {{\n{bind}{eval_h}\n{out_var} = {hv};\n}} else {{ {out_var} = {iv}; }}"
    )
}

fn emit_return(ir: &EffectIr, ctx: &mut CodegenContext) -> String {
    match &ir.kind {
        EffectKind::Succeed { expr } => format!("return ({expr});"),
        EffectKind::Fail { expr } => {
            let f = ctx.use_rt(RuntimeKey::Fail);
            format!("return {f}({expr});")
        }
        EffectKind::Die { expr } => {
            let d = ctx.use_rt(RuntimeKey::Die);
            format!("{d}({expr});")
        }
        EffectKind::Sync { thunk_expr } => format!("return ({thunk_expr})();"),
        EffectKind::Promise { thunk_expr } => {
            format!("return await ({thunk_expr})(new AbortController().signal);")
        }
        EffectKind::Service { tag } => format!("return {}[{}];", ctx.env_var, js_str(tag)),
        EffectKind::SchemaDecode {
            validator_code,
            input_expr,
        } => format!("return ({validator_code})({input_expr});"),
        EffectKind::CallCompiled {
            callee_expr,
            args,
            pass_env,
        } => {
            let mut all_args = args.clone();
            if *pass_env {
                all_args.push(ctx.env_var.clone());
            }
            let await_kw = if ir.caps.is_async { "await " } else { "" };
            format!("return {await_kw}({callee_expr})({});", all_args.join(", "))
        }
        EffectKind::CallServiceMethod {
            recv_expr,
            method,
            args,
        } => {
            let await_kw = if ir.caps.is_async { "await " } else { "" };
            format!("return {await_kw}({recv_expr}).{method}({});", args.join(", "))
        }
        EffectKind::Try {
            try_expr,
            catch_expr,
        } => emit_try_return(try_expr, catch_expr.as_deref(), false, ctx),
        EffectKind::TryPromise {
            try_expr,
            catch_expr,
        } => emit_try_return(try_expr, catch_expr.as_deref(), true, ctx),
        EffectKind::Suspend { body } => emit_return(body, ctx),
        EffectKind::Map { .. }
        | EffectKind::FlatMap { .. }
        | EffectKind::Tap { .. }
        | EffectKind::MapError { .. }
        | EffectKind::MapBoth { .. }
        | EffectKind::Match { .. }
        | EffectKind::MatchEffect { .. }
        | EffectKind::As { .. }
        | EffectKind::Ignore { .. }
        | EffectKind::Flip { .. }
        | EffectKind::OrDie { .. }
        | EffectKind::Zip { .. } => emit_return_combinator(ir, ctx),
        EffectKind::CatchAll { .. }
        | EffectKind::CatchTag { .. }
        | EffectKind::CatchTags { .. }
        | EffectKind::CatchDefect { .. }
        | EffectKind::CatchIf { .. }
        | EffectKind::TapError { .. }
        | EffectKind::Ensuring { .. }
        | EffectKind::ExitWrap { .. } => emit_return_error_ops(ir, ctx),
        EffectKind::ForEach { .. }
        | EffectKind::All { .. }
        | EffectKind::AllRecord { .. }
        | EffectKind::Filter { .. }
        | EffectKind::Partition { .. } => emit_return_collections(ir, ctx),
        EffectKind::Gen { steps } => emit_gen_steps(steps, ctx),
        EffectKind::Scoped { .. }
        | EffectKind::AcquireRelease { .. }
        | EffectKind::AddFinalizer { .. }
        | EffectKind::AcquireUseRelease { .. } => emit_return_resource_ops(ir, ctx),
        EffectKind::ProvideService {
            inner,
            tag,
            impl_expr,
        } => {
            let next_env = ctx.fresh_var("_env");
            let base = if ctx.env_var.is_empty() {
                String::new()
            } else {
                format!("...{}, ", ctx.env_var)
            };
            let inner_body = emit_effect_body(inner, ctx, &next_env);
            format!(
                "const {next_env} = {{ {base}[{}]: ({impl_expr}) }};\n{inner_body}",
                js_str(tag)
            )
        }
        EffectKind::ProvideLayer { inner, layer } => emit_provide_layer(inner, layer, ctx),
    }
}

fn emit_try_return(
    try_expr: &str,
    catch_expr: Option<&str>,
    is_async: bool,
    ctx: &mut CodegenContext,
) -> String {
    let err_var = ctx.fresh_var("_e");
    let fail = ctx.use_rt(RuntimeKey::Fail);
    let await_kw = if is_async { "await " } else { "" };
    let msg = if is_async {
        "An error occurred in Effect.tryPromise"
    } else {
        "An error occurred in Effect.try"
    };
    let catch_val = match catch_expr {
        Some(ce) => format!("{fail}(({ce})({err_var}))"),
        None => {
            let unk = ctx.use_rt(RuntimeKey::UnknownError);
            format!("{fail}({unk}({err_var}, \"{msg}\"))")
        }
    };
    let call_args = if is_async {
        "new AbortController().signal"
    } else {
        ""
    };
    format!(
        "try {{ return {await_kw}({try_expr})({call_args}); }} catch ({err_var}) {{ return {catch_val}; }}"
    )
}

fn emit_return_combinator(ir: &EffectIr, ctx: &mut CodegenContext) -> String {
    match &ir.kind {
        EffectKind::Map { inner, fn_expr } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn ({fn_expr})({tmp});");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            format!("{eval_inner}\nif ({is_fail}({tmp})) return {tmp};\nreturn ({fn_expr})({tmp});")
        }
        EffectKind::FlatMap { inner, param, body } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            let bind = param
                .as_ref()
                .map(|p| format!("const {p} = {tmp};\n"))
                .unwrap_or_default();
            let body_code = emit_return(body, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\n{bind}{body_code}");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            format!("{eval_inner}\nif ({is_fail}({tmp})) return {tmp};\n{bind}{body_code}")
        }
        EffectKind::Tap { inner, param, body } => {
            let tmp = ctx.fresh_var("_r");
            let tap_res = ctx.fresh_var("_t");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            let bind = param
                .as_ref()
                .map(|p| format!("const {p} = {tmp};\n"))
                .unwrap_or_default();
            let eval_body = emit_eval_into(body, &tap_res, ctx);
            let fail_inner = if inner.caps.can_fail {
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                format!("if ({is_fail}({tmp})) return {tmp};\n")
            } else {
                String::new()
            };
            let fail_tap = if body.caps.can_fail {
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                format!("if ({is_fail}({tap_res})) return {tap_res};\n")
            } else {
                String::new()
            };
            format!("{eval_inner}\n{fail_inner}{bind}{eval_body}\n{fail_tap}return {tmp};")
        }
        EffectKind::MapError { inner, fn_expr } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn {tmp};");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let fail = ctx.use_rt(RuntimeKey::Fail);
            format!("{eval_inner}\nif ({is_fail}({tmp})) return {fail}(({fn_expr})({tmp}.e));\nreturn {tmp};")
        }
        EffectKind::MapBoth {
            inner,
            on_success_expr,
            on_failure_expr,
        } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn ({on_success_expr})({tmp});");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let fail = ctx.use_rt(RuntimeKey::Fail);
            format!(
                "{eval_inner}\nif ({is_fail}({tmp})) return {fail}(({on_failure_expr})({tmp}.e));\nreturn ({on_success_expr})({tmp});"
            )
        }
        EffectKind::Match {
            inner,
            on_success_expr,
            on_failure_expr,
        } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn ({on_success_expr})({tmp});");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            format!(
                "{eval_inner}\nif ({is_fail}({tmp})) return ({on_failure_expr})({tmp}.e);\nreturn ({on_success_expr})({tmp});"
            )
        }
        EffectKind::MatchEffect {
            inner,
            ok_param,
            ok_body,
            err_param,
            err_body,
        } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            let ok_bind = ok_param
                .as_ref()
                .map(|p| format!("const {p} = {tmp};\n"))
                .unwrap_or_default();
            let ok_code = emit_return(ok_body, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\n{ok_bind}{ok_code}");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let err_bind = err_param
                .as_ref()
                .map(|p| format!("const {p} = {tmp}.e;\n"))
                .unwrap_or_default();
            let err_code = emit_return(err_body, ctx);
            format!("{eval_inner}\nif ({is_fail}({tmp})) {{\n{err_bind}{err_code}\n}}\n{ok_bind}{ok_code}")
        }
        EffectKind::As { inner, value_expr } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn ({value_expr});");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            format!("{eval_inner}\nif ({is_fail}({tmp})) return {tmp};\nreturn ({value_expr});")
        }
        EffectKind::Ignore { inner } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            format!("{eval_inner}\nreturn undefined;")
        }
        EffectKind::Flip { inner } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let fail = ctx.use_rt(RuntimeKey::Fail);
            format!("{eval_inner}\nif ({is_fail}({tmp})) return {tmp}.e;\nreturn {fail}({tmp});")
        }
        EffectKind::OrDie { inner, map_fn_expr } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn {tmp};");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let die = ctx.use_rt(RuntimeKey::Die);
            let arg = match map_fn_expr {
                Some(mf) => format!("({mf})({tmp}.e)"),
                None => format!("{tmp}.e"),
            };
            format!("{eval_inner}\nif ({is_fail}({tmp})) {die}({arg});\nreturn {tmp};")
        }
        EffectKind::Zip { left, right, mode } => {
            let lv = ctx.fresh_var("_zl");
            let rv = ctx.fresh_var("_zr");
            let eval_l = emit_eval_into(left, &lv, ctx);
            let fail_l = if left.caps.can_fail {
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                format!("if ({is_fail}({lv})) return {lv};\n")
            } else {
                String::new()
            };
            let eval_r = emit_eval_into(right, &rv, ctx);
            let fail_r = if right.caps.can_fail {
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                format!("if ({is_fail}({rv})) return {rv};\n")
            } else {
                String::new()
            };
            let ret = match mode {
                ZipMode::Both => format!("[{lv}, {rv}]"),
                ZipMode::Left => lv,
                ZipMode::Right => rv,
            };
            format!("{eval_l}\n{fail_l}{eval_r}\n{fail_r}return {ret};")
        }
        _ => unreachable!(),
    }
}

fn emit_return_error_ops(ir: &EffectIr, ctx: &mut CodegenContext) -> String {
    match &ir.kind {
        EffectKind::CatchAll {
            inner,
            param,
            handler,
        } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn {tmp};");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let bind = param
                .as_ref()
                .map(|p| format!("const {p} = {tmp}.e;\n"))
                .unwrap_or_default();
            let hc = emit_return(handler, ctx);
            format!("{eval_inner}\nif ({is_fail}({tmp})) {{\n{bind}{hc}\n}}\nreturn {tmp};")
        }
        EffectKind::CatchTag {
            inner,
            tag,
            param,
            handler,
        } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn {tmp};");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let bind = param
                .as_ref()
                .map(|p| format!("const {p} = {tmp}.e;\n"))
                .unwrap_or_default();
            let hc = emit_return(handler, ctx);
            format!(
                "{eval_inner}\nif ({is_fail}({tmp}) && {tmp}.e !== null && typeof {tmp}.e === \"object\" && {tmp}.e._tag === {}) {{\n{bind}{hc}\n}}\nreturn {tmp};",
                js_str(tag)
            )
        }
        EffectKind::CatchTags { inner, cases } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail || cases.is_empty() {
                return format!("{eval_inner}\nreturn {tmp};");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let mut branches = Vec::with_capacity(cases.len());
            for c in cases {
                let bind = c
                    .param
                    .as_ref()
                    .map(|p| format!("const {p} = {tmp}.e;\n"))
                    .unwrap_or_default();
                let hc = emit_return(&c.handler, ctx);
                branches.push(format!("  case {}: {{\n{bind}{hc}\n  }}", js_str(&c.tag)));
            }
            format!(
                "{eval_inner}\nif ({is_fail}({tmp}) && {tmp}.e !== null && typeof {tmp}.e === \"object\") {{\n  switch ({tmp}.e._tag) {{\n{}\n  }}\n}}\nreturn {tmp};",
                branches.join("\n")
            )
        }
        EffectKind::CatchDefect {
            inner,
            param,
            handler,
        } => {
            let err_var = ctx.fresh_var("_d");
            let inner_body = emit_return(inner, ctx);
            let bind = match param {
                Some(p) => {
                    let ud = ctx.use_rt(RuntimeKey::UnwrapDie);
                    format!("const {p} = {ud}({err_var});\n")
                }
                None => String::new(),
            };
            let hc = emit_return(handler, ctx);
            if !inner.caps.is_async {
                return format!("try {{\n{inner_body}\n}} catch ({err_var}) {{\n{bind}{hc}\n}}");
            }
            format!(
                "try {{\n  return await (async () => {{\n{inner_body}\n  }})();\n}} catch ({err_var}) {{\n{bind}{hc}\n}}"
            )
        }
        EffectKind::CatchIf {
            inner,
            pred_expr,
            param,
            handler,
        } => {
            let tmp = ctx.fresh_var("_r");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn {tmp};");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let bind = param
                .as_ref()
                .map(|p| format!("const {p} = {tmp}.e;\n"))
                .unwrap_or_default();
            let hc = emit_return(handler, ctx);
            format!(
                "{eval_inner}\nif ({is_fail}({tmp}) && ({pred_expr})({tmp}.e)) {{\n{bind}{hc}\n}}\nreturn {tmp};"
            )
        }
        EffectKind::TapError {
            inner,
            tag,
            param,
            body,
        } => {
            let tmp = ctx.fresh_var("_r");
            let tap_res = ctx.fresh_var("_te");
            let eval_inner = emit_eval_into(inner, &tmp, ctx);
            if !inner.caps.can_fail {
                return format!("{eval_inner}\nreturn {tmp};");
            }
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let cond = match tag {
                Some(t) => format!(
                    "{is_fail}({tmp}) && {tmp}.e !== null && typeof {tmp}.e === \"object\" && {tmp}.e._tag === {}",
                    js_str(t)
                ),
                None => format!("{is_fail}({tmp})"),
            };
            let bind = param
                .as_ref()
                .map(|p| format!("const {p} = {tmp}.e;\n"))
                .unwrap_or_default();
            let eval_tap = emit_eval_into(body, &tap_res, ctx);
            let fail_tap = if body.caps.can_fail {
                format!("if ({is_fail}({tap_res})) return {tap_res};\n")
            } else {
                String::new()
            };
            format!("{eval_inner}\nif ({cond}) {{\n{bind}{eval_tap}\n{fail_tap}}}\nreturn {tmp};")
        }
        EffectKind::Ensuring { inner, finalizer } => emit_ensuring(inner, finalizer, ctx),
        EffectKind::ExitWrap { inner } => emit_exit_wrap(inner, ctx),
        _ => unreachable!(),
    }
}

fn emit_ensuring(inner: &EffectIr, finalizer: &EffectIr, ctx: &mut CodegenContext) -> String {
    let res_var = ctx.fresh_var("_r");
    let threw_var = ctx.fresh_var("_th");
    let err_var = ctx.fresh_var("_err");
    let fin_var = ctx.fresh_var("_fin");
    let fe_var = ctx.fresh_var("_fe");
    let frs_var = ctx.fresh_var("_frs");
    let brs_var = ctx.fresh_var("_brs");
    let is_fail = ctx.use_rt(RuntimeKey::IsFail);
    // Ensure _Die class is emitted even when body/finalizer only throw raw JS errors.
    let _ = ctx.use_rt(RuntimeKey::UnwrapDie);
    let die_cls = ctx.rt.die_cls.clone();
    let fin_res_var = ctx.fresh_var("_fr");
    let fin_eval = emit_eval_into(finalizer, &fin_var, ctx);
    let fin_catch = format!(
        "let {fin_res_var};\ntry {{\n{fin_eval}\n  {fin_res_var} = {fin_var};\n}} catch ({fe_var}) {{\n  const {frs_var} = {fe_var} instanceof {die_cls} ? ({fe_var}.rs || [{{ _tag: \"Die\", defect: {fe_var}.d }}]) : [{{ _tag: \"Die\", defect: {fe_var} }}];\n  if ({threw_var}) {{\n    const {brs_var} = {err_var} instanceof {die_cls} ? ({err_var}.rs || [{{ _tag: \"Die\", defect: {err_var}.d }}]) : [{{ _tag: \"Die\", defect: {err_var} }}];\n    throw new {die_cls}({err_var} instanceof {die_cls} ? {err_var}.d : {err_var}, {brs_var}.concat({frs_var}));\n  }}\n  if ({is_fail}({res_var})) {{\n    const {brs_var} = ({res_var}.rs || [{{ _tag: \"Fail\", error: {res_var}.e }}]).map(_x => _x._tag === \"Fail\" ? {{ _tag: \"Die\", defect: _x.error }} : _x);\n    throw new {die_cls}({res_var}.e, {brs_var}.concat({frs_var}));\n  }}\n  throw {fe_var};\n}}\nif ({is_fail}({fin_res_var})) {{\n  if ({threw_var}) {{\n    const {brs_var} = {err_var} instanceof {die_cls} ? ({err_var}.rs || [{{ _tag: \"Die\", defect: {err_var}.d }}]) : [{{ _tag: \"Die\", defect: {err_var} }}];\n    const {frs_var} = ({fin_res_var}.rs || [{{ _tag: \"Fail\", error: {fin_res_var}.e }}]).map(_x => _x._tag === \"Fail\" ? {{ _tag: \"Die\", defect: _x.error }} : _x);\n    throw new {die_cls}({err_var} instanceof {die_cls} ? {err_var}.d : {err_var}, {brs_var}.concat({frs_var}));\n  }}\n  if ({is_fail}({res_var})) {{\n    {res_var}.rs = ({res_var}.rs || [{{ _tag: \"Fail\", error: {res_var}.e }}]).concat({fin_res_var}.rs || [{{ _tag: \"Fail\", error: {fin_res_var}.e }}]);\n    return {res_var};\n  }}\n  return {fin_res_var};\n}}"
    );
    if !inner.caps.is_async {
        let inner_tmp = ctx.fresh_var("_er");
        let flat_eval = emit_eval_into(inner, &inner_tmp, ctx);
        if !contains_return_word(&flat_eval) {
            return format!(
                "let {res_var}, {threw_var} = false, {err_var};\ntry {{\n{flat_eval}\n  {res_var} = {inner_tmp};\n}} catch (_e) {{ {threw_var} = true; {err_var} = _e; }}\n{fin_catch}\nif ({threw_var}) throw {err_var};\nreturn {res_var};"
            );
        }
    }
    let inner_async = if inner.caps.is_async { "async " } else { "" };
    let inner_await = if inner.caps.is_async { "await " } else { "" };
    let inner_body = emit_return(inner, ctx);
    format!(
        "let {res_var}, {threw_var} = false, {err_var};\ntry {{\n  {res_var} = {inner_await}({inner_async}() => {{\n{inner_body}\n  }})();\n}} catch (_e) {{ {threw_var} = true; {err_var} = _e; }}\n{fin_catch}\nif ({threw_var}) throw {err_var};\nreturn {res_var};"
    )
}

fn emit_exit_wrap(inner: &EffectIr, ctx: &mut CodegenContext) -> String {
    let await_kw = if inner.caps.is_async { "await " } else { "" };
    let async_kw = if inner.caps.is_async { "async " } else { "" };
    if let Some(native_exit) = ctx.native_exit_ns.clone() {
        let res_var = ctx.fresh_var("_exr");
        let err_var = ctx.fresh_var("_exe");
        let is_fail = ctx.use_rt(RuntimeKey::IsFail);
        let unwrap_die = ctx.use_rt(RuntimeKey::UnwrapDie);
        if !inner.caps.is_async {
            let flat_eval = emit_eval_into(inner, &res_var, ctx);
            if !contains_return_word(&flat_eval) {
                return format!(
                    "try {{\n{flat_eval}\n  return {is_fail}({res_var}) ? {native_exit}.fail({res_var}.e) : {native_exit}.succeed({res_var});\n}} catch ({err_var}) {{\n  return {native_exit}.die({unwrap_die}({err_var}));\n}}"
                );
            }
        }
        let inner_body = emit_return(inner, ctx);
        return format!(
            "try {{\n  const {res_var} = {await_kw}({async_kw}() => {{\n{inner_body}\n  }})();\n  return {is_fail}({res_var}) ? {native_exit}.fail({res_var}.e) : {native_exit}.succeed({res_var});\n}} catch ({err_var}) {{\n  return {native_exit}.die({unwrap_die}({err_var}));\n}}"
        );
    }
    let inner_body = emit_return(inner, ctx);
    let runner = if inner.caps.is_async {
        ctx.use_rt(RuntimeKey::RunPromiseExit)
    } else {
        ctx.use_rt(RuntimeKey::RunSyncExit)
    };
    format!("return {await_kw}{runner}({async_kw}() => {{\n{inner_body}\n}});")
}

fn emit_return_collections(ir: &EffectIr, ctx: &mut CodegenContext) -> String {
    match &ir.kind {
        EffectKind::ForEach {
            items_expr,
            item_param,
            index_param,
            body,
            concurrent,
            discard,
        } => {
            let idx_var = ctx.fresh_var("_fi");
            let it_var = ctx.fresh_var("_fe");
            let item_bind = item_param
                .as_ref()
                .map(|p| format!("const {p} = {it_var};\n"))
                .unwrap_or_default();
            let idx_bind = index_param
                .as_ref()
                .map(|p| format!("const {p} = {idx_var};\n"))
                .unwrap_or_default();
            if *concurrent && ir.caps.is_async {
                let async_kw = if body.caps.is_async { "async " } else { "" };
                let body_code = emit_return(body, ctx);
                let arr_var = ctx.fresh_var("_fa");
                let scan_var = ctx.fresh_var("_fs");
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                let ret = if *discard {
                    "return undefined;".to_string()
                } else {
                    format!("return {arr_var};")
                };
                return format!(
                    "const {arr_var} = await Promise.all(Array.from({items_expr}, {async_kw}({it_var}, {idx_var}) => {{\n{item_bind}{idx_bind}{body_code}\n}}));\nfor (let {scan_var} = 0; {scan_var} < {arr_var}.length; {scan_var}++) {{\n  if ({is_fail}({arr_var}[{scan_var}])) return {arr_var}[{scan_var}];\n}}\n{ret}"
                );
            }
            let out_var = ctx.fresh_var("_fo");
            let res_var = ctx.fresh_var("_fr");
            let eval_body = emit_eval_into(body, &res_var, ctx);
            let fail_check = if body.caps.can_fail {
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                format!("  if ({is_fail}({res_var})) return {res_var};\n")
            } else {
                String::new()
            };
            let init_out = if *discard {
                String::new()
            } else {
                format!("const {out_var} = [];\n")
            };
            let push_out = if *discard {
                String::new()
            } else {
                format!("  {out_var}.push({res_var});\n")
            };
            let ret_out = if *discard {
                "return undefined;".to_string()
            } else {
                format!("return {out_var};")
            };
            format!(
                "{init_out}let {idx_var} = 0;\nfor (const {it_var} of ({items_expr})) {{\n{item_bind}{idx_bind}  {eval_body}\n{fail_check}{push_out}  {idx_var}++;\n}}\n{ret_out}"
            )
        }
        EffectKind::All { items, concurrent } => emit_all(items, *concurrent, ir.caps.is_async, ctx),
        EffectKind::AllRecord {
            entries,
            concurrent,
        } => emit_all_record(entries, *concurrent, ir.caps.is_async, ctx),
        EffectKind::Filter {
            items_expr,
            item_param,
            index_param,
            pred,
        } => {
            let idx_var = ctx.fresh_var("_fi");
            let it_var = ctx.fresh_var("_fe");
            let out_var = ctx.fresh_var("_fo");
            let ok_var = ctx.fresh_var("_fp");
            let item_bind = item_param
                .as_ref()
                .map(|p| format!("const {p} = {it_var};\n"))
                .unwrap_or_default();
            let idx_bind = index_param
                .as_ref()
                .map(|p| format!("const {p} = {idx_var};\n"))
                .unwrap_or_default();
            let eval_pred = emit_eval_into(pred, &ok_var, ctx);
            let fail_check = if pred.caps.can_fail {
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                format!("  if ({is_fail}({ok_var})) return {ok_var};\n")
            } else {
                String::new()
            };
            format!(
                "const {out_var} = [];\nlet {idx_var} = 0;\nfor (const {it_var} of ({items_expr})) {{\n{item_bind}{idx_bind}  {eval_pred}\n{fail_check}  if ({ok_var}) {out_var}.push({it_var});\n  {idx_var}++;\n}}\nreturn {out_var};"
            )
        }
        EffectKind::Partition {
            items_expr,
            item_param,
            index_param,
            body,
        } => {
            let idx_var = ctx.fresh_var("_pi");
            let it_var = ctx.fresh_var("_pe");
            let left_var = ctx.fresh_var("_pl");
            let right_var = ctx.fresh_var("_pr");
            let res_var = ctx.fresh_var("_pv");
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let item_bind = item_param
                .as_ref()
                .map(|p| format!("const {p} = {it_var};\n"))
                .unwrap_or_default();
            let idx_bind = index_param
                .as_ref()
                .map(|p| format!("const {p} = {idx_var};\n"))
                .unwrap_or_default();
            let eval_body = emit_eval_into(body, &res_var, ctx);
            format!(
                "const {left_var} = [], {right_var} = [];\nlet {idx_var} = 0;\nfor (const {it_var} of ({items_expr})) {{\n{item_bind}{idx_bind}  {eval_body}\n  if ({is_fail}({res_var})) {right_var}.push({res_var}.e); else {left_var}.push({res_var});\n  {idx_var}++;\n}}\nreturn [{left_var}, {right_var}];"
            )
        }
        _ => unreachable!(),
    }
}

fn emit_all(
    items: &[EffectIr],
    concurrent: bool,
    is_async: bool,
    ctx: &mut CodegenContext,
) -> String {
    if items.is_empty() {
        return "return [];".to_string();
    }
    if concurrent && is_async {
        let arr_var = ctx.fresh_var("_all");
        let thunks: Vec<String> = items
            .iter()
            .map(|item| {
                let a = if item.caps.is_async { "async " } else { "" };
                let body = emit_return(item, ctx);
                format!("({a}() => {{\n{body}\n}})()")
            })
            .collect();
        let scan_var = ctx.fresh_var("_ai");
        let is_fail = ctx.use_rt(RuntimeKey::IsFail);
        return format!(
            "const {arr_var} = await Promise.all([{}]);\nfor (let {scan_var} = 0; {scan_var} < {arr_var}.length; {scan_var}++) {{\n  if ({is_fail}({arr_var}[{scan_var}])) return {arr_var}[{scan_var}];\n}}\nreturn {arr_var};",
            thunks.join(", ")
        );
    }
    let mut out_vars = Vec::with_capacity(items.len());
    let mut lines = Vec::new();
    for item in items {
        let v = ctx.fresh_var("_a");
        lines.push(emit_eval_into(item, &v, ctx));
        if item.caps.can_fail {
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            lines.push(format!("if ({is_fail}({v})) return {v};"));
        }
        out_vars.push(v);
    }
    lines.push(format!("return [{}];", out_vars.join(", ")));
    lines.join("\n")
}

fn emit_all_record(
    entries: &[AllRecordEntry],
    concurrent: bool,
    is_async: bool,
    ctx: &mut CodegenContext,
) -> String {
    if entries.is_empty() {
        return "return {};".to_string();
    }
    if concurrent && is_async {
        let arr_var = ctx.fresh_var("_ar");
        let scan_var = ctx.fresh_var("_as");
        let is_fail = ctx.use_rt(RuntimeKey::IsFail);
        let thunks: Vec<String> = entries
            .iter()
            .map(|ent| {
                let a = if ent.effect.caps.is_async { "async " } else { "" };
                let body = emit_return(&ent.effect, ctx);
                format!("({a}() => {{\n{body}\n}})()")
            })
            .collect();
        let fields: Vec<String> = entries
            .iter()
            .enumerate()
            .map(|(idx, ent)| format!("[{}]: {arr_var}[{idx}]", js_str(&ent.key)))
            .collect();
        return format!(
            "const {arr_var} = await Promise.all([{}]);\nfor (let {scan_var} = 0; {scan_var} < {arr_var}.length; {scan_var}++) {{\n  if ({is_fail}({arr_var}[{scan_var}])) return {arr_var}[{scan_var}];\n}}\nreturn {{ {} }};",
            thunks.join(", "),
            fields.join(", ")
        );
    }
    let mut lines = Vec::new();
    let mut fields = Vec::new();
    for ent in entries {
        let v = ctx.fresh_var("_ak");
        lines.push(emit_eval_into(&ent.effect, &v, ctx));
        if ent.effect.caps.can_fail {
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            lines.push(format!("if ({is_fail}({v})) return {v};"));
        }
        fields.push(format!("[{}]: {v}", js_str(&ent.key)));
    }
    lines.push(format!("return {{ {} }};", fields.join(", ")));
    lines.join("\n")
}

fn emit_return_resource_ops(ir: &EffectIr, ctx: &mut CodegenContext) -> String {
    match &ir.kind {
        EffectKind::Scoped { body } => {
            let sc_var = ctx.fresh_var("_sc");
            let res_var = ctx.fresh_var("_sr");
            let threw_var = ctx.fresh_var("_st");
            let err_var = ctx.fresh_var("_se");
            let exit_var = ctx.fresh_var("_sx");
            let idx_var = ctx.fresh_var("_si");
            let prev_scope = ctx.scope_var.replace(sc_var.clone());
            let body_code = emit_return(body, ctx);
            ctx.scope_var = prev_scope;

            let is_async = ir.caps.is_async;
            let async_kw = if is_async { "async " } else { "" };
            let await_kw = if is_async { "await " } else { "" };
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let unwrap_die = ctx.use_rt(RuntimeKey::UnwrapDie);
            let mk_exit = match &ctx.native_exit_ns {
                Some(ns) => format!(
                    "{threw_var} ? {ns}.die({unwrap_die}({err_var})) : {is_fail}({res_var}) ? {ns}.fail({res_var}.e) : {ns}.succeed({res_var})"
                ),
                None => format!(
                    "{threw_var} ? {{ _tag: \"Failure\", cause: {{ _tag: \"Die\", defect: {unwrap_die}({err_var}), reasons: [{{ _tag: \"Die\", defect: {unwrap_die}({err_var}) }}] }} }} : {is_fail}({res_var}) ? {{ _tag: \"Failure\", cause: {{ _tag: \"Fail\", error: {res_var}.e, reasons: [{{ _tag: \"Fail\", error: {res_var}.e }}] }} }} : {{ _tag: \"Success\", value: {res_var} }}"
                ),
            };
            format!(
                "const {sc_var} = [];\nlet {res_var}, {threw_var} = false, {err_var};\ntry {{\n  {res_var} = {await_kw}({async_kw}() => {{\n{body_code}\n  }})();\n}} catch (_e) {{ {threw_var} = true; {err_var} = _e; }}\nif ({sc_var}.length > 0) {{\n  const {exit_var} = {mk_exit};\n  for (let {idx_var} = {sc_var}.length - 1; {idx_var} >= 0; {idx_var}--) {{\n    {await_kw}{sc_var}[{idx_var}]({exit_var});\n  }}\n}}\nif ({threw_var}) throw {err_var};\nreturn {res_var};"
            )
        }
        EffectKind::AcquireRelease {
            acquire,
            release_param,
            release_exit_param,
            release,
        } => {
            let sc_var = ctx.scope_var.clone().unwrap_or_else(|| "_sc".to_string());
            let res_var = ctx.fresh_var("_ar");
            let eval_acq = emit_eval_into(acquire, &res_var, ctx);
            let fail_check = if acquire.caps.can_fail {
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                format!("if ({is_fail}({res_var})) return {res_var};\n")
            } else {
                String::new()
            };
            let rel_async = if release.caps.is_async { "async " } else { "" };
            let exit_param = release_exit_param.as_deref().unwrap_or("_ex");
            let res_bind = release_param
                .as_ref()
                .map(|p| format!("const {p} = {res_var};\n"))
                .unwrap_or_default();
            let rel_body = emit_return(release, ctx);
            format!(
                "{eval_acq}\n{fail_check}{sc_var}.push({rel_async}({exit_param}) => {{\n{res_bind}{rel_body}\n}});\nreturn {res_var};"
            )
        }
        EffectKind::AddFinalizer {
            exit_param,
            finalizer,
        } => {
            let sc_var = ctx.scope_var.clone().unwrap_or_else(|| "_sc".to_string());
            let fin_async = if finalizer.caps.is_async { "async " } else { "" };
            let ep = exit_param.as_deref().unwrap_or("_ex");
            let fin_body = emit_return(finalizer, ctx);
            format!("{sc_var}.push({fin_async}({ep}) => {{\n{fin_body}\n}});\nreturn undefined;")
        }
        EffectKind::AcquireUseRelease {
            acquire,
            use_param,
            use_body,
            release_res_param,
            release_exit_param,
            release_body,
        } => emit_acquire_use_release(
            acquire,
            use_param.as_deref(),
            use_body,
            release_res_param.as_deref(),
            release_exit_param.as_deref(),
            release_body,
            ctx,
        ),
        _ => unreachable!(),
    }
}

fn emit_acquire_use_release(
    acquire: &EffectIr,
    use_param: Option<&str>,
    use_body: &EffectIr,
    release_res_param: Option<&str>,
    release_exit_param: Option<&str>,
    release_body: &EffectIr,
    ctx: &mut CodegenContext,
) -> String {
    let res_var = ctx.fresh_var("_acq");
    let out_var = ctx.fresh_var("_use");
    let threw_var = ctx.fresh_var("_ath");
    let err_var = ctx.fresh_var("_aerr");
    let exit_var = ctx.fresh_var("_aex");
    let rel_var = ctx.fresh_var("_arel");

    let eval_acq = emit_eval_into(acquire, &res_var, ctx);
    let fail_acq = if acquire.caps.can_fail {
        let is_fail = ctx.use_rt(RuntimeKey::IsFail);
        format!("if ({is_fail}({res_var})) return {res_var};\n")
    } else {
        String::new()
    };

    let use_async = if use_body.caps.is_async { "async " } else { "" };
    let use_await = if use_body.caps.is_async { "await " } else { "" };
    let use_bind = use_param
        .map(|p| format!("const {p} = {res_var};\n"))
        .unwrap_or_default();
    let use_code = emit_return(use_body, ctx);

    let rel_res_bind = release_res_param
        .map(|p| format!("const {p} = {res_var};\n"))
        .unwrap_or_default();
    let rel_exit_bind = match release_exit_param {
        Some(ep) => {
            let is_fail = ctx.use_rt(RuntimeKey::IsFail);
            let ud = ctx.use_rt(RuntimeKey::UnwrapDie);
            match &ctx.native_exit_ns {
                Some(ns) => format!(
                    "const {ep} = {threw_var} ? {ns}.die({ud}({err_var})) : {is_fail}({out_var}) ? {ns}.fail({out_var}.e) : {ns}.succeed({out_var});\n"
                ),
                None => format!(
                    "const {ep} = {threw_var} ? {{ _tag: \"Failure\", cause: {{ _tag: \"Die\", defect: {ud}({err_var}), reasons: [{{ _tag: \"Die\", defect: {ud}({err_var}) }}] }} }} : {is_fail}({out_var}) ? {{ _tag: \"Failure\", cause: {{ _tag: \"Fail\", error: {out_var}.e, reasons: [{{ _tag: \"Fail\", error: {out_var}.e }}] }} }} : {{ _tag: \"Success\", value: {out_var} }};\n"
                ),
            }
        }
        None => String::new(),
    };
    let eval_rel = emit_eval_into(release_body, &rel_var, ctx);
    let rel_fail_prop = if release_body.caps.can_fail {
        let is_fail = ctx.use_rt(RuntimeKey::IsFail);
        format!("  if ({is_fail}({rel_var})) return {rel_var};\n")
    } else {
        String::new()
    };

    format!(
        "{eval_acq}\n{fail_acq}let {out_var}, {threw_var} = false, {err_var};\ntry {{\n  {out_var} = {use_await}({use_async}() => {{\n{use_bind}{use_code}\n  }})();\n}} catch ({exit_var}) {{ {threw_var} = true; {err_var} = {exit_var}; }}\n{{\n{rel_res_bind}{rel_exit_bind}{eval_rel}\n{rel_fail_prop}}}\nif ({threw_var}) throw {err_var};\nreturn {out_var};"
    )
}

struct SingleTagBinding {
    tag: String,
    expr: String,
}

fn emit_provide_layer(inner: &EffectIr, layer: &LayerIr, ctx: &mut CodegenContext) -> String {
    let mut memo: FxHashMap<String, String> = FxHashMap::default();
    let mut single_tags: FxHashMap<String, SingleTagBinding> = FxHashMap::default();
    let mut lines = Vec::new();
    let parent_env = ctx.env_var.clone();
    let layer_env = emit_layer_build(layer, ctx, &parent_env, &mut memo, &mut single_tags, &mut lines);
    if parent_env.is_empty() {
        lines.push(emit_effect_body(inner, ctx, &layer_env));
    } else {
        let next_env = ctx.fresh_var("_env");
        lines.push(format!("const {next_env} = {{ ...{parent_env}, ...{layer_env} }};"));
        lines.push(emit_effect_body(inner, ctx, &next_env));
    }
    lines.join("\n")
}

/// Emit standalone diamond-memoized Layer initialization expression for `ManagedRuntime.make(layer)`.
pub fn emit_managed_runtime_init(layer: &LayerIr, ctx: &mut CodegenContext) -> String {
    let mut memo: FxHashMap<String, String> = FxHashMap::default();
    let mut single_tags: FxHashMap<String, SingleTagBinding> = FxHashMap::default();
    let mut lines = Vec::new();
    let layer_env = emit_layer_build(layer, ctx, "", &mut memo, &mut single_tags, &mut lines);
    lines.push(format!("return {layer_env};"));
    if layer.caps().is_async {
        format!(
            "(() => {{ let _p; return {{ get: () => (_p ??= (async () => {{\n{}\n}})()) }}; }})()",
            lines.join("\n")
        )
    } else {
        format!(
            "{{ e: undefined, g() {{ return this.e = (() => {{\n{}\n}})(); }} }}",
            lines.join("\n")
        )
    }
}

fn emit_layer_build(
    layer: &LayerIr,
    ctx: &mut CodegenContext,
    parent_env: &str,
    memo: &mut FxHashMap<String, String>,
    single_tags: &mut FxHashMap<String, SingleTagBinding>,
    lines: &mut Vec<String>,
) -> String {
    if let Some(existing) = memo.get(layer.id()) {
        return existing.clone();
    }
    let env_out = ctx.fresh_var("_L");
    memo.insert(layer.id().to_string(), env_out.clone());

    match layer {
        LayerIr::Empty { .. } => {
            lines.push(format!("const {env_out} = {{}};"));
            env_out
        }
        LayerIr::Succeed { tag, impl_expr, .. } => {
            let v = ctx.fresh_var("_ls");
            lines.push(format!("const {v} = ({impl_expr});"));
            lines.push(format!("const {env_out} = {{ [{}]: {v} }};", js_str(tag)));
            single_tags.insert(
                env_out.clone(),
                SingleTagBinding {
                    tag: tag.clone(),
                    expr: v,
                },
            );
            env_out
        }
        LayerIr::Sync {
            tag, thunk_expr, ..
        } => {
            let v = ctx.fresh_var("_ls");
            lines.push(format!("const {v} = ({thunk_expr})();"));
            lines.push(format!("const {env_out} = {{ [{}]: {v} }};", js_str(tag)));
            single_tags.insert(
                env_out.clone(),
                SingleTagBinding {
                    tag: tag.clone(),
                    expr: v,
                },
            );
            env_out
        }
        LayerIr::Effect { tag, effect, .. } => {
            let svc_val = ctx.fresh_var("_svc");
            let prev_env = std::mem::replace(&mut ctx.env_var, parent_env.to_string());
            let eval_js = emit_eval_into(effect, &svc_val, ctx);
            ctx.env_var = prev_env;
            lines.push(eval_js);
            if effect.caps.can_fail {
                let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                lines.push(format!("if ({is_fail}({svc_val})) return {svc_val};"));
            }
            lines.push(format!(
                "const {env_out} = {{ [{}]: {svc_val} }};",
                js_str(tag)
            ));
            single_tags.insert(
                env_out.clone(),
                SingleTagBinding {
                    tag: tag.clone(),
                    expr: svc_val,
                },
            );
            env_out
        }
        LayerIr::Merge { layers, .. } => {
            let mut parts = Vec::with_capacity(layers.len());
            for child in layers {
                let child_var =
                    emit_layer_build(child, ctx, parent_env, memo, single_tags, lines);
                if let Some(st) = single_tags.get(&child_var) {
                    parts.push(format!("[{}]: {}", js_str(&st.tag), st.expr));
                } else {
                    parts.push(format!("...{child_var}"));
                }
            }
            lines.push(format!("const {env_out} = {{ {} }};", parts.join(", ")));
            env_out
        }
        LayerIr::Provide {
            id,
            target,
            dependency,
            ..
        } => {
            let dep_var = emit_layer_build(dependency, ctx, parent_env, memo, single_tags, lines);
            let next_parent = if parent_env.is_empty() {
                dep_var
            } else {
                let lp = ctx.fresh_var("_lp");
                lines.push(format!("const {lp} = {{ ...{parent_env}, ...{dep_var} }};"));
                lp
            };
            let target_var =
                emit_layer_build(target, ctx, &next_parent, memo, single_tags, lines);
            if let Some(st) = single_tags.get(&target_var) {
                let cloned = SingleTagBinding {
                    tag: st.tag.clone(),
                    expr: st.expr.clone(),
                };
                single_tags.insert(env_out, cloned);
            }
            memo.insert(id.clone(), target_var.clone());
            target_var
        }
        LayerIr::ProvideMerge {
            target, dependency, ..
        } => {
            let dep_var = emit_layer_build(dependency, ctx, parent_env, memo, single_tags, lines);
            let next_parent = if parent_env.is_empty() {
                dep_var.clone()
            } else {
                let lp = ctx.fresh_var("_lp");
                lines.push(format!("const {lp} = {{ ...{parent_env}, ...{dep_var} }};"));
                lp
            };
            let target_var =
                emit_layer_build(target, ctx, &next_parent, memo, single_tags, lines);
            let p1 = match single_tags.get(&dep_var) {
                Some(st) => format!("[{}]: {}", js_str(&st.tag), st.expr),
                None => format!("...{dep_var}"),
            };
            let p2 = match single_tags.get(&target_var) {
                Some(st) => format!("[{}]: {}", js_str(&st.tag), st.expr),
                None => format!("...{target_var}"),
            };
            lines.push(format!("const {env_out} = {{ {p1}, {p2} }};"));
            env_out
        }
    }
}

fn emit_gen_steps(steps: &[GenStep], ctx: &mut CodegenContext) -> String {
    let mut lines = Vec::new();
    for step in steps {
        match step {
            GenStep::YieldBind {
                decl_kind,
                pattern,
                effect,
            } => {
                let tmp = ctx.fresh_var("_y");
                lines.push(emit_eval_into(effect, &tmp, ctx));
                if effect.caps.can_fail {
                    let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                    lines.push(format!("if ({is_fail}({tmp})) return {tmp};"));
                }
                lines.push(format!("{} {pattern} = {tmp};", decl_kind.as_str()));
            }
            GenStep::YieldAssign { target, op, effect } => {
                let tmp = ctx.fresh_var("_y");
                lines.push(emit_eval_into(effect, &tmp, ctx));
                if effect.caps.can_fail {
                    let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                    lines.push(format!("if ({is_fail}({tmp})) return {tmp};"));
                }
                lines.push(format!("{target} {op} {tmp};"));
            }
            GenStep::YieldExpr { effect } => {
                let tmp = ctx.fresh_var("_y");
                lines.push(emit_eval_into(effect, &tmp, ctx));
                if effect.caps.can_fail {
                    let is_fail = ctx.use_rt(RuntimeKey::IsFail);
                    lines.push(format!("if ({is_fail}({tmp})) return {tmp};"));
                }
            }
            GenStep::YieldReturn { effect } => {
                lines.push(emit_return(effect, ctx));
            }
            GenStep::RawStmt { code } => {
                lines.push(code.clone());
            }
            GenStep::ReturnExpr { expr } => {
                lines.push(match expr {
                    Some(e) => format!("return ({e});"),
                    None => "return;".to_string(),
                });
            }
            GenStep::If {
                cond,
                then_steps,
                else_steps,
            } => {
                let then_code = emit_gen_steps(then_steps, ctx);
                if let Some(es) = else_steps {
                    let else_code = emit_gen_steps(es, ctx);
                    lines.push(format!(
                        "if ({cond}) {{\n{then_code}\n}} else {{\n{else_code}\n}}"
                    ));
                } else {
                    lines.push(format!("if ({cond}) {{\n{then_code}\n}}"));
                }
            }
            GenStep::Loop { header, body_steps } => {
                let body_code = emit_gen_steps(body_steps, ctx);
                lines.push(format!("{header} {{\n{body_code}\n}}"));
            }
            GenStep::LocalThunk {
                var_name,
                params,
                effect,
            } => {
                let async_kw = if effect.caps.is_async { "async " } else { "" };
                let body_js = emit_return(effect, ctx);
                lines.push(format!(
                    "const {var_name} = {async_kw}({}) => {{\n{body_js}\n}};",
                    params.join(", ")
                ));
            }
            GenStep::TryBlock {
                try_steps,
                catch_param,
                catch_steps,
                finally_steps,
            } => {
                let try_code = emit_gen_steps(try_steps, ctx);
                let mut code = format!("try {{\n{try_code}\n}}");
                if let Some(cs) = catch_steps {
                    let cp = catch_param
                        .as_ref()
                        .map(|p| format!(" ({p})"))
                        .unwrap_or_default();
                    code.push_str(&format!(" catch{cp} {{\n{}\n}}", emit_gen_steps(cs, ctx)));
                }
                if let Some(fs) = finally_steps {
                    code.push_str(&format!(" finally {{\n{}\n}}", emit_gen_steps(fs, ctx)));
                }
                lines.push(code);
            }
        }
    }
    lines.join("\n")
}

/// Emit a compiled `Match.value(x).pipe(Match.tag(...), ...)` as a flat `switch` IIFE.
pub fn emit_match_expr(m: &MatchIr, ctx: &mut CodegenContext) -> String {
    let mv = ctx.fresh_var("_m");
    let cases: Vec<String> = m
        .cases
        .iter()
        .map(|c| {
            let bind = c
                .param
                .as_ref()
                .map(|p| format!("const {p} = {mv}; "))
                .unwrap_or_default();
            format!("case {}: {{ {bind}return ({}); }}", js_str(&c.tag), c.body_expr)
        })
        .collect();
    let def_branch = match &m.default_case {
        Some(d) => {
            let bind = d
                .param
                .as_ref()
                .map(|p| format!("const {p} = {mv}; "))
                .unwrap_or_default();
            format!("default: {{ {bind}return ({}); }}", d.body_expr)
        }
        None => format!("default: throw new Error(\"Match non-exhaustive: \" + String({mv}?._tag));"),
    };
    format!(
        "(() => {{\n  const {mv} = ({});\n  switch ({mv}._tag) {{\n  {}\n  {def_branch}\n  }}\n}})()",
        m.value_expr,
        cases.join("\n  ")
    )
}

/// Emit ONLY the minimal zero-dependency inline runtime helpers actually referenced by compiled code.
pub fn emit_inline_runtime_decls(rt: &RuntimeNames, used: &BTreeSet<RuntimeKey>) -> String {
    if used.is_empty() {
        return String::new();
    }
    let need = |k: RuntimeKey| used.contains(&k);
    let need_fail_cls = need(RuntimeKey::Fail)
        || need(RuntimeKey::IsFail)
        || need(RuntimeKey::RunSync)
        || need(RuntimeKey::RunSyncExit)
        || need(RuntimeKey::RunPromise)
        || need(RuntimeKey::RunPromiseExit)
        || need(RuntimeKey::SchemaFail)
        || need(RuntimeKey::MakeStandardSchema);
    let need_die_cls = need(RuntimeKey::Die)
        || need(RuntimeKey::UnwrapDie)
        || need(RuntimeKey::RunSync)
        || need(RuntimeKey::RunSyncExit)
        || need(RuntimeKey::RunPromise)
        || need(RuntimeKey::RunPromiseExit);
    let need_parse_err = need(RuntimeKey::SchemaFail) || need(RuntimeKey::SchemaThrow);

    let mut out = Vec::new();
    if need_fail_cls {
        out.push(format!(
            "class {} {{ constructor(e) {{ this.e = e; }} }}",
            rt.fail_cls
        ));
    }
    if need_die_cls {
        out.push(format!(
            "class {} {{ constructor(d, rs) {{ this.d = d; this.rs = rs; }} }}",
            rt.die_cls
        ));
    }
    if need(RuntimeKey::Fail) {
        out.push(format!("function {}(e) {{ return new {}(e); }}", rt.fail, rt.fail_cls));
    }
    if need(RuntimeKey::Die) {
        out.push(format!("function {}(d) {{ throw new {}(d); }}", rt.die, rt.die_cls));
    }
    if need(RuntimeKey::IsFail) {
        out.push(format!("function {}(v) {{ return v instanceof {}; }}", rt.is_fail, rt.fail_cls));
    }
    if need(RuntimeKey::UnwrapDie) {
        out.push(format!(
            "function {}(e) {{ return e instanceof {} ? e.d : e; }}",
            rt.unwrap_die, rt.die_cls
        ));
    }
    emit_runner_runtime_decls(rt, used, &mut out);
    emit_error_and_schema_runtime_decls(rt, used, need_parse_err, &mut out);
    out.join("\n")
}

fn emit_runner_runtime_decls(
    rt: &RuntimeNames,
    used: &BTreeSet<RuntimeKey>,
    out: &mut Vec<String>,
) {
    if used.contains(&RuntimeKey::RunSync) {
        out.push(format!(
            "function {}(t) {{ let r; try {{ r = t(); }} catch (e) {{ throw e instanceof {} ? e.d : e; }} if (r instanceof {}) throw r.e; return r; }}",
            rt.run_sync, rt.die_cls, rt.fail_cls
        ));
    }
    if used.contains(&RuntimeKey::RunSyncExit) {
        out.push(format!(
            "function {}(t) {{ let r; try {{ r = t(); }} catch (e) {{ if (e instanceof {die} && e.rs) return {{ _tag: \"Failure\", cause: {{ _tag: \"Die\", defect: e.d, reasons: e.rs }} }}; const d = e instanceof {die} ? e.d : e; return {{ _tag: \"Failure\", cause: {{ _tag: \"Die\", defect: d, reasons: [{{ _tag: \"Die\", defect: d }}] }} }}; }} if (r instanceof {fail}) return {{ _tag: \"Failure\", cause: {{ _tag: \"Fail\", error: r.e, reasons: r.rs || [{{ _tag: \"Fail\", error: r.e }}] }} }}; return {{ _tag: \"Success\", value: r }}; }}",
            rt.run_sync_exit, die = rt.die_cls, fail = rt.fail_cls
        ));
    }
    if used.contains(&RuntimeKey::RunPromise) {
        out.push(format!(
            "async function {}(t) {{ let r; try {{ r = await t(); }} catch (e) {{ throw e instanceof {} ? e.d : e; }} if (r instanceof {}) throw r.e; return r; }}",
            rt.run_promise, rt.die_cls, rt.fail_cls
        ));
    }
    if used.contains(&RuntimeKey::RunPromiseExit) {
        out.push(format!(
            "async function {}(t) {{ let r; try {{ r = await t(); }} catch (e) {{ if (e instanceof {die} && e.rs) return {{ _tag: \"Failure\", cause: {{ _tag: \"Die\", defect: e.d, reasons: e.rs }} }}; const d = e instanceof {die} ? e.d : e; return {{ _tag: \"Failure\", cause: {{ _tag: \"Die\", defect: d, reasons: [{{ _tag: \"Die\", defect: d }}] }} }}; }} if (r instanceof {fail}) return {{ _tag: \"Failure\", cause: {{ _tag: \"Fail\", error: r.e, reasons: r.rs || [{{ _tag: \"Fail\", error: r.e }}] }} }}; return {{ _tag: \"Success\", value: r }}; }}",
            rt.run_promise_exit, die = rt.die_cls, fail = rt.fail_cls
        ));
    }
    if used.contains(&RuntimeKey::ExitIsSuccess) {
        out.push(format!(
            "function {}(x) {{ return x._tag === \"Success\"; }}",
            rt.exit_is_success
        ));
    }
    if used.contains(&RuntimeKey::ExitIsFailure) {
        out.push(format!(
            "function {}(x) {{ return x._tag === \"Failure\"; }}",
            rt.exit_is_failure
        ));
    }
}

fn emit_error_and_schema_runtime_decls(
    rt: &RuntimeNames,
    used: &BTreeSet<RuntimeKey>,
    need_parse_err: bool,
    out: &mut Vec<String>,
) {
    if used.contains(&RuntimeKey::TaggedError) {
        out.push(format!(
            "function {}(tag) {{ function T(p) {{ const s = Object.create(new.target.prototype); s._tag = tag; s.name = tag; s.message = p && typeof p.message === \"string\" ? p.message : \"\"; if (p) Object.assign(s, p); return s; }} T.prototype = Object.create(Error.prototype, {{ constructor: {{ value: T, writable: true, configurable: true }}, stack: {{ get() {{ return new Error(this.message).stack; }}, configurable: true }} }}); return T; }}",
            rt.tagged_error
        ));
    }
    if need_parse_err {
        out.push(format!(
            "const {} = Object.create(Error.prototype, {{ name: {{ value: \"SchemaError\", enumerable: false, configurable: true }}, stack: {{ get() {{ return new Error(this.message).stack; }}, configurable: true }} }});",
            rt.parse_err_proto
        ));
        out.push(format!(
            "function {}(p, m) {{ const e = Object.create({}); e._tag = \"SchemaError\"; e.path = p; e.message = p === \"$\" ? m : p + \": \" + m; return e; }}",
            rt.make_parse_error, rt.parse_err_proto
        ));
    }
    if used.contains(&RuntimeKey::SchemaFail) {
        out.push(format!(
            "function {}(p, m) {{ return new {}({}(p, m)); }}",
            rt.schema_fail, rt.fail_cls, rt.make_parse_error
        ));
    }
    if used.contains(&RuntimeKey::SchemaThrow) {
        out.push(format!(
            "function {}(p, m) {{ throw {}(p, m); }}",
            rt.schema_throw, rt.make_parse_error
        ));
    }
    if used.contains(&RuntimeKey::UnknownError) {
        out.push(format!(
            "const {} = Object.create(Error.prototype, {{ name: {{ value: \"UnknownError\", enumerable: false, configurable: true }}, stack: {{ get() {{ return new Error(this.message).stack; }}, configurable: true }} }});",
            rt.unknown_err_proto
        ));
        out.push(format!(
            "function {}(c, m) {{ const e = Object.create({}); e._tag = \"UnknownError\"; e[\"~effect/Cause/UnknownError\"] = \"~effect/Cause/UnknownError\"; e.cause = c; e.message = m; return e; }}",
            rt.unknown_error, rt.unknown_err_proto
        ));
    }
    if used.contains(&RuntimeKey::MakeStandardSchema) {
        out.push(format!(
            "function {}(raw) {{ if (!raw || raw === \"$\") return []; const o = []; let i = raw.startsWith(\"$\") ? 1 : 0; while (i < raw.length) {{ const ch = raw[i]; if (ch === \".\") {{ i++; const s = i; while (i < raw.length && raw[i] !== \".\" && raw[i] !== \"[\") i++; if (i > s) o.push(raw.slice(s, i)); }} else if (ch === \"[\") {{ i++; if (raw[i] === '\"') {{ const s = i; i++; while (i < raw.length) {{ if (raw[i] === \"\\\\\") {{ i += 2; continue; }} if (raw[i] === '\"') {{ i++; break; }} i++; }} const q = raw.slice(s, i); try {{ o.push(JSON.parse(q)); }} catch {{ o.push(q.slice(1, -1)); }} if (raw[i] === \"]\") i++; }} else {{ const e = raw.indexOf(\"]\", i); if (e === -1) break; const inner = raw.slice(i, e); const n = Number(inner); o.push(Number.isInteger(n) && String(n) === inner ? n : inner); i = e + 1; }} }} else {{ const s = i; while (i < raw.length && raw[i] !== \".\" && raw[i] !== \"[\") i++; if (i > s) o.push(raw.slice(s, i)); }} }} return o; }}",
            rt.parse_std_path
        ));
        out.push(format!(
            "function {}(v) {{ return {{ \"~standard\": {{ version: 1, vendor: \"effect\", validate(x) {{ const r = v(x); if (r instanceof {}) {{ const err = r.e; const path = {}(typeof err?.path === \"string\" ? err.path : \"$\"); const message = typeof err?.message === \"string\" ? err.message : \"Validation failed\"; return {{ issues: [path.length > 0 ? {{ message, path }} : {{ message }}] }}; }} return {{ value: r }}; }} }} }}; }}",
            rt.make_standard_schema, rt.fail_cls, rt.parse_std_path
        ));
    }
}
