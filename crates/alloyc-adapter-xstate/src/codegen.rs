//! Pure JavaScript code generator and inline zero-dependency runtime emitter
//! for `alloyc-adapter-xstate`.
//!
//! Emits a flat integer-tagged `switch (a._s) { case 0: switch (ev.type) { ... } }`
//! zero-allocation transition function with zero `eval` / `new Function`.

use crate::ir::{
    AssignValueIr, CompiledFnExpr, ContextInitIr, FlatFsmIr, FlatStateIr, FlatTransitionIr,
    OutputSpecIr, ParamsMode, ResolvedActionIr, ResolvedGuardIr,
};
use rustc_hash::FxHashMap;

#[derive(Debug, Clone)]
pub struct XStateRuntimeRefs {
    pub make_machine: String,
    pub create_actor: String,
    pub snap_class: String,
    pub actor_class: String,
    pub status_names: String,
    pub match_struct: String,
}

impl XStateRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            make_machine: format!("{prefix}_makeMachine"),
            create_actor: format!("{prefix}_createActor"),
            snap_class: format!("{prefix}_XSnap"),
            actor_class: format!("{prefix}_XActor"),
            status_names: format!("{prefix}_ST"),
            match_struct: format!("{prefix}_ms"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmittedFsm {
    /// Expression creating the compiled machine descriptor via `_makeMachine(...)`.
    pub machine_expr: String,
    /// Hoisted helper declarations (scalarized guards/actions/drain/init/step/can).
    pub helper_decls: String,
}

/// Emit the minimal zero-dependency XState runtime inline so `xstate` can be stripped 100%.
pub fn emit_inline_xstate_runtime(rt: &XStateRuntimeRefs, include_create_actor: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "const {st}=[\"active\",\"done\",\"stopped\",\"error\"];\
function {ms}(v,q){{\
if(typeof q===\"string\"){{if(typeof v===\"string\")return v===q;if(v!==null&&typeof v===\"object\")return Object.prototype.hasOwnProperty.call(v,q);return false;}}\
if(q===null||typeof q!==\"object\"||v===null||typeof v!==\"object\")return false;\
const ks=Object.keys(q);\
for(let i=0;i<ks.length;i++){{const k=ks[i];if(!Object.prototype.hasOwnProperty.call(v,k))return false;if(!{ms}(v[k],q[k]))return false;}}\
return true;\
}}\
class {snap}{{\
constructor(m,s,c,st,o,err){{this._m=m;this._s=s;this.value=m.values[s];this.context=c;this.status={st}[st]??\"active\";this.output=o;this.error=err;this._tc=null;}}\
get tags(){{if(this._tc===null)this._tc=new Set(this._m.tagSets[this._s]??[]);return this._tc;}}\
matches(v){{const p=this._m.matchSets[this._s];if(!p)return false;if(typeof v===\"string\")return p.includes(v);return {ms}(this.value,v);}}\
can(e){{if(this.status!==\"active\")return false;return this._m.can(this._s,this.context,e);}}\
hasTag(t){{const ts=this._m.tagSets[this._s];return ts!==undefined&&ts.includes(t);}}\
}}\
class {actor}{{\
constructor(m,inp){{this.__ak_actor=1;this._m=m;this._s=0;this._c=undefined;this._st=0;this._out=undefined;this._err=undefined;this._started=false;this._pending=null;this._subs=null;this._busy=false;this._q=null;this._snap=null;this._snapS=-1;this._snapC=undefined;this._snapSt=-1;m.init(this,inp);}}\
_defer(fn){{if(this._started){{fn();}}else{{if(this._pending===null)this._pending=[];this._pending.push(fn);}}}}\
_fail(err){{this._st=3;this._err=err;this._snap=null;this._q=null;const subs=this._subs;this._subs=null;if(subs!==null){{for(let i=0;i<subs.length;i++){{const o=subs[i].o;if(typeof o!==\"function\")o.error?.(err);}}}}}}\
start(){{if(this._started||this._st===2||this._st===3)return this;this._started=true;const p=this._pending;if(p!==null){{this._pending=null;try{{for(let i=0;i<p.length;i++)p[i]();}}catch(err){{this._fail(err);return this;}}}}if(this._subs!==null){{this._busy=true;try{{this._notify();}}finally{{this._busy=false;}}}}this._drainQueue();return this;}}\
send(e){{if(this._st!==0)return;if(!this._started||this._busy){{if(this._q===null)this._q=[];this._q.push(e);return;}}this._busy=true;try{{this._m.step(this,e);}}catch(err){{this._busy=false;this._fail(err);return;}}try{{if(this._subs!==null)this._notify();}}finally{{this._busy=false;}}this._drainQueue();}}\
_drainQueue(){{while(this._q!==null&&this._q.length>0&&this._st===0){{const ne=this._q.shift();if(!ne)break;this._busy=true;try{{this._m.step(this,ne);}}catch(err){{this._busy=false;this._fail(err);return;}}try{{if(this._subs!==null)this._notify();}}finally{{this._busy=false;}}}}}}\
stop(){{if(this._st===0){{this._st=2;this._snap=null;this._q=null;const subs=this._subs;this._subs=null;if(subs!==null){{for(let i=0;i<subs.length;i++){{const o=subs[i].o;if(typeof o!==\"function\")o.complete?.();}}}}}}return this;}}\
getSnapshot(){{if(this._snap!==null&&this._snapS===this._s&&this._snapC===this._c&&this._snapSt===this._st)return this._snap;const s=new {snap}(this._m,this._s,this._c,this._st,this._out,this._err);this._snap=s;this._snapS=this._s;this._snapC=this._c;this._snapSt=this._st;return s;}}\
subscribe(sub){{if(this._started&&this._st===1){{if(typeof sub!==\"function\")sub.complete?.();return{{unsubscribe(){{}}}};}}if(this._st===2){{if(typeof sub!==\"function\")sub.complete?.();return{{unsubscribe(){{}}}};}}if(this._st===3){{if(typeof sub!==\"function\")sub.error?.(this._err);return{{unsubscribe(){{}}}};}}if(this._subs===null)this._subs=[];const entry={{o:sub}};this._subs.push(entry);return{{unsubscribe:()=>{{if(!this._subs)return;const idx=this._subs.indexOf(entry);if(idx!==-1)this._subs.splice(idx,1);}}}};}}\
_notify(){{if(this._subs===null||this._subs.length===0)return;const s=this.getSnapshot();const done=this._st===1;const subs=this._subs.slice();if(done)this._subs=null;for(let i=0;i<subs.length;i++){{const sub=subs[i].o;if(typeof sub===\"function\")sub(s);else sub.next?.(s);}}if(done){{for(let i=0;i<subs.length;i++){{const sub=subs[i].o;if(typeof sub!==\"function\")sub.complete?.();}}}}}}\
}}\
function {mm}(d){{return{{__ak_fsm:1,...d}};}}",
        st = rt.status_names,
        ms = rt.match_struct,
        snap = rt.snap_class,
        actor = rt.actor_class,
        mm = rt.make_machine,
    ));
    if include_create_actor {
        out.push_str(&format!(
            "\nfunction {ca}(m,o){{return new {actor}(m,o?.input);}}",
            ca = rt.create_actor,
            actor = rt.actor_class,
        ));
    }
    out
}

