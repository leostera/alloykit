use alloyc_air::{
    ArrayHoleCheck, ArrayHoleCheckSpec, BufferKind, BufferReclaimSpec, JsonResponseSpec,
    ObjectEntriesLoop, ObjectEntriesLoopSpec, PreAwaitDropSpec, StreamTransformSpec,
    StringDispatchMode, StringDispatchTable, TargetEngine, TargetProfile, UrlParseCheckSpec,
    UrlPathnameSpec, WebCryptoDigestSpec,
};

/// Result of lowering a string-keyed dispatch table with an optional hoisted lookup table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmittedDispatch {
    /// Optional module- or factory-scoped lookup table declaration
    /// (e.g. `const tbl=Object.assign(Object.create(null),{...});`).
    /// `None` when the arm count is below `TargetProfile::string_dispatch_threshold`.
    pub hoisted_decl: Option<String>,
    /// Runtime dispatch statement (`if`/`else if` chain or dense integer `switch`).
    pub dispatch_stmt: String,
}

impl EmittedDispatch {
    /// Combine hoisted table declaration (if any) and dispatch statement into a single JS block.
    pub fn into_inline_js(self) -> String {
        match self.hoisted_decl {
            Some(decl) => format!("{decl}{}", self.dispatch_stmt),
            None => self.dispatch_stmt,
        }
    }
}

/// Target-specific JS codegen hooks implemented by `alloyc-target-{workerd,v8,jsc,bun}`.
/// Framework adapters call these generic lowering primitives rather than hardcoding engine idioms.
pub trait TargetCodegen: Send + Sync {
    fn profile(&self) -> TargetProfile;

    /// Emit a JS expression constructing a JSON `Response` tuned for this runtime.
    fn emit_json_response(&self, spec: &JsonResponseSpec) -> String {
        emit_json_response_for_profile(spec, &self.profile())
    }

    /// Emit a single inline JS statement dispatching `table.scrutinee_js` across `table.arms`.
    fn emit_string_dispatch(&self, table: &StringDispatchTable, table_var: &str) -> String {
        self.emit_hoisted_string_dispatch(table, table_var)
            .into_inline_js()
    }

    /// Emit a string dispatch table split into an optional hoisted lookup-table declaration
    /// and a per-call dispatch statement so hot handlers never re-allocate the lookup table.
    fn emit_hoisted_string_dispatch(
        &self,
        table: &StringDispatchTable,
        table_var: &str,
    ) -> EmittedDispatch {
        emit_hoisted_string_dispatch_for_profile(table, table_var, &self.profile())
    }

    /// Emit a deterministic `ArrayBuffer.prototype.transfer(0)` reclamation statement,
    /// or `None` when `spec.static_byte_length` is statically below `auto_free_min_bytes`.
    fn emit_buffer_reclaim(&self, spec: &BufferReclaimSpec) -> Option<String> {
        emit_buffer_reclaim_for_profile(spec, &self.profile())
    }

    /// Emit pre-`await` dead-binding drop statements (`x=undefined;`), or `None` when
    /// `pre_await_drop` is disabled on this target or `spec.bindings_js` is empty.
    fn emit_pre_await_drop(&self, spec: &PreAwaitDropSpec) -> Option<String> {
        emit_pre_await_drop_for_profile(spec, &self.profile())
    }

    /// Emit a boolean JS expression checking whether `spec.input_js` is a valid URL.
    fn emit_url_can_parse(&self, spec: &UrlParseCheckSpec) -> String {
        emit_url_can_parse_for_profile(spec, &self.profile())
    }

    /// Emit a zero-allocation JS expression extracting the URL pathname from `spec.url_expr_js`.
    fn emit_url_pathname(&self, spec: &UrlPathnameSpec) -> String {
        emit_url_pathname_for_profile(spec, &self.profile())
    }

