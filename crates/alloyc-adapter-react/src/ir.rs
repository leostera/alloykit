//! Pure React 18/19 IR types, typed errors, and HTML/CSS SSR parity tables.

use thiserror::Error;

/// Byte span `(start, end)` in the input bundle source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        other.start >= self.start && other.end <= self.end
    }
}

/// Typed error enum for React analysis and lowering fallbacks.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReactError {
    #[error("{message}")]
    Fallback {
        code: &'static str,
        message: String,
        span: Option<ByteSpan>,
    },
    #[error("unsupported static style property `{property}`")]
    InvalidStyle { property: String },
}

impl ReactError {
    pub fn fallback(
        code: &'static str,
        message: impl Into<String>,
        span: Option<ByteSpan>,
    ) -> Self {
        Self::Fallback {
            code,
            message: message.into(),
            span,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Fallback { code, .. } => code,
            Self::InvalidStyle { .. } => "react.ssr.invalid_style",
        }
    }

    pub fn span(&self) -> Option<ByteSpan> {
        match self {
            Self::Fallback { span, .. } => *span,
            Self::InvalidStyle { .. } => None,
        }
    }
}

/// Detected React runtime major version (governs `$$typeof` symbol and element shape).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ReactVersion {
    /// React 18: `Symbol.for("react.element")`, `{ $$typeof, type, key, ref, props, _owner }`.
    React18,
    /// React 19: `Symbol.for("react.transitional.element")`, `{ $$typeof, type, key, ref, props }`.
    React19,
    /// Unbundled ESM without bundled React symbol definitions.
    #[default]
    Unknown,
}

/// React DOM Server rendering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SsrMode {
    /// `renderToString`: inserts `<!-- -->` separators between adjacent text nodes.
    RenderToString,
    /// `renderToStaticMarkup`: pure HTML string with no hydration comment separators.
    RenderToStaticMarkup,
}

/// HTML attribute serialization semantics matching React DOM Server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrKind {
    /// Boolean HTML attribute (`disabled`, `checked`, etc.): truthy -> `attr=""`, falsy -> omitted.
    Boolean,
    /// Overloaded boolean (`download`, `popover`): `true` -> `attr=""`, string -> `attr="val"`, falsy -> omitted.
    OverloadedBoolean,
    /// Booleanish string (`aria-*`, `data-*`, `contenteditable`, `draggable`, `spellcheck`, `value`):
    /// `true` -> `"true"`, `false` -> `"false"`, null/undefined -> omitted.
    BooleanishString,
    /// Standard string attribute: string/number -> escaped value, null/undefined/boolean -> omitted.
    String,
}

impl AttrKind {
    /// Numeric tag passed to the inline `__ak_rx_attr(name, val, kind)` helper.
    pub const fn runtime_tag(self) -> u8 {
        match self {
            Self::String => 0,
            Self::Boolean => 1,
            Self::OverloadedBoolean => 2,
            Self::BooleanishString => 3,
        }
    }
}

/// Static compile-time attribute value.
#[derive(Debug, Clone, PartialEq)]
pub enum StaticAttrVal {
    Nullish,
    Bool(bool),
    Str(String),
    Num(f64),
}

/// Single CSS property value inside a `style={{ ... }}` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StyleValueIr {
    Static(String),
    Dynamic {
        expr_js: String,
        unitless: bool,
        is_custom_prop: bool,
    },
}

/// Single CSS property entry inside a `style={{ ... }}` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleEntryIr {
    pub css_name: String,
    pub value: StyleValueIr,
}

/// Lowered HTML attribute on an SSR element.
#[derive(Debug, Clone, PartialEq)]
pub enum SsrAttrIr {
    Static {
        html_name: String,
        kind: AttrKind,
        value: StaticAttrVal,
    },
    Dynamic {
        html_name: String,
        kind: AttrKind,
        expr_js: String,
    },
    StyleStatic(String),
    StyleDynamic(Vec<StyleEntryIr>),
    StyleExpr(String),
}