use alloyc_mir::is_valid_js_ident;

fn safe_prop_key(key: &str) -> String {
    if is_valid_js_ident(key) {
        key.to_string()
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    }
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

struct FnPool {
    prefix: String,
    by_key: FxHashMap<String, String>,
    decls: Vec<String>,
}

impl FnPool {
    fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            by_key: FxHashMap::default(),
            decls: Vec::new(),
        }
    }

    fn intern(&mut self, fn_expr: &CompiledFnExpr) -> (String, bool) {
        let (key, is_scalar) = match fn_expr {
            CompiledFnExpr::Scalar {
                ctx_param,
                ev_param,
                params_param,
                body_js,
                is_block,
            } => (
                format!(
                    "S|{}|{}|{}|{}|{}",
                    ctx_param.as_deref().unwrap_or(""),
                    ev_param.as_deref().unwrap_or(""),
                    params_param.as_deref().unwrap_or(""),
                    if *is_block { "B" } else { "E" },
                    body_js
                ),
                true,
            ),
            CompiledFnExpr::Raw { fn_js } => (format!("R|{fn_js}"), false),
        };

        if let Some(existing) = self.by_key.get(&key) {
            return (existing.clone(), is_scalar);
        }

        let name = format!("{}_f{}", self.prefix, self.decls.len());
        self.by_key.insert(key, name.clone());

        match fn_expr {
            CompiledFnExpr::Scalar {
                ctx_param,
                ev_param,
                params_param,
                body_js,
                is_block,
            } => {
                let p_ctx = ctx_param.as_deref().unwrap_or("__u0");
                let p_ev = ev_param.as_deref().unwrap_or("__u1");
                let sig = match params_param.as_deref() {
                    Some(p_par) => format!("({p_ctx}, {p_ev}, {p_par})"),
                    None => format!("({p_ctx}, {p_ev})"),
                };
                let body = if *is_block {
                    body_js.clone()
                } else {
                    format!("({body_js})")
                };
                self.decls.push(format!("const {name} = {sig} => {body};"));
            }
            CompiledFnExpr::Raw { fn_js } => {
                self.decls.push(format!("const {name} = ({fn_js});"));
            }
        }

        (name, is_scalar)
    }

    fn emit_decls(&self) -> String {
        self.decls.join("\n")
    }
}

