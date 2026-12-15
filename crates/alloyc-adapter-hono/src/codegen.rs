use crate::ir::{HonoAppIr, HonoRuntimeRefs, HttpMethod, ParsedPath, PathSegment, RouteEntryIr};
use alloyc_air::{
    JsonResponseSpec, StringDispatchArm, StringDispatchTable, TargetEngine, TargetProfile,
};
use alloyc_codegen_js::{
    emit_default_json_response_for_profile, emit_fast_query_get_fn_for_profile,
    emit_hoisted_headers_for_profile, emit_hoisted_string_dispatch_for_profile,
    emit_json_response_for_profile,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;

/// Deduplication map for hoisted handler expressions keyed by `(eval_span, expr_js)`.
pub type HandlerDedupMap = FxHashMap<(Option<(usize, usize)>, String), String>;

/// Map from registration statement span `(start, end)` to hoisted `(lhs, rhs)` assignments.
pub type SpanAssignsMap = FxHashMap<(usize, usize), Vec<(String, String)>>;

/// Strategy for hoisting Hono middleware / handler / validator expressions so every
/// factory call (`makeMw("a")`, `zValidator(...)`, etc.) executes ONCE at registration
/// time instead of per-request inside `fetch()`.
pub enum HandlerHoistSink<'a> {
    /// Module-scoped app: declares `let <prefix>_hN` at bundle top (zero TDZ) and emits
    /// `<prefix>_hN = (<expr>)` at the exact registration statement span.
    TopLevel {
        prefix: &'a str,
        next_id: &'a mut usize,
        dedup: &'a mut HandlerDedupMap,
        slot_decls: &'a mut Vec<String>,
        assigns_by_span: &'a mut SpanAssignsMap,
        fallback_init_assigns: &'a mut Vec<(String, String)>,
    },
    /// Function-scoped (`is_inline`) app: stores per-instance handlers in closure-local
    /// `__ak_h` (or mounted local sub-app array) so repeated factory calls never collide.
    Inline {
        app_var: &'a str,
        app_reg_spans: &'a FxHashSet<(usize, usize)>,
        sub_var_by_span: &'a FxHashMap<(usize, usize), String>,
        next_app_slot: &'a mut usize,
        next_sub_slot: &'a mut FxHashMap<String, usize>,
        dedup: &'a mut HandlerDedupMap,
        init_assigns: &'a mut Vec<(String, String)>,
        span_assigns: &'a mut SpanAssignsMap,
        used_sub_vars: &'a mut FxHashSet<String>,
        uses_app_h: &'a mut bool,
    },
}