/// Pure IR for an SSR-compiled React node.
#[derive(Debug, Clone, PartialEq)]
pub enum SsrNodeIr {
    Empty,
    StaticText(String),
    RawHtml(String),
    DynamicRawHtml(String),
    DynamicText {
        expr_js: String,
        definitely_text: bool,
    },
    Element {
        tag: String,
        is_void: bool,
        attrs: Vec<SsrAttrIr>,
        children: Vec<SsrNodeIr>,
    },
    Fragment(Vec<SsrNodeIr>),
    Conditional {
        test_js: String,
        consequent: Box<SsrNodeIr>,
        alternate: Box<SsrNodeIr>,
    },
    LogicalAnd {
        left_js: String,
        right: Box<SsrNodeIr>,
    },
    MapList {
        iterable_js: String,
        item_param: String,
        index_param: Option<String>,
        body: Box<SsrNodeIr>,
    },
    HelperCall {
        helper_id: usize,
        args_js: Vec<String>,
    },
}

/// A compiled module-scope SSR helper function (for pure components referencing module bindings).
#[derive(Debug, Clone, PartialEq)]
pub struct SsrHelperFnIr {
    pub id: usize,
    pub original_name: String,
    pub params_js: Vec<String>,
    pub preamble_stmts: Vec<String>,
    pub body: SsrNodeIr,
    pub mode: SsrMode,
}

/// A compiled `renderToString(...)` / `renderToStaticMarkup(...)` call site.
#[derive(Debug, Clone, PartialEq)]
pub struct SsrCallSite {
    pub span: ByteSpan,
    pub mode: SsrMode,
    pub root: SsrNodeIr,
}

/// A hoisted static JSX VNode subtree replaced by a module-scope constant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoistedVNode {
    pub span: ByteSpan,
    pub var_name: String,
    pub init_js: String,
    pub uses_el_sym: bool,
    /// True if `init_js` references a bundle-defined React runtime variable rather than
    /// only `Symbol.for(...)` / ESM imports (must be inserted after React init statements).
    pub needs_post_react_init: bool,
}

/// A hoisted static constant prop object (e.g. `style={{ ... }}`) replaced by a module-scope const.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoistedPropObj {
    pub span: ByteSpan,
    pub var_name: String,
    pub init_js: String,
    /// True if this is the first occurrence that owns emitting the `const` declaration.
    pub emit_decl: bool,
}

/// Key expression for JSX runtime fast-path lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastPathKeyIr {
    Null,
    StaticStr(String),
    DynamicIdent(String),
    DynamicExpr(String),
}

/// Ref value for JSX runtime fast-path lowering (React 19 allows simple refs in props).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastPathRefIr {
    Null,
    React19SimpleIdent(String),
}

/// A dynamic `jsx("tag", props, key?)` / `jsxs(...)` site lowered via non-overlapping boundary edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastPathJsxSite {
    pub call_span: ByteSpan,
    pub props_span: ByteSpan,
    pub tag: String,
    pub key: FastPathKeyIr,
    pub ref_val: FastPathRefIr,
    pub version: ReactVersion,
}

/// Minimal inline runtime helpers emitted on demand (ordered deterministically in a `BTreeSet`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReactRuntimeFeature {
    ElementSymbol,
    EscapeHtml,
    AttrHelper,
    StyleHelper,
    ChildStatic,
    ChildHydrate,
}

/// Collision-free runtime helper identifiers derived from `pick_safe_prefix`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactRuntimeRefs {
    pub prefix: String,
    pub el_sym: String,
    pub esc: String,
    pub attr: String,
    pub style: String,
    pub child_static: String,
    pub child_hydrate: String,
}

impl ReactRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            el_sym: format!("{prefix}_el"),
            esc: format!("{prefix}_esc"),
            attr: format!("{prefix}_attr"),
            style: format!("{prefix}_style"),
            child_static: format!("{prefix}_cs"),
            child_hydrate: format!("{prefix}_ch"),
        }
    }

    pub fn ssr_helper_name(&self, id: usize) -> String {
        format!("{}_ssr{id}", self.prefix)
    }
}

/// Result of mapping a React JSX prop name to its HTML attribute specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropHtmlMapping {
    Ignored,
    Mapped { html_name: String, kind: AttrKind },
    Unsupported { reason: &'static str },
}

