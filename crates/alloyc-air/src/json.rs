use serde::{Deserialize, Serialize};

/// Framework-agnostic JSON HTTP response lowering spec.
/// Targets that support fast native `Response.json` (e.g. `cloudflare-workerd-v8`) can lower
/// directly to `Response.json(...)`; other runtimes emit `new Response(JSON.stringify(...), ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonResponseSpec {
    pub payload_js: String,
    pub status_js: Option<String>,
    pub headers_js: Option<String>,
}