impl HandlerHoistSink<'_> {
    fn hoist(&mut self, eval_span: Option<(usize, usize)>, expr_js: String) -> String {
        match self {
            Self::TopLevel {
                prefix,
                next_id,
                dedup,
                slot_decls,
                assigns_by_span,
                fallback_init_assigns,
            } => {
                let key = (eval_span, expr_js.clone());
                if let Some(existing) = dedup.get(&key) {
                    return existing.clone();
                }
                let slot = format!("{prefix}_h{}", **next_id);
                **next_id += 1;
                dedup.insert(key, slot.clone());
                slot_decls.push(slot.clone());
                if let Some(sp) = eval_span {
                    assigns_by_span
                        .entry(sp)
                        .or_default()
                        .push((slot.clone(), expr_js));
                } else {
                    fallback_init_assigns.push((slot.clone(), expr_js));
                }
                slot
            }
            Self::Inline {
                app_var,
                app_reg_spans,
                sub_var_by_span,
                next_app_slot,
                next_sub_slot,
                dedup,
                init_assigns,
                span_assigns,
                used_sub_vars,
                uses_app_h,
            } => {
                let key = (eval_span, expr_js.clone());
                if let Some(existing) = dedup.get(&key) {
                    return existing.clone();
                }
                if let Some(sp) = eval_span {
                    if app_reg_spans.contains(&sp) {
                        let k = **next_app_slot;
                        **next_app_slot += 1;
                        **uses_app_h = true;
                        let slot = format!("__ak_h[{k}]");
                        dedup.insert(key, slot.clone());
                        span_assigns
                            .entry(sp)
                            .or_default()
                            .push((format!("{app_var}._h[{k}]"), expr_js));
                        return slot;
                    }
                    if let Some(sub_var) = sub_var_by_span.get(&sp) {
                        let counter = next_sub_slot.entry(sub_var.clone()).or_insert(0);
                        let k = *counter;
                        *counter += 1;
                        used_sub_vars.insert(sub_var.clone());
                        let slot = format!("{sub_var}[{k}]");
                        dedup.insert(key, slot.clone());
                        span_assigns
                            .entry(sp)
                            .or_default()
                            .push((slot.clone(), expr_js));
                        return slot;
                    }
                }
                let k = **next_app_slot;
                **next_app_slot += 1;
                **uses_app_h = true;
                let slot = format!("__ak_h[{k}]");
                dedup.insert(key, slot.clone());
                init_assigns.push((slot.clone(), expr_js));
                slot
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmitHonoResult {
    pub fetch_fn_decl: String,
    pub runtime_decls: String,
    /// Module-scoped hoisted declarations (e.g. compiled route `RegExp` constants) shared across calls.
    pub hoisted_decls: Vec<String>,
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
            "function {}(u){{const s=u.indexOf(\"://\");const a=s===-1?0:u.indexOf(\"/\",s+3);if(a===-1)return\"/\";const q=u.indexOf(\"?\",a);const h=u.indexOf(\"#\",a);const e=q===-1?h:(h===-1?q:(q<h?q:h));const p=e===-1?u.slice(a):u.slice(a,e);if(p.indexOf(\"%\")===-1)return p;try{{return decodeURI(p.indexOf(\"%25\")===-1?p:p.replace(/%25/g,\"%2525\"))}}catch(_){{return p}}}}",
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
        parts.push(emit_fast_query_get_fn_for_profile(&rt.query, target));
    }
    if used.contains("queries") {
        parts.push(format!(
            "function {}(u,k){{const h=u.indexOf(\"#\"),q=u.indexOf(\"?\");if(q===-1||(h!==-1&&h<q))return k===undefined?{{}}:undefined;const p=new URLSearchParams(u.slice(q+1,h===-1?u.length:h));if(k!==undefined){{const a=p.getAll(k);return a.length?a:undefined}}const o={{}};for(const[x,y]of p.entries())(o[x]||(o[x]=[])).push(y);return o}}",
            rt.queries
        ));
    }
    if used.contains("json") || used.contains("json_hdrs") {
        let jh = emit_hoisted_headers_for_profile(&[("content-type", "application/json")], target);
        parts.push(format!(
            "let {j}_JH,{j}_JI;function {j}_GH(){{return {j}_JH??=({jh})}}function {j}_GI(){{return {j}_JI??=({{status:200,headers:{j}_GH()}})}}",
            j = rt.json
        ));
    }
    if used.contains("json") {
        if target.use_fast_json_response {
            let fast_default =
                emit_default_json_response_for_profile("d", &format!("{}_GI()", rt.json), target);
            let fast_status = emit_json_response_for_profile(
                &JsonResponseSpec {
                    payload_js: "d".to_string(),
                    status_js: Some("s".to_string()),
                    headers_js: Some(format!("{}_GH()", rt.json)),
                },
                target,
            );
            let fast_custom = emit_json_response_for_profile(
                &JsonResponseSpec {
                    payload_js: "d".to_string(),
                    status_js: Some("st".to_string()),
                    headers_js: Some("hd".to_string()),
                },
                target,
            );
            let default_branch = if target.engine == TargetEngine::V8 {
                format!(
                    "if(!s&&!h){{const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");return new Response(b,{j}_GI())}}",
                    j = rt.json
                )
            } else {
                String::new()
            };
            // Use getter-free `"toJSON"in d` (`[[HasProperty]]`) rather than `typeof d.toJSON`
            // so `get toJSON()` accessors are evaluated AT MOST ONCE inside `JSON.stringify(d)`,
            // while ordinary plain objects still take `Response.json(d)` fast paths!
            parts.push(format!(
                "function {j}(d,s,h){{{default_branch}if(d===undefined||typeof d===\"function\"||typeof d===\"symbol\")throw new TypeError(\"Value is not JSON serializable\");if(d&&typeof d===\"object\"&&\"toJSON\"in d){{const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");if(!s&&!h)return new Response(b,{j}_GI());const st=typeof s===\"number\"?s:(s&&s.status)||200;const eh=h||(s&&s.headers);if(!eh)return new Response(b,{{status:st,headers:{j}_GH()}});const hd=new Headers(eh);if(!hd.has(\"content-type\"))hd.set(\"content-type\",\"application/json\");return new Response(b,{{status:st,headers:hd}})}}if(!s&&!h)return {fast_default};if(typeof s===\"number\"&&!h)return {fast_status};const st=typeof s===\"number\"?s:(s&&s.status)||200;const eh=h||(s&&s.headers);if(!eh)return Response.json(d,{{status:st,headers:{j}_GH()}});const hd=new Headers(eh);if(!hd.has(\"content-type\"))hd.set(\"content-type\",\"application/json\");return {fast_custom}}}",
                j = rt.json
            ));
        } else {
            parts.push(format!(
                "function {j}(d,s,h){{const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");if(!s&&!h)return new Response(b,{j}_GI());const st=typeof s===\"number\"?s:(s&&s.status)||200;const eh=h||(s&&s.headers);if(!eh)return new Response(b,{{status:st,headers:{j}_GH()}});const hd=new Headers(eh);if(!hd.has(\"content-type\"))hd.set(\"content-type\",\"application/json\");return new Response(b,{{status:st,headers:hd}})}}",
                j = rt.json
            ));
        }
    }
    if used.contains("text") {
        let th = emit_hoisted_headers_for_profile(
            &[("content-type", "text/plain; charset=UTF-8")],
            target,
        );
        parts.push(format!(
            "let {t}_TH;function {t}(t,s,h){{if(!s&&!h)return new Response(t);if(typeof s===\"object\"){{const hd=new Headers(s.headers);if(!hd.has(\"content-type\"))hd.set(\"content-type\",\"text/plain; charset=UTF-8\");return new Response(t,{{...s,headers:hd}})}}if(h){{const hd=new Headers(h);if(!hd.has(\"content-type\"))hd.set(\"content-type\",\"text/plain; charset=UTF-8\");return new Response(t,{{status:s||200,headers:hd}})}}return new Response(t,{{status:s||200,headers:({t}_TH??=({th}))}})}}",
            t = rt.text
        ));
    }
    if used.contains("html_esc") {
        parts.push(format!(
            "function {esc}(v){{if(v==null||typeof v===\"boolean\")return\"\";if(typeof v===\"number\")return\"\"+v;if(Array.isArray(v)){{let o=\"\";for(let i=0;i<v.length;i++)o+={esc}(v[i]);return o}}if(typeof v===\"object\"&&v.isEscaped)return\"\"+v;const s=\"\"+v;const m=s.search(/[&<>\"']/);if(m===-1)return s;let o=\"\",a=0;for(let i=m;i<s.length;i++){{let r;switch(s.charCodeAt(i)){{case 34:r=\"&quot;\";break;case 39:r=\"&#39;\";break;case 38:r=\"&amp;\";break;case 60:r=\"&lt;\";break;case 62:r=\"&gt;\";break;default:continue}}o+=s.slice(a,i)+r;a=i+1}}return o+s.slice(a)}}",
            esc = rt.html_esc
        ));
    }
    if used.contains("html") {
        let hh = emit_hoisted_headers_for_profile(
            &[("content-type", "text/html; charset=UTF-8")],
            target,
        );
        parts.push(format!(
            "let {hm}_HI;function {hm}(t,s,h){{if(!s&&!h)return new Response(t,{hm}_HI??=({{status:200,headers:{hh}}}));return new Response(t,{{status:s||200,headers:h?{{\"content-type\":\"text/html; charset=UTF-8\",...h}}:{{\"content-type\":\"text/html; charset=UTF-8\"}}}})}}",
            hm = rt.html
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
    if used.contains("async_fin") {
        if used.contains("head") {
            parts.push(format!(
                "function {af}(p,h){{return p.then(v=>{{const x=v==null?{nf}():v;return h?{hd}(x):x}}).catch(e=>{{const r={oe}(e);return h?{hd}(r):r}})}}",
                af = rt.async_fin,
                nf = rt.not_found,
                hd = rt.head,
                oe = rt.on_error
            ));
        } else {
            parts.push(format!(
                "function {af}(p){{return p.then(v=>v==null?{nf}():v).catch({oe})}}",
                af = rt.async_fin,
                nf = rt.not_found,
                oe = rt.on_error
            ));
        }
    }
    if used.contains("not_found") {
        let nfh = emit_hoisted_headers_for_profile(
            &[("content-type", "text/plain; charset=UTF-8")],
            target,
        );
        parts.push(format!(
            "let {nf}_I;function {nf}(){{return new Response(\"404 Not Found\",{nf}_I??=({{status:404,headers:{nfh}}}))}}",
            nf = rt.not_found
        ));
    }
    if used.contains("on_error") {
        let oeh = emit_hoisted_headers_for_profile(
            &[("content-type", "text/plain; charset=UTF-8")],
            target,
        );
        parts.push(format!(
            "let {oe}_I;function {oe}(e){{if(e&&typeof e.getResponse===\"function\")return e.getResponse();return new Response(\"Internal Server Error\",{oe}_I??=({{status:500,headers:{oeh}}}))}}",
            oe = rt.on_error
        ));
    }
    if used.contains("ctx_class") {
        let jh =
            emit_hoisted_headers_for_profile(&[("content-type", "application/json")], target);
        let need_sj = used.contains("ctx_sj");
        let need_hi = used.contains("ctx_hi");
        let need_bound = used.contains("ctx_bound");
        let ctx_json_fast = if target.use_fast_json_response && target.engine != TargetEngine::V8 {
            let fast_resp = emit_default_json_response_for_profile(
                "d",
                &format!("({c}_JI??=({{status:200,headers:{jh}}}))", c = rt.ctx_class),
                target,
            );
            format!(
                "if(!this._h&&!this._res&&!this._st&&!s&&!h&&!this.finalized&&d!==undefined&&typeof d!==\"function\"&&typeof d!==\"symbol\"&&!(d&&typeof d===\"object\"&&\"toJSON\"in d))return this._fin({fast_resp});",
            )
        } else if target.use_fast_json_response {
            format!(
                "if(!this._h&&!this._res&&!this._st&&!s&&!h&&!this.finalized){{const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");return this._fin(new Response(b,({c}_JI??=({{status:200,headers:{jh}}}))))}}",
                c = rt.ctx_class
            )
        } else {
            String::new()
        };
        let mut cache_vars = Vec::new();
        if target.use_fast_json_response || need_sj {
            cache_vars.push(format!("{}_JI", rt.ctx_class));
        }
        if need_hi {
            cache_vars.push(format!("{}_HI", rt.ctx_class));
        }
        let ctx_ji_decl = if cache_vars.is_empty() {
            String::new()
        } else {
            format!("let {};", cache_vars.join(","))
        };
        let sj_method = if need_sj {
            format!(
                "_sj(b,s,h){{if(!this._h&&!this._res&&!this._st&&!s&&!h&&!this.finalized)return this._fin(new Response(b,({c}_JI??=({{status:200,headers:{jh}}}))));const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(b,{{status:st,headers:this._mkH(\"application/json\",h||(s&&s.headers))}}))}}",
                c = rt.ctx_class
            )
        } else {
            String::new()
        };
        let html_fast = if need_hi {
            let hh = emit_hoisted_headers_for_profile(
                &[("content-type", "text/html; charset=UTF-8")],
                target,
            );
            format!(
                "if(!this._h&&!this._res&&!this._st&&!s&&!h&&!this.finalized)return this._fin(new Response(t,({c}_HI??=({{status:200,headers:{hh}}}))));",
                c = rt.ctx_class
            )
        } else {
            String::new()
        };
        let ctx_methods = if need_bound {
            format!(
                "get status(){{return s=>{{this._st=s}}}}_hdr(k,v,o){{const app=!!(o&&o.append);if(this._res){{if(!(this._res instanceof Response))this._res=new Response(this._res.body,this._res);try{{if(v===undefined)this._res.headers.delete(k);else if(app)this._res.headers.append(k,v);else this._res.headers.set(k,v)}}catch(_){{const h=new Headers(this._res.headers);if(v===undefined)h.delete(k);else if(app)h.append(k,v);else h.set(k,v);this._res=new Response(this._res.body,{{status:this._res.status,statusText:this._res.statusText,headers:h}})}}return}}if(!this._h)this._h=[];this._h.push([k,v,app])}}get header(){{return(k,v,o)=>this._hdr(k,v,o)}}get get(){{return k=>this._var?this._var.get(k):undefined}}get set(){{return(k,v)=>{{if(!this._var)this._var=new Map();this._var.set(k,v)}}}}get var(){{return this._var?Object.fromEntries(this._var.entries()):{{}}}}_mkH(ct,extra){{if(!this._h&&!this._res&&!extra)return ct?{{\"content-type\":ct}}:undefined;let h;if(this._res){{h=new Headers(this._res.headers)}}else{{h=new Headers();this._applyH(h);this._h=null}}if(ct)h.set(\"content-type\",ct);if(extra){{const eh=new Headers(extra);eh.forEach((v,k)=>{{if(k.toLowerCase()===\"set-cookie\")h.append(k,v);else h.set(k,v)}})}}return h}}_fin(r){{if(!this.finalized){{this._res=r;this.finalized=true}}return r}}{sj_method}_json(d,s,h){{{ctx_json_fast}const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(b,{{status:st,headers:this._mkH(\"application/json\",h||(s&&s.headers))}}))}}get json(){{return(d,s,h)=>this._json(d,s,h)}}_text(t,s,h){{if(!this._h&&!this._res&&!this._st&&!s&&!h&&!this.finalized)return this._fin(new Response(t));const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(t,{{status:st,headers:this._mkH(\"text/plain; charset=UTF-8\",h||(s&&s.headers))}}))}}get text(){{return(t,s,h)=>this._text(t,s,h)}}_html(t,s,h){{{html_fast}const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(t,{{status:st,headers:this._mkH(\"text/html; charset=UTF-8\",h||(s&&s.headers))}}))}}get html(){{return(t,s,h)=>this._html(t,s,h)}}get body(){{return(d,s,h)=>{{const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(d,{{status:st,headers:this._mkH(null,h||(s&&s.headers))}}))}}}}get newResponse(){{return(d,s,h)=>this.body(d,s,h)}}get redirect(){{return(l,s=302)=>{{const h=this._mkH(null,null)||new Headers();h.set(\"location\",String(l));return this._fin(new Response(null,{{status:s,headers:h}}))}}}}get notFound(){{return()=>this._nf?this._nf(this):new Response(\"404 Not Found\",{{status:404,headers:{{\"content-type\":\"text/plain; charset=UTF-8\"}}}})}}get setRenderer(){{return f=>{{this._rnd=f}}}}get render(){{return(x,...a)=>this._rnd?this._rnd(x,...a):this._html(x)}}}}"
            )
        } else {
            format!(
                "status(s){{this._st=s}}header(k,v,o){{const app=!!(o&&o.append);if(this._res){{if(!(this._res instanceof Response))this._res=new Response(this._res.body,this._res);try{{if(v===undefined)this._res.headers.delete(k);else if(app)this._res.headers.append(k,v);else this._res.headers.set(k,v)}}catch(_){{const h=new Headers(this._res.headers);if(v===undefined)h.delete(k);else if(app)h.append(k,v);else h.set(k,v);this._res=new Response(this._res.body,{{status:this._res.status,statusText:this._res.statusText,headers:h}})}}return}}if(!this._h)this._h=[];this._h.push([k,v,app])}}get(k){{return this._var?this._var.get(k):undefined}}set(k,v){{if(!this._var)this._var=new Map();this._var.set(k,v)}}get var(){{return this._var?Object.fromEntries(this._var.entries()):{{}}}}_mkH(ct,extra){{if(!this._h&&!this._res&&!extra)return ct?{{\"content-type\":ct}}:undefined;let h;if(this._res){{h=new Headers(this._res.headers)}}else{{h=new Headers();this._applyH(h);this._h=null}}if(ct)h.set(\"content-type\",ct);if(extra){{const eh=new Headers(extra);eh.forEach((v,k)=>{{if(k.toLowerCase()===\"set-cookie\")h.append(k,v);else h.set(k,v)}})}}return h}}_fin(r){{if(!this.finalized){{this._res=r;this.finalized=true}}return r}}{sj_method}json(d,s,h){{{ctx_json_fast}const b=JSON.stringify(d);if(b===undefined)throw new TypeError(\"Value is not JSON serializable\");const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(b,{{status:st,headers:this._mkH(\"application/json\",h||(s&&s.headers))}}))}}text(t,s,h){{if(!this._h&&!this._res&&!this._st&&!s&&!h&&!this.finalized)return this._fin(new Response(t));const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(t,{{status:st,headers:this._mkH(\"text/plain; charset=UTF-8\",h||(s&&s.headers))}}))}}html(t,s,h){{{html_fast}const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(t,{{status:st,headers:this._mkH(\"text/html; charset=UTF-8\",h||(s&&s.headers))}}))}}body(d,s,h){{const st=typeof s===\"number\"?s:(s&&s.status)||this._st||200;return this._fin(new Response(d,{{status:st,headers:this._mkH(null,h||(s&&s.headers))}}))}}newResponse(d,s,h){{return this.body(d,s,h)}}redirect(l,s=302){{const h=this._mkH(null,null)||new Headers();h.set(\"location\",String(l));return this._fin(new Response(null,{{status:s,headers:h}}))}}notFound(){{return this._nf?this._nf(this):new Response(\"404 Not Found\",{{status:404,headers:{{\"content-type\":\"text/plain; charset=UTF-8\"}}}})}}setRenderer(f){{this._rnd=f}}render(x,...a){{return this._rnd?this._rnd(x,...a):this.html(x)}}}}"
            )
        };
        parts.push(format!(
            "class {c}_Req{{\
constructor(r,p,path){{this.raw=r;this._p=p||{{}};this.path=path;this._v=null;this._bcJ=undefined;this._bcT=undefined;this._bcA=undefined;this._bcB=undefined;this._bcF=undefined;this.routeIndex=0;this._lri=0;this._mr=[]}}\
get url(){{return this.raw.url}}\
get method(){{return this.raw.method}}\
get matchedRoutes(){{return this._mr}}\
get routePath(){{return this._mr[this._lri]?.path??\"\"}}\
param(k){{return k===undefined?this._p:this._p[k]}}\
query(k){{const u=this.raw.url,h=u.indexOf(\"#\"),q=u.indexOf(\"?\");if(q===-1||(h!==-1&&h<q))return k===undefined?{{}}:undefined;const sp=new URLSearchParams(u.slice(q+1,h===-1?u.length:h));if(k!==undefined)return sp.has(k)?sp.get(k):undefined;const o={{}};for(const[x,y]of sp.entries())if(!Object.prototype.hasOwnProperty.call(o,x))o[x]=y;return o}}\
queries(k){{const u=this.raw.url,h=u.indexOf(\"#\"),q=u.indexOf(\"?\");if(q===-1||(h!==-1&&h<q))return k===undefined?{{}}:undefined;const sp=new URLSearchParams(u.slice(q+1,h===-1?u.length:h));if(k!==undefined){{const a=sp.getAll(k);return a.length?a:undefined}}const o={{}};for(const[x,y]of sp.entries())(o[x]||(o[x]=[])).push(y);return o}}\
header(k){{if(k===undefined){{const o={{}};this.raw.headers.forEach((v,n)=>{{o[n.toLowerCase()]=v}});return o}}return this.raw.headers.get(k)??undefined}}\
json(){{return this._bcJ??(this._bcJ=this.raw.json())}}\
text(){{return this._bcT??(this._bcT=this.raw.text())}}\
arrayBuffer(){{return this._bcA??(this._bcA=this.raw.arrayBuffer())}}\
bytes(){{return this.arrayBuffer().then(b=>new Uint8Array(b))}}\
blob(){{return this._bcB??(this._bcB=this.raw.blob())}}\
formData(){{return this._bcF??(this._bcF=this.raw.formData())}}\
async parseBody(opts){{const ct=this.raw.headers.get(\"content-type\")||\"\";if(ct.includes(\"multipart/form-data\")||ct.includes(\"application/x-www-form-urlencoded\")){{const fd=await this.formData();const all=!!(opts&&opts.all);const o={{}};fd.forEach((v,k)=>{{if(all||k.endsWith(\"[]\")){{if(Object.prototype.hasOwnProperty.call(o,k)){{if(Array.isArray(o[k]))o[k].push(v);else o[k]=[o[k],v]}}else o[k]=v}}else o[k]=v}});return o}}return{{}}}}\
addValidatedData(t,d){{if(!this._v)this._v={{}};this._v[t]=d}}\
valid(t){{return this._v?this._v[t]:undefined}}\
}}\
class {c}{{\
constructor(r,env,ec,p,path,nf){{this.req=new {c}_Req(r,p,path);this.env=env;this._ec=ec;this._nf=nf;this._st=undefined;this._h=null;this._res=undefined;this._var=null;this._rnd=null;this.finalized=false;this.error=undefined}}\
get executionCtx(){{return this._ec}}\
get res(){{if(!this._res){{const h=new Headers();this._applyH(h);this._h=null;this._res=new Response(null,{{status:404,headers:h}})}}return this._res}}\
set res(v){{if(this._res&&v&&v!==this._res){{const h=new Headers(v.headers);this._res.headers.forEach((val,k)=>{{const lk=k.toLowerCase();if(lk===\"content-type\")return;if(lk===\"set-cookie\")h.append(k,val);else if(lk===\"vary\"){{const cur=h.get(\"vary\");if(!cur)h.set(\"vary\",val);else if(!cur.includes(val))h.set(\"vary\",val+\", \"+cur)}}else if(!h.has(k))h.set(k,val)}});this._applyH(h);this._h=null;v=new Response(v.body,{{status:v.status,statusText:v.statusText,headers:h}})}}this._res=v;this.finalized=true}}\
_applyH(h){{if(!this._h)return;for(let i=0;i<this._h.length;i++){{const[k,val,app]=this._h[i];if(val===undefined)h.delete(k);else if(app)h.append(k,val);else if(!h.has(k)||k.toLowerCase()!==\"set-cookie\")h.set(k,val);else h.append(k,val)}}}}\
{ctx_methods}{ctx_ji_decl}const {c}_RV=Promise.resolve();const {c}_EP={{}};function {c}_E(e){{return e instanceof Error?e:new Error(typeof e===\"string\"?e:undefined,{{cause:e}})}}",
            c = rt.ctx_class
        ));
    }
    if used.contains("run_chain") {
        // Monomorphic sync-first stride-2 middleware onion runner:
        // R10-12a (per-handler params), R10-13a (reset c._h & await async onError), R10-13e (raw Response return preserves its own headers), R10-13f (notFound / unfinalized error)!
        parts.push(format!(
            "function {rc}(c,hs,nf,oe,mr){{\
if(mr)c.req._mr=mr;\
let i=-1,reachedEnd=false;\
function outerErr(rawE){{const e={c}_E(rawE);c.error=e;return oe(e,c)}}\
function handleErr(rawE){{try{{const e={c}_E(rawE);c.error=e;const er=oe(e,c);if(er&&typeof er.then===\"function\")return er.then(r=>{{if(r)c.res=r}});if(er)c.res=er;return {c}_RV}}catch(e2){{return Promise.reject(e2)}}}}\
function runNf(){{try{{const nfr=nf(c);if(nfr&&typeof nfr.then===\"function\")return nfr.then(r=>{{if(r)c.res=r}},handleErr);if(nfr)c.res=nfr;return {c}_RV}}catch(e){{return handleErr(e)}}}}\
function step(k){{\
if(k<=i)return Promise.reject(new Error(\"next() called multiple times\"));\
i=k;\
const idx=k*2;\
if(idx>=hs.length){{reachedEnd=true;return c.finalized?{c}_RV:runNf()}}\
const h=hs[idx],ep=hs[idx+1];\
const prevIdx=c.req.routeIndex,prevP=c.req._p;\
c.req.routeIndex=k;c.req._lri=k;c.req._p=ep;\
function onErr(e){{const er=handleErr(e);if(er!=={c}_RV)return er.finally(()=>{{c.req.routeIndex=prevIdx;c.req._p=prevP}});c.req.routeIndex=prevIdx;c.req._p=prevP;return er}}\
try{{\
const r=h(c,()=>step(k+1));\
if(r&&typeof r.then===\"function\")return r.then(v=>{{c.req.routeIndex=prevIdx;c.req._p=prevP;if(v&&!c.finalized){{c.res=v}}}},onErr);\
c.req.routeIndex=prevIdx;c.req._p=prevP;\
if(r&&!c.finalized){{c.res=r}}\
return {c}_RV;\
}}catch(e){{return onErr(e)}}\
}}\
function fin(){{if(!c.finalized){{if(!reachedEnd&&hs.length>2)return outerErr(new Error(\"Context is not finalized. Did you forget to return a Response object or `await next()`?\"));try{{const nr=runNf();if(nr!=={c}_RV)return nr.then(()=>c.res,outerErr)}}catch(e){{return outerErr(e)}}}}return c.res}}\
try{{\
const p=step(0);\
if(p==={c}_RV)return fin();\
return p.then(fin,outerErr);\
}}catch(e){{return outerErr(e)}}\
}}",
            rc = rt.run_chain,
            c = rt.ctx_class
        ));
    }
    if used.contains("validate") {
        // R10-14: Sync-first _validate supporting BOTH sync & async ~standard.validate(val) + safeParse!
        parts.push(format!(
            "function {v}(t,s,hook,std){{\
function sanData(val){{if(t!==\"header\"||typeof val!==\"object\"||val===null||Array.isArray(val))return val;const o={{}};for(const k in val)if(k!==\"cookie\")o[k]=val[k];return o}}\
function fin(c,res,val,next){{\
if(hook){{const hr=hook(Object.assign({{data:val}},res,{{target:t}}),c);if(hr instanceof Response)return hr;if(hr&&typeof hr===\"object\"&&\"response\"in hr)return hr.response;if(hr&&typeof hr.then===\"function\")return hr.then(x=>x instanceof Response?x:(x&&typeof x===\"object\"&&\"response\"in x?x.response:(res.success?(c.req.addValidatedData(t,res.data),next()):c.json(res,400))))}}\
if(!res.success)return c.json(res,400);\
c.req.addValidatedData(t,res.data);\
return next();\
}}\
function normStd(r,val){{return r&&r.issues?{{data:sanData(val),error:r.issues,success:false}}:{{success:true,data:r?r.value:undefined}}}}\
function runAndFin(c,val,next){{\
if(std&&s[\"~standard\"]){{const r=s[\"~standard\"].validate(val);if(r&&typeof r.then===\"function\")return r.then(x=>fin(c,normStd(x,val),val,next));return fin(c,normStd(r,val),val,next)}}\
if(typeof s.safeParse===\"function\")return fin(c,s.safeParse(val),val,next);\
if(s[\"~standard\"]){{const r=s[\"~standard\"].validate(val);if(r&&typeof r.then===\"function\")return r.then(x=>fin(c,normStd(x,val),val,next));return fin(c,normStd(r,val),val,next)}}\
return fin(c,{{success:true,data:val}},val,next);\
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
            "function {w}(eh,h){{return function(c,n){{const onE=e=>{{const er={c}_E(e);c.error=er;return eh(er,c)}};try{{const r=h(c,n);if(r&&typeof r.then===\"function\")return r.catch(onE);return r}}catch(e){{return onE(e)}}}}}}",
            w = rt.wrap_sub_err,
            c = rt.ctx_class
        ));
    }
    if used.contains("make_app") {
        parts.push(format!(
            "function {}(f){{return{{fetch:f,request(i,init,env,ctx){{if(i instanceof Request)return f(init?new Request(i,init):i,env,ctx);const s=String(i);return f(new Request(/^https?:\\/\\//.test(s)?s:(s.startsWith(\"/\")?\"http://localhost\"+s:\"http://localhost/\"+s),init),env,ctx)}}}}}}",
            rt.make_app
        ));
    }
    if used.contains("make_app_h") {
        parts.push(format!(
            "function {mh}(mk){{const h=[];const a={m}(mk(h));a._h=h;return a}}",
            mh = rt.make_app_h,
            m = rt.make_app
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
    emit_hono_fetch_with_hoist(app, fn_name, rt, extra_used, target, None)
}

/// Emit a straight-line, zero-Hono Fetch dispatcher function from `HonoAppIr`,
/// optionally hoisting all middleware / handler / validator expressions to execute ONCE
/// at app registration time via `hoist_sink`.
pub fn emit_hono_fetch_with_hoist(
    app: &HonoAppIr,
    fn_name: &str,
    rt: &HonoRuntimeRefs,
    extra_used: &BTreeSet<&'static str>,
    target: &TargetProfile,
    mut hoist_sink: Option<&mut HandlerHoistSink<'_>>,
) -> EmitHonoResult {
    let mut used: BTreeSet<&'static str> = extra_used.clone();
    used.insert("path");
    used.insert("make_app");

    // Native Hono strips the response body on EVERY HEAD request (including unmatched 404 and
    // error 500 responses, even when an app defines zero GET routes).
    used.insert("head");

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
    for scalar_only in ["json", "json_hdrs", "text", "html", "redirect", "query", "queries", "async_fin"] {
        used.remove(scalar_only);
    }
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
    let mut hoisted_decls: Vec<String> = Vec::new();
    let path_init = if app.strict_trailing_slash {
        format!("const __ak_p = {}(__ak_req.url);\n", rt.path)
    } else {
        format!(
            "const __ak_rp = {}(__ak_req.url);\nconst __ak_p = (__ak_rp.length > 1 && __ak_rp.charCodeAt(__ak_rp.length - 1) === 47) ? __ak_rp.slice(0, -1) : __ak_rp;\n",
            rt.path
        )
    };
    body.push_str(&format!(
        "const __ak_m = __ak_req.method;\nconst __ak_isHead = __ak_m === \"HEAD\";\nconst __ak_em = __ak_isHead ? \"GET\" : __ak_m;\n{path_init}let __ak_hs = [];\n{}",
        if app.track_route_meta { "const __ak_mr = [];\n" } else { "" }
    ));

    let ep_ref = format!("{}_EP", rt.ctx_class);

    // Precompute hoisted handler expressions & hoisted route descriptors once per route so
    // middleware factories (`makeMw(...)`), validators (`zValidator(...)`), and route
    // descriptors (`{ method, path, basePath }`) NEVER re-execute or allocate per request!
    let mut route_push_fn_data: Vec<(Vec<String>, Option<String>)> =
        Vec::with_capacity(app.routes.len());
    for (ri, route) in app.routes.iter().enumerate() {
        let meta_var = if app.track_route_meta {
            let rd_var = format!("{fn_name}_rd{ri}");
            hoisted_decls.push(format!(
                "const {rd_var}={{method:{},path:{},basePath:\"/\"}};",
                serde_json::to_string(route.method.as_str()).unwrap(),
                serde_json::to_string(&route.path.raw).unwrap()
            ));
            Some(rd_var)
        } else {
            None
        };

        let mut handler_refs: Vec<String> = Vec::with_capacity(route.handlers.len());
        for h in &route.handlers {
            let raw_expr = if let Some(val) = &h.validator {
                let target_lit = serde_json::to_string(&val.target).unwrap();
                match (&val.hook_expr, val.is_standard) {
                    (Some(hk), true) => {
                        format!("{}({target_lit}, {}, {hk}, 1)", rt.validate, val.schema_expr)
                    }
                    (Some(hk), false) => {
                        format!("{}({target_lit}, {}, {hk})", rt.validate, val.schema_expr)
                    }
                    (None, true) => {
                        format!("{}({target_lit}, {}, 0, 1)", rt.validate, val.schema_expr)
                    }
                    (None, false) => {
                        format!("{}({target_lit}, {})", rt.validate, val.schema_expr)
                    }
                }
            } else {
                h.raw_fn_source.clone()
            };
            let h_ref = if let Some(sink) = hoist_sink.as_deref_mut() {
                sink.hoist(route.eval_span, raw_expr)
            } else if h.validator.is_some() {
                raw_expr
            } else {
                format!("({raw_expr})")
            };
            let final_h = if let Some(sub_err) = &route.sub_on_error {
                format!("{}({sub_err}, {h_ref})", rt.wrap_sub_err)
            } else {
                h_ref
            };
            handler_refs.push(final_h);
        }
        route_push_fn_data.push((handler_refs, meta_var));
    }

    let make_push_stmts = |ri: usize, params_expr: &str| -> String {
        let (handler_refs, meta_var) = &route_push_fn_data[ri];
        if handler_refs.is_empty() {
            return String::new();
        }
        let mut hs_args = String::new();
        for (i, h_ref) in handler_refs.iter().enumerate() {
            if i > 0 {
                hs_args.push(',');
            }
            hs_args.push_str(h_ref);
            hs_args.push(',');
            hs_args.push_str(params_expr);
        }
        let mut s = format!("__ak_hs.push({hs_args});");
        if let Some(rd_var) = meta_var {
            let mut mr_args = String::new();
            for i in 0..handler_refs.len() {
                if i > 0 {
                    mr_args.push(',');
                }
                mr_args.push_str(rd_var);
            }
            s.push_str(&format!("__ak_mr.push({mr_args});"));
        }
        s
    };

    let mut emit_non_static_route = |ri: usize,
                                     route: &RouteEntryIr,
                                     include_method_guard: bool,
                                     hoisted: &mut Vec<String>,
                                     out: &mut String| {
        let method_cond = match route.method {
            HttpMethod::All => "true".to_string(),
            HttpMethod::Get => "__ak_em === \"GET\"".to_string(),
            m => format!("__ak_m === \"{}\"", m.as_str()),
        };
        if route.path.raw == "*" || route.path.raw == "/*" {
            let push_stmts = make_push_stmts(ri, &ep_ref);
            if !include_method_guard || route.method == HttpMethod::All {
                out.push_str(&format!("{push_stmts}\n"));
            } else {
                out.push_str(&format!("if ({method_cond}) {{ {push_stmts} }}\n"));
            }
            return;
        }
        if route.path.is_static {
            let push_stmts = make_push_stmts(ri, &ep_ref);
            let path_lit = serde_json::to_string(&route.path.raw).unwrap();
            if include_method_guard && route.method != HttpMethod::All {
                out.push_str(&format!(
                    "if ({method_cond} && __ak_p === {path_lit}) {{ {push_stmts} }}\n"
                ));
            } else {
                out.push_str(&format!("if (__ak_p === {path_lit}) {{ {push_stmts} }}\n"));
            }
            return;
        }
        let (re_src, param_names) = build_route_regex(&route.path);
        let re_lit = serde_json::to_string(&re_src).unwrap();
        let m_var = format!("__ak_rm{ri}");
        if !param_names.is_empty() {
            used.insert("dec");
        }
        let (param_decl, params_ref) = if param_names.is_empty() {
            (String::new(), ep_ref.clone())
        } else {
            // Hono v5 parity: duplicate param names keep the FIRST match; optional absent params stay `undefined`.
            let mut seen = BTreeSet::new();
            let mut entries: Vec<String> = Vec::new();
            for (pi, pname) in param_names.iter().enumerate() {
                if !seen.insert(pname.as_str()) {
                    continue;
                }
                let g = pi + 1;
                entries.push(format!(
                    "{}: {m_var}[{g}] === undefined ? undefined : {}({m_var}[{g}])",
                    serde_json::to_string(pname).unwrap(),
                    rt.dec
                ));
            }
            let pv = format!("__ak_ps{ri}");
            (format!("const {pv} = {{ {} }}; ", entries.join(", ")), pv)
        };
        let push_stmts = make_push_stmts(ri, &params_ref);
        let re_var = format!("{fn_name}_re{ri}");
        hoisted.push(format!("const {re_var} = new RegExp({re_lit});"));
        let exec_body = format!(
            "const {m_var} = {re_var}.exec(__ak_p); if ({m_var}) {{ {param_decl}{push_stmts} }}"
        );
        if include_method_guard && route.method != HttpMethod::All {
            out.push_str(&format!("if ({method_cond}) {{ {exec_body} }}\n"));
        } else {
            out.push_str(&format!("{{ {exec_body} }}\n"));
        }
    };

    // Track whether any `ALL` / `HEAD` route exists and total routes per method so isolated
    // static route arms can reuse a single registration-time hoisted readonly `__ak_hs` array
    // with zero per-request `.push()` or array allocation.
    let has_any_all = app.routes.iter().any(|r| r.method == HttpMethod::All);
    let has_any_head = app.routes.iter().any(|r| r.method == HttpMethod::Head);
    let mut method_total_routes: FxHashMap<HttpMethod, usize> = FxHashMap::default();
    for r in &app.routes {
        *method_total_routes.entry(r.method).or_insert(0) += 1;
    }

    // Stride-2 __ak_hs: [handler0, params0, handler1, params1, ...] (R10-12a: isolated per-route params!)
    // Group contiguous non-ALL/non-HEAD runs by HTTP method (`if / else if` or `switch (__ak_em)`)
    // and dispatch contiguous static runs inside each method via `emit_hoisted_string_dispatch_for_profile`.
    let mut ri = 0usize;
    let mut table_counter = 0usize;
    while ri < app.routes.len() {
        if matches!(app.routes[ri].method, HttpMethod::All | HttpMethod::Head) {
            emit_non_static_route(ri, &app.routes[ri], true, &mut hoisted_decls, &mut body);
            ri += 1;
            continue;
        }
        let run_start = ri;
        while ri < app.routes.len()
            && !matches!(app.routes[ri].method, HttpMethod::All | HttpMethod::Head)
        {
            ri += 1;
        }
        let mut method_order: Vec<HttpMethod> = Vec::new();
        for route in &app.routes[run_start..ri] {
            if !method_order.contains(&route.method) {
                method_order.push(route.method);
            }
        }

        let mut method_bodies: Vec<(HttpMethod, String)> = Vec::with_capacity(method_order.len());
        for method in method_order {
            let m_indices: Vec<usize> = (run_start..ri)
                .filter(|&idx| app.routes[idx].method == method)
                .collect();
            let mut m_body = String::new();
            let mut mi = 0usize;
            while mi < m_indices.len() {
                let r_idx = m_indices[mi];
                let r = &app.routes[r_idx];
                if r.path.is_static && r.path.raw != "*" && r.path.raw != "/*" {
                    let s_start = mi;
                    while mi < m_indices.len()
                        && app.routes[m_indices[mi]].path.is_static
                        && app.routes[m_indices[mi]].path.raw != "*"
                        && app.routes[m_indices[mi]].path.raw != "/*"
                    {
                        mi += 1;
                    }
                    let static_slice = &m_indices[s_start..mi];
                    // Every route for `method` is exclusively inside this static dispatch table
                    // and no `ALL` (or `HEAD` for `GET`) route can overlap `__ak_hs`.
                    let isolated_static_run = !has_any_all
                        && !(method == HttpMethod::Get && has_any_head)
                        && method_total_routes.get(&method).copied().unwrap_or(0)
                            == static_slice.len();

                    // Merge duplicate static paths within this contiguous sub-run in registration
                    // order and coalesce all handler / metadata pushes into a single call per arm.
                    struct StaticArmAcc {
                        hs_args: Vec<String>,
                        mr_args: Vec<String>,
                        same_span: Option<Option<(usize, usize)>>,
                    }
                    let mut arm_order: Vec<String> = Vec::new();
                    let mut arm_accs: FxHashMap<String, StaticArmAcc> = FxHashMap::default();
                    for &s_ri in static_slice {
                        let key = app.routes[s_ri].path.raw.clone();
                        let (handler_refs, meta_var) = &route_push_fn_data[s_ri];
                        let span = app.routes[s_ri].eval_span;
                        let entry = arm_accs.entry(key.clone()).or_insert_with(|| {
                            arm_order.push(key);
                            StaticArmAcc {
                                hs_args: Vec::new(),
                                mr_args: Vec::new(),
                                same_span: Some(span),
                            }
                        });
                        if entry.same_span != Some(span) {
                            entry.same_span = None;
                        }
                        for h_ref in handler_refs {
                            entry.hs_args.push(h_ref.clone());
                            entry.hs_args.push(ep_ref.clone());
                            if let Some(rd_var) = meta_var {
                                entry.mr_args.push(rd_var.clone());
                            }
                        }
                    }
                    let arms: Vec<StringDispatchArm> = arm_order
                        .into_iter()
                        .map(|key| {
                            let acc = arm_accs.remove(&key).unwrap();
                            let mut body_js = String::new();
                            if !acc.hs_args.is_empty() {
                                let joined = acc.hs_args.join(",");
                                if isolated_static_run
                                    && let Some(Some(eval_span)) = acc.same_span
                                    && let Some(sink) = hoist_sink.as_deref_mut()
                                {
                                    let arr_ref =
                                        sink.hoist(Some(eval_span), format!("[{joined}]"));
                                    body_js.push_str(&format!("__ak_hs={arr_ref};"));
                                } else {
                                    body_js.push_str(&format!("__ak_hs.push({joined});"));
                                }
                            }
                            if !acc.mr_args.is_empty() {
                                body_js.push_str(&format!("__ak_mr.push({});", acc.mr_args.join(",")));
                            }
                            StringDispatchArm { key, body_js }
                        })
                        .collect();
                    let table_var = format!("{fn_name}_fst{table_counter}");
                    table_counter += 1;
                    let dispatched = emit_hoisted_string_dispatch_for_profile(
                        &StringDispatchTable {
                            scrutinee_js: "__ak_p".to_string(),
                            arms,
                            default_js: None,
                        },
                        &table_var,
                        target,
                    );
                    if let Some(decl) = dispatched.hoisted_decl {
                        hoisted_decls.push(decl);
                    }
                    m_body.push_str(&dispatched.dispatch_stmt);
                    m_body.push('\n');
                } else {
                    emit_non_static_route(r_idx, r, false, &mut hoisted_decls, &mut m_body);
                    mi += 1;
                }
            }
            method_bodies.push((method, m_body));
        }

        if method_bodies.len() >= 3 {
            body.push_str("switch (__ak_em) {\n");
            for (method, m_body) in method_bodies {
                let m_lit = serde_json::to_string(method.as_str()).unwrap();
                body.push_str(&format!("case {m_lit}: {{\n{m_body}}} break;\n"));
            }
            body.push_str("}\n");
        } else {
            for (bi, (method, m_body)) in method_bodies.into_iter().enumerate() {
                let method_cond = if method == HttpMethod::Get {
                    "__ak_em === \"GET\"".to_string()
                } else {
                    format!("__ak_m === \"{}\"", method.as_str())
                };
                let kw = if bi == 0 { "if" } else { "else if" };
                body.push_str(&format!("{kw} ({method_cond}) {{\n{m_body}}}\n"));
            }
        }
    }

    let nf_expr = if let Some(nf) = &app.not_found_handler {
        if let Some(sink) = hoist_sink.as_deref_mut() {
            sink.hoist(app.not_found_span, nf.clone())
        } else {
            format!("(c) => ({nf})(c)")
        }
    } else {
        rt.not_found.clone()
    };
    let oe_expr = if let Some(oe) = &app.on_error_handler {
        if let Some(sink) = hoist_sink {
            sink.hoist(app.on_error_span, oe.clone())
        } else {
            format!("(e, c) => ({oe})(e, c)")
        }
    } else {
        rt.on_error.clone()
    };

    body.push_str(&format!(
        "const __ak_c = new {}(__ak_req, __ak_env, __ak_ctx, {ep_ref}, __ak_p, {nf_expr});\n",
        rt.ctx_class
    ));
    body.push_str(&format!(
        "const __ak_out = {}(__ak_c, __ak_hs, {nf_expr}, {oe_expr}{});\n",
        rt.run_chain,
        if app.track_route_meta { ", __ak_mr" } else { "" }
    ));
    body.push_str(&format!(
        "if (__ak_isHead) return (__ak_out && typeof __ak_out.then === \"function\") ? __ak_out.then({}) : {}(__ak_out);\n",
        rt.head, rt.head
    ));
    body.push_str("return __ak_out;\n");

    let fetch_fn_decl = format!("function {fn_name}(__ak_req, __ak_env, __ak_ctx) {{\n{body}}}");
    let runtime_decls = emit_inline_runtime(rt, &used, target);
    EmitHonoResult {
        fetch_fn_decl,
        runtime_decls,
        hoisted_decls,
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
fn build_route_regex(path: &ParsedPath) -> (String, Vec<String>) {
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

    re.push('$');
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
    used.insert("head");
    if !app.routes.is_empty() {
        used.insert("async_fin");
    }

    let mut body = String::new();
    let mut hoisted_decls: Vec<String> = Vec::new();
    let has_head = true;
    let path_init = if app.strict_trailing_slash {
        format!("const __ak_p = {}(__ak_req.url);\n", rt.path)
    } else {
        format!(
            "const __ak_rp = {}(__ak_req.url);\nconst __ak_p = (__ak_rp.length > 1 && __ak_rp.charCodeAt(__ak_rp.length - 1) === 47) ? __ak_rp.slice(0, -1) : __ak_rp;\n",
            rt.path
        )
    };
    body.push_str(&format!(
        "const __ak_m = __ak_req.method;\nconst __ak_isHead = __ak_m === \"HEAD\";\nconst __ak_em = __ak_isHead ? \"GET\" : __ak_m;\n{path_init}"
    ));

    // Sync-first zero-Promise return lowering:
    // - Sync expression routes (`(c) => c.json(...)`) evaluate directly with ZERO IIFE closure,
    //   ZERO `Promise.resolve(...)`, ZERO `.then`/`.catch` closures, and ZERO microtask hops!
    // - If a sync handler happens to return a Promise/thenable, it delegates to the cold `async_fin` helper.
    let emit_handler_return = |h: &crate::ir::CompiledHandlerIr, is_head_eligible: bool| -> String {
        let scalar_body = h.scalar_body_js.as_deref().unwrap_or("");
        if h.scalar_is_async {
            let af_call = if has_head {
                let h_flag = if is_head_eligible { "__ak_isHead" } else { "false" };
                format!("{af}((async () => {{ {scalar_body} }})(), {h_flag})", af = rt.async_fin)
            } else {
                format!("{af}((async () => {{ {scalar_body} }})())", af = rt.async_fin)
            };
            return format!("return {af_call};");
        }

        let eval_expr = match &h.scalar_expr_js {
            Some(expr) => format!("({expr})"),
            None => format!("(() => {{ {scalar_body} }})()"),
        };
        let async_tail = if has_head {
            let h_flag = if is_head_eligible { "__ak_isHead" } else { "false" };
            format!(
                "if (__ak_r && typeof __ak_r.then === \"function\") return {af}(__ak_r, {h_flag});",
                af = rt.async_fin
            )
        } else {
            format!(
                "if (__ak_r && typeof __ak_r.then === \"function\") return {af}(__ak_r);",
                af = rt.async_fin
            )
        };
        if is_head_eligible {
            format!(
                "const __ak_r = {eval_expr}; {async_tail} const __ak_v = __ak_r == null ? {nf}() : __ak_r; return __ak_isHead ? {hd}(__ak_v) : __ak_v;",
                nf = rt.not_found,
                hd = rt.head
            )
        } else {
            format!(
                "const __ak_r = {eval_expr}; {async_tail} return __ak_r == null ? {nf}() : __ak_r;",
                nf = rt.not_found
            )
        }
    };

    let mut idx = 0usize;
    let mut table_counter = 0usize;
    while idx < app.routes.len() {
        // Group contiguous static non-ALL/non-HEAD runs by HTTP method and lower through
        // `alloyc-codegen-js`'s `emit_hoisted_string_dispatch_for_profile`:
        // - Below `target.string_dispatch_threshold`: compact `if`/`else if` chain checking method once.
        // - At/above threshold: module-hoisted O(1) lookup table (V8 null-proto Smi jump table on
        //   workerd/V8, `Map` int switch on Bun/JSC/SpiderMonkey).
        if app.routes[idx].path.is_static
            && !matches!(app.routes[idx].method, HttpMethod::All | HttpMethod::Head)
        {
            let run_start = idx;
            while idx < app.routes.len()
                && app.routes[idx].path.is_static
                && !matches!(app.routes[idx].method, HttpMethod::All | HttpMethod::Head)
            {
                idx += 1;
            }
            let run = &app.routes[run_start..idx];
            let mut method_order: Vec<HttpMethod> = Vec::new();
            for r in run {
                if !method_order.contains(&r.method) {
                    method_order.push(r.method);
                }
            }
            let mut method_dispatches: Vec<(HttpMethod, String)> =
                Vec::with_capacity(method_order.len());
            for method in method_order {
                let is_head_eligible = method == HttpMethod::Get;
                let arms: Vec<StringDispatchArm> = run
                    .iter()
                    .filter(|r| r.method == method)
                    .map(|r| {
                        let ret = emit_handler_return(&r.handlers[0], is_head_eligible);
                        StringDispatchArm {
                            key: r.path.raw.clone(),
                            body_js: format!(
                                "try {{ {ret} }} catch (__ak_e) {{ const __ak_er = {}(__ak_e); return __ak_isHead ? {}(__ak_er) : __ak_er; }}",
                                rt.on_error, rt.head
                            ),
                        }
                    })
                    .collect();
                let table_var = format!("{fn_name}_st{table_counter}");
                table_counter += 1;
                let dispatched = emit_hoisted_string_dispatch_for_profile(
                    &StringDispatchTable {
                        scrutinee_js: "__ak_p".to_string(),
                        arms,
                        default_js: None,
                    },
                    &table_var,
                    target,
                );
                if let Some(decl) = dispatched.hoisted_decl {
                    hoisted_decls.push(decl);
                }
                method_dispatches.push((method, dispatched.dispatch_stmt));
            }
            if method_dispatches.len() >= 3 {
                body.push_str("switch (__ak_em) {\n");
                for (method, dispatch_stmt) in method_dispatches {
                    let m_lit = serde_json::to_string(method.as_str()).unwrap();
                    body.push_str(&format!("case {m_lit}: {{\n  {dispatch_stmt}\n}} break;\n"));
                }
                body.push_str("}\n");
            } else {
                for (bi, (method, dispatch_stmt)) in method_dispatches.into_iter().enumerate() {
                    let method_cond = if method == HttpMethod::Get {
                        "__ak_em === \"GET\"".to_string()
                    } else {
                        format!("__ak_m === \"{}\"", method.as_str())
                    };
                    let kw = if bi == 0 { "if" } else { "else if" };
                    body.push_str(&format!("{kw} ({method_cond}) {{\n  {dispatch_stmt}\n}}\n"));
                }
            }
            continue;
        }

        let route = &app.routes[idx];
        let h = &route.handlers[0];
        let method_cond = match route.method {
            HttpMethod::All => "true".to_string(),
            HttpMethod::Get => "__ak_em === \"GET\"".to_string(),
            m => format!("__ak_m === \"{}\"", m.as_str()),
        };
        let is_head_eligible = matches!(route.method, HttpMethod::Get | HttpMethod::All);
        let ret = emit_handler_return(h, is_head_eligible);

        if route.path.is_static {
            let path_lit = serde_json::to_string(&route.path.raw).unwrap();
            body.push_str(&format!(
                "if ({method_cond} && __ak_p === {path_lit}) {{\n  try {{ {ret} }} catch (__ak_e) {{ const __ak_er = {}(__ak_e); return __ak_isHead ? {}(__ak_er) : __ak_er; }}\n}}\n",
                rt.on_error, rt.head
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
                // R10-12d: Use hoisted RegExp for custom-regex/wildcard/optional routes (e.g. /files/:rest{.+})!
                let (re_src, param_names) = build_route_regex(&route.path);
                let re_lit = serde_json::to_string(&re_src).unwrap();
                let re_var = format!("{fn_name}_re{idx}");
                hoisted_decls.push(format!("const {re_var} = new RegExp({re_lit});"));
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
                body.push_str(&format!(
                    "if ({method_cond}) {{\n  const {m_var} = {re_var}.exec(__ak_p);\n  if ({m_var}) {{\n    {param_binds}try {{ {ret} }} catch (__ak_e) {{ const __ak_er = {}(__ak_e); return __ak_isHead ? {}(__ak_er) : __ak_er; }}\n  }}\n}}\n",
                    rt.on_error, rt.head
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

                body.push_str(&format!(
                    "if (__ak_p.charCodeAt(0) === 47) {{\n  const {parts_var} = __ak_p.slice(1).split(\"/\");\n  if ({parts_var}.length === {seg_count} && {}) {{\n    {param_binds}try {{ {ret} }} catch (__ak_e) {{ const __ak_er = {}(__ak_e); return __ak_isHead ? {}(__ak_er) : __ak_er; }}\n  }}\n}}\n",
                    conds.join(" && "),
                    rt.on_error,
                    rt.head
                ));
            }
        }
        idx += 1;
    }

    body.push_str(&format!(
        "return __ak_isHead ? {}({}()) : {}();\n",
        rt.head, rt.not_found, rt.not_found
    ));

    let fetch_fn_decl = format!("function {fn_name}(__ak_req, __ak_env, __ak_ctx) {{\n{body}}}");
    let runtime_decls = emit_inline_runtime(rt, &used, target);
    EmitHonoResult {
        fetch_fn_decl,
        runtime_decls,
        hoisted_decls,
        used_runtime: used,
    }
}