#[derive(Clone, Copy)]
enum EffectMode {
    Direct,
    InitDefer,
    MaybeDefer,
}

fn emit_call(
    pool: &mut FnPool,
    fn_expr: &CompiledFnExpr,
    ctx_var: &str,
    ev_var: &str,
    params_var: Option<&str>,
) -> String {
    let (name, is_scalar) = pool.intern(fn_expr);
    if is_scalar {
        match params_var {
            Some(pv) => format!("{name}({ctx_var}, {ev_var}, {pv})"),
            None => format!("{name}({ctx_var}, {ev_var})"),
        }
    } else {
        match params_var {
            Some(pv) => format!("{name}({{ context: {ctx_var}, event: {ev_var} }}, {pv})"),
            None => format!("{name}({{ context: {ctx_var}, event: {ev_var} }})"),
        }
    }
}

fn emit_params_expr(
    params_js: &str,
    params_mode: Option<ParamsMode>,
    ctx_var: &str,
    ev_var: &str,
) -> String {
    match params_mode {
        Some(ParamsMode::Fn) => format!("({params_js})({{ context: {ctx_var}, event: {ev_var} }})"),
        Some(ParamsMode::Dynamic) => format!(
            "((__pv) => typeof __pv === \"function\" ? __pv({{ context: {ctx_var}, event: {ev_var} }}) : __pv)({params_js})"
        ),
        Some(ParamsMode::Expr) | None => format!("({params_js})"),
    }
}

fn emit_guard_expr(
    pool: &mut FnPool,
    guard: &ResolvedGuardIr,
    ctx_var: &str,
    ev_var: &str,
) -> String {
    match guard {
        ResolvedGuardIr::Fn {
            fn_expr,
            params_js,
            params_mode,
        } => {
            let p_expr = params_js
                .as_deref()
                .map(|pjs| emit_params_expr(pjs, *params_mode, ctx_var, ev_var));
            format!(
                "Boolean({})",
                emit_call(pool, fn_expr, ctx_var, ev_var, p_expr.as_deref())
            )
        }
        ResolvedGuardIr::Not(inner) => {
            format!("!({})", emit_guard_expr(pool, inner, ctx_var, ev_var))
        }
        ResolvedGuardIr::And(gs) => {
            if gs.is_empty() {
                "true".to_string()
            } else {
                let parts: Vec<String> = gs
                    .iter()
                    .map(|g| emit_guard_expr(pool, g, ctx_var, ev_var))
                    .collect();
                format!("({})", parts.join(" && "))
            }
        }
        ResolvedGuardIr::Or(gs) => {
            if gs.is_empty() {
                "false".to_string()
            } else {
                let parts: Vec<String> = gs
                    .iter()
                    .map(|g| emit_guard_expr(pool, g, ctx_var, ev_var))
                    .collect();
                format!("({})", parts.join(" || "))
            }
        }
    }
}

