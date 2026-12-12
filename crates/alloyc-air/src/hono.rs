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
    Head,
    All,
}

impl HttpMethod {
    pub fn from_hono_method(m: &str) -> Option<Self> {
        match m {
            "get" | "GET" => Some(Self::Get),
            "post" | "POST" => Some(Self::Post),
            "put" | "PUT" => Some(Self::Put),
            "delete" | "DELETE" => Some(Self::Delete),
            "patch" | "PATCH" => Some(Self::Patch),
            "options" | "OPTIONS" => Some(Self::Options),
            "head" | "HEAD" => Some(Self::Head),
            "all" | "ALL" => Some(Self::All),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Patch => "PATCH",
            Self::Options => "OPTIONS",
            Self::Head => "HEAD",
            Self::All => "ALL",
        }
    }
}

#[derive(Debug, Clone)]
pub enum PathSegment {
    Static(String),
    Param {
        name: String,
        regex: Option<String>,
        optional: bool,
    },
    Wildcard,
}

#[derive(Debug, Clone)]
pub struct ParsedPath {
    pub raw: String,
    pub segments: Vec<PathSegment>,
    pub is_static: bool,
    pub has_wildcard: bool,
    pub has_optional: bool,
    pub param_names: Vec<String>,
}

/// Join a base/prefix path with a sub-path matching Hono v5's `mergePath`.
pub fn join_hono_paths(prefix: &str, sub: &str) -> String {
    let p = prefix.trim_end_matches('/');
    let s = if sub.is_empty() { "/" } else { sub };
    if p.is_empty() || p == "/" {
        if s.starts_with('/') {
            s.to_string()
        } else {
            format!("/{s}")
        }
    } else if s == "/" {
        p.to_string()
    } else if s.starts_with('/') {
        format!("{p}{s}")
    } else {
        format!("{p}/{s}")
    }
}

pub fn parse_hono_path(raw: &str) -> ParsedPath {
    let normalized = if raw.is_empty() {
        "/".to_string()
    } else if raw.starts_with('/') {
        raw.to_string()
    } else {
        format!("/{raw}")
    };

    if normalized == "/" {
        return ParsedPath {
            raw: normalized,
            segments: Vec::new(),
            is_static: true,
            has_wildcard: false,
            has_optional: false,
            param_names: Vec::new(),
        };
    }

    let trimmed = normalized.strip_prefix('/').unwrap_or(&normalized);
    let mut segments = Vec::new();
    let mut param_names = Vec::new();
    let mut is_static = true;
    let mut has_wildcard = false;
    let mut has_optional = false;

    for part in trimmed.split('/') {
        if part == "*" {
            is_static = false;
            has_wildcard = true;
            segments.push(PathSegment::Wildcard);
        } else if let Some(rest) = part.strip_prefix(':') {
            is_static = false;
            let (base, optional) = if let Some(b) = rest.strip_suffix('?') {
                has_optional = true;
                (b, true)
            } else {
                (rest, false)
            };
            if let Some(brace_idx) = base.find('{') {
                if base.ends_with('}') {
                    let name = base[..brace_idx].to_string();
                    let regex = base[brace_idx + 1..base.len() - 1].to_string();
                    param_names.push(name.clone());
                    segments.push(PathSegment::Param {
                        name,
                        regex: Some(regex),
                        optional,
                    });
                    continue;
                }
            }
            let name = base.to_string();
            param_names.push(name.clone());
            segments.push(PathSegment::Param {
                name,
                regex: None,
                optional,
            });
        } else {
            segments.push(PathSegment::Static(part.to_string()));
        }
    }

    ParsedPath {
        raw: normalized,
        segments,
        is_static,
        has_wildcard,
        has_optional,
        param_names,
    }
}

/// Inlined Hono validator specification (`zValidator`/`sValidator`/`vValidator`).
#[derive(Debug, Clone)]
pub struct ValidatorSpecIr {
    pub target: String,
    pub schema_expr: String,
    pub hook_expr: Option<String>,
}

