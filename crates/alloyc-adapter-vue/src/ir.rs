//! Pure Vue 3 intermediate representation (IR) and compile-time partial evaluators
//! for `alloyc-adapter-vue`.
//!
//! All HTML escaping, CSS hyphenation, `parseStringStyle`, `stringifyStyle`,
//! `normalizeClass`, `normalizeStyle`, and `ssrRenderAttrs` logic here matches
//! `@vue/shared` and `@vue/server-renderer` semantics verbatim.

use thiserror::Error;

/// Byte span `(start, end)` in UTF-8 JS source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    #[inline]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    #[inline]
    pub const fn as_tuple(self) -> (usize, usize) {
        (self.start, self.end)
    }
}

/// Typed fallback error describing why a Vue 3 construct conservatively falls back
/// to the runtime implementation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VueFallbackError {
    #[error("dynamic directive (`withDirectives` / `resolveDirective`) prevents static compilation")]
    DynamicDirective,
    #[error("slot expression (`renderSlot` / `ssrRenderSlot` / slots object) prevents static compilation")]
    Slots,
    #[error("`v-model` binding prevents static compilation")]
    VModel,
    #[error("built-in structural component `{name}` prevents static compilation")]
    BuiltinComponent { name: String },
    #[error("Vue runtime binding `{name}` is shadowed in local scope")]
    ShadowedBinding { name: String },
    #[error("dynamic props spread or computed key prevents static compilation")]
    DynamicPropsSpread,
    #[error("dynamic patch flag ({flag}) prevents static hoisting")]
    DynamicPatchFlag { flag: i64 },
    #[error("dynamic argument to `normalizeClass` cannot be statically evaluated")]
    DynamicNormalizeClass,
    #[error("dynamic argument to `normalizeStyle` cannot be statically evaluated")]
    DynamicNormalizeStyle,
    #[error("dynamic argument to `ssrRenderAttrs` cannot be statically evaluated")]
    DynamicSsrAttrs,
    #[error("SSR component cannot be compiled to static HTML: {reason}")]
    DynamicSsrComponent { reason: String },
    #[error("non-static VNode construct prevents hoisting: {reason}")]
    UnsupportedVNode { reason: String },
}

impl VueFallbackError {
    /// Stable machine-readable diagnostic code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::DynamicDirective => "vue.directive.fallback",
            Self::Slots => "vue.slot.fallback",
            Self::VModel => "vue.v_model.fallback",
            Self::BuiltinComponent { .. } => "vue.builtin_component.fallback",
            Self::ShadowedBinding { .. } => "vue.shadowed_binding.fallback",
            Self::DynamicPropsSpread => "vue.dynamic_props.fallback",
            Self::DynamicPatchFlag { .. } => "vue.dynamic_patch_flag.fallback",
            Self::DynamicNormalizeClass => "vue.normalize_class.fallback",
            Self::DynamicNormalizeStyle => "vue.normalize_style.fallback",
            Self::DynamicSsrAttrs => "vue.ssr_attrs.fallback",
            Self::DynamicSsrComponent { .. } => "vue.ssr_component.fallback",
            Self::UnsupportedVNode { .. } => "vue.vnode.fallback",
        }
    }
}

/// Typed codegen error for `alloyc-adapter-vue`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VueCodegenError {
    #[error("failed to serialize JS literal: {detail}")]
    LiteralSerialize { detail: String },
}

