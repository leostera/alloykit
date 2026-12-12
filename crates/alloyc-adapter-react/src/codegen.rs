//! JS code generation for React 18/19 fast-path elements, hoisted constants, and AOT SSR HTML.

use crate::ir::{
    escape_html, format_static_attr, FastPathJsxSite, FastPathKeyIr, FastPathRefIr,
    ReactRuntimeFeature, ReactRuntimeRefs, ReactVersion, SsrAttrIr, SsrHelperFnIr, SsrMode,
    SsrNodeIr, StyleEntryIr, StyleValueIr,
};
use alloyc_codegen_js::js_string_literal;
use std::collections::BTreeSet;

const UNITLESS_CSS_PROPS_JS: &str = r#"["animationIterationCount","aspectRatio","borderImageOutset","borderImageSlice","borderImageWidth","boxFlex","boxFlexGroup","boxOrdinalGroup","columnCount","columns","flex","flexGrow","flexPositive","flexShrink","flexNegative","flexOrder","gridArea","gridRow","gridRowEnd","gridRowSpan","gridRowStart","gridColumn","gridColumnEnd","gridColumnSpan","gridColumnStart","fontWeight","lineClamp","lineHeight","opacity","order","orphans","scale","tabSize","widows","zIndex","zoom","fillOpacity","floodOpacity","stopOpacity","strokeDasharray","strokeDashoffset","strokeMiterlimit","strokeOpacity","strokeWidth"]"#;

/// Emit only the minimal inline React/SSR runtime helpers actually referenced by compiled sites.
pub fn emit_react_runtime(
    refs: &ReactRuntimeRefs,
    version: ReactVersion,
    jsx_probe_callee: Option<&str>,
    used: &BTreeSet<ReactRuntimeFeature>,
) -> String {
    if used.is_empty() {
        return String::new();
    }

    let mut effective = used.clone();
    if effective.contains(&ReactRuntimeFeature::AttrHelper)
        || effective.contains(&ReactRuntimeFeature::StyleHelper)
        || effective.contains(&ReactRuntimeFeature::ChildStatic)
        || effective.contains(&ReactRuntimeFeature::ChildHydrate)
    {
        effective.insert(ReactRuntimeFeature::EscapeHtml);
    }

    let mut parts: Vec<String> = Vec::new();
    if effective.contains(&ReactRuntimeFeature::ElementSymbol) {
        parts.push(emit_element_symbol_decl(refs, version, jsx_probe_callee));
    }
    if effective.contains(&ReactRuntimeFeature::EscapeHtml) {
        parts.push(emit_escape_html_fn(refs));
    }
    if effective.contains(&ReactRuntimeFeature::AttrHelper) {
        parts.push(emit_attr_helper_fn(refs));
    }
    if effective.contains(&ReactRuntimeFeature::StyleHelper) {
        parts.push(emit_style_helper_fn(refs));
    }
    if effective.contains(&ReactRuntimeFeature::ChildStatic) {
        parts.push(emit_child_static_fn(refs));
    }
    if effective.contains(&ReactRuntimeFeature::ChildHydrate) {
        parts.push(emit_child_hydrate_fn(refs));
    }
    parts.join("\n")
}

fn emit_element_symbol_decl(
    refs: &ReactRuntimeRefs,
    version: ReactVersion,
    jsx_probe_callee: Option<&str>,
) -> String {
    match version {
        ReactVersion::React19 => format!(
            "const {} = /* @__PURE__ */ Symbol.for(\"react.transitional.element\");",
            refs.el_sym
        ),
        ReactVersion::React18 => format!(
            "const {} = /* @__PURE__ */ Symbol.for(\"react.element\");",
            refs.el_sym
        ),
        ReactVersion::Unknown => {
            let probe = jsx_probe_callee.unwrap_or("jsx");
            format!(
                "const {} = /* @__PURE__ */ ({probe})(\"i\", {{}}).$$typeof;",
                refs.el_sym
            )
        }
    }
}