/// Escape HTML text and attribute values with exact React 18/19 parity (`&`, `<`, `>`, `"`, `'`).
pub fn escape_html(input: &str) -> String {
    if !input
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'&' | b'<' | b'>' | b'"' | b'\''))
    {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

/// True for HTML void elements (`<br/>`, `<img .../>`, `<input .../>`, etc.) matching React DOM.
pub fn is_void_element(tag: &str) -> bool {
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
            | "keygen"
            | "link"
            | "menuitem"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// True for HTML raw text elements (`script`, `style`) whose text children are not HTML-escaped.
pub fn is_raw_text_element(tag: &str) -> bool {
    matches!(tag, "script" | "style")
}

/// True for React event handler prop names (`onClick`, `onMouseEnter`, `onKeyDown`, etc.).
pub fn is_event_handler_prop(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 2 && bytes[0] == b'o' && bytes[1] == b'n' && bytes[2].is_ascii_uppercase()
}

/// Validate that an HTML attribute name is safe to emit (matches React's `isAttributeNameSafe`).
pub fn is_valid_html_attr_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == ':') {
        return false;
    }
    chars.all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '-')
    })
}

/// True for CSS properties that accept numeric values without a `px` suffix in React 18/19.
pub fn is_unitless_css_prop(js_name: &str) -> bool {
    let base = js_name
        .strip_prefix("Webkit")
        .or_else(|| js_name.strip_prefix("ms"))
        .or_else(|| js_name.strip_prefix("Moz"))
        .or_else(|| js_name.strip_prefix('O'))
        .map(lowercase_first_ascii);

    let check = |name: &str| {
        matches!(
            name,
            "animationIterationCount"
                | "aspectRatio"
                | "borderImageOutset"
                | "borderImageSlice"
                | "borderImageWidth"
                | "boxFlex"
                | "boxFlexGroup"
                | "boxOrdinalGroup"
                | "columnCount"
                | "columns"
                | "flex"
                | "flexGrow"
                | "flexPositive"
                | "flexShrink"
                | "flexNegative"
                | "flexOrder"
                | "gridArea"
                | "gridRow"
                | "gridRowEnd"
                | "gridRowSpan"
                | "gridRowStart"
                | "gridColumn"
                | "gridColumnEnd"
                | "gridColumnSpan"
                | "gridColumnStart"
                | "fontWeight"
                | "lineClamp"
                | "lineHeight"
                | "opacity"
                | "order"
                | "orphans"
                | "scale"
                | "tabSize"
                | "widows"
                | "zIndex"
                | "zoom"
                | "fillOpacity"
                | "floodOpacity"
                | "stopOpacity"
                | "strokeDasharray"
                | "strokeDashoffset"
                | "strokeMiterlimit"
                | "strokeOpacity"
                | "strokeWidth"
        )
    };

    check(js_name) || base.as_deref().is_some_and(check)
}

fn lowercase_first_ascii(s: &str) -> String {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(s.len());
    out.push(first.to_ascii_lowercase());
    out.push_str(chars.as_str());
    out
}

/// Convert React camelCase CSS property name to kebab-case matching React's `hyphenateStyleName`.
pub fn hyphenate_style_name(js_name: &str) -> String {
    if js_name.starts_with("--") {
        return js_name.to_string();
    }
    let mut out = String::with_capacity(js_name.len() + 4);
    for ch in js_name.chars() {
        if ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    if out.starts_with("ms-") {
        format!("-{out}")
    } else {
        out
    }
}

/// Format a numeric JS value with React's exact `0` / unitless / `px` rules.
pub fn format_static_style_number(js_name: &str, value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    if value == 0.0 {
        return Some("0".to_string());
    }
    let num = format_js_number(value);
    if js_name.starts_with("--") || is_unitless_css_prop(js_name) {
        Some(num)
    } else {
        Some(format!("{num}px"))
    }
}

/// Format a finite `f64` identically to JavaScript `String(n)`.
pub fn format_js_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}

fn is_boolean_html_attr(html_name: &str) -> bool {
    matches!(
        html_name,
        "allowfullscreen"
            | "async"
            | "autofocus"
            | "autoplay"
            | "checked"
            | "controls"
            | "default"
            | "defer"
            | "disabled"
            | "disablepictureinpicture"
            | "disableremoteplayback"
            | "formnovalidate"
            | "hidden"
            | "inert"
            | "ismap"
            | "itemscope"
            | "loop"
            | "multiple"
            | "muted"
            | "nomodule"
            | "novalidate"
            | "open"
            | "playsinline"
            | "readonly"
            | "required"
            | "reversed"
            | "scoped"
            | "seamless"
            | "selected"
    )
}

fn is_overloaded_boolean_attr(html_name: &str) -> bool {
    matches!(html_name, "download" | "popover")
}

