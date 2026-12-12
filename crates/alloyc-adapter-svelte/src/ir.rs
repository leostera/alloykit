//! Pure intermediate representation and exact Svelte 5 compile-time evaluators
//! for `alloyc-adapter-svelte`. Zero Oxc or bundler dependencies.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Source byte span `(start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn as_tuple(self) -> (usize, usize) {
        (self.start, self.end)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

/// Structured fallback reasons emitted when a Svelte 5 construct cannot be statically lowered.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SvelteFallbackError {
    #[error("{site} reads reactive signal or dynamic expression ({detail})")]
    ReactiveOrDynamic { site: &'static str, detail: String },

    #[error("derived binding `{name}` is mutated or escapes its lexical scope")]
    EscapingOrMutatedDerived { name: String },

    #[error("attribute `{attr_name}` may use a DOM property setter for non-string values")]
    UnsupportedAttributeSetter { attr_name: String },

    #[error("number value cannot be formatted with guaranteed ECMAScript parity")]
    NonExactNumberFormat,

    #[error("template_effect callback is not a zero-signal constant DOM write ({detail})")]
    NonConstantTemplateEffect { detail: String },
}

/// Canonical Svelte 5 internal runtime symbol identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SvelteSymbol {
    // Server (`svelte/internal/server`)
    Escape,
    Attr,
    AttrClass,
    Stringify,
    Head,
    // Shared (`svelte/internal/server` & `svelte/internal/client`)
    Clsx,
    // Client (`svelte/internal/client`)
    FromHtml,
    Template,
    FromSvg,
    FromMathml,
    SetText,
    SetAttribute,
    SetClass,
    TemplateEffect,
    Derived,
    DerivedBy,
    State,
    Get,
    Set,
    Update,
    UpdatePre,
    Mutate,
}

impl SvelteSymbol {
    /// Map a canonical Svelte 5 export name to its `SvelteSymbol`.
    pub fn from_export_name(name: &str) -> Option<Self> {
        match name {
            "escape" => Some(Self::Escape),
            "attr" => Some(Self::Attr),
            "attr_class" => Some(Self::AttrClass),
            "stringify" => Some(Self::Stringify),
            "head" => Some(Self::Head),
            "clsx" => Some(Self::Clsx),
            "from_html" => Some(Self::FromHtml),
            "template" => Some(Self::Template),
            "from_svg" => Some(Self::FromSvg),
            "from_mathml" => Some(Self::FromMathml),
            "set_text" => Some(Self::SetText),
            "set_attribute" => Some(Self::SetAttribute),
            "set_class" => Some(Self::SetClass),
            "template_effect" => Some(Self::TemplateEffect),
            "derived" => Some(Self::Derived),
            "derived_by" => Some(Self::DerivedBy),
            "state" | "source" | "mutable_source" => Some(Self::State),
            "get" => Some(Self::Get),
            "set" => Some(Self::Set),
            "update" => Some(Self::Update),
            "update_pre" => Some(Self::UpdatePre),
            "mutate" => Some(Self::Mutate),
            _ => None,
        }
    }

    pub const fn as_template_kind(self) -> Option<TemplateKind> {
        match self {
            Self::FromHtml => Some(TemplateKind::FromHtml),
            Self::Template => Some(TemplateKind::Template),
            Self::FromSvg => Some(TemplateKind::FromSvg),
            Self::FromMathml => Some(TemplateKind::FromMathml),
            _ => None,
        }
    }

    pub const fn is_server_only(self) -> bool {
        matches!(
            self,
            Self::Escape | Self::Attr | Self::AttrClass | Self::Stringify | Self::Head
        )
    }

    pub const fn is_client_only(self) -> bool {
        matches!(
            self,
            Self::FromHtml
                | Self::Template
                | Self::FromSvg
                | Self::FromMathml
                | Self::SetText
                | Self::SetAttribute
                | Self::SetClass
                | Self::TemplateEffect
                | Self::Derived
                | Self::DerivedBy
                | Self::State
                | Self::Get
                | Self::Set
                | Self::Update
                | Self::UpdatePre
                | Self::Mutate
        )
    }
}

/// Kind of hoisted Svelte 5 client template root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TemplateKind {
    FromHtml,
    Template,
    FromSvg,
    FromMathml,
}

/// Deduplication key for hoisted Svelte 5 client template roots.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TemplateKey {
    pub kind: TemplateKind,
    pub html: String,
    pub flags: u32,
}