fn emit_escape_html_fn(refs: &ReactRuntimeRefs) -> String {
    format!(
        "function {esc}(v){{const s=\"\"+v;let i=0,l=s.length,o=\"\",a=0;for(;i<l;i++){{const c=s.charCodeAt(i);let e;if(c===38)e=\"&amp;\";else if(c===60)e=\"&lt;\";else if(c===62)e=\"&gt;\";else if(c===34)e=\"&quot;\";else if(c===39)e=\"&#x27;\";else continue;if(a!==i)o+=s.slice(a,i);o+=e;a=i+1}}return a===0?s:a!==l?o+s.slice(a):o}}",
        esc = refs.esc,
    )
}

fn emit_attr_helper_fn(refs: &ReactRuntimeRefs) -> String {
    format!(
        "function {attr}(n,v,k){{if(v==null||typeof v===\"function\"||typeof v===\"symbol\")return\"\";if(k===1)return v?\" \"+n+\"=\\\"\\\"\":\"\";if(k===2)return v===true?\" \"+n+\"=\\\"\\\"\":v===false?\"\":\" \"+n+\"=\\\"\"+{esc}(v)+\"\\\"\";if(k===3)return\" \"+n+\"=\\\"\"+{esc}(v)+\"\\\"\";return typeof v===\"boolean\"?\"\":\" \"+n+\"=\\\"\"+{esc}(v)+\"\\\"\"}}",
        attr = refs.attr,
        esc = refs.esc,
    )
}

fn emit_style_helper_fn(refs: &ReactRuntimeRefs) -> String {
    format!(
        "const {p}_ul=new Set({ul});function {style}(o){{if(!o||typeof o!==\"object\")return\"\";let r=\"\";for(const k in o){{if(!Object.prototype.hasOwnProperty.call(o,k))continue;const v=o[k];if(v==null||typeof v===\"boolean\"||v===\"\")continue;const ic=k.startsWith(\"--\");let n=ic?k:k.replace(/[A-Z]/g,m=>\"-\"+m.toLowerCase());if(!ic&&n.startsWith(\"ms-\"))n=\"-\"+n;let sv;if(typeof v===\"number\"){{const b=ic?\"\":k.replace(/^(?:Webkit|ms|Moz|O)([A-Z])/,(_,c)=>c.toLowerCase());sv=v===0||ic||{p}_ul.has(k)||{p}_ul.has(b)?\"\"+v:v+\"px\"}}else sv=(\"\"+v).trim();if(r)r+=\";\";r+=n+\":\"+sv}}return r?\" style=\\\"\"+{esc}(r)+\"\\\"\":\"\"}}",
        p = refs.prefix,
        ul = UNITLESS_CSS_PROPS_JS,
        style = refs.style,
        esc = refs.esc,
    )
}

fn emit_child_static_fn(refs: &ReactRuntimeRefs) -> String {
    format!(
        "function {cs}(v){{if(v==null||typeof v===\"boolean\")return\"\";if(typeof v===\"string\")return {esc}(v);if(typeof v===\"number\"||typeof v===\"bigint\")return\"\"+v;if(Array.isArray(v)){{let o=\"\";for(let i=0;i<v.length;i++)o+={cs}(v[i]);return o}}return {esc}(v)}}",
        cs = refs.child_static,
        esc = refs.esc,
    )
}

fn emit_child_hydrate_fn(refs: &ReactRuntimeRefs) -> String {
    format!(
        "function {ch}(v,st){{if(v==null||typeof v===\"boolean\")return\"\";if(typeof v===\"string\"){{const p=st.t?\"<!-- -->\":\"\";st.t=1;return p+{esc}(v)}}if(typeof v===\"number\"||typeof v===\"bigint\"){{const p=st.t?\"<!-- -->\":\"\";st.t=1;return p+v}}if(Array.isArray(v)){{let o=\"\";for(let i=0;i<v.length;i++)o+={ch}(v[i],st);return o}}const p=st.t?\"<!-- -->\":\"\";st.t=1;return p+{esc}(v)}}",
        ch = refs.child_hydrate,
        esc = refs.esc,
    )
}