fn is_booleanish_string_attr(html_name: &str) -> bool {
    html_name.starts_with("aria-")
        || html_name.starts_with("data-")
        || matches!(
            html_name,
            "contenteditable"
                | "draggable"
                | "spellcheck"
                | "value"
                | "autoReverse"
                | "externalResourcesRequired"
                | "focusable"
                | "preserveAlpha"
        )
}

fn classify_attr_kind(html_name: &str) -> AttrKind {
    if is_boolean_html_attr(html_name) {
        AttrKind::Boolean
    } else if is_overloaded_boolean_attr(html_name) {
        AttrKind::OverloadedBoolean
    } else if is_booleanish_string_attr(html_name) {
        AttrKind::BooleanishString
    } else {
        AttrKind::String
    }
}

/// Map known camelCase React DOM/SVG prop names to their exact HTML attribute names.
fn renamed_html_attr(prop: &str) -> Option<&'static str> {
    match prop {
        "className" => Some("class"),
        "htmlFor" => Some("for"),
        "acceptCharset" => Some("accept-charset"),
        "httpEquiv" => Some("http-equiv"),
        "tabIndex" => Some("tabindex"),
        "readOnly" => Some("readonly"),
        "maxLength" => Some("maxlength"),
        "minLength" => Some("minlength"),
        "colSpan" => Some("colspan"),
        "rowSpan" => Some("rowspan"),
        "contentEditable" => Some("contenteditable"),
        "crossOrigin" => Some("crossorigin"),
        "dateTime" => Some("datetime"),
        "encType" => Some("enctype"),
        "formAction" => Some("formaction"),
        "formEncType" => Some("formenctype"),
        "formMethod" => Some("formmethod"),
        "formNoValidate" => Some("formnovalidate"),
        "formTarget" => Some("formtarget"),
        "frameBorder" => Some("frameborder"),
        "hrefLang" => Some("hreflang"),
        "inputMode" => Some("inputmode"),
        "marginHeight" => Some("marginheight"),
        "marginWidth" => Some("marginwidth"),
        "noValidate" => Some("novalidate"),
        "playsInline" => Some("playsinline"),
        "referrerPolicy" => Some("referrerpolicy"),
        "srcDoc" => Some("srcdoc"),
        "srcLang" => Some("srclang"),
        "srcSet" => Some("srcset"),
        "useMap" => Some("usemap"),
        "autoComplete" => Some("autocomplete"),
        "autoCapitalize" => Some("autocapitalize"),
        "autoCorrect" => Some("autocorrect"),
        "autoFocus" => Some("autofocus"),
        "autoPlay" => Some("autoplay"),
        "allowFullScreen" => Some("allowfullscreen"),
        "cellPadding" => Some("cellpadding"),
        "cellSpacing" => Some("cellspacing"),
        "charSet" => Some("charset"),
        "accessKey" => Some("accesskey"),
        "enterKeyHint" => Some("enterkeyhint"),
        "fetchPriority" => Some("fetchpriority"),
        "itemProp" => Some("itemprop"),
        "itemScope" => Some("itemscope"),
        "itemType" => Some("itemtype"),
        "itemID" => Some("itemid"),
        "itemRef" => Some("itemref"),
        "mediaGroup" => Some("mediagroup"),
        "popoverTarget" => Some("popovertarget"),
        "popoverTargetAction" => Some("popovertargetaction"),
        "spellCheck" => Some("spellcheck"),
        "viewBox" => Some("viewBox"),
        "preserveAspectRatio" => Some("preserveAspectRatio"),
        "strokeWidth" => Some("stroke-width"),
        "strokeLinecap" => Some("stroke-linecap"),
        "strokeLinejoin" => Some("stroke-linejoin"),
        "strokeDasharray" => Some("stroke-dasharray"),
        "strokeDashoffset" => Some("stroke-dashoffset"),
        "strokeOpacity" => Some("stroke-opacity"),
        "fillOpacity" => Some("fill-opacity"),
        "fillRule" => Some("fill-rule"),
        "clipRule" => Some("clip-rule"),
        "clipPath" => Some("clip-path"),
        "stopColor" => Some("stop-color"),
        "stopOpacity" => Some("stop-opacity"),
        "textAnchor" => Some("text-anchor"),
        "fontFamily" => Some("font-family"),
        "fontSize" => Some("font-size"),
        "fontWeight" => Some("font-weight"),
        "dominantBaseline" => Some("dominant-baseline"),
        "xmlnsXlink" => Some("xmlns:xlink"),
        "xlinkHref" => Some("xlink:href"),
        _ => None,
    }
}

