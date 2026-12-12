use alloyc_air::JsonResponseSpec;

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

/// Parameters for lowering an `ArrayBuffer.prototype.transfer(0)` reclamation statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferReclaimSpec<'a> {
    /// JS expression evaluating to a potentially nullable `ArrayBuffer`.
    pub buffer_js: &'a str,
    /// Minimum `byteLength` before transferring to detach backing storage.
    pub min_bytes: usize,
    /// Temporary binding name used when `buffer_js` is not a simple identifier.
    pub temp_var: &'a str,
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
    let status = spec.status_js.as_deref().unwrap_or("200");
    if compat.supports_response_json() && spec.headers_js.is_none() {
        if status == "200" {
            return format!("Response.json({})", spec.payload_js);
        }
        return format!("Response.json({},{{status:{status}}})", spec.payload_js);
    }
    match &spec.headers_js {
        Some(headers) => format!(
            "new Response(JSON.stringify({}),{{status:{status},headers:{headers}}})",
            spec.payload_js
        ),
        None => format!(
            "new Response(JSON.stringify({}),{{status:{status},headers:{{\"content-type\":\"application/json\"}}}})",
            spec.payload_js
        ),
    }
}

/// Emit an `ArrayBuffer.prototype.transfer(0)` reclamation statement gated by `compat`.
pub fn emit_buffer_reclaim(spec: &BufferReclaimSpec<'_>, compat: WebKitCompat) -> String {
    let min = spec.min_bytes;
    if is_simple_js_ident(spec.buffer_js) {
        let buf = spec.buffer_js;
        return format_reclaim_check(buf, min, compat);
    }
    let tmp = spec.temp_var;
    let check = format_reclaim_check(tmp, min, compat);
    format!("{{const {tmp}={};{check}}}", spec.buffer_js)
}

fn format_reclaim_check(buf_ident: &str, min_bytes: usize, compat: WebKitCompat) -> String {
    match compat {
        WebKitCompat::Safari15Plus => format!(
            "if({buf_ident}&&typeof {buf_ident}.transfer===\"function\"&&{buf_ident}.byteLength>={min_bytes}){buf_ident}.transfer(0);"
        ),
        WebKitCompat::Safari17_4Plus => format!(
            "if({buf_ident}&&{buf_ident}.byteLength>={min_bytes}){buf_ident}.transfer(0);"
        ),
    }
}

/// Emit a URL validity check expression safe for the selected `WebKitCompat` floor.
pub fn emit_url_can_parse(url_js: &str, compat: WebKitCompat) -> String {
    match compat {
        WebKitCompat::Safari17_4Plus => format!("URL.canParse({url_js})"),
        WebKitCompat::Safari15Plus => format!(
            "(typeof URL.canParse===\"function\"?URL.canParse({url_js}):(()=>{{try{{new URL({url_js});return true}}catch(_){{return false}}}})())"
        ),
    }
}
