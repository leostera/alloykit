//! Pure SolidJS AOT Intermediate Representation (IR) and compile-time evaluators.
//!
//! Contains zero Oxc AST references so all folding, HTML escaping, prop merging/splitting,
//! and SSR chunk fusion logic can be unit-tested independently.

use rustc_hash::FxHashSet;
use thiserror::Error;

/// Exact byte span `[start, end)` in the JS source string.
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

/// Typed errors returned during SolidJS IR evaluation / validation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SolidIrError {
    #[error("invalid HTML tag name for static ssrElement: {0:?}")]
    InvalidTagName(String),
    #[error("unsupported ssrElement prop key: {0:?}")]
    UnsupportedSsrElementProp(String),
    #[error("invalid CSS property name for static style folding: {0:?}")]
    InvalidStyleProperty(String),
    #[error("non-finite numeric literal cannot be lowered statically")]
    NonFiniteNumber,
}

/// Canonical SolidJS / `solid-js/web` primitives recognized by the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SolidPrimitive {
    // DOM / dom-expressions client runtime
    Template,
    Insert,
    Memo,
    Effect,
    ClassList,
    Style,
    DelegateEvents,
    SetAttribute,
    AddEventListener,
    Spread,

    // Core reactivity & components
    CreateComponent,
    Untrack,
    MergeProps,
    SplitProps,
    CreateSignal,
    CreateMemo,
    CreateEffect,
    CreateRenderEffect,
    CreateComputed,
    CreateRoot,
    CreateContext,
    UseContext,
    CreateResource,
    OnMount,
    OnCleanup,
    Children,

    // Built-in boundary / control-flow components (never devirtualized as pure user fns)
    ErrorBoundary,
    Suspense,
    SuspenseList,
    Show,
    For,
    Index,
    Switch,
    Match,
    Portal,
    Dynamic,

    // SSR runtime (solid-js/web server)
    Ssr,
    SsrElement,
    SsrAttribute,
    SsrStyle,
    SsrSpread,
    Escape,
    RenderToString,
    RenderToStringAsync,
    RenderToStream,
}

impl SolidPrimitive {
    /// Map a canonical export name from `solid-js` or `solid-js/web` to `SolidPrimitive`.
    pub fn from_export_name(name: &str) -> Option<Self> {
        // Strip Solid's babel-preset-solid `_$` alias prefix if present in local names.
        let canonical = name.strip_prefix("_$").unwrap_or(name);
        match canonical {
            "template" => Some(Self::Template),
            "insert" => Some(Self::Insert),
            "memo" => Some(Self::Memo),
            "effect" => Some(Self::Effect),
            "classList" => Some(Self::ClassList),
            "style" => Some(Self::Style),
            "delegateEvents" => Some(Self::DelegateEvents),
            "setAttribute" => Some(Self::SetAttribute),
            "addEventListener" => Some(Self::AddEventListener),
            "spread" => Some(Self::Spread),
            "createComponent" => Some(Self::CreateComponent),
            "untrack" => Some(Self::Untrack),
            "mergeProps" => Some(Self::MergeProps),
            "splitProps" => Some(Self::SplitProps),
            "createSignal" => Some(Self::CreateSignal),
            "createMemo" => Some(Self::CreateMemo),
            "createEffect" => Some(Self::CreateEffect),
            "createRenderEffect" => Some(Self::CreateRenderEffect),
            "createComputed" => Some(Self::CreateComputed),
            "createRoot" => Some(Self::CreateRoot),
            "createContext" => Some(Self::CreateContext),
            "useContext" => Some(Self::UseContext),
            "createResource" => Some(Self::CreateResource),
            "onMount" => Some(Self::OnMount),
            "onCleanup" => Some(Self::OnCleanup),
            "children" => Some(Self::Children),
            "ErrorBoundary" => Some(Self::ErrorBoundary),
            "Suspense" => Some(Self::Suspense),
            "SuspenseList" => Some(Self::SuspenseList),
            "Show" => Some(Self::Show),
            "For" => Some(Self::For),
            "Index" => Some(Self::Index),
            "Switch" => Some(Self::Switch),
            "Match" => Some(Self::Match),
            "Portal" => Some(Self::Portal),
            "Dynamic" => Some(Self::Dynamic),
            "ssr" => Some(Self::Ssr),
            "ssrElement" => Some(Self::SsrElement),
            "ssrAttribute" => Some(Self::SsrAttribute),
            "ssrStyle" => Some(Self::SsrStyle),
            "ssrSpread" => Some(Self::SsrSpread),
            "escape" => Some(Self::Escape),
            "renderToString" => Some(Self::RenderToString),
            "renderToStringAsync" => Some(Self::RenderToStringAsync),
            "renderToStream" => Some(Self::RenderToStream),
            _ => None,
        }
    }