/// A deduplicated group of identical `$.from_html` / `$.template` calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateDedupGroup {
    pub key: TemplateKey,
    pub shared_var: String,
    pub insert_at: usize,
    /// When `true`, insert `shared_var = init_expr, ` inside an existing multi-declarator
    /// `var`/`let`/`const` statement so declaration-order dependencies in minified bundles are preserved.
    pub inline_var_decl: bool,
    pub init_expr: String,
    pub call_spans: Vec<ByteSpan>,
}

/// Compile-time JavaScript primitive value with exact ECMAScript truthiness & stringification.
#[derive(Debug, Clone, PartialEq)]
pub enum SveltePrim {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
}

impl SveltePrim {
    pub fn is_nullish(&self) -> bool {
        matches!(self, Self::Undefined | Self::Null)
    }

    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(b) => *b,
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::Str(s) => !s.is_empty(),
        }
    }

    /// Convert to ECMAScript `String(v)` (for JS `+`, `typeof`, etc.).
    pub fn to_js_string(&self) -> Result<String, SvelteFallbackError> {
        match self {
            Self::Undefined => Ok("undefined".to_string()),
            Self::Null => Ok("null".to_string()),
            Self::Bool(true) => Ok("true".to_string()),
            Self::Bool(false) => Ok("false".to_string()),
            Self::Number(n) => format_js_number(*n),
            Self::Str(s) => Ok(s.clone()),
        }
    }

    /// Convert using Svelte's `value == null ? '' : String(value)` rule (used by `escape`, `stringify`, `set_text`).
    pub fn to_svelte_string(&self) -> Result<String, SvelteFallbackError> {
        match self {
            Self::Undefined | Self::Null => Ok(String::new()),
            _ => self.to_js_string(),
        }
    }

    /// Convert to ECMAScript `Number(v)` for numeric binary/unary operators.
    pub fn to_js_number(&self) -> Option<f64> {
        match self {
            Self::Undefined => Some(f64::NAN),
            Self::Null => Some(0.0),
            Self::Bool(true) => Some(1.0),
            Self::Bool(false) => Some(0.0),
            Self::Number(n) => Some(*n),
            Self::Str(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Some(0.0)
                } else {
                    t.parse::<f64>().ok()
                }
            }
        }
    }

    /// ECMAScript `typeof v` string.
    pub const fn js_typeof(&self) -> &'static str {
        match self {
            Self::Undefined => "undefined",
            Self::Null => "object",
            Self::Bool(_) => "boolean",
            Self::Number(_) => "number",
            Self::Str(_) => "string",
        }
    }
}

/// Format an `f64` with guaranteed ECMAScript `Number.prototype.toString()` parity.
/// Bails out on extreme exponents where Rust's Display may differ from V8/JSC formatting.
pub fn format_js_number(n: f64) -> Result<String, SvelteFallbackError> {
    if n.is_nan() {
        return Ok("NaN".to_string());
    }
    if n.is_infinite() {
        return Ok(if n.is_sign_positive() {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        });
    }
    if n == 0.0 {
        return Ok("0".to_string());
    }
    let abs = n.abs();
    // Safe integer fast path: [-9007199254740991, 9007199254740991]
    if n.fract() == 0.0 && abs <= 9_007_199_254_740_991.0 {
        return Ok((n as i64).to_string());
    }
    // Normal decimal floats in [1e-6, 1e15) never use scientific notation in either JS or Rust.
    if (1e-6..1e15).contains(&abs) {
        let s = n.to_string();
        if !s.contains('e') && !s.contains('E') {
            return Ok(s);
        }
    }
    Err(SvelteFallbackError::NonExactNumberFormat)
}

/// Static argument tree accepted by `clsx(...)`.
#[derive(Debug, Clone, PartialEq)]
pub enum ClsxInput {
    Prim(SveltePrim),
    Array(Vec<ClsxInput>),
    Object(Vec<(String, SveltePrim)>),
}

