//! Target-specialized JavaScript codegen for `alloyc-adapter-nextjs`.
//!
//! Uses `alloyc-codegen-js` primitives (`emit_default_json_response_for_profile`,
//! `emit_hoisted_headers_for_profile`, `emit_fast_query_get_fn_for_profile`,
//! `emit_hoisted_string_dispatch_for_profile`, `js_string_literal`, `js_arg_expr`)
//! so generated code adapts automatically to `TargetProfile` (`workerd`, `bun`, `v8`, `generic`).

use crate::ir::{
    CompiledMatcherIr, MatcherPatternIr, MatcherSegment, NextResponseKind, NextjsRuntimeRefs,
    PathnameDispatchIr, ResponseInitIr, StaticHeaderEntry,
};
use alloyc_air::{StringDispatchArm, StringDispatchTable, TargetEngine, TargetProfile};
use alloyc_codegen_js::{
    emit_default_json_response_for_profile, emit_fast_query_get_fn_for_profile,
    emit_hoisted_headers_for_profile, emit_hoisted_string_dispatch_for_profile, js_arg_expr,
    js_object_property_key, js_string_literal, EmittedDispatch,
};
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;

/// Minimal inline runtime helpers emitted strictly on demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NextjsRuntimeFeature {
    PathFn,
    QueryFn,
    SearchFn,
    JsonHeadersMergeFn,
    RedirectFn,
    MiddlewareHeadersFn,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HoistedInitKey {
    status: u16,
    status_text: Option<String>,
    headers: Vec<StaticHeaderEntry>,
}

/// Deduplicated table of module-scoped hoisted constant `ResponseInit` declarations.
#[derive(Debug, Default)]
pub struct HoistedInitTable {
    prefix: String,
    index_by_key: FxHashMap<HoistedInitKey, String>,
    decls: Vec<String>,
}

impl HoistedInitTable {
    pub fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            index_by_key: FxHashMap::default(),
            decls: Vec::new(),
        }
    }

    /// Intern a constant `(status, status_text, headers)` `ResponseInit` and return its
    /// module-scoped identifier (e.g. `__ak_next_i0`).
    pub fn intern(
        &mut self,
        status: u16,
        status_text: Option<&str>,
        mut headers: Vec<StaticHeaderEntry>,
        target: &TargetProfile,
    ) -> String {
        headers.sort();
        let key = HoistedInitKey {
            status,
            status_text: status_text.map(str::to_string),
            headers: headers.clone(),
        };
        if let Some(existing) = self.index_by_key.get(&key) {
            return existing.clone();
        }

        let var_name = format!("{}_i{}", self.prefix, self.decls.len());
        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|h| (h.name.as_str(), h.value.as_str()))
            .collect();
        let hdrs_js = emit_hoisted_headers_for_profile(&pairs, target);

        let decl = match status_text {
            Some(st) => format!(
                "const {var_name}={{status:{status},statusText:{},headers:{hdrs_js}}};",
                js_string_literal(st)
            ),
            None => format!("const {var_name}={{status:{status},headers:{hdrs_js}}};"),
        };

        self.decls.push(decl);
        self.index_by_key.insert(key, var_name.clone());
        var_name
    }

    pub fn declarations(&self) -> &[String] {
        &self.decls
    }
}