/// Vue 3 runtime symbol kinds detected via ESM imports, SourceMap V3 provenance,
/// or structural AST fingerprinting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VueSymbolKind {
    // @vue/runtime-core / vue VNode helpers
    CreateElementVNode,
    CreateVNode,
    CreateElementBlock,
    CreateBlock,
    OpenBlock,
    CreateStaticVNode,
    CreateTextVNode,
    CreateCommentVNode,
    CreateSsrApp,
    H,
    WithDirectives,
    ResolveDirective,
    ResolveComponent,
    RenderSlot,
    CreateSlots,
    MergeProps,
    NormalizeProps,
    GuardReactiveProps,
    CloneVNode,
    Teleport,
    Suspense,
    KeepAlive,
    Fragment,
    Transition,
    VModelDirective,
    // @vue/shared helpers
    ToDisplayString,
    NormalizeClass,
    NormalizeStyle,
    EscapeHtml,
    // @vue/server-renderer helpers
    SsrRenderAttrs,
    SsrInterpolate,
    SsrRenderClass,
    SsrRenderStyle,
    SsrRenderAttr,
    SsrRenderDynamicAttr,
    SsrRenderComponent,
    SsrRenderSlot,
    SsrRenderTeleport,
    SsrRenderSuspense,
    RenderToString,
}

impl VueSymbolKind {
    /// Map a canonical Vue 3 export name to its `VueSymbolKind`.
    pub fn from_export_name(name: &str) -> Option<Self> {
        match name {
            "createElementVNode" | "createBaseVNode" => Some(Self::CreateElementVNode),
            "createVNode" => Some(Self::CreateVNode),
            "createElementBlock" => Some(Self::CreateElementBlock),
            "createBlock" => Some(Self::CreateBlock),
            "openBlock" => Some(Self::OpenBlock),
            "createStaticVNode" => Some(Self::CreateStaticVNode),
            "createTextVNode" => Some(Self::CreateTextVNode),
            "createCommentVNode" => Some(Self::CreateCommentVNode),
            "createSSRApp" => Some(Self::CreateSsrApp),
            "h" => Some(Self::H),
            "withDirectives" => Some(Self::WithDirectives),
            "resolveDirective" => Some(Self::ResolveDirective),
            "resolveComponent" => Some(Self::ResolveComponent),
            "renderSlot" => Some(Self::RenderSlot),
            "createSlots" => Some(Self::CreateSlots),
            "mergeProps" => Some(Self::MergeProps),
            "normalizeProps" => Some(Self::NormalizeProps),
            "guardReactiveProps" => Some(Self::GuardReactiveProps),
            "cloneVNode" => Some(Self::CloneVNode),
            "Teleport" => Some(Self::Teleport),
            "Suspense" => Some(Self::Suspense),
            "KeepAlive" => Some(Self::KeepAlive),
            "Fragment" => Some(Self::Fragment),
            "Transition" | "TransitionGroup" => Some(Self::Transition),
            "vModelText" | "vModelCheckbox" | "vModelRadio" | "vModelSelect"
            | "vModelDynamic" => Some(Self::VModelDirective),
            "toDisplayString" => Some(Self::ToDisplayString),
            "normalizeClass" => Some(Self::NormalizeClass),
            "normalizeStyle" => Some(Self::NormalizeStyle),
            "escapeHtml" => Some(Self::EscapeHtml),
            "ssrRenderAttrs" => Some(Self::SsrRenderAttrs),
            "ssrInterpolate" => Some(Self::SsrInterpolate),
            "ssrRenderClass" => Some(Self::SsrRenderClass),
            "ssrRenderStyle" => Some(Self::SsrRenderStyle),
            "ssrRenderAttr" => Some(Self::SsrRenderAttr),
            "ssrRenderDynamicAttr" => Some(Self::SsrRenderDynamicAttr),
            "ssrRenderComponent" => Some(Self::SsrRenderComponent),
            "ssrRenderSlot" | "ssrRenderSlotInner" => Some(Self::SsrRenderSlot),
            "ssrRenderTeleport" => Some(Self::SsrRenderTeleport),
            "ssrRenderSuspense" => Some(Self::SsrRenderSuspense),
            "renderToString" => Some(Self::RenderToString),
            _ => None,
        }
    }

    pub fn is_server_renderer(self) -> bool {
        matches!(
            self,
            Self::SsrRenderAttrs
                | Self::SsrInterpolate
                | Self::SsrRenderClass
                | Self::SsrRenderStyle
                | Self::SsrRenderAttr
                | Self::SsrRenderDynamicAttr
                | Self::SsrRenderComponent
                | Self::SsrRenderSlot
                | Self::SsrRenderTeleport
                | Self::SsrRenderSuspense
                | Self::RenderToString
        )
    }