/// Emit the prefix boundary edit for a fast-path lowered `jsx("tag", props, key?)` call.
pub fn emit_fast_path_prefix(site: &FastPathJsxSite, refs: &ReactRuntimeRefs) -> String {
    let key_js = emit_fast_path_key(&site.key);
    let ref_js = emit_fast_path_ref(&site.ref_val);
    format!(
        "({{$$typeof:{},type:{},key:{key_js},ref:{ref_js},props:",
        refs.el_sym,
        js_string_literal(&site.tag),
    )
}

/// Emit the suffix boundary edit for a fast-path lowered `jsx("tag", props, key?)` call.
pub fn emit_fast_path_suffix(site: &FastPathJsxSite) -> &'static str {
    match site.version {
        ReactVersion::React18 => ",_owner:null})",
        ReactVersion::React19 | ReactVersion::Unknown => "})",
    }
}

/// Emit a complete monomorphic inline React element literal for a hoisted static VNode.
pub fn emit_monomorphic_element(
    tag: &str,
    key: &FastPathKeyIr,
    props_js: &str,
    version: ReactVersion,
    refs: &ReactRuntimeRefs,
) -> String {
    let key_js = emit_fast_path_key(key);
    let owner = match version {
        ReactVersion::React18 => ",_owner:null",
        ReactVersion::React19 | ReactVersion::Unknown => "",
    };
    format!(
        "{{$$typeof:{},type:{},key:{key_js},ref:null,props:{props_js}{owner}}}",
        refs.el_sym,
        js_string_literal(tag),
    )
}

fn emit_fast_path_key(key: &FastPathKeyIr) -> String {
    match key {
        FastPathKeyIr::Null => "null".to_string(),
        FastPathKeyIr::StaticStr(s) => js_string_literal(s),
        FastPathKeyIr::DynamicIdent(id) => format!("({id}!==void 0?\"\"+{id}:null)"),
        FastPathKeyIr::DynamicExpr(expr) => {
            format!("((__k=>__k!==void 0?\"\"+__k:null)({expr}))")
        }
    }
}

fn emit_fast_path_ref(ref_val: &FastPathRefIr) -> String {
    match ref_val {
        FastPathRefIr::Null => "null".to_string(),
        FastPathRefIr::React19SimpleIdent(id) => format!("({id}!==void 0?{id}:null)"),
    }
}

/// Result of lowering an SSR node or helper function to JS.
#[derive(Debug, Clone)]
pub struct EmittedSsr {
    pub code: String,
    pub used_runtime: BTreeSet<ReactRuntimeFeature>,
}

/// Lower a compiled SSR call site root into a zero-VDOM JS string expression.
pub fn emit_ssr_root(node: &SsrNodeIr, mode: SsrMode, refs: &ReactRuntimeRefs) -> EmittedSsr {
    let mut emitter = SsrEmitter {
        mode,
        refs,
        used: BTreeSet::new(),
        tmp_counter: 0,
    };
    let code = emitter.emit_top_node(node);
    EmittedSsr {
        code,
        used_runtime: emitter.used,
    }
}

/// Lower a compiled module-scope SSR helper function declaration.
pub fn emit_ssr_helper_fn(helper: &SsrHelperFnIr, refs: &ReactRuntimeRefs) -> EmittedSsr {
    let mut emitter = SsrEmitter {
        mode: helper.mode,
        refs,
        used: BTreeSet::new(),
        tmp_counter: 0,
    };
    let body_expr = emitter.emit_top_node(&helper.body);
    let fn_name = refs.ssr_helper_name(helper.id);
    let params = helper.params_js.join(",");
    let preamble = helper.preamble_stmts.join("");
    let code = format!("function {fn_name}({params}){{{preamble}return {body_expr};}}");
    EmittedSsr {
        code,
        used_runtime: emitter.used,
    }
}