/// Lower a `NextResponse.*(...)` IR site into a target-tuned native `Response` expression.
pub fn emit_next_response_expr(
    kind: &NextResponseKind,
    rt: &NextjsRuntimeRefs,
    hoisted: &mut HoistedInitTable,
    used_runtime: &mut BTreeSet<NextjsRuntimeFeature>,
    target: &TargetProfile,
) -> String {
    match kind {
        NextResponseKind::Json {
            payload_js,
            static_json,
            init,
        } => emit_json_expr(
            payload_js,
            static_json.as_deref(),
            init.as_ref(),
            rt,
            hoisted,
            used_runtime,
            target,
        ),
        NextResponseKind::Redirect {
            url_js,
            static_url,
            url_is_new_url_expr,
            init,
        } => emit_redirect_expr(
            url_js,
            static_url.as_deref(),
            *url_is_new_url_expr,
            init,
            rt,
            hoisted,
            used_runtime,
            target,
        ),
        NextResponseKind::Next { init } => {
            emit_middleware_pass_expr("x-middleware-next", "1", None, false, init.as_ref(), rt, hoisted, used_runtime, target)
        }
        NextResponseKind::Rewrite {
            dest_js,
            static_dest,
            dest_is_new_url_expr,
            init,
        } => {
            if let Some(static_url) = static_dest.as_deref() {
                emit_middleware_pass_expr(
                    "x-middleware-rewrite",
                    static_url,
                    None,
                    false,
                    init.as_ref(),
                    rt,
                    hoisted,
                    used_runtime,
                    target,
                )
            } else {
                emit_middleware_pass_expr(
                    "x-middleware-rewrite",
                    "",
                    Some(dest_js.as_str()),
                    *dest_is_new_url_expr,
                    init.as_ref(),
                    rt,
                    hoisted,
                    used_runtime,
                    target,
                )
            }
        }
    }
}