    pub fn is_builtin_structural_component(self) -> bool {
        matches!(
            self,
            Self::Teleport | Self::Suspense | Self::KeepAlive | Self::Transition
        )
    }

    pub fn builtin_name(self) -> Option<&'static str> {
        match self {
            Self::Teleport => Some("Teleport"),
            Self::Suspense => Some("Suspense"),
            Self::KeepAlive => Some("KeepAlive"),
            Self::Transition => Some("Transition"),
            _ => None,
        }
    }
}

/// Exact `@vue/shared` `escapeHtml` implementation (`"`, `&`, `'`, `<`, `>`).
pub fn escape_html(input: &str) -> String {
    let bytes = input.as_bytes();
    if !bytes
        .iter()
        .any(|&b| matches!(b, b'"' | b'&' | b'\'' | b'<' | b'>'))
    {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("&quot;"),
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Exact `@vue/shared` `hyphenate` (`str.replace(/\B([A-Z])/g, '-$1').toLowerCase()`).
pub fn hyphenate(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    let mut prev_is_word = false;
    for ch in input.chars() {
        let is_word = ch.is_ascii_alphanumeric() || ch == '_';
        if prev_is_word && ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
        prev_is_word = is_word;
    }
    out
}

/// Format an `f64` identically to JavaScript's `String(n)` for finite numbers.
pub fn js_number_to_string(n: f64) -> String {
    if n == 0.0 {
        return "0".to_string();
    }
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        return format!("{}", n as i64);
    }
    format!("{n}")
}

/// Emit a safely escaped double-quoted JS string literal (also escaping `</script` and U+2028/U+2029).
pub fn js_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Format an object property key for JS emission (unquoted identifier when valid, quoted otherwise).
pub fn js_object_key(key: &str) -> String {
    if is_simple_js_ident(key) {
        key.to_string()
    } else {
        js_string_literal(key)
    }
}

fn is_simple_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Exact `@vue/shared` `parseStringStyle`:
/// strips `/* ... */` comments, splits on `;(?![^(]*\))`, splits each item on first `:([^]+)`,
/// and inserts trimmed `(key, value)` preserving insertion order with overwrite-in-place.
pub fn parse_string_style(css_text: &str) -> Vec<(String, String)> {
    // 1. Strip /* ... */ comments
    let mut cleaned = String::with_capacity(css_text.len());
    let bytes = css_text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                break;
            }
        } else {
            let ch = css_text[i..].chars().next().unwrap_or('\0');
            cleaned.push(ch);
            i += ch.len_utf8();
        }
    }

    // 2. Split on `;(?![^(]*\))`
    let mut items: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let cbytes = cleaned.as_bytes();
    for idx in 0..cbytes.len() {
        if cbytes[idx] == b';' {
            // Check if `)` appears before `(` in `&cleaned[idx + 1..]`
            let mut inside_parens = false;
            for &b in &cbytes[idx + 1..] {
                if b == b')' {
                    inside_parens = true;
                    break;
                }
                if b == b'(' {
                    break;
                }
            }
            if !inside_parens {
                items.push(&cleaned[start..idx]);
                start = idx + 1;
            }
        }
    }
    if start <= cleaned.len() {
        items.push(&cleaned[start..]);
    }

    // 3. Parse `key: value` entries
    let mut entries: Vec<(String, String)> = Vec::new();
    for item in items {
        if item.is_empty() {
            continue;
        }
        let Some(colon) = item.find(':') else {
            continue;
        };
        if colon + 1 >= item.len() {
            // Matches Vue's `/:([^]+)/` requiring at least 1 char after `:`
            continue;
        }
        let k = item[..colon].trim().to_string();
        let v = item[colon + 1..].trim().to_string();
        if let Some(existing) = entries.iter_mut().find(|(ek, _)| *ek == k) {
            existing.1 = v;
        } else {
            entries.push((k, v));
        }
    }
    entries
}