/// Lowered route or middleware handler.
#[derive(Debug, Clone)]
pub struct CompiledHandlerIr {
    pub raw_fn_source: String,
    /// When `Some`, handler was scalarized to direct `__ak_req` / `__ak_param_*` code (zero `_HonoCtx`).
    pub scalar_body_js: Option<String>,
    pub scalar_is_async: bool,
    pub scalar_uses_query: bool,
    pub needs_full_ctx: bool,
    /// When `Some`, this handler is a compiled Hono validator (`zValidator`/`sValidator`/`vValidator`).
    pub validator: Option<ValidatorSpecIr>,
}

#[derive(Debug, Clone)]
pub struct RouteEntryIr {
    pub method: HttpMethod,
    pub path: ParsedPath,
    pub handlers: Vec<CompiledHandlerIr>,
    pub is_middleware: bool,
    /// Optional sub-app `.onError()` handler source wrapping this route's handlers.
    pub sub_on_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HonoAppIr {
    pub var_name: String,
    pub routes: Vec<RouteEntryIr>,
    pub on_error_handler: Option<String>,
    pub not_found_handler: Option<String>,
    pub strict_trailing_slash: bool,
    pub track_route_meta: bool,
}

#[derive(Debug, Clone)]
pub struct HonoRuntimeRefs {
    pub path: String,
    pub dec: String,
    pub query: String,
    pub queries: String,
    pub json: String,
    pub text: String,
    pub html: String,
    pub redirect: String,
    pub head: String,
    pub not_found: String,
    pub on_error: String,
    pub make_app: String,
    pub ctx_class: String,
    pub run_chain: String,
    pub validate: String,
    pub wrap_sub_err: String,
}

impl HonoRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            path: format!("{prefix}_path"),
            dec: format!("{prefix}_dec"),
            query: format!("{prefix}_q"),
            queries: format!("{prefix}_qs"),
            json: format!("{prefix}_json"),
            text: format!("{prefix}_text"),
            html: format!("{prefix}_html"),
            redirect: format!("{prefix}_redir"),
            head: format!("{prefix}_head"),
            not_found: format!("{prefix}_nf"),
            on_error: format!("{prefix}_err"),
            make_app: format!("{prefix}_app"),
            ctx_class: format!("{prefix}_Ctx"),
            run_chain: format!("{prefix}_run"),
            validate: format!("{prefix}_val"),
            wrap_sub_err: format!("{prefix}_subErr"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmitHonoResult {
    pub fetch_fn_decl: String,
    pub runtime_decls: String,
    pub used_runtime: BTreeSet<&'static str>,
}

fn emit_inline_runtime(
    rt: &HonoRuntimeRefs,
    used: &BTreeSet<&'static str>,
    target: &TargetProfile,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if used.contains("path") {
        parts.push(format!(
            "function {}(u){{const s=u.indexOf(\"://\");const a=s===-1?0:u.indexOf(\"/\",s+3);if(a===-1)return\"/\";const q=u.indexOf(\"?\",a);const h=u.indexOf(\"#\",a);const e=q===-1?h:(h===-1?q:(q<h?q:h));return e===-1?u.slice(a):u.slice(a,e)}}",
            rt.path
        ));
    }
    if used.contains("dec") {
        // R10-12b/c: Safe tryDecodeURI matching Hono v5 (never throws uncaught URIError!)
        parts.push(format!(
            "function {}(s){{if(!s||s.indexOf(\"%\")===-1)return s;try{{return decodeURIComponent(s)}}catch(_){{return s}}}}",
            rt.dec
        ));
    }
    if used.contains("query") {
        parts.push(format!(
            "function {}(u,k){{const q=u.indexOf(\"?\");if(q===-1)return undefined;const p=new URLSearchParams(u.slice(q+1));return k===undefined?Object.fromEntries(p.entries()):(p.has(k)?p.get(k):undefined)}}",
            rt.query
        ));
    }
    if used.contains("queries") {
        parts.push(format!(
            "function {}(u,k){{const q=u.indexOf(\"?\");if(q===-1)return k===undefined?{{}}:undefined;const p=new URLSearchParams(u.slice(q+1));if(k!==undefined){{const a=p.getAll(k);return a.length?a:undefined}}const o={{}};for(const[x,y]of p.entries())(o[x]||(o[x]=[])).push(y);return o}}",
            rt.queries
        ));
    }
    if used.contains("json") {
        if target.use_fast_json_response {
            parts.push(format!(
                "const {}_JH={{\"content-type\":\"application/json\"}};function {}(d,s,h){{const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");if(h)return new Response(b,{{status:s||200,headers:{{...{}_JH,...h}}}});return new Response(b,{{status:s||200,headers:{}_JH}})}}",
                rt.json, rt.json, rt.json, rt.json
            ));
        } else {
            parts.push(format!(
                "function {}(d,s,h){{const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");return new Response(b,{{status:s||200,headers:h?{{\"content-type\":\"application/json\",...h}}:{{\"content-type\":\"application/json\"}}}})}}",
                rt.json
            ));
        }
    }
    if used.contains("text") {
        parts.push(format!(
            "const {}_TH={{\"content-type\":\"text/plain; charset=UTF-8\"}};function {}(t,s,h){{return new Response(t,{{status:s||200,headers:h?{{...{}_TH,...h}}:{}_TH}})}}",
            rt.text, rt.text, rt.text, rt.text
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
    if used.contains("ctx_class") {
        // Monomorphic V8-friendly _HonoReq (R10-11 body memoization!) + _HonoCtx
        // (R10-13d Headers/tuple/object _mkH, R10-13e ordered append-preserving _h for Set-Cookie!)
        parts.push(format!(
            "class {c}_Req{{\
constructor(r,p,path){{this.raw=r;this._p=p||{{}};this.path=path;this._v=null;this._bcJ=undefined;this._bcT=undefined;this._bcA=undefined;this._bcB=undefined;this._bcF=undefined;this.routeIndex=0;this._mr=[]}}\
get url(){{return this.raw.url}}\
get method(){{return this.raw.method}}\
get matchedRoutes(){{return this._mr}}\
get routePath(){{return this._mr[this.routeIndex]?.path??\"\"}}\
param(k){{return k===undefined?this._p:this._p[k]}}\
query(k){{const u=this.raw.url,q=u.indexOf(\"?\");if(q===-1)return k===undefined?{{}}:undefined;const sp=new URLSearchParams(u.slice(q+1));return k===undefined?Object.fromEntries(sp.entries()):(sp.has(k)?sp.get(k):undefined)}}\
queries(k){{const u=this.raw.url,q=u.indexOf(\"?\");if(q===-1)return k===undefined?{{}}:undefined;const sp=new URLSearchParams(u.slice(q+1));if(k!==undefined){{const a=sp.getAll(k);return a.length?a:undefined}}const o={{}};for(const[x,y]of sp.entries())(o[x]||(o[x]=[])).push(y);return o}}\
header(k){{if(k===undefined){{const o={{}};this.raw.headers.forEach((v,n)=>{{o[n.toLowerCase()]=v}});return o}}return this.raw.headers.get(k)??undefined}}\
json(){{return this._bcJ??(this._bcJ=this.raw.json())}}\
text(){{return this._bcT??(this._bcT=this.raw.text())}}\
arrayBuffer(){{return this._bcA??(this._bcA=this.raw.arrayBuffer())}}\
blob(){{return this._bcB??(this._bcB=this.raw.blob())}}\
formData(){{return this._bcF??(this._bcF=this.raw.formData())}}\
async parseBody(){{const ct=this.raw.headers.get(\"content-type\")||\"\";if(ct.includes(\"multipart/form-data\")||ct.includes(\"application/x-www-form-urlencoded\")){{const fd=await this.formData();const o={{}};fd.forEach((v,k)=>{{o[k]=v}});return o}}return{{}}}}\
addValidatedData(t,d){{if(!this._v)this._v={{}};this._v[t]=d}}\
valid(t){{return this._v?this._v[t]:undefined}}\
}}\
class {c}{{\
constructor(r,env,ec,p,path){{this.req=new {c}_Req(r,p,path);this.env=env;this._ec=ec;this._st=200;this._h=null;this._res=undefined;this._var=null;this.finalized=false;this.error=undefined}}\
get executionCtx(){{return this._ec}}\
get res(){{if(!this._res)this._res=new Response(null,{{status:404}});return this._res}}\
set res(v){{if(v){{if(this._h&&this._h.length){{const h=new Headers(v.headers);this._applyH(h);this._h=null;v=new Response(v.body,{{status:v.status,statusText:v.statusText,headers:h}})}}this._res=v;this.finalized=true}}}}\
_applyH(h){{if(!this._h)return;for(let i=0;i<this._h.length;i++){{const[k,val,app]=this._h[i];if(val===undefined)h.delete(k);else if(app)h.append(k,val);else if(!h.has(k)||k.toLowerCase()!==\"set-cookie\")h.set(k,val);else h.append(k,val)}}}}\
status(s){{this._st=s}}\
header(k,v,o){{const app=!!(o&&o.append);if(this._res){{if(v===undefined)this._res.headers.delete(k);else if(app)this._res.headers.append(k,v);else this._res.headers.set(k,v);return}}if(!this._h)this._h=[];this._h.push([k,v,app])}}\
get(k){{return this._var?this._var.get(k):undefined}}\
set(k,v){{if(!this._var)this._var=new Map();this._var.set(k,v)}}\
get var(){{return this._var?Object.fromEntries(this._var.entries()):{{}}}}\
_mkH(ct,extra){{if(!this._h&&!extra)return ct?{{\"content-type\":ct}}:undefined;const h=new Headers();if(ct)h.set(\"content-type\",ct);this._applyH(h);this._h=null;if(extra){{const eh=new Headers(extra);eh.forEach((v,k)=>{{if(k.toLowerCase()===\"set-cookie\")h.append(k,v);else h.set(k,v)}})}}return h}}\
json(d,s,h){{const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");const st=typeof s===\"number\"?s:(s&&s.status)||this._st;const r=new Response(b,{{status:st,headers:this._mkH(\"application/json\",h||(s&&s.headers))}});this._res=r;this.finalized=true;return r}}\
text(t,s,h){{const st=typeof s===\"number\"?s:(s&&s.status)||this._st;const r=new Response(t,{{status:st,headers:this._mkH(\"text/plain; charset=UTF-8\",h||(s&&s.headers))}});this._res=r;this.finalized=true;return r}}\
html(t,s,h){{const st=typeof s===\"number\"?s:(s&&s.status)||this._st;const r=new Response(t,{{status:st,headers:this._mkH(\"text/html; charset=UTF-8\",h||(s&&s.headers))}});this._res=r;this.finalized=true;return r}}\
body(d,s,h){{const st=typeof s===\"number\"?s:(s&&s.status)||this._st;const r=new Response(d,{{status:st,headers:this._mkH(null,h||(s&&s.headers))}});this._res=r;this.finalized=true;return r}}\
redirect(l,s=302){{const h=this._mkH(null,null)||new Headers();h.set(\"location\",l);const r=new Response(null,{{status:s,headers:h}});this._res=r;this.finalized=true;return r}}\
notFound(){{return new Response(\"404 Not Found\",{{status:404,headers:{{\"content-type\":\"text/plain; charset=UTF-8\"}}}})}}}}\
const {c}_RV=Promise.resolve();const {c}_EP={{}};",
            c = rt.ctx_class
        ));
    }
    if used.contains("run_chain") {
        // Monomorphic sync-first stride-2 middleware onion runner:
        // R10-12a (per-handler params), R10-13a (await async onError), R10-13f (notFound / unfinalized error)!
        parts.push(format!(
            "function {rc}(c,hs,nf,oe,mr){{\
if(mr)c.req._mr=mr;\
let i=-1,reachedEnd=false;\
function handleErr(e){{c.error=e;const er=oe(e,c);if(er&&typeof er.then===\"function\")return er.then(r=>{{if(r instanceof Response)c.res=r}});if(er instanceof Response)c.res=er;return {c}_RV}}\
function runNf(){{try{{const nfr=nf(c);if(nfr&&typeof nfr.then===\"function\")return nfr.then(r=>{{if(r instanceof Response)c.res=r}},handleErr);if(nfr instanceof Response)c.res=nfr;return {c}_RV}}catch(e){{return handleErr(e)}}}}\
function step(k){{\
if(k<=i)return Promise.reject(new Error(\"next() called multiple times\"));\
i=k;\
const idx=k*2;\
if(idx>=hs.length){{reachedEnd=true;return c.finalized?{c}_RV:runNf()}}\
const h=hs[idx],ep=hs[idx+1];\
const prevIdx=c.req.routeIndex,prevP=c.req._p;\
c.req.routeIndex=k;c.req._p=ep;\
try{{\
const r=h(c,()=>step(k+1));\
if(r&&typeof r.then===\"function\")return r.then(v=>{{c.req.routeIndex=prevIdx;c.req._p=prevP;if(v instanceof Response&&!c.finalized)c.res=v}},e=>{{c.req.routeIndex=prevIdx;c.req._p=prevP;return handleErr(e)}});\
c.req.routeIndex=prevIdx;c.req._p=prevP;\
if(r instanceof Response&&!c.finalized)c.res=r;\
return {c}_RV;\
}}catch(e){{c.req.routeIndex=prevIdx;c.req._p=prevP;return handleErr(e)}}\
}}\
function fin(){{if(!c.finalized){{const nr=(!reachedEnd&&hs.length>2)?handleErr(new Error(\"Context is not finalized. Did you forget to return a Response object or `await next()`?\")):runNf();if(nr!=={c}_RV)return nr.then(()=>c.res)}}return c.res}}\
const p=step(0);\
if(p==={c}_RV)return fin();\
return p.then(fin);\
}}",
            rc = rt.run_chain,
            c = rt.ctx_class
        ));
    }
    if used.contains("validate") {
        // R10-14: Sync-first _validate supporting BOTH sync & async ~standard.validate(val) + safeParse!
        parts.push(format!(
            "function {v}(t,s,hook){{\
function fin(c,res,next){{\
if(hook){{const hr=hook(res,c);if(hr instanceof Response)return hr;if(hr&&typeof hr.then===\"function\")return hr.then(x=>x instanceof Response?x:(res.success?(c.req.addValidatedData(t,res.data),next()):c.json(res,400)))}}\
if(!res.success)return c.json(res,400);\
c.req.addValidatedData(t,res.data);\
return next();\
}}\
function normStd(r){{return r&&r.issues?{{success:false,error:{{issues:r.issues}}}}:{{success:true,data:r?r.value:undefined}}}}\
function runAndFin(c,val,next){{\
if(typeof s.safeParse===\"function\")return fin(c,s.safeParse(val),next);\
if(s[\"~standard\"]){{const r=s[\"~standard\"].validate(val);if(r&&typeof r.then===\"function\")return r.then(x=>fin(c,normStd(x),next));return fin(c,normStd(r),next)}}\
return fin(c,{{success:true,data:val}},next);\
}}\
return function(c,next){{\
if(t===\"query\")return runAndFin(c,c.req.query(),next);\
if(t===\"param\")return runAndFin(c,c.req.param(),next);\
if(t===\"header\")return runAndFin(c,c.req.header(),next);\
if(t===\"json\")return c.req.json().then(val=>runAndFin(c,val,next),()=>c.text(\"Malformed JSON in request body\",400));\
if(t===\"form\")return c.req.parseBody().then(val=>runAndFin(c,val,next));\
return next();\
}};\
}}",
            v = rt.validate
        ));
    }
    if used.contains("wrap_sub_err") {
        parts.push(format!(
            "function {w}(eh,h){{return function(c,n){{try{{const r=h(c,n);if(r&&typeof r.then===\"function\")return r.catch(e=>eh(e,c));return r}}catch(e){{return eh(e,c)}}}}}}",
            w = rt.wrap_sub_err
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

    let has_get = app
        .routes
        .iter()
        .any(|r| !r.is_middleware && matches!(r.method, HttpMethod::Get | HttpMethod::All));
    if has_get {
        used.insert("head");
    }

    let needs_full_pipeline = app.track_route_meta
        || app.on_error_handler.is_some()
        || app.not_found_handler.is_some()
        || app.routes.iter().any(|r| {
            r.is_middleware
                || r.handlers.len() != 1
                || r.sub_on_error.is_some()
                || r.handlers
                    .iter()
                    .any(|h| h.needs_full_ctx || h.scalar_body_js.is_none() || h.validator.is_some())
        });

    if !needs_full_pipeline {
        return emit_scalar_fast_path(app, fn_name, rt, used, target);
    }

    // Full Hono middleware onion + validators + sub-app error boundaries + shared params object
    used.insert("ctx_class");
    used.insert("run_chain");
    if app.not_found_handler.is_none() {
        used.insert("not_found");
    }
    if app.on_error_handler.is_none() {
        used.insert("on_error");
    }
    if app
        .routes
        .iter()
        .any(|r| r.handlers.iter().any(|h| h.validator.is_some()))
    {
        used.insert("validate");
    }
    if app.routes.iter().any(|r| r.sub_on_error.is_some()) {
        used.insert("wrap_sub_err");
    }

    let mut body = String::new();
    body.push_str(&format!(
        "const __ak_m = __ak_req.method;\nconst __ak_isHead = __ak_m === \"HEAD\";\nconst __ak_em = __ak_isHead ? \"GET\" : __ak_m;\nconst __ak_p = {}(__ak_req.url);\nconst __ak_hs = [];\n{}",
        rt.path,
        if app.track_route_meta { "const __ak_mr = [];\n" } else { "" }
    ));

    let ep_ref = format!("{}_EP", rt.ctx_class);

    // Stride-2 __ak_hs: [handler0, params0, handler1, params1, ...] (R10-12a: isolated per-route params!)
    for (ri, route) in app.routes.iter().enumerate() {
        let method_cond = match route.method {
            HttpMethod::All => "true".to_string(),
            HttpMethod::Get => "__ak_em === \"GET\"".to_string(),
            m => format!("__ak_m === \"{}\"", m.as_str()),
        };

        let meta_desc = if app.track_route_meta {
            format!(
                "{{method:{},path:{},basePath:\"/\"}}",
                serde_json::to_string(route.method.as_str()).unwrap(),
                serde_json::to_string(&route.path.raw).unwrap()
            )
        } else {
            String::new()
        };

        let make_push_stmts = |params_expr: &str| -> String {
            let mut s = String::new();
            for h in &route.handlers {
                let mut h_expr = if let Some(val) = &h.validator {
                    let target_lit = serde_json::to_string(&val.target).unwrap();
                    if let Some(hk) = &val.hook_expr {
                        format!("{}({target_lit}, {}, {hk})", rt.validate, val.schema_expr)
                    } else {
                        format!("{}({target_lit}, {})", rt.validate, val.schema_expr)
                    }
                } else {
                    format!("({})", h.raw_fn_source)
                };
                if let Some(sub_err) = &route.sub_on_error {
                    h_expr = format!("{}({sub_err}, {h_expr})", rt.wrap_sub_err);
                }
                s.push_str(&format!("__ak_hs.push({h_expr}, {params_expr});"));
                if app.track_route_meta {
                    s.push_str(&format!("__ak_mr.push({meta_desc});"));
                }
            }
            s
        };

        if route.path.raw == "*" || route.path.raw == "/*" {
            let push_stmts = make_push_stmts(&ep_ref);
            if route.method == HttpMethod::All {
                body.push_str(&format!("{push_stmts}\n"));
            } else {
                body.push_str(&format!("if ({method_cond}) {{ {push_stmts} }}\n"));
            }
            continue;
        }

        if route.path.is_static {
            let push_stmts = make_push_stmts(&ep_ref);
            let path_lit = serde_json::to_string(&route.path.raw).unwrap();
            let path_cond = if route.is_middleware {
                let prefix_slash = if route.path.raw == "/" {
                    "/".to_string()
                } else {
                    format!("{}/", route.path.raw.trim_end_matches('/'))
                };
                if route.path.raw == "/" {
                    "true".to_string()
                } else {
                    format!(
                        "(__ak_p === {path_lit} || __ak_p.startsWith({}))",
                        serde_json::to_string(&prefix_slash).unwrap()
                    )
                }
            } else if !app.strict_trailing_slash && route.path.raw != "/" {
                let alt = format!("{}/", route.path.raw.trim_end_matches('/'));
                format!(
                    "(__ak_p === {path_lit} || __ak_p === {})",
                    serde_json::to_string(&alt).unwrap()
                )
            } else {
                format!("__ak_p === {path_lit}")
            };
            body.push_str(&format!(
                "if ({method_cond} && {path_cond}) {{ {push_stmts} }}\n"
            ));
        } else {
            let (re_src, param_names) = build_route_regex(&route.path, route.is_middleware);
            let re_lit = serde_json::to_string(&re_src).unwrap();
            let m_var = format!("__ak_rm{ri}");
            if !param_names.is_empty() {
                used.insert("dec");
            }
            let (param_decl, params_ref) = if param_names.is_empty() {
                (String::new(), ep_ref.clone())
            } else {
                let entries: Vec<String> = param_names
                    .iter()
                    .enumerate()
                    .map(|(pi, pname)| {
                        format!(
                            "{}: {}({m_var}[{}] || \"\")",
                            serde_json::to_string(pname).unwrap(),
                            rt.dec,
                            pi + 1
                        )
                    })
                    .collect();
                let pv = format!("__ak_ps{ri}");
                (format!("const {pv} = {{ {} }}; ", entries.join(", ")), pv)
            };
            let push_stmts = make_push_stmts(&params_ref);
            body.push_str(&format!(
                "if ({method_cond}) {{ const {m_var} = new RegExp({re_lit}).exec(__ak_p); if ({m_var}) {{ {param_decl}{push_stmts} }} }}\n"
            ));
        }
    }

    let nf_expr = if let Some(nf) = &app.not_found_handler {
        format!("(c) => ({nf})(c)")
    } else {
        format!("() => {}()", rt.not_found)
    };
    let oe_expr = if let Some(oe) = &app.on_error_handler {
        format!("(e, c) => ({oe})(e, c)")
    } else {
        format!("(e) => {}(e)", rt.on_error)
    };

    body.push_str(&format!(
        "const __ak_c = new {}(__ak_req, __ak_env, __ak_ctx, {ep_ref}, __ak_p);\n",
        rt.ctx_class
    ));
    body.push_str(&format!(
        "const __ak_out = {}(__ak_c, __ak_hs, {nf_expr}, {oe_expr}{});\n",
        rt.run_chain,
        if app.track_route_meta { ", __ak_mr" } else { "" }
    ));
    if has_get {
        body.push_str(&format!(
            "if (__ak_isHead) return (__ak_out && typeof __ak_out.then === \"function\") ? __ak_out.then({}) : {}(__ak_out);\n",
            rt.head, rt.head
        ));
    }
    body.push_str("return __ak_out;\n");

    let fetch_fn_decl = format!("function {fn_name}(__ak_req, __ak_env, __ak_ctx) {{\n{body}}}");
    let runtime_decls = emit_inline_runtime(rt, &used, target);
    EmitHonoResult {
        fetch_fn_decl,
        runtime_decls,
        used_runtime: used,
    }
}

fn escape_regex_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(
            ch,
            '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Build an exact Hono-compatible regex for parametric/wildcard paths, including
/// trailing regex slash parity (e.g. `/:rest{.+}` matching across `/`).
fn build_route_regex(path: &ParsedPath, is_middleware: bool) -> (String, Vec<String>) {
    let mut re = String::from("^");
    let mut names = Vec::new();
    let len = path.segments.len();

    for (i, seg) in path.segments.iter().enumerate() {
        let is_last = i + 1 == len;
        match seg {
            PathSegment::Static(lit) => {
                re.push('/');
                re.push_str(&escape_regex_literal(lit));
            }
            PathSegment::Param {
                name,
                regex,
                optional,
            } => {
                names.push(name.clone());
                let inner = match regex {
                    Some(r) => r.clone(),
                    None => "[^/]+".to_string(),
                };
                if *optional {
                    re.push_str(&format!("(?:/({inner}))?"));
                } else {
                    re.push_str(&format!("/({inner})"));
                }
            }
            PathSegment::Wildcard => {
                if is_last {
                    re.push_str("(?:/.*)?");
                } else {
                    re.push_str("/[^/]+");
                }
            }
        }
    }

    if is_middleware && !path.has_wildcard {
        re.push_str("(?:/.*)?$");
    } else {
        re.push('$');
    }
    (re, names)
}

fn emit_scalar_fast_path(
    app: &HonoAppIr,
    fn_name: &str,
    rt: &HonoRuntimeRefs,
    mut used: BTreeSet<&'static str>,
    target: &TargetProfile,
) -> EmitHonoResult {
    used.insert("not_found");
    used.insert("on_error");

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
        let h = &route.handlers[0];
        let method_cond = match route.method {
            HttpMethod::All => "true".to_string(),
            HttpMethod::Get => "__ak_em === \"GET\"".to_string(),
            m => format!("__ak_m === \"{}\"", m.as_str()),
        };
        let is_head_eligible = matches!(route.method, HttpMethod::Get | HttpMethod::All);
        let scalar_body = h.scalar_body_js.as_deref().unwrap_or("");
        let handler_exec = if h.scalar_is_async {
            format!("(async () => {{ {scalar_body} }})()")
        } else {
            format!("(() => {{ {scalar_body} }})()")
        };

        if route.path.is_static {
            let path_lit = serde_json::to_string(&route.path.raw).unwrap();
            let ret = wrap_return(&handler_exec, is_head_eligible);
            body.push_str(&format!(
                "if ({method_cond} && __ak_p === {path_lit}) {{\n  try {{ {ret} }} catch (__ak_e) {{ return {}(__ak_e); }}\n}}\n",
                rt.on_error
            ));
        } else {
            let needs_regex = route.path.has_wildcard
                || route.path.has_optional
                || route
                    .path
                    .segments
                    .iter()
                    .any(|s| matches!(s, PathSegment::Param { regex: Some(_), .. }));
            if !route.path.param_names.is_empty() {
                used.insert("dec");
            }
            if needs_regex {
                // R10-12d: Use regex for custom-regex/wildcard/optional routes (e.g. /files/:rest{.+})!
                let (re_src, param_names) = build_route_regex(&route.path, false);
                let re_lit = serde_json::to_string(&re_src).unwrap();
                let m_var = format!("__ak_sm{idx}");
                let mut param_binds = String::new();
                for (pi, _) in param_names.iter().enumerate() {
                    param_binds.push_str(&format!(
                        "const __ak_pm_{pi} = {m_var}[{}] === undefined ? undefined : {}({m_var}[{}]);\n",
                        pi + 1,
                        rt.dec,
                        pi + 1
                    ));
                }
                let ret = wrap_return(&handler_exec, is_head_eligible);
                body.push_str(&format!(
                    "if ({method_cond}) {{\n  const {m_var} = new RegExp({re_lit}).exec(__ak_p);\n  if ({m_var}) {{\n    {param_binds}try {{ {ret} }} catch (__ak_e) {{ return {}(__ak_e); }}\n  }}\n}}\n",
                    rt.on_error
                ));
            } else {
                let segs = &route.path.segments;
                let seg_count = segs.len();
                let mut conds = vec![method_cond];
                let mut param_binds = String::new();
                let parts_var = format!("__ak_sp{idx}");
                let mut p_idx = 0usize;

                for (si, seg) in segs.iter().enumerate() {
                    match seg {
                        PathSegment::Static(lit) => {
                            let lit_s = serde_json::to_string(lit).unwrap();
                            conds.push(format!("{parts_var}[{si}] === {lit_s}"));
                        }
                        PathSegment::Param { .. } => {
                            conds.push(format!("{parts_var}[{si}] !== \"\""));
                            // R10-12c & R10-17: Safe tryDecodeURI + indexed JS ident `__ak_pm_{p_idx}`!
                            param_binds.push_str(&format!(
                                "const __ak_pm_{p_idx} = {}({parts_var}[{si}]);\n",
                                rt.dec
                            ));
                            p_idx += 1;
                        }
                        PathSegment::Wildcard => {}
                    }
                }

                let ret = wrap_return(&handler_exec, is_head_eligible);
                body.push_str(&format!(
                    "if (__ak_p.charCodeAt(0) === 47) {{\n  const {parts_var} = __ak_p.slice(1).split(\"/\");\n  if ({parts_var}.length === {seg_count} && {}) {{\n    {param_binds}try {{ {ret} }} catch (__ak_e) {{ return {}(__ak_e); }}\n  }}\n}}\n",
                    conds.join(" && "),
                    rt.on_error
                ));
            }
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