    /// True if invoking this primitive establishes or mutates a reactive/context/boundary scope
    /// that prevents proving a component body is pure non-tracking.
    pub fn is_boundary_or_context(self) -> bool {
        matches!(
            self,
            Self::ErrorBoundary
                | Self::Suspense
                | Self::SuspenseList
                | Self::CreateContext
                | Self::UseContext
                | Self::Portal
        )
    }

    /// True if invoking this primitive may read/subscribe/create reactive state.
    pub fn is_reactive_primitive(self) -> bool {
        matches!(
            self,
            Self::Memo
                | Self::Effect
                | Self::CreateSignal
                | Self::CreateMemo
                | Self::CreateEffect
                | Self::CreateRenderEffect
                | Self::CreateComputed
                | Self::CreateRoot
                | Self::CreateContext
                | Self::UseContext
                | Self::CreateResource
                | Self::OnMount
                | Self::OnCleanup
                | Self::Children
                | Self::ErrorBoundary
                | Self::Suspense
                | Self::SuspenseList
                | Self::Show
                | Self::For
                | Self::Index
                | Self::Switch
                | Self::Match
                | Self::Portal
                | Self::Dynamic
        )
    }

    /// True if this primitive creates a reactive tracking scope around its callback argument.
    pub fn is_tracking_wrapper(self) -> bool {
        matches!(
            self,
            Self::Memo
                | Self::Effect
                | Self::CreateMemo
                | Self::CreateEffect
                | Self::CreateRenderEffect
                | Self::CreateComputed
        )
    }
}

/// Static compile-time JS primitive value.
#[derive(Debug, Clone, PartialEq)]
pub enum StaticValue {
    String(String),
    Number(f64),
    Bool(bool),
    Null,
    Undefined,
}

impl StaticValue {
    /// JavaScript truthiness (`Boolean(v)`).
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::String(s) => !s.is_empty(),
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::Bool(b) => *b,
            Self::Null | Self::Undefined => false,
        }
    }

    /// Exact SolidJS `resolveSSRNode` stringification for a primitive value.
    pub fn to_ssr_string(&self) -> Option<String> {
        match self {
            Self::String(s) => Some(s.clone()),
            Self::Number(n) => format_js_number(*n),
            Self::Bool(_) | Self::Null | Self::Undefined => Some(String::new()),
        }
    }
}

/// A single property entry inside a static plain object literal for `mergeProps` / `splitProps` /
/// `createComponent`.
#[derive(Debug, Clone, PartialEq)]
pub struct StaticPropEntry {
    pub key: String,
    pub value_src: String,
    pub is_undefined: bool,
    pub static_value: Option<StaticValue>,
}

/// Static extra argument to `template(html, ...args)` used as part of the deduplication key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StaticTemplateArg {
    Bool(bool),
    Int(i64),
    Undefined,
}

/// Canonical deduplication key for a top-level `template(...)` declaration.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TemplateKey {
    pub html: String,
    pub extra_args: Vec<StaticTemplateArg>,
}

/// Planned deduplication of duplicate top-level `template(...)` declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateDedupPlan {
    pub key: TemplateKey,
    pub canonical_name: String,
    pub duplicate_name: String,
    pub duplicate_decl_span: ByteSpan,
    pub duplicate_init_span: ByteSpan,
    pub duplicate_is_exported: bool,
    /// Non-shadowed identifier reference spans of `duplicate_name` to rewrite to `canonical_name`.
    pub ref_spans: Vec<ByteSpan>,
}

/// Planned `insert(parent, staticPrimitive, marker?)` fast-path lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertLowering {
    /// `insert(parent, staticStrOrNum)` -> `parent.textContent = "..."`
    TextContent {
        parent_src: String,
        value: String,
        in_statement_pos: bool,
    },
    /// `insert(parent, staticStrOrNum, null)` (void position) -> `parent.append("...")`
    Append { parent_src: String, value: String },
}

/// Planned static `classList(el, { ... })` lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassListLowering {
    pub el_src: String,
    pub el_is_simple_ident: bool,
    pub add_classes: Vec<String>,
    pub remove_classes: Vec<String>,
}