/// Static CSS property value for `normalizeStyle` / `stringifyStyle`.
#[derive(Debug, Clone, PartialEq)]
pub enum StaticStyleVal {
    String(String),
    Number(f64),
    Array(Vec<StaticStyleScalar>),
    NullOrBool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StaticStyleScalar {
    String(String),
    Number(f64),
}

/// Exact `@vue/shared` `stringifyStyle` over normalized style entries.
pub fn stringify_style(entries: &[(String, StaticStyleVal)]) -> String {
    let mut ret = String::new();
    for (key, val) in entries {
        let normalized_key = if key.starts_with("--") {
            key.clone()
        } else {
            hyphenate(key)
        };
        match val {
            StaticStyleVal::String(s) => {
                ret.push_str(&normalized_key);
                ret.push(':');
                ret.push_str(s);
                ret.push(';');
            }
            StaticStyleVal::Number(n) => {
                ret.push_str(&normalized_key);
                ret.push(':');
                ret.push_str(&js_number_to_string(*n));
                ret.push(';');
            }
            StaticStyleVal::Array(arr) => {
                for item in arr {
                    ret.push_str(&normalized_key);
                    ret.push(':');
                    match item {
                        StaticStyleScalar::String(s) => ret.push_str(s),
                        StaticStyleScalar::Number(n) => ret.push_str(&js_number_to_string(*n)),
                    }
                    ret.push(';');
                }
            }
            StaticStyleVal::NullOrBool => {}
        }
    }
    ret
}

/// Exact `@vue/shared` `VOID_TAGS`.
pub fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// HTML tags safe as the ROOT of `createStaticVNode(html, count)` (parsed via `div.innerHTML`).
/// Excludes SVG/MathML, custom elements, `<script>`/`<style>`/`<template>`/`<textarea>`/`<title>`,
/// and table-interior tags (`tr`, `td`, `th`, `thead`, `tbody`, `tfoot`, `caption`, `col`, `colgroup`)
/// which HTML5 strips/foster-parents when parsed inside a `<div>`.
pub fn is_safe_static_vnode_root_tag(tag: &str) -> bool {
    matches!(
        tag,
        "div"
            | "span"
            | "p"
            | "a"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "footer"
            | "nav"
            | "main"
            | "section"
            | "article"
            | "aside"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "figure"
            | "figcaption"
            | "blockquote"
            | "pre"
            | "code"
            | "hr"
            | "br"
            | "img"
            | "picture"
            | "strong"
            | "em"
            | "b"
            | "i"
            | "u"
            | "s"
            | "small"
            | "mark"
            | "del"
            | "ins"
            | "sub"
            | "sup"
            | "abbr"
            | "cite"
            | "q"
            | "time"
            | "kbd"
            | "samp"
            | "var"
            | "address"
            | "table"
            | "form"
            | "label"
            | "button"
            | "input"
            | "select"
            | "fieldset"
            | "legend"
            | "output"
            | "progress"
            | "meter"
            | "details"
            | "summary"
            | "dialog"
            | "canvas"
            | "video"
            | "audio"
            | "iframe"
            | "wbr"
            | "bdi"
            | "bdo"
            | "ruby"
            | "rt"
            | "rp"
            | "data"
            | "dfn"
            | "hgroup"
            | "search"
    )
}

/// HTML tags safe as nested descendants inside a `createStaticVNode` root.
pub fn is_safe_static_vnode_child_tag(tag: &str) -> bool {
    is_safe_static_vnode_root_tag(tag)
        || matches!(
            tag,
            "thead"
                | "tbody"
                | "tfoot"
                | "tr"
                | "td"
                | "th"
                | "caption"
                | "colgroup"
                | "col"
                | "option"
                | "optgroup"
                | "source"
                | "track"
        )
}

/// Exact `@vue/shared` `isBooleanAttr`.
pub fn is_boolean_attr(name: &str) -> bool {
    matches!(
        name,
        "itemscope"
            | "allowfullscreen"
            | "formnovalidate"
            | "ismap"
            | "nomodule"
            | "novalidate"
            | "readonly"
            | "async"
            | "autofocus"
            | "autoplay"
            | "controls"
            | "default"
            | "defer"
            | "disabled"
            | "hidden"
            | "inert"
            | "loop"
            | "open"
            | "required"
            | "reversed"
            | "scoped"
            | "seamless"
            | "checked"
            | "muted"
            | "multiple"
            | "selected"
    )
}

/// Exact `@vue/shared` `isSSRSafeAttrName`.
pub fn is_ssr_safe_attr_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| matches!(c, '>' | '/' | '=' | '"' | '\'' | '\t' | '\n' | '\x0C' | ' '))
}