/// Exact Svelte 5 HTML escaping (`packages/svelte/src/escaping.js`):
/// - Content mode (`is_attr == false`): escapes `&` -> `&amp;`, `<` -> `&lt;`.
/// - Attribute mode (`is_attr == true`): escapes `&` -> `&amp;`, `"` -> `&quot;`, `<` -> `&lt;`.
///
/// Never escapes `>` or `'`.
pub fn svelte_escape(input: &str, is_attr: bool) -> String {
    let needs_escape = if is_attr {
        input.bytes().any(|b| b == b'&' || b == b'"' || b == b'<')
    } else {
        input.bytes().any(|b| b == b'&' || b == b'<')
    };
    if !needs_escape {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '"' if is_attr => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Compile-time evaluation of Svelte 5 `escape(value, is_attr = false)`.
pub fn eval_escape(val: &SveltePrim, is_attr: bool) -> Result<String, SvelteFallbackError> {
    let s = val.to_svelte_string()?;
    Ok(svelte_escape(&s, is_attr))
}

/// Compile-time evaluation of Svelte 5 `stringify(value)`.
pub fn eval_stringify(val: &SveltePrim) -> Result<String, SvelteFallbackError> {
    val.to_svelte_string()
}

/// Compile-time evaluation of Svelte 5 `attr(name, value, is_boolean = false)`.
pub fn eval_attr(
    name: &str,
    val: &SveltePrim,
    is_boolean: bool,
) -> Result<String, SvelteFallbackError> {
    // Svelte 5 special-cased `hidden` across minor versions when `value !== 'until-found'`.
    if name == "hidden" && !is_boolean {
        if val.is_nullish() {
            return Ok(String::new());
        }
        if matches!(val, SveltePrim::Str(s) if s == "until-found") {
            return Ok(" hidden=\"until-found\"".to_string());
        }
        return Err(SvelteFallbackError::UnsupportedAttributeSetter {
            attr_name: name.to_string(),
        });
    }

    if val.is_nullish() || (!val.is_truthy() && is_boolean) {
        return Ok(String::new());
    }

    if is_boolean {
        return Ok(format!(" {name}"));
    }

    // Svelte 5 `replacements.translate`: `true -> "yes"`, `false -> "no"`.
    let normalized = if name == "translate" {
        match val {
            SveltePrim::Bool(true) => "yes".to_string(),
            SveltePrim::Bool(false) => "no".to_string(),
            _ => val.to_svelte_string()?,
        }
    } else {
        val.to_svelte_string()?
    };

    Ok(format!(" {name}=\"{}\"", svelte_escape(&normalized, true)))
}

fn eval_clsx_item(item: &ClsxInput, out: &mut String) -> Result<(), SvelteFallbackError> {
    match item {
        ClsxInput::Prim(p) => match p {
            SveltePrim::Str(s) if !s.is_empty() => {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(s);
            }
            SveltePrim::Number(n) if *n != 0.0 && !n.is_nan() => {
                let formatted = format_js_number(*n)?;
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&formatted);
            }
            // Booleans, null, undefined, 0, NaN, and empty string contribute nothing in `clsx`.
            _ => {}
        },
        ClsxInput::Array(elems) => {
            for elem in elems {
                eval_clsx_item(elem, out)?;
            }
        }
        ClsxInput::Object(entries) => {
            for (key, val) in entries {
                if val.is_truthy() && !key.is_empty() {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(key);
                }
            }
        }
    }
    Ok(())
}

/// Compile-time evaluation of `clsx(...args)` matching Svelte 5 / `clsx` semantics.
pub fn eval_clsx(args: &[ClsxInput]) -> Result<String, SvelteFallbackError> {
    let mut out = String::new();
    for arg in args {
        eval_clsx_item(arg, &mut out)?;
    }
    Ok(out)
}

/// Compile-time evaluation of Svelte 5 `attr_class(value, hash?, directives?)`.
pub fn eval_attr_class(
    val: &ClsxInput,
    hash: Option<&str>,
    directives: Option<&[(String, SveltePrim)]>,
) -> Result<String, SvelteFallbackError> {
    let mut cls = eval_clsx(std::slice::from_ref(val))?;
    if let Some(h) = hash
        && !h.is_empty()
    {
        if !cls.is_empty() {
            cls.push(' ');
        }
        cls.push_str(h);
    }
    if let Some(dirs) = directives {
        for (k, v) in dirs {
            if v.is_truthy() && !k.is_empty() {
                if !cls.is_empty() {
                    cls.push(' ');
                }
                cls.push_str(k);
            }
        }
    }
    if cls.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!(" class=\"{}\"", svelte_escape(&cls, true)))
    }
}

