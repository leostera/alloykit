use alloyc_air::{JsonResponseSpec, UrlParseCheckSpec};
use alloyc_codegen_js::js_arg_expr;

/// WebKit / Safari runtime API compatibility baseline for `apple-webkit-jsc`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum WebKitCompat {
    /// Broad WebKit compatibility (Safari 15.4+ / iOS 15.4+).
    /// Guards Safari 17.0+ (`URL.canParse`) and Safari 17.4+ (`Response.json`,
    /// `ArrayBuffer.prototype.transfer`) APIs so emitted bundles run safely on older WebKit.
    #[default]
    Safari15Plus,
    /// Modern WebKit baseline (Safari 17.4+ / iOS 17.4+ / macOS 14.4+).
    /// Enables direct `Response.json`, ungated `ArrayBuffer.prototype.transfer`,
    /// and direct `URL.canParse` fast paths.
    Safari17_4Plus,
}

impl WebKitCompat {
    pub const fn supports_response_json(self) -> bool {
        match self {
            Self::Safari15Plus => false,
            Self::Safari17_4Plus => true,
        }
    }

    pub const fn supports_array_buffer_transfer(self) -> bool {
        match self {
            Self::Safari15Plus => false,
            Self::Safari17_4Plus => true,
        }
    }

    pub const fn supports_url_can_parse(self) -> bool {
        match self {
            Self::Safari15Plus => false,
            Self::Safari17_4Plus => true,
        }
    }
}

pub(crate) fn is_simple_js_ident(expr: &str) -> bool {
    let mut chars = expr.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Emit a JSON HTTP `Response` expression tuned for JSC and `compat`.
///
/// Always initializes options object properties in fixed key order (`status`, `headers`)
/// within JSC's 6 inline `JSFinalObject` slots to share a single monomorphic `Structure`
/// without out-of-line Butterfly allocation or object-spread overhead.
pub fn emit_json_response(spec: &JsonResponseSpec, compat: WebKitCompat) -> String {
    let payload = js_arg_expr(&spec.payload_js);
    let status = spec
        .status_js
        .as_deref()
        .map(js_arg_expr)
        .unwrap_or_else(|| "200".to_string());
    let headers = spec.headers_js.as_deref().map(js_arg_expr);
    if compat.supports_response_json() {
        return match (&headers, status.as_str()) {
            (None, "200") => format!("Response.json({payload})"),
            (None, s) => format!("Response.json({payload},{{status:{s}}})"),
            (Some(h), "200") => format!("Response.json({payload},{{headers:{h}}})"),
            (Some(h), s) => format!("Response.json({payload},{{status:{s},headers:{h}}})"),
        };
    }
    match &headers {
        Some(h) => {
            format!("new Response(JSON.stringify({payload}),{{status:{status},headers:{h}}})")
        }
        None => format!(
            "new Response(JSON.stringify({payload}),{{status:{status},headers:{{\"content-type\":\"application/json\"}}}})"
        ),
    }
}

/// Emit a URL validity check expression safe for the selected `WebKitCompat` floor.
pub fn emit_url_can_parse(spec: &UrlParseCheckSpec, compat: WebKitCompat) -> String {
    let url_js = js_arg_expr(&spec.input_js);
    match compat {
        WebKitCompat::Safari17_4Plus => format!("URL.canParse({url_js})"),
        WebKitCompat::Safari15Plus => format!(
            "(typeof URL.canParse===\"function\"?URL.canParse({url_js}):(()=>{{try{{new URL({url_js});return true}}catch(_){{return false}}}})())"
        ),
    }
}