/// Exact `@vue/shared` `isOn` (`/^on[^a-z]/`).
pub fn is_on_prop(key: &str) -> bool {
    let b = key.as_bytes();
    b.len() >= 3 && b[0] == b'o' && b[1] == b'n' && !b[2].is_ascii_lowercase()
}

/// Exact `@vue/server-renderer` `shouldIgnoreProp`.
pub fn is_ignored_ssr_prop(key: &str) -> bool {
    matches!(
        key,
        "" | "key" | "ref" | "innerHTML" | "textContent" | "ref_key" | "ref_for"
    )
}

/// Exact `@vue/server-renderer` prop-to-HTML-attribute mapping.
pub fn props_to_attr_name(key: &str, tag: Option<&str>) -> String {
    if tag.is_some_and(|t| t.contains('-')) {
        return key.to_string();
    }
    match key {
        "acceptCharset" => "accept-charset".to_string(),
        "className" => "class".to_string(),
        "htmlFor" => "for".to_string(),
        "httpEquiv" => "http-equiv".to_string(),
        _ => key.to_lowercase(),
    }
}

/// Partially evaluated `normalizeClass(...)` IR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NormalizedClassIr {
    /// Completely folded to a static string literal.
    Static(String),
    /// Semi-static sequence of static strings and conditional branches.
    SemiStatic {
        segments: Vec<ClassSegmentIr>,
        /// True if any dynamic segment could contain leading/trailing whitespace
        /// requiring a final `.trim()` to match `@vue/shared` verbatim.
        needs_outer_trim: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassSegmentIr {
    Static(String),
    CondFlag {
        cond_src: String,
        class_name: String,
    },
    CondTernary {
        cond_src: String,
        then_class: String,
        else_class: String,
    },
}

/// Partially evaluated `normalizeStyle(...)` IR.
#[derive(Debug, Clone, PartialEq)]
pub enum NormalizedStyleIr {
    /// Plain string or plain object literal passed straight through unchanged.
    Passthrough { expr_src: String },
    /// Non-object/non-string/non-array scalar (`null`, `undefined`, boolean, number) -> `undefined`.
    Undefined,
    /// Merged static style object literal (from static array of strings/objects/nulls).
    StaticObject(Vec<(String, StaticStyleVal)>),
    /// Merged semi-static style object literal where some values are dynamic JS expressions.
    SemiStaticObject(Vec<(String, StyleEntryExpr)>),
    /// Conditional style object (`cond ? { ... } : { ... }`).
    Conditional {
        cond_src: String,
        then_entries: Vec<(String, StyleEntryExpr)>,
        else_entries: Vec<(String, StyleEntryExpr)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum StyleEntryExpr {
    Static(StaticStyleVal),
    DynamicExpr(String),
}

/// Static scalar value for VNode props and `ssrRenderAttrs`.
#[derive(Debug, Clone, PartialEq)]
pub enum StaticScalar {
    String(String),
    Number(f64),
    Bool(bool),
    Null,
    Undefined,
}

impl StaticScalar {
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::String(s) => !s.is_empty(),
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::Bool(b) => *b,
            Self::Null | Self::Undefined => false,
        }
    }

    pub fn is_renderable_attr(&self) -> bool {
        matches!(self, Self::String(_) | Self::Number(_) | Self::Bool(_))
    }

    /// Exact `@vue/shared` `toDisplayString` for static scalars.
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Null | Self::Undefined => String::new(),
            Self::String(s) => s.clone(),
            Self::Number(n) => js_number_to_string(*n),
            Self::Bool(true) => "true".to_string(),
            Self::Bool(false) => "false".to_string(),
        }
    }

    /// JS `String(val)` for renderable attr values.
    pub fn to_attr_string(&self) -> String {
        match self {
            Self::String(s) => s.clone(),
            Self::Number(n) => js_number_to_string(*n),
            Self::Bool(true) => "true".to_string(),
            Self::Bool(false) => "false".to_string(),
            Self::Null => "null".to_string(),
            Self::Undefined => "undefined".to_string(),
        }
    }
}