enum HtmlPart {
    Static(String),
    Dynamic(String),
}

struct HtmlBuf {
    parts: Vec<HtmlPart>,
}

impl HtmlBuf {
    fn new() -> Self {
        Self { parts: Vec::new() }
    }

    fn push_static(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(HtmlPart::Static(prev)) = self.parts.last_mut() {
            prev.push_str(text);
        } else {
            self.parts.push(HtmlPart::Static(text.to_string()));
        }
    }

    fn push_dynamic(&mut self, expr: String) {
        if expr.is_empty() || expr == "\"\"" {
            return;
        }
        self.parts.push(HtmlPart::Dynamic(expr));
    }

    fn finish(self) -> String {
        if self.parts.is_empty() {
            return "\"\"".to_string();
        }
        if self.parts.len() == 1 {
            return match self.parts.into_iter().next() {
                Some(HtmlPart::Static(s)) => js_string_literal(&s),
                Some(HtmlPart::Dynamic(e)) => e,
                None => "\"\"".to_string(),
            };
        }
        let mut out = String::new();
        for (i, part) in self.parts.into_iter().enumerate() {
            if i > 0 {
                out.push('+');
            }
            match part {
                HtmlPart::Static(s) => out.push_str(&js_string_literal(&s)),
                HtmlPart::Dynamic(e) => {
                    if needs_concat_parens(&e) {
                        out.push('(');
                        out.push_str(&e);
                        out.push(')');
                    } else {
                        out.push_str(&e);
                    }
                }
            }
        }
        out
    }
}

fn needs_concat_parens(expr: &str) -> bool {
    let trimmed = expr.trim();
    if trimmed.starts_with('(') && trimmed.ends_with(')') {
        return false;
    }
    trimmed.contains('?')
        || trimmed.contains("&&")
        || trimmed.contains("||")
        || trimmed.contains("??")
        || trimmed.contains(',')
        || trimmed.contains('=')
}

struct SsrEmitter<'a> {
    mode: SsrMode,
    refs: &'a ReactRuntimeRefs,
    used: BTreeSet<ReactRuntimeFeature>,
    tmp_counter: usize,
}

impl<'a> SsrEmitter<'a> {
    fn next_tmp(&mut self, base: &str) -> String {
        let id = self.tmp_counter;
        self.tmp_counter += 1;
        format!("{}_{base}{id}", self.refs.prefix)
    }

    fn emit_top_node(&mut self, node: &SsrNodeIr) -> String {
        let flat = flatten_node_list(std::slice::from_ref(node));
        self.emit_sibling_slice(&flat)
    }

    fn emit_sibling_slice(&mut self, nodes: &[&SsrNodeIr]) -> String {
        if nodes.is_empty() {
            return "\"\"".to_string();
        }
        if self.mode == SsrMode::RenderToString && needs_dynamic_hydrate_state(nodes) {
            return self.emit_hydrated_sequence(nodes);
        }
        let mut buf = HtmlBuf::new();
        let mut prev_was_text = false;
        for &node in nodes {
            self.emit_static_tracked_node(node, &mut buf, &mut prev_was_text);
        }
        buf.finish()
    }

    fn emit_hydrated_sequence(&mut self, nodes: &[&SsrNodeIr]) -> String {
        let st = self.next_tmp("st");
        let mut buf = HtmlBuf::new();
        for &node in nodes {
            self.emit_stateful_node(node, &st, &mut buf);
        }
        let expr = buf.finish();
        format!("(()=>{{const {st}={{t:0}};return {expr};}})()")
    }