/// Map a React JSX prop on `tag` to its HTML attribute name and kind.
pub fn map_react_prop_to_html(tag: &str, prop: &str) -> PropHtmlMapping {
    if matches!(
        prop,
        "children"
            | "key"
            | "ref"
            | "dangerouslySetInnerHTML"
            | "suppressContentEditableWarning"
            | "suppressHydrationWarning"
            | "style"
    ) || is_event_handler_prop(prop)
    {
        return PropHtmlMapping::Ignored;
    }

    // Controlled <textarea value> / <select value> transform children/options in React SSR.
    if matches!(tag, "textarea" | "select")
        && matches!(prop, "value" | "defaultValue" | "defaultChecked")
    {
        return PropHtmlMapping::Unsupported {
            reason: "controlled textarea/select value/defaultValue requires runtime SSR semantics",
        };
    }

    if prop == "defaultValue" {
        if tag == "input" {
            return PropHtmlMapping::Mapped {
                html_name: "value".to_string(),
                kind: AttrKind::BooleanishString,
            };
        }
        return PropHtmlMapping::Ignored;
    }

    if prop == "defaultChecked" {
        if tag == "input" {
            return PropHtmlMapping::Mapped {
                html_name: "checked".to_string(),
                kind: AttrKind::Boolean,
            };
        }
        return PropHtmlMapping::Ignored;
    }

    if let Some(mapped) = renamed_html_attr(prop) {
        return PropHtmlMapping::Mapped {
            html_name: mapped.to_string(),
            kind: classify_attr_kind(mapped),
        };
    }

    if prop.starts_with("data-") || prop.starts_with("aria-") {
        if !is_valid_html_attr_name(prop) {
            return PropHtmlMapping::Ignored;
        }
        return PropHtmlMapping::Mapped {
            html_name: prop.to_string(),
            kind: AttrKind::BooleanishString,
        };
    }

    let lowered = prop.to_ascii_lowercase();
    if !is_valid_html_attr_name(&lowered) {
        return PropHtmlMapping::Ignored;
    }
    PropHtmlMapping::Mapped {
        kind: classify_attr_kind(&lowered),
        html_name: lowered,
    }
}

/// Format a statically known HTML attribute (including leading space, or empty string if omitted).
pub fn format_static_attr(html_name: &str, kind: AttrKind, val: &StaticAttrVal) -> String {
    match kind {
        AttrKind::Boolean => match val {
            StaticAttrVal::Bool(true) => format!(" {html_name}=\"\""),
            StaticAttrVal::Bool(false) | StaticAttrVal::Nullish => String::new(),
            StaticAttrVal::Str(s) if !s.is_empty() => format!(" {html_name}=\"\""),
            StaticAttrVal::Str(_) => String::new(),
            StaticAttrVal::Num(n) if *n != 0.0 && !n.is_nan() => format!(" {html_name}=\"\""),
            StaticAttrVal::Num(_) => String::new(),
        },
        AttrKind::OverloadedBoolean => match val {
            StaticAttrVal::Bool(true) => format!(" {html_name}=\"\""),
            StaticAttrVal::Bool(false) | StaticAttrVal::Nullish => String::new(),
            StaticAttrVal::Str(s) => format!(" {html_name}=\"{}\"", escape_html(s)),
            StaticAttrVal::Num(n) => format!(" {html_name}=\"{}\"", format_js_number(*n)),
        },
        AttrKind::BooleanishString => match val {
            StaticAttrVal::Nullish => String::new(),
            StaticAttrVal::Bool(b) => format!(" {html_name}=\"{b}\""),
            StaticAttrVal::Str(s) => format!(" {html_name}=\"{}\"", escape_html(s)),
            StaticAttrVal::Num(n) => format!(" {html_name}=\"{}\"", format_js_number(*n)),
        },
        AttrKind::String => match val {
            StaticAttrVal::Nullish | StaticAttrVal::Bool(_) => String::new(),
            StaticAttrVal::Str(s) => format!(" {html_name}=\"{}\"", escape_html(s)),
            StaticAttrVal::Num(n) => format!(" {html_name}=\"{}\"", format_js_number(*n)),
        },
    }
}