/// Static prop value on a pure static VNode.
#[derive(Debug, Clone, PartialEq)]
pub enum StaticPropVal {
    Scalar(StaticScalar),
    Class(String),
    Style(String),
}

/// HTML rendering mode distinguishing client `createStaticVNode` (`div.innerHTML`)
/// from `@vue/server-renderer` SSR output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmlRenderMode {
    /// Client DOM via `createStaticVNode`: omit empty `class` / `style`.
    ClientStaticVNode,
    /// Server-side rendering (`@vue/server-renderer`): emit ` class=""` / ` style=""` when prop is present.
    Ssr,
}

/// Render a single static attribute to HTML according to `HtmlRenderMode`.
pub fn render_static_prop_html(
    key: &str,
    val: &StaticPropVal,
    tag: Option<&str>,
    mode: HtmlRenderMode,
) -> String {
    if is_ignored_ssr_prop(key) || is_on_prop(key) || (tag == Some("textarea") && key == "value") {
        return String::new();
    }
    match (key, val) {
        ("class", StaticPropVal::Class(cls)) => {
            if mode == HtmlRenderMode::ClientStaticVNode && cls.is_empty() {
                String::new()
            } else {
                format!(" class=\"{}\"", escape_html(cls))
            }
        }
        ("style", StaticPropVal::Style(css)) => {
            if mode == HtmlRenderMode::ClientStaticVNode && css.is_empty() {
                String::new()
            } else {
                format!(" style=\"{}\"", escape_html(css))
            }
        }
        (_, StaticPropVal::Scalar(sc)) => {
            if !sc.is_renderable_attr() {
                return String::new();
            }
            let attr_name = props_to_attr_name(key, tag);
            if is_boolean_attr(&attr_name) {
                let include = sc.is_truthy() || matches!(sc, StaticScalar::String(s) if s.is_empty());
                if include {
                    format!(" {attr_name}")
                } else {
                    String::new()
                }
            } else if is_ssr_safe_attr_name(&attr_name) {
                if matches!(sc, StaticScalar::String(s) if s.is_empty()) {
                    format!(" {attr_name}")
                } else {
                    format!(" {attr_name}=\"{}\"", escape_html(&sc.to_attr_string()))
                }
            } else {
                String::new()
            }
        }
        // Fallback when `class` or `style` arrived as scalar
        ("class", StaticPropVal::Style(_)) | ("style", StaticPropVal::Class(_)) => String::new(),
        (_, StaticPropVal::Class(s)) | (_, StaticPropVal::Style(s)) => {
            let attr_name = props_to_attr_name(key, tag);
            if is_ssr_safe_attr_name(&attr_name) {
                if s.is_empty() {
                    format!(" {attr_name}")
                } else {
                    format!(" {attr_name}=\"{}\"", escape_html(s))
                }
            } else {
                String::new()
            }
        }
    }
}

/// Pure static VNode tree IR (used for hoisting, `createStaticVNode` fusion,
/// and pure static SSR component compilation).
#[derive(Debug, Clone, PartialEq)]
pub enum StaticVNodeIr {
    Element {
        tag: String,
        props: Vec<(String, StaticPropVal)>,
        children: Vec<StaticVNodeIr>,
    },
    Text(String),
    Comment(String),
}

