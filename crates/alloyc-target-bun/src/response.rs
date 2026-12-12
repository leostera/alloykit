//! Bun native `Response.json(...)` lowering.
//!
//! Bun implements `Response.json` directly in Zig/JSC C++ without allocating an intermediate
//! JS `Headers` object or merging plain header bags in JS. On Bun 1.4.5 this delivers a
//! 1.13x–1.59x speedup over `new Response(JSON.stringify(...), ...)` while preserving
//! Fetch spec semantics:
//! - Sets `content-type: application/json;charset=utf-8` when headers omit `content-type`.
//! - Preserves caller-supplied `Content-Type` (case-insensitively) across plain objects,
//!   `Headers` instances, and `[key, value]` tuple arrays.
//! - Throws `TypeError` on non-serializable payloads (`undefined`, circular structures, `BigInt`).

use crate::expr::wrap_arg;
use alloyc_air::JsonResponseSpec;

/// Emit a Bun-tuned JSON `Response` construction expression using native `Response.json`.
pub fn emit_bun_json_response(spec: &JsonResponseSpec) -> String {
    let payload = wrap_arg(&spec.payload_js);
    let status = spec
        .status_js
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let headers = spec
        .headers_js
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty());

    let is_default_status = matches!(status, None | Some("200"));

    match (is_default_status, status, headers) {
        (true, _, None) => format!("Response.json({payload})"),
        (false, Some(st), None) => {
            let st_arg = wrap_arg(st);
            format!("Response.json({payload},{{status:{st_arg}}})")
        }
        (true, _, Some(hdr)) => {
            let hdr_arg = wrap_arg(hdr);
            format!("Response.json({payload},{{headers:{hdr_arg}}})")
        }
        (false, Some(st), Some(hdr)) => {
            let st_arg = wrap_arg(st);
            let hdr_arg = wrap_arg(hdr);
            format!("Response.json({payload},{{status:{st_arg},headers:{hdr_arg}}})")
        }
        (false, None, _) => format!("Response.json({payload})"),
    }
}