    fn emit_stateful_node(&mut self, node: &SsrNodeIr, st: &str, buf: &mut HtmlBuf) {
        match node {
            SsrNodeIr::Empty => {}
            SsrNodeIr::StaticText(text) => {
                let escaped = escape_html(text);
                let esc_lit = js_string_literal(&escaped);
                let sep_lit = js_string_literal(&format!("<!-- -->{escaped}"));
                buf.push_dynamic(format!("({st}.t?({st}.t=1,{sep_lit}):({st}.t=1,{esc_lit}))"));
            }
            SsrNodeIr::RawHtml(raw) => {
                buf.push_dynamic(format!("({st}.t=0,{})", js_string_literal(raw)));
            }
            SsrNodeIr::DynamicRawHtml(expr) => {
                let t = self.next_tmp("h");
                buf.push_dynamic(format!(
                    "({st}.t=0,((({t})=>({t}!=null?\"\"+{t}:\"\"))({expr})))"
                ));
            }
            SsrNodeIr::DynamicText {
                expr_js,
                definitely_text,
            } => {
                if *definitely_text {
                    self.used.insert(ReactRuntimeFeature::EscapeHtml);
                    buf.push_dynamic(format!(
                        "(({st}.t?\"<!-- -->\":\"\")+({st}.t=1,{}({expr_js})))",
                        self.refs.esc
                    ));
                } else {
                    self.used.insert(ReactRuntimeFeature::ChildHydrate);
                    buf.push_dynamic(format!("{}({expr_js},{st})", self.refs.child_hydrate));
                }
            }
            SsrNodeIr::Element {
                tag,
                is_void,
                attrs,
                children,
            } => {
                let elem_js = self.emit_element_expr(tag, *is_void, attrs, children);
                buf.push_dynamic(format!("({st}.t=0,{elem_js})"));
            }
            SsrNodeIr::Fragment(children) => {
                for ch in children {
                    self.emit_stateful_node(ch, st, buf);
                }
            }
            SsrNodeIr::Conditional {
                test_js,
                consequent,
                alternate,
            } => {
                let mut c_buf = HtmlBuf::new();
                self.emit_stateful_node(consequent, st, &mut c_buf);
                let mut a_buf = HtmlBuf::new();
                self.emit_stateful_node(alternate, st, &mut a_buf);
                buf.push_dynamic(format!("(({test_js})?{}:{})", c_buf.finish(), a_buf.finish()));
            }
            SsrNodeIr::LogicalAnd { left_js, right } => {
                let tmp = self.next_tmp("l");
                let mut r_buf = HtmlBuf::new();
                self.emit_stateful_node(right, st, &mut r_buf);
                self.used.insert(ReactRuntimeFeature::ChildHydrate);
                buf.push_dynamic(format!(
                    "(({tmp})=>({tmp}?{}:{}({tmp},{st})))({left_js})",
                    r_buf.finish(),
                    self.refs.child_hydrate
                ));
            }
            SsrNodeIr::MapList {
                iterable_js,
                item_param,
                index_param,
                body,
            } => {
                let mut b_buf = HtmlBuf::new();
                self.emit_stateful_node(body, st, &mut b_buf);
                let body_js = b_buf.finish();
                let loop_js = self.emit_map_loop(iterable_js, item_param, index_param.as_deref(), &body_js);
                buf.push_dynamic(loop_js);
            }
            SsrNodeIr::HelperCall { helper_id, args_js } => {
                let fn_name = self.refs.ssr_helper_name(*helper_id);
                buf.push_dynamic(format!("({st}.t=0,{fn_name}({}))", args_js.join(",")));
            }
        }
    }