    /// Emit a JS expression computing a Web Crypto digest (`Promise<ArrayBuffer>`).
    fn emit_web_crypto_digest(&self, spec: &WebCryptoDigestSpec) -> String {
        format!(
            "crypto.subtle.digest({},{})",
            js_string_literal(spec.algorithm.as_web_crypto_name()),
            spec.data_js
        )
    }

    /// Emit a JS expression generating a v4 UUID via Web Crypto.
    fn emit_web_crypto_uuid(&self) -> String {
        "crypto.randomUUID()".to_string()
    }

    /// Emit a JS expression constructing a pass-through Web Streams transform.
    fn emit_stream_transform(&self, _spec: &StreamTransformSpec) -> String {
        "new TransformStream()".to_string()
    }

    /// Emit a sparse-array hole check expression tuned for this JS engine.
    fn emit_array_hole_check(&self, spec: &ArrayHoleCheckSpec) -> String {
        emit_array_hole_check_for_profile(spec, &self.profile())
    }

    /// Emit a lowered `Object.entries(...)` loop tuned for this JS engine.
    fn emit_object_entries_loop(&self, spec: &ObjectEntriesLoopSpec) -> String {
        emit_object_entries_loop_for_profile(spec, &self.profile())
    }

    /// Emit a module-scoped read-only headers initializer (`new Headers({...})` on native
    /// Web-API runtimes like `workerd` and `bun` to hit C++ `Headers::clone()`, or a plain
    /// object literal on generic/non-Web runtimes).
    fn emit_hoisted_headers(&self, entries: &[(&str, &str)]) -> String {
        emit_hoisted_headers_for_profile(entries, &self.profile())
    }

    /// Emit a fast default (HTTP 200, standard `application/json`) JSON `Response` expression
    /// using either 1-arg `Response.json(payload)` (when the runtime's default `Content-Type`
    /// is exact `application/json`) or a hoisted `ResponseInit` binding (`hoisted_init_var`).
    fn emit_default_json_response(&self, payload_js: &str, hoisted_init_var: &str) -> String {
        emit_default_json_response_for_profile(payload_js, hoisted_init_var, &self.profile())
    }

    /// Emit a zero-allocation inline single-key URL query parameter lookup expression
    /// avoiding `new URLSearchParams` boundary crossings on unencoded ASCII queries.
    fn emit_fast_query_get(&self, url_expr: &str, key_expr: &str) -> String {
        emit_fast_query_get_for_profile(url_expr, key_expr, &self.profile())
    }

    /// Emit a reusable query-parameter extractor function declaration (`function fn_name(u,k){...}`)
    /// that performs zero-allocation JS scanning for single-key lookups (`k !== undefined`) and
    /// falls back to `URLSearchParams` on multi-key extraction, encoded keys, or malformed `%`.
    fn emit_fast_query_get_fn(&self, fn_name: &str) -> String {
        emit_fast_query_get_fn_for_profile(fn_name, &self.profile())
    }
}

/// Safe JSON-escaped JavaScript string literal.
pub fn js_string_literal(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{}\"", s.replace('"', "\\\"")))
}

/// Safe JavaScript object literal property key, guarding `"__proto__"` via computed syntax.
pub fn js_object_property_key(key: &str) -> String {
    if key == "__proto__" {
        "[\"__proto__\"]".to_string()
    } else {
        js_string_literal(key)
    }
}

/// Wrap a JS expression in parentheses if it contains a top-level comma operator
/// so passing it as a function argument never splits into multiple arguments.
pub fn js_arg_expr(expr: &str) -> String {
    let trimmed = expr.trim();
    if has_top_level_comma(trimmed) {
        format!("({trimmed})")
    } else {
        trimmed.to_string()
    }
}