fn emit_json_expr(
    payload_js: &str,
    static_json: Option<&str>,
    init: Option<&ResponseInitIr>,
    rt: &NextjsRuntimeRefs,
    hoisted: &mut HoistedInitTable,
    used_runtime: &mut BTreeSet<NextjsRuntimeFeature>,
    target: &TargetProfile,
) -> String {
    let mut resolved = init.cloned().unwrap_or_default();
    let has_dynamic_headers = resolved.dynamic_headers_js.is_some();

    if !has_dynamic_headers && !resolved.has_static_header("content-type") {
        resolved.upsert_static_header("content-type", "application/json".to_string());
    }

    let body_expr = match static_json {
        Some(serialized) => js_string_literal(serialized),
        None => format!("JSON.stringify({})", js_arg_expr(payload_js)),
    };

    // Fast path: fully static init -> hoist constant ResponseInit with target-tuned Headers.
    if resolved.is_fully_static() {
        let status = resolved.static_status.unwrap_or(200);
        let init_var = hoisted.intern(
            status,
            resolved.status_text.as_deref(),
            resolved.static_headers.clone(),
            target,
        );

        // Pre-serialized static JSON ALWAYS beats Response.json (zero JSON.stringify + zero object alloc).
        if static_json.is_some() {
            return format!("new Response({body_expr},{init_var})");
        }

        // Dynamic payload with standard content-type: use target-specialized default JSON response.
        let is_default_ct = resolved
            .static_headers
            .iter()
            .find(|h| h.name == "content-type")
            .is_some_and(|h| h.value == "application/json");
        if is_default_ct && status == 200 && resolved.status_text.is_none() && resolved.static_headers.len() == 1 {
            return emit_default_json_response_for_profile(payload_js, &init_var, target);
        }
        if target.use_fast_json_response && target.engine != TargetEngine::V8 && is_default_ct {
            return format!("Response.json({},{init_var})", js_arg_expr(payload_js));
        }
        return format!("new Response({body_expr},{init_var})");
    }

    // Semi-static init (dynamic status and/or dynamic headers).
    let status_js = resolved
        .dynamic_status_js
        .as_deref()
        .map(js_arg_expr)
        .unwrap_or_else(|| resolved.static_status.unwrap_or(200).to_string());

    let headers_js = if let Some(dyn_h) = &resolved.dynamic_headers_js {
        used_runtime.insert(NextjsRuntimeFeature::JsonHeadersMergeFn);
        let merged = format!("{}({})", rt.json_hdrs_merge_fn, js_arg_expr(dyn_h));
        if resolved.static_headers.is_empty() {
            merged
        } else {
            // Apply folded static res.headers.set(...) overrides on top of dynamic headers
            let mut sets = String::new();
            for h in &resolved.static_headers {
                sets.push_str(&format!(
                    "r.set({},{});",
                    js_string_literal(&h.name),
                    js_string_literal(&h.value)
                ));
            }
            format!("(()=>{{const r={merged};{sets}return r}})()")
        }
    } else {
        let pairs: Vec<(&str, &str)> = resolved
            .static_headers
            .iter()
            .map(|h| (h.name.as_str(), h.value.as_str()))
            .collect();
        emit_hoisted_headers_for_profile(&pairs, target)
    };

    let init_obj = match &resolved.status_text {
        Some(st) => format!(
            "{{status:{status_js},statusText:{},headers:{headers_js}}}",
            js_string_literal(st)
        ),
        None => format!("{{status:{status_js},headers:{headers_js}}}"),
    };

    if static_json.is_none()
        && target.use_fast_json_response
        && target.engine != TargetEngine::V8
        && !has_dynamic_headers
    {
        format!("Response.json({},{init_obj})", js_arg_expr(payload_js))
    } else {
        format!("new Response({body_expr},{init_obj})")
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_redirect_expr(
    url_js: &str,
    static_url: Option<&str>,
    url_is_new_url_expr: bool,
    init: &ResponseInitIr,
    rt: &NextjsRuntimeRefs,
    hoisted: &mut HoistedInitTable,
    used_runtime: &mut BTreeSet<NextjsRuntimeFeature>,
    target: &TargetProfile,
) -> String {
    let status = init.static_status.unwrap_or(307);

    // Fully static redirect URL + static status + static headers -> zero-alloc hoisted ResponseInit!
    if let Some(url) = static_url
        && init.is_fully_static()
    {
        let mut hdrs = init.static_headers.clone();
        upsert_header(&mut hdrs, "location", url.to_string());
        let init_var = hoisted.intern(status, init.status_text.as_deref(), hdrs, target);
        return format!("new Response(null,{init_var})");
    }

    let status_js = init
        .dynamic_status_js
        .as_deref()
        .map(js_arg_expr)
        .unwrap_or_else(|| status.to_string());

    // Fast path for `NextResponse.redirect(new URL("/login", req.url))` with static/no headers.
    if url_is_new_url_expr
        && init.dynamic_headers_js.is_none()
        && init.status_text.is_none()
    {
        let mut pairs: Vec<String> = Vec::with_capacity(init.static_headers.len() + 1);
        for h in &init.static_headers {
            if !h.name.eq_ignore_ascii_case("location") {
                pairs.push(format!(
                    "{}:{}",
                    js_object_property_key(&h.name),
                    js_string_literal(&h.value)
                ));
            }
        }
        pairs.push(format!("location:({}).href", url_js.trim()));
        return format!(
            "new Response(null,{{status:{status_js},headers:{{{}}}}})",
            pairs.join(",")
        );
    }

    // General dynamic URL / headers path using compact runtime helper.
    used_runtime.insert(NextjsRuntimeFeature::RedirectFn);
    let url_arg = js_arg_expr(url_js);
    if let Some(dyn_h) = &init.dynamic_headers_js {
        format!(
            "{}({url_arg},{status_js},{})",
            rt.redirect_fn,
            js_arg_expr(dyn_h)
        )
    } else if init.static_headers.is_empty() {
        format!("{}({url_arg},{status_js})", rt.redirect_fn)
    } else {
        let obj = emit_plain_headers_object(&init.static_headers);
        format!("{}({url_arg},{status_js},{obj})", rt.redirect_fn)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_middleware_pass_expr(
    marker_header: &str,
    static_marker_val: &str,
    dynamic_dest_js: Option<&str>,
    dest_is_new_url_expr: bool,
    init: Option<&ResponseInitIr>,
    rt: &NextjsRuntimeRefs,
    hoisted: &mut HoistedInitTable,
    used_runtime: &mut BTreeSet<NextjsRuntimeFeature>,
    target: &TargetProfile,
) -> String {
    let resolved = init.cloned().unwrap_or_default();
    let status = resolved.static_status.unwrap_or(200);

    // Fully static `NextResponse.next()` or `NextResponse.rewrite("https://...")`
    if dynamic_dest_js.is_none() && resolved.is_fully_static() {
        let mut hdrs = resolved.static_headers.clone();
        upsert_header(&mut hdrs, marker_header, static_marker_val.to_string());
        let init_var = hoisted.intern(status, resolved.status_text.as_deref(), hdrs, target);
        return format!("new Response(null,{init_var})");
    }

    let status_js = resolved
        .dynamic_status_js
        .as_deref()
        .map(js_arg_expr)
        .unwrap_or_else(|| status.to_string());

    // Dynamic rewrite destination without request-header overrides or dynamic headers.
    if let Some(dest) = dynamic_dest_js
        && resolved.request_headers_js.is_none()
        && resolved.dynamic_headers_js.is_none()
        && resolved.status_text.is_none()
    {
        let dest_val = if dest_is_new_url_expr {
            format!("({}).href", dest.trim())
        } else {
            let d = js_arg_expr(dest);
            format!("(typeof ({d})===\"string\"?new URL({d}).href:({d}).href)")
        };
        let mut pairs: Vec<String> = Vec::with_capacity(resolved.static_headers.len() + 1);
        for h in &resolved.static_headers {
            if !h.name.eq_ignore_ascii_case(marker_header) {
                pairs.push(format!(
                    "{}:{}",
                    js_object_property_key(&h.name),
                    js_string_literal(&h.value)
                ));
            }
        }
        pairs.push(format!(
            "{}:{}",
            js_object_property_key(marker_header),
            dest_val
        ));
        return format!(
            "new Response(null,{{status:{status_js},headers:{{{}}}}})",
            pairs.join(",")
        );
    }

    // Request header override (`{ request: { headers } }`) or dynamic response headers.
    used_runtime.insert(NextjsRuntimeFeature::MiddlewareHeadersFn);
    let req_h_arg = resolved
        .request_headers_js
        .as_deref()
        .map(js_arg_expr)
        .unwrap_or_else(|| "null".to_string());
    let res_h_arg = if let Some(dyn_h) = &resolved.dynamic_headers_js {
        js_arg_expr(dyn_h)
    } else if !resolved.static_headers.is_empty() {
        emit_plain_headers_object(&resolved.static_headers)
    } else {
        "null".to_string()
    };
    let val_arg = match dynamic_dest_js {
        Some(dest) if dest_is_new_url_expr => format!("({}).href", dest.trim()),
        Some(dest) => {
            let d = js_arg_expr(dest);
            format!("(typeof ({d})===\"string\"?new URL({d}).href:({d}).href)")
        }
        None => js_string_literal(static_marker_val),
    };
    let hdrs_call = format!(
        "{}({req_h_arg},{res_h_arg},{},{val_arg})",
        rt.middleware_hdrs_fn,
        js_string_literal(marker_header)
    );
    match &resolved.status_text {
        Some(st) => format!(
            "new Response(null,{{status:{status_js},statusText:{},headers:{hdrs_call}}})",
            js_string_literal(st)
        ),
        None => format!("new Response(null,{{status:{status_js},headers:{hdrs_call}}})"),
    }
}

fn upsert_header(hdrs: &mut Vec<StaticHeaderEntry>, name: &str, value: String) {
    let lower = name.to_ascii_lowercase();
    if let Some(h) = hdrs.iter_mut().find(|h| h.name == lower) {
        h.value = value;
    } else {
        hdrs.push(StaticHeaderEntry { name: lower, value });
    }
}

fn emit_plain_headers_object(hdrs: &[StaticHeaderEntry]) -> String {
    let entries: Vec<String> = hdrs
        .iter()
        .map(|h| {
            format!(
                "{}:{}",
                js_object_property_key(&h.name),
                js_string_literal(&h.value)
            )
        })
        .collect();
    format!("{{{}}}", entries.join(","))
}

/// Emit a zero-RegExp compiled Next.js middleware matcher predicate function
/// `function {fn_name}(p) { ... }`.
pub fn emit_matcher_predicate(
    matcher: &CompiledMatcherIr,
    fn_name: &str,
    prefix: &str,
    target: &TargetProfile,
) -> String {
    if matcher.patterns.is_empty() {
        return format!("function {fn_name}(){{return false}}");
    }

    let mut exacts: Vec<&str> = Vec::new();
    let mut other_checks: Vec<String> = Vec::new();
    let mut needs_segment_split = false;

    for pat in &matcher.patterns {
        match pat {
            MatcherPatternIr::Exact(s) => exacts.push(s.as_str()),
            MatcherPatternIr::PrefixZeroOrMore(pref) => {
                if pref == "/" {
                    return format!("function {fn_name}(){{return true}}");
                }
                let lit = js_string_literal(pref);
                let with_slash = js_string_literal(&format!("{pref}/"));
                other_checks.push(format!("(p==={lit}||p.startsWith({with_slash}))"));
            }
            MatcherPatternIr::PrefixOneOrMore(pref) => {
                if pref == "/" {
                    other_checks.push("(p.length>1&&p.charCodeAt(0)===47)".to_string());
                } else {
                    let slash_str = format!("{pref}/");
                    let len = slash_str.len();
                    other_checks.push(format!(
                        "(p.startsWith({})&&p.length>{len})",
                        js_string_literal(&slash_str)
                    ));
                }
            }
            MatcherPatternIr::Segments(segs) => {
                needs_segment_split = true;
                other_checks.push(emit_segment_pattern_check(segs));
            }
        }
    }

    let mut hoisted = String::new();
    let mut checks: Vec<String> = Vec::new();

    if exacts.len() >= target.string_dispatch_threshold {
        let tbl_var = format!("{prefix}_mset");
        match target.string_dispatch_mode {
            alloyc_air::StringDispatchMode::NullProtoIntSwitch => {
                let entries: Vec<String> = exacts
                    .iter()
                    .map(|e| format!("{}:1", js_object_property_key(e)))
                    .collect();
                hoisted = format!(
                    "const {tbl_var}=Object.assign(Object.create(null),{{{}}});",
                    entries.join(",")
                );
                checks.push(format!("{tbl_var}[p]===1"));
            }
            alloyc_air::StringDispatchMode::Native
            | alloyc_air::StringDispatchMode::MapIntSwitch => {
                let entries: Vec<String> = exacts.iter().map(|e| js_string_literal(e)).collect();
                hoisted = format!("const {tbl_var}=new Set([{}]);", entries.join(","));
                checks.push(format!("{tbl_var}.has(p)"));
            }
        }
    } else {
        for e in exacts {
            checks.push(format!("p==={}", js_string_literal(e)));
        }
    }

    checks.extend(other_checks);
    let split_decl = if needs_segment_split {
        "const __s=p.length<=1?[]:p.slice(1).split(\"/\");"
    } else {
        ""
    };
    format!(
        "{hoisted}function {fn_name}(p){{{split_decl}return {};}}",
        checks.join("||")
    )
}

fn emit_segment_pattern_check(segs: &[MatcherSegment]) -> String {
    let mut conds: Vec<String> = Vec::new();
    match segs.last() {
        Some(MatcherSegment::ZeroOrMore) => {
            let min_len = segs.len() - 1;
            conds.push(format!("__s.length>={min_len}"));
        }
        Some(MatcherSegment::OneOrMore) => {
            let min_len = segs.len();
            conds.push(format!("__s.length>={min_len}"));
        }
        _ => {
            conds.push(format!("__s.length==={}", segs.len()));
        }
    }
    for (idx, seg) in segs.iter().enumerate() {
        match seg {
            MatcherSegment::Literal(lit) => {
                conds.push(format!("__s[{idx}]==={}", js_string_literal(lit)));
            }
            MatcherSegment::SingleParam => {
                conds.push(format!("__s[{idx}].length>0"));
            }
            MatcherSegment::ZeroOrMore | MatcherSegment::OneOrMore => {}
        }
    }
    format!("({})", conds.join("&&"))
}

/// Emit a compiled static `pathname` dispatch table using `alloyc-codegen-js`.
pub fn emit_pathname_dispatch(
    dispatch: &PathnameDispatchIr,
    arm_bodies: Vec<(String, String)>,
    default_body: Option<String>,
    table_var: &str,
    target: &TargetProfile,
) -> EmittedDispatch {
    let arms = arm_bodies
        .into_iter()
        .map(|(key, body_js)| StringDispatchArm { key, body_js })
        .collect();
    let table = StringDispatchTable {
        scrutinee_js: dispatch.scrutinee_js.clone(),
        arms,
        default_js: default_body,
    };
    emit_hoisted_string_dispatch_for_profile(&table, table_var, target)
}

/// Emit ONLY the inline Next.js runtime helpers actually referenced by compiled sites.
pub fn emit_nextjs_runtime(
    rt: &NextjsRuntimeRefs,
    used: &BTreeSet<NextjsRuntimeFeature>,
    hoisted: &HoistedInitTable,
    extra_hoisted_decls: &[String],
    target: &TargetProfile,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    if used.contains(&NextjsRuntimeFeature::PathFn) {
        parts.push(format!(
            "function {}(u){{const s=u.indexOf(\"://\"),b=s===-1?0:s+3,q=u.indexOf(\"?\",b),h=u.indexOf(\"#\",b),e=q===-1?h:h===-1?q:q<h?q:h,a=s===-1?0:u.indexOf(\"/\",b);if(a===-1||(e!==-1&&a>e))return\"/\";const p=e===-1?u.slice(a):u.slice(a,e);return(p.indexOf(\"/.\")!==-1||p.indexOf(\"\\\\\")!==-1)?new URL(u).pathname:p}}",
            rt.path_fn
        ));
    }

    if used.contains(&NextjsRuntimeFeature::QueryFn) {
        parts.push(emit_fast_query_get_fn_for_profile(&rt.query_fn, target));
    }

    if used.contains(&NextjsRuntimeFeature::SearchFn) {
        parts.push(format!(
            "function {}(u){{const q=u.indexOf(\"?\");if(q===-1)return\"\";const h=u.indexOf(\"#\",q+1),e=h===-1?u.length:h;return e===q+1?\"\":u.slice(q,e)}}",
            rt.search_fn
        ));
    }

    if used.contains(&NextjsRuntimeFeature::JsonHeadersMergeFn) {
        parts.push(format!(
            "function {}(h){{const r=new Headers(h);if(!r.has(\"content-type\"))r.set(\"content-type\",\"application/json\");return r}}",
            rt.json_hdrs_merge_fn
        ));
    }

    if used.contains(&NextjsRuntimeFeature::RedirectFn) {
        parts.push(format!(
            "function {}(u,s,h){{const l=typeof u===\"string\"?new URL(u).href:u.href;const r=h?new Headers(h):new Headers();r.set(\"location\",l);return new Response(null,{{status:s,headers:r}})}}",
            rt.redirect_fn
        ));
    }

    if used.contains(&NextjsRuntimeFeature::MiddlewareHeadersFn) {
        parts.push(format!(
            "function {}(rh,sh,mk,mv){{const r=sh?new Headers(sh):new Headers();r.set(mk,mv);if(rh){{const o=new Headers(rh),ks=[];o.forEach((v,k)=>{{ks.push(k);r.set(\"x-middleware-request-\"+k,v)}});r.set(\"x-middleware-override-headers\",ks.join(\",\"))}}return r}}",
            rt.middleware_hdrs_fn
        ));
    }

    parts.extend(hoisted.declarations().iter().cloned());
    parts.extend(extra_hoisted_decls.iter().cloned());
    parts.join("\n")
}