    fn emit_static_tracked_node(
        &mut self,
        node: &SsrNodeIr,
        buf: &mut HtmlBuf,
        prev_was_text: &mut bool,
    ) {
        match node {
            SsrNodeIr::Empty => {}
            SsrNodeIr::StaticText(text) => {
                if self.mode == SsrMode::RenderToString && *prev_was_text {
                    buf.push_static("<!-- -->");
                }
                buf.push_static(&escape_html(text));
                *prev_was_text = true;
            }
            SsrNodeIr::RawHtml(raw) => {
                buf.push_static(raw);
                *prev_was_text = false;
            }
            SsrNodeIr::DynamicRawHtml(expr) => {
                let t = self.next_tmp("h");
                buf.push_dynamic(format!("((({t})=>({t}!=null?\"\"+{t}:\"\"))({expr}))"));
                *prev_was_text = false;
            }
            SsrNodeIr::DynamicText {
                expr_js,
                definitely_text,
            } => {
                if *definitely_text {
                    if self.mode == SsrMode::RenderToString && *prev_was_text {
                        buf.push_static("<!-- -->");
                    }
                    self.used.insert(ReactRuntimeFeature::EscapeHtml);
                    buf.push_dynamic(format!("{}({expr_js})", self.refs.esc));
                    *prev_was_text = true;
                } else if self.mode == SsrMode::RenderToString {
                    self.used.insert(ReactRuntimeFeature::ChildHydrate);
                    buf.push_dynamic(format!("{}({expr_js},{{t:0}})", self.refs.child_hydrate));
                    *prev_was_text = false;
                } else {
                    self.used.insert(ReactRuntimeFeature::ChildStatic);
                    buf.push_dynamic(format!("{}({expr_js})", self.refs.child_static));
                    *prev_was_text = false;
                }
            }
            SsrNodeIr::Element {
                tag,
                is_void,
                attrs,
                children,
            } => {
                self.emit_element_into(tag, *is_void, attrs, children, buf);
                *prev_was_text = false;
            }
            SsrNodeIr::Fragment(children) => {
                for ch in children {
                    self.emit_static_tracked_node(ch, buf, prev_was_text);
                }
            }
            SsrNodeIr::Conditional {
                test_js,
                consequent,
                alternate,
            } => {
                let c_js = self.emit_top_node(consequent);
                let a_js = self.emit_top_node(alternate);
                buf.push_dynamic(format!("(({test_js})?{c_js}:{a_js})"));
                *prev_was_text = false;
            }
            SsrNodeIr::LogicalAnd { left_js, right } => {
                let tmp = self.next_tmp("l");
                let r_js = self.emit_top_node(right);
                self.used.insert(ReactRuntimeFeature::ChildStatic);
                buf.push_dynamic(format!(
                    "(({tmp})=>({tmp}?{r_js}:{}({tmp})))({left_js})",
                    self.refs.child_static
                ));
                *prev_was_text = false;
            }
            SsrNodeIr::MapList {
                iterable_js,
                item_param,
                index_param,
                body,
            } => {
                let body_js = self.emit_top_node(body);
                let loop_js =
                    self.emit_map_loop(iterable_js, item_param, index_param.as_deref(), &body_js);
                buf.push_dynamic(loop_js);
                *prev_was_text = false;
            }
            SsrNodeIr::HelperCall { helper_id, args_js } => {
                let fn_name = self.refs.ssr_helper_name(*helper_id);
                buf.push_dynamic(format!("{fn_name}({})", args_js.join(",")));
                *prev_was_text = false;
            }
        }
    }

    fn emit_map_loop(
        &mut self,
        iterable_js: &str,
        item_param: &str,
        index_param: Option<&str>,
        body_js: &str,
    ) -> String {
        let arr = self.next_tmp("a");
        let out = self.next_tmp("o");
        let idx = self.next_tmp("i");
        let cb_params = match index_param {
            Some(ip) => format!("{item_param},{ip}"),
            None => item_param.to_string(),
        };
        let idx_bind = match index_param {
            Some(ip) => format!("const {ip}={idx};"),
            None => String::new(),
        };
        format!(
            "(({arr})=>{{if(!Array.isArray({arr}))return {arr}.map(({cb_params})=>{body_js}).join(\"\");let {out}=\"\";for(let {idx}=0;{idx}<{arr}.length;{idx}++){{if(!({idx} in {arr}))continue;const {item_param}={arr}[{idx}];{idx_bind}{out}+={body_js}}}return {out}}})({iterable_js})"
        )
    }

