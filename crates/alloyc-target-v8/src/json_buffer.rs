use crate::V8Target;
use alloyc_air::JsonResponseSpec;

/// Split JSON `Response` lowering separating an optional module-hoisted header object
/// from the per-request `Response` construction expression.
///
/// On Node.js V8 (undici), hoisting a plain monomorphic header object literal
/// (`const _JH={"content-type":"application/json"}`) beats both `Response.json(...)`
/// (~1.3x) and `new Headers(...)` (~1.46x, which triggers WebIDL iterator cloning).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoistedJsonResponse {
    pub header_decl: Option<String>,
    pub response_expr: String,
}

impl V8Target {
    /// Emit a V8-tuned JSON `Response` expression using a consistent monomorphic
    /// `{status,headers}` init literal shape.
    pub(crate) fn emit_v8_json_response_expr(&self, spec: &JsonResponseSpec) -> String {
        let status = spec.status_js.as_deref().unwrap_or("200");
        if self.profile.use_fast_json_response && spec.headers_js.is_none() {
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

    /// Emit a JSON `Response` with a module-hoisted plain header object literal, avoiding
    /// both per-request header allocation and undici's `Headers` iterator-cloning slow path.
    pub fn emit_json_response_with_shared_headers(
        &self,
        spec: &JsonResponseSpec,
        shared_headers_var: &str,
    ) -> HoistedJsonResponse {
        let status = spec.status_js.as_deref().unwrap_or("200");
        if let Some(headers) = &spec.headers_js {
            return HoistedJsonResponse {
                header_decl: None,
                response_expr: format!(
                    "new Response(JSON.stringify({}),{{status:{status},headers:{headers}}})",
                    spec.payload_js
                ),
            };
        }

        HoistedJsonResponse {
            header_decl: Some(format!(
                "const {shared_headers_var}={{\"content-type\":\"application/json\"}};"
            )),
            response_expr: format!(
                "new Response(JSON.stringify({}),{{status:{status},headers:{shared_headers_var}}})",
                spec.payload_js
            ),
        }
    }

    /// Emit UTF-8 encoding (`Buffer.from` on Node.js ~2.3x faster, `TextEncoder` on Chromium).
    pub fn emit_utf8_encode(&self, expr_js: &str) -> String {
        if self.tuning.use_node_buffer_fast_paths {
            format!("Buffer.from({expr_js},\"utf8\")")
        } else {
            format!("new TextEncoder().encode({expr_js})")
        }
    }

    /// Emit UTF-8 byte length (`Buffer.byteLength` on Node.js ~12.7x faster, `TextEncoder` on Chromium).
    pub fn emit_utf8_byte_length(&self, expr_js: &str) -> String {
        if self.tuning.use_node_buffer_fast_paths {
            format!("Buffer.byteLength({expr_js},\"utf8\")")
        } else {
            format!("new TextEncoder().encode({expr_js}).byteLength")
        }
    }

    /// Emit byte-chunk concatenation (`Buffer.concat` on Node.js ~1.9x faster, `Uint8Array` copy on Chromium).
    pub fn emit_bytes_concat(&self, chunks_js: &[&str]) -> String {
        let list = chunks_js.join(",");
        if self.tuning.use_node_buffer_fast_paths {
            format!("Buffer.concat([{list}])")
        } else {
            format!(
                "((a)=>{{let n=0;for(let i=0;i<a.length;i++)n+=a[i].byteLength;const o=new Uint8Array(n);let p=0;for(let i=0;i<a.length;i++){{o.set(a[i],p);p+=a[i].byteLength}}return o}})([{list}])"
            )
        }
    }

    /// Emit JSON-to-UTF-8 binary payload lowering for Node.js `http.ServerResponse` / binary sinks,
    /// or `TextEncoder.encode(JSON.stringify(...))` on Chromium V8.
    pub fn emit_json_buffer(&self, payload_js: &str) -> String {
        let serialized = format!("JSON.stringify({payload_js})");
        self.emit_utf8_encode(&serialized)
    }
}