/// Planned static `style(el, { ... } | "...")` lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleLowering {
    pub el_src: String,
    pub css_text: String,
    pub in_statement_pos: bool,
}

/// Planned static `mergeProps(...)` lowering.
#[derive(Debug, Clone, PartialEq)]
pub struct MergePropsLowering {
    pub entries: Vec<StaticPropEntry>,
    pub needs_parens: bool,
}

/// Planned static `splitProps(obj, ...keys)` lowering.
#[derive(Debug, Clone, PartialEq)]
pub struct SplitPropsLowering {
    pub groups: Vec<Vec<StaticPropEntry>>,
}

/// Planned `createComponent(Comp, staticProps)` devirtualization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentDevirtLowering {
    /// Proven non-tracking pure local component: direct `Comp(props)` or `Comp()`.
    DirectCall {
        callee_name: String,
        args_src: String,
    },
    /// Local pure component that may read signals: `untrack(() => Comp(props))`.
    UntrackedCall {
        untrack_callee: String,
        callee_name: String,
        props_src: String,
    },
    /// Single-return pure SSR component folded directly into a static `{ t: "..." }` node.
    InlinedStaticSsr { html: String, needs_parens: bool },
}

/// Planned prop-object scalarization for a non-exported, non-escaped pure non-tracking component:
/// rewrites `function Badge(props) { ... props.label ... }` to `function Badge(__ak_p0) { ... __ak_p0 ... }`
/// and every `createComponent(Badge, { label: "x" })` call to `Badge("x")`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentScalarizationPlan {
    pub comp_name: String,
    pub params_span: ByteSpan,
    pub new_param_names: Vec<String>,
    /// Pairs of `(member_access_span, replacement_param_name)` inside the component body.
    pub prop_read_edits: Vec<(ByteSpan, String)>,
}

/// Input argument to `fold_ssr_chunks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrArgIr {
    Static(String),
    Dynamic(String),
}

/// Result of folding an `ssr(chunks, ...args)` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrFoldOutcome {
    /// All arguments resolved statically -> `({ t: html })`.
    FullStatic(String),
    /// Some arguments folded into adjacent chunks, leaving fewer dynamic holes.
    PartialFused {
        chunks: Vec<String>,
        dynamic_args: Vec<String>,
        fused_count: usize,
    },
    /// No holes could be folded statically.
    Unchanged,
}

/// Planned `ssr(...)` / `ssrElement(...)` lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrLowering {
    FullStatic {
        html: String,
        needs_parens: bool,
    },
    PartialFused {
        callee_src: String,
        chunks: Vec<String>,
        dynamic_args_src: Vec<String>,
    },
}

/// Unified optimization site planned by `analyze.rs` and emitted by `codegen.rs`.
#[derive(Debug, Clone, PartialEq)]
pub enum SolidOptKind {
    Insert(InsertLowering),
    ClassList(ClassListLowering),
    Style(StyleLowering),
    MergeProps(MergePropsLowering),
    SplitProps(SplitPropsLowering),
    CreateComponent(ComponentDevirtLowering),
    Ssr(SsrLowering),
    StaticLiteral(StaticValue),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SolidOptSite {
    pub span: ByteSpan,
    pub kind: SolidOptKind,
    pub diag_code: &'static str,
    pub diag_message: String,
}

/// Structured fallback site emitted as `Diagnostic::fallback`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolidFallback {
    pub span: ByteSpan,
    pub code: &'static str,
    pub message: String,
}

/// Format a finite `f64` matching ECMAScript `String(n)` semantics for safe integer and
/// floating-point literals.
pub fn format_js_number(n: f64) -> Option<String> {
    if !n.is_finite() {
        return None;
    }
    if n == 0.0 {
        return Some("0".to_string());
    }
    if n.fract() == 0.0 && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&n) {
        return Some((n as i64).to_string());
    }
    Some(n.to_string())
}

/// Exact SolidJS / `dom-expressions` `escape(s, attr)` HTML escaping for strings.
///
/// - When `attr == false` (text mode): escapes `&` -> `&amp;` and `<` -> `&lt;`.
/// - When `attr == true` (attribute mode): escapes `&` -> `&amp;` and `"` -> `&quot;`.
pub fn escape_solid_html(s: &str, attr: bool) -> String {
    let delim = if attr { '"' } else { '<' };
    let esc_delim = if attr { "&quot;" } else { "&lt;" };
    if !s.contains('&') && !s.contains(delim) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if ch == '&' {
            out.push_str("&amp;");
        } else if ch == delim {
            out.push_str(esc_delim);
        } else {
            out.push(ch);
        }
    }
    out
}