    fn emit_element_expr(
        &mut self,
        tag: &str,
        is_void: bool,
        attrs: &[SsrAttrIr],
        children: &[SsrNodeIr],
    ) -> String {
        let mut buf = HtmlBuf::new();
        self.emit_element_into(tag, is_void, attrs, children, &mut buf);
        buf.finish()
    }

    fn emit_element_into(
        &mut self,
        tag: &str,
        is_void: bool,
        attrs: &[SsrAttrIr],
        children: &[SsrNodeIr],
        buf: &mut HtmlBuf,
    ) {
        buf.push_static("<");
        buf.push_static(tag);
        for attr in attrs {
            self.emit_attr_into(attr, buf);
        }
        if is_void {
            buf.push_static("/>");
            return;
        }
        buf.push_static(">");
        let flat = flatten_node_list(children);
        if self.mode == SsrMode::RenderToString && needs_dynamic_hydrate_state(&flat) {
            let hydrated = self.emit_hydrated_sequence(&flat);
            buf.push_dynamic(hydrated);
        } else {
            let mut prev_text = false;
            for &ch in &flat {
                self.emit_static_tracked_node(ch, buf, &mut prev_text);
            }
        }
        buf.push_static("</");
        buf.push_static(tag);
        buf.push_static(">");
    }

    fn emit_attr_into(&mut self, attr: &SsrAttrIr, buf: &mut HtmlBuf) {
        match attr {
            SsrAttrIr::Static {
                html_name,
                kind,
                value,
            } => {
                let formatted = format_static_attr(html_name, *kind, value);
                buf.push_static(&formatted);
            }
            SsrAttrIr::Dynamic {
                html_name,
                kind,
                expr_js,
            } => {
                self.used.insert(ReactRuntimeFeature::AttrHelper);
                buf.push_dynamic(format!(
                    "{}({},{expr_js},{})",
                    self.refs.attr,
                    js_string_literal(html_name),
                    kind.runtime_tag()
                ));
            }
            SsrAttrIr::StyleStatic(css) => {
                if !css.is_empty() {
                    buf.push_static(" style=\"");
                    buf.push_static(&escape_html(css));
                    buf.push_static("\"");
                }
            }
            SsrAttrIr::StyleDynamic(entries) => {
                let expr = self.emit_dynamic_style_entries(entries);
                buf.push_dynamic(expr);
            }
            SsrAttrIr::StyleExpr(expr_js) => {
                self.used.insert(ReactRuntimeFeature::StyleHelper);
                buf.push_dynamic(format!("{}({expr_js})", self.refs.style));
            }
        }
    }

    fn emit_dynamic_style_entries(&mut self, entries: &[StyleEntryIr]) -> String {
        self.used.insert(ReactRuntimeFeature::EscapeHtml);
        let out = self.next_tmp("s");
        let mut stmts = format!("let {out}=\"\";");
        for entry in entries {
            let css_name_lit = js_string_literal(&entry.css_name);
            match &entry.value {
                StyleValueIr::Static(v) => {
                    let pair = js_string_literal(&format!("{}:{v}", entry.css_name));
                    stmts.push_str(&format!("if({out}){out}+=\";\";{out}+={pair};"));
                }
                StyleValueIr::Dynamic {
                    expr_js,
                    unitless,
                    is_custom_prop,
                } => {
                    let v = self.next_tmp("v");
                    let num_branch = if *unitless || *is_custom_prop {
                        format!("\"\"+{v}")
                    } else {
                        format!("{v}===0?\"0\":{v}+\"px\"")
                    };
                    stmts.push_str(&format!(
                        "{{const {v}={expr_js};if({v}!=null&&typeof {v}!==\"boolean\"&&{v}!==\"\"){{if({out}){out}+=\";\";{out}+={css_name_lit}+\":\"+(typeof {v}===\"number\"?({num_branch}):(\"\"+{v}).trim())}}}}"
                    ));
                }
            }
        }
        format!(
            "(()=>{{{stmts}return {out}?\" style=\\\"\"+{}({out})+\"\\\"\":\"\"}})()",
            self.refs.esc
        )
    }
}