/// A single lowered one-shot direct DOM write replacing a constant `$.template_effect` body op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomWriteIr {
    SetText {
        target_ident: String,
        value: String,
    },
    SetAttribute {
        target_ident: String,
        attr_name: String,
        /// `Some(v)` -> `target.setAttribute(name, v)`; `None` -> `target.removeAttribute(name)`.
        value: Option<String>,
    },
    SetClass {
        target_ident: String,
        is_html: bool,
        /// `Some(v)` -> `target.className = v` (HTML) or `setAttribute("class", v)` (SVG);
        /// `None` -> `target.removeAttribute("class")`.
        value: Option<String>,
    },
}

/// A constant `$.template_effect(...)` call lowered to one-shot direct DOM writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoweredTemplateEffect {
    pub call_span: ByteSpan,
    pub writes: Vec<DomWriteIr>,
}

/// A constant, non-mutated, non-escaping `$.derived(() => constExpr)` binding.
#[derive(Debug, Clone, PartialEq)]
pub struct FoldedDerived {
    pub var_name: String,
    pub init_span: ByteSpan,
    pub value: SveltePrim,
    pub read_spans: Vec<ByteSpan>,
}

/// Kind of statically folded Svelte expression site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldedExprKind {
    Escape,
    Attr,
    AttrClass,
    Clsx,
    Stringify,
    TemplateLiteral,
    StringConcat,
}

impl FoldedExprKind {
    pub const fn diag_code(self) -> &'static str {
        match self {
            Self::Escape => "svelte.escape.folded",
            Self::Attr => "svelte.attr.folded",
            Self::AttrClass => "svelte.attr_class.folded",
            Self::Clsx => "svelte.clsx.folded",
            Self::Stringify => "svelte.stringify.folded",
            Self::TemplateLiteral => "svelte.ssr.template_folded",
            Self::StringConcat => "svelte.ssr.concat_folded",
        }
    }
}

/// A statically evaluated Svelte helper call or template literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldedExprSite {
    pub span: ByteSpan,
    pub kind: FoldedExprKind,
    /// If `is_raw_js` is `false`, `value` is a plain string to be quoted as a JS string literal.
    /// If `is_raw_js` is `true`, `value` is already valid JS source (e.g. a simplified template literal).
    pub value: String,
    pub is_raw_js: bool,
    /// Inner expression spans eliminated inside a partially-folded template literal (`is_raw_js == true`).
    pub eliminated_sub_spans: Vec<ByteSpan>,
}

/// Argument inside a Svelte 5.30+ `$$payload.out.push(...)` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrPushArg {
    Static(String),
    Dynamic(String),
}

/// Fused SSR payload write operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrPayloadOp {
    PlusAssign {
        target_expr: String,
        fused_string: String,
    },
    Push {
        target_expr: String,
        args: Vec<SsrPushArg>,
    },
}

/// A coalesced run of consecutive `$$payload.out += ...` or `$$payload.out.push(...)` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FusedPayloadSite {
    pub span: ByteSpan,
    pub op: SsrPayloadOp,
    pub merged_count: usize,
    pub is_statement: bool,
    /// Inner argument spans folded away inside a mixed static/dynamic `.push(...)` call.
    pub eliminated_sub_spans: Vec<ByteSpan>,
}

/// An edit to remove or prune unused `svelte/internal/*` ESM imports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportPruneEdit {
    pub span: ByteSpan,
    pub replacement: String,
}

/// Recorded bailout for structured `Diagnostic::fallback(...)` reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackRecord {
    pub code: &'static str,
    pub message: String,
    pub span: ByteSpan,
}

/// Complete optimization plan produced by `analyze.rs` and lowered to `TextEdit`s by `codegen.rs`.
#[derive(Debug, Default)]
pub struct SvelteOptPlan {
    pub template_dedups: Vec<TemplateDedupGroup>,
    pub lowered_effects: Vec<LoweredTemplateEffect>,
    pub folded_deriveds: Vec<FoldedDerived>,
    pub folded_exprs: Vec<FoldedExprSite>,
    pub fused_payloads: Vec<FusedPayloadSite>,
    pub import_prunes: Vec<ImportPruneEdit>,
    pub fallbacks: Vec<FallbackRecord>,
    /// True when zero references to any Svelte binding remain and zero fallbacks occurred,
    /// enabling full dead-library erasure of bundled `svelte` internals.
    pub can_erase_svelte: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svelte_escape_matches_content_and_attr_rules() {
        // Content mode: escapes `&` and `<`, leaves `"` and `>` and `'` intact
        assert_eq!(
            svelte_escape("<h1>Tom & \"Jerry\"'s > Show</h1>", false),
            "&lt;h1>Tom &amp; \"Jerry\"'s > Show&lt;/h1>"
        );
        // Attribute mode: escapes `&`, `"`, and `<`, leaves `>` and `'` intact
        assert_eq!(
            svelte_escape("Tom & \"Jerry\"'s <1>", true),
            "Tom &amp; &quot;Jerry&quot;'s &lt;1>"
        );
        // Plain string fast path
        assert_eq!(svelte_escape("hello world", false), "hello world");
        assert_eq!(svelte_escape("hello world", true), "hello world");
    }