impl StaticVNodeIr {
    /// Count total element nodes in this subtree.
    pub fn element_count(&self) -> usize {
        match self {
            Self::Element { children, .. } => {
                1 + children.iter().map(Self::element_count).sum::<usize>()
            }
            Self::Text(_) | Self::Comment(_) => 0,
        }
    }

    /// Count total DOM nodes (elements, text nodes, comment nodes).
    pub fn total_node_count(&self) -> usize {
        match self {
            Self::Element { children, .. } => {
                1 + children.iter().map(Self::total_node_count).sum::<usize>()
            }
            Self::Text(_) | Self::Comment(_) => 1,
        }
    }

    /// True if this entire subtree can be safely fused into `createStaticVNode(html, count)`
    /// without SVG/MathML namespace issues or HTML5 `<div>` foster-parenting.
    pub fn can_fuse_to_static_vnode(&self, is_root: bool) -> bool {
        match self {
            Self::Element {
                tag,
                props,
                children,
            } => {
                let tag_ok = if is_root {
                    is_safe_static_vnode_root_tag(tag)
                } else {
                    is_safe_static_vnode_child_tag(tag)
                };
                if !tag_ok {
                    return false;
                }
                if is_void_tag(tag) && !children.is_empty() {
                    return false;
                }
                // Check all props are safe HTML attributes (no DOM-prop prefixes or unsafe names)
                for (k, _) in props {
                    if k.starts_with('.') || k.starts_with('^') {
                        return false;
                    }
                    if k != "class" && k != "style" && !is_ssr_safe_attr_name(&props_to_attr_name(k, Some(tag))) {
                        return false;
                    }
                }
                children
                    .iter()
                    .all(|c| c.can_fuse_to_static_vnode(false))
            }
            Self::Text(_) => true,
            Self::Comment(c) => !c.contains("-->"),
        }
    }

    /// Serialize this static VNode subtree to HTML with exact Vue 3 escaping parity.
    pub fn render_html(&self, mode: HtmlRenderMode) -> String {
        let mut out = String::new();
        self.write_html(&mut out, mode);
        out
    }