fn flatten_node_list(nodes: &[SsrNodeIr]) -> Vec<&SsrNodeIr> {
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        match n {
            SsrNodeIr::Empty => {}
            SsrNodeIr::Fragment(inner) => out.extend(flatten_node_list(inner)),
            other => out.push(other),
        }
    }
    out
}

/// Determine whether a sibling sequence in `renderToString` requires runtime `prev_was_text` tracking.
fn needs_dynamic_hydrate_state(nodes: &[&SsrNodeIr]) -> bool {
    if nodes.iter().any(|n| map_list_can_produce_text(n)) {
        return true;
    }
    if nodes.len() <= 1 {
        return false;
    }
    let has_ambiguous = nodes.iter().any(|n| is_ambiguous_text_node(n));
    if !has_ambiguous {
        return false;
    }
    let mut text_capable_count = 0usize;
    for &n in nodes {
        if can_produce_text(n) {
            text_capable_count += 1;
        }
    }
    text_capable_count >= 2
}

fn map_list_can_produce_text(node: &SsrNodeIr) -> bool {
    match node {
        SsrNodeIr::MapList { body, .. } => can_produce_text(body),
        SsrNodeIr::Conditional {
            consequent,
            alternate,
            ..
        } => map_list_can_produce_text(consequent) || map_list_can_produce_text(alternate),
        SsrNodeIr::LogicalAnd { right, .. } => map_list_can_produce_text(right),
        SsrNodeIr::Fragment(children) => children.iter().any(map_list_can_produce_text),
        SsrNodeIr::Empty
        | SsrNodeIr::StaticText(_)
        | SsrNodeIr::RawHtml(_)
        | SsrNodeIr::DynamicRawHtml(_)
        | SsrNodeIr::DynamicText { .. }
        | SsrNodeIr::Element { .. }
        | SsrNodeIr::HelperCall { .. } => false,
    }
}

fn is_ambiguous_text_node(node: &SsrNodeIr) -> bool {
    match node {
        SsrNodeIr::DynamicText {
            definitely_text: false,
            ..
        }
        | SsrNodeIr::Conditional { .. }
        | SsrNodeIr::LogicalAnd { .. }
        | SsrNodeIr::MapList { .. } => true,
        SsrNodeIr::Empty
        | SsrNodeIr::StaticText(_)
        | SsrNodeIr::RawHtml(_)
        | SsrNodeIr::DynamicRawHtml(_)
        | SsrNodeIr::DynamicText {
            definitely_text: true,
            ..
        }
        | SsrNodeIr::Element { .. }
        | SsrNodeIr::Fragment(_)
        | SsrNodeIr::HelperCall { .. } => false,
    }
}

pub(crate) fn can_produce_text(node: &SsrNodeIr) -> bool {
    match node {
        SsrNodeIr::StaticText(_) | SsrNodeIr::DynamicText { .. } | SsrNodeIr::LogicalAnd { .. } => {
            true
        }
        SsrNodeIr::Conditional {
            consequent,
            alternate,
            ..
        } => can_produce_text(consequent) || can_produce_text(alternate),
        SsrNodeIr::MapList { body, .. } => can_produce_text(body),
        SsrNodeIr::Fragment(children) => children.iter().any(can_produce_text),
        SsrNodeIr::Empty
        | SsrNodeIr::RawHtml(_)
        | SsrNodeIr::DynamicRawHtml(_)
        | SsrNodeIr::Element { .. }
        | SsrNodeIr::HelperCall { .. } => false,
    }
}
