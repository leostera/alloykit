use crate::target::TargetProfile;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Options,
    All,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Patch => "PATCH",
            Self::Options => "OPTIONS",
            Self::All => "ALL",
        }
    }

    pub fn from_hono_method(name: &str) -> Option<Self> {
        match name {
            "get" => Some(Self::Get),
            "post" => Some(Self::Post),
            "put" => Some(Self::Put),
            "delete" => Some(Self::Delete),
            "patch" => Some(Self::Patch),
            "options" => Some(Self::Options),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum PathSegment {
    Static(String),
    Param { name: String, regex: Option<String> },
    Wildcard,
}

#[derive(Debug, Clone)]
pub struct ParsedPath {
    pub raw: String,
    pub segments: Vec<PathSegment>,
    pub is_static: bool,
    pub param_names: Vec<String>,
}

pub fn join_hono_paths(base: &str, path: &str) -> String {
    if base.is_empty() || base == "/" {
        return if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
    }
    let b = base.trim_end_matches('/');
    let p = path.trim_start_matches('/');
    if p.is_empty() {
        b.to_string()
    } else {
        format!("{b}/{p}")
    }
}

pub fn parse_hono_path(raw: &str) -> ParsedPath {
    let trimmed = if raw == "/" {
        ""
    } else {
        raw.trim_start_matches('/')
    };
    let mut segments = Vec::new();
    let mut param_names = Vec::new();
    let mut is_static = true;

    if !trimmed.is_empty() {
        for part in trimmed.split('/') {
            if part == "*" {
                is_static = false;
                segments.push(PathSegment::Wildcard);
            } else if let Some(rest) = part.strip_prefix(':') {
                is_static = false;
                if let Some(brace) = rest.find('{') {
                    let name = rest[..brace].to_string();
                    let regex = rest[brace + 1..].strip_suffix('}').map(ToString::to_string);
                    param_names.push(name.clone());
                    segments.push(PathSegment::Param { name, regex });
                } else {
                    let name = rest.to_string();
                    param_names.push(name.clone());
                    segments.push(PathSegment::Param { name, regex: None });
                }
            } else {
                segments.push(PathSegment::Static(part.to_string()));
            }
        }
    }

    ParsedPath {
        raw: raw.to_string(),
        segments,
        is_static,
        param_names,
    }
}

#[derive(Debug, Clone)]
pub struct CompiledHandlerIr {
    pub raw_fn_source: String,
    pub scalar_body_js: Option<String>,
    pub scalar_is_async: bool,
    pub scalar_uses_query: bool,
    pub needs_full_ctx: bool,
}

#[derive(Debug, Clone)]
pub struct RouteEntryIr {
    pub method: HttpMethod,
    pub path: ParsedPath,
    pub handler: CompiledHandlerIr,
}

#[derive(Debug, Clone)]
pub struct HonoAppIr {
    pub var_name: String,
    pub routes: Vec<RouteEntryIr>,
}

#[derive(Debug, Clone)]
pub struct HonoRuntimeRefs {
    pub path: String,
    pub dec: String,
    pub query: String,
    pub text: String,
    pub json: String,
    pub html: String,
    pub redirect: String,
    pub not_found: String,
    pub on_error: String,
    pub head: String,
    pub make_app: String,
}

impl HonoRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            path: format!("{prefix}_path"),
            dec: format!("{prefix}_dec"),
            query: format!("{prefix}_query"),
            text: format!("{prefix}_text"),
            json: format!("{prefix}_json"),
            html: format!("{prefix}_html"),
            redirect: format!("{prefix}_redirect"),
            not_found: format!("{prefix}_notFound"),
            on_error: format!("{prefix}_onError"),
            head: format!("{prefix}_head"),
            make_app: format!("{prefix}_makeApp"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmitHonoResult {
    pub fetch_fn_decl: String,
    pub runtime_decls: String,
    pub used_runtime: BTreeSet<&'static str>,
}

/// Emit minimal self-contained inline runtime helpers (zero external imports!).
fn emit_inline_runtime(rt: &HonoRuntimeRefs, used: &BTreeSet<&'static str>, target: &TargetProfile) -> String {
    let mut parts = Vec::new();
    if used.contains("dec") || used.contains("path") || used.contains("query") {
        parts.push(format!(
            "function {}(s){{if(s.indexOf(\"%\")===-1)return s;try{{return decodeURIComponent(s)}}catch{{return s}}}}",
            rt.dec
        ));
    }
    if used.contains("path") {
        parts.push(format!(
            "function {}(u){{const s=u.indexOf(\"/\",u.indexOf(\"://\")+3);if(s===-1)return \"/\";let e=u.length;const q=u.indexOf(\"?\",s);if(q!==-1&&q<e)e=q;const h=u.indexOf(\"#\",s);if(h!==-1&&h<e)e=h;return {}(u.slice(s,e))}}",
            rt.path, rt.dec
        ));
    }
    if used.contains("query") {
        parts.push(format!(
            "function {}(u,k){{const q=u.indexOf(\"?\");if(q===-1)return undefined;const h=u.indexOf(\"#\",q+1);const qs=h===-1?u.slice(q+1):u.slice(q+1,h);if(!k){{const o={{}};for(const p of qs.split(\"&\")){{if(!p)continue;const eq=p.indexOf(\"=\");const n=eq===-1?p:p.slice(0,eq);const v=eq===-1?\"\":p.slice(eq+1);o[{}(n.replace(/\\+/g,\" \"))]={}(v.replace(/\\+/g,\" \"))}}return o}}let i=0;const n=qs.length;while(i<n){{let amp=qs.indexOf(\"&\",i);if(amp===-1)amp=n;const eq=qs.indexOf(\"=\",i);const keyEnd=eq!==-1&&eq<amp?eq:amp;const rawK=qs.slice(i,keyEnd);if(rawK===k||{}(rawK.replace(/\\+/g,\" \"))===k){{const rawV=eq!==-1&&eq<amp?qs.slice(eq+1,amp):\"\";return {}(rawV.replace(/\\+/g,\" \"))}}i=amp+1}}return undefined}}",
            rt.query, rt.dec, rt.dec, rt.dec, rt.dec
        ));
    }
    if used.contains("json") {
        if target.use_fast_json_response {
            // workerd / V8: static header object avoids Headers allocation
            parts.push(format!(
                "const {}_jh={{\"content-type\":\"application/json\"}};function {}(d,s,h){{return new Response(JSON.stringify(d),h?{{status:s||200,headers:{{...{}_jh,...h}}}}:s?{{status:s,headers:{}_jh}}:{{headers:{}_jh}})}}",
                rt.json, rt.json, rt.json, rt.json, rt.json
            ));
        } else {
            parts.push(format!(
                "function {}(d,s,h){{return new Response(JSON.stringify(d),{{status:s||200,headers:h?{{\"content-type\":\"application/json\",...h}}:{{\"content-type\":\"application/json\"}}}})}}",
                rt.json
            ));
        }
    }
    if used.contains("text") {
        parts.push(format!(
            "function {}(t,s,h){{return new Response(t,{{status:s||200,headers:h?{{\"content-type\":\"text/plain; charset=UTF-8\",...h}}:{{\"content-type\":\"text/plain; charset=UTF-8\"}}}})}}",
            rt.text
        ));
    }
    if used.contains("html") {
        parts.push(format!(
            "function {}(t,s,h){{return new Response(t,{{status:s||200,headers:h?{{\"content-type\":\"text/html; charset=UTF-8\",...h}}:{{\"content-type\":\"text/html; charset=UTF-8\"}}}})}}",
            rt.html
        ));
    }
    if used.contains("redirect") {
        parts.push(format!(
            "function {}(l,s=302){{return new Response(null,{{status:s,headers:{{location:l}}}})}}",
            rt.redirect
        ));
    }
    if used.contains("head") {
        parts.push(format!(
            "function {}(r){{return new Response(null,{{status:r.status,statusText:r.statusText,headers:r.headers}})}}",
            rt.head
        ));
    }
    if used.contains("not_found") {
        parts.push(format!(
            "function {}(){{return new Response(\"404 Not Found\",{{status:404,headers:{{\"content-type\":\"text/plain; charset=UTF-8\"}}}})}}",
            rt.not_found
        ));
    }
    if used.contains("on_error") {
        parts.push(format!(
            "function {}(e){{if(e&&typeof e.getResponse===\"function\")return e.getResponse();return new Response(\"Internal Server Error\",{{status:500,headers:{{\"content-type\":\"text/plain; charset=UTF-8\"}}}})}}",
            rt.on_error
        ));
    }
    if used.contains("make_app") {
        parts.push(format!(
            "function {}(f){{return{{fetch:f,request(i,init,env,ctx){{const r=i instanceof Request?i:new Request(typeof i===\"string\"&&i.startsWith(\"/\")?\"http://localhost\"+i:i,init);return f(r,env,ctx)}}}}}}",
            rt.make_app
        ));
    }
    parts.join("\n")
}

/// Emit a straight-line, zero-Hono Fetch dispatcher function from `HonoAppIr`.
pub fn emit_hono_fetch(
    app: &HonoAppIr,
    fn_name: &str,
    rt: &HonoRuntimeRefs,
    extra_used: &BTreeSet<&'static str>,
    target: &TargetProfile,
) -> EmitHonoResult {
    let mut used: BTreeSet<&'static str> = extra_used.clone();
    used.insert("path");
    used.insert("make_app");
    used.insert("not_found");
    used.insert("on_error");

    let has_get = app.routes.iter().any(|r| r.method == HttpMethod::Get);
    if has_get {
        used.insert("head");
    }

    let mut body = String::new();
    body.push_str(&format!(
        "const __ak_m = __ak_req.method;\nconst __ak_isHead = __ak_m === \"HEAD\";\nconst __ak_em = __ak_isHead ? \"GET\" : __ak_m;\nconst __ak_p = {}(__ak_req.url);\n",
        rt.path
    ));

    let wrap_return = |expr: &str, is_head_eligible: bool| -> String {
        if is_head_eligible {
            format!(
                "return Promise.resolve({expr}).then((__ak_r) => (__ak_isHead ? {}(__ak_r) : __ak_r)).catch((__ak_e) => {}(__ak_e));",
                rt.head, rt.on_error
            )
        } else {
            format!(
                "return Promise.resolve({expr}).catch((__ak_e) => {}(__ak_e));",
                rt.on_error
            )
        }
    };

    for (idx, route) in app.routes.iter().enumerate() {
        let method_cond = match route.method {
            HttpMethod::All => "true".to_string(),
            HttpMethod::Get => "__ak_em === \"GET\"".to_string(),
            m => format!("__ak_m === \"{}\"", m.as_str()),
        };

        let is_head_eligible = matches!(route.method, HttpMethod::Get | HttpMethod::All);
        let handler_exec = if let Some(scalar_body) = &route.handler.scalar_body_js {
            if route.handler.scalar_is_async {
                format!("(async () => {{ {scalar_body} }})()")
            } else {
                format!("(() => {{ {scalar_body} }})()")
            }
        } else {
            // Fallback raw function call (shouldn't happen when scalarized)
            format!("({})(__ak_req)", route.handler.raw_fn_source)
        };

        if route.path.is_static {
            let path_lit = serde_json::to_string(&route.path.raw).unwrap();
            let ret = wrap_return(&handler_exec, is_head_eligible);
            body.push_str(&format!(
                "if ({method_cond} && __ak_p === {path_lit}) {{\n  try {{ {ret} }} catch (__ak_e) {{ return {}(__ak_e); }}\n}}\n",
                rt.on_error
            ));
        } else {
            // Parametric route matching via zero-regex segment slice checks!
            let segs = &route.path.segments;
            let seg_count = segs.len();
            let mut conds = vec![method_cond];
            let mut param_binds = String::new();
            let parts_var = format!("__ak_sp{idx}");

            let mut seg_checks = Vec::new();
            for (si, seg) in segs.iter().enumerate() {
                match seg {
                    PathSegment::Static(lit) => {
                        let lit_s = serde_json::to_string(lit).unwrap();
                        seg_checks.push(format!("{parts_var}[{si}] === {lit_s}"));
                    }
                    PathSegment::Param { name, regex } => {
                        seg_checks.push(format!("{parts_var}[{si}] !== \"\""));
                        if let Some(re) = regex {
                            let re_s = serde_json::to_string(&format!("^(?:{re})$")).unwrap();
                            seg_checks.push(format!("new RegExp({re_s}).test({parts_var}[{si}])"));
                        }
                        param_binds.push_str(&format!(
                            "const __ak_param_{name} = {parts_var}[{si}];\n"
                        ));
                    }
                    PathSegment::Wildcard => {}
                }
            }
            if !seg_checks.is_empty() {
                conds.extend(seg_checks);
            }

            let ret = wrap_return(&handler_exec, is_head_eligible);
            body.push_str(&format!(
                "if (__ak_p.charCodeAt(0) === 47) {{\n  const {parts_var} = __ak_p.slice(1).split(\"/\");\n  if ({parts_var}.length === {seg_count} && {}) {{\n    {param_binds}try {{ {ret} }} catch (__ak_e) {{ return {}(__ak_e); }}\n  }}\n}}\n",
                conds.join(" && "),
                rt.on_error
            ));
        }
    }

    body.push_str(&format!("return {}();\n", rt.not_found));

    let fetch_fn_decl = format!("function {fn_name}(__ak_req, __ak_env, __ak_ctx) {{\n{body}}}");
    let runtime_decls = emit_inline_runtime(rt, &used, target);

    EmitHonoResult {
        fetch_fn_decl,
        runtime_decls,
        used_runtime: used,
    }
}