    fn write_html(&self, out: &mut String, mode: HtmlRenderMode) {
        match self {
            Self::Element {
                tag,
                props,
                children,
            } => {
                out.push('<');
                out.push_str(tag);
                for (k, v) in props {
                    out.push_str(&render_static_prop_html(k, v, Some(tag), mode));
                }
                out.push('>');
                if !is_void_tag(tag) {
                    for child in children {
                        child.write_html(out, mode);
                    }
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
            }
            Self::Text(t) => out.push_str(&escape_html(t)),
            Self::Comment(c) => {
                out.push_str("<!--");
                out.push_str(c);
                out.push_str("-->");
            }
        }
    }
}

/// Partially evaluated `ssrRenderAttrs(...)` IR.
#[derive(Debug, Clone, PartialEq)]
pub struct SsrAttrsIr {
    pub parts: Vec<SsrAttrPart>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SsrAttrPart {
    StaticHtml(String),
    DynamicClass(NormalizedClassIr),
    DynamicAttr {
        attr_name: String,
        is_boolean: bool,
        value_expr_src: String,
    },
    DynamicStyleExpr {
        expr_src: String,
    },
}

/// A chunk inside a folded SSR `_push(...)` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrPushChunk {
    Static(String),
    DynamicExpr(String),
}

/// Merge adjacent `SsrPushChunk::Static` segments and drop empty strings.
pub fn compact_push_chunks(chunks: Vec<SsrPushChunk>) -> Vec<SsrPushChunk> {
    let mut out: Vec<SsrPushChunk> = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        match chunk {
            SsrPushChunk::Static(s) if s.is_empty() => {}
            SsrPushChunk::Static(s) => {
                if let Some(SsrPushChunk::Static(prev)) = out.last_mut() {
                    prev.push_str(&s);
                } else {
                    out.push(SsrPushChunk::Static(s));
                }
            }
            SsrPushChunk::DynamicExpr(e) => out.push(SsrPushChunk::DynamicExpr(e)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_html_matches_vue_shared() {
        assert_eq!(escape_html("plain text"), "plain text");
        assert_eq!(
            escape_html(r#"<div class="a" data-x='b'>a & b</div>"#),
            "&lt;div class=&quot;a&quot; data-x=&#39;b&#39;&gt;a &amp; b&lt;/div&gt;"
        );
    }

    #[test]
    fn hyphenate_matches_vue_shared() {
        assert_eq!(hyphenate("fontSize"), "font-size");
        assert_eq!(hyphenate("backgroundColor"), "background-color");
        assert_eq!(hyphenate("WebkitTransform"), "webkit-transform");
        assert_eq!(hyphenate("-webkitTransform"), "-webkit-transform");
        assert_eq!(hyphenate("borderTopLeftRadius"), "border-top-left-radius");
        assert_eq!(hyphenate("zIndex"), "z-index");
    }

    #[test]
    fn parse_and_stringify_style_handles_comments_urls_and_custom_props() {
        let parsed = parse_string_style(
            "/* comment */ color: red; background: url(data:image/png;base64,AAA); --customProp: 10px; color: blue;",
        );
        assert_eq!(
            parsed,
            vec![
                ("color".to_string(), "blue".to_string()),
                (
                    "background".to_string(),
                    "url(data:image/png;base64,AAA)".to_string()
                ),
                ("--customProp".to_string(), "10px".to_string()),
            ]
        );

        let css = stringify_style(&[
            ("color".to_string(), StaticStyleVal::String("red".to_string())),
            (
                "fontSize".to_string(),
                StaticStyleVal::String("14px".to_string()),
            ),
            (
                "--accentColor".to_string(),
                StaticStyleVal::String("#0f0".to_string()),
            ),
            ("zIndex".to_string(), StaticStyleVal::Number(10.0)),
            ("ignored".to_string(), StaticStyleVal::NullOrBool),
        ]);
        assert_eq!(
            css,
            "color:red;font-size:14px;--accentColor:#0f0;z-index:10;"
        );
    }

    #[test]
    fn static_vnode_renders_void_and_nested_elements_with_exact_escaping() {
        let node = StaticVNodeIr::Element {
            tag: "div".to_string(),
            props: vec![
                ("class".to_string(), StaticPropVal::Class("card active".to_string())),
                ("id".to_string(), StaticPropVal::Scalar(StaticScalar::String("a&b".to_string()))),
            ],
            children: vec![
                StaticVNodeIr::Element {
                    tag: "h1".to_string(),
                    props: vec![],
                    children: vec![StaticVNodeIr::Text("Hello <Vue>".to_string())],
                },
                StaticVNodeIr::Element {
                    tag: "img".to_string(),
                    props: vec![
                        ("src".to_string(), StaticPropVal::Scalar(StaticScalar::String("/a.png".to_string()))),
                        ("alt".to_string(), StaticPropVal::Scalar(StaticScalar::String("".to_string()))),
                    ],
                    children: vec![],
                },
                StaticVNodeIr::Element {
                    tag: "input".to_string(),
                    props: vec![
                        ("disabled".to_string(), StaticPropVal::Scalar(StaticScalar::Bool(true))),
                        ("readonly".to_string(), StaticPropVal::Scalar(StaticScalar::Bool(false))),
                    ],
                    children: vec![],
                },
            ],
        };
        assert_eq!(node.element_count(), 4);
        assert!(node.can_fuse_to_static_vnode(true));
        assert_eq!(
            node.render_html(HtmlRenderMode::Ssr),
            r#"<div class="card active" id="a&amp;b"><h1>Hello &lt;Vue&gt;</h1><img src="/a.png" alt><input disabled></div>"#
        );
    }
}