fn emit_action_stmts(
    pool: &mut FnPool,
    actions: &[ResolvedActionIr],
    ctx_var: &str,
    ev_var: &str,
    mode: EffectMode,
    tmp_counter: &mut usize,
) -> Vec<String> {
    let mut out = Vec::new();
    for act in actions {
        let (params_js, params_mode) = match act {
            ResolvedActionIr::AssignObject {
                params_js,
                params_mode,
                ..
            }
            | ResolvedActionIr::AssignFn {
                params_js,
                params_mode,
                ..
            }
            | ResolvedActionIr::EffectFn {
                params_js,
                params_mode,
                ..
            } => (params_js.as_deref(), *params_mode),
        };

        let p_var = params_js.map(|pjs| {
            let pv = format!("__p{}", *tmp_counter);
            *tmp_counter += 1;
            let p_expr = emit_params_expr(pjs, params_mode, ctx_var, ev_var);
            out.push(format!("const {pv} = {p_expr};"));
            pv
        });

        match act {
            ResolvedActionIr::AssignObject { entries, .. } => {
                let fields: Vec<String> = entries
                    .iter()
                    .map(|entry| {
                        let key_str = safe_prop_key(&entry.key);
                        match &entry.value {
                            AssignValueIr::Expr(expr_js) => format!("{key_str}: ({expr_js})"),
                            AssignValueIr::Dynamic(expr_js) => {
                                let call_args = match p_var.as_deref() {
                                    Some(pv) => {
                                        format!("{{ context: {ctx_var}, event: {ev_var} }}, {pv}")
                                    }
                                    None => format!("{{ context: {ctx_var}, event: {ev_var} }}"),
                                };
                                format!(
                                    "{key_str}: ((__av) => typeof __av === \"function\" ? __av({call_args}) : __av)({expr_js})"
                                )
                            }
                            AssignValueIr::Fn(fn_expr) => {
                                format!(
                                    "{key_str}: {}",
                                    emit_call(pool, fn_expr, ctx_var, ev_var, p_var.as_deref())
                                )
                            }
                        }
                    })
                    .collect();
                out.push(format!("{ctx_var} = {{ ...{ctx_var}, {} }};", fields.join(", ")));
            }
            ResolvedActionIr::AssignFn { fn_expr, .. } => {
                let call = emit_call(pool, fn_expr, ctx_var, ev_var, p_var.as_deref());
                out.push(format!("{ctx_var} = {{ ...{ctx_var}, ...({call}) }};"));
            }
            ResolvedActionIr::EffectFn { fn_expr, .. } => match mode {
                EffectMode::Direct => {
                    let call = emit_call(pool, fn_expr, ctx_var, ev_var, p_var.as_deref());
                    out.push(format!("{call};"));
                }
                EffectMode::InitDefer => {
                    let snap_c = format!("__dc{}", *tmp_counter);
                    *tmp_counter += 1;
                    let snap_e = format!("__de{}", *tmp_counter);
                    *tmp_counter += 1;
                    out.push(format!("const {snap_c} = {ctx_var}, {snap_e} = {ev_var};"));
                    let call = emit_call(pool, fn_expr, &snap_c, &snap_e, p_var.as_deref());
                    out.push(format!("a._defer(() => {{ {call}; }});"));
                }
                EffectMode::MaybeDefer => {
                    let snap_c = format!("__dc{}", *tmp_counter);
                    *tmp_counter += 1;
                    let snap_e = format!("__de{}", *tmp_counter);
                    *tmp_counter += 1;
                    let direct_call = emit_call(pool, fn_expr, ctx_var, ev_var, p_var.as_deref());
                    let defer_call = emit_call(pool, fn_expr, &snap_c, &snap_e, p_var.as_deref());
                    out.push(format!("if (a._started) {{ {direct_call}; }}"));
                    out.push(format!(
                        "else {{ const {snap_c} = {ctx_var}, {snap_e} = {ev_var}; a._defer(() => {{ {defer_call}; }}); }}"
                    ));
                }
            },
        }
    }
    out
}