fn has_top_level_comma(src: &str) -> bool {
    let bytes = src.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            i = skip_js_string(bytes, i, b);
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

fn skip_js_string(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

/// Default `TargetProfile`-driven JSON response lowering.
pub fn emit_json_response_for_profile(spec: &JsonResponseSpec, profile: &TargetProfile) -> String {
    let payload = js_arg_expr(&spec.payload_js);
    let status = spec
        .status_js
        .as_deref()
        .map(js_arg_expr)
        .unwrap_or_else(|| "200".to_string());
    let headers = spec.headers_js.as_deref().map(js_arg_expr);
    if profile.use_fast_json_response {
        return match (&headers, status.as_str()) {
            (None, "200") => format!("Response.json({payload})"),
            (None, s) => format!("Response.json({payload},{{status:{s}}})"),
            (Some(h), "200") => format!("Response.json({payload},{{headers:{h}}})"),
            (Some(h), s) => format!("Response.json({payload},{{status:{s},headers:{h}}})"),
        };
    }
    match &headers {
        Some(h) => format!("new Response(JSON.stringify({payload}),{{status:{status},headers:{h}}})"),
        None => format!(
            "new Response(JSON.stringify({payload}),{{status:{status},headers:{{\"content-type\":\"application/json\"}}}})"
        ),
    }
}

/// Default `TargetProfile`-driven inline string dispatch lowering.
pub fn emit_string_dispatch_for_profile(
    table: &StringDispatchTable,
    table_var: &str,
    profile: &TargetProfile,
) -> String {
    emit_hoisted_string_dispatch_for_profile(table, table_var, profile).into_inline_js()
}

/// Default `TargetProfile`-driven string dispatch lowering split into hoisted table + dispatch statement.
/// Deduplicates duplicate keys keeping the first arm (preserving first-match-wins semantics).
pub fn emit_hoisted_string_dispatch_for_profile(
    table: &StringDispatchTable,
    table_var: &str,
    profile: &TargetProfile,
) -> EmittedDispatch {
    let mut seen = std::collections::HashSet::with_capacity(table.arms.len());
    let dedup_arms: Vec<&alloyc_air::StringDispatchArm> = table
        .arms
        .iter()
        .filter(|arm| seen.insert(arm.key.as_str()))
        .collect();

    if dedup_arms.len() < profile.string_dispatch_threshold {
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: emit_linear_if_dispatch(&table.scrutinee_js, &dedup_arms, table.default_js.as_deref()),
        };
    }

    if matches!(profile.string_dispatch_mode, StringDispatchMode::Native) {
        let mut stmt = format!("switch({}){{", table.scrutinee_js);
        for arm in &dedup_arms {
            stmt.push_str(&format!(
                "case {}:{{{}}}break;",
                js_string_literal(&arm.key),
                arm.body_js
            ));
        }
        if let Some(def) = &table.default_js {
            stmt.push_str(&format!("default:{{{def}}}"));
        }
        stmt.push('}');
        return EmittedDispatch {
            hoisted_decl: None,
            dispatch_stmt: stmt,
        };
    }

    let (hoisted, switch_head) = match profile.string_dispatch_mode {
        StringDispatchMode::Native => unreachable!(),
        StringDispatchMode::NullProtoIntSwitch => {
            let entries: Vec<String> = dedup_arms
                .iter()
                .enumerate()
                .map(|(i, a)| format!("{}:{i}", js_object_property_key(&a.key)))
                .collect();
            (
                format!(
                    "const {table_var}=Object.assign(Object.create(null),{{{}}});",
                    entries.join(",")
                ),
                format!("switch({table_var}[{}]){{", table.scrutinee_js),
            )
        }
        StringDispatchMode::MapIntSwitch => {
            let entries: Vec<String> = dedup_arms
                .iter()
                .enumerate()
                .map(|(i, a)| format!("[{},{i}]", js_string_literal(&a.key)))
                .collect();
            (
                format!("const {table_var}=new Map([{}]);", entries.join(",")),
                format!("switch({table_var}.get({})){{", table.scrutinee_js),
            )
        }
    };

    let mut stmt = switch_head;
    for (i, arm) in dedup_arms.iter().enumerate() {
        stmt.push_str(&format!("case {i}:{{{}}}break;", arm.body_js));
    }
    if let Some(def) = &table.default_js {
        stmt.push_str(&format!("default:{{{def}}}"));
    }
    stmt.push('}');

    EmittedDispatch {
        hoisted_decl: Some(hoisted),
        dispatch_stmt: stmt,
    }
}

fn emit_linear_if_dispatch(
    scrutinee_js: &str,
    arms: &[&alloyc_air::StringDispatchArm],
    default_js: Option<&str>,
) -> String {
    let mut out = String::new();
    for (i, arm) in arms.iter().enumerate() {
        let kw = if i == 0 { "if" } else { "else if" };
        out.push_str(&format!(
            "{kw}({scrutinee_js}==={}){{{}}}",
            js_string_literal(&arm.key),
            arm.body_js
        ));
    }
    if let Some(def) = default_js {
        if arms.is_empty() {
            out.push_str(def);
        } else {
            out.push_str(&format!("else{{{def}}}"));
        }
    }
    out
}

/// Default `TargetProfile`-driven deterministic `ArrayBuffer.prototype.transfer(0)` lowering.
pub fn emit_buffer_reclaim_for_profile(
    spec: &BufferReclaimSpec,
    profile: &TargetProfile,
) -> Option<String> {
    if let Some(static_bytes) = spec.static_byte_length
        && static_bytes < profile.auto_free_min_bytes
    {
        return None;
    }

    let ab_expr = match spec.kind {
        BufferKind::ArrayBuffer => spec.binding_js.clone(),
        BufferKind::TypedArray => format!("{}.buffer", spec.binding_js),
    };

    let mut conds: Vec<String> = Vec::new();
    if let Some(sz_var) = &spec.size_var_js {
        conds.push(format!("typeof {sz_var}===\"number\""));
    }
    if spec.static_byte_length.is_none() {
        conds.push(format!(
            "{}.byteLength>={}",
            spec.binding_js, profile.auto_free_min_bytes
        ));
    }
    conds.push(format!("!{ab_expr}.detached"));
    if !profile.omit_transfer_feature_check {
        conds.push(format!("typeof {ab_expr}.transfer===\"function\""));
    }

    Some(format!("if({}){ab_expr}.transfer(0);", conds.join("&&")))
}

/// Default `TargetProfile`-driven pre-`await` dead-binding drop lowering.
pub fn emit_pre_await_drop_for_profile(
    spec: &PreAwaitDropSpec,
    profile: &TargetProfile,
) -> Option<String> {
    if !profile.pre_await_drop || spec.bindings_js.is_empty() {
        return None;
    }
    let mut out = String::new();
    for binding in &spec.bindings_js {
        out.push_str(binding);
        out.push_str("=undefined;");
    }
    Some(out)
}

/// Default `TargetProfile`-driven URL validation check lowering.
pub fn emit_url_can_parse_for_profile(spec: &UrlParseCheckSpec, profile: &TargetProfile) -> String {
    if profile.prefer_native_web_fast_paths {
        format!("URL.canParse({})", spec.input_js)
    } else {
        format!(
            "(typeof URL.canParse===\"function\"?URL.canParse({u}):(()=>{{try{{new URL({u});return true}}catch{{return false}}}})())",
            u = spec.input_js
        )
    }
}

/// Default zero-allocation URL pathname extraction expression.
pub fn emit_url_pathname_for_profile(spec: &UrlPathnameSpec, _profile: &TargetProfile) -> String {
    format!(
        "((u)=>{{const s=u.indexOf(\"://\"),b=s===-1?0:s+3,q=u.indexOf(\"?\",b),h=u.indexOf(\"#\",b),e=q===-1?h:h===-1?q:q<h?q:h,a=s===-1?0:u.indexOf(\"/\",b);if(a===-1||(e!==-1&&a>e))return\"/\";return e===-1?u.slice(a):u.slice(a,e)}})({})",
        spec.url_expr_js
    )
}

/// Default Web Crypto digest expression.
pub fn emit_web_crypto_digest_for_profile(spec: &WebCryptoDigestSpec) -> String {
    format!(
        "crypto.subtle.digest({},{})",
        js_string_literal(spec.algorithm.as_web_crypto_name()),
        spec.data_js
    )
}

/// Default generic Web Streams pass-through transform expression.
pub fn emit_stream_transform_for_profile(_spec: &StreamTransformSpec) -> String {
    "new TransformStream()".to_string()
}

/// Default `TargetProfile`-driven sparse-array hole check expression.
pub fn emit_array_hole_check_for_profile(
    spec: &ArrayHoleCheckSpec,
    profile: &TargetProfile,
) -> String {
    match profile.array_hole_check {
        ArrayHoleCheck::In => format!("({} in {})", spec.index_js, spec.array_js),
        ArrayHoleCheck::HasOwn => format!("Object.hasOwn({},{})", spec.array_js, spec.index_js),
    }
}

/// Default `TargetProfile`-driven `Object.entries` loop lowering.
pub fn emit_object_entries_loop_for_profile(
    spec: &ObjectEntriesLoopSpec,
    profile: &TargetProfile,
) -> String {
    let id = spec.uid;
    let kw = spec.decl_kind.as_keyword();
    let o_var = format!("__ak_oe{id}");
    let k_var = format!("__ak_ok{id}");
    match profile.object_entries_loop {
        ObjectEntriesLoop::ForIn => format!(
            "{{const {o_var}={obj};if({o_var}==null)Object.entries({o_var});for(const {k_var} in {o_var}){{if(!Object.prototype.hasOwnProperty.call({o_var},{k_var}))continue;{kw} {k}={k_var},{v}={o_var}[{k_var}];{body}}}}}",
            obj = spec.object_js,
            k = spec.key_var,
            v = spec.value_var,
            body = spec.body_js,
        ),
        ObjectEntriesLoop::KeysIndexed => format!(
            "{{const {o_var}={obj},__ak_ks{id}=Object.keys({o_var});for(let __ak_ki{id}=0,__ak_kn{id}=__ak_ks{id}.length;__ak_ki{id}<__ak_kn{id};__ak_ki{id}++){{const {k_var}=__ak_ks{id}[__ak_ki{id}];{kw} {k}={k_var},{v}={o_var}[{k_var}];{body}}}}}",
            obj = spec.object_js,
            k = spec.key_var,
            v = spec.value_var,
            body = spec.body_js,
        ),
    }
}

/// Default `TargetProfile`-driven hoisted read-only headers initializer.
///
/// On native Web-API runtimes with guaranteed modern globals (`prefer_native_web_fast_paths`
/// and `omit_transfer_feature_check`, i.e. `workerd` and `bun`), emits `new Headers({...})`
/// so passing it inside a hoisted `ResponseInit` hits native C++ `Headers::clone()` instead
/// of re-enumerating a JS plain object on every request (1.15x–1.66x faster).
/// On generic / Node / unknown targets, emits a plain object literal.
pub fn emit_hoisted_headers_for_profile(
    entries: &[(&str, &str)],
    profile: &TargetProfile,
) -> String {
    let mut obj = String::from("{");
    for (idx, (k, v)) in entries.iter().enumerate() {
        if idx > 0 {
            obj.push(',');
        }
        obj.push_str(&js_object_property_key(k));
        obj.push(':');
        obj.push_str(&js_string_literal(v));
    }
    obj.push('}');
    if profile.prefer_native_web_fast_paths && profile.omit_transfer_feature_check {
        format!("new Headers({obj})")
    } else {
        obj
    }
}

/// Default `TargetProfile`-driven fast default (HTTP 200, `application/json`) JSON `Response`.
///
/// - On V8 runtimes with `use_fast_json_response` (e.g. `workerd`), passing a hoisted
///   `ResponseInit` backed by `new Headers({"content-type":"application/json"})` to
///   `new Response(JSON.stringify(d), init)` avoids `Response.json(d, init)` header-merge
///   overhead (2,406ns vs 3,013ns plain-object `Response.json` — 1.25x faster on live `workerd`)
///   while preserving exact `"application/json"` headers even if the bundle is cross-tested on Bun.
/// - On JSC runtimes with `use_fast_json_response` (e.g. `bun`), `Response.json(d, init)` with
///   hoisted `new Headers` is 1.49x faster than plain-object init and enforces `"application/json"`
///   (instead of Bun's default `"application/json;charset=utf-8"`).
/// - On runtimes without `use_fast_json_response`, emits `new Response(JSON.stringify(d), init)`.
pub fn emit_default_json_response_for_profile(
    payload_js: &str,
    hoisted_init_var: &str,
    profile: &TargetProfile,
) -> String {
    let payload = js_arg_expr(payload_js);
    if profile.use_fast_json_response && profile.engine != TargetEngine::V8 {
        format!("Response.json({payload},{hoisted_init_var})")
    } else {
        format!("new Response(JSON.stringify({payload}),{hoisted_init_var})")
    }
}

/// Default `TargetProfile`-driven zero-allocation inline single-key URL query lookup.
///
/// Stays inside JS for unencoded keys and values (4.7x–7.9x faster than `new URLSearchParams`
/// on `workerd`), automatically falling back to `URLSearchParams` if an encountered key contains
/// `%`/`+` or percent-decoding fails.
pub fn emit_fast_query_get_for_profile(
    url_expr: &str,
    key_expr: &str,
    _profile: &TargetProfile,
) -> String {
    let u = js_arg_expr(url_expr);
    let k = js_arg_expr(key_expr);
    format!(
        "((__u,__k)=>{{const __h=__u.indexOf(\"#\"),__q=__u.indexOf(\"?\");if(__q===-1||(__h!==-1&&__h<__q))return undefined;const __e=__h===-1?__u.length:__h;if(typeof __k!==\"string\")__k=String(__k);const __kl=__k.length;let __i=__q+1;while(__i<=__e){{let __a=__u.indexOf(\"&\",__i);if(__a===-1||__a>__e)__a=__e;if(__a>__i){{const __eq=__u.indexOf(\"=\",__i),__ke=__eq===-1||__eq>__a?__a:__eq;const __pi=__u.indexOf(\"%\",__i),__pl=__u.indexOf(\"+\",__i);if((__pi!==-1&&__pi<__ke)||(__pl!==-1&&__pl<__ke)){{const __p=new URLSearchParams(__u.slice(__q+1,__e));return __p.has(__k)?__p.get(__k):undefined}}if(__ke-__i===__kl&&__u.startsWith(__k,__i)){{const __rv=__ke===__a?\"\":__u.slice(__ke+1,__a);if(__rv.indexOf(\"%\")===-1&&__rv.indexOf(\"+\")===-1)return __rv;try{{return decodeURIComponent(__rv.indexOf(\"+\")===-1?__rv:__rv.replace(/\\+/g,\" \"))}}catch(_){{const __p=new URLSearchParams(__u.slice(__q+1,__e));return __p.has(__k)?__p.get(__k):undefined}}}}}}__i=__a+1}}return undefined}})({u},{k})"
    )
}

/// Default `TargetProfile`-driven reusable URL query extractor function declaration
/// `function {fn_name}(u, k) { ... }`.
///
/// - When `k === undefined`: returns a first-write-wins plain object matching Hono v5
///   (`?a=1&a=2` -> `{"a":"1"}`, stripping `#...` fragments even before `?`).
/// - When `k !== undefined`: scans `u` directly in JS without constructing `URLSearchParams`
///   unless an encoded key (`%`/`+`) or malformed percent-escape is encountered.
pub fn emit_fast_query_get_fn_for_profile(fn_name: &str, profile: &TargetProfile) -> String {
    if !profile.prefer_native_web_fast_paths {
        return format!(
            "function {fn_name}(u,k){{const h=u.indexOf(\"#\"),q=u.indexOf(\"?\");if(q===-1||(h!==-1&&h<q))return k===undefined?{{}}:undefined;const e=h===-1?u.length:h;const p=new URLSearchParams(u.slice(q+1,e));if(k!==undefined)return p.has(k)?p.get(k):undefined;const o={{}};for(const[x,y]of p.entries())if(!Object.prototype.hasOwnProperty.call(o,x))o[x]=y;return o}}"
        );
    }
    format!(
        "function {fn_name}(u,k){{const h=u.indexOf(\"#\"),q=u.indexOf(\"?\");if(q===-1||(h!==-1&&h<q))return k===undefined?{{}}:undefined;const e=h===-1?u.length:h;if(k===undefined){{const p=new URLSearchParams(u.slice(q+1,e)),o={{}};for(const[x,y]of p.entries())if(!Object.prototype.hasOwnProperty.call(o,x))o[x]=y;return o}}if(typeof k!==\"string\")k=String(k);const kl=k.length;let i=q+1;while(i<=e){{let a=u.indexOf(\"&\",i);if(a===-1||a>e)a=e;if(a>i){{const eq=u.indexOf(\"=\",i),ke=eq===-1||eq>a?a:eq;const pi=u.indexOf(\"%\",i),pl=u.indexOf(\"+\",i);if((pi!==-1&&pi<ke)||(pl!==-1&&pl<ke)){{const p=new URLSearchParams(u.slice(q+1,e));return p.has(k)?p.get(k):undefined}}if(ke-i===kl&&u.startsWith(k,i)){{const rv=ke===a?\"\":u.slice(ke+1,a);if(rv.indexOf(\"%\")===-1&&rv.indexOf(\"+\")===-1)return rv;try{{return decodeURIComponent(rv.indexOf(\"+\")===-1?rv:rv.replace(/\\+/g,\" \"))}}catch(_){{const p=new URLSearchParams(u.slice(q+1,e));return p.has(k)?p.get(k):undefined}}}}}}i=a+1}}return undefined}}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_air::{
        BufferKind, LoopDeclKind, StringDispatchArm, CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY,
        MOZILLA_FIREFOX_SPIDERMONKEY, OVEN_BUN_JSC,
    };

    #[test]
    fn proto_key_uses_computed_property_syntax() {
        assert_eq!(js_object_property_key("__proto__"), r#"["__proto__"]"#);
        assert_eq!(js_object_property_key("/health"), r#""/health""#);
    }

    #[test]
    fn json_response_differs_between_workerd_and_generic() {
        let spec = JsonResponseSpec {
            payload_js: "{ok:true}".into(),
            status_js: None,
            headers_js: None,
        };
        assert_eq!(
            emit_json_response_for_profile(&spec, &CLOUDFLARE_WORKERD_V8),
            "Response.json({ok:true})"
        );
        assert_eq!(
            emit_json_response_for_profile(&spec, &GENERIC_ES_ANY),
            r#"new Response(JSON.stringify({ok:true}),{status:200,headers:{"content-type":"application/json"}})"#
        );
    }

    #[test]
    fn string_dispatch_respects_engine_mode_and_threshold() {
        let arms: Vec<StringDispatchArm> = (0..16)
            .map(|i| StringDispatchArm {
                key: format!("/k{i}"),
                body_js: format!("return {i};"),
            })
            .collect();
        let table = StringDispatchTable {
            scrutinee_js: "p".into(),
            arms,
            default_js: None,
        };
        let wd = emit_hoisted_string_dispatch_for_profile(&table, "t", &CLOUDFLARE_WORKERD_V8);
        assert!(wd
            .hoisted_decl
            .expect("workerd hoists at >=12")
            .contains("new Map("));
        let bun = emit_hoisted_string_dispatch_for_profile(&table, "t", &OVEN_BUN_JSC);
        assert!(
            bun.hoisted_decl.is_none() && bun.dispatch_stmt.starts_with("switch(p){"),
            "JSC uses native C++ op_switch_string without Map overhead"
        );
    }

    #[test]
    fn buffer_reclaim_keeps_transfer_check_on_generic_and_omits_on_workerd() {
        let spec = BufferReclaimSpec {
            binding_js: "ab".into(),
            kind: BufferKind::ArrayBuffer,
            static_byte_length: Some(8192),
            size_var_js: None,
        };
        let wd = emit_buffer_reclaim_for_profile(&spec, &CLOUDFLARE_WORKERD_V8).expect("workerd");
        let generic = emit_buffer_reclaim_for_profile(&spec, &GENERIC_ES_ANY).expect("generic");
        assert!(!wd.contains("typeof"));
        assert!(generic.contains(r#"typeof ab.transfer==="function""#));
    }

    #[test]
    fn spidermonkey_uses_has_own_and_keys_indexed_loop() {
        assert_eq!(
            emit_array_hole_check_for_profile(
                &ArrayHoleCheckSpec {
                    array_js: "a".into(),
                    index_js: "i".into(),
                },
                &MOZILLA_FIREFOX_SPIDERMONKEY,
            ),
            "Object.hasOwn(a,i)"
        );
        let loop_js = emit_object_entries_loop_for_profile(
            &ObjectEntriesLoopSpec {
                object_js: "o".into(),
                key_var: "k".into(),
                value_var: "v".into(),
                decl_kind: LoopDeclKind::Const,
                body_js: "f(k,v);".into(),
                uid: 1,
            },
            &MOZILLA_FIREFOX_SPIDERMONKEY,
        );
        assert!(loop_js.contains("Object.keys(__ak_oe1)"));
    }

    #[test]
    fn hoisted_headers_and_default_json_adapt_to_target_profile() {
        let entries = [("content-type", "application/json")];
        assert_eq!(
            emit_hoisted_headers_for_profile(&entries, &CLOUDFLARE_WORKERD_V8),
            r#"new Headers({"content-type":"application/json"})"#
        );
        assert_eq!(
            emit_hoisted_headers_for_profile(&entries, &OVEN_BUN_JSC),
            r#"new Headers({"content-type":"application/json"})"#
        );
        assert_eq!(
            emit_hoisted_headers_for_profile(&entries, &GENERIC_ES_ANY),
            r#"{"content-type":"application/json"}"#
        );

        assert_eq!(
            emit_default_json_response_for_profile("d", "_JI", &CLOUDFLARE_WORKERD_V8),
            "new Response(JSON.stringify(d),_JI)"
        );
        assert_eq!(
            emit_default_json_response_for_profile("d", "_JI", &OVEN_BUN_JSC),
            "Response.json(d,_JI)"
        );
        assert_eq!(
            emit_default_json_response_for_profile("d", "_JI", &GENERIC_ES_ANY),
            "new Response(JSON.stringify(d),_JI)"
        );
    }

    #[test]
    fn fast_query_get_fn_uses_zero_alloc_scan_on_web_targets() {
        let wd = emit_fast_query_get_fn_for_profile("_q", &CLOUDFLARE_WORKERD_V8);
        assert!(wd.starts_with("function _q(u,k){"));
        assert!(wd.contains("u.startsWith(k,i)"));
        assert!(wd.contains("decodeURIComponent"));
        let generic = emit_fast_query_get_fn_for_profile("_q", &GENERIC_ES_ANY);
        assert!(generic.contains("new URLSearchParams"));
        assert!(!generic.contains("u.startsWith"));
    }
}