    #[test]
    fn eval_escape_and_stringify_handle_primitives() {
        assert_eq!(eval_escape(&SveltePrim::Null, false).unwrap(), "");
        assert_eq!(eval_escape(&SveltePrim::Undefined, true).unwrap(), "");
        assert_eq!(eval_escape(&SveltePrim::Number(42.0), false).unwrap(), "42");
        assert_eq!(
            eval_escape(&SveltePrim::Bool(true), false).unwrap(),
            "true"
        );
        assert_eq!(
            eval_stringify(&SveltePrim::Str("<b>raw</b>".into())).unwrap(),
            "<b>raw</b>"
        );
        assert_eq!(eval_stringify(&SveltePrim::Null).unwrap(), "");
        assert_eq!(eval_stringify(&SveltePrim::Number(-0.0)).unwrap(), "0");
    }

    #[test]
    fn eval_attr_matches_svelte5_semantics() {
        assert_eq!(
            eval_attr("class", &SveltePrim::Str("btn \"lg\" & <1>".into()), false).unwrap(),
            " class=\"btn &quot;lg&quot; &amp; &lt;1>\""
        );
        assert_eq!(
            eval_attr("disabled", &SveltePrim::Bool(true), true).unwrap(),
            " disabled"
        );
        assert_eq!(
            eval_attr("disabled", &SveltePrim::Bool(false), true).unwrap(),
            ""
        );
        assert_eq!(
            eval_attr("aria-expanded", &SveltePrim::Bool(false), false).unwrap(),
            " aria-expanded=\"false\""
        );
        assert_eq!(
            eval_attr("data-id", &SveltePrim::Null, false).unwrap(),
            ""
        );
        assert_eq!(
            eval_attr("translate", &SveltePrim::Bool(true), false).unwrap(),
            " translate=\"yes\""
        );
        assert_eq!(
            eval_attr("translate", &SveltePrim::Bool(false), false).unwrap(),
            " translate=\"no\""
        );
        assert!(eval_attr("hidden", &SveltePrim::Bool(true), false).is_err());
        assert_eq!(
            eval_attr("hidden", &SveltePrim::Str("until-found".into()), false).unwrap(),
            " hidden=\"until-found\""
        );
    }

    #[test]
    fn eval_clsx_matches_clsx_semantics() {
        let args = vec![
            ClsxInput::Prim(SveltePrim::Str("btn".into())),
            ClsxInput::Prim(SveltePrim::Bool(false)),
            ClsxInput::Prim(SveltePrim::Bool(true)),
            ClsxInput::Prim(SveltePrim::Null),
            ClsxInput::Prim(SveltePrim::Number(0.0)),
            ClsxInput::Prim(SveltePrim::Number(2.0)),
            ClsxInput::Array(vec![
                ClsxInput::Prim(SveltePrim::Str("rounded".into())),
                ClsxInput::Object(vec![
                    ("active".into(), SveltePrim::Bool(true)),
                    ("disabled".into(), SveltePrim::Bool(false)),
                    ("highlighted".into(), SveltePrim::Number(1.0)),
                ]),
            ]),
        ];
        assert_eq!(eval_clsx(&args).unwrap(), "btn 2 rounded active highlighted");
    }

    #[test]
    fn eval_attr_class_combines_hash_and_directives() {
        let val = ClsxInput::Prim(SveltePrim::Str("card".into()));
        let dirs = vec![
            ("open".into(), SveltePrim::Bool(true)),
            ("closed".into(), SveltePrim::Bool(false)),
        ];
        assert_eq!(
            eval_attr_class(&val, Some("svelte-xyz"), Some(&dirs)).unwrap(),
            " class=\"card svelte-xyz open\""
        );
        assert_eq!(
            eval_attr_class(&ClsxInput::Prim(SveltePrim::Str(String::new())), None, None).unwrap(),
            ""
        );
    }
}