/// Evaluate SolidJS `escape(val, attr)` on a compile-time `StaticValue`.
pub fn eval_solid_escape(val: &StaticValue, attr: bool) -> StaticValue {
    match val {
        StaticValue::String(s) => StaticValue::String(escape_solid_html(s, attr)),
        StaticValue::Bool(b) if attr => StaticValue::String(b.to_string()),
        other => other.clone(),
    }
}

/// Exact SolidJS `ssrAttribute(key, value, isBoolean)` evaluator.
pub fn eval_ssr_attribute(key: &str, value: &StaticValue, is_boolean: bool) -> Option<String> {
    if is_boolean {
        return Some(if value.is_truthy() {
            format!(" {key}")
        } else {
            String::new()
        });
    }
    match value {
        StaticValue::Null | StaticValue::Undefined => Some(String::new()),
        StaticValue::String(s) => Some(format!(" {key}=\"{}\"", escape_solid_html(s, true))),
        StaticValue::Number(n) => {
            let num = format_js_number(*n)?;
            Some(format!(" {key}=\"{num}\""))
        }
        StaticValue::Bool(b) => Some(format!(" {key}=\"{b}\"")),
    }
}

/// HTML void elements matching `dom-expressions/src/server.js` `VoidElements`.
pub fn is_void_html_element(tag: &str) -> bool {
    matches!(
        tag.to_ascii_lowercase().as_str(),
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

/// Standard HTML boolean attributes recognized by `solid-js/web` `ssrElement`.
pub fn is_boolean_html_attr(name: &str) -> bool {
    matches!(
        name,
        "allowfullscreen"
            | "async"
            | "autofocus"
            | "autoplay"
            | "checked"
            | "controls"
            | "default"
            | "disabled"
            | "formnovalidate"
            | "hidden"
            | "indeterminate"
            | "inert"
            | "ismap"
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
            | "seamless"
            | "selected"
    )
}

/// Validate a static HTML tag name for `ssrElement`.
pub fn is_valid_html_tag(tag: &str) -> bool {
    let mut chars = tag.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Evaluate static `ssrElement(tag, props, children, false)` into an HTML string.
pub fn eval_ssr_element(
    tag: &str,
    props: Option<&[(String, StaticValue)]>,
    children: Option<&str>,
) -> Result<String, SolidIrError> {
    if !is_valid_html_tag(tag) {
        return Err(SolidIrError::InvalidTagName(tag.to_string()));
    }
    let mut html = String::with_capacity(tag.len() * 2 + 16);
    html.push('<');
    html.push_str(tag);

    let mut prop_children: Option<String> = None;
    if let Some(entries) = props {
        for (raw_key, val) in entries {
            if raw_key == "ref" || raw_key.starts_with("on") {
                continue;
            }
            if raw_key == "children" {
                if children.is_none() {
                    prop_children = val.to_ssr_string();
                }
                continue;
            }
            if raw_key == "innerHTML" || raw_key == "textContent" || raw_key == "classList" {
                return Err(SolidIrError::UnsupportedSsrElementProp(raw_key.clone()));
            }
            let attr_key = if raw_key == "className" {
                "class"
            } else {
                raw_key.as_str()
            };
            if attr_key.is_empty()
                || attr_key
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '/' | '='))
            {
                return Err(SolidIrError::UnsupportedSsrElementProp(raw_key.clone()));
            }
            let is_bool = is_boolean_html_attr(attr_key);
            let formatted = eval_ssr_attribute(attr_key, val, is_bool)
                .ok_or(SolidIrError::NonFiniteNumber)?;
            html.push_str(&formatted);
        }
    }

    html.push('>');
    if !is_void_html_element(tag) {
        if let Some(ch) = children {
            html.push_str(ch);
        } else if let Some(ch) = prop_children {
            html.push_str(&ch);
        }
        html.push_str("</");
        html.push_str(tag);
        html.push('>');
    }
    Ok(html)
}

/// Fuse static arguments into adjacent `ssr(chunks, ...args)` template chunks.
pub fn fold_ssr_chunks(chunks: &[String], args: &[SsrArgIr]) -> SsrFoldOutcome {
    if args.is_empty() {
        let joined: String = chunks.iter().map(String::as_str).collect();
        return SsrFoldOutcome::FullStatic(joined);
    }

    let mut out_chunks: Vec<String> = Vec::with_capacity(chunks.len());
    let mut out_dynamic: Vec<String> = Vec::new();
    let mut current = chunks.first().cloned().unwrap_or_default();
    let mut fused_count = 0usize;

    for (i, arg) in args.iter().enumerate() {
        let next_chunk = chunks.get(i + 1).map(String::as_str).unwrap_or("");
        match arg {
            SsrArgIr::Static(s) => {
                current.push_str(s);
                current.push_str(next_chunk);
                fused_count += 1;
            }
            SsrArgIr::Dynamic(expr_src) => {
                out_chunks.push(current);
                out_dynamic.push(expr_src.clone());
                current = next_chunk.to_string();
            }
        }
    }
    // Append any trailing chunks beyond `args.len()`.
    if chunks.len() > args.len() + 1 {
        for extra in &chunks[args.len() + 1..] {
            current.push_str(extra);
        }
    }
    out_chunks.push(current);

    if out_dynamic.is_empty() {
        SsrFoldOutcome::FullStatic(out_chunks.into_iter().next().unwrap_or_default())
    } else if fused_count > 0 {
        SsrFoldOutcome::PartialFused {
            chunks: out_chunks,
            dynamic_args: out_dynamic,
            fused_count,
        }
    } else {
        SsrFoldOutcome::Unchanged
    }
}

/// Merge static plain prop objects honoring SolidJS's `mergeProps` semantics:
/// later non-`undefined` values override earlier keys; a later `undefined` falls through
/// to an earlier defined value for the same key.
pub fn merge_static_props(sources: &[Vec<StaticPropEntry>]) -> Vec<StaticPropEntry> {
    let mut result: Vec<StaticPropEntry> = Vec::new();
    for src in sources {
        for entry in src {
            if let Some(existing) = result.iter_mut().find(|e| e.key == entry.key) {
                if !entry.is_undefined || existing.is_undefined {
                    *existing = entry.clone();
                }
            } else {
                result.push(entry.clone());
            }
        }
    }
    result
}

/// Split a static plain prop object honoring SolidJS's `splitProps(obj, keys1, keys2, ...)`:
/// returns `key_groups.len() + 1` buckets; each property goes to the first matching key list,
/// or to the final `rest` bucket.
pub fn split_static_props(
    source: &[StaticPropEntry],
    key_groups: &[Vec<String>],
) -> Vec<Vec<StaticPropEntry>> {
    let group_sets: Vec<FxHashSet<&str>> = key_groups
        .iter()
        .map(|g| g.iter().map(String::as_str).collect())
        .collect();
    let mut buckets: Vec<Vec<StaticPropEntry>> = vec![Vec::new(); key_groups.len() + 1];
    let rest_idx = key_groups.len();

    for entry in source {
        let mut target = rest_idx;
        for (gi, set) in group_sets.iter().enumerate() {
            if set.contains(entry.key.as_str()) {
                target = gi;
                break;
            }
        }
        buckets[target].push(entry.clone());
    }
    buckets
}

/// Format a static CSS style object into a `cssText` string (e.g. `color:red;font-size:14px;`).
pub fn format_static_css_text(entries: &[(String, StaticValue)]) -> Result<String, SolidIrError> {
    let mut out = String::new();
    for (prop, val) in entries {
        if prop.is_empty()
            || prop
                .chars()
                .any(|c| matches!(c, ':' | ';' | '\n' | '\r' | '{' | '}'))
        {
            return Err(SolidIrError::InvalidStyleProperty(prop.clone()));
        }
        let val_str = match val {
            StaticValue::String(s) => {
                if s.contains(';') || s.contains('\n') || s.contains('\r') {
                    return Err(SolidIrError::InvalidStyleProperty(prop.clone()));
                }
                s.clone()
            }
            StaticValue::Number(n) => format_js_number(*n).ok_or(SolidIrError::NonFiniteNumber)?,
            StaticValue::Null | StaticValue::Undefined => continue,
            StaticValue::Bool(_) => return Err(SolidIrError::InvalidStyleProperty(prop.clone())),
        };
        out.push_str(prop);
        out.push(':');
        out.push_str(&val_str);
        out.push(';');
    }
    Ok(out)
}