fn emit_output_value_expr(
    pool: &mut FnPool,
    out_spec: Option<&OutputSpecIr>,
    ctx_var: &str,
    ev_var: &str,
) -> String {
    let Some(spec) = out_spec else {
        return "undefined".to_string();
    };
    match spec {
        OutputSpecIr::Expr(expr_js) => format!("({expr_js})"),
        OutputSpecIr::Dynamic(expr_js) => format!(
            "((__ov) => typeof __ov === \"function\" ? __ov({{ context: {ctx_var}, event: {ev_var} }}) : __ov)({expr_js})"
        ),
        OutputSpecIr::Fn(fn_expr) => emit_call(pool, fn_expr, ctx_var, ev_var, None),
    }
}

fn emit_final_completion_stmts(
    pool: &mut FnPool,
    fsm: &FlatFsmIr,
    target_state: &FlatStateIr,
    ctx_var: &str,
    ev_var: &str,
    mode: EffectMode,
    tmp_counter: &mut usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    let out_spec = fsm
        .machine_output
        .as_ref()
        .or(target_state.final_output.as_ref());
    lines.push("a._st = 1;".to_string());
    lines.push(format!(
        "a._out = {};",
        emit_output_value_expr(pool, out_spec, ctx_var, ev_var)
    ));
    if !target_state.final_exit_actions.is_empty() {
        lines.extend(emit_action_stmts(
            pool,
            &target_state.final_exit_actions,
            ctx_var,
            ev_var,
            mode,
            tmp_counter,
        ));
        lines.push(format!("a._c = {ctx_var};"));
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn emit_transition_body(
    pool: &mut FnPool,
    fsm: &FlatFsmIr,
    tr: &FlatTransitionIr,
    ctx_var: &str,
    ev_var: &str,
    mode: EffectMode,
    drain_fn_name: Option<&str>,
    is_inside_drain: bool,
    tmp_counter: &mut usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    // Strict SCXML / XState v5 ordering: exit -> transition actions -> entry
    lines.extend(emit_action_stmts(
        pool,
        &tr.exit_actions,
        ctx_var,
        ev_var,
        mode,
        tmp_counter,
    ));
    lines.extend(emit_action_stmts(
        pool,
        &tr.transition_actions,
        ctx_var,
        ev_var,
        mode,
        tmp_counter,
    ));
    lines.extend(emit_action_stmts(
        pool,
        &tr.entry_actions,
        ctx_var,
        ev_var,
        mode,
        tmp_counter,
    ));

    let target_state = fsm.states.get(tr.target_state_id);
    if !tr.is_targetless {
        lines.push(format!("a._s = {};", tr.target_state_id));
    }
    lines.push(format!("a._c = {ctx_var};"));

    if !tr.is_targetless && target_state.is_some_and(|st| st.is_top_level_final) {
        if let Some(st) = target_state {
            lines.extend(emit_final_completion_stmts(
                pool,
                fsm,
                st,
                ctx_var,
                ev_var,
                mode,
                tmp_counter,
            ));
        }
    } else if is_inside_drain {
        lines.push(format!(
            "__entered = {};",
            if tr.enters_target_leaf { 1 } else { 0 }
        ));
    } else if let Some(drain_name) = drain_fn_name {
        lines.push(format!(
            "{drain_name}(a, {ev_var}, {});",
            if tr.enters_target_leaf { 1 } else { 0 }
        ));
    }

    lines
}

#[allow(clippy::too_many_arguments)]
fn emit_branch_list(
    pool: &mut FnPool,
    fsm: &FlatFsmIr,
    branches: &[FlatTransitionIr],
    ctx_var: &str,
    ev_var: &str,
    mode: EffectMode,
    drain_fn_name: Option<&str>,
    is_inside_drain: bool,
    ret_on_match: &str,
    tmp_counter: &mut usize,
    indent: &str,
) -> String {
    let mut parts = Vec::new();
    for (i, b) in branches.iter().enumerate() {
        let mut body_lines = emit_transition_body(
            pool,
            fsm,
            b,
            ctx_var,
            ev_var,
            mode,
            drain_fn_name,
            is_inside_drain,
            tmp_counter,
        );
        body_lines.push(ret_on_match.to_string());
        let indented_body = body_lines
            .iter()
            .map(|l| format!("{indent}  {l}"))
            .collect::<Vec<_>>()
            .join("\n");

        match &b.guard {
            None => {
                if i == 0 {
                    parts.push(
                        body_lines
                            .iter()
                            .map(|l| format!("{indent}{l}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                } else {
                    parts.push(format!("{indent}else {{\n{indented_body}\n{indent}}}"));
                }
                break;
            }
            Some(g) => {
                let cond = emit_guard_expr(pool, g, ctx_var, ev_var);
                let kw = if i == 0 { "if" } else { "else if" };
                parts.push(format!(
                    "{indent}{kw} ({cond}) {{\n{indented_body}\n{indent}}}"
                ));
            }
        }
    }
    parts.join("\n")
}

fn emit_can_expr(pool: &mut FnPool, branches: &[FlatTransitionIr], idx: usize) -> String {
    let Some(b) = branches.get(idx) else {
        return "false".to_string();
    };
    let effectful = !b.is_targetless || !b.transition_actions.is_empty();
    let matched_str = if effectful { "true" } else { "false" };
    let Some(guard) = &b.guard else {
        return matched_str.to_string();
    };
    let g_expr = emit_guard_expr(pool, guard, "ctx", "ev");
    let rest_str = emit_can_expr(pool, branches, idx + 1);
    if effectful && rest_str == "false" {
        return g_expr;
    }
    format!("({g_expr} ? {matched_str} : {rest_str})")
}

/// Emit a complete flat integer-tagged FSM implementation for `fsm`.
pub fn emit_flat_fsm(fsm: &FlatFsmIr, prefix: &str, rt: &XStateRuntimeRefs) -> EmittedFsm {
    let mut pool = FnPool::new(prefix);
    let mut tmp_counter = 0usize;

    let drain_name = if fsm.has_always_or_nested_done {
        Some(format!("{prefix}_drain"))
    } else {
        None
    };
    let init_name = format!("{prefix}_init");
    let step_name = format!("{prefix}_step");
    let can_name = format!("{prefix}_can");

    // 1. Optional drain loop for eventless `always` and nested `onDone` microsteps
    let mut drain_decl = String::new();
    if let Some(dname) = drain_name.as_deref() {
        let mut drain_cases = Vec::new();
        for st in &fsm.states {
            let has_always = !st.always_branches.is_empty();
            if st.on_done.is_none() && !has_always {
                continue;
            }
            let mut case_lines = Vec::new();
            case_lines.push(format!("      case {}: {{", st.id));

            if let Some(od) = &st.on_done {
                let out_expr = emit_output_value_expr(&mut pool, od.output.as_ref(), "ctx", "ev");
                case_lines.push("        if (__entered) {".to_string());
                case_lines.push("          __entered = 0;".to_string());
                case_lines.push(format!(
                    "          const __doneEv = {{ type: {}, output: {out_expr} }};",
                    json_str(&od.done_event_type)
                ));
                case_lines.push(emit_branch_list(
                    &mut pool,
                    fsm,
                    &od.branches,
                    "ctx",
                    "__doneEv",
                    EffectMode::MaybeDefer,
                    None,
                    true,
                    "__prog = 1; break;",
                    &mut tmp_counter,
                    "          ",
                ));
                case_lines.push("        }".to_string());
            }

            if has_always {
                let always_block = emit_branch_list(
                    &mut pool,
                    fsm,
                    &st.always_branches,
                    "ctx",
                    "ev",
                    EffectMode::MaybeDefer,
                    None,
                    true,
                    "__prog = 1; break;",
                    &mut tmp_counter,
                    "        ",
                );
                if st.on_done.is_some() {
                    case_lines.push("        if (!__prog) {".to_string());
                    case_lines.push(always_block);
                    case_lines.push("        }".to_string());
                } else {
                    case_lines.push(always_block);
                }
            }

            case_lines.push("        break;".to_string());
            case_lines.push("      }".to_string());
            drain_cases.push(case_lines.join("\n"));
        }

        drain_decl = format!(
            "function {dname}(a, ev, __entered) {{\n\
  for (let __iter = 0; __iter < 1000 && a._st === 0; __iter++) {{\n\
    const __prevS = a._s;\n\
    const __prevC = a._c;\n\
    let ctx = __prevC;\n\
    let __prog = 0;\n\
    switch (__prevS) {{\n\
{}\n\
    }}\n\
    if (!__prog || (a._s === __prevS && a._c === __prevC)) break;\n\
  }}\n\
}}",
            drain_cases.join("\n")
        );
    }

    // 2. Initial transition function `init(a, input)`
    // Audit #17 Round 3:
    // - Omitted `context` defaults to `{}` in XState v5 (NOT `undefined`!).
    // - Literal `context: { tick: ++tick }` (`ContextInitIr::Expr`) is evaluated ONCE at
    //   `createMachine(...)` time (`a._m.ctx`), NOT re-evaluated per actor creation!
    let mut init_lines = Vec::new();
    init_lines.push("  const ev = { type: \"xstate.init\", input };".to_string());
    let machine_ctx_field = match &fsm.context_init {
        ContextInitIr::None => {
            init_lines.push("  let ctx = {};".to_string());
            None
        }
        ContextInitIr::Expr(expr_js) => {
            init_lines.push("  let ctx = a._m.ctx;".to_string());
            Some(expr_js.clone())
        }
        ContextInitIr::Factory(fn_js) => {
            init_lines.push(format!("  let ctx = ({fn_js})({{ input }});"));
            None
        }
        ContextInitIr::Dynamic(expr_js) => {
            init_lines.push(
                "  const __ci = a._m.ctx;\n  let ctx = typeof __ci === \"function\" ? __ci({ input }) : __ci;".to_string(),
            );
            Some(expr_js.clone())
        }
    };
    init_lines.push(format!("  a._s = {};", fsm.initial_state_id));
    init_lines.push("  a._c = ctx;".to_string());
    for l in emit_action_stmts(
        &mut pool,
        &fsm.initial_entry_actions,
        "ctx",
        "ev",
        EffectMode::InitDefer,
        &mut tmp_counter,
    ) {
        init_lines.push(format!("  {l}"));
    }
    init_lines.push("  a._c = ctx;".to_string());

    if let Some(init_state) = fsm.states.get(fsm.initial_state_id) {
        if init_state.is_top_level_final {
            for l in emit_final_completion_stmts(
                &mut pool,
                fsm,
                init_state,
                "ctx",
                "ev",
                EffectMode::InitDefer,
                &mut tmp_counter,
            ) {
                init_lines.push(format!("  {l}"));
            }
        } else if let Some(dname) = drain_name.as_deref() {
            init_lines.push(format!("  {dname}(a, ev, 1);"));
        }
    }

    let init_decl = format!("function {init_name}(a, input) {{\n{}\n}}", init_lines.join("\n"));

    // 3. Flat integer-tagged transition function `step(a, ev)`
    let mut step_state_cases = Vec::new();
    for st in &fsm.states {
        if st.event_cases.is_empty() && st.wildcard_branches.is_empty() {
            if let Some(dname) = drain_name.as_deref()
                && !st.always_branches.is_empty() {
                    step_state_cases.push(format!(
                        "    case {}:\n      {dname}(a, ev, 0);\n      return 0;",
                        st.id
                    ));
                }
            continue;
        }

        let mut ev_cases = Vec::new();
        for ec in &st.event_cases {
            let branch_code = emit_branch_list(
                &mut pool,
                fsm,
                &ec.branches,
                "ctx",
                "ev",
                EffectMode::Direct,
                drain_name.as_deref(),
                false,
                "return 1;",
                &mut tmp_counter,
                "          ",
            );
            ev_cases.push(format!(
                "        case {}: {{\n{branch_code}\n          break;\n        }}",
                json_str(&ec.event_type)
            ));
        }

        if !st.wildcard_branches.is_empty() {
            let wild_code = emit_branch_list(
                &mut pool,
                fsm,
                &st.wildcard_branches,
                "ctx",
                "ev",
                EffectMode::Direct,
                drain_name.as_deref(),
                false,
                "return 1;",
                &mut tmp_counter,
                "          ",
            );
            ev_cases.push(format!(
                "        default: {{\n{wild_code}\n          break;\n        }}"
            ));
        }

        let post_no_match = match drain_name.as_deref() {
            Some(dname) => format!("\n      {dname}(a, ev, 0);"),
            None => String::new(),
        };
        step_state_cases.push(format!(
            "    case {}:\n      switch (ev.type) {{\n{}\n      }}{post_no_match}\n      return 0;",
            st.id,
            ev_cases.join("\n")
        ));
    }

    let step_decl = format!(
        "function {step_name}(a, ev) {{\n  let ctx = a._c;\n  switch (a._s) {{\n{}\n  }}\n  return 0;\n}}",
        step_state_cases.join("\n")
    );

    // 4. Pure side-effect-free `can(s, ctx, ev)`
    let mut can_state_cases = Vec::new();
    for st in &fsm.states {
        if st.event_cases.is_empty() && st.wildcard_branches.is_empty() {
            continue;
        }
        let mut ev_cases = Vec::new();
        for ec in &st.event_cases {
            let can_expr = emit_can_expr(&mut pool, &ec.branches, 0);
            ev_cases.push(format!(
                "        case {}: return {can_expr};",
                json_str(&ec.event_type)
            ));
        }
        if !st.wildcard_branches.is_empty() {
            let can_expr = emit_can_expr(&mut pool, &st.wildcard_branches, 0);
            ev_cases.push(format!("        default: return {can_expr};"));
        }
        can_state_cases.push(format!(
            "    case {}:\n      switch (ev.type) {{\n{}\n      }}\n      return false;",
            st.id,
            ev_cases.join("\n")
        ));
    }

    let can_decl = format!(
        "function {can_name}(s, ctx, ev) {{\n  switch (s) {{\n{}\n  }}\n  return false;\n}}",
        can_state_cases.join("\n")
    );

    // 5. Static metadata arrays
    let values_json = serde_json::to_string(
        &fsm.states.iter().map(|s| &s.value).collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let match_sets_json = serde_json::to_string(
        &fsm.states.iter().map(|s| &s.match_paths).collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let tag_sets_json = serde_json::to_string(
        &fsm.states.iter().map(|s| &s.tags).collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let finals_json = serde_json::to_string(
        &fsm.states
            .iter()
            .map(|s| if s.is_top_level_final { 1u8 } else { 0u8 })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());

    let fn_decls = pool.emit_decls();
    let helper_decls = [fn_decls, drain_decl, init_decl, step_decl, can_decl]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    let ctx_prop = match machine_ctx_field {
        Some(expr_js) => format!("\n  ctx: ({expr_js}),"),
        None => String::new(),
    };
    let machine_expr = format!(
        "{}({{\n  id: {},{ctx_prop}\n  values: {values_json},\n  matchSets: {match_sets_json},\n  tagSets: {tag_sets_json},\n  finals: {finals_json},\n  init: {init_name},\n  step: {step_name},\n  can: {can_name},\n}})",
        rt.make_machine,
        json_str(&fsm.id),
    );

    EmittedFsm {
        machine_expr,
        helper_decls,
    }
}
